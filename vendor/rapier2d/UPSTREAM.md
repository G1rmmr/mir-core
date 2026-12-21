# Rapier 2D

MIR vendors the crates.io release `rapier2d` 0.36.1 under Apache-2.0. The archive SHA-256 is `b73d84c8e78f4fbd46fb5c800bbdb15cad6ef2bd517de6a4d31fe60edd838f8d`.

MIR changes the broad-phase, narrow-phase, body integration, solver and CCD workspaces to reuse storage between steps. The native player and the editor still run Rapier's SIMD and parallel solver. The pipeline executes deferred BVH maintenance at the same join point without scheduling a detached job per tick.

MIR also keeps the narrow phase's deferred sensor transitions in a reusable buffer. The serial and parallel paths write one optional start/stop bit per candidate and emit in candidate order. The existing list supplies the edge IDs. This avoids building two temporary vectors and allocating even when no collider requested an event.

The parallel narrow phase records contact begin/end transitions through a `std::sync::Mutex` that `NarrowPhase` keeps between steps. Upstream creates the lock in every step; on pthread targets such as macOS a `std::sync::Mutex` allocates its OS lock on first use, so each step where a contact began or ended allocated 64 bytes. `prepare_cuboid_workspace` takes the lock once so the OS lock exists before the first tick.

`PhysicsWorld::prepare_cuboid_workspace` reserves storage from the scene's cuboid and candidate-pair counts. A zero-length step initializes collision state without advancing the simulation. Dense scenes and colliders or constraints added after preparation can grow the buffers.

`PhysicsWorld::snapshot` copies the world's simulation state into a `PhysicsWorldSnapshot`, and `PhysicsWorld::restore` copies it back into the existing buffers: arenas, the island manager and persistent islands, the broad phase and its BVH, the contact graph and its pairs, the body, collider, joint and soft-body sets, and the CCD solver. Free lists, generations, handles and iteration order come back as they were, so a restored world steps exactly like the world the snapshot was taken from. Each type gets a hand-written `restore_from` (`src/data/restore.rs` holds the shared helpers) because the derived `Clone::clone_from` replaces the value. Contact pairs the snapshot lacks go to the narrow phase's retired-pair pool, and pairs it adds come from that pool. The retired-pair pool retains up to the larger of 2,048 pairs and the highest contact-pair reservation made for that world. A smaller subsequent reservation does not discard warmed buffers. When `add_pair` constructs a fresh pair it reserves room to retire the live pairs up to this limit. Separation, disabling a collider and restoring a snapshot can then return the reserved manifold buffers to the pool. Contacts beyond the prepared count may allocate on first use. Pairs beyond the retention limit can allocate again on a later run. Restoring also resets the pipeline's joint-selection and staged-joint caches (`PhysicsPipeline::restart`); the post-solve CCD flag comes from the snapshot. `mir-engine` takes a snapshot after preparing a Rapier prop scene and restores it when the deployed scene is entered again or restarted.

A disabled collider (an opened door) is treated as removed. Its contact pairs retire into the narrow phase's retired-pair pool (`Graph::remove_node_retiring`) instead of being dropped, so the pairs a step or a `restore` takes later keep their manifold buffers; upstream drops them, and a restore then refilled the pool with clones whose buffers were empty. Its broad-phase adjacency list goes back to its invalidated slot after it is emptied, and `Coarena::ensure_element_exist` resets a stale slot with `clone_from`, so the list keeps its capacity for a restore or for the collider's re-insertion. `restore` and `add_pair` keep the pool's buffer sized for the pooled and the live pairs together (up to the pool limit), so a step that disables a collider and retires all of its pairs does not grow it; `reserve_cuboid_workspace` makes the same reservation, but at load time there are no live pairs yet.

Island bookkeeping keeps removed islands with their buffers. The island manager and the persistent islands each keep a pool of freed islands, filled at preparation with one island per body (room for 4 bodies and 8 contacts), that merges, splits, sleeping chunks and `restore` take from and give back to. The sleep decision, wake-up, and the local and global splits use workspace lists reserved for every body, a merge or an emptied island keeps its link buffers, the modified-body list alternates with a spare list during the step, and the removed-collider list is handed back after the step. An island that grows past its pooled room, or past the room an earlier step gave it, grows its buffer once and keeps it.

`PhysicsWorld::prepare_workspace` takes a `PrepareCounts` with counts for contact pairs, sensor intersection pairs, impulse joints, colliders inserted disabled that may be enabled during play (each adds one candidate pair), and the bodies and contact links one island may hold. `prepare_cuboid_workspace(pairs)` is `prepare_workspace` with only the contact pairs set, which keeps the pooled islands at 4 bodies and 8 contacts. The island maps of the island manager and of the persistent islands, the island manager's pool (one island per body plus the awake island) and the BVH's leaf map are also reserved for every inserted body and collider, so a body or collider that enters the world after loading (an enabled spawn row) or an island split off for sleeping does not grow them. `mir-engine`'s physics v2 world prepares with islands as large as all its bodies, so islands merging into one never grow either.

`PrepareCounts::joints` reserves selection, editing, wake-up, island split and merge, coloring, worker and constraint buffers for MIR's impulse joints. MIR uses one joint per dynamic owner and one solver group with at most three rows per joint. Additional per-body solver iterations, multibody joints and adding joints during play are outside this reservation. Active selection filters its own reusable index vector. The wide solver sorts by row signature and ascending joint index in place, preserving the original order within a signature. Restore copies the joint graph and impulses and invalidates the selection and assembly caches.

Persistent islands share joint-link buffers of power-of-two capacity. With `J` prepared joints, at most `floor(J / (floor(C / 2) + 1))` islands need capacity `C`. One additional buffer at each size covers a merge or split while its source still owns the old buffer. The pool holds 92,379 joint slots for 4,096 joints, independent of spare islands and disabled body slots. Snapshots keep live links in order. Restore returns the old buffers to the pool before rebuilding the saved partition.

MIR represents a fixed distance by equal positive limits on the coupled linear axes. That row corrects both extension and compression, using the first coupled axis when the anchors coincide. A rope with zero minimum retains its unilateral limit. The physics pipeline also passes the impulse joint set to both CCD sweeps so disabled contacts cannot clamp a fast body against its joint partner. Standalone CCD calls that receive no joint set retain their original API.

CCD records a sensor crossing only when either collider requests `ActiveEvents::COLLISION_EVENTS`. This avoids allocating a temporary hit list for unreported crossings. Sensor hits never shorten the sweep. The `--joint-fixture` probe crosses a thin sensor on its first tick and stops at an identical solid obstacle on its second.

`reserve_cuboid_workspace` also reserves the narrow phase's force-event flag list (`force_event_flagged`) for twice the contact pairs. Upstream starts it empty, and every collider the user moves or changes (a teleported kinematic body, a dynamic body a script moves) pushes each of its contact pairs there until the next graph maintenance, so the first such change of a collider with contacts allocated during play. `restore` copies the list with `clone_from`, which keeps the reservation.

`KinematicCharacterController::move_shape_with` is `move_shape` with a caller-owned `CharacterWorkspace` that holds the contact manifolds the grounded check collects. Upstream builds that list on every move. `move_shape` builds a new workspace on each call. The impulse solver for characters (`solve_character_collision_impulses`) is unchanged.

For a compound character with no normal constraints, ground detection and platform friction visit each part in its world pose and reuse the same manifold list. This avoids Parry's temporary composite contact workspace and keeps the ground normal in the correct frame for a rotated part. Relative offsets use the whole character's dimensions. Movement casts still use the complete shape. MIR registers world obstacles as separate convex colliders and limits a character to eight parts.

The 2D climb and stair checks use the magnitude of the signed floor angle so a mirrored slope has the same limit. Slope handling tolerates a few floating-point rounding units in the vertical tangent. Otherwise a contact normal such as (0, 0.99999994) can discard a capsule's horizontal movement on flat ground. MIR calls `with_legacy_slopes` for unconfigured visual boxes to preserve the original replay path. Explicit colliders and customized controllers use the corrected calculation.

`mir-engine` calls `prepare_cuboid_workspace` and `prepare_workspace` only with its `zero-alloc` feature (on by default). Without the feature it runs only the zero-length step on an unmodified `PhysicsWorld`, so the engine also builds against the crates.io release. The game rules are the same, but `prepare_cuboid_workspace` also runs one broad-phase tree optimization pass, and the vendored broad phase defers that optimization to a fixed point of each step. Scenes with many colliders can therefore produce a different contact order and state hash with the crates.io release. `examples/headless-runner` compares the hashes of the current examples in CI; they match.

`PrepareCounts::collider_neighbors` sets the broad-phase neighbour lists reserved for each collider (0 keeps the 4 of `prepare_cuboid_workspace`), so a floor or polyline segment under many bodies does not grow its list during play. The parallel end-of-step position update reserves each chunk's moved-collider list for the colliders beyond one per body, because a compound body moves several colliders. The persistent solver contact graph reserves each solver color bucket for up to one contact per body (at least 8) and the overflow bucket for every pair; upstream reserves 8 per bucket. A set `PrepareCounts::island_contacts` also reserves the staged solver's chunk segments, color ranges and wide contact constraint buffers for that many contacts (at most the pairs); the cuboid estimate reserves two contacts per body, and a body lying across many short polyline segments has a contact with each, so those buffers grew during play. `prepare_cuboid_workspace` leaves it 0 and keeps the cuboid estimate. These change capacities only, so the simulation and its hashes do not change. The `PrepareCounts` docs record that every pair of the non-composite 2D shapes keeps one manifold of at most two inline points; `mir-engine` tests it in `v2_shape_pairs_keep_one_manifold_of_two_points`.

For a wide body on short segments, the contact count divided by SIMD width is an
underestimate. Contacts sharing that body cannot occupy lanes of the same chunk.
The staged solver reserves a chunk allowance based on the neighbour estimate, bounded
by the number of contacts. Once there are enough pairs to exhaust the solver colors,
it also prepares the serial overflow list and its body-mask grouping workspace.
The parallel solver reserves a claim cursor per worker that these contacts can
activate in the current pool, using the same chunk threshold as the solver. A
parentless fixed segment needs neighbours only for colliders attached to bodies unless
fixed/fixed interactions are enabled. This keeps a single long strip from requiring an
adjacency list the size of the strip on every segment.
For a large island dropping onto a single fixed floor, the usual 64-neighbour
estimate was too small even when the global candidate-pair workspace was large
enough. The fixed-collider list reservation now uses the greater of that usual
estimate and an equal share of the prepared pair budget, bounded by the number
of possible neighbours. Extra reserved entries across all fixed colliders are
bounded by the pair budget; no quadratic full-neighbour reservation is added.
This is a capacity-only change, not a change to pair generation. A highly
uneven contact distribution that exceeds an individual reservation can still
grow a list; the `--large-island-contacts-fixture` verifies 128 distinct first
contacts after load without allocating.

MIR physics v2 shares the additional pair allowance for one full-length polyline
across the world, on top of its usual per-mover budget of eight contacts plus up to
56 segments. Several dense strips touched simultaneously can still exceed that budget.
The `--collider-strip-fixture` exercises both the mixed-shape slope and a plank
over 255 segments in the same simulation.

[Upstream repository](https://github.com/dimforge/rapier)

Implicit visual boxes now get a unique live cuboid allocation at world preparation using `ColliderSet::detach_shape`. Rewind copies the source cuboid value into an exclusively owned destination shape while restoring the collider state; query snapshots store implicit and tile cuboids inline. Shared explicit shapes retain the original snapshot behavior. This permits repeated resizing without copy-on-write allocations.
