//! Exercises runtime prefab cloning with independently owned component values.

use super::{GamePackage, Input, Replay, install_modules};
use mir_engine::{Entity, Prefab, Project, Scene, runtime::Runtime};
use serde_json::json;
use uuid::Uuid;

const PREFAB: Uuid = Uuid::from_u128(0xc10e);

pub(super) fn fixture() -> Result<(GamePackage, Vec<Replay>), Box<dyn std::error::Error>> {
    let mut project = Project::new("Node clone allocation fixture".into(), "empty")?;
    project.settings.two_dimensional = true;
    project.components.insert(
        "Profile".into(),
        serde_json::from_value(json!({"fields": {
            "label": {"type": "string", "default": ""},
            "offset": {"type": "vec2", "default": [0, 0]},
            "tint": {"type": "color", "default": [0, 0, 0, 1]},
            "tags": {"type": "list", "item": {"type": "string"}, "max": 2},
        }}))?,
    );

    let mut root = Entity::sprite("Clone root", [0.; 3], [0.5; 3], [1.; 4]);
    root.components.insert(
        "Profile".into(),
        [
            ("label".into(), json!("루트 / root")),
            ("offset".into(), json!([1.5, -2.5])),
            ("tint".into(), json!([0.25, 0.5, 0.75, 1.0])),
            ("tags".into(), json!(["첫째", "root tag"])),
        ]
        .into(),
    );
    let mut child = Entity::sprite("Clone child", [0.5, 0.25, 0.], [0.25; 3], [1.; 4]);
    child.parent = Some(root.id);
    child.components.insert(
        "Profile".into(),
        [
            ("label".into(), json!("자식 / child")),
            ("offset".into(), json!([-3.5, 4.5])),
            ("tint".into(), json!([0.75, 0.25, 0.5, 1.0])),
            ("tags".into(), json!(["자식 태그"])),
        ]
        .into(),
    );
    project.prefabs.insert(
        PREFAB,
        Prefab {
            id: PREFAB,
            name: "Clone pair".into(),
            max_instances: 2,
            entities: vec![root, child],
        },
    );

    let path = "scripts/clone_nodes.rs";
    let mut director = Entity::empty("Director", [0.; 3]);
    director.script = Some(path.into());
    project.scene.entities.push(director);
    let script = format!(
        r#"(module
        (import "mir_v2" "tick" (func $tick (result i64)))
        (import "mir_v2" "spawn" (func $spawn (param i64 i64 f32 f32 f32 f32 f32) (result i32)))
        (import "mir_v2" "spawned" (func $spawned (param i32) (result i64)))
        (import "mir_v2" "despawn" (func $despawn (param i64 i64) (result i32)))
        (import "mir_v2" "set_field_text" (func $text (param i64 i64 i32 i32 i32 i32 i32 i32 i32)))
        (import "mir_v2" "set_field_vec2" (func $vec2 (param i64 i64 i32 i32 i32 i32 f64 f64)))
        (memory (export "memory") 1)
        (data (i32.const 0) "Profilelabeloffsettagschangededited")
        (global $root_low (mut i64) (i64.const 0))
        (global $root_high (mut i64) (i64.const 0))
        (func $clone (param $x f32)
            (if (i32.eqz (call $spawn (i64.const {prefab}) (i64.const 0)
                    (local.get $x) (f32.const 0) (f32.const 0) (f32.const 0) (f32.const 0)))
                (then unreachable)))
        (func (export "mir_fixed_update") (param f32 f32 f32 i32)
            (local $tick i64) (local $phase i64)
            (local.set $tick (i64.sub (call $tick) (i64.const 1)))
            (local.set $phase (i64.rem_u (local.get $tick) (i64.const 6)))
            (if (i64.eqz (local.get $phase)) (then
                (call $clone (f32.const -2))
                (global.set $root_low (call $spawned (i32.const 0)))
                (global.set $root_high (call $spawned (i32.const 1)))
                (if (i64.eqz (local.get $tick)) (then (call $clone (f32.const 2))))))
            (if (i64.eq (local.get $phase) (i64.const 2)) (then
                ;; Scalar label and first list element share the text-writing import.
                (call $text (global.get $root_low) (global.get $root_high)
                    (i32.const 0) (i32.const 7) (i32.const 7) (i32.const 5)
                    (i32.const -1) (i32.const 22) (i32.const 7))
                (call $text (global.get $root_low) (global.get $root_high)
                    (i32.const 0) (i32.const 7) (i32.const 18) (i32.const 4)
                    (i32.const 0) (i32.const 29) (i32.const 6))
                (call $vec2 (global.get $root_low) (global.get $root_high)
                    (i32.const 0) (i32.const 7) (i32.const 12) (i32.const 6)
                    (f64.const 9.5) (f64.const -8.5))))
            (if (i64.eq (local.get $phase) (i64.const 4)) (then
                (if (i32.eqz (call $despawn (global.get $root_low) (global.get $root_high)))
                    (then unreachable))))))"#,
        prefab = PREFAB.as_u128(),
    );
    install_modules(&mut project, &[(path, script)])?;
    project.validate()?;
    Ok((
        GamePackage::new(project),
        vec![Replay {
            ticks: 720,
            input: Input::default(),
        }],
    ))
}

pub(super) struct Probe<'a> {
    template: &'a [Entity],
    edited: Entity,
    control: Option<[Uuid; 2]>,
    target: Option<[Uuid; 2]>,
}

impl<'a> Probe<'a> {
    pub(super) fn new(project: &'a Project) -> Self {
        let template = &project.prefabs[&PREFAB].entities;
        let mut edited = template[0].clone();
        let fields = edited.components.get_mut("Profile").unwrap();
        *fields.get_mut("label").unwrap() = json!("changed");
        *fields.get_mut("offset").unwrap() = json!([9.5, -8.5]);
        fields.get_mut("tags").unwrap()[0] = json!("edited");
        Self {
            template,
            edited,
            control: None,
            target: None,
        }
    }

    pub(super) fn observe(&mut self, scene: &Scene, tick: usize) -> Result<(), String> {
        // Spawn/despawn take effect on the next tick. Field writes are immediate.
        let phase = (tick - 1) % 6;
        let active = (1..=4).contains(&phase);
        let expected = if tick == 1 {
            0
        } else if active {
            4
        } else {
            2
        };
        let live = scene
            .entities
            .iter()
            .filter(|e| !e.id.is_nil() && e.components.contains_key("Profile"));
        let count = live.clone().count();
        if count != expected {
            return Err(format!(
                "Expected {expected} cloned nodes at tick {tick}, got {count}"
            ));
        }
        if tick == 1 {
            return Ok(());
        }
        let pair = |x: f32, source: &Entity| -> Result<[Uuid; 2], String> {
            let root = live
                .clone()
                .find(|e| e.parent.is_none() && e.transform.position[0] == x)
                .ok_or_else(|| format!("Missing root at x={x}, tick {tick}"))?;
            let child = live
                .clone()
                .find(|e| e.parent == Some(root.id))
                .ok_or_else(|| format!("Missing child at x={x}, tick {tick}"))?;
            if root.id == child.id
                || root.components != source.components
                || child.components != self.template[1].components
            {
                return Err(format!(
                    "Incorrect clone at x={x}, tick {tick}: {:?}, {:?}",
                    root.components, child.components
                ));
            }
            Ok([root.id, child.id])
        };
        let control = pair(2., &self.template[0])?;
        if *self.control.get_or_insert(control) != control {
            return Err(format!("Control instance replaced at tick {tick}"));
        }
        if active {
            let source = if phase == 1 {
                &self.template[0]
            } else {
                &self.edited
            };
            let target = pair(-2., source)?;
            if target.iter().any(|id| control.contains(id))
                || (phase == 1
                    && self
                        .target
                        .is_some_and(|old| target.iter().any(|id| old.contains(id))))
                || (phase != 1 && self.target != Some(target))
            {
                return Err(format!("Incorrect clone identity at tick {tick}"));
            }
            self.target = Some(target);
        }
        Ok(())
    }

    pub(super) fn finish(
        self,
        world: &Runtime,
        ticks: usize,
        events: [usize; 3],
    ) -> Result<(), String> {
        if ticks != 720 || events != [121, 120, 0] || !world.diagnostics.is_empty() {
            return Err(format!(
                "Incomplete node clone replay: {ticks} ticks, spawn events {events:?}, diagnostics {:?}",
                world.diagnostics.first()
            ));
        }
        let [spawned, despawned, rejected] = events;
        println!(
            "node clones: {spawned} root/child pairs verified, {despawned} edits and despawns, {rejected} rejected"
        );
        Ok(())
    }
}
