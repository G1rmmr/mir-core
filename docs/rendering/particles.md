# Fixed-tick 2D particle emitters

A sprite's `emitter` may specify a `system` to use a dedicated particle pool.
Without it, the original looping sprite and dash-trail behavior is unchanged.

```json
{
  "particles": 16,
  "speed": 2.0,
  "lifetime": 0.5,
  "system": {
    "capacity": 256,
    "rate": 120,
    "bursts": [{"tick": 1, "count": 64}],
    "shape": {"shape": "disk", "radius": 0.4},
    "gravity": [0.0, -9.8],
    "size_curve": [
      {"age": 0.0, "value": 0.1},
      {"age": 0.5, "value": 0.2},
      {"age": 1.0, "value": 0.0}
    ],
    "color_curve": [
      {"age": 0.0, "value": [1.0, 1.0, 1.0, 1.0]},
      {"age": 1.0, "value": [1.0, 0.5, 0.0, 0.0]}
    ]
  }
}
```

This is the JSON value of the emitter field, alongside the sprite's other
components. The legacy `particles` field remains part of the compatible
format, but the modern pool uses `system.capacity`.

- Births per second are counted with integer arithmetic at the 60 Hz game
  clock. Bursts are one-shot, in increasing local game-tick order. A paused
  clock halts births and aging. A restart clears the pool.
- `shape` supports `point`, `disk` with a positive radius, and `rectangle`
  with positive `half_extents`. Initial directions vary deterministically
  with the emitter's UUID and birth serial.
- Position follows local-space ballistic motion
  `p = origin + velocity * age_seconds + 0.5 * gravity * age_seconds²`.
  Consequently live particles follow the emitter's transform; they are not
  world-space detached trails.
- Size and color interpolate between lifetime keys; values multiply the
  source sprite's size and RGBA. Particles are unlit quads using the source
  texture, texture region, mirroring, blend and layer. They do not run the
  source custom material or participate in picking, physics, or scripts.
- The scene reserves at most 4096 modern particle slots across emitters.
  Capacity overflow drops new births; the slots of expired particles can be
  reused. Authored UI controls, dash trails, spawnable prefabs and additive
  scene nodes do not support this modern pool.
- The simulation pools are allocated when a world is created. The
  presentation and GPU draw-list storage are prepared for the configured
  capacity, and transient rows never appear in the authored scene JSON.
  Checkpoint replay hashes include birth identities and the local pool clock.
- Packages with particle pools reuse preloaded render bundles when the draw
  list matches. Changing draw ranges are recorded directly into the render
  pass, so a temporarily stable particle count cannot allocate a new bundle.

## Verify and measure

```sh
cargo test --locked -p mir-engine --features render particle
cargo run --locked -p mir-engine --example runtime_allocations --features render -- \
  --particle-fixture --require-zero-simulation --require-zero-display --render --require-zero-render
```

The allocation fixture reserves 1024 slots, overflows a first burst, and
continues emission long enough to expire and reuse slots. It reports
simulation and presentation allocations, draw calls, quads and the timed
offscreen rendering path separately. `--require-zero-render` checks recording,
submission and GPU fence wait for the 330 frames following 30 warmup frames.
