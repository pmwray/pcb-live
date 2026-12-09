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
3. **Right — `Inspector` and `Router`,** two tabs in one dock (Inspector in front; either can be dragged out on its own):
   - `Inspector`: the selected item (Footprint / Track / Via / Annotation properties), its Explain answers (14.2), DRC list, suggestions, decoupling, pin swaps and part rules.
   - `Router`: embedded router controls: `Start Route`, `Pause / Resume`, `Step Net`, `Step Wavefront`, `Rip Up Selected Net`; routing parameters: Trace width (`mm`), Clearance (`mm`), Via diameter/drill (`mm`), Via cost, Wavefront emit interval (`N` iterations, default `250`, `0` = off); net classes and the last reroute.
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
- Viewer: **one pending suggestion is drawn at a time**, so many don't cover the board: the one picked in a list (the Inspector's Suggestions, or a placement run's list in the Assistant tab), or else the first one for the selected part. It is a violet dashed ghost (pads and courtyard) with an arrow from the part's current origin and a badge with the reason. Picking a suggestion brings it and its part into view; picking it again hides it; accepting or rejecting the shown one shows the next. The Inspector's **Suggestions** section lists pending ones with **Accept**, **Reject**, and **Accept all**/**Reject all**. Accept is a viewer move (with placement checks, reroute and an undo entry) followed by `PlacementSuggestionResolved { accepted: true }`; Reject publishes `accepted: false`.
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
- The menu bar shows the viewer's version at its right (`pcb-live 0.2.1`), so it's plain which release is running.
- Below 700 px of window width, the viewer starts with the side panels closed (they open from the View menu).
  - On the web the width is the browser window's (`innerWidth`): the first frame can come before the canvas is sized, at the browser's default 300 px.
  - The board-only start is for that visit only. Until a panel is opened, the saved layout stays the one from before, so a phone visit never leaves a wide window with no panels. A saved board-only layout (from 0.1.0) is replaced by the default on a wide window.
  - The layout is saved under a versioned key (`dock_layout_v2`), changed whenever a panel is added, so a layout saved before can't hide the new panel.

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


## 13. Companion Parts (after Section 12)

As in Sections 11 and 12, every frame and snapshot that was valid before still parses: new fields are `#[serde(default)]` and new events and commands are new enum variants.

A chip's decoupling capacitors belong next to its power pins. When the chip moves, they should move with it, and when one ends up far from its pin, the viewer should say so. (On the A500 board a latch was moved without its caps, and no check caught it: its four VCC pins ended up more than 11 mm from the nearest cap.)

### 13.1 Finding companions
- **Ground net:** a net whose name, after the last `/`, case-insensitively is `GND`, `VSS`, `0V`, or starts or ends with `GND` (`AGND`, `GNDA`, `DGND`, `GND_ISO`). `pcb_core::model::is_ground_net_name`.
- **Rail:** a power-named net (`is_power_net_name`) that is not a ground net, or a net that a decoupling-style capacitor (two pads, reference `C` followed by a digit) joins to a ground net. The second clause catches rails named like signals, such as `/Core and Bus/DVDD` or `VREG_AVDD`. `pcb_core::placement::rail_nets`.
  - Under the second clause, when any pad on the net has a pin function (KiCad's `pinfunction`), at least one of them must be a supply pin (`is_power_pin_function`): it starts with `+`, or contains `VDD`, `VCC`, `VBUS`, `VIN`, `VOUT`, `VREG`, `VBAT` or `VSYS`, or is a power-named net name. A net with no pin functions at all (older boards) is a rail by the capacitor alone.
  - This keeps signals with a cap to ground from being rails: a debounce cap on a button line (`~{FREEZE}` on the A500), an RC on an enable pin (`ESP_EN`) and a crystal's load caps (`XIN`). A resistor to ground never makes a rail, so pull-downs don't either.
- **Decoupling capacitor:** a footprint with exactly two pads, whose reference starts with `C` followed by a digit, with one pad on a ground net and the other on a rail.
- **Owner:** among footprints with three or more pads that have a pad on the cap's rail, the one with the rail pad nearest the cap's rail pad (centre to centre). The cap is that footprint's **companion** when the distance is at most `companion_max_mm` (default 10 mm). Otherwise it has no owner. The nearest rail pad is the cap's **pin**, and that distance is its **pin distance**.
- **KiCad groups override this.** `Footprint` gains `#[serde(default)] group: Option<String>` (the uuid of the KiCad group it belongs to, the innermost one if groups nest). The parser reads `(group … (members …))` and the writer writes it back. The sync daemon fills it when kipy exposes groups, and leaves it empty otherwise. Footprints in the same group always move together, whatever their kind. When a group holds exactly one footprint with three or more pads, the group's decoupling caps are its companions, wherever they sit. A cap that is in a group is never claimed by an owner outside its group.
- `pcb_core::placement::companions(board, cfg) -> CompanionMap { owner_of: BTreeMap<String, String>, of_owner: BTreeMap<String, Vec<String>>, links: Vec<DecapLink { cap, owner: Option<String>, pin: Option<String>, rail: NetId, distance_mm: Option<f64> }> }`. It is cached per head seq, like the placement score (11.4).

### 13.2 Moving with companions
- A **Move companions** toolbar toggle (default on, persisted). While it is on, every viewer move of a part (drag, rotate, flip, a set gesture, undo and redo, and accepting a suggestion) also moves its companions and its group members.
  - They get the same rigid transform as the part, about the part's origin: the same translation, the same rotation about the origin, and on a flip the same mirror and change of side. A cap under a top-side chip on B.Cu stays under it; flipping the chip to the bottom brings the cap to the top.
  - A companion that is also in the selected set is moved once, by the set gesture.
  - A locked companion (11.7) stays where it is, and the notice says so (`C212 is locked and stayed`).
- **Alt** held at the start of a drag, rotate or flip moves the part alone, as if the toggle were off.
- While dragging, the companions are drawn as ghosts with the part, and the placement checks (11.1) run on them as well. A companion's overlap with its own owner or with another companion of the same owner doesn't count. A companion's issues refuse the move in the same way as the part's.
- Releasing publishes one `FootprintMoved` per part that changed, companions included, and their pre-move pads go in `vacated_pads` (11.8a), so their plane fan-outs are cleared and redone. The reroute covers the union of the moved parts' nets. It is one undo entry.
- `pcb_move_footprint` gains an optional `move_companions` (default true), with the same behaviour.

### 13.3 Decoupling check
- `pcb_core::placement::decoupling_report(board, cfg) -> Vec<DecouplingIssue>`, with `cfg.decap_max_mm` (default 5 mm, persisted, editable in the Inspector):
  - `PinWithoutCap { reference, pad, rail, nearest_cap: Option<(String, f64)> }`: a rail pad of a footprint with three or more pads that has no decoupling cap on its rail within `decap_max_mm`. Pads of a footprint whose value contains `DNP` are skipped, and so are rails that reach the footprint only through a single pad of a two- or three-pad part (regulators' and switches' own inputs are left to the user).
  - `CapFar { cap, owner, pin, distance_mm }`: a companion whose pin distance is over `decap_max_mm`.
  - `CapUnowned { cap, rail }`: a decoupling cap with no owner within `companion_max_mm` (often left over after a part was swapped or moved).
- Several rail pads on one footprint each need their own cap within the limit: one cap does not cover pins on opposite sides of a 48-pin chip.
- `DrcKind` gains `Decoupling`. `drc::check_board` adds one marker per issue: at the pad for `PinWithoutCap`, and at the cap for the other two. They are drawn as yellow rings, and the DRC list shows them as `Decoupling U201.18 (+3V3): nearest cap C203 at 7.8 mm`. `DrcMarker` gains `#[serde(default)] detail: Option<String>`, which holds that text. They count as warnings, not errors (`DrcKind::is_warning`): `StageCompleted::drc_violations` leaves them out (`drc::violations`), and the viewer shows their count separately. The copper checks alone are `drc::check_copper`, which a reroute that keeps valid copper (11.8) uses to find broken items.
- `RouteOptions` gains `decap_max_mm`, so a viewer's setting reaches the bridge's DRC.
- The placement checks (11.1) gain `DecouplingFar { cap, owner, distance_mm }` while dragging a cap away from its pin. It is a warning, shown under the ghost, and never refuses the move.
- Inspector: for a selected part, a **Decoupling** section lists each rail pad with its nearest cap and distance (red over the limit), then the part's companions. For a selected cap, it shows its owner, pin and distance, or "no owner".
- `pcb_get_board_summary` gains `decoupling` (each issue with its DRC-list text) and `companions` (`of_owner`). Its `drc_markers` counts violations only, and a new `drc_warnings` counts the decoupling warnings.
- `pcb_move_footprint`'s result gains `moved` (the part, then its companions and group members) and `stayed` (locked companions left where they were).

### 13.4 Acceptance
- On the A500-ARClone board as it stood on 2026-12-07:
  - The report gives `PinWithoutCap` for all four VCC pins of U201 (pins 7, 18, 31 and 42).
  - It gives `PinWithoutCap` for U203 pins 18 and 31, whose nearest cap is about 8 mm away.
  - It gives `CapFar` or `CapUnowned` for C206 and C209, the caps left behind at (181, 136) and (187, 136).
  - It gives no issue for U205 (RP2354B), U207 or U211.
- Dragging U206 in the viewer moves C215 and C218 with it, keeps them on B.Cu, and leaves their pin distances unchanged. With Alt held, U206 moves alone and the two caps get `CapFar` markers.
- Unit tests cover ground and rail detection, owner choice when two chips share a rail, group override, and the flip transform of a B.Cu companion.


## 14. Assistant in the Web Viewer (after Section 13)

The design and its reasons are in `docs/webllm-assistant-design.md`. As before, every frame and snapshot that was valid before still parses. **This section applies to the web viewer only:** the desktop viewer and `pcb-bridge` don't change, apart from the shared `pcb-core` code named below.

The rule throughout is that **code computes the facts and makes every change; the model reads, explains and proposes.** The model never receives the board file. It never sees anything but facts packets and query results, and it never changes the board except through an action button the user applies.

Build in four waves (14.11), each with its own acceptance gate.

### 14.0 Shared definitions
- **Assistant:** the WebLLM model in its own Web Worker, plus the panels that show its answers.
- **Facts packet:** the JSON that code builds for one request (14.3). It is the only board knowledge the model receives.
- **Decision step:** a point where the model must choose from a list that code provides: a query type, action buttons, or a ranking of candidates.
- **Action button:** a button under an answer that runs an existing viewer command. Code builds the menu of possible buttons, and the model can only choose from it by ID.
- **Assistant backend:** `trait AssistantBackend { fn decide(&self, packet, choices: &[Choice], max: usize) -> Vec<(ChoiceId, Option<f64>)>; fn write(&self, packet, instruction) -> TokenStream; fn embed(&self, texts) -> Vec<Vec<f32>>; }`. Section 14 has one implementation, the browser backend (14.1). A later Cloudflare Workers AI integration adds a cloud one.

### 14.1 Model worker, models and loading
- **The worker.** WebLLM's worker engine runs in a third Web Worker, `assistant-worker.js`, started on first use. Rust talks to it through a small JS shim (`assistant.js`, loaded by Trunk) using JSON messages, as for `pcb-worker` (9.6):
  - The messages are `pcb_core::assistant::ModelRequest` and `ModelResponse` (`#[serde(tag = "type", content = "payload")]`). Rust builds the prompts from the packet and the choices (`decide_messages`, `write_messages`), so the shim and the worker hold no prompts:
    - Requests: `Load { model_id }`, `Decide { request_id, messages, schema, max }`, `Write { request_id, messages }`, `Embed { request_id, texts }`, `Cancel { request_id }`.
    - Responses: `Unavailable { reason }` (no WebGPU, or no shim), `LoadProgress { progress, text }`, `Loaded { model_id, load_ms }`, `Decision { request_id, json, probabilities }`, `Token { request_id, text }`, `Done { request_id }`, `Embedded { request_id, vectors }`, `Error { request_id, message }`.
  - The shim runs requests one at a time, in order. `Cancel` stops the running one or drops a queued one.
  - WebLLM is loaded from `esm.run`, pinned to `@mlc-ai/web-llm@0.2`.
  - The desktop viewer has no model link: every `Load` answers `Unavailable`, so Explain answers from templates there.
- **Decisions are always constrained.** `Decide` uses WebLLM's JSON-schema output (`decide_schema`: `{"ids": [...]}`, each from `choices`, at most `max`), and code checks the reply again (`read_decision`): unknown and repeated IDs are dropped. An unreadable or empty decision falls back to the template's buttons. If the engine's grammar fails (WebLLM 0.2 sometimes rejects the model's own tokens, and its plain JSON mode then fails too), the decision is asked for again with no format; code still checks it the same way, so a button can't be made up. The eval suite counts these as `unconstrained`. A choice's probability is returned when the engine gives one.
- **An Explain with the model loaded** shows the template's buttons at once and sends `Write` with them; the answer streams in under the button. Code picks the buttons, not the model: on the eval suite the default model chose them worse than the templates' rules (DRC 0.51 against 1.00, airwires 0.60 against 1.00; it nearly always picked a select and a highlight, even where refilling the zones was the fix). `Decide` stays for asking the board (14.8), and the eval page's `--decide-model` measures whether a model has earned the choice. If the model fails, the template answer comes back, noting why. A new Explain, or closing the answer, cancels the request.
- **The model list.** A short list in settings: a 1–1.5B model (about 1 GB), the default, plus larger 4-bit models for desktop GPUs. The default was a 3–4B model until the eval suite ran: Qwen 2.5 3B gave gibberish on a GPU with a 256 MB storage-buffer limit, while the 1.5B named the board's parts and nets well and invented almost none; the 3B has since left the list. Only one model is loaded at a time, and the choice is remembered (a remembered model no longer on the list falls back to the default). The list is `pcb_core::assistant::MODELS`, as WebLLM's prebuilt builds:

  | Model | WebLLM build | Download | GPU memory (WebLLM) |
  |---|---|---|---|
  | Qwen 2.5 1.5B (default) | `q4f16_1` | about 1 GB | 1.6 GB |
  | Phi 3.5 mini (3.8B) | `q4f16_1` | about 2.2 GB | |
  | Gemma 4 E2B | `q4f32_1` | about 2.8 GB | 3.9 GB |
  | DeepSeek R1 Distill (Llama 8B) | `q4f32_1` | about 4.5 GB | 6.1 GB |
  | Qwen 3.5 9B | `q4f32_1` | about 5.1 GB | 7.5 GB |

  - **Reasoning models.** DeepSeek R1 and Qwen 3.5 think in a `<think>` block before answering. The shim (and the eval page) runs them with WebLLM's `enable_thinking: false`, which fills in an empty block, so the token budgets go to the answer; a `<think>` block that still comes through is left out of decisions and of streamed text.
  - Each entry shows its size and its eval-suite score per feature (14.10). The scores ship as `assistant-evals.json`.
  - **Test on this device** loads the selected model and times its load and its answer speed on a fixed request.
  - Every answer notes which model wrote it.
  - Explain uses the model only when the **chosen** model is loaded. When another model is loaded, or none, Explain answers from templates and offers to load the chosen one (unless the user chose **Not now**); an Explain made while a model loads waits for it. When a model finishes loading, a template answer that is showing is written again by the model.
  - A template answer has **Write with <model>** while the chosen model can load, so the model can still be brought in after **Not now** or a change of model.
  - The Assistant tab says when the loaded model isn't the chosen one.
- **The download.** The model downloads on first use, after asking. The first Explain or question shows the model's name and size, with **Download** and **Not now**. A progress bar shows in the Assistant tab, and the pending request runs when the model is loaded. WebLLM's browser cache keeps the model afterwards.
- **No WebGPU, or no model yet.** Explain (14.5–14.7) answers from templates (14.3), with the same action buttons. Ask the board and datasheet drafting show "needs the assistant model" and an explanation. Placement proposals still work, ranked by score; only a typed goal needs the model.

### 14.2 Where answers appear
- **Explain buttons in the Inspector:**
  - in each row of the DRC list (11.9), as a **?** button that also picks the marker;
  - in the Inspector for a selected airwire (12.1), when its last route attempt failed;
  - in the Inspector for a selected part.

  The answer streams into the Inspector under the button. Each target keeps its own answer: Explain on a part leaves the DRC row's answer showing, and **Explain again** or **×** touches only its own (up to eight answers are kept; the oldest goes first). With the model loading, every template answer showing is rewritten once it is ready.
- **The Assistant tab** in the bottom dock, beside Timeline and Lengths, holds Ask the board (14.8), placement goals (14.9), part tables (14.8a) and the model download progress.
- **Checked links.** In every answer, code finds part references, `ref.pad` pins and net names that exist on the board, and turns them into links that select and centre the item, as Find does (11.11). A name that looks like a reference or net but isn't on the board is struck through.
- **History.** Ask the board keeps its answers per board, saved with the viewer settings (browser storage on the web):
  - The key is the board name plus the outline's bounding box, so two boards with the same name but different outlines keep apart.
  - Each answer is stamped with a fingerprint of the board it was written for: a hash of the footprint poses, tracks and vias. The answer is marked **out of date** when the board as drawn (head or scrubbed cursor) has a different fingerprint. Reloading the same board keeps the answers current.
  - Up to 20 answers are kept per board, oldest dropped first. They are listed newest first under **Earlier on this board**, each with its question, model and out-of-date mark.
  - **Forget these answers**, or the × beside an answer, clears this board's history.

### 14.3 Facts packets and templates
- `pcb_core::assist` builds the facts packets (serde types, also unit-tested natively):
  - `DrcFacts`: the marker, both items (kind, net, net class, layer, owning part and pad), the gap and required gap, and the parts and nets within 2 mm.
  - `AirwireFacts`: the net, both ends, and the blockers at each end (14.6).
  - `PartFacts`: pose, side and value; the net on each pad; companions and decoupling issues (13.1, 13.3); unrouted nets; overlaps; pin-swap suggestions (12.3); part-table misses (14.8a).
- Every packet carries an `actions` list: the action buttons that make sense for it, each `{ id, label, command }`.
- **Templates:** one fixed-text explanation per DRC kind and per blocker kind, filled in from the packet. They are the fallback (14.1), the model's examples in its prompt, and the eval baseline (14.10).
  - The template's text is the example in the write prompt. Its button picks are not shown in the decide prompt: shown them, a model copies them, and the eval suite can't tell whether it chooses. The decide prompt's menu says what each button does (`ActionCommand::effect`: whether it only looks, or what it changes).

### 14.4 Action buttons
- The template picks up to three of the packet's `actions` (14.1: code picks, not the model), and the model writes one sentence for each.
- **Looking actions run on click:** select, centre, highlight a net.
- **Board-changing actions preview first:**
  - a route as a dashed path, from a dry run of the router;
  - a move as a violet ghost, as for suggestions (11.10);
  - a rip-up as the affected copper dimmed.

  **Apply** runs the command as a normal viewer action, with placement checks, a reroute where it applies, and an undo entry. **Cancel** drops the preview.
- **On a KiCad-linked bridge** (the head board came from a `BoardLoaded` with source `KiCad10Ipc`), the menu only offers:
  - looking actions;
  - route one connection (12.1);
  - moves;
  - a reroute of one signal net.

  Rip-ups, multi-net reroutes and power-net reroutes are left out, and the template or model may suggest them in words. This is a filter on the menu, so it can be lifted later.

### 14.5 Explain a DRC marker (wave 1)
- Explain on a DRC row builds `DrcFacts` and asks for:
  - what is wrong, in one or two sentences;
  - the likely cause (for example a duplicate segment, a track too close to a fine-pitch pad, or a class clearance tighter than the board's);
  - up to three action buttons.

### 14.6 Why won't this route (wave 1)
- `pcb_router::blockers::airwire_blockers(board, cfg, net, from, to) -> AirwireBlockers`. For each end, it reports:
  - whether the pad can leave on its own layer, and in which directions;
  - whether a via fits within 1.5 mm, and what blocks it if not;
  - the items that close off the escape: tracks, pads and vias, with their nets and parts;
  - whether another layer was excluded (for example In1.Cu).

  Each end is classed as `BoxedIn`, `NoViaRoom`, `LayerExcluded` or `PathBlocked`.
  - Escapes are eight probes, 45° apart, of a track of the net's width reaching 1 mm past the pad's edge, checked against other nets' copper with their class clearances, the board edge and track keep-outs.
  - A via spot counts only if a straight track reaches it, and a probe from it is free on another allowed layer. Spots in the pad count, as the router places vias there. A through-hole pad on two allowed layers is its own via, so it is never `NoViaRoom`, but it adds no way out beyond its own probes.
  - `BoxedIn`: no free probe and no via way out. `LayerExcluded`: the same, but a probe is free on an excluded layer the pad is on. `NoViaRoom`: a probe is free, but no via way out. `PathBlocked`: the end can leave; its blockers are the items across the straight way to the other end, nearest first. At most six blockers per end.
- The router records failed airwires from its last run: `RouteSummary::failed_airwires`, each `{ net, from, to, reason }`, from the nearest point of the net's routed part (snapped to a pad within two grid steps) to each group it could not reach. Explain on one builds `AirwireFacts` and asks for the reason and the way out. Ways out include:
  - shove the named tracks in KiCad's interactive router;
  - swap pins (12.3);
  - move a named part;
  - allow a layer.

  Action buttons cover the ones the viewer can do.

### 14.7 Review this part (wave 1)
- Explain on a selected part builds `PartFacts` and asks for a short review:
  - decoupling first;
  - then unrouted nets, overlaps and pin swaps;
  - then part-table misses (14.8a).

  The answer has up to three action buttons.

### 14.8 Ask the board (wave 2)
- **Read-only query tools.** Each is a `pcb_core::assist::query` function with a JSON schema:
  - **Nets and parts:** `find`, `net_info`, `part_info`.
  - **Routing state:** `unrouted` (with blockers, 14.6), `lengths` (12.4), `layer_usage`.
  - **Checks:** `drc_markers`, `decoupling` (13.3), `part_rule_misses` (14.8a), `placement_score`, `overlaps`.
- **Calls.** Each call is `{"query": <type>, "names": [...]}`, with at most three names copied from the question (`assist::query::QueryCall`). Code validates every name against the board, for example that a net or part exists and a layer name is valid, and runs the query on the board as drawn (the timeline cursor). Results are capped at 20 items of a kind, with the rest counted.
  - **Names resolve without guessing:** a net by its full name, case aside, or by its leaf (`VUSB` for `/Power and USB-C/VUSB`) when only one net has that leaf; a part by its reference, or by its value when exactly one part's value contains it (`ESP32`); a layer by its KiCad name, or top/front/bottom/back.
  - A part given to `net_info`, or a net to `part_info`, is answered as what it is. Placeholders ("none", "all", a query's own name) are dropped.
  - A bad call returns an error naming the closest matches, never a guess. The model sees it and says what wasn't found.
- **On larger models:** one `Decide` plans up to four calls (`{"calls": [...]}`). The model then writes the answer from the results, and sees the last two turns for follow-ups.
- **On small models, intent-first mode:** one `Decide` picks a single query type and copies the names from the question. Code runs that query, and the model words the answer. Follow-ups and multi-part questions need a larger model. The default model is small (14.1), so this is the usual mode.
- **The Assistant tab** has the question box at the top. The answer's names are links, as in Explain (14.2), and the queries code ran are listed under it, each with its result on hover. With no model, the question waits for the download offer; if the model is declined or can't load, it says Ask the board needs the model.
- `assistant::ask` builds the plan and answer prompts. With no model's words (an empty answer or a failure), the query results show as they are.
- Geometry queries (items near a point, gaps, distances) are not included. The Measure tool (12.9) covers them.

### 14.8a Part requirement tables (wave 3)
- **Storage.** Tables live in the sidecar file `<board>.pcblive.json`, saved in browser storage and exportable and importable as a file. A table is `PartRules { reference_or_value, rules: Vec<PartRule>, source, pins: Option<PinMap> }`; `pins` holds pin names from the datasheet's pinout table (pad number to name, and where they came from). Each `PartRule` has:
  - a `kind`, one of:
    - `CapsPerRailPin { rail_glob, min_count, value, max_mm }`;
    - `BulkCap { rail_glob, min_uf, max_mm }`;
    - `StrapPin { pad, level: High | Low | Float, via: Option<String> }`;
    - `RailVoltage { rail_glob, min_v, max_v }`;
  - a `quote` and a `page`;
  - `confirmed: bool`.
  - `value` may list alternatives (`10n/22n`); `max_mm` left empty uses Section 13's distances; `via` names the pull resistor's value.
  - A table applies to a part by reference, or when the part's value contains its key (3 characters or more).
- **The check.** Code checks confirmed rules only (`pcb_core::part_rules::check_part_rules`).
  - A rail glob matches a pad's pin name (its `_<pad>` suffix dropped) or its net name, full or leaf. A pad the board gives no pin name takes the table's `pins` name, if any; a name the board gives wins. Pin names win when any pad matches by name, so a feedback pin on the same net isn't taken for a supply pin.
  - `CapsPerRailPin` and `BulkCap` use Section 13's distances. The caps counted are every two-pad `C<digit>` part with one pad on ground, so a cap on a signal pin (NRST's 100 nF) counts though Section 13 doesn't take it for decoupling. Caps go to pins nearest first, each counted once; values match within 20 %.
  - `StrapPin` checks the pad's net and its pull resistor's other net.
  - `RailVoltage` reads the voltage from the net name (`+3V3` is 3.3 V).
  - A miss is a `DrcKind::PartRule` marker, which counts as a warning. It names the pad, the rule and its page, for example `U201.7 (+3V3): 0 of 1 100nF caps per VCC pin within 5 mm; nearest at 18.3 mm (p. 13)`.
- **Reading a datasheet.**
  1. Drop a PDF on a selected part. pdf.js extracts its text with page numbers, in the browser.
  2. Code splits the text into sections by headings and pages. Supply names whose subscript the PDF set apart are joined up: `V DD /V SS` reads `VDD /VSS`, and `V DDIOx` reads `VDDIOx`. After a number, a lone `V` joins only a supply's subscript (`15 V SS` in a pinout row), so `3.3 V DC` stays.
  3. Sections are ranked by keywords (VDD, decoupling, bypass, 100 nF, recommended operating, strapping, boot, layout), and by meaning with a small embedding model run with Transformers.js (`embed`, downloaded on first use, about 25–100 MB).
  4. The extracted text and its index are kept in browser storage per part number.
  4a. **Pinout table** (`pcb_core::assist::pinout`). On pages that mention pin definitions, functions, descriptions, assignments, configuration or a pinout:
     - The package columns are the longest run of lines holding only package names (`LQFP64` / `LQFP48` / `LQFP32` / `TSSOP20`); a table with none has one column (TI's `7 VCC — Power Pin`).
     - A row starts with exactly one number (or `-`) per column, at least one a number, then the pin name on the same line or, with two columns or more, the next. A pin name has a capital and at most one small letter (`VDDIOx`, `nRST`, `1Q1`), so headings (`1 Pin Functions`) and contents lines (`....`) are not rows. ST's variant rows (`18 (4) - - - PF4` beside `18 (5) - - - VSS`) have fewer cells and are left out. A number named twice in a column keeps its first name.
     - The column for the part: none whose numbers include one with no pad, or that covers under half the part's numbered pads. Of the rest, the best score wins: a pad the board names the same scores 2 (another name loses 1); a supply pin on a rail or a ground pin on ground scores 1, the other way round loses 2; up to 3 for the share of pads covered. A best score under 0 gives no names.
     - The pin names go to drafting (step 5) and are kept in the table's `pins` when the draft ends; the Inspector's table says how many pads were named and from which column and page.
  5. From the top sections, up to 12 sentences that read like rules (a value with a unit near a supply or strap word) go to the model, **one short request per sentence**. Pages are the PDF's own page numbers.
     - Long prompts back to back reset some GPUs, and the small model drafts one sentence far better than a page.
     - **The board's names.** Before the model reads a sentence, each supply name in it is written the way the part names it on the board (`draft::for_part`):
       - a pin with that name, spelt as the board spells it;
       - for a placeholder (`VDDIOx`), the pins it stands for (`VDDIO2`), or `VDDIO1/VDDIO2` when there are several; numbered pins (`VDD_1`, `VDD2` for `VDD`) likewise;
       - with no such pin, a supply net with that name or with it as a word (`+3V3_VDDA` for `VDDA`).

       The prompt lists the part's supply pins (supply pin names only), or its supply nets when its pins have no names. When drafting ends, the status says which names were read as which. The rule's quote stays the datasheet's own sentence.
  6. The model gives up to two rules per sentence, and code checks each before it is kept:
     - a cap or voltage rule's rail must be one of the part's supply names (a pin with a supply pin name, `VDD`, `VDDA`, `VBAT`…, or a supply net it is on: a power-named net, or one that meets such a pin), or a pin or net of the part that the sentence itself names (`NRST`). So a pin the model made up (`PA7`, offered by nothing in the sentence) is dropped. A strap may name any pin or net on the part. Nothing is ground;
     - every capacitance must appear in the sentence (a unit slip such as 4.7 nF for 4.7 µF takes the sentence's value);
     - the unit decides the kind: under 1 µF is a cap per pin, 1 µF or more a bulk cap;
     - a voltage range must use numbers the sentence states;
     - the quote and page are the sentence's own, never the model's.
  6a. **Code's rules.** A sentence about capacitors (decoupling, a capacitor, a bypass cap) also gives, without the model, a cap per pin for each pin or net of the part it names, supply or signal (up to four; ground left out; supply names read as the board names them): "Each power supply pair (VDD/VSS, VDDA/VSSA) must be decoupled" gives VDD and VDDA, "Recommended NRST pin protection … the external capacitor" gives NRST. The value is the sentence's when it names one pin and one capacitance (1 µF or more: a bulk cap), else none.
  6b. **Merging.** A rule that an earlier one covers (the same kind on the same rail, its details unset or the same) is left out; one that covers earlier unconfirmed rules replaces them, so a 10 nF cap per VDDA pin replaces a bare cap per VDDA pin and brings its own quote. Confirmed rows stay. The same merge adds drafted rules to a table.
  7. Every drafted row shows its quote and page and starts unconfirmed. The Inspector's **Part rules** table confirms, edits or deletes each row, and shows each confirmed row's misses under it.
- There is no OCR. A PDF with no text layer says so.

### 14.9 Placement proposals (wave 4)
- **Requests.** The Assistant tab's **Placement proposals** has a goal box (which may be empty) and two buttons:
  - **Suggest for selection**: the selected parts.
  - **Find worst**: the five parts with the largest share of `wire_mm + 2 mm × crossings` (11.4). A tree edge's length is split between the parts at its ends, and a crossing's 2 mm between the parts at its four ends.
    - Left out: locked parts, companions (they move with their owner, 13.2), and parts placed by the case rather than the wiring. The last are those whose reference starts with J, CN, H, MH, TP or FID.
- **Candidates** (`pcb_core::placement::propose`, run on the task worker, 9.6, as `Propose`):
  - **Where it looks:** each part is tried on a grid in two squares, ±15 mm round the centre of the pads it shares signal nets with and ±6 mm round where it is now. On a full board the free spots are often a short nudge away.
    - The grid is 2 mm, then 1 mm and 0.5 mm round the best.
    - Four rotations; both sides only if the part has no companions.
    - Its companions move along (13.2), unless **Move companions** is off.
  - **What it keeps:** a pose counts only when the part and every companion pass the placement checks (11.1) and the score drops.
    - Up to five are kept, at least 3 mm apart. Besides the best by score, these are kept when they qualify: the best on the part's own side, the best with no turn, and the shortest move. That leaves a goal something to choose.
  - **Speed:** Find worst takes about 0.4 s natively on the A500 board. `ScoreIndex::prepare` works out the score's "before" once per part, so each pose only builds its own trees.
- **Choosing.** The model reads the goal once per run and names the kind of spot it asks for (`assistant::place::Goal`):
  - the best score;
  - near a part the goal names;
  - the top side, or the bottom side;
  - no turn;
  - the shortest move.

  Code ranks every part's candidates by that, ties going to the score, and publishes the top three as `PlacementSuggested` (11.10). Each carries a reason that code writes from the numbers: `On the top side: wire −41.5 mm, crossings −91.`
  - **Why the model doesn't rank:** asked to rank the candidates itself, the default model put the goal's spot first in 2 of 10 eval goals. That is no better than ranking by score, and some of its reasons were wrong.
  - An empty goal, or no model (after **Rank by score** on the download offer), ranks by score.
  - A new run, **Cancel** or **Reject all** rejects the last run's pending suggestions. Accept and Reject work as before.

### 14.10 Eval suite
- `crates/pcb-viewer/assist-evals/` holds cases built from real boards, starting with the A500-ARClone board as of 2026-12-07. Each case is a facts packet or a question, plus checks that code can score:
  - the expected action IDs;
  - names that must appear;
  - the expected queries (`questions.json`, hand-written);
  - for drafting, the expected rules from a hand-checked table.
- KiCad-checked DRC cases are included, because pcb-bridge's DRC doesn't match KiCad's on the A500 board.
- A headless browser runner (`assist-evals/run.mjs`) runs every listed model through the suite and writes `assistant-evals.json`, with a score per feature and per model. Rerun it whenever the model list or a prompt changes.
- **How it is built (wave 1).** Three steps, run from the repository root:
  1. `cargo run --release -p pcb-bridge --bin assist-evals -- build` reads the board and writes `cases.json`. It takes up to 8 bridge DRC markers of each kind, 12 unrouted signal airwires (blocked ones first) and 16 parts (those with decoupling issues first).
     - Each case holds its facts packet, menu, prompts, template answer and expected answer.
     - `kicad-cli pcb drc` (from `KICAD_CLI`, or KiCad 10's usual place) marks each DRC case `reported` or `not_reported` by KiCad, by position within 0.5 mm.
  2. `node crates/pcb-viewer/assist-evals/run.mjs` serves the folder and opens `eval.html` in Chrome or Edge with WebGPU. The page runs each model over the cases as the viewer does (`Write` with the template's buttons; with `--decide-model`, `Decide` first and `Write` with the model's picks) and writes `results/<model>.json`, saving each reply as it comes. `--resume` skips the cases already saved, after a GPU reset, say. It has no npm dependencies. Models are cached in its own browser profile (`.browser/`, ignored by git). `--models`, `--limit` and `--headed` narrow a run.
  3. `assist-evals score` scores the templates and every results file and writes `assistant-evals.json`, which the viewer builds in and shows in the Assistant tab's model list.
- **Questions (wave 2).** `questions.json` holds hand-written questions on the A500 board, each with the query types that answer it and the names its calls must carry; `build` checks every name is on the board. The page runs each model's plan step only, intent-first for small models (`small_models` in `cases.json`). The scorer reads each plan as the viewer does and runs its calls on the board:
  - **valid:** the share of questions whose plan read, had one to four calls, and every call ran.
  - **intent** (single-intent questions): 1 for a right query type with the right names, 0.5 for the right type only.
  - **coverage** (the others): the share of their query types and names the calls covered.
  - Answers to questions are not scored yet.
- **Drafting (wave 3).** `drafting.json` names each datasheet case: the PDF in `datasheets/` (ignored by git), the part, and the rules it must yield (kind, rail and page).
  - `run.mjs --extract` reads each PDF with the viewer's pdf.js code and writes `<file>.pages.json`.
  - `build` splits and ranks the pages by keywords only (the browser adds meaning) and saves each case's sentences and per-sentence prompts.
  - The page runs each sentence as its own call. The scorer reads every reply as the viewer does and reports **recall** (expected rules drafted), rules lost by the ranking before the model saw them, other rules and failed calls. It also confirms every drafted rule and prints the misses that result on the board.
- **Expected answers** come from rules over each packet's facts (`pcb_core::assistant::eval::expect_drc`, `expect_airwire`, `expect_part`), written from what each Explain is for and kept apart from the template code. Each holds the buttons a first pick should be among, the buttons that help, the buttons that are wrong (rip-ups or refills for a clearance, for example) and the names a good answer mentions. Hand corrections go in `labels.json` by case ID and replace the rules for that case; each carries a `note` saying why. Highlighting a net only looks, so the rules count it as neither good nor wrong, except for a part's own unrouted nets.
- **Scores** run 0–1 per feature (`drc`, `airwire`, `part`, and `drc_kicad` for the DRC cases KiCad reports too):
  - **action:** half for a first pick among the best, half for the share of picks that help, less half for each wrong pick. The decision is checked again as the viewer checks it, so an unreadable one scores 0.
  - **names:** the share of the expected names the answer mentions, as whole words.
  - **invented:** reference-shaped names per answer that aren't on the board.

  A case with no reply, or with an error, counts as failed and scores 0.
- **Placement goals (wave 4).** `placement.json` holds hand-written goals for parts on the A500 board. Each says what kind of spot the goal asks for (`prefers`, a `Goal`), so code can mark the candidates that meet it best: within 1 mm of the closest or shortest, the right side or rotation, or within 2 % of the best score.
  - `build` drops a goal that every candidate, or none, meets.
  - The page asks each model to read each goal, skipping an empty goal (the viewer doesn't ask for one).
  - The scorer ranks as the viewer does and reports:
    - **goal read:** the share of goals whose kind the model named;
    - **goal met first:** the share where code's first pick, ranked by the model's reading, meets the goal;
    - the same share **by score alone**, for comparison.

### 14.11 Waves and acceptance
1. **Base and explanations:** 14.0–14.7 and 14.10.
   - With no model loaded, Explain on every DRC kind and blocker kind gives a template answer with working action buttons.
   - With the default model, the eval suite's wave-1 cases score at least as well as the templates on action choice. Met by letting code pick the buttons (14.1); the model's own picks fell short. A model given the choice again must first pass this with `--decide-model`.
   - On the A500 board, Explain on an airwire that failed for lack of room reports `BoxedIn` with the named neighbouring tracks.
   - On a KiCad-linked bridge, no rip-up or multi-net button is offered.
2. **Ask the board:** 14.8.
   - The eval questions answer with only valid query calls, at most four per question.
   - The small model passes the single-intent questions in intent-first mode: an intent score of at least 0.85.
   - Met with Qwen 2.5 1.5B on 20 questions (2026-12-08): valid 1.00, intent 0.91 on the 16 single-intent questions.
3. **Part requirement tables:** 14.8a.
   - From the RP2350 and 74LVC16373 datasheets, the drafts include the per-pin decoupling rules with correct quotes and pages.
   - Once confirmed, U201's missing caps on the A500 board are reported as `PartRule` misses.
   - Met with Qwen 2.5 1.5B (2026-12-08): recall 1.00 on 4 expected rules (VCC p. 13 on the 74LVC16373A; DVDD p. 401, USB_OTP_VDD and ADC_AVDD p. 402 on the RP2350). In the viewer, confirming the VCC rule reports U201's pins 7, 18, 31 and 42, with their nearest caps 11–20 mm away.
4. **Placement proposals:** 14.9.
   - Find worst returns up to five parts with suggestions that have no placement issues.
   - Every suggestion lowers the placement score.
   - Accepting one moves the part's companions with it.
   - **Met (2026-12-08) on the A500 board:**
     - `assist-evals placement` checks every candidate again. Find worst picks U205, U301, U203, U201 and U206. U301 has no better spot within reach; the others have five clear candidates each, and every one lowers the score.
     - In the web viewer, accepting U205's suggestion moved it and its 18 companions, and the score fell by exactly the predicted −53.8 mm and −22 crossings.
     - With Qwen 2.5 1.5B reading the goals: goal read 0.70, goal met first 0.70, against 0.20 by score alone.
