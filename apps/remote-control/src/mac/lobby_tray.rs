//! macOS: the lobby's item in the menu bar (the Windows tray icon), while it
//! runs: its menu opens the window or quits. Closing the window only hides
//! it. A second lobby started asks this one to show its window (over a
//! local socket, `pipe.rs`).

use std::{
    cell::{Cell, RefCell},
    fs,
    os::unix::{
        fs::{DirBuilderExt, FileTypeExt, MetadataExt},
        net::UnixDatagram,
    },
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use objc2::{
    MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::Retained,
    runtime::{AnyObject, NSObject},
    sel,
};
use objc2_app_kit::{NSImage, NSMenu, NSMenuItem, NSStatusBar, NSStatusItem, NSVariableStatusItemLength};
use objc2_foundation::NSString;

use crate::{
    hotkeys::{Action, Hotkey, Hotkeys},
    i18n::tr,
};

/// Notifications follow the same canonical directory as lobby.lock and settings.
pub(crate) fn profile_id(key: &Path) -> u64 {
    use sha2::{Digest, Sha256};
    let dir = crate::store::data_dir(key);
    let digest = Sha256::digest(dir.as_os_str().as_encoded_bytes());
    u64::from_be_bytes(digest[..8].try_into().unwrap())
}

fn lobby_pipe(profile: u64) -> String {
    format!("rc-l-{profile:016x}")
}

static PROFILE: OnceLock<u64> = OnceLock::new();
static DRAWABLE: AtomicBool = AtomicBool::new(false);
static NOTIFYING: AtomicBool = AtomicBool::new(false);

pub(super) fn set_drawable(drawable: bool) {
    DRAWABLE.store(drawable, Ordering::Relaxed);
}

// No clipboard/file contents, peer names or user strings in notification previews.
pub(super) fn notify_text() {
    notify(tr(
        r#"display notification "收到新文字，请打开大厅查看" with title "Remote Control""#,
        r#"display notification "New text received. Open the lobby to view it." with title "Remote Control""#,
    ));
}

pub(super) fn notify_transfer() {
    notify(tr(
        r#"display notification "有新的传输会话，请打开大厅查看" with title "Remote Control""#,
        r#"display notification "A transfer session has started. Open the lobby to view it." with title "Remote Control""#,
    ));
}

fn notify(script: &'static str) {
    if HANDLERS.get().is_none() || DRAWABLE.load(Ordering::Relaxed) || QUITTING.load(Ordering::Relaxed)
        || NOTIFYING.swap(true, Ordering::AcqRel)
    {
        return;
    }
    let started = std::thread::Builder::new().name("lobby-notify".into()).spawn(move || {
        let result = std::process::Command::new("/usr/bin/osascript").args(["-e", script]).status();
        if !result.is_ok_and(|s| s.success()) {
            crate::log!("lobby: notification unavailable");
        }
        NOTIFYING.store(false, Ordering::Release);
    });
    if started.is_err() {
        NOTIFYING.store(false, Ordering::Release);
    }
}

static QUITTING: AtomicBool = AtomicBool::new(false);
/// Set when `show()` is requested (including before the window exists).
static WANT_VISIBLE: AtomicBool = AtomicBool::new(false);

struct Handlers {
    shown: Box<dyn Fn() + Send + Sync>,
    quit: Box<dyn Fn() + Send + Sync>,
}

static HANDLERS: OnceLock<Handlers> = OnceLock::new();

/// What the window host does for us on the main thread.
#[derive(Clone, Copy, Debug)]
pub enum Cmd {
    Show,
    Hide,
    ToggleGroup,
    Restore,
}

static HOST: OnceLock<Box<dyn Fn(Cmd) + Send + Sync>> = OnceLock::new();

/// The window host: how to show and hide the window from any thread.
pub(crate) fn set_host(f: impl Fn(Cmd) + Send + Sync + 'static) {
    let _ = HOST.set(Box::new(f));
}

fn tell_host(c: Cmd) {
    if let Some(h) = HOST.get() {
        h(c);
    }
}

pub fn want_visible() -> bool {
    WANT_VISIBLE.load(Ordering::SeqCst)
}

/// Shows the lobby window in front, and tells the backend.
pub fn show() {
    WANT_VISIBLE.store(true, Ordering::SeqCst);
    tell_host(Cmd::Show);
    if let Some(hs) = HANDLERS.get() {
        (hs.shown)();
    }
}

/// Hides the lobby window (the menu bar item stays).
pub fn hide() {
    WANT_VISIBLE.store(false, Ordering::SeqCst);
    set_drawable(false);
    tell_host(Cmd::Hide);
}

/// Quits the lobby (the menu's 退出, or ⌘Q): sessions end with a reason first.
pub fn quit() {
    if QUITTING.swap(true, Ordering::SeqCst) {
        return;
    }
    set_group_minimized(false);
    tell_host(Cmd::Hide);
    match HANDLERS.get() {
        Some(hs) => (hs.quit)(),
        None => std::process::exit(0),
    }
}

/// Asks the lobby already running to show its window; false if there is none
/// or it is shutting down.
pub fn open_running(key: &Path) -> bool {
    crate::pipe::call(&lobby_pipe(profile_id(key)), "show", Duration::from_millis(500)).is_ok_and(|a| a == "ok")
}

/// Answers other lobbies, and keeps the handlers for the menu bar item
/// (`install`, on the main thread, once the window host runs).
pub fn spawn(key: &Path, shown: impl Fn() + Send + Sync + 'static, quit: impl Fn() + Send + Sync + 'static) {
    let profile = profile_id(key);
    let _ = PROFILE.set(profile);
    let _ = START_KEY.set(Hotkeys::load_for_key(key).get(Action::Boss));
    let _ = HANDLERS.set(Handlers { shown: Box::new(shown), quit: Box::new(quit) });
    let _ = std::thread::Builder::new().name("lobby-show".into()).spawn(move || {
        let r = crate::pipe::serve(&lobby_pipe(profile), crate::pipe::Access::Owner, |req| {
            if QUITTING.load(Ordering::SeqCst) {
                return "no".into();
            }
            match req {
                "show" => show(),
                "boss-toggle" => tell_host(Cmd::ToggleGroup),
                _ => return "no".into(),
            }
            "ok".into()
        });
        crate::log!("lobby show socket: {r:?}");
    });
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; no Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "RcLobbyTrayTarget"]
    struct Target;

    impl Target {
        #[unsafe(method(openLobby:))]
        fn open_lobby(&self, _sender: Option<&AnyObject>) {
            show();
        }

        #[unsafe(method(restoreWindows:))]
        fn restore_windows(&self, _sender: Option<&AnyObject>) {
            tell_host(Cmd::Restore);
        }

        #[unsafe(method(quitLobby:))]
        fn quit_lobby(&self, _sender: Option<&AnyObject>) {
            std::thread::spawn(quit);
        }
    }
);

impl Target {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        unsafe { msg_send![super(this), init] }
    }
}

struct Item {
    _item: Retained<NSStatusItem>,
    _target: Retained<Target>,
}

thread_local! {
    static ITEM: RefCell<Option<Item>> = const { RefCell::new(None) };
}

/// Puts the item in the menu bar (main thread; once). Not in the preview.
pub(crate) fn install(mtm: MainThreadMarker) {
    if HANDLERS.get().is_none() || ITEM.with(|i| i.borrow().is_some()) {
        return;
    }
    let target = Target::new(mtm);
    let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
    if let Some(button) = item.button(mtm) {
        let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(
            &NSString::from_str("display.2"),
            Some(&NSString::from_str("Remote Control")),
        );
        match image {
            Some(img) => {
                img.setTemplate(true);
                button.setImage(Some(&img));
            }
            None => button.setTitle(&NSString::from_str("RC")),
        }
        button.setToolTip(Some(&NSString::from_str("Remote Control")));
    }
    let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("Remote Control"));
    let entry = |title: &str, action, key: &str| {
        let it = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(NSMenuItem::alloc(mtm), &NSString::from_str(title), Some(action), &NSString::from_str(key))
        };
        unsafe { it.setTarget(Some(&target)) };
        it
    };
    menu.addItem(&entry(tr("打开 Remote Control", "Open Remote Control"), sel!(openLobby:), ""));
    menu.addItem(&entry(tr("恢复最小化窗口", "Restore minimized windows"), sel!(restoreWindows:), ""));
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    menu.addItem(&entry(tr("退出", "Quit"), sel!(quitLobby:), ""));
    item.setMenu(Some(&menu));
    ITEM.with(|i| *i.borrow_mut() = Some(Item { _item: item, _target: target }));
    if let Err(e) = set_boss_key(START_KEY.get().copied().flatten()) {
        crate::log!("lobby: global shortcut unavailable: {e:#}");
    }
}

// Registered with the system only once per profile. Carbon callbacks are on
// the application thread and only enqueue a window command, never read keys.
static START_KEY: OnceLock<Option<Hotkey>> = OnceLock::new();

mod global {
    use super::*;
    use std::ffi::c_void;
    use crate::hotkeys::{ALT, CTRL, SHIFT, WIN, mac};

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct KeyId { signature: u32, id: u32 }

    #[repr(C)]
    struct EventSpec { class: u32, kind: u32 }

    type Ref = *mut c_void;
    type Handler = unsafe extern "C" fn(Ref, Ref, Ref) -> i32;

    #[link(name = "Carbon", kind = "framework")]
    unsafe extern "C" {
        fn GetApplicationEventTarget() -> Ref;
        fn InstallEventHandler(target: Ref, callback: Handler, count: usize, events: *const EventSpec,
                               data: Ref, token: *mut Ref) -> i32;
        fn RegisterEventHotKey(code: u32, mods: u32, id: KeyId, target: Ref, options: u32, token: *mut Ref) -> i32;
        fn UnregisterEventHotKey(token: Ref) -> i32;
        fn GetEventKind(event: Ref) -> u32;
        fn GetEventParameter(event: Ref, name: u32, ty: u32, actual: *mut u32, size: usize,
                             actual_size: *mut usize, out: Ref) -> i32;
    }

    const SIGNATURE: u32 = u32::from_be_bytes(*b"RcKy");
    const KEYBOARD: u32 = u32::from_be_bytes(*b"keyb");
    const PRESSED: u32 = 5;
    const RELEASED: u32 = 6;
    const UNHANDLED: i32 = -9874;

    thread_local! {
        static INSTALLED: Cell<bool> = const { Cell::new(false) };
        static BINDING: Cell<Option<(Hotkey, u32, Ref)>> = const { Cell::new(None) };
        static HELD: Cell<bool> = const { Cell::new(false) };
        static SERIAL: Cell<u32> = const { Cell::new(0) };
    }

    unsafe extern "C" fn event(_: Ref, event: Ref, _: Ref) -> i32 {
        let mut id = KeyId::default();
        let err = unsafe {
            GetEventParameter(event, u32::from_be_bytes(*b"----"), u32::from_be_bytes(*b"hkid"),
                std::ptr::null_mut(), size_of::<KeyId>(), std::ptr::null_mut(), (&raw mut id).cast())
        };
        if err != 0 || id.signature != SIGNATURE || !BINDING.get().is_some_and(|(_, n, _)| n == id.id) {
            return UNHANDLED;
        }
        let down = unsafe { GetEventKind(event) } == PRESSED;
        if !HELD.replace(down) && down {
            tell_host(Cmd::ToggleGroup);
        }
        0
    }

    fn modifiers(bits: u8) -> u32 {
        [(WIN, 8), (SHIFT, 9), (ALT, 11), (CTRL, 12)].into_iter()
            .fold(0, |flags, (mask, bit)| flags | (u32::from(bits & mask != 0) << bit))
    }

    pub(super) fn registered() -> bool {
        BINDING.get().is_some()
    }

    pub(super) fn set(next: Option<Hotkey>) -> anyhow::Result<()> {
        anyhow::ensure!(MainThreadMarker::new().is_some(), "register shortcuts on main thread");
        let old = BINDING.get();
        if old.map(|(key, _, _)| key) == next { return Ok(()); }
        let trial = if let Some(key) = next {
            let code = mac::key_code(key.vk()).ok_or_else(|| anyhow::anyhow!("unsupported macOS shortcut"))?;
            let target = unsafe { GetApplicationEventTarget() };
            anyhow::ensure!(!target.is_null(), "no application event target");
            if !INSTALLED.get() {
                let events = [PRESSED, RELEASED].map(|kind| EventSpec { class: KEYBOARD, kind });
                let err = unsafe {
                    InstallEventHandler(target, event, events.len(), events.as_ptr(), std::ptr::null_mut(), std::ptr::null_mut())
                };
                anyhow::ensure!(err == 0, "install shortcut handler: {err}");
                INSTALLED.set(true);
            }
            let id = SERIAL.get().wrapping_add(1);
            SERIAL.set(id);
            let mut token = std::ptr::null_mut();
            // Exclusive registration: never let the same chord switch two profiles.
            let err = unsafe {
                RegisterEventHotKey(code, modifiers(key.modifiers()), KeyId { signature: SIGNATURE, id },
                                    target, 1, &mut token)
            };
            anyhow::ensure!(err == 0 && !token.is_null(), "{} ({err})",
                tr("无法注册全局快捷键，可能已被占用", "Global shortcut unavailable or already in use"));
            Some((key, id, token))
        } else { None };
        if let Some((_, _, token)) = old {
            let err = unsafe { UnregisterEventHotKey(token) };
            if err != 0 {
                if let Some((_, _, new)) = trial {
                    unsafe { UnregisterEventHotKey(new); }
                }
                anyhow::bail!("unregister shortcut: {err}");
            }
        }
        HELD.set(false);
        BINDING.set(trial);
        Ok(())
    }
}

pub(super) fn boss_registered() -> bool {
    global::registered()
}

pub(super) fn set_boss_key(key: Option<Hotkey>) -> anyhow::Result<()> {
    global::set(key)
}

// Viewers listen only for local UI notifications in a private directory.
// No commands, arbitrary payloads or remote input travel through this channel.
fn viewer_dir(profile: u64) -> std::io::Result<PathBuf> {
    let path = std::env::temp_dir().join(format!("rcv-{profile:016x}"));
    match fs::DirBuilder::new().mode(0o700).create(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let meta = path.symlink_metadata()?;
    if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    Ok(path)
}

pub(crate) struct ViewerSocket {
    socket: UnixDatagram,
    path: PathBuf,
}

impl ViewerSocket {
    pub(crate) fn open(profile: u64) -> std::io::Result<Self> {
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().subsec_nanos();
        let path = viewer_dir(profile)?.join(format!("v{:x}-{nonce:x}", std::process::id()));
        let socket = UnixDatagram::bind(&path)?;
        let rx = Self { socket, path };
        rx.socket.set_nonblocking(true)?;
        Ok(rx)
    }

    pub(crate) fn poll(&self) -> (bool, Option<bool>) {
        let (mut reload, mut minimize) = (false, None);
        let mut buf = [0u8; 32];
        for _ in 0..32 {
            let Ok(n) = self.socket.recv(&mut buf) else { break };
            match &buf[..n] {
                b"reload-hotkeys" => reload = true,
                b"boss-set\t1" => minimize = Some(true),
                b"boss-set\t0" => minimize = Some(false),
                _ => {}
            }
        }
        (reload, minimize)
    }

    pub(crate) fn toggle(profile: u64) -> bool {
        crate::pipe::call(&lobby_pipe(profile), "boss-toggle", Duration::from_millis(150)).is_ok_and(|a| a == "ok")
    }
}

impl Drop for ViewerSocket {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn broadcast(profile: u64, msg: &[u8]) -> std::io::Result<()> {
    let socket = UnixDatagram::unbound()?;
    socket.set_nonblocking(true)?;
    for item in fs::read_dir(viewer_dir(profile)?)?.flatten() {
        if item.file_name().as_encoded_bytes().starts_with(b"v") && item.file_type().is_ok_and(|t| t.is_socket()) {
            if let Err(e) = socket.send_to(msg, item.path()) {
                crate::log!("viewer notification: {e}");
            }
        }
    }
    Ok(())
}

fn notify_viewers(msg: &[u8]) {
    if let Some(&profile) = PROFILE.get() && let Err(e) = broadcast(profile, msg) {
        crate::log!("lobby: viewer notifications unavailable: {e}");
    }
}

pub(super) fn reload_hotkeys() {
    notify_viewers(b"reload-hotkeys");
}

pub(super) fn set_group_minimized(minimize: bool) {
    notify_viewers(if minimize { b"boss-set\t1" } else { b"boss-set\t0" });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_tracks_canonical_directory_aliases() -> std::io::Result<()> {
        let root = std::env::temp_dir().join(format!("rc-profile-{}", std::process::id()));
        let dir = root.join("Data");
        fs::create_dir_all(&dir)?;
        std::os::unix::fs::symlink(&dir, root.join("alias"))?;
        let a = profile_id(&dir.join("device.key"));
        assert_eq!(a, profile_id(&root.join("alias/another.key")));
        if root.join("data").is_dir() { // Case-insensitive volume.
            assert_eq!(a, profile_id(&root.join("data/DEVICE.KEY")));
        }
        assert_ne!(lobby_pipe(a), lobby_pipe(profile_id(&root.join("device.key"))));
        fs::remove_dir_all(root)
    }

    #[test]
    fn viewer_ipc_scopes_reload_and_window_state() -> std::io::Result<()> {
        let root = std::env::temp_dir().join(format!("rc-test-{}", std::process::id()));
        fs::create_dir_all(root.join("other"))?;
        let a = profile_id(&root.join("a.key"));
        let b = profile_id(&root.join("other/a.key"));
        assert_eq!(a, profile_id(&root.join("b.key")));
        let one = ViewerSocket::open(a)?;
        let other = ViewerSocket::open(b)?;
        broadcast(a, b"reload-hotkeys")?;
        broadcast(a, b"boss-set\t1")?;
        assert_eq!(one.poll(), (true, Some(true)));
        assert_eq!(other.poll(), (false, None));
        broadcast(a, b"boss-set\t0")?;
        assert_eq!(one.poll(), (false, Some(false)));
        drop((one, other));
        let _ = fs::remove_dir(viewer_dir(a)?);
        let _ = fs::remove_dir(viewer_dir(b)?);
        fs::remove_dir_all(root)
    }
}
