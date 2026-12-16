//! macOS lobby window host: `winit` + `egui-winit` + `egui-wgpu` (Metal), with
//! the same API as the Windows host (`lobby/host.rs`, D3D11). The window keeps
//! its traffic lights over a transparent title bar; the lobby draws the rest.

use std::{
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow};
use egui::{Color32, ViewportId, epaint};
use egui_wgpu::wgpu;
use winit::{
    application::ApplicationHandler,
    dpi::LogicalSize,
    event::{DeviceEvent, DeviceId, ElementState, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy},
    keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey},
    platform::macos::WindowAttributesExtMacOS,
    window::{Theme, Window, WindowId},
};

use super::tray;
use crate::theme;

/// The lobby's background wash (drawn on Windows by a shader under egui;
/// here as a soft gradient mesh).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BgAmbient {
    pub c1: [f32; 3],
    pub c2: [f32; 3],
    pub c3: [f32; 3],
    pub base: [f32; 3],
    pub base_alpha: f32,
    pub glow_boost: f32,
    pub angle_rad: f32,
    pub vivid: f32,
    /// `0` = Glow, `1` = Aurora, `2` = Beam.
    pub style: u32,
    pub solid: bool,
    pub motion_speed: f32,
    pub animate: bool,
}

pub trait LobbyApp {
    fn clear_color(&self) -> [f32; 4];
    fn bg_ambient(&self) -> BgAmbient;
    fn ui(&mut self, ui: &mut egui::Ui);
    fn on_close(&mut self, ctx: &egui::Context);
    fn on_exit(&mut self);
    fn on_focus_lost(&mut self);
}

thread_local! {
    static RECORDING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static RECORDED: std::cell::Cell<Option<(u8, u8)>> = const { std::cell::Cell::new(None) };
    static CONSUMED: std::cell::Cell<Option<PhysicalKey>> = const { std::cell::Cell::new(None) };
}

pub(super) fn record_hotkey(active: bool) {
    RECORDING.set(active);
    RECORDED.set(None);
}

pub(super) fn recorded_hotkey() -> Option<(u8, u8)> {
    RECORDED.take()
}

// Consult only the current focused key-down when winit loses the ISO distinction.
fn current_key_down() -> Option<u16> {
    use objc2_app_kit::{NSApplication, NSEventType};
    let mtm = objc2::MainThreadMarker::new()?;
    let event = NSApplication::sharedApplication(mtm).currentEvent()?;
    if event.r#type() != NSEventType::KeyDown || event.isARepeat() || !event.window(mtm)?.isKeyWindow() {
        return None;
    }
    Some(event.keyCode())
}

// Handle only events in the focused settings window, ahead of egui, paste and ⌘W.
fn record_event(key: &winit::event::KeyEvent, mods: ModifiersState, synthetic: bool) -> bool {
    if CONSUMED.get() == Some(key.physical_key) {
        if key.state.is_pressed() && key.repeat {
            return true;
        }
        CONSUMED.set(None);
        if !key.state.is_pressed() {
            return true;
        }
    }
    if !RECORDING.get() {
        return false;
    }
    if !synthetic && key.state.is_pressed() && !key.repeat && RECORDED.get().is_none()
        && !matches!(key.physical_key, PhysicalKey::Code(KeyCode::ControlLeft | KeyCode::ControlRight
            | KeyCode::AltLeft | KeyCode::AltRight | KeyCode::SuperLeft | KeyCode::SuperRight
            | KeyCode::ShiftLeft | KeyCode::ShiftRight | KeyCode::Fn | KeyCode::CapsLock))
    {
        // Zero goes through the shared unsupported-key error, never a silent alias.
        let vk = crate::hotkeys::mac::recorded_vk(key.physical_key, current_key_down).unwrap_or(0);
        let local = crate::keys::Mods {
            ctrl: mods.control_key(), alt: mods.alt_key(), shift: mods.shift_key(), win: mods.super_key(),
        };
        RECORDED.set(Some((vk, local.bits())));
        CONSUMED.set(Some(key.physical_key));
    }
    true
}

pub struct Config {
    pub title: &'static str,
    pub inner_size: [f64; 2],
    pub min_inner_size: [f64; 2],
    pub hidden: bool,
}

/// The title bar's height, and each caption button's width, in points.
pub const CAPTION_H: f32 = 36.0;
pub const CAPTION_BTN_W: f32 = 46.0;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CaptionBtn {
    Min,
    Max,
    Close,
}

/// The window's own traffic lights are the caption buttons on a Mac.
pub fn caption_hot() -> Option<CaptionBtn> {
    None
}

static MAXIMIZED: AtomicBool = AtomicBool::new(false);

pub fn maximized() -> bool {
    MAXIMIZED.load(Ordering::Relaxed)
}

enum UserEvent {
    RequestRepaint { when: Instant },
    Tray(tray::Cmd),
    Refresh,
}

static PROXY: OnceLock<std::sync::Mutex<EventLoopProxy<UserEvent>>> = OnceLock::new();

fn send(e: UserEvent) {
    if let Some(p) = PROXY.get() {
        let _ = p.lock().unwrap().send_event(e);
    }
}

/// The theme changed: repaint, and give the window the new appearance.
pub fn refresh_frame() {
    send(UserEvent::Refresh);
}

fn winit_theme() -> Theme {
    if theme::light() { Theme::Light } else { Theme::Dark }
}

struct Gpu {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    renderer: egui_wgpu::Renderer,
}

impl Gpu {
    fn new(window: Arc<Window>) -> Result<Gpu> {
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        desc.backends = wgpu::Backends::METAL;
        let instance = wgpu::Instance::new(desc);
        let surface = instance.create_surface(window.clone()).context("create_surface")?;
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            force_fallback_adapter: false,
            compatible_surface: Some(&surface),
        }))
        .context("no Metal adapter")?;
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).context("request_device")?;
        let size = window.inner_size();
        let mut config = surface
            .get_default_config(&adapter, size.width.max(1), size.height.max(1))
            .ok_or_else(|| anyhow!("the window's surface is not supported"))?;
        // egui blends in gamma space: draw to a plain (non-sRGB) target.
        let caps = surface.get_capabilities(&adapter);
        if let Some(f) = caps.formats.iter().copied().find(|f| !f.is_srgb()) {
            config.format = f;
        }
        config.present_mode = wgpu::PresentMode::AutoVsync;
        config.desired_maximum_frame_latency = 1;
        surface.configure(&device, &config);
        let renderer = egui_wgpu::Renderer::new(&device, config.format, egui_wgpu::RendererOptions::default());
        Ok(Gpu { surface, device, queue, config, renderer })
    }

    fn resize(&mut self, w: u32, h: u32) {
        if w == 0 || h == 0 || (w == self.config.width && h == self.config.height) {
            return;
        }
        self.config.width = w;
        self.config.height = h;
        self.surface.configure(&self.device, &self.config);
    }

    fn paint(&mut self, clear: [f32; 4], ppp: f32, textures: &egui::TexturesDelta, prims: &[epaint::ClippedPrimitive]) {
        // Textures first, also when no frame can be drawn now (hidden,
        // occluded): egui sends each full upload only once.
        for (id, delta) in &textures.set {
            self.renderer.update_texture(&self.device, &self.queue, *id, delta);
        }
        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(t) | wgpu::CurrentSurfaceTexture::Suboptimal(t) => Some(t),
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                self.surface.configure(&self.device, &self.config);
                None
            }
            _ => None,
        };
        let Some(frame) = frame else {
            for id in &textures.free {
                self.renderer.free_texture(id);
            }
            // The next frame draws everything again.
            return;
        };
        let screen = egui_wgpu::ScreenDescriptor { size_in_pixels: [self.config.width, self.config.height], pixels_per_point: ppp };
        let view = frame.texture.create_view(&wgpu::TextureViewDescriptor::default());
        let mut enc = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("lobby") });
        let extra = self.renderer.update_buffers(&self.device, &self.queue, &mut enc, prims, &screen);
        {
            let pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("lobby"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: clear[0] as f64,
                            g: clear[1] as f64,
                            b: clear[2] as f64,
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            let mut pass = pass.forget_lifetime();
            self.renderer.render(&mut pass, prims, &screen);
        }
        self.queue.submit(extra.into_iter().chain([enc.finish()]));
        frame.present();
        for id in &textures.free {
            self.renderer.free_texture(id);
        }
    }
}

fn mix(a: [f32; 3], b: [f32; 3], t: f32) -> Color32 {
    let c = |i: usize| ((a[i] + (b[i] - a[i]) * t).clamp(0.0, 1.0) * 255.0).round() as u8;
    Color32::from_rgb(c(0), c(1), c(2))
}

/// The wash under the lobby: the base colour, tinted towards the theme's
/// glow colours at the corners.
fn paint_ambient(ctx: &egui::Context, bg: &BgAmbient) {
    if bg.solid { return; }
    let rect = ctx.content_rect();
    let k = (0.16 * bg.glow_boost.max(0.5) * bg.vivid.max(0.5)).clamp(0.0, 0.35);
    let mut mesh = epaint::Mesh::default();
    let corners = [
        (rect.left_top(), mix(bg.base, bg.c1, k)),
        (rect.right_top(), mix(bg.base, bg.c2, k * 0.6)),
        (rect.right_bottom(), mix(bg.base, bg.c3, k)),
        (rect.left_bottom(), mix(bg.base, bg.base, 0.0)),
    ];
    for (p, c) in corners {
        mesh.colored_vertex(p, c);
    }
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    ctx.layer_painter(egui::LayerId::background()).add(egui::Shape::mesh(mesh));
}

struct ActiveHost<A: LobbyApp> {
    window: Arc<Window>,
    egui_ctx: egui::Context,
    egui_state: egui_winit::State,
    viewport_info: egui::ViewportInfo,
    gpu: Gpu,
    app: A,
    next_repaint: Option<Instant>,
    modifiers: ModifiersState,
    group_minimized: bool,
    restore_lobby: bool,
}

impl<A: LobbyApp> ActiveHost<A> {
    fn schedule_repaint(&mut self, when: Instant) {
        self.next_repaint = Some(match self.next_repaint {
            Some(prev) => prev.min(when),
            None => when,
        });
    }

    fn drawable(&self) -> bool {
        self.window.is_visible().unwrap_or(true) && !self.window.is_minimized().unwrap_or(false)
    }

    fn paste_text(&mut self) {
        let contents = crate::clipboard::get_text();
        if let Some(contents) = contents.filter(|text| !text.is_empty()) {
            self.egui_state.egui_input_mut().events.push(egui::Event::Paste(contents.replace("\r\n", "\n")));
        }
    }

    fn paint(&mut self, event_loop: &ActiveEventLoop) {
        let size = self.window.inner_size();
        if size.width == 0 || size.height == 0 {
            return;
        }
        self.gpu.resize(size.width, size.height);
        MAXIMIZED.store(self.window.is_maximized(), Ordering::Relaxed);

        egui_winit::update_viewport_info(&mut self.viewport_info, &self.egui_ctx, &self.window, false);
        let mut raw_input = self.egui_state.take_egui_input(&self.window);
        raw_input.viewports.insert(ViewportId::ROOT, self.viewport_info.clone());

        let bg = self.app.bg_ambient();
        let app = &mut self.app;
        let mut full_output = self.egui_ctx.run_ui(raw_input, |ui| {
            paint_ambient(ui.ctx(), &bg);
            app.ui(ui);
        });

        full_output.platform_output.commands.retain_mut(|command| match command {
            egui::OutputCommand::CopyText(text) => {
                if let Err(err) = crate::clipboard::set_text(std::mem::take(text)) {
                    crate::log!("lobby clipboard copy: {err:#}");
                }
                false
            }
            egui::OutputCommand::OpenUrl(open) => {
                if (open.url.starts_with("http://") || open.url.starts_with("https://"))
                    && let Err(err) = crate::doctor::open_shell_target(&open.url)
                {
                    crate::log!("lobby open link: {err:#}");
                }
                false
            }
            egui::OutputCommand::CopyImage(_) => true,
        });

        self.egui_state.handle_platform_output_with_event_loop(&self.window, event_loop, full_output.platform_output);

        let mut actions = Vec::new();
        let mut repaint_delay = Duration::MAX;
        if let Some(root) = full_output.viewport_output.get(&ViewportId::ROOT) {
            repaint_delay = root.repaint_delay;
            egui_winit::process_viewport_commands(&self.egui_ctx, &mut self.viewport_info, root.commands.iter().cloned(), &self.window, &mut actions);
        }
        for action in actions {
            match action {
                egui_winit::ActionRequested::Cut => self.egui_state.egui_input_mut().events.push(egui::Event::Cut),
                egui_winit::ActionRequested::Copy => self.egui_state.egui_input_mut().events.push(egui::Event::Copy),
                egui_winit::ActionRequested::Paste => self.paste_text(),
                egui_winit::ActionRequested::Screenshot(_) => {}
            }
        }

        let ppp = full_output.pixels_per_point;
        let prims = self.egui_ctx.tessellate(full_output.shapes, ppp);
        let clear = if bg.solid { [bg.base[0], bg.base[1], bg.base[2], 1.0] } else { self.app.clear_color() };
        self.gpu.paint(clear, ppp, &full_output.textures_delta, &prims);

        if repaint_delay == Duration::ZERO {
            self.schedule_repaint(Instant::now());
        } else if repaint_delay < Duration::from_secs(3600) {
            self.schedule_repaint(Instant::now() + repaint_delay);
        }
    }

    fn set_group_minimized(&mut self, minimize: bool) {
        if self.group_minimized == minimize {
            return;
        }
        self.group_minimized = minimize;
        if minimize {
            self.restore_lobby = self.drawable();
            if self.restore_lobby {
                self.app.on_focus_lost();
                self.window.set_minimized(true);
            }
        } else if std::mem::take(&mut self.restore_lobby) {
            self.window.set_minimized(false);
            self.window.request_redraw();
        }
        tray::set_group_minimized(minimize);
    }

    fn show(&mut self) {
        self.set_group_minimized(false);
        self.window.set_visible(true);
        self.window.set_minimized(false);
        self.window.focus_window();
        activate_app();
        self.window.request_redraw();
    }
}

/// Brings this app to the front (a menu bar item click does not).
fn activate_app() {
    if let Some(mtm) = objc2::MainThreadMarker::new() {
        #[allow(deprecated)]
        objc2_app_kit::NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
    }
}

/// Clicking the Dock icon while the window is hidden shows it again: the app
/// becomes active then (winit does not pass `applicationShouldHandleReopen`).
fn watch_activation() {
    use objc2_foundation::{NSNotification, NSNotificationCenter, NSString};
    let block = block2::RcBlock::new(|_n: std::ptr::NonNull<NSNotification>| {
        if !tray::want_visible() {
            tray::show();
        }
    });
    let center = NSNotificationCenter::defaultCenter();
    let token = unsafe {
        center.addObserverForName_object_queue_usingBlock(
            Some(&NSString::from_str("NSApplicationDidBecomeActiveNotification")),
            None,
            None,
            &block,
        )
    };
    std::mem::forget(token);
}

struct Runner<A: LobbyApp, F: FnOnce(&egui::Context, usize) -> A> {
    cfg: Config,
    proxy: EventLoopProxy<UserEvent>,
    init: Option<F>,
    host: Option<ActiveHost<A>>,
    init_err: Option<anyhow::Error>,
}

impl<A: LobbyApp, F: FnOnce(&egui::Context, usize) -> A> Runner<A, F> {
    fn create_host(&mut self, event_loop: &ActiveEventLoop) -> Result<ActiveHost<A>> {
        let attrs = Window::default_attributes()
            .with_title(self.cfg.title)
            .with_inner_size(LogicalSize::new(self.cfg.inner_size[0], self.cfg.inner_size[1]))
            .with_min_inner_size(LogicalSize::new(self.cfg.min_inner_size[0], self.cfg.min_inner_size[1]))
            .with_theme(Some(winit_theme()))
            .with_visible(false)
            .with_titlebar_transparent(true)
            .with_title_hidden(true)
            .with_fullsize_content_view(true);
        let window = Arc::new(event_loop.create_window(attrs).context("create lobby window")?);
        let gpu = Gpu::new(window.clone())?;

        let egui_ctx = egui::Context::default();
        let proxy = self.proxy.clone();
        egui_ctx.set_request_repaint_callback(move |info| {
            let when = Instant::now().checked_add(info.delay).unwrap_or_else(Instant::now);
            let _ = proxy.send_event(UserEvent::RequestRepaint { when });
        });
        let max_side = gpu.device.limits().max_texture_dimension_2d as usize;
        let egui_state = egui_winit::State::new(
            egui_ctx.clone(),
            ViewportId::ROOT,
            event_loop,
            Some(window.scale_factor() as f32),
            Some(winit_theme()),
            Some(max_side),
        );
        let mut viewport_info = egui::ViewportInfo::default();
        egui_winit::update_viewport_info(&mut viewport_info, &egui_ctx, &window, true);

        let init = self.init.take().expect("init called once");
        let app = init(&egui_ctx, 0);

        if let Some(mtm) = objc2::MainThreadMarker::new() {
            tray::install(mtm);
        }
        watch_activation();

        let mut host = ActiveHost {
            window,
            egui_ctx,
            egui_state,
            viewport_info,
            gpu,
            app,
            next_repaint: None,
            modifiers: ModifiersState::empty(),
            group_minimized: false,
            restore_lobby: false,
        };
        // The first frame while hidden, so the window appears already drawn.
        host.paint(event_loop);
        if !self.cfg.hidden || tray::want_visible() {
            host.show();
        }
        Ok(host)
    }
}

impl<A: LobbyApp, F: FnOnce(&egui::Context, usize) -> A> ApplicationHandler<UserEvent> for Runner<A, F> {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.host.is_some() {
            return;
        }
        match self.create_host(event_loop) {
            Ok(host) => self.host = Some(host),
            Err(e) => {
                self.init_err = Some(e);
                event_loop.exit();
            }
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: UserEvent) {
        let Some(host) = self.host.as_mut() else {
            return;
        };
        match event {
            UserEvent::RequestRepaint { when } => host.schedule_repaint(when),
            UserEvent::Tray(tray::Cmd::Show) => host.show(),
            UserEvent::Tray(tray::Cmd::Hide) => {
                host.restore_lobby = false;
                host.window.set_visible(false);
            }
            UserEvent::Tray(tray::Cmd::ToggleGroup) => host.set_group_minimized(!host.group_minimized),
            UserEvent::Tray(tray::Cmd::Restore) => {
                if host.group_minimized {
                    host.set_group_minimized(false);
                } else {
                    // A previous lobby may have exited before broadcasting restore.
                    tray::set_group_minimized(false);
                }
            }
            UserEvent::Refresh => {
                host.window.set_theme(Some(winit_theme()));
                host.schedule_repaint(Instant::now());
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        let Some(host) = self.host.as_mut() else {
            return;
        };
        match event {
            WindowEvent::CloseRequested => host.app.on_close(&host.egui_ctx),
            WindowEvent::RedrawRequested => {
                host.next_repaint = None;
                host.paint(event_loop);
            }
            WindowEvent::ModifiersChanged(m) => {
                host.modifiers = m.state();
                let _ = host.egui_state.on_window_event(&host.window, &event);
            }
            WindowEvent::Focused(false) => {
                host.app.on_focus_lost();
                host.modifiers = ModifiersState::empty();
                CONSUMED.set(None);
                let _ = host.egui_state.on_window_event(&host.window, &event);
                host.schedule_repaint(Instant::now());
            }
            WindowEvent::KeyboardInput { event: ref k, is_synthetic, .. }
                if record_event(k, host.modifiers, is_synthetic) =>
            {
                host.schedule_repaint(Instant::now());
            }
            // ⌘W closes the window (to the menu bar), as everywhere on a Mac.
            WindowEvent::KeyboardInput { event: ref k, .. }
                if k.state == ElementState::Pressed
                    && host.modifiers.super_key()
                    && matches!(&k.logical_key, Key::Character(c) if c.eq_ignore_ascii_case("w")) =>
            {
                host.app.on_close(&host.egui_ctx);
            }
            other => {
                let resp = host.egui_state.on_window_event(&host.window, &other);
                if let WindowEvent::KeyboardInput { event: key, is_synthetic: false, .. } = &other
                    && key.state == ElementState::Pressed
                {
                    let modifiers = host.egui_state.egui_input().modifiers;
                    let paste = match &key.logical_key {
                        Key::Named(NamedKey::Paste) => true,
                        logical => modifiers.command && match logical {
                            Key::Character(text) => egui::Key::from_name(text).map_or(
                                key.physical_key == PhysicalKey::Code(KeyCode::KeyV),
                                |key| key == egui::Key::V,
                            ),
                            Key::Unidentified(_) | Key::Dead(_) => key.physical_key == PhysicalKey::Code(KeyCode::KeyV),
                            _ => false,
                        },
                    };
                    if paste {
                        host.paste_text();
                    }
                }
                if resp.repaint || matches!(other, WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. }) {
                    host.schedule_repaint(Instant::now());
                }
            }
        }
    }

    fn device_event(&mut self, _event_loop: &ActiveEventLoop, _id: DeviceId, event: DeviceEvent) {
        let Some(host) = self.host.as_mut() else {
            return;
        };
        if let DeviceEvent::MouseMotion { delta } = event
            && host.egui_state.on_mouse_motion(delta)
        {
            host.schedule_repaint(Instant::now());
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let Some(host) = self.host.as_mut() else {
            return;
        };
        tray::set_drawable(host.drawable());
        if let Some(when) = host.next_repaint
            && when <= Instant::now()
        {
            host.next_repaint = None;
            if host.drawable() {
                host.window.request_redraw();
            }
        }
        event_loop.set_control_flow(match host.next_repaint {
            Some(when) => ControlFlow::WaitUntil(when),
            None => ControlFlow::Wait,
        });
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        if let Some(host) = self.host.as_mut() {
            host.app.on_exit();
            host.set_group_minimized(false);
            let _ = tray::set_boss_key(None);
        }
        // ⌘Q (the app menu's Quit): end the sessions with a reason first.
        tray::quit();
    }
}

pub fn run<A, F>(cfg: Config, init: F) -> Result<()>
where
    A: LobbyApp,
    F: FnOnce(&egui::Context, usize) -> A,
{
    let event_loop = EventLoop::<UserEvent>::with_user_event().build().context("EventLoop::build")?;
    let proxy = event_loop.create_proxy();
    let _ = PROXY.set(std::sync::Mutex::new(proxy.clone()));
    tray::set_host(|c| send(UserEvent::Tray(c)));
    let mut runner = Runner { cfg, proxy, init: Some(init), host: None, init_err: None };
    event_loop.run_app(&mut runner).context("EventLoop::run_app")?;
    if let Some(err) = runner.init_err {
        return Err(err);
    }
    Ok(())
}
