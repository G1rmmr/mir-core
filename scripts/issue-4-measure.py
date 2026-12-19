import collections
import concurrent.futures
import pathlib
import re
import subprocess
import sys


# Run against a release build without mutating engine sources.
if len(sys.argv) != 1:
    raise SystemExit("usage: python3 scripts/issue-4-measure.py")

executable = pathlib.Path("target/release/examples/runtime_allocations").resolve()
if sys.platform == "win32":
    executable = executable.with_suffix(".exe")
fixtures = ("--persist-fixture", "--persist-components-fixture",
            "--persist-restart-fixture", "--prefab-spawn-fixture",
            "--joint-fixture", "--large-island-fixture")
metrics = re.compile(
    r"^(scene load|deployment preparation|scene transition ticks|simulation|first reused frame|remaining reused frames): "
    r"\d+ samples, (\d+) calls, (\d+) requested bytes", re.MULTILINE)


def measure(fixture):
    flags = ["--require-zero-simulation", "--require-zero-display"]
    if fixture not in {"--prefab-spawn-fixture", "--large-island-fixture"}:
        flags.append("--require-zero-transitions")
    result = subprocess.run(
        [executable, fixture, *flags],
        capture_output=True, text=True, timeout=90)
    return fixture, result


summaries = collections.defaultdict(collections.Counter)
failures = collections.Counter()
with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
    for fixture, result in pool.map(measure, fixtures * 40):
        if result.returncode:
            if not failures[fixture]:
                print(f"{fixture} first failing sample:\n{result.stdout}\n{result.stderr}", flush=True)
            failures[fixture] += 1
        for group, calls, size in metrics.findall(result.stdout):
            summaries[fixture, group][int(calls), int(size)] += 1
print(f"{sum(failures.values())} failures over {len(fixtures) * 40} runs")
for fixture in fixtures:
    print(f"{fixture}: failures={failures[fixture]}")
    for (name, group), samples in sorted(summaries.items()):
        if fixture == name:
            print(f"  {group} (calls, bytes): {dict(sorted(samples.items()))}")
if failures:
    sys.exit(1)
