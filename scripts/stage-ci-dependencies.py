"""Bounded Cargo 1.100 dependency staging on disposable hosted platform runners."""

import os
from pathlib import Path
import shutil
import sys

GIB = 1024 ** 3
MAX_BYTES = 5 * GIB
MIN_FREE = 3 * GIB
TARGET = Path("target")
PROFILE = TARGET / "debug"
CACHE = TARGET / "ci-dependencies"


def size(path):
    return sum(p.stat().st_size for p in path.rglob("*") if p.is_file())


def discard(cache):
    # This directory is owned by this job; do not follow symlinks or delete target.
    if cache.is_symlink():
        cache.unlink()
    elif cache.exists():
        shutil.rmtree(cache)


def discard_optional(cache):
    # Hosted runners are disposable. A rejected cache is never moved into the
    # build profile, even if its staging directory cannot be removed.
    try:
        discard(cache)
    except OSError as error:
        print(f"::warning::Cannot remove unused native dependency cache staging: {error}")


def restore(profile, cache, hit):
    try:
        if (hit and not cache.is_symlink() and (cache / "build").is_dir()
                and not (cache / "build").is_symlink()
                and not profile.exists() and size(cache) <= MAX_BYTES
                and shutil.disk_usage(cache).free >= MIN_FREE):
            cache.rename(profile)
            print("Native dependency cache hit")
            return
        print("Native dependency cache miss or unusable; building from source")
    except OSError as error:
        print(f"::warning::Cache restore unavailable: {error}")
    discard_optional(cache)


def stage(profile, cache):
    if not (profile / "build").is_dir() or shutil.disk_usage(profile).free < MIN_FREE:
        print("Skipping cache: missing build directory or low free space")
        return
    discard(cache)
    try:
        # Cargo 1.100 groups fingerprints and objects by build package. Never
        # copy the whole profile or stage MIR workspace crates/executables.
        dest = cache / "build"
        dest.mkdir(parents=True)
        for item in (profile / "build").iterdir():
            if item.is_dir() and not item.is_symlink() and not item.name.startswith("mir-"):
                item.rename(dest / item.name)
        total = size(cache)
        free = shutil.disk_usage(cache).free
        print(f"Native dependency cache: {total / GIB:.2f} GiB")
        print(f"Free before archiving: {free / GIB:.2f} GiB")
        if total <= MAX_BYTES and free >= MIN_FREE:
            with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
                print("ready=true", file=output)
            return
        print("Skipping upload due to cache size or low disk space.")
    except Exception:
        discard(cache)
        raise
    discard(cache)


if __name__ == "__main__":
    if os.environ.get("GITHUB_ACTIONS") != "true" or TARGET.is_symlink():
        raise SystemExit("Only hosted CI may stage dependencies in its own target directory")
    mode = sys.argv[1]
    if mode == "stage":
        stage(PROFILE, CACHE)
    elif mode == "restore":
        restore(PROFILE, CACHE, os.environ.get("CACHE_HIT") == "true")
    elif mode == "cleanup":
        discard_optional(CACHE)
    else:
        raise SystemExit(f"Unknown mode: {mode}")
