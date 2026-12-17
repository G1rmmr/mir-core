use crate::{Edit, exposure::ExposureTarget};
use mir_engine::{
    Project,
    authoring::{FrameClip, FrameExposure},
    tilemap::{Cell, Layer, Tile},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub clip: FrameClip,
    pub tiles: Vec<Tile>,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct Conflict {
    pub path: String,
    pub base: Value,
    pub local: Value,
    pub incoming: Value,
}

fn pick<T: PartialEq + Serialize>(
    base: T,
    local: T,
    incoming: T,
    path: impl FnOnce() -> String,
    conflicts: &mut Vec<Conflict>,
) -> T {
    if local == base {
        return incoming;
    }
    if incoming != base && incoming != local {
        conflicts.push(Conflict {
            path: path(),
            base: json!(base),
            local: json!(local),
            incoming: json!(incoming),
        });
    }
    local
}

pub fn frame_and_tile_edits(
    project: &Project,
    target: ExposureTarget,
    state: Uuid,
    base: &Snapshot,
    incoming: &Snapshot,
) -> Result<Result<Vec<Edit>, Vec<Conflict>>, String> {
    let Some(local) = target.clip(project, state) else {
        // The state (or its owner) disappeared locally. Keep the complete clips
        // for recovery and do not propose a partial merge of the scene tiles.
        let path = match target {
            ExposureTarget::Shared(id) => format!("animation_assets/{id}/states/{state}/clip"),
            ExposureTarget::Embedded(id) => {
                format!("entities/{id}/animation_set/states/{state}/clip")
            }
        };
        return Ok(Err(vec![Conflict {
            path,
            base: json!(base.clip),
            local: Value::Null,
            incoming: json!(incoming.clip),
        }]));
    };
    let mut conflicts = Vec::new();
    let clip = merge_clip(local, &base.clip, &incoming.clip, &mut conflicts)?;
    let tiles = merge_tiles(
        &project.scene.tiles,
        &base.tiles,
        &incoming.tiles,
        &mut conflicts,
    )?;
    for key in &clip.exposures_v1 {
        if !project.textures.contains_key(&key.texture) {
            conflicts.push(Conflict {
                path: format!("exposures/{}/texture", key.id),
                base: json!(base.clip.exposures_v1.iter().find(|old| old.id == key.id)),
                local: json!(local.exposures_v1.iter().find(|old| old.id == key.id)),
                incoming: json!(key),
            });
        }
    }
    let local_tiles = cells(&project.scene.tiles)?;
    let mut strokes = BTreeMap::<_, BTreeSet<Cell>>::new();
    for ((layer, cell), tile) in tiles {
        let old = local_tiles.get(&(layer, cell));
        if tile == old.copied() {
            continue;
        }
        if tile.is_some_and(|tile| project.validate_tile_texture(tile).is_err()) {
            conflicts.push(Conflict {
                path: format!("tiles/{layer:?}/{}/{}", cell[0], cell[1]),
                base: json!(
                    base.tiles
                        .iter()
                        .find(|tile| tile.layer == layer && tile.cell == cell)
                ),
                local: json!(old),
                incoming: json!(tile),
            });
            continue;
        }
        strokes
            .entry((
                layer,
                tile.is_none(),
                tile.and_then(|tile| tile.texture),
                tile.and_then(|tile| tile.region),
            ))
            .or_default()
            .insert(cell);
    }
    if !conflicts.is_empty() {
        return Ok(Err(conflicts));
    }
    clip.validate(project)?;
    let mut changes: Vec<_> = strokes
        .into_iter()
        .map(
            |((layer, erase, texture, region), cells)| Edit::PaintTiles {
                layer,
                cells,
                erase,
                texture,
                region,
            },
        )
        .collect();
    if &clip != local {
        changes.push(target.clip_edit(project, state, clip)?);
    }
    Ok(Ok(changes))
}

fn keys(clip: &FrameClip) -> Result<BTreeMap<Uuid, &FrameExposure>, String> {
    let by_id: BTreeMap<_, _> = clip.exposures_v1.iter().map(|key| (key.id, key)).collect();
    if by_id.len() != clip.exposures_v1.len() {
        return Err("An animation side contains duplicate exposure IDs".into());
    }
    Ok(by_id)
}

fn merge_clip(
    local: &FrameClip,
    base: &FrameClip,
    incoming: &FrameClip,
    conflicts: &mut Vec<Conflict>,
) -> Result<FrameClip, String> {
    let (ancestor, ours, theirs) = (keys(base)?, keys(local)?, keys(incoming)?);
    let ids: BTreeSet<_> = ancestor
        .keys()
        .chain(ours.keys())
        .chain(theirs.keys())
        .copied()
        .collect();
    let mut merged = BTreeMap::new();
    for id in ids {
        if let Some(key) = pick(
            ancestor.get(&id),
            ours.get(&id),
            theirs.get(&id),
            || format!("exposures/{id}"),
            conflicts,
        ) {
            merged.insert(id, (**key).clone());
        }
    }
    let order = |clip: &FrameClip| -> Vec<Uuid> {
        clip.exposures_v1
            .iter()
            .map(|key| key.id)
            .filter(|id| merged.contains_key(id))
            .collect()
    };
    let common = |list: &[Uuid]| -> Vec<Uuid> {
        list.iter()
            .copied()
            .filter(|id| {
                ancestor.contains_key(id) && ours.contains_key(id) && theirs.contains_key(id)
            })
            .collect()
    };
    let (original, local_order, incoming_order) = (order(base), order(local), order(incoming));
    let mut order = local_order.clone();
    let common_base = common(&original);
    let common_local = common(&local_order);
    let common_incoming = common(&incoming_order);
    let conflict_count = conflicts.len();
    let append = if common_incoming != common_base && common_local == common_base {
        std::mem::replace(&mut order, incoming_order.clone())
    } else {
        pick(
            common_base,
            common_local,
            common_incoming,
            || "exposures/order".into(),
            conflicts,
        );
        incoming_order.clone()
    };
    let mut insertion = 0;
    for id in append {
        insertion = if let Some(index) = order.iter().position(|key| *key == id) {
            index + 1
        } else {
            order.insert(insertion, id);
            insertion + 1
        };
    }
    let positions: BTreeMap<_, _> = order
        .iter()
        .enumerate()
        .map(|(index, id)| (*id, index))
        .collect();
    if conflicts.len() == conflict_count
        && [&local_order, &incoming_order].into_iter().any(|side| {
            side.windows(2).any(|pair| {
                (!ancestor.contains_key(&pair[0]) || !ancestor.contains_key(&pair[1]))
                    && positions[&pair[0]] > positions[&pair[1]]
            })
        })
    {
        conflicts.push(Conflict {
            path: "exposures/order".into(),
            base: json!(original),
            local: json!(local_order),
            incoming: json!(incoming_order),
        });
    }
    Ok(FrameClip {
        exposures_v1: order
            .into_iter()
            .filter_map(|id| merged.remove(&id))
            .collect(),
        frames: pick(
            &base.frames,
            &local.frames,
            &incoming.frames,
            || "clip/frames".into(),
            conflicts,
        )
        .clone(),
        fps: pick(
            base.fps,
            local.fps,
            incoming.fps,
            || "clip/fps".into(),
            conflicts,
        ),
        looping: pick(
            base.looping,
            local.looping,
            incoming.looping,
            || "clip/looping".into(),
            conflicts,
        ),
    })
}

type TileKey = (Layer, Cell);

fn cells(tiles: &[Tile]) -> Result<BTreeMap<TileKey, &Tile>, String> {
    let map: BTreeMap<_, _> = tiles
        .iter()
        .map(|tile| ((tile.layer, tile.cell), tile))
        .collect();
    if map.len() != tiles.len() {
        return Err("A tile side contains duplicate coordinates on a layer".into());
    }
    Ok(map)
}

fn merge_tiles<'a>(
    local: &'a [Tile],
    base: &'a [Tile],
    incoming: &'a [Tile],
    conflicts: &mut Vec<Conflict>,
) -> Result<BTreeMap<TileKey, Option<&'a Tile>>, String> {
    let (base, ours, theirs) = (cells(base)?, cells(local)?, cells(incoming)?);
    let keys: BTreeSet<_> = base
        .keys()
        .chain(ours.keys())
        .chain(theirs.keys())
        .copied()
        .collect();
    Ok(keys
        .into_iter()
        .map(|key @ (layer, [x, y])| {
            let tile = pick(
                base.get(&key),
                ours.get(&key),
                theirs.get(&key),
                || format!("tiles/{layer:?}/{x}/{y}"),
                conflicts,
            );
            (key, tile.copied())
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Editor, tests::commit};
    use mir_engine::{Entity, animation::AnimationSet, texture::TextureAsset};

    #[test]
    fn concurrent_insertion_keeps_its_anchors_or_reports_the_order_conflict() {
        let texture = Uuid::new_v4();
        let key = || FrameExposure::new(texture, 1, [8, 8]);
        let base = FrameClip {
            exposures_v1: vec![key(), key(), key()],
            ..Default::default()
        };
        let mut local = base.clone();
        let local_key = key();
        local.exposures_v1.insert(1, local_key.clone());
        let order = |clip: &FrameClip| {
            clip.exposures_v1
                .iter()
                .map(|key| key.id)
                .collect::<Vec<_>>()
        };
        let mut incoming = base.clone();
        let incoming_key = key();
        incoming.exposures_v1.insert(1, incoming_key.clone());
        let mut conflicts = Vec::new();
        let merged = merge_clip(&local, &base, &incoming, &mut conflicts).unwrap();
        assert!(conflicts.is_empty());
        assert_eq!(
            order(&merged),
            [
                base.exposures_v1[0].id,
                incoming_key.id,
                local_key.id,
                base.exposures_v1[1].id,
                base.exposures_v1[2].id
            ]
        );

        let mut reordered = base.clone();
        reordered.exposures_v1.swap(0, 1);
        merge_clip(&local, &base, &reordered, &mut conflicts).unwrap();
        assert_eq!(
            conflicts,
            [Conflict {
                path: "exposures/order".into(),
                base: json!(order(&base)),
                local: json!(order(&local)),
                incoming: json!(order(&reordered)),
            }]
        );
    }

    #[test]
    fn merges_distinct_keys_and_tiles_and_keeps_conflicting_inputs_available() {
        let mut project = Project::new("Merge".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let texture = Uuid::new_v4();
        project.textures.insert(
            texture,
            TextureAsset::from_png(
                "Source".into(),
                include_bytes!("../../mir-engine/tests/fixtures/architecture-baseline/a.png"),
            )
            .unwrap(),
        );
        let mut entity = Entity::sprite("Actor", [0.; 3], [1.; 3], [1.; 4]);
        let mut set = AnimationSet::new("Move".into(), None, None);
        let state = set.entry;
        let clip = &mut set.states[0].clip;
        clip.exposures_v1 = vec![
            FrameExposure::new(texture, 3, [8, 8]),
            FrameExposure::new(texture, 2, [8, 8]),
        ];
        let base = Snapshot {
            clip: clip.clone(),
            tiles: vec![],
        };
        clip.exposures_v1[0].ticks = 4;
        let mut incoming = base.clone();
        let cell = |x| Tile {
            cell: [x, 0],
            layer: Layer::Ground,
            texture: None,
            region: None,
        };
        let cropped = |x| Tile {
            texture: Some(texture),
            region: Some(mir_engine::texture::TextureRegion {
                x: (x - 2) as u32,
                y: 0,
                width: 1,
                height: 1,
            }),
            ..cell(x)
        };
        incoming.tiles = vec![cropped(2), cropped(3), cell(6)];
        project.scene.tiles.push(cell(1));
        let target = ExposureTarget::Embedded(entity.id);
        entity.animation_set = Some(set);
        project.scene.entities.push(entity);
        let changes = |incoming: &Snapshot| {
            frame_and_tile_edits(&project, target, state, &base, incoming).unwrap()
        };
        // Receiving just the three brushes must leave the local clip untouched.
        let strokes = changes(&incoming).unwrap();
        assert_eq!(strokes.len(), 3);
        assert!(
            strokes
                .iter()
                .all(|edit| matches!(edit, Edit::PaintTiles { .. }))
        );

        incoming.clip.exposures_v1[1].ticks = 5;
        let mut editor = Editor::new(project.clone()).unwrap();
        let operations = changes(&incoming).unwrap();
        commit(&mut editor, operations).unwrap();
        let merged = target.clip(&editor.project, state).unwrap();
        assert_eq!(
            merged
                .exposures_v1
                .iter()
                .map(|key| key.ticks)
                .collect::<Vec<_>>(),
            [4, 5]
        );
        // Stroke order is independent of tile coordinates.
        let tiles = |project: &Project| {
            let mut tiles = project.scene.tiles.clone();
            tiles.sort_by_key(|tile| tile.cell);
            tiles
        };
        assert_eq!(
            tiles(&editor.project),
            [cell(1), cropped(2), cropped(3), cell(6)]
        );
        let merged = editor.project.clone();

        // Two crops of one image remain separate brushes across merge and repeat.
        let repeat = |scene: &mir_engine::Scene, width, to| {
            crate::tile_patch::repeat_patch(scene, Layer::Ground, [2, 0], [width, 1], [to, 0])
        };
        let strokes = repeat(&merged.scene, 2, 4).unwrap();
        commit(&mut editor, strokes).unwrap();
        assert_eq!(
            tiles(&editor.project),
            [
                cell(1),
                cropped(2),
                cropped(3),
                Tile {
                    cell: [4, 0],
                    ..cropped(2)
                },
                Tile {
                    cell: [5, 0],
                    ..cropped(3)
                },
                cell(6),
            ]
        );
        let error = repeat(&editor.project.scene, 1, 5).unwrap_err();
        assert!(error.contains("(5, 0)"), "{error}");
        editor.undo(editor.revision).unwrap();
        assert_eq!(editor.project, merged);
        editor.undo(editor.revision).unwrap();
        assert_eq!(editor.project, project);

        let mut invalid = incoming.clone();
        invalid.tiles[0].region.as_mut().unwrap().x = project.textures[&texture].width;
        let rejected = changes(&invalid).unwrap_err();
        assert_eq!(rejected.len(), 1);
        assert_eq!(rejected[0].path, "tiles/Ground/2/0");

        incoming.clip.exposures_v1[0].ticks = 6;
        let conflicts = changes(&incoming).unwrap_err();
        assert_eq!(conflicts.len(), 1);
        assert_eq!(
            conflicts[0].path,
            format!("exposures/{}", base.clip.exposures_v1[0].id)
        );
        assert_eq!(conflicts[0].base["ticks"], 3);
        assert_eq!(conflicts[0].local["ticks"], 4);
        assert_eq!(conflicts[0].incoming["ticks"], 6);

        // Recreating a state under the same name must not redirect a pending merge.
        let actor = &mut project.scene.entities[0];
        let actor_id = actor.id;
        actor.animation_set = Some(AnimationSet::new(
            "Move".into(),
            Some(base.clip.clone()),
            None,
        ));
        assert!(target.clip(&project, state).is_none());
        let conflicts = frame_and_tile_edits(&project, target, state, &base, &incoming)
            .unwrap()
            .unwrap_err();
        assert_eq!(
            conflicts,
            [Conflict {
                path: format!("entities/{actor_id}/animation_set/states/{state}/clip"),
                base: json!(base.clip),
                local: Value::Null,
                incoming: json!(incoming.clip),
            }]
        );
    }
}
