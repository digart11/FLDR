"""Exercise only the isolated FLDR child with window-specific Windows messages.

Use with windows-soak.py and benchmark-startup.py. Requires no input hook or
desktop-wide simulated input. Use an idle desktop and do not interact during
the run. Wall times include input pacing. CPU time and window/resource counts
are measured directly. A key submission alone does not prove a frame painted.
"""
import argparse
import ctypes as c
from ctypes import wintypes as w
import json
from pathlib import Path
import runpy
import struct
import time
import zlib

s = runpy.run_path(str(Path(__file__).with_name("windows-soak.py")))
h, user = s["h"], s["user"]
bindings = ["files.open-in-window", "files.open-dirs-in-tabs", "tab.close",
            "pane.split-h", "pane.close", "nav.back", "nav.forward", "nav.parent",
            "view.grid", "view.details", "edit.select-all", "selection.extend-next"]


def owned(pid):
    found = {}
    @h["callback"]
    def visit(hwnd, _):
        if user.IsWindowVisible(hwnd) and h["owner"](hwnd) == pid:
            text = c.create_unicode_buffer(512)
            if user.GetWindowTextW(hwnd, text, len(text)) and "FLDR" in text.value:
                found[hwnd] = text.value
        return True
    user.EnumWindows(visit, 0)
    return found


def wait_for(check, label, timeout=10):
    start = time.monotonic()
    while time.monotonic() - start < timeout:
        result = check()
        if result:
            return result
        time.sleep(.02)
    raise RuntimeError("No confirmation of " + label)


def send(proc, hwnd, msg, wp, lp):
    if proc.poll() is not None or h["owner"](hwnd) != proc.pid:
        raise RuntimeError("Lost test window")
    if not user.PostMessageW(hwnd, msg, wp, lp):
        raise c.WinError(c.get_last_error())


def key(proc, hwnd, code, delay=.07):
    scan = user.MapVirtualKeyW(code, 0)
    bits = 1 | (scan << 16) | (1 << 24 if 0x21 <= code <= 0x28 else 0)
    send(proc, hwnd, 0x100, code, bits)
    send(proc, hwnd, 0x101, code, bits | 0xc0000000)
    time.sleep(delay)


def bitmap_fixture(folder):
    # Small deterministic BMPs, using only the fixture path.
    for i in range(192):
        pixels = bytes((i, 255-i, 80)) * (96 * 96)
        head = struct.pack("<2sIHHI", b"BM", 54+len(pixels), 0, 0, 54)
        info = struct.pack("<IiiHHIIiiII", 40, 96, 96, 1, 24, 0, len(pixels), 0, 0, 0, 0)
        (folder / f"zz-image-{i:04}.bmp").write_bytes(head + info + pixels)



def content_fingerprint(proc, hwnd):
    # Ask only our own client to render. Return a checksum, never store pixels.
    if proc.poll() is not None or h["owner"](hwnd) != proc.pid:
        raise RuntimeError("Lost test window")
    gdi = c.WinDLL("gdi32")
    for fun, argtypes, restype in [
        (user.GetDC, [w.HWND], w.HDC),
        (user.ReleaseDC, [w.HWND, w.HDC], w.INT),
        (user.GetClientRect, [w.HWND, c.POINTER(w.RECT)], w.BOOL),
        (user.PrintWindow, [w.HWND, w.HDC, w.UINT], w.BOOL),
        (gdi.CreateCompatibleDC, [w.HDC], w.HDC),
        (gdi.CreateCompatibleBitmap, [w.HDC, w.INT, w.INT], w.HBITMAP),
        (gdi.SelectObject, [w.HDC, w.HANDLE], w.HANDLE),
        (gdi.DeleteObject, [w.HANDLE], w.BOOL),
        (gdi.DeleteDC, [w.HDC], w.BOOL),
        (gdi.GetDIBits, [w.HDC, w.HBITMAP, w.UINT, w.UINT, c.c_void_p, c.c_void_p, w.UINT], w.INT)
    ]:
        fun.argtypes = argtypes
        fun.restype = restype
    bounds = w.RECT()
    if not user.GetClientRect(hwnd, c.byref(bounds)):
        return None
    width, height = bounds.right, bounds.bottom
    if not (0 < width * height < 20000000):
        return None
    dc = user.GetDC(hwnd)
    buf = gdi.CreateCompatibleDC(dc)
    bitmap = gdi.CreateCompatibleBitmap(dc, width, height)
    try:
        old = gdi.SelectObject(buf, bitmap)
        ok = user.PrintWindow(hwnd, buf, 3)
        gdi.SelectObject(buf, old)
        if not ok:
            return None
        pixels = c.create_string_buffer(width*height*4)
        info = c.create_string_buffer(struct.pack("<IiiHHIIiiII", 40, width, -height, 1, 32, 0, 0, 0, 0, 0, 0))
        if gdi.GetDIBits(dc, bitmap, 0, height, pixels, info, 0) != height:
            return None
        # Exclude title, sidebar and footer. Detect blank acceleration surfaces.
        sample = pixels.raw[width*height:width*height*3]
        if len(set(sample[::796])) < 3:
            return None
        return zlib.crc32(sample)
    finally:
        gdi.DeleteObject(bitmap)
        gdi.DeleteDC(buf)
        user.ReleaseDC(hwnd, dc)


def exercise(proc, main, root, count):
    start = time.monotonic()
    rows = []
    previews = []
    def snap(label):
        if not user.SendMessageTimeoutW(main, 0, 0, 0, 2, 3000, None):
            raise RuntimeError("Unresponsive primary window")
        row = s["measure"](proc, label, start)
        row["windows"] = len(owned(proc.pid))
        rows.append(row)
        (root/"activity.json").write_text(json.dumps(rows, indent=1), encoding="utf8")
        print(label, row["windows"], row["private_mib"], row["handles"], row["threads"],
              row["gdi"], row["user"], flush=True)
    def press(code, delay=.07):
        key(proc, main, code, delay)
    def command(name, delay=.2):
        press(0x7c+bindings.index(name), delay)
    def other(qv=False):
        return next((hwnd for hwnd, title in owned(proc.pid).items()
                     if hwnd != main and ("Quick View" in title) == qv), None)
    time.sleep(3)
    snap("initial")
    for i in range(count):
        press(0x24)
        command("files.open-in-window")
        child = wait_for(other, "secondary FLDR window")
        time.sleep(.15)
        if i == 0:
            snap("two_windows")
        send(proc, child, 0x10, 0, 0)
        wait_for(lambda: child not in owned(proc.pid), "secondary close")
        time.sleep(.12)
        if (i+1) % 5 == 0:
            snap(f"closed_{i+1}")
    time.sleep(2)
    snap("after_windows")
    for i in range(count):
        press(0x23)
        before = time.monotonic()
        press(0x20, 0)
        viewer = wait_for(lambda: other(True), "Quick View")
        previews.append(round(1000*(time.monotonic()-before), 2))
        original = owned(proc.pid)[viewer]
        for _ in range(8):
            key(proc, viewer, 0x25, .02)
        wait_for(lambda: owned(proc.pid).get(viewer, original) != original, "Quick View path change")
        key(proc, viewer, 0x1b)
        wait_for(lambda: viewer not in owned(proc.pid), "Quick View close")
        if (i+1) % 5 == 0:
            snap(f"quick_view_{i+1}")
    (root/"preview-ms.json").write_text(json.dumps(previews), encoding="utf8")
    snap("after_quick_view")
    press(0x24)
    command("files.open-dirs-in-tabs", .6)
    command("pane.split-h", .6)
    snap("tabs_and_split")
    command("pane.close", .5)
    command("tab.close", .5)
    snap("after_tabs_and_split")
    # Enter a fixture directory using its dedicated action. Navigate only
    # the fixed history pair of that new tab and its parent.
    press(0x24)
    command("files.open-dirs-in-tabs", .5)
    command("nav.parent", .5)
    for i in range(count):
        command("nav.back", .04)
        command("nav.forward", .04)
    time.sleep(1)
    snap("history")
    command("tab.close", .5)
    renders = []
    for mode in ("view.details", "view.grid", "view.details"):
        command(mode, .5)
        press(0x24)
        frames = [content_fingerprint(proc, main)]
        for i in range(40):
            press(0x22, .025)
            if i % 8 == 7:
                frames.append(content_fingerprint(proc, main))
        renders.append((mode, frames))
        press(0x23)
        for _ in range(24):
            press(0x21, .025)
        command("edit.select-all")
        press(0x24)
        for _ in range(20):
            command("selection.extend-next", .025)
        time.sleep(.5)
        snap(mode)
    (root/"renders.json").write_text(json.dumps(renders), encoding="utf8")
    time.sleep(15)
    snap("recovered_15s")
    time.sleep(50)
    snap("recovered_65s")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--exe", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--cycles", type=int, default=20)
    args = parser.parse_args()
    root, exe = args.output.resolve(), args.exe.resolve()
    if root.exists() or root.is_relative_to(s["HERE"].parent) or args.cycles < 1:
        parser.error("New output directory outside the source tree required")
    if b"FLDR isolated startup benchmark" not in exe.read_bytes():
        parser.error("Missing isolation support")
    files = s["fixture"](root)
    for j in range(5000):
        (files/f"list {j:05}.txt").write_bytes(b"fixture")
    bitmap_fixture(files)
    # Seed a real empty profile, then customize only test shortcuts.
    seed_log = root/"seed.log"
    with seed_log.open("xb") as stream:
        proc = s["launch"](exe, root, files, stream)
        try:
            s["ready"](proc, seed_log)
            time.sleep(.5)
        finally:
            s["close"](proc)
    path = root/"config/profiles.json"
    prefs = json.loads(path.read_text(encoding="utf8"))
    active = prefs["profiles"][prefs["active_idx"]]
    active["prefs"]["command_shortcuts"] = {"bindings": {
        command: f"f{13+i}" for i, command in enumerate(bindings)
    }}
    path.write_text(json.dumps(prefs), encoding="utf8")
    settings = root/"config/settings.json"
    data = json.loads(settings.read_text(encoding="utf8"))
    data["autosave_session"] = True
    settings.write_text(json.dumps(data), encoding="utf8")
    log = root/"activity.log"
    with log.open("xb") as stream:
        proc = s["launch"](exe, root, files, stream)
        try:
            main_hwnd = s["ready"](proc, log)
            exercise(proc, main_hwnd, root, args.cycles)
        finally:
            for hwnd in list(owned(proc.pid)):
                if hwnd != locals().get("main_hwnd") and h["owner"](hwnd) == proc.pid:
                    user.PostMessageW(hwnd, 0x10, 0, 0)
            if proc.poll() is None:
                s["close"](proc)
    print("Orderly exit", proc.returncode)


if __name__ == "__main__":
    main()
