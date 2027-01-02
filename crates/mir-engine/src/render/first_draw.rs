//! Prepare each reachable first post-process draw against its actual targets.
//! Never replay scene data: vertices, tiles, bindings and uniforms remain live.
use super::{
    Renderer, Scene, View,
    graph::{CameraFilter, PassKind, ViewKey, Visibility},
};
use crate::{
    Project,
    effects::{Graphics2D, GraphicsEffect},
    package,
};
use wgpu::{
    Color, LoadOp, Operations, RenderPassColorAttachment as ColorTarget,
    RenderPassDepthStencilAttachment as DepthTarget, RenderPassDescriptor, StoreOp,
    hal::metal::{DrawScope, FirstDraw},
};

#[derive(Clone, Copy, PartialEq)]
struct Variant {
    flags: Graphics2D,
    camera: CameraFilter,
    authored: usize,
    monochrome: bool,
}

#[derive(Default)]
pub(super) struct Deployment {
    variants: Vec<Variant>,
    pending: Vec<(Variant, FirstDraw)>,
    controls: bool,
}

impl Deployment {
    pub(super) fn new(project: &Project) -> Self {
        let mut result = Self::default();
        let reachable = |effect| package::any_toggleable_graphics_effect(project, effect);
        let bloom = cfg!(feature = "post-fx") && reachable(GraphicsEffect::Bloom);
        let aa = cfg!(feature = "post-fx") && reachable(GraphicsEffect::Aa);
        #[cfg(feature = "post-fx")]
        let camera = package::uses_camera_effects(project);
        #[cfg(not(feature = "post-fx"))]
        let camera = false;
        let gi = reachable(GraphicsEffect::Gi);
        let ao = reachable(GraphicsEffect::Ao);
        result.controls = project
            .scenes()
            .flat_map(|s| &s.entities)
            .chain(
                project
                    .prefabs
                    .values()
                    .filter(|p| p.spawnable())
                    .flat_map(|p| &p.entities),
            )
            .any(|e| e.ui.is_some());
        for scene in project.scenes() {
            let authored = if cfg!(feature = "post-fx") {
                scene.post_process.len()
            } else {
                0
            };
            for mask in 0..16 {
                let flags = Graphics2D {
                    bloom: mask & 1 != 0,
                    aa: mask & 2 != 0,
                    gi: mask & 4 != 0,
                    ao: mask & 8 != 0,
                };
                if flags.bloom && !bloom || flags.aa && !aa || flags.gi && !gi || flags.ao && !ao {
                    continue;
                }
                for grade in [
                    CameraFilter::Neutral,
                    CameraFilter::Color,
                    CameraFilter::Blur,
                ] {
                    if grade != CameraFilter::Neutral && !camera {
                        continue;
                    }
                    if flags.disabled()
                        && scene.tiles.is_empty()
                        && authored == 0
                        && grade == CameraFilter::Neutral
                    {
                        continue;
                    }
                    let variant = Variant {
                        flags,
                        camera: grade,
                        authored,
                        monochrome: scene.monochrome_materials,
                    };
                    if !result.variants.contains(&variant) {
                        result.variants.push(variant);
                    }
                }
            }
        }
        result
    }

    pub(super) fn clear(&mut self) {
        self.pending.clear();
    }

    pub(super) fn activate(
        &mut self,
        scene: &Scene,
        view: &View,
        tile_miss: bool,
    ) -> Option<DrawScope> {
        if self.pending.is_empty() {
            return None;
        }
        let variant = Variant {
            flags: scene.graphics,
            authored: scene.post_process.len(),
            monochrome: scene.monochrome_materials,
            camera: if view.effects.is_neutral() {
                CameraFilter::Neutral
            } else if view.effects.blur_radius == 0 {
                CameraFilter::Color
            } else {
                CameraFilter::Blur
            },
        };
        // An empty initial camera must not consume the first streamed draw.
        if !tile_miss
            && variant.flags.disabled()
            && variant.authored == 0
            && variant.camera == CameraFilter::Neutral
        {
            return None;
        }
        let index = self.pending.iter().position(|(v, _)| *v == variant)?;
        self.pending.swap_remove(index).1.activate()
    }
}

impl Renderer {
    pub(super) fn prepare_first_draws(&mut self) {
        self.first_draws.clear();
        if self.first_draws.variants.is_empty() {
            return;
        }
        let Some(pool) = self.device.metal_first_draw_pool() else {
            return;
        };
        // The drawable changes each time. Post-processing must write into a
        // stable intermediate image in order to reuse a prepared encoder.
        if self.surface.is_some()
            && self.first_draws.variants.iter().any(|v| {
                v.flags.bloom || v.flags.aa || v.authored > 0 || v.camera != CameraFilter::Neutral
            })
            && self.frame_image.is_none()
            && self.config.usage.contains(wgpu::TextureUsages::COPY_DST)
        {
            self.create_frame_image();
        }
        let Some(output) = self
            .frame_image
            .as_ref()
            .map(|image| &image.view)
            .or(self.offscreen_view.as_ref())
        else {
            return;
        };
        let color_view = |attachment| match attachment {
            super::graph::Attachment::Fixed(super::graph::Storage::ViewColor) => output,
            #[cfg(feature = "post-fx")]
            other => self
                .filters
                .as_ref()
                .expect("prepared post-fx targets")
                .color_view(other, output),
            #[cfg(not(feature = "post-fx"))]
            _ => unreachable!("base player draws directly to the output"),
        };
        let controls = self.first_draws.controls;
        for &variant in &self.first_draws.variants {
            let filtered = variant.flags.bloom
                || variant.flags.aa
                || variant.camera != CameraFilter::Neutral
                || variant.authored > 0;
            let inline = !filtered
                && controls
                && self
                    .overlays
                    .as_ref()
                    .is_some_and(|p| p.hud_depth_reset.is_some());
            let Ok(plan) = (ViewKey {
                visibility: Visibility::Direct,
                distance_field: false,
                distance_cached: false,
                distance_debug: false,
                radiance_cascades: false,
                radiance_cached: false,
                reflection_levels: 0,
                bloom: variant.flags.bloom,
                fxaa: variant.flags.aa,
                camera: variant.camera,
                authored: variant.authored as u8,
                overlay: false,
                hud: controls && !inline,
                copy_to_output: false,
            })
            .compile() else {
                continue;
            };
            let Some(draw) = pool.prepare(plan.steps.len(), || {
                let mut encoder =
                    self.device
                        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                            label: Some("First-use attachment layout"),
                        });
                for step in &plan.steps {
                    let (load, depth) = match step.kind {
                        PassKind::World => (
                            LoadOp::Clear(Self::world_clear(variant.monochrome)),
                            Some(if inline {
                                StoreOp::Discard
                            } else {
                                StoreOp::Store
                            }),
                        ),
                        PassKind::Hud => (LoadOp::Load, Some(StoreOp::Discard)),
                        PassKind::Filter(_) => (LoadOp::Clear(Color::BLACK), None),
                        _ => continue,
                    };
                    let color = |view, load| {
                        Some(ColorTarget {
                            view,
                            resolve_target: None,
                            ops: Operations {
                                load,
                                store: StoreOp::Store,
                            },
                        })
                    };
                    let mask = step.kind == PassKind::World && step.writes.len() == 3;
                    let colors = [
                        color(color_view(step.writes[0]), load),
                        if mask {
                            color(
                                color_view(step.writes[1]),
                                LoadOp::Clear(Color::TRANSPARENT),
                            )
                        } else {
                            None
                        },
                    ];
                    let pass = encoder.begin_render_pass(&RenderPassDescriptor {
                        label: None,
                        color_attachments: &colors[..if mask { 2 } else { 1 }],
                        depth_stencil_attachment: depth.map(|store| DepthTarget {
                            view: &self.depth,
                            depth_ops: Some(Operations {
                                load: LoadOp::Clear(1.),
                                store,
                            }),
                            stencil_ops: None,
                        }),
                        timestamp_writes: None,
                        occlusion_query_set: None,
                    });
                    drop(pass);
                }
                // Only observe validated descriptors. Submitting this buffer would
                // clear the live targets and alter initialization tracking.
                drop(encoder.finish());
            }) else {
                break;
            };
            self.first_draws.pending.push((variant, draw));
        }
    }
}

#[cfg(all(test, feature = "render-allocation-audit"))]
#[test]
#[ignore = "requires a native Metal GPU and isolated HAL counters"]
fn neutral_tile_miss_preserves_live_pixels_without_spending_the_slot_early() {
    use crate::{
        package::GamePackage,
        runtime::Runtime,
        texture::TextureAsset,
        tilemap::{Layer, Tile},
    };
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use wgpu::hal::resource_audit::snapshot;
    let mut project = Project::new("Unfiltered stream".into(), "empty").unwrap();
    project.settings.two_dimensional = true;
    let tile = uuid::Uuid::new_v4();
    let png = include_bytes!("../../tests/fixtures/architecture-baseline/a.png");
    project.textures.insert(
        tile,
        TextureAsset::from_png("Tile.png".into(), png).unwrap(),
    );
    project.scene.tiles.push(Tile {
        cell: [64, 0],
        layer: Layer::Ground,
        texture: Some(tile),
        region: None,
    });
    let mut game = GamePackage::new(project);
    game.textures.insert(tile, STANDARD.encode(png));
    let mut runtime = Runtime::new(&game.project).unwrap();
    runtime.prepare_deployment().unwrap();
    let mut gpu = pollster::block_on(Renderer::offscreen(128, 96)).unwrap();
    let initial = View {
        grid: false,
        zoom: 2.,
        ..Default::default()
    };
    gpu.load_streamed_textures(&game).unwrap();
    gpu.prepare_deployment(&runtime, &initial, false).unwrap();
    let scene = runtime.presentation_snapshot_for(&initial);
    gpu.render(&scene, &initial, None).unwrap();
    gpu.wait_for_gpu();
    let empty = gpu.pixels().unwrap();
    assert_eq!(gpu.first_draws.pending.len(), 1);
    let far = View {
        center: [64.5, 0.5, 0.],
        ..initial
    };
    let scene = runtime.presentation_snapshot_for(&far);
    let before = snapshot();
    gpu.render(&scene, &far, None).unwrap();
    gpu.wait_for_gpu();
    assert_eq!(snapshot(), before);
    assert!(gpu.first_draws.pending.is_empty());
    let actual = gpu.pixels().unwrap();
    assert_ne!(empty, actual);
    let mut reference = pollster::block_on(Renderer::offscreen(128, 96)).unwrap();
    reference.load_textures(&game).unwrap();
    reference.render(&scene, &far, None).unwrap();
    assert_eq!(actual, reference.pixels().unwrap());
}
