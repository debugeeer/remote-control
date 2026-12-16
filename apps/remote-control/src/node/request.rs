use super::*;
use super::hosting::{self, Access, term_proxy_loop};
use super::pairing::fresh_wan_hints;
use super::relay::relays_of;
use super::state::process_alive;

// A tray poll can receive text without making the window "open" for codes.
// A replacement node must receive a fresh poll, even in the same process.
#[cfg(win_mac_desktop)]
struct TextLobby {
    node: std::sync::Weak<Shared>,
    window: String,
    seen: Instant,
}

#[cfg(win_mac_desktop)]
impl TextLobby {
    fn alive(&self) -> bool {
        self.seen.elapsed() < super::state::LOBBY_GONE && process_alive(&self.window)
    }
}

#[cfg(all(test, win_mac_desktop))]
#[test]
fn text_lobby_requires_live_process_and_recent_poll_even_in_tray() {
    let mut poll = TextLobby {
        node: std::sync::Weak::new(), window: format!("{}-0", std::process::id()), seen: Instant::now(),
    };
    assert!(poll.alive());
    poll.seen -= super::state::LOBBY_GONE;
    assert!(!poll.alive());
    poll.seen = Instant::now();
    poll.window = "0-1".into();
    assert!(!poll.alive());
}

#[cfg(win_mac_desktop)]
static TEXT_LOBBY: Mutex<Option<TextLobby>> = Mutex::new(None);

#[cfg(win_mac_desktop)]
pub(super) fn text_lobby_active(sh: &Shared) -> bool {
    TEXT_LOBBY.lock().unwrap().as_ref().is_some_and(|poll| {
        std::ptr::eq(poll.node.as_ptr(), sh) && poll.alive()
    })
}

impl Node {
    /// One request from the lobby (see the module comment and `lobby`).
    pub fn request(&self, line: &str) -> String {
        let f: Vec<&str> = line.split('\t').collect();
        let parse_id = |i: usize| f.get(i).and_then(|s| s.trim().parse::<EndpointId>().ok());
        match f[0] {
            #[cfg(feature = "desktop")]
            "file-action" => {
                let result = (|| -> Result<String> {
                    let cmd = serde_json::from_str(f.get(1).context("missing file action")?)?;
                    Ok(serde_json::to_string(&self.file_action(&cmd)?)?)
                })();
                return match result {
                    Ok(payload) => format!("ok\t{payload}"),
                    Err(e) => format!("err\t{e:#}"),
                };
            }
            "version" => return format!("ok\n{}\n", crate::release::APP_VERSION),
            #[cfg(not(win_mac_desktop))]
            "prepare-update" | "admin-check-update" | "admin-trigger-update" => {
                return "err\tself-update is not supported on Linux\n".into();
            }
            #[cfg(win_mac_desktop)]
            "prepare-update" => {
                self.sh.rt.block_on(self.stop_for_handoff());
                return "ok\n".into();
            }
            "admin-get-config" => {
                return match parse_id(1) {
                    Some(id) => self.format_admin_res(self.admin_call(id, proto::ADMIN_GET_CONFIG, String::new(), Duration::from_secs(10))),
                    None => "err\tbad id\n".into(),
                };
            }
            "admin-set-config" => {
                let payload = f.get(2).copied().unwrap_or("").replace("\\n", "\n");
                return match parse_id(1) {
                    Some(id) => self.format_admin_res(self.admin_call(id, proto::ADMIN_SET_CONFIG, payload, Duration::from_secs(15))),
                    None => "err\tbad id\n".into(),
                };
            }
            #[cfg(win_mac_desktop)]
            "admin-check-update" => {
                return match parse_id(1) {
                    Some(id) => self.format_admin_res(self.admin_call(id, proto::ADMIN_CHECK_UPDATE, String::new(), Duration::from_secs(20))),
                    None => "err\tbad id\n".into(),
                };
            }
            #[cfg(win_mac_desktop)]
            "admin-trigger-update" => {
                return match parse_id(1) {
                    Some(id) => {
                        let result = self.admin_call(
                            id, proto::ADMIN_TRIGGER_UPDATE, crate::release::APP_VERSION.into(), Duration::from_secs(190),
                        );
                        match result {
                            Err(e) if e.is::<meet::AdminAnswerUnknown>() => {
                                format!("ok\nunknown\t{}", format!("{e:#}").replace(['\t', '\r', '\n'], " "))
                            }
                            other => self.format_admin_res(other),
                        }
                    }
                    None => "err\tbad id\n".into(),
                };
            }
            _ => {}
        }
        let _rt = self.sh.rt.enter();
        #[cfg(win_mac_desktop)]
        if let ["snapshot" | "peek", window, "file-text"] = f.as_slice() {
            *TEXT_LOBBY.lock().unwrap() = Some(TextLobby {
                node: Arc::downgrade(&self.sh), window: window.to_string(), seen: Instant::now(),
            });
        }
        let id = |i: usize| f.get(i).and_then(|s| s.trim().parse::<EndpointId>().ok());
        let r = match f[0] {
            "snapshot" => Ok(self.snapshot(true, f.get(1).copied())),
            "peek" => Ok(self.snapshot(false, None)),
            #[cfg(win_mac_desktop)]
            "file-text" => {
                let item = if super::hosting::text_access(&self.sh).is_ok() {
                    self.sh.files.inbox.lock().unwrap().pop_front()
                } else { None };
                serde_json::to_string(&item).map_err(Into::into)
            }
            "relay-probe" => {
                let failed: Vec<Vec<RelayUrl>> = {
                    let st = self.sh.st.lock().unwrap();
                    st.settings
                        .relays
                        .iter()
                        .filter(|g| st.relay_ok.get(&g[0].to_string()) == Some(&false))
                        .cloned()
                        .collect()
                };
                if !failed.is_empty() {
                    let mut resync = self.sh.resync.lock().unwrap();
                    for g in failed {
                        resync.insert(g);
                    }
                    drop(resync);
                    self.sh.guests_wake.notify_one();
                }
                self.sh.fallback_wake.notify_one();
                Ok(String::new())
            }
            "lobby-closed" => Ok(self.lobby_closing(f.get(1).copied().unwrap_or(""))),
            "log" => self.log_tail(f.get(1).and_then(|n| n.parse().ok()).unwrap_or(200)),
            // A new CLI must not fall back to the old, unguarded `code` request.
            "code" | "code-cli" => self.issue_code(),
            "batch-code" => (|| -> Result<String> {
                let ttl_hours: u64 = f
                    .get(1)
                    .filter(|s| !s.is_empty())
                    .map(|s| s.parse().context("bad ttl_hours"))
                    .transpose()?
                    .unwrap_or(crate::batch::DEFAULT_TTL_HOURS);
                let max_devices: usize = f
                    .get(2)
                    .filter(|s| !s.is_empty())
                    .map(|s| s.parse().context("bad max_devices"))
                    .transpose()?
                    .unwrap_or(crate::batch::DEFAULT_MAX_DEVICES);
                self.issue_batch_code(ttl_hours, max_devices, false)
            })(),
            "batch-code-reuse" => self.issue_batch_code(crate::batch::DEFAULT_TTL_HOURS, crate::batch::DEFAULT_MAX_DEVICES, true),
            "batch-revoke" => self.revoke_batch_code(),
            "revoke" => self.revoke(f.get(1).copied().unwrap_or("")),
            "paste" => self.paste(f.get(1).copied().unwrap_or("")),
            "rename" => id(1).ok_or_else(|| anyhow!("bad id")).map(|i| self.rename(i, f.get(2).copied().unwrap_or(""))),
            "remove" => id(1).ok_or_else(|| anyhow!("bad id")).and_then(|i| self.remove(i)),
            "batch-capable" => Ok(String::new()),
            "allow-batch" if f.len() == 2 => self.allow_batch(f[1]),
            "allow-device" if f.len() <= 4 => id(1).ok_or_else(|| anyhow!("bad id")).and_then(|i|
                self.allow_device(i, f.get(2).copied().unwrap_or(""), f.get(3).copied().unwrap_or(""))
            ),
            "revoke-device" => id(1).ok_or_else(|| anyhow!("bad id")).and_then(|i| self.revoke_device(i)),
            "auto" => id(1).ok_or_else(|| anyhow!("bad id")).and_then(|i| self.set_auto(i, f.get(2) == Some(&"1"))),
            "remember" => id(1).ok_or_else(|| anyhow!("bad id")).and_then(|i| self.remember(i)),
            "agree" => id(1).ok_or_else(|| anyhow!("bad id")).and_then(|i| self.agree(i)),
            "refuse" => id(1).ok_or_else(|| anyhow!("bad id")).map(|i| self.refuse(i)),
            "cancel-remember" => id(1).ok_or_else(|| anyhow!("bad id")).map(|i| self.cancel_remember(i)),
            "retry" => id(1).ok_or_else(|| anyhow!("bad id")).map(|i| self.retry(i)),
            "proof" => id(1).ok_or_else(|| anyhow!("bad id")).map(|i| ident::issue(&self.sh.secret, i)),
            "dial" => id(1).ok_or_else(|| anyhow!("bad id")).map(|i| self.dial(i)),
            "dial-live-wan" => id(1).ok_or_else(|| anyhow!("bad id")).map(|i| {
                let st = self.sh.st.lock().unwrap();
                fresh_wan_hints(&st, &i).unwrap_or_default().iter().map(ToString::to_string).collect::<Vec<_>>().join(",")
            }),
            "direct-seen" => match (id(1), f.get(2).and_then(|s| s.parse::<SocketAddr>().ok())) {
                (Some(i), Some(addr)) => self.direct_seen(i, addr),
                (None, _) => Err(anyhow!("bad id")),
                (_, None) => Err(anyhow!("bad addr")),
            },
            "term-proxy" => self.ensure_term_proxy(),
            "clear-addrs" => id(1).ok_or_else(|| anyhow!("bad id")).map(|i| self.clear_addrs(i)),
            "set" => {
                let key = f.get(1).copied().unwrap_or("");
                let on = f.get(2) == Some(&"1");
                match key {
                    "public" => Ok(self.settings(|s| s.public_relays = on)),
                    "lan" => Ok(self.settings(|s| s.lan_visible = on)),
                    "boot" => Ok(self.settings(|s| s.boot_online = on)),
                    "lock" => Ok(self.settings(|s| s.lock_control = on)),
                    "awake" => Ok(self.settings(|s| s.stay_awake = on)),
                    "host-only" => Ok(self.settings(|s| s.host_only = on)),
                    "hide-trans-tip" => Ok(self.settings(|s| s.hide_trans_tip = on)),
                    "fleet" => Ok(self.settings(|s| s.fleet_mode = on)),
                    "ai-admin" => Ok(self.settings(|s| s.ai_admin = on)),
                    _ => Err(anyhow!("unknown settings key {key}")),
                }
            }
            #[cfg(win_mac_desktop)]
            "hotkeys" if f.len() == 1 => Ok(self.sh.st.lock().unwrap().settings.hotkeys.ipc_fields()),
            #[cfg(win_mac_desktop)]
            "set-hotkeys" => crate::hotkeys::Hotkeys::parse_fields(&f[1..])
                .map_err(|err| anyhow!(err))
                .and_then(|keys| self.sh.set_hotkeys(keys)),
            "set-file-save-dir" => {
                let path = f.get(1).copied().unwrap_or("");
                if f.len() > 2 || path.contains(['\r', '\n', '\0'])
                    || (!path.is_empty() && !std::path::Path::new(path).is_absolute())
                {
                    Err(anyhow!("invalid file save directory"))
                } else {
                    Ok(self.settings(|s| s.file_save_dir = (!path.is_empty()).then(|| path.to_owned())))
                }
            }
            "set-name" => Ok(self.settings(|s| s.name = clean(f.get(1).copied().unwrap_or("")))),
            "set-language" => Ok(self.settings(|s| s.language = crate::i18n::LangPref::parse(f.get(1).copied().unwrap_or("")))),
            "set-theme" => Ok(self.settings(|s| s.theme = crate::theme::ThemePref::parse(f.get(1).copied().unwrap_or("")))),
            "set-theme-axes" => Ok(self.settings(|s| {
                if let Some(a) = crate::theme::ThemeAxes::parse(f.get(1).copied().unwrap_or("")) {
                    s.theme_axes = a;
                }
            })),
            "set-public" => Ok(self.settings(|s| s.public_relays = f.get(1) == Some(&"1"))),
            "relay-claim" => self.claim_relay(f.get(1).copied().unwrap_or("")),
            "relay-use" => self.use_relay(f.get(1).copied().unwrap_or("")),
            "relay-no-primary" => Ok(self.no_primary()),
            "relay-remove" => self.remove_relay(f.get(1).copied().unwrap_or("")),
            "disconnect-files" => {
                self.disconnect_files();
                Ok(String::new())
            }
            "disconnect" => {
                self.sh.files.disconnect(None);
                if let Some(h) = &self.sh.st.lock().unwrap().hosting {
                    h.cut.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                host::close_sessions(net::CLOSE_DISCONNECTED);
                #[cfg(win_mac_desktop)]
                let privacy = self.sh.privacy.clone();
                #[cfg(all(win_mac_desktop, target_os = "macos"))]
                if let Some(epoch) = self.sh.privacy.prepare_host_disconnect() {
                    let _ = std::thread::Builder::new()
                        .name("privacy-disconnect".into())
                        .spawn(move || privacy.on_host_disconnect_epoch(epoch));
                }
                #[cfg(all(win_mac_desktop, windows))]
                let stop_cover = privacy.is_active();
                #[cfg(all(win_mac_desktop, windows))]
                if stop_cover {
                    let _ = std::thread::Builder::new()
                        .name("privacy-disconnect".into())
                        .spawn(move || privacy.on_host_disconnect());
                }
                Ok(String::new())
            }
            "dismiss" => {
                let mut st = self.sh.st.lock().unwrap();
                if st.notice.as_ref().is_some_and(|(n, _)| f.get(1) == Some(&n.to_string().as_str())) {
                    st.notice = None;
                }
                Ok(String::new())
            }
            "unsuggest" => {
                self.sh.st.lock().unwrap().suggest = None;
                Ok(String::new())
            }
            #[cfg(win_mac_desktop)]
            "vdisplay-status" => self.vdisplay_status(),
            #[cfg(win_mac_desktop)]
            "vdisplay-list" => self.vdisplay_list(),
            #[cfg(win_mac_desktop)]
            "vdisplay-add" => match (
                f.get(1).and_then(|s| s.parse::<u16>().ok()),
                f.get(2).and_then(|s| s.parse::<u16>().ok()),
            ) {
                (Some(w), Some(h)) => {
                    let hz: u16 = f.get(3).and_then(|s| s.parse().ok()).unwrap_or(crate::vdisplay::DEFAULT_HZ);
                    self.vdisplay_add(w, h, hz)
                }
                _ => Err(anyhow!("bad dimensions")),
            },
            #[cfg(win_mac_desktop)]
            "vdisplay-close" => self.vdisplay_close(f.get(1).copied().unwrap_or("")),
            #[cfg(win_mac_desktop)]
            "vdisplay-recover" => match f.get(1).copied() {
                None | Some("") => self.sh.privacy.recover_local_layout().map(|()| String::new()),
                Some("accept") => self.sh.privacy.accept_current_layout_local().map(|()| String::new()),
                Some(other) => Err(anyhow!("unknown vdisplay-recover mode {other}")),
            },
            #[cfg(win_mac_desktop)]
            "vdisplay-install" => self.vdisplay_install(),
            #[cfg(win_mac_desktop)]
            "vdisplay-uninstall" => self.vdisplay_uninstall(),
            other => Err(anyhow!("unknown request {other}")),
        };
        self.sh.changed();
        match r {
            Ok(s) => format!("ok\t{s}"),
            Err(e) => format!("err\t{e:#}"),
        }
    }

    /// The last `lines` lines of the service's log, which only admins can
    /// open directly. It holds no keys or tokens.
    fn log_tail(&self, lines: usize) -> Result<String> {
        if !self.sh.opts.service {
            return Err(anyhow!("only the service keeps its log out of reach"));
        }
        let text = std::fs::read(crate::service::data_dir().join("helper.log"))?;
        let text = String::from_utf8_lossy(&text);
        let all: Vec<&str> = text.lines().collect();
        Ok(all[all.len().saturating_sub(lines.min(5000))..].join("\n"))
    }

    /// The lobby window `window` closes or goes to the tray: that takes
    /// effect now, not `LOBBY_GONE` after its last snapshot.
    fn lobby_closing(&self, window: &str) -> String {
        let sh = &self.sh;
        let mut st = sh.st.lock().unwrap();
        if st.lobby_window.as_deref() == Some(window) {
            st.closed_window = Some(window.to_string());
            st.lobby_seen = None;
            sh.lobby_check(&mut st);
        }
        String::new()
    }

    /// Everything the lobby shows. `seen`: from the lobby window, which is
    /// open then; `window` names that window (its process and showing,
    /// `pid-n`), so a window closed and opened again within `LOBBY_GONE`
    /// still counts as closed.
    fn snapshot(&self, seen: bool, window: Option<&str>) -> String {
        let sh = &self.sh;
        let mut st = sh.st.lock().unwrap();
        if seen && (window.is_none() || window != st.closed_window.as_deref()) {
            if let Some(w) = window {
                if st.lobby_window.as_deref().is_some_and(|old| old != w && !process_alive(old)) && sh.lobby_open(&st) {
                    log!("the lobby window was opened again: connection codes void, temporary devices forgotten");
                    sh.forget_strangers(&mut st);
                }
                st.lobby_window = Some(w.to_string());
            }
            st.lobby_seen = Some(Instant::now());
            sh.lobby_check(&mut st);
        }
        let mut out = String::new();
        out += &format!(
            "me\t{}\t{}\t{}\n",
            sh.me,
            sh.opts.service as u8,
            crate::discovery::local_device_form()
        );
        out += "files-supported\n";
        #[cfg(win_mac_desktop)]
        if !sh.files.inbox.lock().unwrap().is_empty() { out += "file-text\n"; }
        if self.file_sessions_active() {
            out += "files-active\n";
        }
        let s = &st.settings;
        out += &format!(
            "settings\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            s.shown_name(),
            s.name,
            s.public_relays as u8,
            s.lan_visible as u8,
            s.boot_online as u8,
            s.lock_control as u8,
            s.stay_awake as u8,
            s.language.as_str(),
            s.host_only as u8,
            s.theme.as_str(),
            s.hide_trans_tip as u8,
            s.theme_axes.as_str(),
            s.fleet_mode as u8,
            s.file_save_dir.as_deref().unwrap_or(""),
        );
        // In the order of the list. home: the primary, answering; pdown: the
        // primary, not answering (the 4th field: the relay with the shortest
        // round trip that answers, carrying the data meanwhile); on / down:
        // another relay answering or not; wait: not probed yet; fail: the
        // last guest list did not go through.
        let up = |g: &Vec<RelayUrl>| st.relay_up.get(&g[0].to_string()).copied();
        let stand_in = s.relays.iter().skip(1).filter_map(|g| up(g).flatten().map(|ms| (ms, g))).min_by_key(|(ms, _)| *ms).map(|(_, g)| g[0].to_string());
        for (i, g) in s.relays.iter().enumerate() {
            let ok = st.relay_ok.get(&g[0].to_string()).copied();
            let primary = i == 0 && s.primary;
            let (state, via) = match (ok, up(g)) {
                (Some(false), _) => ("fail", None),
                (_, None) => ("wait", None),
                (_, Some(Some(_))) => (if primary { "home" } else { "on" }, None),
                (_, Some(None)) if primary => ("pdown", stand_in.clone()),
                (_, Some(None)) => ("down", None),
            };
            let ms = up(g).flatten().map_or_else(String::new, |m| m.to_string());
            out += &format!("relay\t{}\t{state}\t{}\t{ms}\n", url_list(g), via.unwrap_or_default());
        }
        if let Some(h) = &st.hosting {
            out += &format!("hosting\t{}\t{}\n", h.id, h.name);
        }
        if let Some(a) = &st.asking {
            out += &format!("asking\t{a}\n");
        }
        if let Some((n, t)) = &st.notice {
            out += &format!("notice\t{n}\t{}\n", t.replace(['\t', '\n'], " "));
        }
        if let Some(n) = &st.suggest {
            out += &format!("suggest\t{n}\n");
        }
        for c in st.codes.iter().filter(|c| c.by.is_none() && !c.expired()) {
            out += &format!("code\t{}\t{}\t{}\n", hex(&c.token), c.made.elapsed().as_secs(), c.text);
        }
        if let Some(b) = &st.batch {
            let now = rc_ident::proof::unix_now();
            out += &format!(
                "batch\t{}\t{}\t{}\t{}\n",
                b.enrolled.len(),
                b.max_devices,
                b.remaining_secs(now),
                b.is_usable(now) as u8,
            );
        }
        let open = sh.lobby_open(&st);
        let mut rows: Vec<String> = Vec::new();
        for d in st.store.listed() {
            rows.push(row(&st, &d.id, true, d.auto_accept, &self.sh.shown_name(&st, &d.id)));
        }
        for (id, p) in &st.peers {
            if st.store.get(id).is_some() || st.store.is_forgotten(id) || !open {
                continue;
            }
            let shown = match p.met {
                Some(Met::Code) => !matches!(p.status, Status::Refused(_)),
                Some(Met::Lan) => sh.lan_open(&st) && p.lan_active(),
                None => false,
            };
            if shown {
                rows.push(row(&st, id, false, false, &self.sh.shown_name(&st, id)));
            }
        }
        for r in rows {
            out += &r;
        }
        #[cfg(win_mac_desktop)]
        if sh.privacy.is_recovering() {
            out += "vdisplay-recovery\n";
        }
        #[cfg(win_mac_desktop)]
        if let Some(vd) = &sh.vdisplay {
            let (state, err) = format_driver_state(&vd.driver_state(false));
            let (lw, lh, lhz) = vd.last_local_spec();
            out += &format!("vdriver\t{state}\t{lw}\t{lh}\t{lhz}\t{err}\n");
            for d in vd.list() {
                out += &format_vdisp_row(&d);
            }
        }
        out
    }

}

#[cfg(win_mac_desktop)]
impl Node {
    fn vdisplay_mgr(&self) -> Result<&crate::vdisplay::VirtualDisplayManager> {
        self.sh
            .vdisplay
            .as_ref()
            .ok_or_else(|| anyhow!("virtual display manager is disabled on this node"))
    }

    fn vdisplay_status(&self) -> Result<String> {
        let vd = self.vdisplay_mgr()?;
        let (state, err) = format_driver_state(&vd.driver_state(true));
        let count = vd.list().len();
        let (lw, lh, lhz) = vd.last_local_spec();
        Ok(format!("{state}\t{count}\t{lw}\t{lh}\t{lhz}\t{err}"))
    }

    fn vdisplay_list(&self) -> Result<String> {
        let vd = self.vdisplay_mgr()?;
        let mut out = String::new();
        for d in vd.list() {
            out += &format_vdisp_row(&d);
        }
        Ok(out)
    }

    fn vdisplay_add(&self, w: u16, h: u16, hz: u16) -> Result<String> {
        let vd = self.vdisplay_mgr()?;
        let info = self.sh.privacy.create_local_display(vd, w, h, hz)?;
        Ok(format!(
            "{}\t{}\t{}\t{}\t{}\t{}",
            info.slot, info.id, info.device_name, info.width, info.height, info.hz
        ))
    }

    fn vdisplay_close(&self, target: &str) -> Result<String> {
        let vd = self.vdisplay_mgr()?;
        let target = target.trim();
        if target.is_empty() {
            return Err(anyhow!("missing virtual display slot or id"));
        }
        let removed = if let Ok(slot) = target.parse::<u8>() {
            self.sh.privacy.close_display_by_slot(vd, slot)?
        } else {
            self.sh.privacy.close_local_display(vd, target)?
        };
        Ok(format!("{}\t{}", removed.slot, removed.id))
    }

    fn vdisplay_install(&self) -> Result<String> {
        let vd = self.vdisplay_mgr()?;
        vd.install_driver()?;
        Ok(String::new())
    }

    fn vdisplay_uninstall(&self) -> Result<String> {
        let vd = self.vdisplay_mgr()?;
        vd.uninstall_driver()?;
        Ok(String::new())
    }

}

impl Node {
    fn format_admin_res(&self, r: Result<String>) -> String {
        match r {
            Ok(body) => format!("ok\n{body}"),
            Err(e) => format!("err\t{}\n", format!("{e:#}").replace(['\t', '\n'], " ")),
        }
    }

    fn ensure_term_proxy(&self) -> Result<String> {
        let mut guard = self.sh.term_proxy.lock().unwrap();
        if let Some((addr, token)) = *guard {
            return Ok(format!("{addr}\t{}", term::encode_hex_32(&token)));
        }
        let mut token = [0u8; 32];
        getrandom::fill(&mut token).map_err(|e| anyhow!("getrandom: {e}"))?;
        let listener = self
            .sh
            .rt
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .context("bind term-proxy")?;
        let addr = listener.local_addr()?;
        *guard = Some((addr, token));
        let sh = self.sh.clone();
        self.sh.rt.spawn(async move {
            term_proxy_loop(sh, listener, token).await;
        });
        // Periodic idle evictor for pooled term connections (3 min idle TTL).
        let sh_reap = self.sh.clone();
        self.sh.rt.spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(60));
            loop {
                tick.tick().await;
                if sh_reap.is_stopped() {
                    return;
                }
                let mut pool = sh_reap.term_pool.lock().await;
                pool.retain(|_, (conn, last)| {
                    let alive = conn.close_reason().is_none() && last.elapsed() < Duration::from_secs(180);
                    if !alive {
                        conn.close(0u32.into(), b"idle");
                    }
                    alive
                });
            }
        });
        Ok(format!("{addr}\t{}", term::encode_hex_32(&token)))
    }

    fn admin_call(&self, id: EndpointId, kind: u8, payload: String, wait: Duration) -> Result<String> {
        let conn = {
            let st = self.sh.st.lock().unwrap();
            let peer = st.peers.get(&id);
            if matches!(kind, proto::ADMIN_CHECK_UPDATE | proto::ADMIN_TRIGGER_UPDATE)
                && !peer.is_some_and(|p| p.platform == proto::PLATFORM_WINDOWS && !p.phone)
            {
                return Err(anyhow!("{}", crate::i18n::tr("仅支持远程升级 Windows 设备", "Only Windows targets support remote update")));
            }
            peer.and_then(|p| p.conn.as_ref().filter(|c| c.close_reason().is_none()).cloned())
        }
        .ok_or_else(|| anyhow!("{}", crate::i18n::tr("目标设备当前不在线", "Target device is offline")))?;
        let (ok, resp) = self.sh.rt.block_on(meet::ask_admin(&conn, kind, payload, wait))?;
        if ok {
            Ok(resp)
        } else {
            Err(anyhow!("{resp}"))
        }
    }
}

impl Shared {
    fn admin_config_text(&self) -> String {
        let st = self.st.lock().unwrap();
        let s = &st.settings;
        let mut out = String::new();
        out += &format!("version={}\n", crate::release::APP_VERSION);
        out += &format!("service={}\n", self.opts.service as u8);
        out += &format!("name={}\n", clean(&s.name));
        out += &format!("shown_name={}\n", s.shown_name());
        for r in &s.relays {
            out += &format!("relay={}\n", url_list(r));
        }
        out += &format!("relay_primary={}\n", s.primary as u8);
        out += &format!("public_relays={}\n", s.public_relays as u8);
        out += &format!("lan_visible={}\n", s.lan_visible as u8);
        out += &format!("boot_online={}\n", s.boot_online as u8);
        out += &format!("lock_control={}\n", s.lock_control as u8);
        out += &format!("stay_awake={}\n", s.stay_awake as u8);
        out += &format!("host_only={}\n", s.host_only as u8);
        #[cfg(win_mac_desktop)]
        if let Some(dir) = self.opts.key.parent()
            && let Some(res) = crate::update::read_update_result(dir)
        {
            out += &format!("update_target={}\n", res.target_version);
            out += &format!("update_status={}\n", res.status);
            if let Some(attempt) = res.attempt_id {
                out += &format!("update_attempt={attempt}\n");
            }
            if !res.error.is_empty() {
                out += &format!("update_error={}\n", res.error);
            }
        }
        out
    }

    async fn apply_admin_config(self: &Arc<Self>, from: EndpointId, payload: &str) -> Result<String> {
        // Decode first, then authorize and commit the entire request under one lock.
        let mut relay_codes = Vec::new();
        for line in payload.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            if k.trim() != "relay_code" || v.trim().is_empty() { continue; }
            let urls = RelayCode::decode(v.trim()).context("invalid relay code")?.urls;
            if urls.is_empty() { bail!("relay code has no valid URLs"); }
            relay_codes.push(urls);
        }
        let unlocked = hosting::unlock_check(self, Access::AdminWrite).await;
        {
            let mut st = self.st.lock().unwrap();
            ensure_admin_write(&st, from, unlocked)?;
            let mut clear_relays = false;
            let before = relays_of(&st.settings, &st.relay_active);
            #[cfg(win_mac_desktop)]
            let before_boot = st.settings.boot_online;
            for line in payload.lines() {
                let Some((k, v)) = line.split_once('=') else { continue };
                let v = v.trim();
                match k.trim() {
                    "name" => st.settings.name = clean(v),
                    "public_relays" => st.settings.public_relays = v != "0" && v != "false",
                    "lan_visible" => st.settings.lan_visible = v != "0" && v != "false",
                    "boot_online" => st.settings.boot_online = v != "0" && v != "false",
                    "lock_control" => st.settings.lock_control = v != "0" && v != "false",
                    "stay_awake" => st.settings.stay_awake = v != "0" && v != "false",
                    "host_only" => st.settings.host_only = v == "1" || v == "true",
                    "relay_primary" => st.settings.primary = v == "1" || v == "true",
                    "clear_relays" if v == "1" || v == "true" => clear_relays = true,
                    "relay" => {
                        let urls = relay_urls(v);
                        if !urls.is_empty() && !st.settings.relays.iter().flatten().any(|u| urls.contains(u)) {
                            st.settings.relays.push(urls);
                        }
                    }
                    _ => {}
                }
            }
            if clear_relays {
                st.settings.relays.clear();
                st.settings.primary = false;
            }
            for urls in relay_codes {
                rc_relay::tls::learn_all(&urls);
                if !st.settings.relays.iter().flatten().any(|u| urls.contains(u)) {
                    st.settings.relays.push(urls);
                }
            }
            #[cfg(win_mac_desktop)]
            crate::power::STAY_AWAKE.store(st.settings.stay_awake, std::sync::atomic::Ordering::SeqCst);
            #[cfg(win_mac_desktop)]
            if self.opts.service
                && before_boot != st.settings.boot_online
                && let Err(e) = crate::install::set_auto_start(st.settings.boot_online)
            {
                log!("remote admin set_auto_start: {e:#}");
            }
            self.settings_changed(&mut st, before);
        }
        Ok(self.admin_config_text())
    }

    #[cfg(windows)]
    fn ensure_update_idle(&self, st: &St, from: EndpointId) -> Result<()> {
        ensure_admin_write(st, from, hosting::desktop_unlocked)?;
        let controller = st.hosting.as_ref().filter(|h| h.uses != 0).map(|h| h.id);
        let owner = controller.filter(|id| *id == from).map(|id| id.to_string());
        let files = self.files.connections.lock().unwrap().len();
        check_update_idle(st.active_terms, files, controller, from, self.privacy.blocks_remote_update(owner.as_deref()))
    }

    #[cfg(windows)]
    async fn trigger_update(self: &Arc<Self>, from: EndpointId, controller_version: &str) -> Result<String> {
        let _permit = self.pending_update.try_acquire()
            .map_err(|_| anyhow!("{}", crate::i18n::tr("更新正在进行", "An update is already in progress")))?;
        self.ensure_update_idle(&self.st.lock().unwrap(), from)?;
        let svc = self.opts.service;
        crate::update::can_apply_unattended(svc)?;
        let manifest = match crate::update::check().await? {
            crate::update::CheckResult::UpToDate { current } => return Ok(format!("up_to_date\t{current}")),
            crate::update::CheckResult::Available(m) => m,
        };
        // A newer release may have appeared after the controller's preflight.
        crate::update::check_controller_version(controller_version, &manifest.version)?;
        self.ensure_update_idle(&self.st.lock().unwrap(), from)?;
        let stage = crate::update::download_and_stage(&manifest, |_, _| {}).await?;
        let next_ver = manifest.version.trim().trim_start_matches('v');
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).map_err(|e| anyhow!("update receipt: {e}"))?;
        let attempt = hex(&nonce);
        {
            // Downloads do not block sessions. Serialize only the final busy
            // check and successful handoff with admission, including pooled streams.
            let st = self.st.lock().unwrap();
            self.ensure_update_idle(&st, from)?;
            crate::update::spawn_apply_for_attempt(
                &stage, svc, !svc || self.lobby_open(&st), Some(next_ver), self.opts.key.parent(), Some(&attempt),
            )?;
            self.pending_update.close();
        }
        let node = Node { sh: self.clone() };
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(250)).await;
            node.stop_for_handoff().await;
            crate::goaway::done();
            std::process::exit(0);
        });
        Ok(format!("updating\t{next_ver}\t{attempt}"))
    }

    pub(super) async fn handle_admin(self: &Arc<Self>, from: EndpointId, kind: u8, payload: String) -> Msg {
        let authorized = {
            let st = self.st.lock().unwrap();
            st.store.get(&from).is_some_and(|d| d.auto_accept)
        };
        if !authorized {
            return Msg::AdminResp {
                ok: false,
                payload: crate::i18n::tr(
                    "无权限：仅允许「我的电脑」（免确认）设备执行远程管理",
                    "Unauthorized: only auto-accept (My PC) controllers may run remote management",
                )
                .into(),
            };
        }
        match kind {
            proto::ADMIN_GET_CONFIG => Msg::AdminResp { ok: true, payload: self.admin_config_text() },
            proto::ADMIN_SET_CONFIG => match self.apply_admin_config(from, &payload).await {
                Ok(cfg) => Msg::AdminResp { ok: true, payload: cfg },
                Err(e) => Msg::AdminResp { ok: false, payload: format!("{e:#}") },
            },
            #[cfg(not(windows))]
            proto::ADMIN_CHECK_UPDATE | proto::ADMIN_TRIGGER_UPDATE => {
                Msg::AdminResp { ok: false, payload: "Remote self-update is available only on Windows".into() }
            }
            #[cfg(windows)]
            proto::ADMIN_CHECK_UPDATE => match crate::update::check().await {
                Ok(crate::update::CheckResult::UpToDate { current }) => {
                    Msg::AdminResp { ok: true, payload: format!("up_to_date\t{current}") }
                }
                Ok(crate::update::CheckResult::Available(m)) => {
                    let note = m.notes.lines().next().unwrap_or("").trim();
                    Msg::AdminResp { ok: true, payload: format!("available\t{}\t{note}", m.version) }
                }
                Err(e) => Msg::AdminResp { ok: false, payload: format!("{e:#}") },
            },
            #[cfg(windows)]
            proto::ADMIN_TRIGGER_UPDATE => match self.trigger_update(from, &payload).await {
                Ok(reply) => Msg::AdminResp { ok: true, payload: reply },
                Err(e) => Msg::AdminResp { ok: false, payload: format!("{e:#}") },
            },
            _ => Msg::AdminResp { ok: false, payload: format!("unknown admin kind {kind}") },
        }
    }
}

fn ensure_admin_write(st: &St, from: EndpointId, unlocked: impl FnOnce() -> bool) -> Result<()> {
    hosting::check_access(st, &from, Access::AdminWrite, unlocked).map_err(|_| anyhow!("{}", crate::i18n::tr(
        "无权限：设备授权已撤销或锁屏策略禁止远程管理",
        "Remote management denied: device permission revoked or screen lock policy",
    )))
}

#[cfg(windows)]
fn check_update_idle(terms: usize, files: usize, controller: Option<EndpointId>, from: EndpointId, privacy_busy: bool) -> Result<()> {
    use crate::i18n::tr;
    if terms != 0 || files != 0 {
        return Err(anyhow!("{}", tr("设备正忙：终端或文件会话仍在使用", "Device busy: terminal or file session active")));
    }
    if privacy_busy {
        return Err(anyhow!("{}", tr("设备正忙：隐私屏正在使用或恢复", "Device busy: privacy screen in use or restoring")));
    }
    if controller.is_some_and(|id| id != from) {
        return Err(anyhow!("{}", tr("设备正忙：其他设备正在控制", "Device busy: another controller is connected")));
    }
    Ok(())
}

#[cfg(all(test, windows))]
#[test]
fn update_only_interrupts_requesters_own_desktop() {
    let me = iroh::SecretKey::from_bytes(&[11; 32]).public();
    let other = iroh::SecretKey::from_bytes(&[12; 32]).public();
    assert!(check_update_idle(0, 0, None, me, false).is_ok());
    assert!(check_update_idle(0, 0, Some(me), me, false).is_ok());
    assert!(check_update_idle(1, 0, Some(me), me, false).is_err());
    assert!(check_update_idle(1, 0, None, me, false).is_err());
    assert!(check_update_idle(0, 1, None, me, false).is_err());
    assert!(check_update_idle(0, 1, Some(me), me, false).is_err());
    assert!(check_update_idle(0, 0, Some(other), me, false).is_err());
    assert!(check_update_idle(0, 0, None, me, true).is_err());
    assert!(check_update_idle(0, 0, Some(me), me, true).is_err());
}

#[cfg(win_mac_desktop)]
fn format_driver_state(s: &crate::vdisplay::DriverState) -> (&'static str, String) {
    match s {
        crate::vdisplay::DriverState::Installed => ("installed", String::new()),
        crate::vdisplay::DriverState::NotInstalled => ("not_installed", String::new()),
        crate::vdisplay::DriverState::Installing => ("installing", String::new()),
        crate::vdisplay::DriverState::Failed(msg) => ("failed", msg.replace(['\t', '\r', '\n'], " ")),
    }
}

#[cfg(win_mac_desktop)]
fn format_vdisp_row(d: &crate::vdisplay::VirtualDisplayInfo) -> String {
    let (src_kind, src_name) = match &d.source {
        crate::vdisplay::DisplaySource::Local => ("local", String::new()),
        crate::vdisplay::DisplaySource::Remote { peer_name, .. } => {
            ("remote", peer_name.replace(['\t', '\r', '\n'], " "))
        }
    };
    let expires = d.expires_in_secs().map(|s| s.to_string()).unwrap_or_default();
    format!(
        "vdisp\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
        d.slot,
        d.id,
        d.device_name,
        d.width,
        d.height,
        d.hz,
        d.dpi_percent,
        d.kind.as_str(),
        src_kind,
        src_name,
        expires,
    )
}

/// One `dev` line of the snapshot.
fn row(st: &St, id: &EndpointId, listed: bool, auto: bool, name: &str) -> String {
    let p = st.peers.get(id);
    let (status, rtt, path) = match p.map_or(Status::Checking, |p| p.status) {
        Status::Checking => ("checking".to_string(), 0.0, 0),
        Status::Online { rtt_ms, path } => ("online".to_string(), rtt_ms, path.code()),
        Status::Offline => ("offline".to_string(), 0.0, 0),
        Status::Unreachable => ("unreachable".to_string(), 0.0, 0),
        Status::Refused(r) => (format!("refused:{r}"), 0.0, 0),
    };
    let met = match p.and_then(|p| p.met) {
        Some(Met::Lan) => "lan",
        Some(Met::Code) => "code",
        None => "-",
    };
    let lan = p.is_some_and(|p| p.on_lan()) as u8;
    let ask = match p.map_or(Ask::None, |p| p.ask) {
        Ask::Out => "out",
        Ask::In => "in",
        Ask::None => "-",
    };
    let phone = (st.store.get(id).is_some_and(|d| d.phone) || p.is_some_and(|p| p.phone)) as u8;
    let form = p
        .map(|p| p.form)
        .filter(|&f| f != proto::FORM_UNKNOWN)
        .or_else(|| st.store.get(id).map(|d| d.form))
        .unwrap_or(proto::FORM_UNKNOWN);
    let version = p.map(|p| p.version.as_str()).unwrap_or("");
    let platform = p.map(|p| p.platform).filter(|&platform| platform != proto::PLATFORM_PC)
        .or_else(|| st.store.get(id).map(|d| d.platform)).unwrap_or(proto::PLATFORM_PC);
    format!("dev\t{id}\t{}\t{}\t{met}\t{status}\t{rtt:.1}\t{path}\t{lan}\t{name}\t{ask}\t{phone}\t{form}\t{version}\t{platform}\n", listed as u8, auto as u8)
}

/// The pipe the lobby uses to reach the node in the service's helper.
pub const PIPE: &str = r"\\.\pipe\remote-control-node";

/// The pipe of a node without the service (in the lobby or `host`) in
/// Windows session `session`, for `remote-control ctl`.
fn user_pipe(session: u32) -> String {
    format!(r"\\.\pipe\remote-control-node-s{session}")
}

/// `RC_NODE_PIPE` (tests): a second node with its own device key next to
/// the usual one serves, and `ctl` calls, only this pipe.
fn test_pipe() -> Option<String> {
    std::env::var("RC_NODE_PIPE").ok().filter(|p| !p.is_empty())
}

#[cfg(windows)]
pub(super) fn my_session() -> u32 {
    let mut s = 0u32;
    unsafe {
        let _ = windows::Win32::System::RemoteDesktop::ProcessIdToSessionId(
            windows::Win32::System::Threading::GetCurrentProcessId(),
            &mut s,
        );
    }
    s
}

/// Unix: one node per user; the user id names its socket.
#[cfg(unix)]
fn my_session() -> u32 {
    unsafe { libc::getuid() }
}

#[cfg(target_os = "linux")]
pub(super) fn listen() -> Result<crate::pipe::Listener> {
    let name = test_pipe().unwrap_or_else(|| user_pipe(my_session()));
    crate::pipe::listen(&name)
}

#[cfg(win_mac_desktop)]
/// Serves `node.request` on its pipe: the service's to the user signed in
/// on the helper's session, else this session's to this user only.
pub fn serve_pipe(node: &Node) {
    let n = node.clone();
    let (name, access) = if let Some(p) = test_pipe() {
        (p, crate::pipe::Access::Owner)
    } else if node.sh.opts.service {
        (PIPE.to_string(), crate::pipe::Access::SessionUser)
    } else {
        (user_pipe(my_session()), crate::pipe::Access::Owner)
    };
    let r = std::thread::Builder::new().name("node-pipe".into()).spawn(move || {
        let r = crate::pipe::serve(&name, access, move |req| n.request(req));
        log!("node pipe {name}: {r:?}");
    });
    if let Err(e) = r {
        log!("node pipe thread: {e}");
    }
}

/// One request to the running node: the service's, else the one in this
/// session (or, from a session without a desktop such as ssh, the console's).
pub fn call(req: &str) -> Result<String> {
    let wait = Duration::from_secs(2);
    if let Some(p) = test_pipe() {
        return crate::pipe::call(&p, req, wait);
    }
    if let Ok(a) = crate::pipe::call(PIPE, req, wait) {
        return Ok(a);
    }
    #[allow(unused_mut)]
    let mut sessions = vec![my_session()];
    #[cfg(windows)]
    {
        let console = unsafe { windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId() };
        if !sessions.contains(&console) {
            sessions.push(console);
        }
    }
    let mut last = anyhow!("no remote-control is running");
    for s in sessions {
        match crate::pipe::call(&user_pipe(s), req, wait) {
            Ok(a) => return Ok(a),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// One request to the node whose settings are this user's: the service's,
/// else the one in this Windows session, never another session's.
#[cfg(win_mac_desktop)]
pub fn call_here(req: &str) -> Result<String> {
    call_here_with_wait(req, Duration::from_secs(2))
}

/// Like [`call_here`], with a custom pipe connect/reply timeout.
#[cfg(win_mac_desktop)]
pub fn call_here_with_wait(req: &str, wait: Duration) -> Result<String> {
    if let Some(p) = test_pipe() {
        return crate::pipe::call(&p, req, wait);
    }
    crate::pipe::call(PIPE, req, wait).or_else(|_| crate::pipe::call(&user_pipe(my_session()), req, wait))
}
