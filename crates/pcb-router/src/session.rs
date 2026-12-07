//! A routing run as a resumable state machine.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};

use grid_router::live::{Cell, LiveSearch, LiveStep, SearchParams};
use grid_router::GridRouter;
use pcb_core::ids::fnv1a64;
use pcb_core::geometry::dist;
use pcb_core::geometry::point_in_polygon;
use pcb_core::zonefill::{self, FillConfig};
use pcb_core::{
    compute_ratsnest, is_power_net_name, BoardEvent, BoardSnapshot, ItemId, LayerId, NetClass, NetId, Severity,
    TrackSegment, Via, Zone,
};
use serde::Serialize;

use crate::adapter::BoardToRouterAdapter;
use crate::config::{NetSizes, RouteConfig};
use crate::drc;
use crate::prune::{prune, prune_vacated, NetCopper};

/// Receives every event a session produces, in order.
pub trait RouterObserver {
    fn on_event(&mut self, event: BoardEvent);
}

impl<F: FnMut(BoardEvent)> RouterObserver for F {
    fn on_event(&mut self, event: BoardEvent) {
        self(event)
    }
}

/// What one [`RouteSession::advance`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Advance {
    /// A net was finished (routed or given up).
    pub net_finished: bool,
    /// A `SearchWavefront` was emitted.
    pub wavefront: bool,
    /// The run is over (`StageCompleted` was emitted).
    pub finished: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct RouteSummary {
    pub routed_nets: usize,
    pub unrouted_nets: usize,
    pub segments: usize,
    pub vias: usize,
    pub drc_violations: usize,
    pub iterations: u64,
    /// Names of the nets that could not be completed.
    pub failed: Vec<String>,
    /// The airwires the run gave up on (SPEC 14.6).
    pub failed_airwires: Vec<FailedAirwire>,
}

/// One airwire the router could not route: from the net's routed part
/// nearest it to the group it could not reach.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FailedAirwire {
    pub net: String,
    pub from: [f64; 2],
    pub to: [f64; 2],
    /// `no free path`, or `gave up after N iterations`.
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Start,
    Nets,
    Done,
}

struct PadTarget {
    label: String,
    position: [f64; 2],
    cells: Vec<Cell>,
}

struct NetJob {
    net: NetId,
    name: String,
    map: grid_router::GridObstacleMap,
    connected: HashSet<Cell>,
    pending: Vec<PadTarget>,
    search: Option<LiveSearch>,
    failed: bool,
    /// A differential pair's centre line (SPEC 12.2).
    pair: Option<PairPlan>,
    /// A pad's fan-out to its plane: the cells of the net's vias already
    /// there. Ending anywhere else places a new via.
    fanout: Option<HashSet<Cell>>,
}

/// A differential pair being routed as one centre line.
struct PairPlan {
    p: NetId,
    n: NetId,
    /// Pad centres: P and N at the start, then P and N at the end.
    p1: [f64; 2],
    n1: [f64; 2],
    p2: [f64; 2],
    n2: [f64; 2],
    c1: [f64; 2],
    c2: [f64; 2],
    /// Where the centre line's search starts and ends: a lead-out from
    /// each end's midpoint, square to its two pads, so neither track
    /// sweeps past its partner's pad.
    s1: [f64; 2],
    s2: [f64; 2],
    /// Track offset from the centre line, and via offset.
    d: f64,
    s: f64,
    sizes: NetSizes,
    adapter: BoardToRouterAdapter,
}

pub struct RouteSession {
    cfg: RouteConfig,
    board: BoardSnapshot,
    /// One adapter per entry of `sizes`; `net_class` picks a net's.
    adapters: Vec<BoardToRouterAdapter>,
    sizes: Vec<NetSizes>,
    net_class: BTreeMap<NetId, usize>,
    router: GridRouter,
    queue: VecDeque<NetId>,
    ripped: Vec<NetId>,
    /// Segments and vias pruned before routing (keep_valid_copper).
    removed: (Vec<ItemId>, Vec<ItemId>),
    job: Option<NetJob>,
    phase: Phase,
    summary: RouteSummary,
    created: BTreeSet<ItemId>,
    next_id: u64,
    wave_cells: Vec<[f32; 2]>,
    since_wave: usize,
    /// Differential pairs to route together, P → N (SPEC 12.2).
    pairs: BTreeMap<NetId, NetId>,
    /// Moved pads to fan out to their planes, after the nets.
    fanouts: VecDeque<ItemId>,
    /// Zones refilled before routing (`refill_zones_first`), to publish.
    refilled: Option<Vec<Zone>>,
}

impl RouteSession {
    /// Prepare a run on `board`.
    ///
    /// Without `keep_valid_copper`, each net's unlocked copper is ripped
    /// up (`NetRippedUp`) and the net routed from its pads and locked
    /// copper. With it, only broken copper is removed (`SegmentRemoved`,
    /// `ViaRemoved`; SPEC 11.8) and nets whose copper the routed nets now
    /// violate are added to the run.
    pub fn new(board: &BoardSnapshot, cfg: RouteConfig) -> Self {
        let ratsnest = compute_ratsnest(board);
        let mut pads_per_net = BTreeMap::<NetId, usize>::new();
        for p in board.footprints.values().flat_map(|f| &f.pads) {
            *pads_per_net.entry(p.net_id).or_default() += 1;
        }
        let routable = |id: NetId| id != 0 && pads_per_net.get(&id).copied().unwrap_or(0) >= 2;
        let mut chosen: BTreeSet<NetId> = board
            .nets
            .iter()
            .filter(|(id, name)| {
                let id = **id;
                routable(id)
                    && match (&cfg.connection, &cfg.nets) {
                        (Some(c), _) => **name == c.net_name,
                        (None, Some(list)) => list.contains(&id),
                        (None, None) => {
                            !(cfg.skip_power_nets && is_power_net_name(name))
                                && ratsnest.get(&id).is_some_and(|w| !w.is_empty())
                        }
                    }
            })
            .map(|(id, _)| *id)
            .collect();

        // A moved pad's power net with no plane is joined by tracks, so it
        // is rerouted like a signal net.
        if cfg.connection.is_none() {
            let planes: BTreeSet<NetId> =
                board.zones.values().filter(|z| z.keepout.is_none() && z.net_id != 0).map(|z| z.net_id).collect();
            chosen.extend(cfg.vacated_pads.iter().map(|p| p.net_id).filter(|n| routable(*n) && !planes.contains(n)));
        }

        let mut work = board.clone();
        let mut ripped = Vec::new();
        let mut removed = (Vec::new(), Vec::new());
        if cfg.connection.is_some() {
            // One airwire: everything already there stays.
        } else if cfg.keep_valid_copper {
            let mut item_net: BTreeMap<ItemId, (NetId, bool)> = BTreeMap::new();
            for s in work.segments.values() {
                item_net.insert(s.id, (s.net_id, !s.locked));
            }
            for v in work.vias.values() {
                item_net.insert(v.id, (v.net_id, !v.locked));
            }
            for p in work.footprints.values().flat_map(|f| &f.pads) {
                item_net.insert(p.id, (p.net_id, false));
            }
            // Moved pads count as routed copper too, whatever their net:
            // a part of only plane-net pads still breaks what it lands on.
            let moved: BTreeSet<ItemId> = cfg.vacated_pads.iter().map(|p| p.id).collect();
            let markers = drc::check_copper(&work, &cfg);
            let mut bad = BTreeSet::new();
            let mut broken = BTreeSet::new();
            for m in &markers {
                bad.insert(m.a);
                if let Some(b) = m.b {
                    bad.insert(b);
                    // Unlocked copper of another net that a routed net's
                    // pads or copper now crowd: that net is broken too.
                    for (x, y) in [(m.a, b), (b, m.a)] {
                        if let (Some((nx, _)), Some((ny, unlocked))) = (item_net.get(&x), item_net.get(&y)) {
                            let power_ok = !cfg.skip_power_nets || !work.net_name(*ny).is_some_and(is_power_net_name);
                            let routed = chosen.contains(nx) || moved.contains(&x);
                            if routed && !chosen.contains(ny) && *unlocked && routable(*ny) && power_ok {
                                broken.insert(*ny);
                            }
                        }
                    }
                }
            }
            chosen.extend(broken);
            for net in &chosen {
                let (segs, vias) = prune(&work, *net, &bad);
                for id in &segs {
                    work.segments.remove(id);
                }
                for id in &vias {
                    work.vias.remove(id);
                }
                removed.0.extend(segs);
                removed.1.extend(vias);
            }
        } else {
            for net in &chosen {
                let had = work.segments.values().any(|s| s.net_id == *net && !s.locked)
                    || work.vias.values().any(|v| v.net_id == *net && !v.locked);
                if had {
                    work.segments.retain(|_, s| s.net_id != *net || s.locked);
                    work.vias.retain(|_, v| v.net_id != *net || v.locked);
                    ripped.push(*net);
                }
            }
        }

        // Moved pads of plane nets the run leaves alone: clear the copper
        // that led only to where they were, and fan them out again later.
        let mut fanouts = VecDeque::new();
        let mut fanout_nets = BTreeSet::new();
        if cfg.connection.is_none() && !cfg.vacated_pads.is_empty() {
            let planes: BTreeSet<NetId> =
                work.zones.values().filter(|z| z.keepout.is_none() && z.net_id != 0).map(|z| z.net_id).collect();
            let mut by_net: BTreeMap<NetId, Vec<&pcb_core::Pad>> = BTreeMap::new();
            for p in &cfg.vacated_pads {
                if planes.contains(&p.net_id) && !chosen.contains(&p.net_id) {
                    by_net.entry(p.net_id).or_default().push(p);
                }
            }
            for (net, old) in &by_net {
                let (segs, vias) = prune_vacated(&work, *net, old);
                for id in &segs {
                    work.segments.remove(id);
                }
                for id in &vias {
                    work.vias.remove(id);
                }
                removed.0.extend(segs);
                removed.1.extend(vias);
                fanout_nets.insert(*net);
                fanouts.extend(old.iter().map(|p| p.id));
            }
        }
        let refilled = (cfg.refill_zones_first && work.zones.values().any(|z| z.keepout.is_none() && z.net_id != 0)).then(|| {
            let fill = FillConfig {
                clearance_mm: cfg.clearance_mm,
                edge_clearance_mm: cfg.edge_clearance_mm,
                net_clearance: cfg.net_clearances(&work),
                ..FillConfig::default()
            };
            let zones = zonefill::refill(&work, &fill);
            for z in &zones {
                work.zones.insert(z.id, z.clone());
            }
            zones
        });

        // Shortest nets first: they have the fewest ways round anything.
        let left = compute_ratsnest(&work);
        let mut nets: Vec<(f64, NetId)> = chosen
            .iter()
            .map(|id| {
                let len = left.get(id).map(|w| w.iter().map(|a| pcb_core::geometry::dist(a.from, a.to)).sum()).unwrap_or(0.0);
                (len, *id)
            })
            .collect();
        nets.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        // Pairs go first, as their P net; N comes with it.
        let mut pairs = BTreeMap::new();
        if cfg.connection.is_none() {
            for (p, n) in pcb_core::diff_pairs(&work, &cfg.net_classes) {
                if chosen.contains(&p) && chosen.contains(&n) {
                    pairs.insert(p, n);
                }
            }
        }
        let paired_n: BTreeSet<NetId> = pairs.values().copied().collect();
        nets.retain(|(_, n)| !paired_n.contains(n));
        nets.sort_by_key(|(_, n)| !pairs.contains_key(n));

        // One obstacle map per distinct set of sizes in use (SPEC 11.6).
        let mut sizes: Vec<NetSizes> = Vec::new();
        let mut net_class = BTreeMap::new();
        for net in nets.iter().map(|(_, n)| n).chain(&fanout_nets) {
            let sz = cfg.sizes_for(work.net_name(*net).unwrap_or(""));
            let i = sizes.iter().position(|x| *x == sz).unwrap_or_else(|| {
                sizes.push(sz);
                sizes.len() - 1
            });
            net_class.insert(*net, i);
        }
        if sizes.is_empty() {
            sizes.push(cfg.default_sizes());
        }
        let clearances: BTreeMap<NetId, f64> = {
            let classes = cfg.net_clearances(&work);
            work.nets.keys().map(|n| (*n, classes.get(n).copied().unwrap_or(cfg.clearance_mm))).collect()
        };
        let adapters = sizes
            .iter()
            .map(|sz| BoardToRouterAdapter::with_clearances(&work, &cfg.with_sizes(*sz), clearances.clone()))
            .collect();
        let router = GridRouter::new(
            cfg.via_cost.saturating_mul(1000),
            cfg.h_weight,
            Some(cfg.turn_cost),
            Some(1),
            0,
            0,
            None,
            None,
            None,
            0,
            0,
            0,
            0,
            0,
        );
        Self {
            queue: nets.into_iter().map(|(_, n)| n).collect(),
            cfg,
            board: work,
            adapters,
            sizes,
            net_class,
            router,
            ripped,
            removed,
            job: None,
            phase: Phase::Start,
            summary: RouteSummary::default(),
            created: BTreeSet::new(),
            next_id: 0,
            wave_cells: Vec::new(),
            since_wave: 0,
            pairs,
            fanouts,
            refilled,
        }
    }

    pub fn is_finished(&self) -> bool {
        self.phase == Phase::Done
    }

    pub fn summary(&self) -> &RouteSummary {
        &self.summary
    }

    /// The board as this run has left it so far.
    pub fn board(&self) -> &BoardSnapshot {
        &self.board
    }

    /// Nets still waiting, the current one included.
    pub fn nets_left(&self) -> usize {
        self.queue.len() + usize::from(self.job.is_some())
    }

    /// Do at most one A* step (or one setup step) and report it.
    /// `wavefront_interval`: emit a `SearchWavefront` every N expanded
    /// cells (0 = never).
    pub fn advance(&mut self, wavefront_interval: usize, obs: &mut dyn RouterObserver) -> Advance {
        match self.phase {
            Phase::Done => Advance { finished: true, ..Default::default() },
            Phase::Start => {
                obs.on_event(BoardEvent::StageStarted {
                    stage_id: self.cfg.stage_id.clone(),
                    label: self.cfg.label.clone(),
                    metadata: serde_json::json!({
                        "router": "KiCadRoutingTools rust_router (grid A*)",
                        "nets": self.queue.len(),
                        "layers": self.adapters[0].layers.layers.iter().filter_map(|l| l.kicad_name()).collect::<Vec<_>>(),
                        "grid_step_mm": self.cfg.grid_step_mm,
                        "trace_width_mm": self.cfg.trace_width_mm,
                        "clearance_mm": self.cfg.clearance_mm,
                        "via_diameter_mm": self.cfg.via_diameter_mm,
                        "via_drill_mm": self.cfg.via_drill_mm,
                        "via_cost": self.cfg.via_cost,
                    }),
                });
                for net in std::mem::take(&mut self.ripped) {
                    let net_name = self.board.net_name(net).unwrap_or_default().to_string();
                    obs.on_event(BoardEvent::NetRippedUp { net_id: net, net_name });
                }
                let (segs, vias) = std::mem::take(&mut self.removed);
                for segment_id in segs {
                    obs.on_event(BoardEvent::SegmentRemoved { segment_id });
                }
                for via_id in vias {
                    obs.on_event(BoardEvent::ViaRemoved { via_id });
                }
                if let Some(zones) = self.refilled.take() {
                    obs.on_event(BoardEvent::ZonesRefilled { zones });
                }
                self.phase = Phase::Nets;
                Advance::default()
            }
            Phase::Nets => self.advance_nets(wavefront_interval, obs),
        }
    }

    /// Stop early: what is routed stays, the rest counts as unrouted.
    pub fn cancel(&mut self, obs: &mut dyn RouterObserver) {
        if self.phase == Phase::Done {
            return;
        }
        if self.phase == Phase::Start {
            self.advance(0, obs);
        }
        if let Some(job) = self.job.take() {
            self.summary.unrouted_nets += 1;
            self.summary.failed.push(job.name);
        }
        for net in std::mem::take(&mut self.queue) {
            self.summary.unrouted_nets += 1;
            self.summary.failed.push(self.board.net_name(net).unwrap_or_default().to_string());
        }
        self.finish(obs);
    }

    fn advance_nets(&mut self, interval: usize, obs: &mut dyn RouterObserver) -> Advance {
        let Some(job) = self.job.as_mut() else {
            if let Some(pad) = self.fanouts.pop_front() {
                self.start_fanout(pad, obs);
                return Advance::default();
            }
            match self.queue.pop_front() {
                Some(net) => match self.pairs.remove(&net) {
                    Some(n) => {
                        if let Err(why) = self.start_pair(net, n) {
                            self.uncouple(net, n, &why, obs);
                        }
                    }
                    None => self.start_net(net),
                },
                None => {
                    self.finish(obs);
                    return Advance { finished: true, ..Default::default() };
                }
            }
            return Advance::default();
        };

        if job.search.is_none() {
            if job.pending.is_empty() {
                let job = self.job.take().unwrap();
                if job.failed {
                    self.summary.unrouted_nets += 1;
                    self.summary.failed.push(job.name);
                } else {
                    self.summary.routed_nets += 1;
                }
                self.wave_cells.clear();
                self.since_wave = 0;
                return Advance { net_finished: true, ..Default::default() };
            }
            let mut sources: Vec<Cell> = job.connected.iter().copied().collect();
            sources.sort_unstable();
            let targets: Vec<Cell> = job.pending.iter().flat_map(|p| p.cells.iter().copied()).collect();
            let params = SearchParams { max_iterations: self.cfg.max_iterations, ..Default::default() };
            job.search = Some(LiveSearch::new(&self.router, sources, targets, &params));
            return Advance::default();
        }

        let search = job.search.as_mut().unwrap();
        let step = search.step(&self.router, &job.map);
        match step {
            LiveStep::Skipped => Advance::default(),
            LiveStep::Expanded(cell) => {
                self.summary.iterations += 1;
                self.wave_cells.push(cell_f32(&self.adapters[0], cell));
                self.since_wave += 1;
                if interval > 0 && self.since_wave >= interval {
                    let net_id = job.net;
                    let path = job.search.as_mut().unwrap().path_to(cell);
                    let event = BoardEvent::SearchWavefront {
                        net_id,
                        layer: self.adapters[0].layers.layer(cell.2),
                        explored_cells: std::mem::take(&mut self.wave_cells),
                            active_path: path.iter().map(|c| cell_f32(&self.adapters[0], *c)).collect(),
                    };
                    self.since_wave = 0;
                    obs.on_event(event);
                    return Advance { wavefront: true, ..Default::default() };
                }
                Advance::default()
            }
            LiveStep::Found(path) if job.pair.is_some() => {
                self.since_wave = 0;
                self.wave_cells.clear();
                let mut job = self.job.take().unwrap();
                let plan = job.pair.take().unwrap();
                match self.commit_pair(&plan, &path, obs) {
                    Ok(()) => {
                        self.summary.routed_nets += 2;
                        Advance { net_finished: true, ..Default::default() }
                    }
                    Err(why) => {
                        self.uncouple(plan.p, plan.n, &why, obs);
                        Advance::default()
                    }
                }
            }
            LiveStep::Failed { .. } if job.pair.is_some() => {
                let plan = self.job.take().unwrap().pair.unwrap();
                self.wave_cells.clear();
                self.since_wave = 0;
                self.uncouple(plan.p, plan.n, "no coupled path", obs);
                Advance::default()
            }
            LiveStep::Found(path) => {
                let mut adv = Advance::default();
                if interval > 0 {
                    let last = *path.last().unwrap();
                    obs.on_event(BoardEvent::SearchWavefront {
                        net_id: job.net,
                        layer: self.adapters[0].layers.layer(last.2),
                        explored_cells: std::mem::take(&mut self.wave_cells),
                        active_path: path.iter().map(|c| cell_f32(&self.adapters[0], *c)).collect(),
                    });
                    adv.wavefront = true;
                }
                self.since_wave = 0;
                let net = job.net;
                let new_via = job.fanout.as_ref().map(|have| !have.contains(path.last().unwrap()));
                self.commit_path(&path, obs);
                if new_via == Some(true) {
                    let ci = self.net_class.get(&net).copied().unwrap_or(0);
                    let last = path.last().unwrap();
                    let at = self.adapters[ci].mm_of(last.0, last.1);
                    self.emit_via(net, at, self.sizes[ci], obs);
                }
                adv
            }
            LiveStep::Failed { iterations, exhausted } => {
                let job = self.job.as_mut().unwrap();
                let target = &job.pending[0];
                let why = if exhausted {
                    "no free path".to_string()
                } else {
                    format!("gave up after {iterations} iterations")
                };
                obs.on_event(BoardEvent::AnnotationAdded {
                    id: format!("{}:unrouted:{}", self.cfg.stage_id, job.name),
                    x_mm: target.position[0],
                    y_mm: target.position[1],
                    text: format!("{} not routed to {}: {}", job.name, target.label, why),
                    severity: Severity::Warning,
                });
                // Every group left unreached is a failed airwire, from the
                // nearest point of what is connected (a pad centre if one is
                // there).
                let ci = self.net_class.get(&job.net).copied().unwrap_or(0);
                let adapter = &self.adapters[ci];
                let pads: Vec<[f64; 2]> =
                    self.board.pads().filter(|p| p.net_id == job.net).map(|p| p.position).collect();
                for t in &job.pending {
                    let from = job
                        .connected
                        .iter()
                        .map(|c| adapter.mm_of(c.0, c.1))
                        .min_by(|a, b| dist(*a, t.position).total_cmp(&dist(*b, t.position)));
                    let Some(from) = from else { continue };
                    let snapped = pads
                        .iter()
                        .copied()
                        .filter(|p| dist(*p, from) <= adapter.step * 2.0)
                        .min_by(|a, b| dist(*a, from).total_cmp(&dist(*b, from)))
                        .unwrap_or(from);
                    self.summary.failed_airwires.push(FailedAirwire {
                        net: job.name.clone(),
                        from: snapped,
                        to: t.position,
                        reason: why.clone(),
                    });
                }
                job.failed = true;
                job.pending.clear();
                job.search = None;
                self.wave_cells.clear();
                self.since_wave = 0;
                Advance::default()
            }
        }
    }

    fn start_net(&mut self, net: NetId) {
        let ci = self.net_class.get(&net).copied().unwrap_or(0);
        let adapter = &self.adapters[ci];
        let mut map = adapter.map_for_net(net);
        let copper = NetCopper::of(&self.board, net);
        let (pg, sg, vg) = copper.split_groups();
        // Each connected group of pads and kept copper is one target.
        let mut groups: BTreeMap<usize, PadTarget> = BTreeMap::new();
        let mut add = |g: usize, label: String, position: [f64; 2], cells: Vec<Cell>| {
            let t = groups.entry(g).or_insert_with(|| PadTarget { label: label.clone(), position, cells: Vec::new() });
            if t.label == "copper" && label != "copper" {
                t.label = label;
                t.position = position;
            }
            t.cells.extend(cells);
        };
        for (p, g) in copper.pads.iter().zip(&pg) {
            let cells = adapter.pad_cells(p, &map);
            // The pad centre may sit in a neighbour's clearance halo on a
            // coarse grid; let the search start or end there anyway.
            let (cx, cy) = adapter.cell_of(p.position);
            for c in cells.iter().filter(|c| (c.0, c.1) == (cx, cy)) {
                map.add_source_target_cell(c.0, c.1, c.2 as usize);
            }
            add(*g, format!("{}.{}", p.footprint_ref, p.pad_number), p.position, cells);
        }
        for (s, g) in copper.segs.iter().zip(&sg) {
            add(*g, "copper".into(), s.start, adapter.segment_cells(s));
        }
        for (v, g) in copper.vias.iter().zip(&vg) {
            add(*g, "copper".into(), v.position, adapter.via_cells(v));
        }
        let mut targets: Vec<PadTarget> = groups.into_values().filter(|t| !t.cells.is_empty()).collect();
        for t in &mut targets {
            t.cells.sort_unstable();
            t.cells.dedup();
        }
        let name = self.board.net_name(net).unwrap_or_default().to_string();
        let mut connected = HashSet::new();
        if let (Some(c), false) = (&self.cfg.connection, targets.is_empty()) {
            // One airwire: from the group nearest `from` to the one nearest `to`.
            let near = |t: &PadTarget, q: [f64; 2]| {
                t.cells.iter().map(|c| dist(adapter.mm_of(c.0, c.1), q)).fold(f64::INFINITY, f64::min)
            };
            let pick = |q: [f64; 2]| (0..targets.len()).min_by(|a, b| near(&targets[*a], q).total_cmp(&near(&targets[*b], q))).unwrap();
            let (src, dst) = (pick(c.from), pick(c.to));
            connected.extend(targets[src].cells.iter().copied());
            targets = if dst == src { Vec::new() } else { vec![targets.swap_remove(dst)] };
        } else if !targets.is_empty() {
            // Start from the group nearest the others' centre.
            let n = targets.len() as f64;
            let c = targets.iter().fold([0.0, 0.0], |a, t| [a[0] + t.position[0] / n, a[1] + t.position[1] / n]);
            let first = (0..targets.len())
                .min_by(|a, b| {
                    pcb_core::geometry::dist(targets[*a].position, c)
                        .total_cmp(&pcb_core::geometry::dist(targets[*b].position, c))
                })
                .unwrap();
            let t = targets.remove(first);
            connected.extend(t.cells);
        }
        self.job = Some(NetJob { net, name, map, connected, pending: targets, search: None, failed: false, pair: None, fanout: None });
    }

    /// Set up the fan-out of a moved pad to its net's plane: a short track
    /// on the pad's layer to one of the net's vias near it, or to a free
    /// spot over the plane, where a new via goes. Nothing to do when the
    /// pad is on a plane layer itself or already reaches a via.
    fn start_fanout(&mut self, pad_id: ItemId, obs: &mut dyn RouterObserver) {
        const REACH_MM: f64 = 2.5;
        let Some(pad) = self.board.pads().find(|p| p.id == pad_id).cloned() else { return };
        let net = pad.net_id;
        let planes: Vec<&Zone> =
            self.board.zones.values().filter(|z| z.keepout.is_none() && z.net_id == net && z.outline.len() >= 3).collect();
        if planes.is_empty() || planes.iter().any(|z| pad.on_layer(z.layer)) {
            return;
        }
        let copper = NetCopper::of(&self.board, net);
        let (pg, _, vg) = copper.split_groups();
        let Some(i) = copper.pads.iter().position(|p| p.id == pad_id) else { return };
        let reaches = vg.contains(&pg[i])
            || copper.pads.iter().zip(&pg).any(|(p, g)| *g == pg[i] && planes.iter().any(|z| p.on_layer(z.layer)));
        if reaches {
            return;
        }
        let ci = self.net_class.get(&net).copied().unwrap_or(0);
        let adapter = &self.adapters[ci];
        let sz = self.sizes[ci];
        let mut map = adapter.map_for_net(net);
        let layers: Vec<u8> = pad.copper_layers().filter_map(|l| adapter.layers.index_of(l)).collect();
        let name = format!("{} ({}.{})", self.board.net_name(net).unwrap_or_default(), pad.footprint_ref, pad.pad_number);
        let mut connected: HashSet<Cell> = adapter.pad_cells(&pad, &map).into_iter().filter(|c| layers.contains(&c.2)).collect();
        let (cx, cy) = adapter.cell_of(pad.position);
        for c in connected.iter().filter(|c| (c.0, c.1) == (cx, cy)) {
            map.add_source_target_cell(c.0, c.1, c.2 as usize);
        }
        // The net's vias within reach, and free spots over a plane.
        let near_vias: Vec<&Via> = copper.vias.iter().copied().filter(|v| dist(v.position, pad.position) <= REACH_MM).collect();
        let mut have = HashSet::new();
        for v in &near_vias {
            have.extend(adapter.via_cells(v).into_iter().filter(|c| layers.contains(&c.2)));
        }
        let mut cells: Vec<Cell> = have.iter().copied().collect();
        let keep_off = sz.via_diameter_mm / 2.0 + sz.clearance_mm;
        let n = (REACH_MM / self.cfg.grid_step_mm).ceil() as i32;
        for gx in cx - n..=cx + n {
            for gy in cy - n..=cy + n {
                let p = adapter.mm_of(gx, gy);
                if dist(p, pad.position) > REACH_MM
                    || pad.contains(p, keep_off)
                    || map.is_via_blocked(gx, gy)
                    || near_vias.iter().any(|v| dist(v.position, p) < sz.via_diameter_mm)
                    || !planes.iter().any(|z| point_in_polygon(p, &z.outline))
                {
                    continue;
                }
                cells.extend(layers.iter().filter(|l| !map.is_blocked(gx, gy, **l as usize)).map(|l| (gx, gy, *l)));
            }
        }
        if connected.is_empty() || cells.is_empty() {
            obs.on_event(BoardEvent::AnnotationAdded {
                id: format!("{}:unrouted:{name}", self.cfg.stage_id),
                x_mm: pad.position[0],
                y_mm: pad.position[1],
                text: format!("{name} not routed to its plane: no room for a via within {REACH_MM} mm"),
                severity: Severity::Warning,
            });
            self.summary.unrouted_nets += 1;
            self.summary.failed.push(name);
            return;
        }
        cells.sort_unstable();
        cells.dedup();
        connected.retain(|c| !cells.contains(c));
        // The track stays on the pad's layer: no vias on the way, which
        // would put it on a plane layer.
        let m = n + (1.5 / self.cfg.grid_step_mm).ceil() as i32;
        for gx in cx - m..=cx + m {
            for gy in cy - m..=cy + m {
                map.add_blocked_via(gx, gy);
            }
        }
        let target = PadTarget { label: "its plane".into(), position: pad.position, cells };
        self.job = Some(NetJob {
            net,
            name,
            map,
            connected,
            pending: vec![target],
            search: None,
            failed: false,
            pair: None,
            fanout: Some(have),
        });
    }

    /// Route a pair's nets one by one after all, and say why.
    fn uncouple(&mut self, p: NetId, n: NetId, why: &str, obs: &mut dyn RouterObserver) {
        let pn = self.board.net_name(p).unwrap_or_default().to_string();
        let nn = self.board.net_name(n).unwrap_or_default().to_string();
        let at = self.board.pads().find(|q| q.net_id == p).map_or([0.0, 0.0], |q| q.position);
        obs.on_event(BoardEvent::AnnotationAdded {
            id: format!("{}:uncoupled:{pn}", self.cfg.stage_id),
            x_mm: at[0],
            y_mm: at[1],
            text: format!("{pn} / {nn} routed uncoupled: {why}"),
            severity: Severity::Warning,
        });
        self.queue.push_front(n);
        self.queue.push_front(p);
    }

    /// Set up a pair's centre-line search (SPEC 12.2).
    fn start_pair(&mut self, p: NetId, n: NetId) -> Result<(), String> {
        let pads = |net: NetId| -> Vec<pcb_core::Pad> { self.board.pads().filter(|q| q.net_id == net).cloned().collect() };
        let (pp, np) = (pads(p), pads(n));
        if pp.len() != 2 || np.len() != 2 {
            return Err(format!("{} and {} pads, not two each", pp.len(), np.len()));
        }
        let has_copper = |net: NetId| {
            self.board.segments.values().any(|s| s.net_id == net) || self.board.vias.values().any(|v| v.net_id == net)
        };
        if has_copper(p) || has_copper(n) {
            return Err("the pair already has copper".into());
        }
        let pname = self.board.net_name(p).unwrap_or_default().to_string();
        let sizes = self.cfg.sizes_for(&pname);
        let gap = NetClass::find(&self.cfg.net_classes, &pname).and_then(|c| c.diff_pair_gap_mm).unwrap_or(sizes.clearance_mm);
        let w = sizes.trace_width_mm;
        let d = (w + gap) / 2.0;
        let s = d.max((sizes.via_diameter_mm + sizes.clearance_mm) / 2.0);
        // N's copper counts as P's, so the pair's own pads are free.
        let mut merged = self.board.clone();
        for f in merged.footprints.values_mut() {
            for q in &mut f.pads {
                if q.net_id == n {
                    q.net_id = p;
                }
            }
        }
        let centre = NetSizes {
            trace_width_mm: 2.0 * w + gap,
            clearance_mm: sizes.clearance_mm,
            via_diameter_mm: 2.0 * s + sizes.via_diameter_mm,
            via_drill_mm: sizes.via_drill_mm,
        };
        let clearances: BTreeMap<NetId, f64> = {
            let classes = self.cfg.net_clearances(&merged);
            merged.nets.keys().map(|k| (*k, classes.get(k).copied().unwrap_or(self.cfg.clearance_mm))).collect()
        };
        let adapter = BoardToRouterAdapter::with_clearances(&merged, &self.cfg.with_sizes(centre), clearances);
        let mut map = adapter.map_for_net(p);
        let (p1, p2) = (pp[0].clone(), pp[1].clone());
        let near = |q: &pcb_core::Pad, to: &pcb_core::Pad| dist(q.position, to.position);
        let (n1, n2) = if near(&np[0], &p1) + near(&np[1], &p2) <= near(&np[1], &p1) + near(&np[0], &p2) {
            (np[0].clone(), np[1].clone())
        } else {
            (np[1].clone(), np[0].clone())
        };
        let mid = |a: [f64; 2], b: [f64; 2]| [(a[0] + b[0]) / 2.0, (a[1] + b[1]) / 2.0];
        let (c1, c2) = (mid(p1.position, n1.position), mid(p2.position, n2.position));
        // Lead out square to the pad pair, towards the other end, far
        // enough that a 45-degree turn clears both pads.
        let lead_out = |a: &pcb_core::Pad, b: &pcb_core::Pad, c: [f64; 2], other: [f64; 2]| -> [f64; 2] {
            let ax = [b.position[0] - a.position[0], b.position[1] - a.position[1]];
            let l = (ax[0] * ax[0] + ax[1] * ax[1]).sqrt().max(1e-12);
            let mut nrm = [-ax[1] / l, ax[0] / l];
            if nrm[0] * (other[0] - c[0]) + nrm[1] * (other[1] - c[1]) < 0.0 {
                nrm = [-nrm[0], -nrm[1]];
            }
            let half = |q: &pcb_core::Pad| q.size_mm[0].max(q.size_mm[1]) / 2.0;
            let len = half(a).max(half(b)) + sizes.clearance_mm + w + gap;
            [c[0] + nrm[0] * len, c[1] + nrm[1] * len]
        };
        let (s1, s2) = (lead_out(&p1, &n1, c1, c2), lead_out(&p2, &n2, c2, c1));
        let end_cells = |a: &pcb_core::Pad, b: &pcb_core::Pad, c: [f64; 2]| -> Vec<Cell> {
            let (gx, gy) = adapter.cell_of(c);
            a.copper_layers()
                .filter(|l| b.on_layer(*l))
                .filter_map(|l| adapter.layers.index_of(l))
                .map(|li| (gx, gy, li))
                .collect()
        };
        let (src, dst) = (end_cells(&p1, &n1, s1), end_cells(&p2, &n2, s2));
        if src.is_empty() || dst.is_empty() {
            return Err("pair pads share no routed layer".into());
        }
        for c in src.iter().chain(&dst) {
            map.add_source_target_cell(c.0, c.1, c.2 as usize);
        }
        self.job = Some(NetJob {
            net: p,
            name: pname,
            map,
            connected: src.into_iter().collect(),
            pending: vec![PadTarget { label: format!("{}.{}", p2.footprint_ref, p2.pad_number), position: s2, cells: dst }],
            search: None,
            failed: false,
            fanout: None,
            pair: Some(PairPlan {
                p,
                n,
                p1: p1.position,
                n1: n1.position,
                p2: p2.position,
                n2: n2.position,
                c1,
                c2,
                s1,
                s2,
                d,
                s,
                sizes,
                adapter,
            }),
        });
        Ok(())
    }

    /// Offset a found centre line into the pair's two tracks and commit
    /// them, or say why not.
    fn commit_pair(&mut self, plan: &PairPlan, path: &[Cell], obs: &mut dyn RouterObserver) -> Result<(), String> {
        let a = &plan.adapter;
        let mut path = path.to_vec();
        if let (Some(f), Some(l)) = (path.first(), path.last()) {
            let (f, l) = (a.mm_of(f.0, f.1), a.mm_of(l.0, l.1));
            if dist(f, plan.s1) + dist(l, plan.s2) > dist(f, plan.s2) + dist(l, plan.s1) {
                path.reverse();
            }
        }
        // Runs of corner points per layer; a via between consecutive runs.
        let mut runs: Vec<(Vec<[f64; 2]>, u8)> = Vec::new();
        let mut last_dir: Option<(i32, i32)> = None;
        for (k, c) in path.iter().enumerate() {
            let pt = a.mm_of(c.0, c.1);
            if k == 0 {
                runs.push((vec![pt], c.2));
                continue;
            }
            let prev = path[k - 1];
            if c.2 != prev.2 {
                runs.push((vec![pt], c.2));
                last_dir = None;
                continue;
            }
            let dir = ((c.0 - prev.0).signum(), (c.1 - prev.1).signum());
            let run = &mut runs.last_mut().unwrap().0;
            if last_dir.is_some_and(|d| d == dir) {
                *run.last_mut().unwrap() = pt;
            } else {
                run.push(pt);
            }
            last_dir = Some(dir);
        }
        // The lead-outs back to each end's midpoint.
        if let Some(r) = runs.first_mut() {
            r.0.insert(0, plan.c1);
        }
        if let Some(r) = runs.last_mut() {
            r.0.push(plan.c2);
        }
        for (r, _) in &mut runs {
            r.dedup_by(|x, y| dist(*x, *y) < 1e-9);
        }
        runs.retain(|(r, _)| r.len() >= 2);
        if runs.is_empty() {
            return Err("pair ends too close together".into());
        }
        let unit = |a: [f64; 2], b: [f64; 2]| {
            let l = dist(a, b).max(1e-12);
            [(b[0] - a[0]) / l, (b[1] - a[1]) / l]
        };
        let normal = |d: [f64; 2]| [-d[1], d[0]];
        let dot = |a: [f64; 2], b: [f64; 2]| a[0] * b[0] + a[1] * b[1];
        let sub = |a: [f64; 2], b: [f64; 2]| [a[0] - b[0], a[1] - b[1]];
        let first = &runs[0].0;
        let last = &runs.last().unwrap().0;
        let n0 = normal(unit(first[0], first[1]));
        let n9 = normal(unit(last[last.len() - 2], last[last.len() - 1]));
        let side = |v: f64| if v >= 0.0 { 1.0 } else { -1.0 };
        let sgn = side(dot(n0, sub(plan.p1, plan.c1)));
        let end = dot(n9, sub(plan.p2, plan.c2));
        if end.abs() > 1e-9 && side(end) != sgn {
            return Err("the pair would have to cross over".into());
        }
        // Offset each run by `o` (× sign): mitred corners; ends at a via
        // use the via offset.
        let offset_run = |pts: &[[f64; 2]], o: f64, via_start: bool, via_end: bool| -> Vec<[f64; 2]> {
            let m = pts.len();
            (0..m)
                .map(|k| {
                    let nin = (k > 0).then(|| normal(unit(pts[k - 1], pts[k])));
                    let nout = (k + 1 < m).then(|| normal(unit(pts[k], pts[k + 1])));
                    let (nv, mag) = match (nin, nout) {
                        (Some(a), Some(b)) => {
                            let s = [a[0] + b[0], a[1] + b[1]];
                            let l = (s[0] * s[0] + s[1] * s[1]).sqrt().max(1e-12);
                            let mdir = [s[0] / l, s[1] / l];
                            (mdir, o / dot(mdir, a).max(0.3))
                        }
                        (Some(a), None) => (a, if via_end { plan.s * o.signum() } else { o }),
                        (None, Some(b)) => (b, if via_start { plan.s * o.signum() } else { o }),
                        (None, None) => (n0, o),
                    };
                    [pts[k][0] + nv[0] * mag, pts[k][1] + nv[1] * mag]
                })
                .collect()
        };
        let sz = plan.sizes;
        let nr = runs.len();
        let mut segs: Vec<(NetId, LayerId, [f64; 2], [f64; 2])> = Vec::new();
        let mut vias: Vec<(NetId, [f64; 2])> = Vec::new();
        for (net, sign, start_pad, end_pad) in [(plan.p, sgn, plan.p1, plan.p2), (plan.n, -sgn, plan.n1, plan.n2)] {
            let mut prev_end: Option<[f64; 2]> = None;
            for (k, (pts, li)) in runs.iter().enumerate() {
                let layer = a.layers.layer(*li);
                let mut off = offset_run(pts, sign * plan.d, k > 0, k + 1 < nr);
                if let Some(v) = prev_end {
                    // The via the previous run ended on.
                    off[0] = v;
                }
                let mut line = off.clone();
                if k == 0 {
                    line.insert(0, start_pad);
                }
                if k + 1 == nr {
                    line.push(end_pad);
                }
                for w in line.windows(2) {
                    if dist(w[0], w[1]) > 1e-9 {
                        segs.push((net, layer, w[0], w[1]));
                    }
                }
                if k + 1 < nr {
                    let v = *off.last().unwrap();
                    vias.push((net, v));
                    prev_end = Some(v);
                }
            }
        }
        // The offsets and stubs are not searched, so check them before
        // committing anything.
        let mut trial = self.board.clone();
        let mut ids = BTreeSet::new();
        for (k, (net, layer, s, e)) in segs.iter().enumerate() {
            let id = u64::MAX - k as u64;
            ids.insert(id);
            let seg = TrackSegment { id, kicad_uuid: None, net_id: *net, layer: *layer, start: *s, end: *e, width_mm: sz.trace_width_mm, locked: false };
            trial.segments.insert(id, seg);
        }
        for (k, (net, at)) in vias.iter().enumerate() {
            let id = u64::MAX / 2 - k as u64;
            ids.insert(id);
            let via = Via {
                id,
                kicad_uuid: None,
                net_id: *net,
                position: *at,
                diameter_mm: sz.via_diameter_mm,
                drill_mm: sz.via_drill_mm,
                start_layer: LayerId::FCu,
                end_layer: LayerId::BCu,
                locked: false,
            };
            trial.vias.insert(id, via);
        }
        if let Some(v) = drc::clearance_violations(&trial, sz.clearance_mm, Some(&ids)).first() {
            return Err(format!("too tight near ({:.2}, {:.2}): {:.3} mm gap", v.at[0], v.at[1], v.gap_mm));
        }
        for (net, layer, s, e) in segs {
            self.emit_segment(net, layer, s, e, sz.trace_width_mm, obs);
        }
        for (net, at) in vias {
            self.emit_via(net, at, sz, obs);
        }
        Ok(())
    }

    fn emit_segment(&mut self, net: NetId, layer: LayerId, start: [f64; 2], end: [f64; 2], width: f64, obs: &mut dyn RouterObserver) {
        let seg = TrackSegment { id: self.new_id(), kicad_uuid: None, net_id: net, layer, start, end, width_mm: width, locked: false };
        for a in &mut self.adapters {
            a.add_segment(&seg);
        }
        self.created.insert(seg.id);
        self.board.segments.insert(seg.id, seg.clone());
        self.summary.segments += 1;
        obs.on_event(BoardEvent::SegmentAdded(seg));
    }

    fn emit_via(&mut self, net: NetId, position: [f64; 2], sz: NetSizes, obs: &mut dyn RouterObserver) {
        let via = Via {
            id: self.new_id(),
            kicad_uuid: None,
            net_id: net,
            position,
            diameter_mm: sz.via_diameter_mm,
            drill_mm: sz.via_drill_mm,
            start_layer: LayerId::FCu,
            end_layer: LayerId::BCu,
            locked: false,
        };
        for a in &mut self.adapters {
            a.add_via(&via);
        }
        self.created.insert(via.id);
        self.board.vias.insert(via.id, via.clone());
        self.summary.vias += 1;
        obs.on_event(BoardEvent::ViaPlaced(via));
    }

    /// Turn a found path into tracks and vias, emit them, and make them
    /// obstacles for the nets still to come.
    fn commit_path(&mut self, path: &[Cell], obs: &mut dyn RouterObserver) {
        let (tracks, vias) = self.adapters[0].path_geometry(path);
        let net = self.job.as_ref().unwrap().net;
        let sz = self.sizes[self.net_class.get(&net).copied().unwrap_or(0)];
        for (start, end, layer) in tracks {
            let seg = TrackSegment {
                id: self.new_id(),
                kicad_uuid: None,
                net_id: net,
                layer,
                start,
                end,
                width_mm: sz.trace_width_mm,
                locked: false,
            };
            for a in &mut self.adapters {
                a.add_segment(&seg);
            }
            self.created.insert(seg.id);
            self.board.segments.insert(seg.id, seg.clone());
            self.summary.segments += 1;
            obs.on_event(BoardEvent::SegmentAdded(seg));
        }
        for position in vias {
            let via = Via {
                id: self.new_id(),
                kicad_uuid: None,
                net_id: net,
                position,
                diameter_mm: sz.via_diameter_mm,
                drill_mm: sz.via_drill_mm,
                start_layer: LayerId::FCu,
                end_layer: LayerId::BCu,
                locked: false,
            };
            for a in &mut self.adapters {
                a.add_via(&via);
            }
            self.created.insert(via.id);
            self.board.vias.insert(via.id, via.clone());
            self.summary.vias += 1;
            obs.on_event(BoardEvent::ViaPlaced(via));
        }

        let job = self.job.as_mut().unwrap();
        job.search = None;
        let last = *path.last().unwrap();
        job.connected.extend(path.iter().copied());
        if let Some(i) = job.pending.iter().position(|p| p.cells.contains(&last)) {
            let reached = job.pending.remove(i);
            job.connected.extend(reached.cells);
        }
    }

    fn finish(&mut self, obs: &mut dyn RouterObserver) {
        let markers = drc::check_board(&self.board, &self.cfg);
        self.summary.drc_violations = drc::violations(&markers);
        obs.on_event(BoardEvent::DrcReported { stage_id: Some(self.cfg.stage_id.clone()), markers });
        obs.on_event(BoardEvent::StageCompleted {
            stage_id: self.cfg.stage_id.clone(),
            routed_nets: self.summary.routed_nets,
            unrouted_nets: self.summary.unrouted_nets,
            drc_violations: self.summary.drc_violations,
        });
        self.phase = Phase::Done;
    }

    fn new_id(&mut self) -> ItemId {
        self.next_id += 1;
        fnv1a64(&format!("pcb-router:{}:{}", self.cfg.stage_id, self.next_id))
    }

}

fn cell_f32(adapter: &BoardToRouterAdapter, c: Cell) -> [f32; 2] {
    let p = adapter.mm_of(c.0, c.1);
    [p[0] as f32, p[1] as f32]
}
