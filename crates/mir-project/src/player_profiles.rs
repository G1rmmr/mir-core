//! Choose a native player template before opening a publication destination.
use crate::{
    compiler::PackagePlan,
    platform::{self, Platform},
    project,
};
use mir_engine::{
    Project,
    package::{
        PLAYER_TEXTURE_CAPABILITY, PLAYER_WITHOUT_NATIVE_AUDIO, PLAYER_WITHOUT_POST_FILTERS,
        PostFxSource, check_windows_player_template,
    },
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
};

const MAX_PLAYER_BYTES: u64 = 256 * 1024 * 1024;
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
const SDK_VERSION: &str = env!("CARGO_PKG_VERSION");
const MARKER: &str = "MIR_PLAYER_PROFILE_V1(";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    schema: u32,
    target: String,
    sdk_version: String,
    players: Vec<Candidate>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Candidate {
    id: String,
    file: String,
    audio: bool,
    zero_alloc: bool,
    post_fx: bool,
    size: u64,
    sha256: String,
}

/// Reuse the selected bytes for export so the executable cannot change between
/// selection and publication.
pub struct Selection {
    pub bytes: Vec<u8>,
    pub id: String,
    pub path: PathBuf,
    pub post_fx: bool,
    /// Candidates that were rejected before the smallest usable one was found.
    pub rejected: Vec<Rejection>,
    pub post_fx_source: Option<PostFxSource>,
}

pub struct Rejection {
    pub id: String,
    pub reason: String,
}

fn contains(binary: &[u8], marker: &str) -> bool {
    binary
        .windows(marker.len())
        .any(|bytes| bytes == marker.as_bytes())
}

fn marker(platform: Platform, id: &str) -> String {
    format!(
        "{MARKER}{SDK_VERSION},{},audio,zero-alloc,{id})",
        platform.target_id()
    )
}

fn managed_id(platform: Platform, bytes: &[u8]) -> Result<Option<&'static str>, String> {
    if !contains(bytes, MARKER) {
        return Ok(None);
    }
    let post_fx = !contains(bytes, PLAYER_WITHOUT_POST_FILTERS);
    let id = if post_fx { "effects" } else { "base" };
    if contains(bytes, PLAYER_WITHOUT_NATIVE_AUDIO)
        || !contains(bytes, &marker(platform, id))
        || contains(
            bytes,
            &marker(platform, if post_fx { "base" } else { "effects" }),
        )
    {
        return Err(format!(
            "Player profile does not match the {SDK_VERSION} SDK, {} target, audio, zero-alloc and post-fx capabilities",
            platform.target_id()
        ));
    }
    Ok(Some(id))
}

fn read_sdk_file(path: &Path, limit: u64) -> Result<Vec<u8>, String> {
    let metadata = fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !metadata.is_file() {
        return Err(format!("Expected a regular SDK file: {}", path.display()));
    }
    if metadata.len() > limit {
        return Err(format!("SDK file exceeds size limit: {}", path.display()));
    }
    project::read_limited(path, limit)
}

impl Candidate {
    fn read(&self, directory: &Path, platform: Platform) -> Result<(PathBuf, Vec<u8>), String> {
        if !self.audio || !self.zero_alloc || self.post_fx != (self.id == "effects") {
            return Err(
                "The SDK profile must retain audio and zero-alloc and match its post-fx variant"
                    .into(),
            );
        }
        let filename = match self.id.as_str() {
            "base" => format!(
                "mir-player-base-{}{}",
                platform.target_id(),
                if platform == Platform::Windows {
                    ".exe"
                } else {
                    ""
                }
            ),
            "effects" => platform.template_name().to_owned(),
            _ => return Err("Unknown profile ID".into()),
        };
        if self.file != filename {
            return Err(format!("Expected SDK filename {filename}"));
        }
        if self.size == 0 || self.size > MAX_PLAYER_BYTES {
            return Err("Player size exceeds the SDK template budget or is zero".into());
        }
        let path = directory.join(filename);
        let bytes = read_sdk_file(&path, self.size)?;
        if bytes.len() as u64 != self.size || self.sha256 != format!("{:x}", Sha256::digest(&bytes))
        {
            return Err("Player bytes differ from the SDK size or SHA-256".into());
        }
        if managed_id(platform, &bytes)? != Some(self.id.as_str()) {
            return Err("Player is missing its matching SDK profile marker".into());
        }
        Ok((path, bytes))
    }
}

fn check(
    project: &Project,
    root: &Path,
    platform: Platform,
    bytes: &[u8],
    managed: bool,
) -> Result<Option<PostFxSource>, String> {
    if platform == Platform::Windows {
        check_windows_player_template(bytes, managed)?;
    } else {
        platform::verify(platform, bytes)?;
    }
    // Build the same export entry and discover compiled guest imports. The normal
    // build cache also serves the following publication.
    let (mut game, report) = PackagePlan::for_native(project, bytes)?.build(root)?;
    crate::export::prepare_native(&mut game, &report, bytes)?;
    if platform == Platform::Windows
        && (!game.textures.is_empty() || !game.atlas.is_empty())
        && !contains(bytes, PLAYER_TEXTURE_CAPABILITY)
    {
        return Err(
            "Player template does not support PNG assets. Rebuild the player template.".into(),
        );
    }
    Ok(PostFxSource::first(&game.project))
}

/// With an SDK directory, choose by real file size, then fixed profile ID.
/// A manually supplied player may be a legacy template. Managed player markers
/// must match the running SDK and target even when supplied directly.
pub fn select(
    project: &Project,
    root: &Path,
    platform: Platform,
    source: &Path,
) -> Result<Selection, String> {
    if !source.is_dir() {
        let bytes = project::read_limited(source, MAX_PLAYER_BYTES)?;
        return select_single(project, root, platform, source.to_owned(), bytes);
    }
    let catalog = source.join(platform.profile_manifest_name());
    let mut manifest: Manifest =
        serde_json::from_slice(&read_sdk_file(&catalog, MAX_MANIFEST_BYTES)?)
            .map_err(|error| format!("{}: {error}", catalog.display()))?;
    if manifest.schema != 1
        || manifest.target != platform.target_id()
        || manifest.sdk_version != SDK_VERSION
    {
        return Err(format!(
            "{} must match schema 1, SDK {SDK_VERSION} and target {}",
            catalog.display(),
            platform.target_id()
        ));
    }
    let mut ids = std::collections::BTreeSet::new();
    if manifest
        .players
        .iter()
        .any(|candidate| !ids.insert(&candidate.id))
    {
        return Err(format!("{} has duplicate profile IDs", catalog.display()));
    }
    manifest
        .players
        .sort_by(|a, b| a.size.cmp(&b.size).then(a.id.cmp(&b.id)));
    let mut rejected = Vec::new();
    for candidate in manifest.players {
        match candidate.read(source, platform).and_then(|(path, bytes)| {
            let post_fx_source = check(project, root, platform, &bytes, true)?;
            Ok((path, bytes, post_fx_source))
        }) {
            Ok((path, bytes, post_fx_source)) => {
                return Ok(Selection {
                    bytes,
                    id: candidate.id,
                    path,
                    post_fx: candidate.post_fx,
                    rejected,
                    post_fx_source,
                });
            }
            Err(reason) => rejected.push(Rejection {
                id: candidate.id,
                reason,
            }),
        }
    }
    if rejected.is_empty() {
        return Err(format!(
            "{} contains no player candidates",
            catalog.display()
        ));
    }
    let reasons = rejected
        .iter()
        .map(|rejection| format!("{}: {}", rejection.id, rejection.reason))
        .collect::<Vec<_>>()
        .join("\n");
    Err(format!(
        "No compatible {platform} player in {}\n{reasons}",
        catalog.display()
    ))
}

/// Check a Windows template bundled into the editor with the same rules as a
/// manually selected file.
pub fn select_embedded(project: &Project, root: &Path, bytes: &[u8]) -> Result<Selection, String> {
    if bytes.len() as u64 > MAX_PLAYER_BYTES {
        return Err("Embedded player exceeds the SDK template budget".into());
    }
    select_single(
        project,
        root,
        Platform::Windows,
        "mir-player.exe".into(),
        bytes.to_owned(),
    )
}

fn select_single(
    project: &Project,
    root: &Path,
    platform: Platform,
    path: PathBuf,
    bytes: Vec<u8>,
) -> Result<Selection, String> {
    let managed = managed_id(platform, &bytes)?;
    let post_fx_source = check(project, root, platform, &bytes, managed.is_some())?;
    Ok(Selection {
        id: managed.unwrap_or("manual").into(),
        post_fx: !contains(&bytes, PLAYER_WITHOUT_POST_FILTERS),
        bytes,
        path,
        rejected: Vec::new(),
        post_fx_source,
    })
}
