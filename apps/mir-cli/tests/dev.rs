#![cfg(unix)]
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}
fn wait_for(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !condition() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for development session"
        );
        thread::sleep(Duration::from_millis(50));
    }
}
fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}
#[test]
fn dev_keeps_successful_generation_on_failure_recovers_and_unlocks() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("game");
    let player = temp.path().join("player.sh");
    let signal = temp.path().join("stop");
    let marker = temp.path().join("directory");
    let log = temp.path().join("dev.log");
    let exe = env!("CARGO_BIN_EXE_mir");
    assert!(
        Command::new(exe)
            .arg("new")
            .arg(&project)
            .args(["--name", "Original", "--template", "empty"])
            .status()
            .unwrap()
            .success()
    );
    // The fake player verifies the coordinator/publication protocol without native GPU
    // or UI. It exits when the parent dies or the test asks it to close.
    fs::write(
        &player,
        r#"#!/bin/sh
printf '%s' "$3" > "$MIR_TEST_DIRECTORY"
while [ ! -e "$MIR_TEST_STOP" ] && [ -d "$3" ] && kill -0 "$PPID" 2>/dev/null; do
  cat "$3/generation" > "$3/ack"
  sleep 0.05
done
"#,
    )
    .unwrap();
    fs::set_permissions(&player, fs::Permissions::from_mode(0o700)).unwrap();
    let mut dev = Process(
        Command::new(exe)
            .arg("dev")
            .arg(&project)
            .arg("--player")
            .arg(&player)
            .env("MIR_TEST_DIRECTORY", &marker)
            .env("MIR_TEST_STOP", &signal)
            .stdout(Stdio::null())
            .stderr(fs::File::create(&log).unwrap())
            .spawn()
            .unwrap(),
    );
    wait_for(|| !read(&marker).is_empty());
    let session = std::path::PathBuf::from(read(&marker));
    wait_for(|| read(&session.join("generation")) == "1");
    assert!(
        !Command::new(exe)
            .arg("check")
            .arg(&project)
            .output()
            .unwrap()
            .status
            .success()
    );
    let manifest = project.join("mir.project.toml");
    let original = read(&manifest);
    fs::write(&manifest, "invalid [").unwrap();
    wait_for(|| read(&log).contains("retaining last successful game"));
    assert_eq!(read(&session.join("generation")), "1");
    let changed = original.replace("Original", "Changed");
    assert_ne!(changed, original);
    fs::write(&manifest, changed).unwrap();
    wait_for(|| read(&session.join("generation")) == "2");
    assert!(read(&session.join("game-2.json")).contains("Changed"));
    fs::write(&signal, "").unwrap();
    wait_for(|| dev.0.try_wait().unwrap().is_some());
    assert!(dev.0.wait().unwrap().success());
    assert!(!session.exists());
    assert!(
        Command::new(exe)
            .arg("check")
            .arg(&project)
            .output()
            .unwrap()
            .status
            .success()
    );
}
