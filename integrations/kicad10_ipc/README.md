# KiCad 10 sync daemon

`sync_daemon.py` keeps a running KiCad 10 PCB editor and `pcb-bridge` in step
over KiCad's IPC API (`kicad-python`, imported as `kipy`). It does not use the
old SWIG `pcbnew` bindings.

- **KiCad → bridge.** When it connects, the daemon sends the open board as
  `BoardLoaded`, with source `KiCad10Ipc`. It then polls footprint positions
  20 times a second.
  - A footprint that moves more than 0.01 mm or turns more than 0.1° is sent
    as `FootprintMoved`.
  - Once the footprint stops moving, the daemon sends `RerouteNets` for the
    nets on its pads. The bridge skips power nets, as it does for every
    reroute.
  - If footprints are added, deleted or flipped, the whole board is sent
    again.
- **Bridge → KiCad.** Route events are collected for each routing stage:
  `NetRippedUp`, `SegmentAdded`, `SegmentRemoved`, `ViaPlaced` and
  `ViaRemoved`. Each stage is written to KiCad as one commit, named
  "pcb-live route update", so one Ctrl+Z in KiCad undoes a whole reroute.
  A rip-up sent outside a stage is committed once the bridge has been quiet
  for 0.1 s.
  - Vias keep their layers: a via that doesn't run from F.Cu to B.Cu is
    created as a blind or buried via.
  - KiCad has no track type for the chords that arc tracks become in the
    bridge. When the bridge removes one chord, the daemon replaces the arc
    with its remaining chords as straight tracks.
- **Moves from the bridge.** A footprint moved in the viewer or with
  `pcb_move_footprint` is moved in KiCad too, and flipped if its side
  changed. A burst of moves, such as a drag, becomes one commit, written once
  the bridge has been quiet for 0.1 s.
- **Locks.** The snapshot carries KiCad's lock flags on tracks, vias and
  footprints. An `ItemsLocked` from the viewer or Claude is written to KiCad
  as one commit, "pcb-live lock" or "pcb-live unlock". A rip-up never removes
  locked copper, in the bridge or in KiCad.
- **Track edits in KiCad (SPEC 12.5).** Every 0.5 s, when no stage is
  running and nothing is waiting to be written, the daemon reads KiCad's
  tracks and vias and compares them with the last copy it saw or wrote. New,
  deleted and changed items go to the bridge as `SegmentAdded`,
  `SegmentRemoved`, `ViaPlaced` and `ViaRemoved` (a changed item keeps its
  ID), and lock flips as `ItemsLocked`. Arc tracks go as their chords. A
  track on a net the snapshot doesn't know makes the daemon send the whole
  board again.
- **Pin functions.** Pads carry KiCad's `pinfunction` when kipy exposes it
  (the kipy of KiCad 10.0 doesn't yet, so it is empty).
- **Zone refills.** After each commit, KiCad refills its zones. The daemon
  sends the new fills to the bridge as `ZonesRefilled`, so the ratsnest and
  the viewer show the copper as poured now. Turn this off with
  `--no-refill`.
- **No echo loops.**
  - Events from the bridge with source `KiCad10Ipc` are the daemon's own, so
    it ignores them.
  - When the daemon moves a footprint in KiCad, the new position becomes the
    poll's baseline before the next poll, so the move is never reported back.
  - Polls and commits take turns, so a poll never reads a commit that is
    only half done.
  - Each commit and lock write re-reads KiCad's tracks and vias in the same
    KiCad call, and that read becomes the copper poll's baseline. A copper
    poll that started before a write is thrown away, so the daemon's own
    writes are never reported back as edits.
- **When KiCad is busy or refuses a write.** KiCad turns API calls away while
  it refills zones or runs DRC. The poll skips those moments, and writes are
  retried for up to 60 s. If KiCad refuses a write, the bridge and KiCad no
  longer agree, so the daemon sends KiCad's board to the bridge again.
- **Another board in the bridge.** If a different board is loaded into the
  bridge (for example with `--demo` or `pcb_load_board`), the daemon stops
  writing to KiCad until it sends KiCad's board again.

## Setup

1. **Turn on KiCad's API.** In KiCad 10, open Preferences → Preferences →
   Plugins and tick **Enable KiCad API**. Restart KiCad, then open the board
   in the PCB editor.
2. **Create the environment.** These commands use
   [uv](https://docs.astral.sh/uv/); `python -m venv .venv` followed by
   `pip install -e .[dev]` works too.

   ```powershell
   cd integrations/kicad10_ipc
   uv venv .venv
   uv pip install --python .venv -e ".[dev]"
   ```

3. **Start the bridge**, from the repo root:

   ```powershell
   cargo run --release -p pcb-bridge
   ```

   It listens on `ws://127.0.0.1:9420`. Connect the viewer to it to watch the
   routing.
4. **Start the daemon:**

   ```powershell
   .venv\Scripts\python sync_daemon.py
   ```

   | Option | What it does |
   |---|---|
   | `--bridge ws://host:port` | Use a different bridge. |
   | `--socket PATH` | Use a different KiCad socket. Without it, the daemon uses `KICAD_API_SOCKET` if that is set, then kipy's default. |
   | `--no-reroute` | Mirror moves, but never ask the bridge to reroute. |
   | `--no-refill` | Don't refill KiCad's zones after each commit. On a board with large planes, a refill can take a few seconds. |
   | `-v` | Debug logging. |

   If the bridge restarts, the daemon reconnects and sends the board again.

Now move a part in KiCad. Its nets are rerouted in the viewer, and the new
tracks appear in KiCad as one undo step.

## Tests

```powershell
.venv\Scripts\python -m mypy
.venv\Scripts\python -m pytest
```

The tests use a mock KiCad (`MockPort`), so KiCad doesn't have to be running.

- **Mock-bridge test.** This is the M5 gate. It checks the round trip: a
  footprint moves, the daemon sends `FootprintMoved` and `RerouteNets`, a
  route stage arrives, and it is written as one grouped commit. The daemon
  then keeps polling, and the test confirms that no second move, reroute or
  commit follows.
- **Real-bridge test.** This repeats the round trip against
  `target/debug/pcb-bridge` and the real router. Run
  `cargo build -p pcb-bridge` first; without the binary, the test is skipped.

## Limits

- Zone edits made in KiCad aren't sent to the bridge as they happen.
  Footprints added, deleted or flipped in KiCad make the daemon send the
  whole board again, which picks those edits up too.
- A track edit made in KiCad in the instant before the daemon writes a
  commit is taken into the baseline by the re-read and not reported.
