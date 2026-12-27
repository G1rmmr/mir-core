struct Params {
    origin: vec2f,
    dx: vec2f,
    dy: vec2f,
    parity: u32,
    side: u32,
}
struct Curve { a: vec2f, b: vec2f, c: vec2f, d: vec2f }
@group(0) @binding(0) var<uniform> params: Params;
@group(0) @binding(1) var<storage, read> curves: array<Curve>;
@group(0) @binding(2) var<storage, read> edges: array<vec4f>;
@group(0) @binding(3) var<storage, read_write> tile_out: array<f32>;
@group(0) @binding(4) var<storage, read> tile: array<f32>;

fn filled(w: i32) -> bool {
    return select(w != 0, (w & 1) != 0, params.parity != 0u);
}

fn direction(a: f32, b: f32, y: f32) -> i32 {
    // Include the lower endpoint only, even when the contour reverses.
    return i32(a <= y && y < b) - i32(b <= y && y < a);
}

fn bezier(v: vec4f, t: f32) -> f32 {
    let u = mix(v.xyz, v.yzw, vec3f(t));
    let w = mix(u.xy, u.yz, vec2f(t));
    return mix(w.x, w.y, t);
}

fn crossing_x(c: Curve, y: f32) -> f32 {
    if y == c.a.y { return c.a.x; }
    if y == c.d.y { return c.d.x; }
    if all(c.a == c.b) && all(c.c == c.d) {
        return mix(c.a.x, c.d.x, (y - c.a.y) / (c.d.y - c.a.y));
    }
    var lo = 0.;
    var hi = 1.;
    for (var j = 0; j < 20; j++) {
        let mid = (lo + hi) * 0.5;
        let v = bezier(vec4f(c.a.y, c.b.y, c.c.y, c.d.y), mid);
        if (v < y) == (c.a.y < c.d.y) { lo = mid; } else { hi = mid; }
    }
    return bezier(vec4f(c.a.x, c.b.x, c.c.x, c.d.x), (lo + hi) * 0.5);
}

fn direct(p: vec2f) -> f32 {
    var w = 0;
    for (var i = 0u; i < arrayLength(&curves); i++) {
        let c = curves[i];
        let step_y = direction(c.a.y, c.d.y, p.y);
        if step_y == 0 { continue; }
        let x = vec4f(c.a.x, c.b.x, c.c.x, c.d.x);
        if all(x <= vec4f(p.x)) { continue; }
        if all(x > vec4f(p.x)) || p.x < crossing_x(c, p.y) {
            w += step_y;
        }
    }
    return f32(filled(w));
}

// One invocation per texel. Rebuild for path edits, reuse across transforms.
@compute @workgroup_size(8, 8)
fn generate(@builtin(global_invocation_id) id: vec3u) {
    if any(id.xy >= vec2u(params.side)) { return; }
    let p = (vec2f(id.xy) + 0.5) * (2. / f32(params.side)) - 1.;
    var best = 16.;
    var w = 0;
    for (var i = 0u; i < arrayLength(&edges); i++) {
        let e = edges[i];
        let delta = e.zw - e.xy;
        let len2 = dot(delta, delta);
        if len2 == 0. { continue; }
        let v = p - e.xy;
        let d = v - clamp(dot(v, delta) / len2, 0., 1.) * delta;
        best = min(best, dot(d, d));
        let step_y = direction(e.y, e.w, p.y);
        if step_y != 0 && v.x < v.y * delta.x / delta.y {
            w += step_y;
        }
    }
    tile_out[id.y * params.side + id.x] = select(1., -1., filled(w)) * sqrt(best);
}

fn cached(p: vec2f) -> f32 {
    let uv = (p * 0.5 + 0.5) * f32(params.side) - 0.5;
    if any(uv < vec2f(0.)) || any(uv >= vec2f(f32(params.side - 1u))) { return 0.; }
    let f = fract(uv);
    let k = u32(uv.y) * params.side + u32(uv.x);
    let j = k + params.side;
    let d = mix(mix(tile[k], tile[k + 1u], f.x), mix(tile[j], tile[j + 1u], f.x), f.y);
    return f32(d < 0.);
}

@vertex
fn fullscreen(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    return vec4f(select(-1., 3., index == 1u), select(-1., 3., index == 2u), 0., 1.);
}

fn local(pixel: vec2f) -> vec2f {
    return params.origin + params.dx * pixel.x + params.dy * pixel.y;
}

@fragment
fn draw_direct(@builtin(position) pos: vec4f) -> @location(0) vec4f {
    let p = local(pos.xy);
    let a = (params.dx + params.dy) * 0.25;
    let b = (params.dx - params.dy) * 0.25;
    return vec4f(0.25 * (direct(p - a) + direct(p + a) + direct(p - b) + direct(p + b)));
}

@fragment
fn draw_cached(@builtin(position) pos: vec4f) -> @location(0) vec4f {
    let p = local(pos.xy);
    let a = (params.dx + params.dy) * 0.25;
    let b = (params.dx - params.dy) * 0.25;
    return vec4f(0.25 * (cached(p - a) + cached(p + a) + cached(p - b) + cached(p + b)));
}
