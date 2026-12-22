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
        Some(fs::metadata(output).unwrap().len())
    );
    assert_eq!(report["portable_package_bytes"]["limit"], 64 * 1024 * 1024);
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
    assert!(String::from_utf8_lossy(&text.stdout).contains("portable_package_bytes"));
}
