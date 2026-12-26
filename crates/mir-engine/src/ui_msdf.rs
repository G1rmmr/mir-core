//! Bounded, deterministic, linear multi-channel glyph distance fields.
//! Curves are adaptively flattened at atlas resolution; edges are colored at
//! corners, not at every flattened segment. Alpha stores the true signed distance.
use base64::{Engine, engine::general_purpose::STANDARD};
use glam::Vec2;
use serde::{Deserialize, Serialize};
use skrifa::{
    FontRef, MetadataProvider,
    instance::Size,
    outline::{
        DrawSettings, OutlinePen,
        pen::{ControlBoundsPen, PathStyle},
    },
    raw::TableProvider,
};
use std::collections::BTreeSet;

/// Pixels per em at the baked atlas scale.
pub const EM: f32 = 32.;
/// Signed distance in atlas pixels from the contour to either encoding limit.
pub const RANGE: f32 = 4.;
/// Side length in pixels of one square glyph tile.
pub const CELL: u32 = 48;
/// Number of glyph tiles in an atlas row.
pub const COLUMNS: u32 = 16;
/// Maximum number of unique glyphs baked into a font page.
pub const MAX_GLYPHS: usize = 192;
const MAX_EDGES: usize = 256;
const CHANNELS: [u8; 3] = [0b110, 0b101, 0b011];

/// Plane rectangle in atlas pixels relative to the shaped glyph's baseline.
/// Y increases down. The tile starts at the corresponding grid cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Glyph {
    /// Glyph index in the packaged font, independent of the Unicode code point.
    pub id: u16,
    /// Horizontal offset from the glyph origin to the padded left edge.
    pub left: i16,
    /// Vertical offset from the baseline to the padded top edge, positive downward.
    pub top: i16,
    /// Width in pixels of the populated tile region, including padding.
    pub width: u8,
    /// Height in pixels of the populated tile region, including padding.
    pub height: u8,
}

/// One page per packaged font, indexed by font-relative glyph ID, not Unicode.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Atlas {
    /// Glyphs in ascending ID order, one per tile in row-major order.
    pub glyphs: Vec<Glyph>,
    /// Raw linear RGBA8 in row-major order, encoded as base64 for JSON.
    pub rgba: String,
}

impl Atlas {
    /// Returns the page width and height in pixels, with at least one tile row.
    pub fn dimensions(&self) -> [u32; 2] {
        [
            CELL * COLUMNS,
            CELL * (self.glyphs.len().max(1) as u32).div_ceil(COLUMNS),
        ]
    }

    /// Validates the glyph metadata and decodes the linear RGBA8 page.
    pub fn decode(&self) -> Result<Vec<u8>, String> {
        if self.glyphs.len() > MAX_GLYPHS
            || self.glyphs.windows(2).any(|g| g[0].id >= g[1].id)
            || self.glyphs.iter().any(|g| {
                g.id == 0
                    || g.width == 0
                    || g.height == 0
                    || u32::from(g.width) > CELL
                    || u32::from(g.height) > CELL
                    || (i32::from(g.left)).abs() > 256
                    || (i32::from(g.top)).abs() > 256
            })
        {
            return Err("Invalid MSDF glyph atlas metadata".into());
        }
        let [w, h] = self.dimensions();
        let expected = (w * h * 4) as usize;
        if self.rgba.len() != expected.div_ceil(3) * 4 {
            return Err("Invalid MSDF glyph atlas byte count".into());
        }
        let pixels = STANDARD
            .decode(&self.rgba)
            .map_err(|_| "Invalid MSDF atlas encoding")?;
        if pixels.len() != expected {
            return Err("Invalid MSDF glyph atlas byte count".into());
        }
        Ok(pixels)
    }

    /// Returns the glyph and the pixel coordinates of its tile origin, if present.
    pub fn glyph(&self, id: u16) -> Option<(Glyph, [u32; 2])> {
        let i = self.glyphs.binary_search_by_key(&id, |g| g.id).ok()?;
        Some((
            self.glyphs[i],
            [(i as u32 % COLUMNS) * CELL, (i as u32 / COLUMNS) * CELL],
        ))
    }
}

/// Check the page count and encoded storage before handing data to a renderer.
pub fn validate_pages(pages: &[Option<Atlas>], font_count: usize) -> Result<(), String> {
    if !pages.is_empty() && (pages.len() != font_count || font_count > crate::ui_font::MAX_UI_FONTS)
    {
        return Err("MSDF atlas count does not match packaged fonts".into());
    }
    for page in pages.iter().flatten() {
        page.decode()?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct Edge {
    a: Vec2,
    b: Vec2,
    mask: u8,
}
#[derive(Default)]
struct Outline {
    edges: Vec<Edge>,
    contours: Vec<usize>,
    bounds: ControlBoundsPen,
    first: Vec2,
    last: Vec2,
    scale: f32,
    overflow: bool,
}
impl Outline {
    fn point(&self, x: f32, y: f32) -> Vec2 {
        Vec2::new(x, -y) * self.scale
    }
    fn line(&mut self, b: Vec2) {
        if self.overflow {
            return;
        }
        if self.last.distance_squared(b) > 1e-8 {
            if self.edges.len() < MAX_EDGES {
                self.edges.push(Edge {
                    a: self.last,
                    b,
                    mask: 7,
                });
            } else {
                self.overflow = true;
            }
        }
        self.last = b;
    }
    fn quadratic(&mut self, a: Vec2, b: Vec2, c: Vec2, depth: u8) {
        if self.overflow {
            return;
        }
        if depth == 8 || (a - 2. * b + c).length_squared() <= 0.04 {
            self.line(c);
        } else {
            let ab = (a + b) * 0.5;
            let bc = (b + c) * 0.5;
            let mid = (ab + bc) * 0.5;
            self.quadratic(a, ab, mid, depth + 1);
            self.quadratic(mid, bc, c, depth + 1);
        }
    }
    fn cubic(&mut self, a: Vec2, b: Vec2, c: Vec2, d: Vec2, depth: u8) {
        if self.overflow {
            return;
        }
        if depth == 8
            || (a - 2. * b + c)
                .length_squared()
                .max((b - 2. * c + d).length_squared())
                <= 0.04
        {
            self.line(d);
        } else {
            let ab = (a + b) * 0.5;
            let bc = (b + c) * 0.5;
            let cd = (c + d) * 0.5;
            let l = (ab + bc) * 0.5;
            let r = (bc + cd) * 0.5;
            let m = (l + r) * 0.5;
            self.cubic(a, ab, l, m, depth + 1);
            self.cubic(m, r, cd, d, depth + 1);
        }
    }
    fn color(&mut self) {
        for (i, &start) in self.contours.iter().enumerate() {
            let end = self
                .contours
                .get(i + 1)
                .copied()
                .unwrap_or(self.edges.len());
            if start == end {
                continue;
            }
            let edges = &mut self.edges[start..end];
            let n = edges.len();
            let corners: Vec<_> = (0..n)
                .filter(|&k| {
                    let prev = edges[(k + n - 1) % n];
                    let cur = edges[k];
                    (prev.b - prev.a)
                        .normalize()
                        .dot((cur.b - cur.a).normalize())
                        < 0.82
                })
                .collect();
            if corners.len() < 2 {
                continue;
            }
            for (j, &corner) in corners.iter().enumerate() {
                let next = corners.get(j + 1).copied().unwrap_or(corners[0] + n);
                let color = if j + 1 == corners.len() && j % 2 == 0 {
                    2
                } else {
                    j % 2
                };
                for k in corner..next {
                    edges[k % n].mask = CHANNELS[color];
                }
            }
        }
    }
}
impl OutlinePen for Outline {
    fn move_to(&mut self, x: f32, y: f32) {
        if self.contours.len() >= MAX_EDGES {
            self.overflow = true;
            return;
        }
        self.bounds.move_to(x, y);
        self.contours.push(self.edges.len());
        self.first = self.point(x, y);
        self.last = self.first;
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.bounds.line_to(x, y);
        self.line(self.point(x, y));
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.bounds.quad_to(x1, y1, x, y);
        self.quadratic(self.last, self.point(x1, y1), self.point(x, y), 0);
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.bounds.curve_to(x1, y1, x2, y2, x, y);
        self.cubic(
            self.last,
            self.point(x1, y1),
            self.point(x2, y2),
            self.point(x, y),
            0,
        );
    }
    fn close(&mut self) {
        self.line(self.first);
    }
}

fn encode(distance: f32) -> u8 {
    ((0.5 + distance / (2. * RANGE)).clamp(0., 1.) * 255.).round() as u8
}

fn field(edges: &[Edge], p: Vec2) -> [u8; 4] {
    let mut winding = 0i32;
    let mut best = [f32::INFINITY; 4];
    let mut corrected = [f32::INFINITY; 3];
    for edge in edges {
        let v = edge.b - edge.a;
        let q = p - edge.a;
        let t = q.dot(v) / v.length_squared();
        let distance = (q - v * t.clamp(0., 1.)).length();
        best[3] = best[3].min(distance);
        // A line's endpoint pseudo-distance preserves corners when its supporting
        // line is the nearest continuation; true distance remains in alpha.
        let pseudo = if !(0.0..=1.0).contains(&t) {
            q.perp_dot(v).abs() / v.length()
        } else {
            distance
        };
        for (c, dst) in best[..3].iter_mut().enumerate() {
            if edge.mask & (1 << c) != 0 && distance < *dst {
                *dst = distance;
                corrected[c] = pseudo;
            }
        }
        if (edge.a.y <= p.y && p.y < edge.b.y) || (edge.b.y <= p.y && p.y < edge.a.y) {
            let x = edge.a.x + (p.y - edge.a.y) * v.x / v.y;
            if x > p.x {
                winding += if v.y > 0. { 1 } else { -1 };
            }
        }
    }
    let sign = if winding != 0 { 1. } else { -1. };
    // Never allow distant supporting lines to dominate the true edge field.
    let exact = best[3];
    best[..3].copy_from_slice(&corrected);
    best.map(|d| encode(sign * d.max(exact * 0.5).min(exact + RANGE)))
}

/// Build a page from Latin/number/punctuation plus explicitly requested glyphs.
/// Glyphs outside the bounded cell/outline budget are intentionally omitted.
pub fn build(font: &[u8], extra: impl IntoIterator<Item = char>) -> Result<Atlas, String> {
    const INVALID_FONT: &str = "Cannot parse font for MSDF atlas";
    let face = FontRef::from_index(font, 0).map_err(|_| INVALID_FONT)?;
    let units = face.head().map_err(|_| INVALID_FONT)?.units_per_em();
    let count = face.maxp().map_err(|_| INVALID_FONT)?.num_glyphs();
    if !(16..=16384).contains(&units) || count == 0 || face.hhea().is_err() {
        return Err(INVALID_FONT.into());
    }
    // UI captions use cosmic-text Attrs::new() (Weight::NORMAL). Swash applies
    // that value to the variable wght axis, rather than using the font's default
    // instance. Bake the same instance so switching tiers does not change weight.
    // Skrifa clamps to the axis range and ignores axes absent from static fonts.
    let location = face.axes().location([("wght", 400.)]);
    let charmap = face.charmap();
    let outlines = face.outline_glyphs();
    let mut ids = BTreeSet::new();
    for ch in ('!'..='~').chain(extra) {
        if let Some(glyph) = charmap.map(ch)
            && let Ok(id) = u16::try_from(glyph.to_u32())
            && (1..count).contains(&id)
        {
            ids.insert(id);
        }
        if ids.len() >= MAX_GLYPHS {
            break;
        }
    }
    let mut glyphs = Vec::new();
    let mut tiles = Vec::new();
    for id in ids {
        let Some(glyph) = outlines.get(id.into()) else {
            continue;
        };
        let mut outline = Outline {
            scale: EM / f32::from(units),
            ..Default::default()
        };
        // Preserve contour start order when a TrueType contour begins off-curve.
        let settings = DrawSettings::unhinted(Size::unscaled(), &location)
            .with_path_style(PathStyle::HarfBuzz);
        if glyph.draw(settings, &mut outline).is_err()
            || outline.overflow
            || outline.edges.is_empty()
        {
            continue;
        }
        let Some(bounds) = outline.bounds.bounding_box() else {
            continue;
        };
        // Atlas v1 uses integral control bounds in font units before scaling.
        let coords = [bounds.x_min, bounds.y_min, bounds.x_max, bounds.y_max].map(f32::trunc);
        let valid = f32::from(i16::MIN)..=f32::from(i16::MAX);
        if !coords.iter().all(|v| valid.contains(v)) {
            continue;
        }
        let [x_min, y_min, x_max, y_max] = coords;
        let pad = RANGE + 1.;
        let left = (x_min * outline.scale - pad).floor();
        let top = (-y_max * outline.scale - pad).floor();
        let right = (x_max * outline.scale + pad).ceil();
        let bottom = (-y_min * outline.scale + pad).ceil();
        let (w, h) = ((right - left) as u32, (bottom - top) as u32);
        if w == 0 || h == 0 || w > CELL || h > CELL || left.abs() > 256. || top.abs() > 256. {
            continue;
        }
        outline.color();
        let mut tile = vec![0; (CELL * CELL * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * CELL + x) * 4) as usize;
                tile[i..i + 4].copy_from_slice(&field(
                    &outline.edges,
                    Vec2::new(left + x as f32 + 0.5, top + y as f32 + 0.5),
                ));
            }
        }
        glyphs.push(Glyph {
            id,
            left: left as i16,
            top: top as i16,
            width: w as u8,
            height: h as u8,
        });
        tiles.push(tile);
    }
    let mut atlas = Atlas {
        glyphs,
        rgba: String::new(),
    };
    let [w, h] = atlas.dimensions();
    let mut pixels = vec![0; (w * h * 4) as usize];
    for (i, tile) in tiles.iter().enumerate() {
        let x = (i as u32 % COLUMNS) * CELL;
        let y = (i as u32 / COLUMNS) * CELL;
        for row in 0..CELL {
            let dst = (((y + row) * w + x) * 4) as usize;
            let src = (row * CELL * 4) as usize;
            pixels[dst..dst + (CELL * 4) as usize]
                .copy_from_slice(&tile[src..src + (CELL * 4) as usize]);
        }
    }
    atlas.rgba = STANDARD.encode(pixels);
    Ok(atlas)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn deterministic_page_and_linear_distance() {
        let font = include_bytes!("../tests/fixtures/ui-fonts/latin.ttf");
        let atlas = build(font, []).unwrap();
        assert_eq!(atlas, build(font, []).unwrap());
        let pixels = atlas.decode().unwrap();
        assert!(!atlas.glyphs.is_empty());
        assert!(pixels.chunks_exact(4).any(|p| p[3] > 128));
        assert!(pixels.chunks_exact(4).any(|p| p[3] < 128));
        let mut bad = atlas;
        bad.rgba.pop();
        assert!(bad.decode().is_err());
    }
    #[test]
    fn variable_weight_matches_normal_static_instance() {
        // Original geometric fixture: the variable font defaults to a thin
        // 70-unit stem; normal weight has a 330-unit stem.
        let variable = include_bytes!("../tests/fixtures/ui-fonts/weight-variable.ttf");
        let regular = include_bytes!("../tests/fixtures/ui-fonts/weight-regular.ttf");
        let default_bounds = |font: &[u8]| {
            let face = FontRef::new(font).unwrap();
            let id = face.charmap().map('A').unwrap();
            face.glyph_metrics(Size::unscaled(), skrifa::instance::LocationRef::default())
                .bounds(id)
                .unwrap()
        };
        assert_ne!(
            default_bounds(variable),
            default_bounds(regular),
            "fixture must have a non-normal default"
        );
        let baked = build(variable, []).unwrap();
        assert!(!baked.glyphs.is_empty());
        assert_eq!(baked, build(regular, []).unwrap());
    }

    #[test]
    fn winding_handles_holes() {
        let mut path = Outline {
            scale: 1.,
            ..Default::default()
        };
        for (a, b, c, d) in [
            (Vec2::ZERO, Vec2::X * 10., Vec2::splat(10.), Vec2::Y * 10.),
            (
                Vec2::splat(3.),
                Vec2::new(3., 7.),
                Vec2::splat(7.),
                Vec2::new(7., 3.),
            ),
        ] {
            path.move_to(a.x, -a.y);
            path.line(b);
            path.line(c);
            path.line(d);
            path.close();
        }
        path.color();
        assert!(field(&path.edges, Vec2::splat(5.))[3] < 128);
        assert!(field(&path.edges, Vec2::splat(1.))[3] > 128);
    }
}
