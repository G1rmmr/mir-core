#!/usr/bin/env python3
"""Write the third-party license files of the open-source core, or check that they are current.

Two files are generated:

- THIRD_PARTY_LICENSES.md lists the normal and build dependencies of the public crates on
  every target platform, with features resolved for the public crates alone. Dev-dependencies
  are not shipped and are left out.
- crates/mir-project/src/export/THIRD-PARTY-NOTICES.txt holds the license texts of the crates
  linked into the game players (`mir-player` and `mir-web-runtime`). `mir export` writes it
  next to every exported game.

License texts are read from each crate's source directory; Cargo downloads the sources a
clean checkout lacks (or run `cargo fetch --locked` first). A crate that ships no license file
falls back to the canonical text of its license (scripts/license-texts/, the MIT template or
LICENSE-APACHE); a license without a canonical text is an error.

    python3 scripts/third-party-licenses.py          # rewrite both files
    python3 scripts/third-party-licenses.py --check  # fail if either file is out of date
"""
import collections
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
# Crates whose binaries `mir export` ships inside games.
PLAYERS = ["mir-player", "mir-web-runtime"]

root = pathlib.Path(__file__).resolve().parent.parent
output = root / "THIRD_PARTY_LICENSES.md"
notices_output = root / "crates/mir-project/src/export/THIRD-PARTY-NOTICES.txt"


def dependency_closure(packages):
    """Return {(name, version, license, source, path)} for the non-workspace crates that
    `packages` use as normal or build dependencies on any target. `path` is the vendored
    source directory relative to the repository root, or None for registry crates."""
    # `cargo tree` resolves features for the selected crates only, so features that the
    # private editor turns on do not leak into the list.
    command = ["cargo", "tree", "--locked", "--all-features", "-e", "normal,build", "--target", "all"]
    command += ["--prefix", "none", "--no-dedupe", "-f", "{p}|{l}|{r}"]
    for name in sorted(packages):
        command += ["-p", name]
    tree = subprocess.run(command, cwd=root, check=True, capture_output=True, text=True).stdout
    rows = set()
    for line in tree.splitlines():
        if not line.strip() or line.startswith("["):
            continue
        package, license, repository = line.rsplit("|", 2)
        # "{p}" prints e.g. `name v1.2.3 (proc-macro) (/abs/path) (*)`.
        name, version, *notes = package.split(" ")
        version = version.removeprefix("v")
        path = next((note[1:-1] for note in notes if note not in ("(proc-macro)", "(*)")), "")
        relative = None
        if path:
            location = pathlib.Path(path).resolve()
            try:
                relative = location.relative_to(root).as_posix()
            except ValueError:
                relative = None
            # MIR's forwarding crate contains no third-party source. The
            # upstream fontdb release stays in the closure and notices.
            if (name, relative) == ("fontdb", "compat/fontdb"):
                continue
            if relative is None or not relative.startswith("vendor/"):
                if name in PUBLIC:
                    continue
                sys.exit(f"unexpected path dependency {package}")
            source = relative + " (vendored, modified)"
        else:
            source = repository or "crates.io"
        rows.add((name, version, license or "unspecified", source, relative))
    return rows


rows = sorted(
    (name.lower(), version, license, source, name)
    for name, version, license, source, _ in dependency_closure(PUBLIC)
)

summary = collections.Counter(row[2] for row in rows)
lines = [
    "# Third-party licenses",
    "",
    "Crates used by the open-source core of MIR Engine (`mir-script`, `mir-engine`, `mir-fxc`, `mir-native-io`,",
    "`mir-editor-core`, `mir-compiler`, `mir-project`, `mir-mcp-core`, `mir-cli`, `mir-player`,",
    "`mir-server`, `mir-web-runtime`) as normal or build dependencies on any target platform.",
    "Generated from `Cargo.lock` by `scripts/third-party-licenses.py`; do not edit by hand.",
    "`deny.toml` lists the licenses the core accepts; `cargo deny check licenses` checks them",
    "over the same crates plus dev-dependencies.",
    "Binaries built from the core, including games made by `mir export`, must carry the license",
    "texts of these crates. `mir export` writes `THIRD-PARTY-NOTICES.txt` next to every game",
    "with the texts of the crates linked into `mir-player` and `mir-web-runtime`",
    "([generated copy](crates/mir-project/src/export/THIRD-PARTY-NOTICES.txt)).",
    "",
    f"{len(rows)} crates.",
    "",
    "| License | Crates |",
    "| --- | ---: |",
]
lines += [f"| {license} | {count} |" for license, count in sorted(summary.items(), key=lambda x: (-x[1], x[0]))]
lines += ["", "| Crate | Version | License | Source |", "| --- | --- | --- | --- |"]
lines += [f"| {name} | {version} | {license} | {source} |" for _, version, license, source, name in rows]
text = "\n".join(lines) + "\n"

# ---- License texts of the crates shipped inside exported games ---------------

# Verbatim license texts for crates that name a license but ship no file for it.
CANONICAL = root / "scripts/license-texts"
LICENSE_FILE = re.compile(r"^(licen[cs]e|copying|notice|unlicense)", re.IGNORECASE)
MIT_TEMPLATE = """MIT License

Copyright (c) {authors}

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
"""


def normalize(raw):
    """Unify line endings and trailing whitespace so that copies of one text compare equal."""
    text = raw.decode("utf-8", errors="replace").replace("\r\n", "\n").replace("\r", "\n")
    text = "\n".join(line.rstrip() for line in text.split("\n")).strip("\n")
    return text.replace("\t", "    ") + "\n"


def license_files(directory, declared):
    """Yield (relative name, text) for the license files at the top of a crate directory,
    in folders named like a license file, and for the declared `license-file`."""
    found = {}
    for entry in sorted(directory.iterdir()):
        if not LICENSE_FILE.match(entry.name):
            continue
        if entry.is_file():
            found[entry.name] = entry
        elif entry.is_dir():
            for inner in sorted(entry.rglob("*")):
                if inner.is_file():
                    found[inner.relative_to(directory).as_posix()] = inner
    if declared:
        path = (directory / declared).resolve()
        if path.is_file():
            try:
                name = path.relative_to(directory.resolve()).as_posix()
            except ValueError:
                name = path.name
            found.setdefault(name, path)
    for name, path in found.items():
        yield name, normalize(path.read_bytes())


def fallback_texts(name, expression, package):
    """Canonical texts for a crate that ships no license file, or [] if there are none.

    Every alternative of a top-level `A OR B` (or `A/B`) expression that has a canonical
    text is used: MIT from the template with the Cargo authors, Apache-2.0 from the root
    LICENSE-APACHE, and other licenses from the verbatim copies in scripts/license-texts/.
    Expressions with AND or parentheses need the crate's own files."""
    if re.search(r"\bAND\b|[()]", expression):
        return []
    texts = []
    for option in re.split(r"\s+OR\s+|/", expression):
        option = " ".join(option.split())
        if option == "MIT":
            authors = ", ".join(
                re.sub(r"\s*<[^>]*>", "", author).strip() for author in package["authors"]
            )
            body = MIT_TEMPLATE.format(authors=authors or f"the {name} authors")
            texts.append(("MIT template with the Cargo authors", body))
        elif option == "Apache-2.0":
            texts.append(("Apache-2.0 text from MIR's LICENSE-APACHE", apache_text))
        else:
            canonical = CANONICAL / (option.replace(" ", "-") + ".txt")
            if canonical.is_file():
                texts.append((f"canonical {option} text", normalize(canonical.read_bytes())))
    return [(f"{label}; the crate ships no license file", body) for label, body in texts]


metadata = json.loads(
    subprocess.run(
        # Not --offline: like `cargo tree` above, this downloads crate sources a clean
        # checkout lacks (cargo tree skips dev-dependencies, which metadata also needs).
        ["cargo", "metadata", "--format-version", "1", "--locked", "--all-features"],
        cwd=root,
        check=True,
        capture_output=True,
        text=True,
    ).stdout
)
by_version = collections.defaultdict(list)
for package in metadata["packages"]:
    by_version[(package["name"], package["version"])].append(package)

mit_text = normalize((root / "LICENSE-MIT").read_bytes())
apache_text = normalize((root / "LICENSE-APACHE").read_bytes())

crates = []  # (sort key, name, version, license, [(text id label, file name)])
texts = {}  # normalized text -> index
applies = collections.defaultdict(list)  # index -> ["name version (file)"]
missing = []
for name, version, license, _source, vendored in sorted(
    dependency_closure(PLAYERS), key=lambda row: (row[0].lower(), row[1])
):
    candidates = by_version.get((name, version), [])
    if vendored:
        candidates = [p for p in candidates if p["source"] is None]
    else:
        candidates = [p for p in candidates if p["source"] is not None]
    if len(candidates) != 1:
        sys.exit(f"cannot locate the source of {name} {version} in cargo metadata")
    package = candidates[0]
    directory = pathlib.Path(package["manifest_path"]).parent
    files = list(license_files(directory, package.get("license_file")))
    if name == "tracy-client-sys":
        # The bundled Tracy C++ source carries its own license below the crate root.
        bundled_license = directory / "tracy" / "LICENSE"
        files.append(("tracy/LICENSE", normalize(bundled_license.read_bytes())))
    if not files:
        files = fallback_texts(name, license, package)
        if not files:
            missing.append(f"{name} {version} ({license})")
            continue
    references = []
    for file_name, body in files:
        index = texts.setdefault(body, len(texts) + 1)
        applies[index].append(f"{name} {version} ({file_name})")
        references.append(index)
    # MPL-2.0 asks binaries to tell recipients where the source code is.
    origin = package["repository"] or f"https://crates.io/crates/{name}/{version}"
    crates.append((name, version, license, sorted(set(references)), origin if "MPL" in license else None))
if missing:
    sys.exit(
        "These crates linked into the players ship no license file and scripts/license-texts/ "
        "has no canonical text for their license; add the verbatim license text there:\n  " + "\n  ".join(missing)
    )

rule = "=" * 78
notice = [
    "THIRD-PARTY NOTICES",
    rule,
    "",
    "This game was made with MIR Engine. Its player (mir-player for desktop builds,",
    "mir-web-runtime for browser builds) is part of MIR Engine and includes the",
    "third-party software listed below.",
    "",
    "Generated by scripts/third-party-licenses.py from Cargo.lock; do not edit by hand.",
    "",
    "",
    "MIR Engine",
    rule,
    "",
    "MIR Engine is licensed under the MIT License or the Apache License, Version 2.0,",
    "at your option. Both texts and MIR Engine's NOTICE file follow.",
    "",
    "-" * 78,
    "MIR Engine: LICENSE-MIT",
    "-" * 78,
    mit_text,
    "-" * 78,
    "MIR Engine: LICENSE-APACHE",
    "-" * 78,
    apache_text,
    "-" * 78,
    "MIR Engine: NOTICE (includes modified third-party software)",
    "-" * 78,
    normalize((root / "NOTICE").read_bytes()),
    "",
    "Third-party crates",
    rule,
    "",
    f"{len(crates)} crates, sorted by name and version. Each line gives the crate, its",
    "version and its license expression; the bracketed numbers name the license texts",
    "below that the crate ships. Identical texts appear once, listing every crate and",
    "file they come from.",
    "",
]
for name, version, license, refs, origin in crates:
    notice.append(f"{name} {version} — {license} [{', '.join(str(i) for i in refs)}]")
    if origin:
        notice.append(f"    Source code: {origin}")
notice += ["", "", "License texts", rule, ""]
for body, index in sorted(texts.items(), key=lambda item: item[1]):
    notice += ["-" * 78, f"[{index}] Applies to:"]
    notice += [f"    {use}" for use in applies[index]]
    notice += ["-" * 78, body]
notice_text = "\n".join(notice).rstrip("\n") + "\n"

outputs = [(output, text, f"{len(rows)} crates"), (notices_output, notice_text, f"{len(crates)} crates")]
if "--check" in sys.argv[1:]:
    stale = False
    for path, content, count in outputs:
        current = path.read_text(encoding="utf-8") if path.exists() else ""
        name = path.relative_to(root).as_posix()
        if current != content:
            print(f"{name} is out of date; run scripts/third-party-licenses.py", file=sys.stderr)
            stale = True
        else:
            print(f"{name} covers {count} and is current.")
    if stale:
        sys.exit(1)
else:
    for path, content, count in outputs:
        path.write_text(content, encoding="utf-8", newline="\n")
        print(f"Wrote {count} to {path.relative_to(root).as_posix()}.")
