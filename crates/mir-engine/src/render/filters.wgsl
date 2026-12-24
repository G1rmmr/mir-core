@group(1) @binding(0) var extra:texture_2d<f32>;
fn texel()->vec2<f32>{return 1./vec2<f32>(textureDimensions(source));}
fn luminance(c:vec3<f32>)->f32{return dot(c,vec3<f32>(0.299,0.587,0.114));}
@fragment fn extract(v: Vertex) -> @location(0) vec4<f32> {
    // Integrate the visible emitter coverage, including thin lamp filaments.
    let footprint = fwidth(v.uv);
    var sum = vec3<f32>(0.);
    for (var y = 0; y < 4; y++) {
        for (var x = 0; x < 4; x++) {
            let offset = (vec2<f32>(f32(x), f32(y)) + 0.5) / 4.0 - 0.5;
            sum += sample_at(v.uv + offset * footprint);
        }
    }
    return vec4<f32>(sum / 16.0, 1.);
}

fn symmetric_pair(uv: vec2<f32>, delta: vec2<f32>) -> vec3<f32> {
    return sample_at(uv + delta) + sample_at(uv - delta);
}

fn gaussian(uv: vec2<f32>, axis: vec2<f32>) -> vec4<f32> {
    // Normalized Gaussian, sigma 3.3 bloom texels, radius 10. Each linear sample
    // combines two adjacent taps so all 21 texels contribute without gaps.
    var color = sample_at(uv) * 0.12106147;
    color += symmetric_pair(uv, axis * 1.465619) * 0.21637892;
    color += symmetric_pair(uv, axis * 3.420336) * 0.13815570;
    color += symmetric_pair(uv, axis * 5.376355) * 0.06159801;
    color += symmetric_pair(uv, axis * 7.334321) * 0.01917248;
    color += symmetric_pair(uv, axis * 9.294763) * 0.00416415;
    return vec4<f32>(color, 1.);
}

@fragment fn horizontal(v: Vertex) -> @location(0) vec4<f32> {
    return gaussian(v.uv, vec2<f32>(texel().x, 0.));
}
@fragment fn vertical(v: Vertex) -> @location(0) vec4<f32> {
    return gaussian(v.uv, vec2<f32>(0., texel().y));
}
@fragment fn composite(v:Vertex)->@location(0) vec4<f32>{
    return vec4<f32>(sample_at(v.uv)+textureSampleLevel(extra,linear_sampler,v.uv,0.).rgb*0.85,1.);
}
// Directional FXAA: estimate the edge tangent from diagonal luminance and reject out-of-range blends.
@fragment fn fxaa(v:Vertex)->@location(0) vec4<f32>{
    let s=texel(); let p=v.uv; let c=sample_at(p);let m=sqrt(luminance(c));
    let nw=sqrt(luminance(sample_at(p+vec2<f32>(-1.,-1.)*s)));
    let ne=sqrt(luminance(sample_at(p+vec2<f32>(1.,-1.)*s)));
    let sw=sqrt(luminance(sample_at(p+vec2<f32>(-1.,1.)*s)));
    let se=sqrt(luminance(sample_at(p+vec2<f32>(1.,1.)*s)));
    let lo=min(m,min(min(nw,ne),min(sw,se)));let hi=max(m,max(max(nw,ne),max(sw,se)));
    if hi-lo<max(0.025,hi*0.095){return vec4<f32>(c,1.);}
    let d=vec2<f32>(sw+se-nw-ne,nw+sw-ne-se);
    let dir=clamp(d/(min(abs(d.x),abs(d.y))+max((nw+ne+sw+se)*0.03125,0.0078125)),vec2<f32>(-8.),vec2<f32>(8.))*s;
    let a=0.5*(sample_at(p-dir/6.)+sample_at(p+dir/6.));
    let b=a*0.5+0.25*(sample_at(p-dir*0.5)+sample_at(p+dir*0.5));
    let lb=sqrt(luminance(b));return vec4<f32>(select(b,a,lb<lo||lb>hi),1.);
}

// Camera effects use the world image, separate from the emission-only bloom input.
struct CameraEffectUniform {
    color_and_radius: vec4<f32>,
    // Bounds in normalized texture coordinates, including half a texel of padding.
    bounds: vec4<f32>,
};
@group(2) @binding(0) var<uniform> camera_effect: CameraEffectUniform;

fn sample_world(uv: vec2<f32>) -> vec4<f32> {
    let coords = clamp(uv, camera_effect.bounds.xy, camera_effect.bounds.zw);
    return textureSampleLevel(source, linear_sampler, coords, 0.);
}

fn camera_color(color: vec4<f32>) -> vec4<f32> {
    return vec4<f32>(color.rgb * camera_effect.color_and_radius.rgb, color.a);
}

fn camera_gaussian(uv: vec2<f32>, axis: vec2<f32>) -> vec4<f32> {
    let radius = i32(camera_effect.color_and_radius.w);
    let sigma = max(f32(radius) / 3., 0.5);
    var sum = sample_world(uv);
    var weights = 1.;
    for (var i = 1; i <= radius; i++) {
        let offset = f32(i);
        let weight = exp(-0.5 * offset * offset / (sigma * sigma));
        sum += weight * (sample_world(uv + axis * offset) + sample_world(uv - axis * offset));
        weights += 2. * weight;
    }
    return sum / weights;
}

@fragment fn camera_grade(v: Vertex) -> @location(0) vec4<f32> {
    return camera_color(sample_world(v.uv));
}
@fragment fn camera_blur_x(v: Vertex) -> @location(0) vec4<f32> {
    return camera_gaussian(v.uv, vec2<f32>(texel().x, 0.));
}
@fragment fn camera_blur_y(v: Vertex) -> @location(0) vec4<f32> {
    return camera_color(camera_gaussian(v.uv, vec2<f32>(0., texel().y)));
}
