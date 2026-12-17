//! A platform supports bodies on its upward-facing surfaces in world space. Each
//! shape is a separate Rapier collider, including each segment of a polyline.
use rapier2d::parry::{query::contact, shape::Shape};
use rapier2d::prelude::*;

/// Reserve the contact hook for one-way colliders. Ordinary colliders and tiles
/// keep their empty flags and their usual slot in user_data.
pub(super) fn hooks(one_way: bool) -> ActiveHooks {
    if one_way {
        ActiveHooks::MODIFY_SOLVER_CONTACTS | ActiveHooks::FILTER_CONTACT_PAIRS
    } else {
        ActiveHooks::empty()
    }
}

fn platform(collider: &Collider) -> bool {
    collider
        .active_hooks()
        .contains(ActiveHooks::MODIFY_SOLVER_CONTACTS)
}

struct Platforms;

impl PhysicsHooks for Platforms {
    fn filter_contact_pair(&self, context: &PairFilterContext) -> Option<SolverFlags> {
        // CCD stops a sweep before the contact modification hook can run. Skip
        // ascending sweeps relative to the platform, including a descending lift.
        let (support, other) = if platform(&context.colliders[context.collider1]) {
            (context.rigid_body1, context.rigid_body2)
        } else {
            (context.rigid_body2, context.rigid_body1)
        };
        let body = &context.bodies[other?];
        if !body.is_dynamic() {
            return None;
        }
        if body.is_ccd_active() {
            let speed = support.map_or(0., |handle| context.bodies[handle].linvel().y);
            if body.linvel().y > speed {
                return None;
            }
        }
        Some(SolverFlags::COMPUTE_RIGID_IMPULSES)
    }

    fn modify_solver_contacts(&self, context: &mut ContactModificationContext) {
        // Rapier compares collider 1's local normal, regardless of which collider
        // is the platform. Its manifold remembers a crossing until the two shapes
        // separate, even as the normal flips halfway through the platform.
        let first = &context.colliders[context.collider1];
        let up = if platform(first) {
            Vector::Y
        } else {
            -Vector::Y
        };
        let local = first.rotation().inverse().transform_vector(up);
        context.update_as_oneway_platform(local, std::f32::consts::FRAC_PI_2 - 1e-3);
    }
}

pub(in crate::runtime::rapier) fn step(world: &mut PhysicsWorld) {
    world.step_with_events(&Platforms, &());
}

/// Character queries see the lift at its destination. Classify the side the
/// character started on against the lift's pose at the start of the step.
pub(super) fn blocks(
    collider: &Collider,
    world: &PhysicsWorld,
    shape: &dyn Shape,
    pose: &Pose,
    desired_y: f32,
) -> bool {
    if !platform(collider) {
        return true;
    }
    if let (Some(parent), Some(local)) = (collider.parent(), collider.position_wrt_parent()) {
        let start = world.bodies[parent].position() * local;
        return blocks_moving(collider, &start, shape, pose, desired_y);
    }
    blocks_moving(collider, collider.position(), shape, pose, desired_y)
}

pub(super) fn blocks_moving(
    collider: &Collider,
    start: &Pose,
    shape: &dyn Shape,
    pose: &Pose,
    desired_y: f32,
) -> bool {
    if !platform(collider) {
        return true;
    }
    if desired_y > 0. {
        return false;
    }
    // A jump whose apex is inside the platform must fall back through it.
    // On a ramp or a round surface the top of the bounds can be far above the
    // actual surface at the character's feet. Ask for that surface only in the
    // ambiguous band, using the entire character, including any shape offsets.
    const SLOP: f32 = 1e-3;
    // A rotated compound's bounding box includes the empty corners of its
    // local box. Take the lowest real part, or a thin platform can vanish.
    let feet = match shape.as_compound() {
        Some(compound) => compound
            .shapes()
            .iter()
            .map(|(local, part)| part.compute_aabb(&(pose * local)).mins.y)
            .fold(f32::INFINITY, f32::min),
        None => shape.compute_aabb(pose).mins.y,
    };
    let bounds = collider.shape().compute_aabb(start);
    if feet >= bounds.maxs.y - SLOP {
        return true;
    }
    if feet < bounds.mins.y - SLOP {
        return false;
    }
    matches!(
        contact(start, collider.shape(), pose, shape, bounds.maxs.y - feet + super::RESTING_GAP),
        Ok(Some(hit)) if hit.normal1.y > 1e-3 && hit.dist >= -SLOP
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{Input, Runtime, events::Event};
    use crate::{
        Body, BodyKind, Collider2D, Entity, PhysicsVersion, Platformer, PlayerController2D, Project,
    };

    #[test]
    fn rotated_compound_must_clear_the_surface_before_it_can_land() {
        let ledge = ColliderBuilder::cuboid(4., 0.02)
            .translation(Vector::new(0., -0.02))
            .active_hooks(hooks(true))
            .build();
        let shape = SharedShape::compound(vec![
            (Pose::new(-Vector::X, 0.), SharedShape::ball(0.2)),
            (Pose::new(Vector::X, 0.), SharedShape::ball(0.2)),
        ]);
        let blocks_at = |gap: f32, dy: f32| {
            let y = std::f32::consts::FRAC_1_SQRT_2 + 0.2 + gap;
            let pose = Pose::new(Vector::new(0., y), std::f32::consts::FRAC_PI_4);
            blocks_moving(&ledge, ledge.position(), shape.as_ref(), &pose, dy)
        };
        assert!(!blocks_at(-0.02, -0.1));
        assert!(!blocks_at(0., 0.1));
        assert!(blocks_at(0., 0.));
        assert!(blocks_at(0.01, -0.1));
    }

    #[test]
    fn character_and_crate_cross_from_below_then_report_landing_on_top() {
        for kind in [BodyKind::Static, BodyKind::Kinematic] {
            let mut project = Project::new("One-way platform".into(), "empty").unwrap();
            project.settings.two_dimensional = true;
            project.settings.physics.version = PhysicsVersion::V2;
            let mut player = Entity::sprite("Player", [-2., 0.5, 0.], [1.; 3], [1.; 4]);
            player.player_controller = Some(PlayerController2D {
                platformer: Some(Platformer {
                    jump_speed: 8.,
                    ..Platformer::new(0.5)
                }),
                ..Default::default()
            });
            player.body = Some(Body {
                gravity: 20.,
                ..Default::default()
            });
            player.gameplay.report_contacts = true;
            let mut prop = Entity::sprite("Crate", [2., 0.5, 0.], [1.; 3], [1.; 4]);
            prop.body = Some(Body {
                gravity: 20.,
                initial_velocity: [0., 8.],
                ..Default::default()
            });
            let mut floor = Entity::sprite("Floor", [0., -0.5, 0.], [10., 1., 1.], [1.; 4]);
            floor.body = Some(Body {
                kind: BodyKind::Static,
                ..Default::default()
            });
            let mut ledge = Entity::sprite("Ledge", [0., 1.2, 0.], [10., 0.2, 1.], [1.; 4]);
            ledge.collider = Some(Collider2D {
                one_way: true,
                ..Collider2D::boxed([10., 0.2])
            });
            ledge.body = Some(Body {
                kind: kind.clone(),
                ..Default::default()
            });
            ledge.gameplay.report_contacts = true;
            let actors = [player.id, prop.id];
            let platform = ledge.id;
            project.scene.entities.extend([player, prop, floor, ledge]);
            project.validate().unwrap();
            let mut runtime = Runtime::new(&project).unwrap();
            let mut landed = [false; 2];
            for tick in 0..90 {
                runtime.step(
                    1. / 60.,
                    Input {
                        jump: tick == 3,
                        ..Default::default()
                    },
                );
                for event in runtime.events.current() {
                    if let Event::Collision {
                        entities,
                        entered: true,
                        contact,
                    } = event
                        && entities.contains(&platform)
                    {
                        assert!(contact.is_some(), "a one-way landing must have a surface contact");
                        assert!(tick > 20, "{kind:?}: blocked on ascent at tick {tick}");
                        for (i, actor) in actors.iter().enumerate() {
                            landed[i] |= entities.contains(actor);
                        }
                    }
                }
                if tick == 23 || tick == 89 {
                    let snapshot = runtime.snapshot();
                    for actor in &snapshot.entities[..2] {
                        let y = actor.transform.position[1];
                        if tick == 23 {
                            assert!(y > 1.95, "{kind:?}: failed to clear platform, y={y}");
                        } else {
                            assert!((y - 1.8).abs() < 0.03, "{kind:?}: failed to land, y={y}");
                        }
                    }
                }
            }
            assert_eq!(landed, [true; 2], "{kind:?}");
            assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
        }
    }

    #[test]
    fn fast_upward_sweep_only_passes_through_the_one_way_surface() {
        for one_way in [false, true] {
            let mut world = PhysicsWorld::default();
            world.gravity = Vector::ZERO;
            world.integration_parameters.dt = 1. / 60.;
            let (body, _) = world.insert(
                RigidBodyBuilder::dynamic()
                    .translation(Vector::new(0., -1.))
                    .linvel(Vector::new(0., 120.))
                    .ccd_enabled(true),
                ColliderBuilder::ball(0.1),
            );
            world.insert_collider(
                ColliderBuilder::cuboid(2., 0.05).active_hooks(hooks(one_way)),
                None,
            );
            step(&mut world);
            let y = world.bodies[body].translation().y;
            if one_way {
                assert!((y - 1.).abs() < 0.001, "upward sweep stopped at {y}");
            } else {
                assert!(y < 0., "solid platform missed a fast body, y={y}");
            }
        }
    }
}
