//! The game file is the commit point. Its digest selects one immutable
//! directory; incomplete builds never replace the previous game's regions.
use crate::{project, world_index::WorldIndex};
use mir_engine::Project;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};
use uuid::Uuid;

const RELEASE: &str = "release.mirregions";
const MAX_RELEASE: u64 = 1024 * 1024;

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Release {
    version: u32,
    project: Uuid,
    game: String,
    worlds: BTreeMap<Uuid, String>,
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn local(root: &Path, path: &str, create: bool) -> Result<PathBuf, String> {
    let result = project::confined(root, path, create)?;
    if result != root.join(path) {
        return Err("Linked regional deployment paths are not allowed".into());
    }
    Ok(result)
}

pub(crate) struct Deployment {
    cache: PathBuf,
    release: Release,
}

pub(crate) fn prepare(
    project: &Project,
    root: &Path,
    game: &[u8],
) -> Result<Option<Deployment>, String> {
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    let worlds = project::regions::load(&root, project, true)?;
    if worlds.is_empty() {
        return Ok(None);
    }
    let cache = local(&root, ".mir/region-build", false)?;
    let mut release = Release {
        version: 1,
        project: project.id,
        game: digest(game),
        worlds: BTreeMap::new(),
    };
    for (id, mut world) in worlds {
        let scene = std::iter::once(&project.scene)
            .chain(&project.flow.scenes)
            .find(|scene| scene.id == id)
            .ok_or("Missing regional scene")?;
        // Export can be requested from a live draft. Never save that draft
        // over the user's current generation just to produce a package.
        let scratch;
        if world.restore_scene()? != *scene {
            scratch = tempfile::tempdir().map_err(|e| e.to_string())?;
            world = WorldIndex::from_scene(&scratch.path().join("draft"), scene)?;
        }
        let target = local(&root, &format!(".mir/region-build/{id}"), true)?;
        let result = world.build_regions(project, &target)?;
        release.worlds.insert(id, result.manifest_hash);
    }
    Ok(Some(Deployment { cache, release }))
}

impl Deployment {
    fn visit_contents(
        &self,
        mut visit: impl FnMut(&str, &[u8]) -> Result<(), String>,
    ) -> Result<(), String> {
        for (&world, hash) in &self.release.worlds {
            let directory = local(&self.cache, &world.to_string(), false)?;
            WorldIndex::visit_bundle(
                &directory,
                self.release.project,
                world,
                hash,
                |name, bytes| visit(&format!("{world}/{name}"), bytes),
            )?;
        }
        let content = serde_json::to_vec(&self.release).map_err(|e| e.to_string())?;
        let bytes =
            serde_json::to_vec(&(&self.release, digest(&content))).map_err(|e| e.to_string())?;
        if bytes.len() as u64 > MAX_RELEASE {
            return Err("Regional release index is too large".into());
        }
        visit(RELEASE, &bytes)
    }

    pub(crate) fn visit(
        &self,
        mut visit: impl FnMut(&str, &[u8]) -> Result<(), String>,
    ) -> Result<(), String> {
        self.visit_contents(|name, bytes| {
            visit(&format!("regions/{}/{name}", self.release.game), bytes)
        })
    }
}

fn verify(directory: &Path, game: &str) -> Result<Release, String> {
    let bytes = project::read_limited(&local(directory, RELEASE, false)?, MAX_RELEASE)?;
    let (release, checksum): (Release, String) =
        serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if digest(&serde_json::to_vec(&release).map_err(|e| e.to_string())?) != checksum
        || release.version != 1
        || release.game != game
        || release.worlds.is_empty()
    {
        return Err("Invalid region deployment or mismatched game".into());
    }
    for (&world, hash) in &release.worlds {
        let path = local(directory, &world.to_string(), false)?;
        WorldIndex::visit_bundle(&path, release.project, world, hash, |_, _| Ok(()))?;
    }
    Ok(release)
}

/// Verify the companion next to the exact game.json, game.mir or Windows EXE.
/// Pass the containing resources directory and the unmodified deployed bytes.
pub fn verify_regions(resources_dir: &Path, game: &[u8]) -> Result<(), String> {
    let root = resources_dir.canonicalize().map_err(|e| e.to_string())?;
    let hash = digest(game);
    verify(&local(&root, &format!("regions/{hash}"), false)?, &hash)?;
    Ok(())
}

fn parent(output: &Path) -> Result<PathBuf, String> {
    output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()
        .map_err(|e| e.to_string())
}

pub(super) fn publish(
    project: &Project,
    root: &Path,
    game: &[u8],
    output: &Path,
) -> Result<(), String> {
    let Some(deployment) = prepare(project, root, game)? else {
        return Ok(());
    };
    install(&deployment, output)
}

pub(super) fn patch(
    output: &Path,
    candidate: &Path,
    base: &str,
    game: &[u8],
    project: Uuid,
) -> Result<(), String> {
    let source = parent(candidate)?;
    let target = parent(output)?;
    let hash = digest(game);
    let path = source.join(format!("regions/{hash}"));
    if !path.try_exists().map_err(|e| e.to_string())? {
        if target
            .join(format!("regions/{base}"))
            .try_exists()
            .map_err(|e| e.to_string())?
        {
            return Err("Regional patch is missing the target game's companion".into());
        }
        return Ok(());
    }
    let cache = local(&source, &format!("regions/{hash}"), false)?;
    let release = verify(&cache, &hash)?;
    if release.project != project {
        return Err("Regional patch belongs to another project".into());
    }
    install(&Deployment { cache, release }, output)
}

fn install(deployment: &Deployment, output: &Path) -> Result<(), String> {
    let root = parent(output)?;
    let hash = &deployment.release.game;
    let target = local(&root, &format!("regions/{hash}"), true)?;
    if !target.try_exists().map_err(|e| e.to_string())? {
        let stage = tempfile::Builder::new()
            .prefix(".mir-region-")
            .tempdir_in(target.parent().unwrap())
            .map_err(|e| e.to_string())?;
        deployment.visit_contents(|name, bytes| {
            let file = stage.path().join(name);
            fs::create_dir_all(file.parent().unwrap()).map_err(|e| e.to_string())?;
            fs::write(file, bytes).map_err(|e| e.to_string())
        })?;
        if verify(stage.path(), hash)? != deployment.release {
            return Err("Staged region deployment changed".into());
        }
        // A concurrent publisher can finish first. Only reuse its files
        // after comparing the entire release and checking every block.
        match fs::rename(stage.path(), &target) {
            Ok(()) => return Ok(()),
            Err(e) if !target.exists() => return Err(e.to_string()),
            Err(_) => {}
        }
    }
    if verify(&target, hash)? != deployment.release {
        return Err("Conflicting regional release. Choose a new destination.".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{compiler::Cancellation, export, project::ProjectSession};
    use mir_engine::{
        package::GamePackage,
        tilemap::{Layer, Tile},
    };

    fn scene(root: &Path) -> ProjectSession {
        let mut document = Project::new("Shore".into(), "empty").unwrap();
        document.settings.two_dimensional = true;
        for x in [-66, 63, 64] {
            document.scene.tiles.push(Tile {
                cell: [x, 0],
                layer: Layer::Ground,
                texture: None,
                region: None,
            });
        }
        ProjectSession::create(&root.join("source"), document).unwrap()
    }

    #[test]
    fn regional_draft_patch_and_corruption_preserve_the_previous_generation() {
        let tmp = tempfile::tempdir().unwrap();
        let mut session = scene(tmp.path());
        let out = tmp.path().join("game.json");
        let build = |doc: &Project, file: &Path| export::game_json_to(doc, &session.root, file);
        build(&session.editor.project, &out).unwrap();
        assert!(!tmp.path().join("regions").exists());
        session.save_with_regions().unwrap();
        let doc = &session.editor.project;
        let build = |doc: &Project, file: &Path| export::game_json_to(doc, &session.root, file);
        build(doc, &out).unwrap();
        let base = fs::read(&out).unwrap();
        verify_regions(tmp.path(), &base).unwrap();
        let mut draft = doc.clone();
        draft.scene.tiles[1].cell[1] = 3;
        let next = tmp.path().join("candidate/game.json");
        build(&draft, &next).unwrap();
        let target = fs::read(&next).unwrap();
        assert_ne!(target, base);
        let original =
            WorldIndex::open(&session.root.join("worlds").join(doc.scene.id.to_string())).unwrap();
        assert_eq!(original.restore_scene().unwrap(), doc.scene);
        let folder = next
            .parent()
            .unwrap()
            .join("regions")
            .join(digest(&target))
            .join(doc.scene.id.to_string());
        let blocks: Vec<_> = fs::read_dir(&folder)
            .unwrap()
            .map(|f| f.unwrap().path())
            .filter(|f| f.extension().is_some_and(|e| e == "mirblock"))
            .collect();
        assert_eq!(blocks.len(), 3);
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 4);
        let block = &blocks[0];
        let good = fs::read(block).unwrap();
        fs::write(block, b"broken").unwrap();
        let patch = || {
            export::patch_game_json(
                &out,
                &next,
                &digest(&base),
                &digest(&target),
                &Cancellation::default(),
            )
        };
        assert!(patch().is_err());
        assert_eq!(fs::read(&out).unwrap(), base);
        verify_regions(tmp.path(), &base).unwrap();
        fs::write(block, good).unwrap();
        patch().unwrap();
        assert_eq!(fs::read(&out).unwrap(), target);
        verify_regions(tmp.path(), &target).unwrap();
        assert_eq!(
            GamePackage::from_json(&target).unwrap().project.scene.tiles,
            draft.scene.tiles
        );
        let index = tmp
            .path()
            .join("regions")
            .join(digest(&target))
            .join(RELEASE);
        fs::write(index, b"[]").unwrap();
        assert!(verify_regions(tmp.path(), &target).is_err());
        assert!(build(&draft, &out).is_err());
        verify_regions(tmp.path(), &base).unwrap();
    }

    #[test]
    fn web_and_windows_bind_the_bundle_to_the_exact_published_file() {
        let tmp = tempfile::tempdir().unwrap();
        let mut session = scene(tmp.path());
        session.save_with_regions().unwrap();
        let doc = &session.editor.project;
        let runtime = tmp.path();
        fs::write(runtime.join("mir_web_runtime.js"), b"export default 0;").unwrap();
        fs::write(runtime.join("mir_web_runtime_bg.wasm"), b"\0asm\x01\0\0\0").unwrap();
        let site = export::web(doc, &session.root, runtime, &runtime.join("web")).unwrap();
        let json = fs::read(site.join("game.json")).unwrap();
        verify_regions(&site, &json).unwrap();
        let mut template = export::tests::template();
        template.extend_from_slice(mir_engine::package::PLAYER_MAP_FX_CAPABILITY.as_bytes());
        let result =
            export::windows_to(doc, &session.root, Some(&template), Some(runtime)).unwrap();
        let exe = fs::read(result["executable"].as_str().unwrap()).unwrap();
        verify_regions(runtime, &exe).unwrap();
        assert!(verify_regions(runtime, &json).is_err());
        assert!(verify_regions(&site, &exe).is_err());
        assert_eq!(
            mir_engine::package::read_embedded(&mut std::io::Cursor::new(exe))
                .unwrap()
                .unwrap()
                .id,
            doc.id
        );
    }
}
