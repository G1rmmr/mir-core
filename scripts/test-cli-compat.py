#!/usr/bin/env python3
"""Compare the v0.8.8 SDK and development CLI command surfaces.

Run with --sdk PATH_TO_INSTALLED_MIR --dev PATH_TO_BUILT_MIR. Use trusted,
verified binaries. Sibling inventory describes those directories only.
"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import time
import uuid


COMMON = {
    "new", "check", "ide", "physics", "build", "dev", "run", "replay",
    "migrate-checkpoint", "export", "mcp",
}
DEV_ONLY = {"test", "inspect"}


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def migration_checks(run, cwd, report):
    fixture = Path(__file__).resolve().parents[1] / "crates/mir-compiler/tests/fixtures/identity-baseline"
    for name in ("game.json", "legacy-checkpoint.json"):
        shutil.copyfile(fixture / name, cwd / ("fixture-" + name))
    canonical = json.loads((cwd / "fixture-game.json").read_bytes())
    canonical["flow"]["positions"].clear()
    del canonical["settings"]["editor_grid_2d"]
    for graph in canonical["scene"]["logic_graphs"]:
        for node in graph["nodes"]:
            node["position"] = [0, 0]
    (cwd / "canonical.json").write_text(json.dumps(canonical), encoding="utf-8")
    args = ("migrate-checkpoint", "fixture-game.json", "canonical.json",
            "fixture-legacy-checkpoint.json", "-o", "migrated.json")
    if run(*args).strip() != "Verified migrated checkpoint copy: migrated.json":
        raise ValueError("missing verified checkpoint output")
    output = cwd / "migrated.json"
    envelope = json.loads(output.read_bytes())
    payload = json.loads(envelope["payload"])
    if (hashlib.sha256(envelope["payload"].encode()).hexdigest() != envelope["sha256"]
            or payload["generation"] != 1 or payload["trace"]["runs"][0]["repeat"] != 3):
        raise ValueError("invalid migrated checkpoint")
    digest = sha256(output)
    run(*args, code=1)
    if (sha256(output) != digest or sha256(cwd / args[3]) != sha256(fixture / "legacy-checkpoint.json")):
        raise ValueError("migration overwrote an existing checkpoint")
    report["checkpoint_sha256"] = digest


def inspect_fixture(binary, cwd, report):
    # Check the CLI mailbox protocol without claiming a live player connection.
    folder = cwd / "mailbox"
    folder.mkdir()
    session = str(uuid.uuid4())
    (folder / "live").write_text(session, encoding="utf-8")
    args = ["inspect", "mailbox", "--revision", "7"]
    with subprocess.Popen([binary, *args], cwd=cwd, stdin=subprocess.DEVNULL,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE) as process:
        try:
            deadline = time.monotonic() + 10
            while process.poll() is None and time.monotonic() < deadline:
                request = next(folder.glob("request-*"), None)
                if request:
                    if json.loads(request.read_bytes()) != {
                        "version": 1, "session": session, "action": "inspect", "revision": 7,
                    }:
                        raise ValueError("unexpected inspect request")
                    reply = {"session": session, "revision": 7}
                    staged = folder / "temporary"
                    staged.write_text(json.dumps(reply), encoding="utf-8")
                    staged.rename(folder / request.name.replace("request-", "reply-"))
                    break
                time.sleep(0.01)
            else:
                raise ValueError("no inspect request")
            stdout, stderr = process.communicate(timeout=10)
            if process.returncode or stderr or json.loads(stdout) != reply or list(folder.glob("reply-*")):
                raise ValueError(f"invalid inspect response: {stdout!r}, {stderr!r}")
            report["checks"].append({"argv": args, "exit": 0, "fixture": "mailbox"})
        finally:
            if process.poll() is None:
                process.kill()


def project_checks(binary, cwd, report, shared, player, development):
    def run(*args, code=0, request="", diagnostic=None):
        result = subprocess.run(
            [binary, *args], input=request, capture_output=True, text=True,
            encoding="utf-8", timeout=60, cwd=cwd,
        )
        if (result.returncode != code or (code and not result.stderr.startswith("mir:"))
                or (diagnostic is not None and diagnostic not in result.stderr)):
            raise ValueError(f"{args}: expected {code}, got {result.returncode}: {result.stderr[:300]}")
        report["checks"].append({"argv": args, "exit": code})
        return result.stdout

    run("new", "game", "--name", "PhaseOne", "--template", "starter-2d")
    manifest = cwd / "game/mir.project.toml"
    original = sha256(manifest)
    run("new", "game", "--name", "Overwrite", code=1)
    if sha256(manifest) != original:
        raise ValueError("new replaced an existing manifest")
    # Independent new projects have different UUIDs. Compare both tools on an
    # identical copy of the first untouched project, never on a reused cache.
    if shared.exists():
        (cwd / "game").rename(cwd / "independent")
        shutil.copytree(shared, cwd / "game")
    else:
        shutil.copytree(cwd / "game", shared)
    check = json.loads(run("check", "game", "--json"))
    if (check.get("ok") is not True or check.get("project") != "PhaseOne"
            or check["schema_version"] != 1 or check["diagnostics"] != []):
        raise ValueError(f"unexpected check output: {check}")
    failed = json.loads(run("check", "absent", "--json", code=1))
    if (failed["ok"] is not False or failed["schema_version"] != 1 or failed["project"] is not None
            or failed["diagnostics"][0]["code"] != "project_open" or (cwd / "absent").exists()):
        raise ValueError("invalid missing project diagnostic")
    run("ide", "game")
    if not json.loads((cwd / "game/rust-project.json").read_bytes())["crates"]:
        raise ValueError("empty IDE metadata")
    if run("physics", "game", "--show-gravity").strip() != "0,-9.8":
        raise ValueError("unexpected starter gravity")
    build = json.loads(run("build", "game", "-o", "game.json", "--report", "--json"))
    if build.get("ok") is not True or not (cwd / "game.json").is_file():
        raise ValueError("missing build report or game.json")
    if (build["target"] != "portable" or build["first_scene"] not in build["scene_builds"]
            or not re.fullmatch("[0-9a-f]{64}", build["project_sha256"])):
        raise ValueError("invalid portable build report")
    failure = json.loads(run("build", "absent", "-o", "bad.json", "--report", "--json", code=1))
    if failure.get("ok") is not False or not failure.get("error") or (cwd / "bad.json").exists():
        raise ValueError("invalid failed-build report or unexpected output file")

    recording = [{"move_x": 1, "move_y": 0, "jump": False, "ticks": 3}]
    (cwd / "inputs.json").write_text(json.dumps(recording), encoding="utf-8")
    report["inputs_sha256"] = sha256(cwd / "inputs.json")
    report["replay"] = {}
    for policy, ticks in (("stop", 3), ("neutral", 12), ("loop", 12)):
        flags = ["--ticks", "12", "--input-end", policy]
        source = run("replay", "game", "inputs.json", *flags)
        package = run("replay", "game.json", "inputs.json", *flags)
        diff = json.loads(run("replay", "diff", "game", "game.json", "inputs.json", *flags, "--json"))
        headless = run("run", "game.json", "--headless", "--inputs", "inputs.json", *flags)
        match = re.fullmatch(rf"{ticks} ticks: state ([0-9a-f]{{64}})\n", source)
        if (not match or package != source or not headless.endswith(source)
                or diff["different"] is not False or diff["completed_ticks"] != ticks
                or diff["input_end"] != policy or diff["first_hash_difference"] is not None
                or diff["final_hashes"]["before"] != match[1] or diff["final_hashes"]["after"] != match[1]):
            raise ValueError(f"replay mismatch for {policy}: {source!r}, {package!r}, {headless!r}, {diff!r}")
        report["replay"][policy] = {"ticks": ticks, "hash": match[1]}

    messages = [
        {"id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18",
         "capabilities": {}, "clientInfo": {"name": "compat", "version": "1"}}},
        {"method": "notifications/initialized"},
        {"id": 2, "method": "tools/list", "params": {}},
    ]
    request = "".join(json.dumps({"jsonrpc": "2.0", **m}) + "\n" for m in messages)
    replies = [json.loads(line) for line in run("mcp", "game", request=request).splitlines()]
    tools = [tool["name"] for reply in replies if reply.get("id") == 2 for tool in reply["result"]["tools"]]
    if len(tools) != 25 or len(set(tools)) != 25:
        raise ValueError(f"expected 25 distinct MCP tools, got {tools}")
    report["mcp_tools"] = sorted(tools)
    migration_checks(run, cwd, report)
    if player.is_file() and os.name == "nt":
        run("export", "game", "--target", "windows", "-o", "out", "--template", str(player))
        executable = cwd / "out/MIR-PhaseOne.exe"
        notices = cwd / "out/THIRD-PARTY-NOTICES.txt"
        if executable.stat().st_size <= player.stat().st_size or not notices.stat().st_size:
            raise ValueError("incomplete Windows export")
        report["export"] = {"exe": sha256(executable), "notices": sha256(notices)}
    else:
        report["export"] = {"unverified": "requires the Windows SDK player"}
    run("export", "game", "--target", "windows", "-o", "bad-out",
        "--template", "missing-template", code=1)
    if (cwd / "bad-out").exists():
        raise ValueError("failed export created output")
    run("physics", "game", "v2", "--gravity", "1,-8")
    saved = sha256(manifest)
    run("physics", "game", "v2", "--gravity", "9999,0", code=1)
    if sha256(manifest) != saved or run("physics", "game", "--show-gravity").strip() != "1,-8":
        raise ValueError("gravity update failed or rejected value was persisted")

    # MCP EOF races the initial publication. Use a real, short-lived fixture
    # and check the player handoff without MCP before testing EOF separately.
    fixture = cwd / ("player.cmd" if os.name == "nt" else "player.sh")
    fixture.write_text(
        '@echo off\nif not exist "%~1" exit /b 2\n'
        'if not "%~2"=="--dev-session" exit /b 3\n'
        'if not exist "%~3" exit /b 4\nexit /b 0\n' if os.name == "nt" else
        '#!/bin/sh\ntest -s "$1" && test "$2" = --dev-session && test -d "$3"\n',
        encoding="ascii",
    )
    fixture.chmod(0o700)
    native = ("dev", "game", "--player", str(fixture))
    run(*native, diagnostic="generation 1")
    run(*native, "--mcp", diagnostic="mir dev: watching")
    run("dev", "game", "--web", "--trace", "bad-trace.json", code=1,
        diagnostic="--web cannot use" if development else "Unknown option --web")
    if (cwd / "bad-trace.json").exists():
        raise ValueError("invalid dev options created a trace")
    if development:
        run(*native, "--trace", "trace.json", diagnostic="generation 1")
        json.loads((cwd / "trace.json").read_bytes())
        trace = sha256(cwd / "trace.json")
        run(*native, "--trace", "trace.json", code=1, diagnostic="Create new trace")
        if sha256(cwd / "trace.json") != trace:
            raise ValueError("trace overwritten")
        run("dev", "game", "--web", "--runtime", ".", "--mcp", diagnostic="http://127.0.0.1:")
        scenario = {"inputs": "inputs.json", "checks": [{"tick": 3, "entities": 2}]}
        (cwd / "scenario.json").write_text(json.dumps(scenario), encoding="utf-8")
        if run("test", "game.json", "scenario.json").strip() != "headless: passed 3 ticks":
            raise ValueError("scenario did not complete")
        run("inspect", "absent-session", code=1, diagnostic="No live connection")
        inspect_fixture(binary, cwd, report)
    else:
        run(*native, "--trace", "trace.json", code=1, diagnostic="Unknown option --trace")
        if (cwd / "trace.json").exists():
            raise ValueError("SDK created a development trace")


def probe(binary, development, cwd, shared, player):
    binary = binary.resolve(strict=True)
    report = {"sha256": sha256(binary), "checks": [], "siblings": {}}
    for name in ("mir-player", "mir-server", "mir-mcp"):
        path = binary.with_name(name + (".exe" if os.name == "nt" else ""))
        report["siblings"][name] = path.is_file() and os.access(path, os.X_OK)

    def call(args, code, expected_error=""):
        result = subprocess.run(
            [binary, *args], stdin=subprocess.DEVNULL, capture_output=True,
            text=True, encoding="utf-8", timeout=15, cwd=cwd,
        )
        if (result.returncode != code or result.stderr != expected_error
                or (code and result.stdout)):
            raise ValueError(
                f"{args}: expected exit {code}, stderr={expected_error[:160]!r}, "
                f"got {result.returncode}, stdout={result.stdout[:160]!r}, "
                f"stderr={result.stderr[:160]!r}"
            )
        report["checks"].append({"argv": args, "exit": result.returncode})
        return result.stdout

    # Both builds currently identify as 0.8.8. Check capabilities separately.
    version = call(["--version"], 0)
    if version != "mir 0.8.8\n":
        raise ValueError(f"unexpected version {version!r}")
    report["version"] = version.strip()
    usage = call(["--help"], 0)
    rows = re.findall(r"^  mir ([a-z][a-z-]*)( .*)?$", usage, re.MULTILINE)
    commands = {name for name, _ in rows}
    expected = COMMON | DEV_ONLY if development else COMMON
    if commands != expected or ("  mir replay diff " not in usage):
        raise ValueError(f"expected {sorted(expected)} including replay diff, got {rows}")
    report["commands"] = sorted(commands)
    dev_options = {word for name, tail in rows if name == "dev"
                   for word in re.findall(r"--[a-z-]+", tail)}
    for flag in ("--web", "--trace", "--inspect", "--control", "--save-project"):
        if (flag in dev_options) != development:
            raise ValueError(f"unexpected dev flags for {flag}: {sorted(dev_options)}")
    report["dev_options"] = sorted(dev_options)

    # Only top-level help succeeds. Subcommands reject --help with global usage.
    for name in sorted(COMMON | DEV_ONLY | {"replay diff"}):
        for flag in ("--help", "--invalid-option"):
            diagnostic = (f"Unknown command {name}" if name in DEV_ONLY and not development
                          else f"Unknown option {flag}")
            call([*name.split(), flag], 1, f"mir: {diagnostic}\n\n{usage}")
    if any(cwd.iterdir()):
        raise ValueError("read-only probes created files")
    project_checks(binary, cwd, report, shared, player, development)
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--sdk", type=Path, required=True)
    parser.add_argument("--dev", type=Path, required=True)
    args = parser.parse_args()
    reports = {}
    player = args.sdk.resolve().with_name("mir-player.exe")
    with tempfile.TemporaryDirectory() as tmp:
        for label, binary in vars(args).items():
            cwd = Path(tmp) / label
            cwd.mkdir()
            try:
                reports[label] = probe(binary, label == "dev", cwd, Path(tmp) / "shared", player)
            except (ValueError, KeyError, IndexError, TypeError, OSError, subprocess.TimeoutExpired) as exc:
                reports[label] = {"error": str(exc)}
    if all("mcp_tools" in result for result in reports.values()):
        differences = [key for key in ("mcp_tools", "inputs_sha256", "replay", "checkpoint_sha256")
                       if reports["sdk"][key] != reports["dev"][key]]
        if reports["sdk"]["export"].get("exe") != reports["dev"]["export"].get("exe"):
            differences.append("exported executable")
        if differences:
            reports["dev"]["error"] = f"SDK/development mismatch: {differences}"
    print(json.dumps(reports, indent=2))
    return int(any("error" in report for report in reports.values()))


if __name__ == "__main__":
    raise SystemExit(main())
