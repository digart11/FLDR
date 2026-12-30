"""Exercise the real GPUI window-close observer with disposable local images.

Run with -B, an isolated FLDR executable and a fresh local output directory.
Closing Quick View from the *owner* while it is updating caused a fatal
reentrant session snapshot. Closing with Escape alone misses that path.
"""
import argparse
import ctypes as c
import json
import os
from pathlib import Path
import runpy
import struct
import subprocess
import time
import zlib

startup = runpy.run_path(str(Path(__file__).with_name("benchmark-startup.py")))
user, owner = startup["user"], startup["owner"]


def image(value):
    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))

    rgb = bytes((value, 95, 200)) * 256
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", 256, 256, 8, 2, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress((b"\0" + rgb) * 256)) + chunk(b"IEND", b""))


def exercise(proc, log):
    def until(check):
        limit = time.monotonic() + 15
        while time.monotonic() < limit:
            if proc.poll() is not None:
                raise RuntimeError(f"FLDR exited ({proc.returncode}), see {log}")
            result = check()
            if result:
                return result
            time.sleep(0.03)
        raise TimeoutError(f"Expected Quick View transition, see {log}")

    main = until(lambda: startup["window"](proc.pid))
    until(lambda: "first focused directory listing applied" in startup["phases"](log))

    def viewer():
        found = []

        @startup["callback"]
        def visit(h, _):
            if h != main and owner(h) == proc.pid and user.IsWindowVisible(h):
                title = c.create_unicode_buffer(256)
                user.GetWindowTextW(h, title, len(title))
                if "Quick View" in title.value:
                    found.append((h, title.value))
            return True

        user.EnumWindows(visit, 0)
        return found[0] if found else (None, "")

    def key(h, vk):
        if proc.poll() is not None or not h or owner(h) != proc.pid:
            raise RuntimeError("Test window is unavailable")
        if not (user.PostMessageW(h, 0x100, vk, 1) and user.PostMessageW(h, 0x101, vk, 0xC0000001)):
            raise c.WinError(c.get_last_error())

    time.sleep(0.5)
    key(main, 0x23)  # End selects the last image regardless of the parent entry.
    for _ in range(3):
        key(main, 0x20)
        until(lambda: "b.png" in viewer()[1])
        key(viewer()[0], 0x25)
        until(lambda: "a.png" in viewer()[1])
        key(main, 0x20)  # Main pane removes the viewer during App::update.
        until(lambda: viewer()[0] is None)
        key(main, 0x20)
        until(lambda: "a.png" in viewer()[1])
        key(viewer()[0], 0x1B)
        until(lambda: viewer()[0] is None)
        key(main, 0x23)
    if owner(main) == proc.pid:
        user.PostMessageW(main, 0x10, 0, 0)
    if proc.wait(timeout=15) or (log.parent / "local/FLDR/Crashes/panics.log").exists():
        raise RuntimeError(f"Quick View did not shut down cleanly, see {log}")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--exe", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    root, exe = args.output.resolve(), args.exe.resolve()
    if root.is_relative_to(Path(__file__).resolve().parents[1]) or root.drive.lower() == os.environ["SystemDrive"].lower():
        parser.error("Choose a fresh test directory outside the system drive and checkout")
    if b"FLDR isolated startup benchmark" not in exe.read_bytes():
        parser.error("A build with benchmark isolation is required")
    root.mkdir(parents=True)
    for item in ("images", "config", "temp", "local"):
        (root / item).mkdir()
    for name, color in [("a", 64), ("b", 192)]:
        (root / "images" / f"{name}.png").write_bytes(image(color))
    (root / "config/settings.json").write_text(json.dumps(dict(
        getting_started_seen=True, autosave_session=True, show_inspector=False)))
    env = dict(os.environ, FLDR_CONFIG_DIR=str(root / "config"), FLDR_BENCHMARK_DIR=str(root),
               LOCALAPPDATA=str(root / "local"), TEMP=str(root / "temp"), TMP=str(root / "temp"),
               TMPDIR=str(root / "temp"))
    log = root / "test.log"
    with log.open("xb") as stream:
        proc = subprocess.Popen([exe, root / "images"], cwd=root, env=env,
                                stdin=subprocess.DEVNULL, stdout=stream, stderr=stream)
        try:
            exercise(proc, log)
        finally:
            if proc.poll() is None:
                proc.terminate()
                proc.wait(timeout=10)
    print("Quick View close, reopen, arrow navigation and owner shutdown passed")


if __name__ == "__main__":
    main()
