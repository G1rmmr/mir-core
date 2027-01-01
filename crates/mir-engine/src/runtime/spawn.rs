//! Runtime spawning of prefabs.
//!
//! A world reserves `max_instances` copies of every node of each spawnable prefab when it
//! loads. The copies are extra rows after the authored entities of the scene, so a row's
//! storage slot and its index in the scene document stay equal. A reserved row holds no
//! live components until it is activated. Spawn and despawn requests reserve or release a
//! slot immediately, so a script gets the new entity's ID at once, and take effect at the
//! start of the next tick in [`Runtime::spawn_boundary`]: despawns in request order, then
//! spawns in request order, then parent changes.
//!
//! IDs come from the session's `next_id` counter with [`PREFAB_SPAWN_PREFIX`]; the root of
//! an instance takes the first serial and node `i` the serial after it plus `i`. IDs that
//! would collide with an authored entity are skipped.
//!
//! A scripted prefab node gets one script instance per reserved row, loaded with the world.
//! Spawned instances run after the authored entity scripts in every pass, in row order
//! (prefab ID order, then slot, then node), not in activation order. `on_start` runs in the
//! tick the instance enters the world, so it also gets that tick's event pass. `on_stop`
//! runs in the boundary that despawns it, while it still resolves, with neutral input and
//! `dt` 0; all its commands and user events apply, and spawns and despawns it requests wait
//! for the next boundary. Slots a boundary frees return to the free stacks only after its
//! spawns are applied, so an `on_stop` spawn never reuses a slot freed in the same boundary. When a row leaves the world its script is reset for the next
//! occupant (memory, exported globals, state slots, trap runs and flags), and the random
//! stream is seeded from the new ID on activation.
use super::events::{Event, SpawnRejection};
use super::*;
use std::rc::Rc;

/// High bits of every entity ID a prefab spawn assigns. Sprite pools use another prefix.
pub(crate) const PREFAB_SPAWN_PREFIX: u128 = 0x6d69_7270_0000_0000_0000_0000_0000_0000;
const SERIAL_MASK: u128 = 0xffff_ffff_ffff_ffff;

/// Life of one reserved instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SlotState {
    Free,
    /// Requested; enters the world at the next tick boundary.
    Reserved,
    Live,
    /// Live and leaving at the next tick boundary.
    Despawning,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub(crate) struct InstanceSlot {
    pub prefab: u16,
    pub first_row: u32,
    pub rows: u16,
    pub state: SlotState,
    /// Serial of the root; node `i` has serial `serial + i`.
    pub serial: u64,
    /// Index in [`Spawner::fixed`] of a slot that holds a persistent subtree or an
    /// additive scene, whose entities keep their authored IDs; `None` for prefab slots.
    #[serde(skip)]
    pub fixed: Option<u16>,
}

/// What a fixed slot holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FixedKind {
    /// A persistent subtree, live while it is in this world.
    Persist,
    /// A scene opened additively on the world's base scene.
    Additive,
}

/// A slot whose entities keep authored IDs: a persistent subtree or an additive scene.
pub(crate) struct FixedSet {
    pub kind: FixedKind,
    /// Root ID of a persistent subtree; ID of an additive scene.
    pub key: Uuid,
    /// Scene whose entities are the templates of the rows.
    pub scene: Uuid,
    pub slot: u32,
    /// Entity IDs in node order.
    pub ids: Vec<Uuid>,
    /// Count of unloads of an additive scene; part of its scene handles.
    pub generation: u32,
    /// Load (`true`) or unload (`false`) requested for the next tick boundary.
    pub pending: Option<bool>,
}

impl InstanceSlot {
    fn id(&self, node: u16) -> Uuid {
        Uuid::from_u128(PREFAB_SPAWN_PREFIX | u128::from(self.serial + u64::from(node)))
    }
}

#[derive(Clone, Copy, Debug, Serialize)]
pub(crate) struct PendingSpawn {
    // Rollback must restore the free slot's previous replay hash as well as its state.
    #[serde(skip)]
    prior_serial: u64,
    pub slot: u32,
    pub position: [f32; 2],
    pub rotation: f32,
    /// Starting velocity of the root's body; `None` keeps the prefab's initial velocity.
    pub velocity: Option<[f32; 2]>,
}

/// One spawnable prefab as the world reserves it.
pub(crate) struct SpawnPrefab {
    pub id: Uuid,
    pub name: String,
    pub nodes: u16,
    pub persistent: bool,
    /// Parent of each node as a node index; `None` for the root.
    pub parents: Vec<Option<u16>>,
}

/// A spawn reservation point taken before a script callback.
#[derive(Clone, Copy, Default)]
pub(crate) struct SpawnMark {
    spawns: usize,
    last_reserved: Option<Uuid>,
    despawns: usize,
    next_id: u64,
    /// Request and generation of each additive scene; additive sets come first in
    /// [`Spawner::fixed`] and number at most [`crate::scene_graph::MAX_ADDITIVE_SCENES`].
    additive: [(Option<bool>, u32); crate::scene_graph::MAX_ADDITIVE_SCENES],
}

/// The spawn slots and request queues of one world.
pub(crate) struct Spawner {
    pub prefabs: Vec<SpawnPrefab>,
    pub slots: Vec<InstanceSlot>,
    /// Free slots of each prefab; the last is reused first.
    free: Vec<Vec<u32>>,
    usage: Vec<(usize, usize, u64)>, // declared slots, high water, refused requests
    pub pending_spawn: Vec<PendingSpawn>,
    pub pending_despawn: Vec<u32>,
    /// Reserved, live and despawning slots by root serial; serials only grow, so new
    /// entries append.
    index: Vec<(u64, u32)>,
    /// Sorted authored IDs, to skip colliding serials.
    authored_ids: Rc<[u128]>,
    /// First reserved row: the number of authored entities.
    pub first_row: usize,
    /// Slot of every reserved row, by `row - first_row`.
    pub row_slot: Vec<u32>,
    /// Names of the prefabs, sorted, with their prefab index.
    names: Vec<(String, u16)>,
    /// Root ID of the latest successful reservation.
    pub last_reserved: Option<Uuid>,
    /// Slots despawned in the running boundary, including cascades.
    pub cascade: Vec<u32>,
    /// Handle of every reserved row, in row order.
    pub handles: Vec<EntityId>,
    /// Slots freed in the running boundary. They return to the free stacks once its spawns
    /// are applied, so an `on_stop` spawn never takes a slot that a request still queued in
    /// this boundary names.
    released: Vec<u32>,
    /// Number of spawnable prefabs; fixed sets follow them in `prefabs`.
    spawnable: usize,
    /// Additive scenes, then persistent subtrees by root ID.
    pub fixed: Vec<FixedSet>,
    /// IDs of every fixed set's entities, sorted, with their slot and node.
    fixed_ids: Vec<(Uuid, u32, u16)>,
    /// An additive scene a script or command asked for that the base does not declare; the
    /// world reports the first one (see `Runtime::scene_refusal_reported`).
    pub scene_refused: Option<Uuid>,
}

/// Bits of a scene handle that hold the additive set index; the low 32 bits hold its
/// generation.
const HANDLE_SHIFT: u32 = 32;

impl Spawner {
    /// Reserves the slots of the project's spawnable prefabs after `first_row` authored rows.
    /// Returns `None` when the project spawns nothing.
    pub fn new(project: &Project, first_row: usize) -> Option<Self> {
        let spawnable: Vec<&crate::Prefab> =
            project.prefabs.values().filter(|p| p.spawnable()).collect();
        let additive = crate::scene_graph::additive_scenes(project, project.scene.id);
        // A scene that authors a persistent subtree holds it in its authored rows.
        let mut persistent = crate::scene_graph::persistent_sets(project);
        persistent.retain(|set| !crate::scene_graph::authors(&project.scene, set));
        if spawnable.is_empty() && additive.is_empty() && persistent.is_empty() {
            return None;
        }
        let mut prefabs = Vec::with_capacity(spawnable.len());
        let mut slots = Vec::new();
        let mut free = Vec::with_capacity(spawnable.len());
        let mut row_slot = Vec::new();
        let mut row = first_row as u32;
        for (index, prefab) in spawnable.iter().enumerate() {
            let nodes = prefab.entities.len() as u16;
            let parents = prefab
                .entities
                .iter()
                .map(|e| {
                    e.parent.and_then(|p| {
                        prefab
                            .entities
                            .iter()
                            .position(|n| n.id == p)
                            .map(|i| i as u16)
                    })
                })
                .collect();
            prefabs.push(SpawnPrefab {
                id: prefab.id,
                name: prefab.name.clone(),
                nodes,
                persistent: project.settings.save.as_ref().is_some_and(|s| s.prefabs.contains(&prefab.id)),
                parents,
            });
            let mut stack = Vec::with_capacity(usize::from(prefab.max_instances));
            let first = slots.len() as u32;
            for _ in 0..prefab.max_instances {
                row_slot.extend(std::iter::repeat_n(slots.len() as u32, usize::from(nodes)));
                slots.push(InstanceSlot {
                    prefab: index as u16,
                    first_row: row,
                    rows: nodes,
                    state: SlotState::Free,
                    serial: 0,
                    fixed: None,
                });
                row += u32::from(nodes);
            }
            // The first slot is reused first.
            stack.extend((first..slots.len() as u32).rev());
            free.push(stack);
        }
        let mut names: Vec<(String, u16)> = prefabs
            .iter()
            .enumerate()
            .map(|(i, p)| (p.name.clone(), i as u16))
            .collect();
        names.sort();
        let spawnable_count = prefabs.len();
        let scene_of = |id: Uuid| project.scenes().find(|scene| scene.id == id);
        let mut fixed = Vec::new();
        let sources = additive
            .iter()
            .filter_map(|&id| {
                let scene = scene_of(id)?;
                Some((
                    FixedKind::Additive,
                    id,
                    id,
                    scene.entities.iter().map(|e| e.id).collect(),
                ))
            })
            .chain(
                persistent
                    .into_iter()
                    .map(|set| (FixedKind::Persist, set.root, set.home, set.ids)),
            );
        let mut fixed_ids = Vec::new();
        for (kind, key, scene, ids) in sources {
            let ids: Vec<Uuid> = ids;
            let entities = &scene_of(scene).expect("validated scene").entities;
            let node_of = |id: Uuid| ids.iter().position(|&n| n == id).map(|i| i as u16);
            let parents = ids
                .iter()
                .map(|id| {
                    entities
                        .iter()
                        .find(|e| e.id == *id)
                        .and_then(|e| e.parent)
                        .and_then(node_of)
                })
                .collect();
            let nodes = ids.len() as u16;
            let slot = slots.len() as u32;
            row_slot.extend(std::iter::repeat_n(slot, usize::from(nodes)));
            for (node, id) in ids.iter().enumerate() {
                fixed_ids.push((*id, slot, node as u16));
            }
            slots.push(InstanceSlot {
                prefab: prefabs.len() as u16,
                first_row: row,
                rows: nodes,
                state: SlotState::Free,
                serial: 0,
                fixed: Some(fixed.len() as u16),
            });
            prefabs.push(SpawnPrefab {
                id: key,
                name: String::new(),
                nodes,
                persistent: false,
                parents,
            });
            row += u32::from(nodes);
            fixed.push(FixedSet {
                kind,
                key,
                scene,
                slot,
                ids,
                generation: 0,
                pending: None,
            });
        }
        fixed_ids.sort_unstable();
        let total = slots.len();
        let row_slot_len = row_slot.len();
        let mut authored: Vec<u128> = project
            .scene
            .entities
            .iter()
            .map(|e| e.id.as_u128())
            .collect();
        authored.sort_unstable();
        Some(Self {
            prefabs,
            slots,
            usage: free.iter().map(|stack| (stack.len(), 0, 0)).collect(),
            free,
            pending_spawn: Vec::with_capacity(total),
            pending_despawn: Vec::with_capacity(total),
            index: Vec::with_capacity(total),
            authored_ids: authored.into(),
            first_row,
            row_slot,
            names,
            last_reserved: None,
            cascade: Vec::with_capacity(total),
            handles: Vec::with_capacity(row_slot_len),
            released: Vec::with_capacity(total),
            spawnable: spawnable_count,
            fixed,
            fixed_ids,
            scene_refused: None,
        })
    }

    /// Rows the world reserves for spawning.
    pub fn rows(&self) -> usize {
        self.row_slot.len()
    }

    /// Prefab index of `id`.
    pub fn prefab_index(&self, id: Uuid) -> Option<u16> {
        self.prefabs[..self.spawnable]
            .iter()
            .position(|p| p.id == id)
            .map(|i| i as u16)
    }

    /// ID of node `node` of the instance in `slot`.
    pub fn slot_id(&self, slot: u32, node: u16) -> Uuid {
        let entry = &self.slots[slot as usize];
        match entry.fixed {
            Some(set) => self.fixed[usize::from(set)].ids[usize::from(node)],
            None => entry.id(node),
        }
    }

    /// Index in [`Self::fixed`] of the additive scene `scene`.
    pub fn additive_set(&self, scene: Uuid) -> Option<usize> {
        self.fixed
            .iter()
            .position(|set| set.kind == FixedKind::Additive && set.key == scene)
    }

    fn handle_of(set: usize, generation: u32) -> i64 {
        ((set as i64) << HANDLE_SHIFT) | i64::from(generation)
    }

    /// Whether the additive scene in set `set` is open or opens at the next boundary.
    fn additive_open(&self, set: usize) -> bool {
        let entry = &self.fixed[set];
        match entry.pending {
            Some(load) => load,
            None => self.slots[entry.slot as usize].state == SlotState::Live,
        }
    }

    /// Opens the additive scene `scene` at the next boundary and returns its handle; an
    /// open scene returns its current handle. `None` when the base does not declare it.
    pub fn request_load(&mut self, scene: Uuid) -> Option<i64> {
        let Some(set) = self.additive_set(scene) else {
            self.scene_refused.get_or_insert(scene);
            return None;
        };
        let live = self.slots[self.fixed[set].slot as usize].state == SlotState::Live;
        let entry = &mut self.fixed[set];
        entry.pending = if live { None } else { Some(true) };
        Some(Self::handle_of(set, entry.generation))
    }

    /// Closes the additive scene with handle `handle` at the next boundary. Returns `false`
    /// for a stale or unknown handle or a scene that is not open.
    pub fn request_unload(&mut self, handle: i64) -> bool {
        let Ok(set) = usize::try_from(handle >> HANDLE_SHIFT) else {
            return false;
        };
        let generation = handle as u32;
        if handle < 0
            || self.fixed.get(set).is_none_or(|entry| {
                entry.kind != FixedKind::Additive || entry.generation != generation
            })
            || !self.additive_open(set)
        {
            return false;
        }
        let live = self.slots[self.fixed[set].slot as usize].state == SlotState::Live;
        let entry = &mut self.fixed[set];
        if live {
            entry.pending = Some(false);
        } else {
            // A load that has not happened yet is withdrawn; its handle goes stale.
            entry.pending = None;
            entry.generation = entry.generation.wrapping_add(1);
        }
        true
    }

    /// Closes the additive scene `scene` at the next boundary, if it is open.
    pub fn request_unload_scene(&mut self, scene: Uuid) -> bool {
        match self.additive_set(scene) {
            Some(set) => self.request_unload(Self::handle_of(set, self.fixed[set].generation)),
            None => {
                self.scene_refused.get_or_insert(scene);
                false
            }
        }
    }

    /// Handle of the additive scene `scene` while it is open or opening.
    pub fn loaded_handle(&self, scene: Uuid) -> Option<i64> {
        let set = self.additive_set(scene)?;
        self.additive_open(set)
            .then(|| Self::handle_of(set, self.fixed[set].generation))
    }

    /// IDs of the additive scenes open now, in declaration order.
    pub fn loaded_scenes(&self) -> impl Iterator<Item = Uuid> + '_ {
        self.fixed.iter().filter_map(|set| {
            (set.kind == FixedKind::Additive
                && self.slots[set.slot as usize].state == SlotState::Live)
                .then_some(set.key)
        })
    }

    /// Whether a fixed set has a load or unload request for the next boundary.
    pub fn fixed_pending(&self) -> usize {
        self.fixed
            .iter()
            .filter(|set| set.pending.is_some())
            .count()
    }

    /// ID of the spawnable prefab named `name`.
    pub fn by_name(&self, name: &str) -> Option<Uuid> {
        let i = self
            .names
            .binary_search_by(|(n, _)| n.as_str().cmp(name))
            .ok()?;
        Some(self.prefabs[usize::from(self.names[i].1)].id)
    }

    /// Reserves an instance of prefab `prefab`; it enters the world at the next boundary.
    pub fn reserve(
        &mut self,
        prefab: u16,
        position: [f32; 2],
        rotation: f32,
        velocity: Option<[f32; 2]>,
        next_id: &mut u64,
    ) -> Result<Uuid, SpawnRejection> {
        let stack = self
            .free
            .get_mut(usize::from(prefab))
            .ok_or(SpawnRejection::UnknownPrefab)?;
        let (limit, peak, refused) = &mut self.usage[usize::from(prefab)];
        let Some(&slot) = stack.last() else {
            *refused = refused.saturating_add(1);
            return Err(SpawnRejection::Capacity);
        };
        let rows = u64::from(self.prefabs[usize::from(prefab)].nodes);
        let serial = loop {
            let first = next_id.checked_add(1).ok_or(SpawnRejection::Capacity)?;
            let last = next_id.checked_add(rows).ok_or(SpawnRejection::Capacity)?;
            if u128::from(last) > SERIAL_MASK {
                return Err(SpawnRejection::Capacity);
            }
            *next_id = last;
            let start = PREFAB_SPAWN_PREFIX | u128::from(first);
            let end = PREFAB_SPAWN_PREFIX | u128::from(last);
            let at = self.authored_ids.partition_point(|&id| id < start);
            if self.authored_ids.get(at).is_none_or(|&id| id > end) {
                break first;
            }
        };
        stack.pop();
        *peak = (*peak).max(*limit - stack.len());
        let entry = &mut self.slots[slot as usize];
        let prior_serial = entry.serial;
        entry.state = SlotState::Reserved;
        entry.serial = serial;
        self.index.push((serial, slot));
        self.pending_spawn.push(PendingSpawn {
            prior_serial,
            slot,
            position,
            rotation,
            velocity,
        });
        let id = entry.id(0);
        self.last_reserved = Some(id);
        Ok(id)
    }

    /// A restore point for [`Self::rollback`].
    pub fn mark(&self, next_id: u64) -> SpawnMark {
        let mut additive = [(None, 0); crate::scene_graph::MAX_ADDITIVE_SCENES];
        for (slot, set) in additive.iter_mut().zip(&self.fixed) {
            *slot = (set.pending, set.generation);
        }
        SpawnMark {
            spawns: self.pending_spawn.len(),
            last_reserved: self.last_reserved,
            despawns: self.pending_despawn.len(),
            next_id,
            additive,
        }
    }

    /// Releases every reservation and request made since `mark` and restores `next_id`.
    /// Reservations made since then are the newest, so they are undone from the end.
    pub fn rollback(&mut self, mark: SpawnMark, next_id: &mut u64) {
        while self.pending_spawn.len() > mark.spawns {
            let pending = self.pending_spawn.pop().expect("longer than the mark");
            let slot = &mut self.slots[pending.slot as usize];
            slot.state = SlotState::Free;
            slot.serial = pending.prior_serial;
            if let Some(at) = self.index.iter().rposition(|&(_, s)| s == pending.slot) {
                self.index.remove(at);
            }
            self.free[usize::from(slot.prefab)].push(pending.slot);
        }
        while self.pending_despawn.len() > mark.despawns {
            let slot = self.pending_despawn.pop().expect("longer than the mark");
            let entry = &mut self.slots[slot as usize];
            if entry.state == SlotState::Despawning {
                // A previous callback may have reserved this slot earlier in this tick.
                entry.state = if self.pending_spawn.iter().any(|request| request.slot == slot) {
                    SlotState::Reserved
                } else {
                    SlotState::Live
                };
            }
        }
        self.last_reserved = mark.last_reserved;
        for (set, &(pending, generation)) in self.fixed.iter_mut().zip(&mark.additive) {
            if set.kind == FixedKind::Additive {
                set.pending = pending;
                set.generation = generation;
            }
        }
        *next_id = mark.next_id;
    }

    /// Slot and node index of the spawned entity `id`.
    pub fn find(&self, id: Uuid) -> Option<(u32, u16)> {
        let raw = id.as_u128();
        if raw & !SERIAL_MASK != PREFAB_SPAWN_PREFIX {
            return self
                .fixed_ids
                .binary_search_by_key(&id, |&(id, _, _)| id)
                .ok()
                .map(|at| (self.fixed_ids[at].1, self.fixed_ids[at].2));
        }
        let serial = (raw & SERIAL_MASK) as u64;
        let at = self
            .index
            .partition_point(|&(s, _)| s <= serial)
            .checked_sub(1)?;
        let (first, slot) = self.index[at];
        let entry = &self.slots[slot as usize];
        let node = serial - first;
        (node < u64::from(entry.rows)).then_some((slot, node as u16))
    }

    pub(super) fn persistent_slots(&self) -> impl Iterator<Item = InstanceSlot> + '_ {
        self.index.iter().filter_map(|&(_, slot)| {
            let slot = self.slots[slot as usize];
            (slot.state == SlotState::Live && self.prefabs[usize::from(slot.prefab)].persistent)
                .then_some(slot)
        })
    }

    pub(super) fn is_persistent_spawn(&self, id: Uuid) -> bool {
        self.find(id).is_some_and(|(slot, _)| {
            let slot = self.slots[slot as usize];
            slot.state == SlotState::Live && self.prefabs[usize::from(slot.prefab)].persistent
        })
    }

    fn reserve_restored(&mut self, prefab: Uuid, serial: u64, rows: usize) -> Result<u32, String> {
        let index = self.prefab_index(prefab).ok_or("Missing saved prefab")?;
        let definition = &self.prefabs[usize::from(index)];
        if !definition.persistent || usize::from(definition.nodes) != rows || serial == 0 {
            return Err("Saved prefab does not match its persistent declaration".into());
        }
        let last = serial
            .checked_add(u64::from(definition.nodes) - 1)
            .ok_or("Saved prefab IDs overflow")?;
        let start = PREFAB_SPAWN_PREFIX | u128::from(serial);
        let end = PREFAB_SPAWN_PREFIX | u128::from(last);
        let at = self.authored_ids.partition_point(|&id| id < start);
        let overlapping = self.index.last().is_some_and(|&(previous, slot)| {
            serial.saturating_sub(previous) < u64::from(self.slots[slot as usize].rows)
        });
        if overlapping || self.authored_ids.get(at).is_some_and(|&id| id <= end) {
            return Err("Saved prefab IDs overlap".into());
        }
        let slot = self.free[usize::from(index)]
            .pop()
            .ok_or("Saved prefab exceeds its capacity")?;
        let (limit, peak, _) = &mut self.usage[usize::from(index)];
        *peak = (*peak).max(*limit - self.free[usize::from(index)].len());
        self.slots[slot as usize].serial = serial;
        self.index.push((serial, slot));
        Ok(slot)
    }

    /// Queues the despawn of the instance holding `id`. Returns `false` for an entity that
    /// is not a reserved or live spawned instance, or one already leaving.
    pub fn request_despawn(&mut self, id: Uuid) -> bool {
        let Some((slot, _)) = self.find(id) else {
            return false;
        };
        let entry = &mut self.slots[slot as usize];
        // Persistent subtrees and additive scenes never despawn.
        if entry.fixed.is_some() {
            return false;
        }
        match entry.state {
            SlotState::Reserved | SlotState::Live => {
                entry.state = SlotState::Despawning;
                self.pending_despawn.push(slot);
                true
            }
            _ => false,
        }
    }

    /// Whether `id` is the root of a spawned instance or an entity no spawn made.
    pub fn is_root_or_authored(&self, id: Uuid) -> bool {
        self.find(id).is_none_or(|(slot, node)| {
            let prefab = usize::from(self.slots[slot as usize].prefab);
            self.prefabs[prefab].parents[usize::from(node)].is_none()
        })
    }

    /// Frees every slot and request, as a restarted world starts.
    pub fn reset(&mut self) {
        for (_, peak, rejected) in &mut self.usage {
            *peak = 0;
            *rejected = 0;
        }
        for (prefab, stack) in self.free.iter_mut().enumerate() {
            stack.clear();
            for (index, slot) in self.slots.iter_mut().enumerate().rev() {
                if usize::from(slot.prefab) == prefab {
                    slot.state = SlotState::Free;
                    slot.serial = 0;
                    stack.push(index as u32);
                }
            }
        }
        for set in &mut self.fixed {
            self.slots[set.slot as usize].state = SlotState::Free;
            set.pending = None;
            set.generation = 0;
        }
        self.pending_spawn.clear();
        self.pending_despawn.clear();
        self.index.clear();
        self.last_reserved = None;
        self.cascade.clear();
        self.released.clear();
        self.scene_refused = None;
    }

    /// Writes the slot states, serials and request queues for the state hash.
    pub fn hash_state(&self, writer: &mut impl std::io::Write) -> Result<(), serde_json::Error> {
        serde_json::to_writer(&mut *writer, &self.slots)?;
        serde_json::to_writer(&mut *writer, &self.pending_spawn)?;
        serde_json::to_writer(&mut *writer, &self.pending_despawn)?;
        serde_json::to_writer(&mut *writer, &self.free)?;
        // Only worlds with additive scenes hash their handles and requests.
        for set in self
            .fixed
            .iter()
            .filter(|set| set.kind == FixedKind::Additive)
        {
            serde_json::to_writer(&mut *writer, &(set.generation, set.pending))?;
        }
        Ok(())
    }
}

/// What a reserved row needs when it is activated, prepared at load.
pub(crate) struct RowTemplate {
    pub transform: Transform,
    /// Starting velocity of a row with a body.
    pub velocity: Option<[f32; 2]>,
    pub components: ComponentValues,
    /// Body of a row the kinematic physics moves.
    pub body: Option<RigidBody2D>,
    pub size: Option<[f32; 3]>,
    pub flip_x: bool,
    pub flip_y: bool,
    pub pivot: [f32; 2],
}

impl Spawner {
    /// The materialised node of every reserved row, in row order. IDs are placeholders;
    /// the runtime clears them once the rows are prepared.
    pub fn template_rows(&self, project: &Project) -> Vec<Entity> {
        let mut rows = Vec::with_capacity(self.rows());
        for slot in &self.slots {
            if let Some(set) = slot.fixed {
                let set = &self.fixed[usize::from(set)];
                let scene = project
                    .scenes()
                    .find(|scene| scene.id == set.scene)
                    .expect("validated scene");
                for id in &set.ids {
                    let mut entity = scene
                        .entities
                        .iter()
                        .find(|e| e.id == *id)
                        .expect("validated entity")
                        .clone();
                    entity.id =
                        Uuid::from_u128(PREFAB_SPAWN_PREFIX | (1 << 64) | (rows.len() as u128 + 1));
                    entity.parent = None;
                    entity.prefab = None;
                    rows.push(entity);
                }
                continue;
            }
            let prefab = &project.prefabs[&self.prefabs[usize::from(slot.prefab)].id];
            for node in &prefab.entities {
                let mut entity = node.clone();
                entity.id =
                    Uuid::from_u128(PREFAB_SPAWN_PREFIX | (1 << 64) | (rows.len() as u128 + 1));
                entity.parent = None;
                entity.prefab = None;
                rows.push(entity);
            }
        }
        rows
    }

    /// Handle of the live spawned entity `id`.
    pub fn live_handle(&self, id: Uuid) -> Option<EntityId> {
        let (slot, node) = self.find(id)?;
        let entry = &self.slots[slot as usize];
        matches!(entry.state, SlotState::Live | SlotState::Despawning)
            .then(|| self.handles[entry.first_row as usize - self.first_row + usize::from(node)])
    }

    /// ID of the live spawned entity in row `row`.
    pub fn live_id(&self, row: usize) -> Option<Uuid> {
        let index = *self.row_slot.get(row.checked_sub(self.first_row)?)?;
        let slot = &self.slots[index as usize];
        matches!(slot.state, SlotState::Live | SlotState::Despawning)
            .then(|| self.slot_id(index, (row - slot.first_row as usize) as u16))
    }
}

impl Runtime {
    /// Reserves storage for the spawn rows after the authored entities are loaded.
    pub(super) fn prepare_spawn_rows(&mut self, rows: &[Entity]) -> Result<(), String> {
        let Some(spawner) = self.spawner.as_mut() else {
            return Ok(());
        };
        let mut bodies = 0;
        for entity in rows {
            let handle = self
                .entity_ids
                .insert(Uuid::nil())
                .map_err(|error| error.to_string())?;
            self.row_handles.push(handle);
            spawner.handles.push(handle);
            // Transforms stay for every row, so storage order stays the scene order.
            self.transforms
                .insert(handle, entity.transform.clone())
                .map_err(|error| error.to_string())?;
            let moving = entity.body.is_some();
            bodies += usize::from(moving);
            self.row_templates.push(RowTemplate {
                transform: entity.transform.clone(),
                velocity: entity.body.as_ref().map(|body| body.initial_velocity),
                components: entity.components.clone(),
                body: entity.body.clone(),
                size: entity.visual.as_ref().map(|visual| visual.size),
                flip_x: entity.visual.as_ref().is_some_and(|visual| visual.flip_x),
                flip_y: entity.visual.as_ref().is_some_and(|visual| visual.flip_y),
                pivot: entity.visual.as_ref().map_or([0.5; 2], |visual| visual.pivot),
            });
        }
        self.moving.reserve_exact(bodies);
        for row in self.authored_count..self.authored.entities.len() {
            let entity = &mut self.authored.entities[row];
            entity.id = Uuid::nil();
            entity.parent = None;
        }
        if self.gameplay.enabled() {
            self.gameplay.reserve_rows(rows.len());
        } else {
            self.gameplay.enable(&self.authored);
        }
        Ok(())
    }

    /// The entity row `id` names in this world: an authored entity, or a live spawned one.
    pub(crate) fn resolve(&self, id: Uuid) -> Option<EntityId> {
        if let Some(handle) = self.entity_index.get(&id) {
            return Some(*handle);
        }
        self.spawner.as_ref()?.live_handle(id)
    }

    /// Snapshot for tooling. Occupied slots include rows waiting for boundary cleanup.
    pub fn prefab_pressure(&self, prefab: Uuid) -> Option<PoolPressure> {
        let spawner = self.spawner.as_ref()?;
        let index = spawner.prefab_index(prefab)?;
        let (limit, peak, rejections) = spawner.usage[usize::from(index)];
        let occupied = limit - spawner.free[usize::from(index)].len();
        let mut reserved = 0;
        let mut active = 0;
        for slot in spawner.slots.iter().filter(|s| s.prefab == index) {
            match slot.state {
                SlotState::Live => active += 1,
                SlotState::Reserved => reserved += 1,
                _ => {}
            }
        }
        Some(PoolPressure { prefab, reserved, active, returning: occupied - reserved - active,
            peak, rejections })
    }

    /// Number of spawn slots the world reserves.
    pub(super) fn spawn_slots(&self) -> usize {
        self.spawner
            .as_ref()
            .map_or(0, |spawner| spawner.slots.len())
    }

    /// Reserves an instance of `prefab`; a refusal is reported as `SpawnRejected`.
    pub(super) fn request_spawn(
        &mut self,
        prefab: Uuid,
        position: [f32; 2],
        rotation: f32,
        velocity: Option<[f32; 2]>,
    ) -> Option<Uuid> {
        let known = self.prefab_ids.binary_search(&prefab).is_ok();
        let result = match self.spawner.as_mut() {
            Some(spawner) => match spawner.prefab_index(prefab) {
                Some(index) => spawner.reserve(
                    index,
                    position,
                    rotation,
                    velocity,
                    self.gameplay.next_id_mut(),
                ),
                None if known => Err(SpawnRejection::NotSpawnable),
                None => Err(SpawnRejection::UnknownPrefab),
            },
            None if known => Err(SpawnRejection::NotSpawnable),
            None => Err(SpawnRejection::UnknownPrefab),
        };
        match result {
            Ok(id) => Some(id),
            Err(reason) => {
                if reason == SpawnRejection::Capacity {
                    self.pressure.record(CapacityFault {
                        tick: self.telemetry.tick,
                        reason_id: "prefab_capacity",
                        pool: self.prefab_pressure(prefab),
                        dropped: 1,
                    });
                }
                self.events
                    .gameplay(Event::SpawnRejected { prefab, reason });
                None
            }
        }
    }

    /// Applies the queued despawns, spawns and parent changes at the start of a tick.
    pub(super) fn spawn_boundary(&mut self) {
        let (despawns, spawns, fixed) = self.spawner.as_ref().map_or((0, 0, 0), |spawner| {
            (
                spawner.pending_despawn.len(),
                spawner.pending_spawn.len(),
                spawner.fixed_pending(),
            )
        });
        self.report_scene_refusal();
        let parents = self.pending_parent.len();
        if despawns + spawns + parents + fixed == 0 {
            return;
        }
        for i in 0..despawns {
            let slot = self.spawner.as_ref().unwrap().pending_despawn[i];
            self.despawn_slot(slot);
        }
        // Additive scenes close after the despawns and open after the spawns.
        if fixed > 0 {
            for set in 0..self.spawner.as_ref().unwrap().fixed.len() {
                let spawner = self.spawner.as_mut().unwrap();
                if spawner.fixed[set].pending != Some(false) {
                    continue;
                }
                spawner.fixed[set].pending = None;
                let slot = spawner.fixed[set].slot;
                if spawner.slots[slot as usize].state == SlotState::Live {
                    self.despawn_slot(slot);
                    let entry = &mut self.spawner.as_mut().unwrap().fixed[set];
                    entry.generation = entry.generation.wrapping_add(1);
                }
            }
        }
        for i in 0..spawns {
            let pending = self.spawner.as_ref().unwrap().pending_spawn[i];
            if self.spawner.as_ref().unwrap().slots[pending.slot as usize].state
                == SlotState::Reserved
            {
                self.activate(pending, true);
            }
        }
        if fixed > 0 {
            for set in 0..self.spawner.as_ref().unwrap().fixed.len() {
                let spawner = self.spawner.as_mut().unwrap();
                if spawner.fixed[set].pending != Some(true) {
                    continue;
                }
                spawner.fixed[set].pending = None;
                let slot = spawner.fixed[set].slot;
                if self.session.pending_scene.is_some() {
                    // The world is about to be replaced.
                    let entry = &mut self.spawner.as_mut().unwrap().fixed[set];
                    entry.generation = entry.generation.wrapping_add(1);
                    continue;
                }
                if self.spawner.as_ref().unwrap().slots[slot as usize].state == SlotState::Free {
                    self.activate_fixed(slot);
                }
            }
        }
        for i in 0..parents {
            let (entity, parent) = self.pending_parent[i];
            self.change_parent(entity, parent);
        }
        self.pending_parent.drain(..parents);
        if fixed > 0 {
            self.refresh_authored_camera();
        }
        if let Some(spawner) = self.spawner.as_mut() {
            spawner.pending_despawn.drain(..despawns);
            spawner.pending_spawn.drain(..spawns);
            for i in 0..spawner.released.len() {
                let slot = spawner.released[i];
                let prefab = spawner.slots[slot as usize].prefab;
                if let Some(stack) = spawner.free.get_mut(usize::from(prefab)) {
                    stack.push(slot);
                }
            }
            spawner.released.clear();
        }
    }

    /// Despawns the instance in `slot` and every spawned instance parented under it.
    fn despawn_slot(&mut self, slot: u32) {
        let spawner = self.spawner.as_mut().unwrap();
        spawner.cascade.clear();
        spawner.cascade.push(slot);
        let mut next = 0;
        while let Some(&current) = self.spawner.as_ref().unwrap().cascade.get(next) {
            next += 1;
            let entry = self.spawner.as_ref().unwrap().slots[current as usize];
            let live = !self.authored.entities[entry.first_row as usize].id.is_nil();
            if entry.state == SlotState::Free {
                continue;
            }
            if live {
                let rows =
                    entry.first_row as usize..entry.first_row as usize + usize::from(entry.rows);
                // Children of the instance: spawned roots leave with it, authored entities
                // move to the scene root keeping their local transform.
                for row in 0..self.row_handles.len() {
                    if rows.contains(&row) {
                        continue;
                    }
                    let handle = self.row_handles[row];
                    let Some(parent) = self.parents.get(handle).copied() else {
                        continue;
                    };
                    if !rows.contains(&parent.slot()) {
                        continue;
                    }
                    self.parents.remove(handle);
                    self.authored.entities[row].parent = None;
                    self.parents_moved |= row < self.authored_count;
                    let spawner = self.spawner.as_mut().unwrap();
                    if row >= spawner.first_row {
                        let child = spawner.row_slot[row - spawner.first_row];
                        // Persistent subtrees and additive scenes only move to the root.
                        if spawner.slots[child as usize].fixed.is_none()
                            && !spawner.cascade.contains(&child)
                            && spawner.cascade.len() < spawner.cascade.capacity()
                        {
                            spawner.cascade.push(child);
                        }
                    }
                }
                // The instance's scripts stop while it still resolves, in row order.
                if self.spawn_instances < self.instances.len() {
                    let (read, records) = self.stopping_reads_world(rows.clone());
                    if records {
                        self.refresh_state_view();
                    }
                    if read {
                        self.refresh_gameplay_view();
                        self.refresh_gameplay_membership();
                    }
                    for row in rows.clone() {
                        self.stop_spawn_row(row);
                    }
                }
                // Columns reuse removed values last-in, first-out. Detach in
                // reverse so activation finds each node's own string/list shape.
                for row in rows.clone().rev() {
                    self.detach_row_components(row);
                }
                for row in rows {
                    self.deactivate_row(row);
                }
            }
            self.release(current);
            // A reservation despawned before it entered the world was never spawned.
            if live && entry.fixed.is_none() {
                self.events.gameplay(Event::Despawned {
                    entity: entry.id(0),
                });
            }
        }
    }

    /// Frees `slot`; it returns to its prefab's free stack at the end of the boundary.
    fn release(&mut self, slot: u32) {
        let spawner = self.spawner.as_mut().unwrap();
        spawner.slots[slot as usize].state = SlotState::Free;
        if let Some(at) = spawner.index.iter().position(|&(_, s)| s == slot) {
            spawner.index.remove(at);
        }
        spawner.released.push(slot);
    }

    fn detach_row_components(&mut self, row: usize) {
        let handle = self.row_handles[row];
        if self.components.retain_members(handle, |_| false) {
            self.membership_revision += 1;
        }
    }

    fn deactivate_row(&mut self, row: usize) {
        let handle = self.row_handles[row];
        self.time.forget(self.authored.entities[row].id, handle);
        self.direction.clear_light_opacity(handle.slot());
        self.velocities.remove(handle);
        self.contacts.remove(handle);
        self.parents.remove(handle);
        self.animators.remove(handle);
        self.overrides.hidden.remove(handle);
        self.overrides.tint.remove(handle);
        self.overrides.camera_effects.remove(handle);
        if let Some(at) = self.moving.iter().position(|m| m.handle == handle) {
            self.moving.remove(at);
        }
        if let Some(physics) = self.physics_v2.as_deref_mut() {
            physics.set_active(handle.slot(), false);
        }
        if self
            .followed
            .as_ref()
            .is_some_and(|(followed, _)| *followed == handle)
        {
            self.followed = None;
        }
        let template = &self.row_templates[row - self.authored_count];
        self.transforms
            .get_mut(handle)
            .expect("spawn rows keep their transform")
            .clone_from(&template.transform);
        let entity = &mut self.authored.entities[row];
        entity.id = Uuid::nil();
        entity.parent = None;
        self.entity_ids.set(handle, Uuid::nil());
        self.retire_spawn_row(row);
    }

    /// Puts a reserved instance into the world.
    pub(super) fn admit_spawn(
        &mut self,
        prefab: Uuid,
        serial: u64,
        rows: usize,
    ) -> Result<InstanceSlot, String> {
        let spawner = self
            .spawner
            .as_mut()
            .ok_or("Missing saved prefab spawner")?;
        let slot = spawner.reserve_restored(prefab, serial, rows)?;
        self.activate(
            PendingSpawn {
                prior_serial: 0,
                slot,
                position: [0.; 2],
                rotation: 0.,
                velocity: None,
            },
            false,
        );
        Ok(self.spawner.as_ref().unwrap().slots[slot as usize])
    }

    fn activate(&mut self, pending: PendingSpawn, emit: bool) {
        let spawner = self.spawner.as_mut().unwrap();
        let entry = &mut spawner.slots[pending.slot as usize];
        entry.state = SlotState::Live;
        let entry = *entry;
        let prefab = usize::from(entry.prefab);
        let prototype = spawner.prefabs[prefab].id;
        for node in 0..entry.rows {
            let row = entry.first_row as usize + usize::from(node);
            let handle = self.row_handles[row];
            let id = entry.id(node);
            let parent_node =
                self.spawner.as_ref().unwrap().prefabs[prefab].parents[usize::from(node)];
            let template = &self.row_templates[row - self.authored_count];
            let transform = self
                .transforms
                .get_mut(handle)
                .expect("spawn rows keep their transform");
            transform.clone_from(&template.transform);
            if node == 0 {
                transform.position[0] = pending.position[0];
                transform.position[1] = pending.position[1];
                let [x, y, z, w] = transform.rotation;
                let authored = glam::Quat::from_xyzw(x, y, z, w);
                transform.rotation =
                    (glam::Quat::from_rotation_z(pending.rotation) * authored).to_array();
            }
            if let Some(initial) = template.velocity {
                let velocity = match pending.velocity {
                    Some(velocity) if node == 0 => velocity,
                    _ => initial,
                };
                let _ = self.velocities.insert(handle, velocity);
                let _ = self.contacts.insert(handle, physics::Contact::default());
            }
            // A static row (physics v2 only) is a fixed collider, not a moving body.
            if template
                .body
                .as_ref()
                .is_some_and(|body| body.kind != crate::BodyKind::Static)
            {
                self.moving.push(MovingBody {
                    flip_x: template.flip_x,
                    flip_y: template.flip_y,
                    pivot: template.pivot,
                    handle,
                    body: template.body.clone(),
                    size: template.size,
                    speed: 0.,
                });
            }
            if !template.components.is_empty()
                && self.components.replace(handle, &template.components) == Ok(true)
            {
                self.membership_revision += 1;
            }
            let parent = parent_node.map(|p| entry.id(p));
            if let Some(p) = parent_node {
                let parent = self.row_handles[entry.first_row as usize + usize::from(p)];
                let _ = self.parents.insert(handle, parent);
            }
            let entity = &mut self.authored.entities[row];
            entity.id = id;
            entity.parent = parent;
            if let Some(set) = &entity.animation_set {
                let _ = self
                    .animators
                    .insert(handle, crate::animation::Animator::new(set));
            }
            self.entity_ids.set(handle, id);
            if let Some(physics) = self.physics_v2.as_deref_mut() {
                physics.set_active(handle.slot(), true);
            }
            self.activate_spawn_row(row, id);
        }
        if emit {
            self.events.gameplay(Event::Spawned {
                prototype,
                entity: entry.id(0),
            });
        }
    }

    /// Puts the fixed set in `slot` (a persistent subtree or an additive scene) into the
    /// world with its template values and authored IDs. Scripts start in this tick's script
    /// stage.
    pub(super) fn activate_fixed(&mut self, slot: u32) {
        let spawner = self.spawner.as_mut().unwrap();
        let entry = &mut spawner.slots[slot as usize];
        entry.state = SlotState::Live;
        let entry = *entry;
        let prefab = usize::from(entry.prefab);
        for node in 0..entry.rows {
            let row = entry.first_row as usize + usize::from(node);
            let handle = self.row_handles[row];
            let spawner = self.spawner.as_ref().unwrap();
            let id = spawner.slot_id(slot, node);
            let parent_node = spawner.prefabs[prefab].parents[usize::from(node)];
            let template = &self.row_templates[row - self.authored_count];
            self.transforms
                .get_mut(handle)
                .expect("spawn rows keep their transform")
                .clone_from(&template.transform);
            if let Some(initial) = template.velocity {
                let _ = self.velocities.insert(handle, initial);
                let _ = self.contacts.insert(handle, physics::Contact::default());
            }
            // A static row (physics v2 only) is a fixed collider, not a moving body.
            if template
                .body
                .as_ref()
                .is_some_and(|body| body.kind != crate::BodyKind::Static)
            {
                self.moving.push(MovingBody {
                    flip_x: template.flip_x,
                    flip_y: template.flip_y,
                    pivot: template.pivot,
                    handle,
                    body: template.body.clone(),
                    size: template.size,
                    speed: 0.,
                });
            }
            if !template.components.is_empty()
                && self.components.replace(handle, &template.components) == Ok(true)
            {
                self.membership_revision += 1;
            }
            let parent = parent_node.map(|p| self.spawner.as_ref().unwrap().slot_id(slot, p));
            if let Some(p) = parent_node {
                let parent = self.row_handles[entry.first_row as usize + usize::from(p)];
                let _ = self.parents.insert(handle, parent);
            }
            let entity = &mut self.authored.entities[row];
            entity.id = id;
            entity.parent = parent;
            if let Some(set) = &entity.animation_set {
                let _ = self
                    .animators
                    .insert(handle, crate::animation::Animator::new(set));
            }
            self.entity_ids.set(handle, id);
            if let Some(physics) = self.physics_v2.as_deref_mut() {
                physics.set_active(handle.slot(), true);
            }
            self.activate_spawn_row(row, id);
        }
    }

    /// Reports, once per world, the first additive scene a script, rule or graph asked for
    /// that the base scene does not declare: through the spawner, or, in a world without
    /// one, through a script's `load_scene`.
    fn report_scene_refusal(&mut self) {
        let refused = match self.spawner.as_mut() {
            Some(spawner) => spawner.scene_refused.take(),
            None => {
                let mut refused = None;
                let scripts = self
                    .instances
                    .iter_mut()
                    .map(|(_, _, instance)| &mut instance.script)
                    .chain(self.systems.iter_mut().map(|system| &mut system.script));
                for vm in scripts {
                    if let Some(scene) = vm.frame_mut().scene_refused.take() {
                        refused.get_or_insert(scene);
                    }
                }
                refused
            }
        };
        if let Some(scene) = refused {
            self.report_undeclared_scene(scene);
        }
    }

    /// Records, once per world visit, that the base scene does not declare additive scene
    /// `scene`. Both the spawner's refusals and those a script's `scene_load` records in a
    /// world without a spawner arrive here through [`Self::report_scene_refusal`] at the tick
    /// boundary; [`Self::request_scene_load`] reports its own refusal directly.
    pub(super) fn report_undeclared_scene(&mut self, scene: Uuid) {
        if self.scene_refusal_reported {
            return;
        }
        self.scene_refusal_reported = true;
        let base = self.authored.id;
        self.pressure.world_report(
            &mut self.diagnostics,
            self.telemetry.tick,
            "undeclared_additive_scene",
            "scene graph",
            None,
            format_args!("Scene {scene} is not declared additive for base scene {base}; the request was ignored."),
        );
    }

    /// Queues a parent change for the next tick boundary. A full queue drops it and the
    /// world reports that once.
    pub(super) fn request_parent(&mut self, entity: Uuid, parent: Option<Uuid>) {
        if self.pending_parent.len() < self.pending_parent.capacity() {
            self.pending_parent.push((entity, parent));
        } else if !self.parent_overflow {
            self.parent_overflow = true;
            self.pressure.world_report(
                &mut self.diagnostics,
                self.telemetry.tick,
                "parent_change_capacity",
                "set_parent",
                Some(entity),
                format_args!(
                    "More than {} parent changes were requested in one tick; the rest were ignored.",
                    self.pending_parent.capacity()
                ),
            );
        }
    }

    /// Applies a queued parent change; refused changes do nothing.
    pub(super) fn change_parent(&mut self, entity: Uuid, parent: Option<Uuid>) {
        let Some(handle) = self.resolve(entity) else {
            return;
        };
        if self.authored.entities[handle.slot()].body.is_some()
            || !self
                .spawner
                .as_ref()
                .is_none_or(|spawner| spawner.is_root_or_authored(entity))
        {
            return;
        }
        let target = match parent {
            None => None,
            Some(id) => {
                let Some(target) = self.resolve(id) else {
                    return;
                };
                // The new parent may not be the entity or one of its descendants.
                let mut current = Some(target);
                while let Some(node) = current {
                    if node == handle {
                        return;
                    }
                    current = self.parents.get(node).copied();
                }
                Some(target)
            }
        };
        match target {
            Some(target) => {
                let _ = self.parents.insert(handle, target);
            }
            None => {
                self.parents.remove(handle);
            }
        }
        self.authored.entities[handle.slot()].parent = parent;
        self.parents_moved |= handle.slot() < self.authored_count;
    }

    /// Takes every spawned instance out of the world and frees every slot.
    pub(super) fn reset_spawns(&mut self) {
        self.pending_parent.clear();
        self.parent_overflow = false;
        if self.parents_moved {
            self.parents_moved = false;
            // Authored rows return to the authored hierarchy, as a newly built world has.
            for row in 0..self.authored_count {
                let handle = self.row_handles[row];
                let parent = self.authored_parents[row];
                match parent.and_then(|id| self.entity_index.get(&id).copied()) {
                    Some(target) => {
                        let _ = self.parents.insert(handle, target);
                    }
                    None => {
                        self.parents.remove(handle);
                    }
                }
                self.authored.entities[row].parent = parent;
            }
        }
        if self.spawner.is_none() {
            return;
        }
        for row in self.authored_count..self.authored.entities.len() {
            if !self.authored.entities[row].id.is_nil() {
                self.detach_row_components(row);
                self.deactivate_row(row);
            }
        }
        self.spawner.as_mut().unwrap().reset();
    }
}

#[cfg(test)]
pub(crate) mod script_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::direction::{Action, Cue, Sequence, Trigger};
    use crate::gameplay::Command;

    fn rule(trigger: Trigger, repeat: bool, commands: Vec<Command>) -> Sequence {
        Sequence {
            id: Uuid::new_v4(),
            name: "Rule".into(),
            trigger,
            repeat,
            condition: None,
            cues: commands
                .into_iter()
                .map(|command| Cue {
                    id: Uuid::new_v4(),
                    tick: 0,
                    action: Action::Gameplay { command },
                })
                .collect(),
            timing_constraints: Vec::new(),
            clock: Default::default(),
        }
    }

    /// A project whose bullet prefab (a moving sprite with a trail child) allows two
    /// instances; pressing jump spawns one at the gun.
    pub(crate) fn shooter() -> (Project, Uuid, Uuid) {
        let mut project = Project::new("Spawns".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let mut bullet = Entity::sprite("Bullet", [0.; 3], [0.2, 0.2, 1.], [1., 1., 0., 1.]);
        bullet.body = Some(crate::RigidBody2D {
            kind: crate::BodyKind::Dynamic,
            gravity: 0.,
            initial_velocity: [0.; 2],
            angular_velocity: 0.,
            linear_damping: 0.,
            restitution: 0.,
            friction: 0.,
            ..Default::default()
        });
        let mut trail = Entity::sprite("Trail", [-0.3, 0., 0.], [0.1; 3], [1., 0.5, 0., 1.]);
        trail.parent = Some(bullet.id);
        let prefab = Uuid::from_u128(0xb011e7);
        project.prefabs.insert(
            prefab,
            crate::Prefab {
                id: prefab,
                name: "Bullet".into(),
                max_instances: 2,
                entities: vec![bullet, trail],
            },
        );
        let gun = Entity::sprite("Gun", [1., 2., 0.], [0.5; 3], [0.5, 0.5, 0.5, 1.]);
        let gun_id = gun.id;
        project.scene.entities.push(gun);
        project.scene.sequences.push(rule(
            Trigger::ActionPressed {
                action: "jump".into(),
            },
            true,
            vec![Command::SpawnPrefab {
                prefab,
                anchor: Some(gun_id),
                offset: [0.5, 0.],
                rotation: 0.,
                velocity: [6., 0.],
            }],
        ));
        project.validate().unwrap();
        (project, prefab, gun_id)
    }

    pub(super) fn press(runtime: &mut Runtime, jump: bool) {
        runtime.step(
            1. / 60.,
            Input {
                jump,
                ..Default::default()
            },
        );
    }

    fn spawned(runtime: &Runtime) -> Vec<Entity> {
        runtime
            .snapshot()
            .entities
            .into_iter()
            .filter(|e| e.id.as_u128() & !SERIAL_MASK == PREFAB_SPAWN_PREFIX)
            .collect()
    }

    #[test]
    fn parent_change_1025_is_dropped_and_reports_the_tick_limit() {
        let (mut project, _, child) = shooter();
        let parent = Entity::empty("Parent", [0.; 3]);
        let other_parent = Entity::empty("Overflow target", [0.; 3]);
        let (accepted, dropped) = (parent.id, other_parent.id);
        project.scene.entities.extend([parent, other_parent]);
        let mut runtime = Runtime::new(&project).unwrap();

        for _ in 0..1024 {
            runtime.request_parent(child, Some(accepted));
        }
        assert!(runtime.diagnostics.is_empty());
        runtime.request_parent(child, Some(dropped));
        assert_eq!(runtime.diagnostics.len(), 1);
        assert_eq!(runtime.diagnostics[0].file, "set_parent");
        assert!(runtime.diagnostics[0].message.contains("1024 parent changes"));

        runtime.step(1. / 60., Input::default());
        let row = runtime.resolve(child).unwrap().slot();
        assert_eq!(runtime.authored.entities[row].parent, Some(accepted));
        runtime.request_parent(child, Some(dropped));
        runtime.step(1. / 60., Input::default());
        assert_eq!(runtime.authored.entities[row].parent, Some(dropped));
    }

    #[test]
    fn prefab_only_sheet_keeps_exposure_geometry_and_checks_protected_pixels() {
        use crate::{
            animation::AnimationSet,
            authoring::{FrameClip, FrameExposure},
            frame_intent::{FrameIntent, PixelRegion, ProtectedPixels},
            package::GamePackage,
            texture::{TextureAsset, TextureRegion},
        };
        use base64::{Engine as _, engine::general_purpose::STANDARD};

        let (mut project, prefab, _) = shooter();
        let bytes = include_bytes!("../../tests/fixtures/sprite.png");
        let texture = TextureAsset::from_png("sheet.png".into(), bytes).unwrap();
        let id = Uuid::new_v4();
        let bounds = PixelRegion([1, 1, 1, 1]);
        let digest = bounds.rgba_sha256(&texture.decode(bytes).unwrap()).unwrap();
        project.textures.insert(id, texture);
        // Only the prefab uses this PNG. The authored scene has no animation.
        let node = &mut project.prefabs.get_mut(&prefab).unwrap().entities[0];
        let visual = node.visual.as_mut().unwrap();
        visual.texture = Some(id);
        visual.region = Some(TextureRegion {
            x: 1,
            y: 0,
            width: 1,
            height: 2,
        });
        let mut key = FrameExposure::new(id, 3, [2, 2]);
        key.pivot = [1.25, 1.5];
        key.geometry.trim = Some(bounds.0);
        key.intent = Some(FrameIntent {
            protected: Some(ProtectedPixels {
                bounds,
                rgba_sha256: digest,
            }),
            ..Default::default()
        });
        node.animation_set = Some(AnimationSet::new(
            "Idle".into(),
            Some(FrameClip {
                exposures_v1: vec![key],
                ..Default::default()
            }),
            None,
        ));
        let mut game = GamePackage::new(project);
        game.textures.insert(id, STANDARD.encode(bytes));
        game.validate().unwrap();
        let mut runtime = Runtime::new(&game.project).unwrap();
        press(&mut runtime, true);
        press(&mut runtime, false);
        let rows = spawned(&runtime);
        let visual = rows[0].visual.as_ref().unwrap();
        assert_eq!(visual.texture, Some(id));
        assert_eq!(visual.render_pivot, Some([0.25, 0.75]));
        assert_eq!(visual.render_trim, Some([0., 0.5, 1., 1.]));
        assert_eq!(visual.render_protection, visual.render_trim);

        // The image metadata still matches. Only the exposure digest is stale.
        let node = &mut game.project.prefabs.get_mut(&prefab).unwrap().entities[0];
        let clip = &mut node.animation_set.as_mut().unwrap().states[0].clip;
        let intent = clip.exposures_v1[0].intent.as_mut().unwrap();
        intent.protected.as_mut().unwrap().rgba_sha256 = "0".repeat(64);
        for result in [game.validate(), game.validate_playback()] {
            assert!(result.unwrap_err().contains("protected RGBA pixels changed"));
        }
    }

    #[test]
    fn paid_batch_charges_only_after_all_reservations_and_preserves_prior_slots() {
        let (mut project, prefab, anchor) = shooter();
        let variable = Uuid::new_v4();
        project.settings.game_variables.insert(variable, crate::gameplay::Variable {
            name: "credits".into(), initial: 4.,
        });
        let batch = Command::SpawnPaidBatch {
            prefab, count: 2, variable, cost: 3., anchor: Some(anchor),
            offset: [0.; 2], rotation: 0., velocity: [1., 0.],
        };
        project.scene.sequences[0].cues[0].action = Action::Gameplay { command: batch };
        let package = crate::package::GamePackage::new(project);
        let reopened = crate::package::GamePackage::from_json(&package.to_json().unwrap()).unwrap();
        let mut rt = Runtime::new(&reopened.project).unwrap();
        let old = rt.request_spawn(prefab, [0.; 2], 0., None).unwrap();
        let serial = rt.gameplay.next_id;
        let count = allocation_counter::measure(|| rt.apply_gameplay_command(batch));
        assert_eq!(count.count_total, 0);
        assert_eq!(rt.game_variable(variable), Some(4.));
        assert_eq!(rt.gameplay.next_id, serial);
        assert_eq!(rt.prefab_pressure(prefab).unwrap().reserved, 1);
        assert_eq!(rt.spawner.as_ref().unwrap().last_reserved, Some(old));
        rt.spawn_boundary();
        assert!(rt.spawner.as_mut().unwrap().request_despawn(old));
        rt.spawn_boundary();
        press(&mut rt, true);
        assert_eq!(rt.game_variable(variable), Some(1.));
        assert_eq!(rt.prefab_pressure(prefab).unwrap().reserved, 2);
        press(&mut rt, false);
        assert_eq!(rt.prefab_pressure(prefab).unwrap().active, 2);
        let rejected = rt.prefab_pressure(prefab).unwrap().rejections;
        rt.apply_gameplay_command(batch);
        assert_eq!(rt.game_variable(variable), Some(1.));
        assert_eq!(rt.prefab_pressure(prefab).unwrap().rejections, rejected);
    }

    #[test]
    fn saturated_pool_keeps_first_fault_and_never_grows() {
        let (mut project, prefab, _) = shooter();
        project.prefabs.get_mut(&prefab).unwrap().max_instances = 1;
        let mut runtime = Runtime::new(&project).unwrap();
        let request = |r: &mut Runtime| r.request_spawn(prefab, [0.; 2], 0., None);
        let first = request(&mut runtime).unwrap();
        assert_eq!(runtime.prefab_pressure(prefab).unwrap().reserved, 1);
        runtime.spawn_boundary();
        assert_eq!(runtime.prefab_pressure(prefab).unwrap().active, 1);
        assert!(runtime.spawner.as_mut().unwrap().request_despawn(first));
        let count = allocation_counter::measure(|| {
            for tick in 1..=1000 {
                runtime.telemetry.tick = tick;
                assert!(request(&mut runtime).is_none());
            }
        });
        assert_eq!(count.count_total, 0);
        let (faults, missed) = runtime.capacity_faults();
        assert_eq!((faults.len(), missed), (32, 968));
        for (index, fault) in faults.iter().enumerate() {
            let tick = index as u64 + 1;
            assert_eq!(
                *fault,
                CapacityFault {
                    tick,
                    reason_id: "prefab_capacity",
                    pool: Some(PoolPressure {
                        prefab,
                        reserved: 0,
                        active: 0,
                        returning: 1,
                        peak: 1,
                        rejections: tick,
                    }),
                    dropped: 1,
                }
            );
        }
        assert_eq!(runtime.prefab_pressure(prefab).unwrap().rejections, 1000);
        runtime.spawn_boundary();
        let next = request(&mut runtime).unwrap();
        assert_ne!(first, next);
        assert!(!runtime.spawner.as_mut().unwrap().request_despawn(first));
    }

    #[test]
    fn rejected_callback_preserves_earlier_reservation_and_replay_state() {
        let (project, prefab, _) = shooter();
        let mut runtime = Runtime::new(&project).unwrap();
        let earlier = runtime.request_spawn(prefab, [0.; 2], 0., None).unwrap();
        let before = checkpoint::state_hash(&runtime).unwrap();
        let spawner = runtime.spawner.as_mut().unwrap();
        let next = runtime.gameplay.next_id_mut();
        let mark = spawner.mark(*next);
        assert!(spawner.request_despawn(earlier));
        let second = spawner.reserve(0, [0.; 2], 0., None, next).unwrap();
        assert!(spawner.reserve(0, [0.; 2], 0., None, next).is_err());
        spawner.rollback(mark, next);
        assert_eq!(spawner.last_reserved, Some(earlier));
        assert!(spawner.find(second).is_none());
        assert_eq!(checkpoint::state_hash(&runtime).unwrap(), before);
        runtime.spawn_boundary();
        assert!(spawned(&runtime).iter().any(|e| e.id == earlier));
    }

    #[test]
    fn spawn_enters_at_the_next_tick_moves_and_refuses_past_capacity() {
        let (project, prefab, _) = shooter();
        let mut runtime = Runtime::new(&project).unwrap();
        let hash = checkpoint::state_hash(&runtime).unwrap();
        assert_eq!(runtime.snapshot().entities.len(), 1);
        press(&mut runtime, true);
        // Requested this tick; it enters at the start of the next.
        assert!(spawned(&runtime).is_empty());
        press(&mut runtime, false);
        let rows = spawned(&runtime);
        assert_eq!(rows.len(), 2);
        let root = Uuid::from_u128(PREFAB_SPAWN_PREFIX | 1);
        assert_eq!(rows[0].id, root);
        assert_eq!(rows[1].parent, Some(root));
        assert!(runtime.events.current().contains(&Event::Spawned {
            prototype: prefab,
            entity: root,
        }));
        let x = runtime.entity_position_2d(root).unwrap()[0];
        assert!((1.5..1.7).contains(&x), "{x}");
        press(&mut runtime, true);
        press(&mut runtime, false);
        press(&mut runtime, true);
        assert!(runtime.events.current().contains(&Event::SpawnRejected {
            prefab,
            reason: SpawnRejection::Capacity,
        }));
        press(&mut runtime, false);
        assert_eq!(spawned(&runtime).len(), 4);
        assert!(runtime.entity_position_2d(root).unwrap()[0] > x);
        assert_ne!(checkpoint::state_hash(&runtime).unwrap(), hash);
    }

    #[test]
    fn overlap_results_follow_the_new_identity_after_slot_reuse() {
        use crate::runtime::{QueryHit, QueryShape};
        let (mut project, _, _) = shooter();
        project.settings.physics.version = crate::PhysicsVersion::V2;
        let mut runtime = Runtime::new(&project).unwrap();
        let mut hits = [QueryHit::default(); 2];
        let mut query = |runtime: &Runtime| {
            let result = runtime.overlap_shape_into(
                QueryShape::Circle { radius: 1. }, [1.5, 2.], u32::MAX, Uuid::nil(), &mut hits,
            );
            assert!(!result.1 && result.0 <= 1);
            (result.0 == 1).then_some(hits[0].entity)
        };
        press(&mut runtime, true);
        press(&mut runtime, false);
        let first = query(&runtime).unwrap();
        assert!(runtime.spawner.as_mut().unwrap().request_despawn(first));
        press(&mut runtime, false);
        assert_eq!(query(&runtime), None);
        press(&mut runtime, true);
        press(&mut runtime, false);
        let next = query(&runtime).unwrap();
        assert_ne!(first, next);
        assert_eq!(next, spawned(&runtime).iter().find(|e| e.body.is_some()).unwrap().id);
    }

    #[test]
    fn despawn_frees_the_slot_for_reuse_with_a_new_id_and_detaches_children() {
        let (mut project, _, gun) = shooter();
        let first = Uuid::from_u128(PREFAB_SPAWN_PREFIX | 1);
        project.scene.sequences.push(rule(
            Trigger::ActionPressed {
                action: "dash".into(),
            },
            true,
            vec![
                Command::SetParent {
                    entity: gun,
                    parent: Some(first),
                },
                Command::Despawn { entity: first },
            ],
        ));
        let mut runtime = Runtime::new(&project).unwrap();
        press(&mut runtime, true);
        press(&mut runtime, false);
        let dash = |runtime: &mut Runtime| {
            runtime.step(
                1. / 60.,
                Input {
                    dash: true,
                    ..Default::default()
                },
            )
        };
        dash(&mut runtime);
        // Parent changes apply after despawns, so the gun never joins the leaving bullet.
        runtime.step(1. / 60., Input::default());
        assert!(spawned(&runtime).is_empty());
        assert!(
            runtime
                .events
                .current()
                .contains(&Event::Despawned { entity: first })
        );
        let gun_row = runtime
            .snapshot()
            .entities
            .into_iter()
            .find(|e| e.id == gun)
            .unwrap();
        assert_eq!(gun_row.parent, None);
        press(&mut runtime, true);
        press(&mut runtime, false);
        let rows = spawned(&runtime);
        // The freed slot is reused with fresh IDs after the first instance's.
        assert_eq!(rows[0].id, Uuid::from_u128(PREFAB_SPAWN_PREFIX | 3));
        assert!(runtime.resolve(first).is_none());
    }

    #[test]
    fn replays_match_and_restarting_the_world_frees_every_slot() {
        let (project, _, _) = shooter();
        let run = || {
            let mut runtime = Runtime::new(&project).unwrap();
            for tick in 0..40 {
                press(&mut runtime, tick % 3 == 0);
            }
            runtime
        };
        let (a, b) = (run(), run());
        assert_eq!(
            checkpoint::state_hash(&a).unwrap(),
            checkpoint::state_hash(&b).unwrap()
        );
        let mut a = a;
        assert!(!spawned(&a).is_empty());
        a.rewind_native();
        assert!(spawned(&a).is_empty());
        let spawner = a.spawner.as_ref().unwrap();
        assert!(
            spawner
                .slots
                .iter()
                .all(|slot| slot.state == SlotState::Free)
        );
        assert!(spawner.pending_spawn.is_empty() && spawner.index.is_empty());
        press(&mut a, true);
        press(&mut a, false);
        assert_eq!(spawned(&a).len(), 2);
    }

    #[test]
    fn rewinding_restores_the_authored_hierarchy() {
        let (mut project, _, gun) = shooter();
        let mut holder = Entity::sprite("Holder", [4., 1., 0.], [0.5; 3], [1.; 4]);
        holder.transform.rotation = glam::Quat::from_rotation_z(0.5).to_array();
        let holder_id = holder.id;
        project.scene.entities.push(holder);
        let first = Uuid::from_u128(PREFAB_SPAWN_PREFIX | 1);
        project.scene.sequences.push(rule(
            Trigger::ActionPressed {
                action: "dash".into(),
            },
            false,
            vec![
                Command::SetParent {
                    entity: gun,
                    parent: Some(holder_id),
                },
                Command::SetParent {
                    entity: holder_id,
                    parent: Some(first),
                },
            ],
        ));
        let fresh = Runtime::new(&project).unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        press(&mut runtime, true);
        press(&mut runtime, false);
        runtime.step(
            1. / 60.,
            Input {
                dash: true,
                ..Default::default()
            },
        );
        runtime.step(1. / 60., Input::default());
        let parent_of = |runtime: &Runtime, id: Uuid| {
            runtime
                .snapshot()
                .entities
                .into_iter()
                .find(|e| e.id == id)
                .unwrap()
                .parent
        };
        assert_eq!(parent_of(&runtime, gun), Some(holder_id));
        assert_eq!(parent_of(&runtime, holder_id), Some(first));
        runtime.rewind_native();
        for id in [gun, holder_id] {
            assert_eq!(parent_of(&runtime, id), parent_of(&fresh, id));
            assert_eq!(runtime.entity_position_2d(id), fresh.entity_position_2d(id));
        }
        // The despawn cascade detaches authored children; a rewind reattaches them too.
        let mut project = project;
        project.scene.sequences.pop();
        let holder = project
            .scene
            .entities
            .iter_mut()
            .find(|e| e.id == holder_id)
            .unwrap();
        holder.parent = Some(gun);
        project.scene.sequences.push(rule(
            Trigger::ActionPressed {
                action: "dash".into(),
            },
            true,
            vec![Command::SetParent {
                entity: holder_id,
                parent: Some(first),
            }],
        ));
        project.validate().unwrap();
        let fresh = Runtime::new(&project).unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        let dash = |runtime: &mut Runtime| {
            runtime.step(
                1. / 60.,
                Input {
                    dash: true,
                    ..Default::default()
                },
            )
        };
        press(&mut runtime, true);
        press(&mut runtime, false);
        dash(&mut runtime);
        runtime.step(1. / 60., Input::default());
        assert_eq!(parent_of(&runtime, holder_id), Some(first));
        assert!(runtime.spawner.as_mut().unwrap().request_despawn(first));
        runtime.step(1. / 60., Input::default());
        assert_eq!(parent_of(&runtime, holder_id), None);
        runtime.rewind_native();
        assert_eq!(parent_of(&runtime, holder_id), Some(gun));
        assert_eq!(
            runtime.entity_position_2d(holder_id),
            fresh.entity_position_2d(holder_id)
        );
    }

    #[test]
    fn unknown_and_unspawnable_prefabs_are_reported() {
        let (mut project, _, _) = shooter();
        let placed_only = Uuid::from_u128(0x91ace);
        let mut node = Entity::sprite("Rock", [0.; 3], [1.; 3], [1.; 4]);
        node.parent = None;
        project.prefabs.insert(
            placed_only,
            crate::Prefab {
                id: placed_only,
                name: "Rock".into(),
                max_instances: 0,
                entities: vec![node],
            },
        );
        let mut runtime = Runtime::new(&project).unwrap();
        runtime.step(1. / 60., Input::default());
        runtime.request_spawn(placed_only, [0.; 2], 0., None);
        runtime.request_spawn(Uuid::from_u128(7), [0.; 2], 0., None);
        assert_eq!(
            runtime.events.current(),
            [
                Event::SpawnRejected {
                    prefab: placed_only,
                    reason: SpawnRejection::NotSpawnable,
                },
                Event::SpawnRejected {
                    prefab: Uuid::from_u128(7),
                    reason: SpawnRejection::UnknownPrefab,
                },
            ]
        );
    }

    #[test]
    fn early_despawns_stay_silent_and_explicit_rest_velocity_is_kept() {
        let (mut project, prefab, _) = shooter();
        project.prefabs.get_mut(&prefab).unwrap().entities[0]
            .body
            .as_mut()
            .unwrap()
            .initial_velocity = [3., 0.];
        let mut runtime = Runtime::new(&project).unwrap();
        runtime.step(1. / 60., Input::default());
        // Despawned before it entered the world: neither event.
        let early = runtime.request_spawn(prefab, [0.; 2], 0., None).unwrap();
        assert!(runtime.spawner.as_mut().unwrap().request_despawn(early));
        runtime.step(1. / 60., Input::default());
        assert!(
            !runtime
                .events
                .current()
                .iter()
                .any(|event| matches!(event, Event::Spawned { .. } | Event::Despawned { .. }))
        );
        let resting = runtime
            .request_spawn(prefab, [0.; 2], 0., Some([0.; 2]))
            .unwrap();
        let moving = runtime.request_spawn(prefab, [0., 5.], 0., None).unwrap();
        runtime.step(1. / 60., Input::default());
        runtime.step(1. / 60., Input::default());
        assert_eq!(runtime.entity_position_2d(resting).unwrap()[0], 0.);
        assert!(runtime.entity_position_2d(moving).unwrap()[0] > 0.);
    }

    #[test]
    fn scripts_report_unknown_and_unspawnable_prefabs_without_trapping() {
        use base64::Engine as _;
        const ASK: &str = r#"(module
            (import "mir_v2" "spawn" (func $spawn (param i64 i64 f32 f32 f32 f32 f32) (result i32)))
            (func (export "mir_fixed_update") (param f32 f32 f32 i32)
                (if (call $spawn (i64.const 0x91ace) (i64.const 0)
                        (f32.const 0) (f32.const 0) (f32.const 0) (f32.const nan) (f32.const nan))
                    (then unreachable))
                (if (call $spawn (i64.const 7) (i64.const 0)
                        (f32.const 0) (f32.const 0) (f32.const 0) (f32.const 0) (f32.const 0))
                    (then unreachable))))"#;
        let mut project = Project::new("Spawns".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let placed_only = Uuid::from_u128(0x91ace);
        project.prefabs.insert(
            placed_only,
            crate::Prefab {
                id: placed_only,
                name: "Rock".into(),
                max_instances: 0,
                entities: vec![Entity::sprite("Rock", [0.; 3], [1.; 3], [1.; 4])],
            },
        );
        let path = "scripts/ask.rs";
        project.scripts.insert(path.into(), "// test".into());
        project.rust_modules.insert(
            path.into(),
            base64::engine::general_purpose::STANDARD.encode(wat::parse_str(ASK).unwrap()),
        );
        let mut asker = Entity::sprite("Asker", [0.; 3], [1.; 3], [1.; 4]);
        asker.script = Some(path.into());
        project.scene.entities.push(asker);
        project.validate().unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        runtime.step(1. / 60., Input::default());
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
        assert_eq!(
            runtime.events.current(),
            [
                Event::SpawnRejected {
                    prefab: placed_only,
                    reason: SpawnRejection::NotSpawnable,
                },
                Event::SpawnRejected {
                    prefab: Uuid::from_u128(7),
                    reason: SpawnRejection::UnknownPrefab,
                },
            ]
        );
    }

    const GUN: &str = r#"(module
        (import "mir_v2" "spawn" (func $spawn (param i64 i64 f32 f32 f32 f32 f32) (result i32)))
        (import "mir_v2" "spawned" (func $spawned (param i32) (result i64)))
        (import "mir_v2" "despawn" (func $despawn (param i64 i64) (result i32)))
        (global $low (mut i64) (i64.const 0))
        (global $high (mut i64) (i64.const 0))
        (func (export "mir_fixed_update") (param f32 f32 f32 i32)
            (if (i32.and (local.get 3) (i32.const 3)) (then
                (drop (call $spawn (i64.const 0xb011e7) (i64.const 0)
                    (f32.const 1) (f32.const 0) (f32.const 0) (f32.const 0) (f32.const 0)))
                (global.set $low (call $spawned (i32.const 0)))
                (global.set $high (call $spawned (i32.const 1)))))
            (if (i32.and (local.get 3) (i32.const 2)) (then unreachable)))
        (func (export "mir_on_event") (param f32 f32 f32 i32 i32)))"#;

    #[test]
    fn scripts_reserve_ids_at_once_and_a_trap_releases_them() {
        use base64::Engine as _;
        let (mut project, _, gun) = shooter();
        project.scene.sequences.clear();
        let path = "scripts/gun.rs";
        project.scripts.insert(path.into(), "// test".into());
        project.rust_modules.insert(
            path.into(),
            base64::engine::general_purpose::STANDARD.encode(wat::parse_str(GUN).unwrap()),
        );
        project
            .scene
            .entities
            .iter_mut()
            .find(|e| e.id == gun)
            .unwrap()
            .script = Some(path.into());
        let mut runtime = Runtime::new(&project).unwrap();
        runtime.step(
            1. / 60.,
            Input {
                dash: true,
                ..Default::default()
            },
        );
        assert_eq!(runtime.diagnostics.len(), 1, "{:?}", runtime.diagnostics);
        runtime.step(1. / 60., Input::default());
        assert!(spawned(&runtime).is_empty());
        press(&mut runtime, true);
        press(&mut runtime, false);
        // The trapped call's reservation was released and its serial reused.
        assert_eq!(
            spawned(&runtime)[0].id,
            Uuid::from_u128(PREFAB_SPAWN_PREFIX | 1)
        );
        assert_eq!(
            runtime.entity_position_2d(spawned(&runtime)[0].id).unwrap()[0],
            1.
        );
    }
}
