//! Per-renderer, immutable path uploads. A cache hit needs no upload or new
//! bind group. Curves, edges and convex stroke pieces share one data texture.
use super::{DEFAULT_MATERIAL, MaterialPipelines, Renderer, SpriteViews, primitive_source};
use crate::vector_path::{MAX_SCENE_PATHS, VectorPath, geometry::Geometry, stroke::Piece};
use glam::{Mat4, Vec2};
use wgpu::*;

const TILE: u32 = 384;
const TILES: usize = 16; // At most 9 MiB of f32 distance tiles.
const WORDS: u32 = 64;
const FIELD: &str = concat!(
    include_str!("../vector_path/crossing.wgsl"),
    include_str!("vector_field.wgsl")
);

fn fragment(views: SpriteViews) -> String {
    let base = primitive_source(DEFAULT_MATERIAL, views);
    let sample = "let texel=textureSample(sprite_texture, sprite_sampler, sample_uv);";
    assert!(base.contains(sample));
    let source = base.replacen(
        sample,
        "let texel=vec4f(1.,1.,1.,path_coverage(in.uv,map_dx,map_dy,in.user_parameters.x > 0.5));",
        1,
    );
    format!(
        "{}\n{}\n{source}",
        include_str!("../vector_path/crossing.wgsl"),
        include_str!("vector_fill.wgsl")
    )
}

fn words(g: &Geometry) -> Vec<[f32; 4]> {
    let n = 1 + 2 * g.curves.len() + g.edges.len() + 2 * g.stroke.len();
    let padded = n.next_multiple_of(WORDS as usize);
    let mut data = Vec::with_capacity(padded);
    data.push([
        g.curves.len() as f32,
        u8::from(g.parity) as f32,
        g.edges.len() as f32,
        g.stroke.len() as f32,
    ]);
    data.extend_from_slice(bytemuck::cast_slice(&g.curves));
    data.extend_from_slice(bytemuck::cast_slice(&g.edges));
    let local = |v: glam::DVec2| ((v - g.center) / g.extent).as_vec2();
    for piece in &g.stroke {
        match *piece {
            Piece::Disc(c, radius) => {
                let c = local(c);
                data.extend([[c.x, c.y, (radius / g.extent) as f32, 2.], [0.; 4]]);
            }
            Piece::Quad(points) => {
                let [a, b, c, d] = points.map(local);
                data.extend([[a.x, a.y, b.x, b.y], [c.x, c.y, d.x, d.y]]);
            }
        }
    }
    data.resize(padded, [0.; 4]);
    data
}

fn texture_entry(binding: u32, stage: ShaderStages, filterable: bool) -> BindGroupLayoutEntry {
    BindGroupLayoutEntry {
        binding,
        visibility: stage,
        count: None,
        ty: BindingType::Texture {
            sample_type: TextureSampleType::Float { filterable },
            view_dimension: TextureViewDimension::D2,
            multisampled: false,
        },
    }
}

fn view(binding: u32, tex: &TextureView) -> BindGroupEntry<'_> {
    BindGroupEntry {
        binding,
        resource: BindingResource::TextureView(tex),
    }
}

struct Generator {
    layout: BindGroupLayout,
    pipeline: ComputePipeline,
}

impl Generator {
    fn new(device: &Device) -> Self {
        let layout = device.create_bind_group_layout(&BindGroupLayoutDescriptor {
            label: Some("Vector SDF inputs"),
            entries: &[
                texture_entry(0, ShaderStages::COMPUTE, false),
                BindGroupLayoutEntry {
                    binding: 1,
                    visibility: ShaderStages::COMPUTE,
                    count: None,
                    ty: BindingType::StorageTexture {
                        access: StorageTextureAccess::WriteOnly,
                        format: TextureFormat::R32Float,
                        view_dimension: TextureViewDimension::D2,
                    },
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[&layout],
            push_constant_ranges: &[],
        });
        let shader = device.create_shader_module(ShaderModuleDescriptor {
            label: Some("Vector SDF"),
            source: ShaderSource::Wgsl(FIELD.into()),
        });
        let pipeline = device.create_compute_pipeline(&ComputePipelineDescriptor {
            label: Some("Vector SDF"),
            layout: Some(&pipeline_layout),
            module: &shader,
            entry_point: Some("generate_path"),
            compilation_options: Default::default(),
            cache: None,
        });
        Self { layout, pipeline }
    }
}

// Count only eligible reuse. Camera, color and affine changes do not dirty a
// local tile. Four sightings are a heuristic, not a per-device cost model.
#[derive(Default)]
struct Reuse {
    sightings: u8,
    ready: bool,
    pending: bool,
}
impl Reuse {
    fn choose(&mut self, eligible: bool) -> bool {
        if !eligible {
            return false;
        }
        if self.ready {
            return true;
        }
        self.sightings = self.sightings.saturating_add(1);
        self.pending = self.sightings >= 4;
        self.pending
    }
}

pub(super) struct Entry {
    path: VectorPath,
    direct: bool,
    pub(super) group: BindGroup,
    generate: Option<BindGroup>,
    reuse: Reuse,
    touched: bool,
    resident: bool,
}

pub(super) struct Cache {
    pub(super) entries: Vec<Entry>,
    pub(super) pipelines: MaterialPipelines,
    layout: BindGroupLayout,
    pipeline_layout: PipelineLayout,
    generator: Option<Generator>,
}

impl Cache {
    pub(super) fn new(r: &Renderer) -> Self {
        let device = &r.device;
        let frag = ShaderStages::FRAGMENT;
        let layout = device.create_bind_group_layout(&BindGroupLayoutDescriptor {
            label: Some("MIR vector bindings"),
            entries: &[
                texture_entry(0, frag, true),
                BindGroupLayoutEntry {
                    binding: 1,
                    visibility: frag,
                    count: None,
                    ty: BindingType::Sampler(SamplerBindingType::Filtering),
                },
                texture_entry(2, frag, true),
                texture_entry(3, frag, true),
                texture_entry(4, frag, true),
                texture_entry(5, frag, true),
                texture_entry(6, frag, false),
                texture_entry(7, frag, false),
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&PipelineLayoutDescriptor {
            label: Some("MIR vector layout"),
            bind_group_layouts: &[
                &r.vector_camera_layout,
                &layout,
                &r.lamp_layout,
                &r.texture_layout,
            ],
            push_constant_ranges: &[],
        });
        let shader = device.create_shader_module(ShaderModuleDescriptor {
            label: Some("MIR vector coverage"),
            source: ShaderSource::Wgsl(fragment(r.sprite_views).into()),
        });
        Self {
            entries: Vec::with_capacity(MAX_SCENE_PATHS),
            pipelines: MaterialPipelines::empty(shader, false),
            layout,
            pipeline_layout,
            generator: None,
        }
    }

    pub(super) fn begin_view(&mut self) {
        for e in &mut self.entries {
            e.touched = false;
            e.reuse.pending = false;
        }
    }

    fn prepare(
        &mut self,
        r: &Renderer,
        path: &VectorPath,
        direct: bool,
        mode: crate::BlendMode,
        resident: bool,
    ) -> Result<usize, String> {
        self.pipelines.ensure(
            &r.device,
            &self.pipeline_layout,
            r.config.format,
            super::blend_bit(mode),
        );
        if let Some(index) = self
            .entries
            .iter()
            .position(|e| e.direct == direct && &e.path == path)
        {
            return Ok(index);
        }
        // A document preview can replace artwork between views. Never evict
        // packaged resources or a bind group already referenced by this view.
        let index = if self.entries.len() < MAX_SCENE_PATHS {
            self.entries.len()
        } else {
            self.entries
                .iter()
                .position(|e| !e.resident && !e.touched)
                .ok_or("Vector path GPU budget exhausted")?
        };
        let geometry = path.geometry()?;
        let data = words(geometry);
        let texture = |size, format, usage| {
            r.device.create_texture(&TextureDescriptor {
                label: Some("MIR vector path"),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: TextureDimension::D2,
                format,
                usage: TextureUsages::TEXTURE_BINDING | usage,
                view_formats: &[],
            })
        };
        let table = texture(
            Extent3d {
                width: WORDS,
                height: data.len() as u32 / WORDS,
                depth_or_array_layers: 1,
            },
            TextureFormat::Rgba32Float,
            TextureUsages::COPY_DST,
        );
        r.queue.write_texture(
            table.as_image_copy(),
            bytemuck::cast_slice(&data),
            TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(WORDS * 16),
                rows_per_image: None,
            },
            table.size(),
        );
        let table = table.create_view(&Default::default());
        let cacheable = !direct
            && path.stroke().is_none()
            && r.distance_field_supported
            && self
                .entries
                .iter()
                .enumerate()
                .filter(|(i, e)| *i != index && e.generate.is_some())
                .count()
                < TILES;
        let tile = cacheable.then(|| {
            texture(
                Extent3d {
                    width: TILE,
                    height: TILE,
                    depth_or_array_layers: 1,
                },
                TextureFormat::R32Float,
                TextureUsages::STORAGE_BINDING,
            )
            .create_view(&Default::default())
        });
        let generate = tile.as_ref().map(|field| {
            let generator = self
                .generator
                .get_or_insert_with(|| Generator::new(&r.device));
            r.device.create_bind_group(&BindGroupDescriptor {
                label: Some("Vector SDF"),
                layout: &generator.layout,
                entries: &[view(0, &table), view(1, field)],
            })
        });
        let white = &r.white.view;
        let group = r.device.create_bind_group(&BindGroupDescriptor {
            label: Some("MIR vector drawing"),
            layout: &self.layout,
            entries: &[
                view(0, white),
                BindGroupEntry {
                    binding: 1,
                    resource: BindingResource::Sampler(&r.sampler),
                },
                view(2, white),
                view(3, white),
                view(4, white),
                view(5, white),
                view(6, &table),
                view(7, tile.as_ref().unwrap_or(&table)),
            ],
        });
        let entry = Entry {
            path: path.clone(),
            direct,
            group,
            generate,
            reuse: Reuse::default(),
            touched: false,
            resident,
        };
        if index == self.entries.len() {
            self.entries.push(entry);
        } else {
            self.entries[index] = entry;
        }
        Ok(index)
    }

    pub(super) fn encode(&self, encoder: &mut CommandEncoder) {
        let Some(generator) = &self.generator else {
            return;
        };
        if !self.entries.iter().any(|e| e.reuse.pending) {
            return;
        }
        let mut pass = encoder.begin_compute_pass(&ComputePassDescriptor {
            label: Some("MIR path distance tiles"),
            timestamp_writes: None,
        });
        pass.set_pipeline(&generator.pipeline);
        for e in &self.entries {
            if e.reuse.pending {
                pass.set_bind_group(0, e.generate.as_ref().unwrap(), &[]);
                pass.dispatch_workgroups(TILE.div_ceil(8), TILE.div_ceil(8), 1);
            }
        }
    }

    pub(super) fn submitted(&mut self) {
        for e in &mut self.entries {
            if std::mem::take(&mut e.reuse.pending) {
                e.reuse.ready = true;
            }
        }
    }
}

// The Frobenius norm bounds the largest projected stretch, including shear.
// Keep at least two texels per projected pixel and bypass perspective views.
fn fits_tile(clip: Mat4, g: &Geometry, size: Vec2) -> bool {
    if clip.x_axis.w != 0. || clip.y_axis.w != 0. || clip.w_axis.w <= 0. {
        return false;
    }
    let center = clip
        .project_point3(g.center.as_vec2().extend(0.))
        .truncate();
    let x = clip.x_axis.truncate().truncate() * (g.extent as f32 / clip.w_axis.w);
    let y = clip.y_axis.truncate().truncate() * (g.extent as f32 / clip.w_axis.w);
    let span = (x * size).length_squared() + (y * size).length_squared();
    span > 0.
        && span <= (TILE as f32 / 2.).powi(2)
        && center.abs().cmple(Vec2::ONE + x.abs() + y.abs()).all()
}

impl Renderer {
    pub(super) fn preload_paths(&mut self, project: &crate::Project) -> Result<(), String> {
        self.vector_cache = None;
        let mut cache = None;
        for entity in project.scenes().flat_map(|s| &s.entities).chain(
            project
                .prefabs
                .values()
                .filter(|p| p.spawnable())
                .flat_map(|p| &p.entities),
        ) {
            if let Some(v) = &entity.visual
                && let crate::Shape::VectorPath { path, direct } = &v.shape
            {
                cache
                    .get_or_insert_with(|| Cache::new(self))
                    .prepare(self, path, *direct, v.blend, true)?;
            }
        }
        self.vector_cache = cache;
        Ok(())
    }

    pub(super) fn path_slot(
        &mut self,
        path: &VectorPath,
        direct: bool,
        blend: crate::BlendMode,
        clip: Mat4,
    ) -> Result<(usize, bool), String> {
        let mut cache = self.vector_cache.take().unwrap_or_else(|| Cache::new(self));
        let result = cache.prepare(self, path, direct, blend, false);
        self.vector_cache = Some(cache);
        let slot = result?;
        let e = &mut self.vector_cache.as_mut().unwrap().entries[slot];
        e.touched = true;
        let cached = e.generate.is_some()
            && e.reuse.choose(fits_tile(
                clip,
                path.geometry()?,
                Vec2::new(self.config.width as f32, self.config.height as f32),
            ));
        Ok((slot, cached))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vector_shaders_validate_without_optional_device_features() {
        for shader in [
            FIELD.to_owned(),
            fragment(SpriteViews::SrgbOnly),
            fragment(SpriteViews::SrgbAndLinear),
        ] {
            let module = naga::front::wgsl::parse_str(&shader)
                .unwrap_or_else(|e| panic!("{}", e.emit_to_string(&shader)));
            naga::valid::Validator::new(
                naga::valid::ValidationFlags::all(),
                naga::valid::Capabilities::empty(),
            )
            .validate(&module)
            .unwrap();
        }
    }

    #[test]
    fn vector_cache_skips_zoom_and_offscreen_and_retries_unsubmitted_work() {
        let path = crate::vector_path::tests::ring();
        let geometry = path.geometry().unwrap();
        let size = Vec2::splat(128.);
        let scale = |x, y| Mat4::from_scale(glam::vec3(x, y, 1.));
        assert!(fits_tile(scale(-0.5, 0.25), geometry, size));
        assert!(!fits_tile(scale(2., 1.), geometry, size));
        assert!(!fits_tile(
            Mat4::from_translation(glam::vec3(3., 0., 0.)),
            geometry,
            size
        ));
        let mut r = Reuse::default();
        for _ in 0..3 {
            assert!(!r.choose(true));
            assert!(!r.choose(false));
        }
        assert!(r.choose(true) && r.pending);
        r.pending = false;
        assert!(r.choose(true) && r.pending);
        r.ready = true;
        r.pending = false;
        assert!(!r.choose(false));
        assert!(r.choose(true) && !r.pending);
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
#[ignore = "requires a native GPU adapter"]
fn gpu_vector_scene() {
    use crate::{camera::View, package::GamePackage, runtime::Runtime};
    let mut project = crate::vector_path::tests::artwork();
    let play = Runtime::from_current_scene(&project).unwrap();
    let game = GamePackage::new(project.clone());
    let game = GamePackage::from_json(&game.to_json().unwrap()).unwrap();
    let standalone = Runtime::new(&game.project).unwrap();
    let view = View {
        grid: false,
        zoom: 4.,
        ..Default::default()
    };
    let mut gpu = pollster::block_on(Renderer::offscreen(256, 256)).unwrap();
    println!(
        "{} {:?} distance tiles={}",
        gpu.adapter_name, gpu.adapter_backend, gpu.distance_field_supported
    );
    gpu.load_textures(&game).unwrap();
    // Offscreen rendering uploads to one buffer. If the data changes,
    // render_single swaps the previous frame's storage back into draw.quads.
    // Inspect the current upload, including the case where a shorter frame
    // reused a prefix of a longer upload.
    let check_upload = |gpu: &Renderer, cached: bool| {
        let active = &gpu.uploaded_quads[..gpu.last_frame_stats().quads as usize];
        assert_eq!(active.len(), 2);
        let fill = active.iter().find(|q| q.color[0] == 1.).expect("red fill");
        let stroke = active
            .iter()
            .find(|q| q.color[1] == 1.)
            .expect("green stroke");
        assert_eq!(fill.user_parameters[0], f32::from(u8::from(cached)));
        assert_eq!(stroke.user_parameters[0], 0.);
    };
    gpu.render_editor(&project.scene, &view, None, &[]).unwrap();
    let direct = gpu.pixels().unwrap();
    let check = |pixels: &[u8]| {
        let rgb = |x, y| {
            let p = view.matrix(1.).project_point3(glam::vec3(x, y, 0.));
            let ix = ((1. + p.x) * 128.) as usize;
            let iy = ((1. - p.y) * 128.) as usize;
            let start = (iy * 256 + ix) * 4;
            [pixels[start], pixels[start + 1], pixels[start + 2]]
        };
        let background = rgb(0., -2.);
        assert_eq!(rgb(-1.3, 0.), [255, 0, 0]);
        assert_eq!(rgb(-2., 0.), background);
        assert_eq!(rgb(2., 1.), [0, 255, 0]);
        assert_eq!(rgb(3., -0.65), [0, 255, 0]);
        assert_eq!(rgb(2., -1.), background);
        assert_eq!(rgb(3., -1.10), [0, 255, 0]);
        assert_eq!(rgb(3., -1.30), background);
    };
    check(&direct);
    check_upload(&gpu, false);
    for runtime in [&play, &standalone] {
        gpu.render(&runtime.presentation_snapshot_for(&view), &view, None)
            .unwrap();
        assert_eq!(direct, gpu.pixels().unwrap(), "editor and play disagree");
    }
    assert!(!gpu.vector_cache.as_ref().unwrap().entries[0].reuse.ready);
    let scene = standalone.presentation_snapshot_for(&view);
    gpu.render(&scene, &view, None).unwrap();
    let cached = gpu.pixels().unwrap();
    check(&cached);
    check_upload(&gpu, gpu.distance_field_supported);
    let entries = &gpu.vector_cache.as_ref().unwrap().entries;
    assert_eq!(entries[0].reuse.ready, gpu.distance_field_supported);
    assert!(entries[1].generate.is_none());
    let changed = direct
        .as_chunks::<4>()
        .0
        .iter()
        .zip(cached.as_chunks::<4>().0)
        .filter(|(a, b)| a != b)
        .count();
    println!("changed pixels on cache switch={changed}");
    assert!(changed <= 64);
    gpu.render(&scene, &view, None).unwrap();
    assert_eq!(cached, gpu.pixels().unwrap());
    let zoom = View {
        center: [-2., 0., 0.],
        zoom: 1.,
        ..view.clone()
    };
    gpu.render(&scene, &zoom, None).unwrap();
    check_upload(&gpu, false);
    let zoomed = gpu.pixels().unwrap();
    let center = (128 * 256 + 128) * 4;
    let ring = center + 90 * 4;
    assert_eq!(&zoomed[center..center + 3], &direct[0..3]);
    assert_eq!(&zoomed[ring..ring + 3], &[255, 0, 0]);
    gpu.render(&scene, &view, None).unwrap();
    check_upload(&gpu, gpu.distance_field_supported);
    assert_eq!(gpu.pixels().unwrap(), cached);
    let shape = &mut project.scene.entities[0].visual.as_mut().unwrap().shape;
    let crate::Shape::VectorPath { direct: force, .. } = shape else {
        unreachable!()
    };
    *force = true;
    gpu.render_editor(&project.scene, &zoom, None, &[]).unwrap();
    check_upload(&gpu, false);
    assert_eq!(gpu.pixels().unwrap(), zoomed);
    gpu.render_editor(&project.scene, &view, None, &[]).unwrap();
    assert_eq!(direct, gpu.pixels().unwrap());
    check_upload(&gpu, false);
    assert!(
        gpu.vector_cache
            .as_ref()
            .unwrap()
            .entries
            .last()
            .unwrap()
            .generate
            .is_none()
    );
    // Editing the artwork at a fixed entity ID must invalidate the old hole.
    use crate::vector_path::{FillRule, PathCommand::*};
    let path = VectorPath::new(
        vec![
            MoveTo([-1., -0.5]),
            QuadraticTo {
                control: [0., 2.],
                to: [1., -0.5],
            },
            Close,
        ],
        Some(FillRule::NonZero),
        None,
    )
    .unwrap();
    project.scene.entities[0].visual.as_mut().unwrap().shape = crate::Shape::VectorPath {
        path,
        direct: false,
    };
    let center = (128 * 256 + 64) * 4;
    for _ in 0..5 {
        gpu.render_editor(&project.scene, &view, None, &[]).unwrap();
        let edited = gpu.pixels().unwrap();
        assert_eq!(&edited[center..center + 3], &[255, 0, 0]);
    }
}
