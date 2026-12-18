use super::*;
use crate::tools;
use mir_engine::{Entity, Project};
use mir_project::project::ProjectSession;

fn project(template: &str) -> (tempfile::TempDir, ProjectSession) {
    let temp = tempfile::tempdir().unwrap();
    let session = ProjectSession::create(
        &temp.path().join("game"),
        Project::new("Debug".into(), template).unwrap(),
    )
    .unwrap();
    (temp, session)
}

fn document(session: &ProjectSession) -> Document<'_> {
    Document {
        project: &session.editor.project,
        root: &session.root,
        revision: session.editor.revision,
    }
}

fn debug(debugger: &mut Debugger, session: &ProjectSession, arguments: Value) -> Value {
    debugger
        .call(&document(session), arguments.clone())
        .unwrap_or_else(|error| panic!("{arguments} failed: {error}"))
}

fn run(session: &mut ProjectSession, arguments: Value) -> Value {
    tools::execute(session, "run", arguments).unwrap().value
}

fn player(session: &mut ProjectSession) -> Value {
    tools::execute(
        session,
        "query_entities",
        json!({"has": ["mir.player_controller"]}),
    )
    .unwrap()
    .value["entities"][0]["id"]
        .clone()
}

#[test]
fn debug_steps_through_notices_and_stops_on_errors() {
    use mir_engine::runtime::{Diagnostic, DiagnosticSeverity};

    let (_temp, project) = project("empty");
    let mut debugger = Debugger::default();
    debug(&mut debugger, &project, json!({"action": "start"}));
    let inject = |debugger: &mut Debugger, severity, message: &str| {
        debugger.session.as_mut().unwrap().runtime.diagnostics.push(Diagnostic {
            severity,
            entity: None,
            file: "test".into(),
            message: message.into(),
        });
    };
    inject(&mut debugger, DiagnosticSeverity::Notice, "budget full");
    let result = debug(&mut debugger, &project, json!({"action": "step", "ticks": 3}));
    assert_eq!(result["advanced"], 3);
    assert_eq!(result["stopped_by"], "ticks");
    assert_eq!(result["diagnostics"].as_array().unwrap().len(), 1);
    assert_eq!(result["diagnostics"][0]["severity"], "notice");

    inject(&mut debugger, DiagnosticSeverity::Error, "trap");
    let result = debug(&mut debugger, &project, json!({"action": "step", "ticks": 3}));
    assert_eq!(result["advanced"], 1);
    assert_eq!(result["stopped_by"], "diagnostic");
    assert_eq!(result["diagnostics"].as_array().unwrap().len(), 1);
    assert_eq!(result["diagnostics"][0]["severity"], "error");
}

#[test]
fn run_and_debug_warn_once_per_unknown_action_without_losing_declared_actions() {
    let (_temp, mut session) = project("platformer-2d");
    let bindings = &mut session.editor.project.settings.bindings;
    bindings.add("charge_i3").unwrap();
    let index = bindings
        .custom_actions()
        .position(|n| n == "charge_i3")
        .unwrap();
    let valid = run(
        &mut session,
        json!({"ticks": 6, "inputs": [
            {"ticks": 4, "move_x": 1, "actions": ["charge_i3"]}
        ]}),
    );
    assert!(valid.get("warnings").is_none());
    let named = json!({"ticks": 6, "inputs": [
        {"ticks": 2, "move_x": 1, "actions": ["charge_i3", "typo_i3", "typo_i3"]},
        {"ticks": 2, "move_x": 1, "actions": ["typo_i3", "charge_i3", "jump"]}
    ]});
    let result = run(&mut session, named);
    let warnings = result["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 2);
    for (name, segment) in [("typo_i3", 1), ("jump", 2)] {
        assert!(
            warnings.iter().any(|warning| {
                let text = warning.as_str().unwrap();
                text.contains(&format!("{name:?}")) && text.contains(&format!("segment {segment}"))
            }),
            "{warnings:?}"
        );
    }
    assert_eq!(result["diagnostics"], json!([]));
    assert_eq!(result["state_hash"], valid["state_hash"]);

    let mut debugger = Debugger::default();
    debug(&mut debugger, &session, json!({"action": "start"}));
    // The open document now knows the typo, but the running game still does not.
    session
        .editor
        .project
        .settings
        .bindings
        .add("typo_i3")
        .unwrap();
    let step = debug(
        &mut debugger,
        &session,
        json!({
            "action": "step", "ticks": 4,
            "input": {"move_x": 1, "actions": ["charge_i3", "typo_i3", "typo_i3"]}
        }),
    );
    assert_eq!(step["warnings"].as_array().unwrap().len(), 1);
    assert!(step["warnings"][0].as_str().unwrap().contains("typo_i3"));
    assert_eq!(step["advanced"], 4);
    assert_eq!(step["stopped_by"], "ticks");
    let change = json!({"action": {"custom": index}, "pressed": true});
    assert!(
        step["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| { event["tick"] == 1 && event["event"]["action_changed"] == change }),
        "{step}"
    );
    debug(
        &mut debugger,
        &session,
        json!({"action": "save", "name": "held"}),
    );
    let released = debug(
        &mut debugger,
        &session,
        json!({"action": "step", "ticks": 2}),
    );
    assert_eq!(released["session"]["state_hash"], valid["state_hash"]);
    let restored = debug(
        &mut debugger,
        &session,
        json!({"action": "restore", "name": "held"}),
    );
    assert!(restored.get("warnings").is_none());
    assert_eq!(
        restored["session"]["state_hash"],
        step["session"]["state_hash"]
    );
}

#[test]
fn indexed_input_obeys_the_same_bindings_and_rejects_bad_frames_before_stepping() {
    let (_temp, mut session) = project("platformer-2d");
    let bindings = &mut session.editor.project.settings.bindings;
    bindings.add("charge_i3").unwrap();
    let index = bindings
        .custom_actions()
        .position(|n| n == "charge_i3")
        .unwrap();
    let count = bindings.custom_actions().count();
    let frame = json!({"move_x": 1, "actions": 1u64 << index});
    let indexed = run(
        &mut session,
        json!({"ticks": 3, "inputs": [{"ticks": 3, "frame": frame}]}),
    );
    let named = run(
        &mut session,
        json!({"ticks": 3, "inputs": [
            {"ticks": 3, "move_x": 1, "actions": ["charge_i3"]}
        ]}),
    );
    assert_eq!(indexed["state_hash"], named["state_hash"]);
    let mut debugger = Debugger::default();
    debug(&mut debugger, &session, json!({"action": "start"}));
    for bad in [
        json!({"frame": {"actions": 1u64 << count}}),
        json!({"frame": frame, "jump": true}),
    ] {
        let step = json!({"action": "step", "ticks": 3, "input": bad});
        assert!(debugger.call(&document(&session), step).is_err());
        let mut segment = bad;
        segment["ticks"] = json!(3);
        assert!(
            tools::execute(
                &mut session,
                "run",
                json!({"ticks": 3, "inputs": [segment]})
            )
            .is_err()
        );
    }
    let valid = debug(
        &mut debugger,
        &session,
        json!({
            "action": "step", "ticks": 3, "input": {"frame": frame}
        }),
    );
    assert_eq!(valid["session"]["tick"], 3);
    assert_eq!(valid["session"]["state_hash"], named["state_hash"]);
    assert!(valid.get("warnings").is_none());

    // A multi-tick step must not apply committed text or scroll repeatedly.
    let mut analog = vec![0i16; count];
    analog[index] = -12000;
    debug(
        &mut debugger,
        &session,
        json!({
            "action": "step", "ticks": 3, "input": {"frame": {
                "analog": analog,
                "device": {"pointer": [10, 20], "wheel": [0, 256], "text": "한"}
            }}
        }),
    );
    let recording = &debugger.session.as_ref().unwrap().recording;
    let [(1, first), (2, held)] = &recording[recording.len() - 2..] else {
        panic!("Expected a single device impulse followed by two held ticks");
    };
    assert_eq!(first.device.text(), "한");
    assert_eq!(first.device.wheel, [0, 256]);
    assert_eq!(held.device.text(), "");
    assert_eq!(held.device.wheel, [0, 0]);
    assert_eq!(held.device.pointer, Some([10, 20]));
    assert_eq!(held.analog[index], -12000);

    // Rewinding into an input run must preserve the same frame data even if
    // this game has no script that would expose a missing device sample.
    let (first, held) = (*first, *held);
    debug(&mut debugger, &session, json!({"action": "save", "name": "input"}));
    debug(&mut debugger, &session, json!({"action": "restore", "tick": 4}));
    assert_eq!(*debugger.session.as_ref().unwrap().runtime.last_input(), first);
    debug(&mut debugger, &session, json!({"action": "restore", "name": "input"}));
    assert_eq!(*debugger.session.as_ref().unwrap().runtime.last_input(), held);
}

#[test]
fn stepping_in_pieces_reaches_the_state_of_one_run() {
    let (_temp, mut session) = project("platformer-2d");
    let player = player(&mut session);
    let mut debugger = Debugger::default();

    let started = debug(&mut debugger, &session, json!({"action": "start"}));
    assert_eq!(started["session"]["tick"], 0);
    assert_eq!(started["replaced_session"], false);
    for ticks in [1, 9, 30] {
        debug(
            &mut debugger,
            &session,
            json!({"action": "step", "ticks": ticks}),
        );
    }
    let idle = debug(&mut debugger, &session, json!({"action": "status"}));
    assert_eq!(idle["session"]["tick"], 40);
    assert_eq!(
        idle["session"]["state_hash"],
        run(&mut session, json!({"ticks": 40}))["state_hash"]
    );

    // A new start replaces the session; held input moves the runner as it does in `run`.
    let restarted = debug(
        &mut debugger,
        &session,
        json!({"action": "start", "scene": "editing"}),
    );
    assert_eq!(restarted["replaced_session"], true);
    let walked = debug(
        &mut debugger,
        &session,
        json!({"action": "step", "ticks": 30, "input": {"move_x": 1}, "inspect": [player]}),
    );
    assert_eq!(walked["advanced"], 30);
    assert_eq!(walked["stopped_by"], "ticks");
    assert_eq!(walked["inspected"][0]["entity"]["id"], player);
    let pressed = walked["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["event"]["action_changed"]["pressed"] == true)
        .unwrap_or_else(|| panic!("no press in {walked}"));
    assert_eq!(pressed["tick"], 1);
    assert_eq!(pressed["event"]["action_changed"]["action"], "right");
    let rested = debug(
        &mut debugger,
        &session,
        json!({"action": "step", "ticks": 10}),
    );
    assert_eq!(
        rested["session"]["state_hash"],
        run(
            &mut session,
            json!({"ticks": 40, "scene": "editing", "inputs": [{"ticks": 30, "move_x": 1}]})
        )["state_hash"]
    );

    let listed = debug(&mut debugger, &session, json!({"action": "inspect"}));
    assert_eq!(
        listed["total"].as_u64().unwrap() as usize,
        listed["entities"].as_array().unwrap().len()
    );
    let x = listed["entities"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entity| entity["id"] == player)
        .unwrap()["position"][0]
        .as_f64()
        .unwrap();
    assert_eq!(
        debug(
            &mut debugger,
            &session,
            json!({"action": "inspect", "inspect": [player]})
        )["entities"][0]["position"][0],
        x
    );
    // Debugging never edits the project.
    assert_eq!(session.editor.revision, 0);
}

#[test]
fn a_checkpoint_returns_to_its_tick_and_the_same_future_follows() {
    let (_temp, session) = project("platformer-2d");
    let mut debugger = Debugger::default();
    debug(
        &mut debugger,
        &session,
        json!({"action": "start", "scene": "editing"}),
    );
    let at_twenty = debug(
        &mut debugger,
        &session,
        json!({"action": "step", "ticks": 20, "input": {"move_x": 1}}),
    )["session"]["state_hash"]
        .clone();
    let saved = debug(
        &mut debugger,
        &session,
        json!({"action": "save", "name": "ledge"}),
    );
    assert_eq!(saved["replaced"], false);
    assert_eq!(
        saved["session"]["checkpoints"],
        json!([{"name": "ledge", "tick": 20}])
    );
    let jump = json!({"action": "step", "ticks": 25, "input": {"jump": true, "move_x": -1}});
    let first = debug(&mut debugger, &session, jump.clone())["session"].clone();
    assert_eq!(first["tick"], 45);
    assert_ne!(first["state_hash"], at_twenty);

    let restored = debug(
        &mut debugger,
        &session,
        json!({"action": "restore", "name": "ledge"}),
    );
    assert_eq!(restored["restored_tick"], 20);
    assert_eq!(restored["session"]["tick"], 20);
    assert_eq!(restored["session"]["state_hash"], at_twenty);
    let second = debug(&mut debugger, &session, jump)["session"].clone();
    assert_eq!(second["state_hash"], first["state_hash"]);

    // Going back by tick shortens the timeline, so later ticks are gone.
    let earlier = debug(
        &mut debugger,
        &session,
        json!({"action": "restore", "tick": 20}),
    );
    assert_eq!(earlier["session"]["state_hash"], at_twenty);
    let refuse = |debugger: &mut Debugger, arguments: Value| {
        debugger
            .call(&document(&session), arguments)
            .expect_err("the call must be refused")
    };
    assert!(refuse(&mut debugger, json!({"action": "restore", "tick": 45})).contains("tick 20"));
    assert!(refuse(&mut debugger, json!({"action": "restore", "name": "nope"})).contains("nope"));
    assert!(refuse(&mut debugger, json!({"action": "restore"})).contains("name or a tick"));
    assert!(
        refuse(
            &mut debugger,
            json!({"action": "restore", "name": "ledge", "tick": 3})
        )
        .contains("not both")
    );
    assert!(refuse(&mut debugger, json!({"action": "save"})).contains("checkpoint name"));
    // The checkpoint outlives the shortened timeline.
    assert_eq!(
        debug(
            &mut debugger,
            &session,
            json!({"action": "restore", "name": "ledge"})
        )["session"]["state_hash"],
        at_twenty
    );
}

#[test]
fn a_step_stops_on_a_named_event_and_bad_calls_change_nothing() {
    let (_temp, mut session) = project("platformer-2d");
    let mut debugger = Debugger::default();
    let refuse = |debugger: &mut Debugger, session: &ProjectSession, arguments: Value| {
        debugger
            .call(&document(session), arguments)
            .expect_err("the call must be refused")
    };
    for action in ["step", "inspect", "save", "restore", "capture", "status"] {
        assert!(
            refuse(&mut debugger, &session, json!({"action": action})).contains("action start"),
            "{action}"
        );
    }
    assert_eq!(
        debug(&mut debugger, &session, json!({"action": "stop"}))["stopped"],
        false
    );
    assert!(refuse(&mut debugger, &session, json!({"action": "rewind"})).contains("one of start"));
    assert!(
        refuse(
            &mut debugger,
            &session,
            json!({"action": "start", "scene": "main"})
        )
        .contains("start or editing")
    );
    assert!(!debugger.is_running());

    debug(&mut debugger, &session, json!({"action": "start"}));
    let stopped = debug(
        &mut debugger,
        &session,
        json!({"action": "step", "ticks": 600, "input": {"move_x": 1}, "stop_on_events": ["action_changed"]}),
    );
    assert_eq!(stopped["stopped_by"], "event");
    assert_eq!(stopped["advanced"], 1);
    assert_eq!(stopped["session"]["tick"], 1);
    for arguments in [
        json!({"action": "step", "ticks": 0}),
        json!({"action": "step", "ticks": 36_001}),
        json!({"action": "step", "stop_on_events": ["explosion"]}),
        json!({"action": "step", "input": {"fly": true}}),
        json!({"action": "step", "speed": 2}),
    ] {
        refuse(&mut debugger, &session, arguments);
    }
    assert_eq!(
        debug(&mut debugger, &session, json!({"action": "status"}))["session"]["tick"],
        1
    );

    // The game keeps the revision it started from and says when the document moved on.
    let mut rename = json!({"operations": [{"type": "rename_scene", "name": "Moved"}]});
    rename["project_id"] = json!(session.editor.project.id);
    rename["base_revision"] = json!(session.editor.revision);
    tools::execute(&mut session, "apply_edits", rename).unwrap();
    let status = debug(&mut debugger, &session, json!({"action": "status"}));
    assert_eq!(status["session"]["revision"], 0);
    assert_eq!(status["session"]["document_changed"], true);

    let ended = debug(&mut debugger, &session, json!({"action": "stop"}));
    assert_eq!(ended["stopped"], true);
    assert_eq!(ended["tick"], 1);
    assert!(!debugger.is_running());
}

#[test]
fn the_reported_names_are_the_ones_the_engine_serializes() {
    let id = Uuid::nil();
    let samples = [
        Event::ActionChanged {
            action: mir_engine::runtime::events::Action::Jump,
            pressed: true,
        },
        Event::GoalReached {
            player: id,
            goal: id,
        },
        Event::AchievementUnlocked { goal: id },
        Event::PressurePlateEntered {
            plate: id,
            player: id,
        },
        Event::PressurePlateExited {
            plate: id,
            player: id,
        },
        Event::DoorOpened { door: id },
        Event::DoorClosed { door: id },
        Event::Sensor {
            sensor: id,
            entity: id,
            entered: true,
        },
        Event::Collision {
            entities: [id, id],
            entered: true,
            contact: None,
        },
        Event::Signal { channel: 1 },
        Event::Spawned {
            prototype: id,
            entity: id,
        },
        Event::Despawned { entity: id },
        Event::SpawnRejected {
            prefab: id,
            reason: mir_engine::runtime::events::SpawnRejection::Capacity,
        },
        Event::User {
            event: 0,
            sender: id,
            target: None,
            seq: 0,
            payload: Default::default(),
        },
    ];
    let names: Vec<&str> = samples.iter().map(event_name).collect();
    assert_eq!(names, EVENTS);
    for (sample, name) in samples.iter().zip(names) {
        assert!(json!(sample).get(name).is_some(), "{name}");
    }
    assert_eq!(
        input_fields(),
        [
            "move_x", "move_y", "jump", "dash", "actions", "click", "frame"
        ]
    );
    for action in RUNNING_ACTIONS {
        assert!(ACTIONS.contains(&action));
    }
}

#[cfg(not(feature = "capture"))]
#[test]
fn a_build_without_the_renderer_says_how_to_get_a_capture() {
    let (_temp, session) = project("platformer-2d");
    let mut debugger = Debugger::default();
    debug(&mut debugger, &session, json!({"action": "start"}));
    let error = debugger
        .call(&document(&session), json!({"action": "capture"}))
        .unwrap_err();
    assert!(error.contains("--features capture"), "{error}");
    assert!(!session.root.join(".mir/debug").exists());
}

#[cfg(feature = "capture")]
#[test]
#[ignore = "requires a GPU adapter"]
fn a_capture_writes_the_frame_and_leaves_the_game_state_alone() {
    let (_temp, session) = project("platformer-2d");
    let mut debugger = Debugger::default();
    debug(
        &mut debugger,
        &session,
        json!({"action": "start", "scene": "editing"}),
    );
    let before = debug(
        &mut debugger,
        &session,
        json!({"action": "step", "ticks": 30, "input": {"move_x": 1}}),
    )["session"]["state_hash"]
        .clone();
    let captured = debug(
        &mut debugger,
        &session,
        json!({"action": "capture", "width": 320, "height": 180}),
    );
    assert_eq!(captured["session"]["state_hash"], before);
    let first = std::fs::read(session.root.join(captured["image"].as_str().unwrap())).unwrap();
    assert_eq!(first[..8], [137, 80, 78, 71, 13, 10, 26, 10]);
    assert_eq!(first[16..24], [0, 0, 1, 64, 0, 0, 0, 180]);

    // Another tick of the game gives another picture, in a new file.
    debug(
        &mut debugger,
        &session,
        json!({"action": "step", "ticks": 30, "input": {"move_x": 1}}),
    );
    let later = debug(
        &mut debugger,
        &session,
        json!({"action": "capture", "width": 320, "height": 180}),
    );
    assert_ne!(later["image"], captured["image"]);
    let second = std::fs::read(session.root.join(later["image"].as_str().unwrap())).unwrap();
    assert_ne!(first, second);
    assert!(
        debugger
            .call(
                &document(&session),
                json!({"action": "capture", "width": 8})
            )
            .unwrap_err()
            .contains("between 16 and 2048")
    );
}

#[test]
#[ignore = "requires rustc with the wasm32-unknown-unknown target"]
fn step_stops_on_user_event_and_names_it() {
    let (_temp, mut session) = project("empty");
    let (sender, receiver) = (
        Entity::empty("Bell", [0.; 3]),
        Entity::empty("Door", [0.; 3]),
    );
    let receiver_id = receiver.id;
    let mut operations = vec![
        json!({"type": "define_event", "name": "door_bell", "definition": {"fields": {
            "volume": {"type": "number", "default": 1},
            "room": {"type": "enum", "options": ["hall", "cellar"], "default": "hall"},
        }}}),
        json!({"type": "write_script", "path": "scripts/bell.rs", "source": format!(
            "use mir_script::prelude::*;\n\
             pub fn on_fixed_update(game: &mut Game) {{\n\
                 if game.jump() {{\n\
                     let target = EntityId({});\n\
                     let _ = game.emit_to(\"door_bell\", target).number(\"volume\", 0.5).text(\"room\", \"cellar\").send();\n\
                 }}\n\
             }}\n",
            receiver_id.as_u128()
        )}),
        json!({"type": "write_script", "path": "scripts/door.rs", "source":
            "use mir_script::prelude::*;\n\
             pub fn on_fixed_update(game: &mut Game) {\n\
                 for event in game.events() {\n\
                     if event.kind() == EventKind::User && event.user(\"door_bell\") {\n\
                         let room = event.user_text(\"room\").unwrap();\n\
                         if event.user_number(\"volume\") == Some(0.5) && room.as_str() == \"cellar\" && event.target() == Some(game.entity()) {\n\
                             game.move_by(1., 0., 0.);\n\
                         }\n\
                     }\n\
                 }\n\
             }\n"}),
    ];
    for (mut entity, script) in [(sender, "scripts/bell.rs"), (receiver, "scripts/door.rs")] {
        entity.script = Some(script.into());
        operations.push(json!({"type": "create", "entity": entity}));
    }
    let mut edit = json!({"operations": operations});
    edit["project_id"] = json!(session.editor.project.id);
    edit["base_revision"] = json!(session.editor.revision);
    tools::execute(&mut session, "apply_edits", edit).unwrap();
    let mut debugger = Debugger::default();
    debug(
        &mut debugger,
        &session,
        json!({"action": "start", "scene": "editing"}),
    );
    let stopped = debug(
        &mut debugger,
        &session,
        json!({"action": "step", "ticks": 10, "input": {"jump": true}, "stop_on_events": ["user"]}),
    );
    assert_eq!(stopped["stopped_by"], "event", "{stopped}");
    assert_eq!(stopped["advanced"], 1);
    let event = stopped["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|event| event["name"] == "door_bell")
        .unwrap_or_else(|| panic!("{stopped}"));
    assert_eq!(event["payload"], json!({"volume": 0.5, "room": "cellar"}));
    assert_eq!(event["event"]["user"]["target"], json!(receiver_id));
    let read = debug(
        &mut debugger,
        &session,
        json!({"action": "step", "inspect": [receiver_id]}),
    );
    assert_eq!(read["diagnostics"], json!([]), "{read}");
    assert_eq!(read["inspected"][0]["position"][0], 1.0, "{read}");
    assert_eq!(read["session"]["dropped_user_events"], 0);
}

/// The pressure plate room, whose goal links to a lobby or, with `to_self`, back into the
/// room itself, and the room's replay segments.
fn goal_link_project(to_self: bool) -> (tempfile::TempDir, ProjectSession, Vec<Value>) {
    use mir_engine::authoring::{SceneLink, Trigger};
    const ROOM: &str = include_str!("../../../../examples/pressure-plate-room/scenes/main.mirscene");
    const REPLAY: &str = include_str!("../../../../examples/pressure-plate-room/replay.json");
    let mut project = Project::new("Debug".into(), "empty").unwrap();
    project.settings.two_dimensional = true;
    project.scene = serde_json::from_str(ROOM).unwrap();
    let room = project.scene.id;
    let lobby = Project::new("Lobby".into(), "empty").unwrap().scene;
    project.flow.start = Some(room);
    project.flow.links.push(SceneLink {
        from: room,
        to: if to_self { room } else { lobby.id },
        trigger: Trigger::Goal,
        loading: None,
    });
    project.flow.scenes.push(lobby);
    let temp = tempfile::tempdir().unwrap();
    let session = ProjectSession::create(&temp.path().join("game"), project).unwrap();
    (temp, session, serde_json::from_str(REPLAY).unwrap())
}

#[test]
fn a_step_stops_on_the_goal_that_follows_a_scene_link() {
    for to_self in [false, true] {
        let (_temp, session, segments) = goal_link_project(to_self);
        let mut debugger = Debugger::default();
        debug(&mut debugger, &session, json!({"action": "start"}));
        let start = debugger_scene(&mut debugger, &session);
        let mut stopped = None;
        for segment in segments {
            let input = json!({
                "move_x": segment["move_x"], "move_y": segment["move_y"], "jump": segment["jump"],
            });
            let step = debug(
                &mut debugger,
                &session,
                json!({"action": "step", "ticks": segment["ticks"], "input": input,
                       "stop_on_events": ["goal_reached"]}),
            );
            if step["stopped_by"] != "ticks" {
                stopped = Some(step);
                break;
            }
            assert_eq!(step["scene_changed"], false, "{step}");
        }
        let stopped = stopped.unwrap_or_else(|| panic!("the goal never stopped a step ({to_self})"));
        assert_eq!(stopped["stopped_by"], "event", "{stopped}");
        // The link fired in the goal tick, also when it leads back into the same scene.
        assert_eq!(stopped["scene_changed"], true, "{stopped}");
        let names: Vec<_> = stopped["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|entry| entry["tick"] == stopped["session"]["tick"])
            .filter_map(|entry| entry["event"].as_object()?.keys().next().cloned())
            .collect();
        assert!(names.iter().any(|name| name == "goal_reached"), "{stopped}");
        assert!(names.iter().any(|name| name == "achievement_unlocked"), "{stopped}");
        let scene = debugger_scene(&mut debugger, &session);
        assert_eq!(scene == start, to_self, "{stopped}");
    }
}

fn debugger_scene(debugger: &mut Debugger, session: &ProjectSession) -> Value {
    debug(debugger, session, json!({"action": "status"}))["session"]["scene_name"].clone()
}

#[test]
fn restore_says_what_it_needs() {
    let (_temp, session) = project("platformer-2d");
    let mut debugger = Debugger::default();
    debug(&mut debugger, &session, json!({"action": "start"}));
    let refuse = |debugger: &mut Debugger, arguments: Value| {
        debugger
            .call(&document(&session), arguments)
            .expect_err("the call must be refused")
    };
    let missing = refuse(&mut debugger, json!({"action": "restore"}));
    assert!(missing.contains("needs a checkpoint name or a tick"), "{missing}");
    debug(&mut debugger, &session, json!({"action": "save", "name": "a"}));
    let both = refuse(
        &mut debugger,
        json!({"action": "restore", "name": "a", "tick": 0}),
    );
    assert!(both.contains("not both"), "{both}");
}

#[test]
#[ignore = "requires rustc with the wasm32-unknown-unknown target"]
fn a_step_stops_on_an_on_stop_trap_of_the_scene_a_link_leaves() {
    use mir_engine::authoring::{SceneLink, Trigger};
    let mut project = Project::new("Debug".into(), "empty").unwrap();
    let button = Entity::ui_control(mir_engine::UiKind::Button, [0., 0., 0.2]);
    let button_id = button.id;
    project.scene.entities.push(button);
    let room = project.scene.id;
    let lobby = Project::new("Lobby".into(), "empty").unwrap().scene;
    project.flow.start = Some(room);
    project.flow.links.push(SceneLink {
        from: room,
        to: lobby.id,
        trigger: Trigger::Button(button_id),
        loading: None,
    });
    project.flow.scenes.push(lobby);
    let temp = tempfile::tempdir().unwrap();
    let mut session = ProjectSession::create(&temp.path().join("game"), project).unwrap();
    let mut guard = Entity::empty("Guard", [0.; 3]);
    guard.script = Some("scripts/guard.rs".into());
    let mut edit = json!({"operations": [{"type": "write_script", "path": "scripts/guard.rs",
        "source": "use mir_script::prelude::*;\npub fn on_stop(_game: &mut Game) {\n    let left: Option<u8> = None;\n    left.unwrap();\n}\n"},
        {"type": "create", "entity": guard}]});
    edit["project_id"] = json!(session.editor.project.id);
    edit["base_revision"] = json!(session.editor.revision);
    tools::execute(&mut session, "apply_edits", edit).unwrap();
    let mut debugger = Debugger::default();
    debug(&mut debugger, &session, json!({"action": "start"}));
    let idle = debug(&mut debugger, &session, json!({"action": "step", "ticks": 2}));
    assert_eq!(idle["stopped_by"], "ticks", "{idle}");
    let stopped = debug(
        &mut debugger,
        &session,
        json!({"action": "step", "ticks": 10, "input": {"click": button_id}}),
    );
    assert_eq!(stopped["stopped_by"], "diagnostic", "{stopped}");
    assert_eq!(stopped["advanced"], 1, "{stopped}");
    assert_eq!(stopped["scene_changed"], true, "{stopped}");
    let message = stopped["diagnostics"][0]["message"].as_str().unwrap_or_default();
    assert!(message.contains("on_stop trapped"), "{stopped}");
}
