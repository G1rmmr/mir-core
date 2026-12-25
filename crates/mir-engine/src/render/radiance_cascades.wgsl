// Padded CPU surface grid -> directional GPU intervals -> hierarchy -> existing transport RGBA.
// Probe atlases use four directional tiles per row. Angular resolution increases
// fourfold and spatial resolution decreases fourfold at each coarser level.
struct Parameters {
    grid: vec4<u32>, // visible width, visible height, padding + border, base directions
    level: vec4<u32>, // probe width, probe height, spacing, direction count
    upper: vec4<u32>, // same for the next level; zero if none
    interval: vec4<f32>, // near cell, far cell, world cell size, flags (GI=1, AO=2)
}
@group(0) @binding(0) var surface: texture_2d<f32>;
@group(0) @binding(1) var higher: texture_2d<f32>;
@group(0) @binding(2) var<uniform> params: Parameters;

@vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let uv = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    return vec4<f32>(uv * vec2<f32>(2., -2.) + vec2<f32>(-1., 1.), 0., 1.);
}

fn cell(p: vec2<i32>) -> vec4<f32> {
    let size = vec2<i32>(textureDimensions(surface));
    if any(p < vec2<i32>(0)) || any(p >= size) { return vec4<f32>(0.); }
    return textureLoad(surface, p, 0);
}
fn direction(ray: u32, rays: u32) -> vec2<f32> {
    let angle = (f32(ray) + 0.5) * 6.28318530718 / f32(rays);
    return vec2<f32>(cos(angle), sin(angle));
}
fn atlas_address(p: vec2<u32>, ray: u32, geometry: vec4<u32>) -> vec2<i32> {
    let tile = vec2<u32>(ray % 4u, ray / 4u);
    return vec2<i32>(p + tile * geometry.xy);
}
fn probe_center(p: vec2<u32>, spacing: u32) -> vec2<i32> {
    let offset = vec2<u32>(spacing / 2u);
    return vec2<i32>(min(p * spacing + offset, params.grid.xy - vec2<u32>(1u)))
         + vec2<i32>(i32(params.grid.z));
}
// Alpha is opacity, not radiance. Unlit geometry still terminates a ray.
// RGB is stored sqrt-encoded (same precision convention as the CPU field).
fn trace_interval(origin: vec2<i32>, dir: vec2<f32>, start: u32, end: u32) -> vec4<f32> {
    let receiver = cell(origin).a;
    for (var i = start; i <= end; i++) {
        let hit = cell(origin + vec2<i32>(round(dir * f32(i))));
        if hit.a == 0. || hit.a == receiver { continue; }
        let t = clamp(1. - f32(i) * params.interval.z / 3.25, 0., 1.);
        return vec4<f32>(clamp(hit.rgb * t * t * (3. - 2. * t), vec3<f32>(0.), vec3<f32>(1.)), 1.);
    }
    return vec4<f32>(0.);
}
// Reject a neighbouring coarse probe when the joining path crosses a different
// solid surface. This limits, but does not eliminate, low-resolution leakage.
fn compatible(a: vec2<i32>, b: vec2<i32>) -> bool {
    let own = cell(a).a;
    if cell(b).a != own { return false; }
    let delta = b - a;
    let steps = max(abs(delta.x), abs(delta.y));
    for (var i = 1; i < steps; i++) {
        let hit = cell(a + vec2<i32>(round(vec2<f32>(delta) * f32(i) / f32(steps)))).a;
        if hit != 0. && hit != own { return false; }
    }
    return true;
}
fn gather_upper(origin: vec2<i32>, ray: u32) -> vec4<f32> {
    let pos = vec2<f32>(origin - vec2<i32>(i32(params.grid.z)));
    let index = (pos - f32(params.upper.z / 2u)) / f32(params.upper.z);
    let base = vec2<i32>(floor(index));
    let t = fract(index);
    var sum = vec4<f32>(0.);
    var weight = 0.;
    for (var j = 0u; j < 4u; j++) {
        let corner = vec2<u32>(j % 2u, j / 2u);
        let probe = vec2<u32>(clamp(base + vec2<i32>(corner), vec2<i32>(0), vec2<i32>(params.upper.xy) - 1));
        let w = select(1.-t.x, t.x, corner.x != 0u) * select(1.-t.y, t.y, corner.y != 0u);
        if w == 0. || !compatible(origin, probe_center(probe, params.upper.z)) { continue; }
        var angular = vec4<f32>(0.);
        // Four finer angular sectors belong to this direction.
        for (var k = 0u; k < 4u; k++) {
            let c = textureLoad(higher, atlas_address(probe, ray * 4u + k, params.upper), 0);
            angular += vec4<f32>(c.rgb * c.rgb, c.a);
        }
        sum += angular * (w * 0.25);
        weight += w;
    }
    if weight > 0. { return sum / weight; }
    // Occluder boundaries cannot interpolate safely; use the local ray for
    // the remaining interval instead, avoiding an unverified cross-wall sample.
    return trace_interval(origin, direction(ray, params.level.w), u32(params.interval.y)+1u, 28u);
}

@fragment fn cascade(@builtin(position) pixel: vec4<f32>) -> @location(0) vec4<f32> {
    let p = vec2<u32>(pixel.xy);
    let tile = p / params.level.xy;
    let r = tile.y * 4u + tile.x;
    if r >= params.level.w { return vec4<f32>(0.); }
    let origin = probe_center(p % params.level.xy, params.level.z);
    var near = trace_interval(origin, direction(r, params.level.w), u32(params.interval.x), u32(params.interval.y));
    if near.a == 0. && params.upper.w != 0u && params.interval.y >= params.interval.x {
        near = gather_upper(origin, r);
    }
    return vec4<f32>(sqrt(near.rgb), near.a);
}

// Keep AO independent of coarse probes. A near blocker reduces illumination
// even when unlit, as it does in the CPU transport path.
fn ambient_occlusion(origin: vec2<i32>, rays: u32) -> f32 {
    var occlusion = 0.;
    for (var r = 0u; r < rays; r++) {
        let dir = direction(r, rays);
        for (var i = 1u; i <= 28u; i++) {
            let t = 1.-f32(i)*params.interval.z / 0.95;
            if t <= 0. { break; }
            if cell(origin + vec2<i32>(round(dir * f32(i)))).a != 0. {
                occlusion += t;
                break;
            }
        }
    }
    return occlusion / f32(rays) * select(0.85, 0.22, cell(origin).a != 0.);
}

@fragment fn resolve(@builtin(position) pixel: vec4<f32>) -> @location(0) vec4<f32> {
    let p = vec2<u32>(pixel.xy);
    let origin = probe_center(p, 1u);
    var color = vec3<f32>(0.);
    let flags = u32(params.interval.w);
    if (flags & 1u) != 0u {
        for (var r = 0u; r < params.upper.w; r++) {
            let c = textureLoad(higher, atlas_address(p, r, params.upper), 0);
            color += c.rgb * c.rgb;
        }
        color /= f32(params.upper.w);
    }
    var ao = 0.;
    if (flags & 2u) != 0u { ao = ambient_occlusion(origin, max(8u, params.grid.w)); }
    return vec4<f32>(sqrt(clamp(color, vec3<f32>(0.), vec3<f32>(1.))), ao);
}
