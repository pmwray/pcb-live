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

