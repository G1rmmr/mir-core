//! Exercise the implicit box resize path inside the allocator's normal tick sample,
//! with the existing pressure-plate input providing three actual world rewinds.
use super::{Body, BodyKind, Entity, GamePackage, Replay, Runtime, room_restart_fixture};
use base64::Engine as _;
use mir_engine::PhysicsVersion;
use uuid::Uuid;

const PARENT: Uuid = Uuid::from_u128(0x5ca10);
const CHILD: Uuid = Uuid::from_u128(0x5ca11);
const DYNAMIC: Uuid = Uuid::from_u128(0x5ca12);
const KINEMATIC: Uuid = Uuid::from_u128(0x5ca13);

pub(super) fn fixture() -> Result<(GamePackage, Vec<Replay>), Box<dyn std::error::Error>> {
    let (package, rows) = room_restart_fixture()?;
    let mut project = package.project;
    project.settings.physics.version = PhysicsVersion::V2;
    project.scene.rapier_props = false;
    project.scene.rapier_player_push = false;
    let mut parent = Entity::empty("Resizable group", [80., 0., 0.]);
    parent.id = PARENT;
    parent.group = true;
    let body = |id, name, position, kind, mass| {
        let mut e = Entity::sprite(name, position, [1.; 3], [1.; 4]);
        e.id = id;
        e.body = Some(Body { kind, mass, gravity: 0., ..Default::default() });
        e
    };
    let mut child = body(CHILD, "Child box", [0.; 3], BodyKind::Static, None);
    child.parent = Some(PARENT);
    let dynamic = body(DYNAMIC, "Dynamic box", [90., 0., 0.], BodyKind::Dynamic, Some(3.));
    let kinematic = body(KINEMATIC, "Kinematic box", [100., 0., 0.], BodyKind::Kinematic, None);

    let path = "scripts/resize.rs";
    let mut script = Entity::empty("Resize fixture", [0.; 3]);
    script.script = Some(path.into());
    let wasm = wat::parse_str(r#"(module
        (import "mir_v2" "tick" (func $tick (result i64)))
        (import "mir_v2" "set_scale" (func $scale (param i64 i64 f32 f32 f32)))
        (memory (export "memory") 1)
        (func (export "mir_fixed_update") (param f32 f32 f32 i32)
            (local $factor f32)
            (local.set $factor
                (if (result f32) (i64.lt_u (i64.rem_u (call $tick) (i64.const 20)) (i64.const 10))
                    (then (f32.const 3)) (else (f32.const 0.5))))
            (call $scale (i64.const 0x5ca10) (i64.const 0) (local.get $factor) (f32.const 2) (f32.const 1))
            (call $scale (i64.const 0x5ca12) (i64.const 0) (local.get $factor) (f32.const 2) (f32.const 1))
            (call $scale (i64.const 0x5ca13) (i64.const 0) (local.get $factor) (f32.const 2) (f32.const 1))))"#)?;
    project.scripts.insert(path.into(), "// Collider resize allocation fixture".into());
    project.rust_modules.insert(path.into(), base64::engine::general_purpose::STANDARD.encode(wasm));
    project.scene.entities.extend([parent, child, dynamic, kinematic, script]);
    project.validate()?;
    Ok((GamePackage::new(project), rows))
}

#[derive(Default)]
pub(super) struct Probe {
    large: bool,
    small: bool,
    generations: usize,
}

impl Probe {
    pub(super) fn observe(
        &mut self, world: &Runtime, previous_generation: u64,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let hit = |x| world.raycast_hit([x, 0.], [x, 0.], 1, Uuid::nil()).map(|hit| hit.entity);
        if world.scene_generation != previous_generation {
            if !(self.large && self.small) || hit(81.).is_some() {
                return Err("Resize fixture did not exercise both sizes or rewind reset the box incorrectly".into());
            }
            self.generations += 1;
            self.large = false;
            self.small = false;
            return Ok(());
        }
        let large = hit(81.) == Some(CHILD);
        if (hit(91.) == Some(DYNAMIC)) != large || (hit(101.) == Some(KINEMATIC)) != large {
            return Err("Resize fixture geometry disagreed across body kinds".into());
        }
        self.large |= large;
        self.small |= !large;
        Ok(())
    }

    pub(super) fn finish(self, world: &Runtime) -> Result<(), Box<dyn std::error::Error>> {
        if self.generations != 3 || !world.reusable() || !world.diagnostics.is_empty() {
            return Err(format!("Resize fixture rewinds: {}, diagnostics {:?}", self.generations, world.diagnostics).into());
        }
        println!("Collider scale: enlarged and shrunk every world before {} reusable rewinds", self.generations);
        Ok(())
    }
}
