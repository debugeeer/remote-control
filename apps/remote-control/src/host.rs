//! The host side of a desktop session: streams one display (the primary,
//! until the viewer picks another) and applies the viewer's input. Who may
//! start a session is decided before, by the node (`node::admit`).

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::Result;
use clap::Args;
use iroh::{
    EndpointId,
    endpoint::{Connection, RecvStream, SendStream},
};
use tokio::sync::mpsc;

use crate::{
    audio::agent::AudioHost,
    clipsync::ClipSync,
    cursor,
    encode::EncOptions,
    inject::Injector,
    log,
    mf::Codec,
    net,
    pipeline::{self, PipeConfig, PipeShared},
    proto::{
        CAN_HEVC, CAN_HEVC444, HINT_NO_DISPLAY, HINT_NONE, HINT_RDP, Msg, Quality,
        VdisplayHello, VdisplaySpec, read_msg,
    },
    vdisplay::{DisplayKind, VirtualDisplayManager},
    video_tx::VideoTx,
};

#[cfg(windows)]
use crate::{
    proto::{VDRIVER_FAILED, VDRIVER_INSTALLED, VDRIVER_INSTALLING, VDRIVER_NOT_INSTALLED},
    vdisplay::DriverState,
};

#[derive(Args)]
pub struct HostArgs {
    /// Device id that may control this computer without asking (repeatable,
    /// for tests): put in the device list as "my computer".
    #[arg(long)]
    pub allow: Vec<EndpointId>,
    /// Highest frame rate to send; the viewer chooses below it (and below the
    /// display's refresh rate).
    #[arg(long, default_value_t = 240)]
    fps: u32,
    /// Highest video bitrate in Mbit/s; default: what the viewer chose.
    #[arg(long)]
    mbps: Option<f64>,
    /// Scale the picture down to this width before encoding (0 = native).
    #[arg(long, default_value_t = 0)]
    max_width: u32,
    /// Encoder quality-versus-speed, 0 (fastest) to 100 (best picture).
    #[arg(long, value_parser = clap::value_parser!(u32).range(0..=100))]
    speed: Option<u32>,
    /// Encoder rate buffer, in frames' worth of bits (smaller = steadier frame
    /// sizes); default 0.75 on Intel Quick Sync, 1 elsewhere. Intel's encoders
    /// die in sessions at 0.5 (P1-2).
    #[arg(long)]
    vbv: Option<f64>,
    /// `auto`: HEVC when this computer has a usable hardware HEVC encoder (not
    /// Intel's yet) and the viewer can decode it, else H.264.
    #[arg(long, default_value = "auto", value_parser = ["auto", "h264"])]
    codec: String,
    /// Leave out the desktop-streaming hints to the encoder (for comparison).
    #[arg(long)]
    no_hints: bool,
    /// Lowest pacing rate, as a multiple of the chosen video rate; 0 = plain
    /// BBR, which slows to a crawl after a still screen (for comparison).
    #[arg(long, default_value_t = 4.0)]
    pub floor_pacing: f64,
    /// Device key file (default: %APPDATA%\remote-control\device.key).
    #[arg(long)]
    pub key: Option<PathBuf>,
    /// Do not answer LAN discovery (other lobbies on the network will not list this computer).
    #[arg(long)]
    pub no_lan: bool,
}

impl HostArgs {
    /// The defaults of `remote-control host` (for the lobby).
    pub fn defaults() -> HostArgs {
        #[derive(clap::Parser)]
        struct P {
            #[command(flatten)]
            a: HostArgs,
        }
        <P as clap::Parser>::parse_from(["host"]).a
    }

    /// The node's options (and the pacing floor, which is process-wide).
    pub fn node_options(&self, service: bool) -> crate::node::Options {
        crate::cc::set_pacing_gain(self.floor_pacing);
        crate::node::Options {
            key: self.key.clone().unwrap_or_else(net::default_key_path),
            service,
            allow: self.allow.clone(),
            lan: !self.no_lan,
            pipe: self.pipe_config(),
            manage_vdisplays: !cfg!(test),
        }
    }

    pub fn pipe_config(&self) -> PipeConfig {
        PipeConfig {
            max_fps: self.fps.clamp(1, 240),
            max_bps: self.mbps.map(|m| (m.clamp(1.0, 1000.0) * 1e6) as u32),
            max_width: self.max_width,
            enc: EncOptions {
                codec: Codec::H264,
                speed: self.speed,
                vbv_frames: self.vbv.map(|v| v.clamp(0.25, 120.0)),
                layers_hint: !self.no_hints,
                scenario_hint: !self.no_hints,
                yuv444: false,
                allow_untrusted_hevc: false,
            },
            hevc: self.codec == "auto",
            viewer444: false,
        }
    }
}

use crate::sessions::SESSIONS;
pub use crate::sessions::{close_sessions, session_count, track};

/// Tracks active desktop sessions and peer-scoped disconnect policy so
/// `lock_on_disconnect` survives when a primary window closes slightly before
/// its detached display windows finish disconnecting.
pub(crate) struct PeerSessions {
    active: Vec<(usize, String, bool)>,
    lock_on_disconnect: Vec<String>,
}

impl PeerSessions {
    pub(crate) const fn new() -> Self {
        Self { active: Vec::new(), lock_on_disconnect: Vec::new() }
    }

    pub(crate) fn register(&mut self, sid: usize, peer_id: String, primary: bool) {
        self.active.push((sid, peer_id, primary));
    }

    pub(crate) fn set_lock_on_disconnect(&mut self, peer_id: &str, on: bool) {
        if on {
            if !self.lock_on_disconnect.iter().any(|p| p == peer_id) {
                self.lock_on_disconnect.push(peer_id.to_string());
            }
        } else {
            self.lock_on_disconnect.retain(|p| p != peer_id);
        }
    }

    /// Removes a replaced session `sid` immediately without triggering disconnect grace.
    pub(crate) fn unregister_replaced(&mut self, sid: usize) {
        self.active.retain(|(id, _, _)| *id != sid);
    }

    /// Removes `sid`. When no session remains for `peer_id`, consumes and
    /// returns `Some(should_lock_on_disconnect)`.
    pub(crate) fn unregister(&mut self, sid: usize, peer_id: &str) -> Option<bool> {
        self.active.retain(|(id, _, _)| *id != sid);
        if self.active.iter().any(|(_, p, _)| p == peer_id) {
            return None;
        }
        let had_lock = self.lock_on_disconnect.iter().any(|p| p == peer_id);
        self.lock_on_disconnect.retain(|p| p != peer_id);
        Some(had_lock)
    }

    #[cfg(test)]
    pub(crate) fn has_unique_primary(&self, peer: &str, sid: usize) -> bool {
        let mut primary = self.active.iter().filter(|(_, p, main)| *main && p == peer);
        primary.next().is_some_and(|(id, _, _)| *id == sid) && primary.next().is_none()
    }
}

static PEER_SESSIONS: std::sync::Mutex<PeerSessions> = std::sync::Mutex::new(PeerSessions::new());

pub(crate) fn peer_has_desktop(peer: &str) -> bool {
    PEER_SESSIONS.lock().unwrap().active.iter().any(|(_, p, _)| p == peer)
}

pub(crate) fn peer_has_primary(peer: &str) -> bool {
    PEER_SESSIONS.lock().unwrap().active.iter().any(|(_, p, main)| *main && p == peer)
}

pub(crate) fn unique_primary(peer: &str, sid: usize) -> bool {
    let peers = PEER_SESSIONS.lock().unwrap();
    let mut primary = peers.active.iter().filter(|(_, p, main)| *main && p == peer);
    primary.next().is_some_and(|(id, _, _)| *id == sid) && primary.next().is_none()
}

// Only detached sessions are drained when privacy starts or when the virtual
// display they are currently streaming is closed. The parent connection stays up.
struct DetachedEntry {
    private: bool,
    revoke_before_display_write: bool,
    target: String,
    conn: Connection,
    sh: Arc<PipeShared>,
    wtx: mpsc::UnboundedSender<Msg>,
}

static DETACHED_SESSIONS: std::sync::Mutex<Vec<DetachedEntry>> = std::sync::Mutex::new(Vec::new());

fn close_detached(conn: &Connection) {
    conn.close(crate::proto::CLOSE_DISPLAY_UNAVAILABLE.into(), b"detached display unavailable");
}

struct ParentLease<'a>(&'a crate::privacy::PrivacyController, usize);
impl Drop for ParentLease<'_> {
    fn drop(&mut self) { self.0.end_popout_parent(self.1); }
}

struct DetachedLease(usize);

impl DetachedLease {
    fn register(
        conn: &Connection,
        privacy: &crate::privacy::PrivacyController,
        peer: &str, target: &str, grant: Option<&str>,
        sh: Arc<PipeShared>,
        wtx: mpsc::UnboundedSender<Msg>,
    ) -> Result<Self> {
        let until = std::time::Instant::now() + Duration::from_secs(6);
        loop {
            if conn.close_reason().is_some() { return Err(crate::monitors::DisplayUnavailable.into()); }
            let result = privacy.admit_detached(peer, target, grant, |private| {
                Self::insert(conn, peer, target, private, sh.clone(), wtx.clone());
            });
            match result {
                Ok(()) => return Ok(Self(conn.stable_id())),
                Err(e) if grant.is_some() && e.is::<crate::privacy::LayoutNotReady>() &&
                    std::time::Instant::now() < until => std::thread::sleep(Duration::from_millis(150)),
                Err(e) => return Err(e),
            }
        }
    }

    fn insert(conn: &Connection, owner: &str, target: &str, private: Option<(&str, bool)>,
        sh: Arc<PipeShared>, wtx: mpsc::UnboundedSender<Msg>) {
        if let Some((primary, guarded)) = private {
            sh.monitors.protect_sibling(target, primary, owner, guarded);
        }
        DETACHED_SESSIONS.lock().unwrap().push(DetachedEntry {
            private: private.is_some(), revoke_before_display_write: private.is_some_and(|(_, g)| g),
            target: target.to_owned(), conn: conn.clone(), sh, wtx,
        });
    }
}

impl Drop for DetachedLease {
    fn drop(&mut self) {
        DETACHED_SESSIONS.lock().unwrap().retain(|e| e.conn.stable_id() != self.0);
    }
}

pub(crate) const POPOUT_REBIND: &[u8] = b"privacy display rebind";
pub(crate) const POPOUT_LAYOUT_BUSY: &[u8] = b"privacy display layout pending";
pub(crate) const POPOUT_CAPTURE_UNAVAILABLE: &[u8] = b"private display capture unavailable";
pub(crate) const POPOUT_CAPTURE_INTERRUPTED: &[u8] = b"private display capture interrupted";

fn close_detached_for_privacy(keep_primary: usize) {
    let other: Vec<_> = PEER_SESSIONS.lock().unwrap().active.iter()
        .filter(|(id, _, main)| *main && *id != keep_primary).map(|(id, _, _)| *id).collect();
    for conn in SESSIONS.lock().unwrap().iter().filter(|c| other.contains(&c.stable_id())) {
        conn.close(crate::proto::CLOSE_DISPLAY_UNAVAILABLE.into(), b"another primary enabled privacy");
    }
    close_matching_private_popouts(|_| true, POPOUT_REBIND);
}

pub(crate) fn rebind_private_popout_for_display(id: &str) {
    close_matching_private_popouts(|entry| entry.private && entry.target.eq_ignore_ascii_case(id), POPOUT_REBIND);
}

pub(crate) fn rebind_private_popouts() {
    close_matching_private_popouts(|entry| entry.private, POPOUT_REBIND);
}

/// Display recovery can invalidate every desktop capture source, including
/// another primary already starting. Keep unrelated terminal/file services up.
pub(crate) fn stop_desktops_for_recovery() {
    let ids: Vec<_> = PEER_SESSIONS.lock().unwrap().active.iter().map(|(id, _, _)| *id).collect();
    for conn in SESSIONS.lock().unwrap().iter().filter(|c| ids.contains(&c.stable_id())) {
        conn.close(crate::proto::CLOSE_DISPLAY_UNAVAILABLE.into(), crate::privacy::RESTORE_INCOMPLETE);
    }
    close_private_popouts();
}

pub(crate) fn update_private_witness(owner: &str, old: &str, new_id: &str) {
    for e in DETACHED_SESSIONS.lock().unwrap().iter().filter(|e| e.private) {
        e.sh.monitors.update_private_witness(owner, old, new_id);
    }
}

pub(crate) fn private_popout_uses(id: &str) -> bool {
    DETACHED_SESSIONS.lock().unwrap().iter().any(|e|
        e.private && e.target.eq_ignore_ascii_case(id) && e.conn.close_reason().is_none())
}

pub(crate) fn close_private_popouts() {
    close_matching_private_popouts(|entry| entry.private, b"detached display unavailable");
}

// Called under the virtual display manager's mutation lock, before the first
// driver write. Closing QUIC synchronously also stops already queued sends.
pub(crate) fn before_display_driver_write() {
    close_matching_private_popouts(|entry| entry.revoke_before_display_write, POPOUT_REBIND);
}

fn close_matching_private_popouts(matches: impl Fn(&DetachedEntry) -> bool, reason: &'static [u8]) {
    DETACHED_SESSIONS.lock().unwrap().retain(|entry| {
        if !matches(entry) { return true; }
        entry.sh.stop.store(true, Ordering::Release);
        entry.sh.notify_wake();
        entry.conn.close(crate::proto::CLOSE_DISPLAY_UNAVAILABLE.into(), reason);
        false
    });
}

#[cfg(test)]
pub(crate) mod private_fixture {
    use super::*;
    pub struct Primary(usize, String);
    impl Primary {
        pub fn new(conn: &Connection, peer: &str) -> Self {
            PEER_SESSIONS.lock().unwrap().register(conn.stable_id(), peer.to_owned(), true);
            Self(conn.stable_id(), peer.to_owned())
        }
    }
    impl Drop for Primary {
        fn drop(&mut self) { PEER_SESSIONS.lock().unwrap().unregister(self.0, &self.1); }
    }
    pub fn scoped_child(conn: &Connection, owner: &str, id: &str, private: Option<(&str, bool)>, sh: Arc<PipeShared>) {
        DetachedLease::insert(conn, owner, id, private, sh, mpsc::unbounded_channel().0);
    }
}

/// Immediately closes any detached session currently viewing `closed_id` so the
/// detached window exits at once instead of waiting for IddCx teardown or polling.
pub(crate) fn close_detached_for_display(closed_id: &str) {
    let entries: Vec<(Connection, Arc<PipeShared>)> = DETACHED_SESSIONS
        .lock()
        .unwrap()
        .iter()
        .filter(|e| if e.private { e.target.eq_ignore_ascii_case(closed_id) }
            else { e.sh.monitors.active_id().is_some_and(|id| id.eq_ignore_ascii_case(closed_id)) })
        .map(|e| (e.conn.clone(), e.sh.clone()))
        .collect();
    for (conn, sh) in entries {
        sh.stop.store(true, Ordering::Relaxed);
        sh.notify_wake();
        close_detached(&conn);
    }
}

// Retire the old output only after capture has reopened and confirmed its exact replacement.
fn handoff_before_close(sh: &PipeShared, privacy: &crate::privacy::PrivacyController, peer: &str,
    sid: usize, closing: &str) -> Result<()> {
    let mut candidates: Vec<_> = crate::monitors::snapshot(&sh.monitors).into_iter().enumerate()
        .filter(|(_, m)| m.is_virtual && m.id != closing).collect();
    candidates.sort_by_key(|(_, m)| private_popout_uses(&m.id));
    for (i, candidate) in candidates {
        let mut receipt = None;
        let switched = sh.monitors.switch_private_primary(i as u8, |old, target, bound| {
            if old != closing || target.id != candidate.id { return Err(crate::monitors::DisplayUnavailable.into()); }
            let guarded = privacy.move_primary(peer, sid, old, target, bound, true)?;
            receipt = Some(bound.clone());
            Ok(guarded)
        });
        if let (Ok(true), Some(bound)) = (switched, receipt) {
            if sh.target_window.swap(0, Ordering::AcqRel) != 0 { sh.target_window_changed.store(true, Ordering::Release); }
            sh.notify_wake();
            let deadline = Instant::now() + Duration::from_secs(4);
            while !bound.load(Ordering::Acquire) {
                if sh.stop.load(Ordering::Acquire) || Instant::now() >= deadline {
                    anyhow::bail!("替代虚拟屏尚未出画面，原屏未关闭 / Replacement capture not confirmed; original display kept");
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            return Ok(());
        }
    }
    anyhow::bail!("没有可安全切换的虚拟屏，已保留当前屏 / No safe replacement; current display kept")
}

#[cfg(windows)]
fn uncovered_screen(sh: &PipeShared) -> Option<crate::proto::MonitorDesc> {
    if sh.target_window.load(Ordering::Acquire) != 0 || sh.no_display.load(Ordering::Relaxed)
        || sh.monitors.requires_exact_output() || crate::monitors::switch_pending(&sh.monitors)
    {
        return None;
    }
    let Msg::Monitors { list, current } = crate::monitors::message(&sh.monitors) else { return None };
    list.get(current as usize).cloned()
}

fn during_private_display_change<T>(conn: &Connection, sh: &PipeShared, privacy: &crate::privacy::PrivacyController,
    vd: Option<&VirtualDisplayManager>, change: impl FnOnce() -> T) -> T {
    let blocked = (privacy.is_active() && sh.monitors.requires_exact_output() && sh.output.block())
        .then(|| sh.output.generation());
    let result = change();
    if let Some(blocked) = blocked {
        let live = crate::monitors::observe_now(&sh.monitors);
        let verified = !privacy.is_recovering() && sh.monitors.active_id().is_some_and(|id|
            crate::monitors::private_index(&live, &id).is_ok_and(|i|
                crate::monitors::confirm_private_source(vd, &id, &live[i].name).is_ok()));
        if !sh.output.resume_verified(blocked, verified) {
            log!("privacy: exact target not confirmed after display change; stopping the session");
            conn.close(crate::proto::CLOSE_DISPLAY_UNAVAILABLE.into(), b"privacy screen unavailable");
        }
        sh.notify_wake();
        sh.wake_win_watch();
    }
    result
}

fn notify_detached_monitors_changed() {
    let entries: Vec<(Arc<PipeShared>, mpsc::UnboundedSender<Msg>)> = DETACHED_SESSIONS
        .lock()
        .unwrap()
        .iter()
        .map(|e| (e.sh.clone(), e.wtx.clone()))
        .collect();
    for (sh, wtx) in entries {
        let _ = wtx.send(crate::monitors::refresh_after_change(&sh.monitors));
        sh.notify_wake();
    }
}

pub async fn untrack(conn: &Connection, privacy: &crate::privacy::PrivacyController) {
    let idle = crate::sessions::remove(conn);
    if idle {
        let privacy = privacy.clone();
        if let Err(e) = tokio::task::spawn_blocking(move || privacy.restore_dpi_if_idle()).await {
            log!("dpi: restore task failed: {e}");
        }
    }
}

// Keep admission, revocation and the last-session restore ordered with the actual OS write.
pub(crate) fn with_dpi_session(sid: Option<usize>, f: impl FnOnce() -> Result<()>) -> Result<()> {
    let sessions = SESSIONS.lock().unwrap();
    let allowed = match sid {
        Some(id) => sessions.iter().any(|c| c.stable_id() == id && c.close_reason().is_none()),
        None => sessions.is_empty(),
    };
    if allowed { f()?; }
    Ok(())
}

/// The viewer's first message, read by the core before admitting it.
pub struct Hello {
    pub private_grant: Option<String>,
    pub caps: u8,
    pub quality: Quality,
    pub vdisplay: VdisplayHello,
    pub restore_vdisplays: Vec<VdisplaySpec>,
}

#[cfg(windows)]
fn driver_status_msg(state: DriverState) -> Msg {
    match state {
        DriverState::NotInstalled => Msg::VirtualDisplayDriverStatus { status: VDRIVER_NOT_INSTALLED, error: String::new() },
        DriverState::Installing => Msg::VirtualDisplayDriverStatus { status: VDRIVER_INSTALLING, error: String::new() },
        DriverState::Installed => Msg::VirtualDisplayDriverStatus { status: VDRIVER_INSTALLED, error: String::new() },
        DriverState::Failed(error) => Msg::VirtualDisplayDriverStatus { status: VDRIVER_FAILED, error },
    }
}

/// Register once under the node's admission lock, before any async setup.
pub(crate) fn register_desktop(conn: &Connection, hello: &Hello, peer_id: &str) {
    let replaced = replace_session(&mut SESSIONS.lock().unwrap(), conn);
    {
        let mut peers = PEER_SESSIONS.lock().unwrap();
        for old in &replaced {
            peers.unregister_replaced(old.stable_id());
        }
        // A scoped child must not extend its parent's grace or display ownership.
        if hello.private_grant.is_none() {
            let primary = hello.caps & crate::proto::CAN_DETACHED_DISPLAY == 0;
            peers.register(conn.stable_id(), peer_id.to_owned(), primary);
        }
    }
    for old in replaced {
        log!("{} reconnected: ending its old session", conn.remote_id().fmt_short());
        old.close(0u32.into(), b"replaced");
    }
}

/// Streams to an admitted viewer until either side ends the session.
/// `service`: this is the service's helper (files are read as the console user).
#[allow(clippy::too_many_arguments)]
pub async fn session(
    conn: Connection,
    send: SendStream,
    mut recv: RecvStream,
    hello: Hello,
    cfg: PipeConfig,
    service: bool,
    peer_id: String,
    peer_name: String,
    vdisplay: Option<VirtualDisplayManager>,
    privacy: crate::privacy::PrivacyController,
    allow_privacy: bool,
    floor: crate::cc::Floor,
) -> Result<()> {
    let id = conn.stable_id();
    let private_child = hello.private_grant.is_some();
    let mut disconnect_grace = crate::privacy::RECONNECT_GRACE;
    let r = stream(
        &conn,
        send,
        &mut recv,
        hello,
        cfg,
        service,
        peer_id.clone(),
        peer_name,
        vdisplay.clone(),
        privacy.clone(),
        allow_privacy,
        floor,
        &mut disconnect_grace,
    )
    .await;
    untrack(&conn, &privacy).await;
    if private_child { return r; }
    let disconnect = PEER_SESSIONS.lock().unwrap().unregister(id, &peer_id);
    if let Some(lock_on_disconnect) = disconnect {
        if privacy.is_active() {
            privacy.on_peer_disconnected(&peer_id, disconnect_grace);
        } else if allow_privacy && lock_on_disconnect {
            privacy.lock_on_disconnect(&peer_id, disconnect_grace);
        }
        if let Some(vd) = &vdisplay {
            vd.on_peer_disconnected(&peer_id, &privacy.restore_targets(vd));
        }
    }
    r
}

/// Whether the remote viewer intentionally closed the session (closing the
/// viewer window or tapping Disconnect) rather than dropping due to a network
/// outage, route switch, or retry.
fn is_clean_viewer_close(reason: Option<&iroh::endpoint::ConnectionError>) -> bool {
    matches!(
        reason,
        Some(iroh::endpoint::ConnectionError::ApplicationClosed(ac))
            if ac.error_code.into_inner() == 0
                && matches!(ac.reason.as_ref(), b"bye" | b"viewer disconnected" | b"cancelled")
    )
}

/// How long privacy screen should wait before locking & restoring physical
/// displays after a session ends.
fn disconnect_grace_for(reason: Option<&iroh::endpoint::ConnectionError>) -> Duration {
    if is_clean_viewer_close(reason) {
        Duration::ZERO
    } else if matches!(reason, Some(iroh::endpoint::ConnectionError::TimedOut)) {
        crate::privacy::TIMEOUT_RECONNECT_GRACE
    } else {
        crate::privacy::RECONNECT_GRACE
    }
}

/// Adds `conn` and takes out the sessions it replaces: a viewer window keeps
/// its session key across reconnects and holds one connection at a time, so an
/// older one from the same key is dead (its QUIC idle timeout has not run out
/// yet) and would keep a second capture and encoder going.
fn replace_session<C: SessionConn>(sessions: &mut Vec<C>, conn: &C) -> Vec<C> {
    let (old, keep): (Vec<C>, Vec<C>) = std::mem::take(sessions).into_iter().partition(|c| c.remote() == conn.remote());
    *sessions = keep;
    sessions.push(conn.clone());
    old
}

trait SessionConn: Clone {
    fn remote(&self) -> EndpointId;
}

impl SessionConn for Connection {
    fn remote(&self) -> EndpointId {
        self.remote_id()
    }
}

// Automatic privacy owns its temporary output. Never pre-create an ordinary Auto
// display for it; a remembered first slot instead belongs to the controller.
fn headless_target(hello: &VdisplayHello, first: Option<VdisplaySpec>) -> Option<(DisplayKind, VdisplaySpec)> {
    if let Some(spec) = first { return Some((DisplayKind::Temporary, spec)); }
    if hello.auto_privacy { return None; }
    match hello.auto_mode {
        1 => Some((DisplayKind::Auto, hello.auto_spec)),
        2 => Some((DisplayKind::Auto, hello.saved_spec)),
        _ => None,
    }
}

/// Do not start any desktop or thumbnail producer until the selected virtual output is
/// visible to the capture backend and no physical output is attached to the desktop.
fn private_target_ready(target: Option<&str>, monitors: &[crate::proto::MonitorDesc]) -> bool {
    target.is_some_and(|id| crate::monitors::private_index(monitors, id).is_ok())
}

async fn refuse_private_start(conn: &Connection, send: &mut SendStream, reason: String, allowed: bool, restricted: bool) -> Result<()> {
    refuse_private_start_with_reason(conn, send, reason, allowed, restricted, b"privacy screen unavailable").await
}

async fn refuse_private_start_with_reason(conn: &Connection, send: &mut SendStream, reason: String,
    allowed: bool, restricted: bool, close_reason: &'static [u8]) -> Result<()> {
    log!("privacy: refusing session before capture: {reason}");
    let msg = Msg::PrivacyScreenState { on: restricted, error: reason.clone(), allowed };
    // An immediate QUIC close can discard the detailed control message. Finish the
    // stream and give the peer a bounded chance to ACK it before the terminal close.
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        send.write_all(&msg.encode()).await?;
        send.finish()?;
        let _ = send.stopped().await?;
        Ok::<(), anyhow::Error>(())
    }).await;
    conn.close(crate::proto::CLOSE_DISPLAY_UNAVAILABLE.into(), close_reason);
    anyhow::bail!("{reason}")
}

#[allow(clippy::too_many_arguments)]
async fn stream(
    conn: &Connection,
    mut send: SendStream,
    recv: &mut RecvStream,
    hello: Hello,
    cfg: PipeConfig,
    service: bool,
    peer_id: String,
    peer_name: String,
    vdisplay: Option<VirtualDisplayManager>,
    privacy: crate::privacy::PrivacyController,
    allow_privacy: bool,
    floor: crate::cc::Floor,
    disconnect_grace: &mut Duration,
) -> Result<()> {
    if conn.close_reason().is_some() { anyhow::bail!("desktop session closed before setup"); }
    // The session is already authenticated. A detached role only removes
    // device-wide services; it never grants admission or elevates permissions.
    let shared_services = hello.caps & crate::proto::CAN_DETACHED_DISPLAY == 0;
    let parent = shared_services.then(|| ParentLease(&privacy, conn.stable_id()));
    let hevc = cfg.hevc && hello.caps & CAN_HEVC != 0;
    let cfg = PipeConfig { hevc, viewer444: hevc && hello.caps & CAN_HEVC444 != 0, ..cfg };
    let vdisp_hello = hello.vdisplay;
    let private_grant = hello.private_grant.as_deref();
    let sh = Arc::new(PipeShared {
        monitors: if shared_services {
            Default::default()
        } else {
            crate::monitors::Selection::detached(vdisp_hello.last_display_id.clone())
        },
        ..Default::default()
    });
    let (wtx, mut wrx) = mpsc::unbounded_channel::<Msg>();
    let _lease = if !shared_services {
        // CCD can block inside the display driver. Keep it off Tokio's network workers.
        let (child, p, peer, target, grant, sh, wtx) = (conn.clone(), privacy.clone(), peer_id.clone(),
            vdisp_hello.last_display_id.clone(), private_grant.map(str::to_owned), sh.clone(), wtx.clone());
        match tokio::task::spawn_blocking(move ||
            DetachedLease::register(&child, &p, &peer, &target, grant.as_deref(), sh, wtx)).await? {
            Ok(lease) => Some(lease),
            Err(e) if e.is::<crate::privacy::LayoutNotReady>() =>
                return refuse_private_start_with_reason(conn, &mut send, e.to_string(), false, privacy.is_active(), POPOUT_LAYOUT_BUSY).await,
            Err(e) if e.is::<crate::privacy::PrivatePopoutNeedsGrant>() =>
                return refuse_private_start(conn, &mut send, e.to_string(), false, true).await,
            Err(e) => { close_detached(conn); return Err(e); }
        }
    } else { None };
    *sh.quality.lock().unwrap() = hello.quality;
    let read_only = vdisp_hello.read_only;
    let allow_privacy = shared_services && allow_privacy && !read_only;

    let active_for_peer = if shared_services {
        let (p, peer) = (privacy.clone(), peer_id.clone());
        let prepared = tokio::task::spawn_blocking(move || p.prepare_primary(&peer, allow_privacy)).await;
        match prepared {
            Ok(Ok(active)) => active,
            Ok(Err(e)) => return refuse_private_start(conn, &mut send, format!("{e:#}"), allow_privacy, true).await,
            Err(e) => return refuse_private_start(conn, &mut send, format!("internal error: {e}"), allow_privacy, true).await,
        }
    } else {
        if private_grant.is_none() && !privacy.is_active() { privacy.on_peer_connected(&peer_id); }
        false
    };
    crate::monitors::set_vdisplay_manager(&sh.monitors, vdisplay.clone());
    if private_grant.is_none() && let Some(vd) = &vdisplay {
        vd.on_peer_connected(&peer_id);
    }
    // Read-only and detached clients may echo the saved preference; neither can enable it.
    let auto_privacy = shared_services && !read_only && vdisp_hello.auto_privacy;
    if auto_privacy && !allow_privacy {
        let reason = crate::i18n::tr("仅免确认设备可自动开启隐私屏", "Only auto-accept devices can start a private session");
        return refuse_private_start(conn, &mut send, reason.into(), false, privacy.is_active()).await;
    }
    let needs_private_target = auto_privacy || active_for_peer || private_grant.is_some();
    let preferred_spec = crate::privacy::preferred_spec(&vdisp_hello);

    let rdp_active = tokio::task::spawn_blocking(crate::desktop::active_rdp_session).await?;
    if rdp_active {
        log!("vdisplay: active Windows RDP session detected; skipping auto virtual display creation");
    }

    // Reconcile virtual displays against Windows CCD before privacy screen or initial
    // monitor probe so missing/CCD-inactive persistent displays self-heal and stale
    // ephemeral ghost entries are pruned.
    if allow_privacy && !needs_private_target && !rdp_active
        && let Some(vd) = vdisplay.clone()
    {
        match tokio::task::spawn_blocking(move || vd.reconcile_displays()).await {
            Ok(Ok(rep)) if rep.changed() => {
                log!("vdisplay: reconciled on connect: {rep:?}");
            }
            Ok(Ok(_)) => {}
            Ok(Err(e)) => log!("vdisplay: reconcile on connect failed: {e:#}"),
            Err(e) => log!("vdisplay: reconcile on connect task panicked: {e}"),
        }
    }

    #[cfg(target_os = "macos")]
    let driver_ready = false;
    #[cfg(windows)]
    let init_driver_state = match &vdisplay {
        Some(vd) => {
            let vd = vd.clone();
            tokio::task::spawn_blocking(move || vd.driver_state(true))
                .await
                .unwrap_or(DriverState::NotInstalled)
        }
        None => DriverState::NotInstalled,
    };
    #[cfg(windows)]
    let driver_ready = init_driver_state == DriverState::Installed;
    let supports_vdisplay_memory = cfg!(windows) && allow_privacy && hello.caps & crate::proto::CAN_VDISPLAY_MEMORY != 0;
    let want_vdisplay_restore = supports_vdisplay_memory
        && !rdp_active
        && !hello.restore_vdisplays.is_empty()
        && vdisplay.is_some();

    let first = want_vdisplay_restore.then(|| hello.restore_vdisplays[0]);
    let first_restored = if allow_privacy && !rdp_active && !active_for_peer && driver_ready
        && let Some((kind, spec)) = headless_target(&vdisp_hello, first)
        && let Some(vd) = vdisplay.clone()
    {
        let (cid, pname, p, selection, connection) =
            (peer_id.clone(), peer_name.clone(), privacy.clone(), sh.clone(), conn.clone());
        let prepared = tokio::task::spawn_blocking(move || -> Result<_> {
            if !crate::privacy::confirmed_headless(Some(&vd))? { return Ok(None); }
            if kind == DisplayKind::Temporary {
                let out = p.restore_remembered_displays(&vd, &cid, &pname, &[spec], || connection.close_reason().is_some());
                if let Some(err) = out.error { log!("vdisplay: first remembered display: {err}"); }
                return Ok(out.snapshot.into_iter().find(|e| e.saved_index == Some(0)).map(|e| e.id));
            }
            if crate::monitors::observe_now(&selection.monitors).iter().any(|m| m.is_virtual) { return Ok(None); }
            Ok(Some(p.create_display(&vd, &cid, &pname, kind,
                spec.width, spec.height, spec.hz, spec.dpi_percent)?.id))
        }).await?;
        match prepared {
            Ok(target) => target,
            Err(e) if auto_privacy =>
                return refuse_private_start(conn, &mut send, format!("{e:#}"), allow_privacy, privacy.is_active()).await,
            Err(e) => { log!("vdisplay: could not prepare a headless output: {e:#}"); None }
        }
    } else { None };

    let privacy_target_id = if auto_privacy {
        let p = privacy.clone();
        let cid = peer_id.clone();
        let pname = peer_name.clone();
        let request = crate::privacy::PrivacyRequest::Automatic;
        let spec = first.or(preferred_spec);
        let sid = conn.stable_id();
        match tokio::task::spawn_blocking(move || p.enable(&cid, &pname, spec, request, || close_detached_for_privacy(sid))).await {
            Ok(Ok(Some(target))) => Some(target),
            Ok(Ok(None)) => return refuse_private_start(conn, &mut send,
                crate::i18n::tr("未能开启自动隐私屏，连接已停止", "Automatic privacy did not start; connection stopped").into(),
                true, privacy.is_active()).await,
            Ok(Err(e)) => return refuse_private_start(conn, &mut send, format!("{e:#}"), true, privacy.is_active()).await,
            Err(e) => return refuse_private_start(conn, &mut send, format!("internal error: {e}"), true, privacy.is_active()).await,
        }
    } else if private_grant.is_some() {
        Some(vdisp_hello.last_display_id.clone())
    } else if active_for_peer {
        privacy.protected_display()
    } else {
        None
    };

    let initial_mons = if cfg!(target_os = "macos") && shared_services && !needs_private_target {
        // A remembered screen is only a preference. Resolve it on the capture thread's live snapshot.
        Vec::new()
    } else {
        let sh = sh.clone();
        let private_id = privacy_target_id.clone();
        let vd = vdisplay.clone();
        tokio::task::spawn_blocking(move || {
            if needs_private_target {
                let list = crate::monitors::observe_now(&sh.monitors);
                if let Some(id) = private_id
                    && let Ok(i) = crate::monitors::private_index(&list, &id)
                    && crate::monitors::confirm_private_source(vd.as_ref(), &id, &list[i].name).is_ok()
                {
                    return list;
                }
                return Vec::new();
            }
            crate::monitors::probe(&sh.monitors)
        }).await.unwrap_or_default()
    };
    if needs_private_target && !private_target_ready(privacy_target_id.as_deref(), &initial_mons) {
        let reason = crate::i18n::tr(
            "未确认隐私虚拟屏已就绪且物理屏已关闭，已停止连接",
            "Could not confirm the private display and that all physical displays are off; session stopped",
        );
        if !shared_services && private_grant.is_some() {
            return refuse_private_start_with_reason(conn, &mut send, reason.into(), false, true, POPOUT_LAYOUT_BUSY).await;
        }
        return refuse_private_start(conn, &mut send, reason.into(), allow_privacy, privacy.is_active()).await;
    }
    let on_winlogon = if shared_services && initial_mons.len() > 1 {
        tokio::task::spawn_blocking(crate::desktop::lock_screen_shown).await.unwrap_or(false)
    } else {
        false
    };
    let last_id = vdisp_hello.last_display_id.as_str();
    if !shared_services {
        if last_id.is_empty() || !initial_mons.iter().any(|m| m.id == last_id) {
            close_detached(conn);
            return Err(crate::monitors::DisplayUnavailable.into());
        }
    } else if let Some(mut target_id) = privacy_target_id.filter(|t| !t.is_empty()) {
        // (An empty answer is a Mac: its privacy screen covers every display.)
        // Windows only renders the Winlogon lock/login UI on the primary display.
        // If privacy kept a secondary virtual screen selected across a lock, move
        // the protected primary back to the Windows primary virtual display.
        if on_winlogon
            && allow_privacy
            && !read_only
            && let Some(primary) = initial_mons.iter().find(|m| m.primary && m.is_virtual && m.id != target_id).cloned()
        {
            let (p, peer, sid, old) = (privacy.clone(), peer_id.clone(), conn.stable_id(), target_id.clone());
            let moved = tokio::task::spawn_blocking(move || {
                let bound = Arc::new(AtomicBool::new(true));
                p.move_primary(&peer, sid, &old, &primary, &bound, false).map(|_| primary.id)
            }).await;
            if let Ok(Ok(new_id)) = moved {
                target_id = new_id;
            }
        }
        sh.monitors.protect(target_id, false);
    } else if cfg!(windows) && on_winlogon && let Some(primary) = initial_mons.iter().find(|m| m.primary) {
        // Windows only renders the Winlogon lock/login UI on the primary display.
        crate::monitors::set_wanted_id(&sh.monitors, Some(primary.id.clone()), false);
    } else if cfg!(target_os = "macos") && !needs_private_target {
        #[cfg(target_os = "macos")]
        crate::monitors::set_preferred_id(&sh.monitors, last_id.to_owned());
    } else if !last_id.is_empty()
        && (cfg!(target_os = "macos") || initial_mons.iter().any(|m| m.id == last_id || m.name == last_id))
    {
        crate::monitors::set_wanted_id(&sh.monitors, Some(last_id.to_string()), false);
    } else if let Some(target) = first_restored {
        crate::monitors::set_wanted_id(&sh.monitors, Some(target), false);
    }

    // The capture loop sets the real rate and highest bitrate before the first frame.
    let tx = VideoTx::start(conn.clone(), floor, 60, 20e6, sh.want_key.clone(), sh.output.clone());
    let (sampled, mut samples) = mpsc::unbounded_channel::<(u64, Option<u64>, Msg)>();
    // Both cursor watchers emit generation-tagged messages without a roster revision.
    let (cursor_tx, mut cursors) = mpsc::unbounded_channel::<(u64, Msg)>();
    let no_display_hints = Arc::new(std::sync::Mutex::new(NoDisplayHints::default()));
    let _ = send.set_priority(100);
    {
        let no_display_hints = no_display_hints.clone();
        let (tx, sh) = (tx.clone(), sh.clone());
        tokio::spawn(async move {
            let mut private = needs_private_target;
            #[cfg(target_os = "macos")]
            let mut mac_announced = false;
            loop {
                let mut m = tokio::select! {
                    m = wrx.recv() => match m {
                        // Mac rosters must carry both an output generation and an accepted revision.
                        #[cfg(target_os = "macos")]
                        Some(Msg::Monitors { .. }) => continue,
                        Some(m) => m,
                        None => break,
                    },
                    Some((generation, _rev, m)) = samples.recv() => {
                        if !sh.output.permits(generation) { continue; }
                        #[cfg(target_os = "macos")]
                        if let Some(rev) = _rev
                            && crate::monitors::ready(&sh.monitors, sh.output.generation()) != Some(rev)
                        { continue; }
                        m
                    }
                    Some((generation, m)) = cursors.recv() => {
                        if !sh.output.permits(generation) { continue; }
                        m
                    }
                };
                #[cfg(target_os = "macos")]
                if matches!(m, Msg::Monitors { .. } | Msg::Info { .. })
                    && crate::monitors::ready(&sh.monitors, sh.output.generation()).is_none()
                { continue; }
                if let Msg::Monitors { list, .. } = &m
                    && (sh.output.generation() & 1 != 0 || !crate::monitors::roster_allowed(sh.monitors.requires_exact_output() && !sh.monitors.is_detached(), list))
                { continue; }
                if let Msg::Info { streaming, .. } = &mut m { streaming.multi_touch_supported = cfg!(windows) && !read_only; }
                if read_only && let Msg::Monitors { list, .. } = &mut m {
                    for screen in list { screen.dpi_min_percent = 0; screen.dpi_max_percent = 0; }
                }
                if !crate::monitors::publish_after_privacy(&m, &mut private) { continue; }
                // The display may have recovered while the hint waited in the queue.
                let no_display_hint = matches!(m, Msg::Hint { what: HINT_NO_DISPLAY });
                if no_display_hint && no_display_hints.lock().unwrap().discard_if_recovered(&sh.no_display) {
                    continue;
                }
                #[cfg(target_os = "macos")]
                if !mac_announced {
                    // A control-stream refresh must not overtake the capture pair.
                    if matches!(m, Msg::Monitors { .. }) { continue; }
                    if no_display_hint {
                        tx.notify_ctrl();
                        if send.write_all(&crate::vdisplay::no_display_info().encode()).await.is_err() { break; }
                        mac_announced = true;
                        // The placeholder was sent, but the hint may have gone stale during that write.
                        if no_display_hints.lock().unwrap().discard_if_recovered(&sh.no_display) { continue; }
                    } else if matches!(m, Msg::Info { .. }) {
                        mac_announced = true;
                    }
                }
                tx.notify_ctrl();
                if send.write_all(&m.encode()).await.is_err() {
                    break;
                }
                if no_display_hint { no_display_hints.lock().unwrap().finish(true); }
            }
        });
    }
    // Send initial virtual display driver status right away so the viewer knows whether
    // rule 5 (create popup) or rule 6 (remote install prompt) applies if no display exists.
    let lock_keys = !read_only && hello.caps & crate::proto::CAN_LOCK_KEYS != 0;
    if lock_keys { let _ = wtx.send(Msg::LockKeysReady); }
    #[cfg(windows)]
    let _ = wtx.send(driver_status_msg(init_driver_state));
    #[cfg(target_os = "macos")]
    if !hello.restore_vdisplays.is_empty() {
        let _ = wtx.send(crate::vdisplay::unsupported_message());
    }
    #[cfg(windows)]
    if supports_vdisplay_memory && !want_vdisplay_restore {
        let initial_snap = if let Some(vd) = vdisplay.clone() {
            let (cid, req) = (peer_id.clone(), hello.restore_vdisplays.clone());
            tokio::task::spawn_blocking(move || vd.owned_temporary_snapshot_matched(&cid, &req)).await.unwrap_or_default()
        } else {
            Vec::new()
        };
        let _ = wtx.send(Msg::VdisplayMemory(crate::proto::VdisplayMemoryEvent::Snapshot(initial_snap)));
    }
    if shared_services {
        let _ = wtx.send(Msg::GamepadDriverStatus {
            status: if crate::gamepad::driver_installed() {
                crate::proto::GDRIVER_INSTALLED
            } else {
                crate::proto::GDRIVER_NOT_INSTALLED
            },
            error: String::new(),
        });
    }
    let _ = wtx.send(Msg::PrivacyScreenState {
        on: needs_private_target,
        error: if needs_private_target { privacy.lock_error() } else { String::new() },
        allowed: allow_privacy,
    });
    let eligible_parent = (shared_services && allow_privacy && hello.caps & crate::proto::CAN_PRIVATE_POPOUT != 0).then_some(conn);
    if needs_private_target && let Some(c) = eligible_parent && let Some(grant) = privacy.popout_grant(&peer_id, c) {
        let _ = wtx.send(grant);
    }
    let pipe = {
        #[cfg(windows)]
        let (tx, sh, info) = (tx.clone(), sh.clone(), wtx.clone());
        #[cfg(target_os = "macos")]
        let (tx, sh, info) = (tx.clone(), sh.clone(), sampled.clone());
        let conn = conn.clone();
        std::thread::Builder::new().name("capture".into()).spawn(move || {
            if let Err(e) = pipeline::run(cfg, tx, sh, info) {
                log!("capture ended: {e:#}");
                if let Some(failure) = e.downcast_ref::<pipeline::ExactCaptureUnavailable>() {
                    let reason = if failure.interrupted { POPOUT_CAPTURE_INTERRUPTED } else { POPOUT_CAPTURE_UNAVAILABLE };
                    conn.close(crate::proto::CLOSE_DISPLAY_UNAVAILABLE.into(), reason);
                    return;
                }
                if !e.is::<crate::monitors::DisplayUnavailable>() && let Some(failure) = e.downcast_ref::<pipeline::CaptureFailed>() {
                    conn.close(crate::proto::CLOSE_CAPTURE_FAILED.into(), failure.0.as_bytes());
                    return;
                }
                #[cfg(target_os = "macos")]
                if e.is::<crate::monitors::DisplayUnavailable>() {
                    conn.close(crate::proto::CLOSE_DISPLAY_UNAVAILABLE.into(), b"selected display unavailable");
                    return;
                }
                close_detached(&conn);
            }
        })?
    };
    let mut restore_task = if want_vdisplay_restore && let Some(vd) = vdisplay.clone() {
        let p = privacy.clone();
        let (conn, wtx, sh) = (conn.clone(), wtx.clone(), sh.clone());
        let (cid, pname, req) = (peer_id.clone(), peer_name.clone(), hello.restore_vdisplays.clone());
        Some(tokio::spawn(async move {
            if conn.close_reason().is_some() || sh.stop.load(Ordering::Relaxed) {
                return;
            }
            let (conn_cancel, sh_cancel) = (conn.clone(), sh.clone());
            match tokio::task::spawn_blocking(move || {
                during_private_display_change(&conn_cancel, &sh_cancel, &p, Some(&vd), || p.restore_remembered_displays(&vd, &cid, &pname, &req, ||
                    conn_cancel.close_reason().is_some() || sh_cancel.stop.load(Ordering::Relaxed)))
            }).await {
                Ok(out) => {
                    if conn.close_reason().is_some() || sh.stop.load(Ordering::Relaxed) {
                        return;
                    }
                    #[cfg(windows)]
                    let _ = wtx.send(Msg::VdisplayMemory(crate::proto::VdisplayMemoryEvent::Snapshot(out.snapshot)));
                    if let Some(message) = out.error {
                        let _ = wtx.send(Msg::VirtualDisplayError { message });
                    }
                    let _ = wtx.send(crate::monitors::refresh_after_change(&sh.monitors));
                    notify_detached_monitors_changed();
                }
                Err(e) => {
                    log!("vdisplay: restore remembered displays task failed: {e}");
                    let _ = wtx.send(Msg::VirtualDisplayError { message: crate::i18n::tr(
                        "未能确认虚拟屏恢复结果，已保留原配置",
                        "Could not confirm virtual display restoration; saved settings were kept",
                    ).into() });
                }
            }
        }))
    } else {
        None
    };
    {
        let sh = sh.clone();
        let caps = if read_only { 0 } else { hello.caps };
        std::thread::Builder::new().name("cursor".into()).spawn(move || cursor::watch(cursor_tx, sh, caps))?;
    }
    let want_windows = shared_services && !read_only && (hello.caps & crate::proto::CAN_NO_WINDOWS) == 0;
    let win_watch = if want_windows {
        // Icons and thumbnails go on their own low-priority stream: a burst of
        // them must not hold up the control stream (pongs, cursor, stats).
        let (aux_out, mut arx) = mpsc::unbounded_channel::<(u64, Msg)>();
        let (aconn, output) = (conn.clone(), sh.output.clone());
        tokio::spawn(async move {
            let Ok(mut s) = aconn.open_uni().await else { return };
            let _ = s.set_priority(-1);
            if s.write_all(&[crate::proto::STREAM_AUX]).await.is_err() {
                return;
            }
            while let Some((generation, m)) = arx.recv().await {
                if !output.permits(generation) { continue; }
                if s.write_all(&m.encode()).await.is_err() {
                    break;
                }
            }
        });
        let (out, sh) = (sampled.clone(), sh.clone());
        Some(std::thread::Builder::new().name("windows".into()).spawn(move || watch_windows(out, aux_out, sh))?)
    } else {
        sh.win_watch_mode.store(crate::proto::WIN_WATCH_OFF, Ordering::Relaxed);
        None
    };
    let clip = if shared_services && !read_only {
        ClipSync::start_clip(conn, wtx.clone(), true, service)
            .inspect_err(|e| log!("clipboard sharing off: {e:#}"))
            .ok()
    } else {
        None
    };
    if shared_services {
        tokio::spawn(crate::uni_demux::accept_uni_loop(conn.clone(), clip.as_ref().map(Arc::downgrade), None));
    }
    {
        let (tx, wtx, conn) = (tx.clone(), wtx.clone(), conn.clone());
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            tick.tick().await;
            while conn.close_reason().is_none() {
                tick.tick().await;
                if wtx.send(Msg::Stats(tx.take_stats())).is_err() {
                    break;
                }
            }
        });
    }
    let audio_paused = Arc::new(AtomicBool::new(false));
    let audio_host = (shared_services && !read_only).then(|| AudioHost::start(
        conn.clone(),
        tokio::runtime::Handle::current(),
        audio_paused.clone(),
        tx.audio_red_level(),
        wtx.clone(),
    ));
    tokio::spawn(watch_path(conn.clone(), tx.clone(), audio_paused, sh.clone(), wtx.clone()));
    tokio::spawn(watch_hint(conn.clone(), sh.clone(), wtx.clone(), rdp_active, no_display_hints));
    let result = control_loop(
        recv,
        &sh,
        &wtx,
        &sampled,
        clip.as_deref(),
        audio_host.as_ref(),
        shared_services,
        vdisplay.as_ref(),
        &privacy,
        &peer_id,
        &peer_name,
        preferred_spec,
        eligible_parent,
        conn,
        allow_privacy,
        read_only,
        lock_keys,
        want_windows,
        supports_vdisplay_memory,
        &mut restore_task,
    )
    .await;
    drop(parent); // revoke and close children before cleanup or any topology restore
    // Inspect the peer's close reason BEFORE calling `conn.close()` locally,
    // because calling `conn.close()` first would record `LocallyClosed` and hide
    // a clean viewer disconnect (`b"bye"` / `b"viewer disconnected"`).
    let mut peer_close = conn.close_reason();
    if peer_close.is_none() {
        let _ = tokio::time::timeout(Duration::from_millis(100), conn.closed()).await;
        peer_close = conn.close_reason();
    }
    *disconnect_grace = disconnect_grace_for(peer_close.as_ref());
    if privacy.is_active() {
        log!(
            "privacy: session stream ended (peer_close={peer_close:?}, grace={}s)",
            disconnect_grace.as_secs()
        );
    }
    // Close first: writes still waiting on the link (lossless audio) end at once.
    if result.as_ref().is_err_and(|e| e.is::<crate::monitors::DisplayUnavailable>()) {
        conn.close(crate::proto::CLOSE_DISPLAY_UNAVAILABLE.into(), b"privacy screen unavailable");
    } else {
        conn.close(0u32.into(), b"bye");
    }
    if let Some(audio_host) = audio_host {
        let _ = tokio::task::spawn_blocking(move || drop(audio_host)).await;
    }
    sh.stop.store(true, Ordering::Relaxed);
    sh.wake_win_watch();
    sh.notify_wake();
    let _ = tokio::task::spawn_blocking(move || {
        let _ = pipe.join();
        if let Some(h) = win_watch {
            let _ = h.join();
        }
    }).await;
    if let Some(task) = restore_task {
        let _ = task.await;
    }
    result
}

/// Polls real visible top-level windows on a dedicated thread (so `SetThreadDesktop`
/// never leaks onto Tokio worker threads), pushes `Msg::Windows` on change,
/// real Windows process icons (`Msg::AppIcon`) once per app_key, and live
/// window thumbnails (`Msg::WindowThumb`) whenever a window's image changes.
fn watch_windows(out: mpsc::UnboundedSender<(u64, Option<u64>, Msg)>, aux_out: mpsc::UnboundedSender<(u64, Msg)>, sh: Arc<PipeShared>) {
    use std::collections::{HashMap, HashSet};

    let mut last: Option<Vec<crate::proto::WindowDesc>> = None;
    let mut sent_icons: HashSet<String> = HashSet::new();
    let mut thumb_hashes: HashMap<u64, u64> = HashMap::new();
    let mut waited_for_monitors = 0u32;
    let mut cycle: u32 = 0;
    let mut prev_mode: u8 = crate::proto::WIN_WATCH_OFF;
    let mut previous = sh.output.generation();

    fn fnv64(data: &[u8]) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for &b in data {
            h ^= b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        h
    }

    let wait_or_wake = |sh: &PipeShared, dur: Duration| {
        let (lock, cv) = &sh.win_watch_wake;
        let guard = lock.lock().unwrap();
        let seq = *guard;
        if !sh.stop.load(Ordering::Relaxed) {
            let _ = cv.wait_timeout_while(guard, dur, |s| *s == seq && !sh.stop.load(Ordering::Relaxed));
        }
    };

    while !sh.stop.load(Ordering::Relaxed) {
        let generation = sh.output.generation();
        if generation != previous {
            previous = generation;
            last = None;
            sent_icons.clear();
            thumb_hashes.clear();
        }
        let mode = sh.win_watch_mode.load(Ordering::Relaxed);
        if !sh.output.permits(generation) || mode == crate::proto::WIN_WATCH_OFF || sh.viewer_away.load(Ordering::Relaxed) {
            prev_mode = crate::proto::WIN_WATCH_OFF;
            wait_or_wake(&sh, Duration::from_millis(500));
            continue;
        }
        let resumed_full = mode >= crate::proto::WIN_WATCH_FULL && prev_mode < crate::proto::WIN_WATCH_FULL;
        prev_mode = mode;

        let mons = crate::monitors::snapshot(&sh.monitors);
        if mons.is_empty() && waited_for_monitors < 10 {
            waited_for_monitors += 1;
            wait_or_wake(&sh, Duration::from_millis(80));
            continue;
        }
        let list = crate::winlist::enumerate(&mons);
        let list_changed = last.as_ref() != Some(&list);
        if list_changed && out.send((generation, None, Msg::Windows { list: list.clone() })).is_err() {
            return;
        }

        // Send real Windows process/window icon PNG once per app_key.
        for win in &list {
            if sh.stop.load(Ordering::Relaxed) {
                return;
            }
            if !sent_icons.contains(&win.app_key) {
                if let Some(png) = crate::winlist::extract_app_icon_png(win.hwnd) {
                    sent_icons.insert(win.app_key.clone());
                    if aux_out.send((generation, Msg::AppIcon { app_key: win.app_key.clone(), png })).is_err() {
                        return;
                    }
                }
            }
        }

        // Capture real live window thumbnails only in WIN_WATCH_FULL mode, on first sight,
        // list change, immediate resume to Hub, or every 2nd cycle (~2.5 s).
        // Skip while in single-window mode or when viewer paused window watching (e.g. Fullscreen).
        let in_focused_stream = sh.target_window.load(Ordering::Relaxed) != 0;
        if mode >= crate::proto::WIN_WATCH_FULL
            && !in_focused_stream
            && (resumed_full || list_changed || cycle % 2 == 0)
        {
            let live_hwnds: HashSet<u64> = list.iter().map(|w| w.hwnd).collect();
            thumb_hashes.retain(|h, _| live_hwnds.contains(h));
            for win in list.iter().take(24) {
                if sh.stop.load(Ordering::Relaxed)
                    || sh.target_window.load(Ordering::Relaxed) != 0
                    || sh.win_watch_mode.load(Ordering::Relaxed) < crate::proto::WIN_WATCH_FULL
                    || sh.viewer_away.load(Ordering::Relaxed)
                {
                    break;
                }
                if win.minimized {
                    continue;
                }
                if let Some(png) = crate::winlist::capture_window_thumb_png(win.hwnd) {
                    let h = fnv64(&png);
                    if thumb_hashes.get(&win.hwnd) != Some(&h) {
                        thumb_hashes.insert(win.hwnd, h);
                        if aux_out.send((generation, Msg::WindowThumb { hwnd: win.hwnd, png })).is_err() {
                            return;
                        }
                    }
                }
            }
        }

        if list_changed {
            last = Some(list);
        }
        cycle = cycle.wrapping_add(1);
        wait_or_wake(&sh, Duration::from_millis(1200));
    }
}

/// How long the picture may stay paused before the session ends.
const PAUSE_LIMIT: Duration = Duration::from_secs(10);

/// Video and input never go through a public relay: while the only way left
/// is one, the picture pauses; if no direct way (or own relay) comes back
/// within `PAUSE_LIMIT` (not counting time the viewer is away), the session
/// ends. The picture also pauses (with no limit and nothing told the viewer)
/// while the viewer is in the background.
async fn watch_path(
    conn: Connection,
    tx: Arc<VideoTx>,
    audio_paused: Arc<AtomicBool>,
    sh: Arc<PipeShared>,
    wtx: mpsc::UnboundedSender<Msg>,
) {
    let mut since: Option<Instant> = None;
    let mut paused = false;
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    while conn.close_reason().is_none() {
        tick.tick().await;
        let (kind, addr, _) = net::selected_path(&conn);
        let public = kind == net::PathKind::Public;
        let away = sh.viewer_away.load(Ordering::Relaxed);
        // Nothing is shown while the viewer is away: the limit runs once it is back.
        if away && since.is_some() {
            since = Some(Instant::now());
        }
        match (public, since) {
            (true, None) => {
                log!("only a public relay ({addr}) between us: picture paused");
                since = Some(Instant::now());
                let _ = wtx.send(Msg::Paused { on: true });
            }
            (true, Some(t)) if t.elapsed() > PAUSE_LIMIT => {
                log!("no direct way back within {} s: ending the session", PAUSE_LIMIT.as_secs());
                conn.close(net::CLOSE_NO_DIRECT.into(), b"no direct path");
                return;
            }
            (false, Some(t)) => {
                log!("{} again after {:.1} s: picture goes on", net::path_label(kind), t.elapsed().as_secs_f64());
                since = None;
                let _ = wtx.send(Msg::Paused { on: false });
            }
            _ => {}
        }
        let want = since.is_some() || away;
        if want != paused {
            paused = want;
            #[cfg(target_os = "macos")]
            sh.set_paused(&tx, want);
            #[cfg(windows)]
            tx.paused.store(want, Ordering::Relaxed);
            audio_paused.store(want, Ordering::Relaxed);
            if !want {
                sh.want_key.store(true, Ordering::Relaxed);
            }
            sh.notify_wake();
        }
    }
}

// watch_hint is the only NO_DISPLAY producer. The writer retires those hints in FIFO
// order, so only a drop at the tail can require a retry. Never hold the lock over I/O.
#[derive(Default)]
struct NoDisplayHints {
    pending: usize,
    retry: bool,
}

impl NoDisplayHints {
    fn reserve(&mut self, changed: bool) -> bool {
        if !changed && !self.retry { return false; }
        self.retry = false;
        self.pending += 1;
        true
    }

    fn discard_if_recovered(&mut self, no_display: &AtomicBool) -> bool {
        if no_display.load(Ordering::Acquire) { return false; }
        self.finish(false);
        true
    }

    fn finish(&mut self, written: bool) {
        self.pending -= 1;
        self.retry = !written && self.pending == 0;
    }
}

/// Tells the viewer why no picture comes (`Msg::Hint`), and when it comes
/// again. The session stays: the capture loop keeps trying and the picture
/// comes back by itself.
async fn watch_hint(
    conn: Connection, sh: Arc<PipeShared>, wtx: mpsc::UnboundedSender<Msg>, rdp_active: bool,
    no_display_hints: Arc<std::sync::Mutex<NoDisplayHints>>,
) {
    let mut last = if rdp_active { HINT_RDP } else { HINT_NONE };
    if rdp_active { let _ = wtx.send(Msg::Hint { what: last }); }
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    while conn.close_reason().is_none() {
        tick.tick().await;
        let no_display = sh.no_display.load(Ordering::Relaxed);
        let Ok(hint) = tokio::task::spawn_blocking(move || {
            if crate::desktop::active_rdp_session() {
                HINT_RDP
            } else if no_display {
                HINT_NO_DISPLAY
            } else {
                crate::desktop::secure_screen_hint()
            }
        }).await else { continue; };
        let changed = hint != last;
        if hint == HINT_NO_DISPLAY {
            if !sh.no_display.load(Ordering::Acquire) || !no_display_hints.lock().unwrap().reserve(changed) {
                continue;
            }
        } else if !changed {
            continue;
        }
        // A retry is not another local transition (in particular, not another RDP exit).
        if changed {
            log!("hint to the viewer: {hint} (was {last})");
            apply_hint_change(&sh, last, hint);
        }
        if wtx.send(Msg::Hint { what: hint }).is_err() { return; }
        last = hint;
    }
}

fn apply_hint_change(sh: &PipeShared, last: u8, hint: u8) {
    if last == HINT_RDP {
        // An RDP handoff can replace the capture source without changing its DXGI name.
        #[cfg(windows)]
        sh.monitors.request_reopen();
        sh.notify_wake();
    }
    if hint == HINT_NONE {
        sh.want_key.store(true, Ordering::Relaxed);
    }
}

/// The streamed display (or window) on the desktop, for mapping input.
#[cfg(windows)]
type DisplayRect = windows::Win32::Foundation::RECT;
#[cfg(not(windows))]
type DisplayRect = crate::macsys::Rect;

enum InjectCmd {
    Move { display: DisplayRect, x: u16, y: u16 },
    MouseDelta { display: DisplayRect, dx: i16, dy: i16 },
    Button { display: DisplayRect, button: u8, down: bool },
    Touch { display: DisplayRect, frame: crate::proto::TouchFrame },
    CancelTouch,
    Pen { display: DisplayRect, phase: u8, x: u16, y: u16, pressure: u16, tilt_x: i8, tilt_y: i8, flags: u8 },
    Wheel { display: DisplayRect, delta: i16, horizontal: bool },
    Key { display: DisplayRect, scan: u16, down: bool },
    LockKeys(u8),
    Text { display: DisplayRect, text: String },
    FocusWindow {
        hwnd: u64,
        monitors: Vec<crate::proto::MonitorDesc>,
        reply: tokio::sync::oneshot::Sender<Option<(u8, Vec<crate::proto::WindowDesc>)>>,
    },
    ListWindows {
        monitors: Vec<crate::proto::MonitorDesc>,
        reply: tokio::sync::oneshot::Sender<Vec<crate::proto::WindowDesc>>,
    },
    MoveWindowToMonitor {
        hwnd: u64,
        monitor: u8,
        monitors: Vec<crate::proto::MonitorDesc>,
        reply: tokio::sync::oneshot::Sender<Vec<crate::proto::WindowDesc>>,
    },
    ReleaseAll { display: DisplayRect },
    Gamepad(crate::proto::GamepadState),
    GamepadResetNotice,
    Cursor { display: DisplayRect, reply: tokio::sync::oneshot::Sender<(u16, u16)> },
}

fn select_monitor(sh: &PipeShared, index: u8) -> Result<bool> {
    #[cfg(windows)]
    { crate::monitors::select(&sh.monitors, index) }
    #[cfg(target_os = "macos")]
    {
        let changed = crate::monitors::select(&sh.monitors, index, &sh.output)?;
        if changed { sh.notify_wake(); }
        Ok(changed)
    }
}

// Input can wait in a queue past a monitor change, even between two screens
// with identical rectangles. Stamp it when received and recheck on dispatch.
#[cfg(target_os = "macos")]
type MacInput = (u64, Option<u64>, InjectCmd);

#[cfg(target_os = "macos")]
#[derive(Clone)]
struct MacSender {
    tx: std::sync::mpsc::Sender<MacInput>,
    generation: u64,
    source: Option<u64>,
}

#[cfg(target_os = "macos")]
impl MacSender {
    fn send(&self, cmd: InjectCmd) -> Result<(), std::sync::mpsc::SendError<MacInput>> {
        self.tx.send((self.generation, self.source, cmd))
    }
}

#[cfg(target_os = "macos")]
fn mac_input_ready(sh: &PipeShared, generation: u64, source: Option<u64>) -> bool {
    source.is_some() && !sh.stop.load(Ordering::Relaxed) && sh.output.permits(generation)
        && crate::monitors::ready(&sh.monitors, generation) == source
}

// Default-deny new control messages for a view-only session. Host maintenance
// additionally requires this host's "My devices" grant, never a client claim.
fn host_message_allowed(msg: &Msg, read_only: bool, allow_privacy: bool) -> bool {
    match msg {
        Msg::VirtualDisplayCreate { .. } | Msg::VirtualDisplayClose { .. } | Msg::VirtualDisplayDriverInstall
        | Msg::SetMonitorDpi { .. } | Msg::GamepadDriverInstall | Msg::SetPrivacyScreen { .. } => !read_only && allow_privacy,
        Msg::Ping { .. } | Msg::RequestKeyframe | Msg::Quality(_) | Msg::Throttle { .. } | Msg::SelectMonitor { .. } => true,
        _ => !read_only,
    }
}

/// Applies the viewer's input until the control stream ends.
/// All `SetThreadDesktop` / `SendInput` / `GetCursorPos` calls are isolated to
/// a dedicated OS thread so Tokio worker threads never have their desktop
/// binding mutated or blocked.
#[allow(clippy::too_many_arguments)]
async fn control_loop(
    recv: &mut RecvStream,
    sh: &Arc<PipeShared>,
    wtx: &mpsc::UnboundedSender<Msg>,
    sampled: &mpsc::UnboundedSender<(u64, Option<u64>, Msg)>,
    clip: Option<&ClipSync>,
    audio_host: Option<&AudioHost>,
    shared_services: bool,
    vdisplay: Option<&VirtualDisplayManager>,
    privacy: &crate::privacy::PrivacyController,
    peer_id: &str,
    peer_name: &str,
    preferred_spec: Option<VdisplaySpec>,
    eligible_parent: Option<&Connection>,
    conn: &Connection,
    allow_privacy: bool,
    read_only: bool,
    lock_keys: bool,
    want_windows: bool,
    supports_vdisplay_memory: bool,
    restore_task: &mut Option<tokio::task::JoinHandle<()>>,
) -> Result<()> {
    let session_id = conn.stable_id();
    let init_display = *sh.display.lock().unwrap();
    #[cfg(target_os = "macos")]
    let (inj_tx, inj_rx) = std::sync::mpsc::channel::<MacInput>();
    #[cfg(windows)]
    let (inj_tx, inj_rx) = std::sync::mpsc::channel::<InjectCmd>();
    let wtx_gamepad = wtx.clone();
    let touch_output = sh.clone();
    let inj_thread = std::thread::Builder::new().name("inject".into()).spawn(move || {
        let mut inj = Injector::new(init_display);
        let mut gamepad_host = (shared_services && !read_only).then(|| crate::gamepad::GamepadHost::new(wtx_gamepad));
        let mut last_move_pos: Option<(u16, u16)> = None;
        let mut last_move_at = Instant::now() - Duration::from_secs(1);
        let touch_ready = |display| !touch_output.stop.load(Ordering::Relaxed)
            && !touch_output.viewer_away.load(Ordering::Relaxed) && !touch_output.no_display.load(Ordering::Relaxed)
            && display == *touch_output.display.lock().unwrap()
            && touch_output.monitors.touch_output_ready(display, touch_output.target_window.load(Ordering::Acquire) != 0);
        let mut last_touch_check = Instant::now();
        loop {
            // While fingers are held Windows may switch desktops with no more packets from the tablet.
            // Outside an active gesture the input thread remains fully asleep.
            let cmd = if inj.touching() {
                let poll = Duration::from_millis(100);
                if last_touch_check.elapsed() >= poll {
                    let display = *touch_output.display.lock().unwrap();
                    inj.set_display(display);
                    if !touch_ready(display) || !crate::desktop::user_desktop_shown() {
                        inj.cancel_touch();
                    }
                    last_touch_check = Instant::now();
                }
                let now = Instant::now();
                if inj.touch_flush_deadline().is_some_and(|at| now >= at) {
                    inj.flush_touch_update(&touch_ready);
                }
                let mut wait = poll.saturating_sub(last_touch_check.elapsed());
                if let Some(at) = inj.touch_flush_deadline() {
                    wait = wait.min(at.saturating_duration_since(now));
                }
                match inj_rx.recv_timeout(wait) {
                    Ok(cmd) => cmd,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                }
            } else if let Ok(cmd) = inj_rx.recv() { cmd } else { break };
            #[cfg(target_os = "macos")]
            let (generation, source, cmd) = cmd;
            #[cfg(target_os = "macos")]
            if !matches!(cmd, InjectCmd::ReleaseAll { .. } | InjectCmd::CancelTouch | InjectCmd::GamepadResetNotice)
                && !mac_input_ready(&touch_output, generation, source)
            {
                inj.release_all();
                if let Some(gp) = &mut gamepad_host { gp.release_all(); }
                continue;
            }
            match cmd {
                InjectCmd::CancelTouch => inj.cancel_touch(),
                InjectCmd::Touch { display, frame } => {
                    if !touch_ready(display) {
                        inj.cancel_touch();
                        continue;
                    }
                    inj.set_display(display);
                    inj.touch(&frame, &touch_ready);
                }
                InjectCmd::Move { display, x, y } => {
                    inj.set_display(display);
                    let moved = last_move_pos.is_none_or(|(px, py)| px.abs_diff(x) > 8 || py.abs_diff(y) > 8);
                    inj.move_to(x, y);
                    last_move_pos = Some((x, y));
                    if moved {
                        last_move_at = Instant::now();
                    }
                }
                InjectCmd::MouseDelta { display, dx, dy } => {
                    inj.set_display(display);
                    inj.move_delta(dx, dy);
                }
                InjectCmd::Button { display, button, down } => {
                    inj.set_display(display);
                    // A tap from a touch viewer (one that watches windows) moves the
                    // pointer and clicks at once: let the app see the hover first.
                    // A PC viewer's mouse is already there, so it clicks at once.
                    if want_windows && button == 0 && down && last_move_at.elapsed() < Duration::from_millis(8) {
                        std::thread::sleep(Duration::from_millis(6));
                    }
                    inj.button(button, down);
                }
                InjectCmd::Pen { display, phase, x, y, pressure, tilt_x, tilt_y, flags } => {
                    inj.set_display(display);
                    inj.pen(phase, x, y, pressure, tilt_x, tilt_y, flags);
                }
                InjectCmd::Wheel { display, delta, horizontal } => {
                    inj.set_display(display);
                    inj.wheel(delta, horizontal);
                }
                InjectCmd::LockKeys(mask) => inj.sync_lock_keys(mask),
                InjectCmd::Key { display, scan, down } => {
                    inj.set_display(display);
                    inj.key(scan, down);
                }
                InjectCmd::Text { display, text } => {
                    inj.set_display(display);
                    inj.text(&text);
                }
                InjectCmd::FocusWindow { hwnd, monitors, reply } => {
                    let res = crate::winlist::focus_window_only(hwnd, &monitors)
                        .map(|mon_idx| (mon_idx, crate::winlist::enumerate(&monitors)));
                    let _ = reply.send(res);
                }
                InjectCmd::ListWindows { monitors, reply } => {
                    let _ = reply.send(crate::winlist::enumerate(&monitors));
                }
                InjectCmd::MoveWindowToMonitor { hwnd, monitor, monitors, reply } => {
                    let _ = crate::winlist::move_window_to_monitor(hwnd, monitor, &monitors);
                    let _ = reply.send(crate::winlist::enumerate(&monitors));
                }
                InjectCmd::ReleaseAll { display } => {
                    inj.set_display(display);
                    inj.release_all();
                    if let Some(gp) = &mut gamepad_host { gp.release_all(); }
                }
                InjectCmd::Gamepad(g) => {
                    if let Some(gp) = &mut gamepad_host { gp.apply(g); }
                }
                InjectCmd::GamepadResetNotice => {
                    if let Some(gp) = &mut gamepad_host { gp.reset_driver_notice(); }
                }
                InjectCmd::Cursor { display, reply } => {
                    inj.set_display(display);
                    let _ = reply.send(inj.cursor());
                }
            }
        }
        inj.release_all();
        if let Some(gp) = &mut gamepad_host { gp.release_all(); }
    })?;
    let guard_epoch = Instant::now();
    let mut input_guard = crate::input_guard::InputGuard::new();
    let mut batch_verdict = crate::input_guard::InputVerdict::Accept;
    let result = loop {
        let msg = match read_msg(recv).await {
            Ok(m) => m,
            Err(e) => break Err(e),
        };
        if !host_message_allowed(&msg, read_only, allow_privacy) {
            let error = crate::i18n::tr(
                "仅「我的设备」的非只读连接可以更改系统设置",
                "Only a writable connection from My Devices can change system settings",
            );
            let reply = match msg {
                Msg::GamepadDriverInstall => Msg::GamepadDriverStatus {
                    status: crate::proto::GDRIVER_FAILED, error: error.into(),
                },
                #[cfg(target_os = "macos")]
                Msg::VirtualDisplayDriverInstall => Msg::VirtualDisplayError { message: error.into() },
                #[cfg(windows)]
                Msg::VirtualDisplayDriverInstall => Msg::VirtualDisplayDriverStatus {
                    status: VDRIVER_FAILED, error: error.into(),
                },
                Msg::VirtualDisplayCreate { .. } | Msg::VirtualDisplayClose { .. } | Msg::SetMonitorDpi { .. } =>
                    Msg::VirtualDisplayError { message: error.into() },
                Msg::SetPrivacyScreen { .. } => Msg::PrivacyScreenState {
                    on: privacy.is_active(), error: error.into(), allowed: false,
                },
                _ => continue,
            };
            let _ = wtx.send(reply);
            continue;
        }
        // Queue manual topology changes behind the initial restore snapshot.
        if matches!(msg, Msg::VirtualDisplayCreate { .. } | Msg::VirtualDisplayClose { .. }
            | Msg::VirtualDisplayDriverInstall | Msg::SetPrivacyScreen { .. } | Msg::SetMonitorDpi { .. })
            && let Some(task) = restore_task.take()
        {
            let _ = task.await;
        }
        let generation = sh.output.generation();
        #[cfg(target_os = "macos")]
        let inj_tx = MacSender { tx: inj_tx.clone(), generation, source: crate::monitors::ready(&sh.monitors, generation) };
        let display = *sh.display.lock().unwrap();
        match msg {
            Msg::InputTick { ms } => {
                let recv_ms = guard_epoch.elapsed().as_millis() as u64;
                batch_verdict = input_guard.check(ms, recv_ms);
                if matches!(batch_verdict, crate::input_guard::InputVerdict::Drop { release_all: true }) {
                    log!("stale input (>2 s late): dropping buffered events and releasing held keys");
                    let _ = inj_tx.send(InjectCmd::ReleaseAll { display });
                }
            }
            Msg::TouchFrame(frame) if !read_only => {
                if matches!(batch_verdict, crate::input_guard::InputVerdict::Accept)
                    && !sh.viewer_away.load(Ordering::Relaxed) && !frame.contacts().is_empty()
                {
                    sh.mark_pointer_inject();
                    let _ = inj_tx.send(InjectCmd::Touch { display, frame });
                } else {
                    let _ = inj_tx.send(InjectCmd::CancelTouch);
                }
            }
            Msg::MouseMove { x, y } => {
                if matches!(batch_verdict, crate::input_guard::InputVerdict::Accept) {
                    sh.mark_pointer_inject();
                    let _ = inj_tx.send(InjectCmd::Move { display, x, y });
                }
            }
            Msg::MouseDelta { dx, dy } => {
                if matches!(batch_verdict, crate::input_guard::InputVerdict::Accept) {
                    sh.mark_pointer_inject();
                    let _ = inj_tx.send(InjectCmd::MouseDelta { display, dx, dy });
                }
            }
            Msg::MouseButton { button, down } => {
                if matches!(batch_verdict, crate::input_guard::InputVerdict::Accept) {
                    sh.mark_pointer_inject();
                    let _ = inj_tx.send(InjectCmd::Button { display, button, down });
                }
            }
            Msg::Pen { phase, x, y, pressure, tilt_x, tilt_y, flags } => {
                if matches!(batch_verdict, crate::input_guard::InputVerdict::Accept) {
                    sh.mark_pointer_inject();
                    let _ = inj_tx.send(InjectCmd::Pen { display, phase, x, y, pressure, tilt_x, tilt_y, flags });
                }
            }
            Msg::Wheel { delta, horizontal } => {
                if matches!(batch_verdict, crate::input_guard::InputVerdict::Accept) {
                    sh.mark_pointer_inject();
                    let _ = inj_tx.send(InjectCmd::Wheel { display, delta, horizontal });
                }
            }
            Msg::LockKeys { mask } if lock_keys && mask & !7 == 0 => {
                if matches!(batch_verdict, crate::input_guard::InputVerdict::Accept) {
                    let _ = inj_tx.send(InjectCmd::LockKeys(mask));
                }
            }
            Msg::Key { scan, down } => {
                if matches!(batch_verdict, crate::input_guard::InputVerdict::Accept) {
                    let _ = inj_tx.send(InjectCmd::Key { display, scan, down });
                }
            }
            Msg::TextInput { text } => {
                if matches!(batch_verdict, crate::input_guard::InputVerdict::Accept) && !text.is_empty() {
                    let _ = inj_tx.send(InjectCmd::Text { display, text });
                }
            }
            Msg::GamepadState(g) => {
                if shared_services && !read_only && matches!(batch_verdict, crate::input_guard::InputVerdict::Accept) {
                    let _ = inj_tx.send(InjectCmd::Gamepad(g));
                }
            }
            Msg::GamepadDriverInstall if shared_services => {
                if crate::gamepad::driver_installed() {
                    let _ = inj_tx.send(InjectCmd::GamepadResetNotice);
                    let _ = wtx.send(Msg::GamepadDriverStatus {
                        status: crate::proto::GDRIVER_INSTALLED,
                        error: String::new(),
                    });
                } else if crate::gamepad::is_driver_installing() {
                    let _ = wtx.send(Msg::GamepadDriverStatus {
                        status: crate::proto::GDRIVER_INSTALLING,
                        error: String::new(),
                    });
                } else {
                    let _ = wtx.send(Msg::GamepadDriverStatus {
                        status: crate::proto::GDRIVER_INSTALLING,
                        error: String::new(),
                    });
                    let wtx_clone = wtx.clone();
                    let inj_tx_clone = inj_tx.clone();
                    tokio::spawn(async move {
                        match crate::gamepad::install_driver().await {
                            Ok(()) => {
                                let _ = inj_tx_clone.send(InjectCmd::GamepadResetNotice);
                                let _ = wtx_clone.send(Msg::GamepadDriverStatus {
                                    status: crate::proto::GDRIVER_INSTALLED,
                                    error: String::new(),
                                });
                            }
                            Err(e) => {
                                let _ = wtx_clone.send(Msg::GamepadDriverStatus {
                                    status: crate::proto::GDRIVER_FAILED,
                                    error: format!("{e:#}"),
                                });
                            }
                        }
                    });
                }
            }
            Msg::FocusWindow { hwnd } if shared_services => {
                let _ = inj_tx.send(InjectCmd::CancelTouch);
                if hwnd == 0 {
                    if sh.target_window.swap(0, Ordering::AcqRel) != 0 {
                        log!("viewer exited single-window mode: returning to full display");
                        sh.target_window_changed.store(true, Ordering::Release);
                    }
                } else {
                    let monitors = crate::monitors::snapshot(&sh.monitors);
                    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                    if inj_tx
                        .send(InjectCmd::FocusWindow { hwnd, monitors, reply: reply_tx })
                        .is_ok()
                        && let Ok(Some((mon_idx, list))) = reply_rx.await
                    {
                        if sh.target_window.swap(0, Ordering::AcqRel) != 0 {
                            sh.target_window_changed.store(true, Ordering::Release);
                        }
                        match select_monitor(sh, mon_idx) {
                            Ok(true) => {
                                log!(
                                    "viewer focused window 0x{hwnd:x} on display {} (switching monitor)",
                                    mon_idx as u32 + 1
                                );
                                // Re-enumerate instead of forwarding the pre-switch list.
                                sh.wake_win_watch();
                                continue;
                            }
                            Ok(false) => {
                                #[cfg(windows)]
                                let _ = wtx.send(crate::monitors::message(&sh.monitors));
                                #[cfg(target_os = "macos")]
                                if let Some((rev, msg)) = crate::monitors::ready_message(&sh.monitors, generation) {
                                    let _ = sampled.send((generation, Some(rev), msg));
                                }
                                log!(
                                    "viewer focused window 0x{hwnd:x} on display {}",
                                    mon_idx as u32 + 1
                                );
                            }
                            Err(e) => {
                                log!(
                                    "focus window 0x{hwnd:x}: failed to select display {}: {e:#}",
                                    mon_idx as u32 + 1
                                );
                            }
                        }
                        let _ = sampled.send((generation, None, Msg::Windows { list }));
                    }
                }
            }
            Msg::SetMonitorDpi { monitor_id, dpi_percent } if !read_only => {
                let Some(m) = crate::monitors::snapshot(&sh.monitors).into_iter().find(|m| m.id == monitor_id)
                    else { continue; };
                if !shared_services && sh.monitors.active_id().as_deref() != Some(monitor_id.as_str()) { continue; }
                let (conn, p, peer, state, vd) = (conn.clone(), privacy.clone(), peer_id.to_owned(), sh.clone(), vdisplay.cloned());
                let result = tokio::task::spawn_blocking(move || {
                    let result = during_private_display_change(&conn, &state, &p, vd.as_ref(), || p.set_display_dpi(&m, dpi_percent, &peer, session_id));
                    #[cfg(windows)]
                    let result = (result, crate::monitors::refresh_after_change(&state.monitors));
                    result
                }).await?;
                #[cfg(windows)]
                let (result, roster) = result;
                if let Err(e) = result { let _ = wtx.send(Msg::VirtualDisplayError { message: format!("{e:#}") }); }
                #[cfg(target_os = "macos")]
                {
                    let generation = sh.output.generation();
                    if let Some((rev, msg)) = crate::monitors::ready_message(&sh.monitors, generation) {
                        let _ = sampled.send((generation, Some(rev), msg));
                    }
                }
                #[cfg(windows)]
                let _ = wtx.send(roster);
            }
            Msg::VirtualDisplayCreate { width, height, hz, dpi_percent, auto } if shared_services => {
                let d_kind = if auto { DisplayKind::Auto } else { DisplayKind::Temporary };
                let Some(vd) = vdisplay.cloned() else {
                    let _ = wtx.send(Msg::VirtualDisplayError {
                        message: crate::i18n::tr("当前主机未启用虚拟屏管理", "Virtual display manager is unavailable on this host").into(),
                    });
                    continue;
                };
                let cid = peer_id.to_string();
                let pname = peer_name.to_string();
                let (conn, p, state) = (conn.clone(), privacy.clone(), sh.clone());
                let res = tokio::task::spawn_blocking(move || during_private_display_change(&conn, &state, &p, Some(&vd), ||
                    p.create_display(&vd, &cid, &pname, d_kind, width, height, hz, dpi_percent)))
                .await;
                match res {
                    Ok(Ok(info)) => {
                        sh.target_window.store(0, Ordering::Release);
                        crate::monitors::set_wanted_id(&sh.monitors, Some(info.id.clone()), true);
                        if supports_vdisplay_memory && info.kind == DisplayKind::Temporary {
                            let _ = wtx.send(Msg::VdisplayMemory(crate::proto::VdisplayMemoryEvent::Created {
                                id: info.id.clone(),
                                spec: VdisplaySpec {
                                    width: info.width,
                                    height: info.height,
                                    hz: info.hz,
                                    dpi_percent: info.dpi_percent,
                                },
                            }));
                        }
                        let _ = wtx.send(crate::monitors::refresh_after_change(&sh.monitors));
                        notify_detached_monitors_changed();
                    }
                    Ok(Err(e)) => {
                        let _ = wtx.send(Msg::VirtualDisplayError { message: format!("{e:#}") });
                    }
                    Err(e) => {
                        let _ = wtx.send(Msg::VirtualDisplayError { message: format!("internal error: {e}") });
                    }
                }
            }
            Msg::VirtualDisplayClose { id } if shared_services => {
                let Some(vd) = vdisplay.cloned() else {
                    let _ = wtx.send(Msg::VirtualDisplayError {
                        message: crate::i18n::tr("当前主机未启用虚拟屏管理", "Virtual display manager is unavailable on this host").into(),
                    });
                    continue;
                };
                let closing_primary = allow_privacy && sh.monitors.requires_exact_output()
                    && sh.monitors.active_id().as_deref() == Some(&id);
                if closing_primary { let _ = inj_tx.send(InjectCmd::CancelTouch); }
                let closed_id = id.clone();
                let (conn, p, peer, state) = (conn.clone(), privacy.clone(), peer_id.to_owned(), sh.clone());
                let res = tokio::task::spawn_blocking(move || {
                    if closing_primary { handoff_before_close(&state, &p, &peer, session_id, &id)?; }
                    during_private_display_change(&conn, &state, &p, Some(&vd), ||
                        p.close_display_if_present(&vd, &id, || close_detached_for_display(&id)))
                }).await;
                if closing_primary && let Some(c) = eligible_parent && let Some(grant) = privacy.popout_grant(peer_id, c) {
                    let _ = wtx.send(grant);
                }
                match res {
                    Ok(Ok(closed)) => {
                        if supports_vdisplay_memory
                            && let Some(info) = closed
                            && info.kind == DisplayKind::Temporary
                            && matches!(&info.source, crate::vdisplay::DisplaySource::Remote { peer_id: owner, .. } if owner == peer_id)
                        {
                            let _ = wtx.send(Msg::VdisplayMemory(crate::proto::VdisplayMemoryEvent::Closed {
                                id: info.id,
                            }));
                        }
                        let _ = wtx.send(crate::monitors::refresh_after_change(&sh.monitors));
                        close_detached_for_display(&closed_id);
                        notify_detached_monitors_changed();
                    }
                    Ok(Err(e)) => {
                        let _ = wtx.send(Msg::VirtualDisplayError { message: format!("{e:#}") });
                    }
                    Err(e) => {
                        let _ = wtx.send(Msg::VirtualDisplayError { message: format!("internal error: {e}") });
                    }
                }
            }
            #[cfg(target_os = "macos")]
            Msg::VirtualDisplayDriverInstall if shared_services => {
                let _ = wtx.send(crate::vdisplay::unsupported_message());
            }
            #[cfg(windows)]
            Msg::VirtualDisplayDriverInstall if shared_services => {
                let Some(vd) = vdisplay.cloned() else {
                    let _ = wtx.send(Msg::VirtualDisplayDriverStatus {
                        status: VDRIVER_FAILED,
                        error: crate::i18n::tr("当前主机未启用虚拟屏管理", "Virtual display manager is unavailable on this host").into(),
                    });
                    continue;
                };
                let cur_state = vd.driver_state(true);
                match cur_state {
                    DriverState::Installed => {
                        let _ = wtx.send(driver_status_msg(DriverState::Installed));
                    }
                    DriverState::Installing => {
                        let _ = wtx.send(driver_status_msg(DriverState::Installing));
                    }
                    DriverState::NotInstalled | DriverState::Failed(_) => {
                        let _ = wtx.send(driver_status_msg(DriverState::Installing));
                        let wtx_clone = wtx.clone();
                        tokio::spawn(async move {
                            let res = tokio::task::spawn_blocking(move || {
                                let r = vd.install_driver();
                                (r, vd.driver_state(true))
                            })
                            .await;
                            match res {
                                Ok((Ok(()), st)) => {
                                    let _ = wtx_clone.send(driver_status_msg(st));
                                }
                                Ok((Err(e), _)) => {
                                    let _ = wtx_clone.send(Msg::VirtualDisplayDriverStatus {
                                        status: VDRIVER_FAILED,
                                        error: format!("{e:#}"),
                                    });
                                }
                                Err(e) => {
                                    let _ = wtx_clone.send(Msg::VirtualDisplayDriverStatus {
                                        status: VDRIVER_FAILED,
                                        error: format!("install task failed: {e}"),
                                    });
                                }
                            }
                        });
                    }
                }
            }
            Msg::SetPrivacyScreen { on } if shared_services => {
                #[cfg(target_os = "macos")]
                if on && !sh.monitors.pin_for_privacy(generation) {
                    let error = crate::i18n::tr("显示来源尚未确认，请等画面出现后再开启隐私屏。",
                        "Display not confirmed. Wait for the first frame before enabling privacy mode.");
                    let _ = wtx.send(Msg::PrivacyScreenState { on: privacy.is_active(), error: error.into(), allowed: allow_privacy });
                    continue;
                }
                #[cfg(target_os = "macos")]
                let previous = if on && sh.output.permits(generation) && !privacy.is_active() {
                    sh.uncovered_output().map(|screen| (crate::privacy::cover_gen(), screen))
                } else { None };
                let acquired = sh.output.block();
                if !acquired { break Err(crate::monitors::DisplayUnavailable.into()); }
                sh.notify_wake();
                sh.wake_win_watch();
                let p = privacy.clone();
                let cid = peer_id.to_string();
                let pname = peer_name.to_string();
                if on {
                    #[cfg(windows)]
                    let state = sh.clone();
                    let res = tokio::task::spawn_blocking(move || {
                        #[cfg(windows)]
                        let previous = if !p.is_active() {
                            uncovered_screen(&state).zip(crate::desktop::follow().ok())
                        } else { None };
                        let result = p.enable(&cid, &pname, preferred_spec, crate::privacy::PrivacyRequest::Manual,
                            || close_detached_for_privacy(session_id));
                        #[cfg(windows)]
                        if let Err(e) = &result && let Some((before, desktop)) = previous {
                            p.resume_failed_enable(e, &state.output, generation | 1, &before, || {
                                if crate::desktop::follow().ok()? != desktop || uncovered_screen(&state)? != before { return None; }
                                crate::monitors::observe_now(&state.monitors).into_iter().find(|m| m.id == before.id)
                            });
                        }
                        result
                    }).await;
                    match res {
                        Ok(Ok(None)) => {
                            sh.output.resume();
                            let notice = crate::i18n::tr("当前只有虚拟屏在显示，本次未开启隐私屏。", "Only virtual displays are active. Privacy mode was not turned on.");
                            let _ = wtx.send(Msg::PrivacyScreenState { on: false, error: notice.into(), allowed: allow_privacy });
                        }
                        Ok(Ok(Some(target_id))) => {
                            // The Mac returns an empty id: its source was pinned before starting.
                            if !target_id.is_empty() {
                                sh.target_window.store(0, Ordering::Release);
                                sh.monitors.protect(target_id, true);
                            }
                            sh.output.resume();
                            let _ = wtx.send(Msg::PrivacyScreenState { on: true, error: String::new(), allowed: allow_privacy });
                            if let Some(c) = eligible_parent && let Some(msg) = privacy.popout_grant(peer_id, c) { let _ = wtx.send(msg); }
                            tokio::time::sleep(Duration::from_millis(150)).await;
                            let _ = wtx.send(crate::monitors::refresh_after_change(&sh.monitors));
                        }
                        Ok(Err(e)) => {
                            let _ = wtx.send(Msg::PrivacyScreenState {
                                on: privacy.is_active(),
                                error: format!("{e:#}"),
                                allowed: allow_privacy,
                            });
                            #[cfg(target_os = "macos")]
                            if let Some((epoch, screen)) = previous && sh.uncovered_output() == Some(screen) {
                                privacy.resume_failed_cover(&e, epoch, &sh.output, generation | 1);
                            }
                        }
                        Err(e) => {
                            let _ = wtx.send(Msg::PrivacyScreenState {
                                on: privacy.is_active(),
                                error: format!("internal error: {e}"),
                                allowed: allow_privacy,
                            });
                        }
                    }
                } else {
                    let state = sh.clone();
                    let res = tokio::task::spawn_blocking(move || {
                        state.monitors.restore_privacy(|| p.disable_from_peer(&cid, false))
                    }).await;
                    match res {
                        Ok(Ok(())) => {
                            sh.target_window.store(0, Ordering::Release);
                            sh.output.resume();
                            let _ = wtx.send(Msg::PrivacyScreenState { on: false, error: String::new(), allowed: allow_privacy });
                            let _ = wtx.send(crate::monitors::refresh_after_change(&sh.monitors));
                        }
                        Ok(Err(e)) => {
                            let _ = wtx.send(Msg::PrivacyScreenState {
                                on: privacy.is_active(),
                                error: format!("{e:#}"),
                                allowed: allow_privacy,
                            });
                            if privacy.is_recovering() {
                                tokio::time::sleep(Duration::from_millis(50)).await;
                                stop_desktops_for_recovery();
                            }
                        }
                        Err(e) => {
                            let _ = wtx.send(Msg::PrivacyScreenState {
                                on: privacy.is_active(),
                                error: format!("internal error: {e}"),
                                allowed: allow_privacy,
                            });
                        }
                    }
                }
                if sh.output.generation() & 1 != 0 {
                    break Err(crate::monitors::DisplayUnavailable.into());
                }
                sh.notify_wake();
                sh.wake_win_watch();
            }
            Msg::SetLockOnDisconnect { on } => {
                if allow_privacy {
                    PEER_SESSIONS.lock().unwrap().set_lock_on_disconnect(peer_id, on);
                    log!("privacy: lock-on-disconnect set to {on}");
                }
            }
            Msg::ReleaseAll => {
                let _ = inj_tx.send(InjectCmd::ReleaseAll { display });
            }
            Msg::Throttle { fps } if fps == crate::proto::THROTTLE_AWAY => {
                let _ = inj_tx.send(InjectCmd::CancelTouch);
                if !sh.viewer_away.swap(true, Ordering::Relaxed) {
                    log!("viewer went to the background: picture paused");
                }
            }
            Msg::Throttle { fps } => {
                if sh.viewer_away.swap(false, Ordering::Relaxed) {
                    // Its clock may not have run while it slept: the next tick starts anew.
                    input_guard = crate::input_guard::InputGuard::new();
                    batch_verdict = crate::input_guard::InputVerdict::Accept;
                    sh.wake_win_watch();
                    log!("viewer is back: picture goes on");
                }
                let prev = sh.throttle_fps.swap(fps, Ordering::Relaxed);
                if prev != fps {
                    if fps > 0 {
                        log!("viewer minimized: throttling capture to {fps} fps (keeping encoder)");
                    } else {
                        log!("viewer restored: resuming full frame rate");
                    }
                }
            }
            Msg::WatchWindows { mode } => {
                sh.set_win_watch_mode(mode);
                if !want_windows && mode >= crate::proto::WIN_WATCH_LIST {
                    let monitors = crate::monitors::snapshot(&sh.monitors);
                    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                    if inj_tx.send(InjectCmd::ListWindows { monitors, reply: reply_tx }).is_ok()
                        && let Ok(list) = reply_rx.await
                    {
                        let _ = sampled.send((generation, None, Msg::Windows { list }));
                    }
                }
            }
            Msg::MoveWindowToMonitor { hwnd, monitor } if shared_services => {
                if !read_only && hwnd != 0 {
                    let monitors = crate::monitors::snapshot(&sh.monitors);
                    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                    if inj_tx
                        .send(InjectCmd::MoveWindowToMonitor { hwnd, monitor, monitors, reply: reply_tx })
                        .is_ok()
                        && let Ok(list) = reply_rx.await
                    {
                        log!("moved window 0x{hwnd:x} onto display {}", monitor as u32 + 1);
                        let _ = sampled.send((generation, None, Msg::Windows { list }));
                    }
                }
            }
            Msg::RequestKeyframe => sh.want_key.store(true, Ordering::Relaxed),
            Msg::Quality(q) => {
                let mut cur = sh.quality.lock().unwrap();
                if *cur != q {
                    log!("viewer wants the picture {q:?}");
                    *cur = q;
                    sh.quality_changed.store(true, Ordering::Release);
                }
            }
            Msg::SelectMonitor { index } => {
                #[cfg(windows)]
                let _ = inj_tx.send(InjectCmd::CancelTouch);
                #[cfg(target_os = "macos")]
                let _ = inj_tx.send(InjectCmd::ReleaseAll { display });
                if sh.target_window.swap(0, Ordering::AcqRel) != 0 {
                    sh.target_window_changed.store(true, Ordering::Release);
                }
                let private_main = shared_services && sh.monitors.requires_exact_output();
                let changed = if private_main && allow_privacy && !read_only {
                    let (sel, policy, peer) = (sh.clone(), privacy.clone(), peer_id.to_owned());
                    tokio::task::spawn_blocking(move || sel.monitors.switch_private_primary(index,
                        |old, m, bound| policy.move_primary(&peer, session_id, old, m, bound, false))).await?
                } else { select_monitor(sh, index) };
                if private_main {
                    if matches!(changed, Ok(true)) {
                        sh.notify_wake();
                        if let Some(c) = eligible_parent && let Some(msg) = privacy.popout_grant(peer_id, c) {
                            let _ = wtx.send(msg);
                        }
                    } else if let Err(e) = &changed {
                        let _ = wtx.send(Msg::VirtualDisplayError { message: format!("{e:#}") });
                    }
                }
                match changed {
                    // The capture loop reopens and sends the new list itself.
                    Ok(true) => {
                        #[cfg(target_os = "macos")]
                        sh.wake_win_watch();
                        log!("viewer picked display {}", index as u32 + 1);
                    }
                    r => {
                        if let Err(e) = r {
                            log!("{e:#}");
                        }
                        #[cfg(windows)]
                        let _ = wtx.send(crate::monitors::message(&sh.monitors));
                        #[cfg(target_os = "macos")]
                        if let Some((rev, msg)) = crate::monitors::ready_message(&sh.monitors, generation) {
                            let _ = sampled.send((generation, Some(rev), msg));
                        }
                    }
                }
            }
            // A Mac has no Ctrl+Alt+Del; its counterpart is Force Quit, ⌥⌘Esc
            // (Alt+Ctrl+Esc to the injector, which maps Ctrl to ⌘).
            #[cfg(target_os = "macos")]
            Msg::SendSas => {
                if !read_only {
                    for (scan, down) in [(0x38, true), (0x1D, true), (0x01, true), (0x01, false), (0x1D, false), (0x38, false)] {
                        let _ = inj_tx.send(InjectCmd::Key { display, scan, down });
                    }
                }
            }
            #[cfg(not(target_os = "macos"))]
            Msg::SendSas => {
                let r = tokio::task::spawn_blocking(crate::service::request_sas).await;
                let sent = matches!(r, Ok(Ok(())));
                log!("Ctrl+Alt+Del: {}", match r {
                    Ok(Ok(())) => "sent".to_string(),
                    Ok(Err(e)) => format!("{e:#}"),
                    Err(e) => format!("{e}"),
                });
                if !sent {
                    let _ = wtx.send(Msg::Hint { what: crate::proto::HINT_NO_SAS });
                }
            }
            Msg::Ping { t_us } => {
                let _ = wtx.send(Msg::Pong { t_us });
            }
            Msg::Probe { x, y } => {
                let _ = inj_tx.send(InjectCmd::Move { display, x, y });
                tokio::time::sleep(Duration::from_millis(50)).await;
                let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                let cur_display = *sh.display.lock().unwrap();
                if inj_tx.send(InjectCmd::Cursor { display: cur_display, reply: reply_tx }).is_ok()
                    && let Ok((cx, cy)) = reply_rx.await
                {
                    let _ = sampled.send((generation, None, Msg::ProbeReply { x: cx, y: cy }));
                }
            }
            Msg::ClipOffer { seq, .. } => {
                if let Some(c) = clip {
                    c.on_offer(seq);
                }
            }
            Msg::Audio(cfg) => {
                if let Some(host) = audio_host { host.configure(cfg); }
            }
            _ => {}
        }
    };
    drop(inj_tx);
    let _ = tokio::task::spawn_blocking(move || inj_thread.join()).await;
    // The viewer closing its window ends the stream; that is a normal exit.
    match result {
        Err(e) if format!("{e:#}").contains("closed") => Ok(()),
        r => r,
    }
}

#[cfg(test)]
mod tests {
    use super::{Msg, NoDisplayHints, SessionConn, host_message_allowed, replace_session};

    #[test]
    fn no_display_retries_once_after_either_recovery_check() {
        use super::{AtomicBool, Ordering};
        for during_placeholder in [false, true] {
            let no_display = AtomicBool::new(during_placeholder);
            let mut hints = NoDisplayHints::default();
            assert!(hints.reserve(true));
            assert!(!hints.reserve(false));
            if during_placeholder {
                assert!(!hints.discard_if_recovered(&no_display));
                no_display.store(false, Ordering::Release);
            }
            assert!(hints.discard_if_recovered(&no_display));
            no_display.store(true, Ordering::Release);
            assert!(hints.reserve(false));
            assert!(!hints.reserve(false));
            assert!(!hints.discard_if_recovered(&no_display));
            hints.finish(true);
            assert!(!hints.reserve(false));
        }
    }

    #[test]
    fn no_display_retry_depends_only_on_the_latest_queued_hint() {
        for older_written in [false, true] {
            for newer_written in [false, true] {
                let mut hints = NoDisplayHints::default();
                assert!(hints.reserve(true));
                assert!(hints.reserve(true)); // NO_DISPLAY -> NONE or RDP -> NO_DISPLAY
                hints.finish(older_written);
                assert!(!hints.reserve(false));
                hints.finish(newer_written);
                assert_eq!(hints.reserve(false), !newer_written);
                assert!(!hints.reserve(false));
            }
        }
    }

    #[test]
    fn view_only_blocks_input_and_maintenance_requires_host_grant() {
        for msg in [
            Msg::VirtualDisplayCreate { width: 1920, height: 1080, hz: 60, dpi_percent: 100, auto: false },
            Msg::VirtualDisplayClose { id: "a".into() },
            Msg::VirtualDisplayDriverInstall,
            Msg::SetMonitorDpi { monitor_id: "a".into(), dpi_percent: 125 },
            Msg::GamepadDriverInstall,
            Msg::SetPrivacyScreen { on: false },
        ] {
            for (ro, grant) in [(false, false), (true, false), (true, true), (false, true)] {
                assert_eq!(host_message_allowed(&msg, ro, grant), !ro && grant);
            }
        }
        assert!(host_message_allowed(&Msg::RequestKeyframe, true, false));
        assert!(!host_message_allowed(&Msg::SendSas, true, false));
        assert!(!host_message_allowed(&Msg::Key { scan: 1, down: true }, true, false));
        assert!(!host_message_allowed(&Msg::Probe { x: 1, y: 1 }, true, false));
    }
    use iroh::{EndpointId, SecretKey};

    #[cfg(windows)]
    #[test]
    fn issue11_headless_auto_privacy_never_precreates_an_auto_display() {
        use super::{DisplayKind, VdisplayHello, VdisplaySpec, headless_target};
        let mut hello = VdisplayHello {
            auto_spec: VdisplaySpec { width: 1920, ..Default::default() },
            saved_spec: VdisplaySpec { width: 2560, ..Default::default() },
            ..Default::default()
        };
        for (mode, expected) in [(0, None), (1, Some(hello.auto_spec)), (2, Some(hello.saved_spec)), (3, None)] {
            hello.auto_mode = mode;
            hello.auto_privacy = false;
            assert_eq!(headless_target(&hello, None), expected.map(|s| (DisplayKind::Auto, s)));
            hello.auto_privacy = true;
            assert_eq!(headless_target(&hello, None), None);
            assert_eq!(headless_target(&hello, Some(hello.saved_spec)), Some((DisplayKind::Temporary, hello.saved_spec)));
        }
    }

    #[cfg(windows)]
    #[test]
    fn issue11_rdp_exit_reopens_without_unpinning_the_private_target() {
        use super::{HINT_NO_DISPLAY, HINT_NONE, HINT_RDP, PipeShared, apply_hint_change};
        let sh = PipeShared::default();
        sh.monitors.protect("private".into(), false);
        apply_hint_change(&sh, HINT_NONE, HINT_RDP);
        assert!(!crate::monitors::switch_pending(&sh.monitors));
        apply_hint_change(&sh, HINT_RDP, HINT_NO_DISPLAY);
        assert!(crate::monitors::switch_pending(&sh.monitors));
        assert!(sh.monitors.requires_exact_output());
    }

    #[cfg(windows)]
    #[test]
    fn private_start_requires_exact_target_and_no_physical_output() {
        let monitor = |id: &str, is_virtual| crate::proto::MonitorDesc {
            id: id.into(), is_virtual, ..Default::default()
        };
        assert!(super::private_target_ready(Some("target"), &[monitor("other", true), monitor("target", true)]));
        assert!(!super::private_target_ready(Some("target"), &[]));
        assert!(!super::private_target_ready(None, &[monitor("other", true)]));
        assert!(!super::private_target_ready(Some("target"), &[monitor("other", true)]));
        assert!(!super::private_target_ready(Some("target"), &[monitor("target", true), monitor("physical", false)]));
    }

    /// A Mac's privacy screen covers its real displays and answers no target ("").
    #[cfg(not(windows))]
    #[test]
    fn mac_private_start_takes_any_real_display() {
        let monitor = |id: &str| crate::proto::MonitorDesc { id: id.into(), ..Default::default() };
        assert!(super::private_target_ready(Some(""), &[monitor("built-in"), monitor("external")]));
        assert!(super::private_target_ready(Some("external"), &[monitor("built-in"), monitor("external")]));
        assert!(!super::private_target_ready(Some(""), &[]));
        assert!(!super::private_target_ready(None, &[monitor("built-in")]));
    }

    #[derive(Clone, Debug, PartialEq)]
    struct Fake(EndpointId, u32);

    impl SessionConn for Fake {
        fn remote(&self) -> EndpointId {
            self.0
        }
    }

    #[test]
    fn reconnect_from_same_session_key_replaces_old_session() {
        let viewer = SecretKey::from_bytes(&[1; 32]).public();
        let other = SecretKey::from_bytes(&[2; 32]).public();
        let mut s = vec![Fake(viewer, 1), Fake(other, 2)];
        let old = replace_session(&mut s, &Fake(viewer, 3));
        assert_eq!(old, vec![Fake(viewer, 1)]);
        assert_eq!(s, vec![Fake(other, 2), Fake(viewer, 3)]);
        // Another window (its own key) leaves the rest alone.
        let third = SecretKey::from_bytes(&[3; 32]).public();
        assert!(replace_session(&mut s, &Fake(third, 4)).is_empty());
        assert_eq!(s.len(), 3);
    }

    #[test]
    fn clean_viewer_close_distinguishes_intentional_disconnect_from_drops() {
        use iroh::endpoint::{ApplicationClose, ConnectionError, VarInt};

        let app_close = |code: u32, reason: &'static [u8]| {
            ConnectionError::ApplicationClosed(ApplicationClose {
                error_code: VarInt::from_u32(code),
                reason: reason.into(),
            })
        };

        assert!(super::is_clean_viewer_close(Some(&app_close(0, b"bye"))));
        assert!(super::is_clean_viewer_close(Some(&app_close(0, b"viewer disconnected"))));
        assert!(super::is_clean_viewer_close(Some(&app_close(0, b"cancelled"))));
        assert!(!super::is_clean_viewer_close(Some(&app_close(0, b"route"))));
        assert!(!super::is_clean_viewer_close(Some(&app_close(0, b"retry"))));
        assert!(!super::is_clean_viewer_close(Some(&app_close(0, b"host silent"))));
        assert!(!super::is_clean_viewer_close(Some(&app_close(1, b"bye"))));
        assert!(!super::is_clean_viewer_close(Some(&ConnectionError::TimedOut)));
        assert!(!super::is_clean_viewer_close(Some(&ConnectionError::LocallyClosed)));
        assert!(!super::is_clean_viewer_close(None));

        assert_eq!(super::disconnect_grace_for(Some(&app_close(0, b"viewer disconnected"))), std::time::Duration::ZERO);
        assert_eq!(super::disconnect_grace_for(Some(&ConnectionError::TimedOut)), crate::privacy::TIMEOUT_RECONNECT_GRACE);
        assert_eq!(super::disconnect_grace_for(Some(&app_close(0, b"route"))), crate::privacy::RECONNECT_GRACE);
        assert_eq!(super::disconnect_grace_for(None), crate::privacy::RECONNECT_GRACE);
    }

    #[test]
    fn peer_lock_on_disconnect_survives_primary_closing_before_detached() {
        let mut peers = super::PeerSessions::new();
        peers.register(1, "peer-a".into(), true);
        peers.register(2, "peer-a".into(), false);
        peers.register(3, "peer-b".into(), true);
        peers.set_lock_on_disconnect("peer-a", true);

        // Primary session closes first while detached display session is still active.
        assert_eq!(peers.unregister(1, "peer-a"), None);
        // Detached session closes last and still triggers peer-a's lock-on-disconnect.
        assert_eq!(peers.unregister(2, "peer-a"), Some(true));
        // Unrelated peer-b was unaffected.
        assert_eq!(peers.unregister(3, "peer-b"), Some(false));

        // Subsequent session for peer-a starts clean without stale policy.
        peers.register(4, "peer-a".into(), true);
        assert_eq!(peers.unregister(4, "peer-a"), Some(false));

        // Explicitly disabling clears the pending lock.
        peers.register(5, "peer-a".into(), true);
        peers.set_lock_on_disconnect("peer-a", true);
        peers.set_lock_on_disconnect("peer-a", false);
        assert_eq!(peers.unregister(5, "peer-a"), Some(false));
    }
}
