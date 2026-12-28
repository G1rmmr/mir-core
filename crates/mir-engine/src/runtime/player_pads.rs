use crate::{
    Entity,
    input::{Bindings, InputFrame, PAD_SLOTS, PadTaps},
};

/// A slot owns its button history. Any controllers sharing it read the same tick result.
pub(super) struct PlayerPads {
    bindings: Bindings,
    held: PadTaps,
    pressed: PadTaps,
    frames: [InputFrame; PAD_SLOTS],
}

impl PlayerPads {
    pub(super) fn new(bindings: Bindings) -> Self {
        Self {
            bindings,
            held: PadTaps::default(),
            pressed: PadTaps::default(),
            frames: [InputFrame::default(); PAD_SLOTS],
        }
    }

    pub(super) fn reset(&mut self) {
        self.held = PadTaps::default();
        self.pressed = PadTaps::default();
        self.frames.fill(InputFrame::default());
    }

    pub(super) fn sample(&mut self, input: &InputFrame, blocked: bool) {
        for slot in 0..PAD_SLOTS {
            let mut frame = self.bindings.sample_pad(&input.device, slot);
            let (old_jump, old_dash) = self.held.get(slot);
            self.held.set(slot, frame.jump, frame.dash);
            if blocked {
                self.pressed.set(slot, false, false);
                self.frames[slot] = InputFrame::default();
                continue;
            }
            let (jump_tap, dash_tap) = if input.device.pads[slot].is_some() {
                input.pad_taps.get(slot)
            } else {
                (false, false)
            };
            self.pressed.set(
                slot,
                jump_tap || (frame.jump && !old_jump),
                dash_tap || (frame.dash && !old_dash),
            );
            frame.jump |= jump_tap;
            frame.dash |= dash_tap;
            self.frames[slot] = frame;
        }
    }

    pub(super) fn held(&self) -> PadTaps {
        self.held
    }

    pub(super) fn frame(&self, entity: &Entity) -> Option<&InputFrame> {
        let slot = usize::from(entity.player_controller.as_ref()?.pad_slot?);
        self.frames.get(slot)
    }

    pub(super) fn controls(&self, entity: &Entity) -> Option<(&InputFrame, bool, bool)> {
        let slot = usize::from(entity.player_controller.as_ref()?.pad_slot?);
        let (jump, dash) = self.pressed.get(slot);
        Some((self.frames.get(slot)?, jump, dash))
    }
}
