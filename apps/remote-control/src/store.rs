//! The device list and the settings, kept as small text files next to the
//! device key (`devices.txt`, `settings.txt`). Temporary devices (met on the
//! LAN or with a connection code and not trusted) are never written here.

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow};
use iroh::{EndpointId, RelayUrl};
use rc_proto::proto;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub id: EndpointId,
    /// What its card shows; the user may change it.
    pub name: String,
    /// It may control this computer without asking ("my computer"); off for
    /// a trusted device, which gets a confirmation each time.
    pub auto_accept: bool,
    /// The addresses of its home relay when last heard from (its own relay,
    /// one address per IP family, or a public one).
    pub relays: Vec<RelayUrl>,
    /// Where it was last reached directly.
    pub addrs: Vec<SocketAddr>,
    /// Deleted here, kept until the other side has been told.
    pub forgotten: bool,
    /// Added here, the other side not told yet.
    pub tell: bool,
    /// It said it is a mobile device (phone or tablet); false for a computer.
    pub phone: bool,
    /// Last explicit platform advertised by this device; generic PC is unknown.
    pub platform: u8,
    /// Hardware form factor (`rc_proto::proto::FORM_*`: 0 = unknown, 1 = desktop, 2 = laptop, 3 = phone, 4 = tablet).
    pub form: u8,
}

impl Device {
    pub fn new(id: EndpointId) -> Device {
        Device { id, name: String::new(), auto_accept: false, relays: Vec::new(), addrs: Vec::new(), forgotten: false, tell: false, phone: false, platform: proto::PLATFORM_PC, form: 0 }
    }
}

pub struct Store {
    path: PathBuf,
    pub devices: Vec<Device>,
}

/// A lobby owns the data directory, not a particular device key. Resolve
/// only the parent: the key may not exist yet, or be a symlink elsewhere.
pub(crate) fn data_dir(key: &Path) -> PathBuf {
    use std::path::Component;

    let dir = key.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    if let Ok(base) = std::fs::canonicalize(dir) { return base; }

    let path = std::env::current_dir().map_or_else(|_| dir.to_owned(), |cwd| cwd.join(dir));
    for parent in path.ancestors().skip(1) {
        let Ok(mut base) = std::fs::canonicalize(parent) else { continue; };
        // Once ".." consumes the missing tail, the next entry may be a symlink again.
        let mut tail = Vec::new();
        for part in path.strip_prefix(parent).unwrap().components() {
            match part {
                Component::ParentDir => {
                    if tail.pop().is_none() { base.pop(); }
                }
                Component::Normal(c) => {
                    if tail.is_empty() && let Ok(dir) = base.join(c).canonicalize() {
                        base = dir;
                    } else {
                        tail.push(c);
                    }
                }
                _ => {}
            }
        }
        base.extend(tail);
        return base;
    }
    path
}

pub fn devices_path(key: &Path) -> PathBuf {
    data_dir(key).join("devices.txt")
}

#[path = "hotkeys.rs"]
pub(crate) mod hotkeys;

pub fn settings_path(key: &Path) -> PathBuf {
    data_dir(key).join("settings.txt")
}

const HEADER: &str = "# remote-control devices v2: id, flags (a = may control without asking, f = deleted, other side not told yet, t = added, other side not told yet, p = a phone, W/M/L/A = Windows/macOS/Linux/Android), name, relay addresses, addresses";

/// Names go in a tab-separated line.
pub fn clean(name: &str) -> String {
    name.chars().map(|c| if c.is_control() { ' ' } else { c }).collect::<String>().trim().chars().take(64).collect()
}

pub fn write_atomic(path: &Path, content: &[u8]) -> Result<()> {
    write_atomic_with(path, content, std::fs::OpenOptions::new().write(true).create(true).truncate(true))
}

pub(crate) fn write_atomic_with(path: &Path, content: &[u8], options: &std::fs::OpenOptions) -> Result<()> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
    {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("data");
    let tmp = path.with_file_name(format!(".{name}.{}.{n}.tmp", std::process::id()));
    let mut f = options.open(&tmp).with_context(|| format!("create {}", tmp.display()))?;
    let res = (|| -> Result<()> {
        f.write_all(content).with_context(|| format!("write {}", tmp.display()))?;
        f.sync_all().with_context(|| format!("sync {}", tmp.display()))?;
        drop(f);
        let mut delay_ms = 5u64;
        for attempt in 0..6 {
            match std::fs::rename(&tmp, path) {
                Ok(()) => return Ok(()),
                Err(e)
                    if attempt < 5
                        && (e.kind() == std::io::ErrorKind::PermissionDenied
                            || matches!(e.raw_os_error(), Some(5 | 32))) =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                    delay_ms = (delay_ms * 2).min(80);
                }
                Err(e) => return Err(e).with_context(|| format!("write {}", path.display())),
            }
        }
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Serialize a read-modify-write across threads and processes using the
/// companion lock, which survives atomic replacement of the data file.
#[cfg(any(windows, test, win_mac_desktop))]
pub fn update_locked<F>(path: &Path, f: F) -> Result<()>
where
    F: FnOnce(Option<&str>) -> Option<Vec<u8>>,
{
    with_file_lock(path, || {
        let current = std::fs::read_to_string(path).ok();
        if let Some(next) = f(current.as_deref()) {
            write_atomic(path, &next)?;
        }
        Ok(())
    })
}

#[cfg(unix)]
fn with_file_lock<T>(path: &Path, f: impl FnOnce() -> Result<T>) -> Result<T> {
    use std::os::fd::AsRawFd;

    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
    {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("data");
    let lock_path = path.with_file_name(format!(".{name}.lock"));
    let lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("open lock {}", lock_path.display()))?;
    // Released when `lock_file` is closed at the end of this function.
    if unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| format!("lock {}", lock_path.display()));
    }
    f()
}

#[cfg(windows)]
fn with_file_lock<T>(path: &Path, f: impl FnOnce() -> Result<T>) -> Result<T> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{LOCKFILE_EXCLUSIVE_LOCK, LockFileEx, UnlockFileEx},
        System::IO::OVERLAPPED,
    };

    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
    {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("data");
    let lock_path = path.with_file_name(format!(".{name}.lock"));
    let lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("open lock {}", lock_path.display()))?;
    let handle = HANDLE(lock_file.as_raw_handle() as *mut _);
    let mut overlapped = OVERLAPPED::default();
    unsafe {
        LockFileEx(handle, LOCKFILE_EXCLUSIVE_LOCK, None, u32::MAX, u32::MAX, &mut overlapped)
            .with_context(|| format!("lock {}", lock_path.display()))?;
    }
    struct UnlockGuard {
        _file: std::fs::File,
        handle: HANDLE,
    }
    impl Drop for UnlockGuard {
        fn drop(&mut self) {
            let mut ov = OVERLAPPED::default();
            unsafe {
                let _ = UnlockFileEx(self.handle, None, u32::MAX, u32::MAX, &mut ov);
            }
        }
    }
    let _guard = UnlockGuard { _file: lock_file, handle };
    f()
}

fn addrs(field: Option<&str>) -> Vec<SocketAddr> {
    field.map_or(Vec::new(), |a| a.split(',').filter_map(|s| s.trim().parse().ok()).collect())
}

/// Relay URLs separated by commas or spaces, bad ones left out. Their
/// certificate pins (see `rc_relay::tls`) are trusted from now on.
pub fn relay_urls(field: &str) -> Vec<RelayUrl> {
    let mut v: Vec<RelayUrl> = Vec::new();
    for u in field.split([',', ' ']).filter_map(|s| s.trim().parse::<RelayUrl>().ok()) {
        if !v.contains(&u) {
            v.push(u);
        }
    }
    rc_relay::tls::learn_all(&v);
    v
}

pub fn url_list(urls: &[RelayUrl]) -> String {
    urls.iter().map(|u| u.to_string()).collect::<Vec<_>>().join(",")
}

impl Store {
    /// A missing file is an empty list. A list from before v2 (phase 1
    /// pairing) is read as: paired to control this computer = my computer,
    /// other paired devices = trusted; the services' own ids are dropped
    /// (a service now uses its computer's device key).
    pub fn load(path: &Path) -> Result<Store> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::empty(path)),
            Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
        };
        let mut devices = Vec::new();
        let v2 = text.starts_with("# remote-control devices v2");
        for line in text.lines().filter(|l| !l.trim().is_empty() && !l.starts_with('#')) {
            let f: Vec<&str> = line.split('\t').collect();
            let id: EndpointId =
                f[0].trim().parse().map_err(|e| anyhow!("{}: bad id {}: {e}", path.display(), f[0]))?;
            let flags = f.get(1).copied().unwrap_or("");
            let name = f.get(2).map_or(String::new(), |n| clean(n));
            let d = if v2 {
                let mut platforms = flags.chars().filter_map(|c| match c {
                    'W' => Some(proto::PLATFORM_WINDOWS),
                    'M' => Some(proto::PLATFORM_MACOS),
                    'L' => Some(proto::PLATFORM_LINUX),
                    'A' => Some(proto::PLATFORM_ANDROID),
                    _ => None,
                });
                let platform = match (platforms.next(), platforms.next()) {
                    (Some(platform), None) => platform,
                    _ => proto::PLATFORM_PC,
                };
                let form = if flags.contains('T') {
                    rc_proto::proto::FORM_TABLET
                } else if flags.contains('P') {
                    rc_proto::proto::FORM_PHONE
                } else if flags.contains('l') {
                    rc_proto::proto::FORM_LAPTOP
                } else if flags.contains('d') {
                    rc_proto::proto::FORM_DESKTOP
                } else {
                    rc_proto::proto::FORM_UNKNOWN
                };
                Device {
                    id,
                    name,
                    auto_accept: flags.contains('a'),
                    relays: relay_urls(f.get(3).copied().unwrap_or("")),
                    addrs: addrs(f.get(4).copied()),
                    forgotten: flags.contains('f'),
                    tell: flags.contains('t'),
                    phone: flags.contains('p') || proto::is_mobile(platform, form),
                    platform,
                    form,
                }
            } else {
                if flags.contains('s') {
                    continue;
                }
                Device { name, auto_accept: flags.contains('c'), addrs: addrs(f.get(3).copied()), ..Device::new(id) }
            };
            if !devices.iter().any(|x: &Device| x.id == id) {
                devices.push(d);
            }
        }
        Ok(Store { path: path.to_path_buf(), devices })
    }

    /// An empty list that saves to `path`.
    pub fn empty(path: &Path) -> Store {
        Store { path: path.to_path_buf(), devices: Vec::new() }
    }

    pub fn save(&self) -> Result<()> {
        let mut text = format!("{HEADER}\n");
        for d in &self.devices {
            let form_flag = match d.form {
                rc_proto::proto::FORM_DESKTOP => "d",
                rc_proto::proto::FORM_LAPTOP => "l",
                rc_proto::proto::FORM_PHONE => "P",
                rc_proto::proto::FORM_TABLET => "T",
                _ => "",
            };
            let platform_flag = match d.platform {
                proto::PLATFORM_WINDOWS => "W",
                proto::PLATFORM_MACOS => "M",
                proto::PLATFORM_LINUX => "L",
                proto::PLATFORM_ANDROID => "A",
                _ => "",
            };
            let is_mobile = d.phone || proto::is_mobile(d.platform, d.form);
            let flags = format!(
                "{}{}{}{}{form_flag}{platform_flag}",
                if d.auto_accept { "a" } else { "" },
                if d.forgotten { "f" } else { "" },
                if d.tell { "t" } else { "" },
                if is_mobile { "p" } else { "" },
            );
            let addrs: Vec<String> = d.addrs.iter().map(|a| a.to_string()).collect();
            let relay = url_list(&d.relays);
            text += &format!("{}\t{flags}\t{}\t{relay}\t{}\n", d.id, clean(&d.name), addrs.join(","));
        }
        write_atomic(&self.path, text.as_bytes())
    }

    /// A device in the list (deleted ones are not).
    pub fn get(&self, id: &EndpointId) -> Option<&Device> {
        self.devices.iter().find(|d| d.id == *id && !d.forgotten)
    }

    pub fn get_mut(&mut self, id: &EndpointId) -> Option<&mut Device> {
        self.devices.iter_mut().find(|d| d.id == *id && !d.forgotten)
    }

    /// Whether `id` was deleted here and has not been told yet.
    pub fn is_forgotten(&self, id: &EndpointId) -> bool {
        self.devices.iter().any(|d| d.id == *id && d.forgotten)
    }

    /// Puts `id` in the list (back, if it was deleted) and returns it.
    pub fn add(&mut self, id: EndpointId) -> &mut Device {
        let i = match self.devices.iter().position(|d| d.id == id) {
            Some(i) => {
                if self.devices[i].forgotten {
                    self.devices[i] = Device { name: self.devices[i].name.clone(), ..Device::new(id) };
                }
                i
            }
            None => {
                self.devices.push(Device::new(id));
                self.devices.len() - 1
            }
        };
        &mut self.devices[i]
    }

    /// Deletes `id`, keeping a mark to tell it later. Returns whether it was listed.
    pub fn forget(&mut self, id: &EndpointId) -> bool {
        match self.devices.iter_mut().find(|d| d.id == *id && !d.forgotten) {
            Some(d) => {
                d.forgotten = true;
                d.auto_accept = false;
                d.tell = false;
                true
            }
            None => false,
        }
    }

    /// Removes every trace of `id` (the other side knows, or deleted us first).
    pub fn remove(&mut self, id: &EndpointId) -> bool {
        let before = self.devices.len();
        self.devices.retain(|d| d.id != *id);
        self.devices.len() != before
    }

    pub fn listed(&self) -> impl Iterator<Item = &Device> {
        self.devices.iter().filter(|d| !d.forgotten)
    }
}

/// Settings. Unknown lines are left out; missing values take defaults.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// Shown to other devices; empty = the computer name.
    pub name: String,
    /// This computer's own (self-hosted) relays, each with its addresses
    /// (an IPv4 and an IPv6 one, or a name).
    pub relays: Vec<Vec<RelayUrl>>,
    /// The first of `relays` is the primary one: it carries the data whenever
    /// a relay does, while it works. Off: every connection takes the best relay.
    pub primary: bool,
    /// Use the free public relays to meet and to find a direct way.
    pub public_relays: bool,
    /// Answer LAN discovery for strangers and accept incoming LAN connections from them.
    pub lan_visible: bool,
    /// Automatically start service when Windows boots.
    pub boot_online: bool,
    /// Allow remote control while the computer is locked.
    pub lock_control: bool,
    /// Prevent computer from sleeping while on mains power.
    pub stay_awake: bool,
    /// UI language preference (auto follows Windows UI language).
    pub language: crate::i18n::LangPref,
    /// UI appearance preference (auto follows Windows app theme).
    pub theme: crate::theme::ThemePref,
    /// Five-axis perceptual color & ambient motion settings.
    pub theme_axes: crate::theme::ThemeAxes,
    /// 只被控: the lobby leaves out every way of controlling other devices.
    pub host_only: bool,
    /// User dismissed the lobby banner suggesting enabling Windows transparency effects.
    pub hide_trans_tip: bool,
    /// Show fleet management & batch deployment UI in Settings and device menus (enabled via `set fleet on`).
    pub fleet_mode: bool,
    /// Allow remote AI / CLI `exec --admin` requests to elevate to Administrator in service mode.
    pub ai_admin: bool,
    /// Mac viewer controlling a PC: ⌘ is sent as Ctrl and ⌃ as the Windows
    /// key (Mac habits: ⌘C copies). Off: the keys go where they sit, ⌘ is the
    /// Windows key and ⌃ is Ctrl. A Mac host always gets ⌘ as ⌘.
    pub cmd_as_ctrl: bool,
    pub file_save_dir: Option<String>,
    pub(crate) hotkeys: hotkeys::Hotkeys,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            name: String::new(),
            relays: Vec::new(),
            primary: false,
            public_relays: true,
            lan_visible: true,
            boot_online: true,
            lock_control: true,
            stay_awake: true,
            language: crate::i18n::LangPref::Auto,
            theme: crate::theme::ThemePref::Auto,
            theme_axes: crate::theme::ThemeAxes::default(),
            host_only: false,
            hide_trans_tip: false,
            fleet_mode: false,
            ai_admin: true,
            cmd_as_ctrl: false,
            file_save_dir: None,
            hotkeys: hotkeys::Hotkeys::default(),
        }
    }
}

impl Settings {
    pub fn load(path: &Path) -> Settings {
        Self::try_load(path).ok().flatten().unwrap_or_default()
    }

    /// A missing profile may be created. A read failure must never turn into
    /// a defaults-only overwrite during an update.
    pub(crate) fn try_load(path: &Path) -> Result<Option<Self>> {
        let mut s = Settings::default();
        // A relay another computer gave this one (older versions): not this
        // computer's own, so it goes; paste the relay's code to use it.
        let mut given: Vec<Vec<RelayUrl>> = Vec::new();
        let mut hotkey_values = hotkeys::Action::ALL.map(|a| Ok(s.hotkeys.get(a)));
        {
            let text = match std::fs::read_to_string(path) {
                Ok(t) => t,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
            };
            for line in text.lines() {
                match line.split_once('=') {
                    Some(("name", v)) => s.name = clean(v),
                    Some(("relay", v)) => {
                        let urls = relay_urls(v);
                        if !urls.is_empty() && !s.relays.iter().flatten().any(|u| urls.contains(u)) {
                            s.relays.push(urls);
                        }
                    }
                    Some(("granted", v)) => given.push(relay_urls(v.split_once(' ').map_or(v, |(u, _)| u))),
                    Some(("public_relays", v)) => s.public_relays = v.trim() != "0",
                    Some(("relay_primary", v)) => s.primary = v.trim() == "1",
                    Some(("lan_visible", v)) => s.lan_visible = v.trim() != "0",
                    Some(("boot_online", v)) => s.boot_online = v.trim() != "0",
                    Some(("lock_control", v)) => s.lock_control = v.trim() != "0",
                    Some(("stay_awake", v)) => s.stay_awake = v.trim() != "0",
                    Some(("language", v)) => s.language = crate::i18n::LangPref::parse(v),
                    Some(("theme", v)) => s.theme = crate::theme::ThemePref::parse(v),
                    Some(("theme_axis", v)) => {
                        if let Some(a) = crate::theme::ThemeAxes::parse(v) {
                            s.theme_axes = a;
                        }
                    }
                    Some(("host_only", v)) => s.host_only = v.trim() == "1",
                    Some(("hide_trans_tip", v)) => s.hide_trans_tip = v.trim() == "1",
                    Some(("fleet_mode", v)) => s.fleet_mode = v.trim() == "1",
                    Some(("ai_admin", v)) => s.ai_admin = v.trim() != "0",
                    Some(("cmd_as_ctrl", v)) => s.cmd_as_ctrl = v.trim() == "1",
                    Some(("file_save_dir", v)) if !v.contains(['\t', '\r', '\0']) && Path::new(v).is_absolute() => {
                        s.file_save_dir = Some(v.to_owned());
                    }
                    Some((key, value)) if key.starts_with("hk_") => {
                        if let Some(action) = hotkeys::Action::ALL.into_iter().find(|a| a.setting() == key) {
                            hotkey_values[action as usize] = hotkeys::Hotkeys::parse_value(value);
                        }
                    }
                    _ => {}
                }
            }
        }
        let [a, b, c, d, e] = hotkey_values;
        let parsed = (|| hotkeys::Hotkeys::new([a?, b?, c?, d?, e?]))();
        match parsed {
            Ok(keys) => s.hotkeys = keys,
            Err(err) => crate::log!("invalid hotkeys in {}: {err}; using defaults", path.display()),
        }
        s.relays.retain(|r| !given.contains(r));
        Ok(Some(s))
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let mut text = format!("name={}\n", clean(&self.name));
        for r in &self.relays {
            text += &format!("relay={}\n", url_list(r));
        }
        text += &format!("relay_primary={}\n", self.primary as u8);
        text += &format!(
            "public_relays={}\nlan_visible={}\nboot_online={}\nlock_control={}\nstay_awake={}\nlanguage={}\ntheme={}\ntheme_axis={}\nhost_only={}\nhide_trans_tip={}\nfleet_mode={}\nai_admin={}\ncmd_as_ctrl={}\n",
            self.public_relays as u8,
            self.lan_visible as u8,
            self.boot_online as u8,
            self.lock_control as u8,
            self.stay_awake as u8,
            self.language.as_str(),
            self.theme.as_str(),
            self.theme_axes.as_str(),
            self.host_only as u8,
            self.hide_trans_tip as u8,
            self.fleet_mode as u8,
            self.ai_admin as u8,
            self.cmd_as_ctrl as u8,
        );
        if let Some(dir) = &self.file_save_dir {
            anyhow::ensure!(!dir.contains(['\t', '\r', '\n', '\0']), "invalid file save directory");
            text += &format!("file_save_dir={dir}\n");
        }
        let defaults = hotkeys::Hotkeys::default();
        for action in hotkeys::Action::ALL {
            let value = self.hotkeys.get(action);
            if value != defaults.get(action) {
                let value = value.map_or_else(|| "-".to_owned(), |h| h.to_string());
                text += &format!("{}={value}\n", action.setting());
            }
        }
        write_atomic(path, text.as_bytes())
    }

    /// The node and each viewer are separate processes. Read under the same
    /// lock as the write and publish the merged state only after it succeeds.
    fn update(path: &Path, merge: impl FnOnce(Option<Self>) -> Self) -> Result<Self> {
        with_file_lock(path, || {
            let next = merge(Self::try_load(path)?);
            next.save(path)?;
            Ok(next)
        })
    }

    pub(crate) fn save_node(&mut self, path: &Path) -> Result<()> {
        // The viewer owns cmd_as_ctrl, including during ordinary lobby saves.
        *self = Self::update(path, |disk| Self {
            cmd_as_ctrl: disk.map_or(self.cmd_as_ctrl, |s| s.cmd_as_ctrl),
            ..self.clone()
        })?;
        Ok(())
    }

    #[cfg(win_mac_desktop)]
    pub(crate) fn save_hotkeys(&mut self, path: &Path, keys: hotkeys::Hotkeys) -> Result<()> {
        let saved = Self::update(path, |disk| Self {
            hotkeys: keys,
            ..disk.unwrap_or_else(|| self.clone())
        })?;
        // Only sync these UI preferences, not unrelated live node policy.
        self.hotkeys = saved.hotkeys;
        self.cmd_as_ctrl = saved.cmd_as_ctrl;
        Ok(())
    }

    #[cfg(all(target_os = "macos", win_mac_desktop))]
    pub(crate) fn save_cmd_as_ctrl(path: &Path, on: bool) -> Result<()> {
        Self::update(path, |disk| Self { cmd_as_ctrl: on, ..disk.unwrap_or_default() })?;
        Ok(())
    }

    /// The name other devices see: the one set here, else the computer name.
    pub fn shown_name(&self) -> String {
        if !self.name.is_empty() {
            return self.name.clone();
        }
        #[cfg(target_os = "macos")]
        {
            static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
            NAME.get_or_init(crate::macsys::computer_name).clone()
        }
        #[cfg(target_os = "linux")]
        {
            // Linux UTS nodenames are at most 64 bytes plus the NUL.
            let mut buf = [0u8; 65];
            // SAFETY: buf is writable for exactly the length passed to gethostname.
            if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0
                && let Ok(raw) = std::ffi::CStr::from_bytes_until_nul(&buf)
                && let Ok(name) = raw.to_str()
            {
                let name = clean(name);
                if !name.is_empty() {
                    return name;
                }
            }
            "Linux".into()
        }
        #[cfg(windows)]
        std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u8) -> EndpointId {
        iroh::SecretKey::from_bytes(&[n; 32]).public()
    }

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rc-store-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn default_name_matches_the_kernel_hostname() {
        let hostname = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
        let name = clean(&hostname);
        assert_eq!(Settings::default().shown_name(), if name.is_empty() { "Linux" } else { &name });
    }

    #[test]
    fn devices_round_trip() {
        let dir = temp("rt");
        let p = devices_path(&dir.join("device.key"));
        let mut s = Store::load(&p).unwrap();
        assert!(s.devices.is_empty());
        {
            let d = s.add(id(1));
            d.name = "书房\t台式机\n".into();
            d.auto_accept = true;
        }
        {
            let d = s.add(id(2));
            d.addrs = vec!["192.168.0.5:51234".parse().unwrap(), "[2001:db8::1]:7".parse().unwrap()];
            d.relays = vec![
                "https://203.0.113.7:7843/?rc-cert=abc".parse().unwrap(),
                "https://[2001:db8::7]:7843/?rc-cert=abc".parse().unwrap(),
            ];
            d.tell = true;
        }
        s.add(id(3));
        assert!(s.forget(&id(3)));
        s.save().unwrap();
        let t = Store::load(&p).unwrap();
        assert_eq!(t.devices[1..], s.devices[1..]);
        assert_eq!(t.get(&id(1)).unwrap().name, "书房 台式机");
        assert!(t.get(&id(1)).unwrap().auto_accept);
        assert!(t.get(&id(3)).is_none() && t.is_forgotten(&id(3)));
        assert_eq!(t.listed().count(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn forget_add_remove() {
        let dir = temp("fr");
        let mut s = Store::load(&devices_path(&dir.join("device.key"))).unwrap();
        s.add(id(4)).auto_accept = true;
        s.get_mut(&id(4)).unwrap().name = "笔记本".into();
        assert!(s.forget(&id(4)));
        assert!(!s.forget(&id(4)));
        assert!(s.get(&id(4)).is_none());
        // Met again: back in the list, without its old rights.
        let d = s.add(id(4));
        assert!(!d.forgotten && !d.auto_accept);
        assert_eq!(d.name, "笔记本");
        assert!(s.remove(&id(4)));
        assert!(!s.remove(&id(4)));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn phase_one_list_is_migrated() {
        let dir = temp("old");
        let p = dir.join("devices.txt");
        std::fs::write(
            &p,
            format!(
                "# id, flags (c = may control this computer, h = paired host, s = a service), name, addresses, twin id\n{}\tch\tlaptop\t192.168.1.87:5000\t{}\n{}\ths\tLAPTOP\t\t{}\n{}\th\t书房\t\t\n",
                id(5),
                id(6),
                id(6),
                id(5),
                id(7)
            ),
        )
        .unwrap();
        let s = Store::load(&p).unwrap();
        assert_eq!(s.devices.len(), 2);
        assert!(s.get(&id(5)).unwrap().auto_accept);
        assert_eq!(s.get(&id(5)).unwrap().addrs, vec!["192.168.1.87:5000".parse().unwrap()]);
        assert!(s.get(&id(6)).is_none());
        assert!(!s.get(&id(7)).unwrap().auto_accept);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bad_lines() {
        let dir = temp("bad");
        let p = dir.join("devices.txt");
        assert!(Store::load(&dir).is_err());
        std::fs::write(&p, [0xff]).unwrap();
        assert!(Store::load(&p).is_err());
        std::fs::write(&p, "# comment\n\nnot-an-id\tc\tx\t\n").unwrap();
        assert!(Store::load(&p).is_err());
        std::fs::write(&p, format!("{}\n", id(5))).unwrap();
        let s = Store::load(&p).unwrap();
        assert_eq!(s.devices.len(), 1);
        assert!(!s.devices[0].auto_accept);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn phone_flag_round_trips_and_older_lists_are_computers() {
        let dir = temp("phone");
        let p = devices_path(&dir.join("device.key"));
        let mut s = Store::load(&p).unwrap();
        {
            let d = s.add(id(1));
            d.name = "OPPO PFEM10".into();
            d.auto_accept = true;
            d.phone = true;
        }
        s.add(id(2)).name = "laptop".into();
        s.save().unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.lines().any(|l| l.starts_with(&format!("{}\tap\t", id(1)))), "{text}");
        assert!(text.lines().any(|l| l.starts_with(&format!("{}\t\tlaptop", id(2)))), "{text}");
        let t = Store::load(&p).unwrap();
        assert_eq!(t.devices, s.devices);
        assert!(t.get(&id(1)).unwrap().phone && !t.get(&id(2)).unwrap().phone);
        // A list written before phones were kept: no `p`, every device a computer.
        std::fs::write(&p, format!("# remote-control devices v2: id, flags, name, relay addresses, addresses\n{}\tat\tOPPO\t\t\n", id(3))).unwrap();
        let d = Store::load(&p).unwrap().devices.remove(0);
        assert!(d.auto_accept && d.tell && !d.phone);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn platform_flags_round_trip_and_old_v2_falls_back_to_pc() {
        let dir = temp("platform");
        let p = dir.join("devices.txt");
        let cases = [
            (1, proto::PLATFORM_WINDOWS, "W"), (2, proto::PLATFORM_MACOS, "M"),
            (3, proto::PLATFORM_LINUX, "L"), (4, proto::PLATFORM_ANDROID, "pA"),
            (5, proto::PLATFORM_PC, ""),
        ];
        let mut s = Store::empty(&p);
        for (n, platform, _) in cases { s.add(id(n)).platform = platform; }
        s.save().unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        let reloaded = Store::load(&p).unwrap();
        for (n, platform, flag) in cases {
            assert!(text.lines().any(|line| line.starts_with(&format!("{}\t{flag}\t", id(n)))));
            let d = reloaded.get(&id(n)).unwrap();
            assert_eq!(d.platform, platform);
            assert_eq!(d.phone, platform == proto::PLATFORM_ANDROID);
        }
        std::fs::write(&p, format!("# remote-control devices v2\n{}\ta\told\n{}\tA\tandroid\n{}\tWA\tconflict\n", id(1), id(4), id(5))).unwrap();
        let old = Store::load(&p).unwrap();
        assert_eq!(old.get(&id(1)).unwrap().platform, proto::PLATFORM_PC);
        assert!(old.get(&id(1)).unwrap().auto_accept);
        assert!(old.get(&id(4)).unwrap().phone);
        assert_eq!(old.get(&id(5)).unwrap().platform, proto::PLATFORM_PC);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn settings_and_devices_follow_the_data_directory_not_the_key() {
        let dir = temp("profiles");
        let base = dir.canonicalize().unwrap();
        let other = dir.join("other");
        std::fs::create_dir(&other).unwrap();
        std::fs::write(dir.join("settings.txt"), "name=legacy\n").unwrap();
        for name in ["device.key", "DEVICE.KEY", "./other.key", "other.pem", "other/../custom.key"] {
            let key = dir.join(name);
            assert_eq!(settings_path(&key), base.join("settings.txt"));
            assert_eq!(devices_path(&key), base.join("devices.txt"));
            assert_eq!(Settings::load(&settings_path(&key)).name, "legacy");
        }
        assert_ne!(settings_path(&other.join("device.key")), base.join("settings.txt"));
        assert_ne!(devices_path(&other.join("device.key")), base.join("devices.txt"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(all(target_os = "macos", win_mac_desktop))]
    fn check_reentered_alias(name: &str, relative_key: &str) -> std::io::Result<()> {
        let root = temp(name).canonicalize()?;
        std::fs::create_dir_all(root.join("nested/actual"))?;
        std::os::unix::fs::symlink("nested/actual", root.join("alias"))?;
        let key = root.join(relative_key);
        let dir = key.parent().unwrap();
        let identity = || (data_dir(&key), settings_path(&key), crate::lobby::profile_id(&key));
        let before = identity();

        std::fs::create_dir(root.join("new"))?;
        std::fs::create_dir(dir)?;
        let actual = dir.canonicalize()?;
        assert_eq!(before, identity());
        assert_eq!(before.0, actual);
        assert_eq!(before.1, actual.join("settings.txt"));
        assert_eq!(before.2, crate::lobby::profile_id(&actual.join("device.key")));
        std::fs::remove_dir_all(root)
    }

    #[cfg(all(target_os = "macos", win_mac_desktop))]
    #[test]
    fn missing_parent_then_alias_preserves_profile() -> std::io::Result<()> {
        check_reentered_alias("reenter-alias", "new/../alias/profile/device.key")
    }

    #[cfg(all(target_os = "macos", win_mac_desktop))]
    #[test]
    fn missing_parent_then_alias_parent_preserves_profile() -> std::io::Result<()> {
        check_reentered_alias("reenter-alias-parent", "new/../alias/../profile/device.key")
    }

    #[cfg(all(target_os = "macos", win_mac_desktop))]
    #[test]
    fn relative_profile_id_survives_directory_creation() -> std::io::Result<()> {
        let root = temp("pending-profile").canonicalize()?;
        std::fs::create_dir(root.join("data"))?;
        std::os::unix::fs::symlink("data", root.join("alias"))?;
        // Stay in the test process's working directory; other tests run concurrently.
        let up: PathBuf = std::env::current_dir()?.ancestors().skip(1).map(|_| "..").collect();
        let key = up.join(root.strip_prefix("/").unwrap()).join("alias/new/profile/device.key");
        let before = data_dir(&key);
        let profile = crate::lobby::profile_id(&key);
        let dir = root.join("data/new/profile");
        std::fs::create_dir_all(&dir)?;
        assert_eq!(before, dir.canonicalize()?);
        assert_eq!(profile, crate::lobby::profile_id(&dir.join("device.key")));
        std::fs::remove_dir_all(root)
    }

    #[cfg(all(target_os = "macos", win_mac_desktop))]
    #[test]
    fn lobby_hotkeys_and_viewer_cmd_as_ctrl_survive_each_others_saves() {
        let dir = temp("viewer-settings");
        let path = settings_path(&dir.join("device.key"));
        let mut node = Settings { name: "fixture".into(), ..Settings::default() };
        node.save(&path).unwrap();
        let keys = node.hotkeys.with(hotkeys::Action::Quit, None).unwrap();

        // The long-lived node still thinks the preference is off.
        Settings::save_cmd_as_ctrl(&path, true).unwrap();
        node.save_hotkeys(&path, keys).unwrap();
        assert!(node.cmd_as_ctrl);
        assert_eq!(node.hotkeys, keys);
        assert_eq!(Settings::load(&path), node);

        Settings::save_cmd_as_ctrl(&path, false).unwrap();
        assert_eq!(Settings::load(&path).hotkeys, keys);
        node.name = "renamed".into();
        node.save_node(&path).unwrap();
        assert!(!node.cmd_as_ctrl);
        assert_eq!(Settings::load(&path), node);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[cfg(win_mac_desktop)]
    fn hotkeys_failed_save_preserves_current_snapshot() {
        let dir = temp("hotkey-save");
        let path = settings_path(&dir.join("device.key"));
        let mut settings = Settings { name: "fixture".into(), ..Settings::default() };
        let keys = settings.hotkeys.with(hotkeys::Action::Quit, None).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(settings.save_hotkeys(&path, keys).is_err());
        assert_eq!(settings.hotkeys, hotkeys::Hotkeys::default());
        std::fs::remove_dir(&path).unwrap();
        settings.save_hotkeys(&path, keys).unwrap();
        assert_eq!(Settings::load(&path), settings);
        assert_eq!(settings.hotkeys, keys);
        std::fs::write(&path, "hk_boss=-\nhk_fullscreen=F11\nhk_quit=F11\n").unwrap();
        assert_eq!(Settings::load(&path).hotkeys, hotkeys::Hotkeys::default());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn settings_defaults_and_round_trip() {
        let dir = temp("set");
        let p = settings_path(&dir.join("device.key"));
        assert_eq!(Settings::load(&p), Settings::default());
        assert!(Settings::default().public_relays);
        assert!(Settings::default().lan_visible);
        assert!(Settings::default().boot_online);
        assert!(Settings::default().lock_control);
        assert!(Settings::default().stay_awake);
        assert!(!Settings::default().host_only);
        assert!(!Settings::default().hide_trans_tip);
        // A phase 1 file, and switches that are gone.
        std::fs::write(&p, "name=客厅\nallow_control=1\naccept_new=0\nclipboard=0\n").unwrap();
        assert_eq!(Settings::load(&p), Settings { name: "客厅".into(), ..Settings::default() });
        let s = Settings {
            name: "客厅".into(),
            relays: vec![
                vec!["https://203.0.113.7:7843".parse().unwrap(), "https://[2001:db8::7]:7843".parse().unwrap()],
                vec!["https://203.0.113.8:7843".parse().unwrap()],
            ],
            primary: true,
            public_relays: false,
            lan_visible: false,
            boot_online: true,
            lock_control: false,
            stay_awake: true,
            language: crate::i18n::LangPref::En,
            theme: crate::theme::ThemePref::Light,
            theme_axes: crate::theme::ThemeAxes {
                hue: 196,
                harmony: 56,
                vivid: 64,
                angle: 300,
                motion: 40,
                style: crate::theme::ThemeStyle::Aurora,
            },
            host_only: true,
            hide_trans_tip: true,
            fleet_mode: true,
            ai_admin: false,
            cmd_as_ctrl: true,
            file_save_dir: Some(if cfg!(windows) { "D:/收到的文件/Receipts=2026" } else { "/tmp/收到的文件/Receipts=2026" }.into()),
            hotkeys: hotkeys::Hotkeys::default()
                .with(hotkeys::Action::Boss, None).unwrap()
                .with(hotkeys::Action::Fullscreen, Some("F11".parse().unwrap())).unwrap(),
        };
        s.save(&p).unwrap();
        assert_eq!(Settings::load(&p), s);
        assert_eq!(s.shown_name(), "客厅");
        // A relay another computer gave this one (older versions) goes.
        std::fs::write(&p, format!("relay=https://203.0.113.7:7843\nrelay=https://203.0.113.9:7843\ngranted=https://203.0.113.9:7843 {}\n", id(1))).unwrap();
        assert_eq!(Settings::load(&p).relays, vec![vec!["https://203.0.113.7:7843".parse::<RelayUrl>().unwrap()]]);
        // An old file with a single relay line or an empty relay line.
        std::fs::write(&p, "relay=\npublic_relays=1\n").unwrap();
        assert_eq!(Settings::load(&p).relays, Vec::<Vec<RelayUrl>>::new());
        std::fs::write(&p, "relay=https://203.0.113.7:7843\n").unwrap();
        assert_eq!(Settings::load(&p).relays, vec![vec!["https://203.0.113.7:7843".parse().unwrap()]]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn update_locked_serializes_concurrent_writers_without_losing_entries() {
        let dir = temp("locked");
        let p = dir.join("shared.txt");
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let p = p.clone();
                std::thread::spawn(move || {
                    update_locked(&p, |current| {
                        let mut text = current.unwrap_or_default().to_string();
                        text.push_str(&format!("entry-{i}\n"));
                        Some(text.into_bytes())
                    })
                    .unwrap();
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let text = std::fs::read_to_string(&p).unwrap();
        let mut lines: Vec<&str> = text.lines().collect();
        lines.sort_unstable();
        assert_eq!(
            lines,
            vec!["entry-0", "entry-1", "entry-2", "entry-3", "entry-4", "entry-5", "entry-6", "entry-7"]
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
