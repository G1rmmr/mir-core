//! Immutable texture tables for adjacent ordinary sprite batches.

use super::{
    DEFAULT_MATERIAL, DrawList, GpuTexture, MaterialPipelines, SpriteViews,
    draw_list::TextureSource, primitive_source,
};
use arrayvec::ArrayVec;
use std::{collections::BTreeMap, num::NonZeroU32};
use uuid::Uuid;
use wgpu::{BindGroup, Limits};

const MAX_SLOTS: usize = 64;
// Includes the regular sprite bindings, the light depth map and the transport layout.
const OTHER_TEXTURES: u32 = 12;
const FEATURES: wgpu::Features = wgpu::Features::TEXTURE_BINDING_ARRAY
    .union(wgpu::Features::SAMPLED_TEXTURE_AND_STORAGE_BUFFER_ARRAY_NON_UNIFORM_INDEXING);

#[cfg(test)]
mod tests;

pub(super) fn request(
    adapter: &wgpu::Adapter,
    limits: &mut Limits,
    features: &mut wgpu::Features,
) -> Option<usize> {
    let slots = capacity(adapter.features(), &adapter.limits())?;
    *features |= FEATURES;
    limits.max_sampled_textures_per_shader_stage = limits
        .max_sampled_textures_per_shader_stage
        .max(slots as u32 + OTHER_TEXTURES);
    Some(slots)
}

fn capacity(features: wgpu::Features, limits: &Limits) -> Option<usize> {
    let slots = limits
        .max_sampled_textures_per_shader_stage
        .saturating_sub(OTHER_TEXTURES)
        .min(MAX_SLOTS as u32);
    (features.contains(FEATURES)
        && limits.max_bindings_per_bind_group >= 7
        && limits.max_non_sampler_bindings >= slots + OTHER_TEXTURES + 2
        && slots >= 3)
        .then_some(slots as usize)
}

fn source(views: SpriteViews) -> String {
    // Only the ordinary sprite entry points use this variant. Retain the original
    // sampling, atlas coordinates and shading for the selected view.
    primitive_source(DEFAULT_MATERIAL, views)
        .replacen(
            "fn shade(in: Output)",
            "@group(1) @binding(6) var sprite_table: binding_array<texture_2d<f32>>;\nfn shade(in: Output)",
            1,
        )
        .replacen("let size = vec2<f32>(textureDimensions(sprite_texture));", "let size = vec2<f32>(textureDimensions(sprite_table[u32(in.user_parameters.w)]));", 1)
        .replacen(
            "textureSample(sprite_texture, sprite_sampler, sample_uv)",
            "textureSample(sprite_table[u32(in.user_parameters.w)], sprite_sampler, sample_uv)",
            1,
        )
}

pub(super) struct Bindless {
    slots: usize,
    layout: wgpu::BindGroupLayout,
    pub pipelines: MaterialPipelines,
    table: Option<Table>,
    ids: ArrayVec<Uuid, MAX_SLOTS>,
    pages: usize,
}

struct Table {
    views: ArrayVec<wgpu::TextureView, MAX_SLOTS>,
    groups: [BindGroup; 2],
}

impl Bindless {
    pub(super) fn without_textures(&self) -> Self {
        Self {
            slots: self.slots,
            layout: self.layout.clone(),
            pipelines: self.pipelines.clone(),
            table: None,
            ids: ArrayVec::new(),
            pages: 0,
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn slots(&self) -> usize { self.slots }

    #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
    pub(super) fn over_capacity(&self, resident: usize) -> bool {
        resident >= self.slots
    }

    pub(super) fn new(
        device: &wgpu::Device,
        slots: usize,
        format: wgpu::TextureFormat,
        views: SpriteViews,
        camera: &wgpu::BindGroupLayout,
        lights: &wgpu::BindGroupLayout,
        transport: &wgpu::BindGroupLayout,
    ) -> Self {
        let texture = wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        };
        let entries = [
            texture,
            wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
            texture,
            texture,
            texture,
            texture,
            texture,
        ];
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("MIR sprite texture table"),
            entries: &std::array::from_fn::<_, 7, _>(|binding| wgpu::BindGroupLayoutEntry {
                binding: binding as u32,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: entries[binding],
                count: if binding == 6 {
                    NonZeroU32::new(slots as u32)
                } else {
                    None
                },
            }),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("MIR bindless sprite layout"),
            bind_group_layouts: &[camera, &layout, lights, transport],
            push_constant_ranges: &[],
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("MIR bindless sprites"),
            source: wgpu::ShaderSource::Wgsl(source(views).into()),
        });
        let pipelines = MaterialPipelines::new(device, &pipeline_layout, shader, format, 0b1111);
        Self {
            slots,
            layout,
            pipelines,
            table: None,
            ids: ArrayVec::new(),
            pages: 0,
        }
    }

    /// Returns the retired groups so preloaded render bundles can release them.
    /// Submitted command buffers retain their own references to the old generation.
    pub(super) fn prepare(
        &mut self,
        device: &wgpu::Device,
        pages: &[GpuTexture],
        textures: &BTreeMap<Uuid, GpuTexture>,
        white: &GpuTexture,
        samplers: [&wgpu::Sampler; 2],
    ) -> Option<[BindGroup; 2]> {
        let count = pages.len() + textures.len();
        if count < 2 || count >= self.slots {
            return self.table.take().map(|old| old.groups);
        }
        self.pages = pages.len();
        self.ids.clear();
        self.ids.extend(textures.keys().copied());
        let mut views: ArrayVec<_, MAX_SLOTS> = std::iter::once(&white.view)
            .chain(
                pages
                    .iter()
                    .chain(textures.values())
                    .map(|texture| &texture.view),
            )
            .collect();
        while views.len() < self.slots {
            views.push(&white.view);
        }
        if self
            .table
            .as_ref()
            .is_some_and(|table| table.views.iter().eq(views.iter().copied()))
        {
            return None;
        }
        let groups = samplers.map(|sampler| {
            let white_view = wgpu::BindingResource::TextureView(&white.view);
            let map = wgpu::BindingResource::TextureView(&white.parameter_view);
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("MIR immutable sprite table"),
                layout: &self.layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: white_view,
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: map.clone(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: map.clone(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 4,
                        resource: map.clone(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 5,
                        resource: map,
                    },
                    wgpu::BindGroupEntry {
                        binding: 6,
                        resource: wgpu::BindingResource::TextureViewArray(&views),
                    },
                ],
            })
        });
        self.table
            .replace(Table {
                views: views.into_iter().cloned().collect(),
                groups,
            })
            .map(|old| old.groups)
    }

    pub(super) fn group(&self, smooth: bool) -> &BindGroup {
        &self
            .table
            .as_ref()
            .expect("bindless draw requires a table")
            .groups[usize::from(smooth)]
    }

    pub(super) fn merge(&self, list: &mut DrawList) {
        if self.table.is_none() {
            return;
        }
        let mut written = 0;
        let mut first = 0;
        while first < list.batches.len() {
            let (mut range, mut style) = list.batches[first].clone();
            let mut next = first + 1;
            if let Some(slot) = self.slot(style) {
                while let Some((following, candidate)) = list.batches.get(next) {
                    if candidate.blend != style.blend
                        || following.start != range.end
                        || self.slot(*candidate).is_none()
                    {
                        break;
                    }
                    range.end = following.end;
                    next += 1;
                }
                // A single texture already gets one atlas draw. Preserve that path.
                if next > first + 1 {
                    for (source, original) in &list.batches[first..next] {
                        let slot = self.slot(*original).unwrap_or(slot);
                        for quad in &mut list.quads[source.start as usize..source.end as usize] {
                            // Stock materials ignore this parameter, and 05 copies the entire quad.
                            quad.user_parameters[3] = slot as f32;
                        }
                    }
                    style.texture = Some(TextureSource::Bindless);
                }
            }
            list.batches[written] = (range, style);
            written += 1;
            first = next;
        }
        list.batches.truncate(written);
    }

    fn slot(&self, style: super::DrawStyle) -> Option<usize> {
        if style.material.is_some() {
            return None;
        }
        match style.texture? {
            TextureSource::Page(page) if (page as usize) < self.pages => Some(1 + page as usize),
            TextureSource::Asset(id) => self
                .ids
                .binary_search(&id)
                .ok()
                .map(|slot| 1 + self.pages + slot),
            _ => None,
        }
    }
}
