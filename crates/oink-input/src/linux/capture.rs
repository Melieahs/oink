//! Wayland `InputCapture` portal + `libei` (`reis`) receiver capture loop.

use std::collections::HashSet;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use ashpd::desktop::PersistMode;
use ashpd::desktop::input_capture::{
    Activated, Capabilities, ConnectToEISOptions, CreateSession2Options, CreateSessionOptions,
    Deactivated, DisableOptions, Disabled, EnableOptions, GetZonesOptions, InputCapture,
    ReleaseOptions, SetPointerBarriersOptions, StartOptions, ZonesChanged,
};
use futures_util::{FutureExt, StreamExt};
use oink_foundation::Point;
use oink_foundation::input::{
    CaptureMode, CapturedEvent, Disposition, InputEvent, KeyCode, MouseButton, ScrollPhase,
    ScrollUnit, SourceKind,
};
use reis::{ei, event::DeviceCapability, event::EiEvent};
use tokio::sync::{Notify, mpsc as tokio_mpsc};

use super::{
    PORTAL_CALL_TIMEOUT, ReconnectBackoff, SharedState, portal_call, portal_session_connection,
    portal_start_timeout,
};
use super::activation::{resolve_crossing, synthesize_crossing};
use super::barriers::{BarrierSpec, ZoneRect, compute_barriers};
use super::keymap;
use crate::capture_loop::CaptureLoop;
use crate::{EventHandler, InputError};

#[derive(Debug)]
pub(crate) enum CaptureCommand {
    SetMode(CaptureMode),
    RestoreLocal(Point),
    Stop,
}

#[derive(Debug)]
pub(crate) struct CaptureHandle {
    tx: tokio_mpsc::UnboundedSender<CaptureCommand>,
    stop: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl CaptureHandle {
    pub(crate) fn send(&self, cmd: CaptureCommand) -> Result<(), InputError> {
        self.tx
            .send(cmd)
            .map_err(|_| InputError::Platform("capture loop is not running".into()))
    }

    pub(crate) fn stop(mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.tx.send(CaptureCommand::Stop);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

enum CaptureTarget {
    Loop(Box<dyn CaptureLoop>),
    Handler(EventHandler),
}

fn session_matches(sess: &ashpd::desktop::Session<InputCapture>, sig_path: &str) -> bool {
    let dbg = format!("{sess:?}");
    dbg.strip_prefix("Session(\"")
        .and_then(|s| s.strip_suffix("\")"))
        .is_some_and(|p| p == sig_path)
}

pub(crate) fn start_with_handler(
    handler: EventHandler,
    shared: Arc<SharedState>,
) -> Result<CaptureHandle, InputError> {
    spawn_capture(CaptureTarget::Handler(handler), shared)
}

pub(crate) fn start_with_loop(
    owner: Box<dyn CaptureLoop>,
    shared: Arc<SharedState>,
) -> Result<CaptureHandle, InputError> {
    spawn_capture(CaptureTarget::Loop(owner), shared)
}

fn spawn_capture(
    target: CaptureTarget,
    shared: Arc<SharedState>,
) -> Result<CaptureHandle, InputError> {
    let (cmd_tx, cmd_rx) = tokio_mpsc::unbounded_channel();
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), InputError>>(1);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);

    let join = std::thread::Builder::new()
        .name("oink-input-capture".into())
        .spawn(move || {
            let _ = oink_foundation::realtime::apply(
                oink_foundation::realtime::ThreadRole::Input,
                oink_foundation::realtime::Tier::Realtime,
            );
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = ready_tx.send(Err(InputError::Platform(format!(
                        "failed to build capture tokio runtime: {e}"
                    ))));
                    return;
                }
            };
            let local = tokio::task::LocalSet::new();
            local.block_on(&rt, async move {
                run_capture_loop(target, shared, cmd_rx, stop_flag, ready_tx).await;
            });
        })
        .map_err(|e| InputError::Platform(format!("failed to spawn capture thread: {e}")))?;

    match ready_rx.recv() {
        Ok(Ok(())) => Ok(CaptureHandle {
            tx: cmd_tx,
            stop,
            join: Some(join),
        }),
        Ok(Err(e)) => {
            let _ = join.join();
            Err(e)
        }
        Err(_) => {
            let _ = join.join();
            Err(InputError::Platform("capture thread stopped during startup".into()))
        }
    }
}

struct PortalSession {
    conn: ashpd::zbus::Connection,
    proxy: InputCapture,
    session: ashpd::desktop::Session<InputCapture>,
    zones: Vec<ZoneRect>,
    zone_set: u32,
    barriers: Vec<BarrierSpec>,
    connection: reis::event::Connection,
    ei_events: reis::tokio::EiConvertEventStream,
}

enum PortalMsg {
    Ready(Box<PortalSession>),
    Unavailable(String),
}

enum PortalSignal {
    Activated(Activated),
    Deactivated(Deactivated),
    Disabled(Disabled),
    ZonesChanged(ZonesChanged),
}

fn spawn_signal_forwarder(
    conn: ashpd::zbus::Connection,
    sig_tx: tokio_mpsc::UnboundedSender<PortalSignal>,
) -> tokio::task::JoinHandle<()> {
    tokio::task::spawn_local(async move {
        let Ok(sig_proxy) = InputCapture::with_connection(conn).await else {
            return;
        };
        let (Ok(mut s_act), Ok(mut s_deact), Ok(mut s_dis), Ok(mut s_zones)) = (
            sig_proxy.receive_activated().await,
            sig_proxy.receive_deactivated().await,
            sig_proxy.receive_disabled().await,
            sig_proxy.receive_zones_changed().await,
        ) else {
            return;
        };
        loop {
            tokio::select! {
                Some(sig) = s_act.next() => {
                    if sig_tx.send(PortalSignal::Activated(sig)).is_err() { break; }
                }
                Some(sig) = s_deact.next() => {
                    if sig_tx.send(PortalSignal::Deactivated(sig)).is_err() { break; }
                }
                Some(sig) = s_dis.next() => {
                    if sig_tx.send(PortalSignal::Disabled(sig)).is_err() { break; }
                }
                Some(sig) = s_zones.next() => {
                    if sig_tx.send(PortalSignal::ZonesChanged(sig)).is_err() { break; }
                }
                else => break,
            }
        }
    })
}

fn token_path() -> std::path::PathBuf {
    oink_foundation::paths::data_dir().join("linux-input-capture.token")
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

async fn close_capture_session(sess: ashpd::desktop::Session<InputCapture>) {
    let _ = tokio::time::timeout(Duration::from_secs(2), sess.close()).await;
}

async fn release_activation(p: &PortalSession, act_id: u32, cursor: Point) {
    let pos = clamp_in_zones(&p.zones, cursor);
    let _ = tokio::time::timeout(
        PORTAL_CALL_TIMEOUT,
        p.proxy.release(
            &p.session,
            ReleaseOptions::default()
                .set_activation_id(act_id)
                .set_cursor_position((pos.x, pos.y)),
        ),
    )
    .await;
}

async fn setup_portal_session(
    conn: &ashpd::zbus::Connection,
    proxy: &InputCapture,
    session: &ashpd::desktop::Session<InputCapture>,
    started: bool,
    stored_token: Option<String>,
) -> Result<(Vec<ZoneRect>, u32, Vec<BarrierSpec>, reis::event::Connection, reis::tokio::EiConvertEventStream), String> {
    let caps = Capabilities::KEYBOARD | Capabilities::POINTER;
    if started {
        let has_token = stored_token.is_some();
        let opts = StartOptions::default()
            .set_capabilities(caps)
            .set_persist_mode(PersistMode::ExplicitlyRevoked)
            .set_restore_token(stored_token);
        let req = portal_call(
            portal_start_timeout(has_token),
            "InputCapture::start",
            proxy.start(session, None, opts),
        )
        .await?;
        let resp = req
            .response()
            .map_err(|e| format!("InputCapture::start rejected: {e}"))?;
        if let Some(tok) = resp.restore_token() {
            save_token(tok);
        }
    }

    let fd = portal_call(
        PORTAL_CALL_TIMEOUT,
        "InputCapture::connect_to_eis",
        proxy.connect_to_eis(session, ConnectToEISOptions::default()),
    )
    .await?;
    let stream = UnixStream::from(fd);
    let ei_ctx = ei::Context::new(stream).map_err(|e| format!("ei::Context::new failed: {e}"))?;
    let (connection, ei_events) = portal_call(
        PORTAL_CALL_TIMEOUT,
        "InputCapture EIS handshake",
        ei_ctx.handshake_tokio("oink-capture", ei::handshake::ContextType::Receiver),
    )
    .await?;

    let zones_resp = portal_call(
        PORTAL_CALL_TIMEOUT,
        "InputCapture::zones",
        proxy.zones(session, GetZonesOptions::default()),
    )
    .await?
    .response()
    .map_err(|e| format!("InputCapture::zones response failed: {e}"))?;
    let zones: Vec<ZoneRect> = zones_resp
        .regions()
        .iter()
        .filter_map(ZoneRect::from_region)
        .collect();
    let zone_set = zones_resp.zone_set();
    let barriers = apply_barriers(proxy, session, &zones, zone_set).await?;
    let _ = conn;
    Ok((zones, zone_set, barriers, connection, ei_events))
}

async fn connect_portal() -> Result<PortalSession, String> {
    let conn = portal_session_connection().await?;
    let proxy = portal_call(
        PORTAL_CALL_TIMEOUT,
        "InputCapture portal proxy",
        InputCapture::with_connection(conn.clone()),
    )
    .await?;
    let caps = Capabilities::KEYBOARD | Capabilities::POINTER;
    let stored_token = read_token();
    let has_token = stored_token.is_some();

    let (session, needs_start) = match tokio::time::timeout(
        PORTAL_CALL_TIMEOUT,
        proxy.create_session2(CreateSession2Options::default()),
    )
    .await
    {
        Ok(Ok(sess)) => (sess, true),
        Ok(Err(ashpd::Error::RequiresVersion(_, _))) => {
            let opts = CreateSessionOptions::default().set_capabilities(caps);
            let (sess, _avail) = portal_call(
                portal_start_timeout(has_token),
                "InputCapture::create_session",
                proxy.create_session(None, opts),
            )
            .await?;
            (sess, false)
        }
        Ok(Err(e)) => return Err(format!("InputCapture::create_session2 failed: {e}")),
        Err(_) => return Err("InputCapture::create_session2 timed out".into()),
    };

    match setup_portal_session(&conn, &proxy, &session, needs_start, stored_token).await {
        Ok((zones, zone_set, barriers, connection, ei_events)) => Ok(PortalSession {
            conn,
            proxy,
            session,
            zones,
            zone_set,
            barriers,
            connection,
            ei_events,
        }),
        Err(err) => {
            close_capture_session(session).await;
            Err(err)
        }
    }
}

async fn apply_barriers(
    proxy: &InputCapture,
    session: &ashpd::desktop::Session<InputCapture>,
    zones: &[ZoneRect],
    zone_set: u32,
) -> Result<Vec<BarrierSpec>, String> {
    let mut specs = compute_barriers(zones);
    let portal_barriers: Vec<_> = specs.iter().map(|b| b.to_portal()).collect();
    let resp = tokio::time::timeout(
        PORTAL_CALL_TIMEOUT,
        proxy.set_pointer_barriers(
            session,
            &portal_barriers,
            zone_set,
            SetPointerBarriersOptions::default(),
        ),
    )
    .await
    .map_err(|_| "SetPointerBarriers timed out".to_owned())?
    .map_err(|e| format!("SetPointerBarriers failed: {e}"))?
    .response()
    .map_err(|e| format!("SetPointerBarriers response failed: {e}"))?;

    let failed: HashSet<_> = resp.failed_barriers().iter().copied().collect();
    if !failed.is_empty() {
        tracing::warn!(count = failed.len(), "some InputCapture pointer barriers were rejected");
        specs.retain(|b| !failed.contains(&b.id));
    }
    Ok(specs)
}

fn clamp_in_zones(zones: &[ZoneRect], p: Point) -> Point {
    if let Some(best) = zones.iter().min_by(|a, b| {
        let dist = |z: &ZoneRect| {
            let cx = p.x.clamp(f64::from(z.x), f64::from(z.right() - 1));
            let cy = p.y.clamp(f64::from(z.y), f64::from(z.bottom() - 1));
            (p.x - cx).hypot(p.y - cy)
        };
        dist(a).total_cmp(&dist(b))
    }) {
        Point::new(
            p.x.clamp(f64::from(best.x + 1), f64::from(best.right().saturating_sub(2)).max(f64::from(best.x))),
            p.y.clamp(f64::from(best.y + 1), f64::from(best.bottom().saturating_sub(2)).max(f64::from(best.y))),
        )
    } else {
        p
    }
}

struct TargetDriver {
    target: CaptureTarget,
    capturing: bool,
    stopped: bool,
    seen_initial_attach: bool,
    wake_pending: Arc<AtomicBool>,
}

impl TargetDriver {
    fn new(mut target: CaptureTarget, notify: Arc<Notify>) -> Self {
        let wake_pending = Arc::new(AtomicBool::new(true));
        let initial_req = match &mut target {
            CaptureTarget::Loop(owner) => {
                let pending = Arc::clone(&wake_pending);
                owner.set_wake(Arc::new(move || {
                    pending.store(true, Ordering::Release);
                    notify.notify_one();
                }));
                false
            }
            CaptureTarget::Handler(_) => true,
        };
        Self {
            target,
            capturing: initial_req,
            stopped: false,
            seen_initial_attach: false,
            wake_pending,
        }
    }

    fn poll(&mut self, portal_ready: bool) -> (Option<Instant>, bool, bool) {
        match &mut self.target {
            CaptureTarget::Loop(owner) => {
                let due = owner.poll(Instant::now());
                if owner.stopped() {
                    self.stopped = true;
                    return (None, false, false);
                }
                let req = owner.capture_requested();
                let attached = req && portal_ready && !self.capturing;
                let detached = !req && self.capturing;
                if attached {
                    self.capturing = true;
                    self.seen_initial_attach = true;
                    owner.capture_available(true);
                } else if detached {
                    self.capturing = false;
                    owner.capture_detached();
                } else if portal_ready && req && !self.seen_initial_attach {
                    self.seen_initial_attach = true;
                    owner.capture_available(true);
                }
                (due, attached, detached)
            }
            CaptureTarget::Handler(_) => (None, false, false),
        }
    }

    fn set_portal_available(&mut self, available: bool) {
        if let CaptureTarget::Loop(owner) = &mut self.target {
            owner.capture_available(available);
        }
    }

    fn emit(&mut self, event: &CapturedEvent) -> Disposition {
        let _scope = crate::source_time::CaptureScope::entry();
        match &mut self.target {
            CaptureTarget::Loop(owner) => owner.event(event),
            CaptureTarget::Handler(h) => h(event),
        }
    }

    fn pointer_stayed_local(&self, last_disp: Disposition, remote_mode: bool) -> bool {
        if remote_mode {
            return false;
        }
        match &self.target {
            CaptureTarget::Loop(owner) => owner.pointer_holder(),
            CaptureTarget::Handler(_) => last_disp == Disposition::Pass,
        }
    }
}

fn spawn_portal_connect(
    portal_tx: &tokio_mpsc::UnboundedSender<PortalMsg>,
    backoff: &mut ReconnectBackoff,
) {
    if std::env::var_os("WAYLAND_DISPLAY").is_none() {
        let _ = portal_tx.send(PortalMsg::Unavailable("WAYLAND_DISPLAY not set".into()));
        return;
    }
    if !backoff.begin_attempt() {
        return;
    }
    let tx = portal_tx.clone();
    tokio::task::spawn_local(async move {
        match connect_portal().await {
            Ok(p) => {
                let _ = tx.send(PortalMsg::Ready(Box::new(p)));
            }
            Err(err) => {
                let _ = tx.send(PortalMsg::Unavailable(err));
            }
        }
    });
}

fn reset_portal_session(
    portal: &mut Option<PortalSession>,
    signal_task: &mut Option<tokio::task::JoinHandle<()>>,
    portal_enabled: &mut bool,
    active_activation: &mut Option<u32>,
    local_mode_remote: &mut bool,
    driver: &mut TargetDriver,
    held_keys: &mut HashSet<KeyCode>,
    held_buttons: &mut HashSet<MouseButton>,
    epoch_origin: Instant,
) {
    if let Some(task) = signal_task.take() {
        task.abort();
    }
    *portal = None;
    *portal_enabled = false;
    *active_activation = None;
    *local_mode_remote = false;
    release_held_local(driver, held_keys, held_buttons, epoch_origin);
    driver.wake_pending.store(true, Ordering::Release);
    driver.set_portal_available(false);
}

async fn run_capture_loop(
    target: CaptureTarget,
    shared: Arc<SharedState>,
    mut cmd_rx: tokio_mpsc::UnboundedReceiver<CaptureCommand>,
    stop_flag: Arc<AtomicBool>,
    ready_tx: mpsc::SyncSender<Result<(), InputError>>,
) {
    let notify = Arc::new(Notify::new());
    let mut driver = TargetDriver::new(target, Arc::clone(&notify));
    let mut portal: Option<PortalSession> = None;
    let mut signal_task: Option<tokio::task::JoinHandle<()>> = None;
    let mut active_activation: Option<u32> = None;
    let mut held_keys: HashSet<KeyCode> = HashSet::new();
    let mut held_buttons: HashSet<MouseButton> = HashSet::new();
    let mut portal_enabled = false;
    let mut local_mode_remote = false;
    let epoch_origin = Instant::now();
    let mut backoff = ReconnectBackoff::new();

    let (mut due, _, _) = driver.poll(false);
    driver.wake_pending.store(false, Ordering::Release);
    shared.set_capture_active(true);
    let _ = ready_tx.send(Ok(()));

    let (portal_tx, mut portal_rx) = tokio_mpsc::unbounded_channel::<PortalMsg>();
    spawn_portal_connect(&portal_tx, &mut backoff);

    let (sig_tx, mut sig_rx) = tokio_mpsc::unbounded_channel::<PortalSignal>();

    while !stop_flag.load(Ordering::Acquire) && !driver.stopped {
        let should_poll = driver.wake_pending.swap(false, Ordering::AcqRel)
            || due.is_some_and(|d| Instant::now() >= d);
        if should_poll {
            let _ = notify.notified().now_or_never();
            let (next_due, attached, detached) = driver.poll(portal.is_some());
            due = next_due;
            if driver.stopped {
                break;
            }
            let mut enable_failed = false;
            if let Some(p) = portal.as_ref() {
                if attached || (driver.capturing && !portal_enabled) {
                    match tokio::time::timeout(
                        PORTAL_CALL_TIMEOUT,
                        p.proxy.enable(&p.session, EnableOptions::default()),
                    )
                    .await
                    {
                        Ok(Ok(())) => {
                            portal_enabled = true;
                        }
                        Ok(Err(e)) => {
                            tracing::warn!(%e, "InputCapture::enable failed; scheduling reconnect");
                            enable_failed = true;
                        }
                        Err(_) => {
                            tracing::warn!("InputCapture::enable timed out; scheduling reconnect");
                            enable_failed = true;
                        }
                    }
                } else if detached && portal_enabled {
                    if let Some(act_id) = active_activation.take() {
                        release_activation(p, act_id, shared.cursor()).await;
                    }
                    let _ = tokio::time::timeout(
                        PORTAL_CALL_TIMEOUT,
                        p.proxy.disable(&p.session, DisableOptions::default()),
                    )
                    .await;
                    portal_enabled = false;
                    local_mode_remote = false;
                    release_held_local(&mut driver, &mut held_keys, &mut held_buttons, epoch_origin);
                }
            }
            if enable_failed {
                if let Some(dead) = portal.take() {
                    close_capture_session(dead.session).await;
                }
                reset_portal_session(
                    &mut portal,
                    &mut signal_task,
                    &mut portal_enabled,
                    &mut active_activation,
                    &mut local_mode_remote,
                    &mut driver,
                    &mut held_keys,
                    &mut held_buttons,
                    epoch_origin,
                );
                backoff.schedule_immediate_reconnect(tokio::time::Instant::now());
            }
        }

        let sleep_fut = async {
            match due {
                Some(deadline) => {
                    tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                }
                None => std::future::pending::<()>().await,
            }
        };

        let reconnect_fut = async {
            match backoff.deadline() {
                Some(deadline) => {
                    tokio::time::sleep_until(deadline).await;
                }
                None => std::future::pending::<()>().await,
            }
        };

        let next_ei = async {
            if let Some(p) = portal.as_mut() {
                p.ei_events.next().await
            } else {
                std::future::pending().await
            }
        };

        tokio::select! {
            _ = notify.notified() => {}
            _ = sleep_fut => {
                driver.wake_pending.store(true, Ordering::Release);
            }
            _ = reconnect_fut => {
                spawn_portal_connect(&portal_tx, &mut backoff);
            }
            Some(msg) = portal_rx.recv() => {
                driver.wake_pending.store(true, Ordering::Release);
                match msg {
                    PortalMsg::Ready(p) => {
                        if let Some(old) = portal.take() {
                            close_capture_session(old.session).await;
                        }
                        if let Some(old_sig) = signal_task.take() {
                            old_sig.abort();
                        }
                        signal_task = Some(spawn_signal_forwarder(p.conn.clone(), sig_tx.clone()));
                        backoff.mark_connected();
                        portal = Some(*p);
                        let (next_due, _, _) = driver.poll(true);
                        due = next_due;
                        if let Some(p) = portal.as_ref()
                            && driver.capturing
                        {
                            match tokio::time::timeout(
                                PORTAL_CALL_TIMEOUT,
                                p.proxy.enable(&p.session, EnableOptions::default()),
                            )
                            .await
                            {
                                Ok(Ok(())) => {
                                    portal_enabled = true;
                                    driver.set_portal_available(true);
                                }
                                Ok(Err(e)) => {
                                    tracing::warn!(%e, "InputCapture::enable failed on connect; scheduling reconnect");
                                    if let Some(dead) = portal.take() {
                                        close_capture_session(dead.session).await;
                                    }
                                    reset_portal_session(
                                        &mut portal,
                                        &mut signal_task,
                                        &mut portal_enabled,
                                        &mut active_activation,
                                        &mut local_mode_remote,
                                        &mut driver,
                                        &mut held_keys,
                                        &mut held_buttons,
                                        epoch_origin,
                                    );
                                    backoff.schedule_after_failure(tokio::time::Instant::now());
                                }
                                Err(_) => {
                                    tracing::warn!("InputCapture::enable timed out on connect; scheduling reconnect");
                                    if let Some(dead) = portal.take() {
                                        close_capture_session(dead.session).await;
                                    }
                                    reset_portal_session(
                                        &mut portal,
                                        &mut signal_task,
                                        &mut portal_enabled,
                                        &mut active_activation,
                                        &mut local_mode_remote,
                                        &mut driver,
                                        &mut held_keys,
                                        &mut held_buttons,
                                        epoch_origin,
                                    );
                                    backoff.schedule_after_failure(tokio::time::Instant::now());
                                }
                            }
                        }
                    }
                    PortalMsg::Unavailable(err) => {
                        driver.set_portal_available(false);
                        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
                            let delay = backoff.schedule_after_failure(tokio::time::Instant::now());
                            tracing::warn!(
                                reason = %err,
                                retry_secs = delay.as_secs(),
                                "Linux InputCapture portal inactive; scheduling reconnect"
                            );
                        } else {
                            tracing::info!(reason = %err, "Linux InputCapture portal inactive");
                        }
                    }
                }
            }
            Some(cmd) = cmd_rx.recv() => {
                driver.wake_pending.store(true, Ordering::Release);
                match cmd {
                    CaptureCommand::Stop => break,
                    CaptureCommand::SetMode(mode) => {
                        match mode {
                            CaptureMode::Remote { .. } => {
                                local_mode_remote = true;
                            }
                            CaptureMode::Local => {
                                local_mode_remote = false;
                                if let Some(act_id) = active_activation.take()
                                    && let Some(p) = portal.as_ref()
                                {
                                    release_activation(p, act_id, shared.cursor()).await;
                                }
                                // Wayland InputCapture stops reporting keyboard/button ups
                                // as soon as focus returns locally; release any held inputs
                                // immediately so modifiers/keys cannot stick on the peer.
                                release_held_local(
                                    &mut driver,
                                    &mut held_keys,
                                    &mut held_buttons,
                                    epoch_origin,
                                );
                            }
                        }
                    }
                    CaptureCommand::RestoreLocal(at) => {
                        shared.set_cursor(at);
                        local_mode_remote = false;
                        if let Some(act_id) = active_activation.take()
                            && let Some(p) = portal.as_ref()
                        {
                            release_activation(p, act_id, at).await;
                        }
                        release_held_local(
                            &mut driver,
                            &mut held_keys,
                            &mut held_buttons,
                            epoch_origin,
                        );
                    }
                }
            }
            Some(sig) = sig_rx.recv() => {
                driver.wake_pending.store(true, Ordering::Release);
                match sig {
                    PortalSignal::Activated(sig) => {
                        let Some(p) = portal.as_ref() else { continue };
                        if !session_matches(&p.session, sig.session_handle().as_str()) {
                            continue;
                        }
                        let Some(act_id) = sig.activation_id() else { continue };
                        if !driver.capturing {
                            release_activation(p, act_id, shared.cursor()).await;
                            continue;
                        }
                        if let Some(crossing) = resolve_crossing(
                            sig.cursor_position(),
                            sig.barrier_id(),
                            &p.barriers,
                            &p.zones,
                        ) {
                            shared.set_cursor(crossing.clamped_cursor);
                            let now_us = epoch_origin.elapsed().as_micros() as u64;
                            let [prime, step] = synthesize_crossing(crossing, now_us);
                            let d0 = driver.emit(&prime);
                            let d1 = driver.emit(&step);
                            if driver.pointer_stayed_local(d1.max_swallow(d0), local_mode_remote) {
                                let pos = clamp_in_zones(&p.zones, crossing.clamped_cursor);
                                let _ = p.proxy.release(
                                    &p.session,
                                    ReleaseOptions::default()
                                        .set_activation_id(act_id)
                                        .set_cursor_position((pos.x, pos.y)),
                                ).await;
                            } else {
                                active_activation = Some(act_id);
                                local_mode_remote = true;
                            }
                        } else {
                            let pos = clamp_in_zones(&p.zones, shared.cursor());
                            let _ = p.proxy.release(
                                &p.session,
                                ReleaseOptions::default()
                                    .set_activation_id(act_id)
                                    .set_cursor_position((pos.x, pos.y)),
                            ).await;
                        }
                    }
                    PortalSignal::Deactivated(sig) => {
                        if let Some(p) = portal.as_ref()
                            && session_matches(&p.session, sig.session_handle().as_str())
                            && sig.activation_id().is_none_or(|id| Some(id) == active_activation)
                        {
                            active_activation = None;
                            local_mode_remote = false;
                            release_held_local(&mut driver, &mut held_keys, &mut held_buttons, epoch_origin);
                        }
                    }
                    PortalSignal::Disabled(sig) => {
                        if let Some(p) = portal.as_ref()
                            && session_matches(&p.session, sig.session_handle().as_str())
                        {
                            portal_enabled = false;
                            active_activation = None;
                            local_mode_remote = false;
                            release_held_local(&mut driver, &mut held_keys, &mut held_buttons, epoch_origin);
                            driver.set_portal_available(false);
                        }
                    }
                    PortalSignal::ZonesChanged(sig) => {
                        if let Some(p) = portal.as_mut()
                            && session_matches(&p.session, sig.session_handle().as_str())
                            && let Ok(Ok(req)) = tokio::time::timeout(
                                PORTAL_CALL_TIMEOUT,
                                p.proxy.zones(&p.session, GetZonesOptions::default()),
                            )
                            .await
                            && let Ok(zones_resp) = req.response()
                        {
                            p.zones = zones_resp.regions().iter().filter_map(ZoneRect::from_region).collect();
                            p.zone_set = zones_resp.zone_set();
                            if let Ok(barriers) = apply_barriers(&p.proxy, &p.session, &p.zones, p.zone_set).await {
                                p.barriers = barriers;
                            }
                            if driver.capturing {
                                portal_enabled = matches!(
                                    tokio::time::timeout(
                                        PORTAL_CALL_TIMEOUT,
                                        p.proxy.enable(&p.session, EnableOptions::default()),
                                    )
                                    .await,
                                    Ok(Ok(()))
                                );
                            }
                        }
                    }
                }
            }
            maybe_ei = next_ei => {
                let Some(Ok(ev)) = maybe_ei else {
                    if let Some(dead) = portal.take() {
                        tracing::warn!("InputCapture EIS stream closed; scheduling reconnect");
                        close_capture_session(dead.session).await;
                        reset_portal_session(
                            &mut portal,
                            &mut signal_task,
                            &mut portal_enabled,
                            &mut active_activation,
                            &mut local_mode_remote,
                            &mut driver,
                            &mut held_keys,
                            &mut held_buttons,
                            epoch_origin,
                        );
                        backoff.schedule_immediate_reconnect(tokio::time::Instant::now());
                    }
                    continue;
                };
                let active = active_activation.is_some();
                let mut pending_motion: Option<(f64, f64, u64)> = None;
                let mut stream_closed = false;
                if let Some(p) = portal.as_mut() {
                    let conn = &p.connection;
                    let ei_events = &mut p.ei_events;
                    handle_batched_ei_event(
                        &ev,
                        &mut pending_motion,
                        Some(conn),
                        &mut driver,
                        &mut held_keys,
                        &mut held_buttons,
                        active,
                        epoch_origin,
                    );
                    for _ in 0..256 {
                        match ei_events.next().now_or_never() {
                            Some(Some(Ok(next_ev))) => {
                                handle_batched_ei_event(
                                    &next_ev,
                                    &mut pending_motion,
                                    Some(conn),
                                    &mut driver,
                                    &mut held_keys,
                                    &mut held_buttons,
                                    active,
                                    epoch_origin,
                                );
                            }
                            Some(Some(Err(_)) | None) => {
                                stream_closed = true;
                                break;
                            }
                            None => break,
                        }
                    }
                }
                flush_pending_motion(&mut pending_motion, &mut driver);
                if stream_closed {
                    tracing::warn!("InputCapture EIS stream closed; scheduling reconnect");
                    if let Some(dead) = portal.take() {
                        close_capture_session(dead.session).await;
                    }
                    reset_portal_session(
                        &mut portal,
                        &mut signal_task,
                        &mut portal_enabled,
                        &mut active_activation,
                        &mut local_mode_remote,
                        &mut driver,
                        &mut held_keys,
                        &mut held_buttons,
                        epoch_origin,
                    );
                    backoff.schedule_immediate_reconnect(tokio::time::Instant::now());
                }
            }
        }
    }

    if let Some(task) = signal_task.take() {
        task.abort();
    }
    if let Some(p) = portal.take() {
        if let Some(act_id) = active_activation.take() {
            let pos = clamp_in_zones(&p.zones, shared.cursor());
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                p.proxy.release(
                    &p.session,
                    ReleaseOptions::default()
                        .set_activation_id(act_id)
                        .set_cursor_position((pos.x, pos.y)),
                ),
            )
            .await;
        }
        if portal_enabled {
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                p.proxy.disable(&p.session, DisableOptions::default()),
            )
            .await;
        }
        close_capture_session(p.session).await;
    }
    shared.set_capture_active(false);
}

trait DispositionExt {
    fn max_swallow(self, other: Self) -> Self;
}

impl DispositionExt for Disposition {
    fn max_swallow(self, other: Self) -> Self {
        if self == Disposition::Swallow || other == Disposition::Swallow {
            Disposition::Swallow
        } else {
            Disposition::Pass
        }
    }
}

fn release_held_local(
    driver: &mut TargetDriver,
    held_keys: &mut HashSet<KeyCode>,
    held_buttons: &mut HashSet<MouseButton>,
    epoch: Instant,
) {
    let now_us = epoch.elapsed().as_micros() as u64;
    for code in held_keys.drain() {
        let ev = CapturedEvent {
            physical: false,
            event: InputEvent::Key {
                code,
                pressed: false,
            },
            source: SourceKind::Keyboard,
            time_us: now_us,
            cursor: None,
        };
        let _ = driver.emit(&ev);
    }
    for button in held_buttons.drain() {
        let ev = CapturedEvent {
            physical: false,
            event: InputEvent::Button {
                button,
                pressed: false,
            },
            source: SourceKind::Mouse,
            time_us: now_us,
            cursor: None,
        };
        let _ = driver.emit(&ev);
    }
}

fn emit_pointer_motion(driver: &mut TargetDriver, dx: f64, dy: f64, time_us: u64) {
    if dx != 0.0 || dy != 0.0 {
        // Wayland EIS InputCapture provides a single relative motion stream; mirror
        // macOS/Windows by feeding RawPointerDelta so game mode can forward RelativeMotion.
        let raw = CapturedEvent {
            physical: true,
            event: InputEvent::RawPointerDelta { dx, dy },
            source: SourceKind::Mouse,
            time_us,
            cursor: None,
        };
        let _ = driver.emit(&raw);
    }
    let ce = CapturedEvent {
        physical: true,
        event: InputEvent::PointerDelta { dx, dy },
        source: SourceKind::Mouse,
        time_us,
        cursor: None,
    };
    let _ = driver.emit(&ce);
}

fn flush_pending_motion(pending_motion: &mut Option<(f64, f64, u64)>, driver: &mut TargetDriver) {
    if let Some((dx, dy, time_us)) = pending_motion.take() {
        emit_pointer_motion(driver, dx, dy, time_us);
    }
}

fn handle_batched_ei_event(
    ev: &EiEvent,
    pending_motion: &mut Option<(f64, f64, u64)>,
    connection: Option<&reis::event::Connection>,
    driver: &mut TargetDriver,
    held_keys: &mut HashSet<KeyCode>,
    held_buttons: &mut HashSet<MouseButton>,
    active: bool,
    epoch_origin: Instant,
) {
    match ev {
        EiEvent::PointerMotion(evt) if active => {
            let (dx, dy) = (f64::from(evt.dx), f64::from(evt.dy));
            let now_us = epoch_origin.elapsed().as_micros() as u64;
            match pending_motion {
                Some((acc_dx, acc_dy, acc_time)) => {
                    *acc_dx += dx;
                    *acc_dy += dy;
                    *acc_time = now_us;
                }
                None => {
                    *pending_motion = Some((dx, dy, now_us));
                }
            }
        }
        EiEvent::Frame(_) => {}
        _ => {
            flush_pending_motion(pending_motion, driver);
            handle_ei_event(ev, connection, driver, held_keys, held_buttons, active, epoch_origin);
        }
    }
}

fn handle_ei_event(
    ev: &EiEvent,
    connection: Option<&reis::event::Connection>,
    driver: &mut TargetDriver,
    held_keys: &mut HashSet<KeyCode>,
    held_buttons: &mut HashSet<MouseButton>,
    active: bool,
    epoch_origin: Instant,
) {
    let now_us = epoch_origin.elapsed().as_micros() as u64;
    match ev {
        EiEvent::SeatAdded(evt) => {
            evt.seat.bind_capabilities(
                DeviceCapability::Pointer
                    | DeviceCapability::Keyboard
                    | DeviceCapability::Scroll
                    | DeviceCapability::Button,
            );
            if let Some(conn) = connection {
                let _ = conn.flush();
            }
        }
        EiEvent::PointerMotion(evt) if active => {
            emit_pointer_motion(driver, f64::from(evt.dx), f64::from(evt.dy), now_us);
        }
        EiEvent::Button(evt) if active => {
            let Some(button) = keymap::evdev_to_button(evt.button) else {
                return;
            };
            let pressed = evt.state == ei::button::ButtonState::Press;
            if pressed {
                held_buttons.insert(button);
            } else {
                held_buttons.remove(&button);
            }
            let ce = CapturedEvent {
                physical: true,
                event: InputEvent::Button { button, pressed },
                source: SourceKind::Mouse,
                time_us: now_us,
                cursor: None,
            };
            let _ = driver.emit(&ce);
        }
        EiEvent::ScrollDiscrete(evt) if active => {
            let nx = -f64::from(evt.discrete_dx) / 120.0;
            let ny = -f64::from(evt.discrete_dy) / 120.0;
            if nx == 0.0 && ny == 0.0 {
                return;
            }
            let ce = CapturedEvent {
                physical: true,
                event: InputEvent::Scroll {
                    dx: nx,
                    dy: ny,
                    unit: ScrollUnit::Line,
                    phase: ScrollPhase::None,
                    wheel_steps: Some(Point::new(nx, ny)),
                },
                source: SourceKind::Mouse,
                time_us: now_us,
                cursor: None,
            };
            let _ = driver.emit(&ce);
        }
        EiEvent::ScrollDelta(evt) if active => {
            let dx = -f64::from(evt.dx);
            let dy = -f64::from(evt.dy);
            if dx == 0.0 && dy == 0.0 {
                return;
            }
            let ce = CapturedEvent {
                physical: true,
                event: InputEvent::Scroll {
                    dx,
                    dy,
                    unit: ScrollUnit::Pixel,
                    phase: ScrollPhase::Changed,
                    wheel_steps: None,
                },
                source: SourceKind::Touchpad,
                time_us: now_us,
                cursor: None,
            };
            let _ = driver.emit(&ce);
        }
        EiEvent::ScrollStop(evt) if active => {
            if evt.x || evt.y {
                let ce = CapturedEvent {
                    physical: true,
                    event: InputEvent::Scroll {
                        dx: 0.0,
                        dy: 0.0,
                        unit: ScrollUnit::Pixel,
                        phase: ScrollPhase::Ended,
                        wheel_steps: None,
                    },
                    source: SourceKind::Touchpad,
                    time_us: now_us,
                    cursor: None,
                };
                let _ = driver.emit(&ce);
            }
        }
        EiEvent::ScrollCancel(evt) if active => {
            if evt.x || evt.y {
                let ce = CapturedEvent {
                    physical: true,
                    event: InputEvent::Scroll {
                        dx: 0.0,
                        dy: 0.0,
                        unit: ScrollUnit::Pixel,
                        phase: ScrollPhase::Cancelled,
                        wheel_steps: None,
                    },
                    source: SourceKind::Touchpad,
                    time_us: now_us,
                    cursor: None,
                };
                let _ = driver.emit(&ce);
            }
        }
        EiEvent::KeyboardKey(evt) if active => {
            let Some(code) = keymap::evdev_to_hid(evt.key) else {
                return;
            };
            let pressed = evt.state == ei::keyboard::KeyState::Press;
            if pressed {
                held_keys.insert(code);
            } else {
                held_keys.remove(&code);
            }
            let ce = CapturedEvent {
                physical: true,
                event: InputEvent::Key { code, pressed },
                source: SourceKind::Keyboard,
                time_us: now_us,
                cursor: None,
            };
            let _ = driver.emit(&ce);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn pointer_motion_emits_raw_and_pointer_deltas_in_order() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_cb = Arc::clone(&seen);
        let notify = Arc::new(Notify::new());
        let handler: EventHandler = Arc::new(move |ev| {
            seen_cb.lock().unwrap().push(ev.clone());
            Disposition::Swallow
        });
        let mut driver = TargetDriver::new(CaptureTarget::Handler(handler), notify);

        let mut pending = Some((12.5, -4.25, 99_000));
        flush_pending_motion(&mut pending, &mut driver);
        assert!(pending.is_none());

        let events = seen.lock().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[0].event,
            InputEvent::RawPointerDelta { dx: 12.5, dy: -4.25 }
        );
        assert_eq!(
            events[1].event,
            InputEvent::PointerDelta { dx: 12.5, dy: -4.25 }
        );
        assert_eq!(events[0].time_us, 99_000);
        assert_eq!(events[1].time_us, 99_000);
        assert!(events[0].physical && events[1].physical);
    }

    #[test]
    fn zero_pointer_motion_skips_raw_delta() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_cb = Arc::clone(&seen);
        let notify = Arc::new(Notify::new());
        let handler: EventHandler = Arc::new(move |ev| {
            seen_cb.lock().unwrap().push(ev.clone());
            Disposition::Swallow
        });
        let mut driver = TargetDriver::new(CaptureTarget::Handler(handler), notify);

        emit_pointer_motion(&mut driver, 0.0, 0.0, 123);

        let events = seen.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, InputEvent::PointerDelta { dx: 0.0, dy: 0.0 });
    }

    #[test]
    fn release_held_local_drains_keys_and_buttons_non_physically() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_cb = Arc::clone(&seen);
        let notify = Arc::new(Notify::new());
        let handler: EventHandler = Arc::new(move |ev| {
            seen_cb.lock().unwrap().push(ev.clone());
            Disposition::Swallow
        });
        let mut driver = TargetDriver::new(CaptureTarget::Handler(handler), notify);
        let tab = KeyCode::keyboard(0x2B);
        let mut held_keys = HashSet::from([KeyCode::LEFT_ALT, tab]);
        let mut held_buttons = HashSet::from([MouseButton::Left]);

        release_held_local(&mut driver, &mut held_keys, &mut held_buttons, Instant::now());

        assert!(held_keys.is_empty());
        assert!(held_buttons.is_empty());
        let events = seen.lock().unwrap();
        assert_eq!(events.len(), 3);
        assert!(events.iter().all(|e| !e.physical));
        assert!(events.iter().any(|e| e.event == InputEvent::Key {
            code: KeyCode::LEFT_ALT,
            pressed: false
        }));
        assert!(events.iter().any(|e| e.event == InputEvent::Key {
            code: tab,
            pressed: false
        }));
        assert!(events.iter().any(|e| e.event == InputEvent::Button {
            button: MouseButton::Left,
            pressed: false
        }));
    }
}
