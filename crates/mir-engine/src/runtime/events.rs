//! Events are transient fixed-tick outputs. Achievement membership lasts for the play session.
use crate::input::InputFrame;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use uuid::Uuid;
/// Player input action whose pressed state is reported by [`Event::ActionChanged`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// Negative horizontal movement input.
    Left,
    /// Positive horizontal movement input.
    Right,
    /// Positive vertical movement input.
    Up,
    /// Negative vertical movement input.
    Down,
    /// Jump button.
    Jump,
    /// Dash button.
    Dash,
    /// Project-defined action, by index into the custom action names given to the runtime.
    Custom(usize),
}
impl Action {
    pub(super) fn name(self, custom: &[String]) -> &str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Up => "up",
            Self::Down => "down",
            Self::Jump => "jump",
            Self::Dash => "dash",
            Self::Custom(index) => &custom[index],
        }
    }
}
/// A single world-space contact sampled when two physics v2 bodies begin touching.
/// If several points join the same entity pair, the largest normal impulse wins.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct ContactInfo {
    /// World-space point on the struck surface, or between the two solver anchors.
    pub point: [f32; 2],
    /// Unit normal oriented from `entities[0]` toward `entities[1]` in [`Event::Collision`].
    pub normal: [f32; 2],
    /// Magnitude of the selected point's normal impulse in mass × world units per second.
    /// A character sweep or a kinematic-only contact without a solver impulse reports zero.
    pub impulse: f32,
}

impl ContactInfo {
    // Break ties by geometry, never by the order of the broad phase or the solver.
    // A total float comparison also preserves Event's Eq contract for external values.
    pub(super) fn preference(&self, other: &Self) -> std::cmp::Ordering {
        self.impulse.total_cmp(&other.impulse)
            .then_with(|| other.point[0].total_cmp(&self.point[0]))
            .then_with(|| other.point[1].total_cmp(&self.point[1]))
            .then_with(|| other.normal[0].total_cmp(&self.normal[0]))
            .then_with(|| other.normal[1].total_cmp(&self.normal[1]))
    }
}

impl PartialEq for ContactInfo {
    fn eq(&self, other: &Self) -> bool {
        self.preference(other).is_eq()
    }
}

impl Eq for ContactInfo {}

/// Runtime event produced during a fixed tick and read back through [`TickEvents::current`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    /// An action's pressed state changed at the start of the tick.
    ActionChanged {
        /// Action whose state changed.
        action: Action,
        /// True if the action is now held, false if it was released.
        pressed: bool,
    },
    /// A player reached a goal.
    GoalReached {
        /// Entity id of the player that reached the goal.
        player: Uuid,
        /// Entity id of the goal target.
        goal: Uuid,
    },
    /// A goal was reached for the first time this play session.
    AchievementUnlocked {
        /// Entity id of the goal target that was unlocked.
        goal: Uuid,
    },
    /// A player started occupying a pressure plate.
    PressurePlateEntered {
        /// Entity id of the pressure plate.
        plate: Uuid,
        /// Entity id of the player assigned to the plate.
        player: Uuid,
    },
    /// A player stopped occupying a pressure plate.
    PressurePlateExited {
        /// Entity id of the pressure plate.
        plate: Uuid,
        /// Entity id of the player assigned to the plate.
        player: Uuid,
    },
    /// A door opened.
    DoorOpened {
        /// Entity id of the door.
        door: Uuid,
    },
    /// A door closed.
    DoorClosed {
        /// Entity id of the door.
        door: Uuid,
    },
    /// An entity entered (`entered: true`) or left a sensor.
    Sensor {
        /// Entity id of the sensor.
        sensor: Uuid,
        /// Entity id of the entity that entered or left the sensor.
        entity: Uuid,
        /// True when the overlap began this tick, false when it ended.
        entered: bool,
    },
    /// Two entities started (`entered: true`) or stopped touching.
    Collision {
        /// Entity ids of the touching pair, the smaller id first.
        entities: [Uuid; 2],
        /// True when the contact began this tick, false when it ended.
        entered: bool,
        /// Physics v2 solid contact on entry. Legacy events and exits have no live point.
        #[serde(skip_serializing_if = "Option::is_none")]
        contact: Option<ContactInfo>,
    },
    /// A gameplay signal was raised on a numbered channel.
    Signal {
        /// Signal channel number.
        channel: u16,
    },
    /// An entity was spawned from a prototype.
    Spawned {
        /// Entity id of the prototype the new entity was copied from.
        prototype: Uuid,
        /// Entity id assigned to the spawned entity.
        entity: Uuid,
    },
    /// An entity was removed from the running scene.
    Despawned {
        /// Entity id of the removed entity.
        entity: Uuid,
    },
    /// A prefab spawn request was refused; the request had no effect.
    SpawnRejected {
        /// Prefab the request named.
        prefab: Uuid,
        /// Why the request was refused.
        reason: SpawnRejection,
    },
    /// A script emitted a declared user event; listeners receive it the tick after the emit.
    User {
        /// Index of the declaration in the name order of the project's `events`.
        event: u16,
        /// Entity whose callback emitted the event.
        sender: Uuid,
        /// Entity the event is addressed to, or `None` for a broadcast.
        target: Option<Uuid>,
        /// Emit order within the tick; with `sender` it orders delivery.
        seq: u32,
        /// Location of the payload slots in the tick's payload buffer.
        #[serde(skip_serializing)]
        payload: PayloadSpan,
    },
}

/// Why a prefab spawn request was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SpawnRejection {
    /// Every instance the prefab declares is in use.
    Capacity,
    /// The project has no prefab with that ID.
    UnknownPrefab,
    /// The prefab declares no runtime instances.
    NotSpawnable,
}

/// Typed payload slot of a user event field.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UserValue {
    /// Value of a `number` field.
    Number(f64),
    /// Value of a `boolean` field.
    Boolean(bool),
    /// Value of a `vec2` field.
    Vec2([f64; 2]),
    /// Value of a `color` field.
    Color([f32; 4]),
    /// Value of an `entity` or texture `asset` field; nil means none.
    Id(Uuid),
    /// Value of an `enum` field: the index of the declared option.
    Option(u8),
    /// Value of a `string` field or sound `asset` path, as a range of the tick's text buffer;
    /// an empty sound path means none.
    Text {
        /// Byte offset in the text buffer.
        start: u32,
        /// Length in bytes.
        len: u16,
    },
}

/// Where a user event's payload slots start; the declaration gives the field count.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PayloadSpan {
    pub(crate) start: u32,
}

/// Returns whether `event` reaches `recipient`: every user event reaches a listener without a
/// recipient (`None`), a broadcast reaches everyone, and a targeted event reaches only its
/// target. Events other than [`Event::User`] reach everyone.
pub fn delivers_to(event: &Event, recipient: Option<Uuid>) -> bool {
    match (event, recipient) {
        (
            Event::User {
                target: Some(target),
                ..
            },
            Some(recipient),
        ) => *target == recipient,
        _ => true,
    }
}

/// Most user events one callback may emit; going over rejects the callback.
pub(crate) const MAX_USER_EMITS_PER_CALLBACK: usize = 64;

/// One declared payload field, in the declaration's name order.
pub(crate) struct UserField {
    pub(crate) name: String,
    pub(crate) kind: crate::FieldType,
    pub(crate) default: UserValue,
    pub(crate) default_text: String,
}

fn user_value(kind: &crate::FieldType, value: &serde_json::Value) -> UserValue {
    use crate::{AssetKind, FieldType};
    let number = |i| value.get(i).and_then(serde_json::Value::as_f64).unwrap_or(0.);
    let text = value.as_str().unwrap_or_default();
    match kind {
        FieldType::Number => UserValue::Number(value.as_f64().unwrap_or(0.)),
        FieldType::Boolean => UserValue::Boolean(value.as_bool().unwrap_or(false)),
        FieldType::Vec2 => UserValue::Vec2([number(0), number(1)]),
        FieldType::Color => UserValue::Color(std::array::from_fn(|i| number(i) as f32)),
        FieldType::Entity | FieldType::Asset(AssetKind::Texture) => {
            UserValue::Id(text.parse().unwrap_or(Uuid::nil()))
        }
        FieldType::Enum(options) => UserValue::Option(
            options.iter().position(|option| option == text).unwrap_or(0) as u8,
        ),
        _ => UserValue::Text { start: 0, len: text.len() as u16 },
    }
}

/// Declared user events in name order, resolved once per scene.
#[derive(Default)]
pub(crate) struct UserSchema {
    pub(crate) names: BTreeMap<String, u16>,
    pub(crate) events: Vec<(String, Vec<UserField>)>,
}

impl UserSchema {
    pub(crate) fn new(project: &crate::Project) -> Self {
        let mut schema = Self::default();
        for (index, (name, definition)) in project.events.iter().enumerate() {
            schema.names.insert(name.clone(), index as u16);
            let fields = definition
                .fields
                .iter()
                .map(|(field, spec)| {
                    let value = &spec.default;
                    let default = user_value(&spec.kind, value);
                    let default_text = if matches!(default, UserValue::Text { .. }) {
                        value.as_str().unwrap_or_default().to_owned()
                    } else {
                        String::new()
                    };
                    UserField {
                        name: field.clone(),
                        kind: spec.kind.clone(),
                        default,
                        default_text,
                    }
                })
                .collect();
            schema.events.push((name.clone(), fields));
        }
        schema
    }

    pub(crate) fn fields(&self, event: &Event) -> Option<&[UserField]> {
        match event {
            Event::User { event, .. } => self.events.get(usize::from(*event)).map(|(_, f)| &f[..]),
            _ => None,
        }
    }

    pub(crate) fn field(&self, event: &Event, name: &str) -> Option<(usize, &UserField)> {
        self.fields(event)?
            .iter()
            .enumerate()
            .find(|(_, field)| field.name == name)
    }
}

/// Payload slots and text of one tick's user events.
#[derive(Default)]
pub(crate) struct UserPayloads {
    values: Vec<UserValue>,
    text: Vec<u8>,
}

impl UserPayloads {
    fn reserve(&mut self) {
        self.values.reserve_exact(
            crate::MAX_USER_PAYLOAD_BYTES_PER_TICK / std::mem::size_of::<UserValue>(),
        );
        self.text
            .reserve_exact(crate::MAX_USER_PAYLOAD_BYTES_PER_TICK);
    }

    fn clear(&mut self) {
        self.values.clear();
        self.text.clear();
    }

    /// The slot of field `index` of `event`, a user event backed by these payloads.
    pub(crate) fn value(&self, event: &Event, index: usize) -> Option<UserValue> {
        let Event::User { payload, .. } = event else {
            return None;
        };
        self.values.get(payload.start as usize + index).copied()
    }

    /// The text a [`UserValue::Text`] slot refers to.
    pub(crate) fn text(&self, value: UserValue) -> Option<&str> {
        let UserValue::Text { start, len } = value else {
            return None;
        };
        let start = start as usize;
        self.text
            .get(start..start + usize::from(len))
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
    }
}

/// A user event being filled in by a callback, before `send`.
#[derive(Clone, Copy)]
struct Pending {
    event: u16,
    target: Option<Uuid>,
    fields: usize,
}

/// Restore point taken before a callback so a failed callback queues nothing.
#[derive(Clone, Copy, Default)]
pub(crate) struct UserMark {
    events: usize,
    values: usize,
    text: usize,
    next_seq: u32,
    bytes_left: usize,
    dropped: u64,
}

/// The tick's emitted user events, lent to a script callback while it runs.
#[derive(Default)]
pub(crate) struct UserEmitter {
    events: Vec<Event>,
    published: usize,
    payload: UserPayloads,
    next_seq: u32,
    bytes_left: usize,
    dropped: u64,
    reported: bool,
    pending: Option<Pending>,
    staged: [Option<UserValue>; crate::MAX_EVENT_FIELDS],
    staged_text: Vec<u8>,
    callback_emits: usize,
}

impl UserEmitter {
    /// Takes a restore point and starts a callback's emit count.
    pub(crate) fn mark(&mut self) -> UserMark {
        self.pending = None;
        self.callback_emits = 0;
        UserMark {
            events: self.events.len(),
            values: self.payload.values.len(),
            text: self.payload.text.len(),
            next_seq: self.next_seq,
            bytes_left: self.bytes_left,
            dropped: self.dropped,
        }
    }

    /// Discards everything queued since `mark`.
    pub(crate) fn rollback(&mut self, mark: UserMark) {
        self.pending = None;
        self.events.truncate(mark.events);
        self.payload.values.truncate(mark.values);
        self.payload.text.truncate(mark.text);
        self.next_seq = mark.next_seq;
        self.bytes_left = mark.bytes_left;
        self.dropped = mark.dropped;
    }

    /// Starts filling in user event `event` with its declared defaults.
    pub(crate) fn begin(
        &mut self,
        schema: &UserSchema,
        event: u16,
        target: Option<Uuid>,
    ) -> Result<(), String> {
        if self.callback_emits == MAX_USER_EMITS_PER_CALLBACK {
            return Err(format!(
                "A callback may emit at most {MAX_USER_EMITS_PER_CALLBACK} user events"
            ));
        }
        let (_, fields) = &schema.events[usize::from(event)];
        if self.staged_text.len() < crate::MAX_EVENT_FIELDS * crate::MAX_EVENT_TEXT_BYTES {
            return Err("User event buffers were not prepared".into());
        }
        self.callback_emits += 1;
        self.staged = [None; crate::MAX_EVENT_FIELDS];
        for (index, field) in fields.iter().enumerate() {
            if let UserValue::Text { .. } = field.default {
                self.stage_text(index, &field.default_text);
            } else {
                self.staged[index] = Some(field.default);
            }
        }
        self.pending = Some(Pending {
            event,
            target,
            fields: fields.len(),
        });
        Ok(())
    }

    /// Whether a user event is being filled in.
    pub(crate) fn pending(&self) -> Option<u16> {
        self.pending.map(|pending| pending.event)
    }

    /// Sets field `index` of the pending event; text goes through [`Self::stage_text`].
    pub(crate) fn stage(&mut self, index: usize, value: UserValue) {
        self.staged[index] = Some(value);
    }

    pub(crate) fn stage_json(&mut self, index: usize, kind: &crate::FieldType, value: &serde_json::Value) {
        match user_value(kind, value) {
            UserValue::Text { .. } => self.stage_text(index, value.as_str().unwrap_or_default()),
            value => self.stage(index, value),
        }
    }

    /// Sets the text of field `index`; the caller checks the length.
    pub(crate) fn stage_text(&mut self, index: usize, text: &str) {
        let start = index * crate::MAX_EVENT_TEXT_BYTES;
        self.staged_text[start..start + text.len()].copy_from_slice(text.as_bytes());
        self.staged[index] = Some(UserValue::Text {
            start: start as u32,
            len: text.len() as u16,
        });
    }

    /// Queues the pending event from `sender`. Returns `false` and counts a drop when the
    /// tick's event or payload budget is full.
    pub(crate) fn send(&mut self, sender: Uuid) -> Result<bool, String> {
        let pending = self.pending.take().ok_or("No user event was started")?;
        let staged = &self.staged[..pending.fields];
        let text: usize = staged
            .iter()
            .map(|value| match value {
                Some(UserValue::Text { len, .. }) => usize::from(*len),
                _ => 0,
            })
            .sum();
        let bytes = pending.fields * std::mem::size_of::<UserValue>() + text;
        if self.events.len() >= crate::MAX_USER_EVENTS_PER_TICK || bytes > self.bytes_left {
            self.dropped += 1;
            return Ok(false);
        }
        self.bytes_left -= bytes;
        let start = self.payload.values.len() as u32;
        for value in staged {
            let value = value.expect("every declared field is staged");
            self.payload.values.push(match value {
                UserValue::Text { start, len } => {
                    let at = self.payload.text.len() as u32;
                    let start = start as usize;
                    self.payload
                        .text
                        .extend_from_slice(&self.staged_text[start..start + usize::from(len)]);
                    UserValue::Text { start: at, len }
                }
                value => value,
            });
        }
        self.events.push(Event::User {
            event: pending.event,
            sender,
            target: pending.target,
            seq: self.next_seq,
            payload: PayloadSpan { start },
        });
        self.next_seq += 1;
        Ok(true)
    }
}

/// Per-tick event buffer and the set of achievements unlocked this play session.
#[derive(Default)]
pub struct TickEvents {
    pub(super) script_input: crate::script_vm::input::Sample,
    held: [bool; 6],
    pub(super) names: Vec<String>,
    custom_held: Vec<bool>,
    batch: Vec<Event>,
    pub(super) dispatch: Vec<Event>,
    achieved: Vec<Uuid>,
    achievement_set: std::cell::OnceCell<BTreeSet<Uuid>>,
    gameplay_left: usize,
    gameplay_limit: usize,
    pub(crate) user: UserEmitter,
    pub(crate) user_delivered: UserPayloads,
    pub(crate) user_schema: Rc<UserSchema>,
}
impl TickEvents {
    pub(super) fn prepare_user(&mut self, schema: Rc<UserSchema>) {
        if !schema.events.is_empty() {
            let max = crate::MAX_USER_EVENTS_PER_TICK;
            self.user.events.reserve_exact(max);
            self.user.payload.reserve();
            self.user_delivered.reserve();
            self.user.staged_text = vec![0; crate::MAX_EVENT_FIELDS * crate::MAX_EVENT_TEXT_BYTES];
            self.user.bytes_left = crate::MAX_USER_PAYLOAD_BYTES_PER_TICK;
            let count = self.batch.capacity() + max;
            self.batch.reserve_exact(count);
            let count = self.dispatch.capacity() + max;
            self.dispatch.reserve_exact(count);
        }
        self.user_schema = schema;
    }

    /// Adds newly emitted user events to [`Self::current`]. Scripts and graphs publish in
    /// different phases of the same tick.
    pub(super) fn publish_user(&mut self) {
        self.batch.extend_from_slice(&self.user.events[self.user.published..]);
        self.user.published = self.user.events.len();
    }

    /// Whether the project declares user events, so the state hash covers their payloads.
    pub(super) fn user_declared(&self) -> bool {
        !self.user_schema.events.is_empty()
    }

    /// This tick's user event payload slots and text, for the state hash.
    pub(super) fn user_payload_view(&self) -> (&[UserValue], &[u8]) {
        (&self.user.payload.values, &self.user.payload.text)
    }

    /// User events this scene world dropped because a tick's event or payload budget was full.
    /// A scene change or restart that builds a new world starts again from zero.
    pub fn dropped_user_events(&self) -> u64 {
        self.user.dropped
    }

    /// Returns `true` once, the first time this scene world drops a user event.
    pub(super) fn take_user_overflow(&mut self) -> bool {
        let first = self.user.dropped > 0 && !self.user.reported;
        self.user.reported |= first;
        first
    }

    /// Name and decoded payload of `event`, a user event from [`Self::current`]. Allocates;
    /// meant for tools that report events, not for the simulation.
    pub fn user_event_json(&self, event: &Event) -> Option<(&str, serde_json::Value)> {
        let Event::User { event: index, .. } = event else {
            return None;
        };
        let (name, fields) = self.user_schema.events.get(usize::from(*index))?;
        let payload = &self.user.payload;
        let mut object = serde_json::Map::new();
        for (slot, field) in fields.iter().enumerate() {
            let value = payload.value(event, slot)?;
            object.insert(
                field.name.clone(),
                match (value, &field.kind) {
                    (UserValue::Number(n), _) => n.into(),
                    (UserValue::Boolean(b), _) => b.into(),
                    (UserValue::Vec2(v), _) => serde_json::json!(v),
                    (UserValue::Color(c), _) => serde_json::json!(c),
                    (UserValue::Id(id), _) if id.is_nil() => serde_json::Value::Null,
                    (UserValue::Id(id), _) => id.to_string().into(),
                    (UserValue::Option(i), crate::FieldType::Enum(options)) => options
                        .get(usize::from(i))
                        .map_or(serde_json::Value::Null, |o| o.clone().into()),
                    (UserValue::Option(_), _) => serde_json::Value::Null,
                    (UserValue::Text { .. }, crate::FieldType::Asset(_))
                        if payload.text(value) == Some("") =>
                    {
                        serde_json::Value::Null
                    }
                    (UserValue::Text { .. }, _) => payload.text(value).unwrap_or_default().into(),
                },
            );
        }
        Some((name, serde_json::Value::Object(object)))
    }

    pub(super) fn prepare(&mut self, controllers: usize, puzzle_events: usize, names: Vec<String>) {
        self.custom_held = vec![false; names.len()];
        self.names = names;
        self.achieved.reserve_exact(controllers);
        let count = 6 + self.names.len() + controllers * 2 + puzzle_events;
        self.batch.reserve_exact(count);
        self.dispatch.reserve_exact(count);
    }
    /// Moves what the session keeps across a replacing scene change into `next`, the
    /// entered world's events: the user events emitted in the last tick (and by `on_stop`),
    /// which the next world delivers in its first tick. Achievements stay with the world, as
    /// before sessions existed: each world sizes them for its own goals and the state hash
    /// covers them. Held actions, the tick's events and the drop count start over, as in a
    /// new world.
    pub(super) fn carry_into(&mut self, next: &mut TickEvents) {
        if !self.user.events.is_empty() || !next.user.events.is_empty() {
            std::mem::swap(&mut self.user.events, &mut next.user.events);
            std::mem::swap(&mut self.user.payload, &mut next.user.payload);
            next.user.next_seq = self.user.next_seq;
            next.user.bytes_left = self.user.bytes_left;
            self.user.events.clear();
            self.user.payload.clear();
        }
    }

    /// Keeps room for the goal and achievement events a scene link carries into this world
    /// (see [`Self::carry_tick_into`]): `goal_events` more than the world reserves for itself.
    pub(super) fn reserve_link_carry(&mut self, goal_events: usize) {
        let count = self.batch.capacity() + goal_events;
        self.batch.reserve_exact(count);
        let count = self.dispatch.capacity() + goal_events;
        self.dispatch.reserve_exact(count);
    }

    /// Copies the goal, achievement and published user events of this tick into `next`,
    /// the world a scene link enters during the tick, in place of any events it holds, so
    /// `next` reports them as the tick's events and its scripts see the goal and achievement
    /// in their first tick, as a world delivers its own previous tick. Contacts, sensors,
    /// signals and the other events of the left world stay behind, as in
    /// [`Self::carry_into`]: they name entities and overlaps the entered world does not have.
    /// The user events come along only so [`Self::current`] keeps reporting them; `begin`
    /// delivers user events from those [`Self::carry_into`] moved, so call it first. `next`
    /// keeps its capacity: worlds of a linked project reserve room for the goal events, and
    /// every world of a project reserves the same user event budget.
    pub(super) fn carry_tick_into(&self, next: &mut TickEvents) {
        next.batch.clear();
        for event in self.batch.iter().filter(|event| carried_by_link(event)) {
            if next.batch.len() < next.batch.capacity() {
                next.batch.push(*event);
            }
        }
    }

    /// Swaps this tick's events with `other`'s, so a world that restarts in place after a
    /// scene link can hold them across its rewind without copying. Follow the swap back with
    /// [`Self::keep_link_carried`], so it carries what [`Self::carry_tick_into`] carries.
    pub(super) fn swap_tick(&mut self, other: &mut TickEvents) {
        std::mem::swap(&mut self.batch, &mut other.batch);
    }

    /// Drops the tick's events a scene link leaves behind (see [`Self::carry_tick_into`]).
    pub(super) fn keep_link_carried(&mut self) {
        self.batch.retain(carried_by_link);
    }

    pub(super) fn reset(&mut self) {
        self.script_input = Default::default();
        self.held.fill(false);
        self.custom_held.fill(false);
        self.batch.clear();
        self.dispatch.clear();
        self.achieved.clear();
        self.achievement_set.take();
        let mark = UserMark {
            bytes_left: crate::MAX_USER_PAYLOAD_BYTES_PER_TICK,
            ..Default::default()
        };
        self.user.rollback(mark);
        self.user.published = 0;
        self.user.dropped = 0;
        self.user.reported = false;
        self.user_delivered.clear();
    }

    /// Reserves the gameplay event budget. Each spawn slot can despawn and respawn in one
    /// tick boundary, so it adds two events.
    pub(super) fn prepare_gameplay(
        &mut self,
        reports_contacts: bool,
        graph_commands: usize,
        spawn_slots: usize,
    ) {
        self.gameplay_limit = crate::gameplay::MAX_OVERLAPS * 2
            + super::gameplay::COMMAND_CAPACITY * 2
            + graph_commands
            + spawn_slots * 2;
        if reports_contacts {
            self.gameplay_limit += crate::gameplay::MAX_OVERLAPS * 2;
        }
        let count = self.batch.capacity() + self.gameplay_limit;
        self.batch.reserve_exact(count);
        self.dispatch.reserve_exact(count);
    }

    pub(super) fn gameplay(&mut self, event: Event) {
        if self.gameplay_left > 0 {
            self.gameplay_left -= 1;
            self.batch.push(event);
        }
    }

    pub(super) fn achievement_ids(&self) -> &[Uuid] {
        &self.achieved
    }

    /// Returns the events produced during the current tick.
    pub fn current(&self) -> &[Event] {
        &self.batch
    }
    /// Returns the goals unlocked as achievements this play session.
    pub fn achievements(&self) -> &BTreeSet<Uuid> {
        self.achievement_set
            .get_or_init(|| self.achieved.iter().copied().collect())
    }
    pub(super) fn begin(&mut self, input: &InputFrame) {
        self.script_input.begin(input);
        self.gameplay_left = self.gameplay_limit;
        self.dispatch.clear();
        self.dispatch.extend(
            self.batch
                .iter()
                .copied()
                .filter(|e| !matches!(e, Event::ActionChanged { .. } | Event::User { .. })),
        );
        if !self.user.events.is_empty() {
            // Deliver user events by sender, then emit order. `seq` is unique within the
            // tick, so the unstable sort is deterministic.
            let start = self.dispatch.len();
            self.dispatch.extend_from_slice(&self.user.events);
            self.dispatch[start..].sort_unstable_by_key(|event| match event {
                Event::User { sender, seq, .. } => (*sender, *seq),
                _ => (Uuid::nil(), 0),
            });
        }
        std::mem::swap(&mut self.user.payload, &mut self.user_delivered);
        self.user.payload.clear();
        self.user.events.clear();
        self.user.published = 0;
        self.user.next_seq = 0;
        self.user.bytes_left = crate::MAX_USER_PAYLOAD_BYTES_PER_TICK;
        self.batch.clear();
        let held = [
            input.move_x < 0.,
            input.move_x > 0.,
            input.move_y > 0.,
            input.move_y < 0.,
            input.jump,
            input.dash,
        ];
        for (i, action) in [
            Action::Left,
            Action::Right,
            Action::Up,
            Action::Down,
            Action::Jump,
            Action::Dash,
        ]
        .into_iter()
        .enumerate()
        {
            if self.held[i] != held[i] {
                self.script_input.changed |= 1 << i;
                self.batch.push(Event::ActionChanged {
                    action,
                    pressed: held[i],
                });
            }
        }
        for (i, held) in self.custom_held.iter_mut().enumerate() {
            let pressed = input.actions.contains(i);
            if *held != pressed {
                self.script_input.custom_changed.insert(i);
                self.batch.push(Event::ActionChanged {
                    action: Action::Custom(i),
                    pressed,
                });
                *held = pressed;
            }
        }
        self.dispatch.extend_from_slice(&self.batch);
        self.held = held;
    }
    pub(super) fn suppress_held_jump(&mut self) {
        self.held[4] = true;
    }

    pub(super) fn pressure_plate(&mut self, plate: Uuid, player: Uuid, occupied: bool) {
        self.batch.push(if occupied {
            Event::PressurePlateEntered { plate, player }
        } else {
            Event::PressurePlateExited { plate, player }
        });
    }

    pub(super) fn door(&mut self, door: Uuid, open: bool) {
        self.batch.push(if open { Event::DoorOpened { door } } else { Event::DoorClosed { door } });
    }

    pub(super) fn goal(&mut self, player: Uuid, goal: Uuid) {
        self.batch.push(Event::GoalReached { player, goal });
        if let Err(index) = self.achieved.binary_search(&goal) {
            self.achieved.insert(index, goal);
            self.achievement_set.take();
            self.batch.push(Event::AchievementUnlocked { goal });
        }
    }
}

/// Whether a scene link carries `event` from the tick it fires in into the entered world.
fn carried_by_link(event: &Event) -> bool {
    matches!(
        event,
        Event::GoalReached { .. } | Event::AchievementUnlocked { .. } | Event::User { .. }
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn outcomes_dispatch_once_and_achievements_survive_repeated_visits() {
        let mut e = TickEvents::default();
        let id = Uuid::new_v4();
        let goal = Uuid::new_v4();
        e.begin(&InputFrame {
            dash: true,
            ..Default::default()
        });
        e.goal(id, goal);
        assert_eq!(e.current().len(), 3);
        e.begin(&InputFrame {
            dash: true,
            ..Default::default()
        });
        assert_eq!(e.dispatch.len(), 2);
        e.goal(id, goal);
        assert_eq!(e.current().len(), 1);
        assert_eq!(e.achievements().len(), 1);
        e.begin(&InputFrame::default());
        assert_eq!(e.dispatch.len(), 2);
        e.begin(&InputFrame::default());
        assert!(e.dispatch.is_empty());
    }

    #[test]
    fn a_busy_link_tick_carries_only_the_goal_and_user_events() {
        let player = Uuid::new_v4();
        let goal = Uuid::new_v4();
        let pair = [Uuid::from_u128(7), Uuid::from_u128(8)];
        // The left world: a full tick of user events, more contact, sensor and signal events
        // than any small world holds, then the goal.
        let busy = || {
            let (mut left, schema) = user_events(serde_json::json!({}));
            left.prepare_gameplay(true, 0, 0);
            left.reserve_link_carry(2);
            left.begin(&InputFrame::default());
            for i in 0..crate::MAX_USER_EVENTS_PER_TICK {
                assert!(emit(&mut left, &schema, i as u128 + 1, None));
            }
            for _ in 0..crate::gameplay::MAX_OVERLAPS {
                left.gameplay(Event::Signal { channel: 1 });
                left.gameplay(Event::Collision {
                    entities: pair,
                    entered: true,
                    contact: None,
                });
                left.gameplay(Event::Sensor {
                    sensor: pair[0],
                    entity: pair[1],
                    entered: true,
                });
            }
            left.goal(player, goal);
            left.publish_user();
            assert!(left.current().len() > 1024);
            (left, schema)
        };
        let left_behind = |e: &Event| {
            matches!(
                e,
                Event::Signal { .. } | Event::Collision { .. } | Event::Sensor { .. }
            )
        };
        let input = InputFrame {
            move_x: 1.,
            move_y: 1.,
            jump: true,
            dash: true,
            ..Default::default()
        };
        // A link into a newly built world, with room for its own events and one goal's
        // carried events.
        let (mut left, schema) = busy();
        let mut fresh = TickEvents::default();
        fresh.prepare(0, 0, Vec::new());
        fresh.prepare_user(schema.clone());
        fresh.reserve_link_carry(2);
        let capacity = (fresh.batch.capacity(), fresh.dispatch.capacity());
        left.carry_into(&mut fresh);
        left.carry_tick_into(&mut fresh);
        // A link that restarts the same world in place, as `switch_world_with` does.
        let (mut same, _) = busy();
        let mut kept = TickEvents::default();
        same.carry_into(&mut kept);
        same.swap_tick(&mut kept);
        same.reset();
        kept.carry_into(&mut same);
        same.swap_tick(&mut kept);
        same.keep_link_carried();
        // Both report the goal and user events of the link tick, and nothing else.
        assert_eq!(fresh.current(), same.current());
        assert!(fresh.current().contains(&Event::GoalReached { player, goal }));
        assert!(fresh.current().contains(&Event::AchievementUnlocked { goal }));
        assert!(!fresh.current().iter().any(left_behind));
        // The first tick delivers the same events without growing the buffers: the goal and
        // the user events, none of the left world's contacts, sensors or signals.
        fresh.begin(&input);
        same.begin(&input);
        assert_eq!(fresh.dispatch, same.dispatch);
        assert!(fresh.dispatch.contains(&Event::GoalReached { player, goal }));
        assert!(fresh.dispatch.contains(&Event::AchievementUnlocked { goal }));
        assert!(!fresh.dispatch.iter().any(left_behind));
        let users = fresh.dispatch.iter().filter(|e| matches!(e, Event::User { .. })).count();
        assert_eq!(users, crate::MAX_USER_EVENTS_PER_TICK);
        assert_eq!((fresh.batch.capacity(), fresh.dispatch.capacity()), capacity);
    }

    fn user_events(fields: serde_json::Value) -> (TickEvents, Rc<UserSchema>) {
        let mut project = crate::Project::new("Events".into(), "empty").unwrap();
        project.events.insert(
            "ping".into(),
            serde_json::from_value(serde_json::json!({ "fields": fields })).unwrap(),
        );
        project.validate().unwrap();
        let schema = Rc::new(UserSchema::new(&project));
        let mut events = TickEvents::default();
        events.prepare(0, 0, Vec::new());
        events.prepare_user(schema.clone());
        events.begin(&InputFrame::default());
        (events, schema)
    }

    fn emit(
        events: &mut TickEvents,
        schema: &UserSchema,
        sender: u128,
        target: Option<u128>,
    ) -> bool {
        if events.user.callback_emits == MAX_USER_EMITS_PER_CALLBACK {
            events.user.mark();
        }
        events
            .user
            .begin(schema, 0, target.map(Uuid::from_u128))
            .unwrap();
        events.user.send(Uuid::from_u128(sender)).unwrap()
    }

    #[test]
    fn user_events_deliver_next_tick_sorted_by_sender_then_seq() {
        let (mut e, schema) =
            user_events(serde_json::json!({"n": {"type": "number", "default": 1}}));
        let goal = Uuid::from_u128(1);
        e.goal(goal, goal);
        for sender in [9, 3, 9, 5, 3] {
            assert!(emit(&mut e, &schema, sender, None));
        }
        e.publish_user();
        assert_eq!(e.current().len(), 7);
        let capacity = e.dispatch.capacity();
        e.begin(&InputFrame::default());
        assert_eq!(e.dispatch.capacity(), capacity);
        assert!(matches!(e.dispatch[0], Event::GoalReached { .. }));
        assert!(matches!(e.dispatch[1], Event::AchievementUnlocked { .. }));
        let order: Vec<_> = e.dispatch[2..]
            .iter()
            .map(|event| match event {
                Event::User { sender, seq, .. } => (sender.as_u128(), *seq),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(order, [(3, 1), (3, 4), (5, 3), (9, 0), (9, 2)]);
        assert_eq!(
            e.user_delivered.value(&e.dispatch[2], 0),
            Some(UserValue::Number(1.))
        );
        assert!(e.current().is_empty());
        e.begin(&InputFrame::default());
        assert!(e.dispatch.is_empty());
    }

    #[test]
    fn user_events_overflow_drops_deterministically() {
        let run = || {
            let (mut e, schema) = user_events(serde_json::json!({}));
            let sent: Vec<bool> = (0..=crate::MAX_USER_EVENTS_PER_TICK)
                .map(|i| emit(&mut e, &schema, i as u128 + 1, None))
                .collect();
            (
                sent,
                e.dropped_user_events(),
                e.take_user_overflow(),
                e.take_user_overflow(),
            )
        };
        let (sent, dropped, first, second) = run();
        assert!(
            sent[..crate::MAX_USER_EVENTS_PER_TICK]
                .iter()
                .all(|sent| *sent)
        );
        assert!(!sent[crate::MAX_USER_EVENTS_PER_TICK]);
        assert_eq!((dropped, first, second), (1, true, false));
        assert_eq!(run(), (sent, dropped, first, second));
    }

    #[test]
    fn rollback_forgets_drops_of_the_failed_callback() {
        let (mut e, schema) = user_events(serde_json::json!({}));
        for i in 0..crate::MAX_USER_EVENTS_PER_TICK {
            assert!(emit(&mut e, &schema, i as u128 + 1, None));
        }
        let mark = e.user.mark();
        assert!(!emit(&mut e, &schema, 1, None));
        assert_eq!(e.dropped_user_events(), 1);
        e.user.rollback(mark);
        assert_eq!(e.dropped_user_events(), 0);
        assert!(!e.take_user_overflow());
    }

    #[test]
    fn user_payload_bytes_cap() {
        let (mut e, schema) =
            user_events(serde_json::json!({"label": {"type": "string", "default": ""}}));
        let text = "a".repeat(crate::MAX_EVENT_TEXT_BYTES);
        let per_event = std::mem::size_of::<UserValue>() + text.len();
        let mut queued = 0;
        loop {
            if e.user.callback_emits == MAX_USER_EMITS_PER_CALLBACK {
                e.user.mark();
            }
            e.user.begin(&schema, 0, None).unwrap();
            e.user.stage_text(0, &text);
            if !e.user.send(Uuid::from_u128(1)).unwrap() {
                break;
            }
            queued += 1;
        }
        assert_eq!(queued, crate::MAX_USER_PAYLOAD_BYTES_PER_TICK / per_event);
        assert_eq!(e.dropped_user_events(), 1);
        e.publish_user();
        e.begin(&InputFrame::default());
        let last = e.dispatch.last().unwrap();
        let value = e.user_delivered.value(last, 0).unwrap();
        assert_eq!(e.user_delivered.text(value), Some(text.as_str()));
        // The next tick starts with a full budget.
        assert!(emit(&mut e, &schema, 1, None));
    }

    #[test]
    fn delivers_to_broadcast_and_targeted() {
        let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let user = |target| Event::User {
            event: 0,
            sender: a,
            target,
            seq: 0,
            payload: PayloadSpan { start: 0 },
        };
        assert!(delivers_to(&user(None), Some(b)));
        assert!(delivers_to(&user(None), None));
        assert!(delivers_to(&user(Some(b)), Some(b)));
        assert!(delivers_to(&user(Some(b)), None));
        assert!(!delivers_to(&user(Some(b)), Some(a)));
        assert!(delivers_to(&Event::Signal { channel: 1 }, Some(a)));
    }

    #[test]
    fn a_scene_change_carries_pending_user_events_but_not_achievements() {
        let (mut old, schema) =
            user_events(serde_json::json!({"n": {"type": "number", "default": 1}}));
        let mut next = TickEvents::default();
        next.prepare_user(schema.clone());
        let goal = Uuid::new_v4();
        old.begin(&InputFrame::default());
        old.goal(Uuid::new_v4(), goal);
        old.user.mark();
        old.user.begin(&schema, 0, None).unwrap();
        old.user.send(Uuid::from_u128(3)).unwrap();
        old.carry_into(&mut next);
        assert!(next.achievements().is_empty());
        assert_eq!(old.achievement_ids(), [goal]);
        next.begin(&InputFrame::default());
        assert!(
            next.dispatch
                .iter()
                .any(|event| matches!(event, Event::User { .. }))
        );
        assert!(next.current().is_empty());
    }

    #[test]
    fn reset_clears_user_buffers() {
        let (mut e, schema) = user_events(serde_json::json!({}));
        for i in 0..=crate::MAX_USER_EVENTS_PER_TICK {
            emit(&mut e, &schema, i as u128 + 1, None);
        }
        e.publish_user();
        e.begin(&InputFrame::default());
        assert!(emit(&mut e, &schema, 1, None));
        e.reset();
        assert!(e.current().is_empty() && e.dispatch.is_empty());
        assert!(e.user.events.is_empty() && e.user.payload.values.is_empty());
        assert!(e.user_delivered.values.is_empty());
        assert_eq!(e.user.next_seq, 0);
        assert_eq!(e.user.bytes_left, crate::MAX_USER_PAYLOAD_BYTES_PER_TICK);
        assert_eq!(e.dropped_user_events(), 0);
    }

    #[test]
    fn failed_callback_mark_rolls_back_user_emits() {
        let (mut e, schema) =
            user_events(serde_json::json!({"label": {"type": "string", "default": "hi"}}));
        assert!(emit(&mut e, &schema, 1, None));
        let mark = e.user.mark();
        assert!(emit(&mut e, &schema, 2, None));
        e.user.rollback(mark);
        assert!(emit(&mut e, &schema, 3, None));
        e.publish_user();
        e.begin(&InputFrame::default());
        let senders: Vec<_> = e
            .dispatch
            .iter()
            .map(|event| match event {
                Event::User { sender, seq, .. } => (sender.as_u128(), *seq),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(senders, [(1, 0), (3, 1)]);
        let value = e.user_delivered.value(&e.dispatch[1], 0).unwrap();
        assert_eq!(e.user_delivered.text(value), Some("hi"));
    }
}
