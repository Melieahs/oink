//! Clipboard side of the `RemoteDesktop` portal session (`org.freedesktop.portal.Clipboard`).
//!
//! GNOME does not expose `ext-data-control-v1`; a client reaches the clipboard through
//! the Clipboard portal attached to a `RemoteDesktop` (or `InputCapture`) session. The
//! injection session already holds such a session for the lifetime of the agent, so it
//! requests clipboard access and exposes the session here as a
//! [`PortalClipboardBridge`] for the clipboard backend.

use std::any::Any;
use std::fmt;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ashpd::desktop::Session;
use ashpd::desktop::clipboard::{
    Clipboard, SelectionOwnerChanged, SetSelectionOptions,
};
use ashpd::desktop::remote_desktop::RemoteDesktop;
use futures_util::StreamExt;
use oink_foundation::portal_clipboard::{
    PortalClipboardBridge, PortalClipboardGuard, PortalClipboardHandler, PortalClipboardProvider,
};
use tokio::sync::mpsc as tokio_mpsc;

use super::PORTAL_CALL_TIMEOUT;

const TRANSFER_WRITE_TIMEOUT: Duration = Duration::from_secs(15);

enum Command {
    Read {
        mime: String,
        max_bytes: usize,
        reply: std_mpsc::Sender<io::Result<Vec<u8>>>,
    },
    Publish {
        mimes: Vec<String>,
        provider: PortalClipboardProvider,
        guard: PortalClipboardGuard,
        lease: Option<Arc<dyn Any + Send + Sync>>,
        reply: std_mpsc::Sender<Result<u64, String>>,
    },
    Stop {
        done: tokio::sync::oneshot::Sender<()>,
    },
}

struct Published {
    provider: PortalClipboardProvider,
    guard: PortalClipboardGuard,
    _lease: Option<Arc<dyn Any + Send + Sync>>,
}

struct Shared {
    count: AtomicU64,
    mimes: Mutex<Vec<String>>,
    handlers: Mutex<Vec<PortalClipboardHandler>>,
    closed_handlers: Mutex<Vec<PortalClipboardHandler>>,
    closed: AtomicBool,
    /// MIME set of our own pending `SetSelection`; its `SelectionOwnerChanged` echo is
    /// already counted by `publish` and must not bump the counter again.
    expect_own: Mutex<Option<Vec<String>>>,
}

impl Shared {
    fn notify(&self) {
        let handlers = self.handlers.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for handler in handlers {
            handler();
        }
    }

    fn notify_closed(&self) {
        self.closed.store(true, Ordering::Release);
        let handlers = self.closed_handlers.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for handler in handlers {
            handler();
        }
    }

    /// Replace the observed selection and return the new change count.
    fn set_selection(&self, mimes: Vec<String>) -> u64 {
        *self.mimes.lock().unwrap_or_else(|e| e.into_inner()) = mimes;
        self.count.fetch_add(1, Ordering::AcqRel) + 1
    }
}

/// Synchronous facade over the portal clipboard worker running on the inject thread.
pub(crate) struct PortalClipboardSession {
    shared: Arc<Shared>,
    cmd_tx: tokio_mpsc::UnboundedSender<Command>,
}

impl fmt::Debug for PortalClipboardSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PortalClipboardSession")
            .field("count", &self.shared.count.load(Ordering::Acquire))
            .field("closed", &self.shared.closed.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

impl PortalClipboardSession {
    /// Stop the worker task. Must be awaited from the same local executor that spawned it.
    pub(crate) async fn shutdown(&self) {
        if self.shared.closed.load(Ordering::Acquire) {
            return;
        }
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        if self.cmd_tx.send(Command::Stop { done: done_tx }).is_ok() {
            if tokio::time::timeout(Duration::from_secs(3), done_rx).await.is_err() {
                self.shared.notify_closed();
            }
        } else {
            self.shared.notify_closed();
        }
    }

    /// Register the bridge for the clipboard backend. Returns the `Arc` to uninstall later.
    pub(crate) fn install(self: &Arc<Self>) -> Arc<dyn PortalClipboardBridge> {
        let bridge: Arc<dyn PortalClipboardBridge> = self.clone();
        oink_foundation::portal_clipboard::install_portal_clipboard(bridge.clone());
        bridge
    }
}

impl PortalClipboardBridge for PortalClipboardSession {
    fn change_count(&self) -> u64 {
        self.shared.count.load(Ordering::Acquire)
    }

    fn mimes(&self) -> Vec<String> {
        self.shared.mimes.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn read_mime(&self, expected_count: u64, mime: &str, max_bytes: usize) -> io::Result<Vec<u8>> {
        if self.shared.closed.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "portal clipboard session closed"));
        }
        if self.change_count() != expected_count {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "superseded"));
        }
        let (reply_tx, reply_rx) = std_mpsc::channel();
        self.cmd_tx
            .send(Command::Read {
                mime: mime.to_owned(),
                max_bytes,
                reply: reply_tx,
            })
            .map_err(|_| io::Error::new(io::ErrorKind::NotConnected, "portal clipboard worker stopped"))?;
        let bytes = reply_rx
            .recv_timeout(PORTAL_CALL_TIMEOUT * 2)
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "portal clipboard read timed out"))??;
        if self.change_count() != expected_count {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "superseded"));
        }
        Ok(bytes)
    }

    fn publish(
        &self,
        mimes: Vec<String>,
        provider: PortalClipboardProvider,
        guard: PortalClipboardGuard,
        lease: Option<Arc<dyn Any + Send + Sync>>,
    ) -> Result<u64, String> {
        if self.shared.closed.load(Ordering::Acquire) {
            return Err("portal clipboard session closed".into());
        }
        let (reply_tx, reply_rx) = std_mpsc::channel();
        self.cmd_tx
            .send(Command::Publish {
                mimes,
                provider,
                guard,
                lease,
                reply: reply_tx,
            })
            .map_err(|_| "portal clipboard worker stopped".to_owned())?;
        reply_rx
            .recv_timeout(Duration::from_secs(30))
            .map_err(|_| "portal clipboard publish timed out".to_owned())?
    }

    fn watch(&self, handler: PortalClipboardHandler) {
        self.shared
            .handlers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(handler);
    }

    fn on_closed(&self, handler: PortalClipboardHandler) {
        self.shared
            .closed_handlers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(handler);
    }
}

/// Spawn the clipboard worker. The returned receiver resolves once the D-Bus signal
/// subscriptions are active; callers must wait for it before `RemoteDesktop.Start`.
pub(crate) fn spawn(
    clipboard: Clipboard,
    session: Arc<Session<RemoteDesktop>>,
) -> (PortalClipboardSession, tokio::sync::oneshot::Receiver<()>) {
    let shared = Arc::new(Shared {
        count: AtomicU64::new(0),
        mimes: Mutex::new(Vec::new()),
        handlers: Mutex::new(Vec::new()),
        closed_handlers: Mutex::new(Vec::new()),
        closed: AtomicBool::new(false),
        expect_own: Mutex::new(None),
    });
    let (cmd_tx, cmd_rx) = tokio_mpsc::unbounded_channel();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let worker_shared = Arc::clone(&shared);
    tokio::task::spawn_local(async move {
        run_worker(clipboard, session, worker_shared, cmd_rx, ready_tx).await;
    });
    (PortalClipboardSession { shared, cmd_tx }, ready_rx)
}

fn session_matches(sess: &Session<RemoteDesktop>, sig_path: &str) -> bool {
    format!("{sess:?}")
        .strip_prefix("Session(\"")
        .and_then(|s| s.strip_suffix("\")"))
        .is_some_and(|p| p == sig_path)
}

async fn run_worker(
    clipboard: Clipboard,
    session: Arc<Session<RemoteDesktop>>,
    shared: Arc<Shared>,
    mut cmd_rx: tokio_mpsc::UnboundedReceiver<Command>,
    ready_tx: tokio::sync::oneshot::Sender<()>,
) {
    let session_path = format!("{session:?}");
    let session_path = session_path
        .strip_prefix("Session(\"")
        .and_then(|s| s.strip_suffix("\")"))
        .unwrap_or_default()
        .to_owned();

    let clipboard = Arc::new(clipboard);
    let mut owner_changed = match clipboard.receive_selection_owner_changed().await {
        Ok(stream) => Box::pin(stream),
        Err(err) => {
            tracing::warn!(%err, "portal clipboard: cannot subscribe to SelectionOwnerChanged");
            shared.notify_closed();
            return;
        }
    };
    let mut transfers = match clipboard.receive_selection_transfer().await {
        Ok(stream) => Box::pin(stream),
        Err(err) => {
            tracing::warn!(%err, "portal clipboard: cannot subscribe to SelectionTransfer");
            shared.notify_closed();
            return;
        }
    };

    let mut published: Option<Published> = None;
    let _ = ready_tx.send(());
    loop {
        tokio::select! {
            biased;
            Some(cmd) = cmd_rx.recv() => {
                match cmd {
                    Command::Stop { done } => {
                        // Best effort: give the clipboard back before closing.
                        let _ = tokio::time::timeout(
                            Duration::from_secs(1),
                            clipboard.set_selection(
                                &session,
                                SetSelectionOptions::default().set_mime_types(&[]),
                            ),
                        ).await;
                        shared.notify_closed();
                        let _ = done.send(());
                        return;
                    }
                    Command::Read { mime, max_bytes, reply } => {
                        // Run off the event loop so large reads do not stall input
                        // injection or the other clipboard commands.
                        let clipboard = Arc::clone(&clipboard);
                        let session = Arc::clone(&session);
                        tokio::task::spawn_local(async move {
                            let reply_value = async {
                                let fd = tokio::time::timeout(
                                    PORTAL_CALL_TIMEOUT,
                                    clipboard.selection_read(&session, &mime),
                                )
                                .await
                                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "SelectionRead timed out"))?
                                .map_err(|err| io::Error::other(format!("SelectionRead failed: {err}")))?;
                                let fd = OwnedFd::from(fd);
                                tokio::task::spawn_blocking(move || read_fd_bounded(fd, max_bytes))
                                    .await
                                    .unwrap_or_else(|err| {
                                        Err(io::Error::other(format!("clipboard read task failed: {err}")))
                                    })
                            }
                            .await;
                            let _ = reply.send(reply_value);
                        });
                    }
                    Command::Publish { mimes, provider, guard, lease, reply } => {
                        if guard().is_err() {
                            let _ = reply.send(Err("superseded".into()));
                            continue;
                        }
                        let refs: Vec<&str> = mimes.iter().map(String::as_str).collect();
                        let result = tokio::time::timeout(
                            PORTAL_CALL_TIMEOUT,
                            clipboard.set_selection(
                                &session,
                                SetSelectionOptions::default().set_mime_types(&refs),
                            ),
                        ).await;
                        match result {
                            Ok(Ok(())) => {
                                let mut sorted = mimes.clone();
                                sorted.sort();
                                *shared.expect_own.lock().unwrap_or_else(|e| e.into_inner()) = Some(sorted);
                                published = Some(Published { provider, guard, _lease: lease });
                                let count = shared.set_selection(mimes);
                                let _ = reply.send(Ok(count));
                            }
                            Ok(Err(err)) => {
                                let _ = reply.send(Err(format!("SetSelection failed: {err}")));
                            }
                            Err(_) => {
                                let _ = reply.send(Err("SetSelection timed out".into()));
                            }
                        }
                    }
                }
            }
            Some((sess, event)) = owner_changed.next() => {
                if !session_matches(&sess, &session_path) {
                    continue;
                }
                handle_owner_changed(&shared, &mut published, event);
            }
            Some((sess, mime, serial)) = transfers.next() => {
                if !session_matches(&sess, &session_path) {
                    continue;
                }
                let Some(pub_ref) = published.as_ref() else {
                    let clipboard = Arc::clone(&clipboard);
                    let session = Arc::clone(&session);
                    tokio::task::spawn_local(async move {
                        let _ = clipboard.selection_write_done(&session, serial, false).await;
                    });
                    continue;
                };
                if (pub_ref.guard)().is_err() {
                    published = None;
                    let clipboard = Arc::clone(&clipboard);
                    let session = Arc::clone(&session);
                    tokio::task::spawn_local(async move {
                        let _ = clipboard.selection_write_done(&session, serial, false).await;
                    });
                    continue;
                }
                let provider = Arc::clone(&pub_ref.provider);
                let clipboard = Arc::clone(&clipboard);
                let session = Arc::clone(&session);
                tokio::task::spawn_local(async move {
                    handle_transfer(clipboard, session, provider, mime, serial).await;
                });
            }
            else => break,
        }
    }
    shared.notify_closed();
}

fn handle_owner_changed(shared: &Shared, published: &mut Option<Published>, event: SelectionOwnerChanged) {
    let is_owner = event.session_is_owner().unwrap_or(false);
    let mimes = event.mime_types().to_vec();
    let mut pending_own = shared.expect_own.lock().unwrap_or_else(|e| e.into_inner());
    if is_owner {
        let mut sorted = mimes.clone();
        sorted.sort();
        if pending_own.take().is_some_and(|expected| expected == sorted) && published.is_some() {
            // Echo of our own SetSelection: `publish` already counted it.
            return;
        }
    } else if pending_own.is_some() {
        // A signal queued before our SetSelection completed (e.g. the initial
        // SelectionOwnerChanged emitted during Start). Keep waiting for the echo,
        // which the portal emits synchronously in order with SetSelection.
        return;
    }
    *pending_own = None;
    drop(pending_own);
    *published = None;
    shared.set_selection(mimes);
    shared.notify();
}

async fn handle_transfer(
    clipboard: Arc<Clipboard>,
    session: Arc<Session<RemoteDesktop>>,
    provider: PortalClipboardProvider,
    mime: String,
    serial: u32,
) {
    let bytes = match tokio::task::spawn_blocking(move || provider(&mime)).await {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(err)) => {
            tracing::debug!(%err, "portal clipboard: provider failed");
            let _ = clipboard.selection_write_done(&session, serial, false).await;
            return;
        }
        Err(err) => {
            tracing::warn!(%err, "portal clipboard: provider task panicked");
            let _ = clipboard.selection_write_done(&session, serial, false).await;
            return;
        }
    };
    let write_fd = match tokio::time::timeout(
        PORTAL_CALL_TIMEOUT,
        clipboard.selection_write(&session, serial),
    ).await {
        Ok(Ok(fd)) => OwnedFd::from(fd),
        _ => {
            let _ = clipboard.selection_write_done(&session, serial, false).await;
            return;
        }
    };
    // Mutter splices from the read end of this pipe until EOF, so keep the write end
    // open until the portal has accepted SelectionWriteDone.
    let written = tokio::task::spawn_blocking(move || write_fd_keep_open(write_fd, &bytes)).await;
    let success = matches!(written, Ok(Ok(_)));
    if let Ok(Err(err)) = &written {
        tracing::debug!(%err, "portal clipboard: transfer write failed");
    }
    let _ = tokio::time::timeout(
        TRANSFER_WRITE_TIMEOUT,
        clipboard.selection_write_done(&session, serial, success),
    )
    .await;
    drop(written);
}

fn read_fd_bounded(fd: OwnedFd, max_bytes: usize) -> io::Result<Vec<u8>> {
    use std::io::Read;
    use std::time::Instant;
    let mut file = std::fs::File::from(fd);
    let mut out = Vec::new();
    let mut buf = [0u8; 65_536];
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match file.read(&mut buf) {
            Ok(0) => return Ok(out),
            Ok(n) => {
                if out.len().saturating_add(n) > max_bytes {
                    return Err(io::Error::new(io::ErrorKind::FileTooLarge, "portal clipboard payload too large"));
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                // Mutter hands out the read end of the selection pipe with O_NONBLOCK set.
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "portal clipboard read timed out"));
                }
                let mut pfd = libc::pollfd {
                    fd: file.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                let timeout = remaining.as_millis().min(i32::MAX as u128) as i32;
                // SAFETY: pfd is a valid single pollfd on the stack.
                let rc = unsafe { libc::poll(&mut pfd, 1, timeout) };
                if rc < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(err);
                }
                if rc == 0 {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "portal clipboard read timed out"));
                }
            }
            Err(err) => return Err(err),
        }
    }
}

fn write_fd_keep_open(fd: OwnedFd, bytes: &[u8]) -> io::Result<std::fs::File> {
    use std::io::Write;
    let mut file = std::fs::File::from(fd);
    let mut offset = 0;
    while offset < bytes.len() {
        match file.write(&bytes[offset..]) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
            Ok(n) => offset += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    file.flush()?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ashpd::desktop::clipboard::RequestClipboardOptions;
    use ashpd::desktop::remote_desktop::{DeviceType, RemoteDesktop, SelectDevicesOptions, StartOptions};
    use ashpd::desktop::{CreateSessionOptions, PersistMode};

    fn run(cmd: &mut std::process::Command) -> (bool, String, String) {
        let out = cmd.output().expect("spawn helper command");
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    fn wl_copy(text: &str) {
        use std::io::Write as _;
        let mut child = std::process::Command::new("wl-copy")
            .args(["--type", "text/plain"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn wl-copy");
        child.stdin.take().expect("wl-copy stdin").write_all(text.as_bytes()).unwrap();
        let status = child.wait().expect("wait wl-copy");
        assert!(status.success(), "wl-copy failed: {status}");
    }

    /// Real GNOME/Mutter round trip through `org.freedesktop.portal.Clipboard`.
    /// Requires a live GNOME Wayland session (with `wl-copy`/`wl-paste`), so ignored by default:
    /// `OINK_LIVE_PORTAL_CLIPBOARD=1 cargo test -p oink-input --lib live_portal_clipboard_roundtrip -- --ignored`.
    #[test]
    #[ignore = "requires a live GNOME Wayland session and org.freedesktop.portal.Clipboard"]
    fn live_portal_clipboard_roundtrip() {
        if std::env::var_os("OINK_LIVE_PORTAL_CLIPBOARD").is_none() {
            eprintln!("skipped: set OINK_LIVE_PORTAL_CLIPBOARD=1 to run against the live desktop");
            return;
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let conn = super::super::portal_session_connection().await.expect("session bus");
            let proxy = RemoteDesktop::with_connection(conn.clone()).await.expect("RemoteDesktop proxy");
            let session = Arc::new(
                proxy
                    .create_session(CreateSessionOptions::default())
                    .await
                    .expect("CreateSession"),
            );
            let clipboard = Clipboard::with_connection(conn).await.expect("Clipboard proxy");
            clipboard
                .request(&session, RequestClipboardOptions::default())
                .await
                .expect("RequestClipboard");
            let (portal, ready) = spawn(clipboard, Arc::clone(&session));
            let portal = Arc::new(portal);
            let _ = tokio::time::timeout(Duration::from_secs(2), ready).await;

            let token = oink_foundation::paths::data_dir().join("linux-remote-desktop.token");
            let token = std::fs::read_to_string(token).ok();
            let token = token.as_deref().map(str::trim).filter(|t| !t.is_empty());
            let select = SelectDevicesOptions::default()
                .set_devices(DeviceType::KEYBOARD | DeviceType::POINTER)
                .set_persist_mode(PersistMode::ExplicitlyRevoked)
                .set_restore_token(token);
            proxy.select_devices(&session, select).await.expect("SelectDevices");
            let selected = proxy
                .start(&session, None, StartOptions::default())
                .await
                .expect("Start")
                .response()
                .expect("Start response");
            assert!(selected.is_clipboard_enabled(), "portal did not enable clipboard");

            let bridge = portal.install();

            // Publish through the bridge and verify a normal Wayland client can paste it.
            // The facade blocks on the worker, so call it off the local executor.
            let mimes = vec![
                "text/plain;charset=utf-8".to_owned(),
                "text/plain".to_owned(),
                "UTF8_STRING".to_owned(),
            ];
            let provider: PortalClipboardProvider =
                Arc::new(|_| Ok(b"oink-portal-live".to_vec()));
            let guard: PortalClipboardGuard = Arc::new(|| Ok(()));
            let publish_bridge = Arc::clone(&bridge);
            let published = tokio::task::spawn_blocking(move || {
                publish_bridge.publish(mimes, provider, guard, None)
            })
            .await
            .expect("publish task")
            .expect("publish selection");
            assert!(published >= 1, "publish count {published}");
            tokio::time::sleep(Duration::from_millis(300)).await;
            let (ok, out, err) = tokio::task::spawn_blocking(|| {
                run(std::process::Command::new("timeout").args([
                    "5",
                    "wl-paste",
                    "--no-newline",
                    "--type",
                    "text/plain",
                ]))
            })
            .await
            .expect("paste task");
            assert!(ok, "wl-paste of published selection failed: {err}");
            assert_eq!(out, "oink-portal-live");

            // Let an external Wayland client take the selection; observe and read it.
            let before = bridge.change_count();
            tokio::task::spawn_blocking(|| wl_copy("external-to-oink"))
                .await
                .expect("copy task");
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                if bridge.change_count() != before && bridge.mimes().iter().any(|m| m == "text/plain") {
                    break;
                }
                assert!(std::time::Instant::now() < deadline, "owner change not observed");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let count = bridge.change_count();
            let read_bridge = Arc::clone(&bridge);
            let bytes = tokio::task::spawn_blocking(move || {
                read_bridge.read_mime(count, "text/plain", 1024)
            })
            .await
            .expect("read task")
            .expect("SelectionRead");
            assert_eq!(bytes, b"external-to-oink");

            // Oversized reads map to FileTooLarge without consuming the selection.
            let limit_bridge = Arc::clone(&bridge);
            let err = tokio::task::spawn_blocking(move || {
                limit_bridge.read_mime(count, "text/plain", 4)
            })
            .await
            .expect("limit task")
            .expect_err("limit enforced");
            assert_eq!(err.kind(), io::ErrorKind::FileTooLarge);

            portal.shutdown().await;
            oink_foundation::portal_clipboard::uninstall_portal_clipboard(&bridge);
            let _ = tokio::time::timeout(Duration::from_secs(2), session.close()).await;
        });
    }
}
