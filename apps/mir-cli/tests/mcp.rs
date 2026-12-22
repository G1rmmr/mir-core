//! Drive `mir mcp` over stdio the way an MCP client does, with no editor running.
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

fn mir(args: &[&std::ffi::OsStr]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_mir"))
        .args(args)
        .output()
        .expect("run mir")
}

struct Client {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
    next_id: u64,
}

impl Client {
    fn start(project: &Path, allow: Option<&str>, capabilities: Value) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mir"));
        command.arg("mcp").arg(project);
        if let Some(allow) = allow {
            command.args(["--allow", allow]);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start mir mcp");
        let mut client = Self {
            input: child.stdin.take(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
            next_id: 0,
        };
        let reply = client.request(
            "initialize",
            json!({"protocolVersion": "2025-11-25", "capabilities": capabilities, "clientInfo": {"name": "test", "version": "0"}}),
        );
        assert_eq!(reply["result"]["serverInfo"]["name"], "mir");
        client.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        client
    }

    fn send(&mut self, message: &Value) {
        writeln!(self.input.as_mut().unwrap(), "{message}").unwrap();
    }

    /// Every line the server writes to stdout must be one JSON-RPC message.
    fn receive(&mut self) -> Value {
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        let message: Value =
            serde_json::from_str(&line).unwrap_or_else(|_| panic!("not JSON-RPC: {line:?}"));
        assert_eq!(message["jsonrpc"], "2.0", "{line}");
        message
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        self.send(
            &json!({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params}),
        );
        self.receive()
    }

    fn start_call(&mut self, name: &str, arguments: Value) {
        self.next_id += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": self.next_id, "method": "tools/call", "params": {"name": name, "arguments": arguments}}));
    }

    fn result(reply: &Value) -> Result<Value, String> {
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("no content in {reply}"));
        if reply["result"]["isError"] == true {
            return Err(text.to_owned());
        }
        Ok(serde_json::from_str(text).unwrap())
    }

    fn try_call(&mut self, name: &str, arguments: Value) -> Result<Value, String> {
        self.start_call(name, arguments);
        let reply = self.receive();
        Self::result(&reply)
    }

    fn call(&mut self, name: &str, arguments: Value) -> Value {
        self.try_call(name, arguments)
            .unwrap_or_else(|error| panic!("{name} failed: {error}"))
    }

    /// Call a write tool with the project's current ID and revision.
    fn write(&mut self, name: &str, mut arguments: Value) -> Value {
        let info = self.call("project_info", json!({}));
        arguments["project_id"] = info["project_id"].clone();
        arguments["base_revision"] = info["revision"].clone();
        self.call(name, arguments)
    }

    /// Close stdin, as a client does when it disconnects, and wait for a clean exit.
    fn disconnect(mut self) {
        drop(self.input.take());
        assert!(self.child.wait().unwrap().success());
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn new_project(temp: &Path, name: &str, template: &str) -> std::path::PathBuf {
    let root = temp.join(name);
    let created = mir(&[
        "new".as_ref(),
        root.as_os_str(),
        "--template".as_ref(),
        template.as_ref(),
    ]);
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    root
}

fn cli_build_for_input_end(root: &Path, package: &Path) {
    let result = mir(&[
        "build".as_ref(),
        root.as_os_str(),
        "-o".as_ref(),
        package.as_os_str(),
    ]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

fn cli_input_end(
    package: &Path,
    trace: &Path,
    ticks: usize,
    policy: Option<&str>,
    headless: bool,
) -> (usize, String, String) {
    let ticks = ticks.to_string();
    let mut args = if headless {
        vec![
            "run".as_ref(),
            package.as_os_str(),
            "--headless".as_ref(),
            "--inputs".as_ref(),
            trace.as_os_str(),
        ]
    } else {
        vec!["replay".as_ref(), package.as_os_str(), trace.as_os_str()]
    };
    args.extend([
        std::ffi::OsStr::new("--ticks"),
        std::ffi::OsStr::new(&ticks),
    ]);
    if let Some(policy) = policy {
        args.extend([
            std::ffi::OsStr::new("--input-end"),
            std::ffi::OsStr::new(policy),
        ]);
    }
    let result = mir(&args);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let stdout = String::from_utf8(result.stdout).unwrap();
    let stderr = String::from_utf8(result.stderr).unwrap();
    let reported_policy = stderr
        .lines()
        .find_map(|line| line.strip_prefix("Input end policy: "));
    assert_eq!(reported_policy, policy);
    let policy = reported_policy.unwrap_or("loop");
    let mut lines = stdout.lines();
    let final_line = lines.next().unwrap();
    assert!(lines.next().is_none(), "Unexpected replay stdout: {stdout}");
    let (description, hash) = final_line.rsplit_once(": state ").unwrap();
    let completed = description
        .strip_suffix(" ticks")
        .unwrap()
        .split_whitespace()
        .last()
        .unwrap()
        .parse::<usize>()
        .unwrap();
    assert_eq!(hash.len(), 64);
    assert!(hash.bytes().all(|byte| byte.is_ascii_hexdigit()));
    if headless {
        assert!(description.starts_with("Ran "));
        assert!(description.ends_with(&format!(" for {completed} ticks")));
    } else {
        // The standalone runner and existing tools consume this exact final line.
        assert_eq!(final_line, format!("{completed} ticks: state {hash}"));
    }
    (completed, policy.to_string(), hash.to_string())
}

#[test]
fn explicit_input_end_handles_boundaries_and_empty_recordings_over_stdio() {
    let temp = tempfile::tempdir().unwrap();
    let root = new_project(temp.path(), "Input end", "platformer-2d");
    let package = temp.path().join("game.json");
    cli_build_for_input_end(&root, &package);
    let trace = temp.path().join("inputs.json");
    let mut client = Client::start(&root, Some("run"), json!({}));
    let inputs = json!([
        {"ticks": 100, "move_x": 1, "move_y": 0, "jump": false},
        {"ticks": 140, "move_x": -1, "move_y": 0, "jump": false}
    ]);
    std::fs::write(&trace, inputs.to_string()).unwrap();
    for (ticks, policy) in [
        (239, "stop"),
        (240, "stop"),
        (270, "stop"),
        (270, "neutral"),
        (270, "loop"),
    ] {
        let (completed, selected, hash) =
            cli_input_end(&package, &trace, ticks, Some(policy), false);
        let mcp = client.call(
            "run",
            json!({"ticks": ticks, "inputs": inputs, "input_end": policy}),
        );
        assert_eq!(
            completed,
            if policy == "stop" {
                ticks.min(240)
            } else {
                ticks
            }
        );
        assert_eq!(mcp["ticks"], completed);
        assert_eq!(mcp["input_end"], selected);
        assert_eq!(mcp["state_hash"], hash);
        assert_eq!(
            cli_input_end(&package, &trace, ticks, Some(policy), true),
            (completed, selected, hash)
        );
    }
    assert_eq!(
        cli_input_end(&package, &trace, 270, None, false),
        cli_input_end(&package, &trace, 270, Some("loop"), false)
    );
    let mcp_default = client.call("run", json!({"ticks": 270, "inputs": inputs}));
    assert_eq!(mcp_default["input_end"], "neutral");
    assert_eq!(
        mcp_default["state_hash"],
        cli_input_end(&package, &trace, 270, Some("neutral"), false).2
    );
    for empty in ["[]", "{\"version\":2,\"segments\":[]}"] {
        std::fs::write(&trace, empty).unwrap();
        for policy in ["stop", "neutral", "loop"] {
            let (completed, selected, hash) =
                cli_input_end(&package, &trace, 1, Some(policy), false);
            let mcp = client.call(
                "run",
                json!({"ticks": 1, "inputs": [], "input_end": policy}),
            );
            assert_eq!(completed, usize::from(policy != "stop"));
            assert_eq!(mcp["ticks"], completed);
            assert_eq!(mcp["input_end"], selected);
            assert_eq!(mcp["state_hash"], hash);
        }
        // Legacy empty trace files are still rejected.
        let legacy = mir(&["replay".as_ref(), package.as_os_str(), trace.as_os_str()]);
        assert!(!legacy.status.success());
        assert!(String::from_utf8_lossy(&legacy.stderr).contains("Empty input trace"));
    }
    assert!(
        client
            .try_call("run", json!({"ticks": 1, "input_end": "invalid"}))
            .is_err()
    );
    let invalid = mir(&[
        "replay".as_ref(),
        package.as_os_str(),
        trace.as_os_str(),
        "--input-end".as_ref(),
        "invalid".as_ref(),
    ]);
    assert!(!invalid.status.success());
    client.disconnect();
}

#[test]
#[ignore = "requires rustc with the wasm32-unknown-unknown target"]
fn shooter_input_end_matches_cli_and_mcp_at_240_and_270_ticks() {
    fn copy_dir(source: &Path, target: &Path) {
        std::fs::create_dir_all(target).unwrap();
        for entry in std::fs::read_dir(source).unwrap() {
            let entry = entry.unwrap();
            let destination = target.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_dir(&entry.path(), &destination);
            } else {
                std::fs::copy(entry.path(), destination).unwrap();
            }
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("top-down-shooter");
    copy_dir(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/top-down-shooter"),
        &root,
    );
    let package = temp.path().join("game.json");
    cli_build_for_input_end(&root, &package);
    let trace = root.join("replay.json");
    let inputs: Value = serde_json::from_slice(&std::fs::read(&trace).unwrap()).unwrap();
    let mut client = Client::start(&root, Some("run"), json!({}));
    for ticks in [240, 270] {
        for policy in ["stop", "neutral", "loop"] {
            let (completed, selected, hash) =
                cli_input_end(&package, &trace, ticks, Some(policy), false);
            let mcp = client.call(
                "run",
                json!({"ticks": ticks, "inputs": inputs, "input_end": policy}),
            );
            assert_eq!(mcp["ticks"], completed);
            assert_eq!(mcp["input_end"], selected);
            assert_eq!(mcp["state_hash"], hash);
        }
    }
    let legacy_mcp = client.call("run", json!({"ticks": 270, "inputs": inputs}));
    let mut padded = inputs.clone();
    padded.as_array_mut().unwrap().push(json!({
        "ticks": 30, "move_x": 0, "move_y": 0, "jump": false
    }));
    let padded_trace = temp.path().join("padded.json");
    std::fs::write(&padded_trace, padded.to_string()).unwrap();
    assert_eq!(
        legacy_mcp["state_hash"],
        cli_input_end(&package, &padded_trace, 270, None, false).2
    );
    assert_ne!(
        legacy_mcp["state_hash"],
        cli_input_end(&package, &trace, 270, None, false).2
    );
    client.disconnect();
}

#[test]
fn an_agent_builds_a_scene_without_the_editor_and_the_files_persist() {
    let temp = tempfile::tempdir().unwrap();
    let root = new_project(temp.path(), "Tide Pools", "empty");
    let mut client = Client::start(&root, None, json!({}));

    let tools = client.request("tools/list", json!({}));
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    for name in [
        "project_info",
        "describe_schema",
        "query_entities",
        "patch_entity",
        "apply_edits",
        "save_project",
        "run",
    ] {
        assert!(names.contains(&name), "{name} missing from {names:?}");
    }
    let edits = client.call("describe_schema", json!({"topic": "edits"}));
    assert_eq!(edits["operations"]["delete"], json!(["id"]));

    let crab = client.write(
        "create_entity",
        json!({"template": "sprite", "name": "Crab", "position": [1, 2, 0]}),
    );
    client.write(
        "patch_entity",
        json!({"entity_id": crab["entity_id"], "patch": {"visual": {"color": [1, 0.3, 0.2, 1]}}}),
    );
    client.write(
        "apply_edits",
        json!({"label": "Camera and scene name", "operations": [
            {"type": "create", "entity": {"name": "View", "camera": {"zoom": 3}}},
            {"type": "rename_scene", "name": "Shore"},
        ]}),
    );
    assert_eq!(
        client.call("query_entities", json!({"has": ["camera"]}))["total"],
        1
    );
    assert_eq!(client.call("check", json!({}))["ok"], true);

    // The server holds the project lock, so another MIR process cannot open it meanwhile.
    let locked = mir(&["check".as_ref(), root.as_os_str()]);
    assert!(!locked.status.success());
    assert!(String::from_utf8_lossy(&locked.stderr).contains("already open"));

    // Gated tools are refused: the flag is absent and this client cannot ask the user.
    for (name, arguments) in [
        ("build", json!({})),
        ("run", json!({"ticks": 10})),
        ("check", json!({"compile_scripts": true})),
        (
            "export",
            json!({"target": "web", "output": temp.path().join("web")}),
        ),
    ] {
        let refused = client
            .try_call(name, arguments)
            .err()
            .unwrap_or_else(|| panic!("{name} ran"));
        assert!(refused.contains("permission is off"), "{refused}");
    }
    let info = client.call("project_info", json!({}));
    let scripted = client.try_call(
        "apply_edits",
        json!({"project_id": info["project_id"], "base_revision": info["revision"], "operations": [
            {"type": "write_script", "path": "scripts/crab.rs", "source": "pub fn on_fixed_update() {}"},
        ]}),
    );
    assert!(scripted.err().unwrap().contains("--allow scripts"));
    assert_eq!(
        client.call("project_info", json!({}))["counts"]["scripts"],
        0
    );
    assert!(!root.join(".mir/export/game.json").exists());

    assert_eq!(client.call("project_info", json!({}))["unsaved"], true);
    client.write("save_project", json!({}));
    client.disconnect();

    // The saved files open in a fresh process, and the built game holds what the agent made.
    assert!(mir(&["check".as_ref(), root.as_os_str()]).status.success());
    let game = temp.path().join("game.json");
    assert!(
        mir(&[
            "build".as_ref(),
            root.as_os_str(),
            "-o".as_ref(),
            game.as_os_str()
        ])
        .status
        .success()
    );
    let package =
        mir_engine::package::GamePackage::from_json(&std::fs::read(&game).unwrap()).unwrap();
    let scene = &package.project.scene;
    assert_eq!(scene.name, "Shore");
    let crab = scene
        .entities
        .iter()
        .find(|entity| entity.name == "Crab")
        .unwrap();
    assert_eq!(crab.transform.position, [1., 2., 0.]);
    assert_eq!(crab.visual.as_ref().unwrap().color, [1., 0.3, 0.2, 1.]);
    assert_eq!(
        scene
            .entities
            .iter()
            .find(|entity| entity.name == "View")
            .unwrap()
            .camera
            .unwrap()
            .zoom,
        3.
    );
}

#[test]
fn allow_flag_and_user_answers_open_gated_tools() {
    let temp = tempfile::tempdir().unwrap();
    let root = new_project(temp.path(), "Runner", "platformer-2d");

    // --allow run: the run tool works, build still does not.
    let mut client = Client::start(&root, Some("run"), json!({}));
    let ran = client.call("run", json!({"ticks": 30}));
    assert_eq!(ran["ticks"], 30);
    assert_eq!(ran["diagnostics"], json!([]));
    assert!(client.try_call("build", json!({})).is_err());
    client.disconnect();
    // The headless run matches `mir run --headless` on the same project.
    let cli = mir(&[
        "run".as_ref(),
        root.as_os_str(),
        "--headless".as_ref(),
        "--ticks".as_ref(),
        "30".as_ref(),
    ]);
    let cli = String::from_utf8(cli.stdout).unwrap();
    assert!(
        cli.trim().ends_with(ran["state_hash"].as_str().unwrap()),
        "{cli} vs {ran}"
    );

    // No flag, but the client can ask: the user's answer decides.
    let mut client = Client::start(&root, None, json!({"elicitation": {}}));
    client.start_call("build", json!({}));
    let question = client.receive();
    assert_eq!(question["method"], "elicitation/create");
    assert!(
        question["params"]["message"]
            .as_str()
            .unwrap()
            .contains("build")
    );
    client.send(&json!({"jsonrpc": "2.0", "id": question["id"], "result": {"action": "decline"}}));
    let declined = client.receive();
    assert!(
        Client::result(&declined)
            .err()
            .unwrap()
            .contains("the user declined")
    );
    assert!(!root.join(".mir/export/game.json").exists());

    client.start_call("build", json!({}));
    let question = client.receive();
    client.send(&json!({"jsonrpc": "2.0", "id": question["id"], "result": {"action": "accept", "content": {"scope": "session"}}}));
    let built = Client::result(&client.receive()).unwrap();
    assert_eq!(built["output"], ".mir/export/game.json");
    assert!(root.join(".mir/export/game.json").is_file());
    // Allowed for the session: the next build does not ask.
    assert_eq!(client.call("build", json!({}))["scenes"], built["scenes"]);
    client.disconnect();
}

#[test]
fn bad_arguments_and_missing_projects_fail_clearly() {
    let temp = tempfile::tempdir().unwrap();
    let rejected = mir(&[
        "mcp".as_ref(),
        temp.path().as_os_str(),
        "--allow".as_ref(),
        "shell".as_ref(),
    ]);
    assert_eq!(rejected.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("Unknown permission shell"));
    assert!(rejected.stdout.is_empty());

    // A folder that is not a project still serves the protocol and explains the problem per call.
    let mut client = Client::start(temp.path(), None, json!({}));
    let missing = client.try_call("project_info", json!({})).err().unwrap();
    assert!(
        missing.contains("mir.project.toml is missing") && missing.contains("mir new"),
        "{missing}"
    );
    client.disconnect();
}

#[test]
fn a_debug_session_steps_saves_and_restores_over_stdio() {
    let temp = tempfile::tempdir().unwrap();
    let root = new_project(temp.path(), "Stepper", "platformer-2d");

    // Not granted and the client cannot be asked: starting a game is refused. Reading a
    // session is not gated, but there is none.
    let mut client = Client::start(&root, None, json!({}));
    assert!(
        client
            .try_call("debug", json!({"action": "start"}))
            .unwrap_err()
            .contains("--allow run")
    );
    assert!(
        client
            .try_call("debug", json!({"action": "status"}))
            .unwrap_err()
            .contains("action start")
    );
    client.disconnect();

    let mut client = Client::start(&root, Some("run"), json!({}));
    let player = client.call("query_entities", json!({"has": ["mir.player_controller"]}))["entities"]
        [0]["id"]
        .clone();
    // An unsaved edit is part of the game that starts next.
    let made = client.write(
        "create_entity",
        json!({"template": "sprite", "name": "Marker", "position": [9, 9, 0]}),
    );
    let started = client.call("debug", json!({"action": "start", "scene": "editing"}));
    assert_eq!(started["session"]["tick"], 0);
    assert_eq!(started["session"]["revision"], made["revision"]);
    let walked = client.call(
        "debug",
        json!({"action": "step", "ticks": 30, "input": {"move_x": 1}, "inspect": [player]}),
    );
    assert_eq!(walked["session"]["tick"], 30);
    assert_eq!(walked["inspected"][0]["id"], player);
    assert_eq!(walked["diagnostics"], json!([]));
    // Thirty ticks one call at a time or in one `run` end in the same state.
    let ran = client.call(
        "run",
        json!({"ticks": 30, "scene": "editing", "inputs": [{"ticks": 30, "move_x": 1}]}),
    );
    assert_eq!(ran["state_hash"], walked["session"]["state_hash"]);

    client.call("debug", json!({"action": "save", "name": "mid"}));
    let ahead = client.call(
        "debug",
        json!({"action": "step", "ticks": 10, "input": {"jump": true}}),
    );
    assert_eq!(ahead["session"]["tick"], 40);
    assert_ne!(
        ahead["session"]["state_hash"],
        walked["session"]["state_hash"]
    );
    let back = client.call("debug", json!({"action": "restore", "name": "mid"}));
    assert_eq!(back["session"]["tick"], 30);
    assert_eq!(
        back["session"]["state_hash"],
        walked["session"]["state_hash"]
    );
    let listed = client.call("debug", json!({"action": "inspect"}));
    assert!(
        listed["entities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entity| entity["name"] == "Marker"),
        "{listed}"
    );

    // The default build has no renderer, so it has no GPU code to fail on a small machine.
    #[cfg(not(feature = "capture"))]
    assert!(
        client
            .try_call("debug", json!({"action": "capture"}))
            .unwrap_err()
            .contains("--features capture")
    );
    assert_eq!(
        client.call("debug", json!({"action": "stop"}))["stopped"],
        true
    );
    assert!(client.try_call("debug", json!({"action": "step"})).is_err());
    client.disconnect();
}

#[cfg(feature = "capture")]
#[test]
#[ignore = "requires a GPU adapter"]
fn a_debug_session_captures_the_screen_to_a_project_file() {
    let temp = tempfile::tempdir().unwrap();
    let root = new_project(temp.path(), "Camera", "platformer-2d");
    let mut client = Client::start(&root, Some("run"), json!({}));
    client.call("debug", json!({"action": "start", "scene": "editing"}));
    let stepped = client.call("debug", json!({"action": "step", "ticks": 20}));
    let captured = client.call(
        "debug",
        json!({"action": "capture", "width": 320, "height": 180}),
    );
    assert_eq!(
        captured["session"]["state_hash"],
        stepped["session"]["state_hash"]
    );
    let image = captured["image"].as_str().unwrap();
    assert!(image.starts_with(".mir/debug/tick-000020-"), "{image}");
    let png = std::fs::read(root.join(image)).unwrap();
    assert_eq!(png[..8], [137, 80, 78, 71, 13, 10, 26, 10]);
    // Not one flat colour: the scene was drawn.
    assert!(png.len() > 400, "{} bytes", png.len());
    client.disconnect();
}
