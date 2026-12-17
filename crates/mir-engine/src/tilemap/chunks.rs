//! Incremental tile occupancy. Chunk coordinates are relative to each authored layer grid.
use super::{Cell, Layer, LayerInfo, Tile, ground_runs};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, sync::Arc};

pub(crate) const SIDE: i16 = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
/// Identifies a 16 by 16 cell chunk of one tile layer.
pub struct ChunkId {
    /// Tile layer the chunk belongs to.
    pub layer: Layer,
    /// Chunk position in the layer grid, the cell coordinate divided by 16 rounding down.
    pub coordinate: Cell,
}

impl ChunkId {
    pub(crate) fn for_cell(layer: Layer, cell: Cell) -> Self {
        Self {
            layer,
            coordinate: cell.map(|axis| axis.div_euclid(SIDE)),
        }
    }
}

/// Build report for one occupied chunk.
#[derive(Debug, Clone, Serialize)]
pub struct ChunkRecord {
    /// Chunk this record describes.
    pub id: ChunkId,
    /// Hex SHA-256 of the chunk's cells, its layer's grid and solidity, and occupied cells
    /// bordering it in neighboring chunks.
    pub sha256: String,
    /// Number of occupied cells in the chunk.
    pub occupied: usize,
    /// Whether the chunk's layer has collision.
    pub solid: bool,
    /// Hex SHA-256 of the collision geometry only (cell positions, layer grid origin and
    /// pitch, bordering cells); `None` for non-solid layers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub solid_geometry_sha256: Option<String>,
    /// Whether the chunk was taken unchanged from the previous build because its hash matched.
    pub reused: bool,
}

/// Tile occupancy split into chunks that are rebuilt only when their hash changes.
#[derive(Default)]
pub struct TileChunks {
    slots: BTreeMap<ChunkId, Arc<Chunk>>,
}

struct Chunk {
    sha256: String,
    cells: Vec<Tile>,
    solid: bool,
}

impl TileChunks {
    /// Rebuilds the chunks for `tiles`, reusing chunks from `previous` whose hash is unchanged,
    /// and returns one record per occupied chunk in chunk order.
    pub fn build(
        tiles: &[Tile],
        layers: &[LayerInfo],
        previous: &Self,
    ) -> (Self, Vec<ChunkRecord>) {
        Self::build_with_checkpoint(tiles, layers, previous, || Ok(()))
            .expect("infallible checkpoint")
    }

    /// Same as [`TileChunks::build`], calling `checkpoint` before the build and before each
    /// chunk; an error from it cancels the build and is returned, leaving `previous` intact.
    pub fn build_with_checkpoint(
        tiles: &[Tile],
        layers: &[LayerInfo],
        previous: &Self,
        mut checkpoint: impl FnMut() -> Result<(), String>,
    ) -> Result<(Self, Vec<ChunkRecord>), String> {
        checkpoint()?;
        let mut inputs: BTreeMap<_, Vec<_>> = BTreeMap::new();
        let layers: BTreeMap<_, _> = layers.iter().map(|layer| (layer.id, layer)).collect();
        for &tile in tiles {
            inputs
                .entry(ChunkId::for_cell(tile.layer, tile.cell))
                .or_default()
                .push(tile);
        }
        for cells in inputs.values_mut() {
            cells.sort_unstable_by_key(|tile| tile.cell);
        }
        let mut result = Self::default();
        let mut records = Vec::with_capacity(inputs.len());
        for (&id, cells) in &inputs {
            checkpoint()?;
            let mut hash = Sha256::new();
            hash.update(b"mir.tile-chunk.v1");
            // The layer's transform and collision flag affect every cell in it.
            let layer = layers[&id.layer];
            hash.update(serde_json::to_vec(&(id, layer.grid, layer.solid, cells)).unwrap());
            let mut geometry = layer.solid.then(|| {
                let mut digest = Sha256::new();
                digest.update(b"mir.solid-tile-chunk.v1");
                let grid = layer.grid.map(|grid| (grid.origin, grid.pitch));
                let cells: Vec<_> = cells.iter().map(|tile| tile.cell).collect();
                digest.update(serde_json::to_vec(&(id, grid, cells)).unwrap());
                digest
            });
            // A bordering occupied cell may change adjacency for baking or path queries.
            let [cx, cy] = id.coordinate;
            let start = [
                i32::from(cx) * i32::from(SIDE),
                i32::from(cy) * i32::from(SIDE),
            ];
            for axis in 0..2 {
                for direction in [-1, 1] {
                    let mut coordinate = id.coordinate;
                    coordinate[axis] += direction;
                    if let Some(neighbor) = inputs.get(&ChunkId { coordinate, ..id }) {
                        let border = start[axis] + if direction < 0 { -1 } else { i32::from(SIDE) };
                        for tile in neighbor
                            .iter()
                            .filter(|tile| i32::from(tile.cell[axis]) == border)
                        {
                            hash.update(tile.cell[0].to_le_bytes());
                            hash.update(tile.cell[1].to_le_bytes());
                            if let Some(digest) = &mut geometry {
                                digest.update(tile.cell[0].to_le_bytes());
                                digest.update(tile.cell[1].to_le_bytes());
                            }
                        }
                    }
                }
            }
            let sha256 = hex::encode(hash.finalize());
            let cache = previous
                .slots
                .get(&id)
                .filter(|chunk| chunk.sha256 == sha256);
            let chunk = cache.cloned().unwrap_or_else(|| {
                Arc::new(Chunk {
                    sha256: sha256.clone(),
                    cells: cells.clone(),
                    solid: layer.solid,
                })
            });
            records.push(ChunkRecord {
                id,
                sha256,
                occupied: cells.len(),
                solid: layer.solid,
                solid_geometry_sha256: geometry.map(|digest| hex::encode(digest.finalize())),
                reused: cache.is_some(),
            });
            result.slots.insert(id, chunk);
        }
        Ok((result, records))
    }

    /// Whether `cell` on `layer` is occupied by a tile on a solid layer.
    pub fn blocks(&self, layer: Layer, cell: Cell) -> bool {
        self.slots
            .get(&ChunkId::for_cell(layer, cell))
            .is_some_and(|chunk| {
                chunk.solid
                    && chunk
                        .cells
                        .binary_search_by_key(&cell, |tile| tile.cell)
                        .is_ok()
            })
    }

    /// Merges solid cells into horizontal collider runs, returned as the center and size in
    /// world units followed by two zero values, as [`ground_runs`] produces them.
    pub fn collision_runs(&self, layers: &[LayerInfo]) -> Vec<([f32; 3], [f32; 2], f32, f32)> {
        let tiles: Vec<_> = self
            .slots
            .values()
            .filter(|chunk| chunk.solid)
            .flat_map(|chunk| chunk.cells.iter().copied())
            .collect();
        // Continuous runs retain one collider across chunk boundaries.
        ground_runs(&tiles, layers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelling_a_partial_rebuild_leaves_every_previous_chunk_available() {
        let original = [[-17, 0], [0, 0], [16, 0]].map(|cell| Tile {
            cell,
            layer: Layer::Ground,
            texture: None,
            region: None,
        });
        let layers = super::super::defaults();
        let (previous, _) = TileChunks::build(&original, &layers, &TileChunks::default());
        let mut updated = original;
        updated[0].cell[0] += 1;
        let mut passes = 0;
        let result = TileChunks::build_with_checkpoint(&updated, &layers, &previous, || {
            passes += 1;
            if passes == 3 {
                Err("Cancelled between chunks".into())
            } else {
                Ok(())
            }
        });
        assert!(matches!(result, Err(error) if error == "Cancelled between chunks"));
        for tile in original {
            assert!(previous.blocks(tile.layer, tile.cell));
        }
        let (retried, _) = TileChunks::build(&updated, &layers, &previous);
        let (cold, _) = TileChunks::build(&updated, &layers, &TileChunks::default());
        assert_eq!(
            retried.collision_runs(&layers),
            cold.collision_runs(&layers)
        );
    }

    #[test]
    fn moving_a_boundary_cell_rebuilds_its_neighbor_and_preserves_unrelated_chunks() {
        let layer = Layer::Ground;
        let layers = super::super::defaults();
        let mut tiles: Vec<_> = [-17, -16, -15, 0, 1, 48]
            .into_iter()
            .map(|x| Tile {
                cell: [x, 1],
                layer,
                texture: None,
                region: None,
            })
            .collect();
        let (first, _) = TileChunks::build(&tiles, &layers, &TileChunks::default());
        assert_eq!(first.collision_runs(&layers), ground_runs(&tiles, &layers));
        tiles[0].cell[0] -= 1;
        let (updated, records) = TileChunks::build(&tiles, &layers, &first);
        let (clean, cold) = TileChunks::build(&tiles, &layers, &TileChunks::default());
        assert_eq!(
            updated.collision_runs(&layers),
            clean.collision_runs(&layers)
        );
        assert_eq!(
            updated.collision_runs(&layers),
            ground_runs(&tiles, &layers)
        );
        assert_eq!(
            records
                .iter()
                .map(|record| record.reused)
                .collect::<Vec<_>>(),
            [false, false, true, true]
        );
        assert!(
            records
                .iter()
                .zip(cold)
                .all(|(updated, clean)| updated.sha256 == clean.sha256)
        );
        assert!(updated.blocks(layer, [-18, 1]));
        assert!(!updated.blocks(layer, [-17, 1]));
    }
}
