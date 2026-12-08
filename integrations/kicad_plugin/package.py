"""Build the pcb-live KiCad plugin, and optionally install it.

    python integrations/kicad_plugin/package.py            # build dist/kicad_plugin
    python integrations/kicad_plugin/package.py --install  # ... and install it

Output in ``dist/kicad_plugin`` (repo root):

* ``plugin/``: the plugin folder as KiCad loads it: plugin.json, launch.py,
  requirements.txt, sync_daemon.py, icons and ``bin/<arch>/`` with release
  builds of pcb-bridge and pcb-viewer for this machine;
* ``pcb-live-<version>.zip``: the same as a Plugin and Content Manager
  package (``metadata.json``, ``plugins/``, ``resources/icon.png``), for
  Tools -> Plugin and Content Manager -> Install from File, or a
  repository;
* ``metadata.json``: the package entry for a PCM repository, with the
  zip's size and SHA-256 (pass ``--download-url`` once the zip is hosted).

``--install`` copies ``plugin/`` to KiCad's plugin folder
(``Documents/KiCad/<kicad>/plugins/pcb-live``). Restart KiCad to pick it
up.

Release downloads for every platform are made by ``scripts/release.py``,
which reuses this module.

Standard library only.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import platform
import shutil
import struct
import subprocess
import sys
import zipfile
import zlib
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
DAEMON = ROOT / "integrations" / "kicad10_ipc" / "sync_daemon.py"
DIST = ROOT / "dist" / "kicad_plugin"
EXE = ".exe" if sys.platform == "win32" else ""
# A target folder of its own, so a viewer left open from target/release
# doesn't block the build.
TARGET = ROOT / "target" / "plugin"
PLATFORM = {"win32": "windows", "darwin": "macos"}.get(sys.platform, "linux")

# --------------------------------------------------------------------------
# Icons: a board with two traces, drawn without any imaging library
# --------------------------------------------------------------------------

Colour = tuple[float, float, float]


def _png(size: int, pixels: list[list[tuple[int, int, int, int]]]) -> bytes:
    def chunk(kind: bytes, data: bytes) -> bytes:
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data) & 0xFFFFFFFF)

    raw = b"".join(b"\x00" + bytes(c for px in row for c in px) for row in pixels)
    head = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", head) + chunk(b"IDAT", zlib.compress(raw, 9)) + chunk(b"IEND", b"")


def _seg_dist(p: tuple[float, float], a: tuple[float, float], b: tuple[float, float]) -> float:
    ax, ay = p[0] - a[0], p[1] - a[1]
    bx, by = b[0] - a[0], b[1] - a[1]
    t = max(0.0, min(1.0, (ax * bx + ay * by) / (bx * bx + by * by)))
    return math.hypot(ax - t * bx, ay - t * by)


def icon(size: int, dark: bool) -> bytes:
    """A rounded board in the unit square, two traces ending in pads."""
    board: Colour = (0.18, 0.55, 0.30) if not dark else (0.30, 0.70, 0.42)
    copper: Colour = (0.98, 0.80, 0.35)
    traces = [[(0.22, 0.30), (0.50, 0.30), (0.72, 0.52), (0.72, 0.74)], [(0.22, 0.58), (0.42, 0.58), (0.42, 0.78)]]
    pads = [(0.22, 0.30), (0.72, 0.74), (0.22, 0.58), (0.42, 0.78)]

    def shade(x: float, y: float) -> tuple[Colour, float] | None:
        if any(math.hypot(x - px, y - py) < 0.085 for px, py in pads):
            return copper, 1.0
        for t in traces:
            if any(_seg_dist((x, y), a, b) < 0.045 for a, b in zip(t, t[1:])):
                return copper, 1.0
        r, lo, hi = 0.16, 0.06, 0.94
        cx, cy = min(max(x, lo + r), hi - r), min(max(y, lo + r), hi - r)
        if lo <= x <= hi and lo <= y <= hi and math.hypot(x - cx, y - cy) <= r:
            return board, 1.0
        return None

    n = 4  # supersampling
    rows = []
    for j in range(size):
        row = []
        for i in range(size):
            acc = [0.0, 0.0, 0.0]
            cover = 0.0
            for sj in range(n):
                for si in range(n):
                    s = shade((i + (si + 0.5) / n) / size, (j + (sj + 0.5) / n) / size)
                    if s is not None:
                        (r, g, b), a = s
                        acc[0] += r * a
                        acc[1] += g * a
                        acc[2] += b * a
                        cover += a
            k = n * n
            if cover == 0:
                row.append((0, 0, 0, 0))
            else:
                row.append(tuple([round(255 * c / cover) for c in acc] + [round(255 * cover / k)]))  # type: ignore[arg-type]
        rows.append(row)
    return _png(size, rows)


# --------------------------------------------------------------------------
# Build
# --------------------------------------------------------------------------


def build_binaries() -> None:
    cmd = ["cargo", "build", "--release", "-p", "pcb-bridge", "-p", "pcb-viewer", "--target-dir", str(TARGET)]
    subprocess.run(cmd, cwd=ROOT, check=True)


def host_arch() -> str:
    machine = platform.machine().lower()
    return "aarch64" if machine in ("arm64", "aarch64") else "x86_64"


def stage(out: Path, bins: dict[str, Path], exe: str = EXE) -> Path:
    """The plugin folder, as KiCad loads it, with the programs of each
    architecture (``bins``: arch -> folder holding them) in ``bin/<arch>``."""
    if out.exists():
        shutil.rmtree(out)
    (out / "icons").mkdir(parents=True)
    (out / "bin").mkdir()
    for name in ("plugin.json", "launch.py", "requirements.txt"):
        shutil.copy2(HERE / name, out / name)
    shutil.copy2(DAEMON, out / "sync_daemon.py")
    for arch, folder in bins.items():
        (out / "bin" / arch).mkdir()
        for name in ("pcb-bridge", "pcb-viewer"):
            src = folder / (name + exe)
            if not src.exists():
                raise SystemExit(f"missing {src}; build without --skip-build")
            shutil.copy2(src, out / "bin" / arch / src.name)
    for dark in (False, True):
        for size in (24, 48):
            (out / "icons" / f"pcb-live-{'dark' if dark else 'light'}-{size}.png").write_bytes(icon(size, dark))
    return out


def package_metadata(version: str, platforms: list[str] | None = None) -> dict[str, Any]:
    plugin = json.loads((HERE / "plugin.json").read_text(encoding="utf-8"))
    author = subprocess.run(["git", "config", "user.name"], cwd=ROOT, capture_output=True, text=True).stdout.strip()
    return {
        "$schema": "https://go.kicad.org/pcm/schemas/v2",
        "name": plugin["name"],
        "description": "Live PCB routing viewer synced with the PCB editor",
        "description_full": (
            "Opens the pcb-live viewer on the board in the PCB editor. Watch the embedded "
            "KiCadRoutingTools router work live, drag parts and have their nets rerouted, route "
            "single connections and differential pairs, check lengths, plane connections and "
            "clearances, and measure. Every change is written back to KiCad as an undoable commit, "
            "and track edits made in KiCad show up in the viewer."
        ),
        "identifier": plugin["identifier"],
        "type": "plugin",
        "author": {"name": author or "pcb-live", "contact": {}},
        "license": "MIT",
        "resources": {},
        "tags": ["pcb", "routing", "viewer", "placement"],
        "versions": [
            {
                "version": version,
                "status": "testing",
                "kicad_version": "10.0",
                "runtime": "ipc",
                "platforms": platforms or [PLATFORM],
            }
        ],
    }


def make_zip(plugin_dir: Path, meta: dict[str, Any], path: Path) -> Path:
    with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as z:
        z.writestr("metadata.json", json.dumps(meta, indent=2))
        for f in sorted(plugin_dir.rglob("*")):
            if f.is_file():
                info = zipfile.ZipInfo.from_file(f, (Path("plugins") / f.relative_to(plugin_dir)).as_posix())
                info.compress_type = zipfile.ZIP_DEFLATED
                # Programs keep their execute bit for unzip tools that honour it.
                executable = f.parent.parent.name == "bin" and f.suffix != ".exe"
                info.external_attr = (0o100755 if executable else 0o100644) << 16
                z.writestr(info, f.read_bytes())
        z.writestr("resources/icon.png", icon(64, False))
    return path


def repository_entry(meta: dict[str, Any], zip_path: Path, plugin_dir: Path, url: str | None) -> dict[str, Any]:
    entry: dict[str, Any] = json.loads(json.dumps(meta))
    v = entry["versions"][0]
    v["download_sha256"] = hashlib.sha256(zip_path.read_bytes()).hexdigest()
    v["download_size"] = zip_path.stat().st_size
    v["install_size"] = sum(f.stat().st_size for f in plugin_dir.rglob("*") if f.is_file())
    if url:
        v["download_url"] = url
    return entry


def kicad_plugins_dir(kicad: str) -> Path:
    docs = Path(os.environ.get("USERPROFILE") or Path.home()) / "Documents"
    return docs / "KiCad" / kicad / "plugins"


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--version", default="0.2.3")
    ap.add_argument("--skip-build", action="store_true", help="use the release binaries already built")
    ap.add_argument("--install", action="store_true", help="copy the plugin into KiCad's plugin folder")
    ap.add_argument("--kicad", default="10.0", help="KiCad settings version folder (default 10.0)")
    ap.add_argument("--download-url", help="where the zip will be hosted, for the repository entry")
    args = ap.parse_args()

    if not args.skip_build:
        build_binaries()
    DIST.mkdir(parents=True, exist_ok=True)
    plugin_dir = stage(DIST / "plugin", {host_arch(): TARGET / "release"})
    meta = package_metadata(args.version)
    zip_path = make_zip(plugin_dir, meta, DIST / f"pcb-live-{args.version}.zip")
    entry = repository_entry(meta, zip_path, plugin_dir, args.download_url)
    (DIST / "metadata.json").write_text(json.dumps(entry, indent=2), encoding="utf-8")
    print(f"plugin folder: {plugin_dir}")
    print(f"PCM package:   {zip_path} ({zip_path.stat().st_size / 1e6:.1f} MB)")
    print(f"repo entry:    {DIST / 'metadata.json'}")

    if args.install:
        dest = kicad_plugins_dir(args.kicad) / "pcb-live"
        if not dest.parent.exists():
            raise SystemExit(f"no KiCad plugin folder at {dest.parent}")
        if dest.exists():
            shutil.rmtree(dest)
        shutil.copytree(plugin_dir, dest)
        print(f"installed:     {dest}")
        print("Restart KiCad to see the pcb-live button in the PCB editor's toolbar.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
