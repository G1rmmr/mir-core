//! Artist constraints on a timed frame exposure: locked drawing, hold and pivot, protected
//! and delegated pixel regions, timing markers and the provenance of generated pixels.
use crate::{authoring::FrameExposure, texture::DecodedTexture};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use uuid::Uuid;

/// A rectangle in the original PNG canvas: top-left X and Y, then width and height, in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PixelRegion(pub [u32; 4]);

impl PixelRegion {
    /// Returns whether the region is non-empty and lies entirely inside a canvas of
    /// `[width, height]` pixels.
    pub fn within(self, [width, height]: [u32; 2]) -> bool {
        let [x, y, w, h] = self.0;
        w != 0
            && h != 0
            && x.checked_add(w).is_some_and(|end| end <= width)
            && y.checked_add(h).is_some_and(|end| end <= height)
    }

    /// Returns whether `inner` lies entirely inside this region.
    pub fn covers(self, inner: Self) -> bool {
        let [x, y, w, h] = self.0;
        let [ix, iy, iw, ih] = inner.0;
        ix >= x
            && iy >= y
            && ix.saturating_add(iw) <= x.saturating_add(w)
            && iy.saturating_add(ih) <= y.saturating_add(h)
    }

    /// Returns whether the two regions share at least one pixel.
    pub fn overlaps(self, other: Self) -> bool {
        let [x, y, w, h] = self.0;
        let [ox, oy, ow, oh] = other.0;
        x < ox.saturating_add(ow)
            && ox < x.saturating_add(w)
            && y < oy.saturating_add(oh)
            && oy < y.saturating_add(h)
    }

    pub(crate) fn uv(self, [width, height]: [u32; 2]) -> [f32; 4] {
        let [x, y, w, h] = self.0;
        [
            x as f32 / width as f32,
            y as f32 / height as f32,
            (x + w) as f32 / width as f32,
            (y + h) as f32 / height as f32,
        ]
    }

    /// Hashes the region's RGBA bytes row by row with SHA-256 and returns lowercase hex.
    ///
    /// Fails when the region is empty or extends past the image, or when the RGBA buffer is
    /// shorter than the image size implies.
    pub fn rgba_sha256(self, image: &DecodedTexture) -> Result<String, String> {
        if !self.within([image.width, image.height]) {
            return Err("Protected pixels must be inside the original PNG".into());
        }
        let [x, y, w, h] = self.0.map(|axis| axis as usize);
        let stride = image.width as usize * 4;
        let mut digest = Sha256::new();
        for row in y..y + h {
            let start = row * stride + x * 4;
            digest.update(
                image
                    .rgba
                    .get(start..start + w * 4)
                    .ok_or("Invalid RGBA buffer")?,
            );
        }
        Ok(hex::encode(digest.finalize()))
    }
}

/// A region of the drawing whose pixels must stay unchanged, recorded with their digest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProtectedPixels {
    /// Protected rectangle in the original PNG.
    pub bounds: PixelRegion,
    /// Lowercase hex SHA-256 of the rectangle's RGBA bytes, as [`PixelRegion::rgba_sha256`]
    /// computes it.
    pub rgba_sha256: String,
}

/// A reference pivot that the exposure's pivot must stay near.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PivotLimit {
    /// Reference point in original PNG canvas pixels, inside the canvas.
    pub point: [f32; 2],
    /// Maximum per-axis distance from `point`, from 0 to 8 pixels.
    pub tolerance_px: f32,
}

/// Provenance of model output recorded on a frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenerationSource {
    /// Model name; must be non-blank and at most 128 bytes.
    pub model: String,
    /// Seed the model ran with, if known.
    pub seed: Option<u64>,
    /// Terms of use for the output; must be non-blank and at most 1024 bytes.
    pub use_terms: String,
    /// Area the model worked on; must lie inside the delegated region.
    pub mask: PixelRegion,
}

/// Constraints an artist places on one timed exposure; every field is optional and absent by
/// default.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FrameIntent {
    /// Locked drawing: the exposure must keep showing this texture.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original: Option<Uuid>,
    /// Pixels that must stay unchanged; must lie inside the exposure's trim when it has one and
    /// outside the delegated region.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protected: Option<ProtectedPixels>,
    /// Region where tools such as inbetweening and model generation may change pixels.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delegated: Option<PixelRegion>,
    /// Limit on how far the exposure's pivot may move.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pivot: Option<PivotLimit>,
    /// Locked hold: the exposure must last exactly this many 60 Hz ticks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hold_ticks: Option<u16>,
    /// Named timing markers, at most 32, mapped to tick offsets inside the exposure; names must
    /// be valid identifiers.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub markers: BTreeMap<String, u16>,
    /// Source of approved generated pixels in this drawing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation: Option<GenerationSource>,
    /// Source of a region suggested by a recognition model; a mask record only, with no
    /// effect on pixels or timing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recognition: Option<GenerationSource>,
}

impl FrameIntent {
    /// Checks the exposure `key` against these constraints on a canvas of `[width, height]`
    /// pixels, and checks that the constraints are well formed.
    ///
    /// Errors name the exposure and the failed constraint.
    pub fn validate(&self, key: &FrameExposure, canvas: [u32; 2]) -> Result<(), String> {
        let error = |reason: &str| format!("Exposure {}: {reason}", key.id);
        if self.original.is_some_and(|id| id != key.texture) {
            return Err(error("the original drawing is locked"));
        }
        if let Some(hold) = self.hold_ticks
            && hold != key.ticks
        {
            return Err(error(&format!(
                "hold is locked to {hold} ticks; requested {}",
                key.ticks
            )));
        }
        if let Some(PivotLimit {
            point,
            tolerance_px,
        }) = self.pivot
            && (!(0. ..=8.).contains(&tolerance_px)
                || (0..2).any(|axis| {
                    !(0. ..=canvas[axis] as f32).contains(&point[axis])
                        || (point[axis] - key.pivot[axis]).abs() > tolerance_px
                }))
        {
            return Err(error(&format!(
                "pivot is outside {point:?} ± {tolerance_px} px"
            )));
        }
        if let Some(allowed) = self.delegated
            && !allowed.within(canvas)
        {
            return Err(error("delegated region lies outside the drawing"));
        }
        for (kind, source) in [
            ("generation", &self.generation),
            ("recognition", &self.recognition),
        ] {
            if let Some(source) = source
                && (source.model.trim().is_empty()
                    || source.model.len() > 128
                    || source.use_terms.trim().is_empty()
                    || source.use_terms.len() > 1024
                    || !source.mask.within(canvas)
                    || self
                        .delegated
                        .is_none_or(|allowed| !allowed.covers(source.mask)))
            {
                return Err(error(&format!(
                    "{kind} metadata requires a model, use terms and a mask within the delegated area"
                )));
            }
        }
        if let Some(mask) = &self.protected {
            if !mask.bounds.within(canvas)
                || mask.rgba_sha256.len() != 64
                || !mask
                    .rgba_sha256
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
                || key
                    .geometry
                    .trim
                    .is_some_and(|trim| !PixelRegion(trim).covers(mask.bounds))
                || self
                    .delegated
                    .is_some_and(|allowed| allowed.overlaps(mask.bounds))
            {
                return Err(error(&format!(
                    "protected RGBA region {:?} conflicts with the trim, delegation or digest",
                    mask.bounds.0
                )));
            }
        }
        if self.markers.len() > 32
            || self
                .markers
                .iter()
                .any(|(name, &tick)| crate::validate_identifier(name).is_err() || tick >= key.ticks)
        {
            return Err(error(
                "markers must have identifiers and offsets inside the exposure",
            ));
        }
        Ok(())
    }
}
