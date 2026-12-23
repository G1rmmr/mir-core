use mir_engine::{Project, package::GamePackage, texture};
use serde::Serialize;

#[derive(Serialize)]
pub(super) struct Budget {
    used: u64,
    limit: u64,
    remaining: u64,
}
impl Budget {
    pub(super) fn new(used: u64, limit: u64) -> Self {
        Self {
            used,
            limit,
            remaining: limit.saturating_sub(used),
        }
    }
}

#[derive(Serialize)]
pub(super) struct BuildBudgets {
    project_document_bytes: Budget,
    authored_texture_pixels: Budget,
    packaged_texture_pixels: Budget,
    authored_texture_count: Budget,
    embedded_png_bytes: Budget,
    largest_scene_entities: Budget,
    engine_entity_ceiling: usize,
    default_entity_capacity: usize,
    largest_wasm_module_bytes: Budget,
}
fn pixels(width: u32, height: u32) -> u64 {
    u64::from(width) * u64::from(height)
}
fn decoded_len(encoded: &str) -> u64 {
    let padding = encoded.bytes().rev().take_while(|&b| b == b'=').count();
    ((encoded.len() / 4) * 3 - padding) as u64
}
impl BuildBudgets {
    pub(super) fn new(document: &Project, game: &GamePackage, project_document_bytes: usize) -> Self {
        let inline_pixels = game
            .textures
            .keys()
            .map(|id| {
                let t = &game.project.textures[id];
                pixels(t.width, t.height)
            })
            .sum::<u64>();
        let page_pixels = game
            .atlas
            .pages
            .iter()
            .map(|p| pixels(p.width, p.height))
            .sum::<u64>();
        let png_bytes = game
            .textures
            .values()
            .map(|s| decoded_len(s))
            .chain(game.atlas.pages.iter().map(|p| decoded_len(&p.png)))
            .sum();
        Self {
            project_document_bytes: Budget::new(
                project_document_bytes as u64,
                mir_engine::package::MAX_PROJECT_BYTES as u64,
            ),
            authored_texture_pixels: Budget::new(
                document
                    .textures
                    .values()
                    .map(|t| pixels(t.width, t.height))
                    .sum(),
                texture::MAX_TEXTURE_PIXELS,
            ),
            packaged_texture_pixels: Budget::new(
                inline_pixels + page_pixels,
                texture::MAX_TEXTURE_PIXELS,
            ),
            authored_texture_count: Budget::new(
                document.textures.len() as u64,
                texture::MAX_TEXTURES as u64,
            ),
            embedded_png_bytes: Budget::new(
                png_bytes,
                mir_engine::package::MAX_PACKAGED_TEXTURE_BYTES as u64,
            ),
            largest_scene_entities: Budget::new(
                document
                    .scenes()
                    .map(|s| s.entities.len() as u64)
                    .max()
                    .unwrap_or(0),
                document.settings.max_entities as u64,
            ),
            engine_entity_ceiling: mir_engine::MAX_ENTITIES,
            default_entity_capacity: mir_engine::ProjectSettings::default().max_entities,
            largest_wasm_module_bytes: Budget::new(
                game.project
                    .rust_modules
                    .values()
                    .map(|s| decoded_len(s))
                    .max()
                    .unwrap_or(0),
                mir_engine::MAX_RUST_MODULE_BYTES as u64,
            ),
        }
    }
}

/// Subtract one source image from the exact embedded PNG budget.
pub(super) fn consume_png(remaining: usize, bytes: usize, path: &str) -> Result<usize, String> {
    remaining
        .checked_sub(bytes)
        .ok_or_else(|| format!("Packaged PNGs exceed 32 MiB while adding {path}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn actual_project_and_package_limits_at_boundary() {
        let mut project = Project::new("Boundary".into(), "empty").unwrap();
        for n in 0..4 {
            project.textures.insert(
                uuid::Uuid::from_u128(n + 1),
                texture::TextureAsset {
                    name: format!("Image {n}"),
                    folder: None,
                    sha256: format!("{n:064x}"),
                    width: 2048,
                    height: 2048,
                },
            );
        }
        project.validate().unwrap();
        project.textures.insert(
            uuid::Uuid::from_u128(5),
            texture::TextureAsset {
                name: "Overflow".into(),
                folder: None,
                sha256: format!("{:064x}", 4),
                width: 1,
                height: 1,
            },
        );
        assert!(
            project
                .validate()
                .unwrap_err()
                .contains("decoded image budget")
        );
        let mut remaining = mir_engine::package::MAX_PACKAGED_TEXTURE_BYTES;
        for _ in 0..4 {
            remaining = consume_png(remaining, texture::MAX_TEXTURE_BYTES, "image.png").unwrap();
        }
        assert_eq!(remaining, 0);
        assert!(
            consume_png(remaining, 1, "overflow.png")
                .unwrap_err()
                .contains("overflow.png")
        );

        let package = GamePackage::new(Project::new("Boundary".into(), "empty").unwrap());
        // Force the package envelope; plain project JSON has a separate 8 MiB cap.
        let mut bytes = serde_json::to_vec(&package).unwrap();
        bytes.resize(mir_engine::package::MAX_PACKAGE_BYTES, b' ');
        assert!(GamePackage::from_json(&bytes).is_ok());
        bytes.push(b' ');
        assert!(
            GamePackage::from_json(&bytes)
                .unwrap_err()
                .contains("64 MiB")
        );
    }

    #[test]
    fn limits_distinguish_pixels_png_and_package() {
        let authored = Budget::new(4 * pixels(2048, 2048), texture::MAX_TEXTURE_PIXELS);
        assert_eq!(authored.remaining, 0);
        let png = Budget::new(
            32 * 1024 * 1024,
            mir_engine::package::MAX_PACKAGED_TEXTURE_BYTES as u64,
        );
        assert_eq!(png.remaining, 0);
        let package = Budget::new(
            64 * 1024 * 1024,
            mir_engine::package::MAX_PACKAGE_BYTES as u64,
        );
        assert_eq!(package.remaining, 0);
        assert_eq!(decoded_len("YQ=="), 1);
        assert_eq!(decoded_len("YWI="), 2);
        assert_eq!(decoded_len("YWJj"), 3);
    }
}
