//! Linux (Wayland) clipboard backend via `ext_data_control_manager_v1`.

mod formats;
mod wayland;

use std::io::{self, Cursor};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use oink_foundation::DeviceId;
use oink_foundation::clipboard::{ClipData, ClipPlatform, ClipSnapshot, Sensitivity};
use oink_foundation::content::{ClipId, OfferId};

use self::formats::{LinuxTranslator, MIME_KDE_PASSWORD_HINT, build_inventory, is_kde_secret, mime_from_format};
use self::wayland::WaylandClient;
use crate::content::{self, Provider, ReaderGuard, Translator};
use crate::model::{Inventory, REPRESENTATION_BYTES, RepresentationId, Unavailable};
use crate::{CapturedClipboard, ChangeHandler, ClipboardBackend, ClipboardError, NativeSpec};

pub(crate) fn backend() -> Result<Box<dyn ClipboardBackend>, ClipboardError> {
    let client = WaylandClient::start()?;
    Ok(Box::new(LinuxClipboard {
        client: Arc::new(client),
    }))
}

#[derive(Debug)]
struct LinuxClipboard {
    client: Arc<WaylandClient>,
}

impl ClipboardBackend for LinuxClipboard {
    fn change_count(&self) -> u64 {
        self.client.change_count()
    }

    fn clipboard_key(&self) -> io::Result<[u8; 32]> {
        let (count, mut mimes) = self.client.current_meta();
        mimes.sort();
        let mut hasher = blake3::Hasher::new();
        hasher.update(&self.client.shared.boot_seed);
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
        Ok(formats::snapshot_from_provider(provider.as_ref(), captured.snapshot))
    }

    fn capture(&self, _data: &Path) -> Result<CapturedClipboard, ClipboardError> {
        let (count, mimes) = self.client.current_meta();
        let offer_id = OfferId {
            clip: ClipId {
                origin: DeviceId([0; 32]),
                seq: count,
            },
            generation: count,
        };
        let inventory = build_inventory(offer_id, &mimes);
        let sensitivity = match mimes.iter().find(|m| m.eq_ignore_ascii_case(MIME_KDE_PASSWORD_HINT)) {
            Some(hint_mime) => match self.client.read_mime(count, hint_mime, 256) {
                Ok(bytes) if is_kde_secret(&bytes) => Sensitivity::Concealed,
                Ok(_) => Sensitivity::Normal,
                Err(err) if content::reason(&err) == Unavailable::Superseded => return Err(ClipboardError::Busy),
                Err(_) => Sensitivity::Normal,
            },
            None => Sensitivity::Normal,
        };

        if self.client.change_count() != count {
            return Err(ClipboardError::Busy);
        }

        let provider: Arc<dyn Provider> = Arc::new(LinuxProvider {
            client: Arc::clone(&self.client),
            count,
            inventory: inventory.clone(),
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
        spec: NativeSpec,
        guard: ReaderGuard,
        current: ReaderGuard,
    ) -> Result<u64, ClipboardError> {
        current().map_err(|_| ClipboardError::Busy)?;
        let target = self.remote_target(spec.inventory.platform);
        let payload = formats::prepare_native_payload(&spec, target, &current)?;
        current().map_err(|_| ClipboardError::Busy)?;
        self.client.publish(payload, guard)
    }

    fn write(&self, items: &[ClipData], sensitivity: Sensitivity) -> Result<u64, ClipboardError> {
        let payload = formats::prepare_plain_payload(items, sensitivity)?;
        self.client.publish(payload, Arc::new(|| Ok(())))
    }

    fn watch(&self, on_change: ChangeHandler) -> Result<(), ClipboardError> {
        self.client
            .shared
            .handlers
            .lock()
            .map_err(|_| ClipboardError::Platform("clipboard handler lock poisoned".into()))?
            .push(on_change);
        Ok(())
    }

    fn set_watch_paused(&self, paused: bool) -> Result<(), ClipboardError> {
        self.client.shared.watch_paused.store(paused, Ordering::Release);
        Ok(())
    }
}

struct LinuxProvider {
    client: Arc<WaylandClient>,
    count: u64,
    inventory: Inventory,
}

impl LinuxProvider {
    fn check_current(&self) -> io::Result<()> {
        if self.client.change_count() == self.count {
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
        let bytes = self.client.read_mime(self.count, mime, REPRESENTATION_BYTES as usize)?;
        let guard = self.reader_guard(id)?;
        let cursor = Box::new(Cursor::new(SharedBytes(bytes)));
        content::guarded(cursor, guard)
    }

    fn reader_guard(&self, _id: RepresentationId) -> io::Result<ReaderGuard> {
        let client = Arc::clone(&self.client);
        let count = self.count;
        Ok(Arc::new(move || {
            if client.change_count() == count {
                Ok(())
            } else {
                Err(content::unavailable(Unavailable::Superseded))
            }
        }))
    }

    fn translator(&self) -> Arc<dyn Translator> {
        Arc::new(LinuxTranslator)
    }
}

struct SharedBytes(Arc<Vec<u8>>);

impl AsRef<[u8]> for SharedBytes {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}
