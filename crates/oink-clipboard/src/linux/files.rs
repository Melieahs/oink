//! Linux file-transfer batch materialization and lazy Wayland URI payload delivery.

use std::any::Any;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use oink_foundation::DeviceId;

use super::formats;
use super::received::{self, ReceivedRecord};
use crate::content::linked::Descriptor;
use crate::content::namespace::{Namespace, NativeFiles, NativeLease, StoredFile};
use crate::content::{self, ReaderGuard};
use crate::model::{ContentSize, FileNode, MAX_DISCOVERED_NODES, NodeId, NodeKind, Unavailable};
use crate::sync::files::TargetOs;
use crate::{ClipboardError, FileMetadata, FileReader, NativeSpec};

pub(super) const AUTO_PULL_LIMIT_BYTES: u64 = 100 * 1024 * 1024;
const STREAM_CHUNK_BYTES: usize = 64 * 1024;
const MAX_DIRECTORY_DEPTH: usize = 256;

/// Eligible iff at least one root exists, every root is a regular file with a
/// known size, and their total size fits within [`AUTO_PULL_LIMIT_BYTES`].
pub(super) fn is_auto_pull_eligible(roots: &[FileNode]) -> bool {
    if roots.is_empty() {
        return false;
    }
    let mut total = 0u64;
    for node in roots {
        if node.kind != NodeKind::File {
            return false;
        }
        let ContentSize::Known(size) = node.size else {
            return false;
        };
        let Some(sum) = total.checked_add(size) else {
            return false;
        };
        if sum > AUTO_PULL_LIMIT_BYTES {
            return false;
        }
        total = sum;
    }
    true
}

struct ReadyBatch {
    top_level_paths: Vec<PathBuf>,
    node_paths: HashMap<NodeId, (PathBuf, bool)>,
    node_meta: HashMap<NodeId, FileMetadata>,
    stored: Vec<StoredFile>,
    _lock: Option<Arc<File>>,
}

enum State {
    Idle,
    Running,
    Ready(ReadyBatch),
    Failed(Unavailable),
}

pub(super) struct LinuxFileBatch {
    root: PathBuf,
    namespace: Arc<dyn Namespace>,
    roots: Vec<FileNode>,
    delivery_started: AtomicBool,
    state: Mutex<State>,
    state_changed: Condvar,
}

impl LinuxFileBatch {
    pub(super) fn new(
        root: PathBuf,
        namespace: Arc<dyn Namespace>,
        roots: Vec<FileNode>,
        auto_pull: bool,
    ) -> io::Result<Arc<Self>> {
        let batch = Arc::new(Self {
            root,
            namespace,
            roots,
            delivery_started: AtomicBool::new(false),
            state: Mutex::new(State::Idle),
            state_changed: Condvar::new(),
        });
        let native: Arc<dyn NativeFiles> = batch.clone();
        batch.namespace.bind_native(Arc::downgrade(&native))?;
        if auto_pull && !batch.delivery_started.swap(true, Ordering::AcqRel) {
            batch.namespace.start_native_delivery();
        }
        Ok(batch)
    }

    pub(super) fn resolve_paths(&self, timeout: Duration) -> io::Result<Vec<PathBuf>> {
        let deadline = Instant::now() + timeout;
        let mut state = self.state.lock().unwrap();
        loop {
            match &*state {
                State::Ready(ready) => return Ok(ready.top_level_paths.clone()),
                State::Failed(reason) => return Err(content::unavailable(*reason)),
                State::Idle => {
                    if !self.delivery_started.swap(true, Ordering::AcqRel) {
                        drop(state);
                        self.namespace.start_native_delivery();
                        state = self.state.lock().unwrap();
                        continue;
                    }
                }
                State::Running => {}
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(content::unavailable(Unavailable::NoProgress));
            }
            state = self
                .state_changed
                .wait_timeout(state, remaining.min(Duration::from_millis(25)))
                .unwrap()
                .0;
        }
    }

    fn allocate_partial(&self, origin: DeviceId, source_name: &str) -> io::Result<PartialGuard> {
        let mut skipped_finals = Vec::new();
        let mut result = Err(io::Error::from(io::ErrorKind::AlreadyExists));
        for _ in 0..16 {
            let final_dir = received::allocate_batch_in(&self.root, origin, source_name)?;
            let mut partial_os = OsString::from(final_dir.as_os_str());
            partial_os.push(".partial");
            let partial = PathBuf::from(partial_os);
            match fs::DirBuilder::new().mode(0o700).create(&partial) {
                Ok(()) => {
                    if let Err(err) = fs::set_permissions(&partial, fs::Permissions::from_mode(0o700)) {
                        let _ = fs::remove_dir_all(&partial);
                        let _ = fs::remove_dir(&final_dir);
                        result = Err(err);
                        break;
                    }
                    match received::lock_dir(&partial) {
                        Ok(Some(lock)) => {
                            result = Ok(PartialGuard {
                                partial: Some(partial),
                                reserved_final: Some(final_dir),
                                lock: Some(lock),
                            });
                            break;
                        }
                        Ok(None) => {
                            let _ = fs::remove_dir_all(&partial);
                            skipped_finals.push(final_dir);
                        }
                        Err(err) => {
                            let _ = fs::remove_dir_all(&partial);
                            let _ = fs::remove_dir(&final_dir);
                            result = Err(err);
                            break;
                        }
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    skipped_finals.push(final_dir);
                }
                Err(err) => {
                    let _ = fs::remove_dir(&final_dir);
                    result = Err(err);
                    break;
                }
            }
        }
        for skipped in skipped_finals {
            let _ = fs::remove_dir(&skipped);
        }
        result
    }

    fn download_body(
        &self,
        check: &ReaderGuard,
        progress: &(dyn Fn(u64, u64) + Send + Sync),
    ) -> io::Result<ReadyBatch> {
        check()?;
        self.namespace.prepare_while(&|| check().is_ok())?;
        check()?;

        let roots = {
            let ns_roots = self.namespace.roots();
            if ns_roots.is_empty() {
                self.roots.clone()
            } else {
                ns_roots
            }
        };
        if roots.is_empty() {
            return Err(content::unavailable(Unavailable::NoSuchItem));
        }

        let origin = self.namespace.origin().unwrap_or(DeviceId([0; 32]));
        let source_name = crate::received::source_name(origin);
        let guard = self.allocate_partial(origin, &source_name)?;
        let partial_dir = guard
            .partial
            .clone()
            .ok_or_else(|| content::unavailable(Unavailable::ReadFailed))?;

        let mut names = content::namespace::Names::new(TargetOs::Other);
        let mut queue: VecDeque<(FileNode, usize)> = roots.iter().cloned().map(|n| (n, 0)).collect();
        let mut seen: HashSet<NodeId> = HashSet::new();
        let mut root_rel_paths: HashMap<NodeId, PathBuf> = HashMap::new();
        let mut materialized: Vec<(NodeId, PathBuf, bool, FileMetadata)> = Vec::new();
        let mut stored: Vec<StoredFile> = Vec::new();
        let mut total_bytes = 0u64;
        let mut files_done = 0u64;
        let mut discovered = 0usize;

        while let Some((node, depth)) = queue.pop_front() {
            check()?;
            if matches!(node.kind, NodeKind::Symlink(_)) {
                continue;
            }
            discovered += 1;
            if depth > MAX_DIRECTORY_DEPTH || discovered > MAX_DISCOVERED_NODES || !seen.insert(node.id) {
                return Err(content::unavailable(Unavailable::LimitExceeded));
            }
            let entry = names.entry(&node)?;
            let rel_path = safe_relative_path(&entry.path)?;
            if node.parent.is_none() {
                root_rel_paths.insert(node.id, rel_path.clone());
            }

            match node.kind {
                NodeKind::Directory => {
                    let dir_path = partial_dir.join(&rel_path);
                    fs::DirBuilder::new().mode(0o700).create(&dir_path)?;
                    fs::set_permissions(&dir_path, fs::Permissions::from_mode(0o700))?;
                    materialized.push((
                        node.id,
                        rel_path,
                        true,
                        FileMetadata {
                            size: 0,
                            modified_ms: node.modified_ms,
                            exec_bits: None,
                        },
                    ));

                    let mut cursor = None;
                    loop {
                        check()?;
                        let page = self.namespace.list(node.id, cursor)?;
                        page.validate(cursor).map_err(content::unavailable)?;
                        for child in page.entries {
                            if !matches!(child.kind, NodeKind::Symlink(_)) {
                                queue.push_back((child, depth + 1));
                            }
                        }
                        cursor = page.next;
                        if cursor.is_none() {
                            break;
                        }
                    }
                }
                NodeKind::File => {
                    let selected = self.namespace.select(node.id)?;
                    if selected.id != node.id || selected.kind != NodeKind::File {
                        return Err(content::unavailable(Unavailable::InvalidData));
                    }
                    let ContentSize::Known(expected_size) = selected.size else {
                        return Err(content::unavailable(Unavailable::InvalidData));
                    };

                    let file_path = partial_dir.join(&rel_path);
                    let mut writer = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .mode(0o600)
                        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                        .open(&file_path)?;

                    let mut reader =
                        content::terminal_reader(self.namespace.open(selected.id, selected.version, 0)?);
                    let mut copied = 0u64;
                    let mut buf = vec![0u8; STREAM_CHUNK_BYTES];
                    loop {
                        check()?;
                        let count = reader.read(&mut buf)?;
                        check()?;
                        if count == 0 {
                            break;
                        }
                        copied = copied
                            .checked_add(count as u64)
                            .ok_or_else(|| content::unavailable(Unavailable::LimitExceeded))?;
                        if copied > expected_size {
                            return Err(content::unavailable(Unavailable::Superseded));
                        }
                        writer.write_all(&buf[..count])?;
                        total_bytes = total_bytes
                            .checked_add(count as u64)
                            .ok_or_else(|| content::unavailable(Unavailable::LimitExceeded))?;
                        progress(total_bytes, files_done);
                    }
                    if copied != expected_size {
                        return Err(content::unavailable(Unavailable::ReadFailed));
                    }
                    if let Some(ms) = selected.modified_ms {
                        let time = if ms >= 0 {
                            UNIX_EPOCH.checked_add(Duration::from_millis(ms as u64))
                        } else {
                            UNIX_EPOCH.checked_sub(Duration::from_millis(ms.unsigned_abs()))
                        }
                        .ok_or_else(|| content::unavailable(Unavailable::InvalidData))?;
                        writer.set_modified(time)?;
                    }
                    crate::received::apply_exec_bits(&writer, selected.exec_bits)?;
                    writer.sync_all()?;

                    files_done += 1;
                    progress(total_bytes, files_done);

                    stored.push(StoredFile {
                        node: selected.id,
                        version: selected.version,
                        size: copied,
                    });
                    materialized.push((
                        selected.id,
                        rel_path,
                        false,
                        FileMetadata {
                            size: copied,
                            modified_ms: selected.modified_ms,
                            exec_bits: selected.exec_bits,
                        },
                    ));
                }
                NodeKind::Symlink(_) => {}
            }
        }

        if root_rel_paths.is_empty() {
            return Err(content::unavailable(Unavailable::NoSuchItem));
        }
        check()?;

        let record = ReceivedRecord {
            received_at: crate::received::now(),
            bytes: total_bytes,
            file_count: stored.len() as u64,
            complete: true,
        };
        received::write_record(&partial_dir, &record)?;
        File::open(&partial_dir)?.sync_all()?;
        check()?;

        let (final_dir, lock) = guard.commit()?;
        let top_level_paths = roots
            .iter()
            .filter_map(|root| root_rel_paths.get(&root.id))
            .map(|rel| final_dir.join(rel))
            .collect();
        let mut node_paths = HashMap::with_capacity(materialized.len());
        let mut node_meta = HashMap::with_capacity(materialized.len());
        for (id, rel, is_dir, meta) in materialized {
            node_paths.insert(id, (final_dir.join(rel), is_dir));
            node_meta.insert(id, meta);
        }

        Ok(ReadyBatch {
            top_level_paths,
            node_paths,
            node_meta,
            stored,
            _lock: lock.map(Arc::new),
        })
    }
}

impl NativeFiles for LinuxFileBatch {
    fn lease(&self) -> io::Result<NativeLease> {
        let state = self.state.lock().unwrap();
        match &*state {
            State::Ready(ready) => Ok(Box::new(ready._lock.clone())),
            State::Failed(reason) => Err(content::unavailable(*reason)),
            State::Idle | State::Running => Err(io::Error::from(io::ErrorKind::WouldBlock)),
        }
    }

    fn persist_link(&self, descriptor: &Descriptor) -> io::Result<()> {
        descriptor.validate()?;
        if descriptor.provisional {
            return Err(content::unavailable(Unavailable::Permission));
        }
        let expected: HashSet<NodeId> = self.roots.iter().map(|root| root.id).collect();
        if !expected.is_empty() && !descriptor.roots.iter().all(|root| expected.contains(&root.id)) {
            return Err(content::unavailable(Unavailable::Permission));
        }
        Ok(())
    }

    fn open(&self, node: NodeId, offset: u64) -> io::Result<FileReader> {
        let (path, lock) = {
            let state = self.state.lock().unwrap();
            match &*state {
                State::Ready(ready) => {
                    let (path, is_dir) = ready
                        .node_paths
                        .get(&node)
                        .ok_or_else(|| content::unavailable(Unavailable::NoSuchItem))?;
                    if *is_dir {
                        return Err(content::unavailable(Unavailable::NoSuchItem));
                    }
                    (path.clone(), ready._lock.clone())
                }
                State::Failed(reason) => return Err(content::unavailable(*reason)),
                State::Idle | State::Running => return Err(io::Error::from(io::ErrorKind::WouldBlock)),
            }
        };

        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&path)?;
        file.seek(SeekFrom::Start(offset))?;

        struct MaterializedReader {
            file: File,
            _lock: Option<Arc<File>>,
        }
        impl Read for MaterializedReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.file.read(buf)
            }
        }

        Ok(Box::new(MaterializedReader { file, _lock: lock }))
    }

    fn metadata(&self, node: NodeId) -> io::Result<FileMetadata> {
        let state = self.state.lock().unwrap();
        match &*state {
            State::Ready(ready) => ready
                .node_meta
                .get(&node)
                .copied()
                .ok_or_else(|| content::unavailable(Unavailable::NoSuchItem)),
            State::Failed(reason) => Err(content::unavailable(*reason)),
            State::Idle | State::Running => Err(io::Error::from(io::ErrorKind::WouldBlock)),
        }
    }

    fn download(
        &self,
        check: &ReaderGuard,
        progress: &(dyn Fn(u64, u64) + Send + Sync),
    ) -> io::Result<Vec<StoredFile>> {
        check()?;
        {
            let mut state = self.state.lock().unwrap();
            loop {
                match &*state {
                    State::Idle => {
                        *state = State::Running;
                        break;
                    }
                    State::Running => {
                        check()?;
                        state = self
                            .state_changed
                            .wait_timeout(state, Duration::from_millis(25))
                            .unwrap()
                            .0;
                    }
                    State::Ready(ready) => return Ok(ready.stored.clone()),
                    State::Failed(reason) => return Err(content::unavailable(*reason)),
                }
            }
        }

        struct RunningGuard<'a> {
            batch: &'a LinuxFileBatch,
            settled: bool,
        }
        impl Drop for RunningGuard<'_> {
            fn drop(&mut self) {
                if !self.settled {
                    let mut state = self.batch.state.lock().unwrap();
                    if matches!(*state, State::Running) {
                        *state = State::Failed(Unavailable::ReadFailed);
                        self.batch.state_changed.notify_all();
                    }
                }
            }
        }

        let mut running_guard = RunningGuard {
            batch: self,
            settled: false,
        };
        let outcome = self.download_body(check, progress);
        match outcome {
            Ok(ready) => {
                let stored = ready.stored.clone();
                {
                    let mut state = self.state.lock().unwrap();
                    *state = State::Ready(ready);
                    running_guard.settled = true;
                    self.state_changed.notify_all();
                }
                received::notify_cleanup();
                Ok(stored)
            }
            Err(err) => {
                let reason = content::reason(&err);
                {
                    let mut state = self.state.lock().unwrap();
                    *state = State::Failed(reason);
                    running_guard.settled = true;
                    self.state_changed.notify_all();
                }
                Err(err)
            }
        }
    }
}

struct PartialGuard {
    partial: Option<PathBuf>,
    reserved_final: Option<PathBuf>,
    lock: Option<File>,
}

impl PartialGuard {
    fn commit(mut self) -> io::Result<(PathBuf, Option<File>)> {
        let partial = self
            .partial
            .take()
            .ok_or_else(|| content::unavailable(Unavailable::ReadFailed))?;
        let final_dir = self
            .reserved_final
            .take()
            .ok_or_else(|| content::unavailable(Unavailable::ReadFailed))?;
        if let Err(err) = fs::rename(&partial, &final_dir) {
            self.partial = Some(partial);
            self.reserved_final = Some(final_dir);
            return Err(err);
        }
        Ok((final_dir, self.lock.take()))
    }
}

impl Drop for PartialGuard {
    fn drop(&mut self) {
        if let Some(partial) = self.partial.take() {
            let _ = fs::remove_dir_all(&partial);
        }
        if let Some(final_dir) = self.reserved_final.take() {
            let _ = fs::remove_dir(&final_dir);
        }
    }
}

fn safe_relative_path(raw: &str) -> io::Result<PathBuf> {
    let path = Path::new(raw);
    let mut components = path.components().peekable();
    if components.peek().is_none() {
        return Err(content::unavailable(Unavailable::InvalidData));
    }
    for component in components {
        if !matches!(component, Component::Normal(_)) {
            return Err(content::unavailable(Unavailable::InvalidData));
        }
    }
    Ok(path.to_path_buf())
}

/// Create the lazy Wayland file payload resolver and batch lease for [`NativeSpec`].
///
/// The resolver waits up to [`crate::model::NO_PROGRESS_MS`] (300 s) on the detached
/// `oink-clip-send` thread so Wayland's event loop is never blocked, active large-file
/// transfers are not prematurely aborted at 30 s, and stalled transfers fail boundedly.
#[allow(clippy::type_complexity)]
pub(super) fn create_lazy_file_payload(
    spec: &NativeSpec,
) -> Result<Option<(formats::LazyFilePayloadFn, bool, Option<Arc<dyn Any + Send + Sync>>)>, ClipboardError> {
    if spec.files.is_empty() {
        return Ok(None);
    }
    let root = received::root_dir()
        .map_err(|e| ClipboardError::Platform(format!("linux received store unavailable: {e}")))?;
    create_lazy_file_payload_in(root, spec)
}

#[allow(clippy::type_complexity)]
fn create_lazy_file_payload_in(
    root: PathBuf,
    spec: &NativeSpec,
) -> Result<Option<(formats::LazyFilePayloadFn, bool, Option<Arc<dyn Any + Send + Sync>>)>, ClipboardError> {
    if spec.files.is_empty() {
        return Ok(None);
    }
    let namespace = spec
        .file_contents
        .as_ref()
        .and_then(|fc| fc.namespace())
        .ok_or(ClipboardError::Unsupported)?;
    let auto_pull = is_auto_pull_eligible(&spec.inventory.roots);
    let batch = LinuxFileBatch::new(root, namespace, spec.inventory.roots.clone(), auto_pull)
        .map_err(|e| ClipboardError::ContentUnavailable(content::reason(&e)))?;
    let conceal_for_lazy = !auto_pull;

    let batch_for_resolver = Arc::clone(&batch);
    let resolver: formats::LazyFilePayloadFn = Arc::new(move |mime| {
        let paths = batch_for_resolver.resolve_paths(Duration::from_millis(crate::model::NO_PROGRESS_MS))?;
        match mime {
            formats::MIME_URI_LIST => Ok(formats::encode_uri_list(&paths)),
            formats::MIME_GNOME_COPIED_FILES => Ok(formats::encode_gnome_copied_files(&paths)),
            _ => Err(io::Error::from(io::ErrorKind::NotFound)),
        }
    });
    let lease: Arc<dyn Any + Send + Sync> = batch;
    Ok(Some((resolver, conceal_for_lazy, Some(lease))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content::grants::LinkToken;
    use crate::model::{DirectoryCursor, DirectoryPage};
    use oink_foundation::content::ClipId;
    use oink_foundation::content::OfferId;
    use std::io::Cursor;
    use std::sync::atomic::AtomicUsize;

    fn file_node(id: u64, parent: Option<u64>, name: &str, size: ContentSize, exec_bits: Option<u16>) -> FileNode {
        FileNode {
            id: NodeId(id),
            parent: parent.map(NodeId),
            name: name.into(),
            kind: NodeKind::File,
            size,
            version: 1,
            modified_ms: Some(1_700_000_000_000),
            exec_bits,
        }
    }

    fn dir_node(id: u64, parent: Option<u64>, name: &str) -> FileNode {
        FileNode {
            id: NodeId(id),
            parent: parent.map(NodeId),
            name: name.into(),
            kind: NodeKind::Directory,
            size: ContentSize::Unknown,
            version: 1,
            modified_ms: Some(1_700_000_000_000),
            exec_bits: None,
        }
    }

    #[test]
    fn is_auto_pull_eligible_enforces_limit_and_node_kinds() {
        assert!(!is_auto_pull_eligible(&[]));

        let exact = vec![file_node(1, None, "exact.bin", ContentSize::Known(AUTO_PULL_LIMIT_BYTES), None)];
        assert!(is_auto_pull_eligible(&exact));

        let over_one = vec![file_node(
            1,
            None,
            "over.bin",
            ContentSize::Known(AUTO_PULL_LIMIT_BYTES + 1),
            None,
        )];
        assert!(!is_auto_pull_eligible(&over_one));

        let sum_exact = vec![
            file_node(1, None, "a.bin", ContentSize::Known(60 * 1024 * 1024), None),
            file_node(2, None, "b.bin", ContentSize::Known(40 * 1024 * 1024), None),
        ];
        assert!(is_auto_pull_eligible(&sum_exact));

        let sum_over = vec![
            file_node(1, None, "a.bin", ContentSize::Known(60 * 1024 * 1024), None),
            file_node(2, None, "b.bin", ContentSize::Known(40 * 1024 * 1024 + 1), None),
        ];
        assert!(!is_auto_pull_eligible(&sum_over));

        let with_dir = vec![dir_node(1, None, "folder")];
        assert!(!is_auto_pull_eligible(&with_dir));

        let with_symlink = vec![FileNode {
            id: NodeId(1),
            parent: None,
            name: "link".into(),
            kind: NodeKind::Symlink("target".into()),
            size: ContentSize::Known(6),
            version: 1,
            modified_ms: None,
            exec_bits: None,
        }];
        assert!(!is_auto_pull_eligible(&with_symlink));

        let with_unknown = vec![file_node(1, None, "unknown.bin", ContentSize::Unknown, None)];
        assert!(!is_auto_pull_eligible(&with_unknown));
    }

    struct MockNamespace {
        origin: DeviceId,
        roots: Vec<FileNode>,
        nodes: HashMap<NodeId, FileNode>,
        children: HashMap<NodeId, Vec<FileNode>>,
        data: HashMap<NodeId, Vec<u8>>,
        page_size: usize,
        native: Mutex<Option<std::sync::Weak<dyn NativeFiles>>>,
        start_calls: AtomicUsize,
        deliver_on_start: bool,
    }

    impl MockNamespace {
        fn new(roots: Vec<FileNode>, children: HashMap<NodeId, Vec<FileNode>>, data: HashMap<NodeId, Vec<u8>>) -> Arc<Self> {
            let mut nodes = HashMap::new();
            for r in &roots {
                nodes.insert(r.id, r.clone());
            }
            for list in children.values() {
                for n in list {
                    nodes.insert(n.id, n.clone());
                }
            }
            Arc::new(Self {
                origin: DeviceId([9; 32]),
                roots,
                nodes,
                children,
                data,
                page_size: usize::MAX,
                native: Mutex::new(None),
                start_calls: AtomicUsize::new(0),
                deliver_on_start: false,
            })
        }
    }

    impl Namespace for MockNamespace {
        fn origin(&self) -> Option<DeviceId> {
            Some(self.origin)
        }

        fn roots(&self) -> Vec<FileNode> {
            self.roots.clone()
        }

        fn bind_native(&self, native: std::sync::Weak<dyn NativeFiles>) -> io::Result<()> {
            *self.native.lock().unwrap() = Some(native);
            Ok(())
        }

        fn start_native_delivery(&self) {
            self.start_calls.fetch_add(1, Ordering::AcqRel);
            if self.deliver_on_start
                && let Some(native) = self.native.lock().unwrap().as_ref().and_then(|w| w.upgrade())
            {
                std::thread::spawn(move || {
                    let check: ReaderGuard = Arc::new(|| Ok(()));
                    let _ = native.download(&check, &|_, _| {});
                });
            }
        }

        fn list(&self, node: NodeId, cursor: Option<DirectoryCursor>) -> io::Result<DirectoryPage> {
            let dir = self
                .nodes
                .get(&node)
                .filter(|n| n.kind == NodeKind::Directory)
                .ok_or_else(|| content::unavailable(Unavailable::NoSuchItem))?;
            let all = self.children.get(&node).map(Vec::as_slice).unwrap_or(&[]);
            let start = cursor.map_or(0, |c| c.offset as usize);
            let end = (start + self.page_size).min(all.len());
            let next = (end < all.len()).then_some(DirectoryCursor {
                version: dir.version,
                offset: end as u32,
            });
            Ok(DirectoryPage {
                directory: node,
                version: dir.version,
                entries: all[start..end].to_vec(),
                next,
            })
        }

        fn select(&self, node: NodeId) -> io::Result<FileNode> {
            self.nodes
                .get(&node)
                .filter(|n| n.kind == NodeKind::File)
                .cloned()
                .ok_or_else(|| content::unavailable(Unavailable::NoSuchItem))
        }

        fn open(&self, node: NodeId, _version: u64, offset: u64) -> io::Result<FileReader> {
            let bytes = self
                .data
                .get(&node)
                .ok_or_else(|| content::unavailable(Unavailable::NoSuchItem))?;
            Ok(Box::new(Cursor::new(bytes[offset as usize..].to_vec())))
        }
    }

    #[test]
    fn mock_single_and_multiple_files_download_and_serve_open_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let root_dir = dir.path().join("Received");

        let f1 = file_node(1, None, "hello.txt", ContentSize::Known(5), Some(0o100));
        let f2 = file_node(2, None, "second.bin", ContentSize::Known(100_000), None);
        let payload2 = vec![0xAB; 100_000];
        let ns = MockNamespace::new(
            vec![f1.clone(), f2.clone()],
            HashMap::new(),
            HashMap::from([(NodeId(1), b"hello".to_vec()), (NodeId(2), payload2.clone())]),
        );

        let batch = LinuxFileBatch::new(root_dir.clone(), ns.clone(), vec![f1.clone(), f2.clone()], true).unwrap();
        assert_eq!(ns.start_calls.load(Ordering::Acquire), 1);

        let check: ReaderGuard = Arc::new(|| Ok(()));
        let progress_events = Arc::new(Mutex::new(Vec::new()));
        let progress_capture = Arc::clone(&progress_events);
        let stored = batch
            .download(&check, &move |bytes, count| {
                progress_capture.lock().unwrap().push((bytes, count));
            })
            .unwrap();
        assert_eq!(stored.len(), 2);
        assert!(!progress_events.lock().unwrap().is_empty());

        let paths = batch.resolve_paths(Duration::from_secs(1)).unwrap();
        assert_eq!(paths.len(), 2);
        assert_eq!(fs::read(&paths[0]).unwrap(), b"hello");
        assert_eq!(fs::read(&paths[1]).unwrap(), payload2);

        // Exec bits preserved on f1.
        let mode1 = fs::metadata(&paths[0]).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode1 & 0o100, 0o100);
        let mode2 = fs::metadata(&paths[1]).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode2 & 0o111, 0);

        // RECORD_FILE written inside batch directory.
        let batch_dir = paths[0].parent().unwrap();
        let record_bytes = fs::read(batch_dir.join(received::RECORD_FILE)).unwrap();
        let record: ReceivedRecord = serde_json::from_slice(&record_bytes).unwrap();
        assert!(record.complete);
        assert_eq!(record.file_count, 2);
        assert_eq!(record.bytes, 100_005);

        // NativeFiles::open and NativeFiles::metadata work on materialized files.
        let mut reader = batch.open(NodeId(1), 2).unwrap();
        let mut tail = Vec::new();
        reader.read_to_end(&mut tail).unwrap();
        assert_eq!(tail, b"llo");
        assert_eq!(batch.metadata(NodeId(2)).unwrap().size, 100_000);

        // Idempotent download returns the same StoredFile list.
        let again = batch.download(&check, &|_, _| {}).unwrap();
        assert_eq!(again.len(), 2);
    }

    #[test]
    fn mock_nested_subdirectories_paginated_list_and_collision_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let root_dir = dir.path().join("Received");

        let d_root = dir_node(1, None, "Proj");
        let d_sub = dir_node(2, Some(1), "Sub");
        let c1 = file_node(3, Some(1), "Report.txt", ContentSize::Known(3), None);
        let c2 = file_node(4, Some(1), "report.txt", ContentSize::Known(3), None);
        let c3 = file_node(5, Some(2), "deep.txt", ContentSize::Known(4), Some(0o111));
        let symlink = FileNode {
            id: NodeId(6),
            parent: Some(NodeId(1)),
            name: "ignored_link".into(),
            kind: NodeKind::Symlink("Report.txt".into()),
            size: ContentSize::Known(10),
            version: 1,
            modified_ms: None,
            exec_bits: None,
        };

        let mut ns = MockNamespace::new(
            vec![d_root.clone()],
            HashMap::from([
                (NodeId(1), vec![d_sub.clone(), c1, c2, symlink]),
                (NodeId(2), vec![c3]),
            ]),
            HashMap::from([
                (NodeId(3), b"one".to_vec()),
                (NodeId(4), b"two".to_vec()),
                (NodeId(5), b"deep".to_vec()),
            ]),
        );
        Arc::get_mut(&mut ns).unwrap().page_size = 1;

        let batch = LinuxFileBatch::new(root_dir, ns, vec![d_root], false).unwrap();
        let check: ReaderGuard = Arc::new(|| Ok(()));
        let stored = batch.download(&check, &|_, _| {}).unwrap();
        assert_eq!(stored.len(), 3);

        let top = batch.resolve_paths(Duration::from_secs(1)).unwrap();
        assert_eq!(top.len(), 1);
        assert!(top[0].is_dir());
        assert_eq!(top[0].file_name().unwrap(), "Proj");
        assert_eq!(fs::read(top[0].join("Report.txt")).unwrap(), b"one");
        assert_eq!(fs::read(top[0].join("report (2).txt")).unwrap(), b"two");
        assert_eq!(fs::read(top[0].join("Sub/deep.txt")).unwrap(), b"deep");
        assert!(!top[0].join("ignored_link").exists());
    }

    #[test]
    fn check_cancellation_deletes_partial_dir_and_updates_failed_state() {
        let dir = tempfile::tempdir().unwrap();
        let root_dir = dir.path().join("Received");

        let f1 = file_node(1, None, "big.bin", ContentSize::Known(200_000), None);
        let ns = MockNamespace::new(
            vec![f1.clone()],
            HashMap::new(),
            HashMap::from([(NodeId(1), vec![0x55; 200_000])]),
        );
        let batch = LinuxFileBatch::new(root_dir.clone(), ns, vec![f1], false).unwrap();

        let calls = AtomicUsize::new(0);
        let check: ReaderGuard = Arc::new(move || {
            if calls.fetch_add(1, Ordering::AcqRel) >= 4 {
                Err(content::unavailable(Unavailable::Cancelled))
            } else {
                Ok(())
            }
        });
        let err = batch.download(&check, &|_, _| {}).unwrap_err();
        assert_eq!(content::reason(&err), Unavailable::Cancelled);

        // No `.partial` directory or completed batch remains anywhere under root_dir.
        if root_dir.exists() {
            for entry in fs::read_dir(&root_dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    let children: Vec<_> = fs::read_dir(&path).unwrap().flatten().collect();
                    assert!(children.is_empty(), "leftover batch/partial dir: {children:?}");
                }
            }
        }

        let err2 = batch.resolve_paths(Duration::from_millis(50)).unwrap_err();
        assert_eq!(content::reason(&err2), Unavailable::Cancelled);
        assert_eq!(
            batch.open(NodeId(1), 0).err().map(|e| content::reason(&e)),
            Some(Unavailable::Cancelled)
        );
    }

    #[test]
    fn resolve_paths_triggers_lazy_delivery_when_idle() {
        let dir = tempfile::tempdir().unwrap();
        let root_dir = dir.path().join("Received");
        let f1 = file_node(1, None, "lazy.txt", ContentSize::Known(9), None);
        let mut ns = MockNamespace::new(
            vec![f1.clone()],
            HashMap::new(),
            HashMap::from([(NodeId(1), b"lazy-data".to_vec())]),
        );
        Arc::get_mut(&mut ns).unwrap().deliver_on_start = true;

        let batch = LinuxFileBatch::new(root_dir, ns.clone(), vec![f1], false).unwrap();
        assert_eq!(ns.start_calls.load(Ordering::Acquire), 0);

        let paths = batch.resolve_paths(Duration::from_secs(5)).unwrap();
        assert_eq!(ns.start_calls.load(Ordering::Acquire), 1);
        assert_eq!(paths.len(), 1);
        assert_eq!(fs::read(&paths[0]).unwrap(), b"lazy-data");
    }

    #[test]
    fn persist_link_validates_provisional_and_roots() {
        let dir = tempfile::tempdir().unwrap();
        let f1 = file_node(1, None, "a.txt", ContentSize::Known(1), None);
        let ns = MockNamespace::new(
            vec![f1.clone()],
            HashMap::new(),
            HashMap::from([(NodeId(1), b"a".to_vec())]),
        );
        let batch = LinuxFileBatch::new(dir.path().to_path_buf(), ns, vec![f1.clone()], false).unwrap();

        let valid = Descriptor {
            offer: OfferId {
                clip: ClipId {
                    origin: DeviceId([1; 32]),
                    seq: 1,
                },
                generation: 1,
            },
            token: LinkToken([2; 32]),
            provisional: false,
            roots: vec![f1.clone()],
            fulfilled: Vec::new(),
            native: Default::default(),
        };
        assert!(batch.persist_link(&valid).is_ok());

        let mut provisional = valid.clone();
        provisional.provisional = true;
        assert!(batch.persist_link(&provisional).is_err());

        let mut wrong_root = valid;
        wrong_root.roots = vec![file_node(99, None, "other.txt", ContentSize::Known(1), None)];
        assert!(batch.persist_link(&wrong_root).is_err());
    }

    #[test]
    fn create_lazy_file_payload_in_produces_uri_and_gnome_mimes_and_conceal_flag() {
        use crate::content::{Provider, Translator, namespace::Files};
        use crate::model::Inventory;
        use oink_foundation::clipboard::{ClipData, ClipPlatform, Sensitivity};

        let dir = tempfile::tempdir().unwrap();
        let root_dir = dir.path().join("Received");

        let small = file_node(1, None, "small.txt", ContentSize::Known(5), None);
        let mut ns = MockNamespace::new(
            vec![small.clone()],
            HashMap::new(),
            HashMap::from([(NodeId(1), b"hello".to_vec())]),
        );
        Arc::get_mut(&mut ns).unwrap().deliver_on_start = true;

        let files_fc = Files::new(ns.clone(), TargetOs::Other).unwrap();
        let inv = Inventory {
            id: OfferId {
                clip: ClipId {
                    origin: DeviceId([4; 32]),
                    seq: 1,
                },
                generation: 1,
            },
            platform: ClipPlatform::Windows,
            items: Vec::new(),
            roots: vec![small],
        };
        struct DummyProvider(Inventory);
        struct DummyTx;
        impl Translator for DummyTx {
            fn standard(&self, _: &crate::model::Representation, _: &[u8]) -> io::Result<Vec<ClipData>> {
                Ok(Vec::new())
            }
        }
        impl Provider for DummyProvider {
            fn inventory(&self) -> Inventory {
                self.0.clone()
            }
            fn open(&self, _: crate::model::RepresentationId) -> io::Result<FileReader> {
                Err(content::unavailable(Unavailable::NoSuchItem))
            }
            fn translator(&self) -> Arc<dyn Translator> {
                Arc::new(DummyTx)
            }
        }

        let spec = NativeSpec {
            inventory: inv.clone(),
            contents: Arc::new(DummyProvider(inv)),
            files: files_fc.roots().to_vec(),
            file_contents: Some(files_fc),
            sensitivity: Sensitivity::Normal,
        };

        let (resolver, conceal, lease) = create_lazy_file_payload_in(root_dir, &spec).unwrap().unwrap();
        assert!(!conceal);
        assert!(lease.is_some());
        let uri_bytes = resolver(formats::MIME_URI_LIST).unwrap();
        let uri_paths = formats::parse_uri_list(&uri_bytes);
        assert_eq!(uri_paths.len(), 1);
        assert_eq!(fs::read(&uri_paths[0]).unwrap(), b"hello");

        let gnome_bytes = resolver(formats::MIME_GNOME_COPIED_FILES).unwrap();
        let gnome_paths = formats::parse_gnome_copied_files(&gnome_bytes);
        assert_eq!(gnome_paths, uri_paths);
    }
}
