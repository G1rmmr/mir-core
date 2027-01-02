use super::*;

// The order vectors are global. Deleting the first tile must not renumber
// every file which follows it in the original authoring document.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SceneReferences {
    version: u32,
    pub(super) header: Scene,
    pub(super) order: Vec<(Layer, [i16; 2])>,
    objects: Vec<ObjectCoverage>,
    legacy: TileAnimations,
}

fn converted(
    id: Uuid,
    tiles: &[Tile],
    clips: &BTreeMap<Uuid, FrameClip>,
) -> Result<TileAnimations, String> {
    TileAnimations::from_legacy(id, tiles.iter().filter_map(TileAppearance::of_tile), clips)
}

pub(super) fn split(
    scene: &Scene,
) -> Result<(IndexFile, BTreeMap<RegionCoord, RegionFile>), String> {
    if scene.tiles.len() > MAX_TILES {
        return Err("Scene exceeds its existing tile capacity".into());
    }
    let objects = scene_coverage(scene)?;
    let mut files = BTreeMap::new();
    let empty = |coord| RegionFile {
        version: REGION_VERSION,
        world: scene.id,
        coord,
        tiles: vec![],
        owners: vec![],
        references: vec![],
    };
    let mut order = Vec::with_capacity(scene.tiles.len());
    for tile in &scene.tiles {
        let (coord, local) = RegionCoord::of_cell(tile.cell.map(i32::from));
        order.push((tile.layer, tile.cell));
        files
            .entry(coord)
            .or_insert_with(|| empty(coord))
            .tiles
            .push(RegionTile {
                local,
                layer: tile.layer,
                texture: tile.texture,
                region: tile.region,
                scene_order: None,
            });
    }
    let mut header = scene.clone();
    for (coverage, object) in objects.iter().zip(std::mem::take(&mut header.entities)) {
        files
            .entry(coverage.owner)
            .or_insert_with(|| empty(coverage.owner))
            .owners
            .push(object);
        for &coord in &coverage.regions {
            if coord != coverage.owner {
                files
                    .entry(coord)
                    .or_insert_with(|| empty(coord))
                    .references
                    .push(coverage.id);
            }
        }
    }
    let legacy = converted(scene.id, &scene.tiles, &scene.tile_clips)?;
    header.tiles = vec![];
    let index = IndexFile {
        version: SCENE_INDEX_VERSION,
        world: scene.id,
        layers: std::mem::take(&mut header.layers),
        tile_clips: std::mem::take(&mut header.tile_clips),
        regions: vec![],
        references: Some(SceneReferences {
            version: REFERENCE_VERSION,
            header,
            order,
            objects,
            legacy,
        }),
    };
    Ok((index, files))
}

impl SceneReferences {
    pub(super) fn validate(&self, index: &IndexFile) -> Result<(), String> {
        if self.version != REFERENCE_VERSION
            || self.header.id != index.world
            || !self.header.entities.is_empty()
            || !self.header.tiles.is_empty()
            || !self.header.layers.is_empty()
            || !self.header.tile_clips.is_empty()
            || self.objects.len() > mir_engine::MAX_ENTITIES
            || self.order.len() > MAX_TILES
        {
            return Err("Invalid scene reference version, header or capacity".into());
        }
        self.header.tile_animations.validate()?;
        self.legacy.validate()?;
        if self.legacy.legacy_clips() != index.tile_clips {
            return Err("Legacy clip references differ from source".into());
        }
        let mut slots = BTreeSet::new();
        let mut counts = BTreeMap::<RegionCoord, usize>::new();
        for &(layer, cell) in &self.order {
            if !index.layers.iter().any(|l| l.id == layer) || !slots.insert((layer, cell)) {
                return Err("Invalid or duplicate source tile key".into());
            }
            *counts
                .entry(RegionCoord::of_cell(cell.map(i32::from)).0)
                .or_default() += 1;
        }
        let mut ids = BTreeSet::new();
        let mut remaining = MAX_OBJECT_REGION_REFS;
        for object in &self.objects {
            remaining = remaining
                .checked_sub(object.regions.len())
                .ok_or("Too many object references")?;
            if object.id.is_nil()
                || !ids.insert(object.id)
                || object.regions.binary_search(&object.owner).is_err()
                || object.regions.windows(2).any(|w| w[0] >= w[1])
            {
                return Err("Invalid object owner, ID or coverage".into());
            }
            for &coord in &object.regions {
                counts.entry(coord).or_default();
            }
        }
        if counts
            .into_iter()
            .ne(index.regions.iter().map(|r| (r.coord, r.tiles)))
        {
            return Err("Scene references do not cover the indexed regions".into());
        }
        Ok(())
    }

    pub(super) fn validate_legacy(
        &self,
        tiles: &[Tile],
        clips: &BTreeMap<Uuid, FrameClip>,
    ) -> Result<(), String> {
        if converted(self.header.id, tiles, clips)? != self.legacy {
            return Err("Converted tile definitions differ from the original tiles".into());
        }
        Ok(())
    }
}

impl RegionFile {
    pub(super) fn entry(&self, bytes: &[u8], generation: Option<Uuid>) -> RegionEntry {
        RegionEntry {
            coord: self.coord,
            tiles: self.tiles.len(),
            digest: Some(digest(bytes)),
            generation,
        }
    }

    pub(super) fn validate(
        &self,
        index: &IndexFile,
        layers: &BTreeSet<Layer>,
    ) -> Result<(), String> {
        self.coord.cell([0, 0])?;
        if self.version != REGION_VERSION || self.world != index.world {
            return Err("Unexpected region version or world ID".into());
        }
        if let Some(refs) = &index.references {
            let owners = refs
                .objects
                .iter()
                .filter(|o| o.owner == self.coord)
                .map(|o| o.id);
            let links = refs
                .objects
                .iter()
                .filter(|o| o.owner != self.coord && o.regions.binary_search(&self.coord).is_ok())
                .map(|o| o.id);
            if self.owners.iter().map(|e| e.id).ne(owners)
                || self.references.iter().copied().ne(links)
                || self.tiles.iter().any(|t| t.scene_order.is_some())
            {
                return Err("Region contains inconsistent owners, links or tile ordering".into());
            }
        } else if self.tiles.is_empty() || !self.owners.is_empty() || !self.references.is_empty() {
            return Err("A tile-only region cannot be empty or contain scene objects".into());
        }
        validate_tiles(&self.tiles, layers)
    }
}

impl WorldIndex {
    /// The source object order and all regions touched by each object.
    pub fn object_coverage(&self) -> &[ObjectCoverage] {
        self.index
            .references
            .as_ref()
            .map_or(&[], |r| r.objects.as_slice())
    }

    /// Stable definitions converted from legacy textures, including unused clips.
    pub fn converted_animations(&self) -> Option<&TileAnimations> {
        self.index.references.as_ref().map(|r| &r.legacy)
    }

    /// Load the objects stored here and the IDs owned by adjacent regions.
    pub fn read_region_objects(
        &self,
        coord: RegionCoord,
    ) -> Result<(Vec<Entity>, Vec<Uuid>), String> {
        let Ok(slot) = self.index.regions.binary_search_by_key(&coord, |r| r.coord) else {
            return Ok((vec![], vec![]));
        };
        let data = self.read_file(&self.index.regions[slot])?;
        Ok((data.owners, data.references))
    }

    /// Restore an authoring scene and verify the spatial references against
    /// the actual hierarchy, geometry and collision shapes.
    pub fn restore_scene(&self) -> Result<Scene, String> {
        let refs = self
            .index
            .references
            .as_ref()
            .ok_or("World does not contain a scene header")?;
        let mut scene = refs.header.clone();
        let mut owners = BTreeMap::new();
        self.restore_tiles(&mut scene, &mut owners)?;
        for object in &refs.objects {
            scene
                .entities
                .push(owners.remove(&object.id).ok_or("Missing region owner")?);
        }
        if scene_coverage(&scene)? != refs.objects {
            return Err("Region references differ from the object geometry".into());
        }
        Ok(scene)
    }
}
