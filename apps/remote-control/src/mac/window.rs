//! macOS: the session window's state, shared with `view.rs` (same API as the
//! Windows `window.rs`). The AppKit window itself is in `mac/viewer.rs`.

#![allow(dead_code)]

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc, LazyLock, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::Result;

use crate::{
    keys, log,
    proto::{MonitorDesc, Msg, WIN_WATCH_LIST, WIN_WATCH_OFF, WindowDesc},
    view::CtrlTx,
};

#[allow(unused_imports)]
pub use crate::macviewer::{Handle, close, create, fullscreen, initial_client_size, picture, refresh_chrome, run_loop, toggle_fullscreen};

pub struct WindowState {
    pub ctrl: CtrlTx,
    /// Size of the streamed picture, for mapping the pointer.
    pub stream: Mutex<(u32, u32)>,
    pub closed: AtomicBool,
    /// Whether the viewer window currently has input focus (gates gamepad polling).
    pub focused: Arc<AtomicBool>,
    pub input: bool,
    pub hook_test: bool,
    pub title: Mutex<String>,
}

impl WindowState {
    pub fn new(ctrl: CtrlTx, stream: (u32, u32), input: bool, hook_test: bool) -> Arc<WindowState> {
        Arc::new(WindowState {
            ctrl,
            stream: Mutex::new(stream),
            closed: AtomicBool::new(false),
            focused: Arc::new(AtomicBool::new(input)),
            input,
            hook_test,
            title: Mutex::default(),
        })
    }
}

pub(crate) static STATE: OnceLock<Arc<WindowState>> = OnceLock::new();

static SESSION_MONITOR_DPI: LazyLock<Mutex<HashMap<String,u16>>> = LazyLock::new(Mutex::default);
static HOST_CURSOR: Mutex<Option<(u16, u16)>> = Mutex::new(None);
static HOST_CURSOR_DIRTY: AtomicBool = AtomicBool::new(false);
static CURSOR_WAKE: Mutex<Option<Arc<dyn Fn() + Send + Sync>>> = Mutex::new(None);
static CURSOR_DUMP: OnceLock<PathBuf> = OnceLock::new();
static VDRIVER: Mutex<(u8, String)> = Mutex::new((0, String::new()));
static VDISP_ERR: Mutex<Option<String>> = Mutex::new(None);
static NO_DISPLAY: AtomicBool = AtomicBool::new(false);
static PRIVACY_SCREEN: AtomicBool = AtomicBool::new(false);
static PRIVACY_ALLOWED: AtomicBool = AtomicBool::new(true);
static PRIVACY_ERR: Mutex<Option<String>> = Mutex::new(None);
static PRIVACY_REQUEST: Mutex<Option<(bool, Instant)>> = Mutex::new(None);
static MONITORS: Mutex<(usize, Vec<MonitorDesc>)> = Mutex::new((0, Vec::new()));
// A row token is only valid for the particular list from which it was built.
static REMOTE_WINDOWS: Mutex<(u64, Vec<WindowDesc>)> = Mutex::new((0, Vec::new()));
static CLOSING_DISPLAYS: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);

/// A missing shape uses the system arrow. Only CursorHidden makes it transparent.
#[derive(Default)]
pub(crate) struct Cursors {
    pub shapes: std::collections::HashMap<u32, crate::cursor::CursorImage>,
    pub current: Option<u32>,
    pub hidden: bool,
    /// Bumped on every change, so the window updates its cursor once.
    pub generation: u64,
}

pub(crate) static CURSORS: Mutex<Option<Cursors>> = Mutex::new(None);

pub(crate) enum CursorChoice {
    Arrow,
    Hidden,
    Image(crate::cursor::CursorImage),
}

impl Cursors {
    pub(crate) fn choice(&self) -> CursorChoice {
        if self.hidden {
            CursorChoice::Hidden
        } else if let Some(img) = self.current.and_then(|id| self.shapes.get(&id)) {
            CursorChoice::Image(img.clone())
        } else {
            CursorChoice::Arrow
        }
    }
}

#[test]
fn unknown_shape_does_not_hide_the_pointer() {
    let mut cursors = Cursors::default();
    assert!(matches!(cursors.choice(), CursorChoice::Arrow));
    cursors.current = Some(37);
    assert!(matches!(cursors.choice(), CursorChoice::Arrow));
    cursors.hidden = true;
    assert!(matches!(cursors.choice(), CursorChoice::Hidden));
}

pub fn set_preview_mode() {}

pub fn set_cursor_dump(dir: PathBuf) {
    let _ = CURSOR_DUMP.set(dir);
}

pub fn set_cursor_wake(cb: Arc<dyn Fn() + Send + Sync>) {
    *CURSOR_WAKE.lock().unwrap() = Some(cb);
}

/// The host's own pointer, while someone moves it there (stream position).
pub fn set_host_cursor(pos: Option<(u16, u16)>) {
    let changed = {
        let mut g = HOST_CURSOR.lock().unwrap();
        let changed = *g != pos;
        *g = pos;
        changed
    };
    if changed {
        HOST_CURSOR_DIRTY.store(true, Ordering::Relaxed);
        if let Some(cb) = CURSOR_WAKE.lock().unwrap().clone() {
            cb();
        }
    }
}

pub fn take_host_cursor_dirty() -> bool {
    HOST_CURSOR_DIRTY.swap(false, Ordering::Relaxed)
}

pub fn set_vdriver_status(status: u8, error: String) {
    *VDRIVER.lock().unwrap() = (status, error);
    crate::toolbar::refresh();
}

pub fn vdriver_status() -> (u8, String) {
    VDRIVER.lock().unwrap().clone()
}

pub fn set_vdisplay_error(msg: String) {
    // The protocol has no per-screen error ID; on an error allow an explicit retry.
    CLOSING_DISPLAYS.lock().unwrap().clear();
    *VDISP_ERR.lock().unwrap() = Some(msg);
    crate::toolbar::refresh();
}

pub fn vdisplay_error() -> Option<String> {
    VDISP_ERR.lock().unwrap().clone()
}

pub fn clear_vdisplay_error() {
    *VDISP_ERR.lock().unwrap() = None;
}

pub fn set_no_display(on: bool) {
    if NO_DISPLAY.swap(on, Ordering::SeqCst) != on {
        crate::toolbar::refresh();
    }
}

pub fn no_display() -> bool {
    NO_DISPLAY.load(Ordering::SeqCst)
}

pub fn set_privacy_screen(on: bool, error: String, allowed: bool) {
    *PRIVACY_REQUEST.lock().unwrap() = None;
    PRIVACY_SCREEN.store(on, Ordering::SeqCst);
    PRIVACY_ALLOWED.store(allowed, Ordering::SeqCst);
    *PRIVACY_ERR.lock().unwrap() = (!error.is_empty()).then_some(error);
    crate::toolbar::refresh();
}

pub fn privacy_screen() -> bool {
    PRIVACY_SCREEN.load(Ordering::SeqCst)
}

pub fn privacy_allowed() -> bool {
    PRIVACY_ALLOWED.load(Ordering::SeqCst)
}

pub fn privacy_error() -> Option<String> {
    PRIVACY_ERR.lock().unwrap().clone()
}

/// A privacy screen request the host has not answered yet (dropped after 15 s).
pub fn pending_privacy() -> Option<bool> {
    let mut request = PRIVACY_REQUEST.lock().unwrap();
    if request.is_some_and(|(_, when)| when.elapsed().as_secs() >= 15) {
        *request = None;
        *PRIVACY_ERR.lock().unwrap() = Some(crate::i18n::tr("主机尚未确认，请重试", "No confirmation from host. Try again.").into());
    }
    request.map(|(on, _)| on)
}

pub fn request_privacy_screen(on: bool) {
    if pending_privacy().is_some() {
        return;
    }
    *PRIVACY_ERR.lock().unwrap() = None;
    if STATE.get().is_some_and(|s| s.ctrl.send(Msg::SetPrivacyScreen { on }).is_ok()) {
        *PRIVACY_REQUEST.lock().unwrap() = Some((on, Instant::now()));
    }
}

pub fn clear_privacy_error() {
    *PRIVACY_ERR.lock().unwrap() = None;
}

pub fn try_send_ctrl(msg: Msg) -> bool {
    STATE.get().is_some_and(|s| !s.closed.load(Ordering::Acquire) && s.ctrl.send(msg).is_ok())
}

pub fn move_window_to_monitor(hwnd: u64, monitor: usize) {
    if input() && hwnd != 0 && monitor <= u8::MAX as usize {
        send_ctrl(Msg::MoveWindowToMonitor { hwnd, monitor: monitor as u8 });
    }
}

pub fn send_ctrl(msg: Msg) {
    if let Some(s) = STATE.get() {
        let _ = s.ctrl.send(msg);
    }
}

/// Input for the host's desktop (not sent when watching only).
pub(crate) fn send_input(msg: Msg) {
    if let Some(s) = STATE.get()
        && s.input
    {
        let _ = s.ctrl.send(msg);
    }
}

pub fn monitors_list() -> (usize, Vec<MonitorDesc>) {
    MONITORS.lock().unwrap().clone()
}

pub fn set_remote_windows(list: Vec<WindowDesc>) {
    {
        let mut snapshot = REMOTE_WINDOWS.lock().unwrap();
        snapshot.0 = snapshot.0.wrapping_add(1);
        snapshot.1 = list;
    }
    crate::toolbar::refresh();
}

pub fn remote_windows() -> Vec<WindowDesc> {
    REMOTE_WINDOWS.lock().unwrap().1.clone()
}

pub(crate) fn remote_windows_revision() -> u64 {
    REMOTE_WINDOWS.lock().unwrap().0
}

pub(crate) fn remote_windows_since(baseline: u64) -> Option<(u64, Vec<WindowDesc>)> {
    let snapshot = REMOTE_WINDOWS.lock().unwrap();
    (snapshot.0 != baseline).then(|| (snapshot.0, snapshot.1.clone()))
}

pub(crate) fn closing_displays() -> HashSet<String> {
    CLOSING_DISPLAYS.lock().unwrap().clone()
}

pub(crate) fn request_close_virtual(id: &str) {
    if id.is_empty() || !input() || crate::quality::host_mac() || is_closed() {
        return;
    }
    let (current, monitors) = monitors_list();
    if !monitors.iter().any(|m| m.is_virtual && m.id == id)
        || pending_privacy().is_some()
        || (privacy_screen() && (!other_displays_selectable(&monitors) || monitors.get(current).is_none_or(|m| m.id == id)))
    {
        return;
    }
    if !CLOSING_DISPLAYS.lock().unwrap().insert(id.to_owned()) {
        return;
    }
    clear_vdisplay_error();
    if !try_send_ctrl(Msg::VirtualDisplayClose { id: id.to_owned() }) {
        CLOSING_DISPLAYS.lock().unwrap().remove(id);
        *VDISP_ERR.lock().unwrap() = Some(crate::i18n::tr(
            "连接已断开，未发送关闭请求", "Disconnected; display closure was not sent",
        ).into());
    }
    crate::toolbar::refresh();
}

pub fn request_remote_windows(on: bool) {
    send_ctrl(Msg::WatchWindows { mode: if on { WIN_WATCH_LIST } else { WIN_WATCH_OFF } });
}

/// Other screens are selectable during privacy only when both ends allow a
/// private switch and the advertised list consists exclusively of virtual screens.
pub(crate) fn other_displays_selectable(list: &[MonitorDesc]) -> bool {
    pending_privacy().is_none()
        && (!privacy_screen()
            || (input() && privacy_allowed() && crate::view::HOST_PRIVATE_SWITCH.load(Ordering::Acquire)
                && !list.is_empty() && list.iter().all(|m| m.is_virtual)))
}

pub fn select_monitor_index(index: usize) {
    let (current, list) = monitors_list();
    if index == current || index > u8::MAX as usize || list.get(index).is_none()
        || !other_displays_selectable(&list)
    {
        return;
    }
    // Wait for a host-reported selection rather than persisting a request that might fail.
    let _ = try_send_ctrl(Msg::SelectMonitor { index: index as u8 });
}

fn remember_reported_monitor(pref: &mut crate::quality::VdisplayPref, m: &MonitorDesc) {
    if !m.id.is_empty() && (!pref.auto_privacy || m.is_virtual || pref.last_display_id.is_empty()) {
        m.id.clone_into(&mut pref.last_display_id);
    }
}

/// The host sent its display list (any thread, also before the window exists).
pub fn set_monitors(current: usize, list: &[MonitorDesc]) {
    *MONITORS.lock().unwrap() = (current, list.to_vec());
    crate::macviewer::cursor_changed();
    CLOSING_DISPLAYS.lock().unwrap().retain(|id| list.iter().any(|m| m.is_virtual && &m.id == id));
    if !list.is_empty() {
        NO_DISPLAY.store(false, Ordering::SeqCst);
        if let (Some(dev), Some(m)) = (crate::quality::current_device_id(), list.get(current)) {
            crate::quality::save_vdisp_pref(&dev, |p| remember_reported_monitor(p, m));
        }
    }
    crate::toolbar::refresh();
}

/// Asks the host for another display (hotkeys and `--script`).
pub fn pick_monitor(key: keys::MonitorKey) {
    let (current, count) = {
        let g = MONITORS.lock().unwrap();
        (g.0, g.1.len())
    };
    let index = match key {
        keys::MonitorKey::Pick(i) => i as usize,
        keys::MonitorKey::Prev => crate::monitors::cycle(current, count, -1),
        keys::MonitorKey::Next => crate::monitors::cycle(current, count, 1),
    };
    log!("asking for display {} of {count} ({key:?})", index + 1);
    select_monitor_index(index);
}

/// Follow the committed layer even while minimized; only invalidate cursor
/// geometry when the stream dimensions actually change.
pub fn set_stream(size: (u32, u32)) {
    if let Some(s) = STATE.get() {
        let mut stream = s.stream.lock().unwrap();
        if *stream == size { return; }
        *stream = size;
        drop(stream);
        log!("stream now {}x{}", size.0, size.1);
        crate::macviewer::cursor_changed();
    }
}

pub fn stream_size() -> (u32, u32) {
    STATE.get().map_or((1, 1), |s| *s.stream.lock().unwrap())
}

/// A cursor message from the host (any thread).
pub fn remote_cursor(m: Msg) {
    let mut g = CURSORS.lock().unwrap();
    let c = g.get_or_insert_with(Cursors::default);
    match m {
        Msg::CursorShape { id, image } => {
            if !image.valid() {
                return;
            }
            if let Some(dir) = CURSOR_DUMP.get() {
                let _ = crate::cursor::dump(&image, &dir.join(format!("cursor-{id}.png")));
            }
            if c.shapes.len() >= 512 {
                c.shapes.clear();
            }
            c.shapes.insert(id, image);
            c.current = Some(id);
            c.hidden = false;
        }
        Msg::CursorUse { id } => {
            c.current = Some(id);
            c.hidden = false;
        }
        Msg::CursorHidden => c.hidden = true,
        _ => return,
    }
    c.generation += 1;
    drop(g);
    crate::macviewer::cursor_changed();
}

/// The host's name, as the title shows it.
pub fn name() -> String {
    STATE.get().map(|s| s.title.lock().unwrap().clone()).unwrap_or_default()
}

pub fn monitors() -> (usize, usize) {
    let m = MONITORS.lock().unwrap();
    (m.0, m.1.len())
}

pub fn input() -> bool {
    STATE.get().is_some_and(|s| s.input)
}

/// Ctrl+Alt+Del on the host.
pub fn send_sas() {
    send_input(Msg::ReleaseAll);
    send_ctrl(Msg::SendSas);
}

pub fn disconnect() {
    send_input(Msg::ReleaseAll);
    close();
}

pub fn release_remote_keys() {
    send_input(Msg::ReleaseAll);
}

pub fn release_mouse_capture() {}

pub fn captured() -> bool {
    input()
}

pub(crate) fn init_state(state: Arc<WindowState>) -> Result<()> {
    STATE.set(state).map_err(|_| anyhow::anyhow!("the session window was already made"))
}

pub fn is_closed() -> bool {
    STATE.get().is_some_and(|s| s.closed.load(Ordering::Acquire))
}

/// The Windows viewer's remembered-DPI check, for a Windows host's displays.
pub(crate) fn supports_dpi(m: &MonitorDesc, dpi: u16) -> bool {
    m.dpi_min_percent != 0 && (m.dpi_min_percent..=m.dpi_max_percent).contains(&dpi)
        && crate::proto::DPI_SCALE_STEPS.contains(&dpi)
}

pub fn reset_session_monitor_dpi() {
    SESSION_MONITOR_DPI.lock().unwrap().clear();
}

pub(crate) fn active_monitor_dpi(monitor_id: &str, pref: &crate::quality::VdisplayPref) -> u16 {
    if let Some(&dpi) = SESSION_MONITOR_DPI.lock().unwrap().get(monitor_id) {
        return dpi;
    }
    if pref.remember_monitor_dpi {
        pref.monitor_dpi.get(monitor_id).copied().unwrap_or(0)
    } else {
        0
    }
}

fn apply_set_monitor_dpi(
    sess: &mut HashMap<String, u16>,
    pref: &mut crate::quality::VdisplayPref,
    monitor_id: &str,
    dpi_percent: u16,
) {
    if dpi_percent == 0 {
        sess.remove(monitor_id);
        pref.monitor_dpi.remove(monitor_id);
    } else {
        sess.insert(monitor_id.to_string(), dpi_percent);
        if pref.remember_monitor_dpi {
            pref.monitor_dpi.insert(monitor_id.to_string(), dpi_percent);
        }
    }
}

fn apply_toggle_remember_monitor_dpi(
    sess: &mut HashMap<String, u16>,
    pref: &mut crate::quality::VdisplayPref,
    next_on: bool,
) {
    pref.remember_monitor_dpi = next_on;
    if next_on {
        for (id, &dpi) in sess.iter() {
            if dpi != 0 {
                pref.monitor_dpi.insert(id.clone(), dpi);
            }
        }
    } else {
        for (id, &dpi) in &pref.monitor_dpi {
            if dpi != 0 {
                sess.entry(id.clone()).or_insert(dpi);
            }
        }
        pref.monitor_dpi.clear();
    }
}

pub fn toggle_remember_monitor_dpi() -> bool {
    let Some(dev) = crate::quality::current_device_id() else {
        return false;
    };
    let mut next_on = false;
    let mut sess = SESSION_MONITOR_DPI.lock().unwrap();
    crate::quality::save_vdisp_pref(&dev, |p| {
        next_on = !p.remember_monitor_dpi;
        apply_toggle_remember_monitor_dpi(&mut sess, p, next_on);
    });
    drop(sess);
    crate::toolbar::refresh();
    next_on
}

pub fn set_monitor_dpi(monitor_id: String, dpi_percent: u16) {
    if !input() { return; }
    let mirrored = {
        let (idx, list) = &*MONITORS.lock().unwrap();
        let Some(m) = list.get(*idx).filter(|m| m.id == monitor_id) else { return };
        if dpi_percent != 0 && !supports_dpi(m, dpi_percent) { return; }
        m.dpi_min_percent == 0
    };
    let Some(dev) = crate::quality::current_device_id() else { return };
    let mut sess = SESSION_MONITOR_DPI.lock().unwrap();
    crate::quality::save_vdisp_pref(&dev, |p| {
        apply_set_monitor_dpi(&mut sess, p, &monitor_id, dpi_percent);
    });
    drop(sess);
    if dpi_percent != 0 || !mirrored {
        send_ctrl(Msg::SetMonitorDpi { monitor_id, dpi_percent });
    }
}

#[cfg(test)]
mod dpi_tests {
    use super::*;

    #[test]
    fn transient_physical_display_does_not_replace_remembered_choice() {
        let mut pref = crate::quality::VdisplayPref::default();
        pref.auto_privacy = true;
        pref.last_display_id = "previous".into();
        let mut monitor = MonitorDesc { id: "screen".into(), ..Default::default() };
        remember_reported_monitor(&mut pref, &monitor);
        assert_eq!(pref.last_display_id, "previous");
        monitor.is_virtual = true;
        remember_reported_monitor(&mut pref, &monitor);
        assert_eq!(pref.last_display_id, "screen");
    }

    #[test]
    fn remembering_and_restoring_preserve_session_override() {
        let mut session = HashMap::new();
        let mut pref = crate::quality::VdisplayPref::default();
        apply_toggle_remember_monitor_dpi(&mut session, &mut pref, false);
        apply_set_monitor_dpi(&mut session, &mut pref, "a", 125);
        assert!(pref.monitor_dpi.is_empty());
        apply_toggle_remember_monitor_dpi(&mut session, &mut pref, true);
        assert_eq!(pref.monitor_dpi.get("a"), Some(&125));
        pref.monitor_dpi.insert("b".into(), 150);
        apply_toggle_remember_monitor_dpi(&mut session, &mut pref, false);
        assert_eq!(session.get("b"), Some(&150));
        assert!(pref.monitor_dpi.is_empty());
        apply_set_monitor_dpi(&mut session, &mut pref, "b", 0);
        assert!(!session.contains_key("b"));
    }
}

// Things the Mac viewer does not do, so it never asks for them in its hello
// (`view.rs`): virtual display memory, lock-key sync, pop-out windows.

pub fn on_vdisplay_memory(_event: crate::proto::VdisplayMemoryEvent) {}

pub fn reset_vdisplay_memory() {}

pub fn lock_keys_enabled() -> bool {
    false
}

pub fn enable_lock_keys(_enabled: bool) {}

/// How long a pop-out window may take to show itself (Windows).
pub(crate) const START_GRACE: Duration = Duration::from_secs(120);

pub fn set_parent(_parent: isize) {}

pub fn set_detached(_display: &str) {}

pub fn detached() -> bool {
    false
}

pub fn pinned_display() -> Option<String> {
    None
}

pub fn this_window() -> isize {
    0
}

pub fn track_detached(_display: String, mut child: std::process::Child, _pipe: crate::popout_link::Pipe) {
    let _ = child.kill();
}

pub fn tracked_child(_display: &str) -> Option<u32> {
    None
}

pub fn focus_tracked_child(_pid: u32, _display: &str) {}

pub fn preparing_display(_label: &str, open: impl FnOnce(&dyn Fn() -> bool) -> Result<()>) -> Result<()> {
    open(&is_closed)
}

pub fn show_popout_error(_label: &str, message: String) {
    set_vdisplay_error(message);
}

pub fn starting_child_shown(_pid: u32) -> Option<bool> {
    None
}

pub fn cancel_starting_child(_pid: u32) {}

pub fn mark_failed(_display: &str) {}

pub fn close_all_detached(_timeout: Duration) {}

/// No game (relative) mouse on the Mac viewer: only absolute motion is sent,
/// as a Windows viewer does while its capture is off.
pub(crate) mod game_mouse {
    pub(crate) fn accepts_motion(relative: bool, tick: Option<u32>, now: u64) -> bool {
        !relative && tick.is_none_or(|t| u64::from((now as u32).wrapping_sub(t)) <= now)
    }

    pub(crate) fn connected(_on: bool) {}

    pub(crate) fn begin_hint_stream() -> u32 {
        0
    }

    pub(crate) fn remote_hint(_stream: u32, _want: bool) {}
}
