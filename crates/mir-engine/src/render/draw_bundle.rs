//! Cache draw commands independently from the camera, lamp and vertex buffer contents.
use std::ops::Range;
use wgpu::{BindGroup, Buffer, Device, RenderBundle, RenderPass, RenderPipeline, TextureFormat};

#[derive(Clone, PartialEq)]
struct Draw {
    pipeline: RenderPipeline,
    texture: BindGroup,
    range: Range<u32>,
}

#[derive(Clone, PartialEq)]
pub(super) struct Bindings {
    pub camera: BindGroup,
    pub lighting: Option<(BindGroup, BindGroup)>,
    /// The quad instances every draw reads.
    pub quads: Buffer,
    pub format: TextureFormat,
    pub emission: bool,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Compilation {
    #[default]
    Adaptive,
    Preload,
    #[cfg(not(target_arch = "wasm32"))]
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
    pub(crate) fn prepare_package(&mut self, count: usize) {
        self.clear();
        self.resident.clear();
        self.draws.reserve(count.saturating_sub(self.draws.len()));
        self.pending
            .reserve(count.saturating_sub(self.pending.len()));
    }

    pub fn clear(&mut self) {
        self.draws.clear();
        self.pending.clear();
        self.bindings = None;
        self.bundle = None;
    }

    pub fn push(&mut self, pipeline: &RenderPipeline, texture: &BindGroup, range: Range<u32>) {
        self.pending.push(Draw {
            pipeline: pipeline.clone(),
            texture: texture.clone(),
            range,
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
        encoder.set_vertex_buffer(0, bindings.quads.slice(..));
        let mut previous = None;
        for draw in draws {
            if previous != Some(&draw.pipeline) {
                encoder.set_pipeline(&draw.pipeline);
                previous = Some(&draw.pipeline);
            }
            encoder.set_bind_group(1, Some(&draw.texture), &[]);
            // Six vertices make a quad's two triangles; the range counts quads.
            encoder.draw(0..6, draw.range.clone());
        }
    }
}
