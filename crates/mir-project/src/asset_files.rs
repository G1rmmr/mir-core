//! Filesystem changes and document references share one editor history entry.
use crate::project::{self, ProjectSession};
use mir_editor_core::Editor;
use mir_engine::Project;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};
use uuid::Uuid;

/// What the asset browser may do with one entry.
#[derive(Clone, Copy, Default)]
pub struct AssetPermissions {
    pub cut: bool,
    pub copy: bool,
    pub rename: bool,
    pub delete: bool,
}

/// The registered animation asset stored at `path`, if any.
pub fn animation_id(path: &str, project: &Project) -> Option<Uuid> {
    let name = path
        .strip_prefix("assets/animations/")?
        .strip_suffix(".miranimset")?;
    let id = Uuid::parse_str(name).ok()?;
    project.animation_assets.contains_key(&id).then_some(id)
}

/// The registered prefab stored at `path`, if any. Its file is bound to the prefab ID, so
/// the asset browser neither renames nor deletes it; `delete_prefab` removes the prefab.
pub fn prefab_id(path: &str, project: &Project) -> Option<Uuid> {
    let name = path.strip_prefix("prefabs/")?.strip_suffix(".mircomposition")?;
    let id = Uuid::parse_str(name).ok()?;
    project.prefabs.contains_key(&id).then_some(id)
}

/// One file operation that also rewrites the document references it moves.
#[derive(Debug, Clone)]
pub enum AssetOperation {
    Rename {
        path: String,
        name: String,
    },
    Delete {
        paths: Vec<String>,
    },
    Paste {
        paths: Vec<String>,
        folder: String,
        cut: bool,
    },
    Import {
        paths: Vec<PathBuf>,
        folder: String,
    },
}

pub fn child(folder: &str, name: &str) -> String {
    if folder.is_empty() {
        name.to_owned()
    } else {
        format!("{folder}/{name}")
    }
}

const MARKER: &str = ".mir/recovery/asset-files.json";
const STASH: &str = ".mir/file-history";
fn fail(e: impl std::fmt::Display) -> String {
    e.to_string()
}
fn inside(path: &str, base: &str) -> bool {
    path == base || path.strip_prefix(base).is_some_and(|s| s.starts_with('/'))
}
fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}
fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(p, _)| p)
}
fn valid_name(name: &str) -> Result<(), String> {
    if name.starts_with('.')
        || name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
        || project::invalid_path_component(name)
    {
        return Err(format!("Invalid asset name: {name}"));
    }
    Ok(())
}
fn valid_child(name: &str) -> Result<(), String> {
    if [".mir", ".git", ".mir-textures"]
        .iter()
        .any(|blocked| name.eq_ignore_ascii_case(blocked))
    {
        return Err(format!("Project-managed directory: {name}"));
    }
    valid_name(name.trim_start_matches('.'))
}
fn public_path(root: &Path, path: &str) -> Result<PathBuf, String> {
    let mut candidate = root.to_path_buf();
    for part in path.split('/') {
        valid_name(part)?;
        candidate.push(part);
        match fs::symlink_metadata(&candidate) {
            Ok(metadata) => {
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    if metadata.file_attributes() & 0x400 != 0 {
                        return Err(format!("Linked asset path: {path}"));
                    }
                }
                if metadata.is_symlink() {
                    return Err(format!("Linked asset path: {path}"));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(fail(e)),
        }
    }
    project::confined(root, path, false)?;
    Ok(candidate)
}
fn directory(root: &Path, folder: &str) -> Result<PathBuf, String> {
    let dir = if folder.is_empty() {
        root.to_owned()
    } else {
        public_path(root, folder)?
    };
    if !dir.is_dir() {
        return Err(format!("Destination folder does not exist: {folder}"));
    }
    Ok(dir)
}
fn reserved_path(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    [
        "mir.project.toml",
        "scenes/main.mirscene",
        "scenes/graph.json",
        "assets/.mir-textures",
    ]
    .into_iter()
    .any(|p| inside(p, &path) || inside(&path, p))
}
fn protected(project: &Project, path: &str) -> bool {
    reserved_path(path)
        || project.animation_assets.keys().any(|id| {
            inside(
                &format!("assets/animations/{id}.miranimset"),
                &path.to_ascii_lowercase(),
            )
        })
        || project.prefabs.keys().any(|id| {
            inside(
                &crate::project::prefab_path(*id),
                &path.to_ascii_lowercase(),
            )
        })
}

pub fn permissions(project: &Project, key: &str) -> AssetPermissions {
    let tex = match texture_id(key) {
        Ok(Some(id)) if project.textures.contains_key(&id) => Some(id),
        Ok(None) if key.split('/').all(|s| valid_name(s).is_ok()) => None,
        _ => return AssetPermissions::default(),
    };
    let anim = animation_id(key, project);
    if tex.is_none() && protected(project, key) && anim.is_none() {
        return AssetPermissions::default();
    }
    // An unplaced prefab is still editable and can be placed after the file operation.
    let mut entities = project
        .scenes()
        .flat_map(|scene| &scene.entities)
        .chain(project.prefabs.values().flat_map(|prefab| &prefab.entities));
    let used = if let Some(anim) = anim {
        entities.any(|e| e.animation_asset == Some(anim))
    } else {
        let referenced_path = project.systems.iter().any(|s| inside(&s.script, key))
            || entities.any(|e| {
                e.script.as_deref().is_some_and(|p| inside(p, key))
                    || e.sound
                        .as_ref()
                        .and_then(|s| s.source.as_deref())
                        .is_some_and(|p| inside(p, key))
                    || {
                        let mut found = false;
                        mir_engine::component_asset_references(
                            e,
                            &project.components,
                            &mut |kind, p| {
                                found |= kind == mir_engine::AssetKind::Sound && inside(p, key);
                            },
                        );
                        found
                    }
            });
        let affects_texture = |id: &Uuid| {
            tex == Some(*id)
                || project
                    .textures
                    .get(id)
                    .is_some_and(|t| inside(t.explorer_folder(), key))
        };
        referenced_path
            || project.textures.keys().any(affects_texture)
                && (project.settings.game_icons.values().any(affects_texture)
                    || project.render_texture_ids().iter().any(affects_texture)
                    || project.prefabs.values().filter(|p| !p.spawnable()).any(|p| {
                        let mut used = BTreeSet::new();
                        mir_engine::collect_entity_textures(&p.entities, project, &mut used);
                        used.iter().any(affects_texture)
                    })
                    || project
                        .animation_assets
                        .values()
                        .flat_map(|a| a.set.textures())
                        .any(|id| affects_texture(&id)))
    };
    AssetPermissions {
        copy: true,
        cut: anim.is_none(),
        rename: true,
        delete: !used,
    }
}

fn entry_type(path: &Path) -> Result<fs::FileType, String> {
    let meta = fs::symlink_metadata(path).map_err(fail)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Err(format!("Linked item: {}", path.display()));
        }
    }
    if !meta.is_file() && !meta.is_dir() {
        return Err(format!("Expected a regular asset: {}", path.display()));
    }
    Ok(meta.file_type())
}
// Hash sorted names, node types, lengths and file contents without loading entire media into RAM.
fn fingerprint(path: &Path) -> Result<[u8; 32], String> {
    fn walk(path: &Path, hash: &mut Sha256) -> Result<(), String> {
        if entry_type(path)?.is_file() {
            let mut file = fs::File::open(path).map_err(fail)?;
            hash.update([0]);
            hash.update(file.metadata().map_err(fail)?.len().to_le_bytes());
            io::copy(&mut file, hash).map_err(fail)?;
        } else {
            hash.update([1]);
            let mut entries = fs::read_dir(path)
                .map_err(fail)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(fail)?;
            entries.sort_by_key(|e| e.file_name());
            for entry in entries {
                let name = entry
                    .file_name()
                    .into_string()
                    .map_err(|_| "Invalid asset filename")?;
                valid_child(&name)?;
                hash.update((name.len() as u64).to_le_bytes());
                hash.update(name.as_bytes());
                walk(&entry.path(), hash)?;
            }
            hash.update([2]);
        }
        Ok(())
    }
    let mut hash = Sha256::new();
    walk(path, &mut hash)?;
    Ok(hash.finalize().into())
}
fn copy_tree(source: &Path, dest: &Path, visible_only: bool) -> Result<(), String> {
    if entry_type(source)?.is_file() {
        fs::copy(source, dest).map_err(fail)?;
    } else {
        fs::create_dir(dest).map_err(fail)?;
        for e in fs::read_dir(source).map_err(fail)? {
            let e = e.map_err(fail)?;
            let name = e
                .file_name()
                .into_string()
                .map_err(|_| "Invalid asset filename")?;
            if visible_only && name.starts_with('.') {
                continue;
            }
            valid_child(&name)?;
            copy_tree(&e.path(), &dest.join(name), visible_only)?;
        }
    }
    Ok(())
}
#[derive(Clone, Serialize, Deserialize)]
struct Movement {
    source: String,
    destination: String,
    digest: [u8; 32],
}
impl Movement {
    fn ends(&self, forward: bool) -> (&str, &str) {
        if forward {
            (&self.source, &self.destination)
        } else {
            (&self.destination, &self.source)
        }
    }
}
pub struct FileBatch {
    moves: Vec<Movement>,
    stash: tempfile::TempDir,
}
#[derive(Serialize, Deserialize)]
pub(crate) struct Marker {
    project: Uuid,
    revision: u64,
    forward: bool,
    moves: Vec<Movement>,
}
fn resolve(root: &Path, path: &str) -> Result<PathBuf, String> {
    if let Some(rest) = path.strip_prefix(".mir/file-history/") {
        let (dir, slot) = rest.split_once('/').ok_or("Invalid asset staging path")?;
        if !dir.starts_with("edit-")
            || dir.len() > 80
            || !dir.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || slot.parse::<usize>().is_err()
        {
            return Err("Invalid asset staging path".into());
        }
        let target = project::confined(root, path, false)?;
        if target != root.join(path) {
            return Err("Linked asset staging path".into());
        }
        Ok(target)
    } else {
        if reserved_path(path) {
            return Err(format!("Project-managed path: {path}"));
        }
        public_path(root, path)
    }
}
// The last existence check alone cannot prevent an external application winning a race.
#[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "android"))]
pub(crate) fn move_exclusive(from: &Path, to: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE).map_err(Into::into)
}
#[cfg(windows)]
pub(crate) fn move_exclusive(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    let wide = |p: &Path| {
        p.as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>()
    };
    let from = wide(from);
    let to = wide(to);
    // Both buffers are NUL-terminated and alive for this call. Zero flags prohibit replacing any destination.
    if unsafe {
        windows_sys::Win32::Storage::FileSystem::MoveFileExW(from.as_ptr(), to.as_ptr(), 0)
    } == 0
    {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
#[cfg(not(any(
    target_vendor = "apple",
    target_os = "linux",
    target_os = "android",
    windows
)))]
pub(crate) fn move_exclusive(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "This platform does not support exclusive asset moves",
    ))
}
fn exists(path: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(fail(e)),
    }
}
// Case-insensitive volumes report both spellings as present during a case-only rename.
fn spelled(path: &Path) -> Result<bool, String> {
    let Some(parent) = path.parent() else {
        return Ok(false);
    };
    let name = path.file_name();
    for entry in fs::read_dir(parent).map_err(fail)? {
        if Some(entry.map_err(fail)?.file_name().as_os_str()) == name {
            return Ok(true);
        }
    }
    Ok(false)
}
fn case_rename(source: &Path, dest: &Path) -> Result<bool, String> {
    if source == dest || source.parent() != dest.parent() {
        return Ok(false);
    }
    let (Some(a), Some(b)) = (
        source.file_name().and_then(|s| s.to_str()),
        dest.file_name().and_then(|s| s.to_str()),
    ) else {
        return Ok(false);
    };
    Ok(a.to_lowercase() == b.to_lowercase() && spelled(source)? && !spelled(dest)?)
}
fn verify_move(root: &Path, m: &Movement, forward: bool) -> Result<(PathBuf, PathBuf), String> {
    let (from, to) = m.ends(forward);
    let source = resolve(root, from)?;
    let dest = resolve(root, to)?;
    if !dest.parent().is_some_and(Path::is_dir) || (exists(&dest)? && !case_rename(&source, &dest)?)
    {
        return Err(format!(
            "Cannot restore or replace existing destination: {to}"
        ));
    }
    if fingerprint(&source)? != m.digest {
        return Err(format!("Asset changed outside the editor: {from}"));
    }
    Ok((source, dest))
}
impl Drop for FileBatch {
    fn drop(&mut self) {
        // If an interrupted transaction still owns this backup, retain it for reopen.
        if let Some(root) = self.stash.path().ancestors().nth(3)
            && root.join(MARKER).exists()
        {
            self.stash.disable_cleanup(true);
        }
    }
}

impl FileBatch {
    fn new(root: &Path) -> Result<Self, String> {
        let dir = project::confined(root, &format!("{STASH}/placeholder"), true)?;
        if dir != root.join(STASH).join("placeholder") {
            return Err("Linked asset history directory".into());
        }
        let stash = tempfile::Builder::new()
            .prefix("edit-")
            .tempdir_in(dir.parent().unwrap())
            .map_err(fail)?;
        fs::write(stash.path().join(".owner"), b"MIR asset history v1").map_err(fail)?;
        Ok(Self {
            moves: Vec::new(),
            stash,
        })
    }
    fn slot(&self, root: &Path) -> String {
        self.stash
            .path()
            .join(self.moves.len().to_string())
            .strip_prefix(root)
            .unwrap()
            .components()
            .map(|p| p.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/")
    }
    fn push(&mut self, root: &Path, source: String, destination: String) -> Result<(), String> {
        let digest = fingerprint(&resolve(root, &source)?)?;
        self.moves.push(Movement {
            source,
            destination,
            digest,
        });
        Ok(())
    }
    fn stage_copy(
        &mut self,
        root: &Path,
        source: &Path,
        destination: String,
    ) -> Result<PathBuf, String> {
        let slot = self.slot(root);
        let staged = resolve(root, &slot)?;
        copy_tree(source, &staged, false)?;
        self.push(root, slot, destination)?;
        Ok(staged)
    }
}
fn remap(path: &str, old: &str, new: &str) -> String {
    format!("{new}{}", &path[old.len()..])
}
fn move_keys<T: Clone>(
    map: &mut BTreeMap<String, T>,
    old: &str,
    new: Option<&str>,
    copy: bool,
) -> Result<(), String> {
    let keys: Vec<_> = map.keys().filter(|k| inside(k, old)).cloned().collect();
    for path in keys {
        let value = if copy {
            map[&path].clone()
        } else {
            map.remove(&path).unwrap()
        };
        if let Some(n) = new {
            let dest = remap(&path, old, n);
            if map.insert(dest.clone(), value).is_some() {
                return Err(format!("Asset already registered: {dest}"));
            }
        }
    }
    Ok(())
}
fn update_references(
    p: &mut Project,
    old: &str,
    new: Option<&str>,
    copy: bool,
) -> Result<(), String> {
    if !copy {
        let change = |path: &mut String| -> Result<(), String> {
            if inside(path, old) {
                *path = remap(
                    path,
                    old,
                    new.ok_or_else(|| format!("Asset is in use: {path}"))?,
                );
            }
            Ok(())
        };
        let scenes = std::iter::once(&mut p.scene).chain(&mut p.flow.scenes);
        let prefabs = p.prefabs.values_mut().flat_map(|prefab| &mut prefab.entities);
        for entity in scenes.flat_map(|scene| &mut scene.entities).chain(prefabs) {
            if let Some(path) = &mut entity.script {
                change(path)?;
            }
            if let Some(path) = entity.sound.as_mut().and_then(|s| s.source.as_mut()) {
                change(path)?;
            }
            mir_engine::edit_component_assets(entity, &p.components, &mut |kind, path| {
                if kind == mir_engine::AssetKind::Sound {
                    change(path)?;
                }
                Ok(())
            })?;
        }
        for system in &mut p.systems {
            change(&mut system.script)?;
        }
    }
    // Scripts copied outside scripts/ become ordinary editable source files.
    if !copy || new.is_some_and(|d| d == "scripts" || d.starts_with("scripts/")) {
        move_keys(&mut p.scripts, old, new, copy)?;
        move_keys(&mut p.rust_modules, old, new, copy)?;
    }
    move_keys(&mut p.sound_clips, old, new, copy)
}
fn texture_id(path: &str) -> Result<Option<Uuid>, String> {
    path.strip_prefix(".mir-texture/")
        .map(|s| Uuid::parse_str(s).map_err(fail))
        .transpose()
}
fn taken(p: &Project, root: &Path, dest: &str, planned: &BTreeSet<String>) -> Result<bool, String> {
    Ok(exists(&public_path(root, dest)?)?
        || planned.contains(&dest.to_lowercase())
        || p.textures
            .values()
            .any(|t| child(t.explorer_folder(), &t.name).eq_ignore_ascii_case(dest)))
}
fn copy_name(
    p: &Project,
    root: &Path,
    folder: &str,
    name: &str,
    is_dir: bool,
    planned: &BTreeSet<String>,
) -> Result<String, String> {
    let (stem, ext) = if is_dir {
        (name, None)
    } else {
        name.rsplit_once('.')
            .map_or((name, None), |(s, e)| (s, Some(e)))
    };
    for n in 1.. {
        let candidate = if n == 1 {
            name.to_owned()
        } else {
            let suffix = if n == 2 {
                " copy".into()
            } else {
                format!(" copy {}", n - 1)
            };
            format!(
                "{stem}{suffix}{}",
                ext.map_or(String::new(), |e| format!(".{e}"))
            )
        };
        let dest = child(folder, &candidate);
        if !taken(p, root, &dest, planned)? {
            return Ok(dest);
        }
    }
    unreachable!()
}
fn folder_textures(project: &Project, folder: &str) -> Vec<(Uuid, String)> {
    project
        .textures
        .iter()
        .filter(|(_, t)| inside(t.explorer_folder(), folder))
        .map(|(id, t)| (*id, child(t.explorer_folder(), &t.name)))
        .collect()
}

fn write_folder_textures(
    project: &Project,
    root: &Path,
    folder: &str,
    staged: &Path,
    textures: &[(Uuid, String)],
) -> Result<(), String> {
    let prefix = format!("{folder}/");
    for (id, logical) in textures {
        let tail = logical
            .strip_prefix(&prefix)
            .ok_or("Invalid logical texture path")?;
        for part in tail.split('/') {
            valid_name(part)?;
        }
        let out = staged.join(tail);
        let blob = project::confined(root, &project.textures[id].path(), false)?;
        if exists(&out)? {
            if fingerprint(&blob)? != fingerprint(&out)? {
                return Err(format!("Conflicting texture name: {logical}"));
            }
        } else {
            fs::create_dir_all(out.parent().unwrap()).map_err(fail)?;
            fs::copy(blob, out).map_err(fail)?;
        }
    }
    Ok(())
}

/// Export a clipboard folder with its visible PNG aliases and regular files.
pub fn materialize_directory(
    project: &Project,
    root: &Path,
    key: &str,
    destination: &Path,
) -> Result<(), String> {
    if key.is_empty() || protected(project, key) {
        return Err(format!("Project-managed path: {key}"));
    }
    let source = directory(root, key)?;
    let parent = destination
        .parent()
        .ok_or("Missing export folder")?
        .canonicalize()
        .map_err(fail)?;
    if !parent.is_dir() || parent.starts_with(&source) || exists(destination)? {
        return Err("Choose a new folder outside the source".into());
    }
    let stage = tempfile::tempdir_in(parent).map_err(fail)?;
    let copy = stage.path().join("folder");
    copy_tree(&source, &copy, true)?;
    write_folder_textures(project, root, key, &copy, &folder_textures(project, key))?;
    move_exclusive(&copy, destination).map_err(fail)
}

struct Plan<'a> {
    root: &'a Path,
    project: Project,
    batch: FileBatch,
    destinations: BTreeSet<String>,
}
impl Plan<'_> {
    fn dest(&mut self, path: &str) -> Result<(), String> {
        if protected(&self.project, path) {
            return Err(format!("Project-managed destination: {path}"));
        }
        if !self.destinations.insert(path.to_lowercase()) {
            return Err(format!("Duplicate destination: {path}"));
        }
        Ok(())
    }
    fn texture(&mut self, id: Uuid, new: Option<&str>, copy: bool) -> Result<(), String> {
        let texture = self
            .project
            .textures
            .get(&id)
            .ok_or("Texture no longer exists")?
            .clone();
        match new {
            None => {
                self.project.textures.remove(&id);
                self.project.sprite_sheets.remove(&id);
            }
            Some(target) if copy => {
                self.batch.stage_copy(
                    self.root,
                    &project::confined(self.root, &texture.path(), false)?,
                    target.into(),
                )?;
            }
            Some(target) => {
                let texture = self.project.textures.get_mut(&id).unwrap();
                texture.name = basename(target).into();
                texture.folder = (parent(target) != "assets").then(|| parent(target).to_owned());
            }
        }
        Ok(())
    }
    fn files(
        &mut self,
        keys: Vec<String>,
        folder: Option<&str>,
        name: Option<&str>,
        copy: bool,
    ) -> Result<(), String> {
        if let Some(folder) = folder {
            directory(self.root, folder)?;
        }
        if let Some(name) = name {
            valid_name(name)?;
        }
        let mut unique = BTreeSet::new();
        for key in keys {
            if let Some(id) = texture_id(&key)? {
                if !self.project.textures.contains_key(&id) {
                    return Err("Texture no longer exists".into());
                }
            } else {
                let source = public_path(self.root, &key)?;
                for path in source.ancestors().take_while(|p| *p != self.root) {
                    if !spelled(path)? {
                        return Err(format!("Asset no longer exists: {key}"));
                    }
                }
            }
            unique.insert(key);
        }
        let original = unique.clone();
        let logical = |key: &str| -> String {
            texture_id(key)
                .ok()
                .flatten()
                .and_then(|id| self.project.textures.get(&id))
                .map_or_else(|| key.into(), |t| child(t.explorer_folder(), &t.name))
        };
        unique.retain(|k| {
            !original
                .iter()
                .any(|other| other != k && inside(parent(&logical(k)), other))
        });
        if unique.is_empty() {
            return Err("Select at least one asset".into());
        }
        for key in unique {
            let tex = texture_id(&key)?;
            let old = tex.map_or_else(
                || key.clone(),
                |id| {
                    let t = &self.project.textures[&id];
                    child(t.explorer_folder(), &t.name)
                },
            );
            let registered_animation = animation_id(&key, &self.project);
            if let Some(id) = registered_animation
                && let Some(name) = name
            {
                self.project.animation_assets.get_mut(&id).unwrap().name = name.to_owned();
                continue;
            }
            if tex.is_none()
                && protected(&self.project, &key)
                && !(registered_animation.is_some() && (folder.is_none() || copy))
            {
                return Err(format!("Project-managed path: {key}"));
            }
            let source = if let Some(id) = tex {
                project::confined(self.root, &self.project.textures[&id].path(), false)?
            } else {
                public_path(self.root, &key)?
            };
            let is_dir = entry_type(&source)?.is_dir();
            let new = if folder.is_some() || name.is_some() {
                let folder = folder.unwrap_or_else(|| parent(&old));
                let base = name.unwrap_or_else(|| basename(&old));
                valid_name(base)?;
                let dest = if copy {
                    copy_name(
                        &self.project,
                        self.root,
                        folder,
                        base,
                        is_dir,
                        &self.destinations,
                    )?
                } else {
                    let dest = child(folder, base);
                    if dest == old {
                        continue;
                    }
                    let same_texture = tex.is_some() && dest.to_lowercase() == old.to_lowercase();
                    if taken(&self.project, self.root, &dest, &self.destinations)?
                        && !same_texture
                        && !case_rename(&source, &self.root.join(&dest))?
                    {
                        return Err(format!("Asset already exists: {dest}"));
                    }
                    dest
                };
                if is_dir && inside(&dest, &old) {
                    return Err(format!("Cannot place a folder inside itself: {old}"));
                }
                self.dest(&dest)?;
                Some(dest)
            } else {
                None
            };
            if let Some(id) = tex {
                self.texture(id, new.as_deref(), copy)?;
                continue;
            }
            if let Some(id) = registered_animation
                && new.is_none()
            {
                self.project.animation_assets.remove(&id);
            }
            update_references(&mut self.project, &old, new.as_deref(), copy)?;
            let nested = folder_textures(&self.project, &old);
            match &new {
                Some(dest) if copy => {
                    let staged = self.batch.stage_copy(self.root, &source, dest.clone())?;
                    if !nested.is_empty() {
                        write_folder_textures(&self.project, self.root, &old, &staged, &nested)?;
                        self.batch.moves.last_mut().unwrap().digest = fingerprint(&staged)?;
                    }
                }
                _ => {
                    let target = new.clone().unwrap_or_else(|| self.batch.slot(self.root));
                    self.batch.push(self.root, key, target)?;
                    for (id, logical) in nested {
                        self.texture(
                            id,
                            new.as_ref().map(|n| remap(&logical, &old, n)).as_deref(),
                            false,
                        )?;
                    }
                }
            }
        }
        Ok(())
    }
    fn import(&mut self, paths: Vec<PathBuf>, folder: &str) -> Result<(), String> {
        if paths.is_empty() {
            return Err("Select at least one file or folder".into());
        }
        let directory = directory(self.root, folder)?;
        let mut unique = BTreeSet::new();
        for path in paths {
            entry_type(&path)?;
            unique.insert(path.canonicalize().map_err(fail)?);
        }
        let roots = unique.clone();
        for source in unique {
            if roots.iter().any(|p| p != &source && source.starts_with(p)) {
                continue;
            }
            if directory.starts_with(&source) || self.batch.stash.path().starts_with(&source) {
                return Err("Cannot copy a folder inside itself".into());
            }
            let name = source
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or("Invalid asset filename")?;
            valid_name(name)?;
            let dest = copy_name(
                &self.project,
                self.root,
                folder,
                name,
                source.is_dir(),
                &self.destinations,
            )?;
            self.dest(&dest)?;
            self.batch.stage_copy(self.root, &source, dest)?;
        }
        Ok(())
    }
}
pub fn apply(session: &mut ProjectSession, operation: AssetOperation) -> Result<(), String> {
    // An upgraded project saves (and backs up its old files) before files move.
    if session.editor.revision != session.editor.saved_revision
        || session.recovered
        || session.migrated_from.is_some()
    {
        session.save()?;
    }
    let mut plan = Plan {
        root: &session.root,
        project: session.editor.project.clone(),
        batch: FileBatch::new(&session.root)?,
        destinations: BTreeSet::new(),
    };
    match operation {
        AssetOperation::Rename { path, name } => {
            plan.files(vec![path], None, Some(&name), false)?
        }
        AssetOperation::Delete { paths } => plan.files(paths, None, None, false)?,
        AssetOperation::Paste { paths, folder, cut } => {
            plan.files(paths, Some(&folder), None, !cut)?
        }
        AssetOperation::Import { paths, folder } => plan.import(paths, &folder)?,
    }
    if plan.batch.moves.is_empty() && plan.project == session.editor.project {
        return Ok(());
    }
    let mut next = session.editor.clone();
    let id = Uuid::new_v4();
    next.record_file_edit(id, plan.project)?;
    let batch = Arc::new(plan.batch);
    commit(session, next, &batch, true)?;
    session.asset_history.insert(id, batch);
    Ok(())
}
fn marker_path(root: &Path, create_parent: bool) -> Result<PathBuf, String> {
    let path = project::confined(root, MARKER, create_parent)?;
    if path != root.join(MARKER) {
        return Err("Linked asset recovery file".into());
    }
    Ok(path)
}
pub fn has_marker(root: &Path) -> Result<bool, String> {
    exists(&marker_path(root, false)?)
}
pub fn verify_marker(root: &Path, id: Uuid, revision: u64) -> Result<(), String> {
    let path = marker_path(root, false)?;
    if exists(&path)? {
        let marker: Marker =
            serde_json::from_slice(&project::read_limited(&path, 8 * 1024 * 1024)?)
                .map_err(fail)?;
        if marker.project != id || marker.revision != revision {
            return Err("Reopen the project to recover the unfinished file operation".into());
        }
    }
    Ok(())
}
fn write_marker(root: &Path, marker: &Marker) -> Result<(), String> {
    let bytes = serde_json::to_vec(marker).map_err(fail)?;
    if bytes.len() > 8 * 1024 * 1024 {
        return Err("Too many selected paths for one asset operation".into());
    }
    let path = marker_path(root, true)?;
    if exists(&path)? {
        return Err("Reopen the project to recover the previous file operation".into());
    }
    project::atomic_write(&path, &bytes)
}
pub fn clear_marker(root: &Path) -> Result<(), String> {
    let file = marker_path(root, false)?;
    match fs::remove_file(file) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(fail(e)),
    }
}

/// Only the current session has undo history. A crash may leave its owned staging directories behind.
pub fn discard_old_stashes(root: &Path) {
    let dir = root.join(STASH);
    if !dir.canonicalize().is_ok_and(|actual| actual == dir) {
        return;
    }
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_dir())
                && entry
                    .file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with("edit-"))
                && crate::project::read_limited(&path.join(".owner"), 32)
                    .is_ok_and(|v| v == b"MIR asset history v1")
            {
                let _ = fs::remove_dir_all(path);
            }
        }
    }
}

pub fn commit(
    session: &mut ProjectSession,
    next: Editor,
    batch: &FileBatch,
    forward: bool,
) -> Result<(), String> {
    // A session opened despite a recovery conflict shows the files on disk; moving asset
    // files from it would only be rolled back when the document commit refuses.
    if session.recovery_conflict() {
        return Err(project::RECOVERY_CONFLICT.into());
    }
    // An upgraded project saves (and backs up its old files) before files move.
    if session.editor.revision != session.editor.saved_revision
        || session.recovered
        || session.migrated_from.is_some()
    {
        session.save()?;
    }
    session.verify_baseline()?;
    let root = session.root.clone();
    let ordered: Vec<_> = if forward {
        batch.moves.iter().collect()
    } else {
        batch.moves.iter().rev().collect()
    };
    let steps = ordered
        .iter()
        .map(|m| verify_move(&root, m, forward))
        .collect::<Result<Vec<_>, _>>()?;
    if steps.is_empty() {
        return session.commit_editor(next);
    }
    session.preflight_file_edit(&next.project)?;
    let marker = Marker {
        project: next.project.id,
        revision: next.revision,
        forward,
        moves: batch.moves.clone(),
    };
    write_marker(&root, &marker)?;
    let baseline = session.baseline.clone();
    let old = session.editor.project.clone();
    let mut done = 0;
    let result = (|| {
        for (from, to) in &steps {
            if exists(to)? && !case_rename(from, to)? {
                return Err(format!("Asset already exists: {}", to.display()));
            }
            move_exclusive(from, to).map_err(fail)?;
            done += 1;
        }
        session.update_file_baseline(&old, &next.project)?;
        session.commit_file_document(next)
    })();
    if let Err(error) = result {
        for (from, to) in steps[..done].iter().rev() {
            if exists(from)? && !case_rename(to, from)? {
                return Err(format!(
                    "{error}; asset rollback needs attention: {}",
                    from.display()
                ));
            }
            move_exclusive(to, from).map_err(|e| format!("{error}; asset rollback failed: {e}"))?;
        }
        session.baseline = baseline;
        clear_marker(&root)?;
        return Err(error);
    }
    // The project save journal takes over recovery before the file marker is removed.
    Ok(())
}
/// Finish or reverse an interrupted sequence before reading manifest-owned source files.
pub fn recover(root: &Path) -> Result<(), String> {
    if recover_for_open(root)?.is_some() {
        return Err(project::RECOVERY_CONFLICT.into());
    }
    Ok(())
}

// A committed file edit and a conflicting external change must remain intact until
// the user chooses which version to keep. No file moves happen on a conflicting read.
pub(crate) fn recover_for_open(root: &Path) -> Result<Option<Marker>, String> {
    let file = marker_path(root, false)?;
    if !file.exists() {
        return Ok(None);
    }
    let marker: Marker =
        serde_json::from_slice(&project::read_limited(&file, 8 * 1024 * 1024)?).map_err(fail)?;
    match project::recover_asset_document(root, marker.project, marker.revision) {
        Err(error) if error == project::RECOVERY_CONFLICT => return Ok(Some(marker)),
        Err(error) => return Err(error),
        Ok(true) => clear_marker(root)?,
        Ok(false) => rollback(root, &marker, false)?,
    }
    Ok(None)
}

impl Marker {
    // The old manifest can still name a script inside a moved folder. For a public
    // rename, show the current on-disk source even when it has since been edited.
    // Stashed items still have to match their original fingerprint.
    pub(crate) fn source_path(&self, root: &Path, relative: &str) -> Result<PathBuf, String> {
        let path = project::confined(root, relative, false)?;
        if !exists(&path)? {
            for movement in &self.moves {
                let (from, to) = movement.ends(self.forward);
                if inside(relative, from) {
                    let mapped = remap(relative, from, to);
                    if inside(from, "scripts") && inside(to, "scripts") {
                        mir_engine::validate_script_path(&mapped)?;
                        return public_path(root, &mapped);
                    }
                    verify_move(root, movement, !self.forward)?;
                    return project::confined(root, &mapped, false);
                }
            }
        }
        Ok(path)
    }

    pub(crate) fn discard(self, root: &Path, backup: &Path) -> Result<(), String> {
        verify_marker(root, self.project, self.revision)?;
        let bytes = serde_json::to_vec(&self).map_err(fail)?;
        project::atomic_write(&backup.join("asset-files.json"), &bytes)?;
        rollback(root, &self, true)
    }
}

fn rollback(root: &Path, marker: &Marker, keep_external_scripts: bool) -> Result<(), String> {
    let ordered: Vec<_> = if marker.forward {
        marker.moves.iter().rev().collect()
    } else {
        marker.moves.iter().collect()
    };
    let mut steps = Vec::new();
    let mut staged = Vec::new();
    for m in ordered {
        let (original, moved) = m.ends(marker.forward);
        let from = resolve(root, original)?;
        let to = resolve(root, moved)?;
        if exists(&from)? && (!exists(&to)? || case_rename(&from, &to)?) {
            continue;
        }
        // Explicit discard keeps external work at its new path. Stage a copy for
        // the old manifest and install it with the same no-overwrite move as undo.
        // Ordinary recovery and stashes must never accept a changed fingerprint.
        if keep_external_scripts
            && inside(original, "scripts") && inside(moved, "scripts")
            && !exists(&from)?
        {
            let current = fingerprint(&to)?;
            if current != m.digest {
                let stage = tempfile::tempdir_in(root).map_err(fail)?;
                let copy = stage.path().join("restored");
                copy_tree(&to, &copy, false)?;
                if fingerprint(&copy)? != current {
                    return Err(format!("Script changed during recovery: {moved}"));
                }
                staged.push(stage);
                steps.push((copy, from));
                continue;
            }
        }
        steps.push(verify_move(root, m, !marker.forward)?);
    }
    for (src, dest) in steps {
        move_exclusive(&src, &dest).map_err(fail)?;
    }
    clear_marker(root)
}

/// Fixtures shared by this crate's tests and by editor hosts' tests.
#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use super::*;

    /// A saved project whose entity, system and sound clip reference files in subfolders.
    pub fn session() -> (tempfile::TempDir, ProjectSession) {
        let dir = tempfile::tempdir().unwrap();
        let mut p = Project::new("Asset operations".into(), "empty").unwrap();
        let path = "scripts/actors/ship.rs".to_owned();
        p.scripts
            .insert(path.clone(), "use mir_script::prelude::*;".into());
        let mut actor = mir_engine::Entity::empty("Ship", [0.; 3]);
        actor.script = Some(path.clone());
        actor.sound = Some(mir_engine::Sound2D {
            source: Some("audio/water.ogg".into()),
            ..Default::default()
        });
        p.scene.entities.push(actor);
        p.components.insert(
            "Pilot".into(),
            mir_engine::ComponentDefinition {
                fields: Default::default(),
            },
        );
        p.systems.push(mir_engine::SystemDefinition {
            name: "Movement".into(),
            script: path,
            query: vec!["Pilot".into()],
            enabled: true,
            while_paused: false,
        });
        p.sound_clips
            .insert("audio/water.ogg".into(), Default::default());
        let session = ProjectSession::create(&dir.path().join("game"), p).unwrap();
        fs::create_dir(session.root.join("audio")).unwrap();
        fs::write(session.root.join("audio/water.ogg"), b"music").unwrap();
        (dir, session)
    }
}

#[cfg(test)]
mod tests;
