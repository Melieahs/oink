//! Clipboard transport backed by `org.freedesktop.portal.Clipboard` attached to the
//! RemoteDesktop portal session owned by `oink-input` (GNOME/Mutter).
//!
//! The portal session itself lives in `oink-input`; this module observes the bridge it
//! registers in `oink_foundation::portal_clipboard` and exposes the same transport
//! surface as the `ext_data_control` client.

use std::any::Any;
use std::collections::HashMap;
use std::io;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use oink_foundation::portal_clipboard::{
    self, PortalClipboardBridge, PortalClipboardGuard, PortalClipboardHandler, PortalClipboardProvider,
};

use super::formats::{MimeProvider, WaylandPayload};
use super::transport::Transport;
use super::wayland::{
    SelectionMeta, SharedState, drain_pipe, make_pipe, set_nonblocking, spawn_notifier, wake,
};
use crate::content::ReaderGuard;
use crate::model::Unavailable;
use crate::ClipboardError;

const BRIDGE_POLL: Duration = Duration::from_millis(100);
const PUBLISH_TIMEOUT: Duration = Duration::from_secs(30);

enum Command {
    Publish {
        payload: WaylandPayload,
        guard: ReaderGuard,
        reply: mpsc::Sender<Result<u64, ClipboardError>>,
    },
    Shutdown,
}

#[derive(Clone)]
struct Bound {
    bridge: Arc<dyn PortalClipboardBridge>,
    last_bridge_count: u64,
}

pub(super) struct PortalClient {
    shared: Arc<SharedState>,
    bound: Arc<Mutex<Option<Bound>>>,
    cmd_tx: mpsc::Sender<Command>,
    wake_tx: OwnedFd,
    join: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl std::fmt::Debug for PortalClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PortalClient")
            .field("count", &self.shared.count.load(Ordering::Acquire))
            .field("bound", &self.bound.lock().unwrap_or_else(|e| e.into_inner()).is_some())
            .finish_non_exhaustive()
    }
}

impl Drop for PortalClient {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(Command::Shutdown);
        wake(&self.wake_tx);
        if let Some(join) = self.join.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = join.join();
        }
    }
}

impl PortalClient {
    pub(super) fn start() -> Result<Self, ClipboardError> {
        let mut boot_seed = [0u8; 16];
        let _ = getrandom::fill(&mut boot_seed);

        let shared = Arc::new(SharedState {
            count: AtomicU64::new(1),
            watch_paused: AtomicBool::new(false),
            handlers: Mutex::new(Vec::new()),
            selection: Mutex::new(SelectionMeta {
                count: 1,
                ..SelectionMeta::default()
            }),
            boot_seed,
        });
        let bound: Arc<Mutex<Option<Bound>>> = Arc::new(Mutex::new(None));

        let (wake_rx, wake_tx) = make_pipe().map_err(|e| ClipboardError::Platform(format!("pipe2: {e}")))?;
        set_nonblocking(wake_rx.as_fd()).map_err(|e| ClipboardError::Platform(format!("O_NONBLOCK: {e}")))?;
        set_nonblocking(wake_tx.as_fd()).map_err(|e| ClipboardError::Platform(format!("O_NONBLOCK: {e}")))?;
        let handler_wake = wake_tx
            .as_fd()
            .try_clone_to_owned()
            .map_err(|e| ClipboardError::Platform(format!("dup wake fd: {e}")))?;

        let (notify_tx, notify_rx) = mpsc::channel::<()>();
        spawn_notifier(Arc::clone(&shared), notify_rx)?;

        let (cmd_tx, cmd_rx) = mpsc::channel::<Command>();
        let worker_shared = Arc::clone(&shared);
        let worker_bound = Arc::clone(&bound);
        let join = std::thread::Builder::new()
            .name("oink-clipboard-portal".into())
            .spawn(move || run_loop(worker_shared, worker_bound, cmd_rx, wake_rx, handler_wake, notify_tx))
            .map_err(|e| ClipboardError::Platform(format!("spawn portal clipboard thread: {e}")))?;

        Ok(Self {
            shared,
            bound,
            cmd_tx,
            wake_tx,
            join: Mutex::new(Some(join)),
        })
    }
}

impl Transport for PortalClient {
    fn shared(&self) -> &Arc<SharedState> {
        &self.shared
    }

    fn change_count(&self) -> u64 {
        self.shared.count.load(Ordering::Acquire)
    }

    fn current_meta(&self) -> (u64, Vec<String>) {
        let sel = self.shared.selection.lock().unwrap_or_else(|e| e.into_inner());
        (sel.count, sel.mimes.clone())
    }

    fn read_mime(&self, expected_count: u64, mime: &str, max_bytes: usize) -> io::Result<Arc<Vec<u8>>> {
        {
            let sel = self.shared.selection.lock().unwrap_or_else(|e| e.into_inner());
            if sel.count != expected_count {
                return Err(crate::content::unavailable(Unavailable::Superseded));
            }
            if let Some(cached) = sel.cache.get(mime) {
                return Ok(Arc::clone(cached));
            }
            if !sel.mimes.iter().any(|m| m == mime) {
                return Err(crate::content::unavailable(Unavailable::NoSuchItem));
            }
        }
        let (bridge, bridge_count) = {
            let bound = self.bound.lock().unwrap_or_else(|e| e.into_inner());
            let Some(bound) = bound.as_ref() else {
                return Err(crate::content::unavailable(Unavailable::NoProgress));
            };
            if bound.last_bridge_count != bound.bridge.change_count() {
                return Err(crate::content::unavailable(Unavailable::Superseded));
            }
            (Arc::clone(&bound.bridge), bound.last_bridge_count)
        };

        let bytes = bridge.read_mime(bridge_count, mime, max_bytes)?;
        let arc = Arc::new(bytes);

        let mut sel = self.shared.selection.lock().unwrap_or_else(|e| e.into_inner());
        if sel.count != expected_count {
            return Err(crate::content::unavailable(Unavailable::Superseded));
        }
        sel.cache.insert(mime.to_owned(), Arc::clone(&arc));
        Ok(arc)
    }

    fn publish(&self, payload: WaylandPayload, guard: ReaderGuard) -> Result<u64, ClipboardError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.cmd_tx
            .send(Command::Publish {
                payload,
                guard,
                reply: reply_tx,
            })
            .map_err(|_| ClipboardError::Platform("portal clipboard worker stopped".into()))?;
        wake(&self.wake_tx);
        reply_rx
            .recv_timeout(PUBLISH_TIMEOUT)
            .map_err(|_| ClipboardError::Platform("portal clipboard publish timed out".into()))?
    }
}

fn run_loop(
    shared: Arc<SharedState>,
    bound_slot: Arc<Mutex<Option<Bound>>>,
    cmd_rx: mpsc::Receiver<Command>,
    wake_rx: OwnedFd,
    handler_wake: OwnedFd,
    notify_tx: mpsc::Sender<()>,
) {
    let waker: PortalClipboardHandler = Arc::new(move || wake(&handler_wake));
    let mut ever_bound = false;

    loop {
        // Reconcile with the bridge registered by the input backend.
        let current = portal_clipboard::portal_clipboard();
        let needs_rebind = {
            let bound = bound_slot.lock().unwrap_or_else(|e| e.into_inner());
            match (&current, bound.as_ref()) {
                (Some(new), Some(b)) => !Arc::ptr_eq(new, &b.bridge),
                (Some(_), None) => true,
                (None, Some(_)) => true,
                (None, None) => false,
            }
        };
        if needs_rebind {
            match current {
                Some(new) => {
                    new.watch(Arc::clone(&waker));
                    new.on_closed(Arc::clone(&waker));
                    let bridge_count = new.change_count();
                    let mimes = new.mimes();
                    let rebound = ever_bound;
                    {
                        let mut sel = shared.selection.lock().unwrap_or_else(|e| e.into_inner());
                        sel.mimes = mimes;
                        sel.cache.clear();
                        if rebound {
                            let count = shared.count.fetch_add(1, Ordering::AcqRel) + 1;
                            sel.count = count;
                        } else {
                            sel.count = shared.count.load(Ordering::Acquire);
                        }
                    }
                    *bound_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(Bound {
                        bridge: new,
                        last_bridge_count: bridge_count,
                    });
                    if rebound && !shared.watch_paused.load(Ordering::Acquire) {
                        let _ = notify_tx.send(());
                    }
                    ever_bound = true;
                }
                None => {
                    *bound_slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
                }
            }
        }

        // Pick up selection changes reported by the bound bridge.
        let change = {
            let mut bound_guard = bound_slot.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(bound) = bound_guard.as_mut() {
                let bridge_count = bound.bridge.change_count();
                let mimes = bound.bridge.mimes();
                let mimes_changed = {
                    let sel = shared.selection.lock().unwrap_or_else(|e| e.into_inner());
                    sel.mimes != mimes
                };
                if bridge_count != bound.last_bridge_count || mimes_changed {
                    bound.last_bridge_count = bridge_count;
                    Some(mimes)
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(mimes) = change {
            {
                let mut sel = shared.selection.lock().unwrap_or_else(|e| e.into_inner());
                let count = shared.count.fetch_add(1, Ordering::AcqRel) + 1;
                sel.count = count;
                sel.mimes = mimes;
                sel.cache.clear();
            }
            if !shared.watch_paused.load(Ordering::Acquire) {
                let _ = notify_tx.send(());
            }
        }

        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                Command::Shutdown => return,
                Command::Publish { payload, guard, reply } => {
                    let result = handle_publish(&shared, &bound_slot, payload, guard);
                    let _ = reply.send(result);
                }
            }
        }

        let mut pfd = libc::pollfd {
            fd: wake_rx.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: pfd points to a valid single pollfd on the stack.
        let rc = unsafe { libc::poll(&mut pfd, 1, BRIDGE_POLL.as_millis() as i32) };
        if rc > 0 {
            drain_pipe(wake_rx.as_fd());
        }
    }
}

fn handle_publish(
    shared: &Arc<SharedState>,
    bound_slot: &Arc<Mutex<Option<Bound>>>,
    payload: WaylandPayload,
    guard: ReaderGuard,
) -> Result<u64, ClipboardError> {
    if guard().is_err() {
        return Err(ClipboardError::Busy);
    }
    let bound = bound_slot
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .ok_or_else(|| ClipboardError::Platform("clipboard portal session is not ready".into()))?;

    let mut names = Vec::with_capacity(payload.mimes.len());
    let mut map: HashMap<String, MimeProvider> = HashMap::with_capacity(payload.mimes.len());
    for (mime, provider) in payload.mimes {
        names.push(mime.clone());
        map.insert(mime, provider);
    }
    let provider_map = Arc::new(map);
    let provider: PortalClipboardProvider = {
        let map = Arc::clone(&provider_map);
        Arc::new(move |mime: &str| match map.get(mime) {
            Some(MimeProvider::Static(bytes)) => Ok(bytes.as_ref().clone()),
            Some(MimeProvider::Lazy(cb)) => cb(),
            None => Err(io::Error::new(io::ErrorKind::NotFound, "mime type not offered")),
        })
    };
    let portal_guard: PortalClipboardGuard = {
        let guard = Arc::clone(&guard);
        Arc::new(move || guard().map_err(|_| ()))
    };
    let lease: Option<Arc<dyn Any + Send + Sync>> = payload.lease;

    let bridge_count = bound
        .bridge
        .publish(names.clone(), provider, portal_guard, lease)
        .map_err(|err| {
            if err == "superseded" {
                ClipboardError::Busy
            } else {
                ClipboardError::Platform(format!("portal clipboard publish failed: {err}"))
            }
        })?;

    let count = shared.count.fetch_add(1, Ordering::AcqRel) + 1;
    {
        let mut sel = shared.selection.lock().unwrap_or_else(|e| e.into_inner());
        sel.count = count;
        sel.mimes = names;
        sel.cache.clear();
    }
    {
        let mut slot = bound_slot.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(current) = slot.as_mut()
            && Arc::ptr_eq(&current.bridge, &bound.bridge)
        {
            current.last_bridge_count = bridge_count;
        }
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    use oink_foundation::portal_clipboard::PortalClipboardHandler;

    type PublishedEntry = (Vec<String>, PortalClipboardProvider, PortalClipboardGuard);

    #[derive(Default)]
    struct FakeBridge {
        count: AtomicU64,
        mimes: Mutex<Vec<String>>,
        data: Mutex<HashMap<String, Vec<u8>>>,
        watchers: Mutex<Vec<PortalClipboardHandler>>,
        published: Mutex<Option<PublishedEntry>>,
    }

    impl std::fmt::Debug for FakeBridge {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("FakeBridge").finish_non_exhaustive()
        }
    }

    impl FakeBridge {
        fn set_selection(&self, mimes: &[&str], data: &[(&str, &[u8])]) {
            *self.mimes.lock().unwrap() = mimes.iter().map(|m| (*m).to_owned()).collect();
            let mut map = self.data.lock().unwrap();
            map.clear();
            for (mime, bytes) in data {
                map.insert((*mime).to_owned(), bytes.to_vec());
            }
            self.count.fetch_add(1, Ordering::AcqRel);
            let watchers = self.watchers.lock().unwrap().clone();
            for watcher in watchers {
                watcher();
            }
        }
    }

    impl PortalClipboardBridge for FakeBridge {
        fn change_count(&self) -> u64 {
            self.count.load(Ordering::Acquire)
        }

        fn mimes(&self) -> Vec<String> {
            self.mimes.lock().unwrap().clone()
        }

        fn read_mime(&self, expected_count: u64, mime: &str, max_bytes: usize) -> io::Result<Vec<u8>> {
            if self.change_count() != expected_count {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "superseded"));
            }
            let data = self.data.lock().unwrap();
            let bytes = data
                .get(mime)
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing"))?;
            if bytes.len() > max_bytes {
                return Err(io::Error::new(io::ErrorKind::FileTooLarge, "too large"));
            }
            Ok(bytes.clone())
        }

        fn publish(
            &self,
            mimes: Vec<String>,
            provider: PortalClipboardProvider,
            guard: PortalClipboardGuard,
            _lease: Option<Arc<dyn Any + Send + Sync>>,
        ) -> Result<u64, String> {
            guard().map_err(|()| "superseded".to_owned())?;
            *self.published.lock().unwrap() = Some((mimes, provider, guard));
            Ok(self.count.fetch_add(1, Ordering::AcqRel) + 1)
        }

        fn watch(&self, handler: PortalClipboardHandler) {
            self.watchers.lock().unwrap().push(handler);
        }

        fn on_closed(&self, _handler: PortalClipboardHandler) {}
    }

    fn wait_until(mut cond: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !cond() {
            assert!(Instant::now() < deadline, "condition not reached in time");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn binds_observes_reads_and_publishes_through_bridge() {
        let fake = Arc::new(FakeBridge::default());
        fake.set_selection(&["text/plain;charset=utf-8"], &[("text/plain;charset=utf-8", b"hello")]);
        let bridge: Arc<dyn PortalClipboardBridge> = fake.clone();
        portal_clipboard::install_portal_clipboard(bridge.clone());

        let client = PortalClient::start().unwrap();
        wait_until(|| client.current_meta().1 == ["text/plain;charset=utf-8"]);
        let count = client.change_count();
        assert_eq!(count, 1);
        let bytes = client.read_mime(count, "text/plain;charset=utf-8", 1024).unwrap();
        assert_eq!(bytes.as_slice(), b"hello");
        assert!(client.read_mime(count, "text/html", 1024).is_err());

        let notified = Arc::new(AtomicUsize::new(0));
        let notified_cb = Arc::clone(&notified);
        client
            .shared
            .handlers
            .lock()
            .unwrap()
            .push(Arc::new(move || {
                notified_cb.fetch_add(1, Ordering::AcqRel);
            }));
        fake.set_selection(&["text/html"], &[("text/html", b"<b>hi</b>")]);
        wait_until(|| client.change_count() == count + 1);
        wait_until(|| notified.load(Ordering::Acquire) == 1);
        assert_eq!(client.current_meta().1, ["text/html"]);
        let html = client.read_mime(count + 1, "text/html", 1024).unwrap();
        assert_eq!(html.as_slice(), b"<b>hi</b>");

        let guard: ReaderGuard = Arc::new(|| Ok(()));
        let payload = WaylandPayload {
            mimes: vec![(
                "text/plain;charset=utf-8".to_owned(),
                MimeProvider::Static(Arc::new(b"out".to_vec())),
            )],
            lease: None,
        };
        let published = client.publish(payload, guard).unwrap();
        assert_eq!(published, count + 2);
        let (mimes, provider, _) = fake.published.lock().unwrap().take().unwrap();
        assert_eq!(mimes, ["text/plain;charset=utf-8"]);
        assert_eq!(provider("text/plain;charset=utf-8").unwrap(), b"out");

        drop(client);
        portal_clipboard::uninstall_portal_clipboard(&bridge);
    }
}
