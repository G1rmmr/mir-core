//! Optional regional copies for scenes. The existing project journal remains
//! authoritative during recovery so an interrupted two-file edit is replayed
//! in full, even when the old region index is still current.
use super::*;
use crate::world_index::WorldIndex;

fn folder(root: &Path, id: Uuid, create: bool) -> Result<PathBuf, String> {
    let relative = format!("worlds/{id}");
    let path = confined(root, &relative, create)?;
    if path != root.join(relative) {
        return Err("Linked region folders are not allowed".into());
    }
    Ok(path)
}

pub(super) fn load(
    root: &Path,
    project: &Project,
    pending: bool,
) -> Result<BTreeMap<Uuid, WorldIndex>, String> {
    let mut worlds = BTreeMap::new();
    // Do not reserve the name "worlds" in projects without a regional copy.
    if !root
        .join("worlds")
        .symlink_metadata()
        .is_ok_and(|m| m.is_dir())
    {
        return Ok(worlds);
    }
    for scene in std::iter::once(&project.scene).chain(&project.flow.scenes) {
        let path = folder(root, scene.id, false)?;
        if !path
            .join("world.mirworld")
            .try_exists()
            .map_err(|e| e.to_string())?
        {
            continue;
        }
        let world = WorldIndex::open(&path)?;
        if world.world_id() != scene.id || (!pending && world.restore_scene()? != *scene) {
            return Err(format!(
                "External regional data differs from scene {}",
                scene.id
            ));
        }
        worlds.insert(scene.id, world);
    }
    Ok(worlds)
}

impl ProjectSession {
    /// Opt this scene into region storage. Future ordinary saves update its
    /// regional copy before clearing the recovery journal. Keep .mirscene
    /// intact for existing projects, readers and exports.
    pub fn save_with_regions(&mut self) -> Result<(), String> {
        self.save()?;
        let scene = &self.editor.project.scene;
        if let std::collections::btree_map::Entry::Vacant(entry) = self.worlds.entry(scene.id) {
            let path = folder(&self.root, scene.id, true)?;
            let world = WorldIndex::from_scene(&path, scene)?;
            if world.restore_scene()? != *scene {
                return Err("Regional copy differs from its source".into());
            }
            entry.insert(world);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mir_editor_core::{Edit, Transaction};
    use mir_engine::tilemap::Layer;
    #[test]
    fn regional_save_reopens_after_history_recovery_and_validates_the_index() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("harbour");
        let mut session =
            ProjectSession::create(&root, Project::new("Harbour".into(), "empty").unwrap())
                .unwrap();
        assert!(!root.join("worlds").exists());
        session.save_with_regions().unwrap();
        let before = session.editor.project.scene.clone();
        let path = folder(&session.root, before.id, false).unwrap();
        let tx = Transaction {
            label: "Harbour stroke".into(),
            project_id: session.editor.project.id,
            request_id: Uuid::new_v4(),
            base_revision: session.editor.revision,
            operations: vec![Edit::PaintTiles {
                layer: Layer::Ground,
                cells: [[63, 2], [64, 2]].into(),
                erase: false,
                texture: None,
                region: None,
            }],
        };
        session.apply_transaction(&tx).unwrap();
        let after = session.editor.project.scene.clone();
        session.save().unwrap();
        assert_eq!(
            WorldIndex::open(&path).unwrap().restore_scene().unwrap(),
            after
        );
        session
            .change_history(session.editor.revision, false)
            .unwrap();
        session.save().unwrap();
        assert_eq!(
            WorldIndex::open(&path).unwrap().restore_scene().unwrap(),
            before
        );
        session
            .change_history(session.editor.revision, true)
            .unwrap();
        drop(session);
        let mut session = ProjectSession::open(&root).unwrap();
        assert!(session.recovered);
        assert_eq!(session.editor.project.scene, after);
        session.save().unwrap();
        drop(session);
        let session = ProjectSession::open(&root).unwrap();
        assert!(!session.recovered);
        assert_eq!(
            WorldIndex::open(&path).unwrap().restore_scene().unwrap(),
            after
        );
        drop(session);
        WorldIndex::open(&path)
            .unwrap()
            .save_scene(&before)
            .unwrap();
        assert!(
            ProjectSession::open(&root)
                .err()
                .unwrap()
                .contains("External regional")
        );
    }
}
