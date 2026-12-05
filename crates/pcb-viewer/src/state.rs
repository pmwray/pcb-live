//! Viewer state shared by the dock panels. Board geometry lives only in
//! `BoardHistory`; everything here is presentation or a way to publish
//! events.

use std::collections::{BTreeMap, BTreeSet};

use pcb_core::{
    BoardEvent, BoardHistory, BridgeCommand, EventSource, Footprint, ItemId, LayerId, NetId, SpatialItem,
    RouteOptions, RouterStatus, WsClientMessage, WsServerMessage, COPPER_LAYERS,
};
use serde::{Deserialize, Serialize};

use crate::source::{DemoPlayer, LinkEvent, LinkStatus, WsLink};

/// Board-to-screen mapping: screen = canvas centre + (board − center) × zoom.
#[derive(Clone, Copy, Debug)]
pub struct Camera {
    pub center: [f64; 2],
    /// Screen points per millimetre.
    pub zoom: f32,
    /// Fit to the board on the next frame.
    pub fit_pending: bool,
}

impl Default for Camera {
    fn default() -> Self {
        Self {
            center: [0.0, 0.0],
            zoom: 10.0,
            fit_pending: true,
        }
    }
}

/// Parameters for the embedded router (KiCadRoutingTools' rust_router).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RouterParams {
    pub trace_width_mm: f64,
    pub clearance_mm: f64,
    pub via_diameter_mm: f64,
    pub via_drill_mm: f64,
    pub via_cost: f64,
    /// Emit a `SearchWavefront` every N iterations (0 = off).
    pub wavefront_interval: usize,
    /// Also route GND, +3V3 and other power-named nets (normally planes).
    pub route_power_nets: bool,
    /// Copper layers the router must not use, by KiCad name (e.g. a plane
    /// layer kept free of signals). Defaults to `In1.Cu`; harmless on
    /// 2-layer boards.
    pub excluded_layers: Vec<String>,
}

impl RouterParams {
    /// These settings as a bridge route request.
    pub fn to_options(&self) -> RouteOptions {
        RouteOptions {
            trace_width_mm: Some(self.trace_width_mm),
            clearance_mm: Some(self.clearance_mm),
            via_diameter_mm: Some(self.via_diameter_mm),
            via_drill_mm: Some(self.via_drill_mm),
            via_cost: Some(self.via_cost),
            excluded_layers: Some(self.excluded_layers.iter().filter_map(|n| LayerId::from_kicad_name(n)).collect()),
            route_power_nets: Some(self.route_power_nets),
            wavefront_interval: Some(self.wavefront_interval),
        }
    }

    pub fn layer_allowed(&self, l: LayerId) -> bool {
        l.kicad_name().is_none_or(|n| !self.excluded_layers.iter().any(|e| e == n))
    }

    pub fn set_layer_allowed(&mut self, l: LayerId, allowed: bool) {
        let Some(name) = l.kicad_name() else { return };
        self.excluded_layers.retain(|e| e != name);
        if !allowed {
            self.excluded_layers.push(name.to_string());
            self.excluded_layers.sort();
        }
    }
}

impl Default for RouterParams {
    fn default() -> Self {
        Self {
            trace_width_mm: 0.2,
            clearance_mm: 0.127,
            via_diameter_mm: 0.6,
            via_drill_mm: 0.3,
            via_cost: 50.0,
            wavefront_interval: 250,
            route_power_nets: false,
            excluded_layers: vec!["In1.Cu".into()],
        }
    }
}

/// Per-layer display settings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LayerView {
    pub visible: BTreeMap<String, bool>,
    pub active: LayerId,
    pub show_ratsnest: bool,
    pub show_plane_ratsnest: bool,
    pub show_wavefront: bool,
    pub show_annotations: bool,
    pub show_grid: bool,
}

impl Default for LayerView {
    fn default() -> Self {
        Self {
            visible: BTreeMap::new(),
            active: LayerId::FCu,
            show_ratsnest: true,
            show_plane_ratsnest: false,
            show_wavefront: true,
            show_annotations: true,
            show_grid: true,
        }
    }
}

impl LayerView {
    pub fn is_visible(&self, l: LayerId) -> bool {
        l.kicad_name()
            .and_then(|n| self.visible.get(n))
            .copied()
            .unwrap_or_else(|| visible_by_default(l))
    }

    pub fn set_visible(&mut self, l: LayerId, v: bool) {
        if let Some(n) = l.kicad_name() {
            self.visible.insert(n.to_string(), v);
        }
    }
}

/// Courtyards start hidden: they crowd the view and mostly matter for
/// placement checks. Every other layer starts shown.
fn visible_by_default(l: LayerId) -> bool {
    !matches!(l.kicad_name(), Some("F.CrtYd" | "B.CrtYd"))
}

/// What the user clicked.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Selection {
    pub item: Option<SpatialItem>,
    pub net: Option<NetId>,
    pub footprint: Option<String>,
    pub annotation: Option<String>,
}

/// A footprint being dragged on the canvas. Nothing is published until the
/// drag ends, so the history only ever sees the final position.
#[derive(Clone, Debug, PartialEq)]
pub struct FootprintDrag {
    pub reference: String,
    /// Footprint origin minus the press point, so the part doesn't jump to
    /// the pointer.
    pub grab: [f64; 2],
    pub position: [f64; 2],
    pub rotation_deg: f64,
    pub layer: LayerId,
}

/// `fp` placed at a new position, rotation and side, pads recomputed: what
/// `FootprintMoved` would make of it (used for the drag preview).
pub fn placed(fp: &Footprint, position: [f64; 2], rotation_deg: f64, layer: LayerId) -> Footprint {
    let mut f = fp.clone();
    let side = |l: LayerId| l == LayerId::FCu || l == LayerId::BCu;
    if side(f.layer) && side(layer) && f.layer != layer {
        f.mirror_pads_to_other_side();
    }
    f.position = position;
    f.rotation_deg = rotation_deg;
    f.layer = layer;
    f.recompute_pads();
    f
}

/// Rotation in [0, 360).
fn norm_deg(d: f64) -> f64 {
    let r = d.rem_euclid(360.0);
    if (r - 360.0).abs() < 1e-9 { 0.0 } else { r }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffMode {
    Off,
    /// Highlight what changed since the start of the latest stage.
    LatestStage,
    /// Highlight what changed since the start of stage `i`.
    Stage(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceMode {
    Embedded,
    Remote,
}

/// Per-net figures for the nets list.
#[derive(Clone, Debug, Default)]
pub struct NetStats {
    pub routed_len_mm: f64,
    pub vias: usize,
    pub pads: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetStatus {
    Routed,
    Partial,
    Unrouted,
}

/// One line in the agent/event log that did not come from the history
/// (connection notices and errors).
#[derive(Clone, Debug)]
pub struct Notice {
    pub time: f64,
    pub text: String,
    pub error: bool,
}

/// What the embedded router has reported in the current run.
#[derive(Clone, Debug, Default)]
pub struct RouteStatus {
    pub running: bool,
    pub nets_total: Option<u64>,
    pub segments: usize,
    pub vias: usize,
    /// `(routed, unrouted, drc violations)` from `StageCompleted`.
    pub completed: Option<(usize, usize, usize)>,
}

/// The embedded router running on a worker thread (native only).
#[cfg(not(target_arch = "wasm32"))]
pub struct LiveRouter {
    pub handle: pcb_router::RouterHandle,
    /// The nets this run routes; `None`: every unfinished net.
    pub nets: Option<BTreeSet<NetId>>,
    /// Events the speed limit lets through, carried between frames.
    budget: f64,
}

pub struct ViewerState {
    pub history: BoardHistory,
    pub camera: Camera,
    pub layers: LayerView,
    pub selection: Selection,
    pub router: RouterParams,
    pub follow_live: bool,
    pub diff: DiffMode,
    pub grid_snap: bool,
    pub ws_url: String,
    pub mode: SourceMode,
    pub demo: DemoPlayer,
    /// Pause/step state shared with the embedded router.
    pub control: pcb_router::RouterControl,
    #[cfg(not(target_arch = "wasm32"))]
    pub live: Option<LiveRouter>,
    pub route_status: RouteStatus,
    /// The bridge's router, from its `RouterState` messages (remote mode).
    pub bridge_router: RouterStatus,
    /// Wavefront interval last sent to the bridge.
    sent_wavefront_interval: Option<usize>,
    /// For waking the UI from the router thread.
    pub egui_ctx: Option<egui::Context>,
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    route_runs: u64,
    pub link: Option<WsLink>,
    pub notices: Vec<Notice>,
    /// Remote `ReplayComplete` seq, once received.
    pub replay_complete: Option<u64>,
    /// When (in `ctx` seconds) the current wavefront overlay first showed.
    pub wavefront_seen: Option<(u64, f64)>,
    pub last_time: Option<f64>,
    stats_cache: Option<(u64, BTreeMap<NetId, NetStats>)>,
    /// Zone fills as drawable spans.
    pub zone_cache: crate::zones::ZoneCache,
    pub net_filter: String,
    /// Scroll the event log to the cursor on the next frame.
    pub log_scroll_to_cursor: bool,
    /// The footprint being dragged, if any.
    pub drag: Option<FootprintDrag>,
}

/// Persisted part of the viewer state.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Persisted {
    pub ws_url: Option<String>,
    pub layers: Option<LayerView>,
    pub router: Option<RouterParams>,
    pub grid_snap: Option<bool>,
}

pub const DEFAULT_WS_URL: &str = "ws://127.0.0.1:9420";

impl ViewerState {
    /// `ctx` lets the router thread wake the UI.
    pub fn new(p: Persisted, ctx: Option<egui::Context>) -> Self {
        let mut s = Self {
            history: BoardHistory::new(),
            camera: Camera::default(),
            layers: p.layers.unwrap_or_default(),
            selection: Selection::default(),
            router: p.router.unwrap_or_default(),
            follow_live: true,
            diff: DiffMode::Off,
            grid_snap: p.grid_snap.unwrap_or(true),
            ws_url: p.ws_url.unwrap_or_else(|| DEFAULT_WS_URL.to_string()),
            mode: SourceMode::Embedded,
            demo: DemoPlayer::new(),
            control: pcb_router::RouterControl::new(),
            #[cfg(not(target_arch = "wasm32"))]
            live: None,
            route_status: RouteStatus::default(),
            bridge_router: RouterStatus::default(),
            sent_wavefront_interval: None,
            egui_ctx: ctx,
            route_runs: 0,
            link: None,
            notices: Vec::new(),
            replay_complete: None,
            wavefront_seen: None,
            last_time: None,
            stats_cache: None,
            zone_cache: Default::default(),
            net_filter: String::new(),
            log_scroll_to_cursor: false,
            drag: None,
        };
        s.start_demo(0.0);
        s
    }

    pub fn persisted(&self) -> Persisted {
        Persisted {
            ws_url: Some(self.ws_url.clone()),
            layers: Some(self.layers.clone()),
            router: Some(self.router.clone()),
            grid_snap: Some(self.grid_snap),
        }
    }

    pub fn notice(&mut self, time: f64, text: impl Into<String>, error: bool) {
        self.notices.push(Notice {
            time,
            text: text.into(),
            error,
        });
        if self.notices.len() > 500 {
            self.notices.drain(..100);
        }
    }

    fn now_ms(time: f64) -> u64 {
        (time * 1000.0) as u64
    }

    /// Publish a locally originated event (embedded mode only).
    pub fn publish(&mut self, time: f64, source: EventSource, event: BoardEvent) {
        self.history.publish(source, event, Self::now_ms(time));
        self.after_append();
    }

    fn after_append(&mut self) {
        if self.follow_live {
            self.history.follow_live();
        }
    }

    /// Reset to the demo board and route it: natively with the embedded
    /// router, on the web with the scripted demo (no threads there).
    pub fn start_demo(&mut self, time: f64) {
        self.stop_router();
        self.link = None;
        self.mode = SourceMode::Embedded;
        self.history = BoardHistory::new();
        self.selection = Selection::default();
        self.diff = DiffMode::Off;
        self.follow_live = true;
        self.demo.rewind();
        self.camera.fit_pending = true;
        self.publish(time, EventSource::DemoGenerator, DemoPlayer::board_event());
        if cfg!(target_arch = "wasm32") {
            self.demo.playing = true;
        } else {
            self.demo.playing = false;
            self.start_route(time);
        }
    }

    pub fn connect(&mut self, ctx: &egui::Context, time: f64) {
        match WsLink::connect(&self.ws_url, ctx) {
            Ok(link) => {
                self.stop_router();
                self.link = Some(link);
                self.mode = SourceMode::Remote;
                self.demo.playing = false;
                self.replay_complete = None;
                self.bridge_router = RouterStatus::default();
                self.route_status = RouteStatus::default();
                self.notice(time, format!("Connecting to {}", self.ws_url), false);
            }
            Err(e) => self.notice(time, format!("Cannot connect to {}: {e}", self.ws_url), true),
        }
    }

    pub fn disconnect(&mut self, time: f64) {
        if self.link.take().is_some() {
            self.notice(time, "Disconnected", false);
        }
    }

    pub fn connection_label(&self) -> (&'static str, egui::Color32) {
        match (&self.mode, self.link.as_ref().map(|l| &l.status)) {
            (SourceMode::Embedded, _) => ("Embedded", egui::Color32::from_rgb(90, 140, 255)),
            (_, Some(LinkStatus::Connected)) => ("WS Connected", egui::Color32::from_rgb(60, 200, 100)),
            (_, Some(LinkStatus::Connecting)) => ("Connecting", egui::Color32::from_rgb(230, 180, 40)),
            _ => ("Disconnected", egui::Color32::from_rgb(220, 70, 70)),
        }
    }

    /// Pull new events from the demo player or the WebSocket.
    pub fn pump(&mut self, time: f64) {
        let dt = self.last_time.map_or(0.0, |t| (time - t).clamp(0.0, 0.5));
        self.last_time = Some(time);
        match self.mode {
            SourceMode::Embedded => {
                self.pump_router(time, dt);
                let due = self.demo.poll(dt);
                for e in due {
                    self.publish(time, EventSource::DemoGenerator, e);
                }
            }
            SourceMode::Remote => {
                let interval = self.router.wavefront_interval;
                if self.bridge_connected() && self.sent_wavefront_interval != Some(interval) {
                    self.sent_wavefront_interval = Some(interval);
                    self.bridge_command(BridgeCommand::SetWavefrontInterval { interval });
                }
                let events = self.link.as_mut().map(|l| l.poll()).unwrap_or_default();
                for ev in events {
                    match ev {
                        LinkEvent::Opened => {
                            self.sent_wavefront_interval = None;
                            // The hub replays from its latest BoardLoaded; start clean.
                            self.history = BoardHistory::new();
                            self.selection = Selection::default();
                            self.camera.fit_pending = true;
                            self.notice(time, "WebSocket connected", false);
                        }
                        LinkEvent::Message(WsServerMessage::Event(env)) => {
                            if matches!(env.event, BoardEvent::BoardLoaded(_)) {
                                self.camera.fit_pending = true;
                            }
                            if self.bridge_router.running {
                                self.note_router_event(&env.event);
                            }
                            if let Err(e) = self.history.append(env) {
                                self.notice(time, format!("Dropped event: {e}"), true);
                            } else {
                                self.after_append();
                            }
                        }
                        LinkEvent::Message(WsServerMessage::ReplayComplete { latest_seq }) => {
                            self.replay_complete = Some(latest_seq);
                            self.notice(time, format!("Replay complete at seq {latest_seq}"), false);
                        }
                        LinkEvent::Message(WsServerMessage::RouterState(status)) => {
                            if status.running && !self.bridge_router.running {
                                self.route_status = RouteStatus { running: true, ..Default::default() };
                            }
                            self.route_status.running = status.running;
                            self.bridge_router = status;
                        }
                        LinkEvent::Message(WsServerMessage::Error { message }) => {
                            self.notice(time, format!("Bridge error: {message}"), true);
                        }
                        LinkEvent::BadFrame(e) => self.notice(time, format!("Bad frame: {e}"), true),
                        LinkEvent::Closed(why) => self.notice(time, format!("WebSocket closed: {why}"), true),
                    }
                }
            }
        }
    }

    pub fn send(&mut self, msg: WsClientMessage) {
        if let Some(link) = &mut self.link {
            link.send(&msg);
        }
    }

    // ----- router controls -------------------------------------------------

    /// Route every unfinished net of the latest board.
    pub fn start_route(&mut self, time: f64) {
        match self.mode {
            SourceMode::Embedded => {
                #[cfg(not(target_arch = "wasm32"))]
                self.spawn_router(time, None);
                #[cfg(target_arch = "wasm32")]
                {
                    let _ = time;
                    if self.demo.finished() {
                        self.start_demo(time);
                    } else {
                        self.demo.playing = true;
                    }
                }
            }
            SourceMode::Remote => {
                let nets = self.unrouted_net_names();
                let options = Some(self.router.to_options());
                self.send(WsClientMessage::Command(BridgeCommand::RerouteNets { net_names: nets, options }));
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn spawn_router(&mut self, time: f64, nets: Option<BTreeSet<NetId>>) {
        self.stop_router();
        self.route_runs += 1;
        let board = self.history.head().board.clone();
        let p = &self.router;
        let cfg = pcb_router::RouteConfig {
            stage_id: format!("embedded-route-{}-{}", self.history.latest_seq(), self.route_runs),
            label: "Embedded router (rust_router)".into(),
            trace_width_mm: p.trace_width_mm,
            clearance_mm: p.clearance_mm,
            via_diameter_mm: p.via_diameter_mm,
            via_drill_mm: p.via_drill_mm,
            via_cost: p.via_cost.round() as i32,
            skip_power_nets: !p.route_power_nets,
            excluded_layers: p.excluded_layers.iter().filter_map(|n| LayerId::from_kicad_name(n)).collect(),
            nets: nets.as_ref().map(|n| n.iter().copied().collect()),
            ..Default::default()
        };
        self.control = pcb_router::RouterControl::new();
        self.control.set_wavefront_interval(p.wavefront_interval);
        let ctx = self.egui_ctx.clone();
        let handle = pcb_router::spawn_router(board, cfg, self.control.clone(), 16, move || {
            if let Some(c) = &ctx {
                c.request_repaint();
            }
        });
        self.route_status = RouteStatus { running: true, ..Default::default() };
        let what = match &nets {
            Some(n) => format!("Embedded router started on {} net(s)", n.len()),
            None => "Embedded router started".to_string(),
        };
        self.live = Some(LiveRouter { handle, nets, budget: 0.0 });
        self.notice(time, what, false);
    }

    /// Cancel a running embedded router (its queued events are dropped).
    pub fn stop_router(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(live) = self.live.take() {
            live.handle.control.cancel();
        }
        self.route_status.running = false;
    }

    /// Feed router events into the history at the speed-slider rate.
    fn pump_router(&mut self, time: f64, dt: f64) {
        #[cfg(target_arch = "wasm32")]
        let _ = (time, dt);
        #[cfg(not(target_arch = "wasm32"))]
        {
            let Some(live) = self.live.as_mut() else { return };
            self.control.set_wavefront_interval(self.router.wavefront_interval);
            let rate = self.demo.rate;
            live.budget = (live.budget + dt * rate).min(rate.max(1.0));
            let mut due = Vec::new();
            while live.budget >= 1.0 {
                match live.handle.events.try_recv() {
                    Ok(e) => {
                        due.push(e);
                        live.budget -= 1.0;
                    }
                    Err(_) => {
                        live.budget = live.budget.min(1.0);
                        break;
                    }
                }
            }
            let done = due.is_empty() && live.handle.is_finished() && live.handle.events.is_empty();
            for e in due {
                self.note_router_event(&e);
                self.publish(time, EventSource::EmbeddedRouter, e);
            }
            if done {
                self.live = None;
                self.route_status.running = false;
            }
        }
    }

    fn note_router_event(&mut self, e: &BoardEvent) {
        let s = &mut self.route_status;
        match e {
            BoardEvent::StageStarted { metadata, .. } => {
                s.nets_total = metadata.get("nets").and_then(|n| n.as_u64());
            }
            BoardEvent::SegmentAdded(_) => s.segments += 1,
            BoardEvent::ViaPlaced(_) => s.vias += 1,
            BoardEvent::StageCompleted { routed_nets, unrouted_nets, drc_violations, .. } => {
                s.completed = Some((*routed_nets, *unrouted_nets, *drc_violations));
            }
            _ => {}
        }
    }

    /// Connected to a bridge, whose router the controls drive.
    pub fn bridge_connected(&self) -> bool {
        self.mode == SourceMode::Remote && self.link.as_ref().is_some_and(|l| l.status == LinkStatus::Connected)
    }

    fn bridge_command(&mut self, cmd: BridgeCommand) {
        self.send(WsClientMessage::Command(cmd));
    }

    pub fn router_running(&self) -> bool {
        if self.mode == SourceMode::Remote {
            return self.bridge_router.running;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if self.live.is_some() {
            return true;
        }
        self.mode == SourceMode::Embedded && self.demo.playing && !self.demo.finished()
    }

    pub fn is_paused(&self) -> bool {
        if self.mode == SourceMode::Remote {
            return self.bridge_router.paused;
        }
        #[cfg(not(target_arch = "wasm32"))]
        return self.live.is_some() && self.control.is_paused();
        #[cfg(target_arch = "wasm32")]
        !self.demo.playing
    }

    /// Whether Pause/Resume does something. On a bridge it also works
    /// while idle: the next route then starts paused, ready to step.
    pub fn can_pause(&self) -> bool {
        if self.mode == SourceMode::Remote {
            return self.bridge_connected();
        }
        self.can_step()
    }

    /// Whether Step acts on something: a running router (embedded or on
    /// the bridge), or the unfinished scripted demo on the web.
    pub fn can_step(&self) -> bool {
        if self.mode == SourceMode::Remote {
            return self.bridge_connected() && self.bridge_router.running;
        }
        #[cfg(not(target_arch = "wasm32"))]
        return self.live.is_some();
        #[cfg(target_arch = "wasm32")]
        (self.mode == SourceMode::Embedded && !self.demo.finished())
    }

    pub fn toggle_pause(&mut self) {
        if self.mode == SourceMode::Remote {
            let paused = !self.bridge_router.paused;
            self.bridge_command(BridgeCommand::SetRouterPaused { paused });
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if self.live.is_some() {
            self.control.set_paused(!self.control.is_paused());
            return;
        }
        self.demo.playing = !self.demo.playing;
    }

    /// Stop the running route (embedded or on the bridge); what is routed stays.
    pub fn cancel_route(&mut self) {
        if self.mode == SourceMode::Remote {
            self.bridge_command(BridgeCommand::CancelRoute);
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(live) = &self.live {
            // Cancelling (not dropping) lets StageCompleted still arrive.
            live.handle.control.cancel();
            self.control.set_paused(false);
        }
    }

    pub fn step_net(&mut self) {
        if self.mode == SourceMode::Remote {
            if !self.bridge_router.paused {
                self.bridge_command(BridgeCommand::SetRouterPaused { paused: true });
            }
            self.bridge_command(BridgeCommand::StepNet);
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if self.live.is_some() {
            self.control.step_net();
            return;
        }
        self.demo.playing = false;
        self.demo.step_net();
    }

    pub fn step_wavefront(&mut self) {
        if self.mode == SourceMode::Remote {
            if !self.bridge_router.paused {
                self.bridge_command(BridgeCommand::SetRouterPaused { paused: true });
            }
            self.bridge_command(BridgeCommand::StepWavefront);
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if self.live.is_some() {
            self.control.step_wavefront();
            return;
        }
        self.demo.playing = false;
        self.demo.step_wavefront();
    }

    pub fn rip_up_selected(&mut self, time: f64) {
        let Some(net) = self.selection.net else { return };
        let name = self.history.state().board.net_name(net).unwrap_or("").to_string();
        match self.mode {
            SourceMode::Embedded => self.publish(
                time,
                EventSource::EmbeddedRouter,
                BoardEvent::NetRippedUp { net_id: net, net_name: name },
            ),
            SourceMode::Remote => self.send(WsClientMessage::Command(BridgeCommand::RipUpNets {
                net_names: vec![name],
            })),
        }
    }

    // ----- moving footprints -----------------------------------------------

    /// Parts can be moved on the live board only: in embedded mode, or
    /// while connected to a bridge.
    pub fn can_move_parts(&self) -> bool {
        self.history.cursor_seq >= self.history.latest_seq()
            && (self.mode == SourceMode::Embedded || self.bridge_connected())
    }

    /// Start dragging `reference`, grabbed at board point `press`.
    pub fn begin_drag(&mut self, reference: &str, press: [f64; 2]) -> bool {
        let Some(fp) = self.history.head().board.footprints.get(reference) else { return false };
        self.drag = Some(FootprintDrag {
            reference: reference.to_string(),
            grab: [fp.position[0] - press[0], fp.position[1] - press[1]],
            position: fp.position,
            rotation_deg: fp.rotation_deg,
            layer: fp.layer,
        });
        true
    }

    /// The dragged footprint where it would land, for the preview.
    pub fn drag_preview(&self) -> Option<Footprint> {
        let d = self.drag.as_ref()?;
        let fp = self.history.head().board.footprints.get(&d.reference)?;
        Some(placed(fp, d.position, d.rotation_deg, d.layer))
    }

    pub fn rotate_drag(&mut self) {
        if let Some(d) = &mut self.drag {
            d.rotation_deg = norm_deg(d.rotation_deg + 90.0);
        }
    }

    /// Flip to the other side, mirrored left to right about the origin.
    pub fn flip_drag(&mut self) {
        if let Some(d) = &mut self.drag {
            d.layer = d.layer.flip_side();
            d.rotation_deg = norm_deg(-d.rotation_deg);
        }
    }

    /// Publish the drag's end position (if it changed) and reroute.
    pub fn finish_drag(&mut self, time: f64) {
        let Some(d) = self.drag.take() else { return };
        self.move_footprint(time, &d.reference, d.position, d.rotation_deg, d.layer);
    }

    /// Rotate (R) or flip (F) the selected footprint in place.
    pub fn turn_selected(&mut self, time: f64, flip: bool) {
        let Some(r) = self.selection.footprint.clone() else { return };
        if !self.begin_drag(&r, [0.0, 0.0]) {
            return;
        }
        if flip { self.flip_drag() } else { self.rotate_drag() }
        self.finish_drag(time);
    }

    /// Move a footprint and reroute the signal nets on its pads: with the
    /// embedded router, or by asking the bridge (whose sync daemon, if
    /// running, moves the part in KiCad too).
    pub fn move_footprint(&mut self, time: f64, reference: &str, position: [f64; 2], rotation_deg: f64, layer: LayerId) {
        let board = &self.history.head().board;
        let Some(fp) = board.footprints.get(reference) else { return };
        let same = (fp.position[0] - position[0]).abs() < 1e-6
            && (fp.position[1] - position[1]).abs() < 1e-6
            && (norm_deg(fp.rotation_deg) - norm_deg(rotation_deg)).abs() < 1e-6
            && fp.layer == layer;
        if same {
            return;
        }
        let power = self.router.route_power_nets;
        let nets: BTreeMap<NetId, String> = fp
            .pads
            .iter()
            .filter(|p| p.net_id != 0)
            .filter_map(|p| board.net_name(p.net_id).map(|n| (p.net_id, n.to_string())))
            .filter(|(_, n)| !n.is_empty() && (power || !pcb_core::is_power_net_name(n)))
            .collect();
        let event = BoardEvent::FootprintMoved {
            reference: reference.to_string(),
            x_mm: position[0],
            y_mm: position[1],
            rotation_deg,
            layer,
        };
        match self.mode {
            SourceMode::Embedded => {
                self.publish(time, EventSource::EmbeddedRouter, event);
                if nets.is_empty() {
                    self.notice(time, format!("Moved {reference}; no signal nets to reroute"), false);
                    return;
                }
                #[cfg(not(target_arch = "wasm32"))]
                {
                    // A run already going is restarted with these nets added,
                    // so a quick second move doesn't drop the first reroute.
                    let mine: BTreeSet<NetId> = nets.keys().copied().collect();
                    let merged = match self.live.as_ref().map(|l| l.nets.clone()) {
                        Some(None) => None,
                        Some(Some(prev)) => Some(prev.union(&mine).copied().collect()),
                        None => Some(mine),
                    };
                    self.spawn_router(time, merged);
                }
            }
            SourceMode::Remote => {
                if !self.bridge_connected() {
                    return;
                }
                self.send(WsClientMessage::PublishEvent { source: EventSource::EmbeddedRouter, event });
                if !nets.is_empty() {
                    let options = Some(self.router.to_options());
                    self.bridge_command(BridgeCommand::RerouteNets { net_names: nets.into_values().collect(), options });
                }
            }
        }
    }

    // ----- derived data ----------------------------------------------------

    pub fn diff_base(&self) -> Option<u64> {
        let stages = &self.history.head().meta.stages;
        match self.diff {
            DiffMode::Off => None,
            DiffMode::LatestStage => stages.last().map(|s| s.started_seq),
            DiffMode::Stage(i) => stages.get(i).map(|s| s.started_seq),
        }
    }

    /// Routed length, via count and pad count per net, cached per cursor.
    pub fn net_stats(&mut self) -> &BTreeMap<NetId, NetStats> {
        let seq = self.history.cursor_seq;
        let stale = self.stats_cache.as_ref().is_none_or(|(s, _)| *s != seq);
        if stale {
            let b = &self.history.state().board;
            let mut m: BTreeMap<NetId, NetStats> = BTreeMap::new();
            for s in b.segments.values() {
                let e = m.entry(s.net_id).or_default();
                e.routed_len_mm += (s.end[0] - s.start[0]).hypot(s.end[1] - s.start[1]);
            }
            for v in b.vias.values() {
                m.entry(v.net_id).or_default().vias += 1;
            }
            for p in b.pads() {
                m.entry(p.net_id).or_default().pads += 1;
            }
            self.stats_cache = Some((seq, m));
        }
        &self.stats_cache.as_ref().expect("filled above").1
    }

    pub fn net_status(&mut self, net: NetId) -> NetStatus {
        let has_wires = self.history.ratsnest().get(&net).is_some_and(|w| !w.is_empty());
        let has_copper = self.net_stats().get(&net).is_some_and(|s| s.routed_len_mm > 0.0 || s.vias > 0);
        match (has_wires, has_copper) {
            (false, _) => NetStatus::Routed,
            (true, true) => NetStatus::Partial,
            (true, false) => NetStatus::Unrouted,
        }
    }

    pub fn unrouted_net_names(&mut self) -> Vec<String> {
        let nets: Vec<NetId> = self.history.ratsnest().keys().copied().collect();
        let b = &self.history.state().board;
        nets.iter()
            .filter_map(|n| b.net_name(*n).map(str::to_string))
            .collect()
    }

    /// Copper layers the current board uses, in stack order.
    pub fn board_layers(&self) -> Vec<LayerId> {
        let b = &self.history.state().board;
        let mut used: BTreeSet<LayerId> = BTreeSet::new();
        for p in b.pads() {
            used.extend(p.copper_layers());
        }
        for s in b.segments.values() {
            used.insert(s.layer);
        }
        // A via's end layers only: a through-via spans every copper slot,
        // including inner layers a 2- or 4-layer board does not have.
        for v in b.vias.values() {
            used.insert(v.start_layer);
            used.insert(v.end_layer);
        }
        COPPER_LAYERS.into_iter().filter(|l| used.contains(l)).collect()
    }

    /// Layers that footprint drawings use, front then back: silkscreen,
    /// fab, courtyard, then any others.
    pub fn drawing_layers(&self) -> Vec<LayerId> {
        let b = &self.history.state().board;
        let used: BTreeSet<LayerId> = b.footprints.values().flat_map(|f| f.graphics.iter().map(|g| g.layer)).collect();
        let rank = |l: &LayerId| {
            let order = ["F.SilkS", "B.SilkS", "F.Fab", "B.Fab", "F.CrtYd", "B.CrtYd"];
            l.kicad_name().and_then(|n| order.iter().position(|o| *o == n)).unwrap_or(order.len())
        };
        let mut v: Vec<LayerId> = used.into_iter().filter(|l| !l.is_copper()).collect();
        v.sort_by_key(|l| (rank(l), *l));
        v
    }

    /// Select whatever is under `item`, plus its net and footprint.
    pub fn select_item(&mut self, item: Option<SpatialItem>) {
        let b = &self.history.state().board;
        let mut sel = Selection {
            item,
            ..Selection::default()
        };
        match item {
            Some(SpatialItem::Segment(id)) => sel.net = b.segments.get(&id).map(|s| s.net_id),
            Some(SpatialItem::Via(id)) => sel.net = b.vias.get(&id).map(|v| v.net_id),
            Some(SpatialItem::Pad(id)) => {
                if let Some(p) = self.history.index().find_pad(b, id) {
                    sel.net = Some(p.net_id);
                    sel.footprint = Some(p.footprint_ref.clone());
                }
            }
            None => {}
        }
        if sel.net == Some(0) {
            sel.net = None;
        }
        self.selection = sel;
    }

    pub fn item_net(&self, item: SpatialItem) -> Option<NetId> {
        let b = &self.history.state().board;
        match item {
            SpatialItem::Segment(id) => b.segments.get(&id).map(|s| s.net_id),
            SpatialItem::Via(id) => b.vias.get(&id).map(|v| v.net_id),
            SpatialItem::Pad(id) => self.history.index().find_pad(b, id).map(|p| p.net_id),
        }
    }

    /// Item IDs of a kind on the selected net, for highlighting.
    pub fn selected_net(&self) -> Option<NetId> {
        self.selection.net
    }

    pub fn seek(&mut self, seq: u64) {
        self.follow_live = seq >= self.history.latest_seq();
        self.history.seek(seq);
    }

    pub fn item_created(&self, item: SpatialItem) -> Option<u64> {
        self.history.state().item_seq(item)
    }

    pub fn segment(&self, id: ItemId) -> Option<&pcb_core::TrackSegment> {
        self.history.state().board.segments.get(&id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layer_toggles_round_trip() {
        let mut p = RouterParams::default();
        assert!(!p.layer_allowed(LayerId::In1Cu), "In1.Cu is excluded by default");
        assert!(p.layer_allowed(LayerId::FCu));
        p.set_layer_allowed(LayerId::BCu, false);
        p.set_layer_allowed(LayerId::In1Cu, true);
        assert_eq!(p.excluded_layers, vec!["B.Cu".to_string()]);
        p.set_layer_allowed(LayerId::BCu, false);
        assert_eq!(p.excluded_layers.len(), 1, "no duplicates");
        // Older saved settings without the field still load, with the default.
        let old: RouterParams = serde_json::from_str(r#"{"via_cost": 10.0}"#).unwrap();
        assert_eq!(old.excluded_layers, vec!["In1.Cu".to_string()]);
    }

    #[test]
    fn placed_rotates_and_flips_pads() {
        let st = ViewerState::new(Persisted::default(), None);
        let fp = st.history.head().board.footprints.values().find(|f| f.pads.len() >= 2).unwrap().clone();
        let turned = placed(&fp, fp.position, fp.rotation_deg + 90.0, fp.layer);
        for (a, b) in fp.pads.iter().zip(&turned.pads) {
            let da = [a.position[0] - fp.position[0], a.position[1] - fp.position[1]];
            let db = [b.position[0] - fp.position[0], b.position[1] - fp.position[1]];
            assert!(((da[0].hypot(da[1])) - db[0].hypot(db[1])).abs() < 1e-9, "rotation keeps pad distances");
        }
        let flipped = placed(&fp, fp.position, -fp.rotation_deg, fp.layer.flip_side());
        assert_eq!(flipped.layer, fp.layer.flip_side());
        for (a, b) in fp.pads.iter().zip(&flipped.pads) {
            // Mirrored left to right about the origin.
            assert!((a.position[0] - fp.position[0] + (b.position[0] - fp.position[0])).abs() < 1e-9);
            assert!((a.position[1] - b.position[1]).abs() < 1e-9);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn moving_a_part_publishes_and_reroutes_its_nets() {
        let mut st = ViewerState::new(Persisted::default(), None);
        st.stop_router();
        let board = st.history.head().board.clone();
        let fp = board
            .footprints
            .values()
            .find(|f| f.pads.iter().any(|p| board.net_name(p.net_id).is_some_and(|n| !n.is_empty() && !pcb_core::is_power_net_name(n))))
            .unwrap();
        let reference = fp.reference.clone();
        let target = [fp.position[0] + 1.0, fp.position[1] - 2.0];

        assert!(st.begin_drag(&reference, fp.position));
        st.rotate_drag();
        st.drag.as_mut().unwrap().position = target;
        let ghost = st.drag_preview().unwrap();
        assert_eq!(ghost.position, target);
        st.finish_drag(1.0);
        assert!(st.drag.is_none());

        let moved = &st.history.head().board.footprints[&reference];
        assert_eq!(moved.position, target);
        assert!((moved.rotation_deg - norm_deg(fp.rotation_deg + 90.0)).abs() < 1e-9);

        let expected: BTreeSet<NetId> = fp
            .pads
            .iter()
            .filter(|p| board.net_name(p.net_id).is_some_and(|n| !n.is_empty() && !pcb_core::is_power_net_name(n)))
            .map(|p| p.net_id)
            .collect();
        let live = st.live.as_ref().expect("reroute started");
        assert_eq!(live.nets.as_ref(), Some(&expected));

        // A second move while that runs reroutes both parts' nets.
        let other = board.footprints.values().find(|f| f.reference != reference && f.pads.iter().any(|p| p.net_id != 0 && !expected.contains(&p.net_id) && board.net_name(p.net_id).is_some_and(|n| !pcb_core::is_power_net_name(n))));
        if let Some(o) = other {
            st.move_footprint(2.0, &o.reference.clone(), [o.position[0] + 0.5, o.position[1]], o.rotation_deg, o.layer);
            let nets = st.live.as_ref().unwrap().nets.clone().unwrap();
            assert!(nets.is_superset(&expected) && nets.len() > expected.len());
        }
        st.stop_router();

        // Dropping a part where it was publishes nothing.
        let seq = st.history.latest_seq();
        let here = st.history.head().board.footprints[&reference].clone();
        st.move_footprint(3.0, &reference, here.position, here.rotation_deg, here.layer);
        assert_eq!(st.history.latest_seq(), seq);
    }
}
