use super::*;
pub(super) fn parent_matrix(
    h: EntityId,
    parents: &SparseSet<EntityId>,
    transforms: &SparseSet<Transform>,
) -> glam::Mat4 {
    let mut result = glam::Mat4::IDENTITY;
    let mut node = h;
    while let Some(&parent) = parents.get(node) {
        result = transforms.get(parent).unwrap().matrix() * result;
        node = parent;
    }
    result
}
use crate::{fields::collider_size, motion::MotionInput};

/// Ages advance in simulated seconds. A paused tick never reaches this code.
#[derive(Debug, Default, PartialEq, serde::Serialize)]
pub(super) struct JumpState {
    since_ground: Option<f64>,
    since_press: Option<f64>,
    can_shorten: bool,
}

impl PlatformState {
    fn apply_jump(
        &mut self,
        dt: f32,
        pressed: bool,
        held: bool,
        water_jump_speed: f32,
        tuning: &crate::CharacterTuning,
        vertical: &mut f32,
    ) {
        let grounded = std::mem::take(&mut self.grounded);
        if water_jump_speed > 0. && !grounded {
            // A swim stroke consumes the press. It cannot prime another jump on landing.
            *vertical = water_jump_speed;
            self.jump = JumpState::default();
            return;
        }
        let jump = &mut self.jump;
        if (grounded || jump.since_ground.is_some()) && (pressed || jump.since_press.is_some()) {
            *vertical = self.jump_speed;
            // Taking off consumes both windows, even if jump is pressed again immediately.
            *jump = JumpState {
                can_shorten: tuning.jump_release_factor < 1.,
                ..Default::default()
            };
        } else {
            // Accumulate in f64 so a 0.5 s window lasts all 30 ticks at 60 Hz.
            // The incoming dt and limit themselves still have f32 precision.
            let advance = |age: Option<f64>, start: bool, limit: f32| {
                let elapsed = if start { 0. } else { age? } + f64::from(dt);
                let end = f64::from(limit) * (1. + f64::from(f32::EPSILON));
                (limit > 0. && elapsed <= end).then_some(elapsed)
            };
            jump.since_ground = advance(jump.since_ground, grounded, tuning.coyote_time);
            jump.since_press = advance(jump.since_press, pressed, tuning.jump_buffer);
            if grounded || *vertical <= 0. {
                jump.can_shorten = false;
            }
        }
        // A brief tap buffered before landing starts a short jump too.
        if jump.can_shorten && !held {
            *vertical *= tuning.jump_release_factor;
            jump.can_shorten = false;
        }
    }
}

/// Physics v2: how far short of its wanted move on an axis the controller may end before
/// that axis counts as stopped by a contact, in world units.
const BLOCKED: f32 = 1e-4;
#[derive(Default)]
pub(super) struct Contact {
    pub start: glam::Vec3,
    pub half_height: f32,
    pub grounded: bool,
    pub respawned: bool,
}
impl Runtime {
    /// Records whether jump is held; returns whether it was pressed this tick.
    pub(super) fn track_jump(&mut self, input: &InputFrame) -> bool {
        let pressed = input.jump && !self.jump_down;
        self.jump_down = input.jump;
        pressed
    }

    fn collect_fixed_v1(&mut self) {
        self.collision_groups.clear();
        let reports_contacts = self.gameplay.reports_contacts();
        self.gameplay.fixed_contact_ids.clear();
        for collider in &self.fixed {
            if self.puzzle.door_open(collider.handle) == Some(true) {
                continue;
            }
            let t = self.transforms.get(collider.handle).unwrap();
            let world =
                parent_matrix(collider.handle, &self.parents, &self.transforms) * t.matrix();
            self.collision_scratch.push((
                world.w_axis.truncate().to_array(),
                collider_size(world, collider.size),
                collider.restitution,
                collider.friction,
            ));
            if self.collision_groups.capacity() > 0 {
                self.collision_groups.push(self.authored.entities[collider.handle.slot()].gameplay);
            }
            if reports_contacts {
                let entity = &self.authored.entities[collider.handle.slot()];
                let report =
                    entity.gameplay.report_contacts || self.gameplay.script_contact(entity.id);
                self.gameplay.fixed_contact_ids.push((entity.id, report));
            }
        }
    }

    pub(super) fn step_physics(
        &mut self,
        dt: f32,
        input: &InputFrame,
        movement: Option<&[(Uuid, [f32; 2])]>,
    ) {
        let dash_pressed = self
            .events
            .current()
            .contains(&events::Event::ActionChanged {
                action: events::Action::Dash,
                pressed: true,
            });
        let jump_pressed = self.track_jump(input);
        self.puzzle.sample(
            &self.parents, &self.transforms, &mut self.events, self.physics_v2.as_deref(),
        );
        self.collision_scratch.clear();
        if self.physics == crate::PhysicsVersion::V2 {
            // Doors and moved static bodies apply before the characters move.
            self.sync_physics_v2(dt);
        } else {
            self.collect_fixed_v1();
        }
        let static_boxes = std::mem::take(&mut self.collision_scratch);
        let reports_contacts = self.gameplay.reports_contacts();
        self.field_world.clear();
        for &(handle, field) in &self.fields {
            let world = parent_matrix(handle, &self.parents, &self.transforms)
                * self.transforms.get(handle).unwrap().matrix();
            self.field_world.push((world.inverse(), field));
        }
        self.water_areas.clear();
        if self.dashes.iter().next().is_some() {
            for &(handle, size) in &self.water_sprites {
                let world = parent_matrix(handle, &self.parents, &self.transforms)
                    * self.transforms.get(handle).unwrap().matrix();
                self.water_areas
                    .push(crate::fields::WaterArea::new(world, size));
            }
        }
        let touches_water = |start: glam::Vec3, end: glam::Vec3, half: [f32; 2]| {
            self.water_areas.iter().any(|water| {
                water.touches(end.truncate(), half.into())
                    || water.touches(start.truncate(), half.into())
            })
        };
        for moving in &self.moving {
            let handle = moving.handle;
            let entity = &self.authored.entities[handle.slot()];
            let mut gameplay = entity.gameplay;
            gameplay.report_contacts |= self.gameplay.script_contact(entity.id)
                || self.gameplay.script_contact_row(handle.slot());
            if self.rapier.as_ref().is_some_and(|physics| physics.owns(handle))
                || self
                    .physics_v2
                    .as_ref()
                    .is_some_and(|physics| physics.owns(handle.slot()))
            {
                continue;
            }
            let parent = parent_matrix(handle, &self.parents, &self.transforms);
            let contact_sample = self.contacts.get_mut(handle).unwrap();
            *contact_sample = Contact {
                start: parent
                    .transform_point3(self.transforms.get(handle).unwrap().position.into()),
                ..Default::default()
            };
            let (input, jump_pressed, dash_pressed) = self.player_pads.as_ref()
                .and_then(|pads| pads.controls(entity))
                .unwrap_or((input, jump_pressed, dash_pressed));
            let axes = movement.map_or([input.move_x, input.move_y], |players| {
                let id = self.entity_ids.get(handle);
                players
                    .iter()
                    .find_map(|(player, axes)| (Some(player) == id.as_deref()).then_some(*axes))
                    .unwrap_or_default()
            });
            let mut drive = axes.map(|axis| input_axis(axis) * moving.speed);
            let mut platformer = self.platformers.get_mut(handle);
            let goal_reached = self.goals.get(handle).is_some_and(|g| g.reached);
            let velocity = self.velocities.get_mut(handle).unwrap();
            if let Some(state) = platformer.as_deref_mut() {
                drive[1] = 0.;
                let local = self.transforms.get(handle).unwrap().position;
                if local[1] < state.fall_limit || (goal_reached && jump_pressed) {
                    self.transforms.get_mut(handle).unwrap().position = state.spawn;
                    *velocity = [0.; 2];
                    if let Some((target, camera)) = &mut self.followed
                        && *target == handle
                    {
                        camera.reset(parent.transform_point3(state.spawn.into()).truncate());
                    }
                    state.grounded = false;
                    state.motion = Default::default();
                    state.jump = Default::default();
                    contact_sample.start = parent.transform_point3(state.spawn.into());
                    contact_sample.respawned = true;
                    if let Some(dash) = self.dashes.get_mut(handle) {
                        dash.reset();
                    }
                    if let Some(goal) = self.goals.get_mut(handle) {
                        goal.reached = false;
                        if let Some(label) = goal.label {
                            *self.victory_visibility.get_mut(label).unwrap() = false;
                        }
                    }
                    continue;
                }
                let landing_after_goal = goal_reached
                    && self
                        .dashes
                        .get_mut(handle)
                        .is_some_and(|d| d.finish_air_boost());
                if landing_after_goal {
                    drive = [0.; 2];
                } else if goal_reached {
                    if let Some(clips) = &state.animation {
                        state.motion.advance(
                            clips,
                            dt,
                            MotionInput {
                                grounded: true,
                                ..Default::default()
                            },
                        );
                    }
                    continue;
                }
            }
            let mut dash = self.dashes.get_mut(handle);
            if let Some(d) = dash.as_deref_mut() {
                let finished_platformer = platformer.is_some() && goal_reached;
                d.drive(&mut drive, dash_pressed && !finished_platformer, dt);
            }
            let transform = self.transforms.get_mut(handle).unwrap();
            let before = parent.transform_point3(transform.position.into());
            let Some(body) = &moving.body else {
                transform.position[0] += drive[0] * dt;
                transform.position[1] += drive[1] * dt;
                if let Some(d) = dash {
                    let end = parent.transform_point3(transform.position.into());
                    d.advance(before, end, self.elapsed, dt, None);
                }
                continue;
            };
            let Some(size) = moving.size else { continue };
            if body.angular_velocity != 0. {
                transform.rotation =
                    (glam::Quat::from_rotation_z(body.angular_velocity.to_radians() * dt)
                        * glam::Quat::from_array(transform.rotation))
                    .normalize()
                    .to_array();
            }
            let matrix = parent * transform.matrix();
            let half = collider_size(matrix, size).map(|size| size * 0.5);
            contact_sample.half_height = half[1];
            let feet = before - glam::Vec3::Y * half[1];
            let mut lift = 0.;
            let mut drag = 0.;
            let mut water_jump_speed = 0_f32;
            for (inverse, field) in &self.field_world {
                let inside = field.contains(*inverse, before);
                if inside {
                    lift += field.buoyancy;
                    drag += field.drag;
                }
                if jump_pressed
                    && field.water_jump_speed > water_jump_speed
                    && (inside || field.contains(*inverse, feet))
                {
                    water_jump_speed = field.water_jump_speed;
                }
            }
            if let Some(state) = platformer.as_deref_mut() {
                let controller = entity
                    .player_controller
                    .as_ref()
                    .expect("platformer controller");
                state.apply_jump(
                    dt,
                    jump_pressed,
                    input.jump,
                    water_jump_speed,
                    &controller.tuning,
                    &mut velocity[1],
                );
            }
            if self.gravity_factor[0] != 0. {
                velocity[0] += self.gravity_factor[0] * body.gravity * dt;
            }
            velocity[1] += (lift + self.gravity_factor[1] * body.gravity) * dt;
            let decay = libm::expf(-(body.linear_damping + drag) * dt);
            if drag > 0. {
                let damping = libm::expf(-drag * dt);
                for v in &mut drive {
                    *v *= damping;
                }
            }
            for v in velocity.iter_mut() {
                *v *= decay;
            }
            let mut position = before;
            let mut pushing = false;
            let character = self
                .physics_v2
                .as_ref()
                .and_then(|physics| physics.character(handle.slot()));
            if let Some(character) = character {
                // Physics v2: the character controller moves the body against the Rapier
                // world; contacts bounce and rub the velocity with the v1 rule.
                let physics = self.physics_v2.as_deref_mut().expect("physics v2 world");
                let displacement: [f32; 2] =
                    std::array::from_fn(|axis| (velocity[axis] + drive[axis]) * dt);
                let (end, grounded, riding) = physics.move_character(
                    character,
                    before,
                    matrix,
                    displacement,
                    gameplay.collision_groups(),
                );
                position = end;
                let moved = end - before;
                let floor_normal = entity.player_controller.as_ref().unwrap().tuning
                    .max_slope_degrees.to_radians().cos().max(1e-4);
                let mut pushed = None;
                // Per axis, the hit facing the move most: it stopped the move on that axis
                // if the controller fell short there.
                let mut stops: [Option<(f32, f32, f32)>; 2] = [None; 2];
                for hit in physics.hits() {
                    for (axis, stop) in stops.iter_mut().enumerate() {
                        let facing = -hit.normal[axis] * displacement[axis].signum();
                        if displacement[axis] != 0.
                            && facing > 0.1
                            && stop.is_none_or(|(best, _, _)| facing > best)
                        {
                            *stop = Some((facing, hit.restitution, hit.friction));
                        }
                    }
                    // A crate met ahead pushes, including a tilted one whose corner meets
                    // the character's upper side; a crate stood on does not.
                    if pushed.is_none()
                        && displacement[0] * drive[0] > 0.
                        && hit.normal[0] * drive[0] < 0.
                        && hit.normal[1] < floor_normal
                    {
                        pushed = hit.body;
                    }
                    if reports_contacts && let Some(slot) = hit.slot {
                        let other = &self.authored.entities[slot];
                        if gameplay.report_contacts
                            || other.gameplay.report_contacts
                            || self.gameplay.script_contact(other.id)
                            || self.gameplay.script_contact_row(slot)
                        {
                            // The cast normal points from the surface at the player.
                            self.gameplay.record_surface(other.id, entity.id, events::ContactInfo {
                                point: hit.point,
                                normal: hit.normal,
                                impulse: 0.,
                            });
                        }
                    }
                }
                // The controller reports only what a move runs into. A character resting
                // against a static body (stopped, or moving along it) still touches it.
                if reports_contacts {
                    physics.resting_contacts(character, end, displacement[1], gameplay.collision_groups(), |slot, contact| {
                        let other = &self.authored.entities[slot];
                        if gameplay.report_contacts
                            || other.gameplay.report_contacts
                            || self.gameplay.script_contact(other.id)
                            || self.gameplay.script_contact_row(slot)
                        {
                            self.gameplay.record_surface(entity.id, other.id, contact);
                        }
                    });
                }
                let mut floor = false;
                for (axis, stop) in stops.into_iter().enumerate() {
                    let wanted = displacement[axis];
                    let Some((_, restitution, friction)) = stop else {
                        continue;
                    };
                    if moved[axis] * wanted.signum() >= wanted.abs() - BLOCKED {
                        continue;
                    }
                    // Stopped on this axis: bounce and rub as the v1 sweep does.
                    floor |= axis == 1 && wanted < 0.;
                    let normal_speed = velocity[axis];
                    if normal_speed * wanted > 0. {
                        // The hit already combines both colliders' materials
                        // under the same rules as the dynamic solver.
                        velocity[axis] = -normal_speed * restitution;
                        let drag = normal_speed.abs() * (1. + restitution) * friction;
                        let cross = 1 - axis;
                        velocity[cross] -= velocity[cross].clamp(-drag, drag);
                    }
                }
                if let Some(prop) = pushed {
                    physics.push(prop, drive[0] * 0.58);
                    pushing = true;
                }
                if grounded || floor {
                    // A descending lift can move us farther than free fall. Gravity is
                    // still cancelled by the support, even without an axis stop above.
                    if riding && velocity[1] < 0. {
                        velocity[1] = 0.;
                    }
                    contact_sample.grounded = true;
                    if let Some(state) = platformer.as_deref_mut() {
                        state.grounded = true;
                    }
                }
            } else {
                for axis in 0..2 {
                    let displacement = (velocity[axis] + drive[axis]) * dt;
                    if displacement == 0. {
                        continue;
                    }
                    let start = position[axis];
                    let mut end = start + displacement;
                    let cross_axis = 1 - axis;
                    let cross_position = position[cross_axis];
                    let mut contact = None;
                    for (index, (pos, size, restitution, friction)) in
                        static_boxes.iter().chain(&self.tile_colliders).enumerate()
                    {
                        if self.collision_groups.capacity() > 0
                            && !gameplay.collides_with(self.collision_groups.get(index).copied().unwrap_or_default())
                        {
                            continue;
                        }
                        // Sweep against the box expanded by this body's half extent. Testing
                        // the starting side catches thin obstacles crossed in one step.
                        let cross_extent = half[cross_axis] + size[cross_axis] * 0.5;
                        if cross_position <= pos[cross_axis] - cross_extent
                            || cross_position >= pos[cross_axis] + cross_extent
                        {
                            continue;
                        }
                        let extent = half[axis] + size[axis] * 0.5;
                        let previous_end = end;
                        if displacement > 0. && start <= pos[axis] {
                            end = end.min(pos[axis] - extent);
                        } else if displacement < 0. && start >= pos[axis] {
                            end = end.max(pos[axis] + extent);
                        }
                        if previous_end != end {
                            contact = Some((
                                body.restitution.max(*restitution),
                                body.friction.max(*friction),
                            ));
                        }
                    }
                    if self.authored.rapier_player_push
                        && platformer.is_some()
                        && let Some(props) = &mut self.rapier
                        && let Some(prop) = props.sweep(position, half, axis, &mut end, gameplay.collision_groups())
                    {
                        contact = Some((0., 0.));
                        if reports_contacts {
                            let other = &self.authored.entities[props.entity(prop).slot()];
                            if gameplay.report_contacts
                                || other.gameplay.report_contacts
                                || self.gameplay.script_contact(other.id)
                            {
                                self.gameplay.record_contact(entity.id, other.id);
                            }
                        }
                        if axis == 0 && displacement * drive[0] > 0. {
                            props.push(prop, drive[0] * 0.58);
                            pushing = true;
                        }
                    }
                    position[axis] = end;
                    if let Some((restitution, friction)) = contact {
                        if axis == 1 && displacement < 0. {
                            contact_sample.grounded = true;
                        }
                        if axis == 1
                            && displacement < 0.
                            && let Some(state) = platformer.as_deref_mut()
                        {
                            state.grounded = true;
                        }
                        let normal_speed = velocity[axis];
                        if normal_speed * displacement > 0. {
                            velocity[axis] = -normal_speed * restitution;
                            let drag = normal_speed.abs() * (1. + restitution) * friction;
                            velocity[cross_axis] -= velocity[cross_axis].clamp(-drag, drag);
                        }
                    }
                }
                if reports_contacts {
                    for (index, &(center, size, _, _)) in static_boxes.iter().enumerate() {
                        let (other, report) = self.gameplay.fixed_contact_ids[index];
                        if !(gameplay.report_contacts || report)
                            || !gameplay.collides_with(self.collision_groups.get(index).copied().unwrap_or_default())
                        {
                            continue;
                        }
                        let separation: [f32; 2] = std::array::from_fn(|axis| {
                            (position[axis] - center[axis]).abs() - half[axis] - size[axis] * 0.5
                        });
                        if (0..2).any(|axis| separation[axis].abs() <= 0.0001 && separation[1 - axis] < 0.) {
                            self.gameplay.record_contact(entity.id, other);
                        }
                    }
                }
            }
            transform.position = parent.inverse().transform_point3(position).to_array();
            let mut echo = None;
            if let Some(state) = platformer
                && let Some(clips) = &state.animation
            {
                let progress = dash.as_deref().and_then(|d| d.progress(dt));
                state.motion.advance(
                    clips,
                    dt,
                    MotionInput {
                        dx: position.x - before.x,
                        facing: drive[0],
                        grounded: state.grounded,
                        vertical_ratio: velocity[1] / state.jump_speed,
                        dash: progress,
                        pushing,
                    },
                );
                let flip_x = state.motion.left ^ moving.flip_x;
                let world = parent * transform.matrix();
                let [x, y] = clips.trail_anchor;
                // The anchor is relative to the drawn sprite, which sits on the origin at its pivot.
                let [pivot_x, pivot_y] = moving.pivot;
                let [sign_x, sign_y] = [flip_x, moving.flip_y].map(|f| if f { -1. } else { 1. });
                let anchor = world.transform_vector3(glam::Vec3::new(
                    x * size[0] * sign_x + (0.5 - pivot_x) * size[0] * sign_x,
                    y * size[1] * sign_y + (pivot_y - 0.5) * size[1] * sign_y,
                    0.,
                ));
                echo = Some(particles::DashPose {
                    clips,
                    flip_x,
                    world,
                    anchor,
                    contact: if touches_water(before, position, half) {
                        particles::DashContact::Water
                    } else if state.grounded {
                        particles::DashContact::Ground
                    } else {
                        particles::DashContact::Air
                    },
                    foot: -glam::Vec3::Y * half[1],
                    texture: state.motion.texture(clips),
                });
            }
            if let Some(d) = dash {
                d.advance(before, position, self.elapsed, dt, echo);
            }
        }
        if self.physics_v2.is_none() {
            self.sample_goals();
        }
        self.collision_scratch = static_boxes;
    }

    pub(super) fn sample_goals(&mut self) {
        for (actor, goal) in self.goals.iter_mut() {
            if goal.reached || self.contacts.get(actor).is_some_and(|c| c.respawned) {
                continue;
            }
            let world = parent_matrix(actor, &self.parents, &self.transforms)
                * self.transforms.get(actor).unwrap().matrix();
            let half = collider_size(world, goal.actor_size).map(|v| v * 0.5);
            let target_world = parent_matrix(goal.target, &self.parents, &self.transforms)
                * self.transforms.get(goal.target).unwrap().matrix();
            let entered = if let Some(physics) = self.physics_v2.as_deref() {
                if self.puzzle.door_open(actor) == Some(true)
                    || self.puzzle.door_open(goal.target) == Some(true)
                {
                    continue;
                }
                let target_half = collider_size(target_world, goal.size).map(|v| v * 0.5);
                let actor_shape = (Some(actor.slot()), world, half);
                let target_shape = (Some(goal.target.slot()), target_world, target_half);
                goal.reached = physics.intersects_shapes(actor_shape, target_shape)
                    || physics.translation_since_step(actor, world, &self.contacts)
                        .zip(physics.translation_since_step(goal.target, target_world, &self.contacts))
                        .is_some_and(|(a, b)| a != b && physics.swept_sensor(
                            target_shape, None, actor_shape, (a - b).to_array(),
                        ));
                goal.reached
            } else {
                goal.enter(target_world, world.w_axis.truncate(), half)
            };
            if entered {
                self.events
                    .goal(*self.entity_ids.get(actor).unwrap(), goal.id);
                if let Some(label) = goal.label {
                    *self.victory_visibility.get_mut(label).unwrap() = true;
                }
            }
        }
    }
}

impl super::GoalState {
    fn enter(&mut self, world: glam::Mat4, player: glam::Vec3, half: [f32; 2]) -> bool {
        if self.reached {
            return false;
        }
        let extent = collider_size(world, self.size);
        self.reached = (0..2).all(|axis| {
            (player[axis] - world.w_axis[axis]).abs() <= half[axis] + extent[axis] * 0.5
        });
        self.reached
    }
}

#[cfg(test)]
mod jump_tests {
    use super::*;

    const DT: f32 = 1. / 60.;
    const GRAVITY: f32 = 18.;

    fn level(tuning: CharacterTuning) -> Project {
        let mut project = Project::new("Jump".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        project.settings.physics.version = PhysicsVersion::V2;
        let mut player = Entity::sprite("Player", [0., 0.7, 0.], [1.; 3], [1.; 4]);
        player.body = Some(RigidBody2D {
            gravity: GRAVITY,
            ..Default::default()
        });
        player.player_controller = Some(PlayerController2D {
            platformer: Some(Platformer::new(0.7)),
            tuning,
            ..Default::default()
        });
        let mut ledge = Entity::sprite("Ledge", [0., -0.5, 0.], [2., 1., 1.], [1.; 4]);
        ledge.body = Some(RigidBody2D {
            kind: BodyKind::Static,
            ..Default::default()
        });
        project.scene.entities.extend([player, ledge]);
        project.validate().unwrap();
        project
    }

    fn press() -> Input {
        Input {
            jump: true,
            ..Default::default()
        }
    }

    #[test]
    fn v2_character_tile_contacts_survive_rest_and_replay() {
        use crate::runtime::{TileContact, events::Event};
        use crate::tilemap::{GroundRunId, Layer, Tile};

        let mut project = level(CharacterTuning::default());
        // The floor is one merged run, while the wall belongs to another row.
        project.scene.entities.pop();
        project.scene.entities[0].transform.position = [0.5, 0.7, 0.];
        project.scene.entities[0].gameplay.report_contacts = true;
        project.scene.tiles = (-2..=4).map(|x| Tile {
            cell: [x, -1], layer: Layer::Ground, texture: None, region: None,
        }).chain([Tile {
            cell: [2, 0], layer: Layer::Ground, texture: None, region: None,
        }]).collect();
        project.validate().unwrap();
        let id = project.scene.entities[0].id;
        let floor = GroundRunId { layer: None, row: -1, first_column: -2, last_column: 4 };
        let wall = GroundRunId { layer: None, row: 0, first_column: 2, last_column: 2 };
        let mut runtime = Runtime::new(&project).unwrap();
        let mut trace = checkpoint::Trace::default();
        let mut step = |runtime: &mut Runtime, input: Input| {
            trace.record(checkpoint::Action::Tick(input.clone())).unwrap();
            runtime.step(DT, input);
            // This query adds no entity collision events for anonymous tile runs.
            assert!(!runtime.events.current().iter().any(|event| matches!(event, Event::Collision { .. })));
        };
        let contacts = |runtime: &Runtime| {
            let mut contacts: Vec<TileContact> = Vec::new();
            assert!(runtime.visit_character_tile_contacts(id, |contact| contacts.push(contact)));
            contacts.sort_by_key(|contact| contact.run);
            contacts
        };
        assert!(contacts(&runtime).is_empty());
        for _ in 0..30 {
            step(&mut runtime, Input::default());
        }
        let rest = contacts(&runtime);
        assert_eq!(rest.len(), 1, "{rest:?}");
        assert_eq!(rest[0].run, floor);
        assert!(rest[0].normal[1] > 0.99, "{rest:?}");
        assert!((rest[0].point[1]).abs() < 0.001, "{rest:?}");

        for _ in 0..30 {
            step(&mut runtime, Input { move_x: 1., ..Default::default() });
        }
        for _ in 0..5 {
            step(&mut runtime, Input::default());
        }
        let corner = contacts(&runtime);
        assert_eq!(corner.iter().map(|hit| hit.run).collect::<Vec<_>>(), [floor, wall]);
        assert!(corner[1].normal[0] < -0.99, "{corner:?}");
        let game = checkpoint::game_id(&project).unwrap();
        let bytes = checkpoint::encode(&game, 1, &trace, &runtime).unwrap();
        let (_, _, restored) = checkpoint::restore(&project, &game, &bytes).unwrap();
        assert_eq!(contacts(&restored), corner);

        for _ in 0..15 {
            runtime.step(DT, Input { move_x: -1., ..Default::default() });
        }
        assert_eq!(contacts(&runtime).iter().map(|hit| hit.run).collect::<Vec<_>>(), [floor]);
        runtime.rewind();
        assert!(contacts(&runtime).is_empty());
        assert!(!runtime.visit_character_tile_contacts(Uuid::nil(), |_| unreachable!()));

        project.scene.entities[0].gameplay.collision_mask &= !1;
        let mut filtered = Runtime::new(&project).unwrap();
        for _ in 0..30 {
            filtered.step(DT, Input::default());
        }
        assert!(contacts(&filtered).is_empty());
        project.settings.physics.version = PhysicsVersion::V1;
        let v1 = Runtime::new(&project).unwrap();
        assert!(!v1.visit_character_tile_contacts(id, |_| unreachable!()));
    }

    #[test]
    fn walking_off_a_ledge_allows_one_jump_until_the_coyote_window_expires() {
        let project = level(CharacterTuning {
            coyote_time: 0.5,
            ..Default::default()
        });
        for delay in [29, 30] {
            let mut runtime = Runtime::new(&project).unwrap();
            let player = runtime.platformers.iter().next().unwrap().0;
            for _ in 0..16 {
                runtime.step(DT, Input::default());
            }
            assert!(runtime.platformers.get(player).unwrap().grounded);
            for _ in 0..40 {
                runtime.step(
                    DT,
                    Input {
                        move_x: 1.,
                        ..Default::default()
                    },
                );
                if !runtime.platformers.get(player).unwrap().grounded {
                    break;
                }
            }
            assert!(!runtime.platformers.get(player).unwrap().grounded);
            assert!(runtime.transforms.get(player).unwrap().position[0] > 1.45);
            for _ in 0..delay {
                runtime.step(DT, Input::default());
            }
            let before = runtime.transforms.get(player).unwrap().position[1];
            assert!(runtime.velocities.get(player).unwrap()[1] < 0.);
            runtime.step(DT, press());
            let after = runtime.transforms.get(player).unwrap().position[1];
            // The step over the edge also counted towards the window.
            if delay == 30 {
                assert!(after < before, "the expired press must not arrest the fall");
                continue;
            }
            assert!(
                after > before + 0.1,
                "the last valid tick must launch the player"
            );
            let launch = runtime.velocities.get(player).unwrap()[1];
            runtime.step(DT, Input::default());
            runtime.step(DT, press());
            let speed = runtime.velocities.get(player).unwrap()[1];
            assert!((speed - (launch - 2. * GRAVITY * DT)).abs() < 1e-5);
        }
    }

    #[test]
    fn buffered_tap_survives_replay_and_shortens_the_jump_only_once() {
        let project = level(CharacterTuning {
            jump_buffer: 0.25,
            jump_release_factor: 0.5,
            ..Default::default()
        });
        let mut runtime = Runtime::new(&project).unwrap();
        let mut trace = checkpoint::Trace::default();
        for input in [press(), Input::default()] {
            trace
                .record(checkpoint::Action::Tick(input.clone()))
                .unwrap();
            runtime.step(DT, input);
        }
        let player = runtime.platformers.iter().next().unwrap().0;
        assert!(runtime.velocities.get(player).unwrap()[1] < 0.);
        let game = checkpoint::game_id(&project).unwrap();
        let bytes = checkpoint::encode(&game, 1, &trace, &runtime).unwrap();
        let hash = checkpoint::state_hash(&runtime).unwrap();
        runtime.platformers.get_mut(player).unwrap().jump = JumpState::default();
        assert_ne!(checkpoint::state_hash(&runtime).unwrap(), hash);
        let (_, _, mut replay) = checkpoint::restore(&project, &game, &bytes).unwrap();
        let player = replay.platformers.iter().next().unwrap().0;
        for _ in 0..12 {
            replay.step(DT, Input::default());
            if replay.platformers.get(player).unwrap().grounded {
                break;
            }
        }
        assert!(replay.platformers.get(player).unwrap().grounded);
        let ground = replay.transforms.get(player).unwrap().position[1];
        for tick in 1..=3 {
            replay.step(DT, Input::default());
            let speed = replay.velocities.get(player).unwrap()[1];
            let expected = 7. * 0.5 - tick as f32 * GRAVITY * DT;
            assert!((speed - expected).abs() < 1e-5, "tick {tick}: {speed}");
        }
        assert!(replay.transforms.get(player).unwrap().position[1] > ground + 0.1);
    }

    #[test]
    fn an_expired_press_does_not_repeat_on_landing_and_resets_drop_pending_input() {
        let project = level(CharacterTuning {
            jump_buffer: 2. * DT,
            jump_release_factor: 0.5,
            ..Default::default()
        });
        let mut runtime = Runtime::new(&project).unwrap();
        let player = runtime.platformers.iter().next().unwrap().0;
        runtime.step(DT, press());
        let pending = |rt: &Runtime| rt.platformers.get(player).unwrap().jump.since_press;
        assert!(pending(&runtime).is_some());
        runtime.transforms.get_mut(player).unwrap().position[1] = -10.;
        runtime.step(DT, Input::default());
        assert_eq!(runtime.transforms.get(player).unwrap().position[1], 0.7);
        assert_eq!(
            runtime.platformers.get(player).unwrap().jump,
            JumpState::default()
        );
        runtime.step(DT, press());
        assert!(pending(&runtime).is_some());
        runtime.rewind();
        assert_eq!(
            runtime.platformers.get(player).unwrap().jump,
            JumpState::default()
        );
        for _ in 0..16 {
            runtime.step(DT, press());
        }
        assert!(runtime.platformers.get(player).unwrap().grounded);
        runtime.step(DT, Input::default());
        runtime.step(DT, press());
        let launch = runtime.velocities.get(player).unwrap()[1];
        assert!((launch - (7. - GRAVITY * DT)).abs() < 1e-5);
        runtime.step(DT, Input::default());
        let speed = runtime.velocities.get(player).unwrap()[1];
        assert!((speed - (launch * 0.5 - GRAVITY * DT)).abs() < 1e-5);
    }
}
