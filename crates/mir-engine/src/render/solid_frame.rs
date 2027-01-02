//! Compare coverage for a bounded set of opaque, untextured rectangles.
use super::{
    Quad,
    draw_list::{DrawList, DrawStyle},
};
use glam::Mat4;

const MAX_RECTS: usize = 16;
const TIE_PROBE: f64 = 15. / 8192.;
const OUTER_PROBE: f64 = 8. / 4096.;

#[derive(Clone, Copy, Default, PartialEq)]
struct Rect {
    // Left, top, right, bottom, in surface pixels.
    bounds: [i32; 4],
    depth: u32,
    color: [u32; 4],
}

#[derive(PartialEq)]
pub(super) struct SolidFrame {
    rects: [Rect; MAX_RECTS],
    len: usize,
}

impl SolidFrame {
    #[cfg(all(feature = "zero-alloc", target_os = "macos"))]
    pub fn metal_rects(
        &self,
        width: u32,
        height: u32,
    ) -> ([wgpu::hal::metal::SolidRect; MAX_RECTS], usize) {
        let x = |pixel| 2. * pixel as f32 / width as f32 - 1.;
        let y = |pixel| 1. - 2. * pixel as f32 / height as f32;
        let rects = self.rects.map(|rectangle| {
            let [left, top, right, bottom] = rectangle.bounds;
            wgpu::hal::metal::SolidRect {
                bounds: [x(left), y(top), x(right), y(bottom)],
                color: rectangle.color.map(f32::from_bits),
                depth: 0.5,
                padding: [0.; 3],
            }
        });
        (rects, self.len)
    }

    pub fn new(draw: &DrawList, projection: Mat4, width: u32, height: u32) -> Option<Self> {
        if draw.quads.len() > MAX_RECTS
            || draw
                .batches
                .iter()
                .any(|(_, style)| *style != DrawStyle::default())
            || width > 2048
            || height > 2048
        {
            return None;
        }
        let mut frame = Self {
            rects: [Rect::default(); MAX_RECTS],
            len: draw.quads.len(),
        };
        for (rect, quad) in frame.rects.iter_mut().zip(&draw.quads) {
            *rect = coverage(quad, projection, width, height)?;
        }
        let rects = &frame.rects[..frame.len];
        for (index, rect) in rects.iter().enumerate() {
            // Separate colors must not depend on a depth tie at an overlap.
            if rects[..index].iter().any(|other| {
                rect.color != other.color
                    && rect.bounds[0] < other.bounds[2]
                    && other.bounds[0] < rect.bounds[2]
                    && rect.bounds[1] < other.bounds[3]
                    && other.bounds[1] < rect.bounds[3]
            }) {
                return None;
            }
        }
        Some(frame)
    }
}

pub(super) fn geometry(quad: &Quad) -> Option<([f32; 4], f32)> {
    if !quad.color.iter().all(|&v| v == 0. || v == 1.) {
        return None;
    }
    opaque_geometry(quad)
}

pub(super) fn opaque_color(quad: &Quad) -> bool {
    quad.disc == 0.
        && quad.emission_or_relief == 0
        && quad.surface[0] == 0.
        && quad.color[3] == 1.
        && quad.bounce_albedo.iter().all(|v| v.is_finite())
        && quad.color.iter().all(|v| (0.0..=1.0).contains(v))
}

pub(super) fn opaque_geometry(quad: &Quad) -> Option<([f32; 4], f32)> {
    if !opaque_color(quad) {
        return None;
    }
    let [
        [left, bottom, z],
        [right, y1, z1],
        [x2, top, z2],
        [x3, y3, z3],
    ] = quad.corners;
    if left >= right
        || bottom >= top
        || [right, top] != [x2, y3]
        || [left, bottom] != [x3, y1]
        || [z; 3] != [z1, z2, z3]
    {
        return None;
    }
    let bounds = [left, top, right, bottom];
    bounds.iter().all(|v| v.is_finite()).then_some((bounds, z))
}

#[cfg(all(feature = "zero-alloc", target_os = "macos"))]
pub(super) fn metal_geometry(
    draw: &DrawList,
    projection: Mat4,
) -> Option<([wgpu::hal::metal::SolidRect; MAX_RECTS], usize)> {
    if draw.quads.len() > MAX_RECTS
        || draw
            .batches
            .iter()
            .any(|(_, style)| *style != DrawStyle::default())
    {
        return None;
    }
    let mut rectangles = [wgpu::hal::metal::SolidRect::default(); MAX_RECTS];
    let color = draw.quads.first().map(|quad| quad.color);
    for (rectangle, quad) in rectangles.iter_mut().zip(&draw.quads) {
        // Without certified pixel bounds, only allow overlaps whose draw
        // order cannot affect the color. Let Metal rasterize the original edges.
        if Some(quad.color) != color {
            return None;
        }
        let (bounds, z) = geometry(quad)?;
        let depth = projection
            .transform_point3(glam::Vec3::new(bounds[0], bounds[3], z))
            .z;
        if !(0.01..0.99).contains(&depth) {
            return None;
        }
        *rectangle = wgpu::hal::metal::SolidRect {
            bounds,
            color: quad.color,
            depth: z,
            padding: [0.; 3],
        };
    }
    Some((rectangles, draw.quads.len()))
}

fn coverage(quad: &Quad, matrix: Mat4, width: u32, height: u32) -> Option<Rect> {
    let ([left, top, right, bottom], z) = geometry(quad)?;
    let depth = matrix.transform_point3(glam::Vec3::new(left, bottom, z)).z;
    if !(0.01..0.99).contains(&depth) {
        return None;
    }
    Some(Rect {
        bounds: [
            edge(left, matrix.x_axis.x, matrix.w_axis.x, width)?,
            edge(top, -matrix.y_axis.y, -matrix.w_axis.y, height)?,
            edge(right, matrix.x_axis.x, matrix.w_axis.x, width)?,
            edge(bottom, -matrix.y_axis.y, -matrix.w_axis.y, height)?,
        ],
        depth: depth.to_bits(),
        color: quad.color.map(f32::to_bits),
    })
}

/// Keep a margin both around floating-point projection and between the two
/// sample positions whose behavior was checked on the active GPU.
pub(super) fn edge(value: f32, scale: f32, offset: f32, extent: u32) -> Option<i32> {
    let half = extent as f32 * 0.5;
    // Each projected axis is scale * value + offset. Bound both ways the
    // shader can round it, then allow either order of the viewport transform.
    let fused = value.mul_add(scale, offset);
    let separate = value * scale + offset;
    let projected = f64::from(value) * f64::from(scale) + f64::from(offset);
    let pixel = (projected + 1.) * f64::from(half);
    if !(1.0..f64::from(extent) - 1.).contains(&pixel) {
        return None;
    }
    let mut lower = pixel as f32;
    let mut upper = lower;
    for clip in [fused, separate] {
        for screen in [
            (clip + 1.) * half,
            clip * half + half,
            clip.mul_add(half, half),
        ] {
            lower = lower.min(screen);
            upper = upper.max(screen);
        }
    }
    if lower < 1. || upper >= extent as f32 - 1. {
        return None;
    }
    let nearest = (pixel - 0.5).round();
    let sample = nearest + 0.5;
    // The startup test verifies a half-open edge on both sides of the
    // sample center. Round the interval out by one viewport ULP before
    // checking whether it intersects the transition between the probes.
    let lower = f64::from(lower.next_down()) - sample;
    let upper = f64::from(upper.next_up()) - sample;
    if lower > OUTER_PROBE - 1. && upper < TIE_PROBE {
        Some(nearest as i32)
    } else if lower > OUTER_PROBE && upper < 1. + TIE_PROBE {
        Some(nearest as i32 + 1)
    } else {
        None
    }
}

/// Verify the assumed half-open coverage and the small tie band using this
/// device's rasterizer before comparing any window frames. Any other behavior
/// leaves regular rendering active.
pub(super) fn verify_rasterizer(device: &wgpu::Device, queue: &wgpu::Queue) -> bool {
    let mut vertices = Vec::<[f32; 2]>::with_capacity(96);
    let mut samples = Vec::with_capacity(16);
    for side in 0..4 {
        for (case, offset) in [-OUTER_PROBE, -TIE_PROBE, TIE_PROBE, OUTER_PROBE]
            .into_iter()
            .enumerate()
        {
            let x = 2 + case as u32 * 7;
            let y = 2 + side * 7;
            let edge_x = x as f64 + 0.5 + offset;
            let edge_y = y as f64 + 0.5 + offset;
            let left = if side == 0 { edge_x } else { x as f64 };
            let right = if side == 1 { edge_x } else { x as f64 + 1. };
            let top = if side == 2 { edge_y } else { y as f64 };
            let bottom = if side == 3 { edge_y } else { y as f64 + 1. };
            for (px, py) in [
                (left, top),
                (right, top),
                (right, bottom),
                (left, top),
                (right, bottom),
                (left, bottom),
            ] {
                vertices.push([(px / 16. - 1.) as f32, (1. - py / 16.) as f32]);
            }
            let covered = if side == 0 || side == 2 {
                case < 3
            } else {
                case == 3
            };
            samples.push((x, y, covered));
        }
    }
    sample_grid(device, queue, 32, 32, &vertices, |data, stride| {
        samples.into_iter().all(|(x, y, covered)| {
            data[y as usize * stride + x as usize * 4] == if covered { 255 } else { 0 }
        })
    })
}

pub(super) fn sample_grid(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    width: u32,
    height: u32,
    vertices: &[[f32; 2]],
    inspect: impl FnOnce(&[u8], usize) -> bool,
) -> bool {
    use wgpu::util::DeviceExt as _;
    let stride = (width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let extent = wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    };
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("Solid coverage check"),
        size: extent,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = texture.create_view(&Default::default());
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: None,
        source: wgpu::ShaderSource::Wgsl(
            "@vertex fn vs(@location(0) xy: vec2f) -> @builtin(position) vec4f { return vec4f(xy, 0.5, 1.); }
             @fragment fn fs() -> @location(0) vec4f { return vec4f(1.); }".into(),
        ),
    });
    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: None,
        layout: None,
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs"),
            compilation_options: Default::default(),
            buffers: &[wgpu::VertexBufferLayout {
                array_stride: 8,
                step_mode: wgpu::VertexStepMode::Vertex,
                attributes: &wgpu::vertex_attr_array![0 => Float32x2],
            }],
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs"),
            compilation_options: Default::default(),
            targets: &[Some(format.into())],
        }),
        primitive: Default::default(),
        depth_stencil: None,
        multisample: Default::default(),
        multiview: None,
        cache: None,
    });
    let geometry = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: None,
        contents: bytemuck::cast_slice(vertices),
        usage: wgpu::BufferUsages::VERTEX,
    });
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: u64::from(stride * height),
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            // An unlabeled pass drops the pooled label storage. Keep enough
            // space for the next world pass, even after many CPU-only frames.
            label: Some("MIR viewport coverage calibration"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        pass.set_pipeline(&pipeline);
        pass.set_vertex_buffer(0, geometry.slice(..));
        pass.draw(0..vertices.len() as u32, 0..1);
    }
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(stride),
                rows_per_image: None,
            },
        },
        extent,
    );
    let submission = queue.submit([encoder.finish()]);
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    let slice = readback.slice(..);
    slice.map_async(wgpu::MapMode::Read, move |result| {
        let _ = sender.send(result);
    });
    device.poll(wgpu::Maintain::WaitForSubmissionIndex(submission));
    if !matches!(receiver.try_recv(), Ok(Ok(()))) {
        return false;
    }
    let data = slice.get_mapped_range();
    inspect(&data, stride as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_the_pixel_bin_and_falls_back_near_uncertain_edges() {
        let edge_at = |pixel: f32| edge(pixel / 64. - 1., 1., 0., 128);
        assert_eq!(edge_at(39.5), Some(39));
        assert_eq!(edge_at(39.), Some(39));
        assert_eq!(edge_at(40.), Some(40));
        assert_eq!(edge_at(39.5017), Some(39));
        assert_eq!(edge_at(39.5019), None);
        assert_eq!(edge_at(39.51), Some(40));
        assert_eq!(edge_at(0.5), None);
    }
}
