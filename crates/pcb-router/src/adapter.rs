//! `BoardSnapshot` <-> `rust_router` grid (SPEC 9.3).
//!
//! Cells are `grid_step_mm` squares with cell (gx, gy) centred on
//! (gx * step, gy * step) mm. A cell is blocked for a net when a track
//! centred there would come closer than the clearance to another net's
//! copper; a via cell is blocked when a via there would. Following KRT, one
//! shared base map holds every net's copper and each net also has a map of
//! its own copper: a net routes on `base - own`.

use std::collections::BTreeMap;

use grid_router::live::Cell;
use grid_router::GridObstacleMap;
use pcb_core::geometry::{dist, point_in_polygon, point_segment_distance};
use pcb_core::{BoardSnapshot, LayerId, NetId, Pad, TrackSegment, Via, COPPER_LAYERS};

use crate::config::RouteConfig;

/// The copper layers the router uses; grid layer `i` is `layers[i]`.
#[derive(Debug, Clone, PartialEq)]
pub struct GridLayers {
    pub layers: Vec<LayerId>,
}

impl GridLayers {
    /// Copper layers the board uses (pads, tracks, vias), minus `excluded`.
    /// Always includes F.Cu and B.Cu unless excluded.
    pub fn for_board(board: &BoardSnapshot, excluded: &[LayerId]) -> Self {
        let mut used = [false; 6];
        used[0] = true;
        used[5] = true;
        for fp in board.footprints.values() {
            for p in &fp.pads {
                for l in p.copper_layers() {
                    if let Some(i) = l.copper_index() {
                        used[i] = true;
                    }
                }
            }
        }
        for s in board.segments.values() {
            if let Some(i) = s.layer.copper_index() {
                used[i] = true;
            }
        }
        let layers = COPPER_LAYERS
            .iter()
            .enumerate()
            .filter(|(i, l)| used[*i] && !excluded.contains(l))
            .map(|(_, l)| *l)
            .collect();
        Self { layers }
    }

    pub fn index_of(&self, layer: LayerId) -> Option<u8> {
        self.layers.iter().position(|l| *l == layer).map(|i| i as u8)
    }

    pub fn layer(&self, index: u8) -> LayerId {
        self.layers[index as usize]
    }

    pub fn len(&self) -> usize {
        self.layers.len()
    }

    pub fn is_empty(&self) -> bool {
        self.layers.is_empty()
    }
}

/// A straight track: (start, end, layer), in mm.
pub type TrackRun = ([f64; 2], [f64; 2], LayerId);

pub struct BoardToRouterAdapter {
    pub step: f64,
    pub layers: GridLayers,
    trace_half: f64,
    clearance: f64,
    via_radius: f64,
    /// Clearance each net's copper needs from others (net classes); nets
    /// not listed use `clearance`. The gap kept is the larger of the two.
    net_clearance: BTreeMap<NetId, f64>,
    base: GridObstacleMap,
    own: BTreeMap<NetId, GridObstacleMap>,
}

/// Cells a stamp blocks: track cells per grid layer, and via cells.
#[derive(Default)]
struct Stamp {
    cells: Vec<(i32, i32, usize)>,
    vias: Vec<(i32, i32)>,
}

impl BoardToRouterAdapter {
    pub fn new(board: &BoardSnapshot, cfg: &RouteConfig) -> Self {
        Self::with_clearances(board, cfg, BTreeMap::new())
    }

    /// As [`Self::new`], with per-net clearances for the copper stamped.
    pub fn with_clearances(board: &BoardSnapshot, cfg: &RouteConfig, net_clearance: BTreeMap<NetId, f64>) -> Self {
        let layers = GridLayers::for_board(board, &cfg.excluded_layers);
        let n = layers.len();
        let mut a = Self {
            step: cfg.grid_step_mm,
            layers,
            trace_half: cfg.trace_width_mm / 2.0,
            clearance: cfg.clearance_mm,
            via_radius: cfg.via_diameter_mm / 2.0,
            net_clearance,
            base: GridObstacleMap::new(n),
            own: BTreeMap::new(),
        };
        a.stamp_edges(board, cfg.edge_clearance_mm);
        a.stamp_keepouts(board);
        for fp in board.footprints.values() {
            for p in &fp.pads {
                a.add_pad(p);
            }
        }
        for s in board.segments.values() {
            a.add_segment(s);
        }
        for v in board.vias.values() {
            a.add_via(v);
        }
        a
    }

    pub fn cell_of(&self, p: [f64; 2]) -> (i32, i32) {
        ((p[0] / self.step).round() as i32, (p[1] / self.step).round() as i32)
    }

    pub fn mm_of(&self, gx: i32, gy: i32) -> [f64; 2] {
        [gx as f64 * self.step, gy as f64 * self.step]
    }

    /// The obstacle map net `net` routes on: everything but its own copper.
    pub fn map_for_net(&self, net: NetId) -> GridObstacleMap {
        let mut m = self.base.clone_fresh();
        if let Some(own) = self.own.get(&net) {
            m.subtract_counts(own);
        }
        m
    }

    /// Cells a route may start or end on for `pad`: its centre on every
    /// routed layer it is on, plus the in-pad cells `map` leaves open.
    pub fn pad_cells(&self, pad: &Pad, map: &GridObstacleMap) -> Vec<Cell> {
        let (lo, hi) = pad.bounds();
        let (x0, y0) = self.cell_of(lo);
        let (x1, y1) = self.cell_of(hi);
        let (cx, cy) = self.cell_of(pad.position);
        let mut out = Vec::new();
        for l in pad.copper_layers() {
            let Some(li) = self.layers.index_of(l) else { continue };
            out.push((cx, cy, li));
            for gx in x0..=x1 {
                for gy in y0..=y1 {
                    if (gx, gy) != (cx, cy)
                        && pad.contains(self.mm_of(gx, gy), 0.0)
                        && !map.is_blocked(gx, gy, li as usize)
                    {
                        out.push((gx, gy, li));
                    }
                }
            }
        }
        out
    }

    /// Gap to keep from net `net`'s copper.
    fn gap_to(&self, net: NetId) -> f64 {
        self.net_clearance.get(&net).copied().unwrap_or(self.clearance).max(self.clearance)
    }

    /// Cells along a track of this net (its layer, if routed): where a
    /// route may join kept copper.
    pub fn segment_cells(&self, s: &TrackSegment) -> Vec<Cell> {
        let Some(li) = self.layers.index_of(s.layer) else { return Vec::new() };
        let n = ((dist(s.start, s.end) / (self.step / 2.0)).ceil() as usize).max(1);
        let mut out: Vec<Cell> = (0..=n)
            .map(|k| {
                let t = k as f64 / n as f64;
                let (gx, gy) = self.cell_of([s.start[0] + (s.end[0] - s.start[0]) * t, s.start[1] + (s.end[1] - s.start[1]) * t]);
                (gx, gy, li)
            })
            .collect();
        out.dedup();
        out
    }

    /// A via's cell on each routed layer it spans.
    pub fn via_cells(&self, v: &Via) -> Vec<Cell> {
        let (a, b) = v.copper_span();
        let (gx, gy) = self.cell_of(v.position);
        self.layers
            .layers
            .iter()
            .enumerate()
            .filter(|(_, l)| l.copper_index().is_some_and(|i| i >= a && i <= b))
            .map(|(i, _)| (gx, gy, i as u8))
            .collect()
    }

    pub fn add_pad(&mut self, pad: &Pad) {
        let c = self.gap_to(pad.net_id);
        let track_r = c + self.trace_half;
        let via_r = c + self.via_radius;
        let layers: Vec<usize> = pad
            .copper_layers()
            .filter_map(|l| self.layers.index_of(l))
            .map(usize::from)
            .collect();
        let (lo, hi) = pad.bounds();
        let st = self.stamp_region(lo, hi, track_r.max(via_r), &layers, |p| {
            (pad.contains(p, track_r - 1e-9), pad.contains(p, via_r - 1e-9))
        });
        self.apply(pad.net_id, st);
    }

    pub fn add_segment(&mut self, s: &TrackSegment) {
        let w = s.width_mm / 2.0 + self.gap_to(s.net_id);
        let track_r = w + self.trace_half;
        let via_r = w + self.via_radius;
        let layers: Vec<usize> = self.layers.index_of(s.layer).map(usize::from).into_iter().collect();
        let lo = [s.start[0].min(s.end[0]), s.start[1].min(s.end[1])];
        let hi = [s.start[0].max(s.end[0]), s.start[1].max(s.end[1])];
        let (a, b) = (s.start, s.end);
        let st = self.stamp_region(lo, hi, track_r.max(via_r), &layers, |p| {
            let d = point_segment_distance(p, a, b);
            (d < track_r - 1e-9, d < via_r - 1e-9)
        });
        self.apply(s.net_id, st);
    }

    pub fn add_via(&mut self, v: &Via) {
        let w = v.diameter_mm / 2.0 + self.gap_to(v.net_id);
        let track_r = w + self.trace_half;
        let via_r = w + self.via_radius;
        let (a, b) = v.copper_span();
        let layers: Vec<usize> = self
            .layers
            .layers
            .iter()
            .enumerate()
            .filter(|(_, l)| l.copper_index().is_some_and(|i| i >= a && i <= b))
            .map(|(i, _)| i)
            .collect();
        let c = v.position;
        let st = self.stamp_region(c, c, track_r.max(via_r), &layers, |p| {
            let d = dist(p, c);
            (d < track_r - 1e-9, d < via_r - 1e-9)
        });
        self.apply(v.net_id, st);
    }

    /// Test every cell centre within `pad` of the box (lo, hi); `test`
    /// returns (blocks tracks, blocks vias) for a centre.
    fn stamp_region(
        &self,
        lo: [f64; 2],
        hi: [f64; 2],
        pad: f64,
        layers: &[usize],
        test: impl Fn([f64; 2]) -> (bool, bool),
    ) -> Stamp {
        let (x0, y0) = self.cell_of([lo[0] - pad, lo[1] - pad]);
        let (x1, y1) = self.cell_of([hi[0] + pad, hi[1] + pad]);
        let mut st = Stamp::default();
        for gx in x0 - 1..=x1 + 1 {
            for gy in y0 - 1..=y1 + 1 {
                let (track, via) = test(self.mm_of(gx, gy));
                if track {
                    for l in layers {
                        st.cells.push((gx, gy, *l));
                    }
                }
                if via {
                    st.vias.push((gx, gy));
                }
            }
        }
        st
    }

    fn apply(&mut self, net: NetId, st: Stamp) {
        let n = self.layers.len();
        for &(gx, gy, l) in &st.cells {
            self.base.add_blocked_cell(gx, gy, l);
        }
        for &(gx, gy) in &st.vias {
            self.base.add_blocked_via(gx, gy);
        }
        // Net 0 (unconnected copper) blocks everyone, itself included.
        if net == 0 {
            return;
        }
        let own = self.own.entry(net).or_insert_with(|| GridObstacleMap::new(n));
        for &(gx, gy, l) in &st.cells {
            own.add_blocked_cell(gx, gy, l);
        }
        for &(gx, gy) in &st.vias {
            own.add_blocked_via(gx, gy);
        }
    }

    /// Permanent keep-outs: everything outside the outline, and the edge
    /// clearance band inside it. The ring of blocked cells around the
    /// outline's bounding box also keeps the (unbounded) grid search in.
    fn stamp_edges(&mut self, board: &BoardSnapshot, edge_clearance: f64) {
        let outline = outline_or_bounds(board);
        if outline.len() < 3 {
            return;
        }
        let n = self.layers.len();
        let mut lo = [f64::INFINITY; 2];
        let mut hi = [f64::NEG_INFINITY; 2];
        for p in &outline {
            lo = [lo[0].min(p[0]), lo[1].min(p[1])];
            hi = [hi[0].max(p[0]), hi[1].max(p[1])];
        }
        let (x0, y0) = self.cell_of(lo);
        let (x1, y1) = self.cell_of(hi);
        let ring = 3;
        let edges: Vec<([f64; 2], [f64; 2])> = outline
            .iter()
            .zip(outline.iter().cycle().skip(1))
            .map(|(a, b)| (*a, *b))
            .collect();
        // Outside: scanline crossings per row.
        for gy in y0 - ring..=y1 + ring {
            let y = gy as f64 * self.step;
            let mut xs: Vec<f64> = edges
                .iter()
                .filter(|(a, b)| (a[1] <= y && y < b[1]) || (b[1] <= y && y < a[1]))
                .map(|(a, b)| a[0] + (y - a[1]) * (b[0] - a[0]) / (b[1] - a[1]))
                .collect();
            xs.sort_by(f64::total_cmp);
            for gx in x0 - ring..=x1 + ring {
                let x = gx as f64 * self.step;
                let inside = xs.chunks(2).any(|c| c.len() == 2 && x > c[0] && x < c[1]);
                if !inside {
                    for l in 0..n {
                        self.base.add_static_blocked_cell(gx, gy, l);
                    }
                    self.base.add_static_blocked_via(gx, gy);
                }
            }
        }
        // Inside, near an edge.
        let track_r = edge_clearance + self.trace_half;
        let via_r = edge_clearance + self.via_radius;
        let all: Vec<usize> = (0..n).collect();
        for (a, b) in edges {
            let lo = [a[0].min(b[0]), a[1].min(b[1])];
            let hi = [a[0].max(b[0]), a[1].max(b[1])];
            let st = self.stamp_region(lo, hi, via_r.max(track_r), &all, |p| {
                let d = point_segment_distance(p, a, b);
                (d < track_r - 1e-9, d < via_r - 1e-9)
            });
            for (gx, gy, l) in st.cells {
                self.base.add_static_blocked_cell(gx, gy, l);
            }
            for (gx, gy) in st.vias {
                self.base.add_static_blocked_via(gx, gy);
            }
        }
    }

    /// Keep-out zones: no track copper inside on their layer, no via
    /// (which spans every layer) inside on any layer. Copper zones are not
    /// obstacles: KiCad repours them around new tracks.
    fn stamp_keepouts(&mut self, board: &BoardSnapshot) {
        for z in board.zones.values() {
            let Some(k) = z.keepout else { continue };
            let grid_layer = self.layers.layers.iter().position(|l| *l == z.layer);
            let tracks = k.tracks && grid_layer.is_some();
            if z.outline.len() < 3 || !(tracks || k.vias) {
                continue;
            }
            let (lo, hi) = pcb_core::geometry::bounds_of(&z.outline);
            let outline = &z.outline;
            let near = |p: [f64; 2], r: f64| {
                point_in_polygon(p, outline)
                    || outline
                        .iter()
                        .zip(outline.iter().cycle().skip(1))
                        .any(|(a, b)| point_segment_distance(p, *a, *b) < r - 1e-9)
            };
            let (track_r, via_r) = (self.trace_half, self.via_radius);
            let layers: Vec<usize> = grid_layer.into_iter().collect();
            let st = self.stamp_region(lo, hi, track_r.max(via_r), &layers, |p| {
                (tracks && near(p, track_r), k.vias && near(p, via_r))
            });
            for (gx, gy, l) in st.cells {
                self.base.add_static_blocked_cell(gx, gy, l);
            }
            for (gx, gy) in st.vias {
                self.base.add_static_blocked_via(gx, gy);
            }
        }
    }

    /// Straight tracks (start, end, layer) and via positions along a grid
    /// path. Collinear moves merge into one track; a layer change is a via.
    pub fn path_geometry(&self, path: &[Cell]) -> (Vec<TrackRun>, Vec<[f64; 2]>) {
        let mut tracks = Vec::new();
        let mut vias: Vec<[f64; 2]> = Vec::new();
        if path.is_empty() {
            return (tracks, vias);
        }
        let mut start = path[0];
        let mut dir: Option<(i32, i32)> = None;
        for k in 1..path.len() {
            let (prev, cur) = (path[k - 1], path[k]);
            if cur.2 != prev.2 {
                if (start.0, start.1) != (prev.0, prev.1) {
                    tracks.push((self.mm_of(start.0, start.1), self.mm_of(prev.0, prev.1), self.layers.layer(prev.2)));
                }
                let at = self.mm_of(prev.0, prev.1);
                if vias.last() != Some(&at) {
                    vias.push(at);
                }
                start = (prev.0, prev.1, cur.2);
                dir = None;
                if (cur.0, cur.1) == (prev.0, prev.1) {
                    continue;
                }
            }
            let d = ((cur.0 - prev.0).signum(), (cur.1 - prev.1).signum());
            if dir.is_some_and(|d0| d0 != d) {
                tracks.push((self.mm_of(start.0, start.1), self.mm_of(prev.0, prev.1), self.layers.layer(cur.2)));
                start = (prev.0, prev.1, cur.2);
            }
            dir = Some(d);
        }
        let last = *path.last().unwrap();
        if (start.0, start.1) != (last.0, last.1) {
            tracks.push((self.mm_of(start.0, start.1), self.mm_of(last.0, last.1), self.layers.layer(last.2)));
        }
        (tracks, vias)
    }
}

/// The board outline, or (with none) the pads' bounding box grown by 2 mm.
fn outline_or_bounds(board: &BoardSnapshot) -> Vec<[f64; 2]> {
    if board.outline.len() >= 3 {
        return board.outline.clone();
    }
    match board.bounds() {
        Some((lo, hi)) => {
            let (lo, hi) = ([lo[0] - 2.0, lo[1] - 2.0], [hi[0] + 2.0, hi[1] + 2.0]);
            vec![lo, [hi[0], lo[1]], hi, [lo[0], hi[1]]]
        }
        None => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pcb_core::DemoBoardGenerator;

    fn adapter() -> BoardToRouterAdapter {
        BoardToRouterAdapter::new(&DemoBoardGenerator::new().board(), &RouteConfig::default())
    }

    #[test]
    fn demo_board_has_two_layers() {
        assert_eq!(adapter().layers.layers, vec![LayerId::FCu, LayerId::BCu]);
    }

    #[test]
    fn outside_and_edge_are_blocked() {
        let a = adapter();
        let m = a.map_for_net(1);
        let (lo, hi) = DemoBoardGenerator::new().board().bounds().unwrap();
        let (x0, y0) = a.cell_of(lo);
        let (x1, y1) = a.cell_of(hi);
        assert!(m.is_blocked(x0 - 2, y0 - 2, 0));
        assert!(m.is_via_blocked(x1 + 2, (y0 + y1) / 2));
        // On the edge itself: inside the edge clearance band.
        assert!(m.is_blocked(x0, (y0 + y1) / 2, 0));
    }

    #[test]
    fn keepouts_block_tracks_on_their_layer_and_vias_everywhere() {
        let mut board = DemoBoardGenerator::new().board();
        let (lo, hi) = board.bounds().unwrap();
        let c = [(lo[0] + hi[0]) / 2.0, (lo[1] + hi[1]) / 2.0 + 30.0];
        let sq = vec![[c[0] - 2.0, c[1] - 2.0], [c[0] + 2.0, c[1] - 2.0], [c[0] + 2.0, c[1] + 2.0], [c[0] - 2.0, c[1] + 2.0]];
        board.zones.insert(
            7,
            pcb_core::Zone {
                id: 7,
                kicad_uuid: None,
                net_id: 0,
                name: "keep-out".into(),
                layer: LayerId::BCu,
                outline: sq,
                filled: vec![],
                keepout: Some(pcb_core::ZoneKeepout { tracks: true, vias: true, copper_pour: true }),
            },
        );
        let a = BoardToRouterAdapter::new(&board, &RouteConfig::default());
        let m = a.map_for_net(1);
        let (gx, gy) = a.cell_of(c);
        let b = a.layers.index_of(LayerId::BCu).unwrap() as usize;
        let f = a.layers.index_of(LayerId::FCu).unwrap() as usize;
        assert!(m.is_blocked(gx, gy, b), "track inside the keep-out on B.Cu");
        assert!(!m.is_blocked(gx, gy, f), "F.Cu is not kept out");
        assert!(m.is_via_blocked(gx, gy), "no vias in the keep-out");
        let (ox, _) = a.cell_of([c[0] + 3.0, c[1]]);
        assert!(!m.is_blocked(ox, gy, b), "1 mm outside is free");
    }

    #[test]
    fn own_pads_are_free_other_pads_are_not() {
        let board = DemoBoardGenerator::new().board();
        let a = adapter();
        let pad = board.footprints.values().flat_map(|f| &f.pads).find(|p| p.net_id != 0).unwrap();
        let (gx, gy) = a.cell_of(pad.position);
        let li = a.layers.index_of(pad.copper_layers().next().unwrap()).unwrap() as usize;
        assert!(!a.map_for_net(pad.net_id).is_blocked(gx, gy, li));
        let other = board.nets.keys().copied().find(|n| *n != 0 && *n != pad.net_id).unwrap();
        assert!(a.map_for_net(other).is_blocked(gx, gy, li));
    }

    #[test]
    fn path_geometry_merges_runs_and_places_vias() {
        let a = adapter();
        let path = vec![(0, 0, 0), (1, 0, 0), (2, 0, 0), (3, 1, 0), (4, 2, 0), (4, 2, 1), (4, 3, 1)];
        let (tracks, vias) = a.path_geometry(&path);
        assert_eq!(tracks.len(), 3);
        assert_eq!(tracks[0].0, [0.0, 0.0]);
        assert!((tracks[0].1[0] - 0.2).abs() < 1e-12);
        assert_eq!(tracks[1].2, LayerId::FCu);
        assert_eq!(tracks[2].2, LayerId::BCu);
        assert_eq!(vias.len(), 1);
        assert!((vias[0][0] - 0.4).abs() < 1e-12 && (vias[0][1] - 0.2).abs() < 1e-12);
    }
}
