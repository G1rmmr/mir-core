# Top-Down Shooter

A small arena that shows prefabs at edit time and at runtime, with scripts on spawned
instances.

- **Rock** is a placed-only prefab (`max_instances` 0). The arena holds three linked
  instances; changing the prefab changes all three, and each instance keeps its own position.
- **Bullet** is a spawnable prefab (`max_instances` 8): a moving body with a spark child and
  `scripts/bullet.rs`. The ship's script (`scripts/ship.rs`) fires one while jump is held, at
  most every 8 ticks. Each bullet removes itself after 45 ticks, when a contact with any
  body (a rock or an enemy) starts or ends (`on_collision`), or when it comes within reach of
  an enemy, which it sends a `Hit` user event first. A ninth
  shot waits for a free slot.
- **Enemy** is a spawnable prefab (`max_instances` 6): a moving body with an `Enemy { hp }`
  component and `scripts/enemy.rs`. The `Waves` entity (`scripts/waves.rs`) sends one from
  the right edge every 30 ticks. In `on_start` each enemy picks its drift with
  `random_range`, whose stream is seeded from its entity ID. `on_event` takes a hit point
  per `Hit`, counting down in a state slot so that two hits in one tick both count, and the
  last one adds to the `score` game variable and removes the enemy.
- Every spawned script adds to `starts` in `on_start` and to `stops` in `on_stop`, which runs
  when the instance is despawned. A slot freed by a despawn is reused with fresh script
  state.

Move with the arrow keys or WASD; hold Space to fire. `replay.json` is a recorded input
trace for `mir run --inputs replay.json`.
