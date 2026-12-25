// All distances are in distance-field texels, not world units or framebuffer pixels.
// Seeds refer to occupied texel centers; INVALID_SEED denotes no seed.
// Coordinates in [0,1023] occupy 10 bits apiece. Numeric order is (y,x).
@vertex
fn mask_vertex(@location(0) position: vec2<f32>) -> @builtin(position) vec4<f32> {
    return vec4<f32>(position, 0.0, 1.0);
}

@fragment
fn mask_fragment() -> @location(0) f32 {
    return 1.0;
}

@group(0) @binding(0) var occupancy: texture_2d<f32>;
@group(0) @binding(1) var seed_source: texture_2d<u32>;
@group(0) @binding(2) var seed_target: texture_storage_2d<r32uint, write>;
@group(0) @binding(3) var<uniform> jump: vec4<i32>;
@group(0) @binding(4) var distance_target: texture_storage_2d<r32float, write>;

const INVALID_SEED = 0xffffffffu;

fn pack_seed(p: vec2<i32>) -> u32 {
    return (u32(p.y) << 10u) | u32(p.x);
}

fn unpack_seed(p: u32) -> vec2<i32> {
    return vec2<i32>(i32(p & 1023u), i32(p >> 10u));
}

fn squared_distance(a: vec2<i32>, b: vec2<i32>) -> i32 {
    let d = a - b;
    return d.x * d.x + d.y * d.y;
}

struct Candidate {
    seed: u32,
    squared: i32,
}

fn choose_seed(candidate: u32, best: Candidate, p: vec2<i32>) -> Candidate {
    if candidate == INVALID_SEED { return best; }
    let d = squared_distance(unpack_seed(candidate), p);
    // Packed order is exactly the original stable (y,x) tie-break.
    if d < best.squared || (d == best.squared && candidate < best.seed) {
        return Candidate(candidate, d);
    }
    return best;
}

// Fuse seed initialization with the first jump. The initial seed at
// an occupied neighbor is its coordinate; an empty neighbor contributes none.
@compute @workgroup_size(8, 8)
fn first_flood(@builtin(global_invocation_id) id: vec3<u32>) {
    let dimensions = vec2<i32>(textureDimensions(occupancy));
    if any(id.xy >= vec2<u32>(dimensions)) { return; }
    let p = vec2<i32>(id.xy);
    var best = Candidate(INVALID_SEED, 2147483647);
    for (var y = -1; y <= 1; y++) {
        for (var x = -1; x <= 1; x++) {
            let q = p + vec2<i32>(x, y) * jump.x;
            if any(q < vec2<i32>(0)) || any(q >= dimensions) { continue; }
            if textureLoad(occupancy, q, 0).x < 0.5 { continue; }
            let candidate = pack_seed(q);
            best = choose_seed(candidate, best, p);
        }
    }
    textureStore(seed_target, p, vec4<u32>(best.seed, 0u, 0u, 0u));
}

fn best_neighbor(p: vec2<i32>, dimensions: vec2<i32>) -> u32 {
    var best = Candidate(INVALID_SEED, 2147483647);
    for (var y = -1; y <= 1; y++) {
        for (var x = -1; x <= 1; x++) {
            let q = p + vec2<i32>(x, y) * jump.x;
            if any(q < vec2<i32>(0)) || any(q >= dimensions) { continue; }
            let candidate = textureLoad(seed_source, q, 0).x;
            best = choose_seed(candidate, best, p);
        }
    }
    return best.seed;
}

@compute @workgroup_size(8, 8)
fn flood(@builtin(global_invocation_id) id: vec3<u32>) {
    let dimensions = vec2<i32>(textureDimensions(seed_source));
    if any(id.xy >= vec2<u32>(dimensions)) { return; }
    let p = vec2<i32>(id.xy);
    textureStore(seed_target, p, vec4<u32>(best_neighbor(p, dimensions), 0u, 0u, 0u));
}

// Fuse the last unit jump with distance finalization.
@compute @workgroup_size(8, 8)
fn final_flood(@builtin(global_invocation_id) id: vec3<u32>) {
    let dimensions = vec2<i32>(textureDimensions(seed_source));
    if any(id.xy >= vec2<u32>(dimensions)) { return; }
    let p = vec2<i32>(id.xy);
    let nearest = best_neighbor(p, dimensions);
    var distance_pixels = length(vec2<f32>(dimensions));
    if nearest != INVALID_SEED { distance_pixels = length(vec2<f32>(unpack_seed(nearest) - p)); }
    textureStore(distance_target, p, vec4<f32>(distance_pixels, 0.0, 0.0, 1.0));
}

// A 1x1 field has no jumps; an empty mask has no seed anywhere.
@compute @workgroup_size(8, 8)
fn singleton(@builtin(global_invocation_id) id: vec3<u32>) {
    let dimensions = textureDimensions(occupancy);
    if any(id.xy >= dimensions) { return; }
    let p = vec2<i32>(id.xy);
    let distance_pixels = select(length(vec2<f32>(dimensions)), 0.0, textureLoad(occupancy, p, 0).x >= 0.5);
    textureStore(distance_target, p, vec4<f32>(distance_pixels, 0.0, 0.0, 1.0));
}

@compute @workgroup_size(8, 8)
fn empty_field(@builtin(global_invocation_id) id: vec3<u32>) {
    let dimensions = textureDimensions(distance_target);
    if any(id.xy >= dimensions) { return; }
    textureStore(distance_target, vec2<i32>(id.xy), vec4<f32>(length(vec2<f32>(dimensions)), 0.0, 0.0, 1.0));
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
