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

fn jfa_shadow(world: vec2<f32>, center: vec2<f32>, source_radius_world: f32, receiver: f32) -> f32 {
    if lights.count.z < 0.5 || receiver > 1.0 { return -1.0; }
    let extent = vec2<f32>(textureDimensions(distance_field));
    let start = field_pixel(world);
    let end = field_pixel(center);
    if !in_distance_field(start, extent) || !in_distance_field(end, extent) { return -1.0; }
    // An occupied receiver cannot distinguish the receiving surface from a
    // distinct occluder (the polar owner-aware path can).
    if textureLoad(distance_field, vec2<i32>(start), 0).x < 0.5 ||
       textureLoad(distance_field, vec2<i32>(end), 0).x < 0.5 { return -1.0; }
    let delta = end - start;
    let total = length(delta);
    if total < 1.0 { return 1.0; }
    let direction = delta / total;
    let radius_pixel = max(length(field_pixel(center + vec2<f32>(source_radius_world, 0.0)) - end), 1.0);
    var travelled = 1.0;
    var visibility = 1.0;
    // Subtract the seed-cell footprint and JFA approximation guard. Retain
    // the legacy polar result as a safety bound for subpixel walls.
    for (var i = 0; i < 96; i++) {
        if travelled >= total - 0.5 { return visibility; }
        let p = start + travelled * direction;
        if !in_distance_field(p, extent) { return -1.0; }
        let d = textureLoad(distance_field, vec2<i32>(p), 0).x;
        if d < 0.5 { return 0.0; }
        let clearance = max(0.0, d - 1.5);
        let cone_radius = max(0.75, radius_pixel * travelled / total);
        visibility = min(visibility, clamp(clearance / cone_radius, 0.0, 1.0));
        // JFA is approximate. Small steps near a boundary avoid jumping a thin blocker.
        travelled += clamp(clearance * 0.75, 0.5, 32.0);
    }
    return -1.0;
}

