//! Derived, immutable sprite data. All preparation happens outside frame submission.
use super::{Renderer, TextureBinding};
use crate::{
    texture::{self, DecodedTexture},
    vector_path::VectorPath,
};
use glam::{DVec2, Vec4};
use uuid::Uuid;

#[derive(Clone)]
pub(super) struct Filtered {
    pub bind: wgpu::BindGroup,
    pub bounds: Rects,
}

/// A path in the group's shared Cartesian coordinates. Colors are straight linear RGBA.
pub struct VectorLayer<'a> {
    /// Fill and stroke are evaluated together.
    pub path: &'a VectorPath,
    /// Unlit layer color, with each channel in 0..=1.
    pub color: [f32; 4],
}
/// Fixed, frame-independent sample positions per output pixel.
#[derive(Clone, Copy)]
pub enum JointSamples {
    /// A regular two by two grid.
    Four,
    /// Eight staggered positions for fine line work.
    Eight,
}
fn encode(v: f32) -> u8 {
    let s = if v <= 0.0031308 {
        12.92 * v
    } else {
        1.055 * v.powf(1. / 2.4) - 0.055
    };
    (s * 255.).round() as u8
}
fn pack(c: Vec4) -> [u8; 4] {
    if c.w == 0. {
        return [0; 4];
    }
    [
        encode(c.x),
        encode(c.y),
        encode(c.z),
        (c.w * 255.).round() as u8,
    ]
}

/// Bake a static source-over group, back to front. The view is `[left, bottom, right, top]`.
/// Each sample retains its own coverage until every layer is composited.
/// Returns straight sRGB for normal MIR PNG import. Bake only when the group changes.
pub fn rasterize_vector_group(
    layers: &[VectorLayer<'_>],
    size: [u32; 2],
    view: [f64; 4],
    samples: JointSamples,
) -> Result<DecodedTexture, String> {
    let [width, height] = size;
    let [l, b, r, t] = view;
    if size
        .iter()
        .any(|&v| v == 0 || v > texture::MAX_TEXTURE_SIDE)
        || layers.is_empty()
        || layers.len() > crate::vector_path::MAX_SCENE_PATHS
        || !(r > l && t > b && (r - l).is_finite() && (t - b).is_finite())
    {
        return Err("Invalid vector group dimensions or layer count".into());
    }
    let mut prepared = Vec::with_capacity(layers.len());
    for layer in layers {
        if layer.color.iter().any(|c| !(0.0..=1.0).contains(c)) {
            return Err("Invalid layer color".into());
        }
        let c = Vec4::from_array(layer.color);
        prepared.push((layer.path.geometry()?, (c * c.w).with_w(c.w)));
    }
    let offsets: &[[u8; 2]] = match samples {
        JointSamples::Four => &[[4, 4], [12, 4], [4, 12], [12, 12]],
        JointSamples::Eight => &[
            [9, 5],
            [7, 11],
            [13, 9],
            [5, 3],
            [3, 13],
            [1, 7],
            [11, 15],
            [15, 1],
        ],
    };
    let step = DVec2::new((r - l) / width as f64, (b - t) / height as f64);
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            let origin = DVec2::new(l, t) + DVec2::new(x as f64, y as f64) * step;
            let mut sum = Vec4::ZERO;
            for &[i, j] in offsets {
                let p = origin + step * DVec2::new(i as f64, j as f64) / 16.;
                let mut c = Vec4::ZERO;
                for &(g, color) in prepared.iter().rev() {
                    if g.hit(p) {
                        c += color * (1. - c.w);
                        if c.w >= 1. {
                            break;
                        }
                    }
                }
                sum += c;
            }
            let out = if sum.w > 0. {
                (sum / sum.w).with_w(sum.w / offsets.len() as f32)
            } else {
                sum
            };
            rgba.extend_from_slice(&pack(out));
        }
    }
    Ok(DecodedTexture {
        width,
        height,
        rgba,
    })
}

// The fine and half levels cover the shader's 1x to 4x filter footprint.
// Integrate with integer overlap weights so odd-sized inputs keep their final row/column.
fn prepare(img: &DecodedTexture) -> (Vec<u8>, Vec<u8>, [f32; 4]) {
    let (w, h) = (img.width as usize, img.height as usize);
    let (nw, nh) = ((w / 2).max(1), (h / 2).max(1));
    let lut: [f32; 256] = std::array::from_fn(|i| {
        let s = i as f32 / 255.;
        if s <= 0.04045 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    });
    let at = |i: usize| {
        let p = &img.rgba[4 * i..][..4];
        let a = p[3] as f32 / 255.;
        Vec4::new(
            lut[p[0] as usize],
            lut[p[1] as usize],
            lut[p[2] as usize],
            1.,
        ) * a
    };
    let mut base = vec![0; w * h * 4];
    let (mut l, mut t, mut r, mut b) = (w, h, 0, 0);
    for (i, p) in base.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let src = &img.rgba[i * 4..][..4];
        if src[3] == 0 {
            continue;
        }
        if src[3] == 255 {
            p.copy_from_slice(src)
        } else {
            p.copy_from_slice(&pack(at(i)))
        }
        l = l.min(i % w);
        r = r.max(i % w + 1);
        t = t.min(i / w);
        b = i / w + 1;
    }
    let mut half = Vec::with_capacity(nw * nh * 4);
    for y in 0..nh {
        for x in 0..nw {
            let mut c = Vec4::ZERO;
            for sy in y * h / nh..((y + 1) * h).div_ceil(nh) {
                let wy = ((sy + 1) * nh).min((y + 1) * h) - (sy * nh).max(y * h);
                for sx in x * w / nw..((x + 1) * w).div_ceil(nw) {
                    let wx = ((sx + 1) * nw).min((x + 1) * w) - (sx * nw).max(x * w);
                    c += at(sy * w + sx) * (wx * wy) as f32;
                }
            }
            half.extend_from_slice(&pack(c / (w * h) as f32));
        }
    }
    let (l, t, r, b) = (
        l.saturating_sub(8),
        t.saturating_sub(8),
        (r + 8).min(w),
        (b + 8).min(h),
    );
    let bounds = if l < r && t < b && (r - l) * (b - t) * 10 <= 9 * w * h {
        [
            l as f32 / w as f32,
            t as f32 / h as f32,
            r as f32 / w as f32,
            b as f32 / h as f32,
        ]
    } else {
        [0., 0., 1., 1.]
    };
    (base, half, bounds)
}

// The smallest existing scene reserve is six quads per entity. Never grow it.
// Use source-space runs and a conservative halo even at the maximum shader footprint.
type Rects = arrayvec::ArrayVec<[f32; 4], 6>;
fn coverage(img: &DecodedTexture, bounds: [f32; 4]) -> Rects {
    let fallback = || Rects::from_iter([bounds]);
    let (w, h) = (img.width as usize, img.height as usize);
    if w < 32 || h < 32 {
        return fallback();
    }
    let mut parts = arrayvec::ArrayVec::<[usize; 4], 6>::new();
    for y in (0..h).step_by(16) {
        let mut start = None;
        for col in 0..=w.div_ceil(16) {
            let x = col * 16;
            let used = x < w
                && (y.saturating_sub(8)..(y + 24).min(h)).any(|row| {
                    let lo = (row * w + x.saturating_sub(8)) * 4;
                    let hi = (row * w + (x + 24).min(w)) * 4;
                    img.rgba[lo + 3..hi].iter().step_by(4).any(|&a| a != 0)
                });
            if used {
                start.get_or_insert(x);
            } else if let Some(left) = start.take() {
                let right = x.min(w);
                let bottom = (y + 16).min(h);
                if let Some(prev) = parts
                    .iter_mut()
                    .find(|r| r[0] == left && r[2] == right && r[3] == y)
                {
                    prev[3] = bottom;
                } else if parts.try_push([left, y, right, bottom]).is_err() {
                    return fallback();
                }
            }
        }
    }
    let pixels: usize = parts.iter().map(|[l, t, r, b]| (r - l) * (b - t)).sum();
    let area = (bounds[2] - bounds[0]) * (bounds[3] - bounds[1]) * (w * h) as f32;
    if parts.len() < 2 || pixels as f32 > area * 0.75 {
        return fallback();
    }
    parts
        .into_iter()
        .map(|[l, t, r, b]| {
            [
                l as f32 / w as f32,
                t as f32 / h as f32,
                r as f32 / w as f32,
                b as f32 / h as f32,
            ]
        })
        .collect()
}

impl Renderer {
    /// Upload an independent color sprite with optional four-tap minification and
    /// conservative transparent-margin rejection. Enable smooth_sprites in the scene.
    /// Use a fresh asset ID. Nearest and incompatible draws retain the original PNG.
    pub fn set_quality_texture(&mut self, id: Uuid, bytes: &[u8]) -> Result<(), String> {
        if self.texture_info(id).is_some() {
            return Err("Texture ID is already resident".into());
        }
        let img = texture::decode_png(bytes)?;
        let (w, h) = (img.width, img.height);
        if w == 1 && h == 1 {
            return self.set_texture(id, bytes);
        }
        let n = u64::from(w * h);
        let extra = n + u64::from((w / 2).max(1) * (h / 2).max(1));
        if self.gpu_pixels() + n + extra > texture::MAX_TEXTURE_PIXELS
            || self.gpu_textures() + 2 > texture::MAX_TEXTURES
        {
            return Err("GPU texture budget exceeded".into());
        }
        let (base, half, bounds) = prepare(&img);
        let sampler = self.device.create_sampler(&wgpu::SamplerDescriptor {
            min_filter: wgpu::FilterMode::Linear,
            mag_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let derived = Self::upload_levels(
            &self.device,
            &self.queue,
            TextureBinding {
                layout: &self.texture_layout,
                views: super::SpriteViews::SrgbOnly,
                sampler: &sampler,
                smooth_sampler: None,
            },
            [w, h],
            &base,
            false,
            Some(&half),
        );
        self.install_sprite(id, &img);
        let original = self.textures.get_mut(&id).unwrap();
        original.pixels += extra;
        original.quality = Some(Box::new(Filtered {
            bind: derived.bind_group,
            bounds: coverage(&img, bounds),
        }));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vector_path::{FillRule, PathCommand::*};
    #[test]
    fn joint_seams_and_layer_order() {
        let rect = |a, b| {
            VectorPath::new(
                vec![
                    MoveTo([a, 0.]),
                    LineTo([b, 0.]),
                    LineTo([b, 1.]),
                    LineTo([a, 1.]),
                    Close,
                ],
                Some(FillRule::NonZero),
                None,
            )
            .unwrap()
        };
        let left = rect(0., 0.5);
        let right = rect(0.5, 1.);
        let render = |path, samples| {
            rasterize_vector_group(
                &[
                    VectorLayer {
                        path: &left,
                        color: [1., 0., 0., 1.],
                    },
                    VectorLayer {
                        path,
                        color: [0., 0., 1., 1.],
                    },
                ],
                [1, 1],
                [0., 0., 1., 1.],
                samples,
            )
            .unwrap()
            .rgba
        };
        for s in [JointSamples::Four, JointSamples::Eight] {
            assert_eq!(render(&right, s), [188, 0, 188, 255]);
            assert_eq!(render(&left, s), [0, 0, 255, 128]);
        }
    }

    #[test]
    fn odd_pma_and_conservative_margin() {
        let (_, half, _) = prepare(&DecodedTexture {
            width: 3,
            height: 1,
            rgba: vec![255, 0, 0, 255, 0, 255, 0, 0, 0, 255, 0, 0],
        });
        assert_eq!(half, [156, 0, 0, 85]);
        let mut rgba = vec![0; 64 * 64 * 4];
        rgba[(32 * 64 + 32) * 4 + 3] = 255;
        let (_, _, b) = prepare(&DecodedTexture {
            width: 64,
            height: 64,
            rgba,
        });
        assert_eq!(b, [24. / 64., 24. / 64., 41. / 64., 41. / 64.]);
    }

    #[test]
    #[ignore = "requires a native GPU or a software Vulkan adapter"]
    fn quality_gpu() {
        let mut gpu = pollster::block_on(Renderer::offscreen(128, 128)).unwrap();
        let id = Uuid::new_v4();
        let mut rgba = vec![0; 256 * 256 * 4];
        for y in 64..192 {
            for x in 48..208 {
                let i = (y * 256 + x) * 4;
                if x % 4 == 0 && !(64..192).contains(&x) {
                    rgba[i..i + 4].copy_from_slice(&[255, 0, 0, 255]);
                } else {
                    rgba[i + 1] = 255;
                }
            }
        }
        let bytes = texture::encode_png(&DecodedTexture {
            width: 256,
            height: 256,
            rgba,
        })
        .unwrap();
        gpu.set_quality_texture(id, &bytes).unwrap();
        assert!(gpu.set_quality_texture(id, &bytes).is_err());
        let mut scene = crate::Project::new("Quality".into(), "empty")
            .unwrap()
            .scene;
        scene.smooth_sprites = true;
        let mut e = crate::Entity::sprite("fixture", [0.; 3], [1.; 3], [1.; 4]);
        let v = e.visual.as_mut().unwrap();
        v.texture = Some(id);
        v.unlit = true;
        scene.entities.push(e);
        let view = super::super::View {
            zoom: 1.,
            center: [0.; 3],
            grid: false,
            ..Default::default()
        };
        for flip in [false, true] {
            scene.entities[0].visual.as_mut().unwrap().flip_x = flip;
            let f = gpu.textures.get_mut(&id).unwrap().quality.as_mut().unwrap();
            let bounds = f.bounds.clone();
            assert_eq!(bounds.len(), 2);
            gpu.render(&scene, &view, None).unwrap();
            let cropped = gpu.pixels().unwrap();
            gpu.textures
                .get_mut(&id)
                .unwrap()
                .quality
                .as_mut()
                .unwrap()
                .bounds = Rects::from_iter([[0., 0., 1., 1.]]);
            gpu.render(&scene, &view, None).unwrap();
            let full = gpu.pixels().unwrap();
            assert!(cropped == full, "crop changed output");
            gpu.textures
                .get_mut(&id)
                .unwrap()
                .quality
                .as_mut()
                .unwrap()
                .bounds = bounds;
            scene.smooth_sprites = false;
            gpu.render(&scene, &view, None).unwrap();
            assert!(cropped != gpu.pixels().unwrap(), "no filtering visible");
            scene.smooth_sprites = true;
        }
    }
}
