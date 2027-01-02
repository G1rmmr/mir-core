use super::*;
use crate::{
    Body, BodyKind, Entity, Prefab,
    direction::{Action, Cue, Sequence, Trigger},
    game_state::Value,
    gameplay::Command,
    logic_graph::{Graph, LOCALS, Node, Operation},
    runtime::{Input, Runtime},
};
use uuid::Uuid;

fn sequence(name: &str, trigger: Trigger, repeat: bool, command: Command) -> Sequence {
    Sequence {
        id: Uuid::new_v4(),
        name: name.into(),
        trigger,
        repeat,
        condition: None,
        cues: vec![Cue {
            id: Uuid::new_v4(),
            tick: 0,
            action: Action::Gameplay { command },
        }],
        clock: Default::default(),
        timing_constraints: Vec::new(),
    }
}

#[test]
fn spawned_child_that_spawns_its_own_prefab_blocks_distribution() {
    let mut project = Project::new("Recursive prefab".into(), "empty").unwrap();
    project.settings.two_dimensional = true;
    let prefab = Uuid::from_u128(0x74);
    let path = "scripts/child.rs";
    let root = Entity::empty("Root", [0.; 3]);
    let mut child = Entity::empty("Child", [0.; 3]);
    child.parent = Some(root.id);
    child.script = Some(path.into());
    project.prefabs.insert(
        prefab,
        Prefab {
            id: prefab,
            name: "Recursive".into(),
            max_instances: 2,
            entities: vec![root, child],
        },
    );
    project.scene.sequences.push(sequence(
        "Start once",
        Trigger::SceneStarted,
        false,
        Command::SpawnPrefab {
            prefab,
            anchor: None,
            offset: [0.; 2],
            rotation: 0.,
            velocity: [0.; 2],
        },
    ));
    let module = wat::parse_str(
        r#"(module
        (import "mir_v2" "spawn" (func $spawn (param i64 i64 f32 f32 f32 f32 f32) (result i32)))
        (func (export "mir_start") (param f32 f32 f32 i32 i32)
            (drop (call $spawn (i64.const 0x74) (i64.const 0)
                (f32.const 0) (f32.const 0) (f32.const 0) (f32.const 0) (f32.const 0)))))"#,
    )
    .unwrap();
    project
        .scripts
        .insert(path.into(), "// child script".into());
    project
        .rust_modules
        .insert(path.into(), STANDARD.encode(&module));
    project.validate().unwrap();
    assert!(crate::runtime::validate_scripts(&project).is_empty());

    let (sources, demand) = collect(
        &project,
        &BTreeMap::from([(
            path.into(),
            crate::package::script_host_imports(&module).unwrap(),
        )]),
    );
    let source = sources
        .iter()
        .find(|source| source.operation == "spawn")
        .unwrap();
    assert_eq!(source.location, path);
    assert_eq!(
        source.unresolved_reason_id,
        Some("dynamic_spawn_demand_unproven")
    );
    assert_eq!(demand[&source.id].maximum_requests, None);
    let refusal = check_distribution(&demand).unwrap_err();
    assert!(
        refusal.contains("risks=1 dynamic_spawn_demand_unproven"),
        "{refusal}"
    );
    assert!(refusal.contains(path), "{refusal}");

    let mut runtime = Runtime::new(&project).unwrap();
    for _ in 0..8 {
        runtime.step(1. / 60., Input::default());
    }
    let pool = runtime.prefab_pressure(prefab).unwrap();
    assert_eq!(
        (pool.active, pool.reserved, pool.returning, pool.peak),
        (2, 0, 0, 2)
    );
    assert_eq!(pool.rejections, 1);
    assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
}

#[test]
fn overlapping_collision_producers_share_one_pool_and_shortage() {
    let mut project = Project::new("Collision demand".into(), "empty").unwrap();
    project.settings.two_dimensional = true;
    let mut projectile = Entity::sprite("Shot", [0., 20., 0.], [0.2, 0.2, 1.], [1.; 4]);
    projectile.gameplay.spawn_capacity = 1;
    projectile.gameplay.spawn_lifetime_ticks = 1;
    let prototype = projectile.id;
    project.scene.entities.push(projectile);
    let spawn = Command::Spawn {
        prototype,
        offset: [0.; 2],
        velocity: [0.; 2],
    };
    let mut contact_triggers = [0., 5.]
        .map(|y| {
            let mut mover = Entity::sprite("Mover", [0., y, 0.], [0.2, 0.2, 1.], [1.; 4]);
            mover.body = Some(Body {
                gravity: 0.,
                initial_velocity: [10., 0.],
                ..Default::default()
            });
            mover.gameplay.report_contacts = true;
            let entity = mover.id;
            let mut wall = Entity::sprite("Wall", [1., y, 0.], [0.2, 1., 1.], [1.; 4]);
            wall.body = Some(Body {
                kind: BodyKind::Static,
                ..Default::default()
            });
            project.scene.entities.extend([wall, mover]);
            Trigger::Collision {
                entity,
                entered: true,
            }
        })
        .into_iter();
    let sequence = sequence(
        "Collision sequence",
        contact_triggers.next().unwrap(),
        true,
        spawn,
    );
    let sequence_id = sequence.id;
    project.scene.sequences.push(sequence);
    let entry = Uuid::new_v4();
    let graph_id = Uuid::new_v4();
    project.scene.logic_graphs.push(Graph {
        id: graph_id,
        name: "Collision graph".into(),
        trigger: contact_triggers.next().unwrap(),
        repeat: true,
        entry,
        locals: [Value::Number(0.); LOCALS],
        nodes: vec![Node {
            id: entry,
            position: [0; 2],
            operation: Operation::Command { command: spawn },
            next: None,
            otherwise: None,
        }],
        clock: Default::default(),
    });
    project.validate().unwrap();

    let (sources, demand) = collect(&project, &BTreeMap::new());
    let report = demand.values().next().unwrap();
    assert_eq!(demand.len(), 1);
    assert_eq!(
        (
            report.repeating_producers,
            report.repeated_per_tick,
            report.maximum_requests
        ),
        (2, 2, Some(2)),
    );
    assert_eq!(
        (report.first_short_batch, report.missing_slots),
        (Some(1), Some(1))
    );
    assert_eq!(
        sources
            .iter()
            .filter_map(|source| source.producer)
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([sequence_id, graph_id]),
    );
    let refusal = check_distribution(&demand).unwrap_err();
    assert!(
        refusal.contains("risks=1 spawn_capacity_exceeded"),
        "{refusal}"
    );

    let play = |project: &Project| {
        let mut runtime = Runtime::new(project).unwrap();
        for _ in 0..12 {
            runtime.step(1. / 60., Input::default());
        }
        let pool = runtime.sprite_pressure(prototype).unwrap();
        (pool.peak, pool.rejections)
    };
    assert_eq!(play(&project), (1, 1));
    project.scene.entities[0].gameplay.spawn_capacity = 2;
    let (_, demand) = collect(&project, &BTreeMap::new());
    assert_eq!(check_distribution(&demand), Ok(()));
    assert_eq!(play(&project), (2, 0));
}
