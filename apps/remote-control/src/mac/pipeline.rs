//! macOS host capture loop, on its own thread: ScreenCaptureKit scales the
//! display to the picture size and hands over NV12 (`sck`), VideoToolbox
//! encodes it (`encode`), the sender paces it (`VideoTx`). Same behaviour as
//! the Windows loop (`pipeline.rs`): at most `fps` frames a second, a newer
//! update replaces one waiting for its slot, the still picture is refined
//! for a while after a change, and the picture follows the viewer's choice
//! and the link's rate (`AutoSize`). The rate and size logic below is the
//! Windows loop's, unchanged.

#![allow(dead_code)]

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Result, anyhow};
use tokio::sync::mpsc::UnboundedSender;

use crate::{
    encode::{EncOptions, Encoder},
    log,
    macsck::{Capture, Cause, Config, Target},
    macsys::{self, Rect},
    mf::Codec,
    proto::{FrameHeader, Msg, Quality, Streaming},
    video_tx::{Plan, SubmitOutcome, VideoTx},
};

#[derive(Clone, Copy)]
pub struct PipeConfig {
    /// Highest frame rate this host sends; the viewer chooses below it.
    pub max_fps: u32,
    /// Highest bitrate this host sends; `None`: what the viewer chose.
    pub max_bps: Option<u32>,
    /// 0 = encode at the display's size.
    pub max_width: u32,
    pub enc: EncOptions,
    /// Encode HEVC if this adapter has a hardware HEVC encoder (the viewer
    /// can decode it); H.264 otherwise or if it fails to start.
    pub hevc: bool,
    /// The viewer decodes and draws HEVC 4:4:4 (its 文字清晰 choice can be met).
    pub viewer444: bool,
}

pub struct PipeShared {
    pub output: Arc<crate::video_tx::OutputFence>,
    pub want_key: Arc<AtomicBool>,
    pub stop: AtomicBool,
    /// The captured display in desktop pixels, for mapping input.
    pub display: Mutex<Rect>,
    /// Which display to capture.
    pub monitors: crate::monitors::Selection,
    /// The desktop has no display (a laptop with its lid closed): nothing to capture.
    pub no_display: AtomicBool,
    /// What the viewer wants the picture to be, and whether that changed
    /// since the capture loop last started.
    pub quality: Mutex<Quality>,
    pub quality_changed: AtomicBool,
    /// Optional lightweight capture FPS cap from `Msg::Throttle` (`0` = full
    /// chosen fps, `>0` = throttle pacing without rebuilding the encoder).
    pub throttle_fps: AtomicU8,
    /// The viewer is in the background (`Msg::Throttle` with `THROTTLE_AWAY`):
    /// the picture pauses as for a public relay (`host::watch_path`).
    pub viewer_away: AtomicBool,
    /// Optional single-window exclusive capture HWND (`0` = stream full monitor).
    pub target_window: AtomicU64,
    pub target_window_changed: AtomicBool,
    /// Session start timestamp + last controller pointer-injection timestamp (ms since epoch),
    /// so `cursor::watch` can distinguish host-local mouse motion from controller-driven moves.
    pub session_epoch: Instant,
    pub last_inject_ms: AtomicU64,
    /// On-demand window-watcher mode (`proto::WIN_WATCH_*`), woken immediately on change/stop.
    pub win_watch_mode: AtomicU8,
    pub win_watch_wake: (Mutex<u64>, std::sync::Condvar),
    pub(crate) pause_wake: (Mutex<Recovery>, std::sync::Condvar),
}

impl Default for PipeShared {
    fn default() -> Self {
        Self {
            output: Default::default(),
            want_key: Arc::new(AtomicBool::new(false)),
            stop: AtomicBool::new(false),
            display: Mutex::new(Rect::default()),
            monitors: crate::monitors::Selection::default(),
            no_display: AtomicBool::new(false),
            quality: Mutex::new(Quality::default()),
            quality_changed: AtomicBool::new(false),
            throttle_fps: AtomicU8::new(0),
            viewer_away: AtomicBool::new(false),
            target_window: AtomicU64::new(0),
            target_window_changed: AtomicBool::new(false),
            session_epoch: Instant::now(),
            last_inject_ms: AtomicU64::new(0),
            win_watch_mode: AtomicU8::new(crate::proto::WIN_WATCH_FULL),
            win_watch_wake: (Mutex::new(0), std::sync::Condvar::new()),
            pause_wake: Default::default(),
        }
    }
}

impl PipeShared {
    /// Only a known, unchanged desktop can resume after a failed cover start.
    /// Reopening a missing window or monitor would otherwise pick a different source.
    pub(crate) fn uncovered_output(&self) -> Option<crate::proto::MonitorDesc> {
        if self.target_window.load(Ordering::Acquire) != 0 || self.no_display.load(Ordering::Relaxed)
            || self.monitors.requires_exact_output() || crate::monitors::switch_pending(&self.monitors)
            || crate::privacy::cover_pid() != 0
        {
            return None;
        }
        let Msg::Monitors { list, current } = crate::monitors::message(&self.monitors) else { return None };
        let screen = list.get(current as usize)?;
        (list == crate::monitors::observe_now(&self.monitors)).then(|| screen.clone())
    }

    pub fn mark_pointer_inject(&self) {
        let ms = self.session_epoch.elapsed().as_millis() as u64;
        self.last_inject_ms.store(ms.max(1), Ordering::Relaxed);
    }

    pub fn set_win_watch_mode(&self, mode: u8) {
        self.win_watch_mode.store(mode, Ordering::Relaxed);
        self.wake_win_watch();
    }

    pub fn wake_win_watch(&self) {
        let (lock, cv) = &self.win_watch_wake;
        let mut seq = lock.lock().unwrap();
        *seq = seq.wrapping_add(1);
        cv.notify_all();
    }

    fn recovery(&self) -> std::sync::MutexGuard<'_, Recovery> {
        self.pause_wake.0.lock().unwrap()
    }

    // Freeze at the actual pause edge, even during SCK calls or retry sleeps.
    pub(crate) fn set_paused(&self, tx: &VideoTx, paused: bool) {
        let mut recovery = self.recovery();
        let now = Instant::now();
        if paused { recovery.pause(now); } else { recovery.resume(now); }
        tx.paused.store(paused, Ordering::Release);
    }

    pub(crate) fn limit(&self, wait: Duration) -> Duration {
        self.recovery().limit(wait)
    }

    pub fn notify_wake(&self) {
        let _guard = self.recovery();
        self.pause_wake.1.notify_all();
    }

    fn wait_paused(&self, tx: &VideoTx, generation: u64, cap: Option<&Capture>) -> Result<bool> {
        if !tx.is_paused() { return Ok(false); }
        if let Some(cap) = cap { cap.check_running()?; }
        crate::macsck::ensure_permission()?;
        let _ = self.pause_wake.1.wait_timeout_while(self.recovery(), Duration::from_millis(180), |_| {
            tx.is_paused() && !self.stop.load(Ordering::Relaxed) && self.output.permits(generation)
                && !cap.is_some_and(Capture::stopped)
        });
        Ok(true)
    }

    pub fn ms_since_pointer_inject(&self) -> u64 {
        let last = self.last_inject_ms.load(Ordering::Relaxed);
        if last == 0 {
            u64::MAX
        } else {
            (self.session_epoch.elapsed().as_millis() as u64).saturating_sub(last)
        }
    }
}


/// After a screen change, the same picture is encoded again for at most this
/// long (see the module notes)...
const REFINE: Duration = Duration::from_secs(4);
/// ...waiting this long after the last real screen update before starting to
/// re-encode the still picture, so refining never races a live 60 Hz drag or
/// scroll and steals its encode slot.
const REFINE_IDLE: Duration = Duration::from_millis(80);
/// ...or until ~330 ms of consecutive frames came out nearly empty
/// (`refine_done`), at most 15 frames at high frame rates. The NVIDIA encoder
/// above paused for up to 10 nearly empty frames before it went on refining.
fn refine_tiny_run(fps: u32) -> u32 {
    (fps / 3).clamp(10, 15)
}

/// How long to wait in `cap.grab` given whether a frame is already pending and
/// when the still-frame refiner should next run.
fn capture_wait(has_pending: bool, refine_armed: bool, since_new: Duration, next_slot: Duration) -> Duration {
    if has_pending {
        return next_slot;
    }
    if refine_armed {
        if since_new >= REFINE_IDLE {
            return next_slot.max(Duration::from_millis(1));
        }
        return REFINE_IDLE
            .saturating_sub(since_new)
            .clamp(Duration::from_millis(1), Duration::from_millis(50));
    }
    Duration::from_millis(50)
}

/// A frame this small adds nothing: a tenth of its budget, at least 250 bytes.
fn refine_done(bytes: usize, budget: usize) -> bool {
    bytes < (budget / 10).max(250)
}

/// A refine frame of at least a quarter of its budget and within 10% of the
/// one before. Intel QSV HEVC does this on a still picture even under VBR
/// (~29 KB, half its budget, every frame, PSNR flat, ROG 2026-12-01): it pads
/// to the rate instead of adding detail. Checked on QSV only, as the Media
/// Foundation encoders (CBR) also give even frames while they still sharpen.
fn refine_flat(bytes: usize, prev: usize, budget: usize) -> bool {
    prev > 0 && bytes >= budget / 4 && bytes.abs_diff(prev) * 10 <= prev
}

/// That many such frames in a row end the refining.
const REFINE_FLAT_RUN: u32 = 8;

/// How long one frame may take in the encoder.
const ENCODE_TIMEOUT: Duration = Duration::from_millis(250);

/// Even dimensions (NV12 needs them), scaled down to `max_width` if set.
pub fn encode_size(w: u32, h: u32, max_width: u32) -> (u32, u32) {
    picture_size(w, h, &Quality::default(), max_width)
}

/// The size to encode a `w` x `h` display at: the largest within every limit
/// `q` sets and `max_width`, never larger than the display, even dimensions.
pub fn picture_size(w: u32, h: u32, q: &Quality, max_width: u32) -> (u32, u32) {
    let (wf, hf) = (w.max(1) as f64, h.max(1) as f64);
    let mut scale: f64 = 1.0;
    if q.fit_w > 0 && q.fit_h > 0 {
        scale = scale.min(q.fit_w as f64 / wf).min(q.fit_h as f64 / hf);
    }
    if q.short > 0 {
        scale = scale.min(q.short as f64 / wf.min(hf));
    }
    if max_width > 0 {
        scale = scale.min(max_width as f64 / wf);
    }
    let size = |v: f64| ((v * scale).round() as u32).max(2) & !1;
    (size(wf), size(hf))
}

/// The highest bitrate for 自动, as Moonlight's default: 20 Mbps for 1080p at
/// 60 frames, in proportion to the pixels, with the frame rate's share
/// growing more slowly above 60.
pub fn auto_bps(w: u32, h: u32, fps: u32) -> u32 {
    let pixels = w as f64 * h as f64 / (1920.0 * 1080.0);
    let fps = fps.max(1) as f64;
    let per_fps = if fps <= 60.0 { fps / 30.0 } else { (fps / 60.0).sqrt() * 2.0 };
    (10e6 * pixels * per_fps).clamp(2e6, 150e6) as u32
}

/// The frame rate to stream: what the viewer asked for, at most what this
/// host allows and what the display shows.
fn stream_fps(q: &Quality, cfg: &PipeConfig, refresh_hz: u32) -> u32 {
    let wanted = if q.fps == 0 { 60 } else { q.fps as u32 };
    wanted.min(cfg.max_fps).min(refresh_hz).max(1)
}

/// The highest bitrate to stream at for a `w` x `h` picture at `fps`.
fn stream_bps(q: &Quality, cfg: &PipeConfig, w: u32, h: u32, fps: u32) -> u32 {
    let chosen = if q.kbps == 0 { auto_bps(w, h, fps) } else { q.kbps.saturating_mul(1000) };
    chosen.min(cfg.max_bps.unwrap_or(u32::MAX)).max(1_000_000)
}

/// A picture needs this share of `auto_bps` to look sharp enough: about 10
/// Mbps for 1440p at 60 frames, 5.6 for 1080p, 2.5 for 720p.
const NEED_SHARE: f64 = 0.28;
/// The rate below a picture's need this long makes the picture smaller...
const SHRINK_AFTER: Duration = Duration::from_secs(3);
/// ...and this much over the larger picture's need, this long, makes it
/// larger again, but not sooner than `GROW_GAP` after the last change: each
/// change starts a new encoder and a key frame.
const GROW_MARGIN: f64 = 1.3;
const GROW_AFTER: Duration = Duration::from_secs(10);
const GROW_GAP: Duration = Duration::from_secs(15);

/// Lowest frame rate a slow link drops to when frame rate is 自动.
const AUTO_FPS_FLOOR: u32 = 30;

/// A slow link streams a smaller or slower picture than the one chosen, only
/// changing the items the viewer left on 自动. At 3-5 Mbps (a phone hotspot's
/// upload, 2026-11-24) a 1440p picture turns to blocks as soon as it moves and
/// its frames overshoot their budget; 1080p or 720p at the same rate is
/// sharper, and if even 720p is starved, 30 fps gives each frame twice the bits.
#[derive(Default)]
struct AutoSize {
    /// The picture the steps start from; a new choice starts at it.
    chosen: Option<(Quality, (u32, u32), u32)>,
    /// 0 = the chosen picture, then smaller resolutions (if 自动), then 30 fps (if 自动).
    level: usize,
    /// The step the rate points to, and since when.
    pending: Option<(usize, Instant)>,
    changed: Option<Instant>,
}

impl AutoSize {
    /// The pictures to stream at, best first, for `q`, `full` size and `full_fps`.
    fn steps(q: Quality, full: (u32, u32), full_fps: u32) -> Vec<((u32, u32), u32)> {
        let mut sizes = vec![full];
        if q.fit_w > 0 && q.fit_h > 0 {
            for short in [1080, 720] {
                let p = picture_size(full.0, full.1, &Quality { short, ..Quality::default() }, 0);
                let last = sizes[sizes.len() - 1];
                if (p.0 as u64 * p.1 as u64) * 10 < (last.0 as u64 * last.1 as u64) * 8 {
                    sizes.push(p);
                }
            }
        }
        let smallest = sizes[sizes.len() - 1];
        let mut steps: Vec<((u32, u32), u32)> = sizes.into_iter().map(|s| (s, full_fps)).collect();
        if q.auto_fps && full_fps > AUTO_FPS_FLOOR {
            steps.push((smallest, AUTO_FPS_FLOOR));
        }
        steps
    }

    /// The size and frame rate to stream now, for the viewer's `q` and full choice.
    fn pick(&mut self, q: Quality, full: (u32, u32), full_fps: u32) -> ((u32, u32), u32) {
        if self.chosen != Some((q, full, full_fps)) {
            *self = AutoSize { chosen: Some((q, full, full_fps)), ..AutoSize::default() };
        }
        let steps = Self::steps(q, full, full_fps);
        self.level = self.level.min(steps.len() - 1);
        steps[self.level]
    }

    /// Whether the rate now asks for another picture (then `pick` gives it).
    /// Only a link that holds the rate under `max_bps` counts: a highest
    /// bitrate the viewer chose keeps its picture.
    fn step(&mut self, rate: f64, max_bps: f64, now: Instant) -> bool {
        let Some((q, full, full_fps)) = self.chosen else { return false };
        let steps = Self::steps(q, full, full_fps);
        let need = |i: usize| auto_bps(steps[i].0.0, steps[i].0.1, steps[i].1) as f64 * NEED_SHARE;
        let free = rate >= 0.9 * max_bps;
        let want = if self.level + 1 < steps.len() && rate < need(self.level) && !free {
            Some((self.level + 1, SHRINK_AFTER))
        } else if self.level > 0 && (free || rate >= GROW_MARGIN * need(self.level - 1)) {
            Some((self.level - 1, GROW_AFTER))
        } else {
            None
        };
        let Some((level, after)) = want else {
            self.pending = None;
            return false;
        };
        let since = match self.pending {
            Some((l, t)) if l == level => t,
            _ => self.pending.insert((level, now)).1,
        };
        let soon = level < self.level && self.changed.is_some_and(|t| now.duration_since(t) < GROW_GAP);
        if now.duration_since(since) < after || soon {
            return false;
        }
        log!(
            "rate {:.1} Mbps: streaming {}x{}@{} instead of {}x{}@{}",
            rate / 1e6,
            steps[level].0.0,
            steps[level].0.1,
            steps[level].1,
            steps[self.level].0.0,
            steps[self.level].0.1,
            steps[self.level].1,
        );
        self.level = level;
        self.pending = None;
        self.changed = Some(now);
        true
    }
}


/// Computes the active capture pacing FPS given the encoder's configured `fps`
/// and optional lightweight `throttle_fps` (`0` = unthrottled).
pub(crate) fn effective_pace_fps(fps: u32, throttle_fps: u8) -> u32 {
    if throttle_fps > 0 {
        fps.min(throttle_fps as u32).max(1)
    } else {
        fps.max(1)
    }
}

/// Minimum spacing between encoded frames. When streaming at the display's
/// full refresh rate, capture already paces to VSync, so a looser guard avoids
/// slipping a frame whenever the previous encode finishes slightly late. When
/// down-sampling (e.g. 60 fps on a 120 Hz display), keep a tight guard so
/// intermediate VSync frames are cleanly skipped.
fn frame_min_gap(fps: u32, refresh_hz: u32) -> Duration {
    let frac = if fps >= refresh_hz { 0.5 } else { 0.85 };
    Duration::from_secs_f64(frac / fps.max(1) as f64)
}

/// When the next frame may start encoding. Below the display's refresh rate
/// the slots are a frame interval apart: the guard alone let 128 frames a
/// second through when 120 were asked of a 180 Hz display (measured
/// 2026-11-20), more than the viewer's 120 Hz screen shows. A late frame
/// moves the slots on, by no more than the guard.
struct Pace {
    interval: Duration,
    guard: Duration,
    slots: bool,
}

impl Pace {
    fn new(fps: u32, refresh_hz: u32) -> Pace {
        Pace {
            interval: Duration::from_secs_f64(1.0 / fps.max(1) as f64),
            guard: frame_min_gap(fps, refresh_hz),
            slots: fps < refresh_hz,
        }
    }

    /// A frame starts now; `due` was its slot.
    fn next(&self, due: Option<Instant>, now: Instant) -> Instant {
        match due {
            Some(d) if self.slots => (d + self.interval).max(now + self.guard),
            _ => now + self.guard,
        }
    }

    /// Next slot for still-frame refining: there is no display VSync pacing
    /// idle refines, so always space by a full frame interval (never the loose
    /// `0.5 / fps` VSync guard, which ran 60 Hz still refines at ~102–120 fps).
    fn next_refine(&self, now: Instant) -> Instant {
        now + self.interval
    }
}

/// Whether to use this HEVC encoder when both ends can. Intel's Media
/// Foundation HEVC MFT (Arc, driver 31.0.101.5382) dies within half a second

fn log_refined(r: &(u32, usize, Instant), why: &str) {
    if r.0 > 0 {
        log!("refined the still picture with {} frames, {} KB in {:.1} s ({why})", r.0, r.1 / 1000, r.2.elapsed().as_secs_f64());
    }
}

/// Whether to hand the encoder a new bitrate now. Most encoders follow every
/// change, even for a single frame. One that starts a key frame on each change
/// (`Encoder::rekeys_on_rate_change`) only gets large, lasting changes: down
/// by a fifth at most once a second, up by a quarter at most every 3 s.
fn should_change(current: u32, wanted: u32, since_last: Duration, expensive: bool) -> bool {
    let ratio = wanted as f64 / current.max(1) as f64;
    if !expensive {
        return (ratio - 1.0).abs() > 0.03;
    }
    (ratio < 0.8 && since_last >= Duration::from_secs(1)) || (ratio > 1.25 && since_last >= Duration::from_secs(3))
}


/// Keeps the Mac and its display awake and the process out of App Nap while
/// someone is connected.
pub(crate) struct StreamingBoost {
    _activity: Option<objc2::rc::Retained<objc2::runtime::NSObject>>,
}

impl StreamingBoost {
    pub(crate) fn enter() -> Self {
        use objc2_foundation::{NSActivityOptions, NSProcessInfo, NSString};
        let opts = NSActivityOptions::UserInitiated | NSActivityOptions::LatencyCritical | NSActivityOptions::IdleDisplaySleepDisabled;
        let reason = NSString::from_str("remote control session");
        let token = NSProcessInfo::processInfo().beginActivityWithOptions_reason(opts, &reason);
        let token: objc2::rc::Retained<objc2::runtime::NSObject> = unsafe { objc2::rc::Retained::cast_unchecked(token) };
        StreamingBoost { _activity: Some(token) }
    }
}

impl Drop for StreamingBoost {
    fn drop(&mut self) {
        if let Some(t) = self._activity.take() {
            unsafe {
                let t: objc2::rc::Retained<objc2::runtime::ProtocolObject<dyn objc2_foundation::NSObjectProtocol>> =
                    objc2::rc::Retained::cast_unchecked(t);
                objc2_foundation::NSProcessInfo::processInfo().endActivity(&t);
            }
        }
    }
}

/// A Windows private display that could not be captured; never on the Mac.
#[derive(Debug)]
pub(crate) struct ExactCaptureUnavailable {
    pub interrupted: bool,
}
impl std::fmt::Display for ExactCaptureUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("private output capture could not start")
    }
}

#[derive(Debug)]
pub(crate) struct CaptureFailed(pub &'static str);
impl std::fmt::Display for CaptureFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(self.0) }
}
impl std::error::Error for CaptureFailed {}

/// One budget for all attempts to obtain the next usable output. A static
/// picture has no deadline once its first encoded frame entered the queue.
#[derive(Default)]
pub(crate) struct Recovery {
    generation: u64,
    deadline: Option<Instant>,
    paused_at: Option<Instant>,
    streamed: bool,
}

impl Recovery {
    fn pause(&mut self, now: Instant) {
        self.paused_at.get_or_insert(now);
    }

    fn resume(&mut self, now: Instant) {
        if let Some(start) = self.paused_at.take() && let Some(d) = &mut self.deadline {
            *d += now.saturating_duration_since(start);
        }
    }

    fn begin(&mut self, generation: u64, now: Instant) -> Instant {
        if self.generation != generation {
            *self = Self { generation, paused_at: self.paused_at, ..Default::default() };
        }
        *self.deadline.get_or_insert(self.paused_at.unwrap_or(now) + Duration::from_secs(8))
    }

    fn reconfigured(&mut self, invalidated: bool, now: Instant) {
        if invalidated { self.begin(self.generation, now); }
    }

    fn check(&self, now: Instant) -> Result<()> {
        if self.deadline.is_some_and(|d| self.paused_at.unwrap_or(now) >= d) {
            return Err(anyhow!("no accepted frame before capture deadline"));
        }
        Ok(())
    }

    fn limit(&self, wait: Duration) -> Duration {
        if self.paused_at.is_some() { return wait; }
        self.deadline.map_or(wait, |d| d.saturating_duration_since(Instant::now()).min(wait))
    }

    fn submitted(&mut self, outcome: SubmitOutcome) -> Option<u32> {
        let SubmitOutcome::Accepted(frame) = outcome else { return None; };
        self.streamed = true;
        self.deadline = None;
        Some(frame)
    }

    fn failure(&self, e: anyhow::Error) -> anyhow::Error {
        if e.is::<crate::monitors::DisplayUnavailable>() || e.is::<CaptureFailed>() { return e; }
        let reason = match (self.streamed, crate::macsck::cause(&e)) {
            (false, Cause::Permission) => "Screen recording permission denied",
            (true, Cause::Permission) => "Screen recording permission revoked",
            (false, Cause::Stopped) => "Screen capture stopped before the first frame",
            (true, Cause::Stopped) => "Screen capture stopped by user or system",
            (false, _) => "Video capture could not start",
            (true, _) => "Video capture interrupted",
        };
        e.context(CaptureFailed(reason))
    }
}

#[test]
fn rejected_frames_and_retries_share_a_deadline_until_accepted() {
    let mut r = Recovery::default();
    let start = Instant::now();
    let deadline = r.begin(0, start);
    assert_eq!(r.submitted(SubmitOutcome::Rejected), None);
    assert_eq!(r.begin(0, start + Duration::from_secs(3)), deadline);
    assert!(r.check(deadline).is_err());
    assert_eq!(r.failure(anyhow!("error")).to_string(), "Video capture could not start");
    assert_eq!(r.submitted(SubmitOutcome::Accepted(7)), Some(7));
    assert!(r.check(deadline + Duration::from_secs(90)).is_ok());
    r.begin(0, deadline);
    assert_eq!(r.failure(anyhow!("error")).to_string(), "Video capture interrupted");
    r.begin(2, deadline);
    assert!(!r.streamed);
}

#[test]
fn pause_preserves_the_remaining_time_across_retries_and_resizes() {
    let mut r = Recovery::default();
    let t = Instant::now();
    let at = |s| t + Duration::from_secs(s);
    r.begin(2, t);
    r.pause(at(3));
    r.pause(at(5));
    assert!(r.check(at(20)).is_ok());
    r.resume(at(20));
    r.resume(at(21));
    assert_eq!(r.begin(2, at(22)), at(25));
    assert!(r.check(at(25)).is_err());
    r.submitted(SubmitOutcome::Accepted(1));
    r.reconfigured(false, at(26));
    assert!(r.deadline.is_none());
    r.reconfigured(true, at(27));
    r.reconfigured(true, at(30));
    r.submitted(SubmitOutcome::Rejected);
    assert_eq!(r.deadline, Some(at(35)));
    r.submitted(SubmitOutcome::Accepted(2));
    assert!(r.deadline.is_none());
}

type Notifications = UnboundedSender<(u64, Option<u64>, Msg)>;

/// Runs until stopped or this authorized source cannot be confirmed.
pub fn run(cfg: PipeConfig, tx: Arc<VideoTx>, sh: Arc<PipeShared>, info: Notifications) -> Result<()> {
    let _boost = StreamingBoost::enter();
    let _wlan = crate::wlan::LowLatency::enter();
    let _display_awake = crate::power::DisplayAwakeGuard::enter();
    let mut quirks = Quirks::default();
    let mut auto = AutoSize::default();
    while !sh.stop.load(Ordering::Relaxed) {
        let generation = sh.output.generation();
        if !sh.output.permits(generation) {
            let (lock, cv) = &sh.pause_wake;
            let _ = cv.wait_timeout_while(lock.lock().unwrap(), Duration::from_millis(180), |_| {
                sh.output.generation() == generation && !sh.output.permits(generation)
                    && !sh.stop.load(Ordering::Relaxed)
            });
            continue;
        }
        if sh.wait_paused(&tx, generation, None).map_err(|e| sh.recovery().failure(e))? { continue; }
        sh.recovery().begin(generation, Instant::now());
        let result = run_once(cfg, &tx, &sh, &info, &mut quirks, &mut auto, generation);
        crate::monitors::invalidate(&sh.monitors);
        if sh.stop.load(Ordering::Relaxed) { break; }
        let Err(e) = result else { continue };
        let cause = crate::macsck::cause(&e);
        if matches!(cause, Cause::Permission | Cause::Stopped) {
            return Err(sh.recovery().failure(e));
        }
        if !sh.output.permits(generation) { continue; }
        let empty = e.is::<crate::monitors::NoDisplay>();
        sh.no_display.store(empty, Ordering::Release);
        let pending = e.is::<crate::monitors::DisplayPending>() || cause == Cause::Topology;
        crate::macsck::ensure_permission().map_err(|e| sh.recovery().failure(e))?;
        let mut recovery = sh.recovery();
        if (!pending && !empty) || sh.target_window.load(Ordering::Acquire) != 0 {
            return Err(recovery.failure(e));
        }
        recovery.begin(generation, Instant::now());
        if recovery.check(Instant::now()).is_err() { return Err(recovery.failure(e)); }
        let wait = recovery.limit(Duration::from_millis(180));
        let _ = sh.pause_wake.1.wait_timeout_while(recovery, wait, |_| {
            !tx.is_paused() && sh.output.permits(generation) && !sh.stop.load(Ordering::Relaxed)
        });
    }
    Ok(())
}

#[derive(Default)]
struct Quirks {
    /// The HEVC encoder failed: H.264 for the rest of the session.
    no_hevc: bool,
    /// HEVC 4:4:4 failed or came out 4:2:0: not offered again this session.
    no_444: bool,
}

/// This Mac's encoder makes HEVC 4:4:4 (Apple silicon does, in hardware).
fn can_encode_444() -> bool {
    static CAN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CAN.get_or_init(|| {
        let opts = EncOptions { codec: Codec::Hevc, yuv444: true, ..Default::default() };
        let r = Encoder::new(640, 360, 30, 2_000_000, opts);
        if let Err(e) = &r {
            log!("no HEVC 4:4:4 here: {e:#}");
        }
        r.is_ok()
    })
}

enum Next {
    /// Another picture (size, frame rate, encoder) from the same capture.
    Picture,
    /// The capture is started again: another display or window, the
    /// displays changed, the capture stopped.
    Capture,
}

/// Pixels per point of a display.
fn display_scale(d: u32) -> f64 {
    let b = macsys::display_bounds(d);
    let (pw, _) = macsys::display_pixels(d);
    if b.width() > 0 { pw as f64 / b.width() as f64 } else { 1.0 }
}

fn run_once(
    cfg: PipeConfig,
    tx: &VideoTx,
    sh: &PipeShared,
    info: &Notifications,
    quirks: &mut Quirks,
    auto: &mut AutoSize,
    generation: u64,
) -> Result<()> {
    crate::macsck::ensure_permission()?;
    sh.recovery().check(Instant::now())?;
    let mut source = crate::monitors::open(&sh.monitors, |_screen| {
        if sh.stop.load(Ordering::Acquire) || !sh.output.permits(generation) {
            return Err(anyhow!("stopped"));
        }
        crate::macsck::ensure_permission()?;
        sh.recovery().check(Instant::now())
    })?;
    let display = source.display;
    let mut rect = source.rect;
    sh.target_window_changed.store(false, Ordering::Release);
    let scale = display_scale(display);
    let mut target = Target::Display(display);
    let (mut cw, mut ch) = macsys::display_pixels(display);
    let window = sh.target_window.load(Ordering::Acquire);
    if window != 0 {
        match crate::winlist::window_rect_matching_size(window, 0, 0) {
            Some(r) if crate::winlist::is_window_capturable(window) => {
                rect = r;
                target = Target::Window(window as u32);
                cw = ((r.width() as f64 * scale).round() as u32).max(2);
                ch = ((r.height() as f64 * scale).round() as u32).max(2);
                log!("streaming single window {window} ({cw}x{ch})");
            }
            _ => return Err(crate::monitors::DisplayUnavailable.into()),
        }
    }
    let mut cap: Option<Capture> = None;
    while !sh.stop.load(Ordering::Relaxed) && sh.output.permits(generation) {
        if sh.wait_paused(tx, generation, cap.as_ref())? { continue; }
        sh.recovery().check(Instant::now())?;
        if let Next::Capture = stream(cfg, tx, sh, info, quirks, auto, &mut cap, &target,
            (cw, ch), generation, &mut source, &mut rect)? {
            break;
        }
    }
    Ok(())
}

fn new_encoder(w: u32, h: u32, fps: u32, cfg: &PipeConfig, quirks: &mut Quirks, bitrate: u32, yuv444: bool) -> Result<Encoder> {
    if yuv444 && cfg.hevc && !quirks.no_hevc && !quirks.no_444 {
        match Encoder::new(w, h, fps, bitrate, EncOptions { codec: Codec::Hevc, yuv444: true, ..cfg.enc }) {
            Ok(e) => return Ok(e),
            Err(e) => {
                log!("{e:#}; using 4:2:0");
                quirks.no_444 = true;
            }
        }
    }
    if cfg.hevc && !quirks.no_hevc {
        match Encoder::new(w, h, fps, bitrate, EncOptions { codec: Codec::Hevc, ..cfg.enc }) {
            Ok(e) => return Ok(e),
            Err(e) => {
                log!("{e:#}; using H.264");
                quirks.no_hevc = true;
            }
        }
    }
    Encoder::new(w, h, fps, bitrate, EncOptions { codec: Codec::H264, ..cfg.enc })
}

/// Streams one picture until something asks for another one.
#[allow(clippy::too_many_arguments)]
fn stream(
    cfg: PipeConfig,
    tx: &VideoTx,
    sh: &PipeShared,
    info: &Notifications,
    quirks: &mut Quirks,
    auto: &mut AutoSize,
    cap_slot: &mut Option<Capture>,
    target: &Target,
    (cw, ch): (u32, u32),
    generation: u64,
    source: &mut crate::monitors::Source,
    rect: &mut Rect,
) -> Result<Next> {
    let mut quality = {
        let g = sh.quality.lock().unwrap();
        sh.quality_changed.store(false, Ordering::Release);
        *g
    };
    if quality.fit_w > 0 && quality.fit_h > 0 && (cw < ch) != (quality.fit_w < quality.fit_h) {
        std::mem::swap(&mut quality.fit_w, &mut quality.fit_h);
    }
    let full = picture_size(cw, ch, &quality, cfg.max_width);
    let refresh = source.refresh_hz();
    let full_fps = stream_fps(&quality, &cfg, refresh);
    let max_bps = stream_bps(&quality, &cfg, full.0, full.1, full_fps);
    let ((w, h), fps) = auto.pick(quality, full, full_fps);
    tx.configure(fps, max_bps as f64);
    let start_bps = (tx.bitrate() as u32).clamp(1_000_000, max_bps);
    let can444 = cfg.viewer444 && cfg.hevc && !quirks.no_hevc && !quirks.no_444 && can_encode_444();
    let mut enc = new_encoder(w, h, fps, &cfg, quirks, start_bps, can444 && quality.yuv444)?;
    let can444 = can444 && !quirks.no_444;
    let want = Config { width: w, height: h, fps, bgra: enc.yuv444 };
    let mut checked_444 = !enc.yuv444;
    let setup_t0 = Instant::now();
    match cap_slot {
        Some(c) => {
            let invalidated = c.reconfigure(want, sh)?;
            sh.recovery().reconfigured(invalidated, Instant::now());
        }
        None => {
            let t = match target {
                Target::Display(d) => Target::Display(*d),
                Target::Window(id) => Target::Window(*id),
            };
            *cap_slot = Some(Capture::start_until(t, want, sh)?);
        }
    }
    let cap = cap_slot.as_mut().expect("capture started above");
    log!(
        "capturing {cw}x{ch} at {refresh} Hz with ScreenCaptureKit, encoding {w}x{h} at up to {fps} fps and {:.1} Mbps with {} ({quality:?}; setup {} ms)",
        max_bps as f64 / 1e6,
        enc.name,
        setup_t0.elapsed().as_millis()
    );
    let info_msg = |enc: &Encoder| Msg::Info {
        width: w as u16,
        height: h as u16,
        encoder: enc.name.clone(),
        streaming: Streaming {
            fps: fps.min(255) as u8,
            max_kbps: max_bps / 1000,
            can444,
            yuv444: enc.yuv444,
            // No pop-out windows, private display switching or native touch on a Mac host.
            detached_display_supported: false,
            private_primary_switch: false,
            multi_touch_supported: false,
            host_mac: true,
        },
    };
    let mut sent_info = false;
    sh.want_key.store(true, Ordering::Relaxed);

    let mut cur_pace_fps = effective_pace_fps(fps, sh.throttle_fps.load(Ordering::Relaxed));
    let mut pace = Pace::new(cur_pace_fps, refresh);
    let mut pending: Option<u64> = None;
    let mut have_image = cap.last.is_some();
    let mut refine_until: Option<Instant> = None;
    let mut tiny_run = 0u32;
    let mut refining = false;
    let mut refine_next: Option<Instant> = None;
    let mut refined = (0u32, 0usize, Instant::now());
    let mut due: Option<Instant> = None;
    let mut last_new_frame = Instant::now();
    let mut last_change = Instant::now();
    let mut frames = 0u64;
    let mut checked = Instant::now();
    let cover_gen = crate::privacy::cover_gen();
    while !sh.stop.load(Ordering::Relaxed) {
        cap.check_running()?;
        if !sh.output.permits(generation) {
            return Ok(Next::Capture);
        }
        if sh.wait_paused(tx, generation, Some(cap))? {
            pending = None;
            refine_until = None;
            due = None;
            continue;
        }
        sh.recovery().check(Instant::now())?;
        if crate::monitors::switch_pending(&sh.monitors) {
            return Ok(Next::Capture);
        }
        if sh.target_window_changed.swap(false, Ordering::AcqRel) {
            log!("switching capture target (single-window / full-display)");
            return Ok(Next::Capture);
        }
        if sh.quality_changed.load(Ordering::Acquire) {
            log!("the viewer chose another picture");
            return Ok(Next::Picture);
        }
        let throttle = sh.throttle_fps.load(Ordering::Relaxed);
        let eff_fps = effective_pace_fps(fps, throttle);
        if eff_fps != cur_pace_fps {
            let restoring = eff_fps > cur_pace_fps;
            cur_pace_fps = eff_fps;
            pace = Pace::new(eff_fps, refresh);
            if restoring {
                due = None;
            }
        }
        if throttle == 0 && frames > 0 && auto.step(tx.bitrate(), max_bps as f64, Instant::now()) {
            return Ok(Next::Picture);
        }
        if checked.elapsed() >= Duration::from_millis(200) {
            checked = Instant::now();
            crate::macsck::ensure_permission()?;
            if source.should_reopen(false)? {
                return Ok(Next::Capture);
            }
            if crate::privacy::cover_gen() != cover_gen {
                log!("privacy screen cover changed: capturing again without it");
                return Ok(Next::Capture);
            }
            if let Target::Window(id) = target {
                let id = *id as u64;
                if !crate::winlist::is_window_capturable(id) {
                    return Err(crate::monitors::DisplayUnavailable.into());
                }
                match crate::winlist::window_rect_matching_size(id, w, h) {
                    // A resized window needs a picture of the new shape.
                    Some(r) if (r.width(), r.height()) != (rect.width(), rect.height()) => {
                        return Ok(Next::Capture);
                    }
                    Some(r) => *rect = r,
                    None => return Err(crate::monitors::DisplayUnavailable.into()),
                }
            }
        }
        if throttle > 0 {
            refine_until = None;
        }
        if refine_until.is_some_and(|t| Instant::now() >= t) {
            log_refined(&refined, "time up");
            refine_until = None;
        }
        let since_new = last_new_frame.elapsed();
        let next_slot = || due.map_or(Duration::ZERO, |d| d.saturating_duration_since(Instant::now()));
        let refine_slot = || refine_next.map_or(Duration::ZERO, |d| d.saturating_duration_since(Instant::now()));
        let slot = if pending.is_some() { next_slot() } else { next_slot().max(refine_slot()) };
        let wait = capture_wait(pending.is_some(), refine_until.is_some(), since_new, slot);
        let wait = if throttle > 0 { wait.min(Duration::from_millis(50)) } else { wait };
        if cap.grab(sh.limit(wait))? {
            pending = Some(cap.last.as_ref().map_or_else(macsys::host_time_ns, |f| f.at_ns));
            have_image = true;
            last_new_frame = Instant::now();
            refining = false;
        }
        if sh.want_key.load(Ordering::Relaxed) && tx.key_frame_queued() {
            sh.want_key.store(false, Ordering::Relaxed);
            log!("a key frame was asked for while the last one is still on its way: not sending another");
        }
        if pending.is_none() && have_image && sh.want_key.load(Ordering::Relaxed) {
            pending = Some(macsys::host_time_ns());
            refining = false;
        }
        if pending.is_none()
            && have_image
            && refine_until.is_some()
            && last_new_frame.elapsed() >= REFINE_IDLE
            && refine_next.is_none_or(|t| Instant::now() >= t)
        {
            pending = Some(macsys::host_time_ns());
            refining = true;
        }
        let Some(shown_at) = pending else { continue };
        if due.is_some_and(|d| Instant::now() < d) {
            continue;
        }
        let Plan::Encode { chosen, normal } = tx.plan(enc.bitrate) else {
            if refining {
                pending = None;
                refining = false;
                refine_next = Some(pace.next_refine(Instant::now()));
            }
            due = Some(pace.next(due, Instant::now()));
            continue;
        };
        if should_change(enc.bitrate, chosen, last_change.elapsed(), false) {
            enc.set_bitrate(chosen);
            last_change = Instant::now();
        }
        let Some(frame) = cap.last.as_ref() else {
            pending = None;
            have_image = false;
            continue;
        };
        due = Some(pace.next(due, Instant::now()));
        if refining {
            refine_next = Some(pace.next_refine(Instant::now()));
        }
        if sh.want_key.swap(false, Ordering::Relaxed) {
            enc.request_key();
        }
        if !sh.output.permits(generation) {
            return Ok(Next::Capture);
        }
        pending = None;
        let t_enc = Instant::now();
        let enc_start_ns = macsys::host_time_ns();
        let e = match enc.encode(frame.pixel_buffer(), sh.limit(ENCODE_TIMEOUT)) {
            Ok(Some(e)) => e,
            Ok(None) => continue,
            Err(err) if enc.format == Codec::Hevc => {
                log!("HEVC encoder failed ({err:#}); using H.264 from now on");
                quirks.no_hevc = true;
                if enc.yuv444 {
                    // The capture hands over BGRA: start the picture again in 4:2:0.
                    return Ok(Next::Picture);
                }
                enc = new_encoder(w, h, fps, &cfg, quirks, enc.bitrate, false)?;
                sent_info = false;
                pending = Some(shown_at);
                continue;
            }
            Err(err) => return Err(anyhow!(err)),
        };
        let encoded_ns = macsys::host_time_ns();
        frames += 1;
        let encode_us = t_enc.elapsed().as_micros() as u32;
        let host_us = (encoded_ns.saturating_sub(shown_at) / 1000).min(u32::MAX as u64) as u32;
        let budget = (enc.bitrate as usize / 8 / fps as usize).max(1);
        if refining {
            tiny_run = if refine_done(e.data.len(), budget) { tiny_run + 1 } else { 0 };
            refined.0 += 1;
            refined.1 += e.data.len();
            if tiny_run >= refine_tiny_run(fps) {
                log_refined(&refined, "nothing left to add");
                refine_until = None;
            }
        } else if !refine_done(e.data.len(), budget) {
            if refine_until.is_none() {
                refined = (0, 0, Instant::now());
            }
            refine_until = Some(Instant::now() + REFINE);
            tiny_run = 0;
        }
        let hevc = enc.format == Codec::Hevc;
        if !checked_444 && e.key {
            // The encoder says 4:4:4 whatever it makes: look at what it made.
            checked_444 = true;
            match crate::encode::hevc_chroma_format(&e.data) {
                Some(3) => log!("HEVC 4:4:4 confirmed in the stream"),
                other => {
                    log!("asked for HEVC 4:4:4, got chroma format {other:?}: 4:2:0 from now on");
                    quirks.no_444 = true;
                    return Ok(Next::Picture);
                }
            }
        }
        let hdr = FrameHeader { key: e.key, hevc, yuv444: enc.yuv444, width: w as u16, height: h as u16, host_us };
        cap.check_running()?;
        if !sent_info && source.should_reopen(true)? { return Ok(Next::Capture); }
        if sh.stop.load(Ordering::Relaxed) || sh.target_window_changed.load(Ordering::Acquire)
            || crate::privacy::cover_gen() != cover_gen { return Ok(Next::Capture); }
        sh.recovery().check(Instant::now())?;
        let Some(outcome) = source.submit(sh, generation, *rect, ||
            tx.submit(generation, hdr, &e.data, normal, budget, host_us, encode_us))
        else { return Ok(Next::Capture); };
        let Some(f) = sh.recovery().submitted(outcome) else {
            if !sent_info { sh.want_key.store(true, Ordering::Relaxed); }
            continue;
        };
        if !sent_info && let Some((rev, msg)) = crate::monitors::ready_message(&sh.monitors, generation) {
            // The viewer needs host_mac before it can accept a physical privacy roster.
            let _ = info.send((generation, Some(rev), info_msg(&enc)));
            let _ = info.send((generation, Some(rev), msg));
            sent_info = true;
        }
        if crate::trace::on() {
            crate::trace::mark(f, "update", Some(shown_at as i64));
            crate::trace::mark(f, "enc_start", Some(enc_start_ns as i64));
            crate::trace::mark(f, "encoded", Some(encoded_ns as i64));
            crate::trace::mark(f, "queued", None);
            crate::trace::value(f, "bytes", (e.data.len() + crate::proto::FRAME_HDR) as i64);
        }
    }
    Ok(Next::Capture)
}
