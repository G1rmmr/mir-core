//! Shared authoring and runtime commands for gameplay rules.

use crate::{Project, Scene, Shape, validate_identifier};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

pub(crate) const MAX_VARIABLES: usize = 256;
pub(crate) const MAX_POOLED_SPRITES: usize = 4096;
pub(crate) const MAX_OVERLAPS: usize = 4096;

/// Per-entity gameplay rules: collision layer and mask, an optional sensor, a spawn pool and
/// contact reporting. Every field is optional in scene files.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EntitySettings {
    /// Gameplay layer, 0 to 31; the entity occupies bit `1 << layer`. Defaults to 0.
    pub layer: u8,
    /// Bit set of layers the entity collides with; two entities collide only when each mask
    /// includes the other's layer. Defaults to all layers.
    pub collision_mask: u32,
    /// Overlap sensor centered on the entity; `None` (the default) for no sensor.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sensor: Option<Sensor>,
    /// Instances reserved for spawning copies of this entity (or of its group subtree) at
    /// runtime; 0 (the default) makes it not spawnable. Only static sprites qualify.
    #[serde(skip_serializing_if = "is_zero")]
    pub spawn_capacity: u16,
    /// Host ticks before release at the next input boundary, including paused ticks.
    /// Zero preserves explicit despawn only.
    #[serde(skip_serializing_if = "is_zero")]
    pub spawn_lifetime_ticks: u16,
    /// Allow a full, visual-only sprite pool to recycle its oldest effect.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub replace_oldest_effect: bool,
    /// Whether physical contacts involving this entity are reported to gameplay rules.
    /// Defaults to false.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub report_contacts: bool,
    /// Whether the entity, with its whole subtree, survives a scene change: it leaves with
    /// its values and enters the next scene's world. Only scene roots may set it; it
    /// defaults to false. See [`crate::scene_graph`].
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub persist: bool,
    /// Whether the entity's script keeps running, with the real tick interval, while the
    /// game is paused by a `set_paused` command. Defaults to false.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub while_paused: bool,
}

impl Default for EntitySettings {
    fn default() -> Self {
        Self {
            layer: 0,
            sensor: None,
            spawn_capacity: 0,
            spawn_lifetime_ticks: 0,
            replace_oldest_effect: false,
            collision_mask: u32::MAX,
            report_contacts: false,
            persist: false,
            while_paused: false,
        }
    }
}

fn is_zero(value: &u16) -> bool {
    *value == 0
}

impl EntitySettings {
    /// Whether every setting has its default value.
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub(crate) fn layer_bit(&self) -> u32 {
        1_u32 << self.layer
    }

    pub(crate) fn collides_with(self, other: Self) -> bool {
        self.collision_mask & other.layer_bit() != 0 && other.collision_mask & self.layer_bit() != 0
    }

    pub(crate) fn collision_groups(self) -> rapier2d::prelude::InteractionGroups {
        use rapier2d::prelude::{Group, InteractionGroups, InteractionTestMode};
        InteractionGroups::new(
            Group::from_bits_truncate(self.layer_bit()),
            Group::from_bits_truncate(self.collision_mask),
            InteractionTestMode::And,
        )
    }
}

/// Overlap sensor reporting entries and exits on the selected layers.
/// Physics v2 uses an explicit collider's shapes when available and otherwise
/// uses a separate, non-solid box with the full size specified here.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sensor {
    /// Full width and height in world units, each 0.001 to 10000.
    pub size: [f32; 2],
    /// Bit set of gameplay layers the sensor detects; must be nonzero.
    pub mask: u32,
}

/// Project-wide numeric game variable.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Variable {
    /// Identifier unique among the project's variables.
    pub name: String,
    /// Value at the start of play, within plus or minus one billion.
    pub initial: f64,
}

/// Gameplay action issued by sequences, logic graphs and scripts, serialized with a `kind` tag.
/// Commands that fail their limits or name missing targets are ignored at runtime.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    /// Apply a force at a dynamic body's centre for the next physics v2 step.
    ApplyForce {
        /// UUID of a dynamic non-player body in this scene.
        entity: Uuid,
        /// World-space force, within ±1,000,000 per component.
        force: [f32; 2],
    },
    /// Change a dynamic body's momentum once at the next physics v2 step.
    ApplyImpulse {
        /// UUID of a dynamic non-player body in this scene.
        entity: Uuid,
        /// World-space impulse, within ±1,000,000 per component.
        impulse: [f32; 2],
    },
    /// Spawns a pooled instance of a prototype entity, if its pool has a free slot.
    Spawn {
        /// Entity with a nonzero spawn capacity in the current scene.
        prototype: Uuid,
        /// Spawn position relative to the prototype, in world units, each axis within 100000.
        offset: [f32; 2],
        /// Constant velocity in world units per second, each axis within 1000.
        velocity: [f32; 2],
    },
    /// Removes a spawned instance.
    Despawn {
        /// Spawned instance, or any part of a spawned composition.
        entity: Uuid,
    },
    /// Sets a game variable.
    SetVariable {
        /// Variable to set.
        variable: Uuid,
        /// New value, within plus or minus one billion.
        value: f64,
    },
    /// Adds to a game variable, clamping the result to plus or minus one billion.
    AddVariable {
        /// Variable to change.
        variable: Uuid,
        /// Amount to add, within plus or minus one billion.
        delta: f64,
    },
    /// Adds the row `row` to the state table `table`.
    InsertStateRow {
        /// State table in the project settings.
        table: Uuid,
        /// Non-nil identifier of the row to add.
        row: Uuid,
    },
    /// Removes the row `row` from the state table `table`.
    RemoveStateRow {
        /// State table in the project settings.
        table: Uuid,
        /// Non-nil identifier of the row to remove.
        row: Uuid,
    },
    /// Writes `value` to the state table field at `address`; the value must suit the field.
    WriteState {
        /// Table, non-nil row and field to write.
        address: crate::game_state::Address,
        /// New value; must have the same type as the field's default, and a number must be
        /// within plus or minus one billion.
        value: crate::game_state::Value,
    },
    /// Emits a gameplay signal event that signal-triggered sequences, logic graphs and scripts
    /// can react to.
    EmitSignal {
        /// Signal channel number.
        channel: u16,
    },
    /// Switches play to another scene of the project, or opens a scene additively in the
    /// running world.
    EnterScene {
        /// Target scene. A replacing change must name another scene than the current one;
        /// an additive one a scene declared additive for the current base scene.
        scene: Uuid,
        /// Whether the scene replaces the world (the default, not saved) or joins it.
        #[serde(default, skip_serializing_if = "SceneMode::is_replace")]
        mode: SceneMode,
    },
    /// Closes a scene opened additively. Its entities' `on_stop` callbacks run at the next
    /// tick boundary, then they leave the world. Nothing happens when it is not open.
    UnloadScene {
        /// Scene declared additive for the current base scene.
        scene: Uuid,
    },
    /// Pauses or resumes the game. While paused, game time stands still as at time scale
    /// 0, and only scripts and systems marked `while_paused` run, with the real tick
    /// interval. The time scale is kept and applies again on resume.
    SetPaused {
        /// Whether the game is paused.
        paused: bool,
    },
    /// Reserves an instance of a spawnable prefab. It enters the world at the start of the
    /// next tick; a full prefab emits `SpawnRejected` instead.
    SpawnPrefab {
        /// Prefab with `max_instances` above 0.
        prefab: Uuid,
        /// Entity whose world position `offset` is relative to; `None` makes `offset` an
        /// absolute world position. Scripts spawn without an anchor.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        anchor: Option<Uuid>,
        /// Position of the instance root, each axis within 100000.
        #[serde(default)]
        offset: [f32; 2],
        /// Rotation of the instance root about Z, in radians, within ±1000.
        #[serde(default)]
        rotation: f32,
        /// Starting velocity of the root's body, each axis within 1000.
        #[serde(default)]
        velocity: [f32; 2],
    },
    /// Reserve the entire batch at the same location, then deduct the total cost once.
    /// If funds or slots are insufficient, nothing is charged or spawned.
    SpawnPaidBatch {
        /// Prefab instantiated for every member of the batch.
        prefab: Uuid,
        /// Number of instances to reserve together.
        count: u16,
        /// Game variable holding the available balance.
        variable: Uuid,
        /// Total amount deducted once after all slots are secured.
        cost: f64,
        /// Optional entity used as the position reference.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        anchor: Option<Uuid>,
        /// Root position relative to the selected reference.
        #[serde(default)]
        offset: [f32; 2],
        /// Root rotation about Z in radians.
        #[serde(default)]
        rotation: f32,
        /// Initial velocity of each root body.
        #[serde(default)]
        velocity: [f32; 2],
    },
    /// Changes an entity's parent at the start of the next tick, keeping its local
    /// transform. Refused for entities with a body, cycles, unknown entities and non-root
    /// nodes of a spawned instance.
    SetParent {
        /// Entity to move.
        entity: Uuid,
        /// New parent, or `None` for the scene root.
        #[serde(default)]
        parent: Option<Uuid>,
    },
    /// Sets the time scale from the next tick: 0 pauses game time, 1 is normal speed, up to
    /// [`crate::time::MAX_TIME_SCALE`]. The value is kept in thousandths.
    SetTimeScale {
        /// New time scale, 0 to 4.
        scale: f32,
    },
    /// Starts (or restarts) a project timer. Each timer runs once per target.
    StartTimer {
        /// ID of a timer in the project's `timers`.
        timer: Uuid,
        /// Entity the expiry event is addressed to, or `None` to broadcast it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<Uuid>,
    },
    /// Cancels a running project timer; nothing happens when it is not running.
    CancelTimer {
        /// ID of a timer in the project's `timers`.
        timer: Uuid,
        /// Target the timer was started for, or `None`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<Uuid>,
    },
}

/// How [`Command::EnterScene`] opens its scene.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SceneMode {
    /// The scene's world replaces the running one; persistent entities move along.
    #[default]
    Replace,
    /// The scene's entities join the running world of the base scene.
    Additive,
}

impl SceneMode {
    /// Whether this is [`SceneMode::Replace`].
    pub fn is_replace(&self) -> bool {
        *self == Self::Replace
    }
}

impl crate::Entity {
    /// Whether gameplay can subscribe to sensor entries and exits on this entity.
    /// Explicit sensor colliders are valid only under physics v2.
    pub fn emits_sensor_events(&self) -> bool {
        self.gameplay.sensor.is_some() || self.collider.as_ref().is_some_and(|c| c.sensor)
    }

    /// Whether this authored body can take forces and impulses under physics v2.
    pub fn can_receive_force(&self) -> bool {
        self.player_controller.is_none()
            && self.body.as_ref().is_some_and(|body| body.kind == crate::BodyKind::Dynamic)
    }
}

impl Project {
    /// Whether a rule or logic graph in any scene needs the v2 dynamics commands.
    pub fn has_physics_commands(&self) -> bool {
        let needs_dynamics = |command: Command| {
            matches!(command, Command::ApplyForce { .. } | Command::ApplyImpulse { .. })
        };
        self.scenes().any(|scene| {
            scene.sequences.iter().flat_map(|s| &s.cues).any(|cue| {
                matches!(cue.action, crate::direction::Action::Gameplay { command } if needs_dynamics(command))
            }) || scene.logic_graphs.iter().flat_map(|graph| graph.commands()).any(needs_dynamics)
        })
    }
}

impl Command {
    /// The prefab this command spawns, if any.
    pub fn prefab(&self) -> Option<Uuid> {
        match self {
            Self::SpawnPrefab { prefab, .. } | Self::SpawnPaidBatch { prefab, .. } => Some(*prefab),
            _ => None,
        }
    }

    /// The timer this command starts or cancels, if any.
    pub fn timer(&self) -> Option<Uuid> {
        match self {
            Self::StartTimer { timer, .. } | Self::CancelTimer { timer, .. } => Some(*timer),
            _ => None,
        }
    }
}

pub(crate) fn valid_value(value: f64) -> bool {
    (-1_000_000_000. ..=1_000_000_000.).contains(&value)
}

pub(crate) fn valid_vector(value: [f32; 2], limit: f32) -> bool {
    value
        .into_iter()
        .all(|axis| (-limit..=limit).contains(&axis))
}

pub(crate) fn validate_variables(variables: &BTreeMap<Uuid, Variable>) -> Result<(), String> {
    let mut names = BTreeSet::new();
    if variables.len() > MAX_VARIABLES {
        return Err(format!(
            "Game variables exceed the limit of {MAX_VARIABLES}"
        ));
    }
    for (id, variable) in variables {
        validate_identifier(&variable.name)?;
        if id.is_nil() || !names.insert(&variable.name) || !valid_value(variable.initial) {
            return Err(format!(
                "Invalid or duplicate game variable {}",
                variable.name
            ));
        }
    }
    Ok(())
}

/// Validate gameplay settings and return the number of reserved entity slots.
pub(crate) fn validate_scene(scene: &Scene, max_entities: usize) -> Result<usize, String> {
    let mut capacity = 0;
    for entity in &scene.entities {
        let settings = entity.gameplay;
        if settings.layer >= 32 {
            return Err(format!(
                "{}: gameplay layer must be between 0 and 31",
                entity.name
            ));
        }
        if let Some(sensor) = settings.sensor
            && (sensor.mask == 0
                || sensor
                    .size
                    .into_iter()
                    .any(|n| !(0.001..=10_000.).contains(&n)))
        {
            return Err(format!(
                "{}: the sensor needs a size and at least one layer",
                entity.name
            ));
        }
        if settings.spawn_capacity == 0 && (settings.spawn_lifetime_ticks != 0 || settings.replace_oldest_effect) {
            return Err(format!("{}: a spawn lifetime or replacement policy requires a pool", entity.name));
        }
        if settings.replace_oldest_effect && (entity.group || entity.body.is_some()
            || entity.collider.is_some() || entity.script.is_some() || !entity.components.is_empty()
            || settings.persist || settings.report_contacts || settings.sensor.is_some()
            || scene.entities.iter().any(|other| other.gameplay.sensor
                .is_some_and(|sensor| sensor.mask & settings.layer_bit() != 0)))
        {
            return Err(format!("{}: only independent visual effects outside sensor masks may replace the oldest instance", entity.name));
        }
        if settings.spawn_capacity > 0 && entity.group {
            let parts = crate::composition::subtree(scene, entity.id)?;
            if entity.parent.is_some() || parts.len() < 2 || parts.iter().any(|part| {
                (part.id != entity.id && part.gameplay.spawn_capacity != 0)
                    || part.ui.is_some()
                    || part.sound.is_some() || part.audio_volume.is_some()
                    || part.body.is_some() || part.player_controller.is_some()
                    || part.script.is_some() || part.npc_follow.is_some() || part.npc_guard.is_some()
                    || part.goal_rule().is_some() || part.pressure_plate.is_some()
                    || part.door_sequence.is_some() || part.camera.is_some()
                    || part.physics_field.is_some() || part.emitter.is_some()
                    || part.dash.is_some() || part.light.is_some() || part.water.is_some()
                    || part.animation_set.is_some() || part.animation_asset.is_some()
                    || part.visual.as_ref().is_some_and(|visual| {
                        visual.shape != Shape::Sprite || visual.animation.is_some()
                            || visual.material_program.is_some() || visual.material_asset.is_some()
                    })
            }) {
                return Err(format!("{}: a spawnable composition needs a root group and only static sprites, transforms, tags and sensors", entity.name));
            }
            capacity += usize::from(settings.spawn_capacity) * parts.len();
        } else if settings.spawn_capacity > 0
            && (entity.parent.is_some()
                || entity.ui.is_some()
                || entity.visual.as_ref().is_none_or(|v| {
                    v.shape != Shape::Sprite
                        || v.animation.is_some()
                        || v.material_program.is_some()
                        || v.material_asset.is_some()
                }))
        {
            return Err(format!(
                "{}: use an independent world sprite with a static texture as the spawn prototype",
                entity.name
            ));
        } else {
            capacity += usize::from(settings.spawn_capacity);
        }
    }
    if capacity > MAX_POOLED_SPRITES
        || capacity > 0 && scene.entities.len().saturating_add(capacity) > max_entities
    {
        return Err(format!(
            "{}: spawn pools exceed the entity budget",
            scene.name
        ));
    }
    Ok(capacity)
}

pub(crate) fn validate_command(command: Command, scene: &Scene, project: &Project) -> bool {
    let target = |id| crate::scene_graph::authored_target(project, scene, id);
    match command {
        Command::ApplyForce { entity, force }
        | Command::ApplyImpulse { entity, impulse: force } => {
            project.settings.physics.version == crate::PhysicsVersion::V2
                && crate::runtime::valid_force(force)
                && target(entity).is_some_and(crate::Entity::can_receive_force)
        }
        Command::Spawn {
            prototype,
            offset,
            velocity,
        } => {
            valid_vector(offset, 100_000.)
                && valid_vector(velocity, 1000.)
                && scene
                    .entities
                    .iter()
                    .any(|e| e.id == prototype && e.gameplay.spawn_capacity > 0)
        }
        Command::Despawn { entity } => !entity.is_nil(),
        Command::SetVariable { variable, value } => {
            valid_value(value) && project.settings.game_variables.contains_key(&variable)
        }
        Command::AddVariable { variable, delta } => {
            valid_value(delta) && project.settings.game_variables.contains_key(&variable)
        }
        Command::InsertStateRow { table, row } | Command::RemoveStateRow { table, row } => {
            !row.is_nil() && project.settings.state_tables.contains_key(&table)
        }
        Command::WriteState { address, value } => {
            !address.row.is_nil() && project.settings.state_tables.get(&address.table)
                .and_then(|table| table.fields.iter().find(|field| field.id == address.field))
                .is_some_and(|field| field.default.accepts(value))
        }
        Command::EmitSignal { .. } => true,
        Command::EnterScene {
            scene: target,
            mode: SceneMode::Replace,
        } => target != scene.id && project.scenes().any(|candidate| candidate.id == target),
        Command::EnterScene {
            scene: target,
            mode: SceneMode::Additive,
        }
        | Command::UnloadScene { scene: target } => {
            crate::scene_graph::additive_scenes(project, scene.id).contains(&target)
        }
        Command::SetPaused { .. } => true,
        Command::SpawnPaidBatch { prefab, count, variable, cost, anchor, offset, rotation, velocity } => {
            count > 0 && project.prefabs.get(&prefab).is_some_and(|p| count <= p.max_instances)
                && valid_value(cost) && cost > 0. && project.settings.game_variables.contains_key(&variable)
                && validate_command(Command::SpawnPrefab { prefab, anchor, offset, rotation, velocity }, scene, project)
        }
        Command::SpawnPrefab {
            prefab,
            anchor,
            offset,
            rotation,
            velocity,
        } => {
            valid_vector(offset, 100_000.)
                && valid_vector(velocity, 1000.)
                && rotation.is_finite()
                && rotation.abs() <= 1000.
                && project.prefabs.get(&prefab).is_some_and(|p| p.spawnable())
                && anchor.is_none_or(|id| target(id).is_some())
        }
        Command::SetParent { entity, parent } => !entity.is_nil() && parent != Some(entity),
        Command::SetTimeScale { scale } => crate::time::quantize_time_scale(scale).is_some(),
        Command::StartTimer { timer, target: entity } | Command::CancelTimer { timer, target: entity } => {
            project
                .timers
                .iter()
                .any(|definition| definition.id == timer)
                && entity.is_none_or(|id| target(id).is_some())
        }
    }
}

pub(crate) fn authored_gameplay(project: &Project) -> bool {
    project.settings.save_game_progress
        || !project.settings.game_variables.is_empty()
        || !project.settings.state_tables.is_empty()
        || project.scenes().any(|scene| {
            scene.entities.iter().any(|e| !e.gameplay.is_default() || e.npc_guard.is_some())
                || !scene.logic_graphs.is_empty()
                || scene.sequences.iter().any(|sequence| {
                    sequence.repeat
                        || sequence.condition.is_some()
                        || matches!(
                            sequence.trigger,
                            crate::direction::Trigger::Sensor { .. }
                                | crate::direction::Trigger::Signal { .. }
                        )
                        || sequence.cues.iter().any(|cue| {
                            matches!(
                                cue.action,
                                crate::direction::Action::Gameplay { .. }
                                    | crate::direction::Action::DespawnSensorTarget
                            )
                        })
                })
        })
}
