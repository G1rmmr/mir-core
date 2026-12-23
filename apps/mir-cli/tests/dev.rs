use std::{
    fs,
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
    let player = temp
        .path()
        .join(format!("player{}", std::env::consts::EXE_SUFFIX));
    let player_source = temp.path().join("player.rs");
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
    // A native, portable fixture exercises the same process/argument/publication
    // protocol on Windows, macOS and Linux without depending on a shell or GPU.
    fs::write(
        &player_source,
        r#"use std::{env, fs, path::PathBuf, thread, time::{Duration, Instant}};
fn main() {
    let session = PathBuf::from(env::args_os().nth(3).unwrap());
    let marker = PathBuf::from(env::var_os("MIR_TEST_DIRECTORY").unwrap());
    let stop = PathBuf::from(env::var_os("MIR_TEST_STOP").unwrap());
    fs::write(marker, session.to_str().unwrap()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(45);
    while !stop.exists() && session.is_dir() && Instant::now() < deadline {
        if let Ok(generation) = fs::read(session.join("generation")) {
            let _ = fs::write(session.join("ack"), generation);
        }
        thread::sleep(Duration::from_millis(50));
    }
}
"#,
    )
    .unwrap();
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    assert!(
        Command::new(rustc)
            .args(["--edition=2021", "--crate-name", "dev_player_fixture"])
            .arg(&player_source)
            .arg("-o")
            .arg(&player)
            .status()
            .unwrap()
            .success()
    );
    let start = || {
        Process(
            Command::new(exe)
                .arg("dev")
                .arg(&project)
                .arg("--player")
                .arg(&player)
                .env("MIR_TEST_DIRECTORY", &marker)
                .env("MIR_TEST_STOP", &signal)
                .env("TMPDIR", temp.path())
                .env("TEMP", temp.path())
                .env("TMP", temp.path())
                .stdout(Stdio::null())
                .stderr(fs::File::create(&log).unwrap())
                .spawn()
                .unwrap(),
        )
    };
    let mut dev = start();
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

    fs::remove_file(&marker).unwrap();
    fs::remove_file(&signal).unwrap();
    let mut dev = start();
    wait_for(|| !read(&marker).is_empty());
    let session = std::path::PathBuf::from(read(&marker));
    wait_for(|| session.join("game-1.json").is_file());
    dev.0.kill().unwrap();
    assert!(!dev.0.wait().unwrap().success());
    wait_for(|| !session.exists());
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
