//! Board operations shared by the WebSocket commands and the MCP tools.
//! Every change goes through the hub as a `BoardEvent`.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use pcb_core::{
    compute_ratsnest, is_power_net_name, BoardEvent, BoardSnapshot, BridgeCommand, Connection, DemoBoardGenerator,
    EventSource, LayerId, NetClass, NetId, Pad, RouteOptions, RouterStatus, Severity,
};
use pcb_core::zonefill::{self, FillConfig};
use pcb_core::placement::{check_placement, overlapping_pairs, PlacementIssue, ScoreIndex};
use pcb_router::{RouteConfig, RouteSession, RouteSummary, RouterControl};
use serde::Serialize;
use serde_json::{json, Value};

use crate::hub::Hub;

/// Router settings used when a request does not give its own.
#[derive(Debug, Clone)]
pub struct RouteDefaults {
    pub trace_width_mm: f64,
    pub clearance_mm: f64,
    pub via_diameter_mm: f64,
    pub via_drill_mm: f64,
    pub via_cost: i32,
    /// Layers kept free of signals (planes).
    pub excluded_layers: Vec<LayerId>,
    /// Let `RerouteNets` and `auto_reroute` route power-named nets too.
    pub route_power_nets: bool,
    pub wavefront_interval: usize,
    /// Per-net sizes when a request has none (SPEC 11.6).
    pub net_classes: Vec<NetClass>,
    /// Companion and decoupling-check distances (SPEC 13).
    pub decoupling: pcb_core::placement::DecouplingConfig,
}

impl Default for RouteDefaults {
    fn default() -> Self {
        let c = RouteConfig::default();
        Self {
            trace_width_mm: c.trace_width_mm,
            clearance_mm: c.clearance_mm,
            via_diameter_mm: c.via_diameter_mm,
            via_drill_mm: c.via_drill_mm,
            via_cost: c.via_cost,
            excluded_layers: vec![LayerId::In1Cu],
            route_power_nets: false,
            wavefront_interval: 250,
            net_classes: NetClass::defaults(),
            decoupling: Default::default(),
        }
    }
}

/// One routing request.
#[derive(Debug, Clone, Default)]
pub struct StageRequest {
    pub stage_id: Option<String>,
    pub label: Option<String>,
    /// Net names; empty routes every net that still has airwires.
    pub nets: Vec<String>,
    pub trace_width_mm: Option<f64>,
    pub clearance_mm: Option<f64>,
    pub via_diameter_mm: Option<f64>,
    pub via_drill_mm: Option<f64>,
    pub via_cost: Option<i32>,
    pub excluded_layers: Option<Vec<LayerId>>,
    /// With no explicit nets, include power nets.
    pub route_power_nets: Option<bool>,
    pub emit_wavefront: bool,
    /// Wavefront interval when `emit_wavefront` (default: the bridge's).
    pub wavefront_interval: Option<usize>,
    /// Start paused if the router is paused (`SetRouterPaused`). Routes
    /// from the WebSocket do; MCP tool calls do not, so a viewer left
    /// paused cannot hang Claude Code (a pause mid-run still applies).
    pub start_paused: bool,
    pub net_classes: Option<Vec<NetClass>>,
    /// Keep each net's copper that is still good (SPEC 11.8).
    pub keep_valid_copper: Option<bool>,
    /// Route only this airwire (SPEC 12.1); `nets` is then ignored.
    pub connection: Option<Connection>,
    /// Pads of moved parts at their old places: clear their plane nets'
    /// copper left there and fan the moved pads out to their planes. With
    /// these, empty `nets` routes no other net.
    pub vacated_pads: Vec<Pad>,
}

impl StageRequest {
    /// A WebSocket route request with the client's settings.
    pub fn from_options(nets: Vec<String>, o: RouteOptions) -> Self {
        Self {
            label: Some("Reroute".into()),
            nets,
            trace_width_mm: o.trace_width_mm,
            clearance_mm: o.clearance_mm,
            via_diameter_mm: o.via_diameter_mm,
            via_drill_mm: o.via_drill_mm,
            via_cost: o.via_cost.map(|c| c.round() as i32),
            excluded_layers: o.excluded_layers,
            route_power_nets: o.route_power_nets,
            emit_wavefront: o.wavefront_interval != Some(0),
            wavefront_interval: o.wavefront_interval,
            start_paused: true,
            net_classes: o.net_classes,
            keep_valid_copper: o.keep_valid_copper,
            vacated_pads: o.vacated_pads.unwrap_or_default(),
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct StageResult {
    pub stage_id: String,
    pub routed_nets: usize,
    pub unrouted_nets: usize,
    pub drc_violations: usize,
    pub segments: usize,
    pub vias: usize,
    pub iterations: u64,
    pub failed_nets: Vec<String>,
    pub completed_seq: u64,
}

pub struct Engine {
    pub hub: Arc<Hub>,
    pub defaults: RouteDefaults,
    /// One routing run at a time; later requests queue behind it.
    route_lock: tokio::sync::Mutex<()>,
    runs: AtomicU64,
    /// Pause requested by a client; applies to the running route and to
    /// routes started from the WebSocket.
    paused: AtomicBool,
    wavefront_interval: AtomicUsize,
    /// Control of the running route, if any.
    current: Mutex<Option<(RouterControl, String)>>,
}

pub type EngineResult<T> = Result<T, String>;

impl Engine {
    pub fn new(hub: Arc<Hub>, defaults: RouteDefaults) -> Self {
        let wavefront_interval = AtomicUsize::new(defaults.wavefront_interval);
        Self {
            hub,
            defaults,
            route_lock: tokio::sync::Mutex::new(()),
            runs: AtomicU64::new(0),
            paused: AtomicBool::new(false),
            wavefront_interval,
            current: Mutex::new(None),
        }
    }

    fn current(&self) -> std::sync::MutexGuard<'_, Option<(RouterControl, String)>> {
        self.current.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Broadcast the router state: the running route's real pause state,
    /// or the requested one when idle.
    fn report_state(&self) {
        let status = match &*self.current() {
            Some((c, stage)) => RouterStatus { running: true, paused: c.is_paused(), stage_id: Some(stage.clone()) },
            None => RouterStatus { running: false, paused: self.paused.load(Ordering::SeqCst), stage_id: None },
        };
        self.hub.set_router_status(status);
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
        if let Some((c, _)) = &*self.current() {
            c.set_paused(paused);
        }
        self.report_state();
    }

    /// Step commands and cancel act on the running route only.
    fn with_running(&self, f: impl FnOnce(&RouterControl)) -> EngineResult<()> {
        match &*self.current() {
            Some((c, _)) => {
                f(c);
                Ok(())
            }
            None => Err("no route is running".into()),
        }
    }

    /// Parse a `.kicad_pcb` (off the async threads) and publish it.
    pub async fn load_board(&self, path: &str, source: EventSource) -> EngineResult<Value> {
        let p = path.to_string();
        let board = tokio::task::spawn_blocking(move || pcb_core::kicad::parse_kicad_pcb_file(Path::new(&p)))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("cannot load {path}: {e}"))?;
        Ok(self.publish_board(board, source))
    }

    pub fn load_demo(&self, source: EventSource) -> Value {
        self.publish_board(DemoBoardGenerator::new().board(), source)
    }

    fn publish_board(&self, board: BoardSnapshot, source: EventSource) -> Value {
        let summary = board_dimensions(&board);
        let env = self.hub.publish(source, BoardEvent::BoardLoaded(board));
        let mut v = summary;
        v["seq"] = json!(env.seq);
        v
    }

    fn net_ids(&self, board: &BoardSnapshot, names: &[String]) -> EngineResult<Vec<NetId>> {
        let mut ids = Vec::new();
        let mut unknown = Vec::new();
        for n in names {
            match board.net_id(n) {
                Some(id) => ids.push(id),
                None => unknown.push(n.as_str()),
            }
        }
        if unknown.is_empty() {
            Ok(ids)
        } else {
            Err(format!("unknown nets: {}", unknown.join(", ")))
        }
    }

    /// Route a stage, streaming its events through the hub; returns when
    /// the stage completes.
    pub async fn run_stage(&self, req: StageRequest, source: EventSource) -> EngineResult<StageResult> {
        let _guard = self.route_lock.lock().await;
        let board = self.hub.head_board();
        if board.footprints.is_empty() {
            return Err("no board loaded".into());
        }
        if let Some(c) = &req.connection {
            self.net_ids(&board, std::slice::from_ref(&c.net_name))?;
        }
        let nets = if req.connection.is_some() || (req.nets.is_empty() && req.vacated_pads.is_empty()) {
            None
        } else {
            Some(self.net_ids(&board, &req.nets)?)
        };
        // A move: refill the pours first (KiCad refills its own).
        let refill_zones_first = !req.vacated_pads.is_empty() && !self.board_from_kicad();
        let run = self.runs.fetch_add(1, Ordering::Relaxed) + 1;
        let d = &self.defaults;
        let stage_id = req.stage_id.unwrap_or_else(|| format!("bridge-route-{run}"));
        let cfg = RouteConfig {
            stage_id: stage_id.clone(),
            label: req.label.unwrap_or_else(|| "pcb-bridge route".into()),
            trace_width_mm: req.trace_width_mm.unwrap_or(d.trace_width_mm),
            clearance_mm: req.clearance_mm.unwrap_or(d.clearance_mm),
            via_diameter_mm: req.via_diameter_mm.unwrap_or(d.via_diameter_mm),
            via_drill_mm: req.via_drill_mm.unwrap_or(d.via_drill_mm),
            via_cost: req.via_cost.unwrap_or(d.via_cost),
            excluded_layers: req.excluded_layers.unwrap_or_else(|| d.excluded_layers.clone()),
            skip_power_nets: !req.route_power_nets.unwrap_or(d.route_power_nets),
            nets,
            net_classes: req.net_classes.unwrap_or_else(|| d.net_classes.clone()),
            keep_valid_copper: req.keep_valid_copper.unwrap_or(false),
            connection: req.connection,
            vacated_pads: req.vacated_pads,
            refill_zones_first,
            decoupling: d.decoupling,
            ..RouteConfig::default()
        };
        let fill_cfg = self.fill_config(&cfg);
        let control = RouterControl::new();
        let interval = req.wavefront_interval.unwrap_or_else(|| self.wavefront_interval.load(Ordering::SeqCst));
        control.set_wavefront_interval(if req.emit_wavefront { interval.max(1) } else { 0 });
        control.set_paused(req.start_paused && self.paused.load(Ordering::SeqCst));
        *self.current() = Some((control.clone(), stage_id.clone()));
        self.report_state();
        let hub = self.hub.clone();
        let run = tokio::task::spawn_blocking(move || {
            let mut session = RouteSession::new(&board, cfg);
            let mut completed_seq = 0;
            let mut obs = |e: BoardEvent| {
                let done = matches!(e, BoardEvent::StageCompleted { .. });
                let env = hub.publish(source, e);
                if done {
                    completed_seq = env.seq;
                }
            };
            let summary: RouteSummary = pcb_router::run(&mut session, &control, &mut obs);
            (summary, completed_seq)
        })
        .await;
        *self.current() = None;
        self.report_state();
        let (summary, completed_seq) = run.map_err(|e| format!("router thread failed: {e}"))?;
        // SPEC 12.6: the pours follow the new copper, unless KiCad owns
        // them.
        if !self.board_from_kicad() {
            self.refill_with(fill_cfg, source).await?;
        }
        Ok(StageResult {
            stage_id,
            routed_nets: summary.routed_nets,
            unrouted_nets: summary.unrouted_nets,
            drc_violations: summary.drc_violations,
            segments: summary.segments,
            vias: summary.vias,
            iterations: summary.iterations,
            failed_nets: summary.failed,
            completed_seq,
        })
    }

    /// Reroute named nets (all unfinished ones when `req.nets` is empty),
    /// leaving power nets to their planes unless asked otherwise.
    pub async fn reroute(&self, mut req: StageRequest, source: EventSource) -> EngineResult<StageResult> {
        if !req.nets.is_empty() {
            let power = req.route_power_nets.unwrap_or(self.defaults.route_power_nets);
            req.nets.retain(|n| power || !is_power_net_name(n));
            if req.nets.is_empty() && req.vacated_pads.is_empty() {
                return Err("nothing to reroute (only power nets given)".into());
            }
        }
        self.run_stage(req, source).await
    }

    /// Whether the head board was loaded by the KiCad sync daemon, which
    /// refills zones in KiCad itself.
    fn board_from_kicad(&self) -> bool {
        self.hub.with_history(|h| {
            h.events
                .iter()
                .rev()
                .find(|e| matches!(e.event, BoardEvent::BoardLoaded(_)))
                .is_some_and(|e| e.source == EventSource::KiCad10Ipc)
        })
    }

    fn fill_config(&self, cfg: &RouteConfig) -> FillConfig {
        let board = self.hub.head_board();
        FillConfig {
            clearance_mm: cfg.clearance_mm,
            edge_clearance_mm: cfg.edge_clearance_mm,
            net_clearance: cfg.net_clearances(&board),
            ..FillConfig::default()
        }
    }

    /// Refill the head board's copper zones (SPEC 12.6) and publish
    /// `ZonesRefilled`; returns the number of zones refilled (0: the
    /// board has none, and nothing is published).
    pub async fn refill_zones(&self, options: RouteOptions, source: EventSource) -> EngineResult<usize> {
        if self.board_from_kicad() {
            return Err("this board comes from KiCad, which refills its own zones".into());
        }
        let _guard = self.route_lock.lock().await;
        let cfg = self.fill_config(&self.drc_config(&options));
        self.refill_with(cfg, source).await
    }

    async fn refill_with(&self, cfg: FillConfig, source: EventSource) -> EngineResult<usize> {
        let board = self.hub.head_board();
        if !board.zones.values().any(|z| z.keepout.is_none() && z.net_id != 0) {
            return Ok(0);
        }
        let zones = tokio::task::spawn_blocking(move || zonefill::refill(&board, &cfg))
            .await
            .map_err(|e| format!("zone fill thread failed: {e}"))?;
        let n = zones.len();
        self.hub.publish(source, BoardEvent::ZonesRefilled { zones });
        Ok(n)
    }

    pub fn rip_up(&self, names: &[String], source: EventSource) -> EngineResult<Vec<String>> {
        let board = self.hub.head_board();
        let ids = self.net_ids(&board, names)?;
        for (id, name) in ids.into_iter().zip(names) {
            self.hub.publish(source, BoardEvent::NetRippedUp { net_id: id, net_name: name.clone() });
        }
        Ok(names.to_vec())
    }

    /// Move a footprint and, with `move_companions`, its companions and
    /// group members by the same rigid transform (SPEC 13.2).
    pub fn move_footprint(
        &self,
        reference: &str,
        x_mm: f64,
        y_mm: f64,
        rotation_deg: f64,
        move_companions: bool,
        source: EventSource,
    ) -> EngineResult<MoveResult> {
        use pcb_core::placement::{companions, follow_pose, followers, PartPose};
        let board = self.hub.head_board();
        let fp = board.footprints.get(reference).ok_or_else(|| format!("no footprint {reference}"))?;
        let from = PartPose::of(fp);
        let to = PartPose { position: [x_mm, y_mm], rotation_deg, layer: fp.layer };
        let mut moves = vec![(fp, to)];
        let mut stayed = Vec::new();
        if move_companions {
            let map = companions(&board, &self.defaults.decoupling);
            let refs = std::collections::BTreeSet::from([reference.to_string()]);
            for r in followers(&board, &map, &refs) {
                let Some(f) = board.footprints.get(&r) else { continue };
                if f.locked {
                    stayed.push(r);
                } else {
                    moves.push((f, follow_pose(from, to, PartPose::of(f))));
                }
            }
        }
        let mut nets: Vec<String> = moves
            .iter()
            .flat_map(|(f, _)| &f.pads)
            .filter_map(|p| board.net_name(p.net_id))
            .filter(|n| !n.is_empty())
            .map(str::to_string)
            .collect();
        nets.sort();
        nets.dedup();
        let mut vacated_pads = Vec::new();
        let mut moved = Vec::new();
        for (f, p) in &moves {
            self.hub.publish(
                source,
                BoardEvent::FootprintMoved {
                    reference: f.reference.clone(),
                    x_mm: p.position[0],
                    y_mm: p.position[1],
                    rotation_deg: p.rotation_deg,
                    layer: p.layer,
                },
            );
            vacated_pads.extend(f.pads.iter().cloned());
            moved.push(f.reference.clone());
        }
        Ok(MoveResult { nets, vacated_pads, moved, stayed })
    }

    pub fn annotate(&self, id: &str, x_mm: f64, y_mm: f64, text: &str, severity: Severity, source: EventSource) -> u64 {
        self.hub
            .publish(
                source,
                BoardEvent::AnnotationAdded { id: id.into(), x_mm, y_mm, text: text.into(), severity },
            )
            .seq
    }

    /// Run a `BridgeCommand` from a WebSocket client.
    pub async fn command(&self, cmd: BridgeCommand, source: EventSource) -> EngineResult<()> {
        match cmd {
            BridgeCommand::RerouteNets { net_names, options } => self
                .reroute(StageRequest::from_options(net_names, options.unwrap_or_default()), source)
                .await
                .map(|_| ()),
            BridgeCommand::RipUpNets { net_names } => self.rip_up(&net_names, source).map(|_| ()),
            BridgeCommand::RouteConnection { net_name, from, to, options } => {
                let mut req = StageRequest::from_options(Vec::new(), options.unwrap_or_default());
                req.label = Some(format!("Route connection {net_name}"));
                req.connection = Some(Connection { net_name, from, to });
                self.run_stage(req, source).await.map(|_| ())
            }
            BridgeCommand::RefillZones { options } => self.refill_zones(options.unwrap_or_default(), source).await.map(|_| ()),
            BridgeCommand::LoadDemoBoard => {
                self.load_demo(source);
                Ok(())
            }
            BridgeCommand::SetRouterPaused { paused } => {
                self.set_paused(paused);
                Ok(())
            }
            BridgeCommand::StepNet => self.with_running(RouterControl::step_net),
            BridgeCommand::StepWavefront => self.with_running(RouterControl::step_wavefront),
            BridgeCommand::CancelRoute => self.with_running(RouterControl::cancel),
            BridgeCommand::RunDrc { options } => {
                self.run_drc(options.unwrap_or_default(), source);
                Ok(())
            }
            BridgeCommand::SetWavefrontInterval { interval } => {
                self.wavefront_interval.store(interval, Ordering::SeqCst);
                if let Some((c, _)) = &*self.current() {
                    c.set_wavefront_interval(interval);
                }
                Ok(())
            }
        }
    }

    /// Routed/unrouted nets, copper totals and where the open nets are
    /// (`pcb_get_board_summary`), plus placement suggestions, the placement
    /// score and overlapping parts (SPEC 11.10).
    pub fn summary(&self) -> Value {
        let (board, suggestions, drc) = self.hub.with_history(|h| {
            let s = h.head();
            (s.board.clone(), s.meta.suggestions.clone(), s.meta.drc.as_ref().map(|(_, m)| m.clone()))
        });
        let mut v = board_summary(&board, self.hub.latest_seq());
        let score = ScoreIndex::build(&board).score;
        v["placement_score"] = json!({ "wire_mm": (score.wire_mm * 1000.0).round() / 1000.0, "crossings": score.crossings });
        v["overlaps"] = json!(overlapping_pairs(&board));
        v["suggestions"] = json!(suggestions.values().collect::<Vec<_>>());
        // Violations, and the decoupling warnings apart (SPEC 13.3).
        v["drc_markers"] = json!(drc.as_ref().map(|m| pcb_router::drc::violations(m)));
        v["drc_warnings"] = json!(drc.as_ref().map(|m| m.len() - pcb_router::drc::violations(m)));
        let cfg = &self.defaults.decoupling;
        v["decoupling"] = json!(pcb_core::placement::decoupling_report(&board, cfg)
            .iter()
            .map(|i| json!({ "issue": i, "text": i.describe(&board) }))
            .collect::<Vec<_>>());
        v["companions"] = json!(pcb_core::placement::companions(&board, cfg).of_owner);
        v
    }

    /// The route config for a DRC or route with these options.
    fn drc_config(&self, o: &RouteOptions) -> RouteConfig {
        let d = &self.defaults;
        RouteConfig {
            clearance_mm: o.clearance_mm.unwrap_or(d.clearance_mm),
            net_classes: o.net_classes.clone().unwrap_or_else(|| d.net_classes.clone()),
            decoupling: pcb_core::placement::DecouplingConfig {
                decap_max_mm: o.decap_max_mm.unwrap_or(d.decoupling.decap_max_mm),
                ..d.decoupling
            },
            ..RouteConfig::default()
        }
    }

    /// Check the head board and publish `DrcReported` (SPEC 11.9).
    pub fn run_drc(&self, options: RouteOptions, source: EventSource) -> usize {
        let board = self.hub.head_board();
        let markers = pcb_router::drc::check_board(&board, &self.drc_config(&options));
        let n = pcb_router::drc::violations(&markers);
        self.hub.publish(source, BoardEvent::DrcReported { stage_id: None, markers });
        n
    }

    /// Publish a placement suggestion; returns its issues and the score
    /// change it would make.
    #[allow(clippy::too_many_arguments)]
    pub fn suggest_placement(
        &self,
        id: &str,
        reference: &str,
        x_mm: f64,
        y_mm: f64,
        rotation_deg: f64,
        layer: Option<LayerId>,
        reason: &str,
        source: EventSource,
    ) -> EngineResult<Value> {
        let board = self.hub.head_board();
        let fp = board.footprints.get(reference).ok_or_else(|| format!("no footprint {reference}"))?;
        let layer = layer.unwrap_or(fp.layer);
        let mut moved = fp.clone();
        let side = |l: LayerId| l == LayerId::FCu || l == LayerId::BCu;
        if side(moved.layer) && side(layer) && moved.layer != layer {
            moved.mirror_pads_to_other_side();
        }
        moved.position = [x_mm, y_mm];
        moved.rotation_deg = rotation_deg;
        moved.layer = layer;
        moved.recompute_pads();
        let issues = check_placement(&board, &moved, &Default::default());
        let ix = ScoreIndex::build(&board);
        let after = ix.with_moved(&board, std::slice::from_ref(&moved));
        self.hub.publish(
            source,
            BoardEvent::PlacementSuggested {
                id: id.into(),
                reference: reference.into(),
                x_mm,
                y_mm,
                rotation_deg,
                layer,
                reason: reason.into(),
            },
        );
        Ok(json!({
            "id": id,
            "issues": PlacementIssue::describe(&issues),
            "wire_mm_change": ((after.wire_mm - ix.score.wire_mm) * 1000.0).round() / 1000.0,
            "crossings_change": after.crossings as i64 - ix.score.crossings as i64,
        }))
    }
}

fn board_dimensions(board: &BoardSnapshot) -> Value {
    let (w, h, bbox) = match board.bounds() {
        Some((a, b)) => (b[0] - a[0], b[1] - a[1], json!([a[0], a[1], b[0], b[1]])),
        None => (0.0, 0.0, Value::Null),
    };
    json!({
        "board_name": board.board_name,
        "footprints": board.footprints.len(),
        "nets": board.nets.keys().filter(|id| **id != 0).count(),
        "segments": board.segments.len(),
        "vias": board.vias.len(),
        "width_mm": w,
        "height_mm": h,
        "bbox_mm": bbox,
    })
}

/// What `move_footprint` did.
#[derive(Debug, Clone, PartialEq)]
pub struct MoveResult {
    /// The non-empty nets on the moved parts' pads.
    pub nets: Vec<String>,
    /// The moved parts' pads where they were, for the reroute.
    pub vacated_pads: Vec<Pad>,
    /// The parts moved: the part, then its companions and group members.
    pub moved: Vec<String>,
    /// Locked companions left where they were.
    pub stayed: Vec<String>,
}

pub fn board_summary(board: &BoardSnapshot, seq: u64) -> Value {
    let ratsnest = compute_ratsnest(board);
    let mut pads_per_net = std::collections::BTreeMap::<NetId, usize>::new();
    for p in board.pads() {
        *pads_per_net.entry(p.net_id).or_default() += 1;
    }
    let mut routed = Vec::new();
    let mut unrouted = Vec::new();
    let mut unrouted_power = Vec::new();
    let mut clusters = Vec::new();
    for (id, name) in &board.nets {
        if *id == 0 || pads_per_net.get(id).copied().unwrap_or(0) < 2 {
            continue;
        }
        match ratsnest.get(id).filter(|w| !w.is_empty()) {
            None => routed.push(name.clone()),
            Some(wires) => {
                if is_power_net_name(name) {
                    unrouted_power.push(name.clone());
                } else {
                    unrouted.push(name.clone());
                }
                let mut lo = [f64::INFINITY; 2];
                let mut hi = [f64::NEG_INFINITY; 2];
                for w in wires {
                    for p in [w.from, w.to] {
                        lo = [lo[0].min(p[0]), lo[1].min(p[1])];
                        hi = [hi[0].max(p[0]), hi[1].max(p[1])];
                    }
                }
                clusters.push(json!({
                    "net": name,
                    "airwires": wires.len(),
                    "bbox_mm": [lo[0], lo[1], hi[0], hi[1]],
                }));
            }
        }
    }
    let track_length: f64 = board
        .segments
        .values()
        .map(|s| pcb_core::geometry::dist(s.start, s.end))
        .sum();
    let mut v = board_dimensions(board);
    v["seq"] = json!(seq);
    v["routed_nets"] = json!(routed);
    v["unrouted_nets"] = json!(unrouted);
    v["unrouted_power_nets"] = json!(unrouted_power);
    v["total_track_length_mm"] = json!((track_length * 1000.0).round() / 1000.0);
    v["via_count"] = json!(board.vias.len());
    v["unrouted_clusters"] = json!(clusters);
    v
}
