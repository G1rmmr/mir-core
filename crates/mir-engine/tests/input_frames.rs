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
