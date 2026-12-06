# pcb-live

A live view of a printed circuit board while it is being placed and routed.
Watch the autorouter lay tracks as it searches, drag parts and see only the
copper they broke rerouted, scrub back through every change, and keep KiCad in
step the whole time.

**Try it in your browser: <https://pmwray.github.io/pcb-live/app/>** — the demo board
starts routing as soon as the page loads, and you can open your own
`.kicad_pcb` (it never leaves your browser).

## Ways to use it

- **With KiCad 10.** A **pcb-live** button in the PCB editor opens the viewer
  synced with your board. Move a part in KiCad and its broken nets are rerouted
  and written back as one undoable commit; moves made in the viewer go the
  other way.
- **With Claude Code.** An MCP server gives Claude tools to load a board, move
  and suggest parts, route, rip up and annotate, while you watch every step in
  the viewer.
- **On its own.** Open a board file in the desktop app or the
  [hosted version](https://pmwray.github.io/pcb-live/app/) and route it with the built-in
  router.

## Features

- **Live routing** with the [KiCadRoutingTools](https://github.com/drandyhaas/KiCadRoutingTools)
  router: tracks, vias and the search wavefront stream in; pause, step a net or
  a wavefront, change the speed.
- **Placement**: checked drags (courtyard overlap, off board, locks), group
  moves, rotate and flip, bottom view, undo and redo, and a live placement
  score (wire length and crossings).
- **Smart reroutes**: only copper a move broke is removed; plane fan-outs
  follow moved parts and pours are refilled.
- **Finishing tools**: route one connection, net classes, differential pairs,
  locks, pin-swap suggestions.
- **Review**: DRC markers (clearance, board edge, unconnected plane pads),
  before-and-after metrics per reroute, timeline scrubbing with diff
  highlighting, a length report with skew limits, and a measure tool.
- **Everywhere**: native desktop, and the same viewer in the browser with
  routing in Web Workers, touch gestures for tablets and phones.

The [user guide](https://pmwray.github.io/pcb-live/) covers setup, every panel, keys,
the Claude Code tools and troubleshooting.

## Install

Download from the [releases page](https://github.com/pmwray/pcb-live/releases):

- **Desktop app** (`pcb-viewer` and `pcb-bridge`): unpack the archive for
  your system anywhere and run `pcb-viewer`.
  `pcb-live-<version>-windows-x86_64.zip` (or `-aarch64` for Windows on
  Arm), `-macos-aarch64.tar.gz` (Apple silicon) or `-macos-x86_64.tar.gz`
  (Intel), `-linux-x86_64.tar.gz` or `-linux-aarch64.tar.gz`.
- **KiCad plugin**: `pcb-live-kicad-<version>-<os>.zip`, which carries its own
  viewer and bridge. In KiCad, open Plugin and Content Manager →
  **Install from File…** and choose it, then enable the API under
  Preferences → Preferences → Plugins.
- **Web**: `pcb-live-web-<version>.zip`, the browser version as static files.

The programs are not code-signed yet, so Windows SmartScreen and macOS
Gatekeeper ask before the first run; the release notes say how to allow them.

## Building from source

You need Rust (stable, 1.95 or later). The toolchain file adds the
`wasm32-unknown-unknown` target.

```powershell
cargo build --release -p pcb-viewer -p pcb-bridge
.\target\release\pcb-viewer.exe              # the demo board
.\target\release\pcb-viewer.exe board.kicad_pcb
```

Web build, written to `dist/web` (needs [Trunk](https://trunkrs.dev) and
`wasm-bindgen-cli`):

```powershell
cd crates\pcb-viewer
trunk build --release
```

KiCad plugin, built and installed into your KiCad 10 plugins folder:

```powershell
python integrations/kicad_plugin/package.py --install
```

Release downloads for every platform are built by GitHub Actions
(`.github/workflows/release.yml`) when a version tag is pushed: set the
version in `Cargo.toml`, commit, then `git tag v0.2.0` and
`git push origin v0.2.0`. `scripts/release.py` does the packaging and can
be run locally for your own platform.

Checks to run before sending changes:

```powershell
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo check -p pcb-viewer -p pcb-worker --target wasm32-unknown-unknown
```

## Layout

| Path | What it is |
|---|---|
| `crates/pcb-core` | Board model, `.kicad_pcb` parser and writer, events and history, ratsnest, placement checks, zone fill |
| `crates/pcb-router` | Live wrapper round the KiCadRoutingTools router: stepping, wavefronts, pruning, DRC |
| `crates/pcb-viewer` | The egui viewer, native and WebAssembly |
| `crates/pcb-worker` | Web Worker that runs routing and slow jobs for the web viewer |
| `crates/pcb-bridge` | WebSocket hub and Claude Code MCP server |
| `integrations/kicad10_ipc` | Sync daemon between KiCad 10's IPC API and the bridge |
| `integrations/kicad_plugin` | The KiCad toolbar plugin and its packaging |
| `scripts/release.py` | Builds the release downloads |
| `vendor/KiCadRoutingTools` | The vendored router |
| `SPEC.md` | The full specification: data model, protocols and behaviour |

## License

MIT, see [LICENSE](LICENSE). The vendored
[KiCadRoutingTools](https://github.com/drandyhaas/KiCadRoutingTools) is MIT
licensed by its author; its licence is in `vendor/KiCadRoutingTools/LICENSE`.
