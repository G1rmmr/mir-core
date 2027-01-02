#![forbid(unsafe_code)]
pub mod exposure;
mod map_edit;
pub mod merge;
mod script_names;
pub mod tile_patch;
use mir_engine::{ComponentDefinition, Entity, Project, ProjectSettings, SystemDefinition};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, VecDeque};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Edit {
    SetAnimationAsset {
        id: Uuid,
        asset: mir_engine::animation::AnimationAsset,
    },
    LinkAnimationAsset {
        scene: Uuid,
        entity: Uuid,
        asset: Option<Uuid>,
    },
    SceneGraph {
        graph: mir_engine::authoring::SceneGraph,
    },
    SelectScene {
        id: Uuid,
    },
    RenameScene {
        name: String,
    },
    SetSequences {
        scene: Uuid,
        sequences: Vec<mir_engine::direction::Sequence>,
    },
    SetLogicGraphs {
        scene: Uuid,
        graphs: Vec<mir_engine::logic_graph::Graph>,
    },
    /// Save or remove the sheet for an imported PNG. Existing sprites keep their rectangles.
    SetSpriteSheet {
        texture: Uuid,
        sheet: Option<mir_engine::texture::SpriteSheet>,
    },
    SetMaterialAsset {
        id: Uuid,
        asset: Option<mir_engine::material::MaterialAsset>,
    },
    SetSceneProduction {
        scene: Uuid,
        post_process: Vec<mir_engine::material::PostEffect>,
        audio_mix: mir_engine::audio_mix::Mix,
    },
    TileClip {
        tile: Uuid,
        clip: Option<mir_engine::authoring::FrameClip>,
    },
    /// Replace a scene's tile definitions and clips in one undoable edit.
    SetTileAnimations {
        scene: Uuid,
        animations: mir_engine::tile_animation::TileAnimations,
    },
    Monochrome {
        enabled: bool,
    },
    Graphics {
        settings: mir_engine::effects::Graphics2D,
    },
    MapLayers {
        layers: Vec<mir_engine::tilemap::LayerInfo>,
    },
    ConvertDecoration {
        members: BTreeSet<Uuid>,
        layer: mir_engine::tilemap::Layer,
        name: String,
    },
    TileSelection {
        layer: mir_engine::tilemap::Layer,
        remove: BTreeSet<mir_engine::tilemap::Cell>,
        tiles: Vec<mir_engine::tilemap::Tile>,
    },
    RemoveMapLayer {
        layer: mir_engine::tilemap::Layer,
        replacement: Option<mir_engine::tilemap::Layer>,
    },
    PaintTiles {
        layer: mir_engine::tilemap::Layer,
        cells: BTreeSet<mir_engine::tilemap::Cell>,
        erase: bool,
        texture: Option<Uuid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        region: Option<mir_engine::texture::TextureRegion>,
    },
    #[serde(alias = "instantiate_prefab")]
    InstantiateComposition {
        entities: Vec<Entity>,
    },
    SetSceneFolders {
        folders: std::collections::BTreeMap<String, BTreeSet<Uuid>>,
    },
    Compose {
        id: Uuid,
        target: Uuid,
        sources: BTreeSet<Uuid>,
    },
    Detach {
        members: BTreeSet<Uuid>,
    },
    Group {
        id: Uuid,
        members: BTreeSet<Uuid>,
    },
    Create {
        entity: Entity,
    },
    Update {
        entity: Entity,
    },
    Delete {
        id: Uuid,
    },
    DeleteSelection {
        ids: BTreeSet<Uuid>,
    },
    WriteScript {
        path: String,
        source: String,
    },
    RenameProject {
        name: String,
    },
    /// Replaces every project setting except `physics.version`, which only
    /// [`Edit::SetPhysicsVersion`] changes.
    UpdateSettings {
        settings: ProjectSettings,
    },
    /// Switches the project's physics model. Moving to v2 turns off every scene's
    /// `rapier_props` and `rapier_player_push` in the same transaction; moving back to v1
    /// is refused while the project holds content only v2 accepts. Bodies then move
    /// differently, so recorded replays and checkpoints of the other version no longer
    /// match.
    SetPhysicsVersion {
        version: mir_engine::PhysicsVersion,
    },
    DefineComponent {
        name: String,
        definition: ComponentDefinition,
    },
    DeleteComponent {
        name: String,
    },
    /// Declares or replaces the user event `name`.
    DefineEvent {
        name: String,
        definition: mir_engine::EventDefinition,
    },
    /// Changes a user event's canonical name and updates authored and resolvable script references.
    RenameEvent {
        name: String,
        new_name: String,
    },
    /// Removes the user event `name`; refused while a rule, graph or timer references it.
    DeleteEvent {
        name: String,
    },
    /// Declares a project timer, or replaces the one with the same ID.
    DefineTimer {
        timer: mir_engine::time::TimerDefinition,
    },
    /// Removes the timer `id`; refused when an authored rule or a script still references it.
    DeleteTimer {
        id: Uuid,
    },
    UpsertSystem {
        system: SystemDefinition,
    },
    DeleteSystem {
        name: String,
    },
    ReorderSystems {
        names: Vec<String>,
    },
    SetSoundClip {
        path: String,
        clip: mir_engine::SoundClip,
    },
    RegisterTexture {
        id: Uuid,
        texture: mir_engine::texture::TextureAsset,
    },
    /// Captures the subtree of `root` in the current scene as prefab `id` and links the
    /// captured entities to it in place, keeping their IDs. Captured entities already linked
    /// to another prefab become nested instances inside the new prefab.
    CreatePrefab {
        id: Uuid,
        name: String,
        root: Uuid,
        max_instances: u16,
    },
    /// Places an instance of `prefab` in the current scene with root ID `root_id`; the other
    /// nodes get IDs derived from `root_id`, so the same request places the same entities.
    PlacePrefab {
        prefab: Uuid,
        root_id: Uuid,
        transform: mir_engine::Transform,
        parent: Option<Uuid>,
    },
    /// Replaces a prefab's name, `max_instances` and nodes, or adds a new prefab, and brings
    /// every instance up to date in the same step.
    SetPrefab { prefab: mir_engine::Prefab },
    /// Copies the instance values at `pointers` (every override when empty) of linked entity
    /// `entity` into its source node, clears those overrides and updates every instance.
    ApplyPrefabOverrides { entity: Uuid, pointers: Vec<String> },
    /// Restores the source values at `pointers` (every override when empty) on linked
    /// entity `entity` and drops those overrides; a stale pointer is only dropped.
    RevertPrefabOverrides { entity: Uuid, pointers: Vec<String> },
    /// Removes the prefab links from every entity of the instance that holds `entity`.
    UnlinkPrefabInstance { entity: Uuid },
    /// Deletes prefab `id`, unlinking its scene instances. Refused while a rule, logic graph
    /// or another prefab references it.
    DeletePrefab { id: Uuid },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Transaction {
    pub request_id: Uuid,
    pub project_id: Uuid,
    pub base_revision: u64,
    pub label: String,
    pub operations: Vec<Edit>,
}
#[derive(Debug, Clone, Serialize)]
pub struct Snapshot {
    pub project: Project,
    pub revision: u64,
    pub saved_revision: u64,
    pub can_undo: bool,
    pub can_redo: bool,
}
#[derive(Clone)]
struct History {
    id: Uuid,
    project: Project,
    label: String,
}

#[derive(Clone)]
pub struct Editor {
    pub project: Project,
    pub revision: u64,
    pub saved_revision: u64,
    undo: VecDeque<History>,
    redo: VecDeque<History>,
    applied: VecDeque<(Uuid, [u8; 32])>,
}
fn script_alias(path: &str, existing: &str) -> bool {
    let path = path.to_uppercase();
    let existing = existing.to_uppercase();
    let is_parent = |parent: &str, child: &str| {
        child
            .strip_prefix(parent)
            .is_some_and(|suffix| suffix.starts_with('/'))
    };
    path == existing || is_parent(&existing, &path) || is_parent(&path, &existing)
}

fn delete_entities(project: &mut Project, mut removed: BTreeSet<Uuid>) -> Result<(), String> {
    // A linked node goes only with its whole instance; deleting the root deletes it all.
    let scene = &project.scene;
    for id in removed.clone() {
        let Some(entity) = scene.entities.iter().find(|e| e.id == id) else {
            continue;
        };
        if entity.prefab.is_none() {
            continue;
        }
        match mir_engine::prefab::instance_root(&scene.entities, &project.prefabs, id) {
            Some(root) if root == id => {
                removed.extend(mir_engine::prefab::instance_members(
                    &scene.entities,
                    &project.prefabs,
                    root,
                ));
            }
            Some(root) if removed.contains(&root) => {}
            _ => {
                return Err(format!(
                    "{} is part of a prefab instance; unlink the instance first",
                    entity.name
                ));
            }
        }
    }
    // A linked owner may override its target with a body outside the instance.
    // Deleting that body detaches the whole joint, so a target-only override
    // would leave a joint without its required target on the next prefab sync.
    let linked_joints: BTreeSet<_> = scene
        .entities
        .iter()
        .filter(|e| e.prefab.is_some() && e.joint.is_some())
        .map(|e| e.id)
        .collect();
    let removed = project
        .scene
        .delete_with_references(removed, &project.components)?;
    if !linked_joints.is_empty() {
        let entities = &mut project.scene.entities;
        for index in 0..entities.len() {
            if entities[index].joint.is_none() && linked_joints.contains(&entities[index].id) {
                mir_engine::prefab::record_overrides(
                    entities,
                    &project.prefabs,
                    &project.components,
                    index,
                );
            }
        }
    }
    let scene_id = project.scene.id;
    project.flow.links.retain(|l| l.from!=scene_id || !matches!(l.trigger,mir_engine::authoring::Trigger::Button(id) if removed.contains(&id)));
    Ok(())
}

/// Labels ("scene / rule") of the scene rules and logic graphs whose cues or nodes satisfy
/// `uses_command` or `uses_tween`, across every scene.
fn time_users(
    project: &Project,
    uses_command: impl Fn(&mir_engine::gameplay::Command) -> bool,
    uses_tween: impl Fn(&mir_engine::time::TweenSpec) -> bool,
) -> Vec<String> {
    use mir_engine::{direction::Action, logic_graph::Operation};
    let mut users = Vec::new();
    for scene in std::iter::once(&project.scene).chain(&project.flow.scenes) {
        for rule in &scene.sequences {
            if rule.cues.iter().any(|cue| match &cue.action {
                Action::Gameplay { command } => uses_command(command),
                Action::Tween { tween } => uses_tween(tween),
                _ => false,
            }) {
                users.push(format!("{} / {}", scene.name, rule.name));
            }
        }
        for graph in &scene.logic_graphs {
            if graph.nodes.iter().any(|node| match &node.operation {
                Operation::Command { command } => uses_command(command),
                Operation::Tween { tween } => uses_tween(tween),
                _ => false,
            }) {
                users.push(format!("{} / {}", scene.name, graph.name));
            }
        }
    }
    users
}

/// Rules and graphs that start or cancel the timer `id`.
fn timer_users(project: &Project, id: Uuid) -> Vec<String> {
    time_users(project, |command| command.timer() == Some(id), |_| false)
}

fn validate_removed_script_timers(before: &Project, after: &Project) -> Result<(), String> {
    for old in &before.timers {
        if after.timers.iter().any(|timer| timer.name == old.name) {
            continue;
        }
        let users = script_names::timer_users(after, &old.name);
        if !users.is_empty() {
            return Err(format!(
                "Change the scripts that use timer {:?} before removing its name: {}",
                old.name, users.join(", ")
            ));
        }
    }
    Ok(())
}

fn rename_event(project: &mut Project, from: &str, to: &str) -> Result<(), String> {
    use mir_engine::{direction::{Action, Trigger}, logic_graph::Operation};

    mir_engine::validate_identifier(to)?;
    if !project.events.contains_key(from) {
        return Err(format!("User event {from:?} not found"));
    }
    if from == to {
        return Ok(());
    }
    if project.events.iter().any(|(name, event)| name != from && (name == to || event.aliases.contains(to))) {
        return Err(format!("User event name {to:?} is already in use"));
    }
    let mut definition = project.events.remove(from).expect("checked event exists");
    definition.aliases.remove(to);
    definition.aliases.insert(from.into());
    project.events.insert(to.into(), definition);

    let rename = |name: &mut String| {
        if name == from {
            to.clone_into(name);
        }
    };
    let rename_trigger = |trigger: &mut Trigger| {
        if let Trigger::UserEvent { event, .. } = trigger {
            rename(event);
        }
    };
    for scene in std::iter::once(&mut project.scene).chain(&mut project.flow.scenes) {
        for sequence in &mut scene.sequences {
            rename_trigger(&mut sequence.trigger);
            for cue in &mut sequence.cues {
                if let Action::EmitUserEvent(emission) = &mut cue.action {
                    rename(&mut emission.event);
                }
            }
        }
        for graph in &mut scene.logic_graphs {
            rename_trigger(&mut graph.trigger);
            for node in &mut graph.nodes {
                if let Operation::EmitUserEvent(emission) = &mut node.operation {
                    rename(&mut emission.event);
                }
            }
        }
    }
    let inline = std::iter::once(&mut project.scene)
        .chain(&mut project.flow.scenes)
        .flat_map(|scene| &mut scene.entities)
        .chain(project.prefabs.values_mut().flat_map(|prefab| &mut prefab.entities))
        .filter_map(|entity| entity.animation_set.as_mut());
    for set in inline.chain(project.animation_assets.values_mut().map(|asset| &mut asset.set)) {
        for state in &mut set.states {
            for key in &mut state.clip.exposures_v1 {
                if let Some(name) = &mut key.event {
                    rename(name);
                }
            }
        }
    }
    for timer in &mut project.timers {
        rename(&mut timer.event);
    }
    for source in project.scripts.values_mut() {
        script_names::rename_events(source, from, to);
    }
    Ok(())
}

/// Refuses removing component `component` (or only its `field`) while a tween cue or node
/// animates it.
fn refuse_tweened(project: &Project, component: &str, field: Option<&str>) -> Result<(), String> {
    use mir_engine::time::TweenTarget;
    let users = time_users(
        project,
        |_| false,
        |tween| {
            matches!(&tween.target, TweenTarget::Field { component: c, field: f, .. }
                if c.as_str() == component && field.is_none_or(|field| f.as_str() == field))
        },
    );
    if users.is_empty() {
        return Ok(());
    }
    let what = match field {
        Some(field) => format!("field {component}.{field}"),
        None => format!("component {component}"),
    };
    Err(format!(
        "Change the tweens that animate {what} before removing it: {}",
        users.join(", ")
    ))
}

/// Refuses reparenting `members` when one is a non-root node of a prefab instance.
fn refuse_linked_reparent(project: &Project, members: &BTreeSet<Uuid>) -> Result<(), String> {
    for entity in &project.scene.entities {
        if !members.contains(&entity.id) || entity.prefab.is_none() {
            continue;
        }
        if mir_engine::prefab::instance_root(&project.scene.entities, &project.prefabs, entity.id)
            != Some(entity.id)
        {
            return Err(format!(
                "{} is part of a prefab instance; unlink the instance first",
                entity.name
            ));
        }
    }
    Ok(())
}

/// Refuses pointers an instance does not override: applying or reverting them would
/// change nothing. Empty `pointers` means every override.
fn unknown_overrides(recorded: &[String], pointers: &[String]) -> Result<(), String> {
    let unknown: Vec<&str> = pointers
        .iter()
        .filter(|pointer| !recorded.contains(pointer))
        .map(String::as_str)
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    Err(format!(
        "Not overridden on this entity: {}. Its overrides: [{}]. Nothing was changed.",
        unknown.join(", "),
        recorded.join(", ")
    ))
}

/// Scenes and prefabs, as entity lists: where a linked entity can be.
fn find_linked(project: &Project, entity: Uuid) -> Option<(Option<Uuid>, usize)> {
    std::iter::once(&project.scene)
        .chain(&project.flow.scenes)
        .find_map(|scene| {
            scene
                .entities
                .iter()
                .position(|e| e.id == entity && e.prefab.is_some())
                .map(|index| (Some(scene.id), index))
        })
}

fn entity_list(project: &mut Project, scene: Option<Uuid>) -> &mut Vec<Entity> {
    let scene = scene.expect("scene lists only");
    &mut std::iter::once(&mut project.scene)
        .chain(&mut project.flow.scenes)
        .find(|s| s.id == scene)
        .expect("scene still exists")
        .entities
}

/// Who references prefab `id`: rules, logic graphs and other prefabs.
fn prefab_users(project: &Project, id: Uuid) -> Vec<String> {
    let mut users = Vec::new();
    for scene in std::iter::once(&project.scene).chain(&project.flow.scenes) {
        for rule in &scene.sequences {
            if rule.cues.iter().any(|cue| {
                matches!(cue.action, mir_engine::direction::Action::Gameplay { command } if command.prefab() == Some(id))
            }) {
                users.push(format!("{} / {}", scene.name, rule.name));
            }
        }
        for graph in &scene.logic_graphs {
            if graph.commands().any(|command| command.prefab() == Some(id)) {
                users.push(format!("{} / {}", scene.name, graph.name));
            }
        }
    }
    for prefab in project.prefabs.values() {
        if prefab.id != id
            && prefab
                .entities
                .iter()
                .any(|e| e.prefab.as_ref().is_some_and(|l| l.prefab == id))
        {
            users.push(format!("prefab {}", prefab.name));
        }
    }
    users
}

fn apply_prefab_edit(draft: &mut Project, operation: &Edit) -> Result<(), String> {
    use mir_engine::prefab;
    match operation {
        Edit::CreatePrefab {
            id,
            name,
            root,
            max_instances,
        } => {
            if draft.prefabs.contains_key(id) || id.is_nil() {
                return Err("Prefab ID already exists".into());
            }
            let root_entity = draft
                .scene
                .entities
                .iter()
                .find(|e| e.id == *root)
                .ok_or("Entity not found")?;
            if root_entity.prefab.is_some()
                && prefab::instance_root(&draft.scene.entities, &draft.prefabs, *root)
                    != Some(*root)
            {
                return Err("Unlink the prefab instance before making a prefab of one of its parts".into());
            }
            let nodes = prefab::capture(&draft.scene, *root, &draft.components)?;
            // A captured instance keeps its link as a nested instance of the new prefab.
            let entities: Vec<Entity> = nodes.clone();
            let ids: BTreeSet<Uuid> = nodes.iter().map(|n| n.id).collect();
            draft.prefabs.insert(
                *id,
                mir_engine::Prefab {
                    id: *id,
                    name: name.clone(),
                    max_instances: *max_instances,
                    entities,
                },
            );
            for entity in &mut draft.scene.entities {
                if ids.contains(&entity.id) {
                    entity.prefab = Some(mir_engine::PrefabLink {
                        prefab: *id,
                        node: entity.id,
                        overrides: Vec::new(),
                    });
                }
            }
            if let Some(index) = draft.scene.entities.iter().position(|e| e.id == *root) {
                prefab::record_overrides(
                    &mut draft.scene.entities,
                    &draft.prefabs,
                    &draft.components,
                    index,
                );
            }
        }
        Edit::PlacePrefab {
            prefab: id,
            root_id,
            transform,
            parent,
        } => {
            let source = draft.prefabs.get(id).ok_or("Prefab not found")?;
            if draft.scene.entities.iter().any(|e| e.id == *root_id) {
                return Err("Entity already exists".into());
            }
            if parent.is_some_and(|p| !draft.scene.entities.iter().any(|e| e.id == p)) {
                return Err("Parent entity not found".into());
            }
            let nodes =
                prefab::materialize(source, *root_id, transform.clone(), *parent, &draft.components)?;
            if nodes
                .iter()
                .any(|n| draft.scene.entities.iter().any(|e| e.id == n.id))
            {
                return Err("This prefab was already placed with that root ID".into());
            }
            draft.scene.entities.extend(nodes);
        }
        Edit::SetPrefab { prefab: next } => {
            let mut next = next.clone();
            for index in 0..next.entities.len() {
                prefab::record_overrides(&mut next.entities, &draft.prefabs, &draft.components, index);
            }
            let id = next.id;
            draft.prefabs.insert(id, next);
            prefab::resync(draft, id)?;
        }
        Edit::ApplyPrefabOverrides { entity, pointers } => {
            let (scene, index) = find_linked(draft, *entity).ok_or("Linked entity not found")?;
            let list = entity_list(draft, scene).clone();
            let instance = &list[index];
            let link = instance.prefab.clone().unwrap();
            unknown_overrides(&link.overrides, pointers)?;
            let chosen: Vec<String> = if pointers.is_empty() {
                link.overrides.clone()
            } else {
                pointers.clone()
            };
            let source = draft
                .prefabs
                .get(&link.prefab)
                .ok_or("Prefab not found")?;
            let node_index = source
                .entities
                .iter()
                .position(|e| e.id == link.node)
                .ok_or("Source node not found")?;
            let root = node_index == 0;
            let source_node = &source.entities[node_index];
            let mut flat = source_node.flat_document();
            // Values hold instance IDs; map them back to source node IDs.
            let members = prefab::instance_members(
                &list,
                &draft.prefabs,
                prefab::instance_root(&list, &draft.prefabs, *entity).ok_or("No instance root")?,
            );
            let back: std::collections::BTreeMap<Uuid, Uuid> = list
                .iter()
                .filter(|e| members.contains(&e.id))
                .filter_map(|e| e.prefab.as_ref().map(|l| (e.id, l.node)))
                .collect();
            let mut mapped = [instance.clone()];
            mir_engine::composition::remap_nodes(
                &mut mapped,
                &|id| Some(back.get(&id).copied().unwrap_or(id)),
                &draft.components,
            )?;
            let chosen: Vec<String> = chosen
                .into_iter()
                .filter(|p| !(root && p.starts_with("/transform")))
                .collect();
            prefab::apply_values(&mut flat, &mapped[0].flat_document(), &chosen);
            let mut updated = Entity::from_flat_document(flat)?;
            updated.id = source_node.id;
            updated.parent = source_node.parent;
            updated.prefab = source_node.prefab.clone();
            let mut next = source.clone();
            next.entities[node_index] = updated;
            // A nested node records its difference from the inner prefab.
            prefab::record_overrides(&mut next.entities, &draft.prefabs, &draft.components, node_index);
            draft.prefabs.insert(next.id, next);
            let list = entity_list(draft, scene);
            if let Some(link) = &mut list[index].prefab {
                link.overrides.retain(|p| !chosen.contains(p));
            }
            prefab::resync(draft, link.prefab)?;
        }
        Edit::RevertPrefabOverrides { entity, pointers } => {
            let (scene, index) = find_linked(draft, *entity).ok_or("Linked entity not found")?;
            let list = entity_list(draft, scene);
            let link = list[index].prefab.as_mut().unwrap();
            unknown_overrides(&link.overrides, pointers)?;
            if pointers.is_empty() {
                link.overrides.clear();
            } else {
                link.overrides.retain(|p| !pointers.contains(p));
            }
            let id = link.prefab;
            prefab::resync(draft, id)?;
        }
        Edit::UnlinkPrefabInstance { entity } => {
            let (scene, _) = find_linked(draft, *entity).ok_or("Linked entity not found")?;
            let prefabs = draft.prefabs.clone();
            let list = entity_list(draft, scene);
            let root = prefab::instance_root(list, &prefabs, *entity)
                .ok_or("The entity is not inside a prefab instance")?;
            let members: BTreeSet<Uuid> =
                prefab::instance_members(list, &prefabs, root).into_iter().collect();
            for e in list.iter_mut() {
                if members.contains(&e.id) {
                    e.prefab = None;
                }
            }
        }
        Edit::DeletePrefab { id } => {
            if !draft.prefabs.contains_key(id) {
                return Err("Prefab not found".into());
            }
            let users = prefab_users(draft, *id);
            if !users.is_empty() {
                return Err(format!(
                    "Remove the references to this prefab before deleting it: {}",
                    users.join(", ")
                ));
            }
            draft.prefabs.remove(id);
            for scene in std::iter::once(&mut draft.scene).chain(&mut draft.flow.scenes) {
                for e in &mut scene.entities {
                    if e.prefab.as_ref().is_some_and(|l| l.prefab == *id) {
                        e.prefab = None;
                    }
                }
            }
        }
        _ => unreachable!("only prefab edits"),
    }
    Ok(())
}

/// Applies [`Edit::SetPhysicsVersion`] to `draft`.
fn set_physics_version(
    draft: &mut Project,
    version: mir_engine::PhysicsVersion,
) -> Result<(), String> {
    use mir_engine::PhysicsVersion;
    let previous = draft.settings.physics.version;
    if previous == version {
        return Ok(());
    }
    draft.settings.physics.version = version;
    match version {
        PhysicsVersion::V2 => {
            for scene in std::iter::once(&mut draft.scene).chain(&mut draft.flow.scenes) {
                scene.rapier_props = false;
                scene.rapier_player_push = false;
            }
        }
        PhysicsVersion::V1 => {
            // Content that only v2 accepts fails v1 validation; name the version switch.
            draft.validate().map_err(|error| {
                format!("The project holds content that requires physics v2, so it cannot return to v1: {error}")
            })?;
        }
    }
    Ok(())
}

impl Editor {
    pub fn new(mut project: Project) -> Result<Self, String> {
        // Projects built in Rust (templates, tools) may spell numbers as integers; keep one
        // spelling in memory so the editor's game ID and state hash match the saved file's.
        project.canonicalize_numbers();
        project.validate()?;
        Ok(Self {
            project,
            revision: 0,
            saved_revision: 0,
            undo: VecDeque::new(),
            redo: VecDeque::new(),
            applied: VecDeque::new(),
        })
    }
    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            project: self.project.clone(),
            revision: self.revision,
            saved_revision: self.saved_revision,
            can_undo: !self.undo.is_empty(),
            can_redo: !self.redo.is_empty(),
        }
    }
    pub fn apply(&mut self, tx: &Transaction) -> Result<(), String> {
        if tx.project_id != self.project.id {
            return Err("Transaction belongs to another project".into());
        }
        let fingerprint: [u8; 32] =
            Sha256::digest(serde_json::to_vec(tx).map_err(|e| e.to_string())?).into();
        if let Some((_, old)) = self.applied.iter().find(|(id, _)| *id == tx.request_id) {
            return if old == &fingerprint {
                Ok(())
            } else {
                Err("Request ID was reused for another transaction".into())
            };
        }
        if tx.base_revision != self.revision {
            return Err("Revision conflict: refresh before applying this change".into());
        }
        if tx.operations.is_empty() || tx.operations.len() > 256 || tx.label.len() > 256 {
            return Err("Invalid transaction size".into());
        }
        let next_revision = self
            .revision
            .checked_add(1)
            .ok_or("Revision limit exceeded")?;
        let mut draft = self.project.clone();
        let mut unchanged_update = false;
        for operation in &tx.operations {
            match operation {
                Edit::SetAnimationAsset { id, asset } => {
                    draft.animation_assets.insert(*id, asset.clone());
                }
                Edit::LinkAnimationAsset {
                    scene,
                    entity,
                    asset,
                } => {
                    let target = std::iter::once(&mut draft.scene)
                        .chain(&mut draft.flow.scenes)
                        .find(|s| s.id == *scene)
                        .and_then(|s| s.entities.iter_mut().find(|e| e.id == *entity))
                        .ok_or("Animation target no longer exists")?;
                    target.animation_set = None;
                    target.animation_asset = *asset;
                }
                Edit::SceneGraph { graph } => draft.flow.clone_from(graph),
                Edit::RenameScene { name } => {
                    if name.trim().is_empty() || name.len() > 128 {
                        return Err("Invalid scene name".into());
                    }
                    draft.scene.name = name.trim().into();
                }
                Edit::SelectScene { id } => draft.select_scene(*id)?,
                Edit::SetSequences { scene, sequences } => {
                    let target = std::iter::once(&mut draft.scene)
                        .chain(&mut draft.flow.scenes)
                        .find(|candidate| candidate.id == *scene)
                        .ok_or("Sequence scene no longer exists")?;
                    target.sequences.clone_from(sequences);
                }
                Edit::SetLogicGraphs { scene, graphs } => {
                    let target = std::iter::once(&mut draft.scene)
                        .chain(&mut draft.flow.scenes)
                        .find(|candidate| candidate.id == *scene)
                        .ok_or("Logic graph scene no longer exists")?;
                    target.logic_graphs.clone_from(graphs);
                }
                Edit::SetSpriteSheet { texture, sheet } => {
                    if let Some(sheet) = sheet {
                        draft.sprite_sheets.insert(*texture, sheet.clone());
                    } else {
                        draft.sprite_sheets.remove(texture);
                    }
                }
                Edit::SetMaterialAsset { id, asset } => {
                    if let Some(asset) = asset {
                        draft.settings.materials.insert(*id, asset.clone());
                    } else {
                        draft.settings.materials.remove(id);
                    }
                }
                Edit::SetSceneProduction { scene, post_process, audio_mix } => {
                    let target = std::iter::once(&mut draft.scene)
                        .chain(&mut draft.flow.scenes)
                        .find(|candidate| candidate.id == *scene)
                        .ok_or("Production scene no longer exists")?;
                    target.post_process.clone_from(post_process);
                    target.audio_mix.clone_from(audio_mix);
                }
                Edit::TileClip { tile, clip } => {
                    if let Some(c) = clip {
                        draft.scene.tile_clips.insert(*tile, c.clone());
                    } else {
                        draft.scene.tile_clips.remove(tile);
                    }
                }
                Edit::SetTileAnimations { scene, animations } => {
                    let target = std::iter::once(&mut draft.scene)
                        .chain(&mut draft.flow.scenes)
                        .find(|candidate| candidate.id == *scene)
                        .ok_or("Tile animation scene no longer exists")?;
                    target.tile_animations.clone_from(animations);
                }
                Edit::Monochrome { enabled } => draft.scene.monochrome_materials = *enabled,
                Edit::Graphics { settings } => draft.scene.graphics = *settings,
                Edit::MapLayers { layers } => {
                    let previous = &draft.scene.layers;
                    let moved = !previous
                        .iter()
                        .filter(|old| layers.iter().any(|new| new.id == old.id))
                        .map(|layer| layer.id)
                        .eq(layers
                            .iter()
                            .filter(|new| previous.iter().any(|old| old.id == new.id))
                            .map(|layer| layer.id));
                    let changed = !previous
                        .iter()
                        .map(|layer| layer.id)
                        .eq(layers.iter().map(|layer| layer.id));
                    let ordered = previous.iter().any(|layer| layer.stack_depth.is_some());
                    draft.scene.layers.clone_from(layers);
                    if draft.settings.two_dimensional && (moved || (ordered && changed)) {
                        mir_engine::tilemap::apply_2d_stack_order(&mut draft.scene.layers);
                    }
                    for entity in &mut draft.scene.entities {
                        if entity
                            .draw_layer
                            .is_some_and(|id| !layers.iter().any(|layer| layer.id == id))
                        {
                            entity.draw_layer = None;
                        }
                    }
                }
                Edit::ConvertDecoration {
                    members,
                    layer,
                    name,
                } => mir_engine::tilemap::convert_decoration(
                    &mut draft.scene,
                    members,
                    *layer,
                    name,
                )?,
                Edit::TileSelection {
                    layer,
                    remove,
                    tiles,
                } => map_edit::selection(&mut draft, *layer, remove, tiles)?,
                Edit::RemoveMapLayer { layer, replacement } => {
                    map_edit::remove_layer(&mut draft, *layer, *replacement)?
                }
                Edit::PaintTiles {
                    layer,
                    cells,
                    erase,
                    texture,
                    region,
                } => {
                    if !draft
                        .scene
                        .layers
                        .iter()
                        .any(|l| l.id == *layer && l.visible && !l.locked)
                    {
                        return Err("Layer is hidden, locked or missing".into());
                    }
                    mir_engine::tilemap::paint_with_region(
                        &mut draft.scene.tiles,
                        *layer,
                        cells,
                        *erase,
                        *texture,
                        *region,
                    )?;
                }
                Edit::InstantiateComposition { entities } => {
                    if entities.is_empty() {
                        return Err("빈 합성 파일입니다.".into());
                    }
                    draft.scene.entities.extend_from_slice(entities);
                }
                Edit::SetSceneFolders { folders } => draft.scene.folders.clone_from(folders),
                Edit::Compose {
                    id,
                    target,
                    sources,
                } => {
                    draft.validate()?;
                    refuse_linked_reparent(&draft, sources)?;
                    draft.scene.compose(*id, *target, sources)?;
                }
                Edit::Group { id, members } => {
                    draft.validate()?;
                    refuse_linked_reparent(&draft, members)?;
                    draft.scene.group_entities(*id, members)?;
                }
                Edit::Detach { members } => {
                    draft.validate()?;
                    refuse_linked_reparent(&draft, members)?;
                    draft.scene.detach_entities(members)?;
                }
                Edit::SetSoundClip { path, clip } => {
                    draft.sound_clips.insert(path.clone(), clip.clone());
                }
                Edit::RegisterTexture { id, texture } => {
                    if draft.textures.get(id).is_some_and(|old| old != texture) {
                        return Err("Texture IDs are immutable; register a new image ID".into());
                    }
                    draft.textures.insert(*id, texture.clone());
                }
                Edit::Create { entity } => {
                    if draft.scene.entities.iter().any(|e| e.id == entity.id) {
                        return Err("Entity already exists".into());
                    }
                    draft.scene.entities.push(entity.clone());
                }
                Edit::Update { entity } => {
                    let index = draft
                        .scene
                        .entities
                        .iter()
                        .position(|e| e.id == entity.id)
                        .ok_or("Entity not found")?;
                    let link = draft.scene.entities[index].prefab.clone();
                    if link.is_some() && draft.scene.entities[index].parent != entity.parent {
                        refuse_linked_reparent(&draft, &BTreeSet::from([entity.id]))?;
                    }
                    let mut next = entity.clone();
                    // A material link can switch the effective PNG without
                    // changing the explicit texture field. Never carry a stale
                    // crop into the new image on a simple relink.
                    if let (Some(before), Some(after)) = (
                        draft.scene.entities[index].visual.as_ref(),
                        next.visual.as_mut(),
                    ) && before.region.is_some()
                        && before.region == after.region
                        && before.material_asset != after.material_asset
                        && before.base_texture(&draft) != after.base_texture(&draft)
                    {
                        after.region = None;
                    }
                    // The link is editor metadata: callers edit fields, the editor keeps it.
                    if next.prefab.is_none() {
                        next.prefab = link;
                    }
                    draft.scene.entities[index] = next;
                    mir_engine::prefab::record_overrides(
                        &mut draft.scene.entities,
                        &draft.prefabs,
                        &draft.components,
                        index,
                    );
                    // Reapplying an inspector value must not discard the redo branch.
                    // Compare after retaining the prefab link and recording overrides.
                    unchanged_update = tx.operations.len() == 1
                        && draft.scene.entities[index] == self.project.scene.entities[index];
                }
                Edit::CreatePrefab { .. }
                | Edit::PlacePrefab { .. }
                | Edit::SetPrefab { .. }
                | Edit::ApplyPrefabOverrides { .. }
                | Edit::RevertPrefabOverrides { .. }
                | Edit::UnlinkPrefabInstance { .. }
                | Edit::DeletePrefab { .. } => apply_prefab_edit(&mut draft, operation)?,
                Edit::Delete { id } => delete_entities(&mut draft, BTreeSet::from([*id]))?,
                Edit::DeleteSelection { ids } => delete_entities(&mut draft, ids.clone())?,
                Edit::WriteScript { path, source } => {
                    if !draft.scripts.contains_key(path)
                        && let Some(existing) = draft
                            .scripts
                            .keys()
                            .find(|existing| script_alias(path, existing))
                    {
                        return Err(format!("Script path {path} conflicts with {existing}"));
                    }
                    draft.scripts.insert(path.clone(), source.clone());
                }
                Edit::RenameProject { name } => draft.name = name.clone(),
                Edit::UpdateSettings { settings } => {
                    if settings.physics.version != draft.settings.physics.version {
                        return Err(format!(
                            "update_settings cannot change physics.version (from {} to {}); use set_physics_version",
                            draft.settings.physics.version.name(),
                            settings.physics.version.name()
                        ));
                    }
                    let mut next = settings.clone();
                    next.align_capacities(Some(&draft.settings))?;
                    draft.settings = next;
                }
                Edit::SetPhysicsVersion { version } => set_physics_version(&mut draft, *version)?,
                Edit::DefineComponent { name, definition } => {
                    mir_engine::validate_identifier(name)?;
                    if let Some(old) = draft.components.get(name) {
                        for field in old.fields.keys() {
                            if !definition.fields.contains_key(field) {
                                refuse_tweened(&draft, name, Some(field))?;
                            }
                        }
                    }
                    draft.components.insert(name.clone(), definition.clone());
                    let scenes = std::iter::once(&mut draft.scene).chain(&mut draft.flow.scenes);
                    for entity in scenes.flat_map(|scene| &mut scene.entities) {
                        if let Some(fields) = entity.components.get_mut(name) {
                            fields.retain(|field, _| definition.fields.contains_key(field));
                            for (field, descriptor) in &definition.fields {
                                fields
                                    .entry(field.clone())
                                    .or_insert_with(|| descriptor.default.clone());
                            }
                        }
                    }
                }
                Edit::DeleteComponent { name } => {
                    draft.settings.max_component_instances.remove(name);
                    if draft
                        .systems
                        .iter()
                        .any(|system| system.query.contains(name))
                    {
                        return Err(
                            "Remove this component from system queries before deleting it".into(),
                        );
                    }
                    refuse_tweened(&draft, name, None)?;
                    if draft.components.remove(name).is_none() {
                        return Err("Component not found".into());
                    }
                    let scenes = std::iter::once(&mut draft.scene).chain(&mut draft.flow.scenes);
                    for entity in scenes.flat_map(|scene| &mut scene.entities) {
                        entity.components.remove(name);
                    }
                }
                Edit::DefineEvent { name, definition } => {
                    mir_engine::validate_identifier(name)?;
                    let mut next = definition.clone();
                    if let Some(old) = draft.events.get(name) {
                        next.aliases.extend(old.aliases.iter().cloned());
                    }
                    draft.events.insert(name.clone(), next);
                }
                Edit::RenameEvent { name, new_name } => rename_event(&mut draft, name, new_name)?,
                Edit::DeleteEvent { name } => {
                    use mir_engine::direction::Trigger;
                    let listens = |trigger: &Trigger| matches!(trigger, Trigger::UserEvent { event, .. } if event == name);
                    let listeners: Vec<String> = std::iter::once(&draft.scene)
                        .chain(&draft.flow.scenes)
                        .flat_map(|scene| {
                            let rules = scene
                                .sequences
                                .iter()
                                .filter(|rule| listens(&rule.trigger))
                                .map(move |rule| format!("{} / {}", scene.name, rule.name));
                            let graphs = scene
                                .logic_graphs
                                .iter()
                                .filter(|graph| listens(&graph.trigger))
                                .map(move |graph| format!("{} / {}", scene.name, graph.name));
                            rules.chain(graphs)
                        })
                        .collect();
                    if !listeners.is_empty() {
                        return Err(format!(
                            "Change the rules that listen for user event {name} before deleting it: {}",
                            listeners.join(", ")
                        ));
                    }
                    if let Some(scene) = draft.scenes().find(|scene| {
                        scene.event_emissions().any(|emission| emission.event == *name)
                    }) {
                        return Err(format!(
                            "Change the rules or graphs that send user event {name} in {} before deleting it",
                            scene.name
                        ));
                    }
                    let timers: Vec<&str> = draft
                        .timers
                        .iter()
                        .filter(|timer| timer.event == *name)
                        .map(|timer| timer.name.as_str())
                        .collect();
                    if !timers.is_empty() {
                        return Err(format!(
                            "Change the timers that send user event {name} before deleting it: {}",
                            timers.join(", ")
                        ));
                    }
                    if draft.events.remove(name).is_none() {
                        return Err("User event not found".into());
                    }
                }
                Edit::DefineTimer { timer } => {
                    if let Some(existing) = draft.timers.iter_mut().find(|t| t.id == timer.id) {
                        *existing = timer.clone();
                    } else {
                        draft.timers.push(timer.clone());
                    }
                }
                Edit::DeleteTimer { id } => {
                    let index = draft
                        .timers
                        .iter()
                        .position(|timer| timer.id == *id)
                        .ok_or("Timer not found")?;
                    let users = timer_users(&draft, *id);
                    if !users.is_empty() {
                        return Err(format!(
                            "Change the rules that start or cancel timer {} before deleting it: {}",
                            draft.timers[index].name,
                            users.join(", ")
                        ));
                    }
                    draft.timers.remove(index);
                }
                Edit::UpsertSystem { system } => {
                    if let Some(existing) = draft.systems.iter_mut().find(|s| s.name == system.name)
                    {
                        *existing = system.clone();
                    } else {
                        draft.systems.push(system.clone());
                    }
                }
                Edit::DeleteSystem { name } => {
                    let index = draft
                        .systems
                        .iter()
                        .position(|s| s.name == *name)
                        .ok_or("System not found")?;
                    draft.systems.remove(index);
                }
                Edit::ReorderSystems { names } => {
                    let unique: BTreeSet<_> = names.iter().collect();
                    if names.len() != draft.systems.len()
                        || unique.len() != names.len()
                        || names
                            .iter()
                            .any(|name| !draft.systems.iter().any(|s| s.name == *name))
                    {
                        return Err("System order must contain every system exactly once".into());
                    }
                    draft.systems = names
                        .iter()
                        .map(|name| {
                            draft
                                .systems
                                .iter()
                                .find(|s| s.name == *name)
                                .unwrap()
                                .clone()
                        })
                        .collect();
                }
            }
        }
        if !unchanged_update {
            self.install_change(tx.request_id, &tx.label, draft, next_revision)?;
        }
        self.applied.push_back((tx.request_id, fingerprint));
        if self.applied.len() > 512 {
            self.applied.pop_front();
        }
        Ok(())
    }
    /// Records a validated document change accompanied by a local filesystem edit.
    pub fn record_file_edit(&mut self, id: Uuid, draft: Project) -> Result<(), String> {
        if draft.id != self.project.id {
            return Err("Project changed".into());
        }
        let revision = self
            .revision
            .checked_add(1)
            .ok_or("Revision limit exceeded")?;
        self.install_change(id, "Asset files", draft, revision)
    }

    fn install_change(
        &mut self,
        id: Uuid,
        label: &str,
        mut draft: Project,
        revision: u64,
    ) -> Result<(), String> {
        // Edits built in Rust (editor tools, MCP) skip serde's number canonicalization.
        draft.canonicalize_numbers();
        draft.validate()?;
        validate_removed_script_timers(&self.project, &draft)?;
        self.undo.push_back(History {
            id,
            project: std::mem::replace(&mut self.project, draft),
            label: label.to_owned(),
        });
        if self.undo.len() > 64 {
            self.undo.pop_front();
        }
        self.redo.clear();
        self.revision = revision;
        Ok(())
    }

    pub fn next_history_id(&self, redo: bool) -> Option<Uuid> {
        (if redo { &self.redo } else { &self.undo })
            .back()
            .map(|entry| entry.id)
    }

    pub fn retains_history(&self, id: Uuid) -> bool {
        self.undo
            .iter()
            .chain(&self.redo)
            .any(|entry| entry.id == id)
    }

    pub fn undo(&mut self, base: u64) -> Result<(), String> {
        if base != self.revision {
            return Err("Revision conflict".into());
        }
        let next_revision = self
            .revision
            .checked_add(1)
            .ok_or("Revision limit exceeded")?;
        let old = self.undo.pop_back().ok_or("Nothing to undo")?;
        self.redo.push_back(History {
            id: old.id,
            project: self.project.clone(),
            label: old.label,
        });
        self.project = old.project;
        self.revision = next_revision;
        Ok(())
    }
    pub fn redo(&mut self, base: u64) -> Result<(), String> {
        if base != self.revision {
            return Err("Revision conflict".into());
        }
        let next_revision = self
            .revision
            .checked_add(1)
            .ok_or("Revision limit exceeded")?;
        let next = self.redo.pop_back().ok_or("Nothing to redo")?;
        self.undo.push_back(History {
            id: next.id,
            project: self.project.clone(),
            label: next.label,
        });
        self.project = next.project;
        self.revision = next_revision;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn folders_roundtrip_without_parenting_and_restore_on_undo() {
        let mut p = Project::new("Folders".into(), "empty").unwrap();
        let node = Entity::empty("Light", [3., 4., 0.]);
        let id = node.id;
        p.scene.entities.push(node.clone());
        let mut editor = Editor::new(p).unwrap();
        let folders = std::collections::BTreeMap::from([("Lights".into(), BTreeSet::from([id]))]);
        for op in [
            Edit::SetSceneFolders {
                folders: folders.clone(),
            },
            Edit::Delete { id },
        ] {
            editor
                .apply(&Transaction {
                    project_id: editor.project.id,
                    request_id: Uuid::new_v4(),
                    base_revision: editor.revision,
                    label: "Organizer".into(),
                    operations: vec![op],
                })
                .unwrap();
        }
        assert!(editor.project.scene.folders["Lights"].is_empty());
        editor.undo(editor.revision).unwrap();
        let restored: Project =
            serde_json::from_slice(&serde_json::to_vec(&editor.project).unwrap()).unwrap();
        assert_eq!(restored.scene.entities, [node]);
        assert_eq!(restored.scene.folders, folders);
    }
    #[test]
    fn deleting_goal_and_label_preserves_movement_and_undo() {
        let project = Project::new("Beacon".into(), "platformer-2d").unwrap();
        let actor = project.scene.entities[0].clone();
        let rule = actor.goal_rule().unwrap();
        let mut editor = Editor::new(project).unwrap();
        for id in [rule.victory_label.unwrap(), rule.target] {
            editor
                .apply(&Transaction {
                    request_id: Uuid::new_v4(),
                    project_id: editor.project.id,
                    base_revision: editor.revision,
                    label: "Remove".into(),
                    operations: vec![Edit::Delete { id }],
                })
                .unwrap();
            let changed = &editor.project.scene.entities[0];
            assert_eq!(changed.player_controller, actor.player_controller);
            if id == rule.target {
                assert!(changed.goal_rule().is_none());
            } else {
                assert!(changed.goal_rule().unwrap().victory_label.is_none());
            }
            editor.undo(editor.revision).unwrap();
            assert_eq!(editor.project.scene.entities[0], actor);
        }
    }
    #[test]
    fn deleting_follow_target_switches_to_fixed_until_undo() {
        let mut p = Project::new("Camera".into(), "empty").unwrap();
        let t = Entity::empty("Target", [0.; 3]);
        let id = t.id;
        let mut c = Entity::empty("Camera", [0.; 3]);
        c.camera = Some(mir_engine::camera::Camera2D {
            target: Some(id),
            ..Default::default()
        });
        p.scene.entities = vec![c, t];
        let mut ed = Editor::new(p).unwrap();
        ed.apply(&Transaction {
            request_id: Uuid::new_v4(),
            project_id: ed.project.id,
            base_revision: ed.revision,
            label: "Delete target".into(),
            operations: vec![Edit::Delete { id }],
        })
        .unwrap();
        assert_eq!(ed.project.scene.entities[0].camera.unwrap().target, None);
        ed.undo(ed.revision).unwrap();
        assert_eq!(
            ed.project.scene.entities[0].camera.unwrap().target,
            Some(id)
        );
    }

    #[test]
    fn graphics_defaults_persist_through_serialization_and_undo() {
        let mut ed = editor();
        let settings = mir_engine::effects::Graphics2D {
            gi: true,
            bloom: true,
            ..Default::default()
        };
        let tx = Transaction {
            request_id: Uuid::new_v4(),
            project_id: ed.project.id,
            base_revision: ed.revision,
            label: "Lighting".into(),
            operations: vec![Edit::Graphics { settings }],
        };
        ed.apply(&tx).unwrap();
        let restored: Project =
            serde_json::from_slice(&serde_json::to_vec(&ed.project).unwrap()).unwrap();
        assert_eq!(restored.scene.graphics, settings);
        ed.undo(ed.revision).unwrap();
        assert!(ed.project.scene.graphics.disabled());
        ed.redo(ed.revision).unwrap();
        assert_eq!(ed.project.scene.graphics, settings);
    }
    #[test]
    fn a_stroke_is_atomic_across_tiles_and_respects_layer_locks() {
        use mir_engine::tilemap::Layer;
        let mut ed = editor();
        let mut tx = Transaction {
            request_id: Uuid::new_v4(),
            project_id: ed.project.id,
            base_revision: ed.revision,
            label: "brush".into(),
            operations: vec![Edit::PaintTiles {
                layer: Layer::Ground,
                cells: BTreeSet::from([[-1, 1], [0, 1], [1, 1]]),
                erase: false,
                texture: None,
                region: None,
            }],
        };
        ed.apply(&tx).unwrap();
        let painted = ed.project.clone();
        assert_eq!(painted.scene.tiles.len(), 3);
        assert_eq!(
            mir_engine::tilemap::ground_runs(&painted.scene.tiles, &painted.scene.layers).len(),
            1
        );
        ed.undo(ed.revision).unwrap();
        assert!(ed.project.scene.tiles.is_empty());
        ed.redo(ed.revision).unwrap();
        assert_eq!(ed.project, painted);
        let mut layers = ed.project.scene.layers.clone();
        layers
            .iter_mut()
            .find(|l| l.id == Layer::Ground)
            .unwrap()
            .locked = true;
        tx.base_revision = ed.revision;
        tx.request_id = Uuid::new_v4();
        tx.operations.insert(0, Edit::MapLayers { layers });
        assert!(ed.apply(&tx).is_err());
        assert_eq!(ed.project, painted);
    }

    #[test]
    fn texture_registration_and_sprite_attachment_are_one_undoable_transaction() {
        let mut editor = editor();
        let original = editor.project.clone();
        let id = Uuid::new_v4();
        let texture = mir_engine::texture::TextureAsset::from_png(
            "sprite.png".into(),
            include_bytes!("../../mir-engine/tests/fixtures/sprite.png"),
        )
        .unwrap();
        let mut sprite = editor.project.scene.entities[0].clone();
        let region = mir_engine::texture::TextureRegion { x: 0, y: 0, width: 1, height: 1 };
        sprite.visual.as_mut().unwrap().texture = Some(id);
        sprite.visual.as_mut().unwrap().region = Some(region);
        let mut tx = Transaction {
            request_id: Uuid::new_v4(),
            project_id: editor.project.id,
            base_revision: editor.revision,
            label: "Attach image".into(),
            operations: vec![Edit::Update { entity: sprite }],
        };
        assert!(editor.apply(&tx).is_err());
        assert_eq!(editor.project, original);
        tx.operations.insert(
            0,
            Edit::RegisterTexture {
                id,
                texture: texture.clone(),
            },
        );
        use mir_engine::texture::SpriteSheet;
        tx.operations.push(Edit::SetSpriteSheet {
            texture: id,
            sheet: Some(SpriteSheet::Grid { columns: 0, rows: 1 }),
        });
        assert!(editor.apply(&tx).is_err());
        assert_eq!(editor.project, original);
        let sheet = SpriteSheet::Named {
            regions: std::collections::BTreeMap::from([("idle".into(), region)]),
        };
        *tx.operations.last_mut().unwrap() = Edit::SetSpriteSheet {
            texture: id,
            sheet: Some(sheet.clone()),
        };
        editor.apply(&tx).unwrap();
        let attached = editor.project.clone();
        assert_eq!(attached.sprite_sheets[&id], sheet);
        assert_eq!(attached.scene.entities[0].visual.as_ref().unwrap().region, Some(region));
        editor.undo(editor.revision).unwrap();
        assert_eq!(editor.project, original);
        editor.redo(editor.revision).unwrap();
        assert_eq!(editor.project, attached);
        let mut changed = texture;
        changed.name = "Different image".into();
        tx.request_id = Uuid::new_v4();
        tx.base_revision = editor.revision;
        tx.operations = vec![Edit::RegisterTexture {
            id,
            texture: changed,
        }];
        assert!(editor.apply(&tx).is_err());
        assert_eq!(editor.project, attached);
    }
    #[test]
    fn build_settings_support_history_and_reject_capacity_below_usage_atomically() {
        let mut editor = editor();
        let original = editor.project.clone();
        let mut settings = editor.project.settings.clone();
        settings.game_title = "Published title".into();
        settings.max_entities = 2;
        settings.max_components = 3;
        settings.max_systems = 4;
        let mut tx = Transaction {
            request_id: Uuid::new_v4(),
            project_id: editor.project.id,
            base_revision: 0,
            label: "Build settings".into(),
            operations: vec![Edit::UpdateSettings { settings }],
        };
        editor.apply(&tx).unwrap();
        let changed = editor.project.clone();
        assert_eq!(changed.game_title(), "Published title");
        editor.undo(1).unwrap();
        assert_eq!(editor.project, original);
        editor.redo(2).unwrap();
        assert_eq!(editor.project, changed);
        let mut too_small = editor.project.settings.clone();
        too_small.max_entities = 1;
        tx.request_id = Uuid::new_v4();
        tx.base_revision = editor.revision;
        tx.operations = vec![Edit::UpdateSettings {
            settings: too_small,
        }];
        assert!(editor.apply(&tx).is_err());
        assert_eq!(editor.project, changed);
        tx.request_id = Uuid::new_v4();
        tx.operations = vec![Edit::Create {
            entity: Entity::sprite("Beyond capacity", [0.; 3], [1.; 3], [1.; 4]),
        }];
        assert!(editor.apply(&tx).is_err());
        assert_eq!(editor.project, changed);
    }
    #[test]
    fn script_limits_change_in_one_undo_step_and_reject_values_past_the_caps() {
        let mut editor = editor();
        let original = editor.project.clone();
        let mut settings = editor.project.settings.clone();
        settings.script_limits.fuel_per_callback = 2_000_000;
        settings.script_limits.memory_bytes = 8 * 1024 * 1024;
        let mut tx = Transaction {
            request_id: Uuid::new_v4(),
            project_id: editor.project.id,
            base_revision: 0,
            label: "Script limits".into(),
            operations: vec![Edit::UpdateSettings { settings }],
        };
        editor.apply(&tx).unwrap();
        let changed = editor.project.clone();
        assert_eq!(changed.settings.script_limits.fuel_per_callback, 2_000_000);
        editor.undo(1).unwrap();
        assert_eq!(editor.project, original);
        editor.redo(2).unwrap();
        assert_eq!(editor.project, changed);
        for raise in [
            |limits: &mut mir_engine::ScriptLimits| {
                limits.fuel_per_callback = mir_engine::MAX_SCRIPT_FUEL + 1
            },
            |limits: &mut mir_engine::ScriptLimits| limits.memory_bytes = 3 * 1024 * 1024 + 1,
            |limits: &mut mir_engine::ScriptLimits| limits.commands_per_callback = 10,
            |limits: &mut mir_engine::ScriptLimits| limits.consecutive_traps = 0,
        ] {
            let mut settings = editor.project.settings.clone();
            raise(&mut settings.script_limits);
            tx.request_id = Uuid::new_v4();
            tx.base_revision = editor.revision;
            tx.operations = vec![Edit::UpdateSettings { settings }];
            assert!(editor.apply(&tx).unwrap_err().contains("script_limits."));
            assert_eq!(editor.project, changed);
        }
    }
    #[test]
    fn component_schema_and_attachment_edits_are_atomic_and_support_history() {
        let mut editor = editor();
        let definition = ComponentDefinition {
            fields: std::collections::BTreeMap::from([(
                "value".into(),
                mir_engine::FieldDefinition {
                    kind: mir_engine::FieldType::Number,
                    default: serde_json::json!(2.0),
                },
            )]),
        };
        let mut entity = editor.project.scene.entities[0].clone();
        entity.components.insert(
            "Speed".into(),
            std::collections::BTreeMap::from([("value".into(), serde_json::json!(4.0))]),
        );
        let mut tx = Transaction {
            request_id: Uuid::new_v4(),
            project_id: editor.project.id,
            base_revision: 0,
            label: "Custom speed".into(),
            operations: vec![
                Edit::DefineComponent {
                    name: "Speed".into(),
                    definition: definition.clone(),
                },
                Edit::Update { entity },
            ],
        };
        editor.apply(&tx).unwrap();
        let attached = editor.project.clone();
        editor.undo(1).unwrap();
        assert!(editor.project.components.is_empty());
        editor.redo(2).unwrap();
        assert_eq!(editor.project, attached);
        let mut incompatible = definition.clone();
        incompatible.fields.get_mut("value").unwrap().kind = mir_engine::FieldType::Boolean;
        incompatible.fields.get_mut("value").unwrap().default = serde_json::json!(false);
        tx.request_id = Uuid::new_v4();
        tx.base_revision = editor.revision;
        tx.operations = vec![Edit::DefineComponent {
            name: "Speed".into(),
            definition: incompatible,
        }];
        assert!(editor.apply(&tx).is_err());
        assert_eq!(editor.project, attached);
        tx.request_id = Uuid::new_v4();
        tx.operations = vec![Edit::DeleteComponent {
            name: "Speed".into(),
        }];
        editor.apply(&tx).unwrap();
        assert!(editor.project.scene.entities[0].components.is_empty());
    }
    #[test]
    fn integer_spelled_component_values_give_the_game_id_of_the_float_ones() {
        // The editor's add-component tool builds defaults in Rust and attaching copies them
        // onto the entity, so the integer spelling never passes serde's canonicalization.
        let base = Project::new("Spelling".into(), "starter-2d").unwrap();
        let ids: Vec<String> = [serde_json::json!([0, 0]), serde_json::json!([0.0, 0.0])]
            .into_iter()
            .map(|default| {
                let mut editor = Editor::new(base.clone()).unwrap();
                let mut attached = editor.project.scene.entities[0].clone();
                attached.components.insert(
                    "Spot".into(),
                    std::collections::BTreeMap::from([("at".into(), default.clone())]),
                );
                editor
                    .apply(&Transaction {
                        request_id: Uuid::from_u128(4),
                        project_id: editor.project.id,
                        base_revision: 0,
                        label: "Spot".into(),
                        operations: vec![
                            Edit::DefineComponent {
                                name: "Spot".into(),
                                definition: ComponentDefinition {
                                    fields: std::collections::BTreeMap::from([(
                                        "at".into(),
                                        mir_engine::FieldDefinition {
                                            kind: mir_engine::FieldType::Vec2,
                                            default,
                                        },
                                    )]),
                                },
                            },
                            Edit::Update { entity: attached },
                        ],
                    })
                    .unwrap();
                assert_eq!(
                    editor.project.scene.entities[0].components["Spot"]["at"],
                    serde_json::json!([0.0, 0.0])
                );
                mir_engine::runtime::checkpoint::game_id(&editor.project).unwrap()
            })
            .collect();
        assert_eq!(ids[0], ids[1]);
    }
    #[test]
    fn schema_updates_fill_defaults_and_remove_obsolete_fields() {
        let mut project = Project::new("Migrate".into(), "starter-2d").unwrap();
        project.components.insert(
            "Tag".into(),
            ComponentDefinition {
                fields: Default::default(),
            },
        );
        project.scene.entities[0]
            .components
            .insert("Tag".into(), Default::default());
        let mut editor = Editor::new(project).unwrap();
        let mut tx = Transaction {
            request_id: Uuid::new_v4(),
            project_id: editor.project.id,
            base_revision: 0,
            label: "Add field".into(),
            operations: vec![Edit::DefineComponent {
                name: "Tag".into(),
                definition: ComponentDefinition {
                    fields: std::collections::BTreeMap::from([(
                        "active".into(),
                        mir_engine::FieldDefinition {
                            kind: mir_engine::FieldType::Boolean,
                            default: serde_json::json!(true),
                        },
                    )]),
                },
            }],
        };
        editor.apply(&tx).unwrap();
        assert_eq!(
            editor.project.scene.entities[0].components["Tag"]["active"],
            serde_json::json!(true)
        );
        tx.request_id = Uuid::new_v4();
        tx.base_revision = 1;
        tx.operations = vec![Edit::DefineComponent {
            name: "Tag".into(),
            definition: ComponentDefinition {
                fields: Default::default(),
            },
        }];
        editor.apply(&tx).unwrap();
        assert!(editor.project.scene.entities[0].components["Tag"].is_empty());
        editor.undo(2).unwrap();
        assert_eq!(
            editor.project.scene.entities[0].components["Tag"]["active"],
            serde_json::json!(true)
        );
    }
    #[test]
    fn systems_reorder_as_a_permutation_and_protect_component_references() {
        let mut editor = editor();
        let mut tx = Transaction {
            request_id: Uuid::new_v4(),
            project_id: editor.project.id,
            base_revision: 0,
            label: "Systems".into(),
            operations: vec![
                Edit::WriteScript {
                    path: "scripts/player.rs".into(),
                    source: "use mir_script::prelude::*; pub fn on_update(_: &mut Game) {}".into(),
                },
                Edit::DefineComponent {
                    name: "Tag".into(),
                    definition: ComponentDefinition {
                        fields: Default::default(),
                    },
                },
                Edit::UpsertSystem {
                    system: SystemDefinition {
                        name: "First".into(),
                        script: "scripts/player.rs".into(),
                        query: vec!["Tag".into()],
                        enabled: true,
                        while_paused: false,
                    },
                },
                Edit::UpsertSystem {
                    system: SystemDefinition {
                        name: "Second".into(),
                        script: "scripts/player.rs".into(),
                        query: vec!["Tag".into()],
                        enabled: true,
                        while_paused: false,
                    },
                },
            ],
        };
        editor.apply(&tx).unwrap();
        tx.request_id = Uuid::new_v4();
        tx.base_revision = 1;
        tx.operations = vec![Edit::ReorderSystems {
            names: vec!["Second".into(), "First".into()],
        }];
        editor.apply(&tx).unwrap();
        assert_eq!(editor.project.systems[0].name, "Second");
        tx.request_id = Uuid::new_v4();
        tx.base_revision = 2;
        tx.operations = vec![Edit::ReorderSystems {
            names: vec!["Second".into(), "Second".into()],
        }];
        assert!(editor.apply(&tx).is_err());
        tx.operations = vec![Edit::DeleteComponent { name: "Tag".into() }];
        assert!(editor.apply(&tx).is_err());
        tx.operations = vec![
            Edit::DeleteSystem {
                name: "First".into(),
            },
            Edit::DeleteSystem {
                name: "Second".into(),
            },
            Edit::DeleteComponent { name: "Tag".into() },
        ];
        editor.apply(&tx).unwrap();
        assert!(editor.project.systems.is_empty() && editor.project.components.is_empty());
    }
    fn editor() -> Editor {
        Editor::new(Project::new("Demo".into(), "starter-2d").unwrap()).unwrap()
    }
    #[test]
    fn invalid_batch_is_atomic() {
        let mut editor = editor();
        let original = editor.project.clone();
        let tx = Transaction {
            request_id: Uuid::new_v4(),
            project_id: editor.project.id,
            base_revision: 0,
            label: "Bad batch".into(),
            operations: vec![
                Edit::RenameProject {
                    name: "Changed".into(),
                },
                Edit::Delete { id: Uuid::new_v4() },
            ],
        };
        assert!(editor.apply(&tx).is_err());
        assert_eq!(editor.project, original);
        assert_eq!(editor.revision, 0);
    }
    #[test]
    fn new_script_paths_cannot_alias_files_or_directories_by_case() {
        let mut project = Project::new("Scripts".into(), "empty").unwrap();
        project
            .scripts
            .insert("scripts/Level.rs".into(), String::new());
        project
            .scripts
            .insert("scripts/Drafts.rs/helper.rs".into(), String::new());
        let mut editor = Editor::new(project.clone()).unwrap();
        let project_id = project.id;
        let transaction = |path: &str| Transaction {
            request_id: Uuid::new_v4(),
            project_id,
            base_revision: 0,
            label: "Write script".into(),
            operations: vec![Edit::WriteScript {
                path: path.into(),
                source: "// Updated".into(),
            }],
        };

        for path in [
            "scripts/level.rs",
            "scripts/level.rs/other.rs",
            "scripts/drafts.rs",
        ] {
            assert!(
                editor
                    .apply(&transaction(path))
                    .unwrap_err()
                    .contains("conflicts")
            );
            assert_eq!(editor.project, project);
            assert_eq!(editor.revision, 0);
        }

        // Existing case-sensitive projects can still open and edit both files.
        let mut legacy = project;
        legacy
            .scripts
            .insert("scripts/level.rs".into(), "// Separate file".into());
        let mut editor = Editor::new(legacy.clone()).unwrap();
        editor.apply(&transaction("scripts/Level.rs")).unwrap();
        assert_eq!(editor.project.scripts["scripts/Level.rs"], "// Updated");
        assert_eq!(
            editor.project.scripts["scripts/level.rs"],
            "// Separate file"
        );
    }

    #[test]
    fn revision_limit_rejects_changes_without_mutating_history() {
        let mut editor = editor();
        let transaction = |base_revision, name: &str| Transaction {
            request_id: Uuid::new_v4(),
            project_id: editor.project.id,
            base_revision,
            label: "Rename".into(),
            operations: vec![Edit::RenameProject { name: name.into() }],
        };
        let first = transaction(0, "First");
        let second = transaction(1, "Second");
        let overflow = transaction(u64::MAX, "Third");
        editor.apply(&first).unwrap();
        editor.apply(&second).unwrap();
        editor.undo(2).unwrap();

        editor.revision = u64::MAX;
        let original = editor.project.clone();
        assert!(editor.apply(&first).is_ok());
        assert!(
            editor
                .apply(&overflow)
                .unwrap_err()
                .contains("Revision limit")
        );
        assert!(
            editor
                .undo(u64::MAX)
                .unwrap_err()
                .contains("Revision limit")
        );
        assert!(
            editor
                .redo(u64::MAX)
                .unwrap_err()
                .contains("Revision limit")
        );

        assert_eq!(editor.project, original);
        assert_eq!(editor.revision, u64::MAX);
        assert_eq!(editor.undo.len(), 1);
        assert_eq!(editor.redo.len(), 1);
    }

    #[test]
    fn revision_idempotency_and_history() {
        let mut editor = editor();
        let mut tx = Transaction {
            request_id: Uuid::new_v4(),
            project_id: editor.project.id,
            base_revision: 0,
            label: "Rename".into(),
            operations: vec![Edit::RenameProject { name: "New".into() }],
        };
        editor.apply(&tx).unwrap();
        editor.apply(&tx).unwrap();
        assert_eq!(editor.revision, 1);
        tx.label = "Different".into();
        assert!(editor.apply(&tx).is_err());
        tx.request_id = Uuid::new_v4();
        assert!(editor.apply(&tx).is_err());
        editor.undo(1).unwrap();
        assert_eq!(editor.project.name, "Demo");
        tx.request_id = Uuid::new_v4();
        tx.base_revision = editor.revision;
        tx.operations = vec![Edit::Update {
            entity: editor.project.scene.entities[0].clone(),
        }];
        editor.apply(&tx).unwrap();
        assert_eq!(editor.revision, 2);
        assert!(editor.snapshot().can_redo);
        editor.redo(2).unwrap();
        assert_eq!(editor.project.name, "New");
        editor.apply(&tx).unwrap();
        assert_eq!(editor.revision, 3);
    }
    #[test]
    fn hierarchy_drop_composes_in_destination_folder_and_undoes_atomically() {
        let mut project = Project::new("Harbour".into(), "empty").unwrap();
        let a = Entity::empty("Plank", [2., 1., 0.]);
        let b = Entity::empty("Pier", [-2., 3., 0.]);
        let c = Entity::empty("Lamp", [5., 0., 0.]);
        let (a, b, c) = {
            let ids = (a.id, b.id, c.id);
            project.scene.entities = vec![a, b, c];
            ids
        };
        project
            .scene
            .folders
            .insert("Dock".into(), BTreeSet::from([b]));
        let original = project.scene.world_matrices();
        let mut editor = Editor::new(project.clone()).unwrap();
        let group = Uuid::new_v4();
        let drop = |revision, target, source| Transaction {
            request_id: Uuid::new_v4(),
            project_id: project.id,
            base_revision: revision,
            label: "합성".into(),
            operations: vec![Edit::Compose {
                id: group,
                target,
                sources: BTreeSet::from([source]),
            }],
        };
        editor.apply(&drop(0, b, a)).unwrap();
        assert_eq!(
            editor.project.scene.folders["Dock"],
            BTreeSet::from([group, a, b])
        );
        editor.apply(&drop(1, group, c)).unwrap();
        let composed = &editor.project.scene;
        assert_eq!(composed.entities.len(), 4);
        for e in [a, b, c] {
            assert_eq!(composed.outer_group(e), group);
            assert!(composed.world_matrices()[&e].abs_diff_eq(original[&e], 0.0001));
        }
        assert!(editor.apply(&drop(2, a, group)).is_err());
        assert!(editor.apply(&drop(2, b, b)).is_err());
        assert_eq!(editor.revision, 2);
        editor.undo(2).unwrap();
        assert_eq!(editor.project.scene.outer_group(c), c);
        editor.undo(3).unwrap();
        assert_eq!(editor.project, project);
        let old: Edit =
            serde_json::from_str(r#"{"type":"instantiate_prefab","entities":[]}"#).unwrap();
        assert!(matches!(old, Edit::InstantiateComposition { .. }));
    }

    #[test]
    fn detaching_a_selected_subtree_preserves_pose_folder_and_history() {
        let mut project = Project::new("Harbour".into(), "empty").unwrap();
        let mut dock = Entity::empty("Dock", [4., 2., 0.]);
        dock.group = true;
        dock.parallax = Some([0.5; 2]);
        dock.transform.rotation = [0., 0., 0.70710677, 0.70710677];
        dock.transform.scale = [-2., 2., 1.];
        let mut boat = Entity::empty("Boat", [1., 1., 0.]);
        boat.parent = Some(dock.id);
        boat.group = true;
        let mut lamp = Entity::empty("Lamp", [1., -3., 0.]);
        lamp.parent = Some(boat.id);
        let (pier, vessel, light) = (dock.id, boat.id, lamp.id);
        project.scene.entities = vec![dock, boat, lamp];
        project
            .scene
            .folders
            .insert("Port".into(), BTreeSet::from([pier, vessel, light]));
        let before = project.scene.world_matrices();
        let mut editor = Editor::new(project.clone()).unwrap();
        let tx = Transaction {
            request_id: Uuid::new_v4(),
            project_id: project.id,
            base_revision: 0,
            label: "Detach".into(),
            operations: vec![Edit::Detach {
                members: BTreeSet::from([vessel, light]),
            }],
        };
        editor.apply(&tx).unwrap();
        let after = editor.project.scene.clone();
        assert_eq!(after.entities[1].parent, None);
        assert_eq!(after.entities[1].parallax, Some([0.5; 2]));
        assert_eq!(after.entities[2].parent, Some(vessel));
        assert_eq!(after.folders, project.scene.folders);
        for (id, matrix) in after.world_matrices() {
            assert!(matrix.abs_diff_eq(before[&id], 0.0001));
        }
        editor.undo(1).unwrap();
        assert_eq!(editor.project, project);
        editor.redo(2).unwrap();
        assert_eq!(editor.project.scene, after);
    }

    #[test]
    fn detaching_sheared_children_is_atomic() {
        let mut project = Project::new("Shear".into(), "empty").unwrap();
        let mut parent = Entity::empty("Parent", [0.; 3]);
        parent.transform.scale = [3., 1., 1.];
        let mut a = Entity::empty("Plain", [1.; 3]);
        a.parent = Some(parent.id);
        let mut b = Entity::empty("Shear", [2.; 3]);
        b.parent = Some(parent.id);
        b.transform.rotation = [0., 0., 0.38268343, 0.9238795];
        let members = BTreeSet::from([a.id, b.id]);
        project.scene.entities = vec![parent, a, b];
        let original = project.scene.clone();
        assert!(
            project
                .scene
                .detach_entities(&members)
                .unwrap_err()
                .contains("shear")
        );
        assert_eq!(project.scene, original);
    }

    #[test]
    fn one_group_transaction_preserves_hierarchy_world_pose_body_and_undo() {
        let mut p = Project::new("Groups".into(), "empty").unwrap();
        let mut parent = Entity::empty("Rotated", [2., -1., 0.]);
        parent.transform.scale = [3., 1., 1.];
        let mut child = Entity::sprite("Child", [1., 1., 0.], [1.; 3], [1.; 4]);
        child.parent = Some(parent.id);
        child.transform.rotation = [0., 0., 0.38268343, 0.9238795];
        let mut body = Entity::sprite("Body", [-3., 1., 0.], [1.; 3], [1.; 4]);
        body.body = Some(Default::default());
        let members = BTreeSet::from([body.id, child.id]);
        p.scene.entities = vec![parent, child, body];
        let before = p.scene.world_matrices();
        let mut editor = Editor::new(p.clone()).unwrap();
        let id = Uuid::new_v4();
        editor
            .apply(&Transaction {
                project_id: p.id,
                base_revision: editor.revision,
                request_id: Uuid::new_v4(),
                label: "Group".into(),
                operations: vec![Edit::Group {
                    id,
                    members: members.clone(),
                }],
            })
            .unwrap();
        let restored: Project =
            serde_json::from_slice(&serde_json::to_vec(&editor.project).unwrap()).unwrap();
        restored.validate().unwrap();
        let after = restored.scene.world_matrices();
        for member in members {
            assert!(after[&member].abs_diff_eq(before[&member], 0.0001));
            assert_eq!(restored.scene.outer_group(member), id);
        }
        let mut game = mir_engine::runtime::Runtime::new(&restored).unwrap();
        game.step(1. / 60., Default::default());
        assert!(game.diagnostics.is_empty());
        editor.undo(editor.revision).unwrap();
        assert_eq!(editor.project, p);
    }

    #[test]
    fn deleting_an_entity_clears_custom_entity_fields_and_schema_edits_reach_every_scene() {
        let mut project = Project::new("Links".into(), "starter-2d").unwrap();
        let target = Entity::sprite("Target", [1., 0., 0.], [1.; 3], [1.; 4]);
        let target_id = target.id;
        project.scene.entities.push(target);
        let definition: ComponentDefinition =
            serde_json::from_value(serde_json::json!({"fields": {
                "to": {"type": "entity"},
                "all": {"type": "list", "item": {"type": "entity"}, "max": 2},
            }}))
            .unwrap();
        project.components.insert("Link".into(), definition);
        project.scene.entities[0].components.insert(
            "Link".into(),
            std::collections::BTreeMap::from([
                ("to".into(), serde_json::json!(target_id.to_string())),
                ("all".into(), serde_json::json!([target_id.to_string()])),
            ]),
        );
        let mut other = Project::new("Other".into(), "starter-2d").unwrap().scene;
        other.entities[0].components.insert(
            "Link".into(),
            std::collections::BTreeMap::from([
                ("to".into(), serde_json::Value::Null),
                ("all".into(), serde_json::json!([])),
            ]),
        );
        project.flow.scenes.push(other);
        project.validate().unwrap();
        let mut editor = Editor::new(project).unwrap();
        let mut tx = Transaction {
            request_id: Uuid::new_v4(),
            project_id: editor.project.id,
            base_revision: 0,
            label: "Delete target".into(),
            operations: vec![Edit::DeleteSelection {
                ids: [target_id].into(),
            }],
        };
        editor.apply(&tx).unwrap();
        let link = &editor.project.scene.entities[0].components["Link"];
        assert_eq!(link["to"], serde_json::Value::Null);
        assert_eq!(link["all"], serde_json::json!([null]));
        tx.request_id = Uuid::new_v4();
        tx.base_revision = editor.revision;
        tx.operations = vec![Edit::DefineComponent {
            name: "Link".into(),
            definition: serde_json::from_value(serde_json::json!({"fields": {
                "to": {"type": "entity"},
                "speed": {"type": "number", "default": 1},
            }}))
            .unwrap(),
        }];
        editor.apply(&tx).unwrap();
        for scene in std::iter::once(&editor.project.scene).chain(&editor.project.flow.scenes) {
            let fields = &scene.entities[0].components["Link"];
            assert_eq!(fields.keys().collect::<Vec<_>>(), ["speed", "to"]);
        }
        tx.request_id = Uuid::new_v4();
        tx.base_revision = editor.revision;
        tx.operations = vec![Edit::DeleteComponent {
            name: "Link".into(),
        }];
        editor.apply(&tx).unwrap();
        assert!(
            editor.project.flow.scenes[0].entities[0]
                .components
                .is_empty()
        );
    }

    fn event_transaction(editor: &Editor, operations: Vec<Edit>) -> Transaction {
        Transaction {
            request_id: Uuid::new_v4(),
            project_id: editor.project.id,
            base_revision: editor.revision,
            label: "User events".into(),
            operations,
        }
    }

    fn door_bell() -> mir_engine::EventDefinition {
        serde_json::from_value(serde_json::json!({"fields": {
            "volume": {"type": "number", "default": 1},
            "room": {"type": "enum", "options": ["hall", "cellar"], "default": "hall"},
        }}))
        .unwrap()
    }

    #[test]
    fn define_and_delete_event() {
        let mut editor = editor();
        let tx = event_transaction(
            &editor,
            vec![Edit::DefineEvent {
                name: "door_bell".into(),
                definition: door_bell(),
            }],
        );
        editor.apply(&tx).unwrap();
        assert_eq!(editor.project.events["door_bell"], door_bell());
        let invalid = event_transaction(
            &editor,
            vec![Edit::DefineEvent {
                name: "1bell".into(),
                definition: door_bell(),
            }],
        );
        assert!(editor.apply(&invalid).is_err());
        let mut list = door_bell();
        list.fields.insert(
            "rooms".into(),
            serde_json::from_value(
                serde_json::json!({"type": "list", "item": {"type": "number"}, "max": 2}),
            )
            .unwrap(),
        );
        let tx = event_transaction(
            &editor,
            vec![Edit::DefineEvent {
                name: "door_bell".into(),
                definition: list.clone(),
            }],
        );
        editor.apply(&tx).unwrap();
        assert_eq!(editor.project.events["door_bell"], list);
        let tx = event_transaction(
            &editor,
            vec![Edit::DeleteEvent {
                name: "door_bell".into(),
            }],
        );
        editor.apply(&tx).unwrap();
        assert!(editor.project.events.is_empty());
        editor.undo(editor.revision).unwrap();
        assert_eq!(editor.project.events["door_bell"], list);
    }

    #[test]
    fn rename_event_updates_shared_and_inline_exposures() {
        use mir_engine::animation::{AnimationAsset, AnimationSet};
        use mir_engine::authoring::{FrameClip, FrameExposure};
        let mut project = Project::new("Walk".into(), "empty").unwrap();
        project.events.insert("step".into(), Default::default());
        let image = Uuid::new_v4();
        let png = include_bytes!("../../mir-engine/tests/fixtures/sprite.png");
        project.textures.insert(image, mir_engine::texture::TextureAsset::from_png("walk.png".into(), png).unwrap());
        let mut key = FrameExposure::new(image, 1, [2, 2]);
        key.event = Some("step".into());
        let clip = FrameClip { exposures_v1: vec![key], ..Default::default() };
        let set = AnimationSet::new("Walk".into(), Some(clip), None);
        let mut sprite = mir_engine::Entity::sprite("Walker", [0.; 3], [1.; 3], [1.; 4]);
        sprite.animation_set = Some(set.clone());
        project.scene.entities.push(sprite);
        project.animation_assets.insert(Uuid::new_v4(), AnimationAsset { name: "Walk".into(), set });
        let mut editor = Editor::new(project).unwrap();
        let rename = event_transaction(&editor, vec![Edit::RenameEvent {
            name: "step".into(), new_name: "footstep".into(),
        }]);
        editor.apply(&rename).unwrap();
        let project = &editor.project;
        for set in [project.scene.entities[0].animation_set.as_ref().unwrap(),
                    &project.animation_assets.values().next().unwrap().set] {
            assert_eq!(set.states[0].clip.exposures_v1[0].event.as_deref(), Some("footstep"));
        }
    }

    #[test]
    fn rename_event_rewrites_all_scenes_timers_and_rust_in_one_undo_step() {
        use serde_json::json;
        let mut project = Project::new("Event rename".into(), "empty").unwrap();
        project.events.insert("door_bell".into(), door_bell());
        project.events.insert("occupied".into(), Default::default());
        let path = "scripts/relay.rs";
        project.scripts.insert(path.into(), r#"
            use mir_script::prelude::*;
            const NAME: &str = "door_bell";
            pub fn on_event(game: &mut Game, event: Event) {
                if event.user(NAME) { game.emit("door_bell").send(); }
            }
        "#.into());
        let rule = serde_json::from_value(json!({
            "id": Uuid::new_v4(), "name": "Relay",
            "trigger": {"kind": "user_event", "event": "door_bell"},
            "cues": [{"id": Uuid::new_v4(), "tick": 0, "action": {
                "kind": "emit_user_event", "event": "door_bell", "payload": {"volume": 0.5}
            }}],
        })).unwrap();
        let entry = Uuid::new_v4();
        let graph = serde_json::from_value(json!({
            "id": Uuid::new_v4(), "name": "Forward", "entry": entry, "repeat": false,
            "locals": vec![json!({"type": "number", "value": 0}); mir_engine::logic_graph::LOCALS],
            "trigger": {"kind": "user_event", "event": "door_bell"},
            "nodes": [{"id": entry, "position": [0, 0], "next": null, "otherwise": null,
                "operation": {"kind": "emit_user_event", "event": "door_bell"}}],
        })).unwrap();
        project.scene.sequences.push(rule);
        project.scene.logic_graphs.push(graph);
        let mut other = project.scene.clone();
        other.id = Uuid::new_v4();
        other.name = "Another scene".into();
        project.flow.start = Some(project.scene.id);
        project.flow.scenes.push(other);
        project.timers.push(serde_json::from_value(json!({
            "id": Uuid::new_v4(), "name": "bell_timer", "ticks": 2, "event": "door_bell",
        })).unwrap());

        let mut editor = Editor::new(project).unwrap();
        let before = editor.project.clone();
        let rename = |editor: &Editor, from: &str, to: &str| event_transaction(editor, vec![Edit::RenameEvent {
            name: from.into(), new_name: to.into(),
        }]);
        assert!(editor.apply(&rename(&editor, "door_bell", "occupied")).is_err());
        assert_eq!(editor.project, before);
        editor.apply(&rename(&editor, "door_bell", "door_chime")).unwrap();
        let renamed = &editor.project;
        assert!(!renamed.events.contains_key("door_bell"));
        assert_eq!(renamed.events["door_chime"].aliases, BTreeSet::from(["door_bell".into()]));
        assert_eq!(renamed.timers[0].event, "door_chime");
        for scene in renamed.scenes() {
            let name = |trigger: &mir_engine::direction::Trigger| match trigger {
                mir_engine::direction::Trigger::UserEvent { event, .. } => event.clone(),
                _ => unreachable!(),
            };
            assert_eq!(name(&scene.sequences[0].trigger), "door_chime");
            assert_eq!(name(&scene.logic_graphs[0].trigger), "door_chime");
            assert_eq!(scene.event_emissions().map(|emit| emit.event.as_str()).collect::<Vec<_>>(), ["door_chime", "door_chime"]);
        }
        assert!(renamed.scripts[path].contains("event.user(\"door_chime\")"));
        assert!(renamed.scripts[path].contains("game.emit(\"door_chime\")"));
        assert!(renamed.scripts[path].contains("const NAME: &str = \"door_bell\""));
        let after = renamed.clone();
        editor.undo(editor.revision).unwrap();
        assert_eq!(editor.project, before);
        editor.redo(editor.revision).unwrap();
        assert_eq!(editor.project, after);
        editor.apply(&rename(&editor, "door_chime", "door_bell")).unwrap();
        assert_eq!(editor.project.events["door_bell"].aliases, BTreeSet::from(["door_chime".into()]));
        assert!(editor.project.scripts[path].contains("event.user(\"door_bell\")"));
    }

    #[test]
    fn timer_deletion_detects_script_only_uses_and_checks_the_final_transaction() {
        use serde_json::json;
        let mut project = Project::new("Timer removal".into(), "empty").unwrap();
        project.events.insert("alarm".into(), Default::default());
        let id = Uuid::new_v4();
        project.timers.push(serde_json::from_value(json!({
            "id": id, "name": "wake", "ticks": 2, "event": "alarm",
        })).unwrap());
        let path = "scripts/alarm.rs";
        project.scripts.insert(path.into(), r##"use mir_script::prelude::*;
const TIMER: &str = r#"wake"#;
pub fn on_start(game: &mut Game) {
    let name = TIMER;
    let _ = game.start_timer(name);
}"##.into());
        let mut editor = Editor::new(project).unwrap();
        let error = editor.apply(&event_transaction(&editor, vec![Edit::DeleteTimer { id }])).unwrap_err();
        assert!(error.contains("scripts/alarm.rs:5"), "{error}");
        assert_eq!(editor.project.timers.len(), 1);
        let mut timer = editor.project.timers[0].clone();
        timer.name = "changed".into();
        assert!(editor.apply(&event_transaction(&editor, vec![Edit::DefineTimer { timer }])).is_err());
        editor.apply(&event_transaction(&editor, vec![
            Edit::DeleteTimer { id },
            Edit::WriteScript { path: path.into(), source: "// wake".into() },
        ])).unwrap();
        assert!(editor.project.timers.is_empty());
        editor.undo(editor.revision).unwrap();
        assert_eq!(editor.project.timers[0].name, "wake");
        assert!(editor.project.scripts[path].contains("start_timer(name)"));
    }

    #[test]
    fn delete_event_refused_while_referenced() {
        use mir_engine::direction::{Action, Cue, Sequence, Trigger};
        let mut editor = editor();
        let rule = Sequence {
            id: Uuid::new_v4(),
            name: "Ring".into(),
            trigger: Trigger::UserEvent {
                event: "door_bell".into(),
                entity: None,
            },
            repeat: true,
            condition: None,
            cues: vec![Cue {
                id: Uuid::new_v4(),
                tick: 0,
                action: Action::ReleaseCamera,
            }],
            timing_constraints: Vec::new(),
            clock: Default::default(),
        };
        let scene = editor.project.scene.id;
        let undeclared = event_transaction(
            &editor,
            vec![Edit::SetSequences {
                scene,
                sequences: vec![rule.clone()],
            }],
        );
        assert!(editor.apply(&undeclared).is_err());
        let tx = event_transaction(
            &editor,
            vec![
                Edit::DefineEvent {
                    name: "door_bell".into(),
                    definition: door_bell(),
                },
                Edit::SetSequences {
                    scene,
                    sequences: vec![rule],
                },
            ],
        );
        editor.apply(&tx).unwrap();
        let delete = event_transaction(
            &editor,
            vec![Edit::DeleteEvent {
                name: "door_bell".into(),
            }],
        );
        let error = editor.apply(&delete).unwrap_err();
        assert!(error.contains("Ring"), "{error}");
        assert!(editor.project.events.contains_key("door_bell"));
    }

    #[test]
    fn timers_and_tweened_fields_refuse_deletion_while_rules_use_them() {
        use mir_engine::{
            direction::{Action, Cue, Sequence, Trigger},
            gameplay::Command,
            time::{Clock, Easing, Ident, TimerDefinition, TweenSpec, TweenTarget},
        };
        let mut editor = editor();
        let original = editor.project.clone();
        let timer = TimerDefinition {
            id: Uuid::new_v4(),
            name: "alarm".into(),
            ticks: 30,
            repeat: false,
            clock: Clock::Game,
            event: "door_bell".into(),
        };
        // A timer must send a declared event.
        let undeclared = event_transaction(
            &editor,
            vec![Edit::DefineTimer {
                timer: timer.clone(),
            }],
        );
        assert!(editor.apply(&undeclared).unwrap_err().contains("door_bell"));
        let entity = editor.project.scene.entities[0].id;
        let mut target = editor.project.scene.entities[0].clone();
        target.components.insert(
            "Meter".into(),
            [("level".to_owned(), serde_json::json!(0))].into(),
        );
        let cue = |action| Cue {
            id: Uuid::new_v4(),
            tick: 0,
            action,
        };
        let rule = Sequence {
            id: Uuid::new_v4(),
            name: "Wake".into(),
            trigger: Trigger::SceneStarted,
            repeat: false,
            condition: None,
            cues: vec![
                cue(Action::Gameplay {
                    command: Command::StartTimer {
                        timer: timer.id,
                        target: None,
                    },
                }),
                cue(Action::Tween {
                    tween: TweenSpec {
                        target: TweenTarget::Field {
                            entity,
                            component: Ident::new("Meter").unwrap(),
                            field: Ident::new("level").unwrap(),
                        },
                        from: None,
                        to: [1., 0., 0., 0.],
                        ticks: 20,
                        easing: Easing::QuadOut,
                        clock: Clock::Real,
                    },
                }),
            ],
            timing_constraints: Vec::new(),
            clock: Clock::Real,
        };
        let scene = editor.project.scene.id;
        let tx = event_transaction(
            &editor,
            vec![
                Edit::DefineEvent {
                    name: "door_bell".into(),
                    definition: door_bell(),
                },
                Edit::DefineTimer {
                    timer: timer.clone(),
                },
                Edit::DefineComponent {
                    name: "Meter".into(),
                    definition: serde_json::from_value(serde_json::json!({"fields": {
                        "level": {"type": "number", "default": 0},
                    }}))
                    .unwrap(),
                },
                Edit::Update { entity: target },
                Edit::SetSequences {
                    scene,
                    sequences: vec![rule],
                },
            ],
        );
        editor.apply(&tx).unwrap();
        assert_eq!(editor.project.timers, [timer.clone()]);
        let refused = [
            (Edit::DeleteTimer { id: timer.id }, "Wake"),
            (
                Edit::DeleteEvent {
                    name: "door_bell".into(),
                },
                "alarm",
            ),
            (
                Edit::DeleteComponent {
                    name: "Meter".into(),
                },
                "Meter",
            ),
            (
                Edit::DefineComponent {
                    name: "Meter".into(),
                    definition: serde_json::from_value(serde_json::json!({"fields": {}})).unwrap(),
                },
                "Meter.level",
            ),
        ];
        for (edit, named) in refused {
            let error = editor
                .apply(&event_transaction(&editor, vec![edit]))
                .unwrap_err();
            assert!(error.contains(named), "{error}");
        }
        // Renaming the timer keeps its ID, so the rule still points at it.
        let renamed = TimerDefinition {
            name: "wake_up".into(),
            ..timer.clone()
        };
        editor
            .apply(&event_transaction(
                &editor,
                vec![Edit::DefineTimer { timer: renamed }],
            ))
            .unwrap();
        assert_eq!(editor.project.timers[0].name, "wake_up");
        let clear = event_transaction(
            &editor,
            vec![
                Edit::SetSequences {
                    scene,
                    sequences: Vec::new(),
                },
                Edit::DeleteTimer { id: timer.id },
            ],
        );
        editor.apply(&clear).unwrap();
        assert!(editor.project.timers.is_empty());
        editor.undo(editor.revision).unwrap();
        assert_eq!(editor.project.timers[0].name, "wake_up");
        editor.undo(editor.revision).unwrap();
        editor.undo(editor.revision).unwrap();
        assert_eq!(editor.project, original);
    }

    #[test]
    fn relinking_a_material_only_resets_the_crop_if_the_inherited_image_changes() {
        use mir_engine::{material::MaterialAsset, texture::{TextureAsset, TextureRegion}};
        let mut project = Project::new("Relink".into(), "empty").unwrap();
        let [a, b, first, same, other] = std::array::from_fn(|_| Uuid::new_v4());
        for id in [a, b] {
            project.textures.insert(id, TextureAsset {
                name: id.to_string(), folder: None, sha256: "0".repeat(64), width: 2, height: 1,
            });
        }
        for (id, texture) in [(first, a), (same, a), (other, b)] {
            project.settings.materials.insert(id, MaterialAsset {
                name: id.to_string(), surface: Default::default(), texture: Some(texture),
                program: None, graph: None,
            });
        }
        let mut sprite = Entity::sprite("Actor", [0.; 3], [1.; 3], [1.; 4]);
        let rect = Some(TextureRegion { x: 1, y: 0, width: 1, height: 1 });
        let visual = sprite.visual.as_mut().unwrap();
        visual.region = rect;
        visual.material_asset = Some(first);
        project.scene.entities.push(sprite);
        let mut editor = Editor::new(project).unwrap();
        for (id, expected) in [(same, rect), (other, None)] {
            let mut entity = editor.project.scene.entities[0].clone();
            entity.visual.as_mut().unwrap().material_asset = Some(id);
            commit(&mut editor, vec![Edit::Update { entity }]).unwrap();
            assert_eq!(editor.project.scene.entities[0].visual.as_ref().unwrap().region, expected);
        }
    }

    pub(super) fn commit(editor: &mut Editor, operations: Vec<Edit>) -> Result<(), String> {
        editor.apply(&Transaction {
            request_id: Uuid::new_v4(),
            project_id: editor.project.id,
            base_revision: editor.revision,
            label: "Test edit".into(),
            operations,
        })
    }

    /// A flow project whose current scene holds a lamp: a group with a red bulb.
    fn lamp_editor() -> (Editor, Uuid, Uuid) {
        let mut p = Project::new("Lamps".into(), "scene-flow-2d").unwrap();
        let mut root = Entity::empty("Lamp", [0.; 3]);
        root.group = true;
        let mut bulb = Entity::sprite("Bulb", [0., 1., 0.], [1.; 3], [1., 0., 0., 1.]);
        bulb.parent = Some(root.id);
        let root_id = root.id;
        p.scene.entities.extend([root, bulb]);
        let mut editor = Editor::new(p).unwrap();
        let prefab = Uuid::new_v4();
        commit(
            &mut editor,
            vec![Edit::CreatePrefab {
                id: prefab,
                name: "Lamp".into(),
                root: root_id,
                max_instances: 0,
            }],
        )
        .unwrap();
        (editor, prefab, root_id)
    }

    fn place(editor: &mut Editor, prefab: Uuid, x: f32) -> Uuid {
        let root_id = Uuid::new_v4();
        commit(
            editor,
            vec![Edit::PlacePrefab {
                prefab,
                root_id,
                transform: mir_engine::Transform {
                    position: [x, 0., 0.],
                    ..Default::default()
                },
                parent: None,
            }],
        )
        .unwrap();
        root_id
    }

    fn bulb_colours(project: &Project) -> Vec<[f32; 4]> {
        std::iter::once(&project.scene)
            .chain(&project.flow.scenes)
            .flat_map(|s| &s.entities)
            .filter(|e| e.prefab.is_some() && e.name == "Bulb")
            .map(|e| e.visual.as_ref().unwrap().color)
            .collect()
    }

    #[test]
    fn applying_an_instance_colour_to_the_source_updates_every_scene_and_undoes_in_one_step() {
        let (mut editor, prefab, _) = lamp_editor();
        place(&mut editor, prefab, 2.);
        // Another scene holds two more instances, one of them overriding the colour.
        let other = editor.project.flow.scenes[0].id;
        let main = editor.project.scene.id;
        commit(&mut editor, vec![Edit::SelectScene { id: other }]).unwrap();
        place(&mut editor, prefab, 0.);
        place(&mut editor, prefab, 4.);
        let custom = editor
            .project
            .scene
            .entities
            .iter()
            .rev()
            .find(|e| e.name == "Bulb")
            .unwrap()
            .clone();
        let mut blue = custom.clone();
        blue.visual.as_mut().unwrap().color = [0., 0., 1., 1.];
        commit(&mut editor, vec![Edit::Update { entity: blue }]).unwrap();
        let overrides = |editor: &Editor, id: Uuid| {
            editor
                .project
                .scene
                .entities
                .iter()
                .find(|e| e.id == id)
                .unwrap()
                .prefab
                .clone()
                .unwrap()
                .overrides
        };
        assert_eq!(overrides(&editor, custom.id), vec!["/visual/color".to_string()]);
        commit(&mut editor, vec![Edit::SelectScene { id: main }]).unwrap();
        let before = editor.project.clone();
        // The artist turns one instance green and applies it to the prefab.
        let mut green = editor
            .project
            .scene
            .entities
            .iter()
            .find(|e| e.name == "Bulb")
            .unwrap()
            .clone();
        green.visual.as_mut().unwrap().color = [0., 1., 0., 1.];
        commit(
            &mut editor,
            vec![
                Edit::Update {
                    entity: green.clone(),
                },
                Edit::ApplyPrefabOverrides {
                    entity: green.id,
                    pointers: vec!["/visual/color".into()],
                },
            ],
        )
        .unwrap();
        let mut colours = bulb_colours(&editor.project);
        colours.sort_by(|a, b| a.partial_cmp(b).unwrap());
        assert_eq!(
            colours,
            vec![[0., 0., 1., 1.], [0., 1., 0., 1.], [0., 1., 0., 1.], [0., 1., 0., 1.]]
        );
        assert_eq!(
            editor.project.prefabs[&prefab].entities[1].visual.as_ref().unwrap().color,
            [0., 1., 0., 1.]
        );
        editor.undo(editor.revision).unwrap();
        assert_eq!(editor.project, before);
    }

    #[test]
    fn prefab_joint_targets_follow_their_instance_through_relink_delete_and_undo() {
        use mir_engine::{Body, BodyKind, Joint2D, JointKind, PhysicsVersion};
        let mut project = Project::new("Pendulum".into(), "empty").unwrap();
        project.settings.physics.version = PhysicsVersion::V2;
        let mut group = Entity::empty("Pendulum", [0.; 3]);
        group.group = true;
        let root = group.id;
        let body = |name: &str, x: f32, kind| {
            let mut entity = Entity::sprite(name, [x, 0., 0.], [1.; 3], [1.; 4]);
            entity.parent = Some(root);
            entity.body = Some(Body {
                kind,
                ..Default::default()
            });
            entity
        };
        let left = body("Left", -1., BodyKind::Static);
        let right = body("Right", 1., BodyKind::Static);
        let mut bob = body("Bob", 0., BodyKind::Dynamic);
        bob.joint = Some(Joint2D::new(JointKind::Revolute, left.id));
        project.scene.entities.extend([group, left, right, bob]);
        let mut editor = Editor::new(project).unwrap();
        let prefab = Uuid::new_v4();
        commit(
            &mut editor,
            vec![Edit::CreatePrefab {
                id: prefab,
                name: "Pendulum".into(),
                root,
                max_instances: 0,
            }],
        )
        .unwrap();
        let copy = place(&mut editor, prefab, 5.);
        let child = |ed: &Editor, parent, name: &str| {
            ed.project
                .scene
                .entities
                .iter()
                .find(|e| e.parent == Some(parent) && e.name == name)
                .unwrap()
                .clone()
        };
        let target = |ed: &Editor, parent| child(ed, parent, "Bob").joint.map(|j| j.target);
        for parent in [root, copy] {
            assert_eq!(
                target(&editor, parent),
                Some(child(&editor, parent, "Left").id)
            );
        }

        // The override holds an instance ID. Applying it to the source must translate
        // it back to the source ID, then to the matching right pin in each instance.
        let mut bob = child(&editor, copy, "Bob");
        let right = child(&editor, copy, "Right").id;
        bob.joint.as_mut().unwrap().target = right;
        let entity = bob.id;
        commit(
            &mut editor,
            vec![
                Edit::Update { entity: bob },
                Edit::ApplyPrefabOverrides {
                    entity,
                    pointers: vec![],
                },
            ],
        )
        .unwrap();
        for parent in [root, copy] {
            assert_eq!(
                target(&editor, parent),
                Some(child(&editor, parent, "Right").id)
            );
        }
        // Delete an external pin that only the copy uses, then resync the prefab.
        let mut pin = body("External", 8., BodyKind::Static);
        pin.parent = None;
        let id = pin.id;
        let mut bob = child(&editor, copy, "Bob");
        bob.joint.as_mut().unwrap().target = id;
        commit(
            &mut editor,
            vec![Edit::Create { entity: pin }, Edit::Update { entity: bob }],
        )
        .unwrap();
        let before = editor.project.clone();
        let source = editor.project.prefabs[&prefab].clone();
        commit(
            &mut editor,
            vec![Edit::Delete { id }, Edit::SetPrefab { prefab: source }],
        )
        .unwrap();
        assert_eq!(target(&editor, copy), None);
        assert_eq!(
            target(&editor, root),
            Some(child(&editor, root, "Right").id)
        );
        editor.undo(editor.revision).unwrap();
        assert_eq!(editor.project, before);
    }

    #[test]
    fn linked_nodes_delete_only_with_their_instance_and_unlink_frees_them() {
        let (mut editor, prefab, root) = lamp_editor();
        let bulb = editor.project.scene.entities.iter().find(|e| e.name == "Bulb").unwrap().id;
        let count = editor.project.scene.entities.len();
        let error = commit(&mut editor, vec![Edit::Delete { id: bulb }]).unwrap_err();
        assert!(error.contains("unlink the instance first"), "{error}");
        let error = commit(
            &mut editor,
            vec![Edit::Group {
                id: Uuid::new_v4(),
                members: BTreeSet::from([bulb]),
            }],
        )
        .unwrap_err();
        assert!(error.contains("unlink"), "{error}");
        // Detaching an inner node or moving it under another parent is refused too.
        let error = commit(
            &mut editor,
            vec![Edit::Detach {
                members: BTreeSet::from([bulb]),
            }],
        )
        .unwrap_err();
        assert!(error.contains("unlink"), "{error}");
        let mut moved = editor.project.scene.entities.iter().find(|e| e.id == bulb).unwrap().clone();
        moved.parent = None;
        let error = commit(&mut editor, vec![Edit::Update { entity: moved }]).unwrap_err();
        assert!(error.contains("unlink"), "{error}");
        let placed = place(&mut editor, prefab, 3.);
        commit(&mut editor, vec![Edit::Delete { id: placed }]).unwrap();
        assert_eq!(editor.project.scene.entities.len(), count);
        commit(&mut editor, vec![Edit::UnlinkPrefabInstance { entity: bulb }]).unwrap();
        assert!(editor.project.scene.entities.iter().all(|e| e.prefab.is_none()));
        commit(&mut editor, vec![Edit::Delete { id: bulb }]).unwrap();
        assert!(editor.project.scene.entities.iter().all(|e| e.id != bulb));
        assert!(editor.project.scene.entities.iter().any(|e| e.id == root));
    }

    #[test]
    fn applying_or_reverting_a_field_the_instance_does_not_override_is_refused() {
        let (mut editor, prefab, _) = lamp_editor();
        let placed = place(&mut editor, prefab, 1.);
        let mut bulb = editor
            .project
            .scene
            .entities
            .iter()
            .find(|e| e.parent == Some(placed))
            .unwrap()
            .clone();
        bulb.visual.as_mut().unwrap().color = [1.; 4];
        commit(&mut editor, vec![Edit::Update { entity: bulb.clone() }]).unwrap();
        let before = (editor.project.clone(), editor.revision);
        for edit in [
            Edit::ApplyPrefabOverrides { entity: bulb.id, pointers: vec!["/nope".into()] },
            Edit::RevertPrefabOverrides {
                entity: bulb.id,
                pointers: vec!["/visual/color".into(), "/nope".into()],
            },
        ] {
            let error = commit(&mut editor, vec![edit]).unwrap_err();
            assert!(error.contains("Not overridden on this entity: /nope"), "{error}");
            assert!(error.contains("[/visual/color]"), "{error}");
            assert_eq!((editor.project.clone(), editor.revision), before);
        }
    }

    #[test]
    fn revert_set_and_delete_prefab_round_trip() {
        let (mut editor, prefab, _) = lamp_editor();
        let placed = place(&mut editor, prefab, 1.);
        let bulb = editor
            .project
            .scene
            .entities
            .iter()
            .find(|e| e.parent == Some(placed))
            .unwrap()
            .clone();
        let mut changed = bulb.clone();
        changed.name = "Bright".into();
        changed.visual.as_mut().unwrap().color = [1.; 4];
        commit(&mut editor, vec![Edit::Update { entity: changed }]).unwrap();
        commit(
            &mut editor,
            vec![Edit::RevertPrefabOverrides {
                entity: bulb.id,
                pointers: vec!["/name".into()],
            }],
        )
        .unwrap();
        let now = editor.project.scene.entities.iter().find(|e| e.id == bulb.id).unwrap();
        assert_eq!(now.name, "Bulb");
        assert_eq!(now.prefab.as_ref().unwrap().overrides, vec!["/visual/color".to_string()]);
        commit(
            &mut editor,
            vec![Edit::RevertPrefabOverrides {
                entity: bulb.id,
                pointers: vec![],
            }],
        )
        .unwrap();
        assert_eq!(bulb_colours(&editor.project), vec![[1., 0., 0., 1.]; 2]);
        let mut source = editor.project.prefabs[&prefab].clone();
        source.name = "Street lamp".into();
        source.max_instances = 3;
        commit(&mut editor, vec![Edit::SetPrefab { prefab: source }]).unwrap();
        assert_eq!(editor.project.prefabs[&prefab].max_instances, 3);
        commit(&mut editor, vec![Edit::DeletePrefab { id: prefab }]).unwrap();
        assert!(editor.project.prefabs.is_empty());
        assert!(editor.project.scene.entities.iter().all(|e| e.prefab.is_none()));
        editor.undo(editor.revision).unwrap();
        assert!(editor.project.prefabs.contains_key(&prefab));
    }

    #[test]
    fn placing_twice_with_one_root_id_is_refused_and_repeating_a_request_is_idempotent() {
        let (mut editor, prefab, _) = lamp_editor();
        let tx = Transaction {
            request_id: Uuid::new_v4(),
            project_id: editor.project.id,
            base_revision: editor.revision,
            label: "Place".into(),
            operations: vec![Edit::PlacePrefab {
                prefab,
                root_id: Uuid::from_u128(9),
                transform: Default::default(),
                parent: None,
            }],
        };
        editor.apply(&tx).unwrap();
        let after = editor.project.clone();
        editor.apply(&tx).unwrap();
        assert_eq!(editor.project, after);
        let mut again = tx.clone();
        again.request_id = Uuid::new_v4();
        again.base_revision = editor.revision;
        assert!(editor.apply(&again).is_err());
    }

    #[test]
    fn deleting_a_prefab_a_rule_spawns_is_refused() {
        let (mut editor, prefab, _) = lamp_editor();
        let mut source = editor.project.prefabs[&prefab].clone();
        source.max_instances = 2;
        commit(&mut editor, vec![Edit::SetPrefab { prefab: source }]).unwrap();
        let scene = editor.project.scene.id;
        let rule = mir_engine::direction::Sequence {
            id: Uuid::new_v4(),
            name: "Spawner".into(),
            trigger: mir_engine::direction::Trigger::SceneStarted,
            repeat: false,
            condition: None,
            cues: vec![mir_engine::direction::Cue {
                id: Uuid::new_v4(),
                tick: 0,
                action: mir_engine::direction::Action::Gameplay {
                    command: mir_engine::gameplay::Command::SpawnPrefab {
                        prefab,
                        anchor: None,
                        offset: [0.; 2],
                        rotation: 0.,
                        velocity: [0.; 2],
                    },
                },
            }],
            timing_constraints: Vec::new(),
            clock: Default::default(),
        };
        commit(
            &mut editor,
            vec![Edit::SetSequences {
                scene,
                sequences: vec![rule],
            }],
        )
        .unwrap();
        let error = commit(&mut editor, vec![Edit::DeletePrefab { id: prefab }]).unwrap_err();
        assert!(error.contains("Spawner"), "{error}");
    }

    #[test]
    fn set_physics_version_clears_rapier_flags_undoes_in_one_step_and_guards_settings() {
        use mir_engine::{Body, BodyKind, PhysicsVersion};
        let mut project = Project::new("Physics".into(), "scene-flow-2d").unwrap();
        project.scene.rapier_props = true;
        project.flow.scenes[0].rapier_player_push = true;
        let mut editor = Editor::new(project).unwrap();
        let original = editor.project.clone();
        let mut settings = editor.project.settings.clone();
        settings.physics.version = PhysicsVersion::V2;
        let error = commit(&mut editor, vec![Edit::UpdateSettings { settings }]).unwrap_err();
        assert!(error.contains("set_physics_version"), "{error}");
        commit(
            &mut editor,
            vec![Edit::SetPhysicsVersion {
                version: PhysicsVersion::V2,
            }],
        )
        .unwrap();
        assert_eq!(editor.project.settings.physics.version, PhysicsVersion::V2);
        assert!(
            editor
                .project
                .scenes()
                .all(|scene| !scene.rapier_props && !scene.rapier_player_push)
        );
        // Settings updates that keep the version still apply.
        let mut settings = editor.project.settings.clone();
        settings.game_title = "Physics".into();
        commit(&mut editor, vec![Edit::UpdateSettings { settings }]).unwrap();
        editor.undo(editor.revision).unwrap();
        editor.undo(editor.revision).unwrap();
        assert_eq!(editor.project, original);
        editor.redo(editor.revision).unwrap();
        // A static body in a spawnable prefab needs v2, so the way back is refused.
        let mut wall = Entity::sprite("Wall", [0.; 3], [1.; 3], [1.; 4]);
        wall.body = Some(Body {
            kind: BodyKind::Static,
            ..Default::default()
        });
        let root = wall.id;
        let prefab = Uuid::new_v4();
        commit(
            &mut editor,
            vec![
                Edit::Create { entity: wall },
                Edit::CreatePrefab {
                    id: prefab,
                    name: "Wall".into(),
                    root,
                    max_instances: 2,
                },
            ],
        )
        .unwrap();
        let before = editor.project.clone();
        let error = commit(
            &mut editor,
            vec![Edit::SetPhysicsVersion {
                version: PhysicsVersion::V1,
            }],
        )
        .unwrap_err();
        assert!(error.contains("requires physics v2"), "{error}");
        assert_eq!(editor.project, before);
    }

    #[test]
    fn persist_and_additive_declarations_undo_in_one_step_and_bad_ones_roll_back() {
        let mut editor =
            Editor::new(Project::new("Scenes".into(), "scene-flow-2d").unwrap()).unwrap();
        let original = editor.project.clone();
        let mut hero = Entity::sprite("Hero", [0.; 3], [1.; 3], [1.; 4]);
        hero.gameplay.persist = true;
        let hero_id = hero.id;
        commit(&mut editor, vec![Edit::Create { entity: hero }]).unwrap();
        let created = editor.project.clone();
        assert!(
            editor
                .project
                .scene
                .entities
                .iter()
                .any(|e| e.id == hero_id && e.gameplay.persist)
        );
        // A persistent entity under a parent is refused, and nothing changes.
        let mut child = Entity::empty("Part", [0.; 3]);
        child.parent = Some(hero_id);
        child.gameplay.persist = true;
        let error = commit(&mut editor, vec![Edit::Create { entity: child }]).unwrap_err();
        assert!(error.contains("only a scene root"), "{error}");
        assert_eq!(editor.project, created);
        // An additive declaration is one Undo step.
        let mut overlay = Project::new("Overlay".into(), "empty").unwrap().scene;
        overlay.name = "Overlay".into();
        let other = overlay.id;
        let mut graph = editor.project.flow.clone();
        graph.scenes.push(overlay);
        graph.additive.push(mir_engine::authoring::AdditiveSet {
            base: editor.project.scene.id,
            scenes: vec![other],
        });
        commit(&mut editor, vec![Edit::SceneGraph { graph }]).unwrap();
        assert_eq!(editor.project.flow.additive.len(), 1);
        editor.undo(editor.revision).unwrap();
        assert_eq!(editor.project, created);
        editor.undo(editor.revision).unwrap();
        assert_eq!(editor.project, original);
        // A scene declared additive on itself is refused.
        let mut graph = editor.project.flow.clone();
        graph.additive.push(mir_engine::authoring::AdditiveSet {
            base: editor.project.scene.id,
            scenes: vec![editor.project.scene.id],
        });
        assert!(commit(&mut editor, vec![Edit::SceneGraph { graph }]).is_err());
        assert_eq!(editor.project, original);
    }
}
