//! Opaque axis-aligned sprites over a fixed, GPU-rendered background.
//! Anything whose pixel coverage or paint order is uncertain stays on the GPU.
use super::{DrawList, DrawStyle, Mat4, Quad, Renderer, Scene, View, solid_frame};

#[derive(Clone, Copy, PartialEq)]
struct Span {
    bounds: [usize; 4],
    bgra: [u8; 4],
}

pub(super) struct Plane {
    background: Vec<u8>,
    pixels: Vec<u8>,
    camera: Mat4,
    grid: bool,
    width: usize,
    height: usize,
    previous: Vec<Span>,
    current: Vec<Span>,
    texture: wgpu::Texture,
    initialized: bool,
}

impl Plane {
    pub fn prepare(
        renderer: &mut Renderer,
        scene: &Scene,
        view: &View,
    ) -> Result<Option<Self>, String> {
        let width = renderer.config.width as usize;
        let height = renderer.config.height as usize;
        let camera = view.matrix_for_size(width as u32, height as u32);
        if view.mode != "2d"
            || !axis_aligned(camera)
            || !renderer
                .draw
                .batches
                .iter()
                .all(|(_, style)| *style == DrawStyle::default())
        {
            return Ok(None);
        }
        let mut empty = scene.clone();
        empty.entities.clear();
        empty.tiles.clear();
        empty.particle_draws.clear();
        renderer.bundle_compilation = super::draw_bundle::Compilation::Resident;
        // Include the plane in the pooled texture trackers before the last
        // preload pass, even if the first live GPU fallback is much later.
        let texture =
            Renderer::named_target(&renderer.device, &renderer.config, "MIR moving plane");
        renderer.offscreen_draw = None;
        renderer.render(&empty, view, None)?;
        if renderer.offscreen_draw.take().is_none() {
            return Ok(None);
        }
        let background = renderer.pixels_bgra()?;
        let capacity = renderer.uploaded_quads.capacity().min(4096);
        Ok(Some(Self {
            pixels: background.clone(),
            background,
            camera,
            grid: view.grid,
            width,
            height,
            current: Vec::with_capacity(capacity),
            previous: Vec::with_capacity(capacity),
            texture,
            initialized: false,
        }))
    }

    pub fn draw(
        &mut self,
        queue: &wgpu::Queue,
        list: &DrawList,
        camera: Mat4,
        grid: bool,
        start: usize,
        retire_copy: impl FnOnce(),
    ) -> Option<(wgpu::Texture, bool)> {
        if self.camera != camera
            || grid != self.grid
            || list.batches.len() != 1
            || list.batches[0].1 != DrawStyle::default()
        {
            return None;
        }
        self.current.clear();
        let mut color = None;
        let mut depth = None;
        let mut same_color = true;
        let mut same_depth = true;
        let mut remaining = 2 * self.width * self.height;
        for quad in list.quads.get(start..)? {
            let Some((span, z)) = self.project(quad)? else {
                continue;
            };
            // At equal depth LessEqual preserves paint order. At different
            // depths overlap is immaterial only for one opaque color.
            same_color &= *color.get_or_insert(span.bgra) == span.bgra;
            same_depth &= *depth.get_or_insert(z) == z;
            if !(same_color || same_depth) || self.current.len() == self.current.capacity() {
                return None;
            }
            let [l, t, r, b] = span.bounds;
            remaining = remaining.checked_sub((r - l) * (b - t))?;
            self.current.push(span);
        }
        let changed = !self.initialized || self.current != self.previous;
        if changed {
            let pitch = self.width * 4;
            for span in &self.previous {
                let [l, t, r, b] = span.bounds;
                for y in t..b {
                    let row = y * pitch + l * 4..y * pitch + r * 4;
                    self.pixels[row.clone()].copy_from_slice(&self.background[row]);
                }
            }
            for span in &self.current {
                let [l, t, r, b] = span.bounds;
                for y in t..b {
                    let row = &mut self.pixels[y * pitch + l * 4..y * pitch + r * 4];
                    for pixel in row.chunks_exact_mut(4) {
                        pixel.copy_from_slice(&span.bgra);
                    }
                }
            }
            retire_copy();
            queue.write_texture(
                self.texture.as_image_copy(),
                &self.pixels,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(pitch as u32),
                    rows_per_image: None,
                },
                self.texture.size(),
            );
            self.initialized = true;
            std::mem::swap(&mut self.previous, &mut self.current);
        }
        Some((self.texture.clone(), changed))
    }

    fn project(&self, quad: &Quad) -> Option<Option<(Span, f32)>> {
        let ([l, t, r, b], z) = solid_frame::geometry(quad)?;
        let m = self.camera;
        let depth = z.mul_add(m.z_axis.z, m.w_axis.z);
        if !(0.01..0.99).contains(&depth) || (self.grid && z < -0.1) {
            return None;
        }
        let x = |v| clipped_edge(v, m.x_axis.x, m.w_axis.x, self.width);
        let y = |v| clipped_edge(v, -m.y_axis.y, -m.w_axis.y, self.height);
        let bounds = [x(l)?, y(t)?, x(r)?, y(b)?];
        if bounds[0] >= bounds[2] || bounds[1] >= bounds[3] {
            return Some(None);
        }
        let [r, g, b, a] = quad.color.map(|v| (v * 255.) as u8);
        Some(Some((
            Span {
                bounds,
                bgra: [b, g, r, a],
            },
            z,
        )))
    }
}

fn axis_aligned(m: Mat4) -> bool {
    m.is_finite()
        && m.x_axis.x > 0.
        && m.y_axis.y > 0.
        && m.z_axis.z < 0.
        && m.w_axis.w == 1.
        && m.x_axis == glam::Vec4::X * m.x_axis.x
        && m.y_axis == glam::Vec4::Y * m.y_axis.y
        && m.z_axis == glam::Vec4::Z * m.z_axis.z
}

fn clipped_edge(value: f32, scale: f32, offset: f32, extent: usize) -> Option<usize> {
    let pixel = (value.mul_add(scale, offset) + 1.) * (extent as f32 * 0.5);
    let separate = (value * scale + offset + 1.) * (extent as f32 * 0.5);
    if !pixel.is_finite() || !separate.is_finite() {
        return None;
    }
    if pixel.max(separate) < 0.25 {
        return Some(0);
    }
    if pixel.min(separate) > extent as f32 - 0.25 {
        return Some(extent);
    }
    solid_frame::edge(value, scale, offset, extent as u32).map(|v| v as usize)
}
