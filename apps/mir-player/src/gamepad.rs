use mir_engine::input::{InputFrame, sources::PadState};

pub use mir_engine::input::gamepad::{ACCEPT, BACK, DOWN, LEFT, RIGHT, SELECT, START, UP};

#[derive(Default)]
pub struct Gamepad {
    controller: Option<usize>,
    waiting_for_release: bool,
    held: u16,
    state: PadState,
}

impl Gamepad {
    pub fn controller_id(&self) -> Option<usize> {
        self.controller
    }

    pub fn suppress_until_release(&mut self) {
        self.held = 0;
        self.state = PadState::default();
        self.waiting_for_release = true;
    }

    #[cfg(test)]
    pub fn update(&mut self, sample: Option<(usize, u16)>) -> u16 {
        self.update_pad(
            sample.map(|(id, buttons)| (id, buttons, PadState::default())),
            &mir_engine::input::Bindings::default(),
        )
    }

    /// Takes a new sample and returns the newly pressed fixed-control bits. A newly
    /// connected or suppressed pad reads as released until every control is let go.
    pub fn update_pad(
        &mut self,
        sample: Option<(usize, u16, PadState)>,
        bindings: &mir_engine::input::Bindings,
    ) -> u16 {
        let Some((controller, buttons, state)) = sample else {
            *self = Self::default();
            return 0;
        };
        if self.controller != Some(controller) {
            *self = Self {
                controller: Some(controller),
                waiting_for_release: true,
                ..Self::default()
            };
        }
        if self.waiting_for_release {
            self.waiting_for_release =
                buttons != 0 || state.buttons != 0 || bindings.pad_holds_binding(&state);
            return 0;
        }
        let pressed = buttons & !self.held;
        self.held = buttons;
        self.state = state;
        pressed
    }

    /// The pad's buttons and sticks for bindings with gamepad sources; none while a menu
    /// is open, like the fixed controls.
    pub fn state(&self, menu: bool) -> Option<&PadState> {
        (!menu && self.controller.is_some() && !self.waiting_for_release).then_some(&self.state)
    }

    /// Adds the fixed gamepad controls, which only games without gamepad bindings use.
    pub fn apply(&self, input: &mut InputFrame, menu: bool, bindings: &mir_engine::input::Bindings) {
        if menu || bindings.uses_pad() {
            return;
        }
        mir_engine::input::gamepad::apply_frame(self.held, input);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mir_engine::{
        Project,
        input::{Bindings, gamepad::DASH},
        runtime::{Runtime, checkpoint, events::Event, exposure_trace},
    };
    use crate::{GameKeys, KeyCode};

    #[test]
    fn gamepad_bindings_replace_the_fixed_controls() {
        let mut bindings = Bindings::default();
        bindings.0[4].keys[1] = Some("Pad:East".into());
        let mut pad = Gamepad::default();
        let east = PadState { buttons: 1 << 1, axes: [0.; 4] };
        let tilted = PadState { buttons: 0, axes: [0., 0., 0.3, 0.] };
        let mut aim = bindings.clone();
        aim.0[5].keys[1] = Some("PadAxis:RightStickX+".into());
        aim.0[5].deadzone = 250;
        // A held right stick keeps a new pad waiting when an action is bound to it.
        pad.update_pad(Some((0, 0, tilted)), &aim);
        assert_eq!(pad.update_pad(Some((0, BACK, east)), &aim), 0);
        pad.update_pad(Some((0, 0, PadState::default())), &aim);
        assert_eq!(pad.update_pad(Some((0, BACK, east)), &bindings), BACK);
        let keys = GameKeys::new(&bindings);
        let mut input = keys.input_pad(&bindings, pad.state(false));
        pad.apply(&mut input, false, &bindings);
        assert!(input.jump);
        assert!(!keys.input_pad(&bindings, pad.state(true)).jump);
        // The fixed controls stay for games without gamepad bindings.
        pad.update_pad(Some((0, ACCEPT, PadState { buttons: 1, axes: [0.; 4] })), &bindings);
        let mut fixed = InputFrame::default();
        pad.apply(&mut fixed, false, &Bindings::default());
        assert!(fixed.jump);
        let mut bound = InputFrame::default();
        pad.apply(&mut bound, false, &bindings);
        assert!(!bound.jump);
    }

    #[test]
    fn disconnect_and_focus_reset_clear_held_controls() {
        let mut pad = Gamepad::default();
        assert_eq!(pad.update(Some((0, 0))), 0);
        assert_eq!(pad.update(Some((0, ACCEPT | RIGHT))), ACCEPT | RIGHT);
        assert_eq!(pad.update(Some((0, ACCEPT | RIGHT))), 0);
        let mut active = InputFrame::default();
        pad.apply(&mut active, false, &Bindings::default());
        assert!(active.jump);
        assert_eq!(active.move_x, 1.);

        for mut reset in [std::mem::take(&mut pad), Gamepad::default()] {
            reset.update(None);
            let mut input = InputFrame::default();
            reset.apply(&mut input, false, &Bindings::default());
            assert_eq!(input, InputFrame::default());
            assert_eq!(reset.update(Some((1, ACCEPT | RIGHT))), 0);
            reset.apply(&mut input, false, &Bindings::default());
            assert_eq!(input, InputFrame::default());
            reset.update(Some((1, 0)));
            assert_eq!(reset.update(Some((1, ACCEPT))), ACCEPT);
            reset.apply(&mut input, true, &Bindings::default());
            assert_eq!(input, InputFrame::default());
        }
    }

    #[test]
    fn keyboard_and_gamepad_bindings_win_with_the_same_logical_inputs() {
        let mut project = Project::new("Input parity".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        project.scene = serde_json::from_str(include_str!(
            "../../../examples/pressure-plate-room/scenes/main.mirscene"
        ))
        .unwrap();
        let replay = exposure_trace::read_inputs(
            include_bytes!("../../../examples/pressure-plate-room/replay.json").as_slice(),
        )
        .unwrap();
        let bindings = Bindings::default();
        let mut keyboard_game = Runtime::new(&project).unwrap();
        let mut pad_game = Runtime::new(&project).unwrap();
        let mut pad = Gamepad::default();
        pad.update(Some((0, 0)));
        let mut completed = false;
        let mut keys = GameKeys::new(&bindings);
        for expected in replay {
            let mut buttons = 0;
            for (active, key, button) in [
                (expected.move_x > 0., KeyCode::ArrowRight, RIGHT),
                (expected.move_x < 0., KeyCode::ArrowLeft, LEFT),
                (expected.move_y > 0., KeyCode::ArrowUp, UP),
                (expected.move_y < 0., KeyCode::ArrowDown, DOWN),
                (expected.jump, KeyCode::Space, ACCEPT),
                (expected.dash, KeyCode::ShiftRight, DASH),
            ] {
                keys.set(key, active);
                if active {
                    buttons |= button;
                }
            }
            let from_keyboard = keys.input_pad(&bindings, None);
            pad.update(Some((0, buttons)));
            let mut from_pad = InputFrame::default();
            pad.apply(&mut from_pad, false, &bindings);
            let expected = keyboard_game.input_frame(&expected);
            assert_eq!(from_keyboard, expected);
            assert_eq!(from_pad, expected);
            keyboard_game.step_frame(1. / 60., &from_keyboard);
            pad_game.step_frame(1. / 60., &from_pad);
            assert_eq!(keyboard_game.events.current(), pad_game.events.current());
            completed |= pad_game
                .events
                .current()
                .iter()
                .any(|e| matches!(e, Event::GoalReached { .. }));
        }
        assert!(completed);
        let hash = checkpoint::state_hash(&keyboard_game).unwrap();
        assert_eq!(hash, checkpoint::state_hash(&pad_game).unwrap());
        println!("Keyboard and gamepad replay state {hash}");
        let restart = mir_engine::runtime::ROOM_RESTART_CONTROL;
        let view = mir_engine::render::View::default();
        let scene = pad_game.presentation_snapshot_for(&view);
        let mut buttons = Vec::new();
        crate::menu::focus_order(&scene, &pad_game.options, &mut buttons);
        assert_eq!(buttons, [restart]);
        pad_game.step_frame(
            1. / 60.,
            &InputFrame {
                clicked_button: Some(restart),
                ..Default::default()
            },
        );
        assert!(!pad_game.room_won());
        assert!(
            pad_game
                .events
                .current()
                .iter()
                .all(|e| !matches!(e, Event::AchievementUnlocked { .. }))
        );
    }
}
