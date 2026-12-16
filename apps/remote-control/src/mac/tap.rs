//! macOS 14.2+ Core Audio Process Tap: captures system audio pre-volume and
//! pre-mute, excluding our own process to prevent feedback loops. All 14.2+
//! symbols are resolved dynamically at runtime so binaries with
//! `LSMinimumSystemVersion = 13.0` still load cleanly on macOS 13.x and fall
//! back to ScreenCaptureKit.

use std::{
    ffi::c_void,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use anyhow::{Result, anyhow, bail};
use objc2::{
    msg_send,
    rc::{Retained, autoreleasepool},
    runtime::{AnyClass, AnyObject},
    sel,
};
use objc2_foundation::{NSArray, NSNumber, NSString};

use crate::{
    macmedia::{CFArrayCreate, CFRelease, kCFBooleanFalse, kCFBooleanTrue, kCFTypeArrayCallBacks},
    macsck::Sound,
    macsys::{CFDictionaryCreate, kCFTypeDictionaryKeyCallBacks, kCFTypeDictionaryValueCallBacks},
};

const fn fcc(s: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*s)
}

const SYSTEM_OBJECT: u32 = 1;
const SCOPE_GLOBAL: u32 = fcc(b"glob");
const SCOPE_INPUT: u32 = fcc(b"inpt");
const ELEMENT_MAIN: u32 = 0;

const PROP_TRANSLATE_PID_TO_PROCESS: u32 = fcc(b"id2p");
const PROP_DEFAULT_OUTPUT: u32 = fcc(b"dOut");
const PROP_TAP_FORMAT: u32 = fcc(b"tfmt");
const PROP_STREAM_FORMAT: u32 = fcc(b"sfmt");
const PROP_DEVICE_STREAMS: u32 = fcc(b"stm#");
const PROP_NOMINAL_SAMPLE_RATE: u32 = fcc(b"nsrt");
const PROP_DEVICE_IS_ALIVE: u32 = fcc(b"livn");

const FORMAT_LPCM: u32 = fcc(b"lpcm");
const FLAG_IS_FLOAT: u32 = 1;
const FLAG_IS_NON_INTERLEAVED: u32 = 1 << 5;

static AGG_COUNTER: AtomicU64 = AtomicU64::new(1);

type CreateProcessTapFn = unsafe extern "C" fn(*mut AnyObject, *mut u32) -> i32;
type DestroyProcessTapFn = unsafe extern "C" fn(u32) -> i32;

type AudioDeviceIOProc = unsafe extern "C" fn(
    in_device: u32,
    in_now: *const c_void,
    in_input_data: *const AudioBufferListHeader,
    in_input_time: *const c_void,
    out_output_data: *mut c_void,
    in_output_time: *const c_void,
    in_client_data: *mut c_void,
) -> i32;

#[repr(C)]
struct PropAddr {
    selector: u32,
    scope: u32,
    element: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq)]
struct AudioStreamBasicDescription {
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
struct AudioBufferListHeader {
    count: u32,
    buffers: [AudioBuffer; 1],
}

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectHasProperty(obj: u32, addr: *const PropAddr) -> u8;
    fn AudioObjectGetPropertyDataSize(
        obj: u32,
        addr: *const PropAddr,
        qual_size: u32,
        qual: *const c_void,
        out_size: *mut u32,
    ) -> i32;
    fn AudioObjectGetPropertyData(
        obj: u32,
        addr: *const PropAddr,
        qual_size: u32,
        qual: *const c_void,
        size: *mut u32,
        out: *mut c_void,
    ) -> i32;
    fn AudioHardwareCreateAggregateDevice(desc: *const c_void, out_device_id: *mut u32) -> i32;
    fn AudioHardwareDestroyAggregateDevice(device_id: u32) -> i32;
    fn AudioDeviceCreateIOProcID(
        device_id: u32,
        proc_: AudioDeviceIOProc,
        client_data: *mut c_void,
        out_proc_id: *mut *mut c_void,
    ) -> i32;
    fn AudioDeviceDestroyIOProcID(device_id: u32, proc_id: *mut c_void) -> i32;
    fn AudioDeviceStart(device_id: u32, proc_id: *mut c_void) -> i32;
    fn AudioDeviceStop(device_id: u32, proc_id: *mut c_void) -> i32;
}


struct CfOwned(*const c_void);

impl CfOwned {
    fn new(ptr: *const c_void) -> Result<Self> {
        if ptr.is_null() {
            bail!("CoreFoundation allocation returned null");
        }
        Ok(Self(ptr))
    }

    fn ptr(&self) -> *const c_void {
        self.0
    }
}

impl Drop for CfOwned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) };
        }
    }
}

struct TapSymbols {
    create_tap: CreateProcessTapFn,
    destroy_tap: DestroyProcessTapFn,
    desc_class: &'static AnyClass,
}

fn resolve_tap_symbols() -> Result<TapSymbols> {
    let Some(desc_class) = AnyClass::get(c"CATapDescription") else {
        bail!("CATapDescription class not available (requires macOS 14.2+)");
    };
    let create_ptr = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"AudioHardwareCreateProcessTap".as_ptr()) };
    if create_ptr.is_null() {
        bail!("AudioHardwareCreateProcessTap symbol not available (requires macOS 14.2+)");
    }
    let destroy_ptr = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"AudioHardwareDestroyProcessTap".as_ptr()) };
    if destroy_ptr.is_null() {
        bail!("AudioHardwareDestroyProcessTap symbol not available (requires macOS 14.2+)");
    }
    Ok(TapSymbols {
        create_tap: unsafe { std::mem::transmute::<*mut c_void, CreateProcessTapFn>(create_ptr) },
        destroy_tap: unsafe { std::mem::transmute::<*mut c_void, DestroyProcessTapFn>(destroy_ptr) },
        desc_class,
    })
}

fn get_prop<T: Copy>(obj: u32, selector: u32, scope: u32, element: u32, init: T) -> Option<T> {
    let addr = PropAddr { selector, scope, element };
    let mut v = init;
    let mut size = std::mem::size_of::<T>() as u32;
    unsafe {
        if AudioObjectHasProperty(obj, &addr) == 0 {
            return None;
        }
        (AudioObjectGetPropertyData(obj, &addr, 0, std::ptr::null(), &mut size, &mut v as *mut T as *mut c_void) == 0)
            .then_some(v)
    }
}

fn own_process_audio_object() -> Option<u32> {
    let addr = PropAddr { selector: PROP_TRANSLATE_PID_TO_PROCESS, scope: SCOPE_GLOBAL, element: ELEMENT_MAIN };
    let pid = std::process::id() as i32;
    let mut proc_obj = 0u32;
    let mut out_size = std::mem::size_of::<u32>() as u32;
    let st = unsafe {
        AudioObjectGetPropertyData(
            SYSTEM_OBJECT,
            &addr,
            std::mem::size_of::<i32>() as u32,
            &pid as *const i32 as *const c_void,
            &mut out_size,
            &mut proc_obj as *mut u32 as *mut c_void,
        )
    };
    (st == 0 && proc_obj != 0).then_some(proc_obj)
}

fn create_tap(syms: &TapSymbols) -> Result<(u32, String)> {
    autoreleasepool(|_| {
        let excluded: Retained<NSArray<NSNumber>> = match own_process_audio_object() {
            Some(obj_id) => NSArray::from_retained_slice(&[NSNumber::new_u32(obj_id)]),
            None => NSArray::new(),
        };
        let tap_desc = unsafe {
            let alloc: *mut AnyObject = msg_send![syms.desc_class, alloc];
            if alloc.is_null() {
                bail!("CATapDescription alloc returned nil");
            }
            let ptr: *mut AnyObject = msg_send![alloc, initStereoGlobalTapButExcludeProcesses: &*excluded];
            Retained::from_raw(ptr).ok_or_else(|| anyhow!("CATapDescription initStereoGlobalTapButExcludeProcesses returned nil"))?
        };
        unsafe {
            // CATapUnmuted = 0: capture audio without muting tapped processes.
            let _: () = msg_send![&*tap_desc, setMuteBehavior: 0isize];
            let has_private: bool = msg_send![&*tap_desc, respondsToSelector: sel!(setPrivate:)];
            if has_private {
                let _: () = msg_send![&*tap_desc, setPrivate: true];
            }
        }
        let tap_uid = unsafe {
            let uuid: Option<Retained<AnyObject>> = msg_send![&*tap_desc, UUID];
            let uuid = uuid.ok_or_else(|| anyhow!("CATapDescription UUID returned nil"))?;
            let uuid_str: Option<Retained<NSString>> = msg_send![&*uuid, UUIDString];
            uuid_str.ok_or_else(|| anyhow!("CATapDescription UUIDString returned nil"))?.to_string()
        };
        let mut tap_id = 0u32;
        let st = unsafe { (syms.create_tap)(Retained::as_ptr(&tap_desc) as *mut AnyObject, &mut tap_id) };
        if st != 0 || tap_id == 0 {
            bail!("AudioHardwareCreateProcessTap failed (OSStatus {st})");
        }
        Ok((tap_id, tap_uid))
    })
}

fn create_aggregate_device(tap_uid: &str) -> Result<u32> {
    let agg_uid = format!(
        "com.rc.remote-control.tap.{}.{}",
        std::process::id(),
        AGG_COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let k_sub_uid = CfOwned::new(crate::macsys::cf_string("uid"))?;
    let v_sub_uid = CfOwned::new(crate::macsys::cf_string(tap_uid))?;
    let k_sub_drift = CfOwned::new(crate::macsys::cf_string("drift"))?;

    let sub_keys = [k_sub_uid.ptr(), k_sub_drift.ptr()];
    let sub_vals = [v_sub_uid.ptr(), unsafe { kCFBooleanTrue }];
    let sub_tap_dict = CfOwned::new(unsafe {
        CFDictionaryCreate(
            std::ptr::null(),
            sub_keys.as_ptr(),
            sub_vals.as_ptr(),
            sub_keys.len() as isize,
            &kCFTypeDictionaryKeyCallBacks as *const c_void,
            &kCFTypeDictionaryValueCallBacks as *const c_void,
        )
    })?;

    let tap_list_items = [sub_tap_dict.ptr()];
    let tap_list = CfOwned::new(unsafe {
        CFArrayCreate(
            std::ptr::null(),
            tap_list_items.as_ptr(),
            tap_list_items.len() as isize,
            &kCFTypeArrayCallBacks,
        )
    })?;

    let k_uid = CfOwned::new(crate::macsys::cf_string("uid"))?;
    let v_uid = CfOwned::new(crate::macsys::cf_string(&agg_uid))?;
    let k_name = CfOwned::new(crate::macsys::cf_string("name"))?;
    let v_name = CfOwned::new(crate::macsys::cf_string("rc-audio-tap"))?;
    let k_private = CfOwned::new(crate::macsys::cf_string("private"))?;
    let k_stacked = CfOwned::new(crate::macsys::cf_string("stacked"))?;
    let k_autostart = CfOwned::new(crate::macsys::cf_string("tapautostart"))?;
    let k_taps = CfOwned::new(crate::macsys::cf_string("taps"))?;

    let keys = [k_uid.ptr(), k_name.ptr(), k_private.ptr(), k_stacked.ptr(), k_autostart.ptr(), k_taps.ptr()];
    let vals = [
        v_uid.ptr(),
        v_name.ptr(),
        unsafe { kCFBooleanTrue },
        unsafe { kCFBooleanFalse },
        unsafe { kCFBooleanFalse },
        tap_list.ptr(),
    ];
    let agg_dict = CfOwned::new(unsafe {
        CFDictionaryCreate(
            std::ptr::null(),
            keys.as_ptr(),
            vals.as_ptr(),
            keys.len() as isize,
            &kCFTypeDictionaryKeyCallBacks as *const c_void,
            &kCFTypeDictionaryValueCallBacks as *const c_void,
        )
    })?;

    let mut agg_id = 0u32;
    let st = unsafe { AudioHardwareCreateAggregateDevice(agg_dict.ptr(), &mut agg_id) };
    if st != 0 || agg_id == 0 {
        bail!("AudioHardwareCreateAggregateDevice failed (OSStatus {st})");
    }
    Ok(agg_id)
}

fn first_input_stream(agg_id: u32) -> Option<u32> {
    let addr = PropAddr { selector: PROP_DEVICE_STREAMS, scope: SCOPE_INPUT, element: ELEMENT_MAIN };
    let mut size = 0u32;
    unsafe {
        if AudioObjectHasProperty(agg_id, &addr) == 0
            || AudioObjectGetPropertyDataSize(agg_id, &addr, 0, std::ptr::null(), &mut size) != 0
            || size < std::mem::size_of::<u32>() as u32
        {
            return None;
        }
        let count = size as usize / std::mem::size_of::<u32>();
        let mut streams = vec![0u32; count];
        if AudioObjectGetPropertyData(agg_id, &addr, 0, std::ptr::null(), &mut size, streams.as_mut_ptr() as *mut c_void) != 0 {
            return None;
        }
        streams.into_iter().find(|&id| id != 0)
    }
}

fn is_valid_asbd(d: &AudioStreamBasicDescription) -> bool {
    d.sample_rate.is_finite() && d.sample_rate > 0.0 && d.channels_per_frame > 0
}

fn query_input_format(agg_id: u32, tap_asbd: Option<AudioStreamBasicDescription>) -> Result<AudioStreamBasicDescription> {
    let mut asbd = get_prop(agg_id, PROP_STREAM_FORMAT, SCOPE_INPUT, ELEMENT_MAIN, AudioStreamBasicDescription::default())
        .filter(is_valid_asbd)
        .or_else(|| {
            first_input_stream(agg_id)
                .and_then(|s| get_prop(s, PROP_STREAM_FORMAT, SCOPE_GLOBAL, ELEMENT_MAIN, AudioStreamBasicDescription::default()))
                .filter(is_valid_asbd)
        })
        .or_else(|| tap_asbd.filter(is_valid_asbd))
        .ok_or_else(|| anyhow!("could not determine process tap input stream format"))?;

    if !asbd.sample_rate.is_finite() || asbd.sample_rate <= 0.0 {
        if let Some(rate) = get_prop(agg_id, PROP_NOMINAL_SAMPLE_RATE, SCOPE_GLOBAL, ELEMENT_MAIN, 0f64)
            && rate.is_finite()
            && rate > 0.0
        {
            asbd.sample_rate = rate;
        }
    }
    if asbd.format_id != FORMAT_LPCM || (asbd.format_flags & FLAG_IS_FLOAT) == 0 || asbd.bits_per_channel != 32 {
        bail!(
            "unsupported process tap format (id={:#x}, flags={:#x}, bits={})",
            asbd.format_id,
            asbd.format_flags,
            asbd.bits_per_channel
        );
    }
    if !is_valid_asbd(&asbd) {
        bail!("invalid process tap sample rate or channel count");
    }
    Ok(asbd)
}

// The aggregate may continue reporting its previous format while a device
// changes. Track both descriptors and the route, not just the rounded rate.
#[derive(Default, PartialEq)]
struct InputFormat {
    output: Option<u32>,
    tap: Option<AudioStreamBasicDescription>,
    input: AudioStreamBasicDescription,
}

impl InputFormat {
    fn read(agg_id: u32, tap_id: u32) -> Result<Self> {
        let output = get_prop(SYSTEM_OBJECT, PROP_DEFAULT_OUTPUT, SCOPE_GLOBAL, ELEMENT_MAIN, 0u32);
        let tap = get_prop(tap_id, PROP_TAP_FORMAT, SCOPE_GLOBAL, ELEMENT_MAIN, AudioStreamBasicDescription::default())
            .filter(is_valid_asbd);
        let input = query_input_format(agg_id, tap)?;
        Ok(Self { output, tap, input })
    }
}

/// Converts raw CoreAudio `AudioBuffer` slices (interleaved or non-interleaved f32 PCM)
/// into interleaved `Vec<f32>` and the resolved channel count.
fn extract_interleaved_f32(buffers: &[(&[f32], u32)], expected_channels: u16, non_interleaved: bool) -> Option<(u16, Vec<f32>)> {
    if buffers.is_empty() {
        return None;
    }
    let treat_non_interleaved = non_interleaved || (buffers.len() > 1 && buffers[0].1 <= 1);
    if treat_non_interleaved {
        let ch = (expected_channels as usize).min(buffers.len()).clamp(1, 8);
        let frames = buffers.iter().take(ch).map(|(src, _)| src.len()).max().unwrap_or(0);
        if frames == 0 {
            return None;
        }
        let mut out = vec![0.0f32; frames * ch];
        for (c, (src, _)) in buffers.iter().take(ch).enumerate() {
            for (i, &s) in src.iter().take(frames).enumerate() {
                out[i * ch + c] = s;
            }
        }
        Some((ch as u16, out))
    } else {
        let (src, buf_ch) = buffers[0];
        let ch = (if buf_ch > 0 { buf_ch } else { expected_channels as u32 }).clamp(1, 8) as usize;
        let aligned = (src.len() / ch) * ch;
        if aligned == 0 {
            return None;
        }
        Some((ch as u16, src[..aligned].to_vec()))
    }
}

struct IoContext {
    rate: u32,
    channels: u16,
    non_interleaved: bool,
    stopped: AtomicBool,
    callbacks: AtomicU64,
    sink: Mutex<Box<dyn FnMut(Sound) + Send>>,
}

unsafe extern "C" fn io_proc(
    _in_device: u32,
    _in_now: *const c_void,
    in_input_data: *const AudioBufferListHeader,
    _in_input_time: *const c_void,
    _out_output_data: *mut c_void,
    _in_output_time: *const c_void,
    in_client_data: *mut c_void,
) -> i32 {
    if in_input_data.is_null() || in_client_data.is_null() {
        return 0;
    }
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx = unsafe { &*(in_client_data as *const IoContext) };
        if ctx.stopped.load(Ordering::Acquire) {
            return;
        }
        // Never block or allocate on the real-time audio thread if the sink is contended.
        let Ok(mut sink) = ctx.sink.try_lock() else {
            return;
        };
        let n = unsafe { (*in_input_data).count as usize };
        if !(1..=8).contains(&n) {
            return;
        }
        let raw_buffers = unsafe {
            let ptr = std::ptr::addr_of!((*in_input_data).buffers) as *const AudioBuffer;
            std::slice::from_raw_parts(ptr, n)
        };
        let mut slices: [(&[f32], u32); 8] = [(&[], 0); 8];
        for (slot, b) in slices.iter_mut().zip(raw_buffers.iter()) {
            let data = b.data.cast::<f32>();
            let bytes = b.size as usize;
            if data.is_null() || bytes == 0 {
                *slot = (&[], b.channels); // Keep the plane's position for zero filling.
                continue;
            }
            if !data.is_aligned() || bytes % size_of::<f32>() != 0 {
                return;
            }
            *slot = (unsafe { std::slice::from_raw_parts(data, bytes / size_of::<f32>()) }, b.channels);
        }
        let Some((channels, samples)) = extract_interleaved_f32(&slices[..n], ctx.channels, ctx.non_interleaved) else {
            return;
        };
        if channels != ctx.channels || samples.is_empty() || ctx.stopped.load(Ordering::Acquire) {
            return;
        }
        ctx.callbacks.fetch_add(1, Ordering::Relaxed);
        sink(Sound { rate: ctx.rate, channels, samples });
    }));
    0
}

/// Active Core Audio Process Tap capture. Dropping stops IO, destroys the
/// IOProc, aggregate device, and tap, then frees the callback context.
pub struct Capture {
    tap_id: u32,
    agg_id: u32,
    proc_id: Option<*mut c_void>,
    ctx: *mut IoContext,
    destroy_tap: DestroyProcessTapFn,
    format: InputFormat,
}

// SAFETY: CoreAudio IDs, IOProcID, function pointer, and uniquely owned IoContext
// (whose inner callback is Send) are safe to move across threads; CoreAudio
// teardown APIs are thread-safe.
unsafe impl Send for Capture {}

impl Capture {
    pub fn start(sink: Box<dyn FnMut(Sound) + Send>) -> Result<Self> {
        let syms = resolve_tap_symbols()?;
        let (tap_id, tap_uid) = create_tap(&syms)?;
        // Wrap tap_id in Self immediately so every subsequent failure cleans up via Drop.
        let mut cap = Self {
            tap_id,
            agg_id: 0,
            proc_id: None,
            ctx: std::ptr::null_mut(),
            destroy_tap: syms.destroy_tap,
            format: InputFormat::default(),
        };

        cap.agg_id = create_aggregate_device(&tap_uid)?;
        cap.format = InputFormat::read(cap.agg_id, tap_id)?;
        let asbd = cap.format.input;
        let sample_rate = cap.sample_rate();
        let channels = asbd.channels_per_frame.clamp(1, 8) as u16;
        let non_interleaved = (asbd.format_flags & FLAG_IS_NON_INTERLEAVED) != 0;

        let ctx = Box::into_raw(Box::new(IoContext {
            rate: sample_rate,
            channels,
            non_interleaved,
            stopped: AtomicBool::new(false),
            callbacks: AtomicU64::new(0),
            sink: Mutex::new(sink),
        }));
        cap.ctx = ctx;

        let mut proc_id = std::ptr::null_mut();
        let st = unsafe { AudioDeviceCreateIOProcID(cap.agg_id, io_proc, ctx as *mut c_void, &mut proc_id) };
        if st != 0 || proc_id.is_null() {
            bail!("AudioDeviceCreateIOProcID failed (OSStatus {st})");
        }
        cap.proc_id = Some(proc_id);

        let st = unsafe { AudioDeviceStart(cap.agg_id, proc_id) };
        if st != 0 {
            bail!("AudioDeviceStart failed (OSStatus {st})");
        }

        Ok(cap)
    }

    pub fn sample_rate(&self) -> u32 {
        self.format.input.sample_rate.round() as u32
    }

    // On the capture loop, never the realtime IOProc. A failed re-read also
    // invalidates queued data: reopening starts with a fresh channel and DSP.
    pub fn format_changed(&self) -> bool {
        match InputFormat::read(self.agg_id, self.tap_id) {
            Ok(current) => current != self.format,
            Err(e) => {
                crate::log!("audio capture: tap format recheck failed: {e:#}");
                true
            }
        }
    }

    pub fn callbacks_seen(&self) -> u64 {
        if self.ctx.is_null() {
            return 0;
        }
        unsafe { (*self.ctx).callbacks.load(Ordering::Relaxed) }
    }

    pub fn stopped(&self) -> bool {
        if self.agg_id == 0 {
            return true;
        }
        get_prop(self.agg_id, PROP_DEVICE_IS_ALIVE, SCOPE_GLOBAL, ELEMENT_MAIN, 1u32).is_some_and(|alive| alive == 0)
    }

    fn close(&mut self) {
        let ctx = std::mem::replace(&mut self.ctx, std::ptr::null_mut());
        let agg = std::mem::take(&mut self.agg_id);
        let tap = std::mem::take(&mut self.tap_id);
        unsafe {
            if !ctx.is_null() {
                (*ctx).stopped.store(true, Ordering::Release);
            }
            let mut unregistered = true;
            if let Some(proc_id) = self.proc_id.take() {
                log_status("AudioDeviceStop", agg, AudioDeviceStop(agg, proc_id));
                unregistered = log_status("AudioDeviceDestroyIOProcID", agg, AudioDeviceDestroyIOProcID(agg, proc_id));
            }
            if agg != 0 {
                log_status("AudioHardwareDestroyAggregateDevice", agg, AudioHardwareDestroyAggregateDevice(agg));
            }
            if tap != 0 {
                log_status("AudioHardwareDestroyProcessTap", tap, (self.destroy_tap)(tap));
            }
            // Even a successful Stop does not unregister the callback.
            if !ctx.is_null() {
                if unregistered {
                    drop(Box::from_raw(ctx));
                } else {
                    crate::log!("audio capture: retaining stopped IOProc context to avoid use-after-free");
                }
            }
        }
    }
}

fn log_status(operation: &str, id: u32, status: i32) -> bool {
    if status != 0 {
        crate::log!("audio capture: {operation}({id}) failed (OSStatus {status})");
    }
    status == 0
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_complete_frames_count_as_callbacks() {
        let ctx = IoContext {
            rate: 48_000, channels: 2, non_interleaved: false,
            stopped: AtomicBool::new(false), callbacks: AtomicU64::new(0),
            sink: Mutex::new(Box::new(|_| {})),
        };
        let null = std::ptr::null_mut();
        let run = |list: *const AudioBufferListHeader| unsafe {
            io_proc(0, null, list, null, null, null, std::ptr::addr_of!(ctx).cast_mut().cast());
            ctx.callbacks.load(Ordering::Relaxed)
        };
        let mut list = AudioBufferListHeader {
            count: 0,
            buffers: [AudioBuffer { channels: 2, size: 8, data: null }],
        };
        assert_eq!(run(std::ptr::null()), 0);
        assert_eq!(run(&list), 0);
        list.count = 1;
        assert_eq!(run(&list), 0);
        let mut stereo = [0.0f32; 2];
        list.buffers[0].data = stereo.as_mut_ptr().cast();
        list.buffers[0].size = 4; // Half a stereo frame.
        assert_eq!(run(&list), 0);
        list.buffers[0].size = 8;
        let guard = ctx.sink.lock().unwrap();
        assert_eq!(run(&list), 0);
        drop(guard);
        assert_eq!(run(&list), 1); // Silence is still a valid frame.
        ctx.stopped.store(true, Ordering::Release);
        assert_eq!(run(&list), 1);
    }

    #[test]
    fn callback_zero_fills_a_missing_plane_but_skips_an_empty_packet() {
        #[repr(C)]
        struct Stereo { count: u32, buffers: [AudioBuffer; 2] }
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = IoContext {
            rate: 48_000, channels: 2, non_interleaved: true,
            stopped: AtomicBool::new(false), callbacks: AtomicU64::new(0),
            sink: Mutex::new(Box::new(move |sound| tx.send(sound.samples).unwrap())),
        };
        let null = std::ptr::null_mut();
        let run = |list: &Stereo| unsafe {
            io_proc(0, null, std::ptr::from_ref(list).cast(), null, null, null, std::ptr::addr_of!(ctx).cast_mut().cast());
            ctx.callbacks.load(Ordering::Relaxed)
        };
        let mut right = [0.5f32, -0.25];
        let mut list = Stereo { count: 2, buffers: [
            AudioBuffer { channels: 1, size: 8, data: null },
            AudioBuffer { channels: 1, size: 0, data: right.as_mut_ptr().cast() },
        ] };
        assert_eq!(run(&list), 0);
        assert!(rx.try_recv().is_err());
        list.buffers[1].size = 8;
        assert_eq!(run(&list), 1);
        assert_eq!(rx.try_recv().unwrap(), [0.0, 0.5, 0.0, -0.25]);
        list.buffers[0] = AudioBuffer { channels: 1, size: 0, data: right.as_mut_ptr().cast() };
        list.buffers.swap(0, 1);
        assert_eq!(run(&list), 2);
        assert_eq!(rx.try_recv().unwrap(), [0.5, 0.0, -0.25, 0.0]);
    }

    #[test]
    fn format_snapshot_detects_route_and_layout_changes() {
        let pcm = AudioStreamBasicDescription {
            sample_rate: 48_000.0, channels_per_frame: 2, ..Default::default()
        };
        let snapshot = || InputFormat { output: Some(1), tap: Some(pcm), input: pcm };
        let mut current = snapshot();
        assert!(current == snapshot());
        current.output = Some(2);
        assert!(current != snapshot());
        current = snapshot();
        current.input.sample_rate = 44_100.0;
        assert!(current != snapshot());
        current = snapshot();
        current.tap.as_mut().unwrap().format_flags ^= FLAG_IS_NON_INTERLEAVED;
        assert!(current != snapshot());
    }

    #[test]
    fn partial_start_can_close_twice_after_a_teardown_error() {
        static DESTROYS: AtomicU64 = AtomicU64::new(0);
        unsafe extern "C" fn fail_destroy(_: u32) -> i32 {
            DESTROYS.fetch_add(1, Ordering::Relaxed);
            -1
        }
        let mut cap = Capture {
            tap_id: 11, agg_id: 0, proc_id: None, ctx: std::ptr::null_mut(),
            destroy_tap: fail_destroy, format: InputFormat::default(),
        };
        cap.close();
        assert!(cap.stopped());
        drop(cap);
        assert_eq!(DESTROYS.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn extract_interleaved_stereo_and_mono() {
        let buf = [0.1f32, -0.1, 0.2, -0.2, 0.3];
        let (ch, out) = extract_interleaved_f32(&[(&buf, 2)], 2, false).unwrap();
        assert_eq!(ch, 2);
        assert_eq!(out, vec![0.1, -0.1, 0.2, -0.2]);

        let mono = [0.25f32, 0.5, -0.75];
        let (ch, out) = extract_interleaved_f32(&[(&mono, 1)], 1, false).unwrap();
        assert_eq!(ch, 1);
        assert_eq!(out, vec![0.25, 0.5, -0.75]);
    }

    #[test]
    fn extract_non_interleaved_stereo_and_mono() {
        let left = [0.1f32, 0.2, 0.3];
        let right = [-0.1f32, -0.2, -0.3];
        let (ch, out) = extract_interleaved_f32(&[(&left, 1), (&right, 1)], 2, true).unwrap();
        assert_eq!(ch, 2);
        assert_eq!(out, vec![0.1, -0.1, 0.2, -0.2, 0.3, -0.3]);

        // Also auto-detects multi-buffer planar layout even if flag wasn't set.
        let (ch, out) = extract_interleaved_f32(&[(&left, 1), (&right, 1)], 2, false).unwrap();
        assert_eq!(ch, 2);
        assert_eq!(out, vec![0.1, -0.1, 0.2, -0.2, 0.3, -0.3]);

        let (ch, out) = extract_interleaved_f32(&[(&left, 1)], 1, true).unwrap();
        assert_eq!(ch, 1);
        assert_eq!(out, vec![0.1, 0.2, 0.3]);

        // Missing/empty first plane preserves second plane with zeros in plane 0.
        let (ch, out) = extract_interleaved_f32(&[(&[], 1), (&right, 1)], 2, true).unwrap();
        assert_eq!(ch, 2);
        assert_eq!(out, vec![0.0, -0.1, 0.0, -0.2, 0.0, -0.3]);
    }

    #[test]
    fn extract_empty_returns_none() {
        assert!(extract_interleaved_f32(&[], 2, false).is_none());
        assert!(extract_interleaved_f32(&[(&[], 2)], 2, false).is_none());
        assert!(extract_interleaved_f32(&[(&[], 1), (&[], 1)], 2, true).is_none());
    }
}
