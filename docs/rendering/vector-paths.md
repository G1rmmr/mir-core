# Bézier vector paths (implementation in progress)

The rendering 14/18 work extends the [planar shape coordinate
contract](planar-shapes.md). It is independent of glyph shaping and does not
change an existing scene, package or replay. The first implementation in
`mir_engine::vector_path` defines the authoring contract and a reference
geometry preparation path. It is **not yet** a drawable `Shape`, an exported
player capability or a GPU renderer.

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
  entity/parent transforms. The future renderer must transform geometry and
  stroke together, including under nonuniform or negative scale.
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
  These are authored parameters; their coverage is not implemented yet.
- The deserializer bounds the command sequence during reading and validates
  the same rules as the constructor. Future scene/package integration also
  needs an aggregate path edge/byte budget across scenes, prefabs and dynamic
  entities, and a new native/web player capability marker.

## Rendering alternatives and planned decision

| Approach | Work and data | Trade-offs |
| --- | --- | --- |
| Direct curve evaluation (Slug family) | Candidate curve table plus spatial bands; fragment work scales with candidate segments and covered pixels | No pre-baked pixel field; preserves curve geometry at high zoom, but needs robust roots, winding and antialiasing. Dense paths or large bounds need a bounded fallback. |
| GPU-generated SDF | Evaluate distance and inside/outside into a bounded tile, then sample it while drawing | Generation cost and cache memory depend on tile resolution and path edits; sampling is cheap for repeated static geometry. Resolution changes, corners, narrow gaps and nonuniform scale need explicit quality checks. |
| Prepared linear edges | Bounded subdivision during setup, CPU reference winding over directed edges | Simple reproducible baseline; geometric error depends on tolerance, and per-sample work is linear in edge count. Not a resolution-independent GPU solution. |
| 12/18 UI MSDF | Packaged glyph distance pages, shaped glyph IDs, cached captions | Retain for text; this path must not require glyph atlases or font shaping for arbitrary scene artwork. |

Direct evaluation is the initial GPU candidate, not a measured winner. The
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
returns an error without publishing partial geometry. Future GPU packing
must budget for rounding, for example by using a nearby local origin.

`PreparedPath::contains_fill` accepts f32 inputs. Use `contains_fill_f64` when
inverse transforms produce sample locations closer together than one f32
step. Both evaluate binary fill membership without allocating. Neither
computes antialiasing or stroke coverage. Preparation allocates outside the
frame loop. Clones share immutable geometry and contour ranges.

## Integration and acceptance gates

1. Compare a direct GPU curve/winding prototype and bounded GPU distance-field
   generation against the reference on identical authored fixtures. Record
   output error, setup cost, GPU time, memory and screen coverage for simple,
   complex, reused and changing paths; choose thresholds only after measuring.
2. Implement stroke coverage and conservative bounds/culling under size,
   rotation, scale and parent transforms. Verify holes, cusps, endpoints,
   intersections, zoom, reflections and unequal-axis scale against independent
   expected masks. Use a bounded fallback rather than silently dropping paths.
3. Introduce a scene Shape and player capability only when native and web
   renderers, picking and package validation are connected. Keep old package
   and basic-shape serialization unchanged. Reserve all geometry/cache
   capacities before play and validate dynamic pool exhaustion.
4. Test old replay/checkpoint hashes and path-bearing replays, zero heap
   allocations after preparation, and actual Metal, DX12/Vulkan and supported
   Chrome/Safari output. Linux software/virtual GPU results count separately
   from physical GPU evidence. Report exact revision and backend for each test.

Do not mark the rendering feature complete based on the authoring tests alone.
