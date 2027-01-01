//! Bounded orthographic light transport. Each ray gathers radiance at its first solid hit.
use crate::{
    camera::View,
    effects::{Graphics2D, ShadowMap, Wall},
};
use glam::{Mat4, Vec2, Vec3};
pub(super) const STEPS: usize = 28;
const NO_SURFACE: u8 = STEPS as u8 + 1;
const BOUNCE_REACH: f32 = 3.25;
const AUTHORED_RAYS: usize = 16;
pub(super) const AUTHORED_ROWS: usize = 88;
const MAX_COLUMNS: usize = 256;

pub(super) fn dimensions(aspect: f32, rows: usize) -> (usize, usize) {
    (((rows as f32 * aspect).round() as usize).clamp(1, MAX_COLUMNS), rows)
}

/// Match the transport target's dimensions, including staging-row alignment.
#[cfg(all(feature = "zero-alloc", not(target_arch = "wasm32")))]
pub(super) fn upload_capacity_bytes(aspect: f32, rows: usize) -> u64 {
    let (w, h) = dimensions(aspect, rows);
    let alignment = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize;
    ((w * 4).div_ceil(alignment) * alignment * h) as u64
}

#[cfg(all(feature = "zero-alloc", not(target_arch = "wasm32")))]
pub(super) fn max_upload_capacity_bytes(rows: usize) -> u64 {
    upload_capacity_bytes(MAX_COLUMNS as f32 / rows as f32, rows)
}
#[cfg(test)]
pub(super) const CANDIDATE_ROWS: usize = 24;
#[cfg(test)]
const CANDIDATE_RAYS: usize = 4;
#[derive(Clone, Copy, Default)]
pub(super) struct Cell {
    pub surface: u32,
    pub radiance: Vec3,
}
fn reflected(p: Vec2, wall: &Wall, lights: &[ShadowMap], tolerance: f32) -> Vec3 {
    let mut sum = Vec3::ZERO;
    for l in lights {
        let d = p - l.center;
        let r = d.length();
        if r >= l.radius {
            continue;
        }
        // A small normal bias towards the emitter avoids self-shadowing a rasterized surface cell.
        let sample = p - d.normalize_or_zero() * tolerance;
        sum += Vec3::from_array([l.color[0], l.color[1], l.color[2]])
            * l.color[3]
            * l.surface_illumination(sample, wall.owner);
    }
    sum * Vec3::from_array(wall.albedo).clamp(Vec3::ZERO, Vec3::ONE)
}
#[derive(Default)]
pub(super) struct TransportScratch {
    cells: Vec<Cell>,
    surface_distance: Vec<u8>,
    pixels: Vec<u8>,
}

pub(super) struct GridView<'a> {
    pub view: &'a View,
    pub aspect: f32,
    pub rows: usize,
    pub projection: Option<Mat4>,
}

/// Geometry and lighting shared by the CPU baseline and GPU cascade candidate.
pub(super) struct SurfaceGrid {
    pub w: usize,
    pub h: usize,
    pub stride: usize,
    pub rows: usize,
    pub pad: usize,
    pub radius: usize,
    pub top: Vec2,
    pub step: Vec2,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn rasterize(
    cells: &mut Vec<Cell>,
    view: &View,
    aspect: f32,
    rows: usize,
    flags: Graphics2D,
    walls: &[Wall],
    lights: &[ShadowMap],
    projection: Option<Mat4>,
    full_padding: bool,
) -> SurfaceGrid {
    let (w, h) = dimensions(aspect, rows);
    let angle = if projection.is_some() {
        view.framing.rotation
    } else {
        0.
    };
    let rotation = Vec2::from_angle(angle);
    let inverse_rotation = Vec2::new(rotation.x, -rotation.y);
    let local = |point: Vec2| {
        if angle == 0. {
            point
        } else {
            inverse_rotation.rotate(point)
        }
    };
    let world = |point: Vec2| {
        if angle == 0. {
            point
        } else {
            rotation.rotate(point)
        }
    };
    let (top, step) = if let Some(projection) = projection {
        // The transport texture is sampled in full framebuffer pixels. Derive
        // its grid from the inverse *fitted* projection, including letterboxes,
        // viewport origin and rotation, then rasterize in camera-local coordinates.
        let inverse = projection.inverse();
        let top = local(inverse.project_point3(Vec3::new(-1., 1., 0.)).truncate());
        let bottom = local(inverse.project_point3(Vec3::new(1., -1., 0.)).truncate());
        let span = (bottom - top).abs();
        (top, span / Vec2::new(w as f32, h as f32))
    } else {
        (
            Vec2::new(
                view.center[0] - view.zoom * aspect,
                view.center[1] + view.zoom,
            ),
            Vec2::new(
                2. * view.zoom * aspect / w as f32,
                2. * view.zoom / h as f32,
            ),
        )
    };
    let radius = ((if flags.gi { BOUNCE_REACH } else { 0.95 }) / step.y)
        .ceil()
        .clamp(1., STEPS as f32) as usize;
    // The candidate only needs cells within reach of its longest ray.
    let pad = if full_padding { STEPS } else { radius };
    let padding = Vec2::splat(pad as f32);
    let width_with_padding = w + pad * 2;
    let height_with_padding = h + pad * 2;
    let stride = width_with_padding + 2;
    let rows = height_with_padding + 2;
    let pixel = |p: Vec2| (p - top) / Vec2::new(step.x, -step.y) + padding;
    cells.clear();
    cells.resize(stride * rows, Cell::default());
    for (i, surface) in walls.iter().enumerate() {
        let wall = &surface.outline;
        let Some(lo) = wall.iter().copied().map(local).reduce(Vec2::min) else {
            continue;
        };
        let hi = wall.iter().copied().map(local).reduce(Vec2::max).unwrap();
        let a = pixel(Vec2::new(lo.x, hi.y)).floor().max(Vec2::ZERO);
        let b = pixel(Vec2::new(hi.x, lo.y)).ceil().min(Vec2::new(
            width_with_padding as f32,
            height_with_padding as f32,
        ));
        for y in a.y as usize..b.y as usize {
            for x in a.x as usize..b.x as usize {
                let pos = world(
                    top + (Vec2::new(x as f32 + 0.5, y as f32 + 0.5) - padding)
                        * Vec2::new(step.x, -step.y),
                );
                let mut pos_side = false;
                let mut neg_side = false;
                for i in 0..wall.len() {
                    let edge = wall[(i + 1) % wall.len()] - wall[i];
                    let side = edge.perp_dot(pos - wall[i]);
                    let margin = edge.length() * step.min_element() * 0.25;
                    pos_side |= side > margin;
                    neg_side |= side < -margin;
                    if pos_side && neg_side {
                        break;
                    }
                }
                if !(pos_side && neg_side) {
                    cells[(y + 1) * stride + x + 1] = Cell {
                        surface: i as u32 + 1,
                        radiance: if flags.gi {
                            reflected(pos, surface, lights, step.min_element() * 0.5)
                        } else {
                            Vec3::ZERO
                        },
                    };
                }
            }
        }
    }
    SurfaceGrid {
        w,
        h,
        stride,
        rows,
        pad,
        radius,
        top,
        step,
    }
}

/// Chebyshev distance, capped beyond the longest ray. The outer ring is empty.
fn surface_distances(cells: &[Cell], stride: usize, distance: &mut Vec<u8>) {
    distance.clear();
    distance.extend(
        cells
            .iter()
            .map(|cell| if cell.surface == 0 { NO_SURFACE } else { 0 }),
    );
    let rows = distance.len() / stride;
    for y in 1..rows - 1 {
        let (above, current) = distance.split_at_mut(y * stride);
        let above = &above[above.len() - stride..];
        let mut left = NO_SURFACE;
        for (value, adjacent) in current[1..stride - 1].iter_mut().zip(above.windows(3)) {
            *value = (*value).min(1 + left.min(adjacent[0].min(adjacent[1]).min(adjacent[2])));
            left = *value;
        }
    }
    for y in (1..rows - 1).rev() {
        let (current, below) = distance.split_at_mut((y + 1) * stride);
        let row = &mut current[y * stride + 1..(y + 1) * stride - 1];
        let mut right = NO_SURFACE;
        for (value, adjacent) in row.iter_mut().rev().zip(below[..stride].windows(3).rev()) {
            *value = (*value).min(1 + right.min(adjacent[0].min(adjacent[1]).min(adjacent[2])));
            right = *value;
        }
    }
}

impl TransportScratch {
    pub(super) fn reserve(&mut self, width: usize, height: usize) {
        let cells = (width + 2 * STEPS + 2) * (height + 2 * STEPS + 2);
        self.cells.reserve_exact(cells.saturating_sub(self.cells.len()));
        self.surface_distance.reserve_exact(cells.saturating_sub(self.surface_distance.len()));
        self.pixels.reserve_exact((width * height * 4).saturating_sub(self.pixels.len()));
    }

    #[cfg(test)]
    pub(super) fn allocated_bytes(&self) -> usize {
        self.cells.capacity() * std::mem::size_of::<Cell>()
            + self.surface_distance.capacity()
            + self.pixels.capacity()
    }

    #[cfg(test)]
    pub(super) fn gather(
        &mut self,
        view: &View,
        aspect: f32,
        rows: usize,
        flags: Graphics2D,
        walls: &[Wall],
        lights: &[ShadowMap],
    ) -> (u32, u32, &[u8]) {
        self.gather_projected(
            GridView {
                view,
                aspect,
                rows,
                projection: None,
            },
            flags,
            walls,
            lights,
        )
    }

    pub(super) fn gather_projected(
        &mut self,
        grid_view: GridView<'_>,
        flags: Graphics2D,
        walls: &[Wall],
        lights: &[ShadowMap],
    ) -> (u32, u32, &[u8]) {
        #[cfg(test)]
        if grid_view.rows == CANDIDATE_ROWS {
            // The four neighbouring phases still interleave directions across the grid.
            return self.gather_rays::<CANDIDATE_RAYS>(grid_view, flags, walls, lights);
        }
        self.gather_rays::<AUTHORED_RAYS>(grid_view, flags, walls, lights)
    }

    fn gather_rays<const RAYS: usize>(
        &mut self,
        grid_view: GridView<'_>,
        flags: Graphics2D,
        walls: &[Wall],
        lights: &[ShadowMap],
    ) -> (u32, u32, &[u8]) {
        let GridView {
            view,
            aspect,
            rows,
            projection,
        } = grid_view;
        let grid = rasterize(
            &mut self.cells,
            view,
            aspect,
            rows,
            flags,
            walls,
            lights,
            projection,
            RAYS == AUTHORED_RAYS,
        );
        let SurfaceGrid {
            w,
            h,
            stride,
            pad,
            radius,
            top,
            step,
            ..
        } = grid;
        let cells = &self.cells;
        let surface_distance = &mut self.surface_distance;
        surface_distances(cells, stride, surface_distance);
        let bounce_weights: [f32; STEPS] =
            std::array::from_fn(|j| (1. - (j + 1) as f32 * step.y / BOUNCE_REACH).max(0.));
        let occlusion_weights: [f32; STEPS] =
            std::array::from_fn(|j| (1. - (j + 1) as f32 * step.y / 0.95).max(0.));
        // Neighbouring cells cover four offsets of the same angular interval. Their phases
        // stay fixed in world space as the view pans, so a narrow lit body cannot leave long spokes.
        let camera_cell = (top / Vec2::new(step.x, -step.y)).floor().as_ivec2();
        let ray_sets: [[[isize; STEPS]; RAYS]; 4] = std::array::from_fn(|phase| {
            std::array::from_fn(|i| {
                let angle =
                    (i as f32 + (phase as f32 + 0.5) / 4.) * std::f32::consts::TAU / RAYS as f32;
                let dir = Vec2::from_angle(angle);
                std::array::from_fn(|j| {
                    let v = (dir * (j + 1) as f32).round();
                    v.y as isize * stride as isize + v.x as isize
                })
            })
        });
        let rgba = &mut self.pixels;
        rgba.clear();
        rgba.resize(w * h * 4, 0);
        for y in 0..h {
            for x in 0..w {
                let index = (y + pad + 1) * stride + x + pad + 1;
                let nearest = usize::from(surface_distance[index]);
                if nearest > radius {
                    continue;
                }
                let surface = cells[index].surface;
                let mut bounce = Vec3::ZERO;
                let mut occlusion = 0.;
                let phase = ((x + (camera_cell.x as usize & 1)) & 1)
                    + 2 * ((y + (camera_cell.y as usize & 1)) & 1);
                for ray in &ray_sets[phase] {
                    let mut needs_ao = flags.ao;
                    let mut j = nearest.saturating_sub(1);
                    while let Some(offset) = ray[..radius].get(j) {
                        let hit_index = (index as isize + offset) as usize;
                        let skip = surface_distance[hit_index];
                        if skip != 0 {
                            // Rounded ray samples move at most one cell per axis per step.
                            j += usize::from(skip);
                            continue;
                        }
                        if needs_ao {
                            occlusion += occlusion_weights[j];
                            needs_ao = false;
                        }
                        if !flags.gi {
                            break;
                        }
                        // A visible 2D face receives from its neighbours; it cannot light itself.
                        let hit = cells[hit_index];
                        if hit.surface == surface {
                            j += 1;
                            continue;
                        }
                        let t = bounce_weights[j];
                        bounce += hit.radiance * t * t * (3. - 2. * t);
                        break;
                    }
                }
                let i = (y * w + x) * 4;
                // Encode sqrt radiance for precision in near-black scenes. Opaque surfaces receive less self occlusion.
                let gi = (bounce / RAYS as f32).min(Vec3::ONE).map(f32::sqrt) * 255.;
                rgba[i..i + 3].copy_from_slice(&gi.to_array().map(|v| v.round() as u8));
                if flags.ao {
                    rgba[i + 3] = (255. * occlusion / RAYS as f32
                        * if surface != 0 { 0.22 } else { 0.85 })
                        as u8;
                }
            }
        }
        (w as u32, h as u32, rgba)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(feature = "zero-alloc", not(target_arch = "wasm32")))]
    #[test]
    fn transport_upload_reserves_padded_rows_before_target_creation() {
        for (aspect, expected_w) in [(0.001, 1), (1., 88), (16. / 9., 156), (16., 256)] {
            let mut scratch = TransportScratch::default();
            let flags = Graphics2D { gi: true, ..Default::default() };
            let (w, h, pixels) = scratch.gather(&View::default(), aspect, AUTHORED_ROWS, flags, &[], &[]);
            assert_eq!((w, h), (expected_w, AUTHORED_ROWS as u32));
            assert_eq!(pixels.len(), (w * h * 4) as usize);
            assert_eq!(
                upload_capacity_bytes(aspect, AUTHORED_ROWS),
                u64::from((w * 4).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
                    * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * u64::from(h),
            );
        }
    }

    #[test]
    fn surface_distance_never_skips_a_nearer_solid_cell() {
        let (stride, rows) = (37, 8);
        let solids = [(1usize, 2usize), (7, 6)];
        let mut cells = vec![Cell::default(); stride * rows];
        for (x, y) in solids {
            cells[y * stride + x].surface = 1;
        }
        let mut distances = Vec::new();
        surface_distances(&cells, stride, &mut distances);
        for y in 1..rows - 1 {
            for x in 1..stride - 1 {
                let expected = solids
                    .iter()
                    .map(|&(sx, sy)| x.abs_diff(sx).max(y.abs_diff(sy)))
                    .min()
                    .unwrap()
                    .min(usize::from(NO_SURFACE));
                assert_eq!(usize::from(distances[y * stride + x]), expected);
            }
        }
    }

    #[test]
    fn lit_surfaces_bounce_colored_light_and_unlit_walls_only_occlude() {
        let wall = vec![Wall {
            owner: 1,
            outline: vec![
                Vec2::new(-1., -0.25),
                Vec2::new(1., -0.25),
                Vec2::new(1., 0.25),
                Vec2::new(-1., 0.25),
            ],
            albedo: [1., 0.1, 0.03],
        }];
        let light = ShadowMap {
            cone: None,
            center: Vec2::new(0., 1.),
            radius: 5.,
            height: 1.,

            color: [1., 0.5, 0.05, 1.],
            depths: vec![5.; 256],
            blockers: vec![(0, 5.); 256],
        };
        let flags = Graphics2D {
            gi: true,
            ao: true,
            ..Default::default()
        };
        let mut scratch = TransportScratch::default();
        let (w, h, map) =
            scratch.gather(&View::default(), 1., AUTHORED_ROWS, flags, &wall, &[light]);
        let at = |x: u32, y: u32| {
            let i = ((y * w + x) * 4) as usize;
            &map[i..i + 4]
        };
        let near = at(w / 2, h / 2 - 3);
        assert!(near[0] > near[1] && near[1] > near[2] && near[3] > 0);
        assert_eq!(at(0, 0), [0; 4]);
        // A lone solid has no neighbouring emitter to return diffuse light to its own face.
        assert_eq!(&at(w / 2, h / 2)[..3], &[0; 3]);
        let (_, _, dark) = scratch.gather(&View::default(), 1., AUTHORED_ROWS, flags, &wall, &[]);
        assert!(dark.chunks_exact(4).all(|c| c[..3] == [0; 3]));
        assert!(dark.chunks_exact(4).any(|c| c[3] > 0));
    }

    #[test]
    fn reduced_resolution_rebuilds_after_a_camera_cut_with_bounded_workspace() {
        let mut scene = crate::Project::new("Transport cut".into(), "empty")
            .unwrap()
            .scene;
        let mut wall = crate::Entity::sprite("Wall", [0., 0., 0.], [1.2, 0.1, 1.], [1.; 4]);
        wall.body = Some(crate::Body {
            kind: crate::BodyKind::Static,
            ..Default::default()
        });
        let mut lamp = crate::Entity::empty("Lamp", [-0.5, 0.7, 0.]);
        lamp.light = Some(crate::effects::Light2D::default());
        scene.entities.extend([wall, lamp]);
        let walls = crate::effects::occluders(&scene, &Default::default(), &scene.world_matrices());
        let lights = crate::effects::shadow_maps(&scene);
        let view = View {
            zoom: 2.,
            ..Default::default()
        };
        let cut = View {
            center: [0.3, -0.2, 0.],
            ..view.clone()
        };
        let flags = Graphics2D {
            gi: true,
            ..Default::default()
        };
        let mut reference = TransportScratch::default();
        reference.gather(&cut, 16. / 9., AUTHORED_ROWS, flags, &walls, &lights);
        let mut candidate = TransportScratch::default();
        let previous = candidate
            .gather(&view, 16. / 9., CANDIDATE_ROWS, flags, &walls, &lights)
            .2
            .to_vec();
        let current = candidate
            .gather(&cut, 16. / 9., CANDIDATE_ROWS, flags, &walls, &lights)
            .2
            .to_vec();
        assert_ne!(previous, current);
        assert!(current.chunks_exact(4).any(|pixel| pixel[..3] != [0; 3]));
        let mut fresh = TransportScratch::default();
        assert_eq!(
            current,
            fresh
                .gather(&cut, 16. / 9., CANDIDATE_ROWS, flags, &walls, &lights)
                .2
        );
        assert!(candidate.allocated_bytes() * 10 <= reference.allocated_bytes() * 7);
        println!(
            "GI scratch bytes: authored={} candidate={}",
            reference.allocated_bytes(),
            candidate.allocated_bytes()
        );
    }
}
