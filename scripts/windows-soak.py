"""Measure an isolated Windows FLDR process. Python 3.10+, standard library only.

Run from the checkout with --exe and a new external --output directory.
Use --interactive to perform your own window, navigation and preview exercises
on disposable files before the idle tests. Never open a real profile or folder.
"""
import argparse
import ctypes as c
from ctypes import wintypes as w
import json
import os
from pathlib import Path
import runpy
import subprocess
import time

HERE = Path(__file__).resolve().parent
h = runpy.run_path(str(HERE / 'benchmark-startup.py'))
kernel, user = h["kernel"], h["user"]
user.GetGuiResources.argtypes = [w.HANDLE, w.DWORD]
user.ShowWindowAsync.argtypes = [w.HWND, c.c_int]
user.IsIconic.argtypes = [w.HWND]
kernel.CreateToolhelp32Snapshot.restype = w.HANDLE
kernel.CloseHandle.argtypes = [w.HANDLE]
kernel.Thread32First.argtypes = kernel.Thread32Next.argtypes = [w.HANDLE, c.c_void_p]


def threads(pid):
    # THREADENTRY32 is seven 32-bit fields on both x86 and x64.
    snap = kernel.CreateToolhelp32Snapshot(4, 0)
    if snap == w.HANDLE(-1).value:
        raise c.WinError()
    try:
        entry = (w.DWORD * 7)(28)
        ok = kernel.Thread32First(snap, c.byref(entry))
        count = 0
        while ok:
            count += entry[3] == pid
            entry[0] = 28
            ok = kernel.Thread32Next(snap, c.byref(entry))
        return count
    finally:
        kernel.CloseHandle(snap)


def measure(proc, tag, start):
    if proc.poll() is not None:
        raise RuntimeError(f"Premature exit {proc.returncode}")
    handle = w.HANDLE(int(proc._handle))
    count = w.DWORD()
    if not kernel.GetProcessHandleCount(handle, c.byref(count)):
        raise c.WinError()
    cpu, mem = h["sample"](proc)
    return dict(phase=tag, seconds=round(time.monotonic()-start, 3), cpu_ms=cpu*1000,
                private_mib=round(mem.private/2**20, 3), rss_mib=round(mem.rss/2**20, 3),
                handles=count.value, threads=threads(proc.pid),
                gdi=user.GetGuiResources(handle, 0), user=user.GetGuiResources(handle, 1))


def fixture(root):
    root.mkdir(parents=True)
    for name in ("config", "local", "temp", "files"):
        (root / name).mkdir()
    (root / "config/settings.json").write_text(json.dumps(dict(
        getting_started_seen=True, autosave_session=False, show_inspector=False,
        eco_mode=False, automatic_folder_statistics=True,
        folder_statistics_ssd=True, folder_statistics_hdd=True,
        folder_statistics_network=False)), encoding="utf8")
    files = root / "files"
    for i in range(40):
        folder = files / f"folder {i:02}"
        folder.mkdir()
        for j in range(32):
            (folder / f"note {j:02}.txt").write_bytes(b"isolated FLDR sample\n" * 10)
    for i in range(256):
        (files / f"document {i:03}.txt").write_bytes(b"isolated FLDR sample\n")
    return files


def launch(exe, root, files, stream):
    env = dict(os.environ, FLDR_BENCHMARK_DIR=str(root), LOCALAPPDATA=str(root/"local"),
               FLDR_CONFIG_DIR=str(root/"config"), TEMP=str(root/"temp"), TMP=str(root/"temp"))
    return subprocess.Popen([exe, files], cwd=root, env=env, stdin=subprocess.DEVNULL,
                            stdout=stream, stderr=subprocess.STDOUT)


def ready(proc, log):
    start = time.monotonic()
    while proc.poll() is None and time.monotonic() - start < 45:
        hwnd = h["window"](proc.pid)
        if hwnd and "first focused directory listing applied" in h["phases"](log):
            return hwnd
        time.sleep(.05)
    raise RuntimeError(f"Window or listing unavailable, see {log}")


def close(proc):
    hwnd = h["window"](proc.pid)
    if hwnd and h["owner"](hwnd) == proc.pid:
        user.PostMessageW(hwnd, 0x10, 0, 0)
    try:
        proc.wait(timeout=15)
    except subprocess.TimeoutExpired:
        proc.terminate()
        proc.wait()
        raise RuntimeError("Owned benchmark did not close cleanly")
    if proc.returncode:
        raise RuntimeError(f"Exit code {proc.returncode}")


def inspect_phase(proc, hwnd, name, duration, minimized, start, root):
    if duration <= 0:
        return
    rows = []
    begin = time.monotonic()
    while True:
        if h["owner"](hwnd) != proc.pid or bool(user.IsIconic(hwnd)) != minimized:
            raise RuntimeError("Benchmark window changed state")
        rows.append(measure(proc, name, start))
        (root / (name + ".json")).write_text(json.dumps(rows, indent=1), encoding="utf8")
        left = begin + duration - time.monotonic()
        if left <= 0:
            break
        time.sleep(min(5, left))
    first, last = rows[0], rows[-1]
    seconds = last["seconds"]-first["seconds"]
    print(name, "one-core CPU %", round((last["cpu_ms"]-first["cpu_ms"])/seconds/10, 3),
          {key: (first[key],max(row[key] for row in rows),last[key])
           for key in ("private_mib", "rss_mib", "handles", "threads", "gdi", "user")}, flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--exe", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--visible", type=int, default=300)
    parser.add_argument("--minimized", type=int, default=100)
    parser.add_argument("--interactive", action="store_true")
    args = parser.parse_args()
    root, exe = args.output.resolve(), args.exe.resolve()
    if root.is_relative_to(HERE.parent) or root.exists():
        parser.error("Use a new external directory")
    if b"FLDR isolated startup benchmark" not in exe.read_bytes():
        parser.error("Missing isolation support")
    files = fixture(root)
    log = root / "application.log"
    with log.open("xb") as stream:
        start = time.monotonic()
        proc = launch(exe, root, files, stream)
        try:
            hwnd = ready(proc, log)
            if args.interactive:
                input("Exercise only the disposable fixture. Leave one window open and press Enter.")
                hwnd = h["window"](proc.pid)
            time.sleep(7)
            inspect_phase(proc, hwnd, "visible", args.visible, False, start, root)
            if args.minimized:
                if h["owner"](hwnd) != proc.pid:
                    raise RuntimeError("Window replaced")
                user.ShowWindowAsync(hwnd, 6)
                time.sleep(2)
                inspect_phase(proc, hwnd, "minimized", args.minimized, True, start, root)
                user.ShowWindowAsync(hwnd, 9)
                time.sleep(3)
                print("restored", measure(proc, "restored", start), flush=True)
        finally:
            if proc.poll() is None:
                close(proc)
        if proc.returncode:
            raise RuntimeError(f"Exit {proc.returncode}")
    print("Orderly exit", proc.returncode)


if __name__ == "__main__":
    main()
