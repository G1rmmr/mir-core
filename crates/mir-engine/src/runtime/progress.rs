//! Versioned progress snapshots. Constructing a snapshot or restoring one runs no script.

pub(super) mod cursors;
mod component_values;
mod objects;
use super::Runtime;
use crate::{ComponentValues, Project, Transform, game_state::SavedRows, save::Schema};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Progress<
    V = BTreeMap<Uuid, f64>,
    T = BTreeMap<Uuid, SavedRows>,
    A = BTreeSet<Uuid>,
    E = BTreeSet<Uuid>,
    S = BTreeSet<String>,
    R = BTreeMap<Uuid, Uuid>,
    D = super::direction::SavedDirection,
    L = super::logic_graph::SavedLogic,
    K = BTreeSet<String>,
    C = BTreeMap<Uuid, ComponentValues>,
> {
    pub version: u32,
    pub generation: u64,
    project: Uuid,
    schema: u32,
    scene: Uuid,
    variables: V,
    tables: T,
    component_types: K,
    components: C,
    visiting: Vec<Uuid>,
    spawns: Vec<Spawn>,
    next_spawn: u64,
    started_entities: E,
    started_systems: S,
    achievements: A,
    reached: R,
    direction: D,
    logic: L,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Spawn {
    prefab: Uuid,
    serial: u64,
    parent: Option<Uuid>,
    nodes: Vec<Node>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Node {
    source: Uuid,
    transform: Transform,
    velocity: Option<[f32; 2]>,
    angular_velocity: Option<f32>,
    hidden: Option<bool>,
    tint: Option<[f32; 4]>,
}

// The writer borrows the schema and the runtime. Keep the owned representation
// for migration and the compatibility reader, with one shared wire layout.
struct SelectedVariables<'a>(&'a Schema, &'a BTreeMap<Uuid, f64>);

impl Serialize for SelectedVariables<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.0.variables.iter().map(|id| (id, self.1[id])))
    }
}

struct SelectedComponents<'a> {
    runtime: &'a Runtime,
    names: &'a BTreeSet<String>,
    rows: &'a [(Uuid, usize)],
}

impl Serialize for SelectedComponents<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.rows.iter().map(|&(id, row)| {
            let handle = self.runtime.row_handles[row];
            (id, self.runtime.components.selected(handle, self.names))
        }))
    }
}

// Match the sorted sets and maps of the owned reader without allocating
// nodes or copying names during the save.
#[derive(Default)]
pub(super) struct Scratch {
    pub(super) objects: objects::Scratch,
    component_rows: Vec<(Uuid, usize)>,
    entities: Vec<Uuid>,
    systems: Vec<usize>,
    reached: Vec<(Uuid, Uuid)>,
    pub(super) direction: super::direction::SavedDirection,
    pub(super) logic: super::logic_graph::SavedLogic,
}

impl Scratch {
    pub(super) fn prepare(&mut self, runtime: &Runtime, schema: &Schema) {
        self.objects.prepare(runtime, schema);
        self.component_rows.clear();
        self.entities.clear();
        self.systems.clear();
        self.reached.clear();
        for world in runtime.prepared_worlds() {
            if !schema.components.is_empty() {
                self.component_rows.reserve_exact(world.authored.entities.len());
            }
            self.direction.reserve(world.authored.sequences.len());
            self.logic.reserve(world.authored.logic_graphs.len());
            self.entities.reserve_exact(world.instances.len());
            self.systems.reserve_exact(world.systems.len());
            self.reached.reserve_exact(world.goals.iter().count());
        }
    }
}

struct StartedSystems<'a>(&'a Runtime, &'a [usize]);

impl Serialize for StartedSystems<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.1.iter().map(|&i| &self.0.systems[i].definition.name))
    }
}

struct Reached<'a>(&'a [(Uuid, Uuid)]);

impl Serialize for Reached<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.0.iter().copied())
    }
}

impl Progress {
    pub(super) fn capture<'a>(
        version: u32,
        generation: u64,
        project: Uuid,
        schema: &'a Schema,
        layouts: &BTreeMap<Uuid, Vec<Uuid>>,
        runtime: &'a Runtime,
        scratch: &'a mut Scratch,
    ) -> impl Serialize + 'a {
        let mut visiting = Vec::new();
        scratch.component_rows.clear();
        scratch.entities.clear();
        scratch.systems.clear();
        scratch.reached.clear();
        for (row, entity) in runtime.authored.entities.iter().enumerate() {
            if entity.id.is_nil()
                || row >= runtime.authored_count && !runtime.is_persistent(entity.id)
            {
                continue;
            }
            if row >= runtime.authored_count && runtime.persistent.binary_search(&entity.id).is_ok()
            {
                visiting.push(entity.id);
            }
            if let Some(index) = runtime.row_script(row) {
                let instance = &runtime.instances[index].2;
                if instance.active && !instance.pending_start {
                    scratch.entities.push(entity.id);
                }
            }
            if !schema.components.is_empty() {
                scratch.component_rows.push((entity.id, row));
            }
        }
        scratch.component_rows.sort_unstable();
        // The previous map insertion kept the last row for a repeated ID.
        scratch.component_rows.dedup_by(|later, earlier| {
            if later.0 != earlier.0 {
                return false;
            }
            earlier.1 = later.1;
            true
        });
        let mut spawns = Vec::new();
        if let Some(spawner) = &runtime.spawner {
            for slot in spawner.persistent_slots() {
                let prefab = spawner.prefabs[usize::from(slot.prefab)].id;
                let first = slot.first_row as usize;
                let nodes = layouts[&prefab]
                    .iter()
                    .copied()
                    .enumerate()
                    .map(|(index, source)| {
                        let handle = runtime.row_handles[first + index];
                        Node {
                            source,
                            transform: runtime.transforms.get(handle).cloned().unwrap_or_default(),
                            velocity: runtime.velocities.get(handle).copied(),
                            angular_velocity: runtime
                                .physics_v2
                                .as_ref()
                                .and_then(|physics| physics.angular_velocity(handle.slot())),
                            hidden: runtime.overrides.hidden.get(handle).copied(),
                            tint: runtime.overrides.tint.get(handle).copied(),
                        }
                    })
                    .collect();
                spawns.push(Spawn {
                    prefab,
                    serial: slot.serial,
                    parent: runtime.authored.entities[first].parent,
                    nodes,
                });
            }
        }
        scratch.entities.sort_unstable();
        scratch.systems.extend(
            runtime
                .systems
                .iter()
                .enumerate()
                .filter_map(|(i, system)| system.started.then_some(i)),
        );
        scratch
            .systems
            .sort_unstable_by_key(|&i| &runtime.systems[i].definition.name);
        scratch.reached.extend(
            runtime
                .goals
                .iter()
                .filter(|(_, goal)| goal.reached)
                .map(|(actor, goal)| (*runtime.entity_ids.get(actor).unwrap(), goal.id)),
        );
        scratch.reached.sort_unstable();
        runtime
            .direction
            .save(&runtime.authored, &mut scratch.direction);
        runtime.logic.save(&runtime.authored, &mut scratch.logic);
        Progress {
            version,
            generation,
            project,
            schema: schema.version,
            scene: runtime.active_scene().id,
            variables: SelectedVariables(schema, &runtime.gameplay.values),
            tables: runtime.gameplay.states.selected_tables(schema),
            component_types: &schema.components,
            components: SelectedComponents {
                runtime,
                names: &schema.components,
                rows: &scratch.component_rows,
            },
            visiting,
            spawns,
            next_spawn: runtime.gameplay.next_id,
            started_entities: &scratch.entities,
            started_systems: StartedSystems(runtime, &scratch.systems),
            achievements: runtime.events.achievement_ids(),
            reached: Reached(&scratch.reached),
            direction: &scratch.direction,
            logic: &scratch.logic,
        }
    }

    fn migrate(&mut self, schema: &Schema) -> Result<(), String> {
        let steps = schema
            .migrations
            .iter()
            .filter(|step| step.from >= self.schema);
        let mut version = self.schema;
        for step in steps {
            if version != step.from {
                break;
            }
            if let Some(&scene) = step.rename_scenes.get(&self.scene) {
                self.scene = scene;
            }
            rename(&mut self.variables, &step.rename_variables)?;
            rename(&mut self.tables, &step.rename_tables)?;
            for (table, rows) in &mut self.tables {
                if let Some(columns) = step.rename_columns.get(table) {
                    for row in rows.values_mut() {
                        rename(row, columns)?;
                    }
                }
            }
            let mut types: BTreeMap<_, _> = std::mem::take(&mut self.component_types)
                .into_iter()
                .map(|name| (name, ()))
                .collect();
            rename(&mut types, &step.rename_components)?;
            self.component_types = types.into_keys().collect();
            for components in self.components.values_mut() {
                rename(components, &step.rename_components)?;
                for (name, fields) in components {
                    if let Some(rules) = step.rename_fields.get(name) {
                        rename(fields, rules)?;
                    }
                }
            }
            version += 1;
        }
        if self.schema == 0 || version != schema.version {
            return Err(format!(
                "No save migration from schema {} to {}",
                self.schema, schema.version
            ));
        }
        Ok(())
    }

    pub(super) fn restore(mut self, project: &Project) -> Result<Runtime, String> {
        let schema = project
            .settings
            .save
            .as_ref()
            .ok_or("Project has no save schema")?;
        if self.project != project.id || self.generation == 0 {
            return Err("Save slot does not belong to this project".into());
        }
        self.migrate(schema)?;
        let mut document = project.clone();
        document.select_scene(self.scene)?;
        let mut runtime = Runtime::from_current_scene(&document)?;
        for (id, value) in self.variables {
            if schema.variables.contains(&id) {
                if !crate::gameplay::valid_value(value) {
                    return Err(format!("Invalid saved variable {id}"));
                }
                runtime.gameplay.values.insert(id, value);
            }
        }
        for (id, rows) in self.tables {
            if schema.tables.contains(&id) {
                runtime.gameplay.states.restore_table(id, rows)?;
            }
        }
        for id in self.visiting {
            let fixed = runtime.spawner.as_ref().and_then(|spawner| {
                spawner
                    .fixed
                    .iter()
                    .find(|set| {
                        set.kind == super::spawn::FixedKind::Persist && set.ids.contains(&id)
                    })
                    .map(|set| set.slot)
            });
            if let Some(slot) = fixed
                && runtime.spawner.as_ref().unwrap().slots[slot as usize].state
                    != super::spawn::SlotState::Live
            {
                runtime.activate_fixed(slot);
            }
        }
        let mut parents = Vec::new();
        for instance in self.spawns {
            if !schema.prefabs.contains(&instance.prefab) {
                continue;
            }
            let prefab = &project.prefabs[&instance.prefab];
            if !instance
                .nodes
                .iter()
                .map(|n| n.source)
                .eq(prefab.entities.iter().map(|n| n.id))
                || instance
                    .serial
                    .checked_add(instance.nodes.len() as u64 - 1)
                    .is_none_or(|last| last > self.next_spawn)
            {
                return Err("Saved prefab layout or serial does not match the project".into());
            }
            let slot =
                runtime.admit_spawn(instance.prefab, instance.serial, instance.nodes.len())?;
            let first = slot.first_row as usize;
            parents.push((runtime.authored.entities[first].id, instance.parent));
            for (row, node) in (first..).zip(instance.nodes) {
                node.restore(&mut runtime, row)?;
            }
        }
        for (entity, parent) in parents {
            if parent.is_some() {
                runtime.change_parent(entity, parent);
            }
        }
        runtime.gameplay.next_id = self.next_spawn;
        let saved_types = self
            .component_types
            .intersection(&schema.components)
            .collect::<BTreeSet<_>>();
        let mut memberships = Vec::new();
        for (id, saved) in self.components {
            let Some(handle) = runtime.resolve(id) else {
                continue;
            };
            let mut values = ComponentValues::new();
            runtime.components.write_script_values(
                handle,
                &mut values,
                &mut super::ComponentSpares::default(),
            );
            values.retain(|name, _| !saved_types.contains(name));
            for (name, mut fields) in saved {
                if !saved_types.contains(&name) {
                    continue;
                }
                let definition = &project.components[&name];
                fields.retain(|field, _| definition.fields.contains_key(field));
                for (field, definition) in &definition.fields {
                    let value = fields
                        .entry(field.clone())
                        .or_insert_with(|| definition.default.clone());
                    definition.validate_value(value)?;
                }
                values.insert(name, fields);
            }
            memberships.push((handle, values));
        }
        // Free the old memberships across the world before adding any. A save can move
        // the last available slot for a component from one entity to another.
        for (handle, values) in &memberships {
            if runtime
                .components
                .retain_members(*handle, |name| values.contains_key(name))
            {
                runtime.membership_revision += 1;
            }
        }
        for (handle, values) in memberships {
            if runtime
                .components
                .replace(handle, &values)
                .map_err(|e| e.to_string())?
            {
                runtime.membership_revision += 1;
            }
        }
        for (_, id, instance) in &mut runtime.instances {
            if instance.active && self.started_entities.contains(id) {
                instance.pending_start = false;
            }
        }
        for system in &mut runtime.systems {
            system.started = self.started_systems.contains(&system.definition.name);
        }
        for (actor, goal) in runtime.goals.iter_mut() {
            goal.reached = runtime
                .entity_ids
                .get(actor)
                .as_ref()
                .and_then(|id| self.reached.get(&**id))
                == Some(&goal.id);
        }
        runtime.events.restore_achievements(self.achievements);
        runtime
            .direction
            .restore(&runtime.authored, &self.direction);
        runtime.logic.restore(&runtime.authored, &self.logic);
        Ok(runtime)
    }
}

impl Node {
    fn restore(self, runtime: &mut Runtime, row: usize) -> Result<(), String> {
        let rotation = glam::Quat::from_array(self.transform.rotation);
        if !rotation.is_normalized()
            || !self
                .transform
                .position
                .into_iter()
                .chain(self.transform.scale)
                .all(f32::is_finite)
            || !self
                .velocity
                .into_iter()
                .flatten()
                .chain(self.angular_velocity)
                .chain(self.tint.into_iter().flatten())
                .all(f32::is_finite)
        {
            return Err("Invalid saved prefab transform or motion".into());
        }
        let handle = runtime.row_handles[row];
        *runtime.transforms.get_mut(handle).unwrap() = self.transform;
        if let (Some(from), Some(to)) = (self.velocity, runtime.velocities.get_mut(handle)) {
            *to = from;
        }
        if let Some(physics) = runtime.physics_v2.as_mut() {
            if let Some(velocity) = self.angular_velocity {
                physics.set_angular_velocity(row, velocity);
            }
            physics.place(row);
        }
        if let Some(hidden) = self.hidden {
            let _ = runtime.overrides.hidden.insert(handle, hidden);
        }
        if let Some(tint) = self.tint {
            let _ = runtime.overrides.tint.insert(handle, tint);
        }
        Ok(())
    }
}

fn rename<K: Ord + Clone, V>(
    map: &mut BTreeMap<K, V>,
    rules: &BTreeMap<K, K>,
) -> Result<(), String> {
    if rules.is_empty() {
        return Ok(());
    }
    for (key, value) in std::mem::take(map) {
        let key = rules.get(&key).cloned().unwrap_or(key);
        if map.insert(key, value).is_some() {
            return Err("Save migration maps two entries to the same key".into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::game_state::{Address, Field, Table, Value};
    use crate::gameplay::Variable;
    use crate::runtime::{Input, checkpoint, events::Event, tests::install_module};
    use crate::{Entity, Prefab};
    use serde_json::json;

    // The owned loader remains the compatibility oracle. Measure the player’s
    // generation check and restore together after deployment, including reuse.
    fn measured_restore(
        case: &str,
        project: &Project,
        game: &str,
        bytes: &[u8],
    ) -> (u64, checkpoint::Trace, Runtime) {
        let (generation, trace, reference) = checkpoint::restore(project, game, bytes).unwrap();
        let mut live = Runtime::new(project).unwrap();
        live.prepare_deployment().unwrap();
        let mut spare = checkpoint::ReplayWorld::prepare(project).unwrap().unwrap();
        let mut encoder = checkpoint::Encoder::new(project);
        encoder.prepare_worlds(&live);
        let expected = encoder
            .encode(game, generation, &trace, &reference)
            .unwrap()
            .to_vec();
        for attempt in 0..3 {
            encoder.read_slot(bytes).unwrap();
            let sample = allocation_counter::measure(|| {
                assert_eq!(encoder.schema_generation(project), Some(generation));
                assert!(spare.try_schema_progress(project, generation, &mut live, &mut encoder));
            });
            if attempt == 0 {
                println!(
                    "MIR allocation audit {case} samples=1 calls={} bytes={}",
                    sample.count_total, sample.bytes_total
                );
            }
            assert_eq!(
                encoder.encode(game, generation, &trace, &live).unwrap(),
                expected
            );
            assert_eq!(
                sample.count_total, 0,
                "{case} attempt {attempt}: {sample:?}"
            );
        }
        // A generation mismatch is detected after decoding the entire save.
        // Even a populated spare must leave the running world untouched.
        let mut untouched = Runtime::new(project).unwrap();
        untouched.prepare_deployment().unwrap();
        let before = checkpoint::state_hash(&untouched).unwrap();
        encoder.read_slot(bytes).unwrap();
        assert!(!spare.try_schema_progress(project, generation + 1, &mut untouched, &mut encoder));
        assert_eq!(checkpoint::state_hash(&untouched).unwrap(), before);
        (generation, trace, live)
    }

    #[test]
    fn progress_migrates_after_many_ticks_and_preserves_only_declared_data() {
        let mut project = Project::new("Progress".into(), "empty").unwrap();
        let old = Uuid::new_v4();
        let new = Uuid::new_v4();
        let transient = Uuid::new_v4();
        let table = Uuid::new_v4();
        let field = Uuid::new_v4();
        let renamed_field = Uuid::new_v4();
        let row = Uuid::new_v4();
        for (id, name) in [(old, "coins"), (transient, "combo")] {
            project.settings.game_variables.insert(
                id,
                Variable {
                    name: name.into(),
                    initial: 0.,
                },
            );
        }
        project.settings.state_tables.insert(
            table,
            Table {
                name: "Inventory".into(),
                capacity: 1,
                fields: vec![Field {
                    id: field,
                    name: "keys".into(),
                    default: Value::Integer(0),
                }],
                initial_rows: BTreeSet::from([row]),
            },
        );
        project.settings.save = Some(
            serde_json::from_value(json!({
                "version": 1, "variables": [old], "tables": [table],
            }))
            .unwrap(),
        );
        let mut runtime = Runtime::new(&project).unwrap();
        for tick in 0..360_001 {
            runtime.step(
                1. / 60.,
                Input {
                    jump: tick % 2 == 0,
                    ..Default::default()
                },
            );
        }
        runtime.gameplay.values.insert(old, 7.);
        runtime.gameplay.values.insert(transient, 9.);
        runtime
            .gameplay
            .states
            .write(Address { table, row, field }, Value::Integer(4))
            .unwrap();
        let mut encoder = checkpoint::Encoder::new(&project);
        let bytes = encoder
            .encode("", 3, &checkpoint::Trace::default(), &runtime)
            .unwrap();
        let mut later = project.clone();
        let variable = later.settings.game_variables.remove(&old).unwrap();
        later.settings.game_variables.insert(new, variable);
        later.settings.state_tables.get_mut(&table).unwrap().fields[0].id = renamed_field;
        later
            .settings
            .state_tables
            .get_mut(&table)
            .unwrap()
            .capacity = 4;
        later.settings.save = Some(
            serde_json::from_value(json!({
                "version": 2, "variables": [new], "tables": [table],
                "migrations": [{"from": 1, "rename_variables": {old.to_string(): new},
                   "rename_columns": {table.to_string(): {field.to_string(): renamed_field}}}],
            }))
            .unwrap(),
        );
        let build = checkpoint::game_id(&later).unwrap();
        assert_ne!(build, checkpoint::game_id(&project).unwrap());
        let (generation, _, restored) = measured_restore("migration", &later, &build, bytes);
        assert_eq!(generation, 3);
        assert_eq!(restored.game_variable(new), Some(7.));
        assert_eq!(restored.game_variable(transient), Some(0.));
        assert_eq!(
            restored.game_state(Address {
                table,
                row,
                field: renamed_field
            }),
            Some(Value::Integer(4))
        );
        // Selecting an additional variable changes the layout. Keep the
        // compatibility reader's default rather than consuming a partial row.
        let mut expanded = later.clone();
        expanded
            .settings
            .save
            .as_mut()
            .unwrap()
            .variables
            .insert(transient);
        let mut reader = checkpoint::Encoder::new(&expanded);
        reader.read_slot(bytes).unwrap();
        assert_eq!(reader.schema_generation(&expanded), None);
        let (_, _, fallback) = checkpoint::restore(&expanded, "", bytes).unwrap();
        assert_eq!(fallback.game_variable(new), Some(7.));
        assert_eq!(fallback.game_variable(transient), Some(0.));
        later.settings.save.as_mut().unwrap().migrations.clear();
        assert!(
            matches!(checkpoint::restore(&later, "", bytes), Err(error) if error.contains("No save migration"))
        );
    }

    #[test]
    fn spawned_prefab_carries_identity_lifecycle_and_marked_components() {
        let mut project = Project::new("Persistent prefab".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        for name in ["Stats", "Transient"] {
            project.components.insert(
                name.into(),
                serde_json::from_value(json!({
                    "fields": {"count": {"type": "number", "default": 0}}
                }))
                .unwrap(),
            );
        }
        let mut root = Entity::sprite("Companion", [0.; 3], [1.; 3], [1.; 4]);
        let mut child = Entity::empty("Badge", [0.; 3]);
        child.parent = Some(root.id);
        root.components =
            serde_json::from_value(json!({"Stats": {"count": 0}, "Transient": {"count": 0}}))
                .unwrap();
        root.script = Some("scripts/companion.rs".into());
        install_module(
            &mut project,
            "scripts/companion.rs",
            r#"(module
            (import "mir_v2" "set_field_number" (func $set (param i64 i64 i32 i32 i32 i32 f64)))
            (memory (export "memory") 1)
            (data (i32.const 0) "Statscount")
            (func (export "mir_start") (param f32 f32 f32 i32 i32)
                (call $set (i64.const 0) (i64.const 0) (i32.const 0) (i32.const 5) (i32.const 5) (i32.const 5) (f64.const 1))))"#,
        );
        let prefab = Uuid::new_v4();
        project.prefabs.insert(
            prefab,
            Prefab {
                id: prefab,
                name: "Companion".into(),
                max_instances: 2,
                entities: vec![root, child],
            },
        );
        project.settings.save = Some(
            serde_json::from_value(json!({
                "version": 1, "components": ["Stats"], "prefabs": [prefab],
            }))
            .unwrap(),
        );
        let other = Project::new("Second room".into(), "empty").unwrap().scene;
        let scene = other.id;
        project.flow.start = Some(project.scene.id);
        project.flow.scenes.push(other);
        let mut runtime = Runtime::new(&project).unwrap();
        runtime.prepare_deployment().unwrap();
        let root = runtime.request_spawn(prefab, [3., 5.], 0., None).unwrap();
        runtime.step(1. / 60., Input::default());
        let handle = runtime.resolve(root).unwrap();
        assert_eq!(
            runtime.components.number(handle, "Stats", "count"),
            Some(1.)
        );
        use crate::script_vm::FieldValue::Number;
        assert!(
            runtime
                .components
                .set_field(handle, "Stats", "count", Number(14.))
        );
        assert!(
            runtime
                .components
                .set_field(handle, "Transient", "count", Number(23.))
        );
        runtime.enter_scene(scene, None).unwrap();
        let handle = runtime.resolve(root).unwrap();
        assert!(runtime.is_persistent(root));
        assert_eq!(
            runtime.components.number(handle, "Stats", "count"),
            Some(14.)
        );
        assert_eq!(
            runtime.components.number(handle, "Transient", "count"),
            Some(23.)
        );
        assert_eq!(runtime.entity_position_2d(root), Some([3., 5.]));
        let mut encoder = checkpoint::Encoder::new(&project);
        let bytes = encoder
            .encode("", 1, &checkpoint::Trace::default(), &runtime)
            .unwrap();
        let (_, _, mut restored) = measured_restore("prefab", &project, "", bytes);
        restored.prepare_deployment().unwrap();
        restored.step(1. / 60., Input::default());
        let handle = restored.resolve(root).unwrap();
        assert_eq!(restored.active_scene().id, scene);
        assert_eq!(restored.entity_position_2d(root), Some([3., 5.]));
        assert_eq!(
            restored.components.number(handle, "Stats", "count"),
            Some(14.)
        );
        assert_eq!(
            restored.components.number(handle, "Transient", "count"),
            Some(0.)
        );
        assert!(
            restored
                .events
                .current()
                .iter()
                .all(|e| !matches!(e, Event::Spawned { .. }))
        );
        assert!(
            restored
                .snapshot()
                .entities
                .iter()
                .any(|entity| entity.parent == Some(root))
        );
        assert_ne!(
            restored.request_spawn(prefab, [0.; 2], 0., None).unwrap(),
            root
        );
    }

    #[test]
    fn restore_resumes_a_sequence_without_repeating_its_sound_or_reward() {
        use crate::direction::{Action, Cue, Sequence, Trigger};
        use crate::gameplay::Command;
        let mut project = Project::new("Reward".into(), "empty").unwrap();
        let reward = Uuid::new_v4();
        project.settings.game_variables.insert(
            reward,
            Variable {
                name: "coins".into(),
                initial: 0.,
            },
        );
        project.settings.save = Some(
            serde_json::from_value(json!({
                "version": 1, "variables": [reward],
            }))
            .unwrap(),
        );
        let mut source = Entity::empty("Sound", [0.; 3]);
        source.sound = Some(crate::Sound2D {
            source: Some("assets/reward.wav".into()),
            autoplay: false,
            ..Default::default()
        });
        let sound = source.id;
        project.scene.entities.push(source);
        let cue = |tick, action| Cue {
            id: Uuid::new_v4(),
            tick,
            action,
        };
        project.scene.sequences.push(Sequence {
            id: Uuid::new_v4(),
            name: "Entry reward".into(),
            repeat: false,
            condition: None,
            trigger: Trigger::SceneStarted,
            cues: vec![
                cue(
                    0,
                    Action::Sound {
                        entity: sound,
                        gain: 1.,
                    },
                ),
                cue(
                    0,
                    Action::Gameplay {
                        command: Command::AddVariable {
                            variable: reward,
                            delta: 1.,
                        },
                    },
                ),
                cue(
                    3,
                    Action::Gameplay {
                        command: Command::AddVariable {
                            variable: reward,
                            delta: 2.,
                        },
                    },
                ),
            ],
            timing_constraints: Vec::new(),
            clock: Default::default(),
        });
        let mut runtime = Runtime::new(&project).unwrap();
        runtime.step(1. / 60., Input::default());
        assert_eq!(runtime.listener_mix().cues.len(), 1);
        assert_eq!(runtime.game_variable(reward), Some(1.));
        let mut encoder = checkpoint::Encoder::new(&project);
        let bytes = encoder
            .encode("", 1, &checkpoint::Trace::default(), &runtime)
            .unwrap();
        let (_, _, mut restored) = checkpoint::restore(&project, "", bytes).unwrap();
        assert!(restored.listener_mix().cues.is_empty());
        for _ in 0..5 {
            restored.step(1. / 60., Input::default());
            assert!(restored.listener_mix().cues.is_empty());
        }
        assert_eq!(restored.game_variable(reward), Some(3.));
    }

    #[test]
    fn restore_can_move_a_component_at_its_instance_limit() {
        let mut project = Project::new("Membership".into(), "empty").unwrap();
        project.components.insert(
            "Inventory".into(),
            serde_json::from_value(json!({"fields": {}})).unwrap(),
        );
        project
            .settings
            .max_component_instances
            .insert("Inventory".into(), 1);
        project.settings.save = Some(
            serde_json::from_value(json!({
                "version": 1, "components": ["Inventory"],
            }))
            .unwrap(),
        );
        // Opt into dynamic membership with an enabled system.
        let path = "scripts/inventory.rs";
        project.systems.push(crate::SystemDefinition {
            name: "InventorySystem".into(),
            script: path.into(),
            query: vec!["Inventory".into()],
            enabled: true,
            while_paused: false,
        });
        install_module(
            &mut project,
            path,
            r#"(module (memory (export "memory") 1)
            (func (export "mir_update") (param f32 f32 f32 i32)))"#,
        );
        let mut destination = Entity::empty("Destination", [0.; 3]);
        let mut origin = Entity::empty("Origin", [0.; 3]);
        destination.id = Uuid::from_u128(1);
        origin.id = Uuid::from_u128(2);
        origin
            .components
            .insert("Inventory".into(), BTreeMap::new());
        project.scene.entities.extend([origin, destination]);
        let mut runtime = Runtime::new(&project).unwrap();
        let a = runtime.resolve(Uuid::from_u128(1)).unwrap();
        let b = runtime.resolve(Uuid::from_u128(2)).unwrap();
        runtime.components.replace(b, &BTreeMap::new()).unwrap();
        runtime
            .components
            .replace(a, &[("Inventory".into(), BTreeMap::new())].into())
            .unwrap();
        let mut encoder = checkpoint::Encoder::new(&project);
        let bytes = encoder
            .encode("", 1, &checkpoint::Trace::default(), &runtime)
            .unwrap();
        let envelope: serde_json::Value = serde_json::from_slice(bytes).unwrap();
        let payload = envelope["payload"].as_str().unwrap();
        let owned: Progress = serde_json::from_str(payload).unwrap();
        assert_eq!(owned.components.len(), 2);
        assert!(owned.components[&Uuid::from_u128(2)].is_empty());
        assert_eq!(serde_json::to_string(&owned).unwrap(), payload);
        let (_, _, restored) = measured_restore("component", &project, "", bytes);
        assert!(
            restored
                .components
                .has(restored.resolve(Uuid::from_u128(1)).unwrap(), "Inventory")
        );
        assert!(
            !restored
                .components
                .has(restored.resolve(Uuid::from_u128(2)).unwrap(), "Inventory")
        );
    }
}
