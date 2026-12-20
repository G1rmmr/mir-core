#!/usr/bin/env bash
# Test the installer using the current native build and a private temporary prefix.
set -euo pipefail
cd "$(dirname "$0")/.."
mode="${1:---no-toolchain}"
bin="${2:-target/debug}"
case "$(uname -s):$(uname -m)" in
 Linux:x86_64) suffix=linux-x64; platform=linux;;
 Darwin:arm64) suffix=macos-arm64; platform=macos;;
 *) exit 2;;
esac
version="v$("$bin/mir" --version | awk '{print $2}')"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
assets="$work/assets"
mkdir "$assets"
cp "$bin/mir" "$assets/mir-$suffix"
cp "$bin/mir-player" "$assets/mir-player-$suffix"
# Local full-debug ELF binaries can exceed the export template limit. Test the
# same executable code in a stripped private copy, as in a release distribution.
if [[ "$platform" == linux ]] && [[ $(wc -c < "$assets/mir-player-$suffix") -gt 268435456 ]]; then
  strip --strip-debug "$assets/mir-$suffix" "$assets/mir-player-$suffix"
fi
cp LICENSE-MIT LICENSE-APACHE crates/mir-project/src/export/THIRD-PARTY-NOTICES.txt "$assets/"
if [[ -n "${MIR_WEB_RUNTIME_DIR:-}" ]]; then
  cp "$MIR_WEB_RUNTIME_DIR/mir_web_runtime.js" "$MIR_WEB_RUNTIME_DIR/mir_web_runtime_bg.wasm" "$assets/"
fi
(cd "$assets"; if command -v sha256sum >/dev/null; then sha256sum * > SHA256SUMS; else shasum -a 256 * > SHA256SUMS; fi)
args=(--version "$version" --assets-dir "$assets" --prefix "$work/prefix")
if [[ "$mode" == --no-toolchain ]]; then args+=(--no-toolchain); fi
bash scripts/install.sh "${args[@]}"
bash scripts/install.sh "${args[@]}"
mir="$work/prefix/$version/bin/mir"
"$mir" new "$work/game" --template empty
"$mir" build "$work/game" -o "$work/game.json"
"$mir" run "$work/game.json" --headless --ticks 120
"$mir" export "$work/game" --target "$platform" -o "$work/export"
if [[ -n "${MIR_WEB_RUNTIME_DIR:-}" ]]; then
  "$mir" export "$work/game" --target web -o "$work/site"
  test -s "$work/site/wasm/mir_web_runtime_bg.wasm"
fi
if [[ "$mode" == --full ]]; then
  unset MIR_SCRIPT_RUSTC
  cp -R examples/twin-orbit "$work/scripts"
  "$mir" build "$work/scripts" -o "$work/scripted.json"
  "$mir" run "$work/scripted.json" --headless --ticks 120
fi
printf 'corruption' >> "$assets/mir-$suffix"
if bash scripts/install.sh --version "$version" --assets-dir "$assets" --prefix "$work/rejected" --no-toolchain; then
  echo "Corrupt asset was accepted" >&2; exit 1
fi
[[ ! -e "$work/rejected/$version" ]]
echo "Installer smoke passed"
