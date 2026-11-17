//! Notification-invalidated PipeWire sink metadata and endpoint control access.
use crate::OutputDevice;
use std::{
    ffi::{CStr, CString, c_char},
    sync::{Arc, Mutex, OnceLock},
};

pub(crate) const ID_PREFIX: &str = "pipewire:";
const MAX_SINKS: usize = 128;

#[repr(C)]
#[derive(Clone, Copy)]
struct OinkSinkInfo {
    name: [c_char; 256],
    description: [c_char; 256],
    sample_rate: u32,
    is_default: bool,
    muted: bool,
    linear_volume: f32,
    has_controls: bool,
}

impl Default for OinkSinkInfo {
    fn default() -> Self {
        Self {
            name: [0; 256],
            description: [0; 256],
            sample_rate: 48_000,
            is_default: false,
            muted: false,
            linear_volume: 1.0,
            has_controls: false,
        }
    }
}

unsafe extern "C" {
    fn oink_linux_audio_set_device_wake(wake: extern "C" fn());
    fn oink_linux_audio_set_controls_wake(wake: extern "C" fn());
    fn oink_linux_audio_devices_generation() -> u64;
    fn oink_linux_audio_service_generation() -> u64;
    fn oink_linux_audio_controls_generation() -> u64;
    fn oink_linux_audio_devices_invalidate();
    fn oink_linux_audio_ensure_registry(error: *mut c_char, error_cap: usize) -> i32;
    fn oink_linux_audio_list_sinks(
        out: *mut OinkSinkInfo,
        capacity: usize,
        count_out: *mut usize,
        error: *mut c_char,
        error_cap: usize,
    ) -> i32;
    fn oink_linux_audio_default_sink(
        name_out: *mut c_char,
        name_cap: usize,
        rate_out: *mut u32,
        error: *mut c_char,
        error_cap: usize,
    ) -> i32;
    fn oink_linux_audio_read_endpoint(
        sink_name: *const c_char,
        muted_out: *mut bool,
        linear_volume_out: *mut f32,
        present_out: *mut bool,
        error: *mut c_char,
        error_cap: usize,
    ) -> i32;
    fn oink_linux_audio_write_endpoint(
        sink_name: *const c_char,
        set_mute: bool,
        muted: bool,
        set_volume: bool,
        linear_volume: f32,
        error: *mut c_char,
        error_cap: usize,
    ) -> i32;
}

static DEVICE_INIT: OnceLock<()> = OnceLock::new();
static VOLUME_WAKE: OnceLock<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>> = OnceLock::new();

extern "C" fn device_wake() {
    crate::device_notifications::notify();
}

extern "C" fn controls_wake() {
    if let Some(slot) = VOLUME_WAKE.get()
        && let Ok(guard) = slot.lock()
        && let Some(wake) = guard.as_ref()
    {
        wake();
    }
    crate::device_notifications::notify();
}

pub(crate) fn cstr_to_string(buf: &[c_char]) -> String {
    // SAFETY: Caller provides NUL-terminated fixed C array.
    unsafe { CStr::from_ptr(buf.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

pub(crate) fn start_notifications() {
    DEVICE_INIT.get_or_init(|| {
        // SAFETY: Static extern "C" function pointers remain valid for process lifetime.
        unsafe {
            oink_linux_audio_set_device_wake(device_wake);
            oink_linux_audio_set_controls_wake(controls_wake);
        }
        let mut error = [0 as c_char; 256];
        // SAFETY: `error` is writable with matching length.
        if unsafe { oink_linux_audio_ensure_registry(error.as_mut_ptr(), error.len()) } != 0 {
            let msg = cstr_to_string(&error);
            tracing::warn!(error = %msg, "PipeWire device notification watcher failed to start");
        }
    });
}

pub(crate) fn set_volume_wake(wake: Option<Arc<dyn Fn() + Send + Sync>>) {
    start_notifications();
    let slot = VOLUME_WAKE.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = slot.lock() {
        *guard = wake;
    }
}

pub fn generation() -> u64 {
    start_notifications();
    // SAFETY: Pure atomic read in native bridge.
    unsafe { oink_linux_audio_devices_generation() }
}

pub fn service_generation() -> u64 {
    start_notifications();
    // SAFETY: Pure atomic read in native bridge.
    unsafe { oink_linux_audio_service_generation() }
}

pub fn controls_generation() -> u64 {
    start_notifications();
    // SAFETY: Pure atomic read in native bridge.
    unsafe { oink_linux_audio_controls_generation() }
}

pub fn invalidate() {
    // SAFETY: Pure atomic increment in native bridge.
    unsafe { oink_linux_audio_devices_invalidate() };
}

pub(crate) fn strip_id(id: &str) -> Option<&str> {
    id.strip_prefix(ID_PREFIX).filter(|raw| !raw.is_empty())
}

pub(crate) fn encode_id(raw_name: &str) -> String {
    format!("{ID_PREFIX}{raw_name}")
}

pub(crate) fn linear_to_ui(linear: f32) -> f32 {
    if !linear.is_finite() {
        return 0.0;
    }
    linear.clamp(0.0, 1.0).cbrt()
}

pub(crate) fn ui_to_percent(ui: f32) -> u8 {
    (ui.clamp(0.0, 1.0) * 100.0).round() as u8
}

pub(crate) fn percent_to_linear(percent: u8) -> f32 {
    let scalar = (percent.min(100) as f32) / 100.0;
    scalar * scalar * scalar
}

pub fn outputs() -> Result<Vec<OutputDevice>, String> {
    start_notifications();
    let mut buf = [OinkSinkInfo::default(); MAX_SINKS];
    let mut count = 0usize;
    let mut error = [0 as c_char; 256];
    // SAFETY: `buf`, `count`, and `error` are writable with explicit capacities.
    let rc = unsafe { oink_linux_audio_list_sinks(buf.as_mut_ptr(), buf.len(), &mut count, error.as_mut_ptr(), error.len()) };
    if rc != 0 {
        return Err(cstr_to_string(&error));
    }
    let valid = count.min(buf.len());
    let mut devices = Vec::with_capacity(valid);
    for entry in &buf[..valid] {
        let raw_name = cstr_to_string(&entry.name);
        if raw_name.is_empty() {
            continue;
        }
        let desc = cstr_to_string(&entry.description);
        devices.push(OutputDevice {
            id: encode_id(&raw_name),
            name: if desc.is_empty() { raw_name } else { desc },
            is_default: entry.is_default,
        });
    }
    devices.sort_by(|a, b| {
        b.is_default
            .cmp(&a.is_default)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(devices)
}

pub fn default_sink_and_rate() -> Result<(String, u32), String> {
    start_notifications();
    let mut name = [0 as c_char; 256];
    let mut rate = 0u32;
    let mut error = [0 as c_char; 256];
    // SAFETY: All output buffers are valid writable allocations matching capacities.
    let rc = unsafe {
        oink_linux_audio_default_sink(
            name.as_mut_ptr(),
            name.len(),
            &mut rate,
            error.as_mut_ptr(),
            error.len(),
        )
    };
    if rc != 0 {
        return Err(cstr_to_string(&error));
    }
    Ok((cstr_to_string(&name), if rate == 0 { 48_000 } else { rate }))
}

pub fn default_output_id() -> Result<String, String> {
    let (name, _) = default_sink_and_rate()?;
    Ok(encode_id(&name))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct EndpointReading {
    pub muted: bool,
    pub ui_volume: f32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum EndpointFault {
    Unsupported(String),
    Unavailable(String),
    Failed(String),
}

pub(crate) fn read_endpoint(sink_name: &str) -> Result<Option<EndpointReading>, EndpointFault> {
    start_notifications();
    let Ok(c_name) = CString::new(sink_name) else {
        return Err(EndpointFault::Unavailable("invalid sink identifier".into()));
    };
    let mut muted = false;
    let mut linear = 1.0f32;
    let mut present = false;
    let mut error = [0 as c_char; 256];
    // SAFETY: NUL-terminated `c_name` and writable output pointers.
    let rc = unsafe {
        oink_linux_audio_read_endpoint(
            c_name.as_ptr(),
            &mut muted,
            &mut linear,
            &mut present,
            error.as_mut_ptr(),
            error.len(),
        )
    };
    if rc == -2 {
        return Err(EndpointFault::Unsupported(cstr_to_string(&error)));
    }
    if rc != 0 {
        return Err(EndpointFault::Failed(cstr_to_string(&error)));
    }
    if !present {
        return Ok(None);
    }
    Ok(Some(EndpointReading {
        muted,
        ui_volume: linear_to_ui(linear),
    }))
}

pub(crate) fn write_endpoint(
    sink_name: &str,
    set_mute: Option<bool>,
    set_percent: Option<u8>,
) -> Result<(), EndpointFault> {
    start_notifications();
    let Ok(c_name) = CString::new(sink_name) else {
        return Err(EndpointFault::Unavailable("invalid sink identifier".into()));
    };
    let mut error = [0 as c_char; 256];
    let linear = set_percent.map_or(0.0, percent_to_linear);
    // SAFETY: NUL-terminated `c_name` and writable `error` buffer.
    let rc = unsafe {
        oink_linux_audio_write_endpoint(
            c_name.as_ptr(),
            set_mute.is_some(),
            set_mute.unwrap_or(false),
            set_percent.is_some(),
            linear,
            error.as_mut_ptr(),
            error.len(),
        )
    };
    if rc == -2 {
        return Err(EndpointFault::Unavailable(cstr_to_string(&error)));
    }
    if rc != 0 {
        return Err(EndpointFault::Failed(cstr_to_string(&error)));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cubic_volume_round_trips_percentages() {
        for pct in [0u8, 1, 15, 40, 50, 75, 95, 100] {
            let lin = percent_to_linear(pct);
            let round_trip = ui_to_percent(linear_to_ui(lin));
            assert_eq!(round_trip, pct, "failed for pct={pct} (lin={lin})");
        }
        assert_eq!(ui_to_percent(linear_to_ui(0.857367)), 95);
    }

    #[test]
    fn id_prefix_parse_and_encode_rejects_foreign_or_empty() {
        assert_eq!(encode_id("alsa_output.test"), "pipewire:alsa_output.test");
        assert_eq!(strip_id("pipewire:alsa_output.test"), Some("alsa_output.test"));
        assert_eq!(strip_id("pipewire:"), None);
        assert_eq!(strip_id("wasapi:123"), None);
    }
}
