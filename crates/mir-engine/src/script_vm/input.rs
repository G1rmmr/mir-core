//! Read-only fixed-tick input for the mir_v2 guest ABI.
use super::{Caller, Error, Frame, Host, IMPORT_MODULE_V2, Linker, guest_text, host_error, parts};
use crate::input::{ActionMask, InputFrame, PAD_SLOTS, TouchPhase};

/// Imports through which a script observes the raw device sample of a frame.
pub(crate) const DEVICE_IMPORTS: [&str; 4] =
    ["input_pointer", "input_pad", "input_touch", "input_text"];

pub(super) fn is_import(name: &str) -> bool {
    matches!(
        name,
        "input_action" | "input_pointer" | "input_pad" | "input_touch" | "input_text"
    )
}

/// The action change masks are set by the same comparisons that publish
/// ActionChanged. A transition stays visible to every callback in this tick.
#[derive(Default, Clone, Copy)]
pub(crate) struct Sample {
    pub(crate) frame: InputFrame,
    pub(crate) world: Option<[f32; 2]>,
    pub(crate) changed: u8,
    pub(crate) custom_changed: ActionMask,
    previous_mouse: u8,
    previous_pads: [u32; PAD_SLOTS],
}

impl Sample {
    pub(crate) fn begin(&mut self, next: &InputFrame) {
        self.previous_mouse = self.frame.device.mouse_buttons;
        self.previous_pads = self
            .frame
            .device
            .pads
            .map(|pad| pad.map_or(0, |p| p.buttons));
        self.frame = *next;
        self.changed = 0;
        self.custom_changed = ActionMask::default();
    }

    /// Treats the mouse and pad buttons down in `device` as already held, so the next
    /// [`begin`](Self::begin) reports no press for them.
    pub(crate) fn hold_device(&mut self, device: &crate::input::DeviceInput) {
        self.frame.device.mouse_buttons = device.mouse_buttons;
        self.frame.device.pads = device.pads;
    }

    fn action(&self, names: &[(String, bool)], name: &str, kind: u32) -> f32 {
        let f = &self.frame;
        let built_in =
            |index: u8, value: f32| (value, value > 0., self.changed & (1u8 << index) != 0);
        let (value, down, changed) = match name {
            "left" => built_in(0, (-f.move_x).max(0.)),
            "right" => built_in(1, f.move_x.max(0.)),
            "up" => built_in(2, f.move_y.max(0.)),
            "down" => built_in(3, (-f.move_y).max(0.)),
            "jump" => built_in(4, flag(f.jump)),
            "dash" => built_in(5, flag(f.dash)),
            _ => {
                let Some(i) = names.iter().position(|(n, _)| n == name) else {
                    return 0.;
                };
                (
                    f.action_value(i),
                    f.actions.contains(i),
                    self.custom_changed.contains(i),
                )
            }
        };
        match kind {
            0 => value,
            1 => flag(changed && down),
            2 => flag(changed && !down),
            _ => 0.,
        }
    }

    fn pointer(&self, field: u32) -> f32 {
        let d = &self.frame.device;
        match field {
            0..=1 => d
                .pointer
                .map_or(f32::NAN, |p| normalized(p[field as usize])),
            2..=3 => self.world.map_or(f32::NAN, |p| p[field as usize - 2]),
            4..=5 => f32::from(d.wheel[field as usize - 4]) / 256.,
            6..=20 => button(
                d.mouse_buttons.into(),
                self.previous_mouse.into(),
                field - 6,
                5,
            ),
            _ => 0.,
        }
    }

    fn pad(&self, slot: u32, field: u32) -> f32 {
        let i = slot as usize;
        let Some(&sample) = self.frame.device.pads.get(i) else {
            return 0.;
        };
        match field {
            0 => flag(sample.is_some()),
            1..=4 => sample.map_or(0., |p| {
                f32::from(p.axes[field as usize - 1]) / f32::from(i16::MAX)
            }),
            5..=55 => button(
                sample.map_or(0, |p| p.buttons),
                self.previous_pads[i],
                field - 5,
                17,
            ),
            _ => 0.,
        }
    }
}

fn normalized(value: u16) -> f32 {
    f32::from(value) / f32::from(u16::MAX)
}

fn flag(value: bool) -> f32 {
    f32::from(u8::from(value))
}

fn button(held: u32, previous: u32, field: u32, count: u32) -> f32 {
    let bits = match field / count {
        0 => held,
        1 => held & !previous,
        2 => previous & !held,
        _ => return 0.,
    };
    flag(bits & (1 << (field % count)) != 0)
}

fn sample(frame: &Frame) -> &Sample {
    // Allocated at instantiation only for modules importing these functions.
    frame
        .input
        .as_deref()
        .expect("input import classified at link time")
}

fn output(memory: &mut [u8], ptr: u32, len: usize) -> Result<&mut [u8], Error> {
    memory
        .get_mut(ptr as usize..)
        .and_then(|tail| tail.get_mut(..len))
        .ok_or_else(|| host_error("Input buffer is outside guest memory."))
}

pub(super) fn register(linker: &mut Linker<Host>) -> Result<(), Error> {
    let module = IMPORT_MODULE_V2;
    linker.func_wrap(
        module,
        "input_action",
        |mut c: Caller<Host>, ptr: u32, len: u32, kind: u32| -> Result<f32, Error> {
            let (mem, host) = parts(&mut c)?;
            let name = guest_text(mem, ptr, len, 256)?;
            Ok(sample(&host.frame).action(&host.frame.actions, name, kind))
        },
    )?;
    linker.func_wrap(module, "input_pointer", |c: Caller<Host>, field: u32| {
        sample(&c.data().frame).pointer(field)
    })?;
    linker.func_wrap(
        module,
        "input_pad",
        |c: Caller<Host>, slot: u32, field: u32| sample(&c.data().frame).pad(slot, field),
    )?;
    linker.func_wrap(
        module,
        "input_touch",
        |mut c: Caller<Host>, slot: u32, ptr: u32| -> Result<i32, Error> {
            let touches = &sample(&c.data().frame).frame.device.touches;
            let Some(touch) = touches.get(slot as usize).copied().flatten() else {
                return Ok(0);
            };
            let (mem, _) = parts(&mut c)?;
            let bytes = output(mem, ptr, 20)?;
            let phase: u32 = match touch.phase {
                TouchPhase::Start => 0,
                TouchPhase::Move => 1,
                TouchPhase::End => 2,
                TouchPhase::Cancel => 3,
                TouchPhase::Tap => 4,
            };
            bytes[..8].copy_from_slice(&touch.id.to_le_bytes());
            bytes[8..12].copy_from_slice(&normalized(touch.position[0]).to_le_bytes());
            bytes[12..16].copy_from_slice(&normalized(touch.position[1]).to_le_bytes());
            bytes[16..].copy_from_slice(&phase.to_le_bytes());
            Ok(1)
        },
    )?;
    linker.func_wrap(
        module,
        "input_text",
        |mut c: Caller<Host>, ptr: u32, capacity: u32| -> Result<i32, Error> {
            let (mem, host) = parts(&mut c)?;
            let text = sample(&host.frame).frame.device.text();
            let n = text.floor_char_boundary(capacity as usize);
            if n != 0 {
                output(mem, ptr, n)?.copy_from_slice(&text.as_bytes()[..n]);
            }
            Ok(n as i32)
        },
    )?;
    Ok(())
}
