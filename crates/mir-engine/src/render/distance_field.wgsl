// All distances are in distance-field texels, not world units or framebuffer pixels.
// Seeds refer to occupied texel centers; (-1,-1) denotes no seed.
@vertex
fn mask_vertex(@location(0) position: vec2<f32>) -> @builtin(position) vec4<f32> {
    return vec4<f32>(position, 0.0, 1.0);
}

@fragment
fn mask_fragment() -> @location(0) f32 {
    return 1.0;
}

@group(0) @binding(0) var occupancy: texture_2d<f32>;
@group(0) @binding(1) var seed_source: texture_2d<i32>;
@group(0) @binding(2) var seed_target: texture_storage_2d<rgba32sint, write>;
@group(0) @binding(3) var<uniform> jump: vec4<i32>;
@group(0) @binding(4) var distance_target: texture_storage_2d<r32float, write>;

@compute @workgroup_size(8, 8)
fn seed(@builtin(global_invocation_id) id: vec3<u32>) {
    if any(id.xy >= textureDimensions(occupancy)) { return; }
    let p = vec2<i32>(id.xy);
    let candidate = select(vec2<i32>(-1), p, textureLoad(occupancy, p, 0).x >= 0.5);
    textureStore(seed_target, p, vec4<i32>(candidate, 0, 0));
}

fn squared_distance(a: vec2<i32>, b: vec2<i32>) -> i32 {
    let d = a - b;
    return d.x * d.x + d.y * d.y;
}

@compute @workgroup_size(8, 8)
fn flood(@builtin(global_invocation_id) id: vec3<u32>) {
    let dimensions = vec2<i32>(textureDimensions(seed_source));
    if any(id.xy >= vec2<u32>(dimensions)) { return; }
    let p = vec2<i32>(id.xy);
    var best = vec2<i32>(-1);
    var best_distance = 2147483647;
    for (var y = -1; y <= 1; y++) {
        for (var x = -1; x <= 1; x++) {
            let sample_position = p + vec2<i32>(x, y) * jump.x;
            if any(sample_position < vec2<i32>(0)) || any(sample_position >= dimensions) { continue; }
            let candidate = textureLoad(seed_source, sample_position, 0).xy;
            if candidate.x < 0 { continue; }
            let d = squared_distance(candidate, p);
            // Stable tie-breaking prevents frame-to-frame changes on Voronoi boundaries.
            if d < best_distance || (d == best_distance &&
                (candidate.y < best.y || (candidate.y == best.y && candidate.x < best.x))) {
                best = candidate;
                best_distance = d;
            }
        }
    }
    textureStore(seed_target, p, vec4<i32>(best, 0, 0));
}

@compute @workgroup_size(8, 8)
fn finalize(@builtin(global_invocation_id) id: vec3<u32>) {
    let dimensions = textureDimensions(seed_source);
    if any(id.xy >= dimensions) { return; }
    let p = vec2<i32>(id.xy);
    let nearest = textureLoad(seed_source, p, 0).xy;
    var distance_pixels = length(vec2<f32>(dimensions));
    if nearest.x >= 0 { distance_pixels = length(vec2<f32>(nearest - p)); }
    textureStore(distance_target, p, vec4<f32>(distance_pixels, 0.0, 0.0, 1.0));
}

@group(0) @binding(5) var debug_distance: texture_2d<f32>;

struct DebugVertex {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

@vertex
fn debug_vertex(@builtin(vertex_index) index: u32) -> DebugVertex {
    var positions = array<vec2<f32>, 3>(vec2<f32>(-1.0, -1.0), vec2<f32>(3.0, -1.0), vec2<f32>(-1.0, 3.0));
    let p = positions[index];
    return DebugVertex(vec4<f32>(p, 0.0, 1.0), p * vec2<f32>(0.5, -0.5) + vec2<f32>(0.5));
}

@fragment
fn debug_fragment(in: DebugVertex) -> @location(0) vec4<f32> {
    let extent = vec2<i32>(textureDimensions(debug_distance));
    let p = clamp(vec2<i32>(in.uv * vec2<f32>(extent)), vec2<i32>(0), extent - vec2<i32>(1));
    let d = textureLoad(debug_distance, p, 0).x;
    let value = clamp(d / f32(min(extent.x, extent.y)), 0.0, 1.0);
    return vec4<f32>(vec3<f32>(value), 1.0);
}
