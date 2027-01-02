//! Versioned authoring storage for tiles in independently readable regions.
//! Regions partition signed tile cells. A custom layer grid affects drawing,
//! while the integer cell still determines which file owns the tile.
use crate::project::{confined, read_limited};
use mir_engine::{
    Entity,
    tile_animation::{TileAnimations, TileAppearance},
};
use mir_engine::{
    Scene,
    authoring::FrameClip,
    texture::{MAX_TEXTURE_SIDE, MAX_TEXTURES, TextureRegion},
    tilemap::{Layer, LayerInfo, MAX_TILES, Tile},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
};
use uuid::Uuid;

mod bundle;
pub use bundle::RegionBuild;
mod generations;
mod objects;

mod scene;
pub use objects::{MAX_OBJECT_REGION_REFS, ObjectCoverage, scene_coverage};
use scene::SceneReferences;
const SCENE_INDEX_VERSION: u32 = 2;

const TILE_INDEX_VERSION: u32 = 1;
const REGION_VERSION: u32 = 1;
const REFERENCE_VERSION: u32 = 1;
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    owners: Vec<Entity>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    references: Vec<Uuid>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RegionEntry {
    coord: RegionCoord,
    tiles: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    generation: Option<Uuid>,
}
impl RegionEntry {
    fn path(&self) -> String {
        match self.generation {
            None => self.coord.path(),
            Some(id) => {
                let [x, y] = self.coord.indices();
                format!("regions/{x}_{y}_{id}.mirregion")
            }
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct IndexFile {
    version: u32,
    world: Uuid,
    layers: Vec<LayerInfo>,
    /// Legacy clips retain their texture keys and frame references.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    tile_clips: BTreeMap<Uuid, FrameClip>,
    regions: Vec<RegionEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    references: Option<SceneReferences>,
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
        let index = IndexFile {
            version: TILE_INDEX_VERSION,
            world: id,
            layers,
            tile_clips,
            regions: vec![],
            references: None,
        };
        Self::create_files(
            destination,
            index,
            regions.into_iter().map(|region| RegionFile {
                version: REGION_VERSION,
                world: id,
                coord: region.coord,
                tiles: region.tiles,
                owners: vec![],
                references: vec![],
            }),
        )
    }

    fn create_files(
        destination: &Path,
        mut index: IndexFile,
        regions: impl IntoIterator<Item = RegionFile>,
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
        mir_engine::tilemap::validate_layers(&index.layers)?;
        let layers = index.layers.iter().map(|layer| layer.id).collect();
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
            region.validate(&index, &layers)?;
            let bytes = encode(&region, REGION_LIMIT)?;
            let entry = region.entry(&bytes, None);
            write_new(&staging.path().join(entry.path()), &bytes)?;
            index.regions.push(entry);
        }
        index.regions.sort_unstable_by_key(|entry| entry.coord);
        index.validate()?;
        write_new(
            &staging.path().join(INDEX_NAME),
            &encode(&index, INDEX_LIMIT)?,
        )?;
        if index.references.is_some() {
            Self::open(staging.path())?.restore_scene()?;
        }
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
        let data = self.read_file(&self.index.regions[slot])?;
        Ok(Some(Region {
            coord,
            tiles: data.tiles,
        }))
    }

    fn read_file(&self, entry: &RegionEntry) -> Result<RegionFile, String> {
        let bytes = read_bytes(&self.root, &entry.path(), REGION_LIMIT)?;
        if entry
            .digest
            .as_ref()
            .is_some_and(|hash| hash != &digest(&bytes))
        {
            return Err("Region content differs from the indexed revision".into());
        }
        let data: RegionFile = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        if data.coord != entry.coord || data.tiles.len() != entry.tiles {
            return Err("Region coordinate or tile count differs from its index".into());
        }
        data.validate(&self.index, &self.layers)?;
        Ok(data)
    }

    /// Copy the scene into independently readable files, storing each entity once.
    pub fn from_scene(destination: &Path, scene: &Scene) -> Result<Self, String> {
        let (index, files) = scene::split(scene)?;
        Self::create_files(destination, index, files.into_values())
    }

    /// Restore a converted scene's tile fields. On error the caller's scene is
    /// intact. The original scene limits still govern this conversion.
    pub fn restore_scene_tiles(&self, scene: &mut Scene) -> Result<(), String> {
        self.restore_tiles(scene, &mut BTreeMap::new())
    }

    fn restore_tiles(
        &self,
        scene: &mut Scene,
        owners: &mut BTreeMap<Uuid, Entity>,
    ) -> Result<(), String> {
        if scene.id != self.world_id() {
            return Err("World ID does not match the scene".into());
        }
        let count = self.regions().try_fold(0, |n, (_, count)| {
            let total = n + count;
            (total <= MAX_TILES)
                .then_some(total)
                .ok_or("World exceeds the legacy scene tile capacity")
        })?;
        let order = self.index.references.as_ref().map(|r| &r.order);
        let positions: BTreeMap<_, _> = order
            .into_iter()
            .flatten()
            .enumerate()
            .map(|(i, key)| (*key, i))
            .collect();
        let mut legacy = vec![None; count];
        for entry in &self.index.regions {
            let coord = entry.coord;
            let region = self.read_file(entry)?;
            owners.extend(region.owners.into_iter().map(|e| (e.id, e)));
            for tile in region.tiles {
                let [x, y] = coord.cell(tile.local)?;
                let cell = [
                    i16::try_from(x).map_err(|_| "Tile X does not fit the scene grid")?,
                    i16::try_from(y).map_err(|_| "Tile Y does not fit the scene grid")?,
                ];
                let position = if order.is_some() {
                    positions.get(&(tile.layer, cell)).copied()
                } else {
                    tile.scene_order.map(usize::from)
                };
                let slot = position
                    .and_then(|n| legacy.get_mut(n))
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
        if let Some(refs) = &self.index.references {
            refs.validate_legacy(&tiles, &self.index.tile_clips)?;
            scene
                .tile_animations
                .clone_from(&refs.header.tile_animations);
        }
        scene.layers.clone_from(&self.index.layers);
        scene.tile_clips.clone_from(&self.index.tile_clips);
        scene.tiles = tiles;
        Ok(())
    }
}

impl IndexFile {
    fn validate(&self) -> Result<BTreeSet<Layer>, String> {
        if self.version
            != (if self.references.is_some() {
                SCENE_INDEX_VERSION
            } else {
                TILE_INDEX_VERSION
            })
            || self.world.is_nil()
        {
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
            if entry.tiles > limit
                || (self.references.is_none() && entry.tiles == 0)
                || (entry.digest.is_none()
                    && (self.references.is_some() || entry.generation.is_some()))
                || entry.generation.is_some_and(|id| id.is_nil())
                || entry
                    .digest
                    .as_ref()
                    .is_some_and(|h| h.len() != 64 || !h.bytes().all(|c| c.is_ascii_hexdigit()))
            {
                return Err("Invalid indexed tile count".into());
            }
        }
        if let Some(references) = &self.references {
            references.validate(self)?;
        }
        Ok(layers)
    }
}

fn validate_tiles(tiles: &[RegionTile], layers: &BTreeSet<Layer>) -> Result<(), String> {
    if tiles.len() > (REGION_EDGE as usize).pow(2) * layers.len() {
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
    serde_json::from_slice(&read_bytes(root, name, limit)?)
        .map_err(|e| format!("Cannot parse {name}: {e}"))
}

fn read_bytes(root: &Path, name: &str, limit: u64) -> Result<Vec<u8>, String> {
    let path = confined(root, name, false)?;
    if path != root.join(name) {
        return Err("World data cannot be linked".into());
    }
    read_limited(&path, limit)
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn encode(value: &impl Serialize, limit: u64) -> Result<Vec<u8>, String> {
    let data = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    if data.len() as u64 > limit {
        return Err("World file exceeds its size limit".into());
    }
    Ok(data)
}
fn write_new(path: &Path, data: &[u8]) -> Result<(), String> {
    let mut file = fs::File::create_new(path).map_err(|e| e.to_string())?;
    file.write_all(data)
        .and_then(|()| file.sync_all())
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests;
