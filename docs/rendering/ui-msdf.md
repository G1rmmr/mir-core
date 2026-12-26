# Distance-field UI labels

MIR's compiler bakes a bounded multi-channel signed-distance page for each
packaged OpenType/TrueType font. The page is addressed by shaped glyph ID, not by
Unicode code point. Latin printable ASCII is considered first, then characters
in authored captions and their English alternatives. Unsupported outlines,
large glyphs and glyphs above the page budget are omitted.

Skrifa reads unhinted outlines in font units. Existing packages keep their
serialized pages. Rebuilding may change individual distance samples because
font parsers can interpolate curves differently. The workspace and standalone
runner forward cosmic-text's fontdb 0.23 API to 0.24 through `compat/fontdb`.
Remove the adapter and both Cargo patches when cosmic-text accepts 0.24.

The v1 representation is 32 pixels per em, four texels of signed distance on
either side of the contour, 48×48 cells, and up to 192 glyphs per font. RGB
contains the three corner-colored distance channels; alpha contains the true
signed distance for diagnostics. Curves are flattened at atlas resolution
before calculating distances. This is MIR's bounded approximation, not
bit-for-bit msdfgen output. The package stores raw **linear** RGBA8 bytes in
base64, with checked dimensions, sorted glyph IDs and baseline-relative bounds.

## Rendering

The same cosmic-text shaping, font order and line layout are used for both
paths. A large label whose shaped glyphs are all in the baked pages is composed
into a cached linear distance texture. It is uploaded as Rgba8Unorm, not an
sRGB texture. The built-in WGSL evaluates the median RGB distance and
UV derivatives for screen-pixel antialiasing. The current implementation
reuses the existing per-control texture cache rather than adding per-glyph GPU
instances and changing the draw-capacity contract.

Text fields, buttons, system-font captions, small captions, unsupported
clusters, and small Hangul remain on their original raster path. A mixed label
with any missing glyph falls back as a whole so its shaping and spacing do not
change. IME and text editing do not enter the distance-field path. Variable-font pages
select the same normal (400) weight as the raster shaper, clamped to the
font's weight axis range; static font outlines are unchanged.

A label can optionally specify an outline:

```json
"outline": { "width_px": 2, "color": [0, 0, 0] }
```

Width is 0–3 screen pixels; color is sRGB. The effective width is limited by the
available distance range. Raster fallback does not add the outline. Changing
the outline does not invalidate the caption texture. Old project/package
files omit the field and retain their previous behavior. Exporting a project
with packaged fonts or an outline requires a player advertising the new
MSDF capability, rather than silently generating a package the old player
cannot read.

`Renderer::ui_msdf_stats()` reports decoded atlas pixel bytes, current cached
caption GPU pixel bytes, and cumulative distance-caption uploads since the font
or page set was loaded. It excludes allocator/driver overhead, other textures,
and the package's serialized base64 bytes. Unchanged cached captions reuse
the existing texture, including changes in tint, outline and large-label zoom
when the normalized aspect ratio is unchanged. Large labels use a stable
96-pixel-tier distance texture. A new caption, aspect ratio or fallback tier
can still construct/upload a texture; native deployment prewarms authored
captions within its existing budget.

## Examples and regression

`cargo test -p mir-engine --features render --lib ui_` checks page generation,
fallback and existing raster hashes. `cargo test -p mir-compiler --lib
build_embeds_deterministic_msdf_pages_and_reopens_package` checks the compiled
package. The ignored native adapter test
`render::tests::msdf_gpu_outline_and_cache` compares visible outline output and
upload counts. It must run on a real adapter to count as GPU evidence.
