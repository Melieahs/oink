//! Linux (Wayland) `InputBackend` using `xdg-desktop-portal` (`InputCapture` + `RemoteDesktop`) + `libei` (`reis`).

mod activation;
mod barriers;
mod capture;
mod feel;
mod inject;
pub(crate) mod keymap;
mod portal_clipboard;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use oink_foundation::Point;
use oink_foundation::input::{
    CaptureMode, FeelProfile, InjectEvent, InputPermissions, PermissionState,
};

use self::capture::{CaptureCommand, CaptureHandle};
use self::inject::Injector;
use crate::capture_loop::CaptureLoop;
use crate::{EventHandler, InputBackend, InputError};

pub(crate) const PORTAL_CALL_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) fn portal_start_timeout(has_restore_token: bool) -> Duration {
    Duration::from_secs(if has_restore_token { 30 } else { 60 })
}

pub(crate) async fn portal_call<T, E: std::fmt::Display>(
    timeout: Duration,
    op: &str,
    fut: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, String> {
    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| format!("{op} timed out"))?
        .map_err(|e| format!("{op} failed: {e}"))
}

pub(crate) async fn portal_session_connection() -> Result<ashpd::zbus::Connection, String> {
    portal_call(PORTAL_CALL_TIMEOUT, "D-Bus session connection", ashpd::zbus::Connection::session())
        .await
}

#[derive(Debug)]
pub(crate) struct ReconnectBackoff {
    attempt: u32,
    in_flight: bool,
    retry_at: Option<tokio::time::Instant>,
}

impl ReconnectBackoff {
    const INITIAL_DELAY: Duration = Duration::from_secs(1);
    const MAX_DELAY: Duration = Duration::from_secs(15);

    pub(crate) fn new() -> Self {
        Self {
            attempt: 0,
            in_flight: false,
            retry_at: None,
        }
    }

    pub(crate) fn begin_attempt(&mut self) -> bool {
        if self.in_flight {
            return false;
        }
        self.in_flight = true;
        self.retry_at = None;
        true
    }

    pub(crate) fn mark_connected(&mut self) {
        self.attempt = 0;
        self.in_flight = false;
        self.retry_at = None;
    }

    pub(crate) fn schedule_after_failure(&mut self, now: tokio::time::Instant) -> Duration {
        let shift = self.attempt.min(4);
        let delay = Self::INITIAL_DELAY
            .saturating_mul(1u32 << shift)
            .min(Self::MAX_DELAY);
        self.attempt = self.attempt.saturating_add(1);
        self.in_flight = false;
        self.retry_at = Some(now + delay);
        delay
    }

    pub(crate) fn schedule_immediate_reconnect(&mut self, now: tokio::time::Instant) {
        self.attempt = 0;
        self.in_flight = false;
        self.retry_at = Some(now + Self::INITIAL_DELAY);
    }

    pub(crate) fn deadline(&self) -> Option<tokio::time::Instant> {
        (!self.in_flight).then_some(self.retry_at).flatten()
    }
}

pub(crate) fn backend() -> Result<Box<dyn InputBackend>, InputError> {
    Ok(Box::new(LinuxBackend::new()))
}

#[derive(Debug)]
pub(crate) struct SharedState {
    capture_active: AtomicBool,
    mode: Mutex<CaptureMode>,
    cursor: Mutex<Point>,
}

impl SharedState {
    fn new() -> Self {
        Self {
            capture_active: AtomicBool::new(false),
            mode: Mutex::new(CaptureMode::Local),
            cursor: Mutex::new(Point::new(0.0, 0.0)),
        }
    }

    pub(crate) fn set_capture_active(&self, active: bool) {
        self.capture_active.store(active, Ordering::Release);
    }

    pub(crate) fn set_cursor(&self, p: Point) {
        *self.cursor.lock().unwrap_or_else(|e| e.into_inner()) = p;
    }

    pub(crate) fn cursor(&self) -> Point {
        *self.cursor.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set_mode(&self, mode: CaptureMode) {
        *self.mode.lock().unwrap_or_else(|e| e.into_inner()) = mode;
    }
}

#[derive(Debug)]
struct LinuxBackend {
    shared: Arc<SharedState>,
    capture: Mutex<Option<CaptureHandle>>,
    injector: Injector,
}

impl LinuxBackend {
    fn new() -> Self {
        let shared = Arc::new(SharedState::new());
        let injector = Injector::new(Arc::clone(&shared));
        Self {
            shared,
            capture: Mutex::new(None),
            injector,
        }
    }
}

impl Drop for LinuxBackend {
    fn drop(&mut self) {
        if let Some(handle) = self.capture.lock().unwrap_or_else(|e| e.into_inner()).take() {
            handle.stop();
        }
        self.injector.stop_session();
    }
}

impl InputBackend for LinuxBackend {
    fn start_injection_session(&self) -> Result<(), InputError> {
        self.injector.start_session()
    }

    fn stop_injection_session(&self) {
        self.injector.stop_session();
    }

    fn injection_available(&self) -> Option<bool> {
        self.injector.availability()
    }

    fn start(&self, handler: EventHandler) -> Result<(), InputError> {
        let mut slot = self
            .capture
            .lock()
            .map_err(|_| InputError::Platform("capture lock poisoned".into()))?;
        if let Some(old) = slot.take() {
            old.stop();
        }
        *slot = Some(capture::start_with_handler(handler, Arc::clone(&self.shared))?);
        Ok(())
    }

    fn start_loop(&self, owner: Box<dyn CaptureLoop>) -> Result<(), InputError> {
        let mut slot = self
            .capture
            .lock()
            .map_err(|_| InputError::Platform("capture lock poisoned".into()))?;
        if slot.is_some() {
            return Err(InputError::Platform("capture already started".into()));
        }
        *slot = Some(capture::start_with_loop(owner, Arc::clone(&self.shared))?);
        Ok(())
    }

    fn stop(&self) {
        let handle = self
            .capture
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(h) = handle {
            h.stop();
        }
        self.shared.set_capture_active(false);
        self.shared.set_mode(CaptureMode::Local);
    }

    fn capture_active(&self) -> Option<bool> {
        Some(self.shared.capture_active.load(Ordering::Acquire))
    }

    fn set_mode(&self, mode: CaptureMode) -> Result<(), InputError> {
        self.shared.set_mode(mode);
        let guard = self
            .capture
            .lock()
            .map_err(|_| InputError::Platform("capture lock poisoned".into()))?;
        let handle = guard.as_ref().ok_or(InputError::NotStarted)?;
        handle.send(CaptureCommand::SetMode(mode))
    }

    fn restore_local(&self, at: Point) -> Result<(), InputError> {
        self.shared.set_cursor(at);
        self.shared.set_mode(CaptureMode::Local);
        let guard = self
            .capture
            .lock()
            .map_err(|_| InputError::Platform("capture lock poisoned".into()))?;
        let handle = guard.as_ref().ok_or(InputError::NotStarted)?;
        handle.send(CaptureCommand::RestoreLocal(at))
    }

    fn inject(&self, event: &InjectEvent) -> Result<(), InputError> {
        self.injector.inject(event)
    }

    fn cursor_position(&self) -> Result<Point, InputError> {
        Ok(self.shared.cursor())
    }

    fn feel_profile(&self) -> FeelProfile {
        feel::read_feel_profile()
    }

    fn permissions(&self) -> InputPermissions {
        InputPermissions {
            accessibility: PermissionState::NotApplicable,
            input_monitoring: PermissionState::NotApplicable,
            secure_input_active: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_backoff_grows_capped_and_resets_on_connect() {
        let t0 = tokio::time::Instant::now();
        let mut backoff = ReconnectBackoff::new();
        assert!(backoff.begin_attempt());
        assert!(!backoff.begin_attempt());
        assert_eq!(backoff.deadline(), None);

        assert_eq!(backoff.schedule_after_failure(t0), Duration::from_secs(1));
        assert_eq!(backoff.deadline(), Some(t0 + Duration::from_secs(1)));

        assert!(backoff.begin_attempt());
        assert_eq!(backoff.schedule_after_failure(t0), Duration::from_secs(2));
        assert!(backoff.begin_attempt());
        assert_eq!(backoff.schedule_after_failure(t0), Duration::from_secs(4));
        assert!(backoff.begin_attempt());
        assert_eq!(backoff.schedule_after_failure(t0), Duration::from_secs(8));
        assert!(backoff.begin_attempt());
        assert_eq!(backoff.schedule_after_failure(t0), Duration::from_secs(15));
        assert!(backoff.begin_attempt());
        assert_eq!(backoff.schedule_after_failure(t0), Duration::from_secs(15));

        backoff.mark_connected();
        assert_eq!(backoff.deadline(), None);
        backoff.schedule_immediate_reconnect(t0);
        assert_eq!(backoff.deadline(), Some(t0 + Duration::from_secs(1)));
    }
}
