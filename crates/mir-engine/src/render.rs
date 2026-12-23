//! The same renderer is used by the browser viewport and winit player.
mod draw_bundle;
mod draw_list;
mod control_texture;
mod solid_frame;
#[cfg(feature = "render-allocation-audit")]
pub mod allocation_probe;

macro_rules! wgpu_call {
    ($renderer:expr, $op:ident, $call:expr) => {{
        #[cfg(feature = "render-allocation-audit")]
        { $renderer.allocation_probe.measure(allocation_probe::Operation::$op, || $call) }
        #[cfg(not(feature = "render-allocation-audit"))]
        { $call }
    }};
}
mod filters;
#[cfg(not(target_arch = "wasm32"))]
pub mod fluid;
pub mod quality;
mod reflection;
#[cfg(not(target_arch = "wasm32"))]
mod tile_stream;
#[cfg(not(target_arch = "wasm32"))]
mod timing;
#[cfg(not(target_arch = "wasm32"))]
pub use tile_stream::TileStreamMetrics;
mod transport;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod advanced_probe;
pub use crate::camera::View;
use crate::{Scene, effects::SHADOW_SAMPLES};
use glam::{Mat4, Vec3};
use std::collections::BTreeMap;
use uuid::Uuid;
use wgpu::util::DeviceExt;
use draw_list::{DrawList, DrawStyle, TextureSource};
pub use draw_list::FrameStats;

#[derive(Clone, Copy)]
enum RenderMode<'a> {
    Game { quad_slot: Option<usize>, retain_matching_pixels: bool },
    Editor { hidden: &'a [Uuid] },
}

/// Largest single write of quads, the size the vendored wgpu still serves from its
/// reserved upload pool.
const UPLOAD_CHUNK: usize = 1024 * 1024;
/// Quad chunks [`Renderer::prepare_deployment`] reserves; see there.
#[cfg(all(feature = "zero-alloc", not(target_arch = "wasm32")))]
const MAX_QUAD_CHUNKS: usize = 4;

/// One quad of the scene, drawn as one instance of two triangles. The vertex shader
/// picks each corner's position and coordinates by its vertex index, in the corner order
/// `[0, 1, 2, 0, 2, 3]`.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Quad {
    // World positions of the four corners.
    corners: [[f32; 3]; 4],
    color: [f32; 4],
    // Texture coordinates as `[u, v]` where the canvas has u = 0 and v = 0, then
    // `[u, v]` where it has u = 1 and v = 1. Every step that maps coordinates (mirror,
    // trim, region, atlas page) is affine on each axis, so these four values give every
    // corner exactly the coordinates it would get on its own. Corners 0 and 3 sit at
    // u = 0, corners 2 and 3 at v = 0.
    uv: [f32; 4],
    disc: f32,
    emission: f32,
    receives_light: f32,
    bounce_albedo: [f32; 3],
    surface: [f32; 4],
    protected_uv: [f32; 4],
    // Sheet origin and size in texels. Width and height carry repeat and linear
    // flags in their top bits. With linear filtering uv is relative to this slot in texels.
    sheet: [u16; 4],
    // Coordinates on the original PNG for packed or linearly filtered quads, so that
    // protection and user materials see the same values as with the PNG on its own.
    // Laid out like uv; negative when uv already is on the original PNG.
    image_uv: [f32; 4],
    // Coordinates on the sprite canvas before its region was applied, for effects that
    // cover the logical sprite. Laid out like uv; negative when no region or page changed uv.
    local: [f32; 4],
}

impl Quad {
    /// Applies a per-axis map to the texture coordinates of every corner.
    fn map_uv(&mut self, map: impl Fn(f32, f32) -> [f32; 2]) {
        let [u0, v0, u1, v1] = self.uv;
        let ([u0, v0], [u1, v1]) = (map(u0, v0), map(u1, v1));
        self.uv = [u0, v0, u1, v1];
    }
}

const SHADER: &str = concat!(
    include_str!("water.wgsl"),
    r#"
struct Camera { view_proj: mat4x4<f32> };
@group(0) @binding(0) var<uniform> camera: Camera;
struct Lamp { position_radius:vec4<f32>, cone:vec4<f32>, color:vec4<f32> };
struct LightData { lamps:array<Lamp,4>, mode:vec4<f32> };
@group(3) @binding(0) var transport_map:texture_2d<f32>;
@group(3) @binding(1) var transport_sampler:sampler;
@group(2) @binding(0) var depth_map:texture_2d<f32>;
@group(2) @binding(1) var<uniform> lights:LightData;
@group(1) @binding(0) var sprite_texture: texture_2d<f32>;
@group(1) @binding(1) var sprite_sampler: sampler;
@group(1) @binding(2) var material_parameters: texture_2d<f32>;
struct Output { @builtin(position) position: vec4<f32>, @location(0) color: vec4<f32>, @location(1) uv: vec2<f32>, @location(2) disc: f32, @location(3) emission: f32, @location(4) world:vec2<f32>, @location(5) @interpolate(flat) receives_light:f32, @location(6) bounce_albedo:vec3<f32>, @location(7) surface:vec4<f32>, @location(8) @interpolate(flat) protected_uv:vec4<f32>, @location(9) @interpolate(flat) sheet:vec4<f32>, @location(10) image_uv:vec2<f32>, @location(11) local:vec2<f32> };
// A quad's corner coordinates: `rect` holds [u, v] at 0 and [u, v] at 1.
fn corner_uv(rect: vec4<f32>, high: vec2<bool>) -> vec2<f32> {
    return vec2<f32>(select(rect.x, rect.z, high.x), select(rect.y, rect.w, high.y));
}
@vertex fn vs_main(@builtin(vertex_index) index: u32, @location(0) c0: vec4<f32>, @location(1) c1: vec4<f32>, @location(2) c2: vec4<f32>, @location(3) color: vec4<f32>, @location(4) uv_rect: vec4<f32>, @location(5) disc: f32, @location(6) emission:f32, @location(7) receives_light:f32, @location(8) bounce_albedo:vec3<f32>,@location(9) surface:vec4<f32>, @location(10) protected_uv:vec4<f32>, @location(11) sheet:vec4<u32>, @location(12) image_rect:vec4<f32>, @location(13) local_rect:vec4<f32>) -> Output {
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
    out.emission = emission;
    out.world = position.xy;
    out.receives_light = receives_light;
    out.surface=surface;
    out.bounce_albedo = bounce_albedo;
    out.protected_uv = protected_uv;
    // Negative width marks repeat, negative height marks slot-relative linear filtering.
    let extent = vec2<f32>(sheet.zw & vec2<u32>(0x7fffu));
    out.sheet = vec4<f32>(vec2<f32>(sheet.xy), select(extent, -extent, sheet.zw >= vec2<u32>(0x8000u)));
    out.image_uv = corner_uv(image_rect, high);
    out.local = corner_uv(local_rect, high);
    return out;
}
fn shadow_depth(index:i32,row:i32,receiver:f32)->f32 {
    let n=i32(textureDimensions(depth_map).x);
    let hit=textureLoad(depth_map,vec2<i32>(((index%n)+n)%n,row),0);
    return select(hit.x,hit.y,receiver>1. && hit.z==receiver);
}
fn shadow_visibility(ray:vec2<f32>, r:f32, row:i32, source_radius:f32,receiver:f32)->f32 {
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
    if lamp.position_radius.w<0. {return exp(-4.8*r*r)*(1.-smoothstep(0.34,1.,r))*shadow_visibility(ray,max(0.,r-bias/lamp.position_radius.z),row,0.105,receiver);}
    let power=beam_envelope(lamp,ray,r);
    if lamp.cone.z<0. {
        let n=i32(textureDimensions(depth_map).x);
        let u=clamp((dot(ray,vec2<f32>(-lamp.cone.y,lamp.cone.x))/(-lamp.cone.z)*0.5+0.5)*f32(n)-0.5,0.,f32(n-1));
        let d=dot(ray,lamp.cone.xy)-bias/lamp.position_radius.z;
        let a=clamp((shadow_depth(i32(floor(u)),row,receiver)-d)/0.012+0.5,0.,1.);
        let b=clamp((shadow_depth(i32(ceil(u)),row,receiver)-d)/0.012+0.5,0.,1.);
        return power*mix(a,b,fract(u));}
    if power<=0. {return 0.;}
    return power*shadow_visibility(ray,max(0.,r-bias/lamp.position_radius.z),row,0.043,receiver);
}
fn incident_light(world:vec2<f32>,bias:f32,receiver:f32)->vec3<f32> {
    var irradiance=vec3<f32>(0.);
    for(var i=0;i<4;i++){
        let lamp=lights.lamps[i];
        if lamp.position_radius.w>0. {
            irradiance+=lamp.color.rgb*lamp.color.a*spotlight(world,i,bias,receiver);
        }
    }
    return irradiance;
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
fn shade(in: Output) -> vec4<f32> {
    let du=dpdx(in.uv); let dv=dpdy(in.uv);
    let ddx_world=dpdx(in.world); let ddy_world=dpdy(in.world);
    // Geometry effects and standalone parameter maps cover the logical sprite.
    // Sample the sheet at pixel centres only at the borders. Insetting the quad
    // itself would stretch the two outer texels and distort nearest sampling.
    var local_uv = in.uv;
    var sample_uv = in.uv;
    let repeat = in.sheet.z < 0.;
    if in.sheet.z != 0. {
        let size = vec2<f32>(textureDimensions(sprite_texture));
        let rect = vec4<f32>(in.sheet.xy, abs(in.sheet.zw));
        if in.sheet.w < 0. {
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
    let texel=textureSample(sprite_texture, sprite_sampler, sample_uv);
    let sampled=texel*in.color;
    if in.receives_light < 0. || (all(image_uv >= in.protected_uv.xy) && all(image_uv < in.protected_uv.zw)) { return sampled; }
    let color=vec4<f32>(material(user_material(sampled.rgb, image_uv),in.emission>0.),sampled.a);
    if in.disc < -0.5 {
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
    if in.disc >= 4.0 {
        let slopes = water_slopes(in.uv, in.disc-4.);
        let normal = normalize(vec3<f32>(-slopes.x,1.,-slopes.y));
        let dimensions=vec2<f32>(textureDimensions(sprite_texture));
        let eye=water_eye(in.position.y/dimensions.y);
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
        let shore=in.world-world_v*in.uv.y;
        let depth=length(world_v)*in.uv.y;
        var glints=vec3<f32>(0.);
        for(var i=0;i<4;i++){
            let lamp=lights.lamps[i];
            if lamp.position_radius.w<=0. {continue;}
            let lit=spotlight(in.world,i,0.015,0.);
            if lit<=0. {continue;}
            let to_lamp=normalize(vec3<f32>(lamp.position_radius.x-in.world.x,
                max(0.02,lamp.position_radius.y-shore.y),-0.25-2.6*depth));
            let half_ray=normalize(eye+to_lamp);
            let mismatch=(half_ray.xz/max(0.05,half_ray.y)-normal.xz/normal.y)/vec2<f32>(0.19,0.33);
            let slope_error=dot(mismatch,mismatch);
            // Long swells give a tight highlight; short ripples spread part of its energy into a wider sheen.
            let lobe=2.45*exp(-slope_error)+0.35*exp(-0.22*slope_error);
            let cosine=clamp(dot(eye,half_ray),0.,1.);
            let facet_fresnel=dielectric_reflectance(cosine,sqrt(1.-(1.-cosine*cosine)/(1.333*1.333)));
            glints+=lamp.color.rgb*lamp.color.a*lit*(0.020+facet_fresnel*lobe);
        }
        return vec4<f32>(mix(body,reflected,fresnel)+glints,in.color.a);
    }
    if in.disc > 1.5 {
        let r=length((local_uv-vec2<f32>(0.5))*2.);
        let core=exp(-8.*r*r);
        let glow=exp(-3.*r*r)*(1.-smoothstep(0.75,1.,r));
        if glow<0.002 {discard;}
        return vec4<f32>(mix(color.rgb, vec3<f32>(1.),core*0.75),color.a*glow);
    }
    if (in.disc > 0.5 && distance(local_uv, vec2<f32>(0.5)) > 0.5) || color.a <= 0.001 { discard; }
    // Orthographic 2D microfacet response. Point emitters sit one world unit in front of the flat surface.
    if in.surface.x>0. && in.receives_light>0. {
        let kind = in.surface.x - 4.0 * floor(in.surface.x * 0.25);
        var parameters = vec3<f32>(1.0);
        if in.surface.x >= 4.0 {
            parameters = sample_parameters(copy_uv, in.surface.x >= 8.0);
        }
        let base=color.rgb; let metal=in.surface.z * parameters.g;
        let rough=max(0.12,in.surface.y * parameters.r);
        let emission = in.surface.w * parameters.b;
        if kind>2.5 {return vec4<f32>(base*(1.+emission),color.a);}
        let field=transport_at(in.position.xy);
        var sum=base*(1.-field.a+emission)+material(texel.rgb*in.bounce_albedo,false)*field.rgb;
        for(var i=0;i<4;i++){
            let lamp=lights.lamps[i]; if lamp.position_radius.w==0. {continue;}
            let l=normalize(vec3<f32>(lamp.position_radius.xy-in.world,1.));
            let h=normalize(l+vec3<f32>(0.,0.,1.));
            let a2=rough*rough*rough*rough;let denom=h.z*h.z*(a2-1.)+1.;
            let d=a2/(3.14159*denom*denom);
            let k=(rough+1.)*(rough+1.)/8.;let g=l.z/(l.z*(1.-k)+k);
            let f0=mix(vec3<f32>(0.04),base,metal);let f=f0+(1.-f0)*pow(1.-h.z,5.);
            var power=spotlight(in.world,i,0.14,in.receives_light);
            if kind>1.5 {power=floor(clamp(power,0.,1.)*4.)/4.;}
            sum+=lamp.color.rgb*lamp.color.a*power*LAMP_EXPOSURE*((1.-f)*(1.-metal)*base*l.z/3.14159+d*g*f*0.25);
        }
        return vec4<f32>(sum,color.a);
    }
    if in.receives_light>0. {
        let field=transport_at(in.position.xy);
        var lighting=vec3<f32>(1.-field.a);
        if lights.mode.y>0. {lighting+=LAMP_EXPOSURE*incident_light(in.world,0.14,in.receives_light);}
        let bounce=material(texel.rgb*in.bounce_albedo,false)*field.rgb;
        return vec4<f32>(color.rgb*lighting+bounce,color.a);
    }
    return color;
}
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
@fragment fn fs_game_hud(in: Output) -> @location(0) vec4<f32> {
    let color = textureSample(sprite_texture, sprite_sampler, in.uv) * in.color;
    if color.a <= 0.001 || (in.disc > 0.5 && distance(in.uv, vec2<f32>(0.5)) > 0.5) {
        discard;
    }
    return color;
}
"#
);

#[cfg(feature = "post-fx")]
const BLOOM_OUTPUT_SHADER: &str = r#"
struct LitPixel { @location(0) scene:vec4<f32>, @location(1) emission:vec4<f32> };
@fragment fn fs_lit(in:Output)->LitPixel { return lit_pixel(in); }
fn lit_pixel(in:Output)->LitPixel {
    let c=shade(in);
    var radiance=c.rgb*in.emission;
    if in.disc < -0.5 {
        let r=length(in.uv*2.-1.);
        radiance=c.rgb*(1.-smoothstep(0.,0.055,r));
    }
    // Foreground coverage attenuates the visible emitter in the same draw order.
    return LitPixel(c,vec4<f32>(radiance,c.a));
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
"#;

// A PNG can be used as both sprite colour and an uncorrected parameter map.
// The texture descriptor, its parameter view and the shader must agree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SpriteViews {
    SrgbAndLinear,
    SrgbOnly,
}

impl SpriteViews {
    fn for_adapter(flags: wgpu::DownlevelFlags) -> Self {
        if flags.contains(wgpu::DownlevelFlags::VIEW_FORMATS) {
            Self::SrgbAndLinear
        } else {
            Self::SrgbOnly
        }
    }

    fn formats(self) -> &'static [wgpu::TextureFormat] {
        match self {
            Self::SrgbAndLinear => &[wgpu::TextureFormat::Rgba8Unorm],
            Self::SrgbOnly => &[],
        }
    }

    fn parameter_shader(self) -> &'static str {
        match self {
            Self::SrgbAndLinear => r#"
fn sample_parameters(uv: vec2<f32>, linear_filter: bool) -> vec3<f32> {
    return textureSampleLevel(material_parameters, sprite_sampler, uv, 0.0).rgb;
}
"#,
            Self::SrgbOnly => r#"
// Recover the original UNORM bytes before filtering. Encoding the filtered
// colour instead would change the roughness, metalness and emission at edges.
fn parameter_texel(p: vec2<i32>, size: vec2<i32>) -> vec3<f32> {
    let pos = clamp(p, vec2<i32>(0), size - vec2<i32>(1));
    let rgb = textureLoad(material_parameters, pos, 0).rgb;
    let encoded = select(1.055 * pow(rgb, vec3<f32>(1.0 / 2.4)) - 0.055,
                         12.92 * rgb, rgb <= vec3<f32>(0.0031308));
    return round(encoded * 255.0) / 255.0;
}
fn sample_parameters(uv: vec2<f32>, linear_filter: bool) -> vec3<f32> {
    let size = vec2<i32>(textureDimensions(material_parameters));
    let p = uv * vec2<f32>(size);
    if !linear_filter {
        return parameter_texel(vec2<i32>(floor(p)), size);
    }
    let corner = vec2<i32>(floor(p - 0.5));
    let w = fract(p - 0.5);
    let top = mix(parameter_texel(corner, size),
                  parameter_texel(corner + vec2<i32>(1, 0), size), w.x);
    let bottom = mix(parameter_texel(corner + vec2<i32>(0, 1), size),
                     parameter_texel(corner + vec2<i32>(1, 1), size), w.x);
    return mix(top, bottom, w.y);
}
"#,
        }
    }
}

struct GpuTexture {
    view: wgpu::TextureView,
    parameter_view: wgpu::TextureView,
    bind_group: wgpu::BindGroup,
    smooth_bind_group: Option<wgpu::BindGroup>,
    dimensions: [u32; 2],
    pixels: u64,
}

struct MaterialSlot {
    program: crate::material::MaterialProgram,
    pipeline: Result<MaterialPipelines, String>,
    used: bool,
    resident: bool,
}

/// The sprite pipelines of one shader, indexed by [`crate::BlendMode`]. Alpha is always
/// built; another mode is built when a loaded game uses it, or at its first draw.
struct MaterialPipelines {
    shader: wgpu::ShaderModule,
    color: [Option<wgpu::RenderPipeline>; 4],
    #[cfg(feature = "post-fx")]
    bloom: [Option<wgpu::RenderPipeline>; 4],
}

const BLEND_MODES: [crate::BlendMode; 4] = [
    crate::BlendMode::Alpha,
    crate::BlendMode::Additive,
    crate::BlendMode::Multiply,
    crate::BlendMode::Screen,
];

/// Bit of a blend mode in a set of modes.
fn blend_bit(mode: crate::BlendMode) -> u8 {
    1 << mode as u8
}

impl MaterialPipelines {
    fn new(
        device: &wgpu::Device,
        layout: &wgpu::PipelineLayout,
        shader: wgpu::ShaderModule,
        format: wgpu::TextureFormat,
        modes: u8,
    ) -> Self {
        let mut pipelines = Self {
            shader,
            color: Default::default(),
            #[cfg(feature = "post-fx")]
            bloom: Default::default(),
        };
        pipelines.ensure(device, layout, format, modes | blend_bit(crate::BlendMode::Alpha));
        pipelines
    }

    /// Builds the pipelines of the modes in `modes` that are not built yet.
    fn ensure(
        &mut self,
        device: &wgpu::Device,
        layout: &wgpu::PipelineLayout,
        format: wgpu::TextureFormat,
        modes: u8,
    ) {
        use crate::BlendMode::*;
        for (index, mode) in BLEND_MODES.into_iter().enumerate() {
            if modes & blend_bit(mode) == 0 || self.color[index].is_some() {
                continue;
            }
            let fragment = match mode {
                Alpha | Additive => "fs_main",
                Multiply | Screen => "fs_premultiplied",
            };
            self.color[index] = Some(primitive_pipeline(
                device, layout, &self.shader, format, fragment, false, mode, false,
            ));
            #[cfg(feature = "post-fx")]
            {
                let fragment = match mode {
                    Alpha | Additive => "fs_lit",
                    Multiply => "fs_lit_multiply",
                    Screen => "fs_lit_screen",
                };
                self.bloom[index] = Some(primitive_pipeline(
                    device, layout, &self.shader, format, fragment, false, mode, true,
                ));
            }
        }
    }
}

const DEFAULT_MATERIAL: &str =
    "fn user_material(rgb: vec3<f32>, uv: vec2<f32>) -> vec3<f32> { return rgb; }\n";

fn primitive_source(material: &str, views: SpriteViews) -> String {
    #[cfg(feature = "post-fx")]
    let bloom = BLOOM_OUTPUT_SHADER;
    #[cfg(not(feature = "post-fx"))]
    let bloom = "";
    format!("{material}{SHADER}{}{bloom}", views.parameter_shader())
}

#[cfg(all(test, not(target_arch = "wasm32")))]
fn material_shader(source: &str) -> Result<String, String> {
    let material = crate::material::MaterialProgram::V1 {
        source: source.to_owned(),
    };
    Ok(primitive_source(&material.wgsl()?, SpriteViews::SrgbAndLinear))
}

struct FrameImage {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
}
impl FrameImage {
    fn copy_to(&self, encoder: &mut wgpu::CommandEncoder, output: &wgpu::Texture) {
        encoder.copy_texture_to_texture(self.texture.as_image_copy(), output.as_image_copy(), self.texture.size());
    }
}

/// wgpu renderer that draws scenes to a window surface or an offscreen texture.
pub struct Renderer {
    /// Allocation counts inside wgpu calls made by this renderer.
    #[cfg(feature = "render-allocation-audit")]
    pub allocation_probe: allocation_probe::Probe,
    frame_image: Option<FrameImage>,
    surface_image_valid: bool,
    solid_rasterizer_verified: bool,
    presented_solid_frame: Option<solid_frame::SolidFrame>,
    retained_solid_frames: u64,
    metal4_uncertain_coverage_frames: u64,
    repeated_frames: u64,
    game_submissions: Option<[Option<wgpu::SubmissionIndex>; 2]>,
    surface: Option<wgpu::Surface<'static>>,
    offscreen: Option<wgpu::Texture>,
    offscreen_view: Option<wgpu::TextureView>,
    readback: std::sync::Mutex<Option<wgpu::Buffer>>,
    #[cfg(not(target_arch = "wasm32"))]
    viewport_timer: Option<timing::ViewportTimer>,
    #[cfg(feature = "post-fx")]
    filters: Option<filters::Filters>,
    transport: Option<filters::Target>,
    transport_sampler: wgpu::Sampler,
    device: wgpu::Device,
    device_lost: std::sync::Arc<std::sync::atomic::AtomicBool>,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    sprites: MaterialPipelines,
    /// Blend modes the loaded game draws, built ahead for every sprite shader.
    blend_modes: u8,
    game_hud_pipeline: wgpu::RenderPipeline,
    hud_depth_reset: Option<wgpu::RenderPipeline>,
    primitive_layout: wgpu::PipelineLayout,
    material_pipelines: Vec<MaterialSlot>,
    material_programs_enabled: bool,
    direct_light: wgpu::RenderPipeline,
    #[cfg(feature = "post-fx")]
    emissive_light: wgpu::RenderPipeline,
    water_capture_mask: wgpu::RenderPipeline,
    post: wgpu::RenderPipeline,
    grain: wgpu::RenderPipeline,
    reflection: Option<reflection::Reflection>,
    lamp_data: wgpu::Buffer,
    last_lamps: Option<[[f32; 4]; 13]>,
    last_camera: Option<[f32; 16]>,
    last_shadow: Vec<[f32; 4]>,
    last_transport: Vec<u8>,
    lamp_group: wgpu::BindGroup,
    camera: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    texture_layout: wgpu::BindGroupLayout,
    sprite_views: SpriteViews,
    material_maps: BTreeMap<(Option<Uuid>, Uuid, bool), wgpu::BindGroup>,
    sampler: wgpu::Sampler,
    white: GpuTexture,
    light_depth: wgpu::Texture,
    textures: BTreeMap<Uuid, GpuTexture>,
    // Atlas pages of the loaded package, and where each packed texture sits on them.
    pages: Vec<GpuTexture>,
    placements: BTreeMap<Uuid, draw_list::Placed>,
    #[cfg(not(target_arch = "wasm32"))]
    tile_stream: Option<tile_stream::TileStream>,
    silhouettes: crate::effects::Silhouettes,
    controls: BTreeMap<Uuid, control_texture::ControlTextures>,
    ui_fonts: Option<crate::ui_raster::GameFonts>,
    draw: DrawList,
    frame_stats: FrameStats,
    world_draws: [draw_bundle::DrawBundle; 2],
    bundle_compilation: draw_bundle::Compilation,
    hud_draws: draw_bundle::DrawBundle,
    uploaded_quads: Vec<Quad>,
    quads: wgpu::Buffer,
    alternate_quads: Option<wgpu::Buffer>,
    depth: wgpu::TextureView,
    transforms: crate::scene::WorldTransforms,
    occluders: crate::effects::OccluderScratch,
    light_maps: Vec<crate::effects::ShadowMap>,
    transport_scratch: transport::TransportScratch,
    #[cfg(test)]
    transport_rows: usize,
    /// PNG path that the next fully rendered frame is saved to; cleared once used.
    pub capture_path: Option<std::path::PathBuf>,
    /// Name of the GPU adapter in use.
    pub adapter_name: String,
    /// Graphics backend of the GPU adapter in use.
    pub adapter_backend: wgpu::Backend,
    /// Frames finished since creation or the last [`Renderer::reset_frame_sequence`].
    pub presented_frames: u64,
}

fn primitive_pipeline(
    device: &wgpu::Device,
    pipeline_layout: &wgpu::PipelineLayout,
    shader: &wgpu::ShaderModule,
    format: wgpu::TextureFormat,
    fragment: &str,
    direct: bool,
    mode: crate::BlendMode,
    with_emission: bool,
) -> wgpu::RenderPipeline {
    use wgpu::{BlendComponent, BlendFactor as F};
    let color = |src_factor, dst_factor| wgpu::BlendState {
        color: BlendComponent { src_factor, dst_factor, operation: wgpu::BlendOperation::Add },
        alpha: BlendComponent::OVER,
    };
    // Light discs, additive sprites (straight alpha) and multiply and screen sprites
    // (premultiplied by their fragment entry points). The emission target blends the same
    // way, since WebGL2 cannot blend its targets independently. Every sprite mode writes
    // depth like alpha sprites do, so depth-tested draws behind it stay hidden.
    let blend = match (direct, mode) {
        (true, _) => color(F::One, F::One),
        (false, crate::BlendMode::Alpha) => wgpu::BlendState::ALPHA_BLENDING,
        (false, crate::BlendMode::Additive) => color(F::SrcAlpha, F::One),
        (false, crate::BlendMode::Multiply) => color(F::Dst, F::OneMinusSrcAlpha),
        (false, crate::BlendMode::Screen) => color(F::One, F::OneMinusSrc),
    };
    let attachment = Some(wgpu::ColorTargetState {
        format,
        blend: Some(blend),
        write_mask: if fragment == "fs_water_mask" {
            wgpu::ColorWrites::empty()
        } else {
            wgpu::ColorWrites::ALL
        },
    });
    let attachments = [attachment.clone(), attachment];
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("MIR primitives"),
            layout: Some(pipeline_layout),
            vertex: wgpu::VertexState {
                module: shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                // One instance per quad; the 12 corner floats arrive as three vec4.
                buffers: &[wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<Quad>() as u64,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &wgpu::vertex_attr_array![0=>Float32x4,1=>Float32x4,2=>Float32x4,3=>Float32x4,4=>Float32x4,5=>Float32,6=>Float32,7=>Float32,8=>Float32x3,9=>Float32x4,10=>Float32x4,11=>Uint16x4,12=>Float32x4,13=>Float32x4],
                }],
            },
            primitive: wgpu::PrimitiveState {
                cull_mode: None,
                ..Default::default()
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: wgpu::TextureFormat::Depth32Float,
                depth_write_enabled: !direct,
                depth_compare: wgpu::CompareFunction::LessEqual,
                stencil: Default::default(),
                bias: Default::default(),
            }),
            multisample: Default::default(),
            fragment: Some(wgpu::FragmentState {
                module: shader,
                entry_point: Some(fragment),
                compilation_options: Default::default(),
                targets: &attachments[..if with_emission {2} else {1}],
            }),
            multiview: None,
            cache: None,
        })
}

fn surface_configuration(
    caps: &wgpu::SurfaceCapabilities,
    width: u32,
    height: u32,
    max_dimension: u32,
) -> Result<wgpu::SurfaceConfiguration, String> {
    let format = caps
        .formats
        .iter()
        .copied()
        .find(|f| f.is_srgb())
        .or_else(|| caps.formats.first().copied())
        .ok_or("The rendering surface has no compatible texture formats")?;
    let alpha_mode = caps
        .alpha_modes
        .first()
        .copied()
        .ok_or("The rendering surface has no compatible alpha modes")?;
    Ok(wgpu::SurfaceConfiguration {
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
            | (caps.usages & (wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST)),
        format,
        width: width.clamp(1, max_dimension),
        height: height.clamp(1, max_dimension),
        present_mode: wgpu::PresentMode::Fifo,
        alpha_mode,
        view_formats: vec![],
        desired_maximum_frame_latency: 2,
    })
}

impl Renderer {
    /// Creates a renderer that presents to `surface`, sized `width` by `height` pixels.
    pub async fn new(
        instance: &wgpu::Instance,
        surface: wgpu::Surface<'static>,
        width: u32,
        height: u32,
    ) -> Result<Self, String> {
        Self::initialize(instance, Some(surface), width, height, false, None).await
    }
    /// Create a window renderer on a previously selected presentation-capable adapter.
    pub async fn new_on_adapter(
        adapter: wgpu::Adapter,
        surface: wgpu::Surface<'static>,
        width: u32,
        height: u32,
    ) -> Result<Self, String> {
        Self::initialize_adapter(adapter, Some(surface), width, height, false).await
    }
    /// Creates a renderer that draws into an offscreen texture of `width` by `height` pixels.
    /// Respects `WGPU_BACKEND` just like the profiled offscreen renderer.
    pub async fn offscreen(width: u32, height: u32) -> Result<Self, String> {
        let descriptor = wgpu::InstanceDescriptor {
            backends: wgpu::Backends::all().with_env(),
            ..Default::default()
        };
        Self::initialize(&wgpu::Instance::new(&descriptor), None, width, height, false, None).await
    }
    /// Requests optional GPU timestamps for the main scene pass only.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn offscreen_profiled(width: u32, height: u32) -> Result<Self, String> {
        Self::offscreen_profiled_with_backends(width, height, wgpu::Backends::all().with_env()).await
    }

    /// Requests optional GPU timestamps with the caller's set of backends.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn offscreen_profiled_with_backends(
        width: u32,
        height: u32,
        backends: wgpu::Backends,
    ) -> Result<Self, String> {
        let adapter = std::env::var("MIR_BENCHMARK_ADAPTER").ok();
        Self::initialize(
            &wgpu::Instance::new(&wgpu::InstanceDescriptor { backends, ..Default::default() }),
            None,
            width,
            height,
            true,
            adapter.as_deref(),
        )
        .await
    }

    /// Returns the GPU time of the last profiled scene pass in milliseconds, or `None` before the first frame or without timestamp profiling.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn viewport_gpu_ms(&mut self) -> Result<Option<f64>, String> {
        if self.presented_frames == 0 {
            return Ok(None);
        }
        match &mut self.viewport_timer {
            Some(timer) => timer.milliseconds(&self.device, &self.queue),
            None => Ok(None),
        }
    }

    async fn initialize(
        instance: &wgpu::Instance,
        surface: Option<wgpu::Surface<'static>>,
        width: u32,
        height: u32,
        profile_viewport: bool,
        adapter_name: Option<&str>,
    ) -> Result<Self, String> {
        let adapter = if let Some(name) = adapter_name {
            #[cfg(not(target_arch = "wasm32"))]
            {
                instance
                    .enumerate_adapters(wgpu::Backends::all())
                    .into_iter()
                    .find(|adapter| adapter.get_info().name.eq_ignore_ascii_case(name))
                    .ok_or_else(|| format!("Benchmark GPU adapter unavailable: {name}"))?
            }
            #[cfg(target_arch = "wasm32")]
            return Err(format!("Cannot select benchmark GPU adapter {name} on the web"));
        } else {
            instance
                .request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::HighPerformance,
                    compatible_surface: surface.as_ref(),
                    force_fallback_adapter: false,
                })
                .await
                .ok_or("No compatible GPU adapter for rendering")?
        };
        Self::initialize_adapter(adapter, surface, width, height, profile_viewport).await
    }

    async fn initialize_adapter(
        adapter: wgpu::Adapter,
        surface: Option<wgpu::Surface<'static>>,
        width: u32,
        height: u32,
        profile_viewport: bool,
    ) -> Result<Self, String> {
        Self::initialize_adapter_with_limits(
            adapter,
            surface,
            width,
            height,
            profile_viewport,
            wgpu::Limits::downlevel_webgl2_defaults(),
        )
        .await
    }

    async fn initialize_adapter_with_limits(
        adapter: wgpu::Adapter,
        surface: Option<wgpu::Surface<'static>>,
        width: u32,
        height: u32,
        profile_viewport: bool,
        limits: wgpu::Limits,
    ) -> Result<Self, String> {
        let info = adapter.get_info();
        let adapter_name = info.name;
        let adapter_backend = info.backend;
        let sprite_views = SpriteViews::for_adapter(adapter.get_downlevel_capabilities().flags);
        #[cfg(test)]
        eprintln!("Renderer: {adapter_name} ({adapter_backend:?}), sprite views: {sprite_views:?}");
        let mut required_features = if profile_viewport {
            adapter.features() & wgpu::Features::TIMESTAMP_QUERY
        } else {
            wgpu::Features::empty()
        };
        if cfg!(all(feature = "zero-alloc", target_os = "macos", target_arch = "aarch64"))
            && adapter_backend == wgpu::Backend::Metal
            && surface.is_some()
        {
            required_features |= adapter.features() & wgpu::Features::MAPPABLE_PRIMARY_BUFFERS;
        }
        let (device, queue) = adapter
            .request_device(
                &wgpu::DeviceDescriptor {
                    label: Some("MIR device"),
                    required_features,
                    required_limits: limits.using_resolution(adapter.limits()),
                    memory_hints: Default::default(),
                },
                None,
            )
            .await
            .map_err(|e| e.to_string())?;
        let device_lost = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let lost = device_lost.clone();
        device.set_device_lost_callback(move |reason, _| {
            if reason != wgpu::DeviceLostReason::Destroyed {
                lost.store(true, std::sync::atomic::Ordering::Release);
            }
        });
        let caps = surface
            .as_ref()
            .map(|s| s.get_capabilities(&adapter))
            .unwrap_or_else(|| wgpu::SurfaceCapabilities {
                // BGRA is the native image layout consumed by GPUI. PNG and RGBA callers
                // still receive RGBA from read_pixels, on either adapter format.
                formats: vec![wgpu::TextureFormat::Bgra8UnormSrgb],
                alpha_modes: vec![wgpu::CompositeAlphaMode::Opaque],
                usages: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST,
                ..Default::default()
            });
        let config = surface_configuration(
            &caps,
            width,
            height,
            device.limits().max_texture_dimension_2d,
        )?;
        if let Some(s) = &surface {
            // Surface::configure reports through the device error handler.
            // Return an initialization error so the player can try its next backend.
            let filters = [
                wgpu::ErrorFilter::OutOfMemory,
                wgpu::ErrorFilter::Internal,
                wgpu::ErrorFilter::Validation,
            ];
            for filter in filters {
                device.push_error_scope(filter);
            }
            s.configure(&device, &config);
            let mut error = None;
            for _ in filters {
                error = error.or(device.pop_error_scope().await);
            }
            if let Some(error) = error {
                return Err(format!("Cannot configure the rendering surface: {error}"));
            }
        }
        Ok(Self::from_device(
            surface, config, device, queue, device_lost,
            (adapter_name, adapter_backend, sprite_views),
        ))
    }

    fn from_device(
        surface: Option<wgpu::Surface<'static>>,
        config: wgpu::SurfaceConfiguration,
        device: wgpu::Device,
        queue: wgpu::Queue,
        device_lost: std::sync::Arc<std::sync::atomic::AtomicBool>,
        (adapter_name, adapter_backend, sprite_views): (String, wgpu::Backend, SpriteViews),
    ) -> Self {
        let format = config.format;
        let required_features = device.features();
        let offscreen = surface
            .is_none()
            .then(|| Self::color_target(&device, &config));
        let camera = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("Camera"),
            contents: bytemuck::cast_slice(&Mat4::IDENTITY.to_cols_array()),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Camera layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Camera"),
            layout: &layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: camera.as_entire_binding(),
            }],
        });
        let texture_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Sprite texture layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
            ],
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("Sprite nearest clamp sampler"),
            ..Default::default()
        });
        let transport_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("Linear clamp for light fields and UI"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let white = Self::upload_texture(
            &device, &queue, &texture_layout, sprite_views, &sampler, None, [1, 1], &[255; 4],
        );
        let light_depth = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("Polar blocker depths and owners"),
            size: wgpu::Extent3d {
                width: SHADOW_SAMPLES as u32,
                height: 4,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba32Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let lamp_data = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("2D lamp data"),
            contents: bytemuck::cast_slice(&[[0f32; 4]; 13]),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });
        let lamp_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Surface illumination"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let depth_view = light_depth.create_view(&Default::default());
        let lamp_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Surface illumination"),
            layout: &lamp_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&depth_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: lamp_data.as_entire_binding(),
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("MIR pipeline layout"),
            bind_group_layouts: &[&layout, &texture_layout, &lamp_layout, &texture_layout],
            push_constant_ranges: &[],
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("MIR primitive shader"),
            source: wgpu::ShaderSource::Wgsl(primitive_source(DEFAULT_MATERIAL, sprite_views).into()),
        });
        let primitives = |fragment, direct, with_emission| {
            primitive_pipeline(
                &device,
                &pipeline_layout,
                &shader,
                format,
                fragment,
                direct,
                crate::BlendMode::Alpha,
                with_emission,
            )
        };
        let sprites = MaterialPipelines::new(&device, &pipeline_layout, shader.clone(), format, 0);
        let game_hud_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("Game HUD pipeline layout"),
            bind_group_layouts: &[&layout, &texture_layout],
            push_constant_ranges: &[],
        });
        let game_hud_pipeline = primitive_pipeline(
            &device,
            &game_hud_layout,
            &shader,
            format,
            "fs_game_hud",
            false,
            crate::BlendMode::Alpha,
            false,
        );
        let direct_light = primitives("fs_main", true, false);
        #[cfg(feature = "post-fx")]
        let emissive_light = primitives("fs_lit", true, true);
        let water_capture_mask = primitives("fs_water_mask", false, false);
        let post_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Scanlines"),
            source: wgpu::ShaderSource::Wgsl(include_str!("scanlines.wgsl").into()),
        });
        let hud_depth_reset = (adapter_backend == wgpu::Backend::Metal).then(|| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("Reset depth for game controls"),
                layout: None,
                vertex: wgpu::VertexState {
                    module: &post_shader,
                    entry_point: Some("depth_reset_vertex"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: Default::default(),
                depth_stencil: Some(wgpu::DepthStencilState {
                    format: wgpu::TextureFormat::Depth32Float,
                    depth_write_enabled: true,
                    depth_compare: wgpu::CompareFunction::Always,
                    stencil: Default::default(),
                    bias: Default::default(),
                }),
                multisample: Default::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &post_shader,
                    entry_point: Some("depth_reset_fragment"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::empty(),
                    })],
                }),
                multiview: None,
                cache: None,
            })
        });
        let create_post = |label, fragment, blend| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(label),
                layout: None,
                vertex: wgpu::VertexState {
                    module: &post_shader,
                    entry_point: Some("vertex_main"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &post_shader,
                    entry_point: Some(fragment),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: Some(blend),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview: None,
                cache: None,
            })
        };
        let post = create_post(
            "Scanlines",
            "fragment_main",
            wgpu::BlendState::ALPHA_BLENDING,
        );
        // 2 * source * destination gives balanced, luminance-relative film grain.
        let grain = create_post(
            "Film grain",
            "grain_fragment",
            wgpu::BlendState {
                color: wgpu::BlendComponent {
                    src_factor: wgpu::BlendFactor::Dst,
                    dst_factor: wgpu::BlendFactor::Src,
                    operation: wgpu::BlendOperation::Add,
                },
                alpha: wgpu::BlendComponent {
                    src_factor: wgpu::BlendFactor::Zero,
                    dst_factor: wgpu::BlendFactor::One,
                    operation: wgpu::BlendOperation::Add,
                },
            },
        );
        let capacity = 1;
        let shared_quads = required_features.contains(wgpu::Features::MAPPABLE_PRIMARY_BUFFERS);
        let quad_bytes = (capacity * std::mem::size_of::<Quad>()) as u64;
        let quads = Self::create_quad_buffer(&device, quad_bytes, shared_quads);
        let alternate_quads = shared_quads.then(|| Self::create_quad_buffer(&device, quad_bytes, true));
        let depth = Self::make_depth(&device, &config);
        #[cfg(not(target_arch = "wasm32"))]
        let viewport_timer = required_features
            .contains(wgpu::Features::TIMESTAMP_QUERY)
            .then(|| timing::ViewportTimer::new(&device));
        Self {
            surface,
            offscreen_view: offscreen
                .as_ref()
                .map(|texture| texture.create_view(&Default::default())),
            offscreen,
            readback: Default::default(),
            #[cfg(not(target_arch = "wasm32"))]
            viewport_timer,
            #[cfg(feature = "post-fx")]
            filters: None,
            transport: None,
            transport_sampler,
            device_lost,
            device,
            queue,
            config,
            sprites,
            blend_modes: 0,
            game_hud_pipeline,
            hud_depth_reset,
            primitive_layout: pipeline_layout,
            #[cfg(feature = "render-allocation-audit")]
            allocation_probe: Default::default(),
            frame_image: None,
            surface_image_valid: false,
            solid_rasterizer_verified: false,
            presented_solid_frame: None,
            retained_solid_frames: 0,
            metal4_uncertain_coverage_frames: 0,
            repeated_frames: 0,
            game_submissions: None,
            material_pipelines: Vec::new(),
            material_programs_enabled: true,
            direct_light,
            #[cfg(feature = "post-fx")]
            emissive_light,
            water_capture_mask,
            post,
            grain,
            reflection: None,
            last_lamps: None,
            last_camera: None,
            last_shadow: Vec::new(),
            last_transport: Vec::new(),
            lamp_data,
            lamp_group,
            camera,
            bind_group,
            texture_layout,
            sprite_views,
            material_maps: BTreeMap::new(),
            sampler,
            white,
            light_depth,
            textures: BTreeMap::new(),
            pages: Vec::new(),
            placements: BTreeMap::new(),
            #[cfg(not(target_arch = "wasm32"))]
            tile_stream: None,
            silhouettes: Default::default(),
            controls: BTreeMap::new(),
            ui_fonts: None,
            draw: DrawList {
                quads: Vec::with_capacity(capacity),
                ..Default::default()
            },
            frame_stats: Default::default(),
            world_draws: Default::default(),
            bundle_compilation: draw_bundle::Compilation::Adaptive,
            hud_draws: Default::default(),
            uploaded_quads: Vec::new(),
            quads,
            alternate_quads,
            depth,
            transforms: Default::default(),
            occluders: Default::default(),
            light_maps: Vec::new(),
            transport_scratch: Default::default(),
            #[cfg(test)]
            transport_rows: transport::AUTHORED_ROWS,
            capture_path: None,
            adapter_name,
            adapter_backend,
            presented_frames: 0,
        }
    }
    fn upload_texture(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        layout: &wgpu::BindGroupLayout,
        views: SpriteViews,
        sampler: &wgpu::Sampler,
        smooth_sampler: Option<&wgpu::Sampler>,
        [width, height]: [u32; 2],
        rgba: &[u8],
    ) -> GpuTexture {
        let size = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("MIR Sprite texture"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: views.formats(),
        });
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width * 4),
                rows_per_image: Some(height),
            },
            size,
        );
        let view = texture.create_view(&Default::default());
        let parameter_view = match views {
            SpriteViews::SrgbAndLinear => texture.create_view(&wgpu::TextureViewDescriptor {
                format: Some(wgpu::TextureFormat::Rgba8Unorm),
                ..Default::default()
            }),
            SpriteViews::SrgbOnly => view.clone(),
        };
        let bind = |sampler| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("MIR Sprite texture"),
                layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::TextureView(&parameter_view),
                    },
                ],
            })
        };
        GpuTexture {
            bind_group: bind(sampler),
            smooth_bind_group: smooth_sampler.map(bind),
            dimensions: [width, height],
            view,
            parameter_view,
            pixels: u64::from(width) * u64::from(height),
        }
    }
    /// Decodes and uploads a PNG texture under `id`; does nothing if `id` is already loaded.
    ///
    /// Fails when the PNG is invalid or the texture count or pixel budget would be exceeded.
    pub fn set_texture(&mut self, id: Uuid, bytes: &[u8]) -> Result<(), String> {
        if self.textures.contains_key(&id) {
            return Ok(());
        }
        let decoded = crate::texture::decode_png(bytes)?;
        let pixels = u64::from(decoded.width) * u64::from(decoded.height);
        if self.gpu_textures() >= crate::texture::MAX_TEXTURES
            || self.gpu_pixels() + pixels > crate::texture::MAX_TEXTURE_PIXELS
        {
            return Err("GPU texture budget exceeded".into());
        }
        self.occluders.regions.upload(id, decoded.width, decoded.height, &decoded.rgba);
        self.silhouettes.insert(
            id,
            crate::effects::alpha_outline(decoded.width, decoded.height, &decoded.rgba),
        );
        self.textures.insert(
            id,
            Self::upload_texture(
                &self.device,
                &self.queue,
                &self.texture_layout,
                self.sprite_views,
                &self.sampler,
                Some(&self.transport_sampler),
                [decoded.width, decoded.height],
                &decoded.rgba,
            ),
        );
        Ok(())
    }
    /// Textures and atlas pages resident on the GPU.
    fn gpu_textures(&self) -> usize {
        self.textures.len() + self.pages.len()
    }
    /// Pixels of the textures and atlas pages resident on the GPU.
    fn gpu_pixels(&self) -> u64 {
        self.textures.values().chain(&self.pages).map(|texture| texture.pixels).sum()
    }
    fn load_atlas(&mut self, game: &crate::package::GamePackage) -> Result<(), String> {
        self.set_atlas(&game.atlas, &game.project.textures)
    }
    /// Replaces the atlas pages with `atlas` and prepares shadow outlines for every packed
    /// texture from its own pixels, as if it had been loaded alone. `textures` is the
    /// project's texture metadata. The browser player calls this with the package's atlas.
    pub fn set_atlas(
        &mut self,
        atlas: &crate::package::TextureAtlas,
        textures: &BTreeMap<Uuid, crate::texture::TextureAsset>,
    ) -> Result<(), String> {
        atlas.validate(textures)?;
        self.pages.clear();
        for id in std::mem::take(&mut self.placements).into_keys() {
            self.silhouettes.remove(&id);
        }
        // A packed id must not keep a standalone upload from an earlier game.
        self.textures.retain(|id, _| !atlas.placements.contains_key(id));
        let mut decoded = Vec::with_capacity(atlas.pages.len());
        for page in 0..atlas.pages.len() {
            let image = atlas.decode_page(page)?;
            let pixels = u64::from(image.width) * u64::from(image.height);
            if self.gpu_textures() >= crate::texture::MAX_TEXTURES
                || self.gpu_pixels() + pixels > crate::texture::MAX_TEXTURE_PIXELS
            {
                return Err("GPU texture budget exceeded by atlas pages".into());
            }
            self.pages.push(Self::upload_texture(
                &self.device,
                &self.queue,
                &self.texture_layout,
                self.sprite_views,
                &self.sampler,
                Some(&self.transport_sampler),
                [image.width, image.height],
                &image.rgba,
            ));
            decoded.push(image);
        }
        for (&id, placement) in &atlas.placements {
            let texture = textures.get(&id).ok_or("Missing texture metadata")?;
            let page = &decoded[placement.page as usize];
            let image = atlas.crop(id, texture, page)?;
            self.occluders.regions.upload(id, image.width, image.height, &image.rgba);
            self.silhouettes.insert(
                id,
                crate::effects::alpha_outline(image.width, image.height, &image.rgba),
            );
            self.placements.insert(
                id,
                draw_list::Placed {
                    page: placement.page,
                    origin: [placement.x, placement.y],
                    page_size: [page.width, page.height],
                    size: [image.width, image.height],
                },
            );
        }
        Ok(())
    }
    /// Where texture `id` lives on the GPU: its own texture or a slot on an atlas page.
    /// A texture uploaded on its own wins over a stale slot of an earlier game.
    fn texture_info(&self, id: Uuid) -> Option<draw_list::TextureInfo> {
        if let Some(texture) = self.textures.get(&id) {
            return Some(draw_list::TextureInfo { size: texture.dimensions, placed: None });
        }
        self.placements.get(&id).map(|placed| draw_list::TextureInfo {
            size: placed.size,
            placed: Some(*placed),
        })
    }
    /// Drops every uploaded texture whose id is not in `ids`, with its derived material maps.
    pub fn retain_textures(&mut self, ids: &[Uuid]) {
        self.placements.retain(|id, _| ids.contains(id));
        if self.placements.is_empty() {
            self.pages.clear();
        }
        self.textures.retain(|id, _| ids.contains(id));
        self.silhouettes.retain(|id, _| ids.contains(id));
        self.occluders.regions.retain(ids);
        self.material_maps.retain(|(base, map, _), _| {
            ids.contains(map) && base.is_none_or(|id| ids.contains(&id))
        });
    }

    fn prepare_material_maps(&mut self, scene: &Scene) {
        for (base, map) in scene.entities.iter().filter_map(|entity| {
            let visual = entity.visual.as_ref()?;
            Some((visual.texture, visual.material?.parameter_map?))
        }) {
            self.prepare_material_map(base, map, scene.smooth_sprites);
        }
    }

    fn preload_material_maps(&mut self, project: &crate::Project) {
        for scene in project.scenes() {
            for entity in &scene.entities {
                let Some(visual) = &entity.visual else { continue };
                let shared = visual.material_asset.and_then(|id| project.settings.materials.get(&id));
                let surface = visual.material.or(shared.map(|asset| asset.surface));
                let Some(map) = surface.and_then(|surface| surface.parameter_map) else { continue };
                let base = visual.texture.or_else(|| shared.and_then(|asset| asset.texture));
                self.prepare_material_map(base, map, scene.smooth_sprites);
                for texture in visual.animation.iter().flat_map(|clip| clip.textures())
                    .chain(entity.animation(project).into_iter().flat_map(|set| set.textures()))
                    .chain(entity.motion_clips().into_iter().flat_map(|clips| clips.textures().copied()))
                {
                    self.prepare_material_map(Some(texture), map, scene.smooth_sprites);
                }
            }
        }
    }

    fn prepare_material_map(&mut self, base: Option<Uuid>, map: Uuid, smooth: bool) {
        let Some(parameters) = self.textures.get(&map) else { return };
        let diffuse = match base {
            Some(id) => {
                let Some(texture) = self.textures.get(&id) else { return };
                texture
            }
            None => &self.white,
        };
        self.material_maps.entry((base, map, smooth)).or_insert_with(|| {
            self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("Sprite material maps"),
                layout: &self.texture_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0, resource: wgpu::BindingResource::TextureView(&diffuse.view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1, resource: wgpu::BindingResource::Sampler(
                            if smooth { &self.transport_sampler } else { &self.sampler }
                        ),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2, resource: wgpu::BindingResource::TextureView(&parameters.parameter_view),
                    },
                ],
            })
        });
    }
    fn create_quad_buffer(device: &wgpu::Device, size: u64, shared: bool) -> wgpu::Buffer {
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("MIR scene quads"),
            size,
            usage: wgpu::BufferUsages::VERTEX
                | wgpu::BufferUsages::COPY_DST
                | if shared { wgpu::BufferUsages::MAP_WRITE } else { wgpu::BufferUsages::empty() },
            mapped_at_creation: shared,
        });
        if shared {
            buffer.unmap();
        }
        buffer
    }

    /// Makes room for `count` quads in the instance buffer and both CPU lists. A package
    /// reserves its exact need at load; a frame that outgrows the buffer (editor, browser,
    /// or a package past its reservation) doubles it, so growth reallocates rarely.
    fn prepare_quads(&mut self, count: usize, frame: bool) -> Result<(), String> {
        let current = self.quads.size() as usize / std::mem::size_of::<Quad>();
        if count <= current {
            return Ok(());
        }
        // Doubling never asks for more than the device allows; the exact need is checked below.
        let limit = (self.device.limits().max_buffer_size / std::mem::size_of::<Quad>() as u64)
            .min(u32::MAX as u64) as usize;
        let count = if frame {
            count.max(current.saturating_mul(2).max(64).min(limit))
        } else {
            count
        };
        let bytes = count
            .checked_mul(std::mem::size_of::<Quad>())
            .ok_or("Too many render quads")? as u64;
        if bytes > self.device.limits().max_buffer_size || count > u32::MAX as usize {
            return Err("Scene geometry exceeds this GPU's vertex buffer limit".into());
        }
        {
            self.draw.quads
                .try_reserve_exact(count.saturating_sub(self.draw.quads.len()))
                .map_err(|e| e.to_string())?;
            self.uploaded_quads.clear();
            self.uploaded_quads
                .try_reserve_exact(count)
                .map_err(|e| e.to_string())?;
            let shared = self.alternate_quads.is_some();
            self.quads = Self::create_quad_buffer(&self.device, bytes, shared);
            self.alternate_quads = shared.then(|| Self::create_quad_buffer(&self.device, bytes, true));
        }
        Ok(())
    }
    /// Prepares rendering for a game package and uploads all of its render textures.
    pub fn load_textures(&mut self, game: &crate::package::GamePackage) -> Result<(), String> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.tile_stream = None;
        }
        self.prepare_game_rendering(game, true)?;
        self.load_atlas(game)?;
        for id in game.project.render_texture_ids() {
            if game.atlas.placements.contains_key(&id) {
                continue;
            }
            let bytes = game.texture_bytes(id)?;
            self.set_texture(id, &bytes)?;
        }
        self.occluders.regions.prepare(&game.project);
        self.preload_material_maps(&game.project);
        Ok(())
    }

    /// Replace the UI font database with decoded package fonts in preference order.
    /// An empty list restores the platform font stack used by legacy projects.
    pub fn set_ui_fonts(&mut self, fonts: Vec<Vec<u8>>) -> Result<(), String> {
        self.ui_fonts = crate::ui_raster::GameFonts::new(fonts)?;
        self.controls.clear();
        Ok(())
    }

    /// Stage a development package on the existing presentation device and commit
    /// only after all fallible resource preparation succeeds. The native surface
    /// (including its configured swapchain) is never recreated or reconfigured.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn replace_development_package(
        &mut self,
        game: &crate::package::GamePackage,
        runtime: &crate::runtime::Runtime,
        view: &View,
        baseline: bool,
    ) -> Result<(), String> {
        if self.surface.is_none() || self.is_device_lost() {
            return Err("Development presentation surface is unavailable".into());
        }
        let mut staged = Self::from_device(
            None, self.config.clone(), self.device.clone(), self.queue.clone(),
            self.device_lost.clone(),
            (self.adapter_name.clone(), self.adapter_backend, self.sprite_views),
        );
        staged.set_material_programs_enabled(!baseline);
        staged.load_streamed_textures(game)?;
        // Reuse the one configured surface; DXGI and CAMetalLayer must not have
        // competing swapchains/layers for the same native window. Preparation
        // renders to scratch targets, not the visible surface.
        self.wait_for_gpu();
        staged.offscreen_view = None;
        staged.offscreen = None;
        staged.surface = self.surface.take();
        staged.prepare_frame_reuse();
        if let Err(error) = staged.prepare_deployment(runtime, view, baseline) {
            self.surface = staged.surface.take();
            return Err(error);
        }
        staged.presented_frames = self.presented_frames;
        *self = staged;
        Ok(())
    }

    /// Prepare native Play and exported games, staging tile-only textures for the visible chunks.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn load_streamed_textures(
        &mut self,
        game: &crate::package::GamePackage,
    ) -> Result<(), String> {
        if !game.project.settings.two_dimensional
            || game.project.scenes().all(|scene| scene.tiles.is_empty())
        {
            return self.load_textures(game);
        }
        let (sprites, mut tiles) = game.project.render_texture_sets();
        // Packed tiles are resident on their atlas pages, so only the rest stream.
        tiles.retain(|id| !game.atlas.placements.contains_key(id));
        let stream = tile_stream::TileStream::new(game, tiles)?;
        self.prepare_game_rendering(game, false)?;
        self.load_atlas(game)?;
        for id in sprites {
            if game.atlas.placements.contains_key(&id) {
                continue;
            }
            self.set_texture(id, &game.texture_bytes(id)?)?;
        }
        self.occluders.regions.prepare(&game.project);
        self.preload_material_maps(&game.project);
        self.tile_stream = Some(stream);
        Ok(())
    }

    /// Draw calls and quads of the last rendered frame.
    pub fn last_frame_stats(&self) -> FrameStats {
        self.frame_stats
    }

    /// Returns tile streaming metrics when textures were loaded with streaming.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn tile_stream_metrics(&self) -> Option<TileStreamMetrics> {
        self.tile_stream.as_ref().map(|stream| stream.metrics)
    }

    // Fixed capacity for the runtime HUD, collision wires and particle pool.
    const EXTRA_RENDER_ROWS: usize = crate::authoring::GameOptions::PANEL_ELEMENTS
        + crate::authoring::GameOptions::GRAPHICS_API_ELEMENTS
        + crate::runtime::debug::HUD_ELEMENTS
        + crate::runtime::debug::MAX_WIRES
        + 512;
    const EXTRA_DRAW_SLOTS: usize = Self::EXTRA_RENDER_ROWS + 4;

    fn prepare_game_rendering(
        &mut self,
        game: &crate::package::GamePackage,
        all_tiles: bool,
    ) -> Result<(), String> {
        self.set_ui_fonts(game.ui_font_bytes()?)?;
        let extras = Self::EXTRA_RENDER_ROWS;
        let mut quads = 0;
        let mut draws = 0;
        let mut max_entities = 0;
        let mut reflections = false;
        for slot in &mut self.material_pipelines {
            slot.resident = false;
        }
        // Build the blend modes the game uses before its first frame, so the frames
        // themselves create no pipelines.
        self.blend_modes = 0;
        crate::package::any_visual(&game.project, |visual| {
            self.blend_modes |= blend_bit(visual.blend);
            false
        });
        self.sprites.ensure(&self.device, &self.primitive_layout, self.config.format, self.blend_modes);
        let per_entity = if crate::package::any_visual(&game.project, crate::Visual::is_sliced) {
            9
        } else {
            6
        };
        #[cfg(not(target_arch = "wasm32"))]
        let mut has_controls = false;
        for authored in game.project.scenes() {
            let resolved = if game.project.settings.materials.is_empty() {
                None
            } else {
                let mut scene = authored.clone();
                scene.bake_materials(&game.project.settings.materials)?;
                Some(scene)
            };
            let scene = resolved.as_ref().unwrap_or(authored);
            if game.project.settings.two_dimensional {
                self.prepare_materials(scene, &View::default());
                for slot in &mut self.material_pipelines {
                    slot.resident |= slot.used;
                }
            }
            #[cfg(feature = "post-fx")]
            if !scene.post_process.is_empty() {
                self.filters.get_or_insert_with(|| {
                    filters::Filters::new(&self.device, &self.config, &self.texture_layout)
                }).prepare_authored(&self.device, &scene.post_process);
            }
            let pooled_entities =
                crate::gameplay::validate_scene(scene, game.project.settings.max_entities)?;
            // Every world reserves rows for spawnable prefab instances, the scenes it may
            // open additively and the persistent entities.
            let scene_entities =
                crate::scene_graph::world_capacity(&game.project, scene).rows() + pooled_entities;
            max_entities = max_entities.max(scene_entities);
            reflections |= scene.entities.iter().any(|entity| entity.water.is_some());
            let tiles = if all_tiles { scene.tiles.len() } else { 0 };
            // A non-sprite entity draws the six faces of a cube, a nine-sliced sprite nine.
            quads = quads.max(scene_entities * per_entity + tiles);
            draws = draws.max(scene_entities + tiles);
            #[cfg(not(target_arch = "wasm32"))]
            {
                has_controls = has_controls
                    || scene
                        .entities
                        .iter()
                        .any(|entity| entity.ui.is_some() || entity.goal_rule().is_some());
            }
        }
        // The slack is the former 4096 + 3072 vertices of headroom, in quads.
        self.prepare_quads(quads + extras + 683 + 512, false)?;
        let draw_capacity = draws + Self::EXTRA_DRAW_SLOTS;
        self.transforms.reserve_entities(max_entities + extras);
        self.world_draws[0].prepare_package(draw_capacity);
        self.world_draws[1].prepare_package(if reflections { draw_capacity } else { 0 });
        self.hud_draws.prepare_package(max_entities + extras);
        self.controls.clear();
        self.bundle_compilation = draw_bundle::Compilation::Adaptive;
        self.draw.order
            .try_reserve_exact(draw_capacity.saturating_sub(self.draw.order.len()))
            .map_err(|e| e.to_string())?;
        self.draw.keys
            .try_reserve_exact(draw_capacity.saturating_sub(self.draw.keys.len()))
            .map_err(|e| e.to_string())?;
        self.draw.batches
            .try_reserve_exact(draw_capacity.saturating_sub(self.draw.batches.len()))
            .map_err(|e| e.to_string())?;
        #[cfg(not(target_arch = "wasm32"))]
        if has_controls {
            if self.ui_fonts.is_none() {
                crate::ui_raster::prepare_fonts();
            }
            if game.project.settings.two_dimensional {
                self.preload_goal_captions(&game.project.scene);
            }
        }
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn preload_goal_captions(&mut self, scene: &Scene) {
        let labels: std::collections::BTreeSet<_> = scene
            .entities
            .iter()
            .filter_map(|entity| entity.goal_rule()?.victory_label)
            .collect();
        if labels.is_empty() {
            return;
        }

        let mut view = View::default();
        if let Some((_, camera)) = scene.game_camera() {
            view.zoom = camera.zoom;
        } else if let Some(camera) = scene.player_camera
            && scene
                .entities
                .iter()
                .any(|entity| entity.player_controller.is_some())
        {
            view.zoom = camera.zoom;
        }
        let projection = view.matrix(self.config.width as f32 / self.config.height as f32);
        let matrices = scene.world_matrices();
        // Bound the cost of captions that may never be shown in this play session.
        let mut remaining = 4 * 1024 * 1024;
        for entity in scene
            .entities
            .iter()
            .filter(|entity| labels.contains(&entity.id))
        {
            let (Some(ui), Some(visual)) = (&entity.ui, &entity.visual) else {
                continue;
            };
            let matrix = matrices[&entity.id]
                * Mat4::from_translation(visual.pivot_offset())
                * Mat4::from_scale(Vec3::from(visual.size));
            let size = self.control_size(ui, projection * matrix);
            let bytes = (size[0] * size[1] * 4) as usize;
            if bytes <= remaining {
                self.prepare_control_texture(entity.id, ui, visual.color, size);
                remaining -= bytes;
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn prepare_streamed_tiles(
        &mut self,
        scene: &Scene,
        view: &View,
    ) -> Result<Option<Vec<bool>>, String> {
        let resident_pixels = self.gpu_pixels();
        let resident_textures = self.gpu_textures();
        let Some(stream) = self.tile_stream.as_mut() else {
            return Ok(None);
        };
        let aspect = self.config.width as f32 / self.config.height as f32;
        let plan = stream.plan(scene, view, aspect);
        let mut staged = Vec::new();
        let mut staging_pixels = resident_pixels;
        let mut peak_managed = self
            .textures
            .iter()
            .filter(|(id, _)| stream.manages(**id))
            .map(|(_, gpu)| gpu.pixels)
            .sum::<u64>();
        for &id in &plan.required {
            if self.textures.contains_key(&id) {
                continue;
            }
            let decoded = stream.decode(id)?;
            let pixels = u64::from(decoded.width) * u64::from(decoded.height);
            if staging_pixels + pixels > crate::texture::MAX_TEXTURE_PIXELS
                || resident_textures + staged.len() >= crate::texture::MAX_TEXTURES
            {
                return Err("GPU texture budget exceeded while staging tile chunks".into());
            }
            staging_pixels += pixels;
            peak_managed += pixels;
            let silhouette =
                crate::effects::alpha_outline(decoded.width, decoded.height, &decoded.rgba);
            let texture = Self::upload_texture(
                &self.device,
                &self.queue,
                &self.texture_layout,
                self.sprite_views,
                &self.sampler,
                Some(&self.transport_sampler),
                [decoded.width, decoded.height],
                &decoded.rgba,
            );
            staged.push((id, texture, silhouette));
        }
        // Publish all the new resources before releasing any of the previous frame's tiles.
        for (id, texture, silhouette) in staged {
            self.textures.insert(id, texture);
            self.silhouettes.insert(id, silhouette);
        }
        let keep = |id: &Uuid| !stream.manages(*id) || plan.required.binary_search(id).is_ok();
        self.textures.retain(|id, _| keep(id));
        self.silhouettes.retain(|id, _| keep(id));
        let active = plan
            .required
            .iter()
            .map(|id| self.textures[id].pixels)
            .sum();
        stream.publish(&plan, active, peak_managed);
        Ok(Some(stream.recycle_plan(plan)))
    }
    fn draw_lights(&mut self, list: &mut DrawList, count: usize) {
        let lights = &self.light_maps[..count];
        if lights.is_empty() {
            return;
        }
        let mut packed = [[1., 1., 0., 0.]; SHADOW_SAMPLES * 4];
        let start = list.quads.len() as u32;
        for (slot, light) in lights.iter().enumerate().take(4) {
            for (i, d) in light.depths.iter().enumerate() {
                let (owner, behind) = light.blockers[i];
                packed[slot * SHADOW_SAMPLES + i] =
                    [d / light.radius, behind / light.radius, owner as f32, 0.];
            }
            let [x, y] = light.center.to_array();
            let r = light.radius;
            let z = crate::effects::LIGHT_PLANE;
            quad(
                &mut list.quads,
                [
                    [x - r, y - r, z],
                    [x + r, y - r, z],
                    [x + r, y + r, z],
                    [x - r, y + r, z],
                ],
                Mat4::IDENTITY,
                light.color,
            );
            list.quads.last_mut().unwrap().disc = -1. - slot as f32;
        }
        if self.last_shadow.as_slice() != packed.as_slice() {
            self.last_shadow.clear();
            self.last_shadow.extend_from_slice(&packed);
            let texture = &self.light_depth;
            self.queue.write_texture(
                texture.as_image_copy(),
                bytemuck::cast_slice(&packed),
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(SHADOW_SAMPLES as u32 * 16),
                    rows_per_image: Some(4),
                },
                texture.size(),
            );
        }
        list.batch(
            start,
            DrawStyle {
                texture: Some(TextureSource::LightDepth),
                ..Default::default()
            },
        );
    }
    fn make_depth(device: &wgpu::Device, config: &wgpu::SurfaceConfiguration) -> wgpu::TextureView {
        device
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("MIR depth"),
                size: wgpu::Extent3d {
                    width: config.width,
                    height: config.height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Depth32Float,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            })
            .create_view(&Default::default())
    }
    fn color_target(device: &wgpu::Device, config: &wgpu::SurfaceConfiguration) -> wgpu::Texture {
        device.create_texture(&wgpu::TextureDescriptor {
            label: Some("Offscreen game view"),
            size: wgpu::Extent3d {
                width: config.width,
                height: config.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: config.format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC
                | (config.usage & wgpu::TextureUsages::COPY_DST),
            view_formats: &[],
        })
    }
    /// Render into a persistent target when the surface supports a final copy.
    /// This also lets unchanged frames present the previous composition.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn prepare_frame_reuse(&mut self) {
        if self.surface.is_some()
            && self.config.usage.contains(wgpu::TextureUsages::COPY_DST)
            && !(cfg!(all(feature = "zero-alloc", target_os = "macos"))
                && self.adapter_backend == wgpu::Backend::Metal)
        {
            self.create_frame_image();
        }
    }

    /// Prepare the package's authored controls and the runtime's restart button
    /// while the player is loading. Keep generated, changing HUD text replaceable.
    #[cfg(not(target_arch = "wasm32"))]
    fn prepare_game_controls(&mut self, runtime: &crate::runtime::Runtime, fallback: &View) {
        let aspect = self.config.width as f32 / self.config.height as f32;
        let mut remaining = 16 * 1024 * 1024usize;
        for world in runtime.prepared_worlds() {
            let view = if fallback.mode == "2d" {
                world.play_camera().unwrap_or_else(|| fallback.clone())
            } else {
                fallback.clone()
            };
            let projection = view.matrix(aspect);
            let mut preload = |entity: &crate::Entity, matrix: Mat4| {
                let (Some(ui), Some(visual)) = (&entity.ui, &entity.visual) else {
                    return;
                };
                let size = self.control_size(
                    ui,
                    projection
                        * matrix
                        * Mat4::from_translation(visual.pivot_offset())
                        * Mat4::from_scale(Vec3::from(visual.size)),
                );
                let bytes = size[0] as usize * size[1] as usize * 4;
                let focused = ui.kind.focusable()
                    .then_some(crate::runtime::FOCUSED_BUTTON_COLOR);
                for color in std::iter::once(visual.color).chain(focused) {
                    if bytes > remaining {
                        return;
                    }
                    if self
                        .controls
                        .get_mut(&entity.id)
                        .is_some_and(|e| e.select(ui, color, size, true))
                    {
                        continue;
                    }
                    self.cache_control_texture(entity.id, ui, color, size, true);
                    remaining -= bytes;
                }
            };
            let scene = world.active_scene();
            let matrices = scene.world_matrices();
            for entity in &scene.entities {
                if entity.ui.is_some() {
                    preload(entity, matrices[&entity.id]);
                }
            }
            if let Some(button) = world.prepared_restart_control(&view, aspect) {
                preload(&button, button.transform.matrix());
            }
        }
    }

    /// Compile resident draws from the package before entering the game loop.
    /// No game tick or surface presentation takes place during this pass.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn prepare_deployment(
        &mut self,
        runtime: &crate::runtime::Runtime,
        fallback: &View,
        baseline: bool,
    ) -> Result<(), String> {
        self.prepare_game_controls(runtime, fallback);
        if self.surface.is_none() {
            return Ok(());
        }
        if cfg!(all(target_os = "macos", target_arch = "aarch64"))
            && self.adapter_backend == wgpu::Backend::Metal
            && self.frame_image.is_none()
        {
            self.solid_rasterizer_verified = solid_frame::verify_rasterizer(&self.device, &self.queue);
        }
        if self
            .tile_stream
            .as_ref()
            .is_none_or(|stream| !stream.has_streamed_images())
        {
            let target = Self::color_target(&self.device, &self.config);
            let surface = self.surface.take();
            self.offscreen_view = Some(target.create_view(&Default::default()));
            self.offscreen = Some(target);
            let result = runtime.prepared_worlds().try_for_each(|world| {
                let view = if fallback.mode == "2d" {
                    world.play_camera().unwrap_or_else(|| fallback.clone())
                } else {
                    fallback.clone()
                };
                let mut scene = world.presentation_snapshot_for(&view);
                if baseline {
                    scene.graphics = Default::default();
                }
                self.bundle_compilation = draw_bundle::Compilation::Adaptive;
                self.render(&scene, &view, None)?;
                self.bundle_compilation = draw_bundle::Compilation::Preload;
                if self.alternate_quads.is_some() {
                    for slot in [0, 1] {
                        self.render_scene(&scene, &view, None, RenderMode::Game {
                            quad_slot: Some(slot),
                            retain_matching_pixels: false,
                        })?;
                    }
                    Ok(())
                } else {
                    self.render(&scene, &view, None)
                }
            });
            self.wait_for_gpu();
            self.offscreen_view = None;
            self.offscreen = None;
            self.surface = surface;
            self.reset_frame_sequence();
            result?;
        }
        self.bundle_compilation = draw_bundle::Compilation::Resident;
        self.occluders.reserve_animated_outlines(&self.silhouettes);
        let transport_upload = self.transport.as_ref().map_or(0, |target| {
            let (w, h) = target.dimensions();
            u64::from((w * 4).div_ceil(256) * 256) * u64::from(h)
        });
        // The vendored wgpu sizes its per-frame recording and tracking storage once here.
        // Upstream wgpu has no such call and grows that storage during the first frames.
        // Quads upload in chunks of at most UPLOAD_CHUNK bytes. The pool keeps 16 buffers
        // and reserves each entry once per frame in flight, so after the other four
        // entries there is room for MAX_QUAD_CHUNKS chunks; a frame that writes more
        // quads than that allocates staging memory for the rest.
        #[cfg(feature = "zero-alloc")]
        {
            let mut uploads = [0; 4 + MAX_QUAD_CHUNKS];
            uploads[..4].copy_from_slice(&[
                transport_upload,
                (SHADOW_SAMPLES * 4 * 16) as u64,
                self.lamp_data.size(),
                self.camera.size(),
            ]);
            let mut remaining = self.quads.size();
            for slot in &mut uploads[4..] {
                *slot = remaining.min(UPLOAD_CHUNK as u64);
                remaining -= *slot;
            }
            self.device.reserve_frame_resources(2, self.draw.order.capacity(), &uploads)?;
        }
        #[cfg(not(feature = "zero-alloc"))]
        let _ = transport_upload;
        Ok(())
    }

    fn create_frame_image(&mut self) {
        let texture = Self::color_target(&self.device, &self.config);
        let view = texture.create_view(&Default::default());
        self.frame_image = Some(FrameImage {
            texture,
            view,
        });
    }

    /// Returns whether the graphics device has been lost.
    pub fn is_device_lost(&self) -> bool {
        self.device_lost.load(std::sync::atomic::Ordering::Acquire)
    }

    fn acquire(&self, surface: &wgpu::Surface<'_>) -> Result<Option<wgpu::SurfaceTexture>, String> {
        match wgpu_call!(self, Acquire, surface.get_current_texture()) {
            Ok(frame) => Ok(Some(frame)),
            Err(_error @ (wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated)) => {
                #[cfg(feature = "render-allocation-audit")]
                self.allocation_probe.surface_recovery(&_error, self.presented_frames);
                surface.configure(&self.device, &self.config);
                Ok(None)
            }
            Err(wgpu::SurfaceError::Timeout) => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    }

    fn frame_encoder(&self, label: &'static str) -> wgpu::CommandEncoder {
        wgpu_call!(
            self,
            CreateEncoder,
            self.device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some(label) })
        )
    }

    fn submit_frame(&self, encoder: wgpu::CommandEncoder) -> wgpu::SubmissionIndex {
        // `finish_for_submit` and `submit_one` are vendored entry points that skip the
        // per-submission collections; both still validate and queue the commands.
        #[cfg(feature = "zero-alloc")]
        {
            let buffer = wgpu_call!(self, Finish, encoder.finish_for_submit());
            wgpu_call!(self, Submit, self.queue.submit_one(buffer))
        }
        #[cfg(not(feature = "zero-alloc"))]
        {
            let buffer = wgpu_call!(self, Finish, encoder.finish());
            wgpu_call!(self, Submit, self.queue.submit(std::iter::once(buffer)))
        }
    }

    fn finish_frame(&mut self, frame: Option<wgpu::SurfaceTexture>, submission: wgpu::SubmissionIndex) -> Result<(), String> {
        if let Some(pending) = &mut self.game_submissions {
            pending[1] = Some(submission);
        }
        if let Some(frame) = frame {
            // Only the vendored wgpu reports presentation errors to the caller.
            #[cfg(feature = "zero-alloc")]
            wgpu_call!(self, Present, frame.try_present())?;
            // Upstream `present` panics on a device error, so skip it once the device is
            // known to be lost; a loss during the call itself still panics in wgpu.
            #[cfg(not(feature = "zero-alloc"))]
            {
                if self.is_device_lost() {
                    return Err("GPU device lost".into());
                }
                wgpu_call!(self, Present, frame.present());
            }
            self.surface_image_valid = true;
        }
        self.presented_frames = self.presented_frames.saturating_add(1);
        Ok(())
    }

    /// Returns how many frames were presented by copying the previous image instead of rendering.
    pub fn repeated_frames(&self) -> u64 { self.repeated_frames }

    /// Returns how often a solid composition matched the displayed pixels.
    pub fn retained_solid_frames(&self) -> u64 { self.retained_solid_frames }

    /// Metal 4 recordings using GPU projection in place of CPU pixel bounds.
    pub fn metal4_uncertain_coverage_frames(&self) -> u64 { self.metal4_uncertain_coverage_frames }

    /// Whether the displayed composition still represents the scene. The caller
    /// also checks for input, simulation, or window changes before retaining it.
    pub fn can_reuse_frame(&self, scene: &Scene) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        let streaming = self.tile_stream.as_ref().is_some_and(|stream| stream.has_streamed_images());
        #[cfg(target_arch = "wasm32")]
        let streaming = false;
        !streaming
            && self.capture_path.is_none()
            && self.surface.is_some()
            && self.surface_image_valid
            && !scene.entities.iter().any(|entity| entity.film_grain)
    }

    /// The caller invalidates unchanged state on simulation, window and UI input.
    pub fn present_game(
        &mut self,
        scene: &Scene,
        view: &View,
        unchanged: bool,
    ) -> Result<(), String> {
        self.present_game_with_retention(scene, view, unchanged, false)
    }

    /// Permit an idle window to keep the same image when a new solid composition
    /// covers exactly the same pixels.
    pub fn present_game_with_retention(
        &mut self,
        scene: &Scene,
        view: &View,
        unchanged: bool,
        retain_matching_pixels: bool,
    ) -> Result<(), String> {
        if self.is_device_lost() {
            return Err("Graphics device lost".into());
        }
        // Retire the oldest of the two configured in-flight frames before it
        // lends its tracking and upload storage to the next game frame.
        let pending = self.game_submissions.get_or_insert([None, None]);
        if let Some(oldest) = pending[0].take() {
            let _ = self.device.poll(wgpu::Maintain::WaitForSubmissionIndex(oldest));
        }
        pending[0] = pending[1].take();
        if unchanged && self.can_reuse_frame(scene)
            && let Some(surface) = &self.surface
            && let Some(image) = &self.frame_image
        {
            if let Some(frame) = self.acquire(surface)? {
                let mut encoder = self.frame_encoder("MIR repeat frame");
                image.copy_to(&mut encoder, &frame.texture);
                let submission = self.submit_frame(encoder);
                self.finish_frame(Some(frame), submission)?;
                self.repeated_frames = self.repeated_frames.saturating_add(1);
            }
            return Ok(());
        }
        let quad_slot = self.alternate_quads.as_ref().map(|_| (self.presented_frames % 2) as usize);
        self.render_scene(scene, view, None, RenderMode::Game { quad_slot, retain_matching_pixels })
    }

    /// Resets the presented and repeated frame counters and invalidates the cached frame image.
    pub fn reset_frame_sequence(&mut self) {
        self.presented_frames = 0;
        self.repeated_frames = 0;
        self.surface_image_valid = false;
        self.presented_solid_frame = None;
        self.retained_solid_frames = 0;
        self.metal4_uncertain_coverage_frames = 0;
    }
    /// Saves the offscreen frame as a PNG at a path that must not already exist.
    pub fn save_offscreen(&self, path: &std::path::Path) -> Result<(), String> {
        self.save_png(self.offscreen.as_ref().ok_or("No offscreen frame")?, path)
    }
    fn save_png(&self, output: &wgpu::Texture, path: &std::path::Path) -> Result<(), String> {
        let rgba = self.read_pixels(output, false)?;
        let file = std::fs::File::create_new(path).map_err(|e| e.to_string())?;
        let mut encoder = png::Encoder::new(file, self.config.width, self.config.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .map_err(|e| e.to_string())?
            .write_image_data(&rgba)
            .map_err(|e| e.to_string())
    }
    #[cfg(test)]
    pub(crate) fn use_candidate_transport(&mut self) {
        self.transport_rows = transport::CANDIDATE_ROWS;
    }

    #[cfg(test)]
    pub(crate) fn transport_working_bytes(&self) -> usize {
        self.transport_scratch.allocated_bytes()
            + self.last_transport.capacity()
            + self.transport.as_ref().map_or(0, |target| {
                let (width, height) = target.dimensions();
                width as usize * height as usize * 4
            })
    }

    /// Blocks until the GPU has finished all submitted work.
    pub fn wait_for_gpu(&self) {
        let _ = self.device.poll(wgpu::Maintain::Wait);
    }
    /// Reads back the offscreen frame as RGBA bytes.
    pub fn pixels(&self) -> Result<Vec<u8>, String> {
        self.read_pixels(self.offscreen.as_ref().ok_or("No offscreen frame")?, false)
    }
    /// GPUI's image atlas consumes BGRA bytes on all platforms.
    pub fn pixels_bgra(&self) -> Result<Vec<u8>, String> {
        self.read_pixels(self.offscreen.as_ref().ok_or("No offscreen frame")?, true)
    }
    /// Resizes the render target in pixels, clamped to the device's texture limit; zero sizes are ignored.
    pub fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        let max = self.device.limits().max_texture_dimension_2d;
        let w = width.min(max);
        let h = height.min(max);
        if self.config.width == w && self.config.height == h {
            return;
        }
        self.reflection = None;
        self.surface_image_valid = false;
        self.config.width = w;
        self.config.height = h;
        if let Some(s) = &self.surface {
            s.configure(&self.device, &self.config);
        } else {
            let texture = Self::color_target(&self.device, &self.config);
            self.offscreen_view = Some(texture.create_view(&Default::default()));
            self.offscreen = Some(texture);
        }
        #[cfg(feature = "post-fx")]
        {
            self.filters = None;
        }
        self.depth = Self::make_depth(&self.device, &self.config);
        if self.frame_image.is_some() { self.create_frame_image(); }
    }
    /// Renders a game frame of `scene`; `selected` is an optional entity UUID string, and one that does not parse selects nothing.
    pub fn render(
        &mut self,
        scene: &Scene,
        view: &View,
        selected: Option<&str>,
    ) -> Result<(), String> {
        self.render_scene(
            scene,
            view,
            selected.and_then(|id| id.parse().ok()),
            RenderMode::Game { quad_slot: None, retain_matching_pixels: false },
        )
    }

    /// Draw authored geometry and materials. The editor composites its own guides after this pass.
    pub fn render_editor(
        &mut self,
        scene: &Scene,
        view: &View,
        selected: Option<Uuid>,
        hidden: &[Uuid],
    ) -> Result<(), String> {
        self.render_scene(scene, view, selected, RenderMode::Editor { hidden })
    }

    /// Allows comparison with the authored built-in material on the same device.
    pub fn set_material_programs_enabled(&mut self, enabled: bool) {
        self.material_programs_enabled = enabled;
    }

    /// Returns `(source, error)` for each material program in use that failed to compile and falls back to the built-in material.
    pub fn material_fallbacks(&self) -> impl Iterator<Item = (&str, &str)> {
        self.material_pipelines.iter().filter_map(|slot| {
            slot.pipeline
                .as_ref()
                .err()
                .filter(|_| slot.used)
                .map(|error| (slot.program.source(), error.as_str()))
        })
    }

    fn prepare_materials(&mut self, scene: &Scene, view: &View) {
        self.prepare_material_maps(scene);
        for slot in &mut self.material_pipelines {
            slot.used = false;
        }
        for program in scene
            .entities
            .iter()
            .filter_map(|entity| entity.visual.as_ref()?.material_program.as_ref())
        {
            match self
                .material_pipelines
                .binary_search_by(|slot| slot.program.cmp(program))
            {
                Ok(index) => self.material_pipelines[index].used = true,
                Err(index) if self.material_programs_enabled && view.mode == "2d" => {
                    let pipeline = self.compile_material(program);
                    #[cfg(not(target_arch = "wasm32"))]
                    if let Err(error) = &pipeline {
                        eprintln!(
                            "MIR material on {:?}: using the built-in material ({error})",
                            self.adapter_backend
                        );
                    }
                    self.material_pipelines.insert(
                        index,
                        MaterialSlot {
                            program: program.clone(),
                            pipeline,
                            used: true,
                            resident: false,
                        },
                    );
                }
                Err(_) => {}
            }
        }
        self.material_pipelines
            .retain(|slot| slot.used || slot.resident);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn compile_material(&self, program: &crate::material::MaterialProgram) -> Result<MaterialPipelines, String> {
        let wgsl = primitive_source(&program.wgsl()?, self.sprite_views);
        self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let shader = self
            .device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("User 2D material"),
                source: wgpu::ShaderSource::Wgsl(wgsl.into()),
            });
        let pipelines = MaterialPipelines::new(
            &self.device,
            &self.primitive_layout,
            shader,
            self.config.format,
            self.blend_modes,
        );
        match pollster::block_on(self.device.pop_error_scope()) {
            Some(error) => Err(error.to_string()),
            None => Ok(pipelines),
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn compile_material(&self, _: &crate::material::MaterialProgram) -> Result<MaterialPipelines, String> {
        Err("Custom material pipelines are unavailable on this backend".into())
    }

    fn control_size(&self, ui: &crate::UiControl, clip: Mat4) -> [u32; 2] {
        if ui.kind == crate::UiKind::Panel && !ui.is_settings_gear() {
            return [1, 1];
        }
        let screen = |p| {
            clip.project_point3(p).truncate()
                * glam::Vec2::new(self.config.width as f32, self.config.height as f32)
                * 0.5
        };
        let extent = |axis| screen(axis * 0.5).distance(screen(axis * -0.5));
        crate::ui_raster::dimensions(extent(Vec3::X), extent(Vec3::Y))
    }

    fn prepare_control_texture(
        &mut self,
        id: Uuid,
        ui: &crate::UiControl,
        color: [f32; 4],
        size: [u32; 2],
    ) {
        self.cache_control_texture(id, ui, color, size, false);
    }

    fn cache_control_texture(&mut self, id: Uuid, ui: &crate::UiControl, color: [f32; 4], size: [u32; 2], pin: bool) {
        if self.controls.get_mut(&id).is_some_and(|entry| entry.select(ui, color, size, pin)) {
            return;
        }
        let pixels = crate::ui_raster::rasterize_entity(id, ui, color, size, self.ui_fonts.as_mut());
        let texture = Self::upload_texture(
            &self.device,
            &self.queue,
            &self.texture_layout,
            self.sprite_views,
            &self.transport_sampler,
            None,
            [pixels.width, pixels.height],
            &pixels.rgba,
        );
        self.controls.entry(id).or_default().insert(control_texture::Raster { ui: ui.clone(), color, texture, size }, pin);
    }

    fn render_scene(
        &mut self,
        scene: &Scene,
        view: &View,
        selected: Option<Uuid>,
        mode: RenderMode<'_>,
    ) -> Result<(), String> {
        let (game, quad_slot, retain_matching_pixels) = match mode {
            RenderMode::Game { quad_slot, retain_matching_pixels } => (true, quad_slot, retain_matching_pixels),
            RenderMode::Editor { .. } => (false, None, false),
        };
        #[cfg(not(target_arch = "wasm32"))]
        let visible_tiles = self.prepare_streamed_tiles(scene, view)?;
        #[cfg(target_arch = "wasm32")]
        let visible_tiles: Option<Vec<bool>> = None;
        self.prepare_materials(scene, view);
        self.draw.clear();
        if game && view.grid {
            self.grid(view);
            self.draw.batch(0, DrawStyle::default());
        }
        for (layer_index, layer) in scene.layers.iter().enumerate().filter(|(_, l)| l.visible) {
            for (_, tile) in scene.tiles.iter().enumerate().filter(|(index, tile)| {
                tile.layer == layer.id
                    && visible_tiles.as_ref().is_none_or(|visible| visible[*index])
            }) {
                let start = self.draw.quads.len() as u32;
                quad(
                    &mut self.draw.quads,
                    layer.corners_for_view(tile.cell, layer_index, view.mode == "2d"),
                    Mat4::IDENTITY,
                    layer.color(tile.texture),
                );
                let info = tile.texture.and_then(|id| self.texture_info(id));
                draw_list::map_texture(
                    &mut self.draw.quads[start as usize..],
                    tile.region,
                    info,
                    scene.smooth_sprites,
                )?;
                if let Some(albedo) = layer.grid.and_then(|g| g.bounce_albedo) {
                    for quad in &mut self.draw.quads[start as usize..] {
                        quad.bounce_albedo = albedo;
                    }
                }
                self.draw.batch(
                    start,
                    DrawStyle {
                        texture: tile.texture.map(|id| draw_list::asset_source(id, info)),
                        ..Default::default()
                    },
                );
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let (Some(stream), Some(visible)) = (&mut self.tile_stream, visible_tiles) {
            stream.recycle_visibility(visible);
        }
        self.transforms.update(scene);
        if view.mode == "2d" {
            self.transforms.apply_draw_layers(scene);
        }
        self.controls.retain(|id, entry| entry.is_resident() || self.transforms.contains(id));
        let projection = view.matrix(self.config.width as f32 / self.config.height as f32);
        self.draw.sort(scene, &self.transforms, mode, selected);
        let mut flags = if game {
            scene.graphics
        } else {
            Default::default()
        };
        if view.mode != "2d" {
            flags.gi = false;
            flags.ao = false;
        }
        #[cfg(not(feature = "post-fx"))]
        {
            flags.bloom = false;
            flags.aa = false;
        }
        #[cfg(feature = "post-fx")]
        let custom_passes: &[_] = if game && self.material_programs_enabled {
            &scene.post_process
        } else {
            &[]
        };
        #[cfg(feature = "post-fx")]
        let filter = flags.bloom || flags.aa || !custom_passes.is_empty();
        #[cfg(not(feature = "post-fx"))]
        let filter = false;
        #[cfg(feature = "post-fx")]
        if filter && self.filters.is_none() {
            self.filters = Some(filters::Filters::new(
                &self.device,
                &self.config,
                &self.texture_layout,
            ));
        }
        #[cfg(feature = "post-fx")]
        if !custom_passes.is_empty() {
            self.filters.as_mut().unwrap().prepare_authored(&self.device, custom_passes);
        }
        let transport = flags.gi || flags.ao;
        let wall_count = if transport || scene.entities.iter().any(|e| e.light.is_some()) {
            self.occluders
                .update(scene, &self.silhouettes, |i| self.transforms.at(i))
        } else {
            0
        };
        let walls = &self.occluders.walls[..wall_count];
        let light_count = crate::effects::light_maps_into(
            scene,
            |i| self.transforms.at(i),
            walls,
            &mut self.light_maps,
        );
        let lights = &self.light_maps[..light_count];
        if transport {
            #[cfg(test)]
            let rows = self.transport_rows;
            #[cfg(not(test))]
            let rows = transport::AUTHORED_ROWS;
            let (w, h, map) = self.transport_scratch.gather(
                view,
                self.config.width as f32 / self.config.height as f32,
                rows,
                flags,
                walls,
                lights,
            );
            if self
                .transport
                .as_ref()
                .is_none_or(|t| t.dimensions() != (w, h))
            {
                self.last_transport.clear();
                self.transport = Some(filters::Target::new(
                    &self.device,
                    &self.texture_layout,
                    &self.transport_sampler,
                    w,
                    h,
                    wgpu::TextureFormat::Rgba8Unorm,
                ));
            }
            if self.last_transport != map {
                self.transport.as_ref().unwrap().write(&self.queue, map);
                self.last_transport.clear();
                self.last_transport.extend_from_slice(map);
            }
        }
        let hud = game
            || scene.entities.iter().any(|e| {
                e.ui.as_ref()
                    .is_some_and(|u| u.toggle_effect.is_some() || u.kind == crate::UiKind::Panel)
            });
        let mut params = [[0f32; 4]; 13];
        params[12][0] = u8::from(scene.monochrome_materials) as f32;
        if flags.gi || flags.ao {
            params[12][2] = 1. / self.config.width as f32;
            params[12][3] = 1. / self.config.height as f32;
        }
        for (i, light) in lights.iter().take(4).enumerate() {
            params[i * 3] = [light.center.x, light.center.y, light.radius, -1.];
            params[i * 3 + 2] = light.color;
            if let Some((axis, spread)) = light.cone {
                params[i * 3] = [light.center.x, light.center.y, light.radius, 1.];
                params[i * 3 + 1] = [axis.x, axis.y, spread, 0.];
                params[i * 3 + 2] = light.color;
                params[12][1] = 1.;
            }
        }
        if self.last_lamps != Some(params) {
            self.queue
                .write_buffer(&self.lamp_data, 0, bytemuck::cast_slice(&params));
            self.last_lamps = Some(params);
        }
        let pass = draw_list::EntityPass {
            game,
            selected,
            two_dimensional: view.mode == "2d",
            projection,
            light_count,
        };
        // The list and transforms leave `self` while the entity pass borrows the renderer's resources.
        let mut list = std::mem::take(&mut self.draw);
        let transforms = std::mem::take(&mut self.transforms);
        let built = list.entities(scene, &transforms, self, &pass);
        self.transforms = transforms;
        self.draw = list;
        let has_hud_draws = built?;
        let scan = game && scene.entities.iter().any(|entity| entity.scanlines);
        let grain = game && scene.entities.iter().any(|entity| entity.film_grain);
        let solid_eligible = self.solid_rasterizer_verified
            && self.surface.is_some()
            && game
            && view.mode == "2d"
            && !view.grid
            && !has_hud_draws
            && light_count == 0
            && flags.disabled()
            && scene.post_process.is_empty()
            && !scene.monochrome_materials
            && !scan
            && !grain;
        let solid_frame = solid_eligible.then(|| {
            solid_frame::SolidFrame::new(&self.draw, projection, self.config.width, self.config.height)
        }).flatten();
        if retain_matching_pixels
            && self.can_reuse_frame(scene)
            && solid_frame.is_some()
            && solid_frame == self.presented_solid_frame
        {
            self.retained_solid_frames = self.retained_solid_frames.saturating_add(1);
            return Ok(());
        }
        #[cfg(all(feature = "zero-alloc", target_os = "macos"))]
        let metal_geometry = if solid_eligible && solid_frame.is_none() {
            solid_frame::metal_geometry(&self.draw, projection)
        } else {
            None
        };
        // A blend mode the loaded game did not declare (an editor scene) is built here.
        for (_, style) in &self.draw.batches {
            let pipelines = match style.material {
                Some(slot) => match &mut self.material_pipelines[slot].pipeline {
                    Ok(pipelines) => pipelines,
                    Err(_) => &mut self.sprites,
                },
                None => &mut self.sprites,
            };
            pipelines.ensure(
                &self.device,
                &self.primitive_layout,
                self.config.format,
                blend_bit(style.blend),
            );
        }
        let quads = self.draw.quads.len() as u32;
        let camera = view
            .matrix(self.config.width as f32 / self.config.height as f32)
            .to_cols_array();
        if self.last_camera != Some(camera) {
            self.queue
                .write_buffer(&self.camera, 0, bytemuck::cast_slice(&camera));
            self.last_camera = Some(camera);
        }
        if !self.draw.quads.is_empty() {
            self.prepare_quads(self.draw.quads.len(), true)?;
        }
        let quad_buffer = if quad_slot == Some(1) {
            self.alternate_quads.as_ref().expect("second instance buffer")
        } else {
            &self.quads
        };
        if !self.draw.quads.is_empty() {
            let current: &[u8] = bytemuck::cast_slice(&self.draw.quads);
            let uploaded: &[u8] = bytemuck::cast_slice(&self.uploaded_quads);
            if quad_slot.is_some() {
                #[cfg(feature = "zero-alloc")]
                if !self.queue.try_write_idle_buffer(quad_buffer, current) {
                    for (index, chunk) in current.chunks(UPLOAD_CHUNK).enumerate() {
                        self.queue.write_buffer(quad_buffer, (index * UPLOAD_CHUNK) as u64, chunk);
                    }
                }
                self.uploaded_quads.clear();
            } else if uploaded.get(..current.len()) != Some(current) {
                // Writes of at most 1 MiB come from the reserved upload pool; a larger one
                // would allocate a staging buffer every frame.
                for (index, chunk) in current.chunks(UPLOAD_CHUNK).enumerate() {
                    self.queue.write_buffer(&self.quads, (index * UPLOAD_CHUNK) as u64, chunk);
                }
                std::mem::swap(&mut self.uploaded_quads, &mut self.draw.quads);
            }
        }
        let batches = &self.draw.batches;
        let reflect = batches
            .iter()
            .any(|(_, style)| style.texture == Some(TextureSource::Reflection));
        let stats = FrameStats {
            world_draws: draw_list::world_batches(batches, false, hud).count() as u32,
            reflection_draws: if reflect {
                draw_list::world_batches(batches, true, hud).count() as u32
            } else {
                0
            },
            hud_draws: if hud && has_hud_draws {
                draw_list::hud_batches(batches).count() as u32
            } else {
                0
            },
            quads,
        };
        let frame = if let Some(surface) = &self.surface {
            self.surface_image_valid = false;
            let Some(frame) = self.acquire(surface)? else { return Ok(()) };
            Some(frame)
        } else {
            None
        };
        // A frame the surface could not provide records nothing, so it keeps the previous counts.
        self.frame_stats = stats;
        let output = frame
            .as_ref()
            .map(|f| &f.texture)
            .or(self.offscreen.as_ref())
            .unwrap();
        if !reflect {
            self.world_draws[1].clear();
        }
        if !hud || !has_hud_draws {
            self.hud_draws.clear();
        }
        if reflect && self.reflection.is_none() {
            self.reflection = Some(reflection::Reflection::new(
                &self.device,
                &self.config,
                &self.texture_layout,
            ));
        }
        let surface_view = frame.as_ref().filter(|_| self.frame_image.is_none())
            .map(|frame| {
                #[cfg(feature = "zero-alloc")]
                if cfg!(target_os = "macos") && self.adapter_backend == wgpu::Backend::Metal {
                    return frame.color_attachment();
                }
                frame.texture.create_view(&Default::default())
            });
        let target = self.frame_image.as_ref().map(|image| &image.view)
            .or(surface_view.as_ref())
            .or(self.offscreen_view.as_ref())
            .unwrap();
        let mut encoder = self.frame_encoder("MIR frame");
        let clear = wgpu::Color {
            r: if scene.monochrome_materials { 0.032 } else { 0.026 },
            g: 0.032,
            b: if scene.monochrome_materials { 0.032 } else { 0.045 },
            a: 1.,
        };
        #[cfg(all(feature = "zero-alloc", target_os = "macos"))]
        if self.frame_image.is_none() && let Some(acquired) = frame.as_ref() {
            let recorded = if let Some(solid) = solid_frame.as_ref() {
                let (rects, count) = solid.metal_rects(self.config.width, self.config.height);
                encoder.try_draw_solid_surface(acquired, clear, Mat4::IDENTITY.to_cols_array_2d(), &rects[..count])
            } else if let Some((rects, count)) = metal_geometry {
                let recorded = encoder.try_draw_solid_surface(acquired, clear, projection.to_cols_array_2d(), &rects[..count]);
                if recorded {
                    self.metal4_uncertain_coverage_frames += 1;
                }
                recorded
            } else {
                false
            };
            if recorded {
                let submission = self.submit_frame(encoder);
                if let Some(path) = self.capture_path.take() {
                    self.save_png(output, &path)?;
                }
                self.finish_frame(frame, submission)?;
                self.presented_solid_frame = solid_frame;
                return Ok(());
            }
        }
        let transport_group = self
            .transport
            .as_ref()
            .map_or(&self.white.bind_group, |field| &field.group);
        #[cfg(feature = "post-fx")]
        let emission = if flags.bloom {
            Some(self.filters.as_mut().unwrap().emission_target(&self.device))
        } else {
            None
        };
        #[cfg(not(feature = "post-fx"))]
        let emission: Option<wgpu::TextureView> = None;
        #[cfg(feature = "post-fx")]
        let scene_target = if filter {
            &self.filters.as_ref().unwrap().scene.view
        } else {
            target
        };
        #[cfg(not(feature = "post-fx"))]
        let scene_target = target;
        let has_controls = hud && has_hud_draws;
        let hud_depth_reset = self.hud_depth_reset.as_ref().filter(|_| {
            game && has_controls && !scan && !grain && !filter
        });
        #[cfg(not(target_arch = "wasm32"))]
        let hud_depth_reset = hud_depth_reset.filter(|_| self.viewport_timer.is_none());
        if has_controls {
            let pipeline = if game {
                &self.game_hud_pipeline
            } else {
                self.sprites.color[0].as_ref().unwrap()
            };
            for (range, style) in draw_list::hud_batches(&self.draw.batches) {
                let group = match &style.texture {
                    Some(TextureSource::DebugWire) => &self.white.bind_group,
                    Some(TextureSource::Control(id)) => &self.controls[id].active().bind_group,
                    _ => continue,
                };
                self.hud_draws.push(pipeline, group, range.clone());
            }
            self.hud_draws.prepare(&self.device, draw_bundle::Bindings {
                camera: self.bind_group.clone(),
                lighting: (!game).then(|| (self.lamp_group.clone(), transport_group.clone())),
                quads: quad_buffer.clone(),
                format: self.config.format,
                emission: false,
            }, self.bundle_compilation);
        }
        for reflect_pass in [true, false] {
            if reflect_pass && !reflect {
                continue;
            }
            let color = if reflect_pass {
                &self.reflection.as_ref().unwrap().levels[0].0
            } else {
                scene_target
            };
            let mask = emission.as_ref().filter(|_| !reflect_pass);
            let attachments = [
                Some(wgpu::RenderPassColorAttachment {
                    view: color,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(clear),
                        store: wgpu::StoreOp::Store,
                    },
                }),
                mask.map(|view| wgpu::RenderPassColorAttachment {
                    view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                }),
            ];
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some(if reflect_pass {
                    "Water reflection source"
                } else {
                    "MIR viewport"
                }),
                color_attachments: &attachments[..if mask.is_some() { 2 } else { 1 }],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &self.depth,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(1.),
                        store: if !reflect_pass && hud_depth_reset.is_some() {
                            wgpu::StoreOp::Discard
                        } else {
                            wgpu::StoreOp::Store
                        },
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: {
                    #[cfg(not(target_arch = "wasm32"))]
                    {
                        self.viewport_timer
                            .as_ref()
                            .filter(|_| !reflect_pass)
                            .map(timing::ViewportTimer::writes)
                    }
                    #[cfg(target_arch = "wasm32")]
                    None
                },
                occlusion_query_set: None,
            });
            let draws = &mut self.world_draws[usize::from(reflect_pass)];
            for (range, style) in draw_list::world_batches(&self.draw.batches, reflect_pass, hud) {
                let group = match &style.texture {
                    Some(TextureSource::DebugWire) => unreachable!("debug wires draw in the controls pass"),
                    Some(TextureSource::LightDepth) => &self.white.bind_group,
                    Some(TextureSource::Reflection) if reflect_pass => {
                        draws.push(&self.water_capture_mask, &self.white.bind_group, range.clone());
                        continue;
                    }
                    Some(TextureSource::Reflection) => &self.reflection.as_ref().unwrap().sampled,
                    Some(TextureSource::Control(id)) => &self.controls[id].active().bind_group,
                    Some(TextureSource::Page(page)) => {
                        let texture = &self.pages[*page as usize];
                        if scene.smooth_sprites {
                            texture.smooth_bind_group.as_ref().unwrap_or(&texture.bind_group)
                        } else {
                            &texture.bind_group
                        }
                    }
                    Some(TextureSource::Asset(id)) => {
                        let texture = self.textures.get(id).unwrap_or(&self.white);
                        if scene.smooth_sprites {
                            texture.smooth_bind_group.as_ref().unwrap_or(&texture.bind_group)
                        } else {
                            &texture.bind_group
                        }
                    }
                    Some(TextureSource::Mapped(base, map)) =>
                        &self.material_maps[&(*base, *map, scene.smooth_sprites)],
                    None => &self.white.bind_group,
                };
                let direct = style.texture == Some(TextureSource::LightDepth);
                let custom = style
                    .material
                    .and_then(|slot| self.material_pipelines[slot].pipeline.as_ref().ok());
                let mode = style.blend as usize;
                let built = "blend pipelines are built after the entity pass";
                let pipeline = if direct {
                        &self.direct_light
                    } else {
                        custom.unwrap_or(&self.sprites).color[mode].as_ref().expect(built)
                    };
                #[cfg(feature = "post-fx")]
                let pipeline = if mask.is_none() {
                        pipeline
                    } else if direct {
                        &self.emissive_light
                    } else {
                        custom.unwrap_or(&self.sprites).bloom[mode].as_ref().expect(built)
                    };
                draws.push(pipeline, group, range.clone());
            }
            draws.prepare(&self.device, draw_bundle::Bindings {
                camera: self.bind_group.clone(),
                lighting: Some((self.lamp_group.clone(), transport_group.clone())),
                quads: quad_buffer.clone(),
                format: self.config.format,
                emission: mask.is_some(),
            }, self.bundle_compilation);
            draws.draw(&mut pass);
            if !reflect_pass && let Some(reset) = hud_depth_reset {
                // Preserve the independent HUD depth test without another Metal pass.
                pass.set_pipeline(reset);
                pass.draw(0..3, 0..1);
                self.hud_draws.draw(&mut pass);
            }
            drop(pass);
            if reflect_pass {
                self.reflection.as_ref().unwrap().filter(&mut encoder);
            }
        }
        #[cfg(feature = "post-fx")]
        if filter {
            self.filters
                .as_mut()
                .unwrap()
                .apply(&self.device, &mut encoder, target, flags, custom_passes);
        }
        if scan || grain {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("Post-process scanlines"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            if scan {
                pass.set_pipeline(&self.post);
                pass.draw(0..3, 0..1);
            }
            if grain {
                pass.set_pipeline(&self.grain);
                let seed = (self.presented_frames.saturating_add(self.retained_solid_frames) % 65521) as u32;
                pass.draw(0..3, seed..seed + 1);
            }
        }
        if has_controls && hud_depth_reset.is_none() {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("Game controls"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &self.depth,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(1.),
                        store: wgpu::StoreOp::Discard,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            self.hud_draws.draw(&mut pass);
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(timer) = &self.viewport_timer {
            timer.resolve(&mut encoder);
        }
        if let Some(image) = &self.frame_image {
            image.copy_to(&mut encoder, output);
        }
        let submission = self.submit_frame(encoder);
        if let Some(path) = self.capture_path.take() {
            self.save_png(output, &path)?;
        }
        self.finish_frame(frame, submission)?;
        self.presented_solid_frame = solid_frame;
        Ok(())
    }
    fn read_pixels(&self, texture: &wgpu::Texture, output_bgra: bool) -> Result<Vec<u8>, String> {
        use wgpu::TextureFormat::*;
        let bgra = match self.config.format {
            Bgra8Unorm | Bgra8UnormSrgb => true,
            Rgba8Unorm | Rgba8UnormSrgb => false,
            _ => return Err("Unsupported screenshot format".into()),
        };
        if !self.config.usage.contains(wgpu::TextureUsages::COPY_SRC) {
            return Err("Surface does not support frame capture".into());
        }
        let (w, h) = (self.config.width, self.config.height);
        let stride = (w * 4).div_ceil(256) * 256;
        let size = u64::from(stride) * u64::from(h);
        let mut staging = self
            .readback
            .lock()
            .map_err(|_| "Frame capture interrupted")?;
        if staging.as_ref().is_none_or(|buffer| buffer.size() != size) {
            *staging = Some(self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("Frame capture"),
                size,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            }));
        }
        let buffer = staging.as_ref().unwrap();
        let mut enc = self.device.create_command_encoder(&Default::default());
        enc.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride),
                    rows_per_image: Some(h),
                },
            },
            texture.size(),
        );
        self.queue.submit(Some(enc.finish()));
        let slice = buffer.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        let _ = self.device.poll(wgpu::Maintain::Wait);
        rx.recv()
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for row in slice.get_mapped_range().chunks_exact(stride as usize) {
            rgba.extend_from_slice(&row[..(w * 4) as usize]);
        }
        buffer.unmap();
        if bgra != output_bgra {
            for pixel in rgba.chunks_exact_mut(4) {
                pixel.swap(0, 2);
            }
        }
        Ok(rgba)
    }
    fn grid(&mut self, view: &View) {
        let extent = 30.;
        let width = 0.008;
        for i in -30..=30 {
            let x = i as f32;
            let color = if i == 0 {
                [0.18, 0.35, 0.3, 1.]
            } else {
                [0.07, 0.085, 0.11, 1.]
            };
            if view.mode == "3d" {
                quad(
                    &mut self.draw.quads,
                    [
                        [x - width, 0., -extent],
                        [x + width, 0., -extent],
                        [x + width, 0., extent],
                        [x - width, 0., extent],
                    ],
                    Mat4::IDENTITY,
                    color,
                );
                quad(
                    &mut self.draw.quads,
                    [
                        [-extent, 0., x - width],
                        [extent, 0., x - width],
                        [extent, 0., x + width],
                        [-extent, 0., x + width],
                    ],
                    Mat4::IDENTITY,
                    color,
                );
            } else {
                quad(
                    &mut self.draw.quads,
                    [
                        [x - width, -extent, -0.1],
                        [x + width, -extent, -0.1],
                        [x + width, extent, -0.1],
                        [x - width, extent, -0.1],
                    ],
                    Mat4::IDENTITY,
                    color,
                );
                quad(
                    &mut self.draw.quads,
                    [
                        [-extent, x - width, -0.1],
                        [extent, x - width, -0.1],
                        [extent, x + width, -0.1],
                        [-extent, x + width, -0.1],
                    ],
                    Mat4::IDENTITY,
                    color,
                );
            }
        }
    }
}
impl draw_list::Resources for Renderer {
    fn texture(&self, id: Uuid) -> Option<draw_list::TextureInfo> {
        self.texture_info(id)
    }
    fn mapped(&self, base: Option<Uuid>, map: Uuid, smooth: bool) -> bool {
        self.material_maps.contains_key(&(base, map, smooth))
    }
    fn material_slot(&self, program: &crate::material::MaterialProgram) -> Option<usize> {
        if !self.material_programs_enabled {
            return None;
        }
        self.material_pipelines
            .binary_search_by(|slot| slot.program.cmp(program))
            .ok()
    }
    fn prepare_control(&mut self, id: Uuid, ui: &crate::UiControl, color: [f32; 4], clip: Mat4) {
        let size = self.control_size(ui, clip);
        self.prepare_control_texture(id, ui, color, size);
    }
    fn lights(&mut self, list: &mut DrawList, count: usize) {
        self.draw_lights(list, count);
    }
}

fn quad(out: &mut Vec<Quad>, corners: [[f32; 3]; 4], matrix: Mat4, color: [f32; 4]) {
    out.push(Quad {
        corners: corners.map(|corner| matrix.transform_point3(Vec3::from(corner)).to_array()),
        color,
        disc: 0.,
        emission: 0.,
        receives_light: 1.,
        surface: [0.; 4],
        protected_uv: [0.; 4],
        sheet: [0; 4],
        image_uv: [-1.; 4],
        local: [-1.; 4],
        bounce_albedo: [color[0], color[1], color[2]],
        uv: [0., 0., 1., 1.],
    });
}

/// Mean, nearest-rank P99 and maximum RGB error over all channels of two RGBA frames.
#[cfg(all(test, not(target_arch = "wasm32")))]
pub(crate) fn rgb_error(reference: &[u8], candidate: &[u8]) -> (f64, usize, usize) {
    assert_eq!(reference.len(), candidate.len());
    assert!(!reference.is_empty() && reference.len().is_multiple_of(4));
    let mut histogram = [0usize; 256];
    for (a, b) in reference.chunks_exact(4).zip(candidate.chunks_exact(4)) {
        assert_eq!(a[3], b[3], "output alpha");
        for channel in 0..3 {
            histogram[usize::from(a[channel].abs_diff(b[channel]))] += 1;
        }
    }
    let channels = reference.len() / 4 * 3;
    let mean = histogram
        .iter()
        .enumerate()
        .map(|(delta, count)| delta * count)
        .sum::<usize>() as f64
        / channels as f64;
    let mut samples = 0;
    let p99 = histogram
        .iter()
        .position(|count| {
            samples += count;
            samples >= (channels * 99).div_ceil(100)
        })
        .unwrap();
    (
        mean,
        p99,
        histogram.iter().rposition(|count| *count > 0).unwrap(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sprite_textures_only_request_supported_view_formats() {
        use wgpu::DownlevelFlags as Flags;
        let single = SpriteViews::for_adapter(Flags::all() - Flags::VIEW_FORMATS);
        assert_eq!(single, SpriteViews::SrgbOnly);
        assert!(single.formats().is_empty());

        let dual = SpriteViews::for_adapter(Flags::VIEW_FORMATS);
        assert_eq!(dual, SpriteViews::SrgbAndLinear);
        assert_eq!(dual.formats(), &[wgpu::TextureFormat::Rgba8Unorm]);
    }

    #[test]
    #[ignore = "requires a native GPU adapter"]
    fn material_parameters_use_raw_bytes_before_filtering_the_same_sprite_png() {
        use crate::authoring::{Material2D, Shader2D};
        let mut gpu = pollster::block_on(Renderer::offscreen(129, 129)).unwrap();
        let id = Uuid::new_v4();
        // Red is a constant sRGB colour. Blue controls emission as a raw UNORM value.
        let png = crate::texture::encode_png(&crate::texture::DecodedTexture {
            width: 2,
            height: 2,
            rgba: vec![128, 0, 128, 255, 128, 0, 0, 255, 128, 0, 0, 255, 128, 0, 255, 255],
        }).unwrap();
        gpu.set_texture(id, &png).unwrap();
        let mut scene = crate::Project::new("Parameters".into(), "empty").unwrap().scene;
        let mut sprite = crate::Entity::sprite("Surface", [0.; 3], [1.; 3], [1.; 4]);
        sprite.visual.as_mut().unwrap().texture = Some(id);
        scene.entities.push(sprite);
        let view = View { center: [0.; 3], zoom: 1., grid: false, ..Default::default() };
        let mut red = |smooth, parameter_map, emission, x: usize| {
            scene.smooth_sprites = smooth;
            scene.entities[0].visual.as_mut().unwrap().material = Some(Material2D {
                shader: Shader2D::Unlit,
                emission,
                parameter_map,
                ..Default::default()
            });
            gpu.render(&scene, &view, None).unwrap();
            gpu.pixels().unwrap()[(x * 129 + x) * 4]
        };
        // The centre pixel is exactly between the four texels.
        for (smooth, x, value) in [(false, 48, 128.), (true, 64, (128. + 255.) / 4.)] {
            let base = red(smooth, None, 0., x);
            let reference = red(smooth, None, value / 255., x);
            let mapped = red(smooth, Some(id), 1., x);
            assert!(base.abs_diff(128) <= 1 && reference > base + 10, "{base}, {reference}");
            assert!(mapped.abs_diff(reference) <= 1, "smooth={smooth}: {mapped} vs {reference}");
        }
        assert_eq!(gpu.gpu_textures(), 1);
        assert_eq!(gpu.gpu_pixels(), 4);
    }

    #[test]
    #[cfg(all(feature = "post-fx", not(target_arch = "wasm32")))]
    #[ignore = "requires a native GPU adapter"]
    fn shared_wgsl_material_feeds_authored_passes_in_order() {
        use crate::{
            Entity, Project,
            authoring::{Material2D, Shader2D},
            material::{MaterialAsset, MaterialProgram, PostEffect},
            package::GamePackage,
            runtime::Runtime,
        };
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        let mut project = Project::new("Post pass fixture".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let parameter_map = Uuid::new_v4();
        let mut png = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png, 1, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.write_header().unwrap().write_image_data(&[255, 255, 0, 255]).unwrap();
        }
        project.textures.insert(parameter_map, crate::texture::TextureAsset::from_png("Parameters".into(), &png).unwrap());
        let id = Uuid::new_v4();
        project.settings.materials.insert(id, MaterialAsset {
            name: "Red".into(),
            surface: Material2D {
                shader: Shader2D::Unlit,
                emission: 1.,
                parameter_map: Some(parameter_map),
                ..Default::default()
            },
            texture: None,
            graph: None,
            program: Some(MaterialProgram::Wgsl {
                source: "fn user_material(rgb: vec3<f32>, uv: vec2<f32>) -> vec3<f32> {
                    return vec3<f32>(0.32, 0.0, 0.0);
                }".into(),
            }),
        });
        let mut sprite = Entity::sprite("Surface", [0.; 3], [5., 5., 1.], [1.; 4]);
        sprite.visual.as_mut().unwrap().material_asset = Some(id);
        project.scene.entities.push(sprite);
        project.scene.post_process = vec![
            PostEffect::Invert,
            PostEffect::Wgsl {
                source: "fn post_effect(rgba: vec4<f32>, uv: vec2<f32>) -> vec4<f32> {
                    return vec4<f32>(0.0, rgba.g, 0.0, 1.0);
                }".into(),
            },
        ];
        let mut game = GamePackage::new(project);
        game.textures.insert(parameter_map, STANDARD.encode(png));
        let runtime = Runtime::new(&game.project).unwrap();
        let mut renderer = pollster::block_on(Renderer::offscreen(64, 64)).unwrap();
        renderer.load_textures(&game).unwrap();
        let view = View::default();
        let mut scene = runtime.presentation_snapshot_for(&view);
        renderer.render(&scene, &view, None).unwrap();
        assert!(renderer.material_fallbacks().next().is_none());
        let pixels = renderer.pixels().unwrap();
        let center = (32 * 64 + 32) * 4;
        let [r, g, b, _]: [u8; 4] = pixels[center..center + 4].try_into().unwrap();
        assert!(r < 5 && g > 245 && b < 5, "expected green, got {r}, {g}, {b}");
        scene.post_process.clear();
        renderer.render(&scene, &view, None).unwrap();
        let mapped = renderer.pixels().unwrap()[center];
        scene.entities[0].visual.as_mut().unwrap().material.as_mut().unwrap().parameter_map = None;
        renderer.render(&scene, &view, None).unwrap();
        let unmapped = renderer.pixels().unwrap()[center];
        assert!(unmapped > mapped + 20, "mapped {mapped}, unmapped {unmapped}");
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    #[ignore = "requires a native GPU adapter"]
    fn packaged_rendering_reserves_each_prefab_and_pooled_composition_row() {
        use crate::{
            Entity, Prefab, Project,
            package::GamePackage,
            runtime::{PresentationFrame, Runtime},
        };

        let mut renderer = pollster::block_on(Renderer::offscreen(64, 64)).unwrap();
        // The fixed allowance alone could cover the entire smaller package.
        // Load it first so it cannot inherit capacity from the larger pool.
        let fixed = Renderer::EXTRA_DRAW_SLOTS;
        let mut check = |project: Project, expected: usize| {
            let game = GamePackage::new(project);
            game.validate().unwrap();
            renderer.load_textures(&game).unwrap();
            let runtime = Runtime::new(&game.project).unwrap();
            let mut frame = PresentationFrame::default();
            let prepared = frame.update(&runtime, &View::default()).entities.len();
            assert_eq!(prepared, expected);
            for (buffer, capacity) in [
                ("order", renderer.draw.order.capacity()),
                ("keys", renderer.draw.keys.capacity()),
                ("batches", renderer.draw.batches.capacity()),
            ] {
                assert!(
                    capacity >= fixed + prepared,
                    "{buffer}: reserved {capacity} slots for {prepared} entities plus {fixed} fixed"
                );
            }
        };

        let mut project = Project::new("Spawn rendering".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let mut root = Entity::sprite("Bullet", [0.; 3], [1.; 3], [1.; 4]);
        root.group = false;
        let mut trail = Entity::sprite("Trail", [0.; 3], [1.; 3], [1.; 4]);
        trail.parent = Some(root.id);
        let id = uuid::Uuid::from_u128(0xb011e7);
        project.prefabs.insert(
            id,
            Prefab {
                id,
                name: "Bullet".into(),
                max_instances: 200,
                entities: vec![root, trail],
            },
        );
        project.scene.entities.push(Entity::sprite("Gun", [0.; 3], [1.; 3], [1.; 4]));
        check(project, 1 + 200 * 2);

        let mut project = Project::new("Composition rendering".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let mut root = Entity::empty("Assembly", [0.; 3]);
        root.group = true;
        root.gameplay.spawn_capacity = 112;
        let mut parent = root.id;
        project.scene.entities.push(root);
        for index in 0..32 {
            let mut part = Entity::sprite(&format!("Part {index}"), [0.; 3], [1.; 3], [1.; 4]);
            part.parent = Some(parent);
            parent = part.id;
            project.scene.entities.push(part);
        }
        let mut sprite = Entity::sprite("Standalone", [0.; 3], [1.; 3], [1.; 4]);
        sprite.gameplay.spawn_capacity = 4;
        project.scene.entities.push(sprite);
        check(project, 33 + 1 + 112 * 33 + 4);
    }

    #[test]
    fn player_profiles_validate_their_wgsl_entry_points() {
        use wgpu::naga::{
            front::wgsl,
            valid::{Capabilities, ValidationFlags, Validator},
        };

        let check = |source: &str, expected: &[&str]| {
            let module = wgsl::parse_str(source).unwrap();
            Validator::new(ValidationFlags::all(), Capabilities::default())
                .validate(&module)
                .unwrap();
            let names: Vec<_> = module
                .entry_points
                .iter()
                .map(|ep| ep.name.as_str())
                .collect();
            assert_eq!(names, expected);
        };
        for views in [SpriteViews::SrgbAndLinear, SpriteViews::SrgbOnly] {
            check(
                &format!("{DEFAULT_MATERIAL}{SHADER}{}", views.parameter_shader()),
                &["vs_main", "fs_water_mask", "fs_main", "fs_premultiplied", "fs_game_hud"],
            );
        }
        check(reflection::DOWNSAMPLE_SHADER, &["vs", "downsample"]);
        #[cfg(not(target_arch = "wasm32"))]
        {
            let custom = material_shader(
                "a add u v\nbb min a 0.8\nc max r g\nd abs -0.4\ne step d bb\nf mix c e 0.3\ngg sub 0.4 0.9\nh mul gg f\nout f b h",
            ).unwrap();
            let module = wgsl::parse_str(&custom).unwrap();
            Validator::new(ValidationFlags::all(), Capabilities::default())
                .validate(&module)
                .unwrap();
        }
        #[cfg(feature = "post-fx")]
        {
            check(
                &primitive_source(DEFAULT_MATERIAL, SpriteViews::SrgbAndLinear),
                &[
                    "vs_main",
                    "fs_water_mask",
                    "fs_main",
                    "fs_premultiplied",
                    "fs_game_hud",
                    "fs_lit",
                    "fs_lit_multiply",
                    "fs_lit_screen",
                ],
            );
            check(
                filters::POST_SHADER,
                &[
                    "vs",
                    "extract",
                    "horizontal",
                    "vertical",
                    "composite",
                    "fxaa",
                ],
            );
        }
    }

    #[test]
    #[ignore = "requires a native GPU adapter"]
    fn game_control_composition_and_texture_reuse() {
        use crate::{Entity, Project, UiKind};

        let mut scene = Project::new("Game controls".into(), "empty").unwrap().scene;
        let mut button = Entity::ui_control(UiKind::Button, [0.; 3]);
        let id = button.id;
        button.ui.as_mut().unwrap().caption = "Play".into();
        let mut caption_back = Entity::ui_control(UiKind::Button, [0., 1., 0.]);
        caption_back.ui.as_mut().unwrap().caption.clear();
        let mut caption = Entity::ui_control(UiKind::Label, [0., 1., 0.01]);
        caption.ui.as_mut().unwrap().caption = "Harbour reached".into();
        caption.visual.as_mut().unwrap().color = [1., 0., 1., 1.];
        let world = Entity::sprite(
            "World",
            [0., 0., 0.5],
            [12., 8., 1.],
            [0.12, 0.28, 0.6, 1.],
        );
        scene.entities.extend([button, caption, world, caption_back]);
        let mut gpu = pollster::block_on(Renderer::offscreen(192, 108)).unwrap();
        let view = View {
            zoom: 2.,
            grid: false,
            ..Default::default()
        };
        let interior = |pixels: &[u8]| {
            (48..60)
                .flat_map(|y| &pixels[(y * 192 + 80) * 4..(y * 192 + 112) * 4])
                .copied()
                .collect::<Vec<_>>()
        };
        let caption_area = |pixels: &[u8]| {
            (20..34)
                .flat_map(|y| &pixels[(y * 192 + 62) * 4..(y * 192 + 130) * 4])
                .copied()
                .collect::<Vec<_>>()
        };
        gpu.render(&scene, &view, None).unwrap();
        let frame = gpu.pixels().unwrap();
        gpu.create_frame_image();
        gpu.render(&scene, &view, None).unwrap();
        assert_eq!(frame, gpu.pixels().unwrap(), "The presentation copy changed the composited image");
        let clean = interior(&frame);
        let clean_caption = caption_area(&frame);
        assert!(
            clean_caption.chunks_exact(4).any(|p| p[0] > 128 && p[2] > 128 && p[1] < 110),
            "the HUD caption has no visible ink"
        );
        let original = gpu.controls[&id].active().bind_group.clone();

        let assert_hud = |rendered: &[u8]| {
            assert_eq!(interior(rendered), clean);
            assert_eq!(caption_area(rendered), clean_caption);
            assert_ne!(rendered, frame, "the effect should still change the world");
        };
        for (grain, scanlines, monochrome) in [
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ] {
            scene.entities[2].film_grain = grain;
            scene.entities[2].scanlines = scanlines;
            scene.monochrome_materials = monochrome;
            gpu.render(&scene, &view, None).unwrap();
            assert_hud(&gpu.pixels().unwrap());
        }
        scene.entities[2].film_grain = true;
        scene.entities[2].scanlines = true;
        scene.graphics = crate::effects::Graphics2D {
            gi: true,
            ao: true,
            bloom: true,
            aa: true,
        };
        gpu.render(&scene, &view, None).unwrap();
        assert_hud(&gpu.pixels().unwrap());

        scene.entities[0].ui.as_mut().unwrap().english = Some("Unused alternate caption".into());
        scene.entities[0].visual.as_mut().unwrap().color[3] = 0.5;
        gpu.render(&scene, &view, None).unwrap();
        assert_eq!(gpu.controls[&id].active().bind_group, original);
        assert_ne!(interior(&gpu.pixels().unwrap()), clean);

        scene.entities[0].ui.as_mut().unwrap().caption = "Resume".into();
        gpu.render(&scene, &view, None).unwrap();
        assert_ne!(gpu.controls[&id].active().bind_group, original);
    }

    #[test]
    #[ignore = "requires a native GPU adapter"]
    fn custom_material_matches_play_and_packaged_pixels_and_preserves_composition() {
        use crate::{
            Entity, Project, UiKind, material::MaterialProgram, package::GamePackage,
            runtime::{Input, Runtime, exposure_trace::Tick},
        };
        let mut project = Project::new("Custom material".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let back = Entity::sprite("Back", [0.; 3], [64., 48., 1.], [1., 0., 0., 1.]);
        let mut front =
            Entity::sprite("Front", [0., 0., 0.01], [48., 24., 1.], [0.2, 0.7, 0., 0.5]);
        front.visual.as_mut().unwrap().material_program = Some(MaterialProgram::V1 {
            source: "stripe step 0.5 u\nout 0 stripe 1".into(),
        });
        let stroke = Entity::sprite("Outline", [0.5, 0., 0.02], [1., 20., 1.], [1.; 4]);
        let mut label = Entity::ui_control(UiKind::Label, [0., 42., 0.1]);
        label.visual.as_mut().unwrap().size = [80., 20., 1.];
        label.ui.as_mut().unwrap().caption = "OPEN".into();
        project.scene.entities = vec![back, front, stroke, label];
        let mut play = Runtime::from_current_scene(&project).unwrap();
        let game = GamePackage::new(project.clone());
        let game = GamePackage::from_json(&game.to_json().unwrap()).unwrap();
        let mut standalone = Runtime::new(&game.project).unwrap();
        for tick in 1..=8 {
            play.step(1. / 60., Input::default());
            standalone.step(1. / 60., Input::default());
            assert_eq!(Tick::capture(&play, tick), Tick::capture(&standalone, tick));
        }
        let mut renderer = pollster::block_on(Renderer::offscreen_profiled(128, 128)).unwrap();
        let view = View {
            zoom: 64.,
            grid: false,
            ..Default::default()
        };
        let mut draw = |scene: &Scene, enabled: bool| {
            renderer.set_material_programs_enabled(enabled);
            renderer.render(scene, &view, None).unwrap();
            assert!(
                renderer.material_fallbacks().next().is_none(),
                "{:?}",
                renderer.material_fallbacks().collect::<Vec<_>>()
            );
            renderer.pixels().unwrap()
        };
        let authored = draw(&play.presentation_snapshot_for(&view), true);
        assert_eq!(
            authored,
            draw(&standalone.presentation_snapshot_for(&view), true)
        );
        let fallback = draw(&standalone.presentation_snapshot_for(&view), false);
        project.scene.entities[1]
            .visual
            .as_mut()
            .unwrap()
            .material_program = None;
        assert_eq!(fallback, draw(&project.scene, true));
        let pixel = |image: &[u8], x: usize, y: usize| -> [u8; 4] {
            let start = (y * 128 + x) * 4;
            image[start..start + 4].try_into().unwrap()
        };
        let left = pixel(&authored, 52, 64);
        let right = pixel(&authored, 76, 64);
        assert!(left[0] > 150 && left[2] > 150 && left[1] <= 1, "{left:?}");
        assert!(
            right[0] > 150 && right[1] > 150 && right[2] > 150,
            "{right:?}"
        );
        assert_eq!(pixel(&authored, 64, 64), [255; 4]);
        assert_eq!(pixel(&authored, 64, 64), pixel(&fallback, 64, 64));
        assert_eq!(&authored[..128 * 36 * 4], &fallback[..128 * 36 * 4]);
        assert!(
            authored[..128 * 36 * 4]
                .chunks_exact(4)
                .any(|p| p[0] > 220 && p[1] > 220)
        );
        assert!(
            authored
                .chunks_exact(4)
                .zip(fallback.chunks_exact(4))
                .all(|(a, b)| a[3] == b[3])
        );
        assert!(renderer.material_pipelines.is_empty());
        let mut samples = |scene: &Scene| {
            let mut times = Vec::new();
            for frame in 0..20 {
                renderer.render(scene, &view, None).unwrap();
                if let Some(ms) = renderer.viewport_gpu_ms().unwrap()
                    && frame >= 4
                {
                    times.push(ms);
                }
            }
            times.sort_by(f64::total_cmp);
            (times.get(times.len() / 2).copied(), times.last().copied())
        };
        let material = samples(&play.presentation_snapshot_for(&view));
        let default = samples(&project.scene);
        println!(
            "{} viewport GPU ms (median, max): material {material:?}, default {default:?}",
            renderer.adapter_name
        );
    }

    #[test]
    #[ignore = "requires a native GPU adapter"]
    fn vertical_mirror_and_pivot_move_the_drawn_sprite() {
        let mut bytes = Vec::new();
        // Red and green on top, blue and white below.
        let image: [[u8; 4]; 4] = [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255], [255; 4]];
        {
            let mut encoder = png::Encoder::new(&mut bytes, 2, 2);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.write_header().unwrap().write_image_data(bytemuck::cast_slice(&image)).unwrap();
        }
        let texture = Uuid::new_v4();
        let mut gpu = pollster::block_on(Renderer::offscreen(128, 128)).unwrap();
        gpu.set_texture(texture, &bytes).unwrap();
        let mut scene = crate::Project::new("Mirror".into(), "empty").unwrap().scene;
        let mut sprite = crate::Entity::sprite("Sign", [0.; 3], [1.; 3], [1.; 4]);
        sprite.visual.as_mut().unwrap().texture = Some(texture);
        scene.entities.push(sprite);
        let view = View { center: [0.; 3], zoom: 1., grid: false, ..Default::default() };
        let mut frame = |flip_x, flip_y, pivot| {
            let visual = scene.entities[0].visual.as_mut().unwrap();
            (visual.flip_x, visual.flip_y, visual.pivot) = (flip_x, flip_y, pivot);
            gpu.render(&scene, &view, None).unwrap();
            let pixels = gpu.pixels().unwrap();
            // The upper left quarter of the sprite, and the same point one sprite lower.
            [(40, 40), (40, 72), (40, 8), (40, 104)].map(|(x, y): (usize, usize)| {
                let start = (y * 128 + x) * 4;
                <[u8; 4]>::try_from(&pixels[start..start + 4]).unwrap()
            })
        };
        let centre = [0.5; 2];
        assert_eq!(frame(false, false, centre)[..2], [image[0], image[2]]);
        assert_eq!(frame(false, true, centre)[..2], [image[2], image[0]]);
        assert_eq!(frame(true, true, centre)[..2], [image[3], image[1]]);
        // With the bottom middle on the origin the sprite spans y 0 to 1 (rows 0 to 63);
        // mirrored, that image point stays on the origin and the sprite hangs below it.
        let raised = frame(false, false, [0.5, 1.]);
        assert_eq!(raised[2], image[0]);
        assert!(!image.contains(&raised[3]));
        let hanging = frame(false, true, [0.5, 1.]);
        assert_eq!(hanging[1], image[2]);
        assert!(!image.contains(&hanging[2]));
    }

    #[test]
    #[ignore = "requires a native GPU adapter"]
    fn order_in_layer_and_y_sort_decide_which_sprite_covers() {
        use crate::tilemap::Layer;
        let mut gpu = pollster::block_on(Renderer::offscreen(64, 64)).unwrap();
        let mut scene = crate::Project::new("Order".into(), "empty").unwrap().scene;
        let [red, blue] = [[1., 0., 0., 1.], [0., 0., 1., 1.]];
        for (y, color) in [(0., red), (0.2, blue)] {
            let mut sprite = crate::Entity::sprite("Crate", [0., y, 0.], [1.; 3], color);
            sprite.draw_layer = Some(Layer::Ground);
            scene.entities.push(sprite);
        }
        let view = View { mode: "2d".into(), center: [0., 0.1, 0.], zoom: 1., grid: false, ..Default::default() };
        let mut centre = |scene: &crate::Scene| {
            gpu.render(scene, &view, None).unwrap();
            let pixels = gpu.pixels().unwrap();
            let start = (32 * 64 + 32) * 4;
            [pixels[start], pixels[start + 2]]
        };
        // Scene order puts the higher blue crate on top.
        assert_eq!(centre(&scene), [0, 255]);
        scene.layers.iter_mut().find(|l| l.id == Layer::Ground).unwrap().y_sort = true;
        assert_eq!(centre(&scene), [255, 0]);
        scene.entities[1].visual.as_mut().unwrap().sort_order = 1;
        assert_eq!(centre(&scene), [0, 255]);
    }

    #[test]
    #[ignore = "requires a native GPU adapter"]
    fn blend_modes_combine_with_the_background_in_linear_light() {
        use crate::BlendMode;
        let mut gpu = pollster::block_on(Renderer::offscreen(32, 32)).unwrap();
        let mut scene = crate::Project::new("Blend".into(), "empty").unwrap().scene;
        let background = [0.5, 0.25, 1.];
        for (z, color) in [(-0.5, [0.5, 0.25, 1., 1.]), (0., [0.5, 0.5, 0.5, 0.5])] {
            let mut sprite = crate::Entity::sprite("Quad", [0., 0., z], [4.; 3], color);
            sprite.visual.as_mut().unwrap().unlit = true;
            scene.entities.push(sprite);
        }
        let view = View { mode: "2d".into(), center: [0.; 3], zoom: 1., grid: false, ..Default::default() };
        let encode = |linear: f32| {
            let v = linear.clamp(0., 1.);
            let srgb = if v <= 0.0031308 { v * 12.92 } else { 1.055 * v.powf(1. / 2.4) - 0.055 };
            (srgb * 255.).round() as i32
        };
        // Foreground colour c = 0.5 at alpha a = 0.5 over the background b.
        let expected: [(BlendMode, fn(f32) -> f32); 4] = [
            (BlendMode::Alpha, |b| 0.25 + b * 0.5),
            (BlendMode::Additive, |b| 0.25 + b),
            (BlendMode::Multiply, |b| b * 0.75),
            (BlendMode::Screen, |b| 0.25 + b * 0.75),
        ];
        for (mode, blend) in expected {
            scene.entities[1].visual.as_mut().unwrap().blend = mode;
            gpu.render(&scene, &view, None).unwrap();
            let pixels = gpu.pixels().unwrap();
            let start = (16 * 32 + 16) * 4;
            for channel in 0..3 {
                let want = encode(blend(background[channel]));
                let got = i32::from(pixels[start + channel]);
                assert!((got - want).abs() <= 1, "{mode:?} channel {channel}: {got} != {want}");
            }
        }
        // The blend mode is part of the batch, so the two sprites take two draws.
        assert_eq!(gpu.last_frame_stats().world_draws, 2);

        // With bloom every mode draws through its two-target pipeline: black still darkens
        // under alpha and multiply and leaves the light showing under screen and additive.
        scene.graphics.bloom = true;
        scene.entities[0].light = Some(crate::effects::Light2D { radius: 2., ..Default::default() });
        scene.entities[0].visual.as_mut().unwrap().color = [1.; 4];
        let front = scene.entities[1].visual.as_mut().unwrap();
        front.color = [0., 0., 0., 1.];
        front.size = [16., 16., 1.];
        for (mode, dark) in [
            (BlendMode::Alpha, true),
            (BlendMode::Multiply, true),
            (BlendMode::Screen, false),
            (BlendMode::Additive, false),
        ] {
            scene.entities[1].visual.as_mut().unwrap().blend = mode;
            gpu.render(&scene, &view, None).unwrap();
            let pixels = gpu.pixels().unwrap();
            let start = (16 * 32 + 16) * 4;
            assert_eq!(pixels[start..start + 3].iter().all(|&c| c <= 2), dark, "{mode:?}: {:?}", &pixels[start..start + 3]);
        }
    }

    #[test]
    #[ignore = "requires a native GPU adapter"]
    fn nine_slices_keep_corners_and_stretch_the_middle() {
        use crate::texture::TextureRegion;
        let [red, yellow, magenta, cyan, green, blue, grey] = [
            [255, 0, 0, 255], [255, 255, 0, 255], [255, 0, 255, 255], [0, 255, 255, 255],
            [0, 255, 0, 255], [0, 0, 255, 255], [128, 128, 128, 255],
        ];
        // A 3×3 frame on a 4×3 sheet whose last column is grey padding.
        let image = [
            red, green, yellow, grey,
            green, blue, green, grey,
            magenta, green, cyan, grey,
        ];
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, 4, 3);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.write_header().unwrap().write_image_data(bytemuck::cast_slice(&image)).unwrap();
        }
        let id = Uuid::new_v4();
        let mut gpu = pollster::block_on(Renderer::offscreen(128, 128)).unwrap();
        gpu.set_texture(id, &bytes).unwrap();
        let mut scene = crate::Project::new("Slices".into(), "empty").unwrap().scene;
        let mut sprite = crate::Entity::sprite("Panel", [0.; 3], [3., 1., 1.], [1.; 4]);
        let visual = sprite.visual.as_mut().unwrap();
        visual.texture = Some(id);
        visual.region = Some(TextureRegion { x: 0, y: 0, width: 3, height: 3 });
        visual.nine_slice = [1; 4];
        scene.entities.push(sprite);
        // 32 pixels per world unit; a source pixel spans the smaller stretch, 1/3 unit.
        let view = View { mode: "2d".into(), center: [0.; 3], zoom: 2., grid: false, ..Default::default() };
        let at = |gpu: &mut Renderer, scene: &crate::Scene, points: &[[f32; 2]]| {
            gpu.render(scene, &view, None).unwrap();
            let pixels = gpu.pixels().unwrap();
            points
                .iter()
                .map(|[x, y]| {
                    let (px, py) = ((64. + x * 32.) as usize, (64. - y * 32.) as usize);
                    let start = (py * 128 + px) * 4;
                    [pixels[start], pixels[start + 1], pixels[start + 2], 255]
                })
                .collect::<Vec<_>>()
        };
        let points = [[-1.4, 0.4], [1.4, 0.4], [-1.4, -0.4], [1.4, -0.4], [-1., 0.], [0., 0.4], [0., 0.]];
        assert_eq!(at(&mut gpu, &scene, &points), [red, yellow, magenta, cyan, blue, green, blue]);
        assert_eq!(gpu.last_frame_stats().quads, 9);
        // Mirroring mirrors the whole frame, corners included.
        scene.entities[0].visual.as_mut().unwrap().flip_x = true;
        assert_eq!(at(&mut gpu, &scene, &points), [yellow, red, cyan, magenta, blue, green, blue]);
        // Without slices the left fifth of the width is the left edge.
        let visual = scene.entities[0].visual.as_mut().unwrap();
        visual.flip_x = false;
        visual.nine_slice = [0; 4];
        assert_eq!(at(&mut gpu, &scene, &[[-1., 0.]]), [green]);
    }

    #[test]
    #[ignore = "requires a native GPU adapter"]
    fn repeats_wrap_within_the_image_or_its_region() {
        use crate::texture::TextureRegion;
        let [red, blue, grey] = [[255, 0, 0, 255], [0, 0, 255, 255], [128, 128, 128, 255]];
        let png = |pixels: &[[u8; 4]]| {
            let mut bytes = Vec::new();
            {
                let mut encoder = png::Encoder::new(&mut bytes, pixels.len() as u32, 1);
                encoder.set_color(png::ColorType::Rgba);
                encoder.set_depth(png::BitDepth::Eight);
                encoder.write_header().unwrap().write_image_data(bytemuck::cast_slice(pixels)).unwrap();
            }
            bytes
        };
        let [pair, padded] = [Uuid::new_v4(), Uuid::new_v4()];
        let mut gpu = pollster::block_on(Renderer::offscreen(128, 128)).unwrap();
        gpu.set_texture(pair, &png(&[red, blue])).unwrap();
        gpu.set_texture(padded, &png(&[red, blue, grey])).unwrap();
        let mut scene = crate::Project::new("Repeat".into(), "empty").unwrap().scene;
        let mut sprite = crate::Entity::sprite("Fence", [0.; 3], [4., 1., 1.], [1.; 4]);
        let visual = sprite.visual.as_mut().unwrap();
        visual.texture = Some(pair);
        visual.repeat = [2., 1.];
        scene.entities.push(sprite);
        let view = View { mode: "2d".into(), center: [0.; 3], zoom: 2., grid: false, ..Default::default() };
        let row = |gpu: &mut Renderer, scene: &crate::Scene| {
            gpu.render(scene, &view, None).unwrap();
            let pixels = gpu.pixels().unwrap();
            [-1.5f32, -0.5, 0.5, 1.5].map(|x| {
                let start = (64 * 128 + (64. + x * 32.) as usize) * 4;
                [pixels[start], pixels[start + 1], pixels[start + 2], 255]
            })
        };
        assert_eq!(row(&mut gpu, &scene), [red, blue, red, blue]);
        assert_eq!(gpu.last_frame_stats().quads, 1);
        // A region wraps inside itself, never into the rest of the sheet.
        let visual = scene.entities[0].visual.as_mut().unwrap();
        visual.texture = Some(padded);
        visual.region = Some(TextureRegion { x: 0, y: 0, width: 2, height: 1 });
        assert_eq!(row(&mut gpu, &scene), [red, blue, red, blue]);
        scene.smooth_sprites = true;
        assert!(row(&mut gpu, &scene).iter().all(|c| c[1] < 64), "no grey bleeds in");
        scene.smooth_sprites = false;
        scene.entities[0].visual.as_mut().unwrap().flip_x = true;
        assert_eq!(row(&mut gpu, &scene), [blue, red, blue, red]);
        // A fraction shows part of the last copy.
        let visual = scene.entities[0].visual.as_mut().unwrap();
        visual.flip_x = false;
        visual.repeat = [1.5, 1.];
        assert_eq!(row(&mut gpu, &scene), [red, blue, blue, red]);
    }

    #[test]
    #[ignore = "requires a native GPU adapter"]
    fn sheet_regions_match_standalone_images_for_sprites_and_tiles() {
        use crate::{texture::TextureRegion, tilemap::{Layer, Tile}};

        fn png(width: u32, height: u32, pixels: &[[u8; 4]]) -> Vec<u8> {
            let mut bytes = Vec::new();
            {
                let mut encoder = png::Encoder::new(&mut bytes, width, height);
                encoder.set_color(png::ColorType::Rgba);
                encoder.set_depth(png::BitDepth::Eight);
                encoder.write_header().unwrap().write_image_data(bytemuck::cast_slice(pixels)).unwrap();
            }
            bytes
        }

        // Contrasting neighbors expose leakage from all four borders, including
        // a single-texel tile. A gradient exposes a half-texel inset on the quad.
        let image = [
            [255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255], [255; 4],
            [0, 0, 0, 255], [255, 255, 0, 255], [0, 255, 255, 255], [0, 0, 255, 255],
        ];
        let tile = [0, 255, 0, 255];
        let mut atlas = [[255, 0, 255, 255]; 64];
        atlas[9..13].copy_from_slice(&image[..4]);
        atlas[17..21].copy_from_slice(&image[4..]);
        atlas[54] = tile;
        let [sheet, sprite_id, tile_id] = std::array::from_fn(|_| Uuid::new_v4());
        let mut gpu = pollster::block_on(Renderer::offscreen(128, 128)).unwrap();
        gpu.set_texture(sheet, &png(8, 8, &atlas)).unwrap();
        gpu.set_texture(sprite_id, &png(4, 2, &image)).unwrap();
        gpu.set_texture(tile_id, &png(1, 1, &[tile])).unwrap();

        let mut scene = crate::Project::new("Sheet".into(), "empty").unwrap().scene;
        let mut sprite = crate::Entity::sprite("Frame", [-0.5, 0.5, 0.], [1.; 3], [1.; 4]);
        let visual = sprite.visual.as_mut().unwrap();
        visual.texture = Some(sprite_id);
        visual.render_trim = Some([0.25, 0., 1., 1.]);
        scene.entities.push(sprite);
        scene.tiles.push(Tile {
            cell: [0, 0],
            layer: Layer::Ground,
            texture: Some(tile_id),
            region: None,
        });
        let view = View { center: [0., 0.5, 0.], zoom: 1., grid: false, ..Default::default() };
        for smooth in [false, true] {
            for flip in [false, true] {
                scene.smooth_sprites = smooth;
                scene.entities[0].visual.as_mut().unwrap().flip_x = flip;
                gpu.render(&scene, &view, None).unwrap();
                assert_eq!(gpu.last_frame_stats().world_draws, 2);
                assert_eq!(gpu.last_frame_stats().quads, 2);
                let reference = gpu.pixels().unwrap();
                assert_eq!(reference.len(), 128 * 128 * 4);
                let mut packed = scene.clone();
                let visual = packed.entities[0].visual.as_mut().unwrap();
                visual.texture = Some(sheet);
                visual.region = Some(TextureRegion { x: 1, y: 1, width: 4, height: 2 });
                packed.tiles[0].texture = Some(sheet);
                packed.tiles[0].region = Some(TextureRegion { x: 6, y: 6, width: 1, height: 1 });
                gpu.render(&packed, &view, None).unwrap();
                let pixels = gpu.pixels().unwrap();
                assert_eq!(gpu.last_frame_stats().world_draws, 1);
                assert_eq!(gpu.last_frame_stats().quads, 2);
                assert_eq!(pixels.len(), reference.len());
                let pixel = |x: usize| {
                    let start = (32 * 128 + x) * 4;
                    &pixels[start..start + 4]
                };
                assert_eq!(pixel(64), &tile);
                assert_eq!(pixel(if flip { 0 } else { 63 }), &image[3]);
                assert_eq!(
                    pixels.iter().zip(&reference).position(|(a, b)| a != b),
                    None,
                    "first differing byte with smooth={smooth}, flip={flip}"
                );
            }
        }
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    #[ignore = "requires a native GPU adapter"]
    fn atlas_pages_render_the_same_frame_with_fewer_draws() {
        use crate::{
            package::GamePackage,
            texture::{DecodedTexture, TextureAsset, TextureRegion},
            tilemap::{Layer, Tile},
        };
        use base64::{Engine as _, engine::general_purpose::STANDARD};

        // Hard edges, translucent texels and distinct neighbours expose any sampling
        // across a slot border or a shifted texel.
        fn image(width: u32, height: u32, seed: u32) -> DecodedTexture {
            let rgba = (0..width * height)
                .flat_map(|i| {
                    let v = i.wrapping_mul(2654435761).wrapping_add(seed.wrapping_mul(40503));
                    [(v >> 8) as u8, (v >> 16) as u8, (v >> 24) as u8, [255, 255, 160, 0][(v & 3) as usize]]
                })
                .collect();
            DecodedTexture { width, height, rgba }
        }
        let mut project = crate::Project::new("Atlas parity".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let mut game = GamePackage::new(project.clone());
        let mut add = |project: &mut crate::Project, image: DecodedTexture| {
            let png = crate::texture::encode_png(&image).unwrap();
            let id = Uuid::new_v4();
            project.textures.insert(id, TextureAsset::from_png(format!("{id}.png"), &png).unwrap());
            game.textures.insert(id, STANDARD.encode(png));
            id
        };
        let trimmed = add(&mut project, image(4, 2, 1));
        let sheet = add(&mut project, image(8, 8, 2));
        let material = add(&mut project, image(3, 3, 3));
        let caster = add(&mut project, image(5, 4, 4));
        let mapped = add(&mut project, image(2, 2, 5));
        let map = add(&mut project, image(2, 2, 6));
        let sprite = |name, x: f32, y: f32, texture| {
            let mut entity = crate::Entity::sprite(name, [x, y, 0.], [0.7, 0.45, 1.], [1.; 4]);
            entity.visual.as_mut().unwrap().texture = Some(texture);
            entity
        };
        let mut a = sprite("Trimmed", -0.6, 0.5, trimmed);
        a.visual.as_mut().unwrap().render_trim = Some([0.25, 0., 1., 1.]);
        let mut b = sprite("Region", 0.2, 0.5, sheet);
        let visual = b.visual.as_mut().unwrap();
        visual.region = Some(TextureRegion { x: 1, y: 3, width: 5, height: 4 });
        visual.render_trim = Some([0.2, 0.25, 1., 0.75]);
        // Repeats wrap within the region and nine slices map each slice, packed or not.
        visual.repeat = [2., 1.5];
        let mut c = sprite("Material", -0.6, -0.1, material);
        c.visual.as_mut().unwrap().material_program =
            Some(crate::material::MaterialProgram::V1 { source: "out u v b".into() });
        let mut d = sprite("Caster", 0.2, -0.1, caster);
        d.body = Some(crate::Body { kind: crate::BodyKind::Static, ..Default::default() });
        // Its shadow outline comes from the region mask built from the cropped image.
        d.visual.as_mut().unwrap().region = Some(TextureRegion { x: 1, y: 0, width: 4, height: 4 });
        d.visual.as_mut().unwrap().nine_slice = [1; 4];
        let mut e = sprite("Mapped", -0.2, -0.6, mapped);
        e.visual.as_mut().unwrap().material = Some(crate::authoring::Material2D {
            parameter_map: Some(map),
            emission: 1.,
            ..Default::default()
        });
        let mut lamp = crate::Entity::empty("Lamp", [0.9, 0.9, 0.]);
        lamp.light = Some(crate::effects::Light2D::default());
        // The custom material and the parameter map each need their own draw, so the three
        // plain packed sprites come first and share one.
        project.scene.entities = vec![a, b, d, c, e, lamp];
        // Tiles share packed images with sprites, one through a region.
        project.scene.tiles = vec![
            Tile {
                cell: [-1, -1],
                layer: Layer::Ground,
                texture: Some(sheet),
                region: Some(TextureRegion { x: 6, y: 6, width: 2, height: 1 }),
            },
            Tile { cell: [0, -1], layer: Layer::Ground, texture: Some(trimmed), region: None },
        ];
        game.project = project;
        game.validate().unwrap();

        let mut packed = game.clone();
        let candidates = crate::package::atlas::atlas_candidates(&packed.project);
        assert_eq!(candidates, [trimmed, sheet, material, caster].into_iter().collect());
        assert_eq!(packed.pack_textures(&candidates).unwrap(), 4);
        packed.validate().unwrap();
        assert_eq!(packed.atlas.pages.len(), 1);

        let view = View { center: [0., 0., 0.], zoom: 1.2, grid: false, ..Default::default() };
        let mut gpu = pollster::block_on(Renderer::offscreen_profiled(160, 160)).unwrap();
        println!("Atlas parity: {} ({:?})", gpu.adapter_name, gpu.adapter_backend);
        let frame = |gpu: &mut Renderer, game: &GamePackage, scene: &Scene, streamed: bool| {
            if streamed {
                gpu.load_streamed_textures(game).unwrap();
            } else {
                gpu.load_textures(game).unwrap();
            }
            gpu.render(scene, &view, None).unwrap();
            (gpu.pixels().unwrap(), gpu.last_frame_stats())
        };
        // The native player streams tile-only images; editor Play and tests load eagerly.
        for (smooth, streamed) in [(false, false), (true, false), (false, true), (true, true)] {
            for flip in [false, true] {
                let mut scene = game.project.scene.clone();
                scene.smooth_sprites = smooth;
                for entity in &mut scene.entities {
                    if let Some(visual) = &mut entity.visual {
                        visual.flip_x = flip;
                    }
                }
                let (reference, standalone) = frame(&mut gpu, &game, &scene, streamed);
                let (pixels, atlas) = frame(&mut gpu, &packed, &scene, streamed);
                assert_eq!(atlas.quads, standalone.quads);
                assert!(
                    atlas.world_draws + 3 == standalone.world_draws,
                    "{atlas:?} vs {standalone:?}"
                );
                assert_eq!(pixels.len(), reference.len());
                if let Some((i, (page, png))) = pixels.chunks_exact(4)
                    .zip(reference.chunks_exact(4))
                    .enumerate()
                    .find(|(_, (a, b))| a != b)
                {
                    panic!(
                        "pixel ({}, {}): atlas={page:?}, PNG={png:?}, smooth={smooth}, streamed={streamed}, flip={flip}",
                        i % 160, i / 160,
                    );
                }
                assert!(reference.chunks_exact(4).any(|p| p != [0, 0, 0, 255] && p[3] != 0));
            }
        }
    }

    #[test]
    #[ignore = "requires a native GPU adapter"]
    fn protected_rgba_follows_the_trim_and_horizontal_flip() {
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, 4, 2);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.write_header().unwrap().write_image_data(&[235, 145, 42, 128].repeat(8)).unwrap();
        }
        let texture = Uuid::new_v4();
        let mut scene = crate::Project::new("Trimmed face".into(), "empty").unwrap().scene;
        let mut sprite = crate::Entity::sprite("Face", [8., 0., 0.], [48., 24., 1.], [1.; 4]);
        let visual = sprite.visual.as_mut().unwrap();
        visual.texture = Some(texture);
        visual.render_trim = Some([0.25, 0., 1., 1.]);
        visual.render_protection = Some([0.25, 0., 0.5, 1.]);
        visual.material_program = Some(crate::material::MaterialProgram::V1 { source: "out 0 0 1".into() });
        scene.entities.push(sprite);
        let mut gpu = pollster::block_on(Renderer::offscreen(128, 128)).unwrap();
        gpu.set_texture(texture, &bytes).unwrap();
        let view = View { zoom: 64., grid: false, ..Default::default() };
        let mut draw = |scene: &Scene, enabled| {
            gpu.set_material_programs_enabled(enabled);
            gpu.render(scene, &view, None).unwrap();
            gpu.pixels().unwrap()
        };
        let pixel = |rgba: &[u8], x: usize| -> [u8; 4] {
            let start = (64 * 128 + x) * 4;
            rgba[start..start + 4].try_into().unwrap()
        };
        for region in [None, Some(crate::texture::TextureRegion { x: 3, y: 0, width: 1, height: 2 })] {
            scene.entities[0].visual.as_mut().unwrap().region = region;
            for (flip, protected, exposed) in [(false, 66, 78), (true, 78, 66)] {
                scene.entities[0].visual.as_mut().unwrap().flip_x = flip;
                let reference = draw(&scene, false);
                let changed = draw(&scene, true);
                assert_eq!(pixel(&changed, protected), pixel(&reference, protected));
                assert_ne!(pixel(&changed, exposed), pixel(&reference, exposed));
                assert_eq!(pixel(&changed, exposed)[3], pixel(&reference, exposed)[3]);
            }
        }
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    #[ignore = "requires a native GPU adapter"]
    fn streamed_tile_chunks_match_eager_frames_and_keep_the_previous_frame_on_failure() {
        use crate::{
            Entity, Project,
            package::GamePackage,
            texture::TextureAsset,
            tilemap::{Layer, Tile},
        };
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        const SIDE: usize = 128;
        let [left, near, far, shared] = std::array::from_fn(|_| Uuid::new_v4());
        let mut project = Project::new("Streamed tiles".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let mut packed = BTreeMap::new();
        for (index, id) in [left, near, far, shared].into_iter().enumerate() {
            let mut png = Vec::new();
            {
                let mut encoder = png::Encoder::new(&mut png, SIDE as u32, SIDE as u32);
                encoder.set_color(png::ColorType::Rgba);
                encoder.set_depth(png::BitDepth::Eight);
                let color = [50 + index as u8 * 45, 160, 70, 255];
                encoder
                    .write_header()
                    .unwrap()
                    .write_image_data(&color.repeat(SIDE * SIDE))
                    .unwrap();
            }
            project.textures.insert(
                id,
                TextureAsset::from_png(format!("tile-{index}.png"), &png).unwrap(),
            );
            packed.insert(id, STANDARD.encode(png));
        }
        let mut sprite = Entity::sprite("Pinned", [-31.5, 1.5, 0.], [1.; 3], [1.; 4]);
        sprite.visual.as_mut().unwrap().texture = Some(shared);
        project.scene.entities.push(sprite);
        project.scene.tiles = [
            ([-32, 0], left),
            ([-8, 0], near),
            ([64, 0], far),
            ([64, 1], shared),
        ]
        .map(|(cell, texture)| Tile {
            cell,
            layer: Layer::Ground,
            texture: Some(texture),
            region: None,
        })
        .to_vec();
        let mut game = GamePackage::new(project);
        game.textures = packed;
        game.validate().unwrap();
        let scene = &game.project.scene;
        let mut eager = pollster::block_on(Renderer::offscreen(128, 128)).unwrap();
        let mut streamed = pollster::block_on(Renderer::offscreen(128, 128)).unwrap();
        let now = std::time::Instant::now();
        eager.load_textures(&game).unwrap();
        let eager_load = now.elapsed();
        let now = std::time::Instant::now();
        streamed.load_streamed_textures(&game).unwrap();
        let stream_load = now.elapsed();
        assert_eq!(streamed.textures.len(), 1);
        let camera = |x| View {
            center: [x, 0.5, 0.],
            zoom: 2.,
            grid: false,
            ..Default::default()
        };
        let (mut eager_frames, mut streamed_frames) = (Vec::new(), Vec::new());
        for (x, texture) in [
            (-31.5, left),
            (64.5, far),
            (-7.5, near),
            (-31.5, left),
            (64.5, far),
        ] {
            let view = camera(x);
            let now = std::time::Instant::now();
            eager.render(scene, &view, None).unwrap();
            let reference = eager.pixels().unwrap();
            eager_frames.push(now.elapsed());
            let now = std::time::Instant::now();
            streamed.render(scene, &view, None).unwrap();
            let pixels = streamed.pixels().unwrap();
            streamed_frames.push(now.elapsed());
            assert_eq!(pixels, reference);
            assert_eq!(streamed.textures.len(), 2);
            assert!(
                streamed.textures.contains_key(&texture) && streamed.textures.contains_key(&shared)
            );
        }
        let metrics = streamed.tile_stream_metrics().unwrap();
        assert_eq!(metrics.gpu_pixels, (SIDE * SIDE) as u64);
        assert_eq!(metrics.peak_gpu_pixels, (2 * SIDE * SIDE) as u64);
        println!(
            "{}: preload eager {eager_load:?}, streamed {stream_load:?}; frame/readback eager {eager_frames:?}, streamed {streamed_frames:?}; tile GPU {metrics:?}",
            streamed.adapter_name
        );

        let mut broken = game.clone();
        broken.textures.insert(far, "corrupt".into());
        let mut recovery = pollster::block_on(Renderer::offscreen(128, 128)).unwrap();
        recovery.load_streamed_textures(&broken).unwrap();
        recovery.render(scene, &camera(-31.5), None).unwrap();
        let preserved = recovery.pixels().unwrap();
        assert!(recovery.render(scene, &camera(64.5), None).is_err());
        assert_eq!(recovery.pixels().unwrap(), preserved);
        assert!(recovery.textures.contains_key(&left) && recovery.textures.contains_key(&shared));
        assert!(!recovery.textures.contains_key(&far));
        assert_eq!(recovery.tile_stream_metrics().unwrap().prepared_frames, 1);
        recovery.render(scene, &camera(-31.5), None).unwrap();
        assert_eq!(recovery.pixels().unwrap(), preserved);
    }

    #[test]
    fn initial_surface_size_fits_gpu_and_missing_capabilities_return_errors() {
        let mut caps = wgpu::SurfaceCapabilities::default();
        assert!(surface_configuration(&caps, 1, 1, 4096).is_err());

        caps.formats = vec![
            wgpu::TextureFormat::Bgra8Unorm,
            wgpu::TextureFormat::Bgra8UnormSrgb,
        ];
        let config = surface_configuration(&caps, u32::MAX, 0, 4096).unwrap();
        assert_eq!(config.width, 4096);
        assert_eq!(config.height, 1);
        assert_eq!(config.format, wgpu::TextureFormat::Bgra8UnormSrgb);

        caps.alpha_modes.clear();
        assert!(surface_configuration(&caps, 1, 1, 4096).is_err());
    }
}
