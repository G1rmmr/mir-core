//! Authored spawn commands and declared reservations. A reservation records what the
//! engine admits, while demand can only be bounded by accounting for producer lifetimes.

use crate::{
    Project,
    direction::{Action, Trigger},
    gameplay::{Command, SceneMode},
    logic_graph::Operation,
};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// One authored pool reservation or potential producer of spawn requests.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct SpawnSource {
    /// Identifier based on persistent authoring IDs, independent of document order.
    pub id: String,
    /// Location in the authored document, using IDs for entries in lists.
    pub location: String,
    /// Kind of reservation, authored command or imported host function.
    pub operation: String,
    /// Scene containing an authored command, when known.
    pub scene: Option<Uuid>,
    /// Graph or sequence containing the command, if any.
    pub producer: Option<Uuid>,
    /// Instances requested per invocation. Defaults to one for individual spawns.
    pub batch_size: u16,
    /// Whether the runtime reserves the whole batch before deducting its cost.
    pub atomic_charge: bool,
    /// Whether the enclosing graph or sequence accepts repeated triggers.
    pub repeats: bool,
    /// Whether control flow can revisit this command in the same graph run.
    pub wait_cycle: bool,
    /// Target entity, prefab or scene ID when statically known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_id: Option<Uuid>,
    /// Declared instance slots. A slot can contain a whole subtree.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reserved_instances: Option<u16>,
    /// UI button whose press triggers the enclosing graph or sequence, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub button_entity: Option<Uuid>,
    /// Stable reason code interpreted in conjunction with the source ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unresolved_reason_id: Option<&'static str>,
}

impl SpawnSource {
    fn new(location: String, operation: &str, target_id: Option<Uuid>, slots: Option<u16>) -> Self {
        Self {
            id: format!("{location}:{operation}"),
            location,
            operation: operation.to_owned(),
            scene: None,
            producer: None,
            batch_size: 1,
            atomic_charge: false,
            repeats: false,
            wait_cycle: false,
            target_id,
            reserved_instances: slots,
            button_entity: None,
            unresolved_reason_id: None,
        }
    }

    /// The host can resolve the actual target only when the script executes.
    pub(super) fn script(path: &str, operation: &str) -> Self {
        let mut source = Self::new(path.to_owned(), operation, None, None);
        source.unresolved_reason_id = Some("dynamic_spawn_demand_unproven");
        source
    }
}

fn button(trigger: &Trigger) -> Option<Uuid> {
    match trigger {
        Trigger::ButtonPressed { entity } => Some(*entity),
        _ => None,
    }
}

pub(super) fn collect(project: &Project) -> BTreeSet<SpawnSource> {
    let mut sources = BTreeSet::new();
    for prefab in project.prefabs.values().filter(|prefab| prefab.spawnable()) {
        sources.insert(SpawnSource::new(
            format!("prefabs/{}/max_instances", prefab.id),
            "prefab_pool",
            Some(prefab.id),
            Some(prefab.max_instances),
        ));
    }
    for set in &project.flow.additive {
        for &scene in &set.scenes {
            sources.insert(SpawnSource::new(
                format!("flow/additive/{}/scenes/{scene}", set.base),
                "additive_scene_slot",
                Some(scene),
                Some(1),
            ));
        }
    }
    for scene in project.scenes() {
        let mut pools = BTreeMap::new();
        for entity in &scene.entities {
            let location = || format!("scenes/{}/entities/{}/gameplay", scene.id, entity.id);
            let capacity = entity.gameplay.spawn_capacity;
            if capacity > 0 {
                pools.insert(entity.id, capacity);
                sources.insert(SpawnSource::new(
                    format!("{}/spawn_capacity", location()),
                    "prototype_pool",
                    Some(entity.id),
                    Some(capacity),
                ));
            }
            if entity.gameplay.persist {
                sources.insert(SpawnSource::new(
                    format!("{}/persist", location()),
                    "persistent_subtree",
                    Some(entity.id),
                    Some(1),
                ));
            }
        }
        // Command locations point at the actual node or cue, even if several producers use
        // the same target pool. Graph cycles and repeated triggers are analyzed separately.
        let mut command_source = |command,
                                  button_entity,
                                  producer,
                                  repeats,
                                  wait_cycle,
                                  location: &dyn Fn() -> String| {
            let (operation, target, slots, unresolved) = match command {
                Command::Spawn { prototype, .. } => (
                    "spawn_prototype",
                    prototype,
                    pools.get(&prototype).copied(),
                    Some("spawn_demand_unproven"),
                ),
                Command::SpawnPrefab { prefab, .. } | Command::SpawnPaidBatch { prefab, .. } => (
                    "spawn_prefab",
                    prefab,
                    project.prefabs.get(&prefab).map(|pool| pool.max_instances),
                    Some("spawn_demand_unproven"),
                ),
                Command::EnterScene {
                    scene: target,
                    mode: SceneMode::Additive,
                } => (
                    "open_additive_scene",
                    target,
                    crate::scene_graph::additive_scenes(project, scene.id)
                        .contains(&target)
                        .then_some(1),
                    None,
                ),
                _ => return,
            };
            let mut source = SpawnSource::new(location(), operation, Some(target), slots);
            if let Command::SpawnPaidBatch { count, .. } = command {
                source.batch_size = count;
                source.atomic_charge = true;
            }
            source.scene = Some(scene.id);
            source.producer = Some(producer);
            source.repeats = repeats;
            source.wait_cycle = wait_cycle;
            source.button_entity = button_entity;
            source.unresolved_reason_id = unresolved;
            sources.insert(source);
        };
        for graph in &scene.logic_graphs {
            for node in &graph.nodes {
                if let Operation::Command { command } = node.operation {
                    command_source(
                        command,
                        button(&graph.trigger),
                        graph.id,
                        graph.repeat,
                        super::demand::revisits(graph, node.id),
                        &|| {
                            format!(
                                "scenes/{}/logic_graphs/{}/nodes/{}",
                                scene.id, graph.id, node.id
                            )
                        },
                    );
                }
            }
        }
        for sequence in &scene.sequences {
            for cue in &sequence.cues {
                if let Action::Gameplay { command } = cue.action {
                    command_source(
                        command,
                        button(&sequence.trigger),
                        sequence.id,
                        sequence.repeat,
                        false,
                        &|| {
                            format!(
                                "scenes/{}/sequences/{}/cues/{}",
                                scene.id, sequence.id, cue.id
                            )
                        },
                    );
                }
            }
        }
    }
    sources
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Entity, Prefab,
        authoring::AdditiveSet,
        direction::{Cue, Sequence},
        logic_graph::{Graph, Node},
    };

    #[test]
    fn preserves_distinct_producers_and_pool_declarations_in_every_scene() {
        let mut project = Project::new("Spawn producers".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let mut other = project.scene.clone();
        other.id = Uuid::from_u128(10);
        other.name = "Garden".into();
        let mut additive = project.scene.clone();
        additive.id = Uuid::from_u128(19);
        additive.name = "Overlay".into();
        let button_id = Uuid::from_u128(11);
        let prefab_id = Uuid::from_u128(12);
        let prototype_id = Uuid::from_u128(13);
        let mut entity = Entity::sprite("Prototype", [0.; 3], [1.; 3], [1.; 4]);
        entity.id = prototype_id;
        entity.gameplay.spawn_capacity = 4;
        other.entities.push(entity);
        let mut button_entity = Entity::ui_control(crate::UiKind::Button, [0.; 3]);
        button_entity.id = button_id;
        other.entities.push(button_entity);
        project.prefabs.insert(
            prefab_id,
            Prefab {
                id: prefab_id,
                name: "Spawnable".into(),
                max_instances: 5,
                entities: vec![Entity::empty("Prefab root", [0.; 3])],
            },
        );

        let spawn = Command::Spawn {
            prototype: prototype_id,
            offset: [0.; 2],
            velocity: [0.; 2],
        };
        let spawn_prefab = Command::SpawnPrefab {
            prefab: prefab_id,
            anchor: None,
            offset: [0.; 2],
            rotation: 0.,
            velocity: [0.; 2],
        };
        let first = Uuid::from_u128(14);
        let second = Uuid::from_u128(15);
        other.logic_graphs.push(Graph {
            id: Uuid::from_u128(16),
            name: "Button graph".into(),
            trigger: Trigger::ButtonPressed { entity: button_id },
            repeat: true,
            entry: first,
            locals: [crate::game_state::Value::Number(0.); crate::logic_graph::LOCALS],
            nodes: vec![
                Node {
                    id: first,
                    position: [0; 2],
                    operation: Operation::Command { command: spawn },
                    next: Some(second),
                    otherwise: None,
                },
                Node {
                    id: second,
                    position: [0; 2],
                    operation: Operation::Command { command: spawn },
                    next: None,
                    otherwise: None,
                },
            ],
            clock: Default::default(),
        });
        other.sequences.push(Sequence {
            id: Uuid::from_u128(17),
            name: "Spawn sequence".into(),
            trigger: Trigger::SceneStarted,
            repeat: false,
            condition: None,
            cues: vec![
                Cue {
                    id: Uuid::from_u128(18),
                    tick: 0,
                    action: Action::Gameplay {
                        command: spawn_prefab,
                    },
                },
                Cue {
                    id: Uuid::from_u128(20),
                    tick: 1,
                    action: Action::Gameplay {
                        command: Command::EnterScene {
                            scene: additive.id,
                            mode: SceneMode::Additive,
                        },
                    },
                },
            ],
            timing_constraints: vec![],
            clock: Default::default(),
        });
        project.flow.additive.push(AdditiveSet {
            base: other.id,
            scenes: vec![additive.id],
        });
        let additive_id = additive.id;
        project.flow.scenes.push(other);
        project.flow.scenes.push(additive);
        project.validate().unwrap();

        let sources = collect(&project);
        assert_eq!(sources.len(), 7);
        let commands: Vec<_> = sources
            .iter()
            .filter(|s| s.operation == "spawn_prototype")
            .collect();
        assert_eq!(commands.len(), 2);
        assert_ne!(commands[0].id, commands[1].id);
        for command in commands {
            assert_eq!(command.button_entity, Some(button_id));
            assert_eq!(command.target_id, Some(prototype_id));
            assert_eq!(command.reserved_instances, Some(4));
            assert_eq!(command.unresolved_reason_id, Some("spawn_demand_unproven"));
        }
        let cue = sources
            .iter()
            .find(|s| s.operation == "spawn_prefab")
            .unwrap();
        assert!(cue.location.ends_with(&Uuid::from_u128(18).to_string()));
        assert_eq!(cue.target_id, Some(prefab_id));
        assert_eq!(cue.reserved_instances, Some(5));
        let open_scene = sources
            .iter()
            .find(|s| s.operation == "open_additive_scene")
            .unwrap();
        assert_eq!(open_scene.target_id, Some(additive_id));
        assert_eq!(open_scene.reserved_instances, Some(1));
        assert_eq!(open_scene.unresolved_reason_id, None);
        assert!(sources.iter().any(|s| s.operation == "additive_scene_slot"));
        assert!(sources.iter().any(|s| s.operation == "prototype_pool"));
        assert!(sources.iter().any(|s| s.operation == "prefab_pool"));

        project.flow.scenes[0].logic_graphs[0].nodes.reverse();
        project.flow.scenes.reverse();
        assert_eq!(collect(&project), sources);
    }

    #[test]
    fn paid_batch_requires_all_sources_in_the_same_pool_to_be_safe() {
        let mut project = Project::new("Costs".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let variable = Uuid::new_v4();
        let prefab = Uuid::new_v4();
        project.settings.game_variables.insert(
            variable,
            crate::gameplay::Variable {
                name: "credits".into(),
                initial: 10.,
            },
        );
        project.prefabs.insert(
            prefab,
            Prefab {
                id: prefab,
                name: "House".into(),
                max_instances: 3,
                entities: vec![Entity::empty("House", [0.; 3])],
            },
        );
        let batch = Command::SpawnPaidBatch {
            prefab,
            variable,
            count: 3,
            cost: 4.,
            anchor: None,
            offset: [0.; 2],
            rotation: 0.,
            velocity: [0.; 2],
        };
        let cue = |command| Cue {
            id: Uuid::new_v4(),
            tick: 0,
            action: Action::Gameplay { command },
        };
        project.scene.sequences.push(Sequence {
            id: Uuid::new_v4(),
            name: "Build".into(),
            trigger: Trigger::ActionPressed {
                action: "jump".into(),
            },
            repeat: true,
            condition: None,
            cues: vec![cue(batch)],
            timing_constraints: vec![],
            clock: Default::default(),
        });
        let demand = |p: &Project| {
            p.validate().unwrap();
            super::super::demand::collect(p, &mut collect(p))
                .into_values()
                .next()
                .unwrap()
        };
        let safe = demand(&project);
        assert_eq!((safe.repeated_per_tick, safe.risk_id), (3, None));
        project.prefabs.get_mut(&prefab).unwrap().max_instances = 2;
        assert!(project.validate().is_err());
        project.prefabs.get_mut(&prefab).unwrap().max_instances = 3;
        project.scene.sequences[0]
            .cues
            .push(cue(Command::SpawnPrefab {
                prefab,
                anchor: None,
                offset: [0.; 2],
                rotation: 0.,
                velocity: [0.; 2],
            }));
        let mixed = demand(&project);
        assert_eq!((mixed.repeated_per_tick, mixed.missing_slots), (4, Some(1)));
        assert!(mixed.risk_id.is_some());
    }

    #[test]
    fn reports_script_locations_without_predicting_targets() {
        let source = SpawnSource::script("scripts/producer.rs", "spawn");
        assert_eq!(source.location, "scripts/producer.rs");
        assert_eq!(source.id, "scripts/producer.rs:spawn");
        assert_eq!(source.target_id, None);
        assert_eq!(source.reserved_instances, None);
        assert_eq!(
            source.unresolved_reason_id,
            Some("dynamic_spawn_demand_unproven")
        );
    }
}
