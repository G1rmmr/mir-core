"""Stage Cargo dependency artifacts on a disposable, successful platform runner."""

from pathlib import Path
import os
import shutil

GIB = 1024 ** 3


def stage(profile, cache):
    # Move within target, never copy the full test tree. Cargo needs the build
    # script outputs and fingerprints alongside the libraries for a cache hit.
    # Cargo 1.100.1 groups fingerprint, objects and build scripts by package.
    dest = cache / "build"
    dest.mkdir(parents=True)
    for item in (profile / "build").iterdir():
        if item.is_dir() and not item.is_symlink() and not item.name.startswith("mir-"):
            item.rename(dest / item.name)
    return sum(p.stat().st_size for p in cache.rglob("*") if p.is_file())


if __name__ == "__main__":
    cache = Path("target/ci-dependencies")
    size = stage(Path("target/debug"), cache)
    print(f"Native dependency cache: {size / GIB:.2f} GiB")
    free = shutil.disk_usage(cache).free
    print(f"Free before archiving: {free / GIB:.2f} GiB")
    if size <= 5 * GIB and free >= 3 * GIB:
        with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
            print("ready=true", file=output)
    else:
        print("Skipping upload due to cache size or low disk space.")
