//! End-to-end checks for capture, replay, and checkpoint restoration.
use mir_engine::{
    Project,
    input::{Bindings, DeviceInput, FrameEdges, InputFrame, TouchPhase, sources::PadState},
    runtime::{
        Runtime,
        checkpoint::{self, Action, Trace},
        exposure_trace,
    },
};

fn controller(axis: f32) -> PadState {
    PadState {
        axes: [axis, 0., 0., 0.],
        ..Default::default()
    }
}

fn bindings() -> Bindings {
    let mut bindings = Bindings::default();
    bindings.add("aim").unwrap();
    let action = bindings.0.last_mut().unwrap();
    action.set_source(0, Some("PadAxis:LeftStickX+".into()));
    action.set_source(1, Some("KeyQ".into()));
    action.deadzone = 300;
    bindings.0[0].set_source(1, Some("Touch:Left".into()));
    bindings.validate().unwrap();
    bindings
}

#[test]
fn analog_edges_and_opposing_controls_are_resolved_once_per_action() {
    let bindings = bindings();
    let mut device = DeviceInput::default();
    device.set_pad(0, Some(controller(0.299)));
    let low = bindings.sample_frame(&device, |_| false);
    assert_eq!(low.action_value(0), 0.);
    device.set_pad(0, Some(controller(0.3)));
    let edge = bindings.sample_frame(&device, |_| false);
    assert!(bindings.pad_holds_binding(&device.pads[0].unwrap().state()));
    assert!(edge.actions.contains(0));
    assert_eq!(edge.analog[0], 9830);
    assert_eq!(
        bindings
            .sample_frame(&device, |k| k == "KeyQ")
            .action_value(0),
        1.
    );
    let mut taps = FrameEdges::default();
    taps.observe(&low, &edge);
    taps.observe(&edge, &low);
    let mut consumed = low;
    taps.consume(&mut consumed);
    assert_eq!(consumed.action_value(0), edge.action_value(0));
    let mut released = low;
    taps.consume(&mut released);
    assert_eq!(released, low);

    device.touch(55, 0.2, 0.5, TouchPhase::Start);
    let left = bindings.0[0].source(0).unwrap();
    let right = bindings.0[1].source(0).unwrap();
    assert_eq!(bindings.sample_frame(&device, |_| false).move_x, -1.);
    assert_eq!(
        bindings
            .sample_frame(&device, |key| key == left || key == right)
            .move_x,
        0.
    );
    device.touch(55, 0.2, 0.5, TouchPhase::Cancel);
    assert_eq!(bindings.sample_frame(&device, |_| false).move_x, 0.);
}

#[test]
fn live_frames_replay_and_cold_restore_agree_through_the_last_tick() {
    let mut project = Project::new("frame replay".into(), "platformer-2d").unwrap();
    project.settings.bindings = bindings();
    let bindings = &project.settings.bindings;
    let mut device = DeviceInput::default();
    device.set_viewport(1600., 800.);
    device.set_pointer(1., 0.);
    device.set_pad(0, Some(controller(0.61)));
    device.set_pad(3, Some(controller(-0.72)));
    device.push_text("편집기");
    device.add_wheel(-0.5, 1.);
    device.touch(1, 0.1, 0.5, TouchPhase::Start);
    let first = bindings.sample_frame(&device, |_| false);
    device.finish_tick();
    let next = bindings.sample_frame(&device, |_| false);
    assert_eq!(next.device.text(), "");
    assert_eq!(next.device.wheel, [0, 0]);
    assert!(next.device.pads[3].unwrap().axes[0] < 0);
    device.touch(1, 0.1, 0.5, TouchPhase::End);
    device.set_pad(0, None);
    let last = bindings.sample_frame(&device, |_| false);
    let frames = [first, next, next, next, last];
    let mut bytes = Vec::new();
    exposure_trace::write_frames(&mut bytes, &frames).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(json["version"], 2);
    assert_eq!(json["segments"].as_array().unwrap().len(), 3);
    assert_eq!(json["segments"][1]["ticks"], 3);
    let mut calls = 0;
    let mut live = Runtime::new(&project).unwrap();
    let decoded = exposure_trace::read_frames_checked(&bytes[..], |input| {
        calls += 1;
        let frame = live.input_frame(input);
        frame.validate(live.action_count())?;
        Ok(frame)
    })
    .unwrap();
    assert_eq!(calls, 3);
    assert_eq!(decoded, frames);
    let mut trace = Trace::default();
    let mut replay = Runtime::new(&project).unwrap();
    let mut observed_press = false;
    for (captured, read) in frames.iter().zip(&decoded) {
        let camera = live.play_camera().unwrap_or_default();
        let expected = [
            camera.center[0] + 2. * camera.zoom,
            camera.center[1] + camera.zoom,
        ];
        live.step_frame(1. / 60., captured);
        trace.record(Action::Frame(*captured)).unwrap();
        replay.step_frame(1. / 60., read);
        assert_eq!(live.last_input(), captured);
        assert_eq!(live.pointer_world(), Some(expected));
        assert_eq!(live.events.current(), replay.events.current());
        observed_press |= live
            .events
            .current()
            .iter()
            .any(|e| matches!(e, mir_engine::runtime::events::Event::ActionChanged { .. }));
    }
    assert!(observed_press);
    let game = checkpoint::game_id(&project).unwrap();
    let bytes = checkpoint::encode(&game, 7, &trace, &live).unwrap();
    let envelope: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let payload: serde_json::Value =
        serde_json::from_str(envelope["payload"].as_str().unwrap()).unwrap();
    assert_eq!(payload["version"], 5);
    assert_eq!(payload["trace"]["runs"].as_array().unwrap().len(), 3);
    let (generation, loaded, restored) = checkpoint::restore(&project, &game, &bytes).unwrap();
    assert_eq!(generation, 7);
    assert_eq!(loaded.preview_at(&project, 1).unwrap().last_input(), &first);
    assert_eq!(restored.last_input(), &last);
    assert_eq!(restored.pointer_world(), live.pointer_world());
    assert_eq!(
        checkpoint::state_hash(&restored).unwrap(),
        checkpoint::state_hash(&live).unwrap()
    );
    assert_eq!(
        checkpoint::state_hash(&live).unwrap(),
        checkpoint::state_hash(&replay).unwrap()
    );
}

#[test]
fn touch_world_replays_without_a_pointer_across_split_cameras() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use mir_engine::{
        Entity,
        camera::{Camera2D, CameraFraming2D},
        input::MAX_TOUCHES,
    };
    let mut project = Project::new("Touch split".into(), "empty").unwrap();
    // This import alone must keep the raw device sample in recorded frames.
    let path = "scripts/aim.rs";
    let module = wat::parse_str(
        r#"(module
        (import "mir_v2" "input_touch_world" (func $world (param i32 i32) (result i32)))
        (memory (export "memory") 1)
        (func (export "mir_fixed_update") (param f32 f32 f32 i32)
            (drop (call $world (i32.const 0) (i32.const 0)))))"#,
    )
    .unwrap();
    project.scripts.insert(path.into(), "// Fixture".into());
    project
        .rust_modules
        .insert(path.into(), STANDARD.encode(module));
    project.settings.two_dimensional = true;
    project.scene.entities.clear();
    for (name, x, left) in [("Left", 0., 0.), ("Right", 10., 0.5)] {
        let mut camera = Entity::empty(name, [x, 0., 0.]);
        if left == 0. {
            camera.script = Some(path.into());
        }
        camera.camera = Some(Camera2D {
            primary: left == 0.,
            zoom: 2.,
            framing: CameraFraming2D {
                viewport: Some([left, 0., 0.5, 1.]),
                ..Default::default()
            },
            ..Default::default()
        });
        project.scene.entities.push(camera);
    }
    let mut live = Runtime::new(&project).unwrap();
    let mut frame = InputFrame::default();
    frame.device.set_viewport(800., 400.);
    for slot in 0..=MAX_TOUCHES {
        let x = if slot % 2 == 0 { 0.25 } else { 0.75 };
        frame.device.touch(slot as u64, x, 0.5, TouchPhase::Start);
    }
    live.step_frame(1. / 60., &frame);
    assert_eq!(live.pointer_world(), None);
    assert_eq!(live.touch_world(MAX_TOUCHES), None);
    assert_eq!(live.touch_world(usize::MAX), None);
    let mut trace = Trace::default();
    let observed = live.observed_frame(&frame);
    assert_eq!(observed, frame);
    trace.record(Action::Frame(observed)).unwrap();
    let game = checkpoint::game_id(&project).unwrap();
    let bytes = checkpoint::encode(&game, 5, &trace, &live).unwrap();
    let (_, _, replay) = checkpoint::restore(&project, &game, &bytes).unwrap();
    for slot in 0..MAX_TOUCHES {
        let [x, y] = live.touch_world(slot).unwrap();
        let center = if slot % 2 == 0 { 0. } else { 10. };
        assert!((x - center).abs() < 0.001 && y.abs() < 0.001);
        assert_eq!(replay.touch_world(slot), Some([x, y]));
    }

    frame.device.finish_tick();
    frame.device.touch(0, 0.25, 0.5, TouchPhase::End);
    frame.device.touch(1, 0.75, 0.5, TouchPhase::Cancel);
    live.step_frame(1. / 60., &frame);
    for slot in 0..2 {
        assert_eq!(live.touch_world(slot), replay.touch_world(slot));
    }
    frame.device.finish_tick();
    live.step_frame(1. / 60., &frame);
    assert_eq!(live.touch_world(0), None);
    assert_eq!(live.touch_world(1), None);
    assert_eq!(live.touch_world(2), replay.touch_world(2));
    frame.device.touch(99, 0.75, 0.5, TouchPhase::Start);
    live.step_frame(1. / 60., &frame);
    assert_eq!(live.touch_world(0), replay.touch_world(1));
    live.step_frame(1. / 60., &InputFrame::default());
    assert!((0..MAX_TOUCHES).all(|slot| live.touch_world(slot).is_none()));
}

#[test]
fn touch_world_uses_rotated_virtual_resolution_and_resets_on_scene_entry() {
    use mir_engine::{
        Entity, UiKind,
        authoring::{SceneLink, Trigger},
        camera::{Camera2D, CameraFraming2D, ResolutionPolicy},
    };
    let mut project = Project::new("Touch framing".into(), "empty").unwrap();
    project.settings.two_dimensional = true;
    let mut camera = Entity::empty("Camera", [0.; 3]);
    camera.camera = Some(Camera2D {
        primary: true,
        zoom: 3.,
        framing: CameraFraming2D {
            virtual_resolution: Some([320, 180]),
            resolution_policy: ResolutionPolicy::IntegerScale,
            rotation: std::f32::consts::FRAC_PI_2,
            clip: Some([0.25, 0., 0.5, 1.]),
            ..Default::default()
        },
        ..Default::default()
    });
    let button = Entity::ui_control(UiKind::Button, [0.; 3]);
    let id = button.id;
    project.scene.entities = vec![camera, button];
    project.flow.links.push(SceneLink {
        from: project.scene.id,
        to: project.scene.id,
        trigger: Trigger::Button(id),
        loading: None,
    });
    let mut runtime = Runtime::new(&project).unwrap();
    let mut frame = InputFrame::default();
    frame.device.set_viewport(800., 600.);
    frame.device.touch(1, 0.65, 0.5, TouchPhase::Start);
    frame.device.touch(2, 0.5, 0.05, TouchPhase::Start); // black bar
    frame.device.touch(3, 0.25, 0.5, TouchPhase::Start); // clipped
    runtime.step_frame(1. / 60., &frame);
    let [x, y] = runtime.touch_world(0).unwrap();
    assert!(x.abs() < 0.001 && (y - 2.).abs() < 0.001);
    assert_eq!(runtime.touch_world(1), None);
    assert_eq!(runtime.touch_world(2), None);
    frame.clicked_button = Some(id);
    runtime.step_frame(1. / 60., &frame);
    assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
    assert_eq!(runtime.touch_world(0), None);
    runtime.step_frame(1. / 60., &InputFrame::default());
    assert_eq!(runtime.touch_world(0), None);
}

#[test]
fn malformed_or_ambiguous_recordings_never_reach_playback() {
    for json in [
        r#"[{"ticks":1,"move_x":0,"move_y":0,"jump":false,"frame":{}}]"#,
        r#"{"version":1,"segments":[{"ticks":1,"frame":{}}]}"#,
        r#"{"version":2,"segments":[{"ticks":0,"frame":{}}]}"#,
        r#"{"version":2,"segments":[{"ticks":36001,"frame":{}}]}"#,
        r#"{"version":2,"segments":[{"ticks":1,"frame":{"move_y":1.001}}]}"#,
        r#"{"version":2,"segments":[{"ticks":1,"frame":{"device":{"viewport":[0,80]}}}]}"#,
        r#"{"version":2,"segments":[{"ticks":1,"frame":{"device":{"mouse_buttons":32}}}]}"#,
        r#"{"version":2,"segments":[{"ticks":1,"frame":{"analog":[-32768]}}]}"#,
    ] {
        assert!(
            exposure_trace::input_count(json.as_bytes()).is_err(),
            "{json}"
        );
    }
    let mut frame = InputFrame::default();
    frame.actions.insert(0);
    frame.actions.insert(63);
    let mask = serde_json::to_value(frame).unwrap();
    assert_eq!(mask["actions"], "9223372036854775809");
    assert_eq!(serde_json::from_value::<InputFrame>(mask).unwrap(), frame);
    frame.validate(64).unwrap();
    assert!(frame.validate(63).is_err());
    assert!(frame.validate(65).is_err());
    let mut d = DeviceInput::default();
    d.push_text(&"한".repeat(22));
    assert_eq!(d.text(), "한".repeat(21));
    let serialized = serde_json::json!({"text":"한".repeat(22)});
    assert!(serde_json::from_value::<DeviceInput>(serialized).is_err());
}

/// A host can reproduce this fixture without reading a device or owning a window.
#[test]
fn live_menu_policy_preserves_routing_pause_and_recorded_replay() {
    use mir_engine::{Entity, UiKind, authoring::{SceneLink, Trigger}};
    let mut project = Project::new("Menu".into(), "empty").unwrap();
    project.settings.two_dimensional = true;
    let menu = project.scene.id;
    let button = Entity::ui_control(UiKind::Button, [0., 0., 0.2]);
    let click = InputFrame {
        clicked_button: Some(button.id),
        ..Default::default()
    };
    project.scene.entities.push(button);
    let room = Project::new("Room".into(), "platformer-2d").unwrap().scene;
    let room_id = room.id;
    let loading = Project::new("Loading".into(), "empty").unwrap().scene;
    let loading_id = loading.id;
    project.flow.scenes.extend([room, loading]);
    project.flow.links.push(SceneLink {
        from: menu, to: room_id, trigger: Trigger::Button(click.clicked_button.unwrap()),
        loading: Some(loading_id),
    });
    let mut runtime = Runtime::new(&project).unwrap();
    // The outgoing title button captures navigation but does not stop ticks.
    let original = runtime.live_input_policy();
    assert!(original.capture_navigation && original.advance_simulation);
    let mut trace = Trace::default();
    trace.record(Action::Frame(click)).unwrap();
    runtime.step_frame(1. / 60., &click);
    assert_eq!(runtime.active_scene().id, loading_id);
    assert!(!runtime.live_input_policy().capture_navigation);
    runtime.toggle_settings();
    trace.record(Action::ToggleSettings).unwrap();
    let paused_hash = checkpoint::state_hash(&runtime).unwrap();
    let generation = runtime.scene_generation;
    for _ in 0..60 {
        let policy = runtime.live_input_policy();
        assert!(policy.capture_navigation && !policy.advance_simulation);
        assert_eq!(runtime.scene_generation, generation);
        assert_eq!(runtime.active_scene().id, loading_id);
    }
    assert_eq!(checkpoint::state_hash(&runtime).unwrap(), paused_hash);
    let close = runtime.options.focus_order().next().unwrap();
    runtime.activate_paused_control(close);
    trace.record(Action::PausedControl(close)).unwrap();
    assert!(!runtime.options.opened);
    assert!(runtime.live_input_policy().advance_simulation);
    let game = checkpoint::game_id(&project).unwrap();
    let bytes = checkpoint::encode(&game, 1, &trace, &runtime).unwrap();
    let (_, _, mut restored) = checkpoint::restore(&project, &game, &bytes).unwrap();
    assert_eq!(checkpoint::state_hash(&restored).unwrap(), checkpoint::state_hash(&runtime).unwrap());
    let mut steps = 0;
    while runtime.active_scene().id == loading_id && steps < 60 {
        let neutral = InputFrame::default();
        runtime.step_frame(1. / 60., &neutral);
        restored.step_frame(1. / 60., &neutral);
        assert_eq!(checkpoint::state_hash(&restored).unwrap(), checkpoint::state_hash(&runtime).unwrap());
        steps += 1;
    }
    assert!((29..=32).contains(&steps), "loading advanced after {steps} ticks");
    assert_eq!(runtime.active_scene().id, room_id);
    assert!(!runtime.live_input_policy().capture_navigation);
    assert!(runtime.live_input_policy().advance_simulation);
}

#[test]
fn won_room_captures_navigation_but_still_accepts_restart_tick() {
    let mut project = Project::new("Pressure Plate Room".into(), "empty").unwrap();
    project.settings.two_dimensional = true;
    project.scene = serde_json::from_str(include_str!(
        "../../../examples/pressure-plate-room/scenes/main.mirscene"
    )).unwrap();
    let inputs = exposure_trace::read_inputs(include_bytes!(
        "../../../examples/pressure-plate-room/replay.json"
    ).as_slice()).unwrap();
    let mut runtime = Runtime::new(&project).unwrap();
    assert!(!runtime.live_input_policy().capture_navigation);
    for input in inputs {
        runtime.step(1. / 60., input);
        if runtime.room_won() {
            break;
        }
    }
    assert!(runtime.room_won());
    let won = runtime.live_input_policy();
    assert!(won.capture_navigation && won.advance_simulation);
    runtime.step_frame(1. / 60., &InputFrame {
        clicked_button: Some(mir_engine::runtime::ROOM_RESTART_CONTROL),
        ..Default::default()
    });
    assert!(!runtime.room_won());
    assert!(!runtime.live_input_policy().capture_navigation);
}

#[test]
fn canonical_layout_positions_only_room_restarts_like_empty_flow() {
    use mir_engine::package::RuntimeLayout;
    let mut source = Project::new("Pressure Plate Room".into(), "empty").unwrap();
    source.settings.two_dimensional = true;
    source.scene = serde_json::from_str(include_str!(
        "../../../examples/pressure-plate-room/scenes/main.mirscene"
    )).unwrap();
    let empty = RuntimeLayout::CanonicalV1.project(&source).unwrap();
    source.flow.positions.insert(source.scene.id, [42., -5.]);
    let positioned = RuntimeLayout::CanonicalV1.project(&source).unwrap();
    assert_eq!(empty, positioned);
    assert!(!source.flow.is_empty());
    let mut left = Runtime::new(&empty).unwrap();
    let mut right = Runtime::new(&positioned).unwrap();
    for input in exposure_trace::read_inputs(include_bytes!(
        "../../../examples/pressure-plate-room/replay.json"
    ).as_slice()).unwrap() {
        left.step(1. / 60., input.clone());
        right.step(1. / 60., input);
        assert_eq!(left.room_won(), right.room_won());
        if left.room_won() { break; }
    }
    assert!(left.room_won());
    assert!(left.live_input_policy().capture_navigation);
    let restart = InputFrame {
        clicked_button: Some(mir_engine::runtime::ROOM_RESTART_CONTROL),
        ..Default::default()
    };
    left.step_frame(1. / 60., &restart);
    right.step_frame(1. / 60., &restart);
    assert!(!left.room_won() && !right.room_won());
    assert_eq!(checkpoint::state_hash(&left).unwrap(), checkpoint::state_hash(&right).unwrap());
}

#[test]
fn local_pad_coop_replay_checkpoint_and_server_movement() {
    let mut project = Project::new("Local gamepad co-op".into(), "empty").unwrap();
    project.settings.two_dimensional = true;
    project.scene = serde_json::from_str(include_str!(
        "../../../examples/local-pad-coop/scenes/main.mirscene"
    )).unwrap();
    // The saved scene also exercises the native component's optional slot field.
    project.validate().unwrap();
    let game = checkpoint::game_id(&project).unwrap();
    let mut live = Runtime::new(&project).unwrap();
    let frames = exposure_trace::read_frames_checked(
        include_bytes!("../../../examples/local-pad-coop/replay.json").as_slice(),
        |input| {
            let frame = live.input_frame(input);
            frame.validate(live.action_count())?;
            Ok(frame)
        },
    ).unwrap();
    assert_eq!(frames.len(), 45);
    let mut trace = Trace::default();
    let positions = |runtime: &Runtime| {
        let scene = runtime.snapshot();
        [scene.entities[0].transform.position, scene.entities[1].transform.position]
    };
    for (index, recorded) in frames.iter().enumerate() {
        let before = positions(&live);
        let mut input = *recorded;
        // Mixed keyboard/action input and an unused pointer cannot control assigned players.
        input.move_x = 1.;
        input.device.set_pointer(0.3, 0.4);
        let frame = live.observed_frame(&input);
        assert_eq!(frame.device.pads, recorded.device.pads);
        assert_eq!(frame.pad_taps, recorded.pad_taps);
        assert_eq!(frame.device.pointer, None);
        trace.record(Action::Frame(frame)).unwrap();
        live.step_frame(1. / 60., &input);
        let [left, right] = positions(&live);
        match index + 1 {
            // Regular movement speed is 4 units/s.
            15 => {
                assert!((left[0] - before[0][0] + 4. / 60.).abs() < 0.001);
                assert!((right[0] - before[1][0] - 4. / 60.).abs() < 0.001);
            }
            16 => {
                assert!((left[0] - before[0][0] + 12. / 60.).abs() < 0.001);
                assert!((right[0] - before[1][0] - 12. / 60.).abs() < 0.001);
                assert!(left[1] > before[0][1] + 0.08);
                assert!((right[1] - before[1][1]).abs() < 0.001);
            }
            // Unplug slot 1 after its dash, without affecting slot 0.
            25 | 40 | 41 => {
                assert!((left[0] - before[0][0] + 4. / 60.).abs() < 0.001);
                assert!((right[0] - before[1][0]).abs() < 0.001);
                assert!((right[1] - before[1][1]).abs() < 0.001);
            }
            42 => assert!(right[0] > before[1][0] + 0.06),
            45 => {
                assert_eq!(left[0], before[0][0]);
                assert_eq!(right[0], before[1][0]);
            }
            _ => {}
        }
    }

    let bytes = checkpoint::encode(&game, 1, &trace, &live).unwrap();
    let (generation, restored_trace, restored) = checkpoint::restore(&project, &game, &bytes).unwrap();
    assert_eq!(generation, 1);
    assert_eq!(checkpoint::state_hash(&restored).unwrap(), checkpoint::state_hash(&live).unwrap());
    assert_eq!(positions(&restored), positions(&live));
    assert_eq!(restored_trace.preview_at(&project, 16).unwrap().last_input().pad_taps.get(0), (true, true));

    // The server owns movement for assigned actors too, with neutral axes for absent actors.
    let mut server = Runtime::new(&project).unwrap();
    let before = positions(&server);
    server.step_player_movement(1. / 60., &[(project.scene.entities[0].id, [0.5, 0.])]);
    let after = positions(&server);
    assert!((after[0][0] - before[0][0] - 2. / 60.).abs() < 0.001);
    assert_eq!(after[1][0], before[1][0]);

    // A Settings close click takes priority over pad taps sampled on that tick.
    let mut menu = Runtime::new(&project).unwrap();
    for frame in &frames[..12] {
        menu.step_frame(1. / 60., frame);
    }
    menu.toggle_settings();
    let mut close = frames[15];
    close.clicked_button = menu.options.focus_order().next();
    let before = positions(&menu);
    menu.step_frame(1. / 60., &close);
    assert!(!menu.options.opened);
    assert_eq!(positions(&menu), before);
    menu.step_frame(1. / 60., &frames[16]);
    let resumed = positions(&menu);
    assert!((resumed[0][0] - before[0][0] + 4. / 60.).abs() < 0.001);
    assert!((resumed[0][1] - before[0][1]).abs() < 0.001);

    // Assign both entities to the same pad, with their distinct transforms intact.
    project.scene.entities[1].player_controller.as_mut().unwrap().pad_slot = Some(0);
    let mut shared = Runtime::new(&project).unwrap();
    let before = positions(&shared);
    shared.step_frame(1. / 60., &frames[14]);
    let after = positions(&shared);
    for index in 0..2 {
        assert!((after[index][0] - before[index][0] + 4. / 60.).abs() < 0.001);
    }
    let controller = project.scene.entities[1].player_controller.as_mut().unwrap();
    controller.pad_slot = Some(4);
    assert!(project.validate().unwrap_err().contains("pad_slot"));
}
