//! Serializable effects and light visibility shared by the desktop and standalone renderer.
use crate::Scene;
use glam::{Vec2, Vec3};
use serde::{Deserialize, Serialize};
/// Dash ability of a player-controlled sprite, with its afterimage trail.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Dash2D {
    /// RGBA color of the trail ribbon, each component in `[0, 1]`; defaults to none, which draws opaque black.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ribbon_color: Option<[f32; 4]>,
    /// Dash speed in world units per second, in `[0.1, 100]`.
    pub speed: f32,
    /// Dash length in seconds, in `[0.01, 2]`.
    pub duration: f32,
}
impl Default for Dash2D {
    fn default() -> Self {
        Self {
            ribbon_color: None,
            speed: 18.,
            duration: 0.18,
        }
    }
}
/// 2D light attached to an entity, casting soft shadows from bodies and ground tiles.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Light2D {
    /// Width in world units of a parallel beam along local -Y, in `[0.05, 64]`; defaults to none, a point light.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel_width: Option<f32>,
    /// Full opening angle about local -Y. Zero is an omnidirectional light.
    #[serde(default, skip_serializing_if = "crate::scene::is_zero")]
    pub beam_angle: f32,
    /// Height of the point emitter above the 2D surface, in world units, 0.01-64.
    #[serde(default = "default_light_height", skip_serializing_if = "is_default_light_height")]
    pub height: f32,
    /// Reach in world units, in `[0.1, 64]`.
    pub radius: f32,
    /// RGBA color, each component in `[0, 1]`.
    pub color: [f32; 4],
}
fn default_light_height() -> f32 { 1. }
fn is_default_light_height(value: &f32) -> bool { *value == default_light_height() }
impl Default for Light2D {
    fn default() -> Self {
        Self {
            parallel_width: None,
            beam_angle: 0.,
            height: default_light_height(),
            radius: 5.,
            color: [1., 0.73, 0.39, 0.78],
        }
    }
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
/// Scene-wide graphics effect switches; every field defaults to off.
pub struct Graphics2D {
    /// Global illumination: light bounced off lit surfaces. Applies only in the 2D view.
    pub gi: bool,
    /// Ambient occlusion. Applies only in the 2D view.
    pub ao: bool,
    /// Bloom around emissive pixels. Requires the `post-fx` feature.
    pub bloom: bool,
    /// Anti-aliasing filter. Requires the `post-fx` feature.
    pub aa: bool,
}
impl Graphics2D {
    /// Returns true when every effect is off.
    pub fn disabled(&self) -> bool {
        *self == Self::default()
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
/// One switch of [`Graphics2D`], as named by UI toggle buttons and sequence effect cues.
pub enum GraphicsEffect {
    /// [`Graphics2D::gi`].
    Gi,
    /// [`Graphics2D::ao`].
    Ao,
    /// [`Graphics2D::bloom`].
    Bloom,
    /// [`Graphics2D::aa`].
    Aa,
}
impl GraphicsEffect {
    /// Returns whether this effect is on in `settings`.
    pub fn enabled(self, settings: Graphics2D) -> bool {
        match self {
            Self::Gi => settings.gi,
            Self::Ao => settings.ao,
            Self::Bloom => settings.bloom,
            Self::Aa => settings.aa,
        }
    }
    /// Returns the flag for this effect in `settings`.
    pub fn switch(self, settings: &mut Graphics2D) -> &mut bool {
        match self {
            Self::Gi => &mut settings.gi,
            Self::Ao => &mut settings.ao,
            Self::Bloom => &mut settings.bloom,
            Self::Aa => &mut settings.aa,
        }
    }
}
/// Number of active lights in an unconfigured project.
pub const DEFAULT_LIGHT_LIMIT: usize = 4;
/// Maximum simultaneous 2D lights supported by the portable uniform/shadow layout.
pub const MAX_LIGHT_LIMIT: usize = 16;

pub(crate) const SHADOW_SAMPLES: usize = 512;

/// Polar shadow map of one light: the distance to the nearest blocker for each sample direction.
///
/// Parallel beams sample across the beam width instead of around the center.
#[derive(Clone, Default, PartialEq)]
pub struct ShadowMap {
    /// World axis and tangent of the nominal half opening angle.
    pub cone: Option<(Vec2, f32)>,
    /// Light position in world units.
    pub center: Vec2,
    /// Light reach in world units.
    pub radius: f32,
    /// Emitter height, independent of the planar shadow footprint.
    pub height: f32,
    /// Light RGBA color.
    pub color: [f32; 4],
    /// Distance in world units to the nearest blocker per sample; `radius` where nothing blocks.
    pub depths: Vec<f32>,
    /// Owner of the nearest blocker and depth of the nearest distinct blocker.
    pub blockers: Vec<(u32, f32)>,
}
impl ShadowMap {
    /// Returns the world point at depth sample `i` (wrapped) along its radial direction.
    ///
    /// Meaningful only for radial maps; parallel-beam samples are not radial.
    pub fn edge(&self, i: usize) -> Vec2 {
        let i = i % self.depths.len();
        self.center
            + Vec2::from_angle(i as f32 * std::f32::consts::TAU / self.depths.len() as f32)
                * self.depths[i]
    }
}
/// Visibility of a disk emitter projected into the polar blocker map. Depths and
/// source radius here are in units of the light's support radius.
impl ShadowMap {
    /// Normalized angular and radial falloff before shadowing.
    fn envelope(&self, delta: Vec2, r: f32) -> f32 {
        let t = ((r - 0.34) / 0.66).clamp(0., 1.);
        let tail = 1. - t * t * (3. - 2. * t);
        let falloff = if let Some((axis, spread)) = self.cone {
            let down = axis.dot(delta);
            let side = axis.perp_dot(delta);
            let forward = (down / 0.035 + 1.).clamp(0., 1.);
            if spread < 0. {
                let edge = (1. - side.abs() / (-spread)).clamp(0., 1.);
                return if (0.0..1.0).contains(&down) {
                    edge * edge * (3. - 2. * edge) * (1. - down * down)
                } else {
                    0.
                };
            }
            let sigma = 0.022 + down.max(0.) * (0.51 + 0.30 * down.max(0.)) * spread;
            let profile = (-0.5 * (side / sigma).powi(2)).exp();
            forward * forward * (3. - 2. * forward) * profile / (1. + 4.5 * r * r)
        } else {
            (-4.8 * r * r).exp()
        };
        falloff * tail
    }
    /// Directional haze is fixed to the hood; blockers shadow the receiving surfaces.
    pub fn background_light(&self, local: Vec2) -> f32 {
        if self.cone.is_some() {
            0.16 * (-9. * local.length()).exp() * self.envelope(local, local.length())
        } else {
            self.illumination(self.center + local * self.radius)
        }
    }
    /// Returns the shadowed light intensity at a world point; zero at and beyond the radius.
    pub fn illumination(&self, point: Vec2) -> f32 {
        self.surface_illumination(point, 0)
    }
    pub(crate) fn surface_illumination(&self, point: Vec2, receiver: u32) -> f32 {
        let delta = (point - self.center) / self.radius;
        let r = delta.length();
        let power = self.envelope(delta, r);
        if power <= 0. {
            return 0.;
        }
        let n = self.depths.len() as i32;
        if let Some((axis, width)) = self.cone
            && width < 0.
        {
            let idx = ((axis.perp_dot(delta) / (-width) * 0.5 + 0.5) * n as f32 - 0.5)
                .clamp(0., (n - 1) as f32);
            let visibility = |i: usize| {
                let (owner, second) = self.blockers[i];
                let depth = if receiver > 1 && owner == receiver {
                    second
                } else {
                    self.depths[i]
                };
                ((depth / self.radius - axis.dot(delta)) / 0.012 + 0.5).clamp(0., 1.)
            };
            let left = visibility(idx.floor() as usize);
            return power * (left + (visibility(idx.ceil() as usize) - left) * idx.fract());
        }
        let idx = delta.to_angle() / std::f32::consts::TAU * n as f32;
        let depth = |i: i32| {
            let i = i.rem_euclid(n) as usize;
            let (owner, behind) = self.blockers[i];
            (if receiver > 1 && owner == receiver {
                behind
            } else {
                self.depths[i]
            }) / self.radius
        };
        let mut nearest = r;
        // Include either side of an occlusion edge in the blocker search.
        for d in [-8, -4, -1, 0, 1, 4, 8] {
            nearest = nearest.min(depth(idx.round() as i32 + d * n / 256));
        }
        let source_radius = if self.cone.is_some() { 0.043 } else { 0.105 };
        let penumbra =
            (source_radius * (1. / nearest.max(0.04) - 1. / r.max(0.04))).clamp(0., 0.55);
        let width = 0.65 + penumbra * n as f32 / std::f32::consts::TAU;
        let mut visible = 0.;
        for tap in -5..=5 {
            let a = idx + width * tap as f32 / 5.;
            let base = a.floor() as i32;
            let compare = |d: f32| ((d - r) / 0.012 + 0.5).clamp(0., 1.);
            let (d0, d1, f) = (depth(base), depth(base + 1), a.rem_euclid(1.));
            visible += if (d0 - d1).abs() < 0.025 {
                compare(d0 + (d1 - d0) * f)
            } else {
                compare(d0) + (compare(d1) - compare(d0)) * f
            };
        }
        power * visible / 11.
    }
}
pub(crate) fn luminance([r, g, b]: [f32; 3]) -> f32 {
    0.2126 * r + 0.7152 * g + 0.0722 * b
}
/// World Z at which lights are drawn. Sprites at or above it draw after the lights.
pub const LIGHT_PLANE: f32 = -0.04;
pub(crate) type Silhouettes = std::collections::BTreeMap<uuid::Uuid, Vec<Vec2>>;
/// Build a convex shadow outline from opaque texels at import time, in normalized sprite space.
pub fn alpha_outline(width: u32, height: u32, rgba: &[u8]) -> Vec<Vec2> {
    if width == 0 || height == 0 || rgba.len() != width as usize * height as usize * 4 {
        return Vec::new();
    }
    convex_outline(width, height, |x, y| rgba[((y * width + x) * 4 + 3) as usize] >= 128)
}

fn convex_outline(width: u32, height: u32, opaque: impl Fn(u32, u32) -> bool) -> Vec<Vec2> {
    let mut points = Vec::new();
    for y in 0..height {
        let mut visible = (0..width).filter(|&x| opaque(x, y));
        if let Some(first) = visible.next() {
            let last = visible.next_back().unwrap_or(first) + 1;
            for x in [first, last] {
                for yy in [y, y + 1] {
                    points.push(Vec2::new(
                        x as f32 / width as f32 - 0.5,
                        0.5 - yy as f32 / height as f32,
                    ));
                }
            }
        }
    }
    points.sort_by(|a, b| a.x.total_cmp(&b.x).then(a.y.total_cmp(&b.y)));
    points.dedup();
    if points.len() < 3 {
        return vec![];
    }
    fn half(points: impl Iterator<Item = Vec2>) -> Vec<Vec2> {
        let mut chain: Vec<Vec2> = Vec::new();
        for p in points {
            while chain.len() >= 2 {
                let n = chain.len();
                if (chain[n - 1] - chain[n - 2]).perp_dot(p - chain[n - 1]) > 0. {
                    break;
                }
                chain.pop();
            }
            chain.push(p);
        }
        chain.pop();
        chain
    }
    let mut hull = half(points.iter().copied());
    hull.extend(half(points.iter().copied().rev()));
    hull
}
// A polar shadow map stores the distance to the nearest occluding segment for each angular sample.
/// Builds shadow maps for the first four lights without sprite outlines, so sprites block as boxes or discs.
pub fn shadow_maps(scene: &Scene) -> Vec<ShadowMap> {
    shadow_maps_with(scene, &Silhouettes::new())
}
/// Builds shadow maps for the default light budget, using the given outlines for full textures.
/// A sheet region uses its local shape here, since a full-image hull cannot
/// recover holes in a particular frame. The renderer has pixel masks for that.
pub fn shadow_maps_with(scene: &Scene, textures: &Silhouettes) -> Vec<ShadowMap> {
    if !scene.entities.iter().any(|e| e.light.is_some()) {
        return Vec::new();
    }
    let world = scene.world_matrices();
    let walls = occluders(scene, textures, &world);
    light_maps(scene, &world, &walls)
}
/// Light-blocking outline in world space.
#[derive(Default)]
pub struct Wall {
    /// Matches the owner index written into the GPU shadow map (1 for tiles).
    pub owner: u32,
    /// Polygon vertices in world units.
    pub outline: Vec<Vec2>,
    /// RGB reflected as bounced light; black for unlit sprites.
    pub albedo: [f32; 3],
}
/// Collects the walls that block light: visible sprites of entities with bodies (or a controller's child sprites), and runs of ground tiles.
///
/// `world` must hold a matrix for every scene entity.
pub fn occluders(
    scene: &Scene,
    textures: &Silhouettes,
    world: &std::collections::BTreeMap<uuid::Uuid, glam::Mat4>,
) -> Vec<Wall> {
    let mut scratch = OccluderScratch::default();
    let count = scratch.update(scene, textures, |i| world[&scene.entities[i].id]);
    scratch.walls.truncate(count);
    scratch.walls
}

// Keep one bit per source texel for edits made after uploading the PNG.
// The sprite mask budget is at most 2 MiB plus rounding for the last word
// of each texture. Tile-only streams always use merged ground colliders.
#[derive(Default)]
pub(crate) struct RegionOutlines {
    masks: std::collections::BTreeMap<uuid::Uuid, ([u32; 2], Vec<u64>)>,
    hulls: std::collections::BTreeMap<(uuid::Uuid, crate::texture::TextureRegion), Vec<Vec2>>,
    pixels: u64,
}

impl RegionOutlines {
    #[cfg(any(feature = "render", test))]
    pub fn upload(&mut self, id: uuid::Uuid, width: u32, height: u32, rgba: &[u8]) {
        let mut mask = vec![0u64; (width as usize * height as usize).div_ceil(64)];
        for (i, pixel) in rgba.as_chunks::<4>().0.iter().enumerate() {
            if pixel[3] >= 128 {
                mask[i / 64] |= 1 << (i % 64);
            }
        }
        self.masks.insert(id, ([width, height], mask));
    }

    #[cfg(any(feature = "render", test))]
    pub fn retain(&mut self, ids: &[uuid::Uuid]) {
        self.masks.retain(|id, _| ids.contains(id));
        self.hulls.retain(|(id, _), _| ids.contains(id));
        self.pixels = self.hulls.keys().map(|(_, r)| u64::from(r.width) * u64::from(r.height)).sum();
    }

    // Budget both the number of very small frames and the total work of
    // overlapping rectangles. Beyond the budget use the local box or disc.
    fn get(&mut self, id: uuid::Uuid, rect: crate::texture::TextureRegion) -> Option<&[Vec2]> {
        use std::collections::btree_map::Entry;
        let full = self.hulls.len() >= 8192;
        let hull = match self.hulls.entry((id, rect)) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let ([width, height], mask) = self.masks.get(&id)?;
                let area = u64::from(rect.width) * u64::from(rect.height);
                if full || area > crate::texture::MAX_TEXTURE_PIXELS - self.pixels {
                    return None;
                }
                rect.validate(*width, *height).ok()?;
                self.pixels += area;
                entry.insert(convex_outline(rect.width, rect.height, |x, y| {
                    let bit = ((rect.y + y) * width + rect.x + x) as usize;
                    mask[bit / 64] & (1 << (bit % 64)) != 0
                }))
            }
        };
        Some(hull)
    }

    #[cfg(feature = "render")]
    pub fn prepare(&mut self, project: &crate::Project) {
        let sprites = project.scenes().flat_map(|scene| &scene.entities)
            .chain(project.prefabs.values().filter(|p| p.spawnable()).flat_map(|p| &p.entities));
        for entity in sprites {
            let Some(visual) = &entity.visual else { continue };
            let Some(rect) = visual.region else { continue };
            let base = visual.base_texture(project);
            for id in base.into_iter()
                .chain(visual.animation.iter().flat_map(|clip| clip.textures()))
                .chain(entity.animation(project).into_iter().flat_map(|set| set.textures()))
                .chain(entity.motion_clips().into_iter().flat_map(|clips| clips.textures().copied()))
            {
                self.get(id, rect);
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct OccluderScratch {
    pub regions: RegionOutlines,
    pub(crate) walls: Vec<Wall>,
    skins: Vec<usize>,
    ground_cells: Vec<crate::tilemap::SolidCell>,
    // Compare the projected geometry while overwriting it; no extra snapshot
    // allocation and no collisions from using a geometry hash as a cache key.
    shadow_revision: u64,
    shadow_wall_count: usize,
}
impl OccluderScratch {
    #[cfg(feature = "render")]
    pub(crate) fn shadow_revision(&self) -> u64 {
        self.shadow_revision
    }

    // Procedural body visuals may need several convex occluders. Reserve at package load, including
    // inactive rows, so their wall Vecs never grow when one of these shapes enters a scene.
    #[cfg(feature = "render")]
    pub(crate) fn reserve_planar_walls(&mut self, count: usize) -> Result<(), String> {
        self.walls.try_reserve_exact(count.saturating_sub(self.walls.len()))
            .map_err(|error| error.to_string())?;
        while self.walls.len() < count {
            self.walls.push(Wall::default());
        }
        for wall in &mut self.walls[..count] {
            // A circle has a 20-point occlusion outline; other pieces have at most four.
            if wall.outline.capacity() < 20 {
                wall.outline.try_reserve_exact(20 - wall.outline.len())
                    .map_err(|error| error.to_string())?;
            }
        }
        Ok(())
    }

    // Only the renderer's deployment preparation calls this.
    #[cfg(all(feature = "render", not(target_arch = "wasm32")))]
    pub(crate) fn reserve_animated_outlines(&mut self, textures: &Silhouettes) {
        // Walls are reused in draw order. A moving sprite can occupy a slot
        // previously filled by a box or a different animation frame.
        let vertices = textures.values().chain(self.regions.hulls.values()).map(Vec::len).max().unwrap_or(0).max(20);
        let mut remaining = 4 * 1024 * 1024 / std::mem::size_of::<Vec2>();
        for wall in &mut self.walls {
            let extra = vertices.saturating_sub(wall.outline.capacity());
            if extra != 0 && extra <= remaining {
                wall.outline.reserve_exact(vertices - wall.outline.len());
                remaining -= extra;
            }
        }
    }

    pub(crate) fn update(
        &mut self,
        scene: &Scene,
        textures: &Silhouettes,
        matrix_at: impl Fn(usize) -> glam::Mat4,
    ) -> usize {
        let square = [
            Vec2::new(-0.5, -0.5),
            Vec2::new(0.5, -0.5),
            Vec2::new(0.5, 0.5),
            Vec2::new(-0.5, 0.5),
        ];
        let circle: [Vec2; 20] =
            std::array::from_fn(|i| Vec2::from_angle(std::f32::consts::TAU * i as f32 / 20.) * 0.5);
        let mut count = 0;
        let walls = &mut self.walls;
        let mut geometry_changed = false;
        let mut write_wall = |owner, albedo, outline: &[Vec2], matrix: glam::Mat4, size: Vec2| {
            if count == walls.len() {
                walls.push(Wall::default());
            }
            let wall = &mut walls[count];
            count += 1;
            geometry_changed |= wall.owner != owner || wall.outline.len() != outline.len();
            wall.owner = owner;
            wall.albedo = albedo;
            let project = |p: Vec2| matrix.transform_point3((p * size).extend(0.)).truncate();
            if wall.outline.len() == outline.len() {
                for (old, &p) in wall.outline.iter_mut().zip(outline) {
                    let new = project(p);
                    geometry_changed |= old.x.to_bits() != new.x.to_bits()
                        || old.y.to_bits() != new.y.to_bits();
                    *old = new;
                }
            } else {
                wall.outline.clear();
                wall.outline.extend(outline.iter().copied().map(project));
            }
        };
        let skins = &mut self.skins;
        skins.clear();
        skins.extend(scene.entities.iter().enumerate().filter_map(|(i, e)| {
            (e.parent.is_some()
                && e.visual.as_ref().is_some_and(|v| v.texture.is_some())
                && e.ui.is_none())
            .then_some(i)
        }));
        skins.sort_unstable_by_key(|&i| (scene.entities[i].parent, i));
        for (index, owner) in scene
            .entities
            .iter()
            .enumerate()
            .filter(|(_, e)| e.body.is_some())
        {
            // A controller's visible child sprites can be smaller than its physical hitbox.
            let mut sprites = std::slice::from_ref(&index);
            if owner.player_controller.is_some()
                && owner.visual.as_ref().is_some_and(|v| v.texture.is_none())
                && (owner.glow || owner.visual.as_ref().is_some_and(|v| v.color[3] <= 0.001))
            {
                let first = skins.partition_point(|&i| scene.entities[i].parent < Some(owner.id));
                let end = first
                    + skins[first..]
                        .partition_point(|&i| scene.entities[i].parent == Some(owner.id));
                if first < end {
                    sprites = &skins[first..end];
                }
            }
            for &sprite_index in sprites {
                let sprite = &scene.entities[sprite_index];
                let Some(v) = &sprite.visual else {
                    continue;
                };
                if v.color[3] <= 0.001 {
                    continue;
                }
                let mut albedo = v.indirect_albedo();
                if v.unlit {
                    albedo.fill(0.);
                } else if scene.monochrome_materials && sprite.light.is_none() {
                    let y = luminance([albedo[0], albedo[1], albedo[2]]);
                    albedo.fill(y);
                }
                if v.shape.is_planar_primitive() {
                    let matrix = matrix_at(sprite_index);
                    let size = Vec2::new(v.size[0], v.size[1]);
                    if let crate::Shape::Circle { radius } = &v.shape {
                        write_wall(index as u32 + 2, albedo, &circle, matrix, size * (2. * *radius));
                    } else {
                        // Transport rasterizes convex walls. Use the same triangle/quad pieces
                        // as rendering, instead of treating a concave polygon as one convex hull.
                        v.shape.planar_quads(|quad| {
                            let [a, b, c, d] = quad;
                            if matches!(v.shape, crate::Shape::Polyline { .. }) {
                                for triangle in [[a,b,c], [a,c,d]] {
                                    let [u, v, w] = triangle;
                                    if (v - u).perp_dot(w - u) != 0. {
                                        write_wall(index as u32 + 2, albedo, &triangle, matrix, size);
                                    }
                                }
                            } else {
                                let len = if c == d { 3 } else { 4 };
                                write_wall(index as u32 + 2, albedo, &quad[..len], matrix, size);
                            }
                        });
                    }
                    continue;
                }
                // A nine-sliced or repeating sprite does not stretch its traced outline evenly.
                let outline = v
                    .texture
                    .filter(|_| !v.is_sliced() && !v.repeats())
                    .and_then(|id| match v.region {
                        Some(rect) => self.regions.get(id, rect),
                        None => textures.get(&id).map(Vec::as_slice),
                    })
                    .unwrap_or_else(|| {
                        if sprite.disc_material || sprite.glow {
                            &circle[..]
                        } else {
                            &square[..]
                        }
                    });
                if outline.len() < 3 {
                    continue;
                }
                let width = if v.flip_x { -v.size[0] } else { v.size[0] };
                let height = if v.flip_y { -v.size[1] } else { v.size[1] };
                write_wall(
                    index as u32 + 2,
                    albedo,
                    outline,
                    matrix_at(sprite_index) * glam::Mat4::from_translation(v.pivot_offset()),
                    Vec2::new(width, height),
                );
            }
        }
        crate::tilemap::for_each_ground_run(
            &scene.tiles,
            &scene.layers,
            &mut self.ground_cells,
            |c, s| {
                let [r, g, b, _] = crate::tilemap::Layer::Ground.color();
                let albedo = if scene.monochrome_materials {
                    [luminance([r, g, b]); 3]
                } else {
                    [r, g, b]
                };
                write_wall(
                    1,
                    albedo,
                    &square,
                    glam::Mat4::from_translation(c.into()),
                    s.into(),
                );
            },
        );
        if geometry_changed || count != self.shadow_wall_count {
            // A saturated revision disables cache hits rather than aliasing
            // geometry after an integer wrap.
            self.shadow_revision = self.shadow_revision.saturating_add(1);
        }
        self.shadow_wall_count = count;
        count
    }
}
/// Builds shadow maps for the default light budget, in scene order, against `walls`.
///
/// A light is not blocked by its own entity's wall.
pub fn light_maps(
    scene: &Scene,
    world: &std::collections::BTreeMap<uuid::Uuid, glam::Mat4>,
    walls: &[Wall],
) -> Vec<ShadowMap> {
    let mut maps = Vec::new();
    let count = light_maps_into(scene, |i| world[&scene.entities[i].id], walls, &mut maps, DEFAULT_LIGHT_LIMIT);
    maps.truncate(count);
    maps
}
pub(crate) fn light_maps_into(
    scene: &Scene,
    matrix_at: impl Fn(usize) -> glam::Mat4,
    walls: &[Wall],
    maps: &mut Vec<ShadowMap>,
    limit: usize,
) -> usize {
    let count = light_parameters_into(scene, matrix_at, maps, limit);
    build_light_maps_selected(scene, walls, &mut maps[..count], &[true; MAX_LIGHT_LIMIT][..count]);
    count
}

/// Collect light properties without casting rays. Row order matches the legacy
/// shadow maps and is independent of whether a row will contain polar depths.
/// Before any consumer reads a row, call a selective builder to update it.
pub(crate) fn light_parameters_into(
    scene: &Scene,
    matrix_at: impl Fn(usize) -> glam::Mat4,
    maps: &mut Vec<ShadowMap>,
    limit: usize,
) -> usize {
    let mut count = 0;
    for (index, e) in scene.entities.iter().enumerate() {
        if count == limit.min(MAX_LIGHT_LIMIT) {
            break;
        }
        let Some(light) = e.light.as_ref() else {
            continue;
        };
        let matrix = matrix_at(index);
        if count == maps.len() {
            maps.push(ShadowMap::default());
        }
        let map = &mut maps[count];
        count += 1;
        map.cone = (light.beam_angle > 0. || light.parallel_width.is_some()).then(|| {
            let axis = matrix
                .transform_vector3(-Vec3::Y)
                .truncate()
                .normalize_or_zero();
            let half = light.beam_angle.to_radians() * 0.5;
            (
                axis,
                light.parallel_width.map_or(half.tan(), |w| -0.5 * w / light.radius),
            )
        });
        map.center = matrix.w_axis.truncate().truncate();
        map.radius = light.radius;
        map.height = light.height;
        map.color = light.color;
    }
    count
}

fn polar_sources(scene: &Scene) -> impl Iterator<Item = (u32, &Light2D)> {
    scene.entities.iter().enumerate().filter_map(|(index, e)| {
        e.light.as_ref().map(|light| (index as u32 + 2, light))
    })
}

/// Populate only rows explicitly requested by direct light, transport or
/// fallback. Unselected rows have no valid depth data (but retain capacity).
pub(crate) fn build_light_maps_selected(
    scene: &Scene,
    walls: &[Wall],
    maps: &mut [ShadowMap],
    selected: &[bool],
) {
    assert_eq!(maps.len(), selected.len());
    for ((map, &required), (owner, light)) in
        maps.iter_mut().zip(selected).zip(polar_sources(scene))
    {
        if required {
            build_polar_row(map, owner, light.parallel_width, walls);
        } else {
            map.depths.clear();
            map.blockers.clear();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg(any(feature = "render", test))]
struct PolarRowKey {
    revision: u64,
    owner: u32,
    center: [u32; 2],
    radius: u32,
    // Beam direction affects ray placement; width also affects the existing
    // geometric culling predicate. Both must be compared without rounding.
    cone: Option<[u32; 3]>,
    parallel_width: Option<u32>,
}
#[cfg(any(feature = "render", test))]
impl PolarRowKey {
    fn new(map: &ShadowMap, owner: u32, width: Option<f32>, revision: u64) -> Self {
        Self {
            revision,
            owner,
            center: [map.center.x.to_bits(), map.center.y.to_bits()],
            radius: map.radius.to_bits(),
            cone: map.cone.map(|(axis, spread)| {
                [axis.x.to_bits(), axis.y.to_bits(), spread.to_bits()]
            }),
            parallel_width: width.map(f32::to_bits),
        }
    }
}

/// Cache the inputs of each already generated row. Geometry revisions are
/// meaningful only for the associated OccluderScratch in the same renderer.
#[derive(Default)]
#[cfg(any(feature = "render", test))]
pub(crate) struct PolarMapCache {
    rows: [Option<PolarRowKey>; MAX_LIGHT_LIMIT],
}

/// Exact cache keys used by the adaptive cost model, without casting or allocating.
#[cfg(any(feature = "render", test))]
pub(crate) fn polar_cache_hits<'a>(scene: &'a Scene, maps: &'a [ShadowMap], revision: u64,
    cache: &'a PolarMapCache) -> impl Iterator<Item = bool> + 'a {
    maps.iter().zip(polar_sources(scene)).zip(&cache.rows).map(move |((map, (owner, light)), cached)| {
        revision != u64::MAX && *cached == Some(PolarRowKey::new(map, owner, light.parallel_width, revision))
            && map.depths.len() == SHADOW_SAMPLES && map.blockers.len() == SHADOW_SAMPLES
    })
}

/// Returns the number of polar rows actually rebuilt. Cached rows are valid
/// only for exact geometry/light keys and complete resident sample buffers.
#[cfg(any(feature = "render", test))]
pub(crate) fn build_light_maps_cached(
    scene: &Scene,
    walls: &[Wall],
    maps: &mut [ShadowMap],
    selected: &[bool],
    revision: u64,
    cache: &mut PolarMapCache,
) -> usize {
    assert_eq!(maps.len(), selected.len());
    cache.rows[maps.len()..].fill(None);
    let mut rebuilt = 0;
    for (((map, &required), (owner, light)), cached) in maps
        .iter_mut()
        .zip(selected)
        .zip(polar_sources(scene))
        .zip(&mut cache.rows)
    {
        if !required {
            map.depths.clear();
            map.blockers.clear();
            *cached = None;
            continue;
        }
        let key = PolarRowKey::new(map, owner, light.parallel_width, revision);
        if revision != u64::MAX
            && *cached == Some(key)
            && map.depths.len() == SHADOW_SAMPLES
            && map.blockers.len() == SHADOW_SAMPLES
        {
            continue;
        }
        build_polar_row(map, owner, light.parallel_width, walls);
        rebuilt += 1;
        *cached = Some(key);
    }
    rebuilt
}

fn build_polar_row(map: &mut ShadowMap, light_owner: u32, parallel_width: Option<f32>, walls: &[Wall]) {
    let center = map.center;
    let radius = map.radius;
    map.depths.clear();
    map.depths.resize(SHADOW_SAMPLES, radius);
    map.blockers.clear();
    map.blockers.resize(SHADOW_SAMPLES, (0, radius));
    static DIRECTIONS: std::sync::OnceLock<[Vec2; SHADOW_SAMPLES]> = std::sync::OnceLock::new();
    let directions = DIRECTIONS.get_or_init(|| {
        std::array::from_fn(|j| {
            Vec2::from_angle(j as f32 * std::f32::consts::TAU / SHADOW_SAMPLES as f32)
        })
    });
    // The parallel beam origin varies by sample but not by wall or edge.
    // Compute its offset once, preserving the original arithmetic order.
    let parallel = map.cone.filter(|(_, width)| *width < 0.).map(|(axis, width)| {
        let offsets: [Vec2; SHADOW_SAMPLES] = std::array::from_fn(|j| {
            let u = (j as f32 + 0.5) / SHADOW_SAMPLES as f32 * 2. - 1.;
            axis.perp() * (u * (-width) * radius)
        });
        (axis, offsets)
    });
    let radius_squared = radius * radius + parallel_width.unwrap_or(0.).powi(2) * 0.25;

    for surface in walls {
        let owner_id = surface.owner;
        if owner_id == light_owner || surface.outline.is_empty() {
            continue;
        }
        let wall = &surface.outline;
        let lo = wall.iter().copied().reduce(Vec2::min).unwrap();
        let hi = wall.iter().copied().reduce(Vec2::max).unwrap();
        if center.distance_squared(center.clamp(lo, hi)) > radius_squared {
            continue;
        }
        for i in 0..wall.len() {
            let a = wall[i] - center;
            let edge = wall[(i + 1) % wall.len()] - wall[i];
            for (j, (depth, blocker)) in map.depths.iter_mut().zip(&mut map.blockers).enumerate() {
                let (dir, a) = if let Some((axis, offsets)) = &parallel {
                    (*axis, a - offsets[j])
                } else {
                    (directions[j], a)
                };
                let det = dir.perp_dot(edge);
                if det.abs() < 0.00001 {
                    continue;
                }
                let t = a.perp_dot(edge) / det;
                let u = a.perp_dot(dir) / det;
                if t >= 0. && (0.0..=1.).contains(&u) {
                    let (first_owner, behind) = blocker;
                    if *first_owner == owner_id {
                        *depth = depth.min(t);
                    } else if t < *depth {
                        *behind = *depth;
                        *depth = t;
                        *first_owner = owner_id;
                    } else {
                        *behind = behind.min(t);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Body, Entity, Project};
    #[test]
    fn project_light_budget_selects_first_active_lights_without_growth() {
        let mut project = Project::new("Budget".into(), "empty").unwrap();
        assert!(serde_json::to_value(&project.settings).unwrap().get("light_limit").is_none());
        project.settings.light_limit = 6;
        project.scene.entities.clear();
        for index in 0..8 {
            let mut light = Entity::empty("Lamp", [index as f32, 0., 0.]);
            light.light = Some(Light2D::default());
            project.scene.entities.push(light);
        }
        project.validate().unwrap();
        let mut maps: Vec<_> = (0..6).map(|_| ShadowMap {
            depths: Vec::with_capacity(SHADOW_SAMPLES),
            blockers: Vec::with_capacity(SHADOW_SAMPLES),
            ..Default::default()
        }).collect();
        let before = maps.iter().map(|m| (m.depths.as_ptr(), m.blockers.as_ptr())).collect::<Vec<_>>();
        let matrix_at = |i: usize| project.scene.entities[i].transform.matrix();
        assert_eq!(light_maps_into(&project.scene, matrix_at, &[], &mut maps, project.settings.light_limit), 6);
        assert_eq!(maps[5].center.x, 5.);
        assert_eq!(light_maps_into(&project.scene, matrix_at, &[], &mut maps, 2), 2);
        assert_eq!(maps[1].center.x, 1.);
        assert_eq!(light_maps_into(&project.scene, matrix_at, &[], &mut maps, 0), 0);
        for (map, ptrs) in maps.iter().zip(before) {
            assert_eq!((map.depths.as_ptr(), map.blockers.as_ptr()), ptrs);
        }
        project.settings.light_limit = MAX_LIGHT_LIMIT + 1;
        assert!(project.validate().unwrap_err().contains("light limit"));
    }
    #[test]
    fn selective_maps_and_exact_geometry_cache_preserve_rows() {
        let mut project = Project::new("Selective shadows".into(), "empty").unwrap();
        let mut a = Entity::empty("Point", [-1., 2., 0.]);
        a.light = Some(Light2D::default());
        let mut b = Entity::empty("Beam", [1., 2., 0.]);
        b.light = Some(Light2D { parallel_width: Some(3.), ..Default::default() });
        let mut wall = Entity::sprite("Wall", [0.; 3], [2., 1., 1.], [1.; 4]);
        wall.body = Some(Body::default());
        project.scene.entities = vec![a, b, wall];
        let textures = Silhouettes::default();
        let mut scratch = OccluderScratch::default();
        let mut maps = Vec::with_capacity(2);
        let mut cache = PolarMapCache::default();
        let mut prepare = |scene: &Scene, selected: &[bool]| {
            let matrix_at = |i: usize| scene.entities[i].transform.matrix();
            let n = scratch.update(scene, &textures, matrix_at);
            let count = light_parameters_into(scene, matrix_at, &mut maps, 2);
            assert_eq!(count, 2);
            let rebuilt = build_light_maps_cached(
                scene, &scratch.walls[..n], &mut maps[..count], selected,
                scratch.shadow_revision, &mut cache,
            );
            let mut baseline = Vec::new();
            light_maps_into(scene, matrix_at, &scratch.walls[..n], &mut baseline, 2);
            for (i, map) in maps[..count].iter().enumerate() {
                assert_eq!(map.center, baseline[i].center);
                if selected[i] {
                    assert!(map == &baseline[i], "slot {i}");
                } else {
                    assert!(map.depths.is_empty() && map.blockers.is_empty());
                    if i == 0 {
                        assert!(map.depths.capacity() >= SHADOW_SAMPLES);
                    }
                }
            }
            rebuilt
        };
        assert_eq!(prepare(&project.scene, &[true, true]), 2);
        assert_eq!(prepare(&project.scene, &[true, true]), 0);
        project.scene.entities[0].light.as_mut().unwrap().color[0] = 0.5;
        assert_eq!(prepare(&project.scene, &[true, true]), 0);
        project.scene.entities[2].visual.as_mut().unwrap().color[0] = 0.75;
        assert_eq!(prepare(&project.scene, &[true, true]), 0);
        project.scene.entities[1].transform.position[0] += 0.25;
        assert_eq!(prepare(&project.scene, &[true, true]), 1);
        assert_eq!(prepare(&project.scene, &[false, true]), 0);
        assert_eq!(prepare(&project.scene, &[true, true]), 1);
        project.scene.entities[2].transform.position[0] += 0.125;
        assert_eq!(prepare(&project.scene, &[true, true]), 2);
        project.scene.entities.pop();
        assert_eq!(prepare(&project.scene, &[true, true]), 2);
        assert_eq!(prepare(&project.scene, &[true, true]), 0);
    }

    #[test]
    fn parallel_precomputed_offsets_match_legacy_rays_bit_for_bit() {
        // A scalar copy of the original ray loop serves as an independent
        // oracle for the change in parallel-ray origin computation.
        fn legacy_row(map: &mut ShadowMap, owner: u32, width: Option<f32>, walls: &[Wall]) {
            map.depths = vec![map.radius; SHADOW_SAMPLES];
            map.blockers = vec![(0, map.radius); SHADOW_SAMPLES];
            let directions: [Vec2; SHADOW_SAMPLES] = std::array::from_fn(|j| {
                Vec2::from_angle(j as f32 * std::f32::consts::TAU / SHADOW_SAMPLES as f32)
            });
            for surface in walls {
                if surface.owner == owner { continue; }
                let wall = &surface.outline;
                let lo = wall.iter().copied().reduce(Vec2::min).unwrap();
                let hi = wall.iter().copied().reduce(Vec2::max).unwrap();
                if map.center.distance_squared(map.center.clamp(lo, hi))
                    > map.radius * map.radius + width.unwrap_or(0.).powi(2) * 0.25
                { continue; }
                for i in 0..wall.len() {
                    let a = wall[i] - map.center;
                    let edge = wall[(i + 1) % wall.len()] - wall[i];
                    for (j, depth) in map.depths.iter_mut().enumerate() {
                        let (dir, a) = if let Some((axis, width)) = map.cone && width < 0. {
                            let u = (j as f32 + 0.5) / SHADOW_SAMPLES as f32 * 2. - 1.;
                            (axis, a - axis.perp() * (u * (-width) * map.radius))
                        } else {
                            (directions[j], a)
                        };
                        let det = dir.perp_dot(edge);
                        if det.abs() < 0.00001 { continue; }
                        let t = a.perp_dot(edge) / det;
                        let u = a.perp_dot(dir) / det;
                        if t >= 0. && (0.0..=1.).contains(&u) {
                            let (first, behind) = &mut map.blockers[j];
                            if *first == surface.owner {
                                *depth = depth.min(t);
                            } else if t < *depth {
                                *behind = *depth; *depth = t; *first = surface.owner;
                            } else {
                                *behind = behind.min(t);
                            }
                        }
                    }
                }
            }
        }

        let walls: Vec<_> = (0..12).map(|i| {
            let center = Vec2::new((i % 4) as f32 * 1.1 - 2., (i / 4) as f32 * 1.3 - 2.);
            let outline = [Vec2::new(-0.4, -0.5), Vec2::new(0.6, -0.3),
                Vec2::new(0.3, 0.7), Vec2::new(-0.5, 0.2)]
                .into_iter().map(|v| v + center).collect();
            Wall { owner: 2 + i / 2, outline, albedo: [0.; 3] }
        }).collect();
        for radius in [0.1, 3., 6.7] {
            for center in [Vec2::ZERO, Vec2::new(1.4, 2.6)] {
                for (cone, width) in [
                    (None, None),
                    (Some((Vec2::from_angle(0.37), 0.25)), None),
                    (Some((Vec2::from_angle(-1.42), -2. / radius)), Some(4.)),
                ] {
                    let mut expected = ShadowMap { cone, center, radius, ..Default::default() };
                    let mut actual = expected.clone();
                    legacy_row(&mut expected, 3, width, &walls);
                    build_polar_row(&mut actual, 3, width, &walls);
                    for (&a, &b) in actual.depths.iter().zip(&expected.depths) {
                        assert_eq!(a.to_bits(), b.to_bits());
                    }
                    for (&(a, x), &(b, y)) in actual.blockers.iter().zip(&expected.blockers) {
                        assert_eq!((a, x.to_bits()), (b, y.to_bits()));
                    }
                }
            }
        }
    }

    #[test]
    fn light_fades_to_zero_and_a_blocker_casts_a_partial_shadow() {
        let mut map = ShadowMap {
            cone: None,
            center: Vec2::ZERO,
            radius: 5.,
            height: 1.,
            color: [1.; 4],
            depths: vec![5.; 256],
            blockers: vec![(0, 5.); 256],
        };
        let sample = |m: &ShadowMap, r: f32| m.illumination(Vec2::X * r);
        let radial = [0., 1., 2., 3., 4., 4.9, 5.].map(|r| sample(&map, r));
        assert!(radial.windows(2).all(|v| v[0] > v[1]));
        assert!(radial[5] < 0.001);
        assert_eq!(radial[6], 0.);
        let direct = sample(&map, 2.5);
        map.depths[0..12].fill(1.);
        assert!((0.1..0.9).contains(&(sample(&map, 2.5) / direct)));
        map.depths[236..].fill(1.);
        map.depths[..20].fill(1.);
        assert!(sample(&map, 2.5) < direct * 0.05);
    }
    #[test]
    fn lamp_pool_widens_and_keeps_a_soft_tail_past_the_nominal_beam() {
        let lamp = ShadowMap {
            cone: Some((-Vec2::Y, 1.)),
            center: Vec2::ZERO,
            radius: 1.,
            height: 1.,
            color: [1.; 4],
            depths: vec![1.; SHADOW_SAMPLES],
            blockers: vec![(0, 1.); SHADOW_SAMPLES],
        };
        let mut widths = Vec::new();
        for down in [0.12, 0.32, 0.54] {
            let center = lamp.illumination(Vec2::new(0., -down));
            let mut width = 0.;
            let mut previous = center;
            for i in 1..=180 {
                let x = i as f32 / 200.;
                let v = lamp.illumination(Vec2::new(x, -down));
                assert!(v <= previous + 1e-5);
                if v > center * 0.5 {
                    width = x;
                }
                previous = v;
            }
            widths.push(width);
        }
        assert!(widths[1] > 1.6 * widths[0] && widths[2] > 1.2 * widths[1]);
        assert!(lamp.illumination(Vec2::new(0.36, -0.32)) > 0.045);
        assert!(
            lamp.background_light(Vec2::new(0., -0.06))
                > 5. * lamp.background_light(Vec2::new(0., -0.36))
        );
        assert_eq!(lamp.illumination(Vec2::Y * 0.12), 0.);
    }

    #[test]
    fn four_buttons_toggle_independently_and_restart_restores_authored_settings() {
        use crate::{
            UiKind,
            runtime::{Input, Runtime},
        };
        let mut p = Project::new("Switches".into(), "empty").unwrap();
        p.scene.entities.clear();
        for eff in [
            GraphicsEffect::Gi,
            GraphicsEffect::Ao,
            GraphicsEffect::Bloom,
            GraphicsEffect::Aa,
        ] {
            let mut e = Entity::ui_control(UiKind::Button, [0.; 3]);
            e.ui.as_mut().unwrap().toggle_effect = Some(eff);
            p.scene.entities.push(e);
        }
        let mut r = Runtime::new(&p).unwrap();
        let mut expected = Graphics2D::default();
        for e in p.scene.entities.iter().chain(p.scene.entities.iter().rev()) {
            r.step(
                1. / 60.,
                Input {
                    clicked_button: Some(e.id),
                    ..Default::default()
                },
            );
            let b =
                e.ui.as_ref()
                    .unwrap()
                    .toggle_effect
                    .unwrap()
                    .switch(&mut expected);
            *b = !*b;
            assert_eq!(r.snapshot().graphics, expected);
        }
        assert!(Runtime::new(&p).unwrap().snapshot().graphics.disabled());
    }
    #[test]
    fn region_occluders_ignore_opaque_neighbors_and_retire_with_the_texture() {
        use crate::texture::TextureRegion;
        let id = uuid::Uuid::new_v4();
        let mut scene = Project::new("Shadow".into(), "empty").unwrap().scene;
        let mut sprite = Entity::sprite("Body", [0.; 3], [2., 2., 1.], [1.; 4]);
        sprite.body = Some(Body::default());
        let visual = sprite.visual.as_mut().unwrap();
        visual.texture = Some(id);
        let rect = TextureRegion { x: 1, y: 0, width: 2, height: 2 };
        visual.region = Some(rect);
        scene.entities.push(sprite);
        // The center frame is transparent, surrounded by opaque neighbors.
        let mut rgba = [255; 4 * 4 * 2];
        for i in [1, 2, 5, 6] {
            rgba[i * 4 + 3] = 0;
        }
        let textures = Silhouettes::from([(id, alpha_outline(4, 2, &rgba))]);
        let mut scratch = OccluderScratch::default();
        scratch.regions.upload(id, 4, 2, &rgba);
        let update = |scratch: &mut OccluderScratch| {
            scratch.update(&scene, &textures, |_| glam::Mat4::IDENTITY)
        };
        assert_eq!(update(&mut scratch), 0);
        assert_eq!(update(&mut scratch), 0);
        assert_eq!(scratch.regions.pixels, 4);
        scratch.regions.retain(&[]);
        assert_eq!(scratch.regions.pixels, 0);
        for i in [1, 5] {
            rgba[i * 4 + 3] = 255;
        }
        scratch.regions.upload(id, 4, 2, &rgba);
        assert_eq!(update(&mut scratch), 1);
        let hull = &scratch.walls[0].outline;
        assert_eq!(hull.len(), 4);
        assert!(hull.iter().all(|p| p.x == -1. || p.x == 0.));
        assert!(hull.iter().any(|p| p.x == 0.));
    }

    #[test]
    fn transparent_padding_on_a_child_sprite_does_not_cast_a_box() {
        use uuid::Uuid;
        let mut project = Project::new("Light".into(), "empty").unwrap();
        let mut player = Entity::sprite("Body", [0.; 3], [2., 2., 1.], [1.; 4]);
        player.body = Some(Body::default());
        player.glow = true;
        player.player_controller = Some(Default::default());
        let mut child = Entity::sprite("Skin", [0.; 3], [2., 2., 1.], [1.; 4]);
        let tex = Uuid::new_v4();
        child.parent = Some(player.id);
        child.visual.as_mut().unwrap().texture = Some(tex);
        let mut light = Entity::empty("Lamp", [-2., 0.7, 0.]);
        light.light = Some(Light2D::default());
        project.scene.entities = vec![player, child, light];
        let mut rgba = vec![0; 6 * 6 * 4];
        for y in 2..4 {
            for x in 2..4 {
                rgba[(y * 6 + x) * 4 + 3] = 255;
            }
        }
        let outlines = Silhouettes::from([(tex, alpha_outline(6, 6, &rgba))]);
        let free = shadow_maps_with(&project.scene, &outlines);
        assert_eq!(free[0].depths[0], free[0].radius);
        project.scene.entities[2].transform.position[1] = 0.;
        let blocked = shadow_maps_with(&project.scene, &outlines);
        assert!((blocked[0].depths[0] - 5. / 3.).abs() < 0.001);
    }
}
