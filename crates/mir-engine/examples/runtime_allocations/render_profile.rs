use mir_engine::render::{Renderer, profiling::GpuProfileStatus};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

#[derive(Default)]
pub(super) struct Report {
    frames: BTreeSet<u64>,
    cpu: BTreeMap<&'static str, Vec<f64>>,
    gpu: BTreeMap<&'static str, Vec<f64>>,
    upload_bytes: usize,
    visibility_upload_bytes: usize,
    reserved_bytes: u64,
    max_draws: u64,
    max_quads: u32,
    max_texture_bindings: u32,
    max_bindless_draws: u32,
    invalid_timestamps: BTreeMap<&'static str, usize>,
    status: GpuProfileStatus,
}

impl Report {
    pub(super) fn frame(&mut self, renderer: &Renderer, elapsed: Duration) {
        let profile = renderer.cpu_render_profile().expect("profiled renderer");
        self.frames.insert(profile.frame);
        for (name, time) in [
            ("total", elapsed),
            ("sort", profile.sort),
            ("geometry", profile.geometry),
            ("instance and camera upload", profile.upload),
            ("encode", profile.encode),
            ("submit", profile.submit),
        ] {
            self.cpu
                .entry(name)
                .or_default()
                .push(time.as_secs_f64() * 1000.);
        }
        self.upload_bytes += profile.instance_upload_bytes;
        self.visibility_upload_bytes += profile.visibility_upload_bytes;
        self.reserved_bytes = self.reserved_bytes.max(profile.reserved_bytes);
        let stats = renderer.last_frame_stats();
        let draws = u64::from(stats.world_draws)
            + u64::from(stats.reflection_draws)
            + u64::from(stats.hud_draws);
        self.max_draws = self.max_draws.max(draws);
        self.max_quads = self.max_quads.max(stats.quads);
        self.max_texture_bindings = self.max_texture_bindings.max(stats.world_texture_bindings);
        self.max_bindless_draws = self.max_bindless_draws.max(stats.bindless_draws);
    }

    pub(super) fn poll(&mut self, renderer: &mut Renderer, flush: bool) {
        let read = |sample: mir_engine::render::profiling::GpuPassTiming| {
            if self.frames.contains(&sample.frame) {
                match sample.milliseconds {
                    Some(ms) => self.gpu.entry(sample.name).or_default().push(ms),
                    None => *self.invalid_timestamps.entry(sample.name).or_default() += 1,
                }
            }
        };
        self.status = if flush {
            renderer.flush_render_profile(read)
        } else {
            renderer.poll_render_profile(read)
        }
        .expect("profiled renderer");
    }

    pub(super) fn print(mut self) {
        fn print_series(domain: &str, series: &mut BTreeMap<&str, Vec<f64>>) {
            for (name, samples) in series {
                samples.sort_unstable_by(f64::total_cmp);
                let p = |p: usize| samples[(p * samples.len()).div_ceil(100) - 1];
                println!(
                    "{domain} {name}: {} samples, p95 {:.4} ms, p99 {:.4} ms",
                    samples.len(),
                    p(95),
                    p(99)
                );
            }
        }
        print_series("CPU", &mut self.cpu);
        print_series("GPU", &mut self.gpu);
        if self.status.timestamps_supported {
            println!(
                "GPU queries: {} dropped submissions, {} failed mappings, {} invalid measured intervals",
                self.status.submissions_dropped,
                self.status.readbacks_failed,
                self.invalid_timestamps.values().sum::<usize>(),
            );
            for (name, samples) in self.invalid_timestamps {
                println!("GPU unavailable {name}: {samples} invalid intervals");
            }
        } else {
            println!("GPU queries: unsupported on this adapter");
        }
        println!(
            "Render resources: peak {} scene draws, {} quads; {} B total instance uploads, {} B peak reserved targets and instance buffers",
            self.max_draws, self.max_quads, self.upload_bytes, self.reserved_bytes,
        );
        if self.gpu.contains_key("MIR visibility") || self.visibility_upload_bytes != 0 {
            println!(
                "Visibility descriptors: {} B uploaded",
                self.visibility_upload_bytes
            );
        }
        println!(
            "Sprite texture table: peak {} world/reflection binding changes, {} bindless draws",
            self.max_texture_bindings, self.max_bindless_draws,
        );
    }
}
