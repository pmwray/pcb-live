//! `pcb-viewer`: the pcb-live studio UI (craft-ui docking + egui 0.36),
//! for native and `wasm32-unknown-unknown`.
//!
//! The UI never changes board geometry itself: every change goes through
//! a `BoardEvent` in `pcb_core::BoardHistory`, so scrubbing and diffing stay
//! deterministic.

mod app;
mod ask;
mod place;
mod rules;
mod rules_panel;
mod assist;
mod assistant;
mod canvas;
mod finish;
mod jobs;
mod panels;
mod source;
mod state;
mod theme;
mod zones;

pub use app::PcbLiveApp;
pub use state::ViewerState;
