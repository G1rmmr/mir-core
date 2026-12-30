//! Fixed pools reserve every slot even when idle. A slot moves between reserved,
//! active and retiring states without consuming a second row.
use super::{authors, persistent_sets, world_capacity};
use crate::{Entity, Project, Scene};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScenePools {
    pub authored_rows: usize,
    pub additive_rows: usize,
    pub persistent_rows: usize,
    pub prefab_rows: BTreeMap<Uuid, usize>,
    pub sprite_rows: BTreeMap<Uuid, usize>,
    pub component_attachments: BTreeMap<String, usize>,
    pub entity_scripts: usize,
}

impl ScenePools {
    pub fn world_rows(&self) -> usize {
        self.authored_rows
            + self.additive_rows
            + self.persistent_rows
            + self.prefab_rows.values().sum::<usize>()
    }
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

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PoolPlan {
    pub scenes: BTreeMap<Uuid, ScenePools>,
    pub peak_entity_slots: usize,
    pub component_definitions: usize,
    pub peak_component_attachments: usize,
    pub system_definitions: usize,
    pub system_instances_per_world: usize,
    pub user_events_per_tick: usize,
    pub user_payload_bytes_per_tick: usize,
}

impl PoolPlan {
    /// Keep analysis available to the editor even when deployment is blocked.
    /// Only packages carrying a plan opt in to checking all reserved rows.
    pub(crate) fn for_deployment(project: &Project) -> Result<Self, String> {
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
