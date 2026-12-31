//! Resolve the legacy named input representation to the current indexed frame.

use super::{Action, Input, json};
use crate::input::{ActionMask, Bindings, InputFrame, MAX_CUSTOM_ACTIONS};

pub(super) fn read<'a>(
    raw: &'a [u8],
    bindings: &Bindings,
    legacy: bool,
) -> Option<(Action, Option<&'a [u8]>)> {
    let mut input = Input::default();
    let mut seen = 0u8;
    let mut actions = ActionMask::default();
    let mut names = None;
    json::members(raw, |key, value| {
        let index = match key {
            "move_x" => 0,
            "move_y" => 1,
            "jump" => 2,
            "dash" => 3,
            "clicked_button" => 4,
            "actions" => 5,
            _ => return None,
        };
        let bit = 1 << index;
        if seen & bit != 0 {
            return None;
        }
        seen |= bit;
        match index {
            0 => input.move_x = serde_json::from_slice(value).ok()?,
            1 => input.move_y = serde_json::from_slice(value).ok()?,
            2 => input.jump = serde_json::from_slice(value).ok()?,
            3 => input.dash = serde_json::from_slice(value).ok()?,
            4 => {
                if value != b"null" {
                    let mut id = [0; 45];
                    input.clicked_button =
                        Some(super::Uuid::try_parse(json::fixed_string(value, &mut id)?).ok()?);
                }
            }
            5 => {
                json::array(value, |item| {
                    // Binding names contain at most 64 Unicode scalar values.
                    let mut storage = [0; 64 * 4];
                    let mut len = 0usize;
                    json::unescape(item, |part| {
                        let end = len + part.len();
                        if let Some(slot) = storage.get_mut(len..end) {
                            slot.copy_from_slice(part);
                        }
                        len = end;
                        Some(())
                    })?;
                    // Legacy replay ignores unbound names, including names
                    // longer than a project's binding limit.
                    if let Some(name) = storage.get(..len)
                        && let Some(id) = bindings.custom_actions()
                            .position(|candidate| candidate.as_bytes() == name)
                    {
                        if id >= MAX_CUSTOM_ACTIONS {
                            return None;
                        }
                        actions.insert(id);
                    }
                    names = Some(value);
                    Some(())
                })?;
            }
            _ => unreachable!("checked input field"),
        }
        Some(())
    })?;
    if seen & 0b111 != 0b111 {
        return None;
    }
    if legacy {
        input.move_x = crate::runtime::input_axis(input.move_x);
        input.move_y = crate::runtime::input_axis(input.move_y);
    }
    if actions == ActionMask::default() {
        return Some((Action::Tick(input), names));
    }
    let frame = InputFrame {
        actions,
        move_x: input.move_x,
        move_y: input.move_y,
        jump: input.jump,
        dash: input.dash,
        clicked_button: input.clicked_button,
        ..Default::default()
    };
    Some((Action::Frame(frame), names))
}

pub(super) fn same_names(first: Option<&[u8]>, second: Option<&[u8]>) -> bool {
    match (first, second) {
        (Some(first), Some(second)) => first == second || json::same_strings(first, second),
        (None, None) => true,
        _ => false,
    }
}
