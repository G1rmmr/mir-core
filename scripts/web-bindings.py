#!/usr/bin/env python3
"""Keep the committed TypeScript declarations of the web runtime in step with its Rust exports.

    python3 scripts/web-bindings.py <mir_web_runtime.d.ts from wasm-bindgen> [--check]

The browser shell (apps/mir-web-runtime/web/src) is type-checked against
apps/mir-web-runtime/web/types/wasm/mir_web_runtime.d.ts. That file is the wasm-bindgen
output with the raw wasm exports of `InitOutput` removed: their names carry crate hashes
that differ between toolchains, build profiles and platforms. The shell never uses them.

Without --check the file is rewritten; with it, the command fails if the file is stale.
"""
import pathlib
import re
import sys

root = pathlib.Path(__file__).resolve().parent.parent
target = root / "apps/mir-web-runtime/web/types/wasm/mir_web_runtime.d.ts"
RAW_EXPORTS = re.compile(r"(export interface InitOutput \{\n)(?:    readonly [^\n]*\n)*(\})")


def main(argv):
    check = "--check" in argv
    paths = [a for a in argv if a != "--check"]
    if len(paths) != 1:
        sys.exit(__doc__)
    generated = pathlib.Path(paths[0]).read_text(encoding="utf-8")
    normalized, count = RAW_EXPORTS.subn(r"\1\2", generated)
    if count != 1:
        sys.exit("wasm-bindgen output has no InitOutput interface; update scripts/web-bindings.py")
    if check:
        current = target.read_text(encoding="utf-8") if target.exists() else ""
        if current != normalized:
            sys.exit(f"{target.relative_to(root)} is stale: rerun scripts/web-bindings.py and commit it")
        print(f"{target.relative_to(root)} matches the Rust exports.")
        return 0
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(normalized, encoding="utf-8", newline="\n")
    print(f"Wrote {target.relative_to(root)}.")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
