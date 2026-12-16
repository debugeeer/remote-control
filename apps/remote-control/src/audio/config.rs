//! Per-device audio settings kept in `%APPDATA%\remote-control\audio.txt`:
//! `<device_id>\t<enabled 0|1>\t<mono|stereo>\t<host_muted 0|1>[\t<opus|lossless>[\t<vol 0..=100>[\t<host_vol 0..=100>]]]`.
//! Non-default entries only.

use std::{
    path::PathBuf,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::sync::mpsc::UnboundedSender;

use crate::{
    log,
    proto::{AudioCfg, HOST_VOL_UNCHANGED, Msg},
};

const HOST_VOL_THROTTLE: Duration = Duration::from_millis(35);
const HOST_VOL_ECHO_GUARD: Duration = Duration::from_millis(400);

struct State {
    device: String,
    choice: AudioCfg,
    volume: u8,
    last_nonzero_vol: u8,
    reported_host_vol: Option<u8>,
    reported_host_muted: Option<bool>,
    last_nonzero_host_vol: u8,
    host_vol_dragging: bool,
    last_host_vol_sent: Option<Instant>,
    last_host_vol_sent_val: Option<u8>,
    last_host_vol_cmd_at: Option<Instant>,
    ctrl: Option<UnboundedSender<Msg>>,
}

impl State {
    // A muted report is not a volume command. Replaying a positive target would unmute the host.
    fn stream_cfg(&self) -> AudioCfg {
        if self.reported_host_muted == Some(true) {
            AudioCfg { host_volume: HOST_VOL_UNCHANGED, ..self.choice }
        } else {
            self.choice
        }
    }
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
static VIEWER_ENABLED: AtomicBool = AtomicBool::new(true);
#[cfg(windows)]
static BOSS_MUTED: AtomicBool = AtomicBool::new(false);
static HOST_MUTED: AtomicBool = AtomicBool::new(false);
static HOST_DISPLAY_VOLUME: AtomicU8 = AtomicU8::new(100);
static VIEWER_VOLUME: AtomicU8 = AtomicU8::new(100);
static ACTIVE_RATE_HZ: AtomicU32 = AtomicU32::new(super::codec::SAMPLE_RATE);

fn format_line(device: &str, cfg: &AudioCfg, volume: u8) -> String {
    let ch = if cfg.channels == 1 { "mono" } else { "stereo" };
    let mode = if cfg.lossless { "lossless" } else { "opus" };
    let vol = volume.min(100);
    let host_vol = if cfg.host_volume <= 100 { cfg.host_volume } else { HOST_VOL_UNCHANGED };
    // The 4th column is the old host mute flag, still written so the layout stays the same.
    let mute = (host_vol == 0) as u8;
    if host_vol <= 100 {
        format!("{device}\t{}\t{ch}\t{mute}\t{mode}\t{vol}\t{host_vol}", cfg.enabled as u8)
    } else if vol == 100 {
        format!("{device}\t{}\t{ch}\t{mute}\t{mode}", cfg.enabled as u8)
    } else {
        format!("{device}\t{}\t{ch}\t{mute}\t{mode}\t{vol}", cfg.enabled as u8)
    }
}

fn parse_line(line: &str) -> Option<(&str, AudioCfg, u8)> {
    let f: Vec<&str> = line.trim_end().split('\t').collect();
    let (device, en, ch, mute, mode, vol_s, host_vol_s) = match f[..] {
        [device, en, ch, mute] => (device, en, ch, mute, "opus", "100", None),
        [device, en, ch, mute, mode] => (device, en, ch, mute, mode, "100", None),
        [device, en, ch, mute, mode, vol] => (device, en, ch, mute, mode, vol, None),
        [device, en, ch, mute, mode, vol, hvol] => (device, en, ch, mute, mode, vol, Some(hvol)),
        _ => return None,
    };
    if device.is_empty() {
        return None;
    }
    let enabled = match en {
        "0" => false,
        "1" => true,
        _ => return None,
    };
    let channels = match ch {
        "mono" => 1,
        "stereo" => 2,
        _ => return None,
    };
    let legacy_mute = match mute {
        "0" => false,
        "1" => true,
        _ => return None,
    };
    let lossless = match mode {
        "opus" => false,
        "lossless" => true,
        _ => return None,
    };
    let vol: u8 = vol_s.parse().ok()?;
    if vol > 100 {
        return None;
    }
    let host_volume = match host_vol_s {
        None => if legacy_mute { 0 } else { HOST_VOL_UNCHANGED },
        Some("-") => HOST_VOL_UNCHANGED,
        Some(s) => {
            let hv: u8 = s.parse().ok()?;
            if hv > 100 {
                return None;
            }
            hv
        }
    };
    Some((device, AudioCfg { enabled, channels, lossless, max_rate_hz: 0, host_volume }, vol))
}

fn path() -> PathBuf {
    crate::net::default_key_path().with_file_name("audio.txt")
}

fn load(device: &str) -> Option<(AudioCfg, u8)> {
    let text = std::fs::read_to_string(path()).ok()?;
    text.lines().filter_map(parse_line).find(|(d, _, _)| *d == device).map(|(_, c, v)| (c, v))
}

fn store(device: &str, choice: &AudioCfg, volume: u8) -> std::io::Result<()> {
    if cfg!(feature = "preview") {
        return Ok(());
    }
    let path = path();
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let mut out: String = text
        .lines()
        .filter(|l| parse_line(l).is_some_and(|(d, _, _)| d != device))
        .map(|l| format!("{l}\n"))
        .collect();
    let host_volume = if choice.host_volume <= 100 { choice.host_volume } else { HOST_VOL_UNCHANGED };
    let persisted = AudioCfg { max_rate_hz: 0, host_volume, ..*choice };
    let vol = volume.min(100);
    if persisted != AudioCfg::default() || vol != 100 {
        out += &format!("{}\n", format_line(device, &persisted, vol));
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&tmp, out)?;
    std::fs::rename(&tmp, &path)
}

pub fn start(device: &str) -> AudioCfg {
    let (mut choice, loaded_vol) = load(device).unwrap_or((AudioCfg::default(), 100));
    let volume = if loaded_vol == 0 { 100 } else { loaded_vol.min(100) };
    choice.max_rate_hz = super::wasapi::local_render_rate();
    let host_display = if choice.host_volume <= 100 { choice.host_volume } else { 100 };
    let host_muted = choice.host_volume == 0;
    let last_nonzero_host_vol = if choice.host_volume > 0 && choice.host_volume <= 100 {
        choice.host_volume
    } else {
        100
    };
    VIEWER_ENABLED.store(choice.enabled, Ordering::Relaxed);
    HOST_MUTED.store(host_muted, Ordering::Relaxed);
    HOST_DISPLAY_VOLUME.store(host_display, Ordering::Relaxed);
    VIEWER_VOLUME.store(volume, Ordering::Relaxed);
    log!("audio: {choice:?} vol={volume}%");
    *STATE.lock().unwrap() = Some(State {
        device: device.to_string(),
        choice,
        volume,
        last_nonzero_vol: volume,
        reported_host_vol: None,
        reported_host_muted: None,
        last_nonzero_host_vol,
        host_vol_dragging: false,
        last_host_vol_sent: None,
        last_host_vol_sent_val: None,
        last_host_vol_cmd_at: None,
        ctrl: None,
    });
    choice
}

pub fn connect(ctrl: UnboundedSender<Msg>) {
    if let Some(s) = STATE.lock().unwrap().as_mut() {
        s.ctrl = Some(ctrl);
    }
}

pub fn choice() -> AudioCfg {
    STATE.lock().unwrap().as_ref().map(State::stream_cfg).unwrap_or_default()
}

pub fn choose(f: impl FnOnce(&mut AudioCfg)) {
    let changed = {
        let mut g = STATE.lock().unwrap();
        let Some(s) = g.as_mut() else { return };
        let before = s.choice;
        f(&mut s.choice);
        s.choice.channels = s.choice.channels.clamp(1, 2);
        if s.choice == before {
            false
        } else {
            VIEWER_ENABLED.store(s.choice.enabled, Ordering::Relaxed);
            if s.choice.host_volume != before.host_volume && s.choice.host_volume <= 100 {
                s.reported_host_muted = None;
                HOST_MUTED.store(s.choice.host_volume == 0, Ordering::Relaxed);
                HOST_DISPLAY_VOLUME.store(s.choice.host_volume, Ordering::Relaxed);
            }
            log!("audio: {:?}", s.choice);
            if let Err(e) = store(&s.device, &s.choice, s.volume) {
                log!("audio choice not saved: {e}");
            }
            if let Some(c) = &s.ctrl {
                let _ = c.send(Msg::Audio(s.stream_cfg()));
            }
            true
        }
    };
    if changed {
        crate::toolbar::refresh();
    }
}

pub fn toggle_enabled() {
    let changed = {
        let mut g = STATE.lock().unwrap();
        let Some(s) = g.as_mut() else { return };
        s.choice.enabled = !s.choice.enabled;
        if s.choice.enabled && s.volume == 0 {
            s.volume = s.last_nonzero_vol.max(1);
            VIEWER_VOLUME.store(s.volume, Ordering::Relaxed);
        }
        VIEWER_ENABLED.store(s.choice.enabled, Ordering::Relaxed);
        log!("audio: {:?} vol={}%", s.choice, s.volume);
        if let Err(e) = store(&s.device, &s.choice, s.volume) {
            log!("audio choice not saved: {e}");
        }
        if let Some(c) = &s.ctrl {
            let _ = c.send(Msg::Audio(s.stream_cfg()));
        }
        true
    };
    if changed {
        crate::toolbar::refresh();
    }
}

/// Live slider preview while dragging: updates playback volume immediately
/// without hitting disk on every mouse move. Dragging above 0 while disabled
/// re-enables remote audio streaming right away.
pub fn set_volume_live(vol: u8) {
    let vol = vol.min(100);
    let changed = {
        let mut g = STATE.lock().unwrap();
        let Some(s) = g.as_mut() else { return };
        let prev_vol = s.volume;
        let prev_en = s.choice.enabled;
        s.volume = vol;
        VIEWER_VOLUME.store(vol, Ordering::Relaxed);
        if vol > 0 {
            s.last_nonzero_vol = vol;
            if !s.choice.enabled {
                s.choice.enabled = true;
                VIEWER_ENABLED.store(true, Ordering::Relaxed);
                if let Some(c) = &s.ctrl {
                    let _ = c.send(Msg::Audio(s.stream_cfg()));
                }
            }
        }
        s.volume != prev_vol || s.choice.enabled != prev_en
    };
    if changed {
        crate::toolbar::refresh();
    }
}

/// Finalises a slider interaction: dragging to 0% disables streaming while
/// remembering the last non-zero volume for the next speaker click, then saves.
pub fn commit_volume() {
    let changed = {
        let mut g = STATE.lock().unwrap();
        let Some(s) = g.as_mut() else { return };
        if s.volume == 0 {
            if s.choice.enabled {
                s.choice.enabled = false;
                VIEWER_ENABLED.store(false, Ordering::Relaxed);
                if let Some(c) = &s.ctrl {
                    let _ = c.send(Msg::Audio(s.stream_cfg()));
                }
            }
            s.volume = s.last_nonzero_vol.max(1);
            VIEWER_VOLUME.store(s.volume, Ordering::Relaxed);
        }
        log!("audio: {:?} vol={}%", s.choice, s.volume);
        if let Err(e) = store(&s.device, &s.choice, s.volume) {
            log!("audio choice not saved: {e}");
        }
        true
    };
    if changed {
        crate::toolbar::refresh();
    }
}

pub fn viewer_enabled() -> bool {
    VIEWER_ENABLED.load(Ordering::Relaxed)
}

/// The per-viewer temporary mute does not alter the configured volume or host audio.
#[cfg(windows)]
#[allow(dead_code)] // Called by the window coordinator in Wave 2.
pub(crate) fn set_boss_muted(muted: bool) {
    BOSS_MUTED.store(muted, Ordering::Relaxed);
}

#[cfg(windows)]
pub(super) fn playback_enabled() -> bool {
    viewer_enabled() && !BOSS_MUTED.load(Ordering::Relaxed)
}

pub fn host_muted() -> bool {
    HOST_MUTED.load(Ordering::Relaxed)
}

pub fn viewer_volume() -> u8 {
    VIEWER_VOLUME.load(Ordering::Relaxed)
}

pub fn display_volume() -> u8 {
    if viewer_enabled() { viewer_volume() } else { 0 }
}

pub fn display_host_volume() -> u8 {
    HOST_DISPLAY_VOLUME.load(Ordering::Relaxed)
}

/// Applies a live host speaker volume/mute update reported by the host (`Msg::HostAudioState`).
pub fn on_host_audio_state(volume: u8, muted: bool) {
    let vol = volume.min(100);
    let refresh = {
        let mut g = STATE.lock().unwrap();
        let Some(s) = g.as_mut() else { return };
        let guard_active = s.host_vol_dragging
            || s.last_host_vol_cmd_at.is_some_and(|t| t.elapsed() < HOST_VOL_ECHO_GUARD);
        if guard_active {
            // An echo may predate the final target. Do not replay it after the drag:
            // macOS sends a fresh speaker snapshot on subsequent volume polls.
            return;
        }
        let state_changed = s.reported_host_vol != Some(vol) || s.reported_host_muted != Some(muted);
        s.reported_host_vol = Some(vol);
        s.reported_host_muted = Some(muted);
        if vol > 0 {
            s.last_nonzero_host_vol = vol;
        }
        if state_changed {
            log!("audio: host speakers {vol}%{}", if muted { " (muted)" } else { "" });
        }
        let shown = if muted { 0 } else { vol };
        let prev_disp = HOST_DISPLAY_VOLUME.swap(shown, Ordering::Relaxed);
        let prev_muted = HOST_MUTED.swap(shown == 0, Ordering::Relaxed);
        if !muted && s.choice.host_volume <= 100 {
            s.choice.host_volume = vol;
        }
        let changed = prev_disp != shown || prev_muted != (shown == 0);
        if changed {
            s.last_host_vol_sent_val = None;
        }
        changed
    };
    if refresh {
        crate::toolbar::refresh();
    }
}

/// Live slider preview for the remote host's speaker volume (`0..=100%`).
/// Throttles control messages while dragging without writing `audio.txt` on every move.
pub fn set_host_volume_live(vol: u8) {
    let vol = vol.min(100);
    let changed = {
        let mut g = STATE.lock().unwrap();
        let Some(s) = g.as_mut() else { return };
        let now = Instant::now();
        let prev_disp = HOST_DISPLAY_VOLUME.swap(vol, Ordering::Relaxed);
        let prev_muted = HOST_MUTED.swap(vol == 0, Ordering::Relaxed);
        let prev_hv = s.choice.host_volume;
        s.host_vol_dragging = true;
        s.choice.host_volume = vol;
        s.reported_host_muted = None;
        if vol > 0 {
            s.last_nonzero_host_vol = vol;
        }
        s.last_host_vol_cmd_at = Some(now);
        let should_send = s.last_host_vol_sent_val != Some(vol)
            && (vol == 0
                || s.last_host_vol_sent.is_none_or(|t| now.saturating_duration_since(t) >= HOST_VOL_THROTTLE));
        if should_send {
            s.last_host_vol_sent = Some(now);
            s.last_host_vol_sent_val = Some(vol);
            if let Some(c) = &s.ctrl {
                let _ = c.send(Msg::Audio(s.choice));
            }
        }
        prev_disp != vol || prev_muted != (vol == 0) || prev_hv != vol
    };
    if changed {
        crate::toolbar::refresh();
    }
}

/// Finalises a host speaker slider interaction: flushes the final target if
/// throttled during drag, then persists `audio.txt`.
pub fn commit_host_volume() {
    let changed = {
        let mut g = STATE.lock().unwrap();
        let Some(s) = g.as_mut() else { return };
        let now = Instant::now();
        s.host_vol_dragging = false;
        s.last_host_vol_cmd_at = Some(now);
        if s.last_host_vol_sent_val != Some(s.choice.host_volume) {
            s.last_host_vol_sent = Some(now);
            s.last_host_vol_sent_val = Some(s.choice.host_volume);
            if let Some(c) = &s.ctrl {
                let _ = c.send(Msg::Audio(s.choice));
            }
        }
        log!("audio: {:?} vol={}%", s.choice, s.volume);
        if let Err(e) = store(&s.device, &s.choice, s.volume) {
            log!("audio choice not saved: {e}");
        }
        true
    };
    if changed {
        crate::toolbar::refresh();
    }
}

pub fn active_rate_hz() -> u32 {
    ACTIVE_RATE_HZ.load(Ordering::Relaxed)
}

pub fn set_active_rate_hz(rate: u32) {
    let rate = rate.clamp(44_100, 192_000);
    if ACTIVE_RATE_HZ.swap(rate, Ordering::Relaxed) != rate {
        crate::toolbar::refresh();
    }
}

/// Updates the viewer's local output device sample rate and informs the host so
/// lossless mode uses `min(host_rate, viewer_rate)`.
pub fn set_viewer_rate_hz(rate: u32) {
    let rate = if rate == 0 { 0 } else { super::codec::normalize_lossless_rate(rate) };
    let mut g = STATE.lock().unwrap();
    let Some(s) = g.as_mut() else { return };
    if s.choice.max_rate_hz == rate {
        return;
    }
    s.choice.max_rate_hz = rate;
    log!("audio: viewer native rate {rate} Hz");
    if let Some(c) = &s.ctrl {
        let _ = c.send(Msg::Audio(s.stream_cfg()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(windows)]
    fn boss_mute_gates_only_local_playback() {
        set_boss_muted(true);
        let muted_playback = playback_enabled();
        set_boss_muted(false);
        assert!(!muted_playback);
    }

    #[test]
    fn muted_report_preserves_target_without_replaying_it() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let previous = STATE.lock().unwrap().replace(State {
            device: "test".into(),
            choice: AudioCfg { host_volume: 42, ..Default::default() },
            volume: 100,
            last_nonzero_vol: 100,
            reported_host_vol: None,
            reported_host_muted: None,
            last_nonzero_host_vol: 42,
            host_vol_dragging: false,
            last_host_vol_sent: None,
            last_host_vol_sent_val: Some(42),
            last_host_vol_cmd_at: None,
            ctrl: Some(tx),
        });
        let old_display = HOST_DISPLAY_VOLUME.swap(42, Ordering::Relaxed);
        let old_mute = HOST_MUTED.swap(false, Ordering::Relaxed);
        on_host_audio_state(73, true);
        assert!(host_muted());
        assert_eq!(display_host_volume(), 0);
        let saved = STATE.lock().unwrap().as_ref().unwrap().choice;
        assert_eq!(saved.host_volume, 42);
        assert_eq!(parse_line(&format_line("test", &saved, 100)).unwrap().1, saved);
        assert_eq!(choice().host_volume, HOST_VOL_UNCHANGED);
        set_viewer_rate_hz(48_000);
        assert!(matches!(rx.try_recv(), Ok(Msg::Audio(c)) if c.host_volume == HOST_VOL_UNCHANGED));
        on_host_audio_state(68, false);
        assert_eq!(display_host_volume(), 68);
        assert_eq!(choice().host_volume, 68);
        on_host_audio_state(68, true);
        set_host_volume_live(42);
        assert_eq!(display_host_volume(), 42);
        assert!(!host_muted());
        assert!(matches!(rx.try_recv(), Ok(Msg::Audio(c)) if c.host_volume == 42));
        on_host_audio_state(68, true); // Stale echo while dragging.
        assert_eq!(choice().host_volume, 42);
        {
            let mut guard = STATE.lock().unwrap();
            let s = guard.as_mut().unwrap();
            s.host_vol_dragging = false;
            s.last_host_vol_cmd_at = Some(Instant::now());
        }
        on_host_audio_state(68, true); // Still guarded after mouse-up.
        assert_eq!(display_host_volume(), 42);
        STATE.lock().unwrap().as_mut().unwrap().last_host_vol_cmd_at = Instant::now().checked_sub(HOST_VOL_ECHO_GUARD);
        on_host_audio_state(68, true); // Same authoritative state, sampled after the guard.
        assert_eq!(display_host_volume(), 0);
        assert_eq!(choice().host_volume, HOST_VOL_UNCHANGED);
        assert!(rx.try_recv().is_err());
        *STATE.lock().unwrap() = previous;
        HOST_DISPLAY_VOLUME.store(old_display, Ordering::Relaxed);
        HOST_MUTED.store(old_mute, Ordering::Relaxed);
    }

    #[test]
    fn lines_round_trip() {
        for (c, vol) in [
            (AudioCfg::default(), 100),
            (AudioCfg::default(), 35),
            (
                AudioCfg {
                    enabled: false,
                    channels: 1,
                    lossless: false,
                    max_rate_hz: 0,
                    host_volume: 0,
                },
                100,
            ),
            (
                AudioCfg {
                    enabled: true,
                    channels: 1,
                    lossless: true,
                    max_rate_hz: 0,
                    host_volume: HOST_VOL_UNCHANGED,
                },
                60,
            ),
            (
                AudioCfg {
                    enabled: true,
                    channels: 2,
                    lossless: true,
                    max_rate_hz: 0,
                    host_volume: 0,
                },
                100,
            ),
            (
                AudioCfg {
                    enabled: true,
                    channels: 2,
                    lossless: false,
                    max_rate_hz: 0,
                    host_volume: 45,
                },
                100,
            ),
            (
                AudioCfg {
                    enabled: true,
                    channels: 2,
                    lossless: true,
                    max_rate_hz: 0,
                    host_volume: 100,
                },
                75,
            ),
        ] {
            let line = format_line("dev-123", &c, vol);
            if c.host_volume == HOST_VOL_UNCHANGED {
                assert!(line.split('\t').count() <= 6, "unexpected 7th col: {line}");
            } else {
                assert_eq!(line.split('\t').count(), 7, "expected 7th col: {line}");
            }
            assert_eq!(parse_line(&line), Some(("dev-123", c, vol)), "{line}");
        }
        // Old 4/5/6-column lines turn the mute column into host_volume (0 or HOST_VOL_UNCHANGED).
        assert_eq!(
            parse_line("dev-old\t1\tstereo\t1"),
            Some((
                "dev-old",
                AudioCfg { enabled: true, channels: 2, lossless: false, max_rate_hz: 0, host_volume: 0 },
                100,
            ))
        );
        assert_eq!(
            parse_line("dev-old0\t1\tstereo\t0"),
            Some((
                "dev-old0",
                AudioCfg {
                    enabled: true,
                    channels: 2,
                    lossless: false,
                    max_rate_hz: 0,
                    host_volume: HOST_VOL_UNCHANGED,
                },
                100,
            ))
        );
        assert_eq!(
            parse_line("dev-5col\t1\tstereo\t0\tlossless"),
            Some((
                "dev-5col",
                AudioCfg {
                    enabled: true,
                    channels: 2,
                    lossless: true,
                    max_rate_hz: 0,
                    host_volume: HOST_VOL_UNCHANGED,
                },
                100,
            ))
        );
        assert_eq!(
            parse_line("dev-6col-muted\t1\tmono\t1\tlossless\t40"),
            Some((
                "dev-6col-muted",
                AudioCfg { enabled: true, channels: 1, lossless: true, max_rate_hz: 0, host_volume: 0 },
                40,
            ))
        );
        assert_eq!(
            parse_line("dev-6col-unmuted\t1\tmono\t0\tlossless\t40"),
            Some((
                "dev-6col-unmuted",
                AudioCfg {
                    enabled: true,
                    channels: 1,
                    lossless: true,
                    max_rate_hz: 0,
                    host_volume: HOST_VOL_UNCHANGED,
                },
                40,
            ))
        );
        assert_eq!(
            parse_line("dev-7col-dash\t1\tstereo\t1\topus\t80\t-"),
            Some((
                "dev-7col-dash",
                AudioCfg {
                    enabled: true,
                    channels: 2,
                    lossless: false,
                    max_rate_hz: 0,
                    host_volume: HOST_VOL_UNCHANGED,
                },
                80,
            ))
        );
        assert_eq!(parse_line("\t1\tstereo\t0"), None);
        assert_eq!(parse_line("dev\t2\tstereo\t0"), None);
        assert_eq!(parse_line("dev\t1\tquad\t0"), None);
        assert_eq!(parse_line("dev\t1\tmono\tx"), None);
        assert_eq!(parse_line("dev\t1\tmono\t0\tflac"), None);
        assert_eq!(parse_line("dev\t1\tmono"), None);
        assert_eq!(parse_line("dev\t1\tstereo\t0\topus\t101"), None);
        assert_eq!(parse_line("dev\t1\tstereo\t0\topus\t80\t101"), None);
        assert_eq!(parse_line("dev\t1\tstereo\t0\topus\t80\tabc"), None);
        assert_eq!(parse_line("dev\t1\tstereo\t0\topus\t80\t50\textra"), None);
    }
}
