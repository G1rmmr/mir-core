//! Reuse the GPU's exact HUD blend only over the same background pixels.
use super::super::{TextureSource, control_texture::ControlTextures};
use super::{DrawList, DrawStyle, Mat4, Quad, Renderer, Scene, View};
use std::collections::BTreeMap;
use uuid::Uuid;

struct Control {
    style: DrawStyle,
    binding: wgpu::BindGroup,
    quad: Quad,
    bounds: [usize; 4],
    pixels: Vec<u8>,
    underlay: Vec<u8>,
    over_white: Vec<u8>,
}

pub(super) struct Hud(Vec<Control>);

impl Hud {
    pub(super) fn prepare(
        renderer: &mut Renderer,
        scene: &Scene,
        view: &View,
        camera: Mat4,
        entities: &[crate::Entity],
        dynamic: bool,
    ) -> Result<Option<Self>, String> {
        let Some(mut hud) = Self::capture(renderer, scene, view, camera, entities.iter().cloned())?
        else {
            return Ok(None);
        };
        // A moving white sprite can pass under a scripted caption. Sample
        // that blend on the device too, keeping the exact binding and quad.
        if dynamic
            && entities.len() == 1
            && hud.0.len() == 1
            && scene
                .entities
                .iter()
                .any(|e| e.visual.as_ref().is_some_and(|v| v.color == [1.; 4]) && e.ui.is_none())
        {
            let mut solid = scene.clone();
            solid.entities.clear();
            solid.tiles.clear();
            solid.particle_draws.clear();
            solid.entities.push(crate::Entity::sprite(
                "HUD underlay",
                [
                    -camera.w_axis.x / camera.x_axis.x,
                    -camera.w_axis.y / camera.y_axis.y,
                    0.,
                ],
                [2.1 / camera.x_axis.x, 2.1 / camera.y_axis.y, 1.],
                [1.; 4],
            ));
            if let Some(mut probe) =
                Self::capture(renderer, &solid, view, camera, entities.iter().cloned())?
                && probe.0.len() == 1
                && let Some(white) = probe.0.pop()
                && white.binding == hud.0[0].binding
                && white.style == hud.0[0].style
                && bytemuck::bytes_of(&white.quad) == bytemuck::bytes_of(&hud.0[0].quad)
                && white.underlay.iter().all(|v| *v == 255)
            {
                hud.0[0].over_white = white.pixels;
            }
        }
        Ok(Some(hud))
    }

    fn capture(
        renderer: &mut Renderer,
        scene: &Scene,
        view: &View,
        camera: Mat4,
        entities: impl Iterator<Item = crate::Entity>,
    ) -> Result<Option<Self>, String> {
        let mut entities = entities.peekable();
        // Removing a control from the capture must not orphan children.
        if entities.peek().is_none() {
            return Ok(None);
        }
        let mut controls = scene.entities.iter().filter(|e| e.ui.is_some());
        if controls.clone().take(9).count() > 8
            || controls.any(|control| scene.entities.iter().any(|e| e.parent == Some(control.id)))
        {
            return Ok(None);
        }
        // Capture both sides of the blend. A translucent glyph must never
        // be copied onto different world pixels, even with the same caption.
        let mut base = scene.clone();
        base.entities.retain(|e| e.ui.is_none());
        renderer.render(&base, view, None)?;
        let underlay = renderer.pixels_bgra()?;
        base.entities.extend(entities);
        renderer.render(&base, view, None)?;
        let width = renderer.config.width as usize;
        let height = renderer.config.height as usize;
        let mut controls = Vec::new();
        let mut remaining = width * height / 2;
        for (range, style) in &renderer.draw.batches {
            if *style == DrawStyle::default() || style.texture == Some(TextureSource::LightDepth) {
                continue;
            }
            let Some(TextureSource::Control(id)) = style.texture else {
                return Ok(None);
            };
            if range.len() != 1 || style.material.is_some() {
                return Ok(None);
            }
            let Some(&quad) = renderer.uploaded_quads.get(range.start as usize) else {
                return Ok(None);
            };
            let mut bounds = [width, height, 0, 0];
            for [x, y, z] in quad.corners {
                let clip = camera * glam::Vec4::new(x, y, z, 1.);
                if !clip.is_finite() || clip.w != 1. {
                    return Ok(None);
                }
                let x = (clip.x + 1.) * 0.5 * width as f32;
                let y = (1. - clip.y) * 0.5 * height as f32;
                bounds[0] = bounds[0].min((x.floor() - 1.) as usize);
                bounds[1] = bounds[1].min((y.floor() - 1.) as usize);
                bounds[2] = bounds[2].max(((x.ceil() + 1.) as usize).min(width));
                bounds[3] = bounds[3].max(((y.ceil() + 1.) as usize).min(height));
            }
            let [l, t, r, b] = bounds;
            if l >= r || t >= b || (r - l) * (b - t) > remaining {
                return Ok(None);
            }
            remaining -= (r - l) * (b - t);
            let Some(texture) = renderer.controls.get(&id) else {
                return Ok(None);
            };
            controls.push(Control {
                style: *style,
                binding: texture.active().bind_group.clone(),
                quad,
                bounds,
                over_white: Vec::new(),
                underlay: Vec::with_capacity(4 * (r - l) * (b - t)),
                pixels: Vec::with_capacity(4 * (r - l) * (b - t)),
            });
        }
        if controls.is_empty() {
            return Ok(None);
        }
        let pixels = renderer.pixels_bgra()?;
        for control in &mut controls {
            let [l, t, r, b] = control.bounds;
            for y in t..b {
                control
                    .underlay
                    .extend_from_slice(&underlay[4 * (y * width + l)..4 * (y * width + r)]);
                control
                    .pixels
                    .extend_from_slice(&pixels[4 * (y * width + l)..4 * (y * width + r)]);
            }
        }
        Ok(Some(Self(controls)))
    }

    pub(super) fn matches(
        &self,
        list: &DrawList,
        textures: &BTreeMap<Uuid, ControlTextures>,
    ) -> bool {
        let mut expected = self.0.iter();
        for (range, style) in &list.batches {
            if *style == DrawStyle::default() || style.texture == Some(TextureSource::LightDepth) {
                continue;
            }
            let Some(TextureSource::Control(id)) = style.texture else {
                return false;
            };
            let Some(control) = expected.next() else {
                return false;
            };
            if range.len() != 1
                || *style != control.style
                || textures
                    .get(&id)
                    .is_none_or(|t| t.active().bind_group != control.binding)
                || bytemuck::bytes_of(&list.quads[range.start as usize])
                    != bytemuck::bytes_of(&control.quad)
            {
                return false;
            }
        }
        expected.next().is_none()
    }

    pub(super) fn restore(&self, dst: &mut [u8], width: usize) {
        self.copy_rows(dst, width, |control| &control.underlay);
    }

    pub(super) fn paint(&self, dst: &mut [u8], width: usize) -> bool {
        if let [control] = self.0.as_slice()
            && !control.over_white.is_empty()
        {
            // The caller discards all scratch pixels if any sample misses.
            let [l, t, r, b] = control.bounds;
            for y in t..b {
                let row = &mut dst[4 * (y * width + l)..4 * (y * width + r)];
                for (x, pixel) in row.chunks_exact_mut(4).enumerate() {
                    let i = 4 * ((y - t) * (r - l) + x);
                    let source = if *pixel == control.underlay[i..i + 4] {
                        &control.pixels
                    } else if pixel == [255; 4] {
                        &control.over_white
                    } else {
                        return false;
                    };
                    pixel.copy_from_slice(&source[i..i + 4]);
                }
            }
            return true;
        }
        // Compare all regions before writing any, since controls may overlap.
        for control in &self.0 {
            let [l, t, r, b] = control.bounds;
            for (y, row) in (t..b).zip(control.underlay.chunks_exact(4 * (r - l))) {
                if &dst[4 * (y * width + l)..4 * (y * width + r)] != row {
                    return false;
                }
            }
        }
        self.copy_rows(dst, width, |control| &control.pixels);
        true
    }

    fn copy_rows(&self, dst: &mut [u8], width: usize, source: impl Fn(&Control) -> &[u8]) {
        for control in &self.0 {
            let [l, t, r, b] = control.bounds;
            for (y, row) in (t..b).zip(source(control).chunks_exact(4 * (r - l))) {
                dst[4 * (y * width + l)..4 * (y * width + r)].copy_from_slice(row);
            }
        }
    }
}
