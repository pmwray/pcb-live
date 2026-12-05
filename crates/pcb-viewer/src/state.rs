//! Viewer state shared by the dock panels. Board geometry lives only in
//! `BoardHistory`; everything here is presentation or a way to publish
//! events.

use std::collections::{BTreeMap, BTreeSet};

use pcb_core::{
    BoardEvent, BoardHistory, BridgeCommand, EventSource, ItemId, LayerId, NetId, SpatialItem,
    WsClientMessage, WsServerMessage, COPPER_LAYERS,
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

/// Router parameters for the embedded router (used from Milestone 3).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RouterParams {
    pub trace_width_mm: f64,
    pub clearance_mm: f64,
    pub via_diameter_mm: f64,
    pub via_drill_mm: f64,
    pub via_cost: f64,
    /// Emit a `SearchWavefront` every N iterations (0 = off).
    pub wavefront_interval: usize,
}

impl Default for RouterParams {
    fn default() -> Self {
        Self {
            trace_width_mm: 0.2,
            clearance_mm: 0.127,
            via_diameter_mm: 0.6,
            via_drill_mm: 0.3,
            via_cost: 10.0,
            wavefront_interval: 250,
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
            .unwrap_or(true)
    }

    pub fn set_visible(&mut self, l: LayerId, v: bool) {
        if let Some(n) = l.kicad_name() {
            self.visible.insert(n.to_string(), v);
        }
    }
}

/// What the user clicked.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Selection {
    pub item: Option<SpatialItem>,
    pub net: Option<NetId>,
    pub footprint: Option<String>,
    pub annotation: Option<String>,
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
    pub link: Option<WsLink>,
    pub notices: Vec<Notice>,
    /// Remote `ReplayComplete` seq, once received.
    pub replay_complete: Option<u64>,
    /// When (in `ctx` seconds) the current wavefront overlay first showed.
    pub wavefront_seen: Option<(u64, f64)>,
    pub last_time: Option<f64>,
    stats_cache: Option<(u64, BTreeMap<NetId, NetStats>)>,
    pub net_filter: String,
    /// Scroll the event log to the cursor on the next frame.
    pub log_scroll_to_cursor: bool,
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
    pub fn new(p: Persisted) -> Self {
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
            link: None,
            notices: Vec::new(),
            replay_complete: None,
            wavefront_seen: None,
            last_time: None,
            stats_cache: None,
            net_filter: String::new(),
            log_scroll_to_cursor: false,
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

    /// Reset to the demo board and start playing the routing script.
    pub fn start_demo(&mut self, time: f64) {
        self.link = None;
        self.mode = SourceMode::Embedded;
        self.history = BoardHistory::new();
        self.selection = Selection::default();
        self.diff = DiffMode::Off;
        self.follow_live = true;
        self.demo.rewind();
        self.demo.playing = true;
        self.camera.fit_pending = true;
        self.publish(time, EventSource::DemoGenerator, DemoPlayer::board_event());
    }

    pub fn connect(&mut self, ctx: &egui::Context, time: f64) {
        match WsLink::connect(&self.ws_url, ctx) {
            Ok(link) => {
                self.link = Some(link);
                self.mode = SourceMode::Remote;
                self.demo.playing = false;
                self.replay_complete = None;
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
                let due = self.demo.poll(dt);
                for e in due {
                    self.publish(time, EventSource::DemoGenerator, e);
                }
            }
            SourceMode::Remote => {
                let events = self.link.as_mut().map(|l| l.poll()).unwrap_or_default();
                for ev in events {
                    match ev {
                        LinkEvent::Opened => {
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

    pub fn start_route(&mut self, time: f64) {
        match self.mode {
            SourceMode::Embedded => {
                if self.demo.finished() {
                    self.start_demo(time);
                } else {
                    self.demo.playing = true;
                }
            }
            SourceMode::Remote => {
                let nets = self.unrouted_net_names();
                self.send(WsClientMessage::Command(BridgeCommand::RerouteNets { net_names: nets }));
            }
        }
    }

    pub fn toggle_pause(&mut self) {
        self.demo.playing = !self.demo.playing;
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
        for v in b.vias.values() {
            for l in COPPER_LAYERS {
                if v.on_layer(l) {
                    used.insert(l);
                }
            }
        }
        COPPER_LAYERS.into_iter().filter(|l| used.contains(l)).collect()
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
