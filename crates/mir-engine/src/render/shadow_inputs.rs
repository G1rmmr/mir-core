//! Conservative screen-space eligibility checks for experimental direct shadows.
use super::shadow_classifier::LightInput;
use crate::{Scene, effects::{ShadowMap, Wall, MAX_LIGHT_LIMIT}};
use glam::{Mat4, Vec2};

pub(super) fn field_size(width: u32, height: u32, edge: u32) -> [u32; 2] {
    let extent = width.max(height).max(edge);
    [width, height].map(|n| ((u64::from(n) * u64::from(edge)) / u64::from(extent)).max(1) as u32)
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

// The field raster must resolve each relevant convex hull's thickness, not
// only its AABB (a diagonal sliver can have a large AABB). Bound the work
// and reject unsupported geometry rather than silently dropping its shadow.
fn resolved_hull(wall: &Wall, matrix: Mat4, size: Vec2) -> bool {
    if !(3..=16).contains(&wall.outline.len()) { return false; }
    let mut points = arrayvec::ArrayVec::<Vec2, 16>::new();
    for &p in &wall.outline {
        let Some(p) = project(matrix, p, size) else { return false; };
        points.push(p);
    }
    for i in 0..points.len() {
        let edge = points[(i+1)%points.len()] - points[i];
        if edge.length_squared() < 0.0001 { return false; }
        let axis = edge.perp().normalize();
        let (mut lo, mut hi) = (f32::INFINITY, f32::NEG_INFINITY);
        for &p in &points {
            let d = (p-points[i]).dot(axis);
            lo = lo.min(d); hi = hi.max(d);
        }
        if hi-lo < 3.0 || (lo < -0.01 && hi > 0.01) { return false; }
    }
    true
}

#[allow(clippy::too_many_arguments)]
pub(super) fn collect(scene: &Scene, walls: &[Wall], lights: &[ShadowMap], projection: Mat4,
    field: [u32; 2], screen: [u32; 2], gi: bool, enabled: bool) -> [LightInput; MAX_LIGHT_LIMIT] {
    let mut out = [LightInput::default(); MAX_LIGHT_LIMIT];
    let size = Vec2::new(field[0] as f32, field[1] as f32);
    let screen_size = Vec2::new(screen[0] as f32, screen[1] as f32);
    for ((input, light), (entity_index, entity)) in out.iter_mut().zip(lights).zip(scene.entities.iter().enumerate().filter(|(_, e)| e.light.is_some())) {
        input.id = entity.id;
        input.needs_polar = gi;
        // Radial spotlights use the same polar angle/ray as circular lights.
        // Parallel beams have a different row coordinate and stay on Polar.
        if !enabled || light.cone.is_some_and(|(_, spread)| spread < 0.)
            || !light.radius.is_finite() || light.radius <= 0. { continue; }
        let c = light.center;
        let r = light.radius * 1.12; // include source extent for penumbra queries
        let Some(center) = project(projection,c,size) else {continue;};
        let Some((lo,hi)) = bounds([c+Vec2::new(-r,-r),c+Vec2::new(r,-r),c+Vec2::new(r,r),c+Vec2::new(-r,r)],projection,size) else {continue;};
        if !inside(center,center,size) { continue; }
        let visible_lo = lo.max(Vec2::splat(2.));
        let visible_hi = hi.min(size - Vec2::splat(2.));
        if visible_lo.cmpge(visible_hi).any() { continue; }
        input.covered = inside(lo,hi,size);
        input.projected_radius = (hi-lo).max_element() * 0.5;
        let screen_extent = (visible_hi-visible_lo) / size * screen_size;
        // A beam's envelope rejects most pixels before invoking shadow sampling.
        // Its Gaussian tails aren't hard clipped, so use a conservative half-disc proxy.
        // Keep the classifier's four-decimal disc coverage so pixel budgets stay stable.
        const DISC_COVERAGE: f32 = (std::f32::consts::FRAC_PI_4 * 10_000.0).round() / 10_000.0;
        let beam_fraction = if light.cone.is_some() { 0.5 } else { DISC_COVERAGE };
        input.affected_pixels = (screen_extent.x * screen_extent.y * beam_fraction).max(0.) as u32;
        input.important = light.color[3] > 0.8 && input.affected_pixels as f32 > screen_size.x * screen_size.y * 0.2;
        input.geometry_safe = true;
        input.refined_safe = true;
        input.receiver_safe = true;
        for wall in walls {
            let Some((a,b)) = bounds(wall.outline.iter().copied(),projection,size) else {
                input.geometry_safe=false; input.refined_safe=false; break;
            };
            if a.cmpgt(hi).any() || b.cmplt(lo).any() {continue;}
            // Polar explicitly excludes the emitter's own body. The shared JFA
            // mask cannot exclude an individual owner, even when off-center.
            if wall.owner == entity_index as u32 + 2 {
                input.geometry_safe = false;
                input.refined_safe = false;
                input.receiver_safe = false;
                break;
            }
            input.candidate_edges = input.candidate_edges.saturating_add(wall.outline.len() as u32);
            // The independent route needs the whole blocker and a thick axis-aligned mask.
            // The hybrid route may sample clipped/convex blockers, but must preserve its
            // owner-aware polar row. Thin blockers are not a safe raster approximation.
            let contains_source = center.cmpge(a-Vec2::splat(2.)).all() && center.cmple(b+Vec2::splat(2.)).all();
            let rect = rectangle(wall,projection,size,a,b);
            if !inside(a,b,size) || !rect || contains_source {
                input.geometry_safe = false;
            }
            if contains_source || (!rect && !resolved_hull(wall, projection, size)) {
                input.refined_safe = false;
            }
            input.receiver_safe &= wall.owner <= 1;
        }
        input.geometry_safe &= input.candidate_edges > 0;
        input.refined_safe &= input.candidate_edges > 0;
        input.fallback_safe = input.geometry_safe && input.receiver_safe;
        // No-blocker polar falloff is retained until equivalence is proven.
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn radial_beam_with_clipped_support_keeps_polar_fallback() {
        use crate::{Entity, Project};
        use crate::effects::Light2D;
        let mut scene = Project::new("test".into(), "empty").unwrap().scene;
        scene.entities.clear();
        let mut entity = Entity::empty("beam", [0.,0.,0.]);
        entity.light = Some(Light2D::default());
        scene.entities.push(entity);
        let wall = Wall { owner: 1, outline: vec![Vec2::new(0.3,-0.3), Vec2::new(0.6,-0.3), Vec2::new(0.6,0.3), Vec2::new(0.3,0.3)], ..Default::default() };
        let mut light = ShadowMap { center: Vec2::ZERO, radius: 1.2, cone: Some((Vec2::Y, 1.)), ..Default::default() };
        let args = |light: &ShadowMap| collect(&scene, std::slice::from_ref(&wall), std::slice::from_ref(light), Mat4::IDENTITY, [512,512], [1280,1280], false, true)[0];
        let input = args(&light);
        assert!(!input.covered && input.refined_safe && input.affected_pixels > 0);
        light.cone = Some((Vec2::Y, -1.));
        assert!(!args(&light).refined_safe);
        // With no cone, the clipped disc uses a 1270 × 1270 pixel bounding box.
        light.cone = None;
        assert_eq!(args(&light).affected_pixels, 1_266_771);
        let size = Vec2::splat(512.);
        let sliver = Wall { outline: vec![Vec2::new(-0.8,-0.8), Vec2::new(0.8,0.8), Vec2::new(0.81,0.81), Vec2::new(-0.79,-0.8)], ..Default::default() };
        assert!(!resolved_hull(&sliver, Mat4::IDENTITY, size));
    }
    #[test]
    fn own_off_center_caster_keeps_polar_even_for_refined() {
        use crate::{Entity, Project, effects::Light2D};
        let mut scene = Project::new("test".into(), "empty").unwrap().scene;
        let mut entity = Entity::empty("emitter", [0.; 3]);
        entity.light = Some(Light2D::default());
        scene.entities = vec![entity];
        let wall = Wall { owner: 2, outline: vec![Vec2::new(0.2,-0.1), Vec2::new(0.4,-0.1), Vec2::new(0.4,0.1), Vec2::new(0.2,0.1)], ..Default::default() };
        let light = ShadowMap { center: Vec2::ZERO, radius: 0.65, ..Default::default() };
        let input = collect(&scene, &[wall], &[light], Mat4::IDENTITY, [512,512], [1280,1280], false, true)[0];
        assert!(!input.geometry_safe && !input.refined_safe && !input.fallback_safe);
    }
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
