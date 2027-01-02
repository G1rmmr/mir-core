//! Texture metadata belongs to the document; PNG bytes live outside Undo snapshots.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, io::Cursor};
use uuid::Uuid;

mod sheet;
pub use sheet::{SpriteSheet, TextureRegion};

/// Largest accepted PNG file, in bytes (8 MiB).
pub const MAX_TEXTURE_BYTES: usize = 8 * 1024 * 1024;
/// Largest accepted texture width or height, in pixels.
pub const MAX_TEXTURE_SIDE: u32 = 2048;
/// Pixel budget for all of a project's textures together, and for textures resident on the GPU.
pub const MAX_TEXTURE_PIXELS: u64 = 16 * 1024 * 1024;
/// Most texture assets a project may hold, and most textures resident on the GPU.
pub const MAX_TEXTURES: usize = 128;

/// Project metadata for an imported PNG texture. The image bytes are stored separately under
/// their content hash.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TextureAsset {
    /// Display name, nonblank and at most 256 bytes.
    pub name: String,
    /// Asset explorer folder as a `/`-separated path; `None` (the default) means `assets`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// Lowercase hex SHA-256 of the PNG file, which also names the stored file.
    pub sha256: String,
    /// Width in pixels, 1 to 2048.
    pub width: u32,
    /// Height in pixels, 1 to 2048.
    pub height: u32,
}

impl crate::Visual {
    /// The authored base image before animation. A sprite's own PNG takes
    /// precedence over the texture inherited from its shared material.
    pub fn base_texture(&self, project: &crate::Project) -> Option<Uuid> {
        self.texture.or_else(|| project.settings.materials.get(&self.material_asset?)?.texture)
    }
}

impl crate::Project {
    /// Textures sampled by authored visuals and animation, across all playable scenes.
    pub fn render_texture_ids(&self) -> BTreeSet<Uuid> {
        let mut used = BTreeSet::new();
        for scene in self.scenes() {
            scene.collect_sprite_textures(self, &mut used);
            scene.collect_tile_textures(&mut used);
        }
        for prefab in self.prefabs.values().filter(|prefab| prefab.spawnable()) {
            collect_entity_textures(&prefab.entities, self, &mut used);
        }
        used
    }

    /// Partition render textures so sprites always keep shared textures resident.
    pub(crate) fn render_texture_sets(&self) -> (BTreeSet<Uuid>, BTreeSet<Uuid>) {
        let mut sprites = BTreeSet::new();
        let mut tiles = BTreeSet::new();
        for scene in self.scenes() {
            scene.collect_sprite_textures(self, &mut sprites);
            scene.collect_tile_textures(&mut tiles);
        }
        for prefab in self.prefabs.values().filter(|prefab| prefab.spawnable()) {
            collect_entity_textures(&prefab.entities, self, &mut sprites);
        }
        tiles.retain(|id| !sprites.contains(id));
        (sprites, tiles)
    }
}

impl crate::Scene {
    /// Includes the fallbacks and all states of each referenced sprite animation.
    pub fn render_texture_ids(&self, project: &crate::Project) -> BTreeSet<Uuid> {
        let mut used = BTreeSet::new();
        self.collect_sprite_textures(project, &mut used);
        self.collect_tile_textures(&mut used);
        used
    }

    fn collect_tile_textures(&self, used: &mut BTreeSet<Uuid>) {
        used.extend(self.tiles.iter().filter_map(|tile| tile.texture));
        used.extend(self.tile_animations.textures());
        for (&base, clip) in &self.tile_clips {
            used.insert(base);
            used.extend(clip.textures());
        }
    }

    fn collect_sprite_textures(&self, project: &crate::Project, used: &mut BTreeSet<Uuid>) {
        collect_entity_textures(&self.entities, project, used);
        self.visit_event_assets(project, |kind, text| {
            if kind == crate::AssetKind::Texture && let Ok(id) = Uuid::parse_str(text) {
                used.insert(id);
            }
        });
    }
}

/// Textures `entities` draw, including animation states and material maps.
pub fn collect_entity_textures(
    entities: &[crate::Entity],
    project: &crate::Project,
    used: &mut BTreeSet<Uuid>,
) {
    {
        for entity in entities {
            if let Some(visual) = &entity.visual {
                used.extend(visual.base_texture(project));
                if let Some(surface) = visual.material.or_else(|| {
                    Some(project.settings.materials.get(&visual.material_asset?)?.surface)
                }) {
                    used.extend(surface.all_maps().into_iter().flatten());
                }
                if let Some(clip) = &visual.animation {
                    used.extend(clip.textures());
                }
            }
            if let Some(set) = entity.animation(project) {
                used.extend(set.textures());
            }
            if let Some(clips) = entity.motion_clips() {
                used.extend(clips.textures().copied());
            }
            crate::component_asset_references(entity, &project.components, &mut |kind, text| {
                if kind == crate::AssetKind::Texture
                    && let Ok(id) = Uuid::parse_str(text)
                {
                    used.insert(id);
                }
            });
        }
    }
}

impl TextureAsset {
    /// Folder shown in the asset explorer, `assets` when none is set.
    pub fn explorer_folder(&self) -> &str {
        self.folder.as_deref().unwrap_or("assets")
    }

    /// Checks that `size` is a supported game icon size and the texture is exactly that square.
    pub fn validate_icon_size(&self, size: u32) -> Result<(), String> {
        if !crate::GAME_ICON_SIZES.contains(&size) {
            return Err(format!("지원하지 않는 게임 아이콘 크기입니다 ({size}px)."));
        }
        if (self.width, self.height) != (size, size) {
            return Err(format!(
                "{} 이미지가 {} × {}px입니다. 이 슬롯에는 {size} × {size}px PNG를 선택하세요.",
                self.name, self.width, self.height
            ));
        }
        Ok(())
    }

    /// Project-relative path of the stored PNG, `assets/.mir-textures/<sha256>.png`.
    pub fn path(&self) -> String {
        format!("assets/.mir-textures/{}.png", self.sha256)
    }

    /// Rejects a blank or overlong name, a folder with empty, hidden or unsafe path parts,
    /// a malformed hash, and dimensions outside 1 to [`MAX_TEXTURE_SIDE`].
    pub fn validate(&self) -> Result<(), String> {
        if self.folder.as_ref().is_some_and(|p| {
            p.len() > 1024
                || (!p.is_empty()
                    && p.split('/').any(|part| {
                        part.is_empty()
                            || part.starts_with('.')
                            || part.contains(['\\', ':'])
                            || part.chars().any(char::is_control)
                    }))
        }) || self.name.trim().is_empty()
            || self.name.len() > 256
            || self.sha256.len() != 64
            || !self
                .sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || self.width == 0
            || self.height == 0
            || self.width > MAX_TEXTURE_SIDE
            || self.height > MAX_TEXTURE_SIDE
        {
            return Err("Invalid PNG texture metadata (maximum 2048 × 2048)".into());
        }
        Ok(())
    }

    /// Creates metadata for PNG `bytes` after decoding them with [`decode_png`]; the asset has
    /// no folder.
    pub fn from_png(name: String, bytes: &[u8]) -> Result<Self, String> {
        let decoded = decode_png(bytes)?;
        let asset = Self {
            folder: None,
            name,
            sha256: hex::encode(Sha256::digest(bytes)),
            width: decoded.width,
            height: decoded.height,
        };
        asset.validate()?;
        Ok(asset)
    }

    pub(crate) fn verify_png_bytes(&self, bytes: &[u8]) -> Result<(), String> {
        self.validate()?;
        if bytes.len() > MAX_TEXTURE_BYTES || hex::encode(Sha256::digest(bytes)) != self.sha256
        {
            return Err(format!("Texture data changed or is damaged: {}", self.name));
        }
        Ok(())
    }

    /// Decodes `bytes` to RGBA after checking they hash to this asset and match its dimensions.
    pub fn decode(&self, bytes: &[u8]) -> Result<DecodedTexture, String> {
        self.verify_png_bytes(bytes)?;
        let decoded = decode_png(bytes)?;
        if (decoded.width, decoded.height) != (self.width, self.height) {
            return Err("Texture dimensions do not match the document".into());
        }
        Ok(decoded)
    }
}

/// Decoded image in 8-bit RGBA.
pub struct DecodedTexture {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Row-major RGBA bytes, four per pixel.
    pub rgba: Vec<u8>,
}

/// Decodes a still PNG of at most [`MAX_TEXTURE_BYTES`] and [`MAX_TEXTURE_SIDE`] pixels per side
/// to 8-bit RGBA. Animated PNGs are rejected.
pub fn decode_png(bytes: &[u8]) -> Result<DecodedTexture, String> {
    if bytes.is_empty() || bytes.len() > MAX_TEXTURE_BYTES {
        return Err("PNG texture must be at most 8 MiB".into());
    }
    let mut decoder = png::Decoder::new_with_limits(
        Cursor::new(bytes),
        png::Limits {
            bytes: 32 * 1024 * 1024,
        },
    );
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("Cannot decode PNG: {e}"))?;
    let info = reader.info();
    if info.width == 0
        || info.height == 0
        || info.width > MAX_TEXTURE_SIDE
        || info.height > MAX_TEXTURE_SIDE
    {
        return Err("PNG dimensions must be between 1 and 2048 pixels".into());
    }
    if info.animation_control.is_some() {
        return Err("Animated PNG is not supported as a Sprite texture".into());
    }
    let size = reader
        .output_buffer_size()
        .ok_or("PNG output is too large")?;
    if size > MAX_TEXTURE_SIDE as usize * MAX_TEXTURE_SIDE as usize * 4 {
        return Err("PNG decoded size exceeds the texture budget".into());
    }
    let mut buffer = vec![0; size];
    let frame = reader
        .next_frame(&mut buffer)
        .map_err(|e| format!("Cannot decode PNG: {e}"))?;
    let source = &buffer[..frame.buffer_size()];
    let mut rgba = Vec::with_capacity(frame.width as usize * frame.height as usize * 4);
    match frame.color_type {
        png::ColorType::Rgba => rgba.extend_from_slice(source),
        png::ColorType::Rgb => {
            for &[r, g, b] in source.as_chunks::<3>().0 {
                rgba.extend_from_slice(&[r, g, b, 255]);
            }
        }
        png::ColorType::Grayscale => {
            for &value in source {
                rgba.extend_from_slice(&[value, value, value, 255]);
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for &[gray, alpha] in source.as_chunks::<2>().0 {
                rgba.extend_from_slice(&[gray, gray, gray, alpha]);
            }
        }
        png::ColorType::Indexed => return Err("PNG palette was not expanded".into()),
    }
    Ok(DecodedTexture {
        width: frame.width,
        height: frame.height,
        rgba,
    })
}

/// Encodes 8-bit RGBA as a PNG with fixed settings, so the same pixels always give the same bytes.
pub fn encode_png(image: &DecodedTexture) -> Result<Vec<u8>, String> {
    if image.rgba.len() != image.width as usize * image.height as usize * 4 {
        return Err("Invalid RGBA buffer".into());
    }
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, image.width, image.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Balanced);
    encoder.set_filter(png::Filter::Adaptive);
    let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
    writer.write_image_data(&image.rgba).map_err(|e| e.to_string())?;
    writer.finish().map_err(|e| e.to_string())?;
    Ok(bytes)
}

#[cfg(test)]
pub(crate) fn test_png() -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut bytes, 2, 1);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer
            .write_image_data(&[255, 0, 0, 255, 0, 255, 0, 0])
            .unwrap();
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preserves_alpha_and_rejects_corruption_or_invalid_metadata() {
        let bytes = test_png();
        let asset = TextureAsset::from_png("sample.png".into(), &bytes).unwrap();
        assert_eq!(
            asset.decode(&bytes).unwrap().rgba,
            [255, 0, 0, 255, 0, 255, 0, 0]
        );
        assert!(asset.decode(b"not a PNG").is_err());
        let mut changed = asset.clone();
        changed.width = 3;
        assert!(changed.decode(&bytes).is_err());
        changed.sha256 = "../outside".into();
        assert!(changed.validate().is_err());
    }
}
