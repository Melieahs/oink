//! Converts InputCapture `Activated` signals into router-compatible edge crossing events.

use ashpd::desktop::input_capture::ActivatedBarrier;
use oink_foundation::Point;
use oink_foundation::geom::Rect;
use oink_foundation::input::{CapturedEvent, InputEvent, SourceKind};

use super::barriers::{BarrierSpec, Edge, ZoneRect};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ResolvedCrossing {
    pub edge: Edge,
    pub zone: Rect,
    pub clamped_cursor: Point,
    pub delta: (f64, f64),
}

fn clamp_interior(zone: Rect, p: Point) -> Point {
    let max_x = (zone.right() - 0.5).max(zone.x);
    let max_y = (zone.bottom() - 0.5).max(zone.y);
    Point::new(p.x.clamp(zone.x, max_x), p.y.clamp(zone.y, max_y))
}

fn pin_to_edge(zone: Rect, edge: Edge, raw: Point) -> (Point, (f64, f64)) {
    let interior = clamp_interior(zone, raw);
    match edge {
        Edge::Left => {
            let cursor = Point::new(zone.x, interior.y);
            let mag = (zone.x - raw.x).clamp(1.0, 200.0);
            (cursor, (-mag, 0.0))
        }
        Edge::Right => {
            let cursor = Point::new((zone.right() - 0.5).max(zone.x), interior.y);
            let mag = (raw.x - zone.right()).clamp(1.0, 200.0);
            (cursor, (mag, 0.0))
        }
        Edge::Top => {
            let cursor = Point::new(interior.x, zone.y);
            let mag = (zone.y - raw.y).clamp(1.0, 200.0);
            (cursor, (0.0, -mag))
        }
        Edge::Bottom => {
            let cursor = Point::new(interior.x, (zone.bottom() - 0.5).max(zone.y));
            let mag = (raw.y - zone.bottom()).clamp(1.0, 200.0);
            (cursor, (0.0, mag))
        }
    }
}

fn barrier_distance(spec: &BarrierSpec, p: Point) -> f64 {
    let t = spec.position.as_tuple();
    let (x1, y1, x2, y2) = (f64::from(t.0), f64::from(t.1), f64::from(t.2), f64::from(t.3));
    let min_x = x1.min(x2);
    let max_x = x1.max(x2);
    let min_y = y1.min(y2);
    let max_y = y1.max(y2);
    let cx = p.x.clamp(min_x, max_x);
    let cy = p.y.clamp(min_y, max_y);
    (p.x - cx).hypot(p.y - cy)
}

fn nearest_zone_edge(zones: &[ZoneRect], p: Point) -> Option<(Edge, Rect)> {
    let mut best: Option<(f64, Edge, Rect)> = None;
    for z in zones {
        let r = z.as_rect();
        let cx = p.x.clamp(r.x, r.right());
        let cy = p.y.clamp(r.y, r.bottom());
        let candidates = [
            (Edge::Left, (p.x - r.x).hypot(p.y - cy)),
            (Edge::Right, (p.x - r.right()).hypot(p.y - cy)),
            (Edge::Top, (p.x - cx).hypot(p.y - r.y)),
            (Edge::Bottom, (p.x - cx).hypot(p.y - r.bottom())),
        ];
        for (edge, dist) in candidates {
            if best.is_none_or(|(b_dist, _, _)| dist < b_dist) {
                best = Some((dist, edge, r));
            }
        }
    }
    best.map(|(_, edge, rect)| (edge, rect))
}

pub(crate) fn resolve_crossing(
    cursor_position: Option<(f32, f32)>,
    barrier_id: Option<ActivatedBarrier>,
    barriers: &[BarrierSpec],
    zones: &[ZoneRect],
) -> Option<ResolvedCrossing> {
    let spec = match barrier_id {
        Some(ActivatedBarrier::Barrier(id)) => barriers.iter().find(|b| b.id == id).copied(),
        _ => None,
    };

    let raw = cursor_position.map(|(x, y)| Point::new(f64::from(x), f64::from(y)));
    let (edge, zone, raw_point) = if let Some(spec) = spec {
        let p = raw.unwrap_or_else(|| {
            let t = spec.position.as_tuple();
            Point::new(
                f64::from(t.0 + t.2) * 0.5,
                f64::from(t.1 + t.3) * 0.5,
            )
        });
        (spec.edge, spec.zone, p)
    } else {
        let raw = raw?;
        if let Some(nearest) = barriers.iter().min_by(|a, b| {
            barrier_distance(a, raw).total_cmp(&barrier_distance(b, raw))
        }) {
            (nearest.edge, nearest.zone, raw)
        } else {
            let (edge, rect) = nearest_zone_edge(zones, raw)?;
            (edge, rect, raw)
        }
    };

    let (clamped_cursor, delta) = pin_to_edge(zone, edge, raw_point);
    Some(ResolvedCrossing {
        edge,
        zone,
        clamped_cursor,
        delta,
    })
}

/// Produce two sequential `CapturedEvent`s for `oink-routing`:
/// 1) A zero-delta event at `clamped_cursor` so `Router::pointer` anchors on this monitor
///    even when no local cursor position had been observed prior to barrier contact.
/// 2) An outward `PointerDelta` at the same edge coordinate so `Router::local_motion`
///    evaluates boundary crossing and gap/resistance rules cleanly.
pub(crate) fn synthesize_crossing(crossing: ResolvedCrossing, time_us: u64) -> [CapturedEvent; 2] {
    let prime = CapturedEvent {
        physical: true,
        event: InputEvent::PointerDelta { dx: 0.0, dy: 0.0 },
        source: SourceKind::Mouse,
        time_us,
        cursor: Some(crossing.clamped_cursor),
    };
    let step = CapturedEvent {
        physical: true,
        event: InputEvent::PointerDelta {
            dx: crossing.delta.0,
            dy: crossing.delta.1,
        },
        source: SourceKind::Mouse,
        time_us: time_us.saturating_add(1),
        cursor: Some(crossing.clamped_cursor),
    };
    [prime, step]
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use oink_foundation::DeviceId;
    use oink_foundation::display::DisplayInfo;
    use oink_foundation::input::{CaptureMode, Disposition, FeelProfile};
    use oink_foundation::session::Boot;
    use oink_routing::control::ControlMsg;
    use oink_routing::{Os, Output, Packet as Message, Router, RouterConfig, ScreenId, SimpleLayout};

    use super::*;
    use crate::linux::barriers::compute_barriers;

    #[test]
    fn synthesized_crossing_triggers_router_handoff_to_left_windows_peer() {
        const ME: DeviceId = DeviceId([1; 32]);
        const PEER: DeviceId = DeviceId([2; 32]);

        let zones = [
            ZoneRect {
                x: 0,
                y: 547,
                w: 2048,
                h: 1152,
            },
            ZoneRect {
                x: 2048,
                y: 0,
                w: 1152,
                h: 2048,
            },
        ];
        let barriers = compute_barriers(&zones);
        let dp1_left = barriers
            .iter()
            .find(|b| b.edge == Edge::Left && b.position.as_tuple().0 == 0)
            .expect("DP-1 left barrier");

        let mut layout = SimpleLayout::new();
        // Right computer (Linux DP-1 + DP-2) next to left computer (Windows)
        layout.add_screen(
            ScreenId::new(PEER, "win"),
            Rect::new(0.0, 0.0, 2560.0, 1440.0),
            Rect::new(0.0, 0.0, 250.0, 140.0),
        );
        layout.add_screen(
            ScreenId::new(ME, "DP-1"),
            Rect::new(0.0, 547.0, 2048.0, 1152.0),
            Rect::new(250.0, 0.0, 250.0, 140.0),
        );
        layout.add_screen(
            ScreenId::new(ME, "DP-2"),
            Rect::new(2048.0, 0.0, 1152.0, 2048.0),
            Rect::new(500.0, 0.0, 140.0, 250.0),
        );

        let mut router = Router::new(
            RouterConfig::new(Boot { device_id: ME, nonce: [1; 16] }, "cachy-me", Os::Other),
            Arc::new(layout),
        );
        router.set_local_displays(vec![
            DisplayInfo {
                key: "DP-1".into(),
                name: "DP-1".into(),
                bounds: Rect::new(0.0, 547.0, 2048.0, 1152.0),
                pixel_width: 2560,
                pixel_height: 1440,
                reference_extent: None,
                rotation_deg: 0,
                is_primary: true,
                is_builtin: false,
                is_virtual: false,
            },
            DisplayInfo {
                key: "DP-2".into(),
                name: "DP-2".into(),
                bounds: Rect::new(2048.0, 0.0, 1152.0, 2048.0),
                pixel_width: 1440,
                pixel_height: 2560,
                reference_extent: None,
                rotation_deg: 90,
                is_primary: false,
                is_builtin: false,
                is_virtual: false,
            },
        ]);
        assert!(router.attach_input(
            Boot {
                device_id: PEER,
                nonce: [2; 16],
            },
            [2; 16],
            true,
            false,
            FeelProfile::default(),
            1,
        ));
        router.input_message(
            PEER,
            Message::Control(ControlMsg::FocusState {
                lock_state: None,
                epoch: 0,
                holder: ME,
                scope: None,
                session: Some([2; 16]),
            }),
            2,
        );
        let _ = router.drain_outputs();

        let crossing = resolve_crossing(
            Some((-12.0, 1000.0)),
            Some(ActivatedBarrier::Barrier(dp1_left.id)),
            &barriers,
            &zones,
        )
        .expect("crossing resolved");
        assert_eq!(crossing.clamped_cursor, Point::new(0.0, 1000.0));
        assert!(crossing.delta.0 <= -1.0);

        let [prime, step] = synthesize_crossing(crossing, 10_000);
        let d0 = router.on_local_event(&prime, 10_000);
        let d1 = router.on_local_event(&step, 10_001);

        assert_eq!(d0, Disposition::Pass);
        assert_eq!(d1, Disposition::Swallow);
        assert_eq!(router.focus().holder, PEER);
        let outputs = router.drain_outputs();
        assert!(
            outputs
                .iter()
                .any(|o| matches!(o, Output::SetMode(CaptureMode::Remote { .. })))
        );
    }

    #[test]
    fn right_edge_clamps_strictly_inside_second_monitor() {
        let zones = [
            ZoneRect {
                x: 0,
                y: 547,
                w: 2048,
                h: 1152,
            },
            ZoneRect {
                x: 2048,
                y: 0,
                w: 1152,
                h: 2048,
            },
        ];
        let barriers = compute_barriers(&zones);
        let dp2_right = barriers
            .iter()
            .find(|b| b.edge == Edge::Right && b.position.as_tuple().0 == 3200)
            .expect("DP-2 right barrier");

        let crossing = resolve_crossing(
            Some((3215.0, 500.0)),
            Some(ActivatedBarrier::Barrier(dp2_right.id)),
            &barriers,
            &zones,
        )
        .expect("right crossing");
        assert!(dp2_right.zone.contains(crossing.clamped_cursor));
        assert!(crossing.clamped_cursor.x >= dp2_right.zone.right() - 1.0);
        assert!(crossing.delta.0 > 0.0);
    }
}
