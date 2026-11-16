//! Linux (Wayland) `InputBackend` using `xdg-desktop-portal` (`InputCapture` + `RemoteDesktop`) + `libei` (`reis`).

mod activation;
mod barriers;
mod capture;
mod feel;
mod inject;
pub(crate) mod keymap;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use oink_foundation::Point;
use oink_foundation::input::{
    CaptureMode, FeelProfile, InjectEvent, InputPermissions, PermissionState,
};

use self::capture::{CaptureCommand, CaptureHandle};
use self::inject::Injector;
use crate::capture_loop::CaptureLoop;
use crate::{EventHandler, InputBackend, InputError};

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
