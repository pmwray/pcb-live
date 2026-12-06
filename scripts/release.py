"""Build pcb-live's release downloads into ``dist/release``.

    python scripts/release.py build --target x86_64-pc-windows-msvc [--target ...]
    python scripts/release.py plugin [--download-base URL]
    python scripts/release.py web [--no-opt]
    python scripts/release.py checksums
    python scripts/release.py site [--web-dir dist/web]
    python scripts/release.py check-tag v0.1.0

``build`` compiles pcb-viewer and pcb-bridge for each target and writes the
desktop download, ``pcb-live-<version>-<os>-<arch>.zip`` (Windows) or
``.tar.gz`` (macOS, Linux), holding both programs, the licence and the
README. It also keeps the programs in ``dist/bin/<target>`` for ``plugin``.

``plugin`` makes one KiCad plugin package per OS from everything in
``dist/bin``: ``pcb-live-kicad-<version>-<os>.zip``, carrying a build per
architecture (the launcher picks the native one). It also writes
``pcb-live-kicad-<version>.metadata.json``, the Plugin and Content Manager
repository entry for all of them; ``--download-base`` is the URL the zips
will be downloadable from (a GitHub release's download folder).

``web`` builds the browser version with Trunk and zips ``dist/web`` as
``pcb-live-web-<version>.zip``, ready for any static host. ``--no-opt``
skips wasm-opt (Trunk can't download it on Windows on Arm).

``checksums`` writes ``SHA256SUMS.txt`` for the files in ``dist/release``.

``site`` assembles the GitHub Pages site in ``dist/site``: the user guide as
``index.html`` and the web viewer (a Trunk build, default ``dist/web``) in
``app/``.

``check-tag`` fails unless the tag is ``v`` + the workspace version.

The GitHub workflow ``.github/workflows/release.yml`` runs these on each OS.
Standard library only (Python 3.11+).
"""

from __future__ import annotations

import argparse
import hashlib
import json
import shutil
import subprocess
import sys
import tarfile
import tomllib
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "integrations" / "kicad_plugin"))
import package as kicad_plugin  # noqa: E402

OUT = ROOT / "dist" / "release"
BINS = ROOT / "dist" / "bin"
WORK = ROOT / "target" / "release-work"
PROGRAMS = ("pcb-viewer", "pcb-bridge")

# Rust target -> (os, arch) as the download names spell them.
TARGETS = {
    "x86_64-pc-windows-msvc": ("windows", "x86_64"),
    "aarch64-pc-windows-msvc": ("windows", "aarch64"),
    "x86_64-apple-darwin": ("macos", "x86_64"),
    "aarch64-apple-darwin": ("macos", "aarch64"),
    "x86_64-unknown-linux-gnu": ("linux", "x86_64"),
    "aarch64-unknown-linux-gnu": ("linux", "aarch64"),
}


def version() -> str:
    cargo = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
    return str(cargo["workspace"]["package"]["version"])


def run(cmd: list[str], cwd: Path = ROOT) -> None:
    print("+", " ".join(cmd), flush=True)
    subprocess.run(cmd, cwd=cwd, check=True)


def fresh(path: Path) -> Path:
    if path.exists():
        shutil.rmtree(path)
    path.mkdir(parents=True)
    return path


def build(targets: list[str]) -> None:
    v = version()
    OUT.mkdir(parents=True, exist_ok=True)
    for target in targets:
        if target not in TARGETS:
            raise SystemExit(f"unknown target {target}; known: {', '.join(TARGETS)}")
        os_name, arch = TARGETS[target]
        exe = ".exe" if os_name == "windows" else ""
        cmd = ["cargo", "build", "--release", "--locked", "--target", target, "--target-dir", str(ROOT / "target" / "dist")]
        for p in PROGRAMS:
            cmd += ["-p", p]
        run(cmd)

        built = ROOT / "target" / "dist" / target / "release"
        keep = fresh(BINS / target)
        for p in PROGRAMS:
            shutil.copy2(built / (p + exe), keep / (p + exe))

        name = f"pcb-live-{v}-{os_name}-{arch}"
        folder = fresh(WORK / name)
        for p in PROGRAMS:
            shutil.copy2(built / (p + exe), folder / (p + exe))
        for doc in ("LICENSE", "README.md"):
            shutil.copy2(ROOT / doc, folder / doc)
        if os_name == "windows":
            archive = OUT / f"{name}.zip"
            with zipfile.ZipFile(archive, "w", zipfile.ZIP_DEFLATED) as z:
                for f in sorted(folder.iterdir()):
                    z.write(f, f"{name}/{f.name}")
        else:
            archive = OUT / f"{name}.tar.gz"

            def mode(info: tarfile.TarInfo) -> tarfile.TarInfo:
                is_program = Path(info.name).name in PROGRAMS
                info.mode = 0o755 if info.isdir() or is_program else 0o644
                info.uid = info.gid = 0
                info.uname = info.gname = ""
                return info

            with tarfile.open(archive, "w:gz") as t:
                t.add(folder, arcname=name, filter=mode)
        print(f"desktop: {archive} ({archive.stat().st_size / 1e6:.1f} MB)")


def plugin(download_base: str | None) -> None:
    v = version()
    OUT.mkdir(parents=True, exist_ok=True)
    by_os: dict[str, dict[str, Path]] = {}
    for folder in sorted(BINS.iterdir()) if BINS.exists() else []:
        if folder.name in TARGETS:
            os_name, arch = TARGETS[folder.name]
            by_os.setdefault(os_name, {})[arch] = folder
    if not by_os:
        raise SystemExit(f"no programs in {BINS}; run `build` first")

    entry: dict | None = None
    for os_name, bins in sorted(by_os.items()):
        exe = ".exe" if os_name == "windows" else ""
        plugin_dir = kicad_plugin.stage(WORK / f"plugin-{os_name}", bins, exe)
        meta = kicad_plugin.package_metadata(v, [os_name])
        zip_path = kicad_plugin.make_zip(plugin_dir, meta, OUT / f"pcb-live-kicad-{v}-{os_name}.zip")
        url = f"{download_base.rstrip('/')}/{zip_path.name}" if download_base else None
        one = kicad_plugin.repository_entry(meta, zip_path, plugin_dir, url)
        if entry is None:
            entry = one
        else:
            entry["versions"] += one["versions"]
        print(f"plugin:  {zip_path} ({zip_path.stat().st_size / 1e6:.1f} MB, {', '.join(sorted(bins))})")
    meta_path = OUT / f"pcb-live-kicad-{v}.metadata.json"
    meta_path.write_text(json.dumps(entry, indent=2) + "\n", encoding="utf-8")
    print(f"PCM:     {meta_path}")


def web(no_opt: bool) -> None:
    v = version()
    OUT.mkdir(parents=True, exist_ok=True)
    cmd = ["trunk", "build"] + (["--cargo-profile", "release"] if no_opt else ["--release"])
    run(cmd, cwd=ROOT / "crates" / "pcb-viewer")
    site = ROOT / "dist" / "web"
    archive = OUT / f"pcb-live-web-{v}.zip"
    with zipfile.ZipFile(archive, "w", zipfile.ZIP_DEFLATED) as z:
        for f in sorted(site.rglob("*")):
            if f.is_file():
                z.write(f, f.relative_to(site).as_posix())
    print(f"web:     {archive} ({archive.stat().st_size / 1e6:.1f} MB)")


def checksums() -> None:
    lines = []
    for f in sorted(OUT.iterdir()):
        if f.is_file() and f.name != "SHA256SUMS.txt":
            lines.append(f"{hashlib.sha256(f.read_bytes()).hexdigest()}  {f.name}")
    (OUT / "SHA256SUMS.txt").write_text("\n".join(lines) + "\n", encoding="utf-8")
    print(f"checksums: {len(lines)} files")


def site(web_dir: Path) -> None:
    if not (web_dir / "index.html").exists():
        raise SystemExit(f"no web build in {web_dir}; run `trunk build` first")
    out = fresh(ROOT / "dist" / "site")
    shutil.copy2(ROOT / "docs" / "user-guide.html", out / "index.html")
    shutil.copytree(web_dir, out / "app")
    (out / ".nojekyll").write_text("", encoding="utf-8")  # serve files as they are
    files = sum(1 for f in out.rglob("*") if f.is_file())
    print(f"site:    {out} ({files} files)")


def check_tag(tag: str) -> None:
    want = f"v{version()}"
    if tag != want:
        raise SystemExit(f"tag {tag} does not match the workspace version: expected {want} (Cargo.toml)")
    print(f"tag {tag} matches Cargo.toml")


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    b = sub.add_parser("build", help="desktop downloads for Rust targets")
    b.add_argument("--target", action="append", required=True, choices=sorted(TARGETS))
    p = sub.add_parser("plugin", help="KiCad plugin packages from dist/bin")
    p.add_argument("--download-base", help="URL the plugin zips will be downloadable from")
    w = sub.add_parser("web", help="the browser version, zipped")
    w.add_argument("--no-opt", action="store_true", help="skip wasm-opt")
    sub.add_parser("checksums", help="SHA256SUMS.txt for dist/release")
    s = sub.add_parser("site", help="the GitHub Pages site: guide and web viewer")
    s.add_argument("--web-dir", type=Path, default=ROOT / "dist" / "web", help="a Trunk build of the viewer")
    t = sub.add_parser("check-tag", help="fail unless the tag matches Cargo.toml")
    t.add_argument("tag")
    args = ap.parse_args()

    if args.cmd == "build":
        build(args.target)
    elif args.cmd == "plugin":
        plugin(args.download_base)
    elif args.cmd == "web":
        web(args.no_opt)
    elif args.cmd == "checksums":
        checksums()
    elif args.cmd == "site":
        site(args.web_dir.resolve())
    else:
        check_tag(args.tag)
    return 0


if __name__ == "__main__":
    sys.exit(main())
