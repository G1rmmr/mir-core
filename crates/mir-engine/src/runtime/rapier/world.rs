//! Physics v2: one Rapier world holds every body of a scene world.
//!
//! Static bodies and tiles are fixed colliders without a parent body, every dynamic body is
//! a Rapier body (Rapier also integrates its rotation), each kinematic body is a kinematic,
//! position-based body that follows its velocity and scripts, and each player controller
//! with a body is a kinematic, position-based body that a kinematic character controller
//! moves. A body collides as a box of its visual size times its scale, or as the shapes of
//! its `mir.collider`: one collider per shape and per polyline segment, all on the body.
//! Reserved rows (spawn slots, persistent subtrees, additive scenes) are inserted disabled
//! at load and enabled when they enter the world, so nothing is inserted during play.
//!
//! The game's transforms and velocities stay the source of truth between ticks: before the
//! step a body is moved only where the game moved it (a script, a respawn, a spawn), and
//! after the step the dynamic bodies are written back. Characters follow the game: the
//! kinematic tick moves them with the character controller and their bodies take the
//! result.
mod character;
mod dynamics;
mod joints;
pub(super) mod one_way;
mod platform;
pub(in crate::runtime) mod queries;
#[cfg(test)]
mod strips_tests;

use super::{Preparation, angle_of, coordinates};
use crate::runtime::{EntityId, Runtime, events::ContactInfo, physics::parent_matrix};
use crate::{BodyKind, PhysicsVersion, collider::{Collider2D, ColliderShape}};
#[cfg(feature = "zero-alloc")]
use rapier2d::control::CharacterWorkspace;
use rapier2d::control::{CharacterCollision, CharacterLength, KinematicCharacterController};
use rapier2d::parry::bounding_volume::BoundingVolume;
use rapier2d::prelude::*;

/// Most collisions one character move keeps; further ones are dropped and the world
/// reports that once.
pub(crate) const CHARACTER_HITS: usize = 16;

/// Gap the character controller keeps between a character and what it meets, in world
/// units.
const CHARACTER_OFFSET: f32 = 0.01;

/// Largest gap between a character and a static collider that still counts as touching
/// it: the controller stops the character its offset away.
const RESTING_GAP: f32 = CHARACTER_OFFSET + 1e-3;

/// Smallest half extent of a collider, in world units.
const MIN_HALF: f32 = 0.0001;

#[derive(Clone, Copy)]
enum Kind {
    /// Colliders without a parent body, the row's parts.
    Fixed,
    Dynamic(RigidBodyHandle),
    /// A kinematic body: each step drives it from the game's transform by the game's
    /// velocity and its constant angular velocity.
    Kinematic(RigidBodyHandle),
    Character(RigidBodyHandle),
}

/// A collider of a row and where it sits in the entity's frame (world units, turning with
/// the entity, unscaled). A fixed row places its parentless colliders from it.
struct Part {
    collider: ColliderHandle,
    offset: Vector,
    angle: f32,
    /// Only asymmetric geometry needs another shape. Keep both references so a scene
    /// change or a rewind never has to rebuild a hull or allocate a new segment.
    orientations: Option<[SharedShape; 2]>,
}

impl Part {
    fn local_pose(&self, reversed: bool) -> (Vector, f32) {
        if reversed {
            (Vector::new(self.offset.x, -self.offset.y), -self.angle)
        } else {
            (self.offset, self.angle)
        }
    }

    /// The character sweep runs before Rapier propagates body changes. Compose the
    /// current local pose (including reflection) and refresh the leaf without
    /// consuming the next broad-phase pair update.
    fn refresh_query(&self, world: &mut PhysicsWorld) {
        let collider = &mut world.colliders[self.collider];
        if let Some(parent) = collider.parent() {
            let pose = world.bodies[parent].position() * collider.position_wrt_parent().unwrap();
            collider.set_position(pose);
        }
        let params = &world.integration_parameters;
        let bounds = collider.compute_broad_phase_aabb(params, &world.bodies);
        world.broad_phase.set_aabb(params, self.collider, bounds);
    }
}

fn orientations(shape: &SharedShape) -> Option<[SharedShape; 2]> {
    let flip = |p: Vector| Vector::new(p.x, -p.y);
    let other = if let Some(line) = shape.as_segment() {
        SharedShape::segment(flip(line.a), flip(line.b))
    } else {
        let polygon = shape.as_convex_polygon()?;
        let corners = polygon.points().iter().rev().copied().map(flip).collect();
        SharedShape::convex_polyline(corners).expect("reflection preserves a validated hull")
    };
    Some([shape.clone(), other])
}

struct Row {
    entity: EntityId,
    kind: Kind,
    /// The row's colliders: `parts[first_part..first_part + part_count]`.
    first_part: u32,
    part_count: u32,
    /// Handedness baked into explicit collider geometry at load. A visual box has
    /// no local offset and is invariant under reflection.
    initial_mirror: Option<bool>,
    /// Visual dimensions for an implicit box; explicit shapes keep world units.
    implicit_size: Option<[f32; 3]>,
    fixed_mass: Option<f32>,
    reversed: bool,
    /// A kinematic row that entered the world, or that a persistent node carried in over,
    /// jumps to the game's transform at the next step instead of being driven there.
    teleport: bool,
    /// A successful script callback explicitly selected a pathless placement.
    /// This is independent of the compulsory placement of newly admitted rows.
    script_teleport: bool,
    /// Whether the row is in the world. Authored rows always are; reserved rows are while
    /// spawned or loaded.
    active: bool,
    /// Whether the row is in the world at load, as a rewind puts it back.
    #[cfg_attr(not(feature = "zero-alloc"), allow(dead_code))]
    authored: bool,
    /// Starting angular velocity in radians per second, given back when a reserved row is
    /// enabled again; a kinematic row turns at this rate.
    angular_velocity: f32,
    /// Reference velocity for kinematic commands. The solver only exposes a
    /// finite difference of the last two poses, subject to roundoff.
    initial_velocity: [f32; 2],
}

impl Row {
    fn parts(&self) -> std::ops::Range<usize> {
        let first = self.first_part as usize;
        first..first + self.part_count as usize
    }

    fn implicit_half(&self, matrix: glam::Mat4, current: Vector) -> Option<Vector> {
        let size = self.implicit_size?;
        let half = if matches!(self.kind, Kind::Character(_)) {
            Vector::from_array(crate::fields::collider_size(matrix, size).map(|v| (v * 0.5).max(MIN_HALF)))
        } else {
            body_half(matrix, size)
        };
        // Rotation and world/local round trips can change the length by a few ulps.
        // Avoid dirtying mass/BVH data on every tick of ordinary rotation.
        let same = (half - current).abs().cmple(current.max(half) * 1e-6).all();
        Some(if same { current } else { half })
    }

    /// Called before casts and the solver. The implicit cuboid owns its buffer.
    /// Shared explicit geometry is never mutated.
    fn sync_size(&self, matrix: glam::Mat4, parts: &[Part], world: &mut PhysicsWorld) -> bool {
        if self.implicit_size.is_none() {
            return false;
        }
        let handle = parts[self.first_part as usize].collider;
        let current = world.colliders[handle].shape().as_cuboid().unwrap().half_extents;
        let half = self.implicit_half(matrix, current).unwrap();
        if current == half {
            return false;
        }
        let collider = &mut world.colliders[handle];
        collider.shape_mut().as_cuboid_mut().unwrap().half_extents = half;
        if let Some(mass) = self.fixed_mass {
            // Keep the total authored mass while updating the shape's inertia.
            collider.set_density(mass / collider.volume());
        }
        if let Kind::Dynamic(handle) = self.kind {
            // Shape/mass changes must take effect before queued impulses.
            world.bodies[handle].recompute_mass_properties_from_colliders(&world.colliders);
            world.bodies[handle].wake_up(true);
        }
        true
    }

    /// A carried transform can have the opposite handedness from the authored copy.
    /// Measure it in world space so a reflected parent counts as well.
    fn sync_reflection(&mut self, matrix: glam::Mat4, parts: &[Part], world: &mut PhysicsWorld) -> bool {
        let Some(initial) = self.initial_mirror else {
            return false;
        };
        let reversed = initial != crate::collider::mirrored(matrix);
        if reversed == self.reversed {
            return false;
        }
        self.reversed = reversed;
        for part in &parts[self.parts()] {
            let collider = &mut world.colliders[part.collider];
            if let Some(shapes) = &part.orientations {
                collider.set_shape(shapes[usize::from(reversed)].clone());
            }
            if !matches!(self.kind, Kind::Fixed) {
                let (offset, angle) = part.local_pose(reversed);
                collider.set_position_wrt_parent(Pose::new(offset, angle));
            }
        }
        true
    }
}

struct Character {
    row: usize,
    body: RigidBodyHandle,
    // An implicit box queries the live collider and never shares its Arc.
    geometry: Option<[character::Geometry; 2]>,
    controller: KinematicCharacterController,
    grounded: bool,
    /// Whether the character controller moved the character this tick, from where its body
    /// stands. Any other change of place (a respawn, a script, a scene entry) teleports
    /// the body instead of driving it there.
    swept: bool,
    #[cfg(feature = "zero-alloc")]
    workspace: CharacterWorkspace,
}

/// One collision of a character move, read after the move.
#[derive(Clone, Copy)]
pub(in crate::runtime) struct CharacterHit {
    /// Storage slot of the entity hit, `None` for a tile.
    pub slot: Option<usize>,
    /// Surface witness on the hit collider in world coordinates.
    pub point: [f32; 2],
    /// Outward normal of the surface hit, pointing at the character.
    pub normal: [f32; 2],
    pub restitution: f32,
    pub friction: f32,
    /// The dynamic body hit, which the character can push.
    pub body: Option<RigidBodyHandle>,
    /// The collider hit; the controller can meet one collider in several iterations of a
    /// move, and only the first meeting is kept.
    collider: ColliderHandle,
}

pub(in crate::runtime) struct PhysicsV2 {
    world: Option<Box<PhysicsWorld>>,
    /// The world as prepared at load, which a rewind copies back in place.
    #[cfg(feature = "zero-alloc")]
    fresh: Option<Box<PhysicsWorldSnapshot>>,
    #[cfg(not(target_arch = "wasm32"))]
    executor: Option<super::executor::Executor>,
    rows: Vec<Row>,
    joints: joints::Joints,
    loads: dynamics::Loads,
    /// Poses just before the solver moves bodies, after teleports. Used only
    /// for this tick's sensor and goal casts, never carried into another tick.
    sweep_starts: Vec<Pose>,
    /// Stable row indices, including inactive spawn slots. Empty scenes pay no
    /// per-character scan over static geometry for platform motion.
    kinematics: Vec<usize>,
    parts: Vec<Part>,
    /// Index in `rows` of each storage slot, `u32::MAX` for slots without a body.
    by_slot: Vec<u32>,
    characters: Vec<Character>,
    /// Stable authored run identities keyed by the load-time collider handle.
    /// Rapier snapshots preserve the handles on rewind.
    tile_runs: Vec<(ColliderHandle, crate::tilemap::GroundRunId)>,
    hits: Vec<CharacterHit>,
    /// A character move had more collisions than `hits` holds.
    dropped_hits: bool,
    reported_hits: bool,
}

/// Collider of a body without `mir.collider`: the visual size times the transform's scale.
fn body_half(matrix: glam::Mat4, size: [f32; 3]) -> Vector {
    Vector::new(
        (matrix.x_axis.truncate().length() * size[0] * 0.5).max(MIN_HALF),
        (matrix.y_axis.truncate().length() * size[1] * 0.5).max(MIN_HALF),
    )
}

fn body_shape(matrix: glam::Mat4, size: [f32; 3]) -> ColliderBuilder {
    let half = body_half(matrix, size);
    ColliderBuilder::cuboid(half.x, half.y)
}

/// A collider a row inserts, and where it sits in the entity's frame.
struct Piece {
    builder: ColliderBuilder,
    offset: Vector,
    angle: f32,
}

/// The colliders of a body: the box of [`body_shape`] without `mir.collider`, else one per
/// shape and one per polyline segment, with the collider's material and the body's where
/// the collider leaves it out. A mirroring `matrix` flips the shapes in y, to be turned by
/// the angle of the matrix's x axis (see [`crate::collider::mirrored`]). Runs at load only:
/// convex hulls allocate.
fn pieces(
    collider: Option<&Collider2D>,
    matrix: glam::Mat4,
    size: [f32; 3],
    body: &crate::Body,
    out: &mut Vec<Piece>,
) {
    out.clear();
    let Some(collider) = collider else {
        out.push(Piece {
            builder: dynamics::material(body_shape(matrix, size), body, None),
            offset: Vector::ZERO,
            angle: 0.,
        });
        return;
    };
    let flip = if crate::collider::mirrored(matrix) { -1. } else { 1. };
    let point = |[x, y]: [f32; 2]| Vector::new(x, y * flip);
    let mut push = |builder: ColliderBuilder, offset: [f32; 2], angle: f32| {
        out.push(Piece {
            builder: dynamics::material(builder, body, Some(collider))
                .density(collider.density)
                .sensor(collider.sensor)
                .active_hooks(one_way::hooks(collider.one_way)),
            offset: point(offset),
            angle: angle.to_radians() * flip,
        });
    };
    for shape in &collider.shapes {
        match shape {
            ColliderShape::Box {
                size,
                offset,
                angle,
            } => push(
                ColliderBuilder::cuboid(size[0] * 0.5, size[1] * 0.5),
                *offset,
                *angle,
            ),
            ColliderShape::Circle { radius, offset } => {
                push(ColliderBuilder::ball(*radius), *offset, 0.)
            }
            ColliderShape::Capsule {
                radius,
                height,
                offset,
                angle,
            } => push(
                ColliderBuilder::capsule_y((height * 0.5 - radius).max(0.), *radius),
                *offset,
                *angle,
            ),
            ColliderShape::Convex { points } => {
                // Validation asks for sides and corner turns parry keeps, so the polygon
                // has every point. Flipped, the points run backwards to stay
                // counterclockwise.
                let mut corners: Vec<Vector> = points.iter().copied().map(point).collect();
                if flip < 0. {
                    corners.reverse();
                }
                let builder = ColliderBuilder::convex_polyline(corners)
                    .expect("validated convex points make a polygon");
                push(builder, [0.; 2], 0.);
            }
            ColliderShape::Polyline { points, closed } => {
                let last = closed.then(|| [points[points.len() - 1], points[0]]);
                for pair in points
                    .windows(2)
                    .map(|pair| [pair[0], pair[1]])
                    .chain(last)
                {
                    push(
                        ColliderBuilder::segment(point(pair[0]), point(pair[1])),
                        [0.; 2],
                        0.,
                    );
                }
            }
        }
    }
}

/// World pose of a part at `offset`, turned by `local`, of an entity at `center` turned
/// by `angle`. A part at the entity origin takes the entity's pose exactly.
fn place(center: Vector, angle: f32, offset: Vector, local: f32) -> (Vector, f32) {
    if offset == Vector::ZERO && local == 0. {
        return (center, angle);
    }
    (
        center + Rotation::from_angle(angle).transform_vector(offset),
        angle + local,
    )
}

/// The part's position on its parent body, or none at the body origin.
fn on_body(builder: ColliderBuilder, offset: Vector, angle: f32) -> ColliderBuilder {
    if offset == Vector::ZERO && angle == 0. {
        builder
    } else {
        builder.position(Pose::new(offset, angle))
    }
}

/// Collider user data: storage slot plus one, 0 for tiles.
fn slot_data(slot: usize) -> u128 {
    slot as u128 + 1
}

fn data_slot(data: u128) -> Option<usize> {
    data.checked_sub(1).map(|slot| slot as usize)
}

/// Difference of two angles in radians, folded into [0, π].
fn angle_between(a: f32, b: f32) -> f32 {
    let difference = (a - b).rem_euclid(std::f32::consts::TAU);
    difference.min(std::f32::consts::TAU - difference)
}

impl PhysicsV2 {
    fn world(&self) -> &PhysicsWorld {
        self.world.as_deref().expect("physics v2 world is available")
    }

    /// Upper bound for the obstacle list, including every reserved spawn slot.
    pub(in crate::runtime) fn fixed_part_capacity(&self) -> usize {
        self.rows.iter().filter(|row| matches!(row.kind, Kind::Fixed))
            .map(|row| row.part_count as usize).sum()
    }

    /// Whether storage slot `slot` holds a dynamic or kinematic body this world moves.
    pub(in crate::runtime) fn owns(&self, slot: usize) -> bool {
        self.row(slot)
            .is_some_and(|row| matches!(row.kind, Kind::Dynamic(_) | Kind::Kinematic(_)))
    }

    fn row(&self, slot: usize) -> Option<&Row> {
        let index = *self.by_slot.get(slot)?;
        self.rows.get(index as usize)
    }

    pub(in crate::runtime) fn has_authored_shape(&self, slot: usize) -> bool {
        self.row(slot).is_some_and(|row| row.initial_mirror.is_some())
    }

    fn capture_sweep_starts(&mut self) {
        let world = self.world.as_deref().expect("physics world is available");
        for (row, start) in self.rows.iter().zip(&mut self.sweep_starts) {
            if let Kind::Dynamic(h) | Kind::Character(h) | Kind::Kinematic(h) = row.kind {
                *start = *world.bodies[h].position();
            }
        }
    }

    /// A linear cast is exact for translation. Do not sweep a final orientation
    /// backwards through space that a rotating body may never have occupied.
    pub(in crate::runtime) fn translation_since_step(
        &self,
        handle: EntityId,
        matrix: glam::Mat4,
        contacts: &crate::storage::SparseSet<crate::runtime::physics::Contact>,
    ) -> Option<Vector> {
        let Some(row) = self.row(handle.slot()) else {
            // A controller without a body is driven directly by the input step.
            let Some(sample) = contacts.get(handle) else { return Some(Vector::ZERO) };
            return (!sample.respawned).then(|| Vector::new(
                matrix.w_axis.x - sample.start.x, matrix.w_axis.y - sample.start.y,
            ));
        };
        let (Kind::Dynamic(h) | Kind::Character(h) | Kind::Kinematic(h)) = row.kind else {
            return Some(Vector::ZERO);
        };
        let index = self.by_slot[row.entity.slot()] as usize;
        let start = self.sweep_starts.get(index)?;
        let end = self.world().bodies[h].position();
        (angle_between(start.rotation.angle(), end.rotation.angle()) <= 1e-5)
            .then(|| end.translation - start.translation)
    }

    /// Index of the character controller that moves slot `slot`.
    pub(in crate::runtime) fn character(&self, slot: usize) -> Option<usize> {
        match self.row(slot)?.kind {
            Kind::Character(body) => self.characters.iter().position(|c| c.body == body),
            _ => None,
        }
    }

    /// Collisions of the latest [`Self::move_character`].
    pub(in crate::runtime) fn hits(&self) -> &[CharacterHit] {
        &self.hits
    }

    /// Moves character `character` from `start` by `translation` against every enabled
    /// collider its collision groups meet, and returns where it ends and whether it stands
    /// on ground, and whether a moving platform supported it. Collisions are
    /// in [`Self::hits`].
    pub(in crate::runtime) fn move_character(
        &mut self,
        character: usize,
        start: glam::Vec3,
        matrix: glam::Mat4,
        translation: [f32; 2],
        groups: InteractionGroups,
    ) -> (glam::Vec3, bool, bool) {
        let state = &mut self.characters[character];
        let world = self.world.as_deref_mut().expect("physics v2 world is available");
        // A move that starts away from the body (the game placed the character since the
        // last step) teleports the body there first, so the step does not drive it across
        // the gap at a huge kinematic velocity.
        let from = Vector::new(start.x, start.y);
        let row = &mut self.rows[state.row];
        let reflected = row.sync_reflection(matrix, &self.parts, world);
        let resized = row.sync_size(matrix, &self.parts, world);
        let body = &mut world.bodies[state.body];
        let moved = (body.translation() - from).length_squared() > 1e-10;
        let angle = coordinates(matrix).1;
        let turned = row.initial_mirror.is_some()
            && angle_between(body.rotation().angle(), angle) > 1e-5;
        if moved {
            body.set_translation(from, true);
        }
        if turned {
            body.set_rotation(Rotation::from_angle(angle), true);
        }
        if moved || turned || reflected || resized {
            for part in &self.parts[row.parts()] {
                part.refresh_query(world);
            }
        }
        state.swept = true;
        let world = &*world;
        let (shape, pose) = character::query_geometry(
            state.geometry.as_ref(), state.body, row, &self.parts, world, from,
        );
        // All parts share their body's material, including any collider overrides.
        let player = &world.colliders[self.parts[row.first_part as usize].collider];
        let (desired, riding) = platform::transport(
            world,
            self.kinematics.iter().map(|&index| &self.rows[index]),
            &self.parts,
            shape,
            pose,
            Vector::from_array(translation),
            groups,
            state.controller.max_slope_climb_angle,
        );
        // One-way passage depends on the character's own motion before platform carry.
        let enabled = |_: ColliderHandle, collider: &Collider| {
            collider.is_enabled() && one_way::blocks(collider, world, shape, &pose, translation[1])
        };
        let filter = QueryFilter::new()
            .exclude_sensors()
            .exclude_rigid_body(state.body)
            .groups(groups)
            .predicate(&enabled);
        let queries = world.broad_phase.as_query_pipeline(
            world.narrow_phase.query_dispatcher(),
            &world.bodies,
            &world.colliders,
            filter,
        );
        self.hits.clear();
        let (hits, dropped) = (&mut self.hits, &mut self.dropped_hits);
        let events = |collision: CharacterCollision| {
            if hits.iter().any(|hit| hit.collider == collision.handle) {
                return;
            }
            if hits.len() >= CHARACTER_HITS {
                *dropped = true;
                return;
            }
            let collider = &world.colliders[collision.handle];
            let normal = collision.hit.normal1;
            hits.push(CharacterHit {
                slot: data_slot(collider.user_data),
                point: collision.hit.witness1.to_array(),
                normal: [normal.x, normal.y],
                restitution: CoefficientCombineRule::combine(
                    player.restitution(), collider.restitution(),
                    player.restitution_combine_rule(), collider.restitution_combine_rule(),
                ),
                friction: CoefficientCombineRule::combine(
                    player.friction(), collider.friction(),
                    player.friction_combine_rule(), collider.friction_combine_rule(),
                ),
                body: collider
                    .parent()
                    .filter(|&body| world.bodies[body].is_dynamic()),
                collider: collision.handle,
            });
        };
        // Platform transport already includes this tick's target. Don't also integrate
        // Rapier's previous kinematic velocity as friction.
        #[cfg(feature = "zero-alloc")]
        let movement = state.controller.move_shape_with(
            0.,
            &queries,
            shape,
            &pose,
            desired,
            &mut state.workspace,
            events,
        );
        #[cfg(not(feature = "zero-alloc"))]
        let movement = state
            .controller
            .move_shape(0., &queries, shape, &pose, desired, events);
        state.grounded = movement.grounded;
        (
            start + glam::Vec3::new(movement.translation.x, movement.translation.y, 0.),
            movement.grounded,
            riding,
        )
    }

    /// Sets the horizontal velocity of dynamic body `body`, which a character pushes.
    pub(in crate::runtime) fn push(&mut self, body: RigidBodyHandle, speed: f32) {
        let world = self.world.as_deref_mut().expect("physics v2 world is available");
        let body = &mut world.bodies[body];
        let velocity = body.linvel();
        body.set_linvel(Vector::new(speed, velocity.y), true);
    }

    /// Puts the body of storage slot `slot` into the world or takes it out. A dynamic body
    /// that enters gets back its starting angular velocity; the next tick moves it to the
    /// row's transform and velocity. A kinematic body that enters jumps to its transform
    /// at the next step.
    pub(in crate::runtime) fn set_active(&mut self, slot: usize, active: bool) {
        let Some(&index) = self.by_slot.get(slot) else {
            return;
        };
        let Some(row) = self.rows.get_mut(index as usize) else {
            return;
        };
        if row.active != active {
            self.loads.cancel(index as usize);
        }
        row.active = active;
        let world = self.world.as_deref_mut().expect("physics v2 world is available");
        match row.kind {
            Kind::Fixed => {
                // Enable together with the new pose and the query bounds during sync.
                if !active {
                    for part in &self.parts[row.parts()] {
                        world.colliders[part.collider].set_enabled(false);
                    }
                }
            }
            Kind::Dynamic(body) | Kind::Character(body) => {
                let body = &mut world.bodies[body];
                body.set_enabled(active);
                if active {
                    body.set_angvel(row.angular_velocity, true);
                }
            }
            Kind::Kinematic(body) => {
                world.bodies[body].set_enabled(active);
                row.teleport = active;
                row.script_teleport = false;
            }
        }
    }

    /// Makes the kinematic body in slot `slot` jump to its entity's transform at the next
    /// step, as a carried persistent node puts it where it was in the last scene. A script
    /// that moves it drives it there instead, pushing dynamic bodies on the way.
    pub(in crate::runtime) fn place(&mut self, slot: usize) {
        let Some(&index) = self.by_slot.get(slot) else {
            return;
        };
        if let Some(row) = self.rows.get_mut(index as usize)
            && matches!(row.kind, Kind::Kinematic(_))
        {
            row.teleport = true;
        }
    }

    /// Whether the script's generational handle names an active non-character
    /// kinematic body in this world.
    pub(in crate::runtime) fn accepts_teleport(&self, entity: EntityId) -> bool {
        self.row(entity.slot()).is_some_and(|row| {
            row.active && row.entity == entity && matches!(row.kind, Kind::Kinematic(_))
        })
    }

    /// Set or cancel the explicit placement mode. Ordinary script position writes
    /// cannot cancel the compulsory placement of a newly admitted row.
    pub(in crate::runtime) fn script_placement(&mut self, entity: EntityId, teleport: bool) {
        if self.accepts_teleport(entity) {
            let index = self.by_slot[entity.slot()] as usize;
            self.rows[index].script_teleport = teleport;
        }
    }

    /// Angular velocity of the dynamic body in slot `slot`, for a persistent node leaving
    /// the world.
    pub(in crate::runtime) fn angular_velocity(&self, slot: usize) -> Option<f32> {
        match self.row(slot)? {
            Row {
                kind: Kind::Dynamic(body),
                active: true,
                ..
            } => Some(self.world().bodies[*body].angvel()),
            _ => None,
        }
    }

    /// Gives the dynamic body in slot `slot` a carried angular velocity.
    pub(in crate::runtime) fn set_angular_velocity(&mut self, slot: usize, velocity: f32) {
        if let Some(Row {
            kind: Kind::Dynamic(body),
            ..
        }) = self.row(slot)
        {
            let body = *body;
            let world = self.world.as_deref_mut().expect("physics v2 world is available");
            world.bodies[body].set_angvel(velocity, true);
        }
    }

    /// Whether the world can return to its load state in place.
    pub(in crate::runtime) fn rewindable(&self) -> bool {
        #[cfg(feature = "zero-alloc")]
        return self.fresh.is_some();
        #[cfg(not(feature = "zero-alloc"))]
        true
    }

    /// Writes the bit patterns of each body row's translation, angle, linear and angular
    /// velocity (in row order, inactive rows as one zero byte) and each character's ground
    /// contact into a state hash.
    pub(in crate::runtime) fn hash_state(
        &self,
        velocities: &crate::storage::SparseSet<[f32; 2]>,
        out: &mut impl std::io::Write,
    ) -> std::io::Result<()> {
        let world = self.world();
        for row in &self.rows {
            let (Kind::Dynamic(body) | Kind::Kinematic(body) | Kind::Character(body)) = row.kind
            else {
                continue;
            };
            out.write_all(&[u8::from(row.active)])?;
            if !row.active {
                continue;
            }
            let body = &world.bodies[body];
            let (position, velocity) = (body.translation(), body.linvel());
            for value in [
                position.x,
                position.y,
                body.rotation().angle(),
                velocity.x,
                velocity.y,
                body.angvel(),
            ] {
                out.write_all(&value.to_bits().to_le_bytes())?;
            }
            // A paused script or a scene transfer can change the velocity that
            // will receive the next impulse before Rapier sees it. Leave all
            // synchronized replay records byte-for-byte unchanged.
            let reference = match row.kind {
                Kind::Dynamic(_) => velocity.to_array(),
                Kind::Kinematic(_) => row.initial_velocity,
                _ => continue,
            };
            if let Some(&next) = velocities.get(row.entity)
                && next != reference
            {
                out.write_all(b"next_velocity")?;
                for v in next {
                    out.write_all(&v.to_bits().to_le_bytes())?;
                }
            }
        }
        for character in &self.characters {
            out.write_all(&[u8::from(character.grounded)])?;
        }
        // The pathless placement mode can survive paused ticks; identical poses
        // may then lead to different future motion. Keep legacy hashes unchanged.
        for (index, row) in self.rows.iter().enumerate() {
            if row.active && row.script_teleport {
                out.write_all(b"script_teleport")?;
                out.write_all(&(index as u64).to_le_bytes())?;
            }
        }
        self.loads.hash_state(out)?;
        self.joints.hash_state(world, out)
    }

    fn prepare(&mut self, preparation: Preparation) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(executor) = &mut self.executor {
            executor.run(&mut self.world, super::executor::Operation::Prepare(preparation));
            return;
        }
        super::prepare_world(
            self.world.as_mut().expect("physics v2 world is available"),
            preparation,
        );
    }

    fn step(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(executor) = &mut self.executor {
            executor.run(&mut self.world, super::executor::Operation::Step);
            return;
        }
        one_way::step(self.world.as_mut().expect("physics v2 world is available"));
    }
}

impl Runtime {
    fn world_matrix(&self, entity: EntityId) -> glam::Mat4 {
        parent_matrix(entity, &self.parents, &self.transforms)
            * self
                .transforms
                .get(entity)
                .expect("a body row keeps its transform")
                .matrix()
    }

    /// Builds the physics v2 world of a project that uses it: every authored body, the
    /// tiles, and every reserved row's body disabled.
    pub(in crate::runtime) fn prepare_physics_v2(&mut self) {
        if self.physics != PhysicsVersion::V2 {
            return;
        }
        let mut world = PhysicsWorld::new();
        world.gravity = Vector::from_array(self.gravity_factor);
        let mut rows = Vec::new();
        let mut parts = Vec::new();
        let mut by_slot = vec![u32::MAX; self.authored.entities.len()];
        let mut characters = Vec::new();
        let mut built = Vec::new();
        // Inserts `built` as the parentless colliders of a fixed row at `center`, turned by
        // `angle`, and returns the row's first part and part count.
        let fixed_parts = |world: &mut PhysicsWorld,
                               built: &mut Vec<Piece>,
                               parts: &mut Vec<Part>,
                               center: Vector,
                               angle: f32,
                               groups: InteractionGroups,
                               slot: usize,
                               enabled: bool| {
            let first = parts.len() as u32;
            for piece in built.drain(..) {
                let (translation, rotation) = place(center, angle, piece.offset, piece.angle);
                let mut builder = piece
                    .builder
                    .collision_groups(groups)
                    .user_data(slot_data(slot))
                    .translation(translation)
                    .rotation(rotation);
                if !enabled {
                    builder = builder.enabled(false);
                }
                parts.push(Part {
                    orientations: orientations(&builder.shape),
                    collider: world.insert_collider(builder, None),
                    offset: piece.offset,
                    angle: piece.angle,
                });
            }
            (first, parts.len() as u32 - first)
        };
        // Inserts `body` with `built` as its colliders and returns the body, its first part
        // and part count.
        let body_parts = |world: &mut PhysicsWorld,
                          built: &mut Vec<Piece>,
                          parts: &mut Vec<Part>,
                          body: RigidBodyBuilder,
                          mass: Option<f32>,
                          groups: InteractionGroups,
                          slot: usize| {
            let first = parts.len() as u32;
            let mut handle = None;
            let density = mass.map(|mass| dynamics::density_for_mass(built, mass));
            for piece in built.drain(..) {
                let builder = on_body(piece.builder, piece.offset, piece.angle)
                    .collision_groups(groups)
                    .user_data(slot_data(slot));
                let builder = match density {
                    Some(density) => builder.density(density),
                    None => builder,
                };
                let orientations = orientations(&builder.shape);
                let collider = match handle {
                    None => {
                        let (body, collider) = world.insert(body.clone(), builder);
                        handle = Some(body);
                        collider
                    }
                    Some(body) => world.insert_collider(builder, Some(body)),
                };
                parts.push(Part {
                    collider,
                    orientations,
                    offset: piece.offset,
                    angle: piece.angle,
                });
            }
            let handle = handle.unwrap_or_else(|| world.insert_body(body));
            (handle, first, parts.len() as u32 - first)
        };
        for body in &self.fixed {
            let matrix = self.world_matrix(body.handle);
            let (center, angle) = coordinates(matrix);
            let slot = body.handle.slot();
            let source = &self.authored.entities[slot];
            pieces(
                source.collider.as_ref(),
                matrix,
                body.size,
                source.body.as_ref().expect("fixed rows have an authored body"),
                &mut built,
            );
            let (first_part, part_count) = fixed_parts(
                &mut world,
                &mut built,
                &mut parts,
                center,
                angle,
                source.gameplay.collision_groups(),
                slot,
                true,
            );
            by_slot[slot] = rows.len() as u32;
            rows.push(Row {
                entity: body.handle,
                kind: Kind::Fixed,
                first_part,
                part_count,
                initial_mirror: source.collider.as_ref().map(|_| crate::collider::mirrored(matrix)),
                implicit_size: source.collider.is_none().then_some(body.size),
                fixed_mass: None,
                reversed: false,
                teleport: false,
                script_teleport: false,
                active: true,
                authored: true,
                angular_velocity: 0.,
                initial_velocity: [0.; 2],
            });
        }
        let mut tile_runs = Vec::with_capacity(self.tile_colliders.len());
        let mut tile_boxes = self.tile_colliders.iter();
        crate::tilemap::for_each_ground_run_identified(
            &self.authored.tiles,
            &self.authored.layers,
            &mut Vec::new(),
            |id, _, _| {
            // Use the same load-time boxes as v1 and all other scene consumers.
            let &(center, size, restitution, friction) =
                tile_boxes.next().expect("one run identity per tile collider");
            let handle = world.insert_collider(
                ColliderBuilder::cuboid(size[0] * 0.5, size[1] * 0.5)
                .restitution(restitution)
                .friction(friction)
                .restitution_combine_rule(CoefficientCombineRule::Max)
                .friction_combine_rule(CoefficientCombineRule::Max)
                .collision_groups(crate::gameplay::EntitySettings::default().collision_groups())
                .translation(Vector::new(center[0], center[1])),
                None,
            );
            tile_runs.push((handle, id));
        });
        debug_assert!(tile_boxes.next().is_none());
        tile_runs.sort_unstable_by_key(|(handle, _)| handle.into_raw_parts());
        // Colliders on dynamic, kinematic and character bodies, for the pair estimate.
        let mut moving = 0_usize;
        let dynamic = |body: &crate::Body, center: Vector, angle: f32| {
            let builder = RigidBodyBuilder::dynamic()
                .translation(center)
                .rotation(angle)
                .gravity_scale(body.gravity)
                .linvel(Vector::from_array(body.initial_velocity))
                .angvel(body.angular_velocity.to_radians())
                .linear_damping(body.linear_damping)
                .ccd_enabled(true);
            if body.lock_rotation { builder.lock_rotations() } else { builder }
        };
        let kinematic = |center: Vector, angle: f32| {
            RigidBodyBuilder::kinematic_position_based()
                .translation(center)
                .rotation(angle)
        };
        for entry in &self.moving {
            let entity = entry.handle;
            let slot = entity.slot();
            let source = &self.authored.entities[slot];
            let (Some(body), Some(size)) = (&entry.body, entry.size) else {
                continue;
            };
            let matrix = self.world_matrix(entity);
            let (center, angle) = coordinates(matrix);
            let groups = source.gameplay.collision_groups();
            let (kind, first_part, part_count) = if let Some(player) = &source.player_controller {
                let rotation = if source.collider.is_some() {
                    pieces(source.collider.as_ref(), matrix, size, body, &mut built);
                    angle
                } else {
                    // Preserve the unrotated visual AABB used by existing controllers.
                    let half = crate::fields::collider_size(matrix, size).map(|v| (v * 0.5).max(MIN_HALF));
                    built.clear();
                    built.push(Piece {
                        builder: dynamics::material(
                            ColliderBuilder::cuboid(half[0], half[1]),
                            body,
                            None,
                        ),
                        offset: Vector::ZERO,
                        angle: 0.,
                    });
                    0.
                };
                let (handle, first, count) = body_parts(
                    &mut world,
                    &mut built,
                    &mut parts,
                    kinematic(center, rotation),
                    None,
                    groups,
                    slot,
                );
                let shapes = &parts[first as usize..(first + count) as usize];
                characters.push(Character {
                    geometry: source.collider.as_ref().map(|_| [false, true].map(|flip| character::Geometry::prepare(shapes, &world, flip))),
                    controller: character::controller(player.tuning, source.collider.is_some()),
                    row: rows.len(),
                    body: handle,
                    grounded: false,
                    swept: false,
                    #[cfg(feature = "zero-alloc")]
                    workspace: CharacterWorkspace::with_capacity(2),
                });
                (Kind::Character(handle), first, count)
            } else {
                let builder = match body.kind {
                    BodyKind::Dynamic => dynamic(body, center, angle),
                    BodyKind::Kinematic => kinematic(center, angle),
                    BodyKind::Static => continue,
                };
                pieces(source.collider.as_ref(), matrix, size, body, &mut built);
                let (handle, first, count) =
                    body_parts(&mut world, &mut built, &mut parts, builder, body.mass, groups, slot);
                let kind = if body.kind == BodyKind::Dynamic {
                    Kind::Dynamic(handle)
                } else {
                    Kind::Kinematic(handle)
                };
                (kind, first, count)
            };
            moving += part_count as usize;
            by_slot[slot] = rows.len() as u32;
            rows.push(Row {
                entity,
                kind,
                first_part,
                part_count,
                initial_mirror: source.collider.as_ref().map(|_| crate::collider::mirrored(matrix)),
                implicit_size: source.collider.is_none().then_some(size),
                fixed_mass: if matches!(kind, Kind::Dynamic(_)) && source.collider.is_none() { body.mass } else { None },
                reversed: false,
                teleport: false,
                script_teleport: false,
                active: true,
                authored: true,
                angular_velocity: body.angular_velocity.to_radians(),
                initial_velocity: body.initial_velocity,
            });
        }
        let mut disabled = 0;
        // A reserved row is not linked to its parent until it enters the world; its
        // collider takes the scale of its template chain (a spawn moves and turns the
        // root, which leaves the scale alone).
        let template_matrix = |offset: usize| {
            let mut matrix = self.row_templates[offset].transform.matrix();
            let row = self.authored_count + offset;
            let Some(spawner) = self.spawner.as_deref() else {
                return matrix;
            };
            let Some(&slot) = row
                .checked_sub(spawner.first_row)
                .and_then(|index| spawner.row_slot.get(index))
            else {
                return matrix;
            };
            let slot = &spawner.slots[slot as usize];
            let parents = &spawner.prefabs[usize::from(slot.prefab)].parents;
            let mut node = row - slot.first_row as usize;
            while let Some(parent) = parents[node] {
                let parent_row = slot.first_row as usize + usize::from(parent);
                matrix = self.row_templates[parent_row - self.authored_count]
                    .transform
                    .matrix()
                    * matrix;
                node = usize::from(parent);
            }
            matrix
        };
        for (offset, template) in self.row_templates.iter().enumerate() {
            let (Some(body), Some(size)) = (&template.body, template.size) else {
                continue;
            };
            let entity = self.row_handles[self.authored_count + offset];
            let slot = entity.slot();
            let matrix = template_matrix(offset);
            let (center, angle) = coordinates(matrix);
            let source = &self.authored.entities[slot];
            let groups = source.gameplay.collision_groups();
            pieces(source.collider.as_ref(), matrix, size, body, &mut built);
            let pieces = built.len();
            let (kind, first_part, part_count) = match body.kind {
                BodyKind::Static => {
                    let (first, count) = fixed_parts(
                        &mut world,
                        &mut built,
                        &mut parts,
                        center,
                        angle,
                        groups,
                        slot,
                        false,
                    );
                    (Kind::Fixed, first, count)
                }
                BodyKind::Dynamic | BodyKind::Kinematic => {
                    moving += pieces;
                    let builder = if body.kind == BodyKind::Dynamic {
                        dynamic(body, center, angle)
                    } else {
                        kinematic(center, angle)
                    }
                    .enabled(false);
                    let (handle, first, count) =
                        body_parts(&mut world, &mut built, &mut parts, builder, body.mass, groups, slot);
                    let kind = if body.kind == BodyKind::Dynamic {
                        Kind::Dynamic(handle)
                    } else {
                        Kind::Kinematic(handle)
                    };
                    (kind, first, count)
                }
            };
            disabled += pieces;
            by_slot[slot] = rows.len() as u32;
            rows.push(Row {
                entity,
                kind,
                first_part,
                part_count,
                initial_mirror: source.collider.as_ref().map(|_| crate::collider::mirrored(matrix)),
                implicit_size: source.collider.is_none().then_some(size),
                fixed_mass: if matches!(kind, Kind::Dynamic(_)) && source.collider.is_none() { body.mass } else { None },
                reversed: false,
                teleport: false,
                script_teleport: false,
                active: false,
                authored: false,
                angular_velocity: body.angular_velocity.to_radians(),
                initial_velocity: body.initial_velocity,
            });
        }
        // A wide plank can contact a whole polyline at once, and several planks can
        // land on different polylines in the same step. Keep the usual per-mover
        // budget and share the room for all the remaining segments across the world.
        // This adds the segment count once to the pair/island budget instead of
        // multiplying it by the number of moving colliders.
        const USUAL_SEGMENTS: usize = 56;
        let colliders = world.colliders.len();
        let segments = world
            .colliders
            .iter()
            .filter(|(_, collider)| collider.shape().as_segment().is_some())
            .count();
        let per_mover = 8 + segments.min(USUAL_SEGMENTS);
        let extra = segments.saturating_sub(USUAL_SEGMENTS);
        let pairs = moving
            .saturating_mul(colliders - moving)
            .saturating_add(moving * moving.saturating_sub(1) / 2)
            .min(moving.saturating_mul(per_mover).saturating_add(extra));
        let mut physics = PhysicsV2 {
            world: Some(Box::new(world)),
            #[cfg(feature = "zero-alloc")]
            fresh: None,
            #[cfg(not(target_arch = "wasm32"))]
            executor: super::executor::Executor::new(),
            kinematics: rows.iter().enumerate().filter_map(|(index, row)| {
                matches!(row.kind, Kind::Kinematic(_)).then_some(index)
            }).collect(),
            joints: joints::Joints::default(),
            loads: dynamics::Loads::new(&rows),
            sweep_starts: if self.authored.entities.iter().any(|e| e.emits_sensor_events() || e.goal_rule().is_some()) {
                vec![Pose::IDENTITY; rows.len()]
            } else {
                Vec::new()
            },
            rows,
            parts,
            by_slot,
            characters,
            tile_runs,
            hits: Vec::with_capacity(CHARACTER_HITS),
            dropped_hits: false,
            reported_hits: false,
        };
        joints::prepare(&mut physics, self);
        let bodies = physics.world().bodies.len();
        // Script queries, sensors and goals may touch a convex shape on the
        // calling thread even if a worker owns the rigid-body step.
        #[cfg(feature = "zero-alloc")]
        rapier2d::parry::query::epa::reserve_thread_workspace();
        // A fixed collider (a floor, a polyline segment) may neighbour every moving
        // collider in the broad phase, and a moving one some fixed colliders and segments
        // too.
        // One mover may span several adjoining strips. Broad-phase preparation
        // caps fixed-collider adjacency separately, so a static segment does not
        // reserve a list of its fixed neighbors.
        let neighbors = moving.saturating_add(per_mover).min(64).saturating_add(extra)
            .min(colliders.saturating_sub(1));
        physics.prepare(Preparation::Counts {
            pairs,
            disabled,
            bodies,
            neighbors,
        });
        #[cfg(feature = "zero-alloc")]
        {
            physics.fresh = Some(Box::new(physics.world().snapshot()));
            let world = physics.world.as_deref_mut().unwrap();
            for row in &physics.rows {
                if row.implicit_size.is_some() {
                    world.colliders.detach_shape(physics.parts[row.first_part as usize].collider);
                }
            }
        }
        if self.gameplay.enabled() {
            let read = std::rc::Rc::get_mut(&mut self.gameplay.read)
                .expect("world is not shared during construction");
            read.queries = Some(queries::Snapshot::new(&physics, self.tile_colliders.len()));
        }
        self.physics_v2 = Some(Box::new(physics));
        self.prepare_shape_sensors();
    }

    /// Returns the physics v2 world to its state after [`Runtime::prepare_physics_v2`], for
    /// a rewind: in place with the `zero-alloc` feature, built again without it.
    pub(in crate::runtime) fn rewind_physics_v2(&mut self) {
        if self.physics != PhysicsVersion::V2 {
            return;
        }
        #[cfg(feature = "zero-alloc")]
        if let Some(physics) = &mut self.physics_v2 {
            physics
                .world
                .as_mut()
                .expect("physics v2 world is available")
                .restore(
                    physics
                        .fresh
                        .as_ref()
                        .expect("prepared physics v2 world has a snapshot"),
                );
            for row in &mut physics.rows {
                row.active = row.authored;
                row.teleport = false;
                row.script_teleport = false;
                row.reversed = false;
            }
            for character in &mut physics.characters {
                character.grounded = false;
                character.swept = false;
            }
            physics.loads.clear();
            physics.dropped_hits = false;
            physics.reported_hits = false;
        }
        #[cfg(not(feature = "zero-alloc"))]
        self.prepare_physics_v2();
    }

    /// Moves the colliders and bodies the game moved since the last step: static bodies
    /// follow their transforms and open doors disable theirs, and dynamic bodies take a
    /// position, angle or velocity a script, a respawn or a spawn gave them.
    pub(in crate::runtime) fn sync_physics_v2(&mut self, dt: f32) {
        let Some(physics) = self.physics_v2.as_deref_mut() else {
            return;
        };
        joints::sync(physics, &self.parents, &self.transforms);
        let world = physics.world.as_deref_mut().expect("physics v2 world is available");
        for row in &mut physics.rows {
            match row.kind {
                Kind::Fixed => {
                    let parts = &physics.parts[row.parts()];
                    let enabled = row.active && self.puzzle.door_open(row.entity) != Some(true);
                    if !enabled {
                        for part in parts {
                            if world.colliders[part.collider].is_enabled() {
                                world.colliders[part.collider].set_enabled(false);
                            }
                        }
                        continue;
                    }
                    let matrix = parent_matrix(row.entity, &self.parents, &self.transforms)
                        * self.transforms.get(row.entity).unwrap().matrix();
                    let (center, angle) = coordinates(matrix);
                    let changed = row.sync_reflection(matrix, &physics.parts, world)
                        | row.sync_size(matrix, &physics.parts, world);
                    for part in parts {
                        let (offset, local) = part.local_pose(row.reversed);
                        let (translation, angle) = place(center, angle, offset, local);
                        let rotation = Rotation::from_angle(angle);
                        let collider = &world.colliders[part.collider];
                        if changed || !collider.is_enabled()
                            || collider.translation() != translation
                            || collider.rotation() != rotation
                        {
                            let collider = &mut world.colliders[part.collider];
                            collider.set_enabled(true);
                            collider.set_translation(translation);
                            collider.set_rotation(rotation);
                            if !physics.characters.is_empty() {
                                part.refresh_query(world);
                            }
                        }
                        // NPCs and sound use the same active parts as the solver. Keep
                        // compound gaps open and read the pose after size/mirror sync.
                        let collider = &world.colliders[part.collider];
                        if !collider.is_sensor() {
                            let bounds = collider.compute_aabb();
                            let center = bounds.center();
                            self.collision_scratch.push((
                                [center.x, center.y, 0.],
                                (bounds.maxs - bounds.mins).to_array(),
                                collider.restitution(),
                                collider.friction(),
                            ));
                        }
                    }
                }
                Kind::Dynamic(handle) if row.active => {
                    let matrix = parent_matrix(row.entity, &self.parents, &self.transforms)
                        * self.transforms.get(row.entity).unwrap().matrix();
                    let reflected = row.sync_reflection(matrix, &physics.parts, world)
                        | row.sync_size(matrix, &physics.parts, world);
                    let (center, angle) = coordinates(matrix);
                    let velocity =
                        Vector::from_array(*self.velocities.get(row.entity).unwrap());
                    let body = &world.bodies[handle];
                    let moved = (body.translation() - center).length_squared() > 1e-10;
                    let turned = angle_between(body.rotation().angle(), angle) > 1e-5;
                    let accelerated = body.linvel() != velocity;
                    if moved || turned || accelerated {
                        let body = &mut world.bodies[handle];
                        if moved {
                            body.set_translation(center, true);
                        }
                        if turned {
                            body.set_rotation(Rotation::from_angle(angle), true);
                        }
                        if accelerated {
                            body.set_linvel(velocity, true);
                        }
                    }
                    if (moved || turned || reflected) && !physics.characters.is_empty() {
                        for part in &physics.parts[row.parts()] {
                            part.refresh_query(world);
                        }
                    }
                }
                Kind::Character(_) if row.active && row.implicit_size.is_some() => {
                    let matrix = parent_matrix(row.entity, &self.parents, &self.transforms)
                        * self.transforms.get(row.entity).unwrap().matrix();
                    if row.sync_size(matrix, &physics.parts, world) {
                        for part in &physics.parts[row.parts()] {
                            part.refresh_query(world);
                        }
                    }
                }
                _ => {}
            }
        }
        // Kinematic bodies: from the game's transform (where the last step or a script put
        // them) by the game's velocity and their angular velocity over this step. Driving
        // the body there gives it that velocity, so it pushes dynamic bodies on the way.
        for &index in &physics.kinematics {
            let row = &mut physics.rows[index];
            let (Kind::Kinematic(handle), true) = (row.kind, row.active) else {
                continue;
            };
            let matrix = parent_matrix(row.entity, &self.parents, &self.transforms)
                * self.transforms.get(row.entity).unwrap().matrix();
            row.sync_reflection(matrix, &physics.parts, world);
            if row.sync_size(matrix, &physics.parts, world) && !physics.characters.is_empty() {
                for part in &physics.parts[row.parts()] {
                    part.refresh_query(world);
                }
            }
            let (center, angle) = coordinates(matrix);
            let velocity = Vector::from_array(*self.velocities.get(row.entity).unwrap());
            let body = &mut world.bodies[handle];
            let place = std::mem::take(&mut row.teleport);
            let script_teleport = std::mem::take(&mut row.script_teleport);
            if place || script_teleport {
                // Newly admitted rows and explicit script teleports start at the
                // requested transform, so only voluntary velocity drives the step.
                body.set_position(Pose::new(center, angle), true);
            }
            body.set_next_kinematic_position(Pose::new(
                center + velocity * dt,
                angle + row.angular_velocity * dt,
            ));
        }
        platform::prepare(physics);
    }

    /// Steps the physics v2 world: characters take the positions the kinematic tick gave
    /// them, physics fields act on dynamic bodies, Rapier steps, contacts are recorded and
    /// the dynamic bodies are written back to the game.
    pub(in crate::runtime) fn step_physics_v2(&mut self, dt: f32) {
        let Some(physics) = self.physics_v2.as_deref_mut() else {
            return;
        };
        if physics.dropped_hits && !physics.reported_hits {
            physics.reported_hits = true;
            self.pressure.world_report(
                &mut self.diagnostics,
                self.telemetry.tick,
                "character_hit_capacity",
                "physics",
                None,
                format_args!(
                    "A character collided with more than {CHARACTER_HITS} colliders in one move; the rest were ignored."
                ),
            );
        }
        let world = physics.world.as_deref_mut().expect("physics v2 world is available");
        for character in &mut physics.characters {
            let row = &physics.rows[character.row];
            let matrix = parent_matrix(row.entity, &self.parents, &self.transforms)
                * self.transforms.get(row.entity).unwrap().matrix();
            let center = Vector::new(matrix.w_axis.x, matrix.w_axis.y);
            let body = &mut world.bodies[character.body];
            if body.translation() == center {
                character.swept = false;
            } else if std::mem::take(&mut character.swept) {
                // The controller's move: the body moves there with its velocity.
                body.set_next_kinematic_translation(center);
            } else {
                // Placed by the game (a respawn, a script): the body jumps there and
                // pushes nothing on the way.
                body.set_translation(center, true);
            }
        }
        if !self.field_world.is_empty() {
            for row in &physics.rows {
                let (Kind::Dynamic(handle), true) = (row.kind, row.active) else {
                    continue;
                };
                let body = &world.bodies[handle];
                // Fields test world positions; only the depth comes from the game.
                let z = parent_matrix(row.entity, &self.parents, &self.transforms)
                    .transform_point3(self.transforms.get(row.entity).unwrap().position.into())
                    .z;
                let center = glam::Vec3::new(body.translation().x, body.translation().y, z);
                let (mut lift, mut drag) = (0., 0.);
                for (inverse, field) in &self.field_world {
                    if field.contains(*inverse, center) {
                        lift += field.buoyancy;
                        drag += field.drag;
                    }
                }
                if lift == 0. && drag == 0. {
                    continue;
                }
                let mut velocity = body.linvel();
                velocity.y += lift * dt;
                if drag > 0. {
                    velocity *= libm::expf(-drag * dt);
                }
                world.bodies[handle].set_linvel(velocity, true);
            }
        }
        world.integration_parameters.dt = dt;
        physics.loads.apply(&physics.rows, world);
        platform::restore(physics);
        physics.capture_sweep_starts();
        physics.step();
        physics.loads.finish(&physics.rows, physics.world.as_deref_mut().unwrap());
        if self.gameplay.reports_contacts() {
            platform::report_contacts(physics, &self.authored, &mut self.gameplay);
        }
        let world = physics.world.as_deref().expect("physics v2 world is available");
        if self.gameplay.reports_contacts() {
            for pair in world.contact_pairs().filter(|pair| pair.has_any_active_contact()) {
                let [Some(first), Some(second)] = [pair.collider1, pair.collider2]
                    .map(|handle| data_slot(world.colliders[handle].user_data))
                else {
                    continue;
                };
                let reports = |slot: usize| {
                    let entity = &self.authored.entities[slot];
                    entity.gameplay.report_contacts
                        || self.gameplay.script_contact(entity.id)
                        || self.gameplay.script_contact_row(slot)
                };
                if reports(first) || reports(second) {
                    let fixed = [pair.collider1, pair.collider2].map(|handle| {
                        world.colliders[handle].parent().is_none_or(|id| world.bodies[id].is_fixed())
                    });
                    for manifold in pair.solver_manifolds() {
                        let data = &manifold.data;
                        // Only contacts retained by the solver contribute. One-way
                        // filtering can discard points, and a recycled anchor is
                        // relative to the body's centre of mass, not its origin.
                        for sample in &data.solver_contacts {
                            let point = &manifold.points[sample.contact_indices()[0] as usize];
                            let impulse = point.data.impulse;
                            let (a, b) = data.solver_contact_world_points(sample, &world.bodies);
                            // The prediction margin also admits still-separated
                            // pairs. Keep actual touches and solved impacts, even
                            // if a bounce already moved the surfaces apart.
                            if impulse <= 0. && (b - a).dot(data.normal) > 0.0001 {
                                continue;
                            }
                            // Keep impacts against a fixed wall on the wall,
                            // even when the moving body has already rebounded.
                            let surface = match fixed {
                                [true, false] => a,
                                [false, true] => b,
                                _ => (a + b) * 0.5,
                            };
                            self.gameplay.record_surface(
                                self.authored.entities[first].id,
                                self.authored.entities[second].id,
                                ContactInfo {
                                    point: surface.to_array(),
                                    normal: data.normal.to_array(),
                                    impulse,
                                },
                            );
                        }
                    }
                }
            }
        }
        for row in &physics.rows {
            let (Kind::Dynamic(handle) | Kind::Kinematic(handle), true) = (row.kind, row.active)
            else {
                continue;
            };
            let body = &world.bodies[handle];
            let ancestor = parent_matrix(row.entity, &self.parents, &self.transforms);
            let transform = self.transforms.get_mut(row.entity).unwrap();
            let inverse = ancestor.inverse();
            let relative = inverse.transform_point3(glam::Vec3::new(
                body.translation().x,
                body.translation().y,
                ancestor.transform_point3(transform.position.into()).z,
            ));
            transform.position = relative.to_array();
            // Rapier follows the entity's world X axis. A rotation and positive
            // uniform scale allow angle subtraction. For a reflected or stretched
            // basis undo the parent linear map and the child's own X sign.
            let turn = if transform.scale[0] > 0.
                && ancestor.x_axis.x == ancestor.y_axis.y
                && ancestor.x_axis.y == -ancestor.y_axis.x
            {
                body.rotation().angle() - angle_of(ancestor.x_axis.y, ancestor.x_axis.x)
            } else {
                let x = body.rotation().transform_vector(Vector::X);
                let local = inverse.transform_vector3(glam::Vec3::new(x.x, x.y, 0.))
                    * transform.scale[0].signum();
                angle_of(local.y, local.x)
            };
            // Checkpoints hash both this visible pose and the Rapier body.
            // Platform sin_cos can round the same angle to adjacent f32 values.
            let half = Rotation::from_angle(turn * 0.5);
            transform.rotation = [0., 0., half.sin(), half.cos()];
            // A kinematic body keeps the velocity the game gave it.
            if matches!(row.kind, Kind::Dynamic(_)) {
                *self.velocities.get_mut(row.entity).unwrap() = body.linvel().to_array();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{Body, BodyKind, Entity, Platformer, PlayerController2D, Project, runtime::Input};
    use crate::runtime::Runtime;

    const TICK: f32 = 1. / 60.;

    fn fixed(name: &str, position: [f32; 2], size: [f32; 2]) -> Entity {
        let mut entity = Entity::sprite(name, [position[0], position[1], 0.], [size[0], size[1], 1.], [1.; 4]);
        entity.body = Some(Body {
            kind: BodyKind::Static,
            friction: 0.5,
            ..Default::default()
        });
        entity
    }

    /// A v2 project with a 10-unit floor from x = -5 to 5 (top at y = 0) and a platformer
    /// player standing on it at x = -3.
    fn room() -> Project {
        let mut project = Project::new("Physics v2".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        project.settings.physics.version = crate::PhysicsVersion::V2;
        let mut player = Entity::sprite("Player", [-3., 0.5, 0.], [1.; 3], [1.; 4]);
        player.body = Some(Body {
            gravity: 20.,
            ..Default::default()
        });
        player.player_controller = Some(PlayerController2D {
            pad_slot: None,
            speed: 4.,
            platformer: Some(Platformer {
                jump_speed: 8.,
                ..Platformer::new(0.5)
            }),
            tuning: Default::default(),
        });
        player.dash = Some(crate::effects::Dash2D {
            ribbon_color: None,
            speed: 12.,
            duration: 0.2,
        });
        project.scene.entities.push(player);
        project.scene.entities.push(fixed("Floor", [0., -0.5], [10., 1.]));
        project
    }

    fn run(runtime: &mut Runtime, ticks: usize, input: Input) {
        for _ in 0..ticks {
            runtime.step(TICK, input.clone());
        }
    }

    fn position(runtime: &Runtime, index: usize) -> [f32; 3] {
        runtime.snapshot().entities[index].transform.position
    }

    #[cfg(feature = "zero-alloc")]
    #[test]
    fn bounded_world_warnings_do_not_allocate_on_first_use_or_rewind() {
        let project = room();
        let mut runtime = Runtime::new(&project).unwrap();
        runtime.prepare_deployment().unwrap();
        let entity = project.scene.entities[0].id;
        let unknown = uuid::Uuid::new_v4();
        for _ in 0..2 {
            for _ in 0..runtime.pending_parent.capacity() {
                runtime.request_parent(entity, None);
            }
            runtime.physics_v2.as_mut().unwrap().dropped_hits = true;
            let measured = allocation_counter::measure(|| {
                for _ in 0..2 {
                    runtime.request_parent(entity, None);
                    runtime.report_undeclared_scene(unknown);
                    runtime.time.refuse();
                    runtime.expire_timers();
                    runtime.step_physics_v2(TICK);
                }
            });
            assert_eq!(runtime.diagnostics.len(), 4);
            let (faults, missed) = runtime.capacity_faults();
            assert_eq!((faults.len(), missed), (4, 0));
            assert_eq!(faults[0].reason_id, "parent_change_capacity");
            assert_eq!(faults[1].reason_id, "undeclared_additive_scene");
            assert_eq!(faults[2].reason_id, "time_capacity");
            assert_eq!(faults[3].reason_id, "character_hit_capacity");
            assert_eq!(runtime.diagnostics[0].entity, Some(entity));
            let error = runtime.first_error().unwrap();
            assert!(error.message.contains(&unknown.to_string()));
            assert!(error.message.contains(&project.scene.id.to_string()));
            assert_eq!((measured.count_total, measured.bytes_total), (0, 0));
            let first = faults[0];
            let flood = allocation_counter::measure(|| {
                for _ in 0..40 {
                    runtime.overflow_notice(false, 1);
                }
            });
            assert_eq!(flood.count_total, 0);
            let (faults, missed) = runtime.capacity_faults();
            assert_eq!(faults[0], first);
            assert_eq!((faults.len(), missed), (32, 12));
            runtime.rewind();
        }
    }

    #[test]
    fn v2_implicit_boxes_resize_across_ticks_and_rewind_without_sharing() {
        use std::sync::Arc;
        let mut project = room();
        project.scene.entities[0].transform.position = [-3., 8., 0.];
        project.scene.entities[0].body.as_mut().unwrap().gravity = 0.;
        let mut parent = Entity::sprite("Parent", [20., 0., 0.], [1.; 3], [1.; 4]);
        parent.group = true;
        parent.visual = None;
        let mut child = fixed("Child", [0., 0.], [1.; 2]);
        child.parent = Some(parent.id);
        let mut dynamic = Entity::sprite("Density", [40., 0., 0.], [1.; 3], [1.; 4]);
        dynamic.body = Some(Body { gravity: 0., ..Default::default() });
        let mut fixed_mass = Entity::sprite("Mass", [50., 0., 0.], [1.; 3], [1.; 4]);
        fixed_mass.body = Some(Body { gravity: 0., mass: Some(3.), ..Default::default() });
        let mut platform = Entity::sprite("Platform", [60., 0., 0.], [1.; 3], [1.; 4]);
        platform.body = Some(Body { kind: BodyKind::Kinematic, ..Default::default() });
        let mut explicit = fixed("Explicit", [70., 0.], [1.; 2]);
        explicit.collider = Some(crate::Collider2D {
            shapes: vec![crate::ColliderShape::Box {
                size: [1.; 2], offset: [0.; 2], angle: 0.,
            }],
            ..Default::default()
        });
        let parent_id = parent.id;
        let child_id = child.id;
        let dynamic_id = dynamic.id;
        let fixed_mass_id = fixed_mass.id;
        let platform_id = platform.id;
        let explicit_id = explicit.id;
        let player_id = project.scene.entities[0].id;
        project.scene.entities.extend([parent, child, dynamic, fixed_mass, platform, explicit]);
        project.validate().unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        let ids = [player_id, child_id, dynamic_id, fixed_mass_id, platform_id, explicit_id];
        let handles = ids.map(|id| runtime.entity_handle(id).unwrap());
        let parent = runtime.entity_handle(parent_id).unwrap();
        let geometry = |rt: &Runtime, handle: super::EntityId| {
            let physics = rt.physics_v2.as_ref().unwrap();
            let row = physics.row(handle.slot()).unwrap();
            let collider = &physics.world().colliders[physics.parts[row.first_part as usize].collider];
            (
                collider.shape().as_cuboid().unwrap().half_extents.to_array(),
                Arc::as_ptr(&collider.shared_shape().0),
                Arc::strong_count(&collider.shared_shape().0),
            )
        };
        let pointers = handles.map(|handle| geometry(&runtime, handle).1);
        let mut before = super::queries::Snapshot::new(runtime.physics_v2.as_ref().unwrap(), 0);
        before.push_body(
            runtime.physics_v2.as_ref().unwrap(), handles[1].slot(), runtime.world_matrix(handles[1]),
            child_id, 1, false,
        );
        for factor in [3., 0.5, 2.] {
            for handle in [handles[0], parent, handles[2], handles[3], handles[4], handles[5]] {
                runtime.transforms.get_mut(handle).unwrap().scale = [factor, 2., 1.];
            }
            if factor == 3. {
                // Live queries read ECS scale immediately; the older script snapshot stays immutable.
                let p = [21., 0.];
                assert_eq!(
                    runtime.raycast_hit(p, p, 1, uuid::Uuid::nil()).unwrap().entity,
                    child_id,
                );
                assert!(before.raycast_hit(p, p, 1, uuid::Uuid::nil()).is_none());
            }
            run(&mut runtime, 1, Input::default());
            for (i, handle) in handles.into_iter().enumerate() {
                let (half, ptr, owners) = geometry(&runtime, handle);
                assert_eq!(half, if i == 5 { [0.5, 0.5] } else { [factor * 0.5, 1.] });
                if i != 5 {
                    assert_eq!(owners, 1, "live cuboid must remain unique");
                    assert!(std::ptr::addr_eq(ptr, pointers[i]), "resizing replaced the shape allocation");
                }
            }
            let physics = runtime.physics_v2.as_ref().unwrap();
            let mass = |handle: super::EntityId| {
                let super::Kind::Dynamic(body) = physics.row(handle.slot()).unwrap().kind else {
                    panic!("expected dynamic body")
                };
                physics.world().bodies[body].mass()
            };
            assert!((mass(handles[2]) - 2. * factor).abs() < 1e-4);
            assert!((mass(handles[3]) - 3.).abs() < 1e-4);
        }
        runtime.rewind_native();
        for (i, handle) in handles.into_iter().enumerate() {
            let (half, ptr, _) = geometry(&runtime, handle);
            assert_eq!(half, [0.5; 2]);
            #[cfg(feature = "zero-alloc")]
            assert!(std::ptr::addr_eq(ptr, pointers[i]), "rewind lost the reusable shape buffer");
            #[cfg(not(feature = "zero-alloc"))]
            let _ = (i, ptr);
        }
        // Resizing after a rewind also reuses the same allocation.
        runtime.transforms.get_mut(parent).unwrap().scale = [3., 2., 1.];
        run(&mut runtime, 1, Input::default());
        let (half, ptr, _) = geometry(&runtime, handles[1]);
        assert_eq!(half, [1.5, 1.]);
        #[cfg(feature = "zero-alloc")]
        assert!(std::ptr::addr_eq(ptr, pointers[1]));
        #[cfg(not(feature = "zero-alloc"))]
        let _ = ptr;
    }

    #[test]
    fn v2_player_stands_jumps_lands_dashes_and_respawns_after_a_fall() {
        let project = room();
        project.validate().unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        run(&mut runtime, 30, Input::default());
        let rest = position(&runtime, 0)[1];
        assert!((0.48..0.53).contains(&rest), "rests on the floor at {rest}");
        let jump = Input {
            jump: true,
            ..Default::default()
        };
        run(&mut runtime, 1, jump);
        run(&mut runtime, 15, Input::default());
        let peak = position(&runtime, 0)[1];
        assert!(peak > 1.5, "jumps to {peak}");
        run(&mut runtime, 60, Input::default());
        let landed = position(&runtime, 0)[1];
        assert!((0.48..0.53).contains(&landed), "lands at {landed}");
        let start = position(&runtime, 0)[0];
        let dash = Input {
            move_x: 1.,
            dash: true,
            ..Default::default()
        };
        run(&mut runtime, 1, dash);
        run(&mut runtime, 10, Input {
            move_x: 1.,
            ..Default::default()
        });
        let dashed = position(&runtime, 0)[0] - start;
        // Walking alone covers 11 ticks * 4 / 60 = 0.73 units.
        assert!(dashed > 1.2, "dashes {dashed} units");
        // Walk off the right edge and fall below the fall limit: back at the spawn point.
        let mut respawned = false;
        let mut fell = false;
        for _ in 0..300 {
            runtime.step(TICK, Input {
                move_x: 1.,
                ..Default::default()
            });
            let [x, y, _] = position(&runtime, 0);
            fell |= y < -1.;
            if fell && (x + 3.).abs() < 0.01 && (y - 0.5).abs() < 0.01 {
                respawned = true;
                break;
            }
        }
        assert!(fell && respawned, "falls {fell}, respawns {respawned}");
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
    }

    #[test]
    fn v2_player_pushes_a_crate_and_crates_stack_on_fixed_colliders() {
        let mut project = room();
        for (x, y) in [(-1.5, 0.5), (2.5, 0.5), (2.5, 1.5)] {
            let mut prop = Entity::sprite("Crate", [x, y, 0.], [1.; 3], [1.; 4]);
            prop.body = Some(Body {
                friction: 0.5,
                ..Default::default()
            });
            project.scene.entities.push(prop);
        }
        project.validate().unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        run(&mut runtime, 90, Input {
            move_x: 1.,
            ..Default::default()
        });
        let pushed = position(&runtime, 2);
        assert!(pushed[0] > -1., "crate pushed to {pushed:?}");
        let player = position(&runtime, 0);
        assert!(player[0] < pushed[0] - 0.9, "player {player:?} stays behind the crate");
        let top = position(&runtime, 4);
        assert!((top[1] - 1.5).abs() < 0.05, "stacked crate at {top:?}");
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
    }

    #[test]
    fn v2_open_door_drops_a_crate_and_a_water_field_floats_one() {
        let mut project = room();
        let gate = fixed("Gate", [1., 0.5], [2., 0.2]);
        let gate_id = gate.id;
        project.scene.entities.push(gate);
        let mut held = Entity::sprite("Held crate", [1., 1.1, 0.], [1.; 3], [1.; 4]);
        held.body = Some(Body::default());
        project.scene.entities.push(held);
        let player = project.scene.entities[0].id;
        let mut plate = Entity::sprite("Plate", [-1., 0.1, 0.], [1., 0.2, 1.], [1.; 4]);
        plate.pressure_plate = Some(crate::PressurePlate {
            actor: Some(player),
            door: Some(gate_id),
            latch: true,
        });
        project.scene.entities.push(plate);
        let mut water = Entity::sprite("Water", [-4., 2., 0.], [2., 4., 1.], [1.; 4]);
        water.physics_field = Some(crate::fields::PhysicsField2D {
            size: [2., 4.],
            buoyancy: 30.,
            drag: 2.,
            ..Default::default()
        });
        project.scene.entities.push(water);
        let mut floater = Entity::sprite("Floater", [-4., 2., 0.], [0.5; 3], [1.; 4]);
        floater.body = Some(Body::default());
        project.scene.entities.push(floater);
        project.validate().unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        run(&mut runtime, 30, Input::default());
        let held = position(&runtime, 3)[1];
        assert!((held - 1.1).abs() < 0.05, "the closed gate holds the crate at {held}");
        // Walk onto the plate; the latched gate opens and the crate falls to the floor.
        run(&mut runtime, 40, Input {
            move_x: 1.,
            ..Default::default()
        });
        run(&mut runtime, 60, Input::default());
        let dropped = position(&runtime, 3)[1];
        assert!((dropped - 0.5).abs() < 0.05, "the crate fell to {dropped}");
        let floating = position(&runtime, 6)[1];
        assert!(floating > 1., "buoyancy keeps the floater up at {floating}");
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
    }

    fn find(runtime: &Runtime, name: &str) -> Option<Entity> {
        runtime.snapshot().entities.into_iter().find(|e| e.name == name)
    }

    #[test]
    fn v2_spawned_static_and_dynamic_bodies_enter_and_leave_the_world() {
        use crate::gameplay::Command;
        let mut project = room();
        let mut ledge = Entity::sprite("Ledge", [0.; 3], [2., 0.3, 1.], [1.; 4]);
        ledge.body = Some(Body {
            kind: BodyKind::Static,
            ..Default::default()
        });
        let mut debris = Entity::sprite("Debris", [0.; 3], [0.5, 0.5, 1.], [1.; 4]);
        debris.body = Some(Body::default());
        let mut prefabs = [uuid::Uuid::nil(); 2];
        for (index, entity) in [ledge, debris].into_iter().enumerate() {
            let id = uuid::Uuid::from_u128(0x5ba0 + index as u128);
            prefabs[index] = id;
            project.prefabs.insert(
                id,
                crate::Prefab {
                    id,
                    name: entity.name.clone(),
                    max_instances: 1,
                    entities: vec![entity],
                },
            );
        }
        project.validate().unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        let spawn = |prefab, offset| Command::SpawnPrefab {
            prefab,
            anchor: None,
            offset,
            rotation: 0.,
            velocity: [0.; 2],
        };
        runtime.apply_gameplay_command(spawn(prefabs[0], [3., 2.]));
        runtime.apply_gameplay_command(spawn(prefabs[1], [3., 4.]));
        run(&mut runtime, 90, Input::default());
        let landed = find(&runtime, "Debris").unwrap().transform.position[1];
        assert!((landed - 2.4).abs() < 0.05, "debris rests on the spawned ledge at {landed}");
        let ledge = find(&runtime, "Ledge").unwrap().id;
        runtime.apply_gameplay_command(Command::Despawn { entity: ledge });
        run(&mut runtime, 90, Input::default());
        assert!(find(&runtime, "Ledge").is_none());
        let fell = find(&runtime, "Debris").unwrap().transform.position[1];
        assert!((fell - 0.25).abs() < 0.05, "debris falls to the floor at {fell}");
        // Despawned and spawned again, the debris body starts over at its new place.
        let debris = find(&runtime, "Debris").unwrap().id;
        runtime.apply_gameplay_command(Command::Despawn { entity: debris });
        run(&mut runtime, 2, Input::default());
        runtime.apply_gameplay_command(spawn(prefabs[1], [-1., 3.]));
        run(&mut runtime, 1, Input::default());
        let again = find(&runtime, "Debris").unwrap().transform.position;
        assert!((again[0] + 1.).abs() < 0.01 && again[1] > 2.9, "respawned at {again:?}");
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
    }

    /// Z angle of a rotation quaternion.
    fn angle(rotation: [f32; 4]) -> f32 {
        let (axis, angle) = glam::Quat::from_array(rotation).to_axis_angle();
        angle * axis.z.signum()
    }

    #[test]
    fn v2_persistent_body_keeps_its_motion_across_scene_changes() {
        let mut project = room();
        let mut spinner = Entity::sprite("Spinner", [-1., 3., 0.], [0.6; 3], [1.; 4]);
        spinner.gameplay.persist = true;
        // A slow fall and damping change the velocity every tick, so a body put back at its
        // authored velocity shows.
        spinner.body = Some(Body {
            gravity: 0.5,
            initial_velocity: [0.5, 0.],
            angular_velocity: 90.,
            linear_damping: 0.5,
            ..Default::default()
        });
        let spinner_id = spinner.id;
        project.scene.entities.push(spinner);
        let mut other = Project::new("B".into(), "empty").unwrap().scene;
        other.id = uuid::Uuid::from_u128(0xb0b);
        other.name = "B".into();
        other.entities.push(fixed("B floor", [0., -0.5], [10., 1.]));
        let (a, b) = (project.scene.id, other.id);
        project.flow.scenes.push(other);
        project.validate().unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        let state = |runtime: &Runtime| {
            let handle = runtime.entity_handle(spinner_id).unwrap();
            let physics = runtime.physics_v2.as_ref().unwrap();
            (
                runtime.transforms.get(handle).unwrap().position,
                runtime.transforms.get(handle).unwrap().rotation,
                *runtime.velocities.get(handle).unwrap(),
                physics.angular_velocity(handle.slot()).unwrap(),
            )
        };
        run(&mut runtime, 30, Input::default());
        // Spin the other way, as a script or a hit would: entering a scene must carry this
        // spin, not give back the authored 90°/s.
        let slot = runtime.entity_handle(spinner_id).unwrap().slot();
        runtime.physics_v2.as_mut().unwrap().set_angular_velocity(slot, -3.);
        run(&mut runtime, 1, Input::default());
        for (step, scene) in [b, a, b].into_iter().enumerate() {
            let before = state(&runtime);
            assert!((before.3 + 3.).abs() < 1e-4, "step {step}: {before:?}");
            assert!(before.2[0] < 0.49 && before.2[1] < -0.1, "step {step}: {before:?}");
            runtime.enter_scene(scene, None).unwrap();
            assert_eq!(runtime.active_scene().id, scene);
            assert_eq!(state(&runtime), before, "step {step}: carried as it was");
            run(&mut runtime, 1, Input::default());
            let after = state(&runtime);
            // One tick on from the carried motion, not from the authored start: the spin
            // and the turn keep -3 rad/s, and the velocity keeps falling and slowing.
            assert!((after.3 + 3.).abs() < 1e-4, "step {step}: {after:?}");
            let turned = super::angle_between(angle(after.1), angle(before.1) - 3. * TICK);
            assert!(turned < 1e-3, "step {step}: turned {turned} off, {before:?} -> {after:?}");
            assert!(
                after.2[0] < before.2[0] && after.2[0] > before.2[0] * 0.99,
                "step {step}: {before:?} -> {after:?}"
            );
            // Rapier damps after gravity: v / (1 + dt * damping).
            let fallen = (before.2[1] - 0.5 * TICK) / (1. + 0.5 * TICK);
            assert!(
                (after.2[1] - fallen).abs() < 1e-4,
                "step {step}: {before:?} -> {after:?}"
            );
            let moved = [after.0[0] - before.0[0], after.0[1] - before.0[1]];
            assert!(
                (moved[0] - after.2[0] * TICK).abs() < 1e-3
                    && (moved[1] - after.2[1] * TICK).abs() < 1e-3,
                "step {step}: moved {moved:?}, {after:?}"
            );
            run(&mut runtime, 20, Input::default());
        }
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
    }

    /// A character the game places elsewhere, by a script or a respawn, jumps there: its
    /// kinematic body takes no velocity from the jump and does not drag the crate resting
    /// on its head along.
    #[test]
    fn v2_teleported_character_leaves_a_crate_on_its_head_in_place() {
        let mut project = room();
        project.scene.entities[0].transform.position = [3., 0.5, 0.];
        let mut prop = Entity::sprite("Crate", [3., 1.55, 0.], [1.; 3], [1.; 4]);
        prop.body = Some(Body {
            friction: 0.5,
            ..Default::default()
        });
        project.scene.entities.push(prop);
        project.validate().unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        let player = runtime.entity_handle(project.scene.entities[0].id).unwrap();
        let prop = runtime.entity_handle(project.scene.entities[2].id).unwrap();
        let crate_ = |runtime: &Runtime| {
            (
                runtime.transforms.get(prop).unwrap().position,
                *runtime.velocities.get(prop).unwrap(),
            )
        };
        let body_speed = |runtime: &Runtime| {
            let physics = runtime.physics_v2.as_ref().unwrap();
            physics.world().bodies[physics.characters[0].body].linvel().length()
        };
        run(&mut runtime, 30, Input::default());
        let rest = crate_(&runtime);
        assert!((rest.0[0] - 3.).abs() < 1e-3 && (rest.0[1] - 1.5).abs() < 0.03, "{rest:?}");
        // A script moves the player 6 units left.
        runtime.transforms.get_mut(player).unwrap().position = [-3., 0.5, 0.];
        run(&mut runtime, 1, Input::default());
        assert!(body_speed(&runtime) < 1., "body speed {}", body_speed(&runtime));
        let left = crate_(&runtime);
        assert!((left.0[0] - 3.).abs() < 1e-4 && left.1[0].abs() < 1e-4, "{left:?}");
        run(&mut runtime, 30, Input::default());
        assert!((crate_(&runtime).0[0] - 3.).abs() < 1e-4, "{:?}", crate_(&runtime));
        // Drop the crate on the player's head again, then a fall respawns the player at
        // its spawn point x = 3.
        runtime.transforms.get_mut(prop).unwrap().position = [-3., 1.55, 0.];
        run(&mut runtime, 30, Input::default());
        let rest = crate_(&runtime);
        assert!((rest.0[0] + 3.).abs() < 1e-3 && (rest.0[1] - 1.5).abs() < 0.03, "{rest:?}");
        runtime.transforms.get_mut(player).unwrap().position = [-3., -50., 0.];
        run(&mut runtime, 1, Input::default());
        assert!((position(&runtime, 0)[0] - 3.).abs() < 1e-3, "{:?}", position(&runtime, 0));
        assert!(body_speed(&runtime) < 1., "body speed {}", body_speed(&runtime));
        let left = crate_(&runtime);
        assert!((left.0[0] + 3.).abs() < 1e-4 && left.1[0].abs() < 1e-4, "{left:?}");
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
    }

    /// A spawned static body under a scaled prefab root collides at the root's scale.
    #[test]
    fn v2_spawned_child_body_takes_its_prefab_root_scale() {
        use crate::gameplay::Command;
        let mut project = room();
        let mut rack = Entity::sprite("Rack", [0.; 3], [1.; 3], [1.; 4]);
        rack.transform.scale = [4., 1., 1.];
        rack.group = true;
        rack.visual = None;
        let mut shelf = Entity::sprite("Shelf", [0.; 3], [1., 0.3, 1.], [1.; 4]);
        shelf.parent = Some(rack.id);
        shelf.body = Some(Body {
            kind: BodyKind::Static,
            ..Default::default()
        });
        let mut debris = Entity::sprite("Debris", [0.; 3], [0.5, 0.5, 1.], [1.; 4]);
        debris.body = Some(Body::default());
        let mut prefabs = [uuid::Uuid::nil(); 2];
        for (index, entities) in [vec![rack, shelf], vec![debris]].into_iter().enumerate() {
            let id = uuid::Uuid::from_u128(0x5ca1 + index as u128);
            prefabs[index] = id;
            project.prefabs.insert(
                id,
                crate::Prefab {
                    id,
                    name: entities[0].name.clone(),
                    max_instances: 1,
                    entities,
                },
            );
        }
        project.validate().unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        let spawn = |prefab, offset| Command::SpawnPrefab {
            prefab,
            anchor: None,
            offset,
            rotation: 0.,
            velocity: [0.; 2],
        };
        // The shelf spans x 0 to 4 at the rack's scale, 1.5 to 2.5 at its own.
        runtime.apply_gameplay_command(spawn(prefabs[0], [2., 2.]));
        runtime.apply_gameplay_command(spawn(prefabs[1], [3.5, 4.]));
        run(&mut runtime, 90, Input::default());
        assert!(runtime.collision_scratch.iter().any(|&(center, size, ..)|
            center[..2] == [2., 2.] && size[0] == 4.));
        let landed = find(&runtime, "Debris").unwrap().transform.position;
        assert!((landed[1] - 2.4).abs() < 0.05, "debris rests on the shelf at {landed:?}");
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
    }

    #[test]
    fn solver_event_uses_the_impact_and_ignores_a_stationary_prediction_gap() {
        use crate::runtime::events::Event;
        for reverse in [false, true] {
            let mut project = Project::new("Contact points".into(), "empty").unwrap();
            project.settings.two_dimensional = true;
            project.settings.physics.version = crate::PhysicsVersion::V2;
            let mut wall = fixed("Wall", [2.5, 1.5], [1., 4.]);
            wall.id = uuid::Uuid::from_u128(2);
            let mut ball = shaped("Ball", [1.499, 1.5], BodyKind::Dynamic, vec![circle(0.5)]);
            ball.id = uuid::Uuid::from_u128(1);
            ball.gameplay.report_contacts = true;
            let body = ball.body.as_mut().unwrap();
            body.gravity = 0.;
            body.mass = Some(2.);
            body.restitution = 1.;
            let pair = [ball.id, wall.id];
            project.scene.entities.extend([wall, ball]);
            if reverse {
                project.scene.entities.reverse();
            }
            let mut runtime = Runtime::new(&project).unwrap();
            let collision = |world: &Runtime| {
                world.events.current().iter().find_map(|event| match *event {
                    Event::Collision { entities, entered, contact } => {
                        assert_eq!(entities, pair);
                        Some((entered, contact))
                    }
                    _ => None,
                })
            };
            runtime.step(TICK, Input::default());
            assert_eq!(collision(&runtime), None);
            assert!(runtime.apply_impulse(pair[0], [8., 0.]));
            let mut edges = Vec::new();
            for _ in 0..8 {
                runtime.step(TICK, Input::default());
                if let Some(edge) = collision(&runtime) {
                    edges.push(edge);
                }
            }
            let [(true, Some(hit)), (false, None)] = edges.as_slice() else {
                panic!("expected one impact and separation, got {edges:?}");
            };
            assert!((hit.point[0] - 2.).abs() < 0.002 && (hit.point[1] - 1.5).abs() < 0.002, "{hit:?}");
            assert!(hit.normal[0] > 0.999 && hit.normal[1].abs() < 0.002, "{hit:?}");
            // A single elastic contact changes the ball's momentum from +8 to -8.
            assert!((hit.impulse - 16.).abs() < 0.05, "{hit:?}");
            let velocity = runtime.velocities.get(runtime.entity_handle(pair[0]).unwrap()).unwrap();
            assert!((velocity[0] + 4.).abs() < 0.025, "{velocity:?}");
        }
    }

    /// A top-down character that stops against a wall keeps touching it.
    #[test]
    fn v2_character_resting_against_a_wall_keeps_the_contact() {
        use crate::runtime::events::Event;
        let mut project = Project::new("Physics v2".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        project.settings.physics.version = crate::PhysicsVersion::V2;
        let mut player = Entity::sprite("Player", [0.; 3], [1.; 3], [1.; 4]);
        player.body = Some(Body {
            gravity: 0.,
            ..Default::default()
        });
        player.player_controller = Some(PlayerController2D {
            pad_slot: None,
            speed: 4.,
            platformer: None,
            tuning: Default::default(),
        });
        player.gameplay.report_contacts = true;
        project.scene.entities.push(player);
        project.scene.entities.push(fixed("Wall", [2., 0.], [1., 4.]));
        project.validate().unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        let mut counts = (0, 0);
        let count = |runtime: &Runtime, counts: &mut (usize, usize)| {
            for event in runtime.events.current() {
                match event {
                    Event::Collision { entities, entered: true, contact } => {
                        counts.0 += 1;
                        let point = contact.expect("an actual character hit");
                        let sign = if entities[0] == project.scene.entities[0].id { 1. } else { -1. };
                        assert!((point.point[0] - 1.5).abs() < 0.002, "{point:?}");
                        assert!(point.point[1].abs() <= 0.501, "{point:?}");
                        assert!(sign * point.normal[0] > 0.999, "{point:?}");
                        assert_eq!(point.impulse, 0.);
                    }
                    Event::Collision { entered: false, contact, .. } => {
                        counts.1 += 1;
                        assert!(contact.is_none());
                    }
                    _ => {}
                }
            }
        };
        for _ in 0..30 {
            runtime.step(TICK, Input {
                move_x: 1.,
                ..Default::default()
            });
            count(&runtime, &mut counts);
        }
        let x = position(&runtime, 0)[0];
        assert!((x - 0.99).abs() < 0.005, "stopped by the wall at {x}");
        for _ in 0..30 {
            runtime.step(TICK, Input::default());
            count(&runtime, &mut counts);
        }
        assert_eq!(counts, (1, 0));
        // Walking away ends the contact.
        for _ in 0..10 {
            runtime.step(TICK, Input {
                move_x: -1.,
                ..Default::default()
            });
            count(&runtime, &mut counts);
        }
        assert_eq!(counts, (1, 1));
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);

        // Every change puts the box at (2, 0) before the first sweep. At this speed
        // a stale collider or query tree would put the player beyond the box.
        project.scene.entities[0].player_controller.as_mut().unwrap().speed = 240.;
        for (kind, start_x, offset, turn, scale_y) in [
            (BodyKind::Static, 100., 0., 0., 1.),
            (BodyKind::Dynamic, 100., 0., 0., 1.),
            (BodyKind::Dynamic, 2., 3., std::f32::consts::PI, 1.),
            (BodyKind::Dynamic, 2., 3., 0., -1.),
        ] {
            project.scene.entities[1] = shaped(
                "Obstacle",
                [start_x, offset],
                kind.clone(),
                vec![boxed([1., 4.], [0., offset])],
            );
            let mut moved = Runtime::new(&project).unwrap();
            let obstacle = moved.entity_handle(project.scene.entities[1].id).unwrap();
            let transform = moved.transforms.get_mut(obstacle).unwrap();
            transform.position[0] = 2.;
            transform.rotation = glam::Quat::from_rotation_z(turn).to_array();
            transform.scale[1] = scale_y;
            moved.step(TICK, Input { move_x: 1., ..Default::default() });
            let first = position(&moved, 0)[0];
            assert!(
                (first - x).abs() < 0.005,
                "{kind:?}, turn {turn}, scale Y {scale_y}: stopped at {first}, expected {x}"
            );
        }
    }

    /// Each obstacle has its leftmost point at x = 1.5. The visual's right edge is
    /// deliberately unrelated to the player's leading support point.
    #[test]
    fn character_sweep_and_idle_contact_use_the_same_authored_surface() {
        use crate::{ColliderShape::*, runtime::events::Event};
        let mut project = room();
        let player = &mut project.scene.entities[0];
        player.transform.position = [0.; 3];
        player.visual.as_mut().unwrap().size = [3., 3., 1.];
        player.gameplay.report_contacts = true;
        player.body.as_mut().unwrap().gravity = 0.;
        player.player_controller.as_mut().unwrap().platformer = None;
        player.dash = None;
        let capsule = Capsule { radius: 0.15, height: 0.8, offset: [0.2, 0.], angle: 90. };
        let tip = Convex { points: vec![[-0.25, -0.2], [0.35, 0.], [-0.25, 0.2]] };
        for (parts, extent, wall) in [
            (vec![capsule], 0.6, circle(0.5)),
            (vec![tip], 0.35, Polyline { points: vec![[-0.5, -2.], [-0.5, 2.]], closed: false }),
            (vec![circle(0.2), boxed([0.2, 0.4], [0.6, 0.])], 0.7,
                Capsule { radius: 0.5, height: 2., offset: [0.; 2], angle: 0. }),
            (vec![circle(0.25)], 0.25,
                Box { size: [std::f32::consts::FRAC_1_SQRT_2; 2], offset: [0.; 2], angle: 45. }),
        ] {
            project.scene.entities[0].collider = Some(crate::Collider2D {
                shapes: parts,
                ..Default::default()
            });
            project.scene.entities[1] = shaped("Obstacle", [2., 0.], BodyKind::Static, vec![wall]);
            let mut runtime = Runtime::new(&project).unwrap();
            let mut transitions = Vec::new();
            for tick in 0..70 {
                let move_x = match tick { 0..30 => 1., 30..60 => 0., _ => -1. };
                runtime.step(TICK, Input { move_x, ..Default::default() });
                for event in runtime.events.current() {
                    if let Event::Collision { entered, .. } = event {
                        transitions.push((tick, *entered));
                    }
                }
                if tick == 59 {
                    let x = position(&runtime, 0)[0];
                    assert!((x + extent - 1.49).abs() < 0.004, "extent {extent}, x={x}");
                }
            }
            assert!(matches!(transitions.as_slice(), [(1..=29, true), (60, false)]),
                "extent {extent}: {transitions:?}");
        }
    }

    #[test]
    fn reflected_character_has_an_open_gap_between_its_parts() {
        let mut project = room();
        let player = &mut project.scene.entities[0];
        player.transform.position = [0.; 3];
        player.body.as_mut().unwrap().gravity = 0.;
        player.collider = Some(crate::Collider2D {
            shapes: vec![boxed([0.4, 0.2], [0., 0.7]), boxed([0.4, 0.2], [0., -0.4])],
            ..Default::default()
        });
        // A thin post at y=0 fits between the two parts. Only the reflected
        // upper part meets the second post at y=-0.7.
        project.scene.entities[1] = fixed("Gap", [0.8, 0.], [0.1, 0.2]);
        project.scene.entities.push(fixed("Stop", [2., -0.7], [0.2, 0.1]));
        for mirror in [false, true] {
            let mut runtime = Runtime::new(&project).unwrap();
            if mirror {
                let handle = runtime.entity_handle(project.scene.entities[0].id).unwrap();
                runtime.transforms.get_mut(handle).unwrap().scale[1] = -1.;
            }
            run(&mut runtime, 45, Input { move_x: 1., ..Default::default() });
            let x = position(&runtime, 0)[0];
            let expected = if mirror { 1.69 } else { 3. };
            assert!((x - expected).abs() < 0.005, "reflected {mirror}: x={x}");
        }
    }

    #[test]
    fn capsule_crosses_level_ground_and_respects_the_climb_limit_in_both_directions() {
        let mut project = room();
        let player = &mut project.scene.entities[0];
        player.transform.position = [0., 0.61, 0.];
        player.collider = Some(crate::Collider2D {
            shapes: vec![crate::ColliderShape::Capsule {
                radius: 0.12, height: 1.2, offset: [0.; 2], angle: 0.,
            }],
            ..Default::default()
        });
        player.player_controller.as_mut().unwrap().speed = 6.;
        let mut ramp = shaped("Ramp", [0., 0.], BodyKind::Static, vec![
            crate::ColliderShape::Convex { points: vec![[1., 0.], [7., 0.], [7., 2.]] },
        ]);
        project.scene.entities[1] = fixed("Floor", [0., -0.5], [20., 1.]);
        for direction in [-1., 1.] {
            ramp.transform.scale[0] = direction;
            for limit in [10., 35.] {
                let mut lane = project.clone();
                lane.scene.entities.push(ramp.clone());
                let controller = lane.scene.entities[0].player_controller.as_mut().unwrap();
                controller.tuning.max_slope_degrees = limit;
                controller.tuning.slide_slope_degrees = 10.;
                let mut runtime = Runtime::new(&lane).unwrap();
                run(&mut runtime, 10, Input::default());
                run(&mut runtime, 45, Input { move_x: direction, ..Default::default() });
                let [x, y, _] = position(&runtime, 0);
                if limit < 18. {
                    assert!((0.8..1.2).contains(&(x * direction)) && y < 0.7, "{x}, {y}");
                } else {
                    assert!(x * direction > 3.5 && y > 1.4, "{x}, {y}");
                }
            }
        }

        // The world offset changes the rounding of the capsule/floor normal.
        // At this scale a discarded tangent loses almost a full tenth of a unit.
        project.scene.entities[0].transform.position[0] = 48.;
        project.scene.entities[1] = fixed("Ledge", [49., -0.5], [6., 1.]);
        let mut runtime = Runtime::new(&project).unwrap();
        run(&mut runtime, 10, Input::default());
        for tick in 1..=38 {
            runtime.step(TICK, Input { move_x: 1., ..Default::default() });
            let x = position(&runtime, 0)[0];
            assert!((x - 48. - tick as f32 * 0.1).abs() < 0.002, "tick {tick}, x={x}");
        }
    }

    /// A character near a turned static body, inside its bounding box's touching band but
    /// clear of the box itself, does not touch it.
    #[test]
    fn v2_character_beside_a_turned_static_body_does_not_touch_it() {
        use crate::runtime::events::Event;
        let mut project = Project::new("Physics v2".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        project.settings.physics.version = crate::PhysicsVersion::V2;
        // The diamond's bounding box reaches x 2 - 0.707; the player's right side stops
        // 0.005 short of it, 0.1 clear of the diamond's edge at the player's height.
        let mut player = Entity::sprite("Player", [0.788, 0.6, 0.], [1.; 3], [1.; 4]);
        player.body = Some(Body {
            gravity: 0.,
            ..Default::default()
        });
        player.player_controller = Some(PlayerController2D {
            pad_slot: None,
            speed: 4.,
            platformer: None,
            tuning: Default::default(),
        });
        player.gameplay.report_contacts = true;
        project.scene.entities.push(player);
        let mut diamond = fixed("Diamond", [2., 0.], [1., 1.]);
        diamond.transform.rotation =
            glam::Quat::from_rotation_z(std::f32::consts::FRAC_PI_4).to_array();
        project.scene.entities.push(diamond);
        project.validate().unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        for _ in 0..10 {
            runtime.step(TICK, Input::default());
            assert!(
                !runtime
                    .events
                    .current()
                    .iter()
                    .any(|event| matches!(event, Event::Collision { .. })),
                "{:?}",
                runtime.events.current()
            );
        }
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
    }

    #[test]
    fn v2_player_jumps_out_of_water() {
        let mut project = room();
        project.scene.entities[0].transform.position = [3., 1.5, 0.];
        let mut water = Entity::sprite("Water", [3., 1., 0.], [3., 2., 1.], [1.; 4]);
        water.physics_field = Some(crate::fields::PhysicsField2D {
            size: [3., 2.],
            buoyancy: 20.,
            drag: 3.,
            water_jump_speed: 7.,
            ..Default::default()
        });
        project.scene.entities.push(water);
        project.validate().unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        run(&mut runtime, 40, Input::default());
        let floating = position(&runtime, 0)[1];
        assert!(floating > 0.6, "buoyancy holds the player off the floor at {floating}");
        run(&mut runtime, 1, Input {
            jump: true,
            ..Default::default()
        });
        run(&mut runtime, 12, Input::default());
        let jumped = position(&runtime, 0)[1];
        assert!(jumped > floating + 0.5, "water jump from {floating} to {jumped}");
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
    }

    /// A physics v2 project with a static ground body made of `ground` shapes at the
    /// origin, and nothing else.
    fn shapes_room(ground: Vec<crate::ColliderShape>) -> Project {
        let mut project = Project::new("Collider shapes".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        project.settings.physics.version = crate::PhysicsVersion::V2;
        let mut floor = fixed("Ground", [0., 0.], [1., 1.]);
        floor.collider = Some(crate::Collider2D {
            shapes: ground,
            ..Default::default()
        });
        project.scene.entities.push(floor);
        project
    }

    fn shaped(name: &str, position: [f32; 2], kind: BodyKind, shapes: Vec<crate::ColliderShape>) -> Entity {
        let mut entity = Entity::sprite(name, [position[0], position[1], 0.], [1.; 3], [1.; 4]);
        entity.body = Some(Body {
            kind,
            friction: 0.6,
            ..Default::default()
        });
        entity.collider = Some(crate::Collider2D {
            shapes,
            ..Default::default()
        });
        entity
    }

    fn circle(radius: f32) -> crate::ColliderShape {
        crate::ColliderShape::Circle {
            radius,
            offset: [0.; 2],
        }
    }

    fn boxed(size: [f32; 2], offset: [f32; 2]) -> crate::ColliderShape {
        crate::ColliderShape::Box {
            size,
            offset,
            angle: 0.,
        }
    }

    /// A ball on a polyline slope rolls down it: it moves along the slope and spins
    /// clockwise at about its speed over its radius, which a sliding box would not do.
    #[test]
    fn v2_circle_rolls_and_turns_down_a_polyline_slope() {
        let mut project = shapes_room(vec![crate::ColliderShape::Polyline {
            points: vec![[-8., 4.], [0., 0.], [8., 0.]],
            closed: false,
        }]);
        project.scene.entities.push(shaped("Ball", [-6., 3.6], BodyKind::Dynamic, vec![circle(0.5)]));
        project.validate().unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        run(&mut runtime, 60, Input::default());
        let ball = runtime.entity_handle(project.scene.entities[1].id).unwrap();
        let [x, y, _] = runtime.transforms.get(ball).unwrap().position;
        // Rolling, it gains 2/3 g sin(26.6°) = 2.9 units/s² along the slope (sliding
        // without friction would be 4.4), and stays on it (y = -x / 2), half a unit off it
        // along its normal.
        assert!(x > -5.2 && x < -4.3, "rolled to x {x}");
        let surface = -x * 0.5 + 0.5 * 5_f32.sqrt() / 2.;
        assert!((y - surface).abs() < 0.05, "y {y}, surface {surface}");
        let physics = runtime.physics_v2.as_ref().unwrap();
        let Some(super::Row {
            kind: super::Kind::Dynamic(body),
            ..
        }) = physics.row(ball.slot())
        else {
            panic!("the ball is a dynamic row");
        };
        let body = &physics.world().bodies[*body];
        let speed = body.linvel().length();
        assert!(speed > 1., "speed {speed}");
        assert!(
            (body.angvel() + speed / 0.5).abs() < 0.2 * speed / 0.5,
            "spin {} for speed {speed}",
            body.angvel()
        );
        assert!(angle(runtime.transforms.get(ball).unwrap().rotation) < -0.5);
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
    }

    /// Two boxes of one body put its centre of mass at their area-weighted centre, and the
    /// collider's density sets its mass.
    #[test]
    fn v2_compound_body_takes_the_centre_of_mass_of_its_shapes() {
        let mut project = shapes_room(vec![boxed([20., 1.], [0., -0.5])]);
        let mut hammer = shaped(
            "Hammer",
            [0., 5.],
            BodyKind::Dynamic,
            vec![boxed([1., 1.], [-1., 0.]), boxed([2., 2.], [1., 0.])],
        );
        hammer.collider.as_mut().unwrap().density = 2.;
        project.scene.entities.push(hammer);
        project.validate().unwrap();
        let runtime = Runtime::new(&project).unwrap();
        let handle = runtime.entity_handle(project.scene.entities[1].id).unwrap();
        let physics = runtime.physics_v2.as_ref().unwrap();
        let row = physics.row(handle.slot()).unwrap();
        assert_eq!(row.part_count, 2);
        let super::Kind::Dynamic(body) = row.kind else {
            panic!("the hammer is dynamic");
        };
        let body = &physics.world().bodies[body];
        assert!((body.mass() - 10.).abs() < 1e-4, "mass {}", body.mass());
        let centre = body.center_of_mass();
        assert!(
            (centre.x - 0.6).abs() < 1e-5 && (centre.y - 5.).abs() < 1e-5,
            "centre of mass {centre:?}"
        );
    }

    /// A kinematic box sliding at its velocity pushes a crate ahead of it, keeps its own
    /// path (no gravity, no push back), turns at its angular velocity, and a script that
    /// places it elsewhere moves it from there.
    #[test]
    fn v2_kinematic_platform_pushes_a_dynamic_crate() {
        let mut project = room();
        project.scene.entities.truncate(1);
        project.scene.entities[0] = fixed("Floor", [0., -0.5], [20., 1.]);
        let mut pusher = Entity::sprite("Pusher", [-4., 0.5, 0.], [1.; 3], [1.; 4]);
        pusher.body = Some(Body {
            kind: BodyKind::Kinematic,
            initial_velocity: [2., 0.],
            ..Default::default()
        });
        project.scene.entities.push(pusher);
        let mut prop = Entity::sprite("Crate", [0., 0.5, 0.], [1.; 3], [1.; 4]);
        prop.body = Some(Body {
            friction: 0.2,
            ..Default::default()
        });
        project.scene.entities.push(prop);
        let mut spinner = Entity::sprite("Spinner", [-8., 4., 0.], [2., 0.2, 1.], [1.; 4]);
        spinner.body = Some(Body {
            kind: BodyKind::Kinematic,
            angular_velocity: 90.,
            ..Default::default()
        });
        project.scene.entities.push(spinner);
        project.validate().unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        run(&mut runtime, 120, Input::default());
        let pusher = position(&runtime, 1);
        assert!((pusher[0] - 0.).abs() < 1e-3 && (pusher[1] - 0.5).abs() < 1e-5, "pusher at {pusher:?}");
        let pushed = position(&runtime, 2);
        assert!(pushed[0] > 0.95, "crate pushed to {pushed:?}");
        let turned = angle(runtime.snapshot().entities[3].transform.rotation);
        assert!((turned - std::f32::consts::PI).abs() < 1e-3 || (turned + std::f32::consts::PI).abs() < 1e-3, "turned {turned}");
        // A script places the pusher at x -6: it carries on from there.
        let handle = runtime.entity_handle(project.scene.entities[1].id).unwrap();
        runtime.transforms.get_mut(handle).unwrap().position = [-6., 0.5, 0.];
        run(&mut runtime, 1, Input::default());
        let placed = position(&runtime, 1);
        assert!((placed[0] - (-6. + 2. * TICK)).abs() < 1e-4, "placed at {placed:?}");
        assert_eq!(*runtime.velocities.get(handle).unwrap(), [2., 0.]);
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
    }

    /// A body mirrored by a negative scale keeps its rotation tick after tick, and its
    /// collider shapes are mirrored, not turned half round: an offset circle up and to the
    /// right of a body flipped in x sits up and to the left.
    #[test]
    fn v2_mirrored_bodies_keep_their_rotation_and_mirror_their_shapes() {
        let mut project = room();
        project.scene.entities.truncate(1);
        project.scene.entities[0] = fixed("Floor", [0., -0.5], [20., 1.]);
        let mut crate_ = Entity::sprite("Crate", [0., 0.5, 0.], [1.; 3], [1.; 4]);
        crate_.transform.scale = [-1., 1., 1.];
        crate_.body = Some(Body {
            friction: 0.5,
            ..Default::default()
        });
        project.scene.entities.push(crate_);
        // A weightless spinner under a group mirrored in x.
        let mut group = Entity::empty("Group", [3., 0., 0.]);
        group.group = true;
        group.transform.scale = [-1., 1., 1.];
        let mut child = Entity::sprite("Child", [0., 3., 0.], [1.; 3], [1.; 4]);
        child.parent = Some(group.id);
        child.body = Some(Body {
            gravity: 0.,
            angular_velocity: 90.,
            ..Default::default()
        });
        project.scene.entities.push(group);
        project.scene.entities.push(child);
        let mut marker = shaped("Marker", [5., 3.], BodyKind::Static, vec![
            crate::ColliderShape::Circle { radius: 0.25, offset: [1., 0.5] },
            crate::ColliderShape::Convex {
                points: vec![[0.5, 0.1], [1.5, 0.1], [0.5, 0.9]],
            },
            crate::ColliderShape::Polyline {
                points: vec![[0.5, 0.2], [1.5, 0.8]],
                closed: false,
            },
        ]);
        marker.transform.scale = [-1., 1., 1.];
        project.scene.entities.push(marker);
        project.validate().unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        for tick in 0..4 {
            run(&mut runtime, 1, Input::default());
            let turned = angle(runtime.snapshot().entities[1].transform.rotation);
            assert!(super::angle_between(turned, 0.) < 1e-3, "tick {tick}: crate turned {turned}");
            // The spinner's body keeps turning at its rate, and the entity's world angle
            // follows it (a mismatch would reset the body every tick).
            let spinner = runtime.entity_handle(project.scene.entities[3].id).unwrap();
            let physics = runtime.physics_v2.as_ref().unwrap();
            let super::Kind::Dynamic(body) = physics.row(spinner.slot()).unwrap().kind else {
                panic!("the spinner is dynamic");
            };
            let body = physics.world().bodies[body].rotation().angle();
            let world = super::coordinates(runtime.world_matrix(spinner)).1;
            assert!(super::angle_between(body, world) < 1e-4, "tick {tick}: body {body}, world {world}");
            let expected = std::f32::consts::PI + std::f32::consts::FRAC_PI_2 * TICK * (tick + 1) as f32;
            assert!(super::angle_between(body, expected) < 1e-3, "tick {tick}: body {body}, expected {expected}");
        }
        let handle = runtime.entity_handle(project.scene.entities[4].id).unwrap();
        // All three centres of the world bounds should reflect and then return:
        // the circle uses its offset, the polygon and segment use their vertices.
        for sy in [1., -1., 1.] {
            runtime.transforms.get_mut(handle).unwrap().scale[1] = sy;
            runtime.step(TICK, Input::default());
            let physics = runtime.physics_v2.as_ref().unwrap();
            let row = physics.row(handle.slot()).unwrap();
            let parts = &physics.parts[row.parts()];
            assert_eq!(parts.len(), 3);
            for part in parts {
                let centre = physics.world().colliders[part.collider].compute_aabb().center();
                assert!(
                    (centre.x - 4.).abs() < 1e-5 && (centre.y - (3. + sy * 0.5)).abs() < 1e-5,
                    "collider bounds at {centre:?} for Y scale {sy}"
                );
            }
        }

        // Check the world axis itself. Two reflections can cancel in the determinant
        // even though the child's local angle still needs the inverse parent basis.
        project.scene.entities.pop(); // Keep the marker out of the spinner's path.
        for (parent, child) in [
            ([1., 1.], [-1., -1.]),
            ([-1., 1.], [-1., 1.]),
            ([1., -1.], [1., -1.]),
            ([2., 1.], [1., 1.]),
        ] {
            project.scene.entities[2].transform.scale = [parent[0], parent[1], 1.];
            project.scene.entities[3].transform.scale = [child[0], child[1], 1.];
            project.scene.entities[3].transform.rotation =
                glam::Quat::from_rotation_z(std::f32::consts::FRAC_PI_4).to_array();
            let mut runtime = Runtime::new(&project).unwrap();
            let spinner = runtime.entity_handle(project.scene.entities[3].id).unwrap();
            let initial = super::coordinates(runtime.world_matrix(spinner)).1;
            for tick in 1..=4 {
                runtime.step(TICK, Input::default());
                let actual = super::coordinates(runtime.world_matrix(spinner)).1;
                let expected = initial + std::f32::consts::FRAC_PI_2 * TICK * tick as f32;
                assert!(
                    super::angle_between(actual, expected) < 1e-3,
                    "tick {tick}, parent {parent:?}, child {child:?}: {actual} vs {expected}"
                );
            }
        }
    }

    /// A spawned static prefab with an offset collider holds a spawned ball where its
    /// shape is, not where its visual is, and lets it fall once despawned.
    #[test]
    fn v2_spawned_rows_collide_with_their_collider_shapes() {
        use crate::gameplay::Command;
        let mut project = room();
        let mut ledge = Entity::sprite("Ledge", [0.; 3], [2., 0.3, 1.], [1.; 4]);
        ledge.body = Some(Body {
            kind: BodyKind::Static,
            ..Default::default()
        });
        ledge.collider = Some(crate::Collider2D {
            shapes: vec![boxed([2., 0.3], [1., 0.])],
            ..Default::default()
        });
        let pebble = shaped("Pebble", [0.; 2], BodyKind::Dynamic, vec![circle(0.25)]);
        let mut prefabs = [uuid::Uuid::nil(); 2];
        for (index, entity) in [ledge, pebble].into_iter().enumerate() {
            let id = uuid::Uuid::from_u128(0x5c0 + index as u128);
            prefabs[index] = id;
            project.prefabs.insert(
                id,
                crate::Prefab {
                    id,
                    name: entity.name.clone(),
                    max_instances: 1,
                    entities: vec![entity],
                },
            );
        }
        project.validate().unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        let spawn = |prefab, offset| Command::SpawnPrefab {
            prefab,
            anchor: None,
            offset,
            rotation: 0.,
            velocity: [0.; 2],
        };
        // The ledge's shape spans x 3 to 5; its visual spans 2 to 4.
        runtime.apply_gameplay_command(spawn(prefabs[0], [3., 2.]));
        runtime.apply_gameplay_command(spawn(prefabs[1], [4.6, 4.]));
        run(&mut runtime, 90, Input::default());
        assert!(runtime.collision_scratch.iter().any(|&(center, size, ..)|
            center[..2] == [4., 2.] && size[0] == 2.));
        let landed = find(&runtime, "Pebble").unwrap().transform.position;
        assert!((landed[1] - 2.4).abs() < 0.05, "pebble rests on the shape at {landed:?}");
        let ledge = find(&runtime, "Ledge").unwrap().id;
        runtime.apply_gameplay_command(Command::Despawn { entity: ledge });
        run(&mut runtime, 90, Input::default());
        let fell = find(&runtime, "Pebble").unwrap().transform.position;
        assert!((fell[1] - 0.25).abs() < 0.05, "pebble falls to the floor at {fell:?}");
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
    }

    /// A sensor collider lets bodies through.
    #[test]
    fn v2_sensor_colliders_do_not_block() {
        let mut project = shapes_room(vec![boxed([20., 1.], [0., -0.5])]);
        let mut veil = shaped("Veil", [0., 2.], BodyKind::Static, vec![boxed([4., 0.5], [0.; 2])]);
        veil.collider.as_mut().unwrap().sensor = true;
        project.scene.entities.push(veil);
        project.scene.entities.push(shaped("Ball", [0., 4.], BodyKind::Dynamic, vec![circle(0.5)]));
        project.validate().unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        run(&mut runtime, 120, Input::default());
        let ball = position(&runtime, 2);
        assert!((ball[1] - 0.5).abs() < 0.05, "ball fell through the sensor to {ball:?}");
        assert_eq!(runtime.collision_scratch.len(), 1, "only the floor blocks navigation");
    }

    /// Physics v1 refuses authored colliders and kinematic bodies. A v2 player can
    /// use a solid collider on a dynamic body.
    #[test]
    fn colliders_need_v2_and_players_need_solid_dynamic_bodies() {
        let mut project = shapes_room(vec![boxed([2., 1.], [0.; 2])]);
        project.validate().unwrap();
        project.settings.physics.version = crate::PhysicsVersion::V1;
        let error = project.validate().unwrap_err();
        assert!(error.contains("mir.collider requires physics v2"), "{error}");
        project.scene.entities[0].collider = None;
        project.scene.entities[0].body.as_mut().unwrap().kind = BodyKind::Kinematic;
        let error = project.validate().unwrap_err();
        assert!(error.contains("kinematic bodies require physics v2"), "{error}");
        let mut project = room();
        project.scene.entities[0].collider = Some(crate::Collider2D::boxed([1.; 2]));
        project.validate().unwrap();
        project.scene.entities[0].collider.as_mut().unwrap().sensor = true;
        assert!(project.validate().unwrap_err().contains("sensor"));
        project.scene.entities[0].collider = None;
        project.scene.entities[0].player_controller.as_mut().unwrap().platformer = None;
        for kind in [BodyKind::Kinematic, BodyKind::Static] {
            project.scene.entities[0].body.as_mut().unwrap().kind = kind;
            assert!(project.validate().unwrap_err().contains("player controller"));
        }
        // A collider needs a body.
        let mut project = shapes_room(vec![boxed([2., 1.], [0.; 2])]);
        project.scene.entities[0].body = None;
        assert!(project.validate().unwrap_err().contains("needs a 2D body"));
    }

    /// Every polygon validation accepts keeps all its corners in parry: corners turning
    /// down to validation's 2°, and the thin triangles around parry's 1.5° cut-off.
    #[test]
    fn validated_convex_points_keep_every_corner_in_parry() {
        let mut accepted = 0;
        for step in 0..400 {
            let height = 0.0005 + step as f32 * 0.0005;
            for width in [0.01_f32, 1., 10., 100.] {
                for points in [
                    vec![[0., 0.], [width, 0.], [width * 0.5, height]],
                    vec![[0., 0.], [width, 0.], [width, 1.], [width * 0.5, 1. + height], [0., 1.]],
                ] {
                    if !crate::collider::is_convex_hull(&points) {
                        continue;
                    }
                    accepted += 1;
                    let polygon = rapier2d::parry::shape::ConvexPolygon::from_convex_polyline(
                        points.iter().copied().map(rapier2d::math::Vector::from_array).collect(),
                    );
                    assert_eq!(
                        polygon.map(|polygon| polygon.points().len()),
                        Some(points.len()),
                        "{points:?}"
                    );
                }
            }
        }
        assert!(accepted > 1000, "{accepted} accepted");
    }

    /// A persistent kinematic body carried into a scene over the copy the scene authors
    /// jumps to where it was: it does not sweep from the copy's place to there and fling
    /// the crate resting against the copy.
    #[test]
    fn v2_carried_kinematic_body_jumps_without_flinging_a_crate() {
        let scene = |id: u128, name: &str| {
            let mut scene = Project::new(name.into(), "empty").unwrap().scene;
            scene.id = uuid::Uuid::from_u128(id);
            scene.name = name.into();
            scene.entities.push(fixed("Floor", [0., -0.5], [30., 1.]));
            scene
        };
        let mut lift = Entity::sprite("Lift", [0., 0.5, 0.], [1.; 3], [1.; 4]);
        lift.gameplay.persist = true;
        lift.transform.scale[1] = -1.;
        lift.collider = Some(crate::Collider2D {
            shapes: vec![
                crate::ColliderShape::Box { size: [1.; 2], offset: [0.; 2], angle: 0. },
                crate::ColliderShape::Circle { radius: 0.2, offset: [0., -2.] },
            ],
            ..Default::default()
        });
        lift.body = Some(Body {
            kind: BodyKind::Kinematic,
            ..Default::default()
        });
        let mut project = room();
        project.scene = scene(0xa, "A");
        project.scene.entities.push(lift.clone());
        let mut other = scene(0xb, "B");
        lift.transform.scale[1] = 1.;
        other.entities.push(lift.clone());
        let mut prop = Entity::sprite("Crate", [1.01, 0.5, 0.], [1.; 3], [1.; 4]);
        prop.body = Some(Body {
            friction: 0.5,
            ..Default::default()
        });
        other.entities.push(prop);
        project.flow.scenes.push(other);
        project.validate().unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        run(&mut runtime, 5, Input::default());
        // A script carries the lift to x 6 in A, then B is entered.
        let handle = runtime.entity_handle(lift.id).unwrap();
        runtime.transforms.get_mut(handle).unwrap().position = [6., 0.5, 0.];
        run(&mut runtime, 1, Input::default());
        runtime.enter_scene(uuid::Uuid::from_u128(0xb), None).unwrap();
        run(&mut runtime, 3, Input::default());
        let lifted = position(&runtime, 1);
        assert!((lifted[0] - 6.).abs() < 1e-4, "lift at {lifted:?}");
        let handle = runtime.entity_handle(lift.id).unwrap();
        let physics = runtime.physics_v2.as_ref().unwrap();
        let row = physics.row(handle.slot()).unwrap();
        let circle = &physics.parts[row.parts()][1];
        let y = physics.world().colliders[circle.collider].translation().y;
        assert!((y - 2.5).abs() < 1e-4, "circle did not follow the carried reflection: {y}");
        let crate_ = position(&runtime, 2);
        assert!((crate_[0] - 1.01).abs() < 0.02 && (crate_[1] - 0.5).abs() < 0.02, "crate at {crate_:?}");
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
    }

    /// Each pair of the 2D shapes physics v2 builds (box, circle, capsule, segment,
    /// convex polygon) keeps one contact manifold of at most two points, which the
    /// narrow phase's prepared pairs hold (`PrepareCounts`). Start apart and then put
    /// every pair in contact. Segments have zero thickness so two of them must cross.
    #[test]
    fn v2_shape_pairs_keep_one_manifold_of_two_points() {
        use rapier2d::prelude::*;
        let shapes = || {
            [
                ColliderBuilder::cuboid(0.5, 0.5),
                ColliderBuilder::ball(0.5),
                ColliderBuilder::capsule_y(0.3, 0.3),
                ColliderBuilder::segment(Vector::new(-0.6, 0.), Vector::new(0.6, 0.1)),
                ColliderBuilder::convex_polyline(vec![
                    Vector::new(-0.5, -0.4),
                    Vector::new(0.5, -0.4),
                    Vector::new(0.3, 0.5),
                    Vector::new(-0.4, 0.4),
                ])
                .unwrap(),
            ]
        };
        for (a, fixed) in shapes().into_iter().enumerate() {
            for (b, moving) in shapes().into_iter().enumerate() {
                let lines = fixed.shape.as_segment().is_some() && moving.shape.as_segment().is_some();
                for (height, turn) in [(0.26, 0.25), (0.2, -0.45), (0.1, 0.95)] {
                    let mut world = PhysicsWorld::new();
                    world.gravity = Vector::ZERO;
                    world.insert_collider(fixed.clone(), None);
                    let (body, _) = world.insert(
                        RigidBodyBuilder::dynamic()
                            .additional_mass(1.)
                            .translation(Vector::new(0.05, 3.))
                            .rotation(turn),
                        moving.clone(),
                    );
                    world.step();
                    assert!(!world.contact_pairs().any(|p| p.has_any_active_contact()));
                    let y = if lines { 0.03 } else { height };
                    world.bodies[body].set_translation(Vector::new(0.05, y), true);
                    let mut touched = false;
                    for _ in 0..10 {
                        world.step();
                        for pair in world.contact_pairs() {
                            assert!(pair.manifolds().len() <= 1, "{a}/{b}: {} manifolds", pair.manifolds().len());
                            for manifold in pair.manifolds() {
                                assert!(manifold.points.len() <= 2, "{a}/{b} at {turn}");
                                touched |= !manifold.points.is_empty() && pair.has_any_active_contact();
                            }
                        }
                    }
                    assert!(touched, "no contact points for {a}/{b} at {turn} radians");
                }
            }
        }
    }

}
