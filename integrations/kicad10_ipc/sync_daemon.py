"""pcb-live KiCad 10 IPC sync daemon (SPEC 7, 9.5).

Keeps a running KiCad 10 PCB editor and ``pcb-bridge`` in step:

* KiCad -> bridge: on connect, the open board is sent as ``BoardLoaded``
  (source ``KiCad10Ipc``). A 20 Hz poll watches footprint poses. A footprint
  that moves more than 0.01 mm or 0.1 deg is sent as ``FootprintMoved``; once
  it settles, the nets on its pads are sent as ``RerouteNets``.
* bridge -> KiCad: route events (``NetRippedUp``, ``SegmentAdded``,
  ``SegmentRemoved``, ``ViaPlaced``, ``ViaRemoved``) are buffered per routing
  stage and applied in one KiCad commit ("pcb-live route update"), so one
  Ctrl+Z in KiCad undoes a whole reroute. Moves made in the viewer or by
  ``pcb_move_footprint`` are applied to KiCad too. After each commit KiCad
  refills its zones and the new fills go to the bridge as ``ZonesRefilled``.

Echo loops: the daemon ignores frames whose source is ``KiCad10Ipc`` (its
own events coming back from the bridge). When it moves a footprint in KiCad,
the new pose becomes the poll's baseline before the next poll, so the move
is never reported back. Polls and
commits share one lock, so a poll never reads a board half-way through a
commit.

All kipy access lives in :class:`KipyPort`; everything else works on plain
millimetre data, which is how the tests drive the daemon with a mock KiCad.
Lengths are converted from KiCad nanometres to millimetres only there.
"""

from __future__ import annotations

import argparse
import asyncio
import json
import logging
import math
import os
import sys
import time
from collections.abc import Callable, Iterable, Sequence
from dataclasses import dataclass, field
from functools import wraps
from typing import Any, ParamSpec, Protocol, TypeVar, cast

log = logging.getLogger("pcb-live.sync")

SOURCE = "KiCad10Ipc"
COMMIT_MESSAGE = "pcb-live route update"
POLL_INTERVAL_S = 0.05
COPPER_POLL_S = 0.5  # SPEC 12.5: KiCad's tracks and vias are compared this often
MOVE_EPS_MM = 0.01
ROT_EPS_DEG = 0.1
DEFAULT_BRIDGE_URL = "ws://127.0.0.1:9420"
BUSY_RETRY_S = 0.25  # KiCad answers "busy" while it refills zones, runs DRC, ...
BUSY_TIMEOUT_S = 60.0

Point = tuple[float, float]

# --------------------------------------------------------------------------
# IDs (pcb-core `ids.rs`)
# --------------------------------------------------------------------------

_FNV_OFFSET = 0xCBF29CE484222325
_FNV_PRIME = 0x100000001B3
_U64 = (1 << 64) - 1


def fnv1a64(s: str) -> int:
    """64-bit FNV-1a of the UTF-8 bytes of ``s``, as pcb-core computes it."""
    h = _FNV_OFFSET
    for b in s.encode("utf-8"):
        h ^= b
        h = (h * _FNV_PRIME) & _U64
    return h


def item_id_from_uuid(uuid: str) -> int:
    return fnv1a64(uuid)


def pad_id(footprint_key: str, index: int, number: str) -> int:
    return fnv1a64(f"pad:{footprint_key}:{index}:{number}")


# --------------------------------------------------------------------------
# Layers (pcb-core `LayerId` serde form)
# --------------------------------------------------------------------------

_NAMED_LAYERS = {
    "F.Cu": "FCu",
    "In1.Cu": "In1Cu",
    "In2.Cu": "In2Cu",
    "In3.Cu": "In3Cu",
    "In4.Cu": "In4Cu",
    "B.Cu": "BCu",
    "F.SilkS": "FSilkS",
    "B.SilkS": "BSilkS",
    "F.Fab": "FFab",
    "B.Fab": "BFab",
    "Edge.Cuts": "EdgeCuts",
}
_OTHER_LAYERS = {
    "F.Mask": 1, "B.Mask": 3, "F.Adhes": 9, "B.Adhes": 11, "F.Paste": 13,
    "B.Paste": 15, "Dwgs.User": 17, "Cmts.User": 19, "Eco1.User": 21,
    "Eco2.User": 23, "Margin": 27, "B.CrtYd": 29, "F.CrtYd": 31,
    "User.1": 39, "User.2": 41, "User.3": 43, "User.4": 45, "User.5": 47,
    "User.6": 49, "User.7": 51, "User.8": 53, "User.9": 55,
}
_LAYER_ALIASES = {
    "F.Silkscreen": "F.SilkS", "B.Silkscreen": "B.SilkS",
    "F.Courtyard": "F.CrtYd", "B.Courtyard": "B.CrtYd",
    "F.Adhesive": "F.Adhes", "B.Adhesive": "B.Adhes",
    "User.Drawings": "Dwgs.User", "User.Comments": "Cmts.User",
    "User.Eco1": "Eco1.User", "User.Eco2": "Eco2.User",
}
_JSON_TO_NAME = {v: k for k, v in _NAMED_LAYERS.items()}


def layer_to_json(name: str) -> Any | None:
    """KiCad layer name -> pcb-core ``LayerId`` JSON, ``None`` if unknown."""
    name = _LAYER_ALIASES.get(name, name)
    if name in _NAMED_LAYERS:
        return _NAMED_LAYERS[name]
    if name in _OTHER_LAYERS:
        return {"Other": _OTHER_LAYERS[name]}
    return None


def layer_from_json(value: Any) -> str | None:
    """pcb-core ``LayerId`` JSON -> KiCad layer name (copper and named only)."""
    if isinstance(value, str):
        return _JSON_TO_NAME.get(value)
    return None


def layer_debug(name: str) -> str:
    """Rust ``{:?}`` of the layer, as used in zone IDs."""
    j = layer_to_json(name)
    if isinstance(j, str):
        return j
    if isinstance(j, dict):
        return f"Other({j['Other']})"
    return name


# --------------------------------------------------------------------------
# Geometry (pcb-core `transform.rs`, `geometry.rs`)
# --------------------------------------------------------------------------


def normalize_deg(a: float) -> float:
    r = math.fmod(a, 360.0)
    if r < 0.0:
        r += 360.0
    if r >= 360.0:
        r -= 360.0
    return r


def board_to_local(fp_pos: Point, fp_rot_deg: float, p: Point) -> Point:
    """Inverse of SPEC 9.2's pad transform."""
    t = math.radians(fp_rot_deg)
    dx, dy = p[0] - fp_pos[0], p[1] - fp_pos[1]
    c, s = math.cos(t), math.sin(t)
    return (dx * c - dy * s, dx * s + dy * c)


def arc_points(s: Point, m: Point, e: Point) -> list[Point]:
    """Points along the arc through s, m, e, one per 5 deg or less."""
    d = 2.0 * (s[0] * (m[1] - e[1]) + m[0] * (e[1] - s[1]) + e[0] * (s[1] - m[1]))
    if abs(d) < 1e-12:
        return [s, e]

    def sq(p: Point) -> float:
        return p[0] * p[0] + p[1] * p[1]

    ux = (sq(s) * (m[1] - e[1]) + sq(m) * (e[1] - s[1]) + sq(e) * (s[1] - m[1])) / d
    uy = (sq(s) * (e[0] - m[0]) + sq(m) * (s[0] - e[0]) + sq(e) * (m[0] - s[0])) / d
    r = math.hypot(s[0] - ux, s[1] - uy)

    def ang(p: Point) -> float:
        return math.atan2(p[1] - uy, p[0] - ux)

    a0 = ang(s)
    pos = (ang(e) - a0) % math.tau
    am = (ang(m) - a0) % math.tau
    sweep = pos if am <= pos else pos - math.tau
    n = max(2, math.ceil(abs(sweep) / math.radians(5.0)))
    pts = [(ux + r * math.cos(a0 + sweep * i / n), uy + r * math.sin(a0 + sweep * i / n)) for i in range(n + 1)]
    pts[0], pts[-1] = s, e
    return pts


def slit_polygon(outline: Sequence[Point], holes: Sequence[Sequence[Point]]) -> list[Point]:
    """One even-odd ring for a polygon with holes, each hole joined to the
    outline's first point by a zero-width slit (how KiCad fractures fills)."""
    ring = list(outline)
    if not holes or not ring:
        return ring
    o0 = ring[0]
    ring.append(o0)
    for hole in holes:
        if not hole:
            continue
        ring.extend(hole)
        ring.append(hole[0])
        ring.append(o0)
    return ring


def chain_outline(pieces: list[list[Point]], tol: float = 1e-3) -> list[Point]:
    """Join Edge.Cuts pieces end to end into the longest closed polygon."""
    left = [p for p in pieces if len(p) >= 2]
    best: list[Point] = []
    while left:
        ring = list(left.pop(0))
        grown = True
        while grown and left:
            grown = False
            for i, p in enumerate(left):
                if math.dist(ring[-1], p[0]) <= tol:
                    ring.extend(p[1:])
                elif math.dist(ring[-1], p[-1]) <= tol:
                    ring.extend(list(reversed(p))[1:])
                else:
                    continue
                left.pop(i)
                grown = True
                break
        if len(ring) > 2 and math.dist(ring[0], ring[-1]) <= tol:
            ring.pop()
        if len(ring) > len(best):
            best = ring
    return best


# --------------------------------------------------------------------------
# Plain board data, in mm (what a KiCad port returns)
# --------------------------------------------------------------------------


@dataclass
class RawPad:
    number: str
    net: str
    position: Point
    rotation_deg: float  # board-absolute
    size: Point
    shape: str  # "Rect" | "Circle" | "Oval" | "RoundRect"
    layers: list[str]
    pin_function: str = ""


@dataclass
class RawGraphic:
    """A footprint drawing in board coordinates. ``points`` by ``kind``:
    Line [start, end], Arc [start, mid, end], Circle [center, a point on it],
    Rect [start, end], Poly [corners...]."""

    layer: str
    kind: str  # "Line" | "Arc" | "Circle" | "Rect" | "Poly"
    points: list[Point]
    width: float = 0.0
    filled: bool = False


_GRAPHIC_FIELDS = {
    "Line": ("start", "end"),
    "Arc": ("start", "mid", "end"),
    "Circle": ("center", "end"),
    "Rect": ("start", "end"),
}


@dataclass
class RawFootprint:
    uuid: str
    reference: str
    value: str
    position: Point
    rotation_deg: float
    layer: str
    pads: list[RawPad] = field(default_factory=list)
    graphics: list[RawGraphic] = field(default_factory=list)
    locked: bool = False


@dataclass
class RawTrack:
    uuid: str
    net: str
    layer: str
    start: Point
    end: Point
    width: float
    mid: Point | None = None  # set for arc tracks
    locked: bool = False


@dataclass
class RawVia:
    uuid: str
    net: str
    position: Point
    diameter: float
    drill: float
    start_layer: str = "F.Cu"
    end_layer: str = "B.Cu"
    locked: bool = False


@dataclass
class RawZone:
    uuid: str
    net: str
    name: str
    layers: list[str]
    outline: list[Point]
    fills: dict[str, list[list[Point]]] = field(default_factory=dict)
    keepout: tuple[bool, bool, bool] | None = None  # tracks, vias, copper pour


@dataclass
class RawBoard:
    name: str
    footprints: list[RawFootprint] = field(default_factory=list)
    tracks: list[RawTrack] = field(default_factory=list)
    vias: list[RawVia] = field(default_factory=list)
    zones: list[RawZone] = field(default_factory=list)
    edges: list[list[Point]] = field(default_factory=list)


@dataclass(frozen=True)
class Pose:
    x: float
    y: float
    rotation_deg: float
    layer: str

    def moved_from(self, other: Pose) -> bool:
        drot = abs((self.rotation_deg - other.rotation_deg + 180.0) % 360.0 - 180.0)
        return (
            math.hypot(self.x - other.x, self.y - other.y) > MOVE_EPS_MM
            or drot > ROT_EPS_DEG
            or self.layer != other.layer
        )


@dataclass
class NewTrack:
    id: int
    net: str
    layer: str
    start: Point
    end: Point
    width: float


@dataclass
class NewVia:
    id: int
    net: str
    position: Point
    diameter: float
    drill: float
    start_layer: str = "F.Cu"
    end_layer: str = "B.Cu"

    @property
    def through(self) -> bool:
        return {self.start_layer, self.end_layer} == {"F.Cu", "B.Cu"}


@dataclass
class ChangeSet:
    """Route changes for one KiCad commit."""

    rip_nets: list[str] = field(default_factory=list)  # unlocked copper only
    remove_uuids: list[str] = field(default_factory=list)
    add_tracks: list[NewTrack] = field(default_factory=list)
    add_vias: list[NewVia] = field(default_factory=list)

    def empty(self) -> bool:
        return not (self.rip_nets or self.remove_uuids or self.add_tracks or self.add_vias)


class KiCadBusy(Exception):
    """KiCad is busy (refilling zones, running DRC, ...); try again soon."""


class KiCadPort(Protocol):
    """What the daemon needs from KiCad. :class:`KipyPort` is the real one.
    A call may raise :class:`KiCadBusy`; nothing has changed then."""

    def read_board(self) -> RawBoard: ...

    def read_poses(self) -> dict[str, Pose]:
        """Footprint poses keyed by footprint UUID."""
        ...

    def apply(self, changes: ChangeSet, message: str) -> dict[int, str]:
        """Apply ``changes`` as one commit; returns new item id -> KiCad UUID."""
        ...

    def move_footprints(self, moves: dict[str, Pose], message: str) -> dict[str, Pose]:
        """Move footprints (keyed by UUID) in one commit, flipping those whose
        layer changes; returns each footprint's pose as KiCad now has it."""
        ...

    def refill_zones(self) -> list[RawZone]:
        """Refill every zone and return the zones as refilled."""
        ...

    def read_copper(self) -> tuple[list[RawTrack], list[RawVia]]:
        """KiCad's tracks and vias as they are now (SPEC 12.5)."""
        ...

    def set_locked(self, uuids: list[str], locked: bool, message: str) -> None:
        """Lock or unlock tracks, vias and footprints in one commit."""
        ...


# --------------------------------------------------------------------------
# Snapshot conversion
# --------------------------------------------------------------------------


@dataclass
class BoardIndex:
    """Lookups built with each ``BoardLoaded``."""

    net_ids: dict[str, int] = field(default_factory=dict)
    net_names: dict[int, str] = field(default_factory=dict)
    ref_by_uuid: dict[str, str] = field(default_factory=dict)
    nets_by_ref: dict[str, list[str]] = field(default_factory=dict)
    uuid_to_id: dict[str, int] = field(default_factory=dict)
    id_to_uuid: dict[int, str] = field(default_factory=dict)
    net_of: dict[int, str] = field(default_factory=dict)  # mapped item id -> net
    poses: dict[str, Pose] = field(default_factory=dict)
    uuid_by_ref: dict[str, str] = field(default_factory=dict)
    # Arc tracks reach the bridge as chords: arc UUID -> its chords, so one
    # chord can be removed by replacing the arc with the others.
    arc_chords: dict[str, list[NewTrack]] = field(default_factory=dict)
    # KiCad UUIDs of locked tracks and vias: a rip-up leaves them.
    locked: set[str] = field(default_factory=set)
    # KiCad's tracks and vias as last seen or written: UUID -> signature
    # (SPEC 12.5). The copper poll reports what differs from it.
    copper: dict[str, tuple[Any, ...]] = field(default_factory=dict)

    def bind(self, item_id: int, uuid: str, net: str) -> None:
        self.uuid_to_id[uuid] = item_id
        self.id_to_uuid[item_id] = uuid
        self.net_of[item_id] = net

    def unbind(self, item_id: int) -> str | None:
        self.net_of.pop(item_id, None)
        uuid = self.id_to_uuid.pop(item_id, None)
        if uuid is not None and self.uuid_to_id.get(uuid) == item_id:
            del self.uuid_to_id[uuid]
        return uuid


_PAD_SHAPES = {"Rect", "Circle", "Oval", "RoundRect"}


def build_snapshot(raw: RawBoard) -> tuple[dict[str, Any], BoardIndex]:
    """``BoardSnapshot`` JSON for ``raw``, laid out like pcb-core's serde."""
    idx = BoardIndex()
    names: set[str] = set()
    for fp in raw.footprints:
        names.update(p.net for p in fp.pads)
    names.update(t.net for t in raw.tracks)
    names.update(v.net for v in raw.vias)
    names.update(z.net for z in raw.zones)
    names.discard("")
    # Like the .kicad_pcb parser for KiCad 10 files (no net table): sorted names.
    nets: dict[int, str] = {0: ""}
    for i, n in enumerate(sorted(names)):
        nets[i + 1] = n
    idx.net_names = nets
    idx.net_ids = {n: i for i, n in nets.items()}

    footprints: dict[str, Any] = {}
    for fp in raw.footprints:
        ref = fp.reference
        if ref in footprints:
            k = 2
            while f"{ref}#{k}" in footprints:
                k += 1
            ref = f"{ref}#{k}"
        pads = []
        for i, p in enumerate(fp.pads):
            local = board_to_local(fp.position, fp.rotation_deg, p.position)
            pads.append({
                "id": pad_id(fp.uuid or ref, i, p.number),
                "footprint_ref": ref,
                "pad_number": p.number,
                "net_id": idx.net_ids.get(p.net, 0),
                "local_position": [local[0], local[1]],
                "local_rotation_deg": normalize_deg(p.rotation_deg - fp.rotation_deg),
                "position": [p.position[0], p.position[1]],
                "size_mm": [p.size[0], p.size[1]],
                "rotation_deg": normalize_deg(p.rotation_deg),
                "shape": p.shape if p.shape in _PAD_SHAPES else "Rect",
                "layers": [j for j in (layer_to_json(n) for n in p.layers) if j is not None],
                "pin_function": p.pin_function,
            })
        graphics = []
        for g in fp.graphics:
            glayer = layer_to_json(g.layer)
            if glayer is None:
                continue
            lpts = [list(board_to_local(fp.position, fp.rotation_deg, q)) for q in g.points]
            if g.kind == "Poly":
                shape: dict[str, Any] = {"Poly": {"points": lpts}}
            else:
                shape = {g.kind: dict(zip(_GRAPHIC_FIELDS[g.kind], lpts))}
            graphics.append({"layer": glayer, "shape": shape, "width_mm": g.width, "filled": g.filled})
        footprints[ref] = {
            "reference": ref,
            "kicad_uuid": fp.uuid or None,
            "value": fp.value,
            "position": [fp.position[0], fp.position[1]],
            "rotation_deg": normalize_deg(fp.rotation_deg),
            "layer": layer_to_json(fp.layer) or "FCu",
            "pads": pads,
            "graphics": graphics,
            "locked": fp.locked,
        }
        if fp.uuid:
            idx.ref_by_uuid[fp.uuid] = ref
            idx.uuid_by_ref[ref] = fp.uuid
            idx.poses[fp.uuid] = Pose(fp.position[0], fp.position[1], normalize_deg(fp.rotation_deg), fp.layer)
        idx.nets_by_ref[ref] = sorted({p.net for p in fp.pads if p.net})

    segments: dict[str, Any] = {}
    for t in raw.tracks:
        layer = layer_to_json(t.layer)
        if layer is None:
            continue
        net_id = idx.net_ids.get(t.net, 0)
        if t.locked:
            idx.locked.add(t.uuid)
        for seg in _track_segments(idx, t, item_id_from_uuid(t.uuid)):
            segments[str(seg["id"])] = seg

    vias: dict[str, Any] = {}
    for v in raw.vias:
        vid = item_id_from_uuid(v.uuid)
        idx.bind(vid, v.uuid, v.net)
        if v.locked:
            idx.locked.add(v.uuid)
        vias[str(vid)] = _via_json(idx, v, vid)
    idx.copper = copper_signatures(raw.tracks, raw.vias)

    zones = {str(z["id"]): z for z in zones_json(raw.zones, idx)}

    snapshot = {
        "board_name": raw.name,
        "outline": [[x, y] for x, y in chain_outline(raw.edges)],
        "nets": {str(k): v for k, v in nets.items()},
        "footprints": footprints,
        "segments": segments,
        "vias": vias,
        "zones": zones,
    }
    return snapshot, idx


def _track_segments(idx: BoardIndex, t: RawTrack, sid: int) -> list[dict[str, Any]]:
    """``TrackSegment`` JSON for one KiCad track (an arc as its chords),
    bound in ``idx``. ``sid`` is the ID of a straight track."""
    layer = layer_to_json(t.layer)
    net_id = idx.net_ids.get(t.net, 0)
    if t.mid is None:
        idx.bind(sid, t.uuid, t.net)
        return [_segment(sid, t.uuid, net_id, layer, t.start, t.end, t.width, t.locked)]
    out = []
    pts = arc_points(t.start, t.mid, t.end)
    chords = idx.arc_chords.setdefault(t.uuid, [])
    chords.clear()
    for i, (a, b) in enumerate(zip(pts, pts[1:])):
        cid = fnv1a64(f"{t.uuid}#chord{i}")
        idx.id_to_uuid[cid] = t.uuid
        idx.net_of[cid] = t.net
        chords.append(NewTrack(cid, t.net, t.layer, a, b, t.width))
        out.append(_segment(cid, None, net_id, layer, a, b, t.width, t.locked))
    return out


def _via_json(idx: BoardIndex, v: RawVia, vid: int) -> dict[str, Any]:
    return {
        "id": vid,
        "kicad_uuid": v.uuid,
        "net_id": idx.net_ids.get(v.net, 0),
        "position": [v.position[0], v.position[1]],
        "diameter_mm": v.diameter,
        "drill_mm": v.drill,
        "start_layer": layer_to_json(v.start_layer) or "FCu",
        "end_layer": layer_to_json(v.end_layer) or "BCu",
        "locked": v.locked,
    }


def _signature(item: RawTrack | RawVia) -> tuple[Any, ...]:
    """Everything the bridge sees of a track or via, except its lock (last)."""
    if isinstance(item, RawTrack):
        return ("T", item.net, item.layer, item.start, item.end, item.width, item.mid, item.locked)
    return ("V", item.net, item.position, item.diameter, item.drill, item.start_layer, item.end_layer, item.locked)


def copper_signatures(tracks: Iterable[RawTrack], vias: Iterable[RawVia]) -> dict[str, tuple[Any, ...]]:
    return {
        **{t.uuid: _signature(t) for t in tracks if layer_to_json(t.layer) is not None},
        **{v.uuid: _signature(v) for v in vias},
    }


def copper_events(idx: BoardIndex, tracks: list[RawTrack], vias: list[RawVia]) -> list[Any] | None:
    """Events that bring the bridge from ``idx.copper`` to KiCad's copper
    now (SPEC 12.5), updating ``idx``. ``None`` when an item is on a net the
    snapshot does not know: send the whole board instead."""
    known = set(idx.net_ids)
    if any(t.net not in known for t in tracks) or any(v.net not in known for v in vias):
        return None
    now = copper_signatures(tracks, vias)
    by_uuid: dict[str, RawTrack | RawVia] = {t.uuid: t for t in tracks}
    by_uuid.update({v.uuid: v for v in vias})
    events: list[Any] = []
    locks: dict[bool, tuple[list[int], list[int]]] = {True: ([], []), False: ([], [])}

    def ids_of(uuid: str, sig: tuple[Any, ...]) -> list[int]:
        if sig[0] == "T" and sig[6] is not None:
            return [c.id for c in idx.arc_chords.get(uuid, [])]
        return [idx.uuid_to_id.get(uuid, item_id_from_uuid(uuid))]

    for uuid, old in idx.copper.items():
        new = now.get(uuid)
        if new == old:
            continue
        ids = ids_of(uuid, old)
        if new is not None and new[:-1] == old[:-1]:
            # Only the lock changed.
            segs, vs = locks[bool(new[-1])]
            (segs if old[0] == "T" else vs).extend(ids)
            continue
        for i in ids:
            events.append({"SegmentRemoved": {"segment_id": i}} if old[0] == "T" else {"ViaRemoved": {"via_id": i}})
        if new is None:
            for i in ids:
                idx.unbind(i)
            idx.arc_chords.pop(uuid, None)
    for uuid, sig in now.items():
        was = idx.copper.get(uuid)
        if was == sig or (was is not None and sig[:-1] == was[:-1]):
            continue
        item = by_uuid[uuid]
        keep = idx.uuid_to_id.get(uuid, item_id_from_uuid(uuid))
        if isinstance(item, RawTrack):
            if was is not None and was[6] is not None:
                for c in idx.arc_chords.pop(uuid, []):
                    idx.unbind(c.id)
            events.extend({"SegmentAdded": s} for s in _track_segments(idx, item, keep))
        else:
            idx.bind(keep, uuid, item.net)
            events.append({"ViaPlaced": _via_json(idx, item, keep)})
    for uuid, sig in now.items():
        (idx.locked.add if sig[-1] else idx.locked.discard)(uuid)
    for locked, (segs, vs) in locks.items():
        if segs or vs:
            events.append({"ItemsLocked": {"segments": segs, "vias": vs, "footprints": [], "locked": locked}})
    idx.copper = now
    return events


def zones_json(raw_zones: Iterable[RawZone], idx: BoardIndex) -> list[dict[str, Any]]:
    """pcb-core ``Zone`` JSON: one per zone layer."""
    out = []
    for z in raw_zones:
        for layer_name in z.layers:
            layer = layer_to_json(layer_name)
            if layer is None:
                continue
            zid = fnv1a64(f"zone:{z.uuid}:{layer_debug(layer_name)}")
            out.append({
                "id": zid,
                "kicad_uuid": z.uuid,
                "net_id": idx.net_ids.get(z.net, 0) if z.keepout is None else 0,
                "name": z.name,
                "layer": layer,
                "outline": [[x, y] for x, y in z.outline],
                "filled": [[[x, y] for x, y in poly] for poly in z.fills.get(layer_name, [])],
                "keepout": None
                if z.keepout is None
                else {"tracks": z.keepout[0], "vias": z.keepout[1], "copper_pour": z.keepout[2]},
            })
    return out


def _segment(
    sid: int, uuid: str | None, net_id: int, layer: Any, a: Point, b: Point, width: float, locked: bool = False
) -> dict[str, Any]:
    return {
        "id": sid,
        "kicad_uuid": uuid,
        "net_id": net_id,
        "layer": layer,
        "start": [a[0], a[1]],
        "end": [b[0], b[1]],
        "width_mm": width,
        "locked": locked,
    }


# --------------------------------------------------------------------------
# Route event buffer
# --------------------------------------------------------------------------

ROUTE_EVENTS = {"NetRippedUp", "SegmentAdded", "SegmentRemoved", "ViaPlaced", "ViaRemoved"}


class RouteBuffer:
    """Folds a burst of route events into one :class:`ChangeSet`.

    Items added and removed inside the same burst never reach KiCad, and a
    rip-up drops the burst's earlier additions on that net.
    """

    def __init__(self, idx: BoardIndex) -> None:
        self.idx = idx
        self._reset()

    def _reset(self) -> None:
        self.events = 0
        self._rip: list[str] = []
        self._remove: list[str] = []
        self._tracks: dict[int, NewTrack] = {}
        self._vias: dict[int, NewVia] = {}

    def __bool__(self) -> bool:
        return self.events > 0

    def add(self, kind: str, body: Any) -> None:
        self.events += 1
        if kind == "NetRippedUp":
            name = body.get("net_name") or self.idx.net_names.get(body["net_id"], "")
            if not name:
                return
            if name not in self._rip:
                self._rip.append(name)
            self._tracks = {k: t for k, t in self._tracks.items() if t.net != name}
            self._vias = {k: v for k, v in self._vias.items() if v.net != name}
            # KiCad's unlocked copper on the net goes with the rip-up, by
            # net name; locked copper stays (SPEC 11.7).
            for item_id in [
                i for i, n in self.idx.net_of.items() if n == name and self.idx.id_to_uuid.get(i) not in self.idx.locked
            ]:
                uuid = self.idx.unbind(item_id)
                if uuid is not None:
                    self.idx.arc_chords.pop(uuid, None)
        elif kind == "SegmentAdded":
            sid = int(body["id"])
            layer = layer_from_json(body["layer"])
            if layer is None:
                log.warning("segment %x on unsupported layer %r skipped", sid, body["layer"])
                return
            self._replace(sid)
            self._tracks[sid] = NewTrack(
                sid,
                self.idx.net_names.get(int(body["net_id"]), ""),
                layer,
                (float(body["start"][0]), float(body["start"][1])),
                (float(body["end"][0]), float(body["end"][1])),
                float(body["width_mm"]),
            )
        elif kind == "ViaPlaced":
            vid = int(body["id"])
            self._replace(vid)
            self._vias[vid] = NewVia(
                vid,
                self.idx.net_names.get(int(body["net_id"]), ""),
                (float(body["position"][0]), float(body["position"][1])),
                float(body["diameter_mm"]),
                float(body["drill_mm"]),
                layer_from_json(body.get("start_layer", "FCu")) or "F.Cu",
                layer_from_json(body.get("end_layer", "BCu")) or "B.Cu",
            )
        elif kind == "SegmentRemoved":
            sid = int(body["segment_id"])
            if self._tracks.pop(sid, None) is None:
                self._replace(sid)
        elif kind == "ViaRemoved":
            vid = int(body["via_id"])
            if self._vias.pop(vid, None) is None:
                self._replace(vid)

    def _replace(self, item_id: int) -> None:
        """Remove KiCad's item for ``item_id``. For a chord of an arc track,
        the arc goes and its other chords come back as straight tracks."""
        uuid = self.idx.unbind(item_id)
        if uuid is None:
            return
        if uuid not in self._remove:
            self._remove.append(uuid)
        for chord in self.idx.arc_chords.pop(uuid, []):
            if chord.id != item_id:
                self.idx.unbind(chord.id)
                self._tracks.setdefault(chord.id, chord)

    def take(self) -> ChangeSet:
        cs = ChangeSet(list(self._rip), list(self._remove), list(self._tracks.values()), list(self._vias.values()))
        self._reset()
        return cs


# --------------------------------------------------------------------------
# The daemon
# --------------------------------------------------------------------------


class Connection(Protocol):
    """The part of a websockets client connection the daemon uses."""

    async def send(self, message: str) -> None: ...

    async def recv(self) -> str | bytes: ...


@dataclass
class Stats:
    commits: int = 0
    moves_sent: int = 0
    reroutes_sent: int = 0
    echoes_ignored: int = 0
    boards_sent: int = 0
    moves_applied: int = 0
    refills: int = 0
    copper_edits_sent: int = 0
    bridge_errors: int = 0
    write_failures: int = 0


class SyncDaemon:
    def __init__(
        self,
        port: KiCadPort,
        poll_interval: float = POLL_INTERVAL_S,
        auto_reroute: bool = True,
        refill_zones: bool = True,
        copper_interval: float = COPPER_POLL_S,
    ) -> None:
        self.port = port
        self.poll_interval = poll_interval
        self.copper_interval = copper_interval
        self._last_copper = 0.0
        # Bumped by every write to KiCad's copper (and every board load): a
        # copper poll that started before it is thrown away.
        self._copper_gen = 0
        self.auto_reroute = auto_reroute
        self.refill = refill_zones
        self._ws: Connection | None = None
        self._pending_moves: dict[str, Pose] = {}
        # (KiCad UUIDs, locked) from ItemsLocked, written at the next flush.
        self._pending_locks: list[tuple[list[str], bool]] = []
        self._last_poll_error = ""
        self.idx = BoardIndex()
        self.buffer = RouteBuffer(self.idx)
        self.stats = Stats()
        self.live = False  # the bridge's board is ours
        self._kicad = asyncio.Lock()  # one KiCad call at a time
        self._in_stage = False
        self._pending_reroute: set[str] = set()
        self._settling: set[str] = set()

    # ---- frames -------------------------------------------------------

    @staticmethod
    def publish(event: Any) -> str:
        return json.dumps({"type": "PublishEvent", "payload": {"source": SOURCE, "event": event}})

    @staticmethod
    def command(cmd: Any) -> str:
        return json.dumps({"type": "Command", "payload": cmd})

    # ---- KiCad access ------------------------------------------------

    async def _call(self, fn: Callable[..., R], *args: Any, patient: bool = True) -> R:
        """Run a KiCad call on a worker thread, one at a time. While KiCad
        is busy, retry for up to ``BUSY_TIMEOUT_S`` (``patient``) or raise
        :class:`KiCadBusy` at once."""
        deadline = time.monotonic() + BUSY_TIMEOUT_S
        while True:
            async with self._kicad:
                try:
                    return await asyncio.to_thread(fn, *args)
                except KiCadBusy:
                    if not patient or time.monotonic() > deadline:
                        raise
            await asyncio.sleep(BUSY_RETRY_S)

    # ---- KiCad -> bridge ---------------------------------------------

    async def send_board(self, ws: Connection) -> None:
        raw = await self._call(self.port.read_board)
        snapshot, idx = build_snapshot(raw)
        self.idx = idx
        self._copper_gen += 1
        self.buffer = RouteBuffer(idx)
        self._settling.clear()
        self._pending_reroute.clear()
        self._pending_moves.clear()
        self._pending_locks.clear()
        await ws.send(self.publish({"BoardLoaded": snapshot}))
        self.live = True
        self.stats.boards_sent += 1
        log.info(
            "sent board %s: %d footprints, %d nets, %d segments, %d vias, %d zones",
            raw.name, len(snapshot["footprints"]), len(snapshot["nets"]) - 1,
            len(snapshot["segments"]), len(snapshot["vias"]), len(snapshot["zones"]),
        )

    async def poll_once(self, ws: Connection) -> None:
        try:
            poses = await self._call(self.port.read_poses, patient=False)
        except KiCadBusy:
            return  # try again next poll
        except Exception as e:  # KiCad closed the board, the socket hiccuped, ...
            if str(e) != self._last_poll_error:
                log.warning("cannot read footprints from KiCad: %s", e)
                self._last_poll_error = str(e)
            return
        self._last_poll_error = ""
        if set(poses) != set(self.idx.poses) or any(
            poses[u].layer != self.idx.poses[u].layer for u in poses
        ):
            # Footprints added, deleted or flipped: send the whole board again.
            log.info("footprints added, removed or flipped; resending the board")
            await self.send_board(ws)
            return
        moved = [u for u, p in poses.items() if p.moved_from(self.idx.poses[u])]
        # Footprints that moved last poll and are still now: reroute them.
        settled = self._settling - set(moved)
        for uuid in moved:
            pose = poses[uuid]
            self.idx.poses[uuid] = pose
            ref = self.idx.ref_by_uuid[uuid]
            await ws.send(self.publish({"FootprintMoved": {
                "reference": ref,
                "x_mm": pose.x,
                "y_mm": pose.y,
                "rotation_deg": pose.rotation_deg,
                "layer": layer_to_json(pose.layer) or "FCu",
            }}))
            self.stats.moves_sent += 1
            log.info("moved %s -> (%.3f, %.3f) @ %.1f", ref, pose.x, pose.y, pose.rotation_deg)
        self._settling = set(moved)
        if not self.auto_reroute:
            return
        for uuid in settled:
            self._pending_reroute.update(self.idx.nets_by_ref.get(self.idx.ref_by_uuid[uuid], []))
        if self._pending_reroute and not self._settling:
            nets = sorted(self._pending_reroute)
            self._pending_reroute.clear()
            await ws.send(self.command({"RerouteNets": {"net_names": nets}}))
            self.stats.reroutes_sent += 1
            log.info("reroute %d nets: %s", len(nets), ", ".join(nets))

    def _copper_quiet(self) -> bool:
        """No stage running and nothing waiting to be written."""
        return self.live and not self._in_stage and not self._busy() and not self.buffer

    async def poll_copper(self, ws: Connection) -> None:
        """Send KiCad's track and via edits to the bridge (SPEC 12.5)."""
        if not self._copper_quiet():
            return
        gen = self._copper_gen
        try:
            tracks, vias = await self._call(self.port.read_copper, patient=False)
        except KiCadBusy:
            return
        except Exception as e:
            if str(e) != self._last_poll_error:
                log.warning("cannot read tracks from KiCad: %s", e)
                self._last_poll_error = str(e)
            return
        if gen != self._copper_gen or not self._copper_quiet():
            return  # a write (or a new stage) came in meanwhile
        events = copper_events(self.idx, tracks, vias)
        if events is None:
            log.info("tracks on a new net in KiCad; resending the board")
            await self.send_board(ws)
            return
        for ev in events:
            await ws.send(self.publish(ev))
        if events:
            self.stats.copper_edits_sent += len(events)
            log.info("sent %d track and via edits from KiCad", len(events))

    async def poll_loop(self, ws: Connection) -> None:
        while True:
            await asyncio.sleep(self.poll_interval)
            await self.poll_once(ws)
            if time.monotonic() - self._last_copper >= self.copper_interval:
                self._last_copper = time.monotonic()
                await self.poll_copper(ws)

    # ---- bridge -> KiCad ---------------------------------------------

    async def handle_frame(self, text: str | bytes) -> None:
        msg = json.loads(text)
        kind = msg.get("type")
        if kind == "Error":
            self.stats.bridge_errors += 1
            log.warning("bridge: %s", msg["payload"]["message"])
            return
        if kind != "Event":
            return
        env = msg["payload"]
        ((ev_kind, body),) = env["event"].items()
        if env["source"] == SOURCE:
            self.stats.echoes_ignored += 1
            return
        if ev_kind == "BoardLoaded":
            # Someone else loaded a board: our UUID map no longer applies.
            if self.live:
                log.warning("another board was loaded into the bridge; KiCad updates paused")
            self.live = False
            self.buffer = RouteBuffer(self.idx)
            return
        if not self.live:
            return
        if ev_kind == "StageStarted":
            self._in_stage = True
        elif ev_kind == "StageCompleted":
            self._in_stage = False
            await self.flush()
        elif ev_kind in ROUTE_EVENTS:
            self.buffer.add(ev_kind, body)
        elif ev_kind == "ItemsLocked":
            locked = bool(body["locked"])
            uuids: list[str] = []
            for item_id in [*body.get("segments", []), *body.get("vias", [])]:
                uuid = self.idx.id_to_uuid.get(int(item_id))
                if uuid is not None and uuid not in uuids:
                    uuids.append(uuid)
            for ref in body.get("footprints", []):
                uuid = self.idx.uuid_by_ref.get(ref)
                if uuid is not None:
                    uuids.append(uuid)
            for uuid in uuids:
                (self.idx.locked.add if locked else self.idx.locked.discard)(uuid)
            if uuids:
                self._pending_locks.append((uuids, locked))
        elif ev_kind == "FootprintMoved":
            # Moved in the viewer or by pcb_move_footprint: move it in KiCad.
            uuid = self.idx.uuid_by_ref.get(body["reference"])
            layer = layer_from_json(body["layer"])
            if uuid is None or layer is None:
                log.warning("cannot move %s in KiCad", body["reference"])
                return
            self._pending_moves[uuid] = Pose(
                float(body["x_mm"]), float(body["y_mm"]), normalize_deg(float(body["rotation_deg"])), layer
            )

    def _busy(self) -> bool:
        """Whether there is work to write once the bridge goes quiet."""
        return bool(self._pending_moves) or bool(self._pending_locks) or (bool(self.buffer) and not self._in_stage)

    async def flush(self) -> None:
        """Write pending moves, then buffered route changes, to KiCad.

        If KiCad refuses a write (or stays busy too long), the bridge and
        KiCad no longer agree, so KiCad's board is sent again."""
        try:
            await self._flush_locks()
            changed = await self._flush_moves()
            changed = await self._flush_routes() or changed
            if changed and self.refill:
                await self._refill()
        except Exception as e:
            log.error("KiCad update failed (%s); resending KiCad's board", e)
            self.stats.write_failures += 1
            if self._ws is not None:
                await self.send_board(self._ws)

    async def _flush_locks(self) -> None:
        locks, self._pending_locks = self._pending_locks, []
        for uuids, locked in locks:
            msg = "pcb-live lock" if locked else "pcb-live unlock"
            self._copper_gen += 1
            _, copper = await self._call(self._write_and_read, self.port.set_locked, uuids, locked, msg)
            self._rebase(copper)
            log.info("%s %d items in KiCad", "locked" if locked else "unlocked", len(uuids))

    async def _flush_moves(self) -> bool:
        moves, self._pending_moves = self._pending_moves, {}
        moves = {u: p for u, p in moves.items() if u in self.idx.poses and p.moved_from(self.idx.poses[u])}
        if not moves:
            return False
        refs = ", ".join(sorted(self.idx.ref_by_uuid[u] for u in moves))
        now = await self._call(self.port.move_footprints, moves, f"pcb-live move {refs}")
        # The new poses become the poll's baseline before this task yields,
        # so the poll (which needs the event loop) never reports them back.
        self.idx.poses.update(now)
        self.stats.moves_applied += len(moves)
        log.info("moved in KiCad: %s", refs)
        return True

    async def _flush_routes(self) -> bool:
        if not self.buffer:
            return False
        changes = self.buffer.take()
        if changes.empty():
            return False
        self._copper_gen += 1
        created, copper = await self._call(self._write_and_read, self.port.apply, changes, COMMIT_MESSAGE)
        nets = {t.id: t.net for t in changes.add_tracks} | {v.id: v.net for v in changes.add_vias}
        for item_id, uuid in created.items():
            self.idx.bind(item_id, uuid, nets.get(item_id, ""))
        self._rebase(copper)
        self.stats.commits += 1
        log.info(
            "committed: %d nets ripped, %d removed, %d tracks, %d vias",
            len(changes.rip_nets), len(changes.remove_uuids), len(changes.add_tracks), len(changes.add_vias),
        )
        return True

    def _write_and_read(
        self, write: Callable[..., R], *args: Any
    ) -> tuple[R, tuple[list[RawTrack], list[RawVia]]]:
        """A write and the copper re-read after it, in one KiCad call, so
        the copper poll never sees the write as an edit (SPEC 12.5)."""
        out = write(*args)
        # The write is done: retrying it would apply it twice, so only the
        # read waits out a busy KiCad.
        deadline = time.monotonic() + BUSY_TIMEOUT_S
        while True:
            try:
                return out, self.port.read_copper()
            except KiCadBusy:
                if time.monotonic() > deadline:
                    raise RuntimeError("KiCad stayed busy after a write") from None
                time.sleep(BUSY_RETRY_S)

    def _rebase(self, copper: tuple[list[RawTrack], list[RawVia]]) -> None:
        tracks, vias = copper
        self.idx.copper = copper_signatures(tracks, vias)
        for t in tracks:
            (self.idx.locked.add if t.locked else self.idx.locked.discard)(t.uuid)
        for v in vias:
            (self.idx.locked.add if v.locked else self.idx.locked.discard)(v.uuid)
        self._copper_gen += 1

    async def _refill(self) -> None:
        """Refill KiCad's zones and send the new fills to the bridge."""
        zones = await self._call(self.port.refill_zones)
        self.stats.refills += 1
        if zones and self._ws is not None:
            await self._ws.send(self.publish({"ZonesRefilled": {"zones": zones_json(zones, self.idx)}}))
            log.info("refilled %d zones", len(zones))

    async def recv_loop(self, ws: Connection) -> None:
        while True:
            # Moves, and route events outside a stage (a bare rip-up), are
            # written once the bridge has been quiet for a moment, so a drag
            # in the viewer becomes one KiCad commit.
            idle = 0.1 if self._busy() else None
            try:
                text = await asyncio.wait_for(ws.recv(), timeout=idle)
            except TimeoutError:
                await self.flush()
                continue
            await self.handle_frame(text)

    # ---- session -----------------------------------------------------

    async def wait_replay(self, ws: Connection) -> None:
        """Skip the bridge's history replay (up to ``ReplayComplete``)."""
        while True:
            msg = json.loads(await ws.recv())
            if msg.get("type") == "ReplayComplete":
                return

    async def run(self, ws: Connection) -> None:
        self._ws = ws
        await self.wait_replay(ws)
        await self.send_board(ws)
        poll = asyncio.create_task(self.poll_loop(ws))
        recv = asyncio.create_task(self.recv_loop(ws))
        try:
            done, _ = await asyncio.wait({poll, recv}, return_when=asyncio.FIRST_EXCEPTION)
            for t in done:
                t.result()
        finally:
            poll.cancel()
            recv.cancel()
            await asyncio.gather(poll, recv, return_exceptions=True)


# --------------------------------------------------------------------------
# The real KiCad port (kipy)
# --------------------------------------------------------------------------


P = ParamSpec("P")
R = TypeVar("R")


def _busy_as_kicadbusy(fn: Callable[P, R]) -> Callable[P, R]:
    """Turn kipy's "KiCad is busy" error into :class:`KiCadBusy`."""

    @wraps(fn)
    def wrapper(*args: P.args, **kwargs: P.kwargs) -> R:
        from kipy.errors import ApiError
        from kipy.proto.common.envelope_pb2 import ApiStatusCode

        try:
            return fn(*args, **kwargs)
        except ApiError as e:
            if e.code == ApiStatusCode.AS_BUSY:
                raise KiCadBusy(str(e)) from e
            raise

    return wrapper


class KipyPort:
    """KiCad 10 over its IPC API. Converts nm <-> mm here and nowhere else."""

    def __init__(self, socket_path: str | None = None, client_name: str = "pcb-live-sync") -> None:
        from kipy import KiCad

        socket_path = socket_path or os.environ.get("KICAD_API_SOCKET")
        self.kicad = KiCad(socket_path=socket_path, client_name=client_name)
        self.board = self.kicad.get_board()

    # -- reading --

    @staticmethod
    def _mm(v: Any) -> Point:
        return (v.x / 1e6, v.y / 1e6)

    @staticmethod
    def _layer(layer: Any) -> str:
        from kipy.util.board_layer import canonical_name

        return str(canonical_name(layer))

    def _poly(self, poly: Any) -> list[Point]:
        pts: list[Point] = []
        for node in poly.nodes:
            if node.has_point:
                pts.append(self._mm(node.point))
            else:
                arc = getattr(node, "arc", None)
                if arc is not None:
                    pts.extend(arc_points(self._mm(arc.start), self._mm(arc.mid), self._mm(arc.end))[:-1])
        return pts

    def _poly_with_holes(self, pwh: Any) -> list[Point]:
        return slit_polygon(self._poly(pwh.outline), [self._poly(h) for h in pwh.holes])

    @_busy_as_kicadbusy
    def read_board(self) -> RawBoard:
        from kipy.board_types import BoardArc, BoardCircle, BoardPolygon, BoardRectangle, BoardSegment
        from kipy.proto.board.board_types_pb2 import BoardLayer, PadStackShape
        from kipy.util.board_layer import iter_copper_layers

        b = self.board
        shapes = {
            PadStackShape.PSS_CIRCLE: "Circle",
            PadStackShape.PSS_OVAL: "Oval",
            PadStackShape.PSS_ROUNDRECT: "RoundRect",
            PadStackShape.PSS_CHAMFEREDRECT: "RoundRect",
        }
        name = getattr(b, "name", "") or "kicad"
        raw = RawBoard(name=str(name))
        copper = [self._layer(layer) for layer in _copper_stack(b)]
        # KiCad lists every possible copper layer on a through-hole pad;
        # keep only the board's.
        absent = {self._layer(layer) for layer in iter_copper_layers()} - set(copper)
        for fp in b.get_footprints():
            pos = self._mm(fp.position)
            rec = RawFootprint(
                uuid=str(fp.id.value),
                reference=str(fp.reference_field.text.value),
                value=str(fp.value_field.text.value),
                position=pos,
                rotation_deg=float(fp.orientation.degrees),
                layer=self._layer(fp.layer),
                locked=_is_locked(fp),
            )
            for pad in fp.definition.pads:
                ps = pad.padstack
                cu = ps.copper_layers[0] if len(ps.copper_layers) else None
                rec.pads.append(RawPad(
                    number=str(pad.number),
                    net=str(pad.net.name),
                    position=self._mm(pad.position),
                    rotation_deg=float(ps.angle.degrees),
                    size=self._mm(cu.size) if cu is not None else (0.0, 0.0),
                    shape=shapes.get(cu.shape, "Rect") if cu is not None else "Rect",
                    layers=[n for n in (self._layer(layer) for layer in ps.layers) if n not in absent],
                    pin_function=_pin_function(pad),
                ))
            rec.graphics = self._footprint_graphics(fp)
            raw.footprints.append(rec)
        raw.tracks, raw.vias = self._read_copper(copper)
        raw.zones = self._read_zones()
        for s in b.get_shapes():
            if s.layer != BoardLayer.BL_Edge_Cuts:
                continue
            if isinstance(s, BoardSegment):
                raw.edges.append([self._mm(s.start), self._mm(s.end)])
            elif isinstance(s, BoardArc):
                raw.edges.append(arc_points(self._mm(s.start), self._mm(s.mid), self._mm(s.end)))
            elif isinstance(s, BoardRectangle):
                (x0, y0), (x1, y1) = self._mm(s.top_left), self._mm(s.bottom_right)
                raw.edges.append([(x0, y0), (x1, y0), (x1, y1), (x0, y1), (x0, y0)])
            elif isinstance(s, BoardCircle):
                (cx, cy), r = self._mm(s.center), s.radius() / 1e6
                n = 72
                raw.edges.append([(cx + r * math.cos(math.tau * i / n), cy + r * math.sin(math.tau * i / n)) for i in range(n + 1)])
            elif isinstance(s, BoardPolygon):
                for p in s.polygons:
                    ring = self._poly(p.outline)
                    raw.edges.append(ring + ring[:1])
        return raw

    @_busy_as_kicadbusy
    def read_copper(self) -> tuple[list[RawTrack], list[RawVia]]:
        return self._read_copper([self._layer(layer) for layer in _copper_stack(self.board)])

    def _read_copper(self, copper: list[str]) -> tuple[list[RawTrack], list[RawVia]]:
        from kipy.board_types import ArcTrack

        b = self.board
        tracks: list[RawTrack] = []
        vias: list[RawVia] = []
        for t in b.get_tracks():
            tracks.append(RawTrack(
                uuid=str(t.id.value),
                net=str(t.net.name),
                layer=self._layer(t.layer),
                start=self._mm(t.start),
                end=self._mm(t.end),
                width=t.width / 1e6,
                mid=self._mm(t.mid) if isinstance(t, ArcTrack) else None,
                locked=_is_locked(t),
            ))
        for v in b.get_vias():
            start, end = copper[0], copper[-1]
            drill = v.padstack.drill
            if drill.start_layer and drill.end_layer:  # BL_UNDEFINED is 0
                start, end = self._layer(drill.start_layer), self._layer(drill.end_layer)
            vias.append(RawVia(
                uuid=str(v.id.value),
                net=str(v.net.name),
                position=self._mm(v.position),
                diameter=v.diameter / 1e6,
                drill=v.drill_diameter / 1e6,
                start_layer=start,
                end_layer=end,
                locked=_is_locked(v),
            ))
        return tracks, vias

    def _read_zones(self) -> list[RawZone]:
        from kipy.proto.board.board_types_pb2 import ZoneType

        zones: list[RawZone] = []
        for z in self.board.get_zones():
            if z.type not in (ZoneType.ZT_COPPER, ZoneType.ZT_RULE_AREA, ZoneType.ZT_TEARDROP):
                continue
            rule_area = z.is_rule_area()
            keepout = None
            if rule_area:
                ra = z.rule_area_settings
                keepout = (
                    (bool(ra.keepout_tracks), bool(ra.keepout_vias), bool(ra.keepout_copper))
                    if ra is not None
                    else (True, True, True)
                )
            fills = {
                self._layer(layer): [self._poly_with_holes(p) for p in polys]
                for layer, polys in (z.filled_polygons or {}).items()
            }
            zones.append(RawZone(
                uuid=str(z.id.value),
                net="" if rule_area or z.net is None else str(z.net.name),
                name=str(z.name or ""),
                layers=[self._layer(layer) for layer in z.layers],
                outline=self._poly(z.outline.outline),
                fills=fills,
                keepout=keepout,
            ))
        return zones

    def _footprint_graphics(self, fp: Any) -> list[RawGraphic]:
        from kipy.board_types import (
            BoardArc, BoardCircle, BoardPolygon, BoardRectangle, BoardSegment, BoardShape, to_concrete_board_shape,
        )

        out: list[RawGraphic] = []
        for item in fp.definition.items:
            if not isinstance(item, BoardShape):
                continue
            s = to_concrete_board_shape(item)
            if isinstance(s, BoardSegment):
                kind, pts = "Line", [self._mm(s.start), self._mm(s.end)]
            elif isinstance(s, BoardArc):
                kind, pts = "Arc", [self._mm(s.start), self._mm(s.mid), self._mm(s.end)]
            elif isinstance(s, BoardCircle):
                kind, pts = "Circle", [self._mm(s.center), self._mm(s.radius_point)]
            elif isinstance(s, BoardRectangle):
                kind, pts = "Rect", [self._mm(s.top_left), self._mm(s.bottom_right)]
            elif isinstance(s, BoardPolygon) and s.polygons:
                kind, pts = "Poly", self._poly(s.polygons[0].outline)
            else:
                continue
            attrs = s.attributes
            out.append(RawGraphic(self._layer(s.layer), kind, pts, attrs.stroke.width / 1e6, bool(attrs.fill.filled)))
        return out

    @_busy_as_kicadbusy
    def refill_zones(self) -> list[RawZone]:
        self.board.refill_zones(block=True)
        return self._read_zones()

    def _pose(self, fp: Any) -> Pose:
        return Pose(fp.position.x / 1e6, fp.position.y / 1e6, normalize_deg(float(fp.orientation.degrees)), self._layer(fp.layer))

    @_busy_as_kicadbusy
    def read_poses(self) -> dict[str, Pose]:
        return {str(fp.id.value): self._pose(fp) for fp in self.board.get_footprints()}

    @_busy_as_kicadbusy
    def move_footprints(self, moves: dict[str, Pose], message: str) -> dict[str, Pose]:
        from kipy.geometry import Angle, Vector2

        b = self.board
        fps = {str(fp.id.value): fp for fp in b.get_footprints() if str(fp.id.value) in moves}
        commit = b.begin_commit()
        try:
            flip = [fp for u, fp in fps.items() if self._layer(fp.layer) != moves[u].layer]
            if flip:
                b.flip_items(flip)
                # flip_items refreshes each footprint's own fields but not
                # its cached children (pads, texts), and setting the position
                # below writes those children back. Fetch the footprints again
                # so the flipped pads are what gets written.
                fresh = b.get_items_by_id([fp.id for fp in fps.values()])
                fps = {str(cast(Any, fp).id.value): cast(Any, fp) for fp in fresh}
            for u, fp in fps.items():
                pose = moves[u]
                fp.position = Vector2.from_xy(round(pose.x * 1e6), round(pose.y * 1e6))
                fp.orientation = Angle.from_degrees(pose.rotation_deg)
            updated = b.update_items(list(fps.values())) if fps else []
            b.push_commit(commit, message)
        except Exception:
            b.drop_commit(commit)
            raise
        return {str(cast(Any, fp).id.value): self._pose(fp) for fp in updated}

    # -- writing --

    @_busy_as_kicadbusy
    def set_locked(self, uuids: list[str], locked: bool, message: str) -> None:
        from kipy.proto.common.types import KIID

        b = self.board
        items = b.get_items_by_id([KIID(value=u) for u in uuids])
        commit = b.begin_commit()
        try:
            for item in items:
                _set_locked(item, locked)
            if items:
                b.update_items(cast(Any, list(items)))
            b.push_commit(commit, message)
        except Exception:
            b.drop_commit(commit)
            raise

    @_busy_as_kicadbusy
    def apply(self, changes: ChangeSet, message: str) -> dict[int, str]:
        from kipy.board_types import Track, Via
        from kipy.geometry import Vector2
        from kipy.proto.board.board_types_pb2 import ViaType
        from kipy.proto.common.types import KIID
        from kipy.util.board_layer import layer_from_canonical_name

        b = self.board
        nets = {n.name: n for n in b.get_nets()}

        def vec(p: Point) -> Any:
            return Vector2.from_xy(round(p[0] * 1e6), round(p[1] * 1e6))

        commit = b.begin_commit()
        try:
            remove = set(changes.remove_uuids)
            if changes.rip_nets:
                rip = set(changes.rip_nets)
                for item in [*b.get_tracks(), *b.get_vias()]:
                    if item.net.name in rip and not _is_locked(item):
                        remove.add(str(item.id.value))
            if remove:
                b.remove_items_by_id([KIID(value=u) for u in sorted(remove)])
            new: list[Any] = []
            ids: list[int] = []
            for t in changes.add_tracks:
                tr = Track()
                tr.start, tr.end = vec(t.start), vec(t.end)
                tr.width = round(t.width * 1e6)
                tr.layer = layer_from_canonical_name(t.layer)
                if t.net in nets:
                    tr.net = nets[t.net]
                new.append(tr)
                ids.append(t.id)
            for v in changes.add_vias:
                via = Via()
                via.position = vec(v.position)
                via.diameter = round(v.diameter * 1e6)
                via.drill_diameter = round(v.drill * 1e6)
                if not v.through:
                    outer = {"F.Cu", "B.Cu"}
                    blind = v.start_layer in outer or v.end_layer in outer
                    via.type = ViaType.VT_BLIND if blind else ViaType.VT_BURIED
                    via.padstack.drill.start_layer = layer_from_canonical_name(v.start_layer)
                    via.padstack.drill.end_layer = layer_from_canonical_name(v.end_layer)
                if v.net in nets:
                    via.net = nets[v.net]
                new.append(via)
                ids.append(v.id)
            created = b.create_items(new) if new else []
            b.push_commit(commit, message)
        except Exception:
            b.drop_commit(commit)
            raise
        return {i: str(cast(Any, item).id.value) for i, item in zip(ids, created)}


def _is_locked(item: Any) -> bool:
    """An item's lock, from its proto (kipy has no ``locked`` on every type)."""
    from kipy.proto.common.types import LockedState

    proto = getattr(item, "_proto", None)
    return proto is not None and getattr(proto, "locked", 0) == LockedState.LS_LOCKED


def _pin_function(pad: Any) -> str:
    """A pad's ``pinfunction``, where this kipy exposes it (SPEC 12.3)."""
    for name in ("pin_function", "pinfunction"):
        value = getattr(pad, name, None)
        if isinstance(value, str):
            return value
    return ""


def _set_locked(item: Any, locked: bool) -> None:
    from kipy.proto.common.types import LockedState

    item._proto.locked = LockedState.LS_LOCKED if locked else LockedState.LS_UNLOCKED


def _copper_stack(board: Any) -> list[Any]:
    from kipy.util.board_layer import iter_copper_layers

    n = int(board.get_copper_layer_count())
    layers = list(iter_copper_layers())
    # F.Cu, inner layers in order, B.Cu.
    front, back = layers[0], layers[-1]
    inner = [layer for layer in layers[1:-1]][: max(0, n - 2)]
    return [front, *inner, back]


# --------------------------------------------------------------------------
# Entry point
# --------------------------------------------------------------------------


async def run_forever(port: KiCadPort, url: str, retry_s: float, auto_reroute: bool, refill: bool) -> None:
    import websockets

    while True:
        try:
            async with websockets.connect(url, max_size=None) as ws:
                log.info("connected to %s", url)
                await SyncDaemon(port, auto_reroute=auto_reroute, refill_zones=refill).run(ws)
        except (OSError, websockets.ConnectionClosed) as e:
            log.warning("bridge connection lost (%s); retrying in %.0f s", e, retry_s)
        await asyncio.sleep(retry_s)


def main(argv: Iterable[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="Sync a running KiCad 10 PCB editor with pcb-bridge.")
    ap.add_argument("--bridge", default=DEFAULT_BRIDGE_URL, help=f"pcb-bridge WebSocket URL (default {DEFAULT_BRIDGE_URL})")
    ap.add_argument("--socket", default=None, help="KiCad API socket (default: $KICAD_API_SOCKET, then kipy's default)")
    ap.add_argument("--no-reroute", action="store_true", help="send moves but never ask the bridge to reroute")
    ap.add_argument("--no-refill", action="store_true", help="don't refill KiCad's zones after each commit")
    ap.add_argument("--retry", type=float, default=2.0, help="seconds between bridge reconnects")
    ap.add_argument("-v", "--verbose", action="store_true")
    args = ap.parse_args(list(argv) if argv is not None else None)
    logging.basicConfig(
        level=logging.DEBUG if args.verbose else logging.INFO,
        format="%(asctime)s %(levelname)s %(message)s",
        stream=sys.stderr,
    )
    t0 = time.monotonic()
    try:
        port = KipyPort(args.socket)
    except Exception as e:  # kipy raises several kinds when KiCad is absent
        log.error("cannot reach KiCad 10 (is the PCB editor open with the API enabled?): %s", e)
        return 1
    log.info("connected to KiCad in %.2f s", time.monotonic() - t0)
    try:
        asyncio.run(run_forever(port, args.bridge, args.retry, not args.no_reroute, not args.no_refill))
    except KeyboardInterrupt:
        pass
    return 0


if __name__ == "__main__":
    sys.exit(main())
