//! Character casts run before the physics step. Expose kinematic targets for those
//! casts only, keeping both Rapier's starting pose and its velocity calculation intact.
//! The start and target also cover movement by script, including a sudden stop.
use super::*;
use crate::{Scene, runtime::gameplay::Gameplay};
use rapier2d::parry::{
    bounding_volume::BoundingVolume,
    query::{ShapeCastOptions, cast_shapes, contact},
};

pub(super) fn prepare(physics: &mut PhysicsV2) {
    place_platforms(physics, true);
}

pub(super) fn restore(physics: &mut PhysicsV2) {
    place_platforms(physics, false);
}

fn place_platforms(physics: &mut PhysicsV2, at_target: bool) {
    if physics.characters.is_empty() {
        return;
    }
    let world = physics
        .world
        .as_deref_mut()
        .expect("physics v2 world is available");
    for &index in &physics.kinematics {
        let row = &physics.rows[index];
        let (Kind::Kinematic(handle), true) = (row.kind, row.active) else {
            continue;
        };
        let body = &world.bodies[handle];
        let pose = if at_target {
            body.next_position()
        } else {
            body.position()
        };
        for part in &physics.parts[row.parts()] {
            let collider = &world.colliders[part.collider];
            if !collider.is_enabled() || collider.is_sensor() {
                continue;
            }
            let target = pose * collider.position_wrt_parent().unwrap();
            if *collider.position() == target {
                continue;
            }
            let collider = &mut world.colliders[part.collider];
            collider.set_position(target);
            if at_target {
                // Keep a single broad-phase update per part. Cover its start too so
                // restoring the pose does not need another pending BVH update.
                let params = &world.integration_parameters;
                let start = body.position() * collider.position_wrt_parent().unwrap();
                let bounds = collider
                    .compute_broad_phase_aabb(params, &world.bodies)
                    .merged(
                        &collider
                            .shape()
                            .compute_aabb(&start)
                            .loosened(params.prediction_distance() / 2.),
                    );
                world.broad_phase.set_aabb(params, part.collider, bounds);
            }
        }
    }
}

/// Carry a supported character by the motion of the point underfoot. A platform
/// meeting the character from the side or below transfers only the approaching
/// normal component, and only for the fraction of the tick following impact.
/// Rapier still sweeps the combined move against walls, ceilings and other bodies.
/// The second result tells the controller not to accumulate falling speed while
/// supported, even if descending faster than gravity would move it in this tick.
#[allow(clippy::too_many_arguments)]
pub(super) fn transport<'a>(
    world: &PhysicsWorld,
    rows: impl Iterator<Item = &'a Row>,
    parts: &[Part],
    shape: &dyn Shape,
    pose: Pose,
    desired: Vector,
    groups: InteractionGroups,
    max_slope: f32,
) -> (Vector, bool) {
    let min_up = max_slope.cos().max(1e-4);
    let start = shape.compute_aabb(&pose).loosened(RESTING_GAP);
    let mut motion = desired;
    let mut riding = false;
    for row in rows {
        let (Kind::Kinematic(handle), true) = (row.kind, row.active) else {
            continue;
        };
        let body = &world.bodies[handle];
        if body.next_position() == body.position() {
            continue;
        }
        for part in &parts[row.parts()] {
            let collider = &world.colliders[part.collider];
            if !collider.is_enabled()
                || collider.is_sensor()
                || !groups.test(collider.collision_groups())
            {
                continue;
            }
            let from = body.position() * collider.position_wrt_parent().unwrap();
            let to = *collider.position();
            let surface = collider.shape();
            let bounds = surface.compute_aabb(&from);
            let delta = to.translation - from.translation;
            let end = start.translated(motion);
            if !bounds
                .merged(&collider.compute_aabb())
                .intersects(&start.merged(&end))
                || !one_way::blocks_moving(collider, &from, shape, &pose, desired.y)
            {
                continue;
            }

            // Never sum rides across seams, or hold a jumping character to the floor.
            if !riding
                && desired.y <= 0.
                && bounds.intersects(&start)
                && let Ok(Some(support)) = contact(&from, surface, &pose, shape, RESTING_GAP)
                && support.normal1.y >= min_up
            {
                let local = from.inverse_transform_point(support.point1);
                let carry = to * local - support.point1;
                motion += carry;
                // Keep the controller gap even when a rising platform has already
                // entered the start pose and Rapier's cast is travelling out of it.
                motion.y = motion.y.max(carry.y);
                riding = true;
                continue;
            }

            let options = ShapeCastOptions {
                target_distance: CHARACTER_OFFSET,
                max_time_of_impact: 1.,
                stop_at_penetration: false,
                compute_impact_geometry_on_penetration: true,
            };
            let Ok(Some(hit)) = cast_shapes(&from, delta, surface, &pose, motion, shape, options)
            else {
                continue;
            };
            let normal = from.rotation * hit.normal1;
            let approach = (delta - motion).dot(normal);
            if delta.dot(normal) > 0. && approach > 0. {
                motion += normal * (approach * (1. - hit.time_of_impact));
            }
        }
    }
    (motion, riding)
}

/// Rapier normally solves pairs with a dynamic body. Publish the two missing
/// solid pair kinds at their final poses through the same enter/exit history.
/// A whole row pair consumes at most one event slot even with multiple parts.
pub(super) fn report_contacts(physics: &PhysicsV2, scene: &Scene, gameplay: &mut Gameplay) {
    let world = physics.world();
    let queries = world.broad_phase.as_query_pipeline(
        world.narrow_phase.query_dispatcher(),
        &world.bodies,
        &world.colliders,
        QueryFilter::new().exclude_sensors(),
    );
    let reports = |slot: usize, gameplay: &Gameplay| {
        let entity = &scene.entities[slot];
        entity.gameplay.report_contacts
            || gameplay.script_contact(entity.id)
            || gameplay.script_contact_row(slot)
    };
    for &i in &physics.kinematics {
        let first = &physics.rows[i];
        if !first.active || !matches!(first.kind, Kind::Kinematic(_)) {
            continue;
        }
        let a = first.entity.slot();
        let report_first = reports(a, gameplay);
        let parts = &physics.parts[first.parts()];
        let Some(bounds) = parts
            .iter()
            .map(|part| &world.colliders[part.collider])
            .filter(|part| part.is_enabled() && !part.is_sensor())
            .map(Collider::compute_aabb)
            .reduce(|bounds, next| bounds.merged(&next))
        else {
            continue;
        };
        for (handle, rhs) in queries.intersect_aabb_conservative(bounds) {
            let Some(b) = data_slot(rhs.user_data) else {
                continue;
            };
            let j = physics.by_slot[b] as usize;
            let Some(second) = physics.rows.get(j) else {
                continue;
            };
            if !second.active
                || !(matches!(second.kind, Kind::Fixed)
                    || (i < j && matches!(second.kind, Kind::Kinematic(_))))
                || (!report_first && !reports(b, gameplay))
            {
                continue;
            }
            let touches = |rhs: &Collider| {
                if !rhs.is_enabled() || rhs.is_sensor() {
                    return None;
                }
                let other = rhs.compute_aabb();
                parts.iter().find_map(|left| {
                    let lhs = &world.colliders[left.collider];
                    if !lhs.is_enabled()
                        || lhs.is_sensor()
                        || !lhs.collision_groups().test(rhs.collision_groups())
                        || !other.intersects(&lhs.compute_aabb())
                    {
                        return None;
                    }
                    contact(lhs.position(), lhs.shape(), rhs.position(), rhs.shape(), 0.)
                        .ok().flatten()
                })
            };
            // Deduplicate by the other row's first touching part, independently
            // of BVH traversal order. No scratch set or scene-wide pair scan.
            if let Some(hit) = touches(rhs)
                && !physics.parts[second.parts()]
                    .iter()
                    .take_while(|part| part.collider != handle)
                    .any(|part| touches(&world.colliders[part.collider]).is_some())
            {
                gameplay.record_surface(scene.entities[a].id, scene.entities[b].id, ContactInfo {
                    point: ((hit.point1 + hit.point2) * 0.5).to_array(),
                    normal: hit.normal1.to_array(),
                    impulse: 0.,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        Body, BodyKind, Entity, PhysicsVersion, Platformer, PlayerController2D, Project,
        runtime::{Input, Runtime, events::Event},
    };

    const TICK: f32 = 1. / 60.;

    fn room(velocity: [f32; 2]) -> Project {
        let mut project = Project::new("Moving platforms".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        project.settings.physics.version = PhysicsVersion::V2;
        let mut platform = Entity::sprite("Lift", [0., -0.5, 0.], [4., 1., 1.], [1.; 4]);
        platform.body = Some(Body {
            kind: BodyKind::Kinematic,
            initial_velocity: velocity,
            ..Default::default()
        });
        platform.gameplay.report_contacts = true;
        let mut player = Entity::sprite("Rider", [0., 0.51, 0.], [1.; 3], [1.; 4]);
        player.body = Some(Body {
            gravity: 20.,
            ..Default::default()
        });
        player.player_controller = Some(PlayerController2D {
            pad_slot: None,
            speed: 4.,
            platformer: Some(Platformer::new(0.51)),
            tuning: Default::default(),
        });
        project.scene.entities.extend([platform, player]);
        project
    }

    fn collisions(runtime: &Runtime) -> Vec<bool> {
        runtime
            .events
            .current()
            .iter()
            .filter_map(|event| match event {
                Event::Collision { entered, .. } => Some(*entered),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn rides_on_first_tick_tracks_reversals_and_leaves_on_jump() {
        let project = room([3., 2.]);
        let mut runtime = Runtime::new(&project).unwrap();
        let lift = runtime.entity_handle(project.scene.entities[0].id).unwrap();
        let rider = runtime.entity_handle(project.scene.entities[1].id).unwrap();
        let mut expected = [0., 0.51];
        for tick in 0..32 {
            let velocity = match tick {
                0..=9 => [3., 2.],
                10..=19 => [-2., -3.],
                20..=24 => [0., 0.],
                _ => [3., 0.],
            };
            *runtime.velocities.get_mut(lift).unwrap() = velocity;
            runtime.step(TICK, Input::default());
            let actual = runtime.snapshot().entities[1].transform.position;
            let vertical_speed = runtime.velocities.get(rider).unwrap()[1];
            assert!(
                vertical_speed.abs() < 1e-4,
                "tick {tick}: stored fall speed {vertical_speed}"
            );
            for axis in 0..2 {
                expected[axis] += velocity[axis] * TICK;
                assert!(
                    (actual[axis] - expected[axis]).abs() < 0.002,
                    "tick {tick}: rider at {actual:?}, expected {expected:?}"
                );
            }
            assert_eq!(
                collisions(&runtime),
                if tick == 0 { &[true][..] } else { &[] },
                "tick {tick}"
            );
        }

        runtime.step(
            TICK,
            Input {
                jump: true,
                ..Default::default()
            },
        );
        let [x, y, _] = runtime.snapshot().entities[1].transform.position;
        assert!(
            (x - expected[0]).abs() < 0.002 && y > expected[1] + 0.05,
            "jump to {x}, {y}"
        );
        assert_eq!(collisions(&runtime), [false]);
    }

    #[test]
    fn rising_lift_cannot_carry_the_rider_through_a_ceiling() {
        let mut project = room([0., 6.]);
        let mut ceiling = Entity::sprite("Ceiling", [0., 1.58, 0.], [4., 1., 1.], [1.; 4]);
        ceiling.body = Some(Body {
            kind: BodyKind::Static,
            ..Default::default()
        });
        project.scene.entities.push(ceiling);
        let mut runtime = Runtime::new(&project).unwrap();
        runtime.step(TICK, Input::default());
        let snapshot = runtime.snapshot();
        // The lift was driven 0.1 up, but the 0.01 offset at each end leaves
        // only 0.06 for the rider. Check both bounds so a missed ride also fails.
        let y = snapshot.entities[1].transform.position[1];
        assert!((snapshot.entities[0].transform.position[1] + 0.4).abs() < 1e-4);
        assert!((y - 0.57).abs() < 0.002, "head stopped at {}", y + 0.5);
    }

    #[test]
    fn a_pusher_closes_the_gap_without_dragging_or_bypassing_masks() {
        for masked in [false, true] {
            let mut project = room([6., 0.]);
            let player = &mut project.scene.entities[1];
            player.transform.position = [2.75, -0.5, 0.];
            player.body.as_mut().unwrap().gravity = 0.;
            player.player_controller.as_mut().unwrap().platformer = None;
            if masked {
                player.gameplay.collision_mask = 0;
            }
            let mut runtime = Runtime::new(&project).unwrap();
            let lift = runtime.entity_handle(project.scene.entities[0].id).unwrap();
            for tick in 1..=8 {
                runtime.step(TICK, Input::default());
                let [x, y, _] = runtime.snapshot().entities[1].transform.position;
                let expected = if masked {
                    2.75
                } else {
                    (2.51 + tick as f32 * 0.1).max(2.75)
                };
                assert!(
                    (x - expected).abs() < 0.002 && (y + 0.5).abs() < 0.002,
                    "tick {tick}: pushed to {x}, {y}, expected x={expected}"
                );
            }
            *runtime.velocities.get_mut(lift).unwrap() = [-6., 0.];
            runtime.step(TICK, Input::default());
            let x = runtime.snapshot().entities[1].transform.position[0];
            assert!(
                (x - if masked { 2.75 } else { 3.31 }).abs() < 0.002,
                "released at {x}"
            );
        }
    }

    #[test]
    fn kinematic_contact_edges_follow_final_solid_poses() {
        for kind in [BodyKind::Static, BodyKind::Kinematic] {
            let mut project = room([6., 0.]);
            let mut obstacle = Entity::sprite("Stop", [2.65, -0.5, 0.], [1.; 3], [1.; 4]);
            obstacle.body = Some(Body {
                kind: kind.clone(),
                ..Default::default()
            });
            project.scene.entities[1] = obstacle;
            // These overlap the lift from tick zero. Neither may add an event.
            for sensor in [false, true] {
                let mut ignored = Entity::sprite("Ignored", [0., -0.5, 0.], [1.; 3], [1.; 4]);
                ignored.body = Some(Body {
                    kind: kind.clone(),
                    ..Default::default()
                });
                if sensor {
                    ignored.collider = Some(crate::collider::Collider2D {
                        sensor: true,
                        ..crate::collider::Collider2D::boxed([1., 1.])
                    });
                } else {
                    ignored.gameplay.collision_mask = 0;
                }
                project.scene.entities.push(ignored);
            }
            let mut runtime = Runtime::new(&project).unwrap();
            let lift = runtime.entity_handle(project.scene.entities[0].id).unwrap();
            for (tick, expected) in [None, Some(true), None, None, Some(false)]
                .into_iter()
                .enumerate()
            {
                if tick == 3 {
                    *runtime.velocities.get_mut(lift).unwrap() = [-6., 0.];
                }
                runtime.step(TICK, Input::default());
                assert_eq!(
                    collisions(&runtime),
                    expected.as_slice(),
                    "{kind:?}, tick {tick}"
                );
                for event in runtime.events.current() {
                    if let Event::Collision { entities, entered, contact } = event {
                        assert_eq!(contact.is_some(), *entered);
                        if let Some(hit) = contact {
                            let sign = if entities[0] == project.scene.entities[0].id { 1. } else { -1. };
                            assert!(sign * hit.normal[0] > 0.999, "{kind:?}, {hit:?}");
                            // After two steps, the right edge of the lift is 2.20
                            // and the left edge of the obstacle is 2.15.
                            assert!((hit.point[0] - 2.175).abs() < 0.002, "{kind:?}, {hit:?}");
                            assert_eq!(hit.impulse, 0.);
                        }
                    }
                }
            }
        }
    }
}
