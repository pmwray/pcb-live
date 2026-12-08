//! `pcb-router`: runs KiCadRoutingTools' grid A* (`rust_router`) on a
//! `pcb-core` board and reports every step as `BoardEvent`s.
//!
//! - [`BoardToRouterAdapter`] turns a [`pcb_core::BoardSnapshot`] into
//!   `rust_router` obstacle maps and turns grid paths back into tracks and
//!   vias in mm.
//! - [`RouteSession`] is a resumable state machine: each
//!   [`RouteSession::advance`] does at most one A* step and reports what it
//!   produced through a [`RouterObserver`].
//! - [`RouterControl`] holds the shared pause/step state (SPEC 9.3).
//! - On native targets, [`run`] drives a session under a `RouterControl`
//!   and [`spawn_router`] runs one on a worker thread.

mod adapter;
pub mod blockers;
mod config;
mod control;
pub mod drc;
pub mod prune;
mod session;
#[cfg(not(target_arch = "wasm32"))]
mod worker;

pub use adapter::{BoardToRouterAdapter, GridLayers};
pub use config::RouteConfig;
pub use control::RouterControl;
pub use session::{Advance, FailedAirwire, RouteSession, RouteSummary, RouterObserver};
#[cfg(not(target_arch = "wasm32"))]
pub use worker::{run, spawn_router, RouterHandle};
