"""Stage Cargo dependency artifacts on a disposable, successful platform runner."""

from pathlib import Path
import os
import shutil

GIB = 1024 ** 3


def stage(profile, cache):
    # Move within target, never copy the full test tree. Cargo needs the build
    # script outputs and fingerprints alongside the libraries for a cache hit.
    for name in ("build", ".fingerprint", "deps"):
        dest = cache / name
        dest.mkdir(parents=True)
        for item in (profile / name).iterdir():
            if item.is_symlink() or item.name.startswith(("mir-", "mir_", "libmir_")):
                continue
            if name == "deps" and item.suffix not in {".rlib", ".rmeta", ".so", ".dylib", ".dll", ".lib"}:
                continue
            item.rename(dest / item.name)
    return sum(p.stat().st_size for p in cache.rglob("*") if p.is_file())


if __name__ == "__main__":
    cache = Path("target/ci-dependencies")
    size = stage(Path("target/debug"), cache)
    print(f"Native dependency cache: {size / GIB:.2f} GiB")
    if size <= 2 * GIB and shutil.disk_usage(cache).free >= 3 * GIB:
        with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
            print("ready=true", file=output)
    else:
        print("Skipping upload due to cache size or low disk space.")
