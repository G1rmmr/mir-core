use super::*;
use mir_engine::tilemap::{self, Cell, Layer, LayerInfo, MAX_TILES, Tile};

fn editable(project: &Project, id: Layer) -> Result<&LayerInfo, String> {
    project
        .scene
        .layers
        .iter()
        .find(|l| l.id == id && !l.locked && l.visible)
        .ok_or_else(|| "Layer is hidden, locked or missing".into())
}

pub(super) fn selection(
    project: &mut Project,
    layer: Layer,
    remove: &BTreeSet<Cell>,
    tiles: &[Tile],
) -> Result<(), String> {
    editable(project, layer)?;
    if remove.len() > MAX_TILES || tiles.len() > MAX_TILES {
        return Err("Tile selection exceeds map capacity".into());
    }
    let current = &mut project.scene.tiles;
    let mut occupied: BTreeSet<_> = current
        .iter()
        .filter(|t| t.layer == layer)
        .map(|t| t.cell)
        .collect();
    if remove.iter().any(|c| !occupied.remove(c)) {
        return Err("Tile selection has changed".into());
    }
    if current.len() - remove.len() + tiles.len() > MAX_TILES
        || tiles
            .iter()
            .any(|t| t.layer != layer || !occupied.insert(t.cell))
    {
        return Err("Selection exceeds capacity or overlaps existing tiles".into());
    }
    current.retain(|t| t.layer != layer || !remove.contains(&t.cell));
    current.extend_from_slice(tiles);
    Ok(())
}

pub(super) fn remove_layer(
    project: &mut Project,
    layer: Layer,
    replacement: Option<Layer>,
) -> Result<(), String> {
    let source = editable(project, layer)?;
    if project.scene.layers.len() <= 1 {
        return Err("Cannot delete the last layer".into());
    }
    if let Some(target) = replacement {
        let destination = editable(project, target)?;
        if layer == target || source.grid != destination.grid || source.solid != destination.solid {
            return Err("Replacement must preserve the layer grid and collision settings".into());
        }
        let occupied: BTreeSet<_> = project
            .scene
            .tiles
            .iter()
            .filter(|t| t.layer == target)
            .map(|t| t.cell)
            .collect();
        for tile in &mut project.scene.tiles {
            if tile.layer == layer {
                if occupied.contains(&tile.cell) {
                    return Err("Replacement would overwrite a tile".into());
                }
                tile.layer = target;
            }
        }
        for entity in &mut project.scene.entities {
            if entity.draw_layer == Some(layer) {
                if entity.prefab.is_some() {
                    return Err("Unlink the prefab before changing its layer".into());
                }
                entity.draw_layer = Some(target);
            }
        }
    } else {
        let removed: BTreeSet<_> = project
            .scene
            .entities
            .iter()
            .filter(|e| e.draw_layer == Some(layer))
            .map(|e| e.id)
            .collect();
        if !removed.is_empty() {
            let retained = project.scene.entities.len() - removed.len();
            delete_entities(project, removed)?;
            if project.scene.entities.len() != retained {
                return Err("Layer deletion would remove entities from another layer".into());
            }
        }
        project.scene.tiles.retain(|t| t.layer != layer);
    }
    project.scene.layers.retain(|l| l.id != layer);
    if project.settings.two_dimensional
        && project.scene.layers.iter().any(|l| l.stack_depth.is_some())
    {
        tilemap::apply_2d_stack_order(&mut project.scene.layers);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn edit(editor: &mut Editor, operation: Edit) -> Result<(), String> {
        editor.apply(&Transaction {
            request_id: Uuid::new_v4(),
            project_id: editor.project.id,
            base_revision: editor.revision,
            label: "Dock".into(),
            operations: vec![operation],
        })
    }
    #[test]
    fn selection_and_layer_deletion_restore_placement_and_collision_in_one_undo() {
        let mut project = Project::new("Harbour".into(), "empty").unwrap();
        let layer = Layer::Ground;
        let mut sprite = Entity::sprite("Torch", [64., 1., 0.], [1.; 3], [1.; 4]);
        sprite.draw_layer = Some(layer);
        project.scene.entities.push(sprite);
        let mut editor = Editor::new(project).unwrap();
        let tiles: Vec<_> = (0..300)
            .map(|x| Tile {
                cell: [x, 0],
                layer,
                texture: None,
                region: None,
            })
            .collect();
        edit(
            &mut editor,
            Edit::TileSelection {
                layer,
                remove: BTreeSet::new(),
                tiles: tiles.clone(),
            },
        )
        .unwrap();
        let before = editor.snapshot().project;
        assert!(
            edit(
                &mut editor,
                Edit::TileSelection {
                    layer,
                    remove: BTreeSet::new(),
                    tiles
                }
            )
            .is_err()
        );
        assert_eq!(editor.snapshot().project, before);
        assert!(!tilemap::ground_runs(&before.scene.tiles, &before.scene.layers).is_empty());
        edit(
            &mut editor,
            Edit::RemoveMapLayer {
                layer,
                replacement: None,
            },
        )
        .unwrap();
        assert!(editor.project.scene.tiles.is_empty());
        assert!(
            !editor
                .project
                .scene
                .entities
                .iter()
                .any(|e| e.draw_layer == Some(layer))
        );
        editor.undo(editor.revision).unwrap();
        assert_eq!(editor.project, before);
        editor.redo(editor.revision).unwrap();
        assert!(editor.project.scene.tiles.is_empty());
    }
    #[test]
    fn replacement_is_atomic_and_honours_locks_and_grid() {
        let mut project = Project::new("Map".into(), "empty").unwrap();
        let layer = Layer::Ground;
        let dest = Layer::Background;
        project.scene.tiles.push(Tile {
            layer,
            cell: [-64, 0],
            texture: None,
            region: None,
        });
        let action = || Edit::RemoveMapLayer {
            layer,
            replacement: Some(dest),
        };
        let mut editor = Editor::new(project.clone()).unwrap();
        assert!(edit(&mut editor, action()).is_err());
        let target = project
            .scene
            .layers
            .iter_mut()
            .find(|l| l.id == dest)
            .unwrap();
        target.solid = true;
        target.locked = true;
        let mut editor = Editor::new(project.clone()).unwrap();
        assert!(edit(&mut editor, action()).is_err());
        project
            .scene
            .layers
            .iter_mut()
            .find(|l| l.id == dest)
            .unwrap()
            .locked = false;
        let mut editor = Editor::new(project.clone()).unwrap();
        edit(&mut editor, action()).unwrap();
        assert_eq!(editor.project.scene.tiles[0].layer, dest);
        editor.undo(editor.revision).unwrap();
        assert_eq!(editor.project, project);
    }
}
