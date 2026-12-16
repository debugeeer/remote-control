//! Local desktop shortcuts. Canonical text is shared by settings.txt and local IPC.
#![cfg_attr(not(feature = "desktop"), allow(dead_code))]

use std::fmt;

pub(crate) const ALT: u8 = 1;
pub(crate) const CTRL: u8 = 2;
pub(crate) const SHIFT: u8 = 4;
pub(crate) const WIN: u8 = 8;
const ALL: u8 = ALT | CTRL | SHIFT | WIN;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Hotkey {
    vk: u8,
    mods: u8,
}

const fn key(vk: u8, mods: u8) -> Option<Hotkey> {
    Some(Hotkey { vk, mods })
}

const MODS: [(&str, u8); 4] = [("Ctrl", CTRL), ("Alt", ALT), ("Shift", SHIFT), ("Win", WIN)];
const NAMED: &[(&str, u8)] = &[
    ("Backspace", 0x08),
    ("Tab", 0x09),
    ("Enter", 0x0d),
    ("Esc", 0x1b),
    ("Space", 0x20),
    ("PageUp", 0x21),
    ("PageDown", 0x22),
    ("End", 0x23),
    ("Home", 0x24),
    ("Left", 0x25),
    ("Up", 0x26),
    ("Right", 0x27),
    ("Down", 0x28),
    ("Insert", 0x2d),
    ("Delete", 0x2e),
    ("Pause", 0x13),
    ("Numpad0", 0x60),
    ("Numpad1", 0x61),
    ("Numpad2", 0x62),
    ("Numpad3", 0x63),
    ("Numpad4", 0x64),
    ("Numpad5", 0x65),
    ("Numpad6", 0x66),
    ("Numpad7", 0x67),
    ("Numpad8", 0x68),
    ("Numpad9", 0x69),
    ("NumpadMultiply", 0x6a),
    ("NumpadAdd", 0x6b),
    ("NumpadSeparator", 0x6c),
    ("NumpadSubtract", 0x6d),
    ("NumpadDecimal", 0x6e),
    ("NumpadDivide", 0x6f),
    ("Semicolon", 0xba),
    ("Equals", 0xbb),
    ("Comma", 0xbc),
    ("Minus", 0xbd),
    ("Period", 0xbe),
    ("Slash", 0xbf),
    ("Backtick", 0xc0),
    ("LeftBracket", 0xdb),
    ("Backslash", 0xdc),
    ("RightBracket", 0xdd),
    ("Quote", 0xde),
    ("Oem102", 0xe2),
];

impl Hotkey {
    pub(crate) fn from_vk(vk: u8, mods: u8) -> Result<Self, &'static str> {
        if mods & !ALL != 0
            || !(vk.is_ascii_uppercase()
                || vk.is_ascii_digit()
                || (0x70..=0x87).contains(&vk)
                || NAMED.iter().any(|&(_, code)| code == vk))
        {
            return Err("unsupported shortcut key");
        }
        Ok(Self { vk, mods })
    }

    pub(crate) fn matches(self, vk: u32, mods: u8) -> bool {
        u32::from(self.vk) == vk && self.mods == mods
    }

    pub(crate) fn vk(self) -> u8 {
        self.vk
    }
    pub(crate) fn modifiers(self) -> u8 {
        self.mods
    }

    /// UI only. Keep the canonical settings and IPC spelling platform independent.
    #[cfg(win_mac_desktop)]
    pub(crate) fn label(self) -> String {
        #[cfg(target_os = "macos")]
        { self.to_string().replace("Alt+", "Option+").replace("Win+", "Cmd+") }
        #[cfg(windows)]
        { self.to_string() }
    }
}

impl std::str::FromStr for Hotkey {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let mut parts = text.split('+');
        let main = parts.next_back().ok_or("missing shortcut key")?;
        let mut mods = 0;
        for part in parts {
            let (_, bit) = MODS
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(part))
                .ok_or("invalid modifier")?;
            if mods & bit != 0 {
                return Err("repeated modifier");
            }
            mods |= bit;
        }
        let vk = match main.as_bytes() {
            [one] => one.to_ascii_uppercase(),
            _ => {
                if let Some(&(_, vk)) = NAMED
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case(main))
                {
                    vk
                } else if let Some(number) = main
                    .strip_prefix(['F', 'f'])
                    .and_then(|n| n.parse::<u8>().ok())
                    .filter(|n| (1..=24).contains(n))
                {
                    0x6f + number
                } else {
                    return Err("invalid shortcut key");
                }
            }
        };
        Self::from_vk(vk, mods)
    }
}

impl fmt::Display for Hotkey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (name, bit) in MODS {
            if self.mods & bit != 0 {
                write!(f, "{name}+")?;
            }
        }
        if let Some(&(name, _)) = NAMED.iter().find(|&&(_, vk)| vk == self.vk) {
            f.write_str(name)
        } else if (0x70..=0x87).contains(&self.vk) {
            write!(f, "F{}", self.vk - 0x6f)
        } else {
            write!(f, "{}", char::from(self.vk))
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Boss,
    Fullscreen,
    Release,
    Sas,
    Quit,
}

impl Action {
    pub(crate) const ALL: [Self; 5] = [
        Self::Boss,
        Self::Fullscreen,
        Self::Release,
        Self::Sas,
        Self::Quit,
    ];

    pub(crate) fn setting(self) -> &'static str {
        match self {
            Self::Boss => "hk_boss",
            Self::Fullscreen => "hk_fullscreen",
            Self::Release => "hk_release",
            Self::Sas => "hk_sas",
            Self::Quit => "hk_quit",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Hotkeys([Option<Hotkey>; 5]);

impl Default for Hotkeys {
    fn default() -> Self {
        Self([
            key(b'H', CTRL | ALT),
            key(b'F', CTRL | ALT | SHIFT),
            key(b'Z', CTRL | ALT | SHIFT),
            key(0x23, CTRL | ALT),
            key(b'Q', CTRL | ALT | SHIFT),
        ])
    }
}

impl Hotkeys {
    pub(crate) fn get(self, action: Action) -> Option<Hotkey> {
        self.0[action as usize]
    }

    pub(crate) fn with(
        self,
        action: Action,
        binding: Option<Hotkey>,
    ) -> Result<Self, &'static str> {
        let mut entries = self.0;
        entries[action as usize] = binding;
        Self::new(entries)
    }

    pub(crate) fn new(entries: [Option<Hotkey>; 5]) -> Result<Self, &'static str> {
        for (i, action) in Action::ALL.into_iter().enumerate() {
            let Some(h) = entries[i] else { continue };
            if action == Action::Boss {
                if h.mods & (ALT | CTRL | WIN) == 0 && !(0x7c..=0x87).contains(&h.vk) {
                    return Err("global shortcut needs Ctrl, Alt, Win or F13–F24");
                }
            } else if h.mods == 0 && !(0x70..=0x7b).contains(&h.vk) {
                return Err("session shortcut needs a modifier or F1–F12");
            }
            if h.matches(0x20, ALT) || (h.vk == 0x2e && h.mods & (ALT | CTRL) == ALT | CTRL) {
                return Err("reserved system shortcut");
            }
            if h.mods == (ALT | CTRL | SHIFT)
                && (matches!(h.vk, 0x25 | 0x27) || (b'1'..=b'9').contains(&h.vk))
            {
                return Err("shortcut is reserved for switching displays");
            }
            if entries[..i].contains(&Some(h)) {
                return Err("duplicate shortcut");
            }
        }
        Ok(Self(entries))
    }

    pub(crate) fn parse_value(text: &str) -> Result<Option<Hotkey>, &'static str> {
        if text == "-" {
            Ok(None)
        } else {
            text.parse().map(Some)
        }
    }

    /// Write five fields in Action::ALL order; use `-` for disabled.
    #[cfg(win_mac_desktop)]
    pub(crate) fn parse_fields(fields: &[&str]) -> Result<Self, &'static str> {
        if fields.len() != Action::ALL.len() {
            return Err("expected five shortcut fields");
        }
        let mut entries = [None; 5];
        for (slot, field) in entries.iter_mut().zip(fields) {
            *slot = Self::parse_value(field)?;
        }
        Self::new(entries)
    }

    pub(crate) fn is_default(self) -> bool {
        self == Self::default()
    }

    #[cfg(win_mac_desktop)]
    pub(crate) fn load_for_key(key_path: &std::path::Path) -> Self {
        crate::store::Settings::load(&crate::store::settings_path(key_path)).hotkeys
    }

    #[cfg(win_mac_desktop)]
    pub(crate) fn ipc_fields(self) -> String {
        self.0
            .map(|h| h.map_or_else(|| "-".to_owned(), |h| h.to_string()))
            .join("\t")
    }
}

/// Physical Apple key codes, shared by winit recording, Carbon and NSEvent.
#[cfg(all(target_os = "macos", win_mac_desktop))]
pub(crate) mod mac {
    use winit::{keyboard::PhysicalKey, platform::scancode::PhysicalKeyExtScancode};

    // Indexed by kVK_*; zero denotes an unmapped/modifier key, not the A key.
    // Leave out ISO (10), keypad Enter (76) and JIS keypad comma (95):
    // recording or registration would lose the original physical key.
    const VK: [u8; 128] = [
        b'A', b'S', b'D', b'F', b'H', b'G', b'Z', b'X', b'C', b'V',    0, b'B', b'Q', b'W', b'E', b'R',
        b'Y', b'T', b'1', b'2', b'3', b'4', b'6', b'5', 0xbb, b'9', b'7', 0xbd, b'8', b'0', 0xdd, b'O',
        b'U', 0xdb, b'I', b'P', 0x0d, b'L', b'J', 0xde, b'K', 0xba, 0xdc, 0xbc, 0xbf, b'N', b'M', 0xbe,
        0x09, 0x20, 0xc0, 0x08,    0, 0x1b,    0,    0,    0,    0,    0,    0,    0,    0,    0,    0,
        0x80, 0x6e,    0, 0x6a,    0, 0x6b,    0,    0,    0,    0,    0, 0x6f,    0,    0, 0x6d, 0x81,
        0x82,    0, 0x60, 0x61, 0x62, 0x63, 0x64, 0x65, 0x66, 0x67, 0x83, 0x68, 0x69,    0,    0,    0,
        0x74, 0x75, 0x76, 0x72, 0x77, 0x78,    0, 0x7a,    0, 0x7c, 0x7f, 0x7d,    0, 0x79,    0, 0x7b,
           0, 0x7e, 0x2d, 0x24, 0x21, 0x2e, 0x73, 0x23, 0x71, 0x22, 0x70, 0x25, 0x27, 0x28, 0x26,    0,
    ];

    pub(crate) fn vk(key: u16) -> Option<u8> {
        VK.get(usize::from(key)).copied().filter(|&v| v != 0)
    }

    pub(crate) fn key_code(vk: u8) -> Option<u32> {
        VK.iter().position(|&v| v != 0 && v == vk).map(|i| i as u32)
    }

    pub(crate) fn recorded_vk(key: PhysicalKey, current_key_down: impl FnOnce() -> Option<u16>) -> Option<u8> {
        let code = u16::try_from(key.to_scancode()?).ok()?;
        // winit maps both 10 and 50 to Backquote, then emits 50. Accept that
        // one ambiguous key only when this AppKit key-down confirms it.
        if code == 50 && current_key_down() != Some(code) {
            return None;
        }
        vk(code)
    }

    #[test]
    fn physical_shortcuts_share_one_round_trip() {
        use super::{Action, Hotkeys};
        for action in Action::ALL {
            let key = Hotkeys::default().get(action).unwrap();
            assert_eq!(vk(key_code(key.vk()).unwrap() as u16), Some(key.vk()));
        }
        assert_eq!(vk(36), Some(0x0d));
        assert_eq!(key_code(0x0d), Some(36));
        for code in [10, 76, 95] {
            assert_eq!(vk(code), None);
        }
        assert_eq!(key_code(0xe2), None);
        assert_eq!(key_code(0x6c), None);
        let backquote = PhysicalKey::from_scancode(50);
        assert_eq!(recorded_vk(backquote, || Some(10)), None);
        assert_eq!(recorded_vk(backquote, || None), None);
        assert_eq!(recorded_vk(backquote, || Some(50)), Some(0xc0));
        for code in 0..128 {
            let physical = PhysicalKey::from_scancode(u32::from(code));
            assert_eq!(recorded_vk(physical, || Some(code)), vk(code), "key {code}");
            if let Some(v) = vk(code) {
                assert_eq!(physical.to_scancode(), Some(u32::from(code)));
                assert_eq!(key_code(v), Some(u32::from(code)));
            }
        }
        assert_eq!(key_code(b'A'), Some(0));
        assert_eq!(vk(0x35), Some(0x1b));
        assert_eq!(vk(0x36), None);
        assert_eq!(vk(0x12), Some(b'1'));
        assert_eq!(vk(0x53), Some(0x61));
        assert_eq!(vk(0x7b), Some(0x25));
        assert_eq!(vk(0x7c), Some(0x27));
        assert_eq!(vk(0x5a), Some(0x83));
        assert_eq!(vk(0xffff), None);
    }
}

#[cfg(all(windows, win_mac_desktop))]
pub(crate) mod win {
    use std::{path::Path, sync::OnceLock};

    use windows::{
        Win32::{
            Foundation::{HANDLE, HWND, LPARAM},
            System::{RemoteDesktop::ProcessIdToSessionId, Threading::GetCurrentProcessId},
            UI::{
                Input::KeyboardAndMouse::{
                    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN,
                },
                WindowsAndMessaging::{
                    EnumWindows, GetClassNameW, GetPropW, GetWindowThreadProcessId,
                    RegisterWindowMessageW, RemovePropW, SetPropW,
                },
            },
        },
        core::{BOOL, PCWSTR, w},
    };

    use super::{ALT, CTRL, Hotkey, SHIFT, WIN};

    pub(crate) const TRAY_CLASS: &str = "remote-control-tray";
    pub(crate) const SESSION_CLASS: &str = "remote-control-session";
    const PROFILE_PROP: PCWSTR = w!("remote-control.profile-hash");

    pub(crate) fn wm_reload_hotkeys() -> u32 {
        static MSG: OnceLock<u32> = OnceLock::new();
        *MSG.get_or_init(|| unsafe {
            RegisterWindowMessageW(w!("remote-control.hotkeys.reload"))
        })
    }

    pub(crate) fn wm_boss_toggle() -> u32 {
        static MSG: OnceLock<u32> = OnceLock::new();
        *MSG.get_or_init(|| unsafe { RegisterWindowMessageW(w!("remote-control.boss.toggle")) })
    }

    pub(crate) fn wm_boss_set() -> u32 {
        static MSG: OnceLock<u32> = OnceLock::new();
        *MSG.get_or_init(|| unsafe { RegisterWindowMessageW(w!("remote-control.boss.set")) })
    }

    pub(crate) fn win32_mods(hotkey: Hotkey) -> HOT_KEY_MODIFIERS {
        let m = hotkey.modifiers();
        let mut out = MOD_NOREPEAT;
        if m & ALT != 0 {
            out |= MOD_ALT;
        }
        if m & CTRL != 0 {
            out |= MOD_CONTROL;
        }
        if m & SHIFT != 0 {
            out |= MOD_SHIFT;
        }
        if m & WIN != 0 {
            out |= MOD_WIN;
        }
        out
    }

    /// Deterministic non-zero FNV-1a hash of the normalized `settings.txt` path,
    /// scoping cross-process window messages to one data directory.
    pub(crate) fn profile_hash(key_path: &Path) -> usize {
        let norm = crate::store::settings_path(key_path)
            .to_string_lossy()
            .to_lowercase()
            .replace('\\', "/");
        let mut h: u64 = 0xcbf29ce484222325;
        for b in norm.as_bytes() {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x100000001b3);
        }
        let v = h as usize;
        if v == 0 { 1 } else { v }
    }

    pub(crate) fn set_window_profile(hwnd: HWND, hash: usize) {
        if hash != 0 {
            unsafe {
                let _ = SetPropW(hwnd, PROFILE_PROP, Some(HANDLE(hash as *mut _)));
            }
        }
    }

    pub(crate) fn clear_window_profile(hwnd: HWND) {
        unsafe {
            let _ = RemovePropW(hwnd, PROFILE_PROP);
        }
    }

    fn current_session_id() -> Option<u32> {
        let mut sid = 0u32;
        unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut sid).is_ok().then_some(sid) }
    }

    fn same_session(hwnd: HWND) -> bool {
        let Some(cur_sid) = current_session_id() else {
            return true;
        };
        let mut pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == 0 {
                return false;
            }
            let mut sid = 0u32;
            ProcessIdToSessionId(pid, &mut sid).is_ok() && sid == cur_sid
        }
    }

    fn class_equals(hwnd: HWND, expected: &str) -> bool {
        let mut buf = [0u16; 64];
        let n = unsafe { GetClassNameW(hwnd, &mut buf) };
        n > 0 && String::from_utf16_lossy(&buf[..n as usize]) == expected
    }

    pub(crate) fn window_matches_profile(hwnd: HWND, hash: usize) -> bool {
        if hash == 0 || !same_session(hwnd) {
            return false;
        }
        unsafe { GetPropW(hwnd, PROFILE_PROP).0 as usize == hash }
    }

    pub(crate) fn enum_session_windows(hash: usize) -> Vec<HWND> {
        struct Ctx {
            hash: usize,
            out: Vec<HWND>,
        }
        unsafe extern "system" fn cb(hwnd: HWND, lp: LPARAM) -> BOOL {
            let ctx = unsafe { &mut *(lp.0 as *mut Ctx) };
            if class_equals(hwnd, SESSION_CLASS) && window_matches_profile(hwnd, ctx.hash) {
                ctx.out.push(hwnd);
            }
            BOOL(1)
        }
        let mut ctx = Ctx { hash, out: Vec::new() };
        unsafe {
            let _ = EnumWindows(Some(cb), LPARAM(&mut ctx as *mut Ctx as isize));
        }
        ctx.out
    }

    pub(crate) fn find_tray_window(hash: usize) -> Option<HWND> {
        struct Ctx {
            hash: usize,
            found: Option<HWND>,
        }
        unsafe extern "system" fn cb(hwnd: HWND, lp: LPARAM) -> BOOL {
            let ctx = unsafe { &mut *(lp.0 as *mut Ctx) };
            if class_equals(hwnd, TRAY_CLASS) && window_matches_profile(hwnd, ctx.hash) {
                ctx.found = Some(hwnd);
                return BOOL(0);
            }
            BOOL(1)
        }
        let mut ctx = Ctx { hash, found: None };
        unsafe {
            let _ = EnumWindows(Some(cb), LPARAM(&mut ctx as *mut Ctx as isize));
        }
        ctx.found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_and_exact() {
        let keys = Hotkeys::default();
        let h = keys.get(Action::Boss).unwrap();
        assert_eq!("Alt+Ctrl+h".parse(), Ok(h));
        assert_eq!(h.to_string(), "Ctrl+Alt+H");
        assert!(h.matches(b'H'.into(), CTRL | ALT));
        assert!(!h.matches(b'H'.into(), CTRL | ALT | SHIFT));
        assert_eq!((h.vk(), h.modifiers()), (b'H', CTRL | ALT));
        for vk in 0..=u8::MAX {
            if let Ok(key) = Hotkey::from_vk(vk, CTRL) {
                assert_eq!(key.to_string().parse(), Ok(key));
            }
        }
    }

    #[test]
    fn validates_whole_set_and_reserved_keys() {
        let keys = Hotkeys::default();
        for name in [
            "Esc",
            "Tab",
            "Enter",
            "Space",
            "A",
            "7",
            "F13",
            "Alt+Space",
            "Ctrl+Alt+Delete",
            "Ctrl+Alt+Shift+Right",
        ] {
            assert!(
                keys.with(Action::Fullscreen, Hotkeys::parse_value(name).unwrap())
                    .is_err(),
                "{name}"
            );
        }
        assert!("Ctrl".parse::<Hotkey>().is_err());
        assert!("Ctrl+Ctrl+F".parse::<Hotkey>().is_err());
        assert!(
            keys.with(Action::Fullscreen, Some("F11".parse().unwrap()))
                .is_ok()
        );
        assert!(
            keys.with(Action::Fullscreen, Some("Alt+Enter".parse().unwrap()))
                .is_ok()
        );
        assert!(
            keys.with(Action::Boss, Some("F24".parse().unwrap()))
                .is_ok()
        );
        assert!(
            keys.with(Action::Boss, Some("Shift+H".parse().unwrap()))
                .is_err()
        );
        assert!(
            keys.with(Action::Boss, Some("Ctrl+Alt+End".parse().unwrap()))
                .is_err()
        );
        assert_eq!(
            keys.with(Action::Boss, None).unwrap().get(Action::Boss),
            None
        );
    }

    #[test]
    #[cfg(win_mac_desktop)]
    fn ipc_preserves_disabled_last_field() {
        let keys = Hotkeys::default().with(Action::Quit, None).unwrap();
        let encoded = keys.ipc_fields();
        assert!(encoded.ends_with("\t-"));
        assert_eq!(
            Hotkeys::parse_fields(&encoded.split('\t').collect::<Vec<_>>()),
            Ok(keys)
        );
        assert!(Hotkeys::parse_fields(&["F13"; 4]).is_err());
    }
}
