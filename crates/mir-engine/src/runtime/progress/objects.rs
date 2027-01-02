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
    streamed: bool,
    overflow: Vec<String>,
    funded: usize,
    needed: usize,
    members: Vec<Uuid>,
    values: Vec<SavedValue>,
}

impl ColumnSet {
    fn apply(&self, world: &mut Runtime, name: &str, id: Uuid, row: usize) -> Option<()> {
        if let Some(handle) = world.resolve(id) {
            let start = row * self.field_count;
            let values = self.values.get(start..start + self.field_count)?;
            if world.components.restore_selected(
                handle, name, values.iter().map(|saved| &saved.value),
            )? {
                world.membership_revision += 1;
            }
        }
        Some(())
    }
}

#[derive(Default)]
pub(in crate::runtime) struct Scratch {
    rows: Vec<Uuid>,
    types: BTreeMap<String, ColumnSet>,
    migration_targets: BTreeMap<String, usize>,
    type_group: usize,
    parents: Vec<(Uuid, Uuid)>,
}

impl Scratch {
    fn clear(&mut self) {
        self.rows.clear();
        self.parents.clear();
        self.type_group = 0;
        for group in self.migration_targets.values_mut() {
            *group = 0;
        }
        for columns in self.types.values_mut() {
            columns.declared = false;
            columns.members.clear();
        }
    }

    pub(super) fn prepare(&mut self, runtime: &Runtime, schema: &Schema) {
        self.clear();
        for (index, step) in schema.migrations.iter().enumerate() {
            for renamed in step.rename_components.values() {
                let target = rename_component(renamed, &schema.migrations[index + 1..]);
                if !self.migration_targets.contains_key(target) {
                    self.migration_targets.insert(target.to_owned(), 0);
                }
            }
        }
        // Bound the extra staging storage even for projects with many sparse
        // component types. If the widest possible rows would exceed it,
        // retain the member IDs and a single reusable row instead.
        let retained = self.types.values().map(|columns| columns.prepared_bytes).sum();
        let mut budget = crate::runtime::checkpoint::MAX_CHECKPOINT_BYTES.saturating_sub(retained);
        let mut needed = 0usize;
        for name in &schema.components {
            if !self.types.contains_key(name) {
                self.types.insert(name.clone(), ColumnSet::default());
            }
            let columns = self.types.get_mut(name).unwrap();
            let Some(definition) = runtime.component_definitions.get(name) else { continue };
            let missing: usize = runtime.prepared_worlds()
                .map(|world| world.components.missing_saved_strings(name, definition))
                .sum();
            columns.needed = missing.saturating_mul(2).saturating_sub(columns.funded);
            needed = needed.saturating_add(columns.needed);
        }
        // Stream rows when retaining all their values would crowd out
        // destination buffers. Account for every type before sizing any.
        let reserve = needed.saturating_mul(4096 + size_of::<String>());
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
                    let payload = definition.fields.values()
                        .map(|field| SavedValue::capacity_cost(&field.kind))
                        .sum::<usize>();
                    let current = columns.members.capacity();
                    if capacity <= current {
                        continue;
                    }
                    let ids = (capacity - current) * size_of::<Uuid>();
                    let full = ids + (capacity - current) * payload;
                    let streamed = columns.streamed || full > budget.saturating_sub(reserve);
                    let cost = if streamed {
                        ids + if current == 0 { payload } else { 0 }
                    } else {
                        full
                    };
                    if cost > budget {
                        continue;
                    }
                    budget -= cost;
                    columns.prepared_bytes += cost;
                    columns.field_count = width;
                    columns.streamed = streamed;
                    columns.members.reserve_exact(capacity);
                    let slots = if streamed { width } else { capacity * width };
                    columns.values.reserve_exact(slots.saturating_sub(columns.values.len()));
                    while columns.values.len() < slots {
                        columns.values.extend(definition.fields.values().map(SavedValue::prepare));
                    }
                }
            }
        }
        // All selected types share the remaining bytes per missing slot.
        // A transferred buffer stays in a world, so do not fund it twice.
        if needed == 0 {
            return;
        }
        let bytes = (budget / needed).saturating_sub(size_of::<String>()).min(4096);
        if bytes == 0 {
            return;
        }
        for columns in self.types.values_mut() {
            let wanted = columns.needed;
            columns.prepared_bytes += wanted * (bytes + size_of::<String>());
            columns.funded += wanted;
            columns.overflow.reserve_exact(wanted);
            columns.overflow.resize_with(columns.overflow.len() + wanted, || String::with_capacity(bytes));
        }
    }

    pub(in crate::runtime) fn read<'de, A: MapAccess<'de>>(
        &mut self,
        map: &mut A,
        project: &Project,
        schema: &Schema,
        steps: &[Migration],
        component_rows: &[u8],
        mut world: Option<&mut Runtime>,
    ) -> Result<Option<u64>, A::Error> {
        self.clear();
        if self.migration_targets.is_empty() && steps.iter().any(|s| !s.rename_components.is_empty()) {
            return Ok(None);
        }
        let mut last = 0;
        if map.next_key::<&str>()? != Some("component_types")
            || !map.next_value_seed(Section::Types(self, schema, steps))?
            || map.next_key::<&str>()? != Some("components")
            || !map.next_value_seed(Section::Rows(self, project, steps, None))?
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
                        self.types.get(name).is_none_or(|columns| {
                            !columns.declared || columns.members.binary_search(id).is_ok()
                        })
                    })
                {
                    world.membership_revision += 1;
                }
            }
            for (name, columns) in &mut self.types {
                if columns.funded > 0 && !columns.members.is_empty() {
                    let Some(definition) = project.components.get(name) else { return Ok(None) };
                    world.components.supply_saved_strings(name, definition, &mut columns.overflow);
                }
            }
            // Membership removals must precede all insertions. Only wide saves
            // need another walk over the original, already validated bytes.
            if self.types.values().any(|c| c.streamed && !c.members.is_empty()) {
                let mut decoder = serde_json::Deserializer::from_slice(component_rows);
                if !Section::Rows(self, project, steps, Some(world))
                    .deserialize(&mut decoder).unwrap_or(false)
                {
                    return Ok(None);
                }
            }
            for (name, columns) in &self.types {
                if columns.streamed || columns.members.is_empty() {
                    continue;
                }
                for (index, &id) in columns.members.iter().enumerate() {
                    if columns.apply(world, name, id, index).is_none() {
                        return Ok(None);
                    }
                }
            }
        }
        Ok(Some(next))
    }

    // Two distinct names that merge at any step have the same final name,
    // which must be a migration target. Track only those names so the set of
    // retired types can exceed the current project's component capacity.
    fn mark_type(&mut self, name: &str) -> bool {
        let Some(group) = self.migration_targets.get_mut(name) else {
            return true;
        };
        let repeated = *group == self.type_group;
        *group = self.type_group;
        !repeated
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
    Rows(&'a mut Scratch, &'a Project, &'a [Migration], Option<&'a mut Runtime>),
    Components(&'a mut Scratch, &'a Project, &'a [Migration], Uuid, Option<&'a mut Runtime>),
    Fields(
        &'a mut ColumnSet,
        &'a crate::ComponentDefinition,
        &'a [Migration],
        &'a str,
    ),
    IgnoredFields(&'a [Migration], &'a str),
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
                scratch.type_group += 1;
                while let Some(source) = seq.next_element::<&str>()? {
                    let name = rename_component(source, steps);
                    if !scratch.mark_type(name) {
                        return reject_seq(seq);
                    }
                    if schema.components.contains(name) {
                        let Some(columns) = scratch.types.get_mut(name) else {
                            return reject_seq(seq);
                        };
                        if columns.declared {
                            return reject_seq(seq);
                        }
                        columns.declared = true;
                    }
                }
                return Ok(true);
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
            Self::Rows(scratch, project, steps, mut apply) => {
                let restore_memberships = scratch.types.values().any(|columns| columns.declared);
                let mut previous = None;
                while let Some(id) = map.next_key::<Uuid>()? {
                    if previous.is_some_and(|prev| prev >= id) {
                        return reject_map(map, true);
                    }
                    previous = Some(id);
                    if restore_memberships && apply.is_none() {
                        if scratch.rows.len() == scratch.rows.capacity() {
                            return reject_map(map, true);
                        }
                        scratch.rows.push(id);
                    }
                    if !map.next_value_seed(Section::Components(scratch, project, steps, id, apply.as_deref_mut()))? {
                        return reject_map(map, false);
                    }
                }
            }
            Self::Components(scratch, project, steps, id, mut apply) => {
                scratch.type_group += 1;
                while let Some(source) = map.next_key::<&str>()? {
                    let name = rename_component(source, steps);
                    if !scratch.mark_type(name) {
                        return reject_map(map, true);
                    }
                    let Some(columns) = scratch.types.get_mut(name).filter(|c| c.declared) else {
                        if !map.next_value_seed(Section::IgnoredFields(steps, source))? {
                            return reject_map(map, false);
                        }
                        continue;
                    };
                    if apply.is_none() {
                        if columns.members.len() == columns.members.capacity()
                            || columns.members.last() == Some(&id)
                        {
                            return reject_map(map, true);
                        }
                        columns.members.push(id);
                    } else if !columns.streamed {
                        if !map.next_value_seed(Section::IgnoredFields(steps, source))? {
                            return reject_map(map, false);
                        }
                        continue;
                    }
                    let Some(definition) = project.components.get(name) else {
                        return reject_map(map, true);
                    };
                    if !map.next_value_seed(Section::Fields(columns, definition, steps, source))? {
                        return reject_map(map, false);
                    }
                    if let Some(world) = apply.as_deref_mut()
                        && columns.apply(world, name, id, 0).is_none()
                    {
                        return reject_map(map, false);
                    }
                }
            }
            Self::IgnoredFields(steps, component) => {
                let mut seen = [""; 32];
                let mut count = 0;
                while let Some(source) = map.next_key::<&str>()? {
                    let name = rename_field(component, source, steps);
                    if count == seen.len() || seen[..count].contains(&name) {
                        return reject_map(map, true);
                    }
                    seen[count] = name;
                    count += 1;
                    map.next_value::<IgnoredAny>()?;
                }
            }
            Self::Fields(columns, definition, steps, component) => {
                let width = definition.fields.len();
                // The project limits each component to 32 fields. Reserve room
                // for one row in the existing columns and keep source names on
                // the stack while checking migration collisions.
                let mut seen = [""; 32];
                let start = if columns.streamed { 0 } else { (columns.members.len() - 1) * width };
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
