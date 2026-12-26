//! Optional screen-space JFA blocker distance field.
//!
//! The existing shadow/transport wall collector supplies convex polygons
//! (including alpha-derived sprite outlines and merged ground tiles). Changed
//! projected geometry rasterizes into a mask, seeds occupied texel centers, then
//! runs a ping-pong jump flood with one extra unit jump. Consumers must fall
//! back to owner-aware/world-space shadows outside this field or when a wall
//! cannot be represented. The field is unsigned, in field-texel units.
use crate::effects::Wall;
use glam::{Mat4, Vec2, Vec4};
use wgpu::{self as gpu, util::DeviceExt};

const EDGE: u32 = 1024;
const LANES: u32 = 8;
const VERTICES: usize = 131_070; // bounded upload, strictly below 1 MiB.
// Two exact 10-bit seed coordinates are packed in one unsigned 32-bit
// channel. The all-ones value is reserved as the invalid sentinel.
const SEED_FORMAT: gpu::TextureFormat = gpu::TextureFormat::R32Uint;
const FIELD_FORMAT: gpu::TextureFormat = gpu::TextureFormat::R32Float;
const MASK_FORMAT: gpu::TextureFormat = gpu::TextureFormat::R8Unorm;

/// Request only the limits necessary for the optional GPU route. No adapter
/// features or compatibility assumptions are made on unsupported backends.
pub(super) fn request_limits(adapter: &gpu::Adapter, limits: &mut gpu::Limits) -> bool {
    use gpu::TextureUsages as T;
    let supported = adapter.limits();
    let flags = adapter.get_downlevel_capabilities().flags;
    let formats = [
        (MASK_FORMAT, T::TEXTURE_BINDING | T::RENDER_ATTACHMENT),
        (SEED_FORMAT, T::TEXTURE_BINDING | T::STORAGE_BINDING),
        (
            FIELD_FORMAT,
            T::TEXTURE_BINDING | T::STORAGE_BINDING | T::COPY_SRC,
        ),
    ];
    if !flags.contains(gpu::DownlevelFlags::COMPUTE_SHADERS)
        || supported.max_texture_dimension_2d < EDGE
        || supported.max_storage_textures_per_shader_stage == 0
        || supported.max_sampled_textures_per_shader_stage == 0
        || supported.max_uniform_buffers_per_shader_stage == 0
        || supported.max_compute_invocations_per_workgroup < LANES * LANES
        || supported.max_compute_workgroup_size_x < LANES
        || supported.max_compute_workgroup_size_y < LANES
        || supported.max_compute_workgroup_size_z == 0
        || supported.max_compute_workgroups_per_dimension < EDGE.div_ceil(LANES)
        || supported.max_buffer_size < (VERTICES * 8) as u64
        || formats.iter().any(|&(format, uses)| {
            !adapter
                .get_texture_format_features(format)
                .allowed_usages
                .contains(uses)
        })
    {
        return false;
    }
    limits.max_storage_textures_per_shader_stage =
        limits.max_storage_textures_per_shader_stage.max(1);
    limits.max_compute_invocations_per_workgroup = limits
        .max_compute_invocations_per_workgroup
        .max(LANES * LANES);
    limits.max_compute_workgroup_size_x = limits.max_compute_workgroup_size_x.max(LANES);
    limits.max_compute_workgroup_size_y = limits.max_compute_workgroup_size_y.max(LANES);
    limits.max_compute_workgroup_size_z = limits.max_compute_workgroup_size_z.max(1);
    limits.max_compute_workgroups_per_dimension = limits
        .max_compute_workgroups_per_dimension
        .max(EDGE.div_ceil(LANES));
    limits.max_buffer_size = limits.max_buffer_size.max((VERTICES * 8) as u64);
    true
}

fn dimensions(width: u32, height: u32) -> [u32; 2] {
    let extent = width.max(height).max(EDGE);
    [width, height].map(|n| ((u64::from(n) * u64::from(EDGE)) / u64::from(extent)).max(1) as u32)
}

fn jump_schedule(size: [u32; 2]) -> arrayvec::ArrayVec<i32, 12> {
    let mut step = size[0].max(size[1]).next_power_of_two() / 2;
    let mut jumps = arrayvec::ArrayVec::new();
    while step != 0 {
        jumps.push(step as i32);
        step /= 2;
    }
    // JFA+1 suppresses common one-pixel errors on Voronoi boundaries.
    if !jumps.is_empty() {
        jumps.push(1);
    }
    jumps
}

fn gather(vertices: &mut Vec<[f32; 2]>, walls: &[Wall], projection: Mat4) -> bool {
    vertices.clear();
    for wall in walls {
        // Geometry outside one common clip plane cannot contribute to this
        // screen-space mask. Retain crossing polygons; world-space Polar
        // still receives every blocker, including those outside the camera.
        let start = vertices.len();
        let sides = |p: [f32;2]| -> u8 {
            u8::from(p[0] < -1.) | (u8::from(p[0] > 1.) << 1)
                | (u8::from(p[1] < -1.) << 2) | (u8::from(p[1] > 1.) << 3)
        };
        let required = wall.outline.len().saturating_sub(2).saturating_mul(3);
        if required > VERTICES.saturating_sub(vertices.len()) {
            return false;
        }
        let project = |p: Vec2| -> Option<[f32; 2]> {
            let clip: Vec4 = projection * p.extend(0.0).extend(1.0);
            if !clip.is_finite() || clip.w <= 0.0 {
                return None;
            }
            let p = clip.truncate().truncate() / clip.w;
            p.is_finite().then(|| p.to_array())
        };
        let Some(&first) = wall.outline.first() else {
            continue;
        };
        let Some(first) = project(first) else {
            return false;
        };
        if wall.outline.len() >= 3 {
            let Some(mut previous) = project(wall.outline[1]) else {
                return false;
            };
            let mut outside = sides(first) & sides(previous);
            for &point in &wall.outline[2..] {
                let Some(next) = project(point) else {
                    return false;
                };
                outside &= sides(next);
                vertices.extend([first, previous, next]);
                previous = next;
            }
            if outside != 0 { vertices.truncate(start); }
        }
    }
    true
}

fn view_resource(binding: u32, view: &gpu::TextureView) -> gpu::BindGroupEntry<'_> {
    gpu::BindGroupEntry {
        binding,
        resource: gpu::BindingResource::TextureView(view),
    }
}

struct DebugView {
    pipeline: gpu::RenderPipeline,
    group: gpu::BindGroup,
}

pub(super) struct DistanceField {
    size: [u32; 2],
    mask: gpu::TextureView,
    // Retaining the texture permits deterministic diagnostic readback.
    distance: gpu::Texture,
    distance_view: gpu::TextureView,
    raster: gpu::RenderPipeline,
    debug: Option<DebugView>,
    first: gpu::ComputePipeline,
    first_group: Option<gpu::BindGroup>,
    flood: gpu::ComputePipeline,
    jump_groups: arrayvec::ArrayVec<gpu::BindGroup, 12>,
    finalize: gpu::ComputePipeline,
    final_group: Option<gpu::BindGroup>,
    singleton: gpu::ComputePipeline,
    singleton_group: gpu::BindGroup,
    empty: gpu::ComputePipeline,
    empty_group: gpu::BindGroup,
    buffer: gpu::Buffer,
    vertices: Vec<[f32; 2]>,
    uploaded_vertices: Vec<[f32; 2]>,
    vertex_count: u32,
    valid: bool,
}

impl DistanceField {
    /// Create outside the frame loop, after successful compute capability selection.
    pub(super) fn new(device: &gpu::Device, width: u32, height: u32) -> Self {
        use gpu::TextureUsages as T;
        let size = dimensions(width, height);
        let texture = |label, format, usage| {
            device.create_texture(&gpu::TextureDescriptor {
                label: Some(label),
                size: gpu::Extent3d {
                    width: size[0],
                    height: size[1],
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: gpu::TextureDimension::D2,
                format,
                usage,
                view_formats: &[],
            })
        };
        let mask = texture(
            "MIR blocker mask",
            MASK_FORMAT,
            T::TEXTURE_BINDING | T::RENDER_ATTACHMENT,
        )
        .create_view(&Default::default());
        let seeds = ["MIR JFA seeds A", "MIR JFA seeds B"].map(|label| {
            texture(label, SEED_FORMAT, T::TEXTURE_BINDING | T::STORAGE_BINDING)
                .create_view(&Default::default())
        });
        let distance = texture(
            "MIR blocker distances",
            FIELD_FORMAT,
            T::TEXTURE_BINDING | T::STORAGE_BINDING | T::COPY_SRC,
        );
        let distance_view = distance.create_view(&Default::default());
        let shader = device.create_shader_module(gpu::include_wgsl!("distance_field.wgsl"));
        let raster = device.create_render_pipeline(&gpu::RenderPipelineDescriptor {
            label: Some("MIR blocker mask raster"),
            layout: None,
            vertex: gpu::VertexState {
                module: &shader,
                entry_point: Some("mask_vertex"),
                buffers: &[gpu::VertexBufferLayout {
                    array_stride: 8,
                    step_mode: gpu::VertexStepMode::Vertex,
                    attributes: &[gpu::VertexAttribute {
                        format: gpu::VertexFormat::Float32x2,
                        offset: 0,
                        shader_location: 0,
                    }],
                }],
                compilation_options: Default::default(),
            },
            fragment: Some(gpu::FragmentState {
                module: &shader,
                entry_point: Some("mask_fragment"),
                targets: &[Some(MASK_FORMAT.into())],
                compilation_options: Default::default(),
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview: None,
            cache: None,
        });
        let compute = |entry| {
            device.create_compute_pipeline(&gpu::ComputePipelineDescriptor {
                label: Some(entry),
                layout: None,
                module: &shader,
                entry_point: Some(entry),
                compilation_options: Default::default(),
                cache: None,
            })
        };
        let [first, flood, finalize, singleton, empty] = [
            "first_flood",
            "flood",
            "final_flood",
            "singleton",
            "empty_field",
        ]
        .map(compute);
        let bind = |pipeline: &gpu::ComputePipeline, entries: &[gpu::BindGroupEntry<'_>]| {
            device.create_bind_group(&gpu::BindGroupDescriptor {
                label: Some("MIR JFA stage"),
                layout: &pipeline.get_bind_group_layout(0),
                entries,
            })
        };
        let jumps = jump_schedule(size);
        let step_buffer = |jump: i32| {
            // Each dispatch owns an immutable step buffer; writes to one reused
            // uniform before submission would make all dispatches see one step.
            device.create_buffer_init(&gpu::util::BufferInitDescriptor {
                label: Some("MIR JFA jump"),
                contents: bytemuck::cast_slice(&[jump, 0, 0, 0]),
                usage: gpu::BufferUsages::UNIFORM,
            })
        };
        let first_group = jumps.first().map(|&jump| {
            let uniform = step_buffer(jump);
            bind(
                &first,
                &[
                    view_resource(0, &mask),
                    view_resource(2, &seeds[0]),
                    gpu::BindGroupEntry {
                        binding: 3,
                        resource: uniform.as_entire_binding(),
                    },
                ],
            )
        });
        let jump_groups = jumps
            .iter()
            .enumerate()
            .skip(1)
            .take(jumps.len().saturating_sub(2))
            .map(|(index, &jump)| {
                let uniform = step_buffer(jump);
                bind(
                    &flood,
                    &[
                        view_resource(1, &seeds[(index - 1) % 2]),
                        view_resource(2, &seeds[index % 2]),
                        gpu::BindGroupEntry {
                            binding: 3,
                            resource: uniform.as_entire_binding(),
                        },
                    ],
                )
            })
            .collect();
        let final_group = jumps.last().map(|&jump| {
            let uniform = step_buffer(jump);
            bind(
                &finalize,
                &[
                    view_resource(1, &seeds[(jumps.len() - 2) % 2]),
                    gpu::BindGroupEntry {
                        binding: 3,
                        resource: uniform.as_entire_binding(),
                    },
                    view_resource(4, &distance_view),
                ],
            )
        });
        let singleton_group = bind(
            &singleton,
            &[view_resource(0, &mask), view_resource(4, &distance_view)],
        );
        let empty_group = bind(&empty, &[view_resource(4, &distance_view)]);
        let buffer = device.create_buffer(&gpu::BufferDescriptor {
            label: Some("MIR mask polygon vertices"),
            size: (VERTICES * 8) as u64,
            usage: gpu::BufferUsages::VERTEX | gpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            size,
            mask,
            distance,
            distance_view,
            raster,
            debug: None,
            first,
            first_group,
            flood,
            jump_groups,
            finalize,
            final_group,
            singleton,
            singleton_group,
            empty,
            empty_group,
            buffer,
            vertices: Vec::with_capacity(VERTICES),
            uploaded_vertices: Vec::with_capacity(VERTICES),
            vertex_count: 0,
            valid: false,
        }
    }

    /// Returns false on capacity/invalid projection, without publishing a
    /// partial mask; the caller must retain its ordinary shadow route.
    pub(super) fn prepare(&mut self, queue: &gpu::Queue, walls: &[Wall], projection: Mat4) -> bool {
        self.vertex_count = 0;
        if !gather(&mut self.vertices, walls, projection) {
            return false;
        }
        self.vertex_count = self.vertices.len() as u32;
        // The uploaded vertices are also the exact key for the cached field.
        // Even an empty key must replace the previous geometry.
        if self.vertices != self.uploaded_vertices {
            self.valid = false;
            if !self.vertices.is_empty() {
                queue.write_buffer(&self.buffer, 0, bytemuck::cast_slice(&self.vertices));
            }
            std::mem::swap(&mut self.vertices, &mut self.uploaded_vertices);
        }
        true
    }

    /// Whether the prepared field requires GPU work before use.
    pub(super) fn needs_update(&self) -> bool {
        !self.valid
    }

    /// Publish only after the command buffer that built this field is submitted.
    /// Queue ordering then guarantees later views see the correct field.
    pub(super) fn mark_submitted(&mut self) {
        self.valid = true;
    }

    /// Record mask, seed, jump-flood and final distance passes in dependency
    /// order. Each dispatch has its own resource usage scope (no read/write alias).
    #[cfg(all(test, not(target_arch = "wasm32")))]
    fn encode(&self, encoder: &mut gpu::CommandEncoder) {
        self.encode_with_timestamps(encoder, None);
    }

    /// Record one timestamp pair spanning rasterization and all compute stages.
    pub(super) fn encode_with_timestamps(
        &self,
        encoder: &mut gpu::CommandEncoder,
        timestamps: Option<gpu::RenderPassTimestampWrites<'_>>,
    ) {
        {
            let mut pass = encoder.begin_render_pass(&gpu::RenderPassDescriptor {
                label: Some("MIR blocker mask"),
                timestamp_writes: timestamps.as_ref().map(|w| gpu::RenderPassTimestampWrites {
                    query_set: w.query_set,
                    beginning_of_pass_write_index: w.beginning_of_pass_write_index,
                    end_of_pass_write_index: None,
                }),
                color_attachments: &[Some(gpu::RenderPassColorAttachment {
                    view: &self.mask,
                    resolve_target: None,
                    ops: gpu::Operations {
                        load: gpu::LoadOp::Clear(gpu::Color::BLACK),
                        store: gpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            if self.vertex_count != 0 {
                pass.set_pipeline(&self.raster);
                pass.set_vertex_buffer(0, self.buffer.slice(..));
                pass.draw(0..self.vertex_count, 0..1);
            }
        }
        // Compute usage scopes are per *dispatch*, not per pass. wgpu orders
        // the storage-write -> sampled-read transitions between dispatches;
        // ping-pong still guarantees distinct source and destination textures
        // for each jump. Keep the sequence in one native pass to avoid repeated
        // encoder/usage-scope creation, and bind the flood pipeline only once.
        let mut pass = encoder.begin_compute_pass(&gpu::ComputePassDescriptor {
            label: Some("MIR JFA seed, flood and finalize"),
            timestamp_writes: timestamps
                .as_ref()
                .map(|w| gpu::ComputePassTimestampWrites {
                    query_set: w.query_set,
                    beginning_of_pass_write_index: None,
                    end_of_pass_write_index: w.end_of_pass_write_index,
                }),
        });
        let [x, y] = self.size.map(|n| n.div_ceil(LANES));
        let dispatch = |pass: &mut gpu::ComputePass<'_>, group: &gpu::BindGroup| {
            pass.set_bind_group(0, group, &[]);
            pass.dispatch_workgroups(x, y, 1);
        };
        if self.vertex_count == 0 {
            pass.set_pipeline(&self.empty);
            dispatch(&mut pass, &self.empty_group);
        } else if let (Some(first), Some(last)) = (&self.first_group, &self.final_group) {
            pass.set_pipeline(&self.first);
            dispatch(&mut pass, first);
            if !self.jump_groups.is_empty() {
                pass.set_pipeline(&self.flood);
                for group in &self.jump_groups {
                    dispatch(&mut pass, group);
                }
            }
            pass.set_pipeline(&self.finalize);
            dispatch(&mut pass, last);
        } else {
            pass.set_pipeline(&self.singleton);
            dispatch(&mut pass, &self.singleton_group);
        }
    }

    /// Prepare a full-screen debug pipeline once, outside the frame loop.
    pub(super) fn prepare_debug(&mut self, device: &gpu::Device, format: gpu::TextureFormat) {
        let layout = device.create_bind_group_layout(&gpu::BindGroupLayoutDescriptor {
            label: Some("MIR distance debug field"),
            entries: &[gpu::BindGroupLayoutEntry {
                binding: 5,
                visibility: gpu::ShaderStages::FRAGMENT,
                ty: gpu::BindingType::Texture {
                    sample_type: gpu::TextureSampleType::Float { filterable: false },
                    view_dimension: gpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            }],
        });
        let group = device.create_bind_group(&gpu::BindGroupDescriptor {
            label: Some("MIR distance debug field"),
            layout: &layout,
            entries: &[view_resource(5, &self.distance_view)],
        });
        let pipeline_layout = device.create_pipeline_layout(&gpu::PipelineLayoutDescriptor {
            label: Some("MIR distance debug pipeline"),
            bind_group_layouts: &[&layout],
            push_constant_ranges: &[],
        });
        let shader = device.create_shader_module(gpu::include_wgsl!("distance_field.wgsl"));
        let pipeline = device.create_render_pipeline(&gpu::RenderPipelineDescriptor {
            label: Some("MIR distance debug pipeline"),
            layout: Some(&pipeline_layout),
            vertex: gpu::VertexState {
                module: &shader,
                entry_point: Some("debug_vertex"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(gpu::FragmentState {
                module: &shader,
                entry_point: Some("debug_fragment"),
                targets: &[Some(format.into())],
                compilation_options: Default::default(),
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview: None,
            cache: None,
        });
        self.debug = Some(DebugView { pipeline, group });
    }

    /// Visualize the whole completed field including empty background pixels.
    pub(super) fn encode_debug(
        &self,
        encoder: &mut gpu::CommandEncoder,
        target: &gpu::TextureView,
    ) -> bool {
        let Some(debug) = &self.debug else {
            return false;
        };
        let mut pass = encoder.begin_render_pass(&gpu::RenderPassDescriptor {
            label: Some("MIR distance field debug"),
            color_attachments: &[Some(gpu::RenderPassColorAttachment {
                view: target,
                resolve_target: None,
                ops: gpu::Operations {
                    load: gpu::LoadOp::Clear(gpu::Color::BLACK),
                    store: gpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        pass.set_pipeline(&debug.pipeline);
        pass.set_bind_group(0, &debug.group, &[]);
        pass.draw(0..3, 0..1);
        true
    }

    pub(super) fn view(&self) -> &gpu::TextureView {
        &self.distance_view
    }

    pub(super) fn upload_capacity_bytes(&self) -> u64 {
        self.buffer.size()
    }

    pub(super) fn reserved_bytes(&self) -> u64 {
        let pixels = u64::from(self.distance.width()) * u64::from(self.distance.height());
        // R8 mask + two R32Uint seed maps + R32Float output.
        pixels * 13 + self.buffer.size() + jump_schedule(self.size).len() as u64 * 16
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distance_field_kernel_validates() {
        let source = include_str!("distance_field.wgsl");
        let module = naga::front::wgsl::parse_str(source)
            .unwrap_or_else(|error| panic!("{}", error.emit_to_string(source)));
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        )
        .validate(&module)
        .unwrap_or_else(|error| panic!("{}", error.emit_to_string(source)));
    }

    #[test]
    fn non_power_of_two_and_aspect_preserving_bounds() {
        assert_eq!(dimensions(1920, 1080), [1024, 576]);
        assert_eq!(dimensions(17, 13), [17, 13]);
        assert_eq!(dimensions(0, 0), [1, 1]);
        assert_eq!(&jump_schedule([17, 13])[..], &[16, 8, 4, 2, 1, 1]);
        assert!(jump_schedule([1, 1]).is_empty());
        assert_eq!(jump_schedule([1024, 1024]).len(), 11);
        // Every seed fits into two 10-bit fields, apart from the invalid sentinel.
        assert!(EDGE <= 1024);
        assert_ne!(((EDGE - 1) << 10) | (EDGE - 1), u32::MAX);
        // Browser adapters report guaranteed WebGPU format capabilities.
        // The seed image must not require optional native-only features.
        let guaranteed = SEED_FORMAT.guaranteed_format_features(gpu::Features::empty());
        assert!(
            guaranteed.allowed_usages.contains(
                gpu::TextureUsages::TEXTURE_BINDING | gpu::TextureUsages::STORAGE_BINDING
            )
        );
        assert!(
            guaranteed
                .flags
                .contains(gpu::TextureFormatFeatureFlags::STORAGE_WRITE_ONLY)
        );
    }

    #[test]
    fn packed_seed_preserves_every_coordinate_and_tie_order() {
        let mut before = None;
        for y in 0..EDGE {
            for x in 0..EDGE {
                let packed = (y << 10) | x;
                assert_eq!([packed & 1023, packed >> 10], [x, y]);
                assert_ne!(packed, u32::MAX);
                if let Some(before) = before {
                    assert!(packed > before);
                }
                before = Some(packed);
            }
        }
        let far = i64::from(EDGE - 1);
        assert!(2 * far * far < i64::from(i32::MAX));
    }

    #[test]
    fn bounded_polygons_follow_motion_and_camera() {
        let mut vertices = Vec::with_capacity(VERTICES);
        let walls = [Wall {
            owner: 1,
            outline: vec![
                Vec2::new(-0.01, -0.8),
                Vec2::new(0.01, -0.8),
                Vec2::new(0.01, 0.8),
                Vec2::new(-0.01, 0.8),
            ],
            ..Default::default()
        }];
        assert!(gather(&mut vertices, &walls, Mat4::IDENTITY));
        assert_eq!(vertices.len(), 6);
        let first = vertices[0];
        assert!(gather(
            &mut vertices,
            &walls,
            Mat4::from_translation(glam::Vec3::X)
        ));
        assert!((vertices[0][0] - (first[0] + 1.0)).abs() < 0.0001);
        assert_eq!(vertices.capacity(), VERTICES);
        assert!(gather(&mut vertices, &walls, Mat4::from_translation(glam::Vec3::X * 3.)));
        assert!(vertices.is_empty(), "fully off-camera polygon must not enter the screen mask");
        assert!(!gather(&mut vertices, &walls, Mat4::ZERO));
        let too_many = [Wall {
            outline: vec![Vec2::ZERO; VERTICES],
            ..Default::default()
        }];
        assert!(!gather(&mut vertices, &too_many, Mat4::IDENTITY));
        assert_eq!(vertices.capacity(), VERTICES);
    }
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    #[ignore = "requires a native compute-capable GPU"]
    fn gpu_distance_field_thin_wall_motion_and_screen_edge() {
        let instance = gpu::Instance::new(&gpu::InstanceDescriptor {
            backends: gpu::Backends::all().with_env(),
            ..Default::default()
        });
        let adapter =
            pollster::block_on(instance.request_adapter(&gpu::RequestAdapterOptions::default()))
                .expect("compute-capable adapter");
        let mut limits = gpu::Limits::downlevel_webgl2_defaults();
        assert!(
            request_limits(&adapter, &mut limits),
            "unsupported compute adapter"
        );
        let (device, queue) = pollster::block_on(adapter.request_device(
            &gpu::DeviceDescriptor {
                label: Some("JFA regression"),
                required_features: gpu::Features::empty(),
                required_limits: limits.using_resolution(adapter.limits()),
                memory_hints: Default::default(),
            },
            None,
        ))
        .unwrap();
        let mut field = DistanceField::new(&device, 64, 32);
        let readback = device.create_buffer(&gpu::BufferDescriptor {
            label: Some("JFA distance readback"),
            size: 64 * 32 * 4,
            usage: gpu::BufferUsages::COPY_DST | gpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        // Repeat unchanged geometry and then remove/reintroduce it to test that
        // skipping an identical upload does not leave obsolete raster data.
        for (column, expected_dirty) in [
            (Some(31u32), true),
            (Some(31), false),
            (Some(48), true),
            (Some(63), true),
            (None, true),
            (None, false),
            (Some(63), true),
        ] {
            let wall = column.map(|x| {
                // One field texel wide, touching both screen boundaries.
                let a = x as f32 / 32.0 - 1.0;
                let b = (x + 1) as f32 / 32.0 - 1.0;
                Wall {
                    owner: 1,
                    outline: vec![
                        Vec2::new(a, -1.0),
                        Vec2::new(b, -1.0),
                        Vec2::new(b, 1.0),
                        Vec2::new(a, 1.0),
                    ],
                    ..Default::default()
                }
            });
            assert!(field.prepare(&queue, wall.as_slice(), Mat4::IDENTITY));
            let mut encoder = device.create_command_encoder(&Default::default());
            let dirty = field.needs_update();
            assert_eq!(dirty, expected_dirty);
            if dirty {
                field.encode(&mut encoder);
            }
            encoder.copy_texture_to_buffer(
                field.distance.as_image_copy(),
                gpu::TexelCopyBufferInfo {
                    buffer: &readback,
                    layout: gpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(256),
                        rows_per_image: Some(32),
                    },
                },
                field.distance.size(),
            );
            queue.submit([encoder.finish()]);
            if dirty {
                field.mark_submitted();
            }
            let (send, receive) = std::sync::mpsc::channel();
            readback
                .slice(..)
                .map_async(gpu::MapMode::Read, move |result| send.send(result).unwrap());
            let _ = device.poll(gpu::Maintain::Wait);
            receive.recv().unwrap().unwrap();
            {
                let data = readback.slice(..).get_mapped_range();
                let values: &[f32] = bytemuck::cast_slice(&data);
                let mut max_error = 0.0f32;
                for (index, &value) in values.iter().enumerate() {
                    let expected = column.map_or(64.0f32.hypot(32.0), |x| {
                        ((index as u32 % 64).abs_diff(x)) as f32
                    });
                    max_error = max_error.max((value - expected).abs());
                }
                assert!(
                    max_error < 0.01,
                    "column {column:?}, max distance error {max_error}"
                );
            }
            readback.unmap();
        }
    }
}
