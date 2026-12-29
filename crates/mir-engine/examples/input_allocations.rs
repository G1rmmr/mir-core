//! Allocation gate for device capture, fixed ticks, checkpoint recording and screen rays.
//! Run with cargo run -p mir-engine --release --example input_allocations.
use mir_engine::{
    Project,
    camera::{CameraOverlay, View},
    input::{Bindings, DeviceInput, FrameEdges, InputFrame, TouchPhase, sources::PadState},
    runtime::{
        Runtime,
        checkpoint::{self, Action, Trace},
        events::{Action as Button, Event},
    },
};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    hint::black_box,
    sync::atomic::{AtomicUsize, Ordering},
};

struct CountingAllocator;
#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;
static CALLS: AtomicUsize = AtomicUsize::new(0);
static BYTES: AtomicUsize = AtomicUsize::new(0);

fn record(size: usize) {
    CALLS.fetch_add(1, Ordering::Relaxed);
    BYTES.fetch_add(size, Ordering::Relaxed);
}

// SAFETY: Only nonallocating atomics run before forwarding the original pointer,
// layout and size to System. All allocations and frees use the same allocator.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        record(size);
        unsafe { System.realloc(ptr, layout, size) }
    }
}

const SOURCES: [(&str, &str); 5] = [
    ("pulse", "KeyQ"),
    ("interact", "Pad:South"),
    ("aim", "PadAxis:RightStickX+"),
    ("mark", "Touch:TopLeft"),
    ("select", "Mouse:Left"),
];

#[derive(Default)]
struct Capture {
    device: DeviceInput,
    edges: FrameEdges,
}

impl Capture {
    fn sample(&mut self, bindings: &Bindings, pressed: bool) -> InputFrame {
        let device = &mut self.device;
        device.set_pointer(if pressed { 0.25 } else { 0.75 }, 0.25);
        device.set_mouse_buttons(u8::from(pressed));
        device.set_pad(
            0,
            Some(PadState {
                buttons: u32::from(pressed),
                axes: [0., 0., if pressed { 0.75 } else { 0.1 }, 0.],
            }),
        );
        if pressed {
            device.add_wheel(0.5, -1.);
            device.push_text("미르");
            device.touch(42, 0.125, 0.125, TouchPhase::Start);
            // Both keyboard keys are released before sampling the next fixed tick.
            let up = InputFrame::default();
            let down = bindings.frame_with(|source, _| matches!(source, "Space" | "KeyQ"));
            self.edges.observe(&up, &down);
            self.edges.observe(&down, &up);
        } else {
            device.touch(42, 0.125, 0.125, TouchPhase::End);
        }
        let mut frame = bindings.sample_frame(device, |_| false);
        self.edges.consume(&mut frame);
        device.finish_tick();
        frame
    }
}

// Exercise all six mir_v2 input imports from an actual module. It deliberately
// never imports mir_v1.action. Each successful invocation moves the witness
// by an exactly representable amount, so missing callbacks cannot pass.
fn install_guest(project: &mut Project) -> uuid::Uuid {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let wat = r#"(module
        (import "mir_v2" "input_action" (func $action (param i32 i32 i32) (result f32)))
        (import "mir_v2" "input_pointer" (func $pointer (param i32) (result f32)))
        (import "mir_v2" "input_pad" (func $pad (param i32 i32) (result f32)))
        (import "mir_v2" "input_touch" (func $touch (param i32 i32) (result i32)))
        (import "mir_v2" "input_touch_world" (func $world (param i32 i32) (result i32)))
        (import "mir_v2" "input_text" (func $text (param i32 i32) (result i32)))
        (import "mir_v2" "rumble" (func $rumble (param i32 f32 f32 i32) (result i32)))
        (import "mir_v1" "move_by" (func $move (param f32 f32 f32)))
        (memory (export "memory") 1)
        (data (i32.const 0) "aim")
        (func (export "mir_fixed_update") (param f32 f32 f32 i32) (local $down i32)
            (local.set $down (i32.and (local.get 3) (i32.const 1)))
            (if (f32.ne (call $action (i32.const 0) (i32.const 3)
                    (select (i32.const 1) (i32.const 2) (local.get $down)))
                    (f32.const 1)) (then unreachable))
            (if (i32.ne (f32.lt (call $pointer (i32.const 2)) (f32.const 0))
                    (local.get $down)) (then unreachable))
            (if (f32.ne (call $pad (i32.const 3) (i32.const 5)) (f32.const 1))
                (then unreachable))
            (if (i32.ne (call $touch (i32.const 0) (i32.const 16)) (i32.const 1))
                (then unreachable))
            (if (i64.ne (i64.load (i32.const 16)) (i64.const 42)) (then unreachable))
            (if (i32.ne (call $world (i32.const 0) (i32.const 36)) (i32.const 1))
                (then unreachable))
            (if (f32.ge (f32.load (i32.const 36)) (f32.const 0)) (then unreachable))
            (if (f32.le (f32.load (i32.const 40)) (f32.const 0)) (then unreachable))
            ;; Four bytes of space must preserve only the first three-byte syllable.
            (if (i32.ne (call $text (i32.const 48) (i32.const 4))
                    (i32.mul (local.get $down) (i32.const 3))) (then unreachable))
            (if (i32.eqz (call $rumble (i32.const 3) (f32.const 0.5) (f32.const 0.25) (i32.const 100)))
                (then unreachable))
            (call $move (f32.const 0.125) (f32.const 0) (f32.const 0))))"#;
    let path = "scripts/witness.rs";
    project
        .scripts
        .insert(path.into(), "// Test fixture".into());
    project
        .rust_modules
        .insert(path.into(), STANDARD.encode(wat::parse_str(wat).unwrap()));
    let mut actor = mir_engine::Entity::sprite("Witness", [0.; 3], [1.; 3], [1.; 4]);
    actor.script = Some(path.into());
    let id = actor.id;
    project.scene.entities.push(actor);
    id
}

fn live_menu_allocations() -> Result<(), String> {
    let mut project = Project::new("Live menu allocation fixture".into(), "empty")?;
    project.settings.two_dimensional = true;
    let button = mir_engine::Entity::ui_control(mir_engine::UiKind::Button, [0.; 3]);
    let button_id = button.id;
    project.scene.entities.push(button);
    project.flow.links.push(mir_engine::authoring::SceneLink {
        from: project.scene.id,
        to: project.scene.id,
        trigger: mir_engine::authoring::Trigger::Button(button_id),
        loading: None,
    });
    let mut runtime = Runtime::new(&project)?;
    let neutral = InputFrame::default();
    runtime.toggle_settings();
    let close = runtime.options.focus_order().next().unwrap();
    runtime.activate_paused_control(close);
    runtime.step_frame(1. / 60., &neutral);
    let measure = |stage: &str, operation: &mut dyn FnMut()| {
        let calls = CALLS.load(Ordering::Relaxed);
        let bytes = BYTES.load(Ordering::Relaxed);
        operation();
        let calls = CALLS.load(Ordering::Relaxed) - calls;
        let bytes = BYTES.load(Ordering::Relaxed) - bytes;
        println!("live menu {stage}: calls={calls} bytes={bytes}");
        assert_eq!((calls, bytes), (0, 0));
    };
    measure("navigation query", &mut || {
        for _ in 0..240 {
            let policy = black_box(runtime.live_input_policy());
            assert!(policy.capture_navigation && policy.advance_simulation);
        }
    });
    measure("paused control", &mut || {
        for _ in 0..240 {
            runtime.toggle_settings();
            for _ in 0..60 {
                assert!(!black_box(runtime.live_input_policy()).advance_simulation);
            }
            runtime.activate_paused_control(close);
            assert!(runtime.live_input_policy().advance_simulation);
        }
    });
    measure("resume", &mut || {
        for _ in 0..240 {
            runtime.step_frame(1. / 60., &neutral);
        }
    });
    Ok(())
}

fn local_pad_allocations() -> Result<(), String> {
    let mut project = Project::new("Local pad allocation fixture".into(), "empty")?;
    project.settings.two_dimensional = true;
    project.scene = serde_json::from_str(include_str!(
        "../../../examples/local-pad-coop/scenes/main.mirscene"
    )).map_err(|error| error.to_string())?;
    let mut runtime = Runtime::new(&project)?;
    let frames = mir_engine::runtime::exposure_trace::read_frames_checked(
        include_bytes!("../../../examples/local-pad-coop/replay.json").as_slice(),
        |input| Ok(runtime.input_frame(input)),
    )?;
    let mut trace = Trace::default();
    trace.reserve_recording_capacity();
    for frame in &frames {
        runtime.step_frame(1. / 60., frame);
    }
    let calls = CALLS.load(Ordering::Relaxed);
    let bytes = BYTES.load(Ordering::Relaxed);
    for frame in &frames {
        let frame = black_box(frame);
        runtime.step_frame(1. / 60., frame);
        trace.record(Action::Frame(runtime.observed_frame(frame)))?;
    }
    let calls = CALLS.load(Ordering::Relaxed) - calls;
    let bytes = BYTES.load(Ordering::Relaxed) - bytes;
    println!("local pad ticks={} calls={calls} bytes={bytes}", frames.len());
    assert_eq!((calls, bytes), (0, 0), "local pad input allocated");
    Ok(())
}

fn touch_world_allocations() -> Result<(), String> {
    use mir_engine::{
        Entity,
        camera::{Camera2D, CameraFraming2D},
        input::MAX_TOUCHES,
    };
    let mut project = Project::new("Split touch".into(), "empty")?;
    project.settings.two_dimensional = true;
    project.scene.entities.clear();
    for (name, x, left) in [("Left", -10., 0.), ("Right", 10., 0.5)] {
        let mut entity = Entity::empty(name, [x, 0., 0.]);
        entity.camera = Some(Camera2D {
            primary: left == 0.,
            zoom: 2.,
            framing: CameraFraming2D {
                viewport: Some([left, 0., 0.5, 1.]),
                ..Default::default()
            },
            ..Default::default()
        });
        project.scene.entities.push(entity);
    }
    let mut runtime = Runtime::new(&project)?;
    let mut frame = InputFrame::default();
    frame.device.set_viewport(1280., 720.);
    for slot in 0..MAX_TOUCHES {
        let x = if slot % 2 == 0 { 0.25 } else { 0.75 };
        frame.device.touch(slot as u64, x, 0.5, TouchPhase::Start);
    }
    runtime.step_frame(1. / 60., &frame);
    frame.device.finish_tick();
    let calls = CALLS.load(Ordering::Relaxed);
    let bytes = BYTES.load(Ordering::Relaxed);
    for _ in 0..1024 {
        runtime.step_frame(1. / 60., black_box(&frame));
        for slot in 0..MAX_TOUCHES {
            let [x, _] = black_box(runtime.touch_world(slot)).unwrap();
            assert_eq!(x < 0., slot % 2 == 0);
        }
    }
    let calls = CALLS.load(Ordering::Relaxed) - calls;
    let bytes = BYTES.load(Ordering::Relaxed) - bytes;
    println!(
        "split touch queries={} calls={calls} bytes={bytes}",
        1024 * MAX_TOUCHES
    );
    assert_eq!((calls, bytes), (0, 0), "touch projection allocated");
    Ok(())
}

fn screen_ray_allocations() {
    let overlay = CameraOverlay {
        effects: Default::default(),
        camera_id: uuid::Uuid::new_v4(),
        center: [4., 0., 0.],
        zoom: 3.,
        framing: mir_engine::camera::CameraFraming2D {
            viewport: Some([0.5, 0., 0.5, 1.]),
            ..Default::default()
        },
        parallax_delta: [0.; 2],
    };
    let view = View {
        overlays: [Some(overlay), None, None],
        ..Default::default()
    };
    let perspective = View {
        mode: "3d".into(),
        ..Default::default()
    };
    const PASSES: usize = 1024;
    let calls = CALLS.load(Ordering::Relaxed);
    let bytes = BYTES.load(Ordering::Relaxed);
    for _ in 0..PASSES {
        for (view, x, id) in [
            (&view, 320., None),
            (&view, 960., Some(overlay.camera_id)),
            (&perspective, 640., None),
        ] {
            let ray = black_box(view)
                .screen_ray(black_box(x), 360., 1280., 720.)
                .unwrap();
            assert_eq!(black_box(ray).camera_id, id);
        }
    }
    let calls = CALLS.load(Ordering::Relaxed) - calls;
    let bytes = BYTES.load(Ordering::Relaxed) - bytes;
    println!("screen rays={} calls={calls} bytes={bytes}", PASSES * 3);
    assert_eq!((calls, bytes), (0, 0), "screen ray allocated");
}

fn main() -> Result<(), String> {
    screen_ray_allocations();
    touch_world_allocations()?;
    const WARMUP: u32 = 240;
    // End on a press to check a populated device sample after replay.
    const MEASURED: u32 = 36_001;
    let mut project = Project::new("Input allocation fixture".into(), "empty")?;
    project.settings.two_dimensional = true;
    let bindings = &mut project.settings.bindings;
    for (name, source) in SOURCES {
        bindings.add(name)?;
        bindings
            .0
            .last_mut()
            .unwrap()
            .set_source(0, Some(source.into()));
    }
    let witness = install_guest(&mut project);
    let mut runtime = Runtime::from_current_scene(&project)?;
    let aim = runtime.action_index("aim").unwrap();
    let mut capture = Capture::default();
    capture.device.set_viewport(1280., 720.);
    // A second player's held button must not bleed into slot zero on releases.
    capture.device.set_pad(
        3,
        Some(PadState {
            buttons: 1,
            axes: [1.; 4],
        }),
    );
    let mut trace = Trace::default();
    trace.reserve_recording_capacity();

    let mut run = |ticks| -> Result<usize, String> {
        let mut changes = 0;
        for tick in 0..ticks {
            let pressed = tick % 2 == 0;
            let frame = black_box(capture.sample(&project.settings.bindings, pressed));
            runtime.step_frame(1. / 60., &frame);
            let requests = runtime.take_rumble_requests();
            assert_eq!(requests[3].unwrap().duration_ms, 100);
            assert!(requests[..3].iter().all(Option::is_none));
            trace.record(Action::Frame(frame))?;
            let sample = runtime.last_input();
            assert_eq!(sample.device.text(), if pressed { "미르" } else { "" });
            assert_eq!(
                sample.device.wheel,
                if pressed { [128, -256] } else { [0, 0] }
            );
            assert_eq!(sample.device.pads[3].unwrap().buttons, 1);
            assert!((sample.action_value(aim) - if pressed { 0.75 } else { 0. }).abs() < 0.0001);
            let [x, y] = runtime.pointer_world().unwrap();
            assert!(y > 0. && (x < 0.) == pressed);
            let events = runtime.events.current();
            for action in
                std::iter::once(Button::Jump).chain((0..SOURCES.len()).map(Button::Custom))
            {
                assert!(events.contains(&Event::ActionChanged { action, pressed }));
            }
            changes += events
                .iter()
                .filter(|e| matches!(e, Event::ActionChanged { .. }))
                .count();
        }
        Ok(changes)
    };
    run(WARMUP)?;
    let calls = CALLS.load(Ordering::Relaxed);
    let bytes = BYTES.load(Ordering::Relaxed);
    let changes = black_box(run(MEASURED)?);
    let calls = CALLS.load(Ordering::Relaxed) - calls;
    let bytes = BYTES.load(Ordering::Relaxed) - bytes;
    println!("input ticks={MEASURED} action_changes={changes} calls={calls} bytes={bytes}");
    assert_eq!(changes, MEASURED as usize * (SOURCES.len() + 1));
    assert_eq!((calls, bytes), (0, 0), "steady-state input allocated");

    assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
    let x = runtime.entity_position_2d(witness).unwrap()[0];
    assert_eq!(x, (WARMUP + MEASURED) as f32 * 0.125);

    // Constructing a replay world and hashing it are outside the measured loop.
    let game = checkpoint::game_id(&project)?;
    let bytes = checkpoint::encode(&game, 1, &trace, &runtime)?;
    println!("checkpoint_bytes={}", bytes.len());
    let (_, _, replay) = checkpoint::restore(&project, &game, &bytes)?;
    assert_eq!(replay.last_input(), runtime.last_input());
    assert_eq!(
        checkpoint::state_hash(&replay)?,
        checkpoint::state_hash(&runtime)?
    );
    live_menu_allocations()?;
    local_pad_allocations()
}
