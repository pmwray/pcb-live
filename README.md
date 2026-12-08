# pcb-live

A live view of a printed circuit board while it is being placed and routed.
Watch the autorouter lay tracks as it searches, drag parts and see only the
copper they broke rerouted, scrub back through every change, and keep KiCad in
step the whole time.

And in the browser, a board assistant that runs **on your own GPU**: ask it
why a net won't route, what a DRC marker means, what a datasheet wants next
to a chip, or where a part would sit better. It names real parts and nets,
not made-up ones, and nothing about your board leaves the machine.

**Try it in your browser: <https://pmwray.github.io/pcb-live/app/>**. The
demo board starts routing as soon as the page loads, and you can open your
own `.kicad_pcb`, which never leaves your browser.

## The board assistant

A language model in a Web Worker, run by [WebLLM](https://webllm.mlc.ai) on
WebGPU. It downloads once (about 1 GB for the default Qwen 2.5 1.5B), after
you say yes, and then works offline. No account, no API key, no server.

The rule it is built on: **code works out the facts and makes every change;
the model reads, explains and proposes.** The model never sees the board
file, only small packets of facts that code has checked. Every part, pin and
net it names is checked against the board and turned into a link, and
anything it makes up is struck through. It can't invent a button either:
code offers the actions, and nothing changes until you press **Apply**.

| Ask it | What happens |
|---|---|
| **Explain** a DRC marker | What is wrong, the likely cause, and up to three fixes as buttons that preview before they apply. |
| **Why won't this route?** | Code probes both ends of the failed airwire in eight directions and looks for via room. The assistant tells you which tracks, pads or excluded layer box it in, and the way out. |
| **Review this part** | Decoupling first, then unrouted nets, overlaps, pin swaps and datasheet rules it breaks. |
| **Ask the board** | Plain questions such as *"What is unrouted on U205?"* or *"How long is VUSB?"*. The model picks a read-only query, code runs it on the board as drawn, and the model words the answer. Answers are kept per board and marked **out of date** once the board changes. |
| **Read a datasheet** | Drop the PDF on a part. It is read in the browser, and the assistant drafts rules such as *"one 100 nF per VDD pin within 5 mm"* or *"GPIO0 pulled high"*, each with its quote and page. Once you confirm a rule, it is checked like DRC. |
| **Place it better** | **Find worst** names the parts costing the most wire and crossings. Code tries a grid of spots for each, all four turns, every one checked, with decoupling caps moving along. Type a goal such as *"keep it near J202"* or *"leave it on the top side"* and the assistant reads it, while code ranks the spots and writes the reasons. |

Without WebGPU, or before the download, Explain still answers from
templates and placement proposals still rank by score. Each model's accuracy
on a suite of real-board cases is shown beside it, so you can see what you
are choosing (details in [SPEC.md](SPEC.md) Section 14).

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
- **Companion parts**: a chip's decoupling caps (or its KiCad group) move
  with it, keeping their side and distance. A decoupling check flags supply
  pins with no cap close enough and caps left behind.
- **Smart reroutes**: only copper a move broke is removed; plane fan-outs
  follow moved parts and pours are refilled.
- **Finishing tools**: route one connection, net classes, differential pairs,
  locks, pin-swap suggestions.
- **Review**: DRC markers (clearance, board edge, unconnected plane pads),
  before-and-after metrics per reroute, timeline scrubbing with diff
  highlighting, a length report with skew limits, and a measure tool.
- **Board assistant** (web): Explain, Ask the board, datasheet rules and
  placement proposals, on a model running in your browser (see above).
- **Everywhere**: native desktop, and the same viewer in the browser with
  routing in Web Workers, touch gestures for tablets and phones.

The [user guide](https://pmwray.github.io/pcb-live/) covers setup, every panel, the
assistant, keys, the Claude Code tools and troubleshooting.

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
| `crates/pcb-core` | Board model, `.kicad_pcb` parser and writer, events and history, ratsnest, placement checks and proposals, zone fill, assistant facts and queries |
| `crates/pcb-router` | Live wrapper round the KiCadRoutingTools router: stepping, wavefronts, pruning, DRC |
| `crates/pcb-viewer` | The egui viewer, native and WebAssembly, with the assistant's worker shim and eval suite (`assist-evals/`) |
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
