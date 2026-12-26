# Render graph

The game renderer declares a graph for each camera view and one for final
composition. A pass lists the versions it reads and the versions it writes.
Compilation works backward from the presented color. It checks for missing
writers, duplicate ownership and dependency cycles, then emits the reachable
passes in dependency order.

The view plan covers reflection and its mips, world color and emission, bloom,
FXAA, camera effects, authored post effects, scanlines and grain, HUD, and the
presentation copy. Color versions written by overlay and HUD refer to the same
output attachment, ordered by their load dependencies. Independent camera views
still submit in order before final composition. The previous view images remain
external inputs until the current frame has completed.

View plans are cached by pass configuration, including reflection mip count,
effect switches and presence of an output copy. Neither compilation nor cache
lookup allocates on a valid graph after renderer creation. Resizing keeps
dimension-independent schedules and rebuilds the backing targets at the new
dimensions.

Transient color lives from its writer through its last reader. A slot can be
reused by a target of the same size class only after that interval ends. Full
resolution and quarter-resolution bloom each have separate pools within the
current renderer format. In a bloom plus post-processing view, the emission
texture can be reused for post-processing as soon as the extraction pass
finishes. Output attachments, camera images, depth and the reflection mip chain
stay out of the transient pool. GPU resource transitions are handled by wgpu.

The renderer retains allocated transient slots for later views with the same
size and format. The existing Tracy and GPU profiling report includes the
reserved texture bytes and uses the same pass labels. Use the same built game
and replay for before and after measurements.

The native frame diagnostics API lets the editor enable and release its
inspector without changing the renderer or restarting Play. Captured steps
include CPU encoding time, graph producer indices and transient slot lifetimes.
Camera views and final composition use separate indices within one frame.
GPU pass timestamps and visibility counts return asynchronously for the same
frame and view. Unavailable intervals have no numeric value. World counts
describe submitted quad instances and the readback covers up to 1,024 batches.
Regular playback and standalone Tracy profiling keep their existing paths.

## GPU visibility preview

Set `MIR_GPU_VISIBILITY=1` before starting a native player to try the indirect
path. The default uses the existing instanced draw bundles. The preview also
uses that path on devices without compute, indirect execution or the required
storage and dispatch limits. The browser and the mapped Metal surface upload
path use the ordinary bundles.

The CPU still sorts and batches the quads using the existing atlas, depth, paint
layer, Y and scene-order rules. With visibility enabled, the renderer keeps
the source quad buffer on the GPU and trims unchanged edges from each upload
chunk. Classification, chunk offsets and scatter produce a stable visible
prefix and one indirect command per batch. The world and reflection source
consume those buffers on the GPU. The HUD uses the original instance buffer.
Each camera uses its own projection. An unchanged projection, batch layout and
source quad list can reuse the previous compute result.

The frustum test keeps quads that touch a clip boundary or cross the eye plane.
For a plain 2D color pass, an axis-aligned plain opaque quad can cover earlier
geometry that is wholly inside it and farther away in depth. A nearer
intervening quad ends the eligible range. Reflection and bloom views use only
frustum culling. Scene occluder lists and light shadow data are prepared from
the original scene, including casters outside the camera.

Run the native adapter tests with `MIR_GPU_VISIBILITY=1` and a chosen
`WGPU_BACKEND`. They read indirect arguments and pixels for verification.
Production only submits the buffers to compute and drawing. The atlas timing
test reports CPU render-call and GPU compute-plus-world p95/p99, instance bytes
and visibility descriptor bytes for each size and visible fraction.

In the Windows DX12 and Vulkan particle replays, direct drawing met the
zero-allocation check. The experimental path allocated during recording and
submission on dynamic frames. The visibility switch remains opt-in while that
cost and the timing results are evaluated.

## Bindless sprite texture preview

`MIR_BINDLESS_TEXTURES=1` enables native texture binding arrays independently
of `MIR_GPU_VISIBILITY`. The renderer checks texture arrays, non-uniform indexing
and the sampled-texture limit before it requests the device. It reserves room
for the regular fragment bindings and uses at most 64 table slots. A browser,
an unsupported adapter or a resident texture set over the slot budget uses
the ordinary texture groups.

The table refers to existing atlas page and standalone views. Adjacent stock
sprite batches with the same blend mode can share one draw. Each quad carries
its texture slot in the existing instance parameters, so the visibility pass
can copy the same instance layout. Sprite order and atlas coordinates stay the
same. Custom material programs, material maps and special textures use their
regular groups. The renderer publishes a new immutable table when a view
changes and releases cached draws that reference the previous table. Submitted
commands keep their references until the GPU finishes.

The binding test toggles filtering and bloom and compares pixels with the
regular groups. It also replaces a texture after submission and checks the
fallback when the table fills. The timing test compares binding changes, CPU
render and submission time, and logical sprite texture bytes. Set
`MIR_BINDLESS_PROFILE_FIXTURE` to a temporary package path to export the timing
fixture for a separate allocation replay.

Use the preview for scenes with frequent page or texture switches inside an
alpha or other matching blend run. Windows DX12 and Vulkan measurements showed
fewer bindings in both sampled workloads, with the clearest CPU render-call
improvement in the 512-sprite run. Small batches still use the ordinary path
when they are already a single draw. The preview remains opt-in because the
small-run and submission measurements varied across backends.

```sh
cargo test --locked -p mir-engine --features render --lib render::graph::
cargo test --locked -p mir-engine --features render-profiling --lib visibility -- --include-ignored --nocapture
cargo test --locked -p mir-engine --features render-profiling --lib bindless -- --include-ignored --nocapture
cargo run --locked -p mir-engine --example runtime_allocations --features render-profiling -- \
  game.json replay.json --render --profile-render --print-hash
```

## Experimental 2D GPU lighting

The default is still the existing polar shadow maps and CPU indirect transport.
The experimental renderer options are independent of saved scene state:

- `MIR_GPU_DISTANCE_SHADOWS=1` selects the GPU blocker distance field;
  `debug` displays its full-screen distance map. The owner-aware polar shadows
  remain a conservative bound and fallback for offscreen, owner-sensitive,
  subpixel or unsupported cases.
- `MIR_GPU_RADIANCE_CASCADES=low` or `high` selects directional radiance
  cascades at the corresponding quality tier. The existing scene GI and AO
  switches still control which effects are active.

Native hosts can call `Renderer::set_distance_shadow_mode` and
`Renderer::set_radiance_cascade_quality`. Browser hosts can use the corresponding
Viewport methods with `polar`/`jfa`/`debug` and `cpu`/`low`/`high`; a false
return means unsupported on the adapter. A later view can also fall back when
its geometry exceeds a bounded field. The graph orders both optional fields
before reflection and world rendering, and the debug view after compositing,
before presentation. The fields use their own persistent resources, not
transient camera-color slots.

JFA currently rasterizes the existing convex alpha-derived caster outlines and
tile polygons, not pixel-exact alpha holes. The unsigned distance field is at
most 1024 texels along its longer dimension. GPU GI retains the CPU rasterized
surface input and computes directional interval radiance and hierarchical
merging on the GPU. Intermediate radiance atlases are RGBA16Float so energy
above one survives until the final angular-average resolve; unsupported atlas
formats fall back to CPU transport. The JFA field uses screen-space coordinates; the radiance
grid is padded beyond the view to account for external surfaces. An unchanged rasterized
surface and unchanged cascade/resolve uniforms reuse the previous submitted GPU
field, skipping all cascade passes; changes, resource recreation, or a not-yet-submitted
resolve invalidate reuse. Sharing the
JFA field is not enabled without comparative quality and performance evidence.

`gpu_lighting_reserved_bytes` reports logical GPU resource bytes, not measured
driver VRAM; `gpu_radiance_upload_bytes` reports the latest surface/uniform
upload. The profiling build aggregates physical cascade pass intervals by graph
node; missing GPU timestamps remain unverified.

For real-device comparison, run the ignored
`gpu_lighting_candidates_on_nightwatch_harbour` test with the same
`MIR_RADIANCE_GAME` package and `WGPU_BACKEND` for all modes. It prints waited
frame median/p95, complete GPU timing p95 when available, logical peak resource
bytes, sampled pixel errors, and compares deterministic replay state at every
tick. Run `radiance_cache_preserves_dynamic_door_and_camera_pixels` for
door/light/camera changes and cache-versus-fresh pixel equality, and the thin-wall
distance and relief/atlas regressions separately. For the dense fixture exported
by `adaptive_shadow_density_benchmark` (`MIR_ADAPTIVE_STRESS_PACKAGE`), pass
`--require-dynamic-shadow` to `runtime_allocations` with `--render` and the
strict zero-allocation flags. It moves only the presentation camera and fails
unless the measured frames include actual JFA/refined use and multiple field
rebuilds; unchanged simulation hashes remain directly comparable.
These are candidate paths; no default adoption is justified until physical
Windows/macOS and actual browser quality, timings, and warmed zero-allocation
results meet the project's acceptance criteria.

### Adaptive direct shadows (experimental)

Polar remains the default. Native hosts may request
`MIR_GPU_DISTANCE_SHADOWS=adaptive`; browser hosts may pass `adaptive`
to `set_distance_shadow_mode`. The `1` / `jfa` mode forces eligible
distance-field paths; `legacy` retains the original min-of-polar-and-JFA
comparison path for benchmarking. Parallel beams, unresolvable thin geometry and lights with offscreen centers stay on Polar. Radial spotlights and clipped support may use the hybrid route with a prepared polar fallback; the fully independent route retains its stricter coverage and rectangle checks. Adaptive uses deterministic work estimates and a
three-observation entry hysteresis. The cost model accounts for exact Polar row cache hits and the actual clipped footprint. These estimates are not device-calibrated. Adaptive preallocates a 512-texel maximum field; forced/legacy modes retain the 1024-texel maximum. No per-frame texture allocation is used to change tiers.

A light may use the field independently when the projected support is
inside the field, relevant blockers are sufficiently thick axis-aligned
rectangles, and owner exclusion is unnecessary. Otherwise eligible
non-owner samples can use JFA with an existing Polar row as a fallback.
The independent path has a bounded occupancy-cell traversal for exhausted
rays. JFA+1 and soft cone visibility remain approximations; neither the
rectangle check nor the traversal proves exact geometric soft shadows.
Quality and performance must be measured before adoption.

The field stores 10-bit X and Y coordinates in R32Uint seeds, retaining
the original integer tie-break, and fuses the initial and final dispatches.
Fully offscreen polygons are omitted from the screen mask, never from world-space Polar shadows. Exact projected geometry reuse skips rasterization and flood dispatches;
submission ordering protects multiple views. Polar rows cache by light and
ordered wall revision. GI continues to request its required Polar rows.
`Renderer::shadow_stats` reports the last view's selected light counts,
rebuilt Polar rows and field generation/reuse. The Nightwatch probe compares
legacy, forced and adaptive modes with path counts. No default adoption or
default change is implied by these changes. The density benchmark reports mixed-path counters, cache reuse, waited timings and pixel differences while the camera moves.

Adaptive shadow transition history is bounded and keyed by scene, camera, target
size and clip. Shared distance masks cannot exclude a single emitter owner: if
its own caster overlaps the light envelope, both field routes fall back to Polar.
