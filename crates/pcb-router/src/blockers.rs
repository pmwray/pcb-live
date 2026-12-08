//! What boxes in each end of an airwire the router could not route
//! (SPEC 14.6).
//!
//! For each end it reports:
//! * the directions a track of the net's width can leave the pad on each
//!   of its layers (eight probes, 45° apart, 1 mm past the pad's edge);
//! * whether a via fits within 1.5 mm (in the pad too, as the router
//!   allows), reached by a straight track, with a way on from it on
//!   another layer;
//! * the tracks, pads and vias that close the escapes off;
//! * excluded layers that would have given a way out.
//!
//! Each end is then classed as [`BlockerKind::BoxedIn`] (no direction, no
//! via), [`BlockerKind::LayerExcluded`] (a way out only on an excluded
//! layer), [`BlockerKind::NoViaRoom`] (it can leave, but no via fits) or
//! [`BlockerKind::PathBlocked`] (it can leave and change layer: what stops
//! it is further along).
//!
//! The result is the `pcb_core::assist` types, so it goes straight into an
//! `AirwireFacts` packet.

use std::collections::{BTreeMap, BTreeSet};

use pcb_core::assist::{AirwireBlockers, Blocker, BlockerKind, EndBlockers, ItemKind};
use pcb_core::geometry::{dist, point_in_polygon, point_segment_distance};
use pcb_core::transform::board_to_local;
use pcb_core::{BoardSnapshot, LayerId, NetId, Pad, COPPER_LAYERS};

use crate::config::RouteConfig;
use crate::drc::{board_items, gap, Item, Shape};

/// How far past the pad's edge an escape probe reaches.
pub const ESCAPE_MM: f64 = 1.0;
/// Radius round the pad searched for a via spot.
pub const VIA_REACH_MM: f64 = 1.5;
/// Spacing of the via search grid.
const VIA_STEP_MM: f64 = 0.1;
/// Most blockers named per end.
const MAX_BLOCKERS: usize = 6;

/// The geometry the checks need, gathered once.
struct Ctx<'a> {
    board: &'a BoardSnapshot,
    items: Vec<Item<'a>>,
    net: NetId,
    width: f64,
    via_d: f64,
    clearance: f64,
    /// Other nets' class clearances.
    class_cl: BTreeMap<NetId, f64>,
    edge: f64,
    allowed: Vec<LayerId>,
    excluded: Vec<LayerId>,
}

impl Ctx<'_> {
    fn required(&self, other: NetId) -> f64 {
        self.clearance.max(self.class_cl.get(&other).copied().unwrap_or(0.0))
    }

    /// Other nets' items on `layer` (or any layer, for `None`) that a
    /// shape comes closer to than their clearance, nearest first.
    fn hits(&self, shape: &Shape, lo: [f64; 2], hi: [f64; 2], layer: Option<LayerId>) -> Vec<(usize, f64)> {
        let reach = self.class_cl.values().copied().fold(self.clearance, f64::max);
        let mut out: Vec<(usize, f64)> = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, it)| it.net != self.net || it.net == 0)
            .filter(|(_, it)| layer.is_none_or(|l| it.layers.contains(&l)))
            .filter(|(_, it)| it.lo[0] <= hi[0] + reach && it.hi[0] >= lo[0] - reach && it.lo[1] <= hi[1] + reach && it.hi[1] >= lo[1] - reach)
            .filter_map(|(i, it)| {
                let g = gap(shape, &it.shape);
                (g < self.required(it.net) - 1e-3).then_some((i, g))
            })
            .collect();
        out.sort_by(|a, b| a.1.total_cmp(&b.1));
        out
    }

    /// Whether a point is inside the board, clear of the edge by `r` plus
    /// the edge clearance, and outside keep-outs of this kind on `layer`.
    fn room_at(&self, p: [f64; 2], r: f64, layer: Option<LayerId>, via: bool) -> bool {
        let o = &self.board.outline;
        if o.len() >= 3 {
            if !point_in_polygon(p, o) {
                return false;
            }
            let n = o.len();
            let edge = (0..n).map(|k| point_segment_distance(p, o[k], o[(k + 1) % n])).fold(f64::INFINITY, f64::min);
            if edge < r + self.edge {
                return false;
            }
        }
        !self.board.zones.values().any(|z| {
            z.keepout.is_some_and(|k| if via { k.vias } else { k.tracks })
                && (via || layer.is_none_or(|l| z.layer == l))
                && point_in_polygon(p, &z.outline)
        })
    }

    fn blocker(&self, i: usize, layer: LayerId) -> Blocker {
        let it = &self.items[i];
        let net = (it.net != 0).then(|| self.board.net_name(it.net).unwrap_or_default().to_string());
        let (kind, part, pad) = match &it.shape {
            Shape::Track { .. } => (ItemKind::Track, None, None),
            Shape::Disc { .. } => (ItemKind::Via, None, None),
            Shape::Pad(p) => (ItemKind::Pad, Some(p.footprint_ref.clone()), Some(p.pad_number.clone())),
        };
        Blocker { kind, id: it.id, net, part, pad, layer: layer_name(layer) }
    }
}

fn layer_name(l: LayerId) -> String {
    l.kicad_name().map_or_else(|| format!("{l:?}"), str::to_string)
}

fn track(a: [f64; 2], b: [f64; 2], half: f64) -> (Shape<'static>, [f64; 2], [f64; 2]) {
    let lo = [a[0].min(b[0]) - half, a[1].min(b[1]) - half];
    let hi = [a[0].max(b[0]) + half, a[1].max(b[1]) + half];
    (Shape::Track { a, b, half }, lo, hi)
}

/// Distance from a pad's centre to its edge along the unit direction `d`.
fn edge_along(p: &Pad, d: [f64; 2]) -> f64 {
    let (hx, hy) = (p.size_mm[0] / 2.0, p.size_mm[1] / 2.0);
    if p.shape == pcb_core::PadShape::Circle {
        return hx.min(hy);
    }
    let o = board_to_local(p.position, p.rotation_deg, p.position);
    let l = board_to_local(p.position, p.rotation_deg, [p.position[0] + d[0], p.position[1] + d[1]]);
    let (dx, dy) = ((l[0] - o[0]).abs(), (l[1] - o[1]).abs());
    let tx = if dx > 1e-12 { hx / dx } else { f64::INFINITY };
    let ty = if dy > 1e-12 { hy / dy } else { f64::INFINITY };
    tx.min(ty)
}

/// The free escape directions on `layer`, and the items blocking the rest
/// (index, gap).
fn probe(c: &Ctx, at: [f64; 2], pad: Option<&Pad>, radius: f64, layer: LayerId) -> (Vec<f64>, Vec<(usize, f64)>) {
    let mut free = Vec::new();
    let mut blocked = Vec::new();
    for k in 0..8 {
        let deg = 45.0 * k as f64;
        let (s, co) = pcb_core::transform::sin_cos_deg(deg);
        // 0° = +X, 90° = +Y (down), as `EndBlockers::free_directions_deg` says.
        let d = [co, s];
        let reach = pad.map_or(radius, |p| edge_along(p, d)) + ESCAPE_MM;
        let end = [at[0] + d[0] * reach, at[1] + d[1] * reach];
        let (shape, lo, hi) = track(at, end, c.width / 2.0);
        let hits = c.hits(&shape, lo, hi, Some(layer));
        if hits.is_empty() && c.room_at(end, c.width / 2.0, Some(layer), false) {
            free.push(deg);
        } else {
            blocked.extend(hits.into_iter().take(2));
        }
    }
    (free, blocked)
}

/// A via spot within reach of the pad that a straight track on one of
/// `layers` reaches, with a free direction from it on another allowed
/// layer; else the items that most often got in the way.
fn via_spot(c: &Ctx, at: [f64; 2], layers: &[LayerId]) -> Result<[f64; 2], Vec<usize>> {
    let r = c.via_d / 2.0;
    let n = (VIA_REACH_MM / VIA_STEP_MM).round() as i64;
    let mut cands: Vec<[f64; 2]> = Vec::new();
    for i in -n..=n {
        for j in -n..=n {
            let p = [at[0] + i as f64 * VIA_STEP_MM, at[1] + j as f64 * VIA_STEP_MM];
            let d = dist(p, at);
            if d <= VIA_REACH_MM + 1e-9 {
                cands.push(p);
            }
        }
    }
    cands.sort_by(|a, b| dist(*a, at).total_cmp(&dist(*b, at)));
    let mut count: BTreeMap<usize, usize> = BTreeMap::new();
    for p in cands {
        if !c.room_at(p, r, None, true) {
            continue;
        }
        let disc = Shape::Disc { c: p, r };
        let hits = c.hits(&disc, [p[0] - r, p[1] - r], [p[0] + r, p[1] + r], None);
        if let Some((i, _)) = hits.first() {
            *count.entry(*i).or_default() += 1;
            continue;
        }
        let reached = layers.iter().any(|&l| {
            let (shape, lo, hi) = track(at, p, c.width / 2.0);
            match c.hits(&shape, lo, hi, Some(l)).first() {
                None => true,
                Some((i, _)) => {
                    *count.entry(*i).or_default() += 1;
                    false
                }
            }
        });
        if !reached {
            continue;
        }
        // Somewhere to go once on another layer.
        for &l in c.allowed.iter().filter(|l| !layers.contains(l)) {
            let (free, blocked) = probe(c, p, None, r, l);
            if !free.is_empty() {
                return Ok(p);
            }
            for (i, _) in blocked {
                *count.entry(i).or_default() += 1;
            }
        }
    }
    let mut v: Vec<(usize, usize)> = count.into_iter().collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    Err(v.into_iter().map(|(i, _)| i).collect())
}

/// The net's pad at `at`: one that holds it, else the nearest within 1 mm.
fn end_pad(board: &BoardSnapshot, net: NetId, at: [f64; 2]) -> Option<&Pad> {
    let pads = board.pads().filter(|p| p.net_id == net);
    let near: Vec<&Pad> = pads.collect();
    near.iter().find(|p| p.contains(at, 0.0)).copied().or_else(|| {
        near.into_iter().filter(|p| dist(p.position, at) <= 1.0).min_by(|a, b| dist(a.position, at).total_cmp(&dist(b.position, at)))
    })
}

fn end(c: &Ctx, at: [f64; 2], toward: [f64; 2]) -> EndBlockers {
    let pad = end_pad(c.board, c.net, at);
    let centre = pad.map_or(at, |p| p.position);
    let pad_layers: Vec<LayerId> = match pad {
        Some(p) => p.copper_layers().collect(),
        // Copper of the net: the layers of its items under the point.
        None => {
            let mut ls: BTreeSet<LayerId> = BTreeSet::new();
            for s in c.board.segments.values().filter(|s| s.net_id == c.net && point_segment_distance(at, s.start, s.end) <= s.width_mm) {
                ls.insert(s.layer);
            }
            for v in c.board.vias.values().filter(|v| v.net_id == c.net && dist(v.position, at) <= v.diameter_mm) {
                ls.extend(COPPER_LAYERS.iter().copied().filter(|l| v.on_layer(*l)));
            }
            if ls.is_empty() {
                ls.insert(LayerId::FCu);
            }
            ls.into_iter().collect()
        }
    };
    let own_allowed: Vec<LayerId> = pad_layers.iter().copied().filter(|l| c.allowed.contains(l)).collect();
    let own_excluded: Vec<LayerId> = pad_layers.iter().copied().filter(|l| c.excluded.contains(l)).collect();
    let layer = own_allowed.first().or(pad_layers.first()).copied().unwrap_or(LayerId::FCu);

    let mut free = Vec::new();
    let mut blockers: Vec<(usize, f64, LayerId)> = Vec::new();
    for &l in &own_allowed {
        let (f, b) = probe(c, centre, pad, 0.0, l);
        for d in f {
            if !free.contains(&d) {
                free.push(d);
            }
        }
        blockers.extend(b.into_iter().map(|(i, g)| (i, g, l)));
    }
    let mut excluded_free = Vec::new();
    for &l in &own_excluded {
        if !probe(c, centre, pad, 0.0, l).0.is_empty() {
            excluded_free.push(layer_name(l));
        }
    }
    // A through-hole pad on two allowed layers is its own via, but one
    // that reaches no layer its probes haven't tried.
    let through = own_allowed.len() >= 2;
    let via = if through {
        Ok(centre)
    } else if own_allowed.is_empty() {
        Err(Vec::new())
    } else {
        via_spot(c, centre, &own_allowed)
    };
    let via_fits = via.is_ok();

    // A reachable via spot is a way out too, even with every probe blocked.
    let class = if free.is_empty() && (through || !via_fits) {
        if !excluded_free.is_empty() { BlockerKind::LayerExcluded } else { BlockerKind::BoxedIn }
    } else if !via_fits {
        BlockerKind::NoViaRoom
    } else {
        BlockerKind::PathBlocked
    };
    if let Err(v) = &via {
        if class != BlockerKind::PathBlocked {
            blockers.extend(v.iter().take(MAX_BLOCKERS).map(|i| (*i, 0.0, layer)));
        }
    }
    if class == BlockerKind::PathBlocked {
        // What lies across the way to the other end, nearest first.
        let (shape, lo, hi) = track(centre, toward, c.width / 2.0);
        let mut hits = c.hits(&shape, lo, hi, Some(layer));
        hits.retain(|(i, _)| !matches!(c.items[*i].shape, Shape::Pad(p) if p.net_id == c.net));
        let d = |i: usize| {
            let it = &c.items[i];
            dist([(it.lo[0] + it.hi[0]) / 2.0, (it.lo[1] + it.hi[1]) / 2.0], centre)
        };
        hits.sort_by(|a, b| d(a.0).total_cmp(&d(b.0)));
        blockers.extend(hits.into_iter().map(|(i, g)| (i, g, layer)));
    }
    let mut seen = BTreeSet::new();
    let named: Vec<Blocker> = blockers
        .into_iter()
        .filter(|(i, _, _)| seen.insert(c.items[*i].id))
        .take(MAX_BLOCKERS)
        .map(|(i, _, l)| c.blocker(i, l))
        .collect();
    EndBlockers {
        at,
        pad: pad.map(|p| format!("{}.{}", p.footprint_ref, p.pad_number)),
        layer: layer_name(layer),
        class,
        free_directions_deg: free,
        via_fits,
        blockers: named,
        excluded_layers: if class == BlockerKind::LayerExcluded { excluded_free } else { Vec::new() },
    }
}

/// What blocks each end of the airwire of `net` from `from` to `to`.
pub fn airwire_blockers(board: &BoardSnapshot, cfg: &RouteConfig, net: NetId, from: [f64; 2], to: [f64; 2]) -> AirwireBlockers {
    let name = board.net_name(net).unwrap_or_default().to_string();
    let sizes = cfg.sizes_for(&name);
    let used: BTreeSet<LayerId> = board
        .pads()
        .flat_map(|p| p.copper_layers().collect::<Vec<_>>())
        .chain(board.segments.values().map(|s| s.layer))
        .chain(board.zones.values().map(|z| z.layer))
        .collect();
    // Every board has its outer layers; inner ones count when used.
    let layers: Vec<LayerId> =
        COPPER_LAYERS.iter().copied().filter(|l| used.contains(l) || matches!(l, LayerId::FCu | LayerId::BCu)).collect();
    let c = Ctx {
        board,
        items: board_items(board),
        net,
        width: sizes.trace_width_mm,
        via_d: sizes.via_diameter_mm,
        clearance: sizes.clearance_mm,
        class_cl: cfg.net_clearances(board).into_iter().filter(|(n, _)| *n != net).collect::<BTreeMap<_, _>>(),
        edge: cfg.edge_clearance_mm,
        allowed: layers.iter().copied().filter(|l| !cfg.excluded_layers.contains(l)).collect(),
        excluded: layers.iter().copied().filter(|l| cfg.excluded_layers.contains(l)).collect(),
    };
    AirwireBlockers { net: name, from: end(&c, from, to), to: end(&c, to, from) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pcb_core::{Footprint, ItemId, PadShape, TrackSegment};

    fn pad(r: &str, n: &str, net: NetId, at: [f64; 2]) -> Pad {
        Pad {
            id: pcb_core::ids::fnv1a64(&format!("{r}.{n}")),
            footprint_ref: r.into(),
            pad_number: n.into(),
            net_id: net,
            local_position: at,
            local_rotation_deg: 0.0,
            position: at,
            size_mm: [0.6, 0.6],
            rotation_deg: 0.0,
            shape: PadShape::Rect,
            layers: vec![LayerId::FCu],
            pin_function: String::new(),
        }
    }

    fn seg(id: ItemId, net: NetId, a: [f64; 2], b: [f64; 2]) -> TrackSegment {
        TrackSegment { id, kicad_uuid: None, net_id: net, layer: LayerId::FCu, start: a, end: b, width_mm: 0.2, locked: false }
    }

    /// U1.1 (net 1) at (10, 10), and U2.1 (net 1) at (20, 10).
    fn board() -> BoardSnapshot {
        let mut b = BoardSnapshot { outline: vec![[0.0, 0.0], [40.0, 0.0], [40.0, 30.0], [0.0, 30.0]], ..Default::default() };
        for (id, n) in [(1, "/A"), (2, "/B"), (3, "/C")] {
            b.nets.insert(id, n.into());
        }
        for (r, x) in [("U1", 10.0), ("U2", 20.0)] {
            b.footprints.insert(
                r.into(),
                Footprint {
                    reference: r.into(),
                    kicad_uuid: None,
                    value: "x".into(),
                    position: [x, 10.0],
                    rotation_deg: 0.0,
                    layer: LayerId::FCu,
                    pads: vec![pad(r, "1", 1, [x, 10.0])],
                    graphics: vec![],
                    locked: false,
                    group: None,
                },
            );
        }
        b
    }

    /// A ring of other-net tracks round (10, 10), `r` mm out, on F.Cu and B.Cu.
    fn ring(b: &mut BoardSnapshot, r: f64) {
        let c = [10.0, 10.0];
        let pts = [[c[0] - r, c[1] - r], [c[0] + r, c[1] - r], [c[0] + r, c[1] + r], [c[0] - r, c[1] + r]];
        for (n, layer) in [LayerId::FCu, LayerId::BCu].into_iter().enumerate() {
            for k in 0..4 {
                let id = 100 + (n * 4 + k) as u64;
                b.segments.insert(id, TrackSegment { layer, ..seg(id, 2, pts[k], pts[(k + 1) % 4]) });
            }
        }
    }

    fn cfg() -> RouteConfig {
        RouteConfig { clearance_mm: 0.2, via_diameter_mm: 0.6, ..RouteConfig::default() }
    }

    #[test]
    fn an_open_end_can_leave_and_place_a_via() {
        let b = board();
        let r = airwire_blockers(&b, &cfg(), 1, [10.0, 10.0], [20.0, 10.0]);
        assert_eq!(r.from.pad.as_deref(), Some("U1.1"));
        assert_eq!(r.from.free_directions_deg.len(), 8);
        assert!(r.from.via_fits);
        assert_eq!(r.from.class, BlockerKind::PathBlocked);
    }

    #[test]
    fn a_ring_of_tracks_boxes_the_pad_in_and_is_named() {
        let mut b = board();
        ring(&mut b, 0.8);
        let r = airwire_blockers(&b, &cfg(), 1, [10.0, 10.0], [20.0, 10.0]);
        assert_eq!(r.from.class, BlockerKind::BoxedIn, "{:?}", r.from);
        assert!(!r.from.via_fits && r.from.free_directions_deg.is_empty());
        assert!(!r.from.blockers.is_empty());
        assert!(r.from.blockers.iter().all(|x| x.kind == ItemKind::Track && x.net.as_deref() == Some("/B")));
        // The other end is open.
        assert_eq!(r.to.class, BlockerKind::PathBlocked);
        assert!(r.to.blockers.iter().any(|x| x.net.as_deref() == Some("/B")), "the ring lies across the way");
    }

    #[test]
    fn a_via_keepout_leaves_a_way_out_but_no_via_room() {
        let mut b = board();
        let c = [10.0, 10.0];
        let r = 2.5;
        b.zones.insert(
            300,
            pcb_core::Zone {
                id: 300,
                kicad_uuid: None,
                net_id: 0,
                name: "no vias".into(),
                layer: LayerId::FCu,
                outline: vec![[c[0] - r, c[1] - r], [c[0] + r, c[1] - r], [c[0] + r, c[1] + r], [c[0] - r, c[1] + r]],
                filled: vec![],
                keepout: Some(pcb_core::ZoneKeepout { tracks: false, vias: true, copper_pour: false }),
            },
        );
        let r = airwire_blockers(&b, &cfg(), 1, [10.0, 10.0], [20.0, 10.0]);
        assert_eq!(r.from.class, BlockerKind::NoViaRoom, "{:?}", r.from);
        assert!(!r.from.via_fits && r.from.free_directions_deg.len() == 8);
    }

    #[test]
    fn an_excluded_layer_with_the_only_way_out_is_named() {
        let mut b = board();
        ring(&mut b, 0.8);
        // An In1.Cu track elsewhere makes In1.Cu one of the board's layers.
        b.segments.insert(150, TrackSegment { layer: LayerId::In1Cu, ..seg(150, 3, [30.0, 20.0], [35.0, 20.0]) });
        // Through-hole pad; In1.Cu (no ring there) is the way out, but excluded.
        b.footprints.get_mut("U1").unwrap().pads[0].layers = vec![LayerId::FCu, LayerId::In1Cu, LayerId::BCu];
        let c = RouteConfig { excluded_layers: vec![LayerId::In1Cu], ..cfg() };
        let r = airwire_blockers(&b, &c, 1, [10.0, 10.0], [20.0, 10.0]);
        assert_eq!(r.from.class, BlockerKind::LayerExcluded, "{:?}", r.from);
        assert_eq!(r.from.excluded_layers, vec!["In1.Cu"]);
    }

    #[test]
    fn a_failed_route_is_recorded_and_explained() {
        let mut b = board();
        ring(&mut b, 0.8);
        let c = RouteConfig { skip_power_nets: false, nets: Some(vec![1]), ..cfg() };
        let mut session = crate::RouteSession::new(&b, c.clone());
        let mut guard = 0;
        while !session.is_finished() {
            session.advance(0, &mut |_e: pcb_core::BoardEvent| {});
            guard += 1;
            assert!(guard < 5_000_000);
        }
        let failed = &session.summary().failed_airwires;
        assert_eq!(failed.len(), 1, "{:?}", session.summary());
        let f = &failed[0];
        assert_eq!(f.net, "/A");
        let r = airwire_blockers(&b, &c, 1, f.from, f.to);
        let ends = [&r.from, &r.to];
        let boxed = ends.iter().find(|e| e.pad.as_deref() == Some("U1.1")).unwrap();
        assert_eq!(boxed.class, BlockerKind::BoxedIn, "{boxed:?}");
        assert!(boxed.blockers.iter().any(|x| x.kind == ItemKind::Track));
    }
}
