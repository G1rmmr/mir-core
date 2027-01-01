//! Cache the device's actual sRGB blend for a repeated translucent solid.
//! A lookup miss must discard the whole scratch image, including earlier spans.
use super::{Mat4, Renderer, Scene, View};

pub(super) struct Blend {
    pub color: [f32; 4],
    pairs: Vec<([u8; 4], [u8; 4])>,
}

impl Blend {
    pub fn prepare(
        renderer: &mut Renderer,
        scene: &Scene,
        base: &mut Scene,
        view: &View,
        m: Mat4,
        background: &[u8],
    ) -> Result<Option<Self>, String> {
        let Some(color) = scene.entities.iter().find_map(|e| {
            let v = e.visual.as_ref()?;
            (e.ui.is_none()
                && v.blend == crate::BlendMode::Alpha
                && v.texture.is_none()
                && v.color[3] > 0.
                && v.color[3] < 1.
                && v.color.iter().all(|v| (0.0..=1.).contains(v)))
            .then_some(v.color)
        }) else {
            return Ok(None);
        };
        if !(0.01..0.99).contains(&m.w_axis.z)
            || m.w_axis.x != 0.
            || m.w_axis.y != 0.
            || m.x_axis.x < 0.001
            || m.y_axis.y < 0.001
        {
            return Ok(None);
        }
        let mut pairs = Vec::new();
        let mut previous = None;
        // Measure one layer and one overlap. The same input must produce
        // identical bytes everywhere, including on grid lines.
        for _ in 0..2 {
            base.entities.push(crate::Entity::sprite(
                "Blend swatch",
                [0.; 3],
                [2.1 / m.x_axis.x, 2.1 / m.y_axis.y, 1.],
                color,
            ));
            renderer.offscreen_draw = None;
            renderer.render(base, view, None)?;
            if renderer.offscreen_draw.take().is_none() {
                return Ok(None);
            }
            let image = renderer.pixels_bgra()?;
            let before = previous.as_deref().unwrap_or(background);
            let mut last = None;
            for (a, b) in before.chunks_exact(4).zip(image.chunks_exact(4)) {
                let pair: ([u8; 4], [u8; 4]) = (a.try_into().unwrap(), b.try_into().unwrap());
                if last == Some(pair) {
                    continue;
                }
                last = Some(pair);
                if let Some((_, out)) = pairs.iter().find(|(input, _)| *input == pair.0) {
                    if *out != pair.1 {
                        return Ok(None);
                    }
                } else if pairs.len() < 32 {
                    pairs.push(pair)
                } else {
                    return Ok(None);
                }
            }
            previous = Some(image);
        }
        Ok(Some(Self { color, pairs }))
    }
    pub fn paint(&self, row: &mut [u8]) -> bool {
        for pixel in row.chunks_exact_mut(4) {
            let Some((_, out)) = self.pairs.iter().find(|(input, _)| pixel == input) else {
                return false;
            };
            pixel.copy_from_slice(out);
        }
        true
    }
}
