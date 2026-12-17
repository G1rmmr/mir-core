use super::*;
use crate::{
    Entity, PlayerController2D, Project,
    runtime::{Input, checkpoint::state_hash},
};

const DT: f32 = 1. / 60.;

fn world() -> Project {
    let mut project = Project::new("S4 dynamics".into(), "empty").unwrap();
    project.settings.two_dimensional = true;
    project.settings.physics.version = PhysicsVersion::V2;
    project
}

fn block(name: &str, x: f32) -> Entity {
    let mut e = Entity::sprite(name, [x, 0., 0.], [1.; 3], [1.; 4]);
    e.body = Some(Body::default());
    e
}

fn velocity(runtime: &Runtime, id: uuid::Uuid) -> [f32; 2] {
    *runtime
        .velocities
        .get(runtime.entity_handle(id).unwrap())
        .unwrap()
}

fn close(actual: [f32; 2], expected: [f32; 2]) {
    for (x, y) in actual.into_iter().zip(expected) {
        assert!((x - y).abs() < 0.0002, "{actual:?} vs {expected:?}");
    }
}

#[test]
fn one_step_force_scales_with_dt_impulse_does_not_and_neither_survives_rewind() {
    let mut project = world();
    project.settings.physics.gravity = [0.; 2];
    let mut ball = block("Ball", 0.);
    let id = ball.id;
    ball.body.as_mut().unwrap().mass = Some(2.);
    project.scene.entities.push(ball);
    for dt in [DT, DT / 2.] {
        let mut runtime = Runtime::new(&project).unwrap();
        let initial = state_hash(&runtime).unwrap();
        assert!(!runtime.apply_force(id, [0., f32::NAN]));
        assert!(!runtime.apply_impulse(id, [-1_000_001., 0.]));
        assert!(!runtime.apply_force(uuid::Uuid::nil(), [1., 2.]));
        assert_eq!(initial, state_hash(&runtime).unwrap());
        assert!(runtime.apply_force(id, [90., 0.]));
        assert!(runtime.apply_force(id, [30., 0.]));
        assert!(runtime.apply_impulse(id, [0., 6.]));
        assert_ne!(initial, state_hash(&runtime).unwrap());
        runtime.step(0., Input::default());
        close(velocity(&runtime, id), [0., 0.]);
        for _ in 0..3 {
            runtime.step(dt, Input::default());
            close(velocity(&runtime, id), [60. * dt, 3.]);
        }
        assert!(runtime.entity_position_2d(id).unwrap()[1] > 0.);
        assert!(runtime.apply_impulse(id, [10., 0.]));
        runtime.rewind();
        assert_eq!(initial, state_hash(&runtime).unwrap());
        runtime.step(dt, Input::default());
        close(velocity(&runtime, id), [0., 0.]);
    }
}

#[test]
fn checkpoint_replays_host_loads_before_and_after_consumption() {
    use crate::runtime::checkpoint::{Action, Trace, encode, game_id, restore};
    let mut project = world();
    project.settings.physics.gravity = [0.; 2];
    let mut prop = block("Load", 0.);
    prop.body.as_mut().unwrap().mass = Some(2.);
    let id = prop.id;
    project.scene.entities.push(prop);
    let mut runtime = Runtime::new(&project).unwrap();
    let game = game_id(&project).unwrap();
    let mut trace = Trace::default();
    assert!(trace.record(Action::ApplyForce(id, [f32::NAN, 0.])).is_err());
    assert!(runtime.apply_force(id, [120., 0.]));
    trace.record(Action::ApplyForce(id, [120., 0.])).unwrap();
    assert!(runtime.apply_impulse(id, [0., 6.]));
    trace.record(Action::ApplyImpulse(id, [0., 6.])).unwrap();
    for generation in 1..=2 {
        let bytes = encode(&game, generation, &trace, &runtime).unwrap();
        let (saved_generation, _, mut restored) = restore(&project, &game, &bytes).unwrap();
        assert_eq!(saved_generation, generation);
        assert_eq!(state_hash(&restored).unwrap(), state_hash(&runtime).unwrap());
        restored.step(DT, Input::default());
        runtime.step(DT, Input::default());
        trace.record(Action::Tick(Input::default())).unwrap();
        close(velocity(&restored, id), [1., 3.]);
        assert_eq!(state_hash(&restored).unwrap(), state_hash(&runtime).unwrap());
    }
    trace.record(Action::ApplyImpulse(uuid::Uuid::new_v4(), [1., 0.])).unwrap();
    assert!(trace.preview_at(&project, 2).is_err());
}

#[test]
fn pending_impulse_adds_to_the_games_velocity_and_limits_only_the_net_input() {
    let mut project = world();
    project.settings.physics.gravity = [0.; 2];
    let mut prop = block("Load", 0.);
    prop.body.as_mut().unwrap().mass = Some(10000.);
    let id = prop.id;
    project.scene.entities.push(prop);
    let mut platform = block("Platform", 20.);
    let platform_id = platform.id;
    platform.body.as_mut().unwrap().kind = BodyKind::Kinematic;
    project.scene.entities.push(platform);
    let mut runtime = Runtime::new(&project).unwrap();
    let handle = runtime.entity_handle(id).unwrap();
    let kinematic = runtime.entity_handle(platform_id).unwrap();
    let still = state_hash(&runtime).unwrap();
    *runtime.velocities.get_mut(kinematic).unwrap() = [3., 0.];
    assert_ne!(still, state_hash(&runtime).unwrap());
    for impulse in [[1e6, -1e6], [1e6, -1e6], [-1e6, 0.]] {
        assert!(runtime.apply_impulse(id, impulse));
    }
    let before = state_hash(&runtime).unwrap();
    *runtime.velocities.get_mut(handle).unwrap() = [2., 3.];
    assert_ne!(before, state_hash(&runtime).unwrap());
    runtime.step(DT, Input::default());
    close(velocity(&runtime, id), [102., -97.]);
    close(runtime.entity_position_2d(platform_id).unwrap(), [20.05, 0.]);
}

#[test]
fn mass_is_distributed_by_part_area_and_rotation_lock_changes_the_solver_response() {
    let mut project = world();
    project.settings.physics.gravity = [0.; 2];
    let mut prop = block("Compound", 0.);
    let id = prop.id;
    let rect = |x: f32, width: f32| ColliderShape::Box {
        size: [width, 1.],
        offset: [x, 0.],
        angle: 0.,
    };
    prop.collider = Some(Collider2D {
        shapes: vec![rect(-1., 2.), rect(1.5, 1.)],
        density: 4.,
        ..Default::default()
    });
    project.scene.entities.push(prop);
    for (specified, expected, locked) in [
        (None, 12., false),
        (Some(6.), 6., false),
        (Some(6.), 6., true),
    ] {
        let body = project.scene.entities[0].body.as_mut().unwrap();
        body.mass = specified;
        body.lock_rotation = locked;
        let mut runtime = Runtime::new(&project).unwrap();
        let physics = runtime.physics_v2.as_deref_mut().unwrap();
        let Kind::Dynamic(handle) = physics.rows[0].kind else {
            panic!("dynamic")
        };
        let world = physics.world.as_deref_mut().unwrap();
        let rb = &mut world.bodies[handle];
        assert!((rb.mass() - expected).abs() < 1e-4);
        let [left, right] = rb.colliders() else {
            panic!("two body parts")
        };
        let ratio = world.colliders[*left].mass() / world.colliders[*right].mass();
        assert!((ratio - 2.).abs() < 1e-5);
        rb.apply_torque_impulse(3., true);
        assert!(runtime.apply_impulse(id, [12., 0.]));
        runtime.step(DT, Input::default());
        close(velocity(&runtime, id), [12. / expected, 0.]);
        let rotation = runtime.snapshot().entities[0].transform.rotation;
        if locked {
            assert_eq!(rotation, [0., 0., 0., 1.]);
        } else {
            assert!(rotation[2].abs() > 0.0001, "{rotation:?}");
        }
    }
}

#[test]
fn project_gravity_actuates_props_and_players_but_force_commands_only_reach_dynamic_props() {
    let mut project = world();
    project.settings.physics.gravity = [6., 3.];
    let mut prop = block("Half", 0.);
    prop.body.as_mut().unwrap().gravity = 4.9;
    let mut player = block("Controlled", 10.);
    player.player_controller = Some(PlayerController2D::default());
    let mut wall = block("Static", 20.);
    wall.body.as_mut().unwrap().kind = BodyKind::Static;
    let mut platform = block("Lift", 30.);
    platform.body.as_mut().unwrap().kind = BodyKind::Kinematic;
    let ids = [prop.id, player.id, wall.id, platform.id];
    project
        .scene
        .entities
        .extend([prop, player, wall, platform]);
    let mut runtime = Runtime::new(&project).unwrap();
    for &id in &ids[1..] {
        assert!(!runtime.apply_impulse(id, [10., 20.]));
        assert!(!runtime.apply_force(id, [10., 20.]));
    }
    for _ in 0..10 {
        runtime.step(DT, Input::default());
    }
    close(velocity(&runtime, ids[0]), [0.5, 0.25]);
    close(velocity(&runtime, ids[1]), [1., 0.5]);
    close(runtime.entity_position_2d(ids[2]).unwrap(), [20., 0.]);
    close(runtime.entity_position_2d(ids[3]).unwrap(), [30., 0.]);
    let legacy = Project::new("Legacy".into(), "platformer-2d").unwrap();
    let mut runtime = Runtime::new(&legacy).unwrap();
    assert!(!runtime.apply_force(legacy.scene.entities[0].id, [1., 0.]));
}

#[test]
fn friction_override_controls_sliding_independently_from_bounce() {
    for controlled in [false, true] {
        for combine in [CombineRule::Min, CombineRule::Max] {
            let mut project = world();
            let mut ground = block("Floor", 0.);
            ground.transform.position[1] = -0.5;
            ground.visual.as_mut().unwrap().size[0] = 20.;
            ground.body = Some(Body {
                kind: BodyKind::Static,
                friction: 1.,
                friction_combine: combine,
                ..Default::default()
            });
            let mut slider = block("Slider", 0.);
            let id = slider.id;
            slider.transform.position[1] = 1.;
            slider.body = Some(Body {
                initial_velocity: [2., -4.],
                gravity: 0.,
                friction: 1.,
                friction_combine: CombineRule::Min,
                lock_rotation: !controlled,
                ..Default::default()
            });
            slider.collider = Some(Collider2D { friction: Some(0.), ..Collider2D::boxed([1.,1.]) });
            if controlled {
                slider.player_controller = Some(PlayerController2D::default());
            }
            project.scene.entities.extend([ground, slider]);
            let mut rt = Runtime::new(&project).unwrap();
            for _ in 0..18 { rt.step(DT, Input::default()); }
            let [vx, vy] = velocity(&rt, id);
            let expected = if combine == CombineRule::Min { 2. } else { 0. };
            assert!((vx - expected).abs() < 0.04 && vy.abs() < 0.04,
                "player {controlled}, {combine:?}: ({vx}, {vy})");
        }
    }
}

#[test]
fn material_rules_change_bounce_for_both_character_sweeps_and_dynamic_contacts() {
    use CombineRule::*;
    for controlled in [false, true] {
        for (a, b, expected) in [
            (Average, Average, 0.5),
            (Average, Min, 0.25),
            (Multiply, Min, 0.1875),
            (Max, Multiply, 0.75),
        ] {
            let mut project = world();
            let mut floor = block("Floor", 0.);
            floor.transform.position[1] = -0.5;
            floor.body = Some(Body {
                kind: BodyKind::Static,
                restitution: 0.75,
                restitution_combine: b,
                friction_combine: b,
                ..Default::default()
            });
            let mut player = block("Bouncing", 0.);
            player.transform.position[1] = 1.;
            let id = player.id;
            player.body = Some(Body {
                gravity: 0.,
                restitution: 0.9,
                initial_velocity: [0., -4.],
                restitution_combine: a,
                friction_combine: a,
                ..Default::default()
            });
            player.collider = Some(Collider2D {
                // One contact point isolates the material rule from the iterative
                // solver's distribution of impulses across a box manifold.
                shapes: vec![crate::ColliderShape::Circle { radius: 0.5, offset: [0.; 2] }],
                restitution: Some(0.25),
                ..Collider2D::boxed([1., 1.])
            });
            if controlled {
                player.player_controller = Some(PlayerController2D::default());
            }
            project.scene.entities.extend([player, floor]);
            let mut runtime = Runtime::new(&project).unwrap();
            for _ in 0..18 {
                runtime.step(DT, Input::default());
            }
            let rebound = velocity(&runtime, id)[1];
            assert!(
                (rebound - 4. * expected).abs() < 0.05,
                "player {controlled}, {a:?}/{b:?}: {rebound}"
            );
        }
    }
}
