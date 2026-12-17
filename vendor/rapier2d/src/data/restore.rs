//! In-place copies used by [`crate::pipeline::PhysicsWorld::restore`] (MIR patch).
//!
//! A restore rewrites a world that has stepped since the snapshot was taken. Every helper
//! keeps the destination's buffers: elements present on both sides are rewritten in place,
//! so nested vectors keep their capacity. Only elements the destination lacks are cloned,
//! which allocates when they own heap memory.

use crate::alloc_prelude::*;

/// Makes `dst` a copy of `src`, rewriting the shared prefix element by element with
/// `each` and cloning the missing tail.
pub(crate) fn restore_vec<T: Clone>(dst: &mut Vec<T>, src: &[T], mut each: impl FnMut(&mut T, &T)) {
    dst.truncate(src.len());
    let shared = dst.len();
    for (dst, src) in dst.iter_mut().zip(src) {
        each(dst, src);
    }
    dst.extend_from_slice(&src[shared..]);
}

/// Makes `dst` a copy of `src` for hash sets. An empty `src` only clears `dst`, which
/// keeps its table; otherwise this is `clone_from`, which reuses the table when the bucket
/// counts match and allocates a new one otherwise.
pub(crate) fn restore_set<K: Clone>(
    dst: &mut parry::utils::hashset::HashSet<K>,
    src: &parry::utils::hashset::HashSet<K>,
) {
    if src.is_empty() {
        dst.clear();
    } else {
        dst.clone_from(src);
    }
}

/// Makes `dst` a copy of `src` for hash maps whose iteration order is their insertion
/// order (`IndexMap` under `enhanced-determinism`): entries are re-inserted in `src`'s
/// order into `dst`'s table, which does not allocate while it has room.
pub(crate) fn restore_map<K: Copy + Eq + core::hash::Hash, V: Copy>(
    dst: &mut parry::utils::hashmap::HashMap<K, V>,
    src: &parry::utils::hashmap::HashMap<K, V>,
) {
    dst.clear();
    for (key, value) in src.iter() {
        dst.insert(*key, *value);
    }
}
