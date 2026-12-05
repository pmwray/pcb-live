//! `pcb-bridge` (native only, SPEC 6): the WebSocket hub that holds the
//! authoritative `BoardHistory`, plus the Claude Code MCP stdio server.
//!
//! * [`hub`]: event log, seq assignment and broadcast
//! * [`ws`]: `ws://127.0.0.1:9420` server (replay, live frames, commands)
//! * [`engine`]: board operations shared by commands and tools (routing via `pcb-router`)
//! * [`mcp`]: JSON-RPC 2.0 over stdio with the six `pcb_*` tools

pub mod engine;
pub mod hub;
pub mod mcp;
pub mod ws;

use std::sync::Arc;

pub use engine::{Engine, RouteDefaults};
pub use hub::Hub;

/// Bind the WebSocket hub; the returned address has the real port (useful
/// with port 0).
pub async fn bind(host: &str, port: u16) -> std::io::Result<tokio::net::TcpListener> {
    tokio::net::TcpListener::bind((host, port)).await
}

pub fn engine(defaults: RouteDefaults) -> Arc<Engine> {
    Arc::new(Engine::new(Arc::new(Hub::new()), defaults))
}
