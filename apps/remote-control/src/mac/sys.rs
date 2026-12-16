//! macOS plumbing shared by the `mac/` modules: the display rectangle the
//! host maps input into, CoreGraphics display queries, permission checks and
//! a few CoreFoundation helpers. Only the permission UI uses NSWorkspace.

#![allow(dead_code)]

use std::ffi::c_void;

/// A rectangle on the global desktop, in points (CoreGraphics global display
/// coordinates: origin at the top-left of the main display, y down). The same
/// field names as Win32's `RECT` so the shared host code reads the same.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn width(&self) -> i32 {
        self.right - self.left
    }

    pub fn height(&self) -> i32 {
        self.bottom - self.top
    }
}

pub type CGDirectDisplayID = u32;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CGPoint {
    pub x: f64,
    pub y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CGSize {
    pub width: f64,
    pub height: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CGRect {
    pub origin: CGPoint,
    pub size: CGSize,
}

impl CGRect {
    pub fn to_rect(self) -> Rect {
        Rect {
            left: self.origin.x.round() as i32,
            top: self.origin.y.round() as i32,
            right: (self.origin.x + self.size.width).round() as i32,
            bottom: (self.origin.y + self.size.height).round() as i32,
        }
    }
}

pub type CFTypeRef = *const c_void;
pub type CFStringRef = *const c_void;
pub type CFDictionaryRef = *const c_void;
pub type CFArrayRef = *const c_void;
pub type CGDisplayModeRef = *const c_void;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    pub fn CGMainDisplayID() -> CGDirectDisplayID;
    pub fn CGGetActiveDisplayList(max: u32, displays: *mut CGDirectDisplayID, count: *mut u32) -> i32;
    pub fn CGDisplayBounds(display: CGDirectDisplayID) -> CGRect;
    pub fn CGDisplayPixelsWide(display: CGDirectDisplayID) -> usize;
    pub fn CGDisplayPixelsHigh(display: CGDirectDisplayID) -> usize;
    pub fn CGDisplayRotation(display: CGDirectDisplayID) -> f64;
    pub fn CGDisplayIsBuiltin(display: CGDirectDisplayID) -> u32;
    pub fn CGDisplayIsMain(display: CGDirectDisplayID) -> u32;
    pub fn CGDisplayIsAsleep(display: CGDirectDisplayID) -> u32;
    pub fn CGDisplayCopyDisplayMode(display: CGDirectDisplayID) -> CGDisplayModeRef;
    pub fn CGDisplayModeGetRefreshRate(mode: CGDisplayModeRef) -> f64;
    pub fn CGDisplayModeGetPixelWidth(mode: CGDisplayModeRef) -> usize;
    pub fn CGDisplayModeGetPixelHeight(mode: CGDisplayModeRef) -> usize;
    pub fn CGDisplayModeRelease(mode: CGDisplayModeRef);
    pub fn CGDisplayVendorNumber(display: CGDirectDisplayID) -> u32;
    pub fn CGDisplayModelNumber(display: CGDirectDisplayID) -> u32;
    pub fn CGDisplaySerialNumber(display: CGDirectDisplayID) -> u32;
    pub fn CGPreflightScreenCaptureAccess() -> bool;
    pub fn CGRequestScreenCaptureAccess() -> bool;
    pub fn CGPreflightPostEventAccess() -> bool;
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    pub fn AXIsProcessTrusted() -> bool;
    pub fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> bool;
    pub static kAXTrustedCheckOptionPrompt: CFStringRef;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    pub fn CFRelease(cf: CFTypeRef);
    pub fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    pub static kCFBooleanTrue: CFTypeRef;
    pub static kCFTypeDictionaryKeyCallBacks: c_void;
    pub static kCFTypeDictionaryValueCallBacks: c_void;
    pub fn CFDictionaryCreate(
        allocator: *const c_void,
        keys: *const *const c_void,
        values: *const *const c_void,
        count: isize,
        key_cb: *const c_void,
        value_cb: *const c_void,
    ) -> CFDictionaryRef;
}

/// Callers deciding whether a display exists must not turn a failed query
/// or a potentially truncated list into an authoritative snapshot.
pub(crate) fn try_active_displays() -> anyhow::Result<Vec<CGDirectDisplayID>> {
    let mut ids = [0u32; 64];
    let mut n = 0u32;
    let status = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut n) };
    let mut v = checked_displays(status, &ids, n as usize)?;
    let main = unsafe { CGMainDisplayID() };
    v.sort_by_key(|&d| d != main);
    Ok(v)
}

fn checked_displays(status: i32, ids: &[u32], count: usize) -> anyhow::Result<Vec<u32>> {
    anyhow::ensure!(status == 0, "CGGetActiveDisplayList failed ({status})");
    anyhow::ensure!(count < ids.len(), "incomplete active display list");
    let ids = &ids[..count];
    anyhow::ensure!(ids.iter().enumerate().all(|(i, &id)| id != 0 && !ids[..i].contains(&id)),
        "invalid active display list");
    Ok(ids.to_vec())
}

/// Best-effort compatibility for cursor and encoder diagnostics only.
pub fn active_displays() -> Vec<CGDirectDisplayID> {
    try_active_displays().unwrap_or_default()
}

#[test]
fn only_successful_empty_queries_are_headless() {
    assert!(checked_displays(0, &[0], 0).unwrap().is_empty());
    assert!(checked_displays(1000, &[0], 0).is_err());
    assert!(checked_displays(0, &[1, 1, 0], 2).is_err());
    assert!(checked_displays(0, &[1, 2], 2).is_err());
    assert_eq!(checked_displays(0, &[4, 2, 0], 2).unwrap(), [4, 2]);
}

/// Bounds in points on the global desktop.
pub fn display_bounds(d: CGDirectDisplayID) -> Rect {
    unsafe { CGDisplayBounds(d) }.to_rect()
}

/// Size in pixels of the display's current mode (Retina: twice its points).
pub fn display_pixels(d: CGDirectDisplayID) -> (u32, u32) {
    unsafe {
        let mode = CGDisplayCopyDisplayMode(d);
        if mode.is_null() {
            return (CGDisplayPixelsWide(d) as u32, CGDisplayPixelsHigh(d) as u32);
        }
        let r = (CGDisplayModeGetPixelWidth(mode) as u32, CGDisplayModeGetPixelHeight(mode) as u32);
        CGDisplayModeRelease(mode);
        r
    }
}

/// Refresh rate in Hz; 60 when the display does not say (most built-in panels
/// report 0, ProMotion ones 120).
pub fn display_hz(d: CGDirectDisplayID) -> u32 {
    unsafe {
        let mode = CGDisplayCopyDisplayMode(d);
        if mode.is_null() {
            return 60;
        }
        let hz = CGDisplayModeGetRefreshRate(mode);
        CGDisplayModeRelease(mode);
        if hz >= 1.0 { hz.round() as u32 } else { 60 }
    }
}

/// Whether this process may read the screen (Screen Recording permission).
pub fn can_capture_screen() -> bool {
    unsafe { CGPreflightScreenCaptureAccess() }
}

/// Asks for Screen Recording permission once (the system shows its prompt the
/// first time; later it only opens nothing). Returns whether it is granted.
pub fn request_capture_screen() -> bool {
    unsafe { CGRequestScreenCaptureAccess() }
}

/// Whether this process may post keyboard and mouse events (Accessibility).
pub fn can_post_events() -> bool {
    unsafe { AXIsProcessTrusted() || CGPreflightPostEventAccess() }
}

/// One explicit prompt per click. AX's return value is the state *before* the
/// asynchronous prompt, not a refusal; do not follow it with a second request.
pub fn request_post_events() -> bool {
    unsafe {
        let keys = [kAXTrustedCheckOptionPrompt as *const c_void];
        let values = [kCFBooleanTrue];
        let dict = CFDictionaryCreate(
            std::ptr::null(),
            keys.as_ptr(),
            values.as_ptr(),
            1,
            &kCFTypeDictionaryKeyCallBacks as *const c_void,
            &kCFTypeDictionaryValueCallBacks as *const c_void,
        );
        if dict.is_null() {
            return false;
        }
        let ok = AXIsProcessTrustedWithOptions(dict);
        CFRelease(dict);
        ok || CGPreflightPostEventAccess()
    }
}

/// Lobby: (Screen Recording, Accessibility). Never use this cache to authorize input.
pub fn host_permissions() -> (bool, bool) {
    read_host_permissions(false)
}

/// A manual recheck or a return from Settings must not see the last cached value.
pub fn refresh_host_permissions() -> (bool, bool) {
    read_host_permissions(true)
}

fn read_host_permissions(force: bool) -> (bool, bool) {
    use std::{
        sync::Mutex,
        time::{Duration, Instant},
    };
    static LAST: Mutex<Option<(Instant, (bool, bool))>> = Mutex::new(None);
    let mut g = LAST.lock().unwrap();
    if !force && let Some((at, v)) = *g && at.elapsed() < Duration::from_secs(2) {
        return v;
    }
    let v = (can_capture_screen(), can_post_events());
    *g = Some((Instant::now(), v));
    v
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostPermission {
    Screen,
    Input,
}

impl HostPermission {
    fn service(self) -> &'static str {
        match self {
            Self::Screen => "ScreenCapture",
            Self::Input => "Accessibility",
        }
    }

    pub fn request(self) -> bool {
        match self {
            Self::Screen => can_capture_screen() || request_capture_screen(),
            Self::Input => can_post_events() || request_post_events(),
        }
    }

    pub fn open_settings(self) -> anyhow::Result<()> {
        use objc2_foundation::{NSString, NSURL};
        let workspace = objc2_app_kit::NSWorkspace::sharedWorkspace();
        let opened = self.open_pane(objc2::available!(macos = 13.0), |url| {
            NSURL::URLWithString(&NSString::from_str(url)).is_some_and(|url| workspace.openURL(&url))
        });
        anyhow::ensure!(opened, "Could not open Privacy & Security");
        Ok(())
    }

    // Launch Services confirms a handoff, not which row Settings displayed.
    // Only try the legacy pane if the modern handoff failed, never on a timer.
    fn open_pane(self, modern: bool, mut open: impl FnMut(&str) -> bool) -> bool {
        let mut go = |pane: &str| open(&format!("x-apple.systempreferences:{pane}?Privacy_{}", self.service()));
        (modern && go("com.apple.settings.PrivacySecurity.extension")) || go("com.apple.preference.security")
    }

    /// Only after explicit confirmation for this one permission; never re-prompt here.
    pub fn reset(self) -> anyhow::Result<()> {
        running_app()?;
        let status = std::process::Command::new("/usr/bin/tccutil")
            .args(["reset", self.service(), BUNDLE_ID])
            .status()?;
        anyhow::ensure!(status.success(), "Could not reset {} ({status})", self.service());
        Ok(())
    }
}

const BUNDLE_ID: &str = "com.rc.remote-control";

/// Do not point at another installed copy or reset its permissions from a bare CLI.
fn running_app() -> anyhow::Result<objc2::rc::Retained<objc2_foundation::NSURL>> {
    let bundle = objc2_foundation::NSBundle::mainBundle();
    anyhow::ensure!(
        bundle.bundleIdentifier().is_some_and(|id| id.to_string() == BUNDLE_ID)
            && bundle.bundlePath().to_string().ends_with(".app"),
        "Launch Remote Control.app first"
    );
    Ok(bundle.bundleURL())
}

pub fn reveal_running_app() -> anyhow::Result<()> {
    let selection = objc2_foundation::NSArray::from_retained_slice(&[running_app()?]);
    objc2_app_kit::NSWorkspace::sharedWorkspace().activateFileViewerSelectingURLs(&selection);
    Ok(())
}

#[cfg(test)]
#[test]
fn permission_links_only_retry_failed_handoffs_and_keep_the_selected_permission() {
    for (item, name) in [(HostPermission::Screen, "ScreenCapture"), (HostPermission::Input, "Accessibility")] {
        let modern = format!("x-apple.systempreferences:com.apple.settings.PrivacySecurity.extension?Privacy_{name}");
        let legacy = format!("x-apple.systempreferences:com.apple.preference.security?Privacy_{name}");
        for (use_modern, first_ok, expected) in [
            (true, true, vec![&modern]),
            (true, false, vec![&modern, &legacy]),
            (false, true, vec![&legacy]),
        ] {
            let mut calls = Vec::new();
            assert!(item.open_pane(use_modern, |url| {
                calls.push(url.to_owned());
                first_ok || calls.len() == 2
            }));
            assert_eq!(calls.iter().collect::<Vec<_>>(), expected);
        }
        assert!(!item.open_pane(true, |_| false));
    }
}

/// Logs which of the two permissions are missing (the lobby shows the way to them).
pub fn log_host_permissions() {
    let (screen, input) = host_permissions();
    crate::log!(
        "macOS permissions: screen recording {}, accessibility {}",
        if screen { "granted" } else { "missing" },
        if input { "granted" } else { "missing" }
    );
}

/// Being controlled needs Screen Recording (the picture, system sound) and
/// Accessibility (keyboard and mouse): asks for whichever is missing, so the
/// system's prompts come when the Mac goes online, not when someone connects.
pub fn ask_host_permissions() {
    let screen = can_capture_screen() || request_capture_screen();
    let input = can_post_events() || request_post_events();
    crate::log!(
        "macOS permissions: screen recording {}, accessibility {}",
        if screen { "granted" } else { "missing (System Settings > Privacy & Security > Screen & System Audio Recording)" },
        if input { "granted" } else { "missing (System Settings > Privacy & Security > Accessibility)" }
    );
}

/// Runs `f` on a thread of its own while the main thread runs its run loop
/// (what AppKit asks of this process arrives there: the pasteboard's
/// requests for data given lazily), and gives back what `f` returns.
pub fn with_main_run_loop<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    use std::sync::mpsc::RecvTimeoutError;
    unsafe extern "C" {
        fn CFRunLoopRunInMode(mode: CFStringRef, seconds: f64, return_after_source_handled: bool) -> i32;
        static kCFRunLoopDefaultMode: CFStringRef;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("node".into())
        .stack_size(8 << 20)
        .spawn(move || {
            let _ = tx.send(f());
        })
        .expect("starting the node thread");
    loop {
        match rx.recv_timeout(std::time::Duration::from_millis(20)) {
            Ok(r) => return r,
            Err(RecvTimeoutError::Disconnected) => panic!("the node thread ended without an answer"),
            Err(RecvTimeoutError::Timeout) => {}
        }
        // Returns at once while there is nothing to serve.
        unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.2, false) };
    }
}

/// Mach absolute time in nanoseconds (the clock ScreenCaptureKit and
/// CoreMedia stamp frames with).
pub fn host_time_ns() -> u64 {
    #[repr(C)]
    struct TimebaseInfo {
        numer: u32,
        denom: u32,
    }
    unsafe extern "C" {
        fn mach_absolute_time() -> u64;
        fn mach_timebase_info(info: *mut TimebaseInfo) -> i32;
    }
    static TB: std::sync::OnceLock<(u32, u32)> = std::sync::OnceLock::new();
    let (n, d) = *TB.get_or_init(|| {
        let mut i = TimebaseInfo { numer: 1, denom: 1 };
        unsafe { mach_timebase_info(&mut i) };
        (i.numer.max(1), i.denom.max(1))
    });
    let t = unsafe { mach_absolute_time() };
    (t as u128 * n as u128 / d as u128) as u64
}

/// The computer's name as the Sharing settings show it ("Fernando's MacBook Pro").
pub fn computer_name() -> String {
    let out = std::process::Command::new("/usr/sbin/scutil").arg("--get").arg("ComputerName").output();
    if let Ok(o) = out
        && o.status.success()
    {
        let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
        if !s.is_empty() {
            return s;
        }
    }
    hostname()
}

pub fn hostname() -> String {
    let mut buf = [0u8; 256];
    if unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) } == 0 {
        let n = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        let s = String::from_utf8_lossy(&buf[..n]).to_string();
        return s.trim_end_matches(".local").to_string();
    }
    "Mac".into()
}

/// `hw.model`, e.g. `MacBookPro18,3` or `Mac15,8`.
pub fn hw_model() -> String {
    let mut size: libc::size_t = 0;
    let name = c"hw.model";
    unsafe {
        if libc::sysctlbyname(name.as_ptr(), std::ptr::null_mut(), &mut size, std::ptr::null_mut(), 0) != 0 || size == 0 {
            return String::new();
        }
        let mut buf = vec![0u8; size];
        if libc::sysctlbyname(name.as_ptr(), buf.as_mut_ptr() as *mut c_void, &mut size, std::ptr::null_mut(), 0) != 0 {
            return String::new();
        }
        let n = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        String::from_utf8_lossy(&buf[..n]).to_string()
    }
}

/// Whether this Mac has a battery (a laptop): `pmset` lists an internal one.
pub fn has_battery() -> bool {
    let model = hw_model();
    if model.starts_with("MacBook") {
        return true;
    }
    std::process::Command::new("/usr/bin/pmset")
        .args(["-g", "batt"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains("InternalBattery"))
        .unwrap_or(false)
}

/// The logged-in user's home folder.
pub fn home_dir() -> std::path::PathBuf {
    std::env::var_os("HOME").map(std::path::PathBuf::from).unwrap_or_else(|| std::path::PathBuf::from("/tmp"))
}

// ---- one line of text into a picture (CoreText), for the QR card's caption

#[link(name = "CoreText", kind = "framework")]
unsafe extern "C" {
    fn CTFontCreateWithName(name: CFStringRef, size: f64, matrix: *const c_void) -> CFTypeRef;
    fn CTLineCreateWithAttributedString(s: CFTypeRef) -> CFTypeRef;
    fn CTLineGetTypographicBounds(line: CFTypeRef, ascent: *mut f64, descent: *mut f64, leading: *mut f64) -> f64;
    fn CTLineDraw(line: CFTypeRef, ctx: *mut c_void);
    static kCTFontAttributeName: CFStringRef;
    static kCTForegroundColorAttributeName: CFStringRef;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGColorSpaceCreateDeviceRGB() -> *mut c_void;
    fn CGColorSpaceRelease(cs: *mut c_void);
    fn CGBitmapContextCreate(data: *mut c_void, w: usize, h: usize, bpc: usize, bpr: usize, cs: *mut c_void, info: u32) -> *mut c_void;
    fn CGContextRelease(ctx: *mut c_void);
    fn CGContextSetTextPosition(ctx: *mut c_void, x: f64, y: f64);
    fn CGColorCreateGenericRGB(r: f64, g: f64, b: f64, a: f64) -> CFTypeRef;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringCreateWithBytes(alloc: *const c_void, bytes: *const u8, len: isize, encoding: u32, external: bool) -> CFStringRef;
    fn CFAttributedStringCreate(alloc: *const c_void, s: CFStringRef, attrs: CFDictionaryRef) -> CFTypeRef;
}

pub fn cf_string(s: &str) -> CFStringRef {
    unsafe { CFStringCreateWithBytes(std::ptr::null(), s.as_ptr(), s.len() as isize, 0x0800_0100, false) }
}

/// Draws `text` centred on one line into an opaque RGBA picture `w`×`h`
/// (`bottom_pad` pixels kept free at the bottom), `px` pixels high.
pub fn draw_text_line(rgba: &mut [u8], w: usize, h: usize, bottom_pad: usize, text: &str, px: f64, bold: bool, rgb: (u8, u8, u8)) {
    if rgba.len() < w * h * 4 || w == 0 || h == 0 {
        return;
    }
    unsafe {
        let cs = CGColorSpaceCreateDeviceRGB();
        // kCGImageAlphaPremultipliedLast: RGBA, as the picture is (opaque here).
        let ctx = CGBitmapContextCreate(rgba.as_mut_ptr() as *mut c_void, w, h, 8, w * 4, cs, 1);
        CGColorSpaceRelease(cs);
        if ctx.is_null() {
            return;
        }
        let name = cf_string(if bold { "PingFangSC-Semibold" } else { "PingFangSC-Regular" });
        let font = CTFontCreateWithName(name, px, std::ptr::null());
        CFRelease(name as CFTypeRef);
        let color = CGColorCreateGenericRGB(rgb.0 as f64 / 255.0, rgb.1 as f64 / 255.0, rgb.2 as f64 / 255.0, 1.0);
        let keys = [kCTFontAttributeName as *const c_void, kCTForegroundColorAttributeName as *const c_void];
        let values = [font as *const c_void, color as *const c_void];
        let attrs = CFDictionaryCreate(
            std::ptr::null(),
            keys.as_ptr(),
            values.as_ptr(),
            2,
            &kCFTypeDictionaryKeyCallBacks as *const c_void,
            &kCFTypeDictionaryValueCallBacks as *const c_void,
        );
        let s = cf_string(text);
        let astr = CFAttributedStringCreate(std::ptr::null(), s, attrs);
        let line = CTLineCreateWithAttributedString(astr);
        let (mut ascent, mut descent, mut leading) = (0.0, 0.0, 0.0);
        let width = CTLineGetTypographicBounds(line, &mut ascent, &mut descent, &mut leading);
        // CoreGraphics counts y up from the bottom row.
        let x = ((w as f64 - width) / 2.0).max(0.0);
        let mid = bottom_pad as f64 + (h - bottom_pad.min(h)) as f64 / 2.0;
        let y = mid - (ascent - descent) / 2.0;
        CGContextSetTextPosition(ctx, x, y);
        CTLineDraw(line, ctx);
        for r in [line, astr, s as CFTypeRef, attrs as CFTypeRef, color, font] {
            if !r.is_null() {
                CFRelease(r);
            }
        }
        CGContextRelease(ctx);
    }
}
