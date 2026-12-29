#![no_std]
//! Allocation-free gameplay scripting API for MIR. Use the prelude in a game script.
//!
//! # Callbacks
//!
//! A script defines one or more of these public functions. MIR calls only the ones the
//! script defines.
//!
//! - `on_fixed_update(game: &mut Game)`: an entity script, once per fixed tick.
//! - `on_update(game: &mut Game)`: a system script, once per tick for each matched entity.
//! - `on_start(game: &mut Game)`: once, in the first tick of the scene world (after a
//!   restart or re-entry too). Systems run first in declaration order, then entity scripts
//!   in scene order. A system's `on_start` runs once without a matched entity. A spawned
//!   prefab instance runs it in the tick it enters the world, so it also receives the
//!   events delivered in that tick.
//! - `on_stop(game: &mut Game)`: when the scene world is replaced by a scene change or a
//!   restart. Only game variable and game state writes apply; other commands and user
//!   events are dropped. Stopping Play or quitting the game does not call it. A spawned
//!   instance also runs it when it is despawned, at the start of the next tick while it can
//!   still be read; then every command and user event applies, and spawns and despawns it
//!   requests take effect a tick later.
//! - `on_event(game: &mut Game, event: Event)`: for each user event delivered to the
//!   entity (every user event for a system), the tick after it was sent, and for each
//!   refused spawn ([`EventKind::SpawnRejected`], which names no requester, so every entity
//!   and system), the tick after it was recorded.
//! - `on_collision(game: &mut Game, event: Event)`: for each contact start or end the entity
//!   takes part in (every contact for a system), the tick after it happened. Defining it
//!   turns on contact reports for the entity.
//! - `on_sensor(game: &mut Game, event: Event)`: for each sensor overlap start or end where
//!   the entity is the sensor or the body (every overlap for a system), the tick after it
//!   happened.
//!
//! The event callbacks run before `on_update` and `on_fixed_update` in the same tick.
//! In every step, spawned prefab instances run after the scene's entity scripts, in the
//! order the world reserved them (by prefab, then instance slot, then node). A spawned
//! instance reuses a script instance reserved when the scene loaded: when it reuses one an
//! earlier instance left, its `static` variables, [`Game::set_state`] slots and failure
//! counts start fresh and its random numbers follow from its own entity ID.
//! Each call has its own fuel and command budget. In a script with any of the five
//! lifecycle callbacks or any call newer than the original API, a failing call drops only
//! its own commands and user events and restores the instance's [`Game::set_state`]
//! slots; changes it made to `static` variables stay. Each callback counts
//! its own failures, and a run of failures ends only when that callback succeeds in a tick
//! in which it did not fail. The script is disabled when one callback reaches the project's
//! consecutive failure limit (3 by default). Other scripts are disabled by their first
//! failure.

use core::sync::atomic::{AtomicU32, Ordering::Relaxed};

/// Common types for entity and system scripts.
pub mod prelude {
    pub use crate::{
        AssetId, ContactInfo, Easing, EntityId, Event, EventKind, Game, PrefabId, Query, QueryHit,
        MAX_OVERLAPS, QueryShape, SceneHandle, Spawn, SpawnRejection, StateAddress, StateValue, Text, TouchPhase,
        TouchPoint, Tween, TweenProperty, UserEvent,
    };
}

/// A stable scene entity UUID. Compare it with an event target or button ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntityId(pub u128);

/// Shape used for a physics v2 overlap or translation through the world.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum QueryShape {
    /// A circle centred on the query point.
    Circle {
        /// World-space radius.
        radius: f32,
    },
    /// A box with a fixed orientation throughout the sweep.
    Box {
        /// Half the width and height in world units.
        half_extents: [f32; 2],
        /// Counterclockwise angle in degrees.
        angle: f32,
    },
}

impl QueryShape {
    fn parameters(self) -> (u32, f32, f32, f32) {
        match self {
            Self::Circle { radius } => (0, radius, 0., 0.),
            Self::Box { half_extents: [x, y], angle } => (1, x, y, angle),
        }
    }
}

/// Maximum number of distinct contacts in one overlap query.
pub const MAX_OVERLAPS: usize = 32;

/// A solid collider hit by a physics v2 query.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct QueryHit {
    /// The body, or `None` for a tile. A miss returns no `QueryHit` at all.
    pub entity: Option<EntityId>,
    /// World-space hit position on the target.
    pub point: [f32; 2],
    /// Outward world normal. May be zero when a ray starts inside the target.
    pub normal: [f32; 2],
    /// Fraction of the segment travelled, zero for an initial overlap.
    pub fraction: f32,
}

impl QueryHit {
    // Decode explicit Wasm words so the wire format is independent of Rust
    // field order and the alignment of a u128 on either side of the VM.
    fn read(query: impl FnOnce(*mut u32) -> i32) -> Option<Self> {
        let mut words = [0u32; 9];
        if query(words.as_mut_ptr()) == 0 {
            return None;
        }
        Some(Self::decode(words))
    }

    fn decode(words: [u32; 9]) -> Self {
        let [a, b, c, d, px, py, nx, ny, fraction] = words;
        Self {
            entity: optional_id(u64::from(a) | u64::from(b) << 32, u64::from(c) | u64::from(d) << 32),
            point: [px, py].map(f32::from_bits),
            normal: [nx, ny].map(f32::from_bits),
            fraction: f32::from_bits(fraction),
        }
    }
}

/// World-space collision data for [`Event::contact`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContactInfo {
    /// Contact point in world units.
    pub point: [f32; 2],
    /// Unit normal from the first body in [`Event::collision_bodies`] to the second.
    pub normal: [f32; 2],
    /// Magnitude of the normal impulse. A contact without a solver impulse has zero.
    pub impulse: f32,
}

/// UUID of a prefab that can spawn at runtime, one whose `max_instances` is above 0.
/// [`Game::prefab`] finds it by name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PrefabId(pub u128);

/// UUID of a project texture held by a component `asset` field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AssetId(pub u128);

/// Stable table, row and field keys for structured game state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StateAddress {
    /// UUID of the table declared in the project.
    pub table: EntityId,
    /// Nonzero UUID of the record within that table.
    pub row: EntityId,
    /// UUID of the table's field.
    pub field: EntityId,
}

/// A cell in a game state record.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum StateValue {
    /// Finite number in the range from −1,000,000,000 to 1,000,000,000.
    Number(f64),
    /// Signed 32-bit integer.
    Integer(i32),
    /// Boolean flag.
    Boolean(bool),
    /// UUID reference. A zero UUID represents an empty reference.
    Reference(EntityId),
}

/// Phase of a contact in the current fixed tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TouchPhase {
    /// First sample of a new contact.
    Start,
    /// Continued contact, including a stationary finger.
    Move,
    /// Final sample of a released contact.
    End,
    /// The device lost the contact.
    Cancel,
    /// Press and release both happened between two ticks.
    Tap,
}

/// A single touch sample returned by [`Game::touch`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TouchPoint {
    /// Stable identifier for the lifetime of this contact.
    pub id: u64,
    /// Normalized viewport coordinates, with the origin at the top left.
    pub position: [f32; 2],
    /// Phase in this tick.
    pub phase: TouchPhase,
}

impl TouchPoint {
    fn decode(bytes: &[u8; 20]) -> Option<Self> {
        let phase = match u32::from_le_bytes(bytes[16..].try_into().ok()?) {
            0 => TouchPhase::Start,
            1 => TouchPhase::Move,
            2 => TouchPhase::End,
            3 => TouchPhase::Cancel,
            4 => TouchPhase::Tap,
            _ => return None,
        };
        Some(Self {
            id: u64::from_le_bytes(bytes[..8].try_into().ok()?),
            position: [
                f32::from_le_bytes(bytes[8..12].try_into().ok()?),
                f32::from_le_bytes(bytes[12..16].try_into().ok()?),
            ],
            phase,
        })
    }
}

/// Owned UTF-8 text. Component and event strings hold up to 4096 bytes by default.
/// [`Game::input_text`] uses a 64-byte buffer for one tick of committed text.
pub struct Text<const N: usize = 4096> {
    bytes: [u8; N],
    len: usize,
}

impl<const N: usize> Text<N> {
    /// Return the UTF-8 contents as a borrowed string slice.
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.len]).expect("MIR provides validated UTF-8")
    }
}

mod host {
    #[cfg_attr(target_arch = "wasm32", link(wasm_import_module = "mir_v1"))]
    unsafe extern "C" {
        pub fn move_by(x: f32, y: f32, z: f32);
        pub fn set_velocity(x: f32, y: f32);
        pub fn action(p: *const u8, n: usize) -> i32;
        pub fn state(slot: usize) -> f64;
        pub fn set_state(slot: usize, value: f64);
        pub fn entity_part(kind: i32, half: i32) -> u64;
        pub fn event_count() -> usize;
        pub fn event_kind(index: usize) -> i32;
        pub fn event_action(index: usize, p: *const u8, n: usize) -> i32;
        pub fn event_part(index: usize, kind: i32, half: i32) -> u64;
        pub fn event_signal(index: usize) -> i32;
        pub fn user_event_begin(p: *const u8, n: usize, target_lo: u64, target_hi: u64) -> i32;
        pub fn user_event_number(f: *const u8, m: usize, value: f64);
        pub fn user_event_boolean(f: *const u8, m: usize, value: i32);
        pub fn user_event_vec2(f: *const u8, m: usize, x: f64, y: f64);
        pub fn user_event_color(f: *const u8, m: usize, r: f32, g: f32, b: f32, a: f32);
        pub fn user_event_id(f: *const u8, m: usize, lo: u64, hi: u64);
        pub fn user_event_text(f: *const u8, m: usize, p: *const u8, len: usize);
        pub fn user_event_list_resize(f: *const u8, m: usize, len: u32);
        pub fn user_event_list_set_number(f: *const u8, m: usize, k: u32, value: f64);
        pub fn user_event_list_set_boolean(f: *const u8, m: usize, k: u32, value: i32);
        pub fn user_event_list_set_id(f: *const u8, m: usize, k: u32, kind: u32, lo: u64, hi: u64);
        pub fn user_event_list_set_text(f: *const u8, m: usize, k: u32, p: *const u8, len: usize);
        pub fn user_event_send() -> i32;
        pub fn event_user_is(index: usize, p: *const u8, n: usize) -> i32;
        pub fn event_user_number(index: usize, f: *const u8, m: usize) -> f64;
        pub fn event_user_boolean(index: usize, f: *const u8, m: usize) -> i32;
        pub fn event_user_number_at(index: usize, f: *const u8, m: usize, kind: u32, k: u32)
        -> f64;
        pub fn event_user_id_part(
            index: usize,
            f: *const u8,
            m: usize,
            kind: u32,
            half: i32,
        ) -> u64;
        pub fn event_user_text(
            index: usize,
            f: *const u8,
            m: usize,
            out: *mut u8,
            cap: usize,
        ) -> i32;
        pub fn event_user_party_part(index: usize, which: i32, half: i32) -> u64;
        pub fn event_user_list_len(index: usize, f: *const u8, m: usize) -> i32;
        pub fn event_user_list_number(index: usize, f: *const u8, m: usize, k: u32) -> f64;
        pub fn event_user_list_boolean(index: usize, f: *const u8, m: usize, k: u32) -> i32;
        pub fn event_user_list_id_part(index: usize, f: *const u8, m: usize, k: u32, kind: u32, half: i32) -> u64;
        pub fn event_user_list_text(index: usize, f: *const u8, m: usize, k: u32, out: *mut u8, cap: usize) -> i32;
        pub fn game_position(lo: u64, hi: u64, axis: u32) -> f32;
        pub fn game_find(x: f32, y: f32, radius: f32, mask: u32);
        pub fn game_find_component(x: f32, y: f32, radius: f32, mask: u32, name: *const u8, len: usize);
        pub fn game_raycast(x: f32, y: f32, to_x: f32, to_y: f32, mask: u32) -> f32;
        pub fn game_variable(lo: u64, hi: u64) -> f64;
        pub fn game_set_variable(lo: u64, hi: u64, value: f64);
        pub fn game_add_variable(lo: u64, hi: u64, delta: f64);
        pub fn game_spawn(lo: u64, hi: u64, offset_x: f32, offset_y: f32, vx: f32, vy: f32);
        pub fn game_despawn(lo: u64, hi: u64);
        pub fn game_enter_scene(lo: u64, hi: u64);
        pub fn game_emit_signal(channel: u32);
        pub fn game_read_record(tl: u64, th: u64, rl: u64, rh: u64, fl: u64, fh: u64) -> u32;
        pub fn game_record_part(part: u32) -> u64;
        pub fn game_edit_row(tl: u64, th: u64, rl: u64, rh: u64, insert: u32);
        pub fn game_write_record(tl: u64, th: u64, rl: u64, rh: u64, fl: u64, fh: u64, kind: u32, lo: u64, hi: u64);
        pub fn has_component(p: *const u8, len: usize) -> i32;
        pub fn add_component(p: *const u8, len: usize);
        pub fn remove_component(p: *const u8, len: usize);
        pub fn number(c: *const u8, n: usize, f: *const u8, m: usize) -> f64;
        pub fn set_number(c: *const u8, n: usize, f: *const u8, m: usize, value: f64);
        pub fn boolean(c: *const u8, n: usize, f: *const u8, m: usize) -> i32;
        pub fn set_boolean(c: *const u8, n: usize, f: *const u8, m: usize, value: i32);
        pub fn read_text(
            c: *const u8,
            n: usize,
            f: *const u8,
            m: usize,
            out: *mut u8,
            cap: usize,
        ) -> i32;
        pub fn set_text(c: *const u8, n: usize, f: *const u8, m: usize, p: *const u8, len: usize);
        pub fn len(c: *const u8, n: usize, f: *const u8, m: usize) -> i32;
        pub fn set_len(c: *const u8, n: usize, f: *const u8, m: usize, len: u32);
        pub fn number_at(c: *const u8, n: usize, f: *const u8, m: usize, i: u32) -> f64;
        pub fn set_number_at(c: *const u8, n: usize, f: *const u8, m: usize, i: u32, value: f64);
        pub fn boolean_at(c: *const u8, n: usize, f: *const u8, m: usize, i: u32) -> i32;
        pub fn set_boolean_at(c: *const u8, n: usize, f: *const u8, m: usize, i: u32, value: i32);
        pub fn read_text_at(
            c: *const u8,
            n: usize,
            f: *const u8,
            m: usize,
            i: u32,
            out: *mut u8,
            cap: usize,
        ) -> i32;
        pub fn set_text_at(
            c: *const u8,
            n: usize,
            f: *const u8,
            m: usize,
            i: u32,
            p: *const u8,
            len: usize,
        );
        pub fn component_id_part(
            c: *const u8,
            n: usize,
            f: *const u8,
            m: usize,
            i: i32,
            half: i32,
        ) -> u64;
        pub fn set_component_id(
            c: *const u8,
            n: usize,
            f: *const u8,
            m: usize,
            i: i32,
            lo: u64,
            hi: u64,
        );
    }
}

mod host_v2 {
    #[cfg_attr(target_arch = "wasm32", link(wasm_import_module = "mir_v2"))]
    unsafe extern "C" {
        pub fn input_action(p: *const u8, n: usize, kind: u32) -> f32;
        pub fn input_pointer(field: u32) -> f32;
        pub fn input_pad(slot: u32, field: u32) -> f32;
        pub fn input_touch(slot: u32, out: *mut u8) -> i32;
        pub fn input_touch_world(slot: u32, out: *mut f32) -> i32;
        pub fn input_text(out: *mut u8, capacity: usize) -> i32;
        pub fn position(lo: u64, hi: u64, axis: u32) -> f32;
        pub fn rotation(lo: u64, hi: u64, component: u32) -> f32;
        pub fn scale(lo: u64, hi: u64, axis: u32) -> f32;
        pub fn set_position(lo: u64, hi: u64, x: f32, y: f32, z: f32);
        pub fn teleport_kinematic(lo: u64, hi: u64, x: f32, y: f32, z: f32);
        pub fn apply_force(lo: u64, hi: u64, x: f32, y: f32);
        pub fn apply_impulse(lo: u64, hi: u64, x: f32, y: f32);
        pub fn raycast_hit(x: f32, y: f32, tx: f32, ty: f32, mask: u32, out: *mut u32) -> i32;
        pub fn shape_cast(
            kind: u32, sx: f32, sy: f32, angle: f32, x: f32, y: f32, tx: f32, ty: f32,
            mask: u32, out: *mut u32,
        ) -> i32;
        pub fn overlap_shape(
            kind: u32, sx: f32, sy: f32, angle: f32, x: f32, y: f32, mask: u32, out: *mut u32,
        ) -> i32;
        pub fn overlap_shape_into(
            kind: u32, sx: f32, sy: f32, angle: f32, x: f32, y: f32, mask: u32,
            out: *mut u32, capacity: u32,
        ) -> i32;
        pub fn event_contact(index: usize, out: *mut f32) -> i32;
        pub fn set_rotation(lo: u64, hi: u64, x: f32, y: f32, z: f32, w: f32);
        pub fn set_scale(lo: u64, hi: u64, x: f32, y: f32, z: f32);
        pub fn query_begin(p: *const u8, n: usize) -> i32;
        pub fn query_entity(index: u32, half: i32) -> u64;
        pub fn has_field(lo: u64, hi: u64, c: *const u8, n: usize, f: *const u8, m: usize) -> i32;
        pub fn field_text(
            lo: u64,
            hi: u64,
            c: *const u8,
            n: usize,
            f: *const u8,
            m: usize,
            index: i32,
            out: *mut u8,
            cap: usize,
        ) -> i32;
        pub fn field_reference_part(
            lo: u64,
            hi: u64,
            c: *const u8,
            n: usize,
            f: *const u8,
            m: usize,
            index: i32,
            texture: i32,
            half: i32,
        ) -> u64;
        pub fn field_list_len(
            lo: u64,
            hi: u64,
            c: *const u8,
            n: usize,
            f: *const u8,
            m: usize,
        ) -> i32;
        pub fn field_list_number(
            lo: u64,
            hi: u64,
            c: *const u8,
            n: usize,
            f: *const u8,
            m: usize,
            index: u32,
        ) -> f64;
        pub fn field_list_boolean(
            lo: u64,
            hi: u64,
            c: *const u8,
            n: usize,
            f: *const u8,
            m: usize,
            index: u32,
        ) -> i32;
        pub fn set_field_text(
            lo: u64,
            hi: u64,
            c: *const u8,
            n: usize,
            f: *const u8,
            m: usize,
            index: i32,
            value: *const u8,
            len: usize,
        );
        pub fn set_field_entity(
            lo: u64,
            hi: u64,
            c: *const u8,
            n: usize,
            f: *const u8,
            m: usize,
            index: i32,
            value_lo: u64,
            value_hi: u64,
        );
        pub fn set_field_texture(
            lo: u64,
            hi: u64,
            c: *const u8,
            n: usize,
            f: *const u8,
            m: usize,
            index: i32,
            value_lo: u64,
            value_hi: u64,
        );
        pub fn set_field_list_len(
            lo: u64,
            hi: u64,
            c: *const u8,
            n: usize,
            f: *const u8,
            m: usize,
            len: u32,
        );
        pub fn set_field_list_number(
            lo: u64,
            hi: u64,
            c: *const u8,
            n: usize,
            f: *const u8,
            m: usize,
            index: u32,
            value: f64,
        );
        pub fn set_field_list_boolean(
            lo: u64,
            hi: u64,
            c: *const u8,
            n: usize,
            f: *const u8,
            m: usize,
            index: u32,
            value: i32,
        );
        pub fn field_number(
            lo: u64,
            hi: u64,
            c: *const u8,
            n: usize,
            f: *const u8,
            m: usize,
        ) -> f64;
        pub fn field_boolean(
            lo: u64,
            hi: u64,
            c: *const u8,
            n: usize,
            f: *const u8,
            m: usize,
        ) -> i32;
        pub fn field_vec2(
            lo: u64,
            hi: u64,
            c: *const u8,
            n: usize,
            f: *const u8,
            m: usize,
            axis: u32,
        ) -> f64;
        pub fn field_color(
            lo: u64,
            hi: u64,
            c: *const u8,
            n: usize,
            f: *const u8,
            m: usize,
            channel: u32,
        ) -> f64;
        pub fn set_field_number(
            lo: u64,
            hi: u64,
            c: *const u8,
            n: usize,
            f: *const u8,
            m: usize,
            v: f64,
        );
        pub fn set_field_boolean(
            lo: u64,
            hi: u64,
            c: *const u8,
            n: usize,
            f: *const u8,
            m: usize,
            v: i32,
        );
        pub fn set_field_vec2(
            lo: u64,
            hi: u64,
            c: *const u8,
            n: usize,
            f: *const u8,
            m: usize,
            x: f64,
            y: f64,
        );
        pub fn set_field_color(
            lo: u64,
            hi: u64,
            c: *const u8,
            n: usize,
            f: *const u8,
            m: usize,
            r: f64,
            g: f64,
            b: f64,
            a: f64,
        );
        pub fn set_visible(lo: u64, hi: u64, visible: i32);
        pub fn tick() -> i64;
        pub fn scene_time() -> f32;
        pub fn random_u32() -> i32;
        pub fn set_animation_state(lo: u64, hi: u64, p: *const u8, n: usize) -> i32;
        pub fn animation_state_is(lo: u64, hi: u64, p: *const u8, n: usize) -> i32;
        pub fn set_tint(lo: u64, hi: u64, r: f32, g: f32, b: f32, a: f32);
        pub fn tint(lo: u64, hi: u64, channel: u32) -> f32;
        pub fn set_ui_text(lo: u64, hi: u64, p: *const u8, n: usize) -> i32;
        pub fn clear_ui_text(lo: u64, hi: u64);
        pub fn camera_follow(lo: u64, hi: u64);
        pub fn camera_zoom(zoom: f32);
        pub fn camera_set_effects(lo: u64, hi: u64, exposure_ev: f32, red: f32, green: f32, blue: f32, blur_radius: u32);
        pub fn play_sound(lo: u64, hi: u64, gain: f32) -> i32;
        pub fn rumble(slot: u32, strong: f32, weak: f32, duration_ms: u32) -> i32;
        pub fn prefab(p: *const u8, n: usize, half: i32) -> u64;
        pub fn spawn(lo: u64, hi: u64, x: f32, y: f32, rotation: f32, vx: f32, vy: f32) -> i32;
        pub fn spawned(half: i32) -> u64;
        pub fn despawn(lo: u64, hi: u64) -> i32;
        pub fn set_parent(lo: u64, hi: u64, parent_lo: u64, parent_hi: u64);
        pub fn parent(lo: u64, hi: u64, half: i32) -> u64;
        pub fn event_spawn_rejected_reason(index: usize) -> i32;
        pub fn time_scale() -> f32;
        pub fn set_time_scale(scale: f32) -> i32;
        pub fn timer_start(p: *const u8, n: usize, lo: u64, hi: u64, ticks: u32) -> i32;
        pub fn timer_cancel(p: *const u8, n: usize, lo: u64, hi: u64) -> i32;
        pub fn timer_remaining(p: *const u8, n: usize, lo: u64, hi: u64) -> i64;
        pub fn tween_begin(lo: u64, hi: u64, property: u32, ticks: u32, easing: u32, flags: u32);
        pub fn tween_field(c: *const u8, n: usize, f: *const u8, m: usize);
        pub fn tween_from(x: f32, y: f32, z: f32, w: f32);
        pub fn tween_to(x: f32, y: f32, z: f32, w: f32);
        pub fn tween_commit() -> i32;
        pub fn tween_stop(
            lo: u64,
            hi: u64,
            property: u32,
            c: *const u8,
            n: usize,
            f: *const u8,
            m: usize,
        ) -> i32;
        pub fn scene_load(lo: u64, hi: u64) -> i64;
        pub fn scene_unload(handle: i64) -> i32;
        pub fn scene_loaded(lo: u64, hi: u64) -> i64;
        pub fn game_paused() -> i32;
        pub fn set_game_paused(paused: i32) -> i32;
        pub fn entity_persistent(lo: u64, hi: u64) -> i32;
    }
}

/// The current callback's input, entity, and staged changes. MIR owns the simulation.
pub struct Game {
    x: f32,
    y: f32,
    dt: f32,
    flags: i32,
}

impl Game {
    /// Read a cell at the start of the current tick.
    pub fn read_record(&self, address: StateAddress) -> Option<StateValue> {
        let (tl, th) = id_halves(address.table);
        let (rl, rh) = id_halves(address.row);
        let (fl, fh) = id_halves(address.field);
        unsafe {
            match host::game_read_record(tl, th, rl, rh, fl, fh) {
                1 => Some(StateValue::Number(f64::from_bits(host::game_record_part(0)))),
                2 => Some(StateValue::Integer(host::game_record_part(0) as i32)),
                3 => Some(StateValue::Boolean(host::game_record_part(0) != 0)),
                4 => Some(StateValue::Reference(EntityId(join_id(host::game_record_part(0), host::game_record_part(1))))),
                _ => None,
            }
        }
    }

    /// Queue a typed write to an occupied record.
    pub fn write_record(&mut self, address: StateAddress, value: StateValue) {
        let (tl, th) = id_halves(address.table);
        let (rl, rh) = id_halves(address.row);
        let (fl, fh) = id_halves(address.field);
        let (kind, lo, hi) = match value {
            StateValue::Number(v) => (1, v.to_bits(), 0),
            StateValue::Integer(v) => (2, v as u64, 0),
            StateValue::Boolean(v) => (3, u64::from(v), 0),
            StateValue::Reference(v) => { let (lo, hi) = id_halves(v); (4, lo, hi) }
        };
        unsafe { host::game_write_record(tl, th, rl, rh, fl, fh, kind, lo, hi) }
    }

    /// Queue insertion of a keyed record with the table's default values.
    pub fn insert_record(&mut self, table: EntityId, row: EntityId) {
        let (tl, th) = id_halves(table);
        let (rl, rh) = id_halves(row);
        unsafe { host::game_edit_row(tl, th, rl, rh, 1) }
    }

    /// Queue removal of a keyed record and release its slot.
    pub fn remove_record(&mut self, table: EntityId, row: EntityId) {
        let (tl, th) = id_halves(table);
        let (rl, rh) = id_halves(row);
        unsafe { host::game_edit_row(tl, th, rl, rh, 0) }
    }

    /// Read an entity's world position as of the start of this simulation tick.
    pub fn position(&self, entity: EntityId) -> Option<[f32; 2]> {
        let (low, high) = id_halves(entity);
        let x = unsafe { host::game_position(low, high, 0) };
        x.is_finite().then(|| [x, unsafe { host::game_position(low, high, 1) }])
    }

    /// Find the closest entity on any requested layer within a radius.
    pub fn find(&self, center: [f32; 2], radius: f32, layer_mask: u32) -> Option<EntityId> {
        unsafe {
            host::game_find(center[0], center[1], radius, layer_mask);
            optional_id(host::entity_part(2, 0), host::entity_part(2, 1))
        }
    }

    /// Find the closest entity with the named authored or composition component or tag.
    /// Component membership is read at the start of the simulation tick.
    pub fn find_with_component(&self, component: &str, center: [f32; 2], radius: f32, layer_mask: u32) -> Option<EntityId> {
        if component.len() > 64 {
            return None;
        }
        unsafe {
            host::game_find_component(center[0], center[1], radius, layer_mask, component.as_ptr(), component.len());
            optional_id(host::entity_part(2, 0), host::entity_part(2, 1))
        }
    }

    /// Return the fraction at the first solid hit. Uses bounds in v1 and collider
    /// geometry in v2. For the body, point and normal use [`Self::raycast_hit`].
    pub fn raycast(&self, from: [f32; 2], to: [f32; 2], layer_mask: u32) -> Option<f32> {
        let hit = unsafe { host::game_raycast(from[0], from[1], to[0], to[1], layer_mask) };
        hit.is_finite().then_some(hit)
    }

    /// Cast a segment against physics v2 colliders at the start of this tick.
    /// Excludes the calling entity, sensors and open doors. A mask bit selects
    /// its layer. Returns `None` on a miss, invalid inputs or physics v1.
    pub fn raycast_hit(&self, from: [f32; 2], to: [f32; 2], layer_mask: u32) -> Option<QueryHit> {
        QueryHit::read(|out| unsafe {
            host_v2::raycast_hit(from[0], from[1], to[0], to[1], layer_mask, out)
        })
    }

    /// Sweep a circle or box from one centre to another. The same filters
    /// as [`Self::raycast_hit`] apply. A starting overlap has fraction zero.
    pub fn shape_cast(
        &self, shape: QueryShape, from: [f32; 2], to: [f32; 2], layer_mask: u32,
    ) -> Option<QueryHit> {
        let (kind, sx, sy, angle) = shape.parameters();
        QueryHit::read(|out| unsafe {
            host_v2::shape_cast(kind, sx, sy, angle, from[0], from[1], to[0], to[1], layer_mask, out)
        })
    }

    /// Return the first solid collider overlapping this shape. The same
    /// filters and version requirements as [`Self::raycast_hit`] apply.
    pub fn overlap_shape(
        &self, shape: QueryShape, center: [f32; 2], layer_mask: u32,
    ) -> Option<QueryHit> {
        let (kind, sx, sy, angle) = shape.parameters();
        QueryHit::read(|out| unsafe {
            host_v2::overlap_shape(kind, sx, sy, angle, center[0], center[1], layer_mask, out)
        })
    }

    /// Write distinct solid overlaps in slot order with tiles grouped last.
    /// Returns (written, truncated). Up to [MAX_OVERLAPS] entries are written.
    pub fn overlap_shape_into(
        &self, shape: QueryShape, center: [f32; 2], layer_mask: u32, output: &mut [QueryHit],
    ) -> (usize, bool) {
        let (kind, sx, sy, angle) = shape.parameters();
        let capacity = output.len().min(MAX_OVERLAPS);
        let mut words = [[0u32; 9]; MAX_OVERLAPS];
        let result = unsafe {
            host_v2::overlap_shape_into(kind, sx, sy, angle, center[0], center[1],
                layer_mask, words.as_mut_ptr().cast(), capacity as u32)
        };
        let count = (result as usize & 255).min(capacity);
        for (dst, src) in output[..count].iter_mut().zip(words.iter()) {
            *dst = QueryHit::decode(*src);
        }
        (count, result & 256 != 0)
    }

    /// Read a declared game variable. Values carry between scenes.
    pub fn variable(&self, variable: EntityId) -> Option<f64> {
        let (low, high) = id_halves(variable);
        let value = unsafe { host::game_variable(low, high) };
        value.is_finite().then_some(value)
    }

    /// Queue a write to a declared game variable.
    pub fn set_variable(&mut self, variable: EntityId, value: f64) {
        let (low, high) = id_halves(variable);
        unsafe { host::game_set_variable(low, high, value) }
    }

    /// Add to the variable when queued commands commit, so multiple callbacks can contribute in a tick.
    pub fn add_variable(&mut self, variable: EntityId, delta: f64) {
        let (low, high) = id_halves(variable);
        unsafe { host::game_add_variable(low, high, delta) }
    }

    /// Request a sprite from a declared pool, using the prototype's position plus the offset.
    pub fn spawn(&mut self, prototype: EntityId, offset: [f32; 2], velocity: [f32; 2]) {
        let (low, high) = id_halves(prototype);
        unsafe { host::game_spawn(low, high, offset[0], offset[1], velocity[0], velocity[1]) }
    }

    /// Release a live pooled sprite. Authored scene entities are unaffected.
    pub fn despawn(&mut self, entity: EntityId) {
        let (low, high) = id_halves(entity);
        unsafe { host::game_despawn(low, high) }
    }

    /// Request a scene change at the next simulation boundary.
    pub fn enter_scene(&mut self, scene: EntityId) {
        let (low, high) = id_halves(scene);
        unsafe { host::game_enter_scene(low, high) }
    }

    /// Send an event on the specified game channel, visible to listeners next tick.
    pub fn emit_signal(&mut self, channel: u16) {
        unsafe { host::game_emit_signal(u32::from(channel)) }
    }

    /// Start a broadcast of the user event `event`, declared in the project's `events`.
    /// Fields keep their declared defaults until set; [`UserEvent::send`] queues it, and
    /// listeners receive it on the next tick. An undeclared name rejects the callback.
    ///
    /// ```no_run
    /// use mir_script::prelude::*;
    ///
    /// fn on_update(game: &mut Game) {
    ///     let queued = game
    ///         .emit("door_bell")
    ///         .number("volume", 0.5)
    ///         .text("room", "hall")
    ///         .send();
    ///     if !queued {
    ///         // This tick's user event budget is full.
    ///     }
    /// }
    /// ```
    pub fn emit(&mut self, event: &str) -> UserEvent<'_> {
        unsafe { host::user_event_begin(event.as_ptr(), event.len(), 0, 0) };
        UserEvent {
            _game: core::marker::PhantomData,
        }
    }

    /// Start the user event `event` addressed to `target`. Only `target` and listeners
    /// without a target filter receive it. Otherwise it behaves like [`Game::emit`].
    pub fn emit_to(&mut self, event: &str, target: EntityId) -> UserEvent<'_> {
        let (low, high) = id_halves(target);
        unsafe { host::user_event_begin(event.as_ptr(), event.len(), low, high) };
        UserEvent {
            _game: core::marker::PhantomData,
        }
    }
    /// Elapsed game time in seconds for this step: the fixed step times the time scale (see
    /// [`Game::time_scale`]), so 0 while the game is paused.
    pub fn dt(&self) -> f32 {
        self.dt
    }

    /// Horizontal movement input from -1 (left) to 1 (right).
    pub fn move_x(&self) -> f32 {
        self.x
    }

    /// Vertical movement input from -1 (down) to 1 (up).
    pub fn move_y(&self) -> f32 {
        self.y
    }

    /// Whether the jump action is held during this step.
    pub fn jump(&self) -> bool {
        self.flags & 1 != 0
    }

    /// Whether the dash action is held during this step.
    pub fn dash(&self) -> bool {
        self.flags & 2 != 0
    }

    /// Whether the current entity's UI button was clicked during this step.
    pub fn clicked(&self) -> bool {
        self.flags & 4 != 0
    }

    /// Return the UUID of the entity this callback is processing.
    pub fn entity(&self) -> EntityId {
        EntityId(join_id(unsafe { host::entity_part(0, 0) }, unsafe {
            host::entity_part(0, 1)
        }))
    }

    /// Return the clicked UI button's UUID, or `None` if no button was clicked this step.
    pub fn clicked_button(&self) -> Option<EntityId> {
        optional_id(unsafe { host::entity_part(1, 0) }, unsafe {
            host::entity_part(1, 1)
        })
    }

    /// Check whether `name` is held in this step. Names match the project's bindings exactly.
    /// Unrecognized names return `false`.
    pub fn action(&self, name: &str) -> bool {
        match name {
            "left" => self.x < 0.,
            "right" => self.x > 0.,
            "up" => self.y > 0.,
            "down" => self.y < 0.,
            "jump" => self.jump(),
            "dash" => self.dash(),
            _ => unsafe { host::action(name.as_ptr(), name.len()) != 0 },
        }
    }

    /// Value of a built-in or project action in `-1..=1`. A digital press has
    /// strength 1. Unknown names return 0.
    pub fn axis(&self, name: &str) -> f32 {
        unsafe { host_v2::input_action(name.as_ptr(), name.len(), 0) }
    }

    /// Whether the action changed from released to held in this tick.
    /// Each callback in the tick can observe the same press.
    ///
    /// ```
    /// use mir_script::prelude::*;
    /// pub fn on_fixed_update(game: &mut Game) {
    ///     if game.pressed("jump") {
    ///         game.set_state(0, game.tick() as f64);
    ///     }
    /// }
    /// ```
    pub fn pressed(&self, name: &str) -> bool {
        unsafe { host_v2::input_action(name.as_ptr(), name.len(), 1) != 0. }
    }

    /// Whether the action changed from held to released in this tick.
    pub fn released(&self, name: &str) -> bool {
        unsafe { host_v2::input_action(name.as_ptr(), name.len(), 2) != 0. }
    }

    /// Normalized pointer position in the viewport from top left `[0, 0]`
    /// to bottom right `[1, 1]`, or `None` if the pointer is outside or absent.
    pub fn pointer(&self) -> Option<[f32; 2]> {
        Self::pointer_pair(0)
    }

    /// Pointer projected through the 2D camera at the start of this tick.
    /// Returns `None` without a pointer or a 2D projection.
    pub fn pointer_world(&self) -> Option<[f32; 2]> {
        Self::pointer_pair(2)
    }

    fn pointer_pair(first: u32) -> Option<[f32; 2]> {
        let x = unsafe { host_v2::input_pointer(first) };
        let y = unsafe { host_v2::input_pointer(first + 1) };
        (x.is_finite() && y.is_finite()).then_some([x, y])
    }

    /// Horizontal and vertical wheel movement in lines accumulated for this tick.
    pub fn wheel(&self) -> [f32; 2] {
        unsafe { [host_v2::input_pointer(4), host_v2::input_pointer(5)] }
    }

    /// Whether a mouse button is held. Indices 0 through 4 are left, right,
    /// middle, back and forward. Other indices return `false`.
    pub fn mouse_button(&self, button: usize) -> bool {
        Self::mouse_state(button, 6)
    }

    /// Rising edge of a [mouse button](Self::mouse_button) in this tick.
    pub fn mouse_pressed(&self, button: usize) -> bool {
        Self::mouse_state(button, 11)
    }

    /// Falling edge of a [mouse button](Self::mouse_button) in this tick.
    pub fn mouse_released(&self, button: usize) -> bool {
        Self::mouse_state(button, 16)
    }

    fn mouse_state(button: usize, base: u32) -> bool {
        button < 5 && unsafe { host_v2::input_pointer(base + button as u32) != 0. }
    }

    /// Whether a pad occupies this slot (0 through 3). Disconnecting one pad
    /// leaves all other players in their original slots.
    pub fn pad_connected(&self, slot: usize) -> bool {
        slot < 4 && unsafe { host_v2::input_pad(slot as u32, 0) != 0. }
    }

    /// Signed stick position in `-1..=1` before binding deadzones. Axes 0 through 3
    /// are left X, left Y, right X and right Y. Right and up are positive.
    /// A missing pad or invalid index returns 0.
    pub fn pad_axis(&self, slot: usize, axis: usize) -> f32 {
        if slot >= 4 || axis >= 4 {
            return 0.;
        }
        unsafe { host_v2::input_pad(slot as u32, 1 + axis as u32) }
    }

    /// Whether the pad holds a button in W3C standard order. Buttons 0 through 3
    /// are south, east, west and north. The triggers are 6 and 7.
    /// Invalid slots and buttons outside 0 through 16 return `false`.
    pub fn pad_button(&self, slot: usize, button: usize) -> bool {
        Self::pad_state(slot, button, 5)
    }

    /// Rising edge of a [pad button](Self::pad_button) in this tick.
    pub fn pad_pressed(&self, slot: usize, button: usize) -> bool {
        Self::pad_state(slot, button, 22)
    }

    /// Falling edge of a [pad button](Self::pad_button) in this tick.
    pub fn pad_released(&self, slot: usize, button: usize) -> bool {
        Self::pad_state(slot, button, 39)
    }

    fn pad_state(slot: usize, button: usize, base: u32) -> bool {
        slot < 4
            && button < 17
            && unsafe { host_v2::input_pad(slot as u32, base + button as u32) != 0. }
    }

    /// Read a contact in slot 0 through 7. Empty or invalid slots return `None`.
    /// Check all eight slots when iterating, since a lower slot can be vacant.
    ///
    /// ```
    /// use mir_script::prelude::*;
    /// pub fn on_fixed_update(game: &mut Game) {
    ///     for slot in 0..8 {
    ///         if let Some(point) = game.touch(slot).filter(|p| p.phase == TouchPhase::Tap) {
    ///             game.set_state(0, f64::from(point.position[0]));
    ///             game.set_state(1, f64::from(point.position[1]));
    ///             break;
    ///         }
    ///     }
    /// }
    /// ```
    pub fn touch(&self, slot: usize) -> Option<TouchPoint> {
        let mut bytes = [0; 20];
        if slot >= 8 || unsafe { host_v2::input_touch(slot as u32, bytes.as_mut_ptr()) } != 1 {
            return None;
        }
        TouchPoint::decode(&bytes)
    }

    /// Project a touch through the topmost 2D camera at tick start. Returns None
    /// for vacant or invalid slots, clipped regions and letterbox bars. End,
    /// Cancel and Tap positions are available only on their sample tick.
    pub fn touch_world(&self, slot: usize) -> Option<[f32; 2]> {
        let mut point = [0.; 2];
        if slot >= 8 || unsafe { host_v2::input_touch_world(slot as u32, point.as_mut_ptr()) } != 1 {
            return None;
        }
        Some(point)
    }

    /// Text committed during this tick, up to 64 complete UTF-8 bytes. Returns
    /// an empty string when no characters were committed. IME composition in
    /// progress is excluded. Reading the text does not consume it.
    pub fn input_text(&self) -> Text<64> {
        let mut bytes = [0; 64];
        let n = unsafe { host_v2::input_text(bytes.as_mut_ptr(), bytes.len()) };
        let len = usize::try_from(n)
            .ok()
            .filter(|&n| n <= bytes.len())
            .unwrap_or(0);
        Text { bytes, len }
    }

    /// Iterate over the input and world events delivered to this callback.
    /// Read each event before the callback returns.
    pub fn events(&self) -> impl ExactSizeIterator<Item = Event> + use<> {
        (0..unsafe { host::event_count() }).map(Event)
    }

    /// Queue a local-space displacement `(x, y, z)` in world units.
    /// Each coordinate must be finite and within ±1000. Applies when the callback succeeds.
    pub fn move_by(&mut self, x: f32, y: f32, z: f32) {
        unsafe {
            host::move_by(x, y, z);
        }
    }

    /// Queue a 2D body velocity `(x, y)` in world units per second.
    /// Each axis must be finite and within ±1000. Applies when the callback succeeds.
    pub fn set_velocity(&mut self, x: f32, y: f32) {
        unsafe {
            host::set_velocity(x, y);
        }
    }

    /// Return the number in `slot` (0 through 31) of this script instance. Slots start at zero.
    pub fn state(&self, slot: usize) -> f64 {
        unsafe { host::state(slot) }
    }

    /// Store a finite `value` in `slot` (0 through 31) until Play stops or the scene reloads.
    pub fn set_state(&mut self, slot: usize, value: f64) {
        unsafe {
            host::set_state(slot, value);
        }
    }

    /// Check whether the current system entity has the attached component `name`, including tags.
    pub fn has_component(&self, name: &str) -> bool {
        unsafe { host::has_component(name.as_ptr(), name.len()) != 0 }
    }

    /// Attach the registered component `name` with its schema defaults in a system callback.
    /// An attached component keeps its values. An unknown name rejects the callback.
    pub fn add_component(&mut self, name: &str) {
        unsafe {
            host::add_component(name.as_ptr(), name.len());
        }
    }

    /// Detach the registered component `name` in a system callback.
    /// An absent component is a no-op. Later systems see successful changes in this step.
    pub fn remove_component(&mut self, name: &str) {
        unsafe {
            host::remove_component(name.as_ptr(), name.len());
        }
    }

    /// Return the numeric `field` of the attached `component`, or `None` if missing or nonnumeric.
    pub fn number(&self, component: &str, field: &str) -> Option<f64> {
        let v = unsafe {
            host::number(
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
            )
        };
        v.is_finite().then_some(v)
    }

    /// Set the numeric `field` of `component` to `value` in a system callback.
    /// The value must be finite and within ±1,000,000,000. Invalid writes reject the callback.
    pub fn set_number(&mut self, component: &str, field: &str, value: f64) {
        unsafe {
            host::set_number(
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
                value,
            );
        }
    }

    /// Return the boolean `field` of the attached `component`, or `None` if missing or nonboolean.
    pub fn boolean(&self, component: &str, field: &str) -> Option<bool> {
        optional_bool(unsafe {
            host::boolean(
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
            )
        })
    }

    /// Set the boolean `field` of `component` to `value` in a system callback.
    /// A missing or differently typed field rejects the callback.
    pub fn set_boolean(&mut self, component: &str, field: &str, value: bool) {
        unsafe {
            host::set_boolean(
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
                i32::from(value),
            );
        }
    }

    /// Return the text `field` of the attached `component` as owned [`Text`].
    /// The value holds up to 4096 UTF-8 bytes. A missing or nontext field returns `None`.
    pub fn text(&self, component: &str, field: &str) -> Option<Text> {
        let mut out = Text {
            bytes: [0; 4096],
            len: 0,
        };
        let n = unsafe {
            host::read_text(
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
                out.bytes.as_mut_ptr(),
                out.bytes.len(),
            )
        };
        out.len = usize::try_from(n).ok()?;
        (out.len <= out.bytes.len()).then_some(out)
    }

    /// Set the text `field` of `component` to `value` in a system callback.
    /// The value is at most 4096 UTF-8 bytes. Invalid writes reject the callback.
    pub fn set_text(&mut self, component: &str, field: &str, value: &str) {
        unsafe {
            host::set_text(
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
                value.as_ptr(),
                value.len(),
            );
        }
    }
}

/// Structured component fields: vectors, colors, references, enums and lists.
///
/// `vec2` and `color` fields are arrays of 2 and 4 numbers, so the `*_at` accessors address
/// their components too. Enum fields and sound `asset` fields are text; writing an empty
/// string clears a sound field. Entity and texture `asset` fields hold IDs. A stored
/// entity ID may name an entity that no longer exists; lookups such as
/// [`Game::position`] then return `None`.
impl Game {
    /// Return the number of entries of the list (or `vec2`/`color`) `field`, or `None`.
    pub fn len(&self, component: &str, field: &str) -> Option<usize> {
        let n = unsafe {
            host::len(
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
            )
        };
        usize::try_from(n).ok()
    }

    /// Resize the list `field` in a system callback. New entries start as 0, `false`, an
    /// empty string, the first enum option or no ID. Lengths above the field's `max` reject
    /// the callback.
    pub fn set_len(&mut self, component: &str, field: &str, len: usize) {
        let len = u32::try_from(len).unwrap_or(u32::MAX);
        unsafe {
            host::set_len(
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
                len,
            )
        }
    }

    /// Return the number at `index` of a list, `vec2` or `color` field, or `None`.
    pub fn number_at(&self, component: &str, field: &str, index: usize) -> Option<f64> {
        let v = unsafe {
            host::number_at(
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
                index32(index),
            )
        };
        v.is_finite().then_some(v)
    }

    /// Set the number at `index` in a system callback. A missing entry rejects the callback.
    pub fn set_number_at(&mut self, component: &str, field: &str, index: usize, value: f64) {
        unsafe {
            host::set_number_at(
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
                index32(index),
                value,
            )
        }
    }

    /// Return the boolean at `index` of a list field, or `None`.
    pub fn boolean_at(&self, component: &str, field: &str, index: usize) -> Option<bool> {
        optional_bool(unsafe {
            host::boolean_at(
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
                index32(index),
            )
        })
    }

    /// Set the boolean at `index` in a system callback.
    pub fn set_boolean_at(&mut self, component: &str, field: &str, index: usize, value: bool) {
        unsafe {
            host::set_boolean_at(
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
                index32(index),
                i32::from(value),
            )
        }
    }

    /// Return the text at `index` of a list field, or `None`.
    pub fn text_at(&self, component: &str, field: &str, index: usize) -> Option<Text> {
        let mut out = Text {
            bytes: [0; 4096],
            len: 0,
        };
        let n = unsafe {
            host::read_text_at(
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
                index32(index),
                out.bytes.as_mut_ptr(),
                out.bytes.len(),
            )
        };
        out.len = usize::try_from(n).ok()?;
        (out.len <= out.bytes.len()).then_some(out)
    }

    /// Set the text at `index` in a system callback.
    pub fn set_text_at(&mut self, component: &str, field: &str, index: usize, value: &str) {
        unsafe {
            host::set_text_at(
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
                index32(index),
                value.as_ptr(),
                value.len(),
            )
        }
    }

    /// Return a `vec2` field as `[x, y]`.
    pub fn vec2(&self, component: &str, field: &str) -> Option<[f64; 2]> {
        Some([
            self.number_at(component, field, 0)?,
            self.number_at(component, field, 1)?,
        ])
    }

    /// Set a `vec2` field in a system callback.
    pub fn set_vec2(&mut self, component: &str, field: &str, value: [f64; 2]) {
        for (index, v) in value.into_iter().enumerate() {
            self.set_number_at(component, field, index, v);
        }
    }

    /// Return a `color` field as `[r, g, b, a]`.
    pub fn color(&self, component: &str, field: &str) -> Option<[f64; 4]> {
        let channel = |i| self.number_at(component, field, i);
        Some([channel(0)?, channel(1)?, channel(2)?, channel(3)?])
    }

    /// Set a `color` field in a system callback. Channels outside 0-1 reject the callback.
    pub fn set_color(&mut self, component: &str, field: &str, value: [f64; 4]) {
        for (index, v) in value.into_iter().enumerate() {
            self.set_number_at(component, field, index, v);
        }
    }

    /// Return the entity an `entity` field holds, or `None` when it is empty.
    pub fn entity_field(&self, component: &str, field: &str) -> Option<EntityId> {
        self.component_id(component, field, -1)
    }

    /// Set or clear an `entity` field in a system callback.
    pub fn set_entity_field(&mut self, component: &str, field: &str, value: Option<EntityId>) {
        self.set_component_id(component, field, -1, value.map_or(0, |id| id.0));
    }

    /// Return the entity at `index` of an entity list, or `None` when the entry is empty.
    pub fn entity_at(&self, component: &str, field: &str, index: usize) -> Option<EntityId> {
        self.component_id(component, field, i32::try_from(index).unwrap_or(i32::MAX))
    }

    /// Set or clear the entity at `index` of an entity list in a system callback.
    pub fn set_entity_at(
        &mut self,
        component: &str,
        field: &str,
        index: usize,
        value: Option<EntityId>,
    ) {
        let index = i32::try_from(index).unwrap_or(i32::MAX);
        self.set_component_id(component, field, index, value.map_or(0, |id| id.0));
    }

    /// Return the texture an `asset` field holds, or `None` when it is empty.
    pub fn asset(&self, component: &str, field: &str) -> Option<AssetId> {
        self.component_id(component, field, -1)
            .map(|id| AssetId(id.0))
    }

    /// Set or clear a texture `asset` field in a system callback. The asset
    /// must be in the project.
    pub fn set_asset(&mut self, component: &str, field: &str, value: Option<AssetId>) {
        self.set_component_id(component, field, -1, value.map_or(0, |id| id.0));
    }

    /// Return the asset at `index` of an asset list, or `None` when the entry is empty.
    pub fn asset_at(&self, component: &str, field: &str, index: usize) -> Option<AssetId> {
        let index = i32::try_from(index).unwrap_or(i32::MAX);
        self.component_id(component, field, index)
            .map(|id| AssetId(id.0))
    }

    /// Set or clear the asset at `index` of an asset list in a system callback.
    pub fn set_asset_at(
        &mut self,
        component: &str,
        field: &str,
        index: usize,
        value: Option<AssetId>,
    ) {
        let index = i32::try_from(index).unwrap_or(i32::MAX);
        self.set_component_id(component, field, index, value.map_or(0, |id| id.0));
    }

    fn component_id(&self, component: &str, field: &str, index: i32) -> Option<EntityId> {
        let part = |half| unsafe {
            host::component_id_part(
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
                index,
                half,
            )
        };
        optional_id(part(0), part(1))
    }

    fn set_component_id(&mut self, component: &str, field: &str, index: i32, id: u128) {
        let (lo, hi) = id_halves(EntityId(id));
        unsafe {
            host::set_component_id(
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
                index,
                lo,
                hi,
            )
        }
    }
}

/// Structured fields of another entity's component.
///
/// Reads observe committed state. Writes apply in order when the callback succeeds.
/// An invalid target, type, value or index rejects all writes from that callback.
/// Component text writes share a 16 KiB budget per callback.
impl Game {
    /// Read a text, enum or sound asset field on `entity`. Sound assets return their
    /// relative path. A missing, empty sound reference or differently typed field returns `None`.
    pub fn field_text(&self, entity: EntityId, component: &str, field: &str) -> Option<Text> {
        self.read_field_text(entity, component, field, -1)
    }

    /// Queue a text, enum or sound asset field write. Text is at most 4096 UTF-8 bytes.
    /// A sound path must be project-relative. An empty path clears just the sound reference.
    pub fn set_field_text(&mut self, entity: EntityId, component: &str, field: &str, value: &str) {
        self.write_field_text(entity, component, field, -1, value);
    }

    /// Read the stored ID in an entity field. A stored ID may outlive the entity it refers to.
    pub fn field_entity(&self, entity: EntityId, component: &str, field: &str) -> Option<EntityId> {
        self.field_reference(entity, component, field, -1, false)
            .map(EntityId)
    }

    /// Queue a write to an entity field, or clear it with `None`.
    pub fn set_field_entity(
        &mut self,
        entity: EntityId,
        component: &str,
        field: &str,
        value: Option<EntityId>,
    ) {
        let (lo, hi) = id_halves(entity);
        let (value_lo, value_hi) = id_halves(value.unwrap_or(EntityId(0)));
        unsafe {
            host_v2::set_field_entity(
                lo,
                hi,
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
                -1,
                value_lo,
                value_hi,
            )
        }
    }

    /// Read the texture ID in an asset field. For sound assets use [`Game::field_text`].
    pub fn field_asset(&self, entity: EntityId, component: &str, field: &str) -> Option<AssetId> {
        self.field_reference(entity, component, field, -1, true)
            .map(AssetId)
    }

    /// Queue a texture asset field write, or clear it with `None`. The texture must belong
    /// to the project. For sound assets use [`Game::set_field_text`].
    pub fn set_field_asset(
        &mut self,
        entity: EntityId,
        component: &str,
        field: &str,
        value: Option<AssetId>,
    ) {
        let (lo, hi) = id_halves(entity);
        let (value_lo, value_hi) = id_halves(EntityId(value.map_or(0, |id| id.0)));
        unsafe {
            host_v2::set_field_texture(
                lo,
                hi,
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
                -1,
                value_lo,
                value_hi,
            )
        }
    }

    /// Return the committed length of a list field, or `None` for a missing or non-list field.
    pub fn field_len(&self, entity: EntityId, component: &str, field: &str) -> Option<usize> {
        let (lo, hi) = id_halves(entity);
        let len = unsafe {
            host_v2::field_list_len(
                lo,
                hi,
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
            )
        };
        usize::try_from(len).ok()
    }

    /// Queue a resize of a list field. New entries get their type's default. Exceeding the
    /// field's declared maximum rejects the callback. Later writes in the same callback can
    /// address the new entries.
    pub fn set_field_len(&mut self, entity: EntityId, component: &str, field: &str, len: usize) {
        let (lo, hi) = id_halves(entity);
        let len = u32::try_from(len).unwrap_or(u32::MAX);
        unsafe {
            host_v2::set_field_list_len(
                lo,
                hi,
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
                len,
            )
        }
    }

    /// Read a numeric list entry, or `None` when it is absent or of another type.
    pub fn field_number_at(
        &self,
        entity: EntityId,
        component: &str,
        field: &str,
        index: usize,
    ) -> Option<f64> {
        let (lo, hi) = id_halves(entity);
        let value = unsafe {
            host_v2::field_list_number(
                lo,
                hi,
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
                index32(index),
            )
        };
        value.is_finite().then_some(value)
    }

    /// Queue a write to a numeric list entry. The number must be finite and within ±1e9.
    pub fn set_field_number_at(
        &mut self,
        entity: EntityId,
        component: &str,
        field: &str,
        index: usize,
        value: f64,
    ) {
        let (lo, hi) = id_halves(entity);
        unsafe {
            host_v2::set_field_list_number(
                lo,
                hi,
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
                index32(index),
                value,
            )
        }
    }

    /// Read a boolean list entry, or `None` when it is absent or of another type.
    pub fn field_boolean_at(
        &self,
        entity: EntityId,
        component: &str,
        field: &str,
        index: usize,
    ) -> Option<bool> {
        let (lo, hi) = id_halves(entity);
        optional_bool(unsafe {
            host_v2::field_list_boolean(
                lo,
                hi,
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
                index32(index),
            )
        })
    }

    /// Queue a write to a boolean list entry.
    pub fn set_field_boolean_at(
        &mut self,
        entity: EntityId,
        component: &str,
        field: &str,
        index: usize,
        value: bool,
    ) {
        let (lo, hi) = id_halves(entity);
        unsafe {
            host_v2::set_field_list_boolean(
                lo,
                hi,
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
                index32(index),
                i32::from(value),
            )
        }
    }

    /// Read a text, enum or sound asset list entry, or `None` when it is absent or of another type.
    pub fn field_text_at(
        &self,
        entity: EntityId,
        component: &str,
        field: &str,
        index: usize,
    ) -> Option<Text> {
        self.read_field_text(
            entity,
            component,
            field,
            i32::try_from(index).unwrap_or(i32::MAX),
        )
    }

    /// Queue a write to a text, enum or sound asset list entry. An empty path clears a sound entry.
    pub fn set_field_text_at(
        &mut self,
        entity: EntityId,
        component: &str,
        field: &str,
        index: usize,
        value: &str,
    ) {
        self.write_field_text(
            entity,
            component,
            field,
            i32::try_from(index).unwrap_or(i32::MAX),
            value,
        );
    }

    /// Read an entity ID in a list entry, or `None` for an absent, empty or differently typed entry.
    pub fn field_entity_at(
        &self,
        entity: EntityId,
        component: &str,
        field: &str,
        index: usize,
    ) -> Option<EntityId> {
        self.field_reference(
            entity,
            component,
            field,
            i32::try_from(index).unwrap_or(i32::MAX),
            false,
        )
        .map(EntityId)
    }

    /// Queue a write to an entity list entry, or clear it with `None`.
    pub fn set_field_entity_at(
        &mut self,
        entity: EntityId,
        component: &str,
        field: &str,
        index: usize,
        value: Option<EntityId>,
    ) {
        let (lo, hi) = id_halves(entity);
        let index = i32::try_from(index).unwrap_or(i32::MAX);
        let (value_lo, value_hi) = id_halves(value.unwrap_or(EntityId(0)));
        unsafe {
            host_v2::set_field_entity(
                lo,
                hi,
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
                index,
                value_lo,
                value_hi,
            )
        }
    }

    /// Read a texture ID in a list entry, or `None` for an absent, empty or differently typed entry.
    pub fn field_asset_at(
        &self,
        entity: EntityId,
        component: &str,
        field: &str,
        index: usize,
    ) -> Option<AssetId> {
        self.field_reference(
            entity,
            component,
            field,
            i32::try_from(index).unwrap_or(i32::MAX),
            true,
        )
        .map(AssetId)
    }

    /// Queue a write to a texture asset list entry, or clear it with `None`.
    pub fn set_field_asset_at(
        &mut self,
        entity: EntityId,
        component: &str,
        field: &str,
        index: usize,
        value: Option<AssetId>,
    ) {
        let (lo, hi) = id_halves(entity);
        let index = i32::try_from(index).unwrap_or(i32::MAX);
        let (value_lo, value_hi) = id_halves(EntityId(value.map_or(0, |id| id.0)));
        unsafe {
            host_v2::set_field_texture(
                lo,
                hi,
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
                index,
                value_lo,
                value_hi,
            )
        }
    }

    fn read_field_text(
        &self,
        entity: EntityId,
        component: &str,
        field: &str,
        index: i32,
    ) -> Option<Text> {
        let (lo, hi) = id_halves(entity);
        let mut text = Text {
            bytes: [0; 4096],
            len: 0,
        };
        let len = unsafe {
            host_v2::field_text(
                lo,
                hi,
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
                index,
                text.bytes.as_mut_ptr(),
                text.bytes.len(),
            )
        };
        text.len = usize::try_from(len).ok()?;
        (text.len <= text.bytes.len()).then_some(text)
    }

    fn write_field_text(
        &mut self,
        entity: EntityId,
        component: &str,
        field: &str,
        index: i32,
        value: &str,
    ) {
        let (lo, hi) = id_halves(entity);
        unsafe {
            host_v2::set_field_text(
                lo,
                hi,
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
                index,
                value.as_ptr(),
                value.len(),
            )
        }
    }

    fn field_reference(
        &self,
        entity: EntityId,
        component: &str,
        field: &str,
        index: i32,
        texture: bool,
    ) -> Option<u128> {
        let (lo, hi) = id_halves(entity);
        let part = |half| unsafe {
            host_v2::field_reference_part(
                lo,
                hi,
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
                index,
                i32::from(texture),
                half,
            )
        };
        optional_id(part(0), part(1)).map(|id| id.0)
    }
}

/// Transforms, other entities, time, random numbers, presentation and sound.
///
/// These calls take the entity they act on; pass [`Game::entity`] for the entity the
/// callback processes. Reads return the current values, including changes earlier
/// callbacks applied this tick. Setters queue a command that applies when the callback
/// succeeds; an entity that is not in the scene or a value out of range rejects the
/// callback.
impl Game {
    /// Return the entity's local position (relative to its parent), or `None` if it is not
    /// in the scene.
    pub fn position_of(&self, entity: EntityId) -> Option<[f32; 3]> {
        self.vector(entity, host_v2::position)
    }

    /// Return the entity's rotation about Z in radians, from -π to π, or `None`.
    pub fn rotation_of(&self, entity: EntityId) -> Option<f32> {
        let [_, _, z, w] = self.rotation_quat_of(entity)?;
        // q and -q are the same rotation; w >= 0 keeps the angle within -π to π.
        let (z, w) = if w < 0. { (-z, -w) } else { (z, w) };
        Some((2. * atan2(f64::from(z), f64::from(w))) as f32)
    }

    /// Return the entity's local rotation quaternion `[x, y, z, w]`, or `None`.
    pub fn rotation_quat_of(&self, entity: EntityId) -> Option<[f32; 4]> {
        let (lo, hi) = id_halves(entity);
        let x = unsafe { host_v2::rotation(lo, hi, 0) };
        x.is_finite().then(|| {
            [
                x,
                unsafe { host_v2::rotation(lo, hi, 1) },
                unsafe { host_v2::rotation(lo, hi, 2) },
                unsafe { host_v2::rotation(lo, hi, 3) },
            ]
        })
    }

    /// Return the entity's local scale, or `None`.
    pub fn scale_of(&self, entity: EntityId) -> Option<[f32; 3]> {
        self.vector(entity, host_v2::scale)
    }

    fn vector(
        &self,
        entity: EntityId,
        read: unsafe extern "C" fn(u64, u64, u32) -> f32,
    ) -> Option<[f32; 3]> {
        let (lo, hi) = id_halves(entity);
        let x = unsafe { read(lo, hi, 0) };
        x.is_finite()
            .then(|| [x, unsafe { read(lo, hi, 1) }, unsafe { read(lo, hi, 2) }])
    }

    /// Set the entity's local position; each coordinate finite and within ±1,000,000.
    pub fn set_position(&mut self, entity: EntityId, position: [f32; 3]) {
        let (lo, hi) = id_halves(entity);
        unsafe { host_v2::set_position(lo, hi, position[0], position[1], position[2]) }
    }

    /// Place an active physics v2 kinematic body at a local position without sweeping
    /// through the path it would have followed with `set_position`. Finite components
    /// must be within ±1,000,000. Velocity is retained and acts from the destination.
    /// The last successful position or movement command before the physics step
    /// determines the movement mode. Invalid targets reject the entire callback.
    pub fn teleport_kinematic(&mut self, entity: EntityId, position: [f32; 3]) {
        let (lo, hi) = id_halves(entity);
        unsafe { host_v2::teleport_kinematic(lo, hi, position[0], position[1], position[2]) }
    }

    /// Apply a world-space force at the center of mass for the next active physics step.
    /// Repeat each tick for a sustained force. Requires an active dynamic body in
    /// physics v2 without a player controller. Each component must be finite and
    /// within ±1,000,000. An invalid call rejects the entire callback. Calls made
    /// while paused accumulate until physics resumes. The net force and impulse
    /// are each clamped to ±1,000,000 per component when applied.
    pub fn apply_force(&mut self, entity: EntityId, force: [f32; 2]) {
        let (lo, hi) = id_halves(entity);
        unsafe { host_v2::apply_force(lo, hi, force[0], force[1]) }
    }

    /// Apply one world-space impulse at the center of mass. The change in velocity
    /// is the impulse divided by mass, independent of the time step. Target and
    /// component limits are the same as for [`Self::apply_force`].
    pub fn apply_impulse(&mut self, entity: EntityId, impulse: [f32; 2]) {
        let (lo, hi) = id_halves(entity);
        unsafe { host_v2::apply_impulse(lo, hi, impulse[0], impulse[1]) }
    }

    /// Set the entity's rotation to `radians` about Z.
    pub fn set_rotation(&mut self, entity: EntityId, radians: f32) {
        let (sin, cos) = sin_cos(f64::from(radians) * 0.5);
        self.set_rotation_quat(entity, [0., 0., sin as f32, cos as f32]);
    }

    /// Set the entity's local rotation quaternion `[x, y, z, w]`; MIR normalizes it. In a 2D
    /// project only rotations about Z are allowed.
    pub fn set_rotation_quat(&mut self, entity: EntityId, rotation: [f32; 4]) {
        let (lo, hi) = id_halves(entity);
        let [x, y, z, w] = rotation;
        unsafe { host_v2::set_rotation(lo, hi, x, y, z, w) }
    }

    /// Set the entity's local scale; each axis above 0 and at most 10,000.
    pub fn set_scale(&mut self, entity: EntityId, scale: [f32; 3]) {
        let (lo, hi) = id_halves(entity);
        unsafe { host_v2::set_scale(lo, hi, scale[0], scale[1], scale[2]) }
    }

    /// List the entities that carry the user component `component`, in scene order, as
    /// committed at the start of this callback. An undeclared name rejects the callback.
    /// Starting another query ends every earlier [`Query`]: it then finds no more entities,
    /// so collect the entities of an outer query before starting an inner one.
    pub fn query(&self, component: &str) -> Query {
        let len = unsafe { host_v2::query_begin(component.as_ptr(), component.len()) };
        let generation = QUERIES.load(Relaxed).wrapping_add(1);
        QUERIES.store(generation, Relaxed);
        Query {
            len: usize::try_from(len).unwrap_or(0),
            next: 0,
            generation,
        }
    }

    /// Whether `entity` carries `component` and the component declares `field`.
    pub fn has_field(&self, entity: EntityId, component: &str, field: &str) -> bool {
        let (lo, hi) = id_halves(entity);
        unsafe {
            host_v2::has_field(
                lo,
                hi,
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
            ) == 1
        }
    }

    /// Return a `number` field of another entity's component as committed, or `None`.
    pub fn field_number(&self, entity: EntityId, component: &str, field: &str) -> Option<f64> {
        let (lo, hi) = id_halves(entity);
        let v = unsafe {
            host_v2::field_number(
                lo,
                hi,
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
            )
        };
        (!v.is_nan()).then_some(v)
    }

    /// Set a `number` field of another entity's component; finite and within ±1e9. The
    /// write applies after the callback; an entity without the component rejects it.
    pub fn set_field_number(&mut self, entity: EntityId, component: &str, field: &str, value: f64) {
        let (lo, hi) = id_halves(entity);
        unsafe {
            host_v2::set_field_number(
                lo,
                hi,
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
                value,
            )
        }
    }

    /// Return a `boolean` field of another entity's component as committed, or `None`.
    pub fn field_boolean(&self, entity: EntityId, component: &str, field: &str) -> Option<bool> {
        let (lo, hi) = id_halves(entity);
        optional_bool(unsafe {
            host_v2::field_boolean(
                lo,
                hi,
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
            )
        })
    }

    /// Set a `boolean` field of another entity's component.
    pub fn set_field_boolean(
        &mut self,
        entity: EntityId,
        component: &str,
        field: &str,
        value: bool,
    ) {
        let (lo, hi) = id_halves(entity);
        unsafe {
            host_v2::set_field_boolean(
                lo,
                hi,
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
                i32::from(value),
            )
        }
    }

    /// Return a `vec2` field of another entity's component as committed, or `None`.
    pub fn field_vec2(&self, entity: EntityId, component: &str, field: &str) -> Option<[f64; 2]> {
        let (lo, hi) = id_halves(entity);
        let at = |axis| unsafe {
            host_v2::field_vec2(
                lo,
                hi,
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
                axis,
            )
        };
        let x = at(0);
        (!x.is_nan()).then(|| [x, at(1)])
    }

    /// Set a `vec2` field of another entity's component; each part finite and within ±1e9.
    pub fn set_field_vec2(
        &mut self,
        entity: EntityId,
        component: &str,
        field: &str,
        value: [f64; 2],
    ) {
        let (lo, hi) = id_halves(entity);
        unsafe {
            host_v2::set_field_vec2(
                lo,
                hi,
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
                value[0],
                value[1],
            )
        }
    }

    /// Return a `color` field of another entity's component as committed, or `None`.
    pub fn field_color(&self, entity: EntityId, component: &str, field: &str) -> Option<[f64; 4]> {
        let (lo, hi) = id_halves(entity);
        let at = |channel| unsafe {
            host_v2::field_color(
                lo,
                hi,
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
                channel,
            )
        };
        let r = at(0);
        (!r.is_nan()).then(|| [r, at(1), at(2), at(3)])
    }

    /// Set a `color` field of another entity's component; each channel between 0 and 1.
    pub fn set_field_color(
        &mut self,
        entity: EntityId,
        component: &str,
        field: &str,
        value: [f64; 4],
    ) {
        let (lo, hi) = id_halves(entity);
        let [r, g, b, a] = value;
        unsafe {
            host_v2::set_field_color(
                lo,
                hi,
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
                r,
                g,
                b,
                a,
            )
        }
    }

    /// Show or hide the entity's sprite and UI. Hiding does not remove its body.
    pub fn set_visible(&mut self, entity: EntityId, visible: bool) {
        let (lo, hi) = id_halves(entity);
        unsafe { host_v2::set_visible(lo, hi, i32::from(visible)) }
    }

    /// Return the session's fixed tick count; the first tick of Play is 1.
    pub fn tick(&self) -> u64 {
        unsafe { host_v2::tick() as u64 }
    }

    /// Return the seconds of game time since the scene world started; it slows, stops and
    /// speeds up with the time scale.
    pub fn scene_time(&self) -> f32 {
        unsafe { host_v2::scene_time() }
    }

    /// Return the next number of this script's random stream. Each script instance has its
    /// own stream seeded from the scene and the entity (or system), so the same play
    /// session gives the same numbers, and restarting a scene restarts them.
    pub fn random_u32(&mut self) -> u32 {
        unsafe { host_v2::random_u32() as u32 }
    }

    /// Return a random number from 0 (inclusive) to 1 (exclusive) with 24 bits of precision.
    pub fn random_f32(&mut self) -> f32 {
        (self.random_u32() >> 8) as f32 / (1u32 << 24) as f32
    }

    /// Return a random integer from `low` (inclusive) to `high` (exclusive), without bias.
    /// Returns `low` when the range is empty.
    pub fn random_range(&mut self, low: i32, high: i32) -> i32 {
        if high <= low {
            return low;
        }
        let range = (i64::from(high) - i64::from(low)) as u64;
        let threshold = (u32::MAX as u64 + 1 - range) % range;
        loop {
            let product = u64::from(self.random_u32()) * range;
            if (product & 0xFFFF_FFFF) >= threshold {
                return (i64::from(low) + (product >> 32) as i64) as i32;
            }
        }
    }

    /// Switch the entity's animation to the state named `state`. Returns `false` when the
    /// entity has no such state. Entering the current state again does nothing.
    pub fn set_animation_state(&mut self, entity: EntityId, state: &str) -> bool {
        let (lo, hi) = id_halves(entity);
        unsafe { host_v2::set_animation_state(lo, hi, state.as_ptr(), state.len()) == 1 }
    }

    /// Whether the entity's animation is in the state named `state`.
    pub fn animation_state_is(&self, entity: EntityId, state: &str) -> bool {
        let (lo, hi) = id_halves(entity);
        unsafe { host_v2::animation_state_is(lo, hi, state.as_ptr(), state.len()) == 1 }
    }

    /// Replace the color of the entity's sprite; each channel between 0 and 1. An entity
    /// without a sprite rejects the callback.
    pub fn set_tint(&mut self, entity: EntityId, color: [f32; 4]) {
        let (lo, hi) = id_halves(entity);
        let [r, g, b, a] = color;
        unsafe { host_v2::set_tint(lo, hi, r, g, b, a) }
    }

    /// Return the color of the entity's sprite (a script's tint or the authored color), or
    /// `None` when it has no sprite.
    pub fn tint(&self, entity: EntityId) -> Option<[f32; 4]> {
        let (lo, hi) = id_halves(entity);
        let r = unsafe { host_v2::tint(lo, hi, 0) };
        r.is_finite().then(|| unsafe {
            [
                r,
                host_v2::tint(lo, hi, 1),
                host_v2::tint(lo, hi, 2),
                host_v2::tint(lo, hi, 3),
            ]
        })
    }

    /// Replace the caption of the entity's UI with `text` (at most 256 UTF-8 bytes). Returns
    /// `false` when the entity has no UI or this callback already queued 4 KiB of text.
    pub fn set_ui_text(&mut self, entity: EntityId, text: &str) -> bool {
        let (lo, hi) = id_halves(entity);
        unsafe { host_v2::set_ui_text(lo, hi, text.as_ptr(), text.len()) == 1 }
    }

    /// Restore the authored (translated) caption of the entity's UI.
    pub fn clear_ui_text(&mut self, entity: EntityId) {
        let (lo, hi) = id_halves(entity);
        unsafe { host_v2::clear_ui_text(lo, hi) }
    }

    /// Make the play camera follow the entity.
    pub fn camera_follow(&mut self, entity: EntityId) {
        let (lo, hi) = id_halves(entity);
        unsafe { host_v2::camera_follow(lo, hi) }
    }

    /// Set the follow camera's zoom (half the visible height), 0.2 to 500. Without a follow
    /// camera it has no effect.
    pub fn camera_zoom(&mut self, zoom: f32) {
        unsafe { host_v2::camera_zoom(zoom) }
    }

    /// Set a live camera's exposure (-16..=16 EV), RGB gains (0..=16) and Gaussian
    /// blur radius (0..=32 render pixels). Neutral values are (0, [1; 3], 0).
    /// Invalid arguments or a target without a camera reject the callback.
    pub fn camera_set_effects(&mut self, camera: EntityId, exposure_ev: f32, gain_rgb: [f32; 3], blur_radius: u32) {
        let (lo, hi) = id_halves(camera);
        unsafe { host_v2::camera_set_effects(lo, hi, exposure_ev, gain_rgb[0], gain_rgb[1], gain_rgb[2], blur_radius) }
    }

    /// Request local controller vibration for slot 0..4. Motor levels are clamped to
    /// 0..=1 and duration to 5000 ms. Zero duration or two zero levels stops vibration.
    /// Returns whether the request was accepted, independently of hardware availability.
    /// Only the last successful request per slot in a tick is delivered to the live host.
    pub fn rumble(&mut self, slot: usize, strong: f32, weak: f32, duration_ms: u32) -> bool {
        slot < 4 && unsafe { host_v2::rumble(slot as u32, strong, weak, duration_ms) == 1 }
    }

    /// Play the entity's sound clip once at `gain` (0 to 4). Returns `false` when the entity
    /// has no clip or scripts already started 64 sounds this tick.
    pub fn play_sound(&mut self, entity: EntityId, gain: f32) -> bool {
        let (lo, hi) = id_halves(entity);
        unsafe { host_v2::play_sound(lo, hi, gain) == 1 }
    }
}

/// How a tween moves from its start value to its end value. The order is part of the ABI.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u32)]
pub enum Easing {
    /// Constant speed.
    #[default]
    Linear,
    /// Keeps the start value until the end, then jumps to the end value.
    Hold,
    /// `3p² - 2p³`.
    SmoothStep,
    /// `6p⁵ - 15p⁴ + 10p³`.
    SmootherStep,
    /// Quadratic, accelerating.
    QuadIn,
    /// Quadratic, decelerating.
    QuadOut,
    /// Quadratic, accelerating then decelerating.
    QuadInOut,
    /// Cubic, accelerating.
    CubicIn,
    /// Cubic, decelerating.
    CubicOut,
    /// Cubic, accelerating then decelerating.
    CubicInOut,
    /// Quartic, accelerating.
    QuartIn,
    /// Quartic, decelerating.
    QuartOut,
    /// Quartic, accelerating then decelerating.
    QuartInOut,
    /// Pulls back below the start before moving to the end.
    BackIn,
    /// Overshoots past the end before settling on it.
    BackOut,
}

/// What a tween changes. Values have as many parts as the property: 3 for position and
/// scale in 3D (2 in 2D), 4 for color and for a 3D rotation quaternion, 1 for a 2D rotation
/// in radians, light opacity, a number field and the time scale, 2 for a vec2 field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TweenProperty<'a> {
    /// The entity's position.
    Position,
    /// The entity's rotation.
    Rotation,
    /// The entity's scale.
    Scale,
    /// The color of the entity's sprite (its tint), each channel 0 to 1.
    Color,
    /// The opacity of the entity's light, 0 to 1.
    LightOpacity,
    /// A number, vec2 or color field of one of the entity's project components.
    Field {
        /// Component name.
        component: &'a str,
        /// Field name.
        field: &'a str,
    },
    /// The game's time scale, 0 to 4; always on the real clock. The entity is ignored.
    TimeScale,
}

impl TweenProperty<'_> {
    fn code(self) -> u32 {
        match self {
            Self::Position => 0,
            Self::Rotation => 1,
            Self::Scale => 2,
            Self::Color => 3,
            Self::LightOpacity => 4,
            Self::Field { .. } => 5,
            Self::TimeScale => 6,
        }
    }
}

/// A tween being set up; start it with [`Tween::start`]. Made by [`Game::tween`].
#[must_use = "a tween does nothing until you call start"]
pub struct Tween<'a> {
    entity: EntityId,
    property: TweenProperty<'a>,
    ticks: u32,
    easing: Easing,
    real: bool,
    from: Option<[f32; 4]>,
    to: [f32; 4],
}

impl<'a> Tween<'a> {
    /// Start from `value` instead of the property's value when the tween starts.
    pub fn from(mut self, value: &[f32]) -> Self {
        self.from = Some(pad(value));
        self
    }

    /// Use `easing` (linear by default).
    pub fn easing(mut self, easing: Easing) -> Self {
        self.easing = easing;
        self
    }

    /// Run on the real clock, which keeps going while the game is paused or slowed.
    pub fn real_time(mut self) -> Self {
        self.real = true;
        self
    }

    /// Start the tween. It replaces a running tween on the same property, captures its start
    /// value and first moves in this tick's tween step; its last tick writes the end value
    /// exactly. Returns `false` when the project's tween limit is full; `true` means the
    /// start is queued, and a rule or graph tween that takes the last slot earlier in the
    /// same tick can still refuse it then (the scene's capacity diagnostic reports both).
    /// Values out of range,
    /// a body's transform, a color without a sprite or a light tween without a light reject
    /// the callback.
    pub fn start(self) -> bool {
        let (lo, hi) = id_halves(self.entity);
        let property = self.property.code();
        let flags = u32::from(self.real);
        unsafe {
            host_v2::tween_begin(lo, hi, property, self.ticks, self.easing as u32, flags);
            if let TweenProperty::Field { component, field } = self.property {
                host_v2::tween_field(
                    component.as_ptr(),
                    component.len(),
                    field.as_ptr(),
                    field.len(),
                );
            }
            if let Some([x, y, z, w]) = self.from {
                host_v2::tween_from(x, y, z, w);
            }
            let [x, y, z, w] = self.to;
            host_v2::tween_to(x, y, z, w);
            host_v2::tween_commit() == 1
        }
    }
}

fn pad(value: &[f32]) -> [f32; 4] {
    let mut out = [0.; 4];
    for (slot, part) in out.iter_mut().zip(value) {
        *slot = *part;
    }
    out
}

/// A scene opened additively with [`Game::load_scene`]. The handle goes stale when the
/// scene is unloaded, so unloading it again does nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SceneHandle(i64);

impl Game {
    /// Open `scene` additively at the next tick boundary: its entities join the running
    /// world, and their `on_start` runs in that tick. The scene must be declared additive
    /// for the current base scene in the scene graph. Returns its handle, the current one
    /// when it is already open, or `None` when the base does not declare it (reported once
    /// in the scene's diagnostics) or a scene change is pending.
    pub fn load_scene(&mut self, scene: EntityId) -> Option<SceneHandle> {
        let (lo, hi) = id_halves(scene);
        let handle = unsafe { host_v2::scene_load(lo, hi) };
        (handle >= 0).then_some(SceneHandle(handle))
    }

    /// Close the scene opened with `handle` at the next tick boundary; its entities run
    /// `on_stop` and leave the world. Returns `false` for a stale handle or a scene that is
    /// not open.
    pub fn unload_scene(&mut self, handle: SceneHandle) -> bool {
        unsafe { host_v2::scene_unload(handle.0) == 1 }
    }

    /// Return the handle of `scene` while it is open or opening additively.
    pub fn scene_handle(&self, scene: EntityId) -> Option<SceneHandle> {
        let (lo, hi) = id_halves(scene);
        let handle = unsafe { host_v2::scene_loaded(lo, hi) };
        (handle >= 0).then_some(SceneHandle(handle))
    }

    /// Return whether the game is paused by [`Game::set_paused`] (or a rule or graph).
    pub fn paused(&self) -> bool {
        unsafe { host_v2::game_paused() == 1 }
    }

    /// Pause or resume the game from the next tick on. While paused, game time stands
    /// still as at time scale 0 and only scripts and systems marked to run while paused
    /// get callbacks, with the real tick interval as [`Game::dt`]. The time scale is kept
    /// and applies again on resume; the pause lasts across scene changes. Returns `true`.
    pub fn set_paused(&mut self, paused: bool) -> bool {
        unsafe { host_v2::set_game_paused(paused as i32) == 1 }
    }

    /// Return whether `entity` (`EntityId(0)` for this script's entity) belongs to a
    /// persistent subtree, which keeps its values across scene changes.
    pub fn is_persistent(&self, entity: EntityId) -> bool {
        let (lo, hi) = id_halves(entity);
        unsafe { host_v2::entity_persistent(lo, hi) == 1 }
    }
}

impl Game {
    /// Return the game's time scale: 1 is normal speed, 0 is paused, up to 4.
    pub fn time_scale(&self) -> f32 {
        unsafe { host_v2::time_scale() }
    }

    /// Set the time scale from the next tick on, rounded to thousandths. Returns `false` and
    /// changes nothing when `scale` is not between 0 and 4. At 0 the game is paused: bodies,
    /// animations and game-clock timers, tweens, rules and graph waits stop, while scripts
    /// keep running with a [`Game::dt`] of 0 so they can resume the game.
    pub fn set_time_scale(&mut self, scale: f32) -> bool {
        unsafe { host_v2::set_time_scale(scale) == 1 }
    }

    /// Start (or restart) the project timer named `name` for every listener, with its
    /// declared length. When it runs out it sends its declared user event, which arrives the
    /// tick after. Returns `false` when the project's timer limit is full, counting the
    /// starts this callback already made (restarting the same timer takes no extra room);
    /// the scene then reports the limit once in its diagnostics. An undeclared
    /// timer name rejects the callback.
    pub fn start_timer(&mut self, name: &str) -> bool {
        self.start_timer_on(name, EntityId(0), 0)
    }

    /// Start the timer named `name` with its event sent to `target` only.
    pub fn start_timer_for(&mut self, name: &str, target: EntityId) -> bool {
        self.start_timer_on(name, target, 0)
    }

    /// Start the timer named `name` for `target` (`EntityId(0)` for everyone), running
    /// `ticks` ticks instead of its declared length when `ticks` is above 0.
    pub fn start_timer_on(&mut self, name: &str, target: EntityId, ticks: u32) -> bool {
        let (lo, hi) = id_halves(target);
        unsafe { host_v2::timer_start(name.as_ptr(), name.len(), lo, hi, ticks) == 1 }
    }

    /// Cancel the timer named `name` started for `target` (`EntityId(0)` for everyone).
    /// Returns whether it was running.
    pub fn cancel_timer(&mut self, name: &str, target: EntityId) -> bool {
        let (lo, hi) = id_halves(target);
        unsafe { host_v2::timer_cancel(name.as_ptr(), name.len(), lo, hi) == 1 }
    }

    /// Return the ticks of its clock left on the timer named `name` started for `target`
    /// (`EntityId(0)` for everyone), or `None` when it is not running.
    pub fn timer_remaining(&self, name: &str, target: EntityId) -> Option<u32> {
        let (lo, hi) = id_halves(target);
        let left = unsafe { host_v2::timer_remaining(name.as_ptr(), name.len(), lo, hi) };
        (left >= 0).then_some(left as u32)
    }

    /// Set up a tween of `property` on `entity` to `to` over `ticks` ticks (1 to 216000) of
    /// the game clock. Values have as many parts as the property (see [`TweenProperty`]).
    ///
    /// ```no_run
    /// use mir_script::prelude::*;
    ///
    /// fn on_start(game: &mut Game) {
    ///     let me = game.entity();
    ///     let _ = game
    ///         .tween(me, TweenProperty::Color, &[1.0, 0.2, 0.2, 1.0], 30)
    ///         .easing(Easing::QuadOut)
    ///         .start();
    /// }
    /// ```
    pub fn tween<'a>(
        &mut self,
        entity: EntityId,
        property: TweenProperty<'a>,
        to: &[f32],
        ticks: u32,
    ) -> Tween<'a> {
        Tween {
            entity,
            property,
            ticks,
            easing: Easing::Linear,
            real: false,
            from: None,
            to: pad(to),
        }
    }

    /// Stop the tween of `property` on `entity` where it is. Returns whether one was
    /// running at the start of the callback.
    pub fn stop_tween(&mut self, entity: EntityId, property: TweenProperty<'_>) -> bool {
        let (lo, hi) = id_halves(entity);
        let code = property.code();
        let (component, field) = match property {
            TweenProperty::Field { component, field } => (component, field),
            _ => ("", ""),
        };
        unsafe {
            host_v2::tween_stop(
                lo,
                hi,
                code,
                component.as_ptr(),
                component.len(),
                field.as_ptr(),
                field.len(),
            ) == 1
        }
    }
}

impl Game {
    /// Find a spawnable prefab by name. Returns `None` when the project has no prefab of
    /// that name with `max_instances` above 0.
    pub fn prefab(&self, name: &str) -> Option<PrefabId> {
        let part = |half| unsafe { host_v2::prefab(name.as_ptr(), name.len(), half) };
        optional_id(part(0), part(1)).map(|id| PrefabId(id.0))
    }

    /// Start a spawn of `prefab` at the world origin. Set where it appears with
    /// [`Spawn::at`] and send it with [`Spawn::send`]. The instance enters the world at the
    /// start of the next tick; scripts on its nodes run from then on, starting with
    /// `on_start`.
    ///
    /// ```no_run
    /// use mir_script::prelude::*;
    ///
    /// fn on_fixed_update(game: &mut Game) {
    ///     if game.action("fire") {
    ///         if let (Some(bullet), Some([x, y])) = (game.prefab("Bullet"), game.position(game.entity())) {
    ///             let _ = game.spawn_prefab(bullet).at(x, y).velocity(12.0, 0.0).send();
    ///         }
    ///     }
    /// }
    /// ```
    pub fn spawn_prefab(&mut self, prefab: PrefabId) -> Spawn {
        Spawn {
            prefab,
            position: [0.; 2],
            rotation: 0.,
            velocity: None,
        }
    }

    /// Remove a spawned instance at the start of the next tick, with every spawned instance
    /// parented under it. Its scripts run `on_stop` just before it leaves. Returns `false`
    /// for an entity no prefab spawn created. A spawned instance's script removes its own
    /// instance with `game.despawn_spawned(game.entity())`.
    ///
    /// ```no_run
    /// use mir_script::prelude::*;
    ///
    /// fn on_collision(game: &mut Game, event: Event) {
    ///     if let Some([a, b]) = event.collision_bodies() {
    ///         let _ = game.despawn_spawned(a) || game.despawn_spawned(b);
    ///     }
    /// }
    /// ```
    pub fn despawn_spawned(&mut self, entity: EntityId) -> bool {
        let (lo, hi) = id_halves(entity);
        unsafe { host_v2::despawn(lo, hi) == 1 }
    }

    /// Move `entity` under `parent` (or to the scene root with `None`) at the start of the
    /// next tick, keeping its local transform. Entities with a body, the inner nodes of a
    /// spawned instance and changes that would form a cycle are left unchanged.
    ///
    /// ```no_run
    /// use mir_script::prelude::*;
    ///
    /// fn on_fixed_update(game: &mut Game) {
    ///     if let Some(shield) = game.prefab("Shield") {
    ///         if let Some(spawned) = game.spawn_prefab(shield).send() {
    ///             game.set_parent(spawned, Some(game.entity()));
    ///         }
    ///     }
    /// }
    /// ```
    pub fn set_parent(&mut self, entity: EntityId, parent: Option<EntityId>) {
        let (lo, hi) = id_halves(entity);
        let (parent_lo, parent_hi) = id_halves(parent.unwrap_or(EntityId(0)));
        unsafe { host_v2::set_parent(lo, hi, parent_lo, parent_hi) }
    }

    /// Return the parent of `entity` at the start of the tick, or `None` at the scene root.
    pub fn parent_of(&self, entity: EntityId) -> Option<EntityId> {
        let (lo, hi) = id_halves(entity);
        optional_id(unsafe { host_v2::parent(lo, hi, 0) }, unsafe {
            host_v2::parent(lo, hi, 1)
        })
    }
}

/// A prefab spawn being set up; see [`Game::spawn_prefab`].
#[must_use = "a spawn does nothing until it is sent"]
pub struct Spawn {
    prefab: PrefabId,
    position: [f32; 2],
    rotation: f32,
    velocity: Option<[f32; 2]>,
}

impl Spawn {
    /// Place the instance root at world position `(x, y)`, each within ±100000.
    pub fn at(mut self, x: f32, y: f32) -> Self {
        self.position = [x, y];
        self
    }

    /// Turn the instance root `radians` about Z, within ±1000.
    pub fn rotation(mut self, radians: f32) -> Self {
        self.rotation = radians;
        self
    }

    /// Start the root's body at velocity `(x, y)`, each within ±1000, instead of the
    /// prefab's initial velocity. `(0, 0)` starts it at rest. Without this call the root
    /// starts at the prefab's initial velocity.
    pub fn velocity(mut self, x: f32, y: f32) -> Self {
        self.velocity = Some([x, y]);
        self
    }

    /// Reserve the instance. It enters the world at the start of the next tick; its root ID
    /// is returned at once. Returns `None` when every instance the prefab declares is in
    /// use, the prefab declares no runtime instances or the project has no such prefab;
    /// the refusal is recorded as a [`EventKind::SpawnRejected`] event in this tick and
    /// reaches every entity's and system's `on_event` at the next tick. A reservation counts toward the callback's
    /// command limit, and a call past that limit fails the callback like any other command.
    pub fn send(self) -> Option<EntityId> {
        let (lo, hi) = id_halves(EntityId(self.prefab.0));
        let [x, y] = self.position;
        // NaN in both components asks for the prefab's initial velocity.
        let [vx, vy] = self.velocity.unwrap_or([f32::NAN; 2]);
        if unsafe { host_v2::spawn(lo, hi, x, y, self.rotation, vx, vy) } != 1 {
            return None;
        }
        optional_id(unsafe { host_v2::spawned(0) }, unsafe {
            host_v2::spawned(1)
        })
    }
}

/// Why a prefab spawn was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SpawnRejection {
    /// Every instance the prefab declares is in use.
    Capacity,
    /// The project has no prefab with that ID.
    UnknownPrefab,
    /// The prefab declares no runtime instances.
    NotSpawnable,
}

/// Number of [`Game::query`] calls in this instance; a [`Query`] reads the host's list only
/// while it is the latest.
static QUERIES: AtomicU32 = AtomicU32::new(0);

/// Entities that carry a component, from [`Game::query`], in scene order.
pub struct Query {
    len: usize,
    next: usize,
    generation: u32,
}

impl Query {
    /// Return how many entities the query found.
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Return the entity at `index`, or `None` past the end or after a later query started.
    pub fn get(&self, index: usize) -> Option<EntityId> {
        if index >= self.len || QUERIES.load(Relaxed) != self.generation {
            return None;
        }
        let index = index32(index);
        optional_id(unsafe { host_v2::query_entity(index, 0) }, unsafe {
            host_v2::query_entity(index, 1)
        })
    }
}

impl Iterator for Query {
    type Item = EntityId;

    fn next(&mut self) -> Option<EntityId> {
        let entity = self.get(self.next)?;
        self.next += 1;
        Some(entity)
    }
}

const PI: f64 = core::f64::consts::PI;
const FRAC_PI_2: f64 = core::f64::consts::FRAC_PI_2;

/// Sine and cosine without the standard library, accurate to about 1e-15 for moderate
/// angles. Wasm float arithmetic is deterministic, so every player gets the same result.
fn sin_cos(x: f64) -> (f64, f64) {
    let quarter = x / FRAC_PI_2;
    let k = (quarter + if quarter < 0. { -0.5 } else { 0.5 }) as i64;
    let r = x - k as f64 * FRAC_PI_2;
    let r2 = r * r;
    let (mut sin, mut cos, mut term_s, mut term_c) = (r, 1., r, 1.);
    for n in 1..9 {
        let n = n as f64;
        term_s *= -r2 / ((2. * n) * (2. * n + 1.));
        term_c *= -r2 / ((2. * n - 1.) * (2. * n));
        sin += term_s;
        cos += term_c;
    }
    match k.rem_euclid(4) {
        0 => (sin, cos),
        1 => (cos, -sin),
        2 => (-sin, -cos),
        _ => (-cos, sin),
    }
}

/// Arctangent of `t` for `|t| <= tan(π/8)`.
fn atan_small(t: f64) -> f64 {
    let t2 = t * t;
    let (mut sum, mut power) = (0., t);
    for n in 0..24 {
        sum += power / (2 * n + 1) as f64 * if n % 2 == 0 { 1. } else { -1. };
        power *= t2;
    }
    sum
}

fn atan(t: f64) -> f64 {
    let (sign, t) = if t < 0. { (-1., -t) } else { (1., t) };
    let value = if t > 1. {
        FRAC_PI_2 - atan(1. / t)
    } else if t > 0.414_213_562_373_095 {
        PI / 4. + atan_small((t - 1.) / (t + 1.))
    } else {
        atan_small(t)
    };
    sign * value
}

fn atan2(y: f64, x: f64) -> f64 {
    if x > 0. {
        atan(y / x)
    } else if x < 0. {
        atan(y / x) + if y < 0. { -PI } else { PI }
    } else if y > 0. {
        FRAC_PI_2
    } else if y < 0. {
        -FRAC_PI_2
    } else {
        0.
    }
}

/// A user event being filled in, from [`Game::emit`] or [`Game::emit_to`].
///
/// Each setter names a declared field. A field that does not exist, a value of another
/// type, or a value outside the field's limits rejects the callback. Nothing is queued
/// until [`UserEvent::send`].
#[must_use = "call send() to queue the user event"]
pub struct UserEvent<'a> {
    _game: core::marker::PhantomData<&'a mut Game>,
}

impl UserEvent<'_> {
    /// Set the `number` field `field`; finite and within ±1e9.
    pub fn number(self, field: &str, value: f64) -> Self {
        unsafe { host::user_event_number(field.as_ptr(), field.len(), value) };
        self
    }

    /// Set the `boolean` field `field`.
    pub fn boolean(self, field: &str, value: bool) -> Self {
        unsafe { host::user_event_boolean(field.as_ptr(), field.len(), i32::from(value)) };
        self
    }

    /// Set the `vec2` field `field`; each component finite and within ±1e9.
    pub fn vec2(self, field: &str, value: [f64; 2]) -> Self {
        unsafe { host::user_event_vec2(field.as_ptr(), field.len(), value[0], value[1]) };
        self
    }

    /// Set the `color` field `field`; each channel between 0 and 1.
    pub fn color(self, field: &str, value: [f32; 4]) -> Self {
        let [r, g, b, a] = value;
        unsafe { host::user_event_color(field.as_ptr(), field.len(), r, g, b, a) };
        self
    }

    /// Set the `entity` field `field`; `None` clears it.
    pub fn entity(self, field: &str, value: Option<EntityId>) -> Self {
        let (lo, hi) = id_halves(value.unwrap_or(EntityId(0)));
        unsafe { host::user_event_id(field.as_ptr(), field.len(), lo, hi) };
        self
    }

    /// Set the texture `asset` field `field`; `None` clears it.
    pub fn asset(self, field: &str, value: Option<AssetId>) -> Self {
        let (lo, hi) = id_halves(EntityId(value.map_or(0, |id| id.0)));
        unsafe { host::user_event_id(field.as_ptr(), field.len(), lo, hi) };
        self
    }

    /// Set a `string` field, an `enum` field (to one of its options) or a sound `asset` path
    /// (an empty string clears it). The text is at most 256 UTF-8 bytes.
    pub fn text(self, field: &str, value: &str) -> Self {
        unsafe { host::user_event_text(field.as_ptr(), field.len(), value.as_ptr(), value.len()) };
        self
    }

    /// Resize the list in `field` up to its declared maximum. Retained entries keep their
    /// values. New entries start at zero, false, empty, null, or the first enum option.
    pub fn resize_list(self, field: &str, len: usize) -> Self {
        unsafe { host::user_event_list_resize(field.as_ptr(), field.len(), index32(len)) };
        self
    }

    /// Set an existing entry in a list of numbers; finite and within ±1e9.
    pub fn number_at(self, field: &str, index: usize, value: f64) -> Self {
        unsafe { host::user_event_list_set_number(field.as_ptr(), field.len(), index32(index), value) };
        self
    }

    /// Set an existing entry in a list of booleans.
    pub fn boolean_at(self, field: &str, index: usize, value: bool) -> Self {
        unsafe { host::user_event_list_set_boolean(field.as_ptr(), field.len(), index32(index), i32::from(value)) };
        self
    }

    /// Set an existing entry in a list of entities, with `None` for a null entry.
    pub fn entity_at(self, field: &str, index: usize, value: Option<EntityId>) -> Self {
        self.set_list_id(field, index, 0, value.map_or(0, |id| id.0))
    }

    /// Set an existing entry in a list of texture assets, with `None` for a null entry.
    pub fn asset_at(self, field: &str, index: usize, value: Option<AssetId>) -> Self {
        self.set_list_id(field, index, 1, value.map_or(0, |id| id.0))
    }

    fn set_list_id(self, field: &str, index: usize, kind: u32, id: u128) -> Self {
        let (lo, hi) = id_halves(EntityId(id));
        unsafe { host::user_event_list_set_id(field.as_ptr(), field.len(), index32(index), kind, lo, hi) };
        self
    }

    /// Set an existing string, enum option or sound path entry. The value takes at most
    /// 256 UTF-8 bytes. An empty sound path clears the entry.
    pub fn text_at(self, field: &str, index: usize, value: &str) -> Self {
        unsafe {
            host::user_event_list_set_text(field.as_ptr(), field.len(), index32(index), value.as_ptr(), value.len())
        };
        self
    }

    /// Queue the event for delivery on the next tick. Returns `false`, dropping the event,
    /// when this tick already holds 256 user events or 32 KiB of payload.
    pub fn send(self) -> bool {
        unsafe { host::user_event_send() != 0 }
    }
}

fn index32(index: usize) -> u32 {
    u32::try_from(index).unwrap_or(u32::MAX)
}

/// The kind of event delivered to a script this step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum EventKind {
    /// An input action was pressed or released.
    ActionChanged,
    /// A player reached a goal.
    GoalReached,
    /// The session unlocked an achievement for a goal.
    AchievementUnlocked,
    /// The configured player began overlapping a pressure plate.
    PressurePlateEntered,
    /// The configured player stopped overlapping a pressure plate.
    PressurePlateExited,
    /// A door became passable.
    DoorOpened,
    /// A door became solid.
    DoorClosed,
    /// A body started overlapping a sensor; see [`Event::sensor`] and [`Event::sensor_target`].
    SensorEntered,
    /// A body stopped overlapping a sensor; see [`Event::sensor`] and [`Event::sensor_target`].
    SensorExited,
    /// A gameplay signal was raised; see [`Event::signal`].
    Signal,
    /// A pooled entity was spawned; see [`Event::pooled_entity`] and [`Event::spawn_prototype`].
    Spawned,
    /// An entity was removed; see [`Event::pooled_entity`].
    Despawned,
    /// Two bodies started touching; see [`Event::collision_bodies`].
    CollisionStarted,
    /// Two bodies stopped touching; see [`Event::collision_bodies`].
    CollisionEnded,
    /// A script emitted a declared user event; see [`Event::user`].
    User,
    /// A prefab spawn was refused; see [`Event::rejected_prefab`] and
    /// [`Event::spawn_rejection`].
    SpawnRejected,
    /// An event this SDK version does not know.
    Other,
}

/// A handle into the current callback's event list. Read it before the callback returns.
#[derive(Clone, Copy)]
pub struct Event(usize);

impl Event {
    /// Return the event kind so you can choose its fields.
    pub fn kind(self) -> EventKind {
        match unsafe { host::event_kind(self.0) } {
            0 | 1 => EventKind::ActionChanged,
            2 => EventKind::GoalReached,
            4 => EventKind::PressurePlateEntered,
            5 => EventKind::PressurePlateExited,
            6 => EventKind::DoorOpened,
            7 => EventKind::DoorClosed,
            8 => EventKind::SensorEntered,
            9 => EventKind::SensorExited,
            10 => EventKind::Signal,
            11 => EventKind::Spawned,
            12 => EventKind::Despawned,
            3 => EventKind::AchievementUnlocked,
            13 => EventKind::CollisionStarted,
            14 => EventKind::CollisionEnded,
            15 => EventKind::User,
            16 => EventKind::SpawnRejected,
            _ => EventKind::Other,
        }
    }

    /// Return the new held state if this event changed the named action, or `None` otherwise.
    pub fn action(self, name: &str) -> Option<bool> {
        optional_bool(unsafe { host::event_action(self.0, name.as_ptr(), name.len()) })
    }

    /// Return the player UUID from a goal or pressure-plate event, or `None` otherwise.
    pub fn player(self) -> Option<EntityId> {
        self.entity_part(0)
    }

    /// Return the goal UUID from a goal or achievement event, or `None` otherwise.
    pub fn goal(self) -> Option<EntityId> {
        self.entity_part(1)
    }

    /// Return the plate UUID from an enter or exit event, or `None` otherwise.
    pub fn plate(self) -> Option<EntityId> {
        self.entity_part(2)
    }

    /// Return the door UUID from an open or close event, or `None` otherwise.
    pub fn door(self) -> Option<EntityId> {
        self.entity_part(3)
    }

    /// Return the sensor UUID from a sensor event, or `None` otherwise.
    pub fn sensor(self) -> Option<EntityId> {
        self.entity_part(4)
    }

    /// Read the two rigid bodies in stable UUID order for a collision event.
    pub fn collision_bodies(self) -> Option<[EntityId; 2]> {
        Some([self.entity_part(8)?, self.entity_part(9)?])
    }

    /// Read contact geometry from a physics v2 collision start. Collision
    /// ends, sensor events, v1 and other events return `None`.
    pub fn contact(self) -> Option<ContactInfo> {
        let mut values = [0f32; 5];
        let present = unsafe { host_v2::event_contact(self.0, values.as_mut_ptr()) };
        let [x, y, nx, ny, impulse] = values;
        (present != 0).then_some(ContactInfo {
            point: [x, y],
            normal: [nx, ny],
            impulse,
        })
    }

    /// Return the body that entered or left the sensor from a sensor event, or `None` otherwise.
    pub fn sensor_target(self) -> Option<EntityId> {
        self.entity_part(5)
    }

    /// Return the channel of a signal event, or `None` otherwise.
    pub fn signal(self) -> Option<u16> {
        u16::try_from(unsafe { host::event_signal(self.0) }).ok()
    }

    /// Return the spawned or removed entity from a spawn or despawn event, or `None` otherwise.
    pub fn pooled_entity(self) -> Option<EntityId> {
        self.entity_part(6)
    }

    /// Return the prototype a spawned entity was copied from (the prefab ID for a prefab
    /// spawn), or `None` otherwise.
    pub fn spawn_prototype(self) -> Option<EntityId> {
        self.entity_part(7)
    }

    /// Return the prefab a refused spawn named, or `None` for another event.
    ///
    /// ```no_run
    /// use mir_script::prelude::*;
    ///
    /// fn on_event(game: &mut Game, event: Event) {
    ///     if event.kind() == EventKind::SpawnRejected
    ///         && event.spawn_rejection() == Some(SpawnRejection::Capacity)
    ///         && event.rejected_prefab() == game.prefab("Bullet")
    ///     {
    ///         game.set_state(0, 1.0);
    ///     }
    /// }
    /// ```
    pub fn rejected_prefab(self) -> Option<PrefabId> {
        self.entity_part(10).map(|id| PrefabId(id.0))
    }

    /// Return why a spawn was refused, or `None` for another event.
    pub fn spawn_rejection(self) -> Option<SpawnRejection> {
        match unsafe { host_v2::event_spawn_rejected_reason(self.0) } {
            0 => Some(SpawnRejection::Capacity),
            1 => Some(SpawnRejection::UnknownPrefab),
            2 => Some(SpawnRejection::NotSpawnable),
            _ => None,
        }
    }

    /// Whether this is the user event `name` and it was broadcast or addressed to the entity
    /// this callback is processing.
    ///
    /// ```no_run
    /// use mir_script::prelude::*;
    ///
    /// fn on_fixed_update(game: &mut Game) {
    ///     for event in game.events() {
    ///         if event.user("door_bell") {
    ///             let volume = event.user_number("volume").unwrap_or(1.0);
    ///             let _ = volume;
    ///         }
    ///     }
    /// }
    /// ```
    pub fn user(self, name: &str) -> bool {
        unsafe { host::event_user_is(self.0, name.as_ptr(), name.len()) == 1 }
    }

    /// Return the `number` field `field` of a user event delivered to this entity, or `None`
    /// when `field` has another type.
    pub fn user_number(self, field: &str) -> Option<f64> {
        let value = unsafe { host::event_user_number(self.0, field.as_ptr(), field.len()) };
        (!value.is_nan()).then_some(value)
    }

    /// Return the `boolean` field `field` of a user event delivered to this entity, or `None`
    /// when `field` has another type.
    pub fn user_boolean(self, field: &str) -> Option<bool> {
        optional_bool(unsafe { host::event_user_boolean(self.0, field.as_ptr(), field.len()) })
    }

    /// Return the `vec2` field `field` of a user event delivered to this entity, or `None` when
    /// `field` has another type.
    pub fn user_vec2(self, field: &str) -> Option<[f64; 2]> {
        let at =
            |k| unsafe { host::event_user_number_at(self.0, field.as_ptr(), field.len(), 0, k) };
        let x = at(0);
        (!x.is_nan()).then(|| [x, at(1)])
    }

    /// Return the `color` field `field` of a user event delivered to this entity, or `None` when
    /// `field` has another type.
    pub fn user_color(self, field: &str) -> Option<[f32; 4]> {
        let at =
            |k| unsafe { host::event_user_number_at(self.0, field.as_ptr(), field.len(), 1, k) };
        let r = at(0);
        (!r.is_nan()).then(|| [r as f32, at(1) as f32, at(2) as f32, at(3) as f32])
    }

    /// Return the `entity` field `field` of a user event delivered to this entity, or `None`
    /// when it is empty or `field` has another type.
    pub fn user_entity(self, field: &str) -> Option<EntityId> {
        self.user_id(field, 0)
    }

    /// Return the texture `asset` field `field` of a user event delivered to this entity, or
    /// `None` when it is empty or `field` has another type.
    pub fn user_asset(self, field: &str) -> Option<AssetId> {
        self.user_id(field, 1).map(|id| AssetId(id.0))
    }

    fn user_id(self, field: &str, kind: u32) -> Option<EntityId> {
        let part = |half| unsafe {
            host::event_user_id_part(self.0, field.as_ptr(), field.len(), kind, half)
        };
        optional_id(part(0), part(1))
    }

    /// Return a `string` field, the option of an `enum` field, or a sound `asset` path of a
    /// user event delivered to this entity, or `None` (also for an empty sound field).
    pub fn user_text(self, field: &str) -> Option<Text> {
        let mut out = Text {
            bytes: [0; 4096],
            len: 0,
        };
        let n = unsafe {
            host::event_user_text(
                self.0,
                field.as_ptr(),
                field.len(),
                out.bytes.as_mut_ptr(),
                out.bytes.len(),
            )
        };
        out.len = usize::try_from(n).ok()?;
        (out.len <= out.bytes.len()).then_some(out)
    }

    /// Return the length of a list in a user event delivered to this entity.
    pub fn user_list_len(self, field: &str) -> Option<usize> {
        usize::try_from(unsafe { host::event_user_list_len(self.0, field.as_ptr(), field.len()) }).ok()
    }

    /// Return a number in a delivered user event's list, or `None` if absent.
    pub fn user_number_at(self, field: &str, index: usize) -> Option<f64> {
        let value = unsafe { host::event_user_list_number(self.0, field.as_ptr(), field.len(), index32(index)) };
        (!value.is_nan()).then_some(value)
    }

    /// Return a boolean in a delivered user event's list, or `None` if absent.
    pub fn user_boolean_at(self, field: &str, index: usize) -> Option<bool> {
        optional_bool(unsafe { host::event_user_list_boolean(self.0, field.as_ptr(), field.len(), index32(index)) })
    }

    /// Return an entity in a delivered user event's list, or `None` if empty or absent.
    pub fn user_entity_at(self, field: &str, index: usize) -> Option<EntityId> {
        self.user_list_id(field, index, 0)
    }

    /// Return a texture in a delivered user event's list, or `None` if empty or absent.
    pub fn user_asset_at(self, field: &str, index: usize) -> Option<AssetId> {
        self.user_list_id(field, index, 1).map(|id| AssetId(id.0))
    }

    fn user_list_id(self, field: &str, index: usize, kind: u32) -> Option<EntityId> {
        let part = |half| unsafe {
            host::event_user_list_id_part(self.0, field.as_ptr(), field.len(), index32(index), kind, half)
        };
        optional_id(part(0), part(1))
    }

    /// Return a string, enum option or sound path from a delivered user event's list.
    /// Empty sound paths, inaccessible events and absent entries return `None`.
    pub fn user_text_at(self, field: &str, index: usize) -> Option<Text> {
        let mut out = Text { bytes: [0; 4096], len: 0 };
        let n = unsafe {
            host::event_user_list_text(self.0, field.as_ptr(), field.len(), index32(index), out.bytes.as_mut_ptr(), out.bytes.len())
        };
        out.len = usize::try_from(n).ok()?;
        (out.len <= out.bytes.len()).then_some(out)
    }

    /// Return the entity whose callback emitted a user event delivered to this entity, or `None`
    /// otherwise.
    pub fn sender(self) -> Option<EntityId> {
        optional_id(
            unsafe { host::event_user_party_part(self.0, 0, 0) },
            unsafe { host::event_user_party_part(self.0, 0, 1) },
        )
    }

    /// Return the entity a user event delivered to this entity is addressed to, or `None` for a
    /// broadcast or another event.
    pub fn target(self) -> Option<EntityId> {
        optional_id(
            unsafe { host::event_user_party_part(self.0, 1, 0) },
            unsafe { host::event_user_party_part(self.0, 1, 1) },
        )
    }

    fn entity_part(self, kind: i32) -> Option<EntityId> {
        optional_id(unsafe { host::event_part(self.0, kind, 0) }, unsafe {
            host::event_part(self.0, kind, 1)
        })
    }
}

fn optional_bool(value: i32) -> Option<bool> {
    match value {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

fn join_id(lo: u64, hi: u64) -> u128 {
    u128::from(lo) | (u128::from(hi) << 64)
}
fn id_halves(id: EntityId) -> (u64, u64) {
    (id.0 as u64, (id.0 >> 64) as u64)
}
fn optional_id(lo: u64, hi: u64) -> Option<EntityId> {
    let id = join_id(lo, hi);
    (id != 0).then_some(EntityId(id))
}

#[doc(hidden)]
pub mod __private {
    use super::{Event, Game};
    pub fn dispatch(x: f32, y: f32, dt: f32, flags: i32, callback: fn(&mut Game)) {
        callback(&mut Game { x, y, dt, flags });
    }
    pub fn dispatch_lifecycle(x: f32, y: f32, dt: f32, flags: i32, callback: fn(&mut Game)) {
        callback(&mut Game { x, y, dt, flags });
    }
    pub fn dispatch_event(
        x: f32,
        y: f32,
        dt: f32,
        flags: i32,
        index: i32,
        callback: fn(&mut Game, Event),
    ) {
        callback(&mut Game { x, y, dt, flags }, Event(index as usize));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn angle_helpers_match_reference_values() {
        for x in [-7.0f64, -3.0, -1.2, -0.3, 0.0, 0.4, 1.0, 2.5, 3.1, 6.0] {
            let (s, c) = sin_cos(x);
            assert!((s - libm_sin(x)).abs() < 1e-12, "sin {x}");
            assert!((c - libm_sin(x + FRAC_PI_2)).abs() < 1e-12, "cos {x}");
            let angle = atan2(s, c);
            let wrapped = (x + PI).rem_euclid(2. * PI) - PI;
            assert!(
                (angle - wrapped).abs() < 1e-9,
                "atan2 {x}: {angle} vs {wrapped}"
            );
        }
    }

    /// Reference sine from a long Taylor series around the nearest multiple of 2π.
    fn libm_sin(x: f64) -> f64 {
        let r = x - (x / (2. * PI)).round_ties_even() * 2. * PI;
        let (mut sum, mut term) = (0., r);
        for n in 0..40 {
            sum += term;
            term *= -r * r / ((2 * n + 2) as f64 * (2 * n + 3) as f64);
        }
        sum
    }
}
