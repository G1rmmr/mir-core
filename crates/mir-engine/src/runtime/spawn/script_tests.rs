//! Scripts on spawned prefab instances: lifecycle, order, reset on reuse and hashing.
use super::tests::shooter;
use super::*;
use crate::gameplay::Variable;

const STARTS: u128 = 0xa1;
const STOPS: u128 = 0xa2;
const DIRTY: u128 = 0xa3;
const EVENTS: u128 = 0xa4;
const COLLISIONS: u128 = 0xa5;
const DRAW: u128 = 0xa6;
const BULLET: &str = "scripts/bullet.rs";

fn bump(variable: u128) -> String {
    format!("(call $add (i64.const {variable}) (i64.const 0) (f64.const 1))")
}

/// A bullet script that counts its callbacks in game variables. `on_start` adds to `DIRTY`
/// when state slot 0, the exported global `g` or memory at 1024 is not fresh, then sets all
/// three and stores its first random draw in `DRAW`. `on_fixed_update` counts ticks in slot
/// 1 and despawns its own instance after `life` ticks (0: never).
fn bullet(life: u32, imports: &str, update: &str, stop: &str) -> String {
    format!(
        r#"(module
        (import "mir_v1" "game_add_variable" (func $add (param i64 i64 f64)))
        (import "mir_v1" "game_set_variable" (func $put (param i64 i64 f64)))
        (import "mir_v1" "state" (func $get (param i32) (result f64)))
        (import "mir_v1" "set_state" (func $set (param i32 f64)))
        (import "mir_v2" "random_u32" (func $random (result i32)))
        (import "mir_v2" "despawn" (func $despawn (param i64 i64) (result i32)))
        {imports}
        (memory (export "memory") 1)
        (data (i32.const 0) "Ping")
        (global $g (export "g") (mut i32) (i32.const 0))
        (func (export "mir_start") (param f32 f32 f32 i32 i32)
            (if (i32.or (i32.or (f64.ne (call $get (i32.const 0)) (f64.const 0)) (global.get $g))
                    (i32.load (i32.const 1024)))
                (then {dirty}))
            (call $set (i32.const 0) (f64.const 1))
            (global.set $g (i32.const 1))
            (i32.store (i32.const 1024) (i32.const 1))
            {starts}
            (call $put (i64.const {DRAW}) (i64.const 0)
                (f64.convert_i32_u (i32.and (call $random) (i32.const 65535)))))
        (func (export "mir_fixed_update") (param f32 f32 f32 i32)
            (call $set (i32.const 1) (f64.add (call $get (i32.const 1)) (f64.const 1)))
            (if (f64.eq (call $get (i32.const 1)) (f64.const {life}))
                (then (drop (call $despawn (i64.const 0) (i64.const 0)))))
            {update})
        (func (export "mir_stop") (param f32 f32 f32 i32 i32) {stops} {stop})
        (func (export "mir_event") (param f32 f32 f32 i32 i32) {events})
        (func (export "mir_collision") (param f32 f32 f32 i32 i32) {collisions}))"#,
        dirty = bump(DIRTY),
        starts = bump(STARTS),
        stops = bump(STOPS),
        events = bump(EVENTS),
        collisions = bump(COLLISIONS),
    )
}

/// The shooter project (pressing jump spawns a two-node bullet; two slots) with `module` on
/// the bullet's root and the counting game variables.
fn scripted_shooter(module: &str) -> (Project, Uuid) {
    let (mut project, prefab, _) = shooter();
    for (id, name) in [
        (STARTS, "starts"),
        (STOPS, "stops"),
        (DIRTY, "dirty"),
        (EVENTS, "events"),
        (COLLISIONS, "collisions"),
        (DRAW, "draw"),
    ] {
        project.settings.game_variables.insert(
            Uuid::from_u128(id),
            Variable {
                name: name.into(),
                initial: 0.,
            },
        );
    }
    project.events.insert(
        "Ping".into(),
        serde_json::from_value(serde_json::json!({"fields": {}})).unwrap(),
    );
    project.prefabs.get_mut(&prefab).unwrap().entities[0].script = Some(BULLET.into());
    super::super::tests::install_module(&mut project, BULLET, module);
    project.validate().unwrap();
    assert!(
        validate_scripts(&project).is_empty(),
        "{:?}",
        validate_scripts(&project)
    );
    (project, prefab)
}

fn variable(runtime: &Runtime, id: u128) -> f64 {
    runtime
        .game_variable(Uuid::from_u128(id))
        .unwrap_or(f64::NAN)
}

fn tick(runtime: &mut Runtime) {
    runtime.step(1. / 60., Input::default());
}

fn spawn(runtime: &mut Runtime, prefab: Uuid) -> Uuid {
    runtime
        .request_spawn(prefab, [0., 0.], 0., Some([0.; 2]))
        .expect("a free slot")
}

fn has_event(runtime: &Runtime, matches: impl Fn(&Event) -> bool) -> bool {
    runtime.events.current().iter().any(matches)
}

/// A script plays a one-shot at activation. The child loops until despawn.
pub(crate) fn audible_shooter() -> Project {
    let (mut project, prefab) = scripted_shooter(&bullet(
        10,
        r#"(import "mir_v2" "play_sound" (func $play (param i64 i64 f32) (result i32)))"#,
        r#"(if (f64.eq (call $get (i32.const 1)) (f64.const 1))
            (then (drop (call $play (i64.const 0) (i64.const 0) (f32.const 0.5)))))"#,
        "",
    ));
    for (node, entity) in project.prefabs.get_mut(&prefab).unwrap().entities.iter_mut().enumerate() {
        entity.sound = Some(crate::Sound2D {
            source: Some("assets/deck-step.wav".into()),
            autoplay: node == 1,
            volume: 1.,
            clip: crate::SoundClip { looping: node == 1, ..Default::default() },
            ..Default::default()
        });
    }
    project
}

#[test]
fn spawned_scripts_start_in_the_activation_tick_and_stop_on_despawn() {
    let project = audible_shooter();
    let mut runtime = Runtime::new(&project).unwrap();
    super::tests::press(&mut runtime, true);
    assert_eq!(variable(&runtime, STARTS), 0.);
    assert!(runtime.listener_mix().cues.is_empty());
    // Activated at this tick's boundary; on_start runs in its script stage.
    super::tests::press(&mut runtime, false);
    assert_eq!(variable(&runtime, STARTS), 1.);
    let root = runtime.active_scene().entities[project.scene.entities.len()].id;
    assert!(!root.is_nil());
    assert_eq!(runtime.listener_mix().cues.len(), 1);
    assert_eq!(runtime.listener_mix().cues[0].sound, root);
    assert_eq!(runtime.listener_mix().cues[0].gain, 0.5);
    assert!(runtime.sound_distance(root) > 2.);
    for _ in 0..9 {
        tick(&mut runtime);
        assert!(runtime.listener_mix().cues.is_empty());
    }
    // The tenth update requested the despawn; on_stop runs at the next boundary.
    assert_eq!(variable(&runtime, STOPS), 0.);
    tick(&mut runtime);
    assert!(has_event(&runtime, |e| matches!(
        e,
        Event::Despawned { .. }
    )));
    assert_eq!(variable(&runtime, STOPS), 1.);
    assert_eq!(runtime.sound_distance(root), 0.);
    assert_eq!(variable(&runtime, DIRTY), 0.);
    assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
    // A reservation despawned before it entered the world never starts or stops.
    let early = runtime
        .request_spawn(
            project.prefabs.keys().copied().next().unwrap(),
            [0.; 2],
            0.,
            None,
        )
        .unwrap();
    assert!(runtime.spawner.as_mut().unwrap().request_despawn(early));
    tick(&mut runtime);
    tick(&mut runtime);
    assert_eq!(
        (variable(&runtime, STARTS), variable(&runtime, STOPS)),
        (1., 1.)
    );
}

#[test]
fn spawned_scripts_run_after_authored_scripts_in_row_order() {
    let mut project = Project::new("Order".into(), "empty").unwrap();
    project.settings.two_dimensional = true;
    let log = Entity::empty("Log", [0.; 3]);
    let log_id = log.id;
    project.scene.entities.push(log);
    let (lo, hi) = {
        let id = log_id.as_u128();
        (id as u64 as i64, (id >> 64) as u64 as i64)
    };
    // Each callback sets log.x = log.x * 10 + k.
    let module = |exports: &[(&str, u32)]| {
        let funcs: String = exports
            .iter()
            .map(|&(name, k)| {
                let event = if name == "mir_fixed_update" {
                    ""
                } else {
                    "(param i32)"
                };
                format!(
                    r#"(func (export "{name}") (param f32 f32 f32 i32) {event}
                    (call $set (i64.const {lo}) (i64.const {hi})
                        (f32.add (f32.mul (call $pos (i64.const {lo}) (i64.const {hi}) (i32.const 0)) (f32.const 10)) (f32.const {k}))
                        (f32.const 0) (f32.const 0)))"#
                )
            })
            .collect();
        format!(
            r#"(module
            (import "mir_v2" "position" (func $pos (param i64 i64 i32) (result f32)))
            (import "mir_v2" "set_position" (func $set (param i64 i64 f32 f32 f32)))
            {funcs})"#
        )
    };
    for (name, path, k) in [("One", "scripts/one.rs", 1), ("Two", "scripts/two.rs", 2)] {
        let mut entity = Entity::empty(name, [0.; 3]);
        entity.script = Some(path.into());
        project.scene.entities.push(entity);
        super::super::tests::install_module(
            &mut project,
            path,
            &module(&[("mir_fixed_update", k)]),
        );
    }
    let (first, second) = (Uuid::from_u128(0xa0), Uuid::from_u128(0xb0));
    for (id, name, path, update, start) in [
        (first, "A", "scripts/a.rs", 3, 5),
        (second, "B", "scripts/b.rs", 4, 6),
    ] {
        let mut node = Entity::empty(name, [0.; 3]);
        node.script = Some(path.into());
        project.prefabs.insert(
            id,
            crate::Prefab {
                id,
                name: name.into(),
                max_instances: 1,
                entities: vec![node],
            },
        );
        super::super::tests::install_module(
            &mut project,
            path,
            &module(&[("mir_start", start), ("mir_fixed_update", update)]),
        );
    }
    project.validate().unwrap();
    let mut runtime = Runtime::new(&project).unwrap();
    let logged = |runtime: &Runtime| runtime.entity_position_2d(log_id).unwrap()[0];
    tick(&mut runtime);
    assert_eq!(logged(&runtime), 12.);
    let handle = runtime.resolve(log_id).unwrap();
    runtime.transforms.get_mut(handle).unwrap().position[0] = 0.;
    // Requested B first; rows follow prefab ID order, so A runs first.
    spawn(&mut runtime, second);
    spawn(&mut runtime, first);
    tick(&mut runtime);
    assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
    // on_start of A then B, then updates: authored entities, then A, then B.
    assert_eq!(logged(&runtime), 561234.);
}

#[test]
fn a_reused_row_resets_memory_globals_state_slots_and_random_stream() {
    let (project, prefab) = scripted_shooter(&bullet(0, "", "", ""));
    let mut runtime = Runtime::new(&project).unwrap();
    let draw = |runtime: &Runtime, id: Uuid| {
        let seed = crate::script_vm::splitmix64(
            runtime.script_seed ^ super::super::scripts::fold(id.as_u128()),
        );
        f64::from(crate::script_vm::Rng::new(seed).next() & 0xffff)
    };
    let first = spawn(&mut runtime, prefab);
    tick(&mut runtime);
    assert_eq!(variable(&runtime, DRAW), draw(&runtime, first));
    let row = runtime.resolve(first).unwrap().slot();
    assert!(runtime.spawner.as_mut().unwrap().request_despawn(first));
    tick(&mut runtime);
    let second = spawn(&mut runtime, prefab);
    tick(&mut runtime);
    // The freed slot is reused, under a new ID, by the same reserved script.
    assert_ne!(first, second);
    assert_eq!(runtime.resolve(second).unwrap().slot(), row);
    assert_eq!(variable(&runtime, STARTS), 2.);
    assert_eq!(variable(&runtime, DIRTY), 0.);
    assert_eq!(variable(&runtime, DRAW), draw(&runtime, second));
    assert_ne!(draw(&runtime, first), draw(&runtime, second));
    assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
    // Without the reset the second occupant would see the first one's state.
    let index = runtime.spawn_row_instance(row).unwrap();
    assert_eq!(runtime.instances[index].2.script.state_slots()[1], 1.);
}

#[test]
fn targeted_event_to_a_despawned_id_does_not_reach_the_next_occupant() {
    let (mut project, prefab) = scripted_shooter(&bullet(0, "", "", ""));
    // Emits Ping to the first spawned ID every tick.
    let old = Uuid::from_u128(PREFAB_SPAWN_PREFIX | 1);
    super::super::tests::install_module(
        &mut project,
        "scripts/caller.rs",
        &format!(
            r#"(module
            (import "mir_v1" "user_event_begin" (func $begin (param i32 i32 i64 i64) (result i32)))
            (import "mir_v1" "user_event_send" (func $send (result i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "Ping")
            (func (export "mir_fixed_update") (param f32 f32 f32 i32)
                (drop (call $begin (i32.const 0) (i32.const 4) (i64.const {lo}) (i64.const {hi})))
                (drop (call $send))))"#,
            lo = old.as_u128() as u64 as i64,
            hi = (old.as_u128() >> 64) as u64 as i64,
        ),
    );
    let mut caller = Entity::empty("Caller", [0.; 3]);
    caller.script = Some("scripts/caller.rs".into());
    project.scene.entities.push(caller);
    project.validate().unwrap();
    let mut runtime = Runtime::new(&project).unwrap();
    assert_eq!(spawn(&mut runtime, prefab), old);
    for _ in 0..4 {
        tick(&mut runtime);
    }
    // The live target receives the event the tick after each send.
    assert_eq!(variable(&runtime, EVENTS), 3.);
    assert!(runtime.spawner.as_mut().unwrap().request_despawn(old));
    tick(&mut runtime);
    let next = spawn(&mut runtime, prefab);
    for _ in 0..5 {
        tick(&mut runtime);
    }
    assert_eq!(
        runtime.resolve(next).unwrap().slot(),
        project.scene.entities.len()
    );
    // Sends to the old ID after it left reached nobody.
    assert_eq!(variable(&runtime, EVENTS), 3.);
    assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
}

#[test]
fn dormant_dynamic_row_applies_start_impulse_once_and_forgets_the_previous_occupant() {
    use crate::{Collider2D, ColliderShape, PhysicsVersion, gameplay::Command};

    let (mut project, prefab, _) = shooter();
    project.settings.physics.version = PhysicsVersion::V2;
    let source = project.prefabs.get_mut(&prefab).unwrap();
    source.max_instances = 1;
    let prop = &mut source.entities[0];
    prop.body.as_mut().unwrap().mass = Some(2.);
    // Unequal parts make using only the first collider's mass observably wrong.
    let part = |width, x| ColliderShape::Box {
        size: [width, 1.],
        offset: [x, 0.],
        angle: 0.,
    };
    prop.collider = Some(Collider2D {
        shapes: vec![part(0.25, -0.375), part(0.75, 0.125)],
        ..Default::default()
    });
    prop.script = Some(BULLET.into());
    super::super::tests::install_module(
        &mut project,
        BULLET,
        r#"(module
            (import "mir_v2" "apply_impulse" (func $push (param i64 i64 f32 f32)))
            (func (export "mir_start") (param f32 f32 f32 i32 i32)
                (call $push (i64.const 0) (i64.const 0) (f32.const 6) (f32.const -4)))
            (func (export "mir_fixed_update") (param f32 f32 f32 i32)))"#,
    );
    project.validate().unwrap();
    let mut runtime = Runtime::new(&project).unwrap();
    // Rapier must process the disabled body before its first activation.
    tick(&mut runtime);
    let check_motion = |world: &Runtime, id, tick: f32| {
        assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
        let v = world.velocities.get(world.resolve(id).unwrap()).unwrap();
        let p = world.entity_position_2d(id).unwrap();
        for (axis, speed) in [3., -2.].into_iter().enumerate() {
            assert!((v[axis] - speed).abs() < 1e-5, "velocity {v:?}");
            assert!((p[axis] - speed * tick / 60.).abs() < 1e-5, "position {p:?}");
        }
    };
    let first = spawn(&mut runtime, prefab);
    assert!(!runtime.apply_impulse(first, [77., 0.])); // Still reserved.
    tick(&mut runtime);
    check_motion(&runtime, first, 1.);
    tick(&mut runtime);
    check_motion(&runtime, first, 2.);
    let row = runtime.resolve(first).unwrap().slot();
    // No intervening physics step to flush the queued loads on its own.
    runtime.apply_gameplay_command(Command::SetPaused { paused: true });
    assert!(runtime.apply_impulse(first, [8., 0.]));
    assert!(runtime.apply_force(first, [0., 120.]));
    assert!(runtime.spawner.as_mut().unwrap().request_despawn(first));
    tick(&mut runtime);
    let second = spawn(&mut runtime, prefab);
    tick(&mut runtime);
    assert_ne!(first, second);
    assert_eq!(runtime.resolve(second).unwrap().slot(), row);
    assert!(!runtime.apply_impulse(first, [77., 0.]));
    assert!(!runtime.apply_force(first, [0., 77.]));
    assert_eq!(runtime.entity_position_2d(second), Some([0.; 2]));
    runtime.apply_gameplay_command(Command::SetPaused { paused: false });
    tick(&mut runtime);
    check_motion(&runtime, second, 1.);
}

#[test]
fn spawned_body_reports_collisions_to_its_on_collision() {
    let (mut project, prefab) = scripted_shooter(&bullet(0, "", "", ""));
    let mut wall = Entity::sprite("Wall", [4., 0., 0.], [1., 6., 1.], [1.; 4]);
    wall.body = Some(crate::RigidBody2D {
        kind: crate::BodyKind::Static,
        gravity: 0.,
        initial_velocity: [0.; 2],
        angular_velocity: 0.,
        linear_damping: 0.,
        restitution: 1.,
        friction: 0.,
        ..Default::default()
    });
    project.scene.entities.push(wall);
    project.validate().unwrap();
    let mut runtime = Runtime::new(&project).unwrap();
    runtime
        .request_spawn(prefab, [0., 0.], 0., Some([12., 0.]))
        .unwrap();
    for _ in 0..90 {
        tick(&mut runtime);
    }
    assert!(
        variable(&runtime, COLLISIONS) >= 1.,
        "{}",
        variable(&runtime, COLLISIONS)
    );
    assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
}

#[test]
fn trap_limit_disables_a_spawned_instance_until_its_row_is_reused() {
    let (project, prefab) = scripted_shooter(&bullet(0, "", "unreachable", ""));
    let mut runtime = Runtime::new(&project).unwrap();
    let first = spawn(&mut runtime, prefab);
    for _ in 0..5 {
        tick(&mut runtime);
    }
    let index = runtime
        .spawn_row_instance(runtime.resolve(first).unwrap().slot())
        .unwrap();
    assert!(!runtime.instances[index].2.enabled);
    // Three trap reports and the disabling diagnostic.
    assert_eq!(runtime.diagnostics.len(), 4, "{:?}", runtime.diagnostics);
    // A disabled instance runs no on_stop.
    assert!(runtime.spawner.as_mut().unwrap().request_despawn(first));
    tick(&mut runtime);
    assert_eq!(variable(&runtime, STOPS), 0.);
    spawn(&mut runtime, prefab);
    tick(&mut runtime);
    assert!(runtime.instances[index].2.enabled);
    assert_eq!(variable(&runtime, STARTS), 2.);
    tick(&mut runtime);
    tick(&mut runtime);
    assert!(!runtime.instances[index].2.enabled);
    assert_eq!(runtime.diagnostics.len(), 8, "{:?}", runtime.diagnostics);
}

#[test]
fn despawn_on_stop_applies_commands_and_emits_and_its_spawns_wait_a_tick() {
    let module = bullet(
        0,
        r#"(import "mir_v2" "spawn" (func $spawn (param i64 i64 f32 f32 f32 f32 f32) (result i32)))
        (import "mir_v1" "user_event_begin" (func $begin (param i32 i32 i64 i64) (result i32)))
        (import "mir_v1" "user_event_send" (func $send (result i32)))"#,
        "",
        r#"(drop (call $spawn (i64.const 0xb011e7) (i64.const 0)
                (f32.const 0) (f32.const 0) (f32.const 0) (f32.const 0) (f32.const 0)))
            (drop (call $begin (i32.const 0) (i32.const 4) (i64.const 0) (i64.const 0)))
            (drop (call $send))"#,
    );
    let (project, prefab) = scripted_shooter(&module);
    let mut runtime = Runtime::new(&project).unwrap();
    let first = spawn(&mut runtime, prefab);
    tick(&mut runtime);
    assert!(runtime.spawner.as_mut().unwrap().request_despawn(first));
    tick(&mut runtime);
    assert_eq!(variable(&runtime, STOPS), 1.);
    assert!(has_event(&runtime, |e| matches!(
        e,
        Event::Despawned { .. }
    )));
    // The spawn requested from on_stop enters at the next boundary.
    assert!(!has_event(&runtime, |e| matches!(e, Event::Spawned { .. })));
    tick(&mut runtime);
    assert!(has_event(&runtime, |e| matches!(e, Event::Spawned { .. })));
    assert_eq!(variable(&runtime, STARTS), 2.);
    // The newcomer received the broadcast on_stop sent.
    assert_eq!(variable(&runtime, EVENTS), 1.);
    assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
}

fn spawn_on_stop(slots: u16) -> (Project, Uuid) {
    let module = bullet(
        0,
        r#"(import "mir_v2" "spawn" (func $spawn (param i64 i64 f32 f32 f32 f32 f32) (result i32)))"#,
        "",
        r#"(drop (call $spawn (i64.const 0xb011e7) (i64.const 0)
                (f32.const 0) (f32.const 0) (f32.const 0) (f32.const 0) (f32.const 0)))"#,
    );
    let (mut project, prefab) = scripted_shooter(&module);
    project.prefabs.get_mut(&prefab).unwrap().max_instances = slots;
    (project, prefab)
}

#[test]
fn one_slot_rejects_on_stop_spawn_until_return_and_replays_identically() {
    let (project, prefab) = spawn_on_stop(1);
    let run = || {
        let mut runtime = Runtime::new(&project).unwrap();
        runtime.prepare_deployment().unwrap();
        for cycle in 1..=3 {
            let live = spawn(&mut runtime, prefab);
            tick(&mut runtime);
            assert!(runtime.spawner.as_mut().unwrap().request_despawn(live));
            tick(&mut runtime);
            let pool = runtime.prefab_pressure(prefab).unwrap();
            assert_eq!((pool.active, pool.reserved, pool.returning), (0, 0, 0));
            assert_eq!(pool.rejections, cycle);
            assert_eq!(variable(&runtime, STOPS), cycle as f64);
            assert!(!runtime.spawner.as_mut().unwrap().request_despawn(live));
        }
        assert_eq!(variable(&runtime, DIRTY), 0.);
        checkpoint::state_hash(&runtime).unwrap()
    };
    assert_eq!(run(), run());
}

#[test]
fn on_stop_spawn_does_not_take_a_slot_freed_in_the_same_boundary() {
    let (project, prefab) = spawn_on_stop(3);
    let mut runtime = Runtime::new(&project).unwrap();
    let live = spawn(&mut runtime, prefab);
    tick(&mut runtime);
    // A reservation despawned before it enters, queued ahead of a live instance whose
    // on_stop spawns the same prefab.
    let early = runtime
        .request_spawn(prefab, [9., 0.], 0., Some([0.; 2]))
        .unwrap();
    let spawner = runtime.spawner.as_mut().unwrap();
    assert!(spawner.request_despawn(early));
    assert!(spawner.request_despawn(live));
    tick(&mut runtime);
    // The early reservation's freed slot is not reused, so nothing enters in this boundary.
    assert!(!has_event(&runtime, |e| matches!(e, Event::Spawned { .. })));
    assert_eq!(variable(&runtime, STARTS), 1.);
    tick(&mut runtime);
    assert!(has_event(&runtime, |e| matches!(e, Event::Spawned { .. })));
    assert_eq!(variable(&runtime, STARTS), 2.);
    let roots: Vec<[f32; 3]> = runtime
        .snapshot()
        .entities
        .into_iter()
        .filter(|e| e.id.as_u128() & !SERIAL_MASK == PREFAB_SPAWN_PREFIX && e.parent.is_none())
        .map(|e| e.transform.position)
        .collect();
    // The on_stop spawn enters at its own position, not the despawned request's.
    assert_eq!(roots.len(), 1, "{roots:?}");
    assert!(roots[0][0].abs() < 1e-4, "{roots:?}");
    assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
}

#[test]
fn scene_on_stop_reaches_live_spawned_instances() {
    let (mut project, prefab) = scripted_shooter(&bullet(0, "", "", ""));
    project.flow.start = Some(project.scene.id);
    let mut runtime = Runtime::new(&project).unwrap();
    spawn(&mut runtime, prefab);
    tick(&mut runtime);
    runtime.enter_scene(project.scene.id, None).unwrap();
    // The game variable write of on_stop carries into the new world.
    assert_eq!(variable(&runtime, STOPS), 1.);
    assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
}

#[test]
fn module_with_a_hidden_mutable_global_is_refused_on_a_spawnable_prefab() {
    let hidden = r#"(module
        (memory (export "memory") 1)
        (global $hidden (mut i32) (i32.const 0))
        (func (export "mir_fixed_update") (param f32 f32 f32 i32)
            (global.set $hidden (i32.add (global.get $hidden) (i32.const 1)))))"#;
    let (mut project, _, _) = shooter();
    let prefab = *project.prefabs.keys().next().unwrap();
    project.prefabs.get_mut(&prefab).unwrap().entities[0].script = Some(BULLET.into());
    super::super::tests::install_module(&mut project, BULLET, hidden);
    let diagnostics = validate_scripts(&project);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert!(
        diagnostics[0]
            .message
            .contains("must export every mutable global"),
        "{diagnostics:?}"
    );
    let runtime = Runtime::new(&project).unwrap();
    assert_eq!(runtime.diagnostics.len(), 1, "{:?}", runtime.diagnostics);
    assert!(
        runtime.diagnostics[0]
            .message
            .contains("Prefab node Bullet")
    );
    // The same module on an authored entity is fine.
    let mut authored = Entity::empty("Counter", [0.; 3]);
    authored.script = Some(BULLET.into());
    project.prefabs.get_mut(&prefab).unwrap().entities[0].script = None;
    project.scene.entities.push(authored);
    assert!(validate_scripts(&project).is_empty());
    // The reset finds the memory by the name `memory` and restores numeric globals only.
    for (module, message) in [
        (
            r#"(module (memory (export "mem") 1)
                (func (export "mir_fixed_update") (param f32 f32 f32 i32)))"#,
            "export the memory",
        ),
        (
            r#"(module (memory (export "memory") 1)
                (global (export "v") (mut v128) (v128.const i32x4 0 0 0 0))
                (func (export "mir_fixed_update") (param f32 f32 f32 i32)))"#,
            "must export every mutable global",
        ),
    ] {
        let (mut project, _, _) = shooter();
        project.prefabs.get_mut(&prefab).unwrap().entities[0].script = Some(BULLET.into());
        super::super::tests::install_module(&mut project, BULLET, module);
        let diagnostics = validate_scripts(&project);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert!(diagnostics[0].message.contains(message), "{diagnostics:?}");
    }
}

#[test]
fn v1_tick_script_on_a_spawned_child_moves_it() {
    let (mut project, prefab) = scripted_shooter(&bullet(0, "", "", ""));
    let path = "scripts/trail.rs";
    project.prefabs.get_mut(&prefab).unwrap().entities[1].script = Some(path.into());
    super::super::tests::install_module(
        &mut project,
        path,
        r#"(module
        (import "mir_v1" "move_by" (func $move (param f32 f32 f32)))
        (func (export "mir_fixed_update") (param f32 f32 f32 i32)
            (call $move (f32.const 0) (f32.const 1) (f32.const 0))))"#,
    );
    project.validate().unwrap();
    let mut runtime = Runtime::new(&project).unwrap();
    let root = spawn(&mut runtime, prefab);
    for _ in 0..3 {
        tick(&mut runtime);
    }
    let trail = Uuid::from_u128(root.as_u128() + 1);
    let handle = runtime.resolve(trail).unwrap();
    assert_eq!(runtime.transforms.get(handle).unwrap().position[1], 3.);
    assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
}

#[test]
fn reused_bullet_restores_authored_color_in_frames_and_replay_checkpoints() {
    fn step(world: &mut Runtime, trace: &mut checkpoint::Trace, jump: bool) {
        let input = Input {
            jump,
            ..Default::default()
        };
        trace.record(checkpoint::Action::Tick(input.clone())).unwrap();
        world.step(1. / 60., input);
    }

    // Tint only the first instance, once. Its on_stop increments STOPS before reuse.
    let (mut project, prefab) = scripted_shooter(&bullet(
        3,
        r#"(import "mir_v1" "game_variable" (func $var (param i64 i64) (result f64)))
           (import "mir_v2" "set_tint" (func $tint (param i64 i64 f32 f32 f32 f32)))"#,
        &format!(
            r#"(if (i32.and (f64.eq (call $get (i32.const 1)) (f64.const 1))
                            (f64.eq (call $var (i64.const {STOPS}) (i64.const 0)) (f64.const 0)))
                   (then (call $tint (i64.const 0) (i64.const 0)
                       (f32.const 1) (f32.const 0) (f32.const 0) (f32.const 1))))"#
        ),
        "",
    ));
    project.prefabs.get_mut(&prefab).unwrap().max_instances = 1;
    let game = checkpoint::game_id(&project).unwrap();
    let view = crate::camera::View::default();
    let row = project.scene.entities.len();
    let color = |scene: &Scene| scene.entities[row].visual.as_ref().unwrap().color;
    for sample_idle in [false, true] {
        let mut world = Runtime::new(&project).unwrap();
        let mut trace = checkpoint::Trace::default();
        let mut frame = PresentationFrame::default();
        let mut encoder = checkpoint::Encoder::new(&project);
        step(&mut world, &mut trace, true);
        step(&mut world, &mut trace, false);
        step(&mut world, &mut trace, false);
        let first = world.active_scene().entities[row].id;
        assert!(!first.is_nil());
        assert_eq!(color(frame.update(&world, &view)), [1., 0., 0., 1.]);
        encoder.encode(&game, 1, &trace, &world).unwrap();
        step(&mut world, &mut trace, false); // Third update requests despawn.
        step(&mut world, &mut trace, true); // Retire A and request B.
        assert!(world.active_scene().entities[row].id.is_nil());
        if sample_idle {
            assert!(frame.update(&world, &view).entities[row].visual.is_none());
            encoder.encode(&game, 2, &trace, &world).unwrap();
        }
        step(&mut world, &mut trace, false);
        let second = world.active_scene().entities[row].id;
        assert!(!second.is_nil() && second != first);
        assert!(world.overrides.tint.get(world.resolve(second).unwrap()).is_none());
        assert_eq!(color(&world.snapshot()), [1., 1., 0., 1.]);
        assert_eq!(color(frame.update(&world, &view)), color(&world.snapshot()));
        let bytes = encoder.encode(&game, 3, &trace, &world).unwrap();
        assert_eq!(bytes, checkpoint::encode(&game, 3, &trace, &world).unwrap().as_slice());
        let (_, _, mut restored) = checkpoint::restore(&project, &game, bytes).unwrap();
        tick(&mut world);
        tick(&mut restored);
        assert_eq!(checkpoint::state_hash(&world).unwrap(), checkpoint::state_hash(&restored).unwrap());
        assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
        world.rewind();
        assert!(frame.update(&world, &view).entities[row].visual.is_none());
    }
}

#[test]
fn replay_hashes_match_with_scripted_spawns() {
    let (project, _) = scripted_shooter(&bullet(7, "", "", ""));
    let run = || {
        let mut runtime = Runtime::new(&project).unwrap();
        for tick in 0..60 {
            super::tests::press(&mut runtime, tick % 4 == 0);
        }
        runtime
    };
    let (mut a, b) = (run(), run());
    assert!(variable(&a, STOPS) >= 3., "{}", variable(&a, STOPS));
    assert_eq!(variable(&a, DIRTY), 0.);
    let hash = checkpoint::state_hash(&a).unwrap();
    assert_eq!(hash, checkpoint::state_hash(&b).unwrap());
    // The spawn rows' script state is part of the hash.
    let index = a.spawn_instances;
    a.instances[index].2.enabled = false;
    assert_ne!(checkpoint::state_hash(&a).unwrap(), hash);
}

#[cfg(not(target_arch = "wasm32"))]
#[path = "code_swap.rs"]
mod code_swap;
