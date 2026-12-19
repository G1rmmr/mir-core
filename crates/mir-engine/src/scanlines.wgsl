struct PostVertex { @builtin(position) position:vec4<f32>, @location(0) @interpolate(flat) seed:u32 };
@vertex fn vertex_main(@builtin(vertex_index) index: u32,@builtin(instance_index) seed:u32) -> PostVertex {
    let uv = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    return PostVertex(vec4<f32>(uv * 2.0 - 1.0, 0.0, 1.0),seed);
}

@fragment fn fragment_main(in:PostVertex) -> @location(0) vec4<f32> {
    return vec4<f32>(0.0, 0.0, 0.0, select(0.0, 0.18, u32(in.position.y) % 4u == 0u));
}

@fragment fn grain_fragment(in:PostVertex)->@location(0) vec4<f32> {
    let p=vec2<u32>(in.position.xy);
    var h=p.x*1973u+p.y*9277u+in.seed*26699u;
    h=(h^(h>>16u))*2246822519u;
    h=h^(h>>13u);
    let noise=f32(h&65535u)/65535.-0.5;
    return vec4<f32>(vec3<f32>(0.5+0.14*noise),1.);
}

@vertex fn depth_reset_vertex(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    let corner = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    return vec4<f32>(corner * 2.0 - 1.0, 1.0, 1.0);
}

@fragment fn depth_reset_fragment() -> @location(0) vec4<f32> {
    return vec4<f32>(0.0);
}
