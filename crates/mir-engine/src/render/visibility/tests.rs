use super::*;
use crate::{
    Entity, Project,
    package::GamePackage,
    render::{Renderer, View},
    texture::{DecodedTexture, TextureAsset, encode_png},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use bytemuck::Zeroable;

#[test]
fn instance_updates_trim_unchanged_edges_and_handle_growth() {
    let old = [Quad::zeroed(); 5];
    let mut new = old;
    new[2].color[3] = 1.0;
    assert_eq!(changed_range(&old, &new), Some(2..3));
    assert_eq!(changed_range(&new, &new[..4]), None);
    assert_eq!(changed_range(&new[..3], &new), Some(3..5));
    assert_eq!(changed_range(&[], &new), Some(0..5));
}

#[test]
fn visibility_kernel_validates() {
    let source = include_str!("../visibility.wgsl");
    let module = naga::front::wgsl::parse_str(source)
        .unwrap_or_else(|error| panic!("{}", error.emit_to_string(source)));
    naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::empty(),
    )
    .validate(&module)
    .unwrap_or_else(|error| panic!("{}", error.emit_to_string(source)));
}

fn fixture(count: usize, percent: usize) -> GamePackage {
    let mut project = Project::new("Atlas visibility".into(), "empty").unwrap();
    project.settings.two_dimensional = true;
    let images = [255, 209].map(|shade| {
        let png = encode_png(&DecodedTexture {
            width: 2,
            height: 2,
            rgba: [shade, shade, shade, 255].repeat(4),
        })
        .unwrap();
        let id = uuid::Uuid::new_v4();
        project.textures.insert(
            id,
            TextureAsset::from_png(format!("Patch-{shade}.png"), &png).unwrap(),
        );
        (id, png)
    });
    for index in 0..count {
        let x = if index * 37 % 100 < percent {
            0.0
        } else {
            24.0
        };
        let mut sprite = Entity::sprite(
            "Patch",
            [
                x + (index % 12) as f32 * 0.24 - 1.5,
                (index % 9) as f32 * 0.22 - 1.,
                0.,
            ],
            [0.65, 0.6, 1.0],
            [(index % 3) as f32 * 0.5, 0.6, 0.45, 0.55],
        );
        let visual = sprite.visual.as_mut().unwrap();
        visual.texture = Some(images[index % 2].0);
        visual.unlit = true;
        project.scene.entities.push(sprite);
    }
    let mut game = GamePackage::new(project);
    for (id, png) in &images {
        game.textures.insert(*id, STANDARD.encode(png));
    }
    assert_eq!(
        game.pack_textures(&images.iter().map(|(id, _)| *id).collect())
            .unwrap(),
        2
    );
    assert_eq!(game.atlas.pages.len(), 1);
    game
}

fn indirect_args(renderer: &Renderer, count: u64) -> Vec<[u32; 4]> {
    let buffer = renderer.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("Test visibility result"),
        size: 16 * count,
        usage: Usage::COPY_DST | Usage::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = renderer.device.create_command_encoder(&Default::default());
    let (_, args) = renderer.visibility.as_ref().unwrap().buffers();
    encoder.copy_buffer_to_buffer(args, 0, &buffer, 0, 16 * count);
    renderer.queue.submit([encoder.finish()]);
    let (send, receive) = std::sync::mpsc::channel();
    buffer
        .slice(..)
        .map_async(wgpu::MapMode::Read, move |result| {
            send.send(result).unwrap()
        });
    renderer.wait_for_gpu();
    receive.recv().unwrap().unwrap();
    bytemuck::cast_slice(&buffer.slice(..).get_mapped_range()).to_vec()
}

#[test]
#[ignore = "requires a native GPU adapter and MIR_GPU_VISIBILITY=1"]
fn gpu_visibility_atlas_order_camera_reflection_and_replay_match() {
    let mut game = fixture(196, 31);
    let mut direct = pollster::block_on(Renderer::offscreen(128, 128)).unwrap();
    direct.visibility = None;
    let mut gpu = pollster::block_on(Renderer::offscreen(128, 128)).unwrap();
    assert!(
        gpu.visibility.is_some(),
        "enable MIR_GPU_VISIBILITY=1 on a compute+indirect adapter"
    );
    println!(
        "visibility parity: {} ({:?})",
        gpu.adapter_name, gpu.adapter_backend
    );
    for renderer in [&mut direct, &mut gpu] {
        renderer.load_textures(&game).unwrap();
    }
    let mut view = View {
        zoom: 3.5,
        grid: false,
        ..Default::default()
    };
    let scene = &game.project.scene;
    for (center, visible) in [
        (0., (0..196).filter(|i| i * 37 % 100 < 31).count()),
        (24., (0..196).filter(|i| i * 37 % 100 >= 31).count()),
        (100., 0),
    ] {
        view.center[0] = center;
        direct.render(scene, &view, None).unwrap();
        gpu.render(scene, &view, None).unwrap();
        assert_eq!(indirect_args(&gpu, 1), [[6, visible as u32, 0, 0]]);
        assert_eq!(
            direct.pixels().unwrap(),
            gpu.pixels().unwrap(),
            "camera {center}"
        );
    }
    view.center[0] = 0.;
    let mut covered = scene.clone();
    let mut blocker = Entity::sprite("Opaque cover", [0., 0., 1.], [5., 5., 1.], [1.; 4]);
    blocker.visual.as_mut().unwrap().unlit = true;
    covered.entities.push(blocker);
    direct.render(&covered, &view, None).unwrap();
    gpu.render(&covered, &view, None).unwrap();
    assert_eq!(indirect_args(&gpu, 2), [[6, 0, 0, 0], [6, 1, 0, 0]]);
    assert_eq!(direct.pixels().unwrap(), gpu.pixels().unwrap());
    covered
        .entities
        .last_mut()
        .unwrap()
        .visual
        .as_mut()
        .unwrap()
        .color[3] = 0.8;
    direct.render(&covered, &view, None).unwrap();
    gpu.render(&covered, &view, None).unwrap();
    assert!(indirect_args(&gpu, 2)[0][1] > 0);
    assert_eq!(direct.pixels().unwrap(), gpu.pixels().unwrap());

    let mut water = Entity::sprite("Water", [0.0, -0.4, 0.1], [3.0, 1.7, 1.], [1.; 4]);
    water.water = Some(Default::default());
    let mut lamp = Entity::empty("Off-screen lamp", [5.0, 0.8, 0.]);
    lamp.light = Some(crate::effects::Light2D::default());
    let mut caster = Entity::sprite(
        "Off-screen caster",
        [3.9, 0.8, 0.],
        [0.25, 1.2, 1.],
        [1.; 4],
    );
    caster.body = Some(crate::Body {
        kind: crate::BodyKind::Static,
        ..Default::default()
    });
    let mut receiver = Entity::sprite("Lit receiver", [2.1, 0.8, 0.3], [1.6, 1.6, 1.], [1.; 4]);
    receiver.body = Some(crate::Body {
        kind: crate::BodyKind::Static,
        ..Default::default()
    });
    game.project
        .scene
        .entities
        .extend([water, lamp, receiver, caster]);
    let mut a = crate::runtime::Runtime::from_current_scene(&game.project).unwrap();
    let mut b = crate::runtime::Runtime::from_current_scene(&game.project).unwrap();
    for tick in 0..12 {
        a.step_frame(1. / 60., &Default::default());
        b.step_frame(1. / 60., &Default::default());
        view.center[0] = if tick % 4 == 0 { 24. } else { 0. };
        direct.render(a.active_scene(), &view, None).unwrap();
        gpu.render(b.active_scene(), &view, None).unwrap();
        assert!(gpu.last_frame_stats().reflection_draws > 0);
        assert_eq!(
            direct.pixels().unwrap(),
            gpu.pixels().unwrap(),
            "tick {tick}"
        );
        assert_eq!(
            crate::runtime::checkpoint::state_hash(&a).unwrap(),
            crate::runtime::checkpoint::state_hash(&b).unwrap()
        );
    }
}

#[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
#[test]
#[ignore = "requires native GPU timestamps and MIR_GPU_VISIBILITY=1"]
fn gpu_visibility_profile_atlas_counts_and_visible_ratios() {
    use std::time::Instant;
    const FRAMES: usize = 80;
    let percentile = |samples: &mut [f64], p: usize| {
        samples.sort_unstable_by(f64::total_cmp);
        samples[(p * samples.len()).div_ceil(100) - 1]
    };
    let view = View {
        zoom: 3.5,
        grid: false,
        ..Default::default()
    };
    for (count, percent) in [(256, 10), (256, 90), (2048, 10), (2048, 90)] {
        let mut game = fixture(count, percent);
        for indirect in [false, true] {
            let mut gpu =
                pollster::block_on(Renderer::offscreen_with_pass_profiling(256, 256)).unwrap();
            assert!(gpu.visibility.is_some());
            if !indirect {
                gpu.visibility = None;
            }
            gpu.load_textures(&game).unwrap();
            let mut cpu = Vec::new();
            let mut world = Vec::new();
            let mut visibility = Vec::new();
            let (mut upload, mut descriptors) = (0, 0);
            for frame in 0..20 + FRAMES {
                game.project.scene.entities[0]
                    .visual
                    .as_mut()
                    .unwrap()
                    .color[0] = (frame % 2) as f32;
                let start = Instant::now();
                gpu.render(&game.project.scene, &view, None).unwrap();
                let elapsed = start.elapsed().as_secs_f64() * 1000.;
                if frame >= 20 {
                    cpu.push(elapsed);
                    let profile = gpu.cpu_render_profile().unwrap();
                    upload += profile.instance_upload_bytes;
                    descriptors += profile.visibility_upload_bytes;
                }
                let status = gpu
                    .flush_render_profile(|sample| {
                        assert_eq!(
                            sample.frame,
                            frame as u64 + 1,
                            "sample must belong to the current frame"
                        );
                        if frame < 20 {
                            return;
                        }
                        if let Some(ms) = sample.milliseconds {
                            match sample.name {
                                "MIR viewport" => world.push(ms),
                                "MIR visibility" => visibility.push(ms),
                                _ => {}
                            }
                        }
                    })
                    .unwrap();
                assert!(status.timestamps_supported);
                assert_eq!(status.submissions_dropped, 0);
                assert_eq!(status.readbacks_failed, 0);
            }
            assert_eq!(world.len(), FRAMES, "world timestamp samples");
            assert_eq!(
                visibility.len(),
                if indirect { FRAMES } else { 0 },
                "compute timestamp samples"
            );
            let mut total = if indirect {
                world.iter().zip(&visibility).map(|(a, b)| a + b).collect()
            } else {
                world
            };
            println!(
                "{} {:?}, count={count}, visible={percent}%, indirect={indirect}, CPU p95/p99={:.3}/{:.3} ms, GPU p95/p99={:.3}/{:.3} ms, instances={upload} B, descriptors={descriptors} B",
                gpu.adapter_name,
                gpu.adapter_backend,
                percentile(&mut cpu, 95),
                percentile(&mut cpu, 99),
                percentile(&mut total, 95),
                percentile(&mut total, 99),
            );
            if indirect {
                assert_eq!(upload, FRAMES * STRIDE as usize);
                assert_eq!(descriptors, 0);
            }
        }
    }
}

#[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
#[test]
#[ignore = "requires native GPU timestamps and MIR_GPU_VISIBILITY=1"]
fn timestamp_batches_survive_in_flight_frames_and_recycling() {
    use std::time::{Duration, Instant};
    let mut game = fixture(256, 31);
    let mut gpu = pollster::block_on(Renderer::offscreen_with_pass_profiling(64, 64)).unwrap();
    assert!(gpu.visibility.is_some());
    gpu.load_textures(&game).unwrap();
    let view = View {
        zoom: 3.5,
        grid: false,
        ..Default::default()
    };
    let mut samples = Vec::new();
    // Fill and drain the entire bounded readback ring several times. On Metal
    // samples must stay associated with their original submission, even while
    // later frames are queued and query sets are recycled.
    const BURST: usize = 8;
    const ROUNDS: usize = 8;
    for round in 0..ROUNDS {
        for frame in 0..BURST {
            game.project.scene.entities[0]
                .visual
                .as_mut()
                .unwrap()
                .color[0] = (frame % 2) as f32;
            gpu.render(&game.project.scene, &view, None).unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let status = gpu
                .poll_render_profile(|sample| {
                    if matches!(sample.name, "MIR viewport" | "MIR visibility") {
                        samples.push(sample);
                    }
                })
                .unwrap();
            assert!(status.timestamps_supported);
            assert_eq!(status.submissions_dropped, 0);
            assert_eq!(status.readbacks_failed, 0);
            if samples.len() >= (round + 1) * BURST * 2 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "asynchronous timestamp drain timed out"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    assert_eq!(samples.len(), BURST * ROUNDS * 2);
    for (frame, passes) in samples.chunks_exact(2).enumerate() {
        assert_eq!(passes[0].name, "MIR visibility");
        assert_eq!(passes[1].name, "MIR viewport");
        for pass in passes {
            assert_eq!(
                pass.frame,
                frame as u64 + 1,
                "duplicate, stale or reordered frame"
            );
            assert!(
                pass.milliseconds
                    .is_some_and(|ms| ms.is_finite() && ms >= 0.),
                "invalid timestamp: {pass:?}"
            );
        }
    }
    gpu.flush_render_profile(|_| panic!("already delivered timestamp batch"))
        .unwrap();
}

#[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
#[test]
#[ignore = "requires native GPU timestamps and MIR_GPU_VISIBILITY=1"]
fn timestamp_diagnostics_preserve_cull_counts_and_frame_identity() {
    use std::time::{Duration, Instant};
    let mut game = fixture(256, 31);
    let mut gpu = pollster::block_on(Renderer::offscreen_inspectable(64, 64)).unwrap();
    assert!(gpu.visibility.is_some());
    gpu.load_textures(&game).unwrap();
    gpu.set_frame_diagnostics(true);
    let mut view = View {
        zoom: 3.5,
        grid: false,
        ..Default::default()
    };
    let mut frames = Vec::new();
    // Alternate the visible group to distinguish readbacks from adjacent frames.
    for index in 0..8 {
        view.center[0] = if index % 2 == 0 { 0. } else { 24. };
        game.project.scene.entities[0]
            .visual
            .as_mut()
            .unwrap()
            .color[0] = (index % 2) as f32;
        gpu.render(&game.project.scene, &view, None).unwrap();
        let frame = gpu.take_frame_diagnostics().unwrap();
        assert!(frame.timestamps_supported && frame.views[0].gpu_pending);
        assert!(frame.views[0].indirect);
        frames.push(frame);
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut completed = 0;
    loop {
        gpu.poll_frame_diagnostics(|readback| {
            assert_eq!(readback.frame, completed + 1);
            assert_eq!(readback.view, 0);
            assert!(!readback.failed);
            assert!(!readback.timings.is_empty());
            assert!(readback.timings.iter().all(|(_, value)| value.is_some()));
            let expected = (0..256)
                .filter(|i| (i * 37 % 100 < 31) == (completed % 2 == 0))
                .count();
            assert_eq!(readback.instances_after, Some(expected as u32));
            frames[completed as usize].views[0].apply_readback(readback);
            completed += 1;
        });
        if completed == 8 {
            break;
        }
        assert!(Instant::now() < deadline, "diagnostics drain timed out");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        frames
            .iter()
            .all(|frame| !frame.views[0].gpu_pending && !frame.views[0].gpu_failed)
    );
}

#[cfg(all(feature = "post-fx", not(target_arch = "wasm32")))]
#[test]
#[ignore = "requires native GPU timestamps"]
fn viewport_and_camera_timestamps_resolve_latest_completed_frame() {
    let game = fixture(256, 31);
    let mut gpu = pollster::block_on(Renderer::offscreen_profiled(64, 64)).unwrap();
    gpu.load_textures(&game).unwrap();
    let mut view = View {
        zoom: 3.5,
        grid: false,
        ..Default::default()
    };
    assert_eq!(gpu.viewport_gpu_ms().unwrap(), None);
    assert_eq!(gpu.camera_effect_gpu_ms().unwrap(), None);
    let (mut previous_viewport_end, mut previous_effect_end) = (0, 0);
    for frame in 0..64 {
        view.effects.blur_radius = if frame % 2 == 0 { 4 } else { 0 };
        gpu.render(&game.project.scene, &view, None).unwrap();
        // Do not wait here: the explicit synchronous getters own the barrier.
        let viewport = gpu.viewport_gpu_ms().unwrap();
        assert!(
            viewport.is_some_and(|ms| ms.is_finite() && ms >= 0.),
            "frame {frame}: {viewport:?}"
        );
        let (start, end) = gpu.viewport_timer.as_ref().unwrap().last_sample();
        assert!(
            start > previous_viewport_end,
            "stale viewport timestamp in frame {frame}"
        );
        previous_viewport_end = end;
        let effects = gpu.camera_effect_gpu_ms().unwrap();
        assert!(
            effects.is_some_and(|ms| ms.is_finite() && ms >= 0.),
            "frame {frame}: {effects:?}"
        );
        if view.effects.is_neutral() {
            assert_eq!(effects, Some(0.));
        } else {
            let (start, end) = gpu.camera_effect_timer.as_ref().unwrap().last_sample();
            assert!(
                start > previous_effect_end,
                "stale camera effect timestamp in frame {frame}"
            );
            previous_effect_end = end;
        }
    }
}
