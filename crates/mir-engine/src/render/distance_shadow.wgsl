// Optional JFA shadow sampling. Only the polar path can exclude a receiver's
// own blocker and see geometry beyond the screen. A negative result requests it.
@group(2) @binding(2) var distance_field: texture_2d<f32>;

fn field_pixel(world: vec2<f32>) -> vec2<f32> {
    let clip = camera.view_proj * vec4<f32>(world, 0.0, 1.0);
    return (clip.xy / clip.w * vec2<f32>(0.5, -0.5) + vec2<f32>(0.5))
        * vec2<f32>(textureDimensions(distance_field));
}

fn in_distance_field(p: vec2<f32>, extent: vec2<f32>) -> bool {
    // A one-texel guard keeps the boundary fallback independent of filtering.
    return all(p >= vec2<f32>(1.0)) && all(p < extent - vec2<f32>(1.0));
}

// In-field owner-independent recovery path for a ray that exhausted the
// sphere-march budget. Traverses every crossed occupancy cell, so even a
// thin *rasterized* blocker cannot be skipped. The distance field encodes
// occupied cells exactly as zero. Cone visibility is still an approximation.
// The independent route must reject offscreen and owner-sensitive geometry
// before rendering; this traversal cannot recover missing mask geometry.
fn jfa_grid_visibility(start: vec2<f32>, end: vec2<f32>, radius_pixel: f32, extent: vec2<f32>) -> f32 {
    let delta = end - start;
    let total = length(delta);
    if total < 0.00001 { return 1.0; }
    let direction = delta / total;
    var cell = vec2<i32>(floor(start));
    let end_cell = vec2<i32>(floor(end));
    let step = vec2<i32>(sign(direction));
    // Finite sentinel beyond all possible in-field distances.
    var next = vec2<f32>(total + 1.0);
    var increment = vec2<f32>(total + 1.0);
    if step.x != 0 {
        let edge = f32(cell.x) + select(0.0, 1.0, step.x > 0);
        next.x = (edge - start.x) / direction.x;
        increment.x = 1.0 / abs(direction.x);
    }
    if step.y != 0 {
        let edge = f32(cell.y) + select(0.0, 1.0, step.y > 0);
        next.y = (edge - start.y) / direction.y;
        increment.y = 1.0 / abs(direction.y);
    }
    var travelled = 0.0;
    var visibility = 1.0;
    // A segment within the 1024x1024 extent crosses at most 2047 cells.
    for (var i = 0; i < 2048; i++) {
        if any(cell < vec2<i32>(0)) || any(cell >= vec2<i32>(extent)) { return -1.0; }
        let d = textureLoad(distance_field, cell, 0).x;
        if d < 0.5 { return 0.0; }
        if !(d >= 0.0 && d <= length(extent)) { return -1.0; }
        if travelled >= 1.0 {
            let clearance = max(0.0, d - 1.5);
            let cone_radius = max(0.75, radius_pixel * travelled / total);
            visibility = min(visibility, clamp(clearance / cone_radius, 0.0, 1.0));
        }
        if all(cell == end_cell) { return visibility; }
        let advance = min(next.x, next.y);
        if advance > total { return visibility; }
        // At an exact corner, include the two cells whose closed boundaries
        // are touched. This is conservative and prevents a diagonal leak.
        if next.x == next.y {
            let side_x = cell + vec2<i32>(step.x, 0);
            let side_y = cell + vec2<i32>(0, step.y);
            if textureLoad(distance_field, side_x, 0).x < 0.5 ||
               textureLoad(distance_field, side_y, 0).x < 0.5 { return 0.0; }
        }
        if next.x <= advance {
            if cell.x != end_cell.x { cell.x += step.x; }
            next.x += increment.x;
        }
        if next.y <= advance {
            if cell.y != end_cell.y { cell.y += step.y; }
            next.y += increment.y;
        }
        travelled = max(advance, travelled);
    }
    // Capacity or numerical failure needs a valid higher-fidelity route.
    return -1.0;
}

fn jfa_shadow_impl(world: vec2<f32>, center: vec2<f32>, source_radius_world: f32, receiver: f32, independent: bool) -> f32 {
    if lights.count.z < 0.5 || receiver > 1.0 { return -1.0; }
    let extent = vec2<f32>(textureDimensions(distance_field));
    let start = field_pixel(world);
    let end = field_pixel(center);
    if !in_distance_field(start, extent) || !in_distance_field(end, extent) { return -1.0; }
    if textureLoad(distance_field, vec2<i32>(end), 0).x < 0.5 { return -1.0; }
    // Only the independent route has already certified that the receiver
    // requires no owner exclusion. Otherwise an occupied start is ambiguous.
    if textureLoad(distance_field, vec2<i32>(start), 0).x < 0.5 {
        return select(-1.0, 0.0, independent);
    }
    let delta = end - start;
    let total = length(delta);
    if total < 1.0 { return 1.0; }
    let direction = delta / total;
    let radius_pixel = max(length(field_pixel(center + vec2<f32>(source_radius_world, 0.0)) - end), 1.0);
    // A clipped refinement must not estimate a penumbra from missing off-screen
    // cells. The segment is inside a convex inset iff both endpoints are inside.
    if !independent {
        let guard = vec2<f32>(radius_pixel + 2.0);
        if any(start < guard) || any(end < guard) || any(start >= extent - guard) || any(end >= extent - guard) {
            return -1.0;
        }
    }
    var travelled = 1.0;
    var visibility = 1.0;
    // Subtract the seed-cell footprint and JFA approximation guard. This
    // guard is heuristic: JFA+1 is an approximate distance transform.
    for (var i = 0; i < 96; i++) {
        if travelled >= total - 0.5 { return visibility; }
        let p = start + travelled * direction;
        if !in_distance_field(p, extent) { return -1.0; }
        let d = textureLoad(distance_field, vec2<i32>(p), 0).x;
        if d < 0.5 { return 0.0; }
        if !(d >= 0.0 && d <= length(extent)) { return -1.0; }
        let clearance = max(0.0, d - 1.5);
        let cone_radius = max(0.75, radius_pixel * travelled / total);
        visibility = min(visibility, clamp(clearance / cone_radius, 0.0, 1.0));
        travelled += clamp(clearance * 0.75, 0.5, 32.0);
    }
    if independent {
        return jfa_grid_visibility(start, end, radius_pixel, extent);
    }
    return -1.0;
}

fn jfa_shadow(world: vec2<f32>, center: vec2<f32>, source_radius_world: f32, receiver: f32) -> f32 {
    return jfa_shadow_impl(world, center, source_radius_world, receiver, false);
}

fn jfa_shadow_in_field(world: vec2<f32>, center: vec2<f32>, source_radius_world: f32, receiver: f32) -> f32 {
    return jfa_shadow_impl(world, center, source_radius_world, receiver, true);
}
