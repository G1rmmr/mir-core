//! Exercise the maintenance command as an ordinary player process, without a window.
use mir_engine::{
    Project,
    package::{GamePackage, RuntimeLayout},
    runtime::{Runtime, checkpoint::{self, Trace}},
};
use std::{fs, process::Command};

#[test]
fn migrated_checkpoint_import_command_is_headless_and_never_replaces() {
    let temp = tempfile::tempdir().unwrap();
    let mut old = Project::new("Import command".into(), "empty").unwrap();
    old.settings.editor_grid_2d = Some(2.);
    let new = RuntimeLayout::CanonicalV1.project(&old).unwrap();
    let source = checkpoint::encode(&checkpoint::game_id(&old).unwrap(), 4,
        &Trace::default(), &Runtime::new(&old).unwrap()).unwrap();
    let bytes = checkpoint::migrate_layout_checkpoint(&old, &new, &source).unwrap();
    let package = temp.path().join("game.json");
    let detached = temp.path().join("copy.json");
    let destination = temp.path().join("empty slot");
    fs::write(&package, GamePackage::new(new.clone()).to_json().unwrap()).unwrap();
    fs::write(&detached, &bytes).unwrap();
    let run = || Command::new(env!("CARGO_BIN_EXE_mir-player"))
        .arg(&package).arg("--import-checkpoint").arg(&detached)
        .arg("--checkpoint-dir").arg(&destination).output().unwrap();
    let result = run();
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    let installed = destination.join("checkpoint-a.json");
    let restored = fs::read(&installed).unwrap();
    assert_eq!(restored, bytes);
    assert_eq!(checkpoint::restore(&new, &checkpoint::game_id(&new).unwrap(), &restored).unwrap().0, 4);
    assert!(!run().status.success());
    assert_eq!(fs::read(&installed).unwrap(), bytes);
    assert_eq!(fs::read(&detached).unwrap(), bytes);
    assert!(!destination.join("checkpoint-b.json").exists());
}
