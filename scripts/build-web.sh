#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
output="${1:-target/mir-web-player}"
bindgen_version="0.2.129"
if ! command -v wasm-bindgen >/dev/null ||
   [[ "$(wasm-bindgen --version)" != "wasm-bindgen $bindgen_version" ]]; then
  printf 'Install the matching CLI with cargo install --locked wasm-bindgen-cli --version %s\n' "$bindgen_version" >&2
  exit 1
fi
cargo build --locked --release -p mir-web-runtime --target wasm32-unknown-unknown
wasm-bindgen --target web --no-typescript --out-dir "$output" \
  "${CARGO_TARGET_DIR:-target}/wasm32-unknown-unknown/release/mir_web_runtime.wasm"
