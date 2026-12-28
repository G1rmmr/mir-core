//! The CPU half of a frame's scene geometry: draw order, quads and the batches that
//! become draw calls. Nothing here touches the GPU, so the batching that decides the
//! draw count is testable without an adapter.
use super::{Quad, RenderMode, quad};
use crate::{Scene, Shape, scene::WorldTransforms};
use glam::{Mat4, Vec3};
use std::ops::Range;
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum TextureSource {
    DebugWire,
    LightDepth,
    Asset(Uuid),
    Filtered(Uuid),
    Vector(usize),
    /// An atlas page; every packed texture on it shares this source and so one draw.
    Page(u16),
    /// Consecutive ordinary sprites using the immutable texture table.
    Bindless,
    Mapped(Option<Uuid>, [Option<Uuid>; 4]),
    Control(Uuid),
    /// Latest available capture for a scene camera, sampled by a world sprite.
    Viewport(Uuid),
    /// A screen-space panel sampling a camera capture.
    ViewportControl(Uuid),
    Reflection,
}

/// What a draw binds. Consecutive quads with the same style share one draw.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub(super) struct DrawStyle {
    pub texture: Option<TextureSource>,
    pub material: Option<usize>,
    pub blend: crate::BlendMode,
    pub msdf: bool,
}

/// Where a packed texture sits on its atlas page.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Placed {
    pub page: u16,
    /// Top left corner on the page, in pixels.
    pub origin: [u32; 2],
    pub page_size: [u32; 2],
    /// The logical texture's own size.
    pub size: [u32; 2],
}

/// A loaded texture: its logical size and, when packed, its atlas slot.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct TextureInfo {
    pub size: [u32; 2],
    pub placed: Option<Placed>,
}

/// The source that binds texture `id`: its atlas page when packed, otherwise itself.
pub(super) fn asset_source(id: Uuid, info: Option<TextureInfo>) -> TextureSource {
    match info.and_then(|info| info.placed) {
        Some(placed) => TextureSource::Page(placed.page),
        None => TextureSource::Asset(id),
    }
}

/// Renderer state the entity pass consults; the renderer implements it over its GPU
/// resources and tests over plain sets.
pub(super) trait Resources {
    fn filtered(&self, _id: Uuid) -> Option<&[[f32; 4]]> { None }
    fn vector_path(&mut self, path: &crate::vector_path::VectorPath, direct: bool, blend: crate::BlendMode, clip: Mat4) -> Result<(usize, bool), String>;
    /// A loaded texture, or None when it is missing.
    fn texture(&self, id: Uuid) -> Option<TextureInfo>;
    /// Pixel extent and normalized crop of the previous completed camera capture.
    fn viewport(&self, _id: Uuid) -> Option<(TextureInfo, [f32; 4])> { None }
    /// Whether a bind group combines `base` with the material parameter map `map`.
    fn mapped(&self, base: Option<Uuid>, maps: [Option<Uuid>; 4], smooth: bool) -> bool;
    /// The material pipeline slot of a custom 2D material program, if enabled.
    fn material_slot(&self, program: &crate::material::MaterialProgram) -> Option<usize>;
    /// Prepares the texture of a game control drawn with the clip transform `clip`.
    fn prepare_control(&mut self, id: Uuid, ui: &crate::UiControl, color: [f32; 4], clip: Mat4);
    fn control_is_msdf(&self, _id: Uuid) -> bool { false }
    /// Appends the first `count` light quads and their batch.
    fn lights(&mut self, list: &mut DrawList, count: usize);
}

/// Inputs of the entity pass that do not change while it runs.
pub(super) struct EntityPass {
    pub game: bool,
    pub selected: Option<Uuid>,
    pub two_dimensional: bool,
    pub projection: Mat4,
    pub light_count: usize,
}

/// Reused per-frame storage. The renderer reserves every vector at load, so building a
/// frame does not allocate.
#[derive(Default)]
pub(super) struct DrawList {
    pub quads: Vec<Quad>,
    pub batches: Vec<(Range<u32>, DrawStyle)>,
    pub order: Vec<usize>,
    /// Paint key of each entity by scene index, computed once before sorting.
    pub keys: Vec<(f32, i32, f32)>,
}

/// Draw calls a frame recorded, by pass. A batch is one draw call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameStats {
    /// Draws in the scene's color pass, the pass that shows the world.
    pub world_draws: u32,
    /// Draws in the water reflection source pass; 0 without water.
    pub reflection_draws: u32,
    /// Draws in the game controls pass.
    pub hud_draws: u32,
    /// Quads (two triangles each) in the frame's instance buffer.
    pub quads: u32,
    /// Logical sprite texture binding changes across the world and reflection passes.
    pub world_texture_bindings: u32,
    /// World and reflection draws that used the texture table.
    pub bindless_draws: u32,
}

/// The batches a world pass draws. The reflection source pass also skips game controls;
/// with a controls pass they are drawn there instead. Debug wires are always drawn there.
pub(super) fn world_batches(
    batches: &[(Range<u32>, DrawStyle)],
    reflect_pass: bool,
    hud: bool,
) -> impl Iterator<Item = &(Range<u32>, DrawStyle)> {
    indexed_world_batches(batches, reflect_pass, hud).map(|(_, batch)| batch)
}

pub(super) fn indexed_world_batches(
    batches: &[(Range<u32>, DrawStyle)],
    reflect_pass: bool,
    hud: bool,
) -> impl Iterator<Item = (usize, &(Range<u32>, DrawStyle))> {
    batches.iter().enumerate().filter(move |(_, (_, style))| is_world(style, reflect_pass, hud))
}

pub(super) fn is_world(style: &DrawStyle, reflect_pass: bool, hud: bool) -> bool {
    match style.texture {
        Some(TextureSource::DebugWire) => false,
        Some(TextureSource::Control(_) | TextureSource::ViewportControl(_)) => !(reflect_pass || hud),
        _ => true,
    }
}

/// The batches the game controls pass draws.
pub(super) fn hud_batches(
    batches: &[(Range<u32>, DrawStyle)],
) -> impl Iterator<Item = &(Range<u32>, DrawStyle)> {
    batches.iter().filter(|(_, style)| {
        matches!(style.texture, Some(TextureSource::DebugWire | TextureSource::Control(_) | TextureSource::ViewportControl(_)))
    })
}

impl DrawList {
    pub fn clear(&mut self) {
        self.quads.clear();
        self.batches.clear();
    }

    /// Closes the quads from quad `start` into a batch, extending the previous batch
    /// when it has the same style.
    pub fn batch(&mut self, start: u32, style: DrawStyle) {
        let end = self.quads.len() as u32;
        if start == end {
            return;
        }
        if let Some((range, previous)) = self.batches.last_mut()
            && *previous == style
        {
            range.end = end;
        } else {
            self.batches.push((start..end, style));
        }
    }

    /// Orders the drawable entities back to front by world depth, then by
    /// [`Scene::paint_order`], then by scene order.
    pub fn sort(
        &mut self,
        scene: &Scene,
        transforms: &WorldTransforms,
        mode: RenderMode<'_>,
        selected: Option<Uuid>,
    ) {
        self.order.clear();
        self.order.extend(
            scene
                .entities
                .iter()
                .enumerate()
                .filter(|(_, e)| match mode {
                    RenderMode::Game { .. } => true,
                    RenderMode::Editor { hidden } => {
                        selected == Some(e.id) || !hidden.contains(&e.id)
                    }
                })
                .filter_map(|(i, e)| e.visual.as_ref().map(|_| i)),
        );
        // Painting at equal depth never contradicts the depth test, so the depth buffer
        // (tiles, lights, water) keeps working. The document index preserves scene order
        // without a stable-sort scratch allocation.
        self.keys.clear();
        self.keys.resize(scene.entities.len() + scene.particle_draws.len(), (0., 0, 0.));
        for &i in &self.order {
            let root_y = transforms.at(transforms.root(scene, i)).w_axis.y;
            let (order, y) = scene.paint_order(&scene.entities[i], root_y);
            self.keys[i] = (transforms.at(i).w_axis.z, order, y);
        }
        // Particle rows follow their owner's visibility and paint order. The keys share
        // the same sort workspace but particles never enter the entity or transform arrays.
        let entity_count = scene.entities.len();
        for (i, particle) in scene.particle_draws.iter().enumerate() {
            let Some(owner_index) = transforms.entity_index(particle.owner) else {
                continue;
            };
            let owner = &scene.entities[owner_index];
            if owner.visual.is_none()
                || match mode {
                    RenderMode::Game { .. } => false,
                    RenderMode::Editor { hidden } => selected != Some(owner.id) && hidden.contains(&owner.id),
                }
            {
                continue;
            }
            let key = self.keys[owner_index];
            self.keys[entity_count + i] = (particle_matrix(particle, owner, transforms.at(owner_index)).w_axis.z, key.1, key.2);
            self.order.push(entity_count + i);
        }
        let keys = &self.keys;
        self.order.sort_unstable_by(|&a, &b| {
            let ((z_a, order_a, y_a), (z_b, order_b, y_b)) = (keys[a], keys[b]);
            z_a.total_cmp(&z_b)
                .then(order_a.cmp(&order_b))
                .then(y_a.total_cmp(&y_b))
                .then(a.cmp(&b))
        });
    }

    /// Appends the quads and batches of the entities in [`order`](Self::order). Lights are
    /// drawn before the first entity at or in front of the light plane. Returns whether any
    /// batch belongs to the game controls pass.
    pub fn entities(
        &mut self,
        scene: &Scene,
        transforms: &WorldTransforms,
        resources: &mut impl Resources,
        pass: &EntityPass,
    ) -> Result<bool, String> {
        let mut lights = Some(pass.light_count);
        let mut has_hud_draws = false;
        for slot in 0..self.order.len() {
            let entity_index = self.order[slot];
            if entity_index >= scene.entities.len() {
                if self.keys[entity_index].0 >= crate::effects::LIGHT_PLANE
                    && let Some(lights) = lights.take()
                {
                    resources.lights(self, lights);
                }
                let particle = &scene.particle_draws[entity_index - scene.entities.len()];
                let owner_index = transforms.entity_index(particle.owner).unwrap();
                self.particle(particle, &scene.entities[owner_index], transforms.at(owner_index), resources, scene.smooth_sprites)?;
                continue;
            }
            let entity = &scene.entities[entity_index];
            // Draw light into the background before translucent foreground sprites write depth.
            if transforms.at(entity_index).w_axis.z >= crate::effects::LIGHT_PLANE
                && let Some(lights) = lights.take()
            {
                resources.lights(self, lights);
            }

            let visual = entity.visual.as_ref().unwrap();
            let info = match visual.texture {
                Some(id) => Some(resources.texture(id)
                    .ok_or_else(|| format!("Texture is not loaded: {id}"))?),
                None => None,
            };
            let start = self.quads.len() as u32;
            let sliced = info
                .filter(|_| visual.is_sliced() && visual.shape == Shape::Sprite && entity.ui.is_none())
                .map(|info| {
                    let source = visual.region.map_or(info.size, |r| [r.width, r.height]);
                    (nine_slice(visual, source), source)
                });
            // An animation's trimmed frame and nine slices are not combined: slices draw the
            // whole source rectangle.
            let trim = if visual.shape == Shape::Sprite
                && entity.ui.is_none()
                && sliced.is_none()
                && !visual.repeats()
            {
                visual.render_trim
            } else {
                None
            };
            let mut color = visual.color;
            let mut matrix = transforms.at(entity_index);
            let pivot = visual.pivot_offset();
            if pivot != Vec3::ZERO {
                matrix *= Mat4::from_translation(pivot);
            }
            let matrix = matrix * Mat4::from_scale(Vec3::from(visual.size));
            let viewport = visual.viewport_texture.and_then(|id| resources.viewport(id));
            let mut cached_path = false;
            let texture = if let Shape::VectorPath { path, direct } = &visual.shape {
                let (slot, cached) = resources.vector_path(path, *direct, visual.blend, pass.projection * matrix)?;
                cached_path = cached;
                Some(TextureSource::Vector(slot))
            } else if let Some(id) = visual.viewport_texture {
                if viewport.is_none() {
                    // No completed active producer (editor view, scene switch or zero-sized viewport).
                    // A white dummy binding multiplied by black gives a defined fallback.
                    color[..3].fill(0.);
                }
                Some(if entity.ui.is_some() { TextureSource::ViewportControl(id) } else { TextureSource::Viewport(id) })
            } else if let Some(ui) = &entity.ui {
                resources.prepare_control(entity.id, ui, color, pass.projection * matrix);
                if !resources.control_is_msdf(entity.id) { color = [1., 1., 1., color[3]]; }
                Some(TextureSource::Control(entity.id))
            } else if crate::runtime::debug::is_wire(entity.id) {
                Some(TextureSource::DebugWire)
            } else {
                visual
                    .material
                    .map(|surface| surface.all_maps())
                    .filter(|maps| maps.iter().any(Option::is_some) && resources.mapped(visual.texture, *maps, scene.smooth_sprites))
                    .map(|maps| TextureSource::Mapped(visual.texture, maps))
                    .or_else(|| visual.texture.map(|id| asset_source(id, info)))
            };
            // Derived PMA textures never participate in atlas, material or bindless sampling.
            let filtered = if scene.smooth_sprites && pass.two_dimensional
                && visual.shape == Shape::Sprite && visual.blend == crate::BlendMode::Alpha
                && visual.region.is_none() && visual.material.is_none() && visual.material_program.is_none()
                && visual.render_protection.is_none() && trim.is_none() && sliced.is_none()
                && !visual.repeats() && entity.light.is_none()
                && let Some(TextureSource::Asset(id)) = texture
            {
                resources.filtered(id).map(|bounds| (id, bounds))
            } else { None };
            let texture = filtered.map(|(id, _)| TextureSource::Filtered(id)).or(texture);
            if pass.selected == Some(entity.id) {
                for v in color.iter_mut().take(3) {
                    *v = (*v + 0.22).min(1.);
                }
            }
            if let Some((([xs, ys], [us, vs]), _)) = sliced {
                for row in 0..3 {
                    for column in 0..3 {
                        let ([left, right], [top, bottom]) =
                            ([xs[column], xs[column + 1]], [ys[row], ys[row + 1]]);
                        if right <= left || bottom <= top {
                            continue;
                        }
                        quad(
                            &mut self.quads,
                            [
                                [left - 0.5, 0.5 - bottom, 0.],
                                [right - 0.5, 0.5 - bottom, 0.],
                                [right - 0.5, 0.5 - top, 0.],
                                [left - 0.5, 0.5 - top, 0.],
                            ],
                            matrix,
                            color,
                        );
                        self.quads.last_mut().unwrap().uv =
                            [us[column], vs[row], us[column + 1], vs[row + 1]];
                    }
                }
            } else if visual.shape == Shape::Sprite {
                let ordinary = [trim.unwrap_or([0., 0., 1., 1.])];
                let regions = filtered.map_or(&ordinary[..], |(_, parts)| parts);
                for &[mut left, mut top, mut right, mut bottom] in regions {
                    if visual.flip_x {
                        [left, right] = [1. - right, 1. - left];
                    }
                    if visual.flip_y {
                        [top, bottom] = [1. - bottom, 1. - top];
                    }
                    quad(
                        &mut self.quads,
                        [
                            [left - 0.5, 0.5 - bottom, 0.],
                            [right - 0.5, 0.5 - bottom, 0.],
                            [right - 0.5, 0.5 - top, 0.],
                            [left - 0.5, 0.5 - top, 0.],
                        ],
                        matrix,
                        color,
                    );
                    if filtered.is_some() {
                        // Later mirroring maps these positions back into the full image.
                        self.quads.last_mut().unwrap().uv = [left, top, right, bottom];
                    }
                }
            } else if visual.shape.is_planar_primitive() {
                if !visual.shape.planar_quads(|corners| {
                    quad(&mut self.quads, corners.map(|p| p.extend(0.).to_array()), matrix, color);
                }) {
                    return Err(format!("{}: invalid planar geometry", entity.name));
                }
            } else {
                for (corners, light) in CUBE_FACES {
                    quad(
                        &mut self.quads,
                        corners,
                        matrix,
                        [color[0] * light, color[1] * light, color[2] * light, color[3]],
                    );
                }
            }
            let quads = &mut self.quads[start as usize..];
            if let Some(m) = visual.material {
                use crate::authoring::Shader2D;
                let kind = match m.shader {
                    Shader2D::Standard => 1.,
                    Shader2D::Toon => 2.,
                    Shader2D::Unlit => 3.,
                };
                // The shader reads the kind modulo 4. Parameter maps on sRGB-only
                // devices also need the filter mode to interpolate the raw bytes.
                let kind = match texture {
                    Some(TextureSource::Mapped(_, [parameters, normal, extra, height])) => {
                        let parameter_flag = if parameters.is_some() { if scene.smooth_sprites { 8. } else { 4. } } else { 0. };
                        let normal_flag = if normal.is_some() { 16. } else { 0. };
                        let height_flag = if height.is_some() { 128. } else { 0. };
                        let smooth_flag = if scene.smooth_sprites && (normal.is_some() || height.is_some()) { 32. } else { 0. };
                        kind + parameter_flag + normal_flag + height_flag + smooth_flag + if extra.is_some() { 64. } else { 0. }
                    }
                    _ => kind,
                };
                for v in quads.iter_mut() {
                    v.surface = [kind, m.roughness, m.metallic, m.emission];
                    v.user_parameters = m.user_parameters;
                }
            }
            if let Some(albedo) = visual.bounce_albedo {
                for vertex in quads.iter_mut() {
                    vertex.bounce_albedo = albedo;
                }
            }
            if visual.unlit || entity.ui.is_some() || entity.light.is_some() || visual.viewport_texture.is_some() {
                let receives = if visual.viewport_texture.is_some() || crate::runtime::debug::is_overlay(entity.id) {
                    -1.
                } else {
                    0.
                };
                for vertex in quads.iter_mut() {
                    vertex.receives_light = receives;
                }
            } else if entity.body.is_some() {
                for vertex in quads.iter_mut() {
                    vertex.receives_light = (entity_index + 2) as f32;
                }
            }
            if visual.flip_x && (visual.texture.is_some() || visual.viewport_texture.is_some()) {
                for quad in quads.iter_mut() {
                    quad.map_uv(|u, v| [1. - u, v]);
                }
            }
            if visual.flip_y && (visual.texture.is_some() || visual.viewport_texture.is_some()) {
                for quad in quads.iter_mut() {
                    quad.map_uv(|u, v| [u, 1. - v]);
                }
            }
            if let Some([left, top, right, bottom]) = trim {
                for quad in quads.iter_mut() {
                    quad.map_uv(|u, v| [left + u * (right - left), top + v * (bottom - top)]);
                }
            }
            if let Some(bounds) = visual.render_protection {
                for vertex in quads.iter_mut() {
                    vertex.protected_uv = bounds;
                }
            }
            if let Some(light) = &entity.light {
                for vertex in quads.iter_mut() {
                    vertex.emission_or_relief = light.color[3].to_bits();
                }
            } else if let Some(surface) = visual.material {
                // A lit sprite never carries emitter intensity. Reuse its word with exact
                // zero/one and a 1/8192 world-unit or strength step, without larger quads.
                for vertex in quads.iter_mut() {
                    if vertex.receives_light > 0. && (vertex.surface[0] as u32 & 144) != 0 {
                        let normal = (surface.normal_strength * 8192.).round() as u32;
                        let height = (surface.height_strength * 8192.).round() as u32;
                        vertex.emission_or_relief = normal | (height << 16);
                    }
                }
            }
            if matches!(texture, Some(TextureSource::Vector(_))) {
                for vertex in quads.iter_mut() {
                    vertex.user_parameters[0] = if cached_path { 1. } else { 0. };
                }
            }
            let game_control = pass.game && entity.ui.is_some();
            let disc = if matches!(visual.shape, Shape::Circle { .. }) {
                Some(1.)
            } else if game_control {
                entity.disc_material.then_some(1.)
            } else if let Some(phase) = entity.water {
                Some(4. + phase.rem_euclid(std::f32::consts::TAU))
            } else if entity.glow {
                Some(2.)
            } else {
                entity.disc_material.then_some(1.)
            };
            if let Some(disc) = disc {
                for vertex in quads.iter_mut() {
                    vertex.disc = disc;
                }
            }
            let msdf = matches!(texture, Some(TextureSource::Control(_)))
                && resources.control_is_msdf(entity.id);
            if msdf {
                let outline = entity.ui.as_ref().and_then(|ui| ui.outline);
                let [r,g,b] = outline.map_or([0.;3], |o| o.color.map(|v| f32::from(v)/255.));
                for vertex in quads.iter_mut() {
                    vertex.disc = if disc == Some(1.) { -0.375 } else { -0.25 };
                    vertex.user_parameters = [outline.map_or(0., |o| f32::from(o.width_px.min(3))),r,g,b];
                }
            }
            let texture = if !game_control && entity.water.is_some() {
                Some(TextureSource::Reflection)
            } else {
                texture
            };
            // A repeating sprite's canvas spans several copies of the image; the shader
            // wraps them into the source rectangle.
            let repeat = (visual.repeats() && visual.shape == Shape::Sprite && entity.ui.is_none())
                .then_some(info)
                .flatten();
            if repeat.is_some() {
                let [x, y] = visual.repeat;
                for quad in quads.iter_mut() {
                    quad.map_uv(|u, v| [u * x, v * y]);
                    // Protected pixels are an animation frame's; a repeating sprite has none.
                    quad.protected_uv = [0.; 4];
                }
            }
            // Only a draw that binds the atlas page samples the packed slot; controls, water
            // and parameter-map draws keep the logical image's coordinates.
            let page = matches!(texture, Some(TextureSource::Page(_)));
            // Each slice samples only its own texels, so a rounding at a slice edge never
            // reaches the neighbouring slice, packed or not. Rectangles are in source pixels
            // here and move onto the sheet below.
            let mut slices = [[0u16; 4]; 9];
            if let Some((_, [width, height])) = sliced {
                for (rect, quad) in slices.iter_mut().zip(quads.iter()) {
                    let [u0, v0, u1, v1] = quad.uv;
                    // At least one texel, and never past the source when a squeezed border
                    // rounds to its far edge.
                    let texels = |a: f32, b: f32, side: u32| {
                        let side = side.max(1) as f32;
                        let start = (a.min(b) * side).round().min(side - 1.);
                        let end = (a.max(b) * side).round().clamp(start + 1., side);
                        [start, end - start]
                    };
                    let ([x, w], [y, h]) = (texels(u0, u1, width), texels(v0, v1, height));
                    *rect = [x, y, w, h].map(|v| v as u16);
                }
            }
            // Controls and reflections bind their own textures, not the sprite asset.
            let smooth = scene.smooth_sprites
                && matches!(texture, Some(TextureSource::Asset(_) | TextureSource::Page(_)));
            if page || smooth {
                map_texture(quads, visual.region, info, smooth)?;
            } else {
                if visual.region.is_some() || sliced.is_some() {
                    for quad in quads.iter_mut() {
                        quad.local = quad.uv;
                    }
                }
                if let Some(region) = visual.region {
                    map_region(quads, region, info.map(|info| info.size))?;
                }
            }
            if sliced.is_some() {
                for (rect, quad) in slices.iter().zip(quads.iter_mut()) {
                    // A standalone image has no sheet yet: its origin is the image's.
                    let [x, y, _, h] = quad.sheet;
                    if h & LINEAR != 0 {
                        // The filter clamps to this slice, not the entire sprite.
                        quad.map_uv(|u, v| [u - f32::from(rect[0]), v - f32::from(rect[1])]);
                    }
                    quad.sheet = [x + rect[0], y + rect[1], rect[2], rect[3] | (h & LINEAR)];
                }
            }
            if let Some(info) = repeat {
                for quad in quads.iter_mut() {
                    if quad.sheet[2] == 0 {
                        // A standalone image wraps within itself.
                        quad.sheet = [0, 0, info.size[0] as u16, info.size[1] as u16];
                    }
                    quad.sheet[2] |= REPEAT;
                }
            }
            if let Some((info, crop)) = viewport {
                // Keep the full-size capture UVs, and clamp texture sampling to the
                // fitted camera rectangle at the fragment stage (including HUD).
                map_viewport(quads, info.size, crop);
            }
            has_hud_draws |= matches!(
                texture,
                Some(TextureSource::Control(_) | TextureSource::ViewportControl(_) | TextureSource::DebugWire)
            );
            let material = visual
                .material_program
                .as_ref()
                .filter(|_| pass.two_dimensional)
                .and_then(|program| resources.material_slot(program));
            self.batch(start, DrawStyle {
                texture, material, blend: visual.blend,
                msdf: msdf && matches!(texture, Some(TextureSource::Control(_))),
            });
        }
        if let Some(lights) = lights.take() {
            resources.lights(self, lights);
        }
        Ok(has_hud_draws)
    }

    fn particle(
        &mut self,
        particle: &crate::ParticleDraw,
        owner: &crate::Entity,
        transform: Mat4,
        resources: &mut impl Resources,
        smooth: bool,
    ) -> Result<(), String> {
        let visual = owner.visual.as_ref().unwrap();
        let color = std::array::from_fn(|i| visual.color[i] * particle.color[i]);
        if color[3] == 0. || particle.size == 0. {
            return Ok(());
        }
        let info = visual.texture.map(|id| {
            resources.texture(id).ok_or_else(|| format!("Texture is not loaded: {id}"))
        }).transpose()?;
        let texture = visual.texture.map(|id| asset_source(id, info));
        let start = self.quads.len() as u32;
        let matrix = particle_matrix(particle, owner, transform)
            * Mat4::from_scale(Vec3::new(visual.size[0] * particle.size, visual.size[1] * particle.size, 1.));
        quad(&mut self.quads, [
            [-0.5, -0.5, 0.], [0.5, -0.5, 0.], [0.5, 0.5, 0.], [-0.5, 0.5, 0.],
        ], matrix, color);
        let q = self.quads.last_mut().unwrap();
        q.receives_light = 0.;
        q.disc = if owner.glow { 2. } else if owner.disc_material { 1. } else { 0. };
        if visual.texture.is_some() {
            if visual.flip_x {
                q.map_uv(|u,v| [1.-u,v]);
            }
            if visual.flip_y {
                q.map_uv(|u,v| [u,1.-v]);
            }
            map_texture(&mut self.quads[start as usize..], visual.region, info, smooth)?;
        }
        self.batch(start, DrawStyle { texture, material: None, blend: visual.blend, msdf: false });
        Ok(())
    }
}

fn particle_matrix(particle: &crate::ParticleDraw, owner: &crate::Entity, transform: Mat4) -> Mat4 {
    let mut matrix = transform * Mat4::from_translation(Vec3::new(
        particle.offset[0], particle.offset[1], 0.001,
    ));
    if owner.draw_layer.is_some() {
        matrix.w_axis.z = transform.w_axis.z;
    }
    matrix
}

/// Flag on a quad's sheet width: the canvas spans several copies of the sheet rectangle.
/// Sheet sides are at most MAX_TEXTURE_SIDE (2048), well below it.
pub(super) const REPEAT: u16 = 0x8000;
/// Flag on the height: uv is in texels relative to the slot, before linear filtering.
const LINEAR: u16 = 0x8000;

/// The column and row edges of a nine-sliced sprite on its canvas, then on its source
/// image, both from 0 to 1 with rows from the top. Mirroring swaps the borders here and
/// the texture coordinates later, as for a whole sprite.
fn nine_slice(visual: &crate::Visual, [width, height]: [u32; 2]) -> ([[f32; 4]; 2], [[f32; 4]; 2]) {
    let [mut left, mut top, mut right, mut bottom] = visual.nine_slice.map(|v| v as f32);
    if visual.flip_x {
        std::mem::swap(&mut left, &mut right);
    }
    if visual.flip_y {
        std::mem::swap(&mut top, &mut bottom);
    }
    // Two borders wider than their side share it in proportion.
    let fit = |a: f32, b: f32, side: f32| {
        let scale = (side / (a + b)).min(1.);
        (a * scale, b * scale)
    };
    let [width, height] = [width.max(1) as f32, height.max(1) as f32];
    let ((left, right), (top, bottom)) = (fit(left, right, width), fit(top, bottom, height));
    let [size_x, size_y] = [visual.size[0].abs().max(f32::EPSILON), visual.size[1].abs().max(f32::EPSILON)];
    // A source pixel spans the smaller of the two stretches in the world.
    let pixel = (size_x / width).min(size_y / height);
    let (canvas_left, canvas_right) = fit(left * pixel / size_x, right * pixel / size_x, 1.);
    let (canvas_top, canvas_bottom) = fit(top * pixel / size_y, bottom * pixel / size_y, 1.);
    let edges = |a: f32, b: f32| [0., a, 1. - b, 1.];
    (
        [edges(canvas_left, canvas_right), edges(canvas_top, canvas_bottom)],
        [edges(left / width, right / width), edges(top / height, bottom / height)],
    )
}

/// Maps a sprite or tile canvas, after trim and mirroring, to the texels it samples: the
/// region of its image when it has one, then the image's slot when it is packed.
fn map_viewport(quads: &mut [Quad], [w, h]: [u32; 2], [u0,v0,u1,v1]: [f32;4]) {
    let span = [u1-u0, v1-v0];
    if w == 0 || h == 0 || span[0] <= 0. || span[1] <= 0. {
        return;
    }
    let width = (w as f32 / span[0]).round();
    let height = (h as f32 / span[1]).round();
    let x = (u0 * width).round() as u16;
    let y = (v0 * height).round() as u16;
    // The renderer clamps camera render surfaces to the adapter's 2D dimension
    // limit. The sheet field uses positive dimensions for clamped coordinates.
    let region = [x,y,w.min(0x7fff) as u16,h.min(0x7fff) as u16];
    for quad in quads {
        quad.local = quad.uv;
        quad.sheet = region;
        quad.map_uv(|u,v| [u0 + u * span[0], v0 + v * span[1]]);
    }
}

pub(super) fn map_texture(
    quads: &mut [Quad],
    region: Option<crate::texture::TextureRegion>,
    info: Option<TextureInfo>,
    smooth: bool,
) -> Result<(), String> {
    let Some(info) = info.filter(|info| smooth || info.placed.is_some()) else {
        return match region {
            Some(region) => map_region(quads, region, info.map(|info| info.size)),
            None => Ok(()),
        };
    };
    for quad in quads.iter_mut() {
        quad.local = quad.uv;
    }
    let [width, height] = info.size;
    if let Some(region) = region {
        map_region(quads, region, Some(info.size))?;
    }
    let region = region.unwrap_or(crate::texture::TextureRegion { x: 0, y: 0, width, height });
    let [x, y] = info.placed.map_or([0, 0], |slot| slot.origin);
    let mut sheet = [x + region.x, y + region.y, region.width, region.height].map(|v| v as u16);
    if smooth {
        // Interpolate the same values whether or not this image is packed. Keep the
        // integer page offset out of interpolation, even for mirrored or trimmed UVs.
        sheet[3] |= LINEAR;
        for quad in quads {
            quad.image_uv = quad.uv;
            quad.uv = quad.local;
            quad.map_uv(|u, v| [u * region.width as f32, v * region.height as f32]);
            quad.sheet = sheet;
        }
    } else if let Some(placed) = info.placed {
        let [page_width, page_height] = placed.page_size.map(|v| v as f32);
        for quad in quads {
            quad.image_uv = quad.uv;
            quad.map_uv(|u, v| {
                [(x as f32 + u * width as f32) / page_width, (y as f32 + v * height as f32) / page_height]
            });
            quad.sheet = sheet;
        }
    }
    Ok(())
}

/// Embed a local sprite or tile canvas in a sheet after trim and mirroring.
pub(super) fn map_region(
    quads: &mut [Quad],
    region: crate::texture::TextureRegion,
    size: Option<[u32; 2]>,
) -> Result<(), String> {
    let [width, height] = size.ok_or_else(|| "Region needs a loaded texture".to_owned())?;
    let [x, y, right, bottom] = region.uv(width, height)?;
    let map = |u, v| [x + u * (right - x), y + v * (bottom - y)];
    // Validated against an actual PNG of at most MAX_TEXTURE_SIDE (2048).
    let sheet = [region.x, region.y, region.width, region.height].map(|v| v as u16);
    for quad in quads {
        quad.sheet = sheet;
        quad.map_uv(map);
        if quad.protected_uv != [0.; 4] {
            let [u0, v0, u1, v1] = quad.protected_uv;
            let [left, top] = map(u0, v0);
            let [right, bottom] = map(u1, v1);
            quad.protected_uv = [left, top, right, bottom];
        }
    }
    Ok(())
}

/// The six faces of a unit cube and the shade of each.
const CUBE_FACES: [([[f32; 3]; 4], f32); 6] = [
    ([[-0.5, -0.5, 0.5], [0.5, -0.5, 0.5], [0.5, 0.5, 0.5], [-0.5, 0.5, 0.5]], 1.0),
    ([[0.5, -0.5, -0.5], [-0.5, -0.5, -0.5], [-0.5, 0.5, -0.5], [0.5, 0.5, -0.5]], 0.55),
    ([[-0.5, 0.5, 0.5], [0.5, 0.5, 0.5], [0.5, 0.5, -0.5], [-0.5, 0.5, -0.5]], 1.2),
    ([[-0.5, -0.5, -0.5], [0.5, -0.5, -0.5], [0.5, -0.5, 0.5], [-0.5, -0.5, 0.5]], 0.4),
    ([[0.5, -0.5, 0.5], [0.5, -0.5, -0.5], [0.5, 0.5, -0.5], [0.5, 0.5, 0.5]], 0.75),
    ([[-0.5, -0.5, -0.5], [-0.5, -0.5, 0.5], [-0.5, 0.5, 0.5], [-0.5, 0.5, -0.5]], 0.65),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Entity, Project, UiKind, texture::TextureRegion};

    /// The coordinates the vertex shader gives a quad's six vertices, in draw order.
    fn vertex_uvs(rect: [f32; 4]) -> [[f32; 2]; 6] {
        [0, 1, 2, 0, 2, 3].map(|corner| {
            let [u, v] = [[0, 1], [1, 1], [1, 0], [0, 0]][corner];
            [rect[if u == 1 { 2 } else { 0 }], rect[if v == 1 { 3 } else { 1 }]]
        })
    }

    /// Every texture has `size`; with `packed`, texture n sits in the n-th 6x6 cell of a
    /// 240x48 page, behind a one pixel gutter.
    struct TestResources {
        size: Option<[u32; 2]>,
        packed: bool,
    }

    fn cell(id: Uuid) -> [u32; 2] {
        let n = id.as_u128() as u32 - 1;
        [n % 40 * 6 + 1, n / 40 * 6 + 1]
    }

    impl Resources for TestResources {
        fn vector_path(&mut self, _: &crate::vector_path::VectorPath, _: bool, _: crate::BlendMode, _: Mat4) -> Result<(usize, bool), String> {
            Ok((0, false))
        }
        fn texture(&self, id: Uuid) -> Option<TextureInfo> {
            let size = self.size?;
            let placed = self.packed.then(|| Placed {
                page: 0,
                origin: cell(id),
                page_size: [240, 48],
                size,
            });
            Some(TextureInfo { size, placed })
        }
        fn viewport(&self, _: Uuid) -> Option<(TextureInfo, [f32; 4])> {
            Some((TextureInfo { size: [32, 16], placed: None }, [0.25, 0.5, 0.75, 1.]))
        }
            fn mapped(&self, _: Option<Uuid>, _: [Option<Uuid>; 4], _: bool) -> bool {
            false
        }
        fn material_slot(&self, _: &crate::material::MaterialProgram) -> Option<usize> {
            None
        }
        fn prepare_control(&mut self, _: Uuid, _: &crate::UiControl, _: [f32; 4], _: Mat4) {}
        fn lights(&mut self, _: &mut DrawList, count: usize) {
            assert_eq!(count, 0);
        }
    }

    fn try_build(scene: &Scene, size: Option<[u32; 2]>) -> Result<(DrawList, bool), String> {
        build_with(scene, TestResources { size, packed: false })
    }

    fn build_with(scene: &Scene, mut resources: TestResources) -> Result<(DrawList, bool), String> {
        let mut transforms = WorldTransforms::default();
        transforms.update(scene);
        transforms.apply_draw_layers(scene);
        let mut list = DrawList::default();
        list.sort(scene, &transforms, RenderMode::Game {
            quad_slot: None,
            retain_matching_pixels: false,
        }, None);
        let pass = EntityPass {
            game: true,
            selected: None,
            two_dimensional: true,
            projection: Mat4::IDENTITY,
            light_count: 0,
        };
        let hud = list.entities(scene, &transforms, &mut resources, &pass)?;
        Ok((list, hud))
    }

    fn build(scene: &Scene) -> (DrawList, bool) {
        try_build(scene, Some([32, 16])).unwrap()
    }

    fn sprites(count: usize) -> Scene {
        let mut scene = Project::new("Sprites".into(), "empty").unwrap().scene;
        scene.entities.clear();
        scene.entities.extend((0..count).map(|i| {
            let mut sprite = Entity::sprite("Sprite", [i as f32 * 0.1, 0., 0.], [1.; 3], [1.; 4]);
            sprite.visual.as_mut().unwrap().texture = Some(Uuid::from_u128(1));
            sprite
        }));
        scene
    }

    #[test]
    fn particles_batch_as_quads_without_entity_rows() {
        let mut scene = sprites(1);
        let owner = scene.entities[0].id;
        scene.particle_draws = (0..128).map(|i| crate::ParticleDraw {
            owner,
            offset: [i as f32, 0.],
            color: [0.5, 0.25, 1., 0.5],
            size: 0.5,
        }).collect();
        let (list, hud) = build(&scene);
        assert!(!hud);
        assert_eq!(scene.entities.len(), 1);
        assert_eq!(list.quads.len(), 129);
        let mut batches = world_batches(&list.batches, false, false);
        assert_eq!(batches.next().unwrap().0, 0..129);
        assert!(batches.next().is_none());
        assert_eq!(list.quads[1].corners[0], [-0.25, -0.25, 0.001]);
        assert_eq!(list.quads[1].color, [0.5, 0.25, 1., 0.5]);
        scene.entities[0].visual = None;
        let (list, _) = build(&scene);
        assert!(list.order.is_empty());
        assert!(list.quads.is_empty());
    }

    #[test]
    fn planar_shapes_share_batches_and_use_the_world_transform_and_layer() {
        let project = crate::shape_geometry::fixture();
        let (list, has_hud) = build(&project.scene);
        assert!(!has_hud);
        assert_eq!(list.order, [0, 1, 2, 3]);
        // One line quad, two polyline quads, four polygon triangles, one disc quad.
        assert_eq!(list.quads.len(), 8);
        assert_eq!(list.batches.len(), 1);
        let line = &project.scene.entities[0];
        let transformed = project.scene.draw_matrix_2d(line, line.transform.matrix())
            .transform_point3(Vec3::new(-0.8, -0.2, 0.));
        assert_eq!(list.quads[0].corners[0], transformed.to_array());
        assert_eq!(list.quads.last().unwrap().disc, 1.);
        assert!(list.quads[..7].iter().all(|q| q.disc == 0.));
    }

    #[test]
    fn viewport_crops_image_and_separates_world_and_hud_batches() {
        let mut project = Project::new("Viewport draws".into(), "empty").unwrap();
        let id = Uuid::from_u128(1);
        let mut sprite = Entity::sprite("Monitor", [0.;3], [1.;3], [1.;4]);
        sprite.visual.as_mut().unwrap().viewport_texture = Some(id);
        let mut panel = Entity::ui_control(UiKind::Panel, [0.;3]);
        panel.visual.as_mut().unwrap().viewport_texture = Some(id);
        project.scene.entities.extend([sprite,panel]);
        let (list,hud) = build(&project.scene);
        assert!(hud);
        assert_eq!(list.batches.len(),2);
        assert!(list.batches.iter().any(|(_,s)| s.texture == Some(TextureSource::Viewport(id))));
        assert!(list.batches.iter().any(|(_,s)| s.texture == Some(TextureSource::ViewportControl(id))));
        assert_eq!(world_batches(&list.batches,false,true).count(),1);
        assert_eq!(hud_batches(&list.batches).count(),1);
        for quad in &list.quads {
            assert_eq!(quad.uv,[0.25,0.5,0.75,1.]);
            assert_eq!(quad.sheet,[16,16,32,16]);
            assert_eq!(quad.receives_light,-1.);
        }
    }

    #[test]
    fn batching_depends_on_texture_identity_and_preserves_sprite_uvs() {
        for cropped in [false, true] {
            let mut scene = sprites(300);
            if cropped {
                for (i, sprite) in scene.entities.iter_mut().enumerate() {
                    sprite.visual.as_mut().unwrap().region = Some(TextureRegion {
                        x: i as u32 % 32,
                        y: i as u32 / 32,
                        width: 1,
                        height: 1,
                    });
                }
            }
            let (list, hud) = build(&scene);
            assert!(!hud);
            assert_eq!(list.quads.len(), 300);
            let mut draws = world_batches(&list.batches, false, false);
            assert_eq!(draws.next().unwrap().0, 0..300);
            assert!(draws.next().is_none());

            for (i, quad) in list.quads.iter().enumerate() {
                let x = i as u16 % 32;
                let y = i as u16 / 32;
                let corners = [(0, 1), (1, 1), (1, 0), (0, 1), (1, 0), (0, 0)];
                for (vertex_uv, (u, v)) in vertex_uvs(quad.uv).into_iter().zip(corners) {
                    let (sheet, uv) = if cropped {
                        ([x, y, 1, 1], [(x + u) as f32 / 32., (y + v) as f32 / 16.])
                    } else {
                        ([0; 4], [u as f32, v as f32])
                    };
                    assert_eq!(
                        (quad.sheet, vertex_uv),
                        (sheet, uv),
                        "sprite {i}, cropped={cropped}"
                    );
                }
            }

            // Only the texture IDs change. Each draw must now cover its own quad.
            for (i, sprite) in scene.entities.iter_mut().enumerate() {
                sprite.visual.as_mut().unwrap().texture = Some(Uuid::from_u128(i as u128 + 1));
            }
            let (list, _) = build(&scene);
            let ranges = world_batches(&list.batches, false, false).map(|(range, _)| range.clone());
            assert!(
                ranges.eq((0..300).map(|i| i..i + 1)),
                "cropped={cropped}"
            );
        }
    }

    #[test]
    fn packed_textures_share_one_draw_and_sample_their_own_page_slot() {
        let mut scene = sprites(300);
        for (i, sprite) in scene.entities.iter_mut().enumerate() {
            let visual = sprite.visual.as_mut().unwrap();
            visual.texture = Some(Uuid::from_u128(i as u128 + 1));
            // Every third sprite draws a 2x2 region of its 4x4 image.
            if i % 3 == 0 {
                visual.region = Some(TextureRegion { x: 1, y: 2, width: 2, height: 2 });
            }
        }
        let packed = TestResources { size: Some([4, 4]), packed: true };
        let (list, _) = build_with(&scene, packed).unwrap();
        let draws: Vec<_> = world_batches(&list.batches, false, false).collect();
        assert_eq!(draws.len(), 1);
        assert_eq!(draws[0].0, 0..300);
        assert_eq!(draws[0].1.texture, Some(TextureSource::Page(0)));
        for (i, quad) in list.quads.iter().enumerate() {
            let [x, y] = cell(Uuid::from_u128(i as u128 + 1));
            let (sheet, uv0) = if i % 3 == 0 {
                ([x + 1, y + 2, 2, 2], [(x + 1) as f32 / 240., (y + 4) as f32 / 48.])
            } else {
                ([x, y, 4, 4], [x as f32 / 240., (y + 4) as f32 / 48.])
            };
            assert_eq!(quad.sheet, sheet.map(|v| v as u16), "sprite {i}");
            assert!(quad.image_uv.iter().all(|&v| v >= 0.), "sprite {i}");
            assert_eq!(vertex_uvs(quad.uv)[0], uv0, "sprite {i}");
            // The same coordinates the image would get on its own, and the canvas corner.
            let image_uv = if i % 3 == 0 { [0.25, 1.] } else { [0., 1.] };
            assert_eq!(
                (vertex_uvs(quad.image_uv)[0], vertex_uvs(quad.local)[0]),
                (image_uv, [0., 1.]),
                "sprite {i}"
            );
        }
        // The same sprites without an atlas still bind each image on its own.
        let standalone = TestResources { size: Some([4, 4]), packed: false };
        let (list, _) = build_with(&scene, standalone).unwrap();
        assert_eq!(world_batches(&list.batches, false, false).count(), 300);
        assert!(list.quads.iter().all(|quad| quad.image_uv == [-1.; 4]));
        // Draws that do not bind the page keep the logical image's coordinates.
        let mut others = sprites(1);
        others.entities[0].water = Some(0.);
        let mut control = Entity::ui_control(UiKind::Button, [0., 0., 0.5]);
        if let Some(visual) = control.visual.as_mut() {
            visual.texture = Some(Uuid::from_u128(2));
        }
        others.entities.push(control);
        let packed = TestResources { size: Some([4, 4]), packed: true };
        let (list, _) = build_with(&others, packed).unwrap();
        assert!(list.batches.iter().all(|(_, style)| !matches!(style.texture, Some(TextureSource::Page(_)))));
        assert!(list.quads.iter().all(|quad| quad.image_uv == [-1.; 4] && quad.sheet == [0; 4]));
        assert_eq!(vertex_uvs(list.quads[0].uv)[0], [0., 1.]);
        // A region outside the image is refused before it reaches the page.
        scene.entities[1].visual.as_mut().unwrap().region =
            Some(TextureRegion { x: 3, y: 0, width: 2, height: 1 });
        let packed = TestResources { size: Some([4, 4]), packed: true };
        assert!(build_with(&scene, packed).is_err());
    }

    #[test]
    fn linear_filter_interpolates_identical_texels_before_the_page_offset() {
        let mut scene = sprites(3);
        scene.smooth_sprites = true;
        for (i, entity) in scene.entities.iter_mut().enumerate() {
            let visual = entity.visual.as_mut().unwrap();
            visual.texture = Some(Uuid::from_u128(300));
            visual.flip_x = true;
            visual.flip_y = true;
            match i {
                0 => visual.render_trim = Some([0.2, 0.25, 1., 0.75]),
                1 => {
                    visual.region = Some(TextureRegion { x: 1, y: 0, width: 3, height: 3 });
                    visual.repeat = [1.5, 2.];
                }
                _ => visual.nine_slice = [1; 4],
            }
        }
        let draw = |packed| build_with(&scene, TestResources { size: Some([4, 4]), packed }).unwrap().0;
        let png = draw(false);
        let page = draw(true);
        let [x, y] = cell(Uuid::from_u128(300)).map(|v| v as u16);
        assert_eq!(png.quads.len(), 11);
        assert_eq!(page.quads.len(), png.quads.len());
        for (original, packed) in png.quads.iter().zip(&page.quads) {
            assert_eq!(packed.uv, original.uv);
            assert_eq!(packed.local, original.local);
            assert_eq!(packed.image_uv, original.image_uv);
            let [u, v, w, h] = original.sheet;
            assert_eq!(packed.sheet, [u + x, v + y, w, h]);
            assert_ne!(h & LINEAR, 0);
        }
        assert_eq!(png.quads[1].sheet, [1, 0, 3 | REPEAT, 3 | LINEAR]);
        for slice in &page.quads[2..] {
            let [_, _, width, height] = slice.sheet;
            let [u, v, right, bottom] = slice.uv;
            assert_eq!([u, v], [f32::from(width), f32::from(height & !LINEAR)]);
            assert_eq!([right, bottom], [0., 0.]);
        }
    }

    #[test]
    fn trimmed_sprite_uses_local_coordinates_and_requires_a_valid_image() {
        let mut scene = sprites(1);
        let error = try_build(&scene, None).err().expect("missing image");
        assert!(error.contains(&Uuid::from_u128(1).to_string()), "{error}");

        // Trim, flip and protection are relative to an 8x4 canvas, not its sheet.
        let visual = scene.entities[0].visual.as_mut().unwrap();
        visual.flip_x = true;
        visual.render_trim = Some([0.25, 0.25, 1., 0.75]);
        visual.render_protection = Some([0.25, 0.25, 0.5, 0.75]);
        let region = TextureRegion {
            x: 8,
            y: 4,
            width: 8,
            height: 4,
        };
        visual.region = Some(region);
        let (list, _) = build(&scene);
        assert_eq!(list.quads.len(), 1);
        assert_eq!(vertex_uvs(list.quads[0].uv)[0], [16. / 32., 7. / 16.]);
        assert_eq!(vertex_uvs(list.quads[0].uv)[2], [10. / 32., 5. / 16.]);
        assert_eq!(list.quads[0].protected_uv, [10. / 32., 5. / 16., 12. / 32., 7. / 16.]);
        assert!(try_build(&scene, Some([15, 8])).is_err());
        scene.entities[0].visual.as_mut().unwrap().texture = None;
        assert!(try_build(&scene, None).is_err());

        let visual = scene.entities[0].visual.as_mut().unwrap();
        visual.texture = Some(Uuid::from_u128(1));
        visual.region = None;
        let (full, _) = build(&scene);
        assert_eq!(full.quads.len(), 1);
        assert_eq!(list.quads[0].corners, full.quads[0].corners);
    }

    #[test]
    fn depth_orders_draws_and_a_different_texture_between_splits_the_batch() {
        let mut scene = sprites(4);
        // Last in the document but furthest back, so it draws first.
        scene.entities[3].transform.position[2] = -1.;
        let (list, _) = build(&scene);
        assert_eq!(list.order, [3, 0, 1, 2]);
        assert_eq!(world_batches(&list.batches, false, false).count(), 1);

        scene.entities[1].visual.as_mut().unwrap().texture = Some(Uuid::from_u128(2));
        let (list, _) = build(&scene);
        let draws: Vec<_> = world_batches(&list.batches, false, false)
            .map(|(range, _)| range.len())
            .collect();
        assert_eq!(draws, [2, 1, 1]);
    }

    #[test]
    fn order_in_layer_and_y_sort_paint_within_one_depth() {
        use crate::tilemap::Layer;
        let mut scene = sprites(4);
        // All on the ground layer, so all share its depth.
        for (e, y) in scene.entities.iter_mut().zip([0., 2., 1., 3.]) {
            e.draw_layer = Some(Layer::Ground);
            e.transform.position[1] = y;
        }
        assert_eq!(build(&scene).0.order, [0, 1, 2, 3]);
        let ground = scene.layers.iter_mut().find(|l| l.id == Layer::Ground).unwrap();
        ground.y_sort = true;
        // The flag survives saving even when the layers are otherwise the defaults.
        let saved: Scene = serde_json::from_value(serde_json::to_value(&scene).unwrap()).unwrap();
        assert!(saved.layers.iter().any(|l| l.id == Layer::Ground && l.y_sort));
        // Higher sprites first, so the lowest covers the rest.
        assert_eq!(build(&scene).0.order, [3, 1, 2, 0]);
        // A part sorts at its topmost parent's Y and keeps scene order within the group.
        let mut arm = scene.entities[1].clone();
        arm.id = Uuid::from_u128(9);
        arm.parent = Some(scene.entities[0].id);
        arm.transform.position[1] = 5.;
        scene.entities.push(arm);
        assert_eq!(build(&scene).0.order, [3, 1, 2, 0, 4]);
        scene.entities.pop();
        scene.entities[3].visual.as_mut().unwrap().sort_order = 1;
        scene.entities[0].visual.as_mut().unwrap().sort_order = -1;
        assert_eq!(build(&scene).0.order, [0, 1, 2, 3]);
        // A layer further back still draws first whatever its order.
        scene.entities[3].draw_layer = Some(Layer::Background);
        assert_eq!(build(&scene).0.order, [3, 0, 1, 2]);
    }

    #[test]
    fn game_controls_leave_the_world_pass_when_a_controls_pass_draws_them() {
        let mut scene = sprites(2);
        scene
            .entities
            .push(Entity::ui_control(UiKind::Button, [0., 0., 0.5]));
        let (list, hud) = build(&scene);
        assert!(hud);
        assert_eq!(world_batches(&list.batches, false, true).count(), 1);
        assert_eq!(hud_batches(&list.batches).count(), 1);
        // Without a controls pass the world pass draws the control, but never into reflections.
        assert_eq!(world_batches(&list.batches, false, false).count(), 2);
        assert_eq!(world_batches(&list.batches, true, false).count(), 1);
    }
}
