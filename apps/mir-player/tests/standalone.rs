#![cfg(windows)]

use mir_engine::{
    ComponentDefinition, FieldDefinition, FieldType, Project, SystemDefinition,
    package::windows_executable,
};
use std::{collections::BTreeMap, process::Command};

#[cfg(all(debug_assertions, target_env = "msvc"))]
#[test]
fn development_player_reserves_stack_for_window_initialization() {
    use std::io::{Read, Seek, SeekFrom};

    let mut exe = std::fs::File::open(env!("CARGO_BIN_EXE_mir-player")).unwrap();
    let mut word = [0; 4];
    exe.seek(SeekFrom::Start(0x3c)).unwrap();
    exe.read_exact(&mut word).unwrap();
    let pe = u64::from(u32::from_le_bytes(word));
    exe.seek(SeekFrom::Start(pe)).unwrap();
    exe.read_exact(&mut word).unwrap();
    assert_eq!(&word, b"PE\0\0");
    // SizeOfStackReserve starts at byte 72 of both optional header formats.
    let mut reserve = [0; 4];
    exe.seek(SeekFrom::Start(pe + 24 + 72)).unwrap();
    exe.read_exact(&mut reserve).unwrap();
    assert!(u32::from_le_bytes(reserve) >= 8 * 1024 * 1024);
}

#[test]
fn exported_exe_runs_from_an_empty_directory_without_project_files() {
    let mut project = Project::new("Standalone 한국어".into(), "starter-2d").unwrap();
    project.components.insert(
        "Marker".into(),
        ComponentDefinition {
            fields: BTreeMap::from([
                (
                    "ticks".into(),
                    FieldDefinition {
                        kind: FieldType::Number,
                        default: serde_json::json!(0.0),
                    },
                ),
                (
                    "active".into(),
                    FieldDefinition {
                        kind: FieldType::Boolean,
                        default: serde_json::json!(true),
                    },
                ),
                (
                    "label".into(),
                    FieldDefinition {
                        kind: FieldType::String,
                        default: serde_json::json!("embedded"),
                    },
                ),
            ]),
        },
    );
    project.scene.entities[0].components.insert(
        "Marker".into(),
        BTreeMap::from([
            ("ticks".into(), serde_json::json!(0.0)),
            ("active".into(), serde_json::json!(true)),
            ("label".into(), serde_json::json!("embedded")),
        ]),
    );
    project.systems.push(SystemDefinition {
        name: "Count".into(),
        script: "scripts/count.rs".into(),
        query: vec!["Marker".into()],
        enabled: true,
        while_paused: false,
    });
    let path = "scripts/count.rs";
    project.scripts.insert(path.into(), "use mir_script::prelude::*; pub fn on_update(game: &mut Game) { game.move_by(0.01, 0.0, 0.0); }".into());
    use base64::Engine as _;
    let wasm = wat::parse_str(r#"(module
        (import "mir_v1" "move_by" (func $move (param f32 f32 f32)))
        (import "mir_v1" "boolean" (func $boolean (param i32 i32 i32 i32) (result i32)))
        (memory (export "memory") 1)
        (data (i32.const 0) "Markeractive")
        (func (export "mir_update") (param f32 f32 f32 i32)
            (if (i32.ne (call $boolean (i32.const 0) (i32.const 6) (i32.const 6) (i32.const 6)) (i32.const 1)) (then unreachable))
            (call $move (f32.const 0.01) (f32.const 0) (f32.const 0))))"#).unwrap();
    project.rust_modules.insert(
        path.into(),
        base64::engine::general_purpose::STANDARD.encode(wasm),
    );
    let player = std::fs::read(env!("CARGO_BIN_EXE_mir-player")).unwrap();
    let package = windows_executable(&player, &project).unwrap();
    let temp = tempfile::tempdir().unwrap();
    let executable = temp.path().join("Game.exe");
    std::fs::write(&executable, package).unwrap();
    let result = Command::new(&executable)
        .arg("--smoke")
        .current_dir(temp.path())
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "standalone game failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let output = String::from_utf8_lossy(&result.stdout);
    assert!(output.contains("Standalone 한국어"), "{output}");
    assert!(output.contains("entities=2, ticks=120"), "{output}");
    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
}

#[test]
#[ignore = "requires a Windows desktop with a GPU adapter"]
fn exported_effects_present_on_gpu() {
    let mut project = Project::new("GPU effects".into(), "starter-2d").unwrap();
    let sprite = &mut project.scene.entities[0];
    // Exercise the same planar rotation and scale fields committed by a viewport drag.
    let half_angle = std::f32::consts::FRAC_PI_8;
    sprite.transform.rotation = [0., 0., half_angle.sin(), half_angle.cos()];
    sprite.transform.scale = [2., 0.5, 1.];
    sprite.body = Some(mir_engine::Body {
        kind: mir_engine::BodyKind::Static,
        gravity: 0.,
        ..Default::default()
    });
    sprite.emitter = Some(mir_engine::Emitter::default());
    sprite.disc_material = true;
    sprite.scanlines = true;
    project
        .scene
        .entities
        .push(mir_engine::Entity::empty("Logic", [3., 0., 0.]));
    let player = std::fs::read(env!("CARGO_BIN_EXE_mir-player")).unwrap();
    let temp = tempfile::tempdir().unwrap();
    let executable = temp.path().join("Effects.exe");
    std::fs::write(&executable, windows_executable(&player, &project).unwrap()).unwrap();
    let result = Command::new(&executable)
        .args(["--frames", "8"])
        .current_dir(temp.path())
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(String::from_utf8_lossy(&result.stdout).contains("Rendered 8 frames"));
}

#[test]
#[ignore = "requires a Windows desktop with a GPU adapter"]
fn retained_surface_textures_keep_their_identity_across_present_and_resize() {
    use std::sync::Arc;
    use winit::{
        event_loop::EventLoop, platform::windows::EventLoopBuilderExtWindows, window::Window,
    };
    let events = EventLoop::builder().with_any_thread(true).build().unwrap();
    #[allow(deprecated)]
    let window = Arc::new(
        events
            .create_window(Window::default_attributes().with_visible(false))
            .unwrap(),
    );
    let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
        backends: wgpu::Backends::from_env().unwrap_or(wgpu::Backends::all()),
        ..Default::default()
    });
    let surface = instance.create_surface(window.clone()).unwrap();
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        compatible_surface: Some(&surface),
        ..Default::default()
    }))
    .unwrap();
    let (device, queue) =
        pollster::block_on(adapter.request_device(&Default::default(), None)).unwrap();
    let size = window.inner_size();
    let mut config = surface
        .get_default_config(&adapter, size.width.max(1), size.height.max(1))
        .unwrap();
    surface.configure(&device, &config);
    let mut retained = Vec::new();
    for frame_index in 0..7 {
        let frame = surface.get_current_texture().unwrap();
        if frame_index == 0 {
            let before = instance
                .generate_report()
                .unwrap()
                .hub
                .textures
                .num_allocated;
            device.push_error_scope(wgpu::ErrorFilter::Validation);
            assert!(surface.get_current_texture().is_err());
            assert!(pollster::block_on(device.pop_error_scope()).is_some());
            assert_eq!(
                instance
                    .generate_report()
                    .unwrap()
                    .hub
                    .textures
                    .num_allocated,
                before
            );
        }
        assert!(retained.iter().all(|old| old != &frame.texture));
        let view = frame.texture.create_view(&Default::default());
        let mut encoder = device.create_command_encoder(&Default::default());
        drop(encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::GREEN),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        }));
        queue.submit_one(encoder.finish_for_submit());
        retained.push(frame.texture.clone());
        frame.present();
    }
    device.poll(wgpu::Maintain::Wait);
    device.push_error_scope(wgpu::ErrorFilter::Validation);
    let _expired = retained[0].create_view(&Default::default());
    assert!(pollster::block_on(device.pop_error_scope()).is_some());
    drop(retained);
    config.width = (config.width / 2).max(1);
    config.height = (config.height / 2).max(1);
    let _ = window.request_inner_size(winit::dpi::PhysicalSize::new(config.width, config.height));
    surface.configure(&device, &config);
    let frame = surface.get_current_texture().unwrap();
    assert_eq!(
        (frame.texture.width(), frame.texture.height()),
        (config.width, config.height)
    );
    // Dropping this acquired frame also exercises the discard path.
    drop(frame);
    let frame = surface.get_current_texture().unwrap();
    device.destroy();
    assert!(frame.try_present().is_err());
}

#[cfg(all(feature = "allocation-audit", feature = "audio"))]
#[test]
#[ignore = "requires a Windows desktop with a GPU and a working default audio output"]
fn exported_game_has_no_allocations_after_first_load() {
    use base64::Engine as _;
    use mir_engine::{
        Entity, Scene, Sound2D, UiKind,
        authoring::{SceneLink, Trigger},
        package::{GamePackage, windows_game},
        runtime::{door_sequence::DoorSequence, navigation::NpcFollow},
    };
    use serde_json::{Value, json};
    use std::fs;

    let mut project = Project::new("Post-load allocation verification".into(), "empty").unwrap();
    project.settings.two_dimensional = true;
    let button = Entity::ui_control(UiKind::Button, [0.; 3]);
    let start = button.id;
    project.scene.entities.push(button);
    let mut room: Scene = serde_json::from_str(include_str!(
        "../../../examples/pressure-plate-room/scenes/main.mirscene"
    ))
    .unwrap();
    let mut companion = Entity::sprite("Navigation probe", [-5., -1., 0.], [0.4; 3], [1.; 4]);
    companion.npc_follow = Some(NpcFollow {
        companion: Some(room.entities[0].id),
        speed: 2.,
        search_radius: 8,
    });
    const SOUND_PATH: &str = "audio/allocation-probe.wav";
    let mut source = Entity::empty("Door cue", [0.; 3]);
    source.sound = Some(Sound2D {
        autoplay: false,
        source: Some(SOUND_PATH.into()),
        ..Default::default()
    });
    room.entities
        .iter_mut()
        .find(|entity| entity.name == "Gate")
        .unwrap()
        .door_sequence = Some(DoorSequence {
        ticks: 1,
        camera_offset: [0.; 2],
        socket: [0.; 2],
        particles: 4,
        seed: 1,
        sound: Some(source.id),
    });
    room.entities.extend([companion, source]);
    project.flow.start = Some(project.scene.id);
    project.flow.links.push(SceneLink {
        from: project.scene.id,
        to: room.id,
        trigger: Trigger::Button(start),
        loading: None,
    });
    project.flow.scenes.push(room);
    let mut game = GamePackage::new(project);
    // A quiet 100 ms tone verifies that the physical output callback consumes the cue.
    let mut wave = Vec::from(&b"RIFF\x64\x06\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data\x40\x06\0\0"[..]);
    for frame in 0..800 {
        let value = (f32::sin(frame as f32 * std::f32::consts::TAU * 440. / 8000.) * 300.) as i16;
        wave.extend_from_slice(&value.to_le_bytes());
    }
    game.sounds.insert(
        SOUND_PATH.into(),
        base64::engine::general_purpose::STANDARD.encode(wave),
    );

    let temp = tempfile::tempdir().unwrap();
    let deploy = temp.path().join("deploy");
    fs::create_dir(&deploy).unwrap();
    let executable = deploy.join("Game.exe");
    let player = fs::read(env!("CARGO_BIN_EXE_mir-player")).unwrap();
    fs::write(&executable, windows_game(&player, &game).unwrap()).unwrap();
    let mut replay: Vec<Value> = serde_json::from_str(include_str!(
        "../../../examples/pressure-plate-room/replay.json"
    ))
    .unwrap();
    replay.insert(
        0,
        json!({"ticks": 1, "move_x": 0, "move_y": 0, "jump": false, "clicked_button": start}),
    );
    let replay_path = temp.path().join("replay.json");
    fs::write(&replay_path, serde_json::to_vec(&replay).unwrap()).unwrap();
    let checkpoint = temp.path().join("checkpoint");
    let output = Command::new(&executable)
        .args([
            "--frames",
            "720",
            "--verify-no-allocations",
            "--profile-inputs",
        ])
        .arg(&replay_path)
        .arg("--checkpoint-dir")
        .arg(&checkpoint)
        .args(["--save-at-replay-tick", "111"])
        .current_dir(&deploy)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    println!("{stdout}{stderr}");
    assert!(stdout.contains("Rendered 720 frames"), "{stdout}{stderr}");
    for operation in ["acquire", "create_encoder", "finish", "submit", "present"] {
        let prefix = format!("MIR wgpu allocation audit {operation} samples=");
        let count = stdout
            .lines()
            .find_map(|line| {
                line.strip_prefix(&prefix)?
                    .strip_suffix(" calls=0 bytes=0")?
                    .parse::<usize>()
                    .ok()
            })
            .expect("Missing zero-allocation wgpu operation");
        if operation == "acquire" {
            // The presentation engine can return a timeout without supplying a frame.
            assert!(count >= 720, "{operation} samples={count}");
        } else {
            assert_eq!(count, 720, "{operation}");
        }
    }
    for stage in ["tick", "transition", "restart", "render", "audio", "save"] {
        let prefix = format!("MIR allocation audit {stage} samples=");
        let samples = stdout
            .lines()
            .find_map(|line| line.strip_prefix(&prefix))
            .and_then(|sample| sample.split_ascii_whitespace().next())
            .and_then(|sample| sample.parse::<usize>().ok())
            .unwrap_or(0);
        assert!(samples > 0, "{stage} was not exercised");
    }
    let cues = stdout
        .lines()
        .find_map(|line| line.strip_prefix("MIR allocation audit audio_cues="))
        .and_then(|count| count.parse::<usize>().ok())
        .unwrap_or(0);
    assert!(cues > 0, "No cue was submitted to the audio device");
    let mixed = stdout
        .lines()
        .find_map(|line| line.strip_prefix("MIR allocation audit mixed_pcm_frames="))
        .and_then(|count| count.parse::<u64>().ok())
        .unwrap_or(0);
    assert!(mixed > 0, "The device mixer did not consume any cue frames");
    assert!(checkpoint.join("checkpoint-a.json").is_file());
    assert_eq!(fs::read_dir(&deploy).unwrap().count(), 1);

    let reopened = Command::new(&executable)
        .args([
            "--frames",
            "8",
            "--verify-no-allocations",
            "--checkpoint-dir",
        ])
        .arg(checkpoint)
        .current_dir(&deploy)
        .output()
        .unwrap();
    let resumed_output = String::from_utf8_lossy(&reopened.stdout);
    assert!(
        reopened.status.success()
            && resumed_output.contains("Rendered 8 frames")
            && resumed_output.contains("MIR allocation audit total calls=0 bytes=0"),
        "Checkpoint verification failed in a new process: {resumed_output}{}",
        String::from_utf8_lossy(&reopened.stderr)
    );
    let renderer = stdout
        .lines()
        .find(|line| line.starts_with("Renderer: "))
        .unwrap();
    let backend = if renderer.contains("(Vulkan)") {
        Some(("vulkan", "vk_allocate_memory"))
    } else if renderer.contains("(Dx12)") {
        Some(("dx12", "dx12_resource_memory"))
    } else {
        None
    };
    if let Ok(requested) = std::env::var("WGPU_BACKEND")
        && matches!(requested.as_str(), "vulkan" | "dx12")
    {
        assert_eq!(
            backend.map(|(name, _)| name),
            Some(requested.as_str()),
            "{renderer}"
        );
    }
    for resource in ["buffers", "textures", "texture_views", "swapchains"]
        .into_iter()
        .chain(
            backend
                .into_iter()
                .flat_map(|(_, memory)| [memory, "command_buffer_batches"]),
        )
    {
        let prefix = format!("MIR GPU resource audit {resource} startup=");
        let counts = stdout
            .lines()
            .find_map(|line| line.strip_prefix(&prefix))
            .and_then(|line| line.split_once(" postload="))
            .expect("Missing GPU counters");
        assert!(
            counts.0.parse::<usize>().unwrap() > 0,
            "{resource} did not see initialization"
        );
        assert_eq!(counts.1, "0", "{resource} was allocated after loading");
    }
    assert!(
        output.status.success() && stdout.contains("MIR allocation audit total calls=0 bytes=0"),
        "The deployed game allocated after first load"
    );
}
