use mir_engine::{Project, input::InputFrame, package::GamePackage, runtime::exposure_trace};
use std::{fs, process::Command};

#[test]
fn authority_cli_releases_its_inputs_and_rejects_an_invalid_replay() {
    let directory = tempfile::tempdir().unwrap();
    let game = directory.path().join("game.json");
    let authority = directory.path().join("authority.json");
    let replay = directory.path().join("replay.json");
    let mut project = Project::new("Authority CLI".into(), "empty").unwrap();
    project.settings.two_dimensional = true;
    project.settings.bindings.add("engage").unwrap();
    project.scene = serde_json::from_str(include_str!(
        "../../../examples/pressure-plate-room/scenes/main.mirscene"
    ))
    .unwrap();
    let mut source = GamePackage::new(project);
    fs::write(&game, source.to_json().unwrap()).unwrap();
    let run = |verb: &str, first: &std::path::Path, second: &std::path::Path| {
        Command::new(env!("CARGO_BIN_EXE_mir-server"))
            .arg(verb)
            .arg(first)
            .arg(second)
            .output()
            .unwrap()
    };
    assert!(!run("pack", &game, &authority).status.success());
    assert!(!authority.exists());
    source.record_pool_plan().unwrap();
    fs::write(&game, source.to_json().unwrap()).unwrap();
    assert!(run("pack", &game, &authority).status.success());
    let packed = fs::read(&authority).unwrap();
    assert!(!run("pack", &game, &authority).status.success());
    assert_eq!(fs::read(&authority).unwrap(), packed);

    let boundary = serde_json::json!({"ticks":1,"move_x":1,"move_y":-1,"jump":false});
    for (x, y) in [(2., 0.), (-1.001, 0.), (0., 1.001), (0., -2.)] {
        let segments = serde_json::json!([
            boundary,
            {"ticks":1,"move_x":x,"move_y":y,"jump":false}
        ]);
        fs::write(&replay, serde_json::to_vec(&segments).unwrap()).unwrap();
        let invalid = run("replay", &authority, &replay);
        assert!(!invalid.status.success(), "accepted {x}, {y}");
        assert!(
            invalid.stdout.is_empty(),
            "invalid trace emitted a partial replay"
        );
        assert!(
            String::from_utf8_lossy(&invalid.stderr).contains("input exceeds movement"),
            "{}",
            String::from_utf8_lossy(&invalid.stderr)
        );
    }
    fs::write(&replay, serde_json::to_vec(std::slice::from_ref(&boundary)).unwrap()).unwrap();
    let valid = run("replay", &authority, &replay);
    assert!(valid.status.success(), "{valid:?}");
    assert_eq!(String::from_utf8(valid.stdout).unwrap().lines().count(), 2);

    // Never mix diagnostics into the JSONL replay stream or emit one per held tick.
    let mut typo = boundary.clone();
    typo["actions"] = serde_json::json!(["unknown_press"]);
    let mut held = typo.clone();
    held["ticks"] = 3.into();
    fs::write(&replay, serde_json::to_vec(&[held, typo]).unwrap()).unwrap();
    let warned = run("replay", &authority, &replay);
    assert!(warned.status.success(), "{warned:?}");
    let warnings = String::from_utf8(warned.stderr).unwrap();
    assert_eq!(warnings.matches("unknown_press").count(), 1, "{warnings}");
    let mut original = boundary;
    original["ticks"] = 4.into();
    fs::write(&replay, serde_json::to_vec(&[original]).unwrap()).unwrap();
    let reference = run("replay", &authority, &replay);
    assert!(reference.status.success() && reference.stderr.is_empty());
    assert_eq!(warned.stdout, reference.stdout);

    // A second segment with a slot valid for the wire but absent from this
    // project must abort the *entire* replay before publishing even tick zero.
    let indexed = |last| {
        let mut bytes = Vec::new();
        exposure_trace::write_frames(&mut bytes, &[InputFrame::default(), last]).unwrap();
        fs::write(&replay, bytes).unwrap();
        run("replay", &authority, &replay)
    };
    let mut frame = InputFrame::default();
    frame.actions.insert(0);
    frame.analog[0] = 16384;
    frame.device.push_text("가");
    let accepted = indexed(frame);
    assert!(accepted.status.success(), "{accepted:?}");
    let ticks = String::from_utf8(accepted.stdout).unwrap();
    let tick: serde_json::Value = serde_json::from_str(ticks.lines().nth(2).unwrap()).unwrap();
    assert!(tick["events"].as_array().unwrap().contains(&serde_json::json!({
        "action_changed": {"action": {"custom": 0}, "pressed": true}
    })));
    frame.actions.insert(1);
    let rejected = indexed(frame);
    assert!(!rejected.status.success());
    assert!(rejected.stdout.is_empty());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("undeclared action"));

    fs::write(
        &replay,
        include_bytes!("../../../examples/pressure-plate-room/replay.json"),
    )
    .unwrap();
    let result = run("replay", &authority, &replay);
    assert!(result.status.success());
    let samples = String::from_utf8(result.stdout).unwrap();
    assert_eq!(samples.lines().count(), 246);
    assert!(samples.contains("door_opened"));
    fs::remove_file(&authority).unwrap();
    fs::remove_file(&replay).unwrap();
    fs::remove_file(&game).unwrap();
}
