//! Names of the input sources a binding can use.
//!
//! Keyboard keys use the W3C `KeyboardEvent.code` names, which are also winit's `KeyCode`
//! names except that winit calls the two Meta keys `SuperLeft` and `SuperRight`. Gamepad
//! buttons are `Pad:` names in the W3C standard gamepad order, stick directions are
//! `PadAxis:` names with the direction last (up is `+` on Y), and mouse buttons are `Mouse:`
//! names. Hosts translate their own values to these names before asking a binding.

/// Every bindable keyboard key, in winit's declaration order.
pub const KEY_NAMES: [&str; 193] = [
    "Backquote",
    "Backslash",
    "BracketLeft",
    "BracketRight",
    "Comma",
    "Digit0",
    "Digit1",
    "Digit2",
    "Digit3",
    "Digit4",
    "Digit5",
    "Digit6",
    "Digit7",
    "Digit8",
    "Digit9",
    "Equal",
    "IntlBackslash",
    "IntlRo",
    "IntlYen",
    "KeyA",
    "KeyB",
    "KeyC",
    "KeyD",
    "KeyE",
    "KeyF",
    "KeyG",
    "KeyH",
    "KeyI",
    "KeyJ",
    "KeyK",
    "KeyL",
    "KeyM",
    "KeyN",
    "KeyO",
    "KeyP",
    "KeyQ",
    "KeyR",
    "KeyS",
    "KeyT",
    "KeyU",
    "KeyV",
    "KeyW",
    "KeyX",
    "KeyY",
    "KeyZ",
    "Minus",
    "Period",
    "Quote",
    "Semicolon",
    "Slash",
    "AltLeft",
    "AltRight",
    "Backspace",
    "CapsLock",
    "ContextMenu",
    "ControlLeft",
    "ControlRight",
    "Enter",
    "MetaLeft",
    "MetaRight",
    "ShiftLeft",
    "ShiftRight",
    "Space",
    "Tab",
    "Convert",
    "KanaMode",
    "Lang1",
    "Lang2",
    "Lang3",
    "Lang4",
    "Lang5",
    "NonConvert",
    "Delete",
    "End",
    "Help",
    "Home",
    "Insert",
    "PageDown",
    "PageUp",
    "ArrowDown",
    "ArrowLeft",
    "ArrowRight",
    "ArrowUp",
    "NumLock",
    "Numpad0",
    "Numpad1",
    "Numpad2",
    "Numpad3",
    "Numpad4",
    "Numpad5",
    "Numpad6",
    "Numpad7",
    "Numpad8",
    "Numpad9",
    "NumpadAdd",
    "NumpadBackspace",
    "NumpadClear",
    "NumpadClearEntry",
    "NumpadComma",
    "NumpadDecimal",
    "NumpadDivide",
    "NumpadEnter",
    "NumpadEqual",
    "NumpadHash",
    "NumpadMemoryAdd",
    "NumpadMemoryClear",
    "NumpadMemoryRecall",
    "NumpadMemoryStore",
    "NumpadMemorySubtract",
    "NumpadMultiply",
    "NumpadParenLeft",
    "NumpadParenRight",
    "NumpadStar",
    "NumpadSubtract",
    "Escape",
    "Fn",
    "FnLock",
    "PrintScreen",
    "ScrollLock",
    "Pause",
    "BrowserBack",
    "BrowserFavorites",
    "BrowserForward",
    "BrowserHome",
    "BrowserRefresh",
    "BrowserSearch",
    "BrowserStop",
    "Eject",
    "LaunchApp1",
    "LaunchApp2",
    "LaunchMail",
    "MediaPlayPause",
    "MediaSelect",
    "MediaStop",
    "MediaTrackNext",
    "MediaTrackPrevious",
    "Power",
    "Sleep",
    "AudioVolumeDown",
    "AudioVolumeMute",
    "AudioVolumeUp",
    "WakeUp",
    "Hyper",
    "Turbo",
    "Abort",
    "Resume",
    "Suspend",
    "Again",
    "Copy",
    "Cut",
    "Find",
    "Open",
    "Paste",
    "Props",
    "Select",
    "Undo",
    "Hiragana",
    "Katakana",
    "F1",
    "F2",
    "F3",
    "F4",
    "F5",
    "F6",
    "F7",
    "F8",
    "F9",
    "F10",
    "F11",
    "F12",
    "F13",
    "F14",
    "F15",
    "F16",
    "F17",
    "F18",
    "F19",
    "F20",
    "F21",
    "F22",
    "F23",
    "F24",
    "F25",
    "F26",
    "F27",
    "F28",
    "F29",
    "F30",
    "F31",
    "F32",
    "F33",
    "F34",
    "F35",
];

/// Keys the player and editor handle before game bindings: settings, focus, debug and
/// checkpoints. Binding them would never reach the game.
pub const RESERVED_KEYS: [&str; 5] = ["Escape", "Tab", "F3", "F6", "F9"];

/// Gamepad buttons the player keeps for itself: Start opens and closes the settings menu.
pub const RESERVED_PAD_BUTTONS: [&str; 1] = ["Pad:Start"];

/// Gamepad buttons, indexed like the buttons of a W3C standard gamepad. The triggers are
/// pressed past the platform's own threshold.
pub const PAD_BUTTONS: [&str; 17] = [
    "Pad:South",
    "Pad:East",
    "Pad:West",
    "Pad:North",
    "Pad:LeftShoulder",
    "Pad:RightShoulder",
    "Pad:LeftTrigger",
    "Pad:RightTrigger",
    "Pad:Select",
    "Pad:Start",
    "Pad:LeftStick",
    "Pad:RightStick",
    "Pad:DPadUp",
    "Pad:DPadDown",
    "Pad:DPadLeft",
    "Pad:DPadRight",
    "Pad:Mode",
];

/// Stick directions: entry `2 * axis` is the negative and `2 * axis + 1` the positive
/// direction of [`PadState::axes`]`[axis]`.
pub const PAD_AXES: [&str; 8] = [
    "PadAxis:LeftStickX-",
    "PadAxis:LeftStickX+",
    "PadAxis:LeftStickY-",
    "PadAxis:LeftStickY+",
    "PadAxis:RightStickX-",
    "PadAxis:RightStickX+",
    "PadAxis:RightStickY-",
    "PadAxis:RightStickY+",
];

/// Mouse buttons. The left button counts only when the press does not land on a game UI
/// button.
pub const MOUSE_BUTTONS: [&str; 5] = [
    "Mouse:Left",
    "Mouse:Right",
    "Mouse:Middle",
    "Mouse:Back",
    "Mouse:Forward",
];

/// Nine equal regions of the game viewport, in row-major order.
pub const TOUCH_ZONES: [&str; 9] = [
    "Touch:TopLeft", "Touch:Top", "Touch:TopRight",
    "Touch:Left", "Touch:Center", "Touch:Right",
    "Touch:BottomLeft", "Touch:Bottom", "Touch:BottomRight",
];

/// The stick deflection, in thousandths, past which a stick direction counts as held,
/// unless an action sets its own.
pub const DEFAULT_DEADZONE: u16 = 500;
/// The allowed range of an action's deadzone, in thousandths.
pub const DEADZONES: std::ops::RangeInclusive<u16> = 50..=950;

/// One gamepad's state, sampled by the host outside the simulation.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PadState {
    /// Bit `i` is set while [`PAD_BUTTONS`]`[i]` is pressed.
    pub buttons: u32,
    /// Left stick X and Y, right stick X and Y, each -1..=1 with right and up positive.
    pub axes: [f32; 4],
}
impl PadState {
    /// Whether `source` is held, or `None` when it is not a gamepad source. A stick
    /// direction is held at or past `deadzone` (0..1).
    pub fn held(&self, source: &str, deadzone: f32) -> Option<bool> {
        if let Some(index) = PAD_BUTTONS.iter().position(|name| *name == source) {
            return Some(self.buttons & (1 << index) != 0);
        }
        let index = PAD_AXES.iter().position(|name| *name == source)?;
        let value = super::device::signed(self.axes[index / 2]);
        let threshold = super::device::signed(deadzone);
        Some(if index % 2 == 0 {
            value <= -threshold
        } else {
            value >= threshold
        })
    }
}

/// Whether `source` is a gamepad button or stick direction.
pub fn is_pad(source: &str) -> bool {
    PAD_BUTTONS.contains(&source) || PAD_AXES.contains(&source)
}

/// The keys bindings accepted before input sources, which every released player reads.
pub(crate) fn first_release_key(name: &str) -> bool {
    name.strip_prefix("Key")
        .is_some_and(|v| v.len() == 1 && v.as_bytes()[0].is_ascii_uppercase())
        || name
            .strip_prefix("Digit")
            .is_some_and(|v| v.len() == 1 && v.as_bytes()[0].is_ascii_digit())
        || name
            .strip_prefix("Numpad")
            .is_some_and(|v| v.len() == 1 && v.as_bytes()[0].is_ascii_digit())
        || matches!(
            name,
            "Space"
                | "ArrowLeft"
                | "ArrowRight"
                | "ArrowUp"
                | "ArrowDown"
                | "Enter"
                | "ShiftLeft"
                | "ShiftRight"
                | "Comma"
                | "Period"
                | "Slash"
                | "Semicolon"
                | "Quote"
                | "BracketLeft"
                | "BracketRight"
                | "Minus"
                | "Equal"
                | "Backslash"
                | "Backquote"
        )
}

/// Returns true when `name` is a source a binding can hold.
pub fn bindable(name: &str) -> bool {
    (KEY_NAMES.contains(&name) && !RESERVED_KEYS.contains(&name))
        || (is_pad(name) && !RESERVED_PAD_BUTTONS.contains(&name))
        || MOUSE_BUTTONS.contains(&name)
        || TOUCH_ZONES.contains(&name)
}

/// Every source a binding can hold: keys, then gamepad buttons and sticks, then mouse
/// buttons and touch zones.
pub fn all() -> impl Iterator<Item = &'static str> + Clone {
    KEY_NAMES
        .into_iter()
        .filter(|key| !RESERVED_KEYS.contains(key))
        .chain(PAD_BUTTONS.into_iter().filter(|button| !RESERVED_PAD_BUTTONS.contains(button)))
        .chain(PAD_AXES)
        .chain(MOUSE_BUTTONS)
        .chain(TOUCH_ZONES)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_names_are_unique_and_cover_the_first_release_keys() {
        let mut sorted = KEY_NAMES.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), KEY_NAMES.len());
        assert!(
            KEY_NAMES
                .iter()
                .all(|key| !key.is_empty() && !key.contains(':'))
        );
        let first: Vec<_> = KEY_NAMES
            .iter()
            .filter(|key| first_release_key(key))
            .collect();
        assert_eq!(first.len(), 26 + 10 + 10 + 19);
        assert!(
            RESERVED_KEYS
                .iter()
                .all(|key| KEY_NAMES.contains(key) && !bindable(key))
        );
        assert!(bindable("MetaLeft") && !bindable("SuperLeft") && !bindable("Meta"));
        assert_eq!(all().count(), KEY_NAMES.len() - RESERVED_KEYS.len() + 16 + 8 + 5 + TOUCH_ZONES.len());
        assert!(!bindable("Pad:Start"));
        assert!(all().all(bindable));
        assert!(!bindable("Pad:C") && !bindable("PadAxis:LeftStickX") && !bindable("Mouse:Other"));
    }

    #[test]
    fn pad_sources_read_buttons_and_stick_directions() {
        let pad = PadState {
            buttons: 1 << 5,
            axes: [-0.6, 0.3, 0., 0.],
        };
        assert_eq!(pad.held("Pad:RightShoulder", 0.5), Some(true));
        assert_eq!(pad.held("Pad:South", 0.5), Some(false));
        assert_eq!(pad.held("PadAxis:LeftStickX-", 0.5), Some(true));
        assert_eq!(pad.held("PadAxis:LeftStickX+", 0.5), Some(false));
        assert_eq!(pad.held("PadAxis:LeftStickY+", 0.5), Some(false));
        assert_eq!(pad.held("PadAxis:LeftStickY+", 0.25), Some(true));
        assert_eq!(pad.held("KeyA", 0.5), None);
    }
}
