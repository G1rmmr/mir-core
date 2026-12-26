//! Opt-in directional interval cascades. The CPU still rasterizes lit surfaces;
//! the angular ray traversal, hierarchy and final AO/GI resolve happen on the GPU.

use super::{filters::Target, transport};
use crate::{
    camera::View,
    effects::{Graphics2D, ShadowMap, Wall},
};
use glam::Mat4;
use wgpu::*;

const LEVELS: usize = 3;
const TILE_COLS: u32 = 4;
const MAX_CELLS: usize =
    (256 + 2 * transport::STEPS + 2) * (transport::AUTHORED_ROWS + 2 * transport::STEPS + 2);
#[cfg(test)]
const SHADER: &str = include_str!("radiance_cascades.wgsl");

/// Quality of the opt-in GPU indirect-light candidate. The baseline remains
/// the CPU transport path when the candidate is disabled or unavailable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RadianceCascadeQuality {
    /// 44 probe rows and 4/16/64 ray directions.
    Low,
    /// 88 probe rows and 8/32/128 ray directions.
    High,
}

impl RadianceCascadeQuality {
    fn rows(self) -> usize {
        match self {
            Self::Low => transport::AUTHORED_ROWS / 2,
            Self::High => transport::AUTHORED_ROWS,
        }
    }

    fn rays(self) -> u32 {
        match self {
            Self::Low => 4,
            Self::High => 8,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Geometry {
    size: [u32; 2],
    spacing: u32,
    rays: u32,
}

impl Geometry {
    fn atlas(self) -> [u32; 2] {
        [
            self.size[0] * TILE_COLS,
            self.size[1] * self.rays.div_ceil(TILE_COLS),
        ]
    }

    fn uniform(self) -> [u32; 4] {
        [self.size[0], self.size[1], self.spacing, self.rays]
    }
}

// Every coarser probe grid quarters spatial density and quadruples angular
// density: storage stays approximately constant across levels.
fn geometry(size: [u32; 2], quality: RadianceCascadeQuality) -> [Geometry; LEVELS] {
    std::array::from_fn(|level| {
        let spacing = 1u32 << level;
        Geometry {
            size: size.map(|n| n.div_ceil(spacing)),
            spacing,
            rays: quality.rays() << (2 * level),
        }
    })
}

fn intervals(radius: usize) -> [[u32; 2]; LEVELS] {
    let radius = radius.min(transport::STEPS) as u32;
    [[1, 3.min(radius)], [4, 12.min(radius)], [13, radius]]
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
struct Parameters {
    grid: [u32; 4],
    level: [u32; 4],
    upper: [u32; 4],
    interval: [f32; 4],
}

struct Pass {
    _texture: Texture,
    view: TextureView,
    group: BindGroup,
    uniform: Buffer,
    previous: Option<Parameters>,
}

struct Resources {
    size: [u32; 2],
    quality: RadianceCascadeQuality,
    geometry: [Geometry; LEVELS],
    surface: Texture,
    passes: [Pass; LEVELS],
    output: Target,
    output_view: TextureView,
    output_group: BindGroup,
    output_uniform: Buffer,
    output_previous: Option<Parameters>,
    bytes: u64,
}

pub(super) struct RadianceCascades {
    layout: BindGroupLayout,
    cascade: RenderPipeline,
    resolve: RenderPipeline,
    resources: Option<Resources>,
    cells: Vec<transport::Cell>,
    upload: Vec<[f32; 4]>,
    last_upload: Vec<[f32; 4]>,
    uploaded_bytes: u64,
    gi_enabled: bool,
    output_valid: bool,
}

fn texture(
    device: &Device,
    label: &'static str,
    dimensions: [u32; 2],
    format: TextureFormat,
    usage: TextureUsages,
) -> Texture {
    device.create_texture(&TextureDescriptor {
        label: Some(label),
        size: Extent3d {
            width: dimensions[0],
            height: dimensions[1],
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: TextureDimension::D2,
        format,
        usage,
        view_formats: &[],
    })
}

fn uniform(device: &Device) -> Buffer {
    device.create_buffer(&BufferDescriptor {
        label: Some("MIR radiance cascade parameters"),
        size: size_of::<Parameters>() as u64,
        usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

fn bindings(
    device: &Device,
    layout: &BindGroupLayout,
    surface: &TextureView,
    higher: &TextureView,
    params: &Buffer,
) -> BindGroup {
    device.create_bind_group(&BindGroupDescriptor {
        label: Some("MIR radiance cascade inputs"),
        layout,
        entries: &[
            BindGroupEntry {
                binding: 0,
                resource: BindingResource::TextureView(surface),
            },
            BindGroupEntry {
                binding: 1,
                resource: BindingResource::TextureView(higher),
            },
            BindGroupEntry {
                binding: 2,
                resource: params.as_entire_binding(),
            },
        ],
    })
}

impl RadianceCascades {
    pub(super) fn new(device: &Device) -> Self {
        let input = BindingType::Texture {
            sample_type: TextureSampleType::Float { filterable: false },
            view_dimension: TextureViewDimension::D2,
            multisampled: false,
        };
        let uniform_entry = BindingType::Buffer {
            ty: BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: BufferSize::new(size_of::<Parameters>() as u64),
        };
        let entries = [input, input, uniform_entry];
        let layout = device.create_bind_group_layout(&BindGroupLayoutDescriptor {
            label: Some("MIR radiance cascade bindings"),
            entries: &std::array::from_fn::<_, 3, _>(|index| BindGroupLayoutEntry {
                binding: index as u32,
                visibility: ShaderStages::FRAGMENT,
                ty: entries[index],
                count: None,
            }),
        });
        let pipeline_layout = device.create_pipeline_layout(&PipelineLayoutDescriptor {
            label: Some("MIR radiance cascade pipeline layout"),
            bind_group_layouts: &[&layout],
            push_constant_ranges: &[],
        });
        let shader = device.create_shader_module(wgpu::include_wgsl!("radiance_cascades.wgsl"));
        let pipeline = |name, format| {
            device.create_render_pipeline(&RenderPipelineDescriptor {
                label: Some(name),
                layout: Some(&pipeline_layout),
                vertex: VertexState {
                    module: &shader,
                    entry_point: Some("vs"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                fragment: Some(FragmentState {
                    module: &shader,
                    entry_point: Some(name),
                    compilation_options: Default::default(),
                    targets: &[Some(ColorTargetState {
                        format,
                        blend: None,
                        write_mask: ColorWrites::ALL,
                    })],
                }),
                multiview: None,
                cache: None,
            })
        };
        Self {
            layout,
            cascade: pipeline("cascade", TextureFormat::Rgba16Float),
            resolve: pipeline("resolve", TextureFormat::Rgba8Unorm),
            resources: None,
            // Reserve the bounded maximum up front, not during moving-occluder updates.
            cells: Vec::with_capacity(MAX_CELLS),
            upload: Vec::with_capacity(MAX_CELLS),
            last_upload: Vec::with_capacity(MAX_CELLS),
            uploaded_bytes: 0,
            gi_enabled: false,
            output_valid: false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn prepare(
        &mut self,
        device: &Device,
        queue: &Queue,
        texture_layout: &BindGroupLayout,
        sampler: &Sampler,
        view: &View,
        aspect: f32,
        flags: Graphics2D,
        walls: &[Wall],
        lights: &[ShadowMap],
        projection: Option<Mat4>,
        quality: RadianceCascadeQuality,
    ) -> bool {
        self.uploaded_bytes = 0;
        if !(flags.gi || flags.ao)
            || !aspect.is_finite()
            || aspect <= 0.
            || !view.zoom.is_finite()
            || view.zoom <= 0.
        {
            return false;
        }
        let size = [
            ((quality.rows() as f32 * aspect).round() as u32).clamp(1, 256),
            quality.rows() as u32,
        ];
        let geometry = geometry(size, quality);
        let surface_size = size.map(|n| n + (2 * transport::STEPS + 2) as u32);
        let limits = device.limits();
        let fits = |size: [u32; 2]| {
            size.into_iter()
                .all(|d| d <= limits.max_texture_dimension_2d)
        };
        if !fits(surface_size) || !geometry.iter().all(|level| fits(level.atlas())) {
            return false;
        }
        let grid = transport::rasterize(
            &mut self.cells,
            view,
            aspect,
            quality.rows(),
            flags,
            walls,
            lights,
            projection,
            true,
        );
        if !grid.step.is_finite() || grid.step.min_element() <= 0. {
            return false;
        }
        debug_assert_eq!([grid.stride as u32, grid.rows as u32], surface_size);
        if self
            .resources
            .as_ref()
            .is_none_or(|r| r.size != size || r.quality != quality)
        {
            self.resources = Some(Resources::new(
                device,
                texture_layout,
                sampler,
                &self.layout,
                size,
                quality,
                geometry,
                surface_size,
            ));
            self.last_upload.clear();
            self.output_valid = false;
        }
        let r = self.resources.as_mut().unwrap();
        self.upload.clear();
        self.upload.extend(self.cells.iter().map(|cell| {
            // An exact 32-bit float represents all practical wall identifiers at this grid size.
            let rgb = cell.radiance.to_array();
            [rgb[0], rgb[1], rgb[2], cell.surface as f32]
        }));
        if self.last_upload != self.upload {
            queue.write_texture(
                r.surface.as_image_copy(),
                bytemuck::cast_slice(&self.upload),
                TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(surface_size[0] * 16),
                    rows_per_image: Some(surface_size[1]),
                },
                r.surface.size(),
            );
            self.last_upload.clear();
            self.last_upload.extend_from_slice(&self.upload);
            self.uploaded_bytes += self.upload.len() as u64 * 16;
        }
        self.gi_enabled = flags.gi;
        let ranges = intervals(grid.radius);
        let settings = u8::from(flags.gi) + 2 * u8::from(flags.ao);
        let grid_params = [size[0], size[1], grid.pad as u32 + 1, quality.rays()];
        let mut set = |previous: &mut Option<Parameters>, buffer: &Buffer, params| {
            if *previous != Some(params) {
                queue.write_buffer(buffer, 0, bytemuck::bytes_of(&params));
                *previous = Some(params);
                self.uploaded_bytes += size_of::<Parameters>() as u64;
            }
        };
        for (i, pass) in r.passes.iter_mut().enumerate() {
            set(
                &mut pass.previous,
                &pass.uniform,
                Parameters {
                    grid: grid_params,
                    level: r.geometry[i].uniform(),
                    upper: r.geometry.get(i + 1).map_or([0; 4], |g| g.uniform()),
                    interval: [
                        ranges[i][0] as f32,
                        ranges[i][1] as f32,
                        grid.step.y,
                        f32::from(settings),
                    ],
                },
            );
        }
        set(
            &mut r.output_previous,
            &r.output_uniform,
            Parameters {
                grid: grid_params,
                level: r.geometry[0].uniform(),
                upper: r.geometry[0].uniform(),
                interval: [0., 0., grid.step.y, f32::from(settings)],
            },
        );
        // A matching surface grid and every shader parameter imply exactly the
        // same resolve, even if world geometry is drawn again. Do not mark the
        // output valid until the producing command buffer has been submitted.
        if self.uploaded_bytes != 0 {
            self.output_valid = false;
        }
        true
    }

    pub(super) fn needs_update(&self) -> bool {
        !self.output_valid
    }

    #[cfg(test)]
    pub(super) fn invalidate_output(&mut self) {
        self.output_valid = false;
    }

    pub(super) fn mark_submitted(&mut self) {
        self.output_valid = true;
    }

    pub(super) fn group(&self) -> &BindGroup {
        &self
            .resources
            .as_ref()
            .expect("prepared GPU cascades")
            .output
            .group
    }

    pub(super) fn allocated_bytes(&self) -> u64 {
        self.resources.as_ref().map_or(0, |r| r.bytes)
    }

    pub(super) fn upload_capacity_bytes(&self) -> u64 {
        let width = (256 + 2 * transport::STEPS + 2) as u64;
        let height = (transport::AUTHORED_ROWS + 2 * transport::STEPS + 2) as u64;
        (width * 16).div_ceil(256) * 256 * height
    }

    pub(super) fn upload_bytes(&self) -> u64 {
        self.uploaded_bytes
    }

    pub(super) fn encode(
        &self,
        encoder: &mut CommandEncoder,
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))] pass_batch: Option<
            &super::profiling::PassBatch,
        >,
    ) {
        let r = self.resources.as_ref().expect("prepared GPU cascades");
        let mut draw = |name: &'static str,
                        view: &TextureView,
                        pipeline: &RenderPipeline,
                        group: &BindGroup| {
            let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
                label: Some(name),
                color_attachments: &[Some(RenderPassColorAttachment {
                    view,
                    resolve_target: None,
                    ops: Operations {
                        load: LoadOp::Clear(Color::TRANSPARENT),
                        store: StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: pass_timestamps!(pass_batch, name, None),
                occlusion_query_set: None,
            });
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, group, &[]);
            pass.draw(0..3, 0..1);
        };
        if self.gi_enabled {
            for (i, name) in [
                "MIR radiance cascade near",
                "MIR radiance cascade middle",
                "MIR radiance cascade far",
            ]
            .into_iter()
            .enumerate()
            .rev()
            {
                let pass = &r.passes[i];
                draw(name, &pass.view, &self.cascade, &pass.group);
            }
        }
        draw(
            "MIR radiance cascade GI/AO resolve",
            &r.output_view,
            &self.resolve,
            &r.output_group,
        );
    }
}

impl Resources {
    #[allow(clippy::too_many_arguments)]
    fn new(
        device: &Device,
        texture_layout: &BindGroupLayout,
        sampler: &Sampler,
        layout: &BindGroupLayout,
        size: [u32; 2],
        quality: RadianceCascadeQuality,
        geometry: [Geometry; LEVELS],
        surface_size: [u32; 2],
    ) -> Self {
        let surface = texture(
            device,
            "MIR radiance surface grid",
            surface_size,
            TextureFormat::Rgba32Float,
            TextureUsages::TEXTURE_BINDING | TextureUsages::COPY_DST,
        );
        let surface_view = surface.create_view(&Default::default());
        let textures = geometry.map(|level| {
            texture(
                device,
                "MIR radiance interval atlas",
                level.atlas(),
                TextureFormat::Rgba16Float,
                TextureUsages::TEXTURE_BINDING | TextureUsages::RENDER_ATTACHMENT,
            )
        });
        let views = textures
            .each_ref()
            .map(|texture| texture.create_view(&Default::default()));
        let mut index = 0;
        let passes = textures.map(|texture| {
            let i = index;
            index += 1;
            let params = uniform(device);
            let group = bindings(
                device,
                layout,
                &surface_view,
                views.get(i + 1).unwrap_or(&surface_view),
                &params,
            );
            Pass {
                _texture: texture,
                view: views[i].clone(),
                group,
                uniform: params,
                previous: None,
            }
        });
        let output = Target::new(
            device,
            "MIR radiance GI/AO output",
            texture_layout,
            sampler,
            size[0],
            size[1],
            TextureFormat::Rgba8Unorm,
        );
        let output_view = output.render_view();
        let output_uniform = uniform(device);
        let output_group = bindings(device, layout, &surface_view, &views[0], &output_uniform);
        let pixels = |size: [u32; 2]| u64::from(size[0]) * u64::from(size[1]);
        let bytes = 16 * pixels(surface_size)
            + 8 * geometry.iter().map(|g| pixels(g.atlas())).sum::<u64>()
            + 4 * pixels(size)
            + (LEVELS + 1) as u64 * size_of::<Parameters>() as u64;
        Self {
            size,
            quality,
            geometry,
            surface,
            passes,
            output,
            output_view,
            output_group,
            output_uniform,
            output_previous: None,
            bytes,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn radiance_shader_validates() {
        let module = naga::front::wgsl::parse_str(SHADER)
            .unwrap_or_else(|e| panic!("{}", e.emit_to_string(SHADER)));
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        )
        .validate(&module)
        .expect("valid radiance cascade shader");
    }

    #[test]
    fn probe_atlas_covers_odd_extents_and_increases_angular_resolution() {
        let g = geometry([255, 87], RadianceCascadeQuality::High);
        assert_eq!(g.map(|g| g.size), [[255, 87], [128, 44], [64, 22]]);
        assert_eq!(g.map(|g| g.rays), [8, 32, 128]);
        assert_eq!(g.map(|g| g.spacing), [1, 2, 4]);
        assert!(
            g.into_iter()
                .all(|g| g.atlas().into_iter().all(|d| d <= 2048))
        );
        assert_eq!(intervals(28), [[1, 3], [4, 12], [13, 28]]);
        assert_eq!(intervals(2), [[1, 2], [4, 2], [13, 2]]);
    }
}
