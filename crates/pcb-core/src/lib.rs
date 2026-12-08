//! `pcb-core`: the WASM-safe heart of `pcb-live`.
//!
//! * [`model`]: board geometry (SPEC 4.2)
//! * [`events`]: `BoardEvent`, `EventEnvelope` and the WebSocket frames (SPEC 4.3, 9.4)
//! * [`history`]: `BoardHistory` with deterministic replay and diff tracking (SPEC 4.4)
//! * [`spatial`]: R-tree over pads, segments and vias
//! * [`ratsnest`]: per-net airwires by minimum spanning tree
//! * [`kicad`]: `.kicad_pcb` parser (KiCad 8/9/10) and a minimal writer
//! * [`demo`]: the `DemoBoardGenerator`
//! * [`assist`]: facts packets, action menus and templates for the assistant (SPEC 14)
//!
//! Nothing here touches the network, threads or (outside a
//! `cfg(not(target_arch = "wasm32"))` helper) the file system.

pub mod assist;
pub mod assistant;
pub mod demo;
pub mod events;
pub mod geometry;
pub mod history;
pub mod ids;
pub mod kicad;
pub mod model;
pub mod part_rules;
pub mod placement;
pub mod ratsnest;
pub mod rules;
pub mod spatial;
pub mod transform;
pub mod zonefill;

pub use demo::DemoBoardGenerator;
pub use events::{
    BoardEvent, BridgeCommand, Connection, EventEnvelope, EventSource, RouteOptions, RouterStatus, Severity,
    WsClientMessage,
    WsServerMessage,
};
pub use history::{BoardHistory, BoardState, HistoryError, SuggestionState, SuggestionStatus, SNAPSHOT_INTERVAL};
pub use kicad::{parse_kicad_pcb, write_kicad_pcb, ParseError};
pub use model::{
    is_ground_net_name, is_power_net_name, COPPER_LAYERS,
    BoardSnapshot, Footprint, FpGraphic, GraphicShape, ItemId, LayerId, NetId, Pad, PadShape, TrackSegment, Via, Zone,
    ZoneKeepout,
};
pub use ratsnest::{compute_ratsnest, Airwire};
pub use rules::{diff_pairs, DrcKind, DrcMarker, NetClass};
pub use spatial::{SpatialIndex, SpatialItem};
