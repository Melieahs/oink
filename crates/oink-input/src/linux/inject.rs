//! Wayland `RemoteDesktop` portal + `libei` (`reis`) sender injection session.

use std::collections::{HashMap, HashSet};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use ashpd::desktop::clipboard::{Clipboard, RequestClipboardOptions};
use ashpd::desktop::remote_desktop::{
    ConnectToEISOptions, DeviceType, RemoteDesktop, SelectDevicesOptions, StartOptions,
};
use ashpd::desktop::{CreateSessionOptions, PersistMode};
use futures_util::StreamExt;
use oink_foundation::Point;
use oink_foundation::input::{InjectEvent, KeyCode, ScrollInjection, ScrollPhase, ScrollUnit};
use oink_foundation::portal_clipboard::PortalClipboardBridge;
use reis::{
    ei,
    event::{DeviceCapability, EiEvent, Region},
};
use tokio::sync::mpsc as tokio_mpsc;

use super::{
    PORTAL_CALL_TIMEOUT, ReconnectBackoff, SharedState, portal_call, portal_clipboard,
    portal_session_connection, portal_start_timeout,
};
use super::keymap;
use crate::InputError;

const AVAIL_UNKNOWN: u8 = 0;
const AVAIL_READY: u8 = 1;
const AVAIL_DENIED: u8 = 2;

#[derive(Debug)]
enum InjectMsg {
    Event(InjectEvent),
    Stop,
}

#[derive(Debug)]
pub(crate) struct Injector {
    availability: Arc<AtomicU8>,
    worker: std::sync::Mutex<Option<WorkerHandle>>,
    shared: Arc<SharedState>,
}

struct WorkerHandle {
    tx: tokio_mpsc::UnboundedSender<InjectMsg>,
    join: std::thread::JoinHandle<()>,
}

impl std::fmt::Debug for WorkerHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerHandle").finish_non_exhaustive()
    }
}

impl Injector {
    pub(crate) fn new(shared: Arc<SharedState>) -> Self {
        Self {
            availability: Arc::new(AtomicU8::new(AVAIL_UNKNOWN)),
            worker: std::sync::Mutex::new(None),
            shared,
        }
    }

    pub(crate) fn availability(&self) -> Option<bool> {
        match self.availability.load(Ordering::Acquire) {
            AVAIL_READY => Some(true),
            AVAIL_DENIED => Some(false),
            _ => None,
        }
    }

    pub(crate) fn start_session(&self) -> Result<(), InputError> {
        let mut guard = self
            .worker
            .lock()
            .map_err(|_| InputError::Platform("injector lock poisoned".into()))?;
        if guard.is_some() {
            return Ok(());
        }
        let (tx, rx) = tokio_mpsc::unbounded_channel();
        let avail = Arc::clone(&self.availability);
        avail.store(AVAIL_UNKNOWN, Ordering::Release);
        let shared = Arc::clone(&self.shared);

        let join = std::thread::Builder::new()
            .name("oink-input-inject".into())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    avail.store(AVAIL_DENIED, Ordering::Release);
                    return;
                };
                let local = tokio::task::LocalSet::new();
                local.block_on(&rt, async move {
                    run_inject_worker(rx, avail, shared).await;
                });
            })
            .map_err(|e| InputError::Platform(format!("failed to spawn inject thread: {e}")))?;

        *guard = Some(WorkerHandle { tx, join });
        Ok(())
    }

    pub(crate) fn stop_session(&self) {
        let handle = self
            .worker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(h) = handle {
            let _ = h.tx.send(InjectMsg::Stop);
            let _ = h.join.join();
        }
        self.availability.store(AVAIL_UNKNOWN, Ordering::Release);
    }

    pub(crate) fn inject(&self, event: &InjectEvent) -> Result<(), InputError> {
        if let Some(pos) = event.move_target() {
            self.shared.set_cursor(pos);
        }
        let guard = self
            .worker
            .lock()
            .map_err(|_| InputError::Platform("injector lock poisoned".into()))?;
        if let Some(h) = guard.as_ref() {
            h.tx
                .send(InjectMsg::Event(event.clone()))
                .map_err(|_| InputError::Platform("injection worker exited".into()))?;
        }
        Ok(())
    }
}

fn token_path() -> std::path::PathBuf {
    oink_foundation::paths::data_dir().join("linux-remote-desktop.token")
}

fn read_token() -> Option<String> {
    let text = std::fs::read_to_string(token_path()).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn save_token(token: &str) {
    let path = token_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if std::fs::write(&path, token).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
    }
}

struct SenderSession {
    _proxy: RemoteDesktop,
    session: Arc<ashpd::desktop::Session<RemoteDesktop>>,
    connection: reis::event::Connection,
    ei_events: reis::tokio::EiConvertEventStream,
    clipboard: Option<Arc<portal_clipboard::PortalClipboardSession>>,
    bridge: Option<Arc<dyn PortalClipboardBridge>>,
}

async fn close_inject_session(sess: &ashpd::desktop::Session<RemoteDesktop>) {
    let _ = tokio::time::timeout(Duration::from_secs(2), sess.close()).await;
}

async fn close_sender_session(s: SenderSession) {
    if let Some(clip) = s.clipboard.as_ref() {
        clip.shutdown().await;
    }
    if let Some(bridge) = s.bridge.as_ref() {
        oink_foundation::portal_clipboard::uninstall_portal_clipboard(bridge);
    }
    close_inject_session(&s.session).await;
}

async fn setup_remote_desktop(
    proxy: &RemoteDesktop,
    session: &ashpd::desktop::Session<RemoteDesktop>,
) -> Result<(reis::event::Connection, reis::tokio::EiConvertEventStream, bool), String> {
    let token = read_token();
    let has_token = token.is_some();
    let select = SelectDevicesOptions::default()
        .set_devices(DeviceType::KEYBOARD | DeviceType::POINTER)
        .set_persist_mode(PersistMode::ExplicitlyRevoked)
        .set_restore_token(token.as_deref());
    portal_call(
        PORTAL_CALL_TIMEOUT,
        "RemoteDesktop::select_devices",
        proxy.select_devices(session, select),
    )
    .await?;
    let selected = portal_call(
        portal_start_timeout(has_token),
        "RemoteDesktop::start",
        proxy.start(session, None, StartOptions::default()),
    )
    .await?
    .response()
    .map_err(|e| format!("RemoteDesktop::start rejected: {e}"))?;
    if let Some(tok) = selected.restore_token() {
        save_token(tok);
    }
    let clipboard_enabled = selected.is_clipboard_enabled();
    let fd = portal_call(
        PORTAL_CALL_TIMEOUT,
        "RemoteDesktop::connect_to_eis",
        proxy.connect_to_eis(session, ConnectToEISOptions::default()),
    )
    .await?;
    let stream = UnixStream::from(fd);
    let context = ei::Context::new(stream).map_err(|e| format!("ei::Context::new failed: {e}"))?;
    let (connection, ei_events) = portal_call(
        PORTAL_CALL_TIMEOUT,
        "RemoteDesktop EIS handshake",
        context.handshake_tokio("oink-inject", ei::handshake::ContextType::Sender),
    )
    .await?;
    Ok((connection, ei_events, clipboard_enabled))
}

async fn connect_remote_desktop() -> Result<SenderSession, String> {
    let conn = portal_session_connection().await?;
    let proxy = portal_call(
        PORTAL_CALL_TIMEOUT,
        "RemoteDesktop portal proxy",
        RemoteDesktop::with_connection(conn.clone()),
    )
    .await?;
    let session = Arc::new(
        portal_call(
            PORTAL_CALL_TIMEOUT,
            "RemoteDesktop::create_session",
            proxy.create_session(CreateSessionOptions::default()),
        )
        .await?,
    );

    // `org.freedesktop.portal.Clipboard` (GNOME's only clipboard route): request it on
    // this session before `Start`. Best effort; desktops without it keep ext-data-control.
    let mut clipboard_proxy = None;
    match portal_call(
        PORTAL_CALL_TIMEOUT,
        "Clipboard portal proxy",
        Clipboard::with_connection(conn),
    )
    .await
    {
        Ok(clipboard) => match portal_call(
            PORTAL_CALL_TIMEOUT,
            "Clipboard::request_clipboard",
            clipboard.request(&session, RequestClipboardOptions::default()),
        )
        .await
        {
            Ok(()) => clipboard_proxy = Some(clipboard),
            Err(err) => {
                tracing::info!(reason = %err, "Clipboard portal not available on this session");
            }
        },
        Err(err) => {
            tracing::info!(reason = %err, "Clipboard portal unavailable");
        }
    }

    // Spawn the clipboard worker before `Start` so its signal subscriptions are in
    // place when the backend emits the initial `SelectionOwnerChanged`.
    let clipboard_session = match clipboard_proxy {
        Some(cp) => {
            let (clip, ready) = portal_clipboard::spawn(cp, Arc::clone(&session));
            let _ = tokio::time::timeout(Duration::from_secs(2), ready).await;
            Some(Arc::new(clip))
        }
        None => None,
    };

    match setup_remote_desktop(&proxy, &session).await {
        Ok((connection, ei_events, clipboard_enabled)) => {
            let clipboard = if clipboard_enabled {
                clipboard_session
            } else {
                if let Some(clip) = clipboard_session {
                    clip.shutdown().await;
                    tracing::info!("RemoteDesktop session started without clipboard access");
                }
                None
            };
            let bridge = clipboard.as_ref().map(|clip| clip.install());
            Ok(SenderSession {
                _proxy: proxy,
                session,
                connection,
                ei_events,
                clipboard,
                bridge,
            })
        }
        Err(err) => {
            if let Some(clip) = clipboard_session {
                clip.shutdown().await;
            }
            close_inject_session(&session).await;
            Err(err)
        }
    }
}

struct EiSenderDevice {
    device: reis::event::Device,
    emulating: bool,
    pointer: Option<ei::Pointer>,
    pointer_abs: Option<ei::PointerAbsolute>,
    button: Option<ei::Button>,
    scroll: Option<ei::Scroll>,
    keyboard: Option<ei::Keyboard>,
}

struct EiSenderState {
    devices: HashMap<ei::Device, EiSenderDevice>,
    sequence: u32,
    epoch: Instant,
    held_keys: HashSet<u32>,
    held_buttons: HashSet<u32>,
    scroll_rem_x: f64,
    scroll_rem_y: f64,
    last_cursor: Point,
}

impl EiSenderState {
    fn new(initial_cursor: Point) -> Self {
        Self {
            devices: HashMap::new(),
            sequence: 1,
            epoch: Instant::now(),
            held_keys: HashSet::new(),
            held_buttons: HashSet::new(),
            scroll_rem_x: 0.0,
            scroll_rem_y: 0.0,
            last_cursor: initial_cursor,
        }
    }

    fn now_us(&self) -> u64 {
        self.epoch.elapsed().as_micros() as u64
    }

    fn handle_event(&mut self, ev: &EiEvent, conn: &reis::event::Connection) {
        match ev {
            EiEvent::SeatAdded(evt) => {
                evt.seat.bind_capabilities(
                    DeviceCapability::Pointer
                        | DeviceCapability::PointerAbsolute
                        | DeviceCapability::Keyboard
                        | DeviceCapability::Scroll
                        | DeviceCapability::Button,
                );
                let _ = conn.flush();
            }
            EiEvent::DeviceAdded(evt) => {
                let d = &evt.device;
                let entry = EiSenderDevice {
                    pointer: d.interface::<ei::Pointer>(),
                    pointer_abs: d.interface::<ei::PointerAbsolute>(),
                    button: d.interface::<ei::Button>(),
                    scroll: d.interface::<ei::Scroll>(),
                    keyboard: d.interface::<ei::Keyboard>(),
                    device: d.clone(),
                    emulating: false,
                };
                self.devices.insert(d.device().clone(), entry);
            }
            EiEvent::DeviceResumed(evt) => {
                if let Some(dev) = self.devices.get_mut(evt.device.device())
                    && !dev.emulating
                {
                    let seq = self.sequence;
                    self.sequence = self.sequence.wrapping_add(1);
                    dev.device.device().start_emulating(conn.serial(), seq);
                    dev.emulating = true;
                    let _ = conn.flush();
                }
            }
            EiEvent::DevicePaused(evt) => {
                let pausing_emulated = self
                    .devices
                    .get(evt.device.device())
                    .is_some_and(|d| d.emulating);
                if pausing_emulated {
                    self.release_held_inputs(conn);
                }
                if let Some(dev) = self.devices.get_mut(evt.device.device())
                    && dev.emulating
                {
                    dev.device.device().stop_emulating(conn.serial());
                    dev.emulating = false;
                    let _ = conn.flush();
                }
            }
            EiEvent::DeviceRemoved(evt) => {
                self.devices.remove(evt.device.device());
            }
            _ => {}
        }
    }

    fn send_event(&mut self, event: &InjectEvent, conn: &reis::event::Connection) {
        let ts = self.now_us();
        let serial = conn.serial();

        match *event {
            InjectEvent::MoveTo { pos } | InjectEvent::MoveToWithDelta { pos, .. } => {
                let prev = self.last_cursor;
                self.last_cursor = pos;
                if let Some((dev, abs)) = self
                    .devices
                    .values()
                    .find_map(|d| d.emulating.then_some(()).and(d.pointer_abs.as_ref()).map(|a| (d, a)))
                {
                    let clamped = clamp_to_regions(dev.device.regions(), pos);
                    abs.motion_absolute(clamped.x as f32, clamped.y as f32);
                    dev.device.device().frame(serial, ts);
                } else if let Some((dev, rel)) = self
                    .devices
                    .values()
                    .find_map(|d| d.emulating.then_some(()).and(d.pointer.as_ref()).map(|r| (d, r)))
                {
                    rel.motion_relative((pos.x - prev.x) as f32, (pos.y - prev.y) as f32);
                    dev.device.device().frame(serial, ts);
                }
            }
            InjectEvent::MoveRelative { dx, dy } => {
                self.last_cursor = Point::new(self.last_cursor.x + dx, self.last_cursor.y + dy);
                if let Some((dev, rel)) = self
                    .devices
                    .values()
                    .find_map(|d| d.emulating.then_some(()).and(d.pointer.as_ref()).map(|r| (d, r)))
                {
                    rel.motion_relative(dx as f32, dy as f32);
                    dev.device.device().frame(serial, ts);
                }
            }
            InjectEvent::Button { button, pressed } => {
                let code = keymap::button_to_evdev(button);
                if pressed {
                    self.held_buttons.insert(code);
                } else {
                    self.held_buttons.remove(&code);
                }
                if let Some((dev, btn)) = self
                    .devices
                    .values()
                    .find_map(|d| d.emulating.then_some(()).and(d.button.as_ref()).map(|b| (d, b)))
                {
                    let state = if pressed {
                        ei::button::ButtonState::Press
                    } else {
                        ei::button::ButtonState::Released
                    };
                    btn.button(code, state);
                    dev.device.device().frame(serial, ts);
                }
            }
            InjectEvent::Scroll {
                dx,
                dy,
                unit,
                phase,
            }
            | InjectEvent::TouchpadScroll {
                wheel: ScrollInjection {
                    dx,
                    dy,
                    unit,
                    phase,
                },
                ..
            } => {
                if let Some((dev, scroll)) = self
                    .devices
                    .values()
                    .find_map(|d| d.emulating.then_some(()).and(d.scroll.as_ref()).map(|sc| (d, sc)))
                {
                    let mut sent = false;
                    match unit {
                        ScrollUnit::Line => {
                            self.scroll_rem_x += -dx * 120.0;
                            self.scroll_rem_y += -dy * 120.0;
                            let ix = self.scroll_rem_x.trunc() as i32;
                            let iy = self.scroll_rem_y.trunc() as i32;
                            self.scroll_rem_x -= f64::from(ix);
                            self.scroll_rem_y -= f64::from(iy);
                            if ix != 0 || iy != 0 {
                                scroll.scroll_discrete(ix, iy);
                                sent = true;
                            }
                        }
                        ScrollUnit::Pixel => {
                            if dx != 0.0 || dy != 0.0 {
                                scroll.scroll((-dx) as f32, (-dy) as f32);
                                sent = true;
                            }
                            if matches!(phase, ScrollPhase::Ended | ScrollPhase::Cancelled) {
                                let cancel = u32::from(phase == ScrollPhase::Cancelled);
                                scroll.scroll_stop(1, 1, cancel);
                                sent = true;
                            }
                        }
                    }
                    if sent {
                        dev.device.device().frame(serial, ts);
                    }
                }
            }
            InjectEvent::Key { code, pressed }
            | InjectEvent::KeyWithoutLock { code, pressed }
            | InjectEvent::Volume { code, pressed, .. } => {
                if code == KeyCode::MENU_MASK {
                    return;
                }
                let Some(evdev) = keymap::hid_to_evdev(code) else {
                    return;
                };
                if pressed {
                    if !self.held_keys.insert(evdev) {
                        // Wayland clients handle key repeat client-side; avoid
                        // sending duplicate Press events to libei.
                        return;
                    }
                } else {
                    self.held_keys.remove(&evdev);
                }
                if let Some((dev, kbd)) = self
                    .devices
                    .values()
                    .find_map(|d| d.emulating.then_some(()).and(d.keyboard.as_ref()).map(|k| (d, k)))
                {
                    let state = if pressed {
                        ei::keyboard::KeyState::Press
                    } else {
                        ei::keyboard::KeyState::Released
                    };
                    kbd.key(evdev, state);
                    dev.device.device().frame(serial, ts);
                }
            }
            InjectEvent::Gesture(_) | InjectEvent::TouchpadContacts(_) => {}
        }
    }

    fn flush(&self, conn: &reis::event::Connection) {
        let _ = conn.flush();
    }

    fn release_held_inputs(&mut self, conn: &reis::event::Connection) {
        let ts = self.now_us();
        let serial = conn.serial();
        let mut sent = false;
        if let Some((dev, kbd)) = self
            .devices
            .values()
            .find_map(|d| d.emulating.then_some(()).and(d.keyboard.as_ref()).map(|k| (d, k)))
        {
            for code in self.held_keys.drain() {
                kbd.key(code, ei::keyboard::KeyState::Released);
                sent = true;
            }
            if sent {
                dev.device.device().frame(serial, ts);
            }
        } else {
            self.held_keys.clear();
        }
        let mut btn_sent = false;
        if let Some((dev, btn)) = self
            .devices
            .values()
            .find_map(|d| d.emulating.then_some(()).and(d.button.as_ref()).map(|b| (d, b)))
        {
            for code in self.held_buttons.drain() {
                btn.button(code, ei::button::ButtonState::Released);
                btn_sent = true;
            }
            if btn_sent {
                dev.device.device().frame(serial, ts);
            }
        } else {
            self.held_buttons.clear();
        }
        let _ = conn.flush();
    }

    fn release_all(&mut self, conn: &reis::event::Connection) {
        self.release_held_inputs(conn);
        let serial = conn.serial();
        for dev in self.devices.values_mut() {
            if dev.emulating {
                dev.device.device().stop_emulating(serial);
                dev.emulating = false;
            }
        }
        let _ = conn.flush();
    }
}

fn clamp_to_regions(regions: &[Region], p: Point) -> Point {
    if regions.is_empty() {
        return p;
    }
    if let Some(best) = regions.iter().min_by(|a, b| {
        let dist = |r: &Region| {
            let max_x = f64::from(r.x) + f64::from(r.width.saturating_sub(1));
            let max_y = f64::from(r.y) + f64::from(r.height.saturating_sub(1));
            let cx = p.x.clamp(f64::from(r.x), max_x.max(f64::from(r.x)));
            let cy = p.y.clamp(f64::from(r.y), max_y.max(f64::from(r.y)));
            (p.x - cx).hypot(p.y - cy)
        };
        dist(a).total_cmp(&dist(b))
    }) {
        let max_x = (f64::from(best.x) + f64::from(best.width) - 0.5).max(f64::from(best.x));
        let max_y = (f64::from(best.y) + f64::from(best.height) - 0.5).max(f64::from(best.y));
        Point::new(
            p.x.clamp(f64::from(best.x), max_x),
            p.y.clamp(f64::from(best.y), max_y),
        )
    } else {
        p
    }
}

fn spawn_inject_connect(
    portal_tx: &tokio_mpsc::UnboundedSender<Result<SenderSession, String>>,
    backoff: &mut ReconnectBackoff,
) {
    if std::env::var_os("WAYLAND_DISPLAY").is_none() {
        let _ = portal_tx.send(Err("WAYLAND_DISPLAY not set".into()));
        return;
    }
    if !backoff.begin_attempt() {
        return;
    }
    let tx = portal_tx.clone();
    tokio::task::spawn_local(async move {
        let _ = tx.send(connect_remote_desktop().await);
    });
}

async fn run_inject_worker(
    mut rx: tokio_mpsc::UnboundedReceiver<InjectMsg>,
    avail: Arc<AtomicU8>,
    shared: Arc<SharedState>,
) {
    let (portal_tx, mut portal_rx) = tokio_mpsc::unbounded_channel::<Result<SenderSession, String>>();
    let mut backoff = ReconnectBackoff::new();
    spawn_inject_connect(&portal_tx, &mut backoff);

    let mut sender: Option<SenderSession> = None;
    let mut state = EiSenderState::new(shared.cursor());
    let mut pending_events: Vec<InjectEvent> = Vec::new();

    loop {
        let reconnect_fut = async {
            match backoff.deadline() {
                Some(deadline) => {
                    tokio::time::sleep_until(deadline).await;
                }
                None => std::future::pending::<()>().await,
            }
        };

        let next_ei = async {
            if let Some(s) = sender.as_mut() {
                s.ei_events.next().await
            } else {
                std::future::pending().await
            }
        };

        tokio::select! {
            _ = reconnect_fut => {
                spawn_inject_connect(&portal_tx, &mut backoff);
            }
            Some(msg) = portal_rx.recv() => {
                match msg {
                    Ok(s) => {
                        if let Some(old) = sender.take() {
                            state.release_all(&old.connection);
                            close_sender_session(old).await;
                        }
                        state = EiSenderState::new(shared.cursor());
                        backoff.mark_connected();
                        avail.store(AVAIL_READY, Ordering::Release);
                        sender = Some(s);
                    }
                    Err(err) => {
                        avail.store(AVAIL_DENIED, Ordering::Release);
                        pending_events.clear();
                        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
                            let delay = backoff.schedule_after_failure(tokio::time::Instant::now());
                            tracing::warn!(
                                reason = %err,
                                retry_secs = delay.as_secs(),
                                "Linux RemoteDesktop portal unavailable; scheduling reconnect"
                            );
                        } else {
                            tracing::info!(reason = %err, "Linux RemoteDesktop portal unavailable");
                        }
                    }
                }
            }
            Some(cmd) = rx.recv() => {
                let mut should_stop = false;
                let mut pending_abs: Option<InjectEvent> = None;
                let mut sent_any = false;
                let mut next = Some(cmd);
                let emulating = sender.is_some() && state.devices.values().any(|d| d.emulating);
                let can_queue = sender.is_some() || avail.load(Ordering::Acquire) == AVAIL_UNKNOWN;

                for _ in 0..256 {
                    let Some(cur) = next.take() else { break };
                    match cur {
                        InjectMsg::Stop => {
                            should_stop = true;
                            break;
                        }
                        InjectMsg::Event(ev) => {
                            if emulating && let Some(s) = sender.as_ref() {
                                if matches!(ev, InjectEvent::MoveTo { .. } | InjectEvent::MoveToWithDelta { .. }) {
                                    pending_abs = Some(ev);
                                } else {
                                    if let Some(mv) = pending_abs.take() {
                                        state.send_event(&mv, &s.connection);
                                    }
                                    state.send_event(&ev, &s.connection);
                                    sent_any = true;
                                }
                            } else if can_queue && pending_events.len() < 128 {
                                pending_events.push(ev);
                            }
                        }
                    }
                    next = rx.try_recv().ok();
                }

                if let Some(mv) = pending_abs.take()
                    && let Some(s) = sender.as_ref()
                {
                    state.send_event(&mv, &s.connection);
                    sent_any = true;
                }
                if sent_any && let Some(s) = sender.as_ref() {
                    state.flush(&s.connection);
                }
                if should_stop {
                    break;
                }
            }
            maybe_ei = next_ei => {
                let Some(Ok(ev)) = maybe_ei else {
                    if let Some(dead) = sender.take() {
                        tracing::warn!("RemoteDesktop EIS stream closed; scheduling reconnect");
                        close_sender_session(dead).await;
                        state = EiSenderState::new(shared.cursor());
                        pending_events.clear();
                        avail.store(AVAIL_DENIED, Ordering::Release);
                        backoff.schedule_immediate_reconnect(tokio::time::Instant::now());
                    }
                    continue;
                };
                if let Some(s) = sender.as_ref() {
                    state.handle_event(&ev, &s.connection);
                    if state.devices.values().any(|d| d.emulating) && !pending_events.is_empty() {
                        for queued in pending_events.drain(..) {
                            state.send_event(&queued, &s.connection);
                        }
                        state.flush(&s.connection);
                    }
                }
            }
        }
    }

    if let Some(s) = sender.take() {
        state.release_all(&s.connection);
        close_sender_session(s).await;
    }
}
