//! Reusable entity subtrees. Only entity references are remapped; project assets keep their IDs.
use crate::{ComponentDefinition, Entity, Scene};
use std::collections::BTreeMap;
use uuid::Uuid;

pub use crate::prefab::capture;

/// Version of the `.mircomposition` file [`to_file`] writes. Version 3 added the optional
/// `id`, `name` and `max_instances` keys that a project prefab file carries.
pub const FILE_VERSION: u32 = 3;

/// The `.mircomposition` file layout at [`FILE_VERSION`].
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct File {
    pub(crate) version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) max_instances: Option<u16>,
    pub(crate) entities: Vec<Entity>,
}

/// Encodes a captured composition as a loose `.mircomposition` exchange file:
/// `{"version": 3, "entities": [...]}` with entities in the current schema.
pub fn to_file(nodes: &[Entity]) -> Result<Vec<u8>, String> {
    serde_json::to_vec_pretty(&File {
        version: FILE_VERSION,
        id: None,
        name: None,
        max_instances: None,
        entities: nodes
            .iter()
            .cloned()
            .map(|mut node| {
                node.prefab = None;
                node
            })
            .collect(),
    })
    .map_err(|e| e.to_string())
}

/// Reads any `.mircomposition` file through [`crate::migrate::COMPOSITION`]. A bare entity
/// array is a version 1 file.
pub(crate) fn read_file(bytes: &[u8]) -> Result<File, String> {
    let mut reader = serde_json::Deserializer::from_slice(bytes);
    let mut document = crate::migrate::read_document(&mut reader).map_err(|e| e.to_string())?;
    if let serde_json::Value::Array(entities) = document {
        document = serde_json::json!({ "version": 1, "entities": entities });
    }
    crate::migrate::upgrade(&mut document, &crate::migrate::COMPOSITION)
        .map_err(|e| e.to_string())?;
    serde_json::from_value(document).map_err(|e| e.to_string())
}

/// Decodes a `.mircomposition` file. Files saved before version 2 are a bare entity array
/// in the schema version 1 layout and are upgraded like a project; newer versions are
/// refused. A project prefab file reads as its entities.
pub fn from_file(bytes: &[u8]) -> Result<Vec<Entity>, String> {
    Ok(read_file(bytes)?.entities)
}

pub(crate) fn subtree(scene: &Scene, root: Uuid) -> Result<Vec<&Entity>, String> {
    let mut children: BTreeMap<Uuid, Vec<&Entity>> = BTreeMap::new();
    for e in &scene.entities {
        if let Some(id) = e.parent {
            children.entry(id).or_default().push(e);
        }
    }
    let node = scene
        .entities
        .iter()
        .find(|e| e.id == root)
        .ok_or("선택한 엔티티를 찾을 수 없습니다.")?;
    let mut stack = vec![node];
    let mut nodes = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    while let Some(e) = stack.pop() {
        if !seen.insert(e.id) {
            return Err("합성에 중복 엔티티나 순환 참조가 있습니다.".into());
        }
        nodes.push(e);
        if let Some(kids) = children.get(&e.id) {
            stack.extend(kids.iter().rev());
        }
    }
    Ok(nodes)
}
/// Places a captured composition with fresh entity IDs and the root at `position`, remapping
/// parents and entity references (camera targets, pressure plates, door sounds, NPC targets,
/// goal rules, audio cues, and custom `entity` fields of components in `definitions`). Fails
/// unless the first node is the only root, IDs are unique, and every standard reference stays
/// inside the composition. A custom `entity` field that points outside the composition is
/// cleared, as a lookup of a missing target would find nothing.
pub fn instantiate(
    mut nodes: Vec<Entity>,
    position: [f32; 3],
    definitions: &BTreeMap<String, ComponentDefinition>,
) -> Result<Vec<Entity>, String> {
    if nodes.is_empty()
        || nodes[0].parent.is_some()
        || nodes.iter().skip(1).any(|n| n.parent.is_none())
    {
        return Err("합성에는 루트가 하나 있어야 합니다.".into());
    }
    let ids: BTreeMap<_, _> = nodes.iter().map(|e| (e.id, Uuid::new_v4())).collect();
    if ids.len() != nodes.len() {
        return Err("합성에 중복 엔티티가 있습니다.".into());
    }
    nodes[0].transform.position = position;
    remap_nodes(&mut nodes, &|id| ids.get(&id).copied(), definitions)?;
    for n in &mut nodes {
        n.prefab = None;
    }
    Ok(nodes)
}

/// Gives `nodes` the IDs `id_of` returns and remaps parents, camera targets, standard
/// component links and custom `entity` fields to match. A standard reference to an ID
/// `id_of` does not know fails; a custom `entity` field pointing outside is cleared.
pub fn remap_nodes(
    nodes: &mut [Entity],
    id_of: &dyn Fn(Uuid) -> Option<Uuid>,
    definitions: &BTreeMap<String, ComponentDefinition>,
) -> Result<(), String> {
    let remap = |id: Uuid| {
        id_of(id).ok_or_else(|| {
            "그룹 밖의 엔티티를 참조합니다. 참조 대상을 그룹에 포함하세요.".to_string()
        })
    };
    for n in nodes {
        n.id = remap(n.id)?;
        n.parent = n.parent.map(remap).transpose()?;
        if let Some(camera) = &mut n.camera {
            camera.target = camera.target.map(remap).transpose()?;
        }
        crate::native::remap(n, &mut |id| remap(id))?;
        crate::remap_component_entities(n, definitions, &mut |id| id_of(id));
        // Keeps a legacy platformer goal as a goal rule, as editing it would.
        n.set_goal_rule(n.goal_rule());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composition_files_keep_entities_and_upgrade_version_1_arrays() {
        let mut project = crate::Project::new("Plates".into(), "empty").unwrap();
        let mut root = Entity::empty("Room", [0.; 3]);
        root.group = true;
        let mut plate = Entity::sprite("Plate", [1., 0., 0.], [1.; 3], [1.; 4]);
        plate.parent = Some(root.id);
        plate.glow = true;
        plate.pressure_plate = Some(crate::PressurePlate {
            latch: true,
            ..Default::default()
        });
        let id = root.id;
        project.scene.entities = vec![root, plate];
        let nodes = capture(&project.scene, id, &project.components).unwrap();
        let file = to_file(&nodes).unwrap();
        assert_eq!(from_file(&file).unwrap(), nodes);
        let text = String::from_utf8(file).unwrap();
        assert!(text.contains("\"mir.pressure_plate\"") && text.contains("\"version\": 3"));
        // A version 1 file is the entity array with top-level standard components.
        let legacy =
            serde_json::to_vec(&nodes.iter().map(Entity::flat_document).collect::<Vec<_>>())
                .unwrap();
        assert!(String::from_utf8_lossy(&legacy).contains("\"pressure_plate\""));
        assert_eq!(from_file(&legacy).unwrap(), nodes);
        let newer = br#"{"version": 4, "entities": []}"#;
        assert!(from_file(newer).unwrap_err().contains("newer MIR"));
    }
    #[test]
    fn dropping_onto_a_reflected_group_preserves_planar_rotation_and_each_world_matrix() {
        let mut project = crate::Project::new("Reflected dock".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let mut target = Entity::empty("Dock", [4., -2., 0.]);
        target.group = true;
        target.transform.scale = [-1., 1., -1.];
        let mut source = Entity::empty("Boat", [-6., 2., 3.]);
        source.transform.rotation = glam::Quat::from_rotation_z(0.5).to_array();
        let mut child = Entity::empty("Sail", [1., 0., 0.]);
        child.parent = Some(source.id);
        let (target, source) = {
            let ids = (target.id, source.id);
            project.scene.entities = vec![target, source, child];
            ids
        };
        project.validate().unwrap();
        let before = project.scene.world_matrices();
        project
            .scene
            .compose(target, target, &std::collections::BTreeSet::from([source]))
            .unwrap();
        project.validate().unwrap();
        for (id, world) in before {
            assert!(project.scene.world_matrices()[&id].abs_diff_eq(world, 0.0001));
        }
        assert_eq!(project.scene.entities.len(), 3);
    }

    #[test]
    fn attaching_to_a_sheared_group_uses_only_transforms_below_the_common_ancestor() {
        let mut project = crate::Project::new("Dock branches".into(), "empty").unwrap();
        let mut ancestor = None;
        for i in 0..46 {
            let mut e = Entity::empty(&format!("Deck {i}"), [0.5, 1., 0.]);
            e.group = true;
            e.parent = ancestor;
            ancestor = Some(e.id);
            project.scene.entities.push(e);
        }
        let mut pivot = Entity::empty("Pivot", [3., -2., 0.]);
        pivot.group = true;
        pivot.parent = ancestor;
        pivot.transform.scale = [-2., 1., 1.];
        let mut target = Entity::empty("Target", [1., -1., 0.]);
        target.group = true;
        target.parent = Some(pivot.id);
        target.transform.rotation = glam::Quat::from_rotation_z(0.7).to_array();
        let mut source = Entity::empty("Lamp", [1., 2., 0.]);
        source.transform.rotation = glam::Quat::from_rotation_z(0.3).to_array();
        source.parent = ancestor;
        let (dest, dragged) = (target.id, source.id);
        project.scene.entities.extend([pivot, target, source]);
        project.validate().unwrap();
        let before = project.scene.world_matrices();
        project
            .scene
            .compose(dest, dest, &std::collections::BTreeSet::from([dragged]))
            .unwrap();
        project.validate().unwrap();
        let after = project.scene.world_matrices();
        for (id, world) in before {
            assert!(after[&id].abs_diff_eq(world, 0.0001));
        }
    }
    #[test]
    fn composed_group_name_fits_the_scene_limit_for_multibyte_labels() {
        let mut project = crate::Project::new("Dock".into(), "empty").unwrap();
        let target = Entity::empty(&"항".repeat(85), [0.; 3]);
        let source = Entity::empty("Lamp", [1.; 3]);
        let (dest, dragged) = (target.id, source.id);
        project.scene.entities = vec![target, source];
        project.validate().unwrap();
        let group = Uuid::new_v4();
        project
            .scene
            .compose(group, dest, &std::collections::BTreeSet::from([dragged]))
            .unwrap();
        project.validate().unwrap();
        assert!(
            project
                .scene
                .entities
                .iter()
                .find(|e| e.id == group)
                .unwrap()
                .name
                .ends_with(" 합성")
        );
    }
    #[test]
    fn legacy_composition_remaps_finish_references_without_coupling_movement() {
        let p = crate::Project::new("Composition".into(), "platformer-2d").unwrap();
        let mut nodes = p.scene.entities[..3].to_vec();
        let actor = nodes[0].id;
        let rule = nodes[0].goal_rule().unwrap();
        nodes[0].goal_rule = None;
        let motion = nodes[0]
            .player_controller
            .as_mut()
            .unwrap()
            .platformer
            .as_mut()
            .unwrap();
        motion.legacy_goal = Some(rule.target);
        motion.legacy_victory_label = rule.victory_label;
        nodes[1].parent = Some(actor);
        nodes[2].parent = Some(actor);
        let copy = instantiate(nodes, [0.; 3], &Default::default()).unwrap();
        let finish = copy[0].goal_rule.unwrap();
        assert_eq!(finish.target, copy[1].id);
        assert_eq!(finish.victory_label, Some(copy[2].id));
        assert!(
            copy[0]
                .player_controller
                .as_ref()
                .unwrap()
                .platformer
                .as_ref()
                .unwrap()
                .legacy_goal
                .is_none()
        );
    }
    #[test]
    fn copies_remap_internal_camera_and_parent_for_each_instance() {
        let mut scene = crate::Project::new("Compositions".into(), "empty")
            .unwrap()
            .scene;
        let root = Entity::empty("Boat", [20., 0., 0.]);
        let mut target = Entity::sprite("Sail", [1., 2., 0.], [1.; 3], [1.; 4]);
        let texture = Uuid::new_v4();
        target.visual.as_mut().unwrap().texture = Some(texture);
        let mut camera = Entity::empty("Camera", [0.; 3]);
        target.parent = Some(root.id);
        camera.parent = Some(root.id);
        camera.audio_volume = Some(crate::acoustics::AudioVolume {
            enter: Some(target.id),
            exit: Some(target.id),
            step: Some(target.id),
            wet_step: Some(target.id),
            ..Default::default()
        });
        camera.camera = Some(crate::camera::Camera2D {
            target: Some(target.id),
            ..Default::default()
        });
        scene.entities = vec![root.clone(), target, camera];
        let original = capture(&scene, root.id, &Default::default()).unwrap();
        let a = instantiate(original.clone(), [4., 5., 0.], &Default::default()).unwrap();
        let b = instantiate(original, [6., 7., 0.], &Default::default()).unwrap();
        assert_ne!(a[0].id, b[0].id);
        assert_eq!(a[0].transform.position, [4., 5., 0.]);
        assert_eq!(a[1].parent, Some(a[0].id));
        assert_eq!(a[2].camera.unwrap().target, Some(a[1].id));
        let sounds = a[2].audio_volume.unwrap();
        assert_eq!(
            [sounds.enter, sounds.exit, sounds.step, sounds.wet_step],
            [Some(a[1].id); 4]
        );
        assert_eq!(a[1].visual.as_ref().unwrap().texture, Some(texture));
        assert!(capture(&scene, scene.entities[2].id, &Default::default()).is_err());
    }

    #[test]
    fn custom_entity_fields_follow_the_copy_or_clear_when_they_point_outside() {
        let definitions = BTreeMap::from([(
            "Link".to_string(),
            serde_json::from_value::<ComponentDefinition>(serde_json::json!({"fields": {
                "to": {"type": "entity"},
                "all": {"type": "list", "item": {"type": "entity"}, "max": 4},
            }}))
            .unwrap(),
        )]);
        let mut scene = crate::Project::new("Links".into(), "empty").unwrap().scene;
        let outside = Entity::empty("Outside", [0.; 3]);
        let mut root = Entity::empty("Root", [0.; 3]);
        let mut child = Entity::empty("Child", [1., 0., 0.]);
        child.parent = Some(root.id);
        let link = |to: Uuid, all: &[Uuid]| {
            BTreeMap::from([
                ("to".to_string(), serde_json::json!(to.to_string())),
                (
                    "all".to_string(),
                    serde_json::json!(all.iter().map(Uuid::to_string).collect::<Vec<_>>()),
                ),
            ])
        };
        root.components
            .insert("Link".into(), link(outside.id, &[child.id, outside.id]));
        child.components.insert("Link".into(), link(root.id, &[]));
        let (root_id, child_id) = (root.id, child.id);
        scene.entities = vec![outside, root, child];
        let nodes = capture(&scene, root_id, &definitions).unwrap();
        let copy = instantiate(nodes, [0.; 3], &definitions).unwrap();
        assert!(copy.iter().all(|e| e.id != root_id && e.id != child_id));
        let root = &copy[0].components["Link"];
        assert_eq!(root["to"], serde_json::Value::Null);
        assert_eq!(
            root["all"],
            serde_json::json!([copy[1].id.to_string(), null])
        );
        assert_eq!(
            copy[1].components["Link"]["to"],
            serde_json::json!(copy[0].id.to_string())
        );
    }
}
