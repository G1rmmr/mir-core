# Bézier vector paths

`Shape::VectorPath` draws world artwork in the [planar shape coordinate
system](planar-shapes.md). The editor viewport, Play and packaged games share
the engine renderer. Text continues to use the separate UI MSDF pipeline.
Set a visual's `shape` to the following object to draw a filled arch.

```json
{
  "vector_path": {
    "path": {
      "commands": [
        {"move_to": [-1, 0]},
        {"quadratic_to": {"control": [0, 2], "to": [1, 0]}},
        "close"
      ],
      "fill": "even_odd"
    },
    "direct": false
  }
}
```

## Authoring contract

A standalone path value is serialized as, for example:

```json
{
  "commands": [
    {"move_to": [-1, 0]},
    {"quadratic_to": {"control": [0, 2], "to": [1, 0]}},
    {"cubic_to": {"control1": [1, -1], "control2": [-1, -1], "to": [-1, 0]}},
    "close"
  ],
  "fill": "non_zero",
  "stroke": {"width": 0.1, "cap": "round", "join": "bevel"}
}
```

- Coordinates use the local XY space of basic shapes, before visual size and
  entity/parent transforms. The renderer transforms the stroke with the
  curve, including under nonuniform or negative scale.
- Commands are bounded to 128; coordinates must be finite in
  [-10000,10000]. A contour starts with move-to, contains at least one segment,
  and closes explicitly if fill is enabled. Open stroke-only contours are valid.
  Line/curve commands with no meaningful displacement or control span are
  rejected; nonempty closed curves may end at their initial point.
- Non-zero and even-odd are alternative winding rules; contours may intersect
  themselves or each other, and a fill can cancel out entirely. Unlike the
  basic polygon, the vector path need not describe a simple polygon.
- Stroke width is finite in [0.0001,10000]. Caps: butt, round, square.
  Joins: miter (four half-width limit with bevel fallback), bevel, round.
  A stroke and a fill on the same visual use its color and form one union,
  so a translucent join is blended once. Use separate visuals for two colors.
- Validation allows 64 authored path visuals and 16,384 prepared edges across
  all scenes and prefabs, with at most 512 edges per scene path. Exceeding a
  limit rejects the project. Clones share immutable prepared geometry.
- Use a plain world visual. Bodies, emitters, UI, sprite textures and materials
  are unsupported on this shape. A path has no automatic physics or shadow hull.
  Use a separate entity for a collider.
- Native packages require the player marker `MIR_VECTOR_PATHS_1`. Web exports
  also require `vector_paths_profile` in the Wasm module and its JS bindings.
  Projects without vector artwork do not require this capability.

## Selection and coverage

Direct fill tests winding at four subpixel positions against monotone cubic
pieces. The stroke follows the prepared polyline, with convex strips, discs
and bounded joins. Picking uses the same stroke pieces and prepared winding.
Both the control hull and the maximum miter extension fit in the drawing quad.
The direct shader reads an unfiltered float texture with integer coordinates.
It needs neither fragment storage buffers nor compute.

For fill-only paths the renderer can preallocate up to 16 independent
384×384 R32Float distance tiles (9 MiB of texels). An eligible path uses
direct evaluation for its first three visible uses. On the fourth it generates
the field before drawing, and subsequent eligible draws reuse it. A tile
becomes reusable only after submission. Camera and color changes preserve it.
The threshold is a heuristic based on the isolated M4 comparison below.
The generation frame pays the setup cost even if the object then disappears.

A conservative bound on affine stretch must keep at least two tile texels
per projected pixel. Zoom beyond that bound, perspective distortion, a
stroke, missing compute capabilities or a full tile pool select direct
evaluation. Set `direct` to true for thin gaps or sharp corners that a
sampled field could lose. This flag does not change stroke subdivision.
The path table and bind groups for packaged artwork are prepared at load.

The
published Slug method treats quadratic contours, winding and screen-space
coverage together; MIR also accepts cubic curves and needs its own bounded
cubic treatment. References: Eric Lengyel, [GPU-Centered Font Rendering
Directly from Glyph Outlines](https://jcgt.org/published/0006/02/02/) (2017),
and [reference shader repository](https://github.com/EricLengyel/Slug).
No third-party code is imported in this first stage.

## CPU reference and precision

`VectorPath::prepare` uses deterministic de Casteljau subdivision. The first
split samples the midpoint of a quadratic. Cubics also sample the quarter
points because a returning cubic can pass through its start at the midpoint.
A control hull lying entirely on its chord can terminate early. These samples
keep small loops from disappearing under coarse tolerances. They do not
guarantee the topology of every feature below the chosen tolerance.

The control hull must fit within the requested local distance of the stored
chord. Authored points and their JSON representation stay in f32. The CPU
reference keeps both endpoints of each `PathEdge` in f64, including after
subdivision. This costs 32 bytes per edge, up to 128 KiB of edge payload at
4096 edges. A branch may subdivide at most 16 times. Exhausting either budget
returns an error without publishing partial geometry. The GPU tables use a local
origin before conversion to f32 to reduce cancellation at large offsets.

`PreparedPath::contains_fill` accepts f32 inputs. Use `contains_fill_f64` when
inverse transforms produce sample locations closer together than one f32
step. Both evaluate binary fill membership without allocating. Neither
computes antialiasing or stroke coverage. Preparation allocates outside the
frame loop. Clones share immutable geometry and contour ranges.

## Phase 2 offscreen comparison

Run the CPU packing tests and the native probe separately:

```sh
cargo test --locked -p mir-engine --features render --example vector_path_gpu
cargo run --locked -p mir-engine --features render --example vector_path_gpu
```

Set `WGPU_BACKEND` to `metal`, `dx12` or `vulkan` to select a backend.
Check the reported adapter. A missing adapter fails the run. The example needs
compute and fragment storage buffers. It adds no shader to game startup.

Both paths use the same local origin and four subpixel locations per pixel in
a 128×128 RGBA8 mask. The reference uses f64 winding on the original path
prepared at 0.0001 local units. A small fractional translation keeps sample
locations off coincident diagonals. The seven fixtures exercise nested
contours under both rules, a quadratic arch, a self-intersection, a cubic
with two extrema, a closed loop near 9000 and a 120-edge star. Each runs at
unit scale, rotated, and reflected with unequal scales and zoom.

- Direct evaluation elevates quadratics to cubics and splits at Y extrema in
  f64 before packing f32 controls. The fragment shader rejects noncrossing
  spans, intersects lines directly and bisects monotone curves for 20 steps.
  This is a winding prototype without Slug's band index or analytic coverage.
- The compute pass finds the closest prepared segment and signs the distance
  with winding. It overwrites a 384×384 f32 tile (576 KiB) on geometry changes.
  Transforms reuse the tile with bilinear sampling. Distance magnitude can
  include internal or cancelled contours, so use the sign for fill only.
  Sub-texel gaps and corners remain resolution dependent.
- Report mean absolute coverage error, changed pixels and maximum error.
  The probe fails above 0.001 mean error for direct or 0.005 for cached
  coverage, or if a pixel with a uniform fully inside/outside 3×3 reference
  neighborhood changes. These are fixture checks, not general quality bounds.

GPU microseconds are per-pass medians of five repetitions after one warmup.
The base view forces regeneration each time to isolate the cost of an edit.
For unchanged geometry compare direct with cached draw time alone. For a
changed path include generation and consider the separate CPU preparation
and binding costs. Each measured pass is submitted separately and completes
before the next one starts. This avoids counting overlapping GPU stages
twice. The draw order alternates, and counter resolution runs after all
samples complete. Each median requires five valid intervals. Missing samples,
reversed or invalid counters and zero medians produce an unknown time.
The probe synchronizes for readback and allocates diagnostic buffers. It does
not measure whole-frame latency or certify runtime zero allocation. Strokes
are rejected. No automatic quality or performance threshold is selected.

## Scene verification

```sh
cargo test --locked -p mir-engine --features render --lib vector
cargo test --locked -p mir-engine --features render --lib render::vector::gpu_vector_scene -- --ignored --exact --nocapture
```

The second command requires a native adapter. Check its backend and whether
distance tiles are supported. It compares editor, Play and packaged pixels,
tests a hole, a quadratic stroke with a round end, cache reuse, zoom and the
direct override. Verify rendering allocations separately with the
`runtime_allocations` example and a path-bearing replay. Compare every state
hash to the headless run. Run native device and browser checks on the same
revision. Software Vulkan and Wasm compilation have separate coverage.
