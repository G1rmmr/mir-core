//! Native gamepad polling and feedback. Backend IDs never enter simulation input.
use super::{Bindings, DeviceInput, InputFrame, PadTaps, sources::PadState};
use crate::runtime::Input;
use gilrs::{
    Axis, Button, EventType, Gamepad, GamepadId, Gilrs, GilrsBuilder,
    ff::{BaseEffect, BaseEffectType, Effect, EffectBuilder, Repeat, Replay, Ticks},
};
use std::sync::{Mutex, OnceLock};

/// Button bit for up (D-pad up or left stick up).
pub const UP: u16 = 1 << 0;
/// Button bit for down (D-pad down or left stick down).
pub const DOWN: u16 = 1 << 1;
/// Button bit for left (D-pad left or left stick left).
pub const LEFT: u16 = 1 << 2;
/// Button bit for right (D-pad right or left stick right).
pub const RIGHT: u16 = 1 << 3;
/// Button bit for the Start button.
pub const START: u16 = 1 << 4;
/// Button bit for the south face button; applied as jump.
pub const ACCEPT: u16 = 1 << 5;
/// Button bit for the east face button.
pub const BACK: u16 = 1 << 6;
/// Button bit for the west face button or right shoulder; applied as dash.
pub const DASH: u16 = 1 << 7;
/// Button bit for Select (View), used to enter or leave authored UI focus.
pub const SELECT: u16 = 1 << 8;

type Sample = (usize, u16, PadState);

#[derive(Default)]
struct Slot {
    // Retain the ID through a disconnect so a returning pad can reclaim its
    // old slot, provided another pad has not taken it.
    id: Option<usize>,
    connected: bool,
    waiting: bool,
    effect: Option<Effect>,
}

impl Slot {
    fn suppress(&mut self) {
        self.waiting = true;
        if let Some(effect) = self.effect.take() {
            let _ = effect.stop();
        }
    }

    fn disconnect(&mut self) {
        self.connected = false;
        self.suppress();
    }
}

#[derive(Default)]
struct Slots([Slot; 4]);

impl Slots {
    fn connection_changed(&mut self, id: usize) {
        // A disconnect and reconnect may both arrive in a single poll, even
        // with the same backend ID. A final snapshot alone cannot detect it.
        if let Some(slot) = self.0.iter_mut().find(|s| s.id == Some(id)) {
            slot.disconnect();
        }
    }

    fn update(
        &mut self,
        samples: impl Iterator<Item = Sample>,
        focused: bool,
        bindings: Option<&Bindings>,
    ) -> [Option<Sample>; 4] {
        // Match incumbents first. A fifth pad with a lower ID must never
        // evict a current player or change which pad owns the menu.
        let mut known = [None; 4];
        let mut newcomers = [None; 4];
        let mut vacant = newcomers.iter_mut();
        for sample in samples {
            if let Some(index) = self.0.iter().position(|s| s.id == Some(sample.0)) {
                known[index] = Some(sample);
            } else if let Some(slot) = vacant.next() {
                *slot = Some(sample);
            }
        }
        let mut incoming = newcomers.into_iter().flatten();
        std::array::from_fn(|index| {
            let slot = &mut self.0[index];
            let Some((id, buttons, state)) = known[index].or_else(|| incoming.next()) else {
                slot.disconnect();
                return None;
            };
            if !slot.connected || slot.id != Some(id) {
                slot.suppress();
                slot.id = Some(id);
                slot.connected = true;
            }
            if !focused {
                slot.suppress();
                return Some((id, 0, PadState::default()));
            }
            if slot.waiting
                && let Some(bindings) = bindings
            {
                slot.waiting =
                    buttons != 0 || state.buttons != 0 || bindings.pad_holds_binding(&state);
                return Some((id, 0, PadState::default()));
            }
            slot.waiting = false;
            Some((id, buttons, state))
        })
    }
}

/// Polls up to four gamepads outside the simulation.
pub struct Device {
    backend: Option<Gilrs>,
    slots: Slots,
    last_samples: [Option<Sample>; 4],
    changed_slots: u8,
    pad_taps: PadTaps,
}

impl Device {
    /// Opens the input backend without initializing force feedback. An unavailable
    /// backend leaves the device inactive.
    pub fn open() -> Self {
        Self {
            backend: GilrsBuilder::new().with_force_feedback(false).build().ok(),
            slots: Slots::default(),
            last_samples: [None; 4],
            changed_slots: 0,
            pad_taps: PadTaps::default(),
        }
    }

    /// Returns the first connected gamepad's ID and legacy controls. Left stick
    /// deflection of at least 0.5 sets the matching direction bit.
    pub fn sample(&mut self) -> Option<(usize, u16)> {
        self.sample_pad().map(|(id, buttons, _)| (id, buttons))
    }

    /// Returns the first connected gamepad's raw sample. As in the single-pad
    /// API, the caller handles focus and release suppression.
    pub fn sample_pad(&mut self) -> Option<(usize, u16, PadState)> {
        self.poll(true, None).1
    }

    /// Samples player slots, each holding the backend ID, legacy control bits
    /// and full button and stick state. Slot zero is the default player. Removing
    /// a gamepad leaves other players in place. Extra devices wait for a vacancy.
    ///
    /// Poll with `focused = false` on focus loss. Connected pads read as neutral
    /// until all buttons, fixed controls and bound stick directions are released
    /// after connection or focus return. A disconnected slot reads as `None`.
    pub fn sample_slots(
        &mut self,
        focused: bool,
        bindings: &Bindings,
    ) -> [Option<(usize, u16, PadState)>; 4] {
        self.poll(focused, Some(bindings)).0
    }

    /// Hot-plugged slots and rising presses observed while draining the event queue.
    /// Consume once after `sample_slots`. Backend identities stay local to the host.
    pub fn take_pad_updates(&mut self) -> (u8, PadTaps) {
        (std::mem::take(&mut self.changed_slots), std::mem::take(&mut self.pad_taps))
    }

    fn poll(
        &mut self,
        focused: bool,
        bindings: Option<&Bindings>,
    ) -> ([Option<Sample>; 4], Option<Sample>) {
        self.changed_slots = 0;
        self.pad_taps = PadTaps::default();
        let Some(backend) = &mut self.backend else {
            return ([None; 4], None);
        };
        // Once feedback is in use, also drain its native event queue. On
        // Windows each gilrs context receives its own copy of input events.
        if let Some(Ok(feedback)) = FEEDBACK.get()
            && let Ok(mut output) = feedback.try_lock()
        {
            drain_feedback(&mut output);
        }
        let mut drained = false;
        let mut levels = DeviceInput::default();
        for (slot, sample) in self.last_samples.iter().enumerate() {
            levels.set_pad(slot, sample.map(|(_, _, pad)| pad));
        }
        for _ in 0..128 {
            let Some(event) = backend.next_event() else {
                drained = true;
                break;
            };
            let id = event.id.into();
            let slot = self.slots.0.iter().position(|slot| slot.id == Some(id));
            if matches!(event.event, EventType::Disconnected | EventType::Connected) {
                if let Some(slot) = slot {
                    self.changed_slots |= 1 << slot;
                    self.pad_taps.set(slot, false, false);
                }
                self.slots.connection_changed(id);
            } else if let (Some(slot), Some(bindings)) = (slot, bindings)
                && focused
                && self.slots.0[slot].connected
                && !self.slots.0[slot].waiting
                && matches!(
                    event.event,
                    EventType::ButtonPressed(..) | EventType::ButtonReleased(..)
                        | EventType::AxisChanged(..)
                )
            {
                let old = bindings.sample_pad(&levels, slot);
                let (_, _, state) = read_pad((event.id, backend.gamepad(event.id)));
                levels.set_pad(slot, Some(state));
                self.pad_taps.observe(slot, &old, &bindings.sample_pad(&levels, slot));
            }
        }
        // Do not rearm in the middle of draining a backlog after focus loss.
        let mut first = None;
        let pads = backend.gamepads().map(read_pad).inspect(|sample| {
            first.get_or_insert(*sample);
        });
        let samples = self.slots.update(pads, focused && drained, bindings);
        for (slot, sample) in samples.iter().enumerate() {
            if !focused || !drained || sample.is_none()
                || self.last_samples[slot].map(|(id, _, _)| id) != sample.map(|(id, _, _)| id)
            {
                self.pad_taps.set(slot, false, false);
            }
        }
        self.last_samples = samples;
        (samples, first)
    }

    /// Stop every active vibration effect while preserving the input slot assignments.
    pub fn stop_rumble(&mut self) {
        for slot in &mut self.slots.0 {
            if let Some(effect) = slot.effect.take() {
                let _ = effect.stop();
            }
        }
    }

    /// Deliver a script's optional presentation output. Absent, suppressed and
    /// unsupported pads are ignored without constructing errors or opening feedback.
    pub fn request_rumble(&mut self, slot: usize, request: super::RumbleRequest) {
        let Some(state) = self.slots.0.get(slot) else { return; };
        if request.duration_ms == 0 || (request.strong == 0. && request.weak == 0.) {
            if state.effect.is_some() {
                let _ = self.rumble(slot, 0., 0., 0);
            }
            return;
        }
        if !state.connected || state.waiting {
            return;
        }
        if !self.backend.as_ref().is_some_and(|backend| {
            backend.gamepads().any(|(id, pad)| {
                Some(usize::from(id)) == state.id && pad.is_ff_supported()
            })
        }) {
            return;
        }
        let _ = self.rumble(slot, request.strong, request.weak, request.duration_ms);
    }

    /// Replaces this slot's rumble outside the simulation. Finite motor levels
    /// are clamped to 0..=1 and duration to five seconds, with gilrs' 50 ms
    /// granularity. Zero duration or two zero levels stops the current effect.
    /// Returns an error for a missing, suppressed or unsupported device, or
    /// if multiple connected controllers report the same model information.
    pub fn rumble(
        &mut self,
        slot: usize,
        strong: f32,
        weak: f32,
        duration_ms: u32,
    ) -> Result<(), String> {
        let slot = self
            .slots
            .0
            .get_mut(slot)
            .ok_or("Gamepad slot must be in 0..4")?;
        let pulse = pulse(strong, weak, duration_ms)?;
        let Some((strong, weak, duration)) = pulse else {
            if let Some(effect) = slot.effect.take() {
                effect.stop().map_err(|e| e.to_string())?;
            }
            return Ok(());
        };
        if !slot.connected || slot.waiting {
            return Err("Gamepad slot is disconnected or waiting for release".into());
        }
        let backend = self.backend.as_ref().ok_or("Gamepad disconnected")?;
        let (id, pad) = backend
            .gamepads()
            .find(|(id, _)| Some(usize::from(*id)) == slot.id)
            .ok_or("Gamepad disconnected")?;
        // This queries the hardware even when the input context's FF thread
        // was disabled. Only the output context needs to start that thread.
        if !pad.is_ff_supported() {
            return Err("Gamepad does not support rumble".into());
        }
        let model = PadModel::read(&pad);
        // Reject ambiguous input before even initializing the feedback server.
        model.check_target(backend, id)?;
        let effect = make_effect(id, model, strong, weak, duration)?;
        if let Some(old) = slot.effect.take() {
            old.stop().map_err(|e| e.to_string())?;
        }
        effect.play().map_err(|e| e.to_string())?;
        slot.effect = Some(effect);
        Ok(())
    }
}

fn read_pad((id, pad): (GamepadId, Gamepad<'_>)) -> Sample {
    let mut buttons = 0;
    for (button, flag) in [
        (Button::DPadUp, UP),
        (Button::DPadDown, DOWN),
        (Button::DPadLeft, LEFT),
        (Button::DPadRight, RIGHT),
        (Button::Start, START),
        (Button::South, ACCEPT),
        (Button::East, BACK),
        (Button::West, DASH),
        (Button::RightTrigger, DASH),
        (Button::Select, SELECT),
    ] {
        if pad.is_pressed(button) {
            buttons |= flag;
        }
    }
    for (axis, positive, negative) in [
        (Axis::LeftStickX, RIGHT, LEFT),
        (Axis::LeftStickY, UP, DOWN),
    ] {
        let value = pad.value(axis);
        if value >= 0.5 {
            buttons |= positive;
        } else if value <= -0.5 {
            buttons |= negative;
        }
    }
    // gilrs calls the shoulder buttons triggers and the analog triggers `*Trigger2`.
    let mut state = PadState::default();
    for (index, button) in [
        Button::South,
        Button::East,
        Button::West,
        Button::North,
        Button::LeftTrigger,
        Button::RightTrigger,
        Button::LeftTrigger2,
        Button::RightTrigger2,
        Button::Select,
        Button::Start,
        Button::LeftThumb,
        Button::RightThumb,
        Button::DPadUp,
        Button::DPadDown,
        Button::DPadLeft,
        Button::DPadRight,
        Button::Mode,
    ]
    .into_iter()
    .enumerate()
    {
        if pad.is_pressed(button) {
            state.buttons |= 1 << index;
        }
    }
    state.axes = [
        Axis::LeftStickX,
        Axis::LeftStickY,
        Axis::RightStickX,
        Axis::RightStickY,
    ]
    .map(|axis| {
        let value = pad.value(axis);
        if value.is_finite() {
            value.clamp(-1., 1.)
        } else {
            0.
        }
    });
    (id.into(), buttons, state)
}

fn pulse(strong: f32, weak: f32, duration_ms: u32) -> Result<Option<(u16, u16, Ticks)>, String> {
    if !strong.is_finite() || !weak.is_finite() {
        return Err("Gamepad motor strengths must be finite".into());
    }
    let motor = |value: f32| (value.clamp(0., 1.) * f32::from(u16::MAX)).round() as u16;
    let motors = (motor(strong), motor(weak));
    if duration_ms == 0 || motors == (0, 0) {
        return Ok(None);
    }
    Ok(Some((
        motors.0,
        motors.1,
        Ticks::from_ms(duration_ms.min(5000)),
    )))
}

// gilrs 0.11's feedback server runs for the process lifetime. Start at most
// one, and only after an explicit request on a capable pad.
static FEEDBACK: OnceLock<Result<Mutex<Gilrs>, String>> = OnceLock::new();

fn drain_feedback(backend: &mut Gilrs) -> bool {
    for _ in 0..128 {
        if backend.next_event().is_none() {
            return true;
        }
    }
    false
}

// Gamepad IDs are local to a gilrs context. Model metadata can also be
// identical (Windows Gaming Input commonly reports an all-zero UUID).
#[derive(Clone, Copy, PartialEq, Eq)]
struct PadModel<'a> {
    uuid: [u8; 16],
    name: &'a str,
    vendor: Option<u16>,
    product: Option<u16>,
}

impl<'a> PadModel<'a> {
    fn read(pad: &'a Gamepad<'_>) -> Self {
        Self {
            uuid: pad.uuid(),
            name: pad.os_name(),
            vendor: pad.vendor_id(),
            product: pad.product_id(),
        }
    }

    fn check_target(self, backend: &Gilrs, id: GamepadId) -> Result<(), String> {
        let matches = backend.gamepads().filter_map(|(index, pad)| {
            (PadModel::read(&pad) == self).then_some(usize::from(index))
        });
        check_unique_target(id.into(), matches)
    }
}

fn check_unique_target(id: usize, mut matches: impl Iterator<Item = usize>) -> Result<(), String> {
    if matches.next() != Some(id) || matches.next().is_some() {
        return Err("Gamepad feedback target changed or is ambiguous".into());
    }
    Ok(())
}

fn make_effect(
    id: GamepadId,
    model: PadModel<'_>,
    strong: u16,
    weak: u16,
    duration: Ticks,
) -> Result<Effect, String> {
    let feedback = FEEDBACK.get_or_init(|| {
        GilrsBuilder::new()
            .with_force_feedback(true)
            .build()
            .map(Mutex::new)
            .map_err(|e| e.to_string())
    });
    let mut backend = feedback
        .as_ref()
        .map_err(Clone::clone)?
        .lock()
        .map_err(|_| "Gamepad feedback backend unavailable")?;
    // The output context may have enumerated pads in a different order or
    // received a new connection since the latest input poll.
    if !drain_feedback(&mut backend) {
        return Err("Gamepad feedback device list is still updating".into());
    }
    model.check_target(&backend, id)?;
    let mut builder = EffectBuilder::new();
    for kind in [
        BaseEffectType::Strong { magnitude: strong },
        BaseEffectType::Weak { magnitude: weak },
    ] {
        builder.add_effect(BaseEffect {
            kind,
            scheduling: Replay {
                play_for: duration,
                // Keep the final completion tick silent instead of wrapping.
                with_delay: Ticks::from_ms(100),
                ..Default::default()
            },
            ..Default::default()
        });
    }
    builder
        .gamepads(&[id])
        .repeat(Repeat::For(duration))
        .finish(&mut backend)
        .map_err(|e| e.to_string())
}

fn merge(buttons: u16, x: &mut f32, y: &mut f32, jump: &mut bool, dash: &mut bool) {
    let axis = |positive, negative| {
        f32::from(u8::from(buttons & positive != 0)) - f32::from(u8::from(buttons & negative != 0))
    };
    *x = (*x + axis(RIGHT, LEFT)).clamp(-1., 1.);
    *y = (*y + axis(UP, DOWN)).clamp(-1., 1.);
    *jump |= buttons & ACCEPT != 0;
    *dash |= buttons & DASH != 0;
}

/// Adds legacy gamepad movement, jump and dash to named input.
pub fn apply(buttons: u16, input: &mut Input) {
    merge(
        buttons,
        &mut input.move_x,
        &mut input.move_y,
        &mut input.jump,
        &mut input.dash,
    );
}

/// Adds legacy gamepad movement, jump and dash to the fixed tick frame.
/// Use this only for games without explicit gamepad bindings.
pub fn apply_frame(buttons: u16, input: &mut InputFrame) {
    merge(
        buttons,
        &mut input.move_x,
        &mut input.move_y,
        &mut input.jump,
        &mut input.dash,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idle(id: usize) -> Sample {
        (id, 0, PadState::default())
    }

    fn jump(id: usize) -> Sample {
        (
            id,
            ACCEPT,
            PadState {
                buttons: 1,
                axes: [0.; 4],
            },
        )
    }

    #[test]
    fn all_slots_remain_stable_through_gaps_reordering_and_overflow() {
        let mut slots = Slots::default();
        let bindings = Bindings::default();
        let mut poll = |ids: &[usize]| {
            slots
                .update(ids.iter().copied().map(idle), true, Some(&bindings))
                .map(|sample| sample.map(|(id, _, _)| id))
        };
        let full = [Some(7), Some(11), Some(15), Some(21)];
        assert_eq!(poll(&[7, 11, 15, 21]), full);
        assert_eq!(poll(&[0, 15, 11, 7, 21]), full);
        assert_eq!(poll(&[21, 15]), [None, None, Some(15), Some(21)]);
        // Returning slot one cannot take over player one's menu.
        assert_eq!(poll(&[11, 15, 21]), [None, Some(11), Some(15), Some(21)]);
        assert_eq!(poll(&[7, 11, 15, 21]), full);
        assert_eq!(
            poll(&[0, 7, 11, 21, 22]),
            [Some(7), Some(11), Some(0), Some(21)]
        );
        assert_eq!(poll(&[]), [None; 4]);
    }

    #[test]
    fn disconnect_and_reconnect_in_one_poll_rearm_only_that_pad() {
        let mut slots = Slots::default();
        let bindings = Bindings::default();
        let poll = |slots: &mut Slots, samples: [Sample; 2]| {
            slots.update(samples.into_iter(), true, Some(&bindings))
        };
        assert_eq!(poll(&mut slots, [jump(5), idle(6)])[0], Some(idle(5)));
        poll(&mut slots, [idle(5), idle(6)]);
        let held = [Some(jump(5)), Some(jump(6)), None, None];
        assert_eq!(poll(&mut slots, [jump(5), jump(6)]), held);
        slots.connection_changed(5);
        assert_eq!(
            poll(&mut slots, [jump(5), jump(6)]),
            [Some(idle(5)), Some(jump(6)), None, None]
        );
        poll(&mut slots, [idle(5), jump(6)]);
        assert_eq!(poll(&mut slots, [jump(5), jump(6)]), held);
        // A replacement with a different ID must also release its held button.
        assert_eq!(poll(&mut slots, [jump(1), jump(6)])[0], Some(idle(1)));
    }

    #[test]
    fn focus_loss_suppresses_every_slot_until_its_bound_controls_are_released() {
        let mut slots = Slots::default();
        let mut bindings = Bindings::default();
        bindings.0[4].keys[1] = Some("PadAxis:RightStickY-".into());
        bindings.0[4].deadzone = 250;
        let stick = (
            8,
            0,
            PadState {
                buttons: 0,
                axes: [0., 0., 0., -0.25],
            },
        );
        let button = (
            9,
            0,
            PadState {
                buttons: 1 << 16,
                axes: [0.; 4],
            },
        );
        let active = [jump(7), stick, button, (10, START, PadState::default())];
        let neutral = [7, 8, 9, 10].map(idle);
        let mut poll = |samples: [Sample; 4], focused| {
            slots.update(samples.into_iter(), focused, Some(&bindings))
        };
        assert_eq!(poll(neutral, true), neutral.map(Some));
        assert_eq!(poll(active, true), active.map(Some));
        assert_eq!(poll(neutral, false), neutral.map(Some));
        assert_eq!(poll(active, true), neutral.map(Some));
        poll([idle(7), stick, button, idle(10)], true);
        assert_eq!(
            poll(active, true),
            [jump(7), idle(8), idle(9), active[3]].map(Some)
        );
        poll(neutral, true);
        assert_eq!(poll(active, true), active.map(Some));
    }

    #[test]
    fn fixed_frame_preserves_custom_actions_and_matches_the_legacy_controls() {
        let mut input = Input {
            move_x: 0.75,
            move_y: 0.25,
            ..Default::default()
        };
        let mut frame = InputFrame {
            move_x: input.move_x,
            move_y: input.move_y,
            ..Default::default()
        };
        frame.actions.insert(1);
        for buttons in [
            RIGHT | UP,
            LEFT | DOWN | DASH,
            UP | DOWN | ACCEPT,
            BACK | START,
        ] {
            apply(buttons, &mut input);
            apply_frame(buttons, &mut frame);
            assert_eq!(
                (frame.move_x, frame.move_y, frame.jump, frame.dash),
                (input.move_x, input.move_y, input.jump, input.dash)
            );
            assert!(frame.actions.contains(1));
        }
        assert_eq!((frame.move_x, frame.move_y), (0., 0.));
        assert!(frame.jump && frame.dash);
    }

    #[test]
    fn rumble_requires_a_unique_model_at_the_same_id_in_both_contexts() {
        let target = PadModel {
            uuid: [0; 16],
            name: "Controller",
            vendor: Some(1),
            product: Some(2),
        };
        let other = PadModel {
            product: Some(3),
            ..target
        };
        let check = |pads: &[(usize, PadModel<'_>)]| {
            check_unique_target(
                1,
                pads.iter()
                    .filter_map(|&(id, model)| (model == target).then_some(id)),
            )
        };
        let unique = [(1, target), (2, other)];
        let twins = [(1, target), (2, target)];
        let reordered = [(1, other), (2, target)];
        let can_play =
            |input: &[_], output: &[_]| check(input).and_then(|()| check(output)).is_ok();
        assert!(can_play(&unique, &unique));
        assert!(!can_play(&twins, &unique));
        assert!(!can_play(&unique, &twins));
        assert!(!can_play(&twins, &twins));
        assert!(!can_play(&unique, &reordered));
        assert!(!can_play(&unique, &[]));
    }

    #[test]
    fn rumble_is_finite_bounded_and_safe_without_a_backend() {
        assert_eq!(
            pulse(-1., 8., u32::MAX).unwrap(),
            Some((0, u16::MAX, Ticks::from_ms(5000)))
        );
        assert_eq!(
            pulse(0.5, 0., 1).unwrap(),
            Some((32768, 0, Ticks::from_ms(50)))
        );
        assert_eq!(pulse(0., 0., 300).unwrap(), None);
        assert_eq!(pulse(1., 1., 0).unwrap(), None);
        assert!(pulse(f32::NAN, 0., 1).is_err());
        assert!(pulse(0., f32::INFINITY, 1).is_err());
        let mut device = Device {
            backend: None,
            slots: Slots::default(),
            last_samples: [None; 4],
            changed_slots: 0,
            pad_taps: PadTaps::default(),
        };
        assert!(device.rumble(4, 1., 1., 100).is_err());
        assert!(device.rumble(0, 1., 1., 100).is_err());
        device.rumble(0, 0., 0., 0).unwrap();
        assert_eq!(device.sample_slots(true, &Bindings::default()), [None; 4]);
    }
}
