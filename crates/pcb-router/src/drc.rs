//! A small copper clearance check: tracks, vias and pads of different nets
//! on a shared layer. Pads count as their (rotated) rectangle, or their
//! circle, which is what the router keeps clear of.

use std::collections::{BTreeSet, HashMap};

use pcb_core::geometry::{dist, point_in_polygon, point_segment_distance, segment_segment_distance};
use pcb_core::transform::board_to_local;
use pcb_core::placement::{decoupling_report, DecouplingConfig, DecouplingIssue};
use pcb_core::{BoardSnapshot, DrcKind, DrcMarker, ItemId, LayerId, NetId, Pad, PadShape};

use crate::config::RouteConfig;

#[derive(Debug, Clone, PartialEq)]
pub struct Violation {
    pub a: ItemId,
    pub b: ItemId,
    pub gap_mm: f64,
    pub at: [f64; 2],
}

/// Copper shapes for the check.
pub(crate) enum Shape<'a> {
    Track { a: [f64; 2], b: [f64; 2], half: f64 },
    Disc { c: [f64; 2], r: f64 },
    Pad(&'a Pad),
}

pub(crate) struct Item<'a> {
    pub(crate) id: ItemId,
    pub(crate) net: NetId,
    pub(crate) layers: Vec<LayerId>,
    pub(crate) shape: Shape<'a>,
    pub(crate) lo: [f64; 2],
    pub(crate) hi: [f64; 2],
}

/// Copper items of the board, with their bounding boxes.
pub(crate) fn board_items(board: &BoardSnapshot) -> Vec<Item<'_>> {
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
    items
}

const CELL_MM: f64 = 2.0;

/// Pairs of items closer than `required(a.net, b.net)`: different nets
/// (net 0 counts as different from all) on a shared copper layer, not
/// both pads. With `only`, at least one item of each pair must be in it.
fn pairs(
    items: &[Item],
    required: &dyn Fn(NetId, NetId) -> f64,
    max_required: f64,
    only: Option<&BTreeSet<ItemId>>,
) -> Vec<(usize, usize, f64, f64)> {
    let cell = |v: f64| (v / CELL_MM).floor() as i64;
    let pad = max_required / 2.0;
    let cells_of = |it: &Item| {
        let (x0, x1) = (cell(it.lo[0] - pad), cell(it.hi[0] + pad));
        let (y0, y1) = (cell(it.lo[1] - pad), cell(it.hi[1] + pad));
        (x0..=x1).flat_map(move |x| (y0..=y1).map(move |y| (x, y)))
    };
    let mut grid: HashMap<(i64, i64), Vec<usize>> = HashMap::new();
    for (i, it) in items.iter().enumerate() {
        for c in cells_of(it) {
            grid.entry(c).or_default().push(i);
        }
    }
    let slack = 1e-3;
    let mut seen = vec![usize::MAX; items.len()];
    let mut out = Vec::new();
    for (i, a) in items.iter().enumerate() {
        for c in cells_of(a) {
            for &j in grid.get(&c).into_iter().flatten() {
                if j <= i || seen[j] == i {
                    continue;
                }
                seen[j] = i;
                let b = &items[j];
                if a.net == b.net && a.net != 0 {
                    continue;
                }
                if let Some(o) = only {
                    if !o.contains(&a.id) && !o.contains(&b.id) {
                        continue;
                    }
                }
                let req = required(a.net, b.net);
                if a.lo[0] > b.hi[0] + req || b.lo[0] > a.hi[0] + req || a.lo[1] > b.hi[1] + req || b.lo[1] > a.hi[1] + req {
                    continue;
                }
                if !a.layers.iter().any(|l| b.layers.contains(l)) {
                    continue;
                }
                if matches!((&a.shape, &b.shape), (Shape::Pad(_), Shape::Pad(_))) {
                    continue; // footprint geometry, not the router's business
                }
                let g = gap(&a.shape, &b.shape);
                if g < req - slack {
                    out.push((i, j, g, req));
                }
            }
        }
    }
    out
}

/// Pairs of items on different nets that share a copper layer and are
/// closer than `clearance` (with 1 µm of slack). With `only`, at least one
/// item of each pair must be in it.
pub fn clearance_violations(board: &BoardSnapshot, clearance: f64, only: Option<&BTreeSet<ItemId>>) -> Vec<Violation> {
    let items = board_items(board);
    pairs(&items, &|_, _| clearance, clearance, only)
        .into_iter()
        .map(|(i, j, gap_mm, _)| {
            let (a, b) = (&items[i], &items[j]);
            let at = [(a.lo[0] + a.hi[0] + b.lo[0] + b.hi[0]) / 4.0, (a.lo[1] + a.hi[1] + b.lo[1] + b.hi[1]) / 4.0];
            Violation { a: a.id, b: b.id, gap_mm, at }
        })
        .collect()
}

/// The whole board: the copper checks, then the decoupling warnings
/// (SPEC 13.3).
pub fn check_board(board: &BoardSnapshot, cfg: &RouteConfig) -> Vec<DrcMarker> {
    let mut out = check_copper(board, cfg);
    out.extend(decoupling_markers(board, &cfg.decoupling));
    out.extend(part_rule_markers(board, &cfg.part_rules, &cfg.decoupling));
    out
}

/// One `PartRule` marker per miss of a confirmed part-table rule (SPEC
/// 14.8a), at the pad it names or the part's first pad.
pub fn part_rule_markers(board: &BoardSnapshot, tables: &[pcb_core::part_rules::PartRules], cfg: &DecouplingConfig) -> Vec<DrcMarker> {
    pcb_core::part_rules::check_part_rules(board, tables, cfg)
        .into_iter()
        .filter_map(|m| {
            let fp = board.footprints.get(&m.reference)?;
            let pad = m.pad.as_ref().and_then(|n| fp.pads.iter().find(|p| &p.pad_number == n)).or(fp.pads.first())?;
            Some(DrcMarker {
                kind: DrcKind::PartRule,
                a: pad.id,
                b: None,
                layer: pad.copper_layers().next().unwrap_or(LayerId::FCu),
                at: pad.position,
                gap_mm: m.gap_mm,
                required_mm: m.required_mm,
                detail: Some(m.text),
            })
        })
        .collect()
}

/// Markers that count as violations (warnings left out).
pub fn violations(markers: &[DrcMarker]) -> usize {
    markers.iter().filter(|m| !m.kind.is_warning()).count()
}

/// One `Decoupling` marker per issue: at the pad for a pin without a cap,
/// at the cap's rail pad for the others (SPEC 13.3).
pub fn decoupling_markers(board: &BoardSnapshot, cfg: &DecouplingConfig) -> Vec<DrcMarker> {
    let pad_of = |r: &str, pred: &dyn Fn(&Pad) -> bool| board.footprints.get(r).and_then(|f| f.pads.iter().find(|p| pred(p)));
    decoupling_report(board, cfg)
        .into_iter()
        .filter_map(|issue| {
            let (pad, gap_mm) = match &issue {
                DecouplingIssue::PinWithoutCap { reference, pad, nearest_cap, .. } => {
                    (pad_of(reference, &|p| &p.pad_number == pad)?, nearest_cap.as_ref().map_or(0.0, |c| c.1))
                }
                DecouplingIssue::CapFar { cap, distance_mm, .. } => (pad_of(cap, &|p| p.net_id != 0)?, *distance_mm),
                DecouplingIssue::CapUnowned { cap, rail } => (pad_of(cap, &|p| p.net_id == *rail)?, 0.0),
            };
            let pad = if matches!(issue, DecouplingIssue::CapFar { .. }) {
                // The cap's rail pad, not its ground pad.
                let rails = pcb_core::placement::rail_nets(board);
                pad_of(issue.reference(), &|p| rails.contains(&p.net_id)).unwrap_or(pad)
            } else {
                pad
            };
            Some(DrcMarker {
                kind: DrcKind::Decoupling,
                a: pad.id,
                b: None,
                layer: pad.copper_layers().next().unwrap_or(LayerId::FCu),
                at: pad.position,
                gap_mm,
                required_mm: cfg.decap_max_mm,
                detail: Some(issue.describe(board)),
            })
        })
        .collect()
}

/// The copper checks (SPEC 11.9): clearance between nets (the larger of
/// the two nets' class clearances), tracks and vias closer than the edge
/// clearance to the outline, and plane pads the plane does not reach.
pub fn check_copper(board: &BoardSnapshot, cfg: &RouteConfig) -> Vec<DrcMarker> {
    let items = board_items(board);
    let classes = cfg.net_clearances(board);
    let cl = |n: NetId| classes.get(&n).copied().unwrap_or(cfg.clearance_mm);
    let max_required = classes.values().copied().fold(cfg.clearance_mm, f64::max);
    let mut out: Vec<DrcMarker> = pairs(&items, &|a, b| cl(a).max(cl(b)), max_required, None)
        .into_iter()
        .map(|(i, j, gap_mm, required_mm)| {
            let (a, b) = (&items[i], &items[j]);
            let layer = a.layers.iter().copied().find(|l| b.layers.contains(l)).unwrap_or(LayerId::FCu);
            DrcMarker { kind: DrcKind::Clearance, a: a.id, b: Some(b.id), layer, at: closest_between(&a.shape, &b.shape), gap_mm, required_mm, detail: None }
        })
        .collect();
    let outline = &board.outline;
    if outline.len() >= 3 {
        let edge = cfg.edge_clearance_mm;
        let n = outline.len();
        let edge_gap = |a: [f64; 2], b: [f64; 2]| {
            if !point_in_polygon(a, outline) || !point_in_polygon(b, outline) {
                return 0.0;
            }
            (0..n).map(|k| segment_segment_distance(a, b, outline[k], outline[(k + 1) % n])).fold(f64::INFINITY, f64::min)
        };
        for it in &items {
            let (gap_mm, at) = match &it.shape {
                Shape::Track { a, b, half } => ((edge_gap(*a, *b) - half).max(0.0), [(a[0] + b[0]) / 2.0, (a[1] + b[1]) / 2.0]),
                Shape::Disc { c, r } => ((edge_gap(*c, *c) - r).max(0.0), *c),
                Shape::Pad(_) => continue,
            };
            if gap_mm < edge - 1e-3 {
                out.push(DrcMarker { kind: DrcKind::Edge, a: it.id, b: None, layer: it.layers[0], at, gap_mm, required_mm: edge, detail: None });
            }
        }
    }
    // Plane-net pads the plane does not reach (SPEC 12.7).
    let pads: HashMap<ItemId, &Pad> = board.pads().map(|p| (p.id, p)).collect();
    for (_, id) in pcb_core::ratsnest::plane_report(board) {
        if let Some(p) = pads.get(&id) {
            let layer = p.copper_layers().next().unwrap_or(LayerId::FCu);
            out.push(DrcMarker { kind: DrcKind::Unconnected, a: id, b: None, layer, at: p.position, gap_mm: 0.0, required_mm: 0.0, detail: None });
        }
    }
    out
}

/// Edge-to-edge gap between two copper items (tracks, vias or pads), for
/// the viewer's measure tool (SPEC 12.9). `None` if either is unknown.
pub fn item_gap(board: &BoardSnapshot, a: ItemId, b: ItemId) -> Option<f64> {
    let items = board_items(board);
    let find = |id: ItemId| items.iter().find(|i| i.id == id);
    let (x, y) = (find(a)?, find(b)?);
    Some(match (&x.shape, &y.shape) {
        (Shape::Pad(p), Shape::Pad(q)) => {
            // Each pad's outline edges against the other pad.
            let edges = |p: &Pad| -> Vec<([f64; 2], [f64; 2])> {
                let (hx, hy) = (p.size_mm[0] / 2.0, p.size_mm[1] / 2.0);
                let c = [[-hx, -hy], [hx, -hy], [hx, hy], [-hx, hy]]
                    .map(|l| pcb_core::transform::local_to_board(p.position, p.rotation_deg, l));
                (0..4).map(|k| (c[k], c[(k + 1) % 4])).collect()
            };
            let d1 = edges(q).iter().map(|(s, e)| pad_segment_distance(p, *s, *e)).fold(f64::INFINITY, f64::min);
            let d2 = edges(p).iter().map(|(s, e)| pad_segment_distance(q, *s, *e)).fold(f64::INFINITY, f64::min);
            d1.min(d2)
        }
        (s, t) => gap(s, t).max(0.0),
    })
}

/// A point between two shapes, for placing a marker.
fn closest_between(a: &Shape, b: &Shape) -> [f64; 2] {
    let centre = |s: &Shape| match s {
        Shape::Track { a, b, .. } => [(a[0] + b[0]) / 2.0, (a[1] + b[1]) / 2.0],
        Shape::Disc { c, .. } => *c,
        Shape::Pad(p) => p.position,
    };
    let near = |s: &Shape, q: [f64; 2]| match s {
        Shape::Track { a, b, .. } => closest_on_segment(q, *a, *b),
        _ => centre(s),
    };
    let cb = centre(b);
    let pa = near(a, cb);
    let pb = near(b, pa);
    [(pa[0] + pb[0]) / 2.0, (pa[1] + pb[1]) / 2.0]
}

fn closest_on_segment(p: [f64; 2], a: [f64; 2], b: [f64; 2]) -> [f64; 2] {
    let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
    let l2 = dx * dx + dy * dy;
    if l2 == 0.0 {
        return a;
    }
    let t = (((p[0] - a[0]) * dx + (p[1] - a[1]) * dy) / l2).clamp(0.0, 1.0);
    [a[0] + t * dx, a[1] + t * dy]
}

pub(crate) fn gap(a: &Shape, b: &Shape) -> f64 {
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
pub(crate) fn pad_segment_distance(p: &Pad, a: [f64; 2], b: [f64; 2]) -> f64 {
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
