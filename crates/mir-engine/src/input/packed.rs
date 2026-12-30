//! Checkpoint v5 stores each frame as a small base64 string, not another JSON
//! object escaped inside the checksummed envelope. No native struct layout is
//! persisted. All numbers are little endian and each variable list has a mask.
use super::{ActionMask, InputFrame, PadSample, TEXT_BYTES, TouchPhase, TouchPoint};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Deserializer, Serializer};
use std::io::{Read, Write};

const MAX_BYTES: usize = 512;
const JUMP: u8 = 1;
const DASH: u8 = 2;
const CLICK: u8 = 4;
const POINTER: u8 = 8;
const VIEWPORT: u8 = 16;
const PAD_TAPS: u8 = 32;

fn mask<T>(slots: &[Option<T>]) -> u8 {
    slots
        .iter()
        .enumerate()
        .fold(0, |bits, (i, p)| bits | (u8::from(p.is_some()) << i))
}

fn write(out: &mut &mut [u8], frame: &InputFrame) -> std::io::Result<()> {
    let device = &frame.device;
    let flags = (u8::from(frame.jump) * JUMP)
        | (u8::from(frame.dash) * DASH)
        | (u8::from(frame.clicked_button.is_some()) * CLICK)
        | (u8::from(device.pointer.is_some()) * POINTER)
        | (u8::from(device.viewport.is_some()) * VIEWPORT)
        | (u8::from(frame.pad_taps.0 != 0) * PAD_TAPS);
    out.write_all(&[flags])?;
    out.write_all(&frame.move_x.to_le_bytes())?;
    out.write_all(&frame.move_y.to_le_bytes())?;
    out.write_all(&frame.actions.bits().to_le_bytes())?;
    let mut nonzero = 0u64;
    for (i, v) in frame.analog.iter().enumerate() {
        if *v != 0 {
            nonzero |= 1u64 << i;
        }
    }
    out.write_all(&nonzero.to_le_bytes())?;
    for value in frame.analog.iter().filter(|v| **v != 0) {
        out.write_all(&value.to_le_bytes())?;
    }
    if let Some(id) = frame.clicked_button {
        out.write_all(id.as_bytes())?;
    }
    for pair in [device.pointer, device.viewport].into_iter().flatten() {
        for value in pair {
            out.write_all(&value.to_le_bytes())?;
        }
    }
    out.write_all(&[device.mouse_buttons])?;
    for value in device.wheel {
        out.write_all(&value.to_le_bytes())?;
    }
    out.write_all(&[mask(&device.pads)])?;
    for pad in device.pads.iter().flatten() {
        out.write_all(&pad.buttons.to_le_bytes())?;
        for value in pad.axes {
            out.write_all(&value.to_le_bytes())?;
        }
    }
    out.write_all(&[mask(&device.touches)])?;
    for touch in device.touches.iter().flatten() {
        out.write_all(&touch.id.to_le_bytes())?;
        for value in touch.position {
            out.write_all(&value.to_le_bytes())?;
        }
        out.write_all(&[match touch.phase {
            TouchPhase::Start => 0,
            TouchPhase::Move => 1,
            TouchPhase::End => 2,
            TouchPhase::Cancel => 3,
            TouchPhase::Tap => 4,
        }])?;
    }
    if frame.pad_taps.0 != 0 {
        out.write_all(&[frame.pad_taps.0])?;
    }
    out.write_all(device.text().as_bytes())
}

fn read<const N: usize>(data: &mut &[u8]) -> Option<[u8; N]> {
    let mut v = [0; N];
    data.read_exact(&mut v).ok()?;
    Some(v)
}

fn decode(mut data: &[u8]) -> Option<InputFrame> {
    let [flags] = read(&mut data)?;
    if flags & !(JUMP | DASH | CLICK | POINTER | VIEWPORT | PAD_TAPS) != 0 {
        return None;
    }
    let mut frame = InputFrame {
        jump: flags & JUMP != 0,
        dash: flags & DASH != 0,
        move_x: f32::from_le_bytes(read(&mut data)?),
        move_y: f32::from_le_bytes(read(&mut data)?),
        actions: ActionMask::from_bits(u64::from_le_bytes(read(&mut data)?)),
        ..Default::default()
    };
    let mask = u64::from_le_bytes(read(&mut data)?);
    for (i, v) in frame.analog.iter_mut().enumerate() {
        if mask & (1u64 << i) != 0 {
            *v = i16::from_le_bytes(read(&mut data)?);
            if *v == 0 {
                return None;
            }
        }
    }
    if flags & CLICK != 0 {
        frame.clicked_button = Some(uuid::Uuid::from_bytes(read(&mut data)?));
    }
    let d = &mut frame.device;
    for (flag, pair) in [(POINTER, &mut d.pointer), (VIEWPORT, &mut d.viewport)] {
        if flags & flag != 0 {
            *pair = Some([
                u16::from_le_bytes(read(&mut data)?),
                u16::from_le_bytes(read(&mut data)?),
            ]);
        }
    }
    d.mouse_buttons = read::<1>(&mut data)?[0];
    for value in &mut d.wheel {
        *value = i16::from_le_bytes(read(&mut data)?);
    }
    let [pads] = read(&mut data)?;
    if pads >> d.pads.len() != 0 {
        return None;
    }
    for (i, slot) in d.pads.iter_mut().enumerate() {
        if pads & (1 << i) == 0 {
            continue;
        }
        let mut pad = PadSample {
            buttons: u32::from_le_bytes(read(&mut data)?),
            ..Default::default()
        };
        for value in &mut pad.axes {
            *value = i16::from_le_bytes(read(&mut data)?);
        }
        *slot = Some(pad);
    }
    let [touches] = read(&mut data)?;
    for (i, slot) in d.touches.iter_mut().enumerate() {
        if touches & (1 << i) == 0 {
            continue;
        }
        *slot = Some(TouchPoint {
            id: u64::from_le_bytes(read(&mut data)?),
            position: [
                u16::from_le_bytes(read(&mut data)?),
                u16::from_le_bytes(read(&mut data)?),
            ],
            phase: match read::<1>(&mut data)?[0] {
                0 => TouchPhase::Start,
                1 => TouchPhase::Move,
                2 => TouchPhase::End,
                3 => TouchPhase::Cancel,
                4 => TouchPhase::Tap,
                _ => return None,
            },
        });
    }
    if flags & PAD_TAPS != 0 {
        frame.pad_taps = super::PadTaps(read::<1>(&mut data)?[0]);
        if frame.pad_taps.0 == 0 {
            return None;
        }
    }
    if data.len() > TEXT_BYTES {
        return None;
    }
    d.push_text(std::str::from_utf8(data).ok()?);
    frame.validate(super::MAX_CUSTOM_ACTIONS).ok()?;
    Some(frame)
}

pub(crate) fn serialize<S: Serializer>(frame: &InputFrame, s: S) -> Result<S::Ok, S::Error> {
    let mut buf = [0; MAX_BYTES];
    let mut remaining = &mut buf[..];
    write(&mut remaining, frame).map_err(serde::ser::Error::custom)?;
    let n = MAX_BYTES - remaining.len();
    let mut encoded = [0; MAX_BYTES.div_ceil(3) * 4];
    let written = STANDARD
        .encode_slice(&buf[..n], &mut encoded)
        .map_err(serde::ser::Error::custom)?;
    s.serialize_str(std::str::from_utf8(&encoded[..written]).expect("base64 is ASCII"))
}

pub(crate) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<InputFrame, D::Error> {
    #[derive(Deserialize)]
    struct Encoded<'a>(#[serde(borrow)] std::borrow::Cow<'a, str>);
    let Encoded(input) = Encoded::deserialize(d)?;
    let mut buf = [0; MAX_BYTES];
    let n = STANDARD
        .decode_slice(input.as_bytes(), &mut buf)
        .map_err(serde::de::Error::custom)?;
    decode(&buf[..n]).ok_or_else(|| serde::de::Error::custom("Invalid checkpoint frame"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_frame_has_bounded_size_and_truncation_is_rejected() {
        let mut f = InputFrame {
            jump: true,
            dash: true,
            clicked_button: Some(uuid::Uuid::from_u128(99)),
            ..Default::default()
        };
        f.device.set_pointer(1., 0.);
        f.device.set_viewport(960., 540.);
        f.device.add_wheel(-2., 1.);
        f.device.set_mouse_buttons(31);
        f.actions = ActionMask::from_bits(u64::MAX);
        f.analog.fill(-32767);
        f.device.pads.fill(Some(PadSample {
            buttons: 0x1ffff,
            axes: [1, -1, 32767, -12345],
        }));
        for id in 0..8 {
            f.device.touch(id, 0.1, 0.9, TouchPhase::Start);
        }
        let mut buf = [0; MAX_BYTES];
        let mut dest = &mut buf[..];
        write(&mut dest, &f).unwrap();
        let n = MAX_BYTES - dest.len();
        for end in 0..n {
            assert_eq!(decode(&buf[..end]), None, "{end}");
        }
        assert_eq!(decode(&buf[..n]), Some(f));
        f.device.push_text(&"a".repeat(TEXT_BYTES));
        let mut dest = &mut buf[..];
        write(&mut dest, &f).unwrap();
        let n = MAX_BYTES - dest.len();
        assert_eq!(decode(&buf[..n]), Some(f));
        assert_eq!(decode(&buf[..n + 1]), None);
    }
}
