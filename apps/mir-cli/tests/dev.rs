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
    // Put a real logical PNG in the saved project before starting the watcher.
    let texture_id = {
        use mir_engine::texture::{DecodedTexture, encode_png};
        let mut session = mir_project::project::ProjectSession::open(&project).unwrap();
        let bytes = encode_png(&DecodedTexture { width: 1, height: 1, rgba: vec![255, 0, 0, 255] }).unwrap();
        let (id, asset) = mir_project::assets::stage_texture(&session, "sprite.png", &bytes).unwrap();
        let mut next = session.editor.clone();
        let mut document = next.project.clone();
        let mut sprite = mir_engine::Entity::sprite("Sprite", [0.; 3], [1.; 3], [1.; 4]);
        sprite.visual.as_mut().unwrap().texture = Some(id);
        document.textures.insert(id, asset);
        document.scene.entities.push(sprite);
        next.record_file_edit(uuid::Uuid::new_v4(), document).unwrap();
        session.commit_editor(next).unwrap();
        session.save().unwrap();
        id
    };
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
    // Direct PNG edits use the same published generation protocol as document saves.
    let alias = project.join(format!("assets/dev/{texture_id}.png"));
    fs::create_dir_all(alias.parent().unwrap()).unwrap();
    let bytes = mir_engine::texture::encode_png(&mir_engine::texture::DecodedTexture {
        width: 1, height: 1, rgba: vec![0, 255, 0, 255],
    }).unwrap();
    fs::write(&alias, bytes).unwrap();
    wait_for(|| read(&session.join("generation")) == "3");
    let package = mir_engine::package::GamePackage::from_json(&fs::read(session.join("game-3.json")).unwrap()).unwrap();
    assert_eq!(package.texture_rgba(texture_id).unwrap().rgba, vec![0, 255, 0, 255]);
    fs::write(&alias, b"bad PNG").unwrap();
    wait_for(|| read(&log).contains("build failed; retaining last successful game"));
    assert_eq!(read(&session.join("generation")), "3");
    fs::remove_file(&alias).unwrap();
    wait_for(|| read(&session.join("generation")) == "4");
    let restored = mir_engine::package::GamePackage::from_json(&fs::read(session.join("game-4.json")).unwrap()).unwrap();
    assert_eq!(restored.texture_rgba(texture_id).unwrap().rgba, vec![255, 0, 0, 255]);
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

#[test]
fn web_publishes_only_stable_exports() {
    use std::io::{Read, Write};
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("game");
    let log = tmp.path().join("dev.log");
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
    fs::write(tmp.path().join("mir_web_runtime.js"), "export default 0;").unwrap();
    fs::write(
        tmp.path().join("mir_web_runtime_bg.wasm"),
        b"\0asm\x01\0\0\0",
    )
    .unwrap();
    let mut process = Process(
        Command::new(exe)
            .arg("dev")
            .arg(&project)
            .args(["--web", "--runtime"])
            .arg(tmp.path())
            .stderr(fs::File::create(&log).unwrap())
            .spawn()
            .unwrap(),
    );
    // A sandbox can prohibit even loopback. In that case require the CLI to
    // reject startup explicitly. The socket-free handler test still runs.
    let denied = matches!(
        std::net::TcpListener::bind(("127.0.0.1", 0)),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied
    );
    let mut wait_web = |message: &str| {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let status = process.0.try_wait().unwrap();
            let output = read(&log);
            if let Some(status) = status {
                assert!(
                    denied
                        && !status.success()
                        && output.contains("Cannot bind web preview to 127.0.0.1:"),
                    "web preview exited ({status}) waiting for {message}: {output}"
                );
                return;
            }
            if !denied && output.contains(message) {
                return;
            }
            assert!(Instant::now() < deadline, "waiting for {message}: {output}");
            thread::sleep(Duration::from_millis(50));
        }
    };
    wait_web("web generation 1;");
    if denied {
        return;
    }
    let host = read(&log)
        .split("http://")
        .nth(1)
        .unwrap()
        .split('/')
        .next()
        .unwrap()
        .to_owned();
    assert!(host.starts_with("127.0.0.1:"));
    let get = |path: &str| {
        let mut s = std::net::TcpStream::connect(&host).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
        write!(s, "GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n").unwrap();
        let mut response = String::new();
        s.read_to_string(&mut response).unwrap();
        response
    };
    assert!(get("/").contains("<base href=\"/1/\">"));
    assert!(get("/1/game.json").contains("Original"));
    assert!(get("/1/wasm/mir_web_runtime_bg.wasm").contains("application/wasm"));
    for path in [
        "/mir.project.toml",
        "/1/../dev.log",
        "/1/%2e%2e/dev.log",
        "/1/scripts/test.rs",
    ] {
        assert!(get(path).starts_with("HTTP/1.1 404"));
    }
    let manifest = project.join("mir.project.toml");
    let saved = read(&manifest);
    fs::write(&manifest, "[").unwrap();
    wait_web("retaining last successful game");
    assert!(get("/generation").ends_with("\r\n\r\n1"));
    assert!(get("/1/game.json").contains("Original"));
    fs::write(&manifest, saved.replace("Original", "Revised")).unwrap();
    wait_web("web generation 2;");
    assert!(get("/1/game.json").starts_with("HTTP/1.1 404"));
    let updated = get("/2/game.json");
    assert!(updated.contains("Cache-Control: no-store") && updated.contains("Revised"));
    thread::sleep(Duration::from_millis(500));
    assert!(get("/generation").ends_with("\r\n\r\n2"));
}
