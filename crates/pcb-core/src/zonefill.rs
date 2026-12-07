//! Approximate zone refill without KiCad (SPEC 12.6).
//!
//! Each copper zone is filled on a raster of `grid_mm` cells. A cell is
//! copper when its centre lies inside the zone outline and the board
//! outline, outside every pour keep-out on the layer, and far enough from
//! other nets' copper and from the board edge. Islands that reach no copper
//! of the zone's net are dropped, and each remaining island is traced into a
//! polygon whose holes are joined to the outside by zero-width slits (as
//! KiCad stores fills, read with the even-odd rule). The zone's own pads join
//! the pour solidly: there are no thermal spokes.

use std::collections::{BTreeMap, HashMap};

use crate::geometry::{dist, point_segment_distance};
use crate::model::{BoardSnapshot, NetId, Zone};

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FillConfig {
    /// Gap from other nets' copper (at least; see `net_clearance`).
    pub clearance_mm: f64,
    /// Gap from the board outline.
    pub edge_clearance_mm: f64,
    /// Raster cell size.
    pub grid_mm: f64,
    /// Nets whose class asks for a larger gap.
    pub net_clearance: BTreeMap<NetId, f64>,
}

impl Default for FillConfig {
    fn default() -> Self {
        Self { clearance_mm: 0.2, edge_clearance_mm: 0.5, grid_mm: 0.1, net_clearance: BTreeMap::new() }
    }
}

/// Every copper zone of `board` with a net, refilled. Keep-outs and zones
/// without a net are left out.
pub fn refill(board: &BoardSnapshot, cfg: &FillConfig) -> Vec<Zone> {
    board
        .zones
        .values()
        .filter(|z| z.keepout.is_none() && z.net_id != 0 && z.outline.len() >= 3)
        .map(|z| Zone { filled: fill_zone(board, z, cfg), ..z.clone() })
        .collect()
}

struct Raster {
    x0: f64,
    y0: f64,
    g: f64,
    nx: usize,
    ny: usize,
    on: Vec<bool>,
}

impl Raster {
    fn centre(&self, i: usize, j: usize) -> [f64; 2] {
        [self.x0 + (i as f64 + 0.5) * self.g, self.y0 + (j as f64 + 0.5) * self.g]
    }

    fn idx(&self, i: usize, j: usize) -> usize {
        j * self.nx + i
    }

    fn get(&self, i: i64, j: i64) -> bool {
        i >= 0 && j >= 0 && (i as usize) < self.nx && (j as usize) < self.ny && self.on[self.idx(i as usize, j as usize)]
    }

    /// Cell range covering the box `lo`..`hi`, clamped.
    fn range(&self, lo: [f64; 2], hi: [f64; 2]) -> Option<(usize, usize, usize, usize)> {
        let ci = |x: f64| ((x - self.x0) / self.g - 0.5).floor() as i64;
        let cj = |y: f64| ((y - self.y0) / self.g - 0.5).floor() as i64;
        let (i0, i1) = (ci(lo[0]).max(0), (ci(hi[0]) + 1).min(self.nx as i64 - 1));
        let (j0, j1) = (cj(lo[1]).max(0), (cj(hi[1]) + 1).min(self.ny as i64 - 1));
        (i0 <= i1 && j0 <= j1).then_some((i0 as usize, i1 as usize, j0 as usize, j1 as usize))
    }

    /// Clear every cell whose centre is within `r` of the box and passes `hit`.
    fn clear(&mut self, lo: [f64; 2], hi: [f64; 2], r: f64, hit: impl Fn([f64; 2]) -> bool) {
        let Some((i0, i1, j0, j1)) = self.range([lo[0] - r, lo[1] - r], [hi[0] + r, hi[1] + r]) else { return };
        for j in j0..=j1 {
            for i in i0..=i1 {
                let k = self.idx(i, j);
                if self.on[k] && hit(self.centre(i, j)) {
                    self.on[k] = false;
                }
            }
        }
    }

    /// Keep only the cells inside `poly` (even-odd), or clear those inside
    /// it (`inside = false`).
    fn mask_polygon(&mut self, poly: &[[f64; 2]], keep_inside: bool) {
        let n = poly.len();
        if n < 3 {
            return;
        }
        for j in 0..self.ny {
            let y = self.y0 + (j as f64 + 0.5) * self.g;
            let mut xs: Vec<f64> = Vec::new();
            for k in 0..n {
                let (a, b) = (poly[k], poly[(k + 1) % n]);
                if (a[1] > y) != (b[1] > y) {
                    xs.push(a[0] + (y - a[1]) / (b[1] - a[1]) * (b[0] - a[0]));
                }
            }
            xs.sort_by(f64::total_cmp);
            let mut inside = vec![false; self.nx];
            for pair in xs.chunks(2) {
                if let [xa, xb] = pair {
                    for (i, v) in inside.iter_mut().enumerate() {
                        let x = self.x0 + (i as f64 + 0.5) * self.g;
                        if x >= *xa && x < *xb {
                            *v = true;
                        }
                    }
                }
            }
            for (i, v) in inside.into_iter().enumerate() {
                let k = self.idx(i, j);
                if v != keep_inside {
                    self.on[k] = false;
                }
            }
        }
    }
}

fn bounds(poly: &[[f64; 2]]) -> ([f64; 2], [f64; 2]) {
    crate::geometry::bounds_of(poly)
}

/// The fill of one zone, as slit polygons (one per island).
pub fn fill_zone(board: &BoardSnapshot, z: &Zone, cfg: &FillConfig) -> Vec<Vec<[f64; 2]>> {
    let g = cfg.grid_mm.max(0.01);
    let (mut lo, mut hi) = bounds(&z.outline);
    if board.outline.len() >= 3 {
        let (blo, bhi) = bounds(&board.outline);
        lo = [lo[0].max(blo[0]), lo[1].max(blo[1])];
        hi = [hi[0].min(bhi[0]), hi[1].min(bhi[1])];
    }
    if hi[0] <= lo[0] || hi[1] <= lo[1] {
        return Vec::new();
    }
    let nx = ((hi[0] - lo[0]) / g).ceil() as usize;
    let ny = ((hi[1] - lo[1]) / g).ceil() as usize;
    let mut r = Raster { x0: lo[0], y0: lo[1], g, nx, ny, on: vec![true; nx * ny] };
    r.mask_polygon(&z.outline, true);
    if board.outline.len() >= 3 {
        r.mask_polygon(&board.outline, true);
        let e = cfg.edge_clearance_mm;
        let o = &board.outline;
        for k in 0..o.len() {
            let (a, b) = (o[k], o[(k + 1) % o.len()]);
            r.clear([a[0].min(b[0]), a[1].min(b[1])], [a[0].max(b[0]), a[1].max(b[1])], e, |p| {
                point_segment_distance(p, a, b) < e
            });
        }
    }
    for k in board.zones.values() {
        if k.layer == z.layer && k.keepout.is_some_and(|ko| ko.copper_pour) {
            r.mask_polygon(&k.outline, false);
        }
    }

    let net = z.net_id;
    let layer = z.layer;
    let gap = |n: NetId| cfg.net_clearance.get(&n).copied().unwrap_or(0.0).max(cfg.clearance_mm);
    let mut seeds: Vec<[f64; 2]> = Vec::new();
    for p in board.pads().filter(|p| p.on_layer(layer)) {
        if p.net_id == net {
            seeds.push(p.position);
            continue;
        }
        let c = gap(p.net_id);
        let (plo, phi) = p.bounds();
        r.clear(plo, phi, c, |q| p.contains(q, c));
    }
    for s in board.segments.values().filter(|s| s.layer == layer) {
        if s.net_id == net {
            seeds.extend([s.start, s.end]);
            continue;
        }
        let w = s.width_mm / 2.0 + gap(s.net_id);
        let (a, b) = (s.start, s.end);
        r.clear([a[0].min(b[0]), a[1].min(b[1])], [a[0].max(b[0]), a[1].max(b[1])], w, |q| point_segment_distance(q, a, b) < w);
    }
    for v in board.vias.values().filter(|v| v.on_layer(layer)) {
        if v.net_id == net {
            seeds.push(v.position);
            continue;
        }
        let w = v.diameter_mm / 2.0 + gap(v.net_id);
        let c = v.position;
        r.clear(c, c, w, |q| dist(q, c) < w);
    }

    // Islands (4-connected); keep those holding a seed.
    let mut label = vec![u32::MAX; nx * ny];
    let mut keep: Vec<bool> = Vec::new();
    for start in 0..nx * ny {
        if !r.on[start] || label[start] != u32::MAX {
            continue;
        }
        let id = keep.len() as u32;
        keep.push(false);
        let mut stack = vec![start];
        label[start] = id;
        while let Some(k) = stack.pop() {
            let (i, j) = ((k % nx) as i64, (k / nx) as i64);
            for (di, dj) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
                if r.get(i + di, j + dj) {
                    let m = r.idx((i + di) as usize, (j + dj) as usize);
                    if label[m] == u32::MAX {
                        label[m] = id;
                        stack.push(m);
                    }
                }
            }
        }
    }
    for s in &seeds {
        let i = ((s[0] - r.x0) / g).floor() as i64;
        let j = ((s[1] - r.y0) / g).floor() as i64;
        if r.get(i, j) {
            keep[label[r.idx(i as usize, j as usize)] as usize] = true;
        }
    }
    for k in 0..nx * ny {
        if r.on[k] && !keep[label[k] as usize] {
            r.on[k] = false;
        }
    }
    trace(&r, &label)
}

/// Boundary loops of the raster, grouped per island, as slit polygons.
fn trace(r: &Raster, label: &[u32]) -> Vec<Vec<[f64; 2]>> {
    type V = (i64, i64);
    // Directed unit edges with the copper cell on their right (y down).
    let mut out_edges: HashMap<V, Vec<V>> = HashMap::new();
    let mut edge_cell: HashMap<(V, V), u32> = HashMap::new();
    for j in 0..r.ny as i64 {
        for i in 0..r.nx as i64 {
            if !r.get(i, j) {
                continue;
            }
            let lab = label[r.idx(i as usize, j as usize)];
            let mut add = |a: V, b: V| {
                out_edges.entry(a).or_default().push(b);
                edge_cell.insert((a, b), lab);
            };
            if !r.get(i, j - 1) {
                add((i, j), (i + 1, j));
            }
            if !r.get(i + 1, j) {
                add((i + 1, j), (i + 1, j + 1));
            }
            if !r.get(i, j + 1) {
                add((i + 1, j + 1), (i, j + 1));
            }
            if !r.get(i - 1, j) {
                add((i, j + 1), (i, j));
            }
        }
    }
    let mut loops: BTreeMap<u32, Vec<Vec<V>>> = BTreeMap::new();
    let mut starts: Vec<V> = out_edges.keys().copied().collect();
    starts.sort_unstable();
    for s in starts {
        while let Some(first) = out_edges.get_mut(&s).and_then(|v| v.pop()) {
            let lab = edge_cell[&(s, first)];
            let mut ring = vec![s];
            let (mut prev, mut cur) = (s, first);
            while cur != s {
                ring.push(cur);
                let d = (cur.0 - prev.0, cur.1 - prev.1);
                let Some(nexts) = out_edges.get_mut(&cur) else { break };
                // At a saddle, turn right: diagonal cells stay apart.
                let prefs = [(-d.1, d.0), d, (d.1, -d.0)];
                let pick = prefs
                    .iter()
                    .find_map(|p| nexts.iter().position(|n| (n.0 - cur.0, n.1 - cur.1) == *p))
                    .unwrap_or(0);
                if nexts.is_empty() {
                    break;
                }
                let next = nexts.swap_remove(pick);
                prev = cur;
                cur = next;
            }
            loops.entry(lab).or_default().push(simplify(ring));
        }
    }
    let to_mm = |v: &V| [r.x0 + v.0 as f64 * r.g, r.y0 + v.1 as f64 * r.g];
    let area = |ring: &[V]| -> i64 {
        (0..ring.len()).map(|k| {
            let (a, b) = (ring[k], ring[(k + 1) % ring.len()]);
            a.0 * b.1 - b.0 * a.1
        }).sum()
    };
    let mut polys = Vec::new();
    for rings in loops.into_values() {
        let (outer, holes): (Vec<Vec<V>>, Vec<Vec<V>>) = rings.into_iter().partition(|r| area(r) > 0);
        for o in outer {
            let mut poly: Vec<[f64; 2]> = o.iter().map(to_mm).collect();
            if poly.len() < 3 {
                continue;
            }
            let anchor = poly[0];
            // An island has one outer ring; its holes hang off it by slits.
            for h in &holes {
                poly.push(anchor);
                poly.extend(h.iter().map(to_mm));
                poly.push(to_mm(&h[0]));
                poly.push(anchor);
            }
            polys.push(poly);
        }
    }
    polys
}

/// Drop the middle vertex of straight runs.
fn simplify(ring: Vec<(i64, i64)>) -> Vec<(i64, i64)> {
    let n = ring.len();
    if n < 4 {
        return ring;
    }
    (0..n)
        .filter(|&k| {
            let (a, b, c) = (ring[(k + n - 1) % n], ring[k], ring[(k + 1) % n]);
            (b.0 - a.0) * (c.1 - b.1) - (b.1 - a.1) * (c.0 - b.0) != 0
        })
        .map(|k| ring[k])
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::point_in_polygon;
    use crate::model::{LayerId, Pad, PadShape, Via};

    fn pad(id: u64, net: NetId, at: [f64; 2]) -> Pad {
        Pad {
            id,
            footprint_ref: "U1".into(),
            pad_number: id.to_string(),
            net_id: net,
            local_position: at,
            local_rotation_deg: 0.0,
            position: at,
            size_mm: [1.0, 1.0],
            rotation_deg: 0.0,
            shape: PadShape::Rect,
            layers: vec![LayerId::FCu],
            pin_function: String::new(),
        }
    }

    #[test]
    fn fills_round_other_nets_and_drops_islands() {
        let mut b = BoardSnapshot::default();
        b.nets.insert(1, "GND".into());
        b.nets.insert(2, "SIG".into());
        b.outline = vec![[0.0, 0.0], [20.0, 0.0], [20.0, 10.0], [0.0, 10.0]];
        let mut fp = crate::model::Footprint {
            reference: "U1".into(),
            kicad_uuid: None,
            value: String::new(),
            position: [0.0, 0.0],
            rotation_deg: 0.0,
            layer: LayerId::FCu,
            pads: vec![pad(1, 1, [3.0, 5.0]), pad(2, 2, [10.0, 5.0])],
            graphics: Vec::new(),
            locked: false,
            group: None,
        };
        fp.pads[0].footprint_ref = "U1".into();
        b.footprints.insert("U1".into(), fp);
        // A via of another net ringed by nothing else, and a wall of SIG
        // track cutting off the right end (an island with no GND).
        b.vias.insert(9, Via { id: 9, kicad_uuid: None, net_id: 2, position: [6.0, 5.0], diameter_mm: 0.6, drill_mm: 0.3, start_layer: LayerId::FCu, end_layer: LayerId::BCu, locked: false });
        b.segments.insert(
            7,
            crate::model::TrackSegment { id: 7, kicad_uuid: None, net_id: 2, layer: LayerId::FCu, start: [15.0, -1.0], end: [15.0, 11.0], width_mm: 0.5, locked: false },
        );
        let z = Zone {
            id: 100,
            kicad_uuid: None,
            net_id: 1,
            name: "GND".into(),
            layer: LayerId::FCu,
            outline: b.outline.clone(),
            filled: Vec::new(),
            keepout: None,
        };
        b.zones.insert(100, z.clone());
        let cfg = FillConfig::default();
        let fills = fill_zone(&b, &z, &cfg);
        assert_eq!(fills.len(), 1, "the island right of the SIG wall is dropped");
        let inside = |p: [f64; 2]| fills.iter().any(|f| point_in_polygon(p, f));
        assert!(inside([3.0, 5.0]), "own pad is in the pour");
        assert!(inside([2.0, 2.0]));
        assert!(!inside([6.0, 5.0]), "hole round the SIG via");
        assert!(!inside([10.0, 5.0]), "hole round the SIG pad");
        assert!(!inside([17.0, 5.0]), "island without GND");
        assert!(!inside([0.2, 5.0]), "edge clearance");
        assert!(inside([6.0, 6.0]), "copper beside the via hole");
        // The ratsnest sees the pad joined to the fill.
        b.zones.get_mut(&100).unwrap().filled = fills;
        assert_eq!(refill(&b, &cfg).len(), 1);
        assert!(crate::ratsnest::plane_report(&b).is_empty(), "the GND pad sits in the pour");

        // A GND pad cut off behind the SIG wall keeps its island, but the
        // plane check reports it: it is not on the main fill.
        b.footprints.get_mut("U1").unwrap().pads.push(pad(3, 1, [17.0, 5.0]));
        let fills = fill_zone(&b, &z, &cfg);
        assert_eq!(fills.len(), 2);
        b.zones.get_mut(&100).unwrap().filled = fills;
        assert_eq!(crate::ratsnest::plane_report(&b), vec![(1, 3)]);
    }
}
