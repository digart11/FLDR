r"""Windows startup benchmark for an opt-in, isolated FLDR build.

Example: python -B scripts/benchmark-startup.py --output .\results
The first launch uses a fresh profile. Warm launches reuse it. No cache flush.
"""
import argparse
import ctypes as c
from ctypes import wintypes as w
import json
import os
from pathlib import Path
import re
from statistics import median
import subprocess
import time

user = c.WinDLL("user32", use_last_error=True)
kernel = c.WinDLL("kernel32", use_last_error=True)
psapi = c.WinDLL("psapi", use_last_error=True)
callback = c.WINFUNCTYPE(w.BOOL, w.HWND, w.LPARAM)
user.EnumWindows.argtypes = [callback, w.LPARAM]
user.GetWindowThreadProcessId.argtypes = [w.HWND, c.POINTER(w.DWORD)]
user.IsWindowVisible.argtypes = [w.HWND]
user.GetWindowTextW.argtypes = [w.HWND, w.LPWSTR, c.c_int]
user.SendMessageTimeoutW.argtypes = [w.HWND, w.UINT, w.WPARAM, w.LPARAM,
                                     w.UINT, w.UINT, c.POINTER(c.c_size_t)]
user.PostMessageW.argtypes = [w.HWND, w.UINT, w.WPARAM, w.LPARAM]


class Memory(c.Structure):
    _fields_ = [("size", w.DWORD), ("faults", w.DWORD)] + [
        (name, c.c_size_t) for name in ("peak", "rss", "peak_pool", "pool",
                                        "peak_np", "np", "page", "peak_page", "private")]


def sample(proc):
    handle = w.HANDLE(int(proc._handle))
    times = [c.c_ulonglong() for _ in range(4)]
    mem = Memory()
    mem.size = c.sizeof(mem)
    if not kernel.GetProcessTimes(handle, *map(c.byref, times)):
        raise c.WinError(c.get_last_error())
    if not psapi.GetProcessMemoryInfo(handle, c.byref(mem), mem.size):
        raise c.WinError(c.get_last_error())
    return (times[2].value + times[3].value) / 1e7, mem


def owner(hwnd):
    pid = w.DWORD()
    user.GetWindowThreadProcessId(hwnd, c.byref(pid))
    return pid.value


def window(pid):
    found = []
    @callback
    def examine(hwnd, _):
        if user.IsWindowVisible(hwnd) and owner(hwnd) == pid:
            title = c.create_unicode_buffer(256)
            if user.GetWindowTextW(hwnd, title, len(title)) and "FLDR" in title.value:
                found.append(hwnd)
                return False
        return True
    user.EnumWindows(examine, 0)
    return found[0] if found else None


def phases(log):
    text = re.sub(r"\x1b\[[0-9;]*m", "", log.read_text(encoding="utf8", errors="replace"))
    result = {}
    for line in text.splitlines():
        name = re.search(r"(?<!:)startup: (.+?)(?:\s+\w+=|$)", line)
        elapsed = re.search(r"total_ms=(\d+)", line)
        if name and elapsed:
            result[name[1].strip()] = int(elapsed[1])
    return result


def run(exe, root, files, index, idle, settle):
    log = root / f"run-{index}.log"
    env = dict(os.environ, FLDR_BENCHMARK_DIR=str(root), LOCALAPPDATA=str(root / "local"))
    with log.open("xb") as stream:
        start = time.perf_counter()
        proc = subprocess.Popen([exe, files], cwd=root, env=env, stdin=subprocess.DEVNULL,
                                stdout=stream, stderr=subprocess.STDOUT)
        hwnd = None
        try:
            result = {}
            while True:
                if proc.poll() is not None or time.perf_counter() - start > 20:
                    raise RuntimeError(f"Startup did not complete, see {log}")
                if not hwnd:
                    hwnd = window(proc.pid)
                    if hwnd:
                        result["visible_ms"] = 1000 * (time.perf_counter() - start)
                if hwnd:
                    trace = phases(log)
                    if ("first focused directory listing applied" in trace
                            and "frame following first render" in trace
                            and user.SendMessageTimeoutW(hwnd, 0, 0, 0, 2, 100, None)):
                        result["ready_ms"] = 1000 * (time.perf_counter() - start)
                        break
                time.sleep(0.005)
            # Include initial appearance animations in the startup CPU sample.
            time.sleep(max(0, 2 - (time.perf_counter() - start)))
            before, mem = sample(proc)
            result.update(cpu_start_ms=1000 * before, rss_mib=mem.rss / 2**20,
                          private_mib=mem.private / 2**20, phases=phases(log))
            if idle:
                # Keep initial background work separate from the settled sample.
                time.sleep(settle)
                settled, _ = sample(proc)
                result["settling_cpu_ms"] = (settled - before) * 1000
                begin = time.perf_counter()
                time.sleep(idle)
                after, mem = sample(proc)
                result["idle_core_pct"] = 100 * (after - settled) / (time.perf_counter() - begin)
                result["idle_private_mib"] = mem.private / 2**20
        finally:
            if proc.poll() is None:
                if hwnd and owner(hwnd) == proc.pid:
                    user.PostMessageW(hwnd, 0x10, 0, 0)  # WM_CLOSE
                try:
                    proc.wait(timeout=8)
                except subprocess.TimeoutExpired:
                    proc.terminate()
                    proc.wait()
                    raise RuntimeError(f"Benchmark process did not close, see {log}")
        if proc.returncode:
            raise RuntimeError(f"Exit {proc.returncode}, see {log}")
        return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--exe", type=Path, default=Path(os.environ.get("CARGO_TARGET_DIR", "target"))
                        / "release-perf" / "FLDR.exe")
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--count", type=int, default=128)
    parser.add_argument("--warm", type=int, default=5)
    parser.add_argument("--idle", type=float, default=5)
    parser.add_argument("--settle", type=float, default=5,
                        help="seconds after the 2 s startup sample before measuring idle CPU")
    args = parser.parse_args()
    if args.settle < 0 or args.idle < 0:
        parser.error("Set nonnegative idle and settling times")
    root, exe = args.output.resolve(), args.exe.resolve()
    if root.is_relative_to(Path(__file__).resolve().parents[1]):
        parser.error("Choose a new directory outside the source tree")
    if b"FLDR isolated startup benchmark" not in exe.read_bytes():
        parser.error("Build FLDR with benchmark isolation before running")
    if args.warm < 1 or args.count < 1:
        parser.error("Provide positive fixture and warm run counts")
    root.mkdir(parents=True)
    files = root / "files"
    files.mkdir()
    for i in range(args.count):
        (files / f"document-{i}.txt").write_bytes(b"startup fixture\n")
    (root / "config").mkdir()
    (root / "local").mkdir()
    (root / "config/settings.json").write_text(json.dumps({
        "getting_started_seen": True, "autosave_session": False,
        "show_inspector": False, "eco_mode": False,
    }), encoding="utf8")
    results = []
    for i in range(args.warm + 1):
        item = run(exe, root, files, i, args.idle if i == args.warm else 0, args.settle)
        results.append(item)
        print(i, {k: round(v, 2) for k, v in item.items() if k != "phases"}, flush=True)
        (root / "results.json").write_text(json.dumps(results, indent=2), encoding="utf8")
    print("Warm medians", {k: round(median(r[k] for r in results[1:]), 2)
                            for k in results[0] if k != "phases"})


if __name__ == "__main__":
    main()
