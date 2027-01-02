use super::{Runtime, events::{ContactInfo, Event}, physics};
use crate::{Entity, Project, Scene, gameplay::*};
use serde::Serialize;
use std::{collections::BTreeMap, rc::Rc};
use uuid::Uuid;

mod sensors;

pub(crate) const COMMAND_CAPACITY: usize = 1024;

#[derive(Clone, Copy)]
struct Object {
    id: Uuid,
    authored_slot: Option<usize>,
    template_slot: Option<usize>,
    center: [f32; 2],
    half: [f32; 2],
    layer: u32,
    solid: bool,
    sensor: Option<Sensor>,
}

#[derive(Default)]
pub(crate) struct WorldRead {
    objects: Vec<Object>,
    pub(super) queries: Option<super::rapier::world::queries::Snapshot>,
    values: Vec<(Uuid, f64)>,
    pub(super) component_members: BTreeMap<String, Vec<usize>>,
    membership_revision: Option<u64>,
    template_members: BTreeMap<String, Vec<usize>>,
    states: crate::game_state::State,
    state_revision: Option<u64>,
}

impl WorldRead {
    pub(crate) fn game_state(&self, address: crate::game_state::Address) -> Option<crate::game_state::Value> {
        self.states.read(address)
    }
    pub(crate) fn position(&self, id: Uuid) -> Option<[f32; 2]> {
        self.objects
            .iter()
            .find(|item| item.id == id && !id.is_nil())
            .map(|item| item.center)
    }

    pub(crate) fn find(
        &self,
        center: [f32; 2],
        radius: f32,
        mask: u32,
        component: Option<&str>,
    ) -> Option<Uuid> {
        if !valid_vector(center, 1_000_000.) || !(0. ..=100_000.).contains(&radius) {
            return None;
        }
        let live = component.and_then(|name| self.component_members.get(name));
        let templates = component.and_then(|name| self.template_members.get(name));
        if component.is_some() && live.is_none() && templates.is_none() {
            return None;
        }
        let mut closest = radius * radius;
        let mut found = None;
        for object in &self.objects {
            if object.layer & mask == 0 || object.id.is_nil() {
                continue;
            }
            if component.is_some()
                && !object.authored_slot.zip(live).is_some_and(|(slot, slots)| slots.binary_search(&slot).is_ok())
                && !object.template_slot.zip(templates).is_some_and(|(slot, slots)| slots.binary_search(&slot).is_ok())
            {
                continue;
            }
            let distance =
                (glam::Vec2::from(center) - glam::Vec2::from(object.center)).length_squared();
            if distance < closest || distance == closest && found.is_none() {
                closest = distance;
                found = Some(object.id);
            }
        }
        found
    }

    pub(crate) fn raycast(
        &self,
        from: [f32; 2],
        to: [f32; 2],
        mask: u32,
        ignore: Uuid,
    ) -> Option<f32> {
        if self.queries.is_some() {
            return self.raycast_hit(from, to, mask, ignore).map(|hit| hit.fraction);
        }
        if !valid_vector(from, 1_000_000.) || !valid_vector(to, 1_000_000.) {
            return None;
        }
        self.objects
            .iter()
            .filter(|item| {
                item.solid && item.layer & mask != 0 && (item.id.is_nil() || item.id != ignore)
            })
            .filter_map(|item| item.ray(from, to))
            .min_by(f32::total_cmp)
    }

    pub(crate) fn variable(&self, id: Uuid) -> Option<f64> {
        self.values
            .binary_search_by_key(&id, |&(key, _)| key)
            .ok()
            .map(|index| self.values[index].1)
    }
}

impl Object {
    fn overlaps(self, other: Self, half: [f32; 2]) -> bool {
        (0..2).all(|axis| {
            (self.center[axis] - other.center[axis]).abs() <= half[axis] + other.half[axis]
        })
    }

    fn ray(self, from: [f32; 2], to: [f32; 2]) -> Option<f32> {
        segment_aabb_fraction(from, to, self.center, self.half)
    }
}

pub(super) fn segment_aabb_fraction(
    from: [f32; 2],
    to: [f32; 2],
    center: [f32; 2],
    half: [f32; 2],
) -> Option<f32> {
    let mut first = 0_f32;
    let mut last = 1_f32;
    for axis in 0..2 {
        let low = center[axis] - half[axis];
        let high = center[axis] + half[axis];
        let distance = to[axis] - from[axis];
        if distance == 0. {
            if from[axis] < low || from[axis] > high {
                return None;
            }
            continue;
        }
        let a = (low - from[axis]) / distance;
        let b = (high - from[axis]) / distance;
        first = first.max(a.min(b));
        last = last.min(a.max(b));
        if first > last {
            return None;
        }
    }
    Some(first)
}

#[derive(Clone, Copy, Serialize)]
struct SpriteInstance {
    #[serde(skip_serializing_if = "Option::is_none")]
    remaining: Option<u16>,
    id: Uuid,
    position: [f32; 2],
    velocity: [f32; 2],
    // Recomputed after each step, including when clamping at the world limit.
    #[serde(skip)]
    travel: [f32; 2],
}

const SPAWNED_PREFIX: u128 = 0x95b9_0000_0000_0000_0000_0000_0000_0000;

struct PoolPart {
    template: Entity,
    template_slot: Option<usize>,
    parent: Option<usize>,
    relative: glam::Mat4,
}

struct Pool {
    lifetime: Option<u16>,
    replace_oldest: bool,
    active: usize,
    peak: usize,
    rejections: u64,
    prototype: Uuid,
    parts: Vec<PoolPart>,
    slots: Vec<Option<SpriteInstance>>,
}

impl Pool {
    fn new(scene: &Scene, root: &Entity) -> Self {
        let members = if root.group {
            crate::composition::subtree(scene, root.id).expect("validated composition")
        } else {
            vec![root]
        };
        let mut indices = BTreeMap::new();
        let mut parts: Vec<PoolPart> = Vec::with_capacity(members.len());
        for member in members {
            let parent = member.parent.and_then(|id| indices.get(&id).copied());
            let mut local = member.transform.clone();
            if parent.is_none() {
                local.position[..2].fill(0.);
            }
            let relative = parent.map_or(glam::Mat4::IDENTITY, |index: usize| parts[index].relative)
                * local.matrix();
            let template_slot = root.group.then(|| scene.entities.iter().position(|e| e.id == member.id).unwrap());
            let mut template = if root.group {
                member.clone()
            } else {
                let mut sprite = Entity::empty_with_id(Uuid::nil(), &member.name, member.transform.position);
                sprite.transform = member.transform.clone();
                sprite.visual = member.visual.clone();
                sprite.draw_layer = member.draw_layer;
                sprite.gameplay.layer = member.gameplay.layer;
                sprite
            };
            template.id = Uuid::nil();
            template.parent = None;
            template.gameplay.spawn_capacity = 0;
            indices.insert(member.id, parts.len());
            parts.push(PoolPart { template, template_slot, parent, relative });
        }
        Self {
            prototype: root.id, parts, slots: vec![None; usize::from(root.gameplay.spawn_capacity)],
            lifetime: (root.gameplay.spawn_lifetime_ticks != 0).then_some(root.gameplay.spawn_lifetime_ticks),
            replace_oldest: root.gameplay.replace_oldest_effect,
            active: 0,
            peak: 0,
            rejections: 0,
        }
    }

    fn id(instance: SpriteInstance, part: usize) -> Uuid {
        Uuid::from_u128(instance.id.as_u128() + part as u128)
    }

    fn active_parts(&self) -> impl Iterator<Item = (&PoolPart, Uuid, glam::Mat4)> {
        self.active_motion().map(|(part, id, world, _)| (part, id, world))
    }

    fn active_motion(&self) -> impl Iterator<Item = (&PoolPart, Uuid, glam::Mat4, [f32; 2])> {
        self.slots.iter().flatten().flat_map(|&instance| {
            let translation = glam::Mat4::from_translation(glam::vec3(instance.position[0], instance.position[1], 0.));
            self.parts.iter().enumerate().map(move |(i, part)| {
                (part, Self::id(instance, i), translation * part.relative, instance.travel)
            })
        })
    }
}

/// Only this tick needs contact geometry. The previous tick retains just the
/// sorted UUIDs for exit detection and the existing checkpoint representation.
#[derive(Clone, Copy)]
struct PendingContact {
    entities: [Uuid; 2],
    contact: Option<ContactInfo>,
}

impl PendingContact {
    fn merge(&mut self, next: &Self) {
        if let Some(sample) = next.contact
            && self.contact.is_none_or(|previous| sample.preference(&previous).is_gt())
        {
            self.contact = Some(sample);
        }
    }

    fn compact(hits: &mut Vec<Self>) {
        hits.sort_unstable_by_key(|hit| hit.entities);
        hits.dedup_by(|next, kept| {
            if next.entities != kept.entities {
                return false;
            }
            kept.merge(next);
            true
        });
    }
}

#[derive(Default)]
pub(super) struct Gameplay {
    enabled: bool,
    pub(super) values: BTreeMap<Uuid, f64>,
    pub(super) states: crate::game_state::State,
    state_revision: u64,
    pub(super) save_game_progress: bool,
    pub(super) read: Rc<WorldRead>,
    pools: Vec<Pool>,
    sensors: Option<sensors::SensorIndex>,
    overlaps: Vec<(Uuid, Uuid)>,
    next_overlaps: Vec<(Uuid, Uuid)>,
    contacts: Vec<[Uuid; 2]>,
    next_contacts: Vec<PendingContact>,
    /// Once raw hits reach capacity, maintain a sorted set in the existing buffer.
    compact_contacts: bool,
    pub(super) fixed_contact_ids: Vec<(Uuid, bool)>,
    pub(super) commands: Vec<Command>,
    pub(super) next_id: u64,
    /// Sorted entities whose contacts `mir_collision` scripts listen to.
    script_contacts: Vec<Uuid>,
    /// Spawn rows, by storage slot, whose contacts collision callbacks listen to while live.
    script_contact_rows: Vec<bool>,
}

impl Gameplay {
    pub(super) fn sprite_rows(&self) -> usize {
        self.pools.iter().map(|pool| pool.parts.len() * pool.slots.len()).sum()
    }


    pub(super) fn new(project: &Project) -> Self {
        let mut gameplay = Self {
            values: project
                .settings
                .game_variables
                .iter()
                .map(|(id, v)| (*id, v.initial))
                .collect(),
            save_game_progress: project.settings.save_game_progress,
            states: crate::game_state::State::new(&project.settings.state_tables),
            ..Self::default()
        };
        Rc::get_mut(&mut gameplay.read).unwrap().states = gameplay.states.clone();
        let scene = &project.scene;
        for entity in &scene.entities {
            let settings = entity.gameplay;
            if settings.spawn_capacity == 0 {
                continue;
            }
            gameplay.pools.push(Pool::new(scene, entity));
        }
        let read = Rc::get_mut(&mut gameplay.read).unwrap();
        for part in gameplay.pools.iter().flat_map(|pool| &pool.parts) {
            if let Some(slot) = part.template_slot {
                for name in part.template.components.keys() {
                    read.template_members.entry(name.clone()).or_default().push(slot);
                }
            }
        }
        for slots in read.template_members.values_mut() {
            slots.sort_unstable();
        }
        let rules = scene.sequences.iter().any(|sequence| {
            matches!(
                sequence.trigger,
                crate::direction::Trigger::Sensor { .. } | crate::direction::Trigger::Signal { .. }
            ) || sequence
                .cues
                .iter()
                .any(|cue| matches!(cue.action, crate::direction::Action::Gameplay { .. }))
        });
        if rules || !scene.logic_graphs.is_empty()
            || !gameplay.values.is_empty()
            || !gameplay.states.is_empty()
            || scene
                .entities
                .iter()
                .any(|entity| !entity.gameplay.is_default() || entity.npc_guard.is_some()
                    || entity.emits_sensor_events())
        {
            gameplay.enable(scene);
        }
        gameplay
    }

    pub(super) fn enable(&mut self, scene: &Scene) {
        if self.enabled {
            return;
        }
        self.enabled = true;
        let world = Rc::get_mut(&mut self.read).expect("world is not shared during construction");
        let pooled = self
            .pools
            .iter()
            .map(|pool| pool.slots.len() * pool.parts.len())
            .sum::<usize>();
        world
            .objects
            .reserve_exact(scene.entities.len() + pooled + scene.tiles.len());
        world.values.reserve_exact(self.values.len());
        self.commands.reserve_exact(COMMAND_CAPACITY);
        if scene.entities.iter().any(Entity::emits_sensor_events) {
            self.overlaps.reserve_exact(MAX_OVERLAPS);
            self.next_overlaps.reserve_exact(MAX_OVERLAPS);
        }
        if scene.entities.iter().any(|e| e.gameplay.report_contacts) {
            self.contacts.reserve_exact(MAX_OVERLAPS);
            self.next_contacts.reserve_exact(MAX_OVERLAPS);
            self.fixed_contact_ids.reserve_exact(scene.entities.len());
        }
    }

    /// Reports the contacts of `entities` (sorted) for collision callbacks, reserving the
    /// contact buffers if no authored entity reports contacts.
    pub(super) fn listen_for_contacts(&mut self, entities: Vec<Uuid>, scene_entities: usize) {
        self.script_contacts = entities;
        if self.next_contacts.capacity() == 0 {
            self.contacts.reserve_exact(MAX_OVERLAPS);
            self.next_contacts.reserve_exact(MAX_OVERLAPS);
            self.fixed_contact_ids.reserve_exact(scene_entities);
        }
    }

    /// Whether a collision callback listens to the contacts of `entity`.
    pub(super) fn script_contact(&self, entity: Uuid) -> bool {
        self.script_contacts.binary_search(&entity).is_ok()
    }

    /// Reports the contacts of the spawn rows marked in `rows` (by storage slot) while they
    /// are live. Call [`Self::listen_for_contacts`] first so the contact buffers exist.
    pub(super) fn listen_for_contact_rows(&mut self, rows: Vec<bool>) {
        self.script_contact_rows = rows;
    }

    /// Whether a collision callback listens to the contacts of the row in storage `slot`.
    pub(super) fn script_contact_row(&self, slot: usize) -> bool {
        self.script_contact_rows.get(slot).copied().unwrap_or(false)
    }

    pub(super) fn move_progress_to(&mut self, next: &mut Self) {
        std::mem::swap(&mut self.values, &mut next.values);
        std::mem::swap(&mut self.states, &mut next.states);
        next.state_revision = self.state_revision;
        Rc::get_mut(&mut next.read).unwrap().state_revision = None;
        next.next_id = self.next_id;
    }

    pub(super) fn reset_tables(&mut self) {
        self.states.reset_initial_rows();
        self.state_revision = 0;
        Rc::get_mut(&mut self.read).expect("scripts release the read view").state_revision = None;
    }

    pub(super) fn reset_scene(&mut self) {
        self.overlaps.clear();
        self.next_overlaps.clear();
        self.contacts.clear();
        self.next_contacts.clear();
        self.compact_contacts = false;
        self.commands.clear();
        for pool in &mut self.pools {
            pool.slots.fill(None);
            pool.active = 0;
            pool.peak = 0;
            pool.rejections = 0;
        }
    }

    pub(super) fn enabled(&self) -> bool {
        self.enabled
    }

    /// Room in the read view for `rows` more entities, such as reserved spawn rows.
    pub(super) fn reserve_rows(&mut self, rows: usize) {
        let objects = &mut Rc::get_mut(&mut self.read)
            .expect("world is not shared during construction")
            .objects;
        // `reserve_exact` counts from the length, which is 0 here, not from the capacity.
        let capacity = objects.capacity() + rows;
        objects.reserve_exact(capacity - objects.len());
    }

    /// The session's spawn ID counter, shared by sprite pools and prefab spawns.
    pub(super) fn next_id_mut(&mut self) -> &mut u64 {
        &mut self.next_id
    }

    pub(super) fn reports_contacts(&self) -> bool {
        self.next_contacts.capacity() != 0
    }

    pub(super) fn record_contact(&mut self, first: Uuid, second: Uuid) {
        self.queue_contact(first, second, None);
    }

    /// The caller's normal points out of the first shape toward the second.
    pub(super) fn record_surface(
        &mut self,
        first: Uuid,
        second: Uuid,
        mut sample: ContactInfo,
    ) {
        if first > second {
            sample.normal = sample.normal.map(|v| -v);
        }
        // Keep signed zero independent of the solver's collider order.
        sample.normal = sample.normal.map(|v| if v == 0. { 0. } else { v });
        self.queue_contact(first, second, Some(sample));
    }

    fn queue_contact(&mut self, first: Uuid, second: Uuid, contact: Option<ContactInfo>) {
        if first.is_nil() || second.is_nil() || first == second {
            return;
        }
        let pair = [first.min(second), first.max(second)];
        let sample = PendingContact { entities: pair, contact };
        let hits = &mut self.next_contacts;
        if let Some(previous) = hits.last_mut().filter(|hit| hit.entities == pair) {
            previous.merge(&sample);
            return;
        }
        // Several manifolds, a sweep and a resting contact can all refer to one
        // entity pair. Never let those repeats evict an unrelated collision.
        if hits.len() == MAX_OVERLAPS && !self.compact_contacts {
            PendingContact::compact(hits);
            self.compact_contacts = true;
        }
        if !self.compact_contacts {
            hits.push(sample);
        } else {
            match hits.binary_search_by_key(&pair, |hit| hit.entities) {
                Ok(index) => hits[index].merge(&sample),
                Err(index) if hits.len() < MAX_OVERLAPS => hits.insert(index, sample),
                Err(_) => {}
            }
        }
    }

    pub(super) fn publish_contacts(&mut self, events: &mut super::events::TickEvents) {
        if !self.reports_contacts() {
            return;
        }
        if !self.compact_contacts {
            PendingContact::compact(&mut self.next_contacts);
        }
        // Preserve exit-before-entry ordering, including simultaneous replacements.
        for &entities in &self.contacts {
            if self.next_contacts.binary_search_by_key(&entities, |hit| hit.entities).is_err() {
                events.gameplay(Event::Collision { entities, entered: false, contact: None });
            }
        }
        for &PendingContact { entities, contact } in &self.next_contacts {
            if self.contacts.binary_search(&entities).is_err() {
                events.gameplay(Event::Collision { entities, entered: true, contact });
            }
        }
        self.contacts.clear();
        self.contacts.extend(self.next_contacts.iter().map(|hit| hit.entities));
        self.next_contacts.clear();
        self.compact_contacts = false;
    }

    pub(super) fn variable(&self, id: Uuid) -> Option<f64> {
        self.values.get(&id).copied()
    }

    fn spawn(
        &mut self,
        prototype: Uuid,
        position: [f32; 2],
        velocity: [f32; 2],
        authored: &Scene,
        events: &mut super::events::TickEvents,
    ) -> Option<Uuid> {
        let pool = self.pools.iter_mut().find(|pool| pool.prototype == prototype)?;
        let index = if let Some(index) = pool.slots.iter().position(Option::is_none) {
            index
        } else if pool.replace_oldest {
            pool.slots.iter().enumerate().min_by_key(|(_, slot)| slot.unwrap().id)?.0
        } else {
            pool.rejections = pool.rejections.saturating_add(1);
            return None;
        };
        let slot = &mut pool.slots[index];
        let count = pool.parts.len() as u64;
        let id = loop {
            let first = self.next_id.checked_add(1)?;
            self.next_id = self.next_id.checked_add(count)?;
            let start = SPAWNED_PREFIX | u128::from(first);
            let end = SPAWNED_PREFIX | u128::from(self.next_id);
            if !authored.entities.iter().any(|e| (start..=end).contains(&e.id.as_u128())) {
                break Uuid::from_u128(start);
            }
        };
        if let Some(old) = slot {
            events.gameplay(Event::Despawned { entity: old.id });
        } else {
            pool.active += 1;
        }
        *slot = Some(SpriteInstance {
            remaining: pool.lifetime,
            id,
            position,
            velocity,
            travel: [0.; 2],
        });
        pool.peak = pool.peak.max(pool.active);
        Some(id)
    }

    pub(super) fn expire_sprites(&mut self, events: &mut super::events::TickEvents) {
        for pool in self.pools.iter_mut().filter(|p| p.lifetime.is_some()) {
            for slot in &mut pool.slots {
                if let Some(instance) = slot && let Some(left) = &mut instance.remaining {
                    *left -= 1;
                    if *left == 0 {
                        events.gameplay(Event::Despawned { entity: instance.id });
                        *slot = None;
                        pool.active -= 1;
                    }
                }
            }
        }
    }

    pub(super) fn advance(&mut self, dt: f32) {
        for instance in self
            .pools
            .iter_mut()
            .flat_map(|pool| pool.slots.iter_mut().flatten())
        {
            for (axis, (position, velocity)) in instance.position.iter_mut().zip(instance.velocity).enumerate() {
                let start = *position;
                *position = (*position + velocity * dt).clamp(-1_000_000., 1_000_000.);
                instance.travel[axis] = *position - start;
            }
        }
    }

    pub(super) fn prepare_presentation(&self, entities: &mut Vec<Entity>) -> usize {
        let start = entities.len();
        for pool in &self.pools {
            for _ in &pool.slots {
                for part in &pool.parts {
                    let mut node = part.template.clone();
                    node.visual = None;
                    entities.push(node);
                }
            }
        }
        entities.len() - start
    }

    pub(super) fn present(&self, entities: &mut [Entity]) {
        let mut output = entities.iter_mut();
        for pool in &self.pools {
            for &instance in &pool.slots {
                for (index, part) in pool.parts.iter().enumerate() {
                    let entity = output.next().expect("preallocated composition parts");
                    if let Some(instance) = instance {
                        entity.id = Pool::id(instance, index);
                        entity.parent = part.parent.map(|parent| Pool::id(instance, parent));
                        if part.parent.is_none() {
                            entity.transform.position[..2].copy_from_slice(&instance.position);
                        }
                        if entity.visual.is_none() {
                            entity.visual.clone_from(&part.template.visual);
                        }
                    } else {
                        entity.id = Uuid::nil();
                        entity.parent = None;
                        entity.visual = None;
                    }
                }
            }
        }
    }

    pub(super) fn position(&self, id: Uuid) -> Option<[f32; 2]> {
        self.pools.iter().flat_map(Pool::active_parts).find_map(|(_, member, world)| {
            (member == id).then_some([world.w_axis.x, world.w_axis.y])
        })
    }

    fn despawn(&mut self, entity: Uuid) -> Option<Uuid> {
        for pool in &mut self.pools {
            let members = pool.parts.len() as u128;
            if let Some(slot) = pool.slots.iter_mut().find(|slot| slot.is_some_and(|instance| {
                entity.as_u128().checked_sub(instance.id.as_u128()).is_some_and(|index| index < members)
            })) {
                pool.active -= 1;
                return slot.take().map(|instance| instance.id);
            }
        }
        None
    }

    pub(super) fn hash_state(
        &self,
        writer: &mut impl std::io::Write,
    ) -> Result<(), serde_json::Error> {
        serde_json::to_writer(&mut *writer, &(&self.values, self.next_id, &self.overlaps))?;
        for pool in &self.pools {
            serde_json::to_writer(&mut *writer, &(pool.prototype, &pool.slots))?;
        }
        if self.reports_contacts() {
            serde_json::to_writer(&mut *writer, &self.contacts)?;
        }
        if !self.states.is_empty() {
            serde_json::to_writer(&mut *writer, &self.states)?;
        }
        Ok(())
    }
}

impl Runtime {
    /// Returns the current value of a game state cell, or `None` when the address does not exist.
    pub fn game_state(&self, address: crate::game_state::Address) -> Option<crate::game_state::Value> {
        self.gameplay.states.read(address)
    }

    pub(super) fn refresh_state_view(&mut self) {
        let read = Rc::get_mut(&mut self.gameplay.read).expect("scripts release the read view");
        if read.state_revision != Some(self.gameplay.state_revision) {
            read.states.copy_cells_from(&self.gameplay.states);
            read.state_revision = Some(self.gameplay.state_revision);
        }
    }
    /// Returns the current value of a project game variable, or `None` for an unknown id.
    pub fn game_variable(&self, id: Uuid) -> Option<f64> {
        self.gameplay.variable(id)
    }

    /// Validate a development-only batch before staging replacement render resources.
    /// The caller must invoke this between fixed steps, never while recording a replay.
    /// Values are existing variables; no insertion, allocation or world reconstruction occurs.
    pub fn can_apply_development_tuning(&self, changes: &[(Uuid, f64)]) -> bool {
        changes.iter().all(|(id, value)| {
            crate::gameplay::valid_value(*value)
                && self.prepared_worlds().all(|world| world.gameplay.values.contains_key(id))
        })
    }

    /// Apply an already classified development tuning batch at a fixed-step boundary.
    /// Returns false without changing anything when any variable or value is invalid.
    pub fn apply_development_tuning(&mut self, changes: &[(Uuid, f64)]) -> bool {
        if !self.can_apply_development_tuning(changes) {
            return false;
        }
        for (id, value) in changes {
            *self.gameplay.values.get_mut(id).expect("validated variable") = *value;
            for entry in self.session.cached_scenes.iter_mut().flatten() {
                *entry.world.gameplay.values.get_mut(id).expect("validated cached variable") = *value;
            }
            for project in [&mut self.session.router, &mut self.session.room_restart].into_iter().flatten() {
                if let Some(variable) = project.settings.game_variables.get_mut(id) {
                    variable.initial = *value;
                }
            }
        }
        true
    }

    pub(super) fn refresh_gameplay_view(&mut self) {
        if !self.gameplay.enabled {
            return;
        }
        let read = Rc::get_mut(&mut self.gameplay.read).expect("scripts release the read view");
        if let Some(queries) = &mut read.queries {
            queries.clear();
        }
        read.objects.clear();
        read.values.clear();
        read.values
            .extend(self.gameplay.values.iter().map(|(id, value)| (*id, *value)));
        for (handle, transform) in self.transforms.iter() {
            let entity = &self.authored.entities[handle.slot()];
            if entity.id.is_nil() {
                // A reserved spawn row that is not in the world.
                continue;
            }
            let world = physics::parent_matrix(handle, &self.parents, &self.transforms)
                * transform.matrix();
            if let (Some(queries), Some(physics)) = (&mut read.queries, self.physics_v2.as_deref()) {
                queries.push_body(
                    physics, handle.slot(), world, entity.id, entity.gameplay.layer_bit(),
                    self.puzzle.door_open(handle) == Some(true),
                );
            }
            let size = entity.visual.as_ref().map_or([0.; 3], |visual| visual.size);
            let bounds = crate::fields::collider_size(world, size);
            read.objects.push(Object {
                id: entity.id,
                authored_slot: Some(handle.slot()),
                template_slot: None,
                center: world.w_axis.truncate().truncate().to_array(),
                half: [bounds[0] * 0.5, bounds[1] * 0.5],
                layer: entity.gameplay.layer_bit(),
                solid: entity.body.is_some() && self.puzzle.door_open(handle) != Some(true),
                sensor: entity.gameplay.sensor,
            });
        }
        for (part, id, world) in self.gameplay.pools.iter().flat_map(Pool::active_parts) {
            let size = part.template.visual.as_ref().map_or([0.; 3], |visual| visual.size);
            let bounds = crate::fields::collider_size(world, size);
            read.objects.push(Object {
                id,
                authored_slot: None,
                template_slot: part.template_slot,
                center: [world.w_axis.x, world.w_axis.y],
                half: [bounds[0] * 0.5, bounds[1] * 0.5],
                solid: false,
                layer: part.template.gameplay.layer_bit(),
                sensor: part.template.gameplay.sensor,
            });
        }
        for &(center, size, _, _) in &self.tile_colliders {
            if let Some(queries) = &mut read.queries {
                queries.push_tile([center[0], center[1]], [size[0] * 0.5, size[1] * 0.5]);
            }
            read.objects.push(Object {
                id: Uuid::nil(),
                authored_slot: None,
                template_slot: None,
                center: [center[0], center[1]],
                half: [size[0] * 0.5, size[1] * 0.5],
                solid: true,
                layer: 1,
                sensor: None,
            });
        }
    }

    pub(super) fn refresh_gameplay_membership(&mut self) {
        let read = Rc::get_mut(&mut self.gameplay.read).expect("scripts release the read view");
        if read.membership_revision != Some(self.membership_revision) {
            self.components
                .write_world_membership(&mut read.component_members);
            read.membership_revision = Some(self.membership_revision);
        }
    }

    pub(super) fn sample_gameplay_sensors(&mut self, stepped: bool) {
        if self.gameplay.overlaps.capacity() == 0 {
            return;
        }
        self.gameplay.next_overlaps.clear();
        if self.physics_v2.is_some() {
            self.sample_shape_sensors(stepped);
        } else {
            self.sample_box_sensors();
        }
        self.publish_sensor_events();
    }

    fn sample_box_sensors(&mut self) {
        self.refresh_gameplay_view();
        let gameplay = &mut self.gameplay;
        let objects = &gameplay.read.objects;
        'sensors: for sensor in objects.iter().filter(|object| object.sensor.is_some()) {
            let spec = sensor.sensor.unwrap();
            for other in objects {
                if other.id.is_nil() || sensor.id == other.id || spec.mask & other.layer == 0 {
                    continue;
                }
                if sensor.overlaps(*other, spec.size.map(|size| size * 0.5)) {
                    if gameplay.next_overlaps.len() == MAX_OVERLAPS {
                        break 'sensors;
                    }
                    gameplay.next_overlaps.push((sensor.id, other.id));
                }
            }
        }
    }

    fn publish_sensor_events(&mut self) {
        let gameplay = &mut self.gameplay;
        gameplay.next_overlaps.sort_unstable();
        for &(sensor, entity) in &gameplay.overlaps {
            if gameplay
                .next_overlaps
                .binary_search(&(sensor, entity))
                .is_err()
            {
                self.events.gameplay(Event::Sensor {
                    sensor,
                    entity,
                    entered: false,
                });
            }
        }
        for &(sensor, entity) in &gameplay.next_overlaps {
            if gameplay.overlaps.binary_search(&(sensor, entity)).is_err() {
                self.events.gameplay(Event::Sensor {
                    sensor,
                    entity,
                    entered: true,
                });
            }
        }
        if let Some(index) = &mut gameplay.sensors {
            index.publish_crossings(
                &mut self.events, &gameplay.overlaps, gameplay.next_overlaps.len(),
            );
        }
        std::mem::swap(&mut gameplay.overlaps, &mut gameplay.next_overlaps);
    }

    /// Sprite copies become active and return synchronously.
    pub fn sprite_pressure(&self, prototype: Uuid) -> Option<super::PoolPressure> {
        let pool = self.gameplay.pools.iter().find(|p| p.prototype == prototype)?;
        Some(super::PoolPressure {
            prefab: prototype, active: pool.active, reserved: 0,
            returning: 0, peak: pool.peak, rejections: pool.rejections,
        })
    }

    pub(super) fn apply_gameplay_command(&mut self, command: Command) {
        match command {
            Command::ApplyForce { entity, force } => {
                self.apply_force(entity, force);
            }
            Command::ApplyImpulse { entity, impulse } => {
                self.apply_impulse(entity, impulse);
            }
            Command::Spawn {
                prototype,
                offset,
                velocity,
            } if valid_vector(offset, 100_000.) && valid_vector(velocity, 1000.) => {
                let Some(position) = self.entity_position_2d(prototype) else { return };
                if let Some(entity) = self.gameplay.spawn(
                        prototype,
                        [position[0] + offset[0], position[1] + offset[1]],
                        velocity,
                        &self.authored,
                        &mut self.events,
                    )
                {
                    self.events.gameplay(Event::Spawned { prototype, entity });
                } else if let Some(pool) = self.sprite_pressure(prototype) {
                    self.pressure.record(super::CapacityFault {
                        tick: self.telemetry.tick, reason_id: "sprite_capacity", pool: Some(pool), dropped: 1,
                    });
                }
            }
            Command::Despawn { entity } => {
                if let Some(entity) = self.gameplay.despawn(entity) {
                    self.events.gameplay(Event::Despawned { entity });
                } else if let Some(spawner) = self.spawner.as_mut() {
                    spawner.request_despawn(entity);
                }
            }
            Command::SpawnPaidBatch { prefab, count, variable, cost, anchor, offset, rotation, velocity } => {
                let Some(&balance) = self.gameplay.values.get(&variable) else { return };
                let remaining = balance - cost;
                if count == 0 || !valid_value(cost) || cost <= 0. || remaining < 0. || remaining >= balance {
                    return;
                }
                let origin = match anchor {
                    None => [0.; 2],
                    Some(id) => match self.entity_position_2d(id) {
                        Some(position) => position,
                        None => return,
                    },
                };
                let position = [origin[0] + offset[0], origin[1] + offset[1]];
                let Some(spawner) = &self.spawner else { return };
                let mark = spawner.mark(self.gameplay.next_id);
                for _ in 0..count {
                    if self.request_spawn(prefab, position, rotation, (velocity != [0.; 2]).then_some(velocity)).is_none() {
                        self.spawner.as_mut().unwrap().rollback(mark, &mut self.gameplay.next_id);
                        return;
                    }
                }
                *self.gameplay.values.get_mut(&variable).unwrap() = remaining;
            }
            Command::SpawnPrefab {
                prefab,
                anchor,
                offset,
                rotation,
                velocity,
            } if valid_vector(offset, 100_000.)
                && valid_vector(velocity, 1000.)
                && rotation.is_finite()
                && rotation.abs() <= 1000. =>
            {
                let origin = match anchor {
                    None => Some([0.; 2]),
                    Some(anchor) => self.entity_position_2d(anchor),
                };
                // The anchor may belong to an additive scene that has yet to open.
                if let Some(origin) = origin {
                    // A zero velocity keeps the prefab's initial velocity.
                    self.request_spawn(
                        prefab,
                        [origin[0] + offset[0], origin[1] + offset[1]],
                        rotation,
                        (velocity != [0.; 2]).then_some(velocity),
                    );
                }
            }
            Command::SetParent { entity, parent } => self.request_parent(entity, parent),
            Command::SetVariable { variable, value } if valid_value(value) => {
                if let Some(current) = self.gameplay.values.get_mut(&variable) {
                    *current = value;
                }
            }
            Command::AddVariable { variable, delta } if valid_value(delta) => {
                if let Some(current) = self.gameplay.values.get_mut(&variable) {
                    *current = (*current + delta).clamp(-1_000_000_000., 1_000_000_000.);
                }
            }
            Command::InsertStateRow { table, row } => {
                self.gameplay.state_revision += u64::from(self.gameplay.states.insert(table, row).is_some());
            }
            Command::RemoveStateRow { table, row } => {
                self.gameplay.state_revision += u64::from(self.gameplay.states.remove(table, row).is_some());
            }
            Command::WriteState { address, value } => {
                self.gameplay.state_revision += u64::from(self.gameplay.states.write(address, value).is_some());
            }
            Command::EmitSignal { channel } => self.events.gameplay(Event::Signal { channel }),
            Command::EnterScene {
                scene,
                mode: SceneMode::Additive,
            } => {
                self.request_scene_load(scene);
            }
            Command::UnloadScene { scene } => {
                if let Some(spawner) = self.spawner.as_mut() {
                    spawner.request_unload_scene(scene);
                }
            }
            Command::SetPaused { paused } => {
                self.session.paused = paused;
                self.session.pause_touched = true;
            }
            Command::EnterScene { scene, .. }
                if scene != self.authored.id
                    && self.session.pending_scene.is_none()
                    && self.session.router.as_ref().is_some_and(|project| {
                        project.scenes().any(|candidate| candidate.id == scene)
                    }) =>
            {
                self.session.pending_scene = Some((scene, 0.));
            }
            Command::SetTimeScale { scale } => {
                if let Some(milli) = crate::time::quantize_time_scale(scale) {
                    self.time.command_scale(milli);
                }
            }
            Command::StartTimer { timer, target } => {
                if let Some(def) = self.time.def_by_id(timer) {
                    self.time.start_timer(def, target.unwrap_or_default(), 0);
                }
            }
            Command::CancelTimer { timer, target } => {
                if let Some(def) = self.time.def_by_id(timer) {
                    self.time.cancel_timer(def, target.unwrap_or_default());
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        direction::{Action, Cue, Sequence, Trigger, VariableCondition},
        runtime::{Input, checkpoint},
    };

    #[test]
    fn development_tuning_preserves_ticks_position_and_progress_and_rejects_invalid_batch() {
        let mut project = Project::new("Tuning".into(), "starter-2d").unwrap();
        let tuning = Uuid::from_u128(8);
        let score = Uuid::from_u128(9);
        project.settings.game_variables.insert(tuning, Variable { name: "tuning_speed".into(), initial: 4. });
        project.settings.game_variables.insert(score, Variable { name: "score".into(), initial: 0. });
        let mut runtime = Runtime::new(&project).unwrap();
        runtime.prepare_deployment().unwrap();
        let actor = project.scene.entities[0].id;
        for _ in 0..30 {
            runtime.step(1. / 60., Input { move_x: 1., ..Default::default() });
        }
        runtime.gameplay.values.insert(score, 10.);
        let elapsed = runtime.elapsed;
        let position = runtime.entity_position_2d(actor);
        let generation = runtime.scene_generation;
        let hash = checkpoint::state_hash(&runtime).unwrap();
        assert!(!runtime.apply_development_tuning(&[(tuning, 8.), (Uuid::nil(), 1.)]));
        assert!(!runtime.apply_development_tuning(&[(tuning, f64::NAN)]));
        assert_eq!(checkpoint::state_hash(&runtime).unwrap(), hash);
        assert!(runtime.apply_development_tuning(&[(tuning, 8.)]));
        assert_eq!(runtime.game_variable(tuning), Some(8.));
        assert_eq!(runtime.game_variable(score), Some(10.));
        assert_eq!(runtime.scene_generation, generation);
        assert_eq!(runtime.elapsed, elapsed);
        assert_eq!(runtime.entity_position_2d(actor), position);
        runtime.step(1. / 60., Input::default());
        assert!(runtime.elapsed > elapsed);
    }

    #[test]
    fn repeated_manifolds_cannot_spend_the_budget_of_other_entity_pairs() {
        let mut gameplay = Gameplay::default();
        gameplay.listen_for_contacts(Vec::new(), 3);
        let capacity = gameplay.next_contacts.capacity();
        let actor = Uuid::from_u128(1);
        let obstacles = [Uuid::from_u128(2), Uuid::from_u128(3)];
        for i in 0..MAX_OVERLAPS {
            gameplay.record_contact(actor, obstacles[i % 2]);
        }
        gameplay.record_contact(obstacles[0], actor);
        for id in 4..=MAX_OVERLAPS + 2 {
            gameplay.record_contact(Uuid::from_u128(id as u128), actor);
        }
        assert_eq!(gameplay.next_contacts.capacity(), capacity);
        assert_eq!(gameplay.next_contacts.len(), MAX_OVERLAPS);
        for (index, hit) in gameplay.next_contacts.iter().enumerate() {
            assert_eq!(hit.entities, [actor, Uuid::from_u128(index as u128 + 2)]);
        }
        // A stronger sample for an existing pair must still win after saturation.
        // Reversing the collider order must reverse the normal, not the point.
        for (x, impulse) in [(3., 2.), (1., 2.), (0., 1.)] {
            gameplay.record_surface(obstacles[0], actor, ContactInfo {
                point: [x, 1.], normal: [-1., 0.], impulse,
            });
        }
        assert_eq!(gameplay.next_contacts[0].contact, Some(ContactInfo {
            point: [1., 1.], normal: [1., 0.], impulse: 2.,
        }));
        assert_eq!(gameplay.next_contacts.capacity(), capacity);
    }

    fn sequence(trigger: Trigger, commands: Vec<Action>) -> Sequence {
        Sequence {
            id: Uuid::new_v4(),
            name: "Game rule".into(),
            trigger,
            repeat: false,
            condition: None,
            cues: commands
                .into_iter()
                .map(|action| Cue {
                    id: Uuid::new_v4(),
                    tick: 0,
                    action,
                })
                .collect(),
            timing_constraints: Vec::new(),
            clock: Default::default(),
        }
    }

    fn action(command: Command) -> Action {
        Action::Gameplay { command }
    }

    #[test]
    fn post_physics_cues_and_graphs_commit_once_on_the_next_step() {
        use crate::logic_graph::{Graph, Node, Operation, LOCALS};
        let mut project = Project::new("Loads".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        project.settings.physics.version = crate::PhysicsVersion::V2;
        let mut e = Entity::sprite("Load", [0.; 3], [1.; 3], [1.; 4]);
        e.body = Some(crate::Body { gravity: 0., ..Default::default() });
        let entity = e.id;
        project.scene.entities.push(e);
        assert!(!project.has_physics_commands());
        let impulse = Command::ApplyImpulse { entity, impulse: [3., 0.] };
        let force = Command::ApplyForce { entity, force: [0., 120.] };
        for use_graph in [false, true] {
            let mut level = project.clone();
            if use_graph {
                let entry = Uuid::new_v4();
                let end = Uuid::new_v4();
                let node = |id, command, next| Node {
                    id, position: [0; 2], operation: Operation::Command { command },
                    next, otherwise: None,
                };
                level.scene.logic_graphs.push(Graph {
                    id: Uuid::new_v4(), name: "Launch".into(), trigger: Trigger::SceneStarted,
                    repeat: false, entry, clock: Default::default(),
                    locals: [crate::game_state::Value::Number(0.); LOCALS],
                    nodes: vec![node(entry, impulse, Some(end)), node(end, force, None)],
                });
            } else {
                level.scene.sequences.push(sequence(
                    Trigger::SceneStarted, vec![action(impulse), action(force)],
                ));
            }
            assert!(level.has_physics_commands());
            let mut rt = Runtime::new(&level).unwrap();
            let target = rt.entity_handle(entity).unwrap();
            for expected in [[0., 0.], [3., 2.], [3., 2.]] {
                rt.step(1. / 60., Input::default());
                let actual = rt.velocities.get(target).unwrap();
                for axis in 0..2 {
                    assert!((actual[axis] - expected[axis]).abs() < 1e-4, "graph {use_graph}, {actual:?}");
                }
            }
            assert!(rt.diagnostics.is_empty());
            level.settings.physics.version = crate::PhysicsVersion::V1;
            assert!(level.validate().is_err());
            level.settings.physics.version = crate::PhysicsVersion::V2;
            level.scene.entities[0].body.as_mut().unwrap().kind = crate::BodyKind::Kinematic;
            assert!(level.validate().is_err());
        }
    }

    #[test]
    fn collision_masks_filter_both_native_physics_paths() {
        for rapier_props in [false, true] {
            for permitted in [false, true] {
                let mut project = Project::new("Collision masks".into(), "empty").unwrap();
                project.settings.two_dimensional = true;
                project.scene.rapier_props = rapier_props;
                let mut wall = Entity::sprite("Wall", [1., 0., 0.], [0.2, 4., 1.], [1.; 4]);
                wall.body = Some(crate::Body {
                    kind: crate::BodyKind::Static,
                    ..Default::default()
                });
                wall.gameplay.layer = 2;
                let wall_id = wall.id;
                let mut mover = Entity::sprite("Mover", [0.; 3], [0.2, 0.2, 1.], [1.; 4]);
                mover.gameplay.report_contacts = true;
                mover.gameplay.collision_mask = if permitted { 1 << 2 } else { 0 };
                mover.body = Some(crate::Body {
                    gravity: 0.,
                    initial_velocity: [10., 0.],
                    ..Default::default()
                });
                let id = mover.id;
                project.scene.entities.extend([wall, mover]);
                let counter = Uuid::new_v4();
                project.settings.game_variables.insert(
                    counter,
                    Variable {
                        name: "contacts".into(),
                        initial: 0.,
                    },
                );
                project.scene.sequences.push(sequence(
                    Trigger::Collision {
                        entity: id,
                        entered: true,
                    },
                    vec![action(Command::AddVariable {
                        variable: counter,
                        delta: 1.,
                    })],
                ));
                let mut runtime = Runtime::new(&project).unwrap();
                let mut contacts = Vec::new();
                for _ in 0..12 {
                    runtime.step(1. / 60., Input::default());
                    contacts.extend(runtime.events.current().iter().filter_map(
                        |event| match *event {
                            Event::Collision { entities, entered, contact } => {
                                assert_eq!(contact, None, "v1 does not fabricate a contact point");
                                assert!(serde_json::to_value(event).unwrap()["collision"].get("contact").is_none());
                                Some((entities, entered))
                            }
                            _ => None,
                        },
                    ));
                }
                let x = runtime.entity_position_2d(id).unwrap()[0];
                if permitted {
                    assert!(x < 1., "rapier={rapier_props}, x={x}");
                    let pair = [id.min(wall_id), id.max(wall_id)];
                    assert_eq!(contacts, vec![(pair, true)], "rapier={rapier_props}");
                    assert_eq!(runtime.game_variable(counter), Some(1.));
                    let handle = runtime.entity_handle(id).unwrap();
                    runtime.velocities.get_mut(handle).unwrap()[0] = -10.;
                    runtime.step(1. / 60., Input::default());
                    runtime.step(1. / 60., Input::default());
                    assert!(!runtime.gameplay.contacts.contains(&pair));
                } else {
                    assert!(x > 1.5, "rapier={rapier_props}, x={x}");
                    assert!(contacts.is_empty());
                    assert_eq!(runtime.game_variable(counter), Some(0.));
                }
            }
        }
    }

    #[test]
    fn sprite_lifetime_reopens_and_releases_before_reuse_without_stale_ids() {
        let mut project = Project::new("Lifetime".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let mut shot = Entity::sprite("Shot", [0.; 3], [1.; 3], [1.; 4]);
        shot.gameplay.spawn_capacity = 1;
        shot.gameplay.spawn_lifetime_ticks = 2;
        let prototype = shot.id;
        project.scene.entities.push(shot);
        let game = crate::package::GamePackage::new(project);
        let reopened = crate::package::GamePackage::from_json(&game.to_json().unwrap()).unwrap();
        let mut rt = Runtime::new(&reopened.project).unwrap();
        let spawn = Command::Spawn { prototype, offset: [0.; 2], velocity: [0.; 2] };
        rt.apply_gameplay_command(spawn);
        let old = rt.gameplay.pools[0].slots[0].unwrap().id;
        rt.step(1. / 60., Input::default());
        rt.apply_gameplay_command(spawn);
        assert_eq!(rt.sprite_pressure(prototype).unwrap().rejections, 1);
        assert_eq!(rt.capacity_faults().0[0].reason_id, "sprite_capacity");
        assert!(rt.gameplay.position(old).is_some());
        rt.step(1. / 60., Input::default());
        assert_eq!(rt.sprite_pressure(prototype).unwrap().active, 0);
        rt.apply_gameplay_command(spawn);
        assert_ne!(rt.gameplay.pools[0].slots[0].unwrap().id, old);
        rt.apply_gameplay_command(Command::Despawn { entity: old });
        assert_eq!(rt.sprite_pressure(prototype).unwrap().active, 1);
    }

    #[test]
    fn effects_recycle_by_serial_not_slot_and_refuse_sensor_layers() {
        let mut project = Project::new("Effects".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let mut fx = Entity::sprite("FX", [0.; 3], [1.; 3], [1.; 4]);
        fx.gameplay.spawn_capacity = 2;
        fx.gameplay.replace_oldest_effect = true;
        let prototype = fx.id;
        project.scene.entities.push(fx);
        let mut rt = Runtime::new(&project).unwrap();
        let spawn = Command::Spawn { prototype, offset: [0.; 2], velocity: [0.; 2] };
        rt.apply_gameplay_command(spawn);
        rt.apply_gameplay_command(spawn);
        let first = rt.gameplay.pools[0].slots[0].unwrap().id;
        let second = rt.gameplay.pools[0].slots[1].unwrap().id;
        rt.apply_gameplay_command(Command::Despawn { entity: first });
        rt.apply_gameplay_command(spawn);
        let third = rt.gameplay.pools[0].slots[0].unwrap().id;
        rt.apply_gameplay_command(spawn);
        assert!(rt.gameplay.position(second).is_none());
        assert!(rt.gameplay.position(third).is_some());
        let pressure = rt.sprite_pressure(prototype).unwrap();
        assert_eq!((pressure.active, pressure.peak, pressure.rejections), (2, 2, 0));
        let mut sensor = Entity::empty("Target", [0.; 3]);
        sensor.gameplay.sensor = Some(Sensor { size: [1.; 2], mask: 1 });
        project.scene.entities.push(sensor);
        assert!(project.validate().unwrap_err().contains("visual effects"));
    }

    #[test]
    fn repeated_effect_expiry_reuses_slots_in_order_and_preserves_a_live_building() {
        let mut project = Project::new("Expiry".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let mut building = Entity::sprite("Tower", [0.; 3], [1.; 3], [1.; 4]);
        building.gameplay.spawn_capacity = 1;
        let mut effect = Entity::sprite("Flash", [0.; 3], [1.; 3], [1.; 4]);
        effect.gameplay.spawn_capacity = 2;
        effect.gameplay.spawn_lifetime_ticks = 1;
        effect.gameplay.replace_oldest_effect = true;
        let spawn = |prototype| Command::Spawn { prototype, offset: [0.; 2], velocity: [0.; 2] };
        let tower = spawn(building.id);
        let flash = spawn(effect.id);
        let (building_id, effect_id) = (building.id, effect.id);
        project.scene.entities.extend([building, effect]);
        let run = || {
            let mut rt = Runtime::new(&project).unwrap();
            rt.prepare_deployment().unwrap();
            let slot = |rt: &Runtime, prototype, index: usize| {
                let pool = rt.gameplay.pools.iter().find(|p| p.prototype == prototype).unwrap();
                pool.slots[index].unwrap().id
            };
            rt.apply_gameplay_command(tower);
            let retained = slot(&rt, building_id, 0);
            for _ in 0..4 {
                rt.apply_gameplay_command(tower);
                rt.apply_gameplay_command(flash);
                let first = slot(&rt, effect_id, 0);
                rt.apply_gameplay_command(flash);
                let second = slot(&rt, effect_id, 1);
                rt.apply_gameplay_command(flash);
                assert_ne!(slot(&rt, effect_id, 0), first);
                assert_eq!(slot(&rt, effect_id, 1), second);
                rt.step(1. / 60., Input::default());
                assert_eq!(rt.sprite_pressure(effect_id).unwrap().active, 0);
                assert_eq!(slot(&rt, building_id, 0), retained);
            }
            assert_eq!(rt.sprite_pressure(building_id).unwrap().rejections, 4);
            crate::runtime::checkpoint::state_hash(&rt).unwrap()
        };
        assert_eq!(run(), run());
    }

    #[test]
    fn sensor_rule_releases_a_sprite_and_preserves_progress_across_scene_save() {
        let mut project = Project::new("Game rules".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        project.settings.save_game_progress = true;
        let counter = Uuid::new_v4();
        project.settings.game_variables.insert(
            counter,
            Variable {
                name: "score".into(),
                initial: 0.,
            },
        );
        let mut prototype = Entity::sprite("Ball", [0.; 3], [0.5, 0.5, 1.], [1.; 4]);
        prototype.gameplay = EntitySettings {
            layer: 1,
            spawn_capacity: 1,
            ..Default::default()
        };
        let mut sensor = Entity::empty("Target", [2., 0., 0.]);
        sensor.gameplay.sensor = Some(Sensor {
            size: [1.; 2],
            mask: 2,
        });
        let (prototype_id, sensor_id) = (prototype.id, sensor.id);
        project.scene.entities.extend([prototype, sensor]);
        let mut next = Project::new("Next".into(), "empty").unwrap().scene;
        next.name = "Next room".into();
        let next_id = next.id;
        project.flow.start = Some(project.scene.id);
        project.flow.scenes.push(next);
        project.scene.sequences.push(sequence(
            Trigger::ActionPressed {
                action: "jump".into(),
            },
            vec![action(Command::Spawn {
                prototype: prototype_id,
                offset: [0.; 2],
                velocity: [60., 0.],
            })],
        ));
        project.scene.sequences.push(sequence(
            Trigger::Sensor {
                entity: sensor_id,
                entered: true,
            },
            vec![
                Action::DespawnSensorTarget,
                action(Command::AddVariable {
                    variable: counter,
                    delta: 1.,
                }),
                action(Command::EmitSignal { channel: 5 }),
            ],
        ));
        let mut transition = sequence(
            Trigger::Signal { channel: 5 },
            vec![action(Command::EnterScene {
                scene: next_id,
                mode: SceneMode::Replace,
            })],
        );
        transition.condition = Some(VariableCondition {
            variable: counter,
            minimum: 1.,
            below: false,
        });
        project.scene.sequences.push(transition);

        let game = crate::package::GamePackage::new(project);
        let rebuilt = crate::package::GamePackage::from_json(&game.to_json().unwrap()).unwrap();
        let project = rebuilt.project;
        let mut runtime = Runtime::new(&project).unwrap();
        runtime.prepare_deployment().unwrap();
        let view = crate::camera::View::default();
        let mut frame = super::super::PresentationFrame::default();
        let visible = |scene: &Scene| {
            scene
                .entities
                .iter()
                .filter(|entity| entity.visual.is_some())
                .count()
        };
        assert_eq!(visible(frame.update(&runtime, &view)), 1);
        let dt = 1. / 60.;
        runtime.step(
            dt,
            Input {
                jump: true,
                ..Default::default()
            },
        );
        assert_eq!(visible(frame.update(&runtime, &view)), 2);
        runtime.step(dt, Input::default());
        runtime.step(dt, Input::default());
        assert!(runtime.events.current().iter().any(|event| matches!(event, Event::Sensor { sensor, entered: true, .. } if *sensor == sensor_id)));
        assert_eq!(visible(frame.update(&runtime, &view)), 1);
        runtime.step(dt, Input::default());
        assert!(runtime.events.current().iter().any(|event| matches!(event, Event::Sensor { sensor, entered: false, .. } if *sensor == sensor_id)));
        runtime.step(dt, Input::default());
        assert_eq!(runtime.active_scene().id, next_id);
        assert_eq!(runtime.game_variable(counter), Some(1.));

        let game_id = checkpoint::game_id(&project).unwrap();
        let mut encoder = checkpoint::Encoder::new(&project);
        let bytes = encoder
            .encode(&game_id, 1, &checkpoint::Trace::default(), &runtime)
            .unwrap();
        let (_, _, restored) = checkpoint::restore(&project, &game_id, bytes).unwrap();
        assert_eq!(restored.active_scene().id, next_id);
        assert_eq!(restored.game_variable(counter), Some(1.));
    }

    #[test]
    fn successful_wasm_commands_share_the_world_view_and_failed_callbacks_discard_writes() {
        use base64::Engine as _;
        let mut project = Project::new("Game SDK".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let variable = Uuid::new_v4();
        let target = Entity::empty("Point", [2., 3., 0.]);
        let mut actor = Entity::empty("Actor", [0.; 3]);
        let mut bad = Entity::empty("Bad script", [0.; 3]);
        let target_id = target.id;
        project.settings.game_variables.insert(
            variable,
            Variable {
                name: "state".into(),
                initial: 0.,
            },
        );
        let halves = |id: Uuid| (id.as_u128() as u64, (id.as_u128() >> 64) as u64);
        let (var_low, var_high) = halves(variable);
        let (target_low, target_high) = halves(target_id);
        let script = |tail: &str| {
            format!(
                r#"(module
            (import "mir_v1" "game_position" (func $pos (param i64 i64 i32) (result f32)))
            (import "mir_v1" "game_set_variable" (func $set (param i64 i64 f64)))
            (func (export "mir_fixed_update") (param f32 f32 f32 i32)
                (call $set (i64.const {var_low}) (i64.const {var_high})
                    (f64.promote_f32 (call $pos (i64.const {target_low}) (i64.const {target_high}) (i32.const 0))))
                {tail}))"#
            )
        };
        for (entity, path, tail) in [
            (&mut actor, "scripts/world.rs", ""),
            (&mut bad, "scripts/trap.rs", "unreachable"),
        ] {
            entity.script = Some(path.into());
            project
                .scripts
                .insert(path.into(), "pub fn on_fixed_update() {}".into());
            project.rust_modules.insert(
                path.into(),
                base64::engine::general_purpose::STANDARD
                    .encode(wat::parse_str(script(tail)).unwrap()),
            );
        }
        project.scene.entities.extend([target, actor, bad]);
        let mut runtime = Runtime::new(&project).unwrap();
        runtime.step(1. / 60., Input::default());
        assert_eq!(runtime.game_variable(variable), Some(2.));
        assert_eq!(runtime.diagnostics.len(), 1);
        assert_eq!(runtime.diagnostics[0].file, "scripts/trap.rs");
    }
}
