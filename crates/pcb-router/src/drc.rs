//! A small copper clearance check: tracks, vias and pads of different nets
//! on a shared layer. Pads count as their (rotated) rectangle, or their
//! circle, which is what the router keeps clear of.

use std::collections::BTreeSet;

use pcb_core::geometry::{dist, point_segment_distance, segment_segment_distance};
use pcb_core::transform::board_to_local;
use pcb_core::{BoardSnapshot, ItemId, LayerId, NetId, Pad, PadShape};

#[derive(Debug, Clone, PartialEq)]
pub struct Violation {
    pub a: ItemId,
    pub b: ItemId,
    pub gap_mm: f64,
    pub at: [f64; 2],
}

/// Copper shapes for the check.
enum Shape<'a> {
    Track { a: [f64; 2], b: [f64; 2], half: f64 },
    Disc { c: [f64; 2], r: f64 },
    Pad(&'a Pad),
}

struct Item<'a> {
    id: ItemId,
    net: NetId,
    layers: Vec<LayerId>,
    shape: Shape<'a>,
    lo: [f64; 2],
    hi: [f64; 2],
}

/// Pairs of items on different nets (net 0 counts as different from all)
/// that share a copper layer and are closer than `clearance` (with 1 µm of
/// slack). With `only`, at least one item of each pair must be in it.
pub fn clearance_violations(board: &BoardSnapshot, clearance: f64, only: Option<&BTreeSet<ItemId>>) -> Vec<Violation> {
    let mut items: Vec<Item> = Vec::new();
    for s in board.segments.values() {
        let h = s.width_mm / 2.0;
        items.push(Item {
            id: s.id,
            net: s.net_id,
            layers: vec![s.layer],
            shape: Shape::Track { a: s.start, b: s.end, half: h },
            lo: [s.start[0].min(s.end[0]) - h, s.start[1].min(s.end[1]) - h],
            hi: [s.start[0].max(s.end[0]) + h, s.start[1].max(s.end[1]) + h],
        });
    }
    for v in board.vias.values() {
        let r = v.diameter_mm / 2.0;
        let (a, b) = v.copper_span();
        items.push(Item {
            id: v.id,
            net: v.net_id,
            layers: pcb_core::COPPER_LAYERS[a..=b].to_vec(),
            shape: Shape::Disc { c: v.position, r },
            lo: [v.position[0] - r, v.position[1] - r],
            hi: [v.position[0] + r, v.position[1] + r],
        });
    }
    for p in board.footprints.values().flat_map(|f| &f.pads) {
        let (lo, hi) = p.bounds();
        items.push(Item { id: p.id, net: p.net_id, layers: p.copper_layers().collect(), shape: Shape::Pad(p), lo, hi });
    }

    let slack = 1e-3;
    let mut out = Vec::new();
    for i in 0..items.len() {
        for j in i + 1..items.len() {
            let (a, b) = (&items[i], &items[j]);
            if a.net == b.net && a.net != 0 {
                continue;
            }
            if let Some(o) = only {
                if !o.contains(&a.id) && !o.contains(&b.id) {
                    continue;
                }
            }
            if a.lo[0] > b.hi[0] + clearance
                || b.lo[0] > a.hi[0] + clearance
                || a.lo[1] > b.hi[1] + clearance
                || b.lo[1] > a.hi[1] + clearance
            {
                continue;
            }
            if !a.layers.iter().any(|l| b.layers.contains(l)) {
                continue;
            }
            if matches!((&a.shape, &b.shape), (Shape::Pad(_), Shape::Pad(_))) {
                continue; // footprint geometry, not the router's business
            }
            let gap = gap(&a.shape, &b.shape);
            if gap < clearance - slack {
                let at = [(a.lo[0] + a.hi[0] + b.lo[0] + b.hi[0]) / 4.0, (a.lo[1] + a.hi[1] + b.lo[1] + b.hi[1]) / 4.0];
                out.push(Violation { a: a.id, b: b.id, gap_mm: gap, at });
            }
        }
    }
    out
}

fn gap(a: &Shape, b: &Shape) -> f64 {
    match (a, b) {
        (Shape::Track { a: a0, b: a1, half: ha }, Shape::Track { a: b0, b: b1, half: hb }) => {
            segment_segment_distance(*a0, *a1, *b0, *b1) - ha - hb
        }
        (Shape::Track { a: s0, b: s1, half }, Shape::Disc { c, r }) | (Shape::Disc { c, r }, Shape::Track { a: s0, b: s1, half }) => {
            point_segment_distance(*c, *s0, *s1) - half - r
        }
        (Shape::Disc { c: c0, r: r0 }, Shape::Disc { c: c1, r: r1 }) => dist(*c0, *c1) - r0 - r1,
        (Shape::Pad(p), Shape::Track { a: s0, b: s1, half }) | (Shape::Track { a: s0, b: s1, half }, Shape::Pad(p)) => {
            pad_segment_distance(p, *s0, *s1) - half
        }
        (Shape::Pad(p), Shape::Disc { c, r }) | (Shape::Disc { c, r }, Shape::Pad(p)) => pad_segment_distance(p, *c, *c) - r,
        (Shape::Pad(_), Shape::Pad(_)) => f64::INFINITY,
    }
}

/// Distance from the segment (a, b) to a pad's copper (0 when touching).
fn pad_segment_distance(p: &Pad, a: [f64; 2], b: [f64; 2]) -> f64 {
    if p.shape == PadShape::Circle {
        let r = p.size_mm[0].min(p.size_mm[1]) / 2.0;
        return (point_segment_distance(p.position, a, b) - r).max(0.0);
    }
    let la = board_to_local(p.position, p.rotation_deg, a);
    let lb = board_to_local(p.position, p.rotation_deg, b);
    let (hx, hy) = (p.size_mm[0] / 2.0, p.size_mm[1] / 2.0);
    let corners = [[-hx, -hy], [hx, -hy], [hx, hy], [-hx, hy]];
    let inside = |q: [f64; 2]| q[0].abs() <= hx && q[1].abs() <= hy;
    if inside(la) || inside(lb) {
        return 0.0;
    }
    let mut d = f64::INFINITY;
    for k in 0..4 {
        d = d.min(segment_segment_distance(la, lb, corners[k], corners[(k + 1) % 4]));
    }
    d
}
