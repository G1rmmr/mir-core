//! Native input accumulated between fixed ticks. The window callback owns the
//! device state. The simulation and checkpoint receive the same copyable frame.
use super::{GameKeys, gamepad::Gamepad};
use mir_engine::input::{
    Bindings, DeviceInput, FrameEdges, InputFrame, PAD_SLOTS, PadTaps, TouchPhase, sources::PadState,
};
use winit::{
    dpi::{PhysicalPosition, PhysicalSize},
    event::{MouseScrollDelta, TouchPhase as Phase},
    keyboard::KeyCode,
};

pub(super) struct Controls {
    keys: GameKeys,
    taps: FrameEdges,
    pad_taps: FrameEdges,
    player_taps: PadTaps,
    devices: DeviceInput,
    pads: [Gamepad; 4],
}

impl Controls {
    pub fn new(bindings: &Bindings) -> Self {
        Self {
            keys: GameKeys::new(bindings),
            taps: FrameEdges::default(),
            pad_taps: FrameEdges::default(),
            player_taps: PadTaps::default(),
            devices: DeviceInput::default(),
            pads: Default::default(),
        }
    }

    /// Clear pending actions and impulses when switching menus, keeping the cursor.
    pub fn clear(&mut self) {
        self.keys.clear();
        self.taps = FrameEdges::default();
        self.pad_taps = FrameEdges::default();
        self.player_taps = PadTaps::default();
        let (pointer, viewport) = (self.devices.pointer, self.devices.viewport);
        self.devices = DeviceInput::default();
        self.devices.pointer = pointer;
        self.devices.viewport = viewport;
    }

    pub fn reset(&mut self) {
        self.clear();
        self.devices = DeviceInput::default();
        self.pads = Default::default();
    }

    pub fn suppress_menu_pad(&mut self) {
        self.pad_taps = FrameEdges::default();
        self.player_taps = PadTaps::default();
        for pad in &mut self.pads {
            pad.suppress_until_release();
        }
    }

    fn sample(&self, bindings: &Bindings, menu: bool) -> InputFrame {
        let mut devices = self.devices;
        devices.set_mouse_buttons(self.keys.mouse_buttons());
        for (slot, pad) in self.pads.iter().enumerate() {
            devices.set_pad(slot, pad.state(menu).copied());
        }
        let mut frame =
            bindings.sample_frame(&devices, |key| self.keys.held.get(key) == Some(&true));
        self.pads[0].apply(&mut frame, menu, bindings);
        frame
    }

    // Latch keyboard/mouse and pad edges separately, even when they share an
    // action. Touch taps are handled exclusively by DeviceInput so an unrelated
    // key or pad event cannot latch a subsequently canceled contact.
    fn keys_only(&self, bindings: &Bindings) -> InputFrame {
        bindings.frame_with(|source, _| self.keys.held.get(source) == Some(&true))
    }

    fn pad_only(&self, bindings: &Bindings) -> InputFrame {
        let mut device = DeviceInput::default();
        device.set_pad(0, self.pads[0].state(false).copied());
        let mut frame = bindings.sample_frame(&device, |_| false);
        self.pads[0].apply(&mut frame, false, bindings);
        frame
    }

    pub fn tick(&mut self, bindings: &Bindings, menu: bool) -> InputFrame {
        let mut frame = self.sample(bindings, menu);
        self.taps.consume(&mut frame);
        let mut player_taps = std::mem::take(&mut self.player_taps);
        if menu {
            self.pad_taps = FrameEdges::default();
        } else {
            self.pad_taps.consume(&mut frame);
            for slot in 0..PAD_SLOTS {
                if frame.device.pads[slot].is_some() {
                    player_taps.complete(slot, &bindings.sample_pad(&frame.device, slot));
                } else {
                    player_taps.set(slot, false, false);
                }
            }
            frame.pad_taps = player_taps;
        }
        self.devices.finish_tick();
        frame
    }

    pub fn key(&mut self, bindings: &Bindings, _menu: bool, key: KeyCode, pressed: bool) {
        if pressed {
            let old = self.keys_only(bindings);
            if self.keys.set(key, true) {
                self.taps.observe(&old, &self.keys_only(bindings));
            }
        } else {
            self.keys.set(key, false);
        }
    }

    pub fn mouse(&mut self, bindings: &Bindings, _menu: bool, name: &str, pressed: bool) {
        let old = self.keys_only(bindings);
        if self.keys.set_name(name, pressed) && pressed {
            self.taps.observe(&old, &self.keys_only(bindings));
        }
    }

    /// Slot zero controls the menu and legacy digital mappings. Other slots
    /// report their own state without stealing menu focus.
    pub fn pads(
        &mut self,
        bindings: &Bindings,
        menu: bool,
        samples: [Option<(usize, u16, PadState)>; 4],
    ) -> u16 {
        let id = samples[0].map(|(id, _, _)| id);
        let old = if !menu && id.is_some() && id == self.pads[0].controller_id() {
            Some(self.pad_only(bindings))
        } else {
            // The old controller's edges have no owner after a disconnect or reassignment.
            self.pad_taps = FrameEdges::default();
            None
        };
        let mut pressed = 0;
        for (slot, (pad, sample)) in self.pads.iter_mut().zip(samples).enumerate() {
            let same_pad = !menu
                && pad.controller_id().is_some()
                && sample.is_some_and(|(id, _, _)| Some(id) == pad.controller_id());
            let mut device = DeviceInput::default();
            let old = same_pad.then(|| {
                device.set_pad(slot, pad.state(false).copied());
                bindings.sample_pad(&device, slot)
            });
            let buttons = pad.update_pad(sample, bindings);
            if let Some(old) = old {
                device.set_pad(slot, pad.state(false).copied());
                self.player_taps.observe(slot, &old, &bindings.sample_pad(&device, slot));
            } else {
                self.player_taps.set(slot, false, false);
            }
            if slot == 0 {
                pressed = buttons;
            }
        }
        if let Some(old) = old {
            self.pad_taps.observe(&old, &self.pad_only(bindings));
        }
        pressed
    }

    /// A hotplug can reuse a backend ID during one poll. Drop latches for that lifetime.
    pub fn reset_pad_slots(&mut self, slots: u8) {
        for (slot, pad) in self.pads.iter_mut().enumerate() {
            if slots & (1 << slot) != 0 {
                *pad = Gamepad::default();
                self.player_taps.set(slot, false, false);
                if slot == 0 {
                    self.pad_taps = FrameEdges::default();
                }
            }
        }
    }

    pub fn add_pad_taps(&mut self, taps: PadTaps) {
        for slot in 0..PAD_SLOTS {
            let (old_jump, old_dash) = self.player_taps.get(slot);
            let (jump, dash) = taps.get(slot);
            self.player_taps.set(slot, old_jump || jump, old_dash || dash);
        }
    }

    pub fn pointer(&mut self, point: Option<PhysicalPosition<f64>>, size: PhysicalSize<u32>) {
        if let Some([x, y]) = point.and_then(|point| normalized(point, size)) {
            self.devices
                .set_viewport(size.width as f32, size.height as f32);
            self.devices.set_pointer(x, y);
        } else {
            self.devices.clear_pointer();
        }
    }

    pub fn touch(
        &mut self,
        id: u64,
        location: PhysicalPosition<f64>,
        phase: Phase,
        size: PhysicalSize<u32>,
    ) {
        // A minimized window can receive a final end/cancel. Release the slot
        // even though it has no drawable area to normalize against.
        let (x, y) = match normalized(location, size) {
            Some([x, y]) => {
                self.devices
                    .set_viewport(size.width as f32, size.height as f32);
                (x, y)
            }
            None if matches!(phase, Phase::Ended | Phase::Cancelled) => (0., 0.),
            None => return,
        };
        let phase = match phase {
            Phase::Started => TouchPhase::Start,
            Phase::Moved => TouchPhase::Move,
            Phase::Ended => TouchPhase::End,
            Phase::Cancelled => TouchPhase::Cancel,
        };
        // DeviceInput latches a complete tap itself. A canceled start must
        // never turn into a pending digital action.
        self.devices.touch(id, x, y, phase);
    }

    /// `scale` is the window's scale factor: winit reports pixel scrolling in physical
    /// pixels, while a wheel line is 40 logical pixels in the editor and browser too.
    pub fn wheel(&mut self, delta: MouseScrollDelta, scale: f64) {
        let (x, y) = match delta {
            MouseScrollDelta::LineDelta(x, y) => (x, y),
            MouseScrollDelta::PixelDelta(p) => {
                let p = p.to_logical::<f64>(scale);
                (p.x as f32 / 40., p.y as f32 / 40.)
            }
        };
        self.devices.add_wheel(x, y);
    }

    pub fn text(&mut self, text: &str) {
        self.devices.push_text(text);
    }
}

/// winit positions and window extents are both physical pixels, including on
/// high-DPI screens. Keep y pointing down. Drags can leave the drawable area.
fn normalized(point: PhysicalPosition<f64>, size: PhysicalSize<u32>) -> Option<[f32; 2]> {
    if size.width == 0 || size.height == 0 || !point.x.is_finite() || !point.y.is_finite() {
        return None;
    }
    Some([
        (point.x / f64::from(size.width)) as f32,
        (point.y / f64::from(size.height)) as f32,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gamepad::{ACCEPT, RIGHT};
    use winit::event::MouseScrollDelta::{LineDelta, PixelDelta};

    fn bindings(sources: &[&str]) -> Bindings {
        let mut bindings = Bindings::default();
        for (i, source) in sources.iter().enumerate() {
            bindings.add(&format!("action{i}")).unwrap();
            bindings.0.last_mut().unwrap().keys[0] = Some((*source).to_owned());
        }
        bindings.validate().unwrap();
        bindings
    }

    #[test]
    fn short_key_and_mouse_presses_latch_once_and_focus_loss_clears_devices() {
        let bindings = bindings(&["KeyE", "Mouse:Back"]);
        let mut controls = Controls::new(&bindings);
        for held in [true, false] {
            controls.key(&bindings, false, KeyCode::KeyE, held);
            controls.mouse(&bindings, false, "Mouse:Back", held);
            controls.key(&bindings, false, KeyCode::Space, held);
        }
        let frame = controls.tick(&bindings, false);
        assert!(frame.jump && frame.actions.contains(0) && frame.actions.contains(1));
        assert_eq!(frame.device.mouse_buttons, 0);
        assert_eq!(controls.tick(&bindings, false), InputFrame::default());

        controls.mouse(&bindings, false, "Mouse:Forward", true);
        assert_eq!(controls.tick(&bindings, false).device.mouse_buttons, 1 << 4);
        controls.key(&bindings, false, KeyCode::KeyE, true);
        controls.wheel(LineDelta(1., -1.), 1.);
        controls.text("한글");
        controls.pointer(Some(PhysicalPosition::new(1., 1.)), PhysicalSize::new(4, 4));
        controls.reset();
        assert_eq!(controls.tick(&bindings, false), InputFrame::default());
    }

    #[test]
    fn pointer_and_wheel_use_viewport_coordinates_and_only_impulses_expire() {
        let bindings = Bindings::default();
        let mut controls = Controls::new(&bindings);
        let size = PhysicalSize::new(1600, 800);
        controls.pointer(Some(PhysicalPosition::new(400., 600.)), size);
        controls.wheel(LineDelta(1., -1.), 1.);
        controls.wheel(PixelDelta(PhysicalPosition::new(-20., 120.)), 1.);
        controls.text("A");
        controls.text("한글");
        let first = controls.tick(&bindings, false).device;
        assert_eq!(first.viewport, Some([1600, 800]));
        assert_eq!(first.pointer, Some([16384, 49151]));
        assert_eq!(first.wheel, [128, 512]);
        assert_eq!(first.text(), "A한글");
        let next = controls.tick(&bindings, false).device;
        assert_eq!(next.pointer, first.pointer);
        assert_eq!(next.wheel, [0, 0]);
        assert_eq!(next.text(), "");
        // 80 physical pixels on a 2x display are one 40-point line, as in the editor.
        controls.wheel(PixelDelta(PhysicalPosition::new(80., 0.)), 2.);
        assert_eq!(controls.tick(&bindings, false).device.wheel, [256, 0]);

        controls.pointer(Some(PhysicalPosition::new(-1., 200.)), size);
        assert_eq!(controls.tick(&bindings, false).device.pointer, None);
        controls.pointer(Some(PhysicalPosition::new(1., 1.)), PhysicalSize::new(0, 0));
        assert_eq!(controls.tick(&bindings, false).device.pointer, None);
    }

    #[test]
    fn touch_world_without_pointer_resets_on_focus_loss() {
        let bindings = Bindings::default();
        let mut controls = Controls::new(&bindings);
        let size = PhysicalSize::new(800, 400);
        let project = mir_engine::Project::new("Touch".into(), "empty").unwrap();
        let mut runtime = mir_engine::runtime::Runtime::new(&project).unwrap();
        for (id, x) in [(17, 200.), (29, 600.)] {
            controls.touch(id, PhysicalPosition::new(x, 200.), Phase::Started, size);
        }
        runtime.step_frame(1. / 60., &controls.tick(&bindings, false));
        assert_eq!(runtime.pointer_world(), None);
        assert!(runtime.touch_world(0).unwrap()[0] < 0.);
        assert!(runtime.touch_world(1).unwrap()[0] > 0.);
        controls.reset();
        runtime.step_frame(1. / 60., &controls.tick(&bindings, false));
        assert_eq!(runtime.touch_world(0), None);
        assert_eq!(runtime.touch_world(1), None);
    }

    #[test]
    fn touch_taps_end_and_cancel_independently_even_when_minimized() {
        let bindings = bindings(&["Touch:TopLeft", "Touch:BottomRight"]);
        let mut controls = Controls::new(&bindings);
        let size = PhysicalSize::new(960, 540);
        let a = PhysicalPosition::new(2., 2.);
        let b = PhysicalPosition::new(940., 500.);
        controls.touch(17, a, Phase::Started, size);
        controls.touch(29, b, Phase::Started, size);
        controls.touch(17, a, Phase::Ended, size);
        let first = controls.tick(&bindings, false);
        assert!(first.actions.contains(0) && first.actions.contains(1));
        assert_eq!(first.device.touches[0].unwrap().phase, TouchPhase::Tap);
        let second = controls.tick(&bindings, false);
        assert!(!second.actions.contains(0) && second.actions.contains(1));
        assert!(second.device.touches[0].is_none());
        assert_eq!(second.device.touches[1].unwrap().id, 29);
        controls.touch(29, b, Phase::Cancelled, PhysicalSize::new(0, 0));
        let last = controls.tick(&bindings, false);
        assert!(last.actions.is_empty());
        assert_eq!(last.device.touches[1].unwrap().phase, TouchPhase::Cancel);
        assert!(
            controls
                .tick(&bindings, false)
                .device
                .touches
                .iter()
                .all(Option::is_none)
        );
        controls.touch(39, a, Phase::Started, size);
        controls.touch(39, a, Phase::Cancelled, size);
        assert!(controls.tick(&bindings, false).actions.is_empty());
    }

    #[test]
    fn a_key_event_between_touch_start_and_cancel_does_not_latch_the_touch() {
        let bindings = bindings(&["Touch:TopLeft", "KeyE"]);
        let mut controls = Controls::new(&bindings);
        let size = PhysicalSize::new(960, 540);
        let point = PhysicalPosition::new(2., 2.);
        controls.touch(7, point, Phase::Started, size);
        controls.key(&bindings, false, KeyCode::KeyE, true);
        controls.key(&bindings, false, KeyCode::KeyE, false);
        controls.touch(7, point, Phase::Cancelled, size);
        let frame = controls.tick(&bindings, false);
        assert!(!frame.actions.contains(0) && frame.actions.contains(1));
        assert_eq!(frame.device.touches[0].unwrap().phase, TouchPhase::Cancel);
        assert!(controls.tick(&bindings, false).actions.is_empty());
    }

    #[test]
    fn disconnect_and_reassignment_drop_only_the_old_pads_taps() {
        let mut bindings = bindings(&["KeyE", "Mouse:Back", "Pad:South"]);
        // Even a key tap for the same action as a held pad button must survive.
        bindings.0[6].keys[1] = Some("Pad:East".into());
        bindings.validate().unwrap();
        let mut samples = [None; 4];
        for replacement in [None, Some((13, 0, PadState::default()))] {
            let mut controls = Controls::new(&bindings);
            samples[0] = Some((12, 0, PadState::default()));
            controls.pads(&bindings, false, samples);
            samples[0] = Some((
                12,
                ACCEPT,
                PadState {
                    buttons: 3,
                    ..Default::default()
                },
            ));
            controls.pads(&bindings, false, samples);
            for held in [true, false] {
                controls.key(&bindings, false, KeyCode::KeyE, held);
                controls.mouse(&bindings, false, "Mouse:Back", held);
            }
            samples[0] = replacement;
            controls.pads(&bindings, false, samples);
            let frame = controls.tick(&bindings, false);
            assert!(frame.actions.contains(0) && frame.actions.contains(1));
            assert!(!frame.actions.contains(2));
            assert!(controls.tick(&bindings, false).actions.is_empty());

            let fixed = Bindings::default();
            let mut controls = Controls::new(&fixed);
            samples[0] = Some((12, 0, PadState::default()));
            controls.pads(&fixed, false, samples);
            samples[0] = Some((12, ACCEPT, PadState::default()));
            controls.pads(&fixed, false, samples);
            samples[0] = replacement;
            controls.pads(&fixed, false, samples);
            assert!(!controls.tick(&fixed, false).jump);
        }
    }

    #[test]
    fn pads_keep_slots_disconnected_and_route_only_slot_zero_to_bindings() {
        let bindings = bindings(&["PadAxis:RightStickX+"]);
        let mut controls = Controls::new(&bindings);
        let mut samples = [None; 4];
        samples[0] = Some((12, 0, PadState::default()));
        samples[3] = Some((44, 0, PadState::default()));
        controls.pads(&bindings, false, samples);
        let axis = PadState {
            buttons: 1,
            axes: [0., 0., 0.75, 0.],
        };
        samples[3] = Some((44, RIGHT | ACCEPT, axis));
        assert_eq!(controls.pads(&bindings, false, samples), 0);
        let frame = controls.tick(&bindings, false);
        assert_eq!(
            (frame.move_x, frame.jump, frame.actions.is_empty()),
            (0., false, true)
        );
        assert_eq!(frame.device.pads[3].unwrap().buttons, 1);
        assert!(frame.device.pads[1].is_none());
        samples[0] = Some((12, ACCEPT, axis));
        assert_eq!(controls.pads(&bindings, false, samples), ACCEPT);
        let frame = controls.tick(&bindings, false);
        assert!(!frame.jump && frame.actions.contains(0));
        assert!((frame.action_value(0) - 0.75).abs() < 0.0001);
        assert_eq!(controls.tick(&bindings, true), InputFrame::default());
        samples[0] = None;
        controls.pads(&bindings, false, samples);
        let next = controls.tick(&bindings, false);
        assert!(next.device.pads[0].is_none() && next.device.pads[3].is_some());
        assert!(next.actions.is_empty());
    }

    #[test]
    fn assigned_pad_taps_are_consumed_once_and_cleared_by_lifetime() {
        let bindings = Bindings::default();
        let mut controls = Controls::new(&bindings);
        let left = PadState { axes: [-1., 0., 0., 0.], ..Default::default() };
        let mut samples = [
            Some((10, 0, PadState::default())),
            None,
            Some((12, 0, PadState::default())),
            None,
        ];
        controls.pads(&bindings, false, samples);
        samples[0] = Some((10, 0, left));
        samples[2] = Some((12, ACCEPT, PadState { buttons: 5, ..Default::default() }));
        controls.pads(&bindings, false, samples);
        samples[2] = Some((12, 0, PadState::default()));
        controls.pads(&bindings, false, samples);
        let tap = controls.tick(&bindings, false);
        assert_eq!(tap.pad_taps.get(2), (true, true));
        assert!(!tap.jump && !tap.dash);
        assert_eq!(bindings.sample_pad(&tap.device, 0).move_x, -1.);
        assert_eq!(controls.tick(&bindings, false).pad_taps, PadTaps::default());

        // Press and release within the backend's event drain, even though its final
        // state has no buttons pressed. Another slot's direction stays held.
        let mut drained = PadTaps::default();
        drained.set(2, true, false);
        controls.add_pad_taps(drained);
        let tap = controls.tick(&bindings, false);
        assert_eq!(tap.pad_taps.get(2), (true, false));
        assert_eq!(controls.tick(&bindings, false).pad_taps, PadTaps::default());

        controls.add_pad_taps(drained);
        controls.reset_pad_slots(1 << 2);
        controls.pads(&bindings, false, samples);
        let reconnected = controls.tick(&bindings, false);
        assert_eq!(reconnected.pad_taps, PadTaps::default());
        assert_eq!(bindings.sample_pad(&reconnected.device, 0).move_x, -1.);

        controls.add_pad_taps(drained);
        controls.tick(&bindings, true);
        assert_eq!(controls.tick(&bindings, false).pad_taps, PadTaps::default());
        controls.add_pad_taps(drained);
        controls.reset();
        assert_eq!(controls.tick(&bindings, false), InputFrame::default());
    }

    #[test]
    fn menu_accept_never_becomes_a_gameplay_jump_and_quick_pad_taps_survive() {
        let bindings = Bindings::default();
        let mut controls = Controls::new(&bindings);
        let neutral = [Some((0, 0, PadState::default())), None, None, None];
        let pressed = [Some((0, ACCEPT, PadState::default())), None, None, None];
        controls.pads(&bindings, true, neutral);
        assert_eq!(controls.pads(&bindings, true, pressed), ACCEPT);
        controls.suppress_menu_pad();
        controls.pads(&bindings, false, pressed);
        assert!(!controls.tick(&bindings, false).jump);
        controls.pads(&bindings, false, neutral);
        controls.pads(&bindings, false, pressed);
        controls.pads(&bindings, false, neutral);
        assert!(controls.tick(&bindings, false).jump);
        assert!(!controls.tick(&bindings, false).jump);
    }
}
