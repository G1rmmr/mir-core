"""Build a trial native MIR SDK for this host (Linux requires binutils strip).

Only the packaged copies are stripped. Cargo's original binaries retain their
symbols for profiling and diagnostics. Does not publish release assets.
"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[1]
TARGETS = {
    "aarch64-apple-darwin": "macos-arm64",
    "x86_64-unknown-linux-gnu": "linux-x64",
    "x86_64-pc-windows-msvc": "windows-x64",
    "x86_64-pc-windows-gnu": "windows-x64",
}
PROFILES = (("base", "audio"), ("effects", "audio,post-fx"))


def descriptor(path, target, version, identity, capabilities):
    data = path.read_bytes()
    marker = f"MIR_PLAYER_PROFILE_V1({version},{target},audio,zero-alloc,{identity})"
    if marker not in capabilities.splitlines() or marker.encode() not in data:
        raise ValueError(f"{path.name}: missing SDK capability {marker}")
    if "MIR_PLAYER_WITHOUT_NATIVE_AUDIO_1" in capabilities:
        raise ValueError(f"{path.name}: missing native audio")
    if ("MIR_PLAYER_WITHOUT_POST_FILTERS_1" in capabilities) != (identity == "base"):
        raise ValueError(f"{path.name}: inconsistent post-processing capabilities")
    return dict(id=identity, file=path.name, audio=True, zero_alloc=True,
                post_fx=identity == "effects", size=len(data),
                sha256=hashlib.sha256(data).hexdigest())


def retained_sources(path):
    # Count only verbatim WGSL. Driver binaries and shared Rust code are not attributed.
    data = path.read_bytes()
    engine = ROOT / "crates/mir-engine/src"
    shaders = (engine / "water.wgsl", engine / "render/distance_shadow.wgsl")
    result = {}
    for shader in shaders:
        source = shader.read_bytes()
        result[shader.name] = len(source) * data.count(source)
    return result


def package_binary(binary, path, target):
    shutil.copy2(binary, path)
    if target == "linux-x64":
        # ThinLTO can emit more local symbols for the smaller profile. Compare
        # the actual ELF payloads with the same packaging policy for both.
        subprocess.run(["strip", "--strip-unneeded", path], check=True, timeout=60)


def build(output, offline=False):
    if output.exists():
        raise FileExistsError(f"Use a new SDK directory: {output}")
    cargo = ["cargo"] + (["--offline"] if offline else [])
    metadata = json.loads(subprocess.check_output(
        cargo + ["metadata", "--locked", "--no-deps", "--format-version=1"], cwd=ROOT))
    version, = [p["version"] for p in metadata["packages"] if p["name"] == "mir-player"]
    host = subprocess.check_output(["rustc", "-vV"], text=True, cwd=ROOT)
    triple, = [line.split()[1] for line in host.splitlines() if line.startswith("host: ")]
    target = TARGETS[triple]
    suffix = ".exe" if target == "windows-x64" else ""
    players, shaders = [], {}
    output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output.parent) as tmp:
        folder = Path(tmp) / "player-templates"
        folder.mkdir()
        for identity, features in PROFILES:
            # Use cargo's reported executable, even with a custom build target or target dir.
            command = cargo + ["build", "--locked", "--release", "-p", "mir-player",
                               "--no-default-features", "--features", features,
                               "--message-format=json-render-diagnostics"]
            result = subprocess.check_output(command, cwd=ROOT, text=True)
            messages = map(json.loads, result.splitlines())
            binary, = [m["executable"] for m in messages
                       if m.get("executable") and m["target"]["name"] == "mir-player"]
            prefix = "mir-player-base" if identity == "base" else "mir-player"
            path = folder / f"{prefix}-{target}{suffix}"
            package_binary(binary, path, target)
            capabilities = subprocess.check_output([path, "--capabilities"], text=True, timeout=30)
            players.append(descriptor(path, target, version, identity, capabilities))
            shaders[identity] = retained_sources(path)
        manifest = dict(schema=1, target=target, sdk_version=version, players=players)
        (folder / f"player-profiles-{target}.json").write_text(
            json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
        os.rename(folder, output)
    return dict(manifest=manifest, saved_bytes=players[1]["size"] - players[0]["size"],
                retained_wgsl_bytes=shaders)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="new player-templates directory")
    parser.add_argument("--offline", action="store_true")
    args = parser.parse_args()
    print(json.dumps(build(args.output.resolve(), args.offline), indent=2))
