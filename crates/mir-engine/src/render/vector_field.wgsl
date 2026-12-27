@group(0) @binding(0) var path_data: texture_2d<f32>;
@group(0) @binding(1) var field: texture_storage_2d<r32float,write>;

@compute @workgroup_size(8,8)
fn generate_path(@builtin(global_invocation_id) id: vec3u) {
    let n = textureDimensions(field);
    if any(id.xy >= n) { return; }
    let p = (vec2f(id.xy) + 0.5) * 2. / vec2f(n) - 1.;
    let h = vec4u(textureLoad(path_data, vec2i(0), 0));
    var best = 16.;
    var winding = 0;
    for (var i = 0u; i < h.z; i++) {
        let k = 1u + 2u*h.x + i;
        let e = textureLoad(path_data, vec2i(i32(k % 64u), i32(k / 64u)), 0);
        let v = p - e.xy;
        let d = e.zw - e.xy;
        let len2 = dot(d,d);
        if len2 == 0. { continue; }
        let q = v - clamp(dot(v,d) / len2, 0., 1.) * d;
        best = min(best, dot(q,q));
        let step_y = direction(e.y, e.w, p.y);
        if step_y != 0 && v.x < v.y * d.x / d.y { winding += step_y; }
    }
    let inside = select(winding != 0, (winding & 1) != 0, h.y != 0u);
    textureStore(field, vec2i(id.xy), vec4f(select(1., -1., inside) * sqrt(best)));
}
