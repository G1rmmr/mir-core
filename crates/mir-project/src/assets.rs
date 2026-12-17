//! Texture files and game packages read from a saved project folder.
use crate::project;
use mir_engine::Project;
use sha2::{Digest, Sha256};
use std::path::Path;
use uuid::Uuid;

pub const MAX_FILE_BYTES: usize = 8 * 1024 * 1024;

pub fn stage_texture(
    session: &project::ProjectSession,
    name: &str,
    bytes: &[u8],
) -> Result<(Uuid, mir_engine::texture::TextureAsset), String> {
    let texture = mir_engine::texture::TextureAsset::from_png(name.to_owned(), bytes)?;
    let (id, texture) = session
        .editor
        .project
        .textures
        .iter()
        .find(|(_, old)| old.sha256 == texture.sha256)
        .map(|(id, old)| (*id, old.clone()))
        .unwrap_or_else(|| {
            let mut digest = Sha256::new();
            digest.update(b"mir:texture:");
            digest.update(texture.sha256.as_bytes());
            let mut id: [u8; 16] = digest.finalize()[..16].try_into().unwrap();
            id[6] = (id[6] & 0x0f) | 0x80;
            id[8] = (id[8] & 0x3f) | 0x80;
            (Uuid::from_bytes(id), texture)
        });
    if session.editor.project.textures.get(&id).is_some_and(|old| old.sha256 != texture.sha256) {
        return Err("PNG identifier collides with an existing texture".into());
    }
    store_texture(session, &texture, bytes)?;
    Ok((id, texture))
}

pub fn store_texture(
    session: &project::ProjectSession,
    texture: &mir_engine::texture::TextureAsset,
    bytes: &[u8],
) -> Result<(), String> {
    let path = project::confined(&session.root, &texture.path(), true)?;
    if path.exists() {
        texture.decode(&project::read_limited(&path, MAX_FILE_BYTES as u64)?)?;
    } else {
        project::atomic_write(&path, bytes)?;
    }
    Ok(())
}

pub fn texture_bytes(
    root: &Path,
    texture: &mir_engine::texture::TextureAsset,
) -> Result<Vec<u8>, String> {
    let bytes = read_texture_png(root, texture)?;
    texture.decode(&bytes)?;
    Ok(bytes)
}

pub fn read_texture_png(
    root: &Path,
    texture: &mir_engine::texture::TextureAsset,
) -> Result<Vec<u8>, String> {
    texture.validate()?;
    project::read_limited(
        &project::confined(root, &texture.path(), false)?,
        mir_engine::texture::MAX_TEXTURE_BYTES as u64,
    )
}

pub fn game_package(
    root: &Path,
    document: &Project,
) -> Result<mir_engine::package::GamePackage, String> {
    crate::compiler::PackagePlan::new(document, crate::compiler::Entry::Export)?
        .build(root)
        .map(|(game, _)| game)
}

#[cfg(any(test, feature = "test-support"))]
pub fn add_png(root: &Path, project: &mut Project, name: &str, rgba: [u8; 4]) -> Uuid {
    use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};
    use mir_engine::texture::TextureAsset;

    let mut bytes = Vec::new();
    PngEncoder::new(&mut bytes)
        .write_image(&rgba, 1, 1, ExtendedColorType::Rgba8)
        .unwrap();
    let image = TextureAsset::from_png(name.into(), &bytes).unwrap();
    let path = root.join(image.path());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
    let id = Uuid::new_v4();
    project.textures.insert(id, image);
    id
}

