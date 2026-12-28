//! The browser delivers changes independently of the fixed clock. Keep the
//! latest levels and retain short button presses until the next simulation tick.
use mir_engine::input::{
    Bindings, DeviceInput, FrameEdges, InputFrame, PAD_SLOTS, PadTaps,
    sources::{KEY_NAMES, PadState},
};
use std::collections::VecDeque;

const MAX_CLICKS: usize = 32;

#[derive(Default)]
struct Buttons {
    held: InputFrame,
    edges: FrameEdges,
}

impl Buttons {
    fn observe(&mut self, frame: InputFrame) {
        self.edges.observe(&self.held, &frame);
        self.held = frame;
    }
}

pub(super) struct WebInput {
    bindings: Bindings,
    fallback: bool,
    arrow_mask: u8,
    arrows: u8,
    keys: [&'static str; KEY_NAMES.len()],
    count: usize,
    primary: Option<PadState>,
    wait_for_release: [bool; PAD_SLOTS],
    pub device: DeviceInput,
    local: Buttons,
    pad_buttons: Buttons,
    player_taps: PadTaps,
    // Viewport.pick returns canonical, hyphenated UUIDs. Reserve the queue at load.
    clicks: VecDeque<[u8; 36]>,
}

impl WebInput {
    pub fn new(bindings: Bindings) -> Self {
        let mut arrow_mask = 0;
        for (i, name) in ["left", "right", "up", "down"].iter().enumerate() {
            if bindings.0.iter().any(|row| row.name == *name) {
                arrow_mask |= 1 << i;
            }
        }
        Self {
            fallback: !bindings.uses_pad(),
            bindings,
            arrow_mask,
            arrows: 0,
            keys: [""; KEY_NAMES.len()],
            count: 0,
            primary: None,
            wait_for_release: [true; PAD_SLOTS],
            device: DeviceInput::default(),
            local: Buttons::default(),
            pad_buttons: Buttons::default(),
            player_taps: PadTaps::default(),
            clicks: VecDeque::with_capacity(MAX_CLICKS),
        }
    }

    pub fn clear(&mut self) {
        self.count = 0;
        self.arrows = 0;
        self.primary = None;
        self.wait_for_release.fill(true);
        self.device = DeviceInput::default();
        self.local = Buttons::default();
        self.pad_buttons = Buttons::default();
        self.player_taps = PadTaps::default();
        self.clicks.clear();
    }

    pub fn key(&mut self, code: &str, down: bool) {
        let index = self.keys[..self.count]
            .iter()
            .position(|&name| name == code);
        match (index, down) {
            (None, true) => {
                let Some(name) = KEY_NAMES.iter().copied().find(|&name| name == code) else {
                    return;
                };
                self.keys[self.count] = name;
                self.count += 1;
            }
            (Some(index), false) => {
                self.count -= 1;
                self.keys[index] = self.keys[self.count];
            }
            _ => return,
        }
        self.observe_local();
    }

    pub fn click(&mut self, id: &str) {
        if self.clicks.len() < MAX_CLICKS
            && let Ok(bytes) = id.as_bytes().try_into()
        {
            self.clicks.push_back(bytes);
        }
    }

    pub fn arrows(&mut self, directions: u8) {
        self.arrows = directions & self.arrow_mask;
    }

    pub fn mouse(&mut self, buttons: u8) {
        self.device.set_mouse_buttons(buttons);
        self.observe_local();
    }

    pub fn pad(&mut self, slot: usize, sample: Option<PadState>) {
        let Some(waiting) = self.wait_for_release.get_mut(slot) else {
            return;
        };
        // A connected pad stays visible while held controls are gated. Each
        // slot rearms independently, including after focus loss or hot-plug.
        let old = (!*waiting && self.device.pads[slot].is_some())
            .then(|| self.bindings.sample_pad(&self.device, slot));
        let pad = match sample {
            None => {
                *waiting = true;
                None
            }
            Some(pad) if *waiting => {
                // Same rule as the native slots: any button, the left stick's fixed
                // movement directions, or a bound stick direction keeps the slot gated.
                *waiting = pad.buttons != 0
                    || pad.axes[..2].iter().any(|v| v.abs() >= 0.5)
                    || self.bindings.pad_holds_binding(&pad);
                Some(if *waiting { PadState::default() } else { pad })
            }
            some => some,
        };
        self.device.set_pad(slot, pad);
        if let Some(old) = old.filter(|_| pad.is_some()) {
            self.player_taps.observe(slot, &old, &self.bindings.sample_pad(&self.device, slot));
        } else {
            self.player_taps.set(slot, false, false);
        }
        if slot == 0 {
            self.primary = pad;
            if pad.is_some() {
                // Unplugging a pad must revoke its pending taps, even if a
                // keyboard key or mouse button is bound to the same action.
                let mut levels = DeviceInput::default();
                levels.pads[0] = self.device.pads[0];
                let mut frame = self.bindings.sample_frame(&levels, |_| false);
                self.apply_fallback(&mut frame);
                self.pad_buttons.observe(frame);
            } else {
                self.pad_buttons = Buttons::default();
            }
        }
    }

    fn apply_fallback(&self, frame: &mut InputFrame) {
        let mut arrows = self.arrows;
        if self.fallback
            && let Some(pad) = self.primary
        {
            // W3C standard buttons. Browser stick Y has already been inverted.
            let pressed = |i: u32| pad.buttons & (1 << i) != 0;
            let [x, y, ..] = pad.axes;
            arrows |= u8::from(x <= -0.5 || pressed(14));
            arrows |= u8::from(x >= 0.5 || pressed(15)) << 1;
            arrows |= u8::from(y >= 0.5 || pressed(12)) << 2;
            arrows |= u8::from(y <= -0.5 || pressed(13)) << 3;
            frame.jump |= pressed(0);
            frame.dash |= pressed(2) || pressed(5);
        }
        let on = |bit: u8| f32::from(u8::from(arrows & bit != 0));
        frame.move_x = (frame.move_x + on(2) - on(1)).clamp(-1., 1.);
        frame.move_y = (frame.move_y + on(4) - on(8)).clamp(-1., 1.);
    }

    fn observe_local(&mut self) {
        // DeviceInput tracks tap vs cancellation. An unrelated key change
        // between a touch start and cancellation must not latch a tap.
        let mut levels = DeviceInput::default();
        levels.set_mouse_buttons(self.device.mouse_buttons);
        let frame = self
            .bindings
            .sample_frame(&levels, |source| self.keys[..self.count].contains(&source));
        self.local.observe(frame);
    }

    pub fn clear_pads(&mut self) {
        self.primary = None;
        self.wait_for_release.fill(true);
        self.device.pads.fill(None);
        self.pad_buttons = Buttons::default();
        self.player_taps = PadTaps::default();
    }

    pub fn next(&mut self) -> InputFrame {
        let mut frame = self.bindings.sample_frame(&self.device, |source| {
            self.keys[..self.count].contains(&source)
        });
        self.apply_fallback(&mut frame);
        self.local.edges.consume(&mut frame);
        self.pad_buttons.edges.consume(&mut frame);
        frame.pad_taps = std::mem::take(&mut self.player_taps);
        for slot in 0..PAD_SLOTS {
            frame.pad_taps.complete(slot, &self.bindings.sample_pad(&frame.device, slot));
        }
        if let Some(bytes) = self.clicks.pop_front() {
            frame.clicked_button = std::str::from_utf8(&bytes)
                .ok()
                .and_then(|id| id.parse().ok());
        }
        self.device.finish_tick();
        frame
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mir_engine::input::TouchPhase;

    fn bound(sources: &[&str]) -> WebInput {
        let mut bindings = Bindings::default();
        for (i, source) in sources.iter().enumerate() {
            bindings.add(&format!("action_{i}")).unwrap();
            bindings
                .0
                .last_mut()
                .unwrap()
                .set_source(0, Some((*source).into()));
        }
        bindings.validate().unwrap();
        WebInput::new(bindings)
    }

    #[test]
    fn player_pad_taps_are_independent_and_expire_on_disconnect_or_pause() {
        let mut input = WebInput::new(Bindings::default());
        let released = PadState::default();
        let jump_and_dash = PadState { buttons: 5, ..released };
        input.pad(0, Some(released));
        input.pad(0, Some(PadState { axes: [-1., 0., 0., 0.], ..released }));
        input.pad(3, Some(released));
        input.pad(3, Some(jump_and_dash));
        input.pad(3, Some(released));
        let tap = input.next();
        assert_eq!(tap.pad_taps.get(3), (true, true));
        assert_eq!(tap.pad_taps.get(0), (false, false));
        assert!(!tap.jump && !tap.dash);
        assert_eq!(tap.move_x, -1.);
        assert_eq!(input.next().pad_taps, PadTaps::default());

        input.pad(3, Some(jump_and_dash));
        input.pad(3, None);
        input.pad(3, Some(jump_and_dash));
        let reconnected = input.next();
        assert_eq!(reconnected.pad_taps, PadTaps::default());
        assert_eq!(reconnected.move_x, -1.);
        assert_eq!(reconnected.device.pads[3].unwrap().buttons, 0);
        input.pad(3, Some(released));
        input.pad(3, Some(jump_and_dash));
        input.clear_pads();
        input.pad(3, Some(jump_and_dash));
        let resumed = input.next();
        assert_eq!(resumed.pad_taps, PadTaps::default());
        assert_eq!(resumed.device.pads[3].unwrap().buttons, 0);
    }

    #[test]
    fn fixed_steps_consume_taps_clicks_wheel_and_text_once() {
        let mut input = bound(&["Mouse:Right", "KeyR", "Touch:BottomLeft"]);
        input.key("KeyD", true);
        input.key("Space", true);
        input.key("Space", false);
        input.key("KeyR", true);
        input.key("KeyR", false);
        input.mouse(2);
        input.mouse(0);
        input.device.set_viewport(800., 600.);
        input.device.set_pointer(0.25, 0.5);
        input.device.add_wheel(-1., 0.5);
        input.device.push_text("한글");
        input.device.touch(7, 0.1, 0.9, TouchPhase::Start);
        input.device.touch(7, 0.1, 0.9, TouchPhase::End);
        input.click("00000000-0000-0000-0000-000000000001");
        input.click("00000000-0000-0000-0000-000000000002");
        let tapped = input.next();
        assert!(tapped.jump && (0..3).all(|i| tapped.actions.contains(i)));
        assert_eq!(tapped.clicked_button.unwrap().as_u128(), 1);
        assert_eq!(tapped.device.touches[0].unwrap().phase, TouchPhase::Tap);
        assert_eq!(tapped.device.text(), "한글");
        assert_eq!(tapped.device.wheel, [-256, 128]);
        let held = input.next();
        assert!(!held.jump && held.actions.is_empty());
        assert_eq!(held.move_x, 1.);
        assert_eq!(held.clicked_button.unwrap().as_u128(), 2);
        assert_eq!(held.device.pointer, Some([16384, 32768]));
        assert_eq!(held.device.viewport, Some([800, 600]));
        assert_eq!(held.device.touches[0], None);
        assert_eq!(held.device.text(), "");
        assert_eq!(held.device.wheel, [0; 2]);
        assert!(input.next().clicked_button.is_none());
        input.device.touch(9, 0.1, 0.9, TouchPhase::Start);
        input.key("KeyD", false);
        input.device.touch(9, 0.1, 0.9, TouchPhase::Cancel);
        let cancelled = input.next();
        assert_eq!(
            cancelled.device.touches[0].unwrap().phase,
            TouchPhase::Cancel
        );
        assert!(cancelled.actions.is_empty());
        input.key("Space", true);
        input.click("00000000-0000-0000-0000-000000000001");
        input.clear();
        assert_eq!(input.next(), InputFrame::default());
    }

    #[test]
    fn unplug_before_the_tick_discards_only_that_pads_pending_presses() {
        let mut input = bound(&["Pad:South", "PadAxis:LeftStickY+", "Mouse:Right", "KeyR"]);
        let active = PadState {
            buttons: 1,
            axes: [0., 0.75, 0., 0.],
        };
        input.pad(0, Some(PadState::default()));
        input.pad(0, Some(active));
        input.key("KeyR", true);
        input.key("KeyR", false);
        input.mouse(2);
        input.mouse(0);
        input.pad(0, None);
        // A replacement connected with held buttons must first return to neutral.
        input.pad(0, Some(active));
        let frame = input.next();
        assert!(!frame.actions.contains(0));
        assert_eq!(frame.action_value(1), 0.);
        assert!(frame.actions.contains(2) && frame.actions.contains(3));
        assert!(input.next().actions.is_empty());

        let mut fallback = WebInput::new(Bindings::default());
        fallback.pad(0, Some(PadState::default()));
        fallback.pad(
            0,
            Some(PadState {
                buttons: 1 | (1 << 2),
                ..active
            }),
        );
        fallback.key("Space", true);
        fallback.key("Space", false);
        fallback.pad(0, None);
        let frame = fallback.next();
        assert!(frame.jump && !frame.dash);
        assert_eq!(frame.move_y, 0.);
        assert_eq!(fallback.next(), InputFrame::default());
    }

    #[test]
    fn slots_rearm_independently_and_only_slot_zero_drives_bindings() {
        let mut input = bound(&["PadAxis:LeftStickY+"]);
        let active = PadState {
            buttons: 1,
            axes: [0., 0.75, 0., 0.],
        };
        input.pad(0, Some(active));
        input.pad(1, Some(PadState::default()));
        input.pad(1, Some(active));
        let frame = input.next();
        assert_eq!(frame.device.pads[1].unwrap().buttons, 1);
        assert_eq!(frame.device.pads[0].unwrap().buttons, 0);
        assert!(!frame.jump && frame.actions.is_empty());
        input.pad(0, Some(PadState::default()));
        input.pad(0, Some(active));
        let frame = input.next();
        assert!((frame.action_value(0) - 0.75).abs() < 0.001);
        assert!(!frame.jump && frame.move_y == 0.);
        input.pad(0, None);
        let frame = input.next();
        assert!(frame.device.pads[0].is_none() && frame.device.pads[1].is_some());
        assert!(frame.actions.is_empty());
        input.pad(0, Some(active));
        assert!(input.next().actions.is_empty());
        input.clear();
        assert_eq!(input.next(), InputFrame::default());
        let mut fallback = WebInput::new(Bindings::default());
        fallback.pad(0, Some(PadState::default()));
        fallback.pad(0, Some(active));
        let frame = fallback.next();
        assert!(frame.jump && frame.move_y == 1.);
        fallback.arrows(8);
        assert_eq!(fallback.next().move_y, 0.);
        fallback.arrows(0);
        fallback.pad(
            0,
            Some(PadState {
                buttons: 0,
                axes: [-0.5, 0.5, 0., 0.],
            }),
        );
        let frame = fallback.next();
        assert_eq!((frame.move_x, frame.move_y), (-1., 1.));
    }
}
