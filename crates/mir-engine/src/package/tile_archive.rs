//! Native payload: PNGs in UUID order, optional v2 RGBA planes in the same
//! order, a JSON manifest and a fixed footer. Keep PNGs for exact re-export.
//! The manifest checksum detects copy damage. Each PNG is checked against its asset SHA-256.
use super::{GamePackage, MAX_PACKAGE_BYTES, MAX_PACKAGED_TEXTURE_BYTES, checksum};
use crate::texture::MAX_TEXTURE_BYTES;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{Read, Seek, SeekFrom},
    ops::Range,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};
use uuid::Uuid;
use sha2::{Digest, Sha256};

pub(super) const MAGIC: &[u8; 16] = b"MIR_TILE_DATA_1\0";
pub(super) const PLANES: &[u8; 16] = b"MIR_TILE_DATA_2\0";
const FOOTER: u64 = 40;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    game: GamePackage,
    lengths: BTreeMap<Uuid, u32>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    planes: BTreeMap<Uuid, Plane>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Plane {
    digest: [u8; 32],
    outline: Vec<[f32; 2]>,
    #[serde(skip)]
    range: Range<usize>,
}

#[derive(Debug)]
pub(super) struct Index {
    pub(super) ranges: BTreeMap<Uuid, Range<usize>>,
    start: u64,
    planes: BTreeMap<Uuid, Plane>,
}

impl Index {
    pub(super) fn read(&self, input: &mut (impl Read + Seek), id: Uuid) -> Result<Vec<u8>, String> {
        let mut bytes = Vec::new();
        self.read_into(input, id, &mut bytes)?;
        Ok(bytes)
    }

    fn read_into(&self, input: &mut (impl Read + Seek), id: Uuid, bytes: &mut Vec<u8>) -> Result<(), String> {
        let range = self
            .ranges
            .get(&id)
            .ok_or("Missing archived tile texture")?;
        input
            .seek(SeekFrom::Start(self.start + range.start as u64))
            .map_err(|e| e.to_string())?;
        bytes.resize(range.len(), 0);
        input
            .read_exact(bytes)
            .map_err(|e| format!("Cannot read tile texture {id}: {e}"))?;
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub(crate) struct TileArchive(Arc<Disk>);

#[derive(Debug)]
struct Disk {
    input: Mutex<File>,
    index: Index,
    reads: AtomicU64,
    bytes: AtomicU64,
}

impl TileArchive {
    pub(super) fn new(file: File, index: Index) -> Self {
        let archive = Self(Arc::new(Disk {
            input: Mutex::new(file),
            index,
            reads: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
        }));
        // Some platforms lazily allocate the native lock on first use.
        drop(archive.0.input.lock().expect("new tile archive lock"));
        archive
    }

    pub(super) fn index(&self) -> &Index {
        &self.0.index
    }

    pub(crate) fn read(&self, id: Uuid) -> Result<Vec<u8>, String> {
        let mut bytes = Vec::new();
        self.read_into(id, &mut bytes)?;
        Ok(bytes)
    }

    #[cfg(feature = "render")]
    pub(crate) fn encoded_len(&self, id: Uuid) -> usize {
        self.index().ranges[&id].len()
    }

    pub(crate) fn read_into(&self, id: Uuid, bytes: &mut Vec<u8>) -> Result<(), String> {
        {
            let mut input = self
                .0
                .input
                .lock()
                .map_err(|_| "Tile archive lock is poisoned")?;
            self.index().read_into(&mut *input, id, bytes)?;
        };
        self.0.reads.fetch_add(1, Ordering::Relaxed);
        self.0
            .bytes
            .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        Ok(())
    }

    #[cfg(any(feature = "render", test))]
    pub(crate) fn outline(&self, id: Uuid) -> Option<&[[f32; 2]]> {
        Some(&self.index().planes.get(&id)?.outline)
    }

    #[cfg(any(feature = "render", test))]
    pub(crate) fn read_plane(&self, id: Uuid, dest: &mut [u8]) -> Result<(), &'static str> {
        let plane = self.index().planes.get(&id).ok_or("Missing tile plane")?;
        if plane.range.len() != dest.len() {
            return Err("Invalid tile plane buffer size");
        }
        {
            let mut input = self.0.input.lock().map_err(|_| "Tile archive lock is poisoned")?;
            input.seek(SeekFrom::Start(self.index().start + plane.range.start as u64))
                .and_then(|_| input.read_exact(dest)).map_err(|_| "Cannot read tile plane")?;
        }
        self.0.reads.fetch_add(1, Ordering::Relaxed);
        self.0.bytes.fetch_add(dest.len() as u64, Ordering::Relaxed);
        if <[u8; 32]>::from(Sha256::digest(dest)) != plane.digest {
            return Err("Damaged tile plane");
        }
        Ok(())
    }

    pub(super) fn reads(&self) -> (u64, u64) {
        (
            self.0.reads.load(Ordering::Relaxed),
            self.0.bytes.load(Ordering::Relaxed),
        )
    }
}

pub(super) fn encode(game: &GamePackage, planes: bool) -> Result<Option<Vec<u8>>, String> {
    if !game.project.settings.two_dimensional {
        return Ok(None);
    }
    let (_, mut tiles) = game.project.render_texture_sets();
    // Packed tiles stay on their atlas pages, which load with the game.
    tiles.retain(|id| !game.atlas.placements.contains_key(id));
    if tiles.is_empty() {
        return Ok(None);
    }
    game.validate()?;
    let mut manifest = Manifest {
        game: game.clone(),
        lengths: BTreeMap::new(),
        planes: BTreeMap::new(),
    };
    let mut output = Vec::new();
    for id in tiles {
        let bytes = game.texture_bytes(id)?;
        manifest.game.textures.remove(&id);
        manifest.lengths.insert(id, bytes.len() as u32);
        output.extend_from_slice(&bytes);
    }
    if planes {
        for &id in manifest.lengths.keys() {
            let image = game.project.textures[&id].decode(&game.texture_bytes(id)?)?;
            if image.rgba.len() > MAX_PACKAGE_BYTES.saturating_sub(output.len()) {
                return Err("Native tile planes exceed the 64 MiB payload budget".into());
            }
            let outline = crate::effects::alpha_outline(image.width, image.height, &image.rgba)
                .into_iter().map(|p| p.to_array()).collect();
            manifest.planes.insert(id, Plane {
                digest: Sha256::digest(&image.rgba).into(), outline, range: 0..0,
            });
            output.extend_from_slice(&image.rgba);
        }
    }
    let data_len = output.len();
    let json = serde_json::to_vec(&manifest).map_err(|e| e.to_string())?;
    if data_len + json.len() > MAX_PACKAGE_BYTES {
        return Err("Native game payload exceeds 64 MiB".into());
    }
    output.extend_from_slice(&json);
    output.extend_from_slice(&(data_len as u64).to_le_bytes());
    output.extend_from_slice(&(json.len() as u64).to_le_bytes());
    output.extend_from_slice(&checksum(&json).to_le_bytes());
    output.extend_from_slice(if planes { PLANES } else { MAGIC });
    Ok(Some(output))
}

pub(super) fn read_manifest(
    input: &mut (impl Read + Seek),
    size: u64,
) -> Result<Option<(GamePackage, Index)>, String> {
    if size < FOOTER {
        return Ok(None);
    }
    input
        .seek(SeekFrom::Start(size - FOOTER))
        .map_err(|e| e.to_string())?;
    let mut footer = [0; FOOTER as usize];
    input.read_exact(&mut footer).map_err(|e| e.to_string())?;
    let has_planes = &footer[24..] == PLANES;
    if !has_planes && &footer[24..] != MAGIC {
        return Ok(None);
    }
    let data_len = u64::from_le_bytes(footer[..8].try_into().unwrap());
    let manifest_len = u64::from_le_bytes(footer[8..16].try_into().unwrap());
    let expected = u64::from_le_bytes(footer[16..24].try_into().unwrap());
    if data_len == 0
        || data_len > MAX_PACKAGE_BYTES as u64
        || manifest_len == 0
        || manifest_len > MAX_PACKAGE_BYTES as u64
        || data_len + manifest_len > (size - FOOTER).min(MAX_PACKAGE_BYTES as u64)
    {
        return Err("Invalid native tile payload size".into());
    }
    let start = size - FOOTER - manifest_len - data_len;
    input
        .seek(SeekFrom::Start(start + data_len))
        .map_err(|e| e.to_string())?;
    let mut json = vec![0; manifest_len as usize];
    input.read_exact(&mut json).map_err(|e| e.to_string())?;
    if checksum(&json) != expected {
        return Err("Native tile manifest checksum mismatch".into());
    }
    let Manifest { game, lengths, mut planes } = serde_json::from_slice(&json).map_err(|e| e.to_string())?;
    let (_, eligible) = game.project.render_texture_sets();
    if !game.project.settings.two_dimensional || lengths.is_empty() {
        return Err("Native tile payload has no 2D tile resources".into());
    }
    let mut end = 0;
    let mut ranges = BTreeMap::new();
    for (id, len) in lengths {
        let len = len as usize;
        if len == 0
            || len > MAX_TEXTURE_BYTES
            || len > data_len as usize - end
            || !eligible.contains(&id)
            || !game.project.textures.contains_key(&id)
            || game.textures.contains_key(&id)
            || game.atlas.placements.contains_key(&id)
        {
            return Err("Invalid native tile texture entry".into());
        }
        ranges.insert(id, end..end + len);
        end += len;
    }
    if end > MAX_PACKAGED_TEXTURE_BYTES || has_planes != !planes.is_empty()
        || (has_planes && !planes.keys().eq(ranges.keys()))
    {
        return Err("Invalid native tile plane index".into());
    }
    for (id, plane) in &mut planes {
        let asset = &game.project.textures[id];
        let len = (asset.width as usize).checked_mul(asset.height as usize)
            .and_then(|n| n.checked_mul(4)).ok_or("Invalid tile plane dimensions")?;
        if len == 0 || len > data_len as usize - end
            || plane.outline.len() > 4 * crate::texture::MAX_TEXTURE_SIDE as usize
            || !plane.outline.iter().flatten().all(|v| (-0.5..=0.5).contains(v))
        {
            return Err("Invalid tile plane bounds".into());
        }
        plane.range = end..end + len;
        end += len;
    }
    if end != data_len as usize {
        return Err("Native tile texture lengths do not cover the data".into());
    }
    Ok(Some((game, Index { ranges, start, planes })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Entity, Project,
        package::{PLAYER_TILE_ARCHIVE, read_game, read_native_game},
        texture::TextureAsset,
        tilemap::{Layer, Tile},
    };
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use std::io::Cursor;

    #[test]
    fn reading_different_tile_sizes_reuses_the_same_buffer() {
        let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let index = Index { ranges: BTreeMap::from([(a, 0..2), (b, 2..5)]), start: 1, planes: BTreeMap::new() };
        let mut file = Cursor::new(b"Xabxyz");
        let mut bytes = Vec::with_capacity(3);
        let measured = allocation_counter::measure(|| {
            for id in [a, b, a] {
                index.read_into(&mut file, id, &mut bytes).unwrap();
                assert_eq!(bytes.as_slice(), if id == a { &b"ab"[..] } else { &b"xyz"[..] });
            }
        });
        assert_eq!(measured.count_total, 0);
    }

    fn fixture() -> (GamePackage, Uuid, Uuid) {
        let mut project = Project::new("Disk chunks".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let (tile_id, shared_id) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let mut sprite = Entity::sprite("Shared", [0.; 3], [1.; 3], [1.; 4]);
        sprite.visual.as_mut().unwrap().texture = Some(shared_id);
        let mut other = Project::new("Sprite scene".into(), "empty").unwrap().scene;
        other.entities.push(sprite);
        project.flow.scenes.push(other);
        let mut combined = BTreeMap::new();
        for (i, id) in [tile_id, shared_id].into_iter().enumerate() {
            let mut bytes = Vec::new();
            {
                let mut encoder = png::Encoder::new(&mut bytes, 1, 1);
                encoder.set_color(png::ColorType::Rgba);
                encoder
                    .write_header()
                    .unwrap()
                    .write_image_data(&[i as u8, 2, 3, 255])
                    .unwrap();
            }
            project.textures.insert(
                id,
                TextureAsset::from_png(format!("tile-{i}.png"), &bytes).unwrap(),
            );
            project.scene.tiles.push(Tile {
                cell: [i as i16 * 16, 0],
                layer: Layer::Ground,
                texture: Some(id),
                region: None,
            });
            combined.insert(id, STANDARD.encode(bytes));
        }
        let mut game = GamePackage::new(project);
        game.textures = combined;
        (game, tile_id, shared_id)
    }

    #[test]
    fn planes_read_lazily_into_fixed_storage_and_keep_the_original_png() {
        let (game, id, _) = fixture();
        let bytes = game.texture_bytes(id).unwrap();
        let expected = game.project.textures[&id].decode(&bytes).unwrap();
        let data = crate::package::native_tile_data(crate::package::PLAYER_TILE_PLANES.as_bytes(), &game)
            .unwrap().unwrap();
        assert!(data.ends_with(PLANES));
        assert_eq!(read_game(&mut Cursor::new(&data)).unwrap().unwrap().to_json().unwrap(), game.to_json().unwrap());
        let path = std::env::temp_dir().join(format!("mir-plane-{}.mir", Uuid::new_v4()));
        std::fs::write(&path, &data).unwrap();
        let mut file = File::open(&path).unwrap();
        let lazy = read_native_game(&mut file).unwrap().unwrap();
        let archive = lazy.archived_texture(id).unwrap();
        assert!(archive.outline(id).is_some());
        assert_eq!(archive.reads(), (0, 0));
        let mut storage = vec![0; expected.rgba.len()];
        let calls = allocation_counter::measure(|| {
            archive.read_plane(id, &mut storage).unwrap();
            assert_eq!(storage, expected.rgba);
            assert!(archive.read_plane(id, &mut []).is_err());
        });
        assert_eq!(calls.count_total, 0, "{calls:?}");
        assert_eq!(archive.reads(), (1, storage.len() as u64));
        assert_eq!(lazy.texture_bytes(id).unwrap(), bytes);
        let mut bad = data;
        bad[archive.index().planes[&id].range.start] ^= 1;
        std::fs::write(&path, bad).unwrap();
        assert_eq!(allocation_counter::measure(|| {
            assert_eq!(archive.read_plane(id, &mut storage), Err("Damaged tile plane"));
        }).count_total, 0);
        drop(lazy);
        drop(file);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn native_open_reads_no_tile_bytes_until_requested_and_detects_disk_damage() {
        let (game, tile_id, shared_id) = fixture();
        let archive = crate::package::native_tile_data(PLAYER_TILE_ARCHIVE.as_bytes(), &game)
            .unwrap()
            .unwrap();
        let expected = game.to_json().unwrap();
        assert_eq!(
            read_game(&mut Cursor::new(&archive))
                .unwrap()
                .unwrap()
                .to_json()
                .unwrap(),
            expected
        );
        assert!(
            crate::package::native_tile_data(b"old player", &game)
                .unwrap()
                .is_none()
        );

        let path = std::env::temp_dir().join(format!("mir-tile-{}.mir", Uuid::new_v4()));
        let result = (|| {
            std::fs::write(&path, &archive)?;
            let lazy = read_native_game(&mut File::open(&path)?).unwrap().unwrap();
            assert_eq!(lazy.archived_texture_reads(), Some((0, 0)));
            assert!(!lazy.textures.contains_key(&tile_id));
            assert_eq!(
                lazy.texture_bytes(shared_id).unwrap(),
                game.texture_bytes(shared_id).unwrap()
            );
            assert_eq!(lazy.archived_texture_reads(), Some((0, 0)));
            let expected_bytes = game.texture_bytes(tile_id).unwrap();
            assert_eq!(lazy.texture_bytes(tile_id).unwrap(), expected_bytes);
            assert_eq!(
                lazy.archived_texture_reads(),
                Some((1, expected_bytes.len() as u64))
            );
            assert_eq!(lazy.to_json().unwrap(), expected);
            drop(lazy);

            let mut damaged = archive;
            damaged[0] ^= 1;
            std::fs::write(&path, &damaged)?;
            let lazy = read_native_game(&mut File::open(&path)?).unwrap().unwrap();
            assert_eq!(lazy.archived_texture_reads(), Some((0, 0)));
            assert!(lazy.texture_bytes(tile_id).unwrap_err().contains("damaged"));
            assert!(read_game(&mut Cursor::new(&damaged)).is_err());
            drop(lazy);

            let footer = damaged.len() - FOOTER as usize;
            damaged[footer..footer + 8].copy_from_slice(&u64::MAX.to_le_bytes());
            assert!(
                read_game(&mut Cursor::new(damaged))
                    .unwrap_err()
                    .contains("size")
            );
            Ok::<_, std::io::Error>(())
        })();
        let cleanup = std::fs::remove_file(&path);
        result.unwrap();
        cleanup.unwrap();
    }
}
