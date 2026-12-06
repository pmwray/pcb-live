# Project Specification: `pcb-live` — Real-Time PCB Viewer & Live Routing Studio for KiCad 10

## 1. Purpose & Non-Negotiable Scope
Build **`pcb-live`**, a cross-platform (Native Desktop + WebAssembly) real-time PCB visualization and routing studio in Rust using **`egui` (0.36)** and **`craft-ui`**.

`pcb-live` renders **sub-frame incremental geometry deltas** (`BoardEvent`) as routing and placement happen—never waiting for `.kicad_pcb` disk writes. It supports two primary workflows:
1. **Live Interactive Routing in KiCad 10:** Connects directly to KiCad 10's official IPC API (Protobuf over NNG socket) to detect footprint moves as you drag/place parts, runs incremental rerouting in `KiCadRoutingTools` (`rust_router`), streams rip-up/wavefront/track deltas live to the viewer, and pushes resulting tracks/vias back into KiCad 10 inside grouped undo commits.
2. **Claude Code Design & Progress Tracking:** Exposes an MCP server + WebSocket hub so Claude Code can load boards, move footprints, run staged routing, drop visual annotations, and let the user scrub through design history.

---

## 2. Exact Toolchain, Versions & Dependencies

### 2.1 Rust & Build Targets
- **Rust Toolchain:** `1.95.0` or newer (pinned in `rust-toolchain.toml` with `targets = ["wasm32-unknown-unknown"]`).
- **WASM Bundler:** `trunk` (`>= 0.21`).
- **Workspace Resolver:** `resolver = "2"`.

### 2.2 Exact Crate Versions (`[workspace.dependencies]`)
- `egui = "0.36"`
- `eframe = { version = "0.36", default-features = false, features = ["default_fonts", "glow", "persistence"] }`
- `craft-ui = { git = "https://github.com/storytold/craft-libs", tag = "v0.1.0" }`
- `ewebsock = "0.8"` (WebSocket client for both native and `wasm32`)
- `rstar = "0.12"` (2D R-tree spatial index)
- `serde = { version = "1.0", features = ["derive"] }`
- `serde_json = "1.0"`
- `lexpr = "0.2"` (S-expression parser for `.kicad_pcb`)
- `crossbeam-channel = "0.5"` (native worker threads; use `std::sync::mpsc` on `wasm32`)
- **Native-only (`pcb-bridge`):**
  - `tokio = { version = "1", features = ["full"] }`
  - `tokio-tungstenite = "0.26"`
  - `futures-util = "0.3"`
  - `clap = { version = "4", features = ["derive"] }`

### 2.3 Upstream Routing Engine (`KiCadRoutingTools`)
- Vendor `https://github.com/drandyhaas/KiCadRoutingTools` (MIT License) into `vendor/KiCadRoutingTools` so Claude Code can inspect and patch `rust_router` locally without external network dependency during builds.

---

## 3. Repository Layout & Compilation Boundaries

```text
pcb-live/
├── Cargo.toml
├── rust-toolchain.toml
├── .mcp.json
├── SPEC.md
├── CLAUDE.md
├── vendor/
│   └── KiCadRoutingTools/         # Vendored MIT repo containing rust_router
├── crates/
│   ├── pcb-core/                  # Pure Rust (WASM + Native): data model, EventEnvelope, BoardHistory, R-tree, .kicad_pcb parser
│   ├── pcb-router/                # Wrapper around vendor/KiCadRoutingTools/rust_router + RouterObserver
│   ├── pcb-viewer/                # craft-ui + egui 0.36 GUI (compiles to native AND wasm32-unknown-unknown)
│   │   ├── Trunk.toml             # Trunk bundler config
│   │   └── index.html             # Trunk entrypoint for WASM builds
│   └── pcb-bridge/                # Native-only binary: WebSocket hub + Claude Code MCP stdio server
└── integrations/
    └── kicad10_ipc/               # KiCad 10 IPC API bridge (kipy / Protobuf-over-NNG)
        ├── pyproject.toml
        └── sync_daemon.py
```

### Strict Compilation Rule
- `pcb-core`, `pcb-router`, and `pcb-viewer` **MUST** compile cleanly for both host target and `--target wasm32-unknown-unknown`.
- Never import `tokio`, `std::net`, or unguarded `std::fs` inside `pcb-core`, `pcb-router`, or `pcb-viewer`. Gate any native threading behind `#[cfg(not(target_arch = "wasm32"))]`.

---

## 4. Exact Data Model & Wire Protocol (`pcb-core`)

### 4.1 Coordinate System & Units
- **Units:** All coordinates, widths, clearances, and drill sizes are **`f64` millimeters (`mm`)** (converted to `f32` only at render time; converted to/from nanometers `i64` at the KiCad 10 IPC boundary).
- **Axes:** KiCad convention — `+X` right, `+Y` down, rotation counter-clockwise in degrees.

### 4.2 Core Geometry Structs
```rust
pub type NetId = u32;
pub type ItemId = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LayerId {
    FCu,
    In1Cu,
    In2Cu,
    In3Cu,
    In4Cu,
    BCu,
    FSilkS,
    BSilkS,
    FFab,
    BFab,
    EdgeCuts,
    Other(u16),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PadShape {
    Rect,
    Circle,
    Oval,
    RoundRect,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackSegment {
    pub id: ItemId,
    pub kicad_uuid: Option<String>, // Preserved for KiCad 10 IPC round-trip updates
    pub net_id: NetId,
    pub layer: LayerId,
    pub start: [f64; 2],
    pub end: [f64; 2],
    pub width_mm: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Via {
    pub id: ItemId,
    pub kicad_uuid: Option<String>,
    pub net_id: NetId,
    pub position: [f64; 2],
    pub diameter_mm: f64,
    pub drill_mm: f64,
    pub start_layer: LayerId,
    pub end_layer: LayerId,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pad {
    pub id: ItemId,
    pub footprint_ref: String,
    pub pad_number: String,
    pub net_id: NetId,
    pub local_position: [f64; 2],   // Footprint-relative position from .kicad_pcb (at ...)
    pub local_rotation_deg: f64,     // Footprint-relative angle
    pub position: [f64; 2],          // Computed board-space absolute position
    pub size_mm: [f64; 2],
    pub rotation_deg: f64,           // Computed board-space absolute angle
    pub shape: PadShape,
    pub layers: Vec<LayerId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Footprint {
    pub reference: String, // Unique key, e.g. "U1"
    pub kicad_uuid: Option<String>,
    pub value: String,
    pub position: [f64; 2],
    pub rotation_deg: f64,
    pub layer: LayerId,
    pub pads: Vec<Pad>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoardSnapshot {
    pub board_name: String,
    pub outline: Vec<[f64; 2]>, // Closed polygon from Edge.Cuts
    pub nets: std::collections::BTreeMap<NetId, String>,
    pub footprints: std::collections::BTreeMap<String, Footprint>,
    pub segments: std::collections::BTreeMap<ItemId, TrackSegment>,
    pub vias: std::collections::BTreeMap<ItemId, Via>,
}
```

### 4.3 Event Protocol (`EventEnvelope` & `BoardEvent`)
Every state mutation is wrapped in `EventEnvelope` and transmitted as single JSON WebSocket text frames (or newline-delimited JSON over stdio):

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EventSource {
    EmbeddedRouter,
    KiCad10Ipc,
    ClaudeCode,
    DemoGenerator,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Severity {
    Info,
    Warning,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventEnvelope {
    pub seq: u64,          // Strictly monotonic (1, 2, 3...) assigned by BoardHistory or pcb-bridge
    pub timestamp_ms: u64,
    pub source: EventSource,
    pub event: BoardEvent,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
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

    NetRippedUp {
        net_id: NetId,
        net_name: String,
    },
    SegmentAdded(TrackSegment),
    SegmentRemoved {
        segment_id: ItemId,
    },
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
}
```

### 4.4 Deterministic Replay & Spatial Index (`BoardHistory`)
- `BoardHistory` stores:
  - `snapshots: BTreeMap<u64, BoardSnapshot>` (saved on every `BoardLoaded` and every 500 events).
  - `events: Vec<EventEnvelope>`.
  - `cursor_seq: u64` (active playback position) and `diff_base_seq: Option<u64>` (baseline for diff highlighting).
- Moving `cursor_seq` restores the nearest prior `BoardSnapshot` and deterministically replays events up to `cursor_seq`, updating an internal `rstar::RTree` spatial index (`SpatialItem::Segment(ItemId) | Via(ItemId) | Pad(ItemId)`).
- Ratsnest airwires are computed per net via Euclidean Minimum Spanning Tree (Prim's algorithm) over disconnected connected-components (pads + segments + vias on the same `NetId`).

---

## 5. `pcb-viewer` UI Specification (`craft-ui` + `egui 0.36`)

### 5.1 Workspace Layout (`craft-ui` Docking)
Initialize a default serializable `craft-ui` dock layout with four panels:
1. **Center — `PCB Canvas`:**
   - Top toolbar: Connection status pill (`Embedded` / `WS Connected` / `Disconnected`), WS URL input (`ws://127.0.0.1:9420`), `Follow Live` toggle, `Diff vs. Stage` dropdown, Fit-to-Board button, and Grid snap toggle.
   - Interactive viewport: Scroll-wheel zoom anchored at cursor, middle-drag or Space+left-drag pan, left-click select net/component, hover tooltip showing net name, layer, width, and coordinates.
   - Z-order rendering (bottom to top):
     1. Board outline (`Edge.Cuts`) + subtle millimeter grid
     2. Non-active copper layers (`alpha = 0.35`)
     3. Active copper layer (`alpha = 0.95`)
     4. Vias (annular ring + drill hole) & Pads
     5. Ratsnest airwires (thin dashed lines)
     6. `SearchWavefront` overlay (semi-transparent heat cells + active candidate polyline, auto-fading after 300ms)
     7. `AnnotationAdded` callout badges
   - **Diff Highlighting:** When `diff_base_seq` is set, items with `created_seq > diff_base_seq` render at full brightness with a glow halo; older items dim to `alpha = 0.25`.
2. **Left — `Layers & Nets`:**
   - Layer table: Visibility eye icon, color swatch, layer name, and active-layer radio selector.
   - Net filter search box + scrollable net list: status badge (`Routed`, `Partial`, `Unrouted`), routed length (`mm`), via count, and click-to-highlight net.
3. **Right — `Router & Inspector`:**
   - Embedded router controls: `Start Route`, `Pause / Resume`, `Step Net`, `Step Wavefront`, `Rip Up Selected Net`.
   - Routing parameters: Trace width (`mm`), Clearance (`mm`), Via diameter/drill (`mm`), Via cost, Wavefront emit interval (`N` iterations, default `250`, `0` = off).
   - Selected item inspector (Footprint / Track / Via / Annotation properties).
4. **Bottom — `Timeline & Agent Log`:**
   - Horizontal scrubber bar spanning `1..=max_seq` with vertical markers for `StageStarted` / `StageCompleted` and `FootprintMoved`.
   - Scrollable event & Claude Code annotation log (`[seq] [source] message`).

### 5.2 Built-In Synthetic Demo Mode
Include a self-contained `DemoBoardGenerator` in `pcb-core` (a 48-pin QFP microcontroller connected to two 12-pin headers, decoupling capacitors, and a crystal on a 50mm x 40mm 2-layer board) so `pcb-viewer` can run a realistic live routing simulation on startup with zero external files.

---

## 6. `pcb-bridge` Network & MCP Specification (Native-Only)

`pcb-bridge` runs as a single binary (`pcb-bridge --ws-port 9420 [--mcp-stdio]`).

`--ws-port 0` takes any free port; with `--port-file PATH` the bridge writes the viewer URL (`ws://host:port`, one line, written atomically) there once it listens, and removes the file when the MCP server stops. A project can then run its own MCP bridge beside the KiCad plugin's one on 9420 and point a viewer at the URL in the file.

### 6.1 WebSocket Hub (`ws://127.0.0.1:9420`)
- Maintains the authoritative `BoardHistory` in memory.
- Any client (`kicad10_ipc`, `pcb-viewer` native, `pcb-viewer` WASM) connects to `ws://127.0.0.1:9420`:
  - **On connect:** Server immediately sends the latest `BoardLoaded` snapshot followed by all subsequent `EventEnvelope`s up to current `seq`, followed by `WsServerMessage::ReplayComplete { latest_seq }`, so late-joining viewers catch up automatically.
  - **On incoming `WsClientMessage::PublishEvent`:** Server assigns the next monotonic `seq` + `timestamp_ms`, appends to `BoardHistory`, and broadcasts `WsServerMessage::Event(EventEnvelope)` to all connected clients.
  - **On incoming `WsClientMessage::Command`:** Executes `BridgeCommand` (such as `RerouteNets` triggered when a footprint moves in KiCad 10) and streams resulting events back to both KiCad 10 and all connected viewers.

### 6.2 Claude Code MCP Server (`--mcp-stdio`)
Implement MCP JSON-RPC 2.0 over `stdin`/`stdout` (with all logs written strictly to `stderr`) exposing these 6 exact tools:

1. `pcb_load_board`
   - **Input:** `{ "path": "string" }`
   - **Behavior:** Parses `.kicad_pcb`, emits `BoardLoaded` to WebSocket hub, returns board summary (footprint count, net count, board dimensions).
2. `pcb_move_footprint`
   - **Input:** `{ "reference": "string", "x_mm": number, "y_mm": number, "rotation_deg": number, "auto_reroute": boolean }`
   - **Behavior:** Updates footprint & transformed pad positions, emits `FootprintMoved`. If `auto_reroute == true`, rips up nets attached to `reference` and reroutes them live via `pcb-router`.
3. `pcb_run_route_stage`
   - **Input:** `{ "stage_id": "string", "label": "string", "nets": ["string"], "trace_width_mm": number, "clearance_mm": number, "emit_wavefront": boolean }`
   - **Behavior:** Emits `StageStarted`, executes `pcb-router` streaming `NetRippedUp` / `SegmentAdded` / `ViaPlaced` / `SearchWavefront` in real time, then emits and returns `StageCompleted` metrics.
4. `pcb_ripup_nets`
   - **Input:** `{ "nets": ["string"] }`
   - **Behavior:** Removes tracks/vias for specified nets and emits `NetRippedUp` per net.
5. `pcb_annotate`
   - **Input:** `{ "id": "string", "x_mm": number, "y_mm": number, "text": "string", "severity": "info" | "warning" | "error" }`
   - **Behavior:** Emits `AnnotationAdded` so Claude Code can visually mark congestion, placement rationale, or DRC issues on the live canvas.
6. `pcb_get_board_summary`
   - **Input:** `{}`
   - **Behavior:** Returns JSON with routed/unrouted net names, total track length, via count, and bounding boxes of unrouted ratsnest clusters.

---

## 7. KiCad 10 IPC Integration (`integrations/kicad10_ipc/`)

Target **KiCad 10's official IPC API** (`Preferences -> Preferences -> Plugins -> Enable KiCad API`) using **`kicad-python` (`kipy`)** over KiCad 10's local NNG socket (`KICAD_API_SOCKET`). Do **not** use deprecated SWIG `pcbnew` bindings.

### Behavior of `integrations/kicad10_ipc/sync_daemon.py`
1. Connects to KiCad 10 via `kipy.KiCad()` (respecting `KICAD_API_SOCKET` if set) and to `pcb-bridge` via `ws://127.0.0.1:9420`.
2. On initial connect, reads the open `Board` from KiCad 10 (`kicad.get_board()`), converts footprints, pads, nets, tracks, vias, and `Edge.Cuts` outline from KiCad nanometers (`nm`) to `mm`, and sends `WsClientMessage::PublishEvent` with `BoardLoaded` (`source = "KiCad10Ipc"`).
3. **KiCad 10 -> `pcb-bridge` (20 Hz poll loop, 50 ms):**
   - Queries footprint positions/orientations; when any footprint changes (`> 0.01 mm` or `> 0.1 deg`), emits `FootprintMoved` and sends `WsClientMessage::Command(BridgeCommand::RerouteNets { net_names })` for nets connected to the moved footprint(s).
   - Suppresses echo loops by ignoring board mutations originating from its own active KiCad IPC commit.
4. **`pcb-bridge` -> KiCad 10 (Live Track Commit):**
   - Buffers incoming `NetRippedUp`, `SegmentAdded`, `SegmentRemoved`, `ViaPlaced`, `ViaRemoved` events per routing stage/burst.
   - Applies them to KiCad 10 inside a single `board.begin_commit()` / `board.push_commit(commit, "pcb-live route update")` transaction so `Ctrl+Z` in KiCad 10 cleanly undoes an entire reroute pass.

---

## 8. Milestone Acceptance Criteria (Execute in Strict Order)

Do not advance to Milestone `N+1` until Milestone `N` compiles cleanly and passes all listed checks:

- **Milestone 1 — Workspace & `pcb-core`:**
  - Create `Cargo.toml`, `rust-toolchain.toml`, `.mcp.json`, and `crates/pcb-core`.
  - Implement `BoardSnapshot`, `EventEnvelope`, `BoardEvent`, `WsClientMessage`, `WsServerMessage`, `BoardHistory` (with deterministic replay + diff tracking), `rstar` spatial index, ratsnest MST computation, `.kicad_pcb` S-expression parser, and `DemoBoardGenerator`.
  - **Gate:** `cargo test -p pcb-core` passes (including round-trip `.kicad_pcb` parse test, pad coordinate transform test on `FootprintMoved`, and forward/backward scrubbing determinism test).
- **Milestone 2 — `pcb-viewer` (`craft-ui` + `egui` Native & WASM):**
  - Inspect fetched `craft-ui` source in Cargo checkout, then build `crates/pcb-viewer` (`src/`, `Trunk.toml`, `index.html`) with the 4 `craft-ui` dock panels, 60 FPS culled 2D canvas, layer controls, diff highlighting, timeline scrubber, and `DemoBoardGenerator` live playback.
  - **Gate:** Both `cargo check -p pcb-viewer` and `cargo check -p pcb-viewer --target wasm32-unknown-unknown` succeed with zero errors.
- **Milestone 3 — `pcb-router` Live Hook:**
  - Vendor `KiCadRoutingTools` into `vendor/KiCadRoutingTools`, create `crates/pcb-router` (`default-features = false` on `rust_router`) with `RouterObserver`, `RouterControl`, and `BoardToRouterAdapter`, and wire Play/Pause/Step + live wavefront rendering into `pcb-viewer`.
  - **Gate:** `cargo test -p pcb-router` routes `DemoBoardGenerator` end-to-end while emitting `SegmentAdded` and `ViaPlaced` events; WASM target still compiles cleanly.
- **Milestone 4 — `pcb-bridge` (WebSocket Hub + MCP Server):**
  - Build `crates/pcb-bridge` (`ws://127.0.0.1:9420` broadcast hub + `--mcp-stdio` tool server) and connect `pcb-viewer` via `ewebsock`.
  - **Gate:** Integration test spawns `pcb-bridge`, invokes `pcb_load_board` and `pcb_run_route_stage` over stdio JSON-RPC, and verifies a connected WebSocket client receives `BoardLoaded` -> `StageStarted` -> `SegmentAdded` -> `StageCompleted` -> `ReplayComplete` in monotonic `seq` order.
- **Milestone 5 — KiCad 10 IPC Sync Daemon:**
  - Implement `integrations/kicad10_ipc/sync_daemon.py` and `pyproject.toml` using `kicad-python` (`kipy`), plus setup instructions in `README.md`.
  - **Gate:** Python syntax/type check passes and an automated mock-KiCad / mock-WS integration test verifies `FootprintMoved` -> reroute -> grouped commit round-trip without echo loops.

---

## 9. Exact Implementation Contracts (Zero-Ambiguity Rules)

### 9.1 `craft-ui` API Discovery Rule
Before writing `pcb-viewer` UI code, run `cargo fetch` and inspect the fetched `craft-ui` source inside Cargo's git checkout directory (`$CARGO_HOME/git/checkouts/craft-libs-*`) so all imports, theme helpers, and docking types match `v0.1.0` verbatim.

### 9.2 Pad Coordinate & `FootprintMoved` Transform Math
- `Pad` must store both `local_position: [f64; 2]` + `local_rotation_deg: f64` (parsed from `.kicad_pcb` `(at ...)`) AND computed board-space `position: [f64; 2]` + `rotation_deg: f64`.
- Whenever `BoardLoaded` or `FootprintMoved` is applied, recompute every pad's board-space transform using KiCad's Y-down clockwise-positive angle convention:
  - `theta = fp.rotation_deg * PI / 180.0`
  - `x_board = x_fp + x_local * cos(theta) + y_local * sin(theta)`
  - `y_board = y_fp - x_local * sin(theta) + y_local * cos(theta)`
  - `pad.rotation_deg = fp.rotation_deg + pad.local_rotation_deg`
- `.kicad_pcb` parser must support KiCad 8/9/10 S-expression tokens: `(kicad_pcb (version ...) ...)`, `(layers ...)`, `(net <id> "<name>")`, `(footprint ...)` with `(at ...)`, `(layer ...)`, `(property "Reference" ...)` / `(fp_text reference ...)`, `(pad ...)`, `(segment ...)`, `(via ...)`, and `(gr_line ...)` / `(gr_rect ...)` / `(gr_arc ...)` on `"Edge.Cuts"`.

### 9.3 `pcb-router` Isolation & Stepping State Machine
- In `crates/pcb-router/Cargo.toml`, import `rust_router` from `../../vendor/KiCadRoutingTools/rust_router` with `default-features = false` (no `pyo3` extension module symbols) so it compiles cleanly as a pure Rust library on native and `wasm32`.
- Implement `BoardToRouterAdapter` to convert `BoardSnapshot` (footprints, pads, obstacles, clearance rules, target net IDs) into `rust_router`'s internal board/grid structures, and map output grid paths back into `TrackSegment` and `Via` in `mm`.
- Implement `RouterControl`:
  - `paused: Arc<AtomicBool>`
  - `step_nets_remaining: Arc<AtomicUsize>`
  - `step_wavefronts_remaining: Arc<AtomicUsize>`
  - `wavefront_interval: Arc<AtomicUsize>` (default `250`)
- Inside the patched A* loop, check `RouterControl`: if `paused == true` and both step budgets are `0`, yield (`std::thread::yield_now()` on native) until unpaused or granted a step budget.

### 9.4 Unified WebSocket Wire Frames (`pcb-core`)
All WebSocket text frames between `pcb-bridge`, `pcb-viewer`, and `kicad10_ipc` must serialize/deserialize via these exact `#[serde(tag = "type", content = "payload")]` enums:
```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum BridgeCommand {
    RerouteNets { net_names: Vec<String> },
    RipUpNets { net_names: Vec<String> },
    LoadDemoBoard,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload")]
pub enum WsClientMessage {
    PublishEvent { source: EventSource, event: BoardEvent },
    Command(BridgeCommand),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload")]
pub enum WsServerMessage {
    Event(EventEnvelope),
    ReplayComplete { latest_seq: u64 },
    Error { message: String },
}
```

### 9.5 KiCad 10 IPC & MCP Configuration Files
- **`integrations/kicad10_ipc/pyproject.toml` & `sync_daemon.py`:** Depend on `kicad-python` (`kipy`) and `websockets`. Connect via `kipy.KiCad()` (respecting `KICAD_API_SOCKET`). Maintain a bidirectional `uuid_to_id: dict[str, int]` / `id_to_uuid: dict[int, str]` map using deterministic 64-bit FNV-1a hashes of KiCad `KIID` UUID strings so `SegmentRemoved` and `ViaRemoved` delete exact KiCad board items inside `board.begin_commit()` / `board.push_commit()`.
- **`.mcp.json` (Repo Root):** Register `"pcb-live"` with `"command": "cargo"`, `"args": ["run", "--release", "-p", "pcb-bridge", "--", "--mcp-stdio"]`.
- **`crates/pcb-viewer/Trunk.toml` & `index.html`:** Include minimal Trunk HTML host (`<canvas id="pcb_viewer_canvas"></canvas>`) so `trunk serve` runs out of the box.

### 9.6 Background jobs and the web worker (`pcb-worker`)
- The viewer's slow jobs are routing, DRC, zone refill, and reading and parsing a board file. They run through one API, `pcb-viewer`'s `jobs` module: a `RouteJob` and one-shot `Task`s polled once a frame. The desktop runs each job on a thread, as before; nothing about the desktop or bridge builds changes.
- On the web, the same jobs go to two Web Workers started on first use, one for routes and one for tasks, so a DRC never waits for a route. Each worker runs `crates/pcb-worker`, built by Trunk next to the page (`<link data-trunk rel="rust" data-type="worker" … data-loader-shim>`, loaded from `./pcb-worker_loader.js`). They pass messages (JSON `Request` / `Response`), not shared memory: shared wasm memory needs nightly Rust and COOP/COEP headers.
- Requests: `Route { job, board, config, control }`, `Control { job, delta }` (pause, steps, wavefront interval, cancel), `Ack { job, events, window }`, `Drop { job }`, `Drc`, `Fill`, `Parse`. Responses: `Events { job, events }`, `RouteDone`, `Drc`, `Filled`, `Parsed`, `Error`.
- The worker's `Engine` steps a `RouteSession` in slices of about 12 ms, so control messages arrive between steps. It keeps at most a window of unacknowledged events in flight, which plays the part of the desktop's bounded channel: a slow page holds the router back. The viewer sets the window to about 0.1 s of playback at the speed slider's rate (at least 16, at most 4096), so a pause shows as quickly as on the desktop. A cancel still sends `StageCompleted`; a dropped job sends nothing more.
- If a worker cannot start or dies, its jobs fail with a notice. If the demo's route cannot start, the viewer plays the recorded demo route instead.
- The engine has no browser code, so it is tested natively (`cargo test -p pcb-worker`).

---

## 10. Amendments (after Milestone 4)

These extend Sections 4.2, 6 and 9.4. Every frame and snapshot that was valid before still parses.

### 10.1 Copper zones (`pcb-core`)
- `BoardSnapshot` gains `#[serde(default)] zones: BTreeMap<ItemId, Zone>`. A `Zone` is one copper layer of a KiCad `(zone ...)`: `net_id`, `name`, `layer`, `outline`, `filled` (KiCad's `filled_polygon`s, even-odd, holes joined by slits) and `keepout: Option<ZoneKeepout { tracks, vias, copper_pour }>`. A multi-layer zone becomes one `Zone` per layer, with `id = fnv1a64("zone:<uuid>:<layer>")`.
- The parser reads zone polygons with a flat scanner rather than `lexpr`, because a filled plane holds tens of thousands of points and `lexpr` recurses per list element.
- Ratsnest: each filled area is a copper item of its net. It joins a pad, via or track on its layer when it covers the item's centre (solid connection) or has a vertex on the item (thermal spoke). Fills are as KiCad last poured them; moving parts does not refill.
- Router: copper zones are not obstacles, because KiCad repours around new tracks. Keep-outs are: no track copper inside on their layer, and no via inside on any layer.
- Viewer: fills are drawn translucent under the tracks of their layer, and keep-outs as dashed outlines.

### 10.2 Bridge router control (`BridgeCommand`, `WsServerMessage`)
- `RerouteNets { net_names, options: Option<RouteOptions> }`. `RouteOptions` has optional `trace_width_mm`, `clearance_mm`, `via_diameter_mm`, `via_drill_mm`, `via_cost`, `excluded_layers`, `route_power_nets` and `wavefront_interval`. Unset fields use the bridge's defaults. An empty `net_names` routes every unfinished net.
- New commands: `SetRouterPaused { paused }`, `StepNet`, `StepWavefront`, `CancelRoute`, `SetWavefrontInterval { interval }`.
  - The pause also holds while the router is idle: the next route started from the WebSocket starts paused.
  - MCP tool calls start unpaused, so a viewer left paused cannot hang Claude Code. A pause during the run still applies.
- New server message `RouterState(RouterStatus { running, paused, stage_id })`. It is sent after `ReplayComplete`, and whenever the router starts, finishes, pauses or resumes.

### 10.3 KiCad sync (`ZonesRefilled`, `sync_daemon.py`)
- New event `ZonesRefilled { zones: Vec<Zone> }`. Each listed zone replaces the zone with the same `id`, or is added. Zones not listed are unchanged. `StateMeta` gains `#[serde(default)] zones_seq: Option<u64>`: the seq of the `BoardLoaded` or `ZonesRefilled` that last changed a zone. The ratsnest recomputes the nets of the zones that changed, and the viewer redraws its fills when `zones_seq` changes.
- After each commit, `sync_daemon.py` refills KiCad's zones (`board.refill_zones()`) and publishes the new fills as `ZonesRefilled`. `--no-refill` turns this off.
- A `FootprintMoved` from any other source (the viewer, `pcb_move_footprint`) is applied to KiCad. Footprints whose layer changed are flipped first. Moves are coalesced until the bridge has been quiet for 0.1 s, then written as one commit named `pcb-live move <refs>`. The poses KiCad reports back become the poll's baseline, so the move is not echoed back.
- `ViaPlaced` with layers other than F.Cu to B.Cu creates a blind via (one outer layer) or a buried via (inner layers only) with those drill layers.
- A KiCad arc track reaches the bridge as chords. When one chord is removed or replaced, the daemon deletes the arc and adds the remaining chords as straight tracks with the same IDs.
- KiCad answers "busy" while it refills zones or runs DRC. The daemon skips polls while KiCad is busy and retries writes for up to 60 s. A write KiCad refuses makes the daemon resend KiCad's board as `BoardLoaded`, so the bridge matches KiCad again.

### 10.4 Footprint drawings
- `Footprint` gains `#[serde(default)] graphics: Vec<FpGraphic { layer, shape, width_mm, filled }>`. `GraphicShape` is `Line`, `Arc { start, mid, end }`, `Circle { center, end }`, `Rect` or `Poly`. Coordinates are footprint-local, like `Pad::local_position`.
- The parser reads `fp_line`, `fp_arc`, `fp_circle`, `fp_rect` and `fp_poly`, and the writer writes them back, so a round trip is exact. Text is not modelled.
- A `FootprintMoved` that changes side mirrors the drawings (local x negated) and swaps their layers, as it does for pads.
- `sync_daemon.py` sends the same drawings, read from KiCad's footprint items.
- Viewer: drawings are drawn over the copper. The side of the active copper layer is bright; the other side is dimmed. Each drawing layer gets a row in the Layers panel. Courtyards start hidden.


## 11. Placement & Review Features (after Milestone 5)

These build on Section 10. Every frame and snapshot that was valid before still parses: new fields are `#[serde(default)]`, new events and commands are new enum variants.

### 11.0 Shared definitions
- **Signal net:** a net other than net 0 whose name is not a power name (`is_power_net_name`). **Plane net:** a power-named net, or a net with 40 or more pads (as in the ratsnest).
- **Courtyard:** the box, in the footprint's own frame, round its `F.CrtYd`/`B.CrtYd` drawings, turned into a rectangle on the board with the footprint's position and rotation. A footprint with no courtyard drawings uses the box round its pads and its other non-copper drawings, grown by 0.25 mm. Two courtyards overlap when their rectangles intersect with an area of more than 0.0001 mm² (separating-axis test).
- **Viewer move:** a `FootprintMoved` the viewer publishes (Section 11.1–11.3, 11.10). Every viewer move is followed by a reroute of the moved parts' signal nets (power nets too when "Route power nets" is ticked), as in the existing move feature.

### 11.1 Placement checks while dragging
- `pcb_core::placement::check_placement(board, fp) -> Vec<PlacementIssue>` takes a footprint at its proposed pose (pads recomputed) and reports:
  - `CourtyardOverlap { other }`: its courtyard overlaps the courtyard of another footprint on the same side (F.Cu or B.Cu). Through-hole parts count on both sides.
  - `OffBoard`: a pad centre lies outside the board outline (`BoardSnapshot::outline`), or a courtyard corner lies outside it by more than 0.5 mm (connectors usually overhang the edge a little). No check when the board has no outline.
  - `Locked`: the footprint is locked (Section 11.7).
- While a drag is under way the ghost is drawn red, not yellow, when the list is not empty, and the issues are listed under the ghost's coordinate label (`overlaps U3, U7`, `off board`).
- On release with issues: when **Allow overlaps** (toolbar toggle, default off, persisted) is off, the move is refused, the part stays where it was, and a notice names the issues. When it is on, the move is made and the notice is a warning.
- Moves by Claude Code (`pcb_move_footprint`) are not checked; the summary tool reports overlaps (11.10).

### 11.2 Undo and redo of viewer moves
- The viewer keeps an undo stack of the moves it published. One entry is one gesture: a drag, a rotate, a flip, a group move, or an accepted suggestion. An entry lists, for each part, its pose before and after (`x`, `y`, rotation, side).
- **Undo** (Ctrl+Z, toolbar button) publishes each part's "before" pose and reroutes as for any viewer move; the entry moves to the redo stack. **Redo** (Ctrl+Y or Ctrl+Shift+Z, toolbar button) publishes the "after" poses. A new move clears the redo stack.
- Undo and redo are not refused by placement checks (they return to a pose that was already accepted). They are unavailable while viewing an earlier point in the timeline.
- Both stacks are cleared when a `BoardLoaded` arrives. They hold at most 100 entries; the oldest is dropped first.
- KiCad gets its own undo step for each of these moves through the sync daemon, as before.

### 11.3 Several parts at once
- The selection holds a set of footprints. **Shift+click** on a pad toggles that pad's footprint in the set. **Shift+drag** on empty board draws a box; releasing selects every footprint whose pad-and-drawing box is wholly inside it (adding to the set with Shift held). A plain click elsewhere clears the set as before. Esc clears it when no drag is under way.
- **Picking a part by its body.** A click or drag anywhere inside a part's pad-and-drawing box picks that part, not just on a pad. Where boxes overlap, parts on the viewed side (top, or bottom in bottom view) win, then the smallest box. Over a part, a click right on a track or via (within its copper, not merely near it) still selects the track or via. Shift+click on a part's body toggles it like Shift+click on a pad. A plain drag that starts on a part moves it (it used to pan there); Shift+drag still draws a box, and middle-drag or Space+drag pans.
- Dragging any part of the set moves all of them by the same offset; the offset snaps so the grabbed part's origin lands on the grid.
- **R** rotates the whole set 90° about the centre of the set's boxes snapped to the grid: each origin turns about that point and each rotation grows by 90°. **F** flips the whole set to the other side about the vertical line through that centre: each origin's x is mirrored, its rotation negated, its side swapped.
- Placement checks run for each part against the parts not in the set.
- Releasing publishes one `FootprintMoved` per part that changed, then one reroute covering the union of their signal nets. It is one undo entry.
- The selection panel lists the parts in the set and the count; the Inspector shows the first one.

### 11.4 Placement score
- `pcb_core::placement::ScoreIndex::build(board)` holds `score: PlacementScore { wire_mm, crossings }` over the signal nets with two or more pads and fewer than 40, and `with_moved(board, moved)` gives the score with some parts at new poses:
  - `wire_mm`: the sum, over nets, of the length of the minimum spanning tree (Prim) over the net's pad centres. Tracks are ignored, so the score measures placement, not routing.
  - `crossings`: how many pairs of those tree edges, from different nets, cross (proper intersection; touching ends do not count).
- The viewer shows the board's score in the bottom-right of the canvas: `Wire 412.3 mm  Crossings 37`. While dragging it shows the score with the ghost applied and the change in brackets, green when lower and red when higher: `Wire 399.9 mm (−12.4)  Crossings 34 (−3)`.
- The score is cached per head seq. During a drag, only the edges of the moved parts' nets are recomputed, and only they are tested against the others.

### 11.5 Before/after comparison per reroute
- For every stage, the viewer computes `RouteMetrics { track_mm, vias, unrouted_nets, drc }` on the board as it was just before `StageStarted` and as it is at `StageCompleted`:
  - `track_mm`: total length of all segments; `vias`: via count; `unrouted_nets`: signal nets with at least one airwire; `drc`: the count from the latest `DrcReported` at that point (11.9), or `—` when none.
- The Router panel shows a **Last reroute** table for the latest completed stage: a row per metric with before, after and the change (green better, red worse). The heading names what caused it: `after moving J2, U3` when the stage's start follows viewer or Claude moves with no other stage between them, otherwise the stage label.
- The table follows the timeline cursor: it shows the latest stage completed at or before the cursor.

### 11.6 Net classes
- A `NetClass { name, pattern, trace_width_mm, clearance_mm, via_diameter_mm, via_drill_mm }`. `pattern` is a comma-separated list of net-name globs (`*` any run, `?` one character, case-insensitive, matched against the full name and against the part after the last `/`). The special pattern `@power` matches every power-named net.
- `RouteOptions` and `RouteConfig` gain `net_classes: Vec<NetClass>`. A net uses the first class whose pattern matches; nets with no match use the run's default width, clearance and via sizes.
- The router builds one obstacle map per distinct (width, clearance, via size) in use, so each net keeps exactly its own clearance from everything else: a cell is blocked for a net when that net's track there would come closer than the larger of the two clearances to another net's copper. Tracks and vias are created with the class sizes.
- The viewer's Routing parameters section has a **Net classes** table (add, remove, edit name, pattern and the four sizes). It is persisted, sent with every `RerouteNets`, and used by the embedded router. The default list is one class: `Power`, `@power`, 0.4 mm track, 0.2 mm clearance, 0.8/0.4 mm via.

### 11.7 Locks
- `TrackSegment`, `Via` and `Footprint` gain `#[serde(default)] locked: bool`. The KiCad parser reads `(locked yes)` / the `locked` flag and the writer writes it. The sync daemon reads it from KiCad.
- New event `ItemsLocked { segments: Vec<ItemId>, vias: Vec<ItemId>, footprints: Vec<String>, locked: bool }` sets or clears the flag; unknown IDs are ignored.
- Locked copper is never removed by a rip-up: `NetRippedUp` removes only the net's unlocked segments and vias (in `BoardHistory`, in the bridge and in KiCad), and the router keeps locked copper as part of the net it routes (11.8) and as an obstacle for every other net.
- Locked footprints cannot be dragged, rotated or flipped in the viewer (`Locked` issue, always refused) and are not moved by group gestures.
- Viewer: the Inspector has a **Lock**/**Unlock** button for the selected track, via, footprint or net (a net locks all its current segments and vias). Locked tracks and vias are drawn with a small padlock mark at their midpoint when zoomed in past 8 px/mm, and locked parts show a padlock beside their reference.
- Embedded mode publishes `ItemsLocked` to its own history; remote mode sends it as `PublishEvent`. The sync daemon applies it to KiCad (one commit, `pcb-live lock`).

### 11.8 Reroute only what broke
- `RouteOptions` and `RouteConfig` gain `keep_valid_copper: bool` (default false: the old behaviour, which rips up whole nets).
- With it on, for each net to route the router keeps the net's existing copper except:
  1. unlocked segments and vias that violate clearance (with the larger of the two nets' class clearances) against other nets' copper or pads;
  2. unlocked items in a connected group of the net's copper that touches no pad of the net;
  3. unlocked dead ends: repeatedly, a segment with an end that touches no other copper of the net and no pad of the net. Router tracks are chains of 0.1 mm grid steps, narrower than their width, so a step's free end lies inside the next step's copper: when both ends of a segment touch the same item, that item only holds an end that sits well inside it (on a track's centre line, within a quarter of a via's diameter of its centre, or inside a pad).
  Items are connected when a segment end lies within half the wider width of another segment, inside a via's diameter, or inside a pad of the net.
- A neighbouring net whose unlocked copper now violates clearance against the nets being routed (for example a track a moved part's pad now sits on) is pruned the same way and routed in the same run.
- The removed items are emitted as `SegmentRemoved` and `ViaRemoved` (not `NetRippedUp`) before the net is routed. The router then joins the net's remaining groups (each pad and each kept piece of copper belongs to one group): it starts from the group nearest the net's centre and routes to the other groups, using any cell of a group's pads or kept copper as a target.
- A net whose copper already joins all its pads after pruning is counted as routed with no new copper.
- Viewer moves send `keep_valid_copper: true` (the **Reroute only broken copper** checkbox, default on, persisted). Start Route and the MCP tools keep the default unless asked: `pcb_run_route_stage` and `pcb_move_footprint` gain an optional `keep_valid_copper` argument.

### 11.8a Moved parts and their planes
- `RouteOptions` gains `vacated_pads: Option<Vec<Pad>>`, and `RouteConfig` gains `vacated_pads: Vec<Pad>` and `refill_zones_first: bool`. `vacated_pads` holds the moved parts' pads at their places before the move. Viewer moves (and undo/redo of them) send them, and so does `pcb_move_footprint` with `auto_reroute`.
- For each plane net (a net with a copper zone) of a vacated pad that the run does not route:
  1. **Clear what was left behind.** Starting from the copper that touched a vacated pad, unlocked tracks with an end that now meets nothing of the net, and unlocked vias left with no track or pad, are removed (`SegmentRemoved`, `ViaRemoved`), repeatedly. Copper the cleanup never reaches (stitching vias, other pads' fan-outs) stays.
  2. **Fan out again,** before the other nets are routed. A moved pad on no layer of the net's zones, which no longer reaches a via or a plane-layer pad through its copper, gets a short track on its own layer (vias are blocked around it) to the net's nearest via within 2.5 mm, or to a free spot within 2.5 mm over the zone outline, where a new via is placed. A pad that can't be fanned out gets an annotation (`GND (U5.3) not routed to its plane: …`) and counts as an unrouted net.
- A vacated pad's power net with no plane (`+5V` routed by tracks) is routed in the run like a signal net.
- A moved pad counts as routed copper when checking what the move broke (11.8), so a part with only plane-net pads still reroutes the tracks it lands on.
- `refill_zones_first`: the zones are refilled (12.6) after the clearing and published as `ZonesRefilled` before any new copper. Embedded viewer moves set it, and so does the bridge for moves on a board not loaded from KiCad (KiCad refills its own).

### 11.9 DRC markers
- `pcb_router::drc::check_board(board, cfg) -> Vec<DrcMarker>` checks the whole board with a uniform-grid broad phase (cells of 2 mm): copper clearance between items of different nets on a shared layer (the larger of the two nets' class clearances), and tracks and vias closer than `edge_clearance_mm` to the board outline (pads are left out: connectors sit on the edge by design). Pad-to-pad pairs are not checked (footprint geometry). `DrcMarker { kind: Clearance | Edge, a: ItemId, b: Option<ItemId>, layer: LayerId, at: [f64; 2], gap_mm, required_mm }`.
- New event `DrcReported { stage_id: Option<String>, markers: Vec<DrcMarker> }`. Every router run (embedded and bridge) emits it just before `StageCompleted`, for the whole board, and `drc_violations` in `StageCompleted` becomes the number of markers. `StateMeta` gains `#[serde(default)] drc: Option<(u64, Vec<DrcMarker>)>` (seq and markers of the latest report). A `BoardLoaded` clears it.
- New command `RunDrc { options: Option<RouteOptions> }`: the bridge checks its head board and publishes `DrcReported` with `stage_id: None`. The viewer's **Run DRC** button sends it in remote mode; in embedded mode it runs the check on a worker thread (native) or inline (web) and publishes the result to its own history.
- Viewer: markers are drawn as red rings with a cross at `at`, on top of everything, while the **DRC** layer row in the Layers panel is ticked (default on). The Inspector's **DRC** section lists them (`Clearance F.Cu 0.08/0.127 mm P3 ↔ P4`); clicking a row centres the view on it and selects item `a`.

### 11.10 Placement suggestions from Claude Code
- New MCP tool `pcb_suggest_placement { id, reference, x_mm, y_mm, rotation_deg, layer?, reason }` (layer `F.Cu`/`B.Cu`, default the part's current side) emits `PlacementSuggested { id, reference, x_mm, y_mm, rotation_deg, layer, reason }`. A second suggestion with the same `id` replaces the first. The tool returns the suggestion's placement issues and its score change.
- New event `PlacementSuggestionResolved { id, accepted: bool }`. `StateMeta` gains `#[serde(default)] suggestions: BTreeMap<String, SuggestionState { ..the suggestion.., seq, status: Pending | Accepted | Rejected }>`. A `BoardLoaded` clears them.
- Viewer: pending suggestions are drawn as violet dashed ghosts (pads and courtyard) with an arrow from the part's current origin and a badge with the reason. The Inspector's **Suggestions** section lists pending ones with **Accept**, **Reject**, and **Accept all**/**Reject all**. Accept is a viewer move (with placement checks, reroute and an undo entry) followed by `PlacementSuggestionResolved { accepted: true }`; Reject publishes `accepted: false`.
- `pcb_get_board_summary` gains `suggestions` (each with its status), `placement_score` and `overlaps` (pairs of footprints whose courtyards overlap). This is Section 6.2's tool list plus `pcb_suggest_placement`: seven tools.

### 11.11 Find, and net highlight on hover
- The toolbar has a **Find** box. Enter searches, case-insensitively: an exact footprint reference first, then an exact net name, then the first footprint reference or net name that starts with the text. A footprint is selected and centred (zoom kept unless it does not fit, then fitted with 20% margin); a net is selected and its pads and copper are fitted. No match shows a notice.
- Hovering a pad, track or via lightly highlights its whole net (its copper at full brightness, others unchanged, airwires of the net brighter) while nothing on that net is selected. Plane nets are not highlighted on hover.

### 11.12 Bottom view
- A **Bottom view** toolbar toggle (shortcut **B**) shows the board as seen from underneath: the canvas mirrors x about the view centre, B.Cu becomes the active layer when the toggle turns on (and F.Cu when it turns off), and B-side drawings are bright. Every gesture works in this view; board coordinates shown and published are unchanged. In bottom view, F flips about the same board line and R turns the part clockwise on screen (still +90° in board terms).

### 11.13 Phone and tablet (web viewer)
- Touch: one-finger drag on a part (or a selected part's box) moves it; one-finger drag elsewhere pans; two-finger pinch zooms about the pinch centre. Mouse: left-drag on empty board also pans (Shift+left-drag draws a selection box), so panning no longer needs Space or the middle button (both still work).
- The Inspector shows **Rotate 90°**, **Flip**, **Undo** and **Redo** buttons for the selected part(s), so every keyboard action has a button.
- On the web, the default WebSocket URL is `ws://<page host>:9420` (the host the page was served from) when that host is on a local network or VPN: `localhost`, an IP address, a one-word name, or a `.local`, `.lan`, `.home.arpa`, `.internal`, `.localhost` or `.ts.net` name. From a public site (GitHub Pages, Cloudflare Pages) it is `ws://127.0.0.1:9420`, the user's own computer.
- `pcb-bridge --host 0.0.0.0` listens on every interface. The bridge has no authentication: only use it on a trusted network or a VPN such as Tailscale. The web viewer is served with `trunk serve --address 0.0.0.0` from `crates/pcb-viewer`.
- Below 700 px of window width, the viewer starts with the side panels closed (they open from the View menu).

### 11.14 Opening a board file
- When the viewer is not connected to a bridge (the desktop viewer started on its own, or the web viewer), it can open a `.kicad_pcb` file: **Open…** in the toolbar, a file dropped on the window, or (desktop) `pcb-viewer board.kicad_pcb`. On a bridge the board comes from KiCad, so **Open…** is hidden.
- The file is read and parsed off the UI thread (a thread on the desktop, the web worker on the web). The board replaces the current one as a `BoardLoaded` event with source `LocalFile`; the router is stopped and does not start until asked. A file that does not parse leaves the board as it was and shows an error.
- On the web the file never leaves the browser, so the viewer can be served as static files (for example Cloudflare Pages). `trunk build --release` writes it to `dist/web`.


## 12. Finishing Tools (after Section 11)

As in Section 11, every frame and snapshot that was valid before still parses: new fields are `#[serde(default)]` and new events and commands are new enum variants.

### 12.1 Route one connection
- `RouteConfig` and the bridge's stage request gain `connection: Option<Connection { net_name, from: [f64; 2], to: [f64; 2] }>`. With it, the run routes only that net, and only the airwire from `from` to `to`. Nothing is ripped up or pruned. The search starts from the connected group of the net's pads and copper nearest `from` and ends on the group nearest `to`. The other groups are left alone. The run counts one routed net when the two groups are joined.
- New command `RouteConnection { net_name, from, to, options }`, and a new MCP tool `pcb_route_connection { net, from_x, from_y, to_x, to_y }` (eight tools in total).
- Viewer: an airwire can be clicked. It is selected (drawn thick, with its net selected), and **X** or the Inspector's **Route this connection** button routes it, in embedded mode or on the bridge. **Route selected net** in the Router panel reroutes the selected net with `keep_valid_copper`.
- **Undo for routing.** When a stage the viewer started with Route this connection completes, the undo stack (11.2) gets one entry holding the segments and vias the stage added. Undo publishes `SegmentRemoved`/`ViaRemoved` for them; redo publishes them again with the same IDs. Undo of a route is skipped (and dropped) if any of its items is already gone.

### 12.2 Differential pairs
- `NetClass` gains `#[serde(default)] diff_pair_gap_mm: Option<f64>`. Two nets of such a class are a pair when their names, case-insensitively, are equal apart from a suffix pair `+`/`-`, `_P`/`_N`, `P`/`N`, `DP`/`DM`, or `D+`/`D-` (`pcb_core::rules::diff_pairs`). The first of each pair is P.
- When both nets of a pair are in a run, they are routed together, before the other nets:
  - Pairs are routed only when each net has exactly two pads and no kept copper. The ends are the midpoints of the P pad and the N pad nearest it. From each end the pair first leads out square to the line through its two pads, towards the other end, by the larger pad's half-size + clearance + w + gap, so neither track sweeps past its partner's pad; the centre-line search runs between the two lead-out points.
  - A centre line is routed between the ends on a map built with P and N as one net, a track width of `2w + gap` and a via diameter of `2s + via diameter`, where `s = max((w + gap) / 2, (via diameter + clearance) / 2)`.
  - The centre line is offset by `±(w + gap)/2` (vias by `±s`) to give the P and N tracks, with mitred corners. Short stubs join each pad centre to its offset track.
  - P keeps the side its first pad is on. The offsets and stubs are not searched, so before anything is committed they are checked for clearance against the board. If P's side is not the same at both ends (the pair would have to cross), the centre line cannot be routed, or the check fails, the two nets are routed separately and an annotation says `routed uncoupled: <reason>`.
- The viewer's net class table gains a **Pair gap** column (empty: not a pair class). The Nets list marks paired nets with `⇄`.

### 12.3 Pin swap suggestions
- `Pad` gains `#[serde(default)] pin_function: String` (KiCad's `pinfunction`; the parser reads it, the writer writes it and the sync daemon fills it when kipy gives it).
- A **swap group** is a footprint reference and a list of pads that firmware can reassign: pad numbers and ranges (`2-9, 11, 14-20`) and/or pin-function globs (`GPIO*`). The groups are kept in the viewer (persisted), edited in the Inspector's **Pin swaps** section for the selected part.
- `pcb_core::placement::suggest_pin_swaps(board, reference, pads, max) -> Vec<PinSwap { pad_a, pad_b, net_a, net_b, wire_gain_mm, crossing_gain }>`: repeated greedy improvement. Each round it tries every pair of group pads where at least one has a signal net (an unconnected pad can take a net). It applies the swap that lowers `wire_mm + 2 mm × crossings` (the placement score, 11.4) the most, and stops when no swap helps or after `max` swaps. Power nets, plane nets and pads with tracks or vias on them are not moved.
- Viewer: **Suggest swaps** lists the swaps with their gains and draws each as a cyan double arrow between the two pads. Nothing changes on the board: the swaps belong in the schematic and the firmware pin map. **Copy list** copies them as text (`U201 pad 12 (GPIO7) ⇄ pad 15 (GPIO10): /A3 ⇄ /D5`).

### 12.4 Length report
- A new dock panel **Lengths** (a tab beside Timeline) has a row per net: routed track length, via count, and the airwire length still unrouted. It can be sorted by any column and filtered by name.
- **Length groups** (persisted): a name and a comma-separated list of net-name globs, as for net classes. Each group shows its nets, its shortest and longest routed length, and the skew (longest − shortest), in red when the skew is over the group's limit (optional, mm). Clicking a net selects it.

### 12.5 Track edits in KiCad reach the bridge
- The sync daemon reads KiCad's tracks and vias every 0.5 s (`KiCadPort.read_copper()`), when no stage is in progress and nothing is waiting to be written. It compares them with its baseline:
  - a new track or via → `SegmentAdded`/`ViaPlaced`;
  - a deleted one → `SegmentRemoved`/`ViaRemoved`;
  - a changed one → removed then added, with the same ID;
  - a changed lock flag → `ItemsLocked`.
- Arc tracks are added and removed as their chords, as in the snapshot. Events go out with source `KiCad10Ipc`, so the daemon ignores them when they come back.
- The baseline is replaced whenever the daemon writes to KiCad (route commits and locks): the write and the re-read happen in one KiCad call, and a poll that started before a write is thrown away. So the daemon never reports its own writes back.

### 12.6 Zone refill without KiCad
- `pcb_core::zonefill::refill(board, cfg: &FillConfig) -> Vec<Zone>` refills every copper zone (not keep-outs):
  - It works on a raster of `grid_mm` (default 0.1 mm) cells inside the zone outline.
  - It removes cells closer than the clearance to another net's copper on that layer (the larger of `clearance_mm` and that net's class clearance), closer than `edge_clearance_mm` to the board outline, or inside a keep-out that forbids pours.
  - It drops islands that touch no copper of the zone's net. The net's own pads join the pour solidly (no thermal spokes).
  - It traces the result into polygons with holes, joined by slits as KiCad's fills are. The result is an approximation; KiCad's own fill replaces it whenever the sync daemon refills.
- Embedded viewer: after each completed stage and each move gesture, the board's zones are refilled (worker thread natively, inline on the web) and published as `ZonesRefilled`. The **Refill zones** button in the Router panel does it by hand.
- Bridge: after each stage it runs, and on the new `RefillZones` command, unless its board was loaded by the sync daemon (`BoardLoaded` source `KiCad10Ipc`), which refills in KiCad instead.

### 12.7 Plane connection check
- `pcb_core::ratsnest::plane_report(board) -> Vec<(NetId, ItemId)>`: for each net with a filled zone, the pads that are not in the same connected island as the net's largest fill (by bounding-box area).
- `DrcKind` gains `Unconnected`. `drc::check_board` adds one `Unconnected` marker per such pad (`a` the pad, `b` none, at the pad centre), so they appear in DRC reports and counts.
- Viewer: Unconnected markers are drawn as orange rings, and the DRC list shows them as `Unconnected GND U5.3 (plane)`.

### 12.8 Reference designators
- Each footprint's reference is drawn at the centre of its box (the pads and drawings), the way KiCad draws `${REFERENCE}` on the fab layer. Its height is 40% of the box's smaller side, at most 1.5 mm and at least 6 px on screen (hidden below that). It uses the colour of its side's fab layer, bright for the active side. A **References** row in the Layers panel shows or hides them (default on).

### 12.9 Measure tool
- **Measure** (toolbar toggle, key **M**): the first click sets point A and the second sets B. Each click snaps to the centre of the pad or via under the pointer, else to the grid when grid snap is on. The canvas shows a ruler line and `Δx 1.250  Δy 0.400  d 1.312 mm  17.7°`.
- When both clicks hit copper items of different nets, the edge-to-edge gap between them is shown too (`gap 0.142 mm`, from `pcb_router::drc::item_gap`). A third click starts a new measurement; Esc or M ends the tool.
