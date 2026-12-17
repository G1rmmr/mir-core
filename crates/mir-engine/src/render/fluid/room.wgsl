const SIZE = vec2i(256, 144);
const HINGE = vec2f(128.0, 55.0);
const LEAF_LENGTH = 42.0;
const LEAF_HALF_WIDTH = 1.65;

struct Settings {
    door: vec4f,    // angle from closed, radians per tick, unused, hover
    camera: vec4f,  // viewport width, height, dragging, unused
}

@group(0) @binding(0) var<uniform> settings: Settings;

fn box_distance(p: vec2f, center: vec2f, half_size: vec2f) -> f32 {
    let d = abs(p - center) - half_size;
    return length(max(d, vec2f(0.0))) + min(max(d.x, d.y), 0.0);
}

fn wall_distance(p: vec2f) -> f32 {
    let enclosure = -box_distance(p, vec2f(128.0, 73.0), vec2f(106.0, 54.0));
    let upper_partition = box_distance(p, vec2f(128.0, 37.0), vec2f(2.2, 18.0));
    let lower_partition = box_distance(p, vec2f(128.0, 112.0), vec2f(2.2, 15.0));
    return min(enclosure, min(upper_partition, lower_partition));
}

fn door_coordinates(p: vec2f) -> vec2f {
    let angle = settings.door.x;
    let along = vec2f(sin(angle), cos(angle));
    let across = vec2f(along.y, -along.x);
    let relative = p - HINGE;
    return vec2f(dot(relative, across), dot(relative, along));
}

fn door_distance(local: vec2f) -> f32 {
    return box_distance(local, vec2f(0.0, LEAF_LENGTH * 0.5),
                        vec2f(LEAF_HALF_WIDTH, LEAF_LENGTH * 0.5));
}
