# 2D lighting and sprite materials

The project setting `light_limit` accepts integers from 0 to 16 and defaults to 4.
The renderer selects the first active light entities in scene order, including
from additive scenes. Higher-index lights do not contribute direct illumination,
shadow maps or indirect lighting. Their own sprite appearance remains intact.
A zero budget disables light sources without changing authored entities. The native
player reads this setting when preparing the package, and editor hosts can call
`Renderer::set_light_limit` when opening a project. The browser player applies
the same value when loading the project.

A sprite's surface (`material`, or a shared material asset) can reference four
optional texture assets:

- `parameter_map` contains raw RGB multipliers for roughness, metallic and emission.
- `normal_map` contains raw RGB tangent-space normals. Red points toward image right,
  green toward image up, blue toward the camera. The normal follows sprite rotation,
  scaling and mirroring. Standard and Toon surfaces use it for direct illumination.
- `height_map` contains raw linear red-channel relief (black = 0, white = maximum
  height). `height_strength` is that maximum in world units; `normal_strength`
  scales the XY components of the normal map. Both strengths default to 1, accept
  0–4, and zero disables their respective map's influence. They are represented
  by 16-bit fixed-point values in the existing quad attributes (step 1/8192).
- `extra_texture` is an additional sRGB color image that WGSL v2 reads in the
  original sprite image's UV coordinates. Its default sample is opaque white.

Map inputs and the color images of mapped sprites remain standalone textures in a
package so atlas packing does not alter them. Normal, parameter and height maps
use raw UNORM channels, including on hardware that
cannot create both linear and sRGB views of a PNG. Parameter and normal maps
and height maps follow the sprite's material sampling mode. The height gradient
uses central differences on the map's local UV grid scaled by its world-space
size; rotation and mirroring transform the gradient along with the normal map.
Relief offsets the lighting surface along +Z, without moving sprite geometry,
colliders, or planar shadow footprints. `Light2D.height` is the emitter height
above the zero-height surface, defaults to 1 world unit, and accepts 0.01–64.
Lights at or below the relief surface do not contribute direct Standard/Toon
illumination. Non-material sprites, shadows, indirect transport and Unlit keep
their existing lighting paths. Four optional `user_parameters`
are finite scalar values between -1024 and 1024 and default to zero.

## Custom native material program

The existing MIR line-based language and version `wgsl` use linear RGB and
preserve the sampled alpha. Version `wgsl_v2` instead supplies straight RGBA,
original-image UV, elapsed fixed-step game seconds, four authored parameters
and the sample of the optional extra texture. Its return value is clamped to
the 0–1 range before the engine's lighting and blend operations.

```wgsl
fn user_material_v2(
    rgba: vec4<f32>,
    uv: vec2<f32>,
    time: f32,
    parameters: vec4<f32>,
    extra: vec4<f32>
) -> vec4<f32> {
    let pulse = 0.5 + 0.5 * sin(time * parameters.x);
    return vec4<f32>(mix(rgba.rgb, extra.rgb, pulse), rgba.a * parameters.y);
}
```

The shader receives time from the fixed-step runtime (including game time scale
and pause), rather than sampling wall-clock time. Shader sources are validated
before compilation, and changing user parameters does not recompile them.
Custom material programs use the native GPU pipeline. Browser export rejects
WGSL v2 until the browser supports custom material pipelines; built-in normal
maps and the light budget are available through the browser renderer.

Native and browser export require a compatible player profile when these
extensions are authored. Defaults are omitted from project serialization to
preserve legacy game identity. Relief and non-default emitter/normal/height
strength require `MIR_PLAYER_PBR_RELIEF_1`; older templates remain valid for
projects using only the previous extended inputs.

### Rust source migration for relief inputs

Saved scenes retain neutral defaults when the new fields are absent. Rust code
using exhaustive public struct literals must supply `Light2D::height` (legacy
value `1.0`) and the relief fields on `Material2D`, or construct using
`..Default::default()`. The three-slot `Material2D::maps()` accessor
retains its previous signature; use `all_maps()` when collecting height maps.
Repeating relief textures wrap the gradient and interpolation taps across seams.
