use wgpu::*;

const DOWNSAMPLE_FRAGMENT: &str = "@fragment fn downsample(v:Vertex)->@location(0) vec4<f32>{return vec4<f32>(sample_at(v.uv),1.);}";

#[cfg(test)]
pub(super) const DOWNSAMPLE_SHADER: &str = concat!(
    include_str!("fullscreen.wgsl"),
    "@fragment fn downsample(v:Vertex)->@location(0) vec4<f32>{return vec4<f32>(sample_at(v.uv),1.);}",
);

/// The base level holds sharp underwater scenery. Rough reflections sample coarser levels.
pub(super) struct Reflection {
    pub levels: Vec<(TextureView, BindGroup)>,
    pub sampled: BindGroup,
    downsample: RenderPipeline,
    sampler: Sampler,
}
impl Reflection {
    pub fn new(device: &Device, config: &SurfaceConfiguration, layout: &BindGroupLayout) -> Self {
        let sampler = device.create_sampler(&SamplerDescriptor {
            min_filter: FilterMode::Linear,
            mag_filter: FilterMode::Linear,
            mipmap_filter: FilterMode::Linear,
            ..Default::default()
        });
        let (levels, sampled) = Self::targets(device, config, layout, &sampler);
        let downsample = Self::compile_downsample(device, layout, config.format, super::FULLSCREEN_SHADER);
        Self {
            levels,
            sampled,
            downsample,
            sampler,
        }
    }

    pub(super) fn resize(&mut self, device: &Device, config: &SurfaceConfiguration, layout: &BindGroupLayout) {
        (self.levels, self.sampled) = Self::targets(device, config, layout, &self.sampler);
    }

    fn targets(
        device: &Device,
        config: &SurfaceConfiguration,
        layout: &BindGroupLayout,
        sampler: &Sampler,
    ) -> (Vec<(TextureView, BindGroup)>, BindGroup) {
        let count = (config.width.max(config.height).ilog2() + 1).min(7);
        let texture = device.create_texture(&TextureDescriptor {
            label: Some("Water scene radiance"),
            size: Extent3d {
                width: config.width,
                height: config.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: count,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format: config.format,
            usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let bind = |view: &TextureView| {
            device.create_bind_group(&BindGroupDescriptor {
                label: Some("Water radiance input"),
                layout,
                entries: &[
                    BindGroupEntry {
                        binding: 0,
                        resource: BindingResource::TextureView(view),
                    },
                    BindGroupEntry {
                        binding: 1,
                        resource: BindingResource::Sampler(sampler),
                    },
                    BindGroupEntry {
                        binding: 2,
                        resource: BindingResource::TextureView(view),
                    },
                    BindGroupEntry {
                        binding: 3,
                        resource: BindingResource::TextureView(view),
                    },
                    BindGroupEntry {
                        binding: 4,
                        resource: BindingResource::TextureView(view),
                    },
                    BindGroupEntry {
                        binding: 5,
                        resource: BindingResource::TextureView(view),
                    },
                ],
            })
        };
        let sampled = bind(&texture.create_view(&Default::default()));
        let levels = (0..count)
            .map(|level| {
                let view = texture.create_view(&TextureViewDescriptor {
                    base_mip_level: level,
                    mip_level_count: Some(1),
                    ..Default::default()
                });
                let group = bind(&view);
                (view, group)
            })
            .collect();
        (levels, sampled)
    }
    pub(super) fn compile_downsample(device: &Device, layout: &BindGroupLayout, format: TextureFormat, fullscreen: &str) -> RenderPipeline {
        let shader = device.create_shader_module(ShaderModuleDescriptor {
            label: Some("Water downsample"),
            source: ShaderSource::Wgsl(format!("{fullscreen}\n{DOWNSAMPLE_FRAGMENT}").into()),
        });
        let pipeline_layout = device.create_pipeline_layout(&PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[layout],
            push_constant_ranges: &[],
        });
        device.create_render_pipeline(&RenderPipelineDescriptor {
            label: Some("Filter water radiance"),
            layout: Some(&pipeline_layout),
            vertex: VertexState {
                module: &shader,
                entry_point: Some("vs"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(FragmentState {
                module: &shader,
                entry_point: Some("downsample"),
                targets: &[Some(format.into())],
                compilation_options: Default::default(),
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview: None,
            cache: None,
        })
    }

    #[cfg(all(feature = "shader-hot-reload", not(target_arch = "wasm32")))]
    pub(super) fn replace_downsample(&mut self, pipeline: RenderPipeline) {
        self.downsample = pipeline;
    }

    pub fn encode_mip(
        &self,
        index: u8,
        encoder: &mut CommandEncoder,
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
        pass_batch: Option<&super::profiling::PassBatch>,
    ) {
        let index = usize::from(index);
        let pair = &self.levels[index - 1..=index];
        let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
            label: Some("Water roughness mip"),
            color_attachments: &[Some(RenderPassColorAttachment {
                view: &pair[1].0,
                resolve_target: None,
                ops: Operations {
                    load: LoadOp::Clear(Color::BLACK),
                    store: StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: pass_timestamps!(pass_batch, "Water roughness mip", None),
            occlusion_query_set: None,
        });
        pass.set_pipeline(&self.downsample);
        pass.set_bind_group(0, &pair[0].1, &[]);
        pass.draw(0..3, 0..1);
    }
}
