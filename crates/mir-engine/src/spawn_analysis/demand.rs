//! Bounds on authored requests before any successful hit or optional despawn.
//! A finite reservation alone says nothing about the number of future requests.
use super::SpawnSource;
use crate::{Project, logic_graph::Graph};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Combined demand from all producers of one pool, or one dynamic script import.
#[derive(Debug, Clone, Eq, PartialEq, Serialize)]
pub struct Demand {
    /// Stable source IDs contributing to this report.
    pub sources: BTreeSet<String>,
    /// Reserved instance slots, if the target pool can be identified.
    pub capacity: Option<usize>,
    /// Total requests from producers that can run only once.
    pub one_shot_requests: usize,
    /// Upper bound per activation of all repeating producers, assuming no returns.
    pub repeated_requests: usize,
    /// Number of distinct graph and sequence IDs that can request another batch.
    pub repeating_producers: usize,
    /// Whether a path through a graph can return to one of its spawn nodes.
    pub wait_cycle: bool,
    /// Concurrent requests before any optional visual replacement.
    pub maximum_requests: Option<usize>,
    /// Fixed sprite lifetime in host ticks, if automatic release is enabled.
    pub lifetime_ticks: Option<u16>,
    /// Worst-case requests per host tick, including repeated graph visits.
    pub repeated_per_tick: usize,
    /// Whether the pool may evict the oldest visual effect when full.
    pub replaces_oldest_effect: bool,
    /// One-based batch at which capacity first falls short assuming no returns.
    pub first_short_batch: Option<usize>,
    /// Additional slots needed to admit that first short batch.
    pub missing_slots: Option<usize>,
    /// Stable reason for blocking distribution, or `None` for an accepted pool.
    pub risk_id: Option<&'static str>,
}

// A wait elsewhere in a graph must not turn a one-shot branch into a loop.
pub(super) fn revisits(graph: &Graph, start: Uuid) -> bool {
    let mut seen = BTreeSet::new();
    let mut pending = vec![start];
    while let Some(id) = pending.pop() {
        if !seen.insert(id) {
            continue;
        }
        if let Some(node) = graph.nodes.iter().find(|n| n.id == id) {
            for next in [node.next, node.otherwise].into_iter().flatten() {
                if next == start {
                    return true;
                }
                pending.push(next);
            }
        }
    }
    false
}

pub(super) fn collect(
    project: &Project,
    sources: &mut BTreeSet<SpawnSource>,
) -> BTreeMap<String, Demand> {
    let mut groups: BTreeMap<String, Vec<&SpawnSource>> = BTreeMap::new();
    for source in sources.iter().filter(|s| s.unresolved_reason_id.is_some()) {
        let key = match (source.scene, source.target_id) {
            (Some(scene), Some(target)) => format!("{scene}/{}/{target}", source.operation),
            _ => source.id.clone(),
        };
        groups.entry(key).or_default().push(source);
    }
    let mut reports = BTreeMap::new();
    let mut verdicts = BTreeMap::new();
    for (key, group) in groups {
        let first = group[0];
        let capacity = first.reserved_instances.map(usize::from);
        let dynamic = first.target_id.is_none();
        let persistent =
            first.operation == "spawn_prefab"
                && project.settings.save.as_ref().is_some_and(|save| {
                    first.target_id.is_some_and(|id| save.prefabs.contains(&id))
                });
        let wait_cycle = group.iter().any(|s| s.wait_cycle);
        let repeats = |s: &&SpawnSource| s.repeats || s.wait_cycle || persistent;
        let repeated_requests = group
            .iter()
            .copied()
            .filter(repeats)
            .map(|s| usize::from(s.batch_size))
            .sum::<usize>();
        let repeating_producers = group
            .iter()
            .copied()
            .filter(repeats)
            .filter_map(|s| s.producer)
            .collect::<BTreeSet<_>>()
            .len();
        let one_shot_requests = if dynamic {
            0
        } else {
            group
                .iter()
                .map(|s| usize::from(s.batch_size))
                .sum::<usize>()
                - repeated_requests
        };
        let settings = first
            .scene
            .and_then(|id| project.scenes().find(|s| s.id == id))
            .filter(|_| first.operation == "spawn_prototype")
            .and_then(|scene| {
                scene
                    .entities
                    .iter()
                    .find(|e| Some(e.id) == first.target_id)
            })
            .map(|entity| entity.gameplay);
        let lifetime_ticks = settings.map(|s| s.spawn_lifetime_ticks).filter(|&n| n != 0);
        let replaces_oldest_effect = settings.is_some_and(|s| s.replace_oldest_effect);
        // Each sequence cursor runs once per host tick. Graph cycles can resume
        // past several waits. Expiration precedes the next tick's producers.
        let repeated_per_tick = group
            .iter()
            .copied()
            .filter(repeats)
            .map(|source| {
                usize::from(source.batch_size)
                    * if source.wait_cycle {
                        crate::logic_graph::MAX_NODE_VISITS_PER_TICK
                    } else {
                        1
                    }
            })
            .sum::<usize>();
        let maximum_requests = if dynamic {
            None
        } else if repeated_requests == 0 {
            Some(one_shot_requests)
        } else {
            lifetime_ticks
                .and_then(|ticks| repeated_per_tick.checked_mul(usize::from(ticks)))
                .and_then(|n| n.checked_add(one_shot_requests))
        };
        let risk_id = if dynamic {
            Some("dynamic_spawn_demand_unproven")
        } else if capacity.is_some_and(|n| {
            n > 0
                && (replaces_oldest_effect
                    || group
                        .iter()
                        .all(|s| s.atomic_charge && usize::from(s.batch_size) <= n))
        }) {
            None
        } else if let Some(maximum) = maximum_requests {
            capacity
                .is_none_or(|n| n < maximum)
                .then_some("spawn_capacity_exceeded")
        } else if wait_cycle {
            Some("spawn_wait_cycle")
        } else {
            Some("spawn_demand_unproven")
        };
        let shortage = capacity.filter(|_| risk_id.is_some()).and_then(|n| {
            if one_shot_requests > n {
                return Some((1, one_shot_requests - n));
            }
            if repeated_requests == 0 {
                return None;
            }
            let remaining = n - one_shot_requests;
            Some((
                remaining / repeated_requests + 1,
                repeated_requests - remaining % repeated_requests,
            ))
        });
        for s in &group {
            verdicts.insert(s.id.clone(), risk_id);
        }
        reports.insert(
            key,
            Demand {
                sources: group.iter().map(|s| s.id.clone()).collect(),
                capacity,
                one_shot_requests,
                repeated_requests,
                repeating_producers,
                wait_cycle,
                maximum_requests,
                lifetime_ticks,
                repeated_per_tick,
                replaces_oldest_effect,
                first_short_batch: shortage.map(|s| s.0),
                missing_slots: shortage.map(|s| s.1),
                risk_id,
            },
        );
    }
    *sources = std::mem::take(sources)
        .into_iter()
        .map(|mut s| {
            if let Some(reason) = verdicts.get(&s.id) {
                s.unresolved_reason_id = *reason;
            }
            s
        })
        .collect();
    reports
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Entity,
        direction::Trigger,
        game_state::Value,
        gameplay::Command,
        logic_graph::{LOCALS, Node, Operation},
    };
    #[test]
    fn misses_and_wait_cycles_are_not_bounded_by_the_pool() {
        let mut project = Project::new("Shots".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let mut shot = Entity::sprite("Projectile", [0.; 3], [1.; 3], [1.; 4]);
        shot.gameplay.spawn_capacity = 32;
        let prototype = shot.id;
        project.scene.entities.push(shot);
        let id = Uuid::from_u128;
        let nodes = (1..=3)
            .map(|n| Node {
                id: id(n),
                position: [0; 2],
                operation: Operation::Command {
                    command: Command::Spawn {
                        prototype,
                        offset: [0.; 2],
                        velocity: [1.; 2],
                    },
                },
                next: (n < 3).then(|| id(n + 1)),
                otherwise: None,
            })
            .collect();
        let button = Entity::ui_control(crate::UiKind::Button, [0.; 3]);
        let trigger = Trigger::ButtonPressed { entity: button.id };
        project.scene.entities.push(button);
        project.scene.logic_graphs.push(Graph {
            id: id(5),
            name: "Fire".into(),
            trigger,
            repeat: true,
            entry: id(1),
            locals: [Value::Number(0.); LOCALS],
            nodes,
            clock: Default::default(),
        });
        let analyze = |p: &Project| {
            p.validate().unwrap();
            let mut sources = super::super::spawns::collect(p);
            let d = collect(p, &mut sources).into_values().next().unwrap();
            assert!(
                sources
                    .iter()
                    .filter(|s| s.producer.is_some())
                    .all(|s| s.unresolved_reason_id == d.risk_id)
            );
            d
        };
        let repeated = analyze(&project);
        assert_eq!(
            (repeated.repeating_producers, repeated.repeated_requests),
            (1, 3)
        );
        assert_eq!(
            (repeated.first_short_batch, repeated.missing_slots),
            (Some(11), Some(1))
        );
        assert_eq!(repeated.maximum_requests, None);
        let index = project
            .scene
            .entities
            .iter()
            .position(|e| e.id == prototype)
            .unwrap();
        project.scene.entities[index].gameplay.spawn_lifetime_ticks = 11;
        let short = analyze(&project);
        assert_eq!(
            (short.maximum_requests, short.missing_slots),
            (Some(33), Some(1))
        );
        project.scene.entities[index].gameplay.spawn_lifetime_ticks = 10;
        let safe = analyze(&project);
        assert_eq!(
            (safe.maximum_requests, safe.risk_id, safe.first_short_batch),
            (Some(30), None, None)
        );
        project.scene.entities[index].gameplay.spawn_lifetime_ticks = 0;
        project.scene.logic_graphs[0].repeat = false;
        let finite = analyze(&project);
        assert_eq!((finite.maximum_requests, finite.risk_id), (Some(3), None));
        let graph = &mut project.scene.logic_graphs[0];
        graph.nodes[2].next = Some(id(4));
        graph.nodes.push(Node {
            id: id(4),
            position: [0; 2],
            operation: Operation::Wait { ticks: 2 },
            next: Some(id(2)),
            otherwise: None,
        });
        let cycle = analyze(&project);
        assert_eq!((cycle.one_shot_requests, cycle.repeated_requests), (1, 2));
        assert_eq!(cycle.risk_id, Some("spawn_wait_cycle"));
        project.scene.entities[index].gameplay.spawn_lifetime_ticks = 3;
        let bounded = analyze(&project);
        assert_eq!(
            (bounded.maximum_requests, bounded.risk_id),
            (Some(31), None)
        );
    }
}
