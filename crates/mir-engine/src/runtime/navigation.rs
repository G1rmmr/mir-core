//! Grid pathfinding for NPC followers and guards around obstacles and solid tiles.
use super::Runtime;
use crate::{Entity, Scene, storage::EntityId, tilemap::Cell};
use glam::Vec2;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

const MAX_RADIUS: u8 = 16;
const MAX_CELLS: usize = (2 * MAX_RADIUS as usize + 1).pow(2);

/// Makes an NPC sprite walk a grid route toward a companion entity, around obstacles and solid tiles.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NpcFollow {
    /// Entity to follow, in the same scene and not the NPC itself; `None` keeps the NPC still.
    pub companion: Option<Uuid>,
    /// Movement speed in world units per second, 0.01-8.
    pub speed: f32,
    /// Half-width in one-unit cells of the square searched for a route, 1-16.
    pub search_radius: u8,
}

/// Makes an NPC sprite patrol waypoints, chase a target it can see and emit attack signals in range.
///
/// An entity cannot have both a guard and [`NpcFollow`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NpcGuard {
    /// Patrol points in world units, visited in order and repeated; 1-16 points.
    pub waypoints: Vec<[f32; 2]>,
    /// Entity the guard watches for and chases.
    pub target: Option<Uuid>,
    /// Movement speed in world units per second, 0.01-8.
    pub speed: f32,
    /// Half-width in one-unit cells of the square searched for a route, 1-16.
    pub search_radius: u8,
    /// Distance in world units within which an unobstructed target is seen; 0.25 up to `search_radius`.
    pub sight_radius: f32,
    /// Distance in world units within which a seen target is attacked; 0.1 up to `sight_radius`.
    pub attack_radius: f32,
    /// Ticks between attack signals while attacking, 1-3600.
    pub attack_interval: u16,
    /// Signal channel emitted on each attack.
    pub attack_signal: u16,
    /// Signal channel emitted when the guard starts chasing or attacking; none by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detect_signal: Option<u16>,
    /// Signal channel emitted when the guard returns to patrolling; none by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lose_signal: Option<u16>,
}

impl NpcGuard {
    pub(crate) fn validate(&self, entity: &Entity, scene: &Scene) -> Result<(), String> {
        NpcFollow {
            companion: self.target,
            speed: self.speed,
            search_radius: self.search_radius,
        }
        .validate(entity, scene)?;
        if entity.npc_follow.is_some()
            || !(1..=16).contains(&self.waypoints.len())
            || self.waypoints.iter().any(|point| !crate::gameplay::valid_vector(*point, 32_000.))
            || !(0.25..=f32::from(self.search_radius)).contains(&self.sight_radius)
            || !(0.1..=self.sight_radius).contains(&self.attack_radius)
            || !(1..=3600).contains(&self.attack_interval)
        {
            return Err(format!("{}: invalid guard patrol or attack settings", entity.name));
        }
        Ok(())
    }
}

impl NpcFollow {
    pub(crate) fn validate(self, entity: &Entity, scene: &Scene) -> Result<(), String> {
        if !entity.visual.as_ref().is_some_and(|v| {
            v.shape == crate::Shape::Sprite
                && (0..2).all(|axis| v.size[axis] * entity.transform.scale[axis].abs() <= 0.9)
        }) || entity.parent.is_some()
            || entity.body.is_some()
            || entity.player_controller.is_some()
            || !(0.01..=8.).contains(&self.speed)
            || !(1..=MAX_RADIUS).contains(&self.search_radius)
            || self
                .companion
                .is_some_and(|id| id == entity.id || !scene.entities.iter().any(|e| e.id == id))
        {
            return Err(format!(
                "{} needs an independent sprite, a valid companion and a bounded navigation radius",
                entity.name
            ));
        }
        Ok(())
    }
}

/// Latest navigation state of an NPC, shown in the debug overlay.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NavigationReason {
    /// No route has been planned yet, for example because there is no companion.
    CompanionMissing,
    /// The NPC is in the same cell as its destination.
    SameCell,
    /// The destination cell lies outside the search radius.
    BeyondSearchRadius,
    /// No open route to the destination exists within the search radius.
    Blocked,
    /// The NPC is following a planned route.
    Following,
    /// The route was replanned because obstacles moved.
    ObstacleChanged,
    /// A guard is walking between waypoints.
    Patrolling,
    /// A guard is within attack range of its target.
    Attacking,
}

#[derive(Default)]
struct CachedRoute {
    key: Option<(Cell, Cell, u64)>,
    cells: Vec<Cell>,
}

struct Agent {
    id: Uuid,
    handle: EntityId,
    target: Option<EntityId>,
    config: NpcFollow,
    route: CachedRoute,
    reason: NavigationReason,
    guard: Option<GuardState>,
}

struct GuardState {
    config: NpcGuard,
    waypoint: usize,
    cooldown: u16,
    detected: bool,
}

impl GuardState {
    fn destination(
        &mut self,
        position: Vec2,
        target: Option<Vec2>,
        obstacles: impl Iterator<Item = Box2D>,
    ) -> (Vec2, NavigationReason) {
        let sight = self.config.sight_radius;
        if let Some(target) = target
            && position.distance_squared(target) <= sight * sight
            && !obstacles.into_iter().any(|(center, size, _, _)| {
                super::gameplay::segment_aabb_fraction(
                    position.to_array(),
                    target.to_array(),
                    [center[0], center[1]],
                    size.map(|axis| axis * 0.5),
                )
                .is_some()
            })
        {
            let attack = self.config.attack_radius;
            let reason = if position.distance_squared(target) <= attack * attack {
                NavigationReason::Attacking
            } else {
                NavigationReason::Following
            };
            return (target, reason);
        }

        let mut destination = Vec2::from_array(self.config.waypoints[self.waypoint]);
        if position.distance_squared(destination) <= 0.0001 {
            self.waypoint = (self.waypoint + 1) % self.config.waypoints.len();
            destination = Vec2::from_array(self.config.waypoints[self.waypoint]);
        }
        (destination, NavigationReason::Patrolling)
    }
}

type Box2D = ([f32; 3], [f32; 2], f32, f32);

#[derive(Default)]
pub(super) struct Navigation {
    agents: Vec<Agent>,
    obstacles: Vec<Box2D>,
    revision: u64,
}

impl Navigation {
    pub(super) fn new(
        scene: &Scene,
        handles: &BTreeMap<Uuid, EntityId>,
        obstacle_capacity: usize,
    ) -> Self {
        let agents: Vec<_> = scene
            .entities
            .iter()
            .filter_map(|entity| {
                let guard = entity.npc_guard.clone();
                let config = entity.npc_follow.or_else(|| {
                    let guard = guard.as_ref()?;
                    Some(NpcFollow {
                        companion: guard.target,
                        speed: guard.speed,
                        search_radius: guard.search_radius,
                    })
                })?;
                Some(Agent {
                    id: entity.id,
                    handle: handles[&entity.id],
                    target: config.companion.map(|id| handles[&id]),
                    config,
                    route: CachedRoute {
                        key: None,
                        cells: Vec::with_capacity(if config.companion.is_some() || guard.is_some() {
                            (2 * usize::from(config.search_radius) + 1).pow(2) - 1
                        } else {
                            0
                        }),
                    },
                    reason: NavigationReason::CompanionMissing,
                    guard: guard.map(|config| GuardState {
                        config,
                        waypoint: 0,
                        cooldown: 0,
                        detected: false,
                    }),
                })
            })
            .collect();
        let obstacles = Vec::with_capacity(if agents.is_empty() { 0 } else { obstacle_capacity });
        Self { agents, obstacles, revision: 0 }
    }

    pub(super) fn reset(&mut self) {
        self.obstacles.clear();
        self.revision = 0;
        for agent in &mut self.agents {
            agent.route.key = None;
            agent.route.cells.clear();
            agent.reason = NavigationReason::CompanionMissing;
            if let Some(guard) = &mut agent.guard {
                guard.waypoint = 0;
                guard.cooldown = 0;
                guard.detected = false;
            }
        }
    }

    pub(super) fn present(
        &self,
        scene: &mut Scene,
        screen: &crate::hud::Screen<'_>,
        language: crate::localization::GameLanguage,
    ) {
        for (index, agent) in self.agents.iter().take(3).enumerate() {
            let reason = match agent.reason {
                NavigationReason::CompanionMissing => {
                    language.text("동료 없음", "Companion missing", "仲間がいません")
                }
                NavigationReason::SameCell => {
                    language.text("동료 위치 도착", "Reached companion", "仲間に到着")
                }
                NavigationReason::BeyondSearchRadius => {
                    language.text("탐색 범위 초과", "Beyond search radius", "探索範囲外")
                }
                NavigationReason::Blocked => language.text(
                    "통과 가능한 경로 없음",
                    "No open route",
                    "通行可能な経路なし",
                ),
                NavigationReason::Following => {
                    language.text("경로 추적", "Following route", "経路を追跡")
                }
                NavigationReason::ObstacleChanged => language.text(
                    "장애물 변경 후 재탐색",
                    "Replanned after obstacle change",
                    "障害物の変化で再探索",
                ),
                NavigationReason::Patrolling => language.text("순찰", "Patrolling", "巡回"),
                NavigationReason::Attacking => language.text("공격", "Attacking", "攻撃"),
            };
            let name = &scene.entities[agent.handle.slot()].name;
            scene.entities.push(screen.control(
                Uuid::from_u128(agent.id.as_u128() ^ 0xb5a3_c01e_f4c1_48c6_8c44_831a_30b3_db16),
                crate::UiKind::Label,
                format!("{name}: {reason}"),
                [0., -4.2 + index as f32 * 0.45, 896.],
                [(screen.aspect * 7.).min(6.4), 0.38],
                [1.; 4],
            ));
        }
    }
}

impl Runtime {
    /// Returns the navigation state and remaining route cells of an NPC entity, or `None` if it does not navigate.
    pub fn navigation_status(&self, entity: Uuid) -> Option<(NavigationReason, &[Cell])> {
        let agent = self
            .navigation
            .agents
            .iter()
            .find(|agent| agent.id == entity)?;
        Some((agent.reason, &agent.route.cells))
    }

    /// Moves the navigation agents; `game_ticks` is how many whole game ticks passed, which
    /// guard attack cooldowns count.
    pub(super) fn advance_navigation(&mut self, dt: f32, game_ticks: u32) {
        let navigation = &mut self.navigation;
        if navigation.agents.is_empty() {
            return;
        }
        let changed = navigation.obstacles != self.collision_scratch;
        if changed {
            navigation.obstacles.clone_from(&self.collision_scratch);
            navigation.revision = navigation.revision.wrapping_add(1);
        }
        let cell = |position: Vec2| [position.x.floor() as i16, position.y.floor() as i16];
        for agent in &mut navigation.agents {
            let target_world = agent.target.map(|target| {
                let transform = self.transforms.get(target).unwrap();
                super::physics::parent_matrix(target, &self.parents, &self.transforms)
                    .transform_point3(transform.position.into())
                    .truncate()
            });
            let transform = self.transforms.get_mut(agent.handle).unwrap();
            let position = Vec2::new(transform.position[0], transform.position[1]);
            let (target_world, intent) = if let Some(guard) = &mut agent.guard {
                guard.cooldown = guard
                    .cooldown
                    .saturating_sub(u16::try_from(game_ticks).unwrap_or(u16::MAX));
                let (destination, intent) = guard.destination(
                    position,
                    target_world,
                    navigation.obstacles.iter().chain(&self.tile_colliders).copied(),
                );
                let detected = intent != NavigationReason::Patrolling;
                if detected != guard.detected {
                    let signal = if detected { guard.config.detect_signal } else { guard.config.lose_signal };
                    if let Some(channel) = signal {
                        self.events.gameplay(super::events::Event::Signal { channel });
                    }
                    guard.detected = detected;
                }
                if intent == NavigationReason::Attacking {
                    agent.reason = intent;
                    agent.route.key = None;
                    agent.route.cells.clear();
                    if guard.cooldown == 0 {
                        self.events.gameplay(super::events::Event::Signal {
                            channel: guard.config.attack_signal,
                        });
                        guard.cooldown = guard.config.attack_interval;
                    }
                    continue;
                }
                (destination, Some(intent))
            } else if let Some(target_world) = target_world {
                (target_world, None)
            } else {
                continue;
            };
            let (start, goal) = (cell(position), cell(target_world));
            let radius = i32::from(agent.config.search_radius);
            let key = (start, goal, navigation.revision);
            let obstacle_changed = agent
                .route
                .key
                .is_some_and(|(_, _, revision)| revision != navigation.revision);
            let reaching_center = agent.route.cells.first() == Some(&start)
                && agent.route.key.is_some_and(|(_, old_goal, revision)| {
                    old_goal == goal && revision == navigation.revision
                })
                && position.distance_squared(center(start)) > 0.000_001;
            if agent.route.key != Some(key) && !reaching_center {
                agent.route.key = Some(key);
                let reason = find_route(
                    start,
                    goal,
                    radius,
                    navigation.obstacles.iter().chain(&self.tile_colliders),
                    &mut agent.route.cells,
                );
                agent.reason = if obstacle_changed && reason == NavigationReason::Following {
                    NavigationReason::ObstacleChanged
                } else {
                    reason
                };
            }
            if let Some(&next) = agent.route.cells.first() {
                let destination = center(next);
                let position =
                    position + (destination - position).clamp_length_max(agent.config.speed * dt);
                transform.position[..2].copy_from_slice(&position.to_array());
            } else if intent.is_some() && start == goal {
                let position =
                    position + (target_world - position).clamp_length_max(agent.config.speed * dt);
                transform.position[..2].copy_from_slice(&position.to_array());
            }
            if intent == Some(NavigationReason::Patrolling)
                && matches!(agent.reason, NavigationReason::Following | NavigationReason::SameCell)
            {
                agent.reason = NavigationReason::Patrolling;
            } else if intent == Some(NavigationReason::Following)
                && agent.reason == NavigationReason::Patrolling
            {
                agent.reason = NavigationReason::Following;
            }
        }
    }
}

fn center(cell: Cell) -> Vec2 {
    Vec2::from_array(cell.map(|axis| f32::from(axis) + 0.5))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Body, BodyKind, PlayerController2D, PressurePlate, Project, runtime::Input};

    #[test]
    fn v2_spawned_cover_matches_authored_cover_and_replans_on_removal() {
        use crate::{gameplay::Command, runtime::events::Event};
        let mut project = Project::new("Cover".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        project.settings.physics.version = crate::PhysicsVersion::V2;
        let target = Entity::sprite("Target", [2.5, 0.5, 0.], [0.4, 0.4, 1.], [1.; 4]);
        let mut guard = Entity::sprite("Guard", [0.5, 0.5, 0.], [0.4, 0.4, 1.], [1.; 4]);
        guard.npc_guard = Some(NpcGuard {
            waypoints: vec![[0.5, 0.5], [0.5, 1.5]],
            target: Some(target.id),
            speed: 1.,
            search_radius: 8,
            sight_radius: 5.,
            attack_radius: 2.5,
            attack_interval: 4,
            attack_signal: 21,
            detect_signal: Some(20),
            lose_signal: None,
        });
        let mut scout = Entity::sprite("Scout", [0.5, 0.5, 0.], [0.4, 0.4, 1.], [1.; 4]);
        scout.npc_follow = Some(NpcFollow {
            companion: Some(target.id), speed: 1., search_radius: 8,
        });
        let mut source = Entity::empty("Sound", [2.5, 0.5, 0.]);
        source.sound = Some(crate::Sound2D { radius: Some(10.), ..Default::default() });
        let (guard_id, scout_id, sound_id) = (guard.id, scout.id, source.id);
        project.scene.entities = vec![target, guard, scout, source];
        let mut wall = Entity::sprite("Wall", [1.5, 0.5, 0.], [0.8, 0.8, 1.], [1.; 4]);
        wall.body = Some(Body { kind: BodyKind::Static, ..Default::default() });
        let mut authored = project.clone();
        authored.scene.entities.push(wall.clone());
        let mut reference = Runtime::new(&authored).unwrap();
        wall.transform.position = [0.; 3];
        let prefab = Uuid::new_v4();
        project.prefabs.insert(prefab, crate::Prefab {
            id: prefab, name: "Wall".into(), max_instances: 1, entities: vec![wall],
        });
        let mut runtime = Runtime::new(&project).unwrap();
        let spawn = |offset| Command::SpawnPrefab {
            prefab, anchor: None, offset, rotation: 0., velocity: [0.; 2],
        };
        let step = |rt: &mut Runtime| rt.step(1. / 60., Input::default());
        let cast = |rt: &Runtime| rt.raycast_hit([0.5, 0.5], [2.5, 0.5], u32::MAX, guard_id);
        let signal = |rt: &Runtime, channel| rt.events.current().contains(&Event::Signal { channel });
        assert!(runtime.collision_scratch.capacity() >= 1);
        assert!(runtime.navigation.obstacles.capacity() >= 1);
        runtime.apply_gameplay_command(spawn([1.5, 0.5]));
        for _ in 0..3 {
            step(&mut runtime);
            step(&mut reference);
            assert_eq!(cast(&runtime).unwrap().point, cast(&reference).unwrap().point);
            assert_eq!(runtime.navigation_status(guard_id).unwrap().0, NavigationReason::Patrolling);
            assert!(!signal(&runtime, 20) && !signal(&runtime, 21));
            let path = runtime.navigation_status(scout_id).unwrap().1;
            assert_eq!(path, reference.navigation_status(scout_id).unwrap().1);
            assert!(!path.is_empty() && !path.contains(&[1, 0]));
            assert!(runtime.sound_occluded(sound_id));
        }
        runtime.apply_gameplay_command(Command::Despawn { entity: cast(&runtime).unwrap().entity });
        step(&mut runtime);
        assert!(cast(&runtime).is_none());
        assert!(signal(&runtime, 20) && signal(&runtime, 21));
        assert!(!runtime.sound_occluded(sound_id));
        assert!(runtime.navigation_status(scout_id).unwrap().1.contains(&[1, 0]));
        runtime.apply_gameplay_command(spawn([1.5, 2.5]));
        step(&mut runtime);
        assert!(cast(&runtime).is_none());
        assert_eq!(runtime.collision_scratch[0].0, [1.5, 2.5, 0.]);
        assert_eq!(runtime.navigation_status(guard_id).unwrap().0, NavigationReason::Attacking);

        // A replay must create cover via the game itself, not a host-side test command.
        use crate::{direction::{Action, Cue, Sequence, Trigger}, runtime::checkpoint};
        project.scene.sequences.push(Sequence {
            id: Uuid::new_v4(),
            name: "Place cover".into(),
            trigger: Trigger::SceneStarted,
            repeat: false,
            condition: None,
            cues: vec![Cue {
                id: Uuid::new_v4(),
                tick: 0,
                action: Action::Gameplay { command: spawn([1.5, 0.5]) },
            }],
            timing_constraints: Vec::new(),
            clock: Default::default(),
        });
        let mut game = Runtime::new(&project).unwrap();
        let mut trace = checkpoint::Trace::default();
        for _ in 0..4 {
            trace.record(checkpoint::Action::Tick(Input::default())).unwrap();
            step(&mut game);
        }
        assert!(cast(&game).is_some());
        let id = checkpoint::game_id(&project).unwrap();
        let bytes = checkpoint::encode(&id, 1, &trace, &game).unwrap();
        let (_, _, mut restored) = checkpoint::restore(&project, &id, &bytes).unwrap();
        step(&mut game);
        step(&mut restored);
        assert_eq!(game.navigation_status(scout_id), restored.navigation_status(scout_id));
        assert_eq!(checkpoint::state_hash(&game).unwrap(), checkpoint::state_hash(&restored).unwrap());
    }

    #[test]
    fn guard_patrols_behind_cover_and_attacks_on_fixed_ticks_after_detection() {
        use crate::{runtime::events::Event, tilemap::{Layer, Tile}};
        let mut project = Project::new("Guard fixture".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let target = Entity::sprite("Target", [2.5, 0.5, 0.], [0.4, 0.4, 1.], [1.; 4]);
        let mut guard = Entity::sprite("Guard", [0.5, 0.5, 0.], [0.4, 0.4, 1.], [1.; 4]);
        guard.npc_guard = Some(NpcGuard {
            waypoints: vec![[0.5, 0.5], [0.5, 1.5]],
            target: Some(target.id),
            speed: 6.,
            search_radius: 8,
            sight_radius: 5.,
            attack_radius: 0.75,
            attack_interval: 4,
            attack_signal: 21,
            detect_signal: Some(20),
            lose_signal: None,
        });
        let guard_id = guard.id;
        project.scene.entities = vec![target, guard];
        project.scene.tiles.push(Tile { cell: [1, 0], layer: Layer::Ground, texture: None, region: None });
        let run = |project: &Project, ticks| {
            let mut runtime = Runtime::new(project).unwrap();
            let mut hits = Vec::new();
            let mut detections = 0;
            for tick in 0..ticks {
                runtime.step(1. / 60., Input::default());
                if runtime.events.current().contains(&Event::Signal { channel: 21 }) {
                    hits.push(tick);
                }
                detections += usize::from(runtime.events.current().contains(&Event::Signal { channel: 20 }));
            }
            (runtime, hits, detections)
        };
        let (blocked, hits, detections) = run(&project, 4);
        assert!(hits.is_empty());
        assert_eq!(detections, 0);
        assert!(blocked.entity_position_2d(guard_id).unwrap()[1] > 0.5);
        assert_eq!(blocked.navigation_status(guard_id).unwrap().0, NavigationReason::Patrolling);
        project.scene.tiles.clear();
        let (chase, hits, detections) = run(&project, 32);
        assert_eq!(chase.navigation_status(guard_id).unwrap().0, NavigationReason::Attacking);
        assert!(hits.len() >= 3);
        assert_eq!(detections, 1);
        assert!(hits.windows(2).all(|pair| pair[1] - pair[0] == 4));
    }

    #[test]
    fn a_fast_companion_hits_the_tile_seam_and_routes_match_offscreen() {
        use crate::tilemap::{Layer, Tile};
        let mut project = Project::new("Navigation seam".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let mut actor = Entity::sprite("Runner", [14.5, 0.5, 0.], [0.5, 0.5, 1.], [1.; 4]);
        actor.player_controller = Some(PlayerController2D {
            speed: 600.,
            ..Default::default()
        });
        actor.body = Some(Body {
            kind: BodyKind::Dynamic,
            gravity: 0.,
            ..Default::default()
        });
        let mut scout = Entity::sprite("Scout", [13.5, 0.5, 0.], [0.4, 0.4, 1.], [1.; 4]);
        scout.npc_follow = Some(NpcFollow {
            companion: Some(actor.id),
            speed: 4.,
            search_radius: 12,
        });
        let scout_id = scout.id;
        project.scene.entities = vec![actor, scout];
        project.scene.tiles = [0, 1]
            .map(|y| Tile {
                cell: [16, y],
                layer: Layer::Ground,
                texture: None,
                region: None,
            })
            .to_vec();
        let mut visible = Runtime::new(&project).unwrap();
        let mut offscreen = Runtime::new(&project).unwrap();
        let outside = crate::camera::View {
            center: [-50., 100., 0.],
            ..Default::default()
        };
        for _ in 0..10 {
            let input = Input {
                move_x: 1.,
                ..Default::default()
            };
            visible.step(1. / 60., input.clone());
            offscreen.step(1. / 60., input);
            let _ = offscreen.presentation_snapshot_for(&outside);
            assert_eq!(visible.events.current(), offscreen.events.current());
            assert_eq!(
                visible.navigation_status(scout_id),
                offscreen.navigation_status(scout_id)
            );
            assert!((visible.snapshot().entities[0].transform.position[0] - 15.75).abs() < 0.0001);
            assert!(
                visible
                    .navigation_status(scout_id)
                    .unwrap()
                    .1
                    .iter()
                    .all(|cell| cell[0] < 16)
            );
        }
    }

    #[test]
    fn the_same_door_tick_invalidates_an_offscreen_npcs_path() {
        let mut project = Project::new("NPC navigation".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let mut actor = Entity::sprite("Companion", [0.5, 2.5, 0.], [0.5, 0.5, 1.], [1.; 4]);
        actor.player_controller = Some(PlayerController2D {
            speed: 4.,
            ..Default::default()
        });
        actor.body = Some(Body {
            kind: BodyKind::Dynamic,
            gravity: 0.,
            ..Default::default()
        });
        let mut door = Entity::sprite("Gate", [0.5, 0.5, 0.], [0.05, 15., 1.], [1.; 4]);
        door.body = Some(Body {
            kind: BodyKind::Static,
            ..Default::default()
        });
        let mut plate = Entity::sprite("Plate", actor.transform.position, [0.5, 0.5, 1.], [1.; 4]);
        plate.pressure_plate = Some(PressurePlate {
            actor: Some(actor.id),
            door: Some(door.id),
            ..Default::default()
        });
        let mut npc = Entity::sprite("Scout", [-3.5, 0.5, 0.], [0.40, 0.4, 1.], [1.; 4]);
        npc.npc_follow = Some(NpcFollow {
            companion: Some(actor.id),
            speed: 2.,
            search_radius: 6,
        });
        let (id, door_id) = (npc.id, door.id);
        let mut standalone = project.clone();
        project.scene.entities = vec![actor, door, plate, npc];
        standalone.scene = project.scene.clone();
        let (mut run, mut replay) = (
            Runtime::new(&project).unwrap(),
            Runtime::new(&standalone).unwrap(),
        );
        let mut closed = None;
        for tick in 0..16 {
            let input = if tick == 0 {
                Input::default()
            } else {
                Input {
                    move_x: 1.,
                    ..Default::default()
                }
            };
            run.step(1. / 60., input.clone());
            let offscreen = crate::camera::View {
                center: [40., 70., 0.],
                ..Default::default()
            };
            let _ = run.presentation_snapshot_for(&offscreen);
            replay.step(1. / 60., input);
            assert_eq!(run.events.current(), replay.events.current());
            assert_eq!(run.navigation_status(id), replay.navigation_status(id));
            if tick == 0 {
                assert_eq!(
                    run.navigation_status(id).unwrap().0,
                    NavigationReason::Following
                );
            }
            if run
                .events
                .current()
                .contains(&super::super::events::Event::DoorClosed { door: door_id })
            {
                assert_eq!(
                    run.navigation_status(id),
                    Some((NavigationReason::Blocked, [].as_slice()))
                );
                closed = Some(tick);
            }
        }
        assert!(closed.is_some());
        project
            .scene
            .entities
            .last_mut()
            .unwrap()
            .npc_follow
            .as_mut()
            .unwrap()
            .companion = None;
        let mut alone = Runtime::new(&project).unwrap();
        alone.step(1. / 60., Input::default());
        assert_eq!(
            alone.navigation_status(id).unwrap().0,
            NavigationReason::CompanionMissing
        );
    }
}

fn find_route<'a>(
    start: Cell,
    goal: Cell,
    radius: i32,
    obstacles: impl Iterator<Item = &'a Box2D>,
    path: &mut Vec<Cell>,
) -> NavigationReason {
    path.clear();
    if start == goal {
        return NavigationReason::SameCell;
    }
    let allowed = |cell: Cell| {
        (0..2).all(|axis| (i32::from(start[axis]) - i32::from(cell[axis])).abs() <= radius)
    };
    if !allowed(goal) {
        return NavigationReason::BeyondSearchRadius;
    }
    let width = 2 * radius + 1;
    let index = |[x, y]: Cell| {
        let x = i32::from(x) - i32::from(start[0]) + radius;
        let y = i32::from(y) - i32::from(start[1]) + radius;
        (y * width + x) as usize
    };
    let mut blocked = [false; MAX_CELLS];
    for (center, size, ..) in obstacles {
        let range = |axis: usize| {
            let lower = (center[axis] - size[axis] * 0.5).floor() as i32;
            let upper = (center[axis] + size[axis] * 0.5).ceil() as i32 - 1;
            lower
                .max(i32::from(start[axis]) - radius)
                .max(i32::from(i16::MIN))
                ..=upper
                    .min(i32::from(start[axis]) + radius)
                    .min(i32::from(i16::MAX))
        };
        for y in range(1) {
            for x in range(0) {
                blocked[index([x as i16, y as i16])] = true;
            }
        }
    }
    let mut pending = [start; MAX_CELLS];
    let mut parents = [None; MAX_CELLS];
    parents[index(start)] = Some(start);
    let (mut head, mut tail) = (0, 1);
    while head < tail {
        let cell = pending[head];
        head += 1;
        if cell == goal {
            let mut current = cell;
            while current != start {
                path.push(current);
                current = parents[index(current)].expect("visited navigation cell has a parent");
            }
            path.reverse();
            return NavigationReason::Following;
        }
        for [dx, dy] in [[1, 0], [0, 1], [-1, 0], [0, -1]] {
            let (Some(x), Some(y)) = (cell[0].checked_add(dx), cell[1].checked_add(dy)) else {
                continue;
            };
            let next = [x, y];
            if allowed(next) {
                let next_index = index(next);
                if !blocked[next_index] && parents[next_index].is_none() {
                    parents[next_index] = Some(cell);
                    pending[tail] = next;
                    tail += 1;
                }
            }
        }
    }
    NavigationReason::Blocked
}
