//! Placement checks and the placement score (SPEC 11.1, 11.4).
//!
//! * [`courtyard`]: a footprint's courtyard as a rectangle on the board.
//! * [`check_placement`]: overlaps, off-board and locked parts.
//! * [`ScoreIndex`]: wire length and crossings of each signal net's
//!   minimum spanning tree over its pad centres, with a fast "what if these
//!   parts moved" query for dragging.
//! * [`propose`]: placement proposals (SPEC 14.9).

mod companions;
pub mod propose;

pub use companions::{
    companions, decoupling_caps, decoupling_far, decoupling_report, follow_pose, followers, is_power_pin_function, rail_nets,
    CompanionMap,
    DecapLink, DecouplingConfig, DecouplingIssue, PartPose,
};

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

/// [`check_placement`] for many poses on one board: the other parts'
/// courtyards are worked out once, with a box round each to skip far ones.
pub struct Checker<'a> {
    board: &'a BoardSnapshot,
    others: Vec<Placed<'a>>,
}

/// A part as [`Checker`] holds it: reference, courtyard, sides, and the
/// box round the courtyard.
type Placed<'a> = (&'a str, [[f64; 2]; 4], (bool, bool), [f64; 4]);

fn quad_box(q: &[[f64; 2]; 4]) -> [f64; 4] {
    q.iter().fold([f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY], |b, p| {
        [b[0].min(p[0]), b[1].min(p[1]), b[2].max(p[0]), b[3].max(p[1])]
    })
}

impl<'a> Checker<'a> {
    pub fn new(board: &'a BoardSnapshot) -> Self {
        let others = board
            .footprints
            .values()
            .map(|f| {
                let q = courtyard(f);
                (f.reference.as_str(), q, sides(f), quad_box(&q))
            })
            .collect();
        Self { board, others }
    }

    /// The same issues as [`check_placement`].
    pub fn check(&self, fp: &Footprint, ignore: &BTreeSet<String>) -> Vec<PlacementIssue> {
        let mut out = Vec::new();
        if fp.locked || self.board.footprints.get(&fp.reference).is_some_and(|f| f.locked) {
            out.push(PlacementIssue::Locked);
        }
        let mine = courtyard(fp);
        let bx = quad_box(&mine);
        let (f, b) = sides(fp);
        for (r, q, (of, ob), ob_box) in &self.others {
            if *r == fp.reference || !((f && *of) || (b && *ob)) {
                continue;
            }
            if ob_box[0] > bx[2] || ob_box[2] < bx[0] || ob_box[1] > bx[3] || ob_box[3] < bx[1] {
                continue;
            }
            if ignore.contains(*r) {
                continue;
            }
            if quads_overlap(&mine, q) {
                out.push(PlacementIssue::CourtyardOverlap { other: r.to_string() });
            }
        }
        if off_board(&self.board.outline, fp, &mine) {
            out.push(PlacementIssue::OffBoard);
        }
        out
    }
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

/// Prim's tree over `pts`, as index pairs; zero-length edges (stacked
/// pads) are dropped.
pub(crate) fn mst_pairs(pts: &[[f64; 2]]) -> Vec<(usize, usize)> {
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
            out.push((best[k].1, k));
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

/// Prim's tree over `pts`; zero-length edges (stacked pads) are dropped.
fn mst(net: NetId, pts: &[[f64; 2]]) -> Vec<Edge> {
    mst_pairs(pts).into_iter().map(|(a, b)| Edge { net, a: pts[a], b: pts[b] }).collect()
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
    /// Each scored net's pad centres and the footprint each is on, so a
    /// "what if" query need not walk the whole board.
    net_pads: BTreeMap<NetId, Vec<([f64; 2], String)>>,
    pub score: PlacementScore,
}

impl ScoreIndex {
    pub fn build(board: &BoardSnapshot) -> Self {
        let nets: BTreeSet<NetId> = signal_nets(board).into_keys().collect();
        let pts = net_pad_points(board, &nets, &[]);
        let mut ix = ScoreIndex::default();
        for f in board.footprints.values() {
            for p in f.pads.iter().filter(|p| nets.contains(&p.net_id)) {
                ix.net_pads.entry(p.net_id).or_default().push((p.position, f.reference.clone()));
            }
        }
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
        let mut seen = vec![usize::MAX; self.edges.len()];
        for (k, e) in extra.iter().enumerate() {
            for c in cells_of(e) {
                for &j in self.grid.get(&c).into_iter().flatten() {
                    if seen[j] == k {
                        continue;
                    }
                    seen[j] = k;
                    let f = &self.edges[j];
                    if !skip.contains(&f.net) && crosses(e, f) {
                        n += 1;
                    }
                }
            }
        }
        n
    }

    fn crossings_among(edges: &[Edge]) -> usize {
        let boxes: Vec<[f64; 4]> = edges
            .iter()
            .map(|e| [e.a[0].min(e.b[0]), e.a[1].min(e.b[1]), e.a[0].max(e.b[0]), e.a[1].max(e.b[1])])
            .collect();
        let mut n = 0;
        for i in 0..edges.len() {
            for j in i + 1..edges.len() {
                let (p, q) = (boxes[i], boxes[j]);
                if p[0] > q[2] || q[0] > p[2] || p[1] > q[3] || q[1] > p[3] {
                    continue;
                }
                if crosses(&edges[i], &edges[j]) {
                    n += 1;
                }
            }
        }
        n
    }

    /// The score if `moved` (footprints at new poses, pads recomputed)
    /// replaced the board's footprints of the same references.
    pub fn with_moved(&self, _board: &BoardSnapshot, moved: &[Footprint]) -> PlacementScore {
        self.prepare(moved).score(moved)
    }

    /// The part of [`Self::with_moved`] that doesn't depend on where the
    /// parts land: for trying many poses of the same parts.
    pub fn prepare(&self, moved: &[Footprint]) -> MovedScore<'_> {
        let affected: BTreeSet<NetId> =
            moved.iter().flat_map(|f| &f.pads).map(|p| p.net_id).filter(|n| self.net_pads.contains_key(n)).collect();
        let old: Vec<Edge> = affected
            .iter()
            .flat_map(|n| self.by_net.get(n).into_iter().flatten().map(|i| self.edges[*i]))
            .collect();
        let moved_refs: BTreeSet<&str> = moved.iter().map(|f| f.reference.as_str()).collect();
        let kept: BTreeMap<NetId, Vec<[f64; 2]>> = affected
            .iter()
            .map(|n| {
                let kept = self.net_pads[n].iter().filter(|(_, r)| !moved_refs.contains(r.as_str())).map(|(q, _)| *q);
                (*n, kept.collect())
            })
            .collect();
        let old_len: f64 = old.iter().map(|e| dist(e.a, e.b)).sum();
        let old_x = self.crossings_with(&old, &affected) + Self::crossings_among(&old);
        MovedScore { ix: self, affected, kept, old_len, old_x }
    }
}

/// [`ScoreIndex::prepare`]: the score's "before" for a set of parts.
pub struct MovedScore<'a> {
    ix: &'a ScoreIndex,
    affected: BTreeSet<NetId>,
    kept: BTreeMap<NetId, Vec<[f64; 2]>>,
    old_len: f64,
    old_x: usize,
}

impl MovedScore<'_> {
    /// The score with `moved` (the same parts as prepared, at any poses).
    pub fn score(&self, moved: &[Footprint]) -> PlacementScore {
        if self.affected.is_empty() {
            return self.ix.score;
        }
        let mut pts = self.kept.clone();
        for p in moved.iter().flat_map(|f| &f.pads) {
            if let Some(v) = pts.get_mut(&p.net_id) {
                v.push(p.position);
            }
        }
        let new: Vec<Edge> = pts.iter().flat_map(|(n, p)| mst(*n, p)).collect();
        let new_len: f64 = new.iter().map(|e| dist(e.a, e.b)).sum();
        let new_x = self.ix.crossings_with(&new, &self.affected) + ScoreIndex::crossings_among(&new);
        PlacementScore {
            wire_mm: self.ix.score.wire_mm - self.old_len + new_len,
            crossings: (self.ix.score.crossings + new_x).saturating_sub(self.old_x),
        }
    }
}

// ----- pin swaps ------------------------------------------------------------

/// One suggested swap of the nets on two pads of a part (SPEC 12.3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PinSwap {
    pub pad_a: String,
    pub pad_b: String,
    pub net_a: NetId,
    pub net_b: NetId,
    pub wire_gain_mm: f64,
    pub crossing_gain: i64,
}

/// The pads of `fp` a swap group names: comma-separated pad numbers,
/// numeric ranges (`2-9`) and pin-function globs (`GPIO*`).
pub fn swap_group_pads(fp: &Footprint, spec: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |n: &str| {
        if !out.iter().any(|o| o == n) {
            out.push(n.to_string());
        }
    };
    for tok in spec.split(',').map(str::trim).filter(|t| !t.is_empty()) {
        let range = tok.split_once('-').and_then(|(a, b)| Some((a.trim().parse::<u32>().ok()?, b.trim().parse::<u32>().ok()?)));
        if let Some((a, b)) = range {
            for p in &fp.pads {
                if p.pad_number.parse::<u32>().is_ok_and(|n| n >= a.min(b) && n <= a.max(b)) {
                    push(&p.pad_number);
                }
            }
            continue;
        }
        for p in &fp.pads {
            if p.pad_number == tok || (!p.pin_function.is_empty() && crate::rules::glob(tok, &p.pin_function)) {
                push(&p.pad_number);
            }
        }
    }
    out
}

/// Placement cost a swap tries to lower: wire length plus 2 mm a crossing.
fn swap_cost(s: &PlacementScore) -> f64 {
    s.wire_mm + 2.0 * s.crossings as f64
}

/// Greedy pin swaps among `pads` of `reference` that lower the placement
/// score, best first, at most `max`. Power and plane nets, and pads with
/// tracks or vias on them, stay where they are.
pub fn suggest_pin_swaps(board: &BoardSnapshot, reference: &str, pads: &[String], max: usize) -> Vec<PinSwap> {
    let Some(fp0) = board.footprints.get(reference) else { return Vec::new() };
    let signal = signal_nets(board);
    let routed = |p: &crate::model::Pad| {
        board.segments.values().any(|s| {
            s.net_id == p.net_id && p.on_layer(s.layer) && (p.contains(s.start, s.width_mm / 2.0) || p.contains(s.end, s.width_mm / 2.0))
        }) || board.vias.values().any(|v| v.net_id == p.net_id && p.contains(v.position, v.diameter_mm / 2.0))
    };
    // Pads that may take part: unconnected, or on a signal net, not routed.
    let movable: Vec<usize> = fp0
        .pads
        .iter()
        .enumerate()
        .filter(|(_, p)| pads.contains(&p.pad_number))
        .filter(|(_, p)| (p.net_id == 0 || signal.contains_key(&p.net_id)) && !routed(p))
        .map(|(i, _)| i)
        .collect();
    let mut work = board.clone();
    let mut out = Vec::new();
    for _ in 0..max {
        let ix = ScoreIndex::build(&work);
        let base = swap_cost(&ix.score);
        let fp = &work.footprints[reference];
        let mut best: Option<(f64, usize, usize, PlacementScore)> = None;
        for (x, &a) in movable.iter().enumerate() {
            for &b in &movable[x + 1..] {
                let (na, nb) = (fp.pads[a].net_id, fp.pads[b].net_id);
                if na == nb {
                    continue;
                }
                let mut f = fp.clone();
                f.pads[a].net_id = nb;
                f.pads[b].net_id = na;
                let s = ix.with_moved(&work, std::slice::from_ref(&f));
                let gain = base - swap_cost(&s);
                if gain > 1e-6 && best.as_ref().is_none_or(|(g, ..)| gain > *g) {
                    best = Some((gain, a, b, s));
                }
            }
        }
        let Some((_, a, b, s)) = best else { break };
        let f = work.footprints.get_mut(reference).expect("present");
        let (na, nb) = (f.pads[a].net_id, f.pads[b].net_id);
        f.pads[a].net_id = nb;
        f.pads[b].net_id = na;
        out.push(PinSwap {
            pad_a: f.pads[a].pad_number.clone(),
            pad_b: f.pads[b].pad_number.clone(),
            net_a: na,
            net_b: nb,
            wire_gain_mm: ix.score.wire_mm - s.wire_mm,
            crossing_gain: ix.score.crossings as i64 - s.crossings as i64,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo::DemoBoardGenerator;

    #[test]
    fn pin_swaps_untangle_crossed_nets() {
        // U1 pads 1 and 2 go to U2 pads 2 and 1: crossed. Swapping them
        // uncrosses the wires and shortens them.
        let mut board = DemoBoardGenerator::new().board();
        board.segments.clear();
        board.vias.clear();
        let refs: Vec<String> = board.footprints.iter().filter(|(_, f)| f.pads.len() >= 2).map(|(r, _)| r.clone()).take(2).collect();
        let (u1, u2) = (refs[0].clone(), refs[1].clone());
        for f in board.footprints.values_mut() {
            for p in &mut f.pads {
                p.net_id = 0;
            }
        }
        board.nets.insert(901, "SA".into());
        board.nets.insert(902, "SB".into());
        let place = |b: &mut BoardSnapshot, r: &str, x: f64| {
            let f = b.footprints.get_mut(r).unwrap();
            f.position = [x, 0.0];
            f.rotation_deg = 0.0;
            f.layer = LayerId::FCu;
            f.pads.truncate(2);
            f.pads[0].local_position = [0.0, -1.0];
            f.pads[1].local_position = [0.0, 1.0];
            f.recompute_pads();
        };
        place(&mut board, &u1, 0.0);
        place(&mut board, &u2, 10.0);
        board.footprints.retain(|r, _| *r == u1 || *r == u2);
        board.outline.clear();
        board.footprints.get_mut(&u1).unwrap().pads[0].net_id = 901;
        board.footprints.get_mut(&u1).unwrap().pads[1].net_id = 902;
        board.footprints.get_mut(&u2).unwrap().pads[0].net_id = 902;
        board.footprints.get_mut(&u2).unwrap().pads[1].net_id = 901;
        let group: Vec<String> = board.footprints[&u1].pads.iter().map(|p| p.pad_number.clone()).collect();
        let swaps = suggest_pin_swaps(&board, &u1, &group, 5);
        assert_eq!(swaps.len(), 1, "{swaps:?}");
        assert_eq!(swaps[0].crossing_gain, 1);
        assert!(swaps[0].wire_gain_mm > 0.0);
        let fp = &board.footprints[&u1];
        assert_eq!(swap_group_pads(fp, &format!("{}, nothing", fp.pads[0].pad_number)), vec![fp.pads[0].pad_number.clone()]);
    }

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
