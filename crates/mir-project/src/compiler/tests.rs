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
