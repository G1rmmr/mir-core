#[cfg(feature = "post-fx")]
use crate::effects::Graphics2D;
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
pub(crate) struct Filters {
    sampler: Sampler,
    layout: BindGroupLayout,
    extract: RenderPipeline,
    horizontal: RenderPipeline,
    vertical: RenderPipeline,
    composite: RenderPipeline,
    fxaa: RenderPipeline,
    authored: BTreeMap<PostEffect, RenderPipeline>,
    pub scene: Target,
    intermediate: Target,
    bloom: Option<[Target; 2]>,
    emission: Option<Target>,
    format: TextureFormat,
}
impl Target {
    pub(super) fn new(
        device: &Device,
        layout: &BindGroupLayout,
        sampler: &Sampler,
        w: u32,
        h: u32,
        format: TextureFormat,
    ) -> Target {
        let texture = device.create_texture(&TextureDescriptor {
            label: Some("2D filter texture"),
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
            ],
        });
        Target {
            texture,
            #[cfg(feature = "post-fx")]
            view,
            group,
        }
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
        let sampler = device.create_sampler(&SamplerDescriptor {
            min_filter: FilterMode::Linear,
            mag_filter: FilterMode::Linear,
            ..Default::default()
        });
        let shader = device.create_shader_module(ShaderModuleDescriptor {
            label: Some("2D lighting and post"),
            source: ShaderSource::Wgsl(POST_SHADER.into()),
        });
        let pipeline_layout = device.create_pipeline_layout(&PipelineLayoutDescriptor {
            label: Some("Filters"),
            bind_group_layouts: &[layout, layout],
            push_constant_ranges: &[],
        });
        let pipeline = |name: &str| {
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
                    targets: &[Some(config.format.into())],
                }),
                multiview: None,
                cache: None,
            })
        };
        let full = || {
            Target::new(
                device,
                layout,
                &sampler,
                config.width,
                config.height,
                config.format,
            )
        };
        Self {
            scene: full(),
            intermediate: full(),
            bloom: None,
            emission: None,
            extract: pipeline("extract"),
            horizontal: pipeline("horizontal"),
            vertical: pipeline("vertical"),
            composite: pipeline("composite"),
            fxaa: pipeline("fxaa"),
            authored: BTreeMap::new(),
            layout: layout.clone(),
            sampler,
            format: config.format,
        }
    }
    pub(crate) fn emission_target(&mut self, device: &Device) -> TextureView {
        self.emission
            .get_or_insert_with(|| {
                Target::new(
                    device,
                    &self.layout,
                    &self.sampler,
                    self.scene.texture.width(),
                    self.scene.texture.height(),
                    self.format,
                )
            })
            .view
            .clone()
    }

    pub(crate) fn prepare_authored(&mut self, device: &Device, effects: &[PostEffect]) {
        for effect in effects {
            if self.authored.contains_key(effect) {
                continue;
            }
            let code = format!(
                "{}\n
                fn sample_previous(uv: vec2<f32>) -> vec4<f32> {{
                    return textureSampleLevel(source, linear_sampler, uv, 0.0);
                }}
                {}\n@fragment fn authored(input: Vertex) -> @location(0) vec4<f32> {{
                    return clamp(post_effect(sample_previous(input.uv), input.uv), vec4<f32>(0.0), vec4<f32>(1.0));
                }}",
                include_str!("fullscreen.wgsl"),
                effect.wgsl()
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
    }

    pub fn apply(
        &mut self,
        device: &Device,
        encoder: &mut CommandEncoder,
        output: &TextureView,
        flags: Graphics2D,
        authored: &[PostEffect],
    ) {
        let mut render = |name: &'static str,
                          pipeline: &RenderPipeline,
                          source: &Target,
                          extra: &Target,
                          out: &TextureView| {
            let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
                label: Some(name),
                color_attachments: &[Some(RenderPassColorAttachment {
                    view: out,
                    resolve_target: None,
                    ops: Operations {
                        load: LoadOp::Clear(Color::BLACK),
                        store: StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &source.group, &[]);
            pass.set_bind_group(1, &extra.group, &[]);
            pass.draw(0..3, 0..1);
        };
        let mut source = &self.scene;
        if flags.bloom {
            let t = self.bloom.get_or_insert_with(|| {
                std::array::from_fn(|_| {
                    Target::new(
                        device,
                        &self.layout,
                        &self.sampler,
                        self.scene.texture.width().div_ceil(4),
                        self.scene.texture.height().div_ceil(4),
                        self.format,
                    )
                })
            });
            let emission = self.emission.as_ref().unwrap();
            render(
                "Downsample visible emitters",
                &self.extract,
                emission,
                emission,
                &t[0].view,
            );
            render(
                "Horizontal blur",
                &self.horizontal,
                &t[0],
                &t[0],
                &t[1].view,
            );
            render("Vertical blur", &self.vertical, &t[1], &t[1], &t[0].view);
            render(
                "Add bloom",
                &self.composite,
                source,
                &t[0],
                if flags.aa || !authored.is_empty() {
                    &self.intermediate.view
                } else {
                    output
                },
            );
            source = &self.intermediate;
        }
        if flags.aa {
            let next = if flags.bloom { &self.scene } else { &self.intermediate };
            render(
                "FXAA", &self.fxaa, source, source,
                if authored.is_empty() { output } else { &next.view },
            );
            source = next;
        }
        for (index, effect) in authored.iter().enumerate() {
            let next = if std::ptr::eq(source, &self.scene) {
                &self.intermediate
            } else {
                &self.scene
            };
            render(
                "Authored post effect", &self.authored[effect], source, source,
                if index + 1 == authored.len() { output } else { &next.view },
            );
            source = next;
        }
    }
}
