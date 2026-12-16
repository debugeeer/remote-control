use super::*;
use super::hosting::hosting_over;
use super::relay::{apply_relays, map_urls, relays_of};

const DISCOVERY_EVERY: Duration = Duration::from_secs(2);
/// Cooldown before LAN discovery wakes `peer_loop` again to upgrade a
/// relay-only / server-side lobby connection onto LAN direct.
const LAN_UPGRADE_COOLDOWN: Duration = Duration::from_secs(20);
/// Expired codes are kept this long to tell their users so.
const CODE_KEEP: Duration = Duration::from_secs(24 * 3600);
/// Service mode: the lobby polls several times a second; this long without
/// a poll, its window is closed.
pub(super) const LOBBY_GONE: Duration = Duration::from_secs(4);

fn short(id: &EndpointId) -> String {
    format!("{} {}", crate::i18n::tr("设备", "Device"), &id.to_string()[..6])
}

impl Issued {
    pub(super) fn expired(&self) -> bool {
        self.by.is_none() && self.made.elapsed() > CODE_LIFETIME
    }
}

impl Shared {
    pub(super) fn is_stopped(&self) -> bool {
        self.stopped.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(super) fn changed(&self) {
        self.guests_wake.notify_one();
        if let Some(f) = self.repaint.lock().unwrap().as_ref() {
            f();
        }
    }

    /// Whether the lobby window shows. Without a lobby that reports (the
    /// `host` command), it counts as open.
    pub(super) fn lobby_open(&self, st: &St) -> bool {
        (!self.opts.service && st.lobby_window.is_none()) || st.lobby_seen.is_some_and(|t| t.elapsed() < LOBBY_GONE)
    }

    /// Opening the lobby does not opt in to automatic discovery of strangers.
    pub(super) fn lan_open(&self, st: &St) -> bool {
        st.settings.lan_visible
    }

    /// Acts on the lobby window opening or closing (or going to the tray).
    pub(super) fn lobby_check(&self, st: &mut St) -> bool {
        let open = self.lobby_open(st);
        if open == st.lobby_was_open {
            return false;
        }
        st.lobby_was_open = open;
        if open {
            log!("the lobby window is open");
            // Someone looks at the list: devices waiting to be tried again are tried now.
            for p in st.peers.values() {
                if p.conn.is_none() {
                    p.wake.notify_one();
                }
            }
        } else {
            log!("the lobby window closed: connection codes void, temporary devices forgotten");
            self.forget_strangers(st);
        }
        true
    }

    pub(super) fn revoke_file_offers(&self, st: &mut St, peer: EndpointId) {
        self.files.disconnect(Some(peer));
        if let Err(e) = self.files.clear_offers(self.me, self.opts.service, |id| id == peer) {
            let prefix = crate::i18n::tr("无法清理待取文件：", "Couldn't clear pending files: ");
            self.notice(st, format!("{prefix}{e:#}"));
        }
    }

    /// Codes void, temporary devices forgotten (`lobby_closed`), and their
    /// meet connections closed now, so their cards go at once over there.
    pub(super) fn forget_strangers(&self, st: &mut St) {
        lobby_closed(st);
        let abandoned = |id: EndpointId| st.store.get(&id).is_none()
            && !st.peers.get(&id).is_some_and(|p| p.met == Some(Met::Lan));
        for c in self.meets.lock().unwrap().iter() {
            if abandoned(c.remote_id()) { c.close(0u32.into(), b"forgotten"); }
        }
        for &id in st.peers.keys().filter(|&&id| abandoned(id)) {
            self.files.disconnect(Some(id));
        }
        if let Err(e) = self.files.clear_offers(self.me, self.opts.service, abandoned) {
            log!("clear forgotten file offers: {e:#}");
        }
    }

    /// The endpoint now. Cheap: a handle.
    pub(super) fn ep(&self) -> Endpoint {
        self.ep.read().unwrap().clone()
    }

    /// Keeps `conn` to close with a reason when this computer goes away.
    pub(super) fn track(&self, conn: &Connection) {
        let mut m = self.meets.lock().unwrap();
        m.retain(|c| c.close_reason().is_none());
        m.push(conn.clone());
    }

    /// A live meet connection to `id` other than `conn`, the newest (the
    /// device called again, so it may have given `conn` up).
    pub(super) fn rival(&self, id: &EndpointId, conn: &Connection) -> Option<Connection> {
        let m = self.meets.lock().unwrap();
        m.iter()
            .rev()
            .find(|c| c.remote_id() == *id && c.stable_id() != conn.stable_id() && c.close_reason().is_none())
            .cloned()
    }

    /// Closes every meet connection (keepers too) with `code`, so the other
    /// sides know at once and the endpoint's close does not wait for them.
    pub(super) fn close_meets(&self, code: u32, reason: &[u8]) {
        for c in std::mem::take(&mut *self.meets.lock().unwrap()) {
            c.close(code.into(), reason);
        }
        for p in self.st.lock().unwrap().peers.values_mut() {
            if let Some(k) = p.keeper.take() {
                k.conn.close(code.into(), reason);
            }
            if let Some(c) = &p.conn {
                c.close(code.into(), reason);
            }
        }
    }

    /// Closes the endpoint, waiting at most `wait`: after the connections
    /// have said goodbye, iroh closes its relay connections.
    pub(super) async fn close_endpoint(&self, wait: Duration) {
        let t = Instant::now();
        let ep = self.ep();
        match tokio::time::timeout(wait, ep.close()).await {
            Ok(()) => log!("endpoint closed in {} ms", t.elapsed().as_millis()),
            Err(_) => log!("endpoint not closed within {} ms: its relay connections may linger", wait.as_millis()),
        }
    }

    pub(super) fn notice(&self, st: &mut St, text: impl Into<String>) {
        let t = text.into();
        log!("notice: {t}");
        st.notice_seq += 1;
        st.notice = Some((st.notice_seq, t));
    }

    pub(super) fn save(&self, st: &mut St) {
        if let Err(e) = st.store.save() {
            log!("{e:#}");
            let prefix = crate::i18n::tr("设备列表保存失败：", "Failed to save device list: ");
            self.notice(st, format!("{prefix}{e:#}"));
        }
    }

    /// Whether `id` should have a card and a meet connection.
    pub(super) fn wanted(&self, st: &St, id: &EndpointId) -> bool {
        if self.is_stopped() {
            return false;
        }
        if st.store.devices.iter().any(|d| d.id == *id) || st.pending_enrolls.entries.contains_key(id) {
            return true;
        }
        let Some(p) = st.peers.get(id) else { return false };
        match p.met {
            Some(Met::Code) => self.lobby_open(st),
            Some(Met::Lan) => self.lan_open(st) && p.lan_active(),
            None => false,
        }
    }

    /// Local UI preference only; never announces a relay or changes host state.
    #[cfg(win_mac_desktop)]
    pub(super) fn set_hotkeys(&self, keys: crate::hotkeys::Hotkeys) -> Result<String> {
        let mut st = self.st.lock().unwrap();
        st.settings.save_hotkeys(&store::settings_path(&self.opts.key), keys)?;
        Ok(st.settings.hotkeys.ipc_fields())
    }

    /// Settings changed in `st` (the relays were `before`): saved, every
    /// device hears of it, and the endpoint uses the relays now in them.
    /// Another relay in use voids the connection codes not used yet: they
    /// point at where this computer no longer is.
    pub(super) fn settings_changed(&self, st: &mut St, before: net::Relays) {
        let visible = self.lan_open(st);
        let toggled = self.lan_visibility.send_if_modified(|old| {
            if *old == visible { return false; }
            *old = visible;
            true
        });
        if toggled && !visible {
            let closed = clear_lan_discovery_peers(&mut st.peers, &st.store, &st.pending_enrolls);
            for conn in self.meets.lock().unwrap().iter() {
                if closed.contains(&conn.remote_id()) {
                    // This is only the lobby connection, not an authorized remote session.
                    conn.close(0u32.into(), b"lan discovery disabled");
                }
            }
        }
        if let Err(e) = st.settings.save_node(&store::settings_path(&self.opts.key)) {
            let prefix = crate::i18n::tr("设置保存失败：", "Failed to save settings: ");
            let msg = format!("{prefix}{e:#}");
            self.notice(st, msg);
        }
        for p in st.peers.values() {
            p.wake.notify_one();
        }
        st.relay_active.retain(|k, u| st.settings.relays.iter().any(|g| g.first().is_some_and(|f| f.to_string() == *k) && g.contains(u)));
        let after = relays_of(&st.settings, &st.relay_active);
        net::set_primary(rc_node::peer_book::primary_of(&st.settings.relays, st.settings.primary).cloned().unwrap_or_default());
        let (old, new) = (map_urls(&before), map_urls(&after));
        if old.iter().any(|u| !new.contains(u)) {
            let n = st.codes.iter().filter(|c| c.by.is_none()).count();
            st.codes.retain(|c| c.by.is_some());
            if n > 0 {
                log!("a relay was removed: {n} connection code(s) not used yet are void");
            }
        }
        if before != after {
            let ep = self.ep();
            tokio::spawn(async move { apply_relays(&ep, &before, &after).await });
            self.fallback_wake.notify_one();
        }
    }

    pub(super) fn shown_name(&self, st: &St, id: &EndpointId) -> String {
        if let Some(d) = st.store.get(id)
            && !d.name.is_empty()
        {
            return d.name.clone();
        }
        match st.peers.get(id) {
            Some(p) if !p.name.is_empty() => p.name.clone(),
            _ => short(id),
        }
    }

    /// Who an incoming connection is from, for the log: the device when the
    /// relay says or the address is one it was seen at, else the address.
    pub(super) fn incoming_from(&self, addr: &iroh::endpoint::IncomingAddr) -> String {
        use iroh::endpoint::IncomingAddr;
        let st = self.st.lock().unwrap();
        match addr {
            IncomingAddr::Relay { url, endpoint_id } => {
                format!("{} ({}) via {url}", endpoint_id.fmt_short(), self.shown_name(&st, endpoint_id))
            }
            IncomingAddr::Ip(sa) => {
                let seen = |id: &EndpointId| {
                    st.peers.get(id).is_some_and(|p| {
                        p.lan.is_some_and(|(a, _)| a == *sa) || p.reached_at == Some(*sa) || p.code_addrs.contains(sa)
                    }) || st.store.get(id).is_some_and(|d| d.addrs.contains(sa))
                };
                let ids = st.peers.keys().chain(st.store.devices.iter().map(|d| &d.id));
                match ids.into_iter().find(|id| seen(id)) {
                    Some(id) => format!("{sa} ({}, {})", id.fmt_short(), self.shown_name(&st, id)),
                    None => sa.to_string(),
                }
            }
            other => format!("{other:?}"),
        }
    }
}

/// Looks for devices on the LAN while the lobby is open.
pub(super) async fn discovery_loop(sh: Arc<Shared>) {
    let mut logged = BTreeSet::new();
    loop {
        if sh.is_stopped() {
            return;
        }
        let mut visibility = sh.lan_visibility.subscribe();
        let visible = *visibility.borrow_and_update();
        if !visible || !sh.lobby_open(&sh.st.lock().unwrap()) {
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        }
        let scan = tokio::select! {
            biased;
            _ = visibility.changed() => continue,
            result = discovery::scan(Duration::from_millis(1500), &sh.me) => result,
        };
        let found = match scan {
            Ok(f) => f,
            Err(e) => {
                log!("LAN search: {e:#}");
                Vec::new()
            }
        };
        let mut try_direct = Vec::new();
        {
            let mut st = sh.st.lock().unwrap();
            // A result from before a toggle (even off then on) is no longer current.
            if !sh.lan_open(&st) || visibility.has_changed().unwrap_or(true) {
                continue;
            }
            for f in found {
                if logged.insert(f.id) {
                    log!("found {} ({}) on the LAN at {}", f.name, f.id.fmt_short(), f.addr);
                }
                let forgotten = st.store.is_forgotten(&f.id);
                let p = st.peers.entry(f.id).or_insert_with(Peer::new);
                let addr_changed = p.lan.is_none_or(|(a, _)| a != f.addr);
                let was_seen = p.on_lan();
                p.lan = Some((f.addr, Instant::now()));
                if f.form != proto::FORM_UNKNOWN {
                    p.form = f.form;
                }
                if p.name.is_empty() {
                    p.name = clean(&f.name);
                }
                if p.met.is_none() && !forgotten {
                    p.met = Some(Met::Lan);
                }
                let no_direct = p
                    .conn
                    .as_ref()
                    .filter(|c| c.close_reason().is_none())
                    .is_some_and(|c| !net::has_direct_path(c));
                if let Some(conn) = p.conn.as_ref().filter(|c| c.close_reason().is_none())
                    && (!was_seen || addr_changed || !net::has_direct_path(conn))
                {
                    try_direct.push((f.id, f.addr));
                }
                // Just appeared or moved to a new port: abort any stale dial and try now.
                // Also wake `peer_loop` (rate-limited) when the card is Online only over
                // a relay (e.g. an incoming server-side connection where `try_direct_addr`
                // is a no-op) so our own client-side dial can upgrade directly over LAN.
                let online = matches!(p.status, Status::Online { .. });
                let lan_upgrade = no_direct
                    && (!was_seen
                        || addr_changed
                        || p.last_lan_upgrade.is_none_or(|t| t.elapsed() >= LAN_UPGRADE_COOLDOWN));
                if lan_upgrade {
                    p.last_lan_upgrade = Some(Instant::now());
                }
                let kick = ((!was_seen || addr_changed) && !online) || lan_upgrade || !p.running;
                if addr_changed && !online {
                    p.redial = p.redial.wrapping_add(1);
                }
                if kick {
                    sh.ensure(&mut st, f.id);
                }
            }
        }
        if !try_direct.is_empty() {
            let ep = sh.ep();
            for (id, addr) in try_direct {
                ep.try_direct_addr(id, addr);
            }
        }
        sh.changed();
        tokio::time::sleep(DISCOVERY_EVERY.saturating_sub(Duration::from_millis(1500))).await;
    }
}

/// Once a second: codes that expired, and in service mode what follows from
/// the lobby window closing (`target-plan` 6.5): codes void, temporary
/// devices forgotten.
pub(super) async fn housekeeping(sh: Arc<Shared>) {
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if sh.is_stopped() {
            return;
        }
        let mut st = sh.st.lock().unwrap();
        st.codes.retain(|c| c.by.is_some() || c.made.elapsed() < CODE_KEEP);
        if st.handoff_host.as_ref().is_some_and(|(_, _, deadline)| Instant::now() >= *deadline) {
            st.handoff_host = None;
        }
        let over = hosting_over(&mut st);
        let lapsed = lapse_asks(&sh, &mut st);
        if sh.lobby_check(&mut st) || over || lapsed {
            drop(st);
            sh.changed();
        }
    }
}

/// Whether the process with this id (as text, from the lobby) still runs.
/// Two lobby windows that both still run are not one reopened.
#[cfg(windows)]
pub(super) fn process_alive(pid: &str) -> bool {
    use windows::Win32::{
        Foundation::{CloseHandle, STILL_ACTIVE},
        System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
    };
    let Ok(pid) = pid.split('-').next().unwrap_or(pid).parse::<u32>() else { return false };
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return false };
        let mut code = 0u32;
        let alive = GetExitCodeProcess(h, &mut code).is_ok() && code == STILL_ACTIVE.0 as u32;
        let _ = CloseHandle(h);
        alive
    }
}

#[cfg(not(windows))]
pub(super) fn process_alive(pid: &str) -> bool {
    let Ok(pid) = pid.split('-').next().unwrap_or(pid).parse::<i32>() else { return false };
    pid > 0 && (unsafe { libc::kill(pid, 0) } == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
}

/// Clears temporary discovery state without revoking an existing authorization.
pub(super) fn clear_lan_discovery_peers(
    peers: &mut BTreeMap<EndpointId, Peer>,
    store: &Store,
    pending: &crate::batch::PendingEnrolls,
) -> BTreeSet<EndpointId> {
    let mut closed = BTreeSet::new();
    for (id, p) in peers {
        if p.met != Some(Met::Lan) || store.get(id).is_some() {
            continue;
        }
        p.met = None;
        p.lan = None;
        p.ask = Ask::None;
        p.say_no = false;
        if !store.is_forgotten(id) && pending.code(id).is_none() {
            p.redial = p.redial.wrapping_add(1);
            p.conn = None;
            p.since = None;
            p.status = Status::Offline;
            closed.insert(*id);
        }
        p.wake.notify_one();
    }
    closed
}

/// What follows from the lobby window closing in service mode.
pub(super) fn lobby_closed(st: &mut St) {
    st.codes.clear();
    // Devices met on the LAN stay while "visible on the LAN" is on (see `lan_open`).
    let keep_lan = st.settings.lan_visible;
    for p in st.peers.values_mut() {
        if keep_lan && p.met == Some(Met::Lan) {
            continue;
        }
        p.met = None;
        p.token = None;
        p.invite = None;
        p.ask = Ask::None;
        p.say_no = false;
        p.wake.notify_one();
    }
}

/// Requests to remember each other that are over: the two remember each
/// other now, or the other side went away without answering (its window
/// closed), which this computer's user is told.
fn lapse_asks(sh: &Shared, st: &mut St) -> bool {
    let open = sh.lobby_open(st);
    let mut unanswered = Vec::new();
    let mut any = false;
    for (id, p) in st.peers.iter_mut() {
        if p.ask == Ask::None && !p.say_no {
            continue;
        }
        let listed = st.store.get(id).is_some();
        if listed || p.met.is_none() || !open {
            if p.ask == Ask::Out && !listed && open {
                unanswered.push(*id);
            }
            p.ask = Ask::None;
            p.say_no = false;
            any = true;
        }
    }
    for id in unanswered {
        let name = sh.shown_name(st, &id);
        log!("{} ({name}) went away without answering the request to remember each other", id.fmt_short());
        let msg = if crate::i18n::is_en() {
            format!("\"{name}\" did not respond")
        } else {
            format!("「{name}」没有回应")
        };
        sh.notice(st, msg);
    }
    any
}
