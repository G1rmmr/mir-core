#!/usr/bin/env bash
# Install a verified, versioned MIR SDK without Git or a native compiler.
set -euo pipefail
version=v0.8.6
prefix="${HOME}/.local/share/mir"
assets=""
toolchain=1
system_deps=0
while (($#)); do
  case "$1" in
    --version) version="${2:?missing version}"; shift 2;;
    --prefix) prefix="${2:?missing prefix}"; shift 2;;
    --assets-dir) assets="${2:?missing assets directory}"; shift 2;;
    --no-toolchain) toolchain=0; shift;;
    --install-system-deps) system_deps=1; shift;;
    --help|-h) echo "Usage: install.sh [--version vX.Y.Z] [--prefix DIR] [--assets-dir DIR] [--no-toolchain] [--install-system-deps]"; exit 0;;
    *) echo "Unknown option: $1" >&2; exit 2;;
  esac
done
[[ "$version" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "Invalid release version" >&2; exit 2; }
case "$(uname -s):$(uname -m)" in
  Linux:x86_64) suffix=linux-x64; host=x86_64-unknown-linux-gnu;;
  Darwin:arm64) suffix=macos-arm64; host=aarch64-apple-darwin;;
  *) echo "Unsupported platform; MIR releases support Linux x64 and macOS arm64. Use install.ps1 on Windows x64." >&2; exit 2;;
esac
if ((system_deps)); then
  [[ "$suffix" == linux-x64 && -x /usr/bin/apt-get ]] || { echo "Automatic system packages require a supported Debian/Ubuntu system." >&2; exit 2; }
  sudo apt-get update
  sudo apt-get install -y curl ca-certificates libasound2t64 libudev1 libvulkan1 libxkbcommon0 libwayland-client0
fi
if [[ -n "$assets" ]]; then assets="$(cd "$assets" && pwd -P)"; fi
mkdir -p "$prefix"
prefix="$(cd "$prefix" && pwd -P)"
target="$prefix/$version"
lock="$prefix/.install-$version.lock"
mkdir "$lock" || { echo "Another installation may be running: $lock" >&2; exit 1; }
stage=""
cleanup() {
  [[ -z "$stage" ]] || rm -rf -- "$stage"
  rmdir "$lock"
}
trap cleanup EXIT
stage="$(mktemp -d "$prefix/.install-$version.XXXXXXXX")"
base="https://github.com/G1rmmr/mir-core/releases/download/$version"
fetch() {
  if [[ -n "$assets" ]]; then cp -- "$assets/$1" "$2"
  else curl --proto '=https' --tlsv1.2 --fail --silent --show-error --location --retry 2 "$base/$1" -o "$2"
  fi
}
hash() {
  if command -v sha256sum >/dev/null; then sha256sum "$1" | awk '{print $1}'
  else shasum -a 256 "$1" | awk '{print $1}'
  fi
}
expected() {
  awk -v name="$1" '$2==name { n++; sum=$1 } END { if(n!=1 || length(sum)!=64 || sum ~ /[^0-9a-fA-F]/) exit 1; print tolower(sum) }' "$stage/SHA256SUMS"
}
verify() {
  local want got
  want="$(expected "$1")" || { echo "Missing or invalid checksum: $1" >&2; return 1; }
  got="$(hash "$2")" || return 1
  [[ "$got" == "$want" ]] || { echo "Checksum mismatch: $1" >&2; return 1; }
}
fetch SHA256SUMS "$stage/SHA256SUMS"
files=("mir-$suffix" "mir-player-$suffix" "LICENSE-MIT" "LICENSE-APACHE" "THIRD-PARTY-NOTICES.txt")
paths=(bin/mir bin/mir-player LICENSE-MIT LICENSE-APACHE THIRD-PARTY-NOTICES.txt)
if expected mir_web_runtime.js >/dev/null && expected mir_web_runtime_bg.wasm >/dev/null; then
  files+=(mir_web_runtime.js mir_web_runtime_bg.wasm)
  paths+=(web/mir_web_runtime.js web/mir_web_runtime_bg.wasm)
elif expected mir_web_runtime.js >/dev/null || expected mir_web_runtime_bg.wasm >/dev/null; then
  echo "Incomplete web player manifest" >&2; exit 1
fi
rustc_path="rustup/toolchains/1.100.1-$host/bin/rustc"
check_install() {
  local dir="$1" i
  for i in "${!files[@]}"; do verify "${files[i]}" "$dir/${paths[i]}"; done
  [[ "$("$dir/bin/mir" --version)" == "mir ${version#v}" ]]
  "$dir/bin/mir-player" --help >/dev/null || { echo "Native player cannot start; install the OS runtime libraries for this release." >&2; return 1; }
  if ((toolchain)); then
    [[ -x "$dir/$rustc_path" ]] || { echo "Existing installation has no bundled compiler; choose a new prefix for a full install." >&2; return 1; }
    "$dir/$rustc_path" --version | grep -q '^rustc 1\.100\.1 '
    local libdir
    libdir="$("$dir/$rustc_path" --print target-libdir --target wasm32-unknown-unknown)"
    [[ -d "$libdir" ]] || { echo "Bundled WASM standard library is missing" >&2; return 1; }
  fi
}
if [[ -e "$target" || -L "$target" ]]; then
  [[ -d "$target" && ! -L "$target" ]] || { echo "Installation destination is not a regular directory" >&2; exit 1; }
  check_install "$target"
  echo "Already installed: $target"
else
  mkdir -p "$stage/bin" "$stage/web"
  for i in "${!files[@]}"; do
    fetch "${files[i]}" "$stage/${paths[i]}"
    verify "${files[i]}" "$stage/${paths[i]}"
  done
  chmod 755 "$stage/bin/mir" "$stage/bin/mir-player"
  if ((toolchain)); then
    url="https://static.rust-lang.org/rustup/dist/$host/rustup-init"
    curl --proto '=https' --tlsv1.2 --fail --silent --show-error --location "$url" -o "$stage/rustup-init"
    curl --proto '=https' --tlsv1.2 --fail --silent --show-error --location "$url.sha256" -o "$stage/rustup-init.sha256"
    want="$(awk 'NR==1 {print $1}' "$stage/rustup-init.sha256")"
    [[ "$want" =~ ^[0-9a-fA-F]{64}$ && "$(hash "$stage/rustup-init")" == "$want" ]] || { echo "Rustup checksum mismatch" >&2; exit 1; }
    chmod 700 "$stage/rustup-init"
    (export CARGO_HOME="$stage/cargo" RUSTUP_HOME="$stage/rustup"
      "$stage/rustup-init" -y --no-modify-path --profile minimal --default-host "$host" --default-toolchain 1.100.1
      "$CARGO_HOME/bin/rustup" set auto-self-update disable
      "$CARGO_HOME/bin/rustup" target add wasm32-unknown-unknown --toolchain 1.100.1
    )
    rm -f "$stage/rustup-init" "$stage/rustup-init.sha256"
  fi
  check_install "$stage"
  mv "$stage" "$target"
  stage=""
  echo "Installed: $target"
fi
printf 'Run: %q --version\n' "$target/bin/mir"
printf 'For this shell: export PATH=%q:"$PATH"\n' "$target/bin"
