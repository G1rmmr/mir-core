//! Sparse orthogonal map in world units. Empty cells consume no project space.
pub mod chunks;
mod sprite_layer;
use serde::{Deserialize, Serialize};
pub use sprite_layer::{convert_decoration, matching_decoration};
use std::collections::BTreeSet;
use uuid::Uuid;
/// Maximum number of tiles a map may hold; scene validation and [`paint`] reject more.
pub const MAX_TILES: usize = 8192;
/// Integer cell coordinates `[x, y]`; on the unit grid each cell spans one world unit.
pub type Cell = [i16; 2];
/// Identifier of a tile layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Layer {
    /// Built-in background layer, non-solid by default.
    Background,
    /// Built-in ground layer, solid by default.
    Ground,
    /// Additional layer identified by number.
    Custom(u16),
}
/// Authored settings of one tile layer in a scene.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LayerInfo {
    /// Sprite grid geometry; `None` (the default) uses the shared one-world-unit grid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grid: Option<SpriteGrid>,
    /// Explicit draw depth for 2D stacking; `None` (the default) derives it from the grid depth or layer order. Must be finite.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack_depth: Option<f32>,
    /// Layer identifier, unique within the scene.
    pub id: Layer,
    /// Display name: 1-40 characters, not blank, without control characters.
    pub name: String,
    /// Whether the layer's tiles generate ground colliders.
    pub solid: bool,
    /// Whether the layer's tiles are drawn.
    pub visible: bool,
    /// Whether the editor refuses to paint on the layer.
    pub locked: bool,
    /// Whether sprites on the layer with the same order are painted from top to bottom
    /// by world Y, so lower sprites cover higher ones.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub y_sort: bool,
}
/// A sprite-derived orthogonal layer. Origin denotes the lower left of cell (0, 0).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpriteGrid {
    /// World position of the lower left of cell (0, 0).
    pub origin: [f32; 2],
    /// Distance between neighbouring cells in world units; at least 0.0001.
    pub pitch: [f32; 2],
    /// Drawn size of each tile in world units; at least 0.0001.
    pub size: [f32; 2],
    /// Depth of the layer's tiles; also their draw depth when `stack_depth` is unset.
    pub depth: f32,
    /// RGBA tint for the layer's tiles, each channel in 0-1.
    pub color: [f32; 4],
    /// Linear diffuse reflectance for indirect light, each channel in 0-1; `None` keeps the vertex color.
    pub bounce_albedo: Option<[f32; 3]>,
}
impl SpriteGrid {
    fn valid(self) -> bool {
        self.origin
            .into_iter()
            .chain([self.depth])
            .all(f32::is_finite)
            && self
                .pitch
                .into_iter()
                .chain(self.size)
                .all(|x| x.is_finite() && x >= 0.0001)
            && (0..2).all(|axis| {
                (self.origin[axis].abs() + self.pitch[axis] * 32769. + self.size[axis]).is_finite()
            })
            && self
                .color
                .into_iter()
                .chain(self.bounce_albedo.into_iter().flatten())
                .all(|x| (0.0..=1.0).contains(&x))
    }
    /// Returns the cell containing a world position, using the unit grid when `grid` is `None`.
    pub fn cell(grid: Option<Self>, world: [f32; 2]) -> Cell {
        let (origin, pitch) = grid.map_or(([0.; 2], [1.; 2]), |g| (g.origin, g.pitch));
        std::array::from_fn(|i| ((world[i] - origin[i]) / pitch[i]).floor() as i16)
    }
}
impl LayerInfo {
    pub(crate) fn draw_depth(&self, order: usize) -> f32 {
        self.stack_depth
            .unwrap_or_else(|| self.spatial_depth(order))
    }

    fn spatial_depth(&self, order: usize) -> f32 {
        self.grid
            .map_or(-0.5 + order as f32 * 0.01, |grid| grid.depth)
    }

    /// Returns the four corners of a cell's tile quad in world units, counterclockwise from lower left; `order` is the layer's index in the scene.
    pub fn corners(&self, cell: Cell, order: usize) -> [[f32; 3]; 4] {
        self.corners_for_view(cell, order, true)
    }

    pub(crate) fn corners_for_view(&self, cell: Cell, order: usize, planar: bool) -> [[f32; 3]; 4] {
        let [x, y] = cell.map(f32::from);
        let (cx, cy, w, h) = match self.grid {
            Some(g) => (
                g.origin[0] + (x + 0.5) * g.pitch[0],
                g.origin[1] + (y + 0.5) * g.pitch[1],
                g.size[0],
                g.size[1],
            ),
            None => (x + 0.5, y + 0.5, 1., 1.),
        };
        let z = if planar {
            self.draw_depth(order)
        } else {
            self.spatial_depth(order)
        };
        [
            [cx - w / 2., cy - h / 2., z],
            [cx + w / 2., cy - h / 2., z],
            [cx + w / 2., cy + h / 2., z],
            [cx - w / 2., cy + h / 2., z],
        ]
    }
    /// Returns the tile tint: the grid color, white for textured unit-grid tiles, or the layer's default color.
    pub fn color(&self, texture: Option<Uuid>) -> [f32; 4] {
        self.grid.map_or_else(
            || {
                if texture.is_some() {
                    [1.; 4]
                } else {
                    self.id.color()
                }
            },
            |g| g.color,
        )
    }
}

const DEFAULT_LAYERS: [(Layer, &str, bool); 2] = [
    (Layer::Background, "Background", false),
    (Layer::Ground, "Ground", true),
];

/// Returns the default Background and Ground layers.
pub fn defaults() -> Vec<LayerInfo> {
    DEFAULT_LAYERS
        .into_iter()
        .map(|(id, name, solid)| LayerInfo {
            grid: None,
            stack_depth: None,
            id,
            name: name.into(),
            solid,
            visible: true,
            locked: false,
            y_sort: false,
        })
        .collect()
}
pub(crate) fn default_layers(layers: &[LayerInfo]) -> bool {
    layers.len() == DEFAULT_LAYERS.len()
        && layers
            .iter()
            .zip(DEFAULT_LAYERS)
            .all(|(layer, (id, name, solid))| {
                layer.id == id
                    && layer.name == name
                    && layer.solid == solid
                    && layer.visible
                    && !layer.locked
                    && layer.grid.is_none()
                    && layer.stack_depth.is_none()
                    && !layer.y_sort
            })
}
/// Check the layer IDs, names and drawing grids used by a tile map.
pub fn validate_layers(layers: &[LayerInfo]) -> Result<(), String> {
    let mut ids = BTreeSet::new();
    if layers.is_empty()
        || layers.len() > 32
        || layers.iter().any(|l| {
            l.grid.is_some_and(|g| !g.valid())
                || l.stack_depth.is_some_and(|depth| !depth.is_finite())
                || !ids.insert(l.id)
                || l.name.trim().is_empty()
                || l.name.chars().count() > 40
                || l.name.chars().any(char::is_control)
        })
    {
        return Err("Map needs 1-32 uniquely identified, named layers".into());
    }
    Ok(())
}

/// Assigns every layer an explicit stack depth in ascending order, keeping the existing depth range and spacing coincident layers at least 0.01 apart.
pub fn apply_2d_stack_order(layers: &mut [LayerInfo]) {
    // Reuse the existing depth range. Spread coincident layers enough for the depth buffer.
    let mut depths: Vec<_> = layers
        .iter()
        .enumerate()
        .map(|(i, layer)| layer.draw_depth(i))
        .collect();
    depths.sort_unstable_by(f32::total_cmp);
    let mut previous = f32::NEG_INFINITY;
    for (layer, depth) in layers.iter_mut().zip(depths) {
        previous = depth.max(previous + 0.01);
        layer.stack_depth = Some(previous);
    }
}
impl Layer {
    /// Returns the fixed depth used by [`Tile::corners`]; scene drawing uses [`LayerInfo::corners`] instead.
    pub fn depth(self) -> f32 {
        match self {
            Self::Background => -0.12,
            Self::Ground | Self::Custom(_) => -0.06,
        }
    }
    /// Returns the default RGBA color of untextured tiles on this layer.
    pub fn color(self) -> [f32; 4] {
        match self {
            Self::Background => [0.24, 0.34, 0.43, 1.],
            Self::Ground | Self::Custom(_) => [0.35, 0.56, 0.51, 1.],
        }
    }
}
/// One painted tile in a scene.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tile {
    /// Cell the tile occupies on its layer's grid.
    pub cell: Cell,
    /// Layer the tile belongs to.
    pub layer: Layer,
    /// Texture asset drawn on the tile; `None` (the default) draws a flat color.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub texture: Option<Uuid>,
    /// Pixel rectangle on the texture, also applied to every frame of an animated tile.
    /// Omit to draw the whole texture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<crate::texture::TextureRegion>,
}
impl Tile {
    /// Returns the corners of the tile's unit quad in world units, counterclockwise from lower left.
    pub fn corners(&self) -> [[f32; 3]; 4] {
        let [x, y] = self.cell.map(f32::from);
        let z = self.layer.depth();
        [
            [x, y, z],
            [x + 1., y, z],
            [x + 1., y + 1., z],
            [x, y + 1., z],
        ]
    }
}
/// Paints or erases `cells` on `layer`, replacing existing tiles there.
///
/// Fails without changing `tiles` when the stroke or the resulting map exceeds [`MAX_TILES`].
pub fn paint(
    tiles: &mut Vec<Tile>,
    layer: Layer,
    cells: &BTreeSet<Cell>,
    erase: bool,
    texture: Option<Uuid>,
) -> Result<(), String> {
    paint_with_region(tiles, layer, cells, erase, texture, None)
}

/// Paints an optional pixel rectangle from a shared texture, or erases the selected cells.
/// The project checks the rectangle against the actual texture and its animation frames.
/// An invalid stroke leaves the previous tiles untouched.
pub fn paint_with_region(
    tiles: &mut Vec<Tile>,
    layer: Layer,
    cells: &BTreeSet<Cell>,
    erase: bool,
    texture: Option<Uuid>,
    region: Option<crate::texture::TextureRegion>,
) -> Result<(), String> {
    if !erase && let Some(region) = region {
        if texture.is_none() {
            return Err("A tile region requires a texture".into());
        }
        let limit = crate::texture::MAX_TEXTURE_SIDE;
        region.validate(limit, limit)?;
    }
    if cells.len() > MAX_TILES {
        return Err("Tile stroke exceeds map budget".into());
    }
    let kept = tiles
        .iter()
        .filter(|t| t.layer != layer || !cells.contains(&t.cell))
        .count();
    if kept + if erase { 0 } else { cells.len() } > MAX_TILES {
        return Err("Tile map capacity exceeded".into());
    }
    tiles.retain(|t| t.layer != layer || !cells.contains(&t.cell));
    if !erase {
        tiles.extend(cells.iter().map(|&cell| Tile {
            cell,
            layer,
            texture,
            region,
        }));
    }
    Ok(())
}
/// Merges horizontally adjacent tiles on solid layers into collider boxes of `(center, size, restitution, friction)`, in world units with zero restitution and friction; each sprite-grid layer is merged separately.
pub fn ground_runs(tiles: &[Tile], layers: &[LayerInfo]) -> Vec<([f32; 3], [f32; 2], f32, f32)> {
    // Unit grids overlap in world coordinates and share their merged colliders.
    // A sprite layer has its own origin and pitch, so its runs are merged separately.
    let mut out = Vec::new();
    for_each_ground_run(tiles, layers, &mut Vec::new(), |center, size| {
        out.push((center, size, 0., 0.));
    });
    out
}

/// Scene-local identity of a merged horizontal tile collider. The cell range
/// is inclusive. All solid unit-grid layers share one grid (`layer: None`);
/// every sprite grid has its own layer. Reordering tiles or layers does not
/// change this identity, but editing the occupied cells may change the range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct GroundRunId {
    /// Sprite-grid layer, or the shared unit grid.
    pub layer: Option<Layer>,
    /// Y cell coordinate.
    pub row: i16,
    /// Lowest X cell coordinate in the merged run.
    pub first_column: i16,
    /// Highest X cell coordinate in the merged run.
    pub last_column: i16,
}

/// Zero groups the shared unit grid. The other keys are one-based layer indices.
pub(crate) type SolidCell = (usize, Cell);

pub(crate) fn for_each_ground_run(
    tiles: &[Tile],
    layers: &[LayerInfo],
    cells: &mut Vec<SolidCell>,
    mut visit: impl FnMut([f32; 3], [f32; 2]),
) {
    for_each_ground_run_identified(tiles, layers, cells, |_, center, size| visit(center, size));
}

pub(crate) fn for_each_ground_run_identified(
    tiles: &[Tile],
    layers: &[LayerInfo],
    cells: &mut Vec<SolidCell>,
    mut visit: impl FnMut(GroundRunId, [f32; 3], [f32; 2]),
) {
    cells.clear();
    cells.extend(tiles.iter().filter_map(|t| {
        let (index, layer) = layers
            .iter()
            .enumerate()
            .find(|(_, l)| l.id == t.layer && l.solid)?;
        Some((if layer.grid.is_some() { index + 1 } else { 0 }, t.cell))
    }));
    cells.sort_unstable_by_key(|&(key, [x, y])| (key, y, x));
    cells.dedup();
    for run in cells.chunk_by(|(ka, a), (kb, b)| {
        ka == kb && a[1] == b[1] && i32::from(b[0]) == i32::from(a[0]) + 1
    }) {
        let (key, [x, y]) = run[0];
        let grid = key.checked_sub(1).and_then(|i| layers[i].grid);
        let (origin, pitch) = grid.map_or(([0.; 2], [1.; 2]), |g| (g.origin, g.pitch));
        let width = run.len() as f32 * pitch[0];
        visit(
            GroundRunId {
                layer: key.checked_sub(1).map(|i| layers[i].id),
                row: y,
                first_column: x,
                last_column: run.last().unwrap().1[0],
            },
            [
                origin[0] + f32::from(x) * pitch[0] + width / 2.,
                origin[1] + (f32::from(y) + 0.5) * pitch[1],
                0.,
            ],
            [width, pitch[1]],
        );
    }
}

/// Split an evenly spaced atlas. Keep transparent cells out of the palette.
pub fn slice_png(bytes: &[u8], cell: u16) -> Result<Vec<(u32, u32, Vec<u8>)>, String> {
    let image = crate::texture::decode_png(bytes)?;
    let size = u32::from(cell);
    if size == 0 || image.width % size != 0 || image.height % size != 0 {
        return Err("Tile size must divide PNG width and height".into());
    }
    let mut tiles = Vec::new();
    for y in 0..image.height / size {
        for x in 0..image.width / size {
            let mut pixels = Vec::with_capacity((size * size * 4) as usize);
            for dy in 0..size {
                let start = (((size * y + dy) * image.width + size * x) * 4) as usize;
                pixels.extend_from_slice(&image.rgba[start..start + size as usize * 4]);
            }
            if pixels.as_chunks::<4>().0.iter().all(|p| p[3] == 0) {
                continue;
            }
            if tiles.len() == crate::texture::MAX_TEXTURES {
                return Err("Tile set exceeds 128 nonempty cells".into());
            }
            let mut png = Vec::new();
            {
                let mut encoder = png::Encoder::new(&mut png, size, size);
                encoder.set_color(png::ColorType::Rgba);
                encoder.set_depth(png::BitDepth::Eight);
                encoder
                    .write_header()
                    .map_err(|e| e.to_string())?
                    .write_image_data(&pixels)
                    .map_err(|e| e.to_string())?;
            }
            tiles.push((x, y, png));
        }
    }
    if tiles.is_empty() {
        return Err("Tile set is fully transparent".into());
    }
    Ok(tiles)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn region_paint_replaces_only_its_cells_and_preserves_legacy_tile_bytes() {
        use crate::texture::TextureRegion;

        let legacy =
            r#"{"cell":[0,1],"layer":"ground","texture":"00000000-0000-0000-0000-000000000001"}"#;
        let original: Tile = serde_json::from_str(legacy).unwrap();
        assert_eq!(serde_json::to_string(&original).unwrap(), legacy);
        let tile = original.texture;
        let layer = original.layer;
        let cells = BTreeSet::from([original.cell]);
        let region = TextureRegion {
            x: 2,
            y: 3,
            width: 4,
            height: 5,
        };
        let neighbor = Tile { cell: [1, 1], ..original };
        let previous = vec![neighbor, original];
        let mut tiles = previous.clone();
        for (texture, rect) in [
            (None, region),
            (tile, TextureRegion { width: 0, ..region }),
            (
                tile,
                TextureRegion {
                    y: u32::MAX,
                    ..region
                },
            ),
        ] {
            assert!(
                paint_with_region(&mut tiles, layer, &cells, false, texture, Some(rect)).is_err()
            );
            assert_eq!(tiles, previous);
        }
        paint_with_region(&mut tiles, layer, &cells, false, tile, Some(region)).unwrap();
        let expected = Tile {
            region: Some(region),
            ..original
        };
        assert_eq!(tiles, [neighbor, expected]);
        assert_eq!(
            serde_json::from_slice::<Tile>(&serde_json::to_vec(&expected).unwrap()).unwrap(),
            expected
        );
        let layers = defaults();
        let (before, first) = chunks::TileChunks::build(&previous, &layers, &Default::default());
        let (after, changed) = chunks::TileChunks::build(&tiles, &layers, &before);
        assert!(!changed[0].reused);
        assert_ne!(first[0].sha256, changed[0].sha256);
        assert_eq!(
            first[0].solid_geometry_sha256,
            changed[0].solid_geometry_sha256
        );
        assert_eq!(
            before.collision_runs(&layers),
            after.collision_runs(&layers)
        );

        let mut whole = tiles.clone();
        paint(&mut whole, layer, &cells, false, tile).unwrap();
        assert_eq!(whole, previous);
        paint(&mut tiles, layer, &cells, true, None).unwrap();
        assert_eq!(tiles, [neighbor]);
    }

    #[test]
    fn custom_grid_uses_the_same_cell_pitch_for_paint_and_colliders() {
        let mut layers = defaults();
        let grid = SpriteGrid {
            origin: [-5.5, -0.55],
            pitch: [0.25, 0.125],
            size: [0.22, 0.1],
            depth: 0.025,
            color: [1.; 4],
            bounce_albedo: None,
        };
        let layer = Layer::Custom(1);
        layers.push(LayerInfo {
            id: layer,
            name: "Boards".into(),
            grid: Some(grid),
            stack_depth: None,
            visible: true,
            locked: false,
            y_sort: false,
            solid: true,
        });
        let cells = BTreeSet::from([[-1, 0], [0, 0], [1, 0]]);
        let mut tiles = Vec::new();
        paint(&mut tiles, layer, &cells, false, None).unwrap();
        assert_eq!(SpriteGrid::cell(Some(grid), [-5.51, -0.50]), [-1, 0]);
        let runs = ground_runs(&tiles, &layers);
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].1, [0.75, 0.125]);
        assert!((runs[0].0[0] + 5.375).abs() < 0.00001);
        assert!((runs[0].0[1] + 0.4875).abs() < 0.00001);
        let mut ids = Vec::new();
        for_each_ground_run_identified(&tiles, &layers, &mut Vec::new(), |id, _, _| ids.push(id));
        assert_eq!(ids, [GroundRunId {
            layer: Some(layer), row: 0, first_column: -1, last_column: 1,
        }]);
        layers[2].grid.as_mut().unwrap().pitch[0] = f32::MAX;
        assert!(validate_layers(&layers).is_err());
    }
    #[test]
    fn shared_grid_run_identity_is_independent_of_layer_and_cell_order() {
        let mut layers = defaults();
        let mut extra = layers.iter().find(|layer| layer.id == Layer::Ground).unwrap().clone();
        extra.id = Layer::Custom(14);
        extra.name = "More solid tiles".into();
        layers.push(extra);
        let tile = |x, layer| Tile { cell: [x, -2], layer, texture: None, region: None };
        let mut tiles = vec![
            tile(-2, Layer::Ground),
            tile(-1, Layer::Custom(14)),
            tile(-1, Layer::Ground), // duplicate cell from overlapping layers
            tile(0, Layer::Ground),
        ];
        let identify = |tiles: &[Tile], layers: &[LayerInfo]| {
            let mut ids = Vec::new();
            for_each_ground_run_identified(tiles, layers, &mut Vec::new(), |id, _, _| ids.push(id));
            ids
        };
        let ids = identify(&tiles, &layers);
        assert_eq!(ids, [GroundRunId {
            layer: None, row: -2, first_column: -2, last_column: 0,
        }]);
        tiles.reverse();
        layers.reverse();
        assert_eq!(identify(&tiles, &layers), ids);
    }
    #[test]
    fn transparent_atlas_cells_and_nondivisible_sizes() {
        let mut png = vec![];
        {
            let mut encoder = png::Encoder::new(&mut png, 2, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&[0, 0, 0, 0, 4, 8, 16, 255])
                .unwrap();
        }
        let out = slice_png(&png, 1).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!((out[0].0, out[0].1), (1, 0));
        assert_eq!(
            crate::texture::decode_png(&out[0].2).unwrap().rgba,
            [4, 8, 16, 255]
        );
        assert!(slice_png(&png, 2).is_err());
    }
}
