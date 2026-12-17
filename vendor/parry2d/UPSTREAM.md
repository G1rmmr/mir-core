# Parry 2D

MIR vendors the crates.io release `parry2d` 0.31.1 under Apache-2.0. MIR adds `Bvh::reserve_workspace` so Rapier can size the BVH's removal list and the refit, traversal and optimizer buffers during scene loading.

MIR also adds `Bvh::restore_from` and `VecMap::restore_from_with`, which make a BVH or map a copy of another while reusing the destination's buffers. `VecMap::restore_from_with` moves values held under keys the source lacks to keys only the source has, fills the rest from a pool the caller passes, and returns leftover values to that pool.

The support-map contact query (`contact_support_map_support_map_with_params`, used by shape casts that start touching, such as a character controller's) falls back on EPA when the shapes overlap. Upstream builds a new `EPA` for each such query; MIR reuses one per thread, and `query::epa::reserve_thread_workspace` sizes it for the largest polytope EPA builds (100 iterations), so these queries do not allocate after a thread calls it. `closest_points` clears the buffers first, so results do not change. `mir-engine` calls it on the thread that moves characters in a physics v2 world and on every worker of its physics thread pool, because contacts between capsules, segments and convex polygons (`mir.collider` shapes) reach the same fallback in the narrow phase.

Only the vendored Rapier and `mir-engine` call them, so builds without the workspace's `[patch.crates-io]` use the crates.io release unchanged.

[Upstream repository](https://github.com/dimforge/parry)
