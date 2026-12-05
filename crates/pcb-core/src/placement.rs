//! Placement checks and the placement score (SPEC 11.1, 11.4).
//!
//! * [`courtyard`]: a footprint's courtyard as a rectangle on the board.
//! * [`check_placement`]: overlaps, off-board and locked parts.
//! * [`ScoreIndex`]: wire length and crossings of each signal net's
//!   minimum spanning tree over its pad centres, with a fast "what if these
//!   parts moved" query for dragging.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

use crate::geometry::{dist, point_in_polygon, point_segment_distance, segments_intersect};
use crate::model::{is_power_net_name, BoardSnapshot, Footprint, LayerId, NetId};
use crate::transform::{local_to_board, sin_cos_deg};

/// Nets with this many pads or more are planes (as in the ratsnest).
pub const PLANE_NET_PADS: usize = 40;

/// Grow of the fallback courtyard round pads and drawings.
const FALLBACK_GROW_MM: f64 = 0.25;

/// How far a courtyard corner may stick out of the outline (edge
/// connectors and parts that overhang on purpose).
const OVERHANG_MM: f64 = 0.5;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlacementIssue {
    CourtyardOverlap { other: String },
    OffBoard,
    Locked,
}

impl PlacementIssue {
    /// `locked; overlaps U3, U7; off board`.
    pub fn describe(issues: &[PlacementIssue]) -> String {
        let overlaps: Vec<&str> = issues
            .iter()
            .filter_map(|i| match i {
                PlacementIssue::CourtyardOverlap { other } => Some(other.as_str()),
                _ => None,
            })
            .collect();
        let mut parts = Vec::new();
        if issues.contains(&PlacementIssue::Locked) {
            parts.push("locked".to_string());
        }
        if !overlaps.is_empty() {
            parts.push(format!("overlaps {}", overlaps.join(", ")));
        }
        if issues.contains(&PlacementIssue::OffBoard) {
            parts.push("off board".to_string());
        }
        parts.join("; ")
    }
}

/// The footprint's courtyard: four board-space corners of the box (in the
/// footprint's frame) round its courtyard drawings, or round its pads and
/// other drawings grown by 0.25 mm when it has none.
pub fn courtyard(fp: &Footprint) -> [[f64; 2]; 4] {
    let is_crtyd = |l: LayerId| matches!(l.kicad_name(), Some("F.CrtYd" | "B.CrtYd"));
    let mut pts: Vec<[f64; 2]> = fp
        .graphics
        .iter()
        .filter(|g| is_crtyd(g.layer))
        .flat_map(|g| g.shape.local_points().0)
        .collect();
    let mut grow = 0.0;
    if pts.is_empty() {
        grow = FALLBACK_GROW_MM;
        for p in &fp.pads {
            let (s, c) = sin_cos_deg(p.local_rotation_deg);
            let (hx, hy) = (p.size_mm[0] / 2.0, p.size_mm[1] / 2.0);
            for (x, y) in [(-hx, -hy), (hx, -hy), (hx, hy), (-hx, hy)] {
                pts.push([p.local_position[0] + x * c + y * s, p.local_position[1] - x * s + y * c]);
            }
        }
        pts.extend(
            fp.graphics
                .iter()
                .filter(|g| !g.layer.is_copper() && g.layer != LayerId::EdgeCuts)
                .flat_map(|g| g.shape.local_points().0),
        );
    }
    if pts.is_empty() {
        pts.push([0.0, 0.0]);
    }
    let lo = pts.iter().fold([f64::INFINITY; 2], |m, q| [m[0].min(q[0]), m[1].min(q[1])]);
    let hi = pts.iter().fold([f64::NEG_INFINITY; 2], |m, q| [m[0].max(q[0]), m[1].max(q[1])]);
    let (lo, hi) = ([lo[0] - grow, lo[1] - grow], [hi[0] + grow, hi[1] + grow]);
    [[lo[0], lo[1]], [hi[0], lo[1]], [hi[0], hi[1]], [lo[0], hi[1]]]
        .map(|q| local_to_board(fp.position, fp.rotation_deg, q))
}

/// The sides a footprint occupies, (front, back): its own, plus the other
/// one when it has through-hole pads.
fn sides(fp: &Footprint) -> (bool, bool) {
    let th = fp.pads.iter().any(|p| p.layers.contains(&LayerId::FCu) && p.layers.contains(&LayerId::BCu));
    let back = fp.layer == LayerId::BCu;
    (!back || th, back || th)
}

/// Whether two convex quads overlap by more than a sliver (separating axes).
pub fn quads_overlap(a: &[[f64; 2]; 4], b: &[[f64; 2]; 4]) -> bool {
    const EPS: f64 = 1e-3;
    for poly in [a, b] {
        for i in 0..4 {
            let (p, q) = (poly[i], poly[(i + 1) % 4]);
            let n = [q[1] - p[1], p[0] - q[0]];
            let len = n[0].hypot(n[1]);
            if len < 1e-12 {
                continue;
            }
            let proj = |pts: &[[f64; 2]; 4]| {
                pts.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| {
                    let d = (v[0] * n[0] + v[1] * n[1]) / len;
                    (lo.min(d), hi.max(d))
                })
            };
            let (a0, a1) = proj(a);
            let (b0, b1) = proj(b);
            if a1 <= b0 + EPS || b1 <= a0 + EPS {
                return false;
            }
        }
    }
    true
}

/// Issues with `fp` at its (proposed) pose on `board`. Footprints named in
/// `ignore` (the rest of a group being moved with it) are skipped.
pub fn check_placement(board: &BoardSnapshot, fp: &Footprint, ignore: &BTreeSet<String>) -> Vec<PlacementIssue> {
    let mut out = Vec::new();
    if fp.locked || board.footprints.get(&fp.reference).is_some_and(|f| f.locked) {
        out.push(PlacementIssue::Locked);
    }
    let mine = courtyard(fp);
    let (f, b) = sides(fp);
    for other in board.footprints.values() {
        if other.reference == fp.reference || ignore.contains(&other.reference) {
            continue;
        }
        let (of, ob) = sides(other);
        if !((f && of) || (b && ob)) {
            continue;
        }
        if quads_overlap(&mine, &courtyard(other)) {
            out.push(PlacementIssue::CourtyardOverlap { other: other.reference.clone() });
        }
    }
    if off_board(&board.outline, fp, &mine) {
        out.push(PlacementIssue::OffBoard);
    }
    out
}

/// Pairs of footprints whose courtyards overlap now, each pair once.
pub fn overlapping_pairs(board: &BoardSnapshot) -> Vec<(String, String)> {
    type Entry<'a> = (&'a Footprint, [[f64; 2]; 4], (bool, bool));
    let fps: Vec<Entry> =
        board.footprints.values().map(|f| (f, courtyard(f), sides(f))).collect();
    let mut out = Vec::new();
    for i in 0..fps.len() {
        for j in i + 1..fps.len() {
            let ((a, ca, (af, ab)), (b, cb, (bf, bb))) = (&fps[i], &fps[j]);
            if ((af & bf) || (ab & bb)) && quads_overlap(ca, cb) {
                out.push((a.reference.clone(), b.reference.clone()));
            }
        }
    }
    out
}

/// A pad centre outside the outline, or a courtyard corner more than
/// 0.5 mm outside it.
fn off_board(outline: &[[f64; 2]], fp: &Footprint, court: &[[f64; 2]; 4]) -> bool {
    if outline.len() < 3 {
        return false;
    }
    let edge_dist = |p: [f64; 2]| {
        (0..outline.len())
            .map(|i| point_segment_distance(p, outline[i], outline[(i + 1) % outline.len()]))
            .fold(f64::INFINITY, f64::min)
    };
    fp.pads.iter().any(|p| !point_in_polygon(p.position, outline))
        || court.iter().any(|c| !point_in_polygon(*c, outline) && edge_dist(*c) > OVERHANG_MM)
}

// ----- score ----------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct PlacementScore {
    pub wire_mm: f64,
    pub crossings: usize,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Edge {
    net: NetId,
    a: [f64; 2],
    b: [f64; 2],
}

/// Signal nets with at least two pads, and their pad counts: the nets the
/// score covers.
pub fn signal_nets(board: &BoardSnapshot) -> BTreeMap<NetId, usize> {
    let mut pads: BTreeMap<NetId, usize> = BTreeMap::new();
    for p in board.footprints.values().flat_map(|f| &f.pads) {
        if p.net_id != 0 {
            *pads.entry(p.net_id).or_default() += 1;
        }
    }
    pads.retain(|n, c| *c >= 2 && *c < PLANE_NET_PADS && !board.net_name(*n).is_some_and(is_power_net_name));
    pads
}

/// Prim's tree over `pts`; zero-length edges (stacked pads) are dropped.
fn mst(net: NetId, pts: &[[f64; 2]]) -> Vec<Edge> {
    let n = pts.len();
    if n < 2 {
        return Vec::new();
    }
    let mut inside = vec![false; n];
    let mut best = vec![(f64::INFINITY, 0usize); n];
    inside[0] = true;
    for j in 1..n {
        best[j] = (dist(pts[0], pts[j]), 0);
    }
    let mut out = Vec::with_capacity(n - 1);
    for _ in 1..n {
        let Some(k) = (0..n).filter(|j| !inside[*j]).min_by(|x, y| best[*x].0.total_cmp(&best[*y].0)) else {
            break;
        };
        inside[k] = true;
        if best[k].0 > 1e-9 {
            out.push(Edge { net, a: pts[best[k].1], b: pts[k] });
        }
        for j in 0..n {
            if !inside[j] {
                let d = dist(pts[k], pts[j]);
                if d < best[j].0 {
                    best[j] = (d, k);
                }
            }
        }
    }
    out
}

fn net_pad_points(board: &BoardSnapshot, nets: &BTreeSet<NetId>, moved: &[Footprint]) -> BTreeMap<NetId, Vec<[f64; 2]>> {
    let moved_refs: BTreeSet<&str> = moved.iter().map(|f| f.reference.as_str()).collect();
    let mut pts: BTreeMap<NetId, Vec<[f64; 2]>> = BTreeMap::new();
    let fps = board.footprints.values().filter(|f| !moved_refs.contains(f.reference.as_str())).chain(moved.iter());
    for p in fps.flat_map(|f| &f.pads) {
        if nets.contains(&p.net_id) {
            pts.entry(p.net_id).or_default().push(p.position);
        }
    }
    pts
}

fn crosses(e: &Edge, f: &Edge) -> bool {
    e.net != f.net && segments_intersect(e.a, e.b, f.a, f.b)
}

const CELL_MM: f64 = 5.0;

fn cells_of(e: &Edge) -> impl Iterator<Item = (i32, i32)> {
    let c = |v: f64| (v / CELL_MM).floor() as i32;
    let (x0, x1) = (c(e.a[0].min(e.b[0])), c(e.a[0].max(e.b[0])));
    let (y0, y1) = (c(e.a[1].min(e.b[1])), c(e.a[1].max(e.b[1])));
    (x0..=x1).flat_map(move |x| (y0..=y1).map(move |y| (x, y)))
}

/// The score's tree edges, indexed for crossing queries.
#[derive(Debug, Clone, Default)]
pub struct ScoreIndex {
    edges: Vec<Edge>,
    by_net: BTreeMap<NetId, Vec<usize>>,
    grid: HashMap<(i32, i32), Vec<usize>>,
    pub score: PlacementScore,
}

impl ScoreIndex {
    pub fn build(board: &BoardSnapshot) -> Self {
        let nets: BTreeSet<NetId> = signal_nets(board).into_keys().collect();
        let pts = net_pad_points(board, &nets, &[]);
        let mut ix = ScoreIndex::default();
        for (net, p) in &pts {
            for e in mst(*net, p) {
                let i = ix.edges.len();
                ix.by_net.entry(*net).or_default().push(i);
                for c in cells_of(&e) {
                    ix.grid.entry(c).or_default().push(i);
                }
                ix.score.wire_mm += dist(e.a, e.b);
                ix.edges.push(e);
            }
        }
        let mut crossings = 0;
        let mut seen = vec![usize::MAX; ix.edges.len()];
        for (i, e) in ix.edges.iter().enumerate() {
            for c in cells_of(e) {
                for &j in ix.grid.get(&c).into_iter().flatten() {
                    if j <= i || seen[j] == i {
                        continue;
                    }
                    seen[j] = i;
                    if crosses(e, &ix.edges[j]) {
                        crossings += 1;
                    }
                }
            }
        }
        ix.score.crossings = crossings;
        ix
    }

    /// Crossings between `extra` and the indexed edges whose net is not in
    /// `skip`.
    fn crossings_with(&self, extra: &[Edge], skip: &BTreeSet<NetId>) -> usize {
        let mut n = 0;
        let mut seen: HashMap<usize, usize> = HashMap::new();
        for (k, e) in extra.iter().enumerate() {
            for c in cells_of(e) {
                for &j in self.grid.get(&c).into_iter().flatten() {
                    let f = &self.edges[j];
                    if skip.contains(&f.net) || seen.get(&j) == Some(&k) {
                        continue;
                    }
                    seen.insert(j, k);
                    if crosses(e, f) {
                        n += 1;
                    }
                }
            }
        }
        n
    }

    fn crossings_among(edges: &[Edge]) -> usize {
        let mut n = 0;
        for i in 0..edges.len() {
            for j in i + 1..edges.len() {
                if crosses(&edges[i], &edges[j]) {
                    n += 1;
                }
            }
        }
        n
    }

    /// The score if `moved` (footprints at new poses, pads recomputed)
    /// replaced the board's footprints of the same references.
    pub fn with_moved(&self, board: &BoardSnapshot, moved: &[Footprint]) -> PlacementScore {
        let signal: BTreeSet<NetId> = signal_nets(board).into_keys().collect();
        let affected: BTreeSet<NetId> =
            moved.iter().flat_map(|f| &f.pads).map(|p| p.net_id).filter(|n| signal.contains(n)).collect();
        if affected.is_empty() {
            return self.score;
        }
        let old: Vec<Edge> = affected
            .iter()
            .flat_map(|n| self.by_net.get(n).into_iter().flatten().map(|i| self.edges[*i]))
            .collect();
        let pts = net_pad_points(board, &affected, moved);
        let new: Vec<Edge> = pts.iter().flat_map(|(n, p)| mst(*n, p)).collect();
        let len = |es: &[Edge]| es.iter().map(|e| dist(e.a, e.b)).sum::<f64>();
        let old_x = self.crossings_with(&old, &affected) + Self::crossings_among(&old);
        let new_x = self.crossings_with(&new, &affected) + Self::crossings_among(&new);
        PlacementScore {
            wire_mm: self.score.wire_mm - len(&old) + len(&new),
            crossings: (self.score.crossings + new_x).saturating_sub(old_x),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo::DemoBoardGenerator;

    fn moved(board: &BoardSnapshot, r: &str, dx: f64, dy: f64, rot: f64) -> Footprint {
        let mut f = board.footprints[r].clone();
        f.position = [f.position[0] + dx, f.position[1] + dy];
        f.rotation_deg = crate::transform::normalize_deg(f.rotation_deg + rot);
        f.recompute_pads();
        f
    }

    #[test]
    fn incremental_score_matches_a_rebuild() {
        let board = DemoBoardGenerator::new().board();
        let ix = ScoreIndex::build(&board);
        assert!(ix.score.wire_mm > 0.0);
        for r in board.footprints.keys() {
            for (dx, dy, rot) in [(3.0, -2.0, 0.0), (-6.0, 4.0, 90.0), (0.0, 0.0, 180.0)] {
                let f = moved(&board, r, dx, dy, rot);
                let quick = ix.with_moved(&board, std::slice::from_ref(&f));
                let mut b2 = board.clone();
                b2.footprints.insert(r.clone(), f);
                let full = ScoreIndex::build(&b2).score;
                assert!((quick.wire_mm - full.wire_mm).abs() < 1e-6, "{r}: {quick:?} vs {full:?}");
                assert_eq!(quick.crossings, full.crossings, "{r} moved by {dx},{dy},{rot}");
            }
        }
    }

    #[test]
    fn overlaps_and_off_board_are_reported() {
        let board = DemoBoardGenerator::new().board();
        let refs: Vec<&String> = board.footprints.keys().collect();
        let (a, b) = (refs[0], refs[1]);
        let none = BTreeSet::new();
        for f in board.footprints.values() {
            let issues = check_placement(&board, f, &none);
            assert!(issues.is_empty(), "{} {issues:?}", f.reference);
        }
        assert!(overlapping_pairs(&board).is_empty());
        // On top of another part: overlap.
        let mut f = board.footprints[a].clone();
        f.position = board.footprints[b].position;
        f.recompute_pads();
        assert!(check_placement(&board, &f, &none).contains(&PlacementIssue::CourtyardOverlap { other: b.clone() }));
        // Not when the other part moves with it.
        let ig: BTreeSet<String> = [b.clone()].into();
        assert!(!check_placement(&board, &f, &ig).iter().any(|i| matches!(i, PlacementIssue::CourtyardOverlap { .. })));
        // Far outside the outline.
        let far = moved(&board, a, 500.0, 0.0, 0.0);
        assert!(check_placement(&board, &far, &none).contains(&PlacementIssue::OffBoard));
        let mut l = board.footprints[a].clone();
        l.locked = true;
        assert!(check_placement(&board, &l, &none).contains(&PlacementIssue::Locked));
        assert_eq!(
            PlacementIssue::describe(&[PlacementIssue::OffBoard, PlacementIssue::CourtyardOverlap { other: "U3".into() }]),
            "overlaps U3; off board"
        );
    }

    #[test]
    fn rotated_quads() {
        let sq = |c: [f64; 2], h: f64, deg: f64| [[-h, -h], [h, -h], [h, h], [-h, h]].map(|q| local_to_board(c, deg, q));
        assert!(quads_overlap(&sq([0.0, 0.0], 1.0, 0.0), &sq([1.5, 0.0], 1.0, 45.0)));
        assert!(!quads_overlap(&sq([0.0, 0.0], 1.0, 0.0), &sq([2.5, 0.0], 1.0, 45.0)));
        // Touching edges are not an overlap.
        assert!(!quads_overlap(&sq([0.0, 0.0], 1.0, 0.0), &sq([2.0, 0.0], 1.0, 0.0)));
    }
}
