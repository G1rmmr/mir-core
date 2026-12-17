//! A scene joint is an impulse joint, ordered by the owning body's stable row.
//! The immutable metadata below survives rewind. All changing frames and impulses
//! live in the Rapier world and return with its snapshot.
use super::*;
use crate::{JointKind, Transform, storage::SparseSet};

#[derive(Default)]
pub(super) struct Joints {
    links: Vec<Link>,
    fixed: Vec<(usize, RigidBodyHandle)>,
}

struct Link {
    handle: ImpulseJointHandle,
    owner: EntityId,
    target: EntityId,
    frames: Frames,
}

struct Frames {
    anchor: Vector,
    target_anchor: Vector,
    axis: Vector,
    relative: Rotation,
}

impl Frames {
    /// The body rotation already includes the direction of the world X basis.
    /// Reflection therefore changes the sign of local Y only, just as for shapes.
    fn poses(&self, owner_mirrored: bool, target_mirrored: bool) -> (Pose, Pose) {
        let reflect = |mut v: Vector, mirrored| {
            if mirrored {
                v.y = -v.y;
            }
            v
        };
        let mut first = Pose::from_translation(reflect(self.anchor, owner_mirrored));
        first.rotation = GenericJoint::complete_ang_frame(reflect(self.axis, owner_mirrored));
        let mut second = Pose::from_translation(reflect(self.target_anchor, target_mirrored));
        // Align the frames in world space at load. Fixed and prismatic joints
        // constrain their relative angle, without forcing both bodies upright.
        second.rotation = self.relative * first.rotation;
        (first, second)
    }
}

/// Give only referenced static rows a rigid body. The actual colliders must be
/// children of this body so Rapier's joint contact filter sees both endpoints.
fn fixed_body(
    world: &mut PhysicsWorld,
    parts: &[Part],
    matrix: glam::Mat4,
) -> (RigidBodyHandle, bool) {
    if let Some(existing) = world.colliders[parts[0].collider].parent() {
        return (existing, false);
    }
    let (center, angle) = coordinates(matrix);
    let pose = Pose::new(center, angle);
    let handle = world.bodies.insert(RigidBodyBuilder::fixed().pose(pose));
    for part in parts {
        world
            .colliders
            .set_parent(part.collider, Some(handle), &mut world.bodies);
        let local = Pose::new(part.offset, part.angle);
        let collider = &mut world.colliders[part.collider];
        collider.set_position_wrt_parent(local);
        collider.set_position(pose * local);
    }
    (handle, true)
}

/// Called after every ordinary body exists, before reserving solver storage.
pub(super) fn prepare(physics: &mut PhysicsV2, runtime: &Runtime) {
    let world = physics
        .world
        .as_deref_mut()
        .expect("physics v2 world is available");
    for row in &physics.rows {
        let (Kind::Dynamic(owner), true) = (row.kind, row.active) else {
            continue;
        };
        let Some(spec) = &runtime.authored.entities[row.entity.slot()].joint else {
            continue;
        };
        let target_entity = runtime
            .entity_handle(spec.target)
            .expect("validated joint target");
        let index = physics.by_slot[target_entity.slot()] as usize;
        let target_row = &physics.rows[index];
        let owner_matrix = runtime.world_matrix(row.entity);
        let target_matrix = runtime.world_matrix(target_entity);
        let target = match target_row.kind {
            Kind::Fixed => {
                let (body, new) =
                    fixed_body(world, &physics.parts[target_row.parts()], target_matrix);
                if new {
                    physics.joints.fixed.push((index, body));
                }
                body
            }
            Kind::Dynamic(body) | Kind::Kinematic(body) => body,
            Kind::Character(_) => unreachable!("characters cannot be joint endpoints"),
        };
        let frames = Frames {
            anchor: Vector::from_array(spec.anchor),
            target_anchor: Vector::from_array(spec.target_anchor),
            axis: if matches!(spec.kind, JointKind::Prismatic) {
                Vector::from_array(spec.axis).normalize()
            } else {
                Vector::X
            },
            relative: world.bodies[target].rotation().inverse() * *world.bodies[owner].rotation(),
        };
        let (first, second) = frames.poses(
            crate::collider::mirrored(owner_matrix),
            crate::collider::mirrored(target_matrix),
        );
        let builder = match spec.kind {
            JointKind::Revolute => GenericJointBuilder::new(JointAxesMask::LOCKED_REVOLUTE_AXES),
            JointKind::Prismatic => GenericJointBuilder::new(JointAxesMask::LOCKED_PRISMATIC_AXES),
            JointKind::Fixed => GenericJointBuilder::new(JointAxesMask::LOCKED_FIXED_AXES),
            // The coupled linear axes measure radial distance. Equal limits
            // constrain compression and extension with a single bilateral row.
            JointKind::Distance => GenericJointBuilder::new(JointAxesMask::empty())
                .coupled_axes(JointAxesMask::LIN_AXES)
                .limits(JointAxis::LinX, [spec.distance; 2]),
        };
        let joint = builder
            .local_frame1(first)
            .local_frame2(second)
            .contacts_enabled(spec.contacts_enabled)
            .build();
        let handle = world.impulse_joints.insert(owner, target, joint, false);
        physics.joints.links.push(Link {
            handle,
            owner: row.entity,
            target: target_entity,
            frames,
        });
    }
}

/// Run before fixed collider synchronization: character queries may read the
/// parent's pose and local offset during that synchronization.
pub(super) fn sync(
    physics: &mut PhysicsV2,
    parents: &SparseSet<EntityId>,
    transforms: &SparseSet<Transform>,
) {
    let world = physics
        .world
        .as_deref_mut()
        .expect("physics v2 world is available");
    let matrix = |entity| {
        parent_matrix(entity, parents, transforms) * transforms.get(entity).unwrap().matrix()
    };
    for &(index, handle) in &physics.joints.fixed {
        let row = &physics.rows[index];
        let transform = matrix(row.entity);
        let (center, angle) = coordinates(transform);
        let pose = Pose::new(center, angle);
        if *world.bodies[handle].position() != pose {
            world.bodies[handle].set_position(pose, true);
            for (_, _, _, joint) in world.impulse_joints.attached_joints(handle) {
                world.bodies[joint.body1()].wake_up(true);
            }
        }
        let reversed = row
            .initial_mirror
            .is_some_and(|initial| initial != crate::collider::mirrored(transform));
        if reversed != row.reversed {
            for part in &physics.parts[row.parts()] {
                let (offset, angle) = part.local_pose(reversed);
                world.colliders[part.collider].set_position_wrt_parent(Pose::new(offset, angle));
            }
        }
    }
    for link in &physics.joints.links {
        let (first, second) = link.frames.poses(
            crate::collider::mirrored(matrix(link.owner)),
            crate::collider::mirrored(matrix(link.target)),
        );
        let joint = world.impulse_joints.get(link.handle).unwrap();
        if joint.data.local_frame1 == first && joint.data.local_frame2 == second {
            continue;
        }
        // A reflected anchor invalidates the solver's cached impulses. Mutating
        // only changed links keeps unchanged islands asleep.
        let joint = world.impulse_joints.get_mut(link.handle, true).unwrap();
        joint.data.local_frame1 = first;
        joint.data.local_frame2 = second;
        joint.impulses = Default::default();
        for limit in &mut joint.data.limits {
            limit.impulse = 0.;
        }
    }
}

impl Joints {
    pub(super) fn hash_state(
        &self,
        world: &PhysicsWorld,
        out: &mut impl std::io::Write,
    ) -> std::io::Result<()> {
        for link in &self.links {
            let joint = world.impulse_joints.get(link.handle).unwrap();
            for frame in [joint.data.local_frame1, joint.data.local_frame2] {
                for value in [
                    frame.translation.x,
                    frame.translation.y,
                    frame.rotation.cos(),
                    frame.rotation.sin(),
                ] {
                    out.write_all(&value.to_bits().to_le_bytes())?;
                }
            }
            for axis in 0..joint.data.limits.len() {
                for value in [
                    joint.impulses[axis],
                    joint.data.limits[axis].impulse,
                    joint.data.motors[axis].impulse,
                ] {
                    out.write_all(&value.to_bits().to_le_bytes())?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        Body, BodyKind, Entity, Joint2D, JointKind, PhysicsVersion, Project,
        runtime::{Input, Runtime, events::Event},
    };
    use glam::{Quat, Vec2, Vec3};
    use std::f32::consts::FRAC_PI_2;

    fn pair(kind: JointKind, target_kind: BodyKind) -> Project {
        let mut project = Project::new("Linked bodies".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        project.settings.physics.version = PhysicsVersion::V2;
        let body = |name: &str, kind| {
            let mut entity = Entity::sprite(name, [0.; 3], [0.25, 0.25, 1.], [1.; 4]);
            entity.body = Some(Body {
                kind,
                gravity: 0.,
                ..Default::default()
            });
            entity
        };
        let target = body("Target", target_kind);
        let mut owner = body("Owner", BodyKind::Dynamic);
        owner.joint = Some(Joint2D::new(kind, target.id));
        // Forward reference: the target need not precede the joint owner.
        project.scene.entities.extend([owner, target]);
        project
    }

    fn run(runtime: &mut Runtime, ticks: usize) {
        for _ in 0..ticks {
            runtime.step(1. / 60., Input::default());
        }
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
    }

    fn position(entity: &Entity) -> Vec2 {
        Vec3::from_array(entity.transform.position).truncate()
    }

    fn axis(entity: &Entity) -> Vec2 {
        (Quat::from_array(entity.transform.rotation) * Vec3::X).truncate()
    }

    #[test]
    fn revolute_pivot_stays_pinned_as_a_mirrored_arm_turns() {
        let mut project = pair(JointKind::Revolute, BodyKind::Static);
        let owner = &mut project.scene.entities[0];
        owner.transform.position[1] = 1.;
        owner.transform.scale[1] = -1.;
        owner.joint.as_mut().unwrap().anchor = [0., 1.];
        let body = owner.body.as_mut().unwrap();
        body.angular_velocity = 120.;
        body.initial_velocity = [-120_f32.to_radians(), 0.];
        let mut runtime = Runtime::new(&project).unwrap();
        run(&mut runtime, 30);
        let snapshot = runtime.snapshot();
        let arm = &snapshot.entities[0];
        let pivot = arm.transform.matrix().transform_point3(Vec3::Y);
        assert!(pivot.length() < 0.02, "pivot drifted to {pivot:?}");
        assert!(
            position(arm).x < -0.6 && axis(arm).y > 0.6,
            "arm did not rotate"
        );
    }

    #[test]
    fn prismatic_axis_is_local_and_follows_a_moving_rail_without_twisting() {
        let mut project = pair(JointKind::Prismatic, BodyKind::Kinematic);
        let owner = &mut project.scene.entities[0];
        owner.transform.rotation = Quat::from_rotation_z(FRAC_PI_2).to_array();
        owner.joint.as_mut().unwrap().axis = [3., 0.];
        let body = owner.body.as_mut().unwrap();
        body.initial_velocity = [5., 3.];
        body.angular_velocity = 90.;
        project.scene.entities[1]
            .body
            .as_mut()
            .unwrap()
            .initial_velocity = [1., 0.];
        let mut runtime = Runtime::new(&project).unwrap();
        run(&mut runtime, 30);
        let snapshot = runtime.snapshot();
        let slider = &snapshot.entities[0];
        let rail = position(&snapshot.entities[1]);
        let travel = position(slider) - rail;
        assert!((rail.x - 0.5).abs() < 0.001);
        assert!(
            travel.x.abs() < 0.02 && travel.y > 1.,
            "relative travel {travel:?}"
        );
        assert!(axis(slider).y > 0.999, "lost initial relative angle");
    }

    #[test]
    fn distance_corrects_compression_extension_and_coincident_anchors() {
        for start in [0., 0.5, 2.] {
            let mut project = pair(JointKind::Distance, BodyKind::Dynamic);
            let owner = &mut project.scene.entities[0];
            owner.transform.position[0] = start;
            owner.joint.as_mut().unwrap().distance = 1.25;
            let mut runtime = Runtime::new(&project).unwrap();
            run(&mut runtime, 60);
            let snapshot = runtime.snapshot();
            let a = position(&snapshot.entities[0]);
            let b = position(&snapshot.entities[1]);
            assert!(
                (a.distance(b) - 1.25).abs() < 0.01,
                "start {start}: {a:?}, {b:?}"
            );
            // Equal masses share the correction. Pinning the target would move their centre.
            assert!(
                (a + b - Vec2::X * start).length() < 0.01,
                "unbalanced {a:?}, {b:?}"
            );
        }
    }

    #[test]
    fn fixed_links_share_one_static_body_and_rewind_its_transform_and_impulses() {
        let mut project = pair(JointKind::Fixed, BodyKind::Static);
        let owner = &mut project.scene.entities[0];
        owner.transform.position = [1., 0.5, 0.];
        owner.transform.rotation = Quat::from_rotation_z(FRAC_PI_2).to_array();
        owner.joint.as_mut().unwrap().anchor = [0., 1.];
        owner.joint.as_mut().unwrap().target_anchor = [0., 0.5];
        project.scene.entities[1].collider = Some(crate::Collider2D {
            shapes: vec![crate::ColliderShape::Circle {
                radius: 0.125,
                offset: [0., 0.5],
            }],
            ..Default::default()
        });
        let target = project.scene.entities[1].id;
        let mut other = Entity::sprite("Second", [-1., 0., 0.], [0.25, 0.25, 1.], [1.; 4]);
        other.body = Some(Body {
            gravity: 0.,
            ..Default::default()
        });
        other.joint = Some(Joint2D {
            anchor: [1., 0.],
            ..Joint2D::new(JointKind::Fixed, target)
        });
        project.scene.entities.push(other);
        let mut runtime = Runtime::new(&project).unwrap();
        let state = |runtime: &Runtime| {
            let physics = runtime.physics_v2.as_ref().unwrap();
            assert_eq!(physics.world().bodies.len(), 3);
            let mut bytes = Vec::new();
            physics.hash_state(&runtime.velocities, &mut bytes).unwrap();
            bytes
        };
        let initial = state(&runtime);
        for _ in 0..2 {
            run(&mut runtime, 150); // Let the assembly sleep before moving its support.
            let handle = runtime.entity_handle(target).unwrap();
            let base = runtime.transforms.get_mut(handle).unwrap();
            base.position[0] = 2.;
            base.rotation = Quat::from_rotation_z(FRAC_PI_2).to_array();
            base.scale[1] = -1.;
            run(&mut runtime, 90);
            let snapshot = runtime.snapshot();
            let first = &snapshot.entities[0];
            let second = &snapshot.entities[2];
            assert!(position(first).distance(Vec2::new(2.5, 1.)) < 0.02 && axis(first).x < -0.999);
            assert!(position(second).distance(Vec2::new(2., -1.)) < 0.02 && axis(second).y > 0.999);
            // The target's reflected collider must stay on the same point as
            // the first joint's nonzero target anchor, including its proxy.
            let physics = runtime.physics_v2.as_ref().unwrap();
            let row = &physics.rows[physics.by_slot[handle.slot()] as usize];
            let part = &physics.parts[row.parts().start];
            let center = physics.world().colliders[part.collider].translation();
            assert!((center.x - 2.5).abs() < 0.001 && center.y.abs() < 0.001);
            assert_ne!(state(&runtime), initial);
            runtime.rewind();
            assert_eq!(state(&runtime), initial);
        }
    }

    #[test]
    fn linked_static_contacts_can_be_suppressed_or_resolved() {
        for enabled in [false, true] {
            let mut project = pair(JointKind::Prismatic, BodyKind::Static);
            let owner = &mut project.scene.entities[0];
            owner.transform.position[1] = 0.5;
            owner.body.as_mut().unwrap().initial_velocity = [0., -2.];
            owner.gameplay.report_contacts = true;
            let joint = owner.joint.as_mut().unwrap();
            joint.axis = [0., 1.];
            joint.contacts_enabled = enabled;
            let mut runtime = Runtime::new(&project).unwrap();
            let mut entered = false;
            for _ in 0..30 {
                run(&mut runtime, 1);
                entered |= runtime
                    .events
                    .current()
                    .iter()
                    .any(|event| matches!(event, Event::Collision { entered: true, .. }));
            }
            let y = position(&runtime.snapshot().entities[0]).y;
            let expected = if enabled { 0.25 } else { -0.5 };
            assert!((y - expected).abs() < 0.015, "contacts {enabled}, y={y}");
            assert_eq!(entered, enabled);

            // Traverse the entire obstacle in one tick to verify that CCD
            // honors the same pair policy as the ordinary contact solver.
            project.scene.entities[0]
                .body
                .as_mut()
                .unwrap()
                .initial_velocity = [0., -60.];
            let mut fast = Runtime::new(&project).unwrap();
            run(&mut fast, 1);
            let y = position(&fast.snapshot().entities[0]).y;
            assert!(
                (y - expected).abs() < 0.015,
                "CCD contacts {enabled}, y={y}"
            );
        }
    }
}
