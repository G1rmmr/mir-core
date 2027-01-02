"""Run allocation fixtures in same-input process batches with optional Rayon controls."""
import argparse
import collections
import concurrent.futures
import hashlib
import os
import pathlib
import re
import subprocess
import sys

# Non-transition ticks, transition ticks. Only the second group starts MIR's
# physics pool. Persist can still use Rayon through Wasmtime compilation.
controls = {
    "--persist-fixture": (714, 6),
    "--persist-components-fixture": (714, 6),
    "--persist-restart-fixture": (733, 4),
    "--prefab-spawn-fixture": (720, 0),
}
physics = {
    "--joint-fixture": (732, 3),
    "--large-island-fixture": (600, 0),
    "--large-island-contacts-fixture": (600, 0),
    "--collider-shapes-fixture": (720, 0),
}
# Environment value, number of workers started by broadcast, EPA reservations.
modes = {"warm": ("1", 4, 4), "broadcast": ("broadcast", 4, 0), "cold": ("0", 0, 0)}
metrics = re.compile(
    r"^(scene load|deployment preparation|scene transition ticks|simulation|play camera|"
    r"first reused frame|remaining reused frames|owned presentation): (\d+) samples, (\d+) calls, "
    r"(\d+) requested bytes$", re.MULTILINE)
startup = ("scene load", "deployment preparation")
allocation_errors = {
    "simulation": ("simulation",),
    "owned presentation": ("owned presentation",),
    "display frame": ("remaining reused frames",),
    "scene change": ("scene transition ticks", "first reused frame"),
}

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--exe", type=pathlib.Path,
                    default=pathlib.Path("target/release/examples/runtime_allocations"))
parser.add_argument("--rounds", type=int, default=40, help="Process launches per fixture and mode")
parser.add_argument("--workers", type=int, default=4, help="Concurrent processes")
selection = parser.add_mutually_exclusive_group()
selection.add_argument("--compare-warmup", action="store_true",
                       help="Measure broadcast-only and cold physics workers alongside the normal path")
selection.add_argument("--persist-only", action="store_true",
                       help="Stress the 720-tick Persist replay without starting the physics pool")
args = parser.parse_args()
if args.rounds < 1 or args.workers < 1:
    parser.error("rounds and workers must be positive")
executable = args.exe.resolve()
if sys.platform == "win32" and executable.suffix.lower() != ".exe":
    executable = executable.with_suffix(".exe")
if not executable.is_file():
    parser.error(f"Build the runtime_allocations example first: {executable}")


def measure(case):
    mode, fixture = case
    ticks, changes = (physics if fixture in physics else controls)[fixture]
    flags = ["--require-zero-simulation", "--require-zero-display"]
    if changes:
        flags.append("--require-zero-transitions")
    value, warmed, epa = modes[mode]
    env = dict(os.environ, MIR_PHYSICS_THREADS="4", MIR_PHYSICS_WORKER_WARMUP=value)
    try:
        result = subprocess.run([executable, fixture, *flags], env=env, capture_output=True,
                                encoding="utf-8", errors="replace", timeout=120)
    except (OSError, subprocess.TimeoutExpired) as error:
        return {}, None, str(error)
    expected = {
        "scene load": 1, "deployment preparation": 3, "scene transition ticks": changes,
        "simulation": ticks, "play camera": ticks + changes,
        "owned presentation": ticks + changes,
        "first reused frame": changes + 1, "remaining reused frames": ticks - 1,
    }
    rows = metrics.findall(result.stdout)
    samples = {group: (int(calls), int(size)) for group, _, calls, size in rows}
    counts = {group: int(count) for group, count, _, _ in rows}
    pool = [line for line in result.stderr.splitlines() if line.startswith("MIR physics pool")]
    expected_pool = ([f"MIR physics pool threads=4 warmed={warmed} epa={epa}"]
                     if fixture in physics else [])
    # A cold worker may start during any measured phase. Report the original
    # strict exit separately, and require the corresponding counter as proof.
    # The production path and every non-physics control must pass all phases.
    allocating = {group for group, pair in samples.items() if group not in startup and any(pair)}
    verdict = re.search(r'^Error: "Expected zero (simulation|display frame|owned presentation|scene change) allocations:',
                        result.stderr, re.MULTILINE)
    diagnostic = (result.returncode == 1 and verdict and (
        (mode == "cold" and any(group in allocating for group in allocation_errors[verdict[1]]))
        or (mode == "broadcast" and verdict[1] == "simulation" and allocating == {"simulation"})))
    if mode == "cold" and result.returncode == 0:
        # The example's flags do not gate the camera or the initial display.
        diagnostic = allocating <= {"play camera", "first reused frame"}
    if (pool != expected_pool or len(rows) != len(expected) or counts != expected
            or ((result.returncode or allocating) and not diagnostic)):
        return samples, result.returncode, (
            f"exit={result.returncode}, expected pool={expected_pool}\n{result.stdout}\n{result.stderr}")
    return samples, result.returncode, None


arms = list(modes) if args.compare_warmup else ["warm"]
fixtures = ("--persist-fixture",) if args.persist_only else (*controls, *physics)
total = args.rounds * sum(len(arms) if fixture in physics else 1 for fixture in fixtures)
print(f"{sys.platform}: {total} runs, {args.workers} parallel processes, "
      f"sha256={hashlib.sha256(executable.read_bytes()).hexdigest()}", flush=True)
failures = collections.Counter()
strict_exits = collections.Counter()
allocating_runs = collections.Counter()
summaries = collections.defaultdict(lambda: collections.defaultdict(list))
with concurrent.futures.ThreadPoolExecutor(max_workers=args.workers) as pool:
    for batch, start in enumerate(range(0, args.rounds, args.workers)):
        size = min(args.workers, args.rounds - start)
        # Rotate the first arm. Finish one batch before starting the next
        # so that the four Persist processes exercise the same input.
        offset = batch % len(arms)
        order = arms[offset:] + arms[:offset]
        for fixture in fixtures:
            for mode in (order if fixture in physics else ["warm"]):
                key = mode, fixture
                summary = summaries[key]
                for samples, status, error in pool.map(measure, [key] * size):
                    if error:
                        if not failures[key]:
                            print(f"{mode} {fixture} first failure: {error}", flush=True)
                        failures[key] += 1
                    if status:
                        strict_exits[key] += 1
                    if any(any(pair) for group, pair in samples.items() if group not in startup):
                        allocating_runs[key] += 1
                    for group, pair in samples.items():
                        summary[group].append(pair)

for (mode, fixture), summary in summaries.items():
    label = mode if fixture in physics else "no physics pool"
    print(f"{label} {fixture}: validation failures={failures[mode, fixture]}, "
          f"nonzero strict exits={strict_exits[mode, fixture]}/{args.rounds}, "
          f"runtime-allocating runs={allocating_runs[mode, fixture]}/{args.rounds}")
    for group, pairs in summary.items():
        if pairs:
            calls, sizes = zip(*pairs)
            print(f"  {group}: {sum(map(any, pairs))} allocating runs, "
                  f"{min(calls)}..{max(calls)} calls, {min(sizes)}..{max(sizes)} bytes")
print(f"{sum(failures.values())} failed validations over {total} runs")
if failures:
    sys.exit(1)
