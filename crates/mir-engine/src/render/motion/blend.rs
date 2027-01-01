//! Sample the sprite pipeline's sRGB blend for every opaque destination byte.
//! The small lookup texture is used once during deployment preparation.
use super::{Mat4, Renderer, Scene};

const CHANNEL_VALUES: u32 = 256;
const MAX_COLORS: usize = 64;
const MAX_PARTICLE_AGE_TICKS: f32 = 64.;
const PROBE_ROWS: u32 = 2;

struct Swatch {
    color: [u32; 4],
    bgra: [[u8; 4]; CHANNEL_VALUES as usize],
}

pub(super) struct Blend(Vec<Swatch>);

impl Blend {
    pub fn prepare(
        renderer: &Renderer,
        scene: &Scene,
        camera: Mat4,
        reserved: &[crate::Entity],
    ) -> Option<Self> {
        if renderer.config.format != wgpu::TextureFormat::Bgra8UnormSrgb
            || renderer.last_camera != Some(camera.to_cols_array())
            || scene.monochrome_materials
            || !(0.01..0.99).contains(&camera.w_axis.z)
        {
            return None;
        }
        let mut colors = Vec::new();
        for entity in scene.entities.iter().chain(reserved) {
            let Some(visual) = entity.visual.as_ref() else {
                continue;
            };
            if entity.ui.is_some()
                || visual.texture.is_some()
                || visual.blend != crate::BlendMode::Alpha
            {
                continue;
            }
            if visual.color[3] < 1. {
                remember(&mut colors, visual.color);
            }
            if colors.len() == MAX_COLORS {
                break;
            }
        }
        for entity in scene.entities.iter().chain(reserved) {
            if colors.len() == MAX_COLORS {
                break;
            }
            let (Some(visual), Some(emitter)) = (entity.visual.as_ref(), entity.emitter.as_ref())
            else {
                continue;
            };
            if visual.texture.is_some() || visual.blend != crate::BlendMode::Alpha {
                continue;
            }
            let Some(system) = emitter.system.as_ref() else {
                continue;
            };
            let lifetime = emitter.lifetime * 60.;
            if !(1. ..=MAX_PARTICLE_AGE_TICKS).contains(&lifetime) {
                continue;
            }
            // Gameplay evaluates the same curve at integral ages in ParticlePool.
            for ticks in 0..lifetime.ceil() as u32 {
                let age = ticks as f32 / lifetime;
                let Some(last) = system.color_curve.last() else {
                    break;
                };
                let color = system
                    .color_curve
                    .windows(2)
                    .find_map(|keys| {
                        let [from, to] = [keys[0], keys[1]];
                        (age <= to.age).then(|| {
                            let weight = ((age - from.age) / (to.age - from.age)).clamp(0., 1.);
                            std::array::from_fn(|i| {
                                from.value[i] + (to.value[i] - from.value[i]) * weight
                            })
                        })
                    })
                    .unwrap_or(last.value);
                remember(
                    &mut colors,
                    std::array::from_fn(|i| visual.color[i] * color[i]),
                );
            }
        }
        if colors.is_empty() {
            return None;
        }
        colors.sort_unstable_by_key(|color| color.map(f32::to_bits));
        Self::sample(renderer, camera, &colors)
    }

    pub fn index(&self, color: [f32; 4]) -> Option<usize> {
        let bits = color.map(f32::to_bits);
        self.0
            .binary_search_by_key(&bits, |swatch| swatch.color)
            .ok()
    }

    pub fn paint(&self, index: usize, row: &mut [u8]) -> bool {
        let Some(swatch) = self.0.get(index) else {
            return false;
        };
        for pixel in row.as_chunks_mut::<4>().0 {
            if pixel[3] != 255 {
                return false;
            }
            for (channel, value) in pixel[..3].iter_mut().enumerate() {
                *value = swatch.bgra[*value as usize][channel];
            }
        }
        true
    }

    fn sample(renderer: &Renderer, camera: Mat4, colors: &[[f32; 4]]) -> Option<Self> {
        use wgpu::util::DeviceExt as _;

        let stride = CHANNEL_VALUES * 4;
        let extent = wgpu::Extent3d {
            width: CHANNEL_VALUES,
            height: colors.len() as u32 * PROBE_ROWS,
            depth_or_array_layers: 1,
        };
        let texture = |label, format, usage| {
            renderer.device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: extent,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage,
                view_formats: &[],
            })
        };
        let color = texture(
            "MIR blend swatches",
            renderer.config.format,
            wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::COPY_DST,
        );
        let depth = texture(
            "MIR blend swatch depth",
            wgpu::TextureFormat::Depth32Float,
            wgpu::TextureUsages::RENDER_ATTACHMENT,
        );
        let mut destinations = Vec::with_capacity((stride * extent.height) as usize);
        for _ in 0..extent.height {
            for byte in 0..CHANNEL_VALUES {
                let value = byte as u8;
                destinations.extend_from_slice(&[value, value, value, 255]);
            }
        }
        renderer.queue.write_texture(
            color.as_image_copy(),
            &destinations,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(stride),
                rows_per_image: Some(extent.height),
            },
            extent,
        );
        let mut quads = Vec::with_capacity(colors.len());
        let world_x = |x| (x - camera.w_axis.x) / camera.x_axis.x;
        let world_y = |y| (y - camera.w_axis.y) / camera.y_axis.y;
        for (row, &source) in colors.iter().enumerate() {
            let top = world_y(1. - 2. * row as f32 / colors.len() as f32);
            let bottom = world_y(1. - 2. * (row + 1) as f32 / colors.len() as f32);
            let (left, right) = (world_x(-1.), world_x(1.));
            super::super::quad(
                &mut quads,
                [
                    [left, bottom, 0.],
                    [right, bottom, 0.],
                    [right, top, 0.],
                    [left, top, 0.],
                ],
                Mat4::IDENTITY,
                source,
            );
            // The eligible world path has no lights. Use the unlit branch for the swatches.
            quads.last_mut()?.receives_light = 0.;
        }
        let vertices = renderer
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("MIR blend swatch quads"),
                contents: bytemuck::cast_slice(&quads),
                usage: wgpu::BufferUsages::VERTEX,
            });
        let readback = renderer.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("MIR blend swatch readback"),
            size: u64::from(stride * extent.height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let pipeline =
            renderer.primitives.sprites.color[crate::BlendMode::Alpha as usize].as_ref()?;
        let transport = renderer
            .transport
            .as_ref()
            .map_or(&renderer.white.bind_group, |field| &field.group);
        let mut encoder = renderer.device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("MIR blend swatch calibration"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &color.create_view(&Default::default()),
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &depth.create_view(&Default::default()),
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(1.),
                        store: wgpu::StoreOp::Discard,
                    }),
                    stencil_ops: None,
                }),
                ..Default::default()
            });
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &renderer.bind_group, &[]);
            pass.set_bind_group(1, &renderer.white.bind_group, &[]);
            pass.set_bind_group(2, &renderer.lamp_group, &[]);
            pass.set_bind_group(3, transport, &[]);
            pass.set_vertex_buffer(0, vertices.slice(..));
            pass.draw(0..6, 0..quads.len() as u32);
        }
        encoder.copy_texture_to_buffer(
            color.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride),
                    rows_per_image: Some(extent.height),
                },
            },
            extent,
        );
        let submission = renderer.queue.submit(Some(encoder.finish()));
        let slice = readback.slice(..);
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = sender.send(result);
        });
        renderer
            .device
            .poll(wgpu::Maintain::WaitForSubmissionIndex(submission));
        if !matches!(receiver.try_recv(), Ok(Ok(()))) {
            return None;
        }
        let data = slice.get_mapped_range();
        let swatches = colors
            .iter()
            .zip(data.chunks_exact((stride * PROBE_ROWS) as usize))
            .filter_map(|(source, probe)| {
                let (first, second) = probe.split_at(stride as usize);
                let pixels = first.as_chunks::<4>().0;
                // Require consistent results across both triangles and complete coverage.
                // An opaque destination remains opaque for every accepted source.
                if first != second
                    || pixels.iter().any(|pixel| pixel[3] != 255)
                    || (pixels[0] == [0, 0, 0, 255] && pixels[255] == [255; 4])
                {
                    return None;
                }
                Some(Swatch {
                    color: source.map(f32::to_bits),
                    bgra: pixels.try_into().ok()?,
                })
            })
            .collect::<Vec<_>>();
        (!swatches.is_empty()).then_some(Self(swatches))
    }
}

fn remember(colors: &mut Vec<[f32; 4]>, color: [f32; 4]) {
    if colors.len() < MAX_COLORS
        && color[3] > 0.001
        && color[3] <= 1.
        && color.iter().all(|value| (0. ..=1.).contains(value))
        && !colors.contains(&color)
    {
        colors.push(color);
    }
}
