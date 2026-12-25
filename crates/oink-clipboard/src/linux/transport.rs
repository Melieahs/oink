//! Transport abstraction over the two Linux clipboard routes:
//! `ext_data_control_manager_v1` (KDE/wlroots/COSMIC) and the XDG Clipboard portal (GNOME).

use std::io;
use std::sync::Arc;

use super::formats::WaylandPayload;
use super::wayland::SharedState;
use crate::ClipboardError;
use crate::content::ReaderGuard;

pub(super) trait Transport: Send + Sync + std::fmt::Debug {
    fn shared(&self) -> &Arc<SharedState>;
    fn change_count(&self) -> u64;
    fn current_meta(&self) -> (u64, Vec<String>);
    fn read_mime(&self, expected_count: u64, mime: &str, max_bytes: usize) -> io::Result<Arc<Vec<u8>>>;
    fn publish(&self, payload: WaylandPayload, guard: ReaderGuard) -> Result<u64, ClipboardError>;
}
