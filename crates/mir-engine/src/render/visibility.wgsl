// The first twelve words are the four packed world-space corners of a Quad.
struct QuadWords { words: array<u32, 48> }
@group(0) @binding(0) var<uniform> camera: mat4x4<f32>;
@group(0) @binding(1) var<storage, read> source: array<QuadWords>;
@group(0) @binding(2) var<storage, read> jobs: array<vec4<u32>>;
@group(0) @binding(3) var<storage, read_write> visible: array<QuadWords>;
// Four indirect arguments per batch, then chunk counts/offsets, then quad ranks.
@group(0) @binding(4) var<storage, read_write> work: array<u32>;
var<workgroup> ranks: array<u32, 64>;

fn clip_position(index: u32, corner: u32) -> vec4<f32> {
    let offset = corner * 3u;
    let position = vec3<f32>(
        bitcast<f32>(source[index].words[offset]),
        bitcast<f32>(source[index].words[offset + 1u]),
        bitcast<f32>(source[index].words[offset + 2u])
    );
    return camera * vec4<f32>(position, 1.0);
}

fn outside(index: u32) -> bool {
    var all_outside = vec4<bool>(true);
    for (var corner = 0u; corner < 4u; corner++) {
        let p = clip_position(index, corner);
        // Keep geometry crossing the eye plane and a margin around each clip edge.
        // The rasterizer still handles near/far clipping and every scissor rectangle.
        if (!(p.w > 0.0)) { return false; }
        let guard = 0.00001 * (1.0 + abs(p.x) + abs(p.y) + abs(p.w));
        let edge = p.w + guard;
        all_outside = vec4<bool>(
            all_outside.x && p.x < -edge, all_outside.y && p.x > edge,
            all_outside.z && p.y < -edge, all_outside.w && p.y > edge
        );
    }
    return any(all_outside);
}

fn covered(index: u32, blocker: u32) -> bool {
    var corners: array<vec3<f32>, 4>;
    var far_depth = 0.0;
    for (var i = 0u; i < 4u; i++) {
        let p = clip_position(blocker, i);
        if (!(p.w > 0.0 && p.z >= 0.0 && p.z <= p.w)) { return false; }
        corners[i] = p.xyz / p.w;
        far_depth = max(far_depth, corners[i].z);
    }
    let a = corners[0];
    let b = corners[1];
    let c = corners[2];
    let d = corners[3];
    // Test the actual triangle pair. A rotated, skewed or degenerate quad is
    // never promoted to an occluder by its bounding box.
    if (!(a.x == d.x && b.x == c.x && a.y == b.y && c.y == d.y)) { return false; }
    let margin = vec2<f32>(0.0001);
    let lower = min(a.xy, c.xy) + margin;
    let upper = max(a.xy, c.xy) - margin;
    for (var i = 0u; i < 4u; i++) {
        let p = clip_position(index, i);
        if (!(p.w > 0.0)) { return false; }
        let q = p.xyz / p.w;
        if (!(all(q.xy > lower) && all(q.xy < upper) && q.z > far_depth + 0.00001)) {
            return false;
        }
    }
    return true;
}

@compute @workgroup_size(64)
fn classify(@builtin(workgroup_id) group: vec3<u32>, @builtin(local_invocation_index) lane: u32) {
    let header = jobs[0];
    let chunk = jobs[1u + header.x + group.x];
    let quad = chunk.x + lane;
    var keep = 0u;
    if (quad < chunk.y && !outside(quad)) {
        keep = 1u;
        if (header.w > 0u && quad < header.w - 1u
            && quad >= jobs[1u + header.x + header.z].x && covered(quad, header.w - 1u)) {
            keep = 0u;
        }
    }
    ranks[lane] = keep;
    workgroupBarrier();
    if (lane == 0u) {
        var count = 0u;
        for (var i = 0u; i < 64u; i++) {
            if (ranks[i] != 0u) {
                count++;
                ranks[i] = count;
            }
        }
        work[4u * header.x + group.x] = count;
    }
    workgroupBarrier();
    if (quad < chunk.y) {
        work[4u * header.x + header.z + quad] = ranks[lane];
    }
}

@compute @workgroup_size(64)
fn offsets(@builtin(global_invocation_id) global: vec3<u32>) {
    let batch = global.x;
    let count = jobs[0].x;
    if (batch >= count) { return; }
    let chunks = jobs[1u + batch];
    var total = 0u;
    for (var chunk = chunks.x; chunk < chunks.y; chunk++) {
        let index = 4u * count + chunk;
        let size = work[index];
        work[index] = total;
        total += size;
    }
    work[4u * batch] = 6u;
    work[4u * batch + 1u] = total;
    work[4u * batch + 2u] = 0u;
    work[4u * batch + 3u] = 0u;
}

@compute @workgroup_size(64)
fn scatter(@builtin(workgroup_id) group: vec3<u32>, @builtin(local_invocation_index) lane: u32) {
    let header = jobs[0];
    let chunk = jobs[1u + header.x + group.x];
    let quad = chunk.x + lane;
    if (quad >= chunk.y) { return; }
    let rank = work[4u * header.x + header.z + quad];
    if (rank != 0u) {
        let destination = chunk.z + work[4u * header.x + group.x] + rank - 1u;
        visible[destination] = source[quad];
    }
}
