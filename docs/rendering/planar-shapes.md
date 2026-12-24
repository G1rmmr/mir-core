# Planar shapes

A visual may draw a solid primitive without loading any image. Set its `shape` to one
of these JSON values:

```json
{"line":{"from":[-1,0],"to":[1,0],"width":0.1}}
{"polyline":{"points":[[-1,0],[0,1],[1,0]],"width":0.1}}
{"polygon":{"points":[[-1,-1],[1,-1],[0,1]]}}
{"circle":{"radius":1}}
```

Coordinates and stroke widths use the visual's local XY space. Set `visual.size` to
`[1,1,1]` to use those units directly. The size multiplies the geometry before the
entity's transform, including parent transforms. A nonuniform scale turns a circle
into an ellipse. The visual's color, blend, draw layer and sort order work as they do
for a sprite. The editor's world picking tests the rendered geometry.

Lines and open polylines use flat end caps. Polyline joins have a miter limit of four
half-widths. A crossing stroke can cover the same area multiple times and is blended
accordingly. Polygons may be concave and use either winding, but must be simple
(no crossing or touching edges, straight consecutive edges, or repeated closing
point). The point count is 2–32 for polylines or 3–32 for polygons. Coordinates are
finite in [-10000,10000], and radius and width are in [0.0001,10000]. Adjacent points
must be at least 0.0001 apart. A polyline cannot reverse at a join.

These are drawable geometry. Sprite-only features (texture, texture region, sprite
animation, sprite material program, sprite pivot and mirroring, water, UI and animated dash ribbons) cannot be applied directly.
A rigid body may use a planar visual with an independently authored physics v2
collider. The visual does not generate a collider. Its light-blocking geometry uses
convex tessellated pieces (a 20-point outline for a circle). Existing sprite and cube
documents retain their string-valued shape field. Export a package that uses
planar shapes with a player advertising `MIR_PLANAR_SHAPES_1`.

The renderer tessellates polygons and strokes into the existing quad buffer with
bounded stack scratch space, draws circles with the built-in disc mask and reserves
geometry buffer capacity during package preparation.
