@group(0) @binding(1) var field: texture_2d<f32>;
@group(0) @binding(2) var auxiliary: texture_2d<f32>;
@group(0) @binding(3) var obstacle: texture_2d<f32>;
@group(0) @binding(4) var output: texture_storage_2d<rgba32float, write>;

const RIGHT = vec2i(1, 0);
const DOWN = vec2i(0, 1);

fn address(p: vec2i) -> vec2i {
    return clamp(p, vec2i(0), SIZE - 1);
}

fn solid(p: vec2i) -> vec4f {
    return textureLoad(obstacle, address(p), 0);
}

fn state(p: vec2i) -> vec4f {
    return textureLoad(field, address(p), 0);
}

fn in_bounds(id: vec3u) -> bool {
    return all(id.xy < vec2u(SIZE));
}

@compute @workgroup_size(8, 8)
fn rasterize(@builtin(global_invocation_id) id: vec3u) {
    if !in_bounds(id) { return; }
    let p = vec2f(id.xy) + 0.5;
    let local = door_coordinates(p);
    let wall = wall_distance(p) <= 0.0;
    let door = !wall && door_distance(local) <= 0.0;
    let offset = p - HINGE;
    let moving = vec2f(offset.y, -offset.x) * settings.door.y;
    textureStore(output, vec2i(id.xy),
        vec4f(select(vec2f(0.0), moving, door), select(0.0, 1.0, wall || door), 0.0));
}

@compute @workgroup_size(8, 8)
fn seed(@builtin(global_invocation_id) id: vec3u) {
    if !in_bounds(id) { return; }
    let cell = vec2i(id.xy);
    var fog = 0.0;
    if cell.x < i32(HINGE.x) && solid(cell).z == 0.0 {
        let p = vec2f(cell);
        fog = 0.85 + 0.19 * sin(p.x * 0.081 + sin(p.y * 0.16))
            + 0.12 * sin(p.y * 0.112 - p.x * 0.051)
            + 0.09 * sin(p.x * 0.29 + p.y * 0.09);
    }
    textureStore(output, cell, vec4f(0.0, 0.0, fog, 0.0));
}

@compute @workgroup_size(8, 8)
fn clear_field(@builtin(global_invocation_id) id: vec3u) {
    if !in_bounds(id) { return; }
    textureStore(output, vec2i(id.xy), vec4f(0.0));
}

fn face_value(p: vec2i, axis: vec2i, flow: f32, component: u32) -> f32 {
    let a = solid(p);
    let b = solid(p + axis);
    let closed = a.z + b.z;
    if closed > 0.0 {
        return (a[component] + b[component]) / closed;
    }
    return flow;
}

fn filtered(p: vec2f, component: u32, fallback: f32) -> f32 {
    let base = vec2i(floor(p));
    let t = fract(p);
    let weights = vec4f((1.0-t.x)*(1.0-t.y), t.x*(1.0-t.y), (1.0-t.x)*t.y, t.x*t.y);
    let coords = array<vec2i, 4>(base, base + RIGHT, base + DOWN, base + RIGHT + DOWN);
    var value = 0.0;
    var total = 0.0;
    for (var i = 0u; i < 4u; i++) {
        let cell = coords[i];
        var weight = weights[i];
        if component >= 2u && solid(cell).z > 0.0 { weight = 0.0; }
        value += weight * state(cell)[component];
        total += weight;
    }
    return select(fallback, value / max(total, 0.00001), total > 0.00001);
}

fn clear_trace(p: vec2f, velocity: vec2f) -> vec2f {
    // A one-cell sampling interval prevents advection from tunneling through the door.
    let step = velocity / 3.0;
    var point = p;
    for (var i = 0; i < 3; i++) {
        let next = point - step;
        if solid(vec2i(floor(next))).z > 0.0 { break; }
        point = next;
    }
    return point;
}

@compute @workgroup_size(8, 8)
fn advect(@builtin(global_invocation_id) id: vec3u) {
    if !in_bounds(id) { return; }
    let cell = vec2i(id.xy);
    let old = state(cell);
    let left = state(cell - RIGHT);
    let up = state(cell - DOWN);
    let right = state(cell + RIGHT);
    let down = state(cell + DOWN);
    let open = solid(cell).z == 0.0;
    let p = vec2f(cell);
    let center = p + 0.5;
    let center_flow = (old.xy + vec2f(left.x, up.y)) * 0.5;
    let limited = clamp(center_flow, vec2f(-2.1), vec2f(2.1));
    var fog = 0.0;
    if open {
        let trace = clear_trace(center, limited);
        fog = filtered(trace - 0.5, 2u, old.z) * 0.99985;
        let inlet = (p - vec2f(56.0, 88.0)) / vec2f(19.0, 16.0);
        fog += 0.009 * exp(-dot(inlet, inlet)) * (1.0 - fog * 0.5);
    }

    let u_flow = vec2f(old.x, (old.y + up.y + right.y + state(cell + RIGHT - DOWN).y) * 0.25);
    let v_flow = vec2f((old.x + left.x + down.x + state(cell + DOWN - RIGHT).x) * 0.25, old.y);
    var u = 0.0;
    var v = 0.0;
    if open && solid(cell + RIGHT).z == 0.0 {
        let trace = clear_trace(center + vec2f(0.5, 0.0), clamp(u_flow, vec2f(-2.1), vec2f(2.1)));
        u = filtered(trace - vec2f(1.0, 0.5), 0u, old.x);
        u += 0.025 * (left.x + right.x + up.x + down.x - 4.0 * old.x);
    }
    if open && solid(cell + DOWN).z == 0.0 {
        let trace = clear_trace(center + vec2f(0.0, 0.5), clamp(v_flow, vec2f(-2.1), vec2f(2.1)));
        v = filtered(trace - vec2f(0.5, 1.0), 1u, old.y);
        v += 0.025 * (left.y + right.y + up.y + down.y - 4.0 * old.y);
    }
    u = face_value(cell, RIGHT, u, 0u);
    v = face_value(cell, DOWN, v, 1u);
    textureStore(output, cell, vec4f(u, v, fog, 0.0));
}

fn velocity(p: vec2i) -> vec2f {
    return 0.5 * (state(p).xy + vec2f(state(p - RIGHT).x, state(p - DOWN).y));
}

@compute @workgroup_size(8, 8)
fn curl(@builtin(global_invocation_id) id: vec3u) {
    if !in_bounds(id) { return; }
    let p = vec2i(id.xy);
    let right = velocity(p + RIGHT);
    let left = velocity(p - RIGHT);
    let down = velocity(p + DOWN);
    let up = velocity(p - DOWN);
    let omega = 0.5 * (right.y - left.y - down.x + up.x);
    textureStore(output, p, vec4f(omega, 0.0, 0.0, 0.0));
}

fn omega(p: vec2i) -> f32 {
    return textureLoad(auxiliary, address(p), 0).x;
}

@compute @workgroup_size(8, 8)
fn forces(@builtin(global_invocation_id) id: vec3u) {
    if !in_bounds(id) { return; }
    let p = vec2i(id.xy);
    let old = state(p);
    let position = vec2f(p) + 0.5;
    // Ventilation draws smoke from the doorway into the right room.
    let right_room = smoothstep(HINGE.x, HINGE.x + 12.0, position.x);
    let exhaust = (position - vec2f(185.0, 76.0)) / vec2f(42.0, 30.0);
    let draft = vec2f(0.032, 0.0) * exp(-dot(exhaust, exhaust));
    let slope = vec2f(abs(omega(p + RIGHT)) - abs(omega(p - RIGHT)),
                     abs(omega(p + DOWN)) - abs(omega(p - DOWN)));
    let normal = slope / max(length(slope), 0.003);
    let confinement = 0.16 * omega(p) * vec2f(normal.y, -normal.x);
    var flow = clamp(old.xy * 0.987 + right_room * (draft + confinement),
                     vec2f(-2.1), vec2f(2.1));
    flow.x = face_value(p, RIGHT, flow.x, 0u);
    flow.y = face_value(p, DOWN, flow.y, 1u);
    textureStore(output, p, vec4f(flow, old.z, 0.0));
}

fn flow_divergence(p: vec2i) -> f32 {
    let current = state(p);
    return current.x - state(p - RIGHT).x + current.y - state(p - DOWN).y;
}

@compute @workgroup_size(8, 8)
fn divergence(@builtin(global_invocation_id) id: vec3u) {
    if !in_bounds(id) { return; }
    let p = vec2i(id.xy);
    let div = select(flow_divergence(p), 0.0, solid(p).z > 0.0);
    textureStore(output, p, vec4f(div, 0.0, 0.0, 0.0));
}

@compute @workgroup_size(8, 8)
fn jacobi(@builtin(global_invocation_id) id: vec3u) {
    if !in_bounds(id) { return; }
    let p = vec2i(id.xy);
    if solid(p).z > 0.0 {
        textureStore(output, p, vec4f(0.0));
        return;
    }
    let neighbours = array<vec2i, 4>(p - RIGHT, p + RIGHT, p - DOWN, p + DOWN);
    var total = 0.0;
    var count = 0.0;
    for (var i = 0u; i < 4u; i++) {
        let n = neighbours[i];
        let open = 1.0 - solid(n).z;
        total += state(n).x * open;
        count += open;
    }
    let div = textureLoad(auxiliary, p, 0).x;
    let estimate = (total - div) / max(count, 1.0);
    // Dampen alternating pressure error carried over from the previous tick.
    let value = select(0.0, mix(state(p).x, estimate, 2.0 / 3.0), count > 0.0);
    textureStore(output, p, vec4f(value, 0.0, 0.0, 0.0));
}

fn pressure(p: vec2i) -> f32 {
    return textureLoad(auxiliary, address(p), 0).x;
}

@compute @workgroup_size(8, 8)
fn project(@builtin(global_invocation_id) id: vec3u) {
    if !in_bounds(id) { return; }
    let p = vec2i(id.xy);
    let before = state(p);
    let center = pressure(p);
    let u = face_value(p, RIGHT, before.x - (pressure(p + RIGHT) - center), 0u);
    let v = face_value(p, DOWN, before.y - (pressure(p + DOWN) - center), 1u);
    textureStore(output, p, vec4f(u, v, before.z, 0.0));
}

@compute @workgroup_size(8, 8)
fn diagnostics(@builtin(global_invocation_id) id: vec3u) {
    if !in_bounds(id) { return; }
    let p = vec2i(id.xy);
    let cell = state(p);
    let pre_div = textureLoad(auxiliary, p, 0).x;
    let div = flow_divergence(p);
    let after = select(div, 0.0, solid(p).z > 0.0);
    let max_speed = max(abs(cell.x), abs(cell.y));
    textureStore(output, p, vec4f(pre_div, after, cell.z, max_speed));
}
