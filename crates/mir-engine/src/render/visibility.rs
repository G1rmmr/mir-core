//! Ordered GPU compaction of the CPU renderer's existing atlas batches.

use super::{Quad, draw_list::DrawStyle};
use std::ops::Range;
use wgpu::{Buffer, BufferUsages as Usage, Device, Limits};

#[cfg(test)]
mod tests;

const LANES: u32 = 64;
pub(super) const STRIDE: u64 = size_of::<Quad>() as u64;
const _: () = assert!(STRIDE == 48 * size_of::<u32>() as u64);

/// Keep the ordinary device limits unless compute and indirect drawing are both available.
pub(super) fn request_limits(adapter: &wgpu::Adapter, limits: &mut Limits) -> bool {
    let flags = adapter.get_downlevel_capabilities().flags;
    let supported = adapter.limits();
    if !flags.contains(wgpu::DownlevelFlags::COMPUTE_SHADERS)
        || !flags.contains(wgpu::DownlevelFlags::INDIRECT_EXECUTION)
        || supported.max_storage_buffers_per_shader_stage < 4
        || supported.max_storage_buffer_binding_size < LANES * STRIDE as u32
        || supported.max_compute_workgroup_storage_size < LANES * 4
        || supported.max_compute_invocations_per_workgroup < LANES
        || supported.max_compute_workgroup_size_x < LANES
        || supported.max_compute_workgroups_per_dimension == 0
    {
        return false;
    }
    limits.max_storage_buffers_per_shader_stage =
        limits.max_storage_buffers_per_shader_stage.max(4);
    limits.max_storage_buffer_binding_size = limits
        .max_storage_buffer_binding_size
        .max(supported.max_storage_buffer_binding_size.min(128 << 20));
    limits.max_compute_workgroup_storage_size =
        limits.max_compute_workgroup_storage_size.max(LANES * 4);
    limits.max_compute_invocations_per_workgroup =
        limits.max_compute_invocations_per_workgroup.max(LANES);
    limits.max_compute_workgroup_size_x = limits.max_compute_workgroup_size_x.max(LANES);
    limits.max_compute_workgroup_size_y = limits.max_compute_workgroup_size_y.max(1);
    limits.max_compute_workgroup_size_z = limits.max_compute_workgroup_size_z.max(1);
    limits.max_compute_workgroups_per_dimension = supported.max_compute_workgroups_per_dimension;
    true
}

pub(super) struct Visibility {
    layout: wgpu::BindGroupLayout,
    pipelines: [wgpu::ComputePipeline; 3],
    buffers: Option<Buffers>,
    jobs: Vec<[u32; 4]>,
    ranges: Vec<Range<u32>>,
    current: bool,
}

struct Buffers {
    source: Buffer,
    jobs: Buffer,
    visible: Buffer,
    indirect: Buffer,
    group: wgpu::BindGroup,
}

pub(super) struct FrameInput<'a> {
    pub batches: &'a [(Range<u32>, DrawStyle)],
    pub quads: u32,
    pub occluder: Option<(u32, u32)>,
    pub inputs_changed: bool,
}

#[derive(Clone, Copy)]
pub(super) struct Dispatch {
    chunks: u32,
    batch_groups: u32,
    pub(super) uploaded_bytes: usize,
    pub(super) compute: bool,
}

impl Visibility {
    pub(super) fn without_buffers(&self) -> Self {
        Self {
            layout: self.layout.clone(),
            pipelines: self.pipelines.clone(),
            buffers: None,
            jobs: Vec::new(),
            ranges: Vec::new(),
            current: false,
        }
    }

    pub(super) fn new(device: &Device) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("MIR visibility layout"),
            entries: &[
                wgpu::BufferBindingType::Uniform,
                wgpu::BufferBindingType::Storage { read_only: true },
                wgpu::BufferBindingType::Storage { read_only: true },
                wgpu::BufferBindingType::Storage { read_only: false },
                wgpu::BufferBindingType::Storage { read_only: false },
            ]
            .map(|ty| wgpu::BindingType::Buffer {
                ty,
                has_dynamic_offset: false,
                min_binding_size: None,
            })
            .into_iter()
            .enumerate()
            .map(|(binding, ty)| wgpu::BindGroupLayoutEntry {
                binding: binding as u32,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty,
                count: None,
            })
            .collect::<arrayvec::ArrayVec<_, 5>>(),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("MIR visibility pipeline layout"),
            bind_group_layouts: &[&layout],
            push_constant_ranges: &[],
        });
        let shader = device.create_shader_module(wgpu::include_wgsl!("visibility.wgsl"));
        let pipelines = ["classify", "offsets", "scatter"].map(|entry| {
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(entry),
                layout: Some(&pipeline_layout),
                module: &shader,
                entry_point: Some(entry),
                compilation_options: Default::default(),
                cache: None,
            })
        });
        Self {
            layout,
            pipelines,
            buffers: None,
            jobs: Vec::new(),
            ranges: Vec::new(),
            current: false,
        }
    }

    /// Reserve against the loaded game's geometry and draw capacity rather than
    /// the first (possibly almost empty) particle frame.
    pub(super) fn reserve(&mut self, device: &Device, camera: &Buffer, source: &Buffer, draws: usize) {
        let limits = device.limits();
        let limit = u64::from(limits.max_storage_buffer_binding_size)
            .min(limits.max_buffer_size) & !15;
        let quads = source.size() / STRIDE;
        let batches = (draws as u64).min(quads);
        // Each batch can contribute a partial workgroup. Bound the number
        // of chunks even when each particle uses its own draw style.
        let chunks = quads.min(quads.div_ceil(u64::from(LANES)) + batches);
        let sizes = [16 * (2 + batches + chunks), source.size(),
            16 * batches + 4 * (chunks + quads)];
        if quads < u64::from(LANES) || sizes.iter().any(|&size| size > limit) {
            return;
        }
        self.ranges.reserve_exact((batches as usize).saturating_sub(self.ranges.len()));
        self.jobs.reserve_exact(((sizes[0] / 16) as usize).saturating_sub(self.jobs.len()));
        if !self.ensure_buffers(device, camera, source, sizes, limit) {
            self.current = false;
            // A newly allocated job buffer needs its initial upload.
            self.jobs.clear();
            self.ranges.clear();
        }
    }

    fn ensure_buffers(&mut self, device: &Device, camera: &Buffer, source: &Buffer,
        sizes: [u64; 3], limit: u64) -> bool {
        let reuse = self.buffers.as_ref().is_some_and(|buffers| {
            buffers.source == *source
                && sizes
                    .into_iter()
                    .zip([&buffers.jobs, &buffers.visible, &buffers.indirect])
                    .all(|(size, buffer)| size <= buffer.size())
        });
        if !reuse {
            let create = |label, bytes: u64, usage| {
                device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some(label),
                    size: bytes.next_power_of_two().min(limit),
                    usage: Usage::STORAGE | usage,
                    mapped_at_creation: false,
                })
            };
            let jobs = create("MIR visibility jobs", sizes[0], Usage::COPY_DST);
            let visible = create("MIR visible quads", sizes[1], Usage::VERTEX);
            let readback = if cfg!(any(test, feature = "render-profiling")) {
                Usage::COPY_SRC
            } else {
                Usage::empty()
            };
            let indirect = create(
                "MIR visibility counts and indirect arguments",
                sizes[2],
                Usage::INDIRECT | readback,
            );
            let entries =
                [camera, source, &jobs, &visible, &indirect].map(Buffer::as_entire_binding);
            let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("MIR visibility buffers"),
                layout: &self.layout,
                entries: &entries
                    .into_iter()
                    .enumerate()
                    .map(|(binding, resource)| wgpu::BindGroupEntry {
                        binding: binding as u32,
                        resource,
                    })
                    .collect::<arrayvec::ArrayVec<_, 5>>(),
            });
            self.buffers = Some(Buffers {
                source: source.clone(),
                jobs,
                visible,
                indirect,
                group,
            });
        }
        reuse
    }

    pub(super) fn prepare(
        &mut self,
        device: &Device,
        queue: &wgpu::Queue,
        camera: &Buffer,
        source: &Buffer,
        input: FrameInput<'_>,
    ) -> Option<Dispatch> {
        let FrameInput {
            batches,
            quads,
            occluder,
            inputs_changed,
        } = input;
        let current = std::mem::take(&mut self.current);
        if quads < LANES || batches.is_empty() {
            return None;
        }
        let limits = device.limits();
        let limit =
            u64::from(limits.max_storage_buffer_binding_size).min(limits.max_buffer_size) & !15;
        if source.size() > limit {
            return None;
        }
        let batch_count = u32::try_from(batches.len()).ok()?;
        let chunks = batches.iter().try_fold(0u32, |count, (range, _)| {
            count.checked_add((range.end - range.start).div_ceil(LANES))
        })?;
        let batch_groups = batch_count.div_ceil(LANES);
        if chunks > limits.max_compute_workgroups_per_dimension
            || batch_groups > limits.max_compute_workgroups_per_dimension
        {
            return None;
        }
        let sizes = [
            16 * (1 + u64::from(batch_count) + u64::from(chunks) + u64::from(occluder.is_some())),
            u64::from(quads) * STRIDE,
            16 * u64::from(batch_count) + 4 * (u64::from(chunks) + u64::from(quads)),
        ];
        if sizes.iter().any(|&bytes| bytes > limit) {
            return None;
        }
        let reuse = self.ensure_buffers(device, camera, source, sizes, limit);
        let header = [
            batch_count,
            quads,
            chunks,
            occluder.map_or(0, |(index, _)| index + 1),
        ];
        let changed = self.jobs.first() != Some(&header)
            || occluder.is_some_and(|(_, start)| self.jobs.last() != Some(&[start, 0, 0, 0]))
            || !self
                .ranges
                .iter()
                .eq(batches.iter().map(|(range, _)| range));
        if changed {
            self.ranges.clear();
            self.ranges
                .extend(batches.iter().map(|(range, _)| range.clone()));
            self.jobs.clear();
            self.jobs.push(header);
            let mut next = 0;
            for range in &self.ranges {
                let end = next + (range.end - range.start).div_ceil(LANES);
                self.jobs.push([next, end, 0, 0]);
                next = end;
            }
            for range in &self.ranges {
                for first in (range.start..range.end).step_by(LANES as usize) {
                    self.jobs.push([
                        first,
                        first.saturating_add(LANES).min(range.end),
                        range.start,
                        0,
                    ]);
                }
            }
            if let Some((_, start)) = occluder {
                self.jobs.push([start, 0, 0, 0]);
            }
        }
        let uploaded_bytes = if changed || !reuse {
            let bytes = bytemuck::cast_slice(&self.jobs);
            queue.write_buffer(&self.buffers.as_ref().unwrap().jobs, 0, bytes);
            bytes.len()
        } else {
            0
        };
        let compute = inputs_changed || changed || !reuse || !current;
        self.current = !compute;
        Some(Dispatch {
            chunks,
            batch_groups,
            uploaded_bytes,
            compute,
        })
    }

    #[cfg(all(feature = "zero-alloc", not(target_arch = "wasm32")))]
    pub(super) fn job_capacity_bytes(&self) -> u64 {
        self.buffers.as_ref().map_or(0, |b| b.jobs.size())
    }

    pub(super) fn invalidate(&mut self) {
        self.current = false;
    }

    pub(super) fn buffers(&self) -> (&Buffer, &Buffer) {
        let buffers = self.buffers.as_ref().expect("visibility prepared");
        (&buffers.visible, &buffers.indirect)
    }

    #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
    pub(super) fn reserved_bytes(&self) -> u64 {
        self.buffers
            .as_ref()
            .map_or(0, |b| b.jobs.size() + b.visible.size() + b.indirect.size())
    }

    pub(super) fn encode(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        dispatch: Dispatch,
        label: &'static str,
        timestamp_writes: Option<wgpu::ComputePassTimestampWrites<'_>>,
    ) {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some(label),
            timestamp_writes,
        });
        pass.set_bind_group(0, &self.buffers.as_ref().unwrap().group, &[]);
        for (pipeline, groups) in
            self.pipelines
                .iter()
                .zip([dispatch.chunks, dispatch.batch_groups, dispatch.chunks])
        {
            pass.set_pipeline(pipeline);
            pass.dispatch_workgroups(groups, 1, 1);
        }
        self.current = true;
    }
}

/// A single later plain alpha quad can provide a proven opaque cover.
/// The compute shader still has to prove rectangular coverage and depth.
pub(super) fn opaque_candidate(
    batches: &[(Range<u32>, DrawStyle)],
    quads: &[Quad],
) -> Option<(u32, u32)> {
    let blocker = batches.iter().rev().find_map(|(range, style)| {
        if *style != DrawStyle::default() {
            return None;
        }
        range.clone().rev().find(|&index| {
            let q = &quads[index as usize];
            q.color[3] == 1.0
                && q.color[..3].iter().all(|c| c.is_finite())
                && q.disc == 0.0
                && q.surface[0] == 0.0
                && q.receives_light == 0.0
        })
    })?;
    let z_limit = quads[blocker as usize]
        .corners
        .iter()
        .map(|p| p[2])
        .reduce(f32::min)?
        - 0.001;
    // A nearer intervening translucent draw could reject the opaque blocker.
    // Only consider the uninterrupted suffix whose vertices are all farther.
    let start = quads[..blocker as usize]
        .iter()
        .rposition(|q| !q.corners.iter().all(|p| p[2] < z_limit))
        .map_or(0, |index| index as u32 + 1);
    (start < blocker).then_some((blocker, start))
}

/// Trim identical prefix/suffix instances from a bounded staging chunk.
fn changed_range(before: &[Quad], after: &[Quad]) -> Option<Range<usize>> {
    let equal = |index: usize| {
        before
            .get(index)
            .is_some_and(|old| bytemuck::bytes_of(old) == bytemuck::bytes_of(&after[index]))
    };
    let first = (0..after.len()).find(|&index| !equal(index))?;
    let last = (first..after.len()).rfind(|&index| !equal(index)).unwrap();
    Some(first..last + 1)
}

pub(super) fn upload_changed(
    queue: &wgpu::Queue,
    buffer: &Buffer,
    before: &[Quad],
    after: &[Quad],
) -> usize {
    // At most one staging write per pool-sized chunk, even for sparse edits.
    const CHUNK: usize = super::UPLOAD_CHUNK / size_of::<Quad>();
    let mut uploaded = 0;
    for (index, next) in after.chunks(CHUNK).enumerate() {
        let offset = index * CHUNK;
        let previous = before.get(offset..).unwrap_or_default();
        if let Some(range) = changed_range(previous, next) {
            let start = offset + range.start;
            let bytes = bytemuck::cast_slice(&next[range]);
            queue.write_buffer(buffer, start as u64 * STRIDE, bytes);
            uploaded += bytes.len();
        }
    }
    uploaded
}
