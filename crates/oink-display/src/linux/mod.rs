//! Linux (Wayland) display backend via `wl_output` + `xdg-output-unstable-v1`.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use oink_foundation::Point;
use oink_foundation::display::{DisplayInfo, REFERENCE_DIAGONAL_METERS};
use oink_foundation::geom::{Rect, Size};
use wayland_client::protocol::{wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};

use crate::{ChangeHandler, DisplayBackend, DisplayError};

pub(crate) fn backend() -> Result<Box<dyn DisplayBackend>, DisplayError> {
    let conn = Connection::connect_to_env()
        .map_err(|e| DisplayError::Platform(format!("Wayland connection failed: {e}")))?;
    Ok(Box::new(LinuxDisplays {
        conn,
        handlers: Arc::new(Mutex::new(Vec::new())),
        watcher_started: Mutex::new(false),
    }))
}

struct LinuxDisplays {
    conn: Connection,
    handlers: Arc<Mutex<Vec<ChangeHandler>>>,
    watcher_started: Mutex<bool>,
}

impl std::fmt::Debug for LinuxDisplays {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinuxDisplays").finish_non_exhaustive()
    }
}

impl DisplayBackend for LinuxDisplays {
    fn displays(&self) -> Result<Vec<DisplayInfo>, DisplayError> {
        enumerate(&self.conn)
    }

    fn watch(&self, on_change: ChangeHandler) -> Result<(), DisplayError> {
        self.handlers
            .lock()
            .map_err(|_| DisplayError::Platform("display watcher handlers lock poisoned".into()))?
            .push(on_change);
        let mut started = self
            .watcher_started
            .lock()
            .map_err(|_| DisplayError::Platform("display watcher state lock poisoned".into()))?;
        if !*started {
            spawn_watcher(Arc::clone(&self.handlers))?;
            *started = true;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
struct RawOutput {
    global_name: u32,
    connector: Option<String>,
    description: Option<String>,
    make: String,
    model: String,
    wl_position: (i32, i32),
    physical_mm: (i32, i32),
    transform: u16,
    scale: i32,
    mode_pixels: Option<(u32, u32)>,
    logical_pos: Option<(i32, i32)>,
    logical_size: Option<(i32, i32)>,
}

impl RawOutput {
    fn to_display_info(&self) -> Option<DisplayInfo> {
        let mut rotation_deg = self.transform;
        if rotation_deg >= 360 {
            rotation_deg %= 360;
        }
        let bounds = match (self.logical_pos, self.logical_size) {
            (Some((x, y)), Some((w, h))) if w > 0 && h > 0 => Rect::new(f64::from(x), f64::from(y), f64::from(w), f64::from(h)),
            _ => {
                let (mw, mh) = self.mode_pixels?;
                let scale = f64::from(self.scale.max(1));
                let (w, h) = if rotation_deg == 90 || rotation_deg == 270 {
                    (f64::from(mh) / scale, f64::from(mw) / scale)
                } else {
                    (f64::from(mw) / scale, f64::from(mh) / scale)
                };
                if w <= 0.0 || h <= 0.0 {
                    return None;
                }
                Rect::new(f64::from(self.wl_position.0), f64::from(self.wl_position.1), w, h)
            }
        };

        let (mut pw, mut ph) = self.mode_pixels.unwrap_or((
            bounds.w.round().max(1.0) as u32,
            bounds.h.round().max(1.0) as u32,
        ));
        if needs_swap(f64::from(pw), f64::from(ph), &bounds)
            || (bounds.w == bounds.h && (rotation_deg == 90 || rotation_deg == 270))
        {
            std::mem::swap(&mut pw, &mut ph);
        }

        let reference_extent = reference_extent(
            f64::from(self.physical_mm.0) * 0.001,
            f64::from(self.physical_mm.1) * 0.001,
            &bounds,
            pw,
            ph,
        );

        let connector = self
            .connector
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("");
        let make = self.make.trim();
        let model = self.model.trim();
        let description = self
            .description
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let key = if !connector.is_empty() {
            match (make.is_empty(), model.is_empty()) {
                (false, false) => format!("{connector}:{make}:{model}"),
                (true, false) => format!("{connector}:{model}"),
                _ => connector.to_owned(),
            }
        } else if !model.is_empty() {
            format!("wl:{make}:{model}:{}", self.global_name)
        } else {
            format!("wl-output-{}", self.global_name)
        };

        let name = if !model.is_empty() {
            model.to_owned()
        } else if let Some(desc) = description {
            desc.to_owned()
        } else if !connector.is_empty() {
            connector.to_owned()
        } else {
            format!("Display {}", self.global_name)
        };

        let is_builtin = connector.starts_with("eDP")
            || connector.starts_with("LVDS")
            || connector.starts_with("DSI");
        let is_virtual = connector.starts_with("VIRTUAL")
            || connector.starts_with("HEADLESS")
            || looks_virtual(&name)
            || description.is_some_and(looks_virtual);

        Some(DisplayInfo {
            key,
            name,
            bounds,
            pixel_width: pw,
            pixel_height: ph,
            reference_extent,
            rotation_deg,
            is_primary: false,
            is_builtin,
            is_virtual,
        })
    }
}

fn finalize_displays(mut out: Vec<DisplayInfo>) -> Vec<DisplayInfo> {
    if out.is_empty() {
        return out;
    }
    let origin = Point::new(0.0, 0.0);
    let primary_idx = out
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| {
            let a_origin = !a.bounds.contains(origin);
            let b_origin = !b.bounds.contains(origin);
            let a_dist = a.bounds.x.abs() + a.bounds.y.abs();
            let b_dist = b.bounds.x.abs() + b.bounds.y.abs();
            a_origin
                .cmp(&b_origin)
                .then(a_dist.total_cmp(&b_dist))
                .then(a.bounds.x.total_cmp(&b.bounds.x))
                .then(a.bounds.y.total_cmp(&b.bounds.y))
                .then(a.key.cmp(&b.key))
        })
        .map(|(i, _)| i)
        .unwrap_or(0);
    out[primary_idx].is_primary = true;
    out.sort_by(|a, b| {
        b.is_primary
            .cmp(&a.is_primary)
            .then(a.bounds.x.total_cmp(&b.bounds.x))
            .then(a.bounds.y.total_cmp(&b.bounds.y))
            .then(a.key.cmp(&b.key))
    });
    out
}

fn enumerate(conn: &Connection) -> Result<Vec<DisplayInfo>, DisplayError> {
    let mut queue = conn.new_event_queue::<WaylandState>();
    let qh = queue.handle();
    let mut state = WaylandState::new(qh);
    let _registry = conn.display().get_registry(&queue.handle(), ());
    queue
        .roundtrip(&mut state)
        .map_err(|e| DisplayError::Platform(format!("Wayland roundtrip failed: {e}")))?;
    queue
        .roundtrip(&mut state)
        .map_err(|e| DisplayError::Platform(format!("Wayland output roundtrip failed: {e}")))?;
    if state.pending_xdg_roundtrip {
        queue
            .roundtrip(&mut state)
            .map_err(|e| DisplayError::Platform(format!("Wayland xdg-output roundtrip failed: {e}")))?;
    }
    let infos = state
        .outputs
        .values()
        .filter_map(|entry| entry.raw.to_display_info())
        .collect();
    Ok(finalize_displays(infos))
}

fn spawn_watcher(handlers: Arc<Mutex<Vec<ChangeHandler>>>) -> Result<(), DisplayError> {
    let conn = Connection::connect_to_env()
        .map_err(|e| DisplayError::Platform(format!("Wayland watcher connection failed: {e}")))?;
    let (tx, rx) = mpsc::channel::<()>();

    std::thread::Builder::new()
        .name("oink-display-notify".into())
        .spawn(move || {
            while rx.recv().is_ok() {
                std::thread::sleep(Duration::from_millis(150));
                while rx.try_recv().is_ok() {}
                let snapshot = handlers.lock().unwrap_or_else(|e| e.into_inner()).clone();
                for cb in snapshot {
                    cb();
                }
            }
        })
        .map_err(|e| DisplayError::Platform(format!("failed to spawn display notifier thread: {e}")))?;

    std::thread::Builder::new()
        .name("oink-display-wayland".into())
        .spawn(move || {
            let mut queue = conn.new_event_queue::<WaylandState>();
            let qh = queue.handle();
            let mut state = WaylandState::new(qh);
            let _registry = conn.display().get_registry(&queue.handle(), ());
            if queue.roundtrip(&mut state).is_err() || queue.roundtrip(&mut state).is_err() {
                tracing::warn!("Wayland display watcher initial roundtrip failed");
                return;
            }
            state.changed = false;
            loop {
                if queue.blocking_dispatch(&mut state).is_err() {
                    tracing::warn!("Wayland display watcher disconnected");
                    break;
                }
                if std::mem::take(&mut state.changed) && tx.send(()).is_err() {
                    break;
                }
            }
        })
        .map_err(|e| DisplayError::Platform(format!("failed to spawn Wayland display watcher: {e}")))?;

    Ok(())
}

struct OutputEntry {
    wl: wl_output::WlOutput,
    xdg: Option<zxdg_output_v1::ZxdgOutputV1>,
    raw: RawOutput,
}

struct WaylandState {
    qh: QueueHandle<Self>,
    xdg_manager: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    outputs: BTreeMap<u32, OutputEntry>,
    pending_xdg_roundtrip: bool,
    changed: bool,
}

impl WaylandState {
    fn new(qh: QueueHandle<Self>) -> Self {
        Self {
            qh,
            xdg_manager: None,
            outputs: BTreeMap::new(),
            pending_xdg_roundtrip: false,
            changed: false,
        }
    }

    fn bind_xdg_for(&mut self, name: u32) {
        let Some(manager) = self.xdg_manager.as_ref() else {
            return;
        };
        if let Some(entry) = self.outputs.get_mut(&name)
            && entry.xdg.is_none()
        {
            entry.xdg = Some(manager.get_xdg_output(&entry.wl, &self.qh, name));
            self.pending_xdg_roundtrip = true;
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for WaylandState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => {
                if interface == "wl_output" {
                    let wl: wl_output::WlOutput = registry.bind(name, version.min(4), qh, name);
                    state.outputs.insert(
                        name,
                        OutputEntry {
                            wl,
                            xdg: None,
                            raw: RawOutput {
                                global_name: name,
                                scale: 1,
                                ..Default::default()
                            },
                        },
                    );
                    state.bind_xdg_for(name);
                    state.changed = true;
                } else if interface == "zxdg_output_manager_v1" && state.xdg_manager.is_none() {
                    let mgr: zxdg_output_manager_v1::ZxdgOutputManagerV1 =
                        registry.bind(name, version.min(3), qh, ());
                    state.xdg_manager = Some(mgr);
                    let names: Vec<u32> = state.outputs.keys().copied().collect();
                    for id in names {
                        state.bind_xdg_for(id);
                    }
                }
            }
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(entry) = state.outputs.remove(&name) {
                    if let Some(xdg) = entry.xdg {
                        xdg.destroy();
                    }
                    if entry.wl.version() >= 3 {
                        entry.wl.release();
                    }
                    state.changed = true;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<zxdg_output_manager_v1::ZxdgOutputManagerV1, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &zxdg_output_manager_v1::ZxdgOutputManagerV1,
        _: zxdg_output_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_output::WlOutput, u32> for WaylandState {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        output_name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(entry) = state.outputs.get_mut(output_name) else {
            return;
        };
        match event {
            wl_output::Event::Geometry {
                x,
                y,
                physical_width,
                physical_height,
                make,
                model,
                transform,
                ..
            } => {
                entry.raw.wl_position = (x, y);
                entry.raw.physical_mm = (physical_width, physical_height);
                entry.raw.make = make;
                entry.raw.model = model;
                entry.raw.transform = transform_to_deg(transform);
            }
            wl_output::Event::Mode {
                flags,
                width,
                height,
                ..
            } => {
                let is_current = match flags {
                    WEnum::Value(mode) => mode.contains(wl_output::Mode::Current),
                    WEnum::Unknown(raw) => (raw & 0x1) != 0,
                };
                if (is_current || entry.raw.mode_pixels.is_none()) && width > 0 && height > 0 {
                    entry.raw.mode_pixels = Some((width as u32, height as u32));
                }
            }
            wl_output::Event::Scale { factor } => {
                if factor > 0 {
                    entry.raw.scale = factor;
                }
            }
            wl_output::Event::Name { name } => {
                if entry.raw.connector.is_none() && !name.is_empty() {
                    entry.raw.connector = Some(name);
                }
            }
            wl_output::Event::Description { description } => {
                if entry.raw.description.is_none() && !description.is_empty() {
                    entry.raw.description = Some(description);
                }
            }
            wl_output::Event::Done => {
                state.changed = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, u32> for WaylandState {
    fn event(
        state: &mut Self,
        _: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        output_name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(entry) = state.outputs.get_mut(output_name) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                entry.raw.logical_pos = Some((x, y));
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                if width > 0 && height > 0 {
                    entry.raw.logical_size = Some((width, height));
                }
            }
            zxdg_output_v1::Event::Name { name } => {
                if !name.is_empty() {
                    entry.raw.connector = Some(name);
                }
            }
            zxdg_output_v1::Event::Description { description } => {
                if !description.is_empty() {
                    entry.raw.description = Some(description);
                }
            }
            zxdg_output_v1::Event::Done => {
                state.changed = true;
            }
            _ => {}
        }
    }
}

fn transform_to_deg(transform: WEnum<wl_output::Transform>) -> u16 {
    match transform {
        WEnum::Value(wl_output::Transform::Normal | wl_output::Transform::Flipped) => 0,
        WEnum::Value(wl_output::Transform::_90 | wl_output::Transform::Flipped90) => 90,
        WEnum::Value(wl_output::Transform::_180 | wl_output::Transform::Flipped180) => 180,
        WEnum::Value(wl_output::Transform::_270 | wl_output::Transform::Flipped270) => 270,
        _ => 0,
    }
}

fn needs_swap(w: f64, h: f64, bounds: &Rect) -> bool {
    w > 0.0 && h > 0.0 && bounds.w != bounds.h && w != h && ((w > h) != (bounds.w > bounds.h))
}

fn reference_extent(w: f64, h: f64, bounds: &Rect, pixel_w: u32, pixel_h: u32) -> Option<Size> {
    if !(w.is_finite() && h.is_finite()) || w <= 0.001 || h <= 0.001 {
        return None;
    }
    let (w, h) = if needs_swap(w, h, bounds) { (h, w) } else { (w, h) };
    const FAKE_PIXELS_PER_METER: f64 = 2835.0;
    let is_fake = |len: f64, units: f64| units > 0.0 && (units / FAKE_PIXELS_PER_METER - len).abs() < 0.001;
    if (is_fake(w, bounds.w) && is_fake(h, bounds.h))
        || (is_fake(w, f64::from(pixel_w)) && is_fake(h, f64::from(pixel_h)))
    {
        return None;
    }
    Some(Size::new(
        w / REFERENCE_DIAGONAL_METERS,
        h / REFERENCE_DIAGONAL_METERS,
    ))
}

fn looks_virtual(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    [
        "virtual",
        "dummy",
        "headless",
        "vnc",
        "remote display",
        "parsec",
        "deskpad",
    ]
    .iter()
    .any(|k| n.contains(k))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_dual_kde_scaled_and_rotated_outputs() {
        let dp1_raw = RawOutput {
            global_name: 1,
            connector: Some("DP-1".into()),
            description: Some("DP-1 Monitor".into()),
            make: "Vendor".into(),
            model: "Main27".into(),
            wl_position: (0, 547),
            physical_mm: (597, 336),
            transform: transform_to_deg(WEnum::Value(wl_output::Transform::Normal)),
            scale: 2,
            mode_pixels: Some((2560, 1440)),
            logical_pos: Some((0, 547)),
            logical_size: Some((2048, 1152)),
        };
        let dp2_raw = RawOutput {
            global_name: 2,
            connector: Some("DP-2".into()),
            description: Some("DP-2 Monitor".into()),
            make: "Vendor".into(),
            model: "Side27".into(),
            wl_position: (2048, 0),
            physical_mm: (597, 336),
            transform: transform_to_deg(WEnum::Value(wl_output::Transform::_90)),
            scale: 2,
            mode_pixels: Some((2560, 1440)),
            logical_pos: Some((2048, 0)),
            logical_size: Some((1152, 2048)),
        };

        let displays = finalize_displays(vec![
            dp2_raw.to_display_info().unwrap(),
            dp1_raw.to_display_info().unwrap(),
        ]);
        assert_eq!(displays.len(), 2);

        let dp1 = &displays[0];
        assert!(dp1.is_primary);
        assert_eq!(dp1.bounds, Rect::new(0.0, 547.0, 2048.0, 1152.0));
        assert_eq!((dp1.pixel_width, dp1.pixel_height), (2560, 1440));
        assert_eq!(dp1.rotation_deg, 0);
        assert!((dp1.pixels_per_unit() - 1.25).abs() < 1e-9);
        assert!(dp1.reference_extent.is_some_and(|s| s.w > s.h));

        let dp2 = &displays[1];
        assert!(!dp2.is_primary);
        assert_eq!(dp2.bounds, Rect::new(2048.0, 0.0, 1152.0, 2048.0));
        assert_eq!((dp2.pixel_width, dp2.pixel_height), (1440, 2560));
        assert_eq!(dp2.rotation_deg, 90);
        assert!((dp2.pixels_per_unit() - 1.25).abs() < 1e-9);
        assert!(dp2.reference_extent.is_some_and(|s| s.h > s.w));
    }

    #[test]
    fn live_wayland_displays_smoke_if_present() {
        if std::env::var_os("WAYLAND_DISPLAY").is_none() {
            return;
        }
        let backend = crate::platform_backend().expect("linux display backend");
        let list = backend.displays().expect("enumerate wayland outputs");
        assert!(!list.is_empty(), "expected at least one Wayland output");
        assert_eq!(list.iter().filter(|d| d.is_primary).count(), 1);
        for d in &list {
            eprintln!(
                "wayland display: key={} name={:?} bounds={:?} px={}x{} rot={} scale={:.3} primary={} ref={:?}",
                d.key,
                d.name,
                d.bounds,
                d.pixel_width,
                d.pixel_height,
                d.rotation_deg,
                d.pixels_per_unit(),
                d.is_primary,
                d.reference_extent
            );
        }
    }
}
