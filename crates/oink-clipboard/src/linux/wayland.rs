//! Headless Wayland clipboard client using `ext_data_control_manager_v1`.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use wayland_client::backend::ObjectId;
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, event_created_child};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1, ext_data_control_manager_v1, ext_data_control_offer_v1,
    ext_data_control_source_v1,
};

use super::formats::{OWN_MIME_PREFIX, WaylandPayload};
use crate::content::ReaderGuard;
use crate::{ChangeHandler, ClipboardError};

const READ_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(super) struct SelectionMeta {
    pub count: u64,
    pub mimes: Vec<String>,
    pub cache: HashMap<String, Arc<Vec<u8>>>,
}

pub(super) struct SharedState {
    pub count: AtomicU64,
    pub watch_paused: AtomicBool,
    pub handlers: Mutex<Vec<ChangeHandler>>,
    pub selection: Mutex<SelectionMeta>,
    pub boot_seed: [u8; 16],
}

enum Command {
    ReceiveMime {
        expected_count: u64,
        mime: String,
        reply: mpsc::Sender<io::Result<OwnedFd>>,
    },
    Publish {
        payload: WaylandPayload,
        guard: ReaderGuard,
        reply: mpsc::Sender<Result<u64, ClipboardError>>,
    },
    Shutdown,
}

pub(super) struct WaylandClient {
    pub shared: Arc<SharedState>,
    cmd_tx: mpsc::Sender<Command>,
    wake_tx: OwnedFd,
    join: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl std::fmt::Debug for WaylandClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WaylandClient")
            .field("count", &self.shared.count.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

impl Drop for WaylandClient {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(Command::Shutdown);
        wake(&self.wake_tx);
        if let Some(join) = self.join.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = join.join();
        }
    }
}

impl WaylandClient {
    pub(super) fn start() -> Result<Self, ClipboardError> {
        let conn = Connection::connect_to_env()
            .map_err(|e| ClipboardError::Platform(format!("Wayland connection failed: {e}")))?;

        let mut boot_seed = [0u8; 16];
        let _ = getrandom::fill(&mut boot_seed);

        let shared = Arc::new(SharedState {
            count: AtomicU64::new(0),
            watch_paused: AtomicBool::new(false),
            handlers: Mutex::new(Vec::new()),
            selection: Mutex::new(SelectionMeta::default()),
            boot_seed,
        });

        let (notify_tx, notify_rx) = mpsc::channel::<()>();
        let mut queue = conn.new_event_queue::<LoopState>();
        let qh = queue.handle();
        let mut state = LoopState {
            qh: qh.clone(),
            conn: conn.clone(),
            shared: Arc::clone(&shared),
            notify_tx,
            initial_sync: true,
            seat: None,
            manager: None,
            device: None,
            pending_offers: HashMap::new(),
            current_offer: None,
            own_sources: HashMap::new(),
            next_own_seq: 1,
            expecting_own_seq: None,
        };

        let _registry = conn.display().get_registry(&qh, ());
        queue
            .roundtrip(&mut state)
            .map_err(|e| ClipboardError::Platform(format!("Wayland registry roundtrip failed: {e}")))?;

        let (Some(seat), Some(manager)) = (state.seat.clone(), state.manager.clone()) else {
            return Err(ClipboardError::Unsupported);
        };
        let device = manager.get_data_device(&seat, &qh, ());
        state.device = Some(device);

        // First roundtrip receives initial DataOffer + Offer + Selection events.
        queue
            .roundtrip(&mut state)
            .map_err(|e| ClipboardError::Platform(format!("ext_data_control roundtrip failed: {e}")))?;
        state.initial_sync = false;
        if shared.count.load(Ordering::Acquire) == 0 {
            let count = shared.count.fetch_add(1, Ordering::AcqRel) + 1;
            shared.selection.lock().unwrap().count = count;
        }

        let (wake_rx, wake_tx) = make_pipe().map_err(|e| ClipboardError::Platform(format!("pipe2: {e}")))?;
        set_nonblocking(wake_rx.as_fd()).map_err(|e| ClipboardError::Platform(format!("O_NONBLOCK: {e}")))?;
        set_nonblocking(wake_tx.as_fd()).map_err(|e| ClipboardError::Platform(format!("O_NONBLOCK: {e}")))?;

        let (cmd_tx, cmd_rx) = mpsc::channel::<Command>();

        let notify_shared = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("oink-clipboard-notify".into())
            .spawn(move || {
                while notify_rx.recv().is_ok() {
                    while notify_rx.try_recv().is_ok() {}
                    let handlers = notify_shared
                        .handlers
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    for handler in handlers {
                        handler();
                    }
                }
            })
            .map_err(|e| ClipboardError::Platform(format!("spawn notify thread: {e}")))?;

        let join = std::thread::Builder::new()
            .name("oink-clipboard-wayland".into())
            .spawn(move || run_loop(conn, queue, state, cmd_rx, wake_rx))
            .map_err(|e| ClipboardError::Platform(format!("spawn wayland thread: {e}")))?;

        Ok(Self {
            shared,
            cmd_tx,
            wake_tx,
            join: Mutex::new(Some(join)),
        })
    }

    pub(super) fn change_count(&self) -> u64 {
        self.shared.count.load(Ordering::Acquire)
    }

    pub(super) fn current_meta(&self) -> (u64, Vec<String>) {
        let sel = self.shared.selection.lock().unwrap();
        (sel.count, sel.mimes.clone())
    }

    pub(super) fn read_mime(&self, expected_count: u64, mime: &str, max_bytes: usize) -> io::Result<Arc<Vec<u8>>> {
        {
            let sel = self.shared.selection.lock().unwrap();
            if sel.count != expected_count {
                return Err(crate::content::unavailable(
                    crate::model::Unavailable::Superseded,
                ));
            }
            if let Some(cached) = sel.cache.get(mime) {
                return Ok(Arc::clone(cached));
            }
            if !sel.mimes.iter().any(|m| m == mime) {
                return Err(crate::content::unavailable(crate::model::Unavailable::NoSuchItem));
            }
        }

        let (reply_tx, reply_rx) = mpsc::channel();
        self.cmd_tx
            .send(Command::ReceiveMime {
                expected_count,
                mime: mime.to_owned(),
                reply: reply_tx,
            })
            .map_err(|_| crate::content::unavailable(crate::model::Unavailable::Cancelled))?;
        wake(&self.wake_tx);

        let read_fd = reply_rx
            .recv_timeout(READ_TIMEOUT)
            .map_err(|_| crate::content::unavailable(crate::model::Unavailable::NoProgress))??;

        let bytes = read_fd_bounded(read_fd, max_bytes, READ_TIMEOUT)?;
        let arc = Arc::new(bytes);

        let mut sel = self.shared.selection.lock().unwrap();
        if sel.count != expected_count {
            return Err(crate::content::unavailable(
                crate::model::Unavailable::Superseded,
            ));
        }
        sel.cache.insert(mime.to_owned(), Arc::clone(&arc));
        Ok(arc)
    }

    pub(super) fn publish(&self, payload: WaylandPayload, guard: ReaderGuard) -> Result<u64, ClipboardError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.cmd_tx
            .send(Command::Publish {
                payload,
                guard,
                reply: reply_tx,
            })
            .map_err(|_| ClipboardError::Platform("clipboard worker stopped".into()))?;
        wake(&self.wake_tx);

        reply_rx
            .recv_timeout(Duration::from_secs(10))
            .map_err(|_| ClipboardError::Platform("clipboard publish timed out".into()))?
    }
}

struct OwnSource {
    source: ext_data_control_source_v1::ExtDataControlSourceV1,
    payloads: HashMap<String, Arc<Vec<u8>>>,
}

struct LoopState {
    qh: QueueHandle<Self>,
    conn: Connection,
    shared: Arc<SharedState>,
    notify_tx: mpsc::Sender<()>,
    initial_sync: bool,
    seat: Option<wl_seat::WlSeat>,
    manager: Option<ext_data_control_manager_v1::ExtDataControlManagerV1>,
    device: Option<ext_data_control_device_v1::ExtDataControlDeviceV1>,
    pending_offers: HashMap<ObjectId, (ext_data_control_offer_v1::ExtDataControlOfferV1, Vec<String>)>,
    current_offer: Option<ext_data_control_offer_v1::ExtDataControlOfferV1>,
    own_sources: HashMap<u64, OwnSource>,
    next_own_seq: u64,
    expecting_own_seq: Option<u64>,
}

impl LoopState {
    fn handle_command(&mut self, cmd: Command) -> bool {
        match cmd {
            Command::Shutdown => return false,
            Command::ReceiveMime {
                expected_count,
                mime,
                reply,
            } => {
                let current_count = self.shared.count.load(Ordering::Acquire);
                if current_count != expected_count {
                    let _ = reply.send(Err(crate::content::unavailable(
                        crate::model::Unavailable::Superseded,
                    )));
                    return true;
                }
                let Some(offer) = self.current_offer.as_ref() else {
                    let _ = reply.send(Err(crate::content::unavailable(
                        crate::model::Unavailable::Superseded,
                    )));
                    return true;
                };
                match make_pipe() {
                    Ok((read_fd, write_fd)) => {
                        if let Err(err) = set_nonblocking(read_fd.as_fd()) {
                            let _ = reply.send(Err(err));
                            return true;
                        }
                        offer.receive(mime, write_fd.as_fd());
                        let _ = self.conn.flush();
                        // Drop write end immediately so EOF propagates once the source finishes writing.
                        drop(write_fd);
                        let _ = reply.send(Ok(read_fd));
                    }
                    Err(err) => {
                        let _ = reply.send(Err(err));
                    }
                }
            }
            Command::Publish { payload, guard, reply } => {
                if guard().is_err() {
                    let _ = reply.send(Err(ClipboardError::Busy));
                    return true;
                }
                let (Some(manager), Some(device)) = (self.manager.as_ref(), self.device.as_ref()) else {
                    let _ = reply.send(Err(ClipboardError::Unsupported));
                    return true;
                };

                let seq = self.next_own_seq;
                self.next_own_seq = self.next_own_seq.wrapping_add(1).max(1);

                let own_mime = format!("{OWN_MIME_PREFIX}{seq}");
                let mut payloads = HashMap::with_capacity(payload.mimes.len() + 1);
                let source = manager.create_data_source(&self.qh, seq);
                for (mime, bytes) in payload.mimes {
                    source.offer(mime.clone());
                    payloads.insert(mime, Arc::new(bytes));
                }
                source.offer(own_mime.clone());
                payloads.insert(own_mime, Arc::new(Vec::new()));

                if let Some(prev) = self.current_offer.take() {
                    prev.destroy();
                }
                let new_count = self.shared.count.fetch_add(1, Ordering::AcqRel) + 1;
                {
                    let mut sel = self.shared.selection.lock().unwrap();
                    sel.count = new_count;
                    sel.mimes.clear();
                    sel.cache.clear();
                }
                self.expecting_own_seq = Some(seq);
                self.own_sources.insert(
                    seq,
                    OwnSource {
                        source: source.clone(),
                        payloads,
                    },
                );

                device.set_selection(Some(&source));
                let _ = self.conn.flush();
                let _ = reply.send(Ok(new_count));
            }
        }
        true
    }
}

fn run_loop(
    conn: Connection,
    mut queue: wayland_client::EventQueue<LoopState>,
    mut state: LoopState,
    cmd_rx: mpsc::Receiver<Command>,
    wake_rx: OwnedFd,
) {
    loop {
        if queue.dispatch_pending(&mut state).is_err() {
            break;
        }
        if conn.flush().is_err() {
            break;
        }
        while let Ok(cmd) = cmd_rx.try_recv() {
            if !state.handle_command(cmd) {
                return;
            }
        }
        let guard = match conn.prepare_read() {
            Some(guard) => guard,
            None => continue,
        };
        let wl_fd = guard.connection_fd().as_raw_fd();
        let wake_fd = wake_rx.as_raw_fd();
        let mut fds = [
            libc::pollfd {
                fd: wl_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: valid slice of 2 pollfd structs with valid FDs.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            drop(guard);
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if fds[1].revents & libc::POLLIN != 0 {
            drain_pipe(wake_rx.as_fd());
        }
        if fds[0].revents & libc::POLLIN != 0 {
            if guard.read().is_err() {
                break;
            }
        } else {
            drop(guard);
        }
        if fds[0].revents & (libc::POLLERR | libc::POLLHUP) != 0 {
            break;
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for LoopState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            if interface == "wl_seat" && state.seat.is_none() {
                let seat: wl_seat::WlSeat = registry.bind(name, version.min(9), qh, ());
                state.seat = Some(seat);
            } else if interface == "ext_data_control_manager_v1" && state.manager.is_none() {
                let manager: ext_data_control_manager_v1::ExtDataControlManagerV1 =
                    registry.bind(name, version.min(1), qh, ());
                state.manager = Some(manager);
            }
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for LoopState {
    fn event(
        _: &mut Self,
        _: &wl_seat::WlSeat,
        _: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ext_data_control_manager_v1::ExtDataControlManagerV1, ()> for LoopState {
    fn event(
        _: &mut Self,
        _: &ext_data_control_manager_v1::ExtDataControlManagerV1,
        _: ext_data_control_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ext_data_control_device_v1::ExtDataControlDeviceV1, ()> for LoopState {
    fn event(
        state: &mut Self,
        _: &ext_data_control_device_v1::ExtDataControlDeviceV1,
        event: ext_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_device_v1::Event::DataOffer { id } => {
                let obj_id = id.id();
                state.pending_offers.insert(obj_id, (id, Vec::new()));
            }
            ext_data_control_device_v1::Event::Selection { id } => {
                let (offer, mimes) = match id {
                    Some(offer) => {
                        let (_, mimes) = state
                            .pending_offers
                            .remove(&offer.id())
                            .unwrap_or_else(|| (offer.clone(), Vec::new()));
                        (Some(offer), mimes)
                    }
                    None => (None, Vec::new()),
                };

                if let (Some(expected), Some(offer_proxy)) = (state.expecting_own_seq, offer.as_ref()) {
                    let expected_mime = format!("{OWN_MIME_PREFIX}{expected}");
                    if mimes.iter().any(|m| m == &expected_mime) {
                        state.expecting_own_seq = None;
                        offer_proxy.destroy();
                        return;
                    }
                }

                state.expecting_own_seq = None;
                if let Some(prev) = state.current_offer.take() {
                    prev.destroy();
                }
                state.current_offer = offer;
                let count = state.shared.count.fetch_add(1, Ordering::AcqRel) + 1;
                {
                    let mut sel = state.shared.selection.lock().unwrap();
                    sel.count = count;
                    sel.mimes = mimes;
                    sel.cache.clear();
                }
                if !state.initial_sync && !state.shared.watch_paused.load(Ordering::Acquire) {
                    let _ = state.notify_tx.send(());
                }
            }
            ext_data_control_device_v1::Event::PrimarySelection { id } => {
                if let Some(offer) = id {
                    state.pending_offers.remove(&offer.id());
                    offer.destroy();
                }
            }
            ext_data_control_device_v1::Event::Finished => {
                tracing::warn!("Wayland ext_data_control_device_v1 finished");
                if let Some(prev) = state.current_offer.take() {
                    prev.destroy();
                }
            }
            _ => {}
        }
    }

    event_created_child!(
        LoopState,
        ext_data_control_device_v1::ExtDataControlDeviceV1,
        [ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ext_data_control_offer_v1::ExtDataControlOfferV1, ())]
    );
}

impl Dispatch<ext_data_control_offer_v1::ExtDataControlOfferV1, ()> for LoopState {
    fn event(
        state: &mut Self,
        proxy: &ext_data_control_offer_v1::ExtDataControlOfferV1,
        event: ext_data_control_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_data_control_offer_v1::Event::Offer { mime_type } = event
            && let Some((_, mimes)) = state.pending_offers.get_mut(&proxy.id())
            && !mimes.iter().any(|existing| existing == &mime_type)
        {
            mimes.push(mime_type);
        }
    }
}

impl Dispatch<ext_data_control_source_v1::ExtDataControlSourceV1, u64> for LoopState {
    fn event(
        state: &mut Self,
        source: &ext_data_control_source_v1::ExtDataControlSourceV1,
        event: ext_data_control_source_v1::Event,
        seq: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_source_v1::Event::Send { mime_type, fd } => {
                if let Some(own) = state.own_sources.get(seq)
                    && let Some(bytes) = own.payloads.get(&mime_type)
                {
                    write_fd_detached(fd, Arc::clone(bytes));
                }
            }
            ext_data_control_source_v1::Event::Cancelled => {
                if state.expecting_own_seq == Some(*seq) {
                    state.expecting_own_seq = None;
                }
                if let Some(own) = state.own_sources.remove(seq) {
                    own.source.destroy();
                } else {
                    source.destroy();
                }
            }
            _ => {}
        }
    }
}

fn make_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds: [RawFd; 2] = [-1, -1];
    // SAFETY: fds points to a 2-element stack array.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: pipe2 just created both valid, owned file descriptors.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

fn set_nonblocking(fd: BorrowedFd<'_>) -> io::Result<()> {
    // SAFETY: fd is borrowed and open; F_GETFL/F_SETFL have valid args.
    unsafe {
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn wake(fd: &OwnedFd) {
    let byte = [1u8; 1];
    // SAFETY: fd is a valid pipe write end.
    let _ = unsafe { libc::write(fd.as_raw_fd(), byte.as_ptr().cast(), 1) };
}

fn drain_pipe(fd: BorrowedFd<'_>) {
    let mut buf = [0u8; 64];
    loop {
        // SAFETY: fd is a valid non-blocking pipe read end.
        let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            break;
        }
    }
}

fn read_fd_bounded(fd: OwnedFd, max_bytes: usize, timeout: Duration) -> io::Result<Vec<u8>> {
    let deadline = Instant::now() + timeout;
    let mut file = std::fs::File::from(fd);
    let mut out = Vec::new();
    let mut buf = [0u8; 65_536];

    loop {
        match file.read(&mut buf) {
            Ok(0) => return Ok(out),
            Ok(n) => {
                if out.len().saturating_add(n) > max_bytes {
                    return Err(crate::content::unavailable(
                        crate::model::Unavailable::LimitExceeded,
                    ));
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(crate::content::unavailable(crate::model::Unavailable::NoProgress));
                }
                let timeout_ms = remaining.as_millis().min(i32::MAX as u128) as i32;
                let mut pfd = libc::pollfd {
                    fd: file.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: pfd points to a valid single pollfd on the stack.
                let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
                if rc == 0 {
                    return Err(crate::content::unavailable(crate::model::Unavailable::NoProgress));
                }
                if rc < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(err);
                }
            }
            Err(err) => return Err(err),
        }
    }
}

fn write_fd_detached(fd: OwnedFd, bytes: Arc<Vec<u8>>) {
    let _ = std::thread::Builder::new().name("oink-clip-send".into()).spawn(move || {
        let mut file = std::fs::File::from(fd);
        let _ = file.write_all(&bytes);
        let _ = file.flush();
    });
}
