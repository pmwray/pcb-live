//! A routing run as a resumable state machine.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};

use grid_router::live::{Cell, LiveSearch, LiveStep, SearchParams};
use grid_router::GridRouter;
use pcb_core::ids::fnv1a64;
use pcb_core::{
    compute_ratsnest, is_power_net_name, BoardEvent, BoardSnapshot, ItemId, LayerId, NetId, Severity,
    TrackSegment, Via,
};
use serde::Serialize;

use crate::adapter::BoardToRouterAdapter;
use crate::config::{NetSizes, RouteConfig};
use crate::drc;
use crate::prune::{prune, NetCopper};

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
                    && match &cfg.nets {
                        Some(list) => list.contains(&id),
                        None => {
                            !(cfg.skip_power_nets && is_power_net_name(name))
                                && ratsnest.get(&id).is_some_and(|w| !w.is_empty())
                        }
                    }
            })
            .map(|(id, _)| *id)
            .collect();

        let mut work = board.clone();
        let mut ripped = Vec::new();
        let mut removed = (Vec::new(), Vec::new());
        if cfg.keep_valid_copper {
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
            let markers = drc::check_board(&work, &cfg);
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
                            if chosen.contains(nx) && !chosen.contains(ny) && *unlocked && routable(*ny) && power_ok {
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

        // One obstacle map per distinct set of sizes in use (SPEC 11.6).
        let mut sizes: Vec<NetSizes> = Vec::new();
        let mut net_class = BTreeMap::new();
        for (_, net) in &nets {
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
            match self.queue.pop_front() {
                Some(net) => self.start_net(net),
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
                self.commit_path(&path, obs);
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
        if !targets.is_empty() {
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
        self.job = Some(NetJob { net, name, map, connected, pending: targets, search: None, failed: false });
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
        self.summary.drc_violations = markers.len();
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
