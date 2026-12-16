//! macOS: system sound capture (Core Audio Process Tap on 14.2+ with
//! ScreenCaptureKit fallback), the host speaker's volume (CoreAudio) and the
//! viewer's playback (the default output audio unit), with the same API as
//! `audio/wasapi.rs`. Packets, jitter handling, codecs and the wire format are
//! shared with Windows (`codec`, `red`, `rc_audio`).

use std::{
    collections::{BTreeMap, VecDeque},
    ffi::c_void,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering},
        mpsc,
    },
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Result, bail};
use bytes::Bytes;
use iroh::endpoint::RecvStream;
use rc_audio::{JitterCtrl, volume_gain};
use rc_stream::wire::{T_AUDIO, T_AUDIO_PCM24};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, error::TryRecvError};

use super::codec::{
    CODEC_OPUS, CODEC_PCM24, Decoder, DownmixResampler, Encoder, FRAME_SAMPLES, MAX_PACKET_BYTES, SAMPLE_RATE,
    SilenceGate, decode_pcm24, encode_pcm24, normalize_lossless_rate,
};
use crate::{log, proto::HOST_VOL_UNCHANGED};

/// Maximum lossless audio frame payload size accepted over the uni-stream (64 KB).
const MAX_LOSSLESS_FRAME: usize = 65_536;
/// Playback buffer kept in the output ring beyond the jitter target.
const OUTPUT_HEADROOM_MS: u32 = 25;
/// ScreenCaptureKit delivers system sound at this rate (`stream_config`).
const CAPTURE_RATE: u32 = 48_000;

// ---- CoreAudio / AudioToolbox

const fn fcc(s: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*s)
}

#[repr(C)]
struct PropAddr {
    selector: u32,
    scope: u32,
    element: u32,
}

#[repr(C)]
struct ComponentDesc {
    kind: u32,
    sub_kind: u32,
    manufacturer: u32,
    flags: u32,
    flags_mask: u32,
}

#[repr(C)]
#[derive(Default)]
struct StreamDesc {
    sample_rate: f64,
    format_id: u32,
    format_flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels_per_frame: u32,
    bits_per_channel: u32,
    reserved: u32,
}

#[repr(C)]
struct AudioBuffer {
    channels: u32,
    size: u32,
    data: *mut c_void,
}

#[repr(C)]
struct AudioBufferList {
    count: u32,
    buffers: [AudioBuffer; 1],
}

type RenderCallback =
    unsafe extern "C" fn(refcon: *mut c_void, flags: *mut u32, ts: *const c_void, bus: u32, frames: u32, data: *mut AudioBufferList) -> i32;

#[repr(C)]
struct RenderCallbackStruct {
    proc_: RenderCallback,
    refcon: *mut c_void,
}

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectGetPropertyData(
        obj: u32,
        addr: *const PropAddr,
        qual_size: u32,
        qual: *const c_void,
        size: *mut u32,
        out: *mut c_void,
    ) -> i32;
    fn AudioObjectSetPropertyData(obj: u32, addr: *const PropAddr, qual_size: u32, qual: *const c_void, size: u32, data: *const c_void)
    -> i32;
    fn AudioObjectHasProperty(obj: u32, addr: *const PropAddr) -> u8;
    fn AudioObjectIsPropertySettable(obj: u32, addr: *const PropAddr, out_is_settable: *mut u8) -> i32;
}

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AudioComponentFindNext(component: *mut c_void, desc: *const ComponentDesc) -> *mut c_void;
    fn AudioComponentInstanceNew(component: *mut c_void, out: *mut *mut c_void) -> i32;
    fn AudioComponentInstanceDispose(unit: *mut c_void) -> i32;
    fn AudioUnitSetProperty(unit: *mut c_void, id: u32, scope: u32, element: u32, data: *const c_void, size: u32) -> i32;
    fn AudioUnitInitialize(unit: *mut c_void) -> i32;
    fn AudioUnitUninitialize(unit: *mut c_void) -> i32;
    fn AudioOutputUnitStart(unit: *mut c_void) -> i32;
    fn AudioOutputUnitStop(unit: *mut c_void) -> i32;
}

const SYSTEM_OBJECT: u32 = 1;
const SCOPE_GLOBAL: u32 = fcc(b"glob");
const SCOPE_OUTPUT: u32 = fcc(b"outp");
const ELEMENT_MAIN: u32 = 0;
const DEFAULT_OUTPUT_DEVICE: u32 = fcc(b"dOut");
const NOMINAL_SAMPLE_RATE: u32 = fcc(b"nsrt");
const VIRTUAL_MAIN_VOLUME: u32 = fcc(b"vmvc");
const VOLUME_SCALAR: u32 = fcc(b"volm");
const MUTE: u32 = fcc(b"mute");

fn get<T: Copy>(obj: u32, selector: u32, scope: u32, element: u32, init: T) -> Option<T> {
    let addr = PropAddr { selector, scope, element };
    let mut v = init;
    let mut size = std::mem::size_of::<T>() as u32;
    unsafe {
        if AudioObjectHasProperty(obj, &addr) == 0 {
            return None;
        }
        (AudioObjectGetPropertyData(obj, &addr, 0, std::ptr::null(), &mut size, &mut v as *mut T as *mut c_void) == 0).then_some(v)
    }
}

fn set<T: Copy>(obj: u32, selector: u32, scope: u32, element: u32, v: T) -> bool {
    let addr = PropAddr { selector, scope, element };
    unsafe {
        AudioObjectHasProperty(obj, &addr) != 0
            && AudioObjectSetPropertyData(obj, &addr, 0, std::ptr::null(), std::mem::size_of::<T>() as u32, &v as *const T as *const c_void)
                == 0
    }
}

fn default_output_device() -> Option<u32> {
    get(SYSTEM_OBJECT, DEFAULT_OUTPUT_DEVICE, SCOPE_GLOBAL, ELEMENT_MAIN, 0u32).filter(|&d| d != 0)
}

fn device_rate(dev: u32) -> Option<u32> {
    get(dev, NOMINAL_SAMPLE_RATE, SCOPE_GLOBAL, ELEMENT_MAIN, 0f64).map(|r| r.round() as u32).filter(|&r| r > 0)
}

fn default_render_rate() -> Option<(u32, u32)> {
    let dev = default_output_device()?;
    Some((dev, normalize_lossless_rate(device_rate(dev)?)))
}

/// Probes the local default output device's native sample rate (0 if unavailable).
pub fn local_render_rate() -> u32 {
    default_render_rate().map(|(_, r)| r).unwrap_or(0)
}

fn effective_lossless_rate(host_rate: u32, viewer_max_rate: u32) -> u32 {
    let h = normalize_lossless_rate(host_rate);
    if viewer_max_rate == 0 { h } else { h.min(normalize_lossless_rate(viewer_max_rate)) }
}

/// The output volume (0..=1): the device's main control, else its first channels'.
fn read_volume(dev: u32) -> Option<f32> {
    if let Some(v) = get(dev, VIRTUAL_MAIN_VOLUME, SCOPE_OUTPUT, ELEMENT_MAIN, 0f32) {
        return Some(v);
    }
    if let Some(v) = get(dev, VOLUME_SCALAR, SCOPE_OUTPUT, ELEMENT_MAIN, 0f32) {
        return Some(v);
    }
    let ch: Vec<f32> = (1..=2).filter_map(|e| get(dev, VOLUME_SCALAR, SCOPE_OUTPUT, e, 0f32)).collect();
    (!ch.is_empty()).then(|| ch.iter().sum::<f32>() / ch.len() as f32)
}

fn write_volume(dev: u32, v: f32) -> bool {
    if set(dev, VIRTUAL_MAIN_VOLUME, SCOPE_OUTPUT, ELEMENT_MAIN, v) || set(dev, VOLUME_SCALAR, SCOPE_OUTPUT, ELEMENT_MAIN, v) {
        return true;
    }
    let mut any = false;
    for e in 1..=2 {
        any |= set(dev, VOLUME_SCALAR, SCOPE_OUTPUT, e, v);
    }
    any
}

fn is_settable(obj: u32, selector: u32, scope: u32, element: u32) -> bool {
    let addr = PropAddr { selector, scope, element };
    let mut settable = 0u8;
    unsafe {
        AudioObjectHasProperty(obj, &addr) != 0
            && AudioObjectIsPropertySettable(obj, &addr, &mut settable) == 0
            && settable != 0
    }
}

fn supports_mute_set(dev: u32) -> bool {
    is_settable(dev, MUTE, SCOPE_OUTPUT, ELEMENT_MAIN)
        || (1..=2).any(|e| is_settable(dev, MUTE, SCOPE_OUTPUT, e))
}

fn read_mute(dev: u32) -> Option<bool> {
    if let Some(m) = get(dev, MUTE, SCOPE_OUTPUT, ELEMENT_MAIN, 0u32) {
        return Some(m != 0);
    }
    let ch: Vec<bool> = (1..=2).filter_map(|e| get(dev, MUTE, SCOPE_OUTPUT, e, 0u32).map(|m| m != 0)).collect();
    (!ch.is_empty()).then(|| ch.iter().all(|&m| m))
}

fn write_mute(dev: u32, on: bool) -> bool {
    let v = on as u32;
    if is_settable(dev, MUTE, SCOPE_OUTPUT, ELEMENT_MAIN) {
        return set(dev, MUTE, SCOPE_OUTPUT, ELEMENT_MAIN, v);
    }
    let settable: Vec<u32> = (1..=2).filter(|&e| is_settable(dev, MUTE, SCOPE_OUTPUT, e)).collect();
    if settable.len() != 2 {
        return false;
    }
    settable.into_iter().all(|e| set(dev, MUTE, SCOPE_OUTPUT, e, v))
}

fn normalize_host_target(target: u8) -> u8 {
    if target <= 100 { target } else { HOST_VOL_UNCHANGED }
}

fn scalar_to_pct(scalar: f32) -> u8 {
    if !scalar.is_finite() {
        return 0;
    }
    (scalar.clamp(0.0, 1.0) * 100.0).round() as u8
}

fn pct_to_scalar(pct: u8) -> f32 {
    (pct.min(100) as f32 / 100.0).clamp(0.0, 1.0)
}

/// Controls the host's default output volume (`0..=100%`), as on Windows: the
/// prior volume or mute state is not restored on disconnect.
pub struct HostVolumeGuard {
    target: u8,
    last_attempted: Option<(u32, u8)>,
    last_applied: Option<(u32, u8)>,
    last_reported: Option<(u8, bool)>,
}

impl HostVolumeGuard {
    pub fn new() -> Self {
        Self { target: HOST_VOL_UNCHANGED, last_attempted: None, last_applied: None, last_reported: None }
    }

    pub fn invalidate_applied(&mut self) {
        // A repeated command may reassert a successful write, not a rejected one.
        if self.last_applied.take().is_some() {
            self.last_attempted = None;
        }
    }

    pub fn is_output_silenced(&self) -> bool {
        self.last_reported.is_some_and(|(vol, muted)| muted || vol == 0)
    }

    pub fn set_target(&mut self, target: u8) -> Option<(u8, bool)> {
        let target = normalize_host_target(target);
        if self.target == target && (target == HOST_VOL_UNCHANGED || self.last_attempted.is_some()) {
            return None;
        }
        self.target = target;
        self.last_attempted = None;
        self.last_applied = None;
        self.sample_state(false)
    }

    pub fn poll(&mut self) -> Option<(u8, bool)> {
        self.sample_state(true)
    }

    fn apply_once(&mut self, dev: u32, write: impl FnOnce(u32, u8) -> bool) {
        let key = (dev, self.target);
        if self.target <= 100 && self.last_attempted != Some(key) {
            self.last_attempted = Some(key);
            self.last_applied = write(dev, self.target).then_some(key);
        }
    }

    fn write_target(dev: u32, target: u8) -> bool {
        if target == 0 {
            write_mute(dev, true) || write_volume(dev, 0.0)
        } else {
            let v = write_volume(dev, pct_to_scalar(target));
            let can_mute = supports_mute_set(dev);
            let unmute_ok = if can_mute {
                write_mute(dev, false)
            } else {
                read_mute(dev) != Some(true)
            };
            (v || (can_mute && read_volume(dev).is_none())) && unmute_ok
        }
    }

    fn sample_state(&mut self, polling: bool) -> Option<(u8, bool)> {
        let dev = default_output_device()?;
        self.apply_once(dev, Self::write_target);
        // Sample the same device even when hardware rejected or quantized a write.
        let vol = read_volume(dev).map(scalar_to_pct);
        let mute = read_mute(dev);
        let state = match (vol, mute) {
            (Some(v), m) => (v, m.unwrap_or(false)),
            (None, Some(m)) => (self.last_reported.map(|(v, _)| v).unwrap_or(100), m),
            (None, None) => return None,
        };
        self.report(state, polling)
    }

    fn report(&mut self, state: (u8, bool), polling: bool) -> Option<(u8, bool)> {
        let changed = self.last_reported.replace(state) != Some(state);
        // There is no mouse-up on the wire. Even a delayed one-shot can land
        // during a long drag. Use the existing 1 Hz poll while a volume target
        // is active; command echoes and passive monitoring remain deduplicated.
        (changed || (polling && self.target <= 100)).then_some(state)
    }
}

impl Default for HostVolumeGuard {
    fn default() -> Self {
        Self::new()
    }
}

// ---- capture

pub struct CaptureState {
    pub stop: AtomicBool,
    pub enabled: AtomicBool,
    pub channels: AtomicU8,
    pub lossless: AtomicBool,
    pub max_rate_hz: AtomicU32,
    pub host_volume: AtomicU8,
    pub host_volume_gen: AtomicU32,
    pub red_level: Arc<AtomicU8>,
}

impl CaptureState {
    pub fn new(enabled: bool, channels: u8, lossless: bool) -> Self {
        Self::new_with_red_level(enabled, channels, lossless, Arc::new(AtomicU8::new(0)))
    }

    pub fn new_with_red_level(enabled: bool, channels: u8, lossless: bool, red_level: Arc<AtomicU8>) -> Self {
        Self {
            stop: AtomicBool::new(false),
            enabled: AtomicBool::new(enabled),
            channels: AtomicU8::new(channels.clamp(1, 2)),
            lossless: AtomicBool::new(lossless),
            max_rate_hz: AtomicU32::new(0),
            host_volume: AtomicU8::new(HOST_VOL_UNCHANGED),
            host_volume_gen: AtomicU32::new(0),
            red_level,
        }
    }
}

pub enum CaptureEvent<'a> {
    Packet { codec: u8, seq: u16, ch: u8, rate: u32, payload: &'a [u8] },
    HostState { volume: u8, muted: bool },
}

enum CaptureGuard {
    Tap(crate::mactap::Capture),
    Sck(crate::macsck::Capture),
}

impl CaptureGuard {
    fn is_tap(&self) -> bool {
        matches!(self, Self::Tap(_))
    }

    fn stopped(&self) -> bool {
        match self {
            Self::Tap(c) => c.stopped(),
            Self::Sck(c) => c.stopped(),
        }
    }

    fn tap_callbacks(&self) -> Option<u64> {
        match self {
            Self::Tap(c) => Some(c.callbacks_seen()),
            Self::Sck(_) => None,
        }
    }
}

/// Keeps ScreenCaptureKit active while the host speaker is audible until
/// Core Audio Process Tap is actually needed (speaker muted or volume == 0)
/// or has already proven it can deliver non-silent audio in this session.
fn should_use_tap(tap_disabled: bool, tap_verified: bool, host_silenced: bool) -> bool {
    !tap_disabled && (tap_verified || host_silenced)
}

pub struct CaptureLoop;

impl CaptureLoop {
    /// Runs the capture loop and emits encoded audio packets and host speaker volume/mute updates.
    pub fn run(shared: &CaptureState, mut emit: impl FnMut(CaptureEvent<'_>) -> bool) -> Result<()> {
        let mut vol_guard = HostVolumeGuard::new();
        let mut last_vol_gen = shared.host_volume_gen.load(Ordering::Relaxed);
        let init_state = match vol_guard.set_target(shared.host_volume.load(Ordering::Relaxed)) {
            Some(s) => Some(s),
            None => vol_guard.poll(),
        };
        if let Some((volume, muted)) = init_state
            && !emit(CaptureEvent::HostState { volume, muted })
        {
            return Ok(());
        }
        let mut encoder = Encoder::new(2)?;
        let mut resampler = DownmixResampler::new();
        let mut gate = SilenceGate::new();
        let mut pcm_acc: Vec<f32> = Vec::new();
        let mut opus_buf = [0u8; MAX_PACKET_BYTES];
        let mut pcm24_buf: Vec<u8> = Vec::new();
        let mut seq: u16 = 0;
        let mut last_idle_poll = Instant::now();
        let mut failures = 0u32;
        let mut tap_fallback_logged = false;
        let mut tap_disabled = false;
        let mut tap_verified = false;
        let mut tap_stops = 0u32;

        while !shared.stop.load(Ordering::Relaxed) {
            let cur_gen = shared.host_volume_gen.load(Ordering::Relaxed);
            if cur_gen != last_vol_gen {
                last_vol_gen = cur_gen;
                vol_guard.invalidate_applied();
            }
            if let Some((volume, muted)) = vol_guard.set_target(shared.host_volume.load(Ordering::Relaxed))
                && !emit(CaptureEvent::HostState { volume, muted })
            {
                return Ok(());
            }
            if !shared.enabled.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(50));
                if last_idle_poll.elapsed() >= Duration::from_secs(1) {
                    last_idle_poll = Instant::now();
                    if let Some((volume, muted)) = vol_guard.poll()
                        && !emit(CaptureEvent::HostState { volume, muted })
                    {
                        return Ok(());
                    }
                }
                continue;
            }

            let cur_lossless = shared.lossless.load(Ordering::Relaxed);
            let cur_max_rate = shared.max_rate_hz.load(Ordering::Relaxed);

            let (tx, rx) = mpsc::sync_channel::<crate::macsck::Sound>(64);
            let want_tap = should_use_tap(tap_disabled, tap_verified, vol_guard.is_output_silenced());
            let tap_attempt = if !want_tap {
                None
            } else {
                let tx_tap = tx.clone();
                Some(crate::mactap::Capture::start(Box::new(move |s| {
                    let _ = tx_tap.try_send(s);
                })))
            };
            let (cap, cap_rate, backend) = match tap_attempt {
                Some(Ok(c)) => {
                    drop(tx);
                    tap_fallback_logged = false;
                    let rate = c.sample_rate();
                    (CaptureGuard::Tap(c), rate, "Core Audio Process Tap")
                }
                tap_other => {
                    if let Some(Err(tap_err)) = tap_other {
                        tap_disabled = true;
                        if !tap_fallback_logged {
                            tap_fallback_logged = true;
                            log!("audio capture: Core Audio Process Tap unavailable ({tap_err:#}), falling back to ScreenCaptureKit");
                        }
                    }
                    match crate::macsck::Capture::sound(Box::new(move |s| {
                        let _ = tx.try_send(s);
                    })) {
                        Ok(c) => (CaptureGuard::Sck(c), CAPTURE_RATE, "ScreenCaptureKit"),
                        Err(e) => {
                            failures += 1;
                            if failures == 1 || failures % 30 == 0 {
                                log!("audio capture: {e:#}");
                            }
                            if failures >= 3 && !crate::macsys::can_capture_screen() {
                                bail!("system sound needs the Screen Recording permission");
                            }
                            std::thread::sleep(Duration::from_secs(2));
                            continue;
                        }
                    }
                }
            };
            let target_rate = if cur_lossless { effective_lossless_rate(cap_rate, cur_max_rate) } else { SAMPLE_RATE };
            let mode = if cur_lossless { "lossless PCM24" } else { "Opus" };
            failures = 0;
            log!("audio capture: {backend} {cap_rate} Hz -> {target_rate} Hz ({mode})");

            let mut last_ch = shared.channels.load(Ordering::Relaxed).clamp(1, 2);
            // Unlike Instant on macOS, wall time includes sleep. Recheck before
            // emitting the first buffered packet after a wake or clock jump.
            let mut last_dev_check = SystemTime::now();
            let mut last_tap_cb = cap.tap_callbacks().unwrap_or(0);
            let mut last_tap_cb_at = Instant::now();
            let frame_samples = if cur_lossless { (target_rate as usize / 100).max(1) } else { FRAME_SAMPLES };
            let hangover_frames = if cur_lossless { 50 } else { 25 };
            pcm_acc.clear();
            resampler.reset();
            gate.reset();

            'reopen: while !shared.stop.load(Ordering::Relaxed) && shared.enabled.load(Ordering::Relaxed) {
                let cur_gen = shared.host_volume_gen.load(Ordering::Relaxed);
                if cur_gen != last_vol_gen {
                    last_vol_gen = cur_gen;
                    vol_guard.invalidate_applied();
                }
                if let Some((volume, muted)) = vol_guard.set_target(shared.host_volume.load(Ordering::Relaxed))
                    && !emit(CaptureEvent::HostState { volume, muted })
                {
                    return Ok(());
                }
                let want_tap_now = should_use_tap(tap_disabled, tap_verified, vol_guard.is_output_silenced());
                if want_tap_now != cap.is_tap() {
                    if want_tap_now {
                        log!("audio capture: host speaker silenced; switching to Core Audio Process Tap");
                    } else {
                        log!("audio capture: host speaker unmuted before Process Tap audio verified; switching back to ScreenCaptureKit");
                    }
                    break 'reopen;
                }
                if shared.lossless.load(Ordering::Relaxed) != cur_lossless {
                    break 'reopen;
                }
                if cur_lossless && shared.max_rate_hz.load(Ordering::Relaxed) != cur_max_rate {
                    break 'reopen;
                }
                let ch = shared.channels.load(Ordering::Relaxed).clamp(1, 2);
                if ch != last_ch {
                    last_ch = ch;
                    pcm_acc.clear();
                    resampler.reset();
                    gate.reset();
                }

                match rx.recv_timeout(Duration::from_millis(20)) {
                    Ok(s) => {
                        resampler.process_f32(&s.samples, s.rate, s.channels as usize, target_rate, ch as usize, &mut pcm_acc);
                        while let Ok(s) = rx.try_recv() {
                            resampler.process_f32(&s.samples, s.rate, s.channels as usize, target_rate, ch as usize, &mut pcm_acc);
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break 'reopen,
                }
                if last_dev_check.elapsed().unwrap_or(Duration::MAX) >= Duration::from_secs(1) {
                    last_dev_check = SystemTime::now();
                    if let Some((volume, muted)) = vol_guard.poll()
                        && !emit(CaptureEvent::HostState { volume, muted })
                    {
                        return Ok(());
                    }
                    if let CaptureGuard::Tap(tap) = &cap && tap.format_changed() {
                        log!("audio capture: output device or tap format changed; reopening");
                        break 'reopen;
                    }
                }
                if let Some(cb) = cap.tap_callbacks() {
                    if cb != last_tap_cb {
                        last_tap_cb = cb;
                        last_tap_cb_at = Instant::now();
                    } else if last_tap_cb_at.elapsed() >= Duration::from_secs(3) {
                        log!("audio capture: Core Audio Process Tap stalled (no callbacks for 3s); falling back to ScreenCaptureKit");
                        tap_disabled = true;
                        break 'reopen;
                    }
                }
                if cap.stopped() {
                    log!("audio capture: the stream stopped");
                    if cap.tap_callbacks().is_some() {
                        tap_stops += 1;
                        if tap_stops >= 2 {
                            log!("audio capture: Core Audio Process Tap stopped repeatedly; falling back to ScreenCaptureKit");
                            tap_disabled = true;
                        }
                    }
                    break 'reopen;
                }

                let frame_floats = frame_samples * ch as usize;
                if pcm_acc.len() > frame_floats * 12 {
                    let drop_n = ((pcm_acc.len() - frame_floats * 2) / ch as usize) * ch as usize;
                    pcm_acc.drain(..drop_n);
                }
                let mut consumed = 0;
                while pcm_acc.len() - consumed >= frame_floats {
                    let frame = &pcm_acc[consumed..consumed + frame_floats];
                    if gate.check_hangover(frame, hangover_frames) {
                        if cap.is_tap() {
                            tap_verified = true;
                        }
                        if cur_lossless {
                            encode_pcm24(frame, &mut pcm24_buf);
                            if !emit(CaptureEvent::Packet { codec: CODEC_PCM24, seq, ch, rate: target_rate, payload: &pcm24_buf }) {
                                return Ok(());
                            }
                            seq = seq.wrapping_add(1);
                        } else {
                            encoder.set_red_level(shared.red_level.load(Ordering::Relaxed));
                            if let Ok(len) = encoder.encode(ch, frame, &mut opus_buf) {
                                if !emit(CaptureEvent::Packet { codec: CODEC_OPUS, seq, ch, rate: SAMPLE_RATE, payload: &opus_buf[..len] }) {
                                    return Ok(());
                                }
                                seq = seq.wrapping_add(1);
                            }
                        }
                    }
                    consumed += frame_floats;
                }
                if consumed > 0 {
                    pcm_acc.drain(..consumed);
                }
            }

            drop(cap);
            last_idle_poll = Instant::now();
            if !shared.stop.load(Ordering::Relaxed) && shared.enabled.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        Ok(())
    }
}

/// Reads framed lossless PCM24 packets from a `STREAM_AUDIO` unidirectional QUIC stream
/// and forwards them into the viewer's audio player channel.
pub async fn recv_lossless_stream(mut r: RecvStream, tx: UnboundedSender<Bytes>) {
    let mut len_buf = [0u8; 4];
    loop {
        if r.read_exact(&mut len_buf).await.is_err() {
            break;
        }
        let len = u32::from_be_bytes(len_buf) as usize;
        if !(8..=MAX_LOSSLESS_FRAME).contains(&len) {
            let _ = r.stop(0u32.into());
            break;
        }
        let mut body = vec![0u8; len];
        if r.read_exact(&mut body).await.is_err() {
            break;
        }
        if body[0] != CODEC_PCM24 {
            continue;
        }
        body[0] = T_AUDIO_PCM24;
        if tx.send(Bytes::from(body)).is_err() {
            let _ = r.stop(0u32.into());
            break;
        }
    }
}

struct ParsedPkt {
    codec: u8,
    seq: u16,
    ch: u8,
    rate: u32,
    payload: Bytes,
    is_redundant: bool,
}

fn parse_incoming_pkts(d: Bytes) -> Option<Vec<ParsedPkt>> {
    match *d.first()? {
        T_AUDIO | rc_stream::wire::T_AUDIO_RED => {
            let frames = super::red::decode_audio_datagram(&d)?;
            Some(
                frames
                    .into_iter()
                    .map(|f| ParsedPkt {
                        codec: CODEC_OPUS,
                        seq: f.seq,
                        ch: f.ch,
                        rate: SAMPLE_RATE,
                        payload: f.payload,
                        is_redundant: f.is_redundant,
                    })
                    .collect(),
            )
        }
        T_AUDIO_PCM24 if d.len() >= 8 => {
            let rate = normalize_lossless_rate(u32::from_be_bytes([d[4], d[5], d[6], d[7]]));
            Some(vec![ParsedPkt {
                codec: CODEC_PCM24,
                seq: u16::from_be_bytes([d[1], d[2]]),
                ch: d[3].clamp(1, 2),
                rate,
                payload: d.slice(8..),
                is_redundant: false,
            }])
        }
        _ => None,
    }
}

fn drain_rx(rx: &mut UnboundedReceiver<Bytes>) -> bool {
    loop {
        match rx.try_recv() {
            Ok(_) => {}
            Err(TryRecvError::Empty) => return true,
            Err(TryRecvError::Disconnected) => return false,
        }
    }
}

/// Keeps at most ~2 ms of buffered audio and fades it to 0.0 so codec
/// switches do not click or pop.
fn fade_out_tail(pcm_queue: &mut VecDeque<f32>, rate: u32, ch: usize) {
    if ch == 0 {
        pcm_queue.clear();
        return;
    }
    let fade_frames = (rate as usize / 500).max(1);
    let keep_floats = fade_frames * ch;
    if pcm_queue.len() > keep_floats {
        pcm_queue.truncate(keep_floats);
    }
    let actual_frames = pcm_queue.len() / ch;
    if actual_frames == 0 {
        pcm_queue.clear();
        return;
    }
    for f in 0..actual_frames {
        let gain = 1.0 - (f + 1) as f32 / actual_frames as f32;
        for c in 0..ch {
            if let Some(s) = pcm_queue.get_mut(f * ch + c) {
                *s *= gain;
            }
        }
    }
}

// ---- playback

/// Samples waiting for the output unit (interleaved stereo f32). The render
/// callback takes from the front; what it finds missing plays as silence.
struct Ring {
    q: Mutex<VecDeque<f32>>,
}

unsafe extern "C" fn render(
    refcon: *mut c_void,
    _flags: *mut u32,
    _ts: *const c_void,
    _bus: u32,
    frames: u32,
    data: *mut AudioBufferList,
) -> i32 {
    let ring = unsafe { &*(refcon as *const Ring) };
    let list = unsafe { &mut *data };
    if list.count == 0 {
        return 0;
    }
    let b = &mut list.buffers[0];
    let n = (frames as usize * 2).min(b.size as usize / 4);
    let out = unsafe { std::slice::from_raw_parts_mut(b.data as *mut f32, n) };
    let mut q = ring.q.lock().unwrap_or_else(|e| e.into_inner());
    for s in out.iter_mut() {
        *s = q.pop_front().unwrap_or(0.0);
    }
    0
}

/// The default output audio unit (it follows the system's output device).
struct Output {
    unit: *mut c_void,
    ring: *const Ring,
    rate: u32,
    running: bool,
}

const CHANNELS: usize = 2;

impl Output {
    fn open(rate: u32) -> Result<Output> {
        let desc = ComponentDesc {
            kind: fcc(b"auou"),
            sub_kind: fcc(b"def "),
            manufacturer: fcc(b"appl"),
            flags: 0,
            flags_mask: 0,
        };
        unsafe {
            let comp = AudioComponentFindNext(std::ptr::null_mut(), &desc);
            if comp.is_null() {
                bail!("no default output audio unit");
            }
            let mut unit = std::ptr::null_mut();
            let st = AudioComponentInstanceNew(comp, &mut unit);
            if st != 0 || unit.is_null() {
                bail!("AudioComponentInstanceNew: {st}");
            }
            let ring = Arc::into_raw(Arc::new(Ring { q: Mutex::new(VecDeque::new()) }));
            let out = Output { unit, ring, rate, running: false };
            let fmt = StreamDesc {
                sample_rate: rate as f64,
                format_id: fcc(b"lpcm"),
                format_flags: 1 | 8, // float, packed (interleaved)
                bytes_per_packet: 4 * CHANNELS as u32,
                frames_per_packet: 1,
                bytes_per_frame: 4 * CHANNELS as u32,
                channels_per_frame: CHANNELS as u32,
                bits_per_channel: 32,
                reserved: 0,
            };
            // kAudioUnitProperty_StreamFormat on the input scope, bus 0.
            let st = AudioUnitSetProperty(unit, 8, 1, 0, &fmt as *const _ as *const c_void, std::mem::size_of::<StreamDesc>() as u32);
            if st != 0 {
                bail!("output stream format {rate} Hz: {st}");
            }
            let cb = RenderCallbackStruct { proc_: render, refcon: ring as *mut c_void };
            // kAudioUnitProperty_SetRenderCallback, input scope, bus 0.
            let st = AudioUnitSetProperty(unit, 23, 1, 0, &cb as *const _ as *const c_void, std::mem::size_of::<RenderCallbackStruct>() as u32);
            if st != 0 {
                bail!("output render callback: {st}");
            }
            let st = AudioUnitInitialize(unit);
            if st != 0 {
                bail!("AudioUnitInitialize: {st}");
            }
            Ok(out)
        }
    }

    fn ring(&self) -> &Ring {
        unsafe { &*self.ring }
    }

    /// Frames queued and not played yet.
    fn padding(&self) -> usize {
        self.ring().q.lock().unwrap().len() / CHANNELS
    }

    fn start(&mut self) -> Result<()> {
        if !self.running {
            let st = unsafe { AudioOutputUnitStart(self.unit) };
            if st != 0 {
                bail!("AudioOutputUnitStart: {st}");
            }
            self.running = true;
        }
        Ok(())
    }

    fn stop(&mut self) {
        if self.running {
            unsafe { AudioOutputUnitStop(self.unit) };
            self.running = false;
        }
        self.ring().q.lock().unwrap().clear();
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        unsafe {
            AudioOutputUnitStop(self.unit);
            AudioUnitUninitialize(self.unit);
            AudioComponentInstanceDispose(self.unit);
            drop(Arc::from_raw(self.ring));
        }
    }
}

pub struct Player;

impl Player {
    /// Runs the audio player with an explicit `reset` signal (set on reconnect or
    /// host handoff so sequence numbers restarting from 0 are accepted immediately).
    pub fn run_with_reset(mut rx: UnboundedReceiver<Bytes>, stop: Arc<AtomicBool>, reset: Arc<AtomicBool>) {
        if let Err(e) = Self::run_inner(&mut rx, &stop, &reset) {
            log!("audio playback ended: {e:#}");
        }
    }

    fn run_inner(rx: &mut UnboundedReceiver<Bytes>, stop: &AtomicBool, reset: &AtomicBool) -> Result<()> {
        let mut decoder = Decoder::new(2)?;
        let mut resampler = DownmixResampler::new();
        let mut pending: BTreeMap<i64, (u8, u8, Bytes)> = BTreeMap::new();
        let mut pcm_queue: VecDeque<f32> = VecDeque::new();
        let mut decode_buf = vec![0.0f32; FRAME_SAMPLES * 2];
        let mut pcm24_f32: Vec<f32> = Vec::new();
        let mut resampled_buf: Vec<f32> = Vec::new();
        let mut last_rx: Option<(u16, i64)> = None;
        let mut expected_seq: Option<i64> = None;
        let mut last_rx_at: Option<Instant> = None;
        let mut desired_rate: u32 = SAMPLE_RATE;
        let mut cur_codec: u8 = CODEC_OPUS;
        let mut jitter = JitterCtrl::new();

        while !stop.load(Ordering::Relaxed) {
            if reset.swap(false, Ordering::AcqRel) {
                pending.clear();
                pcm_queue.clear();
                expected_seq = None;
                last_rx = None;
                last_rx_at = None;
                jitter.reset_stream();
                resampler.reset();
            }
            if let Some((_, r)) = default_render_rate() {
                super::config::set_viewer_rate_hz(r);
            }
            // The unit plays our rate; CoreAudio converts to the device's.
            let active_rate = desired_rate;
            let mut out = match Output::open(active_rate) {
                Ok(o) => o,
                Err(e) => {
                    log!("audio playback: {e:#}");
                    if !drain_rx(rx) {
                        return Ok(());
                    }
                    std::thread::sleep(Duration::from_millis(500));
                    continue;
                }
            };
            log!("audio playback: {active_rate} Hz, 2 ch (F32, default output)");
            super::config::set_active_rate_hz(active_rate);
            let fmt_rate = out.rate;
            let dev_ch = CHANNELS;
            let buffer_frames = fmt_rate as usize / 5; // 200 ms
            if super::config::viewer_enabled() {
                out.start()?;
            }

            resampler.reset();
            pcm_queue.clear();
            jitter.reset_stream();
            let mut primed = false;
            let mut first_pending_at: Option<Instant> = None;
            let mut underrun_armed = false;
            let mut last_dev_check = Instant::now();
            let mut cur_gain = if out.running { volume_gain(super::config::viewer_volume()) } else { 0.0 };
            let dev_10ms_floats = (fmt_rate as usize / 100).max(1) * dev_ch;
            let max_queue_floats = dev_10ms_floats * 12;

            'reopen: while !stop.load(Ordering::Relaxed) {
                if reset.swap(false, Ordering::AcqRel) {
                    pending.clear();
                    pcm_queue.clear();
                    expected_seq = None;
                    last_rx = None;
                    last_rx_at = None;
                    primed = false;
                    first_pending_at = None;
                    underrun_armed = false;
                    jitter.reset_stream();
                    resampler.reset();
                }

                if !super::config::viewer_enabled() {
                    if !drain_rx(rx) {
                        return Ok(());
                    }
                    out.stop();
                    cur_gain = 0.0;
                    pending.clear();
                    pcm_queue.clear();
                    expected_seq = None;
                    last_rx = None;
                    last_rx_at = None;
                    primed = false;
                    first_pending_at = None;
                    underrun_armed = false;
                    jitter.reset_stream();
                    resampler.reset();
                    std::thread::sleep(Duration::from_millis(40));
                    continue 'reopen;
                }

                if !out.running {
                    if let Some((_, r)) = default_render_rate() {
                        super::config::set_viewer_rate_hz(r);
                    }
                    last_dev_check = Instant::now();
                    out.start()?;
                }

                loop {
                    match rx.try_recv() {
                        Ok(d) => {
                            let Some(pkts) = parse_incoming_pkts(d) else {
                                continue;
                            };
                            if !super::config::viewer_enabled() {
                                continue;
                            }
                            if pcm_queue.is_empty()
                                && pending.is_empty()
                                && last_rx_at.is_some_and(|t| t.elapsed() >= Duration::from_millis(250))
                            {
                                expected_seq = None;
                                last_rx = None;
                                primed = false;
                                first_pending_at = None;
                                underrun_armed = false;
                                jitter.reset_stream();
                            }
                            last_rx_at = Some(Instant::now());
                            for pkt in pkts {
                                if pkt.codec != cur_codec
                                    && let Some((prev_u16, _)) = last_rx
                                    && (pkt.seq.wrapping_sub(prev_u16) as i16) <= 0
                                {
                                    continue;
                                }
                                if pkt.rate != active_rate {
                                    desired_rate = pkt.rate;
                                    cur_codec = pkt.codec;
                                    pending.clear();
                                    pcm_queue.clear();
                                    resampler.reset();
                                    jitter.reset_stream();
                                    last_rx = Some((pkt.seq, pkt.seq as i64));
                                    expected_seq = Some(pkt.seq as i64);
                                    pending.insert(pkt.seq as i64, (pkt.codec, pkt.ch, pkt.payload));
                                    break 'reopen;
                                }
                                if pkt.codec != cur_codec {
                                    cur_codec = pkt.codec;
                                    pending.clear();
                                    fade_out_tail(&mut pcm_queue, fmt_rate, dev_ch);
                                    resampler.reset();
                                    last_rx = None;
                                    expected_seq = None;
                                    primed = false;
                                    first_pending_at = Some(Instant::now());
                                    underrun_armed = false;
                                    jitter.reset_stream();
                                }
                                let u_seq = match last_rx {
                                    None => {
                                        last_rx = Some((pkt.seq, pkt.seq as i64));
                                        pkt.seq as i64
                                    }
                                    Some((prev_u16, prev_u)) => {
                                        let diff = pkt.seq.wrapping_sub(prev_u16) as i16 as i64;
                                        let val = prev_u + diff;
                                        if diff > 0 {
                                            last_rx = Some((pkt.seq, val));
                                        }
                                        val
                                    }
                                };
                                match expected_seq {
                                    None => {
                                        expected_seq = Some(u_seq);
                                        primed = false;
                                        first_pending_at = Some(Instant::now());
                                        jitter.reset_stream();
                                    }
                                    Some(e) if (u_seq - e).abs() > 100 => {
                                        pending.clear();
                                        pcm_queue.clear();
                                        resampler.reset();
                                        expected_seq = Some(u_seq);
                                        primed = false;
                                        first_pending_at = Some(Instant::now());
                                        underrun_armed = false;
                                        jitter.reset_stream();
                                    }
                                    _ => {}
                                }
                                if underrun_armed && !pkt.is_redundant {
                                    jitter.on_jitter_event(Instant::now());
                                    underrun_armed = false;
                                }
                                if let Some(e) = expected_seq {
                                    if u_seq >= e {
                                        pending.entry(u_seq).or_insert((pkt.codec, pkt.ch, pkt.payload));
                                        if !primed && first_pending_at.is_none() {
                                            first_pending_at = Some(Instant::now());
                                        }
                                    } else if !pkt.is_redundant {
                                        jitter.on_jitter_event(Instant::now());
                                    }
                                }
                            }
                        }
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => return Ok(()),
                    }
                }

                let padding = out.padding();
                let now = Instant::now();
                jitter.tick(now);
                let frame_ms = if cur_codec == CODEC_PCM24 { 10 } else { 20 };
                let (prime_packets, prime_timeout) = jitter.prime_params(frame_ms);
                let max_pending = jitter.max_pending(cur_codec);
                let target_frames =
                    ((fmt_rate as usize * (jitter.target_ms() + OUTPUT_HEADROOM_MS) as usize) / 1000).min(buffer_frames);

                if !primed && (pending.len() >= prime_packets || first_pending_at.is_some_and(|t| t.elapsed() >= prime_timeout)) {
                    primed = true;
                }
                if primed {
                    while pending.len() > max_pending {
                        if let Some((&k, _)) = pending.first_key_value() {
                            pending.remove(&k);
                            expected_seq = Some(k + 1);
                            jitter.clear_gap();
                        }
                    }
                    while (padding + (pcm_queue.len() / dev_ch)) < target_frames && pcm_queue.len() < max_queue_floats {
                        let Some(exp) = expected_seq else { break };
                        if let Some((codec, ch, payload)) = pending.remove(&exp) {
                            jitter.clear_gap();
                            if codec == CODEC_PCM24 {
                                decode_pcm24(&payload, &mut pcm24_f32);
                                if ch as usize == dev_ch && active_rate == fmt_rate {
                                    pcm_queue.extend(pcm24_f32.iter().copied());
                                } else {
                                    resampled_buf.clear();
                                    resampler.process_f32(&pcm24_f32, active_rate, ch as usize, fmt_rate, dev_ch, &mut resampled_buf);
                                    pcm_queue.extend(resampled_buf.iter().copied());
                                }
                            } else if let Ok(n) = decoder.decode(ch, &payload, &mut decode_buf) {
                                resampled_buf.clear();
                                resampler.process_f32(&decode_buf[..n * ch as usize], SAMPLE_RATE, ch as usize, fmt_rate, dev_ch, &mut resampled_buf);
                                pcm_queue.extend(resampled_buf.iter().copied());
                            }
                            expected_seq = Some(exp + 1);
                        } else if let Some(&next_k) = pending.keys().next() {
                            let gap = next_k - exp;
                            if gap <= 0 {
                                pending.remove(&next_k);
                                continue;
                            }
                            let sw_frames = pcm_queue.len() / dev_ch;
                            let buffered_ms = (((padding + sw_frames) as u64 * 1000) / fmt_rate as u64) as u32;
                            if jitter.should_wait_gap(now, buffered_ms) {
                                break;
                            }
                            jitter.on_jitter_event(now);
                            if cur_codec == CODEC_OPUS && (1..=3).contains(&gap) {
                                if decoder.decode_plc(&mut decode_buf).is_ok() {
                                    let ch = decoder.channels();
                                    resampled_buf.clear();
                                    resampler.process_f32(
                                        &decode_buf[..FRAME_SAMPLES * ch as usize],
                                        SAMPLE_RATE,
                                        ch as usize,
                                        fmt_rate,
                                        dev_ch,
                                        &mut resampled_buf,
                                    );
                                    pcm_queue.extend(resampled_buf.iter().copied());
                                }
                                expected_seq = Some(exp + 1);
                            } else {
                                expected_seq = Some(next_k);
                            }
                        } else {
                            break;
                        }
                    }
                    if pcm_queue.len() > max_queue_floats {
                        let drop_n = ((pcm_queue.len() - max_queue_floats) / dev_ch) * dev_ch;
                        pcm_queue.drain(..drop_n);
                    }
                    if pcm_queue.is_empty() && pending.is_empty() {
                        if last_rx_at.is_some_and(|t| t.elapsed() >= Duration::from_millis(250)) {
                            expected_seq = None;
                            last_rx = None;
                            primed = false;
                            first_pending_at = None;
                            underrun_armed = false;
                            jitter.reset_stream();
                        } else if padding == 0 && last_rx_at.is_none_or(|t| t.elapsed() >= Duration::from_millis(120)) {
                            primed = false;
                            first_pending_at = None;
                            underrun_armed = false;
                            jitter.reset_stream();
                        }
                    }
                }

                let avail = target_frames.saturating_sub(padding);
                let frames_to_write = avail.min(pcm_queue.len() / dev_ch);
                if frames_to_write > 0 {
                    let target_gain = volume_gain(super::config::viewer_volume());
                    let gain_step = 1.0 / (fmt_rate as f32 * 0.015).max(1.0);
                    let mut q = out.ring().q.lock().unwrap();
                    for _ in 0..frames_to_write {
                        if (cur_gain - target_gain).abs() <= gain_step {
                            cur_gain = target_gain;
                        } else if cur_gain < target_gain {
                            cur_gain += gain_step;
                        } else {
                            cur_gain -= gain_step;
                        }
                        for _ in 0..dev_ch {
                            q.push_back(pcm_queue.pop_front().unwrap_or(0.0) * cur_gain);
                        }
                    }
                } else if primed && padding == 0 && pcm_queue.is_empty() {
                    underrun_armed = true;
                }

                if last_dev_check.elapsed() >= Duration::from_secs(1) {
                    last_dev_check = Instant::now();
                    if let Some((_, r)) = default_render_rate() {
                        super::config::set_viewer_rate_hz(r);
                    }
                }

                std::thread::sleep(Duration::from_millis(4));
            }

            drop(out);
            if !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(80));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_use_tap_is_on_demand_until_verified() {
        assert!(!should_use_tap(false, false, false));
        assert!(should_use_tap(false, false, true));
        assert!(should_use_tap(false, true, false));
        assert!(should_use_tap(false, true, true));
        assert!(!should_use_tap(true, false, true));
        assert!(!should_use_tap(true, true, false));
        assert!(!should_use_tap(true, true, true));
    }

    #[test]
    fn rejected_volume_writes_wait_for_a_new_device_or_target() {
        let mut g = HostVolumeGuard::new();
        g.target = 42;
        g.apply_once(7, |_, _| false);
        assert_eq!(g.last_attempted, Some((7, 42)));
        assert_eq!(g.last_applied, None);
        g.invalidate_applied();
        g.apply_once(7, |_, _| panic!("repeated write"));
        assert_eq!(g.report((68, false), true), Some((68, false)));
        g.apply_once(8, |_, _| true);
        assert_eq!(g.last_applied, Some((8, 42)));
        g.target = 30;
        g.apply_once(8, |_, _| false);
        assert_eq!(g.last_attempted, Some((8, 30)));
        g.apply_once(8, |_, _| panic!("repeated write after an earlier success"));
    }

    #[test]
    fn volume_poll_resyncs_even_if_the_viewer_dropped_multiple_reports() {
        let mut g = HostVolumeGuard::new();
        let actual = (68, true);
        assert_eq!(g.report(actual, true), Some(actual));
        assert_eq!(g.report(actual, true), None); // Passive, no volume target.
        g.target = 42;
        assert_eq!(g.report(actual, false), None); // Unchanged command echo.
        assert_eq!(g.report(actual, true), Some(actual)); // Still dragging.
        assert_eq!(g.report(actual, true), Some(actual)); // Released since last poll.
        assert_eq!(g.report((43, false), false), Some((43, false)));
        assert_eq!(g.report((43, false), false), None);
    }

    #[test]
    fn host_volume_guard_silenced_detection() {
        let mut g = HostVolumeGuard::new();
        assert!(!g.is_output_silenced());

        g.last_reported = Some((50, false));
        assert!(!g.is_output_silenced());

        g.last_reported = Some((50, true));
        assert!(g.is_output_silenced());

        g.last_reported = Some((0, false));
        assert!(g.is_output_silenced());
    }
}
