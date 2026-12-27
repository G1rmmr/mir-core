//! Pure source assembly shared with the native Windows FXC build step.
//! No graphics device, adapter queries or file-system access are needed here.
pub(super) const WATER_SHADER: &str = include_str!("../water.wgsl");
const PRIMITIVE_SHADER: &str = r#"
struct Camera { view_proj: mat4x4<f32> };
@group(0) @binding(0) var<uniform> camera: Camera;
struct Lamp { position_radius:vec4<f32>, cone:vec4<f32>, color:vec4<f32> };
struct LightData { lamps:array<Lamp,16>, mode:vec4<f32>, count:vec4<f32> };
@group(3) @binding(0) var transport_map:texture_2d<f32>;
@group(3) @binding(1) var transport_sampler:sampler;
@group(2) @binding(0) var depth_map:texture_2d<f32>;
@group(2) @binding(1) var<uniform> lights:LightData;
@group(1) @binding(0) var sprite_texture: texture_2d<f32>;
@group(1) @binding(1) var sprite_sampler: sampler;
@group(1) @binding(2) var material_parameters: texture_2d<f32>;
@group(1) @binding(3) var material_normal_map: texture_2d<f32>;
@group(1) @binding(4) var material_extra: texture_2d<f32>;
@group(1) @binding(5) var material_height_map: texture_2d<f32>;
struct Output { @builtin(position) position: vec4<f32>, @location(0) color: vec4<f32>, @location(1) uv: vec2<f32>, @location(2) disc: f32, @location(3) @interpolate(flat) emission_or_relief:u32, @location(4) world:vec2<f32>, @location(5) @interpolate(flat) receiver_surface_flags:u32, @location(6) bounce_albedo:vec3<f32>, @location(7) surface:vec3<f32>, @location(8) @interpolate(flat) protected_uv:vec4<f32>, @location(9) @interpolate(flat) packed_sheet:vec2<u32>, @location(10) image_uv:vec2<f32>, @location(11) local:vec2<f32>, @location(12) @interpolate(flat) user_parameters:vec4<f32> };
// A quad's corner coordinates: `rect` holds [u, v] at 0 and [u, v] at 1.
fn corner_uv(rect: vec4<f32>, high: vec2<bool>) -> vec2<f32> {
    return vec2<f32>(select(rect.x, rect.z, high.x), select(rect.y, rect.w, high.y));
}
@vertex fn vs_main(@builtin(vertex_index) index: u32, @location(0) c0: vec4<f32>, @location(1) c1: vec4<f32>, @location(2) c2: vec4<f32>, @location(3) color: vec4<f32>, @location(4) uv_rect: vec4<f32>, @location(5) disc: f32, @location(6) emission_or_relief:u32, @location(7) receives_light:f32, @location(8) bounce_albedo:vec3<f32>,@location(9) surface:vec4<f32>, @location(10) protected_uv:vec4<f32>, @location(11) sheet:vec4<u32>, @location(12) image_rect:vec4<f32>, @location(13) local_rect:vec4<f32>, @location(14) user_parameters:vec4<f32>) -> Output {
    var order = array<u32, 6>(0u, 1u, 2u, 0u, 2u, 3u);
    let corner = order[index];
    var corners = array<vec3<f32>, 4>(c0.xyz, vec3<f32>(c0.w, c1.xy), vec3<f32>(c1.zw, c2.x), c2.yzw);
    let position = corners[corner];
    // Corners 1 and 2 have u = 1 on the canvas, corners 0 and 1 have v = 1.
    let high = vec2<bool>(corner == 1u || corner == 2u, corner < 2u);
    var out: Output;
    out.position = camera.view_proj * vec4<f32>(position, 1.0);
    out.color = color;
    out.uv = corner_uv(uv_rect, high);
    out.disc = disc;
    out.emission_or_relief = emission_or_relief;
    out.world = position.xy;
    // The receiver is an integer owner row (or -1 for debug overlays), and
    // the material kind and map flags use eight bits. Keep both values exact
    // in one flat varying to satisfy the portable 31-component stage limit.
    out.receiver_surface_flags = (u32(i32(receives_light) + 1) << 8u) | u32(surface.x);
    out.surface=surface.yzw;
    out.bounce_albedo = bounce_albedo;
    out.protected_uv = protected_uv;
    // Preserve all four 16-bit sheet values, including both flag bits, even
    // for viewport textures with coordinates larger than authored PNGs.
    out.packed_sheet = vec2<u32>(sheet.x | (sheet.y << 16u), sheet.z | (sheet.w << 16u));
    out.image_uv = corner_uv(image_rect, high);
    out.local = corner_uv(local_rect, high);
    out.user_parameters = user_parameters;
    return out;
}
fn unpack_sheet(packed: vec2<u32>) -> vec4<f32> {
    let sheet = vec4<u32>(packed.x & 0xffffu, packed.x >> 16u, packed.y & 0xffffu, packed.y >> 16u);
    // Negative width marks repeat, negative height marks slot-relative linear filtering.
    let extent = vec2<f32>(sheet.zw & vec2<u32>(0x7fffu));
    return vec4<f32>(vec2<f32>(sheet.xy), select(extent, -extent, sheet.zw >= vec2<u32>(0x8000u)));
}
fn shadow_depth(index:i32,row:i32,receiver:f32)->f32 {
    let n=i32(textureDimensions(depth_map).x);
    // The power-of-two mask wraps negative angles without two signed remainders.
    let hit=textureLoad(depth_map,vec2<i32>(index & (n-1),row),0);
    return select(hit.x,hit.y,receiver>1. && hit.z==receiver);
}
fn polar_visibility(ray:vec2<f32>, r:f32, row:i32, source_radius:f32,receiver:f32)->f32 {
        let n=i32(textureDimensions(depth_map).x);
        let bins_per_radian=f32(n)/6.2831853;
        let angle=atan2(ray.y,ray.x)*bins_per_radian;
        var blocker=r;
        for(var i=0;i<7;i++){
            var offsets=array<i32,7>(-8,-4,-1,0,1,4,8);
            blocker=min(blocker,shadow_depth(i32(round(angle))+offsets[i]*(n/256),row,receiver));
        }
        let width=0.65+clamp(source_radius*(1./max(blocker,0.04)-1./max(r,0.04)),0.,0.55)*bins_per_radian;
        var visible=0.;
        for(var j=-5;j<=5;j++){
            let a=angle+width*f32(j)/5.;let base=i32(floor(a));
            let d=vec2<f32>(shadow_depth(base,row,receiver),shadow_depth(base+1,row,receiver));
            let v=clamp((d-r)/0.012+0.5,vec2<f32>(0.),vec2<f32>(1.));
            let continuous=clamp((mix(d.x,d.y,fract(a))-r)/0.012+0.5,0.,1.);
            visible+=select(mix(v.x,v.y,fract(a)),continuous,abs(d.x-d.y)<0.025);
        }
    return visible/11.;
}
fn shadow_visibility(ray:vec2<f32>, r:f32, row:i32, source_radius:f32,receiver:f32)->f32 {
    let lamp=lights.lamps[row];
    let path=u32(abs(lamp.position_radius.w))-1u;
    if path==3u { return 1.; }
    // Keep one distance traversal in the compiled shader. Legacy needs its
    // polar early-out; independent lights have no polar row to sample.
    let field = lights.count.z >= 0.5 && path != 0u;
    let independent = path == 1u;
    let legacy = path >= 4u;
    var polar = 1.;
    if !field || legacy {
        polar = polar_visibility(ray,r,row,source_radius,receiver);
        if !field || polar<=0. || receiver>1. { return polar; }
    }
    let world=lamp.position_radius.xy+ray/max(length(ray),0.00001)*r*lamp.position_radius.z;
    let radius=source_radius*lamp.position_radius.z;
    let jfa=jfa_shadow(world, lamp.position_radius.xy, radius, select(receiver, 0., independent), independent);
    if independent { return clamp(jfa,0.,1.); }
    if legacy { return select(polar,min(polar,jfa),jfa>=0.); }
    if jfa>=0. { return jfa; }
    return polar_visibility(ray,r,row,source_radius,receiver);
}
fn beam_envelope(lamp:Lamp,ray:vec2<f32>,r:f32)->f32 {
    let down=dot(ray,lamp.cone.xy);
    let side=dot(ray,vec2<f32>(-lamp.cone.y,lamp.cone.x));
    if lamp.cone.z<0. {return select(0.,smoothstep(0.,1.,1.-abs(side)/(-lamp.cone.z))*(1.-down*down),down>=0. && down<1.);}
    if r>=1. {return 0.;}
    let sigma=0.022+max(down,0.)*(0.51+0.30*max(down,0.))*lamp.cone.z;
    let profile=exp(-0.5*(side/sigma)*(side/sigma));
    return smoothstep(-0.035,0.,down)*profile*(1.-smoothstep(0.34,1.,r))/(1.+4.5*r*r);
}
fn spotlight(world:vec2<f32>, row:i32, bias:f32, receiver:f32)->f32 {
    let lamp=lights.lamps[row];
    let ray=(world-lamp.position_radius.xy)/lamp.position_radius.z;
    let r=length(ray);
    let point = lamp.position_radius.w<0.;
    var power = 0.;
    if point {
        if r>=1. { return 0.; }
        power=exp(-4.8*r*r)*(1.-smoothstep(0.34,1.,r));
    } else {
        power=beam_envelope(lamp,ray,r);
    }
    if !point && lamp.cone.z<0. {
        let n=i32(textureDimensions(depth_map).x);
        let u=clamp((dot(ray,vec2<f32>(-lamp.cone.y,lamp.cone.x))/(-lamp.cone.z)*0.5+0.5)*f32(n)-0.5,0.,f32(n-1));
        let d=dot(ray,lamp.cone.xy)-bias/lamp.position_radius.z;
        let a=clamp((shadow_depth(i32(floor(u)),row,receiver)-d)/0.012+0.5,0.,1.);
        let b=clamp((shadow_depth(i32(ceil(u)),row,receiver)-d)/0.012+0.5,0.,1.);
        return power*mix(a,b,fract(u));}
    if power<=0. {return 0.;}
    let radius = select(0.043, 0.105, point);
    return power * shadow_visibility(ray, max(0., r-bias/lamp.position_radius.z), row, radius, receiver);
}
const LAMP_EXPOSURE:f32=16.;
// Each transport texel traces one of four interleaved angular phases.
fn diffuse_transport(uv:vec2<f32>,offset:vec2<f32>)->vec4<f32> {
    let sample=textureSampleLevel(transport_map,transport_sampler,uv+offset,0.);
    return vec4<f32>(sample.rgb*sample.rgb,sample.a);
}
fn transport_at(pixel:vec2<f32>)->vec4<f32> {
    if lights.mode.z==0. {return vec4<f32>(0.);}
    let uv=pixel*lights.mode.zw;
    let half_texel=0.5/vec2<f32>(textureDimensions(transport_map));
    let cross=vec2<f32>(half_texel.x,-half_texel.y);
    let field=0.25*(diffuse_transport(uv,half_texel)+diffuse_transport(uv,-half_texel)
                   +diffuse_transport(uv,cross)+diffuse_transport(uv,-cross));
    return vec4<f32>(LAMP_EXPOSURE*field.rgb,field.a);
}
fn material(rgb:vec3<f32>, emitting:bool)->vec3<f32> {
    return select(rgb,vec3<f32>(dot(rgb,vec3<f32>(0.2126,0.7152,0.0722))),lights.mode.x>0.5 && !emitting);
}
fn emitter_intensity(in: Output) -> f32 {
    // Lit mapped materials repurpose the otherwise-zero emitter word.
    if (in.receiver_surface_flags >> 8u) > 1u && (in.receiver_surface_flags & 144u) != 0u { return 0.; }
    return bitcast<f32>(in.emission_or_relief);
}
// The atlas stores distance in linear bytes, centered at 0.5 with a four-texel range.
fn msdf_median(v: vec3<f32>) -> f32 {
    return max(min(v.r, v.g), min(max(v.r, v.g), v.b));
}
fn msdf_srgb(v: vec3<f32>) -> vec3<f32> {
    return select(pow((v + vec3<f32>(0.055)) / 1.055, vec3<f32>(2.4)), v / 12.92, v <= vec3<f32>(0.04045));
}
fn msdf_label(in: Output, texel: vec4<f32>, uv_width: vec2<f32>) -> vec4<f32> {
    let texels_per_pixel = max(uv_width * vec2<f32>(textureDimensions(sprite_texture)), vec2<f32>(0.0001));
    let screen_range = max(0.5 * dot(vec2<f32>(8.0), 1.0 / texels_per_pixel), 1.0);
    let sd = msdf_median(texel.rgb) - 0.5;
    let distance = sd * screen_range;
    let fill = clamp(distance + 0.5, 0.0, 1.0);
    let outer = clamp(distance + 0.5 + min(in.user_parameters.x, screen_range * 0.45), 0.0, 1.0);
    let rgb = mix(msdf_srgb(in.user_parameters.yzw), msdf_srgb(in.color.rgb), fill / max(outer, 0.0001));
    return vec4<f32>(rgb, outer * in.color.a);
}
// Only the opt-in standalone PMA binding exposes two levels.
fn sprite_color(uv: vec2f, dx: vec2f, dy: vec2f) -> vec4f {
    if textureNumLevels(sprite_texture) == 1u {
        return textureSample(sprite_texture, sprite_sampler, uv);
    }
    let size = vec2f(textureDimensions(sprite_texture));
    let span = max(length(dx * size), length(dy * size));
    var c: vec4f;
    if span <= 1. {
        c = textureSampleLevel(sprite_texture,sprite_sampler,uv,0.);
    } else {
        // Cap support at four source texels per axis to preserve conservative cropping.
        let a = clamp(dx * size,vec2f(-4.),vec2f(4.)) * 0.25 / size;
        let b = clamp(dy * size,vec2f(-4.),vec2f(4.)) * 0.25 / size;
        let lod = clamp(log2(span)-1.,0.,1.);
        c = 0.25 * (textureSampleLevel(sprite_texture,sprite_sampler,uv+a+b,lod)
            + textureSampleLevel(sprite_texture,sprite_sampler,uv+a-b,lod)
            + textureSampleLevel(sprite_texture,sprite_sampler,uv-a+b,lod)
            + textureSampleLevel(sprite_texture,sprite_sampler,uv-a-b,lod));
    }
    // Existing lighting and blend stages consume straight linear RGB.
    return vec4f(c.rgb / max(c.a, 0.000001), c.a);
}

fn shade(in: Output) -> vec4<f32> {
    let sheet = unpack_sheet(in.packed_sheet);
    let surface_flags = in.receiver_surface_flags & 255u;
    let receiver = f32(i32(in.receiver_surface_flags >> 8u) - 1);
    let du=dpdx(in.uv); let dv=dpdy(in.uv);
    let ddx_world=dpdx(in.world); let ddy_world=dpdy(in.world);
    // Geometry effects and standalone parameter maps cover the logical sprite.
    // Sample the sheet at pixel centres only at the borders. Insetting the quad
    // itself would stretch the two outer texels and distort nearest sampling.
    var local_uv = in.uv;
    var sample_uv = in.uv;
    let repeat = sheet.z < 0.;
    if sheet.z != 0. {
        let size = vec2<f32>(textureDimensions(sprite_texture));
        let rect = vec4<f32>(sheet.xy, abs(sheet.zw));
        if sheet.w < 0. {
            // Snap the filter weights before translating to the page. Interpolating
            // normalized page UVs can put the same pixel on opposite rounding ties.
            let p = select(in.uv, fract(in.local) * rect.zw, repeat);
            let texels = round(p * 256.) / 256.;
            sample_uv = (rect.xy + clamp(texels, vec2<f32>(0.5), rect.zw - 0.5)) / size;
        } else {
            local_uv = (in.uv * size - rect.xy) / rect.zw;
            if repeat { sample_uv = (rect.xy + fract(local_uv) * rect.zw) / size; }
            sample_uv = clamp(sample_uv, (rect.xy + vec2<f32>(0.5)) / size, (rect.xy + rect.zw - vec2<f32>(0.5)) / size);
        }
    }
    // Carried values rather than ones derived from the page, so that a packed image's
    // disc edge, protection and user material match the same image drawn on its own.
    if in.local.x > -0.5 { local_uv = in.local; }
    // A repeating sprite's material sees one copy: its parameter map and user material
    // take the wrapped coordinates, while its disc edge and glow cover the whole sprite.
    let copy_uv = select(local_uv, fract(local_uv), repeat);
    let image_uv = select(select(in.uv, in.image_uv, in.image_uv.x > -0.5), copy_uv, repeat);
    // Derivatives of the unwrapped material coordinate avoid a discontinuity at repeated seams.
    let map_dx = dpdx(local_uv); let map_dy = dpdy(local_uv);
    let texel=sprite_color(sample_uv, map_dx, map_dy);
    let sampled=texel*in.color;
    if receiver < 0. || (all(image_uv >= in.protected_uv.xy) && all(image_uv < in.protected_uv.zw)) { return sampled; }
    let authored = apply_user_material(sampled, image_uv, lights.count.y, in.user_parameters, (surface_flags & 64u) != 0u);
    let color=vec4<f32>(material(authored.rgb,emitter_intensity(in)>0.),authored.a);
    let water = in.disc >= 4.;
    if !water {
        if in.disc > 1.5 {
            let r=length((local_uv-vec2<f32>(0.5))*2.);
            let core=exp(-8.*r*r);
            let glow=exp(-3.*r*r)*(1.-smoothstep(0.75,1.,r));
            if glow<0.002 {discard;}
            return vec4<f32>(mix(color.rgb, vec3<f32>(1.),core*0.75),color.a*glow);
        }
        if (in.disc > 0.5 && distance(local_uv, vec2<f32>(0.5)) > 0.5) || color.a <= 0.001 { discard; }
        if receiver <= 0. { return color; }
    }

    let surface = !water && surface_flags > 0u;
    let mapped = (surface_flags & 144u) != 0u;
    let kind = f32(surface_flags & 3u);
    let base = color.rgb;
    var eye: vec3<f32>;
    var shore_y: f32;
    var depth: f32;
    var normal = vec3<f32>(0., 0., 1.);
    var relief = 0.;
    var metal: f32;
    var rough: f32;
    var water_color: vec3<f32>;
    var sum = vec3<f32>(0.);
    if water {
        let slopes = water_slopes(in.uv, in.disc-4.);
        normal = normalize(vec3<f32>(-slopes.x,1.,-slopes.y));
        let dimensions=vec2<f32>(textureDimensions(sprite_texture));
        eye=water_eye(in.position.y/dimensions.y);
        let ci=clamp(dot(normal,eye),0.,1.);
        let bent=refract(-eye,normal,1./1.333);
        let ct=clamp(-dot(normal,bent),0.,1.);
        let fresnel=dielectric_reflectance(ci,ct);
        let determinant=du.x*dv.y-dv.x*du.y;
        let along_u=vec2<f32>(dv.y,-du.y)/determinant;
        let along_v=vec2<f32>(-dv.x,du.x)/determinant;
        let shore_distance=length(along_v)*in.uv.y;
        let ray=reflect(-eye,normal);
        let flat_ray=reflect(-eye,vec3<f32>(0.,1.,0.));
        let shift=(ray.xy-flat_ray.xy)*vec2<f32>(1.,-1.)*shore_distance*0.36;
        let reflected_uv=(in.position.xy-2.*along_v*in.uv.y+shift)/dimensions;
        let lod=log2(1.+shore_distance*0.18);
        let sky=textureSampleLevel(sprite_texture,sprite_sampler,reflected_uv,lod).rgb;
        let edge=min(reflected_uv,vec2<f32>(1.)-reflected_uv);
        let coverage=smoothstep(0.,0.016,min(edge.x,edge.y));
        let flat=refract(-eye,vec3<f32>(0.,1.,0.),1./1.333);
        let offset=(bent.xz/max(0.18,-bent.y)-flat.xz/max(0.18,-flat.y))*vec2<f32>(0.055,0.135);
        let under_uv=(in.position.xy+along_u*offset.x+along_v*max(offset.y,-in.uv.y))/dimensions;
        let bottom=textureSampleLevel(sprite_texture,sprite_sampler,under_uv,0.).rgb;
        let travel=0.72/max(0.2,-bent.y);
        let extinction=select(vec3<f32>(0.58,0.26,0.17),vec3<f32>(0.28),lights.mode.x>0.5);
        let transmission=exp(-extinction*travel);
        let tint=material(in.color.rgb,false);
        // Refracted surfaces already carry their own indirect light. Only the body tint receives it here.
        let field=transport_at(in.position.xy);
        let scatter=tint*(1.-field.a)+material(in.bounce_albedo,false)*field.rgb;
        let body=bottom*transmission*(0.96+0.06*slopes.z)+scatter*(1.-transmission);
        let reflected=mix(tint,sky,coverage);
        let world_v=(du.x*ddy_world-dv.x*ddx_world)/determinant;
        shore_y=(in.world-world_v*in.uv.y).y;
        depth=length(world_v)*in.uv.y;
        water_color=mix(body,reflected,fresnel);
    } else if surface {
        // Orthographic 2D microfacet response. Relief only changes the light vector.
        var parameters = vec3<f32>(1.0);
        let flags = surface_flags;
        if (flags & 12u) != 0u {
            parameters = sample_map(material_parameters, copy_uv, (flags & 8u) != 0u);
        }
        // Convert a tangent-space normal to world axes using the sprite's UV mapping.
        // Texture V grows down the image, while the encoded +Y points upward.
        let normal_strength = f32(in.emission_or_relief & 65535u) / 8192.;
        let height_strength = f32(in.emission_or_relief >> 16u) / 8192.;
        if mapped {
            let linear_filter = (flags & 32u) != 0u;
            var raw = vec3<f32>(0., 0., 1.);
            if (flags & 16u) != 0u {
                raw = sample_map(material_normal_map, copy_uv, linear_filter) * 2. - 1.;
                raw = vec3<f32>(raw.xy * normal_strength, max(0.001, raw.z));
            }
            if (flags & 128u) != 0u && height_strength > 0. {
                relief = sample_height(material_height_map, copy_uv, linear_filter, repeat) * height_strength;
            }
            let determinant = du.x * dv.y - du.y * dv.x;
            if abs(determinant) > 1e-12 {
                let right = (dv.y * ddx_world - du.y * ddy_world) / determinant;
                let up = (dv.x * ddx_world - du.x * ddy_world) / determinant;
                if dot(right, right) > 1e-12 && dot(up, up) > 1e-12 {
                    var gradient = vec2<f32>(0.);
                    if (flags & 128u) != 0u && height_strength > 0. {
                        let map_det = map_dx.x * map_dy.y - map_dx.y * map_dy.x;
                        if abs(map_det) > 1e-12 {
                            let map_right = (map_dy.y * ddx_world - map_dx.y * ddy_world) / map_det;
                            let map_up = (map_dy.x * ddx_world - map_dx.x * ddy_world) / map_det;
                            let texel_step = 1. / vec2<f32>(textureDimensions(material_height_map));
                            let x = vec2<f32>(texel_step.x, 0.);
                            let y = vec2<f32>(0., texel_step.y);
                            let hx = sample_height(material_height_map, copy_uv+x, linear_filter, repeat)
                                   - sample_height(material_height_map, copy_uv-x, linear_filter, repeat);
                            let hy = sample_height(material_height_map, copy_uv-y, linear_filter, repeat)
                                   - sample_height(material_height_map, copy_uv+y, linear_filter, repeat);
                            gradient = vec2<f32>(hx, hy) * height_strength /
                                max(vec2<f32>(1e-6), 2. * texel_step * vec2<f32>(length(map_right), length(map_up)));
                        }
                    }
                    let tangent = raw.xy - gradient * raw.z;
                    normal = normalize(vec3<f32>(normalize(right)*tangent.x + normalize(up)*tangent.y, raw.z));
                }
            }
        }
        metal=in.surface.y * parameters.g;
        rough=max(0.12,in.surface.x * parameters.r);
        let emission = in.surface.z * parameters.b;
        if kind>2.5 {return vec4<f32>(base*(1.+emission),color.a);}
        let field=transport_at(in.position.xy);
        sum=base*(1.-field.a+emission)+material(texel.rgb*in.bounce_albedo,false)*field.rgb;
    }

    // FXC inlines shadow traversal at each call site. Share the light loop
    // across water, material surfaces and ordinary receivers.
    let bias = select(0.14, 0.015, water);
    let owner = select(receiver, 0., water);
    if water || surface || lights.mode.y>0. {
        for (var i=0; i<i32(lights.count.x); i++) {
            let lamp = lights.lamps[i];
            if lamp.position_radius.w==0. || (!surface && lamp.position_radius.w<0.) { continue; }
            let z = lamp.cone.w - relief;
            if surface && z<=0. { continue; }
            var power = spotlight(in.world, i, bias, owner);
            if water {
                if power<=0. { continue; }
                let to_lamp=normalize(vec3<f32>(lamp.position_radius.x-in.world.x,
                    max(0.02,lamp.position_radius.y-shore_y),-0.25-2.6*depth));
                let half_ray=normalize(eye+to_lamp);
                let mismatch=(half_ray.xz/max(0.05,half_ray.y)-normal.xz/normal.y)/vec2<f32>(0.19,0.33);
                let slope_error=dot(mismatch,mismatch);
                // Long swells give a tight highlight; short ripples spread part of its energy into a wider sheen.
                let lobe=2.45*exp(-slope_error)+0.35*exp(-0.22*slope_error);
                let cosine=clamp(dot(eye,half_ray),0.,1.);
                let facet_fresnel=dielectric_reflectance(cosine,sqrt(1.-(1.-cosine*cosine)/(1.333*1.333)));
                sum+=lamp.color.rgb*lamp.color.a*power*(0.020+facet_fresnel*lobe);
            } else if surface {
                let l=normalize(vec3<f32>(lamp.position_radius.xy-in.world,z));
                let h=normalize(l+vec3<f32>(0.,0.,1.));
                var nl = l.z;
                var nh = h.z;
                if mapped {
                    nl = clamp(dot(normal, l), 0., 1.);
                    nh = clamp(dot(normal, h), 0., 1.);
                }
                let a2=rough*rough*rough*rough;let denom=nh*nh*(a2-1.)+1.;
                let d=a2/(3.14159*denom*denom);
                let k=(rough+1.)*(rough+1.)/8.;let g=nl/(nl*(1.-k)+k);
                let f0=mix(vec3<f32>(0.04),base,metal);let f=f0+(1.-f0)*pow(1.-h.z,5.);
                if kind>1.5 {power=floor(clamp(power,0.,1.)*4.)/4.;}
                sum+=lamp.color.rgb*lamp.color.a*power*LAMP_EXPOSURE*((1.-f)*(1.-metal)*base*nl/3.14159+d*g*f*0.25);
            } else {
                sum+=lamp.color.rgb*lamp.color.a*power;
            }
        }
    }
    if water {return vec4<f32>(water_color+sum,in.color.a);}
    if surface {return vec4<f32>(sum,color.a);}
    let field=transport_at(in.position.xy);
    let lighting=vec3<f32>(1.-field.a)+LAMP_EXPOSURE*sum;
    let bounce=material(texel.rgb*in.bounce_albedo,false)*field.rgb;
    return vec4<f32>(color.rgb*lighting+bounce,color.a);
}

// LightDepth batches use their own pipelines. Compiling the full sprite
// material here duplicates all surface lighting for each output profile.
fn shade_light(in: Output) -> vec4<f32> {
    let ray=(in.uv*2.-1.)*vec2<f32>(1.,-1.);
    let r=length(ray);
    if r>=1.{discard;}
    let row=i32(-in.disc-1.);
    var power=0.;
    if lights.lamps[row].position_radius.w>0. {
        // The background haze belongs to the lamp. Silhouettes cast onto receiving surfaces.
        power=0.16*exp(-9.*r)*beam_envelope(lights.lamps[row],ray,r);
    } else {
        power=exp(-4.8*r*r)*(1.-smoothstep(0.34,1.,r))*shadow_visibility(ray,r,row,0.105,0.);
    }
    if power<0.00001{discard;}
    let energy=in.color.a*power;
    return vec4<f32>(in.color.rgb*energy,energy);
}
@fragment fn fs_light(in:Output) -> @location(0) vec4<f32> { return shade_light(in); }
// Freeze the already-drawn seabed in the water capture. Foreground sprites remain
// available to reflections above the shoreline and are drawn once in the main pass.
struct WaterMask { @location(0) unused: vec4<f32>, @builtin(frag_depth) depth: f32 };
@fragment fn fs_water_mask() -> WaterMask { return WaterMask(vec4<f32>(0.), 0.); }
@fragment fn fs_main(in: Output) -> @location(0) vec4<f32> { return shade(in); }
// Multiply and screen blending need the colour premultiplied by its alpha.
@fragment fn fs_premultiplied(in: Output) -> @location(0) vec4<f32> {
    let c = shade(in);
    return vec4<f32>(c.rgb * c.a, c.a);
}
// MSDF controls bind their own linear distance texture, never a packed sprite page.
// Keep the derivative and discard path out of the world lighting entry points:
// FXC's release optimizer cannot compile that combination reliably.
fn shade_msdf(in: Output) -> vec4<f32> {
    let texel = textureSample(sprite_texture, sprite_sampler, in.uv);
    let label = msdf_label(in, texel, fwidth(in.uv));
    if (in.disc == -0.375 && distance(in.uv, vec2<f32>(0.5)) > 0.5) || label.a <= 0.001 {
        discard;
    }
    return label;
}
@fragment fn fs_msdf_main(in: Output) -> @location(0) vec4<f32> { return shade_msdf(in); }
@fragment fn fs_msdf_premultiplied(in: Output) -> @location(0) vec4<f32> {
    let c = shade_msdf(in);
    return vec4<f32>(c.rgb * c.a, c.a);
}
@fragment fn fs_game_hud(in: Output) -> @location(0) vec4<f32> {
    let sheet = unpack_sheet(in.packed_sheet);
    var uv = in.uv;
    if sheet.z > 0. && sheet.w > 0. {
        let size = vec2<f32>(textureDimensions(sprite_texture));
        uv = clamp(uv, (sheet.xy + vec2<f32>(0.5)) / size,
            (sheet.xy + sheet.zw - vec2<f32>(0.5)) / size);
    }
    let sample = textureSample(sprite_texture, sprite_sampler, uv);
    let label_width = fwidth(in.uv);
    if in.disc == -0.25 || in.disc == -0.375 {
        if in.disc == -0.375 && distance(in.uv, vec2<f32>(0.5)) > 0.5 { discard; }
        let label = msdf_label(in, sample, label_width);
        if label.a <= 0.001 { discard; }
        return label;
    }
    let color = sample * in.color;
    if color.a <= 0.001 || (in.disc > 0.5 && distance(in.uv, vec2<f32>(0.5)) > 0.5) {
        discard;
    }
    return color;
}
"#;

#[cfg(feature = "post-fx")]
pub(super) const BLOOM_OUTPUT_SHADER: &str = r#"
struct LitPixel { @location(0) scene:vec4<f32>, @location(1) emission:vec4<f32> };
@fragment fn fs_lit(in:Output)->LitPixel { return lit_pixel(in); }
fn lit_pixel(in:Output)->LitPixel {
    let c=shade(in);
    let radiance=c.rgb*emitter_intensity(in);
    // Foreground coverage attenuates the visible emitter in the same draw order.
    return LitPixel(c,vec4<f32>(radiance,c.a));
}
@fragment fn fs_light_lit(in:Output)->LitPixel {
    let c=shade_light(in);
    let r=length(in.uv*2.-1.);
    return LitPixel(c,vec4<f32>(c.rgb*(1.-smoothstep(0.,0.055,r)),c.a));
}
// Multiply darkens the glow behind it as much as the scene, and adds none of its own.
@fragment fn fs_lit_multiply(in:Output)->LitPixel {
    let c=lit_pixel(in).scene;
    let tint=vec4<f32>(c.rgb*c.a,c.a);
    return LitPixel(tint,tint);
}
@fragment fn fs_lit_screen(in:Output)->LitPixel {
    let lit=lit_pixel(in);
    return LitPixel(vec4<f32>(lit.scene.rgb*lit.scene.a,lit.scene.a),vec4<f32>(lit.emission.rgb*lit.emission.a,lit.emission.a));
}
fn msdf_lit_pixel(in:Output)->LitPixel {
    let c=shade_msdf(in);
    return LitPixel(c,vec4<f32>(c.rgb*emitter_intensity(in),c.a));
}
@fragment fn fs_msdf_lit(in:Output)->LitPixel { return msdf_lit_pixel(in); }
@fragment fn fs_msdf_lit_multiply(in:Output)->LitPixel {
    let c=shade_msdf(in);
    let tint=vec4<f32>(c.rgb*c.a,c.a);
    return LitPixel(tint,tint);
}
@fragment fn fs_msdf_lit_screen(in:Output)->LitPixel {
    let lit=msdf_lit_pixel(in);
    return LitPixel(vec4<f32>(lit.scene.rgb*lit.scene.a,lit.scene.a),vec4<f32>(lit.emission.rgb*lit.emission.a,lit.emission.a));
}
"#;

// A PNG can be used as both sprite colour and an uncorrected parameter map.
// The texture descriptor, its parameter view and the shader must agree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SpriteViews {
    SrgbAndLinear,
    SrgbOnly,
}

impl SpriteViews {
    fn parameter_shader(self) -> &'static str {
        match self {
            Self::SrgbAndLinear => {
                r#"
fn height_tap(map: texture_2d<f32>, p: vec2<f32>, size: vec2<f32>) -> f32 {
    return sample_map(map, fract((p + 0.5) / size), false).r;
}
fn sample_height(map: texture_2d<f32>, uv: vec2<f32>, linear_filter: bool, repeat: bool) -> f32 {
    if !repeat { return sample_map(map, uv, linear_filter).r; }
    let size = vec2<f32>(textureDimensions(map));
    let p = uv * size;
    if !linear_filter { return height_tap(map, floor(p), size); }
    let base = floor(p - 0.5);
    let f = fract(p - 0.5);
    let a = mix(height_tap(map, base, size), height_tap(map, base + vec2<f32>(1.,0.), size), f.x);
    let b = mix(height_tap(map, base + vec2<f32>(0.,1.), size), height_tap(map, base + vec2<f32>(1.,1.), size), f.x);
    return mix(a,b,f.y);
}
fn sample_map(map: texture_2d<f32>, uv: vec2<f32>, linear_filter: bool) -> vec3<f32> {
    return textureSampleLevel(map, sprite_sampler, uv, 0.0).rgb;
}
"#
            }
            Self::SrgbOnly => {
                r#"
// Recover the original UNORM bytes before filtering. Encoding the filtered
// colour instead would change the roughness, metalness and emission at edges.
fn parameter_texel(map: texture_2d<f32>, p: vec2<i32>, size: vec2<i32>) -> vec3<f32> {
    let pos = clamp(p, vec2<i32>(0), size - vec2<i32>(1));
    let rgb = textureLoad(map, pos, 0).rgb;
    let encoded = select(1.055 * pow(rgb, vec3<f32>(1.0 / 2.4)) - 0.055,
                         12.92 * rgb, rgb <= vec3<f32>(0.0031308));
    return round(encoded * 255.0) / 255.0;
}
fn height_tap(map: texture_2d<f32>, p: vec2<f32>, size: vec2<f32>) -> f32 {
    return sample_map(map, fract((p + 0.5) / size), false).r;
}
fn sample_height(map: texture_2d<f32>, uv: vec2<f32>, linear_filter: bool, repeat: bool) -> f32 {
    if !repeat { return sample_map(map, uv, linear_filter).r; }
    let size = vec2<f32>(textureDimensions(map));
    let p = uv * size;
    if !linear_filter { return height_tap(map, floor(p), size); }
    let base = floor(p - 0.5);
    let f = fract(p - 0.5);
    let a = mix(height_tap(map, base, size), height_tap(map, base + vec2<f32>(1.,0.), size), f.x);
    let b = mix(height_tap(map, base + vec2<f32>(0.,1.), size), height_tap(map, base + vec2<f32>(1.,1.), size), f.x);
    return mix(a,b,f.y);
}
fn sample_map(map: texture_2d<f32>, uv: vec2<f32>, linear_filter: bool) -> vec3<f32> {
    let size = vec2<i32>(textureDimensions(map));
    let p = uv * vec2<f32>(size);
    if !linear_filter {
        return parameter_texel(map, vec2<i32>(floor(p)), size);
    }
    let corner = vec2<i32>(floor(p - 0.5));
    let w = fract(p - 0.5);
    let top = mix(parameter_texel(map, corner, size),
                  parameter_texel(map, corner + vec2<i32>(1, 0), size), w.x);
    let bottom = mix(parameter_texel(map, corner + vec2<i32>(0, 1), size),
                     parameter_texel(map, corner + vec2<i32>(1, 1), size), w.x);
    return mix(top, bottom, w.y);
}
"#
            }
        }
    }
}

pub(super) const DEFAULT_MATERIAL: &str =
    "fn user_material(rgb: vec3<f32>, uv: vec2<f32>) -> vec3<f32> { return rgb; }\n";

pub(super) fn primitive_source(material: &str, views: SpriteViews) -> String {
    primitive_source_with_inputs(material, views, false)
}

pub(super) fn primitive_source_with_inputs(
    material: &str,
    views: SpriteViews,
    extended: bool,
) -> String {
    primitive_source_with_water(material, views, extended, WATER_SHADER)
}

pub(super) fn primitive_source_with_water(
    material: &str,
    views: SpriteViews,
    extended: bool,
    water: &str,
) -> String {
    let wrapper = if extended {
        r#"fn apply_user_material(rgba: vec4<f32>, uv: vec2<f32>, time: f32, parameters: vec4<f32>, has_extra: bool) -> vec4<f32> {
            var extra = vec4<f32>(1.0);
            if has_extra { extra = textureSampleLevel(material_extra, sprite_sampler, uv, 0.0); }
            return clamp(user_material_v2(rgba, uv, time, parameters, extra), vec4<f32>(0.), vec4<f32>(1.));
        }"#
    } else {
        r#"fn apply_user_material(rgba: vec4<f32>, uv: vec2<f32>, time: f32, parameters: vec4<f32>, has_extra: bool) -> vec4<f32> {
            return vec4<f32>(user_material(rgba.rgb, uv), rgba.a);
        }"#
    };
    #[cfg(feature = "post-fx")]
    let bloom = BLOOM_OUTPUT_SHADER;
    #[cfg(not(feature = "post-fx"))]
    let bloom = "";
    format!(
        "{material}\n{water}\n{PRIMITIVE_SHADER}{wrapper}{}\n{}{bloom}",
        views.parameter_shader(),
        include_str!("distance_shadow.wgsl")
    )
}
