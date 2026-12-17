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
        let geometry = &state.geometry[usize::from(self.rows[state.row].reversed)];
        let (shape, pose) = geometry.query(world, state.body, Vector::new(center.x, center.y));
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
