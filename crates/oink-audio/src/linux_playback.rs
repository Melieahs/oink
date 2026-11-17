//! PipeWire real-time audio playback stream backend.
use crate::linux_devices::cstr_to_string;
use crate::playback::NativeRender;
use serde::Serialize;
use std::cell::UnsafeCell;
use std::ffi::{CString, c_char, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug)]
pub struct NativeOutputTiming {
    pub period_frames: u32,
    pub native_gap_frames: Option<u64>,
    pub callback_at: Instant,
    pub playback_at: Option<Instant>,
    pub sample_rate: u32,
    pub channels: u16,
    pub padding_frames: u32,
    pub buffer_frames: u32,
}

#[derive(Clone, Debug, Serialize)]
pub struct NativeOutputInfo {
    pub sample_rate: u32,
    pub channels: u16,
    pub backend: String,
    pub requested_buffer_frames: Option<u32>,
    pub actual_buffer_frames: u32,
    pub stream_latency_ms: Option<f64>,
    pub timestamp_source: String,
}

#[repr(C)]
#[derive(Default)]
struct OinkPlaybackInfo {
    sample_rate: u32,
    channels: u32,
    buffer_frames: u32,
    requested_frames: u32,
}

type OinkPlaybackRenderFn = extern "C" fn(
    ctx: *mut c_void,
    samples: *mut f32,
    len_floats: usize,
    sample_rate: u32,
    channels: u32,
    frames: u32,
    delay_ns: u64,
    padding_frames: u32,
    buffer_frames: u32,
);

type OinkPlaybackErrorFn = extern "C" fn(ctx: *mut c_void, message: *const c_char, invalidated: bool);

#[repr(C)]
struct OinkPlaybackOpaque {
    _private: [u8; 0],
}

unsafe extern "C" {
    fn oink_linux_audio_playback_start(
        sink_name: *const c_char,
        requested_buffer_frames: i64,
        render_fn: OinkPlaybackRenderFn,
        error_fn: OinkPlaybackErrorFn,
        rust_ctx: *mut c_void,
        info_out: *mut OinkPlaybackInfo,
        error: *mut c_char,
        error_cap: usize,
    ) -> *mut OinkPlaybackOpaque;
    fn oink_linux_audio_playback_check_invalidated(pb: *mut OinkPlaybackOpaque) -> bool;
    fn oink_linux_audio_playback_stop(pb: *mut OinkPlaybackOpaque);
}

struct PlaybackContext {
    callback: UnsafeCell<Box<dyn NativeRender>>,
    on_error: Mutex<Option<Box<dyn FnMut(String) + Send>>>,
    panicked: AtomicBool,
    invalidated: Arc<AtomicBool>,
}

// SAFETY: `callback` is accessed strictly on PipeWire's serialized playback process callback,
// while `on_error` is guarded by a `Mutex` and atomic flags are thread-safe.
unsafe impl Sync for PlaybackContext {}

extern "C" fn render_trampoline(
    ctx: *mut c_void,
    samples: *mut f32,
    len_floats: usize,
    sample_rate: u32,
    channels: u32,
    frames: u32,
    delay_ns: u64,
    padding_frames: u32,
    buffer_frames: u32,
) {
    let started = Instant::now();
    // SAFETY: `ctx` points to heap-allocated `PlaybackContext` alive until `stop` returns.
    let context = unsafe { &*ctx.cast::<PlaybackContext>() };
    // SAFETY: Native callback supplies writable interleaved slice of `len_floats` floats.
    let output = unsafe { std::slice::from_raw_parts_mut(samples, len_floats) };
    if context.panicked.load(Ordering::Relaxed) {
        output.fill(0.0);
        return;
    }
    let playback_at = (delay_ns > 0).then(|| started + Duration::from_nanos(delay_ns));
    let timing = NativeOutputTiming {
        period_frames: frames,
        native_gap_frames: None,
        callback_at: started,
        playback_at,
        sample_rate,
        channels: channels.min(u16::MAX as u32) as u16,
        padding_frames,
        buffer_frames,
    };
    // SAFETY: PipeWire serializes `process` callbacks for this stream.
    let callback = unsafe { &mut *context.callback.get() };
    if catch_unwind(AssertUnwindSafe(|| callback.fill(output, timing))).is_err() {
        output.fill(0.0);
        context.panicked.store(true, Ordering::Release);
        return;
    }
    callback.complete(started.elapsed());
}

extern "C" fn error_trampoline(ctx: *mut c_void, message: *const c_char, invalidated: bool) {
    // SAFETY: `ctx` points to heap-allocated `PlaybackContext` alive until `stop` returns.
    let context = unsafe { &*ctx.cast::<PlaybackContext>() };
    if invalidated {
        context.invalidated.store(true, Ordering::Release);
    }
    // SAFETY: Bridge passes NUL-terminated ASCII/UTF-8 error string.
    let msg = if message.is_null() {
        "PipeWire playback error".to_string()
    } else {
        unsafe { std::ffi::CStr::from_ptr(message) }
            .to_string_lossy()
            .into_owned()
    };
    if let Ok(mut guard) = context.on_error.lock()
        && let Some(cb) = guard.as_mut()
    {
        cb(msg);
    }
}

pub struct NativePlayback {
    raw: *mut OinkPlaybackOpaque,
    ctx: *mut PlaybackContext,
    invalidated: Arc<AtomicBool>,
    info: NativeOutputInfo,
}

impl std::fmt::Debug for NativePlayback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativePlayback").field("info", &self.info).finish_non_exhaustive()
    }
}

// SAFETY: Ownership moves between the audio owner thread and drop; C teardown joins threads before freeing.
unsafe impl Send for NativePlayback {}

impl NativePlayback {
    pub fn start(
        endpoint_raw_id: &str,
        requested: Option<u32>,
        callback: Box<dyn NativeRender>,
        on_error: Box<dyn FnMut(String) + Send>,
    ) -> Result<Self, String> {
        if endpoint_raw_id.is_empty() || endpoint_raw_id.contains('\0') || endpoint_raw_id.len() > 4096 {
            return Err("invalid PipeWire output endpoint ID".into());
        }
        let c_sink = CString::new(endpoint_raw_id).map_err(|_| "invalid PipeWire sink name".to_string())?;
        let invalidated = Arc::new(AtomicBool::new(false));
        let ctx_ptr = Box::into_raw(Box::new(PlaybackContext {
            callback: UnsafeCell::new(callback),
            on_error: Mutex::new(Some(on_error)),
            panicked: AtomicBool::new(false),
            invalidated: Arc::clone(&invalidated),
        }));

        let req_frames = requested.map_or(-1i64, i64::from);
        let mut raw_info = OinkPlaybackInfo::default();
        let mut error = [0 as c_char; 256];
        // SAFETY: All pointers are valid for duration of `oink_linux_audio_playback_start`; on failure we free `ctx_ptr`.
        let raw = unsafe {
            oink_linux_audio_playback_start(
                c_sink.as_ptr(),
                req_frames,
                render_trampoline,
                error_trampoline,
                ctx_ptr.cast(),
                &mut raw_info,
                error.as_mut_ptr(),
                error.len(),
            )
        };
        if raw.is_null() {
            // SAFETY: Stream failed to start so no callbacks are active; reclaim `ctx_ptr`.
            drop(unsafe { Box::from_raw(ctx_ptr) });
            return Err(cstr_to_string(&error));
        }

        let sample_rate = raw_info.sample_rate.max(1);
        let buffer_frames = raw_info.buffer_frames.max(1);
        let stream_latency_ms = Some((buffer_frames as f64 * 1000.0) / sample_rate as f64);
        let info = NativeOutputInfo {
            sample_rate,
            channels: raw_info.channels.clamp(1, u16::MAX as u32) as u16,
            backend: "pipewire_stream_rt".into(),
            requested_buffer_frames: requested,
            actual_buffer_frames: buffer_frames,
            stream_latency_ms,
            timestamp_source: "pw_stream_get_time_n + CLOCK_MONOTONIC".into(),
        };
        Ok(Self {
            raw,
            ctx: ctx_ptr,
            invalidated,
            info,
        })
    }

    pub fn info(&self) -> NativeOutputInfo {
        self.info.clone()
    }

    pub fn device_invalidated(&self) -> bool {
        if self.invalidated.load(Ordering::Acquire) {
            return true;
        }
        if !self.raw.is_null() {
            // SAFETY: `self.raw` remains live until `shutdown`.
            let gone = unsafe { oink_linux_audio_playback_check_invalidated(self.raw) };
            if gone {
                self.invalidated.store(true, Ordering::Release);
                return true;
            }
        }
        false
    }

    pub fn shutdown(&mut self) -> bool {
        if !self.raw.is_null() {
            // SAFETY: `oink_linux_audio_playback_stop` stops PipeWire loop and destroys stream before returning.
            unsafe { oink_linux_audio_playback_stop(self.raw) };
            self.raw = std::ptr::null_mut();
        }
        if !self.ctx.is_null() {
            // SAFETY: Stream loop is stopped, so no callbacks remain running.
            drop(unsafe { Box::from_raw(self.ctx) });
            self.ctx = std::ptr::null_mut();
        }
        true
    }
}

impl Drop for NativePlayback {
    fn drop(&mut self) {
        self.shutdown();
    }
}
