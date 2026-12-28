"""Assemble MIR release subjects and check the sealed set before publication."""

import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import sys


# Keep artifact directories separate until the name and producer both match.
BUILD = {
    "windows": ("mir-windows-x64.exe", "mir-player-windows-x64.exe"),
    "linux": ("mir-linux-x64", "mir-player-linux-x64"),
    "macos": ("mir-macos-arm64", "mir-player-macos-arm64"),
    "web": ("mir_web_runtime.js", "mir_web_runtime_bg.wasm"),
}
SOURCE = (
    "crates/mir-project/src/export/THIRD-PARTY-NOTICES.txt",
    "scripts/install.sh", "scripts/install.ps1", "LICENSE-MIT", "LICENSE-APACHE",
)
MANIFEST = "release-manifest.json"
SUMS = "SHA256SUMS"


def digest(path):
    if path.is_symlink() or not path.is_file() or not path.stat().st_size:
        raise ValueError(f"missing, empty or invalid asset: {path.name}")
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def exact(directory, expected):
    if directory.is_symlink() or not directory.is_dir():
        raise ValueError(f"missing or invalid directory: {directory.name}")
    actual = {p.name for p in directory.iterdir()}
    if actual != set(expected):
        raise ValueError(f"unexpected or missing entries: {sorted(actual ^ set(expected))}")


def assets():
    pairs = [(name, target) for target, names in BUILD.items() for name in names]
    pairs.extend((Path(source).name, "source") for source in SOURCE)
    if len({name for name, _ in pairs} | {MANIFEST, SUMS}) != len(pairs) + 2:
        raise ValueError("duplicate release asset name")
    return sorted(pairs)


def metadata(dist, env):
    tag, tag_object = env["TAG"], env["TAG_OBJECT"]
    commit, run = env["RELEASE_COMMIT"], env["GITHUB_SHA"]
    if not re.fullmatch(r"v[0-9]+\.[0-9]+\.[0-9]+(?:[-+][0-9A-Za-z.+-]+)?", tag):
        raise ValueError("invalid release tag")
    for value in (tag_object, commit, run):
        if not re.fullmatch("[0-9a-f]{40}", value):
            raise ValueError("invalid source identity")
    if env["GITHUB_EVENT_NAME"] == "push":
        if env["GITHUB_REF"] != f"refs/tags/{tag}" or run != commit:
            raise ValueError("tag push must build the signed commit")
    elif env["GITHUB_EVENT_NAME"] != "workflow_dispatch" or env["GITHUB_REF"] != "refs/heads/main" or env.get("RECOVER") != "true":
        raise ValueError("only recovery on main may publish a manual build")

    files = [{"name": name, "target": target, "sha256": digest(dist / name)}
             for name, target in assets()]
    record = {
        "version": 1, "repository": env["GITHUB_REPOSITORY"], "tag": tag,
        "tag_object": tag_object, "build_commit": commit, "workflow_sha": run,
        "workflow_ref": env["GITHUB_REF"], "files": files,
    }
    manifest = (json.dumps(record, indent=2, sort_keys=True) + "\n").encode()
    sums = "".join(f"{f['sha256']}  {f['name']}\n" for f in files)
    sums += f"{hashlib.sha256(manifest).hexdigest()}  {MANIFEST}\n"
    return manifest, sums.encode()


def prepare(root, env):
    incoming, dist = root / "incoming", root / "dist"
    exact(incoming, ["mir-" + key for key in BUILD])
    assets()  # Check collisions before copying.
    dist.mkdir()
    for target, names in BUILD.items():
        folder = incoming / ("mir-" + target)
        exact(folder, names)
        for name in names:
            src = folder / name
            if src.is_symlink() or not src.is_file():
                raise ValueError(f"invalid build output: {name}")
            shutil.copyfile(src, dist / name)
    for source in SOURCE:
        shutil.copyfile(root / source, dist / Path(source).name, follow_symlinks=False)
    manifest, sums = metadata(dist, env)
    (dist / MANIFEST).write_bytes(manifest)
    (dist / SUMS).write_bytes(sums)
    return digest(dist / SUMS)


def verify(root, env):
    dist = root / "dist"
    exact(dist, [name for name, _ in assets()] + [SUMS, MANIFEST])
    manifest, sums = metadata(dist, env)
    if digest(dist / SUMS) != env["ATTESTED_SUMS"] or (dist / SUMS).read_bytes() != sums:
        raise ValueError("release assets differ from attested checksums")
    if digest(dist / MANIFEST) != hashlib.sha256(manifest).hexdigest():
        raise ValueError("manifest does not match the release gate")


if __name__ == "__main__":
    if sys.argv[1:] == ["prepare"]:
        print(prepare(Path.cwd(), os.environ))
    elif sys.argv[1:] == ["verify"]:
        verify(Path.cwd(), os.environ)
    else:
        sys.exit("usage: release_manifest.py prepare|verify")
