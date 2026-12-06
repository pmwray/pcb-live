"""M5 gate: the sync daemon against a mock KiCad and a mock (or real) bridge.

The round trip under test: a footprint moves in "KiCad" -> the daemon sends
``FootprintMoved`` and ``RerouteNets`` -> the bridge streams a route stage ->
the daemon applies it to KiCad in one commit -> nothing echoes back.
"""

from __future__ import annotations

import asyncio
import json
import os
import re
import subprocess
import sys
import threading
from collections.abc import AsyncIterator, Callable
from dataclasses import replace
from pathlib import Path
from typing import Any

import pytest
import websockets
from websockets.asyncio.server import ServerConnection

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import sync_daemon as sd  # noqa: E402

# --------------------------------------------------------------------------
# Mock KiCad
# --------------------------------------------------------------------------


class MockPort:
    """An in-memory KiCad board: positions, tracks, vias, commits."""

    def __init__(self, raw: sd.RawBoard) -> None:
        self.raw = raw
        self.commits: list[tuple[sd.ChangeSet, str]] = []
        self.move_commits: list[tuple[dict[str, sd.Pose], str]] = []
        self.refills = 0
        self.reads = 0
        self.lock_commits: list[tuple[list[str], bool, str]] = []
        self.copper_reads = 0
        self._next = 0

    def read_board(self) -> sd.RawBoard:
        return self.raw

    def read_poses(self) -> dict[str, sd.Pose]:
        self.reads += 1
        return {
            fp.uuid: sd.Pose(fp.position[0], fp.position[1], fp.rotation_deg, fp.layer)
            for fp in self.raw.footprints
        }

    def move(self, ref: str, dx: float, dy: float) -> None:
        """What a user drag in KiCad does: footprint and its pads move."""
        for fp in self.raw.footprints:
            if fp.reference == ref:
                fp.position = (fp.position[0] + dx, fp.position[1] + dy)
                for p in fp.pads:
                    p.position = (p.position[0] + dx, p.position[1] + dy)

    def apply(self, changes: sd.ChangeSet, message: str) -> dict[int, str]:
        self.commits.append((changes, message))
        gone = set(changes.remove_uuids)
        rip = set(changes.rip_nets)
        self.raw.tracks = [t for t in self.raw.tracks if t.uuid not in gone and (t.net not in rip or t.locked)]
        self.raw.vias = [v for v in self.raw.vias if v.uuid not in gone and (v.net not in rip or v.locked)]
        created: dict[int, str] = {}
        for t in changes.add_tracks:
            uuid = self._uuid()
            self.raw.tracks.append(sd.RawTrack(uuid, t.net, t.layer, t.start, t.end, t.width))
            created[t.id] = uuid
        for v in changes.add_vias:
            uuid = self._uuid()
            self.raw.vias.append(sd.RawVia(uuid, v.net, v.position, v.diameter, v.drill))
            created[v.id] = uuid
        return created

    def move_footprints(self, moves: dict[str, sd.Pose], message: str) -> dict[str, sd.Pose]:
        self.move_commits.append((moves, message))
        for fp in self.raw.footprints:
            if fp.uuid in moves:
                pose = moves[fp.uuid]
                self.move(fp.reference, pose.x - fp.position[0], pose.y - fp.position[1])
                fp.rotation_deg, fp.layer = pose.rotation_deg, pose.layer
        poses = self.read_poses()
        self.reads -= 1
        return {u: poses[u] for u in moves}

    def refill_zones(self) -> list[sd.RawZone]:
        """Pour each zone as its whole outline, the way a refill would."""
        self.refills += 1
        for z in self.raw.zones:
            z.fills = {layer: [list(z.outline)] for layer in z.layers}
        return self.raw.zones

    def read_copper(self) -> tuple[list[sd.RawTrack], list[sd.RawVia]]:
        self.copper_reads += 1
        return [replace(t) for t in self.raw.tracks], [replace(v) for v in self.raw.vias]

    def set_locked(self, uuids: list[str], locked: bool, message: str) -> None:
        self.lock_commits.append((list(uuids), locked, message))
        items: list[sd.RawTrack | sd.RawVia | sd.RawFootprint] = [*self.raw.tracks, *self.raw.vias, *self.raw.footprints]
        for item in items:
            if item.uuid in uuids:
                item.locked = locked

    def _uuid(self) -> str:
        self._next += 1
        return f"00000000-0000-4000-8000-{self._next:012d}"


def pad(number: str, net: str, x: float, y: float) -> sd.RawPad:
    return sd.RawPad(number, net, (x, y), 0.0, (1.0, 1.0), "Rect", ["F.Cu", "F.Mask"])


def two_part_board() -> sd.RawBoard:
    """U1 and U2 joined by SIG (with an existing track) and by GND."""
    u1 = sd.RawFootprint("uuid-u1", "U1", "R", (10.0, 10.0), 0.0, "F.Cu",
                         [pad("1", "SIG", 9.0, 10.0), pad("2", "GND", 11.0, 10.0)])
    u2 = sd.RawFootprint("uuid-u2", "U2", "R", (20.0, 10.0), 0.0, "F.Cu",
                         [pad("1", "SIG", 19.0, 10.0), pad("2", "GND", 21.0, 10.0)])
    old = sd.RawTrack("uuid-old-track", "SIG", "F.Cu", (9.0, 10.0), (19.0, 10.0), 0.25)
    edge = [(0.0, 0.0), (30.0, 0.0), (30.0, 20.0), (0.0, 20.0), (0.0, 0.0)]
    plane = sd.RawZone("uuid-gnd-plane", "GND", "GND", ["B.Cu"], [(1.0, 1.0), (29.0, 1.0), (29.0, 19.0), (1.0, 19.0)])
    return sd.RawBoard("mock", [u1, u2], [old], [], [plane], [edge])


# --------------------------------------------------------------------------
# Unit checks
# --------------------------------------------------------------------------


def test_fnv_matches_pcb_core() -> None:
    assert sd.fnv1a64("") == 0xCBF29CE484222325
    assert sd.fnv1a64("a") == 0xAF63DC4C8601EC8C  # published FNV-1a 64 vector
    assert sd.pad_id("k", 0, "1") == sd.fnv1a64("pad:k:0:1")


def test_snapshot_layout_and_pad_transform() -> None:
    raw = two_part_board()
    fp = raw.footprints[0]
    fp.rotation_deg = 90.0
    # A pad 1 mm right of the footprint in its own frame lands 1 mm up
    # (-y) on the board after a 90 deg CCW turn (SPEC 9.2).
    fp.pads[0].position = (10.0, 9.0)
    snap, idx = sd.build_snapshot(raw)
    p = snap["footprints"]["U1"]["pads"][0]
    assert p["local_position"] == pytest.approx([1.0, 0.0], abs=1e-9)
    assert snap["nets"] == {"0": "", "1": "GND", "2": "SIG"}
    assert snap["outline"] == [[0.0, 0.0], [30.0, 0.0], [30.0, 20.0], [0.0, 20.0]]
    sid = sd.item_id_from_uuid("uuid-old-track")
    assert snap["segments"][str(sid)]["layer"] == "FCu"
    assert idx.id_to_uuid[sid] == "uuid-old-track"
    assert idx.nets_by_ref["U1"] == ["GND", "SIG"]


def test_slit_polygon_keeps_hole_even_odd() -> None:
    ring = sd.slit_polygon([(0, 0), (10, 0), (10, 10), (0, 10)], [[(4, 4), (6, 4), (6, 6), (4, 6)]])
    assert ring[0] == ring[4] == ring[-1] == (0, 0)
    assert ring[5:9] == [(4, 4), (6, 4), (6, 6), (4, 6)]


def test_route_buffer_coalesces_a_burst() -> None:
    _, idx = sd.build_snapshot(two_part_board())
    buf = sd.RouteBuffer(idx)
    seg = {"id": 7, "kicad_uuid": None, "net_id": 2, "layer": "BCu",
           "start": [0, 0], "end": [1, 0], "width_mm": 0.2}
    buf.add("SegmentAdded", seg)
    buf.add("NetRippedUp", {"net_id": 2, "net_name": "SIG"})  # drops segment 7
    buf.add("SegmentAdded", {**seg, "id": 8})
    buf.add("SegmentAdded", {**seg, "id": 9})
    buf.add("SegmentRemoved", {"segment_id": 9})  # added and removed: never sent
    buf.add("ViaPlaced", {"id": 5, "kicad_uuid": None, "net_id": 2, "position": [1, 1],
                          "diameter_mm": 0.6, "drill_mm": 0.3, "start_layer": "FCu", "end_layer": "In2Cu"})
    cs = buf.take()
    assert cs.rip_nets == ["SIG"]
    assert [t.id for t in cs.add_tracks] == [8]
    assert cs.add_tracks[0].layer == "B.Cu"
    assert cs.remove_uuids == []
    (via,) = cs.add_vias
    assert (via.start_layer, via.end_layer, via.through) == ("F.Cu", "In2.Cu", False)
    assert sd.item_id_from_uuid("uuid-old-track") not in idx.id_to_uuid
    assert not buf


def test_removing_one_arc_chord_keeps_the_rest() -> None:
    raw = two_part_board()
    arc = sd.RawTrack("uuid-arc", "SIG", "F.Cu", (0.0, 0.0), (10.0, 0.0), 0.2, mid=(5.0, 5.0))
    raw.tracks.append(arc)
    snap, idx = sd.build_snapshot(raw)
    chords = [sd.fnv1a64(f"uuid-arc#chord{i}") for i in range(len(idx.arc_chords["uuid-arc"]))]
    assert len(chords) > 2 and all(str(c) in snap["segments"] for c in chords)

    buf = sd.RouteBuffer(idx)
    buf.add("SegmentRemoved", {"segment_id": chords[0]})
    buf.add("SegmentRemoved", {"segment_id": chords[1]})
    cs = buf.take()
    # The arc goes; every other chord comes back as a straight track with
    # the same ID, so the bridge and KiCad still agree.
    assert cs.remove_uuids == ["uuid-arc"]
    assert [t.id for t in cs.add_tracks] == chords[2:]
    assert "uuid-arc" not in idx.arc_chords


# --------------------------------------------------------------------------
# Mock bridge
# --------------------------------------------------------------------------


class MockBridge:
    """Echoes published events (as pcb-bridge's hub does) and answers
    ``RerouteNets`` with one route stage from the embedded router."""

    def __init__(self) -> None:
        self.received: list[dict[str, Any]] = []
        self.conns: list[ServerConnection] = []
        self.seq = 0
        self.url = ""

    def kinds(self, kind: str) -> list[dict[str, Any]]:
        out = []
        for m in self.received:
            if m["type"] == "PublishEvent" and kind in m["payload"]["event"]:
                out.append(m["payload"]["event"][kind])
            elif m["type"] == "Command" and kind in m["payload"]:
                out.append(m["payload"][kind])
        return out

    async def event(self, ws: ServerConnection, source: str, event: Any) -> None:
        self.seq += 1
        await ws.send(json.dumps({"type": "Event", "payload": {
            "seq": self.seq, "timestamp_ms": 0, "source": source, "event": event}}))

    async def handler(self, ws: ServerConnection) -> None:
        self.conns.append(ws)
        await ws.send(json.dumps({"type": "ReplayComplete", "payload": {"latest_seq": 0}}))
        async for text in ws:
            msg = json.loads(text)
            self.received.append(msg)
            if msg["type"] == "PublishEvent":
                await self.event(ws, msg["payload"]["source"], msg["payload"]["event"])
            elif msg["type"] == "Command" and "RerouteNets" in msg["payload"]:
                await self.route(ws, msg["payload"]["RerouteNets"]["net_names"])

    async def route(self, ws: ServerConnection, nets: list[str]) -> None:
        src = "EmbeddedRouter"
        await self.event(ws, src, {"StageStarted": {"stage_id": "s1", "label": "mock", "metadata": None}})
        await self.event(ws, src, {"NetRippedUp": {"net_id": 2, "net_name": "SIG"}})
        seg = {"kicad_uuid": None, "net_id": 2, "layer": "FCu", "width_mm": 0.2}
        await self.event(ws, src, {"SegmentAdded": {**seg, "id": 101, "start": [10.0, 11.0], "end": [15.0, 11.0]}})
        await self.event(ws, src, {"SegmentAdded": {**seg, "id": 102, "start": [15.0, 11.0], "end": [19.0, 10.0]}})
        await self.event(ws, src, {"SegmentAdded": {**seg, "id": 103, "start": [0.0, 0.0], "end": [1.0, 1.0]}})
        await self.event(ws, src, {"SegmentRemoved": {"segment_id": 103}})
        await self.event(ws, src, {"ViaPlaced": {
            "id": 201, "kicad_uuid": None, "net_id": 2, "position": [15.0, 11.0],
            "diameter_mm": 0.6, "drill_mm": 0.3, "start_layer": "FCu", "end_layer": "BCu"}})
        await self.event(ws, src, {"StageCompleted": {
            "stage_id": "s1", "routed_nets": 1, "unrouted_nets": 0, "drc_violations": 0}})


@pytest.fixture
async def mock_bridge() -> AsyncIterator[MockBridge]:
    bridge = MockBridge()
    async with websockets.serve(bridge.handler, "127.0.0.1", 0) as server:
        host, port = list(server.sockets)[0].getsockname()[:2]
        bridge.url = f"ws://{host}:{port}"
        yield bridge


async def until(cond: Callable[[], bool], timeout: float = 5.0) -> None:
    async def wait() -> None:
        while not cond():
            await asyncio.sleep(0.01)

    await asyncio.wait_for(wait(), timeout)


async def test_move_reroute_commit_round_trip_without_echo(mock_bridge: MockBridge) -> None:
    kicad = MockPort(two_part_board())
    # The copper poll runs on every pass: the commit must not come back as edits.
    daemon = sd.SyncDaemon(kicad, poll_interval=0.01, copper_interval=0.0)
    async with websockets.connect(mock_bridge.url) as ws:
        task = asyncio.create_task(daemon.run(ws))
        try:
            await until(lambda: len(mock_bridge.kinds("BoardLoaded")) == 1)
            board = mock_bridge.kinds("BoardLoaded")[0]
            assert set(board["footprints"]) == {"U1", "U2"}

            kicad.move("U1", 1.0, 1.0)
            await until(lambda: len(kicad.commits) == 1)
            # Let the daemon poll for a good while after its commit: an echo
            # loop would show up as more moves, reroutes or commits.
            reads = kicad.reads
            await until(lambda: kicad.reads >= reads + 20)
            assert not task.done()
        finally:
            task.cancel()
            await asyncio.gather(task, return_exceptions=True)

    moved = mock_bridge.kinds("FootprintMoved")
    assert len(moved) == 1
    assert moved[0]["reference"] == "U1"
    assert (moved[0]["x_mm"], moved[0]["y_mm"]) == pytest.approx((11.0, 11.0))
    assert mock_bridge.kinds("RerouteNets") == [{"net_names": ["GND", "SIG"]}]
    assert len(mock_bridge.kinds("BoardLoaded")) == 1

    changes, message = kicad.commits[0]
    assert message == "pcb-live route update"
    assert changes.rip_nets == ["SIG"]
    assert [t.id for t in changes.add_tracks] == [101, 102]
    assert [v.id for v in changes.add_vias] == [201]
    assert len(kicad.commits) == 1

    # KiCad now holds exactly the routed copper, and the daemon can address it.
    assert sorted(t.start for t in kicad.raw.tracks) == [(10.0, 11.0), (15.0, 11.0)]
    assert len(kicad.raw.vias) == 1
    assert set(daemon.idx.id_to_uuid) >= {101, 102, 201}
    # After the commit KiCad refilled its zones, and the new fills went out.
    (refilled,) = mock_bridge.kinds("ZonesRefilled")
    (plane,) = refilled["zones"]
    assert plane["layer"] == "BCu" and len(plane["filled"]) == 1
    assert kicad.refills == 1
    assert daemon.stats.echoes_ignored == 3  # our BoardLoaded, FootprintMoved, ZonesRefilled
    assert daemon.stats.commits == 1
    assert daemon.stats.copper_edits_sent == 0
    assert kicad.copper_reads > 5


def test_copper_diff_adds_removes_changes_and_locks() -> None:
    raw = two_part_board()
    raw.vias.append(sd.RawVia("uuid-via", "SIG", (5.0, 5.0), 0.6, 0.3))
    raw.tracks.append(sd.RawTrack("uuid-arc", "SIG", "F.Cu", (0.0, 0.0), (2.0, 0.0), 0.2, mid=(1.0, 1.0)))
    _, idx = sd.build_snapshot(raw)
    chords = [c.id for c in idx.arc_chords["uuid-arc"]]
    assert sd.copper_events(idx, raw.tracks, raw.vias) == []

    old, via, arc = raw.tracks[0], raw.vias[0], raw.tracks[1]
    moved = replace(old, end=(18.0, 10.0))
    new = sd.RawTrack("uuid-new", "GND", "B.Cu", (1.0, 1.0), (2.0, 2.0), 0.3)
    events = sd.copper_events(idx, [moved, new, arc], [replace(via, locked=True)])
    assert events is not None
    kinds = [next(iter(e)) for e in events]
    old_id = sd.item_id_from_uuid("uuid-old-track")
    # The changed track keeps its ID; the arc's chords go with it.
    assert events[kinds.index("SegmentRemoved")] == {"SegmentRemoved": {"segment_id": old_id}}
    added = [e["SegmentAdded"] for e in events if "SegmentAdded" in e]
    assert [a["id"] for a in added] == [old_id, sd.item_id_from_uuid("uuid-new")]
    assert added[0]["end"] == [18.0, 10.0] and added[1]["layer"] == "BCu"
    assert {"ItemsLocked": {"segments": [], "vias": [sd.item_id_from_uuid("uuid-via")], "footprints": [], "locked": True}} in events
    assert "uuid-via" in idx.locked

    events = sd.copper_events(idx, [moved, new], [])
    assert events is not None
    removed = sorted(e["SegmentRemoved"]["segment_id"] for e in events if "SegmentRemoved" in e)
    assert removed == sorted(chords)
    assert {"ViaRemoved": {"via_id": sd.item_id_from_uuid("uuid-via")}} in events
    assert "uuid-arc" not in idx.arc_chords
    assert sd.copper_events(idx, [moved, new], []) == []
    # A net the snapshot does not know: resend the board.
    assert sd.copper_events(idx, [replace(new, net="NEW")], []) is None


async def test_track_edits_in_kicad_reach_the_bridge(mock_bridge: MockBridge) -> None:
    kicad = MockPort(two_part_board())
    daemon = sd.SyncDaemon(kicad, poll_interval=0.01, copper_interval=0.0)
    async with websockets.connect(mock_bridge.url) as ws:
        task = asyncio.create_task(daemon.run(ws))
        try:
            await until(lambda: len(mock_bridge.kinds("BoardLoaded")) == 1)
            kicad.raw.tracks.append(sd.RawTrack("uuid-user", "GND", "F.Cu", (11.0, 10.0), (21.0, 10.0), 0.25))
            await until(lambda: len(mock_bridge.kinds("SegmentAdded")) == 1)
            kicad.raw.tracks = [t for t in kicad.raw.tracks if t.uuid != "uuid-old-track"]
            await until(lambda: len(mock_bridge.kinds("SegmentRemoved")) == 1)
            reads = kicad.copper_reads
            await until(lambda: kicad.copper_reads >= reads + 10)
        finally:
            task.cancel()
            await asyncio.gather(task, return_exceptions=True)
    (seg,) = mock_bridge.kinds("SegmentAdded")
    assert seg["id"] == sd.item_id_from_uuid("uuid-user") and seg["kicad_uuid"] == "uuid-user"
    assert mock_bridge.kinds("SegmentRemoved") == [{"segment_id": sd.item_id_from_uuid("uuid-old-track")}]
    assert kicad.commits == []  # the daemon's own edits are not written back


async def test_bare_rip_up_is_committed_after_quiet(mock_bridge: MockBridge) -> None:
    kicad = MockPort(two_part_board())
    daemon = sd.SyncDaemon(kicad, poll_interval=0.01)

    async with websockets.connect(mock_bridge.url) as ws:
        task = asyncio.create_task(daemon.run(ws))
        try:
            await until(lambda: len(mock_bridge.kinds("BoardLoaded")) == 1)
            # A rip-up outside any stage, as pcb_rip_up / RipUpNets sends.
            rip = {"NetRippedUp": {"net_id": 2, "net_name": "SIG"}}
            await mock_bridge.event(mock_bridge.conns[0], "EmbeddedRouter", rip)
            await until(lambda: len(kicad.commits) == 1)
        finally:
            task.cancel()
            await asyncio.gather(task, return_exceptions=True)
    assert kicad.commits[0][0].rip_nets == ["SIG"]
    assert kicad.raw.tracks == []


async def test_locks_reach_kicad_and_survive_rip_up(mock_bridge: MockBridge) -> None:
    board = two_part_board()
    board.tracks.append(sd.RawTrack("uuid-locked", "SIG", "F.Cu", (9.0, 12.0), (19.0, 12.0), 0.25, locked=True))
    kicad = MockPort(board)
    daemon = sd.SyncDaemon(kicad, poll_interval=0.01)

    async with websockets.connect(mock_bridge.url) as ws:
        task = asyncio.create_task(daemon.run(ws))
        try:
            await until(lambda: len(mock_bridge.kinds("BoardLoaded")) == 1)
            (snap,) = mock_bridge.kinds("BoardLoaded")
            locked = [s for s in snap["segments"].values() if s["locked"]]
            assert [s["kicad_uuid"] for s in locked] == ["uuid-locked"]
            assert snap["footprints"]["U1"]["locked"] is False
            # Lock U1 and the old track from the viewer.
            old_id = sd.item_id_from_uuid("uuid-old-track")
            lock = {"ItemsLocked": {"segments": [old_id], "vias": [], "footprints": ["U1"], "locked": True}}
            await mock_bridge.event(mock_bridge.conns[0], "EmbeddedRouter", lock)
            await until(lambda: len(kicad.lock_commits) == 1)
            assert sorted(kicad.lock_commits[0][0]) == ["uuid-old-track", "uuid-u1"]
            # Unlock the old track again, then rip SIG up: only it goes.
            unlock = {"ItemsLocked": {"segments": [old_id], "vias": [], "footprints": [], "locked": False}}
            await mock_bridge.event(mock_bridge.conns[0], "EmbeddedRouter", unlock)
            rip = {"NetRippedUp": {"net_id": 2, "net_name": "SIG"}}
            await mock_bridge.event(mock_bridge.conns[0], "EmbeddedRouter", rip)
            await until(lambda: len(kicad.commits) == 1)
        finally:
            task.cancel()
            await asyncio.gather(task, return_exceptions=True)
    assert [t.uuid for t in kicad.raw.tracks] == ["uuid-locked"]
    assert kicad.raw.footprints[0].locked


async def test_moves_from_the_bridge_reach_kicad_without_echo(mock_bridge: MockBridge) -> None:
    kicad = MockPort(two_part_board())
    daemon = sd.SyncDaemon(kicad, poll_interval=0.01)
    async with websockets.connect(mock_bridge.url) as ws:
        task = asyncio.create_task(daemon.run(ws))
        try:
            await until(lambda: len(mock_bridge.kinds("BoardLoaded")) == 1)
            # A drag in the viewer: several moves in quick succession.
            for x in (21.0, 22.0, 23.0):
                move = {"FootprintMoved": {"reference": "U2", "x_mm": x, "y_mm": 12.0,
                                           "rotation_deg": 90.0, "layer": "FCu"}}
                await mock_bridge.event(mock_bridge.conns[0], "EmbeddedRouter", move)
            await until(lambda: len(kicad.move_commits) == 1)
            reads = kicad.reads
            await until(lambda: kicad.reads >= reads + 20)
        finally:
            task.cancel()
            await asyncio.gather(task, return_exceptions=True)

    (moves, message), = kicad.move_commits  # the drag is one KiCad commit
    assert message == "pcb-live move U2"
    assert moves == {"uuid-u2": sd.Pose(23.0, 12.0, 90.0, "F.Cu")}
    u2 = kicad.raw.footprints[1]
    assert (u2.position, u2.rotation_deg) == ((23.0, 12.0), 90.0)
    # The poll saw KiCad change but sent nothing back.
    assert mock_bridge.kinds("FootprintMoved") == []
    assert mock_bridge.kinds("RerouteNets") == []
    assert len(mock_bridge.kinds("BoardLoaded")) == 1
    assert kicad.refills == 1 and len(mock_bridge.kinds("ZonesRefilled")) == 1


class FlakyPort(MockPort):
    """KiCad that is busy now and then, and can refuse one write."""

    def __init__(self, raw: sd.RawBoard) -> None:
        super().__init__(raw)
        self.busy_reads = 0
        self.busy_writes = 0
        self.fail_next_apply = False
        self.board_reads = 0

    def read_board(self) -> sd.RawBoard:
        self.board_reads += 1
        return super().read_board()

    def read_poses(self) -> dict[str, sd.Pose]:
        if self.busy_reads:
            self.busy_reads -= 1
            raise sd.KiCadBusy("busy")
        return super().read_poses()

    def apply(self, changes: sd.ChangeSet, message: str) -> dict[int, str]:
        if self.busy_writes:
            self.busy_writes -= 1
            raise sd.KiCadBusy("busy")
        if self.fail_next_apply:
            self.fail_next_apply = False
            raise RuntimeError("KiCad rejected the commit")
        return super().apply(changes, message)


async def test_busy_kicad_is_waited_out(mock_bridge: MockBridge, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(sd, "BUSY_RETRY_S", 0.01)
    kicad = FlakyPort(two_part_board())
    daemon = sd.SyncDaemon(kicad, poll_interval=0.01)
    async with websockets.connect(mock_bridge.url) as ws:
        task = asyncio.create_task(daemon.run(ws))
        try:
            await until(lambda: len(mock_bridge.kinds("BoardLoaded")) == 1)
            kicad.busy_reads = 5  # polls skip while KiCad is busy
            kicad.busy_writes = 3  # the commit is retried
            kicad.move("U1", 1.0, 1.0)
            await until(lambda: len(kicad.commits) == 1)
            assert not task.done()
        finally:
            task.cancel()
            await asyncio.gather(task, return_exceptions=True)
    assert kicad.busy_reads == 0 and kicad.busy_writes == 0
    assert len(mock_bridge.kinds("RerouteNets")) == 1
    assert daemon.stats.write_failures == 0


async def test_refused_write_resends_the_board(mock_bridge: MockBridge) -> None:
    kicad = FlakyPort(two_part_board())
    daemon = sd.SyncDaemon(kicad, poll_interval=0.01)
    async with websockets.connect(mock_bridge.url) as ws:
        task = asyncio.create_task(daemon.run(ws))
        try:
            await until(lambda: len(mock_bridge.kinds("BoardLoaded")) == 1)
            kicad.fail_next_apply = True
            kicad.move("U1", 1.0, 1.0)
            await until(lambda: len(mock_bridge.kinds("BoardLoaded")) == 2)
            assert not task.done()
        finally:
            task.cancel()
            await asyncio.gather(task, return_exceptions=True)
    assert kicad.commits == []
    assert daemon.stats.write_failures == 1
    assert kicad.board_reads == 2


# --------------------------------------------------------------------------
# Against the real pcb-bridge
# --------------------------------------------------------------------------

REPO = Path(__file__).resolve().parents[3]
BRIDGE_EXE = REPO / "target" / "debug" / ("pcb-bridge.exe" if os.name == "nt" else "pcb-bridge")


@pytest.fixture
def real_bridge() -> Any:
    if not BRIDGE_EXE.exists():
        pytest.skip(f"{BRIDGE_EXE} not built (cargo build -p pcb-bridge)")
    proc = subprocess.Popen(
        [str(BRIDGE_EXE), "--ws-port", "0"],
        stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True,
    )
    assert proc.stderr is not None
    url = ""
    for line in proc.stderr:
        m = re.search(r"listening on (ws://\S+)", line)
        if m:
            url = m.group(1)
            break
    assert url, "pcb-bridge did not report its address"
    stderr = proc.stderr
    drain = threading.Thread(target=lambda: [None for _ in stderr], daemon=True)
    drain.start()
    try:
        yield url
    finally:
        proc.kill()
        proc.wait()
        drain.join(5)
        stderr.close()


async def test_round_trip_with_real_bridge(real_bridge: str) -> None:
    raw = two_part_board()
    raw.tracks = []  # SIG starts unrouted
    raw.footprints[1] = replace(raw.footprints[1], pads=[pad("1", "SIG", 19.0, 10.0), pad("2", "NC", 21.0, 10.0)])
    kicad = MockPort(raw)
    daemon = sd.SyncDaemon(kicad, poll_interval=0.02)
    async with websockets.connect(real_bridge, max_size=None) as ws:
        task = asyncio.create_task(daemon.run(ws))
        try:
            await until(lambda: daemon.stats.boards_sent == 1)
            kicad.move("U1", 0.0, 3.0)
            await until(lambda: len(kicad.commits) == 1, timeout=30.0)
            reads = kicad.reads
            await until(lambda: kicad.reads >= reads + 20)
            assert not task.done()
        finally:
            task.cancel()
            await asyncio.gather(task, return_exceptions=True)

    assert daemon.stats.moves_sent == 1
    assert daemon.stats.reroutes_sent == 1
    assert daemon.stats.commits == 1
    assert daemon.stats.refills == 1  # the bridge took the ZonesRefilled
    assert daemon.stats.bridge_errors == 0
    changes, message = kicad.commits[0]
    assert message == "pcb-live route update"
    assert changes.add_tracks, "the bridge routed nothing"
    assert {t.net for t in changes.add_tracks} == {"SIG"}
    # The route lands on U1.1 (moved to 9, 13) and U2.1 (19, 10), 1 mm pads.
    ends = [p for t in changes.add_tracks for p in (t.start, t.end)]
    for cx, cy in [(9.0, 13.0), (19.0, 10.0)]:
        assert any(abs(x - cx) <= 0.5 + 1e-6 and abs(y - cy) <= 0.5 + 1e-6 for x, y in ends)
