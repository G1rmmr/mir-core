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
    /// A declared user event; listeners receive it the tick after the emit.
    User {
        /// Index of the declaration in the name order of the project's `events`.
        event: u16,
        /// Entity whose callback emitted the event, or nil for timers, rules and graphs.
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
    /// A list field's entries, stored after the event's field slots.
    List {
        /// Offset of the first entry in the tick's value buffer.
        start: u32,
        /// Number of entries.
        len: u16,
    },
}

impl UserValue {
    fn text_len(self) -> usize {
        match self {
            Self::Text { len, .. } => usize::from(len),
            _ => 0,
        }
    }

    pub(crate) fn empty_entry(kind: &crate::FieldType) -> Self {
        use crate::{AssetKind, FieldType};
        match kind {
            FieldType::Number => Self::Number(0.),
            FieldType::Boolean => Self::Boolean(false),
            FieldType::String | FieldType::Asset(AssetKind::Sound) => Self::Text { start: 0, len: 0 },
            FieldType::Entity | FieldType::Asset(AssetKind::Texture) => Self::Id(Uuid::nil()),
            FieldType::Enum(_) => Self::Option(0),
            _ => unreachable!("validated list item type"),
        }
    }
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
    default: Literal,
}

/// Declared user events in name order, resolved once per scene.
#[derive(Default)]
pub(crate) struct UserSchema {
    pub(crate) names: BTreeMap<String, u16>,
    pub(crate) events: Vec<(String, Vec<UserField>)>,
    staged_slots: usize,
}

type Atom = (UserValue, String);

enum Literal {
    Atom(Atom),
    List(Vec<Atom>),
}

impl Literal {
    fn new(kind: &crate::FieldType, value: &serde_json::Value) -> Self {
        if let crate::FieldType::List { item, .. } = kind {
            return Self::List(value.as_array().expect("validated list").iter()
                .map(|entry| field_atom(item, entry)).collect());
        }
        Self::Atom(field_atom(kind, value))
    }
}

fn field_atom(kind: &crate::FieldType, value: &serde_json::Value) -> Atom {
    use crate::{AssetKind, FieldType};
    let number = |i: usize| value.get(i).and_then(serde_json::Value::as_f64).unwrap_or(0.);
    let text = value.as_str().unwrap_or_default();
    let typed = match kind {
        FieldType::Number => UserValue::Number(value.as_f64().unwrap_or(0.)),
        FieldType::Boolean => UserValue::Boolean(value.as_bool().unwrap_or(false)),
        FieldType::Vec2 => UserValue::Vec2([number(0), number(1)]),
        FieldType::Color => UserValue::Color(std::array::from_fn(|i| number(i) as f32)),
        FieldType::Entity | FieldType::Asset(AssetKind::Texture) => {
            UserValue::Id(text.parse().unwrap_or(Uuid::nil()))
        }
        FieldType::Enum(options) => {
            UserValue::Option(options.iter().position(|option| option == text).unwrap_or(0) as u8)
        }
        FieldType::String | FieldType::Asset(AssetKind::Sound) => {
            return (UserValue::Text { start: 0, len: text.len() as u16 }, text.to_owned());
        }
        FieldType::List { .. } => unreachable!("list items are scalar"),
    };
    (typed, String::new())
}

/// An authored emit with its names and literal values resolved before the simulation starts.
pub(crate) struct CompiledEmission {
    event: u16,
    target: Option<Uuid>,
    overrides: Vec<(usize, Literal)>,
}

impl CompiledEmission {
    pub(crate) fn new(emission: &crate::EventEmission, scene: &crate::Scene, project: &crate::Project) -> Result<Self, String> {
        emission.validate(scene, project)?;
        let definition = &project.events[&emission.event];
        let overrides = definition.fields.iter().enumerate().filter_map(|(slot, (name, field))| {
            let value = emission.payload.get(name)?;
            Some((slot, Literal::new(&field.kind, value)))
        }).collect();
        Ok(Self {
            event: project.event_index(&emission.event).expect("validated user event"),
            target: emission.target,
            overrides,
        })
    }
}

impl UserSchema {
    pub(crate) fn new(project: &crate::Project) -> Self {
        let mut schema = Self::default();
        for (index, (name, definition)) in project.events.iter().enumerate() {
            schema.names.insert(name.clone(), index as u16);
            for alias in &definition.aliases {
                schema.names.insert(alias.clone(), index as u16);
            }
            let mut slots = crate::MAX_EVENT_FIELDS;
            let fields = definition
                .fields
                .iter()
                .map(|(field, spec)| {
                    if let crate::FieldType::List { max, .. } = spec.kind {
                        slots += usize::from(max);
                    }
                    UserField {
                        name: field.clone(),
                        kind: spec.kind.clone(),
                        default: Literal::new(&spec.kind, &spec.default),
                    }
                })
                .collect();
            schema.staged_slots = schema.staged_slots.max(slots);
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

    pub(crate) fn list(&self, value: UserValue) -> Option<&[UserValue]> {
        let UserValue::List { start, len } = value else {
            return None;
        };
        let start = start as usize;
        self.values.get(start..start + usize::from(len))
    }

    fn own_text(&mut self, value: UserValue, staged_text: &[u8]) -> UserValue {
        let UserValue::Text { start, len } = value else {
            return value;
        };
        let at = self.text.len() as u32;
        let start = start as usize;
        self.text.extend_from_slice(&staged_text[start..start + usize::from(len)]);
        UserValue::Text { start: at, len }
    }

    fn json(&self, value: UserValue, kind: &crate::FieldType) -> serde_json::Value {
        use crate::FieldType;
        use serde_json::Value;
        match (value, kind) {
            (UserValue::Number(n), _) => n.into(),
            (UserValue::Boolean(b), _) => b.into(),
            (UserValue::Vec2(v), _) => serde_json::json!(v),
            (UserValue::Color(c), _) => serde_json::json!(c),
            (UserValue::Id(id), _) if !id.is_nil() => id.to_string().into(),
            (UserValue::Option(i), FieldType::Enum(options)) => options
                .get(usize::from(i))
                .map_or(Value::Null, |option| option.clone().into()),
            (UserValue::Text { .. }, FieldType::Asset(_)) if self.text(value) == Some("") => Value::Null,
            (UserValue::Text { .. }, _) => self.text(value).unwrap_or_default().into(),
            (UserValue::List { .. }, FieldType::List { item, .. }) => Value::Array(
                self.list(value).unwrap_or_default().iter().map(|&entry| self.json(entry, item)).collect(),
            ),
            _ => Value::Null,
        }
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
    payload: UserPayloads,
    next_seq: u32,
    bytes_left: usize,
    dropped: u64,
    reported: bool,
    pending: Option<Pending>,
    staged: Vec<UserValue>,
    staged_text: Vec<u8>,
    callback_emits: usize,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum EmitError {
    #[error("A callback may emit at most {MAX_USER_EMITS_PER_CALLBACK} user events")]
    Limit,
    #[error("User event buffers were not prepared")]
    Unprepared,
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
    ) -> Result<(), EmitError> {
        if self.callback_emits == MAX_USER_EMITS_PER_CALLBACK {
            return Err(EmitError::Limit);
        }
        let (_, fields) = &schema.events[usize::from(event)];
        if self.staged.len() < schema.staged_slots {
            return Err(EmitError::Unprepared);
        }
        self.callback_emits += 1;
        let mut items = crate::MAX_EVENT_FIELDS;
        for (index, field) in fields.iter().enumerate() {
            if let crate::FieldType::List { max, .. } = field.kind {
                self.staged[index] = UserValue::List { start: items as u32, len: 0 };
                items += usize::from(max);
            }
            self.stage_literal(index, &field.default);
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
        self.staged[index] = value;
    }

    /// Sets the text of field `index`; the caller checks the length.
    pub(crate) fn stage_text(&mut self, index: usize, text: &str) {
        let start = index * crate::MAX_EVENT_TEXT_BYTES;
        self.staged_text[start..start + text.len()].copy_from_slice(text.as_bytes());
        self.staged[index] = UserValue::Text {
            start: start as u32,
            len: text.len() as u16,
        };
    }

    fn stage_atom(&mut self, index: usize, (value, text): &Atom) {
        if matches!(value, UserValue::Text { .. }) {
            self.stage_text(index, text);
        } else {
            self.stage(index, *value);
        }
    }

    fn stage_literal(&mut self, index: usize, literal: &Literal) {
        match literal {
            Literal::Atom(atom) => self.stage_atom(index, atom),
            Literal::List(items) => {
                let UserValue::List { start, .. } = self.staged[index] else {
                    unreachable!("compiled list field has a staging range");
                };
                self.staged[index] = UserValue::List { start, len: items.len() as u16 };
                for (entry, atom) in items.iter().enumerate() {
                    self.stage_atom(start as usize + entry, atom);
                }
            }
        }
    }

    /// Changes a pending list's length. The host checks the declared maximum.
    pub(crate) fn resize_list(&mut self, slot: usize, len: u16, fill: UserValue) {
        let UserValue::List { start, len: old } = self.staged[slot] else {
            unreachable!("validated list slot");
        };
        if len > old {
            let start = start as usize;
            self.staged[start + usize::from(old)..start + usize::from(len)].fill(fill);
        }
        self.staged[slot] = UserValue::List { start, len };
    }

    /// Resolves an entry in the current length of a pending list.
    pub(crate) fn list_slot(&self, slot: usize, index: u32) -> Option<usize> {
        match self.staged[slot] {
            UserValue::List { start, len } if index < u32::from(len) => Some((start + index) as usize),
            _ => None,
        }
    }

    /// Queues the pending event from `sender`. Returns `false` and counts a drop when the
    /// tick's event or payload budget is full.
    pub(crate) fn send(&mut self, sender: Uuid) -> Result<bool, &'static str> {
        let pending = self.pending.take().ok_or("No user event was started")?;
        let staged = &self.staged[..pending.fields];
        let slot_bytes = std::mem::size_of::<UserValue>();
        let mut bytes = pending.fields * slot_bytes;
        for &value in staged {
            if let UserValue::List { start, len } = value {
                let start = start as usize;
                let count = usize::from(len);
                bytes += count * slot_bytes;
                bytes += self.staged[start..start + count].iter().map(|entry| entry.text_len()).sum::<usize>();
            } else {
                bytes += value.text_len();
            }
        }
        if self.events.len() >= crate::MAX_USER_EVENTS_PER_TICK || bytes > self.bytes_left {
            self.dropped += 1;
            return Ok(false);
        }
        self.bytes_left -= bytes;
        let start = self.payload.values.len();
        self.payload.values.resize(start + pending.fields, UserValue::Number(0.));
        for (slot, &value) in staged.iter().enumerate() {
            let stored = if let UserValue::List { start, len } = value {
                let first = self.payload.values.len() as u32;
                let start = start as usize;
                for &entry in &self.staged[start..start + usize::from(len)] {
                    let entry = self.payload.own_text(entry, &self.staged_text);
                    self.payload.values.push(entry);
                }
                UserValue::List { start: first, len }
            } else {
                self.payload.own_text(value, &self.staged_text)
            };
            self.payload.values[start + slot] = stored;
        }
        self.events.push(Event::User {
            event: pending.event,
            sender,
            target: pending.target,
            seq: self.next_seq,
            payload: PayloadSpan { start: start as u32 },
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
    gameplay_left: Option<usize>,
    gameplay_limit: usize,
    gameplay_dropped: u64,
    gameplay_reported: bool,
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
            self.user.staged.resize(schema.staged_slots, UserValue::Number(0.));
            self.user.staged_text.resize(schema.staged_slots * crate::MAX_EVENT_TEXT_BYTES, 0);
            self.user.bytes_left = crate::MAX_USER_PAYLOAD_BYTES_PER_TICK;
            let count = self.batch.capacity() + max;
            self.batch.reserve_exact(count);
            let count = self.dispatch.capacity() + max;
            self.dispatch.reserve_exact(count);
        }
        self.user_schema = schema;
    }

    /// Adds the user events scripts emitted this tick to [`Self::current`].
    pub(super) fn publish_user(&mut self) {
        self.batch.extend_from_slice(&self.user.events);
    }

    /// Appends the new event to the current tick's output for tools. Listeners still read it
    /// from the next tick's dispatch, along with the script and timer sends.
    pub(super) fn emit_authored(&mut self, emission: &CompiledEmission) {
        self.emit_from(emission, Uuid::nil());
    }

    pub(super) fn emit_exposure(&mut self, event: u16, sender: Uuid) {
        self.emit_from(&CompiledEmission { event, target: None, overrides: Vec::new() }, sender);
    }

    fn emit_from(&mut self, emission: &CompiledEmission, sender: Uuid) {
        self.user.mark();
        self.user.begin(&self.user_schema, emission.event, emission.target)
            .expect("authored event buffers are prepared");
        for (slot, literal) in &emission.overrides {
            self.user.stage_literal(*slot, literal);
        }
        if self.user.send(sender).expect("authored event is staged") {
            self.batch.push(*self.user.events.last().expect("accepted authored event"));
        }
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
            object.insert(field.name.clone(), payload.json(value, &field.kind));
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
        self.user.dropped = 0;
        self.user.reported = false;
        self.user_delivered.clear();
        self.gameplay_left = None;
        self.gameplay_dropped = 0;
        self.gameplay_reported = false;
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
        let Some(left) = &mut self.gameplay_left else { return };
        if *left > 0 {
            *left -= 1;
            self.batch.push(event);
        } else {
            self.gameplay_dropped = self.gameplay_dropped.saturating_add(1);
        }
    }

    /// Gameplay events dropped in this scene because the tick's event budget was full.
    pub fn dropped_gameplay_events(&self) -> u64 {
        self.gameplay_dropped
    }

    pub(super) fn finish_gameplay(&mut self) -> Option<(usize, u64)> {
        if self.gameplay_dropped == 0 || self.gameplay_reported {
            return None;
        }
        self.gameplay_reported = true;
        Some((self.gameplay_limit, self.gameplay_dropped))
    }

    pub(super) fn achievement_ids(&self) -> &[Uuid] {
        &self.achieved
    }

    // The prepared reader supplies the sorted set in wire order after reset.
    pub(super) fn restore_achievement(&mut self, id: Uuid) -> bool {
        if self.achieved.len() == self.achieved.capacity()
            || self.achieved.last().is_some_and(|&last| last >= id)
        {
            return false;
        }
        self.achieved.push(id);
        self.achievement_set.take();
        true
    }

    pub(super) fn restore_achievements(&mut self, goals: BTreeSet<Uuid>) {
        self.achieved.clear();
        self.achieved.extend(goals);
        self.achievement_set.take();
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
        self.gameplay_left = Some(self.gameplay_limit);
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
    use serde_json::json;

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn package_capacity_matches_each_prepared_world() {
        use crate::runtime::{Runtime, tests::install_module};
        use crate::{
            Entity, Prefab, Project, SystemDefinition, authoring::AdditiveSet, package::GamePackage,
        };

        let mut project = Project::new("Reservations".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        project.components.insert(
            "Health".into(),
            crate::ComponentDefinition {
                fields: Default::default(),
            },
        );
        project
            .events
            .insert("pulse".into(), crate::EventDefinition::default());
        let path = "scripts/idle.rs";
        install_module(
            &mut project,
            path,
            r#"(module
            (memory (export "memory") 1)
            (func (export "mir_update") (param f32 f32 f32 i32))
            (func (export "mir_fixed_update") (param f32 f32 f32 i32))
        )"#,
        );
        for (name, enabled) in [("Enabled", true), ("Disabled", false)] {
            project.systems.push(SystemDefinition {
                name: name.into(),
                script: path.into(),
                query: vec!["Health".into()],
                enabled,
                while_paused: false,
            });
        }
        let mut sprite = Entity::sprite("Independent", [0.; 3], [1.; 3], [1.; 4]);
        sprite.gameplay.spawn_capacity = 3;
        project.scene.entities.push(sprite);
        let mut node = Entity::empty("Unit", [0.; 3]);
        node.components.insert("Health".into(), Default::default());
        node.script = Some(path.into());
        let prefab = Uuid::new_v4();
        project.prefabs.insert(
            prefab,
            Prefab {
                id: prefab,
                name: "Unit".into(),
                max_instances: 2,
                entities: vec![node],
            },
        );
        let mut layer = Project::new("Layer".into(), "empty").unwrap().scene;
        let mut marker = Entity::empty("Marker", [0.; 3]);
        marker
            .components
            .insert("Health".into(), Default::default());
        layer.entities.push(marker);
        let base = project.scene.id;
        let layer_id = layer.id;
        project.flow.scenes.push(layer);
        project.flow.additive.push(AdditiveSet {
            base,
            scenes: vec![layer_id],
        });

        for limit in [None, Some(3)] {
            project.settings.max_component_instances = limit
                .into_iter()
                .map(|cap| ("Health".into(), cap))
                .collect();
            let mut game = GamePackage::new(project.clone());
            game.record_pool_plan().unwrap();
            let game = GamePackage::from_json(&game.to_json().unwrap()).unwrap();
            let plan = game.pool_plan().unwrap();
            assert_eq!(
                (plan.peak_entity_slots, plan.peak_component_attachments),
                (7, 3)
            );
            assert_eq!(
                (
                    plan.component_definitions,
                    plan.system_definitions,
                    plan.system_instances_per_world
                ),
                (1, 2, 1)
            );
            assert_eq!(plan.scenes[&base].additive_rows, 1);
            assert_eq!(plan.scenes[&base].prefab_rows[&prefab], 2);
            assert_eq!(plan.scenes[&layer_id].world_rows(), 3);

            let mut runtime = Runtime::new(&game.project).unwrap();
            runtime.prepare_deployment().unwrap();
            assert_eq!(
                runtime.prepared_worlds().count(),
                2,
                "{:?}",
                runtime.diagnostics
            );
            for world in runtime.prepared_worlds() {
                let pools = &plan.scenes[&world.active_scene().id];
                let spawner = world.spawner.as_ref().unwrap();
                assert_eq!(world.row_handles.len(), pools.world_rows());
                assert_eq!(
                    world.gameplay.sprite_rows() + world.row_handles.len(),
                    pools.entity_slots()
                );
                assert_eq!(
                    spawner.row_slot.len(),
                    pools.world_rows() - pools.authored_rows
                );
                assert_eq!(spawner.pending_spawn.capacity(), spawner.slots.len());
                assert_eq!(spawner.pending_despawn.capacity(), spawner.slots.len());
                // The plan counts authored and reserved attachments. Enabled
                // systems can add components at runtime, so the dense table
                // reserves all world rows unless a project limit is lower.
                assert_eq!(pools.component_attachments["Health"], 3);
                let dense_capacity = limit.unwrap_or(pools.world_rows());
                assert_eq!(
                    world.components.saved_capacity("Health"),
                    Some((dense_capacity, 0))
                );
                assert_eq!(world.instances.len(), pools.entity_scripts);
                assert_eq!(world.systems.len(), plan.system_instances_per_world);
                assert_eq!(world.systems.capacity(), plan.system_instances_per_world);
                assert_eq!(
                    world.component_definitions.len(),
                    plan.component_definitions
                );
                assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
                let events = &world.events;
                assert_eq!(events.user.events.capacity(), plan.user_events_per_tick);
                for payload in [&events.user.payload, &events.user_delivered] {
                    assert_eq!(payload.text.capacity(), plan.user_payload_bytes_per_tick);
                    assert_eq!(
                        payload.values.capacity(),
                        plan.user_payload_bytes_per_tick / std::mem::size_of::<UserValue>()
                    );
                }
                assert!(events.batch.capacity() >= plan.user_events_per_tick);
                assert!(events.dispatch.capacity() >= plan.user_events_per_tick);
            }
        }
    }

    fn authored_events() -> (crate::Project, Uuid, Uuid) {
        let mut project = crate::Project::new("Authored events".into(), "empty").unwrap();
        let target = crate::Entity::empty("Receiver", [0.; 3]);
        let other = crate::Entity::empty("Other", [0.; 3]);
        let (target_id, other_id) = (target.id, other.id);
        project.scene.entities.extend([target, other]);
        project.events = serde_json::from_value(json!({
            "charge": {"fields": {
                "amount": {"type": "number", "default": 1},
                "ready": {"type": "boolean", "default": true},
                "label": {"type": "string", "default": "default"}
            }},
            "reply": {"fields": {
                "label": {"type": "string", "default": "waiting"},
                "steps": {"type": "list", "item": {"type": "number"}, "max": 3, "default": [0]}
            }}
        })).unwrap();
        let score = Uuid::new_v4();
        project.settings.game_variables.insert(score, crate::gameplay::Variable {
            name: "score".into(), initial: 0.,
        });
        let rule = |name, trigger, action| json!({
            "id": Uuid::new_v4(), "name": name, "trigger": trigger,
            "cues": [{"id": Uuid::new_v4(), "tick": 0, "action": action}]
        });
        let score_action = |value| json!({
            "kind": "gameplay", "command": {"kind": "set_variable", "variable": score, "value": value}
        });
        project.scene.sequences = serde_json::from_value(json!([
            rule("Charge", json!({"kind": "scene_started"}), json!({
                "kind": "emit_user_event", "event": "charge", "target": target_id,
                "payload": {"amount": 3, "label": "충전"}
            })),
            rule("Wrong recipient", json!({"kind": "user_event", "event": "charge", "entity": other_id}), score_action(99)),
            rule("Acknowledge", json!({"kind": "user_event", "event": "reply"}), score_action(7)),
        ])).unwrap();
        let entry = Uuid::new_v4();
        let locals = [crate::game_state::Value::Number(0.); crate::logic_graph::LOCALS];
        project.scene.logic_graphs = serde_json::from_value(json!([{
            "id": Uuid::new_v4(), "name": "Reply", "entry": entry, "repeat": false,
            "locals": locals,
            "trigger": {"kind": "user_event", "event": "charge", "entity": target_id},
            "nodes": [{
                "id": entry, "position": [0,0], "next": null, "otherwise": null,
                "operation": {"kind": "emit_user_event", "event": "reply", "payload": {
                    "label": "received", "steps": [5, 8]
                }}
            }]
        }])).unwrap();
        (project, target_id, score)
    }

    #[test]
    fn authored_rules_and_graphs_send_typed_events_to_next_tick_listeners() {
        let (project, target, score) = authored_events();
        // Authoring and package readers use the same data with no Rust script to generate the events.
        let project: crate::Project = serde_json::from_value(serde_json::to_value(project).unwrap()).unwrap();
        let mut runtime = crate::runtime::Runtime::new(&project).unwrap();
        assert_authored_event_delivery(&mut runtime, target, score);
    }

    #[test]
    fn authored_rules_and_graphs_resolve_persistent_and_additive_recipients() {
        use crate::{Project, authoring::AdditiveSet, runtime::Runtime};

        let (mut project, target, score) = authored_events();
        let row = project.scene.entities.iter().position(|entity| entity.id == target).unwrap();
        let recipient = project.scene.entities.remove(row);
        let base = project.scene.id;
        let mut source = Project::new("Recipient home".into(), "empty").unwrap().scene;
        let source_id = source.id;
        source.entities.push(recipient);
        project.flow.scenes.push(source);
        assert!(project.validate().is_err());

        let mut additive = project.clone();
        additive.flow.additive.push(AdditiveSet { base, scenes: vec![source_id] });
        let mut world = Runtime::new(&additive).unwrap();
        assert!(world.request_scene_load(source_id).is_some());
        assert_authored_event_delivery(&mut world, target, score);

        project.flow.scenes[0].entities.last_mut().unwrap().gameplay.persist = true;
        project.flow.start = Some(source_id);
        let mut world = Runtime::new(&project).unwrap();
        world.enter_scene(base, None).unwrap();
        assert_authored_event_delivery(&mut world, target, score);
    }

    fn assert_authored_event_delivery(runtime: &mut crate::runtime::Runtime, target: Uuid, score: Uuid) {
        let read = |world: &crate::runtime::Runtime| {
            world.events.current().iter().filter_map(|event| {
                let (name, payload) = world.events.user_event_json(event)?;
                Some((name.to_owned(), payload))
            }).collect::<Vec<_>>()
        };
        runtime.step_frame(1. / 60., &InputFrame::default());
        assert_eq!(read(runtime), vec![("charge".into(), json!({"amount": 3., "label": "충전", "ready": true}))]);
        assert!(runtime.events.current().iter().any(|event| {
            matches!(event, Event::User { sender, target: Some(id), .. } if sender.is_nil() && *id == target)
        }));
        assert_eq!(runtime.game_variable(score), Some(0.));
        runtime.step_frame(1. / 60., &InputFrame::default());
        assert_eq!(read(runtime), vec![("reply".into(), json!({"label": "received", "steps": [5., 8.]}))]);
        assert_eq!(runtime.game_variable(score), Some(0.));
        runtime.step_frame(1. / 60., &InputFrame::default());
        assert_eq!(runtime.game_variable(score), Some(7.));
        assert!(read(runtime).is_empty());
        assert!(runtime.diagnostics.is_empty());
    }

    #[test]
    fn authored_events_cross_a_scene_change_once() {
        let (mut project, _, score) = authored_events();
        let mut next = crate::Project::new("Entered".into(), "empty").unwrap().scene;
        let entered = next.id;
        next.sequences.push(project.scene.sequences[2].clone());
        next.sequences[0].trigger = crate::direction::Trigger::UserEvent {
            event: "charge".into(), entity: None,
        };
        next.sequences[0].repeat = true;
        next.sequences[0].cues[0].action = crate::direction::Action::Gameplay {
            command: crate::gameplay::Command::AddVariable { variable: score, delta: 1. },
        };
        project.flow.start = Some(project.scene.id);
        project.flow.scenes.push(next);
        for prepared in [false, true] {
            let mut runtime = crate::runtime::Runtime::new(&project).unwrap();
            if prepared {
                runtime.prepare_deployment().unwrap();
            }
            runtime.step_frame(1. / 60., &InputFrame::default());
            runtime.enter_scene(entered, None).unwrap();
            for _ in 0..3 {
                runtime.step_frame(1. / 60., &InputFrame::default());
                assert_eq!(runtime.game_variable(score), Some(1.));
            }
        }
    }

    #[test]
    fn script_lookups_of_former_names_always_report_the_canonical_event() {
        let mut project = crate::Project::new("Event alias ABI".into(), "empty").unwrap();
        project.events.insert("chime".into(), crate::EventDefinition {
            aliases: BTreeSet::from(["bell".into()]),
            ..Default::default()
        });
        let mut entity = crate::Entity::empty("Script", [0.; 3]);
        entity.script = Some("scripts/alias.rs".into());
        let id = entity.id;
        project.scene.entities.push(entity);
        assert_eq!(project.event_index("bell"), None);
        for (send_offset, send_length, listen_offset, listen_length) in [(0, 4, 4, 5), (4, 5, 0, 4)] {
            crate::runtime::tests::install_module(&mut project, "scripts/alias.rs", &format!(r#"(module
                (import "mir_v1" "user_event_begin" (func $begin (param i32 i32 i64 i64) (result i32)))
                (import "mir_v1" "user_event_send" (func $send (result i32)))
                (import "mir_v1" "event_user_is" (func $is (param i32 i32 i32) (result i32)))
                (import "mir_v1" "move_by" (func $move (param f32 f32 f32)))
                (memory (export "memory") 1)
                (data (i32.const 0) "bellchime")
                (func (export "mir_start") (param f32 f32 f32 i32 i32)
                    (drop (call $begin (i32.const {send_offset}) (i32.const {send_length}) (i64.const 0) (i64.const 0)))
                    (drop (call $send)))
                (func (export "mir_event") (param f32 f32 f32 i32) (param $event i32)
                    (if (call $is (local.get $event) (i32.const {listen_offset}) (i32.const {listen_length}))
                        (then (call $move (f32.const 1) (f32.const 0) (f32.const 0))))))"#));
            let mut runtime = crate::runtime::Runtime::new(&project).unwrap();
            runtime.step_frame(1. / 60., &InputFrame::default());
            let event = &runtime.events.current()[0];
            assert_eq!(runtime.events.user_event_json(event), Some(("chime", json!({}))));
            runtime.step_frame(1. / 60., &InputFrame::default());
            assert_eq!(runtime.entity_position_2d(id), Some([1., 0.]));
            assert!(runtime.diagnostics.is_empty());
        }
    }

    #[test]
    fn authored_emits_validate_before_play_and_share_the_tick_budget() {
        let (project, _, _) = authored_events();
        for (invalid, expected) in [
            (json!({"event": "missing"}), "is not declared"),
            (json!({"event": "charge", "payload": {"missing": 2}}), "has no field"),
            (json!({"event": "charge", "payload": {"amount": false}}), "invalid type"),
            (json!({"event": "charge", "target": Uuid::nil()}), "outside the scene"),
            (json!({"event": "charge", "payload": {"label": "가".repeat(90)}}), "at most 256 bytes"),
        ] {
            let mut malformed = project.clone();
            malformed.scene.sequences[0].cues[0].action =
                crate::direction::Action::EmitUserEvent(serde_json::from_value(invalid).unwrap());
            let error = malformed.validate().unwrap_err();
            assert!(error.contains(expected), "{error}");
        }
        let mut heavy = project;
        let repeat = heavy.scene.sequences[0].cues[0].action.clone();
        for _ in 0..crate::MAX_USER_EVENTS_PER_TICK {
            heavy.scene.sequences[0].cues.push(crate::direction::Cue {
                id: Uuid::new_v4(), tick: 0, action: repeat.clone(),
            });
        }
        let mut runtime = crate::runtime::Runtime::new(&heavy).unwrap();
        runtime.step_frame(1. / 60., &InputFrame::default());
        assert_eq!(runtime.events.current().iter().filter(|e| matches!(e, Event::User { .. })).count(),
            crate::MAX_USER_EVENTS_PER_TICK);
        assert_eq!(runtime.events.dropped_user_events(), 1);
        assert_eq!(runtime.diagnostics.len(), 1);
        assert!(!runtime.diagnostics[0].is_error());
    }

    #[test]
    fn first_overflow_notices_and_full_diagnostic_buffer_do_not_allocate() {
        use crate::runtime::CapacityFault;

        let project = crate::Project::new("Pressure".into(), "empty").unwrap();
        let mut runtime = crate::runtime::Runtime::new(&project).unwrap();
        let allocation = allocation_counter::measure(|| {
            for tick in 1..=100 {
                runtime.telemetry.tick = tick;
                runtime.events.gameplay_dropped = 3;
                runtime.events.user.dropped = 7;
                runtime.finish_event_budgets();
                runtime.events.reset();
            }
        });
        assert_eq!(allocation.count_total, 0);
        let (records, missed) = runtime.capacity_faults();
        assert_eq!((records.len(), missed), (32, 168));
        for (index, pair) in records.chunks_exact(2).enumerate() {
            let tick = index as u64 + 1;
            assert_eq!(
                pair,
                [
                    CapacityFault { tick, reason_id: "gameplay_event_overflow", pool: None, dropped: 3 },
                    CapacityFault { tick, reason_id: "user_event_overflow", pool: None, dropped: 7 },
                ]
            );
        }
        for file in ["gameplay events", "user events"] {
            assert!(runtime.diagnostics.iter().any(|diagnostic| diagnostic.file == file));
        }
        assert!(runtime.diagnostics.iter().all(|d| !d.is_error()));
    }

    #[test]
    fn gameplay_budget_keeps_the_first_event_and_reports_drops_once_per_world() {
        let project = crate::Project::new("Event budget".into(), "empty").unwrap();
        let mut runtime = crate::runtime::Runtime::new(&project).unwrap();
        runtime.events.gameplay_limit = 1;
        runtime.events.begin(&InputFrame::default());
        for channel in 1..=3 {
            runtime.events.gameplay(Event::Signal { channel });
        }
        assert_eq!(runtime.events.current(), &[Event::Signal { channel: 1 }]);
        assert_eq!(runtime.events.dropped_gameplay_events(), 2);
        runtime.finish_event_budgets();
        assert_eq!(runtime.diagnostics.len(), 1);
        assert_eq!(runtime.diagnostics[0].severity, super::super::DiagnosticSeverity::Notice);
        super::super::exposure_trace::check_diagnostics(&runtime, 1, "test").unwrap();

        runtime.events.begin(&InputFrame::default());
        for channel in 4..=5 {
            runtime.events.gameplay(Event::Signal { channel });
        }
        runtime.finish_event_budgets();
        assert_eq!(runtime.events.dropped_gameplay_events(), 3);
        assert_eq!(runtime.diagnostics.len(), 1);
        let legacy_error = serde_json::from_str(r#"{"entity":null,"file":"script","message":"trap"}"#).unwrap();
        runtime.diagnostics.push(legacy_error);
        assert!(super::super::exposure_trace::check_diagnostics(&runtime, 2, "test")
            .unwrap_err().contains("(script): trap"));

        runtime.events.reset();
        assert_eq!(runtime.events.dropped_gameplay_events(), 0);
        runtime.events.begin(&InputFrame::default());
        for _ in 0..2 {
            runtime.events.gameplay(Event::Signal { channel: 6 });
        }
        runtime.finish_event_budgets();
        assert_eq!(runtime.diagnostics.len(), 3);
    }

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
    fn list_slots_keep_defaults_and_survive_rollback_and_scene_transfer() {
        let (mut events, schema) = user_events(json!({
            "labels": {"type": "list", "item": {"type": "string"}, "max": 3, "default": ["기본"]},
            "score": {"type": "number", "default": 7},
        }));
        assert!(emit(&mut events, &schema, 1, None));
        let keep = events.user.mark();
        events.user.begin(&schema, 0, None).unwrap();
        events.user.resize_list(0, 2, UserValue::empty_entry(&crate::FieldType::String));
        let second = events.user.list_slot(0, 1).unwrap();
        events.user.stage_text(second, "discard");
        assert!(events.user.send(Uuid::nil()).unwrap());
        events.user.rollback(keep);

        events.user.begin(&schema, 0, None).unwrap();
        let fill = UserValue::empty_entry(&crate::FieldType::String);
        events.user.resize_list(0, 3, fill);
        let third = events.user.list_slot(0, 2).unwrap();
        events.user.stage_text(third, "removed");
        events.user.resize_list(0, 1, fill);
        events.user.resize_list(0, 3, fill);
        let first = events.user.list_slot(0, 0).unwrap();
        events.user.stage_text(first, "새 값");
        assert!(events.user.list_slot(0, 3).is_none());
        assert!(events.user.send(Uuid::from_u128(2)).unwrap());
        events.publish_user();
        let mut entered = TickEvents::default();
        entered.prepare_user(schema);
        events.carry_into(&mut entered);
        events.carry_tick_into(&mut entered);
        let [default, grown] = entered.current() else { panic!("expected both events"); };
        assert_eq!(entered.user_event_json(default), Some(("ping", json!({"labels": ["기본"], "score": 7.}))));
        assert_eq!(entered.user_event_json(grown), Some(("ping", json!({"labels": ["새 값", "", ""], "score": 7.}))));
        entered.begin(&InputFrame::default());
        let grown = &entered.dispatch[1];
        let value = entered.user_delivered.value(grown, 0).unwrap();
        let list = entered.user_delivered.list(value).unwrap();
        assert_eq!(entered.user_delivered.text(list[0]), Some("새 값"));
        assert_eq!(entered.user_delivered.text(list[2]), Some(""));
        assert_eq!(entered.user_delivered.value(grown, 1), Some(UserValue::Number(7.)));
    }

    #[test]
    fn list_items_and_text_count_toward_the_shared_tick_budget() {
        let large = vec!["가".repeat(85); usize::from(crate::MAX_LIST_LENGTH)];
        let entry_bytes = large[0].len() + std::mem::size_of::<UserValue>();
        let (mut events, schema) = user_events(json!({
            "labels": {"type": "list", "item": {"type": "string"}, "max": crate::MAX_LIST_LENGTH, "default": large},
        }));
        assert!(emit(&mut events, &schema, 1, None));
        assert_eq!(events.user.bytes_left,
            crate::MAX_USER_PAYLOAD_BYTES_PER_TICK - std::mem::size_of::<UserValue>() - 64 * entry_bytes);
        assert!(!emit(&mut events, &schema, 2, None));
        assert_eq!(events.dropped_user_events(), 1);
        assert_eq!(events.user.payload.values.len(), 65);
        assert_eq!(events.user.payload.text.len(), 64 * 255);
        events.publish_user();
        assert_eq!(events.current().len(), 1);
        assert_eq!(events.user_event_json(&events.current()[0]).unwrap().1["labels"], json!(large));
    }

    #[test]
    fn list_script_imports_deliver_entries_and_invalid_writes_roll_back_the_callback() {
        let mut project = crate::Project::new("List event ABI".into(), "empty").unwrap();
        project.events.insert("ping".into(), serde_json::from_value(json!({"fields": {
            "values": {"type": "list", "item": {"type": "number"}, "max": 2, "default": [1]},
        }})).unwrap());
        let mut actor = crate::Entity::empty("Actor", [0.; 3]);
        actor.script = Some("scripts/actor.rs".into());
        let actor_id = actor.id;
        project.scene.entities.push(actor);
        for bad in ["", "(drop (call $begin (i32.const 0) (i32.const 4) (i64.const 0) (i64.const 0))) (call $resize (i32.const 4) (i32.const 6) (i32.const 3))"] {
            crate::runtime::tests::install_module(&mut project, "scripts/actor.rs", &format!(r#"(module
                (import "mir_v1" "user_event_begin" (func $begin (param i32 i32 i64 i64) (result i32)))
                (import "mir_v1" "user_event_list_resize" (func $resize (param i32 i32 i32)))
                (import "mir_v1" "user_event_list_set_number" (func $set (param i32 i32 i32 f64)))
                (import "mir_v1" "user_event_send" (func $send (result i32)))
                (import "mir_v1" "event_user_list_len" (func $len (param i32 i32 i32) (result i32)))
                (import "mir_v1" "event_user_list_number" (func $number (param i32 i32 i32 i32) (result f64)))
                (import "mir_v1" "move_by" (func $move (param f32 f32 f32)))
                (memory (export "memory") 1)
                (data (i32.const 0) "pingvalues")
                (func (export "mir_start") (param f32 f32 f32 i32 i32)
                    (drop (call $begin (i32.const 0) (i32.const 4) (i64.const 0) (i64.const 0)))
                    (call $resize (i32.const 4) (i32.const 6) (i32.const 2))
                    (call $set (i32.const 4) (i32.const 6) (i32.const 1) (f64.const 5))
                    (drop (call $send))
                    {bad})
                (func (export "mir_event") (param f32 f32 f32 i32) (param $event i32)
                    (if (i32.eq (call $len (local.get $event) (i32.const 4) (i32.const 6)) (i32.const 2))
                        (then (call $move
                            (f32.demote_f64 (call $number (local.get $event) (i32.const 4) (i32.const 6) (i32.const 1)))
                            (f32.const 0) (f32.const 0))))))"#));
            let mut runtime = crate::runtime::Runtime::new(&project).unwrap();
            runtime.step_frame(1. / 60., &InputFrame::default());
            if bad.is_empty() {
                let event = &runtime.events.current()[0];
                assert_eq!(runtime.events.user_event_json(event), Some(("ping", json!({"values": [1., 5.]}))));
                runtime.step_frame(1. / 60., &InputFrame::default());
                assert_eq!(runtime.entity_position_2d(actor_id), Some([5., 0.]));
                assert!(runtime.diagnostics.is_empty());
            } else {
                assert!(runtime.events.current().is_empty());
                assert!(runtime.diagnostics[0].message.contains("declared maximum length"));
            }
        }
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
