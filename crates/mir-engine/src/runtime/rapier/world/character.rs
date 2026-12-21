//! A sweep uses the same load-time geometry and local frame as the body's colliders.
use super::*;
use rapier2d::control::CharacterAutostep;
use rapier2d::parry::query::contact;

pub(super) struct Geometry {
    shape: SharedShape,
    local: Pose,
}

impl Geometry {
    /// Build both handednesses at load. A single part needs no compound or BVH.
    pub(super) fn prepare(parts: &[Part], world: &PhysicsWorld, reversed: bool) -> Self {
        let part_shape = |part: &Part| {
            let (offset, angle) = part.local_pose(reversed);
            let shape = match &part.orientations {
                Some(pair) => &pair[usize::from(reversed)],
                None => world.colliders[part.collider].shared_shape(),
            };
            (Pose::new(offset, angle), shape.clone())
        };
        if let [part] = parts {
            let (local, shape) = part_shape(part);
            Self { shape, local }
        } else {
            Self {
                shape: SharedShape::compound(parts.iter().map(part_shape).collect()),
                local: Pose::IDENTITY,
            }
        }
    }

    pub(super) fn query(
        &self,
        world: &PhysicsWorld,
        body: RigidBodyHandle,
        center: Vector,
    ) -> (&dyn Shape, Pose) {
        let mut pose = *world.bodies[body].position();
        pose.translation = center;
        (self.shape.as_ref(), pose * self.local)
    }
}

pub(super) fn query_geometry<'a>(
    geometry: Option<&'a [Geometry; 2]>,
    body: RigidBodyHandle,
    row: &Row,
    parts: &[Part],
    world: &'a PhysicsWorld,
    center: Vector,
) -> (&'a dyn Shape, Pose) {
    if let Some(geometry) = geometry {
        return geometry[usize::from(row.reversed)].query(world, body, center);
    }
    let collider = &world.colliders[parts[row.first_part as usize].collider];
    let mut pose = *world.bodies[body].position();
    pose.translation = center;
    (collider.shape(), pose)
}

// The standalone headless example can link the upstream crate without MIR's
// patches. It already uses the legacy slope algorithm.
#[cfg(not(feature = "zero-alloc"))]
#[allow(dead_code)]
trait UpstreamSlopes: Sized {
    fn with_legacy_slopes(self) -> Self {
        self
    }
}

#[cfg(not(feature = "zero-alloc"))]
impl UpstreamSlopes for KinematicCharacterController {}

pub(super) fn controller(
    tuning: crate::CharacterTuning,
    explicit_shape: bool,
) -> KinematicCharacterController {
    let controller = KinematicCharacterController {
        up: Vector::Y,
        offset: CharacterLength::Absolute(CHARACTER_OFFSET),
        slide: true,
        autostep: (tuning.step_height > 0.).then_some(CharacterAutostep {
            max_height: CharacterLength::Absolute(tuning.step_height),
            min_width: CharacterLength::Absolute(tuning.step_width),
            include_dynamic_bodies: false,
        }),
        max_slope_climb_angle: tuning.max_slope_degrees.to_radians(),
        min_slope_slide_angle: tuning.slide_slope_degrees.to_radians(),
        snap_to_ground: (tuning.snap_distance > 0.)
            .then_some(CharacterLength::Absolute(tuning.snap_distance)),
        ..Default::default()
    };
    if !explicit_shape && tuning == crate::CharacterTuning::default() {
        controller.with_legacy_slopes()
    } else {
        controller
    }
}

impl PhysicsV2 {
    /// Visits nearby tile runs from the current rigid-body pose. Work is done
    /// only on demand. Inspect individual parts so a compound body reports a run
    /// once without constructing a compound shape or a temporary contact list.
    fn visit_tile_contacts(
        &self,
        slot: usize,
        mut visit: impl FnMut(crate::runtime::TileContact),
    ) -> bool {
        use crate::runtime::TileContact;

        let Some(row) = self.row(slot).filter(|row| row.active) else {
            return false;
        };
        let Kind::Character(body) = row.kind else {
            return false;
        };
        let world = self.world();
        let body_pose = world.bodies[body].position();
        let parts = &self.parts[row.parts()];
        let active_parts = || {
            parts.iter()
                .map(|part| &world.colliders[part.collider])
                .filter(|collider| collider.is_enabled() && !collider.is_sensor())
                .map(|collider| {
                    let pose = body_pose * collider.position_wrt_parent().unwrap();
                    (collider, pose)
                })
        };
        let Some(bounds) = active_parts()
            .map(|(collider, pose)| collider.shape().compute_aabb(&pose))
            .reduce(|bounds, next| bounds.merged(&next))
        else {
            return true;
        };
        let queries = world.broad_phase.as_query_pipeline(
            world.narrow_phase.query_dispatcher(),
            &world.bodies,
            &world.colliders,
            QueryFilter::new().exclude_sensors().exclude_rigid_body(body),
        );
        for (handle, tile) in queries.intersect_aabb_conservative(bounds.loosened(RESTING_GAP)) {
            let Ok(index) = self.tile_runs.binary_search_by_key(&handle.into_raw_parts(), |(h, _)| {
                h.into_raw_parts()
            }) else {
                continue;
            };
            if !tile.is_enabled() {
                continue;
            }
            let mut nearest = None::<rapier2d::parry::query::Contact>;
            for (part, pose) in active_parts() {
                if !part.collision_groups().test(tile.collision_groups()) {
                    continue;
                }
                let Ok(Some(sample)) = contact(
                    &pose, part.shape(), tile.position(), tile.shape(), RESTING_GAP,
                ) else {
                    continue;
                };
                if sample.dist <= RESTING_GAP
                    && nearest.is_none_or(|previous| sample.dist < previous.dist)
                {
                    nearest = Some(sample);
                }
            }
            if let Some(sample) = nearest {
                visit(TileContact {
                    run: self.tile_runs[index].1,
                    point: sample.point2.to_array(),
                    normal: sample.normal2.to_array(),
                    distance: sample.dist,
                });
            }
        }
        true
    }

    /// A sweep doesn't report a wall alongside a stationary character. Test each actual
    /// surface at the final pose, including slopes and platform targets. Report a row
    /// just once even when several of its parts touch several character parts.
    pub(in crate::runtime) fn resting_contacts(
        &self,
        character: usize,
        center: glam::Vec3,
        desired_y: f32,
        groups: InteractionGroups,
        mut touching: impl FnMut(usize, ContactInfo),
    ) {
        let world = self.world();
        let state = &self.characters[character];
        let (shape, pose) = query_geometry(
            state.geometry.as_ref(), state.body,
            &self.rows[state.row], &self.parts, world, Vector::new(center.x, center.y),
        );
        let bounds = shape.compute_aabb(&pose).loosened(RESTING_GAP);
        for row in &self.rows {
            if !row.active || !matches!(row.kind, Kind::Fixed | Kind::Kinematic(_)) {
                continue;
            }
            let resting = self.parts[row.parts()].iter().find_map(|part| {
                let other = &world.colliders[part.collider];
                if !other.is_enabled()
                    || other.is_sensor()
                    || !groups.test(other.collision_groups())
                    || !bounds.intersects(&other.compute_aabb())
                    || !one_way::blocks_moving(other, other.position(), shape, &pose, desired_y)
                {
                    return None;
                }
                let touches = |at: &Pose, part: &dyn Shape| {
                    contact(at, part, other.position(), other.shape(), RESTING_GAP)
                        .ok()
                        .flatten()
                        .filter(|hit| (-0.0001..=RESTING_GAP).contains(&hit.dist))
                        .map(|hit| ContactInfo {
                            point: hit.point2.to_array(),
                            normal: hit.normal1.to_array(),
                            impulse: 0.,
                        })
                };
                match shape.as_compound() {
                    Some(compound) => compound
                        .shapes()
                        .iter()
                        .find_map(|(local, part)| touches(&(pose * local), part.as_ref())),
                    None => touches(&pose, shape),
                }
            });
            if let Some(sample) = resting {
                touching(row.entity.slot(), sample);
            }
        }
    }
}

impl Runtime {
    /// Visits tiles presently touching a physics v2 character, including the
    /// controller's resting gap. Returns false for an absent entity, a non-
    /// character body, or physics v1. A valid character may have no contacts.
    ///
    /// Samples the loaded or last synchronized physical pose, including paused
    /// or rewound worlds. Reports each merged run once even when multiple
    /// character parts meet it. The closest part wins; equal distances preserve
    /// authored part order. Delivery order between different runs is unspecified;
    /// compare or sort their stable scene-local IDs if order matters. No contact
    /// events are generated and no entity IDs are invented for tiles.
    pub fn visit_character_tile_contacts(
        &self,
        id: uuid::Uuid,
        visit: impl FnMut(crate::runtime::TileContact),
    ) -> bool {
        let Some(entity) = self.resolve(id) else {
            return false;
        };
        self.physics_v2.as_deref().is_some_and(|physics| {
            physics.visit_tile_contacts(entity.slot(), visit)
        })
    }
}
