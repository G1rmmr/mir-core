//! Project font paths and bounds for packaged UI fonts.

use std::collections::BTreeSet;

/// Largest individual OpenType or TrueType file.
pub const MAX_FONT_BYTES: usize = 16 * 1024 * 1024;
/// Combined decoded font bytes accepted in one game package.
pub const MAX_UI_FONT_BYTES: usize = 24 * 1024 * 1024;
/// Maximum number of font files in a project's UI fallback set.
pub const MAX_UI_FONTS: usize = 8;

pub(crate) fn validate_paths(paths: &[String]) -> Result<(), String> {
    let mut unique = BTreeSet::new();
    if paths.len() > MAX_UI_FONTS {
        return Err("At most eight UI fonts can be packaged".into());
    }
    for path in paths {
        if path.len() > 1024
            || !path.starts_with("assets/")
            || !path.ends_with(".ttf") && !path.ends_with(".otf")
            || path.split('/').any(|part| {
                part.is_empty() || part.starts_with('.') || part.bytes().any(|b| matches!(b, b':' | b'\\') || b.is_ascii_control())
            })
            || !unique.insert(path)
        {
            return Err(format!("Invalid or duplicate UI font path: {path}"));
        }
    }
    Ok(())
}

/// Checks that the asset is a bounded single-face SFNT with an in-bounds table directory.
pub fn validate_bytes(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() < 12 || bytes.len() > MAX_FONT_BYTES
        || !matches!(&bytes[..4], b"\0\x01\0\0" | b"OTTO")
    {
        return Err("Invalid or oversized TrueType/OpenType font".into());
    }
    let count = u16::from_be_bytes([bytes[4], bytes[5]]) as usize;
    let end = 12 + 16 * count;
    let Some(directory) = bytes.get(12..end) else {
        return Err("Invalid font table directory".into());
    };
    let mut required = [false; 3];
    for table in directory.as_chunks::<16>().0 {
        let offset = u32::from_be_bytes(table[8..12].try_into().unwrap()) as usize;
        let len = u32::from_be_bytes(table[12..16].try_into().unwrap()) as usize;
        if len != 0 && (offset < end || offset.checked_add(len).is_none_or(|limit| limit > bytes.len())) {
            return Err("A font table lies outside the asset".into());
        }
        for (index, tag) in [b"cmap", b"name", b"head"].into_iter().enumerate() {
            required[index] |= &table[..4] == tag && len != 0;
        }
    }
    if required.contains(&false) {
        return Err("Font is missing required mapping, name or header tables".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assets_are_confined_and_table_offsets_are_checked() {
        assert!(validate_paths(&["assets/fonts/game.ttf".into(), "assets/fonts/cjk.otf".into()]).is_ok());
        assert!(validate_paths(&["assets/../game.ttf".into()]).is_err());
        assert!(validate_paths(&["assets/font.ttf".into(), "assets/font.ttf".into()]).is_err());
        let mut font = vec![0; 63];
        font[..4].copy_from_slice(b"OTTO");
        font[5] = 3;
        for (index, tag) in [b"cmap", b"name", b"head"].into_iter().enumerate() {
            let offset = 12 + index * 16;
            font[offset..offset + 4].copy_from_slice(tag);
            font[offset + 11] = 60 + index as u8;
            font[offset + 15] = 1;
        }
        validate_bytes(&font).unwrap();
        font[59] = 2;
        assert!(validate_bytes(&font).is_err());
    }
}
