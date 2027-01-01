#[cfg(feature = "post-fx")]
use crate::camera::CameraEffects;
#[cfg(feature = "post-fx")]
use super::graph::{Attachment, Effect, Scale, Step, Storage};
#[cfg(feature = "post-fx")]
use crate::material::PostEffect;
#[cfg(feature = "post-fx")]
use std::collections::BTreeMap;
use wgpu::*;

#[cfg(feature = "post-fx")]
pub(super) const POST_SHADER: &str = concat!(
    include_str!("fullscreen.wgsl"),
    include_str!("filters.wgsl"),
);

pub struct Target {
    #[cfg(feature = "post-fx")]
    pub view: TextureView,
    pub group: BindGroup,
    texture: Texture,
}

#[cfg(feature = "post-fx")]
pub(super) struct FilterView<'a> {
    pub output: &'a TextureView,
    pub authored: &'a [PostEffect],
    pub clip: [u32; 4],
}

#[cfg(feature = "post-fx")]
pub(crate) struct Filters {
    sampler: Sampler,
    layout: BindGroupLayout,
    extract: RenderPipeline,
    horizontal: RenderPipeline,
    vertical: RenderPipeline,
    composite: RenderPipeline,
    fxaa: RenderPipeline,
    camera_grade: RenderPipeline,
    camera_blur_x: RenderPipeline,
    camera_blur_y: RenderPipeline,
    camera_uniform: Buffer,
    camera_group: BindGroup,
    last_camera_parameters: Option<[[f32; 4]; 2]>,
    authored: BTreeMap<PostEffect, RenderPipeline>,
    full: Vec<Target>,
    quarter: Vec<Target>,
    size: [u32; 2],
    format: TextureFormat,
}
impl Target {
    pub(super) fn new(
        device: &Device,
        label: &'static str,
        layout: &BindGroupLayout,
        sampler: &Sampler,
        w: u32,
        h: u32,
        format: TextureFormat,
    ) -> Target {
        let texture = device.create_texture(&TextureDescriptor {
            label: Some(label),
            size: Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format,
            usage: TextureUsages::TEXTURE_BINDING
                | TextureUsages::RENDER_ATTACHMENT
                | TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let view = texture.create_view(&Default::default());
        let group = device.create_bind_group(&BindGroupDescriptor {
            label: Some("Filter input"),
            layout,
            entries: &[
                BindGroupEntry {
                    binding: 0,
                    resource: BindingResource::TextureView(&view),
                },
                BindGroupEntry {
                    binding: 1,
                    resource: BindingResource::Sampler(sampler),
                },
                BindGroupEntry {
                    binding: 2,
                    resource: BindingResource::TextureView(&view),
                },
                BindGroupEntry {
                    binding: 3,
                    resource: BindingResource::TextureView(&view),
                },
                BindGroupEntry {
                    binding: 4,
                    resource: BindingResource::TextureView(&view),
                },
                BindGroupEntry {
                    binding: 5,
                    resource: BindingResource::TextureView(&view),
                },
            ],
        });
        Target {
            texture,
            #[cfg(feature = "post-fx")]
            view,
            group,
        }
    }
    pub(super) fn render_view(&self) -> TextureView {
        self.texture.create_view(&Default::default())
    }
    pub(super) fn dimensions(&self) -> (u32, u32) {
        (self.texture.width(), self.texture.height())
    }
    pub(super) fn write(&self, queue: &Queue, pixels: &[u8]) {
        queue.write_texture(
            self.texture.as_image_copy(),
            pixels,
            TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(self.texture.width() * 4),
                rows_per_image: Some(self.texture.height()),
            },
            self.texture.size(),
        );
    }
}
#[cfg(feature = "post-fx")]
impl Filters {
    pub fn new(device: &Device, config: &SurfaceConfiguration, layout: &BindGroupLayout) -> Self {
        Self::with_shader(device, config, layout, POST_SHADER)
    }

    pub(super) fn with_shader(device: &Device, config: &SurfaceConfiguration, layout: &BindGroupLayout, source: &str) -> Self {
        let sampler = device.create_sampler(&SamplerDescriptor {
            min_filter: FilterMode::Linear,
            mag_filter: FilterMode::Linear,
            ..Default::default()
        });
        let shader = device.create_shader_module(ShaderModuleDescriptor {
            label: Some("2D lighting and post"),
            source: ShaderSource::Wgsl(source.into()),
        });
        let pipeline_layout = device.create_pipeline_layout(&PipelineLayoutDescriptor {
            label: Some("Filters"),
            bind_group_layouts: &[layout, layout],
            push_constant_ranges: &[],
        });
        let camera_layout = device.create_bind_group_layout(&BindGroupLayoutDescriptor {
            label: Some("Camera effects"),
            entries: &[BindGroupLayoutEntry {
                binding: 0,
                visibility: ShaderStages::FRAGMENT,
                ty: BindingType::Buffer {
                    ty: BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: BufferSize::new(32),
                },
                count: None,
            }],
        });
        let camera_uniform = device.create_buffer(&BufferDescriptor {
            label: Some("Camera effect parameters"),
            size: 32,
            usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let camera_group = device.create_bind_group(&BindGroupDescriptor {
            label: Some("Camera effect parameters"),
            layout: &camera_layout,
            entries: &[BindGroupEntry { binding: 0, resource: camera_uniform.as_entire_binding() }],
        });
        let camera_pipeline_layout = device.create_pipeline_layout(&PipelineLayoutDescriptor {
            label: Some("Camera effects"),
            bind_group_layouts: &[layout, layout, &camera_layout],
            push_constant_ranges: &[],
        });
        let pipeline = |name: &str| {
            device.create_render_pipeline(&RenderPipelineDescriptor {
                label: Some(name),
                layout: Some(if name.starts_with("camera_") { &camera_pipeline_layout } else { &pipeline_layout }),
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
                    targets: &[Some(config.format.into())],
                }),
                multiview: None,
                cache: None,
            })
        };
        Self {
            full: Vec::new(),
            quarter: Vec::new(),
            size: [config.width, config.height],
            extract: pipeline("extract"),
            horizontal: pipeline("horizontal"),
            vertical: pipeline("vertical"),
            composite: pipeline("composite"),
            fxaa: pipeline("fxaa"),
            camera_grade: pipeline("camera_grade"),
            camera_blur_x: pipeline("camera_blur_x"),
            camera_blur_y: pipeline("camera_blur_y"),
            camera_uniform,
            camera_group,
            last_camera_parameters: None,
            authored: BTreeMap::new(),
            layout: layout.clone(),
            sampler,
            format: config.format,
        }
    }
    pub(super) fn prepare_targets(&mut self, device: &Device, full: usize, quarter: usize) {
        let [w, h] = self.size;
        for (pool, count, width, height, label) in [
            (&mut self.full, full, w, h, "MIR transient full-resolution color"),
            (&mut self.quarter, quarter, w.div_ceil(4), h.div_ceil(4), "MIR transient quarter-resolution color"),
        ] {
            if pool.len() < count {
                pool.reserve_exact(count - pool.len());
            }
            while pool.len() < count {
                pool.push(Target::new(device, label, &self.layout, &self.sampler, width, height, self.format));
            }
        }
    }

    /// Rebuild only dimension-dependent attachments. Pipelines, bind group
    /// layouts and uniforms remain valid for the unchanged framebuffer format.
    pub(super) fn resize(&mut self, device: &Device, width: u32, height: u32) {
        let (full, quarter) = (self.full.len(), self.quarter.len());
        self.full.clear();
        self.quarter.clear();
        self.size = [width, height];
        self.prepare_targets(device, full, quarter);
    }

    #[cfg(all(feature = "shader-hot-reload", not(target_arch = "wasm32")))]
    pub(super) fn reuse_targets(&mut self, previous: &mut Self) {
        if self.size == previous.size && self.format == previous.format {
            std::mem::swap(&mut self.full, &mut previous.full);
            std::mem::swap(&mut self.quarter, &mut previous.quarter);
        }
    }

    fn target(&self, attachment: Attachment) -> &Target {
        match attachment {
            Attachment::Slot { scale: Scale::Full, index } => &self.full[usize::from(index)],
            Attachment::Slot { scale: Scale::Quarter, index } => &self.quarter[usize::from(index)],
            Attachment::Fixed(_) => unreachable!("fullscreen filters require a sampled transient input"),
        }
    }

    pub(super) fn color_view<'a>(&'a self, attachment: Attachment, output: &'a TextureView) -> &'a TextureView {
        match attachment {
            Attachment::Fixed(Storage::ViewColor) => output,
            other => &self.target(other).view,
        }
    }

    pub(super) fn full_pixels(&self) -> u64 {
        self.full.len() as u64 * u64::from(self.size[0]) * u64::from(self.size[1])
    }

    pub(crate) fn prepare_authored(&mut self, device: &Device, effects: &[PostEffect]) {
        for effect in effects {
            if self.authored.contains_key(effect) {
                continue;
            }
            self.prepare_authored_shader(device, effect, super::FULLSCREEN_SHADER, effect.wgsl());
        }
    }

    pub(super) fn prepare_authored_shader(
        &mut self, device: &Device, effect: &PostEffect, fullscreen: &str, source: &str,
    ) {
        let code = format!(
            "{}\n
            fn sample_previous(uv: vec2<f32>) -> vec4<f32> {{
                return textureSampleLevel(source, linear_sampler, uv, 0.0);
            }}
            {}\n@fragment fn authored(input: Vertex) -> @location(0) vec4<f32> {{
                return clamp(post_effect(sample_previous(input.uv), input.uv), vec4<f32>(0.0), vec4<f32>(1.0));
            }}",
            fullscreen,
            source
        );
        let shader = device.create_shader_module(ShaderModuleDescriptor {
            label: Some("Authored post effect"),
            source: ShaderSource::Wgsl(code.into()),
        });
        let layout = device.create_pipeline_layout(&PipelineLayoutDescriptor {
            label: Some("Authored post effect"),
            bind_group_layouts: &[&self.layout, &self.layout],
            push_constant_ranges: &[],
        });
        let pipeline = device.create_render_pipeline(&RenderPipelineDescriptor {
            label: Some("Authored post effect"),
            layout: Some(&layout),
            vertex: VertexState {
                module: &shader, entry_point: Some("vs"), buffers: &[],
                compilation_options: Default::default(),
            },
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            fragment: Some(FragmentState {
                module: &shader, entry_point: Some("authored"),
                targets: &[Some(self.format.into())], compilation_options: Default::default(),
            }),
            multiview: None,
            cache: None,
        });
        self.authored.insert(effect.clone(), pipeline);
    }

    pub(super) fn prepare_camera(
        &mut self,
        queue: &Queue,
        camera: CameraEffects,
        viewport: [u32; 4],
    ) {
        if camera.is_neutral() {
            return;
        }
        let [r, g, b] = camera.color_multiplier();
        let [x, y, w, h] = viewport;
        let [width, height] = self.size;
        let bounds = [
            (x as f32 + 0.5) / width as f32,
            (y as f32 + 0.5) / height as f32,
            (x as f32 + w as f32 - 0.5) / width as f32,
            (y as f32 + h as f32 - 0.5) / height as f32,
        ];
        let data = [[r, g, b, camera.blur_radius as f32], bounds];
        if self.last_camera_parameters != Some(data) {
            queue.write_buffer(&self.camera_uniform, 0, bytemuck::cast_slice(&data));
            self.last_camera_parameters = Some(data);
        }
    }

    pub(super) fn encode(
        &self,
        step: &Step,
        effect: Effect,
        encoder: &mut CommandEncoder,
        view: FilterView<'_>,
        #[cfg(not(target_arch = "wasm32"))]
        camera_timer: Option<&super::timing::ViewportTimer>,
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
        pass_batch: Option<&super::profiling::PassBatch>,
    ) {
        let FilterView {
            output,
            authored,
            clip,
        } = view;
        let (name, pipeline) = match effect {
            Effect::BloomExtract => ("Downsample visible emitters", &self.extract),
            Effect::BloomHorizontal => ("Horizontal blur", &self.horizontal),
            Effect::BloomVertical => ("Vertical blur", &self.vertical),
            Effect::BloomCombine => ("Add bloom", &self.composite),
            Effect::Fxaa => ("FXAA", &self.fxaa),
            Effect::CameraColor => ("Camera exposure and RGB gain", &self.camera_grade),
            Effect::CameraBlurX => ("Camera world blur X", &self.camera_blur_x),
            Effect::CameraBlurY => ("Camera world blur Y and color", &self.camera_blur_y),
            Effect::Authored(index) => ("Authored post effect", &self.authored[&authored[index as usize]]),
        };
        let source = self.target(step.reads[0]);
        let extra = step.reads.get(1).map_or(source, |&attachment| self.target(attachment));
        let out = self.color_view(step.writes[0], output);
        let camera = matches!(effect, Effect::CameraColor | Effect::CameraBlurX | Effect::CameraBlurY);
        #[cfg(not(target_arch = "wasm32"))]
        let timestamp_writes = if camera {
            camera_timer.map(|timer| timer.writes_span(effect != Effect::CameraBlurY, effect != Effect::CameraBlurX))
        } else { None };
        #[cfg(target_arch = "wasm32")]
        let timestamp_writes = None;
        let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
            label: Some(name),
            color_attachments: &[Some(RenderPassColorAttachment {
                view: out,
                resolve_target: None,
                ops: Operations { load: LoadOp::Clear(Color::BLACK), store: StoreOp::Store },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: pass_timestamps!(pass_batch, name, timestamp_writes),
            occlusion_query_set: None,
        });
        // Camera filters clamp to the viewport even when writing to a reusable slot.
        // Other intermediate passes cover their entire target.
        let final_write = step.writes[0] == Attachment::Fixed(Storage::ViewColor);
        if camera || final_write {
            let [x, y, w, h] = clip;
            if w == 0 || h == 0 { return; }
            if camera || clip != [0, 0, self.size[0], self.size[1]] {
                pass.set_scissor_rect(x, y, w, h);
            }
        }
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &source.group, &[]);
        pass.set_bind_group(1, &extra.group, &[]);
        if camera {
            pass.set_bind_group(2, &self.camera_group, &[]);
        }
        pass.draw(0..3, 0..1);
    }

    #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
    pub(super) fn reserved_pixels(&self) -> u64 {
        let [w, h] = self.size;
        self.full_pixels() + self.quarter.len() as u64 * u64::from(w.div_ceil(4)) * u64::from(h.div_ceil(4))
    }
}
