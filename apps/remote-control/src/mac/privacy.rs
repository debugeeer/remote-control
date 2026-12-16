//! macOS privacy screen: while a controller asks for it, every physical
//! display shows a cover ("this Mac is being controlled") and the Mac's own
//! keyboard and mouse do nothing, while the controller still sees and uses
//! the real desktop.
//!
//! The cover is a process of its own (`remote-control privacy-cover`): AppKit
//! windows need a main thread with an event loop, which a headless host does
//! not have. Its windows sit above everything (menu bar, Dock, full-screen
//! apps), let clicks through to what is under them, and are left out of the
//! capture (`sck` skips the windows of `cover_pid()`). Its event tap drops
//! every input event but those the host injects (`inject` marks them with
//! `INJECTED_MARK`).
//!
//! The rules are those of the Windows privacy screen: turned off by the
//! controller, the cover goes at once; when the controller drops, the host
//! waits `RECONNECT_GRACE` for it to come back, then locks the screen first
//! and only then takes the cover away, so nobody at the Mac sees the
//! unlocked desktop. The cover does the same by itself when the host goes
//! away without a word (a crash: its stdin closes; a hang: no ping for 15 s).

#![allow(dead_code)]

use std::{
    ffi::c_void,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};

use crate::{
    i18n::tr,
    log,
    proto::{VdisplayHello, VdisplaySpec},
    vdisplay::{self, DisplayKind, VirtualDisplayInfo, VirtualDisplayManager},
};

/// Grace period after an unexpected disconnect before locking and taking the cover away.
pub const RECONNECT_GRACE: Duration = Duration::from_secs(12);
/// Shorter grace period when QUIC already waited `IDLE_TIMEOUT` (10 s) to detect silence.
pub const TIMEOUT_RECONNECT_GRACE: Duration = Duration::from_secs(4);

/// `kCGEventSourceUserData` of every event the host injects: the cover's
/// event tap lets these through and drops the rest.
pub const INJECTED_MARK: i64 = 0x5243_494E_4A; // "RCINJ"

/// How often the host tells the cover it is still there, and how long the
/// cover waits for that before it locks the screen and goes.
const PING_EVERY: Duration = Duration::from_secs(2);
const PING_TIMEOUT: Duration = Duration::from_secs(15);

static COVER_PID: AtomicU32 = AtomicU32::new(0);
static COVER_GEN: AtomicU64 = AtomicU64::new(0);

/// The cover process while it is up (0: none): the capture leaves its windows out.
pub fn cover_pid() -> u32 {
    COVER_PID.load(Ordering::SeqCst)
}

/// Changes whenever the cover comes or goes: the capture loop then starts
/// again with the right windows left out.
pub fn cover_gen() -> u64 {
    COVER_GEN.load(Ordering::SeqCst)
}

pub fn recovery_path(key_path: &Path) -> PathBuf {
    key_path.with_file_name("privacy.recover")
}

pub(crate) fn should_cancel_grace(owner_peer: &str, connected_peer: &str) -> bool {
    !owner_peer.is_empty() && owner_peer == connected_peer
}

#[derive(Clone, Copy)]
pub(crate) enum PrivacyRequest {
    Manual,
    Automatic,
}

pub(crate) fn confirmed_headless(_vd: Option<&VirtualDisplayManager>) -> Result<bool> {
    Err(vdisplay::unsupported())
}

/// A saved custom size without permission to auto-create a headless display
/// (the viewer's `VdisplayHello::auto_mode`; same value as on Windows).
pub(crate) const PRIVACY_CUSTOM_ONLY: u8 = 3;

/// The privacy screen needs no virtual display on the Mac.
pub(crate) fn preferred_spec(_hello: &VdisplayHello) -> Option<VdisplaySpec> {
    None
}

/// A Windows pop-out waiting for a display layout; never on the Mac.
#[derive(Debug)]
pub(crate) struct LayoutNotReady;
impl std::fmt::Display for LayoutNotReady {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(tr("隐私屏副窗尚未就绪", "Private displays are not ready"))
    }
}
impl std::error::Error for LayoutNotReady {}

/// A Windows private pop-out without its grant; never on the Mac.
#[derive(Debug)]
pub(crate) struct PrivatePopoutNeedsGrant;
impl std::fmt::Display for PrivatePopoutNeedsGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(tr("此副窗未获得隐私屏授权", "This window has no private display authorization"))
    }
}
impl std::error::Error for PrivatePopoutNeedsGrant {}

/// The close reason a Windows host gives when its display layout is not back
/// yet (viewers on a Mac show the text for it too).
pub(crate) const RESTORE_INCOMPLETE: &[u8] = b"privacy display restore incomplete";

pub(crate) fn restore_incomplete() -> &'static str {
    tr("屏幕布局尚未恢复，远程画面已停止；请重新连接以重试",
       "Display restore incomplete. Remote video stopped; reconnect to retry")
}

fn no_virtual_displays() -> anyhow::Error {
    vdisplay::unsupported()
}

/// The helper either never started or was confirmed gone before it became ready.
#[derive(Debug)]
struct CoverNotStarted;
impl std::fmt::Display for CoverNotStarted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(tr("隐私屏没能打开", "The privacy screen did not start"))
    }
}

#[test]
fn only_a_confirmed_failed_cover_can_reopen_the_same_output_epoch() {
    let privacy = PrivacyController::default();
    let output = crate::video_tx::OutputFence::default();
    let epoch = cover_gen();
    let failure = anyhow!("startup timeout").context(CoverNotStarted);
    assert!(output.block());
    privacy.resume_failed_cover(&anyhow!("unknown child state"), epoch, &output, 1);
    privacy.resume_failed_cover(&failure, epoch.wrapping_add(1), &output, 1);
    privacy.resume_failed_cover(&failure, epoch, &output, 3);
    assert_eq!(output.generation(), 1);
    privacy.resume_failed_cover(&failure, epoch, &output, 1);
    assert!(output.permits(2));
}

struct Active {
    // Immutable for this helper; grace cancellation changes Control::generation.
    epoch: u64,
    owner_peer_id: String,
    child: Child,
    // Only the ping thread writes to the pipe. A blocked write must not
    // monopolize the controller or prevent us from reaping the helper.
    stop: std::sync::mpsc::Sender<Stop>,
}

struct Stop {
    lock_first: bool,
    written: std::sync::mpsc::Sender<std::io::Result<()>>,
}

enum StopGuard {
    Grace(u64),
    Active(u64),
}

#[derive(Default)]
enum Cover {
    #[default]
    Idle,
    Starting { owner: String, cancelled: bool },
    Active(Active),
    Stopping,
    Unconfirmed { owner: String, child: Child },
}

#[derive(Default)]
struct Control {
    cover: Cover,
    pending_lock_peer: Option<String>,
    generation: u64,
}

impl Control {
    fn invalidate(&mut self) -> u64 {
        self.pending_lock_peer = None;
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }

    // Idle means there is no cover, not that another peer owns the grace timer.
    fn can_replace_grace(&self, peer: &str) -> bool {
        self.pending_lock_peer.as_deref().is_none_or(|owner| should_cancel_grace(owner, peer))
    }

    fn reserve_grace(&mut self, peer: &str, cover: bool) -> Option<u64> {
        match &self.cover {
            Cover::Active(a) if cover && a.owner_peer_id == peer => {}
            Cover::Idle if !cover && self.can_replace_grace(peer) => {}
            _ => return None,
        }
        let epoch = self.invalidate();
        if !cover { self.pending_lock_peer = Some(peer.into()); }
        Some(epoch)
    }

    fn take_lost(&mut self, ping: Option<(u64, bool)>) -> Option<Active> {
        let Cover::Active(a) = &mut self.cover else { return None; };
        if ping.is_some_and(|(epoch, _)| epoch != a.epoch) { return None; }
        if matches!(a.child.try_wait(), Ok(None)) && !ping.is_some_and(|(_, broken)| broken) {
            return None;
        }
        self.invalidate();
        let Cover::Active(a) = std::mem::replace(&mut self.cover, Cover::Stopping) else { unreachable!() };
        Some(a)
    }

    fn connected(&mut self, peer: &str) -> bool {
        let active = matches!(&self.cover, Cover::Active(a) if should_cancel_grace(&a.owner_peer_id, peer));
        if active || self.pending_lock_peer.as_deref().is_some_and(|owner| should_cancel_grace(owner, peer)) {
            self.invalidate();
        }
        active
    }

    fn failed_start(&mut self, error: anyhow::Error) -> anyhow::Error {
        let cancelled = matches!(self.cover, Cover::Starting { cancelled: true, .. });
        self.cover = Cover::Idle;
        // A stop or revocation during startup must never reopen remote output.
        if cancelled { error } else { error.context(CoverNotStarted) }
    }

    fn expired(&self, peer: &str, generation: u64) -> bool {
        self.generation == generation && match &self.cover {
            Cover::Active(a) => a.owner_peer_id == peer,
            Cover::Idle => self.pending_lock_peer.as_deref() == Some(peer),
            _ => false,
        }
    }
}

#[derive(Clone, Default)]
pub struct PrivacyController {
    op_lock: Arc<Mutex<Control>>,
}

const STOP_BUDGET: Duration = Duration::from_secs(10);
const REAP_RESERVE: Duration = Duration::from_millis(500);

fn remaining(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

fn send_stop(stop: &std::sync::mpsc::Sender<Stop>, lock_first: bool, deadline: Instant) -> Result<()> {
    let (written, rx) = std::sync::mpsc::channel();
    stop.send(Stop { lock_first, written }).map_err(|_| anyhow!("cover writer stopped"))?;
    rx.recv_timeout(remaining(deadline).min(REAP_RESERVE))
        .context("cover did not acknowledge pipe write")?.context("writing cover stop")
}

// try_wait reaps the child on success. Never call unbounded wait(), even
// after kill: its return value alone cannot prove the helper exited.
fn reap(
    child: &mut impl CoverChild,
    deadline: Instant,
    mut result: Result<()>,
) -> (bool, Result<()>) {
    let mut forced = false;
    loop {
        match child.poll() {
            Ok(Some(success)) => {
                if !success && result.is_ok() {
                    result = Err(anyhow!("privacy cover exited without confirming restoration"));
                }
                return (true, result);
            }
            Err(e) => result = Err(e).context("checking privacy cover exit"),
            Ok(None) => {}
        }
        if !forced && (result.is_err() || remaining(deadline) <= REAP_RESERVE) {
            forced = true;
            if let Err(e) = child.terminate() {
                result = Err(e).context("terminating privacy cover");
            } else if result.is_ok() {
                result = Err(anyhow!("privacy cover stop timed out; forced exit"));
            }
            continue;
        }
        let left = remaining(deadline);
        if left.is_zero() {
            return (false, result.context("privacy cover exit not confirmed"));
        }
        thread::sleep(left.min(Duration::from_millis(25)));
    }
}

trait CoverChild {
    fn poll(&mut self) -> std::io::Result<Option<bool>>;
    fn terminate(&mut self) -> std::io::Result<()>;
}

impl CoverChild for Child {
    fn poll(&mut self) -> std::io::Result<Option<bool>> {
        self.try_wait().map(|status| status.map(|s| s.success()))
    }
    fn terminate(&mut self) -> std::io::Result<()> { self.kill() }
}

// Report readiness immediately, but keep the pipe open through the helper's last write.
fn drain_cover_stdout(
    stdout: impl std::io::Read,
    tx: std::sync::mpsc::Sender<std::io::Result<Option<String>>>,
) -> std::io::Result<u64> {
    let mut reader = BufReader::new(stdout);
    let _ = tx.send((&mut reader).lines().next().transpose());
    std::io::copy(&mut reader, &mut std::io::sink())
}

fn ready(child: &mut Child, deadline: Instant, cancelled: impl Fn() -> bool) -> Result<std::process::ChildStdin> {
    let stdout = child.stdout.take().context("no cover stdout")?;
    let (tx, rx) = std::sync::mpsc::channel();
    thread::Builder::new().name("privacy-cover-out".into()).spawn(move || drain_cover_stdout(stdout, tx))?;
    let until = deadline.min(Instant::now() + Duration::from_secs(8));
    let line = loop {
        if cancelled() { bail!("privacy cover start cancelled"); }
        match rx.recv_timeout(remaining(until).min(Duration::from_millis(100))) {
            Ok(line) => break line?.context("cover exited before ready")?,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) if Instant::now() < until => continue,
            Err(e) => return Err(e).context("waiting for privacy cover"),
        }
    };
    let count = line.strip_prefix("ready: ").and_then(|s| s.split_whitespace().next())
        .and_then(|n| n.parse::<usize>().ok()).unwrap_or_default();
    if count == 0 || child.try_wait()?.is_some() {
        bail!("privacy cover not ready: {line}");
    }
    child.stdin.take().context("no cover stdin")
}

fn start_ping(control: &Arc<Mutex<Control>>, epoch: u64, mut stdin: std::process::ChildStdin)
    -> Result<std::sync::mpsc::Sender<Stop>> {
    let control = Arc::downgrade(control);
    let (tx, rx) = std::sync::mpsc::channel::<Stop>();
    thread::Builder::new().name("privacy-ping".into()).spawn(move || loop {
        match rx.recv_timeout(PING_EVERY) {
            Ok(Stop { lock_first, written }) => {
                let _ = written.send(stdin.write_all(if lock_first { b"lock\n" } else { b"off\n" }));
                break;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                let broken = stdin.write_all(b"ping\n").is_err();
                let Some(op_lock) = control.upgrade() else { break; };
                drop(PrivacyController { op_lock }.checked(Some((epoch, broken))));
                if broken { break; }
            }
            Err(_) => break,
        }
    })?;
    Ok(tx)
}

impl PrivacyController {
    pub fn new(_key_path: PathBuf, _service: bool, _vdisplay: Option<VirtualDisplayManager>) -> Self {
        PrivacyController::default()
    }

    // The first observer of a dead helper reserves Stopping. Reap outside
    // the lock; neither a delayed ping nor a reconnect may adopt its state.
    fn checked(&self, ping: Option<(u64, bool)>) -> std::sync::MutexGuard<'_, Control> {
        let mut state = self.op_lock.lock().unwrap();
        let Some(mut lost) = state.take_lost(ping) else { return state; };
        drop(state);
        crate::host::stop_desktops_for_recovery();
        log!("privacy: helper lost; remote desktop stopped, cover not confirmed");
        let _ = thread::Builder::new().name("privacy-notice".into()).spawn(|| {
            let script = tr(
                r#"display notification "隐私屏意外中断，远程桌面已停止。请检查这台 Mac。" with title "Remote Control""#,
                r#"display notification "Privacy screen interrupted. Remote desktop stopped. Check this Mac." with title "Remote Control""#,
            );
            if !Command::new("/usr/bin/osascript").args(["-e", script]).status().is_ok_and(|s| s.success()) {
                log!("privacy: local notification unavailable");
            }
        });
        let (gone, _) = reap(&mut lost.child, Instant::now() + REAP_RESERVE, Err(anyhow!("privacy cover lost")));
        state = self.op_lock.lock().unwrap();
        if gone { COVER_PID.store(0, Ordering::SeqCst); }
        COVER_GEN.fetch_add(1, Ordering::SeqCst);
        state.cover = Cover::Unconfirmed { owner: lost.owner_peer_id, child: lost.child };
        state
    }

    pub fn is_active(&self) -> bool {
        matches!(self.checked(None).cover, Cover::Active(_))
    }

    pub(crate) fn is_recovering(&self) -> bool {
        matches!(self.checked(None).cover,
            Cover::Stopping | Cover::Unconfirmed { .. } | Cover::Starting { cancelled: true, .. })
    }

    /// Only a confirmed active cover can be reused by its authorized owner.
    pub(crate) fn prepare_primary(&self, peer: &str, trusted: bool) -> Result<bool> {
        let mut state = self.checked(None);
        // A confirmed exit is not confirmation of privacy. Refuse this
        // handoff; only a fresh connection can start an uncovered session.
        if let Cover::Unconfirmed { child, .. } = &mut state.cover && child.try_wait()?.is_some() {
            if COVER_PID.swap(0, Ordering::SeqCst) != 0 { COVER_GEN.fetch_add(1, Ordering::SeqCst); }
            state.cover = Cover::Idle;
            bail!("{}", restore_incomplete());
        }
        match &state.cover {
            Cover::Idle => {}
            Cover::Active(a) if trusted && a.owner_peer_id == peer => {}
            Cover::Active(_) => bail!("{}", tr("隐私屏已被占用或未获授权", "Privacy screen busy or not authorized")),
            _ => bail!("{}", restore_incomplete()),
        }
        Ok(state.connected(peer))
    }

    /// No remote scaling on the Mac (the host offers no range).
    pub(crate) fn set_display_dpi(&self, _m: &crate::proto::MonitorDesc, _percent: u16, _peer: &str, _session_id: usize) -> Result<()> {
        bail!("{}", tr("这台 Mac 不支持远程调整缩放", "This Mac does not support remote display scaling"))
    }

    pub(crate) fn restore_dpi_if_idle(&self) {}

    pub fn popout_grant(&self, _peer: &str, _conn: &iroh::endpoint::Connection) -> Option<crate::proto::Msg> {
        None
    }

    pub fn end_popout_parent(&self, _sid: usize) {}

    pub fn admit_detached(&self, _peer: &str, _id: &str, _grant: Option<&str>, _register: impl FnOnce(Option<(&str, bool)>)) -> Result<()> {
        Err(crate::monitors::DisplayUnavailable.into())
    }

    /// Virtual displays a disconnect must keep: none on the Mac.
    pub(crate) fn restore_targets(&self, _vd: &VirtualDisplayManager) -> Vec<String> {
        Vec::new()
    }

    pub(crate) fn move_primary(
        &self,
        _peer: &str,
        _sid: usize,
        _old: &str,
        _target: &crate::proto::MonitorDesc,
        _bound: &Arc<AtomicBool>,
        _for_close: bool,
    ) -> Result<bool> {
        Err(crate::monitors::DisplayUnavailable.into())
    }

    pub(crate) fn recover_local_layout(&self) -> Result<()> {
        Err(no_virtual_displays())
    }

    pub(crate) fn accept_current_layout_local(&self) -> Result<()> {
        Err(no_virtual_displays())
    }

    pub(crate) fn create_local_display(
        &self,
        _vd: &VirtualDisplayManager,
        _w: u16,
        _h: u16,
        _hz: u16,
    ) -> Result<VirtualDisplayInfo> {
        Err(no_virtual_displays())
    }

    pub(crate) fn close_local_display(
        &self,
        _vd: &VirtualDisplayManager,
        _id: &str,
    ) -> Result<VirtualDisplayInfo> {
        Err(no_virtual_displays())
    }

    pub(crate) fn restore_remembered_displays(
        &self,
        _vd: &VirtualDisplayManager,
        _peer: &str,
        _name: &str,
        _req: &[VdisplaySpec],
        _cancelled: impl Fn() -> bool,
    ) -> vdisplay::RestoreOutcome {
        vdisplay::RestoreOutcome { snapshot: Vec::new(), error: Some(vdisplay::Unsupported.to_string()) }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_display(
        &self,
        _vd: &VirtualDisplayManager,
        _peer_id: &str,
        _peer_name: &str,
        _kind: DisplayKind,
        _width: u16,
        _height: u16,
        _hz: u16,
        _dpi_percent: u16,
    ) -> Result<VirtualDisplayInfo> {
        Err(no_virtual_displays())
    }

    pub fn close_display_if_present(&self, _vd: &VirtualDisplayManager, _id: &str, _before: impl FnOnce()) -> Result<Option<VirtualDisplayInfo>> {
        Err(no_virtual_displays())
    }

    pub fn close_display_by_slot(&self, _vd: &VirtualDisplayManager, _slot: u8) -> Result<VirtualDisplayInfo> {
        Err(no_virtual_displays())
    }

    /// Nothing to put back after a crash: the cover is a process, and it
    /// locks the screen and goes when the host does.
    pub fn recover_if_needed(&self) {}

    /// Turns the privacy screen on for `peer_id`. The answer is the display
    /// the controller should look at: always `Some("")` here, whichever it
    /// looks at now (Windows answers its private virtual display, or `None`
    /// when it did not turn on). There are no pop-out windows to close first.
    pub fn enable(
        &self,
        peer_id: &str,
        peer_name: &str,
        _preferred: Option<VdisplaySpec>,
        _request: PrivacyRequest,
        _close_detached: impl FnOnce(),
    ) -> Result<Option<String>> {
        self.cover(peer_id, peer_name).map(Some)
    }

    pub(crate) fn resume_failed_cover(&self, err: &anyhow::Error, epoch: u64,
        output: &crate::video_tx::OutputFence, blocked: u64) {
        if err.is::<CoverNotStarted>() && let Ok(state) = self.op_lock.try_lock()
            && cover_gen() == epoch && matches!(state.cover, Cover::Idle)
        {
            output.resume_verified(blocked, true);
        }
    }

    fn cover(&self, peer_id: &str, peer_name: &str) -> Result<String> {
        {
            let mut state = self.checked(None);
            match &state.cover {
                Cover::Active(a) if a.owner_peer_id == peer_id => {
                    state.invalidate();
                    return Ok(String::new());
                }
                Cover::Idle if state.can_replace_grace(peer_id) => {}
                Cover::Idle => return Err(anyhow!("another controller has a pending lock").context(CoverNotStarted)),
                _ => bail!("privacy cover busy or recovery not confirmed"),
            }
            state.invalidate();
            state.cover = Cover::Starting { owner: peer_id.into(), cancelled: false };
        }
        let deadline = Instant::now() + STOP_BUDGET;
        let spawn = std::env::current_exe().and_then(|exe| Command::new(exe)
            .args(["privacy-cover", "--name", peer_name])
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn());
        let mut child = match spawn {
            Ok(child) => child,
            Err(e) => {
                let error = anyhow::Error::from(e).context("starting the privacy cover");
                return Err(self.op_lock.lock().unwrap().failed_start(error));
            }
        };
        let started = ready(&mut child, deadline, || {
            matches!(self.op_lock.lock().unwrap().cover, Cover::Starting { cancelled: true, .. })
        });
        let error = {
            let mut state = self.op_lock.lock().unwrap();
            match started {
                Ok(stdin) if matches!(&state.cover, Cover::Starting { owner, cancelled: false } if owner == peer_id) => {
                    let epoch = state.generation;
                    match start_ping(&self.op_lock, epoch, stdin) {
                        Ok(stop) => {
                            COVER_PID.store(child.id(), Ordering::SeqCst);
                            COVER_GEN.fetch_add(1, Ordering::SeqCst);
                            state.cover = Cover::Active(Active { epoch, owner_peer_id: peer_id.into(), child, stop });
                            return Ok(String::new());
                        }
                        Err(e) => e,
                    }
                }
                Ok(_) => anyhow!("privacy cover start cancelled"),
                Err(e) => e,
            }
        };
        let (gone, result) = reap(&mut child, deadline, Err(error));
        let error = result.expect_err("failed startup cannot become a successful stop");
        let mut state = self.op_lock.lock().unwrap();
        if gone { return Err(state.failed_start(error)); }
        state.cover = Cover::Unconfirmed { owner: peer_id.into(), child };
        Err(error)
    }

    pub fn disable_from_peer(&self, peer: &str, lock_first: bool) -> Result<()> {
        self.stop(Some(peer), None, lock_first)
    }

    pub fn disable(&self, lock_first: bool) -> Result<()> {
        self.stop(None, None, lock_first)
    }

    fn stop(&self, peer: Option<&str>, guard: Option<StopGuard>, lock_first: bool) -> Result<()> {
        let deadline = Instant::now() + STOP_BUDGET;
        let (owner, mut child, stop) = {
            let mut state = self.op_lock.lock().unwrap();
            let allowed = match guard {
                Some(StopGuard::Grace(generation)) => peer.is_some_and(|p|
                    state.expired(p, generation) && !crate::host::peer_has_desktop(p)),
                Some(StopGuard::Active(epoch)) => matches!(&state.cover, Cover::Active(a) if a.epoch == epoch),
                None => true,
            };
            if !allowed { return Ok(()); }
            let owner = match &state.cover {
                Cover::Idle => {
                    if peer.is_none_or(|p| state.can_replace_grace(p)) { state.invalidate(); }
                    return Ok(());
                }
                Cover::Stopping => bail!("{}", restore_incomplete()),
                Cover::Starting { owner, .. } | Cover::Unconfirmed { owner, .. } => owner,
                Cover::Active(a) => &a.owner_peer_id,
            };
            if peer.is_some_and(|p| p != owner) {
                bail!("仅原主控可关闭隐私屏 / Only the owning controller may disable privacy screen");
            }
            state.invalidate();
            if let Cover::Starting { cancelled, .. } = &mut state.cover {
                *cancelled = true;
                bail!("{}", restore_incomplete());
            }
            match std::mem::replace(&mut state.cover, Cover::Stopping) {
                Cover::Active(a) => (a.owner_peer_id, a.child, Some(a.stop)),
                Cover::Unconfirmed { owner, child } => (owner, child, None),
                _ => unreachable!(),
            }
        };
        let write = match stop {
            Some(tx) => send_stop(&tx, lock_first, deadline),
            None => Err(anyhow!("retrying an unconfirmed cover exit")),
        };
        let (gone, result) = reap(&mut child, deadline, write);
        let mut state = self.op_lock.lock().unwrap();
        if gone {
            COVER_PID.store(0, Ordering::SeqCst);
            COVER_GEN.fetch_add(1, Ordering::SeqCst);
            state.cover = Cover::Idle;
        } else {
            state.cover = Cover::Unconfirmed { owner, child };
        }
        result
    }

    pub fn protected_display(&self) -> Option<String> {
        self.is_active().then(String::new)
    }

    pub fn lock_error(&self) -> String {
        if self.is_recovering() { restore_incomplete().into() } else { String::new() }
    }

    pub fn on_peer_connected(&self, peer_id: &str) -> bool {
        self.checked(None).connected(peer_id)
    }

    pub fn lock_on_disconnect(&self, peer_id: &str, grace: Duration) {
        self.schedule(peer_id, grace, false);
    }

    pub fn on_peer_disconnected(&self, peer_id: &str, grace: Duration) {
        self.schedule(peer_id, grace, true);
    }

    fn schedule(&self, peer: &str, grace: Duration, cover: bool) {
        let epoch = {
            let mut state = self.op_lock.lock().unwrap();
            if crate::host::peer_has_desktop(peer) { return; }
            let Some(epoch) = state.reserve_grace(peer, cover) else { return; };
            epoch
        };
        let (ctrl, peer) = (self.clone(), peer.to_owned());
        let task = thread::Builder::new().name("privacy-grace".into()).spawn(move || {
            thread::sleep(grace);
            if cover {
                if let Err(e) = ctrl.stop(Some(&peer), Some(StopGuard::Grace(epoch)), true) {
                    log!("privacy: disconnect restore failed: {e:#}");
                }
            } else {
                let mut state = ctrl.op_lock.lock().unwrap();
                if !state.expired(&peer, epoch) || crate::host::peer_has_desktop(&peer) { return; }
                state.invalidate();
                drop(state);
                lock_screen();
            }
        });
        if let Err(e) = task { log!("privacy: could not schedule cleanup: {e}"); }
    }

    /// Cancel before the local request returns. Only a live cover needs a stop worker.
    pub(crate) fn prepare_host_disconnect(&self) -> Option<u64> {
        let mut state = self.checked(None);
        match &mut state.cover {
            Cover::Active(a) => Some(a.epoch),
            Cover::Starting { cancelled, .. } => {
                *cancelled = true;
                None
            }
            _ => None,
        }
    }

    pub(crate) fn on_host_disconnect_epoch(&self, epoch: u64) {
        if let Err(e) = self.stop(None, Some(StopGuard::Active(epoch)), true) {
            log!("privacy: disconnect restore failed: {e:#}");
        }
    }

    /// On logout, restart or shutdown nothing is locked.
    pub fn shutdown(&self, os_shutdown: bool) -> Result<()> {
        self.disable(!os_shutdown)
    }
}

#[cfg(test)]
mod exit_tests {
    use super::*;

    struct Fake {
        exited: bool,
        kill_ok: bool,
    }

    impl CoverChild for Fake {
        fn poll(&mut self) -> std::io::Result<Option<bool>> { Ok(self.exited.then_some(true)) }
        fn terminate(&mut self) -> std::io::Result<()> {
            if !self.kill_ok { return Err(std::io::Error::other("not confirmed")); }
            self.exited = true;
            Ok(())
        }
    }

    #[test]
    fn ready_precedes_eof_and_stdout_stays_open() -> Result<()> {
        let (reader, mut writer) = std::io::pipe()?;
        let (tx, rx) = std::sync::mpsc::channel();
        let drain = thread::spawn(move || drain_cover_stdout(reader, tx));
        writer.write_all(b"ready: 1\n")?;
        assert_eq!(rx.recv_timeout(Duration::from_secs(2))??.as_deref(), Some("ready: 1"));
        writer.write_all(b"exit\n")?;
        drop(writer);
        assert_eq!(drain.join().unwrap()?, 5);
        Ok(())
    }

    #[test]
    fn failed_pipe_kill_and_late_reap_are_distinct() {
        let mut child = Fake { exited: false, kill_ok: false };
        let (gone, result) = reap(&mut child, Instant::now(), Ok(()));
        assert!(!gone && result.is_err());
        child.kill_ok = true;
        let (gone, result) = reap(&mut child, Instant::now(), Err(anyhow!("broken pipe")));
        assert!(gone && result.is_err());
        let (gone, result) = reap(&mut child, Instant::now(), Ok(()));
        assert!(gone && result.is_ok());
    }

    #[test]
    fn cancelled_start_cannot_resume_output() {
        let ctrl = PrivacyController::default();
        ctrl.op_lock.lock().unwrap().cover = Cover::Starting { owner: "peer".into(), cancelled: false };
        assert!(ctrl.shutdown(true).is_err());
        assert!(ctrl.is_recovering());
        let error = ctrl.op_lock.lock().unwrap().failed_start(anyhow!("cancelled"));
        assert!(!error.is::<CoverNotStarted>());
        assert!(!ctrl.is_active());
    }

    #[test]
    fn host_disconnect_preserves_idle_grace_but_cancels_start() {
        let ctrl = PrivacyController::default();
        let epoch = ctrl.op_lock.lock().unwrap().reserve_grace("peer", false).unwrap();
        assert_eq!(ctrl.prepare_host_disconnect(), None);
        let mut state = ctrl.op_lock.lock().unwrap();
        assert!(state.expired("peer", epoch));
        state.invalidate();
        state.cover = Cover::Starting { owner: "peer".into(), cancelled: false };
        drop(state);
        assert_eq!(ctrl.prepare_host_disconnect(), None);
        assert!(ctrl.is_recovering());
        let error = ctrl.op_lock.lock().unwrap().failed_start(anyhow!("cancelled"));
        assert!(!error.is::<CoverNotStarted>());
    }

    #[test]
    fn stale_host_disconnect_preserves_new_idle_grace() {
        let ctrl = PrivacyController::default();
        let old_epoch = ctrl.op_lock.lock().unwrap().invalidate();
        let grace = ctrl.op_lock.lock().unwrap().reserve_grace("new", false).unwrap();
        ctrl.on_host_disconnect_epoch(old_epoch);
        let state = ctrl.op_lock.lock().unwrap();
        assert_eq!(state.pending_lock_peer.as_deref(), Some("new"));
        assert!(state.expired("new", grace));
    }

    #[test]
    fn only_the_current_ping_can_retire_an_exited_helper() {
        // No cover windows, screen lock, notification or live session.
        let mut child = Command::new("/usr/bin/true").spawn().unwrap();
        child.wait().unwrap();
        let (stop, _rx) = std::sync::mpsc::channel();
        let mut state = Control {
            cover: Cover::Active(Active { epoch: 5, owner_peer_id: "peer".into(), child, stop }),
            generation: 5, ..Default::default()
        };
        assert!(state.connected("peer"));
        assert!(state.take_lost(Some((4, true))).is_none());
        assert!(state.take_lost(Some((5, false))).is_some());
        assert!(matches!(state.cover, Cover::Stopping));
        assert!(state.take_lost(None).is_none());
    }

    #[test]
    fn foreign_cover_stop_and_schedule_preserve_the_original_grace() {
        let ctrl = PrivacyController::default();
        // Reserve without arming a real screen lock or starting a helper.
        let epoch = ctrl.op_lock.lock().unwrap().reserve_grace("owner", false).unwrap();
        assert!(!ctrl.prepare_primary("other", true).unwrap());
        assert!(ctrl.cover("other", "Other").unwrap_err().is::<CoverNotStarted>());
        assert!(ctrl.op_lock.lock().unwrap().expired("owner", epoch));
        ctrl.stop(Some("other"), None, false).unwrap();
        assert!(ctrl.op_lock.lock().unwrap().expired("owner", epoch));
        let mut state = ctrl.op_lock.lock().unwrap();
        assert_eq!(state.reserve_grace("other", false), None);
        assert_eq!(state.reserve_grace("other", true), None);
        assert!(state.expired("owner", epoch));
        let next = state.reserve_grace("owner", false).unwrap();
        assert!(!state.expired("owner", epoch));
        assert!(state.expired("owner", next));
    }

    #[test]
    fn only_the_owner_or_local_stop_cancels_idle_grace() {
        let ctrl = PrivacyController::default();
        for peer in [Some("owner"), None] {
            let epoch = ctrl.op_lock.lock().unwrap().reserve_grace("owner", false).unwrap();
            ctrl.stop(peer, None, false).unwrap();
            let state = ctrl.op_lock.lock().unwrap();
            assert!(!state.expired("owner", epoch));
            assert!(state.pending_lock_peer.is_none());
        }
    }

    #[test]
    fn expired_timer_needs_the_same_owner_and_epoch() {
        let mut state = Control { pending_lock_peer: Some("old".into()), ..Default::default() };
        assert!(!state.expired("new", 0));
        assert!(state.expired("old", 0));
        assert!(!state.connected("new"));
        assert!(state.expired("old", 0));
        state.connected("old");
        state.pending_lock_peer = Some("old".into());
        assert!(!state.expired("old", 0));
        assert!(state.expired("old", 1));
        state.cover = Cover::Stopping;
        assert!(!state.expired("old", 1));
    }
}

/// Locks the screen (as ⌃⌘Q does): `SACLockScreenImmediate` from the
/// system's private login framework, looked up at run time; else the display
/// sleeps (which locks when a password is required after sleep).
pub fn lock_screen() {
    const LOGIN: &std::ffi::CStr = c"/System/Library/PrivateFrameworks/login.framework/Versions/Current/login";
    unsafe {
        let lib = libc::dlopen(LOGIN.as_ptr(), libc::RTLD_LAZY);
        if !lib.is_null() {
            let f = libc::dlsym(lib, c"SACLockScreenImmediate".as_ptr());
            if !f.is_null() {
                let lock: extern "C" fn() -> i32 = std::mem::transmute(f);
                lock();
                return;
            }
        }
    }
    let _ = std::process::Command::new("/usr/bin/pmset").arg("displaysleepnow").status();
}

/// Locks the screen and waits (up to `wait`) until the lock screen is up.
fn lock_and_wait(wait: Duration) -> bool {
    lock_screen();
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline {
        if crate::desktop::screen_locked() {
            return true;
        }
        thread::sleep(Duration::from_millis(100));
    }
    crate::desktop::screen_locked()
}

// ---- the cover process

type CGEventRef = *mut c_void;
type CFMachPortRef = *mut c_void;
type CFRunLoopSourceRef = *mut c_void;
type CGEventTapCallBack = extern "C" fn(*mut c_void, u32, CGEventRef, *mut c_void) -> CGEventRef;

const K_CG_HID_EVENT_TAP: u32 = 0;
const K_CG_SESSION_EVENT_TAP: u32 = 1;
const K_CG_HEAD_INSERT_EVENT_TAP: u32 = 0;
const K_CG_EVENT_TAP_OPTION_DEFAULT: u32 = 0;
const K_CG_EVENT_SOURCE_USER_DATA: u32 = 42;
const K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
const K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: CGEventTapCallBack,
        user_info: *mut c_void,
    ) -> CFMachPortRef;
    fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
    fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
    fn CGShieldingWindowLevel() -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFMachPortCreateRunLoopSource(alloc: *const c_void, port: CFMachPortRef, order: isize) -> CFRunLoopSourceRef;
    fn CFRunLoopGetMain() -> *mut c_void;
    fn CFRunLoopAddSource(rl: *mut c_void, source: CFRunLoopSourceRef, mode: *const c_void);
    static kCFRunLoopCommonModes: *const c_void;
}

/// The event tap, so the callback can turn it back on.
static TAP: AtomicU64 = AtomicU64::new(0);

extern "C" fn tap_cb(_proxy: *mut c_void, ty: u32, ev: CGEventRef, _info: *mut c_void) -> CGEventRef {
    if ty == K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT || ty == K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT {
        let tap = TAP.load(Ordering::SeqCst) as CFMachPortRef;
        if !tap.is_null() {
            unsafe { CGEventTapEnable(tap, true) };
        }
        return ev;
    }
    if ev.is_null() || unsafe { CGEventGetIntegerValueField(ev, K_CG_EVENT_SOURCE_USER_DATA) } == INJECTED_MARK {
        return ev;
    }
    std::ptr::null_mut()
}

/// Drops the Mac's own keyboard and mouse (all but the injected events):
/// at the HID level where allowed (the pointer stays put), else at the
/// session level. Needs Accessibility.
fn block_local_input() -> Result<&'static str> {
    for (tap, name) in [(K_CG_HID_EVENT_TAP, "HID"), (K_CG_SESSION_EVENT_TAP, "session")] {
        let port = unsafe {
            CGEventTapCreate(tap, K_CG_HEAD_INSERT_EVENT_TAP, K_CG_EVENT_TAP_OPTION_DEFAULT, !0u64, tap_cb, std::ptr::null_mut())
        };
        if port.is_null() {
            continue;
        }
        unsafe {
            let src = CFMachPortCreateRunLoopSource(std::ptr::null(), port, 0);
            CFRunLoopAddSource(CFRunLoopGetMain(), src, kCFRunLoopCommonModes);
            CGEventTapEnable(port, true);
        }
        TAP.store(port as u64, Ordering::SeqCst);
        return Ok(name);
    }
    bail!("no event tap (Accessibility permission missing?)")
}

/// What the host told the cover (stdin), as the main loop reads it.
static LAST_PING: Mutex<Option<Instant>> = Mutex::new(None);
/// 1: take the cover away; 2: lock first, then take it away.
static EXIT: AtomicU32 = AtomicU32::new(0);

/// `remote-control privacy-cover --name <controller>`: the cover itself,
/// until the host says "off" or "lock" (or goes away).
pub fn run_cover(name: &str) -> Result<()> {
    use objc2::{MainThreadMarker, rc::autoreleasepool};
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy, NSEventMask};
    use objc2_foundation::{NSDate, NSDefaultRunLoopMode};

    // Only the ready handshake belongs on stdout.
    crate::stats::LOG_STDERR.store(true, Ordering::Relaxed);
    let mtm = MainThreadMarker::new().ok_or_else(|| anyhow!("the cover must run on the main thread"))?;
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    app.finishLaunching();

    *LAST_PING.lock().unwrap() = Some(Instant::now());
    thread::Builder::new().name("cover-stdin".into()).spawn(|| {
        for line in std::io::stdin().lock().lines() {
            match line.as_deref().map(str::trim) {
                Ok("ping") => *LAST_PING.lock().unwrap() = Some(Instant::now()),
                Ok("off") => return EXIT.store(1, Ordering::SeqCst),
                Ok("lock") => return EXIT.store(2, Ordering::SeqCst),
                Ok(_) => {}
                Err(_) => break,
            }
        }
        // The host is gone without a word.
        EXIT.store(2, Ordering::SeqCst);
    })?;

    let mut windows = cover_windows(mtm, name);
    let input = match block_local_input() {
        Ok(level) => format!("local input blocked ({level} tap)"),
        Err(e) => {
            log!("privacy cover: {e:#}");
            "local input NOT blocked".to_string()
        }
    };
    println!("ready: {} display(s), {input}", windows.len());
    let _ = std::io::stdout().flush();

    let mut screens = screen_frames(mtm);
    let mut checked = Instant::now();
    loop {
        autoreleasepool(|_| {
            let until = NSDate::dateWithTimeIntervalSinceNow(0.2);
            let mode = unsafe { NSDefaultRunLoopMode };
            if let Some(ev) = app.nextEventMatchingMask_untilDate_inMode_dequeue(NSEventMask::Any, Some(&until), mode, true) {
                app.sendEvent(&ev);
            }
        });
        let pinged = LAST_PING.lock().unwrap().is_some_and(|t| t.elapsed() < PING_TIMEOUT);
        if !pinged {
            log!("privacy cover: no word from the host for {} s", PING_TIMEOUT.as_secs());
            EXIT.store(2, Ordering::SeqCst);
        }
        match EXIT.load(Ordering::SeqCst) {
            1 => return Ok(()),
            2 => {
                // The windows stay up until the lock screen is.
                let locked = lock_and_wait(Duration::from_secs(5));
                log!("privacy cover: screen {}", if locked { "locked" } else { "NOT confirmed locked" });
                if !locked { bail!("screen lock not confirmed"); }
                return Ok(());
            }
            _ => {}
        }
        // Displays come and go: cover what there is now.
        if checked.elapsed() >= Duration::from_secs(1) {
            checked = Instant::now();
            let now = screen_frames(mtm);
            if now != screens {
                screens = now;
                for w in &windows {
                    w.orderOut(None);
                }
                windows = cover_windows(mtm, name);
            }
        }
    }
}

fn screen_frames(mtm: objc2::MainThreadMarker) -> Vec<(i64, i64, i64, i64)> {
    objc2_app_kit::NSScreen::screens(mtm)
        .iter()
        .map(|s| {
            let f = s.frame();
            (f.origin.x as i64, f.origin.y as i64, f.size.width as i64, f.size.height as i64)
        })
        .collect()
}

/// One cover window per screen: above everything, on every Space, clicks
/// pass through, never key or main (the controller's typing goes to the app
/// under it).
fn cover_windows(mtm: objc2::MainThreadMarker, name: &str) -> Vec<objc2::rc::Retained<objc2_app_kit::NSWindow>> {
    use objc2::{MainThreadOnly, rc::Retained};
    use objc2_app_kit::{
        NSBackingStoreType, NSColor, NSFont, NSScreen, NSTextAlignment, NSTextField, NSWindow, NSWindowCollectionBehavior,
        NSWindowSharingType, NSWindowStyleMask,
    };
    use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};

    let title = tr("这台 Mac 正在被远程控制", "This Mac is being controlled remotely");
    let sub = if crate::i18n::is_en() {
        format!("Privacy screen is on for \"{name}\". The keyboard and mouse here are paused.")
    } else {
        format!("「{name}」开启了隐私屏，本机键盘鼠标暂时不可用")
    };
    let mut out = Vec::new();
    for screen in NSScreen::screens(mtm).iter() {
        let frame = screen.frame();
        let win: Retained<NSWindow> = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                frame,
                NSWindowStyleMask::Borderless,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        unsafe { win.setReleasedWhenClosed(false) };
        win.setLevel(unsafe { CGShieldingWindowLevel() } as isize);
        win.setBackgroundColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(0.06, 0.07, 0.09, 1.0)));
        win.setOpaque(true);
        win.setHasShadow(false);
        win.setIgnoresMouseEvents(true);
        win.setSharingType(NSWindowSharingType::None);
        win.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::IgnoresCycle
                | NSWindowCollectionBehavior::FullScreenAuxiliary,
        );
        win.setFrame_display(frame, false);
        if let Some(view) = win.contentView() {
            let (w, h) = (frame.size.width, frame.size.height);
            let label = |text: &str, font: Retained<NSFont>, alpha: f64, y: f64, height: f64| {
                let l = NSTextField::labelWithString(&NSString::from_str(text), mtm);
                l.setFont(Some(&font));
                l.setTextColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, alpha)));
                l.setAlignment(NSTextAlignment::Center);
                l.setFrame(NSRect::new(NSPoint::new(0.0, y), NSSize::new(w, height)));
                view.addSubview(&l);
            };
            label(title, NSFont::boldSystemFontOfSize(34.0), 0.92, h / 2.0 + 4.0, 46.0);
            label(&sub, NSFont::systemFontOfSize(17.0), 0.6, h / 2.0 - 34.0, 26.0);
        }
        win.orderFrontRegardless();
        out.push(win);
    }
    out
}
