//! Opt-in native renderer instrumentation.

mod diagnostics;
pub use diagnostics::*;

use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};

// GPU lighting graph nodes can encode several physical passes.
const MAX_PASSES: usize = 48;
const IN_FLIGHT: usize = 8;
const BYTES_PER_PASS: u64 = 16;
const CULL_OFFSET: u64 = MAX_PASSES as u64 * BYTES_PER_PASS;
const MAX_CULL_BATCHES: usize = 1024;
// A Metal query batch remains owned by the sampling submission until its
// completion callback fires, then by the resolve submission until mapping ends.
const WAITING_SAMPLES: u8 = 0;
const SAMPLES_READY: u8 = 1;
const WAITING_MAP: u8 = 2;
const READY: u8 = 3;
const FAILED: u8 = 4;

/// CPU timings and resource counters for the most recent render call, including all its views.
#[derive(Clone, Copy, Debug, Default)]
pub struct CpuRenderProfile {
    /// Sequence number of the frame being profiled.
    pub frame: u64,
    /// Time spent sorting the draw order.
    pub sort: Duration,
    /// Time spent generating tile, grid and entity geometry.
    pub geometry: Duration,
    /// Time spent preparing and uploading instance and camera data.
    pub upload: Duration,
    /// Time spent preparing and encoding GPU render commands.
    pub encode: Duration,
    /// Time spent finishing command buffers and submitting them to the queue.
    pub submit: Duration,
    /// Bytes sent to the renderer's instance buffers during this frame.
    pub instance_upload_bytes: usize,
    /// Bytes sent to the GPU visibility batch and chunk descriptors during this frame.
    pub visibility_upload_bytes: usize,
    /// Logical bytes reserved by the instance buffers and renderer-owned render targets.
    pub reserved_bytes: u64,
}

/// One GPU render pass in submission order.
/// A zero duration is below the timestamp resolution. An invalid interval has no duration.
#[derive(Clone, Copy, Debug)]
pub struct GpuPassTiming {
    /// Frame that recorded the pass.
    pub frame: u64,
    /// Camera that recorded the pass, when the view has a camera ID.
    pub camera: Option<uuid::Uuid>,
    /// Render pass label.
    pub name: &'static str,
    /// Duration in milliseconds, or no duration for an invalid timestamp pair.
    pub milliseconds: Option<f64>,
}

/// Cumulative counts since the profiled renderer was created.
#[derive(Clone, Copy, Debug, Default)]
pub struct GpuProfileStatus {
    /// Whether the device supports render pass timestamp queries.
    pub timestamps_supported: bool,
    /// Submissions skipped while every readback buffer was in use.
    pub submissions_dropped: u64,
    /// Timestamp buffers that could not be mapped.
    pub readbacks_failed: u64,
}

pub(super) struct Region {
    started: Instant,
    _span: Option<tracy_client::Span>,
}

impl Region {
    pub(super) fn elapsed(self) -> Duration {
        self.started.elapsed()
    }
}

pub(super) struct Profiler {
    client: Option<tracy_client::Client>,
    pub inspecting: bool,
    pub cpu: CpuRenderProfile,
    pub status: GpuProfileStatus,
    available: Vec<PassBatch>,
    pending: VecDeque<PassBatch>,
}

impl Profiler {
    pub(super) fn new(device: &wgpu::Device, backend: wgpu::Backend) -> Self {
        Self::with_mode(device, backend, false)
    }

    pub(super) fn inspect(device: &wgpu::Device, backend: wgpu::Backend) -> Self {
        Self::with_mode(device, backend, true)
    }

    fn with_mode(device: &wgpu::Device, backend: wgpu::Backend, inspecting: bool) -> Self {
        let timestamps_supported = device.features().contains(wgpu::Features::TIMESTAMP_QUERY);
        let available = if timestamps_supported || inspecting {
            (0..IN_FLIGHT)
                .map(|_| {
                    PassBatch::new(
                        device,
                        timestamps_supported,
                        inspecting,
                        backend == wgpu::Backend::Metal,
                    )
                })
                .collect()
        } else {
            Vec::new()
        };
        Self {
            client: (!inspecting).then(tracy_client::Client::start),
            inspecting,
            cpu: CpuRenderProfile::default(),
            status: GpuProfileStatus {
                timestamps_supported,
                ..GpuProfileStatus::default()
            },
            available,
            pending: VecDeque::with_capacity(IN_FLIGHT),
        }
    }

    pub(super) fn region(&self, location: &'static tracy_client::SpanLocation) -> Region {
        Region {
            started: Instant::now(),
            _span: self.client.clone().map(|client| client.span(location, 0)),
        }
    }

    pub(super) fn begin(&mut self, frame: u64, camera: Option<uuid::Uuid>) -> Option<PassBatch> {
        if !self.status.timestamps_supported && !self.inspecting {
            return None;
        }
        let Some(mut batch) = self.available.pop() else {
            self.status.submissions_dropped += 1;
            return None;
        };
        batch.frame = frame;
        batch.camera = camera;
        batch.view = None;
        batch.step.set(None);
        Some(batch)
    }

    pub(super) fn submitted(&mut self, batch: PassBatch, queue: &wgpu::Queue) {
        if batch.readback_bytes() == 0 {
            self.available.push(batch);
            return;
        }
        if batch.defer_resolve && batch.bytes() != 0 {
            // Metal can return stale counter samples if a resolve is encoded
            // before the sampling command buffer completes (wgpu #9414).
            // Register only *after* submitting the sampling commands. Never
            // encode/submit inside the callback: it can run inside device.poll.
            batch.result.store(WAITING_SAMPLES, Ordering::Relaxed);
            let result = Arc::clone(&batch.result);
            queue.on_submitted_work_done(move || {
                result.store(SAMPLES_READY, Ordering::Release);
            });
        } else {
            // Non-Metal timestamps and cull-only diagnostics were copied inline.
            batch.start_mapping();
        }
        self.pending.push_back(batch);
    }

    fn resolve_completed_samples(&self, device: &wgpu::Device, queue: &wgpu::Queue) {
        let mut encoder = None;
        // Coalesce ready batches into one extra submission. The callback
        // may advance other batches concurrently; only encode/map batches
        // selected here, not newly-ready batches observed after submission.
        let mut resolving = [false; IN_FLIGHT];
        for (index, batch) in self.pending.iter().enumerate() {
            if batch.result.load(Ordering::Acquire) == SAMPLES_READY {
                batch.resolve(encoder.get_or_insert_with(|| {
                    device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                        label: Some("MIR completed GPU timestamp resolve"),
                    })
                }));
                resolving[index] = true;
            }
        }
        if let Some(encoder) = encoder {
            queue.submit([encoder.finish()]);
            for (index, batch) in self.pending.iter().enumerate() {
                if resolving[index] {
                    batch.start_mapping();
                }
            }
        }
    }

    pub(super) fn poll(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        read: impl FnMut(GpuPassTiming),
    ) {
        self.poll_views(device, queue, read, |_| {});
    }

    pub(super) fn poll_views(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        mut read: impl FnMut(GpuPassTiming),
        mut complete: impl FnMut(ViewReadback),
    ) {
        if self.pending.is_empty() {
            return;
        }
        let _ = device.poll(wgpu::Maintain::Poll);
        self.resolve_completed_samples(device, queue);
        let period = queue.get_timestamp_period();
        while let Some(batch) = self.pending.front() {
            let state = batch.result.load(Ordering::Acquire);
            if state != READY && state != FAILED {
                break;
            }
            let mut batch = self.pending.pop_front().unwrap();
            let mut view = batch.view.map(|view| ViewReadback {
                frame: batch.frame,
                view,
                timings: Vec::new(),
                instances_after: None,
                failed: state != READY,
            });
            if state == READY {
                let bytes = batch
                    .readback
                    .slice(..batch.readback_bytes())
                    .get_mapped_range();
                let timestamps = &bytes[..batch.bytes() as usize];
                let mut total_ms = 0.;
                #[cfg(test)]
                let mut latest_end = 0;
                for (&(name, step), pair) in batch
                    .names
                    .get_mut()
                    .iter()
                    .zip(timestamps.chunks_exact(16))
                {
                    let start = u64::from_ne_bytes(pair[..8].try_into().unwrap());
                    let end = u64::from_ne_bytes(pair[8..].try_into().unwrap());
                    let milliseconds = pass_milliseconds(start, end, period);
                    #[cfg(test)]
                    if milliseconds.is_none() {
                        eprintln!(
                            "invalid GPU timestamp frame={} pass={name} start={start:#018x} end={end:#018x} period={period}",
                            batch.frame
                        );
                    }
                    #[cfg(test)]
                    if milliseconds.is_some() {
                        // Frame IDs alone only verify CPU metadata. Reject a
                        // valid-looking pair from the last use of this query set.
                        assert!(
                            start > batch.last_resolved_end,
                            "stale counter pair frame={} pass={name} start={start} previous_end={}",
                            batch.frame,
                            batch.last_resolved_end
                        );
                        latest_end = latest_end.max(end);
                    }
                    if let Some(view) = &mut view
                        && let Some(step) = step
                    {
                        view.timings.push((step, milliseconds));
                    }
                    total_ms += milliseconds.unwrap_or_default();
                    read(GpuPassTiming {
                        frame: batch.frame,
                        camera: batch.camera,
                        name,
                        milliseconds,
                    });
                }
                if let Some(view) = &mut view
                    && !batch.cull_rows.is_empty()
                {
                    let rows = bytes[CULL_OFFSET as usize..].chunks_exact(16);
                    view.instances_after = Some(
                        rows.zip(&batch.cull_rows)
                            .filter(|(_, world)| **world)
                            .map(|(row, _)| u32::from_ne_bytes(row[4..8].try_into().unwrap()))
                            .sum(),
                    );
                }
                #[cfg(test)]
                {
                    batch.last_resolved_end = batch.last_resolved_end.max(latest_end);
                }
                drop(bytes);
                batch.readback.unmap();
                if total_ms > 0.
                    && let Some(client) = &self.client
                {
                    client.plot(
                        tracy_client::plot_name!("MIR GPU passes per submission (ms)"),
                        total_ms,
                    );
                }
            } else {
                self.status.readbacks_failed += 1;
            }
            if let Some(view) = view {
                complete(view);
            }
            batch.names.get_mut().clear();
            batch.cull_rows.clear();
            self.available.push(batch);
        }
    }

    pub(super) fn end_frame(&self) {
        if let Some(client) = &self.client {
            client.secondary_frame_mark(tracy_client::frame_name!("MIR render"));
        }
    }
}

fn pass_milliseconds(start: u64, end: u64, period: f32) -> Option<f64> {
    // Short passes can begin and end on the same nonzero GPU clock tick.
    // An unwritten counter is zero; Metal can also return MTLCounterErrorValue.
    if start == 0
        || end == 0
        || start == u64::MAX
        || end == u64::MAX
        || !period.is_finite()
        || period <= 0.
    {
        return None;
    }
    end.checked_sub(start)
        .map(|ticks| ticks as f64 * f64::from(period) / 1_000_000.)
}

#[cfg(test)]
#[test]
fn distinguishes_clock_resolution_from_missing_or_reversed_timestamps() {
    assert_eq!(pass_milliseconds(8, 8, 1.), Some(0.));
    assert_eq!(pass_milliseconds(0, 0, 1.), None);
    assert_eq!(pass_milliseconds(0, 8, 1.), None);
    assert_eq!(pass_milliseconds(8, 0, 1.), None);
    assert_eq!(pass_milliseconds(8, u64::MAX, 1.), None);
    assert_eq!(pass_milliseconds(u64::MAX, 8, 1.), None);
    assert_eq!(pass_milliseconds(u64::MAX, u64::MAX, 1.), None);
    assert_eq!(pass_milliseconds(8, 7, 1.), None);
    assert_eq!(pass_milliseconds(8, 9, f32::NAN), None);
}

#[cfg(all(test, feature = "post-fx"))]
mod tests {
    use super::*;
    use crate::{
        Entity, Project,
        camera::{CameraEffects, View},
        render::Renderer,
    };

    #[test]
    #[ignore = "requires a native GPU adapter"]
    fn pass_timestamps_preserve_pixels_and_recycle_readbacks() {
        let mut scene = Project::new("Render profile".into(), "empty")
            .unwrap()
            .scene;
        scene.graphics.bloom = true;
        scene.graphics.aa = true;
        scene
            .entities
            .push(Entity::sprite("Patch", [0.; 3], [1.; 3], [1., 0.5, 0., 1.]));
        let view = View {
            grid: false,
            effects: CameraEffects {
                blur_radius: 4,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut baseline = pollster::block_on(Renderer::offscreen(64, 48)).unwrap();
        let mut profiled =
            pollster::block_on(Renderer::offscreen_with_pass_profiling(64, 48)).unwrap();

        baseline.render(&scene, &view, None).unwrap();
        for _ in 0..=IN_FLIGHT {
            profiled.render(&scene, &view, None).unwrap();
        }
        assert_eq!(profiled.pixels().unwrap(), baseline.pixels().unwrap());
        let mut samples = Vec::new();
        let status = profiled
            .flush_render_profile(|sample| samples.push(sample))
            .unwrap();
        assert_eq!(status.readbacks_failed, 0);
        assert!(profiled.cpu_render_profile().unwrap().reserved_bytes > 0);
        if !status.timestamps_supported {
            assert!(samples.is_empty());
            return;
        }
        assert_eq!(status.submissions_dropped, 1);
        let sequence = [
            "MIR viewport",
            "Downsample visible emitters",
            "Horizontal blur",
            "Vertical blur",
            "Add bloom",
            "FXAA",
            "Camera world blur X",
            "Camera world blur Y and color",
        ];
        assert_eq!(samples.len(), IN_FLIGHT * sequence.len());
        for (index, passes) in samples.chunks_exact(sequence.len()).enumerate() {
            assert!(passes.iter().zip(sequence).all(|(pass, name)| {
                pass.frame == index as u64 + 1 && pass.name == name && pass.milliseconds.is_some()
            }));
        }

        samples.clear();
        profiled.render(&scene, &view, None).unwrap();
        profiled.flush_render_profile(|sample| samples.push(sample));
        assert_eq!(samples.len(), sequence.len());
        assert!(
            samples
                .iter()
                .all(|pass| pass.frame == IN_FLIGHT as u64 + 2 && pass.milliseconds.is_some())
        );
    }
}

pub(super) struct PassBatch {
    queries: Option<(wgpu::QuerySet, wgpu::Buffer)>,
    readback: wgpu::Buffer,
    names: RefCell<Vec<(&'static str, Option<usize>)>>,
    pub view: Option<usize>,
    pub step: Cell<Option<usize>>,
    cull_rows: Vec<bool>,
    result: Arc<AtomicU8>,
    defer_resolve: bool,
    #[cfg(test)]
    last_resolved_end: u64,
    frame: u64,
    camera: Option<uuid::Uuid>,
}

impl PassBatch {
    fn new(device: &wgpu::Device, timestamps: bool, inspecting: bool, defer_resolve: bool) -> Self {
        let buffer = |label, usage, size| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage,
                mapped_at_creation: false,
            })
        };
        Self {
            queries: timestamps.then(|| {
                (
                    device.create_query_set(&wgpu::QuerySetDescriptor {
                        label: Some("MIR pass timestamp queries"),
                        ty: wgpu::QueryType::Timestamp,
                        count: 2 * MAX_PASSES as u32,
                    }),
                    buffer(
                        "MIR resolved pass timestamps",
                        wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
                        CULL_OFFSET,
                    ),
                )
            }),
            readback: buffer(
                "MIR asynchronous timestamp readback",
                wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                CULL_OFFSET
                    + if inspecting {
                        MAX_CULL_BATCHES as u64 * 16
                    } else {
                        0
                    },
            ),
            names: RefCell::new(Vec::with_capacity(MAX_PASSES)),
            view: None,
            step: Cell::new(None),
            cull_rows: Vec::new(),
            result: Arc::new(AtomicU8::new(WAITING_MAP)),
            defer_resolve,
            #[cfg(test)]
            last_resolved_end: 0,
            frame: 0,
            camera: None,
        }
    }

    pub(super) fn writes(&self, name: &'static str) -> Option<wgpu::RenderPassTimestampWrites<'_>> {
        let (queries, _) = self.queries.as_ref()?;
        let mut names = self.names.borrow_mut();
        if names.len() == MAX_PASSES {
            return None;
        }
        let index = 2 * names.len() as u32;
        names.push((name, self.step.get()));
        Some(wgpu::RenderPassTimestampWrites {
            query_set: queries,
            beginning_of_pass_write_index: Some(index),
            end_of_pass_write_index: Some(index + 1),
        })
    }

    fn bytes(&self) -> u64 {
        self.names.borrow().len() as u64 * BYTES_PER_PASS
    }

    pub(super) fn readback_bytes(&self) -> u64 {
        if self.cull_rows.is_empty() {
            self.bytes()
        } else {
            CULL_OFFSET + self.cull_rows.len() as u64 * 16
        }
    }

    pub(super) fn capture_cull(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        args: &wgpu::Buffer,
        rows: impl ExactSizeIterator<Item = bool>,
    ) {
        let bytes = rows.len() as u64 * 16;
        if bytes == 0 || rows.len() > MAX_CULL_BATCHES || CULL_OFFSET + bytes > self.readback.size()
        {
            return;
        }
        self.cull_rows.extend(rows);
        encoder.copy_buffer_to_buffer(args, 0, &self.readback, CULL_OFFSET, bytes);
    }

    fn start_mapping(&self) {
        self.result.store(WAITING_MAP, Ordering::Relaxed);
        let result = Arc::clone(&self.result);
        self.readback.slice(..self.readback_bytes()).map_async(
            wgpu::MapMode::Read,
            move |mapped| {
                result.store(
                    if mapped.is_ok() { READY } else { FAILED },
                    Ordering::Release,
                );
            },
        );
    }

    pub(super) fn resolve_inline(&self, encoder: &mut wgpu::CommandEncoder) {
        if !self.defer_resolve {
            self.resolve(encoder);
        }
    }

    fn resolve(&self, encoder: &mut wgpu::CommandEncoder) {
        let bytes = self.bytes();
        if bytes != 0
            && let Some((queries, resolved)) = &self.queries
        {
            encoder.resolve_query_set(queries, 0..(bytes / 8) as u32, resolved, 0);
            encoder.copy_buffer_to_buffer(resolved, 0, &self.readback, 0, bytes);
        }
    }
}
