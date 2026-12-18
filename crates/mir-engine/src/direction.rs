//! Scene-local cues authored as data and run by the fixed-tick simulation.
use crate::{Project, Scene, effects::GraphicsEffect, time::Clock};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

pub(crate) const MAX_SEQUENCE_TICKS: u32 = 216_000;
// The fixed-tick scheduler uses one bit per authored rule.
const MAX_SEQUENCES: usize = u64::BITS as usize;
const MAX_CUES: usize = 1024;

/// A scene rule that starts on a trigger and plays its cues at tick offsets from the start.
///
/// A scene holds at most 64 sequences and 1024 cues in total.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sequence {
    /// Stable identifier; must be non-nil and unique within the scene.
    pub id: Uuid,
    /// Display name; must be non-blank, at most 128 bytes, without control characters.
    pub name: String,
    /// Event that starts the sequence.
    pub trigger: Trigger,
    /// Whether the sequence can start again after its last cue; defaults to `false`.
    /// A `scene_started` trigger cannot repeat.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub repeat: bool,
    /// Game variable test checked when the trigger fires; the sequence starts only if it
    /// passes. Defaults to none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<VariableCondition>,
    /// Timed actions, ordered by non-decreasing tick; at least one is required.
    pub cues: Vec<Cue>,
    /// Timing checks that validation enforces on the cues; defaults to none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub timing_constraints: Vec<TimingConstraint>,
    /// Clock the cue ticks count on; defaults to [`Clock::Game`], so cues slow down and
    /// stop with the time scale. Cues at tick 0 still run while game time is paused.
    #[serde(default, skip_serializing_if = "Clock::is_game")]
    pub clock: Clock,
}

/// A comparison of a game variable against a threshold.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VariableCondition {
    /// Game variable declared in the project settings.
    pub variable: Uuid,
    /// Threshold, within ±1,000,000,000.
    pub minimum: f64,
    /// Passes when the value is below `minimum` instead of at or above it; defaults to `false`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub below: bool,
}

impl VariableCondition {
    /// Returns whether `value` passes: `value < minimum` when `below` is set, otherwise
    /// `value >= minimum`.
    pub fn matches(self, value: f64) -> bool {
        if self.below { value < self.minimum } else { value >= self.minimum }
    }
}

/// The event that starts a [`Sequence`]. Entity fields name entities in the same scene.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Trigger {
    /// Starts on the first tick of play.
    SceneStarted,
    /// Starts when the named input action, bound in the project settings, is pressed.
    ActionPressed {
        /// Name of an input action binding in the project settings.
        action: String,
    },
    /// Starts when the UI button `entity` is clicked.
    ButtonPressed {
        /// Entity in the scene with a button UI element.
        entity: Uuid,
    },
    /// Starts when a player enters the pressure plate `entity`.
    PlateEntered {
        /// Entity in the scene with a pressure plate.
        entity: Uuid,
    },
    /// Starts when the door `entity`, driven by a pressure plate, opens.
    DoorOpened {
        /// Door entity that a pressure plate in the scene names as its door.
        entity: Uuid,
    },
    /// Starts when a player reaches the goal `entity`.
    GoalReached {
        /// Entity that a goal rule in the scene names as its target.
        entity: Uuid,
    },
    /// Starts when the animation of `entity` finishes.
    AnimationFinished {
        /// Entity in the scene with an animation set.
        entity: Uuid,
    },
    /// Starts when something enters (`entered: true`) or leaves the sensor `entity`; the
    /// other body becomes the target of [`Action::DespawnSensorTarget`].
    Sensor {
        /// Entity in the scene with a sensor.
        entity: Uuid,
        /// True to start when a body enters the sensor, false when one leaves it.
        entered: bool,
    },
    /// Starts when a contact with `entity` begins (`entered: true`) or ends; the entity
    /// must report contacts.
    Collision {
        /// Entity in the scene that reports contacts.
        entity: Uuid,
        /// True to start when a contact begins, false when it ends.
        entered: bool,
    },
    /// Starts when a gameplay signal is emitted on `channel`.
    Signal {
        /// Gameplay signal channel number to listen on.
        channel: u16,
    },
    /// Starts when a declared user event is delivered, the tick after it was sent.
    UserEvent {
        /// Name of a user event declared in the project's `events`.
        event: String,
        /// When set, only events targeted at this scene entity or broadcast start the rule.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        entity: Option<Uuid>,
    },
}

/// One timed action within a sequence.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cue {
    /// Stable identifier; must be non-nil and unique within the sequence.
    pub id: Uuid,
    /// Fixed ticks after the sequence starts, at most 216,000 (one hour at 60 Hz).
    pub tick: u32,
    /// Effect applied on that tick.
    pub action: Action,
}

/// The effect of a cue.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    /// Holds the game camera at a fixed view until released.
    Camera {
        /// View center in world units, each axis within ±100,000.
        center: [f32; 2],
        /// Half the visible height in world units, 0.2 to 500.
        zoom: f32,
    },
    /// Returns the game camera from a directed view to its normal behavior.
    ReleaseCamera,
    /// Switches the animation of an entity to a state.
    Animation {
        /// Entity with an animation set.
        entity: Uuid,
        /// State in that animation set.
        state: Uuid,
    },
    /// Plays a one-shot sound.
    Sound {
        /// Entity with a sound source that neither autoplays nor loops.
        entity: Uuid,
        /// Gain from 0 to 1.
        gain: f32,
    },
    /// Sets the opacity of a light.
    Light {
        /// Entity with a light.
        entity: Uuid,
        /// Opacity from 0 to 1.
        opacity: f32,
    },
    /// Turns a 2D graphics effect on or off.
    Effect {
        /// Effect to switch.
        effect: GraphicsEffect,
        /// Whether the effect is on.
        enabled: bool,
    },
    /// Runs a gameplay command.
    Gameplay {
        /// Command to run on the cue's tick.
        command: crate::gameplay::Command,
    },
    /// Sends a declared user event on the cue's tick for delivery on the next tick.
    EmitUserEvent(crate::EventEmission),
    /// Despawns the body that triggered the sequence; only valid with a sensor trigger.
    DespawnSensorTarget,
    /// Starts a property tween (see [`crate::time::TweenSpec`]). The tween keeps running
    /// after the sequence's last cue.
    Tween {
        /// Target, values, length, easing and clock of the tween.
        tween: crate::time::TweenSpec,
    },
}

/// A timing requirement on cues of the same sequence, checked during validation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TimingConstraint {
    /// Requires a cue to sit at an exact tick.
    FixedTick {
        /// Constrained cue.
        cue: Uuid,
        /// Required tick offset.
        tick: u32,
    },
    /// Requires one cue to come at least a number of ticks after another.
    MinimumGap {
        /// Cue that comes first.
        earlier: Uuid,
        /// Cue that comes later.
        later: Uuid,
        /// Minimum distance between the two cues, in fixed ticks.
        ticks: u32,
    },
}

pub(crate) fn validate_trigger(trigger: &Trigger, scene: &Scene, project: &Project) -> bool {
    let find = |id: &Uuid| scene.entities.iter().find(|entity| entity.id == *id);
    match trigger {
            Trigger::SceneStarted => true,
            Trigger::ActionPressed { action } => project
                .settings
                .bindings
                .0
                .iter()
                .any(|row| row.name == *action),
            Trigger::ButtonPressed { entity } => find(entity).is_some_and(|e| {
                e.ui.as_ref()
                    .is_some_and(|ui| ui.kind == crate::UiKind::Button)
            }),
            Trigger::PlateEntered { entity } => find(entity)
                .is_some_and(|e| e.pressure_plate.is_some()),
            Trigger::DoorOpened { entity } => scene.entities.iter().any(|e| {
                e.pressure_plate
                    .as_ref()
                    .is_some_and(|plate| plate.door == Some(*entity))
            }),
            Trigger::GoalReached { entity } => scene
                .entities
                .iter()
                .any(|e| e.goal_rule().is_some_and(|rule| rule.target == *entity)),
            Trigger::AnimationFinished { entity } => find(entity)
                .is_some_and(|e| e.animation(project).is_some()),
            Trigger::Sensor { entity, .. } => find(entity).is_some_and(|e| e.emits_sensor_events()),
            Trigger::Collision { entity, .. } => find(entity).is_some_and(|e| e.gameplay.report_contacts),
            Trigger::Signal { .. } => true,
            Trigger::UserEvent { event, entity } => {
                project.events.contains_key(event) && entity.is_none_or(|id| find(&id).is_some())
            }
        }
}

pub(crate) fn validate(scene: &Scene, project: &Project) -> Result<(), String> {
    if scene.sequences.is_empty() {
        return Ok(());
    }
    let entities: BTreeMap<_, _> = scene
        .entities
        .iter()
        .map(|entity| (entity.id, entity))
        .collect();
    let mut sequence_ids = BTreeSet::new();
    let mut cue_count = 0;
    if scene.sequences.len() > MAX_SEQUENCES {
        return Err(format!("{}: at most {MAX_SEQUENCES} sequences", scene.name));
    }
    for sequence in &scene.sequences {
        cue_count += sequence.cues.len();
        let error = |detail: &str| format!("{} / {}: {detail}", scene.name, sequence.name);
        if sequence.id.is_nil()
            || !sequence_ids.insert(sequence.id)
            || sequence.name.trim().is_empty()
            || sequence.name.len() > 128
            || sequence.name.chars().any(char::is_control)
            || sequence.cues.is_empty()
            || cue_count > MAX_CUES
            || sequence.timing_constraints.len() > MAX_CUES
        {
            return Err(error("invalid sequence name, ID or cue budget"));
        }
        if let Some(condition) = sequence.condition
            && (!project.settings.game_variables.contains_key(&condition.variable)
                || !crate::gameplay::valid_value(condition.minimum))
        {
            return Err(error("invalid game variable condition"));
        }
        let trigger_valid = !(sequence.repeat && matches!(sequence.trigger, Trigger::SceneStarted))
            && validate_trigger(&sequence.trigger, scene, project);
        if !trigger_valid {
            return Err(error(
                "sequence trigger references an unavailable input or entity",
            ));
        }
        let mut cue_ticks = BTreeMap::new();
        let mut previous = 0;
        for cue in &sequence.cues {
            let action_valid = match cue.action {
                Action::Gameplay { command } => crate::gameplay::validate_command(command, scene, project),
                Action::EmitUserEvent(ref emission) => {
                    emission.validate(scene, project).map_err(|detail| error(&detail))?;
                    true
                }
                Action::DespawnSensorTarget => matches!(sequence.trigger, Trigger::Sensor { .. }),
                Action::Camera { center, zoom } => {
                    center
                        .into_iter()
                        .all(|axis| (-100_000. ..=100_000.).contains(&axis))
                        && (0.2..=500.).contains(&zoom)
                }
                Action::ReleaseCamera | Action::Effect { .. } => true,
                Action::Animation { entity, state } => entities
                    .get(&entity)
                    .and_then(|e| e.animation(project))
                    .is_some_and(|set| set.states.iter().any(|s| s.id == state)),
                Action::Sound { entity, gain } => {
                    (0. ..=1.).contains(&gain)
                        && entities
                            .get(&entity)
                            .and_then(|e| e.sound.as_ref())
                            .is_some_and(|sound| {
                                sound.source.is_some() && !sound.autoplay && !sound.clip.looping
                            })
                }
                Action::Light { entity, opacity } => {
                    (0. ..=1.).contains(&opacity)
                        && entities.get(&entity).is_some_and(|e| e.light.is_some())
                }
                Action::Tween { tween } => {
                    crate::time::validate_tween(project, scene, &tween).map_err(|detail| {
                        error(&format!("invalid tween cue {}: {detail}", cue.id))
                    })?;
                    true
                }
            };
            if cue.id.is_nil()
                || cue.tick > MAX_SEQUENCE_TICKS
                || cue.tick < previous
                || cue_ticks.insert(cue.id, cue.tick).is_some()
                || !action_valid
            {
                return Err(error(&format!(
                    "invalid cue {} at tick {}",
                    cue.id, cue.tick
                )));
            }
            previous = cue.tick;
        }
        for constraint in &sequence.timing_constraints {
            let valid = match constraint {
                TimingConstraint::FixedTick { cue, tick } => cue_ticks.get(cue) == Some(tick),
                TimingConstraint::MinimumGap {
                    earlier,
                    later,
                    ticks,
                } => cue_ticks
                    .get(earlier)
                    .zip(cue_ticks.get(later))
                    .is_some_and(|(&start, &end)| {
                        start.checked_add(*ticks).is_some_and(|min| end >= min)
                    }),
            };
            if !valid {
                return Err(error(&format!("timing constraint failed: {constraint:?}")));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_trigger_rejects_undeclared_user_event() {
        let mut project = Project::new("Triggers".into(), "starter-2d").unwrap();
        let entity = project.scene.entities[0].id;
        let trigger = |event: &str, entity| Trigger::UserEvent {
            event: event.into(),
            entity,
        };
        assert!(!validate_trigger(
            &trigger("ping", None),
            &project.scene,
            &project
        ));
        project.events.insert("ping".into(), Default::default());
        assert!(validate_trigger(
            &trigger("ping", None),
            &project.scene,
            &project
        ));
        assert!(validate_trigger(
            &trigger("ping", Some(entity)),
            &project.scene,
            &project
        ));
        assert!(!validate_trigger(
            &trigger("ping", Some(Uuid::new_v4())),
            &project.scene,
            &project
        ));
        assert!(!validate_trigger(
            &trigger("pong", None),
            &project.scene,
            &project
        ));
        let json = serde_json::to_value(trigger("ping", None)).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"kind": "user_event", "event": "ping"})
        );
        let read: Trigger = serde_json::from_value(
            serde_json::json!({"kind": "user_event", "event": "ping", "entity": entity}),
        )
        .unwrap();
        assert_eq!(read, trigger("ping", Some(entity)));
    }
}
