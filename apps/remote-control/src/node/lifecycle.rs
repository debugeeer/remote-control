use super::*;
use super::peer::accept_loop;
use super::relay::{fallback_loop, guests_loop, keep_loop, relays_of, wake_all};
use super::state::{discovery_loop, housekeeping};

/// At start, the devices are tried this far apart, not all at once.
const START_STAGGER: Duration = Duration::from_millis(250);
/// Going away: guest lists and codes on the own relays get this long, and
/// everything including the endpoint's close `GOODBYE_BUDGET` (the service
/// kills its helper 3 s after asking it to stop).
const GOODBYE_RELAYS_WAIT: Duration = Duration::from_millis(1000);
pub(super) const GOODBYE_BUDGET: Duration = Duration::from_millis(2500);
/// Handing off: kept strictly below `goaway::GRACE` (2 s) and `service::STOP_WAIT`
/// (3 s) so `WM_ENDSESSION` logoff handoffs finish before Windows terminates the helper.
const HANDOFF_CLOSE_WAIT: Duration = Duration::from_millis(1500);
pub(super) const HANDOFF_TTL_SECS: u64 = 90;

pub(super) struct HandoffData {
    pub(super) hosting: Option<(EndpointId, String, u64)>,
    pub(super) peers: Vec<(EndpointId, Peer)>,
    pub(super) codes: Vec<Issued>,
}

pub(super) fn handoff_path(key: &Path) -> PathBuf {
    key.with_file_name("handoff.txt")
}

fn save_handoff(path: &Path, st: &St) -> Result<()> {
    save_handoff_at(path, st, rc_ident::proof::unix_now())
}

fn save_handoff_at(path: &Path, st: &St, now_unix: u64) -> Result<()> {
    let hosting = st
        .hosting
        .as_ref()
        .filter(|h| !h.cut.load(std::sync::atomic::Ordering::SeqCst))
        .map(|h| (h.id, h.name.as_str()));
    write_handoff(path, hosting, &st.peers, &st.store, &st.codes, now_unix)
}

pub(super) fn write_handoff(
    path: &Path,
    hosting: Option<(EndpointId, &str)>,
    peers: &BTreeMap<EndpointId, Peer>,
    store: &Store,
    codes: &[Issued],
    now_unix: u64,
) -> Result<()> {
    let expires_unix = now_unix.saturating_add(HANDOFF_TTL_SECS);
    let mut text = format!("# remote-control handoff v1\nexpires\t{expires_unix}\n");
    if let Some((id, name)) = hosting {
        text += &format!("hosting\t{id}\t{}\t{expires_unix}\n", clean(name));
    }
    for (id, p) in peers {
        if p.met != Some(Met::Code) || store.get(id).is_some() || store.is_forgotten(id) {
            continue;
        }
        let mut addrs: Vec<SocketAddr> = Vec::new();
        if let Some(a) = p.reached_at {
            addrs.push(a);
        }
        for &a in &p.code_addrs {
            if !addrs.contains(&a) {
                addrs.push(a);
            }
        }
        let addrs_str: Vec<String> = addrs.iter().map(|a| a.to_string()).collect();
        let token = p.token.map(|t| hex(&t)).unwrap_or_default();
        let invite = p.invite.as_deref().map(url_list).unwrap_or_default();
        text += &format!(
            "peer\t{id}\t{}\t{}\t{}\t{token}\t{invite}\n",
            clean(&p.name),
            url_list(&p.home),
            addrs_str.join(",")
        );
    }
    for c in codes {
        if c.expired() {
            continue;
        }
        let code_text = c.text.replace(['\t', '\r', '\n'], "");
        let by = c.by.map(|id| id.to_string()).unwrap_or_default();
        text += &format!("code\t{}\t{code_text}\t{}\t{}\t{by}\n", hex(&c.token), c.expires, c.made.elapsed().as_secs());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text).with_context(|| format!("write {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("write {}", path.display()))
}

fn load_handoff(path: &Path) -> Option<HandoffData> {
    load_handoff_at(path, rc_ident::proof::unix_now())
}

pub(super) fn load_handoff_at(path: &Path, now_unix: u64) -> Option<HandoffData> {
    let text = std::fs::read_to_string(path).ok()?;
    let _ = std::fs::remove_file(path);
    parse_handoff(&text, now_unix)
}

fn parse_handoff(text: &str, now_unix: u64) -> Option<HandoffData> {
    let mut expires: Option<u64> = None;
    let mut hosting: Option<(EndpointId, String, u64)> = None;
    let mut peers: Vec<(EndpointId, Peer)> = Vec::new();
    let mut codes: Vec<Issued> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let f: Vec<&str> = line.split('\t').collect();
        match f[0] {
            "expires" => {
                let exp: u64 = f.get(1)?.trim().parse().ok()?;
                expires = Some(exp);
            }
            "hosting" => {
                if f.len() < 4 {
                    return None;
                }
                let id: EndpointId = f[1].trim().parse().ok()?;
                let name = clean(f[2]);
                let h_exp: u64 = f[3].trim().parse().ok()?;
                if now_unix < h_exp {
                    let rem = (h_exp - now_unix).min(HANDOFF_TTL_SECS);
                    hosting = Some((id, name, rem));
                }
            }
            "peer" => {
                if f.len() < 7 {
                    return None;
                }
                let id: EndpointId = f[1].trim().parse().ok()?;
                let mut p = Peer::new();
                p.name = clean(f[2]);
                p.met = Some(Met::Code);
                p.home = relay_urls(f[3]);
                p.code_addrs = f[4]
                    .split(',')
                    .filter(|s| !s.trim().is_empty())
                    .filter_map(|s| s.trim().parse::<SocketAddr>().ok())
                    .collect();
                p.token = if f[5].trim().is_empty() { None } else { Some(unhex8(f[5])?) };
                p.invite = if f[6].trim().is_empty() {
                    None
                } else {
                    let inv = relay_urls(f[6]);
                    (!inv.is_empty()).then_some(inv)
                };
                peers.push((id, p));
            }
            "code" => {
                if f.len() < 6 {
                    return None;
                }
                let token = unhex8(f[1])?;
                let code_text = f[2].trim().to_string();
                if code_text.is_empty() {
                    return None;
                }
                let code_expires: u64 = f[3].trim().parse().ok()?;
                let age_s: u64 = f[4].trim().parse().ok()?;
                let by = if f[5].trim().is_empty() {
                    None
                } else {
                    Some(f[5].trim().parse::<EndpointId>().ok()?)
                };
                let made = Instant::now().checked_sub(Duration::from_secs(age_s)).unwrap_or_else(Instant::now);
                let issued = Issued { token, text: code_text, made, expires: code_expires, by };
                if !issued.expired() {
                    codes.push(issued);
                }
            }
            _ => return None,
        }
    }
    let exp = expires?;
    if now_unix >= exp {
        return None;
    }
    Some(HandoffData { hosting, peers, codes })
}

impl Node {
    /// Goes online with the device key at `opts.key`.
    pub async fn start(opts: Options) -> Result<Node> {
        let secret = net::load_key(&opts.key)?;
        let wait = if opts.service { Duration::from_secs(10) } else { Duration::ZERO };
        let key = opts.key.clone();
        let lock = tokio::task::spawn_blocking(move || net::IdLock::acquire(&key, wait)).await??;
        let settings = Settings::load(&store::settings_path(&opts.key));
        crate::i18n::set_pref(settings.language);
        #[cfg(win_mac_desktop)]
        crate::theme::set_pref(settings.theme);
        #[cfg(win_mac_desktop)]
        crate::theme::set_axes(settings.theme_axes);
        // Publishing a guessed empty list would revoke all relay guests.
        let mut store = Store::load(&store::devices_path(&opts.key))?;
        let mut dirty = false;
        // Phase 1 kept test viewers in allowed.txt.
        let allowed = opts.key.with_file_name("allowed.txt");
        let mut allow = opts.allow.clone();
        if let Ok(text) = std::fs::read_to_string(&allowed) {
            allow.extend(text.lines().filter_map(|l| l.trim().parse::<EndpointId>().ok()));
            let _ = std::fs::remove_file(&allowed);
            dirty = true;
        }
        for id in allow {
            let d = store.add(id);
            if !d.auto_accept {
                d.auto_accept = true;
                dirty = true;
            }
        }
        for f in ["lobby-id.txt", "service-id.txt"] {
            let _ = std::fs::remove_file(opts.key.with_file_name(f));
        }
        if dirty {
            store.save()?;
        }
        let handoff = load_handoff(&handoff_path(&opts.key));
        let detoured = net::ipv6_detour().is_some();
        net::set_primary(rc_node::peer_book::primary_of(&settings.relays, settings.primary).cloned().unwrap_or_default());
        let ep = net::node_endpoint(secret.clone(), &relays_of(&settings, &BTreeMap::new())).await?;
        let me = ep.id();
        log!("node: device id {me}{}", if opts.service { " (service)" } else { "" });
        for a in ep.bound_sockets() {
            log!("node: listening on {a}");
        }
        #[cfg(win_mac_desktop)]
        crate::power::STAY_AWAKE.store(settings.stay_awake, std::sync::atomic::Ordering::SeqCst);
        #[cfg(win_mac_desktop)]
        if opts.service
            && let Err(e) = crate::install::set_auto_start(settings.boot_online)
        {
            log!("set auto start: {e:#}");
        }
        let mut peers = BTreeMap::new();
        let mut codes = Vec::new();
        let mut handoff_host = None;
        let (mut lobby_seen, mut lobby_was_open) = (None, !opts.service);
        if let Some(h) = handoff {
            log!(
                "node: loaded handoff state ({} peer(s), {} code(s), hosting: {})",
                h.peers.len(),
                h.codes.len(),
                h.hosting.is_some()
            );
            for (id, p) in h.peers {
                if store.get(&id).is_none() && !store.is_forgotten(&id) {
                    peers.insert(id, p);
                }
            }
            codes = h.codes;
            handoff_host = h.hosting.map(|(id, name, rem)| (id, name, Instant::now() + Duration::from_secs(rem)));
            if !peers.is_empty() || !codes.is_empty() {
                lobby_seen = Some(Instant::now());
                lobby_was_open = true;
            }
        }
        let batch_path = crate::batch::batch_path(&opts.key);
        let batch = crate::batch::ActiveBatch::load(&batch_path).filter(|b|
            BatchCode::decode(&b.code_text).is_ok_and(|c| c.controller == me && b.token_matches(&c.token))
        );
        let pending_enrolls = crate::batch::PendingEnrolls::load(&crate::batch::pending_path(&opts.key));
        let st = St {
            settings,
            store,
            peers,
            codes,
            batch,
            pending_enrolls,
            asking: None,
            hosting: None,
            active_terms: 0,
            lobby_seen,
            lobby_window: None,
            closed_window: None,
            lobby_was_open,
            notice: None,
            notice_seq: 0,
            suggest: None,
            relay_ok: BTreeMap::new(),
            relay_up: BTreeMap::new(),
            relay_active: BTreeMap::new(),
            handoff_host,
        };
        #[cfg(win_mac_desktop)]
        let vdisplay = opts.manage_vdisplays.then(|| {
            crate::vdisplay::VirtualDisplayManager::new(
                me.to_string(),
                crate::vdisplay::config_path(&opts.key),
                None,
            )
        });
        #[cfg(win_mac_desktop)]
        let privacy = crate::privacy::PrivacyController::new(
            opts.key.clone(),
            opts.service,
            vdisplay.clone(),
        );
        let lan_visibility = watch::channel(st.settings.lan_visible).0;
        let sh = Arc::new(Shared { opts, secret, me, ep: std::sync::RwLock::new(ep.clone()), st: Mutex::new(st), repaint: Mutex::default(), rt: tokio::runtime::Handle::current(),
            lan_visibility,
            files: Default::default(),
            detoured: detoured.into(),
            meets: Mutex::default(),
            #[cfg(target_os = "linux")]
            listener: Mutex::default(),
            lock: Mutex::new(Some(lock)),
            #[cfg(windows)]
            pending_update: tokio::sync::Semaphore::new(1),
            stopped: Default::default(),
            leaving: Default::default(),
            sending_guests: Default::default(),
            guests_wake: Notify::new(),
            resync: Mutex::default(),
            watching: Mutex::default(),
            fallback: Default::default(),
            fallback_wake: Notify::new(),
            #[cfg(win_mac_desktop)]
            vdisplay,
            #[cfg(win_mac_desktop)]
            privacy,
            term_proxy: Mutex::default(),
            term_pool: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        });
        #[cfg(win_mac_desktop)]
        if let Some(vd) = &sh.vdisplay {
            let weak = Arc::downgrade(&sh);
            vd.set_on_change(Arc::new(move || {
                if let Some(sh) = weak.upgrade() {
                    sh.changed();
                }
            }));
            vd.restore_persistent();
        }
        {
            // One after the other, not all at once (public relays rate-limit
            // a burst): devices met before first, deleted ones last.
            let mut st = sh.st.lock().unwrap();
            let mut ids: Vec<EndpointId> = st.peers.keys().copied().collect();
            ids.extend(st.pending_enrolls.entries.keys().copied());
            ids.extend(st.store.devices.iter().map(|d| d.id).filter(|id| !st.store.is_forgotten(id)));
            ids.extend(st.store.devices.iter().map(|d| d.id).filter(|id| st.store.is_forgotten(id)));
            let mut seen = BTreeSet::new();
            ids.retain(|id| seen.insert(*id));
            for (i, id) in ids.into_iter().enumerate() {
                sh.ensure_after(&mut st, id, START_STAGGER * i as u32);
            }
        }
        serve_endpoint(&sh, &ep);
        if sh.opts.lan {
            tokio::spawn(discovery_loop(sh.clone()));
        }
        tokio::spawn(housekeeping(sh.clone()));
        tokio::spawn(guests_loop(sh.clone()));
        tokio::spawn(fallback_loop(sh.clone()));
        tokio::spawn(keep_loop(sh.clone()));
        tokio::spawn(v6_loop(sh.clone()));
        tokio::spawn(resume_loop(sh.clone()));
        let node = Node { sh };
        #[cfg(feature = "desktop")]
        node.load_file_offers();
        Ok(node)
    }

    #[cfg(win_mac_desktop)]
    /// Returns the host's virtual display manager when enabled on this node.
    #[allow(dead_code)]
    pub fn vdisplay(&self) -> Option<crate::vdisplay::VirtualDisplayManager> {
        self.sh.vdisplay.clone()
    }

    #[cfg(target_os = "linux")]
    pub(super) fn serve_local(&self, mut listener: crate::pipe::Listener) -> Result<()> {
        let weak = Arc::downgrade(&self.sh);
        listener.serve(move |req| {
            let Some(sh) = weak.upgrade().filter(|sh| !sh.is_stopped()) else {
                return "err\tnode stopped\n".into();
            };
            Node { sh }.request(req)
        })?;
        *self.sh.listener.lock().unwrap() = Some(listener);
        Ok(())
    }


    #[cfg(any(test, feature = "desktop"))]
    /// Goes offline for good (the service takes over): sessions end, the
    /// endpoint closes, the device key is free for another process.
    pub async fn stop(&self) {
        self.sh.stopped.store(true, std::sync::atomic::Ordering::SeqCst);
        self.sh.files.disconnect(None);
        for p in self.sh.st.lock().unwrap().peers.values() {
            p.wake.notify_one();
        }
        self.goodbye(net::CLOSE_STOPPED).await;
        self.sh.st.lock().unwrap().hosting = None;
        self.sh.lock.lock().unwrap().take();
        log!("node stopped");
    }

    /// Goes offline temporarily to hand off to the background service: saves
    /// transient state to `handoff.txt`, closes peers/sessions with
    /// `CLOSE_HANDOFF`, keeps own-relay guests/invites, and frees `IdLock`.
    pub async fn stop_for_handoff(&self) {
        {
            let st = self.sh.st.lock().unwrap();
            if let Err(e) = save_handoff(&handoff_path(&self.sh.opts.key), &st) {
                log!("handoff save failed: {e:#}");
            }
        }
        // First, with the handoff code (a closed connection keeps its first code).
        self.sh.close_meets(net::CLOSE_HANDOFF, b"handoff");
        self.sh.stopped.store(true, std::sync::atomic::Ordering::SeqCst);
        #[cfg(target_os = "linux")]
        self.sh.listener.lock().unwrap().take();
        // Their dials in flight go too (`peer_loop`).
        for p in self.sh.st.lock().unwrap().peers.values() {
            p.wake.notify_one();
        }
        let n = host::session_count();
        log!("node handing off (close code {}): closing {n} session(s)", net::CLOSE_HANDOFF);
        host::close_sessions(net::CLOSE_HANDOFF);
        // The device key stays taken until the endpoint and its relay
        // connections are gone: the helper waits for it before it goes online.
        self.sh.close_endpoint(HANDOFF_CLOSE_WAIT).await;
        // After the sessions on them are gone, and before the service may
        // start: it would not know the controllers' displays (they would
        // never expire), and the persistent ones need pings until it does.
        #[cfg(win_mac_desktop)]
        self.shutdown_displays(false, true);
        self.sh.st.lock().unwrap().hosting = None;
        self.sh.lock.lock().unwrap().take();
        log!("node stopped for handoff");
    }

    /// Ends hosted sessions with `code` and closes the endpoint. The own
    /// relay's guest list loses the temporary devices first, and the
    /// connection codes not used yet go.
    pub async fn goodbye(&self, code: u32) {
        let deadline = Instant::now() + GOODBYE_BUDGET;
        self.sh.leaving.store(true, std::sync::atomic::Ordering::SeqCst);
        // First, so the cards on the other side go at once (`departed`).
        self.sh.close_meets(net::CLOSE_STOPPED, b"leaving");
        // No new dials, and those in flight go (`peer_loop`).
        self.sh.stopped.store(true, std::sync::atomic::Ordering::SeqCst);
        #[cfg(target_os = "linux")]
        self.sh.listener.lock().unwrap().take();
        for p in self.sh.st.lock().unwrap().peers.values() {
            p.wake.notify_one();
        }
        let n = host::session_count();
        log!("node going away (close code {code}): closing {n} session(s)");
        host::close_sessions(code);
        let (relays, list, codes) = {
            let st = self.sh.st.lock().unwrap();
            (st.settings.relays.clone(), self.sh.guests(&st), st.codes.iter().any(|c| c.by.is_none() && !c.expired()))
        };
        // The own relays lose the temporary devices and unused codes; one
        // that does not answer cannot hold up the rest.
        let mut handles = Vec::new();
        for relay in relays {
            let sh = self.sh.clone();
            let list = list.clone();
            handles.push(tokio::spawn(async move {
                let _ = sh.send_guests(&relay, &list).await;
                if codes {
                    let _ = sh.send_invites(&relay, &[]).await;
                }
            }));
        }
        let all = async {
            for h in handles.iter_mut() {
                let _ = h.await;
            }
        };
        if tokio::time::timeout(GOODBYE_RELAYS_WAIT, all).await.is_err() {
            log!("own relays: not all told within {} ms", GOODBYE_RELAYS_WAIT.as_millis());
        }
        for h in handles {
            h.abort();
        }
        let left = deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(500));
        self.sh.close_endpoint(left).await;
        #[cfg(win_mac_desktop)]
        {
            let os_shutdown = code == net::CLOSE_SHUTDOWN;
            // Keep persistent displays across helper switches; the watchdog
            // removes them if the service really stops.
            self.shutdown_displays(os_shutdown, self.sh.opts.service && !os_shutdown);
        }
    }

    #[cfg(win_mac_desktop)]
    fn shutdown_displays(&self, os_shutdown: bool, keep_persistent: bool) {
        let restore = self.sh.privacy.shutdown(os_shutdown);
        shutdown_displays_after_privacy(restore, || {
            if let Some(vd) = &self.sh.vdisplay {
                vd.shutdown(keep_persistent);
            }
        });
    }
}

#[cfg(win_mac_desktop)]
fn shutdown_displays_after_privacy(restore: Result<()>, shutdown: impl FnOnce()) {
    match restore {
        Ok(()) => shutdown(),
        Err(e) => log!("privacy: restore not confirmed; leaving virtual displays attached: {e:#}"),
    }
}

#[cfg(all(test, win_mac_desktop))]
#[test]
fn unconfirmed_privacy_restore_does_not_remove_virtual_displays() {
    let mut calls = 0;
    shutdown_displays_after_privacy(Err(anyhow::anyhow!("restore pending")), || calls += 1);
    assert_eq!(calls, 0);
    shutdown_displays_after_privacy(Ok(()), || calls += 1);
    assert_eq!(calls, 1);
}

pub(super) fn on_addr_change(sh: &Shared, ips_changed: bool) {
    {
        let mut st = sh.st.lock().unwrap();
        for p in st.peers.values_mut() {
            if ips_changed {
                p.lan = None;
            }
            // Another network: a relay that did not answer may answer now.
            p.keep_after = None;
            p.keep_wait = KEEP_WAIT;
        }
    }
    wake_all(sh);
    sh.changed();
}

/// When this computer's addresses or home relay change (another network,
/// a new IP, the relay reconnected), every device is tried again at once
/// instead of at its next round, and hears where this computer is now.
async fn network_loop(sh: Arc<Shared>, ep: Endpoint) {
    let mut w = ep.watch_addr();
    let mut last = w.get();
    loop {
        tokio::select! {
            r = w.updated() => if r.is_err() { return },
            _ = ep.closed() => return,
        }
        if sh.is_stopped() {
            return;
        }
        // A change rarely comes alone: let the rest arrive.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let now = w.get();
        if now == last {
            continue;
        }
        let ips = |a: &iroh::EndpointAddr| a.ip_addrs().copied().collect::<BTreeSet<SocketAddr>>();
        let relays = |a: &iroh::EndpointAddr| a.relay_urls().cloned().collect::<BTreeSet<RelayUrl>>();
        let ips_changed = ips(&now) != ips(&last);
        if ips_changed {
            log!("addresses now: {}", ips(&now).iter().map(|a| a.to_string()).collect::<Vec<_>>().join(", "));
        }
        if relays(&now) != relays(&last) {
            log!("home relay now: {}", relays(&now).iter().map(|u| u.to_string()).collect::<Vec<_>>().join(", "));
        }
        last = now;
        on_addr_change(&sh, ips_changed);
    }
}

/// What runs on each endpoint until it closes: taking connections,
/// following its addresses, answering LAN discovery with its port.
fn serve_endpoint(sh: &Arc<Shared>, ep: &Endpoint) {
    tokio::spawn(accept_loop(sh.clone(), ep.clone()));
    tokio::spawn(network_loop(sh.clone(), ep.clone()));
    if sh.opts.lan {
        let s2 = sh.clone();
        discovery::respond(
            ep.clone(),
            Arc::new(move |asker| {
                let st = s2.st.lock().unwrap();
                let listed = asker.is_some_and(|a| st.store.get(&a).is_some() || st.store.is_forgotten(&a));
                let allowed = listed || st.settings.lan_visible;
                allowed.then(|| st.settings.shown_name())
            }),
        );
    }
}

/// An endpoint takes part in IPv6 or not from the start (`net::ipv6_detour`),
/// and a laptop started at home behind a proxy router keeps no IPv6 on
/// mobile data, where it is often the only way through (both sides behind
/// a carrier's NAT). So when the answer changes, a new endpoint, once no
/// session is hosted here: the cards go offline for a moment and come back.
async fn v6_loop(sh: Arc<Shared>) {
    use std::sync::atomic::Ordering::SeqCst;
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        if sh.is_stopped() || sh.leaving.load(SeqCst) {
            return;
        }
        let now = net::ipv6_detour().is_some();
        if now == sh.detoured.load(SeqCst) {
            continue;
        }
        let busy = {
            let st = sh.st.lock().unwrap();
            st.hosting.is_some() || st.asking.is_some() || host::session_count() > 0
        };
        if busy {
            continue;
        }
        log!("IPv6 {}: a new endpoint", if now { "now goes through a gateway in between: no longer used" } else { "of this computer's own now: used from now on" });
        if let Err(e) = renew(&sh, now).await {
            log!("new endpoint: {e:#}; trying again");
        }
    }
}

/// Refreshes the long-lived `Endpoint` and peer tasks when Windows wakes from
/// sleep, hibernate, or modern standby (`WM_POWERBROADCAST`). Without this, a
/// wake that keeps the same local DHCP IP leaves stale NAT mappings, QAD probes,
/// and backed-off relay actors until the process is manually restarted.
async fn resume_loop(sh: Arc<Shared>) {
    let mut rx = crate::goaway::subscribe_resume();
    loop {
        if sh.is_stopped() || sh.leaving.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
        if sh.is_stopped() || sh.leaving.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let ep = sh.ep();
        ep.network_change().await;
        ep.check_relays().await;
        {
            let mut st = sh.st.lock().unwrap();
            for p in st.peers.values_mut() {
                p.lan = None;
                p.wan_hints = None;
                p.keep_after = None;
                p.keep_wait = KEEP_WAIT;
                // Abort any stale in-flight dial on offline peers so they retry
                // immediately with fresh network state; connected peers get woken
                // to run an immediate `MeetHi` health probe.
                if p.conn.as_ref().is_none_or(|c| c.close_reason().is_some()) {
                    p.redial = p.redial.wrapping_add(1);
                }
            }
        }
        wake_all(&sh);
        sh.fallback_wake.notify_one();
        sh.guests_wake.notify_one();
        sh.changed();
        #[cfg(win_mac_desktop)]
        if let Some(vd) = sh.vdisplay.clone() {
            let sh_vd = sh.clone();
            tokio::spawn(async move {
                // Give the display driver / CCD a brief window to settle after resume.
                tokio::time::sleep(Duration::from_millis(1500)).await;
                if sh_vd.is_stopped()
                    || sh_vd.leaving.load(std::sync::atomic::Ordering::SeqCst)
                    || sh_vd.privacy.is_active()
                {
                    return;
                }
                match tokio::task::spawn_blocking(move || vd.reconcile_displays()).await {
                    Ok(Ok(rep)) if rep.changed() => {
                        log!("vdisplay: reconciled after resume: {rep:?}");
                        sh_vd.changed();
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => log!("vdisplay: reconcile after resume failed: {e:#}"),
                    Err(e) => log!("vdisplay: reconcile after resume task panicked: {e}"),
                }
            });
        }
    }
}

pub(super) async fn renew(sh: &Arc<Shared>, detoured: bool) -> Result<()> {
    use std::sync::atomic::Ordering::SeqCst;
    let relays = {
        let st = sh.st.lock().unwrap();
        relays_of(&st.settings, &st.relay_active)
    };
    // First, so the relay never sees two endpoints with this id. Meet
    // connections end with it; both sides dial again (this one at the
    // addresses it last reached the others at, `Peer::reached_at`).
    let old = sh.ep();
    let _ = tokio::time::timeout(Duration::from_millis(1500), old.close()).await;
    let ep = net::node_endpoint(sh.secret.clone(), &relays).await?;
    if sh.fallback.load(SeqCst) {
        for u in net::public_relays() {
            ep.insert_relay(u.clone(), Arc::new(RelayConfig::from(u))).await;
        }
    }
    for a in ep.bound_sockets() {
        log!("node: listening on {a}");
    }
    *sh.ep.write().unwrap() = ep.clone();
    sh.detoured.store(detoured, SeqCst);
    serve_endpoint(sh, &ep);
    {
        let mut st = sh.st.lock().unwrap();
        for p in st.peers.values_mut() {
            // A viewer's old NAT mapping is not evidence on the replacement network.
            p.view_hints.clear();
            // Bump `redial` so any dial still in flight on the closed old
            // endpoint aborts immediately instead of waiting out its timeout.
            p.redial = p.redial.wrapping_add(1);
            p.keep_after = None;
            p.keep_wait = KEEP_WAIT;
        }
    }
    wake_all(sh);
    sh.changed();
    Ok(())
}

/// The node of `remote-control host` and of the service's helper: no window.
pub(crate) async fn start_local(opts: Options) -> Result<Node> {
    // Bind before going online: a bad runtime directory or an occupied
    // socket must fail startup, not leave an unreachable background node.
    #[cfg(target_os = "linux")]
    let listener = super::request::listen().context("bind the local node socket")?;
    let node = Node::start(opts).await.context("start the node")?;
    #[cfg(win_mac_desktop)]
    serve_pipe(&node);
    #[cfg(target_os = "linux")]
    if let Err(err) = node.serve_local(listener) {
        node.goodbye(net::CLOSE_STOPPED).await;
        return Err(err);
    }
    Ok(node)
}

pub async fn run_headless(opts: Options) -> Result<()> {
    let node = start_local(opts).await?;
    let code = crate::goaway::wait().await;
    if code == net::CLOSE_HANDOFF {
        node.stop_for_handoff().await;
    } else {
        node.goodbye(code).await;
    }
    crate::goaway::done();
    Ok(())
}
