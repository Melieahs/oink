//! Computes exterior non-overlapping InputCapture pointer barriers from portal zone geometry.

use std::num::NonZeroU32;

use ashpd::desktop::input_capture::{Barrier, BarrierID, BarrierPosition, Region};
use oink_foundation::geom::Rect;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ZoneRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl ZoneRect {
    pub(crate) fn from_region(r: &Region) -> Option<Self> {
        let w = i32::try_from(r.width()).ok()?;
        let h = i32::try_from(r.height()).ok()?;
        if w <= 0 || h <= 0 {
            return None;
        }
        Some(Self {
            x: r.x_offset(),
            y: r.y_offset(),
            w,
            h,
        })
    }

    pub(crate) fn right(self) -> i32 {
        self.x + self.w
    }

    pub(crate) fn bottom(self) -> i32 {
        self.y + self.h
    }

    pub(crate) fn as_rect(self) -> Rect {
        Rect::new(f64::from(self.x), f64::from(self.y), f64::from(self.w), f64::from(self.h))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct BarrierSpec {
    pub id: BarrierID,
    pub edge: Edge,
    pub zone: Rect,
    pub position: BarrierPosition,
}

impl BarrierSpec {
    pub(crate) fn to_portal(self) -> Barrier {
        Barrier::new(self.id, self.position)
    }
}

/// Subtract open `[c_start, c_end)` from disjoint sorted open intervals `[start, end)`.
fn subtract_interval(intervals: Vec<(i32, i32)>, c_start: i32, c_end: i32) -> Vec<(i32, i32)> {
    if c_end <= c_start {
        return intervals;
    }
    let mut out = Vec::with_capacity(intervals.len() + 1);
    for (s, e) in intervals {
        if c_end <= s || c_start >= e {
            out.push((s, e));
            continue;
        }
        if s < c_start {
            out.push((s, c_start));
        }
        if c_end < e {
            out.push((c_end, e));
        }
    }
    out
}

/// Build exterior pointer barriers along the outer perimeter of `zones`.
/// Shared internal seams between neighboring zones are excluded.
pub(crate) fn compute_barriers(zones: &[ZoneRect]) -> Vec<BarrierSpec> {
    let mut out = Vec::new();
    let mut next_id: u32 = 1;

    let mut push_spec = |edge: Edge, zone: Rect, pos: BarrierPosition| {
        if let Some(id) = NonZeroU32::new(next_id) {
            next_id += 1;
            out.push(BarrierSpec {
                id,
                edge,
                zone,
                position: pos,
            });
        }
    };

    for (i, z) in zones.iter().copied().enumerate() {
        if z.w <= 0 || z.h <= 0 {
            continue;
        }
        let rect = z.as_rect();

        // Left edge at x = z.x (exterior column on left is z.x - 1).
        let mut left = vec![(z.y, z.bottom())];
        // Right edge at x = z.right() (exterior column on right is z.right()).
        let mut right = vec![(z.y, z.bottom())];
        // Top edge at y = z.y (exterior row above is z.y - 1).
        let mut top = vec![(z.x, z.right())];
        // Bottom edge at y = z.bottom() (exterior row below is z.bottom()).
        let mut bottom = vec![(z.x, z.right())];

        for (j, o) in zones.iter().copied().enumerate() {
            if i == j || o.w <= 0 || o.h <= 0 {
                continue;
            }
            if o.x < z.x && o.right() >= z.x {
                left = subtract_interval(left, o.y, o.bottom());
            }
            if o.x <= z.right() && o.right() > z.right() {
                right = subtract_interval(right, o.y, o.bottom());
            }
            if o.y < z.y && o.bottom() >= z.y {
                top = subtract_interval(top, o.x, o.right());
            }
            if o.y <= z.bottom() && o.bottom() > z.bottom() {
                bottom = subtract_interval(bottom, o.x, o.right());
            }
        }

        for (s, e) in left {
            if e > s {
                push_spec(Edge::Left, rect, BarrierPosition::new(z.x, s, z.x, e - 1));
            }
        }
        for (s, e) in right {
            if e > s {
                push_spec(
                    Edge::Right,
                    rect,
                    BarrierPosition::new(z.right(), s, z.right(), e - 1),
                );
            }
        }
        for (s, e) in top {
            if e > s {
                push_spec(Edge::Top, rect, BarrierPosition::new(s, z.y, e - 1, z.y));
            }
        }
        for (s, e) in bottom {
            if e > s {
                push_spec(
                    Edge::Bottom,
                    rect,
                    BarrierPosition::new(s, z.bottom(), e - 1, z.bottom()),
                );
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tuple(b: &BarrierSpec) -> (Edge, (i32, i32, i32, i32)) {
        (b.edge, b.position.as_tuple())
    }

    #[test]
    fn dual_kde_setup_excludes_shared_seam_and_splits_overhanging_edge() {
        let dp1 = ZoneRect {
            x: 0,
            y: 547,
            w: 2048,
            h: 1152,
        };
        let dp2 = ZoneRect {
            x: 2048,
            y: 0,
            w: 1152,
            h: 2048,
        };
        let barriers = compute_barriers(&[dp1, dp2]);
        let tuples: Vec<_> = barriers.iter().map(tuple).collect();

        // DP-1 right edge (x = 2048, y in [547, 1699)) touches DP-2 -> must not exist.
        assert!(!tuples.iter().any(|(e, (x1, ..))| *e == Edge::Right && *x1 == 2048));
        assert!(tuples.contains(&(Edge::Left, (0, 547, 0, 1698))));
        assert!(tuples.contains(&(Edge::Top, (0, 547, 2047, 547))));
        assert!(tuples.contains(&(Edge::Bottom, (0, 1699, 2047, 1699))));

        // DP-2 left edge splits around [547, 1699) into upper [0, 547) and lower [1699, 2048).
        assert!(tuples.contains(&(Edge::Left, (2048, 0, 2048, 546))));
        assert!(tuples.contains(&(Edge::Left, (2048, 1699, 2048, 2047))));
        assert!(tuples.contains(&(Edge::Right, (3200, 0, 3200, 2047))));
        assert!(tuples.contains(&(Edge::Top, (2048, 0, 3199, 0))));
        assert!(tuples.contains(&(Edge::Bottom, (2048, 2048, 3199, 2048))));
        assert_eq!(barriers.len(), 8);
    }

    #[test]
    fn single_monitor_has_four_exterior_barriers() {
        let zones = [ZoneRect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1080,
        }];
        let tuples: Vec<_> = compute_barriers(&zones).iter().map(tuple).collect();
        assert_eq!(
            tuples,
            vec![
                (Edge::Left, (0, 0, 0, 1079)),
                (Edge::Right, (1920, 0, 1920, 1079)),
                (Edge::Top, (0, 0, 1919, 0)),
                (Edge::Bottom, (0, 1080, 1919, 1080)),
            ]
        );
    }
}
