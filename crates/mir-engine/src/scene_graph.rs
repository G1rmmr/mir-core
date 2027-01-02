//! Scene sessions: persistent entities, additively opened scenes and the capacity of each
//! scene world.
//!
//! A play session moves between scene worlds. A root entity marked
//! [`EntitySettings::persist`](crate::gameplay::EntitySettings::persist) leaves its world with
//! its whole subtree at a replacing scene change and enters the next world with its values.
//! Another scene may author the same persistent subtree (a *singleton copy*, so play can
//! start from any scene); the carried entity then takes the place of that copy. Scenes that
//! do not author it reserve rows for it, so every world has room for every persistent
//! subtree of the project.
//!
//! A [`SceneGraph::additive`](crate::authoring::SceneGraph::additive) set lists the scenes
//! that may be open on top of a base scene. Any subset may be open at once, so the base
//! world reserves rows for all of them. Persistent nodes and the entities of additive
//! scenes enter worlds through reserved rows, like spawned prefab instances. These scene
//! rows also support authored cameras, UI controls and lights.
mod capacity;
pub use capacity::{PoolPlan, ScenePools};
use crate::{Project, Scene};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Most scenes one base scene may open additively.
pub const MAX_ADDITIVE_SCENES: usize = 8;

/// One persistent subtree of the project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PersistSet {
    /// ID of the root entity.
    pub root: Uuid,
    /// First scene, in [`Project::scenes`] order, that authors the subtree; its copy is the
    /// template of the reserved rows.
    pub home: Uuid,
    /// IDs of the subtree's entities in the home scene's document order.
    pub ids: Vec<Uuid>,
}

/// The rows one scene world reserves, in storage order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorldCapacity {
    /// Entities the scene authors.
    pub authored: usize,
    /// Rows reserved for the instances of spawnable prefabs.
    pub spawn_rows: usize,
    /// Rows reserved for the scenes that may be open additively on this base scene, with
    /// the scene ID of each.
    pub additive: Vec<(Uuid, usize)>,
    /// Rows reserved for the persistent subtrees of the project that the scene does not
    /// author.
    pub persist_rows: usize,
}

impl WorldCapacity {
    /// Rows reserved for additively opened scenes.
    pub fn additive_rows(&self) -> usize {
        self.additive.iter().map(|(_, rows)| rows).sum()
    }

    /// Every storage row of the world.
    pub fn rows(&self) -> usize {
        self.authored + self.spawn_rows + self.additive_rows() + self.persist_rows
    }

    /// Rows the world adds after the authored entities.
    pub fn reserved(&self) -> usize {
        self.rows() - self.authored
    }
}

/// The rows the world of `scene` reserves in `project`.
pub fn world_capacity(project: &Project, scene: &Scene) -> WorldCapacity {
    WorldCapacity {
        authored: scene.entities.len(),
        spawn_rows: project
            .prefabs
            .values()
            .filter(|prefab| prefab.spawnable())
            .map(crate::Prefab::spawn_rows)
            .sum(),
        additive: additive_scenes(project, scene.id)
            .iter()
            .filter_map(|id| project.scenes().find(|s| s.id == *id))
            .map(|s| (s.id, s.entities.len()))
            .collect(),
        persist_rows: persistent_sets(project)
            .iter()
            .filter(|set| !authors(scene, set))
            .map(|set| set.ids.len())
            .sum(),
    }
}

/// Whether `scene` places the persistent subtree `set` itself; validation makes such a copy
/// the whole subtree with the same IDs, so the carried entity takes its rows.
pub(crate) fn authors(scene: &Scene, set: &PersistSet) -> bool {
    scene.entities.iter().any(|entity| entity.id == set.root)
}

/// Scenes that may be open additively on `base`, in declaration order.
pub fn additive_scenes(project: &Project, base: Uuid) -> &[Uuid] {
    project
        .flow
        .additive
        .iter()
        .find(|set| set.base == base)
        .map_or(&[], |set| &set.scenes)
}

/// Resolves an authored ID that may be live in the scene's world.
pub(crate) fn authored_target<'a>(
    project: &'a Project,
    scene: &'a Scene,
    id: Uuid,
) -> Option<&'a crate::Entity> {
    if let Some(entity) = scene.entities.iter().find(|entity| entity.id == id) {
        return Some(entity);
    }
    let additive = additive_scenes(project, scene.id);
    let persistent = persistent_sets(project);
    project.scenes().find_map(|source| {
        let available = additive.contains(&source.id)
            || persistent.iter().any(|set| set.home == source.id && set.ids.contains(&id));
        available.then(|| source.entities.iter().find(|entity| entity.id == id)).flatten()
    })
}

/// Every persistent subtree of the project, sorted by root ID.
pub(crate) fn persistent_sets(project: &Project) -> Vec<PersistSet> {
    let mut sets: BTreeMap<Uuid, PersistSet> = BTreeMap::new();
    for scene in project.scenes() {
        for root in scene
            .entities
            .iter()
            .filter(|e| e.gameplay.persist && e.parent.is_none())
        {
            if sets.contains_key(&root.id) {
                continue;
            }
            sets.insert(
                root.id,
                PersistSet {
                    root: root.id,
                    home: scene.id,
                    ids: subtree(scene, root.id),
                },
            );
        }
    }
    sets.into_values().collect()
}

/// IDs of `root` and its descendants in `scene`, in document order.
fn subtree(scene: &Scene, root: Uuid) -> Vec<Uuid> {
    let parents: BTreeMap<Uuid, Option<Uuid>> =
        scene.entities.iter().map(|e| (e.id, e.parent)).collect();
    let under = |mut id: Uuid| {
        // Validation rejects parent cycles, but stop after the scene's size regardless.
        for _ in 0..=scene.entities.len() {
            if id == root {
                return true;
            }
            match parents.get(&id).copied().flatten() {
                Some(parent) => id = parent,
                None => return false,
            }
        }
        false
    };
    scene
        .entities
        .iter()
        .map(|e| e.id)
        .filter(|&id| under(id))
        .collect()
}

/// Checks persistent entities and additive sets.
pub(crate) fn validate(project: &Project) -> Result<(), String> {
    let sets = persistent_sets(project);
    let mut persistent_ids = BTreeSet::new();
    for scene in project.scenes() {
        for entity in &scene.entities {
            if entity.gameplay.persist && entity.parent.is_some() {
                return Err(format!(
                    "{}: {} is persistent but has a parent; only a scene root may persist, and its subtree persists with it",
                    scene.name, entity.name
                ));
            }
        }
    }
    for set in &sets {
        let home = project
            .scenes()
            .find(|scene| scene.id == set.home)
            .expect("the home scene authors the set");
        let members: BTreeSet<Uuid> = set.ids.iter().copied().collect();
        if let Some(error) = persist_refusal(project, home, set.root) {
            return Err(error);
        }
        for entity in home.entities.iter().filter(|e| members.contains(&e.id)) {
            if entity.gameplay.persist && entity.id != set.root {
                return Err(format!(
                    "{}: {} is persistent inside a persistent subtree",
                    home.name, entity.name
                ));
            }
        }
        for scene in project.scenes() {
            let authored: BTreeSet<Uuid> = scene
                .entities
                .iter()
                .map(|e| e.id)
                .filter(|id| members.contains(id))
                .collect();
            if authored.is_empty() {
                continue;
            }
            let root = scene.entities.iter().find(|e| e.id == set.root);
            let singleton = root.is_some_and(|root| root.gameplay.persist && root.parent.is_none())
                && subtree(scene, set.root) == set.ids;
            if !singleton {
                return Err(format!(
                    "{}: persistent entity IDs of {} are reused; another scene may only place the same persistent subtree with the same IDs",
                    scene.name, set.root
                ));
            }
        }
        persistent_ids.extend(set.ids.iter().copied());
    }
    validate_additive(project, &persistent_ids)?;
    for scene in project.scenes() {
        // The base's additive and persistent camera rows can all be active together.
        // Deduplicate persistent IDs, and reserve one slot for a possible legacy primary.
        let additive = additive_scenes(project, scene.id);
        let mut explicit = BTreeSet::new();
        let mut nonexplicit = false;
        for source in project.scenes() {
            for entity in &source.entities {
                if source.id != scene.id && !additive.contains(&source.id)
                    && !persistent_ids.contains(&entity.id)
                {
                    continue;
                }
                if let Some(camera) = entity.camera {
                    if camera.framing.viewport.is_some() { explicit.insert(entity.id); }
                    else { nonexplicit = true; }
                }
            }
        }
        let explicit_primary = scene.game_camera().is_some_and(|(_, camera)| {
            camera.primary && camera.framing.viewport.is_some()
        });
        if explicit.len() + usize::from(nonexplicit && !explicit_primary)
            > crate::camera::MAX_SCREEN_CAMERAS
        {
            return Err(format!("{}: additive and persistent cameras exceed four simultaneous viewports", scene.name));
        }
        let capacity = world_capacity(project, scene);
        if capacity.additive_rows() + capacity.persist_rows == 0 {
            // `prefab::validate` checks worlds that reserve only spawn rows.
            continue;
        }
        let pooled = crate::gameplay::validate_scene(scene, project.settings.max_entities)?;
        if capacity.rows() + pooled > project.settings.max_entities {
            return Err(format!(
                "{}: {} authored, {pooled} pooled, {} spawn, {} additive and {} persistent rows exceed the entity budget of {}",
                scene.name,
                capacity.authored,
                capacity.spawn_rows,
                capacity.additive_rows(),
                capacity.persist_rows,
                project.settings.max_entities
            ));
        }
    }
    Ok(())
}

/// Why entity `root` of `scene` may not be marked persistent: it is not a scene root, or a
/// node of its subtree holds content a reserved row cannot hold, or a dynamic body while a
/// scene simulates props with Rapier under physics v1. `None` when it may. Editors use it to offer the flag
/// only where validation accepts it.
pub fn persist_refusal(project: &Project, scene: &Scene, root: Uuid) -> Option<String> {
    let entity = scene.entities.iter().find(|e| e.id == root)?;
    if entity.parent.is_some() {
        return Some(format!(
            "{}: {} is persistent but has a parent; only a scene root may persist, and its subtree persists with it",
            scene.name, entity.name
        ));
    }
    // Physics v2 carries a persistent body's Rapier state between worlds; v1 props cannot.
    let rapier = project.settings.physics.version == crate::PhysicsVersion::V1
        && project.scenes().any(|scene| scene.rapier_props);
    let members: BTreeSet<Uuid> = subtree(scene, root).into_iter().collect();
    if let Some(owner) = scene.entities.iter().find(|entity| {
        entity.joint.is_some_and(|joint| members.contains(&joint.target))
    }) {
        return Some(format!(
            "{}: mir.joint on {} cannot target a persistent body",
            scene.name, owner.name
        ));
    }
    for entity in scene.entities.iter().filter(|e| members.contains(&e.id)) {
        if let Some(content) = crate::prefab::unspawnable_content(entity, project.settings.physics.version, true) {
            return Some(format!(
                "{}: persistent entity {} has {content}, which cannot move between scene worlds",
                scene.name, entity.name
            ));
        }
        if rapier
            && entity
                .body
                .as_ref()
                .is_some_and(|body| body.kind == crate::BodyKind::Dynamic)
        {
            return Some(format!(
                "{}: persistent entity {} has a dynamic body, which cannot move between scene worlds that simulate props with Rapier",
                scene.name, entity.name
            ));
        }
    }
    None
}

/// Why `scene` may not be opened additively on any base, whatever the IDs of the base: rules,
/// logic graphs, tiles, outgoing links, persistent entities or content a reserved row cannot
/// hold. `None` when it may. Editors use it to offer only scenes validation accepts.
pub fn additive_refusal(project: &Project, scene: &Scene) -> Option<String> {
    if !scene.sequences.is_empty()
        || !scene.logic_graphs.is_empty()
        || !scene.tiles.is_empty()
        || project.flow.links.iter().any(|link| link.from == scene.id)
    {
        return Some(format!(
            "{}: a scene opened additively may not have rules, logic graphs, tiles or outgoing scene links",
            scene.name
        ));
    }
    for entity in &scene.entities {
        if entity.gameplay.persist {
            return Some(format!(
                "{}: a scene opened additively may not hold persistent entities ({})",
                scene.name, entity.name
            ));
        }
        if let Some(content) = crate::prefab::unspawnable_content(entity, project.settings.physics.version, true) {
            return Some(format!(
                "{}: {} has {content}, which a scene opened additively may not hold",
                scene.name, entity.name
            ));
        }
    }
    None
}

fn validate_additive(project: &Project, persistent: &BTreeSet<Uuid>) -> Result<(), String> {
    let mut bases = BTreeSet::new();
    for set in &project.flow.additive {
        let base = project
            .scenes()
            .find(|scene| scene.id == set.base)
            .ok_or("An additive set names a base scene the project does not have")?;
        if !bases.insert(set.base) {
            return Err(format!(
                "{}: more than one additive set for one base scene",
                base.name
            ));
        }
        let distinct: BTreeSet<Uuid> = set.scenes.iter().copied().collect();
        if set.scenes.is_empty()
            || set.scenes.len() > MAX_ADDITIVE_SCENES
            || distinct.len() != set.scenes.len()
            || distinct.contains(&set.base)
        {
            return Err(format!(
                "{}: an additive set lists 1 to {MAX_ADDITIVE_SCENES} distinct scenes other than its base",
                base.name
            ));
        }
        let mut ids: BTreeSet<Uuid> = base.entities.iter().map(|e| e.id).collect();
        ids.extend(persistent.iter().copied());
        for id in &set.scenes {
            let scene = project
                .scenes()
                .find(|scene| scene.id == *id)
                .ok_or("An additive set names a scene the project does not have")?;
            if let Some(error) = additive_refusal(project, scene) {
                return Err(error);
            }
            for entity in &scene.entities {
                if !ids.insert(entity.id) {
                    return Err(format!(
                        "{}: entity {} reuses an ID of base scene {}, another additive scene or a persistent entity",
                        scene.name, entity.name, base.name
                    ));
                }
            }
        }
    }
    Ok(())
}
