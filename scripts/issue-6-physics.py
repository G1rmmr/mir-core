"""Compare release physics executables using identical many-body input traces.

Build from two copies of the same reviewed source. In the serial copy remove
only the native rapier2d "parallel" feature, resolve the lockfile there, and
retain zero-alloc and enhanced-determinism. Record each feature tree using:

    cargo tree --locked -p mir-engine -e features -i rapier2d
    cargo build --locked --release -p mir-engine --example runtime_allocations

Use isolated CARGO_TARGET_DIRs. Pass the binaries and their respective tree
receipts. The native executor has a Rayon pool even in the serial Rapier build.
This is why changing MIR_PHYSICS_THREADS alone is not the serial control.
"""
import argparse
import hashlib
import os
import pathlib
import platform
import re
import statistics
import subprocess
import sys


FIXTURES = ("--large-island-fixture", "--large-island-contacts-fixture")
HASH = "[0-9a-f]{64}"
METRICS = re.compile(
    r"^(scene load|deployment preparation|scene transition ticks|simulation|"
    r"first reused frame|remaining reused frames): (\d+) samples, (\d+) calls, "
    r"(\d+) requested bytes$", re.MULTILINE
)
TIMING = re.compile(
    r"^tick timings: (\d+) ticks, p50 ([\d.]+) ms, p95 ([\d.]+) ms, "
    r"p99 ([\d.]+) ms, max ([\d.]+) ms$", re.MULTILINE
)
CONTACT = re.compile(r"first(?: wall contact)? at tick (\d+)")


def identity(output):
    result = {}
    for label in ("game id", "input hash", "initial state hash", "state hash"):
        values = re.findall(rf"^{label}: ({HASH})$", output, re.MULTILINE)
        if len(values) != 1:
            raise ValueError(f"Expected exactly one {label}")
        result[label] = values[0]
    return result


def feature_receipt(path, parallel):
    tree = path.read_text(encoding="utf-8")
    if 'rapier2d feature "enhanced-determinism"' not in tree:
        raise ValueError(f"{path.name} lacks Rapier enhanced-determinism")
    has_parallel = 'rapier2d feature "parallel"' in tree
    if has_parallel != parallel:
        raise ValueError(f"{path.name} Rapier parallel feature={has_parallel}, expected {parallel}")


def invoke(binary, fixture, workers, timeout, *options):
    env = dict(os.environ, MIR_PHYSICS_THREADS=str(workers), MIR_PHYSICS_WORKER_WARMUP="1")
    result = subprocess.run(
        [str(binary), fixture, *options], env=env, capture_output=True,
        encoding="utf-8", errors="replace", timeout=timeout
    )
    expected = f"MIR physics pool threads={workers} warmed={workers} epa={workers}"
    pools = [line for line in result.stderr.splitlines() if line.startswith("MIR physics pool")]
    if result.returncode or pools != [expected]:
        raise ValueError(
            f"{binary.name} {fixture} exit={result.returncode}, expected {expected}\n"
            f"{result.stdout}\n{result.stderr}"
        )
    return result.stdout


def measurement(output):
    samples = METRICS.findall(output)
    counters = {name: tuple(map(int, (count, calls, size)))
                for name, count, calls, size in samples}
    timing = TIMING.findall(output)
    if len(samples) != 6 or len(counters) != 6 or len(timing) != 1:
        raise ValueError(f"Missing or duplicate measurement rows\n{output}")
    for phase in ("simulation", "scene transition ticks", "remaining reused frames"):
        if counters[phase][1:] != (0, 0):
            raise ValueError(f"Measured allocations in {phase}: {counters[phase]}")
    tick_count, *durations = timing[0]
    if int(tick_count) != counters["simulation"][0]:
        raise ValueError("Timing and simulation sample counts differ")
    return counters, tuple(map(float, durations))


def diagnostic_trace(binary, fixture, workers, timeout):
    # No allocation or latency conclusions are drawn from these diagnostic runs.
    output = invoke(binary, fixture, workers, timeout, "--hash-trace")
    ids = identity(output)
    ticks = re.findall(rf"^state hash at tick (\d+): ({HASH})$", output, re.MULTILINE)
    if [int(tick) for tick, _ in ticks] != list(range(1, 601)):
        raise ValueError(f"Incomplete diagnostic trace for {fixture}")
    states = [ids["initial state hash"], *(value for _, value in ticks)]
    if states[-1] != ids["state hash"]:
        raise ValueError(f"End-of-tick trace does not match final hash for {fixture}")
    return ids, states


def executable(path):
    path = path.resolve()
    if sys.platform == "win32" and path.suffix.lower() != ".exe":
        path = path.with_suffix(".exe")
    if not path.is_file():
        raise ValueError(f"Executable not found: {path}")
    return path


def fingerprint(path):
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--parallel-exe", type=pathlib.Path, required=True)
    parser.add_argument("--parallel-features", type=pathlib.Path, required=True)
    parser.add_argument("--serial-exe", type=pathlib.Path)
    parser.add_argument("--serial-features", type=pathlib.Path)
    parser.add_argument("--parallel-only", action="store_true",
                        help="Partial evidence only, omit the true serial control")
    parser.add_argument("--rounds", type=int, default=5)
    parser.add_argument("--timeout", type=int, default=180)
    parser.add_argument("--timing-fixture", action="append", default=[],
                        help="Also measure this built-in fixture with parallel 4 threads")
    args = parser.parse_args()
    if args.rounds < 1 or args.timeout < 1:
        parser.error("rounds and timeout must be positive")
    if args.parallel_only:
        if args.serial_exe or args.serial_features:
            parser.error("Do not supply serial controls with --parallel-only")
    elif not (args.serial_exe and args.serial_features):
        parser.error("Supply both serial controls or explicitly use --parallel-only")

    parallel = executable(args.parallel_exe)
    feature_receipt(args.parallel_features, True)
    arms = [(f"parallel-{workers}", parallel, workers) for workers in (1, 2, 4)]
    if not args.parallel_only:
        serial = executable(args.serial_exe)
        feature_receipt(args.serial_features, False)
        if serial == parallel or fingerprint(serial) == fingerprint(parallel):
            raise ValueError("Serial and parallel binaries must be distinct")
        arms.insert(0, ("serial", serial, 1))
        print(f"serial sha256={fingerprint(serial)}", flush=True)
    print(f"{platform.system()} {platform.machine()}, parallel sha256={fingerprint(parallel)}",
          flush=True)
    mismatch = False
    for fixture in FIXTURES:
        reference = None
        reference_states = None
        reference_contact = None
        for label, binary, workers in arms:
            ids, states = diagnostic_trace(binary, fixture, workers, args.timeout)
            if reference is None:
                reference, reference_states = ids, states
            elif ids != reference or states != reference_states:
                first = next((i for i, (a, b) in enumerate(zip(states, reference_states))
                              if a != b), None)
                print(f"{fixture} {label}: DIVERGENCE at tick {first}; "
                      f"expected={reference}, actual={ids}", flush=True)
                if first is not None:
                    print(f"  reference={reference_states[first]} actual={states[first]}", flush=True)
                mismatch = True
            durations, loads, prep = [], [], []
            contacts = []
            for attempt in range(args.rounds):
                out = invoke(binary, fixture, workers, args.timeout, "--print-hash",
                             "--tick-timings", "--require-zero-simulation", "--require-zero-display")
                found = identity(out)
                if found != ids:
                    print(f"{fixture} {label} run {attempt + 1}: DIVERGENCE {found}", flush=True)
                    mismatch = True
                counters, timing = measurement(out)
                if counters["simulation"][0] != 600 or counters["remaining reused frames"][0] != 599:
                    raise ValueError(f"{fixture} incomplete simulation/display")
                hits = CONTACT.findall(out)
                if len(hits) != 1 or not 1 < int(hits[0]) <= 600:
                    raise ValueError(f"{fixture} lacks valid first-contact evidence")
                contacts.append(int(hits[0]))
                durations.append(timing)
                loads.append(counters["scene load"][2])
                prep.append(counters["deployment preparation"][2])
                print(f"{fixture} {label} run {attempt + 1}: {found['state hash']} "
                      f"contact={hits[0]} p95={timing[1]:.4f} ms allocation=0", flush=True)
            if len(set(contacts)) != 1:
                raise ValueError(f"{fixture} {label} inconsistent first contact ticks: {contacts}")
            first = contacts[0]
            if reference_contact is None:
                reference_contact = first
            elif first != reference_contact:
                print(f"{fixture} {label}: first contact {first}, expected {reference_contact}",
                      flush=True)
                mismatch = True
            print(f"{fixture} {label}: initial={ids['initial state hash']}, "
                  f"before contact={states[first - 1]}, contact={states[first]}, "
                  f"after contact={states[min(first + 1, 600)]}, final={ids['state hash']}; "
                  f"median p50/p95/p99/max={tuple(map(statistics.median, zip(*durations)))} ms, "
                  f"load bytes={loads}, preparation bytes={prep}", flush=True)
    for fixture in args.timing_fixture:
        durations = []
        for _ in range(args.rounds):
            out = invoke(parallel, fixture, 4, args.timeout, "--tick-timings",
                         "--require-zero-simulation", "--require-zero-display")
            counters, timing = measurement(out)
            durations.append(timing)
            print(f"{fixture}: {counters}, timings={timing} ms", flush=True)
        print(f"{fixture}: median p50/p95/p99/max="
              f"{tuple(map(statistics.median, zip(*durations)))} ms", flush=True)
    status = "FAIL" if mismatch else "PARTIAL" if args.parallel_only else "PASS"
    print(f"{status}: many-body determinism", flush=True)
    return int(mismatch)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (ValueError, OSError, subprocess.TimeoutExpired) as error:
        sys.exit(f"FAIL: {error}")
