//! Rapier handles angular dynamics and contact between non-character props.
use super::{EntityId, Runtime, physics::parent_matrix};
use crate::BodyKind;
use rapier2d::prelude::*;

#[cfg(not(target_arch = "wasm32"))]
mod executor;
pub(super) mod world;

/// What [`prepare_world`] reserves storage for.
#[derive(Clone, Copy)]
#[cfg_attr(not(feature = "zero-alloc"), allow(dead_code))]
pub(super) enum Preparation {
    /// A prop world (physics v1): candidate pairs of its cuboids.
    Pairs(usize),
    /// A physics v2 world: candidate pairs, colliders that start disabled, the moving
    /// bodies, which may all end up in one island, and the broad-phase neighbours one
    /// collider may have.
    Counts {
        pairs: usize,
        disabled: usize,
        bodies: usize,
        neighbors: usize,
    },
}

struct Fixed {
    entity: EntityId,
    collider: ColliderHandle,
}

struct Moving {
    entity: EntityId,
    body: RigidBodyHandle,
    collider: ColliderHandle,
    push_speed: Option<f32>,
}

pub(super) struct Props {
    world: Option<Box<PhysicsWorld>>,
    /// The world as prepared at load, which a rewind copies back in place.
    #[cfg(feature = "zero-alloc")]
    fresh: Option<Box<PhysicsWorldSnapshot>>,
    #[cfg(not(target_arch = "wasm32"))]
    executor: Option<executor::Executor>,
    fixed: Vec<Fixed>,
    moving: Vec<Moving>,
    drives: Vec<bool>,
}

/// The angle of the direction `(x, y)`, the same on every platform.
///
/// `f32::atan2` calls the system math library, which rounds some inputs to a
/// different f32 on GitHub's Ubuntu runners than on macOS, Windows or other Linux
/// machines. The angle feeds body poses and checkpoint hashes, so a replay would
/// end differently. The engine's own f64 atan2 rounded once to f32 does not vary.
pub(super) fn angle_of(y: f32, x: f32) -> f32 {
    crate::time::atan2(f64::from(y), f64::from(x)) as f32
}

fn coordinates(matrix: glam::Mat4) -> (Vector, f32) {
    (
        Vector::new(matrix.w_axis.x, matrix.w_axis.y),
        angle_of(matrix.x_axis.y, matrix.x_axis.x),
    )
}

fn shape(matrix: glam::Mat4, size: [f32; 3], restitution: f32, friction: f32) -> ColliderBuilder {
    let half_x = (matrix.x_axis.truncate().length() * size[0] * 0.5).max(0.0001);
    let half_y = (matrix.y_axis.truncate().length() * size[1] * 0.5).max(0.0001);
    ColliderBuilder::cuboid(half_x, half_y)
        .restitution(restitution)
        .friction(friction)
        .restitution_combine_rule(CoefficientCombineRule::Max)
        .friction_combine_rule(CoefficientCombineRule::Max)
}

impl Props {
    pub(super) fn owns(&self, entity: EntityId) -> bool {
        self.drives[entity.slot()]
    }

    pub(super) fn sweep(
        &self,
        position: glam::Vec3,
        half: [f32; 2],
        axis: usize,
        end: &mut f32,
        groups: InteractionGroups,
    ) -> Option<usize> {
        let cross = 1 - axis;
        let from = position[axis];
        let positive = *end > from;
        if *end == from {
            return None;
        }
        let world = self.world.as_ref().expect("Rapier world is available");
        let mut hit = None;
        for (index, moving) in self.moving.iter().enumerate() {
            let collider = &world.colliders[moving.collider];
            if !groups.test(collider.collision_groups()) {
                continue;
            }
            let bounds = collider.compute_aabb();
            if position[cross] + half[cross] <= bounds.mins[cross] + 0.001
                || position[cross] - half[cross] >= bounds.maxs[cross] - 0.001
            {
                continue;
            }
            let center = (bounds.mins[axis] + bounds.maxs[axis]) * 0.5;
            let limit = if positive && from <= center {
                bounds.mins[axis] - half[axis]
            } else if !positive && from >= center {
                bounds.maxs[axis] + half[axis]
            } else {
                continue;
            };
            if (positive && *end > limit) || (!positive && *end < limit) {
                *end = limit;
                hit = Some(index);
            }
        }
        hit
    }

    pub(super) fn push(&mut self, index: usize, speed: f32) {
        self.moving[index].push_speed = Some(speed);
    }

    pub(super) fn entity(&self, index: usize) -> EntityId {
        self.moving[index].entity
    }
}

impl Runtime {
    pub(super) fn prepare_rapier(&mut self) {
        if !self.authored.rapier_props {
            return;
        }
        let mut world = PhysicsWorld::new();
        world.gravity = -Vector::Y;
        let matrix = |entity| {
            parent_matrix(entity, &self.parents, &self.transforms)
                * self
                    .transforms
                    .get(entity)
                    .expect("placed collider")
                    .matrix()
        };
        let mut fixed = Vec::with_capacity(self.fixed.len());
        for body in &self.fixed {
            let matrix = matrix(body.handle);
            let (center, angle) = coordinates(matrix);
            let collider = world.insert_collider(
                shape(matrix, body.size, body.restitution, body.friction)
                    .collision_groups(self.authored.entities[body.handle.slot()].gameplay.collision_groups())
                    .user_data(self.authored.entities[body.handle.slot()].id.as_u128())
                    .translation(center)
                    .rotation(angle),
                None,
            );
            fixed.push(Fixed {
                entity: body.handle,
                collider,
            });
        }
        for &(center, size, restitution, friction) in &self.tile_colliders {
            world.insert_collider(
                ColliderBuilder::cuboid(size[0] * 0.5, size[1] * 0.5)
                    .collision_groups(crate::gameplay::EntitySettings::default().collision_groups())
                    .translation(Vector::new(center[0], center[1]))
                    .restitution(restitution)
                    .friction(friction),
                None,
            );
        }
        let mut drives = vec![false; self.authored.entities.len()];
        let mut moving = Vec::with_capacity(self.moving.len());
        for entry in &self.moving {
            let entity = entry.handle;
            let source = &self.authored.entities[entity.slot()];
            let (Some(body), Some(size)) = (&entry.body, entry.size) else {
                continue;
            };
            if body.kind != BodyKind::Dynamic
                || source.player_controller.is_some()
                || source.goal_rule().is_some()
            {
                continue;
            }
            let matrix = matrix(entity);
            let (center, angle) = coordinates(matrix);
            let (body_handle, collider) = world.insert(
                RigidBodyBuilder::dynamic()
                    .translation(center)
                    .rotation(angle)
                    .gravity_scale(body.gravity)
                    .linvel(Vector::from_array(body.initial_velocity))
                    .angvel(body.angular_velocity.to_radians())
                    .linear_damping(body.linear_damping)
                    .ccd_enabled(true),
                shape(matrix, size, body.restitution, body.friction)
                    .collision_groups(source.gameplay.collision_groups())
                    .user_data(source.id.as_u128()),
            );
            drives[entity.slot()] = true;
            moving.push(Moving {
                entity,
                body: body_handle,
                collider,
                push_speed: None,
            });
        }
        if !moving.is_empty() {
            let count = moving.len();
            let pairs = count
                .saturating_mul(world.colliders.len() - count)
                .saturating_add(count.saturating_mul(count - 1) / 2);
            let pairs = pairs.min(count.saturating_mul(8));
            let mut props = Props {
                world: Some(Box::new(world)),
                #[cfg(feature = "zero-alloc")]
                fresh: None,
                #[cfg(not(target_arch = "wasm32"))]
                executor: executor::Executor::new(),
                fixed,
                moving,
                drives,
            };
            props.prepare(pairs);
            #[cfg(feature = "zero-alloc")]
            {
                props.fresh = Some(Box::new(
                    props
                        .world
                        .as_ref()
                        .expect("Rapier world is available")
                        .snapshot(),
                ));
            }
            self.rapier = Some(Box::new(props));
        }
    }

    /// Returns the Rapier props to their state after [`Runtime::prepare_rapier`], for a
    /// rewind. With the `zero-alloc` feature the vendored Rapier copies the load-time
    /// snapshot back into the world's own buffers, so this does not allocate and the world
    /// then steps exactly as the freshly prepared one (same handles, contact order and
    /// broad-phase schedule). Without it the world is built again.
    pub(super) fn rewind_rapier(&mut self) {
        #[cfg(feature = "zero-alloc")]
        {
            // A scene without dynamic props prepared no world at load, and still has none.
            if let Some(props) = &mut self.rapier {
                props
                    .world
                    .as_mut()
                    .expect("Rapier world is available")
                    .restore(
                        props
                            .fresh
                            .as_ref()
                            .expect("prepared Rapier world has a snapshot"),
                    );
                for moving in &mut props.moving {
                    moving.push_speed = None;
                }
            }
        }
        #[cfg(not(feature = "zero-alloc"))]
        self.prepare_rapier();
    }

    pub(super) fn step_rapier(&mut self, dt: f32) {
        let Some(physics) = &mut self.rapier else {
            return;
        };
        let world = physics.world.as_mut().expect("Rapier world is available");
        for fixed in &physics.fixed {
            let matrix = parent_matrix(fixed.entity, &self.parents, &self.transforms)
                * self.transforms.get(fixed.entity).unwrap().matrix();
            let (center, angle) = coordinates(matrix);
            let collider = &world.colliders[fixed.collider];
            let enabled = self.puzzle.door_open(fixed.entity) != Some(true);
            let rotation = Rotation::from_angle(angle);
            if collider.is_enabled() != enabled
                || collider.translation() != center
                || collider.rotation() != rotation
            {
                let collider = &mut world.colliders[fixed.collider];
                collider.set_enabled(enabled);
                collider.set_translation(center);
                collider.set_rotation(rotation);
            }
        }
        for moving in &mut physics.moving {
            let matrix = parent_matrix(moving.entity, &self.parents, &self.transforms)
                * self.transforms.get(moving.entity).unwrap().matrix();
            let (center, _) = coordinates(matrix);
            let body = &world.bodies[moving.body];
            let position_changed = (body.translation() - center).length_squared() > 1e-10;
            let mut velocity = Vector::from_array(*self.velocities.get(moving.entity).unwrap());
            if let Some(speed) = moving.push_speed.take() {
                velocity.x = speed;
            }
            let velocity_changed = body.linvel() != velocity;
            if position_changed {
                let body = &mut world.bodies[moving.body];
                body.set_translation(center, true);
            }
            if velocity_changed {
                let body = &mut world.bodies[moving.body];
                body.set_linvel(velocity, true);
            }
        }
        world.integration_parameters.dt = dt;
        physics.step();
        let world = physics.world.as_ref().expect("Rapier world is available");
        if self.gameplay.reports_contacts() {
            for pair in world.contact_pairs().filter(|pair| pair.has_any_active_contact()) {
                let [first, second] = [pair.collider1, pair.collider2]
                    .map(|handle| uuid::Uuid::from_u128(world.colliders[handle].user_data));
                if !first.is_nil() && !second.is_nil() && [first, second].into_iter().any(|id| {
                    self.entity_index.get(&id).is_some_and(|handle| self.authored.entities[handle.slot()].gameplay.report_contacts)
                        || self.gameplay.script_contact(id)
                }) {
                    self.gameplay.record_contact(first, second);
                }
            }
        }
        for moving in &physics.moving {
            let body = &world.bodies[moving.body];
            let ancestor = parent_matrix(moving.entity, &self.parents, &self.transforms);
            let transform = self.transforms.get_mut(moving.entity).unwrap();
            let relative = ancestor.inverse().transform_point3(glam::Vec3::new(
                body.translation().x,
                body.translation().y,
                ancestor.transform_point3(transform.position.into()).z,
            ));
            transform.position = relative.to_array();
            let parent_angle = angle_of(ancestor.x_axis.y, ancestor.x_axis.x);
            transform.rotation =
                glam::Quat::from_rotation_z(body.rotation().angle() - parent_angle).to_array();
            *self.velocities.get_mut(moving.entity).unwrap() = body.linvel().to_array();
        }
    }
}

impl Props {
    fn prepare(&mut self, pairs: usize) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(executor) = &mut self.executor {
            executor.run(&mut self.world, executor::Operation::Prepare(Preparation::Pairs(pairs)));
            return;
        }
        prepare_world(
            self.world.as_mut().expect("Rapier world is available"),
            Preparation::Pairs(pairs),
        );
    }

    fn step(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(executor) = &mut self.executor {
            executor.run(&mut self.world, executor::Operation::Step);
            return;
        }
        self.world
            .as_mut()
            .expect("Rapier world is available")
            .step();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Body, Entity, Project, runtime::Input};

    #[test]
    fn rapier_props_collide_with_each_other() {
        let mut project = Project::new("Prop collision".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        project.scene.rapier_props = true;
        for (position, velocity) in [(-1., 3.), (1., -3.)] {
            let mut prop = Entity::sprite("Crate", [position, 0., 0.], [1.; 3], [1.; 4]);
            prop.body = Some(Body {
                gravity: 0.,
                restitution: 1.,
                initial_velocity: [velocity, 0.],
                ..Default::default()
            });
            project.scene.entities.push(prop);
        }
        let mut runtime = Runtime::new(&project).unwrap();
        let [left, right] = [0, 1].map(|i| runtime.entity_handle(project.scene.entities[i].id).unwrap());
        let mut closest = f32::INFINITY;
        let mut contact = false;
        for _ in 0..30 {
            runtime.step(1. / 60., Input::default());
            let gap = runtime.transforms.get(right).unwrap().position[0]
                - runtime.transforms.get(left).unwrap().position[0];
            assert!(gap > 0.95, "crates passed through each other: {gap}");
            closest = closest.min(gap);
            let props = runtime.rapier.as_ref().unwrap();
            contact |= props.world.as_ref().unwrap().contact_pairs().any(|p| p.has_any_active_contact());
        }
        assert!(contact && closest < 1.05, "no impact at the expected gap: {closest}");
        let vx = [left, right].map(|h| runtime.velocities.get(h).unwrap()[0]);
        assert!(vx[0] < -2.5 && vx[1] > 2.5, "expected a rebound: {vx:?}");
    }

    /// Two crates at 42 units/s between bouncy walls, as `runtime_allocations
    /// --rapier-ccd-fixture`: continuous collision detection clamps them against the walls.
    fn fast_crates() -> Project {
        let mut project = Project::new("Fast crates".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        project.scene.rapier_props = true;
        for x in [-6., 6.] {
            let mut wall = Entity::sprite("Wall", [x, 0., 0.], [1., 12., 1.], [1.; 4]);
            wall.body = Some(Body {
                kind: BodyKind::Static,
                restitution: 1.,
                ..Default::default()
            });
            project.scene.entities.push(wall);
        }
        for (x, vx) in [(-3., 42.), (3., -42.)] {
            let mut prop = Entity::sprite("Crate", [x, 0., 0.], [1.; 3], [1.; 4]);
            prop.body = Some(Body {
                gravity: 0.,
                restitution: 1.,
                initial_velocity: [vx, 0.],
                ..Default::default()
            });
            project.scene.entities.push(prop);
        }
        project
    }

    /// A tower of crates resting on a floor at load, knocked apart by a fast crate and then
    /// settling: contact pairs exist at load, separate, grow past the load count and sleep.
    fn knocked_tower() -> Project {
        let mut project = Project::new("Knocked tower".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        project.scene.rapier_props = true;
        let mut floor = Entity::sprite("Floor", [0., -0.5, 0.], [40., 1., 1.], [1.; 4]);
        floor.body = Some(Body {
            kind: BodyKind::Static,
            friction: 0.6,
            ..Default::default()
        });
        project.scene.entities.push(floor);
        for level in 0..4 {
            let mut prop = Entity::sprite("Crate", [4., 0.5 + level as f32, 0.], [1.; 3], [1.; 4]);
            prop.body = Some(Body {
                friction: 0.6,
                ..Default::default()
            });
            project.scene.entities.push(prop);
        }
        let mut bullet = Entity::sprite("Bullet", [-8., 1.5, 0.], [0.5, 0.5, 1.], [1.; 4]);
        bullet.body = Some(Body {
            gravity: 0.,
            initial_velocity: [60., 0.],
            angular_velocity: 90.,
            restitution: 0.3,
            friction: 0.6,
            ..Default::default()
        });
        project.scene.entities.push(bullet);
        project
    }

    /// Staggered rows of crates falling onto a floor between walls: enough colliders that
    /// the broad-phase tree's optimization schedule decides the contact order.
    fn crate_rain() -> Project {
        let mut project = Project::new("Crate rain".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        project.scene.rapier_props = true;
        for (position, size) in [
            ([0., -0.5], [30., 1.]),
            ([-15., 10.], [1., 22.]),
            ([15., 10.], [1., 22.]),
        ] {
            let mut wall = Entity::sprite(
                "Wall",
                [position[0], position[1], 0.],
                [size[0], size[1], 1.],
                [1.; 4],
            );
            wall.body = Some(Body {
                kind: BodyKind::Static,
                friction: 0.4,
                ..Default::default()
            });
            project.scene.entities.push(wall);
        }
        for i in 0..60 {
            let (row, column) = (i / 12, i % 12);
            let x = -11. + column as f32 * 2. + (row % 2) as f32 * 0.9;
            let mut prop = Entity::sprite(
                "Crate",
                [x, 1. + row as f32 * 1.6, 0.],
                [0.9, 0.9, 1.],
                [1.; 4],
            );
            prop.body = Some(Body {
                friction: 0.4,
                restitution: 0.2,
                initial_velocity: [((i * 7) % 5) as f32 - 2., 0.],
                angular_velocity: ((i * 13) % 7) as f32 * 20. - 60.,
                ..Default::default()
            });
            project.scene.entities.push(prop);
        }
        project
    }

    /// Bit patterns of every Rapier body, contact pair and island, then of the entities'
    /// transforms and velocities as the game sees them.
    fn digest(runtime: &Runtime) -> (Vec<u32>, bool, bool) {
        let props = runtime.rapier.as_ref().unwrap();
        let world = props.world.as_ref().unwrap();
        let mut bits = Vec::new();
        let (mut ccd, mut sleeping) = (false, false);
        for (handle, body) in world.bodies.iter() {
            let (index, generation) = handle.into_raw_parts();
            bits.extend([index, generation]);
            bits.extend(body.translation().to_array().map(f32::to_bits));
            bits.push(body.rotation().angle().to_bits());
            bits.extend(body.linvel().to_array().map(f32::to_bits));
            bits.push(body.angvel().to_bits());
            bits.extend([
                u32::from(body.is_sleeping()),
                u32::from(body.is_ccd_active()),
            ]);
            ccd |= body.is_ccd_active();
            sleeping |= body.is_sleeping();
        }
        for pair in world.contact_pairs() {
            bits.extend([pair.collider1, pair.collider2].map(|h| h.into_raw_parts().0));
            bits.push(u32::from(pair.has_any_active_contact()));
            for manifold in &pair.rigid().unwrap().manifolds {
                bits.extend(manifold.data.normal.to_array().map(f32::to_bits));
                for point in &manifold.points {
                    bits.extend([point.dist.to_bits(), point.data.impulse.to_bits()]);
                }
            }
        }
        bits.push(world.islands.active_bodies().count() as u32);
        for entity in &runtime.snapshot().entities {
            bits.extend(entity.transform.position.map(f32::to_bits));
            bits.extend(entity.transform.rotation.map(f32::to_bits));
        }
        (bits, ccd, sleeping)
    }

    /// Kicks every prop at tick 0, puts the first to sleep at tick 20 and moves the last
    /// across the scene at tick 40.
    fn push_off_course(runtime: &mut Runtime, tick: usize) {
        let props = runtime.rapier.as_mut().expect("Rapier props");
        let world = props.world.as_mut().expect("Rapier world is available");
        let handles = props.moving.iter().map(|moving| moving.body);
        for (index, handle) in handles.enumerate() {
            let body = &mut world.bodies[handle];
            match tick {
                0 => {
                    body.apply_impulse(Vector::new(3. + index as f32, 5.), true);
                    body.set_angvel(2., true);
                }
                20 if index == 0 => body.sleep(),
                40 if index + 1 == props.moving.len() => {
                    body.set_translation(Vector::new(-4., 6.), true);
                }
                _ => {}
            }
        }
    }

    #[test]
    fn rewound_rapier_props_step_exactly_like_freshly_loaded_ones() {
        const TICKS: usize = 360;
        for (name, project) in [
            ("fast crates", fast_crates()),
            ("knocked tower", knocked_tower()),
            ("crate rain", crate_rain()),
        ] {
            let mut fresh = Runtime::new(&project).unwrap();
            let (mut ccd, mut sleeping) = (false, false);
            let expected: Vec<_> = (0..TICKS)
                .map(|_| {
                    fresh.step(1. / 60., Input::default());
                    let (bits, tick_ccd, tick_sleeping) = digest(&fresh);
                    ccd |= tick_ccd;
                    sleeping |= tick_sleeping;
                    bits
                })
                .collect();
            if name != "crate rain" {
                assert!(ccd, "{name}: continuous collision detection was active");
            }
            if name == "knocked tower" {
                assert!(sleeping, "{name}: props fell asleep");
            }
            let mut world = Runtime::new(&project).unwrap();
            // Rewind before any step, mid-flight, after settling, and twice in a row; and
            // after runs pushed off the reference trajectory, so the rewound state cannot
            // match by replaying the same history.
            for (dirty, rewinds, pushed) in [
                (0, 1, false),
                (1, 1, false),
                (37, 1, false),
                (200, 2, false),
                (TICKS, 1, false),
                (1, 1, true),
                (90, 1, true),
            ] {
                for tick in 0..dirty {
                    if pushed {
                        push_off_course(&mut world, tick);
                    }
                    world.step(1. / 60., Input::default());
                }
                if pushed {
                    assert!(
                        digest(&world).0 != expected[dirty - 1],
                        "{name}: the push changed the run"
                    );
                }
                for _ in 0..rewinds {
                    world.rewind();
                }
                for (tick, expected) in expected.iter().enumerate() {
                    world.step(1. / 60., Input::default());
                    assert!(
                        digest(&world).0 == *expected,
                        "{name}: rewound after {dirty} ticks (pushed {pushed}), diverged at tick {tick}"
                    );
                }
            }
        }
    }

    #[test]
    fn rapier_solves_many_simultaneous_floor_contacts() {
        let mut project = Project::new("Many floor contacts".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        project.scene.rapier_props = true;
        let mut floor = Entity::sprite("Floor", [80., -0.5, 0.], [164., 1., 1.], [1.; 4]);
        floor.body = Some(Body {
            kind: BodyKind::Static,
            ..Default::default()
        });
        project.scene.entities.push(floor);
        for i in 0..128 {
            let mut prop = Entity::sprite("Crate", [i as f32 * 1.25, 4., 0.], [1.; 3], [1.; 4]);
            prop.body = Some(Body {
                gravity: 9.8,
                ..Default::default()
            });
            project.scene.entities.push(prop);
        }

        let mut runtime = Runtime::new(&project).unwrap();
        for _ in 0..240 {
            runtime.step(1. / 60., Input::default());
        }
        for prop in &runtime.snapshot().entities[1..] {
            assert!((0.45..0.55).contains(&prop.transform.position[1]));
        }
    }
}

/// Initializes contact state with a zero-length step before the first fixed tick.
///
/// With the `zero-alloc` feature the vendored Rapier also reserves the broad-phase,
/// narrow-phase, solver, CCD and island storage for the candidate pairs of `preparation`
/// (for a physics v2 world also the colliders that start disabled, and islands as large as
/// all its moving bodies) and runs one broad-phase tree optimization pass, so the first
/// ticks do not allocate. Without it Rapier runs only the zero-length step and grows its storage on
/// demand. The extra optimization pass shifts the tree's optimization schedule, so
/// scenes with many colliders can produce different contact order and state hashes
/// between the two settings.
pub(super) fn prepare_world(world: &mut PhysicsWorld, preparation: Preparation) {
    #[cfg(feature = "zero-alloc")]
    match preparation {
        Preparation::Pairs(pairs) => world.prepare_cuboid_workspace(pairs),
        Preparation::Counts {
            pairs,
            disabled,
            bodies,
            neighbors,
        } => world.prepare_workspace(PrepareCounts {
            contact_pairs: pairs,
            joints: world.impulse_joints.len(),
            colliders_disabled: disabled,
            island_bodies: bodies.max(1),
            island_contacts: pairs.max(1),
            collider_neighbors: neighbors,
            ..PrepareCounts::default()
        }),
    }
    #[cfg(not(feature = "zero-alloc"))]
    {
        let _ = preparation;
        let dt = world.integration_parameters.dt;
        world.integration_parameters.dt = 0.0;
        world::one_way::step(world);
        world.integration_parameters.dt = dt;
    }
}
