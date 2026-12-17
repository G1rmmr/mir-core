use crate::Edit;
use mir_engine::{
    Scene,
    tilemap::{Cell, Layer, MAX_TILES},
};
use std::collections::{BTreeMap, BTreeSet};

/// Reuse the paint transaction and preserve any manually edited destination cells.
pub fn repeat_patch(
    scene: &Scene,
    layer: Layer,
    source: Cell,
    size: [u16; 2],
    destination: Cell,
) -> Result<Vec<Edit>, String> {
    let layer_info = scene
        .layers
        .iter()
        .find(|item| item.id == layer)
        .ok_or("Unknown tile layer")?;
    if layer_info.locked {
        return Err("The tile layer is locked".into());
    }
    if size.contains(&0) || usize::from(size[0]) * usize::from(size[1]) > MAX_TILES {
        return Err("The repeat region must fit the map tile budget".into());
    }
    let end = |start: Cell| -> Result<[i32; 2], String> {
        let end = std::array::from_fn(|axis| i32::from(start[axis]) + i32::from(size[axis]));
        if end.iter().any(|axis| *axis > i32::from(i16::MAX) + 1) {
            return Err("The repeat region extends beyond the grid".into());
        }
        Ok(end)
    };
    let source_end = end(source)?;
    end(destination)?;
    let cells: BTreeMap<_, _> = scene
        .tiles
        .iter()
        .filter(|tile| tile.layer == layer)
        .map(|tile| (tile.cell, (tile.texture, tile.region)))
        .collect();
    let mut additions: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
    for (&cell, &brush) in &cells {
        if !(0..2)
            .all(|axis| cell[axis] >= source[axis] && i32::from(cell[axis]) < source_end[axis])
        {
            continue;
        }
        let target: Cell = std::array::from_fn(|axis| {
            (i32::from(destination[axis]) + i32::from(cell[axis]) - i32::from(source[axis])) as i16
        });
        if let Some(existing) = cells.get(&target) {
            if *existing != brush {
                return Err(format!(
                    "The repeat would replace a manually painted tile at ({}, {})",
                    target[0], target[1]
                ));
            }
        } else {
            additions.entry(brush).or_default().insert(target);
        }
    }
    if scene.tiles.len() + additions.values().map(BTreeSet::len).sum::<usize>() > MAX_TILES {
        return Err("The repeat would exceed the scene tile limit".into());
    }
    Ok(additions
        .into_iter()
        .map(|((texture, region), cells)| Edit::PaintTiles {
            layer,
            cells,
            erase: false,
            texture,
            region,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Editor, tests::commit};
    use mir_engine::{Project, tilemap::Tile};
    use uuid::Uuid;

    #[test]
    fn repeats_the_authored_dock_and_both_chunk_seams_in_one_undoable_stroke() {
        for (layer, [x, y], to) in [
            (Layer::Custom(4), [0, 0], 16),
            (Layer::Ground, [15, -1], 17),
            (Layer::Background, [-17, 0], -15),
        ] {
            let mut project = Project::new("Tile repeat".into(), "empty").unwrap();
            project.settings.two_dimensional = true;
            let tile = |x| Tile {
                layer,
                cell: [x, y],
                texture: None,
                region: None,
            };
            if layer == Layer::Custom(4) {
                let dock: Scene = serde_json::from_str(include_str!(
                    "../../../examples/nightwatch-harbour/scenes/main.mirscene"
                ))
                .unwrap();
                project.scene.layers = dock.layers;
                project.scene.tiles = dock.tiles;
            } else {
                project.scene.tiles = vec![tile(x), tile(x + 1)];
            }

            let repeat = |scene: &Scene| repeat_patch(scene, layer, [x, y], [2, 1], [to, y]);
            let operations = repeat(&project.scene).unwrap();
            let [
                Edit::PaintTiles {
                    layer: chosen,
                    cells,
                    erase: false,
                    texture: None,
                    region: None,
                },
            ] = operations.as_slice()
            else {
                panic!("expected one flat-color stroke for {layer:?}");
            };
            assert_eq!(*chosen, layer);
            assert_eq!(*cells, BTreeSet::from([[to, y], [to + 1, y]]));

            // The expected map must not go through the same paint code as the edit.
            let mut expected = project.scene.tiles.clone();
            expected.extend([tile(to), tile(to + 1)]);
            let mut editor = Editor::new(project.clone()).unwrap();
            commit(&mut editor, operations).unwrap();
            assert_eq!(editor.project.scene.tiles, expected, "{layer:?}");
            assert!(repeat(&editor.project.scene).unwrap().is_empty());

            let mut changed = editor.project.scene.clone();
            changed
                .tiles
                .iter_mut()
                .find(|t| **t == tile(to))
                .unwrap()
                .texture = Some(Uuid::new_v4());
            let error = repeat(&changed).unwrap_err();
            assert!(error.contains(&format!("({to}, {y})")), "{error}");
            editor.undo(editor.revision).unwrap();
            assert_eq!(editor.project, project);
        }
    }
}
