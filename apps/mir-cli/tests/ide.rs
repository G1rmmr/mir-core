//! External CLI coverage of the editor-less development path.
use serde_json::Value;
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn mir(root: &Path, command: &str, switches: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_mir"))
        .arg(command)
        .arg(root)
        .args(switches)
        .output()
        .unwrap()
}
fn new(root: &Path) {
    let output = mir(root, "new", &["--name", "QA", "--template", "empty"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
fn check(root: &Path, ok: bool) -> Value {
    let output = mir(root, "check", &["--json"]);
    assert_eq!(output.status.success(), ok, "{output:?}");
    let data: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(data["ok"], ok);
    data
}
fn attach_script(root: &Path, path: &str, source: &str) -> uuid::Uuid {
    use mir_project::project::ProjectSession;
    let mut session = ProjectSession::open(root).unwrap();
    let entity = mir_engine::Entity::empty("Actor", [0.; 3]);
    let id = entity.id;
    let mut project = session.editor.project.clone();
    let mut entity = entity;
    entity.script = Some(path.into());
    project.scene.entities.push(entity);
    project.scripts.insert(path.into(), source.into());
    // A fresh test project may use the same normal document writer as
    // authoring; save the real source and typed scene.
    let mut next = session.editor.clone();
    next.record_file_edit(uuid::Uuid::new_v4(), project)
        .unwrap();
    session.commit_editor(next).unwrap();
    session.save().unwrap();
    id
}

#[test]
fn ide_uses_actual_sdk_and_preserves_existing_configuration() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("프로젝트");
    new(&root);
    attach_script(
        &root,
        "scripts/배우.rs",
        "use mir_script::prelude::*;\npub fn on_fixed_update(_: &mut Game) {}",
    );
    let output = mir(&root, "ide", &[]);
    assert!(output.status.success(), "{output:?}");
    let actual: Value =
        serde_json::from_slice(&fs::read(root.join("rust-project.json")).unwrap()).unwrap();
    let sdk = &actual["crates"][0];
    assert_eq!(sdk["target"], "wasm32-unknown-unknown");
    assert_eq!(
        fs::read_to_string(sdk["root_module"].as_str().unwrap()).unwrap(),
        mir_project::rust_scripts::SDK_SOURCE
    );
    assert_eq!(actual["crates"][1]["deps"][0]["name"], "mir_script");
    assert!(
        actual["crates"][1]["root_module"]
            .as_str()
            .unwrap()
            .ends_with("배우.rs")
    );
    let original = fs::read(root.join("rust-project.json")).unwrap();
    assert!(mir(&root, "ide", &[]).status.success());
    assert_eq!(fs::read(root.join("rust-project.json")).unwrap(), original);
    fs::write(root.join("rust-project.json"), b"user configuration").unwrap();
    let output = mir(&root, "ide", &[]);
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("Preserved existing"));
    assert!(Path::new(stdout.lines().last().unwrap()).is_file());
    assert_eq!(
        fs::read(root.join("rust-project.json")).unwrap(),
        b"user configuration"
    );
}

#[test]
fn json_manifest_scene_and_uuid_reference_diagnostics() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("data");
    new(&root);
    check(&root, true);
    let manifest = root.join("mir.project.toml");
    let original = fs::read_to_string(&manifest).unwrap();
    fs::write(&manifest, format!("unexpected_field = 3\n{original}")).unwrap();
    let result = check(&root, false);
    assert_eq!(result["diagnostics"][0]["code"], "toml_schema");
    assert_eq!(result["diagnostics"][0]["line"], 1);
    fs::write(&manifest, original).unwrap();
    let scene = root.join("scenes/main.mirscene");
    let original = fs::read_to_string(&scene).unwrap();
    let mut data: Value = serde_json::from_str(&original).unwrap();
    data["unexpected_field"] = 3.into();
    fs::write(&scene, serde_json::to_vec_pretty(&data).unwrap()).unwrap();
    let result = check(&root, false);
    assert_eq!(result["diagnostics"][0]["file"], "scenes/main.mirscene");
    assert_eq!(result["diagnostics"][0]["code"], "json_schema");
    let mut data: Value = serde_json::from_str(&original).unwrap();
    let actor = mir_engine::Entity::empty("Actor", [0.; 3]);
    let mut malformed = serde_json::to_value(&actor).unwrap();
    malformed["bogus_component"] = 3.into();
    data["entities"] = serde_json::json!([malformed]);
    fs::write(&scene, serde_json::to_vec_pretty(&data).unwrap()).unwrap();
    let result = check(&root, false);
    assert_eq!(result["diagnostics"][0]["entity"], actor.id.to_string());
    let mut data: Value = serde_json::from_str(&original).unwrap();
    let mut actor = mir_engine::Entity::empty("Actor", [0.; 3]);
    actor.parent = Some(uuid::Uuid::new_v4());
    data["entities"] = serde_json::json!([actor]);
    fs::write(&scene, serde_json::to_vec_pretty(&data).unwrap()).unwrap();
    let result = check(&root, false);
    let reference = result["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["code"] == "unknown_entity_reference")
        .unwrap();
    assert_eq!(reference["entity"], actor.id.to_string());
}

#[test]
#[ignore = "requires rustc with the wasm32-unknown-unknown target"]
fn json_rustc_diagnostics_use_original_unicode_filename_and_range() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("한글");
    new(&root);
    let id = attach_script(
        &root,
        "scripts/배우.rs",
        "use mir_script::prelude::*;\npub fn on_fixed_update(_: &mut Game) {\n    let _: u32 = \"잘못된 값\";\n}",
    );
    let data = check(&root, false);
    let diag = data["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["code"] == "E0308")
        .unwrap();
    assert_eq!(diag["file"], "scripts/배우.rs");
    assert_eq!(diag["line"], 3);
    assert_eq!(diag["column"], 18);
    assert_eq!(diag["entity"], id.to_string());
    let text = mir(&root, "check", &[]);
    assert!(!text.status.success());
    assert!(String::from_utf8_lossy(&text.stderr).contains("scripts/배우.rs"));
    fs::write(
        root.join("scripts/배우.rs"),
        "use mir_script::prelude::*;\npub fn on_fixed_update(_: &mut Game) {\n    let x = ;\n}",
    )
    .unwrap();
    let data = check(&root, false);
    assert_eq!(data["diagnostics"][0]["code"], "rust_syntax");
    assert_eq!(data["diagnostics"][0]["line"], 3);
}
