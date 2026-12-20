#!/usr/bin/env python3
"""Check the resolved dependencies of each public runtime, independently of tooling.

Cargo selects features and target-specific dependencies for each tree. Workspace-wide
metadata supplies package identities, not the active edges, since it unifies features.
"""
import argparse
import collections
import json
import pathlib
import re
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
NATIVE = ("x86_64-pc-windows-msvc", "x86_64-unknown-linux-gnu", "aarch64-apple-darwin")
WASM = "wasm32-unknown-unknown"
BASE = ((), ("--no-default-features",), ("--all-features",))
RUNTIMES = ("mir-engine", "mir-player", "mir-server", "mir-web-runtime")
FORBIDDEN = {
    "mir-editor-core", "mir-project", "mir-compiler", "mir-mcp-core", "mir-cli",
    "mir-local", "mir-gpui", "mir-desktop",
}
BRANCH = re.compile(r"^((?:\|   |    )*)(?:\|-- |`-- )(.*)$")
GROUP = re.compile(r"^((?:\|   |    )*)\[build-dependencies\]$")
PACKAGE = re.compile(r"^(\S+) v(\S+)(?: \((.*)\))?$")


class BoundaryError(Exception):
    """Failed to resolve a tree, read its identity, or validate its boundary."""


def matrix():
    def profiles(features):
        return BASE + tuple(("--no-default-features", "--features", feature) for feature in features)

    for target in NATIVE:
        for flags in profiles(("render", "native-audio", "render-allocation-audit")):
            yield "mir-engine", target, flags
        for flags in profiles(("audio", "post-fx", "allocation-audit")):
            yield "mir-player", target, flags
        yield "mir-server", target, ()
    for flags in BASE:
        yield "mir-engine", WASM, flags
    yield "mir-web-runtime", WASM, ()
    for root in RUNTIMES:
        yield root, "all", ("--all-features",)


def cargo(directory, args, offline):
    command = ["cargo", *args, "--locked"]
    if offline:
        command.append("--offline")
    try:
        run = subprocess.run(command, cwd=directory, check=True, capture_output=True, text=True)
    except subprocess.CalledProcessError as error:
        raise BoundaryError(f"Cargo resolution failed: {' '.join(command)}\n{error.stderr.strip()}") from error
    except OSError as error:
        raise BoundaryError(f"Could not execute Cargo: {error}") from error
    return run.stdout


class Identities:
    """Map Cargo's package display to locked package IDs, including renamed dependencies."""

    def __init__(self, metadata):
        self.packages = collections.defaultdict(list)
        self.roots = collections.defaultdict(list)
        workspace = set(metadata["workspace_members"])
        for package in metadata["packages"]:
            self.packages[(package["name"], package["version"])].append(package)
            if package["id"] in workspace:
                self.roots[package["name"]].append(package["id"])

    def root(self, name):
        roots = self.roots[name]
        if len(roots) != 1:
            raise BoundaryError(f"Expected one workspace root {name}, found {len(roots)}")
        return roots[0]

    def resolve(self, display):
        # Cargo prints markers after the package's display, independent of its source.
        display = display.removesuffix(" (*)").removesuffix(" (proc-macro)")
        match = PACKAGE.fullmatch(display)
        if match is None:
            raise BoundaryError(f"Unrecognized Cargo package display: {display!r}")
        name, version, location = match.groups()
        candidates = self.packages[(name, version)]
        if len(candidates) > 1:
            def matches(package):
                if package["source"] is None:
                    return location is not None and pathlib.Path(location) == pathlib.Path(package["manifest_path"]).parent
                source = package["source"]
                if source.startswith("git+") and location:
                    # Cargo tree abbreviates the locked Git commit after the final '#'.
                    return source.removeprefix("git+").startswith(location)
                if location is None:
                    return source == "registry+https://github.com/rust-lang/crates.io-index"
                return False
            candidates = [candidate for candidate in candidates if matches(candidate)]
        if len(candidates) != 1:
            raise BoundaryError(f"Cannot identify a unique locked package for {display!r}")
        package = candidates[0]
        return package["name"], package["id"]


def inspect_tree(tree, identities, root):
    """Follow each branch of Cargo tree, retaining normal/build edge labels.

    Cargo's default deduplication expands each resolved subtree once per feature/target
    context. Its marked repeat nodes still appear and are checked. A forbidden package
    beneath an expanded subtree is reported via that expansion's path.
    """
    path = []
    edge_kinds = []
    outgoing = []
    violations = []
    expected = identities.root(root)
    for line in tree.splitlines():
        if not line.strip():
            continue
        group = GROUP.fullmatch(line)
        if group:
            parent = len(group[1]) // 4
            if parent >= len(path) or outgoing[parent] != "normal":
                raise BoundaryError(f"Unexpected Cargo dependency group: {line!r}")
            del path[parent + 1:]
            del edge_kinds[parent + 1:]
            del outgoing[parent + 1:]
            outgoing[parent] = "build"
            continue
        branch = BRANCH.fullmatch(line)
        if branch:
            depth = len(branch[1]) // 4 + 1
            display = branch[2]
            if depth > len(path):
                raise BoundaryError(f"Missing parent in Cargo dependency tree: {line!r}")
        elif not path:
            depth, display = 0, line
        else:
            raise BoundaryError(f"Unexpected Cargo dependency tree line: {line!r}")
        name, identity = identities.resolve(display)
        if depth == 0 and identity != expected:
            raise BoundaryError(f"Unexpected workspace root {identity}; expected {expected}")
        del path[depth:]
        del edge_kinds[depth:]
        del outgoing[depth:]
        kind = outgoing[depth - 1] if depth else None
        path.append(identity)
        edge_kinds.append(kind)
        outgoing.append("normal")
        if depth and (name in FORBIDDEN or name == "gpui" or name.startswith("gpui-") or name.startswith("gpui_")):
            violations.append(path[0] + "".join(
                f" --{edge}--> {package}" for edge, package in zip(edge_kinds[1:], path[1:])
            ))
    if not path:
        raise BoundaryError(f"Missing root tree for {root}")
    return violations


def check(directory, configurations, *, offline=False):
    metadata_text = cargo(directory, ["metadata", "--format-version", "1", "--all-features"], offline)
    identities = Identities(json.loads(metadata_text))
    errors = []
    for root, target, flags in configurations:
        context = f"{root} target={target} features={' '.join(flags) or 'default'}"
        try:
            identities.root(root)
            tree = cargo(directory, [
                "tree", "-p", root, "--target", target, "-e", "normal,build",
                "--charset", "ascii", "--color", "never", "--format", "{p}", *flags,
            ], offline)
            errors.extend(f"{context}: forbidden dependency: {chain}" for chain in inspect_tree(tree, identities, root))
        except BoundaryError as error:
            errors.append(f"{context}: {error}")
    return errors


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--offline", action="store_true", help="Use cached dependencies only.")
    args = parser.parse_args()
    configurations = list(matrix())
    try:
        errors = check(ROOT, configurations, offline=args.offline)
    except (BoundaryError, ValueError, KeyError) as error:
        print(f"Runtime boundary resolution failed: {error}", file=sys.stderr)
        return 1
    if errors:
        print("Runtime boundary check failed:", file=sys.stderr)
        for error in dict.fromkeys(errors):
            print(f"  - {error}", file=sys.stderr)
        return 1
    print(f"Runtime boundary holds for {len(configurations)} locked target/profile trees.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
