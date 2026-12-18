//! Project-owned data selection and schema migrations for game progress slots.

use crate::Project;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Progress a project saves. Entries name declarations in the project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Schema {
    /// Current progress schema version, starting at 1.
    pub version: u32,
    /// Game variables to save, by UUID.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub variables: BTreeSet<Uuid>,
    /// Game state tables to save, by UUID.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub tables: BTreeSet<Uuid>,
    /// Custom component types to save for live entities.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub components: BTreeSet<String>,
    /// Spawnable prefabs whose live instances travel with the session and are saved.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub prefabs: BTreeSet<Uuid>,
    /// Ordered steps from the oldest supported version through `version - 1`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub migrations: Vec<Migration>,
}

/// Declarative, side-effect-free changes for one schema version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Migration {
    /// Schema version this step reads. The step produces `from + 1`.
    pub from: u32,
    /// Variable IDs to change.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rename_variables: BTreeMap<Uuid, Uuid>,
    /// Table IDs to change.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rename_tables: BTreeMap<Uuid, Uuid>,
    /// Column IDs to change, keyed by table ID after any table rename.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rename_columns: BTreeMap<Uuid, BTreeMap<Uuid, Uuid>>,
    /// Component types to rename.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rename_components: BTreeMap<String, String>,
    /// Component fields to rename, keyed by type after any component rename.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rename_fields: BTreeMap<String, BTreeMap<String, String>>,
    /// Old scene IDs to redirect when resuming.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rename_scenes: BTreeMap<Uuid, Uuid>,
}

impl Schema {
    pub(crate) fn validate(&self, project: &Project) -> Result<(), String> {
        if self.version == 0 {
            return Err("Save schema version must be positive".into());
        }
        if self.migrations.len() > 64
            || self.migrations.iter().rev().zip(1..).any(|(step, offset)| {
                step.from == 0 || self.version.checked_sub(offset) != Some(step.from)
            })
        {
            return Err(
                "Save migrations must be consecutive through the current schema version".into(),
            );
        }
        if !self
            .variables
            .iter()
            .all(|id| project.settings.game_variables.contains_key(id))
            || !self
                .tables
                .iter()
                .all(|id| project.settings.state_tables.contains_key(id))
            || !self
                .components
                .iter()
                .all(|name| project.components.contains_key(name))
            || !self.prefabs.iter().all(|id| {
                project
                    .prefabs
                    .get(id)
                    .is_some_and(crate::Prefab::spawnable)
            })
        {
            return Err(
                "Save schema names an undefined variable, table, component or spawnable prefab"
                    .into(),
            );
        }
        if !self.prefabs.is_empty()
            && project
                .scenes()
                .flat_map(|scene| &scene.entities)
                .any(|entity| {
                    entity.id.as_u128() >> 64 == crate::runtime::spawn::PREFAB_SPAWN_PREFIX >> 64
                })
        {
            return Err("A scene entity ID uses the reserved persistent spawn namespace".into());
        }
        Ok(())
    }
}
