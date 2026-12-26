#!/usr/bin/env python3
"""Fail when a crate of this workspace reaches outside the open-source core, or when the
open-source license reaches the wrong crates.

Every workspace crate must be one of the public crates below and carry the open-source
license. No crate may depend on the private editor crates (mir-local, mir-gpui,
mir-desktop), use a path dependency outside this repository, or embed a file outside it:
the editor repository holds this repository as its core/ folder, and a public build must
not read the folder around it.
"""
import json
import pathlib
import re
import subprocess
import sys

PUBLIC = {
    "mir-script",
    "mir-engine",
    "mir-fxc",
    "mir-native-io",
    "mir-editor-core",
    "mir-compiler",
    "mir-project",
    "mir-mcp-core",
    "mir-cli",
    "mir-player",
    "mir-server",
    "mir-web-runtime",
}
PRIVATE = {"mir-local", "mir-gpui", "mir-desktop"}
LICENSE = "MIT OR Apache-2.0"
INCLUDE = re.compile(r'include_(?:bytes|str)!\s*\(\s*"([^"]+)"')

root = pathlib.Path(__file__).resolve().parent.parent
metadata = json.loads(
    subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--no-deps", "--locked", "--offline"],
        cwd=root,
        check=True,
        capture_output=True,
        text=True,
    ).stdout
)
packages = {p["name"]: p for p in metadata["packages"]}
errors = []

unknown = set(packages) - PUBLIC
if unknown:
    errors.append(f"add new workspace crates to PUBLIC or move them out of the core: {sorted(unknown)}")
for name in sorted(PUBLIC - set(packages)):
    errors.append(f"public crate {name} is missing from the workspace")

for name in sorted(PUBLIC & set(packages)):
    package = packages[name]
    if package.get("license") != LICENSE:
        errors.append(f"{name} must declare license = {LICENSE!r} (license.workspace = true)")
    for dependency in package["dependencies"]:
        if dependency["name"] in PRIVATE:
            kind = dependency["kind"] or "normal"
            errors.append(f"{name} has a {kind} dependency on private crate {dependency['name']}")
        elif dependency.get("path"):
            target = pathlib.Path(dependency["path"]).resolve()
            if target != root and root not in target.parents:
                errors.append(f"{name} depends on {dependency['name']} outside the repository")
    crate_dir = pathlib.Path(package["manifest_path"]).parent
    for source in crate_dir.rglob("*.rs"):
        text = source.read_text(encoding="utf-8")
        for match in INCLUDE.finditer(text):
            target = (source.parent / match.group(1)).resolve()
            try:
                target.relative_to(root)
            except ValueError:
                errors.append(f"{source.relative_to(root)} embeds {match.group(1)} outside the repository")

if errors:
    print("Public boundary check failed:", file=sys.stderr)
    for error in errors:
        print(f"  - {error}", file=sys.stderr)
    sys.exit(1)
print(f"Public boundary holds for {len(PUBLIC)} crates.")
