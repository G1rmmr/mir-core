//! Prefabs: reusable entity subtrees stored as project assets, linked scene instances, and
//! the capacity a prefab declares for runtime spawning.
//!
//! A [`Prefab`] keeps its nodes root first with the IDs they had when captured. A scene
//! instance is stored fully materialised: its entities are ordinary scene entities, each
//! with a [`PrefabLink`] naming the prefab, the source node and the JSON pointers the
//! instance overrides. The runtime, game packages and the game ID never resolve links; the
//! editor keeps instances in sync with [`resync`] inside the transaction that changes the
//! source, so one transaction is one Undo step.
//!
//! A prefab's entities may themselves be instances of other prefabs. [`resync`] updates
//! those nested instances first. A scene instance carries only the link to its outermost
//! prefab, and its overrides are relative to that prefab.
//!
//! A prefab with `max_instances > 0` can also be spawned while the game runs (see the
//! runtime's spawn commands). Its nodes may then hold only plain content (sprites, moving
//! bodies, static bodies in physics v2, components, animation, entity scripts; no players, cameras, UI or
//! other scene-wide behaviour), and the world reserves `max_instances` copies of every node,
//! including one script instance per scripted node (at most [`MAX_SPAWN_SCRIPTS`]).
use crate::{ComponentDefinition, Entity, Project, Scene, Transform};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Most instances one prefab may declare for runtime spawning.
pub const MAX_PREFAB_INSTANCES: u16 = 1024;
/// Most entity rows a project reserves for spawning: the sum of `max_instances` times the
/// node count over its prefabs.
pub const MAX_SPAWN_ROWS: usize = 4096;
/// Most script instances a project reserves for spawning: scripted nodes times
/// `max_instances`, summed over its prefabs.
pub const MAX_SPAWN_SCRIPTS: usize = 512;
/// Most nodes in one prefab.
pub const MAX_PREFAB_NODES: usize = 256;
/// Deepest chain of prefabs nested inside one another, the outermost included.
pub const MAX_PREFAB_DEPTH: usize = 8;
/// Longest prefab name, in characters.
pub const MAX_PREFAB_NAME_CHARS: usize = 64;

/// A reusable entity subtree with a persistent ID.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Prefab {
    /// Persistent ID; the key of the project's `prefabs` map.
    pub id: Uuid,
    /// Display name: 1 to 64 characters, unique in the project.
    pub name: String,
    /// Instances the world reserves for runtime spawning, 0 to [`MAX_PREFAB_INSTANCES`].
    /// 0 means the prefab is only placed in scenes.
    pub max_instances: u16,
    /// Nodes, root first. The root has no parent; every other node's parent is an earlier
    /// node. Node IDs are unique within the prefab.
    pub entities: Vec<Entity>,
}

/// Link from a scene entity to the prefab node it was placed from.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PrefabLink {
    /// Prefab the instance belongs to.
    pub prefab: Uuid,
    /// ID of the source node in the prefab.
    pub node: Uuid,
    /// JSON pointers into [`Entity::flat_document`] whose values this instance keeps
    /// instead of the source's; sorted and unique.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overrides: Vec<String>,
}

impl Prefab {
    /// Whether the prefab declares runtime spawn capacity.
    pub fn spawnable(&self) -> bool {
        self.max_instances > 0
    }

    /// Encodes the prefab as a project prefab file, a `.mircomposition` file with `id`,
    /// `name` and `max_instances`.
    pub fn to_file(&self) -> Result<Vec<u8>, String> {
        serde_json::to_vec_pretty(&crate::composition::File {
            version: crate::composition::FILE_VERSION,
            id: Some(self.id),
            name: Some(self.name.clone()),
            max_instances: Some(self.max_instances),
            entities: self.entities.clone(),
        })
        .map_err(|e| e.to_string())
    }

    /// Decodes a project prefab file. A loose composition file without `id`, `name` and
    /// `max_instances` is refused.
    pub fn from_file(bytes: &[u8]) -> Result<Self, String> {
        let file = crate::composition::read_file(bytes)?;
        let (Some(id), Some(name), Some(max_instances)) = (file.id, file.name, file.max_instances)
        else {
            return Err(
                "This composition file has no prefab id, name and max_instances; place it as a loose composition"
                    .into(),
            );
        };
        Ok(Self {
            id,
            name,
            max_instances,
            entities: file.entities,
        })
    }

    /// Entity rows the world reserves for spawning this prefab.
    pub fn spawn_rows(&self) -> usize {
        usize::from(self.max_instances) * self.entities.len()
    }
}

pub(crate) fn skip_prefabs(prefabs: &BTreeMap<Uuid, Prefab>) -> bool {
    if crate::scene::in_fingerprint_layout() {
        !prefabs.values().any(Prefab::spawnable)
    } else {
        prefabs.is_empty()
    }
}

/// Saves every prefab in project files; the game ID layout keeps only spawnable prefabs,
/// whose entities serialize without links.
pub(crate) fn serialize_prefabs<S: serde::Serializer>(
    prefabs: &BTreeMap<Uuid, Prefab>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use serde::ser::SerializeMap;
    let fingerprint = crate::scene::in_fingerprint_layout();
    let kept = prefabs
        .values()
        .filter(|prefab| !fingerprint || prefab.spawnable());
    let mut map = serializer.serialize_map(None)?;
    for prefab in kept {
        map.serialize_entry(&prefab.id, prefab)?;
    }
    map.end()
}

/// Copies the subtree rooted at `root` as a standalone composition with the root first and
/// its parent cleared. Fails if the root is missing, the hierarchy repeats an entity, or a
/// node's standard reference points outside the subtree. Custom `entity` fields that point
/// outside are kept here and cleared when the composition is placed.
pub fn capture(
    scene: &Scene,
    root: Uuid,
    definitions: &BTreeMap<String, ComponentDefinition>,
) -> Result<Vec<Entity>, String> {
    let mut nodes: Vec<_> = crate::composition::subtree(scene, root)?
        .into_iter()
        .cloned()
        .collect();
    nodes[0].parent = None;
    // Fail at authoring time if an instance could not stand alone in another scene.
    crate::composition::instantiate(nodes.clone(), nodes[0].transform.position, definitions)?;
    Ok(nodes)
}

/// ID of a node placed from prefab node `node` in the instance whose root has ID
/// `instance`: SHA-256 of both IDs, truncated to a version 8 UUID. Placing and re-syncing
/// an instance therefore always gives a node the same ID.
pub fn derive_id(instance: Uuid, node: Uuid) -> Uuid {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(b"mir.prefab.node.v1");
    hash.update(instance.as_bytes());
    hash.update(node.as_bytes());
    let digest = hash.finalize();
    let mut bytes: [u8; 16] = digest[..16].try_into().expect("SHA-256 has 32 bytes");
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

/// Root node ID of `prefab`, if it has nodes.
fn root_node(prefab: &Prefab) -> Option<Uuid> {
    prefab.entities.first().map(|e| e.id)
}

/// The nearest ancestor-or-self of `entity` in `entities` whose link names the root node of
/// the same prefab: the root of the instance `entity` belongs to.
pub fn instance_root(
    entities: &[Entity],
    prefabs: &BTreeMap<Uuid, Prefab>,
    entity: Uuid,
) -> Option<Uuid> {
    let by_id: BTreeMap<Uuid, &Entity> = entities.iter().map(|e| (e.id, e)).collect();
    instance_root_in(&by_id, prefabs, entity)
}

fn instance_root_in(
    by_id: &BTreeMap<Uuid, &Entity>,
    prefabs: &BTreeMap<Uuid, Prefab>,
    entity: Uuid,
) -> Option<Uuid> {
    let start = by_id.get(&entity)?;
    let prefab = start.prefab.as_ref()?.prefab;
    let root = root_node(prefabs.get(&prefab)?)?;
    let mut current = *start;
    for _ in 0..=by_id.len() {
        let link = current.prefab.as_ref()?;
        if link.prefab != prefab {
            return None;
        }
        if link.node == root {
            return Some(current.id);
        }
        current = by_id.get(&current.parent?)?;
    }
    None
}

/// Copies `prefab` as a new instance whose root has ID `root_id`, transform `transform` and
/// parent `parent`. Other nodes get [`derive_id`] IDs, so the same `root_id` always gives
/// the same entities. Every node is linked to its source node with no overrides; links the
/// prefab's nodes carry to nested prefabs are replaced by the link to `prefab`.
pub fn materialize(
    prefab: &Prefab,
    root_id: Uuid,
    transform: Transform,
    parent: Option<Uuid>,
    definitions: &BTreeMap<String, ComponentDefinition>,
) -> Result<Vec<Entity>, String> {
    let root = root_node(prefab).ok_or("A prefab needs at least one node")?;
    let ids: BTreeMap<Uuid, Uuid> = prefab
        .entities
        .iter()
        .map(|e| {
            let id = if e.id == root {
                root_id
            } else {
                derive_id(root_id, e.id)
            };
            (e.id, id)
        })
        .collect();
    if ids.len() != prefab.entities.len() {
        return Err(format!("Prefab {} repeats a node ID", prefab.name));
    }
    let mut nodes = prefab.entities.clone();
    crate::composition::remap_nodes(&mut nodes, &|id| ids.get(&id).copied(), definitions)?;
    for (node, source) in nodes.iter_mut().zip(&prefab.entities) {
        node.prefab = Some(PrefabLink {
            prefab: prefab.id,
            node: source.id,
            overrides: Vec::new(),
        });
    }
    nodes[0].transform = transform;
    nodes[0].parent = parent;
    Ok(nodes)
}

fn escape(key: &str) -> String {
    key.replace('~', "~0").replace('/', "~1")
}

fn unescape(token: &str) -> String {
    token.replace("~1", "/").replace("~0", "~")
}

fn diff(instance: &Value, source: &Value, path: &mut String, out: &mut Vec<String>) {
    match (instance, source) {
        (Value::Object(a), Value::Object(b)) => {
            let keys: BTreeSet<&String> = a.keys().chain(b.keys()).collect();
            for key in keys {
                let len = path.len();
                path.push('/');
                path.push_str(&escape(key));
                match (a.get(key), b.get(key)) {
                    (Some(x), Some(y)) => diff(x, y, path, out),
                    _ => out.push(path.clone()),
                }
                path.truncate(len);
            }
        }
        _ if !same_value(instance, source) => out.push(path.clone()),
        _ => {}
    }
}

/// Whether two leaf values are equal, with numbers compared by value so that `1` and `1.0`
/// (spellings an unparsed edit may still hold) are not reported as an override.
fn same_value(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x == y || x.as_f64() == y.as_f64(),
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(x, y)| same_value(x, y))
        }
        _ => a == b,
    }
}

/// Pointers an instance never overrides: identity, hierarchy and the link itself. The
/// root's transform is the instance's placement and is not an override either.
fn excluded(pointer: &str, root: bool) -> bool {
    let first = pointer.split('/').nth(1).unwrap_or_default();
    matches!(first, "id" | "parent" | "prefab") || (root && first == "transform")
}

/// Leaf differences between the flat documents of an instance node and its source node:
/// objects recurse, arrays and other values compare whole. `/id`, `/parent`, `/prefab` and,
/// for the instance root, `/transform` are never reported. The result is sorted and unique.
pub fn overrides(instance_flat: &Value, source_flat: &Value, root: bool) -> Vec<String> {
    let mut out = Vec::new();
    diff(instance_flat, source_flat, &mut String::new(), &mut out);
    out.retain(|pointer| !excluded(pointer, root));
    out.sort();
    out.dedup();
    out
}

/// Sets `value` at `pointer`, creating missing objects on the way.
fn set_pointer(document: &mut Value, pointer: &str, value: Value) {
    let mut current = document;
    let tokens: Vec<String> = pointer.split('/').skip(1).map(unescape).collect();
    let Some((last, parents)) = tokens.split_last() else {
        *current = value;
        return;
    };
    for token in parents {
        if !current.is_object() {
            *current = Value::Object(Default::default());
        }
        current = current
            .as_object_mut()
            .expect("made an object")
            .entry(token.clone())
            .or_insert_with(|| Value::Object(Default::default()));
    }
    if !current.is_object() {
        *current = Value::Object(Default::default());
    }
    current
        .as_object_mut()
        .expect("made an object")
        .insert(last.clone(), value);
}

/// Removes the value at `pointer`, if it exists.
fn remove_pointer(document: &mut Value, pointer: &str) {
    let Some((parent, last)) = pointer.rsplit_once('/') else {
        return;
    };
    let target = if parent.is_empty() {
        Some(document)
    } else {
        document.pointer_mut(parent)
    };
    if let Some(Value::Object(object)) = target {
        object.remove(&unescape(last));
    }
}

/// The value of `source` with the `pointers` of `instance` laid over it: a pointer the
/// instance has takes its value, one it lacks removes the source's value.
fn overlay(source: &Value, instance: &Value, pointers: &[String]) -> Value {
    let mut document = source.clone();
    for pointer in pointers {
        match instance.pointer(pointer) {
            Some(value) => set_pointer(&mut document, pointer, value.clone()),
            None => remove_pointer(&mut document, pointer),
        }
    }
    document
}

/// The value at `pointer` in `document`, or `None`.
pub fn value_at<'a>(document: &'a Value, pointer: &str) -> Option<&'a Value> {
    document.pointer(pointer)
}

/// Copies the values `instance_flat` has at `pointers` into `source_flat` (removing those it
/// lacks), as applying an instance's overrides to its source does.
pub fn apply_values(source_flat: &mut Value, instance_flat: &Value, pointers: &[String]) {
    *source_flat = overlay(source_flat, instance_flat, pointers);
}

/// Members of one instance of a prefab in an entity list.
struct InstanceMembers {
    root: Uuid,
    /// Source node to list index.
    by_node: BTreeMap<Uuid, usize>,
    /// List indices of members whose source node no longer exists.
    orphans: Vec<usize>,
    last: usize,
}

fn instances_of(
    entities: &[Entity],
    prefabs: &BTreeMap<Uuid, Prefab>,
    prefab: &Prefab,
) -> Vec<InstanceMembers> {
    let by_id: BTreeMap<Uuid, &Entity> = entities.iter().map(|e| (e.id, e)).collect();
    let nodes: BTreeSet<Uuid> = prefab.entities.iter().map(|e| e.id).collect();
    let mut groups: Vec<InstanceMembers> = Vec::new();
    for (index, entity) in entities.iter().enumerate() {
        if entity.prefab.as_ref().is_none_or(|l| l.prefab != prefab.id) {
            continue;
        }
        let Some(root) = instance_root_in(&by_id, prefabs, entity.id) else {
            continue;
        };
        let group = match groups.iter().position(|g| g.root == root) {
            Some(i) => &mut groups[i],
            None => {
                groups.push(InstanceMembers {
                    root,
                    by_node: BTreeMap::new(),
                    orphans: Vec::new(),
                    last: index,
                });
                groups.last_mut().unwrap()
            }
        };
        let node = entity.prefab.as_ref().unwrap().node;
        if nodes.contains(&node) && !group.by_node.contains_key(&node) {
            group.by_node.insert(node, index);
        } else {
            group.orphans.push(index);
        }
        group.last = group.last.max(index);
    }
    groups
}

/// Brings every instance of `prefab` in `entities` up to date with the source, keeping each
/// instance's overridden values, IDs, root transform and root parent. Source nodes an
/// instance lacks are added after its last entity with [`derive_id`] IDs; instance nodes
/// whose source node is gone are removed with their references, their unlinked children
/// moving to the removed node's parent.
pub fn resync_entities(
    entities: &mut Vec<Entity>,
    prefabs: &BTreeMap<Uuid, Prefab>,
    prefab: &Prefab,
    definitions: &BTreeMap<String, ComponentDefinition>,
) -> Result<(), String> {
    let Some(root) = root_node(prefab) else {
        return Ok(());
    };
    let groups = instances_of(entities, prefabs, prefab);
    let mut removed = BTreeSet::new();
    // Insertions are applied afterwards so list indices stay valid.
    let mut additions: Vec<(usize, Vec<Entity>)> = Vec::new();
    for group in &groups {
        let Some(&root_index) = group.by_node.get(&root) else {
            continue;
        };
        let ids: BTreeMap<Uuid, Uuid> = prefab
            .entities
            .iter()
            .map(|node| {
                let id = group
                    .by_node
                    .get(&node.id)
                    .map_or_else(|| derive_id(group.root, node.id), |&i| entities[i].id);
                (node.id, id)
            })
            .collect();
        let placed_root = entities[root_index].clone();
        let mut added = Vec::new();
        for source in &prefab.entities {
            let existing = group.by_node.get(&source.id).map(|&i| &entities[i]);
            let pointers = existing
                .and_then(|e| e.prefab.as_ref())
                .map(|l| l.overrides.clone())
                .unwrap_or_default();
            let flat = match existing {
                Some(instance) => overlay(
                    &source.flat_document(),
                    &instance.flat_document(),
                    &pointers,
                ),
                None => source.flat_document(),
            };
            let mut node = Entity::from_flat_document(flat)?;
            node.id = source.id;
            node.parent = source.parent;
            let mut one = [node];
            crate::composition::remap_nodes(
                &mut one,
                &|id| Some(ids.get(&id).copied().unwrap_or(id)),
                definitions,
            )?;
            let [mut node] = one;
            if source.id == root {
                node.parent = placed_root.parent;
                node.transform = placed_root.transform.clone();
            }
            node.prefab = Some(PrefabLink {
                prefab: prefab.id,
                node: source.id,
                overrides: pointers,
            });
            match group.by_node.get(&source.id) {
                Some(&index) => entities[index] = node,
                None => added.push(node),
            }
        }
        if !added.is_empty() {
            additions.push((group.last, added));
        }
        for &index in &group.orphans {
            removed.insert(entities[index].id);
        }
    }
    additions.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
    for (at, nodes) in additions {
        let at = at + 1;
        entities.splice(at..at, nodes);
    }
    if !removed.is_empty() {
        // Unlinked children of a removed node keep their place under its parent.
        let parents: BTreeMap<Uuid, Option<Uuid>> = entities
            .iter()
            .filter(|e| removed.contains(&e.id))
            .map(|e| (e.id, e.parent))
            .collect();
        let mut detached = BTreeSet::new();
        for entity in entities.iter_mut() {
            if removed.contains(&entity.id) {
                continue;
            }
            if entity.prefab.is_some()
                && entity.joint.is_some_and(|joint| removed.contains(&joint.target))
            {
                detached.insert(entity.id);
            }
            let mut parent = entity.parent;
            while let Some(p) = parent.filter(|p| removed.contains(p)) {
                parent = parents[&p];
            }
            entity.parent = parent;
        }
        crate::scene::clear_references(entities, &removed, definitions);
        // Removing a joint target may turn an override of /joint/target into
        // removal of /joint. Keep the next resync from restoring a partial joint.
        for index in 0..entities.len() {
            if detached.contains(&entities[index].id) {
                record_overrides(entities, prefabs, definitions, index);
            }
        }
    }
    Ok(())
}

/// Prefabs whose nodes link to `id`, directly or through other prefabs, in an order where
/// each comes after every prefab it contains; `id` itself is first.
fn dependants(prefabs: &BTreeMap<Uuid, Prefab>, id: Uuid) -> Vec<Uuid> {
    let mut order = vec![id];
    let mut i = 0;
    while i < order.len() && order.len() <= prefabs.len() {
        let current = order[i];
        for (other, prefab) in prefabs {
            if order.contains(other) {
                continue;
            }
            if prefab
                .entities
                .iter()
                .any(|e| e.prefab.as_ref().is_some_and(|l| l.prefab == current))
            {
                order.push(*other);
            }
        }
        i += 1;
    }
    order
}

/// Brings every instance of prefab `id` up to date: nested instances inside other prefabs
/// first, then the instances in every scene of the project.
pub fn resync(project: &mut Project, id: Uuid) -> Result<(), String> {
    if !project.prefabs.contains_key(&id) {
        return Err("Prefab not found".into());
    }
    let order = dependants(&project.prefabs, id);
    for (index, &outer) in order.iter().enumerate().skip(1) {
        let mut entities = std::mem::take(&mut project.prefabs.get_mut(&outer).unwrap().entities);
        for inner in &order[..index] {
            let prefab = project.prefabs[inner].clone();
            resync_entities(
                &mut entities,
                &project.prefabs,
                &prefab,
                &project.components,
            )?;
        }
        project.prefabs.get_mut(&outer).unwrap().entities = entities;
    }
    let components = project.components.clone();
    let prefabs = project.prefabs.clone();
    let mut removed_buttons = BTreeSet::new();
    for scene in std::iter::once(&mut project.scene).chain(&mut project.flow.scenes) {
        let before: BTreeSet<Uuid> = scene.entities.iter().map(|e| e.id).collect();
        for prefab in &order {
            resync_entities(&mut scene.entities, &prefabs, &prefabs[prefab], &components)?;
        }
        // Removed nodes leave their folders and scene links, as a deletion does.
        let after: BTreeSet<Uuid> = scene.entities.iter().map(|e| e.id).collect();
        let removed: BTreeSet<Uuid> = before.difference(&after).copied().collect();
        if !removed.is_empty() {
            for members in scene.folders.values_mut() {
                members.retain(|id| !removed.contains(id));
            }
            removed_buttons.extend(removed.iter().map(|&id| (scene.id, id)));
        }
    }
    if !removed_buttons.is_empty() {
        project.flow.links.retain(|link| {
            !matches!(link.trigger, crate::authoring::Trigger::Button(id)
                if removed_buttons.contains(&(link.from, id)))
        });
    }
    Ok(())
}

/// Recomputes the overrides of the linked entity at `index` in `entities` against its
/// source node. Does nothing for an unlinked entity or a missing source.
pub fn record_overrides(
    entities: &mut [Entity],
    prefabs: &BTreeMap<Uuid, Prefab>,
    definitions: &BTreeMap<String, ComponentDefinition>,
    index: usize,
) {
    let Some(link) = entities[index].prefab.clone() else {
        return;
    };
    let Some(prefab) = prefabs.get(&link.prefab) else {
        return;
    };
    let Some(source) = prefab.entities.iter().find(|e| e.id == link.node) else {
        return;
    };
    let root = root_node(prefab) == Some(link.node);
    // Compare with the source as this instance would show it: its references remapped.
    let mut expected = expected_node(entities, prefabs, definitions, index, prefab, source);
    if root {
        expected.transform = entities[index].transform.clone();
        expected.parent = entities[index].parent;
    }
    let pointers = overrides(
        &entities[index].flat_document(),
        &expected.flat_document(),
        root,
    );
    entities[index].prefab.as_mut().unwrap().overrides = pointers;
}

/// The source node as it appears in the instance holding `entities[index]`: IDs mapped to
/// the instance's IDs.
fn expected_node(
    entities: &[Entity],
    prefabs: &BTreeMap<Uuid, Prefab>,
    definitions: &BTreeMap<String, ComponentDefinition>,
    index: usize,
    prefab: &Prefab,
    source: &Entity,
) -> Entity {
    let ids = instance_ids(entities, prefabs, entities[index].id, prefab);
    let mut node = [source.clone()];
    let _ = crate::composition::remap_nodes(
        &mut node,
        &|id| Some(ids.get(&id).copied().unwrap_or(id)),
        definitions,
    );
    let [mut node] = node;
    node.prefab = None;
    node
}

/// Source node ID to instance entity ID for the instance holding `entity`.
fn instance_ids(
    entities: &[Entity],
    prefabs: &BTreeMap<Uuid, Prefab>,
    entity: Uuid,
    prefab: &Prefab,
) -> BTreeMap<Uuid, Uuid> {
    let Some(root) = instance_root(entities, prefabs, entity) else {
        return BTreeMap::new();
    };
    let by_id: BTreeMap<Uuid, &Entity> = entities.iter().map(|e| (e.id, e)).collect();
    let mut ids: BTreeMap<Uuid, Uuid> = prefab
        .entities
        .iter()
        .map(|n| (n.id, derive_id(root, n.id)))
        .collect();
    for e in entities {
        if let Some(link) = &e.prefab
            && link.prefab == prefab.id
            && instance_root_in(&by_id, prefabs, e.id) == Some(root)
        {
            ids.insert(link.node, e.id);
        }
    }
    ids
}

/// Entities of the instance whose root is `root`, in list order.
pub fn instance_members(
    entities: &[Entity],
    prefabs: &BTreeMap<Uuid, Prefab>,
    root: Uuid,
) -> Vec<Uuid> {
    let by_id: BTreeMap<Uuid, &Entity> = entities.iter().map(|e| (e.id, e)).collect();
    entities
        .iter()
        .filter(|e| e.prefab.is_some() && instance_root_in(&by_id, prefabs, e.id) == Some(root))
        .map(|e| e.id)
        .collect()
}

/// Checks that no prefab contains itself through nested instances and that no chain of
/// nested prefabs is deeper than [`MAX_PREFAB_DEPTH`].
pub fn cycle_check(prefabs: &BTreeMap<Uuid, Prefab>) -> Result<(), String> {
    fn depth(
        prefabs: &BTreeMap<Uuid, Prefab>,
        id: Uuid,
        path: &mut Vec<Uuid>,
        memo: &mut BTreeMap<Uuid, usize>,
    ) -> Result<usize, String> {
        if let Some(&d) = memo.get(&id) {
            return Ok(d);
        }
        if path.contains(&id) {
            let name = prefabs.get(&id).map_or("?", |p| p.name.as_str());
            return Err(format!(
                "Prefab {name} contains itself through nested instances"
            ));
        }
        let Some(prefab) = prefabs.get(&id) else {
            return Ok(0);
        };
        path.push(id);
        let inner: BTreeSet<Uuid> = prefab
            .entities
            .iter()
            .filter_map(|e| e.prefab.as_ref().map(|l| l.prefab))
            .collect();
        let mut deepest = 0;
        for child in inner {
            deepest = deepest.max(depth(prefabs, child, path, memo)?);
        }
        path.pop();
        let d = deepest + 1;
        if d > MAX_PREFAB_DEPTH {
            return Err(format!(
                "Prefab {} nests prefabs more than {MAX_PREFAB_DEPTH} levels deep",
                prefab.name
            ));
        }
        memo.insert(id, d);
        Ok(d)
    }
    let mut memo = BTreeMap::new();
    for &id in prefabs.keys() {
        depth(prefabs, id, &mut Vec::new(), &mut memo)?;
    }
    Ok(())
}

/// Name of the first content a spawnable prefab node (or another reserved row) may not
/// hold under `physics`, if any. Physics v2 puts reserved rows into its Rapier world
/// disabled, so their static bodies can spawn there; physics v1 keeps static bodies in a
/// list built at load and refuses them.
pub(crate) fn unspawnable_content(
    entity: &Entity,
    physics: crate::PhysicsVersion,
    scene_row: bool,
) -> Option<&'static str> {
    let checks = [
        (entity.joint.is_some(), "mir.joint"),
        (entity.player_controller.is_some(), "player_controller"),
        (entity.goal_rule().is_some(), "goal_rule"),
        (!scene_row && entity.camera.is_some(), "camera"),
        (!scene_row && entity.ui.is_some(), "ui"),
        (!scene_row && entity.light.is_some(), "light"),
        (entity.emitter.is_some(), "emitter"),
        (entity.pressure_plate.is_some(), "pressure_plate"),
        (entity.door_sequence.is_some(), "door_sequence"),
        (entity.npc_follow.is_some(), "npc_follow"),
        (entity.npc_guard.is_some(), "npc_guard"),
        (entity.physics_field.is_some(), "physics_field"),
        (entity.audio_volume.is_some(), "audio_volume"),
        (entity.water.is_some(), "water"),
        (entity.dash.is_some(), "dash"),
        (entity.gameplay.sensor.is_some(), "gameplay sensor"),
        (entity.gameplay.spawn_capacity > 0, "sprite pool"),
        (
            entity
                .body
                .as_ref()
                .is_some_and(|body| body.kind == crate::BodyKind::Static)
                && physics == crate::PhysicsVersion::V1,
            "static body",
        ),
    ];
    checks
        .into_iter()
        .find(|(bad, _)| *bad)
        .map(|(_, name)| name)
}

impl Project {
    /// Prepares prefabs for a game package: drops the editor links of placed instances and
    /// the prefabs that cannot spawn at runtime, and bakes animation assets into the rest.
    pub fn strip_prefabs_for_package(&mut self) {
        for scene in std::iter::once(&mut self.scene).chain(&mut self.flow.scenes) {
            for entity in &mut scene.entities {
                entity.prefab = None;
            }
        }
        self.prefabs.retain(|_, prefab| prefab.spawnable());
        for prefab in self.prefabs.values_mut() {
            for entity in &mut prefab.entities {
                entity.prefab = None;
                if let Some(asset) = entity
                    .animation_asset
                    .and_then(|id| self.animation_assets.get(&id))
                {
                    entity.animation_set = Some(asset.set.clone());
                    entity.animation_asset = None;
                }
            }
        }
    }
}

/// Validates the project's prefabs and every scene's instances: IDs and names, standalone
/// nodes, nesting, links, and the content and capacity of spawnable prefabs.
pub(crate) fn validate(project: &Project) -> Result<(), String> {
    if project.prefabs.is_empty()
        && !project
            .scenes()
            .flat_map(|scene| &scene.entities)
            .any(|e| e.prefab.is_some())
    {
        return Ok(());
    }
    // Each prefab is checked as a scene of a project copy, which validates the settings too.
    // Check them first so a settings error is not reported as the first prefab's.
    project.settings.validate()?;
    let mut single: Option<Project> = None;
    let mut names = BTreeSet::new();
    let mut rows = 0usize;
    let mut scripts = 0usize;
    for (&key, prefab) in &project.prefabs {
        let name = &prefab.name;
        if key != prefab.id || key.is_nil() {
            return Err(format!("Prefab {name} is stored under another ID"));
        }
        let chars = name.chars().count();
        if name.trim().is_empty()
            || chars > MAX_PREFAB_NAME_CHARS
            || name.chars().any(char::is_control)
        {
            return Err(format!(
                "Prefab names need 1 to {MAX_PREFAB_NAME_CHARS} characters: {name}"
            ));
        }
        if !names.insert(name.as_str()) {
            return Err(format!("Two prefabs are named {name}"));
        }
        if prefab.entities.is_empty() || prefab.entities.len() > MAX_PREFAB_NODES {
            return Err(format!("Prefab {name} needs 1 to {MAX_PREFAB_NODES} nodes"));
        }
        if prefab.max_instances > MAX_PREFAB_INSTANCES {
            return Err(format!(
                "Prefab {name} may declare at most {MAX_PREFAB_INSTANCES} instances"
            ));
        }
        if prefab.entities.iter().any(|entity| entity.visual.as_ref().is_some_and(|visual| visual.viewport_texture.is_some())) {
            return Err(format!("Prefab {name} cannot reference a scene camera viewport texture"));
        }
        // The nodes must place on their own: no outside references, root first, and valid
        // as the entities of a scene.
        materialize(
            prefab,
            Uuid::from_u128(1),
            prefab.entities[0].transform.clone(),
            None,
            &project.components,
        )
        .map_err(|e| format!("Prefab {name}: {e}"))?;
        let single = single.get_or_insert_with(|| {
            let mut copy = project.clone();
            copy.flow = Default::default();
            copy.prefabs.clear();
            copy.scene.sequences.clear();
            copy.scene.logic_graphs.clear();
            copy.scene.folders.clear();
            copy
        });
        single.scene.entities = prefab
            .entities
            .iter()
            .cloned()
            .map(|mut e| {
                e.prefab = None;
                e
            })
            .collect();
        let ids: BTreeSet<Uuid> = single.scene.entities.iter().map(|e| e.id).collect();
        if ids.len() != single.scene.entities.len() {
            return Err(format!("Prefab {name} repeats a node ID"));
        }
        let mut seen = BTreeSet::new();
        for (index, node) in prefab.entities.iter().enumerate() {
            match (index, node.parent) {
                (0, None) => {}
                (0, Some(_)) => return Err(format!("The root of prefab {name} has a parent")),
                (_, Some(parent)) if seen.contains(&parent) => {}
                _ => {
                    return Err(format!(
                        "Prefab {name}: node {} must follow its parent",
                        node.name
                    ));
                }
            }
            seen.insert(node.id);
        }
        single
            .validate_scene(project)
            .map_err(|e| format!("Prefab {name}: {e}"))?;
        validate_instances(
            &prefab.entities,
            &project.prefabs,
            &format!("prefab {name}"),
        )?;
        if prefab.spawnable() {
            for node in &prefab.entities {
                if let Some(content) = unspawnable_content(node, project.settings.physics.version, false) {
                    return Err(format!(
                        "Prefab {name} can spawn at runtime, so node {} cannot hold {content}; set max_instances to 0 or remove it",
                        node.name
                    ));
                }
            }
            rows += prefab.spawn_rows();
            scripts += prefab
                .entities
                .iter()
                .filter(|e| e.script.is_some())
                .count()
                * usize::from(prefab.max_instances);
        }
    }
    cycle_check(&project.prefabs)?;
    if rows > MAX_SPAWN_ROWS {
        return Err(format!(
            "Spawnable prefabs reserve {rows} entity rows; the limit is {MAX_SPAWN_ROWS}"
        ));
    }
    if scripts > MAX_SPAWN_SCRIPTS {
        return Err(format!(
            "Spawnable prefabs reserve {scripts} script instances; the limit is {MAX_SPAWN_SCRIPTS}"
        ));
    }
    for scene in project.scenes() {
        validate_instances(&scene.entities, &project.prefabs, &scene.name)?;
        // Persistent and additive rows count with the spawn rows (see `scene_graph`).
        let reserved = crate::scene_graph::world_capacity(project, scene).reserved();
        if reserved > 0 {
            let pooled = crate::gameplay::validate_scene(scene, project.settings.max_entities)?;
            let total = scene.entities.len() + pooled + reserved;
            if total > project.settings.max_entities {
                return Err(format!(
                    "{}: {} authored, {pooled} pooled and {reserved} reserved rows exceed the entity budget of {}",
                    scene.name,
                    scene.entities.len(),
                    project.settings.max_entities
                ));
            }
        }
    }
    Ok(())
}

/// Checks the links in `entities`: every link names an existing prefab and node, every
/// instance has exactly its source's nodes, and non-root nodes stay inside their instance.
fn validate_instances(
    entities: &[Entity],
    prefabs: &BTreeMap<Uuid, Prefab>,
    place: &str,
) -> Result<(), String> {
    let by_id: BTreeMap<Uuid, &Entity> = entities.iter().map(|e| (e.id, e)).collect();
    let mut instances: BTreeMap<Uuid, (Uuid, BTreeSet<Uuid>)> = BTreeMap::new();
    for entity in entities {
        let Some(link) = &entity.prefab else {
            continue;
        };
        let prefab = prefabs
            .get(&link.prefab)
            .ok_or_else(|| format!("{place}: {} links to a missing prefab", entity.name))?;
        if !prefab.entities.iter().any(|n| n.id == link.node) {
            return Err(format!(
                "{place}: {} links to a node prefab {} does not have",
                entity.name, prefab.name
            ));
        }
        if link.overrides.windows(2).any(|w| w[0] >= w[1])
            || link.overrides.iter().any(|p| !p.starts_with('/'))
        {
            return Err(format!(
                "{place}: the overrides of {} must be sorted, unique JSON pointers",
                entity.name
            ));
        }
        let root = instance_root_in(&by_id, prefabs, entity.id).ok_or_else(|| {
            format!(
                "{place}: {} is linked to prefab {} but is not inside an instance of it",
                entity.name, prefab.name
            )
        })?;
        let (owner, nodes) = instances
            .entry(root)
            .or_insert_with(|| (prefab.id, BTreeSet::new()));
        if *owner != prefab.id || !nodes.insert(link.node) {
            return Err(format!(
                "{place}: the instance of prefab {} repeats a node",
                prefab.name
            ));
        }
    }
    for (root, (prefab, nodes)) in &instances {
        let source = &prefabs[prefab];
        let expected: BTreeSet<Uuid> = source.entities.iter().map(|e| e.id).collect();
        if *nodes != expected {
            let name = by_id.get(root).map_or("?", |e| e.name.as_str());
            return Err(format!(
                "{place}: instance {name} of prefab {} does not have the prefab's nodes; open the prefab or unlink the instance",
                source.name
            ));
        }
    }
    Ok(())
}

/// What a [`ProjectDiagnostic`] reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticKind {
    /// An override pointer does not resolve in the source node.
    StaleOverride,
    /// A field the instance does not override differs from the source, which only happens
    /// after the files were edited outside MIR.
    Drift,
}

/// A non-blocking finding about a prefab instance. Diagnostics never block a transaction.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProjectDiagnostic {
    /// Scene, or prefab for a nested instance, holding the entity.
    pub scene: Uuid,
    /// Entity the finding is about.
    pub entity: Uuid,
    /// JSON pointer the finding is about, if any.
    pub pointer: Option<String>,
    /// Kind of finding.
    pub kind: DiagnosticKind,
    /// Human-readable explanation.
    pub message: String,
}

impl Project {
    /// Stale overrides and drift of every linked entity in every scene and prefab.
    pub fn diagnostics(&self) -> Vec<ProjectDiagnostic> {
        let mut out = Vec::new();
        let lists = self
            .scenes()
            .map(|scene| (scene.id, &scene.entities))
            .chain(self.prefabs.values().map(|p| (p.id, &p.entities)));
        for (place, entities) in lists {
            let mut probe = entities.clone();
            for (index, entity) in entities.iter().enumerate() {
                let Some(link) = &entity.prefab else {
                    continue;
                };
                let Some(prefab) = self.prefabs.get(&link.prefab) else {
                    continue;
                };
                let Some(source) = prefab.entities.iter().find(|e| e.id == link.node) else {
                    continue;
                };
                let source_flat = source.flat_document();
                let instance_flat = entity.flat_document();
                for pointer in &link.overrides {
                    if source_flat.pointer(pointer).is_none()
                        && instance_flat.pointer(pointer).is_none()
                    {
                        out.push(ProjectDiagnostic {
                            scene: place,
                            entity: entity.id,
                            pointer: Some(pointer.clone()),
                            kind: DiagnosticKind::StaleOverride,
                            message: format!(
                                "{} overrides {pointer}, which prefab {} no longer has",
                                entity.name, prefab.name
                            ),
                        });
                    }
                }
                probe[index] = entity.clone();
                record_overrides(&mut probe, &self.prefabs, &self.components, index);
                let actual = probe[index].prefab.as_ref().unwrap().overrides.clone();
                probe[index] = entity.clone();
                for pointer in actual {
                    if !link.overrides.contains(&pointer) {
                        out.push(ProjectDiagnostic {
                            scene: place,
                            entity: entity.id,
                            pointer: Some(pointer.clone()),
                            kind: DiagnosticKind::Drift,
                            message: format!(
                                "{} differs from prefab {} at {pointer} without an override",
                                entity.name, prefab.name
                            ),
                        });
                    }
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests;
