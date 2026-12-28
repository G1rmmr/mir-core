#![cfg(target_os = "macos")]

use mir_engine::{Project, package::GamePackage};
use std::{fs, process::Command};

#[test]
fn unavailable_capture_backend_fails_before_appkit_startup() {
    let dir = tempfile::tempdir().unwrap();
    let project = Project::new("Capture".into(), "empty").unwrap();
    let game = GamePackage::new(project).to_json().unwrap();
    fs::write(dir.path().join("game.json"), game).unwrap();
    fs::write(
        dir.path().join("input.json"),
        r#"[{"ticks":1,"move_x":0,"move_y":0,"jump":false}]"#,
    )
    .unwrap();

    // DX12 is unavailable on macOS, including on machines with a Metal GPU.
    let output = Command::new(env!("CARGO_BIN_EXE_mir-player"))
        .current_dir(dir.path())
        .args([
            "game.json",
            "--graphics-api",
            "dx12",
            "--profile-inputs",
            "input.json",
            "--replay-ticks",
            "1",
            "--capture-tick",
            "1",
            "result.png",
        ])
        .output()
        .unwrap();
    let message = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(
        message.contains("Capture unavailable before window creation"),
        "{message}"
    );
    assert!(message.contains("DX12"), "{message}");
    assert!(!dir.path().join("result.png").exists());
}
