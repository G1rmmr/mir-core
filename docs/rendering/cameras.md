# 2D cameras and image effects

An entity camera uses orthographic projection. Its `zoom` is half the visible
height in world units at the reference aspect. The primary camera takes
precedence over the first available camera. A target is optional; cameras
without one use their own world transform.

## Framing

Optional `camera.framing` fields preserve the previous camera when omitted.

- `rotation`: radians, counterclockwise around the view axis.
- `bounds`: minimum and maximum camera-center coordinates in world units.
- `deadzone`: half-extents in world units; a tracked object can move within
  this rectangle before the camera follows.
- `shake`: displacement amplitude per axis, a seed (decimal string, or legacy
  integer input), and a period in fixed
  ticks. Sampling uses the same seed and tick when replaying inputs.
- `virtual_resolution`: reference width and height, each from 1 to 16384.
  `resolution_policy` may be `expand` (show more at the longer aspect),
  `keep` (crop to fill), `letterbox` (fit the reference aspect) or
  `integer_scale` (fit an integer multiplier, with fractional downscale
  if the output is smaller).
- `viewport`: normalized top-left position and width/height within the
  output framebuffer. `clip` is normalized within the fitted viewport,
  and restricts drawing and pointer picking without changing projection.
- `layer_mask`: decimal string encoding all 64 bits (legacy integer input is
  also accepted). Bits 0/1 select background/ground, bits 2–62 select custom
  layers 0–60, and bit 63 selects unlayered entities.

For example:

```json
{
  "primary": true,
  "zoom": 6.0,
  "framing": {
    "rotation": 0.05,
    "bounds": [-40, -10, 40, 10],
    "deadzone": [1, 0.5],
    "virtual_resolution": [1280, 720],
    "resolution_policy": "letterbox"
  }
}
```

## Camera effects

`camera.effects` is optional and independent of camera projection.
It ships with MIR's `post-fx` feature, and all values are neutral by default.

```json
{
  "exposure_ev": -1.0,
  "gain_rgb": [1, 0.85, 0.9],
  "blur_radius": 6
}
```

Exposure offsets range from −16 to +16 EV. RGB gain ranges from 0 to 16 per
channel. The linear-color multiplier is `exp2(exposure_ev) * gain_rgb`.
A gain of two on every channel is equivalent to one additional EV. Color
compensation preserves alpha; the current LDR output clips values above one.
A Gaussian radius from 0 to 32 render pixels controls whole-world blur.
Zero bypasses blur. Color compensation uses one pass, and nonzero blur uses
two separable passes with color compensation in the second pass.

The world image is processed after Bloom and FXAA, before authored scene
post effects, scanlines, grain and the HUD. A clipped viewport constrains
blur samples to its image. For runtime changes use
`Runtime::set_camera_effects` or the Rust script SDK's
`camera_set_effects`, with the UUID of the actual camera entity. A host
recording inputs for replay also records `Action::SetCameraEffects`.
Native and web export require a compatible player profile for authored
camera effects. Hosts dynamically enabling effects should prepare resources
before frame processing. Incompatible player templates identify the first
scene, prefab, or compiled script that requires the capability.

Effects belong to the selected camera entity, not its follow target.
Selecting another authored camera uses that camera's own settings, even
when both follow the same target. A scripted follow changes the tracked
entity without transferring camera effects to the new target. Director-sequence camera cuts use a temporary neutral view without
authored camera effects or secondary overlays; when the cut ends, the
authored view and its effects resume. If no authored camera can be resolved
(for example, its target is missing), the next eligible primary or first
available camera is selected. Legacy or default views without an authored
camera use neutral effects.

## Perspective cameras in a future renderer

Keep projection controls, camera composition and image effects independent.
A 3D perspective camera can share manual exposure, RGB gain and image blur.
Physical focal length and sensor size belong to perspective projection.
Focus distance and aperture require a depth-of-field pass with a sampled
depth resource. Neither physical depth-of-field nor HDR auto-exposure is
part of the initial 2D effects. Selective 2D focus can instead be authored
as layer- or mask-based composition in a later extension.

## Multiple views and camera textures

Up to four concurrent cameras can be presented. Secondary authored cameras
with an explicit viewport compose over the primary in scene order. Pointer
mapping selects the topmost viewport containing the pointer. Each camera
retains its own follow state, projection and image effects.

A world sprite or a screen-space panel can set
`visual.viewport_texture` to the UUID of a camera in the same scene.
The image is the previous completed frame of the source camera's fitted
rectangle. This one-frame delay permits feedback without sampling a texture
that is being rendered. The first sample, a changed extent, or an unavailable
source uses black until a completed image is available. References keep
their logical camera UUID during window and viewport resizing. A viewport
reference cannot simultaneously use a PNG, a sprite material/animation,
or a sliced/repeated texture. Prefab and persistent references are rejected
until camera identity remapping is supported.

Output targets are prepared for the configured camera count, and each
camera uses two persistent textures. Single-view scenes without capture
references keep the existing direct rendering path.

## Screen pixels to world rays

Rust hosts can use `View::screen_ray(x, y, width, height)` for either an
orthographic 2D view or a perspective 3D view. Pass positions and dimensions
in output pixels with the origin at the top left. The frontmost overlay
whose clip contains the pixel supplies the projection. When no overlay
covers the pixel, the primary view supplies it if the pixel is visible.
The result carries the selected authored camera ID when one exists.

The ray starts on the world-space near plane. Its direction is normalized
and its length measures the distance to the far plane in world units.
Invalid coordinates, invisible pixels and degenerate projections return
`None`. Framed views test against their rounded, half-open raster clip.
Views without framing keep scene picking's inclusive viewport edges.

The following function intersects the visible ray segment with the world
plane at `z = 0`.

```rust
use mir_engine::camera::View;

fn on_world_plane(view: &View, x: f32, y: f32, width: f32, height: f32) -> Option<[f32; 3]> {
    let ray = view.screen_ray(x, y, width, height)?;
    if ray.direction.z == 0.0 {
        return None;
    }
    let distance = -ray.origin.z / ray.direction.z;
    if !(0.0..=ray.length).contains(&distance) {
        return None;
    }
    Some((ray.origin + ray.direction * distance).to_array())
}
```

The layer mask is a draw mask and leaves physics and scene-wide lighting
unchanged. Camera cuts in director sequences temporarily take over camera
presentation. Secondary views rebase inherited parallax to their own
tracked centers.
