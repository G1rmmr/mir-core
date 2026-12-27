struct Curve { a: vec2f, b: vec2f, c: vec2f, d: vec2f }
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
