//! Runtime storage for user-defined components. Each field has a packed column: typed for
//! numbers, booleans and strings, JSON values for the structured types (vectors, colors,
//! references, enums and lists). Prepare string and list capacity at load and keep
//! inactive rows as spares. Structured columns park string buffers
//! when references become null or lists shrink, within the preparation budget.
//!
//! Maps of component values (script drafts, carry slots, presentation entities) park the
//! entries of components an entity lost in a [`ComponentSpares`] pool and take them back
//! when it gains a component of that name, so a membership change reuses the name and the
//! field map instead of allocating them.
use crate::{
    ComponentDefinition, ComponentValues, Entity, FieldType,
    storage::{CapacityError, EntityId, GenerationalPool, SparseSet},
};
use serde_json::{Number, Value};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone)]
enum Column {
    Number(Vec<Number>),
    Boolean(Vec<bool>),
    Text(Vec<String>),
    Json(Vec<Value>, Vec<String>),
}

type Fields = BTreeMap<String, Value>;

// A schema can have thousands of legal rows, each with many 4 KiB strings.
// Limit speculative growth separately for columns, drafts, presentation and
// the entire transfer scratch. This is a payload budget, not an allocator or
// a limit on legal game data. Exhaustion falls back to normal growing copies.
pub(super) struct Preparation(usize);

impl Default for Preparation {
    fn default() -> Self {
        Self(4 * 1024 * 1024)
    }
}

impl Preparation {
    fn spend(&mut self, bytes: usize) -> bool {
        if bytes > self.0 {
            return false;
        }
        self.0 -= bytes;
        true
    }

    fn text(&mut self, value: &mut String, limit: usize) {
        if self.spend(limit.saturating_sub(value.capacity())) {
            value.reserve_exact(limit.saturating_sub(value.len()));
        }
    }

    pub(super) fn value(&mut self, value: &mut Value, kind: &FieldType) {
        match (value, kind) {
            (Value::String(s), FieldType::String) => self.text(s, 4096),
            (Value::String(s), FieldType::Enum(options)) => {
                self.text(s, options.iter().map(String::len).max().unwrap_or(0));
            }
            (Value::String(s), FieldType::Asset(crate::AssetKind::Sound)) => self.text(s, 1024),
            (Value::Array(items), FieldType::List { item, max }) => {
                let limit = usize::from(*max);
                if self.spend(limit.saturating_sub(items.capacity()) * size_of::<Value>()) {
                    items.reserve_exact(limit.saturating_sub(items.len()));
                }
                for entry in items {
                    self.value(entry, item);
                }
            }
            _ => {}
        }
    }

    fn fields(&mut self, fields: &mut Fields, definition: &ComponentDefinition) {
        for (name, value) in fields {
            self.value(value, &definition.fields[name].kind);
        }
    }

    // A BTreeMap keeps its root when its last entry is removed. Do this once
    // during preparation, never put a dummy component in the simulation.
    pub(super) fn empty_map(&mut self, values: &mut ComponentValues) {
        if values.is_empty() && self.spend(1024) {
            values.insert(String::new(), BTreeMap::new());
            values.pop_first();
        }
    }
}

fn payload(value: &Value) -> usize {
    match value {
        Value::String(s) => s.len(),
        Value::Array(items) => {
            items.len() * size_of::<Value>() + items.iter().map(payload).sum::<usize>()
        }
        _ => 0,
    }
}

// Account for the default payload and estimate the cost of map nodes/keys
// before cloning even the first entry of a pool.
fn entry_cost(definition: &ComponentDefinition) -> usize {
    1024 + definition
        .fields
        .values()
        .map(|field| 128 + payload(&field.default))
        .sum::<usize>()
}

/// Keep a separate stack per definition. A burst of removals of one type
/// must not evict all the prepared entries of another type.
#[derive(Default)]
pub(crate) struct ComponentSpares(BTreeMap<String, Vec<(String, Fields)>>);

impl ComponentSpares {
    pub(super) fn for_definitions(
        definitions: &BTreeMap<String, ComponentDefinition>,
        preparation: &mut Preparation,
    ) -> Self {
        let mut pools = BTreeMap::new();
        for (name, definition) in definitions {
            let mut pool = Vec::with_capacity(2);
            if preparation.spend(entry_cost(definition)) {
                let mut fields: Fields = definition
                    .fields
                    .iter()
                    .map(|(key, field)| (key.clone(), field.default.clone()))
                    .collect();
                preparation.fields(&mut fields, definition);
                pool.push((name.clone(), fields));
            }
            pools.insert(name.clone(), pool);
        }
        Self(pools)
    }

    pub(crate) fn is_ready(&self) -> bool {
        !self.0.is_empty()
    }

    pub(crate) fn park(&mut self, entry: (String, Fields)) {
        if let Some(pool) = self.0.get_mut(&entry.0)
            && pool.len() < pool.capacity()
        {
            pool.push(entry);
        }
    }

    pub(crate) fn take(&mut self, name: &str) -> Option<(String, Fields)> {
        self.0.get_mut(name)?.pop()
    }

    /// Removes the entries `keep` rejects from `values` and parks them.
    pub(crate) fn retain(
        &mut self,
        values: &mut ComponentValues,
        mut keep: impl FnMut(&str) -> bool,
    ) {
        for entry in values.extract_if(.., |name, _| !keep(name)) {
            self.park(entry);
        }
    }
}

/// Sets `fields` to `defaults`, reusing its strings and arrays when both have the same
/// fields.
pub(crate) fn reset_fields(
    fields: &mut BTreeMap<String, Value>,
    defaults: &BTreeMap<String, Value>,
) {
    if fields.len() == defaults.len() && fields.keys().eq(defaults.keys()) {
        for (to, from) in fields.values_mut().zip(defaults.values()) {
            copy_value(from, to);
        }
    } else {
        fields.clone_from(defaults);
    }
}

/// Detach order can put a short list in front of a long one. Exchange only
/// inactive buffers before copying, so truncation doesn't drop strings that
/// another node needs when it returns. The usual equal-length case never scans.
fn reuse_list<'a>(from: &Value, to: &mut Value, spares: impl Iterator<Item = &'a mut Value>) {
    if let (Value::Array(source), Value::Array(current)) = (from, to)
        && source.len() != current.len()
        && let Some(other) = spares
            .filter_map(Value::as_array_mut)
            .find(|items| items.len() == source.len())
    {
        std::mem::swap(current, other);
    }
}

/// Copies `from` into `to`, reusing `to`'s strings and arrays.
fn copy_value(from: &Value, to: &mut Value) {
    match (from, to) {
        (Value::String(from), Value::String(to)) => to.clone_from(from),
        (Value::Array(from), Value::Array(to)) => {
            to.truncate(from.len());
            for (from, to) in from.iter().zip(to.iter_mut()) {
                copy_value(from, to);
            }
            to.extend(from[to.len()..].iter().cloned());
        }
        (from, to) => *to = from.clone(),
    }
}

// A single field has a single string bound, including each list item.
// Keep unused buffers outside the JSON value so null and list length remain
// observable without exposing spare entries to scripts or serialization.
pub(super) fn prepare_strings(
    values: &[Value],
    kind: &FieldType,
    idle: &mut Vec<String>,
    budget: &mut Preparation,
) {
    prepare_string_pool(values, kind, idle, budget, false);
}

fn prepare_string_pool(
    values: &[Value],
    kind: &FieldType,
    idle: &mut Vec<String>,
    budget: &mut Preparation,
    partial: bool,
) {
    let (item, count) = match kind {
        FieldType::List { item, max } => (item.as_ref(), usize::from(*max)),
        FieldType::Entity | FieldType::Asset(_) => (kind, 1),
        _ => return,
    };
    let Some(bytes) = text_capacity(item) else {
        return;
    };
    let total = values.len().saturating_mul(count);
    let active: usize = values
        .iter()
        .map(|v| match v {
            Value::Array(items) => items.iter().filter(|i| i.is_string()).count(),
            Value::String(_) => 1,
            _ => 0,
        })
        .sum();
    let missing = total.saturating_sub(active + idle.len());
    let slots = total.saturating_sub(idle.capacity());
    let cost = slots
        .saturating_mul(size_of::<String>())
        .saturating_add(missing.saturating_mul(bytes));
    if budget.spend(cost) {
        idle.reserve_exact(total.saturating_sub(idle.len()));
        idle.resize_with(idle.len() + missing, || String::with_capacity(bytes));
    } else if partial {
        // A save can return every string to this pool on the next rewind,
        // including buffers transferred from the checkpoint scratch.
        if !budget.spend(slots * size_of::<String>()) {
            return;
        }
        let additional = missing.min(budget.0.checked_div(bytes).unwrap_or(missing));
        budget.0 -= additional * bytes;
        idle.reserve_exact(total.saturating_sub(idle.len()));
        idle.resize_with(idle.len() + additional, || String::with_capacity(bytes));
    }
}

pub(super) fn text_capacity(kind: &FieldType) -> Option<usize> {
    match kind {
        FieldType::String => Some(4096),
        FieldType::Enum(labels) => labels.iter().map(String::len).max(),
        FieldType::Asset(crate::AssetKind::Sound) => Some(1024),
        FieldType::Entity | FieldType::Asset(_) => Some(36),
        _ => None,
    }
}

pub(super) fn park_string(value: Value, idle: &mut Vec<String>) {
    if let Value::String(mut text) = value
        && idle.len() < idle.capacity()
    {
        text.clear();
        idle.push(text);
    }
}

pub(super) fn truncate_entries(entries: &mut Vec<Value>, len: usize, idle: &mut Vec<String>) {
    if idle.capacity() == 0 {
        entries.truncate(len);
        return;
    }
    while entries.len() > len {
        park_string(entries.pop().unwrap(), idle);
    }
}

pub(super) fn copy_structured(from: &Value, to: &mut Value, idle: &mut Vec<String>) {
    match (from, to) {
        (Value::Array(src), Value::Array(dst)) => {
            truncate_entries(dst, src.len(), idle);
            dst.resize(src.len(), Value::Null);
            for (src, dst) in src.iter().zip(dst) {
                copy_structured(src, dst, idle);
            }
        }
        (Value::String(src), dst @ Value::Null) => {
            let mut text = idle.pop().unwrap_or_default();
            text.push_str(src);
            *dst = Value::String(text);
        }
        (Value::Null, dst @ Value::String(_)) => park_string(dst.take(), idle),
        (src, dst) => copy_value(src, dst),
    }
}

// Restore a value from its actual size when the column budget did not
// cover every row at its declared maximum. Keep string buffers available
// for rewind, including those removed by a shorter list or a null reference.
fn restore_structured(
    from: &Value,
    to: &mut Value,
    idle: &mut Vec<String>,
) -> Option<()> {
    let find_buffer =
        |text: &str, idle: &[String]| idle.iter().rposition(|buf| buf.capacity() >= text.len());
    match (from, to) {
        (Value::Array(src), Value::Array(dst)) => {
            if src.len() > dst.capacity() {
                return None;
            }
            if src.len() < dst.len() {
                let parked = dst[src.len()..].iter().filter(|v| v.is_string()).count();
                if parked > idle.capacity() - idle.len() {
                    return None;
                }
                truncate_entries(dst, src.len(), idle);
            }
            for (src, dst) in src.iter().zip(dst.iter_mut()) {
                restore_structured(src, dst, idle)?;
            }
            for src in &src[dst.len()..] {
                let mut entry = Value::Null;
                restore_structured(src, &mut entry, idle)?;
                dst.push(entry);
            }
        }
        (Value::Array(src), dst @ Value::Null) if src.is_empty() => *dst = Value::Array(Vec::new()),
        (Value::String(src), Value::String(dst)) => {
            if src.len() > dst.capacity() {
                let slot = find_buffer(src, idle)?;
                std::mem::swap(dst, &mut idle[slot]);
                idle[slot].clear();
            }
            dst.clear();
            dst.push_str(src);
        }
        (Value::String(src), dst @ Value::Null) => {
            let mut text = if let Some(slot) = find_buffer(src, idle) {
                idle.swap_remove(slot)
            } else if src.is_empty() {
                String::new()
            } else {
                return None;
            };
            text.push_str(src);
            *dst = Value::String(text);
        }
        (Value::Null, dst @ Value::String(_)) => {
            if idle.len() == idle.capacity() {
                return None;
            }
            park_string(dst.take(), idle);
        }
        (Value::Null, Value::Null) => {}
        (Value::Bool(src), dst) => *dst = Value::Bool(*src),
        (Value::Number(src), dst) => *dst = Value::Number(src.clone()),
        _ => return None,
    }
    Some(())
}

impl Column {
    fn saved_strings(&self, kind: &FieldType) -> Option<(usize, usize)> {
        let Self::Json(values, idle) = self else { return None };
        let FieldType::List { item, max } = kind else { return None };
        if !matches!(item.as_ref(), FieldType::String) {
            return None;
        }
        let total = values.len() * usize::from(*max);
        let active: usize = values.iter().filter_map(Value::as_array).map(Vec::len).sum();
        Some((total, total.saturating_sub(active + idle.len())))
    }

    fn prepared_for_save(&self, kind: &FieldType, rows: usize) -> bool {
        match self {
            Self::Number(_) | Self::Boolean(_) => true,
            Self::Text(values) => values
                .get(..rows)
                .is_some_and(|values| values.iter().all(|text| text.capacity() >= 4096)),
            Self::Json(values, idle) => {
                let Some(values) = values.get(..rows) else {
                    return false;
                };
                let (item, count) = match kind {
                    FieldType::List { item, max } => (item.as_ref(), usize::from(*max)),
                    FieldType::Vec2 | FieldType::Color => return true,
                    _ => (kind, 1),
                };
                if matches!(kind, FieldType::List { .. })
                    && values.iter().any(|v| {
                        v.as_array().is_none_or(|items| items.capacity() < count)
                    })
                {
                    return false;
                }
                let Some(bytes) = text_capacity(item) else {
                    return true;
                };
                let mut active = 0;
                for value in values.iter().flat_map(|value| {
                    value.as_array().map_or(std::slice::from_ref(value), Vec::as_slice)
                }) {
                    if let Value::String(text) = value {
                        if text.capacity() < bytes {
                            return false;
                        }
                        active += 1;
                    }
                }
                let total = rows * count;
                if matches!(kind, FieldType::Enum(_)) {
                    return active == total;
                }
                idle.capacity() >= total
                    && active + idle.len() >= total
                    && idle.iter().all(|text| text.capacity() >= bytes)
            }
        }
    }

    fn new(kind: &FieldType, rows: usize) -> Self {
        match kind {
            FieldType::Number => Self::Number(Vec::with_capacity(rows)),
            FieldType::Boolean => Self::Boolean(Vec::with_capacity(rows)),
            FieldType::String => Self::Text(Vec::with_capacity(rows)),
            _ => Self::Json(Vec::with_capacity(rows), Vec::new()),
        }
    }
    fn value(&self, row: usize) -> Value {
        match self {
            Self::Number(v) => Value::Number(v[row].clone()),
            Self::Boolean(v) => Value::Bool(v[row]),
            Self::Text(v) => Value::String(v[row].clone()),
            Self::Json(v, _) => v[row].clone(),
        }
    }
    fn copy_to(&self, row: usize, out: &mut Value) {
        match (self, &mut *out) {
            (Self::Text(v), Value::String(current)) => current.clone_from(&v[row]),
            (Self::Json(v, _), out) => copy_value(&v[row], out),
            _ => *out = self.value(row),
        }
    }
    fn write(&mut self, row: usize, value: &Value, inserting: bool) {
        fn put<T>(values: &mut Vec<T>, row: usize, value: T) {
            if row == values.len() {
                values.push(value);
            } else {
                values[row] = value;
            }
        }
        match (self, value) {
            (Self::Number(v), Value::Number(n)) => put(v, row, n.clone()),
            (Self::Boolean(v), Value::Bool(b)) => put(v, row, *b),
            (Self::Text(v), Value::String(s)) => {
                if let Some(current) = v.get_mut(row) {
                    current.clone_from(s);
                } else {
                    v.push(s.clone());
                }
            }
            (Self::Json(v, idle), value) => {
                if let Some((current, rest)) = v[row..].split_first_mut() {
                    // A new member is appended after the live prefix. For an
                    // update, later rows may still belong to other entities.
                    if inserting {
                        reuse_list(value, current, rest.iter_mut());
                    }
                    copy_structured(value, current, idle);
                } else {
                    v.push(value.clone());
                }
            }
            _ => unreachable!("component fields are validated before committing to storage"),
        }
    }

    fn restore(
        &mut self,
        row: usize,
        value: &Value,
        inserting: bool,
        ready: bool,
    ) -> Option<()> {
        if ready {
            self.write(row, value, inserting);
            return Some(());
        }
        match (self, value) {
            (column @ (Self::Number(_) | Self::Boolean(_)), value) => {
                column.write(row, value, inserting);
            }
            (Self::Text(values), Value::String(src)) => {
                let dst = values.get_mut(row)?;
                if src.len() > dst.capacity() {
                    return None;
                }
                dst.clear();
                dst.push_str(src);
            }
            (Self::Json(values, idle), value) => {
                if let Some(dst) = values.get_mut(row) {
                    restore_structured(value, dst, idle)?;
                } else {
                    if row != values.len() || values.len() == values.capacity() {
                        return None;
                    }
                    let mut dst = Value::Null;
                    restore_structured(value, &mut dst, idle)?;
                    values.push(dst);
                }
            }
            _ => return None,
        }
        Some(())
    }
    /// Removes `row` the way the member set does: the last of the `live` remaining rows
    /// moves into it. Strings and JSON values keep the removed value past the live rows,
    /// where [`Self::write`] reuses it for the next added row.
    fn remove(&mut self, row: usize, live: usize) {
        match self {
            Self::Number(v) => {
                v.swap_remove(row);
            }
            Self::Boolean(v) => {
                v.swap_remove(row);
            }
            Self::Text(v) => v.swap(row, live),
            Self::Json(v, _) => v.swap(row, live),
        }
    }
}
#[derive(Clone)]
struct Table {
    prepared_rows: usize,
    saved_ready: bool,
    members: SparseSet<()>,
    fields: BTreeMap<String, Column>,
}
impl Table {
    fn prepare_values(
        &mut self,
        definition: &ComponentDefinition,
        rows: usize,
        preparation: &mut Preparation,
    ) {
        for (key, column) in &mut self.fields {
            let field = &definition.fields[key];
            match column {
                Column::Text(values) => {
                    if values.len() < rows {
                        values.resize_with(rows, String::new);
                    }
                    for text in values {
                        preparation.text(text, 4096);
                    }
                }
                Column::Json(values, _) => {
                    let cost = payload(&field.default);
                    while values.len() < rows && preparation.spend(cost) {
                        values.push(field.default.clone());
                    }
                    for value in values {
                        preparation.value(value, &field.kind);
                    }
                }
                _ => {}
            }
        }
    }

    fn prepare_idle(
        &mut self,
        definition: &ComponentDefinition,
        budget: &mut Preparation,
        partial: bool,
    ) {
        for (key, column) in &mut self.fields {
            if let Column::Json(values, idle) = column {
                prepare_string_pool(values, &definition.fields[key].kind, idle, budget, partial);
            }
        }
    }

    fn write_fields(&self, row: usize, fields: &mut Fields, spares: &mut [(String, Fields)]) {
        for (key, column) in &self.fields {
            if let Some(value) = fields.get_mut(key) {
                if !spares.is_empty()
                    && let Column::Json(items, _) = column
                {
                    // Match each field independently. One component may hold
                    // several lists with different lengths.
                    reuse_list(
                        &items[row],
                        value,
                        spares.iter_mut().rev().filter_map(|(_, f)| f.get_mut(key)),
                    );
                }
                column.copy_to(row, value);
            } else {
                fields.insert(key.clone(), column.value(row));
            }
        }
    }

    fn record(&self, row: usize) -> BTreeMap<String, Value> {
        self.fields
            .iter()
            .map(|(name, field)| (name.clone(), field.value(row)))
            .collect()
    }

    /// The entry of component `name` with the values of `row`, from a parked entry when
    /// `spares` has one.
    fn entry(
        &self,
        name: &str,
        row: usize,
        spares: &mut ComponentSpares,
    ) -> (String, BTreeMap<String, Value>) {
        if let Some(pool) = spares.0.get_mut(name)
            && let Some((name, mut fields)) = pool.pop()
        {
            self.write_fields(row, &mut fields, pool);
            (name, fields)
        } else {
            (name.to_owned(), self.record(row))
        }
    }
}
#[derive(Clone, Default)]
pub(crate) struct Components {
    tables: BTreeMap<String, Table>,
}
impl Column {
    /// Makes this column a copy of `from`, reusing its strings and arrays.
    fn copy_from(&mut self, from: &Self) {
        match (self, from) {
            (Self::Number(to), Self::Number(from)) => to.clone_from(from),
            (Self::Boolean(to), Self::Boolean(from)) => to.clone_from(from),
            // Strings and JSON values past `from`'s rows stay as spare buffers.
            (Self::Text(to), Self::Text(from)) => {
                for (from, to) in from.iter().zip(to.iter_mut()) {
                    to.clone_from(from);
                }
                if to.len() < from.len() {
                    to.extend(from[to.len()..].iter().cloned());
                }
            }
            (Self::Json(to, idle), Self::Json(from, _)) => {
                for (from, to) in from.iter().zip(to.iter_mut()) {
                    copy_structured(from, to, idle);
                }
                if to.len() < from.len() {
                    to.extend(from[to.len()..].iter().cloned());
                }
            }
            (to, from) => *to = from.clone(),
        }
    }
}
impl Components {
    /// Makes this store a copy of `from`, a copy of it taken earlier (see
    /// [`crate::runtime::Runtime`]'s rewind), reusing the column buffers: allocation-free
    /// while values keep their shape.
    pub(crate) fn copy_from(&mut self, from: &Self) {
        for ((_, to), (_, from)) in self.tables.iter_mut().zip(&from.tables) {
            to.members.copy_from(&from.members);
            for ((_, to), (_, from)) in to.fields.iter_mut().zip(&from.fields) {
                to.copy_from(from);
            }
        }
    }

    pub fn new(
        entities: &[Entity],
        definitions: &BTreeMap<String, ComponentDefinition>,
        instance_limits: &BTreeMap<String, usize>,
        dynamic_membership: bool,
    ) -> Self {
        let mut counts = BTreeMap::new();
        for entity in entities {
            for name in entity.components.keys() {
                *counts.entry(name.as_str()).or_insert(0usize) += 1;
            }
        }
        // A system needs a non-empty query. Only a row carrying an authored
        // or template component can first enter such a query.
        let eligible = entities.iter().filter(|e| !e.components.is_empty()).count();
        let tables = definitions
            .iter()
            .filter_map(|(name, definition)| {
                let rows = if dynamic_membership {
                    instance_limits
                        .get(name)
                        .copied()
                        .unwrap_or(entities.len())
                        .min(entities.len())
                } else {
                    counts.get(name.as_str()).copied().unwrap_or(0)
                };
                if rows == 0 {
                    return None;
                }
                Some((
                    name.clone(),
                    Table {
                        prepared_rows: rows.min(eligible.max(1)),
                        saved_ready: false,
                        members: SparseSet::with_dense_capacity(entities.len(), rows),
                        fields: definition
                            .fields
                            .iter()
                            .map(|(name, def)| (name.clone(), Column::new(&def.kind, rows)))
                            .collect(),
                    },
                ))
            })
            .collect();
        Self { tables }
    }

    /// Prepare drafts or presentation maps for the same set of potential
    /// memberships as the packed store. Include inactive prefab template rows.
    pub(super) fn prepare_maps<'a>(
        &self,
        definitions: &BTreeMap<String, ComponentDefinition>,
        rows: impl Iterator<Item = &'a mut ComponentValues>,
    ) -> ComponentSpares {
        let mut preparation = Preparation::default();
        let mut present = BTreeMap::<&str, usize>::new();
        let mut first_empty = true;
        for values in rows {
            if first_empty && values.is_empty() && !definitions.is_empty() {
                preparation.empty_map(values);
                first_empty = false;
            }
            for (name, fields) in values {
                let (key, definition) = definitions
                    .get_key_value(name)
                    .expect("validated component");
                preparation.fields(fields, definition);
                *present.entry(key.as_str()).or_default() += 1;
            }
        }
        let mut spares = ComponentSpares::for_definitions(definitions, &mut preparation);
        for (name, table) in &self.tables {
            let wanted = table
                .prepared_rows
                .saturating_sub(present.get(name.as_str()).copied().unwrap_or(0));
            let pool = spares.0.get_mut(name).unwrap();
            // Make room for the existing entries too. All members of one
            // type can disappear in the same tick and later return.
            let slots = table.prepared_rows.saturating_add(1);
            let growth = slots.saturating_sub(pool.capacity());
            if preparation.spend(growth.saturating_mul(size_of::<(String, Fields)>())) {
                pool.reserve_exact(slots.saturating_sub(pool.len()));
            }
            if pool.is_empty() {
                continue;
            }
            let definition = &definitions[name];
            let cost = entry_cost(definition);
            while pool.len() < wanted && preparation.spend(cost) {
                let mut entry = pool[0].clone();
                preparation.fields(&mut entry.1, definition);
                pool.push(entry);
            }
        }
        spares
    }

    /// Populate the backing buffers of inactive dense rows without inserting
    /// members. Run after capturing the original world for rewind.
    pub(super) fn prepare_columns(
        &mut self,
        definitions: &BTreeMap<String, ComponentDefinition>,
        templates: &[Entity],
        writable: bool,
        saved: Option<&BTreeSet<String>>,
    ) {
        let mut preparation = Preparation::default();
        // A template may have a non-null reference or an array that is not
        // in the default. Start that spare row with its real data shape.
        for entity in templates {
            for (name, values) in &entity.components {
                let Some(table) = self.tables.get_mut(name) else {
                    continue;
                };
                for (key, column) in &mut table.fields {
                    match column {
                        Column::Text(v)
                            if v.len() < table.prepared_rows
                                && preparation.spend(payload(&values[key])) =>
                        {
                            v.push(values[key].as_str().unwrap().to_owned());
                        }
                        Column::Json(v, _)
                            if v.len() < table.prepared_rows
                                && preparation.spend(payload(&values[key])) =>
                        {
                            v.push(values[key].clone());
                        }
                        _ => {}
                    }
                }
            }
        }
        if writable {
            for (name, table) in &mut self.tables {
                table.prepare_values(&definitions[name], table.prepared_rows, &mut preparation);
            }
            for (name, table) in &mut self.tables {
                table.prepare_idle(&definitions[name], &mut preparation, false);
            }
        }
        // Restore may use every dense slot. Spend what remains after the
        // existing script reservations, and decline unprepared destinations.
        let Some(saved) = saved else { return };
        for name in saved {
            if let Some(table) = self.tables.get_mut(name) {
                let rows = table.members.dense_capacity();
                table.prepare_values(&definitions[name], rows, &mut preparation);
            }
        }
        for name in saved {
            if let Some(table) = self.tables.get_mut(name) {
                table.prepare_idle(&definitions[name], &mut preparation, false);
            }
        }
        // Reserve return slots for all selected lists before one partial
        // column can spend the remaining budget on string payloads.
        for name in saved {
            let Some(table) = self.tables.get_mut(name) else { continue };
            for (key, column) in &mut table.fields {
                let Some((total, _)) = column.saved_strings(&definitions[name].fields[key].kind)
                else { continue };
                if let Column::Json(_, idle) = column
                    && preparation.spend(total.saturating_sub(idle.capacity()) * size_of::<String>())
                {
                    idle.reserve_exact(total.saturating_sub(idle.len()));
                }
            }
        }
        for name in saved {
            if let Some(table) = self.tables.get_mut(name) {
                let definition = &definitions[name];
                table.prepare_idle(definition, &mut preparation, true);
                let rows = table.members.dense_capacity();
                table.saved_ready = table.fields.iter().all(|(key, column)| {
                    column.prepared_for_save(&definition.fields[key].kind, rows)
                });
            }
        }
    }

    pub(super) fn prepare_world_membership(&self) -> BTreeMap<String, Vec<usize>> {
        self.tables
            .iter()
            .map(|(name, table)| {
                (
                    name.clone(),
                    Vec::with_capacity(table.members.dense_capacity()),
                )
            })
            .collect()
    }

    pub(super) fn write_world_membership(&self, destination: &mut BTreeMap<String, Vec<usize>>) {
        for (name, slots) in destination {
            slots.clear();
            slots.extend(
                self.tables[name]
                    .members
                    .iter()
                    .map(|(handle, _)| handle.slot()),
            );
            slots.sort_unstable();
        }
    }

    pub(crate) fn collect_matches(
        &self,
        entities: &GenerationalPool<uuid::Uuid>,
        query: &[String],
        matches: &mut Vec<EntityId>,
    ) {
        matches.clear();
        if query.is_empty() {
            matches.extend(entities.iter().map(|(handle, _)| handle));
            return;
        }
        let mut leader = None;
        for name in query {
            let Some(table) = self.tables.get(name) else {
                return;
            };
            let members = &table.members;
            if leader.is_none_or(|other: &SparseSet<()>| members.len() < other.len()) {
                leader = Some(members);
            }
        }
        let leader = leader.expect("non-empty query");
        matches.extend(leader.iter().map(|(handle, _)| handle));
        for name in query {
            let members = &self.tables[name].members;
            if !std::ptr::eq(members, leader) {
                matches.retain(|&handle| members.get(handle).is_some());
            }
        }
        // Swap-removal can reorder a dense table. Scripts commit in scene slot order.
        matches.sort_unstable_by_key(|handle| handle.slot());
    }
    /// Every component of `handle` with its values. Allocates.
    #[cfg(test)]
    pub fn read(&self, handle: EntityId) -> ComponentValues {
        self.tables
            .iter()
            .filter_map(|(name, t)| Some((name.clone(), t.record(t.members.index_of(handle)?))))
            .collect()
    }
    /// The engine validates the entire returned record before committing any field.
    pub(super) fn saved_capacity(&self, name: &str) -> Option<(usize, usize)> {
        let table = self.tables.get(name)?;
        Some((table.members.dense_capacity(), table.fields.len()))
    }

    // Count only destinations that can keep the transferred buffers after
    // shrink/rewind. The column reservation already paid for the Vec slots.
    pub(super) fn missing_saved_strings(
        &self,
        name: &str,
        definition: &ComponentDefinition,
    ) -> usize {
        let Some(table) = self.tables.get(name).filter(|t| !t.saved_ready) else {
            return 0;
        };
        table.fields.iter().filter_map(|(key, column)| {
            let (total, missing) = column.saved_strings(&definition.fields[key].kind)?;
            let Column::Json(_, idle) = column else { return None };
            (idle.capacity() >= total).then_some(missing)
        }).sum()
    }

    // Transfer only this world's deficit. The other world must still be
    // restorable when the player swaps live and spare on the next load.
    pub(super) fn supply_saved_strings(
        &mut self,
        name: &str,
        definition: &ComponentDefinition,
        overflow: &mut Vec<String>,
    ) {
        let Some(table) = self.tables.get_mut(name).filter(|t| !t.saved_ready) else { return };
        for (key, column) in &mut table.fields {
            let Some((total, missing)) = column.saved_strings(&definition.fields[key].kind)
            else { continue };
            let Column::Json(_, idle) = column else { continue };
            if idle.capacity() < total {
                continue;
            }
            let first = overflow.len().saturating_sub(missing);
            idle.extend(overflow.drain(first..));
            // restore_structured searches from the end. Keep full-size
            // buffers for long strings that may occur late in UUID order.
            idle.sort_unstable_by_key(|s| std::cmp::Reverse(s.capacity()));
        }
    }

    // Values arrive in the same sorted field order as the column map.
    pub(super) fn restore_selected<'a>(
        &mut self,
        handle: EntityId,
        name: &str,
        fields: impl ExactSizeIterator<Item = &'a Value>,
    ) -> Option<bool> {
        let table = self.tables.get_mut(name)?;
        if fields.len() != table.fields.len() {
            return None;
        }
        let existing = table.members.index_of(handle);
        let inserting = existing.is_none();
        if inserting && table.members.is_full() {
            return None;
        }
        let row = existing.unwrap_or_else(|| table.members.len());
        // The caller restores into a disposable spare world before commit.
        // Do not publish a new member until all its columns have accepted it.
        for (column, value) in table.fields.values_mut().zip(fields) {
            column.restore(row, value, inserting, table.saved_ready)?;
        }
        if inserting {
            table.members.insert(handle, ()).ok()?;
        }
        Some(inserting)
    }

    pub fn replace(
        &mut self,
        handle: EntityId,
        values: &ComponentValues,
    ) -> Result<bool, CapacityError> {
        for name in values.keys() {
            let members = &self.tables.get(name).ok_or(CapacityError)?.members;
            if members.is_full() && members.get(handle).is_none() {
                return Err(CapacityError);
            }
        }
        let mut changed = self.retain_members(handle, |name| values.contains_key(name));
        for (name, fields) in values {
            let table = self
                .tables
                .get_mut(name)
                .expect("validated component table prepared when scene loaded");
            let (row, inserting) = match table.members.index_of(handle) {
                Some(row) => (row, false),
                None => {
                    table
                        .members
                        .insert(handle, ())
                        .expect("validated world handle");
                    changed = true;
                    (table.members.index_of(handle).unwrap(), true)
                }
            };
            for (key, column) in &mut table.fields {
                column.write(row, &fields[key], inserting);
            }
        }
        Ok(changed)
    }

    pub(super) fn retain_members(&mut self, handle: EntityId, retain: impl Fn(&str) -> bool) -> bool {
        let mut changed = false;
        for (name, t) in &mut self.tables {
            if !retain(name)
                && let Some(row) = t.members.index_of(handle)
            {
                t.members.remove(handle);
                let live = t.members.len();
                for column in t.fields.values_mut() {
                    column.remove(row, live);
                }
                changed = true;
            }
        }
        changed
    }
    /// Removes from `values` the components `handle` no longer has, parking them in
    /// `spares`.
    pub(crate) fn retain_snapshot_members(
        &self,
        handle: EntityId,
        values: &mut ComponentValues,
        spares: &mut ComponentSpares,
    ) {
        spares.retain(values, |name| {
            self.tables
                .get(name)
                .is_some_and(|table| table.members.get(handle).is_some())
        });
    }
    /// Makes `values` the components of `handle`, reusing its entries and the entries
    /// parked in `spares`.
    pub(crate) fn write_script_values(
        &self,
        handle: EntityId,
        values: &mut ComponentValues,
        spares: &mut ComponentSpares,
    ) {
        self.retain_snapshot_members(handle, values, spares);
        for (name, table) in &self.tables {
            if let Some(row) = table.members.index_of(handle) {
                if let Some(fields) = values.get_mut(name) {
                    table.write_fields(row, fields, &mut []);
                } else {
                    let (name, fields) = table.entry(name, row, spares);
                    values.insert(name, fields);
                }
            }
        }
    }

    /// Serialize selected fields in the same order as the owned component map.
    pub(super) fn selected<'a>(
        &'a self,
        handle: EntityId,
        names: &'a BTreeSet<String>,
    ) -> impl serde::Serialize + 'a {
        use serde::{Serialize, Serializer, ser::SerializeMap};

        struct Record<'a>(&'a Table, usize);
        impl Serialize for Record<'_> {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let mut fields = serializer.serialize_map(Some(self.0.fields.len()))?;
                for (key, column) in &self.0.fields {
                    match column {
                        Column::Number(v) => fields.serialize_entry(key, &v[self.1])?,
                        Column::Boolean(v) => fields.serialize_entry(key, &v[self.1])?,
                        Column::Text(v) => fields.serialize_entry(key, &v[self.1])?,
                        Column::Json(v, _) => fields.serialize_entry(key, &v[self.1])?,
                    }
                }
                fields.end()
            }
        }

        struct Selected<'a>(&'a Components, EntityId, &'a BTreeSet<String>);
        impl Serialize for Selected<'_> {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_map(self.2.iter().filter_map(|name| {
                    let table = self.0.tables.get(name)?;
                    Some((name, Record(table, table.members.index_of(self.1)?)))
                }))
            }
        }
        Selected(self, handle, names)
    }

    /// Whether `handle` carries `component`.
    pub(crate) fn has(&self, handle: EntityId, component: &str) -> bool {
        self.tables
            .get(component)
            .is_some_and(|table| table.members.get(handle).is_some())
    }

    fn column(&self, handle: EntityId, component: &str, field: &str) -> Option<(&Column, usize)> {
        let table = self.tables.get(component)?;
        Some((table.fields.get(field)?, table.members.index_of(handle)?))
    }

    /// The committed number in `component.field` of `handle`.
    pub(crate) fn number(&self, handle: EntityId, component: &str, field: &str) -> Option<f64> {
        match self.column(handle, component, field)? {
            (Column::Number(values), row) => values[row].as_f64(),
            _ => None,
        }
    }

    /// The committed boolean in `component.field` of `handle`.
    pub(crate) fn boolean(&self, handle: EntityId, component: &str, field: &str) -> Option<bool> {
        match self.column(handle, component, field)? {
            (Column::Boolean(values), row) => Some(values[row]),
            _ => None,
        }
    }

    pub(crate) fn text(&self, handle: EntityId, component: &str, field: &str) -> Option<&str> {
        match self.column(handle, component, field)? {
            (Column::Text(values), row) => Some(&values[row]),
            _ => None,
        }
    }

    /// The committed structured value in `component.field` of `handle`.
    pub(crate) fn json(&self, handle: EntityId, component: &str, field: &str) -> Option<&Value> {
        match self.column(handle, component, field)? {
            (Column::Json(values, _), row) => Some(&values[row]),
            _ => None,
        }
    }

    /// Writes `members` with the entities carrying `component`, in scene slot order.
    pub(crate) fn members(&self, component: &str, members: &mut Vec<EntityId>) {
        if let Some(table) = self.tables.get(component) {
            members.extend(table.members.iter().map(|(handle, _)| handle));
            members.sort_unstable_by_key(|handle| handle.slot());
        }
    }

    /// Overwrites a number, boolean, `vec2` or `color` field of `handle` in place. Returns
    /// `false` when the entity does not carry the component.
    pub(crate) fn set_field(
        &mut self,
        handle: EntityId,
        component: &str,
        field: &str,
        value: crate::script_vm::FieldValue,
    ) -> bool {
        use crate::script_vm::FieldValue;
        let Some(table) = self.tables.get_mut(component) else {
            return false;
        };
        let (Some(row), Some(column)) =
            (table.members.index_of(handle), table.fields.get_mut(field))
        else {
            return false;
        };
        fn put(slot: &mut Value, values: &[f64]) {
            match slot {
                Value::Array(items) if items.len() == values.len() => {
                    for (item, value) in items.iter_mut().zip(values) {
                        *item = Number::from_f64(*value).map_or(Value::Null, Value::Number);
                    }
                }
                _ => *slot = serde_json::json!(values),
            }
        }
        match (column, value) {
            (Column::Number(values), FieldValue::Number(n)) => {
                if let Some(n) = Number::from_f64(n) {
                    values[row] = n;
                }
            }
            (Column::Boolean(values), FieldValue::Boolean(b)) => values[row] = b,
            (Column::Json(values, _), FieldValue::Vec2(v)) => put(&mut values[row], &v),
            (Column::Json(values, _), FieldValue::Color(c)) => put(&mut values[row], &c),
            _ => return false,
        }
        true
    }

    /// Apply a validated structured edit, reusing the row's string and list buffers.
    pub(crate) fn set_structured_field(
        &mut self,
        handle: EntityId,
        component: &str,
        field: &str,
        kind: &FieldType,
        value: crate::script_vm::FieldValue,
        text: &[u8],
    ) {
        use crate::script_vm::{FieldItem, FieldValue};
        let table = self.tables.get_mut(component).expect("validated component");
        let row = table.members.index_of(handle).expect("validated member");
        let column = table.fields.get_mut(field).expect("validated field");
        let read_text = |start: u32, len: u16| {
            let start = start as usize;
            std::str::from_utf8(&text[start..start + usize::from(len)]).expect("validated text")
        };
        fn put_text(slot: &mut Value, idle: &mut Vec<String>, value: &str, kind: &FieldType) {
            if value.is_empty() && *kind == FieldType::Asset(crate::AssetKind::Sound) {
                park_string(slot.take(), idle);
            } else if let Value::String(current) = slot {
                current.clear();
                current.push_str(value);
            } else {
                let mut text = idle.pop().unwrap_or_default();
                text.push_str(value);
                *slot = Value::String(text);
            }
        }
        fn put_id(slot: &mut Value, idle: &mut Vec<String>, id: uuid::Uuid) {
            if id.is_nil() {
                park_string(slot.take(), idle);
            } else {
                put_text(
                    slot,
                    idle,
                    id.hyphenated()
                        .encode_lower(&mut uuid::Uuid::encode_buffer()),
                    &FieldType::Entity,
                );
            }
        }
        match (column, value, kind) {
            (Column::Text(values), FieldValue::Text { start, len }, _) => {
                values[row].clear();
                values[row].push_str(read_text(start, len));
            }
            (Column::Json(values, idle), FieldValue::Text { start, len }, _) => {
                put_text(&mut values[row], idle, read_text(start, len), kind);
            }
            (Column::Json(values, idle), FieldValue::Reference(id), _) => {
                put_id(&mut values[row], idle, id)
            }
            (
                Column::Json(values, idle),
                FieldValue::ListLength(len),
                FieldType::List { item, .. },
            ) => {
                let entries = values[row].as_array_mut().expect("validated list");
                let len = usize::from(len);
                truncate_entries(entries, len, idle);
                if matches!(item.as_ref(), FieldType::String | FieldType::Enum(_)) {
                    while entries.len() < len && !idle.is_empty() {
                        let mut text = idle.pop().unwrap();
                        if let FieldType::Enum(options) = item.as_ref() {
                            text.push_str(&options[0]);
                        }
                        entries.push(Value::String(text));
                    }
                }
                item.resize_list_entries(entries, len);
            }
            (
                Column::Json(values, idle),
                FieldValue::ListItem { index, value },
                FieldType::List { item, .. },
            ) => {
                let slot =
                    &mut values[row].as_array_mut().expect("validated list")[usize::from(index)];
                match value {
                    FieldItem::Number(number) => *slot = Value::from(number),
                    FieldItem::Boolean(boolean) => *slot = Value::Bool(boolean),
                    FieldItem::Text { start, len } => {
                        put_text(slot, idle, read_text(start, len), item)
                    }
                    FieldItem::Reference(id) => put_id(slot, idle, id),
                }
            }
            _ => unreachable!("validated field edit"),
        }
    }
    /// Writes every member's values into its entity, taking missing entries from `spares`.
    pub(crate) fn write_snapshot(&self, entities: &mut [Entity], spares: &mut ComponentSpares) {
        for (name, table) in &self.tables {
            for (row, (handle, _)) in table.members.iter().enumerate() {
                let components = &mut entities[handle.slot()].components;
                if let Some(fields) = components.get_mut(name) {
                    table.write_fields(row, fields, &mut []);
                } else {
                    let (name, fields) = table.entry(name, row, spares);
                    components.insert(name, fields);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FieldDefinition, storage::GenerationalPool};
    use serde_json::json;

    #[test]
    fn structured_edits_reuse_removed_text_and_nullable_references() {
        use crate::script_vm::{FieldItem, FieldValue};
        let list = FieldType::List {
            item: Box::new(FieldType::String),
            max: 2,
        };
        let definitions = BTreeMap::from([(
            "Tag".into(),
            ComponentDefinition {
                fields: BTreeMap::from([
                    (
                        "labels".into(),
                        FieldDefinition {
                            kind: list.clone(),
                            default: json!([]),
                        },
                    ),
                    (
                        "link".into(),
                        FieldDefinition {
                            kind: FieldType::Entity,
                            default: Value::Null,
                        },
                    ),
                ]),
            },
        )]);
        let mut entity = Entity::ui_control(crate::UiKind::Label, [0.; 3]);
        entity.components =
            serde_json::from_value(json!({"Tag":{"labels":[], "link":null}})).unwrap();
        let mut store = Components::new(
            std::slice::from_ref(&entity),
            &definitions,
            &BTreeMap::new(),
            true,
        );
        let mut ids = GenerationalPool::new(1);
        let id = ids.insert(()).unwrap();
        store.replace(id, &entity.components).unwrap();
        store.prepare_columns(&definitions, &[], true, None);
        let text = "x".repeat(4096);
        let target = entity.id.to_string();
        let initial = entity.components.clone();
        let mut full = initial.clone();
        full.get_mut("Tag")
            .unwrap()
            .insert("labels".into(), json!(["one", "two"]));
        full.get_mut("Tag")
            .unwrap()
            .insert("link".into(), json!(target));
        let sample = allocation_counter::measure(|| {
            for _ in 0..3 {
                store.set_structured_field(
                    id,
                    "Tag",
                    "labels",
                    &list,
                    FieldValue::ListLength(2),
                    &[],
                );
                for index in 0..2 {
                    assert_eq!(
                        store.json(id, "Tag", "labels").unwrap()[usize::from(index)].as_str(),
                        Some("")
                    );
                    store.set_structured_field(
                        id,
                        "Tag",
                        "labels",
                        &list,
                        FieldValue::ListItem {
                            index,
                            value: FieldItem::Text {
                                start: 0,
                                len: 4096,
                            },
                        },
                        text.as_bytes(),
                    );
                }
                store.set_structured_field(
                    id,
                    "Tag",
                    "link",
                    &FieldType::Entity,
                    FieldValue::Reference(entity.id),
                    &[],
                );
                assert_eq!(
                    store.json(id, "Tag", "link").unwrap().as_str(),
                    Some(target.as_str())
                );
                assert_eq!(
                    store.json(id, "Tag", "labels").unwrap()[1].as_str(),
                    Some(text.as_str())
                );
                store.set_structured_field(
                    id,
                    "Tag",
                    "labels",
                    &list,
                    FieldValue::ListLength(0),
                    &[],
                );
                store.set_structured_field(
                    id,
                    "Tag",
                    "link",
                    &FieldType::Entity,
                    FieldValue::Reference(uuid::Uuid::nil()),
                    &[],
                );
                assert!(store.json(id, "Tag", "link").unwrap().is_null());
                assert!(
                    store
                        .json(id, "Tag", "labels")
                        .unwrap()
                        .as_array()
                        .unwrap()
                        .is_empty()
                );
                store.replace(id, &full).unwrap();
                assert_eq!(
                    store.json(id, "Tag", "labels").unwrap(),
                    &full["Tag"]["labels"]
                );
                store.replace(id, &initial).unwrap();
            }
        });
        eprintln!(
            "allocations={} bytes={}",
            sample.count_total, sample.bytes_total
        );
        assert_eq!(sample.count_total, 0);
    }

    #[test]
    fn list_reuse_never_takes_a_buffer_from_another_live_row() {
        let short = json!(["a"]);
        let long = json!(["b", "keep"]);
        let mut column = Column::Json(vec![short.clone(), long.clone()], Vec::new());
        // The next row has the desired length but is still live.
        column.write(0, &json!(["x", "y"]), false);
        assert_eq!(column.value(1), long);

        // Park both rows. The shorter list must leave the longer buffer intact.
        column.write(0, &short, false);
        column.remove(0, 1);
        column.remove(0, 0);
        let second_buffer = |column: &Column, row: usize| {
            let Column::Json(values, _) = column else {
                unreachable!()
            };
            values[row][1].as_str().unwrap().as_ptr()
        };
        let saved = second_buffer(&column, 0);
        column.write(0, &short, true);
        assert_eq!(second_buffer(&column, 1), saved);
        column.write(1, &long, true);
        assert_eq!(column.value(0), short);
        assert_eq!(column.value(1), long);
        assert_eq!(second_buffer(&column, 1), saved);
    }

    #[test]
    fn partial_column_reuses_nullable_list_buffers() {
        let mut idle = Vec::with_capacity(2);
        idle.push(String::with_capacity(8));
        idle.push(String::with_capacity(2));
        let mut dst = Value::Array(Vec::with_capacity(2));
        let full = json!(["한글", "x"]);
        let sparse = json!([null, "y"]);
        let too_long = json!(["가나다라마", null]);
        let measured = allocation_counter::measure(|| {
            for expected in [&full, &sparse, &full] {
                assert_eq!(restore_structured(expected, &mut dst, &mut idle), Some(()));
                assert_eq!(&dst, expected);
            }
            assert_eq!(restore_structured(&too_long, &mut dst, &mut idle), None);
            assert_eq!(dst, full);
        });
        assert_eq!((measured.count_total, measured.bytes_total), (0, 0));
    }

    #[test]
    fn schema_restore_reuses_actual_list_sizes_when_columns_exhaust_preparation() {
        use crate::{
            Project,
            runtime::{
                Runtime,
                checkpoint::{Encoder, ReplayWorld, Trace, restore},
            },
        };

        let mut project = Project::new("Sparse saved lists".into(), "empty").unwrap();
        project.components.insert(
            "Profile".into(),
            serde_json::from_value(json!({"fields":{
                "labels":{"type":"list","item":{"type":"string"},"max":64,"default":[]}
            }}))
            .unwrap(),
        );
        project.settings.save =
            Some(serde_json::from_value(json!({"version":1,"components":["Profile"]})).unwrap());
        // Eighteen 64-slot string lists need over 4 MiB at the declared
        // maximum, while each live list needs only one short string.
        for row in 0..18 {
            let mut entity = Entity::empty("Profile", [0.; 3]);
            entity.id = uuid::Uuid::from_u128(100 + row);
            entity.components =
                serde_json::from_value(json!({"Profile":{"labels":["별"]}})).unwrap();
            project.scene.entities.push(entity);
        }
        let save = |project: &Project| {
            let runtime = Runtime::new(project).unwrap();
            Encoder::new(project)
                .encode("", 3, &Trace::default(), &runtime)
                .unwrap()
                .to_vec()
        };
        let saved = save(&project);
        project
            .scene
            .entities
            .last_mut()
            .unwrap()
            .components
            .get_mut("Profile")
            .unwrap()
            .insert("labels".into(), json!(vec!["많은 문자열".repeat(20); 64]));
        let expanded = save(&project);
        project.scene.entities.last_mut().unwrap().components =
            serde_json::from_value(json!({"Profile":{"labels":["기본값"]}})).unwrap();
        let dense = {
            let mut large = project.clone();
            let labels = json!(vec!["a".repeat(1024); 64]);
            for entity in &mut large.scene.entities {
                entity
                    .components
                    .get_mut("Profile")
                    .unwrap()
                    .insert("labels".into(), labels.clone());
            }
            save(&large)
        };

        let mut live = Runtime::new(&project).unwrap();
        live.prepare_deployment().unwrap();
        assert!(!live.components.tables["Profile"].saved_ready);
        let mut spare = ReplayWorld::prepare(&project).unwrap().unwrap();
        let mut encoder = Encoder::new(&project);
        encoder.prepare_worlds(&live);
        // Fill both worlds, return the buffers, then fill both again.
        for input in [&saved, &expanded, &dense, &dense, &saved, &expanded, &dense, &dense] {
            let (_, _, expected) = restore(&project, "", input).unwrap();
            let expected = expected.checkpoint_snapshot();
            let measured = allocation_counter::measure(|| {
                encoder.read_slot(input.as_slice()).unwrap();
                assert_eq!(encoder.schema_generation(&project), Some(3));
                assert!(spare.try_schema_progress(&project, 3, &mut live, &mut encoder));
            });
            eprintln!("sparse saved lists: {measured:?}");
            assert_eq!((measured.count_total, measured.bytes_total), (0, 0));
            assert_eq!(live.checkpoint_snapshot(), expected);
            let resaved = encoder.encode("", 4, &Trace::default(), &live).unwrap();
            let (generation, _, reopened) = restore(&project, "", resaved).unwrap();
            assert_eq!(generation, 4);
            assert_eq!(reopened.checkpoint_snapshot(), expected);
        }

        // A late generation mismatch must preserve the live world, including
        // when the spare just accepted the entire dense snapshot.
        let before = live.checkpoint_snapshot();
        let retry = allocation_counter::measure(|| {
            encoder.read_slot(saved.as_slice()).unwrap();
            assert!(!spare.try_schema_progress(&project, 4, &mut live, &mut encoder));
        });
        assert_eq!((retry.count_total, retry.bytes_total), (0, 0));
        assert_eq!(live.checkpoint_snapshot(), before);
        let retry = allocation_counter::measure(|| {
            assert!(spare.try_schema_progress(&project, 3, &mut live, &mut encoder));
        });
        assert_eq!((retry.count_total, retry.bytes_total), (0, 0));
        let expected = restore(&project, "", &saved).unwrap().2;
        assert_eq!(live.checkpoint_snapshot(), expected.checkpoint_snapshot());
    }

    #[test]
    fn whole_group_can_detach_and_reattach_without_losing_prepared_storage() {
        let definitions: BTreeMap<String, ComponentDefinition> = serde_json::from_value(json!({
            "Tag": { "fields": { "name": {"type":"string", "default": ""} } },
            "Stats": { "fields": { "hp": {"type":"number", "default": 1} } }
        }))
        .unwrap();
        let mut scene = vec![Entity::ui_control(crate::UiKind::Label, [0.; 3]); 6];
        for row in &mut scene {
            row.components =
                serde_json::from_value(json!({"Tag":{"name":"a"}, "Stats":{"hp":3}})).unwrap();
        }
        let mut store = Components::new(&scene, &definitions, &BTreeMap::new(), true);
        let mut ids = GenerationalPool::new(scene.len());
        let handles: Vec<_> = scene
            .iter()
            .map(|row| {
                let id = ids.insert(()).unwrap();
                store.replace(id, &row.components).unwrap();
                id
            })
            .collect();
        let initial = store.clone();
        store.prepare_columns(&definitions, &[], true, None);
        let mut spares =
            store.prepare_maps(&definitions, scene.iter_mut().map(|e| &mut e.components));
        let blank: ComponentValues = serde_json::from_value(json!({"Stats":{"hp":2}})).unwrap();
        let full: ComponentValues = serde_json::from_value(json!({
            "Tag": {"name":"x".repeat(4096)}, "Stats":{"hp":7}
        }))
        .unwrap();
        let buffers = |store: &Components| {
            let Column::Text(values) = &store.tables["Tag"].fields["name"] else {
                unreachable!()
            };
            let mut addresses = values.iter().map(|s| s.as_ptr()).collect::<Vec<_>>();
            addresses.sort_unstable();
            addresses
        };
        // An exhausted budget skips even the initial default clone. The
        // fallback must still copy real values and park the resulting entry.
        let mut fallback = ComponentSpares::for_definitions(&definitions, &mut Preparation(0));
        assert!(fallback.take("Tag").is_none());
        let mut values = ComponentValues::default();
        store.write_script_values(handles[0], &mut values, &mut fallback);
        assert_eq!(values, scene[0].components);
        fallback.retain(&mut values, |_| false);
        assert!(values.is_empty());
        assert_eq!(fallback.take("Tag").unwrap().1["name"], "a");

        let prepared = buffers(&store);
        for (&id, row) in handles.iter().zip(&mut scene) {
            store.replace(id, &blank).unwrap();
            store.write_script_values(id, &mut row.components, &mut spares);
            assert_eq!(row.components, blank);
        }
        for (&id, row) in handles.iter().zip(&mut scene).rev() {
            let (name, mut fields) = spares.take("Tag").expect("lost a removed row");
            let Value::String(text) = fields.get_mut("name").unwrap() else {
                unreachable!()
            };
            assert!(text.capacity() >= 4096);
            text.clear();
            text.push_str(full["Tag"]["name"].as_str().unwrap());
            row.components.insert(name, fields);
            store.replace(id, &full).unwrap();
            store.write_script_values(id, &mut row.components, &mut spares);
            assert_eq!(row.components, full);
        }
        assert_eq!(buffers(&store), prepared);
        store.copy_from(&initial);
        assert_eq!(buffers(&store), prepared);
        for id in handles {
            assert_eq!(store.read(id)["Tag"]["name"], "a");
        }
    }

    #[test]
    fn removing_a_row_moves_all_field_columns_together() {
        let definitions = BTreeMap::from([(
            "Stats".into(),
            ComponentDefinition {
                fields: BTreeMap::from([
                    (
                        "alive".into(),
                        FieldDefinition {
                            kind: FieldType::Boolean,
                            default: json!(true),
                        },
                    ),
                    (
                        "label".into(),
                        FieldDefinition {
                            kind: FieldType::String,
                            default: json!(""),
                        },
                    ),
                    (
                        "score".into(),
                        FieldDefinition {
                            kind: FieldType::Number,
                            default: json!(0),
                        },
                    ),
                ]),
            },
        )]);
        let stats = |score: u64| {
            serde_json::from_value(
                json!({"Stats":{"score":score,"alive":score%2==1,"label":score.to_string()}}),
            )
            .unwrap()
        };
        let mut ids = GenerationalPool::new(4);
        let scene = vec![Entity::ui_control(crate::UiKind::Label, [0.; 3]); 4];
        let mut store = Components::new(
            &scene,
            &definitions,
            &BTreeMap::from([("Stats".into(), 3)]),
            true,
        );
        let handles = [
            ids.insert(()).unwrap(),
            ids.insert(()).unwrap(),
            ids.insert(()).unwrap(),
        ];
        for (i, handle) in handles.iter().enumerate() {
            assert!(store.replace(*handle, &stats(i as u64)).unwrap());
        }
        let overflow = ids.insert(()).unwrap();
        assert_eq!(store.replace(overflow, &stats(99)), Err(CapacityError));
        assert!(store.read(overflow).is_empty());
        let mut frame = scene.clone();
        let mut spares = ComponentSpares::default();
        store.write_snapshot(&mut frame, &mut spares);
        assert_eq!(frame[0].components, stats(0));
        assert!(store.replace(handles[0], &ComponentValues::new()).unwrap());
        store.retain_snapshot_members(handles[0], &mut frame[0].components, &mut spares);
        store.write_snapshot(&mut frame, &mut spares);
        assert!(frame[0].components.is_empty());
        assert_eq!(frame[2].components, stats(2));
        assert_eq!(store.read(handles[2]), stats(2));
        assert!(!store.replace(handles[2], &stats(u64::MAX)).unwrap());
        assert_eq!(store.read(handles[2]), stats(u64::MAX));
        assert!(store.replace(handles[0], &stats(3)).unwrap());
        assert_eq!(store.read(handles[1]), stats(1));
    }
}
