@group(0) @binding(1) var smoke: texture_2d<f32>;

@vertex
fn vs(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    let triangle = array<vec2f, 3>(vec2f(-1.0, -1.0), vec2f(3.0, -1.0), vec2f(-1.0, 3.0));
    return vec4f(triangle[index], 0.0, 1.0);
}

fn hash(p: vec2f) -> f32 {
    return fract(sin(dot(p, vec2f(127.1, 311.7))) * 43758.5453);
}

fn noise(p: vec2f) -> f32 {
    let cell = floor(p);
    let t = fract(p);
    let w = t*t*(3.0-2.0*t);
    return mix(mix(hash(cell), hash(cell + vec2f(1.0, 0.0)), w.x),
               mix(hash(cell + vec2f(0.0, 1.0)), hash(cell + 1.0), w.x), w.y);
}

fn density(p: vec2f) -> f32 {
    let grid = clamp(p - 0.5, vec2f(0.0), vec2f(SIZE) - 1.0);
    let base = vec2i(grid);
    let t = fract(grid);
    let right = min(base + vec2i(1, 0), SIZE - 1);
    let down = min(base + vec2i(0, 1), SIZE - 1);
    let diagonal = min(base + 1, SIZE - 1);
    return mix(mix(textureLoad(smoke, base, 0).z, textureLoad(smoke, right, 0).z, t.x),
               mix(textureLoad(smoke, down, 0).z, textureLoad(smoke, diagonal, 0).z, t.x), t.y);
}

fn light(p: vec2f, xy: vec2f, spread: vec2f) -> f32 {
    let x = (p - xy) / spread;
    return exp(-dot(x, x));
}

fn vent(p: vec2f, center: vec2f) -> vec3f {
    let local = p - center;
    let frame = 1.0 - smoothstep(-0.22, 0.22, box_distance(local, vec2f(0.0), vec2f(6.5, 3.25)));
    let slats = 1.0 - smoothstep(0.22, 0.50, abs(fract(local.x / 1.48) - 0.5));
    let core = 1.0 - smoothstep(-0.22, 0.22, box_distance(local, vec2f(0.0), vec2f(5.7, 2.45)));
    return frame * (vec3f(0.10, 0.117, 0.124) * (1.0 - core) + vec3f(0.047) * core * slats);
}

@fragment
fn fs(@builtin(position) screen: vec4f) -> @location(0) vec4f {
    let viewport = settings.camera.xy;
    let scale = min(viewport.x / f32(SIZE.x), viewport.y / f32(SIZE.y));
    let p = (screen.xy - viewport * 0.5) / scale + vec2f(SIZE) * 0.5;
    let side = p - vec2f(128.0, 73.0);
    let room_outline = box_distance(p, vec2f(128.0, 73.0), vec2f(110.0, 58.0));
    let background_glow = light(p, vec2f(128.0, 67.0), vec2f(132.0, 82.0));
    let grain = hash(floor(screen.xy)) - 0.5;
    var color = vec3f(0.007, 0.011, 0.015) + vec3f(0.006, 0.009, 0.011) * background_glow;
    let line = min(abs(fract(p.x / 8.0) - 0.5), abs(fract(p.y / 8.0) - 0.5));
    color += vec3f(0.0035, 0.0051, 0.007) * (1.0 - smoothstep(0.0, 0.028, line));
    color *= mix(0.40, 1.0, smoothstep(0.0, 13.0, room_outline));
    if room_outline > 0.25 {
        return vec4f(max(vec3f(0.0), color + grain * 0.0019), 1.0);
    }

    let walls = wall_distance(p);
    let warm = light(p, vec2f(74.0, 81.0), vec2f(53.0, 41.0));
    let cool = light(p, vec2f(186.0, 59.0), vec2f(49.0, 45.0));
    let tile = 1.0 - smoothstep(0.01, 0.055, min(abs(fract(p.x / 12.0) - 0.5),
                                                abs(fract(p.y / 12.0) - 0.5)));
    let concrete = 0.58 + 0.22 * noise(p * 0.24) + 0.16 * noise(p * 0.94)
        + 0.11 * hash(floor(p / 12.0 + 0.5));
    let edge_light = mix(0.46, 1.0, smoothstep(0.0, 7.0, walls));
    var floor_color = (vec3f(0.047, 0.052, 0.057) + warm * vec3f(0.085, 0.046, 0.014)
                    + cool * vec3f(0.026, 0.053, 0.071)) * concrete * edge_light * (1.0 - 0.28 * tile);
    floor_color += vent(p, vec2f(55.0, 88.0)) + vent(p, vec2f(207.0, 52.0));
    let threshold = 1.0 - smoothstep(0.0, 0.33,
        box_distance(p, vec2f(128.0, 93.9), vec2f(2.25, 1.05)));
    let stripe = smoothstep(0.38, 0.49, fract((p.x + p.y)*0.65));
    floor_color += threshold * mix(vec3f(0.031), vec3f(0.20, 0.12, 0.028), stripe);

    // Approximate smoke scattering from the actual transported density. The
    // coarse projected light rays only affect lighting, never the fluid state.
    let fog = density(p);
    let depth = 0.31 * density(p + vec2f(-4.0, -3.0))
              + 0.26 * density(p + vec2f(-8.0, -5.0))
              + 0.18 * density(p + vec2f(-13.0, -8.0))
              + 0.12 * density(p + vec2f(-19.0, -11.0));
    let cloud_shadow = exp(-1.42 * depth);
    let volume_light = 0.36 + 0.91 * cloud_shadow;
    let edge = clamp((fog - density(p + vec2f(-1.6, -1.0))) * 0.74, -0.12, 0.16);
    let scattering = (vec3f(0.235, 0.270, 0.290) + warm * vec3f(0.30, 0.171, 0.048)
                  + cool * vec3f(0.095, 0.163, 0.207)) * volume_light + edge;
    color = mix(floor_color * exp(-0.24 * depth), scattering, 1.0 - exp(-1.31 * fog));

    let cap = vec3f(0.10, 0.124, 0.139) * (0.87 + 0.25 * noise(p * 0.72));
    let edge_mark = smoothstep(-0.62, -0.32, walls) - smoothstep(-0.19, 0.07, walls);
    let rim = cap + vec3f(0.082, 0.105, 0.120) * edge_mark;
    let lip = 1.0 - smoothstep(-0.30, 0.14, abs(room_outline) - 0.47);
    color = mix(rim + lip * vec3f(0.043, 0.056, 0.063), color, smoothstep(-0.18, 0.18, walls));

    let local = door_coordinates(p);
    let leaf = door_distance(local);
    let shadow = door_distance(door_coordinates(p - vec2f(1.05, 1.12)));
    color *= mix(0.58, 1.0, smoothstep(-0.10, 1.6, shadow));
    let highlight = max(settings.door.w, settings.camera.z);
    var steel = mix(vec3f(0.038, 0.167, 0.156), vec3f(0.065, 0.275, 0.229), highlight);
    let bevel = smoothstep(0.5, 1.6, abs(local.x));
    steel *= mix(1.0, 0.53, bevel);
    let bolts = length(vec2f(local.x, min(abs(local.y - 2.0), abs(local.y - 39.5))));
    steel = mix(vec3f(0.24, 0.31, 0.28), steel, smoothstep(0.27, 0.62, bolts));
    color = mix(steel, color, smoothstep(-0.18, 0.18, leaf));
    let grip_distance = length(local - vec2f(0.0, 35.5));
    let ring = (1.0 - smoothstep(0.16, 0.44, abs(grip_distance - 2.35)));
    let center = 1.0 - smoothstep(0.45, 0.74, grip_distance);
    color = mix(color, vec3f(0.67, 0.95, 0.75), max(ring * (0.59 + 0.40 * highlight), center));
    let pin = 1.0 - smoothstep(1.55, 1.87, length(p - HINGE));
    color = mix(color, vec3f(0.25, 0.28, 0.27), pin);
    let vignette = 1.0 - 0.10 * dot(side / vec2f(111.0, 76.0), side / vec2f(111.0, 76.0));
    return vec4f(max(vec3f(0.0), color * vignette + grain * 0.0026), 1.0);
}
