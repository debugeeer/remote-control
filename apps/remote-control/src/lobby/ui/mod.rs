//! The lobby window (egui), drawn after `docs/devices-mockup.html`: this
//! computer and the page switch on the left, a page on the right. The
//! devices page: copying this computer's connection code, a field for the
//! other side's, then 我的电脑, 信任设备 and 临时设备 (`devices-and-relay.md`
//! 3). The settings page: grouped lines, Windows 11 style. Messages come
//! and go as toasts at the top of the page; deleting a code or a relay can
//! be taken back while its toast shows (the request goes out when the
//! toast is gone), deleting a device is asked first. It only draws
//! `backend::Snap` and calls `Backend`.

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use egui::{
    self, Align, Align2, Color32, CornerRadius, FontData, FontFamily, FontId, Frame, Galley, Id, Layout, Margin,
    Order, Pos2, Rect, RectAlign, RichText, Sense, Shadow, Stroke, StrokeKind, TextEdit, UiBuilder, Vec2, WidgetInfo,
    WidgetType, pos2, text::{LayoutJob, TextFormat}, vec2,
};
use iroh::EndpointId;
use rc_ident::conn_code::ConnCode;
#[cfg(windows)]
use windows::Win32::{
    Foundation::HWND,
    UI::WindowsAndMessaging::{
        SPI_GETWHEELSCROLLLINES, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
    },
};
/// macOS: the lobby window as the host knows it (unused but for the clipboard's signature).
#[cfg(not(windows))]
type HWND = usize;

use super::{
    backend::{self, Ask, Backend, Dev, SessionInfo, SessionState, Snap, Status, Tone, Undoable},
    host, qr,
};
use crate::{
    files::api::{FileCommand, FileUiEvent, TransferSnapshot, TransferState},
    i18n::{self, LangPref, is_en, tr},
    meet,
    net::PathKind,
    theme::{self, ThemePref},
};

mod chrome;
mod devices;
mod doctor;
mod card_files;
#[cfg(target_os = "macos")]
#[path = "../../mac/lobby_permissions.rs"]
mod mac_permissions;
mod palette;
mod remote_admin;
mod settings;
mod widgets;

use self::{
    card_files::TextSendModal,
    chrome::*,
    devices::*,
    doctor::*,
    palette::*,
    remote_admin::*,
    widgets::*,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Devices,
    Settings,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsTarget {
    SelfName,
    NetCheck,
    Relays,
    Vdisplay,
}

struct Toast {
    pub(super) id: u64,
    pub(super) tone: Tone,
    pub(super) text: String,
    /// 撤回 takes back the pending deletion with this id.
    pub(super) undo: Option<u64>,
    pub(super) life: f32,
    /// Seconds shown without the pointer on it.
    pub(super) shown: f32,
    /// The frame that last counted `shown`, and whether the pointer was on it then.
    pub(super) last_tick: Instant,
    pub(super) hovered: bool,
    pub(super) born: Instant,
    pub(super) closing: Option<Instant>,
    /// 撤回 was used (the deletion is not carried out then).
    pub(super) acted: bool,
}

/// What the banners showed last, so they can fold away with their text.
#[derive(Default)]
struct Cards {
    pub(super) trouble: String,
    pub(super) busy: String,
    pub(super) hosting: String,
    pub(super) asking: String,
}

/// A device to delete once the user says so.
#[derive(Clone)]
struct Confirm {
    pub(super) id: EndpointId,
    pub(super) name: String,
    /// The other side can be told now.
    pub(super) there: bool,
}

#[derive(Clone, Default)]
enum UpdatePhase {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Available(crate::update::Manifest),
    Downloading {
        version: String,
        done: u64,
        total: Option<u64>,
    },
    ReadyToApply(std::path::PathBuf, String),
    Error(String),
}

#[derive(Clone, Default)]
struct SelfUpdate {
    pub(super) state: Arc<Mutex<UpdatePhase>>,
}

impl SelfUpdate {
    fn snapshot(&self) -> UpdatePhase {
        self.state.lock().unwrap().clone()
    }

    fn take_ready(&self) -> Option<(std::path::PathBuf, String)> {
        let mut s = self.state.lock().unwrap();
        if let UpdatePhase::ReadyToApply(path, ver) = &*s {
            let out = (path.clone(), ver.clone());
            *s = UpdatePhase::Idle;
            Some(out)
        } else {
            None
        }
    }

    fn fail(&self, msg: String) {
        *self.state.lock().unwrap() = UpdatePhase::Error(msg);
    }

    fn handle_spawn(&self, ctx: &egui::Context, result: std::io::Result<std::thread::JoinHandle<()>>) {
        if let Err(err) = result {
            self.fail(err.to_string());
            ctx.request_repaint();
        }
    }

    fn start_check(&self, ctx: &egui::Context) {
        if super::backend::PREVIEW {
            self.fail(tr("预览版不检查更新", "The preview does not check for updates").into());
            ctx.request_repaint();
            return;
        }
        {
            let mut s = self.state.lock().unwrap();
            if matches!(*s, UpdatePhase::Checking | UpdatePhase::Downloading { .. } | UpdatePhase::ReadyToApply(..)) {
                return;
            }
            *s = UpdatePhase::Checking;
        }
        ctx.request_repaint();
        let state = self.state.clone();
        let worker_ctx = ctx.clone();
        let result = std::thread::Builder::new().name("update-check".into()).spawn(move || {
            let next = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => match rt.block_on(crate::update::check()) {
                    Ok(crate::update::CheckResult::UpToDate { .. }) => UpdatePhase::UpToDate,
                    Ok(crate::update::CheckResult::Available(m)) => UpdatePhase::Available(m),
                    Err(e) => UpdatePhase::Error(format!("{e:#}")),
                },
                Err(e) => UpdatePhase::Error(format!("{e:#}")),
            };
            *state.lock().unwrap() = next;
            worker_ctx.request_repaint();
        });
        self.handle_spawn(ctx, result);
    }

    fn start_download(&self, ctx: &egui::Context, manifest: crate::update::Manifest) {
        let version = manifest.version.trim().trim_start_matches('v').to_string();
        {
            let mut s = self.state.lock().unwrap();
            if matches!(*s, UpdatePhase::Downloading { .. } | UpdatePhase::ReadyToApply(..)) {
                return;
            }
            *s = UpdatePhase::Downloading { version: version.clone(), done: 0, total: None };
        }
        ctx.request_repaint();
        let state = self.state.clone();
        let worker_ctx = ctx.clone();
        let result = std::thread::Builder::new().name("update-dl".into()).spawn(move || {
            let mut last_repaint = Instant::now();
            let next = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => match rt.block_on(crate::update::download_and_stage(&manifest, |done, total| {
                    *state.lock().unwrap() = UpdatePhase::Downloading {
                        version: version.clone(),
                        done,
                        total,
                    };
                    if last_repaint.elapsed() >= Duration::from_millis(80) || Some(done) == total {
                        last_repaint = Instant::now();
                        worker_ctx.request_repaint();
                    }
                })) {
                    Ok(path) => UpdatePhase::ReadyToApply(path, version.clone()),
                    Err(e) => UpdatePhase::Error(format!("{e:#}")),
                },
                Err(e) => UpdatePhase::Error(format!("{e:#}")),
            };
            *state.lock().unwrap() = next;
            worker_ctx.request_repaint();
        });
        self.handle_spawn(ctx, result);
    }
}


struct QrPop {
    pub(super) code: String,
    pub(super) matrix: qr::QrCode,
    pub(super) split_rect: Rect,
    pub(super) opened_at: Instant,
    pub(super) fresh_at: Instant,
    pub(super) copied_text_at: Option<Instant>,
    pub(super) copied_img_at: Option<Instant>,
    pub(super) seen_in_snap: bool,
    pub(super) just_opened: bool,
}

pub struct App {
    pub(super) hwnd: HWND,
    pub(super) b: Backend,
    page: Page,
    hotkeys: Option<crate::hotkeys::Hotkeys>,
    hotkeys_load_failed: bool,
    recording: Option<crate::hotkeys::Action>,
    hotkeys_open: bool,
    pub(super) paste: String,
    pub(super) copied: Option<Instant>,
    qr: Option<QrPop>,
    toasts: Vec<Toast>,
    pub(super) next_id: u64,
    /// The node's notice already shown.
    pub(super) seen_notice: Option<String>,
    cards: Cards,
    /// 「以后」 on the banner saying so, until the window closes.
    pub(super) update_later: bool,
    /// 「不再提示」 on the Windows transparency-effects banner (also persisted in settings).
    pub(super) trans_tip_dismissed: bool,
    #[cfg(target_os = "macos")]
    permissions: mac_permissions::PermissionGuide,
    pub(super) renaming: Option<(EndpointId, String)>,
    /// The unreachable device whose explanation is open.
    pub(super) why: Option<EndpointId>,
    confirm: Option<Confirm>,
    text_send: Option<TextSendModal>,
    incoming_text: Option<(String, String)>,
    /// The name in the settings while it is edited.
    pub(super) name: String,
    pub(super) saved: Option<Instant>,
    pub(super) adding_relay: bool,
    pub(super) relay_paste: String,
    pub(super) relay_probe_at: Option<Instant>,
    pub(super) page_anim: Option<Instant>,
    pub(super) scroll_to_dev: Option<EndpointId>,
    pub(super) highlight_dev: Option<(EndpointId, Instant)>,
    scroll_to_settings: Option<SettingsTarget>,
    highlight_settings: Option<(SettingsTarget, Instant)>,
    pub(super) focus_name: bool,
    pub(super) skill_state: crate::term::SkillState,
    self_update: SelfUpdate,
    net_check: NetCheck,
    /// 只被控 in this frame's snapshot: no way of controlling other devices.
    pub(super) host_only: bool,
    /// 远程运维与批量部署 UI 开关（默认隐藏，通过 `remote-control set fleet on` 开启）。
    pub(super) fleet_mode: bool,
    pub(super) vdisp_info_open: bool,
    pub(super) vdisp_err_open: bool,
    pub(super) vdisp_add_open: bool,
    pub(super) vdisp_w: String,
    pub(super) vdisp_h: String,
    pub(super) vdisp_hz: String,
    pub(super) vdisp_form_init: bool,
    pub(super) theme_diy_open: bool,
    pub(super) theme_save_due: Option<(theme::ThemeAxes, Instant)>,
    pub(super) hosting_active: bool,
    file_picker: Option<(Option<EndpointId>, card_files::PickResult)>,
    file_jobs: std::collections::HashMap<EndpointId, Vec<TransferSnapshot>>,
    remote_cfg: Option<RemoteConfigModal>,
    pub(super) remote_cfg_generation: u64,
    admin_events: Arc<Mutex<Vec<RemoteAdminEvent>>>,
    remote_update: std::sync::Weak<RemoteUpdateJob>,
    deploy_opts: DeployExportOpts,
}

/// `hidden`: started at sign-in, with only the icon in the tray.
pub fn run(b: Backend, hidden: bool) -> anyhow::Result<()> {
    host::run(
        host::Config {
            // The preview's own title: nothing that looks for the real lobby's window finds it.
            title: if super::backend::PREVIEW { "Remote Control 预览" } else { "Remote Control" },
            // The demo's window, title bar included (it is drawn here).
            inner_size: [940.0, 624.0],
            min_inner_size: [720.0, 496.0],
            hidden,
        },
        move |ctx, hwnd| {
            setup(ctx);
            let repaint_ctx = ctx.clone();
            b.on_change(move || repaint_ctx.request_repaint());
            App {
                hwnd,
                b,
                page: Page::Devices,
                hotkeys: None,
                hotkeys_load_failed: false,
                recording: None,
                hotkeys_open: false,
                paste: String::new(),
                copied: None,
                qr: None,
                toasts: Vec::new(),
                next_id: 1,
                seen_notice: None,
                cards: Cards::default(),
                renaming: None,
                why: None,
                confirm: None,
                text_send: None,
                incoming_text: None,
                name: String::new(),
                saved: None,
                adding_relay: false,
                relay_paste: String::new(),
                update_later: false,
                trans_tip_dismissed: false,
                #[cfg(target_os = "macos")]
                permissions: mac_permissions::PermissionGuide::default(),
                relay_probe_at: None,
                page_anim: None,
                scroll_to_dev: None,
                highlight_dev: None,
                scroll_to_settings: None,
                highlight_settings: None,
                focus_name: false,
                skill_state: crate::term::skill_state(),
                self_update: SelfUpdate::default(),
                net_check: NetCheck::default(),
                host_only: false,
                fleet_mode: false,
                vdisp_info_open: false,
                vdisp_err_open: false,
                vdisp_add_open: false,
                vdisp_w: "1920".into(),
                vdisp_h: "1080".into(),
                vdisp_hz: "60".into(),
                vdisp_form_init: false,
                theme_diy_open: false,
                theme_save_due: None,
                hosting_active: false,
                file_picker: None,
                file_jobs: Default::default(),
                remote_cfg: None,
                remote_cfg_generation: 0,
                admin_events: Arc::new(Mutex::new(Vec::new())),
                remote_update: Default::default(),
                deploy_opts: DeployExportOpts::default(),
            }
        },
    )
    .map_err(|e| anyhow::anyhow!("lobby window: {e}"))
}


impl host::LobbyApp for App {
    /// Under everything: the window's tint over the backdrop, or its solid
    /// colour where there is none; premultiplied.
    fn clear_color(&self) -> [f32; 4] {
        if glass() { pal().tint } else { pal().solid }.to_normalized_gamma_f32()
    }

    fn bg_ambient(&self) -> host::BgAmbient {
        let axes = theme::axes().clamped();
        let light = theme::light();
        let solid = !glass();
        let d = theme::derive_theme(axes, light);
        let to_f32 = |c: [u8; 3]| [c[0] as f32 / 255.0, c[1] as f32 / 255.0, c[2] as f32 / 255.0];
        if !d.tinted {
            let base = if solid {
                let s = if light { LIGHT.solid } else { DARK.solid };
                [s.r() as f32 / 255.0, s.g() as f32 / 255.0, s.b() as f32 / 255.0]
            } else if light {
                [0xf8 as f32 / 255.0, 0xf9 as f32 / 255.0, 0xfc as f32 / 255.0]
            } else {
                [0x0a as f32 / 255.0, 0x0c as f32 / 255.0, 0x14 as f32 / 255.0]
            };
            return host::BgAmbient {
                c1: base,
                c2: base,
                c3: base,
                base,
                base_alpha: if solid { 1.0 } else { 0.30 },
                glow_boost: 0.0,
                angle_rad: 0.0,
                vivid: 0.0,
                style: axes.style.to_u8() as u32,
                solid,
                motion_speed: 0.0,
                animate: false,
            };
        }
        let v = axes.vivid as f32 / 100.0;
        let base_alpha = if solid {
            1.0
        } else if light {
            0.28 + 0.10 * v
        } else {
            0.30 + 0.11 * v
        };
        let glow_boost = (if solid { 0.46 } else { 0.36 }) * v.powf(0.9);
        let motion_speed = if axes.motion == 0 { 0.0 } else { 0.18 + (axes.motion as f32 / 100.0) * 1.15 };
        let animate = axes.motion > 0 && axes.vivid > 3 && self.b.sessions().is_empty() && !self.hosting_active;
        host::BgAmbient {
            c1: to_f32(d.c1),
            c2: to_f32(d.c2),
            c3: to_f32(d.c3),
            base: to_f32(if solid { d.solid_base } else { d.base_tint }),
            base_alpha,
            glow_boost,
            angle_rad: (axes.angle as f32 - 90.0).to_radians(),
            vivid: v,
            style: axes.style.to_u8() as u32,
            solid,
            motion_speed,
            animate,
        }
    }

    fn on_close(&mut self, ctx: &egui::Context) {
        self.cancel_hotkey_recording();
        if super::backend::PREVIEW {
            std::process::exit(0);
        }
        self.hide_to_tray(ctx);
    }

    fn on_focus_lost(&mut self) { self.cancel_hotkey_recording(); }

    fn on_exit(&mut self) {
        self.cancel_hotkey_recording();
        self.flush_theme_save();
        self.b.flush_undoables();
    }

    fn ui(&mut self, ui: &mut egui::Ui) {
        if self.page != Page::Settings {
            self.cancel_hotkey_recording();
            self.hotkeys = None;
            self.hotkeys_load_failed = false;
        }
        let ctx = ui.ctx().clone();
        if let Some((peer, rx)) = &self.file_picker {
            match rx.try_recv() {
                Ok(result) => {
                    let peer = *peer;
                    self.file_picker = None;
                    match result {
                        Ok(paths) if paths.is_empty() => {}
                        Ok(paths) => if let Some(peer) = peer {
                            self.file_request(FileCommand::Send { peer, sources: paths });
                        } else if let Some(dir) = paths[0].to_str().filter(|s| !s.contains(['\t', '\n', '\r'])) {
                            self.b.act(&format!("set-file-save-dir\t{dir}"));
                        } else {
                            self.toast(Tone::Err, tr("无法保存该路径", "Unsupported folder path"));
                        },
                        Err(e) => self.toast(Tone::Err, e.to_string()),
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.file_picker = None,
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        // Windows switched between light and dark since the last frame.
        static STYLED_LIGHT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        let light = theme::light();
        if STYLED_LIGHT.swap(light, std::sync::atomic::Ordering::Relaxed) != light || ctx.theme() != if light { egui::Theme::Light } else { egui::Theme::Dark } {
            apply_theme(&ctx);
        }
        if let Some((axes, at)) = self.theme_save_due {
            if at.elapsed() >= Duration::from_millis(220) {
                self.theme_save_due = None;
                self.b.set_theme_axes(axes);
            } else {
                ctx.request_repaint_after(Duration::from_millis(60));
            }
        }
        // The preview's demo states, on keys (F6: incoming consent, F8: host control capsule).
        #[cfg(feature = "preview")]
        if ctx.input(|i| i.key_pressed(egui::Key::F6)) {
            self.b.preview_incoming("台式机");
        }
        #[cfg(feature = "preview")]
        if ctx.input(|i| i.key_pressed(egui::Key::F8)) {
            self.b.preview_ctlbar("台式机");
        }
        let snap = self.b.snap();
        self.host_only = snap.host_only;
        self.fleet_mode = snap.fleet_mode;
        self.hosting_active = snap.hosting.is_some();
        self.take_notices(&snap);
        for event in self.b.take_file_events(self.incoming_text.is_some()) {
            match event {
                FileUiEvent::Text { from, text } => self.incoming_text = Some((from, text)),
                FileUiEvent::Error { message, .. } => self.toast(Tone::Err, message),
                FileUiEvent::Jobs { peer, jobs } => {
                    let previous = self.file_jobs.entry(peer).or_default();
                    let sent = jobs.iter().any(|j| matches!(j.state, TransferState::Complete) &&
                        !previous.iter().any(|old| old.id == j.id && matches!(old.state, TransferState::Complete)));
                    *previous = jobs;
                    if sent {
                        self.toast(Tone::Ok, tr("已送达", "Delivered"));
                    }
                }
            }
        }
        if let Some(res) = self.net_check.take_fix_done() {
            match res {
                Ok(msg) => {
                    self.toast(Tone::Ok, msg);
                    self.start_net_check(&ctx, &snap, None, None);
                }
                Err(err) => {
                    self.toast(Tone::Warn, err);
                }
            }
        }
        let drained: Vec<_> = self
            .admin_events
            .lock()
            .map(|mut evs| evs.drain(..).collect())
            .unwrap_or_default();
        for ev in drained {
            if !ev.is_current(self.remote_cfg_generation) {
                continue;
            }
            match ev {
                RemoteAdminEvent::Toast { tone, text } => self.toast(tone, text),
                RemoteAdminEvent::ConfigLoaded { id, result, .. } => {
                    if let Some(m) = self.remote_cfg.as_mut().filter(|m| m.id == id) {
                        m.loading = false;
                        match result {
                            Ok(text) => {
                                m.error = None;
                                m.relays.clear();
                                for line in text.lines() {
                                    let Some((k, v)) = line.split_once('=') else { continue };
                                    let v = v.trim();
                                    match k.trim() {
                                        "version" => m.version = v.to_string(),
                                        "service" => m.service = v == "1",
                                        "relay" if !v.is_empty() => m.relays.push(v.to_string()),
                                        "relay_primary" => m.relay_primary = v == "1",
                                        "public_relays" => m.public_relays = v != "0",
                                        "lan_visible" => m.lan_visible = v != "0",
                                        "boot_online" => m.boot_online = v != "0",
                                        "lock_control" => m.lock_control = v != "0",
                                        "stay_awake" => m.stay_awake = v != "0",
                                        "host_only" => m.host_only = v == "1",
                                        _ => {}
                                    }
                                }
                            }
                            Err(err) => m.error = Some(err),
                        }
                    }
                }
                RemoteAdminEvent::ConfigSaved { id, result, .. } => {
                    if let Some(m) = self.remote_cfg.as_mut().filter(|m| m.id == id) {
                        m.saving = false;
                        match result {
                            Ok(_) => {
                                let dev_name = m.name.clone();
                                self.remote_cfg = None;
                                let msg = if is_en() {
                                    format!("Updated remote config for \"{dev_name}\"")
                                } else {
                                    format!("已更新「{dev_name}」的远程配置")
                                };
                                self.toast(Tone::Ok, msg);
                            }
                            Err(err) => m.error = Some(err),
                        }
                    }
                }
            }
        }
        if let Some((stage, expected_ver)) = self.self_update.take_ready() {
            let controlling_others = !self.b.sessions().is_empty();
            let being_controlled = snap.hosting.is_some();
            if controlling_others {
                let msg = tr("当前正在远控其他设备，请先关闭远控窗口后再更新", "Close active viewer windows before updating");
                self.self_update.fail(msg.into());
                self.toast(Tone::Warn, msg);
            } else {
                let svc = self.b.service_installed() && !self.b.service_other();
                if being_controlled
                    && let Err(e) = crate::update::can_apply_unattended(svc)
                {
                    let msg = format!("{e:#}");
                    self.self_update.fail(msg.clone());
                    self.toast(Tone::Warn, msg);
                } else if let Err(e) = crate::update::spawn_apply_for_attempt(&stage, svc, true, Some(&expected_ver), None, None) {
                    let msg = format!("{e:#}");
                    self.self_update.fail(msg.clone());
                    self.toast(Tone::Err, msg);
                } else {
                    self.b.prepare_for_self_update();
                    crate::goaway::done();
                    std::process::exit(0);
                }
            }
        }
        if self.confirm.is_none() && self.text_send.is_none() {
            self.paste_anywhere(&ctx);
        }
        let esc = ctx.memory(|m| m.focused().is_none()) && ctx.input(|i| i.key_pressed(egui::Key::Escape));
        if esc && self.remote_cfg.is_some() {
            self.remote_cfg = None;
        } else if esc && self.confirm.is_some() {
            self.confirm = None;
        } else if esc && self.qr.is_some() {
            self.qr = None;
        } else if esc && self.page == Page::Settings {
            self.set_page(Page::Devices);
        }
        if self.page != Page::Devices {
            self.renaming = None;
            self.qr = None;
        }

        egui::Panel::top("chrome-title")
            .resizable(false)
            .show_separator_line(false)
            .exact_size(host::CAPTION_H)
            .frame(Frame::NONE)
            .show(ui, chrome_titlebar);
        egui::Panel::left("me")
            .resizable(false)
            .show_separator_line(false)
            .exact_size(240.0)
            .frame(Frame::new().inner_margin(Margin { left: 12, right: 12, top: 4, bottom: 14 }))
            .show(ui, |ui| self.left(ui, &snap));
        // The cards lie on the window's tint, no sheet under them
        // (`lobby7.css`); `.scroll` pads them 18 / 26 / 26 / 14.
        let layer = Frame::new().inner_margin(Margin { left: 14, right: 0, top: 0, bottom: 0 });
        // A new page fades in and rises 12 points (`.scroll.page-enter`:
        // `page-in` .42 s and `rise` .5 s, both `--ease-out`), from the top.
        let (fade, rise) = match self.page_anim.map(|t0| t0.elapsed().as_secs_f32()) {
            Some(s) if s < 0.5 => {
                ctx.request_repaint();
                let b = chrome_ease_out(s / 0.5);
                (chrome_ease_out((s / 0.42).min(1.0)) * b, 12.0 * (1.0 - b))
            }
            Some(_) => {
                self.page_anim = None;
                (1.0, 0.0)
            }
            None => (1.0, 0.0),
        };
        let on_devices = self.page == Page::Devices;
        let page_changed = ctx.data_mut(|d| {
            let was = d.get_temp::<bool>(Id::new("chrome-page"));
            d.insert_temp(Id::new("chrome-page"), on_devices);
            was.is_some_and(|was| was != on_devices)
        });
        let content = egui::CentralPanel::default()
            .frame(layer)
            .show(ui, |ui| {
                let mut area = egui::ScrollArea::vertical()
                    .id_salt("chrome-scroll")
                    .auto_shrink([false, false])
                    .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                    .scroll_source(egui::scroll_area::ScrollSource {
                        scroll_bar: false,
                        drag: egui::scroll_area::DragScroll::Never,
                        mouse_wheel: true,
                    });
                if page_changed {
                    area = area.vertical_scroll_offset(0.0);
                }
                let out = area.show(ui, |ui| {
                    // The padding is inside the scrolled part, so rows scroll
                    // up to the edges.
                    ui.set_width(ui.available_width() - 26.0);
                    let lift = egui::emath::TSTransform::from_translation(vec2(0.0, rise));
                    ui.with_visual_transform(lift, |ui| {
                        if fade < 1.0 {
                            ui.multiply_opacity(fade);
                        }
                        ui.add_space(18.0);
                        match self.page {
                            Page::Devices => self.devices(ui, &snap),
                            Page::Settings => self.settings(ui, &snap),
                        }
                        ui.add_space(26.0);
                    });
                });
                chrome_scrollbar(ui, &out, page_changed);
            })
            .response
            .rect;
        self.qr_popover(&ctx, &snap);
        self.toasts(&ctx, content);
        if self.text_send.is_none() && self.confirm.is_none() && self.remote_cfg.is_none() && self.qr.is_none() {
            card_files::text_card(&ctx, &mut self.incoming_text);
        }
        self.confirm_dialog(&ctx);
        self.text_send_dialog(&ctx);
        self.remote_config_dialog(&ctx, &snap);
        ctx.request_repaint_after(Duration::from_secs(1));
    }
}

impl App {
    fn file_request(&mut self, command: FileCommand) {
        let Some(files) = self.b.file_transfer() else {
            self.toast(Tone::Err, tr("文件传输不可用", "File transfer unavailable"));
            return;
        };
        if let Err(e) = files.request(command) {
            self.toast(Tone::Err, e.to_string());
        }
    }

    fn flush_theme_save(&mut self) {
        if let Some((axes, _)) = self.theme_save_due.take() {
            self.b.set_theme_axes(axes);
        }
    }

    /// Closing the window: it goes to the tray, and counts as closed.
    fn hide_to_tray(&mut self, ctx: &egui::Context) {
        self.flush_theme_save();
        self.b.flush_undoables();
        self.toasts.clear();
        self.renaming = None;
        self.confirm = None;
        if self.text_send.take().is_some() {
            card_files::clear_text_input(ctx);
        }
        self.qr = None;
        self.update_later = false;
        super::tray::hide();
        self.b.set_visible(false);
    }

    fn new_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn toast(&mut self, tone: Tone, text: impl Into<String>) {
        self.push_toast(tone, text.into(), None);
    }

    fn push_toast(&mut self, tone: Tone, text: String, undo: Option<u64>) {
        let open = self.toasts.iter().filter(|t| t.closing.is_none()).count();
        if open >= TOASTS_MAX
            && let Some(old) = self.toasts.iter_mut().find(|t| t.closing.is_none())
        {
            // The demo takes the oldest away at once.
            let now = Instant::now();
            old.closing = Some(now.checked_sub(Duration::from_secs_f32(TOAST_OUT)).unwrap_or(now));
        }
        let id = self.new_id();
        let life = if undo.is_some() { TOAST_UNDO_LIFE } else { TOAST_LIFE };
        self.toasts.push(Toast {
            id,
            tone,
            text,
            undo,
            life,
            shown: 0.0,
            last_tick: Instant::now(),
            hovered: false,
            born: Instant::now(),
            closing: None,
            acted: false,
        });
    }

    /// Hides `what` at once and carries it out when its toast is gone,
    /// unless 撤回 was clicked.
    fn undoable(&mut self, what: Undoable, text: String) {
        let id = self.new_id();
        self.b.defer_undoable(id, what);
        self.push_toast(Tone::Info, text, Some(id));
    }

    /// Deleting a device takes effect at once, on both sides: waiting for an
    /// undo would leave the other side showing it for as long.
    fn delete(&mut self, c: Confirm) {
        if self.renaming.as_ref().is_some_and(|(id, _)| *id == c.id) {
            self.renaming = None;
        }
        self.b.act(&format!("remove\t{}", c.id));
        let msg = if is_en() {
            let there = if c.there {
                "also removed from the remote device"
            } else {
                "it will also remove this device when back online"
            };
            format!("Removed \"{}\"; {there}", c.name)
        } else {
            let there = if c.there { "已同步从对端移除本机" } else { "对端上线后将自动移除本机" };
            format!("已删除「{}」，{there}", c.name)
        };
        self.toast(Tone::Ok, msg);
    }

    fn hidden_relay(&self, url: &str) -> bool {
        self.b.has_pending_relay(url)
    }

    fn set_page(&mut self, page: Page) {
        if self.page != page {
            if page != Page::Devices {
                self.renaming = None;
            }
            if page == Page::Settings {
                self.skill_state = crate::term::skill_state();
            }
            self.page = page;
            self.page_anim = Some(Instant::now());
        }
    }

    fn jump_settings(&mut self, target: SettingsTarget) {
        self.why = None;
        self.set_page(Page::Settings);
        self.scroll_to_settings = Some(target);
        self.highlight_settings = Some((target, Instant::now()));
        if target == SettingsTarget::SelfName {
            self.focus_name = true;
        }
    }

    fn settings_highlight(&mut self, ctx: &egui::Context, target: SettingsTarget) -> f32 {
        let Some((t, at)) = self.highlight_settings else { return 0.0 };
        if t != target {
            return 0.0;
        }
        // `flash-border 1.4s var(--ease)`: from the ring and glow back to the shadow.
        let p = at.elapsed().as_secs_f32() / 1.4;
        if p >= 1.0 {
            self.highlight_settings = None;
            0.0
        } else {
            ctx.request_repaint();
            1.0 - W_EASE.at(p)
        }
    }

    /// How bright the card that was just added or moved still is
    /// (`card-flash .9s --ease`: from `brightness(1.3)` back to 1), 1 to 0.
    fn dev_highlight(&mut self, ctx: &egui::Context, id: EndpointId) -> f32 {
        let Some((hid, at)) = self.highlight_dev else { return 0.0 };
        if hid != id {
            return 0.0;
        }
        let p = at.elapsed().as_secs_f32() / 0.9;
        if p >= 1.0 {
            self.highlight_dev = None;
            0.0
        } else {
            ctx.request_repaint();
            1.0 - dev_ease(p)
        }
    }

    /// Messages of the node and of the backend become toasts.
    fn take_notices(&mut self, snap: &Snap) {
        if let Some((n, text)) = &snap.notice
            && self.seen_notice.as_ref() != Some(n)
        {
            self.seen_notice = Some(n.clone());
            self.b.act(&format!("dismiss\t{n}"));
            let remembered = text.contains("互相记住") || text.contains("remembered each other");
            let tone = if remembered { Tone::Ok } else { Tone::Warn };
            let msg = if remembered && !text.contains("我的设备") && !text.contains("My Devices") {
                if is_en() {
                    format!("{text}; if this is your own device, set it as \"My Devices\" via ···")
                } else {
                    format!("{text}；若为本人设备，可在 ··· 设为「我的设备」")
                }
            } else {
                text.clone()
            };
            self.toast(tone, msg);
        }
        for n in self.b.take_notices() {
            self.toast(n.tone, n.text);
        }
    }

    /// Ctrl+V with no text field focused: a connection code or `rc-theme:` code goes in.
    fn paste_anywhere(&mut self, ctx: &egui::Context) {
        if ctx.memory(|m| m.focused().is_some()) {
            return;
        }
        let pasted = ctx.input(|i| {
            i.events.iter().find_map(|e| match e {
                egui::Event::Paste(t) => Some(t.clone()),
                _ => None,
            })
        });
        if let Some(t) = pasted {
            let is_theme = t.trim().to_ascii_lowercase().starts_with("rc-theme:");
            if !self.host_only || is_theme {
                self.submit_code(&t);
            }
        }
    }

    fn submit_code(&mut self, text: &str) {
        if text.trim().to_ascii_lowercase().starts_with("rc-theme:") {
            match theme::ThemeAxes::parse(text) {
                Some(axes) => {
                    self.theme_save_due = None;
                    self.b.set_theme_axes(axes);
                    self.paste.clear();
                    self.toast(Tone::Ok, tr("已应用主题配色", "Theme palette applied"));
                }
                None => {
                    self.toast(Tone::Err, tr("主题码格式无效", "Invalid theme code"));
                }
            }
            return;
        }
        let line = match ConnCode::find(text) {
            Some((c, _)) => c.encode(),
            None => text.split_whitespace().collect::<Vec<_>>().join(" "),
        };
        match self.b.request(&format!("paste\t{line}")) {
            Ok(id) => {
                self.paste.clear();
                self.set_page(Page::Devices);
                let trimmed = id.trim();
                if let Ok(eid) = trimmed.parse::<EndpointId>() {
                    self.scroll_to_dev = Some(eid);
                    self.highlight_dev = Some((eid, Instant::now()));
                }
                // The card may have been there already (found on the LAN): say it went in.
                let snap = self.b.snap();
                let dev = snap.devs.iter().find(|d| d.id.to_string() == trimmed);
                let text = match dev {
                    Some(d) if matches!(d.status, Status::Online { .. }) => {
                        if is_en() {
                            format!("Added \"{}\". Click \"Control\" to start or \"Remember\" to save", d.name)
                        } else {
                            format!("已添加「{}」，点「控制」开始或点「记住」保存", d.name)
                        }
                    }
                    Some(d) => {
                        if is_en() {
                            format!("Added \"{}\", finding connection…", d.name)
                        } else {
                            format!("已添加「{}」，正在查找连接…", d.name)
                        }
                    }
                    None => tr("已提交连接码，正在查找对方…", "Connection code submitted, looking up device…").to_string(),
                };
                self.toast(Tone::Ok, text);
            }
            Err(e) => self.toast(Tone::Err, format!("{e:#}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reopened_remote_config_ignores_both_kinds_of_stale_reply() {
        let id = test_device(false, Status::Offline).id;
        for result in [Ok(String::new()), Err("late failure".into())] {
            for event in [
                RemoteAdminEvent::ConfigLoaded { id, generation: 1, result: result.clone() },
                RemoteAdminEvent::ConfigSaved { id, generation: 1, result: result.clone() },
            ] {
                assert!(!event.is_current(2));
                assert!(event.is_current(1));
            }
        }
    }

    #[test]
    fn failed_update_worker_spawn_leaves_both_busy_phases() {
        let update = SelfUpdate::default();
        let ctx = egui::Context::default();
        for phase in [
            UpdatePhase::Checking,
            UpdatePhase::Downloading { version: "test".into(), done: 0, total: None },
        ] {
            *update.state.lock().unwrap() = phase;
            update.handle_spawn(&ctx, Err(std::io::Error::other("spawn failed")));
            assert!(matches!(update.snapshot(), UpdatePhase::Error(msg) if msg == "spawn failed"));
        }
    }

    #[test]
    fn short_hosts() {
        assert_eq!(short_host("https://relay-a.example.com:7843/,https://203.0.113.7:7843/"), "relay-a");
        assert_eq!(short_host("https://203.0.113.7:7843/"), "203.0.113.7");
        assert_eq!(short_host("https://[2001:db8::7]:7843/"), "2001:db8::7");
    }

    #[test]
    fn self_form_icon_tracks_laptop_and_falls_back_when_unknown() {
        assert_eq!(self_form_icon_with(rc_proto::proto::FORM_LAPTOP, || rc_proto::proto::FORM_DESKTOP), ic::LAPTOP);
        assert_eq!(self_form_icon_with(rc_proto::proto::FORM_DESKTOP, || rc_proto::proto::FORM_LAPTOP), ic::DESKTOP);
        assert_eq!(self_form_icon_with(rc_proto::proto::FORM_UNKNOWN, || rc_proto::proto::FORM_LAPTOP), ic::LAPTOP);
        assert_eq!(self_form_icon_with(rc_proto::proto::FORM_UNKNOWN, || rc_proto::proto::FORM_DESKTOP), ic::DESKTOP);
    }

    #[test]
    fn mobile_uncontrollable_msg_distinguishes_tablet_from_phone() {
        let tablet = mobile_uncontrollable_msg(rc_proto::proto::FORM_TABLET);
        let phone = mobile_uncontrollable_msg(rc_proto::proto::FORM_PHONE);
        let unknown = mobile_uncontrollable_msg(rc_proto::proto::FORM_UNKNOWN);
        assert!(tablet.contains("平板") || tablet.contains("Tablet"));
        assert!(!tablet.contains("手机") && !tablet.contains("Phone"));
        assert!(phone.contains("手机") || phone.contains("Phone"));
        assert_eq!(unknown, phone);
    }

    fn test_device(phone: bool, status: Status) -> Dev {
        Dev {
            id: iroh::SecretKey::from_bytes(&[7u8; 32]).public(),
            listed: true,
            auto: true,
            met: "-".into(),
            status,
            on_lan: false,
            name: "Device".into(),
            ask: Ask::None,
            phone,
            platform: rc_proto::proto::PLATFORM_PC,
            form: 0,
            version: String::new(),
        }
    }

    #[test]
    fn remote_update_uses_peer_os_not_reverse_trust() {
        use rc_proto::proto::*;
        let mut d = test_device(false, Status::Online { path: PathKind::Direct, rtt_ms: 1.0 });
        for platform in [PLATFORM_PC, PLATFORM_MACOS, PLATFORM_LINUX, PLATFORM_ANDROID] {
            d.platform = platform;
            assert!(!d.can_remote_update());
        }
        d.platform = PLATFORM_WINDOWS;
        d.auto = false;
        assert!(d.can_remote_update());
        d.phone = true;
        assert!(!d.can_remote_update());
    }

    #[test]
    fn sub_line_reports_device_link_rtt_only_for_a_selected_measured_path() {
        let label = |path, rtt_ms| sub_line(&test_device(false, Status::Online { path, rtt_ms }), None).0;
        for (path, ms) in [(PathKind::None, 0.0), (PathKind::None, 255.0), (PathKind::Relay, 0.0), (PathKind::Direct, f64::NAN)] {
            let text = label(path, ms);
            assert!(!text.contains(" ms"), "{text}");
            assert!(text.contains("在线") || text.contains("Online"), "{text}");
        }
        let measured = label(PathKind::Direct, 0.4);
        assert!(measured.contains("<1 ms"), "{measured}");
        assert!(measured.contains("设备连接") || measured.contains("Device link"), "{measured}");
        assert!(label(PathKind::Relay, 124.6).contains("125 ms"));
    }

    #[test]
    fn sub_line_matches_between_phone_and_desktop() {
        for status in [
            Status::Online { rtt_ms: 12.0, path: PathKind::Direct },
            Status::Offline,
            Status::Checking,
            Status::Unreachable,
        ] {
            let desktop = sub_line(&test_device(false, status), None);
            let phone = sub_line(&test_device(true, status), None);
            assert_eq!(phone, desktop);
            assert!(!phone.0.contains("移动端") && !phone.0.contains("Mobile"));
        }
    }
}
