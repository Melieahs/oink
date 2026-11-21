//! Linux received-files store under `<data_dir>/Received/<source_folder>/<timestamp>/`.

use crate::received::{Basis, Cleanup, DAY, Usage, allocate_batch, local_stamp, now, setting, source_folder};
use oink_foundation::DeviceId;
use std::{
    fs::{self, File, OpenOptions},
    io,
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::OnceLock,
    time::Duration,
};

const LOCK_FILE: &str = ".lock";
const SOURCES_FILE: &str = "received.sources";
const MAX_RECORD_BYTES: u64 = 1024 * 1024;

#[allow(dead_code)] // Wired by the Linux received-file transfer path.
pub(crate) const RECORD_FILE: &str = ".oink-received.json";

#[allow(dead_code)] // Wired by the Linux received-file transfer path.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ReceivedRecord {
    pub received_at: u64,
    pub bytes: u64,
    pub file_count: u64,
    pub complete: bool,
}

static ROOT: OnceLock<PathBuf> = OnceLock::new();
static CLEANUP: OnceLock<std::sync::mpsc::SyncSender<()>> = OnceLock::new();

/// Initialize the Linux received-files store, clear unlocked stale `.partial`
/// directories, and spawn the event-driven age cleanup worker.
#[allow(dead_code)] // Wired by the Linux backend startup path.
pub(crate) fn initialize(data_dir: PathBuf) {
    let root = data_dir.join("Received");
    if ROOT.set(root.clone()).is_err() {
        return;
    }
    if let Err(error) = remove_stale_partials(&root) {
        tracing::warn!(%error, "stale received partial cleanup failed");
    }
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    let _ = CLEANUP.set(sender);
    if let Err(error) = std::thread::Builder::new()
        .name("oink-linux-received-cleanup".into())
        .spawn(move || {
            loop {
                let next = match cleanup_expired(&root, setting(), now()) {
                    Ok(next) => next,
                    Err(error) => {
                        tracing::warn!(%error, "linux received cleanup failed");
                        None
                    }
                };
                match next {
                    Some(expiry) => {
                        let wait = Duration::from_millis(expiry.saturating_sub(now()));
                        match receiver.recv_timeout(wait) {
                            Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    }
                    None => {
                        if receiver.recv().is_err() {
                            break;
                        }
                    }
                }
            }
        })
    {
        tracing::warn!(%error, "linux received cleanup worker unavailable");
    }
}

/// Wake the cleanup worker after configuration or batch state changes.
pub(crate) fn notify_cleanup() {
    if let Some(sender) = CLEANUP.get() {
        let _ = sender.try_send(());
    }
}

/// Return the initialized `<data_dir>/Received` root directory.
pub(crate) fn root_dir() -> io::Result<PathBuf> {
    ROOT.get()
        .cloned()
        .ok_or_else(|| io::Error::from(io::ErrorKind::NotConnected))
}

/// Acquire a nonblocking exclusive `flock` on `<dir>/.lock` without following symlinks.
/// Returns `Ok(None)` when another active lock holder blocks acquisition.
#[allow(dead_code)] // Wired by Linux received-file producers/consumers.
pub(crate) fn lock_dir(dir: &Path) -> io::Result<Option<File>> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir.join(LOCK_FILE))?;
    // SAFETY: `file` owns the live file descriptor for the duration of the flock call
    // and retains the lock until the returned `File` is dropped.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(file));
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::WouldBlock {
        Ok(None)
    } else {
        Err(error)
    }
}

/// Compute total regular-file bytes beneath `dir`, skipping symlinks and batch metadata.
pub(crate) fn dir_bytes(dir: &Path) -> u64 {
    dir_bytes_inner(dir, true)
}

fn dir_bytes_inner(dir: &Path, is_batch_root: bool) -> u64 {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return 0;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return 0;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        if is_batch_root {
            let name = entry.file_name();
            if name == LOCK_FILE || name == RECORD_FILE {
                continue;
            }
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            total = total.saturating_add(dir_bytes_inner(&path, false));
        } else if meta.is_file() {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

/// Inspect disk usage across all received batches under the initialized root.
pub(crate) fn usage() -> io::Result<Usage> {
    let root = root_dir()?;
    usage_in(&root, setting())
}

/// Ensure the received root directory exists and open it in the desktop file manager.
pub(crate) fn open() -> io::Result<()> {
    let root = root_dir()?;
    if let Ok(meta) = fs::symlink_metadata(&root)
        && (meta.file_type().is_symlink() || !meta.is_dir())
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    fs::create_dir_all(&root)?;
    Command::new("xdg-open")
        .arg(&root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
}

/// Allocate a collision-safe batch directory `<root>/<source_folder>/<timestamp>/`.
#[allow(dead_code)] // Wired by the Linux received-file transfer path.
pub(crate) fn allocate_batch_in(root: &Path, origin: DeviceId, source_name: &str) -> io::Result<PathBuf> {
    let folder = source_folder(root, origin, source_name)?;
    let source_dir = root.join(folder);
    fs::create_dir_all(&source_dir)?;
    allocate_batch(&source_dir, &local_stamp())
}

/// Atomically persist `RECORD_FILE` inside a batch directory.
#[allow(dead_code)] // Wired by the Linux received-file transfer path.
pub(crate) fn write_record(dir: &Path, record: &ReceivedRecord) -> io::Result<()> {
    let bytes = serde_json::to_vec(record)?;
    oink_foundation::storage::atomic_write(&dir.join(RECORD_FILE), &bytes)
}

fn is_partial(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "partial")
}

fn check_root_dir(root: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(root) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => Err(io::ErrorKind::InvalidData.into()),
        Ok(_) => Ok(true),
    }
}

fn remove_dir_all_ignore_not_found(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn try_remove_unlocked_partial(path: &Path) -> io::Result<()> {
    match lock_dir(path) {
        Ok(Some(_lock)) => remove_dir_all_ignore_not_found(path),
        Ok(None) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn remove_stale_partials(root: &Path) -> io::Result<()> {
    if !check_root_dir(root)? {
        return Ok(());
    }
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == LOCK_FILE || name == SOURCES_FILE {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        if is_partial(&path) {
            if let Err(error) = try_remove_unlocked_partial(&path) {
                tracing::debug!(%error, "deferred stale partial cleanup");
            }
            continue;
        }
        let Ok(children) = fs::read_dir(&path) else {
            continue;
        };
        for child in children.flatten() {
            let child_path = child.path();
            let Ok(child_meta) = fs::symlink_metadata(&child_path) else {
                continue;
            };
            if child_meta.file_type().is_symlink() || !child_meta.is_dir() {
                continue;
            }
            if is_partial(&child_path)
                && let Err(error) = try_remove_unlocked_partial(&child_path)
            {
                tracing::debug!(%error, "deferred stale partial cleanup");
            }
        }
    }
    Ok(())
}

fn read_record(dir: &Path) -> io::Result<ReceivedRecord> {
    let path = dir.join(RECORD_FILE);
    let meta = fs::symlink_metadata(&path)?;
    if !meta.is_file() || meta.file_type().is_symlink() || meta.len() > MAX_RECORD_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    serde_json::from_slice(&fs::read(&path)?).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn cleanup_expired(root: &Path, cleanup: Cleanup, now_ms: u64) -> io::Result<Option<u64>> {
    if cleanup == Cleanup::Never {
        return Ok(None);
    }
    if !check_root_dir(root)? {
        return Ok(None);
    }
    let retention_ms = cleanup.days().saturating_mul(DAY);
    let mut next_expiry: Option<u64> = None;

    for source_entry in fs::read_dir(root)? {
        let source_entry = source_entry?;
        let name = source_entry.file_name();
        if name == LOCK_FILE || name == SOURCES_FILE {
            continue;
        }
        let source_path = source_entry.path();
        let Ok(source_meta) = fs::symlink_metadata(&source_path) else {
            continue;
        };
        if source_meta.file_type().is_symlink() || !source_meta.is_dir() || is_partial(&source_path) {
            continue;
        }
        let Ok(batches) = fs::read_dir(&source_path) else {
            continue;
        };
        for batch_entry in batches.flatten() {
            if batch_entry.file_name() == LOCK_FILE {
                continue;
            }
            let batch_path = batch_entry.path();
            let Ok(batch_meta) = fs::symlink_metadata(&batch_path) else {
                continue;
            };
            if batch_meta.file_type().is_symlink() || !batch_meta.is_dir() || is_partial(&batch_path) {
                continue;
            }
            let Ok(record) = read_record(&batch_path) else {
                continue;
            };
            if !record.complete {
                continue;
            }
            let age = now_ms.saturating_sub(record.received_at);
            if age >= retention_ms {
                match lock_dir(&batch_path) {
                    Ok(Some(_lock)) => {
                        if let Err(error) = remove_dir_all_ignore_not_found(&batch_path) {
                            tracing::debug!(%error, "deferred expired batch removal");
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        tracing::debug!(%error, "skipped locked/unreadable expired batch");
                    }
                }
            } else {
                let expires = record.received_at.saturating_add(retention_ms);
                if expires > now_ms {
                    next_expiry = Some(next_expiry.map_or(expires, |old| old.min(expires)));
                }
            }
        }
        let _ = fs::remove_dir(&source_path);
    }
    Ok(next_expiry)
}

fn usage_in(root: &Path, cleanup: Cleanup) -> io::Result<Usage> {
    let mut usage = Usage {
        materialized_bytes: 0,
        incomplete: false,
        time_basis: Basis::Received,
        cleanup,
    };
    if !check_root_dir(root)? {
        return Ok(usage);
    }
    for source_entry in fs::read_dir(root)? {
        let source_entry = source_entry?;
        let name = source_entry.file_name();
        if name == LOCK_FILE || name == SOURCES_FILE {
            continue;
        }
        let source_path = source_entry.path();
        let Ok(source_meta) = fs::symlink_metadata(&source_path) else {
            usage.incomplete = true;
            continue;
        };
        if source_meta.file_type().is_symlink() || !source_meta.is_dir() || is_partial(&source_path) {
            usage.incomplete = true;
            continue;
        }
        let Ok(batches) = fs::read_dir(&source_path) else {
            usage.incomplete = true;
            continue;
        };
        for batch_entry in batches {
            let batch_entry = match batch_entry {
                Ok(entry) => entry,
                Err(_) => {
                    usage.incomplete = true;
                    continue;
                }
            };
            if batch_entry.file_name() == LOCK_FILE {
                continue;
            }
            let batch_path = batch_entry.path();
            let Ok(batch_meta) = fs::symlink_metadata(&batch_path) else {
                usage.incomplete = true;
                continue;
            };
            if batch_meta.file_type().is_symlink() || !batch_meta.is_dir() || is_partial(&batch_path) {
                usage.incomplete = true;
                continue;
            }
            match read_record(&batch_path) {
                Ok(record) if record.complete => {
                    usage.materialized_bytes = usage.materialized_bytes.saturating_add(dir_bytes(&batch_path));
                }
                Ok(_) | Err(_) => {
                    usage.incomplete = true;
                }
            }
        }
    }
    Ok(usage)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_batch_with_file(
        root: &Path,
        origin: DeviceId,
        source_name: &str,
        file_name: &str,
        contents: &[u8],
        received_at: u64,
        complete: bool,
    ) -> PathBuf {
        let batch = allocate_batch_in(root, origin, source_name).unwrap();
        fs::write(batch.join(file_name), contents).unwrap();
        let record = ReceivedRecord {
            received_at,
            bytes: contents.len() as u64,
            file_count: 1,
            complete,
        };
        write_record(&batch, &record).unwrap();
        batch
    }

    #[test]
    fn local_stamp_has_expected_format() {
        let stamp = local_stamp();
        assert_eq!(stamp.len(), 19, "stamp was {stamp:?}");
        assert_ne!(stamp, "19700101-000000-000");
        assert!(stamp.bytes().enumerate().all(|(i, b)| {
            if i == 8 || i == 15 {
                b == b'-'
            } else {
                b.is_ascii_digit()
            }
        }));
    }

    #[test]
    fn dir_bytes_and_usage_count_complete_batches_and_ignore_metadata_and_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("Received");

        let empty = usage_in(&root, Cleanup::Never).unwrap();
        assert_eq!(empty.materialized_bytes, 0);
        assert!(!empty.incomplete);
        assert_eq!(empty.time_basis, Basis::Received);
        assert_eq!(empty.cleanup, Cleanup::Never);

        let origin = DeviceId([0x11; 32]);
        let batch1 = create_batch_with_file(&root, origin, "Laptop", "a.bin", b"hello!", 1_000, true);
        fs::create_dir_all(batch1.join("nested")).unwrap();
        fs::write(batch1.join("nested/b.bin"), b"1234").unwrap();
        // Nested files with metadata-like names belong to user content and must be counted.
        fs::write(batch1.join("nested").join(RECORD_FILE), b"xx").unwrap();
        let _lock = lock_dir(&batch1).unwrap().unwrap();
        std::os::unix::fs::symlink("/etc/passwd", batch1.join("evil-link")).unwrap();
        assert_eq!(dir_bytes(&batch1), 12);

        let complete_usage = usage_in(&root, Cleanup::Days7).unwrap();
        assert_eq!(complete_usage.materialized_bytes, 12);
        assert!(!complete_usage.incomplete);
        assert_eq!(complete_usage.time_basis, Basis::Received);
        assert_eq!(complete_usage.cleanup, Cleanup::Days7);

        let _batch2 = create_batch_with_file(&root, origin, "Laptop", "part.bin", b"99999", 2_000, false);
        let partial_usage = usage_in(&root, Cleanup::Days30).unwrap();
        assert_eq!(partial_usage.materialized_bytes, 12);
        assert!(partial_usage.incomplete);
        assert_eq!(partial_usage.cleanup, Cleanup::Days30);
    }

    #[test]
    fn cleanup_expired_respects_days7_days30_and_never() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("Received");
        let origin = DeviceId([0x22; 32]);
        let t0 = 100 * DAY;

        let very_old = create_batch_with_file(&root, origin, "Peer", "old.txt", b"old", t0 - 31 * DAY, true);
        let mid_age = create_batch_with_file(&root, origin, "Peer", "mid.txt", b"mid", t0 - 10 * DAY, true);
        let fresh = create_batch_with_file(&root, origin, "Peer", "new.txt", b"new", t0 - 2 * DAY, true);
        let incomplete_old =
            create_batch_with_file(&root, origin, "Peer", "inc.txt", b"inc", t0 - 40 * DAY, false);

        assert_eq!(cleanup_expired(&root, Cleanup::Never, t0).unwrap(), None);
        assert!(very_old.exists());
        assert!(mid_age.exists());
        assert!(fresh.exists());
        assert!(incomplete_old.exists());

        // Under Days30, only >= 30d complete batch is removed; mid_age expires at (t0 - 10*DAY) + 30*DAY.
        let next_30 = cleanup_expired(&root, Cleanup::Days30, t0).unwrap();
        assert!(!very_old.exists());
        assert!(mid_age.exists());
        assert!(fresh.exists());
        assert!(incomplete_old.exists());
        assert_eq!(next_30, Some(t0 + 20 * DAY));

        // Under Days7, >= 7d complete batch (mid_age) is removed; fresh survives until +5d.
        let next_7 = cleanup_expired(&root, Cleanup::Days7, t0).unwrap();
        assert!(!mid_age.exists());
        assert!(fresh.exists());
        assert!(incomplete_old.exists());
        assert_eq!(next_7, Some(t0 + 5 * DAY));
    }

    #[test]
    fn active_flock_protects_expired_batch_until_released() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("Received");
        let origin = DeviceId([0x33; 32]);
        let t0 = 50 * DAY;

        let expired = create_batch_with_file(&root, origin, "Phone", "f.bin", b"data", t0 - 10 * DAY, true);
        let guard = lock_dir(&expired).unwrap().expect("initial flock should succeed");
        assert!(lock_dir(&expired).unwrap().is_none(), "second nonblocking flock must yield None");

        cleanup_expired(&root, Cleanup::Days7, t0).unwrap();
        assert!(expired.exists(), "locked expired batch must not be deleted");

        drop(guard);
        cleanup_expired(&root, Cleanup::Days7, t0).unwrap();
        assert!(!expired.exists(), "unlocked expired batch must be deleted");
    }

    #[test]
    fn stale_partial_cleanup_removes_unlocked_partials_and_preserves_locked_ones() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("Received");
        let origin = DeviceId([0x44; 32]);
        let folder = source_folder(&root, origin, "Workstation").unwrap();
        let source_dir = root.join(folder);
        fs::create_dir_all(&source_dir).unwrap();

        let unlocked_root_partial = root.join("orphan.partial");
        fs::create_dir_all(&unlocked_root_partial).unwrap();
        fs::write(unlocked_root_partial.join("tmp"), b"1").unwrap();

        let locked_root_partial = root.join("active.partial");
        fs::create_dir_all(&locked_root_partial).unwrap();
        let root_lock = lock_dir(&locked_root_partial).unwrap().unwrap();

        let unlocked_source_partial = source_dir.join("20261122-010203-001.partial");
        fs::create_dir_all(&unlocked_source_partial).unwrap();
        fs::write(unlocked_source_partial.join("tmp"), b"2").unwrap();

        let locked_source_partial = source_dir.join("20261122-010203-002.partial");
        fs::create_dir_all(&locked_source_partial).unwrap();
        let source_lock = lock_dir(&locked_source_partial).unwrap().unwrap();

        let complete_batch =
            create_batch_with_file(&root, origin, "Workstation", "keep.txt", b"keep", 1_000, true);

        remove_stale_partials(&root).unwrap();

        assert!(!unlocked_root_partial.exists());
        assert!(!unlocked_source_partial.exists());
        assert!(locked_root_partial.exists());
        assert!(locked_source_partial.exists());
        assert!(complete_batch.exists());

        drop(root_lock);
        drop(source_lock);
        remove_stale_partials(&root).unwrap();
        assert!(!locked_root_partial.exists());
        assert!(!locked_source_partial.exists());
        assert!(complete_batch.exists());
    }
}
