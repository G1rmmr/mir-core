//! A static secondary camera and foreground particles on the primary camera.
//! The GPU remains authoritative for the base image, post effects and monitor.
use super::{Mat4, Renderer, Scene, View, axis_aligned, blend::Blend, clipped_edge, grid::Grid};
use crate::BlendMode;
use wgpu::{Queue, Texture};

pub(in crate::render) struct Overlay {
    view: View,
    scene: Scene,
    owner: usize,
    primary: Mat4,
    secondary: Mat4,
    inset: [u32; 4],
    samples: Grid,
    blend: Blend,
    background: Vec<u8>,
    composed: Vec<u8>,
    previous: Vec<u8>,
    output: Texture,
    published: bool,
    pixels: Vec<u8>,
    stats: crate::render::FrameStats,
    size: [usize; 2],
    textures: Vec<(uuid::Uuid, wgpu::BindGroup)>,
}

impl Overlay {
    pub(in crate::render) fn prepare(
        renderer: &Renderer,
        scene: &Scene,
        view: &View,
        primary_image: &Texture,
        secondary_image: &Texture,
        prior: &Texture,
    ) -> Result<Option<Self>, String> {
        let (w, h) = (renderer.config.width, renderer.config.height);
        let mut overlays = view.overlays.iter().flatten();
        let Some(overlay) = overlays.next() else {
            return Ok(None);
        };
        let primary = view.matrix_for_size(w, h);
        let secondary = overlay.view().matrix_for_size(w, h);
        if w > 2048
            || h > 2048
            || overlays.next().is_some()
            || !view.effects.is_neutral()
            || view.mode != "2d"
            || !axis_aligned(primary)
            || !axis_aligned(secondary)
            || view.frame_2d(w, h).clip != [0, 0, w, h]
            || !scene.particle_draws.is_empty()
            || !scene.tiles.is_empty()
            || !scene.graphics.disabled()
            || scene.monochrome_materials
            || !scene.post_process.is_empty()
            || scene.entities.len() > 64
            || renderer.textures.len() > 64
            || scene.entities.iter().any(|e| {
                e.parent.is_some()
                    || e.ui.is_some()
                    || e.water.is_some()
                    || e.draw_layer.is_some()
                    || e.scanlines
                    || e.film_grain
                    || e.visual.as_ref().is_some_and(|v| {
                        v.material_program.is_some()
                            || v.texture.is_some()
                            || v.viewport_texture.is_some_and(|id| id != overlay.camera_id)
                    })
            })
        {
            return Ok(None);
        }
        let mut emitters = scene
            .entities
            .iter()
            .enumerate()
            .filter(|(_, e)| e.emitter.is_some());
        let Some((owner, entity)) = emitters.next() else {
            return Ok(None);
        };
        let Some(visual) = entity.visual.as_ref() else {
            return Ok(None);
        };
        if emitters.next().is_some()
            || !view.shows_entity(entity)
            || entity.glow
            || entity.disc_material
            || visual.blend != BlendMode::Alpha
            || entity.transform.rotation != [0., 0., 0., 1.]
            || entity.transform.scale != [1.; 3]
            || entity.transform.position[2] < 0.
            || entity.transform.position[2] > 1.
            || scene.entities.iter().any(|e| {
                e.transform.position[2] > entity.transform.position[2] && e.visual.is_some()
            })
        {
            return Ok(None);
        }
        // The monitor samples the previous secondary image. Only two equal
        // completed generations can be reused; never publish the clear image.
        if renderer.read_pixels(secondary_image, true)? != renderer.read_pixels(prior, true)? {
            return Ok(None);
        }
        let Some(blend) = Blend::prepare(renderer, scene, secondary, &[]) else {
            return Ok(None);
        };
        let background = renderer.read_pixels(primary_image, true)?;
        let full = renderer.pixels_bgra()?;
        let inset = overlay.view().frame_2d(w, h).clip;
        let [x, y, width, height] = inset.map(|v| v as usize);
        let mut composed = Vec::with_capacity(4 * width * height);
        // Composition must preserve every primary pixel outside the inset.
        for (line, (base, row)) in background
            .chunks_exact(w as usize * 4)
            .zip(full.chunks_exact(w as usize * 4))
            .enumerate()
        {
            if (y..y + height).contains(&line) {
                let end = 4 * (x + width);
                if base[..4 * x] != row[..4 * x] || base[end..] != row[end..] {
                    return Ok(None);
                }
                composed.extend_from_slice(&row[4 * x..end]);
            } else if base != row {
                return Ok(None);
            }
        }
        let output = Renderer::named_target(&renderer.device, &renderer.config, "MIR moving plane");
        Ok(Some(Self {
            view: view.clone(),
            scene: scene.clone(),
            owner,
            primary,
            secondary,
            inset,
            samples: Grid::measure(renderer, w as usize, h as usize),
            blend,
            output,
            published: false,
            previous: background.clone(),
            pixels: background.clone(),
            background,
            composed,
            stats: renderer.frame_stats,
            size: [w as usize, h as usize],
            textures: renderer
                .textures
                .iter()
                .map(|(id, t)| (*id, t.bind_group.clone()))
                .collect(),
        }))
    }

    pub(in crate::render) fn draw(
        &mut self,
        scene: &Scene,
        view: &View,
        queue: &Queue,
        textures: &std::collections::BTreeMap<uuid::Uuid, super::super::GpuTexture>,
    ) -> Option<(crate::render::FrameStats, Texture)> {
        let [w, h] = self.size;
        if scene.id != self.scene.id
            || scene.entities != self.scene.entities
            || scene.graphics != self.scene.graphics
            || scene.smooth_sprites != self.scene.smooth_sprites
            || scene.monochrome_materials
            || !scene.tiles.is_empty()
            || !scene.post_process.is_empty()
            || scene.layers != self.scene.layers
            || view.mode != self.view.mode
            || view.grid != self.view.grid
            || view.camera_id != self.view.camera_id
            || view.framing != self.view.framing
            || view.overlays != self.view.overlays
            || !view.effects.is_neutral()
            || view.parallax_delta != self.view.parallax_delta
            || view.matrix_for_size(w as u32, h as u32) != self.primary
            || scene.particle_draws.len() > 1024
            || textures.len() != self.textures.len()
            || self
                .textures
                .iter()
                .any(|(id, b)| textures.get(id).is_none_or(|t| t.bind_group != *b))
        {
            return None;
        }
        let owner = &scene.entities[self.owner];
        let visual = owner.visual.as_ref()?;
        let mut budget = w * h;
        let mut count = 0;
        self.pixels.copy_from_slice(&self.background);
        for particle in &scene.particle_draws {
            if particle.owner != owner.id {
                return None;
            }
            let color = std::array::from_fn(|i| visual.color[i] * particle.color[i]);
            if color[3] == 0. || particle.size == 0. {
                continue;
            }
            let index = self.blend.index(color)?;
            let [x, y, _] = owner.transform.position;
            let x = x + particle.offset[0];
            let y = y + particle.offset[1];
            let dx = visual.size[0] * particle.size * 0.5;
            let dy = visual.size[1] * particle.size * 0.5;
            if !(dx > 0. && dy > 0.) {
                return None;
            }
            let s = self.secondary;
            // No particles may contribute to the secondary view or its blur.
            if !((x + dx) * s.x_axis.x + s.w_axis.x < -1.001
                || (x - dx) * s.x_axis.x + s.w_axis.x > 1.001
                || (y + dy) * s.y_axis.y + s.w_axis.y < -1.001
                || (y - dy) * s.y_axis.y + s.w_axis.y > 1.001)
            {
                return None;
            }
            let m = self.primary;
            let px = |v| clipped_edge(&self.samples, 0, v, m.x_axis.x, m.w_axis.x, w);
            let py = |v| clipped_edge(&self.samples, 1, v, -m.y_axis.y, -m.w_axis.y, h);
            let (l, r, t, b) = (px(x - dx)?, px(x + dx)?, py(y + dy)?, py(y - dy)?);
            count += 1;
            if l >= r || t >= b {
                continue;
            }
            budget = budget.checked_sub((r - l) * (b - t))?;
            for line in t..b {
                if !self.blend.paint(
                    index,
                    &mut self.pixels[4 * (line * w + l)..4 * (line * w + r)],
                ) {
                    return None;
                }
            }
        }

        // Keep the latest primary readable if a later frame exits this path.
        self.previous.copy_from_slice(&self.pixels);
        self.published = true;
        let [x, y, width, height] = self.inset.map(|v| v as usize);
        for line in y..y + height {
            let row = 4 * (line * w + x)..4 * (line * w + x + width);
            let start = 4 * (line - y) * width;
            self.pixels[row].copy_from_slice(&self.composed[start..start + 4 * width]);
        }
        Self::upload(queue, &self.output, &self.pixels);
        let mut stats = self.stats;
        stats.quads += count * 2;
        Some((stats, self.output.clone()))
    }

    // Only a subsequent GPU draw can sample this camera. Delay its upload
    // until that draw, retaining the last successful image across misses.
    pub(in crate::render) fn publish(&self, queue: &Queue, primary: &Texture) {
        if self.published {
            Self::upload(queue, primary, &self.previous);
        }
    }

    fn upload(queue: &Queue, texture: &Texture, pixels: &[u8]) {
        queue.write_texture(
            texture.as_image_copy(),
            pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(texture.width() * 4),
                rows_per_image: None,
            },
            texture.size(),
        );
    }
}
