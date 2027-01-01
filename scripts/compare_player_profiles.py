"""Measure two trusted, locally built SDK players against the same game and input."""

import argparse
import hashlib
import json
from pathlib import Path
import re
import statistics
import subprocess
import sys


def exactly(pattern, text):
    matches = re.findall(pattern, text, re.MULTILINE)
    if len(matches) != 1:
        raise ValueError(f"Expected one {pattern!r}, got {len(matches)}")
    return matches[0]


def sample(path, game, replay, frames):
    command = [path, game, "--frames", str(frames), "--profile-inputs", replay,
               "--benchmark-budget-ms", "4"]
    # Peak resident memory for one process, not a sum or a cumulative parent high-water mark.
    if sys.platform == "darwin":
        command = ["/usr/bin/time", "-l", *command]
    elif sys.platform == "linux":
        command = ["/usr/bin/time", "-f", "rss_kb=%M", *command]
    run = subprocess.run(command, text=True, capture_output=True, timeout=180)
    if run.returncode:
        raise RuntimeError(f"{path.name} exited {run.returncode}: {run.stderr[-2000:]}")
    rss = None
    if sys.platform == "darwin":
        rss = int(exactly(r"^\s*(\d+)\s+maximum resident set size", run.stderr))
    elif sys.platform == "linux":
        rss = 1024 * int(exactly(r"^rss_kb=(\d+)$", run.stderr))
    return {
        "peak_rss_bytes": rss,
        "renderer_ms": float(exactly(r"^MIR renderer ready ms=([0-9.]+)$", run.stdout)),
        "adapter": exactly(r"^(.+) 640×360, \d+ fixed ticks per run,", run.stdout),
        "fixed_rgba": exactly(r"^MIR fixed last frame rgba=([0-9a-f]{16})$", run.stdout),
    }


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
    reference = None
    paths = {}
    for identity, entry in profiles.items():
        filename = entry["file"]
        path = manifest.parent / filename
        if (path.name != filename or path.is_symlink() or not path.is_file()
                or not entry["audio"] or not entry["zero_alloc"]
                or entry["post_fx"] != (identity == "effects")
                or path.stat().st_size != entry["size"] or digest(path) != entry["sha256"]):
            raise ValueError(f"Unexpected file or feature table for {identity}")
        paths[identity] = path
        output["players"][identity] = dict(executable_bytes=entry["size"],
            total_bytes=entry["size"] + game_size, sha256=entry["sha256"], samples=[])
        trace = subprocess.check_output(
            [path, game, "--profile-inputs", replay, "--trace-exposures", str(frames)], timeout=180)
        if not trace:
            raise ValueError("Missing fixed-tick trace")
        if reference is not None and trace != reference:
            first = next((i for i, (a, b) in enumerate(zip(trace.splitlines(), reference.splitlines()), 1)
                          if a != b), "length")
            raise ValueError(f"First replay difference at trace line {first}")
        reference = trace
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
            stats[f"median_{key}"] = statistics.median(values) if None not in values else None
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
