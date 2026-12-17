//! Fixed-size input for one tick, read by every system of the tick.
//!
//! A frame refers to project actions by index instead of by name, so building and reading
//! one never allocates. [`Runtime::step`](crate::runtime::Runtime::step) converts the
//! named [`Input`] that hosts and recordings use into a frame.
use super::{BUILTIN_ACTIONS, Bindings, DeviceInput, TouchPhase, sources};
use crate::runtime::Input;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Most project-defined actions a project may declare besides the six built-in ones.
pub const MAX_CUSTOM_ACTIONS: usize = 64;

/// Set of held project-defined actions, by index into [`Bindings::custom_actions`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ActionMask(u64);

// JSON consumers using IEEE-754 numbers would lose lower buttons if bit 53 or
// above is set. Use a decimal string for large masks and accept both on input.
impl Serialize for ActionMask {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if self.0 >= 1 << 53 {
            s.collect_str(&self.0)
        } else {
            s.serialize_u64(self.0)
        }
    }
}

impl<'de> Deserialize<'de> for ActionMask {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Mask;
        impl serde::de::Visitor<'_> for Mask {
            type Value = ActionMask;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a 64-bit unsigned action mask or its decimal representation")
            }
            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<ActionMask, E> {
                Ok(ActionMask(v))
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<ActionMask, E> {
                v.parse::<u64>().map(ActionMask).map_err(E::custom)
            }
        }
        d.deserialize_any(Mask)
    }
}

impl ActionMask {
    pub(crate) fn bits(self) -> u64 {
        self.0
    }
    pub(crate) fn from_bits(bits: u64) -> Self {
        Self(bits)
    }
    /// Whether the action at `index` is held; false for indices of
    /// [`MAX_CUSTOM_ACTIONS`] and above.
    pub fn contains(self, index: usize) -> bool {
        index < MAX_CUSTOM_ACTIONS && self.0 & (1 << index) != 0
    }
    /// Marks the action at `index` as held; ignores indices of [`MAX_CUSTOM_ACTIONS`] and
    /// above.
    pub fn insert(&mut self, index: usize) {
        if index < MAX_CUSTOM_ACTIONS {
            self.0 |= 1 << index;
        }
    }
    /// Whether all set bits are declared in a project of the given size.
    pub fn fits(self, count: usize) -> bool {
        count == MAX_CUSTOM_ACTIONS || (count < MAX_CUSTOM_ACTIONS && self.0 >> count == 0)
    }
    /// Whether no action is held.
    pub fn is_empty(self) -> bool {
        self.0 == 0
    }
}

/// Player input for one tick, with project actions referred to by index.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct InputFrame {
    /// Horizontal movement axis, -1 (left) to 1 (right). The runtime reads NaN as 0 and
    /// clamps larger values.
    #[serde(skip_serializing_if = "neutral")]
    pub move_x: f32,
    /// Vertical movement axis, -1 (down) to 1 (up), read like [`move_x`](Self::move_x).
    #[serde(skip_serializing_if = "neutral")]
    pub move_y: f32,
    /// Whether jump is held; a jump starts when it changes from released to held.
    #[serde(skip_serializing_if = "neutral")]
    pub jump: bool,
    /// Whether dash is held.
    #[serde(skip_serializing_if = "neutral")]
    pub dash: bool,
    /// Project-defined actions held this tick.
    #[serde(skip_serializing_if = "neutral")]
    pub actions: ActionMask,
    /// UI button clicked this tick, if any.
    #[serde(skip_serializing_if = "neutral")]
    pub clicked_button: Option<Uuid>,
    /// Additional device samples quantized before simulation.
    #[serde(skip_serializing_if = "neutral")]
    pub device: DeviceInput,
    /// Per-action magnitude in signed normalized units. A held digital action defaults to full.
    #[serde(with = "values", skip_serializing_if = "values::silent")]
    pub analog: [i16; MAX_CUSTOM_ACTIONS],
}

fn neutral<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

impl Default for InputFrame {
    fn default() -> Self {
        Self {
            move_x: 0.,
            move_y: 0.,
            jump: false,
            dash: false,
            actions: ActionMask::default(),
            clicked_button: None,
            device: DeviceInput::default(),
            analog: [0; MAX_CUSTOM_ACTIONS],
        }
    }
}

mod values {
    use super::MAX_CUSTOM_ACTIONS;
    use serde::{
        Deserializer, Serialize, Serializer,
        de::{Error, SeqAccess, Visitor},
    };
    type Values = [i16; MAX_CUSTOM_ACTIONS];

    pub fn silent(v: &Values) -> bool {
        v.iter().all(|x| *x == 0)
    }
    pub fn serialize<S: Serializer>(v: &Values, s: S) -> Result<S::Ok, S::Error> {
        let len = v.iter().rposition(|v| *v != 0).map_or(0, |i| i + 1);
        v[..len].serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Values, D::Error> {
        struct ReadValues;
        impl<'de> Visitor<'de> for ReadValues {
            type Value = Values;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("up to 64 analog action values")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Values, A::Error> {
                let mut values = [0; MAX_CUSTOM_ACTIONS];
                for v in &mut values {
                    match seq.next_element()? {
                        Some(x) => *v = x,
                        None => return Ok(values),
                    }
                }
                if seq.next_element::<i16>()?.is_some() {
                    return Err(A::Error::invalid_length(65, &self));
                }
                Ok(values)
            }
        }
        d.deserialize_seq(ReadValues)
    }
}

impl InputFrame {
    /// Converts a named input, looking each action name up in `actions`, the project's
    /// custom action names in [`Bindings::custom_actions`] order. Names the project does
    /// not declare are dropped, as no system could read them. Movement is stored as the
    /// game reads it.
    pub fn from_input<'a>(
        input: &Input,
        actions: impl IntoIterator<Item = &'a str> + Clone,
    ) -> Self {
        if let Some(frame) = input.frame.as_deref() {
            return *frame;
        }
        let mut held = ActionMask::default();
        for name in &input.actions {
            if let Some(index) = actions
                .clone()
                .into_iter()
                .position(|action| action == name)
            {
                held.insert(index);
            }
        }
        Self {
            move_x: crate::runtime::input_axis(input.move_x),
            move_y: crate::runtime::input_axis(input.move_y),
            jump: input.jump,
            dash: input.dash,
            actions: held,
            clicked_button: input.clicked_button,
            ..Self::default()
        }
    }
    /// Validate data from a recording or another host before advancing any ticks.
    pub fn validate(&self, action_count: usize) -> Result<(), String> {
        if !(-1.0..=1.).contains(&self.move_x) || !(-1.0..=1.).contains(&self.move_y) {
            return Err("Input frame movement is outside -1..=1".into());
        }
        if !self.actions.fits(action_count)
            || self.analog[action_count..].iter().any(|v| *v != 0)
            || self.analog.contains(&i16::MIN)
        {
            return Err("Input frame contains an invalid or undeclared action".into());
        }
        if !self.device.valid() {
            return Err("Invalid device sample in input frame".into());
        }
        Ok(())
    }

    /// Signed normalized magnitude, or 1 for a digital press.
    pub fn action_value(&self, index: usize) -> f32 {
        match self.analog.get(index) {
            Some(0) if self.actions.contains(index) => 1.,
            Some(value) => f32::from(*value) / f32::from(i16::MAX),
            None => 0.,
        }
    }
}

/// Pending rising edges between two ticks. Movement remains level-triggered.
#[derive(Default)]
pub struct FrameEdges {
    pending: InputFrame,
}

impl FrameEdges {
    /// Remember short taps, even if the button is released before the next frame.
    pub fn observe(&mut self, old: &InputFrame, new: &InputFrame) {
        self.pending.jump |= new.jump && !old.jump;
        self.pending.dash |= new.dash && !old.dash;
        let mut presses = new.actions.0 & !old.actions.0;
        self.pending.actions.0 |= presses;
        while presses != 0 {
            let index = presses.trailing_zeros() as usize;
            self.pending.analog[index] = new.analog[index];
            presses &= presses - 1;
        }
    }
    /// Consume pending taps exactly once.
    pub fn consume(&mut self, input: &mut InputFrame) {
        let pending = std::mem::take(&mut self.pending);
        input.jump |= pending.jump;
        input.dash |= pending.dash;
        let mut released = pending.actions.0 & !input.actions.0;
        while released != 0 {
            let index = released.trailing_zeros() as usize;
            input.analog[index] = pending.analog[index];
            released &= released - 1;
        }
        input.actions.0 |= pending.actions.0;
    }
}

impl Bindings {
    /// Names in a named recording that cannot be resolved to a custom action.
    pub fn undeclared_actions<'a>(
        &'a self,
        names: &'a [String],
    ) -> impl Iterator<Item = &'a str> + 'a {
        names
            .iter()
            .map(String::as_str)
            .filter(|name| !self.custom_actions().any(|s| s == *name))
    }

    /// Sample digital controls directly into action bits without allocating names.
    pub fn frame_with(&self, mut held: impl FnMut(&str, f32) -> bool) -> InputFrame {
        self.evaluate(|source, deadzone| {
            if held(source, f32::from(deadzone) / 1000.) {
                i16::MAX
            } else {
                0
            }
        })
    }

    /// Evaluate all sources for each action together. A digital press outranks a
    /// partially deflected stick. Slot zero drives the built-in single-player
    /// mappings. The remaining slots stay independent for additional players.
    pub fn sample_frame(
        &self,
        device: &DeviceInput,
        mut key: impl FnMut(&str) -> bool,
    ) -> InputFrame {
        let mut zones = 0u16;
        for touch in device.touches.iter().flatten() {
            if matches!(touch.phase, TouchPhase::End | TouchPhase::Cancel) {
                continue;
            }
            let [x, y] = touch.position.map(|v| (u32::from(v) * 3) >> 16);
            zones |= 1 << (y * 3 + x);
        }
        let mut frame = self.evaluate(|source, deadzone| {
            let held = if source.starts_with("Touch:") {
                sources::TOUCH_ZONES
                    .iter()
                    .position(|s| *s == source)
                    .is_some_and(|i| zones & (1 << i) != 0)
            } else if source.starts_with("Mouse:") {
                sources::MOUSE_BUTTONS
                    .iter()
                    .position(|s| *s == source)
                    .is_some_and(|i| device.mouse_buttons & (1 << i) != 0)
            } else if source.starts_with("Pad:") {
                device.pads[0].is_some_and(|pad| {
                    sources::PAD_BUTTONS
                        .iter()
                        .position(|s| *s == source)
                        .is_some_and(|i| pad.buttons & (1 << i) != 0)
                })
            } else if source.starts_with("PadAxis:") {
                let Some(pad) = device.pads[0] else { return 0 };
                let Some(i) = sources::PAD_AXES.iter().position(|s| *s == source) else {
                    return 0;
                };
                let raw = pad.axes[i / 2];
                let magnitude = if i % 2 == 0 {
                    raw.saturating_neg()
                } else {
                    raw
                };
                // Quantize both sides before comparing, including exact boundaries like 0.3.
                let threshold = (i32::from(deadzone) * i32::from(i16::MAX) + 500) / 1000;
                return if i32::from(magnitude) >= threshold {
                    magnitude
                } else {
                    0
                };
            } else {
                key(source)
            };
            if held { i16::MAX } else { 0 }
        });
        frame.device = *device;
        frame
    }

    fn evaluate(&self, mut sample: impl FnMut(&str, u16) -> i16) -> InputFrame {
        let mut frame = InputFrame::default();
        let mut index = 0;
        for row in &self.0 {
            let mut strength = 0;
            for source in row.sources() {
                strength = strength.max(sample(source, row.deadzone));
                if strength == i16::MAX {
                    break;
                }
            }
            let magnitude = f32::from(strength) / f32::from(i16::MAX);
            match row.name.as_str() {
                "left" => frame.move_x -= magnitude,
                "right" => frame.move_x += magnitude,
                "up" => frame.move_y += magnitude,
                "down" => frame.move_y -= magnitude,
                "jump" => frame.jump = strength != 0,
                "dash" => frame.dash = strength != 0,
                _ => {
                    if strength > 0 && index < MAX_CUSTOM_ACTIONS {
                        frame.actions.insert(index);
                        if strength < i16::MAX {
                            frame.analog[index] = strength;
                        }
                    }
                    index += 1;
                }
            }
        }
        frame
    }

    /// Names of the project-defined actions, in binding order. A frame's
    /// [`ActionMask`] indexes this sequence.
    pub fn custom_actions(&self) -> impl Iterator<Item = &str> + Clone {
        self.0
            .iter()
            .map(|row| row.name.as_str())
            .filter(|name| !BUILTIN_ACTIONS.contains(name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_actions_become_indices_and_unknown_names_drop() {
        let mut bindings = Bindings::default();
        bindings.add("interact").unwrap();
        bindings.add("skip_sequence").unwrap();
        let input = Input {
            move_x: f32::NAN,
            move_y: 3.,
            jump: true,
            actions: vec!["skip_sequence".into(), "unbound".into()],
            ..Default::default()
        };
        let frame = InputFrame::from_input(&input, bindings.custom_actions());
        assert_eq!([frame.move_x, frame.move_y], [0., 1.]);
        assert!(frame.jump && !frame.dash);
        assert!(!frame.actions.contains(0) && frame.actions.contains(1));
        assert!(!frame.actions.contains(2) && !frame.actions.contains(MAX_CUSTOM_ACTIONS));
    }

    #[test]
    fn custom_action_count_is_bounded() {
        let mut bindings = Bindings::default();
        for index in 0..MAX_CUSTOM_ACTIONS {
            bindings.add(&format!("a{index}")).unwrap();
        }
        bindings.validate().unwrap();
        assert!(bindings.add("one_more").is_err());
        bindings
            .0
            .push(crate::input::BindingAction::new("one_more"));
        assert!(bindings.validate().is_err());
    }
}
