//! Conservative screen-space eligibility checks for experimental direct shadows.
use super::shadow_classifier::LightInput;
use crate::{Scene, effects::{ShadowMap, Wall, MAX_LIGHT_LIMIT}};
use glam::{Mat4, Vec2};

pub(super) fn field_size(width: u32, height: u32) -> [u32; 2] {
    let extent = width.max(height).max(1024);
    [width, height].map(|n| ((u64::from(n) * 1024) / u64::from(extent)).max(1) as u32)
}

fn project(matrix: Mat4, point: Vec2, size: Vec2) -> Option<Vec2> {
    let p = matrix * point.extend(0.).extend(1.);
    if !p.is_finite() || p.w <= 0. { return None; }
    let pixel = (p.truncate().truncate() / p.w * Vec2::new(0.5, -0.5) + Vec2::splat(0.5)) * size;
    pixel.is_finite().then_some(pixel)
}

fn bounds(points: impl IntoIterator<Item = Vec2>, matrix: Mat4, size: Vec2) -> Option<(Vec2, Vec2)> {
    let mut lo = Vec2::splat(f32::INFINITY);
    let mut hi = Vec2::splat(f32::NEG_INFINITY);
    for p in points {
        let p = project(matrix, p, size)?;
        lo = lo.min(p);
        hi = hi.max(p);
    }
    (lo.is_finite() && hi.is_finite()).then_some((lo,hi))
}

fn inside(lo: Vec2, hi: Vec2, size: Vec2) -> bool {
    lo.cmpge(Vec2::splat(2.)).all() && hi.cmple(size - Vec2::splat(2.)).all()
}

fn rectangle(wall: &Wall, matrix: Mat4, size: Vec2, lo: Vec2, hi: Vec2) -> bool {
    if wall.outline.len() != 4 || (hi-lo).min_element() < 4. { return false; }
    let mut corners = 0u8;
    for &p in &wall.outline {
        let Some(p) = project(matrix,p,size) else {return false;};
        let dx = (p.x-lo.x).abs();
        let dy = (p.y-lo.y).abs();
        let x = if dx <= 0.01 {0} else if (p.x-hi.x).abs() <= 0.01 {1} else {return false;};
        let y = if dy <= 0.01 {0} else if (p.y-hi.y).abs() <= 0.01 {1} else {return false;};
        corners |= 1 << (x + 2*y);
    }
    corners == 15
}

#[allow(clippy::too_many_arguments)]
pub(super) fn collect(scene: &Scene, walls: &[Wall], lights: &[ShadowMap], projection: Mat4,
    field: [u32; 2], screen: [u32; 2], gi: bool, enabled: bool) -> [LightInput; MAX_LIGHT_LIMIT] {
    let mut out = [LightInput::default(); MAX_LIGHT_LIMIT];
    let size = Vec2::new(field[0] as f32, field[1] as f32);
    let screen_size = Vec2::new(screen[0] as f32, screen[1] as f32);
    for ((input, light), entity) in out.iter_mut().zip(lights).zip(scene.entities.iter().filter(|e| e.light.is_some())) {
        input.id = entity.id;
        input.needs_polar = gi;
        // The original beam path samples a different map coordinate system. Retain it.
        if !enabled || light.cone.is_some() || !light.radius.is_finite() || light.radius <= 0. { continue; }
        let c = light.center;
        let r = light.radius * 1.12; // include source extent for penumbra queries
        let Some(center) = project(projection,c,size) else {continue;};
        let Some((lo,hi)) = bounds([c+Vec2::new(-r,-r),c+Vec2::new(r,-r),c+Vec2::new(r,r),c+Vec2::new(-r,r)],projection,size) else {continue;};
        input.covered = inside(lo,hi,size);
        if !input.covered {continue;}
        input.projected_radius = (hi-lo).max_element() * 0.5;
        let screen_extent = (hi-lo) / size * screen_size;
        input.affected_pixels = (screen_extent.x * screen_extent.y).max(0.) as u32;
        input.important = light.color[3] > 0.8 && input.affected_pixels as f32 > screen_size.x * screen_size.y * 0.2;
        input.geometry_safe = true;
        input.receiver_safe = true;
        for wall in walls {
            let Some((a,b)) = bounds(wall.outline.iter().copied(),projection,size) else {input.geometry_safe=false; break;};
            if a.cmpgt(hi).any() || b.cmplt(lo).any() {continue;}
            input.candidate_edges = input.candidate_edges.saturating_add(wall.outline.len() as u32);
            if !inside(a,b,size) || !rectangle(wall,projection,size,a,b)
                || (center.cmpge(a-Vec2::splat(2.)).all() && center.cmple(b+Vec2::splat(2.)).all()) {
                input.geometry_safe = false;
            }
            // Other receivers can only ignore owner IDs if every relevant blocker
            // is a tile (the legacy path never excludes tile owner 1).
            input.receiver_safe &= wall.owner <= 1;
        }
        input.geometry_safe &= input.candidate_edges > 0;
        input.fallback_safe = input.geometry_safe && input.receiver_safe;
        // No-blocker polar falloff is retained until equivalence is proven.
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rectangle_requires_four_distinct_corners_and_minimum_thickness() {
        let size=Vec2::splat(100.);
        let mut w=Wall{outline:vec![Vec2::new(-0.5,-0.5),Vec2::new(0.5,-0.5),Vec2::new(0.5,0.5),Vec2::new(-0.5,0.5)],..Default::default()};
        let (a,b)=bounds(w.outline.iter().copied(), Mat4::IDENTITY,size).unwrap();
        assert!(rectangle(&w,Mat4::IDENTITY,size,a,b));
        w.outline[3]=w.outline[2];
        assert!(!rectangle(&w,Mat4::IDENTITY,size,a,b));
    }
}
