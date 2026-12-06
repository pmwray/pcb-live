//! Ratsnest: for each net, the copper items are grouped into connected
//! islands, and a Euclidean minimum spanning tree (Prim) over the islands
//! gives the airwires (SPEC 4.4).
//!
//! Each filled zone area counts as one copper item of its net, so pads,
//! vias and tracks that a plane reaches join the same island. Fills are
//! taken as KiCad last poured them (moving parts does not refill).

use std::collections::{BTreeMap, BTreeSet};

use rstar::primitives::{GeomWithData, Rectangle};
use rstar::{RTree, AABB};
use serde::{Deserialize, Serialize};

use crate::geometry::{bounds_of, dist, point_in_polygon, point_segment_distance, segment_segment_distance};
use crate::model::{BoardSnapshot, LayerId, NetId, Pad, TrackSegment, Via};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Airwire {
    pub net_id: NetId,
    pub from: [f64; 2],
    pub to: [f64; 2],
}

const EPS: f64 = 1e-6;

#[derive(Clone, Copy)]
enum NetItem<'a> {
    Pad(&'a Pad),
    Seg(&'a TrackSegment),
    Via(&'a Via),
    /// One filled area of a zone, with its bounds.
    Fill(Fill<'a>),
}

#[derive(Clone, Copy)]
struct Fill<'a> {
    layer: LayerId,
    poly: &'a [[f64; 2]],
    lo: [f64; 2],
    hi: [f64; 2],
}

/// How far a fill vertex may sit outside a pad, via or track and still
/// count as touching it (thermal spokes end on the pad edge).
const TOUCH: f64 = 0.005;

impl Fill<'_> {
    fn vertices_near(&self, lo: [f64; 2], hi: [f64; 2]) -> impl Iterator<Item = &[f64; 2]> + '_ {
        self.poly
            .iter()
            .filter(move |v| v[0] >= lo[0] && v[0] <= hi[0] && v[1] >= lo[1] && v[1] <= hi[1])
    }

    fn touches_pad(&self, p: &Pad) -> bool {
        if !p.on_layer(self.layer) {
            return false;
        }
        let (lo, hi) = p.bounds();
        let (lo, hi) = ([lo[0] - TOUCH, lo[1] - TOUCH], [hi[0] + TOUCH, hi[1] + TOUCH]);
        point_in_polygon(p.position, self.poly) || self.vertices_near(lo, hi).any(|v| p.contains(*v, TOUCH))
    }

    fn touches_via(&self, v: &Via) -> bool {
        if !v.on_layer(self.layer) {
            return false;
        }
        let r = v.diameter_mm / 2.0 + TOUCH;
        let c = v.position;
        point_in_polygon(c, self.poly)
            || self.vertices_near([c[0] - r, c[1] - r], [c[0] + r, c[1] + r]).any(|q| dist(*q, c) <= r)
    }

    fn touches_segment(&self, s: &TrackSegment) -> bool {
        if s.layer != self.layer {
            return false;
        }
        let h = s.width_mm / 2.0 + TOUCH;
        let lo = [s.start[0].min(s.end[0]) - h, s.start[1].min(s.end[1]) - h];
        let hi = [s.start[0].max(s.end[0]) + h, s.start[1].max(s.end[1]) + h];
        point_in_polygon(s.start, self.poly)
            || point_in_polygon(s.end, self.poly)
            || self.vertices_near(lo, hi).any(|q| point_segment_distance(*q, s.start, s.end) <= h)
    }
}

impl NetItem<'_> {
    fn bounds(&self) -> ([f64; 2], [f64; 2]) {
        match self {
            NetItem::Pad(p) => p.bounds(),
            NetItem::Seg(s) => {
                let h = s.width_mm / 2.0;
                (
                    [s.start[0].min(s.end[0]) - h, s.start[1].min(s.end[1]) - h],
                    [s.start[0].max(s.end[0]) + h, s.start[1].max(s.end[1]) + h],
                )
            }
            NetItem::Via(v) => {
                let h = v.diameter_mm / 2.0;
                (
                    [v.position[0] - h, v.position[1] - h],
                    [v.position[0] + h, v.position[1] + h],
                )
            }
            NetItem::Fill(f) => (f.lo, f.hi),
        }
    }

    fn anchors(&self, out: &mut Vec<[f64; 2]>) {
        match self {
            NetItem::Pad(p) => out.push(p.position),
            NetItem::Seg(s) => {
                out.push(s.start);
                out.push(s.end);
            }
            NetItem::Via(v) => out.push(v.position),
            // A plane is never an airwire end; it only joins islands.
            NetItem::Fill(_) => {}
        }
    }
}

fn pads_share_copper(a: &Pad, b: &Pad) -> bool {
    a.copper_layers().any(|l| b.on_layer(l))
}

fn pad_via_share(p: &Pad, v: &Via) -> bool {
    p.copper_layers().any(|l| v.on_layer(l))
}

fn connected(a: NetItem, b: NetItem) -> bool {
    use NetItem::*;
    match (a, b) {
        (Pad(p), Pad(q)) => {
            pads_share_copper(p, q) && (p.contains(q.position, 0.0) || q.contains(p.position, 0.0))
        }
        (Pad(p), Seg(s)) | (Seg(s), Pad(p)) => {
            let h = s.width_mm / 2.0;
            p.on_layer(s.layer)
                && (p.contains(s.start, h)
                    || p.contains(s.end, h)
                    || point_segment_distance(p.position, s.start, s.end) <= h + EPS)
        }
        (Pad(p), Via(v)) | (Via(v), Pad(p)) => {
            pad_via_share(p, v) && p.contains(v.position, v.diameter_mm / 2.0)
        }
        (Seg(s), Seg(t)) => {
            s.layer == t.layer
                && segment_segment_distance(s.start, s.end, t.start, t.end)
                    <= (s.width_mm + t.width_mm) / 2.0 + EPS
        }
        (Seg(s), Via(v)) | (Via(v), Seg(s)) => {
            v.on_layer(s.layer)
                && point_segment_distance(v.position, s.start, s.end)
                    <= (s.width_mm + v.diameter_mm) / 2.0 + EPS
        }
        (Fill(f), Pad(p)) | (Pad(p), Fill(f)) => f.touches_pad(p),
        (Fill(f), Via(v)) | (Via(v), Fill(f)) => f.touches_via(v),
        (Fill(f), Seg(s)) | (Seg(s), Fill(f)) => f.touches_segment(s),
        // KiCad merges overlapping same-net fills on one layer.
        (Fill(_), Fill(_)) => false,
        (Via(v), Via(w)) => {
            let (a0, a1) = v.copper_span();
            let (b0, b1) = w.copper_span();
            a0 <= b1 && b0 <= a1
                && dist(v.position, w.position) <= (v.diameter_mm + w.diameter_mm) / 2.0 + EPS
        }
    }
}

struct UnionFind(Vec<usize>);

impl UnionFind {
    fn new(n: usize) -> Self {
        Self((0..n).collect())
    }
    fn find(&mut self, mut x: usize) -> usize {
        while self.0[x] != x {
            self.0[x] = self.0[self.0[x]];
            x = self.0[x];
        }
        x
    }
    fn union(&mut self, a: usize, b: usize) {
        let (ra, rb) = (self.find(a), self.find(b));
        if ra != rb {
            // Keep the smaller index as root, so results don't depend on order.
            let (lo, hi) = if ra < rb { (ra, rb) } else { (rb, ra) };
            self.0[hi] = lo;
        }
    }
}

/// Connected islands of one net, each as its anchor points.
fn islands(items: &[NetItem]) -> Vec<Vec<[f64; 2]>> {
    let roots = island_roots(items);
    let mut groups: BTreeMap<usize, Vec<[f64; 2]>> = BTreeMap::new();
    for (i, it) in items.iter().enumerate() {
        it.anchors(groups.entry(roots[i]).or_default());
    }
    // A fill reaching nothing has no anchors and is not an island.
    groups.into_values().filter(|g| !g.is_empty()).collect()
}

/// For each plane net (one with a filled zone), the pads that are not in
/// the island of its largest fill, by bounding-box area (SPEC 12.7).
pub fn plane_report(board: &BoardSnapshot) -> Vec<(NetId, crate::model::ItemId)> {
    let planes: BTreeSet<NetId> = board
        .zones
        .values()
        .filter(|z| z.keepout.is_none() && z.net_id != 0 && z.filled.iter().any(|p| p.len() >= 3))
        .map(|z| z.net_id)
        .collect();
    let mut out = Vec::new();
    for (net, items) in bucket(board, Some(&planes)) {
        let roots = island_roots(&items);
        let area = |it: &NetItem| match it {
            NetItem::Fill(f) => (f.hi[0] - f.lo[0]) * (f.hi[1] - f.lo[1]),
            _ => -1.0,
        };
        let Some(main) = (0..items.len()).max_by(|a, b| area(&items[*a]).total_cmp(&area(&items[*b]))) else { continue };
        let plane = roots[main];
        for (i, it) in items.iter().enumerate() {
            if let NetItem::Pad(p) = it {
                if roots[i] != plane {
                    out.push((net, p.id));
                }
            }
        }
    }
    out
}

/// Union-find root of each item's island.
fn island_roots(items: &[NetItem]) -> Vec<usize> {
    let n = items.len();
    let mut uf = UnionFind::new(n);
    if n <= 64 {
        for i in 0..n {
            for j in i + 1..n {
                if connected(items[i], items[j]) {
                    uf.union(i, j);
                }
            }
        }
    } else {
        let entries: Vec<GeomWithData<Rectangle<[f64; 2]>, usize>> = items
            .iter()
            .enumerate()
            .map(|(i, it)| {
                let (lo, hi) = it.bounds();
                GeomWithData::new(
                    Rectangle::from_corners(
                        [lo[0] - EPS, lo[1] - EPS],
                        [hi[0] + EPS, hi[1] + EPS],
                    ),
                    i,
                )
            })
            .collect();
        let tree = RTree::bulk_load(entries);
        for i in 0..n {
            let (lo, hi) = items[i].bounds();
            let env = AABB::from_corners([lo[0] - EPS, lo[1] - EPS], [hi[0] + EPS, hi[1] + EPS]);
            for e in tree.locate_in_envelope_intersecting(&env) {
                let j = e.data;
                if j > i && connected(items[i], items[j]) {
                    uf.union(i, j);
                }
            }
        }
    }
    (0..n).map(|i| uf.find(i)).collect()
}

/// Closest anchor pair between two islands.
fn closest(a: &[[f64; 2]], b: &[[f64; 2]]) -> (f64, [f64; 2], [f64; 2]) {
    let mut best = (f64::INFINITY, a[0], b[0]);
    for &p in a {
        for &q in b {
            let d = dist(p, q);
            if d < best.0 {
                best = (d, p, q);
            }
        }
    }
    best
}

/// Prim's MST over the islands.
fn mst(net_id: NetId, comps: &[Vec<[f64; 2]>]) -> Vec<Airwire> {
    let c = comps.len();
    if c < 2 {
        return Vec::new();
    }
    let mut in_tree = vec![false; c];
    let mut best: Vec<(f64, [f64; 2], [f64; 2])> = vec![(f64::INFINITY, [0.0; 2], [0.0; 2]); c];
    in_tree[0] = true;
    for j in 1..c {
        best[j] = closest(&comps[0], &comps[j]);
    }
    let mut out = Vec::with_capacity(c - 1);
    for _ in 1..c {
        let mut pick = None;
        for j in 0..c {
            if !in_tree[j] && pick.is_none_or(|k: usize| best[j].0 < best[k].0) {
                pick = Some(j);
            }
        }
        let j = pick.expect("an island outside the tree");
        in_tree[j] = true;
        let (_, from, to) = best[j];
        out.push(Airwire { net_id, from, to });
        for k in 0..c {
            if !in_tree[k] {
                let cand = closest(&comps[j], &comps[k]);
                if cand.0 < best[k].0 {
                    best[k] = cand;
                }
            }
        }
    }
    out
}

fn bucket<'a>(
    board: &'a BoardSnapshot,
    only: Option<&BTreeSet<NetId>>,
) -> BTreeMap<NetId, Vec<NetItem<'a>>> {
    let want = |n: NetId| n != 0 && only.is_none_or(|s| s.contains(&n));
    let mut m: BTreeMap<NetId, Vec<NetItem>> = BTreeMap::new();
    for p in board.pads() {
        if want(p.net_id) {
            m.entry(p.net_id).or_default().push(NetItem::Pad(p));
        }
    }
    for s in board.segments.values() {
        if want(s.net_id) {
            m.entry(s.net_id).or_default().push(NetItem::Seg(s));
        }
    }
    for v in board.vias.values() {
        if want(v.net_id) {
            m.entry(v.net_id).or_default().push(NetItem::Via(v));
        }
    }
    for z in board.zones.values() {
        if z.keepout.is_some() || !want(z.net_id) {
            continue;
        }
        for poly in &z.filled {
            if poly.len() >= 3 {
                let (lo, hi) = bounds_of(poly);
                m.entry(z.net_id).or_default().push(NetItem::Fill(Fill { layer: z.layer, poly, lo, hi }));
            }
        }
    }
    m
}

/// Airwires of one net.
pub fn compute_net_ratsnest(board: &BoardSnapshot, net_id: NetId) -> Vec<Airwire> {
    let only = BTreeSet::from([net_id]);
    bucket(board, Some(&only))
        .get(&net_id)
        .map(|items| mst(net_id, &islands(items)))
        .unwrap_or_default()
}

/// Airwires of every net that has any; nets with none are left out.
pub fn compute_ratsnest(board: &BoardSnapshot) -> BTreeMap<NetId, Vec<Airwire>> {
    bucket(board, None)
        .into_iter()
        .map(|(n, items)| (n, mst(n, &islands(&items))))
        .filter(|(_, w)| !w.is_empty())
        .collect()
}

/// Number of connected islands per net (1 = fully routed).
pub fn island_counts(board: &BoardSnapshot) -> BTreeMap<NetId, usize> {
    bucket(board, None)
        .into_iter()
        .map(|(n, items)| (n, islands(&items).len()))
        .collect()
}

/// Ratsnest kept up to date lazily: events mark nets dirty and
/// [`RatsnestCache::refresh`] recomputes only those.
#[derive(Debug, Clone, Default)]
pub struct RatsnestCache {
    per_net: BTreeMap<NetId, Vec<Airwire>>,
    dirty: BTreeSet<NetId>,
    all_dirty: bool,
}

impl RatsnestCache {
    pub fn mark_all(&mut self) {
        self.all_dirty = true;
        self.dirty.clear();
    }

    pub fn mark(&mut self, net: NetId) {
        if !self.all_dirty && net != 0 {
            self.dirty.insert(net);
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.all_dirty || !self.dirty.is_empty()
    }

    pub fn refresh(&mut self, board: &BoardSnapshot) -> &BTreeMap<NetId, Vec<Airwire>> {
        if self.all_dirty {
            self.per_net = compute_ratsnest(board);
            self.all_dirty = false;
            self.dirty.clear();
        } else if !self.dirty.is_empty() {
            let dirty = std::mem::take(&mut self.dirty);
            let buckets = bucket(board, Some(&dirty));
            for net in dirty {
                let wires = buckets
                    .get(&net)
                    .map(|items| mst(net, &islands(items)))
                    .unwrap_or_default();
                if wires.is_empty() {
                    self.per_net.remove(&net);
                } else {
                    self.per_net.insert(net, wires);
                }
            }
        }
        &self.per_net
    }

    /// The last refreshed result (may be stale if [`Self::is_dirty`]).
    pub fn current(&self) -> &BTreeMap<NetId, Vec<Airwire>> {
        &self.per_net
    }
}

/// One piece of a net's copper, for [`copper_connected`].
#[derive(Clone, Copy)]
pub enum CopperRef<'a> {
    Pad(&'a Pad),
    Seg(&'a TrackSegment),
    Via(&'a Via),
}

/// Whether two pieces of copper join, by the ratsnest's rules (so the
/// router and the airwires always agree).
pub fn copper_connected(a: CopperRef, b: CopperRef) -> bool {
    fn item<'a>(c: CopperRef<'a>) -> NetItem<'a> {
        match c {
            CopperRef::Pad(p) => NetItem::Pad(p),
            CopperRef::Seg(s) => NetItem::Seg(s),
            CopperRef::Via(v) => NetItem::Via(v),
        }
    }
    connected(item(a), item(b))
}

/// Whether point `e` (a track end of width `width`) on `layer` meets
/// `other`: what keeps the end from being a dead end.
pub fn end_touches(e: [f64; 2], width: f64, layer: crate::model::LayerId, other: CopperRef) -> bool {
    let probe = TrackSegment { id: 0, kicad_uuid: None, net_id: 0, layer, start: e, end: e, width_mm: width, locked: false };
    copper_connected(CopperRef::Seg(&probe), other)
}
