//! Bounded entity storage and dense columns. MIR slot order and world IDs are stable
//! at the API boundary while hecs owns the entity rows.
use hecs::{Component, Entity, Ref, World};
use std::marker::PhantomData;
use uuid::Uuid;

/// Generational handle to an entity row. A handle from another storage, or one whose
/// slot was freed and reused, no longer resolves.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct EntityId {
    world: Uuid,
    index: usize,
    generation: u32,
}

impl EntityId {
    pub(crate) fn slot(self) -> usize {
        self.index
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("storage capacity exceeded")]
pub(crate) struct CapacityError;

struct Slot {
    generation: u32,
    entity: Option<Entity>,
}

pub(crate) struct GenerationalPool<T> {
    world: Uuid,
    rows: World,
    slots: Vec<Slot>,
    free: Vec<usize>,
    capacity: usize,
    value: PhantomData<fn() -> T>,
}

impl<T: Component> GenerationalPool<T> {
    pub fn new(capacity: usize) -> Self {
        let mut rows = World::new();
        rows.reserve::<(Option<T>,)>(u32::try_from(capacity).expect("entity capacity fits u32"));
        Self {
            world: Uuid::new_v4(),
            rows,
            slots: Vec::with_capacity(capacity),
            free: Vec::with_capacity(capacity),
            capacity,
            value: PhantomData,
        }
    }
    pub(crate) fn world(&self) -> Uuid {
        self.world
    }
    pub fn insert(&mut self, value: T) -> Result<EntityId, CapacityError> {
        let index = if let Some(index) = self.free.pop() {
            index
        } else {
            if self.slots.len() == self.capacity {
                return Err(CapacityError);
            }
            let index = self.slots.len();
            self.slots.push(Slot {
                generation: 0,
                entity: None,
            });
            index
        };
        self.slots[index].entity = Some(self.rows.spawn((Some(value),)));
        Ok(EntityId {
            world: self.world,
            index,
            generation: self.slots[index].generation,
        })
    }
    fn entity(&self, id: EntityId) -> Option<Entity> {
        if id.world != self.world {
            return None;
        }
        self.slots
            .get(id.index)
            .filter(|s| s.generation == id.generation)?
            .entity
    }
    pub fn get(&self, id: EntityId) -> Option<Ref<'_, T>> {
        let value = self.rows.get::<&Option<T>>(self.entity(id)?).ok()?;
        Some(Ref::map(value, |value| value.as_ref().expect("live entity has a value")))
    }
    /// Replaces the value of a live row in place.
    pub fn set(&mut self, id: EntityId, value: T) -> bool {
        let Some(entity) = self.entity(id) else {
            return false;
        };
        match self.rows.query_one_mut::<&mut Option<T>>(entity) {
            Ok(slot) => {
                *slot = Some(value);
                true
            }
            Err(_) => false,
        }
    }
    #[cfg(test)]
    pub fn remove(&mut self, id: EntityId) -> Option<T> {
        let entity = self.entity(id)?;
        let value = self.rows.query_one_mut::<&mut Option<T>>(entity).ok()?.take()?;
        self.rows.despawn(entity).expect("live entity can be removed");
        let slot = &mut self.slots[id.index];
        slot.entity = None;
        // Retire the slot on overflow; an ancient handle can never become valid again.
        if let Some(next) = slot.generation.checked_add(1) {
            slot.generation = next;
            self.free.push(id.index);
        }
        Some(value)
    }
    pub fn iter(&self) -> impl Iterator<Item = (EntityId, Ref<'_, T>)> {
        self.slots.iter().enumerate().filter_map(|(index, slot)| {
            let id = EntityId { world: self.world, index, generation: slot.generation };
            Some((id, self.get(id)?))
        })
    }
}

pub(crate) struct SparseSet<T> {
    world: Option<Uuid>,
    sparse: Vec<Option<usize>>,
    dense: Vec<(EntityId, T)>,
}
impl<T> Default for SparseSet<T> {
    /// An empty set with no capacity; every insert fails.
    fn default() -> Self {
        Self {
            world: None,
            sparse: Vec::new(),
            dense: Vec::new(),
        }
    }
}
impl<T: Clone> Clone for SparseSet<T> {
    fn clone(&self) -> Self {
        Self {
            world: self.world,
            sparse: self.sparse.clone(),
            dense: self.dense.clone(),
        }
    }
}
impl<T: Clone> SparseSet<T> {
    /// Makes this set a copy of `from`, a set over the same handles, reusing its buffers:
    /// allocation-free while `from` holds no more members than this set's capacity.
    pub(crate) fn copy_from(&mut self, from: &Self) {
        self.world = from.world;
        self.sparse.clone_from(&from.sparse);
        self.dense.clear();
        self.dense.extend_from_slice(&from.dense);
    }
}
impl<T> SparseSet<T> {
    /// Removes every member, keeping the capacity.
    pub(crate) fn clear(&mut self) {
        for (id, _) in &self.dense {
            self.sparse[id.index] = None;
        }
        self.dense.clear();
    }
    pub fn new(capacity: usize) -> Self {
        Self::with_dense_capacity(capacity, capacity)
    }
    pub(crate) fn with_dense_capacity(capacity: usize, members: usize) -> Self {
        Self {
            world: None,
            sparse: vec![None; capacity],
            dense: Vec::with_capacity(members),
        }
    }
    pub fn iter(&self) -> impl Iterator<Item = (EntityId, &T)> {
        self.dense.iter().map(|(id, value)| (*id, value))
    }
    pub(crate) fn len(&self) -> usize {
        self.dense.len()
    }
    pub(crate) fn dense_capacity(&self) -> usize {
        self.dense.capacity()
    }
    pub(crate) fn is_full(&self) -> bool {
        self.dense.len() == self.dense.capacity()
    }
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (EntityId, &mut T)> {
        self.dense.iter_mut().map(|(id, v)| (*id, v))
    }
    pub fn insert(&mut self, id: EntityId, value: T) -> Result<(), CapacityError> {
        if id.index >= self.sparse.len() || self.world.is_some_and(|w| w != id.world) {
            return Err(CapacityError);
        }
        self.world = Some(id.world);
        if let Some(i) = self.sparse[id.index] {
            if self.dense[i].0.generation > id.generation {
                return Err(CapacityError);
            }
            self.dense[i] = (id, value);
        } else {
            if self.is_full() {
                return Err(CapacityError);
            }
            self.sparse[id.index] = Some(self.dense.len());
            self.dense.push((id, value));
        }
        Ok(())
    }
    pub(crate) fn index_of(&self, id: EntityId) -> Option<usize> {
        let i = (*self.sparse.get(id.slot())?)?;
        (self.dense.get(i)?.0 == id).then_some(i)
    }
    pub fn get(&self, id: EntityId) -> Option<&T> {
        Some(&self.dense[self.index_of(id)?].1)
    }
    pub fn get_mut(&mut self, id: EntityId) -> Option<&mut T> {
        let i = *self.sparse.get(id.index)?.as_ref()?;
        let (key, value) = self.dense.get_mut(i)?;
        (*key == id).then_some(value)
    }
    pub fn remove(&mut self, id: EntityId) -> Option<T> {
        let i = *self.sparse.get(id.index)?.as_ref()?;
        if self.dense[i].0 != id {
            return None;
        }
        let (_, value) = self.dense.swap_remove(i);
        self.sparse[id.index] = None;
        if let Some((moved, _)) = self.dense.get(i) {
            self.sparse[moved.index] = Some(i);
        }
        Some(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stale_and_foreign_handles_are_rejected() {
        let mut a = GenerationalPool::new(1);
        let mut b = GenerationalPool::new(1);
        let old = a.insert(7).unwrap();
        let foreign = b.insert(8).unwrap();
        assert_eq!(a.insert(9), Err(CapacityError));
        assert!(a.get(foreign).is_none());
        assert_eq!(a.remove(old), Some(7));
        let new = a.insert(9).unwrap();
        assert_ne!(old, new);
        assert!(a.get(old).is_none());
        let mut set = SparseSet::new(1);
        set.insert(old, 1).unwrap();
        set.insert(new, 2).unwrap();
        assert!(set.get(old).is_none());
        assert!(set.insert(old, 99).is_err());
        assert_eq!(set.get(new), Some(&2));
        assert!(set.insert(foreign, 3).is_err());
    }
    #[test]
    fn sparse_removal_repairs_moved_index() {
        let mut pool = GenerationalPool::new(3);
        let ids = [
            pool.insert(0).unwrap(),
            pool.insert(1).unwrap(),
            pool.insert(2).unwrap(),
        ];
        let mut set = SparseSet::new(3);
        for (i, id) in ids.iter().enumerate() {
            set.insert(*id, i).unwrap();
        }
        assert_eq!(set.remove(ids[0]), Some(0));
        assert_eq!(set.get(ids[2]), Some(&2));
    }
}
