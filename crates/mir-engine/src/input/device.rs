//! Quantize at capture, so a replay never depends on a device or the playback window.
use super::sources::PadState;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Number of simultaneous player slots in a recording.
pub const PAD_SLOTS: usize = 4;
/// Number of independent contacts tracked at once.
pub const MAX_TOUCHES: usize = 8;
/// Capacity of committed UTF-8 text per tick, in bytes.
pub const TEXT_BYTES: usize = 64;

fn unit(value: f32) -> u16 {
    (value.clamp(0., 1.) * u16::MAX as f32).round() as u16
}

pub(super) fn signed(value: f32) -> i16 {
    (super::super::runtime::input_axis(value) * i16::MAX as f32).round() as i16
}

/// State of one physical pad. Slot numbers, not backend device IDs, are persistent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PadSample {
    /// W3C standard button bits, indexed by `PAD_BUTTONS`.
    #[serde(skip_serializing_if = "empty")]
    pub buttons: u32,
    /// Lx, Ly, Rx, Ry in signed normalized units, positive Y up.
    #[serde(skip_serializing_if = "empty")]
    pub axes: [i16; 4],
}

impl PadSample {
    /// Reconstruct the host-independent sample used by the binding evaluator.
    pub fn state(self) -> PadState {
        PadState {
            buttons: self.buttons,
            axes: self.axes.map(|v| v as f32 / i16::MAX as f32),
        }
    }
}

/// Contact lifetime. A tap begins and ends between consecutive simulation ticks.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TouchPhase {
    /// First sample.
    Start,
    /// Continued contact, including a stationary finger.
    Move,
    /// Last sample.
    End,
    /// Contact lost without a release.
    Cancel,
    /// A full press and release sampled in one tick.
    Tap,
}

/// A contact in the same normalized coordinate space as the pointer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TouchPoint {
    /// ID assigned by the input device.
    pub id: u64,
    /// X and Y normalized to 0..=65535, origin at the top left.
    pub position: [u16; 2],
    /// Phase at this tick.
    pub phase: TouchPhase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Text {
    bytes: [u8; TEXT_BYTES],
    len: u8,
}

impl Default for Text {
    fn default() -> Self {
        Self {
            bytes: [0; TEXT_BYTES],
            len: 0,
        }
    }
}

impl Text {
    fn get(&self) -> &str {
        std::str::from_utf8(&self.bytes[..self.len as usize])
            .expect("only complete characters stored")
    }

    fn append(&mut self, value: &str) {
        let start = self.len as usize;
        let len = value.floor_char_boundary(TEXT_BYTES - start);
        self.bytes[start..start + len].copy_from_slice(&value.as_bytes()[..len]);
        self.len += len as u8;
    }
}

impl Serialize for Text {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.get())
    }
}

impl<'de> Deserialize<'de> for Text {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        if value.len() > TEXT_BYTES {
            return Err(serde::de::Error::custom(
                "Input text exceeds 64 UTF-8 bytes",
            ));
        }
        let mut out = Self::default();
        out.append(&value);
        Ok(out)
    }
}

fn empty<T: Default + PartialEq>(v: &T) -> bool {
    v == &T::default()
}

/// Bounded, copyable samples. The serialized form contains no world coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DeviceInput {
    /// Normalized viewport position. None means the pointer is outside or absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pointer: Option<[u16; 2]>,
    /// Logical width and height at capture. Missing dimensions use the reference 16:9 view.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub viewport: Option<[u16; 2]>,
    /// Held mouse buttons in binding order.
    #[serde(skip_serializing_if = "empty")]
    pub mouse_buttons: u8,
    /// Horizontal and vertical wheel impulses in 1/256 lines.
    #[serde(skip_serializing_if = "empty")]
    pub wheel: [i16; 2],
    /// Stable gamepad slots. A vacant slot remains distinct from a neutral pad.
    #[serde(skip_serializing_if = "empty")]
    pub pads: [Option<PadSample>; PAD_SLOTS],
    /// Contacts in arrival order with stable slots until release.
    #[serde(skip_serializing_if = "empty")]
    pub touches: [Option<TouchPoint>; MAX_TOUCHES],
    #[serde(skip_serializing_if = "empty")]
    text: Text,
}

impl DeviceInput {
    /// Sets the aspect ratio used to reconstruct world coordinates.
    pub fn set_viewport(&mut self, width: f32, height: f32) {
        self.viewport = (width.is_finite() && height.is_finite() && width > 0. && height > 0.)
            .then(|| {
                [
                    (width.round() as u16).max(1),
                    (height.round() as u16).max(1),
                ]
            });
    }

    /// Capture normalized screen coordinates. Off-screen samples do not clamp to an edge.
    pub fn set_pointer(&mut self, x: f32, y: f32) {
        self.pointer =
            ((0.0..=1.).contains(&x) && (0.0..=1.).contains(&y)).then(|| [unit(x), unit(y)]);
    }

    /// The pointer has left the game viewport.
    pub fn clear_pointer(&mut self) {
        self.pointer = None;
    }

    /// Set the five button bits in `MOUSE_BUTTONS` order.
    pub fn set_mouse_buttons(&mut self, mask: u8) {
        self.mouse_buttons = mask & 31;
    }

    /// Accumulate lines of scroll, positive Y up.
    pub fn add_wheel(&mut self, x: f32, y: f32) {
        for (acc, amount) in self.wheel.iter_mut().zip([x, y]) {
            if amount.is_finite() {
                *acc = acc.saturating_add((amount * 256.).round() as i16);
            }
        }
    }

    /// Append committed text, fitting whole UTF-8 characters only. No IME preedit is stored.
    pub fn push_text(&mut self, value: &str) {
        self.text.append(value);
    }

    /// Text committed this tick.
    pub fn text(&self) -> &str {
        self.text.get()
    }

    /// Update a slot or clear it on disconnect.
    pub fn set_pad(&mut self, slot: usize, pad: Option<PadState>) {
        if let Some(sample) = self.pads.get_mut(slot) {
            *sample = pad.map(|pad| PadSample {
                buttons: pad.buttons & 0x1ffff,
                axes: pad.axes.map(signed),
            });
        }
    }

    /// Track a contact by ID. Ignore late updates and excess contacts without evicting others.
    pub fn touch(&mut self, id: u64, x: f32, y: f32, mut phase: TouchPhase) {
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        let existing = self
            .touches
            .iter()
            .position(|p| p.is_some_and(|p| p.id == id));
        let slot = existing.or_else(|| {
            matches!(phase, TouchPhase::Start | TouchPhase::Tap)
                .then(|| self.touches.iter().position(Option::is_none))
                .flatten()
        });
        let Some(index) = slot else { return };
        if let Some(old) = self.touches[index] {
            match (old.phase, phase) {
                (TouchPhase::Start, TouchPhase::Move) => phase = TouchPhase::Start,
                (TouchPhase::Start, TouchPhase::End) => phase = TouchPhase::Tap,
                (TouchPhase::Cancel | TouchPhase::End | TouchPhase::Tap, TouchPhase::Move) => {
                    return;
                }
                _ => {}
            }
        }
        self.touches[index] = Some(TouchPoint {
            id,
            position: [unit(x), unit(y)],
            phase,
        });
    }

    /// Consume only impulses, keeping held state for the next fixed tick.
    pub fn finish_tick(&mut self) {
        self.wheel = [0; 2];
        self.text = Text::default();
        for contact in &mut self.touches {
            if let Some(touch) = contact {
                match touch.phase {
                    TouchPhase::Start => touch.phase = TouchPhase::Move,
                    TouchPhase::Move => {}
                    _ => *contact = None,
                }
            }
        }
    }

    pub(super) fn valid(&self) -> bool {
        self.mouse_buttons < 32
            && !self.viewport.is_some_and(|v| v.contains(&0))
            && self
                .pads
                .iter()
                .flatten()
                .all(|p| p.buttons < 1 << 17 && !p.axes.contains(&i16::MIN))
            && self.touches.iter().enumerate().all(|(i, value)| {
                value.is_none_or(|touch| {
                    !self.touches[..i]
                        .iter()
                        .flatten()
                        .any(|other| other.id == touch.id)
                })
            })
    }

    /// Project the captured pointer through the 2D camera at the start of a tick.
    pub fn pointer_world(&self, view: &crate::camera::View) -> Option<[f32; 2]> {
        self.project_world(view, self.pointer?)
    }

    pub(crate) fn project_world(
        &self,
        view: &crate::camera::View,
        [x, y]: [u16; 2],
    ) -> Option<[f32; 2]> {
        if view.mode == "3d" {
            return None;
        }
        let [width, height] = self.viewport.unwrap_or([16, 9]);
        if width == 0 || height == 0 {
            return None;
        }
        if view.has_overlays() || view.framing.has_projection() {
            return view.pointer_world_2d(
                x as f32 / u16::MAX as f32 * width as f32,
                y as f32 / u16::MAX as f32 * height as f32,
                u32::from(width), u32::from(height),
            );
        }
        let zoom = view.zoom.clamp(0.2, 500.);
        Some([
            view.center[0]
                + (2. * x as f32 / u16::MAX as f32 - 1.) * zoom * (width as f32 / height as f32),
            view.center[1] + (1. - 2. * y as f32 / u16::MAX as f32) * zoom,
        ])
    }
}
