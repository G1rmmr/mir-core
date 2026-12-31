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
        for id in &self.schema.variables {
            let Some((mut key, value)) = map.next_entry::<Uuid, f64>()? else {
                return Ok(false);
            };
            for step in self.steps {
                key = step.rename_variables.get(&key).copied().unwrap_or(key);
            }
            if key != *id || !crate::gameplay::valid_value(value) {
                return Ok(false);
            }
            if let Some(values) = &mut self.destination {
                let Some(slot) = values.get_mut(id) else {
                    return Ok(false);
                };
                *slot = value;
            }
        }
        Ok(map.next_key::<&str>()?.is_none())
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
    target: Option<(&'a mut ReplayWorld, &'a Runtime)>,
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
            || steps.iter().enumerate().any(|(i, step)| {
                step.from != from + i as u32
                    || !step.rename_components.is_empty()
                    || !step.rename_fields.is_empty()
            })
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
                .read(&mut map, project, schema, world.as_deref_mut())?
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
        let visitor = Snapshot {
            project,
            target,
            scratch: &mut self.progress.as_mut()?.scratch,
        };
        if !verify_envelope(&self.output, &mut self.payload)? {
            return None;
        }
        let values = super::external::json::fields(&self.payload, SECTIONS.map(str::as_bytes))?;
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
