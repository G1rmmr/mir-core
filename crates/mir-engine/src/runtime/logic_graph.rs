use super::{
    Runtime,
    events::{Event, TickEvents},
};
use crate::{
    Project,
    input::InputFrame,
    direction::Trigger,
    game_state::Value,
    gameplay::Command,
    logic_graph::{LOCALS, Math, Operand, Operation, Program},
};
use serde::Serialize;
use uuid::Uuid;

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct SavedLogic {
    tick: u64,
    real_tick: u64,
    graphs: super::progress::cursors::Cursors<Option<SavedCursor>>,
}

impl SavedLogic {
    pub(super) fn reserve(&mut self, count: usize) {
        self.graphs.reserve(count);
    }

    pub(super) fn seed<'de>(&mut self) -> impl serde::de::DeserializeSeed<'de, Value = bool> + '_ {
        super::progress::cursors::Clock {
            tick: &mut self.tick,
            real_tick: &mut self.real_tick,
            key: "graphs",
            entries: &mut self.graphs,
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SavedCursor {
    next: Option<Uuid>,
    ready_at: u64,
    target: Option<Uuid>,
    locals: [Value; LOCALS],
}

#[derive(Clone, Copy, Serialize)]
struct Cursor {
    next: Option<usize>,
    ready_at: u64,
    target: Option<Uuid>,
    locals: [Value; LOCALS],
}

struct Runner {
    program: Program,
    cursor: Option<Cursor>,
    finished: bool,
}

#[derive(Default)]
pub(super) struct Logic {
    /// Game ticks since the world started.
    tick: u64,
    /// Real ticks since the world started, for graphs on the real clock.
    real_tick: u64,
    runners: Vec<Runner>,
}

impl Logic {
    pub(super) fn save(&self, scene: &crate::Scene, saved: &mut SavedLogic) {
        saved.tick = self.tick;
        saved.real_tick = self.real_tick;
        saved.graphs.replace(scene
            .logic_graphs
            .iter()
            .zip(&self.runners)
            .filter_map(|(graph, runner)| {
                if runner.finished {
                    return Some((graph.id, None));
                }
                runner.cursor.map(|cursor| {
                    (
                        graph.id,
                        Some(SavedCursor {
                            next: cursor.next.map(|index| graph.nodes[index].id),
                            ready_at: cursor.ready_at,
                            target: cursor.target,
                            locals: cursor.locals,
                        }),
                    )
                })
            }));
    }

    pub(super) fn restore(&mut self, scene: &crate::Scene, saved: &SavedLogic) {
        self.tick = saved.tick;
        self.real_tick = saved.real_tick;
        for (graph, runner) in scene.logic_graphs.iter().zip(&mut self.runners) {
            match saved.graphs.get(&graph.id) {
                Some(Some(cursor)) => {
                    let next = graph
                        .nodes
                        .iter()
                        .position(|node| Some(node.id) == cursor.next);
                    runner.cursor = Some(Cursor {
                        next,
                        ready_at: cursor.ready_at,
                        target: cursor.target,
                        locals: cursor.locals,
                    });
                }
                Some(None) => runner.finished = true,
                None => {}
            }
        }
    }

    pub(super) fn new(project: &Project) -> Result<Self, String> {
        let runners = project
            .scene
            .logic_graphs
            .iter()
            .map(|graph| {
                Ok(Runner {
                    program: graph.compile(&project.scene, project)?,
                    cursor: None,
                    finished: false,
                })
            })
            .collect::<Result<_, String>>()?;
        Ok(Self {
            tick: 0,
            real_tick: 0,
            runners,
        })
    }

    pub(super) fn reset(&mut self) {
        self.tick = 0;
        self.real_tick = 0;
        for runner in &mut self.runners {
            runner.cursor = None;
            runner.finished = false;
        }
    }

    pub(super) fn hash(&self, writer: &mut impl std::io::Write) -> Result<(), serde_json::Error> {
        if !self.runners.is_empty() {
            serde_json::to_writer(&mut *writer, &self.tick)?;
            for runner in &self.runners {
                serde_json::to_writer(&mut *writer, &(runner.cursor, runner.finished))?;
            }
        }
        Ok(())
    }
}

fn trigger_target(
    trigger: &Trigger,
    input: &InputFrame,
    events: &TickEvents,
    animations: &[Uuid],
    tick: u64,
) -> Option<Option<Uuid>> {
    let plain = |matched: bool| matched.then_some(None);
    match trigger {
        Trigger::SceneStarted => plain(tick == 0),
        Trigger::ButtonPressed { entity } => plain(input.clicked_button == Some(*entity)),
        Trigger::AnimationFinished { entity } => plain(animations.contains(entity)),
        Trigger::Signal { channel } => plain(
            events
                .dispatch
                .contains(&Event::Signal { channel: *channel }),
        ),
        Trigger::UserEvent { event, entity } => {
            let index = events.user_schema.names.get(event.as_str()).copied();
            plain(events.dispatch.iter().any(|delivered| {
                matches!(delivered, Event::User { event, .. } if Some(*event) == index)
                    && super::events::delivers_to(delivered, *entity)
            }))
        }
        _ => events
            .current()
            .iter()
            .find_map(|event| match (trigger, *event) {
                (
                    Trigger::ActionPressed { action },
                    Event::ActionChanged {
                        action: input,
                        pressed: true,
                    },
                ) => plain(input.name(&events.names) == action),
                (Trigger::PlateEntered { entity }, Event::PressurePlateEntered { plate, .. }) => {
                    plain(*entity == plate)
                }
                (Trigger::DoorOpened { entity }, Event::DoorOpened { door }) => {
                    plain(*entity == door)
                }
                (Trigger::GoalReached { entity }, Event::GoalReached { goal, .. }) => {
                    plain(*entity == goal)
                }
                (
                    Trigger::Sensor { entity, entered },
                    Event::Sensor {
                        sensor,
                        entity: target,
                        entered: actual,
                    },
                ) if *entity == sensor && *entered == actual => Some(Some(target)),
                (
                    Trigger::Collision { entity, entered },
                    Event::Collision {
                        entities,
                        entered: actual,
                        ..
                    },
                ) => plain(*entered == actual && entities.contains(entity)),
                _ => None,
            }),
    }
}

impl Runtime {
    fn graph_value(&self, operand: Operand, locals: &[Value; LOCALS]) -> Option<Value> {
        match operand {
            Operand::Constant { value } => Some(value),
            Operand::Local { slot } => locals.get(usize::from(slot)).copied(),
            Operand::Variable { id } => self.game_variable(id).map(Value::Number),
            Operand::State { address } => self.game_state(address),
        }
    }

    /// Runs the logic graphs for one tick. Waits on the game clock count `game_ticks` (0
    /// while paused); graphs on the real clock count every tick.
    pub(super) fn step_logic_graphs(&mut self, input: &InputFrame, game_ticks: u32) {
        if self.logic.runners.is_empty() {
            return;
        }
        let game_tick = self.logic.tick;
        let real_tick = self.logic.real_tick;
        for index in 0..self.logic.runners.len() {
            let graph = &self.authored.logic_graphs[index];
            let tick = match graph.clock {
                crate::time::Clock::Game => game_tick,
                crate::time::Clock::Real => real_tick,
            };
            let runner = &self.logic.runners[index];
            if runner.finished {
                continue;
            }
            let mut cursor = if let Some(cursor) = runner.cursor {
                if tick < cursor.ready_at {
                    continue;
                }
                cursor
            } else {
                let Some(target) = trigger_target(
                    &graph.trigger,
                    input,
                    &self.events,
                    self.direction.finished_animations(),
                    real_tick,
                ) else {
                    continue;
                };
                Cursor {
                    next: Some(runner.program.entry),
                    ready_at: tick,
                    target,
                    locals: graph.locals,
                }
            };

            // Waits this tick resumed past; game ticks advance up to MAX_CROSSINGS at a time.
            let mut caught_up = 0;
            while let Some(next) = cursor.next {
                let instruction = &self.logic.runners[index].program.instructions[next];
                cursor.next = instruction.next;
                let value = |operand| self.graph_value(operand, &cursor.locals);
                match self.authored.logic_graphs[index].nodes[next].operation {
                    Operation::Command { command } => self.apply_gameplay_command(command),
                    Operation::EmitUserEvent(_) => {
                        self.events.emit_authored(instruction.emission.as_ref().expect("compiled event node"));
                    }
                    Operation::StoreLocal {
                        slot,
                        value: operand,
                    } => {
                        if let Some(value) = value(operand) {
                            cursor.locals[usize::from(slot)] = value;
                        }
                    }
                    Operation::Calculate {
                        slot,
                        math,
                        left,
                        right,
                    } => {
                        if let Some((left, right)) = value(left)
                            .and_then(Value::number)
                            .zip(value(right).and_then(Value::number))
                        {
                            let result = match math {
                                Math::Add => left + right,
                                Math::Subtract => left - right,
                                Math::Multiply => left * right,
                                Math::Divide => left / right,
                            };
                            if crate::gameplay::valid_value(result) {
                                cursor.locals[usize::from(slot)] = Value::Number(result);
                            }
                        }
                    }
                    Operation::Branch {
                        compare,
                        left,
                        right,
                    } => {
                        if !value(left)
                            .zip(value(right))
                            .is_some_and(|(a, b)| compare.test(a, b))
                        {
                            cursor.next = instruction.otherwise;
                        }
                    }
                    Operation::WriteVariable { id, value: operand } => {
                        if let Some(value) = value(operand).and_then(Value::number) {
                            self.apply_gameplay_command(Command::SetVariable {
                                variable: id,
                                value,
                            });
                        }
                    }
                    Operation::WriteState {
                        address,
                        value: operand,
                    } => {
                        if let Some(value) = value(operand) {
                            self.apply_gameplay_command(Command::WriteState { address, value });
                        }
                    }
                    Operation::DespawnEventTarget => {
                        if let Some(entity) = cursor.target {
                            self.apply_gameplay_command(Command::Despawn { entity });
                        }
                    }
                    Operation::Wait { ticks } => {
                        // Count from the scheduled resume time, not the current tick, so a
                        // faster game clock that stepped past it doesn't drop the overshoot.
                        // At scale 1 the two are the same tick.
                        cursor.ready_at = cursor.ready_at.saturating_add(u64::from(ticks));
                        caught_up += 1;
                        if cursor.ready_at > tick || caught_up > super::time::MAX_CROSSINGS {
                            break;
                        }
                    }
                    Operation::Return => break,
                    Operation::Tween { tween } => {
                        self.start_tween(tween);
                    }
                }
            }
            let repeats = self.authored.logic_graphs[index].repeat;
            let runner = &mut self.logic.runners[index];
            runner.cursor = (cursor.next.is_some() || cursor.ready_at > tick).then_some(cursor);
            runner.finished = !repeats && runner.cursor.is_none();
        }
        self.logic.tick = game_tick.saturating_add(u64::from(game_ticks));
        self.logic.real_tick = real_tick.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::Input;
    use crate::{
        ComponentDefinition, Entity,
        game_state::{Address, Field, Table},
        logic_graph::{Compare, Graph, Node},
        package::GamePackage,
        runtime::checkpoint,
    };
    use std::collections::{BTreeMap, BTreeSet};

    fn fixture() -> (Project, Address, Uuid, Uuid) {
        let mut project = Project::new("Logic fixture".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        project.settings.save_game_progress = true;
        let mut group = Entity::empty("Squad", [3., 2., 0.]);
        group.group = true;
        group.transform.rotation =
            glam::Quat::from_rotation_z(std::f32::consts::FRAC_PI_2).to_array();
        group.gameplay.spawn_capacity = 1;
        let mut child = Entity::sprite("Badge", [2., 0., 0.], [0.5, 0.5, 1.], [1.; 4]);
        child.parent = Some(group.id);
        child.gameplay.layer = 3;
        project.components.insert(
            "Badge".into(),
            ComponentDefinition {
                fields: BTreeMap::new(),
            },
        );
        child.components.insert("Badge".into(), BTreeMap::new());
        let mut leaf = Entity::sprite("Light", [1., 0., 0.], [0.25, 0.25, 1.], [1.; 4]);
        leaf.parent = Some(child.id);
        let prototype = group.id;
        project.scene.entities.extend([leaf, child, group]);
        let address = Address {
            table: Uuid::new_v4(),
            row: Uuid::new_v4(),
            field: Uuid::new_v4(),
        };
        project.settings.state_tables.insert(
            address.table,
            Table {
                name: "Inventory".into(),
                capacity: 1,
                fields: vec![Field {
                    id: address.field,
                    name: "Quantity".into(),
                    default: Value::Number(0.),
                }],
                initial_rows: BTreeSet::new(),
            },
        );
        let mut next = Project::new("Destination".into(), "empty").unwrap().scene;
        next.name = "Destination".into();
        let destination = next.id;
        project.flow.start = Some(project.scene.id);
        project.flow.scenes.push(next);
        let command = |command| Operation::Command { command };
        let value = |number| Operand::Constant {
            value: Value::Number(number),
        };
        let operations = [
            command(Command::InsertStateRow {
                table: address.table,
                row: address.row,
            }),
            Operation::Calculate {
                slot: 0,
                math: Math::Add,
                left: value(4.),
                right: value(5.),
            },
            Operation::WriteState {
                address,
                value: Operand::Local { slot: 0 },
            },
            Operation::Branch {
                compare: Compare::Greater,
                left: Operand::State { address },
                right: value(8.),
            },
            command(Command::Spawn {
                prototype,
                offset: [6., -1.],
                velocity: [0.; 2],
            }),
            Operation::Wait { ticks: 2 },
            command(Command::EnterScene {
                scene: destination,
                mode: Default::default(),
            }),
            Operation::Return,
        ];
        let ids = operations.each_ref().map(|_| Uuid::new_v4());
        project.scene.logic_graphs.push(Graph {
            id: Uuid::new_v4(),
            name: "Squad on start".into(),
            trigger: Trigger::SceneStarted,
            repeat: false,
            entry: ids[0],
            locals: [Value::Number(0.); LOCALS],
            nodes: operations
                .into_iter()
                .enumerate()
                .map(|(i, operation)| Node {
                    id: ids[i],
                    position: [i as i16 * 150, 0],
                    operation,
                    next: ids.get(i + 1).copied(),
                    otherwise: (i == 3).then_some(ids[7]),
                })
                .collect(),
            clock: Default::default(),
        });
        (project, address, prototype, destination)
    }

    #[test]
    fn packaged_graph_spawns_and_recycles_composition_and_saves_typed_progress() {
        let (project, address, prototype, destination) = fixture();
        let package = GamePackage::new(project);
        let project = GamePackage::from_json(&package.to_json().unwrap())
            .unwrap()
            .project;
        let mut runtime = Runtime::new(&project).unwrap();
        runtime.prepare_deployment().unwrap();
        assert_eq!(runtime.game_state(address), None);
        let step = |runtime: &mut Runtime| runtime.step(1. / 60., Input::default());
        step(&mut runtime);
        let root = runtime
            .events
            .current()
            .iter()
            .find_map(|event| match *event {
                Event::Spawned {
                    prototype: id,
                    entity,
                } if id == prototype => Some(entity),
                _ => None,
            })
            .unwrap();
        assert_eq!(runtime.game_state(address), Some(Value::Number(9.)));
        let child = Uuid::from_u128(root.as_u128() + 1);
        let leaf = Uuid::from_u128(root.as_u128() + 2);
        assert_eq!(runtime.entity_position_2d(root), Some([9., 1.]));
        let [x, y] = runtime.entity_position_2d(leaf).unwrap();
        assert!(
            (x - 9.).abs() < 0.001 && (y - 4.).abs() < 0.001,
            "leaf at {x}, {y}"
        );
        let scene = runtime.snapshot();
        assert_eq!(
            scene
                .entities
                .iter()
                .find(|e| e.id == child)
                .unwrap()
                .parent,
            Some(root)
        );
        assert_eq!(
            scene.entities.iter().find(|e| e.id == leaf).unwrap().parent,
            Some(child)
        );
        runtime.refresh_gameplay_view();
        assert_eq!(
            runtime
                .gameplay
                .read
                .find([9., 3.], 1., 1 << 3, Some("Badge")),
            Some(child)
        );

        let spawn = Command::Spawn {
            prototype,
            offset: [6., -1.],
            velocity: [0.; 2],
        };
        runtime.apply_gameplay_command(spawn);
        assert_eq!(runtime.snapshot().entities.len(), 6);
        runtime.apply_gameplay_command(Command::Despawn { entity: child });
        assert_eq!(runtime.entity_position_2d(root), None);
        assert_eq!(runtime.entity_position_2d(leaf), None);
        runtime.apply_gameplay_command(spawn);
        runtime.apply_gameplay_command(Command::Despawn { entity: child });
        assert_eq!(runtime.snapshot().entities.len(), 6);
        assert!(runtime.entity_position_2d(child).is_none());

        step(&mut runtime);
        assert_eq!(runtime.active_scene().id, project.scene.id);
        step(&mut runtime);
        step(&mut runtime);
        assert_eq!(runtime.active_scene().id, destination);
        assert_eq!(runtime.game_state(address), Some(Value::Number(9.)));
        let game_id = checkpoint::game_id(&project).unwrap();
        let mut encoder = checkpoint::Encoder::new(&project);
        let bytes = encoder
            .encode(&game_id, 7, &checkpoint::Trace::default(), &runtime)
            .unwrap();
        let (generation, _, mut restored) = checkpoint::restore(&project, &game_id, bytes).unwrap();
        assert_eq!(generation, 7);
        assert_eq!(restored.active_scene().id, destination);
        assert_eq!(restored.game_state(address), Some(Value::Number(9.)));
        restored.apply_gameplay_command(Command::WriteState {
            address,
            value: Value::Boolean(true),
        });
        assert_eq!(restored.game_state(address), Some(Value::Number(9.)));
        restored.apply_gameplay_command(Command::RemoveStateRow {
            table: address.table,
            row: address.row,
        });
        assert_eq!(restored.game_state(address), None);
        restored.apply_gameplay_command(Command::InsertStateRow {
            table: address.table,
            row: address.row,
        });
        assert_eq!(restored.game_state(address), Some(Value::Number(0.)));
        assert_eq!(project.scene.entities.len(), 3);
    }

    #[test]
    fn graph_rejects_untyped_writes_missing_targets_and_cycles_without_waits() {
        let (project, address, _, _) = fixture();
        for (fault, message) in [
            (0, "invalid operand"),
            (1, "missing node"),
            (2, "Every cycle"),
        ] {
            let mut invalid = project.clone();
            let graph = &mut invalid.scene.logic_graphs[0];
            match fault {
                0 => {
                    graph.nodes[2].operation = Operation::WriteState {
                        address,
                        value: Operand::Constant {
                            value: Value::Boolean(true),
                        },
                    }
                }
                1 => graph.nodes[0].next = Some(Uuid::new_v4()),
                _ => graph.nodes[4].next = Some(graph.entry),
            }
            let error = invalid.validate().unwrap_err();
            assert!(
                error.to_lowercase().contains(&message.to_lowercase()),
                "{error}"
            );
        }
        let mut looping = project;
        let graph = &mut looping.scene.logic_graphs[0];
        graph.nodes[5].next = Some(graph.entry);
        assert!(looping.validate().is_ok());
    }

    #[test]
    fn graph_emits_typed_user_events_on_the_next_tick() {
        use serde_json::json;

        let mut project = Project::new("Event graph".into(), "empty").unwrap();
        project.events.insert("alarm".into(), serde_json::from_value(json!({ "fields": {
            "text": { "type": "string", "default": "default" },
            "count": { "type": "number", "default": 7 },
        }})).unwrap());
        let id = Uuid::new_v4();
        project.scene.logic_graphs.push(Graph {
            id: Uuid::new_v4(),
            name: "Emit alarm".into(),
            trigger: Trigger::SceneStarted,
            repeat: false,
            entry: id,
            locals: [Value::Number(0.); LOCALS],
            nodes: vec![Node {
                id,
                position: [0; 2],
                operation: Operation::EmitUserEvent(crate::EventEmission {
                    event: "alarm".into(),
                    target: None,
                    payload: [("text".into(), json!("안녕"))].into(),
                }),
                next: None,
                otherwise: None,
            }],
            clock: Default::default(),
        });
        project.validate().unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        runtime.step(1. / 60., Input::default());
        assert!(!runtime.events.dispatch.iter().any(|event| matches!(event, Event::User { .. })));
        let (name, payload) = runtime.events.current().iter()
            .find_map(|event| runtime.events.user_event_json(event)).unwrap();
        assert_eq!(name, "alarm");
        assert_eq!(payload, json!({"count": 7.0, "text": "안녕"}));
        runtime.step(1. / 60., Input::default());
        assert_eq!(runtime.events.dispatch.iter().filter(|event| matches!(event, Event::User { .. })).count(), 1);

        let Operation::EmitUserEvent(emission) = &mut project.scene.logic_graphs[0].nodes[0].operation else { unreachable!() };
        emission.payload.insert("count".into(), json!("wrong type"));
        assert!(project.validate().is_err());
    }

    #[test]
    fn graph_triggers_on_user_event() {
        use crate::{
            direction::Trigger,
            logic_graph::{Graph, Node, Operation},
            runtime::tests::{USER_RECEIVER, USER_SENDER},
        };
        let (mut project, counter) = crate::runtime::direction::tests::user_event_rules(&[]);
        for (target, delta) in [(Some(USER_RECEIVER), 1.), (Some(USER_SENDER), 10.)] {
            let node = Uuid::new_v4();
            project.scene.logic_graphs.push(Graph {
                id: Uuid::new_v4(),
                name: "On ping".into(),
                trigger: Trigger::UserEvent {
                    event: "ping".into(),
                    entity: target.map(Uuid::from_u128),
                },
                repeat: true,
                entry: node,
                locals: [Value::Number(0.); LOCALS],
                nodes: vec![Node {
                    id: node,
                    position: [0, 0],
                    operation: Operation::Command {
                        command: Command::AddVariable {
                            variable: counter,
                            delta,
                        },
                    },
                    next: None,
                    otherwise: None,
                }],
                clock: Default::default(),
            });
        }
        project.validate().unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        runtime.step(
            1. / 60.,
            Input {
                jump: true,
                ..Default::default()
            },
        );
        assert_eq!(runtime.game_variable(counter), Some(0.));
        runtime.step(1. / 60., Input::default());
        // The receiver's graph sees its targeted event; both see the broadcast.
        assert_eq!(runtime.game_variable(counter), Some(11.));
        runtime.step(1. / 60., Input::default());
        assert_eq!(runtime.game_variable(counter), Some(11.));
        let mut undeclared = project.clone();
        undeclared.scene.logic_graphs[0].trigger = Trigger::UserEvent {
            event: "missing".into(),
            entity: None,
        };
        assert!(undeclared.validate().is_err());
    }
}
