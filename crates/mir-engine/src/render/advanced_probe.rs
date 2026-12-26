//! Opt-in experiment. Uses the shipping render graph with a smaller freshly computed GI grid.
use super::Renderer;
use crate::{
    Project, Scene,
    camera::View,
    package::GamePackage,
    runtime::{PresentationFrame, Runtime, exposure_trace},
};
use std::{fs::File, time::Instant};

const SIZE: [u32; 2] = [640, 360];
const FRAMES: usize = 180;
const SAMPLES: [usize; 6] = [30, 59, 89, 90, 119, 179];

fn renderer(coarse: bool) -> Renderer {
    let mut gpu = pollster::block_on(Renderer::offscreen_profiled(SIZE[0], SIZE[1])).unwrap();
    if coarse {
        gpu.transport_rows = 44;
    }
    gpu
}

fn frame(gpu: &mut Renderer, scene: &Scene, camera: &View) -> Vec<u8> {
    gpu.render(scene, camera, None).unwrap();
    gpu.pixels().unwrap()
}

#[test]
#[ignore = "requires a native GPU and the compiled RADIANCE package"]
fn half_resolution_indirect_light_on_radiance() {
    let game_path = std::env::var_os("MIR_RADIANCE_GAME")
        .expect("Set MIR_RADIANCE_GAME to the RADIANCE package");
    let game = GamePackage::from_json(&std::fs::read(game_path).unwrap()).unwrap();
    assert!(
        game.project.scene.graphics.gi,
        "RADIANCE must enable indirect light"
    );
    let inputs = exposure_trace::read_inputs(
        File::open(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../examples/nightwatch-harbour/profile-inputs.json"
        ))
        .unwrap(),
    )
    .unwrap();
    let neutral_camera = View {
        grid: false,
        ..Default::default()
    };
    let mut reference_images: Vec<Vec<u8>> = Vec::new();
    let mut reference_states = Vec::new();
    let mut p99_ms = [0.; 2];
    let mut memory = [0; 2];
    let mut max_mean = 0_f64;
    let mut max_p99 = 0;
    let mut max_rgb = 0;
    for (run, coarse) in [false, true].into_iter().enumerate() {
        let mut gpu = renderer(coarse);
        let mut runtime = Runtime::from_current_scene(&game.project).unwrap();
        let mut presentation = PresentationFrame::default();
        gpu.load_textures(&game).unwrap();
        let mut times = Vec::new();
        let mut sample = 0;
        for index in 0..FRAMES {
            exposure_trace::step(&mut runtime, &inputs, index);
            let mut view = runtime
                .play_camera()
                .unwrap_or_else(|| neutral_camera.clone());
            if index >= 90 {
                view.center[0] += 2.;
            }
            let scene = presentation.update(&runtime, &view);
            let start = Instant::now();
            gpu.render(scene, &view, None).unwrap();
            gpu.wait_for_gpu();
            if index >= 30 {
                times.push(start.elapsed().as_secs_f64() * 1000.);
            }
            let state =
                serde_json::to_vec(&exposure_trace::Tick::capture(&runtime, index + 1)).unwrap();
            if coarse {
                assert_eq!(state, reference_states[index]);
            } else {
                reference_states.push(state);
            }
            if SAMPLES.get(sample) != Some(&index) {
                continue;
            }
            let pixels = gpu.pixels().unwrap();
            if coarse {
                let (mean, p99, peak) = super::rgb_error(&reference_images[sample], &pixels);
                max_mean = max_mean.max(mean);
                max_p99 = max_p99.max(p99);
                max_rgb = max_rgb.max(peak);
            } else {
                reference_images.push(pixels);
            }
            if coarse && index == 90 {
                // Grain uses the presentation sequence, so start both cut draws from the same sequence.
                gpu.reset_frame_sequence();
                let after_cut = frame(&mut gpu, scene, &view);
                let mut fresh = renderer(true);
                fresh.load_textures(&game).unwrap();
                assert_eq!(after_cut, frame(&mut fresh, scene, &view));
            } else if index == 90 {
                gpu.reset_frame_sequence();
                gpu.render(scene, &view, None).unwrap();
                gpu.wait_for_gpu();
            }
            sample += 1;
        }
        times.sort_by(f64::total_cmp);
        p99_ms[run] = times[(times.len() * 99).div_ceil(100) - 1];
        let (width, height) = gpu.transport.as_ref().unwrap().dimensions();
        memory[run] = gpu.transport_working_bytes();
        println!(
            "{} {:?} coarse={coarse} {width}×{height}: {} frames, P99 {:.3} ms, {} transport bytes",
            gpu.adapter_name,
            gpu.adapter_backend,
            times.len(),
            p99_ms[run],
            memory[run]
        );
    }
    let accepted = max_rgb != 0
        && max_mean <= 2.
        && max_p99 <= 12
        && p99_ms[1] <= p99_ms[0] * 0.85
        && memory[1] <= memory[0];
    println!(
        "worst sampled mean RGB error={max_mean:.4}, P99 RGB error={max_p99}, maximum RGB error={max_rgb}, meets adoption thresholds={accepted}"
    );

    // GI-disabled 2D and legacy cube rendering reuse the standard path.
    let mut baseline = renderer(false);
    let mut candidate = renderer(true);
    for template in ["starter-2d", "empty"] {
        let mut project = Project::new("Existing project".into(), template).unwrap();
        let mut view = neutral_camera.clone();
        if template == "empty" {
            view.mode = "3d".into();
            let mut cube = crate::Entity::sprite("Cube", [0.; 3], [2.; 3], [0.4, 0.7, 0.2, 1.]);
            cube.visual.as_mut().unwrap().shape = crate::Shape::Cube;
            project.scene.entities.push(cube);
        }
        let game = GamePackage::from_json(&GamePackage::new(project).to_json().unwrap()).unwrap();
        assert!(game.project.scene.graphics.disabled());
        let reference = frame(&mut baseline, &game.project.scene, &view);
        assert!(reference.chunks_exact(4).any(|pixel| pixel[3] > 0));
        assert_eq!(reference, frame(&mut candidate, &game.project.scene, &view));
    }
}

#[test]
#[ignore = "requires a native GPU"]
fn coarse_indirect_light_preserves_protected_translucent_pixels() {
    let mut project = Project::new("Protected pixels".into(), "empty").unwrap();
    let mut sprite = crate::Entity::sprite(
        "Protected art",
        [0., 0., 0.2],
        [2., 2., 1.],
        [0.9, 0.3, 0.2, 0.5],
    );
    sprite.visual.as_mut().unwrap().render_protection = Some([0., 0., 1., 1.]);
    let view = View {
        grid: false,
        ..Default::default()
    };
    let mut baseline = renderer(false);
    let mut candidate = renderer(true);
    project.scene.entities.push(sprite);
    let center = ((SIZE[1] / 2 * SIZE[0] + SIZE[0] / 2) * 4) as usize;
    let blended = frame(&mut baseline, &project.scene, &view);
    let source = &blended[center..center + 4];
    project.scene.entities[0].visual.as_mut().unwrap().color[3] = 1.;
    let opaque = frame(&mut baseline, &project.scene, &view);
    assert_ne!(
        source,
        &opaque[center..center + 4],
        "test pixel must include translucent art"
    );
    project.scene.entities[0].visual.as_mut().unwrap().color[3] = 0.5;

    let mut lamp = crate::Entity::empty("Moving light", [0.5, 1., 0.3]);
    lamp.light = Some(crate::effects::Light2D::default());
    project.scene.entities.push(lamp);
    project.scene.graphics.gi = true;
    project.scene.graphics.ao = true;
    for x in [-1., 0., 1.] {
        project.scene.entities[1].transform.position[0] = x;
        let full = frame(&mut baseline, &project.scene, &view);
        let coarse = frame(&mut candidate, &project.scene, &view);
        for y in SIZE[1] / 2 - 20..SIZE[1] / 2 + 20 {
            let start = ((y * SIZE[0] + SIZE[0] / 2 - 20) * 4) as usize;
            let row = start..start + 40 * 4;
            assert_eq!(&coarse[row.clone()], &full[row]);
        }
        assert!(
            full.chunks_exact(4)
                .zip(coarse.chunks_exact(4))
                .all(|(a, b)| a[3] == b[3])
        );
    }
}

// Run on each real target backend with the same package and replay inputs.
// The GPU paths are candidates, not adopted defaults; metrics are printed
// instead of asserting an arbitrary visual/performance threshold.
#[cfg(feature = "render-profiling")]
#[test]
#[ignore = "requires a native GPU and the compiled nightwatch-harbour package"]
fn gpu_lighting_candidates_on_nightwatch_harbour() {
    use super::{DistanceShadowMode, RadianceCascadeQuality};
    use std::collections::BTreeMap;
    let game_path = std::env::var_os("MIR_RADIANCE_GAME")
        .expect("Set MIR_RADIANCE_GAME to the nightwatch-harbour package");
    let game = GamePackage::from_json(&std::fs::read(game_path).unwrap()).unwrap();
    assert!(game.project.scene.graphics.gi);
    let inputs = exposure_trace::read_inputs(
        File::open(concat!(env!("CARGO_MANIFEST_DIR"),
            "/../../examples/nightwatch-harbour/profile-inputs.json")).unwrap(),
    ).unwrap();
    // Keep the default comparison small, but allow the same replay at another native resolution.
    let size = std::env::var("MIR_LIGHTING_SIZE").map_or(SIZE, |value| {
        let (width, height) = value.split_once('x').expect("MIR_LIGHTING_SIZE must be WIDTHxHEIGHT");
        let size = [width.parse::<u32>().unwrap(), height.parse::<u32>().unwrap()];
        assert!(size.iter().all(|&dimension| (1..=4096).contains(&dimension)));
        size
    });
    let require_candidates = std::env::var_os("MIR_REQUIRE_GPU_LIGHTING").is_some();
    println!("Nightwatch candidate comparison: {}x{}, {FRAMES} ticks", size[0], size[1]);
    let mut reference_states = Vec::new();
    let mut reference_images = Vec::new();
    for (name, shadow, quality) in [
        ("cpu", DistanceShadowMode::Polar, None),
        ("legacy-jfa", DistanceShadowMode::LegacyCombined, None),
        ("jfa", DistanceShadowMode::DistanceField, None),
        ("adaptive", DistanceShadowMode::Adaptive, None),
        ("rc-low", DistanceShadowMode::Polar, Some(RadianceCascadeQuality::Low)),
        ("rc-high", DistanceShadowMode::Polar, Some(RadianceCascadeQuality::High)),
        ("combined", DistanceShadowMode::DistanceField, Some(RadianceCascadeQuality::High)),
    ] {
        let mut gpu = pollster::block_on(Renderer::offscreen_with_pass_profiling(size[0], size[1])).unwrap();
        if !gpu.set_distance_shadow_mode(shadow) || !gpu.set_radiance_cascade_quality(quality) {
            println!("{} {:?} {name}: unsupported, not verified", gpu.adapter_name, gpu.adapter_backend);
            assert!(!require_candidates, "{name} was requested but the adapter does not support it");
            continue;
        }
        gpu.load_textures(&game).unwrap();
        let mut runtime = Runtime::from_current_scene(&game.project).unwrap();
        let mut presentation = PresentationFrame::default();
        let mut waited = Vec::new();
        let mut gpu_times = BTreeMap::<u64, f64>::new();
        let mut invalid = 0;
        let (mut distance_passes, mut radiance_passes) = (0usize, 0usize);
        let mut samples = 0;
        let mut rgb = (0_f64, 0, 0);
        let mut peak_bytes = 0;
        let mut path_totals = [0u64; 7];
        let mut collect = |pass: super::profiling::GpuPassTiming| {
            if pass.name == "MIR distance field" {
                distance_passes += 1;
            }
            if pass.name.starts_with("MIR radiance cascade") {
                radiance_passes += 1;
            }
            if pass.frame > 30 {
                if let Some(ms) = pass.milliseconds {
                    *gpu_times.entry(pass.frame).or_default() += ms;
                } else {
                    invalid += 1;
                }
            }
        };
        for index in 0..FRAMES {
            exposure_trace::step(&mut runtime, &inputs, index);
            let mut view = runtime.play_camera().unwrap_or_else(|| View { grid: false, ..Default::default() });
            if index >= 90 { view.center[0] += 2.; }
            let scene = presentation.update(&runtime, &view);
            let start = Instant::now();
            gpu.render(scene, &view, None).unwrap();
            let paths = gpu.shadow_stats();
            path_totals[0] += u64::from(paths.polar_lights);
            path_totals[1] += u64::from(paths.distance_lights);
            path_totals[2] += u64::from(paths.refined_lights);
            path_totals[3] += u64::from(paths.polar_rows_built);
            path_totals[4] += u64::from(paths.field_reused);
            path_totals[5] += u64::from(paths.eligible_distance_lights);
            path_totals[6] += u64::from(paths.eligible_refined_lights);
            gpu.wait_for_gpu();
            if index >= 30 { waited.push(start.elapsed().as_secs_f64() * 1000.); }
            gpu.poll_render_profile(&mut collect);
            peak_bytes = peak_bytes.max(gpu.cpu_render_profile().unwrap().reserved_bytes);
            let state = serde_json::to_vec(&exposure_trace::Tick::capture(&runtime, index + 1)).unwrap();
            if name == "cpu" { reference_states.push(state); }
            else { assert_eq!(state, reference_states[index], "replay tick {index}"); }
            if SAMPLES.get(samples) == Some(&index) {
                let pixels = gpu.pixels().unwrap();
                if name == "cpu" { reference_images.push(pixels); }
                else {
                    let error = super::rgb_error(&reference_images[samples], &pixels);
                    rgb = (rgb.0.max(error.0), rgb.1.max(error.1), rgb.2.max(error.2));
                }
                samples += 1;
            }
        }
        let status = gpu.flush_render_profile(&mut collect).unwrap();
        let percentile = |mut values: Vec<f64>, p: usize| {
            values.sort_by(f64::total_cmp);
            (!values.is_empty()).then(|| values[(values.len()*p).div_ceil(100)-1])
        };
        let complete_gpu_times = invalid == 0 && status.submissions_dropped == 0 && status.readbacks_failed == 0
            && gpu_times.len() == waited.len();
        println!("{} {:?} {name}: waited median={:?} p95={:?} ms, GPU p95={:?} ms (complete={complete_gpu_times}), logical peak bytes={peak_bytes}, RGB mean/p99/max={rgb:?}",
            gpu.adapter_name, gpu.adapter_backend,
            percentile(waited.clone(), 50), percentile(waited, 95),
            if complete_gpu_times { percentile(gpu_times.into_values().collect(), 95) } else { None });
        if name != "cpu" {
            assert!(gpu.gpu_lighting_reserved_bytes() > 0, "candidate never allocated");
        }
        // An allocated texture is not proof that the candidate executed rather than fell back.
        // Count the actual pass labels, including warm-up; a cached field need not dispatch every frame.
        println!("    timestamped distance passes={distance_passes}, radiance passes={radiance_passes}, polar/jfa/refined/rows built/cache hits/eligible jfa/eligible refined={path_totals:?}");
        if status.timestamps_supported && status.submissions_dropped == 0 && status.readbacks_failed == 0 {
            if shadow == DistanceShadowMode::Polar { assert_eq!(distance_passes, 0, "polar path must not build a field"); }
            if require_candidates && shadow == DistanceShadowMode::LegacyCombined {
                assert!(distance_passes > 0, "legacy field must actually dispatch");
            }
            if require_candidates && shadow == DistanceShadowMode::DistanceField {
                assert!(distance_passes > 0 && path_totals[1] + path_totals[2] > 0,
                    "forced JFA candidate did not execute; fallback-only run is not certified");
            }
            assert_eq!(radiance_passes > 0, quality.is_some(), "radiance path execution");
        } else if require_candidates {
            panic!("candidate pass execution could not be verified through GPU profiling");
        }
    }
}

/// Compare cached versus freshly resolved GI through door, light and camera changes.
#[test]
#[ignore = "requires a native GPU for radiance cache and dynamic occlusion pixels"]
fn radiance_cache_preserves_dynamic_door_and_camera_pixels() {
    use super::RadianceCascadeQuality;
    use crate::{Entity, effects::Light2D, tilemap::{Layer, Tile}};
    let mut project = Project::new("Radiance cache door".into(), "empty").unwrap();
    project.scene.graphics.gi = true;
    project.scene.graphics.ao = true;
    project.scene.tiles = vec![Tile { cell: [-2, 0], layer: Layer::Ground, texture: None, region: None }];
    let door = Tile { cell: [0, 0], layer: Layer::Ground, texture: None, region: None };
    project.scene.tiles.push(door.clone());
    let mut lamp = Entity::empty("Moving lamp", [-1., 1.5, 0.]);
    lamp.light = Some(Light2D { radius: 5., color: [1.,0.3,0.1,1.], ..Default::default() });
    project.scene.entities = vec![lamp];
    let mut view = View { zoom: 4., grid: false, ..Default::default() };
    let mut gpu = pollster::block_on(Renderer::offscreen(160,90)).unwrap();
    for quality in [RadianceCascadeQuality::Low, RadianceCascadeQuality::High] {
        assert!(gpu.set_radiance_cascade_quality(Some(quality)));
        view.center = [0.; 3];
        project.scene.tiles.truncate(1);
        project.scene.tiles.push(door.clone());
        project.scene.entities[0].transform.position = [-1., 1.5, 0.];
        let mut previous = None;
        for stage in 0..5 {
            match stage {
                1 => { project.scene.tiles.pop(); },
                2 => { project.scene.entities[0].transform.position[0] += 1.5; },
                3 => { view.center[0] += 0.65; },
                4 => { project.scene.tiles.push(door.clone()); },
                _ => {},
            }
            gpu.render(&project.scene, &view, None).unwrap();
            assert!(gpu.gpu_radiance_upload_bytes() > 0, "{quality:?} stage {stage} must dirty inputs");
            let changed = gpu.pixels().unwrap();
            if let Some(previous) = &previous { assert_ne!(&changed, previous, "stage {stage} must change rendered pixels"); }
            gpu.render(&project.scene, &view, None).unwrap();
            assert_eq!(gpu.gpu_radiance_upload_bytes(), 0);
            assert_eq!(gpu.pixels().unwrap(), changed, "warm cached pixels, stage {stage}");
            // Force only the field to rebuild, leaving the same resources and inputs.
            gpu.radiance_cascades.as_mut().unwrap().invalidate_output();
            gpu.render(&project.scene, &view, None).unwrap();
            assert_eq!(gpu.pixels().unwrap(), changed, "fresh solve pixels, stage {stage}");
            previous = Some(changed);
        }
        // Compare the final closed-door state against the existing deterministic CPU transport.
        let candidate = previous.unwrap();
        assert!(gpu.set_radiance_cascade_quality(None));
        let cpu = frame(&mut gpu, &project.scene, &view);
        println!("Radiance {quality:?}: door/light/camera cache parity; final CPU RGB mean/p99/max={:?}", super::rgb_error(&cpu, &candidate));
    }
}

/// A tile-only light certifies the owner-independent path. A camera cut,
/// geometry removal, and the legacy route must never read a stale field or map.
#[test]
#[ignore = "requires a native compute-capable GPU"]
fn adaptive_shadow_routes_cache_and_fallback() {
    use crate::{Entity, Project, effects::Light2D, tilemap::{Layer, Tile}};
    use super::DistanceShadowMode;
    let mut project = Project::new("Shadow path regression".into(), "empty").unwrap();
    project.scene.entities.clear();
    project.scene.tiles.clear();
    project.scene.graphics = Default::default();
    project.scene.tiles.push(Tile { cell: [0, 0], layer: Layer::Ground, texture: None, region: None });
    let mut light = Entity::empty("Light", [-2., 0.5, 0.]);
    light.light = Some(Light2D { radius: 4., ..Default::default() });
    project.scene.entities.push(light);
    let mut view = View { zoom: 10., grid: false, ..Default::default() };
    let mut gpu = pollster::block_on(Renderer::offscreen(256, 256)).unwrap();
    assert!(gpu.set_distance_shadow_mode(DistanceShadowMode::DistanceField));
    gpu.render(&project.scene, &view, None).unwrap();
    let first = gpu.shadow_stats();
    assert_eq!(first.distance_lights, 1);
    assert_eq!(first.polar_rows_built, 0);
    assert!(first.field_built);
    let pixels = gpu.pixels().unwrap();
    gpu.render(&project.scene, &view, None).unwrap();
    assert!(gpu.shadow_stats().field_reused);
    assert_eq!(gpu.pixels().unwrap(), pixels);
    view.center[0] = 15.;
    gpu.render(&project.scene, &view, None).unwrap();
    assert_eq!(gpu.shadow_stats().polar_lights, 1);
    assert!(!gpu.shadow_stats().field_built);
    view.center[0] = 0.;
    project.scene.tiles.clear();
    gpu.render(&project.scene, &view, None).unwrap();
    assert_eq!(gpu.shadow_stats().polar_lights, 1);
    assert!(!gpu.shadow_stats().field_built);
}


/// Render a real tile/spotlight level with multiple density and camera phases.
/// This keeps a parallel light on Polar while independently eligible lights
/// can share one field. Report quality and work, not just the requested mode.
#[test]
#[ignore = "requires native GPU for adaptive mixed-route performance and pixels"]
fn adaptive_shadow_density_benchmark() {
    use super::DistanceShadowMode;
    use crate::{Entity, effects::Light2D, tilemap::{Layer, Tile}};
    let size = std::env::var("MIR_LIGHTING_SIZE").map_or([1280,720], |value| {
        let (w,h) = value.split_once('x').unwrap(); [w.parse().unwrap(),h.parse().unwrap()]
    });
    for count in [4, 12] {
        let mut project = Project::new("adaptive mixed level".into(), "empty").unwrap();
        project.scene.entities.clear();
        project.scene.tiles.clear();
        project.scene.graphics = Default::default();
        for x in (-5..=5).step_by(2) {
            for y in [-3,2] {
                project.scene.tiles.push(Tile { cell: [x,y], layer: Layer::Ground, texture: None, region: None });
            }
        }
        for i in 0..count {
            let x = (i % 6) as f32 * 1.3 - 3.25;
            let y = if i < 6 { -0.75 } else { 0.75 };
            let mut e = Entity::empty("Lamp", [x,y,0.]);
            e.light = Some(Light2D { radius: 4.1, color: [1.,0.8,0.6,0.35], ..Default::default() });
            project.scene.entities.push(e);
        }
        let mut parallel = Entity::empty("Parallel", [0.,4.,0.]);
        parallel.light = Some(Light2D { radius: 6., parallel_width: Some(5.), ..Default::default() });
        project.scene.entities.push(parallel);
        project.settings.light_limit = count+1;
        if count == 12 {
            if let Some(path) = std::env::var_os("MIR_ADAPTIVE_STRESS_PACKAGE") {
                let package = GamePackage::new(project.clone());
                std::fs::write(path, package.to_json().unwrap()).unwrap();
            }
        }
        let mut reference = Vec::new();
        for mode in [DistanceShadowMode::Polar, DistanceShadowMode::DistanceField, DistanceShadowMode::Adaptive] {
            let mut gpu = pollster::block_on(Renderer::offscreen(size[0],size[1])).unwrap();
            gpu.set_light_limit(count+1).unwrap();
            assert!(gpu.set_distance_shadow_mode(mode));
            let mut view = View { zoom: 6., grid: false, ..Default::default() };
            let mut times = Vec::new();
            let mut totals = [0u64; 7];
            let mut errors = (0_f64,0usize,0usize);
            let mut samples=0;
            for frame in 0..90 {
                // Distinguish stable field reuse, moving camera, and stopped camera.
                view.center[0] = if frame < 30 {0.} else if frame < 60 { (frame-30) as f32*0.02 } else {0.6};
                let start = Instant::now();
                gpu.render(&project.scene,&view,None).unwrap();
                gpu.wait_for_gpu();
                if frame >= 12 { times.push(start.elapsed().as_secs_f64()*1000.); }
                let stats = gpu.shadow_stats();
                for (total, value) in totals.iter_mut().zip([stats.polar_lights,stats.distance_lights,stats.refined_lights,stats.polar_rows_built,u32::from(stats.field_built),u32::from(stats.field_reused),stats.eligible_distance_lights+stats.eligible_refined_lights]) { *total += u64::from(value); }
                assert!(stats.polar_lights >= 1, "parallel beam must stay polar");
                if [20,50,80].contains(&frame) {
                    let pixels = gpu.pixels().unwrap();
                    if mode == DistanceShadowMode::Polar { reference.push(pixels); }
                    else { let e=super::rgb_error(&reference[samples], &pixels); errors=(errors.0.max(e.0),errors.1.max(e.1),errors.2.max(e.2)); }
                    samples+=1;
                }
            }
            times.sort_by(f64::total_cmp);
            println!("Adaptive density {}x{} lights={} {:?} waited p50={:.3} p95={:.3} ms field_reserved={} RGB mean/p99/max={:?} polar/jfa/refined/rows/builds/reuses/eligible={:?}",size[0],size[1],count+1,mode,times[times.len()/2],times[(times.len()*95).div_ceil(100)-1],gpu.gpu_lighting_reserved_bytes(),errors,totals);
            if mode == DistanceShadowMode::Adaptive && count == 12 && size[0]>=1280 {
                assert!(totals[1]+totals[2]>0 && totals[4]>0 && totals[5]>0, "adaptive must actually choose/reuse a field in this eligible dense level");
            }
        }
    }
}
