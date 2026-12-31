//! Stream schema saves into an idle world. Layout changes outside the
//! supported rename sequence fall back to the owned compatibility reader.
use super::{
    Encoder, Project, ReplayWorld, Runtime, SAVE_VERSION, Uuid, external::verify_envelope,
};
use serde::de::{DeserializeSeed, Deserializer, MapAccess, Visitor};
use std::collections::BTreeMap;
use std::fmt;

struct Variables<'a> {
    steps: &'a [crate::save::Migration],
    schema: &'a crate::save::Schema,
    destination: Option<&'a mut BTreeMap<Uuid, f64>>,
    keys: &'a mut Vec<Uuid>,
}

impl<'de> DeserializeSeed<'de> for Variables<'_> {
    type Value = bool;

    fn deserialize<D: Deserializer<'de>>(self, decoder: D) -> Result<bool, D::Error> {
        decoder.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for Variables<'_> {
    type Value = bool;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("schema-selected variables")
    }

    fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> Result<bool, A::Error> {
        self.keys.clear();
        if self.keys.capacity() < self.schema.variables.len() {
            return Ok(false);
        }
        for _ in &self.schema.variables {
            let Some((mut key, value)) = map.next_entry::<Uuid, f64>()? else {
                return Ok(false);
            };
            for step in self.steps {
                key = step.rename_variables.get(&key).copied().unwrap_or(key);
            }
            if !self.schema.variables.contains(&key) || !crate::gameplay::valid_value(value) {
                return Ok(false);
            }
            self.keys.push(key);
            if let Some(values) = &mut self.destination {
                let Some(slot) = values.get_mut(&key) else {
                    return Ok(false);
                };
                *slot = value;
            }
        }
        self.keys.sort_unstable();
        Ok(self.keys.iter().eq(&self.schema.variables) && map.next_key::<&str>()?.is_none())
    }
}

enum Lifecycle<'a> {
    Entities(Option<&'a mut Runtime>),
    Systems(Option<&'a mut Runtime>),
    Achievements(Option<&'a mut Runtime>),
    Reached(Option<&'a mut Runtime>),
}

impl<'de> DeserializeSeed<'de> for Lifecycle<'_> {
    type Value = bool;

    fn deserialize<D: Deserializer<'de>>(self, decoder: D) -> Result<bool, D::Error> {
        match self {
            Self::Reached(_) => decoder.deserialize_map(self),
            _ => decoder.deserialize_seq(self),
        }
    }
}

impl<'de> Visitor<'de> for Lifecycle<'_> {
    type Value = bool;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("saved script or goal state")
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<bool, A::Error> {
        match self {
            Self::Entities(mut world) => {
                while let Some(id) = seq.next_element::<Uuid>()? {
                    if let Some(runtime) = world.as_deref_mut()
                        && let Some((_, _, instance)) = runtime
                            .instances
                            .iter_mut()
                            .find(|(_, key, instance)| *key == id && instance.active)
                    {
                        instance.pending_start = false;
                    }
                }
            }
            Self::Systems(mut world) => {
                while let Some(name) = seq.next_element::<&str>()? {
                    if let Some(runtime) = world.as_deref_mut()
                        && let Some(system) = runtime
                            .systems
                            .iter_mut()
                            .find(|s| s.definition.name == name)
                    {
                        system.started = true;
                    }
                }
            }
            Self::Achievements(mut world) => {
                while let Some(id) = seq.next_element::<Uuid>()? {
                    if let Some(runtime) = world.as_deref_mut()
                        && !runtime.events.restore_achievement(id)
                    {
                        return Ok(false);
                    }
                }
            }
            Self::Reached(_) => return Ok(false),
        }
        Ok(true)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<bool, A::Error> {
        let Self::Reached(mut world) = self else {
            return Ok(false);
        };
        while let Some((actor, id)) = map.next_entry::<Uuid, Uuid>()? {
            if let Some(runtime) = world.as_deref_mut()
                && let Some(handle) = runtime.resolve(actor)
                && let Some(goal) = runtime.goals.get_mut(handle)
            {
                goal.reached = goal.id == id;
            }
        }
        Ok(true)
    }
}

// World restoration depends on section order, while JSON object order is
// unspecified. Index slices once and feed the existing typed seeds in order.
const SECTIONS: [&str; 18] = [
    "version",
    "generation",
    "project",
    "schema",
    "scene",
    "variables",
    "tables",
    "component_types",
    "components",
    "visiting",
    "spawns",
    "next_spawn",
    "started_entities",
    "started_systems",
    "achievements",
    "reached",
    "direction",
    "logic",
];

struct OrderedSections<'de> {
    values: [&'de [u8]; SECTIONS.len()],
    index: usize,
}

impl<'de> MapAccess<'de> for OrderedSections<'de> {
    type Error = serde_json::Error;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Self::Error> {
        let Some(&key) = SECTIONS.get(self.index) else {
            return Ok(None);
        };
        seed.deserialize(serde::de::value::BorrowedStrDeserializer::new(key))
            .map(Some)
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(
        &mut self,
        seed: V,
    ) -> Result<V::Value, Self::Error> {
        let mut decoder = serde_json::Deserializer::from_slice(self.values[self.index]);
        self.index += 1;
        let value = seed.deserialize(&mut decoder)?;
        decoder.end()?;
        Ok(value)
    }
}

struct Snapshot<'a> {
    project: &'a Project,
    scratch: &'a mut super::super::progress::Scratch,
    component_rows: &'a [u8],
    target: Option<(&'a mut ReplayWorld, &'a Runtime)>,
    keys: &'a mut Vec<Uuid>,
}

impl<'de> Visitor<'de> for Snapshot<'_> {
    type Value = Option<u64>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("current save schema")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Option<u64>, A::Error> {
        let project = self.project;
        let Some(schema) = &project.settings.save else {
            return Ok(None);
        };
        // Require the same fields in the same order as Progress::capture.
        // Never skip an unknown or unsupported section and silently lose data.
        macro_rules! key {
            ($name:literal) => {
                if map.next_key::<&str>()? != Some($name) {
                    return Ok(None);
                }
            };
        }
        macro_rules! field {
            ($name:literal, $ty:ty) => {{
                key!($name);
                map.next_value::<$ty>()?
            }};
        }
        if field!("version", u32) != SAVE_VERSION {
            return Ok(None);
        }
        let generation = field!("generation", u64);
        if generation == 0 || field!("project", Uuid) != project.id {
            return Ok(None);
        }
        let from = field!("schema", u32);
        let steps = &schema.migrations[schema.migrations.partition_point(|m| m.from < from)..];
        if from == 0
            || schema.version.checked_sub(from) != Some(steps.len() as u32)
            || steps
                .iter()
                .enumerate()
                .any(|(i, step)| step.from != from + i as u32)
        {
            return Ok(None);
        }
        let mut scene = field!("scene", Uuid);
        for step in steps {
            scene = step.rename_scenes.get(&scene).copied().unwrap_or(scene);
        }
        if !project.scenes().any(|candidate| candidate.id == scene) {
            return Ok(None);
        }
        let mut world = match self.target {
            Some((spare, live)) => {
                if !spare.reset_for_scene(project, live, scene) {
                    return Ok(None);
                }
                Some(spare.0.as_mut())
            }
            None => None,
        };
        key!("variables");
        if !map.next_value_seed(Variables {
            steps,
            schema,
            destination: world.as_deref_mut().map(|w| &mut w.gameplay.values),
            keys: self.keys,
        })? {
            return Ok(None);
        }
        key!("tables");
        if !crate::game_state::read_selected_tables(
            &mut map,
            project,
            steps,
            world.as_deref_mut().map(|w| &mut w.gameplay.states),
        )? {
            return Ok(None);
        }

        let Some(next_id) =
            self.scratch
                .objects
                .read(&mut map, project, schema, steps, self.component_rows, world.as_deref_mut())?
        else {
            return Ok(None);
        };
        key!("started_entities");
        if !map.next_value_seed(Lifecycle::Entities(world.as_deref_mut()))? {
            return Ok(None);
        }
        key!("started_systems");
        if !map.next_value_seed(Lifecycle::Systems(world.as_deref_mut()))? {
            return Ok(None);
        }
        key!("achievements");
        if !map.next_value_seed(Lifecycle::Achievements(world.as_deref_mut()))? {
            return Ok(None);
        }
        key!("reached");
        if !map.next_value_seed(Lifecycle::Reached(world.as_deref_mut()))? {
            return Ok(None);
        }
        key!("direction");
        if !map.next_value_seed(self.scratch.direction.seed())? {
            return Ok(None);
        }
        key!("logic");
        if !map.next_value_seed(self.scratch.logic.seed())? {
            return Ok(None);
        }
        if map.next_key::<&str>()?.is_some() {
            return Ok(None);
        }
        if let Some(world) = world {
            world.gameplay.next_id = next_id;
            world
                .direction
                .restore(&world.authored, &self.scratch.direction);
            world.logic.restore(&world.authored, &self.scratch.logic);
        }
        Ok(Some(generation))
    }
}

impl Encoder {
    /// Validate a supported schema save and return its generation.
    /// An unsupported layout requires the compatibility reader.
    pub fn schema_generation(&mut self, project: &Project) -> Option<u64> {
        self.read_schema(project, None)
    }

    fn read_schema(
        &mut self,
        project: &Project,
        target: Option<(&mut ReplayWorld, &Runtime)>,
    ) -> Option<u64> {
        if !verify_envelope(&self.output, &mut self.payload)? {
            return None;
        }
        let values = super::external::json::fields(&self.payload, SECTIONS.map(str::as_bytes))?;
        let progress = self.progress.as_mut()?;
        if progress.project != project.id || project.settings.save.as_ref() != Some(&progress.schema) {
            return None;
        }
        let visitor = Snapshot {
            project,
            component_rows: values[SECTIONS.iter().position(|&key| key == "components")?],
            target,
            scratch: &mut progress.scratch,
            keys: &mut self.table_keys,
        };
        visitor
            .visit_map(OrderedSections { values, index: 0 })
            .ok()?
    }
}

impl ReplayWorld {
    /// Replace the live session only after validating the selected save in full.
    pub fn try_schema_progress(
        &mut self,
        project: &Project,
        generation: u64,
        live: &mut Runtime,
        encoder: &mut Encoder,
    ) -> bool {
        if encoder.read_schema(project, Some((self, live))) != Some(generation) {
            return false;
        }
        std::mem::swap(live, self.0.as_mut());
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::game_state::{Address, Field, Table, Value};
    use crate::gameplay::Variable;
    use crate::runtime::checkpoint::{Trace, restore};
    use serde_json::json;

    #[test]
    fn wide_saved_rows_reuse_staging_and_reopen() {
        let mut project = Project::new("Wide rows".into(), "empty").unwrap();
        project.components.insert(
            "Tags".into(),
            serde_json::from_value(json!({"fields":{
                "names":{"type":"list","item":{"type":"string"},"max":64,"default":[]}
            }})).unwrap(),
        );
        project.components.insert(
            "Count".into(),
            serde_json::from_value(json!({"fields":{
                "values":{"type":"list","item":{"type":"number"},"max":2,"default":[]}
            }})).unwrap(),
        );
        // Full per-row string reservations would exceed 8 MiB.
        for i in 0..36 {
            let mut entity = crate::Entity::empty(&format!("Row{i}"), [0.; 3]);
            entity.id = Uuid::from_u128(100 + i);
            entity.components = serde_json::from_value(json!({
                "Tags":{"names":[format!("항목{i}")]}, "Count":{"values":[1, 2]}
            })).unwrap();
            project.scene.entities.push(entity);
        }
        project.settings.save = Some(serde_json::from_value(json!({
            "version":1,"components":["Count","Tags"]
        })).unwrap());
        let bytes = Encoder::new(&project)
            .encode("", 3, &Trace::default(), &Runtime::new(&project).unwrap())
            .unwrap()
            .to_vec();
        for entity in &mut project.scene.entities {
            entity.components = serde_json::from_value(json!({
                "Tags":{"names":["바뀐 값"]}, "Count":{"values":[0]}
            })).unwrap();
        }
        let mut live = Runtime::new(&project).unwrap();
        live.prepare_deployment().unwrap();
        let mut encoder = Encoder::new(&project);
        encoder.prepare_worlds(&live);
        let (_, _, cold) = restore(&project, "", &bytes).unwrap();
        let mut spare = ReplayWorld::prepare(&project).unwrap().unwrap();
        for _ in 0..2 {
            let measured = allocation_counter::measure(|| {
                encoder.read_slot(bytes.as_slice()).unwrap();
                if encoder.schema_generation(&project) != Some(3)
                    || !spare.try_schema_progress(&project, 3, &mut live, &mut encoder)
                {
                    live = restore(&project, "", &bytes).unwrap().2;
                    live.prepare_deployment().unwrap();
                }
            });
            eprintln!("wide saved rows {measured:?}");
            assert_eq!((measured.count_total, measured.bytes_total), (0, 0));
            let saved = encoder.encode("", 4, &Trace::default(), &live).unwrap();
            let (generation, _, reopened) = restore(&project, "", saved).unwrap();
            assert_eq!(generation, 4);
            for e in &project.scene.entities {
                let record = |w: &Runtime| w.components.read(w.resolve(e.id).unwrap());
                assert_eq!(record(&reopened), record(&cold));
            }
        }
    }

    #[test]
    fn variable_renames_can_reverse_uuid_order() {
        let [first, second, third, fourth] = [1, 2, 3, 4].map(Uuid::from_u128);
        let mut project = Project::new("Migrated variables".into(), "empty").unwrap();
        for (id, name) in [(first, "first"), (second, "second")] {
            project.settings.game_variables.insert(
                id,
                Variable {
                    name: name.into(),
                    initial: 0.,
                },
            );
        }
        project.settings.save = Some(
            serde_json::from_value(json!({"version": 1, "variables": [first, second]})).unwrap(),
        );
        let mut old_world = Runtime::new(&project).unwrap();
        old_world.gameplay.values.insert(first, 17.);
        old_world.gameplay.values.insert(second, 29.);
        let bytes = Encoder::new(&project)
            .encode("", 3, &Trace::default(), &old_world)
            .unwrap()
            .to_vec();
        let first_var = project.settings.game_variables.remove(&first).unwrap();
        let second_var = project.settings.game_variables.remove(&second).unwrap();
        project.settings.game_variables.insert(fourth, first_var);
        project.settings.game_variables.insert(third, second_var);
        project.settings.save = Some(
            serde_json::from_value(json!({
                "version": 2,
                "variables": [third, fourth],
                "migrations": [{"from": 1, "rename_variables": {
                    (first.to_string()): fourth, (second.to_string()): third
                }}]
            }))
            .unwrap(),
        );
        let mut live = Runtime::new(&project).unwrap();
        live.gameplay.values.insert(third, 99.);
        live.gameplay.values.insert(fourth, 88.);
        live.prepare_deployment().unwrap();
        let mut spare = ReplayWorld::prepare(&project).unwrap().unwrap();
        let mut encoder = Encoder::new(&project);
        encoder.prepare_worlds(&live);
        let measured = allocation_counter::measure(|| {
            encoder.read_slot(bytes.as_slice()).unwrap();
            assert_eq!(encoder.schema_generation(&project), Some(3));
            assert!(spare.try_schema_progress(&project, 3, &mut live, &mut encoder));
        });
        assert_eq!((measured.count_total, measured.bytes_total), (0, 0));
        assert_eq!(live.game_variable(third), Some(29.));
        assert_eq!(live.game_variable(fourth), Some(17.));
    }

    #[test]
    fn dynamic_component_migration_reuses_storage_and_reopens() {
        let mut project = Project::new("Saved profile".into(), "empty").unwrap();
        project.components.insert(
            "Profile".into(),
            serde_json::from_value(json!({"fields":{
                "title":{"type":"string","default":""},
                "tags":{"type":"list","item":{"type":"string"},"max":3,"default":[]},
                "levels":{"type":"list","item":{"type":"number"},"max":3,"default":[]},
                "mode":{"type":"enum","options":["day","night"],"default":"day"},
                "point":{"type":"vec2","default":[0,0]},
                "tint":{"type":"color","default":[0,0,0,1]}
            }}))
            .unwrap(),
        );
        let mut entity = crate::Entity::empty("Player", [0.; 3]);
        entity.components = serde_json::from_value(json!({"Profile":{
            "title":"긴 이름\n\"별\"","tags":["하나","둘","셋"],
            "levels":[1,2,3],"mode":"night","point":[-1.5,2],"tint":[1,0.5,0,1]
        }}))
        .unwrap();
        let id = entity.id;
        project.scene.entities.push(entity);
        project.settings.save = Some(
            serde_json::from_value(json!({
                "version":1,"components":["Profile"]
            }))
            .unwrap(),
        );
        let save = |project: &Project| {
            let world = Runtime::new(project).unwrap();
            Encoder::new(project)
                .encode("", 3, &Trace::default(), &world)
                .unwrap()
                .to_vec()
        };
        let full = save(&project);
        let entity = project.scene.entities.last_mut().unwrap();
        let fields = entity.components.get_mut("Profile").unwrap();
        fields.insert("tags".into(), json!([]));
        fields.insert("levels".into(), json!([8]));
        fields.insert("title".into(), json!("x"));
        let short = save(&project);
        let fields = &mut project.components.get_mut("Profile").unwrap().fields;
        fields.insert(
            "added".into(),
            serde_json::from_value(json!({"type":"string","default":"기본값"})).unwrap(),
        );
        fields.insert("label".into(), fields["title"].clone());
        fields.remove("title");
        let fields = project
            .scene
            .entities
            .last_mut()
            .unwrap()
            .components
            .get_mut("Profile")
            .unwrap();
        fields.remove("title");
        fields.insert("label".into(), json!(""));
        fields.insert("added".into(), json!(""));
        project.settings.save = Some(
            serde_json::from_value(json!({
                "version":2,"components":["Profile"],"migrations":[
                    {"from":1,"rename_fields":{"Profile":{"title":"label"}}}
                ]
            }))
            .unwrap(),
        );
        let mut live = Runtime::new(&project).unwrap();
        live.prepare_deployment().unwrap();
        let mut spare = ReplayWorld::prepare(&project).unwrap().unwrap();
        let mut encoder = Encoder::new(&project);
        encoder.prepare_worlds(&live);
        let record = |world: &Runtime| world.components.read(world.resolve(id).unwrap());
        for bytes in [&full, &short, &full] {
            let (_, _, cold) = restore(&project, "", bytes).unwrap();
            let measured = allocation_counter::measure(|| {
                encoder.read_slot(bytes.as_slice()).unwrap();
                assert_eq!(encoder.schema_generation(&project), Some(3));
                assert!(spare.try_schema_progress(&project, 3, &mut live, &mut encoder));
            });
            eprintln!("dynamic restore {measured:?}");
            assert_eq!((measured.count_total, measured.bytes_total), (0, 0));
            assert_eq!(record(&live), record(&cold));
            assert_eq!(record(&live)["Profile"]["added"], "기본값");
            let saved = encoder.encode("", 4, &Trace::default(), &live).unwrap();
            let (generation, _, reopened) = restore(&project, "", saved).unwrap();
            assert_eq!(generation, 4);
            assert_eq!(record(&reopened), record(&cold));
        }

        let mut damaged: super::super::Envelope = serde_json::from_slice(&full).unwrap();
        let mut payload: serde_json::Value = serde_json::from_str(&damaged.payload).unwrap();
        payload["components"][id.to_string()]["Profile"]["levels"] = json!([1, 2, 3, 4]);
        damaged.payload = serde_json::to_string(&payload).unwrap();
        damaged.sha256 = super::super::sha(damaged.payload.as_bytes());
        let bad = serde_json::to_vec(&damaged).unwrap();
        assert!(restore(&project, "", &bad).is_err());
        let before = record(&live);
        let measured = allocation_counter::measure(|| {
            encoder.read_slot(bad.as_slice()).unwrap();
            assert_eq!(encoder.schema_generation(&project), None);
            assert!(!spare.try_schema_progress(&project, 3, &mut live, &mut encoder));
        });
        assert_eq!((measured.count_total, measured.bytes_total), (0, 0));
        assert_eq!(record(&live), before);
    }

    #[test]
    fn changed_component_selection_matches_owned_restore_and_reopens() {
        let mut project = Project::new("Component selection".into(), "empty").unwrap();
        for name in ["Removed", "Retired", "OldStats", "Shared"] {
            project.components.insert(
                name.into(),
                serde_json::from_value(json!({
                    "fields": {"value": {"type": "number", "default": 0}}
                }))
                .unwrap(),
            );
        }
        let mut actor = crate::Entity::empty("Actor", [0.; 3]);
        actor.components = serde_json::from_value(json!({
            "Removed": {"value": 11}, "Retired": {"value": 22}, "OldStats": {"value": 33}
        }))
        .unwrap();
        let id = actor.id;
        project.scene.entities.push(actor);
        project.settings.save = Some(
            serde_json::from_value(json!({
                "version": 1, "components": ["Removed", "Retired", "OldStats", "Shared"]
            }))
            .unwrap(),
        );
        let original = Runtime::new(&project).unwrap();
        let bytes = Encoder::new(&project)
            .encode("", 3, &Trace::default(), &original)
            .unwrap()
            .to_vec();

        project.components.remove("Removed");
        let component = project.components.remove("OldStats").unwrap();
        project.components.insert("Stats".into(), component.clone());
        project.components.insert("Added".into(), component);
        project.scene.entities[0].components = serde_json::from_value(json!({
            "Retired": {"value": 2}, "Stats": {"value": 3},
            "Shared": {"value": 4}, "Added": {"value": 5}
        }))
        .unwrap();
        let migration = json!({"from": 1, "rename_components": {
            "OldStats": "Stats", "OldAlias": "Stats", "OldRemoved": "Removed"
        }, "rename_fields": {"Removed": {"alias": "value"}}});
        project.components.insert("NeverSaved".into(), project.components["Stats"].clone());
        for selected in [
            json!(["Stats", "Shared", "Added"]),
            json!(["Stats", "Shared", "Retired", "Added", "NeverSaved"]),
            json!([]),
        ] {
            project.settings.save = Some(
                serde_json::from_value(json!({
                    "version": 2, "components": selected, "migrations": [migration]
                }))
                .unwrap(),
            );
            let (_, _, cold) = restore(&project, "", &bytes).unwrap();
            let mut live = Runtime::new(&project).unwrap();
            live.prepare_deployment().unwrap();
            let mut spare = ReplayWorld::prepare(&project).unwrap().unwrap();
            let mut encoder = Encoder::new(&project);
            encoder.prepare_worlds(&live);
            let measured = allocation_counter::measure(|| {
                encoder.read_slot(bytes.as_slice()).unwrap();
                assert_eq!(encoder.schema_generation(&project), Some(3));
                assert!(spare.try_schema_progress(&project, 3, &mut live, &mut encoder));
            });
            eprintln!("component_selection {selected} {measured:?}");
            assert_eq!((measured.count_total, measured.bytes_total), (0, 0));
            // Verify both saved fields and authored values outside the selection.
            let read = |world: &Runtime, name| {
                world.components.number(world.resolve(id).unwrap(), name, "value")
            };
            for name in ["Stats", "Shared", "Retired", "Added", "Removed", "NeverSaved"] {
                assert_eq!(read(&cold, name), read(&live, name), "{name}");
            }
            let saved = encoder.encode("", 4, &Trace::default(), &live).unwrap();
            assert_eq!(
                saved,
                Encoder::new(&project)
                    .encode("", 4, &Trace::default(), &cold)
                    .unwrap()
            );
            let (generation, _, reopened) = restore(&project, "", saved).unwrap();
            assert_eq!(generation, 4);
            for name in ["Stats", "Shared", "Retired", "Added", "Removed", "NeverSaved"] {
                assert_eq!(read(&live, name), read(&reopened, name), "{name}");
            }

            for (source, duplicate) in [
                (r#""OldStats","Removed""#, r#""OldAlias","OldStats","Removed""#),
                (r#""OldStats":"#, r#""OldRemoved":{},"OldStats":"#),
                (r#""Removed":{"value":"#, r#""Removed":{"alias":12,"value":"#),
            ] {
                let mut envelope: super::super::Envelope = serde_json::from_slice(&bytes).unwrap();
                assert!(envelope.payload.contains(source), "missing {source} in save");
                envelope.payload = envelope.payload.replacen(source, duplicate, 1);
                envelope.sha256 = super::super::sha(envelope.payload.as_bytes());
                let collision = serde_json::to_vec(&envelope).unwrap();
                assert!(restore(&project, "", &collision).is_err());
                let measured = allocation_counter::measure(|| {
                    encoder.read_slot(collision.as_slice()).unwrap();
                    assert_eq!(encoder.schema_generation(&project), None);
                    assert!(!spare.try_schema_progress(&project, 3, &mut live, &mut encoder));
                });
                assert_eq!((measured.count_total, measured.bytes_total), (0, 0));
                for name in ["Stats", "Shared", "Retired", "Added", "Removed", "NeverSaved"] {
                    assert_eq!(read(&live, name), read(&reopened, name), "{name}");
                }
            }
        }
    }

    #[test]
    fn renamed_component_fields_restore_in_prepared_world_and_reopen() {
        const OLD: &str = "OldStats";
        const NEW: &str = "NewStats";
        let mut project = Project::new("Migrated components".into(), "empty").unwrap();
        let old_fields = json!({
            "a_old": {"type": "number", "default": 0},
            "z_old": {"type": "number", "default": 0},
            "retired": {"type": "boolean", "default": false}
        });
        project.components.insert(
            OLD.into(),
            serde_json::from_value(json!({ "fields": old_fields })).unwrap(),
        );
        let mut entity = crate::Entity::empty("Stats", [0.; 3]);
        entity.components = serde_json::from_value(json!({
            OLD: {"a_old": 12, "z_old": 34, "retired": true},
        }))
        .unwrap();
        let id = entity.id;
        project.scene.entities.push(entity);
        project.settings.save =
            Some(serde_json::from_value(json!({"version": 1, "components": [OLD]})).unwrap());
        let old_world = Runtime::new(&project).unwrap();
        let bytes = Encoder::new(&project)
            .encode("", 3, &Trace::default(), &old_world)
            .unwrap()
            .to_vec();

        project.components.remove(OLD);
        project.components.insert(
            NEW.into(),
            serde_json::from_value(json!({
                "fields": {
                    "a_new": {"type": "number", "default": 0},
                    "z_new": {"type": "number", "default": 0},
                    "new_field": {"type": "number", "default": 5}
                }
            }))
            .unwrap(),
        );
        project.scene.entities.last_mut().unwrap().components =
            serde_json::from_value(json!({NEW: {"a_new": 1, "z_new": 2, "new_field": 0}})).unwrap();
        project.settings.save = Some(
            serde_json::from_value(json!({
                "version": 3,
                "components": [NEW],
                "migrations": [
                    {"from": 1, "rename_components": {OLD: "Intermediate"},
                     "rename_fields": {"Intermediate": {"a_old": "z_mid", "z_old": "a_mid"}}},
                    {"from": 2, "rename_components": {"Intermediate": NEW},
                     "rename_fields": {NEW: {"z_mid": "z_new", "a_mid": "a_new"}}}
                ]
            }))
            .unwrap(),
        );
        let verify = |world: &Runtime| {
            let handle = world.resolve(id).unwrap();
            assert_eq!(world.components.number(handle, NEW, "z_new"), Some(12.));
            assert_eq!(world.components.number(handle, NEW, "a_new"), Some(34.));
            assert_eq!(world.components.number(handle, NEW, "new_field"), Some(5.));
        };
        let (_, _, cold) = restore(&project, "", &bytes).unwrap();
        verify(&cold);
        let mut live = Runtime::new(&project).unwrap();
        live.prepare_deployment().unwrap();
        let mut spare = ReplayWorld::prepare(&project).unwrap().unwrap();
        let mut encoder = Encoder::new(&project);
        encoder.prepare_worlds(&live);
        let measured = allocation_counter::measure(|| {
            encoder.read_slot(bytes.as_slice()).unwrap();
            assert_eq!(encoder.schema_generation(&project), Some(3));
            assert!(spare.try_schema_progress(&project, 3, &mut live, &mut encoder));
        });
        eprintln!("component_migration {measured:?}");
        assert_eq!((measured.count_total, measured.bytes_total), (0, 0));
        verify(&live);

        // A source field with the same intermediate name as the renamed field
        // must fail before committing, including on repeated restores.
        let mut envelope: super::super::Envelope = serde_json::from_slice(&bytes).unwrap();
        envelope.payload = envelope.payload.replace("\"retired\":true", "\"z_mid\":88");
        envelope.sha256 = super::super::sha(envelope.payload.as_bytes());
        let collision = serde_json::to_vec(&envelope).unwrap();
        assert!(restore(&project, "", &collision).is_err());
        let measured = allocation_counter::measure(|| {
            encoder.read_slot(collision.as_slice()).unwrap();
            assert_eq!(encoder.schema_generation(&project), None);
            assert!(!spare.try_schema_progress(&project, 3, &mut live, &mut encoder));
        });
        assert_eq!((measured.count_total, measured.bytes_total), (0, 0));
        verify(&live);

        encoder.read_slot(bytes.as_slice()).unwrap();
        assert!(spare.try_schema_progress(&project, 3, &mut live, &mut encoder));
        let saved = encoder.encode("", 4, &Trace::default(), &live).unwrap();
        assert_eq!(
            saved,
            Encoder::new(&project)
                .encode("", 4, &Trace::default(), &cold)
                .unwrap()
        );
        let (generation, _, reopened) = restore(&project, "", saved).unwrap();
        assert_eq!(generation, 4);
        verify(&reopened);
    }

    #[test]
    fn current_schema_round_trips_selected_state_without_leaking_the_previous_world() {
        let mut project = Project::new("Selected".into(), "empty").unwrap();
        let score = Uuid::new_v4();
        let combo = Uuid::new_v4();
        for (id, name) in [(score, "score"), (combo, "combo")] {
            project.settings.game_variables.insert(
                id,
                Variable {
                    name: name.into(),
                    initial: 1.,
                },
            );
        }
        let address = Address {
            table: Uuid::new_v4(),
            row: Uuid::new_v4(),
            field: Uuid::new_v4(),
        };
        project.settings.state_tables.insert(
            address.table,
            Table {
                name: "inventory".into(),
                capacity: 2,
                fields: vec![Field {
                    id: address.field,
                    name: "keys".into(),
                    default: Value::Integer(0),
                }],
                initial_rows: [address.row].into(),
            },
        );
        project.settings.save = Some(
            serde_json::from_value(json!({
                "version": 1, "variables": [score], "tables": [address.table],
            }))
            .unwrap(),
        );
        let mut live = Runtime::new(&project).unwrap();
        live.prepare_deployment().unwrap();
        let mut spare = ReplayWorld::prepare(&project).unwrap().unwrap();
        let mut encoder = Encoder::new(&project);
        encoder.prepare_worlds(&live);
        live.gameplay.values.insert(score, 42.);
        live.gameplay.values.insert(combo, 12.);
        live.gameplay
            .states
            .write(address, Value::Integer(4))
            .unwrap();
        let bytes = encoder
            .encode("", 3, &Trace::default(), &live)
            .unwrap()
            .to_vec();
        let (_, _, cold) = restore(&project, "", &bytes).unwrap();
        assert_eq!(cold.game_variable(score), Some(42.));
        assert_eq!(cold.game_state(address), Some(Value::Integer(4)));
        assert_eq!(encoder.schema_generation(&project), Some(3));

        for _ in 0..3 {
            live.gameplay.values.insert(score, 99.);
            live.gameplay.values.insert(combo, 13.);
            live.gameplay
                .states
                .write(address, Value::Integer(9))
                .unwrap();
            assert!(!spare.try_schema_progress(&project, 2, &mut live, &mut encoder));
            assert_eq!(live.game_variable(score), Some(99.));
            assert_eq!(live.game_state(address), Some(Value::Integer(9)));
            assert!(spare.try_schema_progress(&project, 3, &mut live, &mut encoder));
            assert_eq!(live.game_variable(score), Some(42.));
            assert_eq!(live.game_variable(combo), Some(1.));
            assert_eq!(live.game_state(address), Some(Value::Integer(4)));
            assert_eq!(
                encoder.encode("", 3, &Trace::default(), &live).unwrap(),
                bytes
            );
        }
        // Producers may put version last and escape field names.
        let mut envelope: super::super::Envelope = serde_json::from_slice(&bytes).unwrap();
        let (version, rest) = envelope.payload[1..].split_once(',').unwrap();
        assert!(version.starts_with("\"version\""));
        envelope.payload = format!(
            "{{ {} , {} }}",
            rest.strip_suffix('}').unwrap(),
            version.replace("version", r"ver\u0073ion")
        );
        envelope.sha256 = super::super::sha(envelope.payload.as_bytes());
        encoder.output.clear();
        serde_json::to_writer(&mut encoder.output, &envelope).unwrap();
        let (_, _, cold) = restore(&project, "", &encoder.output).unwrap();
        live.gameplay.values.insert(score, 99.);
        let counts = allocation_counter::measure(|| {
            assert_eq!(encoder.schema_generation(&project), Some(3));
            assert!(spare.try_schema_progress(&project, 3, &mut live, &mut encoder));
        });
        assert_eq!((counts.count_total, counts.bytes_total), (0, 0));
        assert_eq!(live.game_variable(score), cold.game_variable(score));
        assert_eq!(live.game_state(address), cold.game_state(address));

        let mut later = project.clone();
        later.settings.save.as_mut().unwrap().version = 2;
        assert_eq!(encoder.schema_generation(&later), None);
        let mut unrelated = project.clone();
        unrelated.id = Uuid::new_v4();
        assert_eq!(encoder.schema_generation(&unrelated), None);
    }
}
