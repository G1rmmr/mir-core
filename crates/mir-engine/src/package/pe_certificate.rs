//! Locate the PE attribute certificate table so a signed game's payload can be read.
//! Windows and release tooling validate the signature itself.
use std::io::{Read, Seek, SeekFrom};

fn read_at<const N: usize>(input: &mut (impl Read + Seek), at: u64) -> Result<[u8; N], String> {
    let mut bytes = [0; N];
    input.seek(SeekFrom::Start(at)).map_err(|e| e.to_string())?;
    input.read_exact(&mut bytes).map_err(|e| e.to_string())?;
    Ok(bytes)
}

pub(super) fn certificate_start(
    input: &mut (impl Read + Seek),
    size: u64,
) -> Result<Option<u64>, String> {
    if size < 64 || &read_at::<2>(input, 0)? != b"MZ" {
        return Ok(None);
    }
    let pe = u64::from(u32::from_le_bytes(read_at(input, 60)?));
    if pe < 64 || pe > size - 24 {
        return Ok(None);
    }
    let header = read_at::<24>(input, pe)?;
    if &header[..4] != b"PE\0\0" {
        return Ok(None);
    }
    let optional = pe + 24;
    let length = u64::from(u16::from_le_bytes(header[20..22].try_into().unwrap()));
    if length < 2 {
        return Ok(None);
    }
    if length > size - optional {
        return Err("Invalid PE optional header length".into());
    }
    let count_at = match u16::from_le_bytes(read_at(input, optional)?) {
        0x10b => 92,
        0x20b => 108,
        _ => return Ok(None),
    };
    let directory = count_at + 4 + 4 * 8;
    if length < directory + 8 || u32::from_le_bytes(read_at(input, optional + count_at)?) <= 4 {
        return Ok(None);
    }
    let entry = read_at::<8>(input, optional + directory)?;
    let start = u64::from(u32::from_le_bytes(entry[..4].try_into().unwrap()));
    let bytes = u64::from(u32::from_le_bytes(entry[4..].try_into().unwrap()));
    if start == 0 && bytes == 0 {
        return Ok(None);
    }
    if start < optional + length
        || start % 8 != 0
        || bytes < 8
        || bytes % 8 != 0
        || start + bytes != size
    {
        return Err("Invalid PE certificate table bounds".into());
    }
    Ok(Some(start))
}
