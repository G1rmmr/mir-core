"""Measure two trusted, locally built SDK players against the same game and input."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import signal
import statistics
import subprocess
import sys


TIMEOUT = 180


def exactly(pattern, text):
    matches = re.findall(pattern, text, re.MULTILINE)
    if len(matches) != 1:
        raise ValueError(f"Expected one {pattern!r}, got {len(matches)}")
    return matches[0]


def check_exit(path, returncode, stderr):
    if returncode:
        diagnostic = stderr[-2000:].decode("utf-8", errors="replace")
        raise RuntimeError(f"{path.name} exited {returncode}: {diagnostic}")


def windows_peak_rss(handle):
    import ctypes
    from ctypes import wintypes

    if ctypes.sizeof(ctypes.c_size_t) != 8:
        raise RuntimeError("Peak RSS for the Windows x64 SDK requires 64-bit Python")

    class ProcessMemoryCounters(ctypes.Structure):
        _fields_ = [
            ("cb", wintypes.DWORD),
            ("PageFaultCount", wintypes.DWORD),
            ("PeakWorkingSetSize", ctypes.c_size_t),
            ("WorkingSetSize", ctypes.c_size_t),
            ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
            ("QuotaPagedPoolUsage", ctypes.c_size_t),
            ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
            ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
            ("PagefileUsage", ctypes.c_size_t),
            ("PeakPagefileUsage", ctypes.c_size_t),
        ]

    counters = ProcessMemoryCounters()
    counters.cb = ctypes.sizeof(counters)
    psapi = ctypes.WinDLL("psapi.dll", use_last_error=True)
    query = psapi.GetProcessMemoryInfo
    query.argtypes = [wintypes.HANDLE, ctypes.POINTER(ProcessMemoryCounters), wintypes.DWORD]
    query.restype = wintypes.BOOL
    if not query(handle, ctypes.byref(counters), counters.cb):
        raise ctypes.WinError(ctypes.get_last_error())
    return counters.PeakWorkingSetSize


def measure(command):
    windows = sys.platform == "win32"
    env = None
    timer = []
    if not windows:
        env = {**os.environ, "LC_ALL": "C"}
        if sys.platform == "darwin":
            timer = ["/usr/bin/time", "-l"]
            pattern, scale = r"^[ \t]*(\d+)[ \t]+maximum resident set size$", 1
        elif sys.platform == "linux":
            timer_path = shutil.which("/usr/bin/time") or shutil.which("time")
            if timer_path is None:
                raise RuntimeError("Peak RSS on Linux requires GNU time (/usr/bin/time or PATH)")
            timer = [timer_path, "-f", "rss_kb=%M", "--"]
            pattern, scale = r"^rss_kb=(\d+)$", 1024
        else:
            raise RuntimeError(f"Peak RSS measurement is unsupported on {sys.platform}")
    with subprocess.Popen([*timer, *command], stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                          env=env, start_new_session=not windows) as player:
        try:
            stdout, stderr = player.communicate(timeout=TIMEOUT)
        except BaseException:
            if windows:
                player.kill()
            else:
                # Terminate the timer and the measured process together on timeout.
                try:
                    os.killpg(player.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
            player.wait()
            raise
        check_exit(command[0], player.returncode, stderr)
        if windows:
            # CPython retains the CreateProcess handle after exit. Query the kernel
            # high-water mark through that handle to cover even short-lived children.
            rss = windows_peak_rss(int(player._handle))
        else:
            timing = stderr.decode("utf-8", errors="replace").replace("\r\n", "\n")
            rss = scale * int(exactly(pattern, timing))
    if rss <= 0:
        raise RuntimeError(f"Missing positive peak RSS for {command[0].name}")
    return stdout, rss


def sample(path, game, replay, frames):
    command = [path, game, "--frames", str(frames), "--profile-inputs", replay,
               "--benchmark-budget-ms", "4"]
    stdout, rss = measure(command)
    report = stdout.decode("utf-8").replace("\r\n", "\n")
    adapter, ticks = exactly(r"^(.+ \([^)]+\)) 640×360, (\d+) fixed ticks per run,", report)
    if int(ticks) != frames:
        raise ValueError(f"{path.name} reported {ticks} ticks per run, expected {frames}")
    for mode in ("fixed", "adaptive"):
        measured = int(exactly(rf"^{mode}: (\d+) samples,", report))
        if measured != frames - 30:
            raise ValueError(f"{path.name} reported {measured} {mode} samples, expected {frames - 30}")
    return {
        "peak_rss_bytes": rss,
        "renderer_ms": float(exactly(r"^MIR renderer ready ms=(\d+\.\d{3})$", report)),
        "adapter": adapter,
        "fixed_rgba": exactly(r"^MIR fixed last frame rgba=([0-9a-f]{16})$", report),
    }


def exposure_trace(path, game, replay, frames):
    command = [path, game, "--profile-inputs", replay, "--trace-exposures", str(frames)]
    run = subprocess.run(command, capture_output=True, timeout=TIMEOUT)
    check_exit(path, run.returncode, run.stderr)
    trace = run.stdout.replace(b"\r\n", b"\n")
    lines = trace.splitlines()
    if len(lines) != frames + 1:
        raise ValueError(f"{path.name} returned {len(lines)} trace lines, expected {frames + 1}")
    for tick, line in enumerate(lines):
        record = json.loads(line.decode("utf-8"))
        if not isinstance(record, dict) or type(record.get("tick")) is not int or record["tick"] != tick:
            raise ValueError(f"{path.name} did not report trace tick {tick}")
    return trace


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def compare(manifest, game, replay, frames, samples):
    if frames < 31 or samples < 1:
        raise ValueError("At least 31 frames and one sample required")
    sdk = json.loads(manifest.read_text(encoding="utf-8"))
    profiles = {p["id"]: p for p in sdk["players"]}
    if sdk["schema"] != 1 or len(sdk["players"]) != 2 or set(profiles) != {"base", "effects"}:
        raise ValueError("Expected an SDK v1 base/effects pair")
    game_size = game.stat().st_size
    inputs = dict(game_sha256=digest(game), replay_sha256=digest(replay))
    output = dict(**inputs, game_bytes=game_size, frames=frames, players={})
    paths = {}
    for identity, entry in profiles.items():
        filename = entry["file"]
        path = manifest.parent / filename
        if (path.name != filename or path.is_symlink() or not path.is_file()
                or entry["audio"] is not True or entry["zero_alloc"] is not True
                or entry["post_fx"] is not (identity == "effects")
                or path.stat().st_size != entry["size"] or digest(path) != entry["sha256"]):
            raise ValueError(f"Unexpected file or feature table for {identity}")
        paths[identity] = path.resolve()
        output["players"][identity] = dict(executable_bytes=entry["size"],
            total_bytes=entry["size"] + game_size, sha256=entry["sha256"], samples=[])
    if profiles["base"]["sha256"] == profiles["effects"]["sha256"]:
        raise ValueError("SDK base and effects entries contain the same player")
    reference = exposure_trace(paths["base"], game, replay, frames)
    trace = exposure_trace(paths["effects"], game, replay, frames)
    if trace != reference:
        first = next((i for i, (a, b) in enumerate(zip(trace.splitlines(), reference.splitlines()), 1)
                      if a != b), "line ending")
        raise ValueError(f"First replay difference at trace line {first}")
    output["trace_sha256"] = hashlib.sha256(reference).hexdigest()
    # Warm each process once, then alternate order. Include warm-ups in the pixel check.
    for iteration in range(samples + 1):
        order = ("effects", "base") if iteration % 2 == 0 else ("base", "effects")
        for identity in order:
            result = sample(paths[identity], game, replay, frames)
            for key in ("adapter", "fixed_rgba"):
                value = result.pop(key)
                if output.setdefault(key, value) != value:
                    raise ValueError(f"{key} changed for {identity} at iteration {iteration}")
            if iteration:
                output["players"][identity]["samples"].append(result)
    for stats in output["players"].values():
        for key in ("renderer_ms", "peak_rss_bytes"):
            values = [s[key] for s in stats["samples"]]
            stats[f"median_{key}"] = statistics.median(values)
    if digest(game) != inputs["game_sha256"] or digest(replay) != inputs["replay_sha256"]:
        raise ValueError("Inputs changed during measurement")
    output["saved_bytes"] = profiles["effects"]["size"] - profiles["base"]["size"]
    return output


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("manifest", type=Path, help="manifest from a trusted local player_profiles.py build")
    parser.add_argument("game", type=Path)
    parser.add_argument("replay", type=Path)
    parser.add_argument("--frames", type=int, required=True)
    parser.add_argument("--samples", type=int, default=5)
    print(json.dumps(compare(**vars(parser.parse_args())), indent=2))
