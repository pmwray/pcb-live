r"""pcb-live launcher, run by KiCad from the PCB editor's toolbar button.

It starts what the viewer needs and stays to supervise it:

1. pcb-bridge, unless something already listens on port 9420;
2. the KiCad sync daemon (``sync_daemon.py``), on the KiCad API socket
   KiCad hands to plugins (``KICAD_API_SOCKET``/``KICAD_API_TOKEN``);
3. pcb-viewer, connected to the bridge.

When the viewer closes, it stops the daemon, and the bridge if it started
it. A second click while all this runs does nothing. Logs go to
``%LOCALAPPDATA%\pcb-live\launcher.log``.

Only the standard library is used here; the daemon needs the plugin's
requirements (kicad-python, websockets), which KiCad installs.
"""

from __future__ import annotations

import ctypes
import os
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import IO

HERE = Path(__file__).resolve().parent
PORT = int(os.environ.get("PCB_LIVE_PORT", "9420"))
URL = f"ws://127.0.0.1:{PORT}"
WINDOWS = sys.platform == "win32"
NO_WINDOW = 0x08000000 if WINDOWS else 0  # CREATE_NO_WINDOW
STATE = Path(os.environ.get("LOCALAPPDATA") or tempfile.gettempdir()) / "pcb-live"
LOCK = STATE / "launcher.pid"


def binary(name: str) -> Path:
    """A bundled program (``bin/``), or one from ``PCB_LIVE_BIN``."""
    folder = Path(os.environ.get("PCB_LIVE_BIN") or HERE / "bin")
    return folder / (name + (".exe" if WINDOWS else ""))


def bridge_up() -> bool:
    """Whether a WebSocket server answers on the port (a real handshake, so
    the bridge doesn't log a broken connection)."""
    request = (
        f"GET / HTTP/1.1\r\nHost: 127.0.0.1:{PORT}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
        "Sec-WebSocket-Key: cGNiLWxpdmUtcHJvYmUtMQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    )
    try:
        with socket.create_connection(("127.0.0.1", PORT), timeout=0.5) as s:
            s.sendall(request.encode())
            ok = s.recv(64).startswith(b"HTTP/1.1 101")
            if ok:  # close politely (a masked, empty close frame)
                s.sendall(b"\x88\x80\x00\x00\x00\x00")
                s.recv(64)
            return ok
    except OSError:
        return False


def alive(pid: int) -> bool:
    if WINDOWS:
        k32 = ctypes.windll.kernel32
        h = k32.OpenProcess(0x1000, False, pid)  # PROCESS_QUERY_LIMITED_INFORMATION
        if not h:
            return False
        code = ctypes.c_ulong()
        ok = k32.GetExitCodeProcess(h, ctypes.byref(code))
        k32.CloseHandle(h)
        return bool(ok) and code.value == 259  # STILL_ACTIVE
    try:
        os.kill(pid, 0)
        return True
    except OSError:
        return False


def note(log: IO[str], text: str) -> None:
    log.write(f"{time.strftime('%H:%M:%S')} launcher: {text}\n")
    log.flush()


def stop(p: subprocess.Popen[bytes] | None) -> None:
    if p is None or p.poll() is not None:
        return
    p.terminate()
    try:
        p.wait(timeout=5)
    except subprocess.TimeoutExpired:
        p.kill()


def main() -> int:
    STATE.mkdir(parents=True, exist_ok=True)
    log = open(STATE / "launcher.log", "a", encoding="utf-8", buffering=1)
    try:
        if LOCK.exists():
            try:
                if alive(int(LOCK.read_text().strip())):
                    note(log, "already running; nothing to do")
                    return 0
            except ValueError:
                pass
        LOCK.write_text(str(os.getpid()))
        return supervise(log)
    finally:
        try:
            if LOCK.read_text().strip() == str(os.getpid()):
                LOCK.unlink()
        except OSError:
            pass
        log.close()


def supervise(log: IO[str]) -> int:
    for name in ("pcb-bridge", "pcb-viewer"):
        if not binary(name).exists():
            note(log, f"missing {binary(name)}")
            return 1
    out = {"stdout": log, "stderr": subprocess.STDOUT, "creationflags": NO_WINDOW}
    bridge = daemon = None
    try:
        if bridge_up():
            note(log, f"using the bridge already on port {PORT}")
        else:
            note(log, "starting pcb-bridge")
            bridge = subprocess.Popen([str(binary("pcb-bridge")), "--ws-port", str(PORT)], **out)  # type: ignore[call-overload]
            deadline = time.monotonic() + 20
            while not bridge_up():
                if bridge.poll() is not None or time.monotonic() > deadline:
                    note(log, "pcb-bridge did not start")
                    return 1
                time.sleep(0.1)
        note(log, f"starting the sync daemon ({sys.executable})")
        daemon = subprocess.Popen(  # type: ignore[call-overload]
            [sys.executable, str(HERE / "sync_daemon.py"), "--bridge", URL], env=os.environ.copy(), **out
        )
        note(log, "starting pcb-viewer")
        viewer = subprocess.Popen([str(binary("pcb-viewer")), "--connect", URL], **out)  # type: ignore[call-overload]
        viewer.wait()
        note(log, f"viewer closed ({viewer.returncode}); stopping")
        return 0
    finally:
        stop(daemon)
        stop(bridge)


if __name__ == "__main__":
    sys.exit(main())
