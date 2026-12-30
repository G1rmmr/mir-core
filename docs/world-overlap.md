# World overlap reference input (v1)

Run `python scripts/check-world-overlap.py` with Python 3.10+. This is an analysis fixture, not a replacement for a scene or a runtime capacity calculation.

Region map keys and entity map keys are stable IDs in separate namespaces.
Each region lists its entity dependencies in refs and direct feature requirements in features.
Only one authored guard exists. Its persistent lifetime spans every sampled tick.
Region references never create another instance. A later spawn needs a distinct instance ID,
its producer and its lifetime. Do not deduplicate different spawns by prefab.

Positions are integer world units, XY, with no scaling or rotation.
Local = world minus origin. Each axis includes zero and excludes size.
The owner is the unique region containing the world position at the tick boundary.
Visible selects drawing, physics selects local simulation and remote selects off-screen
execution. Residency includes both sides of a transition until the old region retires.
Execution belongs to the owner once per tick, even when two regions reference the guard.

| Tick | World X | Owner | Local X | Execution | Resident regions | Unique entities |
| --- | ---: | --- | ---: | --- | ---: | ---: |
| 9 | 100 | forest | 0 | remote | 2 | 1 |
| 10 | 99 | harbour | 99 | local | 2 | 1 |
| 11 | 98 | harbour | 98 | local | 1 | 1 |

Compute peak entities from the union of resident references at each tick.
Compute startup features independently across all regions and dependencies.
The forest requires bloom even at ticks 9 and 11. The guard requires physics.
Neither the number of visible regions nor the sum of references gives the reservation.
This example excludes allocator overhead, temporary staging buffers and spawn pools.

## Regression check

Run `python scripts/test-world-overlap.py` from the repository root.
The fixture SHA-256 after UTF-8 and LF normalization is
`50d89b10ddb506f8748200e546be30d76546d778a7f2013832d5a5850c32aac3`.
The four tests cover the canonical result, region ordering, invalid transition
samples and a changed feature list paired with a matching but incorrect expectation.

On 2026-12-30, the local changes over `e09dde39ec7a261822bdac1ea058b45a5b392edb`
passed all four tests. The reference checker reported one entity, two regions
and the features `bloom` and `physics`. This verifies the example only.
