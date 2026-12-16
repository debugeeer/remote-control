//! What the lobby window works with: the node (in this process, or in the
//! service's helper over a pipe), the latest snapshot of it, and the session
//! windows this computer opened. The window only draws `Snap` and calls the
//! methods here.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{BufRead, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow};
use iroh::{EndpointId, SecretKey};

use crate::{files::api::{FileTransferHandle, FileUiEvent, TransferState}, host::HostArgs, install, log, net::{self, PathKind}, node};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snap {
    pub me: String,
    /// The node runs in the service's helper.
    pub service: bool,
    /// Local hardware form factor (`rc_proto::proto::FORM_*`).
    pub form: u8,
    pub name: String,
    /// The name set in the settings (empty: the computer name).
    pub set_name: String,
    pub public: bool,
    pub lan: bool,
    /// The service's options.
    pub boot: bool,
    pub lock: bool,
    pub awake: bool,
    pub language: crate::i18n::LangPref,
    pub theme: crate::theme::ThemePref,
    pub theme_axes: crate::theme::ThemeAxes,
    /// 只被控: no way of controlling other devices in the window.
    pub host_only: bool,
    /// User dismissed the lobby banner suggesting enabling Windows transparency effects.
    pub hide_trans_tip: bool,
    /// Show fleet management & batch deployment UI (enabled via `remote-control set fleet on`).
    pub fleet_mode: bool,
    pub file_save_dir: String,
    pub files_active: bool,
    pub files_supported: bool,
    /// Own relays, tried in turn.
    pub relays: Vec<Relay>,
    pub hosting: Option<String>,
    pub asking: Option<String>,
    pub notice: Option<(String, String)>,
    pub suggest: Option<String>,
    pub codes: Vec<Code>,
    pub batch: Option<BatchSnap>,
    pub devs: Vec<Dev>,
    pub vdisplay_recovery: bool,
    pub vdriver: Option<VDriverSnap>,
    pub vdisplays: Vec<VDispSnap>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchSnap {
    pub enrolled: usize,
    pub max_devices: usize,
    pub remaining_secs: u64,
    pub usable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VDriverSnap {
    /// "not_installed", "installing", "installed", or "failed".
    pub status: String,
    pub last_width: u16,
    pub last_height: u16,
    pub last_hz: u16,
    pub error: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VDispSnap {
    pub slot: u8,
    pub id: String,
    pub device_name: String,
    pub width: u16,
    pub height: u16,
    pub hz: u16,
    pub dpi_percent: u16,
    /// "persistent", "temporary", or "auto".
    pub kind: String,
    /// "local" or "remote".
    pub source_kind: String,
    pub source_name: String,
    pub expires_in_secs: Option<u64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Relay {
    pub url: String,
    /// "home" (the primary, answering), "pdown" (the primary, not answering),
    /// "on" / "down" (another relay answering or not), "fail" (guest list) or "wait".
    pub state: String,
    /// With "pdown": the relay carrying the data meanwhile.
    pub via: String,
    /// The round trip of the node's last probe, if it answered.
    pub rtt_ms: Option<u32>,
}

/// How a message to the user feels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Ok,
    Info,
    Warn,
    Err,
}

#[derive(Clone, Debug)]
pub struct Note {
    pub tone: Tone,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Code {
    pub token: String,
    pub age_s: u64,
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Status {
    Checking,
    Online { rtt_ms: f64, path: PathKind },
    Offline,
    Unreachable,
    Refused(u8),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Dev {
    pub id: EndpointId,
    pub listed: bool,
    pub auto: bool,
    /// Met this run: "lan", "code" or "-".
    pub met: String,
    pub status: Status,
    pub on_lan: bool,
    pub name: String,
    pub ask: Ask,
    pub phone: bool,
    pub platform: u8,
    pub form: u8,
    /// App version reported by the peer in MeetHi/MeetWelcome (empty for older peers).
    pub version: String,
}

impl Dev {
    // The controller's local auto-accept flag describes the opposite direction.
    pub fn can_remote_update(&self) -> bool {
        self.listed && !self.phone && self.platform == rc_proto::proto::PLATFORM_WINDOWS
    }

    /// Online sends now, offline queues only for My Devices. None disables submission.
    pub(super) fn send_online(&self) -> Option<bool> {
        let online = matches!(self.status, Status::Online { .. });
        (online || self.listed && self.auto).then_some(online)
    }
}

/// A request to remember each other, while it waits for an answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ask {
    None,
    /// This computer asked.
    Out,
    /// The other side asked.
    In,
}

/// Built with `--features preview`: see `Cargo.toml`.
pub const PREVIEW: bool = cfg!(feature = "preview");

/// The preview's made-up devices, one of each kind the list draws.
fn preview_snap() -> String {
    let id = |n: u8| SecretKey::from_bytes(&[n; 32]).public();
    let mut t = format!("me\t{}\t0\t{}\n", id(9), crate::discovery::local_device_form());
    t.push_str("settings\t主力机\t主力机\t1\t1\t0\t0\t0\tzh\t0\tauto\n");
    t.push_str("relay\thttps://relay-a.example.com\thome\t\t23\n");
    t.push_str("relay\thttps://relay-b.example.com\ton\t\t41\n");
    // (n, listed, auto, status, rtt, path, on_lan, name, ask, phone, form)
    let devs = [
        (1, "1", "1", "online", "9.0", "1", "0", "笔记本", "-", "0", "2"),
        (2, "1", "1", "online", "12.0", "1", "0", "我的手机", "-", "1", "3"),
        (3, "1", "1", "online", "4.0", "1", "0", "无头服务器", "-", "0", "1"),
        (4, "1", "0", "online", "3.0", "1", "0", "台式机", "-", "0", "1"),
        (5, "1", "0", "unreachable", "0", "0", "0", "公司电脑", "-", "0", "1"),
        (6, "0", "0", "online", "1.0", "1", "1", "书房笔记本", "in", "0", "2"),
    ];
    // `RC_PREVIEW_EMPTY=1`: no devices (the empty page); `RC_PREVIEW_STATES=1`:
    // more of what a card can show (see `Backend::start`).
    if std::env::var_os("RC_PREVIEW_EMPTY").is_some() {
        return t;
    }
    for (n, listed, auto, st, rtt, path, lan, name, ask, phone, form) in devs {
        t.push_str(&format!("dev\t{}\t{listed}\t{auto}\tlan\t{st}\t{rtt}\t{path}\t{lan}\t{name}\t{ask}\t{phone}\t{form}\n", id(n)));
    }
    if std::env::var_os("RC_PREVIEW_STATES").is_some() {
        t.push_str(&format!("dev\t{}\t0\t0\tlan\tonline\t2.0\t1\t1\t会议室电脑\t-\t0\t1\n", id(7)));
        t.push_str(&format!("dev\t{}\t1\t0\tlan\toffline\t0\t0\t0\t旧笔记本\t-\t0\t2\n", id(8)));
        t.push_str("asking\t台式机\n");
        let (tok_a, txt_a) = preview_make_code([0xA1; 8]);
        let (tok_b, txt_b) = preview_make_code([0xB2; 8]);
        t.push_str(&format!("code\t{tok_a}\t40\t{txt_a}\n"));
        t.push_str(&format!("code\t{tok_b}\t900\t{txt_b}\n"));
    }
    t
}

/// Builds a structurally valid `rc1...` connection code for preview builds.
fn preview_make_code(token: [u8; 8]) -> (String, String) {
    let device = SecretKey::from_bytes(&[9; 32]).public();
    let code = rc_ident::conn_code::ConnCode {
        device,
        token,
        find: rc_ident::conn_code::Find::Public(0),
        addrs: vec!["192.168.1.42:51420".parse().unwrap()],
    };
    let mut tok_hex = String::with_capacity(16);
    for b in token {
        use std::fmt::Write;
        let _ = write!(&mut tok_hex, "{b:02x}");
    }
    (tok_hex, code.encode())
}

fn parse_snap(text: &str) -> (Snap, bool, bool, bool) {
    let mut s = Snap::default();
    let mut has_lang = false;
    let mut has_theme = false;
    let mut has_axes = false;
    for line in text.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        let g = |i: usize| f.get(i).copied().unwrap_or("").to_string();
        match f[0] {
            "me" => {
                s.me = g(1);
                s.service = g(2) == "1";
                s.form = g(3).parse().unwrap_or(0);
            }
            "settings" => {
                s.name = g(1);
                s.set_name = g(2);
                let on = |i: usize| g(i) == "1";
                (s.public, s.lan) = (on(3), on(4));
                (s.boot, s.lock, s.awake) = (on(5), on(6), on(7));
                let lang_field = g(8);
                if !lang_field.is_empty() {
                    s.language = crate::i18n::LangPref::parse(&lang_field);
                    has_lang = true;
                }
                s.host_only = on(9);
                let theme_field = g(10);
                if !theme_field.is_empty() {
                    s.theme = crate::theme::ThemePref::parse(&theme_field);
                    has_theme = true;
                }
                s.hide_trans_tip = on(11);
                let axes_field = g(12);
                if let Some(a) = crate::theme::ThemeAxes::parse(&axes_field) {
                    s.theme_axes = a;
                    has_axes = true;
                }
                s.fleet_mode = on(13);
                s.file_save_dir = g(14);
            }
            "relay" => s.relays.push(Relay { url: g(1), state: g(2), via: g(3), rtt_ms: g(4).parse().ok() }),
            "files-active" => s.files_active = true,
            "files-supported" => s.files_supported = true,
            "hosting" => s.hosting = Some(g(2)),
            "asking" => s.asking = Some(g(1)),
            "notice" => s.notice = Some((g(1), g(2))),
            "suggest" => s.suggest = Some(g(1)),
            "code" => s.codes.push(Code { token: g(1), age_s: g(2).parse().unwrap_or(0), text: g(3) }),
            "batch" => {
                s.batch = Some(BatchSnap {
                    enrolled: g(1).parse().unwrap_or(0),
                    max_devices: g(2).parse().unwrap_or(0),
                    remaining_secs: g(3).parse().unwrap_or(0),
                    usable: g(4) == "1",
                });
            }
            "dev" => {
                let Ok(id) = g(1).parse() else { continue };
                let st = g(5);
                let status = match st.as_str() {
                    "online" => Status::Online {
                        rtt_ms: g(6).parse().unwrap_or(0.0),
                        path: PathKind::from_code(g(7).parse().unwrap_or(0)),
                    },
                    "offline" => Status::Offline,
                    "unreachable" => Status::Unreachable,
                    s if s.starts_with("refused:") => Status::Refused(s[8..].parse().unwrap_or(1)),
                    _ => Status::Checking,
                };
                s.devs.push(Dev {
                    id,
                    listed: g(2) == "1",
                    auto: g(3) == "1",
                    met: g(4),
                    status,
                    on_lan: g(8) == "1",
                    name: g(9),
                    ask: match g(10).as_str() {
                        "out" => Ask::Out,
                        "in" => Ask::In,
                        _ => Ask::None,
                    },
                    phone: g(11) == "1",
                    form: g(12).parse().unwrap_or(0),
                    version: g(13),
                    platform: g(14).parse().unwrap_or(rc_proto::proto::PLATFORM_PC),
                });
            }
            "vdisplay-recovery" => s.vdisplay_recovery = true,
            "vdriver" => {
                s.vdriver = Some(VDriverSnap {
                    status: g(1),
                    last_width: g(2).parse().unwrap_or(crate::vdisplay::DEFAULT_WIDTH),
                    last_height: g(3).parse().unwrap_or(crate::vdisplay::DEFAULT_HEIGHT),
                    last_hz: g(4).parse().unwrap_or(crate::vdisplay::DEFAULT_HZ),
                    error: g(5),
                });
            }
            "vdisp" => {
                let Ok(slot) = g(1).parse::<u8>() else { continue };
                s.vdisplays.push(VDispSnap {
                    slot,
                    id: g(2),
                    device_name: g(3),
                    width: g(4).parse().unwrap_or(0),
                    height: g(5).parse().unwrap_or(0),
                    hz: g(6).parse().unwrap_or(60),
                    dpi_percent: g(7).parse().unwrap_or(100),
                    kind: g(8),
                    source_kind: g(9),
                    source_name: g(10),
                    expires_in_secs: f.get(11).and_then(|v| v.parse::<u64>().ok()),
                });
            }
            _ => {}
        }
    }
    (s, has_lang, has_theme, has_axes)
}

#[allow(dead_code)]
fn parse(text: &str) -> Snap {
    parse_snap(text).0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionState {
    Connecting,
    /// The other side's user is asked.
    Waiting,
    Connected,
    /// Only a public relay left: the picture is paused.
    Paused,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionInfo {
    pub state: SessionState,
    pub since: Instant,
}

struct SessionEntry {
    name: String,
    state: SessionState,
    since: Instant,
    child_pid: Option<u32>,
    cancelled: bool,
}

/// A deletion that waits for its toast to go (or for the window/app to close).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Undoable {
    Relay(String),
}

enum Mode {
    Local(node::Node, FileTransferHandle),
    /// The service's helper runs the node.
    Remote(FileTransferHandle),
    /// Neither (between the two, or the local node failed to start).
    Off,
}

fn queue_file_event(events: &mut Vec<FileUiEvent>, mut event: FileUiEvent) {
    if let FileUiEvent::Jobs { peer, jobs } = &mut event
        && let Some(index) = events.iter().position(|e| matches!(e, FileUiEvent::Jobs { peer: p, .. } if p == peer))
        && let FileUiEvent::Jobs { jobs: older, .. } = events.remove(index)
    {
        // A completed job disappears from the next snapshot; keep it until the UI reads it.
        for complete in older.into_iter().filter(|job| matches!(job.state, TransferState::Complete)) {
            if let Some(next) = jobs.iter_mut().find(|job| job.id == complete.id) {
                *next = complete;
            } else {
                jobs.push(complete);
            }
        }
    }
    events.push(event);
}

struct Sh {
    key: PathBuf,
    lan: bool,
    /// The node always runs here, never the service's (tests).
    own_node: bool,
    view_args: Vec<String>,
    rt: tokio::runtime::Runtime,
    mode: Mutex<Mode>,
    file_events: Mutex<Vec<FileUiEvent>>,
    file_task_peers: Mutex<BTreeSet<EndpointId>>,
    snap: Mutex<Snap>,
    /// Bumped before mutations and explicit refreshes so older in-flight polls
    /// never overwrite fresher snapshots.
    snap_gen: AtomicU64,
    /// Why there is no snapshot now.
    trouble: Mutex<Option<String>>,
    repaint: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    sessions: Mutex<BTreeMap<EndpointId, SessionEntry>>,
    /// Installing or removing the service.
    busy: Mutex<Option<String>>,
    /// Creating, closing or installing virtual display / driver.
    vdisplay_busy: AtomicBool,
    vdisplay_recover_failed: AtomicBool,
    /// The lobby's own messages (sessions, install), not yet shown.
    notes: Mutex<Vec<Note>>,
    job: Mutex<Option<Job>>,
    undoables: Mutex<Vec<(u64, Undoable)>>,
    /// Cached SCM status so UI frames never block on SCM RPCs.
    service_installed: AtomicBool,
    service_other: AtomicBool,
    service_missing: AtomicBool,
    retired: AtomicBool,
    /// Whether the window shows (not only the tray icon).
    visible: AtomicBool,
    /// Counts the window's showings: the node takes a window shown again as
    /// a lobby opened again (`window_id`).
    shown: AtomicU32,
}

/// A request that waits for the network (the own relay), run on a thread.
#[derive(Clone, Debug)]
pub struct Job {
    /// The request's first field.
    pub what: String,
    /// `None` while it runs.
    pub answer: Option<Result<String, String>>,
}

#[derive(Clone)]
pub struct Backend {
    sh: Arc<Sh>,
}

fn parse_node_reply(answer: &str) -> Result<String> {
    // Admin replies use a newline before the payload, which can contain tabs.
    if let Some(payload) = answer.strip_prefix("ok\n") {
        return Ok(payload.to_string());
    }
    match answer.split_once('\t') {
        Some(("ok", rest)) => Ok(rest.to_string()),
        Some(("err", e)) => Err(anyhow!("{e}")),
        _ if answer == "ok" => Ok(String::new()),
        _ => Err(anyhow!("bad answer: {answer}")),
    }
}

#[cfg(test)]
mod admin_reply_tests {
    use super::*;

    #[test]
    fn remote_update_service_reply_preserves_tabbed_and_multiline_payload() {
        for (wire, expected) in [
            ("ok\nupdating\t1.2.9", "updating\t1.2.9"),
            ("ok\nup_to_date\t1.2.9", "up_to_date\t1.2.9"),
            ("ok\nunknown\tstream closed", "unknown\tstream closed"),
            ("ok\nversion=1.2.9\nservice=1\n", "version=1.2.9\nservice=1\n"),
            ("ok\tlegacy", "legacy"),
            ("ok", ""),
        ] {
            assert_eq!(parse_node_reply(wire).unwrap(), expected);
        }
        assert_eq!(parse_node_reply("err\tdenied\n").unwrap_err().to_string(), "denied\n");
        assert!(parse_node_reply("bad\nupdating\t1.2.9").is_err());
    }
}

impl Sh {
    fn changed(&self) {
        if let Some(f) = self.repaint.lock().unwrap().as_ref() {
            f();
        }
    }

    fn note(&self, tone: Tone, text: impl Into<String>) {
        let text = text.into();
        log!("lobby: {text}");
        self.notes.lock().unwrap().push(Note { tone, text });
        self.changed();
    }

    /// One request to the node; the answer's text, or the node's error.
    fn request(&self, line: &str) -> Result<String> {
        // The node may wait for the network (the own relay): not under the lock.
        let local = match &*self.mode.lock().unwrap() {
            Mode::Local(n, _) => Some(n.clone()),
            Mode::Remote(_) => None,
            Mode::Off => return Err(anyhow!("{}", crate::i18n::tr("正在启动", "Starting up"))),
        };
        let answer = match local {
            Some(n) => n.request(line),
            None => {
                let seconds = if line == "vdisplay-recover" || line.starts_with("vdisplay-recover\t") || line.starts_with("vdisplay-close\t") { 30 } else { 1 };
                crate::pipe::call(node::PIPE, line, Duration::from_secs(seconds))?
            }
        };
        parse_node_reply(&answer)
    }

    fn file_transfer(&self) -> Option<FileTransferHandle> {
        let snap = self.snap.lock().unwrap();
        if snap.host_only { return None; }
        let supported = snap.files_supported;
        drop(snap);
        match &*self.mode.lock().unwrap() {
            Mode::Local(_, handle) => Some(handle.clone()),
            Mode::Remote(handle) if supported => Some(handle.clone()),
            _ => None,
        }
    }

    fn start_local(self: &Arc<Self>) {
        let host = HostArgs::defaults();
        let mut opts = host.node_options(false);
        opts.key = self.key.clone();
        opts.lan = self.lan;
        match self.rt.block_on(node::Node::start(opts)) {
            Ok(n) => {
                log!("lobby: node running here");
                let lobby = Arc::downgrade(self);
                let files = n.file_worker(move |event| {
                    if let Some(sh) = lobby.upgrade() { sh.file_event(event); }
                });
                *self.mode.lock().unwrap() = Mode::Local(n, files);
                *self.trouble.lock().unwrap() = None;
            }
            Err(e) => {
                log!("lobby: node: {e:#}");
                *self.trouble.lock().unwrap() = Some(format!("{e:#}"));
            }
        }
    }

    fn file_event(&self, event: FileUiEvent) {
        let mut events = self.file_events.lock().unwrap();
        if let FileUiEvent::Jobs { peer, jobs } = &event {
            let mut peers = self.file_task_peers.lock().unwrap();
            if jobs.iter().any(|job| matches!(job.state, TransferState::Queued | TransferState::Running | TransferState::Interrupted)) {
                peers.insert(*peer);
            } else {
                peers.remove(peer);
            }
        }
        let notify = matches!(event, FileUiEvent::Text { .. });
        queue_file_event(&mut events, event);
        drop(events);
        if notify { super::tray::notify_text(); }
        self.changed();
    }

    fn start_remote(self: &Arc<Self>) {
        let (handle, rx) = FileTransferHandle::channel();
        let events = Arc::downgrade(self);
        let dial = events.clone();
        self.rt.spawn(crate::files::client::run(
            rx,
            move |event| {
                if let Some(sh) = events.upgrade() { sh.file_event(event); }
            },
            move |peer| {
                let dial = dial.clone();
                async move {
                    let sh = dial.upgrade().context("lobby closed")?;
                    sh.dial_service_files(peer).await
                }
            },
            crate::files::client::service_policy,
        ));
        *self.mode.lock().unwrap() = Mode::Remote(handle);
    }

    async fn dial_service_files(self: Arc<Self>, peer: EndpointId) -> Result<crate::files::client::FileLink> {
        // Reuse the same signed identity as a lobby-launched viewer without giving the
        // service any local pathname or reading its long-lived device key.
        let secret = SecretKey::generate();
        let session = secret.public();
        let (plan, proof) = tokio::task::spawn_blocking(move || {
            anyhow::ensure!(
                self.file_transfer().is_some() && matches!(*self.mode.lock().unwrap(), Mode::Remote(_)),
                "file transfer is not available in this lobby"
            );
            let plan = self.request(&format!("dial\t{peer}"))?;
            let proof = self.request(&format!("proof\t{session}"))?;
            anyhow::ensure!(!proof.is_empty(), "missing service device proof");
            Ok::<_, anyhow::Error>((plan, proof))
        }).await??;
        let mut f = plan.split('\t');
        let addrs: Vec<_> = f.next().unwrap_or("").split(',').filter_map(|s| s.parse().ok()).collect();
        let mut via: Vec<_> = f.next().unwrap_or("").split(',').filter_map(|s| s.parse().ok()).collect();
        let own: Vec<_> = f.next().unwrap_or("").split(',').filter_map(|s| s.parse().ok()).collect();
        let public = f.next() == Some("1");
        if via.is_empty() {
            via = own.clone();
            if public && via.is_empty() { via.extend(net::public_relays()); }
        }
        let relays = net::Relays { own: own.clone(), public, theirs: via.clone(), token: Some(proof.clone()), keep: false };
        let endpoint = net::endpoint(secret, &relays, true).await?;
        let result = net::connect_with_fallback(
            &endpoint, peer, &addrs, &via, &[], rc_proto::files::FILES_ALPN, Duration::from_secs(15), || None,
        ).await;
        let conn = match result.result {
            net::DialResult::Connected(conn) => conn,
            net::DialResult::Failed(e) => return Err(e.into()),
            _ => anyhow::bail!("could not reach the file peer"),
        };
        Ok(crate::files::client::FileLink::delegated(conn, endpoint, proof))
    }

    fn stop_local(&self) {
        let old = std::mem::replace(&mut *self.mode.lock().unwrap(), Mode::Off);
        if let Mode::Local(n, _) = old {
            self.rt.block_on(n.stop());
        }
    }

    fn stop_local_handoff(&self) {
        let old = std::mem::replace(&mut *self.mode.lock().unwrap(), Mode::Off);
        if let Mode::Local(n, _) = old {
            self.rt.block_on(n.stop_for_handoff());
        }
    }

    /// What the node knows this window by (`snapshot`, `lobby-closed`): the
    /// process and the showing.
    fn window_id(&self) -> String {
        format!("{}-{}", std::process::id(), self.shown.load(Ordering::SeqCst))
    }

    fn snapshot_query(&self) -> String {
        let verb = if self.visible.load(Ordering::SeqCst) { "snapshot" } else { "peek" };
        format!("{verb}\t{}\tfile-text", self.window_id())
    }

    fn refresh_service_cache(&self) -> bool {
        let state = install::service_running();
        let installed = state.is_some();
        let running = state == Some(true);
        let svc_exe = installed.then(install::service_exe).flatten();
        let me = install::live_exe().ok();
        let other = match (&me, &svc_exe) {
            (Some(me), Some(theirs)) => !install::same_file(me, theirs),
            _ => false,
        };
        let missing = svc_exe.as_ref().is_some_and(|p| !p.exists());
        #[cfg(windows)]
        let retired = me.as_deref().is_some_and(install::retired_image);
        #[cfg(not(windows))]
        let retired = false;
        let prev_retired = self.retired.swap(retired, Ordering::SeqCst);
        let prev_installed = self.service_installed.swap(installed, Ordering::SeqCst);
        let prev_other = self.service_other.swap(other, Ordering::SeqCst);
        let prev_missing = self.service_missing.swap(missing, Ordering::SeqCst);
        if prev_installed != installed || prev_other != other || prev_missing != missing || prev_retired != retired {
            self.changed();
        }
        running
    }

    /// While the service runs this exe, the lobby starts hidden at logon if
    /// the service starts with Windows (开机自动在线); otherwise not. On the
    /// Mac the lobby is the host: it starts at login as the setting says
    /// (once the node's settings are known), from where it is now.
    fn sync_autostart(&self, last: &mut Option<(bool, PathBuf)>) {
        let Ok(me) = install::live_exe() else { return };
        #[cfg(target_os = "macos")]
        let want = {
            let s = self.snap.lock().unwrap();
            if s.me.is_empty() || PREVIEW {
                return;
            }
            s.boot
        };
        #[cfg(not(target_os = "macos"))]
        let want = match install::service_exe() {
            Some(exe) if install::same_file(&me, &exe) => self.snap.lock().unwrap().boot,
            Some(_) => return,
            None => false,
        };
        if last.as_ref().is_none_or(|(w, p)| *w != want || p != &me) {
            match install::set_autostart(&me, want) {
                Ok(()) => *last = Some((want, me)),
                Err(e) => log!("lobby: start at logon: {e:#}"),
            }
        }
    }

    /// Keeps the mode in line with the service (also when it is installed or
    /// removed from the command line) and the snapshot fresh.
    fn poll(self: &Arc<Self>) {
        let mut next_files = Instant::now();
        let mut files_shown = self.shown.load(Ordering::SeqCst);
        let mut last_mode_check = Instant::now() - Duration::from_secs(10);
        let mut remote_failing: Option<Instant> = None;
        let (mut last_autostart_check, mut autostart) = (Instant::now() - Duration::from_secs(60), None);
        loop {
            if last_autostart_check.elapsed() >= Duration::from_secs(5) && self.busy.lock().unwrap().is_none() {
                last_autostart_check = Instant::now();
                self.sync_autostart(&mut autostart);
            }
            if last_mode_check.elapsed() >= Duration::from_secs(1) {
                last_mode_check = Instant::now();
                let running = self.refresh_service_cache() && !self.own_node;
                // A renamed lobby must not start a second node while the service restarts.
                let busy = self.busy.lock().unwrap().is_some() || self.retired.load(Ordering::SeqCst);
                let mode = match &*self.mode.lock().unwrap() {
                    Mode::Local(..) => 0,
                    Mode::Remote(_) => 1,
                    Mode::Off => 2,
                };
                match (running, mode) {
                    (true, 0) => {
                        log!("lobby: the service runs now: it takes over");
                        self.stop_local_handoff();
                        self.start_remote();
                    }
                    (true, 2) => self.start_remote(),
                    (false, 1) if !busy => {
                        // Give a restarting service a moment.
                        if remote_failing.is_some_and(|t| t.elapsed() > Duration::from_secs(3)) {
                            log!("lobby: the service is gone: going online here");
                            *self.mode.lock().unwrap() = Mode::Off;
                            self.start_local();
                        }
                    }
                    (false, 2) if !busy => self.start_local(),
                    _ => {}
                }
            }
            // Hidden in the tray, the window does not count as open (`node::lobby_open`).
            let ask = self.snapshot_query();
            let seq = self.snap_gen.load(Ordering::SeqCst);
            match self.request(&ask) {
                Ok(text) => {
                    remote_failing = None;
                    *self.trouble.lock().unwrap() = None;
                    if text.lines().any(|line| line == "file-text")
                        && !self.file_events.lock().unwrap().iter().any(|e| matches!(e, FileUiEvent::Text { .. }))
                    {
                        match self.request("file-text").and_then(|s| Ok(serde_json::from_str::<Option<(String, String)>>(&s)?)) {
                            Ok(Some((from, text))) => self.file_event(FileUiEvent::Text { from, text }),
                            Ok(None) => {}
                            Err(e) => log!("lobby: receive text: {e}"),
                        }
                    }
                    let (s, has_lang, has_theme, has_axes) = parse_snap(&text);
                    let shown = self.shown.load(Ordering::SeqCst);
                    if self.visible.load(Ordering::SeqCst)
                        && (shown != files_shown || Instant::now() >= next_files)
                        && !s.host_only
                        && let Some(files) = self.file_transfer()
                    {
                        files_shown = shown;
                        next_files = Instant::now() + Duration::from_secs(5);
                        let task_peers = self.file_task_peers.lock().unwrap();
                        for d in s.devs.iter().filter(|d| {
                            matches!(d.status, Status::Online { .. }) || d.listed && d.auto || task_peers.contains(&d.id)
                        }) {
                            if let Err(e) = files.request(crate::files::api::FileCommand::Refresh { peer: d.id }) {
                                log!("lobby: refresh file transfers: {e}");
                                break;
                            }
                        }
                    }
                    let mut cur = self.snap.lock().unwrap();
                    if self.snap_gen.load(Ordering::SeqCst) == seq {
                        if has_lang {
                            crate::i18n::set_pref(s.language);
                        }
                        if has_theme && crate::theme::set_pref(s.theme) {
                            super::host::refresh_frame();
                        }
                        if has_axes {
                            crate::theme::set_axes(s.theme_axes);
                        }
                        if *cur != s {
                            // This edge is a transfer session, not proof that a file was saved.
                            #[cfg(target_os = "macos")]
                            let transfer_started = !cur.files_active && s.files_active
                                && !text.lines().any(|line| line == "file-text");
                            *cur = s;
                            drop(cur);
                            #[cfg(target_os = "macos")]
                            if transfer_started { super::tray::notify_transfer(); }
                            self.changed();
                        }
                    }
                }
                Err(e) => {
                    let first = remote_failing.is_none();
                    remote_failing.get_or_insert_with(Instant::now);
                    if first {
                        log!("lobby: snapshot: {e:#}");
                    }
                    let is_remote = matches!(*self.mode.lock().unwrap(), Mode::Remote(_));
                    if is_remote {
                        *self.trouble.lock().unwrap() = Some(
                            crate::i18n::tr("正在连接后台服务…", "Connecting to background service…").into(),
                        );
                        self.changed();
                    }
                }
            }
            // Hidden in the tray, nothing shows the snapshot (`set_visible`
            // refreshes it when the window shows): look once a second.
            let visible = self.visible.load(Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(if visible { 250 } else { 1000 }));
        }
    }
}

impl Backend {
    pub fn start(key: PathBuf, view_args: Vec<String>, lan: bool, visible: bool, own_node: bool) -> Result<Backend> {
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
        let sh = Arc::new(Sh {
            key,
            lan,
            own_node,
            view_args,
            rt,
            mode: Mutex::new(Mode::Off),
            file_events: Mutex::default(),
            file_task_peers: Mutex::default(),
            snap: Mutex::default(),
            snap_gen: AtomicU64::new(0),
            trouble: Mutex::new(Some(crate::i18n::tr("正在启动…", "Starting up…").into())),
            repaint: Mutex::default(),
            sessions: Mutex::default(),
            busy: Mutex::default(),
            vdisplay_busy: AtomicBool::new(false),
            vdisplay_recover_failed: AtomicBool::new(false),
            notes: Mutex::default(),
            job: Mutex::default(),
            undoables: Mutex::default(),
            service_installed: AtomicBool::new(false),
            service_other: AtomicBool::new(false),
            service_missing: AtomicBool::new(false),
            retired: AtomicBool::new(false),
            visible: visible.into(),
            shown: Default::default(),
        });
        if PREVIEW {
            *sh.trouble.lock().unwrap() = None;
            let mut snap = parse_snap(&preview_snap()).0;
            snap.theme = crate::theme::pref();
            *sh.snap.lock().unwrap() = snap;
            if std::env::var_os("RC_PREVIEW_STATES").is_some() {
                // 笔记本 controlled, 台式机 waiting for its user; 无头服务器
                // controlled, dropping into a reconnect after 3 s.
                let id = |n: u8| SecretKey::from_bytes(&[n; 32]).public();
                let entry = |name: &str, state| SessionEntry { name: name.into(), state, since: Instant::now(), child_pid: None, cancelled: false };
                let mut s = sh.sessions.lock().unwrap();
                s.insert(id(1), entry("笔记本", SessionState::Connected));
                s.insert(id(3), entry("无头服务器", SessionState::Connected));
                s.insert(id(4), entry("台式机", SessionState::Waiting));
                drop(s);
                let s2 = sh.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(3));
                    if let Some(e) = s2.sessions.lock().unwrap().get_mut(&id(3)) {
                        e.state = SessionState::Connecting;
                    }
                    s2.changed();
                });
            }
            log!("lobby: preview: made-up devices, no node, no service");
            return Ok(Backend { sh });
        }
        if !own_node && service_up() {
            log!("lobby: the service runs: talking to it");
            sh.start_remote();
        } else {
            sh.start_local();
        }
        sh.refresh_service_cache();
        let s2 = sh.clone();
        std::thread::Builder::new().name("lobby-poll".into()).spawn(move || s2.poll())?;
        // `remote-control ctl` reaches the node in this process here.
        if own_node {
            return Ok(Backend { sh });
        }
        let s3 = sh.clone();
        let pipe = format!(r"\\.\pipe\remote-control-node-s{}", my_session());
        std::thread::Builder::new().name("lobby-pipe".into()).spawn(move || {
            let b = Backend { sh: s3 };
            let r = crate::pipe::serve(&pipe, crate::pipe::Access::Owner, move |req| {
                // `control <id>`: what the row's button does (for tests).
                if let Some(id) = req.strip_prefix("control\t").and_then(|i| i.trim().parse::<EndpointId>().ok()) {
                    let name = b.snap().devs.iter().find(|d| d.id == id).map_or(String::new(), |d| d.name.clone());
                    b.control(id, &name);
                    return "ok\t".into();
                }
                match b.sh.request(req) {
                    Ok(t) => format!("ok\t{t}"),
                    Err(e) => format!("err\t{e:#}"),
                }
            });
            log!("lobby pipe: {r:?}");
        })?;
        Ok(Backend { sh })
    }

    pub fn on_change(&self, f: impl Fn() + Send + Sync + 'static) {
        *self.sh.repaint.lock().unwrap() = Some(Box::new(f));
    }

    /// The preview's answer to anything that would act on the computer.
    pub fn preview_only(&self) {
        self.sh.note(Tone::Info, crate::i18n::tr("预览版不执行这个操作", "The preview does not do this"));
    }

    /// The preview's stand-in for a device asking to control this computer:
    /// the lobby's banner and the real confirmation popup, its answer only
    /// shown as a note. Again while it is open: the popup pulses.
    #[cfg(feature = "preview")]
    pub fn preview_incoming(&self, name: &str) {
        if self.sh.snap.lock().unwrap().asking.is_some() {
            crate::consent::peek();
            return;
        }
        self.sh.snap.lock().unwrap().asking = Some(name.to_string());
        self.sh.changed();
        let asking = crate::consent::ask(name, crate::consent::Kind::Trusted, Duration::from_secs(30));
        let sh = self.sh.clone();
        let _ = std::thread::Builder::new().name("preview-ask".into()).spawn(move || {
            let answer = asking.rx.blocking_recv().unwrap_or(crate::consent::Answer::Cancelled);
            sh.snap.lock().unwrap().asking = None;
            sh.note(Tone::Info, format!("{}: {answer:?}", crate::i18n::tr("预览：弹窗的回答", "Preview: the popup said")));
        });
    }

    /// Toggles the real host "being controlled" floating dark-glass capsule in preview builds.
    #[cfg(feature = "preview")]
    pub fn preview_ctlbar(&self, name: &str) {
        static BAR: Mutex<Option<crate::ctlbar::Bar>> = Mutex::new(None);
        let mut slot = BAR.lock().unwrap();
        if slot.take().is_some() {
            self.sh.snap.lock().unwrap().hosting = None;
            self.sh.changed();
            return;
        }
        self.sh.snap.lock().unwrap().hosting = Some(name.to_string());
        self.sh.changed();
        let sh = self.sh.clone();
        *slot = Some(crate::ctlbar::show(name, move || {
            if let Ok(mut g) = BAR.lock() {
                g.take();
            }
            sh.snap.lock().unwrap().hosting = None;
            sh.note(Tone::Info, crate::i18n::tr("预览：已断开被控", "Preview: host session ended"));
        }));
    }

    pub fn snap(&self) -> Snap {
        self.sh.snap.lock().unwrap().clone()
    }

    pub(super) fn text_target_online(&self, id: EndpointId) -> Option<bool> {
        let snap = self.sh.snap.lock().unwrap();
        if snap.host_only || !snap.files_supported { return None; }
        snap.devs.iter().find(|d| d.id == id)?.send_online()
    }

    pub fn trouble(&self) -> Option<String> {
        self.sh.trouble.lock().unwrap().clone()
    }

    pub fn busy(&self) -> Option<String> {
        self.sh.busy.lock().unwrap().clone()
    }

    /// Messages for the user since the last call.
    pub fn take_notices(&self) -> Vec<Note> {
        std::mem::take(&mut *self.sh.notes.lock().unwrap())
    }

    pub fn file_transfer(&self) -> Option<FileTransferHandle> {
        self.sh.file_transfer()
    }

    pub fn take_file_events(&self, has_card: bool) -> Vec<FileUiEvent> {
        let mut events = self.sh.file_events.lock().unwrap();
        if has_card {
            return events.extract_if(.., |e| !matches!(e, FileUiEvent::Text { .. })).collect();
        }
        std::mem::take(&mut *events)
    }

    pub fn sessions(&self) -> BTreeMap<EndpointId, (String, SessionInfo)> {
        self.sh
            .sessions
            .lock()
            .unwrap()
            .iter()
            .map(|(id, e)| (*id, (e.name.clone(), SessionInfo { state: e.state, since: e.since })))
            .collect()
    }

    /// A request whose answer only matters if it failed (shown as a notice).
    pub fn act(&self, line: &str) {
        if PREVIEW
            && let Some(tok) = line.strip_prefix("revoke\t")
        {
            self.sh.snap.lock().unwrap().codes.retain(|c| c.token != tok);
            self.sh.changed();
            return;
        }
        self.sh.snap_gen.fetch_add(1, Ordering::SeqCst);
        if let Err(e) = self.sh.request(line) {
            self.sh.note(Tone::Err, format!("{e:#}"));
        }
        self.refresh();
    }

    pub(super) fn hotkeys(&self) -> Result<crate::hotkeys::Hotkeys> {
        let fields = self.sh.request("hotkeys")?;
        crate::hotkeys::Hotkeys::parse_fields(&fields.split('\t').collect::<Vec<_>>())
            .map_err(|e| anyhow!(e))
    }

    pub(super) fn set_hotkeys(&self, old: crate::hotkeys::Hotkeys, next: crate::hotkeys::Hotkeys) -> Result<()> {
        use crate::hotkeys::Action;
        if let Err(e) = super::tray::set_boss_key(next.get(Action::Boss)) {
            // A startup registration conflict must not block unrelated session settings.
            if cfg!(windows) || old.get(Action::Boss) != next.get(Action::Boss) {
                return Err(e);
            }
            log!("lobby: global shortcut still unavailable: {e:#}");
        }
        if let Err(e) = self.sh.request(&format!("set-hotkeys\t{}", next.ipc_fields())) {
            if let Err(rollback) = super::tray::set_boss_key(old.get(Action::Boss)) {
                return Err(e.context(format!("could not restore previous global shortcut: {rollback}")));
            }
            return Err(e);
        }
        #[cfg(target_os = "macos")]
        super::tray::reload_hotkeys();
        #[cfg(windows)]
        {
            use crate::hotkeys::win;
            use windows::Win32::{Foundation::{LPARAM, WPARAM}, UI::WindowsAndMessaging::PostMessageW};
            let hash = win::profile_hash(&self.sh.key);
            let msg = win::wm_reload_hotkeys();
            if msg != 0 {
                for hwnd in win::enum_session_windows(hash) {
                    if let Err(e) = unsafe { PostMessageW(Some(hwnd), msg, WPARAM(0), LPARAM(hash as isize)) } {
                        log!("lobby: shortcut reload notification failed: {e}");
                    }
                }
            }
        }
        Ok(())
    }

    pub fn ensure_controller_current(&self) -> Result<()> {
        self.sh.rt.block_on(crate::update::ensure_controller_current())
    }

    pub fn request(&self, line: &str) -> Result<String> {
        if PREVIEW && line == "code" {
            let mut token = [0u8; 8];
            let _ = getrandom::fill(&mut token);
            let (tok_hex, text) = preview_make_code(token);
            self.sh.snap.lock().unwrap().codes.push(Code { token: tok_hex, age_s: 0, text: text.clone() });
            self.sh.changed();
            return Ok(text);
        }
        self.sh.snap_gen.fetch_add(1, Ordering::SeqCst);
        let r = self.sh.request(line);
        self.refresh();
        r
    }

    /// Runs `line` on a thread; `job` tells how it went.
    pub fn start_job(&self, line: String) {
        let what = line.split('\t').next().unwrap_or("").to_string();
        *self.sh.job.lock().unwrap() = Some(Job { what, answer: None });
        self.sh.changed();
        let b = self.clone();
        let r = std::thread::Builder::new().name("job".into()).spawn(move || {
            b.sh.snap_gen.fetch_add(1, Ordering::SeqCst);
            let r = b.sh.request(&line).map_err(|e| format!("{e:#}"));
            if let Some(j) = b.sh.job.lock().unwrap().as_mut() {
                j.answer = Some(r);
            }
            b.refresh();
        });
        if let Err(e) = r {
            *self.sh.job.lock().unwrap() = None;
            self.sh.note(Tone::Err, format!("{e}"));
        }
    }

    pub fn job(&self) -> Option<Job> {
        self.sh.job.lock().unwrap().clone()
    }

    pub fn clear_job(&self) {
        let mut j = self.sh.job.lock().unwrap();
        if j.as_ref().is_some_and(|j| j.answer.is_some()) {
            *j = None;
        }
    }

    pub fn defer_undoable(&self, id: u64, item: Undoable) {
        self.sh.undoables.lock().unwrap().push((id, item));
    }

    pub fn cancel_undoable(&self, id: u64) {
        self.sh.undoables.lock().unwrap().retain(|(p, _)| *p != id);
    }

    pub fn commit_undoable(&self, id: u64) {
        let item = {
            let mut u = self.sh.undoables.lock().unwrap();
            u.iter().position(|(p, _)| *p == id).map(|i| u.remove(i).1)
        };
        if let Some(what) = item {
            self.carry_out_undoable(what);
        }
    }

    pub fn flush_undoables(&self) {
        let items = std::mem::take(&mut *self.sh.undoables.lock().unwrap());
        for (_, what) in items {
            self.carry_out_undoable(what);
        }
    }

    pub fn has_pending_relay(&self, url: &str) -> bool {
        self.sh.undoables.lock().unwrap().iter().any(|(_, w)| matches!(w, Undoable::Relay(u) if u == url))
    }

    fn carry_out_undoable(&self, what: Undoable) {
        match what {
            Undoable::Relay(url) => self.act(&format!("relay-remove\t{url}")),
        }
    }

    pub fn set_language(&self, lang: crate::i18n::LangPref) {
        crate::i18n::set_pref(lang);
        if PREVIEW {
            self.sh.snap.lock().unwrap().language = lang;
            self.sh.changed();
            return;
        }
        self.act(&format!("set-language\t{}", lang.as_str()));
    }

    pub fn set_theme(&self, pref: crate::theme::ThemePref) {
        if crate::theme::set_pref(pref) {
            super::host::refresh_frame();
        }
        if PREVIEW {
            self.sh.snap.lock().unwrap().theme = pref;
            self.sh.changed();
            return;
        }
        self.act(&format!("set-theme\t{}", pref.as_str()));
    }

    pub fn set_theme_axes(&self, axes: crate::theme::ThemeAxes) {
        crate::theme::set_axes(axes);
        if PREVIEW {
            self.sh.snap.lock().unwrap().theme_axes = axes;
            self.sh.changed();
            return;
        }
        self.act(&format!("set-theme-axes\t{}", axes.as_str()));
    }

    /// Takes a new snapshot now rather than at the next poll.
    fn refresh(&self) {
        let seq = self.sh.snap_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let ask = self.sh.snapshot_query();
        if let Ok(t) = self.sh.request(&ask) {
            let (s, has_lang, has_theme, has_axes) = parse_snap(&t);
            let mut cur = self.sh.snap.lock().unwrap();
            if self.sh.snap_gen.load(Ordering::SeqCst) == seq {
                if has_lang {
                    crate::i18n::set_pref(s.language);
                }
                if has_theme && crate::theme::set_pref(s.theme) {
                    super::host::refresh_frame();
                }
                if has_axes {
                    crate::theme::set_axes(s.theme_axes);
                }
                *cur = s;
            }
        }
        self.sh.changed();
    }

    /// Opens a session window to `id` (one per device).
    pub fn control(&self, id: EndpointId, name: &str) {
        if PREVIEW {
            let Ok(exe) = std::env::current_exe() else { return };
            let mut cmd = std::process::Command::new(exe);
            cmd.arg("preview-view").arg("--name").arg(name);
            if name.contains("无头") {
                cmd.arg("--no-display");
            }
            cmd.env("RC_PREVIEW_THEME", if crate::theme::light() { "light" } else { "dark" });
            if let Err(e) = cmd.spawn() {
                self.sh.note(Tone::Err, format!("{e}"));
            }
            return;
        }
        {
            let mut s = self.sh.sessions.lock().unwrap();
            if s.contains_key(&id) {
                return;
            }
            s.insert(
                id,
                SessionEntry {
                    name: name.to_string(),
                    state: SessionState::Connecting,
                    since: Instant::now(),
                    child_pid: None,
                    cancelled: false,
                },
            );
        }
        self.sh.changed();
        let sh = self.sh.clone();
        let name = name.to_string();
        let r = std::thread::Builder::new().name("session".into()).spawn(move || {
            if let Err(e) = session(&sh, id, &name) {
                let msg = if crate::i18n::is_en() {
                    format!("Could not control \"{name}\": {e:#}")
                } else {
                    format!("无法控制「{name}」：{e:#}")
                };
                sh.note(Tone::Err, msg);
            }
            sh.sessions.lock().unwrap().remove(&id);
            sh.changed();
        });
        if let Err(e) = r {
            self.sh.sessions.lock().unwrap().remove(&id);
            self.sh.changed();
            self.sh.note(Tone::Err, format!("{e}"));
        }
    }

    pub fn cancel_control(&self, id: EndpointId) {
        let pid = {
            let mut s = self.sh.sessions.lock().unwrap();
            let Some(e) = s.get_mut(&id) else { return };
            e.cancelled = true;
            e.child_pid.take()
        };
        #[cfg(windows)]
        if let Some(pid) = pid {
            use windows::Win32::{
                Foundation::CloseHandle,
                System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess},
            };
            unsafe {
                if let Ok(h) = OpenProcess(PROCESS_TERMINATE, false, pid) {
                    let _ = TerminateProcess(h, 0);
                    let _ = CloseHandle(h);
                }
            }
        }
        #[cfg(not(windows))]
        if let Some(pid) = pid {
            unsafe { libc::kill(pid as i32, libc::SIGTERM) };
        }
        self.sh.changed();
    }

    /// Installs (`true`) or removes the service: one UAC prompt.
    pub fn service(&self, install: bool) {
        self.start_service_setup(install, None);
    }

    pub fn service_after_deploy(&self, receipt: crate::deploy::DeployReceipt) {
        self.start_service_setup(true, Some(receipt));
    }

    fn start_service_setup(&self, install: bool, receipt: Option<crate::deploy::DeployReceipt>) {
        if PREVIEW {
            return self.preview_only();
        }
        *self.sh.busy.lock().unwrap() = Some(
            if install {
                crate::i18n::tr(
                    "正在安装后台服务，请在系统授权弹窗中点击「是」",
                    "Installing background service — click \"Yes\" in the UAC prompt",
                )
            } else {
                crate::i18n::tr(
                    "正在卸载后台服务，请在系统授权弹窗中点击「是」",
                    "Uninstalling background service — click \"Yes\" in the UAC prompt",
                )
            }
            .into(),
        );
        self.sh.changed();
        let sh = self.sh.clone();
        let _ = std::thread::Builder::new().name("service-setup".into()).spawn(move || {
            if install {
                // The service goes online with this computer's device key: this
                // process must be offline first.
                sh.stop_local_handoff();
            }
            let update = install && install::service_running().is_some();
            let r = run_elevated(install, &sh.key).and_then(|msg| {
                if let Some(receipt) = receipt {
                    crate::deploy::ensure_running().context("deploy.toml retained for retry")?;
                    receipt.finish()?;
                }
                Ok(msg)
            });
            match r {
                Ok(_) if update => sh.note(
                    Tone::Ok,
                    crate::i18n::tr("后台服务已切换至此版本", "Background service updated to use this executable"),
                ),
                Ok(t) => sh.note(Tone::Ok, t),
                Err(e) => {
                    let msg = if crate::i18n::is_en() {
                        format!("{} failed: {e:#}", if install { "Install" } else { "Uninstall" })
                    } else {
                        format!("{}失败：{e:#}", if install { "安装" } else { "卸载" })
                    };
                    sh.note(Tone::Err, msg);
                }
            }
            if !install {
                sh.stop_local();
                *sh.mode.lock().unwrap() = Mode::Off;
            }
            sh.refresh_service_cache();
            *sh.busy.lock().unwrap() = None;
            sh.changed();
        });
    }

    pub fn service_installed(&self) -> bool {
        self.sh.service_installed.load(Ordering::SeqCst)
    }

    pub fn service_other(&self) -> bool {
        self.sh.service_other.load(Ordering::SeqCst)
    }

    pub fn retired(&self) -> bool {
        self.sh.retired.load(Ordering::SeqCst)
    }

    pub fn service_missing(&self) -> bool {
        self.sh.service_missing.load(Ordering::SeqCst)
    }

    pub fn vdisplay_busy(&self) -> bool {
        self.sh.vdisplay_busy.load(Ordering::SeqCst)
    }

    pub fn vdisplay_add(&self, width: u16, height: u16, hz: u16) {
        if self.sh.vdisplay_busy.swap(true, Ordering::SeqCst) {
            return;
        }
        let b = self.clone();
        b.sh.changed();
        let _ = std::thread::Builder::new().name("vdisplay-add".into()).spawn(move || {
            b.sh.snap_gen.fetch_add(1, Ordering::SeqCst);
            if let Err(e) = b.sh.request(&format!("vdisplay-add\t{width}\t{height}\t{hz}")) {
                b.sh.note(Tone::Err, format!("{e:#}"));
            }
            b.sh.vdisplay_busy.store(false, Ordering::SeqCst);
            b.refresh();
        });
    }

    pub fn vdisplay_close(&self, id: String) {
        self.vdisplay_layout_request(format!("vdisplay-close\t{id}"));
    }

    pub fn vdisplay_recover_failed(&self) -> bool {
        self.sh.vdisplay_recover_failed.load(Ordering::SeqCst)
    }

    pub fn vdisplay_recover(&self, accept_current: bool) {
        let request = if accept_current { "vdisplay-recover\taccept" } else { "vdisplay-recover" };
        self.vdisplay_layout_request(request.into());
    }

    fn vdisplay_layout_request(&self, request: String) {
        if self.sh.vdisplay_busy.swap(true, Ordering::SeqCst) {
            return;
        }
        let b = self.clone();
        b.sh.changed();
        if let Err(e) = std::thread::Builder::new().name("vdisplay-layout".into()).spawn(move || {
            b.sh.snap_gen.fetch_add(1, Ordering::SeqCst);
            let result = b.sh.request(&request);
            if request == "vdisplay-recover" || (request == "vdisplay-recover\taccept" && result.is_ok()) {
                b.sh.vdisplay_recover_failed.store(result.is_err(), Ordering::SeqCst);
            }
            if let Err(e) = result {
                b.sh.note(Tone::Err, format!("{e:#}"));
            }
            b.sh.vdisplay_busy.store(false, Ordering::SeqCst);
            b.refresh();
        }) {
            self.sh.vdisplay_busy.store(false, Ordering::SeqCst);
            self.sh.note(Tone::Err, e.to_string());
        }
    }

    pub fn vdisplay_driver(&self, install: bool, service_running: bool) {
        if PREVIEW {
            return self.preview_only();
        }
        if self.sh.vdisplay_busy.swap(true, Ordering::SeqCst) {
            return;
        }
        let b = self.clone();
        b.sh.changed();
        let _ = std::thread::Builder::new().name("vdisplay-driver".into()).spawn(move || {
            b.sh.snap_gen.fetch_add(1, Ordering::SeqCst);
            let res = if service_running || crate::vdisplay_driver::is_elevated() {
                let cmd = if install { "vdisplay-install" } else { "vdisplay-uninstall" };
                b.sh.request(cmd).map(|_| ())
            } else {
                run_elevated_vdisplay(install, &b.sh.key)
            };
            match res {
                Ok(()) => {
                    let msg = if install {
                        crate::i18n::tr("虚拟屏驱动已安装", "Virtual display driver installed")
                    } else {
                        crate::i18n::tr("虚拟屏驱动已卸载", "Virtual display driver uninstalled")
                    };
                    b.sh.note(Tone::Ok, msg);
                }
                Err(e) => {
                    b.sh.note(Tone::Err, format!("{e:#}"));
                }
            }
            b.sh.vdisplay_busy.store(false, Ordering::SeqCst);
            b.refresh();
        });
    }

    /// The window shows (`true`) or went to the tray. Hidden, it does not
    /// count as open: connection codes are void and the temporary devices
    /// forgotten, as when it closed before there was a tray.
    pub fn set_visible(&self, on: bool) {
        if self.sh.visible.swap(on, Ordering::SeqCst) == on {
            return;
        }
        self.sh.snap_gen.fetch_add(1, Ordering::SeqCst);
        if on {
            self.sh.shown.fetch_add(1, Ordering::SeqCst);
        } else {
            let _ = self.sh.request(&format!("lobby-closed\t{}", self.sh.window_id()));
        }
        self.refresh();
    }

    /// 退出 in the tray: offline until the lobby is opened again. The
    /// service stops too (it starts again with the lobby, or with Windows),
    /// so nothing runs the exe any more.
    pub fn quit(&self) {
        self.flush_undoables();
        let remote = matches!(*self.sh.mode.lock().unwrap(), Mode::Remote(_));
        self.goodbye(net::CLOSE_STOPPED);
        if remote {
            *self.sh.busy.lock().unwrap() = Some(crate::i18n::tr("正在退出", "Quitting…").into());
            match install::stop_service_now() {
                Ok(()) => log!("lobby: quit: the service stopped"),
                Err(e) => log!("lobby: quit: stopping the service: {e:#}"),
            }
        }
        crate::goaway::done();
        std::process::exit(0);
    }

    pub fn prepare_for_self_update(&self) {
        self.flush_undoables();
        let is_remote = matches!(*self.sh.mode.lock().unwrap(), Mode::Remote(_));
        if is_remote {
            // Ask the background service helper to close hosted sessions with
            // `CLOSE_HANDOFF` so viewers automatically reconnect once the
            // updated service comes back up.
            if crate::pipe::call(node::PIPE, "prepare-update", Duration::from_secs(3)).is_err() {
                let _ = crate::pipe::call(node::PIPE, &format!("lobby-closed\t{}", self.sh.window_id()), Duration::from_secs(1));
            }
        } else {
            self.sh.stop_local_handoff();
        }
    }

    /// The window closes: sessions hosted here end with `code` (the
    /// service's go on). The service forgets the temporary devices now
    /// instead of when the snapshots stop coming.
    pub fn goodbye(&self, code: u32) {
        let node = match &*self.sh.mode.lock().unwrap() {
            Mode::Local(n, _) => Some(n.clone()),
            Mode::Remote(_) => {
                let _ = crate::pipe::call(node::PIPE, &format!("lobby-closed\t{}", self.sh.window_id()), Duration::from_secs(1));
                None
            }
            Mode::Off => None,
        };
        if let Some(n) = node {
            self.sh.rt.block_on(n.goodbye(code));
        }
    }
}

/// Whether the service runs, starting it first if it is installed but
/// stopped (it was not set to start with the computer).
fn service_up() -> bool {
    match install::service_running() {
        Some(true) => true,
        Some(false) => {
            if let Err(e) = install::start_service() {
                log!("lobby: starting the service: {e:#}");
                return false;
            }
            log!("lobby: started the service");
            let t = Instant::now();
            while t.elapsed() < Duration::from_secs(5) {
                if install::service_running() == Some(true) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            false
        }
        None => false,
    }
}

#[cfg(windows)]
fn my_session() -> u32 {
    let mut s = 0u32;
    unsafe {
        let _ = windows::Win32::System::RemoteDesktop::ProcessIdToSessionId(
            windows::Win32::System::Threading::GetCurrentProcessId(),
            &mut s,
        );
    }
    s
}

/// macOS: the node's socket is named after the user (as `node::my_session`).
#[cfg(not(windows))]
fn my_session() -> u32 {
    unsafe { libc::getuid() }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Keep the most recent two lobby attempts for a device. Do not truncate the
/// current file: a successful retry used to destroy the only record of failure.
fn open_session_log(latest: &Path) -> std::io::Result<std::fs::File> {
    use std::io::ErrorKind;
    let previous = latest.with_extension("previous.log");
    for _ in 0..4 {
        match std::fs::File::create_new(latest) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            result => return result,
        }
        match std::fs::symlink_metadata(latest) {
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Ok(m) if m.is_file() => {}
            Ok(_) => return Err(std::io::Error::other("session log is not a regular file")),
            Err(e) => return Err(e),
        }
        // Two lobby processes may race. Each new writer gets its own handle;
        // if the other process just moved the file, retry without truncating it.
        match std::fs::rename(latest, &previous) {
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            result => result?,
        }
    }
    std::fs::File::create_new(latest)
}

/// Runs `view` with a session key of its own and the node's proof for it,
/// following its `@status` lines. Errors are what the user is told.
fn session(sh: &Arc<Sh>, id: EndpointId, name: &str) -> Result<()> {
    #[cfg(windows)]
    use std::os::windows::process::CommandExt;
    let dial = sh.request(&format!("dial\t{id}"))?;
    let f: Vec<&str> = dial.split('\t').collect();
    let list = |i: usize| -> Vec<String> {
        f.get(i).map_or(Vec::new(), |s| s.split(',').filter(|x| !x.is_empty()).map(String::from).collect())
    };
    let (addrs, via) = (list(0), list(1));
    let own = f.get(2).copied().unwrap_or("");
    let public = f.get(3) != Some(&"0");
    let session_key = SecretKey::generate();
    let proof = sh.request(&format!("proof\t{}", session_key.public()))?;
    let mut args: Vec<String> = vec!["view".into(), id.to_string(), "--name".into(), name.into(), "--proof-stdin".into()];
    for a in &addrs {
        args.extend(["--addr".into(), a.clone()]);
    }
    for v in &via {
        args.extend(["--via".into(), v.clone()]);
    }
    for r in own.split(',').filter(|r| !r.is_empty()) {
        args.extend(["--relay".into(), r.into()]);
    }
    if !public {
        args.push("--no-public".into());
    }
    args.extend(sh.view_args.iter().cloned());
    let log_path = sh.key.with_file_name(format!("session-{}.log", id.fmt_short()));
    log!("lobby: session to {name}: {}", args.join(" "));
    if sh.sessions.lock().unwrap().get(&id).is_some_and(|e| e.cancelled) {
        return Ok(());
    }
    let (mut log_file, child_stderr) = match open_session_log(&log_path).and_then(|file| {
        let stderr = file.try_clone()?;
        Ok((file, stderr))
    }) {
        Ok((file, stderr)) => (Some(file), std::process::Stdio::from(stderr)),
        Err(e) => {
            // For example, an external log viewer may hold the old file without
            // delete sharing. Never erase it or prevent the connection for this.
            log!("lobby: could not open {}: {e}", log_path.display());
            (None, std::process::Stdio::null())
        }
    };
    #[cfg(windows)]
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut cmd = std::process::Command::new(install::live_exe()?);
    cmd.args(&args);
    if !sh.view_args.iter().any(|x| x == "--key" || x.starts_with("--key=")) {
        cmd.arg("--key").arg(&sh.key);
    }
    cmd.stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(child_stderr);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let mut child = cmd.spawn()?;
    {
        let mut s = sh.sessions.lock().unwrap();
        if let Some(e) = s.get_mut(&id) {
            if e.cancelled {
                drop(s);
                let _ = child.kill();
                let _ = child.wait();
                return Ok(());
            }
            e.child_pid = Some(child.id());
        }
    }
    #[cfg(windows)]
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(child.id());
    }
    {
        let mut stdin = child.stdin.take().expect("piped");
        writeln!(stdin, "{}\n{proof}", hex(&session_key.to_bytes()))?;
    }
    let out = child.stdout.take().expect("piped");
    let t = Instant::now();
    let mut ending: Option<Result<(), String>> = None;
    for line in std::io::BufReader::new(out).lines() {
        let Ok(line) = line else { break };
        if let Some(file) = &mut log_file {
            let _ = writeln!(file, "{line}");
        }
        let Some(st) = line.strip_prefix("@status ") else { continue };
        let (word, text) = st.split_once('\t').unwrap_or((st, ""));
        let state = match word {
            "connecting" => Some(SessionState::Connecting),
            "waiting" => Some(SessionState::Waiting),
            "connected" | "resumed" => Some(SessionState::Connected),
            "paused" => Some(SessionState::Paused),
            "failed" => {
                ending = Some(Err(text.to_string()));
                None
            }
            "closed" => {
                ending = Some(Ok(()));
                if !text.is_empty() {
                    let msg = if crate::i18n::is_en() {
                        format!("Disconnected from \"{name}\": {text}")
                    } else {
                        format!("已和「{name}」断开：{text}")
                    };
                    sh.note(Tone::Warn, msg);
                }
                None
            }
            _ => None,
        };
        if let Some(s) = state {
            if let Some(e) = sh.sessions.lock().unwrap().get_mut(&id) {
                e.state = s;
                e.since = Instant::now();
            }
            sh.changed();
        }
    }
    let status = child.wait()?;
    log!("lobby: session to {name} ended after {:.1} s ({status})", t.elapsed().as_secs_f64());
    if sh.sessions.lock().unwrap().get(&id).is_some_and(|e| e.cancelled) {
        return Ok(());
    }
    match ending {
        Some(Err(e)) => Err(anyhow!("{e}")),
        None if !status.success() && log_file.is_none() => Err(anyhow!(
            "{} ({status})", crate::i18n::tr("会话窗口异常退出，无法写入会话日志", "Session window exited unexpectedly; could not write session log")
        )),
        None if !status.success() => Err(anyhow!(
            "{}",
            if crate::i18n::is_en() {
                format!("Session window exited unexpectedly ({status}); see {}", log_path.display())
            } else {
                format!("会话窗口异常退出（{status}），详情见 {}", log_path.display())
            }
        )),
        _ => Ok(()),
    }
}

/// Runs `vdisplay install` or `vdisplay uninstall` elevated (when service is not running).
#[cfg(windows)]
fn run_elevated_vdisplay(install: bool, key: &Path) -> Result<()> {
    use windows::{
        Win32::{
            Foundation::CloseHandle,
            System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject},
            UI::{
                Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW},
                WindowsAndMessaging::SW_HIDE,
            },
        },
        core::{HSTRING, w},
    };
    let exe = install::live_exe()?;
    let sub = if install { "install" } else { "uninstall" };
    let params = format!("vdisplay {sub} --key \"{}\"", key.display());
    let (file, params) = (HSTRING::from(exe.as_os_str()), HSTRING::from(params));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: windows::core::PCWSTR(file.as_ptr()),
        lpParameters: windows::core::PCWSTR(params.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    let code = unsafe {
        ShellExecuteExW(&mut info).map_err(|e: windows::core::Error| {
            if e.code().0 as u32 == 0x8007_04C7 {
                anyhow!("{}", crate::i18n::tr("已取消管理员授权", "Administrator prompt was cancelled"))
            } else {
                anyhow!("{e}")
            }
        })?;
        WaitForSingleObject(info.hProcess, INFINITE);
        let mut code = 1u32;
        let _ = GetExitCodeProcess(info.hProcess, &mut code);
        let _ = CloseHandle(info.hProcess);
        code
    };
    if code != 0 {
        return Err(anyhow!(
            "{}",
            if crate::i18n::is_en() {
                format!("Driver {sub} exited with code {code}")
            } else {
                format!("驱动{}失败（退出码 {code}）", if install { "安装" } else { "卸载" })
            }
        ));
    }
    Ok(())
}

/// Runs install-service / uninstall-service elevated (one UAC prompt) and
/// returns what to tell the user.
#[cfg(windows)]
fn run_elevated(install: bool, key: &Path) -> Result<String> {
    use windows::{
        Win32::{
            Foundation::CloseHandle,
            System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject},
            UI::{
                Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW},
                WindowsAndMessaging::SW_HIDE,
            },
        },
        core::{HSTRING, w},
    };
    let report = key.with_file_name("service-setup.log");
    let _ = std::fs::remove_file(&report);
    let exe = install::live_exe()?;
    if install && install::retired_image(&exe) {
        anyhow::bail!("cannot reinstall from a retired update backup");
    }
    let params = format!(
        "{} --from-lobby \"{}\" --lobby-pid {}",
        if install { "install-service" } else { "uninstall-service" },
        key.display(),
        std::process::id()
    );
    let (file, params) = (HSTRING::from(exe.as_os_str()), HSTRING::from(params));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: windows::core::PCWSTR(file.as_ptr()),
        lpParameters: windows::core::PCWSTR(params.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    let code = unsafe {
        ShellExecuteExW(&mut info).map_err(|e: windows::core::Error| {
            if e.code().0 as u32 == 0x8007_04C7 {
                anyhow!("{}", crate::i18n::tr("已取消管理员授权", "Administrator prompt was cancelled"))
            } else {
                anyhow!("{e}")
            }
        })?;
        WaitForSingleObject(info.hProcess, INFINITE);
        let mut code = 1u32;
        let _ = GetExitCodeProcess(info.hProcess, &mut code);
        let _ = CloseHandle(info.hProcess);
        code
    };
    let out = std::fs::read_to_string(&report).unwrap_or_default();
    log!("{} exit {code}:\n{out}", if install { "install-service" } else { "uninstall-service" });
    if code != 0 {
        let why = out
            .lines()
            .rev()
            .find_map(|l| l.strip_prefix("Error: "))
            .unwrap_or_else(|| crate::i18n::tr("没有输出", "no output"));
        return Err(anyhow!("{why}"));
    }
    Ok(if install {
        crate::i18n::tr("后台服务安装成功", "Background service installed").into()
    } else {
        crate::i18n::tr("后台服务已卸载", "Background service uninstalled").into()
    })
}

/// macOS: no virtual display driver.
#[cfg(not(windows))]
fn run_elevated_vdisplay(_install: bool, _key: &Path) -> Result<()> {
    Err(anyhow!("{}", crate::i18n::tr("macOS 上没有虚拟显示器驱动", "There is no virtual display driver on macOS")))
}

/// macOS: the background service is a launch agent of this user's; no
/// administrator is needed (`service.rs`).
#[cfg(not(windows))]
fn run_elevated(install: bool, key: &Path) -> Result<String> {
    let exe = install::live_exe()?;
    let out = std::process::Command::new(exe)
        .arg(if install { "install-service" } else { "uninstall-service" })
        .arg("--from-lobby")
        .arg(key)
        .arg("--lobby-pid")
        .arg(std::process::id().to_string())
        .output()?;
    let text = String::from_utf8_lossy(&out.stderr).into_owned() + &String::from_utf8_lossy(&out.stdout);
    log!("{} exit {:?}:\n{text}", if install { "install-service" } else { "uninstall-service" }, out.status.code());
    if !out.status.success() {
        let why = text.lines().rev().find_map(|l| l.strip_prefix("Error: ")).unwrap_or_else(|| crate::i18n::tr("没有输出", "no output"));
        return Err(anyhow!("{why}"));
    }
    Ok(if install {
        crate::i18n::tr("后台服务安装成功", "Background service installed").into()
    } else {
        crate::i18n::tr("后台服务已卸载", "Background service uninstalled").into()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_send_follows_online_and_trust_changes() {
        let peer = SecretKey::generate().public();
        let mut snap = parse(&format!("dev\t{peer}\t1\t0\tlan\tonline\t0\t0\t0\tPC\t-\n"));
        let device = &mut snap.devs[0];
        assert_eq!(device.send_online(), Some(true));
        device.status = Status::Offline;
        assert_eq!(device.send_online(), None);
        device.auto = true;
        assert_eq!(device.send_online(), Some(false));
        device.listed = false;
        assert_eq!(device.send_online(), None);
        device.status = Status::Online { rtt_ms: 1.0, path: PathKind::from_code(0) };
        assert_eq!(device.send_online(), Some(true));
    }

    #[test]
    fn file_event_keeps_completion_when_a_refresh_replaces_the_snapshot() {
        use crate::files::api::TransferSnapshot;

        let peer = SecretKey::generate().public();
        let mut events = Vec::new();
        queue_file_event(&mut events, FileUiEvent::Jobs { peer, jobs: vec![TransferSnapshot {
            id: 1, label: "file".into(), bytes_done: 1, bytes_total: 1, state: TransferState::Complete,
        }] });
        for _ in 0..2 {
            queue_file_event(&mut events, FileUiEvent::Jobs { peer, jobs: Vec::new() });
        }
        assert!(matches!(&events[..], [FileUiEvent::Jobs { jobs, .. }] if jobs.len() == 1
            && matches!(jobs[0].state, TransferState::Complete)));
        events.clear();
        queue_file_event(&mut events, FileUiEvent::Jobs { peer, jobs: Vec::new() });
        assert!(matches!(&events[..], [FileUiEvent::Jobs { jobs, .. }] if jobs.is_empty()));
    }

    #[test]
    fn session_log_retry_preserves_previous_attempt_and_bounds_history() {
        let dir = std::env::temp_dir().join(format!("rc-session-log-{}", SecretKey::generate().public()));
        std::fs::create_dir(&dir).unwrap();
        let latest = dir.join("session-one.log");
        let previous = latest.with_extension("previous.log");
        let other = dir.join("session-other.log");
        std::fs::write(&other, b"unrelated").unwrap();
        std::fs::write(&latest, b"failed").unwrap(); // Includes logs from an older build.
        let mut retry = open_session_log(&latest).unwrap();
        retry.write_all(b"retry").unwrap();
        assert_eq!(std::fs::read(&previous).unwrap(), b"failed");
        let mut next = open_session_log(&latest).unwrap();
        next.write_all(b"current").unwrap();
        retry.write_all(b"-finished").unwrap(); // Other lobby still holds its own handle.
        drop((retry, next));
        assert_eq!(std::fs::read(&previous).unwrap(), b"retry-finished");
        assert_eq!(std::fs::read(&latest).unwrap(), b"current");
        assert_eq!(std::fs::read(&other).unwrap(), b"unrelated");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 3);

        std::fs::remove_file(&previous).unwrap();
        std::fs::create_dir(&previous).unwrap(); // Never clobber an obstructed archive.
        assert!(open_session_log(&latest).is_err());
        assert_eq!(std::fs::read(&latest).unwrap(), b"current");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn parse_snap_reads_phone_flag_and_defaults_false_for_older_helpers() {
        let id_phone = SecretKey::from_bytes(&[1u8; 32]).public();
        let id_pc = SecretKey::from_bytes(&[2u8; 32]).public();
        let id_legacy = SecretKey::from_bytes(&[3u8; 32]).public();
        let text = format!(
            "dev\t{id_phone}\t1\t1\t-\tonline\t7.0\t1\t1\tPFEM10\t-\t1\n\
             dev\t{id_pc}\t1\t0\tlan\tonline\t2.0\t1\t1\tLaptop\t-\t0\n\
             dev\t{id_legacy}\t0\t0\tcode\toffline\t0.0\t0\t0\tOldPC\t-\n"
        );
        let snap = parse(&text);
        assert_eq!(snap.devs.len(), 3);
        assert!(snap.devs[0].phone);
        assert!(!snap.devs[1].phone);
        assert!(!snap.devs[2].phone);
    }

    #[test]
    fn recovery_action_requires_pending_layout() {
        assert!(!parse_snap("").0.vdisplay_recovery);
        assert!(parse_snap("vdisplay-recovery\n").0.vdisplay_recovery);
    }

    #[test]
    fn parse_snap_reads_self_form_and_defaults_unknown() {
        let me = SecretKey::from_bytes(&[9u8; 32]).public();
        let with_form = parse(&format!("me\t{me}\t1\t{}\n", rc_proto::proto::FORM_LAPTOP));
        assert_eq!(with_form.form, rc_proto::proto::FORM_LAPTOP);
        assert!(with_form.service);

        let legacy = parse(&format!("me\t{me}\t0\n"));
        assert_eq!(legacy.form, rc_proto::proto::FORM_UNKNOWN);
        assert!(!legacy.service);
    }
}
