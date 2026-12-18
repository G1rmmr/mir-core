use super::*;
use mir_engine::Project;

/// A 1x1 RGBA PNG.
const PNG: [u8; 70] = [
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0,
    0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 218, 99, 100, 96, 248, 95, 15, 0, 2,
    135, 1, 128, 235, 71, 186, 146, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

fn project(template: &str) -> (tempfile::TempDir, ProjectSession) {
    let temp = tempfile::tempdir().unwrap();
    let session = ProjectSession::create(
        &temp.path().join("game"),
        Project::new("Agent".into(), template).unwrap(),
    )
    .unwrap();
    (temp, session)
}

fn call(session: &mut ProjectSession, name: &str, arguments: Value) -> Value {
    execute(session, name, arguments)
        .unwrap_or_else(|error| panic!("{name} failed: {error}"))
        .value
}

/// Call a write tool with the session's current project ID and revision.
fn try_write(
    session: &mut ProjectSession,
    name: &str,
    mut arguments: Value,
) -> Result<Value, String> {
    arguments["project_id"] = json!(session.editor.project.id);
    arguments["base_revision"] = json!(session.editor.revision);
    execute(session, name, arguments).map(|outcome| outcome.value)
}

fn write_call(session: &mut ProjectSession, name: &str, arguments: Value) -> Value {
    try_write(session, name, arguments).unwrap_or_else(|error| panic!("{name} failed: {error}"))
}

#[test]
fn the_collider_attach_value_fits_the_player_in_its_editing_scene() {
    let temp = tempfile::tempdir().unwrap();
    let mut project = Project::new("Platforms".into(), "empty").unwrap();
    project.settings.physics.version = mir_engine::PhysicsVersion::V2;
    let mut group = Entity::empty("Group", [0.; 3]);
    group.group = true;
    group.transform.scale = [-2., 3., 1.];
    let mut player = Entity::sprite("Player", [0.; 3], [2., 0.5, 1.], [1.; 4]);
    player.parent = Some(group.id);
    player.transform.scale = [1.5, 2., 1.];
    player.body = Some(Default::default());
    player.player_controller = Some(Default::default());
    let id = player.id;
    project.scene.entities.extend([group, player]);
    let mut session = ProjectSession::create(&temp.path().join("game"), project).unwrap();

    let schema = call(
        &mut session,
        "describe_schema",
        json!({"topic": "entity", "entity_id": id}),
    );
    let attach = &schema["standard_components"]["mir.collider"]["attach"];
    assert_eq!(
        attach,
        &json!({"shapes": [{"kind": "box", "size": [6.0, 3.0]}]})
    );
    assert_eq!(session.editor.revision, 0);
    write_call(
        &mut session,
        "patch_entity",
        json!({"entity_id": id, "patch": {"components": {"mir.collider": attach}}}),
    );
    let revision = session.editor.revision;
    for (invalid, reason) in [
        (json!({"one_way": true}), "one_way"),
        (json!({"sensor": true}), "sensor"),
        (
            json!({"shapes": [{"kind": "polyline", "points": [[0, 0], [1, 0]]}]}),
            "polyline",
        ),
    ] {
        let error = try_write(
            &mut session,
            "patch_entity",
            json!({"entity_id": id, "patch": {"components": {"mir.collider": invalid}}}),
        )
        .unwrap_err();
        assert!(error.contains(reason), "{error}");
    }
    assert_eq!(session.editor.revision, revision);
    let read = call(&mut session, "get_entity", json!({"entity_id": id}));
    assert_eq!(&read["entity"]["components"]["mir.collider"], attach);

    // An unknown target must not silently yield a generic box.
    let error = execute(
        &mut session,
        "describe_schema",
        json!({"topic": "entity", "entity_id": Uuid::new_v4()}),
    )
    .err()
    .unwrap();
    assert!(error.contains("editing scene"), "{error}");
}

#[test]
fn an_agent_configures_v2_gravity_a_body_and_a_joint() {
    let (_temp, mut session) = project("empty");
    let mut sprite = |name: &str, kind: &str| {
        write_call(
            &mut session,
            "create_entity",
            json!({
                "template": "sprite", "name": name,
                "patch": {"body": {"kind": kind, "gravity": 9.8}}
            }),
        )["entity_id"]
            .clone()
    };
    let pin = sprite("Pin", "static");
    let bob = sprite("Bob", "dynamic");
    let targets =
        |session: &mut ProjectSession| call(session, "query_entities", json!({"joint_owner": bob}));
    assert_eq!(targets(&mut session)["total"], 0);
    let physics = call(&mut session, "describe_schema", json!({"topic": "physics"}));
    assert_eq!(physics["gravity"], json!(mir_engine::DEFAULT_GRAVITY));
    let mut joint = physics["joint"]["example"].clone();
    joint["target"] = pin.clone();
    let patch = json!({
        "entity_id": bob,
        "patch": {
            "components": {"mir.joint": joint},
            "body": {
                "mass": 2.5, "lock_rotation": true,
                "friction_combine": "average", "restitution_combine": "multiply"
            }
        },
    });
    let revision = session.editor.revision;
    let refused = try_write(&mut session, "patch_entity", patch.clone()).unwrap_err();
    assert!(refused.contains("v2"), "{refused}");
    assert_eq!(session.editor.revision, revision);
    let mut settings = json!(session.editor.project.settings);
    settings["physics"] = json!({"version": "v2", "gravity": [2.0, -1.5]});
    write_call(
        &mut session,
        "apply_edits",
        json!({"operations": [
            {"type": "set_physics_version", "version": "v2"},
            {"type": "update_settings", "settings": settings}
        ]}),
    );
    let info = call(&mut session, "project_info", json!({}));
    assert_eq!(info["physics"], settings["physics"]);
    let eligible = targets(&mut session);
    assert_eq!(eligible["total"], 1);
    assert_eq!(eligible["entities"][0]["id"], pin);
    write_call(&mut session, "patch_entity", patch);
    let read = call(&mut session, "get_entity", json!({"entity_id": bob}));
    let body = &read["entity"]["body"];
    assert_eq!(body["mass"], 2.5);
    assert_eq!(body["lock_rotation"], true);
    assert_eq!(body["friction_combine"], "average");
    assert_eq!(body["restitution_combine"], "multiply");
    assert_eq!(read["entity"]["components"]["mir.joint"], joint);

    let revision = session.editor.revision;
    let invalid = json!({
        "entity_id": bob, "patch": {"components": {"mir.joint": {"target": bob}}}
    });
    let refusal = try_write(&mut session, "patch_entity", invalid).unwrap_err();
    assert!(refusal.contains("mir.joint"), "{refusal}");
    assert_eq!(session.editor.revision, revision);
    let unchanged = call(&mut session, "get_entity", json!({"entity_id": bob}));
    assert_eq!(unchanged, read);
}

#[test]
fn force_cues_and_impulse_nodes_round_trip_without_a_script() {
    let (_temp, mut session) = project("empty");
    let crate_id = write_call(
        &mut session,
        "create_entity",
        json!({"template": "sprite", "name": "Crate", "patch": {"body": mir_engine::Body::default()}}),
    )["entity_id"]
        .clone();
    let physics = call(&mut session, "describe_schema", json!({"topic": "physics"}));
    let mut edits = physics["command_examples"].clone();
    let action = &mut edits[0]["sequences"][0]["cues"][0]["action"];
    assert_eq!(action["kind"], "gameplay");
    assert_eq!(action["command"]["kind"], "apply_force");
    action["command"]["entity"] = crate_id.clone();
    action["command"]["force"] = json!([-60.0, 15.0]);
    let operation = &mut edits[1]["graphs"][0]["nodes"][0]["operation"];
    assert_eq!(operation["kind"], "command");
    assert_eq!(operation["command"]["kind"], "apply_impulse");
    operation["command"]["entity"] = crate_id;
    operation["command"]["impulse"] = json!([0.5, -2.0]);

    let revision = session.editor.revision;
    for (edit, key) in [(&edits[0], "sequences"), (&edits[1], "graphs")] {
        let error =
            try_write(&mut session, "apply_edits", json!({"operations": [edit]})).unwrap_err();
        assert!(
            error.contains(edit[key][0]["name"].as_str().unwrap()),
            "{error}"
        );
    }
    assert_eq!(session.editor.revision, revision);
    write_call(
        &mut session,
        "apply_edits",
        json!({"operations": [physics["example"]]}),
    );
    // The second operation fails validation, so the valid first cue must not be installed.
    let mut bad = edits.clone();
    bad[1]["graphs"][0]["nodes"][0]["operation"]["command"]["impulse"] = json!([0, 1_000_001]);
    let error = try_write(&mut session, "apply_edits", json!({"operations": bad})).unwrap_err();
    assert!(
        error.contains(edits[1]["graphs"][0]["name"].as_str().unwrap()),
        "{error}"
    );
    assert!(session.editor.project.scene.sequences.is_empty());
    assert!(session.editor.project.scene.logic_graphs.is_empty());

    write_call(&mut session, "apply_edits", json!({"operations": edits}));
    write_call(&mut session, "save_project", json!({}));
    let root = session.root.clone();
    drop(session);
    let mut reopened = ProjectSession::open(&root).unwrap();
    assert!(!reopened.recovered);
    assert!(reopened.editor.project.scripts.is_empty());
    let scene = call(&mut reopened, "read", json!({"pointer": "/scene"}));
    assert_eq!(scene["value"]["sequences"], edits[0]["sequences"]);
    assert_eq!(scene["value"]["logic_graphs"], edits[1]["graphs"]);
}

#[test]
fn an_agent_creates_patches_undoes_and_saves_an_entity() {
    let (_temp, mut session) = project("empty");
    let info = call(&mut session, "project_info", json!({}));
    assert_eq!(info["revision"], 0);
    assert_eq!(info["unsaved"], false);

    let created = write_call(
        &mut session,
        "create_entity",
        json!({"template": "sprite", "name": "Lantern", "position": [2, 3, 0], "patch": {"components": {"mir.glow": {}}, "visual": {"color": [1, 0.5, 0, 1]}}}),
    );
    let id = created["entity_id"].clone();
    let entity = call(&mut session, "get_entity", json!({"entity_id": id}))["entity"].clone();
    assert_eq!(entity["name"], "Lantern");
    assert_eq!(entity["transform"]["position"], json!([2.0, 3.0, 0.0]));
    assert_eq!(entity["components"]["mir.glow"], json!({}));
    assert_eq!(entity["visual"]["color"], json!([1.0, 0.5, 0.0, 1.0]));
    // The merge kept the template's other visual fields.
    assert_eq!(entity["visual"]["size"], json!([1.0, 1.0, 1.0]));

    // Objects merge, null removes, and an unknown field is rejected with the accepted names.
    write_call(
        &mut session,
        "patch_entity",
        json!({"entity_id": id, "patch": {"components": {"mir.glow": null}, "transform": {"position": [5, 0, 0]}, "camera": {"zoom": 2}}}),
    );
    let entity = call(&mut session, "get_entity", json!({"entity_id": id}))["entity"].clone();
    assert!(entity["components"].get("mir.glow").is_none());
    assert_eq!(entity["transform"]["position"], json!([5.0, 0.0, 0.0]));
    assert_eq!(entity["transform"]["scale"], json!([1.0, 1.0, 1.0]));
    assert_eq!(entity["camera"]["zoom"], 2.0);
    let revision = session.editor.revision;
    let rejected = try_write(
        &mut session,
        "patch_entity",
        json!({"entity_id": id, "patch": {"colour": 1}}),
    )
    .err()
    .unwrap();
    assert!(
        rejected.contains("unknown field `colour`") && rejected.contains("`visual`"),
        "{rejected}"
    );
    assert_eq!(session.editor.revision, revision);

    let cameras = call(&mut session, "query_entities", json!({"has": ["camera"]}));
    assert_eq!(cameras["total"], 1);
    assert_eq!(cameras["entities"][0]["id"], id);
    assert_eq!(
        call(
            &mut session,
            "query_entities",
            json!({"name_contains": "lant", "parent": null})
        )["total"],
        1
    );
    assert_eq!(
        call(&mut session, "query_entities", json!({"has": ["body"]}))["total"],
        0
    );

    write_call(&mut session, "history", json!({"action": "undo"}));
    let entity = call(&mut session, "get_entity", json!({"entity_id": id}))["entity"].clone();
    assert_eq!(entity["components"]["mir.glow"], json!({}));
    assert!(entity.get("camera").is_none());
    write_call(&mut session, "history", json!({"action": "redo"}));

    assert_eq!(
        call(&mut session, "project_info", json!({}))["unsaved"],
        true
    );
    let saved = write_call(&mut session, "save_project", json!({}));
    assert_eq!(saved["saved"], true);
    let root = session.root.clone();
    drop(session);
    // A fresh session reads the saved files, as the editor or `mir check` would.
    let mut reopened = ProjectSession::open(&root).unwrap();
    assert!(!reopened.recovered);
    let entity = call(&mut reopened, "get_entity", json!({"entity_id": id}))["entity"].clone();
    assert_eq!(entity["camera"]["zoom"], 2.0);
    assert_eq!(entity["transform"]["position"], json!([5.0, 0.0, 0.0]));
}

#[test]
fn stale_revisions_and_bad_transactions_change_nothing() {
    let (_temp, mut session) = project("empty");
    let id = session.editor.project.id;
    let stale = execute(
        &mut session,
        "create_entity",
        json!({"project_id": id, "base_revision": 7, "template": "empty", "name": "Late"}),
    )
    .err()
    .unwrap();
    assert!(stale.contains("revision"), "{stale}");
    let wrong_project = execute(
        &mut session,
        "save_project",
        json!({"project_id": Uuid::new_v4(), "base_revision": 0}),
    );
    assert!(wrong_project.is_err());

    // The second operation is invalid, so the first one is not applied either.
    let rejected = execute(
        &mut session,
        "apply_edits",
        json!({"project_id": id, "base_revision": 0, "operations": [
            {"type": "create", "entity": Entity::empty("Kept", [0.; 3])},
            {"type": "delete", "id": Uuid::new_v4()},
        ]}),
    );
    assert!(rejected.is_err());
    let malformed = execute(
        &mut session,
        "apply_edits",
        json!({"project_id": id, "base_revision": 0, "operations": [{"type": "create"}, {"type": "teleport"}]}),
    )
    .err()
    .unwrap();
    assert!(malformed.starts_with("operations[0]"), "{malformed}");
    assert_eq!(session.editor.revision, 0);
    assert!(session.editor.project.scene.entities.is_empty());
    assert!(execute(&mut session, "launch_missiles", json!({})).is_err());
}

#[test]
fn apply_edits_is_one_undo_step_and_fills_new_ids() {
    let (_temp, mut session) = project("empty");
    let mut without_id = json!(Entity::empty("Crate", [1., 0., 0.]));
    without_id.as_object_mut().unwrap().remove("id");
    let applied = write_call(
        &mut session,
        "apply_edits",
        json!({"label": "Two crates", "operations": [
            {"type": "create", "entity": without_id},
            {"type": "create", "entity": Entity::sprite("Barrel", [2., 0., 0.], [1.; 3], [1.; 4])},
            {"type": "rename_scene", "name": "Yard"},
            {"type": "define_component", "name": "Health", "definition": {"fields": {"points": {"type": "number", "default": 3}}}},
        ]}),
    );
    assert_eq!(applied["revision"], 1);
    assert_eq!(applied["created"].as_array().unwrap().len(), 2);
    assert_eq!(session.editor.project.scene.entities.len(), 2);
    assert_eq!(session.editor.project.scene.name, "Yard");
    let crate_id = applied["created"][0].clone();
    write_call(
        &mut session,
        "patch_entity",
        json!({"entity_id": crate_id, "patch": {"components": {"Health": {"points": 5}}}}),
    );
    let components = call(
        &mut session,
        "describe_schema",
        json!({"topic": "components"}),
    );
    assert_eq!(
        components["components"]["Health"]["fields"]["points"]["default"],
        3.0
    );
    assert_eq!(
        call(
            &mut session,
            "read",
            json!({"pointer": "/scene/entities/0/components/Health/points"})
        )["value"],
        5.0
    );
    assert!(execute(&mut session, "read", json!({"pointer": "/nowhere"})).is_err());
    assert!(
        call(&mut session, "read", json!({}))["keys"]
            .as_array()
            .unwrap()
            .iter()
            .any(|key| key == "scene")
    );

    write_call(&mut session, "history", json!({"action": "undo"}));
    write_call(&mut session, "history", json!({"action": "undo"}));
    assert!(session.editor.project.scene.entities.is_empty());
    assert_eq!(session.editor.project.scene.name, "Main");
}

#[test]
fn import_registers_a_project_png_once_and_refuses_paths_outside_the_project() {
    let (temp, mut session) = project("empty");
    std::fs::create_dir_all(session.root.join("assets/art")).unwrap();
    std::fs::write(session.root.join("assets/art/dot.png"), PNG).unwrap();
    std::fs::write(temp.path().join("outside.png"), PNG).unwrap();

    let imported = write_call(
        &mut session,
        "import_texture",
        json!({"path": "assets/art/dot.png"}),
    );
    assert_eq!(imported["width"], 1);
    assert_eq!(imported["already_registered"], false);
    let again = write_call(
        &mut session,
        "import_texture",
        json!({"path": "assets/art/dot.png", "name": "Dot"}),
    );
    assert_eq!(again["texture_id"], imported["texture_id"]);
    assert_eq!(again["already_registered"], true);
    assert_eq!(again["revision"], imported["revision"]);

    let assets = call(&mut session, "list_assets", json!({}));
    assert_eq!(assets["textures"][0]["id"], imported["texture_id"]);
    assert_eq!(assets["textures"][0]["name"], "dot");
    // The content-addressed copy under assets/.mir-textures is MIR's own store, not a listed file.
    assert_eq!(
        assets["files"],
        json!([{"path": "assets/art/dot.png", "bytes": PNG.len()}])
    );

    for path in ["../outside.png", "/etc/hosts", "assets/../../outside.png"] {
        let refused = try_write(&mut session, "import_texture", json!({"path": path}));
        assert!(refused.is_err(), "{path} was read");
    }

    // A sprite can use the texture, and the project still validates and builds.
    let sprite = write_call(
        &mut session,
        "create_entity",
        json!({"template": "sprite", "name": "Dot", "patch": {"visual": {"texture": imported["texture_id"]}}}),
    );
    assert!(sprite["entity_id"].is_string());
    assert_eq!(call(&mut session, "check", json!({}))["ok"], true);
    let built = call(&mut session, "build", json!({}));
    assert_eq!(built["textures"], 1);
    assert!(session.root.join(".mir/export/game.json").is_file());
}

#[test]
fn run_is_deterministic_and_follows_input() {
    let (_temp, mut session) = project("platformer-2d");
    let players = call(
        &mut session,
        "query_entities",
        json!({"has": ["mir.player_controller"]}),
    );
    let player = players["entities"][0]["id"].clone();
    assert!(player.is_string(), "{players}");

    let idle = call(
        &mut session,
        "run",
        json!({"ticks": 40, "inspect": [player]}),
    );
    assert_eq!(idle["ticks"], 40);
    assert_eq!(idle["stopped_on_error"], false);
    assert_eq!(idle["diagnostics"], json!([]));
    let again = call(
        &mut session,
        "run",
        json!({"ticks": 40, "inspect": [player]}),
    );
    assert_eq!(idle["state_hash"], again["state_hash"]);

    let walking = call(
        &mut session,
        "run",
        // The runner walks right for half a second, then stands still on the starting platform.
        json!({"ticks": 40, "scene": "editing", "inputs": [{"ticks": 30, "move_x": 1}], "inspect": [player]}),
    );
    assert_ne!(idle["state_hash"], walking["state_hash"]);
    let x = |run: &Value| run["entities"][0]["position"][0].as_f64().unwrap();
    assert!(
        x(&walking) > x(&idle) + 0.5,
        "idle {} walking {}",
        x(&idle),
        x(&walking)
    );
    assert_eq!(walking["entities"][0]["entity"]["id"], player);

    // Running never edits the project.
    assert_eq!(session.editor.revision, 0);
    assert!(execute(&mut session, "run", json!({"ticks": 0})).is_err());
    assert!(
        execute(
            &mut session,
            "run",
            json!({"ticks": 10, "inputs": [{"ticks": 1, "fly": true}]})
        )
        .is_err()
    );
}

#[test]
fn the_catalog_marks_what_replaces_data_and_what_needs_permission() {
    let catalog = catalog();
    let annotation = |name: &str, key: &str| {
        catalog
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap_or_else(|| panic!("{name} missing"))["annotations"][key]
            .clone()
    };
    for name in [
        "project_info",
        "describe_schema",
        "query_entities",
        "get_entity",
        "read",
        "list_assets",
    ] {
        assert_eq!(annotation(name, "readOnlyHint"), true, "{name}");
    }
    for name in [
        "patch_entity",
        "apply_edits",
        "history",
        "save_project",
        "build",
        "export",
    ] {
        assert_eq!(annotation(name, "destructiveHint"), true, "{name}");
        assert_eq!(annotation(name, "readOnlyHint"), false, "{name}");
    }
    for name in ["create_entity", "import_texture", "check", "run", "debug"] {
        assert_eq!(annotation(name, "destructiveHint"), false, "{name}");
        assert_eq!(annotation(name, "readOnlyHint"), false, "{name}");
    }
    // Every listed tool is one the executor knows, and the other way round.
    let (_temp, mut session) = project("empty");
    for tool in &catalog {
        let name = tool["name"].as_str().unwrap();
        let outcome = execute(&mut session, name, json!({}));
        assert!(
            outcome.err().is_none_or(|error| error != "Unknown tool"),
            "{name}"
        );
    }

    assert_eq!(
        required_permissions("build", &json!({})),
        [Permission::Build]
    );
    assert_eq!(
        required_permissions("run", &json!({"ticks": 1})),
        [Permission::Run]
    );
    assert_eq!(
        required_permissions("export", &json!({})),
        [Permission::Export]
    );
    assert_eq!(
        required_permissions("check", &json!({"compile_scripts": true})),
        [Permission::Build]
    );
    assert!(required_permissions("check", &json!({})).is_empty());
    assert_eq!(
        required_permissions(
            "apply_edits",
            &json!({"operations": [{"type": "delete"}, {"type": "write_script"}]})
        ),
        [Permission::Scripts]
    );
    assert!(
        required_permissions("apply_edits", &json!({"operations": [{"type": "delete"}]}))
            .is_empty()
    );
    assert!(required_permissions("patch_entity", &json!({})).is_empty());
    // A debug session runs scripts when it starts, advances or replays; reading it does not.
    for action in ["start", "step", "restore"] {
        assert_eq!(
            required_permissions("debug", &json!({"action": action})),
            [Permission::Run],
            "{action}"
        );
    }
    for action in ["inspect", "save", "capture", "status", "stop"] {
        assert!(required_permissions("debug", &json!({"action": action})).is_empty());
    }
}

#[test]
fn define_event_through_apply_edits_and_describe_events() {
    let (_temp, mut session) = project("starter-2d");
    let player = session.editor.project.scene.entities[0].id;
    let scene = session.editor.project.scene.id;
    write_call(
        &mut session,
        "apply_edits",
        json!({"label": "Door bell", "operations": [
            {"type": "define_event", "name": "door_bell", "definition": {"fields": {
                "volume": {"type": "number", "default": 1},
                "room": {"type": "enum", "options": ["hall", "cellar"], "default": "hall"},
                "labels": {"type": "list", "item": {"type": "string"}, "max": 3, "default": ["hall"]},
            }}},
            {"type": "set_sequences", "scene": scene, "sequences": [{
                "id": uuid::Uuid::new_v4(), "name": "Ring", "repeat": true,
                "trigger": {"kind": "user_event", "event": "door_bell", "entity": player},
                "cues": [{"id": uuid::Uuid::new_v4(), "tick": 0, "action": {"kind": "release_camera"}}],
            }]},
        ]}),
    );
    let events = call(&mut session, "describe_schema", json!({"topic": "events"}));
    assert_eq!(
        events["events"]["door_bell"]["fields"]["room"]["options"],
        json!(["hall", "cellar"])
    );
    assert_eq!(events["limits"]["events_per_tick"], 256);
    assert_eq!(events["events"]["door_bell"]["fields"]["labels"]["default"], json!(["hall"]));
    assert!(
        events["field_types"]
            .as_array()
            .unwrap()
            .contains(&json!("list"))
    );
    assert_eq!(events["example"]["type"], "define_event");
    let rename = json!({ "operations": [
        {"type": "rename_event", "name": "door_bell", "new_name": "door_chime"},
    ]});
    assert_eq!(required_permissions("apply_edits", &rename), [Permission::Scripts]);
    write_call(&mut session, "apply_edits", rename);
    let events = call(&mut session, "describe_schema", json!({"topic": "events"}));
    assert!(events["events"].get("door_bell").is_none());
    assert_eq!(events["events"]["door_chime"]["aliases"], json!(["door_bell"]));
    let refused = try_write(
        &mut session,
        "apply_edits",
        json!({"operations": [{"type": "delete_event", "name": "door_chime"}]}),
    )
    .unwrap_err();
    assert!(refused.contains("Ring"), "{refused}");
}

#[test]
fn script_limits_are_summarized_and_set_through_update_settings() {
    let (_temp, mut session) = project("empty");
    let info = call(&mut session, "project_info", json!({}));
    assert_eq!(
        info["limits"]["script_limits"]["fuel_per_callback"],
        200_000
    );
    assert_eq!(info["limits"]["script_limits"]["consecutive_traps"], 3);
    let edits = call(&mut session, "describe_schema", json!({"topic": "edits"}));
    assert!(edits["notes"].to_string().contains("script_limits"));

    let mut settings = json!(session.editor.project.settings);
    settings["script_limits"] = json!({"fuel_per_callback": 1_000_000, "consecutive_traps": 10});
    write_call(
        &mut session,
        "apply_edits",
        json!({"operations": [{"type": "update_settings", "settings": settings}]}),
    );
    let limits = session.editor.project.settings.script_limits;
    assert_eq!(
        (
            limits.fuel_per_callback,
            limits.consecutive_traps,
            limits.commands_per_callback
        ),
        (1_000_000, 10, 256)
    );
    let info = call(&mut session, "project_info", json!({}));
    assert_eq!(
        info["limits"]["script_limits"]["fuel_per_callback"],
        1_000_000
    );

    settings["script_limits"] = json!({"memory_bytes": 64 * 1024 * 1024});
    let refused = try_write(
        &mut session,
        "apply_edits",
        json!({"operations": [{"type": "update_settings", "settings": settings}]}),
    )
    .unwrap_err();
    assert!(refused.contains("script_limits.memory_bytes"), "{refused}");
    write_call(&mut session, "history", json!({"action": "undo"}));
    assert_eq!(
        session.editor.project.settings.script_limits,
        Default::default()
    );
}

#[test]
fn an_agent_builds_places_updates_and_deletes_a_prefab() {
    let (_temp, mut session) = project("empty");
    let lamp = write_call(
        &mut session,
        "create_entity",
        json!({"template": "empty", "name": "Lamp", "patch": {"group": true}}),
    )["entity_id"]
        .clone();
    write_call(
        &mut session,
        "create_entity",
        json!({"template": "sprite", "name": "Bulb", "patch": {"parent": lamp, "visual": {"color": [1, 0, 0, 1]}}}),
    );
    let prefab = write_call(
        &mut session,
        "create_prefab",
        json!({"root_id": lamp, "name": "Lamp", "max_instances": 3}),
    )["prefab_id"]
        .clone();
    let placed = write_call(
        &mut session,
        "place_prefab",
        json!({"prefab_id": prefab, "position": [4, 0, 0]}),
    )["root_id"]
        .clone();
    let listed = call(&mut session, "list_prefabs", json!({}));
    let entry = &listed["prefabs"][0];
    assert_eq!(entry["max_instances"], 3);
    assert_eq!(entry["spawnable"], true);
    assert_eq!(entry["instances"].as_array().unwrap().len(), 2);
    let bulb = entry["nodes"][1]["id"].clone();
    // Patching the source node updates both instances in one Undo step.
    write_call(
        &mut session,
        "update_prefab",
        json!({"prefab_id": prefab, "node_id": bulb, "patch": {"visual": {"color": [0, 1, 0, 1]}}}),
    );
    let colours = |session: &ProjectSession| {
        session
            .editor
            .project
            .scene
            .entities
            .iter()
            .filter(|e| e.name == "Bulb")
            .map(|e| e.visual.as_ref().unwrap().color)
            .collect::<Vec<_>>()
    };
    assert_eq!(colours(&session), vec![[0., 1., 0., 1.]; 2]);
    write_call(&mut session, "history", json!({"action": "undo"}));
    assert_eq!(colours(&session), vec![[1., 0., 0., 1.]; 2]);
    let assets = call(&mut session, "list_assets", json!({}));
    assert_eq!(
        assets["prefabs"][0]["path"],
        format!("prefabs/{}.mircomposition", prefab.as_str().unwrap())
    );
    assert_eq!(
        call(&mut session, "check", json!({}))["warnings"],
        json!([])
    );
    write_call(
        &mut session,
        "unlink_prefab_instance",
        json!({"entity_id": placed}),
    );
    write_call(&mut session, "delete_prefab", json!({"prefab_id": prefab}));
    assert!(session.editor.project.prefabs.is_empty());
    assert!(
        session
            .editor
            .project
            .scene
            .entities
            .iter()
            .all(|e| e.prefab.is_none())
    );
}

#[test]
fn time_topic_timer_edits_and_the_debug_time_scale() {
    let (_temp, mut session) = project("empty");
    let info = call(&mut session, "project_info", json!({}));
    assert_eq!(info["limits"]["time"]["timers"], 32);
    assert_eq!(info["limits"]["time"]["tweens"], 64);
    assert_eq!(info["limits"]["time"]["max_time_scale"], 4.0);
    let overview = call(
        &mut session,
        "describe_schema",
        json!({"topic": "overview"}),
    );
    assert!(overview["topics"]["time"].is_string());
    let time = call(&mut session, "describe_schema", json!({"topic": "time"}));
    assert_eq!(time["easings"][0], "linear");
    assert_eq!(time["limits"]["max_ticks"], 216_000);
    assert_eq!(time["example"]["type"], "define_timer");
    assert_eq!(time["tween_cue_action"]["kind"], "tween");
    let edits = call(&mut session, "describe_schema", json!({"topic": "edits"}));
    let operations = edits["operations"].to_string();
    assert!(
        operations.contains("define_timer") && operations.contains("delete_timer"),
        "{operations}"
    );

    let scene = session.editor.project.scene.id;
    let timer = uuid::Uuid::new_v4();
    write_call(
        &mut session,
        "apply_edits",
        json!({"label": "Slow motion", "operations": [
            {"type": "define_event", "name": "wake", "definition": {"fields": {}}},
            {"type": "define_timer", "timer": {
                "id": timer, "name": "alarm", "ticks": 3, "repeat": false, "clock": "real", "event": "wake",
            }},
            {"type": "set_sequences", "scene": scene, "sequences": [{
                "id": uuid::Uuid::new_v4(), "name": "Slow", "repeat": false,
                "trigger": {"kind": "scene_started"},
                "cues": [
                    {"id": uuid::Uuid::new_v4(), "tick": 0, "action": {"kind": "gameplay",
                        "command": {"kind": "set_time_scale", "scale": 0.25}}},
                    {"id": uuid::Uuid::new_v4(), "tick": 0, "action": {"kind": "gameplay",
                        "command": {"kind": "start_timer", "timer": timer, "target": null}}},
                ],
            }]},
        ]}),
    );
    let time = call(&mut session, "describe_schema", json!({"topic": "time"}));
    assert_eq!(time["timers"][0]["name"], "alarm");
    let refused = try_write(
        &mut session,
        "apply_edits",
        json!({"operations": [{"type": "delete_timer", "id": timer}]}),
    )
    .unwrap_err();
    assert!(refused.contains("Slow"), "{refused}");
    let refused = try_write(
        &mut session,
        "apply_edits",
        json!({"operations": [{"type": "delete_event", "name": "wake"}]}),
    )
    .unwrap_err();
    assert!(refused.contains("alarm"), "{refused}");

    let mut debugger = crate::debug::Debugger::default();
    let document = crate::tools::Document {
        project: &session.editor.project,
        root: &session.root,
        revision: session.editor.revision,
    };
    let started = debugger
        .call(&document, json!({"action": "start"}))
        .unwrap();
    assert_eq!(started["session"]["time_scale"], 1.0);
    let stepped = debugger
        .call(&document, json!({"action": "step", "ticks": 5}))
        .unwrap();
    assert_eq!(stepped["session"]["time_scale"], 0.25);
    let names = stepped["events"].to_string();
    assert!(names.contains("wake"), "{names}");
}

#[test]
fn merge_patches_keep_null_component_fields_and_still_remove_components() {
    let (_temp, mut session) = project("empty");
    write_call(
        &mut session,
        "apply_edits",
        json!({"operations": [{"type": "define_component", "name": "Link", "definition": {"fields": {
            "target": {"type": "entity"},
            "tex": {"type": "asset", "asset": "texture"},
            "n": {"type": "number", "default": 1.0},
        }}}]}),
    );
    let link = |session: &mut ProjectSession, id: &Value| {
        call(session, "get_entity", json!({"entity_id": id}))["entity"]["components"]["Link"].clone()
    };
    let a = write_call(
        &mut session,
        "create_entity",
        json!({"template": "sprite", "name": "A", "patch": {"components": {"Link": {"target": null, "tex": null, "n": 2.0}}}}),
    )["entity_id"]
        .clone();
    assert_eq!(link(&mut session, &a), json!({"target": null, "tex": null, "n": 2.0}));
    let created = write_call(
        &mut session,
        "apply_edits",
        json!({"operations": [{"type": "create", "entity": {"name": "B", "components": {"Link": {"target": a, "tex": null, "n": 3.0}}}}]}),
    )["created"][0]
        .clone();
    assert_eq!(link(&mut session, &created)["target"], a);
    // Null clears one field and leaves the others.
    write_call(
        &mut session,
        "patch_entity",
        json!({"entity_id": created, "patch": {"components": {"Link": {"target": null}}}}),
    );
    assert_eq!(link(&mut session, &created), json!({"target": null, "tex": null, "n": 3.0}));
    // Null in place of the component still removes it.
    write_call(
        &mut session,
        "patch_entity",
        json!({"entity_id": created, "patch": {"components": {"Link": null}}}),
    );
    assert_eq!(link(&mut session, &created), Value::Null);
}

#[test]
fn edits_that_change_nothing_add_no_revision() {
    let (_temp, mut session) = project("empty");
    let lamp = write_call(
        &mut session,
        "create_entity",
        json!({"template": "sprite", "name": "Lamp"}),
    )["entity_id"]
        .clone();
    let revision = session.editor.revision;
    let undo = session.editor.next_history_id(false);
    let reply = write_call(&mut session, "patch_entity", json!({"entity_id": lamp, "patch": {}}));
    assert_eq!(reply["revision"], revision);
    let reply = write_call(
        &mut session,
        "patch_entity",
        json!({"entity_id": lamp, "patch": {"name": "Lamp"}}),
    );
    assert_eq!(reply["revision"], revision);
    assert_eq!(session.editor.revision, revision);
    assert_eq!(session.editor.next_history_id(false), undo);

    write_call(
        &mut session,
        "create_prefab",
        json!({"root_id": lamp, "name": "Lamp"}),
    );
    write_call(
        &mut session,
        "patch_entity",
        json!({"entity_id": lamp, "patch": {"visual": {"color": [0, 1, 0, 1]}}}),
    );
    let overrides = |session: &ProjectSession| {
        session.editor.project.scene.entities.iter().find(|e| json!(e.id) == lamp).unwrap()
            .prefab.as_ref().unwrap().overrides.clone()
    };
    let recorded = overrides(&session);
    assert!(!recorded.is_empty());
    let revision = session.editor.revision;
    let refused = try_write(
        &mut session,
        "prefab_overrides",
        json!({"action": "apply", "entity_id": lamp, "pointers": ["/nope"]}),
    )
    .unwrap_err();
    assert!(refused.contains("/nope") && refused.contains(&recorded[0]), "{refused}");
    assert_eq!(session.editor.revision, revision);
    // The same edits through apply_edits are refused by the editor core.
    for kind in ["apply_prefab_overrides", "revert_prefab_overrides"] {
        let refused = try_write(
            &mut session,
            "apply_edits",
            json!({"operations": [{"type": kind, "entity": lamp, "pointers": ["/nope"]}]}),
        )
        .unwrap_err();
        assert!(refused.contains("Not overridden on this entity: /nope"), "{kind}: {refused}");
        assert_eq!(session.editor.revision, revision);
    }
    write_call(
        &mut session,
        "prefab_overrides",
        json!({"action": "revert", "entity_id": lamp, "pointers": recorded}),
    );
    assert!(overrides(&session).is_empty());
}

#[test]
fn wrongly_typed_optional_arguments_are_refused() {
    let (_temp, mut session) = project("empty");
    for (name, arguments, message) in [
        ("read", json!({"pointer": 5}), "pointer must be a string"),
        ("describe_schema", json!({"topic": 5}), "topic must be a string"),
        (
            "describe_schema",
            json!({"topic": "entity", "entity_id": "bad"}),
            "entity_id must be a UUID",
        ),
        (
            "describe_schema",
            json!({"topic": "physics", "entity_id": Uuid::new_v4()}),
            "entity_id is only available for the entity topic",
        ),
        ("check", json!({"compile_scripts": 1}), "compile_scripts must be a boolean"),
        ("check", json!({"compile_scripts": "yes"}), "compile_scripts must be a boolean"),
    ] {
        let error = execute(&mut session, name, arguments).err().unwrap();
        assert_eq!(error, message);
    }
    // Null still means not given.
    assert_eq!(call(&mut session, "check", json!({"compile_scripts": null}))["scripts_compiled"], false);
    assert!(call(&mut session, "read", json!({"pointer": null}))["keys"].is_array());
}

fn copy_folder(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_folder(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

#[test]
fn run_takes_the_clicks_of_a_replay_input_file() {
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/nightwatch-harbour");
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("harbour");
    copy_folder(&example, &root);
    let mut session = ProjectSession::open(&root).unwrap();
    let inputs: Value =
        serde_json::from_slice(&std::fs::read(root.join("profile-inputs.json")).unwrap()).unwrap();
    assert!(inputs[0]["clicked_button"].is_string(), "{inputs}");
    let ticks: u64 = inputs.as_array().unwrap().iter().map(|s| s["ticks"].as_u64().unwrap()).sum();
    let clicked = call(&mut session, "run", json!({"ticks": ticks, "inputs": inputs}));
    let mut without = inputs.clone();
    for segment in without.as_array_mut().unwrap() {
        segment.as_object_mut().unwrap().remove("clicked_button");
    }
    let unclicked = call(&mut session, "run", json!({"ticks": ticks, "inputs": without}));
    // The title screen's button starts the game; without the click the game stays on it.
    assert_ne!(clicked["scene"], unclicked["scene"]);
    assert_ne!(clicked["state_hash"], unclicked["state_hash"]);
    // The same trace replayed the way `mir replay` reads it gives the same state.
    let trace = mir_engine::runtime::exposure_trace::read_inputs(
        std::fs::File::open(root.join("profile-inputs.json")).unwrap(),
    )
    .unwrap();
    let (game, _) = compiler::PackagePlan::new(&session.editor.project, compiler::Entry::Export)
        .unwrap()
        .build(&root)
        .unwrap();
    let mut runtime = Runtime::new(&game.project).unwrap();
    for input in trace {
        runtime.step(FrameClip::EXPOSURE_TICK_SECONDS, input);
    }
    assert_eq!(clicked["state_hash"], json!(state_hash(&runtime).unwrap()));
}

#[test]
fn export_folders_resolve_next_to_the_project_and_never_inside_it() {
    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().canonicalize().unwrap();
    let root = parent.join("game");
    std::fs::create_dir_all(root.join("scenes")).unwrap();
    for inside in [
        root.clone(),
        root.join("scenes"),
        root.join("scenes/new/deeper"),
        PathBuf::from("game/out"),
    ] {
        let error = export_folder(&root, &inside).unwrap_err();
        assert!(error.contains("inside the project folder"), "{inside:?}: {error}");
    }
    assert_eq!(export_folder(&root, Path::new("builds")).unwrap(), parent.join("builds"));
    assert_eq!(
        export_folder(&root, &parent.join("builds/web")).unwrap(),
        parent.join("builds/web")
    );
    assert!(export_folder(&root, Path::new("../elsewhere")).is_err());
    assert!(export_folder(&root, Path::new("")).is_err());
    #[cfg(unix)]
    {
        // A link that points into the project does not hide it.
        std::os::unix::fs::symlink(root.join("scenes"), parent.join("link")).unwrap();
        let error = export_folder(&root, &parent.join("link/out")).unwrap_err();
        assert!(error.contains("inside the project folder"), "{error}");
    }
}

#[test]
fn export_refuses_a_folder_inside_the_project_before_writing() {
    let (_temp, mut session) = project("empty");
    let runtime = tempfile::tempdir().unwrap();
    let output = session.root.join("out");
    let error = execute(
        &mut session,
        "export",
        json!({"target": "web", "output": output, "runtime": runtime.path()}),
    )
    .err()
    .unwrap();
    assert!(error.contains("inside the project folder"), "{error}");
    assert!(!output.exists());
}

#[test]
fn bindings_are_described_and_set_through_update_settings() {
    let (_temp, mut session) = project("empty");
    let input = call(&mut session, "describe_schema", json!({"topic": "input"}));
    let bindings = &input["bindings"];
    assert_eq!(bindings["current"][0], json!(["KeyA", "ArrowLeft"]));
    assert!(bindings["key_names"].as_array().unwrap().contains(&json!("MetaLeft")));
    assert!(bindings["reserved_keys"].as_array().unwrap().contains(&json!("Escape")));
    assert_eq!(bindings["pad_buttons"][0], "Pad:South");
    assert_eq!(bindings["touch_zones"][8], "Touch:BottomRight");

    let mut settings = json!(session.editor.project.settings);
    settings["bindings"] = bindings["example"].clone();
    write_call(
        &mut session,
        "apply_edits",
        json!({"operations": [{"type": "update_settings", "settings": settings}]}),
    );
    let row = &session.editor.project.settings.bindings.0[6];
    assert_eq!(row.sources().collect::<Vec<_>>(), ["KeyE", "Enter"]);
    assert_eq!(
        call(&mut session, "read", json!({"pointer": "/settings/bindings/6"}))["value"],
        json!({"name": "interact", "sources": ["KeyE", null, "Enter"]})
    );
    assert_eq!(
        call(&mut session, "read", json!({"pointer": "/settings/bindings/7"}))["value"],
        bindings["example"][7]
    );
    assert!(session.editor.project.settings.bindings.uses_pad());
    let updated = call(&mut session, "describe_schema", json!({"topic": "input"}));
    assert_eq!(updated["bindings"]["custom_actions"], json!(["interact", "aim"]));
    let sample = call(
        &mut session,
        "run",
        json!({"ticks": 1, "inputs": [updated["frame_segment"]]}),
    );
    assert_eq!(sample["ticks"], 1);
    assert!(sample.get("warnings").is_none());

    for (rows, error) in [
        (json!([{"name": "open", "keys": ["Escape", null]}]), "Escape"),
        (json!([{"name": "open", "keys": ["KeyE"]}]), "two key slots"),
    ] {
        settings["bindings"] = rows;
        let refused = try_write(
            &mut session,
            "apply_edits",
            json!({"operations": [{"type": "update_settings", "settings": settings}]}),
        )
        .unwrap_err();
        assert!(refused.contains(error), "{refused}");
    }
}
