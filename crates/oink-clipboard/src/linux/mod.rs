//! Linux (Wayland) clipboard backend via `ext_data_control_manager_v1`, with an XDG
//! Clipboard portal fallback for compositors (GNOME/Mutter) that lack it.

mod files;
mod formats;
mod portal;
pub(crate) mod received;
mod transport;
mod wayland;

use std::io::{self, Cursor};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use oink_foundation::DeviceId;
use oink_foundation::clipboard::{ClipData, ClipPlatform, ClipSnapshot, Sensitivity};
use oink_foundation::content::{ClipId, NodeId, OfferId};

use self::formats::{
    LinuxTranslator, MIME_GNOME_COPIED_FILES, MIME_KDE_PASSWORD_HINT, MIME_URI_LIST, build_inventory, decode_utf_text,
    is_kde_secret, mime_from_format, parse_gnome_copied_files, parse_uri_list, text_matches_copied_paths,
};
use self::portal::PortalClient;
use self::transport::Transport;
use self::wayland::WaylandClient;
use crate::content::namespace::Namespace;
use crate::content::{self, Provider, ReaderGuard, Translator};
use crate::model::{Inventory, REPRESENTATION_BYTES, RepresentationId, StandardFormat, Unavailable};
use crate::{CapturedClipboard, ChangeHandler, ClipboardBackend, ClipboardError, NativeSpec};

pub(crate) fn backend() -> Result<Box<dyn ClipboardBackend>, ClipboardError> {
    let transport: Arc<dyn Transport> = match WaylandClient::start() {
        Ok(client) => Arc::new(client),
        Err(ClipboardError::Unsupported) if portal_clipboard_preferred() => Arc::new(PortalClient::start()?),
        Err(err) => return Err(err),
    };
    Ok(Box::new(LinuxClipboard { transport }))
}

fn portal_clipboard_preferred() -> bool {
    let gnome_desktop = std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|desktop| {
        desktop
            .split(':')
            .any(|name| name.eq_ignore_ascii_case("gnome") || name.eq_ignore_ascii_case("ubuntu"))
    });
    gnome_desktop || oink_foundation::portal_clipboard::portal_clipboard().is_some()
}

#[derive(Debug)]
struct LinuxClipboard {
    transport: Arc<dyn Transport>,
}

impl ClipboardBackend for LinuxClipboard {
    fn initialize_store(&self, data: PathBuf) {
        received::initialize(data);
    }

    fn change_count(&self) -> u64 {
        self.transport.change_count()
    }

    fn clipboard_key(&self) -> io::Result<[u8; 32]> {
        let (count, mut mimes) = self.transport.current_meta();
        mimes.sort();
        let mut hasher = blake3::Hasher::new();
        hasher.update(&self.transport.shared().boot_seed);
        hasher.update(&count.to_le_bytes());
        for mime in &mimes {
            hasher.update(&(mime.len() as u32).to_le_bytes());
            hasher.update(mime.as_bytes());
        }
        Ok(*hasher.finalize().as_bytes())
    }

    fn remote_target(&self, source: ClipPlatform) -> ClipPlatform {
        // Request portable formats from foreign peers regardless of source OS.
        if source == ClipPlatform::Mac {
            ClipPlatform::Windows
        } else {
            ClipPlatform::Mac
        }
    }

    fn read(&self) -> Result<ClipSnapshot, ClipboardError> {
        let captured = self.capture(Path::new(""))?;
        let Some(provider) = captured.content else {
            return Ok(captured.snapshot);
        };
        let mut snapshot = formats::snapshot_from_provider(provider.as_ref(), captured.snapshot);
        let roots = provider.inventory().roots;
        if !roots.is_empty() {
            snapshot.items.push(ClipData::FileRoots(roots));
        }
        Ok(snapshot)
    }

    fn capture(&self, _data: &Path) -> Result<CapturedClipboard, ClipboardError> {
        let (count, mimes) = self.transport.current_meta();
        let offer_id = OfferId {
            clip: ClipId {
                origin: DeviceId([0; 32]),
                seq: count,
            },
            generation: count,
        };
        let mut inventory = build_inventory(offer_id, &mimes);
        let sensitivity = match mimes.iter().find(|m| m.eq_ignore_ascii_case(MIME_KDE_PASSWORD_HINT)) {
            Some(hint_mime) => match self.transport.read_mime(count, hint_mime, 256) {
                Ok(bytes) if is_kde_secret(&bytes) => Sensitivity::Concealed,
                Ok(_) => Sensitivity::Normal,
                Err(err) if content::reason(&err) == Unavailable::Superseded => return Err(ClipboardError::Busy),
                Err(_) => Sensitivity::Normal,
            },
            None => Sensitivity::Normal,
        };

        let mut copied_paths = Vec::new();
        if let Some(uri_mime) = mimes.iter().find(|m| m.eq_ignore_ascii_case(MIME_URI_LIST)) {
            match self.transport.read_mime(count, uri_mime, REPRESENTATION_BYTES as usize) {
                Ok(bytes) => copied_paths = parse_uri_list(&bytes),
                Err(err) if content::reason(&err) == Unavailable::Superseded => return Err(ClipboardError::Busy),
                Err(_) => {}
            }
        }
        if copied_paths.is_empty()
            && let Some(gnome_mime) = mimes.iter().find(|m| m.eq_ignore_ascii_case(MIME_GNOME_COPIED_FILES))
        {
            match self.transport.read_mime(count, gnome_mime, REPRESENTATION_BYTES as usize) {
                Ok(bytes) => copied_paths = parse_gnome_copied_files(&bytes),
                Err(err) if content::reason(&err) == Unavailable::Superseded => return Err(ClipboardError::Busy),
                Err(_) => {}
            }
        }

        let mut files: Option<Arc<dyn Namespace>> = None;
        if !copied_paths.is_empty() {
            let indexed: Vec<(NodeId, PathBuf)> = copied_paths
                .iter()
                .enumerate()
                .map(|(index, path)| (NodeId(index as u64 + 1), path.clone()))
                .collect();
            match content::namespace::Local::clipboard(indexed) {
                Ok(ns) => {
                    let ns: Arc<dyn Namespace> = ns;
                    inventory = inventory.with_roots(ns.roots());
                    files = Some(ns);
                }
                Err(err) => {
                    tracing::warn!(reason = ?content::reason(&err), "ignoring unavailable copied file paths");
                }
            }
        }

        if files.is_some() {
            let text_mime = inventory
                .items
                .iter()
                .flat_map(|item| &item.representations)
                .find(|rep| rep.standard == Some(StandardFormat::Text))
                .and_then(|rep| mime_from_format(&rep.format))
                .map(str::to_owned);
            if let Some(mime) = text_mime {
                match self.transport.read_mime(count, &mime, REPRESENTATION_BYTES as usize) {
                    Ok(bytes) => {
                        if let Ok(text) = decode_utf_text(&bytes) {
                            strip_matching_file_text(&mut inventory, &text, &copied_paths);
                        }
                    }
                    Err(err) if content::reason(&err) == Unavailable::Superseded => return Err(ClipboardError::Busy),
                    Err(_) => {}
                }
            }
        }

        if self.transport.change_count() != count {
            return Err(ClipboardError::Busy);
        }

        let provider: Arc<dyn Provider> = Arc::new(LinuxProvider {
            transport: Arc::clone(&self.transport),
            count,
            inventory: inventory.clone(),
            files,
        });
        Ok(CapturedClipboard {
            snapshot: ClipSnapshot {
                items: content::items(&inventory),
                sensitivity,
                change_count: count,
            },
            content: Some(provider),
        })
    }

    fn write_native(&self, spec: NativeSpec) -> Result<u64, ClipboardError> {
        self.write_native_cancellable(spec, Arc::new(|| Ok(())), Arc::new(|| Ok(())))
    }

    fn write_native_guarded(&self, spec: NativeSpec, guard: ReaderGuard) -> Result<u64, ClipboardError> {
        self.write_native_cancellable(spec, guard, Arc::new(|| Ok(())))
    }

    fn write_native_cancellable(
        &self,
        mut spec: NativeSpec,
        guard: ReaderGuard,
        current: ReaderGuard,
    ) -> Result<u64, ClipboardError> {
        current().map_err(|_| ClipboardError::Busy)?;
        spec.prepare_promises_while(&|| current().is_ok())
            .map_err(|error| ClipboardError::ContentUnavailable(content::reason(&error)))?;
        let target = self.remote_target(spec.inventory.platform);
        let lazy_files = files::create_lazy_file_payload(&spec)?;
        let payload = formats::prepare_native_payload_with_files(&spec, target, &current, lazy_files)?;
        current().map_err(|_| ClipboardError::Busy)?;
        self.transport.publish(payload, guard)
    }

    fn write(&self, items: &[ClipData], sensitivity: Sensitivity) -> Result<u64, ClipboardError> {
        let payload = formats::prepare_plain_payload(items, sensitivity)?;
        self.transport.publish(payload, Arc::new(|| Ok(())))
    }

    fn watch(&self, on_change: ChangeHandler) -> Result<(), ClipboardError> {
        self.transport
            .shared()
            .handlers
            .lock()
            .map_err(|_| ClipboardError::Platform("clipboard handler lock poisoned".into()))?
            .push(on_change);
        Ok(())
    }

    fn set_watch_paused(&self, paused: bool) -> Result<(), ClipboardError> {
        self.transport
            .shared()
            .watch_paused
            .store(paused, Ordering::Release);
        Ok(())
    }
}

fn strip_matching_file_text(inventory: &mut Inventory, text: &str, copied_paths: &[PathBuf]) {
    if !text_matches_copied_paths(text, copied_paths) {
        return;
    }
    for item in &mut inventory.items {
        item.representations
            .retain(|rep| rep.standard != Some(StandardFormat::Text));
    }
    inventory
        .items
        .retain(|item| !item.representations.is_empty() || item.file.is_some());
}

struct LinuxProvider {
    transport: Arc<dyn Transport>,
    count: u64,
    inventory: Inventory,
    files: Option<Arc<dyn Namespace>>,
}

impl LinuxProvider {
    fn check_current(&self) -> io::Result<()> {
        if self.transport.change_count() == self.count {
            Ok(())
        } else {
            Err(content::unavailable(Unavailable::Superseded))
        }
    }
}

impl Provider for LinuxProvider {
    fn inventory(&self) -> Inventory {
        self.inventory.clone()
    }

    fn open(&self, id: RepresentationId) -> io::Result<crate::FileReader> {
        self.check_current()?;
        let rep = content::find(&self.inventory, id).ok_or_else(|| content::unavailable(Unavailable::NoSuchItem))?;
        let mime = mime_from_format(&rep.format).ok_or_else(|| content::unavailable(Unavailable::Unsupported))?;
        let bytes = self.transport.read_mime(self.count, mime, REPRESENTATION_BYTES as usize)?;
        let guard = self.reader_guard(id)?;
        let cursor = Box::new(Cursor::new(SharedBytes(bytes)));
        content::guarded(cursor, guard)
    }

    fn reader_guard(&self, _id: RepresentationId) -> io::Result<ReaderGuard> {
        let transport = Arc::clone(&self.transport);
        let count = self.count;
        Ok(Arc::new(move || {
            if transport.change_count() == count {
                Ok(())
            } else {
                Err(content::unavailable(Unavailable::Superseded))
            }
        }))
    }

    fn translator(&self) -> Arc<dyn Translator> {
        Arc::new(LinuxTranslator)
    }

    fn namespace(&self) -> Option<Arc<dyn Namespace>> {
        self.files.clone()
    }

    fn cancel(&self) {
        if let Some(files) = &self.files {
            files.cancel();
        }
    }
}

struct SharedBytes(Arc<Vec<u8>>);

impl AsRef<[u8]> for SharedBytes {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linux::formats::{MIME_HTML, MIME_TEXT_UTF8};

    #[test]
    fn strip_matching_file_text_removes_only_matching_text_and_preserves_other_formats() {
        let temp = tempfile::tempdir().unwrap();
        let file_a = temp.path().join("alpha.txt");
        let file_b = temp.path().join("beta.png");
        std::fs::write(&file_a, b"alpha").unwrap();
        std::fs::write(&file_b, b"beta").unwrap();
        let paths = vec![file_a.clone(), file_b.clone()];

        let ns = content::namespace::Local::clipboard(vec![
            (NodeId(1), file_a.clone()),
            (NodeId(2), file_b.clone()),
        ])
        .unwrap();

        let id = OfferId {
            clip: ClipId {
                origin: DeviceId([1; 32]),
                seq: 1,
            },
            generation: 1,
        };
        let mut inv = build_inventory(id, &[MIME_TEXT_UTF8.into(), MIME_HTML.into()]).with_roots(ns.roots());
        let matching_text = format!("{}\n{}", file_a.display(), file_b.display());
        strip_matching_file_text(&mut inv, &matching_text, &paths);
        assert_eq!(inv.roots.len(), 2);
        assert_eq!(inv.items.len(), 1);
        assert_eq!(inv.items[0].representations.len(), 1);
        assert_eq!(inv.items[0].representations[0].standard, Some(StandardFormat::Html));

        // File-only offer: text stripped leaves items empty, roots intact, and validates cleanly.
        let mut file_only = build_inventory(id, &[MIME_TEXT_UTF8.into()]).with_roots(ns.roots());
        strip_matching_file_text(&mut file_only, &matching_text, &paths);
        assert!(file_only.items.is_empty());
        assert_eq!(file_only.roots.len(), 2);
        assert!(file_only.validate().is_ok());

        // Non-matching text is preserved.
        let mut mixed = build_inventory(id, &[MIME_TEXT_UTF8.into()]).with_roots(ns.roots());
        strip_matching_file_text(&mut mixed, "unrelated user text", &paths);
        assert_eq!(mixed.items.len(), 1);
        assert_eq!(mixed.items[0].representations[0].standard, Some(StandardFormat::Text));
    }
}
