//! Component rows precede their prefab instances on the wire. Stage selected
//! prepared columns until all handles exist, then release memberships before
//! inserting any replacements, even when a table was previously full.
use super::component_values::SavedValue;
use super::{Node, Project, Runtime, Schema, Uuid};
use crate::save::Migration;
use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::value::RawValue;
use std::{collections::BTreeMap, fmt};

#[derive(Default)]
struct ColumnSet {
    declared: bool,
    field_count: usize,
    prepared_bytes: usize,
    members: Vec<Uuid>,
    values: Vec<SavedValue>,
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
            columns.declared = false;
            columns.members.clear();
        }
    }

    pub(super) fn prepare(&mut self, runtime: &Runtime, schema: &Schema) {
        self.clear();
        // Bound the extra staging storage even for projects with many sparse
        // component types. Larger snapshots still use the owned reader.
        let retained = self.types.values().map(|columns| columns.prepared_bytes).sum();
        let mut budget = crate::runtime::checkpoint::MAX_CHECKPOINT_BYTES.saturating_sub(retained);
        for name in &schema.components {
            if !self.types.contains_key(name) {
                self.types.insert(name.clone(), ColumnSet::default());
            }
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
                    let Some(definition) = runtime.component_definitions.get(name) else {
                        continue;
                    };
                    let columns = self.types.get_mut(name).unwrap();
                    let row_bytes = size_of::<Uuid>()
                        + definition.fields.values()
                            .map(|field| SavedValue::capacity_cost(&field.kind))
                            .sum::<usize>();
                    let current = columns.members.capacity();
                    let extra_rows = capacity.saturating_sub(current).min(budget / row_bytes);
                    let rows = current + extra_rows;
                    budget -= extra_rows * row_bytes;
                    columns.prepared_bytes += extra_rows * row_bytes;
                    columns.field_count = width;
                    columns.members.reserve_exact(rows);
                    columns.values.reserve_exact(rows * width - columns.values.len());
                    while columns.values.len() < rows * width {
                        columns.values.extend(definition.fields.values().map(SavedValue::prepare));
                    }
                }
            }
        }
    }

    pub(in crate::runtime) fn read<'de, A: MapAccess<'de>>(
        &mut self,
        map: &mut A,
        project: &Project,
        schema: &Schema,
        steps: &[Migration],
        mut world: Option<&mut Runtime>,
    ) -> Result<Option<u64>, A::Error> {
        self.clear();
        let mut last = 0;
        if map.next_key::<&str>()? != Some("component_types")
            || !map.next_value_seed(Section::Types(self, schema, steps))?
            || map.next_key::<&str>()? != Some("components")
            || !map.next_value_seed(Section::Rows(self, project, steps))?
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
                let width = columns.field_count;
                for (index, id) in columns.members.iter().enumerate() {
                    let Some(handle) = world.resolve(*id) else {
                        continue;
                    };
                    let values = &columns.values[index * width..(index + 1) * width];
                    match world.components.restore_selected(
                        handle, name, values.iter().map(|saved| &saved.value),
                    ) {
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
    Types(&'a mut Scratch, &'a Schema, &'a [Migration]),
    Rows(&'a mut Scratch, &'a Project, &'a [Migration]),
    Components(&'a mut Scratch, &'a Project, &'a [Migration], Uuid),
    Fields(
        &'a mut ColumnSet,
        &'a crate::ComponentDefinition,
        &'a [Migration],
        &'a str,
    ),
    Spawns(Spawns<'a>),
    Spawn(Spawns<'a>),
    Nodes(&'a crate::Prefab, Option<&'a mut Runtime>, usize),
}

impl<'de> DeserializeSeed<'de> for Section<'_> {
    type Value = bool;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<bool, D::Error> {
        match self {
            Self::Types(..) | Self::Spawns(_) | Self::Nodes(..) => d.deserialize_seq(self),
            _ => d.deserialize_map(self),
        }
    }
}

fn rename_component<'a>(mut name: &'a str, steps: &'a [Migration]) -> &'a str {
    for step in steps {
        if let Some(renamed) = step.rename_components.get(name) {
            name = renamed;
        }
    }
    name
}

fn rename_field<'a>(mut component: &'a str, mut field: &'a str, steps: &'a [Migration]) -> &'a str {
    for step in steps {
        if let Some(renamed) = step.rename_components.get(component) {
            component = renamed;
        }
        if let Some(renamed) = step
            .rename_fields
            .get(component)
            .and_then(|rules| rules.get(field))
        {
            field = renamed;
        }
    }
    field
}

// A visitor returning early inside a well-formed container makes serde_json
// report trailing input and allocate an error. Consume the rest before
// returning a domain error such as a migration collision.
fn reject_map<'de, A: MapAccess<'de>>(mut map: A, pending_value: bool) -> Result<bool, A::Error> {
    if pending_value {
        map.next_value::<IgnoredAny>()?;
    }
    while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
    Ok(false)
}

fn reject_seq<'de, A: SeqAccess<'de>>(mut seq: A) -> Result<bool, A::Error> {
    while seq.next_element::<IgnoredAny>()?.is_some() {}
    Ok(false)
}

impl<'de> Visitor<'de> for Section<'_> {
    type Value = bool;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ordered saved world objects")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<bool, A::Error> {
        match self {
            Self::Types(scratch, schema, steps) => {
                for _ in &schema.components {
                    let Some(source) = seq.next_element::<&str>()? else {
                        return Ok(false);
                    };
                    let name = rename_component(source, steps);
                    let Some(columns) = scratch.types.get_mut(name) else {
                        return reject_seq(seq);
                    };
                    if !schema.components.contains(name) || columns.declared {
                        return reject_seq(seq);
                    }
                    columns.declared = true;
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
        if seq.next_element::<IgnoredAny>()?.is_some() {
            return reject_seq(seq);
        }
        Ok(true)
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<bool, A::Error> {
        match self {
            Self::Rows(scratch, project, steps) => {
                while let Some(id) = map.next_key::<Uuid>()? {
                    if scratch.rows.len() == scratch.rows.capacity()
                        || scratch.rows.last().is_some_and(|&prev| prev >= id)
                    {
                        return reject_map(map, true);
                    }
                    scratch.rows.push(id);
                    if !map.next_value_seed(Section::Components(scratch, project, steps, id))? {
                        return reject_map(map, false);
                    }
                }
            }
            Self::Components(scratch, project, steps, id) => {
                while let Some(source) = map.next_key::<&str>()? {
                    let name = rename_component(source, steps);
                    let Some(columns) = scratch.types.get_mut(name) else {
                        return reject_map(map, true);
                    };
                    if !columns.declared
                        || columns.members.len() == columns.members.capacity()
                        || columns.members.last() == Some(&id)
                    {
                        return reject_map(map, true);
                    }
                    columns.members.push(id);
                    let Some(definition) = project.components.get(name) else {
                        return reject_map(map, true);
                    };
                    if !map.next_value_seed(Section::Fields(columns, definition, steps, source))? {
                        return reject_map(map, false);
                    }
                }
            }
            Self::Fields(columns, definition, steps, component) => {
                let width = definition.fields.len();
                // The project limits each component to 32 fields. Reserve room
                // for one row in the existing columns and keep source names on
                // the stack while checking migration collisions.
                let mut seen = [""; 32];
                let start = (columns.members.len() - 1) * width;
                let Some(values) = columns.values.get_mut(start..start + width) else {
                    return reject_map(map, false);
                };
                if width > seen.len() {
                    return reject_map(map, false);
                }
                for (value, field) in values.iter_mut().zip(definition.fields.values()) {
                    value.reset(field);
                }
                let mut count = 0;
                while let Some(source) = map.next_key::<&str>()? {
                    let name = rename_field(component, source, steps);
                    if count == seen.len() || seen[..count].contains(&name) {
                        return reject_map(map, true);
                    }
                    seen[count] = name;
                    count += 1;
                    let Some((index, (_, field))) = definition
                        .fields
                        .iter()
                        .enumerate()
                        .find(|(_, (key, _))| key.as_str() == name)
                    else {
                        map.next_value::<IgnoredAny>()?;
                        continue;
                    };
                    if !values[index].read(field, map.next_value::<&RawValue>()?) {
                        return reject_map(map, false);
                    }
                }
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
