//! Reproducible scene benchmark, one fixed simulation tick per completed offscreen GPU frame.
use super::*;
use mir_engine::effects::Graphics2D;

pub(super) fn run_budget(
    game: &mir_engine::package::GamePackage,
    options: &Options,
    limit_ms: f64,
) -> Result<(), String> {
    use mir_engine::render::quality::GiBudget;
    use mir_engine::runtime::PresentationFrame;
    use std::hash::{DefaultHasher, Hash, Hasher};
    let trace = read_replay(
        options
            .profile_inputs
            .as_deref()
            .ok_or("Benchmark requires --profile-inputs")?,
        &game.project.settings.bindings,
    )
    .map_err(|error| error.to_string())?;
    let frames = options
        .frame_limit
        .filter(|&frames| frames > 30)
        .ok_or("Benchmark requires more than 30 frames")? as usize;
    let dimensions = [640, 360];
    let setup = Instant::now();
    let mut gpu = pollster::block_on(Renderer::offscreen_profiled(dimensions[0], dimensions[1]))?;
    let loading = Instant::now();
    gpu.load_textures(game)?;
    let load_ms = loading.elapsed().as_secs_f64() * 1000.;
    gpu.wait_for_gpu();
    println!("MIR renderer ready ms={:.3}", setup.elapsed().as_secs_f64() * 1000.);
    let default_camera = View {
        grid: false,
        ..Default::default()
    };
    println!(
        "{} ({:?}) {}×{}, {} fixed ticks per run, {limit_ms:.2} ms budget, render assets ready in {load_ms:.3} ms",
        gpu.adapter_name, gpu.adapter_backend, dimensions[0], dimensions[1], frames
    );
    let mut reference = Vec::with_capacity(frames);
    for (pass, adaptive) in [options.benchmark_adaptive_first, !options.benchmark_adaptive_first]
        .into_iter()
        .enumerate()
    {
        let mut runtime = Runtime::from_current_scene(&game.project)?;
        let mut presentation = PresentationFrame::default();
        let mut policy = GiBudget::new(limit_ms)?;
        let (mut simulation, mut submission, mut viewport, mut waited) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let (mut over_budget, mut full_quality, mut switches) = (0, 0, 0);
        let mut worst_frame = (0, 0., 0.);
        for index in 0..frames {
            let start = Instant::now();
            runtime.step_frame(1. / 60., &trace[index % trace.len()]);
            let frame_start = Instant::now();
            let camera = runtime.play_camera();
            let view = camera.as_ref().unwrap_or(&default_camera);
            let scene = presentation.update_mut(&runtime, view);
            let authored_gi = scene.graphics.gi;
            let gi = authored_gi && (!adaptive || policy.gi_enabled());
            scene.graphics.gi = gi;
            gpu.render(scene, view, None)?;
            let submitted = frame_start.elapsed().as_secs_f64() * 1000.;
            gpu.wait_for_gpu();
            let elapsed = start.elapsed().as_secs_f64() * 1000.;
            if index >= 30 {
                simulation.push(frame_start.duration_since(start).as_secs_f64() * 1000.);
                submission.push(submitted);
                waited.push(elapsed);
                viewport.extend(gpu.viewport_gpu_ms()?);
                over_budget += usize::from(elapsed > limit_ms);
                if elapsed > worst_frame.1 {
                    worst_frame = (index + 1, elapsed, submitted);
                }
                full_quality += usize::from(gi);
                if adaptive && authored_gi {
                    policy.observe(elapsed);
                    switches += usize::from(gi != policy.gi_enabled());
                }
            }
            let state = serde_json::to_vec(&exposure_trace::Tick::capture(&runtime, index + 1))
                .map_err(|error| error.to_string())?;
            let mut hash = DefaultHasher::new();
            state.hash(&mut hash);
            let state = hash.finish();
            if pass == 0 {
                reference.push(state);
            } else if state != reference[index] {
                return Err(format!(
                    "Render quality changed fixed-tick state at tick {}",
                    index + 1
                ));
            }
        }
        let stats = |values: &mut Vec<f64>| {
            values.sort_by(f64::total_cmp);
            (!values.is_empty()).then(|| {
                [500, 950, 990, 999]
                    .map(|percentile| values[(percentile * values.len()).div_ceil(1000) - 1])
            })
        };
        let mode = if adaptive { "adaptive" } else { "fixed" };
        // Read back once, outside the frame samples. Compare profiles built by the same toolchain.
        let mut pixels = DefaultHasher::new();
        gpu.pixels()?.hash(&mut pixels);
        println!("MIR {mode} last frame rgba={:016x}", pixels.finish());
        let (worst_tick, max_ms, worst_submission_ms) = worst_frame;
        println!(
            "{mode}: {} samples, p50/p95/p99/p99.9 in ms, simulation {:?}, submission {:?}, viewport GPU {:?}, completed {:?}, over budget {over_budget}, GI frames {full_quality}, switches {switches}, max {max_ms:.3} ms at tick {worst_tick} (submission {worst_submission_ms:.3} ms), last frame draws {}",
            waited.len(),
            stats(&mut simulation),
            stats(&mut submission),
            stats(&mut viewport),
            stats(&mut waited),
            crate::graphics::draws(&gpu)
        );
    }
    Ok(())
}
pub(super) fn run(
    game: &mir_engine::package::GamePackage,
    options: &Options,
) -> Result<(), String> {
    let trace = read_replay(
        options
            .profile_inputs
            .as_deref()
            .ok_or("Benchmark requires --profile-inputs")?,
        &game.project.settings.bindings,
    )
    .map_err(|e| e.to_string())?;
    let frames = options.frame_limit.ok_or("Benchmark requires --frames")? as usize;
    if frames <= 30 {
        return Err("Benchmark needs more than 30 frames".into());
    }
    if options.capture.iter().any(|(tick, _)| *tick > frames) {
        return Err("Capture tick exceeds benchmark length".into());
    }
    let mut renderer = pollster::block_on(Renderer::offscreen(1280, 720))?;
    renderer.load_textures(game)?;
    let view = View {
        grid: false,
        ..Default::default()
    };
    println!(
        "Adapter={} 1280x720, fixed 60 Hz, one GPU fence per frame",
        renderer.adapter_name
    );
    let mut samples: [Vec<Duration>; 6] = Default::default();
    let mut submission: [Vec<Duration>; 6] = Default::default();
    let names = ["off", "gi", "ao", "bloom", "aa", "all"];
    // Balanced crossover: every setting occupies each position once and follows every other setting.
    let order = [0, 1, 5, 2, 4, 3];
    for (round, i) in (0..6).flat_map(|r| order.map(move |v| (r, (v + r) % 6))) {
        let mut project = game.project.clone();
        project.scene.graphics = Graphics2D {
            gi: i == 1 || i == 5,
            ao: i == 2 || i == 5,
            bloom: i == 3 || i == 5,
            aa: i == 4 || i == 5,
        };
        let mut runtime = Runtime::new(&project)?;
        let mut frame = mir_engine::runtime::PresentationFrame::default();
        for n in 0..frames {
            let started = Instant::now();
            runtime.step_frame(1. / 60., &trace[n % trace.len()]);
            let camera = runtime.play_camera();
            let camera = camera.as_ref().unwrap_or(&view);
            renderer.render(frame.update(&runtime, camera), camera, None)?;
            let submitted = started.elapsed();
            renderer.wait_for_gpu();
            if n >= 30 {
                samples[i].push(started.elapsed());
                submission[i].push(submitted);
            }
            // Capture the GPU output outside the timed interval, with all captures at the same tick and grain seed.
            if round == 0 && options.capture.iter().any(|(tick, _)| *tick == n + 1) {
                let (_, base) = options
                    .capture
                    .iter()
                    .find(|(tick, _)| *tick == n + 1)
                    .unwrap();
                let path = base.with_file_name(format!(
                    "{}-{}.png",
                    base.file_stem()
                        .and_then(|s| s.to_str())
                        .ok_or("Invalid capture name")?,
                    names[i]
                ));
                renderer.save_offscreen(&path)?;
            }
        }
        renderer.reset_frame_sequence();
    }
    println!("effect,samples,mean_ms,p50_ms,p95_ms,submit_p50_ms");
    for ((name, times), cpu) in names.iter().zip(&mut samples).zip(&mut submission) {
        cpu.sort_unstable();
        times.sort_unstable();
        let n = times.len();
        let ms = |p: usize| times[(p * n).div_ceil(100) - 1].as_secs_f64() * 1000.;
        println!(
            "{name},{n},{:.3},{:.3},{:.3},{:.3}",
            times.iter().sum::<Duration>().as_secs_f64() * 1000. / n as f64,
            ms(50),
            ms(95),
            cpu[n.div_ceil(2) - 1].as_secs_f64() * 1000.
        );
    }
    Ok(())
}
