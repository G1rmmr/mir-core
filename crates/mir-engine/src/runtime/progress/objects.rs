//! Component rows precede their prefab instances on the wire. Stage selected
//! scalar columns until all handles exist, then release memberships before
//! inserting any replacements, even when a table was previously full.
use super::{Node, Project, Runtime, Schema, Uuid};
use serde::de::{DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::Value;
use std::{collections::BTreeMap, fmt};

#[derive(Default)]
struct ColumnSet {
    members: Vec<Uuid>,
    values: Vec<Value>,
}

#[derive(Default)]
pub(in crate::runtime) struct Scratch {
    rows: Vec<Uuid>,
    types: BTreeMap<String, ColumnSet>,
    parents: Vec<(Uuid, Uuid)>,
}

impl Scratch {
    fn clear(&mut self) {
        self.rows.clear();
        self.parents.clear();
        for columns in self.types.values_mut() {
            columns.members.clear();
            columns.values.clear();
        }
    }

    pub(super) fn prepare(&mut self, runtime: &Runtime, schema: &Schema) {
        self.clear();
        // Bound the extra staging storage even for projects with many sparse
        // component types. Larger snapshots still use the owned reader.
        let mut budget = crate::runtime::checkpoint::MAX_CHECKPOINT_BYTES;
        for columns in self.types.values() {
            budget = budget.saturating_sub(
                columns.members.capacity() * size_of::<Uuid>()
                    + columns.values.capacity() * size_of::<Value>(),
            );
        }
        for world in runtime.prepared_worlds() {
            if !schema.prefabs.is_empty() {
                self.parents.reserve_exact(world.spawn_slots());
            }
            if !schema.components.is_empty() {
                self.rows.reserve_exact(world.authored.entities.len());
            }
            for name in &schema.components {
                if let Some((capacity, width)) = world.components.saved_capacity(name) {
                    let columns = self.types.entry(name.clone()).or_default();
                    let extra = capacity.saturating_sub(columns.members.capacity())
                        * size_of::<Uuid>()
                        + (capacity * width).saturating_sub(columns.values.capacity())
                            * size_of::<Value>();
                    if extra > budget {
                        continue;
                    }
                    budget -= extra;
                    columns.members.reserve_exact(capacity);
                    columns.values.reserve_exact(capacity * width);
                }
            }
        }
    }

    pub(in crate::runtime) fn read<'de, A: MapAccess<'de>>(
        &mut self,
        map: &mut A,
        project: &Project,
        schema: &Schema,
        mut world: Option<&mut Runtime>,
    ) -> Result<Option<u64>, A::Error> {
        self.clear();
        let mut last = 0;
        if map.next_key::<&str>()? != Some("component_types")
            || !map.next_value_seed(Section::Types(schema))?
            || map.next_key::<&str>()? != Some("components")
            || !map.next_value_seed(Section::Rows(self, project, schema))?
            || map.next_key::<&str>()? != Some("visiting")
        {
            return Ok(None);
        }
        map.next_value::<[(); 0]>()?;
        if map.next_key::<&str>()? != Some("spawns")
            || !map.next_value_seed(Section::Spawns(Spawns {
                project,
                schema,
                world: world.as_deref_mut(),
                parents: &mut self.parents,
                last: &mut last,
            }))?
            || map.next_key::<&str>()? != Some("next_spawn")
        {
            return Ok(None);
        }
        let next = map.next_value::<u64>()?;
        if last > next {
            return Ok(None);
        }
        if let Some(world) = world {
            for &(id, parent) in &self.parents {
                world.change_parent(id, Some(parent));
            }
            for id in &self.rows {
                if let Some(handle) = world.resolve(*id)
                    && world.components.retain_members(handle, |name| {
                        !schema.components.contains(name)
                            || self
                                .types
                                .get(name)
                                .is_none_or(|c| c.members.binary_search(id).is_ok())
                    })
                {
                    world.membership_revision += 1;
                }
            }
            for (name, columns) in &self.types {
                if columns.members.is_empty() {
                    continue;
                }
                let width = columns.values.len() / columns.members.len();
                for (index, id) in columns.members.iter().enumerate() {
                    let Some(handle) = world.resolve(*id) else {
                        continue;
                    };
                    let values = &columns.values[index * width..(index + 1) * width];
                    match world.components.restore_selected(handle, name, values) {
                        Some(true) => world.membership_revision += 1,
                        Some(false) => (),
                        None => return Ok(None),
                    }
                }
            }
        }
        Ok(Some(next))
    }
}

struct Spawns<'a> {
    project: &'a Project,
    schema: &'a Schema,
    world: Option<&'a mut Runtime>,
    parents: &'a mut Vec<(Uuid, Uuid)>,
    last: &'a mut u64,
}

enum Section<'a> {
    Types(&'a Schema),
    Rows(&'a mut Scratch, &'a Project, &'a Schema),
    Components(&'a mut Scratch, &'a Project, &'a Schema, Uuid),
    Fields(&'a mut ColumnSet, &'a crate::ComponentDefinition),
    Spawns(Spawns<'a>),
    Spawn(Spawns<'a>),
    Nodes(&'a crate::Prefab, Option<&'a mut Runtime>, usize),
}

impl<'de> DeserializeSeed<'de> for Section<'_> {
    type Value = bool;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<bool, D::Error> {
        match self {
            Self::Types(_) | Self::Spawns(_) | Self::Nodes(..) => d.deserialize_seq(self),
            _ => d.deserialize_map(self),
        }
    }
}
impl<'de> Visitor<'de> for Section<'_> {
    type Value = bool;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ordered saved world objects")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<bool, A::Error> {
        match self {
            Self::Types(schema) => {
                for name in &schema.components {
                    if seq.next_element::<&str>()? != Some(name.as_str()) {
                        return Ok(false);
                    }
                }
            }
            Self::Spawns(mut state) => {
                while let Some(valid) = seq.next_element_seed(Section::Spawn(Spawns {
                    project: state.project,
                    schema: state.schema,
                    world: state.world.as_deref_mut(),
                    parents: state.parents,
                    last: state.last,
                }))? {
                    if !valid {
                        return Ok(false);
                    }
                }
                return Ok(true);
            }
            Self::Nodes(prefab, mut world, first) => {
                for (i, entity) in prefab.entities.iter().enumerate() {
                    let Some(node) = seq.next_element::<Node>()? else {
                        return Ok(false);
                    };
                    if node.source != entity.id {
                        return Ok(false);
                    }
                    if let Some(world) = world.as_deref_mut()
                        && node.restore(world, first + i).is_err()
                    {
                        return Ok(false);
                    }
                }
            }
            _ => return Ok(false),
        }
        Ok(seq.next_element::<serde::de::IgnoredAny>()?.is_none())
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<bool, A::Error> {
        match self {
            Self::Rows(scratch, project, schema) => {
                while let Some(id) = map.next_key::<Uuid>()? {
                    if scratch.rows.len() == scratch.rows.capacity()
                        || scratch.rows.last().is_some_and(|&prev| prev >= id)
                    {
                        return Ok(false);
                    }
                    scratch.rows.push(id);
                    if !map.next_value_seed(Section::Components(scratch, project, schema, id))? {
                        return Ok(false);
                    }
                }
            }
            Self::Components(scratch, project, schema, id) => {
                while let Some(name) = map.next_key::<&str>()? {
                    let Some(columns) = scratch.types.get_mut(name) else {
                        return Ok(false);
                    };
                    if !schema.components.contains(name)
                        || columns.members.len() == columns.members.capacity()
                        || columns.members.last() == Some(&id)
                    {
                        return Ok(false);
                    }
                    columns.members.push(id);
                    let Some(definition) = project.components.get(name) else {
                        return Ok(false);
                    };
                    if !map.next_value_seed(Section::Fields(columns, definition))? {
                        return Ok(false);
                    }
                }
            }
            Self::Fields(columns, definition) => {
                for (name, field) in &definition.fields {
                    if map.next_key::<&str>()? != Some(name.as_str())
                        || columns.values.len() == columns.values.capacity()
                    {
                        return Ok(false);
                    }
                    let value = match field.kind {
                        crate::FieldType::Number => Value::Number(map.next_value()?),
                        crate::FieldType::Boolean => Value::Bool(map.next_value()?),
                        _ => return Ok(false),
                    };
                    if field.validate_value(&value).is_err() {
                        return Ok(false);
                    }
                    columns.values.push(value);
                }
                return Ok(map.next_key::<&str>()?.is_none());
            }
            Self::Spawn(mut state) => {
                if map.next_key::<&str>()? != Some("prefab") {
                    return Ok(false);
                }
                let id = map.next_value::<Uuid>()?;
                if !state.schema.prefabs.contains(&id) || map.next_key::<&str>()? != Some("serial")
                {
                    return Ok(false);
                }
                let Some(prefab) = state.project.prefabs.get(&id) else {
                    return Ok(false);
                };
                let serial = map.next_value::<u64>()?;
                let rows = prefab.entities.len();
                if serial <= *state.last || rows == 0 || map.next_key::<&str>()? != Some("parent") {
                    return Ok(false);
                }
                let Some(last) = serial.checked_add(rows as u64 - 1) else {
                    return Ok(false);
                };
                *state.last = last;
                let parent = map.next_value::<Option<Uuid>>()?;
                if map.next_key::<&str>()? != Some("nodes") {
                    return Ok(false);
                }
                let mut first = 0;
                if let Some(world) = state.world.as_deref_mut() {
                    let Ok(slot) = world.admit_spawn(id, serial, rows) else {
                        return Ok(false);
                    };
                    first = slot.first_row as usize;
                    if let Some(parent) = parent {
                        if state.parents.len() == state.parents.capacity() {
                            return Ok(false);
                        }
                        state
                            .parents
                            .push((world.authored.entities[first].id, parent));
                    }
                }
                return Ok(map.next_value_seed(Section::Nodes(
                    prefab,
                    state.world.as_deref_mut(),
                    first,
                ))? && map.next_key::<&str>()?.is_none());
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}
