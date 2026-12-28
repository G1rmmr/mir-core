//! CLI 12: a deliberately closed, local-only experiment on the shooter fixture.
use super::*;
use crate::runtime::checkpoint::state_hash;
use allocation_counter::measure;

fn counter(slot: usize, step: usize) -> String {
    format!(
        r#"(module
        (import "mir_v1" "state" (func $get (param i32) (result f64)))
        (import "mir_v1" "set_state" (func $set (param i32 f64)))
        (memory (export "memory") 1)
        (data (i32.const 0) "{step}")
        (func (export "mir_start") (param f32 f32 f32 i32 i32))
        (func (export "mir_fixed_update") (param f32 f32 f32 i32)
            (if (i32.ne (i32.load8_u (i32.const 0)) (i32.const {marker})) (then unreachable))
            (call $set (i32.const {slot}) (f64.add (call $get (i32.const {slot})) (f64.const {step})))
            (call $set (i32.const 7) (f64.const 99))))"#,
        marker = 48 + step
    )
}

fn prepare(project: &Project) -> Runtime {
    let mut world = Runtime::new(project).unwrap();
    world.prepare_deployment().unwrap();
    assert_eq!(world.prepared_worlds().count(), 2);
    world
}

fn rows(r: &mut Runtime) -> impl Iterator<Item = &mut super::super::super::Instance> {
    r.instances
        .iter_mut()
        .chain(
            r.session
                .cached_scenes
                .iter_mut()
                .flatten()
                .flat_map(|entry| entry.world.instances.iter_mut()),
        )
        .map(|(_, _, i)| i)
}

// Only the two known modules, with identical scene and prefab topology, are eligible.
// All fallible work precedes the first change to a live row.
fn swap(
    live: &mut Runtime,
    candidate: &mut Runtime,
    versions: (u32, u32),
) -> Result<(), &'static str> {
    if live.prepared_worlds().count() != candidate.prepared_worlds().count() {
        return Err("world count");
    }
    for (a, b) in live.prepared_worlds().zip(candidate.prepared_worlds()) {
        if a.active_scene().id != b.active_scene().id
            || a.instances.len() != b.instances.len()
            || !a.systems.is_empty()
            || !b.systems.is_empty()
            || !b.diagnostics.is_empty()
        {
            return Err("world layout");
        }
        for ((id, _, left), (next, _, right)) in a.instances.iter().zip(&b.instances) {
            if id.slot() != next.slot() || left.path != BULLET || right.path != BULLET {
                return Err("row layout");
            }
        }
    }
    for (old, new) in rows(live).zip(rows(candidate)) {
        new.script.stage_counter_v2(&old.script, versions)?;
    }
    for (old, new) in rows(live).zip(rows(candidate)) {
        std::mem::swap(&mut old.script, &mut new.script);
    }
    Ok(())
}

fn replay(project: &Project, frames: &[Input]) -> Runtime {
    let mut r = prepare(project);
    for frame in frames {
        r.step(1. / 60., frame.clone());
    }
    r
}

#[test]
fn code_swap_counter() {
    let (mut project, prefab) = scripted_shooter(&counter(0, 1));
    let mut next = Project::new("Standby".into(), "empty").unwrap().scene;
    next.name = "Standby".into();
    project.flow.start = Some(project.scene.id);
    project.flow.scenes.push(next);
    let mut revised = project.clone();
    crate::runtime::tests::install_module(&mut revised, BULLET, &counter(3, 2));
    let frames = [
        Input {
            jump: true,
            ..Default::default()
        },
        Input::default(),
    ];
    let mut live = replay(&project, &frames);
    assert_eq!(rows(&mut live).count(), 4);
    assert_eq!(rows(&mut live).filter(|i| i.active).count(), 1);
    let before = state_hash(&live).unwrap();
    let mut incompatible = prepare(&revised);
    assert!(swap(&mut live, &mut incompatible, (1, 9)).is_err());
    // Fail the final standby row after the live counter has been staged.
    let mut changed = revised.clone();
    let module = counter(3, 2).replace("mir_start", "mir_stop");
    crate::runtime::tests::install_module(&mut changed, BULLET, &module);
    let mut changed = prepare(&changed);
    std::mem::swap(
        &mut rows(&mut incompatible).last().unwrap().script,
        &mut rows(&mut changed).last().unwrap().script,
    );
    assert!(swap(&mut live, &mut incompatible, (1, 2)).is_err());
    assert!(rows(&mut incompatible).any(|row| row.script.state_slots()[3] > 0.));
    rows(&mut incompatible).last().unwrap().path.clear();
    assert!(swap(&mut live, &mut incompatible, (1, 2)).is_err());
    assert_eq!(before, state_hash(&live).unwrap());
    let baseline = measure(|| {
        for _ in 0..60 {
            tick(&mut live)
        }
    });
    let count = rows(&mut live)
        .find(|i| i.active)
        .unwrap()
        .script
        .state_slots()[0];
    assert!(count >= 60.);
    let mut staged = None;
    let build = measure(|| staged = Some(prepare(&revised)));
    let mut staged = staged.unwrap();
    let commit = measure(|| swap(&mut live, &mut staged, (1, 2)).unwrap());
    assert_eq!(commit.count_total, 0);
    drop(staged);
    for row in rows(&mut live) {
        let slots = row.script.state_slots();
        assert_eq!(slots[3], if row.active { count } else { 0. });
        assert_eq!((slots[0], slots[7]), (0., 0.));
    }
    let after = measure(|| {
        for _ in 0..60 {
            tick(&mut live)
        }
    });
    eprintln!("baseline {baseline:?}, prepare {build:?}, commit {commit:?}, after {after:?}");
    assert_eq!((baseline.count_total, after.count_total), (0, 0));
    assert_eq!(
        rows(&mut live)
            .find(|i| i.active)
            .unwrap()
            .script
            .state_slots()[3],
        count + 120.
    );
    assert!(live.diagnostics.is_empty());
    let mut repeat = replay(&project, &frames);
    for _ in 0..60 {
        tick(&mut repeat);
    }
    swap(&mut repeat, &mut prepare(&revised), (1, 2)).unwrap();
    for _ in 0..60 {
        tick(&mut repeat);
    }
    assert_eq!(state_hash(&live).unwrap(), state_hash(&repeat).unwrap());
    spawn(&mut live, prefab);
    tick(&mut live);
    assert!(rows(&mut live).any(|i| i.active && i.script.state_slots()[3] == 2.));
    live.enter_scene(project.flow.scenes[0].id, None).unwrap();
    spawn(&mut live, prefab);
    tick(&mut live);
    assert!(rows(&mut live).any(|i| i.active && i.script.state_slots()[3] == 2.));
    let mut fallback = replay(&revised, &frames);
    assert!(rows(&mut fallback).any(|i| i.active && i.script.state_slots()[3] > 0.));
    assert!(rows(&mut prepare(&revised)).all(|i| !i.active));
}
