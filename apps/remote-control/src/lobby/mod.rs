//! The lobby: what a double-click opens. `backend` holds the node and the
//! sessions, `ui` draws them with egui, `tray` is its icon in the taskbar's
//! notification area: closing the window hides it, 退出 there quits.

mod backend;
#[cfg(windows)]
pub(crate) mod handoff;
#[cfg_attr(target_os = "macos", path = "../mac/lobby_host.rs")]
mod host;
mod qr;
#[cfg_attr(target_os = "macos", path = "../mac/lobby_tray.rs")]
mod tray;
#[cfg(target_os = "macos")]
pub(crate) use tray::{ViewerSocket, profile_id};
mod ui;

use std::path::PathBuf;

use anyhow::Result;
use clap::Args;

use crate::net;

#[derive(Args, Default)]
pub struct LobbyArgs {
    /// Device key file (default: %APPDATA%\remote-control\device.key).
    #[arg(long)]
    key: Option<PathBuf>,
    /// Extra arguments for each session's `view` process (for tests).
    #[arg(long, hide = true, allow_hyphen_values = true)]
    view_args: Option<String>,
    /// Neither answer nor search on the LAN (for tests of connection codes).
    #[arg(long, hide = true)]
    no_lan: bool,
    /// Run the node here, never the service's (for tests with `--key`).
    #[arg(long, hide = true)]
    own_node: bool,
    /// Start in the tray, without the window (at logon, with the service).
    #[arg(long, hide = true)]
    hidden: bool,
}

/// Started from Explorer, the console window is this process's alone (or absent
/// with `windows_subsystem = "windows"`): hide it if any and log to `lobby.log`
/// instead. Redirected output stays as it is.
#[cfg(windows)]
fn leave_own_console(log: &std::path::Path) -> bool {
    use windows::Win32::{
        Storage::FileSystem::{FILE_TYPE_CHAR, FILE_TYPE_UNKNOWN, GetFileType},
        System::Console::{FreeConsole, GetConsoleProcessList, GetStdHandle, STD_OUTPUT_HANDLE},
    };
    let mut pids = [0u32; 4];
    let redirect = |path: &std::path::Path| -> bool {
        if std::fs::metadata(path).is_ok_and(|m| m.len() > 4 << 20) {
            let _ = std::fs::rename(path, path.with_file_name("lobby.old.log"));
        }
        crate::service::redirect_to(path).is_ok()
    };
    unsafe {
        let out_type = GetStdHandle(STD_OUTPUT_HANDLE)
            .ok()
            .filter(|h| !h.is_invalid() && !h.0.is_null())
            .map(|h| GetFileType(h))
            .unwrap_or(FILE_TYPE_UNKNOWN);
        if out_type == FILE_TYPE_CHAR && GetConsoleProcessList(&mut pids) == 1 {
            let _ = FreeConsole();
            return redirect(log);
        } else if out_type == FILE_TYPE_UNKNOWN {
            return redirect(log);
        }
    }
    false
}

/// Hides a standalone console window without creating or redirecting `lobby.log`
/// (used while handing off to an already-running lobby instance).
#[cfg(windows)]
fn detach_own_console() {
    use windows::Win32::{
        Storage::FileSystem::{FILE_TYPE_CHAR, GetFileType},
        System::Console::{FreeConsole, GetConsoleProcessList, GetStdHandle, STD_OUTPUT_HANDLE},
    };
    let mut pids = [0u32; 4];
    unsafe {
        let out_type = GetStdHandle(STD_OUTPUT_HANDLE)
            .ok()
            .filter(|h| !h.is_invalid() && !h.0.is_null())
            .map(|h| GetFileType(h));
        if out_type == Some(FILE_TYPE_CHAR) && GetConsoleProcessList(&mut pids) == 1 {
            let _ = FreeConsole();
        }
    }
}

/// macOS: started from Finder (or the Dock, or at login) there is no terminal:
/// log to `lobby.log`. From a terminal the output stays there.
#[cfg(not(windows))]
fn leave_own_console(log: &std::path::Path) -> bool {
    if unsafe { libc::isatty(libc::STDERR_FILENO) } == 1 {
        return false;
    }
    if std::fs::metadata(log).is_ok_and(|m| m.len() > 4 << 20) {
        let _ = std::fs::rename(log, log.with_file_name("lobby.old.log"));
    }
    crate::service::redirect_to(log).is_ok()
}

/// One lobby per data directory. Keep the returned file locked until shutdown;
/// a second launch asks only that directory's tray to show its window.
fn first_lobby(key: &std::path::Path) -> Result<Option<std::fs::File>> {
    use std::{fs::TryLockError, time::{Duration, Instant}};

    let path = crate::store::data_dir(key).join("lobby.lock");
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path)?;
    let deadline = Instant::now() + Duration::from_secs(8);
    #[cfg(windows)]
    let mut left_console = false;
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(Some(lock)),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }
        if backend::PREVIEW || tray::open_running(key) || Instant::now() >= deadline {
            return Ok(None);
        }
        // A previous lobby might still be shutting down. Wait for its lock.
        #[cfg(windows)]
        if !left_console {
            detach_own_console();
            left_console = true;
        }
        std::thread::sleep(Duration::from_millis(80));
    }
}

#[test]
fn lobby_lock_excludes_other_keys_only_in_the_same_directory() -> Result<()> {
    let dir = std::env::temp_dir().join(format!("rc-lobby-lock-{}", std::process::id()));
    let other = dir.join("other");
    std::fs::create_dir_all(&other)?;
    assert!(first_lobby(&dir.join("missing/device.key")).is_err());
    let first = first_lobby(&dir.join("custom.key"))?.unwrap();
    let second = first_lobby(&other.join("custom.key"))?.unwrap();
    let lock = std::fs::OpenOptions::new().write(true).open(dir.join("lobby.lock"))?;
    assert!(matches!(lock.try_lock(), Err(std::fs::TryLockError::WouldBlock)));
    drop(first);
    lock.try_lock()?;
    drop((lock, second));
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

/// The local time now, for the log's first line.
#[cfg(not(windows))]
fn local_time() -> (i32, u32, u32, u32, u32, u32) {
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        (tm.tm_year + 1900, tm.tm_mon as u32 + 1, tm.tm_mday as u32, tm.tm_hour as u32, tm.tm_min as u32, tm.tm_sec as u32)
    }
}

pub fn run(a: LobbyArgs) -> Result<()> {
    // The preview keeps away from the real lobby's folder.
    let key = match (backend::PREVIEW, a.key) {
        (_, Some(k)) => k,
        (true, None) => std::env::temp_dir().join("rc-ui-preview").join("device.key"),
        (false, None) => net::default_key_path(),
    };
    if let Some(dir) = key.parent() {
        std::fs::create_dir_all(dir)?;
    }
    crate::i18n::init_from_key(&key);
    crate::theme::init_from_key(&key);
    let log = key.with_file_name("lobby.log");
    let Some(_lobby_lock) = first_lobby(&key)? else { return Ok(()) };
    #[cfg(windows)]
    if leave_own_console(&log) {
        let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
        crate::log!(
            "==== lobby started {:04}-{:02}-{:02} {:02}:{:02}:{:02}, v{}, pid {}",
            t.wYear,
            t.wMonth,
            t.wDay,
            t.wHour,
            t.wMinute,
            t.wSecond,
            crate::update::APP_VERSION,
            std::process::id()
        );
    }
    #[cfg(not(windows))]
    if leave_own_console(&log) {
        let (y, mo, d, h, mi, se) = local_time();
        crate::log!(
            "==== lobby started {y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{se:02}, v{}, pid {}",
            crate::update::APP_VERSION,
            std::process::id()
        );
    }
    // The Mac: the lobby shows the way to missing permissions (no system
    // prompts at start), and as the host (no service) keeps the Mac awake.
    #[cfg(target_os = "macos")]
    if !backend::PREVIEW {
        crate::macsys::log_host_permissions();
        crate::power::stay_awake_on_mains();
    }
    let deploy_outcome = if !backend::PREVIEW {
        crate::deploy::maybe_apply_adjacent_deploy_toml(&key)
    } else {
        None
    };
    let hidden = a.hidden || deploy_outcome.as_ref().is_some_and(|o| !o.open_lobby);
    crate::goaway::install(false);
    let view_args = a.view_args.map(|s| s.split_whitespace().map(String::from).collect()).unwrap_or_default();
    let b = backend::Backend::start(key.clone(), view_args, !a.no_lan, !hidden, a.own_node)?;
    if let Some(receipt) = deploy_outcome.and_then(|o| o.after_elevation) {
        b.service_after_deploy(receipt);
    }
    // No tray icon in the preview: the real lobby finds its window by the
    // tray's class. Closing the preview's window quits it.
    if !backend::PREVIEW {
        let (shown, quit) = (b.clone(), b.clone());
        tray::spawn(&key, move || shown.set_visible(true), move || quit.quit());
    }
    {
        // Closing the window (or Windows ending the session) ends the
        // sessions this computer hosts, with a reason.
        let b = b.clone();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
            let code = rt.block_on(crate::goaway::wait());
            b.flush_undoables();
            b.goodbye(code);
            crate::goaway::done();
            std::process::exit(0);
        });
    }
    let r = ui::run(b.clone(), hidden);
    b.flush_undoables();
    b.goodbye(net::CLOSE_STOPPED);
    r
}
