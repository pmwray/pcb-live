//! Event protocol (SPEC 4.3) and WebSocket wire frames (SPEC 9.4).
//!
//! Every state change is a [`BoardEvent`] inside an [`EventEnvelope`].
//! Clients publish with [`WsClientMessage`]; the bridge answers with
//! [`WsServerMessage`].

use serde::{Deserialize, Serialize};

use crate::model::{BoardSnapshot, ItemId, LayerId, NetId, Pad, TrackSegment, Via, Zone};
use crate::rules::{DrcMarker, NetClass};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EventSource {
    EmbeddedRouter,
    KiCad10Ipc,
    ClaudeCode,
    DemoGenerator,
    /// A `.kicad_pcb` file opened in the viewer.
    LocalFile,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Severity {
    Info,
    Warning,
    Error,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventEnvelope {
    pub seq: u64, // Strictly monotonic (1, 2, 3...) assigned by BoardHistory or pcb-bridge
    pub timestamp_ms: u64,
    pub source: EventSource,
    pub event: BoardEvent,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum BoardEvent {
    BoardLoaded(BoardSnapshot),

    StageStarted {
        stage_id: String,
        label: String,
        metadata: serde_json::Value,
    },
    StageCompleted {
        stage_id: String,
        routed_nets: usize,
        unrouted_nets: usize,
        drc_violations: usize,
    },

    FootprintMoved {
        reference: String,
        x_mm: f64,
        y_mm: f64,
        rotation_deg: f64,
        layer: LayerId,
    },

    /// Removes every track segment and via on the net. A rip-up is sent as
    /// this one event, not as a run of `SegmentRemoved`/`ViaRemoved`.
    NetRippedUp {
        net_id: NetId,
        net_name: String,
    },
    /// Adds a segment, or replaces the one with the same `id`.
    SegmentAdded(TrackSegment),
    SegmentRemoved {
        segment_id: ItemId,
    },
    /// Adds a via, or replaces the one with the same `id`.
    ViaPlaced(Via),
    ViaRemoved {
        via_id: ItemId,
    },

    SearchWavefront {
        net_id: NetId,
        layer: LayerId,
        explored_cells: Vec<[f32; 2]>,
        active_path: Vec<[f32; 2]>,
    },

    AnnotationAdded {
        id: String,
        x_mm: f64,
        y_mm: f64,
        text: String,
        severity: Severity,
    },
    AnnotationCleared {
        id: Option<String>, // None clears all annotations
    },

    /// KiCad refilled its zones (SPEC 10.3): each listed zone replaces the
    /// zone with the same `id`, or is added. Zones not listed are unchanged.
    ZonesRefilled {
        zones: Vec<Zone>,
    },

    /// Set or clear the lock on tracks, vias and footprints (SPEC 11.7).
    ItemsLocked {
        #[serde(default)]
        segments: Vec<ItemId>,
        #[serde(default)]
        vias: Vec<ItemId>,
        #[serde(default)]
        footprints: Vec<String>,
        locked: bool,
    },
    /// The whole board's DRC result (SPEC 11.9).
    DrcReported {
        stage_id: Option<String>,
        markers: Vec<DrcMarker>,
    },
    /// A placement Claude Code proposes (SPEC 11.10). The same `id` again
    /// replaces the earlier one.
    PlacementSuggested {
        id: String,
        reference: String,
        x_mm: f64,
        y_mm: f64,
        rotation_deg: f64,
        layer: LayerId,
        reason: String,
    },
    PlacementSuggestionResolved {
        id: String,
        accepted: bool,
    },
}

impl BoardEvent {
    /// Short variant name, for logs and timeline labels.
    pub fn kind(&self) -> &'static str {
        match self {
            BoardEvent::BoardLoaded(_) => "BoardLoaded",
            BoardEvent::StageStarted { .. } => "StageStarted",
            BoardEvent::StageCompleted { .. } => "StageCompleted",
            BoardEvent::FootprintMoved { .. } => "FootprintMoved",
            BoardEvent::NetRippedUp { .. } => "NetRippedUp",
            BoardEvent::SegmentAdded(_) => "SegmentAdded",
            BoardEvent::SegmentRemoved { .. } => "SegmentRemoved",
            BoardEvent::ViaPlaced(_) => "ViaPlaced",
            BoardEvent::ViaRemoved { .. } => "ViaRemoved",
            BoardEvent::SearchWavefront { .. } => "SearchWavefront",
            BoardEvent::AnnotationAdded { .. } => "AnnotationAdded",
            BoardEvent::AnnotationCleared { .. } => "AnnotationCleared",
            BoardEvent::ZonesRefilled { .. } => "ZonesRefilled",
            BoardEvent::ItemsLocked { .. } => "ItemsLocked",
            BoardEvent::DrcReported { .. } => "DrcReported",
            BoardEvent::PlacementSuggested { .. } => "PlacementSuggested",
            BoardEvent::PlacementSuggestionResolved { .. } => "PlacementSuggestionResolved",
        }
    }

    /// One-line description for the event log.
    pub fn summary(&self) -> String {
        match self {
            BoardEvent::BoardLoaded(b) => format!(
                "BoardLoaded {} ({} footprints, {} nets, {} segments, {} vias)",
                b.board_name,
                b.footprints.len(),
                b.nets.len(),
                b.segments.len(),
                b.vias.len()
            ),
            BoardEvent::StageStarted { stage_id, label, .. } => {
                format!("StageStarted {stage_id}: {label}")
            }
            BoardEvent::StageCompleted {
                stage_id,
                routed_nets,
                unrouted_nets,
                drc_violations,
            } => format!(
                "StageCompleted {stage_id}: {routed_nets} routed, {unrouted_nets} unrouted, {drc_violations} DRC"
            ),
            BoardEvent::FootprintMoved {
                reference,
                x_mm,
                y_mm,
                rotation_deg,
                ..
            } => format!("FootprintMoved {reference} -> ({x_mm:.3}, {y_mm:.3}) @ {rotation_deg}°"),
            BoardEvent::NetRippedUp { net_name, .. } => format!("NetRippedUp {net_name}"),
            BoardEvent::SegmentAdded(s) => format!("SegmentAdded net {} {:?}", s.net_id, s.layer),
            BoardEvent::SegmentRemoved { segment_id } => format!("SegmentRemoved {segment_id:x}"),
            BoardEvent::ViaPlaced(v) => format!("ViaPlaced net {}", v.net_id),
            BoardEvent::ViaRemoved { via_id } => format!("ViaRemoved {via_id:x}"),
            BoardEvent::SearchWavefront {
                net_id,
                explored_cells,
                ..
            } => format!("SearchWavefront net {net_id} ({} cells)", explored_cells.len()),
            BoardEvent::AnnotationAdded { id, text, .. } => format!("Annotation {id}: {text}"),
            BoardEvent::AnnotationCleared { id } => match id {
                Some(id) => format!("AnnotationCleared {id}"),
                None => "AnnotationCleared (all)".to_string(),
            },
            BoardEvent::ZonesRefilled { zones } => format!("ZonesRefilled ({} zones)", zones.len()),
            BoardEvent::ItemsLocked { segments, vias, footprints, locked } => format!(
                "{} {} tracks, {} vias, {} parts",
                if *locked { "Locked" } else { "Unlocked" },
                segments.len(),
                vias.len(),
                footprints.len()
            ),
            BoardEvent::DrcReported { markers, .. } => format!("DrcReported {} markers", markers.len()),
            BoardEvent::PlacementSuggested { id, reference, x_mm, y_mm, rotation_deg, .. } => {
                format!("PlacementSuggested {id}: {reference} -> ({x_mm:.3}, {y_mm:.3}) @ {rotation_deg}°")
            }
            BoardEvent::PlacementSuggestionResolved { id, accepted } => {
                format!("Suggestion {id} {}", if *accepted { "accepted" } else { "rejected" })
            }
        }
    }
}

/// Router settings a client may send with a route request. Unset fields
/// fall back to the bridge's defaults.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RouteOptions {
    pub trace_width_mm: Option<f64>,
    pub clearance_mm: Option<f64>,
    pub via_diameter_mm: Option<f64>,
    pub via_drill_mm: Option<f64>,
    /// Via penalty, in grid steps of detour.
    pub via_cost: Option<f64>,
    /// Copper layers to keep free of tracks.
    pub excluded_layers: Option<Vec<LayerId>>,
    /// Route GND, +3V3 and other power-named nets too.
    pub route_power_nets: Option<bool>,
    /// Emit a `SearchWavefront` every N iterations (0 = off).
    pub wavefront_interval: Option<usize>,
    /// Per-net sizes (SPEC 11.6); `None` uses the bridge's list.
    pub net_classes: Option<Vec<NetClass>>,
    /// Keep a net's copper that is still good (SPEC 11.8).
    pub keep_valid_copper: Option<bool>,
    /// Pads of moved parts, where they were before the move: the plane
    /// nets' copper left behind there is cleared, and the moved pads are
    /// fanned out to their planes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vacated_pads: Option<Vec<Pad>>,
    /// Decoupling check distance (SPEC 13.3).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decap_max_mm: Option<f64>,
}

/// One airwire to route (SPEC 12.1): the run joins the net's group of
/// pads and copper nearest `from` to the group nearest `to`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Connection {
    pub net_name: String,
    pub from: [f64; 2],
    pub to: [f64; 2],
}

/// Commands to `pcb-bridge`. The first three are SPEC 9.4; the rest and
/// `RerouteNets::options` are the amendment in SPEC 10 (older clients'
/// frames still parse).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum BridgeCommand {
    RerouteNets {
        net_names: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        options: Option<RouteOptions>,
    },
    RipUpNets { net_names: Vec<String> },
    LoadDemoBoard,
    /// Pause or resume routing. While paused, routes started from the
    /// WebSocket start paused, so they can be stepped from the first net.
    SetRouterPaused { paused: bool },
    /// Let a paused route finish one more net.
    StepNet,
    /// Let a paused route run to its next `SearchWavefront`.
    StepWavefront,
    /// Stop the running route; what is routed stays.
    CancelRoute,
    /// Change the wavefront interval, live.
    SetWavefrontInterval { interval: usize },
    /// Check the whole board and publish `DrcReported` (SPEC 11.9).
    RunDrc {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        options: Option<RouteOptions>,
    },
    /// Route one airwire of a net (SPEC 12.1).
    RouteConnection {
        net_name: String,
        from: [f64; 2],
        to: [f64; 2],
        #[serde(default, skip_serializing_if = "Option::is_none")]
        options: Option<RouteOptions>,
    },
    /// Refill the board's zones and publish `ZonesRefilled` (SPEC 12.6).
    RefillZones {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        options: Option<RouteOptions>,
    },
}

/// The bridge's router, as last reported in `WsServerMessage::RouterState`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct RouterStatus {
    pub running: bool,
    pub paused: bool,
    pub stage_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload")]
pub enum WsClientMessage {
    PublishEvent { source: EventSource, event: BoardEvent },
    Command(BridgeCommand),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload")]
pub enum WsServerMessage {
    Event(EventEnvelope),
    ReplayComplete { latest_seq: u64 },
    Error { message: String },
    /// Sent after `ReplayComplete` and whenever the router starts, stops,
    /// pauses or resumes (SPEC 10).
    RouterState(RouterStatus),
}
