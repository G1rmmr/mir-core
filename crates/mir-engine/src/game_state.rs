//! Fixed-capacity typed records owned by the game session.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

mod checkpoint;
pub(crate) use checkpoint::{read_records, read_selected_tables};

const MAX_CELLS: usize = 16_384;
const MAX_FIELDS: usize = 32;
const MAX_TABLES: usize = 64;

/// Typed value of a game state cell; a field's default fixes the type its cells accept.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum Value {
    /// Floating-point number, limited to -1e9 through 1e9.
    Number(f64),
    /// 32-bit signed integer.
    Integer(i32),
    /// Boolean flag.
    Boolean(bool),
    /// Uuid reference.
    Reference(Uuid),
}

impl Value {
    pub(crate) fn accepts(self, value: Self) -> bool {
        match (self, value) {
            (Self::Number(_), Self::Number(value)) => crate::gameplay::valid_value(value),
            (Self::Integer(_), Self::Integer(_))
            | (Self::Boolean(_), Self::Boolean(_))
            | (Self::Reference(_), Self::Reference(_)) => true,
            _ => false,
        }
    }

    pub(crate) fn number(self) -> Option<f64> {
        match self {
            Self::Number(value) => Some(value),
            Self::Integer(value) => Some(f64::from(value)),
            _ => None,
        }
    }
}

/// One typed column of a game state table.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Field {
    /// Stable non-nil id, unique within the table.
    pub id: Uuid,
    /// Identifier unique within the table.
    pub name: String,
    /// Value every new or reset row starts with; its variant is the field's type.
    pub default: Value,
}

/// Fixed-capacity table of typed records authored in project settings.
///
/// A project holds at most 64 tables and 16,384 reserved cells (fields times capacity).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Table {
    /// Identifier unique among the project's tables.
    pub name: String,
    /// Number of row slots reserved for the whole session; must be at least 1.
    pub capacity: u16,
    /// Columns of every row, 1 to 32 fields.
    pub fields: Vec<Field>,
    /// Non-nil row ids present when the session starts, at most `capacity`; empty by default.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub initial_rows: BTreeSet<Uuid>,
}

/// Location of one cell: a field of a row in a table.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Address {
    /// Table id in the project's state tables.
    pub table: Uuid,
    /// Row id within the table.
    pub row: Uuid,
    /// Field id within the table.
    pub field: Uuid,
}

pub(crate) fn validate(tables: &BTreeMap<Uuid, Table>) -> Result<(), String> {
    let mut names = BTreeSet::new();
    let mut cells = 0;
    if tables.len() > MAX_TABLES {
        return Err("Game state exceeds the table limit".into());
    }
    for (&id, table) in tables {
        crate::validate_identifier(&table.name)?;
        let capacity = usize::from(table.capacity);
        if id.is_nil()
            || !names.insert(&table.name)
            || capacity == 0
            || table.initial_rows.contains(&Uuid::nil())
            || table.initial_rows.len() > capacity
            || table.fields.is_empty()
            || table.fields.len() > MAX_FIELDS
        {
            return Err(format!("{}: invalid game state table", table.name));
        }
        cells += table.fields.len() * capacity;
        if cells > MAX_CELLS {
            return Err(format!("Game state exceeds {MAX_CELLS} reserved cells"));
        }
        let mut ids = BTreeSet::new();
        let mut fields = BTreeSet::new();
        for field in &table.fields {
            crate::validate_identifier(&field.name)?;
            if field.id.is_nil()
                || !ids.insert(field.id)
                || !fields.insert(&field.name)
                || !field.default.accepts(field.default)
            {
                return Err(format!("{}: invalid field {}", table.name, field.name));
            }
        }
    }
    Ok(())
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Rows {
    keys: Vec<Uuid>,
    cells: Vec<Value>,
}

#[derive(Clone)]
struct LiveTable {
    schema: Table,
    rows: Rows,
}

impl LiveTable {
    fn range(&self, row: usize) -> std::ops::Range<usize> {
        let width = self.schema.fields.len();
        row * width..(row + 1) * width
    }

    fn reset(&mut self, row: usize) {
        let range = self.range(row);
        for (cell, field) in self.rows.cells[range].iter_mut().zip(&self.schema.fields) {
            *cell = field.default;
        }
    }

    fn locate(&self, row: Uuid, field: Uuid) -> Option<(usize, usize)> {
        if row.is_nil() {
            return None;
        }
        let index = self.rows.keys.iter().position(|&key| key == row)?;
        let field = self
            .schema
            .fields
            .iter()
            .position(|value| value.id == field)?;
        Some((self.range(index).start + field, field))
    }
}

#[derive(Clone, Default)]
pub(crate) struct State(BTreeMap<Uuid, LiveTable>);

pub(crate) type SavedRows = BTreeMap<Uuid, BTreeMap<Uuid, Value>>;

impl State {
    pub(crate) fn new(tables: &BTreeMap<Uuid, Table>) -> Self {
        Self(
            tables
                .iter()
                .map(|(&id, schema)| {
                    let slots = usize::from(schema.capacity);
                    let mut keys = vec![Uuid::nil(); slots];
                    for (key, &initial) in keys.iter_mut().zip(&schema.initial_rows) {
                        *key = initial;
                    }
                    let cells = (0..slots)
                        .flat_map(|_| schema.fields.iter().map(|f| f.default))
                        .collect();
                    (
                        id,
                        LiveTable {
                            schema: schema.clone(),
                            rows: Rows { keys, cells },
                        },
                    )
                })
                .collect(),
        )
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn read(&self, address: Address) -> Option<Value> {
        let table = self.0.get(&address.table)?;
        let (cell, _) = table.locate(address.row, address.field)?;
        Some(table.rows.cells[cell])
    }

    pub(crate) fn write(&mut self, address: Address, value: Value) -> Option<()> {
        let table = self.0.get_mut(&address.table)?;
        let (cell, field) = table.locate(address.row, address.field)?;
        if !table.schema.fields[field].default.accepts(value) {
            return None;
        }
        table.rows.cells[cell] = value;
        Some(())
    }

    pub(crate) fn insert(&mut self, id: Uuid, row: Uuid) -> Option<()> {
        let table = self.0.get_mut(&id)?;
        if row.is_nil() || table.rows.keys.contains(&row) {
            return None;
        }
        let index = table.rows.keys.iter().position(Uuid::is_nil)?;
        table.rows.keys[index] = row;
        Some(())
    }

    pub(crate) fn remove(&mut self, id: Uuid, row: Uuid) -> Option<()> {
        let table = self.0.get_mut(&id)?;
        if row.is_nil() {
            return None;
        }
        let index = table.rows.keys.iter().position(|&key| key == row)?;
        table.rows.keys[index] = Uuid::nil();
        table.reset(index);
        Some(())
    }

    pub(crate) fn reset_initial_rows(&mut self) {
        for table in self.0.values_mut() {
            table.rows.keys.fill(Uuid::nil());
            for (slot, &initial) in table.rows.keys.iter_mut().zip(&table.schema.initial_rows) {
                *slot = initial;
            }
            for row in 0..table.rows.keys.len() {
                table.reset(row);
            }
        }
    }

    pub(crate) fn copy_cells_from(&mut self, source: &Self) {
        for (id, destination) in &mut self.0 {
            let source = &source.0[id];
            destination.rows.keys.copy_from_slice(&source.rows.keys);
            destination.rows.cells.copy_from_slice(&source.rows.cells);
        }
    }

    pub(crate) fn restore(&mut self, saved: BTreeMap<Uuid, Rows>) -> Result<(), String> {
        if !saved.keys().eq(self.0.keys()) {
            return Err("Saved game state tables do not match the project".into());
        }
        for (id, rows) in saved {
            let table = self.0.get_mut(&id).expect("matching table IDs");
            let mut keys = BTreeSet::new();
            if rows.keys.len() != table.rows.keys.len()
                || rows.cells.len() != table.rows.cells.len()
                || rows
                    .keys
                    .iter()
                    .any(|&key| !key.is_nil() && !keys.insert(key))
                || rows.cells.iter().enumerate().any(|(index, &cell)| {
                    let width = table.schema.fields.len();
                    let default = table.schema.fields[index % width].default;
                    !default.accepts(cell) || (rows.keys[index / width].is_nil() && cell != default)
                })
            {
                return Err(format!(
                    "{}: saved rows do not match the schema",
                    table.schema.name
                ));
            }
            table.rows = rows;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn save_table(&self, id: Uuid) -> SavedRows {
        let table = &self.0[&id];
        table
            .rows
            .keys
            .iter()
            .enumerate()
            .filter(|(_, id)| !id.is_nil())
            .map(|(row, &id)| {
                let fields = table
                    .schema
                    .fields
                    .iter()
                    .zip(&table.rows.cells[table.range(row)])
                    .map(|(field, &value)| (field.id, value))
                    .collect();
                (id, fields)
            })
            .collect()
    }

    pub(crate) fn restore_table(&mut self, id: Uuid, rows: SavedRows) -> Result<(), String> {
        let table = self.0.get_mut(&id).ok_or("Missing saved table")?;
        if rows.len() > table.rows.keys.len() || rows.contains_key(&Uuid::nil()) {
            return Err(format!(
                "Invalid row IDs or capacity for saved table {}",
                table.schema.name
            ));
        }
        table.rows.keys.fill(Uuid::nil());
        for row in 0..table.rows.keys.len() {
            table.reset(row);
        }
        for (row, (key, fields)) in rows.into_iter().enumerate() {
            table.rows.keys[row] = key;
            let start = table.range(row).start;
            for (column, field) in table.schema.fields.iter().enumerate() {
                if let Some(&value) = fields.get(&field.id) {
                    if !field.default.accepts(value) {
                        return Err(format!(
                            "Wrong saved cell type for {}.{}",
                            table.schema.name, field.name
                        ));
                    }
                    table.rows.cells[start + column] = value;
                }
            }
        }
        Ok(())
    }
}

impl Serialize for State {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.0.iter().map(|(id, table)| (id, &table.rows)))
    }
}
