//! GPU smoke simulation on a fixed grid with a draggable door, used by the native fluid demo.
mod door;

pub use door::SmokeDoor;

use super::Renderer;
use std::path::Path;
use wgpu::*;

/// Simulation grid size in cells, width then height.
pub const GRID: [u32; 2] = [256, 144];
/// Simulation steps per second; each [`SmokeRoom::step`] advances 1/60 s.
pub const TICKS_PER_SECOND: u32 = 60;
const PRESSURE_ITERATIONS: usize = 30;
const SOLVER: &str = concat!(
    include_str!("fluid/room.wgsl"),
    "\n",
    include_str!("fluid/solver.wgsl")
);
const SCENE: &str = concat!(
    include_str!("fluid/room.wgsl"),
    "\n",
    include_str!("fluid/scene.wgsl")
);

struct Dispatch {
    pipeline: ComputePipeline,
    group: BindGroup,
}

impl Dispatch {
    fn encode(&self, pass: &mut ComputePass<'_>) {
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &self.group, &[]);
        pass.dispatch_workgroups(GRID[0].div_ceil(8), GRID[1].div_ceil(8), 1);
    }
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Settings {
    door: [f32; 4],
    camera: [f32; 4],
}

/// Planar, staggered-grid smoke simulation and cutaway presentation for the native demo.
/// Allocation of simulation textures and bindings happens once on construction.
pub struct SmokeRoom {
    uniform: Buffer,
    render_group: BindGroup,
    render_pipeline: RenderPipeline,
    rasterize: Dispatch,
    seed: Dispatch,
    clear_pressure: Dispatch,
    advect: Dispatch,
    curl: Dispatch,
    forces: Dispatch,
    divergence: Dispatch,
    pressure: [Dispatch; 2],
    project: Dispatch,
    diagnostics: Dispatch,
    diagnostic_texture: Texture,
    previous: Option<SubmissionIndex>,
}

impl SmokeRoom {
    /// Request native compute limits only for the smoke renderer.
    pub async fn renderer(
        instance: &Instance,
        surface: Option<Surface<'static>>,
        width: u32,
        height: u32,
    ) -> Result<Renderer, String> {
        let adapter = instance
            .request_adapter(&RequestAdapterOptions {
                power_preference: PowerPreference::HighPerformance,
                compatible_surface: surface.as_ref(),
                force_fallback_adapter: false,
            })
            .await
            .ok_or("No GPU adapter for the smoke room")?;
        let limits = Limits {
            max_storage_textures_per_shader_stage: 1,
            max_compute_invocations_per_workgroup: 64,
            max_compute_workgroup_size_x: 8,
            max_compute_workgroup_size_y: 8,
            max_compute_workgroup_size_z: 1,
            max_compute_workgroups_per_dimension: GRID[0].div_ceil(8),
            ..Limits::downlevel_webgl2_defaults()
        };
        Renderer::initialize_adapter_with_limits(adapter, surface, width, height, super::TimingMode::Disabled, limits)
            .await
    }

    /// Creates the simulation textures, pipelines and bindings on the renderer's device.
    pub fn new(renderer: &Renderer) -> Self {
        let device = &renderer.device;
        let uniform = device.create_buffer(&BufferDescriptor {
            label: Some("Smoke room settings"),
            size: size_of::<Settings>() as u64,
            usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let extent = Self::extent();
        let texture = |label| {
            device.create_texture(&TextureDescriptor {
                label: Some(label),
                size: extent,
                mip_level_count: 1,
                sample_count: 1,
                dimension: TextureDimension::D2,
                format: TextureFormat::Rgba32Float,
                usage: TextureUsages::TEXTURE_BINDING
                    | TextureUsages::STORAGE_BINDING
                    | TextureUsages::COPY_SRC,
                view_formats: &[],
            })
        };
        let view = |label| texture(label).create_view(&Default::default());
        let blank = view("Unused smoke binding");
        let wall = view("Solid mask and wall velocity");
        let field = view("Projected velocity and smoke");
        let transported = view("Advected velocity and smoke");
        let forced = view("Forced velocity and smoke");
        let curl = view("Velocity curl");
        let divergence = view("Velocity divergence");
        let pressure = [view("Pressure A"), view("Pressure B")];
        let diagnostic_texture = texture("Smoke verification readback");
        let diagnostic_view = diagnostic_texture.create_view(&Default::default());

        let uniform_entry = BindGroupLayoutEntry {
            binding: 0,
            visibility: ShaderStages::COMPUTE | ShaderStages::FRAGMENT,
            ty: BindingType::Buffer {
                ty: BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: BufferSize::new(size_of::<Settings>() as u64),
            },
            count: None,
        };
        let sampled = |binding| BindGroupLayoutEntry {
            binding,
            visibility: ShaderStages::COMPUTE | ShaderStages::FRAGMENT,
            ty: BindingType::Texture {
                sample_type: TextureSampleType::Float { filterable: false },
                view_dimension: TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let render_layout = device.create_bind_group_layout(&BindGroupLayoutDescriptor {
            label: Some("Smoke composition bindings"),
            entries: &[uniform_entry, sampled(1)],
        });
        let compute_layout = device.create_bind_group_layout(&BindGroupLayoutDescriptor {
            label: Some("Smoke solver bindings"),
            entries: &[
                uniform_entry,
                sampled(1),
                sampled(2),
                sampled(3),
                BindGroupLayoutEntry {
                    binding: 4,
                    visibility: ShaderStages::COMPUTE,
                    ty: BindingType::StorageTexture {
                        access: StorageTextureAccess::WriteOnly,
                        format: TextureFormat::Rgba32Float,
                        view_dimension: TextureViewDimension::D2,
                    },
                    count: None,
                },
            ],
        });
        let layout = |label, group| {
            device.create_pipeline_layout(&PipelineLayoutDescriptor {
                label: Some(label),
                bind_group_layouts: &[group],
                push_constant_ranges: &[],
            })
        };
        let render_pipeline_layout = layout("Smoke composition layout", &render_layout);
        let compute_pipeline_layout = layout("Smoke solver layout", &compute_layout);
        let shader = |label, source: &'static str| {
            device.create_shader_module(ShaderModuleDescriptor {
                label: Some(label),
                source: ShaderSource::Wgsl(source.into()),
            })
        };
        let solver = shader("Planar Navier–Stokes smoke", SOLVER);
        let scene = shader("Smoke room cutaway", SCENE);
        let uniform_binding = || BindGroupEntry {
            binding: 0,
            resource: uniform.as_entire_binding(),
        };
        fn texture_binding(binding: u32, view: &TextureView) -> BindGroupEntry<'_> {
            BindGroupEntry {
                binding,
                resource: BindingResource::TextureView(view),
            }
        }
        let group = |label: &str, layout: &BindGroupLayout, entries: &[BindGroupEntry<'_>]| {
            device.create_bind_group(&BindGroupDescriptor {
                label: Some(label),
                layout,
                entries,
            })
        };
        let render_group = group(
            "Smoke composition",
            &render_layout,
            &[uniform_binding(), texture_binding(1, &field)],
        );
        let render_pipeline = device.create_render_pipeline(&RenderPipelineDescriptor {
            label: Some("Smoke composition"),
            layout: Some(&render_pipeline_layout),
            vertex: VertexState {
                module: &scene,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(FragmentState {
                module: &scene,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(ColorTargetState {
                    format: renderer.config.format,
                    blend: None,
                    write_mask: ColorWrites::ALL,
                })],
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview: None,
            cache: None,
        });
        let dispatch = |entry, input, auxiliary, obstacles, output| Dispatch {
            pipeline: device.create_compute_pipeline(&ComputePipelineDescriptor {
                label: Some(entry),
                layout: Some(&compute_pipeline_layout),
                module: &solver,
                entry_point: Some(entry),
                compilation_options: Default::default(),
                cache: None,
            }),
            group: group(
                entry,
                &compute_layout,
                &[
                    uniform_binding(),
                    texture_binding(1, input),
                    texture_binding(2, auxiliary),
                    texture_binding(3, obstacles),
                    texture_binding(4, output),
                ],
            ),
        };

        Self {
            render_group,
            render_pipeline,
            rasterize: dispatch("rasterize", &blank, &blank, &blank, &wall),
            seed: dispatch("seed", &blank, &blank, &wall, &field),
            clear_pressure: dispatch("clear_field", &blank, &blank, &blank, &pressure[0]),
            advect: dispatch("advect", &field, &blank, &wall, &transported),
            curl: dispatch("curl", &transported, &blank, &blank, &curl),
            forces: dispatch("forces", &transported, &curl, &wall, &forced),
            divergence: dispatch("divergence", &forced, &blank, &wall, &divergence),
            pressure: [
                dispatch("jacobi", &pressure[0], &divergence, &wall, &pressure[1]),
                dispatch("jacobi", &pressure[1], &divergence, &wall, &pressure[0]),
            ],
            project: dispatch("project", &forced, &pressure[0], &wall, &field),
            diagnostics: dispatch("diagnostics", &field, &divergence, &wall, &diagnostic_view),
            diagnostic_texture,
            previous: None,
            uniform,
        }
    }

    fn extent() -> Extent3d {
        Extent3d {
            width: GRID[0],
            height: GRID[1],
            depth_or_array_layers: 1,
        }
    }

    fn settings(&self, renderer: &Renderer, door: &SmokeDoor, radians_per_tick: f32) {
        renderer.queue.write_buffer(
            &self.uniform,
            0,
            bytemuck::bytes_of(&Settings {
                door: [
                    door.angle(),
                    radians_per_tick,
                    0.0,
                    door.hovered() as u8 as f32,
                ],
                camera: [
                    renderer.config.width as f32,
                    renderer.config.height as f32,
                    door.dragging() as u8 as f32,
                    0.0,
                ],
            }),
        );
    }

    /// Reseeds the smoke and clears pressure with the door in its default position.
    pub fn reset(&mut self, renderer: &Renderer) {
        self.settings(renderer, &SmokeDoor::default(), 0.0);
        let mut encoder = renderer.frame_encoder("Seed smoke room");
        {
            let mut pass = encoder.begin_compute_pass(&Default::default());
            self.rasterize.encode(&mut pass);
            self.seed.encode(&mut pass);
            self.clear_pressure.encode(&mut pass);
            self.divergence.encode(&mut pass);
        }
        self.throttle(renderer);
        self.previous = Some(renderer.submit_frame(encoder));
    }

    fn throttle(&mut self, renderer: &Renderer) {
        // Keep a slow adapter from accumulating an unbounded simulation backlog.
        if let Some(previous) = self.previous.take() {
            let _ = renderer
                .device
                .poll(Maintain::WaitForSubmissionIndex(previous));
        }
    }

    /// Advance smoke by 1/60 s through the normal door input path.
    pub fn step(&mut self, renderer: &Renderer, door: &mut SmokeDoor) {
        self.throttle(renderer);
        let rotation = door.step();
        self.settings(renderer, door, rotation);
        let mut encoder = renderer.frame_encoder("Step smoke");
        {
            let mut pass = encoder.begin_compute_pass(&Default::default());
            self.rasterize.encode(&mut pass);
            self.advect.encode(&mut pass);
            self.curl.encode(&mut pass);
            self.forces.encode(&mut pass);
            self.divergence.encode(&mut pass);
            for iteration in 0..PRESSURE_ITERATIONS {
                self.pressure[iteration % self.pressure.len()].encode(&mut pass);
            }
            self.project.encode(&mut pass);
        }
        self.previous = Some(renderer.submit_frame(encoder));
    }

    /// Draws the room and smoke to the surface, or to the offscreen target when there is no surface.
    ///
    /// Skips the frame when the surface is lost, outdated or timed out. Fails when the device is lost,
    /// the surface cannot be acquired, or there is no render target.
    pub fn draw(&mut self, renderer: &mut Renderer, door: &SmokeDoor) -> Result<(), String> {
        if renderer.is_device_lost() {
            return Err("Smoke room graphics device was lost".into());
        }
        let frame = match &renderer.surface {
            Some(surface) => match renderer.acquire(surface)? {
                Some(frame) => Some(frame),
                None => return Ok(()),
            },
            None => None,
        };
        let frame_view = frame
            .as_ref()
            .map(|frame| renderer.surface_texture_view(frame));
        let view = frame_view
            .as_ref()
            .or(renderer.offscreen_view.as_ref())
            .ok_or("Missing smoke room render target")?;
        self.settings(renderer, door, 0.0);
        let mut encoder = renderer.frame_encoder("Draw smoke room");
        {
            let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
                label: Some("Smoke room"),
                color_attachments: &[Some(RenderPassColorAttachment {
                    view,
                    resolve_target: None,
                    ops: Operations {
                        load: LoadOp::Clear(Color::BLACK),
                        store: StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(&self.render_pipeline);
            pass.set_bind_group(0, &self.render_group, &[]);
            pass.draw(0..3, 0..1);
        }
        let submission = renderer.submit_frame(encoder);
        renderer.finish_frame(frame, submission)
    }

    /// Draws a frame and saves the offscreen target as a PNG at `path`, failing if the file already exists.
    pub fn capture(
        &mut self,
        renderer: &mut Renderer,
        door: &SmokeDoor,
        path: &Path,
    ) -> Result<(), String> {
        self.draw(renderer, door)?;
        renderer.save_offscreen(path)
    }

    /// Synchronously read back divergence before/after projection, smoke and max
    /// component speed. This diagnostic path is used only by the GPU verification.
    pub fn diagnostics(&self, renderer: &Renderer) -> Result<Vec<[f32; 4]>, String> {
        let bytes_per_row = GRID[0] * size_of::<[f32; 4]>() as u32;
        let buffer = renderer.device.create_buffer(&BufferDescriptor {
            label: Some("Smoke verification staging"),
            size: u64::from(bytes_per_row) * u64::from(GRID[1]),
            usage: BufferUsages::COPY_DST | BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = renderer.frame_encoder("Read smoke diagnostics");
        {
            let mut pass = encoder.begin_compute_pass(&Default::default());
            self.diagnostics.encode(&mut pass);
        }
        encoder.copy_texture_to_buffer(
            TexelCopyTextureInfo {
                texture: &self.diagnostic_texture,
                mip_level: 0,
                origin: Origin3d::ZERO,
                aspect: TextureAspect::All,
            },
            TexelCopyBufferInfo {
                buffer: &buffer,
                layout: TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(bytes_per_row),
                    rows_per_image: Some(GRID[1]),
                },
            },
            Self::extent(),
        );
        let submission = renderer.submit_frame(encoder);
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        let slice = buffer.slice(..);
        slice.map_async(MapMode::Read, move |result| {
            let _ = send.send(result);
        });
        let _ = renderer
            .device
            .poll(Maintain::WaitForSubmissionIndex(submission));
        receive
            .recv()
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
        let mapped = slice.get_mapped_range();
        Ok(bytemuck::cast_slice(&mapped).to_vec())
    }
}
