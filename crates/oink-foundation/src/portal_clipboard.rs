//! Process-local bridge between the XDG portal session owned by the input backend
//! and the clipboard backend.
//!
//! GNOME (Mutter) does not expose `ext-data-control-v1` or `wlr-data-control`; its
//! clipboard is reachable only through `org.freedesktop.portal.Clipboard`, which is
//! attached to a `RemoteDesktop` / `InputCapture` portal session. The input backend
//! owns that session (and the consent dialog it carries), so it registers this
//! bridge here and the clipboard backend consumes it when the compositor offers no
//! privileged clipboard protocol.
//!
//! The registry only carries plain Rust types so neither crate has to depend on the
//! other.

use std::any::Any;
use std::fmt::Debug;
use std::io;
use std::sync::{Arc, OnceLock, RwLock};

/// Serves the bytes of one advertised MIME type when the compositor asks for it.
pub type PortalClipboardProvider = Arc<dyn Fn(&str) -> io::Result<Vec<u8>> + Send + Sync>;
/// Returns `Err(())` once the publication is no longer current (it was superseded).
pub type PortalClipboardGuard = Arc<dyn Fn() -> Result<(), ()> + Send + Sync>;
/// Notification callback; runs on a background thread and must not block.
pub type PortalClipboardHandler = Arc<dyn Fn() + Send + Sync>;

/// The clipboard side of a portal session that has been granted clipboard access.
pub trait PortalClipboardBridge: Send + Sync + Debug {
    /// Selection counter: bumps on every observed selection change and on our own
    /// publication. Returns 0 while the session has no usable clipboard yet.
    fn change_count(&self) -> u64;
    /// MIME types of the current selection.
    fn mimes(&self) -> Vec<String>;
    /// Read one representation of the current selection. `expected_count` must match
    /// [`Self::change_count`], otherwise the bridge fails without reading.
    fn read_mime(&self, expected_count: u64, mime: &str, max_bytes: usize) -> io::Result<Vec<u8>>;
    /// Advertise our own selection. The provider is called later, on demand, for
    /// each MIME type the compositor requests. Returns the new change count.
    fn publish(
        &self,
        mimes: Vec<String>,
        provider: PortalClipboardProvider,
        guard: PortalClipboardGuard,
        lease: Option<Arc<dyn Any + Send + Sync>>,
    ) -> Result<u64, String>;
    /// Register a callback invoked whenever the selection changes.
    fn watch(&self, handler: PortalClipboardHandler);
    /// Register a callback invoked when the underlying portal session ends.
    fn on_closed(&self, handler: PortalClipboardHandler);
}

static REGISTRY: OnceLock<RwLock<Option<Arc<dyn PortalClipboardBridge>>>> = OnceLock::new();

fn registry() -> &'static RwLock<Option<Arc<dyn PortalClipboardBridge>>> {
    REGISTRY.get_or_init(|| RwLock::new(None))
}

/// Register the bridge of the live portal session; replaces any previous one.
pub fn install_portal_clipboard(bridge: Arc<dyn PortalClipboardBridge>) {
    *registry().write().unwrap_or_else(|e| e.into_inner()) = Some(bridge);
}

/// Remove the bridge only if it is still the registered instance.
pub fn uninstall_portal_clipboard(bridge: &Arc<dyn PortalClipboardBridge>) {
    let mut guard = registry().write().unwrap_or_else(|e| e.into_inner());
    if guard.as_ref().is_some_and(|current| Arc::ptr_eq(current, bridge)) {
        *guard = None;
    }
}

/// The bridge registered by the current portal session, if any.
pub fn portal_clipboard() -> Option<Arc<dyn PortalClipboardBridge>> {
    registry().read().unwrap_or_else(|e| e.into_inner()).clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct Fake(u64);

    impl PortalClipboardBridge for Fake {
        fn change_count(&self) -> u64 {
            self.0
        }
        fn mimes(&self) -> Vec<String> {
            Vec::new()
        }
        fn read_mime(&self, _: u64, _: &str, _: usize) -> io::Result<Vec<u8>> {
            Ok(Vec::new())
        }
        fn publish(
            &self,
            _: Vec<String>,
            _: PortalClipboardProvider,
            _: PortalClipboardGuard,
            _: Option<Arc<dyn Any + Send + Sync>>,
        ) -> Result<u64, String> {
            Ok(self.0)
        }
        fn watch(&self, _: PortalClipboardHandler) {}
        fn on_closed(&self, _: PortalClipboardHandler) {}
    }

    #[test]
    fn install_replace_and_uninstall_only_current() {
        let first: Arc<dyn PortalClipboardBridge> = Arc::new(Fake(1));
        let second: Arc<dyn PortalClipboardBridge> = Arc::new(Fake(2));
        install_portal_clipboard(Arc::clone(&first));
        assert_eq!(portal_clipboard().map(|b| b.change_count()), Some(1));

        install_portal_clipboard(Arc::clone(&second));
        assert_eq!(portal_clipboard().map(|b| b.change_count()), Some(2));

        // A stale bridge must not clear the replacement.
        uninstall_portal_clipboard(&first);
        assert_eq!(portal_clipboard().map(|b| b.change_count()), Some(2));

        uninstall_portal_clipboard(&second);
        assert!(portal_clipboard().is_none());
    }
}
