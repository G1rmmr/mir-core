//! A separate regional build product. The regular player package and its
//! size limit are unchanged. Chunks contain source geometry and dependencies
//! on the accompanying project's assets, not duplicate copies of the PNGs.
use super::*;
use mir_engine::{Project, tile_animation::TileClipFrames};

const MANIFEST: &str = "regions.mirbundle";
const MANIFEST_LIMIT: u64 = 32 * 1024 * 1024;
const BLOCK_LIMIT: u64 = REGION_LIMIT + 8 * 1024 * 1024;

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    world: Uuid,
    project: Uuid,
    entries: Vec<Entry>,
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Entry {
    coord: RegionCoord,
    bytes: usize,
    block: String,
    source: String,
    shared: String,
    limits: Limits,
    dependencies: Dependencies,
}

#[derive(Default, Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Dependencies {
    layers: BTreeSet<Layer>,
    objects: BTreeSet<Uuid>,
    images: BTreeSet<TileAppearance>,
}

#[derive(Default, Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Limits {
    tiles: usize,
    objects: usize,
    components: usize,
    colliders: usize,
    clips: usize,
    scripts: usize,
    change_bytes: usize,
}

/// Regions which required analysis, together with the hash of the published manifest.
pub struct RegionBuild {
    pub rebuilt: Vec<RegionCoord>,
    pub manifest_hash: String,
}

fn hash_into(hasher: &mut Sha256, value: &impl Serialize) -> Result<(), String> {
    let bytes = encode(value, BLOCK_LIMIT)?;
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
    Ok(())
}

struct Catalog<'a> {
    world: &'a WorldIndex,
    project: &'a Project,
    entities: BTreeMap<Uuid, &'a Entity>,
}

impl Catalog<'_> {
    fn shared(&self, deps: &Dependencies) -> Result<(String, Limits), String> {
        let project = self.project;
        let index = &self.world.index;
        let mut limits = Limits::default();
        let mut hash = Sha256::new();
        let mut textures = BTreeSet::new();
        let mut clips = BTreeSet::new();
        let mut layers = deps.layers.clone();
        let mut visited = BTreeSet::new();
        for id in &deps.objects {
            let mut next = Some(*id);
            while let Some(id) = next {
                if !visited.insert(id) {
                    break;
                }
                let entity = *self.entities.get(&id).ok_or("Unknown boundary object")?;
                next = entity.parent;
                hash_into(&mut hash, entity)?;
                layers.extend(entity.draw_layer);
                mir_engine::texture::collect_entity_textures(
                    std::slice::from_ref(entity),
                    project,
                    &mut textures,
                );
                if let Some(link) = &entity.prefab {
                    hash_into(
                        &mut hash,
                        project.prefabs.get(&link.prefab).ok_or("Unknown prefab")?,
                    )?;
                }
                if let Some(id) = entity.animation_asset {
                    hash_into(
                        &mut hash,
                        project
                            .animation_assets
                            .get(&id)
                            .ok_or("Unknown animation asset")?,
                    )?;
                }
                if let Some(id) = entity.visual.as_ref().and_then(|v| v.material_asset) {
                    hash_into(
                        &mut hash,
                        project
                            .settings
                            .materials
                            .get(&id)
                            .ok_or("Unknown material")?,
                    )?;
                }
                for name in entity.components.keys() {
                    hash_into(
                        &mut hash,
                        project.components.get(name).ok_or("Unknown component")?,
                    )?;
                }
                if let Some(path) = &entity.script {
                    hash_into(
                        &mut hash,
                        project.scripts.get(path).ok_or("Unknown script")?,
                    )?;
                    hash_into(&mut hash, &project.rust_modules)?;
                    limits.scripts += 1;
                }
                if deps.objects.contains(&id) {
                    limits.objects += 1;
                    limits.components += entity.components.len();
                    limits.colliders += entity
                        .collider
                        .as_ref()
                        .map_or(usize::from(entity.body.is_some()), |c| c.shapes.len());
                }
            }
        }
        for layer in layers {
            let (order, info) = index
                .layers
                .iter()
                .enumerate()
                .find(|(_, l)| l.id == layer)
                .ok_or("Unknown build layer")?;
            hash_into(&mut hash, &(order, info))?;
        }
        let animations = index.references.as_ref().map(|r| &r.header.tile_animations);
        for &image in &deps.images {
            textures.insert(image.texture);
            if let Some((animations, (id, definition))) =
                animations.and_then(|a| Some((a, a.definition(image)?)))
            {
                hash_into(&mut hash, &(id, definition))?;
                if let Some(id) = definition.clip
                    && clips.insert((true, id))
                {
                    let clip = animations
                        .clips
                        .get(&id)
                        .ok_or("Missing independent clip")?;
                    hash_into(&mut hash, clip)?;
                    match &clip.frames {
                        TileClipFrames::Timed(frames) => {
                            textures.extend(frames.iter().map(|f| f.appearance.texture))
                        }
                        TileClipFrames::Legacy { frames, .. } => {
                            textures.extend(frames.iter().copied())
                        }
                    }
                }
            } else if let Some(clip) = index.tile_clips.get(&image.texture)
                && clips.insert((false, image.texture))
            {
                hash_into(&mut hash, clip)?;
                textures.extend(clip.frames.iter().copied());
            }
        }
        limits.clips = clips.len();
        for id in textures {
            hash_into(
                &mut hash,
                &(
                    id,
                    project
                        .textures
                        .get(&id)
                        .ok_or("Missing regional PNG metadata")?,
                ),
            )?;
        }
        Ok((format!("{:x}", hash.finalize()), limits))
    }
}

fn path_for(hash: &str) -> Result<String, String> {
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Invalid regional block ID".into());
    }
    Ok(format!("{hash}.mirblock"))
}
fn verify(root: &Path, manifest: &Manifest) -> Result<(), String> {
    visit_blocks(root, manifest, |_, _| Ok(()))
}

fn visit_blocks(
    root: &Path,
    manifest: &Manifest,
    mut visit: impl FnMut(&str, &[u8]) -> Result<(), String>,
) -> Result<(), String> {
    if manifest.version != 1
        || manifest.world.is_nil()
        || manifest.project.is_nil()
        || manifest.entries.len() > MAX_REGIONS
        || manifest
            .entries
            .windows(2)
            .any(|w| w[0].coord >= w[1].coord)
    {
        return Err("Invalid region bundle identity, version or order".into());
    }
    for entry in &manifest.entries {
        let name = path_for(&entry.block)?;
        let bytes = read_bytes(root, &name, BLOCK_LIMIT)?;
        if bytes.len() != entry.bytes || digest(&bytes) != entry.block {
            return Err("Corrupt regional block".into());
        }
        let (version, source, shared, limits, dependencies): (
            u32,
            RegionFile,
            String,
            Limits,
            Dependencies,
        ) = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        if version != 1
            || source.version != REGION_VERSION
            || source.world != manifest.world
            || source.coord != entry.coord
            || shared != entry.shared
            || dependencies != entry.dependencies
            || limits != entry.limits
            || digest(&encode(&source, REGION_LIMIT)?) != entry.source
        {
            return Err("Regional block does not match its manifest".into());
        }
        visit(&name, &bytes)?;
    }
    Ok(())
}

impl WorldIndex {
    /// Export only the blocks referenced by this exact build, never cached
    /// generations, writer locks, or other files in the source directory.
    pub(crate) fn visit_bundle(
        root: &Path,
        project: Uuid,
        world: Uuid,
        expected: &str,
        mut visit: impl FnMut(&str, &[u8]) -> Result<(), String>,
    ) -> Result<(), String> {
        let bytes = read_bytes(root, MANIFEST, MANIFEST_LIMIT)?;
        if digest(&bytes) != expected {
            return Err("Region manifest changed".into());
        }
        let manifest: Manifest = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        if manifest.world != world || manifest.project != project {
            return Err("Region manifest belongs to another scene or project".into());
        }
        visit_blocks(root, &manifest, &mut visit)?;
        visit(MANIFEST, &bytes)
    }

    /// Build into a dedicated folder. A corrupt existing build or missing
    /// source aborts publication. The manifest is the only mutable build file.
    pub fn build_regions(&self, project: &Project, output: &Path) -> Result<RegionBuild, String> {
        project.validate()?;
        let mut entities = BTreeMap::new();
        if self.index.references.is_some() {
            let scene = std::iter::once(&project.scene)
                .chain(&project.flow.scenes)
                .find(|s| s.id == self.world_id())
                .ok_or("Missing build scene")?;
            if self.restore_scene()? != *scene {
                return Err("Save this scene before building regions".into());
            }
            entities.extend(scene.entities.iter().map(|e| (e.id, e)));
        }
        let catalog = Catalog {
            world: self,
            project,
            entities,
        };
        if !output.try_exists().map_err(|e| e.to_string())? {
            fs::create_dir(output).map_err(|e| e.to_string())?;
        }
        let root = output.canonicalize().map_err(|e| e.to_string())?;
        if root == self.root {
            return Err("Use a separate build directory".into());
        }
        let _lock = generations::WriterLock::acquire(&root, "bundle.lock")?;
        let mut manifest = Manifest {
            version: 1,
            world: self.world_id(),
            project: project.id,
            entries: vec![],
        };
        let mut old = BTreeMap::new();
        let target = root.join(MANIFEST);
        if target.try_exists().map_err(|e| e.to_string())? {
            let previous: Manifest = read_json(&root, MANIFEST, MANIFEST_LIMIT)?;
            if previous.world != manifest.world || previous.project != manifest.project {
                return Err("Bundle belongs to a different world".into());
            }
            verify(&root, &previous)?;
            old.extend(
                previous
                    .entries
                    .into_iter()
                    .map(|entry| (entry.coord, entry)),
            );
        }
        let mut rebuilt = vec![];
        for entry in &self.index.regions {
            if let Some(prior) = old.remove(&entry.coord)
                && entry.digest.as_ref() == Some(&prior.source)
            {
                if self.index.references.is_none() {
                    self.read_file(entry)?;
                }
                if catalog.shared(&prior.dependencies)?.0 == prior.shared {
                    manifest.entries.push(prior);
                    continue;
                }
            }
            let file = self.read_file(entry)?;
            let dependencies = Dependencies {
                layers: file.tiles.iter().map(|t| t.layer).collect(),
                objects: file
                    .owners
                    .iter()
                    .map(|e| e.id)
                    .chain(file.references.iter().copied())
                    .collect(),
                images: file
                    .tiles
                    .iter()
                    .filter_map(|t| {
                        Some(TileAppearance {
                            texture: t.texture?,
                            region: t.region,
                        })
                    })
                    .collect(),
            };
            let (shared, mut limits) = catalog.shared(&dependencies)?;
            limits.tiles = file.tiles.len();
            limits.colliders += file
                .tiles
                .iter()
                .filter(|t| self.index.layers.iter().any(|l| l.id == t.layer && l.solid))
                .count();
            let source = encode(&file, REGION_LIMIT)?;
            limits.change_bytes = source.len();
            let bytes = encode(&(1, &file, &shared, &limits, &dependencies), BLOCK_LIMIT)?;
            let block = digest(&bytes);
            let name = path_for(&block)?;
            let path = root.join(&name);
            if path.try_exists().map_err(|e| e.to_string())? {
                if read_bytes(&root, &name, BLOCK_LIMIT)? != bytes {
                    return Err("Conflicting regional block".into());
                }
            } else {
                write_new(&path, &bytes)?;
            }
            rebuilt.push(entry.coord);
            manifest.entries.push(Entry {
                coord: entry.coord,
                bytes: bytes.len(),
                block,
                source: digest(&source),
                shared,
                dependencies,
                limits,
            });
        }
        verify(&root, &manifest)?;
        let bytes = encode(&manifest, MANIFEST_LIMIT)?;
        let manifest_hash = digest(&bytes);
        if !target.exists() || read_bytes(&root, MANIFEST, MANIFEST_LIMIT)? != bytes {
            crate::atomic_write(&target, &bytes)?;
        }
        Ok(RegionBuild {
            rebuilt,
            manifest_hash,
        })
    }
    /// Check the manifest and every referenced block against a trusted build hash.
    pub fn verify_region_bundle(directory: &Path, manifest_hash: &str) -> Result<(), String> {
        let root = directory.canonicalize().map_err(|e| e.to_string())?;
        let bytes = read_bytes(&root, MANIFEST, MANIFEST_LIMIT)?;
        if digest(&bytes) != manifest_hash {
            return Err("Region manifest changed".into());
        }
        verify(
            &root,
            &serde_json::from_slice(&bytes).map_err(|e| e.to_string())?,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mir_engine::texture::TextureAsset;

    #[test]
    fn shared_frames_and_boundary_owners_rebuild_only_their_users() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("source");
        let output = tmp.path().join("incremental");
        let mut project = Project::new("Dock".into(), "empty").unwrap();
        let base = Uuid::from_u128(71);
        let frame = Uuid::from_u128(72);
        for (id, name, hash) in [(base, "water", "a"), (frame, "foam", "b")] {
            project.textures.insert(
                id,
                TextureAsset {
                    name: name.into(),
                    folder: None,
                    sha256: hash.repeat(64),
                    width: 2,
                    height: 2,
                },
            );
        }
        project.scene.tile_clips.insert(
            base,
            FrameClip {
                frames: vec![base, frame],
                fps: 6.,
                looping: true,
                exposures_v1: vec![],
            },
        );
        for (x, texture) in [(63, Some(base)), (64, Some(base)), (-70, None)] {
            project.scene.tiles.push(Tile {
                cell: [x, 2],
                layer: Layer::Ground,
                texture,
                region: None,
            });
        }
        let entity = Entity::sprite("Harbour", [64., 4., 0.], [2., 2., 1.], [1.; 4]);
        let id = entity.id;
        project.scene.entities.push(entity);
        let mut world = WorldIndex::from_scene(&root, &project.scene).unwrap();
        let left = RegionCoord([0, 0]);
        let right = RegionCoord([1, 0]);
        assert_eq!(world.read_region_objects(left).unwrap().1, vec![id]);
        assert_eq!(world.read_region_objects(right).unwrap().0[0].id, id);
        let initial = world.build_regions(&project, &output).unwrap();
        assert_eq!(initial.rebuilt.len(), 3);
        assert!(
            world
                .build_regions(&project, &output)
                .unwrap()
                .rebuilt
                .is_empty()
        );
        project.textures.get_mut(&frame).unwrap().sha256 = "c".repeat(64);
        let update = world.build_regions(&project, &output).unwrap();
        assert_eq!(update.rebuilt, vec![left, right]);
        assert_ne!(initial.manifest_hash, update.manifest_hash);
        project
            .scene
            .entities
            .iter_mut()
            .find(|e| e.id == id)
            .unwrap()
            .transform
            .position[1] += 0.25;
        assert_eq!(world.save_scene(&project.scene).unwrap(), 1);
        let update = world.build_regions(&project, &output).unwrap();
        assert_eq!(update.rebuilt, vec![left, right]);
        let full = tmp.path().join("full");
        assert_eq!(
            update.manifest_hash,
            world.build_regions(&project, &full).unwrap().manifest_hash
        );
        WorldIndex::verify_region_bundle(&output, &update.manifest_hash).unwrap();
        let bytes = fs::read(output.join(MANIFEST)).unwrap();
        assert_eq!(bytes, fs::read(full.join(MANIFEST)).unwrap());
        let manifest: Manifest = serde_json::from_slice(&bytes).unwrap();
        for entry in &manifest.entries {
            let name = path_for(&entry.block).unwrap();
            assert_eq!(
                fs::read(full.join(&name)).unwrap(),
                fs::read(output.join(name)).unwrap()
            );
        }
        // A damaged input cannot replace a previously verified output.
        fs::write(root.join(left.path()), b"broken").unwrap();
        assert!(world.build_regions(&project, &output).is_err());
        WorldIndex::verify_region_bundle(&output, &update.manifest_hash).unwrap();
        let name = path_for(&manifest.entries[0].block).unwrap();
        fs::remove_file(output.join(&name)).unwrap();
        assert!(WorldIndex::verify_region_bundle(&output, &update.manifest_hash).is_err());
        fs::write(output.join(&name), b"broken").unwrap();
        assert!(WorldIndex::verify_region_bundle(&output, &update.manifest_hash).is_err());
        let mut changed = manifest;
        changed.version += 1;
        let bytes = serde_json::to_vec(&changed).unwrap();
        fs::write(full.join(MANIFEST), &bytes).unwrap();
        assert!(WorldIndex::verify_region_bundle(&full, &digest(&bytes)).is_err());
    }
}
