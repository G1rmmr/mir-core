use super::*;
use crate::assets::add_png;
use mir_engine::{
    Entity,
    animation::{AnimationAsset, AnimationSet},
    authoring::{FrameClip, FrameExposure},
};
use uuid::Uuid;

fn held_frame(name: &str, png: Uuid) -> AnimationSet {
    AnimationSet::new(
        name.into(),
        Some(FrameClip {
            exposures_v1: vec![FrameExposure::new(png, 3, [1, 1])],
            ..FrameClip::default()
        }),
        None,
    )
}

#[test]
fn hold_edit_rebakes_linked_scenes_and_reuses_the_other_scene_and_assets() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let mut project = Project::new("Incremental".into(), "empty").unwrap();
    let a = add_png(root, &mut project, "A.png", [240, 90, 30, 200]);
    let b = add_png(root, &mut project, "B.png", [30, 160, 240, 200]);
    let shared_id = Uuid::new_v4();
    let mut linked = Entity::sprite("Main", [0.; 3], [1.; 3], [1.; 4]);
    linked.animation_asset = Some(shared_id);
    project.scene.entities.push(linked);
    let main_id = project.scene.id;

    let mut second = project.scene.clone();
    second.id = Uuid::new_v4();
    second.name = "Also linked".into();
    second.entities[0].id = Uuid::new_v4();
    let second_id = second.id;
    let mut independent = second.clone();
    independent.id = Uuid::new_v4();
    independent.name = "Independent".into();
    independent.entities[0].id = Uuid::new_v4();
    independent.entities[0].animation_asset = None;
    independent.entities[0].animation_set = Some(held_frame("Other clip", b));
    let independent_id = independent.id;
    project.flow.scenes = vec![second, independent];
    project.flow.start = Some(main_id);
    project.animation_assets.insert(
        shared_id,
        AnimationAsset {
            name: "Shared".into(),
            set: held_frame("Shared hold", a),
        },
    );

    let mut cache = PackageCache::default();
    let (_, baseline) = PackagePlan::new(&project, Entry::Play)
        .unwrap()
        .build_with_cache(root, &mut cache)
        .unwrap();
    let base_report = serde_json::to_value(baseline).unwrap();
    project
        .animation_assets
        .get_mut(&shared_id)
        .unwrap()
        .set
        .states[0]
        .clip
        .exposures_v1[0]
        .ticks = 4;

    let bad_path = root.join(project.textures[&b].path());
    let png = std::fs::read(&bad_path).unwrap();
    std::fs::write(&bad_path, b"damaged").unwrap();
    assert!(
        PackagePlan::new(&project, Entry::Export)
            .unwrap()
            .build_with_cache(root, &mut cache)
            .is_err()
    );
    std::fs::write(&bad_path, png).unwrap();

    let (warm, report) = PackagePlan::new(&project, Entry::Export)
        .unwrap()
        .build_with_cache(root, &mut cache)
        .unwrap();
    let (cold, clean_report) = PackagePlan::new(&project, Entry::Export)
        .unwrap()
        .build_with_cache(root, &mut PackageCache::default())
        .unwrap();
    assert_eq!(warm.to_json().unwrap(), cold.to_json().unwrap());
    let new_report = serde_json::to_value(report).unwrap();
    let clean_report = serde_json::to_value(clean_report).unwrap();
    assert_eq!(new_report["project_sha256"], clean_report["project_sha256"]);
    assert_eq!(new_report["textures"][a.to_string()]["reused"], true);
    assert_eq!(new_report["textures"][b.to_string()]["reused"], true);

    for (id, reused) in [(main_id, false), (second_id, false), (independent_id, true)] {
        let id = id.to_string();
        let previous = &base_report["scene_builds"][id.as_str()];
        let current = &new_report["scene_builds"][id.as_str()];
        assert_eq!(current["reused"].as_bool(), Some(reused), "{id}");
        assert_eq!(current["input_sha256"] == previous["input_sha256"], reused);
        let clip = current["clip_keys"][0].as_str().unwrap();
        assert_eq!(
            new_report["clip_builds"][clip]["reused"].as_bool(),
            Some(reused)
        );
    }
}

#[test]
fn a_damaged_source_does_not_replace_the_saved_export() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("source");
    let mut project = Project::new("Build parity".into(), "empty").unwrap();
    let id = add_png(&root, &mut project, "original.png", [33, 55, 88, 255]);
    let mut sprite = Entity::sprite("Texture", [0.; 3], [1.; 3], [1.; 4]);
    sprite.visual.as_mut().unwrap().texture = Some(id);
    project.scene.entities.push(sprite);
    let output = temp.path().join("game.json");
    crate::export::game_json_to(&project, &root, &output).unwrap();
    let last_success = std::fs::read(&output).unwrap();

    std::fs::write(root.join(project.textures[&id].path()), b"damaged source").unwrap();
    let error = crate::export::game_json_to(&project, &root, &output).unwrap_err();
    assert!(error.contains("damaged"), "{error}");
    assert_eq!(std::fs::read(&output).unwrap(), last_success);
}

#[test]
#[ignore = "requires rustc with the wasm32-unknown-unknown target"]
fn rust_sdk_and_module_cache_reuses_only_unchanged_build_inputs() {
    use mir_engine::runtime::{Input, Runtime, checkpoint::state_hash};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut project = Project::new("Wasm cache".into(), "empty").unwrap();
    let a = "scripts/ship.rs";
    let b = "scripts/other.rs";
    let ship = "use mir_script::prelude::*; pub fn on_fixed_update(game: &mut Game) { game.move_by(1.0, 0.0, 0.0); }";
    let other = "use mir_script::prelude::*; pub fn on_fixed_update(game: &mut Game) { game.move_by(0.0, 1.0, 0.0); }";
    project.scripts.insert(a.into(), ship.into());
    project.scripts.insert(b.into(), other.into());
    let png = add_png(root, &mut project, "Before.png", [20, 20, 20, 255]);
    let mut entity = Entity::sprite("Ship", [0.; 3], [1.; 3], [1.; 4]);
    entity.script = Some(a.into());
    entity.visual.as_mut().unwrap().texture = Some(png);
    project.scene.entities.push(entity);
    let mut entity = Entity::sprite("Other", [1.; 3], [1.; 3], [1.; 4]);
    entity.script = Some(b.into());
    project.scene.entities.push(entity);
    let build = |document: &Project| {
        let start = std::time::Instant::now();
        let (game, report) = PackagePlan::new(document, Entry::Export).unwrap()
            // Simulate independent CLI invocations, including an empty scene/PNG cache.
            .build_with_cache(root, &mut PackageCache::default()).unwrap();
        let report = serde_json::to_value(report).unwrap();
        eprintln!("Wasm build {:?} ({}ms)", report["rust_build"], start.elapsed().as_millis());
        (game, report)
    };
    let (cold, report) = build(&project);
    assert_eq!(report["rust_build"]["rustc_invocations"], 3);
    let (warm, report) = build(&project);
    assert_eq!(report["rust_build"]["rustc_invocations"], 0);
    assert_eq!(cold.to_json().unwrap(), warm.to_json().unwrap());

    let png = add_png(root, &mut project, "After.png", [20, 30, 20, 255]);
    project.scene.entities[0].visual.as_mut().unwrap().texture = Some(png);
    let (_, report) = build(&project);
    assert_eq!(report["rust_build"]["rustc_invocations"], 0);

    project.scripts.insert(a.into(), ship.replace("1.0", "2.0"));
    let (incremental, report) = build(&project);
    assert_eq!(report["rust_build"]["rustc_invocations"], 1);
    assert_eq!(report["rust_build"]["sdk_reused"], true);
    assert_eq!(report["guests"][a]["reused"], false);
    assert_eq!(report["guests"][b]["reused"], true);

    // A rejected script must not publish the earlier successful module from this request.
    let mut failed = project.clone();
    failed.scripts.insert(a.into(), ship.replace("1.0", "3.0"));
    failed.scripts.insert(b.into(), "use mir_script::prelude::*; pub fn on_fixed_update(_: &mut Game) { unknown(); }".into());
    assert!(PackagePlan::new(&failed, Entry::Export).unwrap().build(root).is_err());
    let (_, report) = build(&project);
    assert_eq!(report["rust_build"]["rustc_invocations"], 0);

    let cancellation = Cancellation::default();
    cancellation.cancel();
    assert!(PackagePlan::new(&failed, Entry::Export).unwrap()
        .build_with_cancellation(root, &cancellation).is_err());
    let (_, report) = build(&project);
    assert_eq!(report["rust_build"]["rustc_invocations"], 0);

    // Corrupt only the cached ship. Its module is rebuilt, not the SDK or other script.
    let script_slots = std::fs::read_dir(root.join(".mir/cache/rust-v1")).unwrap()
        .collect::<Result<Vec<_>, _>>().unwrap();
    let slot = script_slots.iter().find(|e| {
        let bytes = std::fs::read(e.path()).unwrap();
        bytes.get(128..).is_some_and(|payload| {
            use base64::{Engine as _, engine::general_purpose::STANDARD};
            STANDARD.encode(payload) == incremental.project.rust_modules[a]
        }) && e.file_name() != "sdk"
    }).unwrap();
    std::fs::write(slot.path(), b"interrupted write").unwrap();
    let (restored, report) = build(&project);
    assert_eq!(report["rust_build"]["rustc_invocations"], 1);
    assert_eq!(incremental.to_json().unwrap(), restored.to_json().unwrap());

    // Cold rebuild of identical authored data and replay must remain deterministic.
    std::fs::remove_dir_all(root.join(".mir/cache/rust-v1")).unwrap();
    let (full, report) = build(&project);
    assert_eq!(report["rust_build"]["rustc_invocations"], 3);
    assert_eq!(incremental.to_json().unwrap(), full.to_json().unwrap());
    let replay_hash = |game: &GamePackage| {
        let mut runtime = Runtime::new(&game.project).unwrap();
        for _ in 0..240 { runtime.step(1. / 60., Input::default()); }
        state_hash(&runtime).unwrap()
    };
    assert_eq!(replay_hash(&incremental), replay_hash(&full));
}

#[test]
fn development_png_alias_is_transactional_and_does_not_change_export() {
    use mir_engine::texture::{DecodedTexture, encode_png};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let mut project = Project::new("Preview".into(), "starter-2d").unwrap();
    let id = add_png(root, &mut project, "sprite.png", [255, 0, 0, 255]);
    project.scene.entities[0].visual.as_mut().unwrap().texture = Some(id);
    let original = project.textures[&id].clone();
    let alias = root.join(format!("assets/dev/{id}.png"));
    std::fs::create_dir_all(alias.parent().unwrap()).unwrap();
    let mut cache = PackageCache::default();
    let (baseline, _) = build_development_with_cache(&project, root, &mut cache).unwrap();
    let bytes = encode_png(&DecodedTexture { width: 1, height: 1, rgba: vec![0, 255, 0, 255] }).unwrap();
    std::fs::write(&alias, &bytes).unwrap();
    let (updated, _) = build_development_with_cache(&project, root, &mut cache).unwrap();
    assert_eq!(updated.texture_rgba(id).unwrap().rgba, vec![0, 255, 0, 255]);
    assert_ne!(updated.project.textures[&id].sha256, original.sha256);
    assert_eq!(project.textures[&id], original);
    let (export, _) = PackagePlan::new(&project, Entry::Export).unwrap().build(root).unwrap();
    assert_eq!(export.texture_bytes(id).unwrap(), baseline.texture_bytes(id).unwrap());
    std::fs::write(&alias, b"broken").unwrap();
    assert!(build_development_with_cache(&project, root, &mut cache).is_err());
    std::fs::remove_file(&alias).unwrap();
    let (restored, _) = build_development_with_cache(&project, root, &mut cache).unwrap();
    assert_eq!(restored.texture_bytes(id).unwrap(), baseline.texture_bytes(id).unwrap());
}
