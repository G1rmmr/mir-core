//! A local, palette-preserving translation between two authored poses.
use crate::{frame_intent::PixelRegion, texture::DecodedTexture};
use std::collections::BTreeSet;

const MAX_CANVAS: u32 = 512;

/// Builds an in-between frame: restores the delegated area from `backing`, then pastes the non-transparent pixels of `patch` from `first` halfway between its position and the top-left corner `end`, rounded up.
///
/// Fails unless both textures share one canvas of at most 512 pixels per side and the delegated area lies within it and covers the patch at its start and end positions.
pub fn translate_patch(
    first: &DecodedTexture,
    backing: &DecodedTexture,
    delegated: PixelRegion,
    patch: PixelRegion,
    end: [u32; 2],
) -> Result<DecodedTexture, String> {
    let canvas = [first.width, first.height];
    let [x, y, w, h] = patch.0;
    if !same_canvas(first, backing)
        || !delegated.within(canvas)
        || !patch.within(canvas)
        || !delegated.covers(patch)
        || !delegated.covers(PixelRegion([end[0], end[1], w, h]))
    {
        return Err(
            "Both hand poses and the backing must fit the delegated area on one canvas".into(),
        );
    }
    let [tx, ty] = [(x + end[0]).div_ceil(2), (y + end[1]).div_ceil(2)];
    let mut rgba = first.rgba.clone();
    let [ax, ay, aw, ah] = delegated.0;
    for row in ay..ay + ah {
        let start = offset(first.width, ax, row);
        let range = start..start + aw as usize * 4;
        rgba[range.clone()].copy_from_slice(&backing.rgba[range]);
    }
    for row in 0..h {
        for column in 0..w {
            let source = offset(first.width, x + column, y + row);
            let target = offset(first.width, tx + column, ty + row);
            if first.rgba[source + 3] != 0 {
                rgba[target..target + 4].copy_from_slice(&first.rgba[source..source + 4]);
            }
        }
    }
    Ok(DecodedTexture {
        width: first.width,
        height: first.height,
        rgba,
    })
}

/// Checks that `candidate` changes only pixels inside `editable` and uses only colors already present in `proposed`.
///
/// Fails when the canvases differ, exceed 512 pixels per side, or the editable area lies outside them.
pub fn check_adjustment(
    proposed: &DecodedTexture,
    candidate: &DecodedTexture,
    editable: PixelRegion,
) -> Result<(), String> {
    let dimensions = [proposed.width, proposed.height];
    if !same_canvas(proposed, candidate) || !editable.within(dimensions) {
        return Err("Adjusted frame must have the proposal's original canvas".into());
    }
    let (original, _) = proposed.rgba.as_chunks::<4>();
    let (adjusted, _) = candidate.rgba.as_chunks::<4>();
    let palette: BTreeSet<_> = original.iter().collect();
    for (index, (before, after)) in original.iter().zip(adjusted).enumerate() {
        if before == after {
            continue;
        }
        let x = index as u32 % proposed.width;
        let y = index as u32 / proposed.width;
        if !editable.covers(PixelRegion([x, y, 1, 1])) {
            return Err(format!(
                "Adjustment changes pixel ({x}, {y}) outside the delegated area"
            ));
        }
        if !palette.contains(after) {
            return Err(format!(
                "Adjustment uses an unapproved RGBA color at ({x}, {y})"
            ));
        }
    }
    Ok(())
}

fn same_canvas(first: &DecodedTexture, second: &DecodedTexture) -> bool {
    first.width <= MAX_CANVAS
        && first.height <= MAX_CANVAS
        && first.width == second.width
        && first.height == second.height
        && first.rgba.len() == first.width as usize * first.height as usize * 4
        && first.rgba.len() == second.rgba.len()
}

fn offset(width: u32, x: u32, y: u32) -> usize {
    ((y * width + x) * 4) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_two_character_patches_and_rejects_a_face_or_palette_change() {
        for (width, protected_face, hand) in [
            (8, [208, 120, 120, 255], [18, 17, 41, 120]),
            (12, [201, 175, 43, 255], [25, 80, 40, 255]),
        ] {
            let mut original = DecodedTexture {
                width,
                height: 4,
                rgba: vec![0; width as usize * 16],
            };
            original.rgba[..4].copy_from_slice(&protected_face);
            let mut backing = DecodedTexture {
                width,
                height: 4,
                rgba: original.rgba.clone(),
            };
            original.rgba[4..8].copy_from_slice(&hand);
            let allowed = PixelRegion([1, 0, width - 1, 3]);
            let middle = translate_patch(
                &original,
                &backing,
                allowed,
                PixelRegion([1, 0, 1, 1]),
                [5, 2],
            )
            .unwrap();
            assert_eq!(&middle.rgba[..4], &protected_face);
            assert_eq!(&middle.rgba[4..8], &[0; 4]);
            let i = offset(width, 3, 1);
            assert_eq!(&middle.rgba[i..i + 4], &hand);
            backing.rgba.copy_from_slice(&middle.rgba);
            backing.rgba[i..i + 4].fill(0);
            check_adjustment(&middle, &backing, allowed).unwrap();
            backing.rgba[0] = 0;
            assert!(
                check_adjustment(&middle, &backing, allowed)
                    .unwrap_err()
                    .contains("(0, 0)")
            );
            backing.rgba[..4].copy_from_slice(&protected_face);
            backing.rgba[i] = 1;
            assert!(
                check_adjustment(&middle, &backing, allowed)
                    .unwrap_err()
                    .contains("RGBA")
            );
        }
    }
}
