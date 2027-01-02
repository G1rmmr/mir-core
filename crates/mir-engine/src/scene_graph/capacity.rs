//! Fixed pools reserve every slot even when idle. A slot moves between reserved,
//! active and retiring states without consuming a second row.
use super::{authors, persistent_sets, world_capacity};
use crate::{Entity, Project, Scene};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

/// Reservations needed to keep one scene resident.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScenePools {
    /// Rows occupied by entities declared directly in this scene.
    pub authored_rows: usize,
    /// Additional rows contributed by additive scenes.
    pub additive_rows: usize,
    /// Rows held for entities carried across scene boundaries.
    pub persistent_rows: usize,
    /// Rows per prefab, including child entities for every reserved instance.
    pub prefab_rows: BTreeMap<Uuid, usize>,
    /// Rows for sprite and group copies, indexed by prototype.
    pub sprite_rows: BTreeMap<Uuid, usize>,
    /// Number of attached instances per component type.
    pub component_attachments: BTreeMap<String, usize>,
    /// Number of entity script instances across reserved rows.
    pub entity_scripts: usize,
}

impl ScenePools {
    /// World rows before independent sprite and group pools are added.
    pub fn world_rows(&self) -> usize {
        self.authored_rows
            + self.additive_rows
            + self.persistent_rows
            + self.prefab_rows.values().sum::<usize>()
    }
    /// Total entity slots including all reserved copies.
    pub fn entity_slots(&self) -> usize {
        self.world_rows() + self.sprite_rows.values().sum::<usize>()
    }
    fn attach(&mut self, entity: &Entity, copies: usize) {
        for name in entity.components.keys() {
            *self.component_attachments.entry(name.clone()).or_default() += copies;
        }
        if entity.script.is_some() {
            self.entity_scripts += copies;
        }
    }

    /// Calculate reservations for one validated scene in its project.
    pub fn calculate(project: &Project, scene: &Scene) -> Result<Self, String> {
        let world = world_capacity(project, scene);
        let mut pools = Self {
            authored_rows: world.authored,
            additive_rows: world.additive_rows(),
            persistent_rows: world.persist_rows,
            ..Self::default()
        };
        for entity in &scene.entities {
            pools.attach(entity, 1);
            let slots = usize::from(entity.gameplay.spawn_capacity);
            if slots == 0 {
                continue;
            }
            // Independent sprites copy only visual data. Groups also carry component values.
            let parts = if entity.group {
                let parts = crate::composition::subtree(scene, entity.id)?;
                for member in &parts {
                    pools.attach(member, slots);
                }
                parts.len()
            } else {
                1
            };
            pools.sprite_rows.insert(entity.id, slots * parts);
        }
        for (id, _) in world.additive {
            if let Some(layer) = project.scenes().find(|s| s.id == id) {
                for entity in &layer.entities {
                    pools.attach(entity, 1);
                }
            }
        }
        for set in persistent_sets(project)
            .iter()
            .filter(|s| !authors(scene, s))
        {
            if let Some(home) = project.scenes().find(|s| s.id == set.home) {
                for entity in home.entities.iter().filter(|e| set.ids.contains(&e.id)) {
                    pools.attach(entity, 1);
                }
            }
        }
        for (id, prefab) in project.prefabs.iter().filter(|(_, p)| p.spawnable()) {
            pools.prefab_rows.insert(*id, prefab.spawn_rows());
            for entity in &prefab.entities {
                pools.attach(entity, usize::from(prefab.max_instances));
            }
        }
        Ok(pools)
    }
}

/// Per-scene deployment reservations and maximum counts for one active world.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PoolPlan {
    /// Reservations indexed by scene identifier.
    pub scenes: BTreeMap<Uuid, ScenePools>,
    /// Largest entity slot count among individual scenes.
    pub peak_entity_slots: usize,
    /// Distinct component types defined by the project.
    pub component_definitions: usize,
    /// Largest total attachment count in a single scene.
    pub peak_component_attachments: usize,
    /// System definitions including disabled systems.
    pub system_definitions: usize,
    /// Enabled systems instantiated in each world.
    pub system_instances_per_world: usize,
    /// User event slots reserved per tick when user events are present.
    pub user_events_per_tick: usize,
    /// Payload byte budget shared by user events during one tick.
    pub user_payload_bytes_per_tick: usize,
}

impl PoolPlan {
    /// Check every reserved row before export, even with a legacy player.
    /// Use calculate for editor analysis that must survive an invalid limit.
    pub fn for_deployment(project: &Project) -> Result<Self, String> {
        let plan = Self::calculate(project)?;
        for scene in project.scenes() {
            let pools = &plan.scenes[&scene.id];
            for (name, &limit) in &project.settings.max_component_instances {
                let required = pools.component_attachments.get(name).copied().unwrap_or(0);
                if required > limit {
                    return Err(format!(
                        "{}: component {name} needs {required} reserved instances, configured {limit}. Raise the instance limit or reduce reservations.",
                        scene.name
                    ));
                }
            }
        }
        Ok(plan)
    }

    /// Compute from the validated project. Each cached scene owns its own pools.
    pub fn calculate(project: &Project) -> Result<Self, String> {
        let mut plan = Self {
            component_definitions: project.components.len(),
            system_definitions: project.systems.len(),
            system_instances_per_world: project
                .systems
                .iter()
                .filter(|system| system.enabled)
                .count(),
            ..Self::default()
        };
        if !project.events.is_empty() {
            plan.user_events_per_tick = crate::MAX_USER_EVENTS_PER_TICK;
            plan.user_payload_bytes_per_tick = crate::MAX_USER_PAYLOAD_BYTES_PER_TICK;
        }
        for scene in project.scenes() {
            let pools = ScenePools::calculate(project, scene)?;
            plan.peak_entity_slots = plan.peak_entity_slots.max(pools.entity_slots());
            plan.peak_component_attachments = plan
                .peak_component_attachments
                .max(pools.component_attachments.values().sum());
            plan.scenes.insert(scene.id, pools);
        }
        Ok(plan)
    }
}
