//! Game time: the time scale, the clocks, timers and tweens.
//!
//! The fixed tick stays at 60 Hz. The time scale is world state in thousandths
//! (0 to 4000, 1000 by default) that multiplies the game-time interval the tick passes to
//! physics, scripts, animation and the game clock. Input and the replay's tick numbers are
//! not scaled. Timers and tweens count whole thousandths of a tick on one of two clocks:
//! [`Clock::Game`] advances by the time scale each tick and stops while it is 0 (paused);
//! [`Clock::Real`] advances by one tick every tick.
//!
//! Everything a timer or tween computes comes from integers in closed form, and easing
//! curves are polynomials evaluated in `f64`, so the same inputs give the same values on
//! every platform, native and `wasm32` alike.
use crate::{Project, Scene, validate_identifier};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use uuid::Uuid;

/// Largest time scale; game time runs at most four times as fast as real time.
pub const MAX_TIME_SCALE: f32 = 4.0;
/// [`MAX_TIME_SCALE`] in thousandths.
pub const MAX_TIME_SCALE_MILLI: u16 = 4000;
/// The default time scale, 1, in thousandths.
pub const DEFAULT_TIME_SCALE_MILLI: u16 = 1000;
/// Longest timer or tween in ticks: one hour at 60 Hz.
pub const MAX_TIME_TICKS: u32 = 216_000;
/// Most timer definitions a project may declare.
pub const MAX_TIMER_DEFINITIONS: usize = 256;
/// Most running timers a project may reserve per scene world.
pub const MAX_RUNNING_TIMERS: u16 = 1024;
/// Most running tweens a project may reserve per scene world.
pub const MAX_RUNNING_TWEENS: u16 = 1024;

/// Converts a time scale to thousandths, the form the runtime keeps. Returns `None` for
/// values that are not finite, negative (including `-0.0`) or above [`MAX_TIME_SCALE`].
pub fn quantize_time_scale(scale: f32) -> Option<u16> {
    (scale.is_finite() && !scale.is_sign_negative() && scale <= MAX_TIME_SCALE)
        .then(|| (scale * 1000.).round() as u16)
}

/// Which clock a timer, tween, sequence or logic graph counts on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Clock {
    /// Scaled game time: advances by the time scale every tick and stops while paused.
    #[default]
    Game,
    /// Real time: advances by one tick every tick, also while the game is paused.
    Real,
}

impl Clock {
    /// Whether this is [`Clock::Game`], the default that files leave out.
    pub fn is_game(&self) -> bool {
        *self == Self::Game
    }
}

/// Shape of a tween's progress over its length, applied to the linear progress `p` in 0..=1.
///
/// Every curve is a polynomial, so it gives the same `f64` result on every platform. Each
/// returns exactly 0 at `p = 0` and exactly 1 at `p = 1`; the back curves overshoot in
/// between.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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
    /// Pulls back below the start before moving to the end (overshoot constant 1.70158).
    BackIn,
    /// Overshoots past the end before settling on it (overshoot constant 1.70158).
    BackOut,
}

impl Easing {
    /// Every easing in declaration order; scripts name an easing by its index here.
    pub const ALL: [Self; 15] = [
        Self::Linear,
        Self::Hold,
        Self::SmoothStep,
        Self::SmootherStep,
        Self::QuadIn,
        Self::QuadOut,
        Self::QuadInOut,
        Self::CubicIn,
        Self::CubicOut,
        Self::CubicInOut,
        Self::QuartIn,
        Self::QuartOut,
        Self::QuartInOut,
        Self::BackIn,
        Self::BackOut,
    ];

    /// The serialized name, such as `quad_in_out`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Linear => "linear",
            Self::Hold => "hold",
            Self::SmoothStep => "smooth_step",
            Self::SmootherStep => "smoother_step",
            Self::QuadIn => "quad_in",
            Self::QuadOut => "quad_out",
            Self::QuadInOut => "quad_in_out",
            Self::CubicIn => "cubic_in",
            Self::CubicOut => "cubic_out",
            Self::CubicInOut => "cubic_in_out",
            Self::QuartIn => "quart_in",
            Self::QuartOut => "quart_out",
            Self::QuartInOut => "quart_in_out",
            Self::BackIn => "back_in",
            Self::BackOut => "back_out",
        }
    }

    /// Eased progress for linear progress `p`; `p` is clamped to 0..=1 first.
    pub fn apply(self, p: f64) -> f64 {
        if p.is_nan() || p <= 0. {
            return 0.;
        }
        if p >= 1. {
            return 1.;
        }
        const C1: f64 = 1.70158;
        const C3: f64 = C1 + 1.;
        let q = 1. - p;
        // In-out curves mirror the in curve: `r` runs 0..1 over each half.
        let half = |power: i32| {
            if p < 0.5 {
                let r = 2. * p;
                0.5 * pow(r, power)
            } else {
                let r = 2. * q;
                1. - 0.5 * pow(r, power)
            }
        };
        match self {
            Self::Linear => p,
            Self::Hold => 0.,
            Self::SmoothStep => p * p * (3. - 2. * p),
            Self::SmootherStep => p * p * p * (p * (6. * p - 15.) + 10.),
            Self::QuadIn => p * p,
            Self::QuadOut => 1. - q * q,
            Self::QuadInOut => half(2),
            Self::CubicIn => p * p * p,
            Self::CubicOut => 1. - q * q * q,
            Self::CubicInOut => half(3),
            Self::QuartIn => p * p * p * p,
            Self::QuartOut => 1. - q * q * q * q,
            Self::QuartInOut => half(4),
            Self::BackIn => p * p * (C3 * p - C1),
            Self::BackOut => 1. - q * q * (C3 * q - C1),
        }
    }
}

/// `x` to a small positive integer power by repeated multiplication.
fn pow(x: f64, power: i32) -> f64 {
    (0..power).fold(1., |acc, _| acc * x)
}

/// An identifier stored inline (at most 64 bytes), so the cue and graph types that hold it
/// stay `Copy`. It serializes as a string and must pass [`validate_identifier`].
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Ident {
    bytes: [u8; 64],
    len: u8,
}

impl Ident {
    /// Makes an identifier from `name`; fails when `name` is not a valid identifier.
    pub fn new(name: &str) -> Result<Self, String> {
        Self::try_name(name).map_err(String::from)
    }

    pub(crate) fn try_name(name: &str) -> Result<Self, &'static str> {
        crate::scene::validate_identifier_ref(name)?;
        let mut bytes = [0; 64];
        bytes[..name.len()].copy_from_slice(name.as_bytes());
        Ok(Self {
            bytes,
            len: name.len() as u8,
        })
    }

    /// The identifier text.
    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes[..usize::from(self.len)]).unwrap_or_default()
    }
}

impl std::fmt::Debug for Ident {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self.as_str(), f)
    }
}

impl std::fmt::Display for Ident {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for Ident {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Ident {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        Self::new(&name).map_err(serde::de::Error::custom)
    }
}

/// A project timer. Starting it schedules its user event `ticks` ticks of its clock later;
/// a repeating timer then fires again every `ticks` ticks until it is cancelled.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimerDefinition {
    /// Stable non-nil identifier, unique among the project's timers.
    pub id: Uuid,
    /// Identifier unique among the project's timers; scripts start the timer by this name.
    pub name: String,
    /// Ticks from start to expiry, 1 to [`MAX_TIME_TICKS`].
    pub ticks: u32,
    /// Whether the timer fires again every `ticks` ticks; defaults to `false`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub repeat: bool,
    /// Clock the timer counts on; defaults to [`Clock::Game`].
    #[serde(default, skip_serializing_if = "Clock::is_game")]
    pub clock: Clock,
    /// Declared user event sent on expiry with its declared field defaults. The sender is
    /// the nil entity and the target is the entity the timer was started for, if any.
    pub event: String,
}

/// Running timer and tween capacities of one scene world, reserved when the world loads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TimeSettings {
    /// Timers that may run at once, 1 to [`MAX_RUNNING_TIMERS`]; 32 by default. Reserved
    /// only when the project declares timers.
    pub timers: u16,
    /// Tweens that may run at once, 1 to [`MAX_RUNNING_TWEENS`]; 64 by default.
    pub tweens: u16,
}

impl Default for TimeSettings {
    fn default() -> Self {
        Self {
            timers: 32,
            tweens: 64,
        }
    }
}

impl TimeSettings {
    /// Whether both capacities keep their defaults, so files leave the settings out.
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Checks both capacities against their engine maxima.
    pub fn validate(&self) -> Result<(), String> {
        for (name, value, max) in [
            ("timers", self.timers, MAX_RUNNING_TIMERS),
            ("tweens", self.tweens, MAX_RUNNING_TWEENS),
        ] {
            if !(1..=max).contains(&value) {
                return Err(format!(
                    "time.{name} must be between 1 and {max} (got {value})"
                ));
            }
        }
        Ok(())
    }
}

/// What a tween animates. Entity targets name an entity of the scene the cue or graph
/// belongs to (scripts may also name spawned entities).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TweenTarget {
    /// Position: XY in 2D projects, XYZ in 3D. Entities with a body or player controller
    /// are refused.
    Position {
        /// Entity to move.
        entity: Uuid,
    },
    /// Rotation: the Z angle in radians (one value) in 2D projects, a unit quaternion
    /// `[x, y, z, w]` blended by normalized lerp in 3D. Bodies are refused.
    Rotation {
        /// Entity to rotate.
        entity: Uuid,
    },
    /// Scale: XY in 2D projects, XYZ in 3D, each value above 0. Bodies are refused.
    Scale {
        /// Entity to scale.
        entity: Uuid,
    },
    /// Sprite color as RGBA in 0..=1, applied like a script's `set_tint`.
    Color {
        /// Entity with a visual.
        entity: Uuid,
    },
    /// Opacity of a light in 0..=1, the value a light cue sets.
    LightOpacity {
        /// Entity with a light.
        entity: Uuid,
    },
    /// A `number`, `vec2` or `color` field of a project component on the entity. Standard
    /// (`mir.`) component fields are not tweenable yet.
    Field {
        /// Entity that carries the component.
        entity: Uuid,
        /// Project component name.
        component: Ident,
        /// Field of that component.
        field: Ident,
    },
    /// The time scale, 0 to [`MAX_TIME_SCALE`]. Always counts on the real clock, so a slow
    /// motion ramp does not freeze itself; each value applies from the next tick.
    TimeScale,
}

impl TweenTarget {
    /// The entity the tween writes, or `None` for [`TweenTarget::TimeScale`].
    pub fn entity(&self) -> Option<Uuid> {
        match *self {
            Self::Position { entity }
            | Self::Rotation { entity }
            | Self::Scale { entity }
            | Self::Color { entity }
            | Self::LightOpacity { entity }
            | Self::Field { entity, .. } => Some(entity),
            Self::TimeScale => None,
        }
    }

    /// The component this tween writes a field of, if any.
    pub fn component(&self) -> Option<(&str, &str)> {
        match self {
            Self::Field {
                component, field, ..
            } => Some((component.as_str(), field.as_str())),
            _ => None,
        }
    }

    /// Index of the property in the script ABI (`tween_begin`): position 0, rotation 1,
    /// scale 2, color 3, light opacity 4, component field 5, time scale 6.
    pub fn property(&self) -> u32 {
        match self {
            Self::Position { .. } => 0,
            Self::Rotation { .. } => 1,
            Self::Scale { .. } => 2,
            Self::Color { .. } => 3,
            Self::LightOpacity { .. } => 4,
            Self::Field { .. } => 5,
            Self::TimeScale => 6,
        }
    }

    /// Replaces the entity, keeping the property.
    pub fn with_entity(self, id: Uuid) -> Self {
        match self {
            Self::Position { .. } => Self::Position { entity: id },
            Self::Rotation { .. } => Self::Rotation { entity: id },
            Self::Scale { .. } => Self::Scale { entity: id },
            Self::Color { .. } => Self::Color { entity: id },
            Self::LightOpacity { .. } => Self::LightOpacity { entity: id },
            Self::Field {
                component, field, ..
            } => Self::Field {
                entity: id,
                component,
                field,
            },
            Self::TimeScale => Self::TimeScale,
        }
    }
}

/// A tween: moves one property from a start value to an end value over `ticks` ticks along
/// an easing curve. The value at each tick is computed from the start tick in closed form.
/// Starting a tween on a property that already has one replaces it.
///
/// `from` and `to` hold up to four numbers; JSON may give a single number or an array of 1
/// to 4 numbers, and missing values are 0. How many are used depends on the target.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TweenSpec {
    /// What the tween animates.
    pub target: TweenTarget,
    /// Start value; `None` (the default) starts from the property's value when the tween
    /// starts.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "optional_values"
    )]
    pub from: Option<[f32; 4]>,
    /// End value, written exactly on the last tick.
    #[serde(deserialize_with = "values")]
    pub to: [f32; 4],
    /// Length in ticks of the clock, 1 to [`MAX_TIME_TICKS`].
    pub ticks: u32,
    /// Progress curve; defaults to [`Easing::Linear`].
    #[serde(default, skip_serializing_if = "is_linear")]
    pub easing: Easing,
    /// Clock the tween counts on; defaults to [`Clock::Game`]. Time scale tweens always
    /// use [`Clock::Real`].
    #[serde(default, skip_serializing_if = "Clock::is_game")]
    pub clock: Clock,
}

fn is_linear(easing: &Easing) -> bool {
    *easing == Easing::Linear
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Values {
    One(f32),
    Many(Vec<f32>),
}

impl Values {
    fn into_array<E: serde::de::Error>(self) -> Result<[f32; 4], E> {
        let mut out = [0.; 4];
        match self {
            Self::One(value) => out[0] = value,
            Self::Many(values) => {
                if values.is_empty() || values.len() > 4 {
                    return Err(E::custom("tween values hold 1 to 4 numbers"));
                }
                out[..values.len()].copy_from_slice(&values);
            }
        }
        Ok(out)
    }
}

fn values<'de, D: Deserializer<'de>>(deserializer: D) -> Result<[f32; 4], D::Error> {
    Values::deserialize(deserializer)?.into_array()
}

fn optional_values<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<[f32; 4]>, D::Error> {
    Option::<Values>::deserialize(deserializer)?
        .map(Values::into_array)
        .transpose()
}

impl TweenSpec {
    /// The clock the tween actually counts on: [`Clock::Real`] for time scale tweens.
    pub fn effective_clock(&self) -> Clock {
        if self.target == TweenTarget::TimeScale {
            Clock::Real
        } else {
            self.clock
        }
    }
}

/// How many values a property uses, and the range each must stay in.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Arity {
    pub count: usize,
    pub min: f32,
    pub max: f32,
}

/// Value count and range of a target in a 2D or 3D project. Field targets take the count of
/// the field's type, passed in `field`.
pub(crate) fn arity(
    target: &TweenTarget,
    two_dimensional: bool,
    field: Option<&crate::FieldType>,
) -> Option<Arity> {
    let dims = if two_dimensional { 2 } else { 3 };
    let arity = |count, min, max| Some(Arity { count, min, max });
    match target {
        TweenTarget::Position { .. } => arity(dims, -1_000_000., 1_000_000.),
        TweenTarget::Rotation { .. } if two_dimensional => arity(1, -100_000., 100_000.),
        TweenTarget::Rotation { .. } => arity(4, -1., 1.),
        TweenTarget::Scale { .. } => arity(dims, 0.0001, 10_000.),
        TweenTarget::Color { .. } => arity(4, 0., 1.),
        TweenTarget::LightOpacity { .. } => arity(1, 0., 1.),
        TweenTarget::TimeScale => arity(1, 0., MAX_TIME_SCALE),
        TweenTarget::Field { .. } => match field? {
            crate::FieldType::Number => arity(1, -1_000_000_000., 1_000_000_000.),
            crate::FieldType::Vec2 => arity(2, -1_000_000_000., 1_000_000_000.),
            crate::FieldType::Color => arity(4, 0., 1.),
            _ => None,
        },
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum TweenValueError {
    #[error("tween length must be 1 to {MAX_TIME_TICKS} ticks")]
    Length,
    #[error("tween values must be finite and within {0} to {1}")]
    Range(f32, f32),
    #[error("a rotation quaternion must not be zero")]
    ZeroRotation,
}

/// Checks the tween's length and values against what its target accepts.
pub(crate) fn check_values(spec: &TweenSpec, arity: Arity) -> Result<(), TweenValueError> {
    if !(1..=MAX_TIME_TICKS).contains(&spec.ticks) {
        return Err(TweenValueError::Length);
    }
    for values in std::iter::once(spec.to).chain(spec.from) {
        if !values[..arity.count]
            .iter()
            .all(|v| v.is_finite() && (arity.min..=arity.max).contains(v))
        {
            return Err(TweenValueError::Range(arity.min, arity.max));
        }
        if arity.count == 4 && arity.min == -1. {
            let length: f32 = values.iter().map(|v| v * v).sum();
            if length < 1e-6 {
                return Err(TweenValueError::ZeroRotation);
            }
        }
    }
    Ok(())
}

/// Checks a tween authored in a cue or logic graph against the world of `scene`: the target entity
/// exists and has what the property needs, transform targets have no body, a field target
/// names a `number`, `vec2` or `color` field of a project component on the entity, and the
/// values suit the property.
pub fn validate_tween(project: &Project, scene: &Scene, spec: &TweenSpec) -> Result<(), String> {
    let entity = match spec.target.entity() {
        Some(id) => Some(
            crate::scene_graph::authored_target(project, scene, id)
                .ok_or_else(|| format!("tween target {id} is not in the scene"))?,
        ),
        None => None,
    };
    let mut field = None;
    match (&spec.target, entity) {
        (
            TweenTarget::Position { .. } | TweenTarget::Rotation { .. } | TweenTarget::Scale { .. },
            Some(entity),
        ) if entity.body.is_some() || entity.player_controller.is_some() => {
            return Err(format!(
                "{}: entities with a body move by physics; tween a child without a body instead",
                entity.name
            ));
        }
        (TweenTarget::Color { .. }, Some(entity)) if entity.visual.is_none() => {
            return Err(format!("{}: color tweens need a visual", entity.name));
        }
        (TweenTarget::LightOpacity { .. }, Some(entity)) if entity.light.is_none() => {
            return Err(format!("{}: light tweens need a light", entity.name));
        }
        (
            TweenTarget::Field {
                component,
                field: name,
                ..
            },
            Some(entity),
        ) => {
            let definition = project.components.get(component.as_str()).ok_or_else(|| {
                format!(
                    "unknown component {component}; only project component fields can be tweened"
                )
            })?;
            if !entity.components.contains_key(component.as_str()) {
                return Err(format!("{}: has no component {component}", entity.name));
            }
            let spec = definition
                .fields
                .get(name.as_str())
                .ok_or_else(|| format!("unknown field {component}.{name}"))?;
            field = Some(&spec.kind);
        }
        _ => {}
    }
    let arity = arity(&spec.target, project.settings.two_dimensional, field)
        .ok_or_else(|| "only number, vec2 and color component fields can be tweened".to_owned())?;
    check_values(spec, arity).map_err(|e| e.to_string())
}

/// Checks the project's timer definitions: unique non-nil IDs, unique identifier names,
/// lengths in range and declared events.
pub(crate) fn validate_timers(project: &Project) -> Result<(), String> {
    if project.timers.len() > MAX_TIMER_DEFINITIONS {
        return Err(format!(
            "A project may declare at most {MAX_TIMER_DEFINITIONS} timers"
        ));
    }
    let mut ids = std::collections::BTreeSet::new();
    let mut names = std::collections::BTreeSet::new();
    for timer in &project.timers {
        validate_identifier(&timer.name)
            .map_err(|error| format!("Timer {}: {error}", timer.name))?;
        if timer.id.is_nil() || !ids.insert(timer.id) || !names.insert(timer.name.as_str()) {
            return Err(format!("Invalid or duplicate timer {}", timer.name));
        }
        if !(1..=MAX_TIME_TICKS).contains(&timer.ticks) {
            return Err(format!(
                "Timer {}: ticks must be 1 to {MAX_TIME_TICKS}",
                timer.name
            ));
        }
        if !project.events.contains_key(&timer.event) {
            return Err(format!(
                "Timer {}: user event {} is not declared",
                timer.name, timer.event
            ));
        }
    }
    Ok(())
}

/// `sin` and `cos` of `x` from IEEE basic operations only, so the result is the same on
/// every platform (std's versions call the platform's math library). Accurate to a few
/// ULP for `|x|` up to about 10⁵.
pub(crate) fn sin_cos(x: f64) -> (f64, f64) {
    const FRAC_PI_2_HI: f64 = std::f64::consts::FRAC_PI_2;
    const FRAC_PI_2_LO: f64 = 6.123_233_995_736_766e-17;
    let k = (x / FRAC_PI_2_HI).round();
    let r = (x - k * FRAC_PI_2_HI) - k * FRAC_PI_2_LO;
    let r2 = r * r;
    // Taylor series on |r| <= π/4; the terms past these are below 1e-17.
    let mut sin = 0.;
    let mut cos = 0.;
    let mut term_s = r;
    let mut term_c = 1.;
    for n in 0..11 {
        sin += term_s;
        cos += term_c;
        let a = f64::from(2 * n + 2);
        let b = f64::from(2 * n + 3);
        term_s = -term_s * r2 / (a * b);
        term_c = -term_c * r2 / ((a - 1.) * a);
    }
    match (k as i64).rem_euclid(4) {
        0 => (sin, cos),
        1 => (cos, -sin),
        2 => (-sin, -cos),
        _ => (-cos, sin),
    }
}

/// `atan2(y, x)` from IEEE basic operations only (see [`sin_cos`]).
pub(crate) fn atan2(y: f64, x: f64) -> f64 {
    use std::f64::consts::{FRAC_PI_2, FRAC_PI_6, PI};
    if x == 0. && y == 0. {
        return 0.;
    }
    let (ax, ay) = (x.abs(), y.abs());
    let (t, swapped) = if ay > ax {
        (ax / ay, true)
    } else {
        (ay / ax, false)
    };
    // atan(t) for t in 0..=1: shift by π/6 above tan(π/12), then a Taylor series.
    let sqrt3 = 3f64.sqrt();
    let (t, base) = if t > 2. - sqrt3 {
        ((t * sqrt3 - 1.) / (sqrt3 + t), FRAC_PI_6)
    } else {
        (t, 0.)
    };
    let t2 = t * t;
    let mut sum = 0.;
    let mut power = t;
    for n in 0..16 {
        let term = power / f64::from(2 * n + 1);
        sum += if n % 2 == 0 { term } else { -term };
        power *= t2;
    }
    let mut angle = base + sum;
    if swapped {
        angle = FRAC_PI_2 - angle;
    }
    if x < 0. {
        angle = PI - angle;
    }
    if y < 0. { -angle } else { angle }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLES: [f64; 11] = [0., 0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.9, 1.];

    #[test]
    fn easing_endpoints_are_exact_and_simple_curves_are_monotonic() {
        for easing in Easing::ALL {
            assert_eq!(easing.apply(0.).to_bits(), 0f64.to_bits(), "{easing:?}");
            assert_eq!(easing.apply(1.).to_bits(), 1f64.to_bits(), "{easing:?}");
            assert_eq!(easing.apply(-1.), 0.);
            assert_eq!(easing.apply(2.), 1.);
            assert_eq!(easing.apply(f64::NAN), 0.);
            if matches!(easing, Easing::BackIn | Easing::BackOut | Easing::Hold) {
                continue;
            }
            let values: Vec<f64> = (0..=1000)
                .map(|i| easing.apply(f64::from(i) / 1000.))
                .collect();
            assert!(values.windows(2).all(|w| w[0] <= w[1]), "{easing:?}");
        }
        assert!(Easing::BackIn.apply(0.2) < 0.);
        assert!(Easing::BackOut.apply(0.8) > 1.);
        assert_eq!(Easing::Hold.apply(0.999), 0.);
    }

    /// Bit patterns of every curve at 11 points. A change here means the curves would give
    /// different values on another platform or build, so replays would stop matching.
    #[test]
    fn easing_golden_bits() {
        let table: Vec<(Easing, Vec<u64>)> = Easing::ALL
            .iter()
            .map(|&easing| {
                (
                    easing,
                    SAMPLES.iter().map(|&p| easing.apply(p).to_bits()).collect(),
                )
            })
            .collect();
        let golden: [(Easing, [u64; 11]); 15] = include!("time_golden.in");
        for ((easing, bits), (expected_easing, expected)) in table.iter().zip(golden) {
            assert_eq!(*easing, expected_easing);
            assert_eq!(bits[..], expected[..], "{easing:?}");
        }
    }

    #[test]
    fn easing_names_match_serde_and_order() {
        for (index, easing) in Easing::ALL.iter().enumerate() {
            assert_eq!(serde_json::to_value(easing).unwrap(), easing.name());
            assert_eq!(Easing::ALL.iter().position(|e| e == easing), Some(index));
        }
    }

    #[test]
    fn time_scale_quantizes_once_and_rejects_bad_values() {
        assert_eq!(quantize_time_scale(0.5), Some(500));
        assert_eq!(quantize_time_scale(1.), Some(1000));
        assert_eq!(quantize_time_scale(0.), Some(0));
        assert_eq!(quantize_time_scale(4.), Some(4000));
        assert_eq!(quantize_time_scale(0.3333), Some(333));
        assert_eq!(quantize_time_scale(f32::NAN), None);
        assert_eq!(quantize_time_scale(f32::INFINITY), None);
        assert_eq!(quantize_time_scale(4.0001), None);
        assert_eq!(quantize_time_scale(-0.), None);
        assert_eq!(quantize_time_scale(-1.), None);
    }

    #[test]
    fn web_tick_length_matches_the_f32_tick() {
        // The browser player steps with `1.0 / 60.0` computed in f64; the scaled game dt
        // relies on it being the same f32 as the native tick.
        assert_eq!((1.0f64 / 60.0) as f32, 1f32 / 60.);
    }

    #[test]
    fn deterministic_trigonometry_is_accurate() {
        for i in -2000..=2000 {
            let x = f64::from(i) * 0.0123;
            let (s, c) = sin_cos(x);
            assert!((s - x.sin()).abs() < 1e-14, "{x}");
            assert!((c - x.cos()).abs() < 1e-14, "{x}");
            let (y, z) = (s * 3., c * 3.);
            assert!((atan2(y, z) - y.atan2(z)).abs() < 1e-14, "{x}");
        }
        assert_eq!(atan2(0., 0.), 0.);
    }

    #[test]
    fn tween_values_read_numbers_and_short_arrays() {
        let spec: TweenSpec = serde_json::from_value(serde_json::json!({
            "target": {"kind": "light_opacity", "entity": Uuid::from_u128(1)},
            "to": 0.5,
            "ticks": 10,
        }))
        .unwrap();
        assert_eq!(spec.to, [0.5, 0., 0., 0.]);
        assert_eq!(spec.from, None);
        let spec: TweenSpec = serde_json::from_value(serde_json::json!({
            "target": {"kind": "time_scale"},
            "from": [1, 2],
            "to": [0.25],
            "ticks": 10,
            "easing": "quad_out",
            "clock": "real",
        }))
        .unwrap();
        assert_eq!(spec.from, Some([1., 2., 0., 0.]));
        assert_eq!(spec.easing, Easing::QuadOut);
        let back: TweenSpec = serde_json::from_value(serde_json::to_value(spec).unwrap()).unwrap();
        assert_eq!(back, spec);
        assert!(
            serde_json::from_value::<TweenSpec>(serde_json::json!({
                "target": {"kind": "time_scale"}, "to": [1, 2, 3, 4, 5], "ticks": 1,
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<TweenTarget>(serde_json::json!({
                "kind": "field", "entity": Uuid::from_u128(1), "component": "mir.light", "field": "x",
            }))
            .is_err()
        );
    }
}
