//! Authored control-flow graphs and their indexed fixed-tick programs.

use crate::{
    Project, Scene,
    direction::Trigger,
    game_state::{Address, Value},
    gameplay::Command,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Number of local value slots each logic graph owns.
pub const LOCALS: usize = 8;
pub(crate) const MAX_GRAPHS: usize = 32;
pub(crate) const MAX_SCENE_NODES: usize = 1024;
const MAX_NODES: usize = 256;

/// A scene's authored control-flow graph, started by a trigger and run on fixed ticks.
///
/// Validation rejects a nil ID, a name that is blank, longer than 128 bytes or contains
/// control characters, no nodes or more than 256, a repeating `SceneStarted` trigger, an invalid
/// trigger, links to missing nodes, and any cycle without a [`Operation::Wait`] node.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Graph {
    /// Stable non-nil identifier, unique among the scene's graphs.
    pub id: Uuid,
    /// Display name used in validation messages.
    pub name: String,
    /// Event that starts a run of the graph.
    pub trigger: Trigger,
    /// Whether the graph can run again after a run ends; otherwise it runs at most once per play.
    pub repeat: bool,
    /// ID of the node a run starts at.
    pub entry: Uuid,
    /// Initial values of the local slots, copied into each new run.
    pub locals: [Value; LOCALS],
    /// The graph's nodes, each referenced by its ID.
    pub nodes: Vec<Node>,
    /// Clock [`Operation::Wait`] counts on; defaults to [`crate::time::Clock::Game`].
    #[serde(default, skip_serializing_if = "crate::time::Clock::is_game")]
    pub clock: crate::time::Clock,
}

impl Graph {
    /// The gameplay commands the graph's nodes issue, in node order.
    pub fn commands(&self) -> impl Iterator<Item = Command> + '_ {
        self.nodes.iter().filter_map(|node| match node.operation {
            Operation::Command { command } => Some(command),
            _ => None,
        })
    }
}

/// One step of a [`Graph`] and its outgoing links.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Node {
    /// Non-nil identifier, unique within the graph.
    pub id: Uuid,
    /// Position of the node on the editor's graph canvas; the runtime ignores it.
    pub position: [i16; 2],
    /// What the node does when reached.
    pub operation: Operation,
    /// Node run after this one, or `None` to end the run.
    pub next: Option<Uuid>,
    /// Node run when a [`Operation::Branch`] comparison fails; only branch nodes may set it.
    pub otherwise: Option<Uuid>,
}

/// A value read by a node: a constant, a local slot, a game variable or a state table field.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operand {
    /// A fixed value.
    Constant {
        /// The value returned.
        value: Value,
    },
    /// The current value of local slot `slot`, which must be below [`LOCALS`].
    Local {
        /// Index of the local slot to read, below [`LOCALS`].
        slot: u8,
    },
    /// The current number of the project game variable `id`.
    Variable {
        /// ID of the project game variable to read.
        id: Uuid,
    },
    /// The current value of a state table field.
    State {
        /// Table, row and field of the state table cell to read.
        address: Address,
    },
}

impl Default for Operand {
    fn default() -> Self {
        Self::Constant {
            value: Value::Number(0.),
        }
    }
}

/// Comparison used by [`Operation::Branch`].
///
/// Numbers compare numerically; other values support only `Equal` and `NotEqual`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Compare {
    /// Left equals right.
    Equal,
    /// Left differs from right.
    NotEqual,
    /// Left is less than right.
    Less,
    /// Left is less than or equal to right.
    LessEqual,
    /// Left is greater than right.
    Greater,
    /// Left is greater than or equal to right.
    GreaterEqual,
}

impl Compare {
    pub(crate) fn test(self, left: Value, right: Value) -> bool {
        if let (Some(left), Some(right)) = (left.number(), right.number()) {
            return match self {
                Self::Equal => left == right,
                Self::NotEqual => left != right,
                Self::Less => left < right,
                Self::LessEqual => left <= right,
                Self::Greater => left > right,
                Self::GreaterEqual => left >= right,
            };
        }
        match self {
            Self::Equal => left == right,
            Self::NotEqual => left != right,
            _ => false,
        }
    }
}

/// Arithmetic used by [`Operation::Calculate`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Math {
    /// Left plus right.
    Add,
    /// Left minus right.
    Subtract,
    /// Left times right.
    Multiply,
    /// Left divided by right.
    Divide,
}

/// The action a [`Node`] performs when a run reaches it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    /// Applies a gameplay command.
    Command {
        /// Command to apply; validated against the scene and project.
        command: Command,
    },
    /// Queues a declared user event for dispatch on the next simulation tick.
    EmitUserEvent {
        /// Name of the declared event.
        event: String,
        /// Recipient in this scene. With no recipient, the event is broadcast.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<Uuid>,
        /// Payload overrides keyed by field name. Omitted fields take their declared defaults.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        fields: BTreeMap<String, serde_json::Value>,
    },
    /// Copies a value into a local slot.
    StoreLocal {
        /// Destination local slot; its default must accept the value's type.
        slot: u8,
        /// Value to copy.
        value: Operand,
    },
    /// Computes `left math right` into a numeric local slot.
    ///
    /// A result that is not a valid gameplay number leaves the slot unchanged.
    Calculate {
        /// Destination local slot, which must hold a number.
        slot: u8,
        /// Arithmetic to apply.
        math: Math,
        /// Left numeric operand.
        left: Operand,
        /// Right numeric operand.
        right: Operand,
    },
    /// Continues to `next` when the comparison holds, otherwise to `otherwise` (ending the run if it is `None`).
    Branch {
        /// Comparison to test.
        compare: Compare,
        /// Left operand.
        left: Operand,
        /// Right operand.
        right: Operand,
    },
    /// Sets a project game variable to a number.
    WriteVariable {
        /// Game variable to write; must exist in the project.
        id: Uuid,
        /// Numeric value to write.
        value: Operand,
    },
    /// Writes a state table field.
    WriteState {
        /// Field to write; its default must accept the value's type.
        address: Address,
        /// Value to write.
        value: Operand,
    },
    /// Despawns the entity that set off the graph's sensor trigger; valid only for `Sensor` triggers.
    DespawnEventTarget,
    /// Pauses the run, then continues at `next` after the given number of ticks.
    Wait {
        /// Ticks to wait, from 1 to 216,000.
        ticks: u32,
    },
    /// Ends the run; the node must have no `next` link.
    Return,
    /// Starts a property tween (see [`crate::time::TweenSpec`]) and continues at once.
    Tween {
        /// Target, values, length, easing and clock of the tween.
        tween: crate::time::TweenSpec,
    },
}

pub(crate) struct Instruction {
    pub operation: Operation,
    pub next: Option<usize>,
    pub otherwise: Option<usize>,
}

pub(crate) struct Program {
    pub entry: usize,
    pub instructions: Vec<Instruction>,
}

impl Graph {
    pub(crate) fn compile(&self, scene: &Scene, project: &Project) -> Result<Program, String> {
        let error = |detail: &str| format!("{} / {}: {detail}", scene.name, self.name);
        if self.id.is_nil()
            || self.name.trim().is_empty()
            || self.name.len() > 128
            || self.name.chars().any(char::is_control)
            || self.nodes.is_empty()
            || self.nodes.len() > MAX_NODES
            || (self.repeat && matches!(self.trigger, Trigger::SceneStarted))
            || !crate::direction::validate_trigger(&self.trigger, scene, project)
            || self.locals.iter().any(|&value| !value.accepts(value))
        {
            return Err(error("Invalid graph, trigger, or local defaults"));
        }
        let mut indices = BTreeMap::new();
        for (index, node) in self.nodes.iter().enumerate() {
            if node.id.is_nil() || indices.insert(node.id, index).is_some() {
                return Err(error("Duplicate or empty node ID"));
            }
        }
        let resolve = |id| {
            indices
                .get(&id)
                .copied()
                .ok_or_else(|| error("A graph link points to a missing node"))
        };
        let entry = resolve(self.entry)?;
        let field = |address: Address| {
            if address.row.is_nil() {
                return None;
            }
            project
                .settings
                .state_tables
                .get(&address.table)?
                .fields
                .iter()
                .find(|value| value.id == address.field)
                .map(|value| value.default)
        };
        let operand = |operand| match operand {
            Operand::Constant { value } => value.accepts(value).then_some(value),
            Operand::Local { slot } => self.locals.get(usize::from(slot)).copied(),
            Operand::Variable { id } => project
                .settings
                .game_variables
                .get(&id)
                .map(|v| Value::Number(v.initial)),
            Operand::State { address } => field(address),
        };
        let copy = |destination: Option<Value>, initial: Operand| {
            destination
                .zip(operand(initial))
                .is_some_and(|(destination, value)| destination.accepts(value))
        };
        let number = |initial: Operand| operand(initial).and_then(Value::number).is_some();
        let mut instructions = Vec::with_capacity(self.nodes.len());
        for node in &self.nodes {
            let valid = match node.operation {
                Operation::Command { command } => {
                    crate::gameplay::validate_command(command, scene, project)
                }
                Operation::EmitUserEvent { ref event, target, ref fields } => {
                    target.is_none_or(|id| scene.entities.iter().any(|entity| entity.id == id))
                        && project.events.get(event).is_some_and(|definition| {
                            fields.iter().all(|(key, value)| {
                                definition.fields.get(key).is_some_and(|field| {
                                    field.kind.accepts(value)
                                        && value.as_str().is_none_or(|text| text.len() <= crate::MAX_EVENT_TEXT_BYTES)
                                })
                            })
                        })
                }
                Operation::StoreLocal { slot, value } => {
                    copy(self.locals.get(usize::from(slot)).copied(), value)
                }
                Operation::Calculate {
                    slot, left, right, ..
                } => {
                    matches!(self.locals.get(usize::from(slot)), Some(Value::Number(_)))
                        && number(left)
                        && number(right)
                }
                Operation::Branch {
                    compare,
                    left,
                    right,
                } => {
                    (number(left) && number(right))
                        || matches!(compare, Compare::Equal | Compare::NotEqual)
                            && operand(left)
                                .zip(operand(right))
                                .is_some_and(|(a, b)| a.accepts(b))
                }
                Operation::WriteVariable { id, value } => {
                    project.settings.game_variables.contains_key(&id) && number(value)
                }
                Operation::WriteState { address, value } => copy(field(address), value),
                Operation::DespawnEventTarget => matches!(self.trigger, Trigger::Sensor { .. }),
                Operation::Wait { ticks } => {
                    (1..=crate::direction::MAX_SEQUENCE_TICKS).contains(&ticks)
                }
                Operation::Return => node.next.is_none(),
                Operation::Tween { tween } => {
                    crate::time::validate_tween(project, scene, &tween).map_err(|detail| {
                        error(&format!("Node {} has an invalid tween: {detail}", node.id))
                    })?;
                    true
                }
            };
            if !valid
                || (node.otherwise.is_some() && !matches!(node.operation, Operation::Branch { .. }))
            {
                return Err(error(&format!(
                    "Node {} has an invalid operand, target or output",
                    node.id
                )));
            }
            instructions.push(Instruction {
                operation: node.operation.clone(),
                next: node.next.map(resolve).transpose()?,
                otherwise: node.otherwise.map(resolve).transpose()?,
            });
        }
        // Strip the outgoing edges of wait nodes. Any cycle remaining can
        // consume an unbounded amount of work before the next simulation tick.
        fn visit(index: usize, instructions: &[Instruction], marks: &mut [u8]) -> bool {
            match marks[index] {
                1 => return false,
                2 => return true,
                _ => {}
            }
            marks[index] = 1;
            let node = &instructions[index];
            let valid = matches!(node.operation, Operation::Wait { .. })
                || [node.next, node.otherwise]
                    .into_iter()
                    .flatten()
                    .all(|i| visit(i, instructions, marks));
            marks[index] = 2;
            valid
        }
        let mut marks = vec![0; instructions.len()];
        if !(0..instructions.len()).all(|index| visit(index, &instructions, &mut marks)) {
            return Err(error("Every cycle needs a Wait node"));
        }
        Ok(Program {
            entry,
            instructions,
        })
    }
}

pub(crate) fn validate(scene: &Scene, project: &Project) -> Result<(), String> {
    let mut ids = BTreeSet::new();
    if scene.logic_graphs.len() > MAX_GRAPHS
        || scene
            .logic_graphs
            .iter()
            .map(|graph| graph.nodes.len())
            .sum::<usize>()
            > MAX_SCENE_NODES
    {
        return Err(format!("{}: at most {MAX_GRAPHS} logic graphs", scene.name));
    }
    for graph in &scene.logic_graphs {
        if !ids.insert(graph.id) {
            return Err("Duplicate logic graph ID".into());
        }
        graph.compile(scene, project)?;
    }
    Ok(())
}
