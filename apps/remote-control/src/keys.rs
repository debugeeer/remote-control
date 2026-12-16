//! Where a key event from the viewer's low-level keyboard hook goes: to the
//! host, to the local system, or to one of the session hotkeys.
//! Ctrl+Alt+Shift+Q quits, Ctrl+Alt+Shift+Z gives keyboard and mouse back,
//! Ctrl+Alt+Shift+Left / Right / 1..9 switch the host's display,
//! Ctrl+Alt+End asks for Ctrl+Alt+Del on the host.

use std::collections::HashSet;

use crate::store::hotkeys::{self, Action, Hotkeys};

#[cfg(windows)]
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, VIRTUAL_KEY, VK_CAPITAL, VK_NUMLOCK, VK_PAUSE, VK_SCROLL,
};

#[cfg(windows)]
pub const LOCK_KEYS: [(u8, VIRTUAL_KEY, u16); 3] =
    [(1, VK_CAPITAL, 0x3A), (2, VK_NUMLOCK, 0xE045), (4, VK_SCROLL, 0x46)];

/// Windows reports the toggle in bit zero, not in the pressed bit.
#[cfg(windows)]
pub fn lock_keys() -> u8 {
    LOCK_KEYS
        .iter()
        .fold(0, |mask, &(bit, vk, _)| mask | if unsafe { GetKeyState(i32::from(vk.0)) } & 1 != 0 { bit } else { 0 })
}

const CTRL: [u16; 2] = [0x1D, 0xE01D];
const ALT: [u16; 2] = [0x38, 0xE038];
const SHIFT: [u16; 2] = [0x2A, 0x36];
const VK_LEFT: u32 = 0x25;
const VK_RIGHT: u32 = 0x27;

/// Ctrl+Alt+Shift+Left / Right / 1..9: which of the host's displays to show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MonitorKey {
    Prev,
    Next,
    /// 0-based.
    Pick(u8),
}

/// The display hotkey for virtual key `vk`, when Ctrl, Alt and Shift are held.
/// Only the digit row: with Shift held the number pad sends arrow and paging keys.
pub fn monitor_key(vk: u32) -> Option<MonitorKey> {
    match vk {
        VK_LEFT => Some(MonitorKey::Prev),
        VK_RIGHT => Some(MonitorKey::Next),
        0x31..=0x39 => Some(MonitorKey::Pick((vk - 0x31) as u8)),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    /// Let the local system have it.
    Local,
    /// Send to the host and keep it from the local system.
    Remote { scan: u16, down: bool },
    /// Keep it from both.
    Drop,
    Shortcut(Action),
    Monitor(MonitorKey),
}

/// Remembers which keys went down on the host, so that each key's release
/// goes to the side that saw it pressed: a key held before the hook was
/// installed is released locally, one pressed through the hook on the host.
#[derive(Default)]
pub struct KeyRouter {
    remote: HashSet<u16>,
    shortcuts_down: HashSet<u16>,
}

/// Set-1 scan code from the hook's scan code and extended flag; 0 if the
/// event has no usable scan code.
pub fn scan_code(raw: u32, extended: bool) -> u16 {
    match raw {
        // AltGr sends a fake left Ctrl with this code; the host's layout adds its own.
        r if r > 0xFF => 0,
        // The hook marks Right Shift as extended, but it is plain 0x36 in set 1.
        0x2A | 0x36 => raw as u16,
        r if extended => 0xE000 | r as u16,
        r => r as u16,
    }
}

/// Keep the established Num Lock wire code separate from Pause, even if
/// Windows supplies the same low scan byte on a given keyboard.
#[cfg(windows)]
pub fn event_scan_code(vk: u32, raw: u32, extended: bool) -> u16 {
    if vk == u32::from(VK_NUMLOCK.0) {
        0xE045
    } else {
        scan_code(raw, extended && !(vk == u32::from(VK_PAUSE.0) && raw == 0x45))
    }
}

impl Mods {
    pub(crate) fn bits(self) -> u8 {
        u8::from(self.ctrl) * hotkeys::CTRL | u8::from(self.alt) * hotkeys::ALT
            | u8::from(self.shift) * hotkeys::SHIFT | u8::from(self.win) * hotkeys::WIN
    }
}

pub(crate) fn shortcut(keys: Hotkeys, vk: u32, mods: Mods, boss: bool) -> Option<Action> {
    Action::ALL.into_iter().find(|&a| {
        (a != Action::Boss || boss) && keys.get(a).is_some_and(|h| h.matches(vk, mods.bits()))
    })
}

impl KeyRouter {
    /// Command chords can lose their key-up. Return the stale scan to release
    /// before dispatching a fresh press; repeats never start a new chord.
    #[cfg(target_os = "macos")]
    pub(crate) fn appkit_down(&mut self, vk: u32, scan: u16, repeat: bool, mods: Mods, keys: Hotkeys) -> (Option<u16>, Route) {
        if repeat {
            let route = if self.remote.contains(&scan) { Route::Remote { scan, down: true } } else { Route::Drop };
            return (None, route);
        }
        let release = self.remote.remove(&scan).then_some(scan);
        self.shortcuts_down.remove(&scan);
        (release, self.route(vk, scan, true, mods, keys))
    }

    /// Local modifiers include keys the hook did not see go down.
    pub fn route(&mut self, vk: u32, scan: u16, down: bool, local: Mods, keys: Hotkeys) -> Route {
        if scan == 0 {
            return Route::Drop;
        }
        if !down {
            if self.shortcuts_down.remove(&scan) {
                return Route::Drop;
            }
            return if self.remote.remove(&scan) { Route::Remote { scan, down } } else { Route::Local };
        }
        if self.shortcuts_down.contains(&scan) {
            return Route::Drop;
        }
        if !self.remote.contains(&scan) {
            let held = |set: [u16; 2]| set.iter().any(|s| self.remote.contains(s));
            let mods = Mods {
                ctrl: local.ctrl || held(CTRL),
                alt: local.alt || held(ALT),
                shift: local.shift || held(SHIFT),
                win: local.win || held([0xE05B, 0xE05C]),
            };
            if let Some(action) = shortcut(keys, vk, mods, true) {
                self.shortcuts_down.insert(scan);
                return Route::Shortcut(action);
            }
            if mods.ctrl && mods.alt && mods.shift && !mods.win && let Some(m) = monitor_key(vk) {
                return Route::Monitor(m);
            }
        }
        self.remote.insert(scan);
        Route::Remote { scan, down }
    }

    /// Takes and clears every scan code currently held on the host, so the
    /// viewer can release held keys without sending a device-wide `ReleaseAll`.
    pub fn drain_remote(&mut self) -> Vec<u16> {
        self.remote.drain().collect()
    }

    /// The host was told to let go of everything.
    pub fn clear(&mut self) {
        self.remote.clear();
    }

    /// Stop tracking swallowed chords when the hook or AppKit chord ends.
    pub fn reset_shortcuts(&mut self) {
        self.shortcuts_down.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VK_Q: u32 = b'Q' as u32;
    const VK_Z: u32 = b'Z' as u32;
    const VK_END: u32 = 0x23;

    fn route(router: &mut KeyRouter, vk: u32, scan: u16, down: bool, mods: Mods) -> Route {
        router.route(vk, scan, down, mods, Hotkeys::default())
    }

    const NONE: Mods = Mods { ctrl: false, alt: false, shift: false, win: false };

    #[test]
    fn custom_shortcuts_consume_repeat_and_release_without_leaking() {
        let mut router = KeyRouter::default();
        let alt = Mods { alt: true, ..NONE };
        let keys = Hotkeys::default().with(Action::Fullscreen, Some("Alt+Enter".parse().unwrap())).unwrap();
        assert_eq!(router.route(0x0D, 0x1C, true, alt, keys), Route::Shortcut(Action::Fullscreen));
        assert_eq!(router.route(0x0D, 0x1C, true, alt, keys), Route::Drop);
        assert_eq!(router.route(0x0D, 0x1C, false, NONE, keys), Route::Drop);
        assert_eq!(router.route(0x0D, 0x1C, true, NONE, keys), Route::Remote { scan: 0x1C, down: true });
        let keys = keys.with(Action::Fullscreen, None).unwrap();
        assert_eq!(router.route(0x0D, 0x1C, false, NONE, keys), Route::Remote { scan: 0x1C, down: false });
        assert_eq!(shortcut(keys, 0x0D, alt, false), None);
        assert_eq!(shortcut(keys, b'H'.into(), Mods { ctrl: true, alt: true, ..NONE }, false), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn command_shortcut_retriggers_after_missing_key_up_without_leaking_repeats() {
        let mut r = KeyRouter::default();
        let cmd = Mods { win: true, ..NONE };
        let keys = Hotkeys::default().with(Action::Fullscreen, Some("Win+Z".parse().unwrap())).unwrap();
        let hit = Route::Shortcut(Action::Fullscreen);
        assert_eq!(r.appkit_down(VK_Z, 0x2C, false, cmd, keys), (None, hit));
        assert_eq!(r.appkit_down(VK_Z, 0x2C, true, cmd, keys), (None, Route::Drop));
        // No Z-up, Command still held: a second physical Z-down must work.
        assert_eq!(r.appkit_down(VK_Z, 0x2C, false, cmd, keys), (None, hit));
        r.reset_shortcuts(); // Command released before Z
        assert_eq!(r.appkit_down(VK_Z, 0x2C, true, NONE, keys), (None, Route::Drop));
        assert_eq!(r.route(VK_Z, 0x2C, false, NONE, keys), Route::Local);
        assert_eq!(r.appkit_down(VK_Z, 0x2C, false, cmd, keys), (None, hit));
        assert_eq!(r.route(VK_Z, 0x2C, false, cmd, keys), Route::Drop);
        assert!(r.drain_remote().is_empty());
    }

    #[cfg(target_os = "macos")]
    fn forwarded_command_z_then(keys: Hotkeys, mods: Mods, action: Action) {
        let mut r = KeyRouter::default();
        let cmd = Mods { win: true, ..NONE };
        let forwarded = (None, Route::Remote { scan: 0x2C, down: true });
        assert_eq!(r.appkit_down(VK_Z, 0x2C, false, cmd, keys), forwarded);
        // Changing modifiers during the original press does not reroute a repeat.
        assert_eq!(r.appkit_down(VK_Z, 0x2C, true, mods, keys), forwarded);
        if !mods.win {
            r.reset_shortcuts(); // flagsChanged: Command up, no Z-up.
        }
        assert_eq!(r.appkit_down(VK_Z, 0x2C, false, mods, keys), (Some(0x2C), Route::Shortcut(action)));
        assert_eq!(r.appkit_down(VK_Z, 0x2C, true, mods, keys), (None, Route::Drop));
        assert_eq!(r.route(VK_Z, 0x2C, false, mods, keys), Route::Drop);
        assert!(r.drain_remote().is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn missing_command_z_up_before_shift_command_z() {
        let keys = Hotkeys::default().with(Action::Fullscreen, Some("Shift+Win+Z".parse().unwrap())).unwrap();
        forwarded_command_z_then(keys, Mods { shift: true, win: true, ..NONE }, Action::Fullscreen);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn missing_command_z_up_before_default_release() {
        let mods = Mods { ctrl: true, alt: true, shift: true, ..NONE };
        forwarded_command_z_then(Hotkeys::default(), mods, Action::Release);
    }

    #[test]
    fn keys_pressed_through_the_hook_are_released_on_the_host() {
        let mut r = KeyRouter::default();
        assert_eq!(route(&mut r, 0x5B, 0xE05B, true, NONE), Route::Remote { scan: 0xE05B, down: true });
        assert_eq!(route(&mut r, 0x5B, 0xE05B, true, NONE), Route::Remote { scan: 0xE05B, down: true });
        assert_eq!(route(&mut r, 0x5B, 0xE05B, false, NONE), Route::Remote { scan: 0xE05B, down: false });
        // The local system saw this one go down, so it gets the release.
        assert_eq!(route(&mut r, 0x41, 0x1E, false, NONE), Route::Local);
    }

    #[test]
    fn hotkeys_with_modifiers_from_either_side() {
        let mut r = KeyRouter::default();
        for (vk, s) in [(0xA2, 0x1D), (0xA4, 0x38), (0xA0, 0x2A)] {
            assert!(matches!(route(&mut r, vk, s, true, NONE), Route::Remote { .. }));
        }
        assert_eq!(route(&mut r, VK_Z, 0x2C, true, NONE), Route::Shortcut(Action::Release));
        r.clear();
        // Ctrl and Alt were held before the hook; Shift goes through it.
        let local = Mods { ctrl: true, alt: true, shift: false, win: false };
        assert!(matches!(route(&mut r, 0xA1, 0x36, true, local), Route::Remote { .. }));
        assert_eq!(route(&mut r, VK_Q, 0x10, true, local), Route::Shortcut(Action::Quit));
        // Without all three, Q is just a key.
        let mut r = KeyRouter::default();
        assert_eq!(route(&mut r, VK_Q, 0x10, true, Mods { ctrl: true, alt: true, shift: false, win: false }), Route::Remote { scan: 0x10, down: true });
        assert_eq!(route(&mut r, VK_END, 0xE04F, true, Mods { ctrl: true, alt: true, shift: false, win: false }), Route::Shortcut(Action::Sas));
        assert_eq!(route(&mut r, VK_END, 0xE04F, false, NONE), Route::Drop);
        assert_eq!(route(&mut r, VK_END, 0xE04F, true, Mods { ctrl: true, alt: false, shift: false, win: false }), Route::Remote { scan: 0xE04F, down: true });
    }

    #[test]
    fn display_hotkeys() {
        let all = Mods { ctrl: true, alt: true, shift: true, win: false };
        let mut r = KeyRouter::default();
        assert_eq!(route(&mut r, VK_LEFT, 0xE04B, true, all), Route::Monitor(MonitorKey::Prev));
        assert_eq!(route(&mut r, VK_RIGHT, 0xE04D, true, all), Route::Monitor(MonitorKey::Next));
        assert_eq!(route(&mut r, 0x31, 0x02, true, all), Route::Monitor(MonitorKey::Pick(0)));
        assert_eq!(route(&mut r, 0x39, 0x0A, true, all), Route::Monitor(MonitorKey::Pick(8)));
        // Released without having gone to the host: the local system gets the release.
        assert_eq!(route(&mut r, VK_RIGHT, 0xE04D, false, all), Route::Local);
        // 0, the number pad and arrows without all three modifiers go to the host.
        assert_eq!(route(&mut r, 0x30, 0x0B, true, all), Route::Remote { scan: 0x0B, down: true });
        assert_eq!(route(&mut r, 0x61, 0x4F, true, all), Route::Remote { scan: 0x4F, down: true });
        let ctrl_alt = Mods { ctrl: true, alt: true, shift: false, win: false };
        assert_eq!(route(&mut r, VK_LEFT, 0xE04B, true, ctrl_alt), Route::Remote { scan: 0xE04B, down: true });
        // Modifiers sent through the hook count too.
        let mut r = KeyRouter::default();
        for (vk, s) in [(0xA2, 0x1D), (0xA4, 0x38), (0xA1, 0x36)] {
            assert!(matches!(route(&mut r, vk, s, true, NONE), Route::Remote { .. }));
        }
        assert_eq!(route(&mut r, 0x32, 0x03, true, NONE), Route::Monitor(MonitorKey::Pick(1)));
    }

    #[test]
    fn after_release_nothing_is_left_held_on_the_host() {
        let mut r = KeyRouter::default();
        route(&mut r, 0x5B, 0xE05B, true, NONE);
        r.clear();
        assert_eq!(route(&mut r, 0x5B, 0xE05B, false, NONE), Route::Local);
    }

    #[test]
    fn drain_remote_returns_held_keys_and_clears_router() {
        let mut r = KeyRouter::default();
        assert_eq!(route(&mut r, 0x57, 0x11, true, NONE), Route::Remote { scan: 0x11, down: true });
        assert_eq!(route(&mut r, 0xA2, 0x1D, true, NONE), Route::Remote { scan: 0x1D, down: true });
        let mut held = r.drain_remote();
        held.sort_unstable();
        assert_eq!(held, vec![0x11, 0x1D]);
        assert!(r.drain_remote().is_empty());
        assert_eq!(route(&mut r, 0x57, 0x11, false, NONE), Route::Local);
    }

    #[cfg(windows)]
    #[test]
    fn lock_wire_code_does_not_consume_pause_or_navigation() {
        assert_eq!(event_scan_code(VK_NUMLOCK.0.into(), 0x45, true), 0xE045);
        assert_eq!(event_scan_code(VK_NUMLOCK.0.into(), 0x45, false), 0xE045);
        assert_eq!(event_scan_code(VK_PAUSE.0.into(), 0x45, true), 0x0045);
        assert_eq!(event_scan_code(VK_LEFT, 0x4B, true), 0xE04B);
        assert_eq!(event_scan_code(VK_LEFT, 0x4B, false), 0x004B);
    }

    #[test]
    fn scan_codes() {
        assert_eq!(scan_code(0x5B, true), 0xE05B);
        assert_eq!(scan_code(0x1D, false), 0x1D);
        assert_eq!(scan_code(0x36, true), 0x36);
        assert_eq!(scan_code(0x21D, false), 0);
        let mut r = KeyRouter::default();
        assert_eq!(route(&mut r, 0xA2, 0, true, NONE), Route::Drop);
    }
}
