// RGBA32F data is addressed with integer texel loads. No fragment storage
// buffers or float filtering features are needed on the direct path.
@group(1) @binding(6) var path_data: texture_2d<f32>;
@group(1) @binding(7) var path_field: texture_2d<f32>;

fn path_word(i: u32) -> vec4f {
    return textureLoad(path_data, vec2i(i32(i % 64u), i32(i / 64u)), 0);
}

fn path_cross(a: vec2f, b: vec2f) -> f32 {
    return a.x*b.y - a.y*b.x;
}

fn path_inside(p: vec2f) -> bool {
    // Header: monotone cubic count, parity flag, flattened edges, stroke pieces.
    let h = vec4u(path_word(0u));
    var w = 0;
    for (var i = 0u; i < h.x; i++) {
        let ab = path_word(1u + 2u*i);
        let cd = path_word(2u + 2u*i);
        let dy = direction(ab.y, cd.w, p.y);
        if dy == 0 { continue; }
        let x = vec4f(ab.xz, cd.xz);
        if all(x <= vec4f(p.x)) { continue; }
        if all(x > vec4f(p.x)) || p.x < crossing_x(Curve(ab.xy, ab.zw, cd.xy, cd.zw), p.y) {
            w += dy;
        }
    }
    if select(w != 0, (w & 1) != 0, h.y != 0u) { return true; }
    let first = 1u + 2u*h.x + h.z;
    for (var j = 0u; j < h.w; j++) {
        let ab = path_word(first + 2u*j);
        // Normalized coordinates fit inside [-1, 1]. A disc uses 2 as tag.
        if ab.w == 2. {
            let v = p - ab.xy;
            if dot(v,v) <= ab.z*ab.z { return true; }
            continue;
        }
        let cd = path_word(first + 2u*j + 1u);
        // Very short edges can collapse during local f32 packing. A
        // zero-area quad has no coverage, even if every half-space is zero.
        if path_cross(ab.zw-ab.xy,cd.xy-ab.xy) == 0. && path_cross(cd.xy-ab.xy,cd.zw-ab.xy) == 0. { continue; }
        let sides = vec4f(
            path_cross(ab.zw-ab.xy, p-ab.xy), path_cross(cd.xy-ab.zw, p-ab.zw),
            path_cross(cd.zw-cd.xy, p-cd.xy), path_cross(ab.xy-cd.zw, p-cd.zw)
        );
        if all(sides >= vec4f(0.)) || all(sides <= vec4f(0.)) { return true; }
    }
    return false;
}

fn path_sample(p: vec2f, cached: bool) -> f32 {
    if !cached { return f32(path_inside(p)); }
    let n = vec2f(textureDimensions(path_field));
    let uv = (p * 0.5 + 0.5) * n - 0.5;
    if any(uv < vec2f(0.)) || any(uv >= n - vec2f(1.)) { return 0.; }
    let ij = vec2i(uv);
    let f = fract(uv);
    let a = textureLoad(path_field, ij, 0).x;
    let b = textureLoad(path_field, ij + vec2i(1,0), 0).x;
    let c = textureLoad(path_field, ij + vec2i(0,1), 0).x;
    let d = textureLoad(path_field, ij + vec2i(1,1), 0).x;
    return f32(mix(mix(a,b,f.x),mix(c,d,f.x),f.y) < 0.);
}

fn path_coverage(uv: vec2f, dx: vec2f, dy: vec2f, cached: bool) -> f32 {
    let scale_xy = vec2f(2., -2.);
    let p = (uv - 0.5) * scale_xy;
    let a = (dx+dy) * scale_xy * 0.25;
    let b = (dx-dy) * scale_xy * 0.25;
    return 0.25 * (path_sample(p-a,cached) + path_sample(p+a,cached)
        + path_sample(p-b,cached) + path_sample(p+b,cached));
}
