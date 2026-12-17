//! Extract repeatable, unparented decoration while keeping gameplay objects in the scene.
use super::*;
use crate::{Entity, Scene, Shape, Visual};

fn decoration(entity: &Entity) -> Option<&Visual> {
    let visual = entity.visual.as_ref()?;
    if visual.shape != Shape::Sprite
        || visual.animation.is_some()
        || visual.material_asset.is_some()
        || visual.material.is_some()
        || visual.region.is_some()
        || visual.material_program.is_some()
        || entity.door_sequence.is_some()
        || visual.flip_x
        || visual.flip_y
        || visual.pivot != [0.5; 2]
        || visual.sort_order != 0
        || visual.blend != crate::BlendMode::Alpha
        || visual.is_sliced()
        || visual.repeats()
        || visual.unlit
        || visual.texture.is_some()
        || visual.color[3] != 1.
    {
        return None;
    }
    // Require the entire entity to be plain artwork. New gameplay components are
    // automatically ineligible until their behaviour is understood by the map editor.
    let mut plain = Entity::empty_with_id(entity.id, &entity.name, entity.transform.position);
    plain.visual = Some(visual.clone());
    plain.draw_layer = entity.draw_layer;
    (&plain == entity).then_some(visual)
}

/// Returns the ids of decoration sprites that share `source`'s visual and draw depth, including `source`.
///
/// Decoration is an opaque, untextured, unanimated sprite with no material, material program,
/// flip or unlit flag, and no components beyond its visual and draw layer.
/// Returns an empty set when `source` is missing or is not decoration.
pub fn matching_decoration(scene: &Scene, source: Uuid) -> BTreeSet<Uuid> {
    let Some((source, visual)) = scene
        .entities
        .iter()
        .find(|e| e.id == source)
        .and_then(|e| Some((e, decoration(e)?)))
    else {
        return BTreeSet::new();
    };
    let depth = scene.draw_depth(source, source.transform.position[2]);
    scene
        .entities
        .iter()
        .filter(|e| {
            scene.draw_depth(e, e.transform.position[2]) == depth && decoration(e) == Some(visual)
        })
        .map(|e| e.id)
        .collect()
}

/// Build a complete proposal before mutating the scene. Editor validation rejects dangling references.
pub fn convert_decoration(
    scene: &mut Scene,
    members: &BTreeSet<Uuid>,
    layer: Layer,
    name: &str,
) -> Result<(), String> {
    if !matches!(layer, Layer::Custom(_)) || scene.layers.iter().any(|l| l.id == layer) {
        return Err("새 타일 레이어를 선택하세요.".into());
    }
    let selected: Vec<_> = scene
        .entities
        .iter()
        .filter(|e| members.contains(&e.id))
        .collect();
    let source = selected
        .first()
        .ok_or("변환할 장식 스프라이트를 선택하세요.")?;
    let visual = decoration(source).ok_or("컴포넌트가 없는 단색 장식 스프라이트를 선택하세요.")?;
    let depth = scene.draw_depth(source, source.transform.position[2]);
    if selected.len() != members.len()
        || selected.iter().any(|e| {
            decoration(e) != Some(visual) || scene.draw_depth(e, e.transform.position[2]) != depth
        })
    {
        return Err("크기, 색, 깊이가 같은 단색 장식만 한 레이어로 변환할 수 있습니다.".into());
    }
    // Referenced entities, including folder members, cannot disappear implicitly.
    if scene.entities.iter().any(|e| {
        e.parent.is_some_and(|id| members.contains(&id))
            || e.camera
                .and_then(|c| c.target)
                .is_some_and(|id| members.contains(&id))
            || e.goal_rule().is_some_and(|g| {
                members.contains(&g.target)
                    || g.victory_label.is_some_and(|id| members.contains(&id))
            })
    }) || scene.folders.values().any(|ids| !ids.is_disjoint(members))
    {
        return Err("다른 엔티티 또는 폴더에서 참조하는 장식이 있습니다.".into());
    }
    let size = [visual.size[0], visual.size[1]];
    let mut pitch = size;
    let mut origin = [0.; 2];
    let mut minimum = [0.; 2];
    for axis in 0..2 {
        let mut positions: Vec<_> = selected
            .iter()
            .map(|e| e.transform.position[axis])
            .collect();
        positions.sort_unstable_by(f32::total_cmp);
        minimum[axis] = positions[0];
        if let Some(spacing) = positions
            .windows(2)
            .map(|pair| pair[1] - pair[0])
            .filter(|&v| v > 0.0001)
            .min_by(f32::total_cmp)
        {
            pitch[axis] = spacing;
        }
        origin[axis] = minimum[axis] - pitch[axis] / 2.;
    }
    let grid = SpriteGrid {
        origin,
        pitch,
        size,
        depth,
        color: visual.color,
        bounce_albedo: visual.bounce_albedo,
    };
    if !grid.valid() {
        return Err("타일 간격 또는 색상이 유효하지 않습니다.".into());
    }
    let mut cells = BTreeSet::new();
    for e in selected {
        let pos = [e.transform.position[0], e.transform.position[1]];
        let cell = SpriteGrid::cell(Some(grid), pos);
        for i in 0..2 {
            let expected = minimum[i] + f32::from(cell[i]) * pitch[i];
            let tolerance = (pitch[i] * 0.0001).max(0.000001);
            if (expected - pos[i]).abs() > tolerance {
                return Err("선택한 장식 중심이 일정한 간격의 격자에 놓여 있지 않습니다.".into());
            }
        }
        if !cells.insert(cell) {
            return Err("같은 셀에 겹친 장식이 있습니다.".into());
        }
    }
    let mut layers = scene.layers.clone();
    layers.push(LayerInfo {
        id: layer,
        name: name.to_owned(),
        solid: false,
        visible: true,
        locked: false,
        y_sort: false,
        grid: Some(grid),
        stack_depth: None,
    });
    validate_layers(&layers)?;
    paint(&mut scene.tiles, layer, &cells, false, None)?;
    scene.layers = layers;
    scene.entities.retain(|e| !members.contains(&e.id));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversion_does_not_discard_a_shared_material_or_a_sprite_region() {
        let mut scene = crate::Project::new("Layer".into(), "empty").unwrap().scene;
        let entity = Entity::sprite("Wall", [0.; 3], [1.; 3], [1.; 4]);
        let id = entity.id;
        assert!(decoration(&entity).is_some());
        scene.entities.push(entity);
        let members = BTreeSet::from([id]);
        let crop = crate::texture::TextureRegion {
            x: 1,
            y: 0,
            width: 1,
            height: 1,
        };
        let shared = Some(Uuid::new_v4());
        // The editor can also see an incomplete selection before validation.
        for (material, region) in [(shared, None), (shared, Some(crop)), (None, Some(crop))] {
            let visual = scene.entities.last_mut().unwrap().visual.as_mut().unwrap();
            visual.material_asset = material;
            visual.region = region;
            let before = scene.clone();
            assert!(matching_decoration(&scene, id).is_empty());
            assert!(convert_decoration(&mut scene, &members, Layer::Custom(1), "Wall").is_err());
            assert_eq!(scene, before);
        }
    }
}
