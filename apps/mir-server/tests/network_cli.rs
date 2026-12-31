use mir_engine::{Entity, Project, package::GamePackage};
use mir_server::AuthorityPackage;
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader},
    net::{SocketAddr, UdpSocket},
    process::{Command, Stdio},
    time::Duration,
};

struct Client {
    socket: UdpSocket,
    player: usize,
    token: String,
    generation: u32,
    last_tick: u64,
}

impl Client {
    fn new(address: SocketAddr, player: usize, token: String, generation: u32) -> Self {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.connect(address).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        Self {
            socket,
            player,
            token,
            generation,
            last_tick: 0,
        }
    }

    fn send_as(&self, version: u16, player: usize, command: Value) {
        self.socket
            .send(
                &serde_json::to_vec(&json!({
                    "version": version, "player": player, "token": self.token,
                    "generation": self.generation, "command": command,
                }))
                .unwrap(),
            )
            .unwrap();
    }

    fn join(&self) {
        self.send_as(1, self.player, json!({"kind": "join"}));
    }

    fn movement(&self, sequence: u32, x: i8) {
        self.send_as(
            1,
            self.player,
            json!({"kind": "move", "sequence": sequence, "axes": [x, 0]}),
        );
    }

    fn receive(&self) -> Value {
        let mut bytes = [0; 512];
        let len = self.socket.recv(&mut bytes).unwrap();
        serde_json::from_slice(&bytes[..len]).unwrap()
    }

    fn snapshot(&mut self) -> Value {
        loop {
            let value = self.receive();
            let tick = value["tick"].as_u64().unwrap();
            if tick <= self.last_tick || value["generation"] != self.generation {
                continue;
            }
            self.last_tick = tick;
            assert_eq!(value["version"], 1);
            assert_eq!(value.as_object().unwrap().len(), 7);
            assert_eq!(value["players"].as_array().unwrap().len(), 2);
            for player in value["players"].as_array().unwrap() {
                assert_eq!(player.as_object().unwrap().len(), 2);
                assert!(player["position"].is_array() && player["finished"].is_boolean());
            }
            return value;
        }
    }
}

fn authority_room() -> AuthorityPackage {
    let mut project = Project::new("Two players".into(), "empty").unwrap();
    project.settings.two_dimensional = true;
    project.scene = serde_json::from_str(include_str!(
        "../../../examples/pressure-plate-room/scenes/main.mirscene"
    ))
    .unwrap();
    // Keep the first player's exit on the pressure plate. The second player must cross the gate.
    let mut second = project.scene.entities[0].clone();
    second.id = "93630000-0000-4000-8000-000000000007".parse().unwrap();
    second.name = "Second runner".into();
    second.transform.position[1] = 0.5;
    second.goal_rule.as_mut().unwrap().victory_label = None;
    let mut left_exit = project.scene.entities[3].clone();
    left_exit.id = "93630000-0000-4000-8000-000000000008".parse().unwrap();
    left_exit.transform.position[0] = -1.4;
    project.scene.entities[0].goal_rule.as_mut().unwrap().target = left_exit.id;
    let plate = &mut project.scene.entities[1];
    plate.transform.position[0] = -1.4;
    plate.visual.as_mut().unwrap().size[0] = 0.8;
    project.scene.entities.extend([
        second,
        left_exit,
        Entity::empty("Server-only marker", [0.; 3]),
    ]);
    let mut game = GamePackage::new(project);
    game.record_pool_plan().unwrap();
    AuthorityPackage::from_game(game).unwrap()
}

fn x(snapshot: &Value, player: usize) -> f64 {
    snapshot["players"][player]["position"][0].as_f64().unwrap()
}

#[test]
fn renet_matchmaking_serves_two_rooms_with_three_native_clients() {
    let files = tempfile::tempdir().unwrap();
    let authority = files.path().join("world.json");
    let config = files.path().join("sessions.json");
    let key = files.path().join("private.key");
    std::fs::write(&authority, authority_room().encode().unwrap()).unwrap();
    std::fs::write(&config, br#"{"rooms":2,"seats":2}"#).unwrap();
    let command = || Command::new(env!("CARGO_BIN_EXE_mir-server"));
    assert!(command().arg("renet-key").arg(&key).status().unwrap().success());
    let mut server = command()
        .arg("serve-sessions").arg(&authority).arg(&config)
        .args(["127.0.0.1:0", "127.0.0.1:0"]).arg(&key).arg("180")
        .stdout(Stdio::piped()).spawn().unwrap();
    let mut startup = String::new();
    BufReader::new(server.stdout.take().unwrap()).read_line(&mut startup).unwrap();
    // Renet rejects tokens issued before this server started. Issuing them first
    // only worked when the timestamps happened to fall in the same second.
    let address = startup.trim().strip_prefix("MIR Renet sessions listening on ")
        .unwrap_or_else(|| panic!("Unexpected server startup: {startup}"));
    let mut tokens = Vec::new();
    for id in 1..=3 {
        let token = files.path().join(format!("client-{id}.token"));
        assert!(command()
            .args(["session-token", address, &id.to_string()])
            .arg(&key).arg(&token).status().unwrap().success());
        tokens.push(token);
    }
    let clients: Vec<_> = tokens.into_iter().map(|token| {
        command().arg("client-sessions").arg(token).args(["42", "1", "0"])
            .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap()
    }).collect();
    let mut rooms = std::collections::BTreeMap::new();
    for (index, client) in clients.into_iter().enumerate() {
        let output = client.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "client {} failed connecting to {address} ({}): {}",
            index + 1,
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        let output = String::from_utf8(output.stdout).unwrap();
        let lines: Vec<Value> = output.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        let room = lines[0]["room"].as_str().unwrap().to_owned();
        assert_eq!(lines[0]["type"], "seated");
        assert!(lines[1..].iter().all(|line| line["room"] == room && line["type"] == "snapshot"));
        let seat = lines[0]["seat"].as_u64().unwrap() as usize;
        let x = |event: &Value| event["players"][seat]["xy"][0].as_f64().unwrap();
        assert!(x(lines.last().unwrap()) > x(&lines[1]));
        *rooms.entry(room).or_insert(0) += 1;
    }
    assert!(server.wait().unwrap().success());
    let mut occupancy: Vec<_> = rooms.into_values().collect();
    occupancy.sort_unstable();
    assert_eq!(occupancy, [1, 2]);
}

#[test]
fn two_clients_finish_with_loss_reordering_and_reconnection() {
    let authority = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(authority.path(), authority_room().encode().unwrap()).unwrap();
    let executable = std::env::var_os("MIR_TEST_SERVER_BINARY")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_mir-server").into());
    let mut server = Command::new(executable)
        .arg("serve")
        .arg(authority.path())
        .args(["127.0.0.1:0", "255"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut report = BufReader::new(server.stdout.take().unwrap()).lines();
    let startup: Value = serde_json::from_str(&report.next().unwrap().unwrap()).unwrap();
    let address: SocketAddr = startup["address"].as_str().unwrap().parse().unwrap();
    let token = |i: usize| startup["tokens"][i].as_str().unwrap().to_owned();
    let mut first = Client::new(address, 0, token(0), 1);
    let mut second = Client::new(address, 1, token(1), 1);
    first.send_as(99, 0, json!({"kind": "join"}));
    assert_eq!(
        first.receive(),
        json!({"error": "incompatible_version", "version": 1})
    );
    first.send_as(1, 1, json!({"kind": "join"}));
    first.send_as(1, 0, json!({"kind": "door", "open": true}));
    first.join();
    let initial = first.snapshot();
    assert_eq!(initial["door_open"], false);
    assert_eq!(x(&initial, 1), -3.);
    first.movement(1, 2);
    assert_eq!(first.snapshot()["acknowledged_sequence"], 0);
    first.movement(3, 1);
    // Drop sequence 2, then delay and reorder an older command and a duplicate of sequence 3.
    let advanced = first.snapshot();
    assert_eq!(advanced["acknowledged_sequence"], 3);
    first.movement(1, -1);
    first.movement(3, 1);
    let mut first_sequence = 4;
    let opened = loop {
        let state = first.snapshot();
        assert_eq!(x(&state, 1), -3.);
        if x(&state, 0) >= -1.48 {
            first.movement(first_sequence, 0);
            break state;
        }
        assert!(state["tick"].as_u64().unwrap() < 80);
        first.movement(first_sequence, 1);
        first_sequence += 1;
    };
    assert_eq!(opened["door_open_count"], 1);
    assert_eq!(opened["players"][0]["finished"], true);
    let mut held = first.snapshot();
    while held["acknowledged_sequence"] != first_sequence {
        held = first.snapshot();
    }

    second.join();
    let late = second.snapshot();
    assert_eq!(late["door_open"], true);
    assert_eq!(late["door_open_count"], 1);
    assert_eq!(late["players"][0], held["players"][0]);
    assert_eq!(late["acknowledged_sequence"], 0);
    for sequence in 1..=7 {
        second.movement(sequence, 1);
        second.snapshot();
    }
    // Withhold new input and discard client-bound snapshots for longer than the input lease.
    let mut settled = first.snapshot();
    while settled["tick"].as_u64().unwrap() < second.last_tick + 15 {
        settled = first.snapshot();
    }
    let mut rejoined = Client::new(address, 1, token(1), 2);
    rejoined.join();
    let resume = rejoined.snapshot();
    assert_eq!(resume["acknowledged_sequence"], 0);
    assert_eq!(resume["players"], settled["players"]);
    assert_eq!(resume["door_open_count"], 1);
    second.join();
    second.movement(200, -1);
    let after_stale = rejoined.snapshot();
    assert_eq!(after_stale["acknowledged_sequence"], 0);
    assert_eq!(x(&after_stale, 1), x(&resume, 1));

    let won = (1..=45)
        .find_map(|sequence| {
            rejoined.movement(sequence, 1);
            let state = rejoined.snapshot();
            (state["players"][1]["finished"] == true).then_some(state)
        })
        .expect("second player must reach the exit");
    rejoined.movement(46, 0);
    let mut first_finished = first.snapshot();
    while first_finished["tick"].as_u64().unwrap() < won["tick"].as_u64().unwrap() {
        first_finished = first.snapshot();
    }
    assert_eq!(first_finished["tick"], won["tick"]);
    for key in ["players", "door_open", "door_open_count"] {
        assert_eq!(first_finished[key], won[key]);
    }
    assert_eq!(won["door_open_count"], 1);
    println!(
        "late_join_tick={} reconnect_tick={} completed_tick={} state={}",
        late["tick"], resume["tick"], won["tick"], won["players"]
    );

    let metrics: Value = serde_json::from_str(&report.next().unwrap().unwrap()).unwrap();
    assert!(server.wait().unwrap().success());
    assert_eq!(metrics["door_open_count"], 1);
    assert_eq!(metrics["finished"], json!([true, true]));
    let diagnostics = &metrics["diagnostics"];
    assert_eq!(diagnostics["incompatible"], 1);
    assert!(diagnostics["unauthorized"].as_u64().unwrap() >= 2);
    assert!(diagnostics["invalid"].as_u64().unwrap() >= 2);
    assert!(diagnostics["stale"].as_u64().unwrap() >= 3);
    println!("{metrics}");
}
