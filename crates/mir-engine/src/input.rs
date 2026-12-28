//! Physical key names are translated at the window boundary, before the fixed tick.
mod frame;
pub(crate) mod packed;
mod device;
pub use device::{DeviceInput, PadSample, TouchPhase, TouchPoint, MAX_TOUCHES, PAD_SLOTS, TEXT_BYTES};
#[cfg(not(target_arch = "wasm32"))]
pub mod gamepad;
pub mod sources;
pub use frame::{ActionMask, FrameEdges, InputFrame, MAX_CUSTOM_ACTIONS, PadTaps};
use crate::runtime::Input;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// A local presentation request for one controller slot. It never enters saved game state.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct RumbleRequest {
    /// Strong (low-frequency) motor level in 0..=1.
    pub strong: f32,
    /// Weak (high-frequency) motor level in 0..=1.
    pub weak: f32,
    /// Duration in milliseconds, at most 5000. Zero stops the effect.
    pub duration_ms: u32,
}

impl RumbleRequest {
    pub(crate) fn new(strong: f32, weak: f32, duration_ms: u32) -> Option<Self> {
        if !strong.is_finite() || !weak.is_finite() {
            return None;
        }
        Some(Self {
            strong: strong.clamp(0., 1.),
            weak: weak.clamp(0., 1.),
            duration_ms: duration_ms.min(5000),
        })
    }
}

pub(crate) const BUILTIN_ACTIONS: [&str; 6] = ["left", "right", "up", "down", "jump", "dash"];

/// The most input sources one action can hold.
pub const MAX_ACTION_SOURCES: usize = 8;

/// A named game action and the input sources bound to it.
///
/// Stored as `{"name", "keys": [first, second]}` while it has at most the two key slots,
/// which every released player reads, and as `{"name", "sources": [first, second, ...]}`
/// once it holds more. Players without input sources refuse that second form instead of
/// dropping the extra sources.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BindingAction {
    /// Action name: a letter followed by letters, digits or `_`, at most 64 characters.
    ///
    /// `left`, `right`, `up`, `down`, `jump` and `dash` drive built-in movement; other names become script actions.
    pub name: String,
    /// The first two sources, such as `KeyA` or `ArrowLeft`. Either slot may be empty;
    /// an empty slot keeps its position so stored rows keep their bytes.
    pub keys: [Option<String>; 2],
    /// Further sources after the two slots, never empty, at most
    /// [`MAX_ACTION_SOURCES`] in all.
    pub extra: Vec<String>,
    /// Stick deflection in thousandths past which this action's `PadAxis:` sources count
    /// as held, within [`sources::DEADZONES`]. Stored only when it is not
    /// [`sources::DEFAULT_DEADZONE`].
    pub deadzone: u16,
}
#[derive(Deserialize)]
#[serde(untagged)]
enum StoredAction {
    Keys(StoredKeys),
    Sources(StoredSources),
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredKeys {
    name: String,
    keys: [Option<String>; 2],
    #[serde(default = "default_deadzone")]
    deadzone: u16,
}
fn default_deadzone() -> u16 {
    sources::DEFAULT_DEADZONE
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredSources {
    name: String,
    sources: Vec<Option<String>>,
    #[serde(default = "default_deadzone")]
    deadzone: u16,
}
impl Serialize for BindingAction {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let custom_deadzone = self.deadzone != sources::DEFAULT_DEADZONE;
        let mut row =
            serializer.serialize_struct("BindingAction", 2 + usize::from(custom_deadzone))?;
        row.serialize_field("name", &self.name)?;
        if self.extra.is_empty() {
            row.serialize_field("keys", &self.keys)?;
        } else {
            row.serialize_field("sources", &SourceList(self))?;
        }
        if custom_deadzone {
            row.serialize_field("deadzone", &self.deadzone)?;
        }
        row.end()
    }
}
struct SourceList<'a>(&'a BindingAction);
impl Serialize for SourceList<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let row = self.0;
        serializer.collect_seq(
            row.keys
                .iter()
                .map(Option::as_deref)
                .chain(row.extra.iter().map(|source| Some(source.as_str()))),
        )
    }
}
impl<'de> Deserialize<'de> for BindingAction {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        Ok(match StoredAction::deserialize(deserializer).map_err(|_| {
            D::Error::custom(
                "an input action needs a name and either two key slots in `keys` or a `sources` list",
            )
        })? {
            StoredAction::Keys(StoredKeys {
                name,
                keys,
                deadzone,
            }) => Self {
                name,
                keys,
                extra: Vec::new(),
                deadzone,
            },
            StoredAction::Sources(StoredSources {
                name,
                sources,
                deadzone,
            }) => {
                let mut sources = sources.into_iter();
                let keys = [sources.next().flatten(), sources.next().flatten()];
                let extra = sources
                    .map(|source| {
                        source.ok_or_else(|| {
                            D::Error::custom(format!(
                                "input action {name}: only the first two sources can be empty"
                            ))
                        })
                    })
                    .collect::<Result<_, _>>()?;
                Self {
                    name,
                    keys,
                    extra,
                    deadzone,
                }
            }
        })
    }
}
impl BindingAction {
    /// An action named `name` with no sources.
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            keys: [None, None],
            extra: Vec::new(),
            deadzone: sources::DEFAULT_DEADZONE,
        }
    }
    /// The bound sources in order, skipping empty slots.
    pub fn sources(&self) -> impl Iterator<Item = &str> + Clone {
        self.keys
            .iter()
            .flatten()
            .chain(&self.extra)
            .map(String::as_str)
    }
    /// The number of source positions: the two slots and every further source.
    pub fn slot_count(&self) -> usize {
        2 + self.extra.len()
    }
    /// The source at position `index`, if bound.
    pub fn source(&self, index: usize) -> Option<&str> {
        match index {
            0 | 1 => self.keys[index].as_deref(),
            _ => self.extra.get(index - 2).map(String::as_str),
        }
    }
    /// Sets the source at position `index`, where `slot_count()` appends one.
    ///
    /// Clearing one of the two slots leaves it empty; clearing a later position removes it.
    pub fn set_source(&mut self, index: usize, source: Option<String>) {
        match (index, source) {
            (0 | 1, source) => self.keys[index] = source,
            (index, Some(source)) if index - 2 < self.extra.len() => self.extra[index - 2] = source,
            (_, Some(source)) => self.extra.push(source),
            (index, None) if index - 2 < self.extra.len() => {
                self.extra.remove(index - 2);
            }
            (_, None) => {}
        }
    }

    /// Check the identifier rules shared by the editor, replay tools and server.
    pub fn validate_name(name: &str) -> Result<(), String> {
        let mut chars = name.chars();
        if !chars.next().is_some_and(char::is_alphabetic)
            || !chars.all(|c| c.is_alphanumeric() || c == '_')
            || name.chars().count() > 64
        {
            return Err(
                "동작 이름은 문자로 시작하고 문자, 숫자, 밑줄을 사용해 64자 이내로 입력하세요."
                    .into(),
            );
        }
        Ok(())
    }
    /// Korean display name for a built-in action, or the name itself for custom actions.
    pub fn label(&self) -> &str {
        match self.name.as_str() {
            "left" => "왼쪽",
            "right" => "오른쪽",
            "up" => "위",
            "down" => "아래",
            "jump" => "점프",
            "dash" => "돌진",
            name => name,
        }
    }
}

type LegacyKeys = [[Option<String>; 2]; 6];
/// The project's keyboard bindings, one row per action.
///
/// Stored as six key pairs when the rows are exactly the built-in actions in order, and as named rows otherwise.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bindings(pub Vec<BindingAction>);

impl Serialize for Bindings {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.is_legacy_layout() {
            serializer.collect_seq(self.0.iter().map(|row| &row.keys))
        } else {
            self.0.serialize(serializer)
        }
    }
}
impl<'de> Deserialize<'de> for Bindings {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        fn legacy<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Bindings, D::Error> {
            LegacyKeys::deserialize(d).map(Bindings::from_legacy)
        }
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Layout {
            Legacy(#[serde(deserialize_with = "legacy")] Bindings),
            Named(Vec<BindingAction>),
        }
        let layout = Layout::deserialize(deserializer).map_err(|_| {
            serde::de::Error::custom(
                "bindings are six two-key arrays or a list of actions, each with a name and \
                 either two key slots in `keys` or a `sources` list whose first two entries \
                 alone may be null",
            )
        })?;
        Ok(match layout {
            Layout::Legacy(bindings) => bindings,
            Layout::Named(rows) => Self(rows),
        })
    }
}
impl Default for Bindings {
    fn default() -> Self {
        Self::from_legacy(
            [
                ["KeyA", "ArrowLeft"],
                ["KeyD", "ArrowRight"],
                ["KeyW", "ArrowUp"],
                ["KeyS", "ArrowDown"],
                ["Space", ""],
                ["ShiftLeft", "ShiftRight"],
            ]
            .map(|keys| keys.map(|key| (!key.is_empty()).then(|| key.to_owned()))),
        )
    }
}
impl Bindings {
    fn from_legacy(keys: LegacyKeys) -> Self {
        Self(
            BUILTIN_ACTIONS
                .into_iter()
                .zip(keys)
                .map(|(name, keys)| BindingAction {
                    name: name.into(),
                    keys,
                    extra: Vec::new(),
                    deadzone: sources::DEFAULT_DEADZONE,
                })
                .collect(),
        )
    }
    /// Whether the rows are exactly the built-in actions in order, each with at most its two
    /// key slots: the six key pairs every released player reads.
    pub(crate) fn is_legacy_layout(&self) -> bool {
        self.0
            .iter()
            .map(|row| row.name.as_str())
            .eq(BUILTIN_ACTIONS)
            && self
                .0
                .iter()
                .all(|row| row.extra.is_empty() && row.deadzone == sources::DEFAULT_DEADZONE)
    }
    /// Whether any row holds more than its two key slots or a key players before input
    /// sources do not read.
    pub(crate) fn uses_input_sources(&self) -> bool {
        self.0.iter().any(|row| {
            !row.extra.is_empty()
                || row.deadzone != sources::DEFAULT_DEADZONE
                || row.sources().any(|source| !sources::first_release_key(source))
        })
    }
    /// Whether any action is bound to a gamepad source, a mouse button or a custom
    /// deadzone, which players before gamepad and mouse sources do not read.
    pub(crate) fn uses_pad_or_mouse(&self) -> bool {
        self.0.iter().any(|row| {
            row.deadzone != sources::DEFAULT_DEADZONE
                || row
                    .sources()
                    .any(|source| sources::is_pad(source) || sources::MOUSE_BUTTONS.contains(&source))
        })
    }
    /// Whether `pad` holds any gamepad source some action is bound to. Hosts wait for this
    /// to clear before a newly connected or refocused pad drives the game.
    pub fn pad_holds_binding(&self, pad: &sources::PadState) -> bool {
        self.0.iter().any(|row| {
            let deadzone = f32::from(row.deadzone) / 1000.;
            row.sources()
                .any(|source| pad.held(source, deadzone) == Some(true))
        })
    }
    /// Whether any action is bound to a gamepad source. Hosts keep their fixed gamepad
    /// controls for games that bind none.
    pub fn uses_pad(&self) -> bool {
        self.0
            .iter()
            .any(|row| row.sources().any(sources::is_pad))
    }
    /// Appends an unbound action; fails when the name is invalid or already used.
    pub fn add(&mut self, name: &str) -> Result<(), String> {
        BindingAction::validate_name(name)?;
        if self.0.iter().any(|row| row.name == name) {
            return Err(format!("이미 등록된 동작입니다: {name}"));
        }
        if !BUILTIN_ACTIONS.contains(&name) && self.custom_actions().count() >= MAX_CUSTOM_ACTIONS {
            return Err(format!("사용자 동작은 {MAX_CUSTOM_ACTIONS}개까지 등록할 수 있습니다."));
        }
        self.0.push(BindingAction::new(name));
        Ok(())
    }
    pub(crate) fn control_hints(&self) -> [String; 3] {
        let key = |index: usize| {
            let raw = self
                .0
                .iter()
                .find(|row| row.name == BUILTIN_ACTIONS[index])
                .and_then(|row| row.sources().next())
                .unwrap_or("-");
            match raw {
                "ShiftLeft" | "ShiftRight" => "Shift",
                "ControlLeft" | "ControlRight" => "Ctrl",
                "AltLeft" | "AltRight" => "Alt",
                "ArrowLeft" => "←",
                "ArrowRight" => "→",
                "ArrowUp" => "↑",
                "ArrowDown" => "↓",
                _ => raw
                    .strip_prefix("Key")
                    .or_else(|| raw.strip_prefix("Digit"))
                    .unwrap_or(raw),
            }
        };
        let (l, r, j, d) = (key(0), key(1), key(4), key(5));
        [
            format!("이동 {l}/{r}, 점프 {j}, 돌진 {d}"),
            format!("Move {l}/{r}, Jump {j}, Dash {d}"),
            format!("移動 {l}/{r}、ジャンプ {j}、ダッシュ {d}"),
        ]
    }
    /// Returns true when the bindings equal the default WASD/arrow layout.
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }
    /// Returns true when `s` names a source a binding can hold (see [`sources`]).
    pub fn supported(s: &str) -> bool {
        sources::bindable(s)
    }
    /// Checks action names for validity and uniqueness, that at most
    /// [`MAX_CUSTOM_ACTIONS`] project-defined actions exist, that each action holds at most
    /// [`MAX_ACTION_SOURCES`] sources, and that each source is bindable and bound once.
    pub fn validate(&self) -> Result<(), String> {
        if self.custom_actions().count() > MAX_CUSTOM_ACTIONS {
            return Err(format!("At most {MAX_CUSTOM_ACTIONS} custom input actions are allowed"));
        }
        let mut used = BTreeSet::new();
        let mut names = BTreeSet::new();
        for action in &self.0 {
            BindingAction::validate_name(&action.name)?;
            if !names.insert(&action.name) {
                return Err(format!("Duplicate input action: {}", action.name));
            }
            if !sources::DEADZONES.contains(&action.deadzone) {
                return Err(format!(
                    "Input action {} needs a deadzone from {} to {} thousandths",
                    action.name,
                    sources::DEADZONES.start(),
                    sources::DEADZONES.end()
                ));
            }
            if action.slot_count() > MAX_ACTION_SOURCES {
                return Err(format!(
                    "Input action {} has more than {MAX_ACTION_SOURCES} sources",
                    action.name
                ));
            }
            for key in action.sources() {
                if !Self::supported(key) || !used.insert(key) {
                    return Err(format!("Invalid or duplicate game binding: {key}"));
                }
            }
        }
        Ok(())
    }
    /// Builds a tick input from the set of currently held key codes.
    pub fn input(&self, pressed: &BTreeSet<String>) -> Input {
        self.input_for(|key| pressed.contains(key))
    }

    /// Builds a tick input, asking `held` whether each bound source is down.
    ///
    /// Opposite directions cancel; custom actions are listed in `actions`.
    pub fn input_for(&self, mut held: impl FnMut(&str) -> bool) -> Input {
        self.input_with(|source, _| held(source))
    }

    /// Builds a tick input like [`Self::input_for`], also passing the action's stick
    /// deadzone (0..1) for `PadAxis:` sources.
    pub fn input_with(&self, mut held: impl FnMut(&str, f32) -> bool) -> Input {
        let mut input = Input::default();
        for row in &self.0 {
            let deadzone = f32::from(row.deadzone) / 1000.;
            if !row.sources().any(|source| held(source, deadzone)) {
                continue;
            }
            match row.name.as_str() {
                "left" => input.move_x -= 1.,
                "right" => input.move_x += 1.,
                "up" => input.move_y += 1.,
                "down" => input.move_y -= 1.,
                "jump" => input.jump = true,
                "dash" => input.dash = true,
                _ => input.actions.push(row.name.clone()),
            }
        }
        input
    }
}

// A press and release can both arrive before the next fixed tick.
/// Remembers button presses between fixed ticks so a quick tap is not lost.
#[derive(Default)]
pub struct ButtonEdges {
    jump: bool,
    dash: bool,
    actions: Vec<String>,
}
impl ButtonEdges {
    /// Records jump, dash and action presses that start between the `old` and `new` samples.
    pub fn observe(&mut self, old: &Input, new: &Input) {
        for name in &new.actions {
            if !old.actions.contains(name) && !self.actions.contains(name) {
                self.actions.push(name.clone());
            }
        }
        self.jump |= new.jump && !old.jump;
        self.dash |= new.dash && !old.dash;
    }
    /// Adds the recorded presses to `input` and clears them.
    pub fn consume(&mut self, input: &mut Input) {
        for name in self.actions.drain(..) {
            if !input.actions.contains(&name) {
                input.actions.push(name);
            }
        }
        input.jump |= std::mem::take(&mut self.jump);
        input.dash |= std::mem::take(&mut self.dash);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stored forms that existed before input sources: their bytes, and so the game ID and
    /// checkpoints of projects that use them, must not change.
    #[test]
    fn existing_binding_layouts_keep_their_bytes() {
        let project = crate::Project::new("Bytes".into(), "starter-2d").unwrap();
        assert!(!serde_json::to_string(&project).unwrap().contains("\"bindings\""));
        let mut pairs = Bindings::default();
        pairs.0[0].keys = [Some("KeyJ".into()), None];
        assert_eq!(
            serde_json::to_string(&pairs).unwrap(),
            r#"[["KeyJ",null],["KeyD","ArrowRight"],["KeyW","ArrowUp"],["KeyS","ArrowDown"],["Space",null],["ShiftLeft","ShiftRight"]]"#
        );
        let mut named = pairs.clone();
        named.add("interact").unwrap();
        named.0.last_mut().unwrap().keys[1] = Some("KeyE".into());
        assert_eq!(
            serde_json::to_string(&named).unwrap(),
            r#"[{"name":"left","keys":["KeyJ",null]},{"name":"right","keys":["KeyD","ArrowRight"]},{"name":"up","keys":["KeyW","ArrowUp"]},{"name":"down","keys":["KeyS","ArrowDown"]},{"name":"jump","keys":["Space",null]},{"name":"dash","keys":["ShiftLeft","ShiftRight"]},{"name":"interact","keys":[null,"KeyE"]}]"#
        );
        // The game ID hashes these bytes; `schema_v1_fixture_upgrades_to_the_v2_fixture`
        // also compares a stored named layout byte for byte.
        for bindings in [pairs, named] {
            let json = serde_json::to_string(&bindings).unwrap();
            assert_eq!(serde_json::from_str::<Bindings>(&json).unwrap(), bindings);
        }
    }

    #[test]
    fn actions_with_more_sources_use_a_list_old_players_refuse() {
        let mut bindings = Bindings::default();
        bindings.add("map").unwrap();
        let map = bindings.0.last_mut().unwrap();
        for (index, key) in [(1, "KeyM"), (2, "F1"), (3, "MetaLeft")] {
            map.set_source(index, Some(key.into()));
        }
        bindings.validate().unwrap();
        assert!(bindings.uses_input_sources());
        let json = serde_json::to_string(&bindings).unwrap();
        assert!(json.ends_with(r#"{"name":"map","sources":[null,"KeyM","F1","MetaLeft"]}]"#));
        assert_eq!(serde_json::from_str::<Bindings>(&json).unwrap(), bindings);
        // A first-release reader needs `keys` on every row, so it rejects the list.
        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct FirstRelease {
            name: String,
            keys: [Option<String>; 2],
        }
        assert!(serde_json::from_str::<Vec<FirstRelease>>(&json).is_err());

        // Six built-in rows with a third source on one are no longer six key pairs.
        let mut six = Bindings::default();
        six.0[4].set_source(2, Some("KeyK".into()));
        assert!(!six.is_legacy_layout());
        assert!(serde_json::to_string(&six).unwrap().contains(r#""sources":["Space",null,"KeyK"]"#));

        let map = bindings.0.last_mut().unwrap();
        map.set_source(2, None);
        assert_eq!(map.sources().collect::<Vec<_>>(), ["KeyM", "MetaLeft"]);
        map.set_source(1, None);
        assert_eq!(map.slot_count(), 3);
        assert!(serde_json::from_str::<Bindings>(r#"[{"name":"a","sources":["KeyA",null,null]}]"#).is_err());
        assert!(serde_json::from_str::<Bindings>(r#"[{"name":"a","keys":["KeyA",null],"sources":[]}]"#).is_err());
    }

    #[test]
    fn unassigned_player_mixes_keyboard_with_only_the_first_pad() {
        let mut bindings = Bindings::default();
        bindings.0[4].keys[1] = Some("Pad:South".into());
        let mut device = crate::input::DeviceInput::default();
        let pressed = crate::input::PadSample {
            buttons: 1,
            ..Default::default()
        };
        for slot in 0..device.pads.len() {
            device.pads.fill(None);
            device.pads[slot] = Some(pressed);
            let frame = bindings.sample_frame(&device, |_| false);
            assert_eq!(frame.jump, slot == 0);
            assert_eq!(frame.device.pads[slot], Some(pressed));
            assert!(bindings.sample_frame(&device, |key| key == "Space").jump);
        }
    }

    #[test]
    fn pad_and_mouse_sources_bind_with_a_stored_deadzone() {
        let mut bindings = Bindings::default();
        assert!(!bindings.uses_pad());
        bindings.0[0].set_source(2, Some("PadAxis:LeftStickX-".into()));
        bindings.0[4].keys[1] = Some("Pad:South".into());
        bindings.add("aim").unwrap();
        let aim = bindings.0.last_mut().unwrap();
        aim.keys[0] = Some("Mouse:Right".into());
        aim.deadzone = 250;
        bindings.validate().unwrap();
        assert!(bindings.uses_pad() && bindings.uses_input_sources());
        let json = serde_json::to_string(&bindings).unwrap();
        assert!(json.contains(r#"{"name":"jump","keys":["Space","Pad:South"]}"#));
        assert!(json.ends_with(r#"{"name":"aim","keys":["Mouse:Right",null],"deadzone":250}]"#));
        assert_eq!(serde_json::from_str::<Bindings>(&json).unwrap(), bindings);

        let pad = sources::PadState {
            buttons: 1,
            axes: [-0.3, 0., 0., 0.],
        };
        let mouse = ["Mouse:Right"];
        let input = bindings.input_with(|source, deadzone| {
            pad.held(source, deadzone).unwrap_or(mouse.contains(&source))
        });
        assert_eq!((input.move_x, input.jump), (0., true));
        assert_eq!(input.actions, ["aim"]);
        bindings.0[0].deadzone = 250;
        let input = bindings.input_with(|source, deadzone| pad.held(source, deadzone) == Some(true));
        assert_eq!(input.move_x, -1.);

        assert!(bindings.pad_holds_binding(&pad));
        assert!(!bindings.pad_holds_binding(&sources::PadState::default()));
        bindings.0[0].deadzone = 990;
        assert!(bindings.validate().unwrap_err().contains("deadzone"));

        // Six built-in rows keep a custom deadzone instead of becoming six key pairs.
        let mut six = Bindings::default();
        six.0[0].keys[1] = Some("PadAxis:LeftStickX-".into());
        six.0[0].deadzone = 250;
        assert!(!six.is_legacy_layout());
        let json = serde_json::to_string(&six).unwrap();
        assert_eq!(serde_json::from_str::<Bindings>(&json).unwrap(), six);
    }

    #[test]
    fn sources_are_checked_against_the_key_table() {
        let mut bindings = Bindings::default();
        bindings.add("interact").unwrap();
        for key in ["Escape", "Tab", "F3", "SuperLeft", "Meta", "Pad:C", "Mouse:Other", ""] {
            bindings.0.last_mut().unwrap().keys[0] = Some(key.into());
            assert!(bindings.validate().is_err(), "{key}");
        }
        bindings.0.last_mut().unwrap().keys[0] = Some("ArrowLeft".into());
        assert!(bindings.validate().unwrap_err().contains("duplicate"));
        let row = bindings.0.last_mut().unwrap();
        row.keys[0] = Some("F1".into());
        for key in ["F2", "F4", "F5", "F7", "F8", "F10", "F11"] {
            row.set_source(row.slot_count(), Some(key.into()));
        }
        assert_eq!(row.slot_count(), MAX_ACTION_SOURCES + 1);
        assert!(bindings.validate().unwrap_err().contains("more than"));
        bindings.0.last_mut().unwrap().extra.pop();
        bindings.validate().unwrap();
    }

    #[test]
    fn alternate_bindings_apply_one_direction_until_both_are_released() {
        let bindings = Bindings::default();
        let movement = |keys: &[&str]| {
            bindings
                .input(&keys.iter().copied().map(str::to_owned).collect())
                .move_x
        };
        assert_eq!(movement(&["KeyA", "ArrowLeft"]), -1.);
        assert_eq!(movement(&["KeyA"]), -1.);
        assert_eq!(movement(&["ArrowLeft"]), -1.);
        assert_eq!(movement(&["ArrowLeft", "ArrowRight"]), 0.);
        assert_eq!(movement(&["ArrowRight"]), 1.);
        assert_eq!(movement(&[]), 0.);
    }

    #[test]
    fn named_actions_survive_storage_and_taps() {
        let mut bindings = Bindings::default();
        let legacy = serde_json::to_value(&bindings).unwrap();
        assert!(legacy[0].is_array());
        assert_eq!(
            serde_json::from_value::<Bindings>(legacy).unwrap(),
            bindings
        );
        bindings.0.remove(0);
        bindings.add("상호작용").unwrap();
        bindings.add("interact").unwrap();
        assert!(bindings.add("interact").is_err());
        bindings.0.last_mut().unwrap().keys[1] = Some("KeyE".into());
        let named = serde_json::to_value(&bindings).unwrap();
        assert_eq!(serde_json::from_value::<Bindings>(named).unwrap(), bindings);
        let pressed = bindings.input(&BTreeSet::from(["KeyA".into(), "KeyE".into()]));
        assert_eq!(pressed.move_x, 0.);
        let mut edges = ButtonEdges::default();
        edges.observe(&Input::default(), &pressed);
        edges.observe(&pressed, &Input::default());
        let mut sample = Input::default();
        edges.consume(&mut sample);
        assert_eq!(sample.actions, ["interact"]);
        let mut next = Input::default();
        edges.consume(&mut next);
        assert!(next.actions.is_empty());
    }
    #[test]
    fn remapped_dash_survives_a_tap_between_ticks() {
        let mut bindings = Bindings::default();
        bindings.0[5].keys = [Some("KeyQ".into()), None];
        bindings.validate().unwrap();
        let pressed = bindings.input(&BTreeSet::from(["KeyQ".into()]));
        assert!(pressed.dash);
        let mut edges = ButtonEdges::default();
        let mut sampled = Input::default();
        edges.observe(&sampled, &pressed);
        edges.observe(&pressed, &sampled);
        edges.consume(&mut sampled);
        assert!(sampled.dash);
        sampled.dash = false;
        edges.consume(&mut sampled);
        assert!(!sampled.dash);
        bindings.0[0].keys[1] = Some("KeyQ".into());
        assert!(bindings.validate().is_err());
    }
}
