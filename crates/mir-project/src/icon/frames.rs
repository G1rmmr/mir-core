//! Physical-pixel artwork selected by the artist. Only exporters construct this set.
use image::{ImageEncoder, RgbaImage, imageops::FilterType};
use mir_engine::package::GamePackage;
use std::{borrow::Cow, collections::BTreeMap};

pub struct Frames(BTreeMap<u32, Vec<u8>>);

fn encode(image: &RgbaImage) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    image::codecs::png::PngEncoder::new(&mut bytes)
        .write_image(
            image,
            image.width(),
            image.height(),
            image::ExtendedColorType::Rgba8,
        )
        .map_err(|e| e.to_string())?;
    Ok(bytes)
}

impl Frames {
    pub fn load(game: &GamePackage) -> Result<Option<Self>, String> {
        let mut frames = BTreeMap::new();
        if !game.project.settings.game_icons.is_empty() {
            for (&size, &id) in &game.project.settings.game_icons {
                frames.insert(size, game.texture_bytes(id)?);
            }
        } else if let Some(legacy) = &game.project.settings.icon {
            for frame in legacy.images()? {
                // images() validates the DIB dimensions, storage length and bottom-up 32-bit layout.
                let width = if frame.directory[0] == 0 {
                    256
                } else {
                    u32::from(frame.directory[0])
                };
                let height = if frame.directory[1] == 0 {
                    256
                } else {
                    u32::from(frame.directory[1])
                };
                let pixels = &frame.bytes[40..];
                let rgba = RgbaImage::from_fn(width, height, |x, y| {
                    let i = (4 * ((height - 1 - y) * width + x)) as usize;
                    image::Rgba([pixels[i + 2], pixels[i + 1], pixels[i], pixels[i + 3]])
                });
                // Fit legacy rectangular DIBs into a transparent square without stretching.
                let size = width.max(height);
                let mut square = RgbaImage::new(size, size);
                image::imageops::overlay(
                    &mut square,
                    &rgba,
                    i64::from((size - width) / 2),
                    i64::from((size - height) / 2),
                );
                frames.entry(size).or_insert(encode(&square)?);
            }
        }
        Ok((!frames.is_empty()).then_some(Self(frames)))
    }

    pub fn png(&self, size: u32) -> Result<Cow<'_, [u8]>, String> {
        if let Some(bytes) = self.0.get(&size) {
            return Ok(Cow::Borrowed(bytes));
        }
        let (_, source) = self
            .0
            .range(size..)
            .next()
            .or_else(|| self.0.last_key_value())
            .ok_or("The icon source image is missing.")?;
        let decoded = mir_engine::texture::decode_png(source)?;
        let mut pixels = RgbaImage::from_raw(decoded.width, decoded.height, decoded.rgba)
            .ok_or("The icon resolution is invalid.")?;
        for p in pixels.pixels_mut() {
            let alpha = u16::from(p[3]);
            for c in &mut p.0[..3] {
                *c = ((u16::from(*c) * alpha + 127) / 255) as u8;
            }
        }
        let mut resized = image::imageops::resize(&pixels, size, size, FilterType::Lanczos3);
        for p in resized.pixels_mut() {
            let alpha = u16::from(p[3]);
            for c in &mut p.0[..3] {
                *c = if alpha == 0 {
                    0
                } else {
                    ((u16::from(*c) * 255 + alpha / 2) / alpha).min(255) as u8
                };
            }
        }
        encode(&resized).map(Cow::Owned)
    }

    pub fn icns(&self) -> Result<Vec<u8>, String> {
        // Retina slots use the artwork for their *physical* dimensions.
        let mut bytes = b"icns\0\0\0\0".to_vec();
        let mut record = |kind: &[u8; 4], payload: &[u8]| {
            bytes.extend_from_slice(kind);
            bytes.extend_from_slice(&(8 + payload.len() as u32).to_be_bytes());
            bytes.extend_from_slice(payload);
        };
        for (size, kinds) in [
            (32, &[b"ic11"][..]),
            (64, &[b"ic12"]),
            (128, &[b"ic07"]),
            (256, &[b"ic08", b"ic13"]),
            (512, &[b"ic09", b"ic14"]),
            (1024, &[b"ic10"]),
        ] {
            let png = self.png(size)?;
            for kind in kinds {
                record(kind, &png);
            }
        }
        // IconServices selects these classic records for small non-Retina artwork.
        // Use its uncompressed XRGB form plus a separate 8-bit mask. PNG icp4/icp5
        // records alone can be ignored when macOS chooses a 1x representation.
        for (size, rgb_type, mask_type) in [
            (16, b"is32", b"s8mk"),
            (32, b"il32", b"l8mk"),
            (48, b"ih32", b"h8mk"),
        ] {
            let mut pixels = mir_engine::texture::decode_png(&self.png(size)?)?.rgba;
            let mut mask = Vec::with_capacity((size * size) as usize);
            for pixel in pixels.chunks_exact_mut(4) {
                mask.push(pixel[3]);
                pixel.copy_within(0..3, 1);
                pixel[0] = 0;
            }
            record(rgb_type, &pixels);
            record(mask_type, &mask);
        }
        let length = (bytes.len() as u32).to_be_bytes();
        bytes[4..8].copy_from_slice(&length);
        Ok(bytes)
    }

    pub fn ico(&self) -> Result<Vec<u8>, String> {
        const SIZES: [u32; 7] = [16, 24, 32, 48, 64, 128, 256];
        let mut bytes = vec![0; 6 + 16 * SIZES.len()];
        bytes[2..4].copy_from_slice(&1u16.to_le_bytes());
        bytes[4..6].copy_from_slice(&(SIZES.len() as u16).to_le_bytes());
        for (index, size) in SIZES.into_iter().enumerate() {
            let png = self.png(size)?;
            let offset = bytes.len() as u32;
            let entry = &mut bytes[6 + 16 * index..6 + 16 * (index + 1)];
            entry[0] = size as u8;
            entry[1] = size as u8; // ICO represents 256 as zero.
            entry[4..6].copy_from_slice(&1u16.to_le_bytes());
            entry[6..8].copy_from_slice(&32u16.to_le_bytes());
            entry[8..12].copy_from_slice(&(png.len() as u32).to_le_bytes());
            entry[12..16].copy_from_slice(&offset.to_le_bytes());
            bytes.extend_from_slice(&png);
        }
        Ok(bytes)
    }
}

#[cfg(any(test, feature = "test-support"))]
pub fn test_game(root: &std::path::Path) -> mir_engine::Project {
    let mut project = mir_engine::Project::new("Harbour & Lighthouse".into(), "empty").unwrap();
    for (size, color) in [
        (16, [200, 0, 0, 255]),
        (32, [0, 201, 0, 255]),
        (48, [91, 92, 93, 255]),
        (128, [0, 0, 202, 255]),
        (512, [203, 204, 0, 255]),
    ] {
        let image = RgbaImage::from_pixel(size, size, image::Rgba(color));
        let bytes = encode(&image).unwrap();
        let texture =
            mir_engine::texture::TextureAsset::from_png(format!("Harbour {size}.png"), &bytes)
                .unwrap();
        let path = root.join(texture.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
        let id = uuid::Uuid::new_v4();
        project.textures.insert(id, texture);
        project.settings.game_icons.insert(size, id);
    }
    project
}

#[cfg(any(test, feature = "test-support"))]
pub fn assert_frame(bytes: &[u8], size: u32) {
    let decoded = mir_engine::texture::decode_png(bytes).unwrap();
    assert_eq!((decoded.width, decoded.height), (size, size));
    let expected = match size {
        16 => [200, 0, 0, 255],
        24 | 32 => [0, 201, 0, 255],
        48 => [91, 92, 93, 255],
        64 | 128 => [0, 0, 202, 255],
        256 | 512 | 1024 => [203, 204, 0, 255],
        _ => panic!("unexpected size {size}"),
    };
    assert!(
        decoded.rgba.chunks_exact(4).all(|pixel| pixel == expected),
        "{size}px frame does not match its source"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn windows_ico_keeps_the_artwork_for_each_physical_size() {
        let temp = tempfile::tempdir().unwrap();
        let project = test_game(temp.path());
        let game = crate::assets::game_package(temp.path(), &project).unwrap();
        let ico = Frames::load(&game).unwrap().unwrap().ico().unwrap();
        assert_eq!(&ico[..4], [0, 0, 1, 0]);
        assert_eq!(u16::from_le_bytes(ico[4..6].try_into().unwrap()), 7);
        for dir in ico[6..6 + 7 * 16].chunks_exact(16) {
            let size = if dir[0] == 0 { 256 } else { u32::from(dir[0]) };
            let offset = u32::from_le_bytes(dir[12..16].try_into().unwrap()) as usize;
            let length = u32::from_le_bytes(dir[8..12].try_into().unwrap()) as usize;
            assert_frame(&ico[offset..offset + length], size);
        }
    }
}
