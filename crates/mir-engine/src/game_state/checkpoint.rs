//! Read checkpoint rows into a prepared, idle world. The generation-only pass
//! runs the same validators without a destination. No temporary owned maps.
use super::*;
use crate::{Project, save::Schema};
use serde::de::{DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::ser::SerializeMap;

struct Map<V>(V);
impl<'de, V: Visitor<'de>> DeserializeSeed<'de> for Map<V> {
    type Value = V::Value;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_map(self.0)
    }
}
struct Seq<V>(V);
impl<'de, V: Visitor<'de>> DeserializeSeed<'de> for Seq<V> {
    type Value = V::Value;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_seq(self.0)
    }
}

pub(crate) fn read_records(
    bytes: &[u8],
    project: &Project,
    destination: Option<&mut State>,
    keys: &mut Vec<Uuid>,
) -> bool {
    let mut decoder = serde_json::Deserializer::from_slice(bytes);
    let reader = Tables {
        project,
        destination,
        keys: Some(keys),
        steps: &[],
    };
    matches!(decoder.deserialize_map(reader), Ok(true)) && decoder.end().is_ok()
}

pub(crate) fn read_selected_tables<'de, A: MapAccess<'de>>(
    map: &mut A,
    project: &Project,
    steps: &[crate::save::Migration],
    destination: Option<&mut State>,
) -> Result<bool, A::Error> {
    map.next_value_seed(Map(Tables {
        project,
        destination,
        keys: None,
        steps,
    }))
}

struct Tables<'a> {
    steps: &'a [crate::save::Migration],
    project: &'a Project,
    destination: Option<&'a mut State>,
    // v4 preserves physical slots. v6 only stores occupied rows in UUID order.
    keys: Option<&'a mut Vec<Uuid>>,
}
fn discard_remaining<'de, A: MapAccess<'de>>(map: &mut A) -> Result<bool, A::Error> {
    use serde::de::IgnoredAny;
    while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
    Ok(false)
}

impl<'de> Visitor<'de> for Tables<'_> {
    type Value = bool;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ordered game state tables")
    }
    fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> Result<bool, A::Error> {
        let settings = &self.project.settings;
        // Renaming can reverse UUID order. Use the destination schema for
        // lookup, but keep the source ID for each step's column mappings.
        let mut seen = [Uuid::nil(); MAX_TABLES];
        let mut count = 0;
        while let Some(source) = map.next_key::<Uuid>()? {
            let id = self.steps.iter().fold(source, |key, step| {
                step.rename_tables.get(&key).copied().unwrap_or(key)
            });
            if count == seen.len() || seen[..count].contains(&id) {
                map.next_value::<serde::de::IgnoredAny>()?;
                return discard_remaining(&mut map);
            }
            seen[count] = id;
            count += 1;
            if self.keys.is_none()
                && !settings
                    .save
                    .as_ref()
                    .is_some_and(|s| s.tables.contains(&id))
            {
                return Ok(false);
            }
            let Some(table) = settings.state_tables.get(&id) else {
                return Ok(false);
            };
            if table.fields.is_empty()
                || table.fields.len() > MAX_FIELDS
                || usize::from(table.capacity) * table.fields.len() > MAX_CELLS
            {
                return Ok(false);
            }
            let rows = if let Some(state) = &mut self.destination {
                let Some(live) = state.0.get_mut(&id) else {
                    return Ok(false);
                };
                if live.schema != *table {
                    return Ok(false);
                }
                Some(&mut live.rows)
            } else {
                None
            };
            let valid = if let Some(keys) = self.keys.as_deref_mut() {
                map.next_value_seed(Map(Records { table, rows, keys }))?
            } else {
                map.next_value_seed(Map(SelectedRows {
                    table,
                    rows,
                    source,
                    steps: self.steps,
                }))?
            };
            if !valid {
                return discard_remaining(&mut map);
            }
        }
        Ok(if self.keys.is_some() {
            count == settings.state_tables.len()
        } else {
            !self.steps.is_empty()
                || settings
                    .save
                    .as_ref()
                    .is_some_and(|s| count == s.tables.len())
        })
    }
}

struct Records<'a> {
    table: &'a Table,
    rows: Option<&'a mut Rows>,
    keys: &'a mut Vec<Uuid>,
}

impl<'de> Visitor<'de> for Records<'_> {
    type Value = bool;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("slot keys and cells")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<bool, A::Error> {
        let count = usize::from(self.table.capacity);
        self.keys.clear();
        if count > self.keys.capacity()
            || map.next_key::<&str>()? != Some("keys")
            || !map.next_value_seed(Seq(Keys(self.keys, count)))?
            || map.next_key::<&str>()? != Some("cells")
        {
            return Ok(false);
        }
        let cells = self.rows.map(|rows| {
            rows.keys.copy_from_slice(self.keys);
            rows.cells.as_mut_slice()
        });
        if !map.next_value_seed(Seq(Cells(self.keys, &self.table.fields, cells)))? {
            return Ok(false);
        }
        self.keys.sort_unstable();
        Ok(
            !self.keys.windows(2).any(|p| !p[0].is_nil() && p[0] == p[1])
                && map.next_key::<&str>()?.is_none(),
        )
    }
}

struct Keys<'a>(&'a mut Vec<Uuid>, usize);
impl<'de> Visitor<'de> for Keys<'_> {
    type Value = bool;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("row keys")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<bool, A::Error> {
        for _ in 0..self.1 {
            let Some(id) = seq.next_element()? else {
                return Ok(false);
            };
            self.0.push(id);
        }
        Ok(seq.next_element::<Uuid>()?.is_none())
    }
}
struct Cells<'a>(&'a [Uuid], &'a [Field], Option<&'a mut [Value]>);
impl<'de> Visitor<'de> for Cells<'_> {
    type Value = bool;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("typed cells")
    }
    fn visit_seq<A: SeqAccess<'de>>(mut self, mut seq: A) -> Result<bool, A::Error> {
        for (row, key) in self.0.iter().enumerate() {
            for (column, field) in self.1.iter().enumerate() {
                let Some(value) = seq.next_element()? else {
                    return Ok(false);
                };
                if !field.default.accepts(value) || (key.is_nil() && value != field.default) {
                    return Ok(false);
                }
                if let Some(cells) = &mut self.2 {
                    cells[row * self.1.len() + column] = value;
                }
            }
        }
        Ok(seq.next_element::<Value>()?.is_none())
    }
}

// Match the canonical BTreeMap order without rebuilding a map for every row.
fn field_order(table: &Table) -> [usize; MAX_FIELDS] {
    let mut fields = std::array::from_fn(|i| i);
    fields[..table.fields.len()].sort_unstable_by_key(|&i| table.fields[i].id);
    fields
}
struct SelectedRows<'a> {
    source: Uuid,
    steps: &'a [crate::save::Migration],
    table: &'a Table,
    rows: Option<&'a mut Rows>,
}
impl<'de> Visitor<'de> for SelectedRows<'_> {
    type Value = bool;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ordered selected rows")
    }
    fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> Result<bool, A::Error> {
        let width = self.table.fields.len();
        if let Some(rows) = &mut self.rows {
            rows.keys.fill(Uuid::nil());
            for (cell, field) in rows.cells.iter_mut().zip(self.table.fields.iter().cycle()) {
                *cell = field.default;
            }
        }
        let mut previous = Uuid::nil();
        let mut row = 0;
        while let Some(id) = map.next_key::<Uuid>()? {
            if id <= previous || row >= usize::from(self.table.capacity) {
                return Ok(false);
            }
            previous = id;
            let dest = self.rows.as_deref_mut().map(|rows| {
                rows.keys[row] = id;
                &mut rows.cells[row * width..(row + 1) * width]
            });
            if !map.next_value_seed(Map(SelectedFields {
                table: self.table,
                cells: dest,
                source: self.source,
                steps: self.steps,
            }))? {
                return discard_remaining(&mut map);
            }
            row += 1;
        }
        Ok(true)
    }
}
struct SelectedFields<'a> {
    table: &'a Table,
    cells: Option<&'a mut [Value]>,
    source: Uuid,
    steps: &'a [crate::save::Migration],
}
impl<'de> Visitor<'de> for SelectedFields<'_> {
    type Value = bool;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ordered typed fields")
    }
    fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> Result<bool, A::Error> {
        let mut seen = [Uuid::nil(); MAX_FIELDS];
        let mut count = 0;
        while let Some((id, value)) = map.next_entry::<Uuid, Value>()? {
            let mut table = self.source;
            let mut id = id;
            for step in self.steps {
                table = step.rename_tables.get(&table).copied().unwrap_or(table);
                if let Some(&new) = step
                    .rename_columns
                    .get(&table)
                    .and_then(|rules| rules.get(&id))
                {
                    id = new;
                }
            }
            if count == seen.len() || seen[..count].contains(&id) {
                return discard_remaining(&mut map);
            }
            seen[count] = id;
            count += 1;
            let Some(column) = self.table.fields.iter().position(|field| field.id == id) else {
                if self.steps.is_empty() {
                    return Ok(false);
                }
                // The owned reader drops retired columns and defaults new ones.
                continue;
            };
            if !self.table.fields[column].default.accepts(value) {
                return Ok(false);
            }
            if let Some(cells) = &mut self.cells {
                cells[column] = value;
            }
        }
        Ok(!self.steps.is_empty() || count == self.table.fields.len())
    }
}
struct Selected<'a> {
    state: &'a State,
    schema: &'a Schema,
}
impl State {
    pub(crate) fn selected_tables<'a>(&'a self, schema: &'a Schema) -> impl Serialize + 'a {
        Selected {
            state: self,
            schema,
        }
    }
}
impl Serialize for Selected<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(
            self.schema
                .tables
                .iter()
                .map(|id| (id, SortedRows(&self.state.0[id]))),
        )
    }
}
struct SortedRows<'a>(&'a LiveTable);
impl Serialize for SortedRows<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let table = self.0;
        let width = table.schema.fields.len();
        let fields = field_order(&table.schema);
        let mut indices = [0u16; MAX_CELLS];
        let mut count = 0;
        for (row, id) in table.rows.keys.iter().enumerate() {
            if !id.is_nil() {
                indices[count] = row as u16;
                count += 1;
            }
        }
        indices[..count].sort_unstable_by_key(|&row| table.rows.keys[usize::from(row)]);
        let mut map = serializer.serialize_map(Some(count))?;
        for &row in &indices[..count] {
            let row = usize::from(row);
            map.serialize_entry(
                &table.rows.keys[row],
                &SortedFields(
                    &table.schema.fields,
                    &fields[..width],
                    &table.rows.cells[table.range(row)],
                ),
            )?;
        }
        map.end()
    }
}
struct SortedFields<'a>(&'a [Field], &'a [usize], &'a [Value]);
impl Serialize for SortedFields<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(
            self.1
                .iter()
                .map(|&column| (self.0[column].id, self.2[column])),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (Project, State, Uuid, Address) {
        let mut project = Project::new("Rows".into(), "empty").unwrap();
        let table = Uuid::new_v4();
        let row = Uuid::from_u128(99);
        let address = Address {
            table,
            row,
            field: Uuid::from_u128(4),
        };
        let fields = [
            Value::Integer(7),
            Value::Number(1.5),
            Value::Reference(row),
            Value::Boolean(false),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, default)| Field {
            id: Uuid::from_u128(4 - i as u128),
            name: format!("Field{i}"),
            default,
        })
        .collect();
        project.settings.state_tables.insert(
            table,
            Table {
                name: "Inventory".into(),
                capacity: 4,
                fields,
                initial_rows: BTreeSet::from([row]),
            },
        );
        let mut source = State::new(&project.settings.state_tables);
        source.insert(table, Uuid::from_u128(1)).unwrap();
        source.write(address, Value::Integer(42)).unwrap();
        (project, source, table, address)
    }

    #[test]
    fn physical_rows_validate_shape_keys_and_vacant_cells_without_a_second_map() {
        let (project, source, id, address) = fixture();
        let mut keys = Vec::with_capacity(4);
        let mut target = State::new(&project.settings.state_tables);
        let bytes = serde_json::to_vec(&source).unwrap();
        let sample = allocation_counter::measure(|| {
            assert!(read_records(&bytes, &project, None, &mut keys));
            assert!(read_records(&bytes, &project, Some(&mut target), &mut keys));
        });
        assert_eq!(sample.count_total, 0);
        assert_eq!(target.read(address), Some(Value::Integer(42)));
        assert_eq!(serde_json::to_vec(&target).unwrap(), bytes);
        target.reset_initial_rows();
        assert_eq!(target.read(address), Some(Value::Integer(7)));
        assert!(target.insert(id, Uuid::from_u128(1)).is_some());
        for case in 0..5 {
            let mut invalid = source.clone();
            let rows = &mut invalid.0.get_mut(&id).unwrap().rows;
            match case {
                0 => rows.keys[1] = rows.keys[0],
                1 => rows.cells[0] = Value::Boolean(true),
                2 => rows.cells[8] = Value::Integer(2),
                3 => {
                    rows.keys.pop();
                }
                _ => {
                    rows.cells.pop();
                }
            }
            let bytes = serde_json::to_vec(&invalid).unwrap();
            assert!(!read_records(&bytes, &project, None, &mut keys));
        }
    }

    #[test]
    fn migrated_tables_and_columns_can_change_uuid_order_without_aliasing() {
        let (mut project, source, id, address) = fixture();
        let other = Uuid::from_u128(10);
        let first = Uuid::from_u128(11);
        let last = Uuid::from_u128(12);
        let mut table = project.settings.state_tables[&id].clone();
        table.name = "Other".into();
        project.settings.state_tables.insert(other, table);
        let mut steps: Vec<crate::save::Migration> = serde_json::from_value(serde_json::json!([{
            "from":1, "rename_tables":{first.to_string():id, last.to_string():other},
            "rename_columns":{id.to_string():{Uuid::from_u128(1).to_string():address.field,
                address.field.to_string():Uuid::from_u128(1)}}
        }]))
        .unwrap();
        project.settings.save = Some(
            serde_json::from_value(serde_json::json!({
                "version":2,"tables":[id,other]
            }))
            .unwrap(),
        );
        let rows = BTreeMap::from([(
            address.row,
            BTreeMap::from([
                (Uuid::from_u128(1), Value::Integer(42)),
                (address.field, Value::Boolean(true)),
            ]),
        )]);
        let bytes = serde_json::to_vec(&BTreeMap::from([
            (first, rows),
            (last, source.save_table(id)),
        ]))
        .unwrap();
        let mut target = State::new(&project.settings.state_tables);
        let read = |steps: &[crate::save::Migration], destination: Option<&mut State>| {
            let mut decoder = serde_json::Deserializer::from_slice(&bytes);
            decoder
                .deserialize_map(Tables {
                    project: &project,
                    destination,
                    keys: None,
                    steps,
                })
                .unwrap()
        };
        let counts = allocation_counter::measure(|| {
            assert!(read(&steps, None));
            assert!(read(&steps, Some(&mut target)));
        });
        assert_eq!((counts.count_total, counts.bytes_total), (0, 0));
        assert_eq!(target.read(address), Some(Value::Integer(42)));
        assert_eq!(
            target.read(Address {
                field: Uuid::from_u128(1),
                ..address
            }),
            Some(Value::Boolean(true))
        );
        assert_eq!(
            target.read(Address {
                table: other,
                ..address
            }),
            Some(Value::Integer(42))
        );
        steps[0].rename_tables.insert(last, id);
        assert!(!read(&steps, None));
        steps[0].rename_tables.insert(last, other);
        steps[0]
            .rename_columns
            .get_mut(&id)
            .unwrap()
            .remove(&address.field);
        assert!(!read(&steps, None));
    }

    #[test]
    fn selected_tables_match_owned_order_and_decode_without_allocation() {
        let (mut project, source, id, address) = fixture();
        project.settings.save = Some(
            serde_json::from_value(serde_json::json!({
                "version":1,"tables":[id]
            }))
            .unwrap(),
        );
        let schema = project.settings.save.as_ref().unwrap();
        let legacy = BTreeMap::from([(id, source.save_table(id))]);
        let expected = serde_json::to_vec(&legacy).unwrap();
        let mut bytes = Vec::with_capacity(expected.len());
        let mut target = State::new(&project.settings.state_tables);
        let sample = allocation_counter::measure(|| {
            serde_json::to_writer(&mut bytes, &source.selected_tables(schema)).unwrap();
            assert_eq!(bytes, expected);
            let reader = Tables {
                project: &project,
                destination: Some(&mut target),
                keys: None,
                steps: &[],
            };
            let mut d = serde_json::Deserializer::from_slice(&bytes);
            assert!(d.deserialize_map(reader).unwrap());
            d.end().unwrap();
        });
        assert_eq!(sample.count_total, 0);
        assert_eq!(target.read(address), Some(Value::Integer(42)));
        assert_eq!(target.save_table(id), legacy[&id]);
    }
}
