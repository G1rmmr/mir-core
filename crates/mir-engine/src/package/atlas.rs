//! Texture atlas pages that a distribution package stores instead of individual PNGs.
//!
//! The project keeps every image as a logical texture with its own id, size, regions and
//! exposure data, so game ids, replays and saves do not depend on packing. The atlas only
//! says where each packed image sits on a page; the renderer and the package checks crop
//! the logical image back out of its page.
use crate::texture::{DecodedTexture, MAX_TEXTURE_SIDE, MAX_TEXTURES, TextureAsset};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use uuid::Uuid;

/// Width and height limit of an atlas page, in pixels.
pub const ATLAS_PAGE_SIDE: u32 = MAX_TEXTURE_SIDE;
/// Pixels repeated from each image's edge around it on its page.
///
/// The sprite shader already clamps samples to an image's edge texel centres; the border
/// keeps linear filtering inside the image even if a sample lands on the clamp boundary.
pub const ATLAS_GUTTER: u32 = 1;

/// Packed images of a distribution package; empty in packages without an atlas.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TextureAtlas {
    /// Pages in the order placements refer to them.
    pub pages: Vec<AtlasPage>,
    /// Where each packed logical texture sits on its page.
    pub placements: BTreeMap<Uuid, AtlasPlacement>,
}

/// One packed RGBA image.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AtlasPage {
    /// Width in pixels, 1 to [`ATLAS_PAGE_SIDE`].
    pub width: u32,
    /// Height in pixels, 1 to [`ATLAS_PAGE_SIDE`].
    pub height: u32,
    /// Lowercase hex SHA-256 of the PNG bytes.
    pub sha256: String,
    /// Base64 encoded PNG.
    pub png: String,
}

/// The page position of a logical texture. Its size is the texture's own size.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AtlasPlacement {
    /// Index into [`TextureAtlas::pages`].
    pub page: u16,
    /// Left edge of the image on the page, in pixels.
    pub x: u32,
    /// Top edge of the image on the page, in pixels.
    pub y: u32,
    /// Lowercase hex SHA-256 of the image's RGBA rows, as [`crate::texture::decode_png`] returns them.
    pub rgba_sha256: String,
}

/// An image to pack: its logical id, the hash of its PNG and its decoded pixels.
pub struct AtlasInput<'a> {
    /// Texture id the sprite or tile refers to.
    pub id: Uuid,
    /// Lowercase hex SHA-256 of the source PNG.
    pub sha256: &'a str,
    /// Decoded RGBA pixels of the source PNG.
    pub image: &'a DecodedTexture,
}

/// A page laid out but not yet encoded.
pub struct PackedPage {
    /// Page pixels with every member image copied in.
    pub image: DecodedTexture,
    /// Ids of the images placed on this page.
    pub members: Vec<Uuid>,
}

impl TextureAtlas {
    /// Whether the package stores no pages.
    pub fn is_empty(&self) -> bool {
        self.pages.is_empty() && self.placements.is_empty()
    }

    /// Lays out `inputs` on as few pages as a shelf packer manages.
    ///
    /// Images with the same PNG hash share one slot. The layout depends only on the
    /// images and their ids, never on input order. Every image must fit a page with its
    /// gutter. Returns the placements and the unencoded pages.
    pub fn layout(
        inputs: &[AtlasInput<'_>],
    ) -> Result<(BTreeMap<Uuid, AtlasPlacement>, Vec<PackedPage>), String> {
        let mut unique = BTreeMap::<&str, (&DecodedTexture, Vec<Uuid>)>::new();
        for input in inputs {
            let side = ATLAS_PAGE_SIDE - 2 * ATLAS_GUTTER;
            if input.image.width > side || input.image.height > side {
                return Err(format!("Texture {} does not fit an atlas page", input.id));
            }
            unique
                .entry(input.sha256)
                .or_insert_with(|| (input.image, Vec::new()))
                .1
                .push(input.id);
        }
        let mut order: Vec<_> = unique.into_iter().collect();
        order.sort_by(|(a_sha, (a, _)), (b_sha, (b, _))| {
            b.height.cmp(&a.height).then(b.width.cmp(&a.width)).then(a_sha.cmp(b_sha))
        });
        // Shelf packing: rows of images in decreasing height, left to right.
        let mut slots = Vec::with_capacity(order.len());
        let (mut page, mut x, mut y, mut shelf) = (0u16, 0u32, 0u32, 0u32);
        let mut extents = vec![[0u32; 2]];
        for (_, (image, _)) in &order {
            let [w, h] = [image.width + 2 * ATLAS_GUTTER, image.height + 2 * ATLAS_GUTTER];
            if x + w > ATLAS_PAGE_SIDE {
                (x, y, shelf) = (0, y + shelf, 0);
            }
            if y + h > ATLAS_PAGE_SIDE {
                page = page.checked_add(1).ok_or("Too many atlas pages")?;
                (x, y, shelf) = (0, 0, 0);
                extents.push([0, 0]);
            }
            slots.push((page, x + ATLAS_GUTTER, y + ATLAS_GUTTER));
            let extent = &mut extents[page as usize];
            *extent = [extent[0].max(x + w), extent[1].max(y + h)];
            x += w;
            shelf = shelf.max(h);
        }
        let mut pages: Vec<_> = extents
            .iter()
            .map(|&[width, height]| PackedPage {
                image: DecodedTexture {
                    width,
                    height,
                    rgba: vec![0; width as usize * height as usize * 4],
                },
                members: Vec::new(),
            })
            .collect();
        let mut placements = BTreeMap::new();
        for ((_, (image, ids)), &(page, x, y)) in order.iter().zip(&slots) {
            let target = &mut pages[page as usize];
            blit_extruded(&mut target.image, image, x, y);
            let rgba_sha256 = hex::encode(Sha256::digest(&image.rgba));
            for &id in ids {
                target.members.push(id);
                placements.insert(
                    id,
                    AtlasPlacement {
                        page,
                        x,
                        y,
                        rgba_sha256: rgba_sha256.clone(),
                    },
                );
            }
        }
        for page in &mut pages {
            page.members.sort_unstable();
        }
        Ok((placements, pages))
    }

    /// Encodes laid out pages into an atlas.
    pub fn from_layout(
        placements: BTreeMap<Uuid, AtlasPlacement>,
        pages: &[PackedPage],
    ) -> Result<Self, String> {
        let pages = pages
            .iter()
            .map(|page| {
                let png = crate::texture::encode_png(&page.image)?;
                if png.len() > crate::texture::MAX_TEXTURE_BYTES {
                    return Err("An atlas page exceeds the 8 MiB PNG budget".into());
                }
                Ok(AtlasPage {
                    width: page.image.width,
                    height: page.image.height,
                    sha256: hex::encode(Sha256::digest(&png)),
                    png: STANDARD.encode(png),
                })
            })
            .collect::<Result<_, String>>()?;
        Ok(Self { pages, placements })
    }

    /// Checks page sizes and references and that every placement lies on its page.
    pub(crate) fn validate(&self, textures: &BTreeMap<Uuid, TextureAsset>) -> Result<(), String> {
        if self.is_empty() {
            return Ok(());
        }
        if self.pages.len() > MAX_TEXTURES || self.placements.is_empty() {
            return Err("Invalid texture atlas page count".into());
        }
        // validate() holds every decoded page at once, and the renderer uploads them all.
        let pixels: u64 = self
            .pages
            .iter()
            .map(|page| u64::from(page.width) * u64::from(page.height))
            .sum();
        if pixels > crate::texture::MAX_TEXTURE_PIXELS {
            return Err("Texture atlas pages exceed the 16 Mi pixel budget".into());
        }
        let mut used = vec![false; self.pages.len()];
        for (id, placement) in &self.placements {
            let texture = textures
                .get(id)
                .ok_or_else(|| format!("Texture atlas places unknown texture {id}"))?;
            let page = self
                .pages
                .get(placement.page as usize)
                .ok_or_else(|| format!("Texture {id} refers to a missing atlas page"))?;
            if u64::from(placement.x) + u64::from(texture.width) > u64::from(page.width)
                || u64::from(placement.y) + u64::from(texture.height) > u64::from(page.height)
            {
                return Err(format!("Texture {id} extends past its atlas page"));
            }
            used[placement.page as usize] = true;
        }
        if used.contains(&false) {
            return Err("Texture atlas contains an unused page".into());
        }
        for page in &self.pages {
            if page.width == 0
                || page.height == 0
                || page.width > ATLAS_PAGE_SIDE
                || page.height > ATLAS_PAGE_SIDE
                || page.sha256.len() != 64
            {
                return Err("Invalid texture atlas page".into());
            }
        }
        Ok(())
    }

    /// Encoded PNG bytes of `page`, after checking them against the page hash.
    pub(crate) fn page_bytes(&self, page: usize) -> Result<Vec<u8>, String> {
        let page = self.pages.get(page).ok_or("Missing texture atlas page")?;
        let bytes = super::GamePackage::decode_texture_bytes(&page.png)?;
        if hex::encode(Sha256::digest(&bytes)) != page.sha256 {
            return Err("Texture atlas page changed or is damaged".into());
        }
        Ok(bytes)
    }

    /// Decodes `page` to RGBA after checking its hash and size.
    pub fn decode_page(&self, page: usize) -> Result<DecodedTexture, String> {
        let bytes = self.page_bytes(page)?;
        let decoded = crate::texture::decode_png(&bytes)?;
        let expected = &self.pages[page];
        if (decoded.width, decoded.height) != (expected.width, expected.height) {
            return Err("Texture atlas page dimensions do not match the package".into());
        }
        Ok(decoded)
    }

    /// Copies texture `id` out of its decoded page and checks its pixels.
    pub fn crop(
        &self,
        id: Uuid,
        texture: &TextureAsset,
        page: &DecodedTexture,
    ) -> Result<DecodedTexture, String> {
        let placement = self.placements.get(&id).ok_or("Texture is not in the atlas")?;
        let (x, y) = (placement.x as usize, placement.y as usize);
        let (width, height) = (texture.width as usize, texture.height as usize);
        let stride = page.width as usize * 4;
        if x + width > page.width as usize || y + height > page.height as usize {
            return Err(format!("Texture {id} extends past its atlas page"));
        }
        let mut rgba = Vec::with_capacity(width * height * 4);
        for row in y..y + height {
            let start = row * stride + x * 4;
            rgba.extend_from_slice(&page.rgba[start..start + width * 4]);
        }
        if hex::encode(Sha256::digest(&rgba)) != placement.rgba_sha256 {
            return Err(format!("Texture data changed or is damaged: {}", texture.name));
        }
        Ok(DecodedTexture {
            width: texture.width,
            height: texture.height,
            rgba,
        })
    }
}

/// Textures a package may pack: drawn by sprites and not needed as standalone images.
///
/// Excluded are textures that only tiles draw (they stream or go to the tile archive),
/// game icons (stored as PNG files), material parameter maps and every texture of an entity
/// that uses one (their bind groups pair two standalone images), and images that do not fit
/// a page with their gutter.
pub fn atlas_candidates(project: &crate::Project) -> std::collections::BTreeSet<Uuid> {
    let (mut sprites, _) = project.render_texture_sets();
    let mut excluded = std::collections::BTreeSet::new();
    excluded.extend(project.settings.game_icons.values().copied());
    let entities = project
        .scenes()
        .flat_map(|scene| &scene.entities)
        .chain(project.prefabs.values().flat_map(|prefab| &prefab.entities));
    for entity in entities {
        let Some(visual) = &entity.visual else { continue };
        let shared = visual
            .material_asset
            .and_then(|id| project.settings.materials.get(&id));
        let surface = visual.material.or(shared.map(|asset| asset.surface));
        if surface.is_some_and(|surface| surface.all_maps().into_iter().any(|map| map.is_some())) {
            crate::texture::collect_entity_textures(std::slice::from_ref(entity), project, &mut excluded);
        }
    }
    for asset in project.settings.materials.values() {
        let maps = asset.surface.all_maps();
        if maps.into_iter().any(|map| map.is_some()) {
            excluded.extend(maps.into_iter().flatten());
            excluded.extend(asset.texture);
        }
    }
    let side = ATLAS_PAGE_SIDE - 2 * ATLAS_GUTTER;
    sprites.retain(|id| {
        !excluded.contains(id)
            && project
                .textures
                .get(id)
                .is_some_and(|texture| texture.width <= side && texture.height <= side)
    });
    sprites
}

impl super::GamePackage {
    /// Moves the inline PNGs of `ids` onto atlas pages and returns how many were packed.
    ///
    /// Pages are laid out only from the images themselves, so the same textures always give
    /// the same bytes. Fewer than two images pack nothing, since a page would save no draw.
    pub fn pack_textures(&mut self, ids: &std::collections::BTreeSet<Uuid>) -> Result<usize, String> {
        if !self.atlas.is_empty() {
            return Err("Game package already has a texture atlas".into());
        }
        let mut decoded = Vec::with_capacity(ids.len());
        for &id in ids {
            let texture = self.project.textures.get(&id).ok_or("Missing texture metadata")?;
            if !self.textures.contains_key(&id) {
                return Err(format!("Texture {id} is not an inline PNG"));
            }
            decoded.push((id, texture.sha256.clone(), texture.decode(&self.texture_bytes(id)?)?));
        }
        if decoded.len() < 2 {
            return Ok(0);
        }
        let inputs: Vec<_> = decoded
            .iter()
            .map(|(id, sha256, image)| AtlasInput { id: *id, sha256, image })
            .collect();
        let (placements, pages) = TextureAtlas::layout(&inputs)?;
        self.atlas = TextureAtlas::from_layout(placements, &pages)?;
        for id in ids {
            self.textures.remove(id);
        }
        Ok(ids.len())
    }
}

/// Copies `image` to `(x, y)` on `page` and repeats its edge pixels into the gutter.
fn blit_extruded(page: &mut DecodedTexture, image: &DecodedTexture, x: u32, y: u32) {
    let stride = page.width as usize * 4;
    let g = ATLAS_GUTTER as i64;
    for row in -g..i64::from(image.height) + g {
        let source_row = row.clamp(0, i64::from(image.height) - 1) as usize;
        let target_row = (i64::from(y) + row) as usize;
        for column in -g..i64::from(image.width) + g {
            let source_column = column.clamp(0, i64::from(image.width) - 1) as usize;
            let target_column = (i64::from(x) + column) as usize;
            let source = (source_row * image.width as usize + source_column) * 4;
            let target = target_row * stride + target_column * 4;
            page.rgba[target..target + 4].copy_from_slice(&image.rgba[source..source + 4]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(width: u32, height: u32, seed: u8) -> DecodedTexture {
        let rgba = (0..width * height * 4)
            .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
            .collect();
        DecodedTexture { width, height, rgba }
    }

    #[test]
    fn layout_is_order_independent_shares_duplicates_and_extrudes_edges() {
        let images = [image(3, 2, 1), image(5, 4, 2), image(3, 2, 1), image(2, 6, 3)];
        let ids: Vec<_> = (1..=4).map(Uuid::from_u128).collect();
        let shas = ["a".repeat(64), "b".repeat(64), "a".repeat(64), "c".repeat(64)];
        let inputs: Vec<_> = (0..4)
            .map(|i| AtlasInput { id: ids[i], sha256: &shas[i], image: &images[i] })
            .collect();
        let (placements, pages) = TextureAtlas::layout(&inputs).unwrap();
        let reversed: Vec<_> = inputs.iter().rev().map(|i| AtlasInput { ..*i }).collect();
        let (again, _) = TextureAtlas::layout(&reversed).unwrap();
        assert_eq!(placements, again);
        assert_eq!(pages.len(), 1);
        assert_eq!(placements[&ids[0]], placements[&ids[2]]);
        // Tallest first: the 2x6 image opens the shelf after its gutter.
        assert_eq!((placements[&ids[3]].x, placements[&ids[3]].y), (1, 1));
        let page = &pages[0].image;
        assert_eq!((page.width, page.height), (4 + 7 + 5, 8));
        let atlas = TextureAtlas::from_layout(placements, &pages).unwrap();
        for (i, id) in ids.iter().enumerate() {
            let texture = TextureAsset {
                name: format!("{i}.png"),
                folder: None,
                sha256: shas[i].clone(),
                width: images[i].width,
                height: images[i].height,
            };
            let decoded = atlas.decode_page(0).unwrap();
            assert_eq!(atlas.crop(*id, &texture, &decoded).unwrap().rgba, images[i].rgba);
        }
        // The gutter repeats the image's corner pixel.
        let p = placements_corner(&atlas, ids[1]);
        let decoded = atlas.decode_page(0).unwrap();
        let at = |x: u32, y: u32| {
            let i = ((y * decoded.width + x) * 4) as usize;
            decoded.rgba[i..i + 4].to_vec()
        };
        assert_eq!(at(p.0 - 1, p.1 - 1), images[1].rgba[..4].to_vec());
    }

    fn placements_corner(atlas: &TextureAtlas, id: Uuid) -> (u32, u32) {
        let p = &atlas.placements[&id];
        (p.x, p.y)
    }

    #[test]
    fn layout_opens_pages_and_rejects_images_without_room_for_a_gutter() {
        let big = image(1500, 1500, 0);
        let shas = ["1".repeat(64), "2".repeat(64)];
        let inputs = [
            AtlasInput { id: Uuid::from_u128(1), sha256: &shas[0], image: &big },
            AtlasInput { id: Uuid::from_u128(2), sha256: &shas[1], image: &big },
        ];
        let (placements, pages) = TextureAtlas::layout(&inputs).unwrap();
        assert_eq!(pages.len(), 2);
        assert_ne!(placements[&inputs[0].id].page, placements[&inputs[1].id].page);
        let full = image(ATLAS_PAGE_SIDE - 1, 1, 0);
        let inputs = [AtlasInput { id: Uuid::from_u128(3), sha256: &shas[0], image: &full }];
        assert!(TextureAtlas::layout(&inputs).is_err());
    }
}
