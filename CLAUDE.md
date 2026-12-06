# CLAUDE.md — Engineering Rules & Conventions for `pcb-live`

## Project Overview
`pcb-live` is a real-time PCB visualization and live routing studio built with Rust (`egui 0.36` + `craft-ui`), targeting both native desktop and `wasm32-unknown-unknown`, paired with `KiCadRoutingTools` (`rust_router`) and KiCad 10's official IPC API (`kicad-python` / `kipy`).

Read `SPEC.md` completely for full architecture, exact data schemas, wire protocols, transform math, and milestone acceptance gates.

## Build & Verification Commands
Always run these checks before finishing any task or advancing a milestone:
- **Core & Router Tests:** `cargo test -p pcb-core -p pcb-router`
- **Native Workspace Check:** `cargo check --workspace`
- **WASM Compatibility Check (Mandatory):** `cargo check -p pcb-viewer -p pcb-worker --target wasm32-unknown-unknown`
- **Full Test Suite:** `cargo test --workspace`

## Non-Negotiable Architecture Rules
1. **WASM Boundary:** `pcb-core`, `pcb-router`, `pcb-worker` and `pcb-viewer` must NEVER import `tokio`, `std::net`, or unguarded `std::fs`. Gate any OS thread spawning behind `#[cfg(not(target_arch = "wasm32"))]`; on the web, slow jobs go through `pcb-viewer`'s `jobs` module to the `pcb-worker` Web Worker (SPEC 9.6).
2. **Version Pinning:** Keep `egui = "0.36"`, `eframe = "0.36"`, and `craft-ui` pinned to `https://github.com/storytold/craft-libs` (`tag = "v0.1.0"`). Do not upgrade `egui` to `0.37+` unless `craft-libs` is updated to match.
3. **Inspect `craft-ui` Before Coding UI:** Run `cargo fetch` and read the fetched `craft-ui` source in `$CARGO_HOME/git/checkouts/craft-libs-*` before writing `pcb-viewer` code so all imports and docking structs match `v0.1.0` verbatim.
4. **Units & Coordinate Transforms:** Store all internal geometry in `f64` millimeters (`mm`) using KiCad's coordinate convention (`+X` right, `+Y` down). Recompute board-space `Pad` positions from `local_position` on `BoardLoaded` and `FootprintMoved` using the exact rotation formula in `SPEC.md` Section 9.2. Convert to `f32` only inside `pcb-viewer` rendering code, and convert `nm <-> mm` (`1_000_000 nm = 1 mm`) strictly at the KiCad 10 IPC boundary.
5. **KiCad 10 API Only:** All KiCad integrations must use KiCad 10's official Protobuf/NNG IPC API via `kipy` (`kicad-python`). Never import or rely on deprecated SWIG `pcbnew`.
6. **Unified Wire Protocol:** All WebSocket frames must use `WsClientMessage` and `WsServerMessage` (`#[serde(tag = "type", content = "payload")]`) defined in `pcb-core`.
7. **MCP Stdio Hygiene:** In `pcb-bridge --mcp-stdio`, `stdout` is strictly reserved for newline-delimited JSON-RPC 2.0 frames. Route all logging (`tracing` / `eprintln!`) to `stderr`.
8. **UI Thread Non-Blocking:** Never run A* routing or file I/O on the `egui` UI thread. Stream `EventEnvelope` deltas over bounded channels (`crossbeam_channel` / `ewebsock`) and call `ctx.request_repaint()` when new events arrive.
9. **Deterministic Event Sourcing:** Never mutate `BoardState` directly in the UI. Every geometry change must flow through `BoardEvent` inside `BoardHistory` so timeline scrubbing and diff highlighting remain 100% deterministic.

## Workflow Discipline
- Execute `SPEC.md` milestones in strict sequential order (`Milestone 1 -> Milestone 2 -> Milestone 3 -> Milestone 4 -> Milestone 5`).
- Verify every milestone's acceptance gate before starting the next milestone.
- Prefer small, focused modules with comprehensive unit and integration tests.
