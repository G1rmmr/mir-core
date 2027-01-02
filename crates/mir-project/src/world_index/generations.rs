use super::*;

const PREVIOUS: &str = "previous.mirworld";

fn local_path(root: &Path, name: &str) -> Result<PathBuf, String> {
    let path = confined(root, name, false)?;
    if path != root.join(name) {
        return Err("Linked world files are not allowed".into());
    }
    Ok(path)
}

// Lock a stable file because the index inode is replaced on commit. A
// concurrently spawned process can briefly inherit the descriptor. Release
// the lock explicitly on every return, even while a duplicate is open.
pub(super) struct WriterLock(fs::File);

impl WriterLock {
    pub(super) fn acquire(root: &Path, name: &str) -> Result<Self, String> {
        let file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(local_path(root, name)?)
            .map_err(|e| e.to_string())?;
        file.try_lock()
            .map_err(|e| format!("Cannot lock {name}: {e}"))?;
        Ok(Self(file))
    }
}

impl Drop for WriterLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

impl WorldIndex {
    /// Read the index which was current immediately before the last save.
    /// A previous snapshot is readable but cannot overwrite a newer revision.
    pub fn previous(directory: &Path) -> Result<Self, String> {
        let root = directory.canonicalize().map_err(|e| e.to_string())?;
        let index: IndexFile = read_json(&root, PREVIOUS, INDEX_LIMIT)?;
        let layers = index.validate()?;
        Ok(Self {
            root,
            index,
            layers,
        })
    }

    /// Commit a complete scene. Writes only changed payloads and finally
    /// atomically switches the index. Returns the number of new region files.
    pub fn save_scene(&mut self, scene: &Scene) -> Result<usize, String> {
        self.save_with(scene, |_| {})
    }

    fn save_with(
        &mut self,
        scene: &Scene,
        after_write: impl FnMut(usize),
    ) -> Result<usize, String> {
        if self.world_id() != scene.id || self.index.references.is_none() {
            return Err("Scene cannot replace an unrelated or tile-only world".into());
        }
        let (index, files) = scene::split(scene)?;
        self.publish(index, files.into_values(), Some(scene), after_write)
    }

    /// Apply replacements to a streamed tile world without materializing
    /// untouched regions. An empty payload deletes the corresponding region.
    pub fn replace_regions(
        &mut self,
        edits: impl IntoIterator<Item = Region>,
    ) -> Result<usize, String> {
        if self.index.references.is_some() {
            return Err("An indexed scene must be saved with its object references".into());
        }
        let world = self.index.world;
        self.publish(
            self.index.clone(),
            edits.into_iter().map(|r| RegionFile {
                version: REGION_VERSION,
                world,
                coord: r.coord,
                tiles: r.tiles,
                owners: vec![],
                references: vec![],
            }),
            None,
            |_| {},
        )
    }

    fn publish(
        &mut self,
        mut index: IndexFile,
        files: impl IntoIterator<Item = RegionFile>,
        scene: Option<&Scene>,
        mut after_write: impl FnMut(usize),
    ) -> Result<usize, String> {
        let _lock = WriterLock::acquire(&self.root, "world.lock")?;
        let baseline = encode(&self.index, INDEX_LIMIT)?;
        let check_current = || -> Result<(), String> {
            let disk: IndexFile = read_json(&self.root, INDEX_NAME, INDEX_LIMIT)?;
            if encode(&disk, INDEX_LIMIT)? != baseline {
                return Err("World changed on disk".into());
            }
            Ok(())
        };
        check_current()?;
        let previous = local_path(&self.root, PREVIOUS)?;
        if previous.try_exists().map_err(|e| e.to_string())?
            && Self::previous(&self.root)?.world_id() != index.world
        {
            return Err("Previous index belongs to another world".into());
        }
        let layers = index.layers.iter().map(|l| l.id).collect();
        let mut entries: BTreeMap<_, _> = std::mem::take(&mut index.regions)
            .into_iter()
            .map(|r| (r.coord, r))
            .collect();
        let mut touched = BTreeSet::new();
        let generation = Uuid::new_v4();
        let mut written = 0;
        for file in files {
            let coord = file.coord;
            coord.cell([0, 0])?;
            if touched.len() >= MAX_REGIONS || !touched.insert(coord) {
                return Err("Duplicate or excess region edit".into());
            }
            let old = self
                .index
                .regions
                .binary_search_by_key(&coord, |r| r.coord)
                .ok()
                .map(|i| &self.index.regions[i]);
            if let Some(entry) = old {
                self.read_file(entry)?;
            }
            if scene.is_none() && file.tiles.is_empty() {
                entries.remove(&coord);
                continue;
            }
            file.validate(&index, &layers)?;
            let bytes = encode(&file, REGION_LIMIT)?;
            let entry = file.entry(&bytes, Some(generation));
            if let Some(old) = old
                && (old.digest == entry.digest
                    || (old.digest.is_none()
                        && read_bytes(&self.root, &old.path(), REGION_LIMIT)? == bytes))
            {
                entries.insert(coord, old.clone());
                continue;
            }
            let path = local_path(&self.root, &entry.path())?;
            write_new(&path, &bytes)?;
            written += 1;
            after_write(written);
            entries.insert(coord, entry);
        }
        if scene.is_some() {
            for old in &self.index.regions {
                if !touched.contains(&old.coord) {
                    self.read_file(old)?;
                }
            }
        }
        index.regions = entries.into_values().collect();
        let next = Self {
            root: self.root.clone(),
            layers: index.validate()?,
            index,
        };
        if let Some(source) = scene {
            let restored = next.restore_scene()?;
            if &restored != source {
                return Err("Restored scene differs before publication".into());
            }
        } else {
            for entry in &next.index.regions {
                if entry.generation == Some(generation) {
                    next.read_file(entry)?;
                }
            }
        }
        let bytes = encode(&next.index, INDEX_LIMIT)?;
        if bytes != baseline {
            check_current()?;
            crate::atomic_write(&previous, &baseline)?;
            crate::atomic_write(&self.root.join(INDEX_NAME), &bytes)?;
            *self = next;
        }
        Ok(written)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mir_editor_core::{Edit, Editor, Transaction};
    use mir_engine::{Project, tilemap};

    #[test]
    fn writer_excludes_competitors_but_releases_with_a_descriptor_still_alive() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let lock = WriterLock::acquire(&root, "world.lock").unwrap();
        let inherited = lock.0.try_clone().unwrap();
        assert!(WriterLock::acquire(&root, "world.lock").is_err());
        drop(lock);
        let _next = WriterLock::acquire(&root, "world.lock").unwrap();
        drop(inherited);
    }

    fn tile(x: i16) -> Tile {
        Tile {
            cell: [x, 4],
            layer: Layer::Ground,
            texture: None,
            region: None,
        }
    }
    fn current(path: &Path) -> Scene {
        WorldIndex::open(path).unwrap().restore_scene().unwrap()
    }

    #[test]
    fn interrupted_stroke_is_invisible_until_both_files_are_ready() {
        const KEY: &str = "MIR_TEST_EXIT_BETWEEN_REGION_WRITES";
        if let Some(root) = std::env::var_os(KEY) {
            let mut index = WorldIndex::open(Path::new(&root)).unwrap();
            let mut edited = index.restore_scene().unwrap();
            edited.tiles.extend([tile(63), tile(64)]);
            index
                .save_with(&edited, |n| {
                    if n == 1 {
                        std::process::exit(73)
                    }
                })
                .unwrap();
            panic!("Expected one staged write");
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("dock");
        let mut project = Project::new("Dock".into(), "empty").unwrap();
        project.scene.tiles.push(tile(-66));
        let mut editor = Editor::new(project).unwrap();
        let before = editor.snapshot().project.scene;
        let mut index = WorldIndex::from_scene(&root, &before).unwrap();
        let mut stale = WorldIndex::open(&root).unwrap();
        let unrelated = root.join(RegionCoord::of_cell([-66, 4]).0.path());
        let fingerprint = || {
            (
                fs::read(&unrelated).unwrap(),
                unrelated.metadata().unwrap().modified().unwrap(),
            )
        };
        let untouched = fingerprint();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap()])
            .env(KEY, &root)
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(73));
        assert_eq!(current(&root), before);
        editor
            .apply(&Transaction {
                project_id: editor.snapshot().project.id,
                base_revision: 0,
                request_id: Uuid::new_v4(),
                label: "Dock stroke".into(),
                operations: vec![Edit::PaintTiles {
                    layer: Layer::Ground,
                    cells: BTreeSet::from([[63, 4], [64, 4]]),
                    erase: false,
                    texture: None,
                    region: None,
                }],
            })
            .unwrap();
        let after = editor.snapshot().project.scene;
        assert_eq!(index.save_scene(&after).unwrap(), 2);
        assert_eq!(index.save_scene(&after).unwrap(), 0);
        assert_eq!(
            WorldIndex::previous(&root)
                .unwrap()
                .restore_scene()
                .unwrap(),
            before
        );
        assert_eq!(current(&root), after);
        assert!(stale.save_scene(&before).is_err());
        editor.undo(editor.snapshot().revision).unwrap();
        index.save_scene(&editor.snapshot().project.scene).unwrap();
        assert_eq!(current(&root), before);
        editor.redo(editor.snapshot().revision).unwrap();
        index.save_scene(&editor.snapshot().project.scene).unwrap();
        assert_eq!(current(&root), after);
        assert_eq!(untouched, fingerprint());
    }

    #[test]
    fn regional_patch_keeps_a_readable_snapshot_and_rejects_partial_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("large");
        let region = |x| Region {
            coord: RegionCoord([x, 0]),
            tiles: vec![RegionTile {
                local: [0, 0],
                layer: Layer::Ground,
                texture: None,
                region: None,
                scene_order: None,
            }],
        };
        let mut world = WorldIndex::create(
            &root,
            Uuid::new_v4(),
            tilemap::defaults(),
            BTreeMap::new(),
            [region(0)],
        )
        .unwrap();
        let mut invalid = region(1);
        invalid.tiles[0].local = [64, 1];
        assert!(world.replace_regions([region(2), invalid]).is_err());
        assert_eq!(WorldIndex::open(&root).unwrap().regions().count(), 1);
        let mut delete = region(0);
        delete.tiles.clear();
        assert_eq!(
            world
                .replace_regions([delete, region(1), region(2)])
                .unwrap(),
            2
        );
        assert_eq!(world.read_region(region(0).coord).unwrap(), None);
        assert_eq!(
            WorldIndex::previous(&root)
                .unwrap()
                .read_region(region(0).coord)
                .unwrap(),
            Some(region(0))
        );
    }
}
