use super::*;
use mir_engine::{
    authoring::Trigger,
    runtime::{Input, Runtime},
};
use std::sync::Barrier;

const V2: &[u8] = include_bytes!("../tests/fixtures/game-v2-parity.json");

struct MemoryInputs {
    legacy: GamePackage,
    guest: Option<Vec<u8>>,
    cancel_on_png: Option<Cancellation>,
}

#[test]
fn reports_boundary_wall_and_collision_body_changes_by_scene() {
    use mir_engine::{
        Body, BodyKind, Entity,
        tilemap::{Layer, Tile},
    };
    let inputs = MemoryInputs::load();
    let mut project = Project::new("Chunk seam".into(), "empty").unwrap();
    project.settings.two_dimensional = true;
    project.scene.tiles = [14, 15, 17, 65]
        .map(|x| Tile {
            cell: [x, 0],
            layer: Layer::Ground,
            texture: None,
            region: None,
        })
        .to_vec();
    let mut wall = Entity::sprite("Wall", [15., 0., 0.], [1.; 3], [1.; 4]);
    wall.body = Some(Body {
        kind: BodyKind::Static,
        ..Default::default()
    });
    let wall_id = wall.id;
    project.scene.entities.push(wall);
    let scene = project.scene.id.to_string();
    let build = |project: &Project, cache: &PackageCache| {
        PackagePlan::new(project, Target::portable(Entry::Export))
            .unwrap()
            .build(&inputs, cache, &Cancellation::default())
            .unwrap()
    };
    let (before, old_report, cache) = build(&project, &PackageCache::default());
    project.scene.tiles[1].cell[0] = 16;
    project.scene.entities[0].transform.position[0] = 16.;
    let (edited, report, cache) = build(&project, &cache);
    let (clean, _, _) = build(&project, &PackageCache::default());
    assert_eq!(edited.to_json().unwrap(), clean.to_json().unwrap());
    assert_ne!(before.to_json().unwrap(), edited.to_json().unwrap());

    let previous = serde_json::to_value(old_report).unwrap();
    let report = serde_json::to_value(report).unwrap();
    let changes = &report["scene_builds"][&scene];
    assert_eq!(
        changes["changed_solid_chunks"],
        serde_json::json!([
            {"layer":"ground", "coordinate":[0,0]}, {"layer":"ground", "coordinate":[1,0]}
        ])
    );
    assert_eq!(
        changes["changed_collision_bodies"],
        serde_json::json!([wall_id])
    );
    let distant = &changes["tile_chunks"][2];
    assert_eq!(distant["id"]["coordinate"], serde_json::json!([4, 0]));
    assert_eq!(distant["reused"], true);
    assert_eq!(
        distant["solid_geometry_sha256"],
        previous["scene_builds"][&scene]["tile_chunks"][2]["solid_geometry_sha256"]
    );

    let (_, report, _) = build(&project, &cache);
    let same = serde_json::to_value(report).unwrap();
    let same = same["scene_builds"][&scene].as_object().unwrap();
    assert_eq!(same["reused"], true);
    assert!(!same.contains_key("removed_tile_chunks"));
    assert!(!same.contains_key("changed_solid_chunks"));
    assert!(!same.contains_key("changed_collision_bodies"));
}

#[test]
fn attached_material_is_planned_for_play_and_export_and_removed_from_the_next_plan() {
    use mir_engine::{Entity, material::MaterialProgram};
    let inputs = MemoryInputs::load();
    let mut document = Project::new("Custom material".into(), "empty").unwrap();
    document.settings.two_dimensional = true;
    let mut sprite = Entity::sprite("Stripe", [0.; 3], [2., 1., 1.], [1.; 4]);
    let id = sprite.id;
    let program = MaterialProgram::V1 {
        source: "stripe step 0.5 u\nout stripe g b".into(),
    };
    sprite.visual.as_mut().unwrap().material_program = Some(program.clone());
    document.scene.entities.push(sprite);
    let build = |document: &Project, entry: Entry, cache: &PackageCache| {
        PackagePlan::new(document, Target::portable(entry))
            .unwrap()
            .build(&inputs, cache, &Cancellation::default())
            .unwrap()
    };
    let (play, play_report, cache) = build(&document, Entry::Play, &PackageCache::default());
    let (export, export_report, _) = build(&document, Entry::Export, &cache);
    assert_eq!(
        play_report.material_programs,
        export_report.material_programs
    );
    assert_eq!(play_report.material_programs.len(), 1);
    assert_eq!(
        play_report.material_programs.values().next().unwrap()[&document.scene.id],
        BTreeSet::from([id])
    );
    let restored = GamePackage::from_json(&export.to_json().unwrap()).unwrap();
    assert_eq!(
        restored.project.scene.entities[0]
            .visual
            .as_ref()
            .unwrap()
            .material_program,
        Some(program)
    );
    let mut editor_play = Runtime::from_current_scene(&play.project).unwrap();
    let mut standalone = Runtime::new(&restored.project).unwrap();
    document.scene.entities[0]
        .visual
        .as_mut()
        .unwrap()
        .material_program = None;
    let (baseline, report, _) = build(&document, Entry::Export, &cache);
    assert!(report.material_programs.is_empty());
    assert!(
        !baseline
            .to_json()
            .unwrap()
            .windows(b"material_program".len())
            .any(|w| w == b"material_program")
    );
    let mut baseline = Runtime::new(&baseline.project).unwrap();
    for _ in 0..4 {
        for runtime in [&mut editor_play, &mut standalone, &mut baseline] {
            runtime.step(1. / 60., Input::default());
        }
        assert_eq!(editor_play.snapshot(), standalone.snapshot());
        let mut frame = standalone.snapshot();
        frame.entities[0].visual.as_mut().unwrap().material_program = None;
        assert_eq!(frame, baseline.snapshot());
    }
}

impl Inputs for MemoryInputs {
    fn png(&self, texture: &TextureAsset) -> Result<Vec<u8>, String> {
        if let Some(cancellation) = &self.cancel_on_png {
            cancellation.cancel();
        }
        let id = self
            .legacy
            .project
            .textures
            .iter()
            .find(|(_, old)| *old == texture)
            .map(|(id, _)| *id)
            .ok_or("Unregistered fixture texture")?;
        self.legacy.texture_bytes(id)
    }

    fn sound(&self, path: &str, _: u64) -> Result<Vec<u8>, String> {
        self.legacy.sound_bytes(path)
    }

    fn rust_modules(
        &self,
        sources: &BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, Vec<u8>>, String> {
        let guest = self.guest.as_ref().ok_or("Missing fixture guest")?;
        Ok(sources
            .keys()
            .map(|path| (path.clone(), guest.clone()))
            .collect())
    }
}

impl MemoryInputs {
    fn load() -> Self {
        Self {
            legacy: GamePackage::from_json(V2).unwrap(),
            guest: None,
            cancel_on_png: None,
        }
    }
}

#[test]
fn isolated_compiler_matches_released_v2_and_reports_references() {
    let inputs = MemoryInputs::load();
    let document = &inputs.legacy.project;
    let (game, report, _) = PackagePlan::new(document, Target::portable(Entry::Export))
        .unwrap()
        .build(&inputs, &PackageCache::default(), &Cancellation::default())
        .unwrap();
    // The released version 2 package, upgraded to the current package and schema.
    assert_eq!(game.to_json().unwrap(), inputs.legacy.to_json().unwrap());
    assert!(V2.starts_with(b"{\"package_version\":2,"));
    let report = serde_json::to_value(report).unwrap();
    let link = &document.flow.links[0];
    let Trigger::Button(button) = link.trigger else {
        panic!("expected a title button");
    };
    let loading = document.flow.start_loading.unwrap();
    assert_eq!(report["first_scene"], loading.to_string());
    assert_eq!(report["start_scene"], link.from.to_string());
    assert_eq!(report["target"], "portable");
    assert_eq!(report["scene_builds"].as_object().unwrap().len(), 3);
    assert_eq!(
        report["scene_builds"][document.scene.id.to_string()]["content_sha256"],
        hash_value(&document.scene).unwrap()
    );
    assert_eq!(
        report["textures"][Uuid::from_u128(111).to_string()]["used_by"],
        serde_json::json!([{"game_icon": 16}])
    );
    assert_eq!(
        report["sounds"]["assets/door.wav"]["sha256"],
        sha256(&game.sound_bytes("assets/door.wav").unwrap())
    );
    let binding = game
        .project
        .settings
        .bindings
        .0
        .iter()
        .find(|binding| binding.name == "interact")
        .unwrap();
    assert_eq!(binding.keys[0].as_deref(), Some("KeyI"));

    let mut before = Runtime::new(document).unwrap();
    let mut after = Runtime::new(&game.project).unwrap();
    let play = Runtime::from_current_scene(&game.project).unwrap();
    assert_eq!(play.active_scene().id, document.scene.id);
    assert_eq!(after.active_scene().id, loading);
    let mut visited = BTreeSet::new();
    for _ in 0..100 {
        let input = Input {
            clicked_button: (before.active_scene().id == link.from).then_some(button),
            move_x: 1.,
            ..Default::default()
        };
        before.step(1. / 60., input.clone());
        after.step(1. / 60., input);
        assert_eq!(before.active_scene().id, after.active_scene().id);
        assert_eq!(before.snapshot(), after.snapshot());
        visited.insert(after.active_scene().id);
    }
    assert_eq!(visited, BTreeSet::from([loading, link.from, link.to]));
}

#[test]
fn concurrent_and_incremental_builds_use_the_same_input_without_mutating_the_previous_cache() {
    let mut inputs = MemoryInputs::load();
    let mut document = inputs.legacy.project.clone();
    let path = "scripts/fixed.rs";
    document.scene.entities[0].script = Some(path.into());
    document.scripts.insert(
        path.into(),
        "pub fn on_fixed_update(_: &mut Game) {}".into(),
    );
    inputs.guest = Some(
        wat::parse_str(r#"(module (func (export "mir_fixed_update") (param f32 f32 f32 i32)))"#)
            .unwrap(),
    );

    let build = |cache: &PackageCache, inputs: &MemoryInputs, cancellation: &Cancellation| {
        PackagePlan::new(&document, Target::portable(Entry::Export))
            .unwrap()
            .build(inputs, cache, cancellation)
    };
    let (expected, report, cache) =
        build(&PackageCache::default(), &inputs, &Cancellation::default()).unwrap();
    let report = serde_json::to_value(report).unwrap();
    assert_eq!(
        report["guests"][path]["sha256"],
        sha256(inputs.guest.as_deref().unwrap())
    );
    let expected = expected.to_json().unwrap();
    let barrier = Barrier::new(2);
    std::thread::scope(|scope| {
        let join = scope.spawn(|| {
            barrier.wait();
            build(&cache, &inputs, &Cancellation::default())
                .unwrap()
                .0
                .to_json()
                .unwrap()
        });
        barrier.wait();
        let (incremental, report, _) = build(&cache, &inputs, &Cancellation::default()).unwrap();
        assert_eq!(incremental.to_json().unwrap(), expected);
        assert_eq!(join.join().unwrap(), expected);
        assert!(report.textures.values().all(|texture| texture.reused));
    });
    let cancellation = Cancellation::default();
    inputs.cancel_on_png = Some(cancellation.clone());
    let error = build(&cache, &inputs, &cancellation).err().unwrap();
    assert!(error.contains("cancelled"), "{error}");
    inputs.cancel_on_png = None;
    let (after_cancel, report, _) = build(&cache, &inputs, &Cancellation::default()).unwrap();
    assert_eq!(after_cancel.to_json().unwrap(), expected);
    assert!(report.textures.values().all(|texture| texture.reused));
}

#[test]
fn native_export_checks_compiled_force_imports_even_with_default_body_settings() {
    use mir_engine::package::{
        PLAYER_PACKAGE_V4, PLAYER_PHYSICS_DYNAMICS, PLAYER_PHYSICS_V2, PLAYER_RUST_SCRIPTS,
    };
    let mut project = Project::new("Dynamics imports".into(), "empty").unwrap();
    project.settings.two_dimensional = true;
    project.settings.physics.version = mir_engine::PhysicsVersion::V2;
    let mut body = mir_engine::Entity::sprite("Box", [0.; 3], [1.; 3], [1.; 4]);
    body.body = Some(mir_engine::Body { gravity: 0., ..Default::default() });
    let path = "scripts/push.rs";
    body.script = Some(path.into());
    project.scene.entities.push(body);
    project.scripts.insert(path.into(), "// apply_force, apply_impulse".into());
    let old = format!("{PLAYER_PACKAGE_V4} {PLAYER_PHYSICS_V2} {PLAYER_RUST_SCRIPTS}");
    let current = format!("{old} {PLAYER_PHYSICS_DYNAMICS}");
    let build = |template: &str, inputs: &MemoryInputs| {
        PackagePlan::new(&project, Target::native(template.as_bytes()))
            .unwrap()
            .build(inputs, &PackageCache::default(), &Cancellation::default())
    };
    let mut inputs = MemoryInputs::load();
    // Method names in the source or in data do not require a new host.
    inputs.guest = Some(wat::parse_str(r#"(module
        (memory (export "memory") 1)
        (data (i32.const 0) "apply_force apply_impulse")
        (func (export "mir_fixed_update") (param f32 f32 f32 i32)))"#).unwrap());
    build(&old, &inputs).unwrap();
    for name in ["apply_force", "apply_impulse"] {
        inputs.guest = Some(wat::parse_str(format!(r#"(module
            (import "mir_v2" "{name}" (func $push (param i64 i64 f32 f32)))
            (func (export "mir_fixed_update") (param f32 f32 f32 i32)
                (call $push (i64.const 0) (i64.const 0) (f32.const 60) (f32.const 0))))"#)).unwrap());
        let error = build(&old, &inputs).err().unwrap();
        assert!(error.contains("physics v2 dynamics imports"), "{error}");
        let (game, _, _) = build(&current, &inputs).unwrap();
        let mut runtime = Runtime::new(&game.project).unwrap();
        runtime.step(1. / 60., Input::default());
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
        let x = runtime.snapshot().entities[0].transform.position[0];
        if name == "apply_force" {
            assert!((0.005..0.02).contains(&x), "{name}: {x}");
        } else {
            assert!((x - 1.).abs() < 1e-5, "{name}: {x}");
        }
    }
}

#[test]
fn native_export_checks_query_imports_and_the_physics_version_of_legacy_rays() {
    use mir_engine::package::{
        PLAYER_GAMEPLAY_RULES, PLAYER_PACKAGE_V4, PLAYER_PHYSICS_QUERIES, PLAYER_PHYSICS_V2,
        PLAYER_RUST_SCRIPTS,
    };
    use mir_engine::PhysicsVersion;
    let mut project = Project::new("Query imports".into(), "empty").unwrap();
    project.settings.two_dimensional = true;
    let mut actor = mir_engine::Entity::sprite("Caster", [0.; 3], [1.; 3], [1.; 4]);
    let path = "scripts/query.rs";
    actor.script = Some(path.into());
    project.scene.entities.push(actor);
    project.scripts.insert(path.into(), "// raycast_hit shape_cast overlap_shape event_contact".into());
    let old = format!(
        "{PLAYER_PACKAGE_V4} {PLAYER_PHYSICS_V2} {PLAYER_RUST_SCRIPTS} {PLAYER_GAMEPLAY_RULES}"
    );
    let current = format!("{old} {PLAYER_PHYSICS_QUERIES}");
    let build = |version, template: &str, import: &str| {
        let mut source = project.clone();
        source.settings.physics.version = version;
        let mut inputs = MemoryInputs::load();
        inputs.guest = Some(wat::parse_str(format!(r#"(module
            {import}
            (memory (export "memory") 1)
            (data (i32.const 0) "raycast_hit shape_cast overlap_shape event_contact")
            (func (export "mir_fixed_update") (param f32 f32 f32 i32)))"#)).unwrap());
        PackagePlan::new(&source, Target::native(template.as_bytes()))
            .unwrap()
            .build(&inputs, &PackageCache::default(), &Cancellation::default())
            .map(|(game, _, _)| game)
    };
    // A script name or data string alone must not require the new host.
    build(PhysicsVersion::V2, &old, "").unwrap();
    let legacy = r#"(import "mir_v1" "game_raycast" (func (param f32 f32 f32 f32 i32) (result f32)))"#;
    build(PhysicsVersion::V1, &old, legacy).unwrap();
    let error = build(PhysicsVersion::V2, &old, legacy).err().unwrap();
    assert!(error.contains("physics query imports"), "{error}");
    build(PhysicsVersion::V2, &current, legacy).unwrap();
    for (name, params) in [
        ("raycast_hit", "f32 f32 f32 f32 i32 i32"),
        ("shape_cast", "i32 f32 f32 f32 f32 f32 f32 f32 i32 i32"),
        ("overlap_shape", "i32 f32 f32 f32 f32 f32 i32 i32"),
        ("event_contact", "i32 i32"),
    ] {
        let import = format!(r#"(import "mir_v2" "{name}" (func (param {params}) (result i32)))"#);
        for version in [PhysicsVersion::V1, PhysicsVersion::V2] {
            let error = build(version, &old, &import).err().unwrap();
            assert!(error.contains("physics query imports"), "{name}: {error}");
            let game = build(version, &current, &import).unwrap();
            let mut runtime = Runtime::new(&game.project).unwrap();
            runtime.step(1. / 60., Input::default());
            assert!(runtime.diagnostics.is_empty(), "{name}: {:?}", runtime.diagnostics);
        }
    }
}

#[test]
fn selected_native_player_must_support_the_document_features() {
    use mir_engine::package::{
        PLAYER_AUTHORING, PLAYER_GAME_ICON_SLOTS, PLAYER_GOAL_RULE, PLAYER_MAP_FX_CAPABILITY,
        PLAYER_NAMED_INPUT, PLAYER_PLATFORMER_CAPABILITY, PLAYER_RIGIDBODY_CAPABILITY,
        PLAYER_SETTINGS_PANEL, PLAYER_SOUND_CAPABILITY, PLAYER_UI_GROUP_CAPABILITY,
    };

    let inputs = MemoryInputs::load();
    let unmarked = |template: &[u8]| {
        PackagePlan::new(&inputs.legacy.project, Target::native(template))
            .unwrap()
            .build(&inputs, &PackageCache::default(), &Cancellation::default())
    };
    let build = |template: &[u8]| {
        unmarked(
            &[
                template,
                b" ",
                mir_engine::package::PLAYER_PACKAGE_V4.as_bytes(),
            ]
            .concat(),
        )
    };
    let error = build(b"old player").err().unwrap();
    assert!(error.contains("PNG assets"), "{error}");
    let error = build(PLAYER_TEXTURE_CAPABILITY.as_bytes()).err().unwrap();
    assert!(error.contains("PNG game icons"), "{error}");
    let markers = [
        PLAYER_TEXTURE_CAPABILITY,
        PLAYER_GAME_ICON_SLOTS,
        PLAYER_GOAL_RULE,
        PLAYER_NAMED_INPUT,
        PLAYER_AUTHORING,
        PLAYER_MAP_FX_CAPABILITY,
        PLAYER_PLATFORMER_CAPABILITY,
        PLAYER_SOUND_CAPABILITY,
        PLAYER_UI_GROUP_CAPABILITY,
        PLAYER_SETTINGS_PANEL,
        PLAYER_RIGIDBODY_CAPABILITY,
    ]
    .join(" ");
    let (game, report, _) = build(markers.as_bytes()).unwrap();
    // The released version 2 package, upgraded to the current package and schema.
    assert_eq!(game.to_json().unwrap(), inputs.legacy.to_json().unwrap());
    assert_eq!(
        serde_json::to_value(report).unwrap()["target"],
        "native_template"
    );
}

#[test]
fn sounds_named_only_by_component_fields_are_packaged_and_retyping_a_field_rebakes() {
    use mir_engine::{ComponentDefinition, Entity, FieldDefinition};
    let inputs = MemoryInputs::load();
    let mut project = Project::new("Cue".into(), "empty").unwrap();
    project.settings.two_dimensional = true;
    let field =
        |kind: serde_json::Value| -> FieldDefinition { serde_json::from_value(kind).unwrap() };
    project.components.insert(
        "Cue".into(),
        ComponentDefinition {
            fields: BTreeMap::from([(
                "clip".into(),
                field(serde_json::json!({"type": "string", "default": ""})),
            )]),
        },
    );
    let mut entity = Entity::sprite("Bell", [0.; 3], [1.; 3], [1.; 4]);
    entity.components.insert(
        "Cue".into(),
        BTreeMap::from([("clip".into(), serde_json::json!("assets/door.wav"))]),
    );
    project.scene.entities.push(entity);
    let build = |project: &Project, cache: &PackageCache| {
        PackagePlan::new(project, Target::portable(Entry::Export))
            .unwrap()
            .build(&inputs, cache, &Cancellation::default())
            .unwrap()
    };
    let (text, _, cache) = build(&project, &PackageCache::default());
    assert!(text.sounds.is_empty());
    project.components.get_mut("Cue").unwrap().fields.insert(
        "clip".into(),
        field(serde_json::json!({"type": "asset", "asset": "sound"})),
    );
    let (sound, _, _) = build(&project, &cache);
    assert_eq!(sound.sounds.keys().collect::<Vec<_>>(), ["assets/door.wav"]);
    let (clean, _, _) = build(&project, &PackageCache::default());
    assert_eq!(sound.to_json().unwrap(), clean.to_json().unwrap());
}

#[test]
fn textures_selected_only_by_scripts_survive_compilation() {
    let mut inputs = MemoryInputs::load();
    let mut project = Project::new("Runtime texture selection".into(), "empty").unwrap();
    let id = Uuid::from_u128(111);
    project.textures.insert(id, inputs.legacy.project.textures[&id].clone());
    let path = "scripts/textures.rs";
    project.scripts.insert(path.into(), "pub fn on_start(_: &mut Game) {}".into());
    let build = |inputs: &MemoryInputs, cache: &PackageCache| {
        PackagePlan::new(&project, Target::portable(Entry::Export))
            .unwrap()
            .build(inputs, cache, &Cancellation::default())
            .unwrap()
    };
    inputs.guest = Some(wat::parse_str(r#"(module
        (func (export "mir_start") (param f32 f32 f32 i32 i32)))"#).unwrap());
    let (unused, report, cache) = build(&inputs, &PackageCache::default());
    assert!(!unused.project.textures.contains_key(&id));
    assert_eq!(report.unused_textures, [id]);
    inputs.guest = Some(wat::parse_str(r#"(module
        (import "mir_v2" "set_field_texture"
            (func (param i64 i64 i32 i32 i32 i32 i32 i64 i64)))
        (func (export "mir_start") (param f32 f32 f32 i32 i32)))"#).unwrap());
    let (used, report, cache) = build(&inputs, &cache);
    assert!(report.unused_textures.is_empty());
    assert_eq!(used.texture_bytes(id).unwrap(), inputs.legacy.texture_bytes(id).unwrap());
    assert_eq!(build(&inputs, &cache).0.to_json().unwrap(), used.to_json().unwrap());
}

#[test]
fn sheet_regions_follow_used_textures_through_incremental_play_and_export() {
    use mir_engine::{
        Entity,
        texture::{SpriteSheet, TextureRegion},
    };

    let inputs = MemoryInputs::load();
    let mut project = Project::new("Sheet".into(), "empty").unwrap();
    let id = Uuid::from_u128(111);
    let unused = Uuid::from_u128(112);
    for key in [id, unused] {
        project
            .textures
            .insert(key, inputs.legacy.project.textures[&id].clone());
        project.sprite_sheets.insert(
            key,
            SpriteSheet::Grid {
                columns: 2,
                rows: 2,
            },
        );
    }
    let mut sprite = Entity::sprite("Quarter", [0.; 3], [1.; 3], [1.; 4]);
    let visual = sprite.visual.as_mut().unwrap();
    visual.texture = Some(id);
    visual.region = Some(TextureRegion {
        x: 0,
        y: 0,
        width: 8,
        height: 8,
    });
    project.scene.entities.push(sprite);
    let build = |project: &Project, entry, cache: &PackageCache| {
        PackagePlan::new(project, Target::portable(entry))
            .unwrap()
            .build(&inputs, cache, &Cancellation::default())
            .unwrap()
    };
    let (play, _, cache) = build(&project, Entry::Play, &PackageCache::default());
    let (export, report, cache) = build(&project, Entry::Export, &cache);
    assert_eq!(report.unused_textures, [unused]);
    assert_eq!(play.to_json().unwrap(), export.to_json().unwrap());
    assert_eq!(export.project.sprite_sheets.len(), 1);
    assert_eq!(
        export.project.sprite_sheets[&id],
        project.sprite_sheets[&id]
    );

    // Moving a cut changes the scene and package, but the PNG is still reusable.
    let visual = project.scene.entities[0].visual.as_mut().unwrap();
    visual.region.as_mut().unwrap().x = 8;
    let (moved, moved_report, _) = build(&project, Entry::Export, &cache);
    assert_ne!(moved_report.project_sha256, report.project_sha256);
    assert!(moved_report.textures[&id].reused);
    let restored = GamePackage::from_json(&moved.to_json().unwrap()).unwrap();
    assert_eq!(restored.project.scene.entities, project.scene.entities);
    assert_eq!(restored.project.sprite_sheets, export.project.sprite_sheets);
}

#[test]
fn packages_keep_spawnable_prefabs_and_drop_editor_links() {
    use mir_engine::{Entity, Prefab, PrefabLink};
    let inputs = MemoryInputs::load();
    let mut project = Project::new("Prefabs".into(), "empty").unwrap();
    project.settings.two_dimensional = true;
    for (id, max_instances) in [(0xa, 2), (0xb, 0)] {
        let mut node = Entity::sprite("Node", [0.; 3], [1.; 3], [1.; 4]);
        if max_instances != 0 {
            node.sound = Some(mir_engine::Sound2D {
                source: Some("assets/door.wav".into()),
                ..Default::default()
            });
        }
        let id = uuid::Uuid::from_u128(id);
        project.prefabs.insert(
            id,
            Prefab {
                id,
                name: format!("Prefab {max_instances}"),
                max_instances,
                entities: vec![node],
            },
        );
    }
    let source = &project.prefabs[&uuid::Uuid::from_u128(0xb)];
    let mut placed = source.entities[0].clone();
    placed.id = uuid::Uuid::from_u128(0x99);
    placed.prefab = Some(PrefabLink {
        prefab: source.id,
        node: source.entities[0].id,
        overrides: Vec::new(),
    });
    project.scene.entities.push(placed);
    project.validate().unwrap();
    let (game, report, _) = PackagePlan::new(&project, Target::portable(Entry::Export))
        .unwrap()
        .build(&inputs, &PackageCache::default(), &Cancellation::default())
        .unwrap();
    assert_eq!(
        game.project.prefabs.keys().copied().collect::<Vec<_>>(),
        [uuid::Uuid::from_u128(0xa)]
    );
    assert!(
        game.project
            .scene
            .entities
            .iter()
            .all(|e| e.prefab.is_none())
    );
    let mut reopened = GamePackage::from_json(&game.to_json().unwrap()).unwrap();
    assert_eq!(reopened.project.prefabs, game.project.prefabs);
    let path = "assets/door.wav";
    assert_eq!(reopened.sound_bytes(path).unwrap(), inputs.legacy.sound_bytes(path).unwrap());
    assert!(report.sounds[path].scenes.is_empty());
    assert_eq!(report.sounds[path].prefabs, BTreeSet::from([Uuid::from_u128(0xa)]));
    reopened.sounds.remove(path);
    assert!(reopened.validate().unwrap_err().contains("Sound asset count"));
}

/// A memory input set holding `images` as separate PNGs, each drawn by one sprite.
fn atlas_project(images: &[(u32, u32, u32)]) -> (Project, MemoryInputs, Vec<Uuid>) {
    use mir_engine::{Entity, texture::DecodedTexture};
    let mut project = Project::new("Atlas".into(), "empty").unwrap();
    project.settings.two_dimensional = true;
    let mut legacy = GamePackage::new(project.clone());
    let mut ids = Vec::new();
    for (i, &(width, height, seed)) in images.iter().enumerate() {
        // A 64-bit LCG's top byte, so that large images do not compress.
        let mut state = u64::from(seed);
        let rgba = (0..width * height * 4)
            .map(|_| {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                (state >> 56) as u8
            })
            .collect();
        let png = mir_engine::texture::encode_png(&DecodedTexture { width, height, rgba }).unwrap();
        let id = Uuid::from_u128(0xa71a5 + i as u128);
        let asset = TextureAsset::from_png(format!("{i}.png"), &png).unwrap();
        project.textures.insert(id, asset);
        legacy.textures.insert(id, STANDARD.encode(&png));
        let mut sprite = Entity::sprite("Sprite", [i as f32, 0., 0.], [1.; 3], [1.; 4]);
        sprite.visual.as_mut().unwrap().texture = Some(id);
        project.scene.entities.push(sprite);
        ids.push(id);
    }
    legacy.project = project.clone();
    let inputs = MemoryInputs { legacy, guest: None, cancel_on_png: None };
    (project, inputs, ids)
}

#[test]
fn distribution_builds_pack_sprite_images_reproducibly_and_play_keeps_pngs() {
    // The last image repeats the first under another id and file name.
    let (mut project, inputs, ids) =
        atlas_project(&[(3, 2, 1), (4, 3, 2), (5, 4, 3), (6, 2, 4), (3, 2, 1)]);
    let build = |project: &Project, target, cache: &PackageCache| {
        PackagePlan::new(project, target)
            .unwrap()
            .build(&inputs, cache, &Cancellation::default())
            .unwrap()
    };
    let distribution = Target::portable(Entry::Export).with_atlas();
    let (play, play_report, cache) = build(&project, Target::portable(Entry::Play), &PackageCache::default());
    assert!(play.atlas.is_empty() && play_report.atlas.is_none());
    assert_eq!(play.textures.len(), 5);

    let (plain, plain_report, _) = build(&project, Target::portable(Entry::Export), &PackageCache::default());
    let (cold, cold_report, cache) = build(&project, distribution, &cache);
    let record = cold_report.atlas.as_ref().unwrap();
    assert!(!record.reused && record.fallback.is_none());
    assert_eq!(record.packed, ids.iter().copied().collect());
    assert_eq!(cold.atlas.pages.len(), 1);
    assert!(cold.textures.is_empty());
    assert_eq!(cold.atlas.placements[&ids[0]], cold.atlas.placements[&ids[4]]);
    // The project, and so the game id and replays, do not depend on packing.
    assert_eq!(cold_report.project_sha256, plain_report.project_sha256);
    assert_eq!(cold.project, plain.project);
    for id in &ids {
        assert_eq!(cold.texture_rgba(*id).unwrap().rgba, plain.texture_rgba(*id).unwrap().rgba);
    }

    let (warm, warm_report, cache) = build(&project, distribution, &cache);
    assert!(warm_report.atlas.unwrap().reused);
    let (clean, _, _) = build(&project, distribution, &PackageCache::default());
    assert_eq!(warm.to_json().unwrap(), cold.to_json().unwrap());
    assert_eq!(clean.to_json().unwrap(), cold.to_json().unwrap());

    // Drawing one image fewer packs a new set; the stale pages are not reused.
    project.scene.entities.remove(1);
    let (fewer, fewer_report, _) = build(&project, distribution, &cache);
    let record = fewer_report.atlas.unwrap();
    assert!(!record.reused);
    assert!(!record.packed.contains(&ids[1]));
    let (clean, _, _) = build(&project, distribution, &PackageCache::default());
    assert_eq!(fewer.to_json().unwrap(), clean.to_json().unwrap());
}

#[test]
fn pages_over_the_png_budget_keep_separate_pngs_and_say_why() {
    // Two noisy images that fit side by side in neither direction share a page too large
    // to store as one 8 MiB PNG, although each alone fits.
    let (project, inputs, ids) = atlas_project(&[(1100, 1000, 7), (1100, 1000, 8)]);
    let (game, report, _) = PackagePlan::new(&project, Target::portable(Entry::Export).with_atlas())
        .unwrap()
        .build(&inputs, &PackageCache::default(), &Cancellation::default())
        .unwrap();
    let record = report.atlas.unwrap();
    assert!(record.fallback.unwrap().contains("8 MiB"));
    assert!(record.packed.is_empty() && record.pages.is_empty());
    assert!(game.atlas.is_empty());
    assert_eq!(game.textures.keys().copied().collect::<Vec<_>>(), ids);
}
