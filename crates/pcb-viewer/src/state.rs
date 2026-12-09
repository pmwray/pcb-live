//! Viewer state shared by the dock panels. Board geometry lives only in
//! `BoardHistory`; everything here is presentation or a way to publish
//! events.

use std::collections::{BTreeMap, BTreeSet};

use pcb_core::placement::{self, PlacementIssue, PlacementScore, ScoreIndex};
use pcb_core::{
    BoardEvent, BoardHistory, BoardState, BridgeCommand, DrcMarker, EventSource, Footprint, ItemId, LayerId, NetClass,
    NetId, Pad, RouteOptions, RouterStatus, SpatialItem, SuggestionState, SuggestionStatus, WsClientMessage,
    WsServerMessage, COPPER_LAYERS,
};
use serde::{Deserialize, Serialize};

use crate::jobs::{OpenedFile, Opening, Poll, Task};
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
    /// Per-net sizes; the first matching class wins (SPEC 11.6).
    pub net_classes: Vec<NetClass>,
    /// Viewer moves keep each net's copper that is still good and route
    /// only what broke (SPEC 11.8).
    pub keep_valid_copper: bool,
    /// A rail pin needs a decoupling cap within this distance (SPEC 13.3).
    pub decap_max_mm: f64,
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
            net_classes: Some(self.net_classes.clone()),
            keep_valid_copper: None,
            vacated_pads: None,
            decap_max_mm: Some(self.decap_max_mm),
        }
    }

    /// These settings as an embedded router configuration.
    pub fn route_config(&self) -> pcb_router::RouteConfig {
        pcb_router::RouteConfig {
            trace_width_mm: self.trace_width_mm,
            clearance_mm: self.clearance_mm,
            via_diameter_mm: self.via_diameter_mm,
            via_drill_mm: self.via_drill_mm,
            via_cost: self.via_cost.round() as i32,
            skip_power_nets: !self.route_power_nets,
            excluded_layers: self.excluded_layers.iter().filter_map(|n| LayerId::from_kicad_name(n)).collect(),
            net_classes: self.net_classes.clone(),
            decoupling: self.decoupling(),
            ..Default::default()
        }
    }

    pub fn decoupling(&self) -> placement::DecouplingConfig {
        placement::DecouplingConfig { decap_max_mm: self.decap_max_mm, ..Default::default() }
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
            net_classes: NetClass::defaults(),
            keep_valid_copper: true,
            decap_max_mm: 5.0,
        }
    }
}

/// Per-layer display settings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LayerView {
    pub visible: BTreeMap<String, bool>,
    pub active: LayerId,
    pub show_ratsnest: bool,
    pub show_plane_ratsnest: bool,
    pub show_wavefront: bool,
    pub show_annotations: bool,
    pub show_grid: bool,
    /// DRC markers (SPEC 11.9).
    pub show_drc: bool,
    /// Reference designators on parts (SPEC 12.8).
    pub show_references: bool,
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
            show_drc: true,
            show_references: true,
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
    /// The primary part (shown in the Inspector).
    pub footprint: Option<String>,
    /// Every selected part, the primary one included (SPEC 11.3).
    pub footprints: BTreeSet<String>,
    pub annotation: Option<String>,
    /// A clicked airwire: its net and ends (SPEC 12.1).
    pub airwire: Option<(NetId, [f64; 2], [f64; 2])>,
}

/// Where a part sits: origin, rotation and side.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pose {
    pub position: [f64; 2],
    pub rotation_deg: f64,
    pub layer: LayerId,
}

impl From<Pose> for placement::PartPose {
    fn from(p: Pose) -> Self {
        Self { position: p.position, rotation_deg: p.rotation_deg, layer: p.layer }
    }
}

impl From<placement::PartPose> for Pose {
    fn from(p: placement::PartPose) -> Self {
        Self { position: p.position, rotation_deg: p.rotation_deg, layer: p.layer }
    }
}

impl Pose {
    pub fn of(fp: &Footprint) -> Self {
        Self { position: fp.position, rotation_deg: fp.rotation_deg, layer: fp.layer }
    }

    pub fn same(&self, o: &Pose) -> bool {
        (self.position[0] - o.position[0]).abs() < 1e-6
            && (self.position[1] - o.position[1]).abs() < 1e-6
            && (norm_deg(self.rotation_deg) - norm_deg(o.rotation_deg)).abs() < 1e-6
            && self.layer == o.layer
    }
}

/// One undoable gesture: each part's pose before and after (SPEC 11.2).
#[derive(Clone, Debug, PartialEq)]
pub struct MoveRecord {
    pub parts: Vec<(String, Pose, Pose)>,
}

/// One undoable action: a gesture moving parts, or a routed connection
/// (SPEC 11.2, 12.1).
#[derive(Clone, Debug, PartialEq)]
pub enum UndoEntry {
    Move(MoveRecord),
    Route(crate::finish::RouteRecord),
}

pub const UNDO_LIMIT: usize = 100;

/// Parts being dragged, turned or flipped together. Nothing is published
/// until the gesture ends, so the history only sees the final poses. A
/// part's pose is: flipped about the pivot's vertical line (if `flipped`),
/// turned `turns` × 90° about the pivot, then moved by `offset`.
#[derive(Clone, Debug, PartialEq)]
pub struct GroupDrag {
    /// Each part's pose when the gesture began.
    pub start: Vec<(String, Pose)>,
    pub grabbed: String,
    /// Grabbed part's origin minus the press point, so it doesn't jump to
    /// the pointer.
    pub grab: [f64; 2],
    pub pivot: [f64; 2],
    pub offset: [f64; 2],
    pub turns: u8,
    pub flipped: bool,
    /// Locked companions that stay where they are (SPEC 13.2).
    pub stayed: Vec<String>,
}

impl GroupDrag {
    fn turned(&self, s: &Pose) -> Pose {
        let p = self.pivot;
        let mut v = [s.position[0] - p[0], s.position[1] - p[1]];
        let mut rot = s.rotation_deg;
        let mut layer = s.layer;
        if self.flipped {
            v[0] = -v[0];
            rot = -rot;
            layer = layer.flip_side();
        }
        for _ in 0..self.turns {
            // +90° in board terms (y down): (1, 0) goes to (0, −1).
            v = [v[1], -v[0]];
            rot += 90.0;
        }
        Pose { position: [p[0] + v[0], p[1] + v[1]], rotation_deg: norm_deg(rot), layer }
    }

    pub fn pose(&self, s: &Pose) -> Pose {
        let mut t = self.turned(s);
        t.position = [t.position[0] + self.offset[0], t.position[1] + self.offset[1]];
        t
    }

    pub fn poses(&self) -> Vec<(String, Pose)> {
        self.start.iter().map(|(r, s)| (r.clone(), self.pose(s))).collect()
    }

    /// The grabbed part's pose now.
    pub fn grabbed_pose(&self) -> Option<Pose> {
        self.start.iter().find(|(r, _)| *r == self.grabbed).map(|(_, s)| self.pose(s))
    }

    pub fn rotate(&mut self) {
        self.turns = (self.turns + 1) % 4;
    }

    /// Flipping after turning t times equals turning −t times after a flip.
    pub fn flip(&mut self) {
        self.flipped = !self.flipped;
        self.turns = (4 - self.turns) % 4;
    }

    /// Move the group so the grabbed part's origin lands on `origin`.
    pub fn drag_to(&mut self, origin: [f64; 2]) {
        if let Some((_, s)) = self.start.iter().find(|(r, _)| *r == self.grabbed) {
            let t = self.turned(s);
            self.offset = [origin[0] - t.position[0], origin[1] - t.position[1]];
        }
    }
}

/// Board-space box round a footprint's pads and non-copper drawings.
pub fn footprint_box(fp: &Footprint) -> ([f64; 2], [f64; 2]) {
    let mut pts = vec![fp.position];
    for pad in &fp.pads {
        let (a, b) = pad.bounds();
        pts.extend([a, b]);
    }
    for g in fp.graphics.iter().filter(|g| !g.layer.is_copper() && g.layer != LayerId::EdgeCuts) {
        pts.extend(g.board_points(fp).0);
    }
    let lo = pts.iter().fold([f64::INFINITY; 2], |m, q| [m[0].min(q[0]), m[1].min(q[1])]);
    let hi = pts.iter().fold([f64::NEG_INFINITY; 2], |m, q| [m[0].max(q[0]), m[1].max(q[1])]);
    (lo, hi)
}

/// Route figures for the before/after table (SPEC 11.5).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RouteMetrics {
    pub track_mm: f64,
    pub vias: usize,
    pub unrouted_nets: usize,
    /// From the latest `DrcReported` at that point.
    pub drc: Option<usize>,
}

pub fn route_metrics(s: &BoardState) -> RouteMetrics {
    let b = &s.board;
    let rn = pcb_core::ratsnest::compute_ratsnest(b);
    RouteMetrics {
        track_mm: b.segments.values().map(|s| pcb_core::geometry::dist(s.start, s.end)).sum(),
        vias: b.vias.len(),
        unrouted_nets: rn
            .iter()
            .filter(|(n, w)| **n != 0 && !w.is_empty() && !b.net_name(**n).is_some_and(pcb_core::is_power_net_name))
            .count(),
        drc: s.meta.drc.as_ref().map(|(_, m)| m.len()),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct RerouteReport {
    pub heading: String,
    pub before: RouteMetrics,
    pub after: RouteMetrics,
}

/// A box the canvas should bring into view.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Focus {
    pub lo: [f64; 2],
    pub hi: [f64; 2],
    /// Keep the zoom when the box fits; otherwise fit it.
    pub keep_zoom: bool,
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

/// The embedded router, on a thread (desktop) or in a Web Worker (web).
pub struct LiveRouter {
    pub handle: crate::jobs::RouteJob,
    /// The nets this run routes; `None`: every unfinished net.
    pub nets: Option<BTreeSet<NetId>>,
    /// Moved pads at their old places, for a run after a move.
    pub vacated: Vec<Pad>,
    /// Events the speed limit lets through, carried between frames.
    budget: f64,
}

/// A board file on its way in: being chosen and read, then parsed.
pub enum Load {
    Opening(Opening),
    Parsing { name: String, task: Task<Result<pcb_core::BoardSnapshot, String>> },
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
    pub live: Option<LiveRouter>,
    /// The web's recorded demo route is playing (its worker could not start).
    pub scripted: bool,
    /// A board file being picked or read (SPEC 11.14).
    pub load_job: Option<Load>,
    pub route_status: RouteStatus,
    /// The bridge's router, from its `RouterState` messages (remote mode).
    pub bridge_router: RouterStatus,
    /// Wavefront interval last sent to the bridge.
    sent_wavefront_interval: Option<usize>,
    /// For waking the UI from the router thread.
    pub egui_ctx: Option<egui::Context>,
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
    /// The parts being dragged, if any.
    pub drag: Option<GroupDrag>,
    pub undo: Vec<UndoEntry>,
    pub redo: Vec<UndoEntry>,
    /// The `loaded_seq` the undo stacks belong to.
    undo_loaded: Option<u64>,
    /// Let moves with placement issues through, with a warning.
    pub allow_overlaps: bool,
    /// Viewer moves take a part's companions and group members along
    /// (SPEC 13.2).
    pub move_companions: bool,
    companion_cache: Option<(u64, placement::CompanionMap)>,
    #[allow(clippy::type_complexity)]
    score_cache: Option<((Option<u64>, Option<u64>), ScoreIndex)>,
    report_cache: Option<((u64, u64), RerouteReport)>,
    drc_job: Option<crate::jobs::Task<Vec<DrcMarker>>>,
    pub bottom_view: bool,
    pub find_text: String,
    /// Net under the pointer, for the hover highlight.
    pub hover_net: Option<NetId>,
    /// Board point where a Shift+drag box selection started.
    pub box_start: Option<[f64; 2]>,
    /// Bring this box into view on the next frame.
    pub focus: Option<Focus>,
    /// The suggestion picked in a list: the only one drawn on the board,
    /// so many suggestions don't cover it (SPEC 11.10).
    pub shown_suggestion: Option<String>,
    /// The DRC marker picked in the list, and when, for the canvas
    /// highlight.
    pub selected_drc: Option<(DrcMarker, f64)>,
    /// A "Route connection" this viewer asked for, not yet started.
    pub(crate) awaiting_route_undo: bool,
    /// The running "Route connection" stage and the copper it has added.
    pub(crate) route_capture: Option<(String, crate::finish::RouteRecord)>,
    pub(crate) fill_job: Option<crate::jobs::Task<Vec<pcb_core::Zone>>>,
    /// Pin swap groups, one per part (SPEC 12.3).
    pub swap_groups: Vec<crate::finish::SwapGroup>,
    /// The last swap suggestions: the part and its swaps.
    pub pin_swaps: Option<(String, Vec<placement::PinSwap>)>,
    /// Length groups (SPEC 12.4).
    pub length_groups: Vec<crate::finish::LengthGroup>,
    pub lengths_filter: String,
    /// The measure tool, while on (SPEC 12.9).
    pub measure: Option<crate::finish::Measure>,
    /// The Explain answers in the Inspector, one per target (SPEC 14.2).
    pub answers: Vec<crate::assist::Answer>,
    /// Ask the board (14.8).
    pub ask: crate::ask::Ask,
    /// Part requirement tables and datasheet drafts (SPEC 14.8a).
    pub tables: crate::rules::PartTables,
    /// A board-changing action button waiting for Apply (SPEC 14.4).
    pub preview: Option<crate::assist::Preview>,
    /// The assistant model (SPEC 14.1).
    pub assistant: crate::assistant::Assistant,
    /// Placement proposals (SPEC 14.9).
    pub place: crate::place::PlaceState,
}

/// Persisted part of the viewer state.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Persisted {
    pub ws_url: Option<String>,
    pub layers: Option<LayerView>,
    pub router: Option<RouterParams>,
    pub grid_snap: Option<bool>,
    pub allow_overlaps: Option<bool>,
    #[serde(default)]
    pub move_companions: Option<bool>,
    #[serde(default)]
    pub swap_groups: Option<Vec<crate::finish::SwapGroup>>,
    #[serde(default)]
    pub length_groups: Option<Vec<crate::finish::LengthGroup>>,
    /// The chosen assistant model (SPEC 14.1).
    #[serde(default)]
    pub assistant_model: Option<String>,
    /// Part requirement tables per board name (SPEC 14.8a).
    #[serde(default)]
    pub part_rules: Option<std::collections::BTreeMap<String, Vec<pcb_core::part_rules::PartRules>>>,
    /// Ask the board's answers per board (SPEC 14.2).
    #[serde(default)]
    pub ask_history: Option<std::collections::BTreeMap<String, Vec<crate::ask::AskRecord>>>,
}

pub const DEFAULT_WS_URL: &str = "ws://127.0.0.1:9420";

/// The bridge URL to start with. On the web, when the page came from a
/// machine on your own network (so a phone reaches the bridge beside the
/// server that served it), that machine; from a public site such as GitHub
/// Pages, this computer. Natively, this computer.
pub fn default_ws_url() -> String {
    #[cfg(target_arch = "wasm32")]
    if let Some(host) = web_sys::window().and_then(|w| w.location().hostname().ok()).and_then(|h| local_bridge_host(&h)) {
        return format!("ws://{host}:9420");
    }
    DEFAULT_WS_URL.to_string()
}

/// `host` when it names a machine on a local network or VPN, where a bridge
/// may run: localhost, an IP address, a one-word name, or a local or
/// Tailscale domain. `None` for public sites.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
pub fn local_bridge_host(host: &str) -> Option<String> {
    let h = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if h.is_empty() {
        return None;
    }
    let bare = h.trim_start_matches('[').trim_end_matches(']');
    let local = h == "localhost"
        || bare.parse::<core::net::IpAddr>().is_ok()
        || !h.contains('.')
        || [".localhost", ".local", ".lan", ".home.arpa", ".internal", ".ts.net"].iter().any(|d| h.ends_with(d));
    local.then(|| host.trim().to_string())
}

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
            ws_url: p.ws_url.unwrap_or_else(default_ws_url),
            mode: SourceMode::Embedded,
            demo: DemoPlayer::new(),
            control: pcb_router::RouterControl::new(),
            live: None,
            scripted: false,
            load_job: None,
            route_status: RouteStatus::default(),
            bridge_router: RouterStatus::default(),
            sent_wavefront_interval: None,
            egui_ctx: ctx.clone(),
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
            undo: Vec::new(),
            redo: Vec::new(),
            undo_loaded: None,
            allow_overlaps: p.allow_overlaps.unwrap_or(false),
            move_companions: p.move_companions.unwrap_or(true),
            companion_cache: None,
            score_cache: None,
            report_cache: None,
            drc_job: None,
            bottom_view: false,
            find_text: String::new(),
            hover_net: None,
            box_start: None,
            focus: None,
            shown_suggestion: None,
            selected_drc: None,
            awaiting_route_undo: false,
            route_capture: None,
            fill_job: None,
            swap_groups: p.swap_groups.unwrap_or_default(),
            pin_swaps: None,
            length_groups: p.length_groups.unwrap_or_default(),
            lengths_filter: String::new(),
            measure: None,
            answers: Vec::new(),
            ask: crate::ask::Ask::new(p.ask_history.clone().unwrap_or_default()),
            tables: crate::rules::PartTables::new(p.part_rules.clone().unwrap_or_default(), crate::rules::link(ctx.clone())),
            preview: None,
            assistant: crate::assistant::Assistant::new(crate::assistant::link(ctx.clone()), p.assistant_model.clone()),
            place: Default::default(),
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
            allow_overlaps: Some(self.allow_overlaps),
            move_companions: Some(self.move_companions),
            swap_groups: Some(self.swap_groups.iter().filter(|g| !g.pads.trim().is_empty()).cloned().collect()),
            length_groups: Some(self.length_groups.clone()),
            assistant_model: Some(self.assistant.model_id.clone()),
            part_rules: Some(self.tables.by_board.iter().filter(|(_, t)| !t.is_empty()).map(|(k, v)| (k.clone(), v.clone())).collect()),
            ask_history: Some(self.ask.history.iter().filter(|(_, h)| !h.is_empty()).map(|(k, v)| (k.clone(), v.clone())).collect()),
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
        self.sync_undo();
        self.track_route_undo();
    }

    fn reset_board_state(&mut self) {
        self.history = BoardHistory::new();
        self.selection = Selection::default();
        self.drag = None;
        self.undo.clear();
        self.redo.clear();
        self.undo_loaded = None;
        self.score_cache = None;
        self.report_cache = None;
        self.awaiting_route_undo = false;
        self.route_capture = None;
        self.pin_swaps = None;
    }

    /// Reset to the demo board and route it with the embedded router. If
    /// that cannot start (a web page without its worker), play the recorded
    /// demo route instead.
    pub fn start_demo(&mut self, time: f64) {
        self.stop_router();
        self.link = None;
        self.mode = SourceMode::Embedded;
        self.reset_board_state();
        self.diff = DiffMode::Off;
        self.follow_live = true;
        self.demo.rewind();
        self.demo.playing = false;
        self.scripted = false;
        self.camera.fit_pending = true;
        self.publish(time, EventSource::DemoGenerator, DemoPlayer::board_event());
        if !self.spawn_router(time, None, false, None, Vec::new()) {
            self.scripted = true;
            self.demo.playing = true;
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
        self.pump_load(time);
        self.pump_preview();
        self.pump_assistant(time);
        self.pump_rules(time);
        self.pump_place(time);
        match self.mode {
            SourceMode::Embedded => {
                self.pump_router(time, dt);
                self.pump_drc(time);
                self.pump_fill(time);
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
                            self.reset_board_state();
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

    // ----- opening a board file (SPEC 11.14) -------------------------------

    /// Files can be opened when the viewer is not on a bridge: the bridge's
    /// board comes from KiCad.
    pub fn can_open_file(&self) -> bool {
        self.link.is_none()
    }

    /// What is being opened, for the toolbar.
    pub fn loading(&self) -> Option<String> {
        match &self.load_job {
            Some(Load::Opening(_)) => Some("Opening…".into()),
            Some(Load::Parsing { name, .. }) => Some(format!("Reading {name}…")),
            None => None,
        }
    }

    /// Ask for a `.kicad_pcb` file.
    pub fn open_file_dialog(&mut self, time: f64) {
        if !self.can_open_file() {
            self.notice(time, "Disconnect from the bridge to open a file", true);
            return;
        }
        if self.load_job.is_none() {
            self.load_job = Some(Load::Opening(crate::jobs::pick_board(self.egui_ctx.clone())));
        }
    }

    /// Read a board file's text in the background, then show it.
    pub fn open_file(&mut self, time: f64, file: OpenedFile) {
        if !self.can_open_file() {
            self.notice(time, "Disconnect from the bridge to open a file", true);
            return;
        }
        let OpenedFile { name, text } = file;
        let task = crate::jobs::parse(name.clone(), text, self.egui_ctx.clone());
        self.load_job = Some(Load::Parsing { name, task });
    }

    /// A file dropped on the window.
    pub fn open_dropped(&mut self, time: f64, f: egui::DroppedFileHandle) {
        if !self.can_open_file() {
            self.notice(time, "Disconnect from the bridge to open a file", true);
            return;
        }
        if self.load_job.is_none() {
            self.load_job = Some(Load::Opening(crate::jobs::read_dropped(f, self.egui_ctx.clone())));
        }
    }

    /// Open the board at `path` (the desktop's command line).
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open_path(&mut self, time: f64, path: &std::path::Path) {
        if !self.can_open_file() {
            self.notice(time, "Disconnect from the bridge to open a file", true);
            return;
        }
        self.load_job = Some(Load::Opening(crate::jobs::read_path(path.to_path_buf(), self.egui_ctx.clone())));
    }

    fn pump_load(&mut self, time: f64) {
        let Some(job) = self.load_job.as_mut() else { return };
        match job {
            Load::Opening(task) => match task.poll() {
                Poll::Pending => {}
                Poll::Ready(None) => self.load_job = None,
                Poll::Ready(Some(Ok(file))) => {
                    self.load_job = None;
                    self.open_file(time, file);
                }
                Poll::Ready(Some(Err(e))) | Poll::Failed(e) => {
                    self.load_job = None;
                    self.notice(time, e, true);
                }
            },
            Load::Parsing { name, task } => match task.poll() {
                Poll::Pending => {}
                Poll::Ready(Ok(board)) => {
                    let name = name.clone();
                    self.load_job = None;
                    self.show_board(time, &name, board);
                }
                Poll::Ready(Err(e)) | Poll::Failed(e) => {
                    let msg = format!("Cannot open {name}: {e}");
                    self.load_job = None;
                    self.notice(time, msg, true);
                }
            },
        }
    }

    /// Start over on `board`, routed by the embedded router from here on.
    fn show_board(&mut self, time: f64, name: &str, board: pcb_core::BoardSnapshot) {
        self.stop_router();
        self.link = None;
        self.mode = SourceMode::Embedded;
        self.scripted = false;
        self.demo.playing = false;
        self.reset_board_state();
        self.route_status = RouteStatus::default();
        self.diff = DiffMode::Off;
        self.follow_live = true;
        self.camera.fit_pending = true;
        let what = format!("Opened {name}: {} parts, {} nets", board.footprints.len(), board.nets.len().saturating_sub(1));
        self.publish(time, EventSource::LocalFile, BoardEvent::BoardLoaded(board));
        self.notice(time, what, false);
    }

    // ----- router controls -------------------------------------------------

    /// Route every unfinished net of the latest board.
    pub fn start_route(&mut self, time: f64) {
        match self.mode {
            SourceMode::Embedded => {
                self.spawn_router(time, None, false, None, Vec::new());
            }
            SourceMode::Remote => {
                let nets = self.unrouted_net_names();
                let options = Some(self.router.to_options());
                self.send(WsClientMessage::Command(BridgeCommand::RerouteNets { net_names: nets, options }));
            }
        }
    }

    /// Start the embedded router on `nets` (all unfinished: `None`), or on
    /// one airwire (`connection`, SPEC 12.1). `vacated`: after a move, the
    /// moved pads where they were, so their plane nets are cleared up and
    /// fanned out again. `false`: the router could not start.
    pub(crate) fn spawn_router(
        &mut self,
        time: f64,
        nets: Option<BTreeSet<NetId>>,
        keep_valid_copper: bool,
        connection: Option<pcb_core::Connection>,
        vacated: Vec<Pad>,
    ) -> bool {
        self.stop_router();
        self.scripted = false;
        self.demo.playing = false;
        self.route_runs += 1;
        let board = self.history.head().board.clone();
        let label = match &connection {
            Some(c) => format!("{} {}", crate::finish::ROUTE_CONNECTION_LABEL, c.net_name),
            None => "Embedded router (rust_router)".into(),
        };
        let cfg = pcb_router::RouteConfig {
            stage_id: format!("embedded-route-{}-{}", self.history.latest_seq(), self.route_runs),
            label,
            nets: nets.as_ref().map(|n| n.iter().copied().collect()),
            keep_valid_copper,
            connection,
            refill_zones_first: !vacated.is_empty(),
            vacated_pads: vacated.clone(),
            ..self.router.route_config()
        };
        self.control = pcb_router::RouterControl::new();
        self.control.set_wavefront_interval(self.router.wavefront_interval);
        let handle = match crate::jobs::RouteJob::start(board, cfg, &self.control, self.egui_ctx.clone()) {
            Ok(h) => h,
            Err(e) => {
                self.notice(time, format!("The router could not start: {e}"), true);
                return false;
            }
        };
        self.route_status = RouteStatus { running: true, ..Default::default() };
        let what = match &nets {
            Some(n) => format!("Embedded router started on {} net(s)", n.len()),
            None => "Embedded router started".to_string(),
        };
        self.live = Some(LiveRouter { handle, nets, vacated, budget: 0.0 });
        self.notice(time, what, false);
        true
    }

    /// Cancel a running embedded router (its queued events are dropped).
    pub fn stop_router(&mut self) {
        if self.live.take().is_some() {
            self.control.cancel();
        }
        self.route_status.running = false;
    }

    /// Feed router events into the history at the speed-slider rate.
    fn pump_router(&mut self, time: f64, dt: f64) {
        let Some(live) = self.live.as_mut() else { return };
        self.control.set_wavefront_interval(self.router.wavefront_interval);
        let rate = self.demo.rate;
        live.budget = (live.budget + dt * rate).min(rate.max(1.0));
        let mut due = Vec::new();
        while live.budget >= 1.0 {
            match live.handle.try_recv() {
                Some(e) => {
                    due.push(e);
                    live.budget -= 1.0;
                }
                None => {
                    live.budget = live.budget.min(1.0);
                    break;
                }
            }
        }
        live.handle.sync(&self.control, rate);
        let done = due.is_empty() && live.handle.is_finished();
        let failure = if done { live.handle.failure() } else { None };
        for e in due {
            self.note_router_event(&e);
            self.publish(time, EventSource::EmbeddedRouter, e);
        }
        if done {
            self.live = None;
            self.route_status.running = false;
            if let Some(why) = failure {
                self.notice(time, format!("The router stopped: {why}"), true);
                return;
            }
            // SPEC 12.6: pours follow the new copper.
            self.refill_zones(time, false);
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
        if self.live.is_some() {
            return true;
        }
        self.mode == SourceMode::Embedded && self.scripted && self.demo.playing && !self.demo.finished()
    }

    pub fn is_paused(&self) -> bool {
        if self.mode == SourceMode::Remote {
            return self.bridge_router.paused;
        }
        if self.live.is_some() {
            return self.control.is_paused();
        }
        self.scripted && !self.demo.playing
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
    /// the bridge), or the unfinished recorded demo.
    pub fn can_step(&self) -> bool {
        if self.mode == SourceMode::Remote {
            return self.bridge_connected() && self.bridge_router.running;
        }
        self.live.is_some() || (self.mode == SourceMode::Embedded && self.scripted && !self.demo.finished())
    }

    pub fn toggle_pause(&mut self) {
        if self.mode == SourceMode::Remote {
            let paused = !self.bridge_router.paused;
            self.bridge_command(BridgeCommand::SetRouterPaused { paused });
            return;
        }
        if self.live.is_some() {
            self.control.set_paused(!self.control.is_paused());
            return;
        }
        if self.scripted {
            self.demo.playing = !self.demo.playing;
        }
    }

    /// Stop the running route (embedded or on the bridge); what is routed stays.
    pub fn cancel_route(&mut self) {
        if self.mode == SourceMode::Remote {
            self.bridge_command(BridgeCommand::CancelRoute);
            return;
        }
        if self.live.is_some() {
            // Cancelling (not dropping) lets StageCompleted still arrive.
            self.control.cancel();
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
        if self.live.is_some() {
            self.control.step_net();
            return;
        }
        if self.scripted {
            self.demo.playing = false;
            self.demo.step_net();
        }
    }

    pub fn step_wavefront(&mut self) {
        if self.mode == SourceMode::Remote {
            if !self.bridge_router.paused {
                self.bridge_command(BridgeCommand::SetRouterPaused { paused: true });
            }
            self.bridge_command(BridgeCommand::StepWavefront);
            return;
        }
        if self.live.is_some() {
            self.control.step_wavefront();
            return;
        }
        if self.scripted {
            self.demo.playing = false;
            self.demo.step_wavefront();
        }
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

    /// The selected parts: the set plus the primary one.
    pub fn selected_parts(&self) -> BTreeSet<String> {
        let mut s = self.selection.footprints.clone();
        s.extend(self.selection.footprint.clone());
        s
    }

    /// Select one part (a plain click on its pad does this too).
    pub fn select_part(&mut self, reference: &str) {
        self.selection = Selection {
            footprint: Some(reference.to_string()),
            footprints: BTreeSet::from([reference.to_string()]),
            ..Selection::default()
        };
    }

    /// Shift+click: add the part to the set, or take it out.
    pub fn toggle_part(&mut self, reference: &str) {
        let mut parts = self.selected_parts();
        if !parts.remove(reference) {
            parts.insert(reference.to_string());
        }
        let primary = match &self.selection.footprint {
            Some(p) if parts.contains(p) => Some(p.clone()),
            _ => parts.iter().next().cloned(),
        };
        self.selection = Selection {
            footprint: primary,
            footprints: parts,
            ..Selection::default()
        };
    }

    /// Box select: every part whose box lies wholly inside `lo`..`hi`.
    pub fn select_box(&mut self, lo: [f64; 2], hi: [f64; 2], add: bool) {
        let inside: BTreeSet<String> = self
            .history
            .state()
            .board
            .footprints
            .values()
            .filter(|f| {
                let (a, b) = footprint_box(f);
                a[0] >= lo[0] && a[1] >= lo[1] && b[0] <= hi[0] && b[1] <= hi[1]
            })
            .map(|f| f.reference.clone())
            .collect();
        let mut parts = if add { self.selected_parts() } else { BTreeSet::new() };
        parts.extend(inside);
        let primary = match &self.selection.footprint {
            Some(p) if add && parts.contains(p) => Some(p.clone()),
            _ => parts.iter().next().cloned(),
        };
        self.selection = Selection {
            footprint: primary,
            footprints: parts,
            ..Selection::default()
        };
    }

    /// Start a gesture on the selected parts (or on `grabbed` alone when it
    /// is not one of them), grabbed at board point `press`. `grid` snaps the
    /// group's pivot. Locked parts other than the grabbed one stay put.
    ///
    /// With **Move companions** on and `alone` false, the parts' companions
    /// and group members join the gesture (SPEC 13.2); locked ones stay.
    pub fn begin_drag(&mut self, grabbed: &str, press: [f64; 2], grid: Option<f64>, alone: bool) -> bool {
        let map = (self.move_companions && !alone).then(|| self.companion_map().clone());
        let board = &self.history.head().board;
        let Some(g) = board.footprints.get(grabbed) else { return false };
        let mut refs = self.selected_parts();
        if !refs.contains(grabbed) {
            refs = BTreeSet::from([grabbed.to_string()]);
        }
        let start: Vec<(String, Pose)> = refs
            .iter()
            .filter_map(|r| board.footprints.get(r))
            .filter(|f| !f.locked || f.reference == grabbed)
            .map(|f| (f.reference.clone(), Pose::of(f)))
            .collect();
        let pivot = if start.len() == 1 {
            g.position
        } else {
            let (mut lo, mut hi) = ([f64::INFINITY; 2], [f64::NEG_INFINITY; 2]);
            for f in start.iter().filter_map(|(r, _)| board.footprints.get(r)) {
                let (a, b) = footprint_box(f);
                lo = [lo[0].min(a[0]), lo[1].min(a[1])];
                hi = [hi[0].max(b[0]), hi[1].max(b[1])];
            }
            let c = [(lo[0] + hi[0]) / 2.0, (lo[1] + hi[1]) / 2.0];
            match grid {
                Some(s) if s > 0.0 => [(c[0] / s).round() * s, (c[1] / s).round() * s],
                _ => c,
            }
        };
        let mut start = start;
        let mut stayed = Vec::new();
        if let Some(map) = map {
            let refs: BTreeSet<String> = start.iter().map(|(r, _)| r.clone()).collect();
            for r in placement::followers(board, &map, &refs) {
                match board.footprints.get(&r) {
                    Some(f) if f.locked => stayed.push(r),
                    Some(f) => start.push((r, Pose::of(f))),
                    None => {}
                }
            }
        }
        self.drag = Some(GroupDrag {
            start,
            grabbed: grabbed.to_string(),
            grab: [g.position[0] - press[0], g.position[1] - press[1]],
            pivot,
            offset: [0.0, 0.0],
            turns: 0,
            flipped: false,
            stayed,
        });
        true
    }

    /// Companions of the head board, cached per head seq (SPEC 13.1).
    pub fn companion_map(&mut self) -> &placement::CompanionMap {
        let seq = self.history.latest_seq();
        let cfg = self.router.decoupling();
        if self.companion_cache.as_ref().is_none_or(|(k, _)| *k != seq) {
            let map = placement::companions(&self.history.head().board, &cfg);
            self.companion_cache = Some((seq, map));
        }
        &self.companion_cache.as_ref().expect("just filled").1
    }

    /// Moved decoupling caps that end up too far from their pins: `(cap,
    /// owner, distance)`. A warning, never a refusal (SPEC 13.3).
    pub fn decoupling_warnings(&self, moved: &[Footprint]) -> Vec<(String, String, f64)> {
        let Some((_, map)) = self.companion_cache.as_ref() else { return Vec::new() };
        placement::decoupling_far(&self.history.head().board, map, &self.router.decoupling(), moved)
    }

    /// `moves` plus the companions and group members of the moved parts,
    /// each given its part's rigid transform, and the locked ones that stay.
    pub fn with_followers(&mut self, moves: Vec<(String, Pose)>) -> (Vec<(String, Pose)>, Vec<String>) {
        if !self.move_companions {
            return (moves, Vec::new());
        }
        let map = self.companion_map().clone();
        let board = &self.history.head().board;
        let refs: BTreeSet<String> = moves.iter().map(|(r, _)| r.clone()).collect();
        let mut out = moves.clone();
        let mut stayed = Vec::new();
        for r in placement::followers(board, &map, &refs) {
            let Some(f) = board.footprints.get(&r) else { continue };
            if f.locked {
                stayed.push(r);
                continue;
            }
            // Follow the owner when it moved, else the first moved group member.
            let lead = map
                .owner_of
                .get(&r)
                .and_then(|o| moves.iter().find(|(m, _)| m == o))
                .or_else(|| moves.iter().find(|(m, _)| board.footprints.get(m).is_some_and(|mf| mf.group.is_some() && mf.group == f.group)));
            let Some((lead_ref, to)) = lead else { continue };
            let Some(lf) = board.footprints.get(lead_ref) else { continue };
            let p = placement::follow_pose(placement::PartPose::of(lf), (*to).into(), placement::PartPose::of(f));
            out.push((r, p.into()));
        }
        (out, stayed)
    }

    /// The dragged parts where they would land, for the preview.
    pub fn drag_preview(&self) -> Vec<Footprint> {
        let Some(d) = self.drag.as_ref() else { return Vec::new() };
        let board = &self.history.head().board;
        d.poses()
            .into_iter()
            .filter_map(|(r, p)| board.footprints.get(&r).map(|f| placed(f, p.position, p.rotation_deg, p.layer)))
            .collect()
    }

    /// Placement issues of parts at new poses, checked against the parts
    /// not among them; only parts with issues are listed.
    pub fn placement_issues(&self, moved: &[Footprint]) -> Vec<(String, Vec<PlacementIssue>)> {
        let board = &self.history.head().board;
        let ignore: BTreeSet<String> = moved.iter().map(|f| f.reference.clone()).collect();
        moved
            .iter()
            .map(|f| (f.reference.clone(), placement::check_placement(board, f, &ignore)))
            .filter(|(_, i)| !i.is_empty())
            .collect()
    }

    pub fn rotate_drag(&mut self) {
        if let Some(d) = &mut self.drag {
            d.rotate();
        }
    }

    /// Flip to the other side, mirrored left to right about the pivot.
    pub fn flip_drag(&mut self) {
        if let Some(d) = &mut self.drag {
            d.flip();
        }
    }

    /// Publish the gesture's end poses (if they changed) and reroute.
    pub fn finish_drag(&mut self, time: f64) {
        let Some(d) = self.drag.take() else { return };
        if self.move_parts(time, d.poses()) {
            self.notice_stayed(time, &d.stayed);
        }
    }

    fn notice_stayed(&mut self, time: f64, stayed: &[String]) {
        for r in stayed {
            self.notice(time, format!("{r} is locked and stayed"), false);
        }
    }

    /// Rotate (R) or flip (F) the selected parts in place.
    pub fn turn_selected(&mut self, time: f64, flip: bool, grid: Option<f64>, alone: bool) {
        let parts = self.selected_parts();
        let Some(r) = self.selection.footprint.clone().or_else(|| parts.iter().next().cloned()) else { return };
        let Some(at) = self.history.head().board.footprints.get(&r).map(|f| f.position) else { return };
        if !self.can_move_parts() || !self.begin_drag(&r, at, grid, alone) {
            return;
        }
        if flip { self.flip_drag() } else { self.rotate_drag() }
        self.finish_drag(time);
    }

    /// Move one part, checked and undoable like a drag.
    /// Its companions go with it while **Move companions** is on.
    pub fn move_footprint(&mut self, time: f64, reference: &str, position: [f64; 2], rotation_deg: f64, layer: LayerId) {
        self.move_with_followers(time, vec![(reference.to_string(), Pose { position, rotation_deg, layer })]);
    }

    /// A move of these parts and their followers (SPEC 13.2).
    pub fn move_with_followers(&mut self, time: f64, moves: Vec<(String, Pose)>) -> bool {
        let (moves, stayed) = self.with_followers(moves);
        let ok = self.move_parts(time, moves);
        if ok {
            self.notice_stayed(time, &stayed);
        }
        ok
    }

    /// A viewer move: checked, published, rerouted and put on the undo
    /// stack. Returns whether anything moved.
    pub fn move_parts(&mut self, time: f64, moves: Vec<(String, Pose)>) -> bool {
        match self.apply_moves(time, moves, true) {
            Some(rec) => {
                self.push_undo(UndoEntry::Move(rec));
                true
            }
            None => false,
        }
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty() && self.can_move_parts()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty() && self.can_move_parts()
    }

    /// Put the parts of the last gesture back where they were, or take a
    /// routed connection out again. A route whose copper has partly gone
    /// is dropped instead.
    pub fn undo(&mut self, time: f64) {
        if !self.can_move_parts() || self.router_running() {
            return;
        }
        let Some(e) = self.undo.pop() else { return };
        match &e {
            UndoEntry::Move(rec) => {
                let back = rec.parts.iter().map(|(r, from, _)| (r.clone(), *from)).collect();
                self.apply_moves(time, back, false);
            }
            UndoEntry::Route(rec) => {
                if !self.undo_route(time, rec) {
                    return;
                }
            }
        }
        self.redo.push(e);
    }

    /// Make the last undone action again.
    pub fn redo(&mut self, time: f64) {
        if !self.can_move_parts() || self.router_running() {
            return;
        }
        let Some(e) = self.redo.pop() else { return };
        match &e {
            UndoEntry::Move(rec) => {
                let again = rec.parts.iter().map(|(r, _, to)| (r.clone(), *to)).collect();
                self.apply_moves(time, again, false);
            }
            UndoEntry::Route(rec) => {
                if !self.redo_route(time, rec) {
                    return;
                }
            }
        }
        self.undo.push(e);
    }

    /// Clear the undo stacks when a different board is loaded.
    fn sync_undo(&mut self) {
        let loaded = self.history.head().meta.loaded_seq;
        if loaded != self.undo_loaded {
            self.undo_loaded = loaded;
            self.undo.clear();
            self.redo.clear();
        }
    }

    /// Publish `FootprintMoved` for each part that changes, then one reroute
    /// of the signal nets on their pads: with the embedded router, or by
    /// asking the bridge (whose sync daemon, if running, moves the parts in
    /// KiCad too). `checked`: refuse moves with placement issues (unless
    /// overlaps are allowed; locked parts are always refused).
    fn apply_moves(&mut self, time: f64, moves: Vec<(String, Pose)>, checked: bool) -> Option<MoveRecord> {
        if !self.can_move_parts() {
            return None;
        }
        let power = self.router.route_power_nets;
        let (parts, fps, nets, vacated) = {
            let board = &self.history.head().board;
            let mut parts = Vec::new();
            let mut fps = Vec::new();
            let mut nets: BTreeMap<NetId, String> = BTreeMap::new();
            let mut vacated: Vec<Pad> = Vec::new();
            for (r, to) in moves {
                let Some(fp) = board.footprints.get(&r) else { continue };
                let from = Pose::of(fp);
                if from.same(&to) {
                    continue;
                }
                for p in fp.pads.iter().filter(|p| p.net_id != 0) {
                    if let Some(n) = board.net_name(p.net_id) {
                        if !n.is_empty() && (power || !pcb_core::is_power_net_name(n)) {
                            nets.insert(p.net_id, n.to_string());
                        }
                    }
                }
                vacated.extend(fp.pads.iter().filter(|p| p.net_id != 0).cloned());
                fps.push(placed(fp, to.position, to.rotation_deg, to.layer));
                parts.push((r, from, to));
            }
            (parts, fps, nets, vacated)
        };
        if parts.is_empty() {
            return None;
        }
        if checked {
            let issues = self.placement_issues(&fps);
            if !issues.is_empty() {
                let text = issues
                    .iter()
                    .map(|(r, i)| format!("{r} {}", PlacementIssue::describe(i)))
                    .collect::<Vec<_>>()
                    .join("; ");
                let locked = issues.iter().any(|(_, i)| i.contains(&PlacementIssue::Locked));
                if locked || !self.allow_overlaps {
                    self.notice(time, format!("Move refused: {text}"), true);
                    return None;
                }
                self.notice(time, format!("Warning: {text}"), false);
            }
        }
        for (r, _, to) in &parts {
            self.emit(
                time,
                BoardEvent::FootprintMoved {
                    reference: r.clone(),
                    x_mm: to.position[0],
                    y_mm: to.position[1],
                    rotation_deg: to.rotation_deg,
                    layer: to.layer,
                },
            );
        }
        let names: Vec<&str> = parts.iter().map(|(r, _, _)| r.as_str()).collect();
        let what = names.join(", ");
        self.reroute_moved(time, nets, vacated, &what);
        Some(MoveRecord { parts })
    }

    /// Publish an event as the viewer: into the embedded history, or to the
    /// bridge.
    pub fn emit(&mut self, time: f64, event: BoardEvent) {
        match self.mode {
            SourceMode::Embedded => self.publish(time, EventSource::EmbeddedRouter, event),
            SourceMode::Remote => {
                if self.bridge_connected() {
                    self.send(WsClientMessage::PublishEvent { source: EventSource::EmbeddedRouter, event });
                }
            }
        }
    }

    /// Reroute the nets of moved parts, and fan their plane-net pads out to
    /// the planes again (`vacated`: their pads where they were).
    fn reroute_moved(&mut self, time: f64, nets: BTreeMap<NetId, String>, vacated: Vec<Pad>, what: &str) {
        if nets.is_empty() && vacated.is_empty() {
            self.notice(time, format!("Moved {what}; no signal nets to reroute"), false);
            if self.mode == SourceMode::Embedded {
                self.refill_zones(time, false);
            }
            return;
        }
        let keep = self.router.keep_valid_copper;
        match self.mode {
            SourceMode::Embedded => {
                // A run already going is restarted with these nets added,
                // so a quick second move doesn't drop the first reroute.
                let mine: BTreeSet<NetId> = nets.keys().copied().collect();
                let merged = match self.live.as_ref().map(|l| l.nets.clone()) {
                    Some(None) => None,
                    Some(Some(prev)) => Some(prev.union(&mine).copied().collect()),
                    None => Some(mine),
                };
                let mut all = self.live.as_ref().map(|l| l.vacated.clone()).unwrap_or_default();
                all.extend(vacated);
                self.spawn_router(time, merged, keep, None, all);
            }
            SourceMode::Remote => {
                let mut options = self.router.to_options();
                options.keep_valid_copper = Some(keep);
                options.vacated_pads = Some(vacated);
                self.bridge_command(BridgeCommand::RerouteNets {
                    net_names: nets.into_values().collect(),
                    options: Some(options),
                });
            }
        }
    }

    // ----- locks -----------------------------------------------------------

    /// What Lock/Unlock acts on: the selected parts; else the selected
    /// track or via; else every track and via of the selected net.
    pub fn lock_targets(&self) -> (Vec<ItemId>, Vec<ItemId>, Vec<String>) {
        let b = &self.history.state().board;
        let parts = self.selected_parts();
        if !parts.is_empty() {
            return (Vec::new(), Vec::new(), parts.into_iter().filter(|r| b.footprints.contains_key(r)).collect());
        }
        match self.selection.item {
            Some(SpatialItem::Segment(id)) => return (vec![id], Vec::new(), Vec::new()),
            Some(SpatialItem::Via(id)) => return (Vec::new(), vec![id], Vec::new()),
            _ => {}
        }
        let Some(net) = self.selection.net else { return Default::default() };
        (
            b.segments.values().filter(|s| s.net_id == net).map(|s| s.id).collect(),
            b.vias.values().filter(|v| v.net_id == net).map(|v| v.id).collect(),
            Vec::new(),
        )
    }

    /// `Some(true)` when every lock target is locked, `None` when there are none.
    pub fn targets_locked(&self) -> Option<bool> {
        let b = &self.history.state().board;
        let (segs, vias, fps) = self.lock_targets();
        let flags: Vec<bool> = segs
            .iter()
            .filter_map(|i| b.segments.get(i).map(|s| s.locked))
            .chain(vias.iter().filter_map(|i| b.vias.get(i).map(|v| v.locked)))
            .chain(fps.iter().filter_map(|r| b.footprints.get(r).map(|f| f.locked)))
            .collect();
        (!flags.is_empty()).then(|| flags.iter().all(|l| *l))
    }

    pub fn set_locked(&mut self, time: f64, locked: bool) {
        let (segments, vias, footprints) = self.lock_targets();
        if segments.is_empty() && vias.is_empty() && footprints.is_empty() {
            return;
        }
        self.emit(time, BoardEvent::ItemsLocked { segments, vias, footprints, locked });
    }

    // ----- DRC -------------------------------------------------------------

    /// Check the whole board and publish `DrcReported`: on the bridge, or
    /// in the background (a thread, or a worker on the web).
    pub fn run_drc(&mut self, time: f64) {
        match self.mode {
            SourceMode::Remote => {
                let options = Some(self.router.to_options());
                self.bridge_command(BridgeCommand::RunDrc { options });
            }
            SourceMode::Embedded => {
                let board = self.history.head().board.clone();
                let mut cfg = self.router.route_config();
                cfg.part_rules = self.part_rules().to_vec();
                self.drc_job = Some(crate::jobs::drc(board, cfg, self.egui_ctx.clone()));
                self.notice(time, "DRC started", false);
            }
        }
    }

    pub fn drc_running(&self) -> bool {
        self.drc_job.is_some()
    }

    fn publish_drc(&mut self, time: f64, markers: Vec<DrcMarker>) {
        let n = markers.len();
        self.publish(time, EventSource::EmbeddedRouter, BoardEvent::DrcReported { stage_id: None, markers });
        self.notice(time, format!("DRC: {n} marker(s)"), false);
    }

    fn pump_drc(&mut self, time: f64) {
        let Some(job) = self.drc_job.as_mut() else { return };
        match job.poll() {
            Poll::Pending => {}
            Poll::Ready(markers) => {
                self.drc_job = None;
                self.publish_drc(time, markers);
            }
            Poll::Failed(why) => {
                self.drc_job = None;
                self.notice(time, format!("DRC failed: {why}"), true);
            }
        }
    }

    /// DRC markers at the cursor.
    pub fn drc_markers(&self) -> &[DrcMarker] {
        self.history.state().meta.drc.as_ref().map_or(&[], |(_, m)| m.as_slice())
    }

    // ----- suggestions -----------------------------------------------------

    pub fn pending_suggestions(&self) -> Vec<SuggestionState> {
        let mut v: Vec<SuggestionState> = self
            .history
            .state()
            .meta
            .suggestions
            .values()
            .filter(|s| s.status == SuggestionStatus::Pending)
            .cloned()
            .collect();
        v.sort_by_key(|s| s.seq);
        v
    }

    /// The suggestion drawn on the board: the one picked in a list, or else
    /// the first one for the selected part. None draws none.
    pub fn shown_suggestion(&self) -> Option<SuggestionState> {
        let pending = self.pending_suggestions();
        if let Some(id) = &self.shown_suggestion {
            if let Some(s) = pending.iter().find(|s| &s.id == id) {
                return Some(s.clone());
            }
        }
        let part = self.selection.footprint.as_ref()?;
        pending.into_iter().find(|s| &s.reference == part)
    }

    /// Show `id` on the board and bring it and its part into view; showing
    /// it again hides it.
    pub fn show_suggestion(&mut self, id: &str) {
        if self.shown_suggestion.as_deref() == Some(id) {
            self.shown_suggestion = None;
            return;
        }
        let Some(s) = self.pending_suggestions().into_iter().find(|s| s.id == id) else { return };
        let from = self.history.state().board.footprints.get(&s.reference).map_or([s.x_mm, s.y_mm], |f| f.position);
        let lo = [from[0].min(s.x_mm) - 3.0, from[1].min(s.y_mm) - 3.0];
        let hi = [from[0].max(s.x_mm) + 3.0, from[1].max(s.y_mm) + 3.0];
        self.focus = Some(Focus { lo, hi, keep_zoom: true });
        self.shown_suggestion = Some(id.to_string());
    }

    /// Accept (a checked, undoable viewer move) or reject a suggestion.
    pub fn resolve_suggestion(&mut self, time: f64, id: &str, accept: bool) {
        let Some(s) = self.history.head().meta.suggestions.get(id).cloned() else { return };
        if !self.can_move_parts() {
            return;
        }
        if accept {
            let pose = Pose { position: [s.x_mm, s.y_mm], rotation_deg: s.rotation_deg, layer: s.layer };
            let moved = self.history.head().board.footprints.get(&s.reference).is_some_and(|f| !Pose::of(f).same(&pose));
            if moved && !self.move_with_followers(time, vec![(s.reference.clone(), pose)]) {
                return;
            }
        }
        // Resolving the shown one moves on to the next, in order.
        let next = (self.shown_suggestion.as_deref() == Some(id)).then(|| {
            let pending = self.pending_suggestions();
            let at = pending.iter().position(|p| p.id == id).unwrap_or(0);
            pending.into_iter().nth(at + 1).map(|p| p.id)
        });
        self.emit(time, BoardEvent::PlacementSuggestionResolved { id: id.to_string(), accepted: accept });
        if let Some(next) = next {
            self.shown_suggestion = None;
            if let Some(n) = next {
                self.show_suggestion(&n);
            }
        }
    }

    pub fn resolve_all(&mut self, time: f64, accept: bool) {
        for s in self.pending_suggestions() {
            self.resolve_suggestion(time, &s.id, accept);
        }
    }

    // ----- score and reroute report ----------------------------------------

    /// The placement score at the cursor, and the index the drag preview
    /// scores against.
    pub fn score_index(&mut self) -> &ScoreIndex {
        let m = &self.history.state().meta;
        let key = (m.loaded_seq, m.footprint_seq.values().copied().max());
        if self.score_cache.as_ref().is_none_or(|(k, _)| *k != key) {
            let ix = ScoreIndex::build(&self.history.state().board);
            self.score_cache = Some((key, ix));
        }
        &self.score_cache.as_ref().expect("filled above").1
    }

    /// The score now and, during a drag, with the ghosts applied.
    pub fn scores(&mut self) -> (PlacementScore, Option<PlacementScore>) {
        let moved = self.drag_preview();
        let _ = self.score_index();
        let ix = &self.score_cache.as_ref().expect("filled above").1;
        let during = (!moved.is_empty()).then(|| ix.with_moved(&self.history.head().board, &moved));
        (ix.score, during)
    }

    /// Before/after metrics of the latest stage completed at or before the
    /// cursor (SPEC 11.5).
    pub fn last_reroute(&mut self) -> Option<RerouteReport> {
        let (stage, done) = self
            .history
            .state()
            .meta
            .stages
            .iter()
            .rev()
            .find_map(|s| s.completed.as_ref().map(|c| (s.clone(), c.completed_seq)))?;
        let key = (stage.started_seq, done);
        if let Some((k, r)) = &self.report_cache {
            if *k == key {
                return Some(r.clone());
            }
        }
        let before = route_metrics(&self.history.state_at(stage.started_seq.saturating_sub(1)));
        let after = route_metrics(&self.history.state_at(done));
        let mut moved: Vec<String> = Vec::new();
        let mut seq = stage.started_seq;
        while seq > self.history.first_seq() {
            seq -= 1;
            let Some(env) = self.history.event(seq) else { break };
            match &env.event {
                BoardEvent::FootprintMoved { reference, .. } => {
                    if !moved.contains(reference) {
                        moved.insert(0, reference.clone());
                    }
                }
                BoardEvent::StageStarted { .. } | BoardEvent::StageCompleted { .. } | BoardEvent::BoardLoaded(_) => break,
                _ => {}
            }
        }
        let heading = if moved.is_empty() { stage.label.clone() } else { format!("after moving {}", moved.join(", ")) };
        let r = RerouteReport { heading, before, after };
        self.report_cache = Some((key, r.clone()));
        Some(r)
    }

    // ----- find and views --------------------------------------------------

    /// Find a part or net by name (SPEC 11.11); select it and ask the
    /// canvas to bring it into view.
    pub fn find(&mut self, time: f64, text: &str) {
        let q = text.trim().to_lowercase();
        if q.is_empty() {
            return;
        }
        let b = &self.history.state().board;
        let net_matches = |name: &str, exact: bool| {
            let n = name.to_lowercase();
            let short = n.rsplit('/').next().unwrap_or(&n).to_string();
            if exact { n == q || short == q } else { n.starts_with(&q) || short.starts_with(&q) }
        };
        let part = |exact: bool| {
            b.footprints
                .keys()
                .find(|r| if exact { r.to_lowercase() == q } else { r.to_lowercase().starts_with(&q) })
                .cloned()
        };
        let net = |exact: bool| {
            b.nets
                .iter()
                .filter(|(id, n)| **id != 0 && !n.is_empty())
                .find(|(_, n)| net_matches(n, exact))
                .map(|(id, _)| *id)
        };
        enum Hit {
            Part(String),
            Net(NetId),
        }
        let hit = part(true)
            .map(Hit::Part)
            .or_else(|| net(true).map(Hit::Net))
            .or_else(|| part(false).map(Hit::Part))
            .or_else(|| net(false).map(Hit::Net));
        match hit {
            Some(Hit::Part(r)) => {
                let Some(fp) = b.footprints.get(&r) else { return };
                let (lo, hi) = footprint_box(fp);
                self.focus = Some(Focus { lo, hi, keep_zoom: true });
                self.select_part(&r);
            }
            Some(Hit::Net(n)) => {
                let pts: Vec<[f64; 2]> = b
                    .pads()
                    .filter(|p| p.net_id == n)
                    .map(|p| p.position)
                    .chain(b.segments.values().filter(|s| s.net_id == n).flat_map(|s| [s.start, s.end]))
                    .chain(b.vias.values().filter(|v| v.net_id == n).map(|v| v.position))
                    .collect();
                if let Some(first) = pts.first() {
                    let lo = pts.iter().fold(*first, |m, q| [m[0].min(q[0]), m[1].min(q[1])]);
                    let hi = pts.iter().fold(*first, |m, q| [m[0].max(q[0]), m[1].max(q[1])]);
                    self.focus = Some(Focus { lo, hi, keep_zoom: false });
                }
                self.selection = Selection { net: Some(n), ..Selection::default() };
            }
            None => self.notice(time, format!("Nothing called \"{}\"", text.trim()), true),
        }
    }

    /// Bottom view on or off; the active layer follows the side shown.
    pub fn set_bottom_view(&mut self, on: bool) {
        if self.bottom_view != on {
            self.bottom_view = on;
            self.layers.active = if on { LayerId::BCu } else { LayerId::FCu };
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
                    sel.footprints.insert(p.footprint_ref.clone());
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
    fn the_bridge_is_looked_for_beside_local_servers_only() {
        for local in ["localhost", "127.0.0.1", "192.168.1.20", "[::1]", "mypc", "desk.local", "nas.home.arpa", "box.tail1234.ts.net"] {
            assert_eq!(local_bridge_host(local).as_deref(), Some(local), "{local}");
        }
        for public in ["pmwray.github.io", "pcb-live.pages.dev", "example.com", ""] {
            assert_eq!(local_bridge_host(public), None, "{public}");
        }
    }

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

        st.allow_overlaps = true;
        assert!(st.begin_drag(&reference, fp.position, None, true));
        st.rotate_drag();
        st.drag.as_mut().unwrap().drag_to(target);
        let ghost = st.drag_preview();
        assert_eq!(ghost[0].position, target);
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

    fn quiet() -> ViewerState {
        let mut st = ViewerState::new(Persisted::default(), None);
        st.stop_router();
        st
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn opening_a_board_file_replaces_the_board() {
        let mut st = ViewerState::new(Persisted::default(), None);
        assert!(st.live.is_some(), "the demo is routing");
        let mut board = pcb_core::DemoBoardGenerator::new().board();
        board.footprints.retain(|r, _| r.starts_with('U'));
        let parts = board.footprints.len();
        let dir = std::env::temp_dir().join(format!("pcb-viewer-open-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tiny.kicad_pcb");
        std::fs::write(&path, pcb_core::write_kicad_pcb(&board)).unwrap();

        st.open_path(1.0, &path);
        assert_eq!(st.loading().as_deref(), Some("Opening…"));
        for i in 0..2000 {
            st.pump(1.0 + i as f64 * 0.01);
            if st.load_job.is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(st.load_job.is_none(), "read in time");
        assert!(st.live.is_none(), "the demo route stopped");
        assert_eq!(st.history.head().board.footprints.len(), parts);
        assert_eq!(st.history.events.last().map(|e| e.source), Some(EventSource::LocalFile));
        assert!(st.notices.iter().any(|n| n.text.starts_with("Opened tiny")));

        st.open_file(2.0, OpenedFile { name: "junk".into(), text: "not a board".into() });
        for i in 0..2000 {
            st.pump(2.0 + i as f64 * 0.01);
            if st.load_job.is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(st.notices.last().is_some_and(|n| n.error && n.text.starts_with("Cannot open junk")));
        assert_eq!(st.history.head().board.footprints.len(), parts, "a bad file changes nothing");
    }

    #[test]
    fn group_turns_and_flips_about_the_pivot() {
        let p = |x: f64, y: f64, r: f64| Pose { position: [x, y], rotation_deg: r, layer: LayerId::FCu };
        let mut d = GroupDrag {
            start: vec![("A".into(), p(11.0, 10.0, 0.0)), ("B".into(), p(10.0, 12.0, 90.0))],
            grabbed: "A".into(),
            grab: [0.0, 0.0],
            pivot: [10.0, 10.0],
            offset: [0.0, 0.0],
            turns: 0,
            flipped: false,
            stayed: vec![],
        };
        d.rotate();
        let a = d.pose(&d.start[0].1);
        assert!((a.position[0] - 10.0).abs() < 1e-9 && (a.position[1] - 9.0).abs() < 1e-9, "(1,0) turns to (0,-1)");
        assert_eq!(a.rotation_deg, 90.0);
        // Flip after one turn: same as a flip, then three turns.
        d.flip();
        assert!(d.flipped && d.turns == 3);
        let a = d.pose(&d.start[0].1);
        assert_eq!(a.layer, LayerId::BCu);
        // Mirrored to (-1, 0), then (0,-1)→… three turns of (-1,0): (0,1),(1,0),(0,-1).
        assert!((a.position[0] - 10.0).abs() < 1e-9 && (a.position[1] - 9.0).abs() < 1e-9);
        // Dragging keeps the grabbed part on the pointer.
        d.drag_to([20.0, 20.0]);
        assert_eq!(d.grabbed_pose().unwrap().position, [20.0, 20.0]);
        let b = d.pose(&d.start[1].1);
        let gap = |q: Pose, r: Pose| pcb_core::geometry::dist(q.position, r.position);
        assert!((gap(d.grabbed_pose().unwrap(), b) - gap(d.start[0].1, d.start[1].1)).abs() < 1e-9, "rigid");
    }

    #[test]
    fn undo_redo_and_refused_overlaps() {
        let mut st = quiet();
        let board = st.history.head().board.clone();
        let mut fps = board.footprints.values().filter(|f| !f.pads.is_empty());
        let (a, b) = (fps.next().unwrap().clone(), fps.next().unwrap().clone());

        // Dropping A on top of B is refused while overlaps are not allowed.
        let seq = st.history.latest_seq();
        assert!(!st.move_parts(1.0, vec![(a.reference.clone(), Pose { position: b.position, ..Pose::of(&b) })]));
        assert_eq!(st.history.latest_seq(), seq);
        assert!(st.notices.last().unwrap().error);

        st.allow_overlaps = true;
        let to = [a.position[0] + 0.5, a.position[1]];
        st.move_footprint(2.0, &a.reference, to, a.rotation_deg, a.layer);
        st.stop_router();
        assert_eq!(st.history.head().board.footprints[&a.reference].position, to);
        assert_eq!(st.undo.len(), 1);
        st.undo(3.0);
        st.stop_router();
        assert_eq!(st.history.head().board.footprints[&a.reference].position, a.position);
        assert!(st.can_redo());
        st.redo(4.0);
        st.stop_router();
        assert_eq!(st.history.head().board.footprints[&a.reference].position, to);
        assert!(!st.can_redo());

        // A new board clears the stacks.
        st.publish(5.0, EventSource::DemoGenerator, DemoPlayer::board_event());
        assert!(st.undo.is_empty() && st.redo.is_empty());
    }

    /// U1 (four pads, one on +3V3) at (10, 10) on F.Cu, and its cap C1 on
    /// B.Cu under its +3V3 pin.
    fn companion_board() -> pcb_core::BoardSnapshot {
        use pcb_core::{Footprint, Pad, PadShape};
        let pad = |r: &str, n: &str, net: NetId, at: [f64; 2], layer: LayerId| Pad {
            id: pcb_core::ids::fnv1a64(&format!("{r}.{n}")),
            footprint_ref: r.into(),
            pad_number: n.into(),
            net_id: net,
            local_position: at,
            local_rotation_deg: 0.0,
            position: [0.0; 2],
            size_mm: [0.5, 0.5],
            rotation_deg: 0.0,
            shape: PadShape::Rect,
            layers: vec![layer],
            pin_function: String::new(),
        };
        let fp = |r: &str, at: [f64; 2], layer: LayerId, pads: Vec<Pad>| {
            let mut f = Footprint {
                reference: r.into(),
                kicad_uuid: None,
                value: "x".into(),
                position: at,
                rotation_deg: 0.0,
                layer,
                pads,
                graphics: vec![],
                locked: false,
                group: None,
            };
            f.recompute_pads();
            f
        };
        let mut b = pcb_core::BoardSnapshot { board_name: "companions".into(), ..Default::default() };
        for (id, n) in [(1, "GND"), (2, "+3V3"), (3, "/A"), (4, "/B")] {
            b.nets.insert(id, n.into());
        }
        let f = LayerId::FCu;
        let u1 = fp("U1", [10.0, 10.0], f, vec![pad("U1", "1", 2, [-1.0, 0.0], f), pad("U1", "2", 1, [1.0, 0.0], f), pad("U1", "3", 3, [0.0, 1.0], f), pad("U1", "4", 4, [0.0, -1.0], f)]);
        let k = LayerId::BCu;
        let c1 = fp("C1", [9.0, 11.5], k, vec![pad("C1", "1", 2, [0.0, -0.5], k), pad("C1", "2", 1, [0.0, 0.5], k)]);
        b.footprints.insert("U1".into(), u1);
        b.footprints.insert("C1".into(), c1);
        b
    }

    fn companion_state() -> ViewerState {
        let mut st = quiet();
        st.publish(1.0, EventSource::DemoGenerator, BoardEvent::BoardLoaded(companion_board()));
        st.allow_overlaps = true;
        st
    }

    fn pin_distance(st: &ViewerState) -> f64 {
        let b = &st.history.head().board;
        pcb_core::geometry::dist(b.footprints["U1"].pads[0].position, b.footprints["C1"].pads[0].position)
    }

    #[test]
    fn dragging_a_part_takes_its_companions() {
        let mut st = companion_state();
        let d0 = pin_distance(&st);
        assert!(st.begin_drag("U1", [10.0, 10.0], None, false));
        st.drag.as_mut().unwrap().drag_to([30.0, 20.0]);
        assert_eq!(st.drag_preview().len(), 2, "the cap is a ghost too");
        st.finish_drag(2.0);
        st.stop_router();
        let b = &st.history.head().board;
        assert_eq!(b.footprints["U1"].position, [30.0, 20.0]);
        assert_eq!(b.footprints["C1"].position, [29.0, 21.5]);
        assert_eq!(b.footprints["C1"].layer, LayerId::BCu);
        assert!((pin_distance(&st) - d0).abs() < 1e-9);
        // One undo entry puts both back.
        st.undo(3.0);
        st.stop_router();
        assert_eq!(st.history.head().board.footprints["C1"].position, [9.0, 11.5]);
    }

    #[test]
    fn alt_moves_the_part_alone_and_locked_companions_stay() {
        let mut st = companion_state();
        assert!(st.begin_drag("U1", [10.0, 10.0], None, true));
        assert_eq!(st.drag_preview().len(), 1);
        st.drag = None;

        st.select_part("C1");
        st.set_locked(2.0, true);
        st.select_part("U1");
        st.move_footprint(3.0, "U1", [20.0, 10.0], 0.0, LayerId::FCu);
        st.stop_router();
        assert_eq!(st.history.head().board.footprints["C1"].position, [9.0, 11.5]);
        assert!(st.notices.iter().any(|n| n.text == "C1 is locked and stayed"));
    }

    #[test]
    fn flipping_a_part_brings_its_bottom_cap_to_the_top() {
        let mut st = companion_state();
        let d0 = pin_distance(&st);
        st.select_part("U1");
        st.turn_selected(2.0, true, None, false);
        st.stop_router();
        let b = &st.history.head().board;
        assert_eq!(b.footprints["U1"].layer, LayerId::BCu);
        assert_eq!(b.footprints["C1"].layer, LayerId::FCu);
        assert!((pin_distance(&st) - d0).abs() < 1e-9);
    }

    #[test]
    fn locked_parts_cannot_move_and_locks_toggle() {
        let mut st = quiet();
        st.allow_overlaps = true;
        let fp = st.history.head().board.footprints.values().next().unwrap().clone();
        st.select_part(&fp.reference);
        assert_eq!(st.targets_locked(), Some(false));
        st.set_locked(1.0, true);
        assert_eq!(st.targets_locked(), Some(true));
        assert!(!st.move_parts(2.0, vec![(fp.reference.clone(), Pose { position: [fp.position[0] + 1.0, fp.position[1]], ..Pose::of(&fp) })]));
        st.set_locked(3.0, false);
        assert!(!st.history.head().board.footprints[&fp.reference].locked);
    }

    #[test]
    fn box_select_find_and_suggestions() {
        let mut st = quiet();
        st.allow_overlaps = true;
        let board = st.history.head().board.clone();
        let (lo, hi) = board.bounds().unwrap();
        st.select_box([lo[0] - 1.0, lo[1] - 1.0], [hi[0] + 1.0, hi[1] + 1.0], false);
        assert_eq!(st.selected_parts().len(), board.footprints.len());

        let r = board.footprints.keys().next().unwrap().clone();
        st.find(1.0, &r.to_lowercase());
        assert_eq!(st.selection.footprint.as_deref(), Some(r.as_str()));
        assert!(st.focus.is_some());
        st.find(1.0, "no-such-thing");
        assert!(st.notices.last().unwrap().error);

        let fp = &board.footprints[&r];
        st.publish(
            2.0,
            EventSource::ClaudeCode,
            BoardEvent::PlacementSuggested {
                id: "s1".into(),
                reference: r.clone(),
                x_mm: fp.position[0] + 1.0,
                y_mm: fp.position[1],
                rotation_deg: fp.rotation_deg,
                layer: fp.layer,
                reason: "shorter wires".into(),
            },
        );
        assert_eq!(st.pending_suggestions().len(), 1);
        st.resolve_suggestion(3.0, "s1", true);
        st.stop_router();
        assert!(st.pending_suggestions().is_empty());
        assert_eq!(st.history.head().board.footprints[&r].position[0], fp.position[0] + 1.0);
        assert_eq!(st.undo.len(), 1, "an accepted suggestion is one undo entry");

        // Score: the cached index matches a rebuild.
        let (now, during) = st.scores();
        assert!(during.is_none());
        assert_eq!(now, ScoreIndex::build(&st.history.head().board).score);
    }

    #[test]
    fn one_suggestion_is_shown_at_a_time_and_resolving_it_shows_the_next() {
        let mut st = quiet();
        st.allow_overlaps = true;
        let board = st.history.head().board.clone();
        let refs: Vec<String> = board.footprints.keys().take(3).cloned().collect();
        for (k, r) in refs.iter().enumerate() {
            let fp = &board.footprints[r];
            st.publish(
                1.0 + k as f64,
                EventSource::ClaudeCode,
                BoardEvent::PlacementSuggested {
                    id: format!("s{k}"),
                    reference: r.clone(),
                    x_mm: fp.position[0] + 0.5,
                    y_mm: fp.position[1],
                    rotation_deg: fp.rotation_deg,
                    layer: fp.layer,
                    reason: "shorter wires".into(),
                },
            );
        }
        assert_eq!(st.pending_suggestions().len(), 3);
        // None shown until one is picked, or its part is selected.
        st.selection = Selection::default();
        assert!(st.shown_suggestion().is_none());
        st.select_part(&refs[2]);
        assert_eq!(st.shown_suggestion().unwrap().id, "s2");
        // Picking one shows it, and brings it into view; picking it again hides it.
        st.show_suggestion("s0");
        assert_eq!(st.shown_suggestion().unwrap().id, "s0");
        assert!(st.focus.is_some());
        st.selection = Selection::default();
        st.show_suggestion("s0");
        assert!(st.shown_suggestion().is_none());
        // Rejecting the shown one moves on to the next.
        st.show_suggestion("s0");
        st.resolve_suggestion(5.0, "s0", false);
        assert_eq!(st.shown_suggestion().unwrap().id, "s1");
        st.resolve_suggestion(6.0, "s1", false);
        assert_eq!(st.shown_suggestion().unwrap().id, "s2");
        st.resolve_suggestion(7.0, "s2", false);
        assert!(st.shown_suggestion().is_none());
    }
}
