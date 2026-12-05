//! A routing run as a resumable state machine.

use std::collections::{BTreeSet, HashSet, VecDeque};

use grid_router::live::{Cell, LiveSearch, LiveStep, SearchParams};
use grid_router::GridRouter;
use pcb_core::ids::fnv1a64;
use pcb_core::{
    compute_ratsnest, is_power_net_name, BoardEvent, BoardSnapshot, ItemId, LayerId, NetId, Severity,
    TrackSegment, Via,
};
use serde::Serialize;

use crate::adapter::BoardToRouterAdapter;
use crate::config::RouteConfig;
use crate::drc;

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
    adapter: BoardToRouterAdapter,
    router: GridRouter,
    queue: VecDeque<NetId>,
    ripped: Vec<NetId>,
    job: Option<NetJob>,
    phase: Phase,
    summary: RouteSummary,
    created: BTreeSet<ItemId>,
    next_id: u64,
    wave_cells: Vec<[f32; 2]>,
    since_wave: usize,
}

impl RouteSession {
    /// Prepare a run on `board`. Nets with partial copper are ripped up
    /// (`NetRippedUp`) and routed from scratch.
    pub fn new(board: &BoardSnapshot, cfg: RouteConfig) -> Self {
        let ratsnest = compute_ratsnest(board);
        let mut pads_per_net = std::collections::BTreeMap::<NetId, usize>::new();
        for p in board.footprints.values().flat_map(|f| &f.pads) {
            *pads_per_net.entry(p.net_id).or_default() += 1;
        }
        let mut nets: Vec<(f64, NetId)> = board
            .nets
            .iter()
            .filter(|(id, name)| {
                let id = **id;
                if id == 0 || pads_per_net.get(&id).copied().unwrap_or(0) < 2 {
                    return false;
                }
                match &cfg.nets {
                    Some(list) => list.contains(&id),
                    None => {
                        !(cfg.skip_power_nets && is_power_net_name(name))
                            && ratsnest.get(&id).is_some_and(|w| !w.is_empty())
                    }
                }
            })
            .map(|(id, _)| {
                let len = ratsnest
                    .get(id)
                    .map(|w| w.iter().map(|a| pcb_core::geometry::dist(a.from, a.to)).sum())
                    .unwrap_or(0.0);
                (len, *id)
            })
            .collect();
        // Shortest nets first: they have the fewest ways round anything.
        nets.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));

        let mut work = board.clone();
        let mut ripped = Vec::new();
        for (_, net) in &nets {
            let had = work.segments.values().any(|s| s.net_id == *net) || work.vias.values().any(|v| v.net_id == *net);
            if had {
                work.segments.retain(|_, s| s.net_id != *net);
                work.vias.retain(|_, v| v.net_id != *net);
                ripped.push(*net);
            }
        }
        let adapter = BoardToRouterAdapter::new(&work, &cfg);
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
            adapter,
            router,
            ripped,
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
                        "layers": self.adapter.layers.layers.iter().filter_map(|l| l.kicad_name()).collect::<Vec<_>>(),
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
                self.wave_cells.push(cell_f32(&self.adapter, cell));
                self.since_wave += 1;
                if interval > 0 && self.since_wave >= interval {
                    let net_id = job.net;
                    let path = job.search.as_mut().unwrap().path_to(cell);
                    let event = BoardEvent::SearchWavefront {
                        net_id,
                        layer: self.adapter.layers.layer(cell.2),
                        explored_cells: std::mem::take(&mut self.wave_cells),
                            active_path: path.iter().map(|c| cell_f32(&self.adapter, *c)).collect(),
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
                        layer: self.adapter.layers.layer(last.2),
                        explored_cells: std::mem::take(&mut self.wave_cells),
                        active_path: path.iter().map(|c| cell_f32(&self.adapter, *c)).collect(),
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
        let mut map = self.adapter.map_for_net(net);
        let pads: Vec<pcb_core::Pad> = self
            .board
            .footprints
            .values()
            .flat_map(|f| f.pads.iter())
            .filter(|p| p.net_id == net)
            .cloned()
            .collect();
        let mut targets: Vec<PadTarget> = Vec::new();
        for p in &pads {
            let cells = self.adapter.pad_cells(p, &map);
            if cells.is_empty() {
                continue;
            }
            // The pad centre may sit in a neighbour's clearance halo on a
            // coarse grid; let the search start or end there anyway.
            let (cx, cy) = self.adapter.cell_of(p.position);
            for c in cells.iter().filter(|c| (c.0, c.1) == (cx, cy)) {
                map.add_source_target_cell(c.0, c.1, c.2 as usize);
            }
            targets.push(PadTarget {
                label: format!("{}.{}", p.footprint_ref, p.pad_number),
                position: p.position,
                cells,
            });
        }
        let name = self.board.net_name(net).unwrap_or_default().to_string();
        let mut connected = HashSet::new();
        if !targets.is_empty() {
            // Start from the pad nearest the others' centre.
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
        let (tracks, vias) = self.adapter.path_geometry(path);
        let net = self.job.as_ref().unwrap().net;
        for (start, end, layer) in tracks {
            let seg = TrackSegment {
                id: self.new_id(),
                kicad_uuid: None,
                net_id: net,
                layer,
                start,
                end,
                width_mm: self.cfg.trace_width_mm,
            };
            self.adapter.add_segment(&seg);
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
                diameter_mm: self.cfg.via_diameter_mm,
                drill_mm: self.cfg.via_drill_mm,
                start_layer: LayerId::FCu,
                end_layer: LayerId::BCu,
            };
            self.adapter.add_via(&via);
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
        self.summary.drc_violations =
            drc::clearance_violations(&self.board, self.cfg.clearance_mm, Some(&self.created)).len();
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
