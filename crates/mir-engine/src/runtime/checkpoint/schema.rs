//! Canonical, current-schema saves can populate a spare world directly. Older
//! versions and layouts that require migration stay with the compatibility reader.
use super::{
    Encoder, Project, ReplayWorld, Runtime, SAVE_VERSION, Uuid, external::verify_envelope,
};
use serde::de::{DeserializeSeed, Deserializer, MapAccess, Visitor};
use std::collections::BTreeMap;
use std::fmt;

struct Variables<'a> {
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
            let Some((key, value)) = map.next_entry::<&str, f64>()? else {
                return Ok(false);
            };
            if Uuid::try_parse(key).ok().as_ref() != Some(id)
                || !crate::gameplay::valid_value(value)
            {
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
        if generation == 0
            || field!("project", Uuid) != project.id
            || field!("schema", u32) != schema.version
            || !schema.components.is_empty()
        {
            return Ok(None);
        }
        let scene = field!("scene", Uuid);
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
            schema,
            destination: world.as_deref_mut().map(|w| &mut w.gameplay.values),
        })? {
            return Ok(None);
        }
        key!("tables");
        if !crate::game_state::read_selected_tables(
            &mut map,
            project,
            world.as_deref_mut().map(|w| &mut w.gameplay.states),
        )? {
            return Ok(None);
        }

        // These fields are present even when no entities have been spawned.
        // Nonempty memberships and live prefab instances require the full reader.
        field!("component_types", [(); 0]);
        if !field!("components", BTreeMap<Uuid, ()>).is_empty() {
            return Ok(None);
        }
        field!("visiting", [(); 0]);
        field!("spawns", [(); 0]);
        let next_id = field!("next_spawn", u64);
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
    /// Validate a canonical current-schema save and return its generation.
    /// An unsupported layout or a migration requires the compatibility reader.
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
        let mut decoder = serde_json::Deserializer::from_slice(&self.payload);
        let generation = decoder.deserialize_map(visitor).ok()??;
        decoder.end().ok()?;
        Some(generation)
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
        let mut later = project.clone();
        later.settings.save.as_mut().unwrap().version = 2;
        assert_eq!(encoder.schema_generation(&later), None);
        let mut unrelated = project.clone();
        unrelated.id = Uuid::new_v4();
        assert_eq!(encoder.schema_generation(&unrelated), None);
    }
}
