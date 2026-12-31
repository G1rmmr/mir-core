use super::{Runtime, events};
use crate::input::InputFrame;
use crate::{
    Scene,
    camera::View,
    direction::{Action, Trigger},
};
use std::collections::BTreeMap;
use uuid::Uuid;

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct SavedDirection {
    tick: u64,
    real_tick: u64,
    sequences: super::progress::cursors::Cursors<SavedSequence>,
}

impl SavedDirection {
    pub(super) fn reserve(&mut self, count: usize) {
        self.sequences.reserve(count);
    }

    pub(super) fn seed<'de>(&mut self) -> impl serde::de::DeserializeSeed<'de, Value = bool> + '_ {
        super::progress::cursors::Clock {
            tick: &mut self.tick,
            real_tick: &mut self.real_tick,
            key: "sequences",
            entries: &mut self.sequences,
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SavedSequence {
    start: Option<u64>,
    next: Option<Uuid>,
    sensor_target: Option<Uuid>,
}

#[derive(Clone, Copy, Default)]
struct Cursor {
    start: Option<u64>,
    next: usize,
    sensor_target: Option<Uuid>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct SequenceProgress {
    pub id: Uuid,
    pub started_at: Option<u64>,
    pub next_cue: Option<Uuid>,
    pub last_cue: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sensor_target: Option<Uuid>,
}

#[derive(Default)]
pub(super) struct Direction {
    /// Game ticks since the world started (advances by whole game ticks crossed).
    tick: u64,
    /// Real ticks since the world started, for sequences on the real clock.
    real_tick: u64,
    cursors: Vec<Cursor>,
    pub(super) camera: Option<([f32; 2], f32)>,
    light_opacity: Vec<Option<f32>>,
    finished: Vec<Uuid>,
    input_subscriptions: BTreeMap<String, u64>,
    event_subscriptions: BTreeMap<RuleEvent, u64>,
    entry_rules: u64,
    sensor_targets: Vec<Uuid>,
    signal_rules: u64,
    /// Rule bit, user event index and target filter of each `user_event` rule.
    user_rules: Vec<(u64, u16, Option<Uuid>)>,
    emissions: BTreeMap<(usize, usize), events::CompiledEmission>,
    active: u64,
    completed: u64,
    reset_repeats: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum RuleEvent {
    Button(Uuid),
    Plate(Uuid),
    Door(Uuid),
    Goal(Uuid),
    Animation(Uuid),
    Sensor(Uuid, bool),
    Collision(Uuid, bool),
    Signal(u16),
}

fn rule_indices(mut rules: u64) -> impl Iterator<Item = usize> {
    std::iter::from_fn(move || {
        if rules == 0 {
            return None;
        }
        let index = rules.trailing_zeros() as usize;
        rules &= rules - 1;
        Some(index)
    })
}

impl Direction {
    pub(super) fn save(&self, scene: &Scene, saved: &mut SavedDirection) {
        saved.tick = self.tick;
        saved.real_tick = self.real_tick;
        saved.sequences.replace(rule_indices(self.active | self.completed)
            .map(|index| {
                let sequence = &scene.sequences[index];
                let cursor = self.cursors[index];
                (
                    sequence.id,
                    SavedSequence {
                        start: (self.active & (1 << index) != 0)
                            .then_some(cursor.start)
                            .flatten(),
                        next: sequence.cues.get(cursor.next).map(|cue| cue.id),
                        sensor_target: cursor.sensor_target,
                    },
                )
            }));
    }

    pub(super) fn restore(&mut self, scene: &Scene, saved: &SavedDirection) {
        self.tick = saved.tick;
        self.real_tick = saved.real_tick;
        for (index, sequence) in scene.sequences.iter().enumerate() {
            let Some(state) = saved.sequences.get(&sequence.id) else {
                continue;
            };
            let bit = 1 << index;
            let clock = match sequence.clock {
                crate::time::Clock::Game => saved.tick,
                crate::time::Clock::Real => saved.real_tick,
            };
            if let Some((start, next)) = state.start.filter(|&start| start <= clock).zip(
                sequence
                    .cues
                    .iter()
                    .position(|cue| Some(cue.id) == state.next),
            ) {
                self.cursors[index] = Cursor {
                    start: Some(start),
                    next,
                    sensor_target: state.sensor_target,
                };
                self.active |= bit;
            } else {
                self.cursors[index].next = sequence.cues.len();
                self.completed |= bit;
            }
        }
    }

    /// `rows` are the world's entity rows: the scene's entities, then the reserved spawn rows.
    pub(super) fn new(scene: &Scene, project: &crate::Project, rows: &[crate::Entity]) -> Result<Self, String> {
        // Light cues and light tweens (from cues, graphs or scripts) set opacity overrides.
        // Include reserved scene rows so light overrides are indexed directly by slot.
        let lights = rows.iter().any(|entity| entity.light.is_some());
        let light_opacity = if scene
            .sequences
            .iter()
            .flat_map(|s| &s.cues)
            .any(|cue| matches!(cue.action, Action::Light { .. }))
            || lights && super::time::may_tween(project)
        {
            vec![None; rows.len()]
        } else {
            Vec::new()
        };
        let finished = if scene
            .sequences
            .iter()
            .any(|s| matches!(s.trigger, Trigger::AnimationFinished { .. }))
            || scene.logic_graphs.iter().any(|g| matches!(g.trigger, Trigger::AnimationFinished { .. }))
        {
            Vec::with_capacity(rows.len())
        } else {
            Vec::new()
        };
        let mut direction = Self {
            cursors: vec![Cursor::default(); scene.sequences.len()],
            light_opacity,
            finished,
            ..Default::default()
        };
        for (index, sequence) in scene.sequences.iter().enumerate() {
            for (cue_index, cue) in sequence.cues.iter().enumerate() {
                if let Action::EmitUserEvent(emission) = &cue.action {
                    let emission = events::CompiledEmission::new(emission, scene, project)
                        .map_err(|detail| format!("{} / {}: {detail}", scene.name, sequence.name))?;
                    direction.emissions.insert((index, cue_index), emission);
                }
            }
            let bit = 1_u64 << index;
            let event = match &sequence.trigger {
                Trigger::SceneStarted => {
                    direction.entry_rules |= bit;
                    continue;
                }
                Trigger::ActionPressed { action } => {
                    *direction
                        .input_subscriptions
                        .entry(action.clone())
                        .or_default() |= bit;
                    continue;
                }
                Trigger::ButtonPressed { entity } => RuleEvent::Button(*entity),
                Trigger::PlateEntered { entity } => RuleEvent::Plate(*entity),
                Trigger::DoorOpened { entity } => RuleEvent::Door(*entity),
                Trigger::GoalReached { entity } => RuleEvent::Goal(*entity),
                Trigger::AnimationFinished { entity } => RuleEvent::Animation(*entity),
                Trigger::Sensor { entity, entered } => {
                    direction
                        .sensor_targets
                        .resize(scene.sequences.len(), Uuid::nil());
                    RuleEvent::Sensor(*entity, *entered)
                }
                Trigger::Collision { entity, entered } => RuleEvent::Collision(*entity, *entered),
                Trigger::Signal { channel } => {
                    direction.signal_rules |= bit;
                    RuleEvent::Signal(*channel)
                }
                Trigger::UserEvent { event, entity } => {
                    if let Some(index) = project.event_index(event) {
                        direction.user_rules.push((bit, index, *entity));
                    }
                    continue;
                }
            };
            *direction.event_subscriptions.entry(event).or_default() |= bit;
        }
        Ok(direction)
    }

    pub(super) fn reset(&mut self) {
        self.tick = 0;
        self.real_tick = 0;
        self.cursors.fill(Cursor::default());
        self.camera = None;
        self.light_opacity.fill(None);
        self.finished.clear();
        self.active = 0;
        self.completed = 0;
        self.reset_repeats = 0;
    }

    pub(super) fn animation_finished(&mut self, entity: Uuid) {
        if self.finished.capacity() > 0 {
            self.finished.push(entity);
        }
    }

    pub(super) fn finished_animations(&self) -> &[Uuid] {
        &self.finished
    }

    pub(super) fn light_opacity(&self, slot: usize) -> Option<f32> {
        self.light_opacity.get(slot).copied().flatten()
    }

    /// Drops the opacity override of a row whose instance went away.
    pub(super) fn clear_light_opacity(&mut self, slot: usize) {
        if let Some(entry) = self.light_opacity.get_mut(slot) {
            *entry = None;
        }
    }

    /// Sets a light's opacity override, as a light cue does.
    pub(super) fn set_light_opacity(&mut self, slot: usize, opacity: f32) {
        if let Some(entry) = self.light_opacity.get_mut(slot) {
            *entry = Some(opacity);
        }
    }

    fn collect_ready(&mut self, input: &InputFrame, events: &events::TickEvents) -> u64 {
        use events::Event;

        let available = !(self.active | self.completed);
        if available.trailing_zeros() as usize >= self.cursors.len() {
            return 0;
        }
        let mut ready = self.entry_rules;
        let subscribers = |event| self.event_subscriptions.get(&event).copied().unwrap_or(0);
        if let Some(entity) = input.clicked_button {
            ready |= subscribers(RuleEvent::Button(entity));
        }
        for &entity in &self.finished {
            ready |= subscribers(RuleEvent::Animation(entity));
        }
        for &event in events.current() {
            ready |= match event {
                Event::ActionChanged {
                    action,
                    pressed: true,
                } => self
                    .input_subscriptions
                    .get(action.name(&events.names))
                    .copied()
                    .unwrap_or(0),
                Event::PressurePlateEntered { plate, .. } => subscribers(RuleEvent::Plate(plate)),
                Event::DoorOpened { door } => subscribers(RuleEvent::Door(door)),
                Event::GoalReached { goal, .. } => subscribers(RuleEvent::Goal(goal)),
                Event::Collision {
                    entities: [first, second],
                    entered,
                    ..
                } => {
                    subscribers(RuleEvent::Collision(first, entered))
                        | subscribers(RuleEvent::Collision(second, entered))
                }
                Event::Sensor {
                    sensor,
                    entity,
                    entered,
                } => {
                    let subscribed = subscribers(RuleEvent::Sensor(sensor, entered));
                    for index in rule_indices(subscribed & available & !ready) {
                        self.sensor_targets[index] = entity;
                    }
                    subscribed
                }
                _ => 0,
            };
        }
        if self.signal_rules & available != 0 {
            for &event in &events.dispatch {
                if let Event::Signal { channel } = event {
                    ready |= subscribers(RuleEvent::Signal(channel));
                }
            }
        }
        if !self.user_rules.is_empty() {
            for event in &events.dispatch {
                if let Event::User { event: index, .. } = event {
                    for &(bit, wanted, filter) in &self.user_rules {
                        if bit & available != 0
                            && wanted == *index
                            && events::delivers_to(event, filter)
                        {
                            ready |= bit;
                        }
                    }
                }
            }
        }
        ready & available
    }
}

impl Runtime {
    pub(crate) fn sequence_progress(&self) -> impl Iterator<Item = SequenceProgress> + '_ {
        self.authored
            .sequences
            .iter()
            .zip(&self.direction.cursors)
            .map(|(sequence, cursor)| SequenceProgress {
                id: sequence.id,
                started_at: cursor.start,
                next_cue: sequence.cues.get(cursor.next).map(|cue| cue.id),
                last_cue: cursor
                    .next
                    .checked_sub(1)
                    .and_then(|index| sequence.cues.get(index))
                    .map(|cue| cue.id),
                sensor_target: cursor.sensor_target,
            })
    }

    /// Advances the sequences one tick. Game-clock sequences move by `game_ticks` (0 while
    /// paused, up to 4); real-clock sequences by one. Cues at or before a sequence's age run,
    /// so a cue is never skipped when the age jumps by more than one.
    pub(super) fn step_direction(&mut self, input: &InputFrame, game_ticks: u32) {
        if self.direction.cursors.is_empty() {
            self.direction.finished.clear();
            return;
        }
        for index in rule_indices(std::mem::take(&mut self.direction.reset_repeats)) {
            self.direction.cursors[index] = Cursor::default();
        }
        let game_tick = self.direction.tick;
        let real_tick = self.direction.real_tick;
        let ready = self.direction.collect_ready(input, &self.events);
        for index in rule_indices(ready | self.direction.active) {
            let bit = 1_u64 << index;
            let sequence = &self.authored.sequences[index];
            let tick = match sequence.clock {
                crate::time::Clock::Game => game_tick,
                crate::time::Clock::Real => real_tick,
            };
            if ready & bit != 0 {
                if sequence.condition.is_some_and(|condition| {
                    !self
                        .gameplay
                        .variable(condition.variable)
                        .is_some_and(|value| condition.matches(value))
                }) {
                    continue;
                }
                let cursor = &mut self.direction.cursors[index];
                cursor.start = Some(tick);
                if matches!(sequence.trigger, Trigger::Sensor { .. }) {
                    cursor.sensor_target = Some(self.direction.sensor_targets[index]);
                }
                self.direction.active |= bit;
            }
            let start = self.direction.cursors[index]
                .start
                .expect("active rule has a start tick");
            let age = tick - start;
            loop {
                let next = self.direction.cursors[index].next;
                let Some(cue) = self.authored.sequences[index].cues.get(next)
                    .filter(|cue| u64::from(cue.tick) <= age) else { break };
                self.direction.cursors[index].next += 1;
                if let Action::EmitUserEvent(_) = cue.action {
                    self.events.emit_authored(&self.direction.emissions[&(index, next)]);
                } else {
                    self.apply_cue(cue.action.clone(), self.direction.cursors[index].sensor_target);
                }
            }
            let sequence = &self.authored.sequences[index];
            if self.direction.cursors[index].next == sequence.cues.len() {
                self.direction.active &= !bit;
                if sequence.repeat {
                    self.direction.reset_repeats |= bit;
                } else {
                    self.direction.completed |= bit;
                }
            }
        }
        self.direction.tick = game_tick.saturating_add(u64::from(game_ticks));
        self.direction.real_tick = real_tick.saturating_add(1);
        self.direction.finished.clear();
    }

    fn apply_cue(&mut self, action: Action, target: Option<Uuid>) {
        match action {
            Action::Gameplay { command } => self.apply_gameplay_command(command),
            Action::EmitUserEvent(_) => unreachable!("event cues use their compiled payload"),
            Action::DespawnSensorTarget => {
                if let Some(entity) = target {
                    self.apply_gameplay_command(crate::gameplay::Command::Despawn { entity });
                }
            }
            Action::Camera { center, zoom } => self.direction.camera = Some((center, zoom)),
            Action::ReleaseCamera => self.direction.camera = None,
            Action::Animation { entity, state } => {
                if let Some(handle) = self.resolve(entity)
                    && let Some(animator) = self.animators.get_mut(handle)
                    && let Some(index) = self.authored.entities[handle.slot()]
                        .animation_set.as_ref()
                        .and_then(|set| set.states.iter().position(|entry| entry.id == state))
                {
                    animator.enter(index);
                    // Direction runs after the animator system, so publish on this tick.
                    if let Some(states) = self.exposure_events.get(&handle.slot()) {
                        let _ = animator.take_entry();
                        if let Some(&Some(event)) = states[index].first() {
                            self.events.emit_exposure(event, self.authored.entities[handle.slot()].id);
                        }
                    }
                }
            }
            Action::Sound { entity, gain } => {
                self.acoustics.mix.cues.push(crate::acoustics::SoundCue {
                    sound: entity,
                    gain,
                });
            }
            Action::Light { entity, opacity } => {
                if let Some(handle) = self.resolve(entity) {
                    self.direction.light_opacity[handle.slot()] = Some(opacity);
                }
            }
            Action::Effect { effect, enabled } => *effect.switch(&mut self.graphics) = enabled,
            Action::Tween { tween } => {
                self.start_tween(tween);
            }
        }
    }

    pub(super) fn directed_camera(&self) -> Option<View> {
        self.direction.camera.map(|(center, zoom)| View {
            center: [center[0], center[1], 0.],
            zoom,
            grid: false,
            ..Default::default()
        })
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::runtime::Input;
    use crate::{
        Entity, Project, Sound2D,
        direction::{Cue, Sequence, TimingConstraint, VariableCondition},
        gameplay::{Command, Variable},
        runtime::checkpoint,
    };

    #[test]
    fn subscribed_rules_keep_order_and_repeat_after_delayed_cues_finish() {
        let mut project = Project::new("Subscribed rules".into(), "empty").unwrap();
        let score = Uuid::new_v4();
        project.settings.game_variables.insert(
            score,
            Variable {
                name: "score".into(),
                initial: 0.,
            },
        );
        let rule = |trigger, tick, command, condition| Sequence {
            id: Uuid::new_v4(),
            name: "Rule".into(),
            trigger,
            repeat: true,
            condition,
            cues: vec![Cue {
                id: Uuid::new_v4(),
                tick,
                action: Action::Gameplay { command },
            }],
            timing_constraints: Vec::new(),
            clock: Default::default(),
        };
        project.scene.sequences.push(rule(
            Trigger::ActionPressed {
                action: "jump".into(),
            },
            0,
            Command::EmitSignal { channel: 9 },
            None,
        ));
        project.scene.sequences.push(rule(
            Trigger::Signal { channel: 9 },
            0,
            Command::AddVariable {
                variable: score,
                delta: 1.,
            },
            None,
        ));
        for channel in 10..71 {
            project.scene.sequences.push(rule(
                Trigger::Signal { channel },
                0,
                Command::SetVariable {
                    variable: score,
                    value: -1.,
                },
                None,
            ));
        }
        project.scene.sequences.push(rule(
            Trigger::Signal { channel: 9 },
            2,
            Command::AddVariable {
                variable: score,
                delta: 10.,
            },
            Some(VariableCondition {
                variable: score,
                minimum: 1.,
                below: false,
            }),
        ));

        let mut runtime = Runtime::new(&project).unwrap();
        for (tick, expected) in [0., 1., 1., 12., 12., 13., 13., 23., 23.]
            .into_iter()
            .enumerate()
        {
            runtime.step(
                1. / 60.,
                Input {
                    jump: matches!(tick, 0 | 2 | 4),
                    ..Default::default()
                },
            );
            assert_eq!(runtime.game_variable(score), Some(expected), "tick {tick}");
        }
        let delayed = runtime.sequence_progress().last().unwrap();
        assert!(delayed.started_at.is_none());
        assert!(delayed.next_cue.is_some());
    }

    #[test]
    fn cue_replay_uses_the_same_ticks_and_rejects_unmet_timing_constraints() {
        let mut project = Project::new("Direction test".into(), "empty").unwrap();
        let mut source = Entity::empty("Cue source", [0.; 3]);
        source.sound = Some(Sound2D {
            source: Some("assets/cue.wav".into()),
            autoplay: false,
            ..Sound2D::default()
        });
        let sound = source.id;
        project.scene.entities.push(source);
        let sound_cue = Uuid::new_v4();
        let camera_cue = Uuid::new_v4();
        project.scene.sequences.push(Sequence {
            repeat: false,
            condition: None,
            id: Uuid::new_v4(),
            name: "Opening".into(),
            trigger: Trigger::ActionPressed {
                action: "jump".into(),
            },
            cues: vec![
                Cue {
                    id: sound_cue,
                    tick: 0,
                    action: Action::Sound {
                        entity: sound,
                        gain: 0.5,
                    },
                },
                Cue {
                    id: camera_cue,
                    tick: 2,
                    action: Action::Camera {
                        center: [3., 4.],
                        zoom: 8.,
                    },
                },
            ],
            timing_constraints: vec![TimingConstraint::MinimumGap {
                earlier: sound_cue,
                later: camera_cue,
                ticks: 2,
            }],
            clock: Default::default(),
        });
        let mut playing = Runtime::from_current_scene(&project).unwrap();
        let mut trace = checkpoint::Trace::default();
        for tick in 0..4 {
            let input = Input {
                jump: tick == 1,
                ..Default::default()
            };
            trace
                .record(checkpoint::Action::Tick(input.clone()))
                .unwrap();
            playing.step(1. / 60., input);
            let replay = trace.preview_at(&project, tick + 1).unwrap();
            assert_eq!(
                playing.play_camera().map(|camera| camera.center),
                replay.play_camera().map(|camera| camera.center),
            );
            assert_eq!(playing.listener_mix().cues.len(), usize::from(tick == 1));
            assert_eq!(
                playing.sequence_progress().next(),
                replay.sequence_progress().next()
            );
        }
        assert_eq!(playing.play_camera().unwrap().center, [3., 4., 0.]);
        project.scene.sequences[0].cues[1].tick = 1;
        assert!(
            project
                .validate()
                .unwrap_err()
                .contains("timing constraint")
        );
    }

    /// The user event fixture plus a counter and a rule per `(trigger, delta)`.
    pub(in crate::runtime) fn user_event_rules(rules: &[(Trigger, f64)]) -> (Project, Uuid) {
        let mut project = crate::runtime::tests::user_event_project("");
        let counter = Uuid::from_u128(0x77);
        project.settings.game_variables.insert(
            counter,
            Variable {
                name: "pings".into(),
                initial: 0.,
            },
        );
        for (trigger, delta) in rules {
            project.scene.sequences.push(Sequence {
                id: Uuid::new_v4(),
                name: "On ping".into(),
                trigger: trigger.clone(),
                repeat: true,
                condition: None,
                cues: vec![Cue {
                    id: Uuid::new_v4(),
                    tick: 0,
                    action: Action::Gameplay {
                        command: Command::AddVariable {
                            variable: counter,
                            delta: *delta,
                        },
                    },
                }],
                timing_constraints: Vec::new(),
                clock: Default::default(),
            });
        }
        project.validate().unwrap();
        (project, counter)
    }

    fn ping(entity: Option<u128>) -> Trigger {
        Trigger::UserEvent {
            event: "ping".into(),
            entity: entity.map(Uuid::from_u128),
        }
    }

    #[test]
    fn rule_triggers_on_user_event_next_tick() {
        let (project, counter) = user_event_rules(&[(ping(None), 1.)]);
        let mut runtime = Runtime::new(&project).unwrap();
        let jump = Input {
            jump: true,
            ..Default::default()
        };
        runtime.step(1. / 60., jump.clone());
        assert_eq!(runtime.game_variable(counter), Some(0.));
        runtime.step(1. / 60., Input::default());
        assert_eq!(runtime.game_variable(counter), Some(1.));
        runtime.step(1. / 60., Input::default());
        assert_eq!(runtime.game_variable(counter), Some(1.));
        runtime.step(1. / 60., jump);
        runtime.step(1. / 60., Input::default());
        assert_eq!(runtime.game_variable(counter), Some(2.));
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
    }

    #[test]
    fn rule_target_filter_matches_targeted_and_broadcast() {
        use crate::runtime::tests::{USER_BYSTANDER, USER_RECEIVER};
        // Each tick delivers one event to the receiver and one broadcast; a rule fires once
        // per tick however many events match.
        let (project, counter) = user_event_rules(&[
            (ping(Some(USER_RECEIVER)), 1.),
            (ping(Some(USER_BYSTANDER)), 10.),
        ]);
        let mut runtime = Runtime::new(&project).unwrap();
        runtime.step(
            1. / 60.,
            Input {
                jump: true,
                ..Default::default()
            },
        );
        runtime.step(1. / 60., Input::default());
        assert_eq!(runtime.game_variable(counter), Some(11.));
        // A targeted event alone reaches only rules for its target or without a filter.
        let (project, _) = user_event_rules(&[
            (ping(Some(USER_RECEIVER)), 1.),
            (ping(Some(USER_BYSTANDER)), 10.),
            (ping(None), 100.),
        ]);
        let mut direction = Direction::new(&project.scene, &project, &project.scene.entities).unwrap();
        let mut events = events::TickEvents::default();
        let user = |event, target: Option<u128>| events::Event::User {
            event,
            sender: Uuid::from_u128(crate::runtime::tests::USER_SENDER),
            target: target.map(Uuid::from_u128),
            seq: 0,
            payload: events::PayloadSpan { start: 0 },
        };
        events.dispatch.push(user(
            project.event_index("ping").unwrap(),
            Some(USER_RECEIVER),
        ));
        assert_eq!(direction.collect_ready(&InputFrame::default(), &events), 0b101);
        events.dispatch[0] = user(project.event_index("ghost").unwrap(), None);
        assert_eq!(direction.collect_ready(&InputFrame::default(), &events), 0);
    }
}
