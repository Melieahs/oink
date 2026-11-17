//! PipeWire system-output monitor capture (`stream.capture.sink = true`) and mute recovery.
use crate::CaptureInfo;
use crate::endpoint_mute::Lease;
use crate::linux_devices::{self, EndpointFault, cstr_to_string};
use crate::recovery::{EndpointBackend, EndpointState, Journal, RecoveryReport, RestorePermit};
use crate::source::{Encoder, Stamp};
use std::cell::UnsafeCell;
use std::ffi::{CString, c_char, c_void};
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

type OinkCaptureSamplesFn = extern "C" fn(
    ctx: *mut c_void,
    samples: *const f32,
    len_floats: usize,
    delay_ns: u64,
    discontinuity: bool,
);
type OinkCaptureTickFn = extern "C" fn(ctx: *mut c_void);
type OinkCaptureErrorFn = extern "C" fn(ctx: *mut c_void, message: *const c_char, restart_reason: *const c_char);

#[repr(C)]
struct OinkCaptureOpaque {
    _private: [u8; 0],
}

unsafe extern "C" {
    fn oink_linux_audio_capture_start_ex(
        target_name: *const c_char,
        capture_sink: bool,
        sample_rate: u32,
        requested_frames: u32,
        samples_fn: OinkCaptureSamplesFn,
        tick_fn: OinkCaptureTickFn,
        error_fn: OinkCaptureErrorFn,
        rust_ctx: *mut c_void,
        error: *mut c_char,
        error_cap: usize,
    ) -> *mut OinkCaptureOpaque;
    fn oink_linux_audio_capture_check_invalidated(cap: *mut OinkCaptureOpaque) -> bool;
    fn oink_linux_audio_capture_stop(cap: *mut OinkCaptureOpaque);
}

#[derive(Clone)]
pub(crate) struct PipeWireMuteBackend {
    inner: Arc<Mutex<MuteTracker>>,
    ownership_lost: Arc<AtomicBool>,
    mute_ownership_lost: Arc<AtomicBool>,
    last_gen_checked: Arc<AtomicU64>,
}

struct MuteTracker {
    expected: Option<EndpointState>,
}

impl PipeWireMuteBackend {
    fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(MuteTracker { expected: None })),
            ownership_lost: Arc::new(AtomicBool::new(false)),
            mute_ownership_lost: Arc::new(AtomicBool::new(false)),
            last_gen_checked: Arc::new(AtomicU64::new(linux_devices::controls_generation())),
        }
    }

    fn strip_endpoint(endpoint: &str) -> Result<&str, String> {
        linux_devices::strip_id(endpoint)
            .ok_or_else(|| format!("invalid PipeWire endpoint identifier: {endpoint}"))
    }

    fn refresh_ownership(&self) {
        let gen_now = linux_devices::controls_generation();
        if gen_now == self.last_gen_checked.load(Ordering::Acquire) {
            return;
        }
        let expected = self
            .inner
            .lock()
            .ok()
            .and_then(|guard| guard.expected.clone());
        let Some(exp) = expected else {
            self.last_gen_checked.store(gen_now, Ordering::Release);
            return;
        };
        let Ok(raw_sink) = Self::strip_endpoint(&exp.endpoint) else {
            return;
        };
        if let Ok(Some(current)) = linux_devices::read_endpoint(raw_sink) {
            self.check_drift(&exp, current);
        }
        self.last_gen_checked.store(gen_now, Ordering::Release);
    }

    fn check_drift(&self, exp: &EndpointState, current: linux_devices::EndpointReading) {
        if current.muted != exp.muted {
            self.mute_ownership_lost.store(true, Ordering::Release);
            self.ownership_lost.store(true, Ordering::Release);
        } else if (current.ui_volume - exp.volume).abs() > 0.015 {
            self.ownership_lost.store(true, Ordering::Release);
        }
    }
}

impl EndpointBackend for PipeWireMuteBackend {
    fn read(&self, endpoint: &str) -> Result<Option<EndpointState>, String> {
        let raw_sink = Self::strip_endpoint(endpoint)?;
        match linux_devices::read_endpoint(raw_sink) {
            Ok(Some(reading)) => {
                if let Some(exp) = self.inner.lock().ok().and_then(|g| g.expected.clone())
                    && exp.endpoint == endpoint
                {
                    self.check_drift(&exp, reading);
                }
                Ok(Some(EndpointState {
                    endpoint: endpoint.to_owned(),
                    muted: reading.muted,
                    volume: reading.ui_volume,
                }))
            }
            Ok(None) => Ok(None),
            Err(EndpointFault::Unsupported(msg) | EndpointFault::Unavailable(msg) | EndpointFault::Failed(msg)) => {
                Err(msg)
            }
        }
    }

    fn mute(&self, endpoint: &str) -> Result<(), String> {
        let raw_sink = Self::strip_endpoint(endpoint)?;
        linux_devices::write_endpoint(raw_sink, Some(true), None)
            .map_err(|err| format!("{err:?}"))?;
        let reading = linux_devices::read_endpoint(raw_sink)
            .map_err(|err| format!("{err:?}"))?
            .ok_or_else(|| "PipeWire endpoint vanished while muting".to_string())?;
        if let Ok(mut guard) = self.inner.lock() {
            guard.expected = Some(EndpointState {
                endpoint: endpoint.to_owned(),
                muted: reading.muted,
                volume: reading.ui_volume,
            });
        }
        self.last_gen_checked
            .store(linux_devices::controls_generation(), Ordering::Release);
        Ok(())
    }

    fn restore_mute(&self, endpoint: &str, release_only: bool, _: &RestorePermit) -> Result<(), String> {
        let _ = release_only;
        let raw_sink = Self::strip_endpoint(endpoint)?;
        if let Ok(mut guard) = self.inner.lock() {
            guard.expected = None;
        }
        linux_devices::write_endpoint(raw_sink, Some(false), None).map_err(|err| format!("{err:?}"))?;
        self.last_gen_checked
            .store(linux_devices::controls_generation(), Ordering::Release);
        Ok(())
    }

    fn ownership_lost(&self) -> bool {
        self.refresh_ownership();
        self.ownership_lost.load(Ordering::Acquire)
    }

    fn mute_ownership_lost(&self) -> bool {
        self.refresh_ownership();
        self.mute_ownership_lost.load(Ordering::Acquire)
    }
}

pub fn recover(directory: &std::path::Path) -> Result<RecoveryReport, String> {
    let mut journal = Journal::open(directory)?;
    let backend = PipeWireMuteBackend::new();
    journal.recover(&backend, true)
}

pub fn capture_sample_rate() -> Result<u32, String> {
    let (_, rate) = linux_devices::default_sink_and_rate()?;
    Ok(rate)
}

#[cfg(test)]
pub fn current_default_output_id() -> Result<String, String> {
    linux_devices::default_output_id()
}

struct CaptureContext {
    encoder: UnsafeCell<Box<Encoder>>,
    last_callback: UnsafeCell<Option<Instant>>,
    error: Mutex<Option<String>>,
    restart_reason: Mutex<Option<String>>,
    default_changed: Arc<AtomicBool>,
}

// SAFETY: `encoder` and `last_callback` are touched strictly from PipeWire's serialized capture
// loop thread (`on_capture_process` and `on_capture_timer`); `error` and `restart_reason` are
// mutex-protected.
unsafe impl Sync for CaptureContext {}

extern "C" fn samples_trampoline(
    ctx: *mut c_void,
    samples: *const f32,
    len_floats: usize,
    delay_ns: u64,
    discontinuity: bool,
) {
    let now = Instant::now();
    // SAFETY: `ctx` points to live `CaptureContext` owned by `Capture` until `capture_stop` returns.
    let context = unsafe { &*ctx.cast::<CaptureContext>() };
    // SAFETY: PipeWire callback provides valid `samples` slice of `len_floats` floats.
    let slice = unsafe { std::slice::from_raw_parts(samples, len_floats) };
    // SAFETY: Serialized on PipeWire capture loop thread.
    let last = unsafe { &mut *context.last_callback.get() };
    let gap = last.map(|prev| now.saturating_duration_since(prev));
    *last = Some(now);

    let first_sample_at = (delay_ns > 0)
        .then(|| now.checked_sub(Duration::from_nanos(delay_ns)))
        .flatten();
    let stamp = Stamp {
        first_sample_at,
        callback_at: Some(now),
        delivered_at: now,
        source_frame_position: None,
        discontinuity,
    };
    // SAFETY: Serialized on PipeWire capture loop thread.
    let encoder = unsafe { &mut *context.encoder.get() };
    encoder.supply(slice, stamp);
    encoder.observe_work(gap, now.elapsed());
}

extern "C" fn tick_trampoline(ctx: *mut c_void) {
    // SAFETY: `ctx` points to live `CaptureContext` owned by `Capture` until `capture_stop` returns.
    let context = unsafe { &*ctx.cast::<CaptureContext>() };
    // SAFETY: Serialized on PipeWire capture loop thread.
    let encoder = unsafe { &mut *context.encoder.get() };
    encoder.tick(Instant::now());
}

extern "C" fn capture_error_trampoline(
    ctx: *mut c_void,
    message: *const c_char,
    restart_reason: *const c_char,
) {
    // SAFETY: `ctx` points to live `CaptureContext` owned by `Capture` until `capture_stop` returns.
    let context = unsafe { &*ctx.cast::<CaptureContext>() };
    let msg = if message.is_null() {
        "PipeWire capture stopped".to_string()
    } else {
        // SAFETY: Bridge guarantees NUL-terminated error message.
        unsafe { std::ffi::CStr::from_ptr(message) }
            .to_string_lossy()
            .into_owned()
    };
    if let Ok(mut err) = context.error.lock() {
        *err = Some(msg);
    }
    if !restart_reason.is_null() {
        // SAFETY: Bridge guarantees NUL-terminated reason string when non-null.
        let reason = unsafe { std::ffi::CStr::from_ptr(restart_reason) }
            .to_string_lossy()
            .into_owned();
        if let Ok(mut slot) = context.restart_reason.lock() {
            *slot = Some(reason);
        }
        context.default_changed.store(true, Ordering::Release);
    }
    crate::device_notifications::notify();
}

pub(crate) struct PipeWireCaptureStream {
    raw: *mut OinkCaptureOpaque,
    ctx: *mut CaptureContext,
    pub(crate) default_changed: Arc<AtomicBool>,
    invalidated: AtomicBool,
}

// SAFETY: `PipeWireCaptureStream` owns native PipeWire stream and tears down its loop before dropping context.
unsafe impl Send for PipeWireCaptureStream {}

impl PipeWireCaptureStream {
    pub(crate) fn start(
        target_name: &str,
        capture_sink: bool,
        requested_frames: u32,
        encoder: Encoder,
    ) -> Result<Self, String> {
        let c_target = CString::new(target_name).map_err(|_| "invalid PipeWire capture target".to_string())?;
        let encoder_rate = encoder.config().sample_rate;
        let default_changed = Arc::new(AtomicBool::new(false));
        let ctx_ptr = Box::into_raw(Box::new(CaptureContext {
            encoder: UnsafeCell::new(Box::new(encoder)),
            last_callback: UnsafeCell::new(None),
            error: Mutex::new(None),
            restart_reason: Mutex::new(None),
            default_changed: Arc::clone(&default_changed),
        }));

        let mut error = [0 as c_char; 256];
        // SAFETY: Valid C pointers and writable error buffer; on failure `ctx_ptr` is reclaimed below.
        let raw = unsafe {
            oink_linux_audio_capture_start_ex(
                c_target.as_ptr(),
                capture_sink,
                encoder_rate,
                requested_frames,
                samples_trampoline,
                tick_trampoline,
                capture_error_trampoline,
                ctx_ptr.cast(),
                error.as_mut_ptr(),
                error.len(),
            )
        };
        if raw.is_null() {
            // SAFETY: Stream did not start, reclaim `ctx_ptr`.
            drop(unsafe { Box::from_raw(ctx_ptr) });
            return Err(cstr_to_string(&error));
        }

        Ok(Self {
            raw,
            ctx: ctx_ptr,
            default_changed,
            invalidated: AtomicBool::new(false),
        })
    }

    pub(crate) fn error(&self) -> Option<String> {
        if self.ctx.is_null() {
            return None;
        }
        // SAFETY: `ctx` remains live until `stop`/drop.
        unsafe { &*self.ctx }
            .error
            .lock()
            .ok()
            .and_then(|g| g.clone())
    }

    pub(crate) fn restart_reason(&self) -> Option<String> {
        if self.ctx.is_null() {
            return None;
        }
        // SAFETY: `ctx` remains live until `stop`/drop.
        unsafe { &*self.ctx }
            .restart_reason
            .lock()
            .ok()
            .and_then(|g| g.clone())
    }

    pub(crate) fn set_restart_reason_if_empty(&self, reason: &str) {
        if self.ctx.is_null() {
            return;
        }
        // SAFETY: `ctx` remains live until `stop`/drop.
        let context = unsafe { &*self.ctx };
        if let Ok(mut slot) = context.restart_reason.lock()
            && slot.is_none()
        {
            *slot = Some(reason.to_owned());
        }
    }

    pub(crate) fn device_invalidated(&self) -> bool {
        if self.invalidated.load(Ordering::Acquire) {
            return true;
        }
        if !self.raw.is_null() {
            // SAFETY: `raw` remains valid until `stop`.
            if unsafe { oink_linux_audio_capture_check_invalidated(self.raw) } {
                self.invalidated.store(true, Ordering::Release);
                return true;
            }
        }
        false
    }

    pub(crate) fn mark_invalidated(&self) {
        self.invalidated.store(true, Ordering::Release);
    }

    pub(crate) fn stop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: Stops capture loop and destroys stream before tearing down context.
            unsafe { oink_linux_audio_capture_stop(self.raw) };
            self.raw = std::ptr::null_mut();
        }
        if !self.ctx.is_null() {
            // SAFETY: Loop has exited, so no callbacks remain running.
            drop(unsafe { Box::from_raw(self.ctx) });
            self.ctx = std::ptr::null_mut();
        }
    }
}

impl Drop for PipeWireCaptureStream {
    fn drop(&mut self) {
        self.stop();
    }
}

pub struct Capture {
    stream: PipeWireCaptureStream,
    initial_sink_name: String,
    local_controls_changed: Arc<AtomicBool>,
    source_muted: Arc<AtomicBool>,
    lease: Option<Lease<PipeWireMuteBackend>>,
    cleanup_error: Option<String>,
    info: CaptureInfo,
}

impl std::fmt::Debug for Capture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Capture")
            .field("sink", &self.initial_sink_name)
            .field("info", &self.info)
            .finish_non_exhaustive()
    }
}

impl Capture {
    pub fn start_encoded(encoder: Encoder, mute_source: bool, recovery_dir: PathBuf) -> Result<Self, String> {
        let (sink_name, sink_rate) = linux_devices::default_sink_and_rate()?;
        let endpoint_id = linux_devices::encode_id(&sink_name);
        let encoder_rate = encoder.config().sample_rate;

        let lease = if mute_source {
            let journal = Journal::open(&recovery_dir)?;
            let backend = PipeWireMuteBackend::new();
            Some(Lease::start(journal, backend, &endpoint_id)?)
        } else {
            None
        };

        let stream = match PipeWireCaptureStream::start(&sink_name, true, 512, encoder) {
            Ok(stream) => stream,
            Err(err) => {
                drop(lease);
                return Err(err);
            }
        };

        let info = CaptureInfo {
            diagnostics: serde_json::json!({
                "pipewire_target_sink": sink_name,
                "pipewire_sink_rate": sink_rate,
                "mute_source": mute_source,
            }),
            backend: "pipewire_stream_capture_sink".into(),
            sample_rate: encoder_rate,
            physical_output_id: Some(endpoint_id),
            physical_output_sample_rate: Some(sink_rate),
            timestamp_source: "pw_stream_get_time_n".into(),
            ..CaptureInfo::default()
        };

        Ok(Self {
            stream,
            initial_sink_name: sink_name,
            local_controls_changed: Arc::new(AtomicBool::new(false)),
            source_muted: Arc::new(AtomicBool::new(mute_source)),
            lease,
            cleanup_error: None,
            info,
        })
    }

    pub fn info(&self) -> CaptureInfo {
        self.info.clone()
    }

    pub fn source_muted(&self) -> bool {
        if !self.source_muted.load(Ordering::Acquire) {
            return false;
        }
        if self.local_controls_changed() {
            return false;
        }
        true
    }

    pub fn default_output_changed(&self) -> bool {
        if self.stream.default_changed.load(Ordering::Acquire) {
            return true;
        }
        if let Ok((current, _)) = linux_devices::default_sink_and_rate()
            && current != self.initial_sink_name
        {
            self.stream.default_changed.store(true, Ordering::Release);
            self.stream.set_restart_reason_if_empty("default audio output changed");
            return true;
        }
        false
    }

    pub fn local_controls_changed(&self) -> bool {
        if self.local_controls_changed.load(Ordering::Acquire) {
            return true;
        }
        if let Some(lease) = &self.lease
            && lease.backend.ownership_lost()
        {
            self.local_controls_changed.store(true, Ordering::Release);
            self.source_muted.store(false, Ordering::Release);
            return true;
        }
        false
    }

    pub fn restart_reason(&self) -> Option<String> {
        self.stream.restart_reason()
    }

    pub fn error(&self) -> Option<String> {
        self.stream.error()
    }

    pub fn finish(&mut self) -> Option<String> {
        self.stream.stop();
        if let Some(mut lease) = self.lease.take() {
            self.source_muted.store(false, Ordering::Release);
            if let Err(err) = lease.finish() {
                self.cleanup_error = Some(err);
            }
        }
        self.cleanup_error.clone()
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::channel;

    #[test]
    fn pipewire_devices_and_streams_smoke_when_daemon_available() {
        let Ok(default_id) = current_default_output_id() else {
            return;
        };
        assert!(default_id.starts_with(linux_devices::ID_PREFIX));

        let outputs = linux_devices::outputs().expect("enumerate PipeWire outputs");
        assert!(!outputs.is_empty());
        assert!(outputs.iter().all(|d| d.id.starts_with(linux_devices::ID_PREFIX)));
        assert!(outputs.iter().any(|d| d.id == default_id && d.is_default));
        assert!(capture_sample_rate().is_ok_and(|rate| rate >= 8_000));

        let temp = tempfile::tempdir().expect("temp dir");
        let (encoder, _encoded) = channel(crate::dsp::Config::music_opus(), 100, false).expect("encoder");
        let mut capture = Capture::start_encoded(encoder, false, temp.path().to_path_buf())
            .expect("start PipeWire monitor capture");
        assert_eq!(capture.info().backend, "pipewire_stream_capture_sink");
        assert!(!capture.source_muted());

        let sink = crate::sink::Sink::start(&default_id).expect("start PipeWire sink playback");
        assert_eq!(sink.info().sample_rate, 48_000);

        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(capture.error(), None);
        assert_eq!(sink.error(), None);
        assert_eq!(capture.finish(), None);
        drop(sink);
    }
}
