//! Export through the CLI using SDK catalogs and executable header fixtures.
use mir_engine::{
    Entity, Project, UiKind,
    effects::GraphicsEffect,
    package::{
        NATIVE_BUNDLE_CAPABILITY, PLAYER_AUTHORING, PLAYER_CAMERA_EFFECTS,
        PLAYER_DIRECTOR_SEQUENCES, PLAYER_ENTITY_CAMERA, PLAYER_GAMEPLAY_RULES,
        PLAYER_LIGHT_FIELDS, PLAYER_PACKAGE_V4, PLAYER_PHYSICS_V2, PLAYER_POOL_PLAN,
        PLAYER_RUST_SCRIPTS, PLAYER_UI_GROUP_CAPABILITY, PLAYER_WATER_OPTICS_BLOOM,
        PLAYER_WITHOUT_POST_FILTERS,
    },
};
use mir_project::project::ProjectSession;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

const TARGET: &str = "linux-x64";
const SDK: &str = env!("CARGO_PKG_VERSION");

fn fixture(id: &str, length: usize) -> Vec<u8> {
    let mut bytes = vec![0; 64];
    bytes[..6].copy_from_slice(b"\x7fELF\x02\x01");
    bytes[16] = 3;
    bytes[18] = 62;
    for marker in [
        NATIVE_BUNDLE_CAPABILITY,
        PLAYER_PACKAGE_V4,
        PLAYER_PHYSICS_V2,
        PLAYER_LIGHT_FIELDS,
        PLAYER_POOL_PLAN,
        PLAYER_RUST_SCRIPTS,
        PLAYER_ENTITY_CAMERA,
        PLAYER_CAMERA_EFFECTS,
        PLAYER_AUTHORING,
        PLAYER_DIRECTOR_SEQUENCES,
        PLAYER_GAMEPLAY_RULES,
        PLAYER_UI_GROUP_CAPABILITY,
        PLAYER_WATER_OPTICS_BLOOM,
    ] {
        bytes.extend_from_slice(marker.as_bytes());
    }
    if id == "base" {
        bytes.extend_from_slice(PLAYER_WITHOUT_POST_FILTERS.as_bytes());
    }
    bytes.extend_from_slice(
        format!("MIR_PLAYER_PROFILE_V1({SDK},{TARGET},audio,zero-alloc,{id})").as_bytes(),
    );
    assert!(bytes.len() <= length);
    bytes.resize(length, 0);
    bytes
}

fn player(sdk: &Path, id: &str, length: usize) -> Value {
    let file = if id == "base" {
        "mir-player-base-linux-x64"
    } else {
        "mir-player-linux-x64"
    };
    let bytes = fixture(id, length);
    fs::write(sdk.join(file), &bytes).unwrap();
    let sha256: String = Sha256::digest(&bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    json!({
        "id": id, "file": file, "audio": true, "zero_alloc": true,
        "post_fx": id == "effects", "size": bytes.len(),
        "sha256": sha256,
    })
}

fn manifest(sdk: &Path, players: &[Value]) {
    fs::write(
        sdk.join(format!("player-profiles-{TARGET}.json")),
        serde_json::to_vec(&json!({
            "schema": 1, "target": TARGET, "sdk_version": SDK, "players": players,
        }))
        .unwrap(),
    )
    .unwrap();
}

fn export(mir: &Path, root: &Path, dst: &Path, source: Option<&Path>) -> Output {
    let mut command = Command::new(mir);
    command
        .env_remove("MIR_PLAYER_TEMPLATE")
        .arg("export")
        .arg(root)
        .args(["--target", "linux", "-o"])
        .arg(dst);
    if let Some(path) = source {
        command.arg("--template").arg(path);
    }
    command.output().unwrap()
}

fn stdout(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn edit(root: &Path, change: impl FnOnce(&mut Project)) {
    let mut session = ProjectSession::open(root).unwrap();
    change(&mut session.editor.project);
    session.save().unwrap();
}

fn create(root: &Path) {
    let mut project = Project::new("Profiles".into(), "empty").unwrap();
    project.settings.two_dimensional = true;
    ProjectSession::create(root, project).unwrap();
}

fn output_file(dst: &Path) -> PathBuf {
    let output: Vec<_> = fs::read_dir(dst)
        .unwrap()
        .map(|file| file.unwrap().path())
        .collect();
    assert_eq!(output.len(), 1);
    output[0].clone()
}

#[test]
fn cli_chooses_smallest_compatible_profile_and_preserves_previous_export() {
    let temp = tempfile::tempdir().unwrap();
    let sdk = temp.path().join("player-templates");
    fs::create_dir(&sdk).unwrap();
    let root = temp.path().join("project");
    let dst = temp.path().join("out");
    create(&root);

    let mir = Path::new(env!("CARGO_BIN_EXE_mir"));
    let installed_mir = temp.path().join(mir.file_name().unwrap());
    fs::copy(mir, &installed_mir).unwrap();
    let base = player(&sdk, "base", 512);
    let same_size_effects = player(&sdk, "effects", 512);
    // Manifest order does not decide a tie. Also exercise automatic SDK discovery.
    manifest(&sdk, &[same_size_effects, base.clone()]);
    assert!(
        stdout(export(&installed_mir, &root, &dst.join("tie"), None))
            .contains("Player base (512 bytes)")
    );
    let smaller_effects = player(&sdk, "effects", 480);
    manifest(&sdk, &[base.clone(), smaller_effects]);
    assert!(
        stdout(export(mir, &root, &dst.join("smaller"), Some(&sdk)))
            .contains("Player effects (480 bytes)")
    );

    let effects = player(&sdk, "effects", 768);
    manifest(&sdk, &[effects.clone(), base.clone()]);
    edit(&root, |project| {
        project.scene.name = "Start".into();
        let mut button = Entity::ui_control(UiKind::Button, [0.; 3]);
        button.ui.as_mut().unwrap().toggle_effect = Some(GraphicsEffect::Bloom);
        project.scene.entities.push(button);
    });
    let published = dst.join("bloom");
    let selected = stdout(export(mir, &root, &published, Some(&sdk)));
    assert!(selected.contains("Player effects (768 bytes)"));
    assert!(selected.contains("Skipped player base: Scene 'Start' requires Bloom or FXAA"));
    let path = output_file(&published);
    let previous = fs::read(&path).unwrap();
    let expected = fixture("effects", 768);
    assert!(
        previous
            .windows(expected.len())
            .any(|bytes| bytes == expected)
    );
    let manual = export(
        mir,
        &root,
        &published,
        Some(&sdk.join("mir-player-base-linux-x64")),
    );
    assert!(!manual.status.success());
    assert!(
        String::from_utf8_lossy(&manual.stderr).contains("Scene 'Start' requires Bloom or FXAA")
    );
    manifest(&sdk, &[base.clone()]);
    let unavailable = export(mir, &root, &published, Some(&sdk));
    assert!(!unavailable.status.success());
    assert!(
        String::from_utf8_lossy(&unavailable.stderr).contains("No compatible Linux x64 player")
    );
    assert_eq!(fs::read(&path).unwrap(), previous);

    manifest(&sdk, &[effects.clone(), base.clone()]);
    edit(&root, |project| project.scene.entities.clear());
    assert!(
        stdout(export(mir, &root, &dst.join("removed-button"), Some(&sdk))).contains("Player base")
    );
    edit(&root, |project| {
        let mut forest = Project::new("Forest".into(), "empty").unwrap().scene;
        forest.name = "Forest".into();
        forest.graphics.aa = true;
        project.flow.scenes.push(forest);
    });
    let selected = stdout(export(mir, &root, &dst.join("forest"), Some(&sdk)));
    assert!(selected.contains("Player effects"));
    assert!(selected.contains("Scene 'Forest' requires Bloom or FXAA"));
    edit(&root, |project| project.flow.scenes[0].graphics.aa = false);
    assert!(
        stdout(export(
            mir,
            &root,
            &dst.join("removed-forest-effect"),
            Some(&sdk)
        ))
        .contains("Player base")
    );

    let mut without_zero_alloc = base.clone();
    without_zero_alloc["zero_alloc"] = json!(false);
    manifest(&sdk, &[effects.clone(), without_zero_alloc]);
    let selected = stdout(export(mir, &root, &dst.join("no-zero-alloc"), Some(&sdk)));
    assert!(selected.contains("Player effects") && selected.contains("zero-alloc"));

    let mut tampered = fixture("base", 512);
    tampered[511] ^= 1;
    fs::write(sdk.join("mir-player-base-linux-x64"), tampered).unwrap();
    manifest(&sdk, &[effects, base]);
    let selected = stdout(export(mir, &root, &dst.join("tampered"), Some(&sdk)));
    assert!(selected.contains("Player effects") && selected.contains("size or SHA-256"));
}

#[test]
#[ignore = "requires rustc with the wasm32-unknown-unknown target"]
fn cli_selects_effects_for_a_spawned_prefab_script_until_its_last_reference_is_removed() {
    use mir_engine::{
        Prefab,
        direction::{Action, Cue, Sequence, Trigger},
        gameplay,
    };
    use uuid::Uuid;

    const SCRIPT: &str = "scripts/spawn_filter.rs";
    const TEXT: &str = r#"
use mir_script::prelude::*;

pub fn on_start(game: &mut Game) {
    game.camera_set_effects(EntityId(0x5a77d983_8b1d_40d5_90aa_3b152c881426), 1., [1.; 3], 0);
}
"#;
    let temp = tempfile::tempdir().unwrap();
    let sdk = temp.path().join("player-templates");
    fs::create_dir(&sdk).unwrap();
    let root = temp.path().join("project");
    let dst = temp.path().join("out");
    let profiles = [player(&sdk, "base", 512), player(&sdk, "effects", 768)];
    manifest(&sdk, &profiles);
    create(&root);
    let prefab = Uuid::new_v4();
    edit(&root, |project| {
        let mut camera = Entity::empty("View", [0.; 3]);
        camera.id = Uuid::from_u128(0x5a77d983_8b1d_40d5_90aa_3b152c881426);
        camera.camera = Some(Default::default());
        project.scene.entities.push(camera);
        project.scripts.insert(SCRIPT.into(), TEXT.into());
        let mut entity = Entity::empty("Filter control", [0.; 3]);
        entity.script = Some(SCRIPT.into());
        project.prefabs.insert(
            prefab,
            Prefab {
                id: prefab,
                name: "Filter beacon".into(),
                max_instances: 1,
                entities: vec![entity],
            },
        );
        project.scene.sequences.push(Sequence {
            id: Uuid::new_v4(),
            name: "Start effect after the first frame".into(),
            trigger: Trigger::SceneStarted,
            repeat: false,
            condition: None,
            cues: vec![Cue {
                id: Uuid::new_v4(),
                tick: 2,
                action: Action::Gameplay {
                    command: gameplay::Command::SpawnPrefab {
                        prefab,
                        anchor: None,
                        offset: [0.; 2],
                        rotation: 0.,
                        velocity: [0.; 2],
                    },
                },
            }],
            timing_constraints: Vec::new(),
            clock: Default::default(),
        });
    });
    let mir = Path::new(env!("CARGO_BIN_EXE_mir"));
    let selected = stdout(export(mir, &root, &dst.join("prefab"), Some(&sdk)));
    assert!(selected.contains("Player effects"));
    assert!(selected.contains("Prefab 'Filter beacon' requires camera effects"));
    edit(&root, |project| {
        project.prefabs.get_mut(&prefab).unwrap().entities[0].script = None
    });
    assert!(
        stdout(export(mir, &root, &dst.join("detached-script"), Some(&sdk)))
            .contains("Player base")
    );
    assert_eq!(fs::read_to_string(root.join(SCRIPT)).unwrap(), TEXT);
}
