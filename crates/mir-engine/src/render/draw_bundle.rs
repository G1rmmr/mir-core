//! Cache draw commands independently from the camera, lamp and vertex buffer contents.
use std::ops::Range;
use wgpu::{BindGroup, Buffer, Device, RenderBundle, RenderPass, RenderPipeline, TextureFormat};

#[derive(Clone, PartialEq)]
struct Draw {
    pipeline: RenderPipeline,
    texture: BindGroup,
    range: Range<u32>,
    indirect_offset: Option<u64>,
}

#[derive(Clone, PartialEq)]
pub(super) struct Bindings {
    pub camera: BindGroup,
    pub lighting: Option<(BindGroup, BindGroup)>,
    /// The quad instances every draw reads.
    pub quads: Buffer,
    pub indirect: Option<Buffer>,
    pub format: TextureFormat,
    pub emission: bool,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Compilation {
    #[default]
    Adaptive,
    Preload,
    /// Reuses preloaded bundles and records other draw lists directly into the pass.
    Resident,
}

#[derive(Default)]
pub(super) struct DrawBundle {
    bindings: Option<Bindings>,
    draws: Vec<Draw>,
    pending: Vec<Draw>,
    bundle: Option<RenderBundle>,
    resident: Vec<(Bindings, Vec<Draw>, RenderBundle)>,
}

impl DrawBundle {
    #[cfg(all(test, feature = "zero-alloc", not(target_arch = "wasm32")))]
    pub(super) fn has_compiled_bundle(&self) -> bool {
        self.bundle.is_some()
    }

    pub(crate) fn prepare_package(&mut self, count: usize) {
        self.clear();
        self.resident.clear();
        self.draws.reserve(count.saturating_sub(self.draws.len()));
        self.pending
            .reserve(count.saturating_sub(self.pending.len()));
    }

    #[cfg(all(feature = "shader-hot-reload", not(target_arch = "wasm32")))]
    pub(super) fn invalidate_shaders(&mut self) {
        self.clear();
        self.resident.clear();
    }

    pub fn clear(&mut self) {
        self.draws.clear();
        self.pending.clear();
        self.bindings = None;
        self.bundle = None;
    }

    pub(super) fn retire_textures(&mut self, groups: &[BindGroup]) {
        let uses_group = |draw: &Draw| groups.contains(&draw.texture);
        self.resident.retain(|(_, draws, _)| !draws.iter().any(uses_group));
        if self.draws.iter().chain(&self.pending).any(uses_group) {
            self.clear();
        }
    }

    pub(super) fn texture_changes(&self) -> u32 {
        u32::from(!self.draws.is_empty())
            + self.draws.windows(2).filter(|pair| pair[0].texture != pair[1].texture).count() as u32
    }

    pub fn push(&mut self, pipeline: &RenderPipeline, texture: &BindGroup, range: Range<u32>) {
        self.push_with_args(pipeline, texture, range, None);
    }

    pub fn push_with_args(
        &mut self,
        pipeline: &RenderPipeline,
        texture: &BindGroup,
        range: Range<u32>,
        indirect_offset: Option<u64>,
    ) {
        self.pending.push(Draw {
            pipeline: pipeline.clone(),
            texture: texture.clone(),
            range,
            indirect_offset,
        });
    }

    pub fn prepare(&mut self, device: &Device, bindings: Bindings, mode: Compilation) {
        let changed = self.bindings.as_ref() != Some(&bindings) || self.draws != self.pending;
        if changed {
            std::mem::swap(&mut self.draws, &mut self.pending);
            self.bundle = self
                .resident
                .iter()
                .find(|(base, draws, _)| base == &bindings && draws == &self.draws)
                .map(|(_, _, bundle)| bundle.clone());
        }
        if self.bundle.is_none()
            && !self.draws.is_empty()
            && (mode == Compilation::Preload || (mode == Compilation::Adaptive && !changed))
        {
            let formats = [Some(bindings.format); 2];
            let mut encoder =
                device.create_render_bundle_encoder(&wgpu::RenderBundleEncoderDescriptor {
                    label: Some("MIR cached draws"),
                    color_formats: &formats[..1 + usize::from(bindings.emission)],
                    depth_stencil: Some(wgpu::RenderBundleDepthStencil {
                        format: TextureFormat::Depth32Float,
                        depth_read_only: false,
                        stencil_read_only: true,
                    }),
                    sample_count: 1,
                    multiview: None,
                });
            Self::record(&bindings, &self.draws, &mut encoder);
            let bundle = encoder.finish(&wgpu::RenderBundleDescriptor::default());
            if mode == Compilation::Preload {
                self.resident
                    .push((bindings.clone(), self.draws.clone(), bundle.clone()));
            }
            self.bundle = Some(bundle);
        }
        self.bindings = Some(bindings);
        self.pending.clear();
    }

    pub fn draw<'a>(&'a self, pass: &mut RenderPass<'a>) {
        if let Some(bundle) = &self.bundle {
            pass.execute_bundles(std::iter::once(bundle));
        } else if let Some(bindings) = &self.bindings {
            Self::record(bindings, &self.draws, pass);
        }
    }

    fn record<'a>(
        bindings: &'a Bindings,
        draws: &'a [Draw],
        encoder: &mut impl wgpu::util::RenderEncoder<'a>,
    ) {
        encoder.set_bind_group(0, Some(&bindings.camera), &[]);
        if let Some((lamps, transport)) = &bindings.lighting {
            encoder.set_bind_group(2, Some(lamps), &[]);
            encoder.set_bind_group(3, Some(transport), &[]);
        }
        if bindings.indirect.is_none() {
            encoder.set_vertex_buffer(0, bindings.quads.slice(..));
        }
        let mut previous = None;
        for draw in draws {
            if previous != Some(&draw.pipeline) {
                encoder.set_pipeline(&draw.pipeline);
                previous = Some(&draw.pipeline);
            }
            encoder.set_bind_group(1, Some(&draw.texture), &[]);
            // Six vertices make a quad's two triangles; the range counts quads.
            if let (Some(args), Some(offset)) = (&bindings.indirect, draw.indirect_offset) {
                let first = u64::from(draw.range.start) * super::visibility::STRIDE;
                let end = u64::from(draw.range.end) * super::visibility::STRIDE;
                encoder.set_vertex_buffer(0, bindings.quads.slice(first..end));
                encoder.draw_indirect(args, offset);
            } else {
                encoder.draw(0..6, draw.range.clone());
            }
        }
    }
}
