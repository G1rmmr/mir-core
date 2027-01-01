//! Solid sprites over a fixed, GPU-rendered background.
//! Anything whose pixel coverage or paint order is uncertain stays on the GPU.
mod blend;
mod grid;
mod hud;
pub(super) mod overlay;
mod rotation;
use super::{DrawList, DrawStyle, Mat4, Quad, Renderer, Scene, View, solid_frame};

#[derive(Clone, Copy, PartialEq)]
enum Paint {
    Solid([u8; 4]),
    Blend(usize),
}

#[derive(Clone, Copy, PartialEq)]
struct Span {
    rotated: Option<rotation::Coverage>,
    z: f32,
    order: usize,
    bounds: [usize; 4],
    paint: Paint,
}

pub(super) struct Plane {
    lamp: Option<[[f32; 4]; 3]>,
    samples: grid::Grid,
    blend: Option<blend::Blend>,
    palette: Vec<([f32; 4], [u8; 4])>,
    behind_grid: Vec<Quad>,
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
    hud: Vec<hud::Hud>,
    painted_hud: Option<usize>,
}

impl Plane {
    pub fn matches_lamp(&self, count: usize, params: &[[f32; 4]]) -> bool {
        match self.lamp {
            Some(light) => count == 1 && params.starts_with(&light),
            None => count == 0,
        }
    }

    // Sample a bounded number of authored light states. Actual live values
    // must match the entire light uniform, including position and shadow path.
    pub fn light_states(scene: &Scene) -> Vec<(usize, f32)> {
        let mut states = Vec::new();
        let mut lamps = scene
            .entities
            .iter()
            .enumerate()
            .filter(|(_, e)| e.light.is_some());
        let Some((index, lamp)) = lamps.next() else {
            return states;
        };
        if lamps.next().is_some() || lamp.parent.is_some() {
            return states;
        }
        let initial = lamp.light.as_ref().unwrap().color[3];
        for cue in scene.sequences.iter().flat_map(|s| &s.cues) {
            if let crate::direction::Action::Tween { tween } = &cue.action
                && matches!(tween.target, crate::time::TweenTarget::LightOpacity {entity} if entity == lamp.id)
            {
                let from = tween.from.map_or(initial, |v| v[0]);
                for t in [1., 0.5] {
                    let amount = tween.easing.apply(t) as f32;
                    let alpha = from + (tween.to[0] - from) * amount;
                    if alpha != initial && !states.contains(&(index, alpha)) {
                        states.push((index, alpha));
                        if states.len() == 2 {
                            return states;
                        }
                    }
                }
            }
        }
        states
    }

    pub fn accepts(&self, camera: Mat4, grid: bool) -> bool {
        self.camera == camera && self.grid == grid
    }

    pub fn prepare(
        renderer: &mut Renderer,
        scene: &Scene,
        view: &View,
        world: &crate::runtime::Runtime,
        variants: Option<&(uuid::Uuid, Vec<String>)>,
    ) -> Result<Option<Self>, String> {
        let width = renderer.config.width as usize;
        let height = renderer.config.height as usize;
        let camera = view.matrix_for_size(width as u32, height as u32);
        if view.mode != "2d"
            || !axis_aligned(camera)
            || !renderer.draw.batches.iter().all(|(_, style)| {
                *style == DrawStyle::default()
                    || matches!(
                        style.texture,
                        Some(super::TextureSource::Control(_) | super::TextureSource::LightDepth)
                    )
            })
        {
            return Ok(None);
        }
        let mut empty = scene.clone();
        empty.entities.clear();
        empty.tiles.clear();
        empty.particle_draws.clear();
        renderer.bundle_compilation = super::draw_bundle::Compilation::Resident;
        let palette = prepare_palette(renderer, &mut empty, width, height, world)?;
        // Behind-grid solids share the fixed background. Their complete
        // ordered geometry is checked again before every reuse.
        let mut grid_len = 0;
        if view.grid {
            empty.entities.extend(
                scene
                    .entities
                    .iter()
                    .filter(|e| {
                        e.parent.is_none()
                            && e.visual.is_some()
                            && e.ui.is_none()
                            && e.transform.position[2] <= -0.11
                    })
                    .take(64)
                    .cloned(),
            );
            // Keep small static tile runs in the capture. The ordered
            // geometry and colors are checked again on every reuse.
            if scene.tiles.len() <= 64 && scene.tiles.iter().all(|tile| tile.texture.is_none()) {
                empty.tiles.clone_from(&scene.tiles);
            }
            if !empty.entities.is_empty() || !empty.tiles.is_empty() {
                renderer.draw.clear();
                renderer.grid(view);
                grid_len = renderer.draw.quads.len();
            }
        }
        let mut lights = scene.entities.iter().filter(|e| e.light.is_some());
        let lit = if let Some(entity) = lights.next() {
            if lights.next().is_some()
                || grid_len != 0
                || entity.parent.is_some()
                || view.has_overlays()
                || entity.light.as_ref().unwrap().beam_angle != 0.
                || entity.light.as_ref().unwrap().parallel_width.is_some()
                || !scene.post_process.is_empty()
                || !view.effects.is_neutral()
            {
                return Ok(None);
            }
            let mut source = entity.clone();
            source.visual = None;
            source.ui = None;
            source.body = None;
            source.collider = None;
            empty.entities.push(source);
            true
        } else {
            false
        };
        // Include the plane in the pooled texture trackers before the last
        // preload pass, even if the first live GPU fallback is much later.
        let texture =
            Renderer::named_target(&renderer.device, &renderer.config, "MIR moving plane");
        renderer.offscreen_draw = None;
        renderer.render(&empty, view, None)?;
        if renderer.offscreen_draw.take().is_none() && !lit {
            return Ok(None);
        }
        let mut behind_grid = Vec::new();
        if grid_len != 0 {
            let Some(back) = renderer
                .uploaded_quads
                .get(grid_len..renderer.frame_stats.quads as usize)
            else {
                return Ok(None);
            };
            if back.len() > 64
                || renderer
                    .draw
                    .batches
                    .iter()
                    .any(|(_, style)| *style != DrawStyle::default())
                || back
                    .iter()
                    .any(|q| !matches!(solid_frame::opaque_geometry(q), Some((_, z)) if z <= -0.11))
            {
                return Ok(None);
            }
            behind_grid.extend_from_slice(back);
        }
        let lamp = if lit {
            let Some(params) = renderer.last_lamps else {
                return Ok(None);
            };
            if params[0][3] != -1. || params[super::MAX_LIGHT_LIMIT * 3 + 1][0] != 1. {
                return Ok(None);
            }
            Some([params[0], params[1], params[2]])
        } else {
            None
        };
        let background = renderer.pixels_bgra()?;
        let blend =
            blend::Blend::prepare(renderer, scene, camera, world.reserved_render_entities());
        let mut controls: Vec<_> = world
            .active_scene()
            .entities
            .iter()
            .filter(|e| e.parent.is_none() && e.ui.is_some())
            .take(8)
            .cloned()
            .chain(world.prepared_restart_control(view, width as f32 / height as f32))
            .collect();
        let mut hud = Vec::new();
        if let Some(initial) =
            hud::Hud::prepare(renderer, scene, view, camera, &controls, variants.is_some())?
        {
            hud.push(initial);
            if let Some((id, hints)) = variants
                && let Some(index) = controls.iter().position(|e| e.id == *id && e.ui.is_some())
            {
                let authored = controls[index].ui.as_ref().unwrap().caption.clone();
                for hint in hints.iter().filter(|hint| **hint != authored).take(2) {
                    controls[index]
                        .ui
                        .as_mut()
                        .unwrap()
                        .caption
                        .clone_from(hint);
                    if let Some(next) = hud::Hud::prepare(
                        renderer,
                        scene,
                        view,
                        camera,
                        &controls,
                        variants.is_some(),
                    )? {
                        hud.push(next);
                    }
                }
            }
        }
        let capacity = renderer.uploaded_quads.capacity().min(4096);
        Ok(Some(Self {
            lamp,
            samples: grid::Grid::measure(renderer, width, height),
            blend,
            palette,
            behind_grid,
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
            hud,
            painted_hud: None,
        }))
    }

    pub fn draw(
        &mut self,
        queue: &wgpu::Queue,
        list: &DrawList,
        controls: &std::collections::BTreeMap<uuid::Uuid, super::control_texture::ControlTextures>,
        camera: Mat4,
        grid: bool,
        start: usize,
        retire_copy: impl FnOnce(),
    ) -> Option<(wgpu::Texture, bool)> {
        if !self.accepts(camera, grid) {
            return None;
        }
        let has_hud = list.batches.iter().any(|(_, style)| {
            *style != DrawStyle::default()
                && style.texture != Some(super::TextureSource::LightDepth)
        });
        let active_hud = if has_hud {
            Some(
                self.hud
                    .iter()
                    .position(|hud| hud.matches(list, controls))?,
            )
        } else {
            None
        };
        self.current.clear();
        let mut remaining = 2 * self.width * self.height;
        let mut ordered = true;
        let mut backdrop = self.behind_grid.iter();
        let mut light_seen = false;
        for (range, style) in &list.batches {
            if style.texture == Some(super::TextureSource::LightDepth) {
                if self.lamp.is_none() || light_seen || range.len() != 1 {
                    return None;
                }
                light_seen = true;
                continue;
            }
            if *style != DrawStyle::default() {
                continue;
            }
            for quad in list
                .quads
                .get((range.start as usize).max(start)..range.end as usize)?
            {
                if self.lamp.is_some()
                    && (!light_seen || quad.corners[0][2] <= crate::effects::LIGHT_PLANE)
                {
                    return None;
                }
                if grid && quad.corners[0][2] <= -0.11 {
                    let original = backdrop.next()?;
                    if quad.corners != original.corners
                        || quad.color != original.color
                        || solid_frame::opaque_geometry(quad).is_none()
                    {
                        return None;
                    }
                    continue;
                }
                // Reject fully clipped quads before testing sample ties on
                // the other axis, which cannot affect a visible pixel.
                if outside(quad, camera) {
                    continue;
                }
                let Some(span) = self.project(quad)? else {
                    continue;
                };
                if self.current.len() == self.current.capacity() {
                    return None;
                }
                let [l, t, r, b] = span.bounds;
                remaining = remaining.checked_sub((r - l) * (b - t))?;
                ordered &= self.current.last().is_none_or(|prev| prev.z <= span.z);
                self.current.push(span);
            }
        }
        if backdrop.next().is_some() || light_seen != self.lamp.is_some() {
            return None;
        }
        // LessEqual and a negative projection scale: paint far to near,
        // preserving draw order on ties without the stable sort's scratch.
        if !ordered {
            if self
                .current
                .iter()
                .any(|span| matches!(span.paint, Paint::Blend(_)))
            {
                return None;
            }
            self.current.sort_unstable_by(|a, b| {
                a.z.partial_cmp(&b.z).unwrap().then(a.order.cmp(&b.order))
            });
            // A tiny z difference can collapse in Depth32Float. Keep the
            // GPU path if reordering different colors could change a tie.
            for pair in self.current.windows(2) {
                let [a, b] = [&pair[0], &pair[1]];
                if a.z != b.z && (a.z - b.z).abs() * self.camera.z_axis.z.abs() <= 8. * f32::EPSILON
                {
                    return None;
                }
            }
        }
        let changed =
            !self.initialized || self.painted_hud != active_hud || self.current != self.previous;
        if changed {
            let pitch = self.width * 4;
            if let Some(previous) = self.painted_hud {
                self.hud[previous].restore(&mut self.pixels, self.width);
            }
            for span in &self.previous {
                let [l, t, r, b] = span.bounds;
                for y in t..b {
                    let row = y * pitch + l * 4..y * pitch + r * 4;
                    self.pixels[row.clone()].copy_from_slice(&self.background[row]);
                }
            }
            let mut valid = true;
            'paint: for span in &self.current {
                let [l, t, r, b] = span.bounds;
                for y in t..b {
                    let (l, r) = if let Some(shape) = span.rotated {
                        let row = shape.row(y);
                        (row.start, row.end)
                    } else {
                        (l, r)
                    };
                    let row = &mut self.pixels[y * pitch + l * 4..y * pitch + r * 4];
                    if let Paint::Solid(bgra) = span.paint {
                        for pixel in row.chunks_exact_mut(4) {
                            pixel.copy_from_slice(&bgra);
                        }
                    } else if !matches!(span.paint, Paint::Blend(i) if self.blend.as_ref().is_some_and(|blend| blend.paint(i, row)))
                    {
                        valid = false;
                        break 'paint;
                    }
                }
            }
            if !valid
                || active_hud
                    .is_some_and(|index| !self.hud[index].paint(&mut self.pixels, self.width))
            {
                // Nothing was uploaded. Invalidate the scratch image so a
                // later return to the same geometry cannot retain stale ink.
                self.pixels.copy_from_slice(&self.background);
                self.painted_hud = None;
                self.initialized = false;
                return None;
            }
            self.painted_hud = active_hud;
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

    fn project(&self, quad: &Quad) -> Option<Option<Span>> {
        let m = self.camera;
        let z = quad.corners[0][2];
        let depth = z.mul_add(m.z_axis.z, m.w_axis.z);
        if !(0.01..0.99).contains(&depth) || (self.grid && z < -0.1) {
            return None;
        }
        let source = quad.color;
        let translucent = source[3] != 1.;
        let mut solid;
        // The unlit fragment branch returns the sprite color before reading
        // material parameters. Lamp intensity only affects the captured halo.
        let emitter = self.lamp.is_some() && quad.receives_light == 0. && quad.surface[0] == 0.;
        let quad = if translucent || emitter {
            solid = *quad;
            if emitter {
                solid.emission_or_relief = 0;
            }
            solid.color[3] = 1.;
            &solid
        } else {
            quad
        };
        let (bounds, rotated) = if let Some(([l, t, r, b], _)) = solid_frame::opaque_geometry(quad)
        {
            let x = |v| clipped_edge(&self.samples, 0, v, m.x_axis.x, m.w_axis.x, self.width);
            let y = |v| clipped_edge(&self.samples, 1, v, -m.y_axis.y, -m.w_axis.y, self.height);
            ([x(l)?, y(t)?, x(r)?, y(b)?], None)
        } else {
            if !solid_frame::opaque_color(quad) {
                return None;
            }
            let shape = if translucent {
                rotation::project_translucent(&self.samples, quad, m, self.width, self.height)?
            } else {
                rotation::project(&self.samples, quad, m, self.width, self.height)?
            };
            (shape.bounds(), Some(shape))
        };
        if bounds[0] >= bounds[2] || bounds[1] >= bounds[3] {
            return Some(None);
        }
        let paint = if translucent {
            Paint::Blend(self.blend.as_ref()?.index(source)?)
        } else {
            Paint::Solid(binary_color(quad.color).or_else(|| {
                self.palette
                    .iter()
                    .find(|(color, _)| *color == quad.color)
                    .map(|entry| entry.1)
            })?)
        };
        Some(Some(Span {
            bounds,
            rotated,
            paint,
            z,
            order: self.current.len(),
        }))
    }
}

fn outside(quad: &Quad, m: Mat4) -> bool {
    let mut planes = 15;
    for [x, y, z] in quad.corners {
        if !x.is_finite() || !y.is_finite() || !z.is_finite() {
            return false;
        }
        let x = x * m.x_axis.x;
        let y = y * m.y_axis.y;
        if x.abs().max(y.abs()) > 1024. {
            return false;
        }
        // In an untranslated view there is no cancellation in the shader.
        // An edge beyond the clip plane cannot cover a pixel center, even
        // when the object grazes the viewport by less than the old margin.
        let limit_x = if m.w_axis.x == 0. { 1. } else { 1.001 };
        let limit_y = if m.w_axis.y == 0. { 1. } else { 1.001 };
        let x = x + m.w_axis.x;
        let y = y + m.w_axis.y;
        planes &= u8::from(x < -limit_x)
            | (u8::from(x > limit_x) << 1)
            | (u8::from(y < -limit_y) << 2)
            | (u8::from(y > limit_y) << 3);
        if planes == 0 {
            return false;
        }
    }
    true
}

fn binary_color([r, g, b, a]: [f32; 4]) -> Option<[u8; 4]> {
    (a == 1. && [r, g, b].iter().all(|&v| v == 0. || v == 1.))
        .then(|| [b, g, r, a].map(|v| (v * 255.) as u8))
}

// Ask the active device for its actual sRGB conversion, once at load.
// Sample opaque swatches through the same shader and target as gameplay.
fn prepare_palette(
    renderer: &mut Renderer,
    empty: &mut Scene,
    width: usize,
    height: usize,
    world: &crate::runtime::Runtime,
) -> Result<Vec<([f32; 4], [u8; 4])>, String> {
    let mut colors = Vec::new();
    let limit = (width / 8).min(64);
    if limit == 0 || height < 8 {
        return Ok(colors);
    }
    // Uploading may swap the draw scratch into the mirror. Alternating
    // vertex buffers instead clear that mirror and leave the draw intact.
    let quads = if renderer.uploaded_quads.is_empty() {
        &renderer.draw.quads
    } else {
        &renderer.uploaded_quads
    };
    let visible = quads
        .iter()
        .take(renderer.frame_stats.quads as usize)
        .filter(|quad| solid_frame::opaque_color(quad))
        .map(|quad| quad.color);
    // A reserved sprite can first appear after deployment. Sample its color
    // now, after the visible colors have had priority in the bounded palette.
    let reserved = world
        .reserved_render_entities()
        .iter()
        .filter_map(|entity| {
            let visual = entity.visual.as_ref()?;
            (visual.shape == crate::Shape::Sprite
                && visual.blend == crate::BlendMode::Alpha
                && visual.texture.is_none()
                && visual.viewport_texture.is_none()
                && visual.material.is_none()
                && visual.material_program.is_none()
                && entity.ui.is_none()
                && entity.light.is_none()
                && !entity.glow
                && !entity.disc_material
                && entity.water.is_none()
                && visual.color[3] == 1.
                && visual.color.iter().all(|v| (0.0..=1.0).contains(v)))
            .then_some(visual.color)
        });
    let interpolated = world
        .active_scene()
        .sequences
        .iter()
        .flat_map(|s| &s.cues)
        .filter_map(|cue| {
            if let crate::direction::Action::Tween { tween } = &cue.action
                && matches!(tween.target, crate::time::TweenTarget::Color { .. })
                && let Some(from) = tween.from
            {
                let color = std::array::from_fn(|i| (from[i] + tween.to[i]) * 0.5);
                return (color[3] == 1.).then_some(color);
            }
            None
        });
    for color in visible.chain(reserved).chain(interpolated) {
        if binary_color(color).is_some() || colors.iter().any(|&(sample, _)| sample == color) {
            continue;
        }
        colors.push((color, [0; 4]));
        if colors.len() == limit {
            break;
        }
    }
    if colors.is_empty() {
        return Ok(colors);
    }
    let view = View {
        grid: false,
        zoom: 8.,
        ..View::default()
    };
    let pixel = 16. / height as f32;
    for (i, &(color, _)) in colors.iter().enumerate() {
        let x = (8 * i + 4) as f32 - width as f32 * 0.5;
        empty.entities.push(crate::Entity::sprite(
            "Swatch",
            [x * pixel, 0., 0.],
            [6. * pixel, 6. * pixel, 1.],
            color,
        ));
    }
    renderer.offscreen_draw = None;
    let result = renderer.render(empty, &view, None);
    empty.entities.clear();
    result?;
    if renderer.offscreen_draw.take().is_none()
        || renderer.frame_stats.quads as usize != colors.len()
    {
        return Ok(Vec::new());
    }
    let pixels = renderer.pixels_bgra()?;
    for (i, (_, bgra)) in colors.iter_mut().enumerate() {
        let offset = 4 * ((height / 2) * width + i * 8 + 4);
        bgra.copy_from_slice(&pixels[offset..offset + 4]);
    }
    Ok(colors)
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

fn clipped_edge(
    samples: &grid::Grid,
    axis: usize,
    value: f32,
    scale: f32,
    offset: f32,
    extent: usize,
) -> Option<usize> {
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
    solid_frame::edge(value, scale, offset, extent as u32)
        .map(|v| v as usize)
        .or_else(|| rotation::edge(samples, axis, value, scale, offset, extent))
}
