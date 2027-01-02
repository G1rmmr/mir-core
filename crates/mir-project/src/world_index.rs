//! Versioned authoring storage for tiles in independently readable regions.
//! Regions partition signed tile cells. A custom layer grid affects drawing,
//! while the integer cell still determines which file owns the tile.
use crate::project::{confined, read_limited};
use mir_engine::{
    Scene,
    authoring::FrameClip,
    texture::{MAX_TEXTURE_SIDE, MAX_TEXTURES, TextureRegion},
    tilemap::{Layer, LayerInfo, MAX_TILES, Tile},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
};
use uuid::Uuid;

const VERSION: u32 = 1;
const INDEX_NAME: &str = "world.mirworld";
const INDEX_LIMIT: u64 = 4 * 1024 * 1024;
const REGION_LIMIT: u64 = 32 * 1024 * 1024;
const MAX_REGIONS: usize = 32_768;
/// The width and height of a region in integer tile cells.
pub const REGION_EDGE: i32 = 64;

/// Region indices in the shared cell grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RegionCoord([i32; 2]);

impl RegionCoord {
    /// Locate the owning region and offset of a cell. Lower bounds are
    /// inclusive and upper bounds are exclusive, also for negative cells.
    pub fn of_cell(cell: [i32; 2]) -> (Self, [u8; 2]) {
        let coord = Self(cell.map(|n| n.div_euclid(REGION_EDGE)));
        let local = cell.map(|n| n.rem_euclid(REGION_EDGE) as u8);
        (coord, local)
    }

    /// Region indices along the X and Y axes.
    pub fn indices(self) -> [i32; 2] {
        self.0
    }

    /// Convert an offset within this region to a signed cell coordinate.
    pub fn cell(self, [x, y]: [u8; 2]) -> Result<[i32; 2], String> {
        fn axis(index: i32, offset: u8) -> Option<i32> {
            if i32::from(offset) >= REGION_EDGE {
                return None;
            }
            index
                .checked_mul(REGION_EDGE)?
                .checked_add(i32::from(offset))
        }
        Ok([
            axis(self.0[0], x).ok_or("Invalid region X coordinate")?,
            axis(self.0[1], y).ok_or("Invalid region Y coordinate")?,
        ])
    }

    fn path(self) -> String {
        let [x, y] = self.0;
        format!("regions/{x}_{y}.mirregion")
    }
}

/// A tile occupies one (layer ID, region coordinate, local cell) slot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegionTile {
    pub local: [u8; 2],
    pub layer: Layer,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub texture: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<TextureRegion>,
    /// Source array position, used when restoring a legacy scene verbatim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scene_order: Option<u16>,
}

/// Tiles in a single region.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Region {
    pub coord: RegionCoord,
    pub tiles: Vec<RegionTile>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RegionFile {
    version: u32,
    world: Uuid,
    coord: RegionCoord,
    tiles: Vec<RegionTile>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RegionEntry {
    coord: RegionCoord,
    tiles: usize,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct IndexFile {
    version: u32,
    world: Uuid,
    layers: Vec<LayerInfo>,
    /// Legacy clips retain their texture keys and frame references.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    tile_clips: BTreeMap<Uuid, FrameClip>,
    regions: Vec<RegionEntry>,
}

/// An open index holds metadata. Region tiles are read only when requested.
pub struct WorldIndex {
    root: PathBuf,
    index: IndexFile,
    layers: BTreeSet<Layer>,
}

impl WorldIndex {
    /// Write a new world from an iterator, taking ownership of one region at a
    /// time. Publish the finished directory under an unused name.
    pub fn create(
        destination: &Path,
        id: Uuid,
        layers: Vec<LayerInfo>,
        tile_clips: BTreeMap<Uuid, FrameClip>,
        regions: impl IntoIterator<Item = Region>,
    ) -> Result<Self, String> {
        let Some(name) = destination.file_name() else {
            return Err("World destination needs a directory name".into());
        };
        let parent = destination
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let parent = parent.canonicalize().map_err(|e| e.to_string())?;
        let root = parent.join(name);
        if root.symlink_metadata().is_ok() {
            return Err("World destination already exists".into());
        }
        let mut index = IndexFile {
            version: VERSION,
            world: id,
            layers,
            tile_clips,
            regions: vec![],
        };
        let layers = index.validate()?;
        let staging = tempfile::Builder::new()
            .prefix(".mir-world-")
            .tempdir_in(parent)
            .map_err(|e| e.to_string())?;
        fs::create_dir(staging.path().join("regions")).map_err(|e| e.to_string())?;
        let mut coords = BTreeSet::new();
        for region in regions {
            if coords.len() == MAX_REGIONS || !coords.insert(region.coord) {
                return Err("Too many regions or duplicate region coordinate".into());
            }
            region.coord.cell([0, 0])?;
            validate_tiles(&region.tiles, &layers)?;
            index.regions.push(RegionEntry {
                coord: region.coord,
                tiles: region.tiles.len(),
            });
            let data = RegionFile {
                version: VERSION,
                world: id,
                coord: region.coord,
                tiles: region.tiles,
            };
            write_json(&staging.path().join(data.coord.path()), &data, REGION_LIMIT)?;
        }
        index.regions.sort_unstable_by_key(|entry| entry.coord);
        write_json(&staging.path().join(INDEX_NAME), &index, INDEX_LIMIT)?;
        crate::asset_files::move_exclusive(staging.path(), &root).map_err(|e| e.to_string())?;
        let _ = staging.keep();
        Ok(Self {
            root,
            index,
            layers,
        })
    }

    /// Open an index from disk without constructing its region tiles.
    pub fn open(directory: &Path) -> Result<Self, String> {
        let root = directory.canonicalize().map_err(|e| e.to_string())?;
        let index: IndexFile = read_json(&root, INDEX_NAME, INDEX_LIMIT)?;
        let layers = index.validate()?;
        Ok(Self {
            root,
            index,
            layers,
        })
    }

    /// Persistent world ID. A converted scene keeps its scene ID.
    pub fn world_id(&self) -> Uuid {
        self.index.world
    }

    /// Layer settings in draw order.
    pub fn layers(&self) -> &[LayerInfo] {
        &self.index.layers
    }

    /// Legacy animation clips keyed by the corresponding tile texture.
    pub fn tile_clips(&self) -> &BTreeMap<Uuid, FrameClip> {
        &self.index.tile_clips
    }

    /// Indexed regions and occupied tile counts, sorted by coordinate.
    pub fn regions(&self) -> impl Iterator<Item = (RegionCoord, usize)> + '_ {
        self.index
            .regions
            .iter()
            .map(|entry| (entry.coord, entry.tiles))
    }

    /// Load one indexed region and check its owner, schema and occupancy.
    /// An absent index entry denotes an empty region.
    pub fn read_region(&self, coord: RegionCoord) -> Result<Option<Region>, String> {
        let Ok(slot) = self
            .index
            .regions
            .binary_search_by_key(&coord, |entry| entry.coord)
        else {
            return Ok(None);
        };
        let data: RegionFile = read_json(&self.root, &coord.path(), REGION_LIMIT)?;
        if data.version != VERSION
            || data.world != self.index.world
            || data.coord != coord
            || data.tiles.len() != self.index.regions[slot].tiles
        {
            return Err(
                "Region version, owner, coordinate or tile count differs from its index".into(),
            );
        }
        validate_tiles(&data.tiles, &self.layers)?;
        Ok(Some(Region {
            coord,
            tiles: data.tiles,
        }))
    }

    /// Copy the tile map, layer settings and texture-keyed clips from a scene.
    pub fn from_scene(destination: &Path, scene: &Scene) -> Result<Self, String> {
        if scene.tiles.len() > MAX_TILES {
            return Err("Scene exceeds its existing tile capacity".into());
        }
        let mut regions: BTreeMap<RegionCoord, Vec<RegionTile>> = BTreeMap::new();
        for (position, tile) in scene.tiles.iter().enumerate() {
            let (coord, local) = RegionCoord::of_cell(tile.cell.map(i32::from));
            regions.entry(coord).or_default().push(RegionTile {
                local,
                layer: tile.layer,
                texture: tile.texture,
                region: tile.region,
                scene_order: Some(position as u16),
            });
        }
        Self::create(
            destination,
            scene.id,
            scene.layers.clone(),
            scene.tile_clips.clone(),
            regions
                .into_iter()
                .map(|(coord, tiles)| Region { coord, tiles }),
        )
    }

    /// Restore a converted scene's tile fields. On error the caller's scene is
    /// intact. The original scene limits still govern this conversion.
    pub fn restore_scene_tiles(&self, scene: &mut Scene) -> Result<(), String> {
        if scene.id != self.world_id() {
            return Err("World ID does not match the scene".into());
        }
        let count = self.regions().try_fold(0, |n, (_, count)| {
            let total = n + count;
            (total <= MAX_TILES)
                .then_some(total)
                .ok_or("World exceeds the legacy scene tile capacity")
        })?;
        let mut legacy = vec![None; count];
        for (coord, _) in self.regions() {
            let region = self
                .read_region(coord)?
                .ok_or("Region disappeared from index")?;
            for tile in region.tiles {
                let [x, y] = coord.cell(tile.local)?;
                let cell = [
                    i16::try_from(x).map_err(|_| "Tile X does not fit the scene grid")?,
                    i16::try_from(y).map_err(|_| "Tile Y does not fit the scene grid")?,
                ];
                let slot = tile
                    .scene_order
                    .and_then(|n| legacy.get_mut(usize::from(n)))
                    .filter(|slot| slot.is_none())
                    .ok_or("Invalid legacy tile order")?;
                *slot = Some(Tile {
                    cell,
                    layer: tile.layer,
                    texture: tile.texture,
                    region: tile.region,
                });
            }
        }
        let tiles = legacy
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .ok_or("Missing legacy tile")?;
        scene.layers.clone_from(&self.index.layers);
        scene.tile_clips.clone_from(&self.index.tile_clips);
        scene.tiles = tiles;
        Ok(())
    }
}

impl IndexFile {
    fn validate(&self) -> Result<BTreeSet<Layer>, String> {
        if self.version != VERSION || self.world.is_nil() {
            return Err("Unknown world index version or invalid world ID".into());
        }
        mir_engine::tilemap::validate_layers(&self.layers)?;
        let layers: BTreeSet<_> = self.layers.iter().map(|l| l.id).collect();
        if self.tile_clips.len() > MAX_TEXTURES
            || self.tile_clips.iter().any(|(id, clip)| {
                id.is_nil()
                    || clip.frames.is_empty()
                    || clip.frames.len() > FrameClip::MAX_FRAMES
                    || clip.frames.iter().any(Uuid::is_nil)
                    || !(0.25..=120.).contains(&clip.fps)
                    || !clip.exposures_v1.is_empty()
            })
        {
            return Err("Invalid texture-keyed tile clip".into());
        }
        if self.regions.len() > MAX_REGIONS
            || self
                .regions
                .windows(2)
                .any(|pair| pair[0].coord >= pair[1].coord)
        {
            return Err("Invalid world region count or order".into());
        }
        let limit = (REGION_EDGE as usize).pow(2) * layers.len();
        for entry in &self.regions {
            entry.coord.cell([0, 0])?;
            if !(1..=limit).contains(&entry.tiles) {
                return Err("Invalid indexed tile count".into());
            }
        }
        Ok(layers)
    }
}

fn validate_tiles(tiles: &[RegionTile], layers: &BTreeSet<Layer>) -> Result<(), String> {
    if tiles.is_empty() || tiles.len() > (REGION_EDGE as usize).pow(2) * layers.len() {
        return Err("Invalid region tile count".into());
    }
    let mut cells = BTreeSet::new();
    for tile in tiles {
        if tile.local.iter().any(|&n| i32::from(n) >= REGION_EDGE)
            || !layers.contains(&tile.layer)
            || !cells.insert((tile.layer, tile.local))
            || tile.texture.is_some_and(|texture| texture.is_nil())
        {
            return Err(
                "Invalid local tile coordinate, duplicate tile, layer or texture ID".into(),
            );
        }
        if let Some(rect) = tile.region {
            if tile.texture.is_none() {
                return Err("A tile region requires a texture".into());
            }
            rect.validate(MAX_TEXTURE_SIDE, MAX_TEXTURE_SIDE)?;
        }
    }
    Ok(())
}

fn read_json<T: serde::de::DeserializeOwned>(
    root: &Path,
    name: &str,
    limit: u64,
) -> Result<T, String> {
    let path = confined(root, name, false)?;
    if path != root.join(name) {
        return Err("World data cannot be linked".into());
    }
    serde_json::from_slice(&read_limited(&path, limit)?)
        .map_err(|e| format!("Cannot parse {name}: {e}"))
}

fn write_json(path: &Path, value: &impl Serialize, limit: u64) -> Result<(), String> {
    let data = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    if data.len() as u64 > limit {
        return Err("World file exceeds its size limit".into());
    }
    let mut file = fs::File::create_new(path).map_err(|e| e.to_string())?;
    file.write_all(&data)
        .and_then(|()| file.sync_all())
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests;
