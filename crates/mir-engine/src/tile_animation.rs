//! Stable tile definitions and independent clips for authored sprite sheets.

use crate::{
    authoring::FrameClip,
    texture::{MAX_TEXTURE_SIDE, MAX_TEXTURES, TextureRegion},
    tilemap::Tile,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Most distinct tile definitions or clips in a regional world.
pub const MAX_TILE_DEFINITIONS: usize = 32_768;
/// Longest frame on the 60 Hz timeline.
pub const MAX_TILE_FRAME_TICKS: u16 = 3_600;

/// A PNG or a selected rectangle on it. Rectangles use top-left pixel coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TileAppearance {
    /// ID of the texture that contains the tile.
    pub texture: Uuid,
    /// Source rectangle in pixels, or the whole texture when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<TextureRegion>,
}

impl TileAppearance {
    /// Returns the texture and rectangle of a painted tile, if it has a texture.
    pub fn of_tile(tile: &Tile) -> Option<Self> {
        tile.texture.map(|texture| Self {
            texture,
            region: tile.region,
        })
    }

    fn validate(self) -> Result<(), String> {
        if self.texture.is_nil() {
            return Err("A tile appearance needs a nonzero texture ID".into());
        }
        if let Some(region) = self.region {
            region.validate(MAX_TEXTURE_SIDE, MAX_TEXTURE_SIDE)?;
        }
        Ok(())
    }
}

/// One definition named by its stable UUID in [TileAnimations::definitions].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TileDefinition {
    /// Static appearance that identifies painted tiles using this definition.
    pub appearance: TileAppearance,
    /// ID in [`TileAnimations::clips`], or `None` for a static tile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clip: Option<Uuid>,
}

/// A frame and its duration on the 60 Hz timeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TileClipFrame {
    /// Texture and optional source rectangle displayed for this frame.
    pub appearance: TileAppearance,
    /// Duration in 60 Hz ticks, from 1 through [`MAX_TILE_FRAME_TICKS`].
    pub ticks: u16,
}

/// Independent clips set their source rectangles per frame. Converted clips
/// use the original FPS and each definition's rectangle on all frames.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum TileClipFrames {
    /// Frames with individually authored durations and source rectangles.
    Timed(Vec<TileClipFrame>),
    /// A texture-keyed clip converted from a legacy scene.
    Legacy {
        /// Original texture key, retained for round trips.
        texture: Uuid,
        /// Texture IDs in playback order, sampled with the base tile's rectangle.
        frames: Vec<Uuid>,
        /// Uniform playback rate in frames per second.
        fps: f32,
    },
}

/// A clip named by its own UUID in [TileAnimations::clips].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TileClip {
    /// Ordered frames and their timing rules.
    pub frames: TileClipFrames,
    /// Repeat after the last frame. When false, hold the last frame.
    pub looping: bool,
}

impl TileClip {
    /// Samples the clip with the same uniform-frame calculation used by legacy scenes.
    pub fn frame(&self, seconds: f32, base: TileAppearance) -> Option<TileAppearance> {
        match &self.frames {
            TileClipFrames::Timed(frames) => {
                let duration: u64 = frames.iter().map(|frame| u64::from(frame.ticks)).sum();
                let last_tick = duration.checked_sub(1)?;
                let tick =
                    (f64::from(seconds) / f64::from(FrameClip::EXPOSURE_TICK_SECONDS)) as u64;
                let mut tick = if self.looping {
                    tick % duration
                } else {
                    tick.min(last_tick)
                };
                for frame in frames {
                    if tick < u64::from(frame.ticks) {
                        return Some(frame.appearance);
                    }
                    tick -= u64::from(frame.ticks);
                }
                None
            }
            TileClipFrames::Legacy { frames, fps, .. } => {
                let frame = (seconds.max(0.) * fps).floor() as usize;
                let last_frame = frames.len().checked_sub(1)?;
                let texture = frames[if self.looping {
                    frame % frames.len()
                } else {
                    frame.min(last_frame)
                }];
                Some(TileAppearance {
                    texture,
                    region: base.region,
                })
            }
        }
    }
}

/// Asset references and stable IDs for a map's tile animations.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TileAnimations {
    /// Tile definitions indexed by their stable IDs.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub definitions: BTreeMap<Uuid, TileDefinition>,
    /// Animation clips indexed by IDs independent of the texture IDs.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub clips: BTreeMap<Uuid, TileClip>,
}

impl TileAnimations {
    /// Returns true when there are neither definitions nor clips to save.
    pub fn is_empty(&self) -> bool {
        self.definitions.is_empty() && self.clips.is_empty()
    }

    /// Validates IDs, duration and references without loading a texture catalog.
    pub fn validate(&self) -> Result<(), String> {
        if self.definitions.len() > MAX_TILE_DEFINITIONS || self.clips.len() > MAX_TILE_DEFINITIONS
        {
            return Err("Tile definitions or clips exceed their limit".into());
        }
        let mut appearances = BTreeSet::new();
        for (id, definition) in &self.definitions {
            definition.appearance.validate()?;
            if id.is_nil() || !appearances.insert(definition.appearance) {
                return Err(
                    "Tile definitions need nonzero IDs and unique source rectangles".into(),
                );
            }
            if let Some(clip) = definition.clip
                && !self.clips.contains_key(&clip)
            {
                return Err(format!(
                    "Tile definition {id} refers to missing clip {clip}"
                ));
            }
        }
        let mut bases = BTreeSet::new();
        for (id, clip) in &self.clips {
            if id.is_nil() {
                return Err("Tile clips need nonzero IDs".into());
            }
            match &clip.frames {
                TileClipFrames::Timed(frames) => {
                    if frames.is_empty() || frames.len() > FrameClip::MAX_FRAMES {
                        return Err("A tile clip needs 1–256 frames".into());
                    }
                    for frame in frames {
                        frame.appearance.validate()?;
                        if !(1..=MAX_TILE_FRAME_TICKS).contains(&frame.ticks) {
                            return Err("A tile frame needs 1–3600 ticks".into());
                        }
                    }
                }
                TileClipFrames::Legacy {
                    texture,
                    frames,
                    fps,
                } => {
                    if !bases.insert(*texture)
                        || texture.is_nil()
                        || frames.is_empty()
                        || frames.len() > FrameClip::MAX_FRAMES
                        || frames.iter().any(Uuid::is_nil)
                        || !(0.25..=120.).contains(fps)
                    {
                        return Err("Invalid legacy tile clip".into());
                    }
                }
            }
        }
        if bases.len() > MAX_TEXTURES {
            return Err("Too many legacy tile clips".into());
        }
        Ok(())
    }

    /// Returns every referenced texture, including frames of currently unused clips.
    pub fn textures(&self) -> impl Iterator<Item = Uuid> + '_ {
        self.definitions
            .values()
            .map(|definition| definition.appearance.texture)
            .chain(self.clips.values().flat_map(|clip| {
                let (base, textures, frames): (_, &[_], &[_]) = match &clip.frames {
                    TileClipFrames::Timed(frames) => (None, &[], frames),
                    TileClipFrames::Legacy {
                        texture, frames, ..
                    } => (Some(*texture), frames, &[]),
                };
                base.into_iter()
                    .chain(textures.iter().copied())
                    .chain(frames.iter().map(|frame| frame.appearance.texture))
            }))
    }

    /// Converts a texture-keyed scene into deterministic definitions and clips.
    /// Unused legacy clips survive the conversion along with the original FPS and flags.
    pub fn from_legacy(
        scene_id: Uuid,
        tiles: impl IntoIterator<Item = TileAppearance>,
        clips: &BTreeMap<Uuid, FrameClip>,
    ) -> Result<Self, String> {
        if clips.len() > MAX_TEXTURES {
            return Err("Too many legacy tile clips".into());
        }
        let mut result = Self::default();
        let mut appearances = BTreeSet::new();
        for appearance in tiles {
            if appearances.insert(appearance) && appearances.len() > MAX_TILE_DEFINITIONS {
                return Err("Too many tile definitions".into());
            }
        }
        let mut clip_ids = BTreeMap::new();
        for (texture, clip) in clips {
            if !clip.exposures_v1.is_empty() {
                return Err("Exposure timing requires a sprite animation state".into());
            }
            let id = stable_id(scene_id, *texture, None, b"legacy-clip");
            let previous = result.clips.insert(
                id,
                TileClip {
                    frames: TileClipFrames::Legacy {
                        texture: *texture,
                        frames: clip.frames.clone(),
                        fps: clip.fps,
                    },
                    looping: clip.looping,
                },
            );
            if previous.is_some() {
                return Err("Duplicate converted tile clip ID".into());
            }
            clip_ids.insert(*texture, id);
        }
        for appearance in appearances {
            let id = stable_id(
                scene_id,
                appearance.texture,
                appearance.region,
                b"definition",
            );
            if result
                .definitions
                .insert(
                    id,
                    TileDefinition {
                        appearance,
                        clip: clip_ids.get(&appearance.texture).copied(),
                    },
                )
                .is_some()
            {
                return Err("Duplicate converted tile definition ID".into());
            }
        }
        result.validate()?;
        Ok(result)
    }

    /// Reconstructs the original texture-keyed clips from a converted scene.
    /// Independently authored timed clips have no texture-keyed representation.
    pub fn legacy_clips(&self) -> BTreeMap<Uuid, FrameClip> {
        self.clips
            .values()
            .filter_map(|clip| {
                let TileClipFrames::Legacy {
                    texture,
                    frames,
                    fps,
                } = &clip.frames
                else {
                    return None;
                };
                Some((
                    *texture,
                    FrameClip {
                        frames: frames.clone(),
                        fps: *fps,
                        looping: clip.looping,
                        exposures_v1: vec![],
                    },
                ))
            })
            .collect()
    }

    pub(crate) fn validate_catalog(&self, project: &crate::Project) -> Result<(), String> {
        self.validate()?;
        let validate = |appearance: TileAppearance| {
            let texture = project
                .textures
                .get(&appearance.texture)
                .ok_or_else(|| format!("Missing tile texture {}", appearance.texture))?;
            if let Some(region) = appearance.region {
                region.validate(texture.width, texture.height)?;
            }
            Ok::<_, String>(())
        };
        for clip in self.clips.values() {
            match &clip.frames {
                TileClipFrames::Timed(frames) => {
                    for frame in frames {
                        validate(frame.appearance)?;
                    }
                }
                TileClipFrames::Legacy {
                    texture, frames, ..
                } => {
                    for texture in std::iter::once(texture).chain(frames) {
                        validate(TileAppearance {
                            texture: *texture,
                            region: None,
                        })?;
                    }
                }
            }
        }
        for definition in self.definitions.values() {
            validate(definition.appearance)?;
            if let Some(id) = definition.clip
                && let TileClipFrames::Legacy { frames, .. } = &self.clips[&id].frames
            {
                for texture in frames {
                    validate(TileAppearance {
                        texture: *texture,
                        ..definition.appearance
                    })?;
                }
            }
        }
        Ok(())
    }

    /// Looks up a definition in authoring code.
    pub fn definition(&self, appearance: TileAppearance) -> Option<(&Uuid, &TileDefinition)> {
        self.definitions
            .iter()
            .find(|(_, definition)| definition.appearance == appearance)
    }

    pub(crate) fn bindings(&self, tiles: &[Tile]) -> Vec<Option<TileDefinition>> {
        if self.definitions.is_empty() {
            return Vec::new();
        }
        let lookup: BTreeMap<_, _> = self
            .definitions
            .values()
            .map(|definition| (definition.appearance, *definition))
            .collect();
        tiles
            .iter()
            .map(|tile| {
                TileAppearance::of_tile(tile)
                    .and_then(|appearance| lookup.get(&appearance).copied())
            })
            .collect()
    }
}

fn stable_id(scene: Uuid, texture: Uuid, region: Option<TextureRegion>, domain: &[u8]) -> Uuid {
    let mut hash = Sha256::new();
    hash.update(b"mir.tile-animation.v1");
    hash.update(domain);
    hash.update(scene.as_bytes());
    hash.update(texture.as_bytes());
    if let Some(region) = region {
        for value in [region.x, region.y, region.width, region.height] {
            hash.update(value.to_be_bytes());
        }
    }
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&hash.finalize()[..16]);
    // RFC 9562 variant and version 8 for an application-defined identifier.
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

#[cfg(test)]
mod tests;
