#!/usr/bin/env bash
# Shared required allocation checks for native platform CI.
set -euo pipefail

case "${1:-}" in
  simulation)
    for fixture in --rapier-fixture --rapier-ccd-fixture --gameplay-fixture --logic-fixture --user-events-fixture; do
      cargo run --locked -p mir-engine --example runtime_allocations -- "$fixture" --require-zero-simulation
    done
    for fixture in --physics-v2-fixture --collider-shapes-fixture --collider-strip-fixture --collider-two-strips-fixture --collider-four-strips-fixture --collider-bridge-strips-fixture --prefab-spawn-fixture --prefab-spawn-mixed-fixture --node-clone-fixture --large-island-fixture --large-island-contacts-fixture; do
      cargo run --locked -p mir-engine --example runtime_allocations -- "$fixture" --require-zero-simulation --require-zero-display
    done
    cargo run --locked -p mir-engine --example runtime_allocations -- --tile-contact-fixture --require-zero-simulation --require-zero-display
    cargo run --locked -p mir-engine --example runtime_allocations -- --particle-fixture --require-zero-simulation --require-zero-display
    ;;
  transitions)
    for fixture in --rapier-restart-fixture --persist-restart-fixture --persist-components-fixture --room-restart-fixture --scene-flow-fixture --persist-fixture --physics-v2-restart-fixture --collider-scale-fixture; do
      cargo run --locked -p mir-engine --example runtime_allocations -- "$fixture" --require-zero-simulation --require-zero-display --require-zero-transitions
    done
    ;;
  input)
    cargo run --locked -p mir-engine --example input_allocations
    ;;
  islands)
    cargo tree --locked -p mir-engine -e features -i rapier2d > "$RUNNER_TEMP/physics-features.txt"
    python scripts/issue-6-physics.py --parallel-only --parallel-exe target/debug/examples/runtime_allocations --parallel-features "$RUNNER_TEMP/physics-features.txt" --rounds 1
    ;;
  warmup)
    python scripts/issue-4-measure.py --exe target/debug/examples/runtime_allocations --rounds 12 --workers 4 --compare-warmup
    ;;
  windows-persist)
    python scripts/issue-4-measure.py --exe target/debug/examples/runtime_allocations --rounds 400 --workers 4 --persist-only
    ;;
  *)
    echo "Usage: $0 {simulation|transitions|input|islands|warmup|windows-persist}" >&2
    exit 2
    ;;
esac
