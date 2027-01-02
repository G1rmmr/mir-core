//! Rectangles use the same top-left, half-open pixel coordinates as exposure
//! geometry. Resolve a sheet selection at edit time. Frame construction needs
//! neither a string lookup nor a copy of the asset catalog.
use super::TextureAsset;
use crate::{Project, Shape, frame_intent::PixelRegion, tilemap::Tile};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

/// A nonempty rectangle of texels, measured from the top-left edge of the PNG.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TextureRegion {
    /// First column, zero-based.
    pub x: u32,
    /// First row, zero-based.
    pub y: u32,
    /// Number of columns to sample.
    pub width: u32,
    /// Number of rows to sample.
    pub height: u32,
}

impl TextureRegion {
    fn pixels(self) -> PixelRegion {
        PixelRegion([self.x, self.y, self.width, self.height])
    }

    /// Rejects empty, overflowing or out-of-bounds source rectangles.
    pub fn validate(self, width: u32, height: u32) -> Result<(), String> {
        if self.pixels().within([width, height]) {
            Ok(())
        } else {
            Err(format!(
                "Texture region {self:?} is outside the {width} × {height} PNG or empty"
            ))
        }
    }

    /// Returns the texel edges as normalized [left, top, right, bottom] UVs.
    /// Rejects the same invalid rectangles as [Self::validate].
    pub fn uv(self, width: u32, height: u32) -> Result<[f32; 4], String> {
        self.validate(width, height)?;
        Ok(self.pixels().uv([width, height]))
    }
}

/// Reusable sprite or tile selections for one PNG. A selection is copied
/// into the scene so renaming a region never silently retargets other art.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SpriteSheet {
    /// An evenly spaced grid, with no gutters or partial cells.
    Grid {
        /// Number of cells across the PNG.
        columns: u32,
        /// Number of cells down the PNG.
        rows: u32,
    },
    /// Arbitrarily placed rectangles in a single image.
    Named {
        /// Nonblank, distinct names mapped to source rectangles.
        regions: BTreeMap<String, TextureRegion>,
    },
}

impl SpriteSheet {
    /// Checks a sheet against its texture. Grid cells must have integral
    /// pixel sizes and every named region must fit the image.
    pub fn validate(&self, texture: &TextureAsset) -> Result<(), String> {
        match self {
            Self::Grid { columns, rows } => {
                if *columns == 0
                    || *rows == 0
                    || *columns > texture.width
                    || *rows > texture.height
                    || !texture.width.is_multiple_of(*columns)
                    || !texture.height.is_multiple_of(*rows)
                {
                    return Err(format!(
                        "Grid {columns} × {rows} does not divide the {} × {} PNG into whole cells",
                        texture.width, texture.height
                    ));
                }
            }
            Self::Named { regions } => {
                if regions.is_empty() {
                    return Err("A named sheet needs at least one region".into());
                }
                for (name, rect) in regions {
                    if name.is_empty()
                        || name.trim() != name
                        || name.len() > 128
                        || name.chars().any(char::is_control)
                    {
                        return Err("Region names must be 1–128 bytes without surrounding whitespace or control characters".into());
                    }
                    rect.validate(texture.width, texture.height)
                        .map_err(|e| format!("{name}: {e}"))?;
                }
            }
        }
        Ok(())
    }

    /// Selects the zero-based column and row of a valid grid.
    /// Returns an error for a named sheet or a cell outside the grid.
    pub fn cell(
        &self,
        texture: &TextureAsset,
        column: u32,
        row: u32,
    ) -> Result<TextureRegion, String> {
        let Self::Grid { columns, rows } = *self else {
            return Err("This sprite sheet has named regions".into());
        };
        self.validate(texture)?;
        if column >= columns || row >= rows {
            return Err(format!(
                "Cell ({column}, {row}) is outside the {columns} × {rows} grid"
            ));
        }
        let width = texture.width / columns;
        let height = texture.height / rows;
        Ok(TextureRegion {
            x: column * width,
            y: row * height,
            width,
            height,
        })
    }

    /// Selects a named rectangle. Returns an error on a grid or unknown name.
    pub fn named(&self, name: &str) -> Result<TextureRegion, String> {
        let Self::Named { regions } = self else {
            return Err("This sprite sheet is a grid".into());
        };
        regions
            .get(name)
            .copied()
            .ok_or_else(|| format!("Unknown sprite region {name}"))
    }
}

impl Project {
    pub(crate) fn validate_sprite_sheets(&self) -> Result<(), String> {
        for (id, sheet) in &self.sprite_sheets {
            let texture = self
                .textures
                .get(id)
                .ok_or_else(|| format!("Sprite sheet refers to missing texture {id}"))?;
            sheet
                .validate(texture)
                .map_err(|err| format!("{}: {err}", texture.name))?;
        }
        Ok(())
    }

    fn validate_region(&self, region: TextureRegion, id: Uuid) -> Result<(), String> {
        let png = self
            .textures
            .get(&id)
            .ok_or_else(|| format!("Missing region texture {id}"))?;
        region
            .validate(png.width, png.height)
            .map_err(|e| format!("{}: {e}", png.name))
    }

    /// Checks a tile's texture and source rectangle against every frame of
    /// its tile animation in the current scene. An untextured tile has no region.
    pub fn validate_tile_texture(&self, tile: &Tile) -> Result<(), String> {
        let Some(id) = tile.texture else {
            return if tile.region.is_none() {
                Ok(())
            } else {
                Err("A tile region needs a texture".into())
            };
        };
        if let Some(region) = tile.region {
            self.validate_region(region, id)?;
            let appearance = crate::tile_animation::TileAppearance {
                texture: id,
                region: Some(region),
            };
            if let Some(clip) = self.scene.tile_clips.get(&id)
                && self.scene.tile_animations.definition(appearance).is_none()
            {
                for frame in clip.textures() {
                    self.validate_region(region, frame)?;
                }
            }
        } else if !self.textures.contains_key(&id) {
            return Err(format!("Missing tile texture {id}"));
        }
        Ok(())
    }

    pub(crate) fn validate_texture_regions(&self, catalog: &Project) -> Result<(), String> {
        for tile in self.scene.tiles.iter().filter(|tile| tile.region.is_some()) {
            self.validate_tile_texture(tile)
                .map_err(|e| format!("{} / tile {:?}: {e}", self.scene.name, tile.cell))?;
        }
        for entity in &self.scene.entities {
            let Some(visual) = &entity.visual else {
                continue;
            };
            let Some(region) = visual.region else {
                continue;
            };
            if visual.shape != Shape::Sprite
                || entity.ui.is_some()
                || entity.light.is_some()
                || entity.water.is_some()
            {
                return Err(format!(
                    "{}: a texture region requires a world sprite",
                    entity.name
                ));
            }
            let texture = visual
                .base_texture(catalog)
                .ok_or_else(|| format!("{}: a sprite region needs a texture", entity.name))?;
            let check = |id| {
                catalog
                    .validate_region(region, id)
                    .map_err(|e| format!("{} / {}: {e}", self.scene.name, entity.name))
            };
            check(texture)?;
            if let Some(clip) = &visual.animation {
                for id in clip.textures() {
                    check(id)?;
                }
            }
            if let Some(clips) = entity.motion_clips() {
                for &id in clips.textures() {
                    check(id)?;
                }
            }
            if let Some(set) = entity.animation(catalog) {
                for state in &set.states {
                    // A rig's start PNG is only sampled by empty states.
                    if state.clip.is_empty()
                        && let Some(id) = set.start_png
                    {
                        check(id)?;
                    }
                    for id in state.clip.textures() {
                        check(id)?;
                    }
                    for key in &state.clip.exposures_v1 {
                        // Pivots, trims and protected-pixel digests stay in PNG
                        // coordinates. A selection may not hide a protected area.
                        let protected = key.intent.as_ref().and_then(|i| i.protected.as_ref());
                        if key
                            .geometry
                            .trim
                            .is_some_and(|rect| !region.pixels().covers(PixelRegion(rect)))
                            || protected.is_some_and(|mask| !region.pixels().covers(mask.bounds))
                        {
                            return Err(format!(
                                "{} / {}: exposure trim and protected pixels must fit the sprite region",
                                entity.name, state.name
                            ));
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Entity,
        animation::AnimationSet,
        authoring::{FrameClip, FrameExposure},
        frame_intent::{FrameIntent, ProtectedPixels},
        runtime::{Runtime, checkpoint::game_id},
    };

    fn image(width: u32, height: u32) -> TextureAsset {
        TextureAsset {
            name: "sheet.png".into(),
            folder: None,
            width,
            height,
            sha256: "a".repeat(64),
        }
    }

    #[test]
    fn selections_respect_the_last_texel_and_reject_invalid_or_wrapping_bounds() {
        let png = image(12, 8);
        let grid = SpriteSheet::Grid {
            columns: 3,
            rows: 2,
        };
        let cell = grid.cell(&png, 2, 1).unwrap();
        assert_eq!(
            cell,
            TextureRegion {
                x: 8,
                y: 4,
                width: 4,
                height: 4
            }
        );
        assert_eq!(cell.uv(12, 8).unwrap(), [8. / 12., 0.5, 1., 1.]);
        assert!(grid.cell(&png, 3, 0).is_err());
        assert!(grid.cell(&png, 0, 2).is_err());
        for columns in [0, 5, 13, u32::MAX] {
            assert!(
                SpriteSheet::Grid { columns, rows: 2 }
                    .cell(&png, 0, 0)
                    .is_err()
            );
        }
        let named = |name: &str, rect| SpriteSheet::Named {
            regions: BTreeMap::from([(name.to_owned(), rect)]),
        };
        let sheet = named("걷기.끝", cell);
        sheet.validate(&png).unwrap();
        assert_eq!(sheet.named("걷기.끝").unwrap(), cell);
        assert!(sheet.named("missing").is_err());
        assert!(named(" ", cell).validate(&png).is_err());
        for bad in [
            TextureRegion { width: 0, ..cell },
            TextureRegion { height: 5, ..cell },
            TextureRegion {
                x: u32::MAX,
                ..cell
            },
            TextureRegion {
                height: u32::MAX,
                ..cell
            },
        ] {
            assert!(named("bad", bad).validate(&png).is_err());
            assert!(bad.uv(12, 8).is_err());
        }
    }

    #[test]
    fn whole_image_omits_new_fields_and_an_animated_region_must_fit_every_frame() {
        let mut project = Project::new("Region".into(), "empty").unwrap();
        let a = Uuid::from_u128(1);
        let b = Uuid::from_u128(2);
        project.textures.insert(a, image(16, 8));
        project.textures.insert(b, image(8, 8));
        let mut entity = Entity::sprite("Animated", [0.; 3], [1.; 3], [1.; 4]);
        let v = entity.visual.as_mut().unwrap();
        v.texture = Some(a);
        v.animation = Some(FrameClip {
            frames: vec![a, b],
            ..Default::default()
        });
        project.scene.entities.push(entity);
        project.validate().unwrap();
        let before = game_id(&project).unwrap();
        let legacy = serde_json::to_value(&project).unwrap();
        assert!(legacy.get("sprite_sheets").is_none());
        assert!(
            legacy["scene"]["entities"][0]["visual"]
                .get("region")
                .is_none()
        );
        let mut loaded: Project = serde_json::from_value(legacy).unwrap();
        assert_eq!(game_id(&loaded).unwrap(), before);
        let rect = TextureRegion {
            x: 8,
            y: 0,
            width: 8,
            height: 8,
        };
        loaded.scene.entities[0].visual.as_mut().unwrap().region = Some(rect);
        assert!(loaded.validate().unwrap_err().contains("Animated"));
        loaded.textures.insert(b, image(16, 8));
        loaded.validate().unwrap();
        let entity = &mut loaded.scene.entities[0];
        entity.visual.as_mut().unwrap().animation = None;
        entity.animation_set = Some(AnimationSet::new("Fallback".into(), None, Some(b)));
        loaded.textures.insert(b, image(8, 8));
        assert!(loaded.validate().unwrap_err().contains("Animated"));
        loaded.scene.entities[0].animation_set = None;
        loaded.scene.entities[0].visual.as_mut().unwrap().texture = None;
        assert!(loaded.validate().is_err());
        project.sprite_sheets.insert(
            Uuid::from_u128(3),
            SpriteSheet::Grid {
                columns: 1,
                rows: 1,
            },
        );
        assert!(project.validate().is_err());
    }

    #[test]
    fn exposure_pixels_stay_in_the_original_png_when_the_canvas_is_a_region() {
        let mut project = Project::new("Exposure".into(), "empty").unwrap();
        let id = Uuid::from_u128(1);
        project.textures.insert(id, image(16, 8));
        let mut entity = Entity::sprite("Pose", [0.; 3], [1.; 3], [1.; 4]);
        let v = entity.visual.as_mut().unwrap();
        v.texture = Some(id);
        v.flip_x = true;
        v.region = Some(TextureRegion {
            x: 8,
            y: 2,
            width: 8,
            height: 4,
        });
        let mut key = FrameExposure::new(id, 3, [16, 8]);
        key.pivot = [10., 5.];
        key.geometry.trim = Some([10, 2, 6, 4]);
        key.intent = Some(FrameIntent {
            protected: Some(ProtectedPixels {
                bounds: PixelRegion([12, 3, 2, 2]),
                rgba_sha256: "a".repeat(64),
            }),
            ..Default::default()
        });
        entity.animation_set = Some(AnimationSet::new(
            "Idle".into(),
            Some(FrameClip {
                exposures_v1: vec![key],
                ..Default::default()
            }),
            None,
        ));
        project.scene.entities.push(entity);
        let scene = Runtime::new(&project).unwrap().presentation_snapshot();
        let v = scene.entities[0].visual.as_ref().unwrap();
        assert_eq!(v.render_pivot, Some([0.25, 0.75]));
        assert_eq!(v.render_trim, Some([0.25, 0., 1., 1.]));
        assert_eq!(v.render_protection, Some([0.5, 0.25, 0.75, 0.75]));
        assert!(v.flip_x);
        let entity = &mut project.scene.entities[0];
        entity.animation_set.as_mut().unwrap().states[0]
            .clip
            .exposures_v1[0]
            .geometry
            .trim = None;
        entity.visual.as_mut().unwrap().region.as_mut().unwrap().x = 0;
        assert!(Runtime::new(&project).err().unwrap().contains("protected"));
    }
}
