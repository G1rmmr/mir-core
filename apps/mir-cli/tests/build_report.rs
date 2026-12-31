use std::{fs, process::Command};

#[test]
fn portable_report_matches_published_bytes_and_limits() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("game");
    let output = temp.path().join("game.json");
    assert!(
        Command::new(env!("CARGO_BIN_EXE_mir"))
            .arg("new")
            .arg(&project)
            .args(["--template", "empty"])
            .status()
            .unwrap()
            .success()
    );
    let result = Command::new(env!("CARGO_BIN_EXE_mir"))
        .arg("build")
        .arg(&project)
        .arg("-o")
        .arg(&output)
        .args(["--report", "--json"])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(
        report["portable_package_bytes"]["used"].as_u64(),
        Some(fs::metadata(&output).unwrap().len())
    );
    let document_limit = 8 * 1024 * 1024;
    assert_eq!(report["portable_package_bytes"]["limit"], document_limit);
    // Even an empty game now carries a deployment plan outside the source document.
    let bytes = fs::read(&output).unwrap();
    let game = mir_engine::package::GamePackage::from_json(&bytes).unwrap();
    assert!(game.pool_plan().is_some());
    let document = serde_json::to_vec(&game.project).unwrap().len() as u64;
    assert_eq!(
        report["budgets"]["project_document_bytes"],
        serde_json::json!({
            "used": document, "limit": document_limit, "remaining": document_limit - document
        })
    );
    assert!(document < bytes.len() as u64);
    assert_eq!(
        report["budgets"]["embedded_png_bytes"]["limit"],
        32 * 1024 * 1024
    );
    assert_eq!(
        report["budgets"]["authored_texture_pixels"]["limit"],
        16 * 1024 * 1024
    );
    assert_eq!(
        report["budgets"]["largest_scene_entities"]["limit"],
        report["budgets"]["default_entity_capacity"]
    );
    assert!(report["scene_builds"].is_object());
    let text = Command::new(env!("CARGO_BIN_EXE_mir"))
        .arg("build")
        .arg(&project)
        .args(["--report"])
        .output()
        .unwrap();
    assert!(
        text.status.success(),
        "{}",
        String::from_utf8_lossy(&text.stderr)
    );
    let text = String::from_utf8_lossy(&text.stdout);
    assert!(
        text.lines().any(
            |line| line.starts_with("project_document_bytes: ") && line.contains(" / 8388608 ")
        )
    );
    assert!(
        text.lines().any(
            |line| line.starts_with("portable_package_bytes: ") && line.contains(" / 8388608 ")
        )
    );
}

#[test]
fn asset_package_reports_both_document_and_output_limits() {
    use mir_engine::{
        Entity, Project,
        texture::{DecodedTexture, encode_png},
    };
    use mir_project::{assets::stage_texture, project::ProjectSession};

    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("game");
    let mut session = ProjectSession::create(
        &project,
        Project::new("With texture".into(), "empty").unwrap(),
    )
    .unwrap();
    let png = encode_png(&DecodedTexture {
        width: 1,
        height: 1,
        rgba: vec![20, 40, 60, 255],
    })
    .unwrap();
    let (id, texture) = stage_texture(&session, "sprite.png", &png).unwrap();
    let document = &mut session.editor.project;
    document.textures.insert(id, texture);
    let mut entity = Entity::sprite("Sprite", [0.; 3], [1.; 3], [1.; 4]);
    entity.visual.as_mut().unwrap().texture = Some(id);
    document.scene.entities.push(entity);
    session.save().unwrap();
    drop(session);

    let output = temp.path().join("game.json");
    let result = Command::new(env!("CARGO_BIN_EXE_mir"))
        .arg("build")
        .arg(&project)
        .arg("-o")
        .arg(&output)
        .args(["--report", "--json"])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    let bytes = fs::read(output).unwrap();
    let game = mir_engine::package::GamePackage::from_json(&bytes).unwrap();
    let document_size = serde_json::to_vec(&game.project).unwrap().len();
    assert!(!game.textures.is_empty() || !game.atlas.placements.is_empty());
    assert_eq!(
        report["budgets"]["project_document_bytes"]["limit"],
        8 * 1024 * 1024
    );
    assert_eq!(
        report["budgets"]["project_document_bytes"]["used"],
        document_size
    );
    assert_eq!(report["portable_package_bytes"]["limit"], 64 * 1024 * 1024);
    assert_eq!(report["portable_package_bytes"]["used"], bytes.len());
}
