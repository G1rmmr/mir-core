//! Refit a sensor-only broad phase to final ECS poses. Physics colliders are
//! shared with Rapier; standalone gameplay boxes never enter the rigid solver.
//! Unlike contact pairs, directed triggers may also see fixed and bodyless
//! objects, so the solver's contact graph alone cannot provide these events.
use super::{Entity, EntitySettings, MAX_OVERLAPS, Pool, Runtime, Uuid, physics};
use crate::{fields::collider_size, runtime::rapier::world::PhysicsV2};
use glam::Mat4;
use rapier2d::{
    parry::{
        bounding_volume::Aabb,
        partitioning::{Bvh, BvhBuildStrategy},
    },
    prelude::{Collider, ColliderBuilder, Pose, Vector},
};

#[cfg(test)]
mod tests;

enum Binding {
    Row(usize),
    Sprite {
        pool: usize,
        instance: usize,
        part: usize,
    },
}

fn swept_bounds(mut bounds: Aabb, travel: Option<Vector>) -> Aabb {
    if let Some(delta) = travel {
        bounds.mins -= delta.max(Vector::ZERO);
        bounds.maxs -= delta.min(Vector::ZERO);
    }
    bounds
}

struct Region {
    binding: Binding,
    // None uses all parts of the owner's authored physics shape.
    volume: Option<Collider>,
    settings: EntitySettings,
    id: Uuid,
    world: Mat4,
    travel: Option<Vector>,
}

impl Region {
    fn new(binding: Binding, entity: &Entity) -> Self {
        let volume = entity
            .gameplay
            .sensor
            .filter(|_| entity.collider.is_none())
            .map(|s| {
                ColliderBuilder::cuboid(s.size[0] * 0.5, s.size[1] * 0.5)
                    .sensor(true)
                    .build()
            });
        Self {
            binding,
            volume,
            settings: entity.gameplay,
            id: Uuid::nil(),
            world: Mat4::IDENTITY,
            travel: None,
        }
    }

    fn update(&mut self, rt: &Runtime, physics: &PhysicsV2, stepped: bool) -> Aabb {
        self.id = Uuid::nil();
        let empty = Aabb::new(Vector::ZERO, Vector::ZERO);
        let (slot, id, pose) = match self.binding {
            Binding::Row(slot) => {
                let id = rt.authored.entities[slot].id;
                let handle = rt.row_handles[slot];
                if id.is_nil() || rt.puzzle.door_open(handle) == Some(true) {
                    return empty;
                }
                let world = physics::parent_matrix(handle, &rt.parents, &rt.transforms)
                    * rt.transforms.get(handle).unwrap().matrix();
                (Some(slot), id, world)
            }
            Binding::Sprite {
                pool,
                instance,
                part,
            } => {
                let pool = &rt.gameplay.pools[pool];
                let Some(active) = pool.slots[instance] else {
                    return empty;
                };
                let pos =
                    Mat4::from_translation(glam::vec3(active.position[0], active.position[1], 0.));
                (
                    None,
                    Pool::id(active, part),
                    pos * pool.parts[part].relative,
                )
            }
        };
        self.world = pose;
        self.id = id;
        self.travel = match self.binding {
            _ if !stepped => None,
            Binding::Row(row) => {
                physics.translation_since_step(rt.row_handles[row], pose, &rt.contacts)
            }
            Binding::Sprite { pool, instance, .. } => rt.gameplay.pools[pool].slots[instance]
                .map(|active| Vector::from_array(active.travel)),
        };
        let bounds = if let Some(volume) = &mut self.volume {
            volume.set_position(Pose::new(Vector::new(pose.w_axis.x, pose.w_axis.y), 0.));
            volume.compute_aabb()
        } else {
            physics.query_bounds((slot, pose, [0.; 2])).unwrap_or(empty)
        };
        swept_bounds(bounds, self.travel)
    }
}

pub(super) struct SensorIndex {
    tree: Bvh,
    regions: Vec<Region>,
    crossings: Vec<(Uuid, Uuid)>,
}

enum SensorTarget<'a> {
    Row { slot: usize, entity: &'a Entity },
    Sprite { id: Uuid, template: &'a Entity },
}

impl SensorIndex {
    /// A complete passage between samples has no persistent overlap. Publish
    /// its paired edges on the same tick and never split a pair at the budget.
    pub(super) fn publish_crossings(
        &mut self,
        events: &mut crate::runtime::events::TickEvents,
        previous: &[(Uuid, Uuid)],
        current_count: usize,
    ) {
        let room = (2 * MAX_OVERLAPS - previous.len() - current_count) / 2;
        self.crossings.sort_unstable();
        for &(sensor, entity) in self
            .crossings
            .iter()
            .filter(|pair| previous.binary_search(pair).is_err())
            .take(room)
        {
            for entered in [true, false] {
                events.gameplay(super::Event::Sensor {
                    sensor,
                    entity,
                    entered,
                });
            }
        }
        self.crossings.clear();
    }

    fn sample(
        &mut self,
        physics: &PhysicsV2,
        target: SensorTarget<'_>,
        world: Mat4,
        travel: Option<Vector>,
        pairs: &mut Vec<(Uuid, Uuid)>,
    ) {
        let (slot, entity, id) = match target {
            SensorTarget::Row { slot, entity } => (Some(slot), entity, entity.id),
            SensorTarget::Sprite { id, template } => (None, template, id),
        };
        let size = entity.visual.as_ref().map_or([0.; 3], |v| v.size);
        let half = collider_size(world, size).map(|v| v * 0.5);
        let target = (slot, world, half);
        let Some(bounds) = physics.query_bounds(target) else {
            return;
        };
        let bounds = swept_bounds(bounds, travel);
        for index in self.tree.intersect_aabb(&bounds) {
            let region = &self.regions[index as usize];
            if region.id.is_nil() || region.id == id {
                continue;
            }
            // Gameplay triggers have an independent, one-way layer filter.
            // A bare physics sensor follows both bodies' collision groups.
            let matches = if let Some(trigger) = region.settings.sensor {
                trigger.mask & entity.gameplay.layer_bit() != 0
            } else {
                entity.body.is_some() && region.settings.collides_with(entity.gameplay)
            };
            if !matches {
                continue;
            }
            let overlaps = if let Some(volume) = &region.volume {
                physics.intersects_sensor(volume.position(), volume, target)
            } else if let Binding::Row(row) = region.binding {
                physics.intersects_shapes((Some(row), region.world, [0.; 2]), target)
            } else {
                false
            };
            if overlaps {
                // One leaf per sensor, not per part: a compound pair occupies
                // just one entry even if several of its parts touch.
                pairs.push((region.id, id));
                if pairs.len() == MAX_OVERLAPS {
                    break;
                }
            } else if self.crossings.len() < MAX_OVERLAPS
                && let Some((other, source)) = travel.zip(region.travel)
                && other != source
            {
                let owner = match region.binding {
                    Binding::Row(row) => Some(row),
                    Binding::Sprite { .. } => None,
                };
                if physics.swept_sensor(
                    (owner, region.world, [0.; 2]),
                    region.volume.as_ref(),
                    target,
                    (other - source).to_array(),
                ) {
                    self.crossings.push((region.id, id));
                }
            }
        }
    }
}

impl Runtime {
    pub(in crate::runtime) fn prepare_shape_sensors(&mut self) {
        let mut regions = Vec::new();
        for (slot, entity) in self.authored.entities.iter().enumerate() {
            if entity.emits_sensor_events() {
                regions.push(Region::new(Binding::Row(slot), entity));
            }
        }
        for (pool, sprites) in self.gameplay.pools.iter().enumerate() {
            for (part, member) in sprites.parts.iter().enumerate() {
                if member.template.emits_sensor_events() {
                    for instance in 0..sprites.slots.len() {
                        regions.push(Region::new(
                            Binding::Sprite {
                                pool,
                                instance,
                                part,
                            },
                            &member.template,
                        ));
                    }
                }
            }
        }
        if regions.is_empty() {
            return;
        }
        let physics = self.physics_v2.as_deref().unwrap();
        let leaves: Vec<_> = regions
            .iter_mut()
            .map(|r| r.update(self, physics, false))
            .collect();
        let tree = Bvh::from_leaves(BvhBuildStrategy::Binned, &leaves);
        self.gameplay.sensors = Some(SensorIndex {
            tree,
            regions,
            crossings: Vec::with_capacity(MAX_OVERLAPS),
        });
        // Reserved prefab rows may introduce the first sensor after Gameplay::new.
        self.gameplay.overlaps.reserve_exact(MAX_OVERLAPS);
        self.gameplay.next_overlaps.reserve_exact(MAX_OVERLAPS);
    }

    pub(super) fn sample_shape_sensors(&mut self, stepped: bool) {
        let Some(mut sensors) = self.gameplay.sensors.take() else {
            return;
        };
        let physics = self.physics_v2.as_deref().unwrap();
        for (i, region) in sensors.regions.iter_mut().enumerate() {
            let bounds = region.update(self, physics, stepped);
            sensors
                .tree
                .update_partially_if_present(bounds, i as u32, 0.);
        }
        sensors.tree.refit_without_opt();
        let pairs = &mut self.gameplay.next_overlaps;
        for (handle, transform) in self.transforms.iter() {
            if pairs.len() == MAX_OVERLAPS {
                break;
            }
            let entity = &self.authored.entities[handle.slot()];
            if entity.id.is_nil() || self.puzzle.door_open(handle) == Some(true) {
                continue;
            }
            let world = physics::parent_matrix(handle, &self.parents, &self.transforms)
                * transform.matrix();
            let travel = if stepped {
                physics.translation_since_step(handle, world, &self.contacts)
            } else {
                None
            };
            sensors.sample(
                physics,
                SensorTarget::Row {
                    slot: handle.slot(),
                    entity,
                },
                world,
                travel,
                pairs,
            );
        }
        for (part, id, world, delta) in self.gameplay.pools.iter().flat_map(Pool::active_motion) {
            if pairs.len() == MAX_OVERLAPS {
                break;
            }
            let travel = stepped.then(|| Vector::from_array(delta));
            sensors.sample(
                physics,
                SensorTarget::Sprite {
                    id,
                    template: &part.template,
                },
                world,
                travel,
                pairs,
            );
        }
        self.gameplay.sensors = Some(sensors);
    }
}
