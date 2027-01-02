pub mod diagnostics;
pub(crate) mod regions;
use mir_editor_core::Editor;
use mir_engine::{ComponentDefinition, Project, ProjectSettings, SystemDefinition};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
};
use uuid::Uuid;

// Script strings can occupy six times their raw byte length in JSON.
const MAX_RECOVERY_BYTES: u64 = 24 * 1024 * 1024;
// A manifest must fit both its TOML reader and the byte-for-byte save baseline.
// Earlier writers accepted large localization catalogs but readers rejected over 4 MiB.
const MAX_OWNED_FILE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_SCENE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_ANIMATION_BYTES: u64 = 4 * 1024 * 1024;
const PENDING_SAVE: &str = ".mir/recovery/pending-save.json";
const RECOVERY: &str = ".mir/recovery/session.json";
pub(crate) const RECOVERY_CONFLICT: &str =
    "External file changes conflict with recovery. Back up .mir/recovery before resolving";
/// Files an earlier save of this project wrote and a later save left out of the project,
/// with the digest each had then. Saving never deletes them; while one still has that
/// digest, a later save may overwrite it.
const DROPPED_FILES: &str = ".mir/dropped-files.json";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    scene_graph: bool,
    schema_version: u32,
    id: Uuid,
    name: String,
    #[serde(default, with = "manifest_settings")]
    settings: ProjectSettings,
    scene: String,
    scripts: Vec<String>,
    #[serde(default)]
    components: BTreeMap<String, ComponentDefinition>,
    #[serde(default)]
    systems: Vec<SystemDefinition>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    events: BTreeMap<String, mir_engine::EventDefinition>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    timers: Vec<mir_engine::time::TimerDefinition>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    textures: BTreeMap<Uuid, mir_engine::texture::TextureAsset>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    sprite_sheets: BTreeMap<Uuid, mir_engine::texture::SpriteSheet>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    sound_clips: BTreeMap<String, mir_engine::SoundClip>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    animation_assets: Vec<Uuid>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    prefabs: Vec<Uuid>,
}
// TOML has no null array elements. Keep empty slots positional on disk while
// preserving the existing Option representation in JSON snapshots and packages.
mod manifest_settings {
    use super::ProjectSettings;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use serde_json::Value;

    fn slots(value: &mut Value) -> impl Iterator<Item = &mut Value> {
        value
            .get_mut("bindings")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
            .filter_map(|row| match row {
                // A named row holds either two `keys` slots or a `sources` list.
                Value::Object(row) => {
                    let list = if row.contains_key("keys") { "keys" } else { "sources" };
                    row.get_mut(list)?.as_array_mut()
                }
                row => row.as_array_mut(),
            })
            .flatten()
    }

    pub(super) fn serialize<S: Serializer>(
        settings: &ProjectSettings,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let mut value = serde_json::to_value(settings).map_err(serde::ser::Error::custom)?;
        if let Some(fields) = value.as_object_mut() {
            fields.retain(|_, v| !v.is_null());
        }
        for slot in slots(&mut value) {
            if slot.is_null() {
                *slot = Value::String(String::new());
            }
        }
        value.serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<ProjectSettings, D::Error> {
        let mut value = Value::deserialize(deserializer)?;
        decode(&mut value);
        serde_json::from_value(value).map_err(serde::de::Error::custom)
    }

    /// Restores the empty binding slots that TOML stores as empty strings.
    pub(super) fn decode(value: &mut Value) {
        for slot in slots(value) {
            if slot.as_str() == Some("") {
                *slot = Value::Null;
            }
        }
    }
}
#[derive(Serialize, Deserialize)]
struct Recovery {
    project: Project,
    revision: u64,
    baseline: BTreeMap<String, String>,
}

#[derive(Serialize, Deserialize)]
struct SaveJournal {
    project: Project,
    revision: u64,
    before: BTreeMap<String, String>,
    after: BTreeMap<String, String>,
    /// Folder under `.mir/backup/` holding the old-schema files this save replaces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    backup: Option<String>,
}

enum PendingSave {
    Journal(SaveJournal),
    Legacy(Project),
}

pub struct ProjectSession {
    pub root: PathBuf,
    pub editor: Editor,
    pub asset_history: BTreeMap<Uuid, std::sync::Arc<crate::asset_files::FileBatch>>,
    pub baseline: BTreeMap<String, String>,
    pub recovered: bool,
    /// Schema version of the project files on disk when they are older than
    /// [`mir_engine::SCHEMA_VERSION`]. The project was upgraded in memory; the next save
    /// copies the old files to `.mir/backup/` before writing the current schema.
    pub migrated_from: Option<u32>,
    /// Opened with [`ProjectSession::open_despite_recovery_conflict`] while the recovery
    /// draft conflicts with the files: the session holds the files on disk and refuses to
    /// commit or save, which would replace the draft.
    recovery_conflict: bool,
    worlds: BTreeMap<Uuid, crate::world_index::WorldIndex>,
    _lock: fs::File,
}

pub fn input_root(path: &Path) -> Result<PathBuf, String> {
    if !path.is_file() {
        return Ok(path.to_owned());
    }
    if path.file_name().is_none_or(|name| name != "mir.project.toml") {
        return Err("Choose a project folder or its mir.project.toml file.".into());
    }
    Ok(path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_owned())
}

fn lock_project(root: &Path) -> Result<fs::File, String> {
    let cannot_create = |e: String| {
        format!(
            "Cannot create the project lock {}: {e}",
            root.join(".mir/project.lock").display()
        )
    };
    let path = confined(root, ".mir/project.lock", true).map_err(cannot_create)?;
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| cannot_create(e.to_string()))?;
    // A child process this process forks between `open` and `exec` shares the lock until
    // its `exec` closes it, so a lock released a moment ago can still look held.
    let mut retries = 10;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(fs::TryLockError::WouldBlock) if retries > 0 => {
                retries -= 1;
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(fs::TryLockError::WouldBlock) => {
                return Err("This project is already open in another MIR process".into());
            }
            Err(fs::TryLockError::Error(e)) => {
                return Err(format!("Cannot lock the project {}: {e}", path.display()));
            }
        }
    }
}

pub fn read_limited(path: &Path, limit: u64) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let cannot_read = |e| format!("Cannot read {}: {e}", path.display());
    let metadata = fs::metadata(path).map_err(cannot_read)?;
    if !metadata.is_file() {
        return Err(format!("Expected a regular file: {}", path.display()));
    }
    let file = fs::File::open(path).map_err(cannot_read)?;
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > limit {
        return Err("File exceeds size limit".into());
    }
    Ok(bytes)
}

pub fn invalid_path_component(part: &str) -> bool {
    if part.is_empty() || part.ends_with(['.', ' ']) || part.chars().any(char::is_control) {
        return true;
    }
    // Device aliases are reserved even with a normal-looking file extension.
    let stem = part
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON" | "NUL" | "PRN" | "AUX" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    })
}

/// Resolve every component beneath a canonical root, rejecting junction/symlink escapes.
pub fn confined(root: &Path, relative: &str, create_parent: bool) -> Result<PathBuf, String> {
    if relative.is_empty()
        || relative.contains('\\')
        || relative.contains(':')
        || relative.split('/').any(invalid_path_component)
    {
        return Err("Invalid relative path".into());
    }
    let parts: Vec<_> = relative.split('/').collect();
    let mut current = root.to_owned();
    for (i, part) in parts.iter().enumerate() {
        current.push(part);
        let entry_exists = match fs::symlink_metadata(&current) {
            Ok(_) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(error.to_string()),
        };
        if entry_exists {
            let actual = current.canonicalize().map_err(|e| e.to_string())?;
            if !actual.starts_with(root) {
                return Err("Path leaves the project root".into());
            }
            if i + 1 < parts.len() && !actual.is_dir() {
                return Err(format!("A project path parent is not a folder: {relative}"));
            }
            current = actual;
        } else if i + 1 < parts.len() && create_parent {
            fs::create_dir(&current)
                .map_err(|e| format!("Cannot create folder {}: {e}", current.display()))?;
            current = current.canonicalize().map_err(|e| e.to_string())?;
            if !current.starts_with(root) {
                return Err("Path leaves the project root".into());
            }
        }
    }
    Ok(current)
}

pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    stage_atomic_write(path, bytes)?
        .persist(path)
        .map_err(|e| e.error.to_string())?;
    Ok(())
}

pub fn stage_atomic_write(
    path: &Path,
    bytes: &[u8],
) -> Result<tempfile::NamedTempFile, String> {
    let parent = path.parent().ok_or("File has no parent")?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let mut file = new_temp_file_for(path).map_err(|e| e.to_string())?;
    file.write_all(bytes).map_err(|e| e.to_string())?;
    file.as_file().sync_all().map_err(|e| e.to_string())?;
    Ok(file)
}

/// Creates a temporary file next to `path` that, once persisted over `path`, has the mode
/// a plain write would give it: the mode of the file it replaces, or `0o666` less the umask.
pub(crate) fn new_temp_file_for(path: &Path) -> std::io::Result<tempfile::NamedTempFile> {
    let parent = path.parent().unwrap_or(Path::new("."));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let file = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o666))
            .tempfile_in(parent)?;
        if let Some(existing) = fs::metadata(path).ok().filter(|m| m.is_file()) {
            file.as_file().set_permissions(existing.permissions())?;
        }
        Ok(file)
    }
    #[cfg(not(unix))]
    tempfile::NamedTempFile::new_in(parent)
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn file_hash(path: &Path) -> Result<String, String> {
    match fs::metadata(path) {
        Ok(meta) if meta.is_file() => Ok(digest(&read_limited(path, MAX_OWNED_FILE_BYTES)?)),
        Ok(_) => Err(format!("Expected a regular file: {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok("missing".into()),
        Err(error) => Err(error.to_string()),
    }
}

fn checked_baseline(
    root: &Path,
    before: &BTreeMap<String, String>,
    after: Option<&BTreeMap<String, String>>,
) -> Result<BTreeMap<String, String>, String> {
    before
        .iter()
        .map(|(relative, old)| {
            let actual = file_hash(&confined(root, relative, false)?)?;
            if old != &actual && after.and_then(|hashes| hashes.get(relative)) != Some(&actual) {
                return Err(format!("External file changed: {relative}"));
            }
            Ok((relative.clone(), actual))
        })
        .collect()
}

/// Adds what a refused save keeps to a [`checked_baseline`] error.
fn save_advice(error: String) -> String {
    if error.starts_with("External file changed: ") {
        format!(
            "{error}. Saving would overwrite that change, so the unsaved edits stay in the recovery draft"
        )
    } else {
        error
    }
}

/// The dropped-file record, or none when it is missing or unreadable, which only keeps
/// those files protected.
fn dropped_files(root: &Path) -> BTreeMap<String, String> {
    confined(root, DROPPED_FILES, false)
        .ok()
        .filter(|path| path.is_file())
        .and_then(|path| read_limited(&path, MAX_RECOVERY_BYTES).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Records the files `journal` drops from the project and forgets those it writes again or
/// that changed since they were dropped.
fn update_dropped_files(
    root: &Path,
    previous: &BTreeMap<String, String>,
    journal: &SaveJournal,
) -> Result<(), String> {
    let dropped = journal.before.iter().filter(|(relative, hash)| {
        !journal.after.contains_key(*relative) && hash.as_str() != "missing"
    });
    let mut record = previous.clone();
    record.extend(dropped.map(|(relative, hash)| (relative.clone(), hash.clone())));
    record.retain(|relative, hash| {
        !journal.after.contains_key(relative)
            && confined(root, relative, false)
                .and_then(|path| file_hash(&path))
                .is_ok_and(|actual| &actual == hash)
    });
    if &record == previous {
        return Ok(());
    }
    let path = confined(root, DROPPED_FILES, true)?;
    if record.is_empty() {
        return fs::remove_file(&path)
            .map_err(|e| format!("Cannot remove {}: {e}", path.display()));
    }
    atomic_write(
        &path,
        &serde_json::to_vec(&record).map_err(|e| e.to_string())?,
    )
}

fn pending_save(root: &Path) -> Result<Option<PendingSave>, String> {
    let path = confined(root, PENDING_SAVE, false)?;
    if path.exists() {
        let bytes = read_limited(&path, MAX_RECOVERY_BYTES)?;
        // Choose the record shape before deserializing, so that a project error (such as a
        // newer schema) is reported as itself rather than as an unmatched variant.
        let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        let journal = value.get("project").is_some() && value.get("before").is_some();
        return if journal {
            serde_json::from_value(value).map(PendingSave::Journal)
        } else {
            serde_json::from_value(value).map(PendingSave::Legacy)
        }
        .map(Some)
        .map_err(|e| e.to_string());
    }
    Ok(None)
}

const MANIFEST: &str = "mir.project.toml";
const SCENE: &str = "scenes/main.mirscene";

/// The manifest as JSON, so that its schema version can be read before any typed value.
fn parse_manifest(bytes: Vec<u8>) -> Result<serde_json::Value, String> {
    let text = String::from_utf8(bytes).map_err(|e| e.to_string())?;
    toml::from_str(&text).map_err(|e| e.to_string())
}

fn refuse_newer(document: &serde_json::Value) -> Result<Option<u32>, String> {
    match mir_engine::migrate::version(document, &mir_engine::migrate::PROJECT) {
        Ok(version) => Ok(Some(version)),
        Err(error @ mir_engine::migrate::MigrateError::TooNew { .. }) => Err(error.to_string()),
        // Unreadable or unversioned documents fail later with their own error.
        Err(_) => Ok(None),
    }
}

/// Reads only the schema versions of the manifest and of the recovery records, refusing
/// any version newer than this build. Returns the manifest's version, or `None` when the
/// manifest cannot be read; opening reports that error itself. Nothing is written.
fn disk_schema_version(root: &Path) -> Result<Option<u32>, String> {
    check_recovery_versions(root)?;
    let bytes = confined(root, MANIFEST, false)
        .and_then(|path| read_limited(&path, MAX_OWNED_FILE_BYTES));
    match bytes.and_then(parse_manifest) {
        Ok(manifest) => refuse_newer(&manifest),
        Err(_) => Ok(None),
    }
}

fn check_recovery_versions(root: &Path) -> Result<(), String> {
    for record in [".mir/recovery/session.json", PENDING_SAVE] {
        let Ok(path) = confined(root, record, false) else {
            continue;
        };
        if !path.is_file() {
            continue;
        }
        let Ok(value) =
            serde_json::from_slice::<serde_json::Value>(&read_limited(&path, MAX_RECOVERY_BYTES)?)
        else {
            continue;
        };
        // A journal or draft holds its project in `project`; the oldest pending saves
        // were a bare project.
        refuse_newer(value.get("project").unwrap_or(&value))?;
    }
    Ok(())
}

fn take_array(
    manifest: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<Vec<serde_json::Value>, String> {
    match manifest.remove(key) {
        None => Ok(Vec::new()),
        Some(serde_json::Value::Array(items)) => Ok(items),
        Some(_) => Err(format!("Project manifest field {key} must be an array")),
    }
}

/// Reads the project files into one project document, upgrades it to the current schema
/// and deserializes it. Returns the project and whether it has a scene graph file.
fn read_project_files(
    root: &Path,
    conflict: Option<&crate::asset_files::Marker>,
) -> Result<(Project, bool), String> {
    let (project, graph, _) = read_project_snapshot(root, conflict, None)?;
    Ok((project, graph))
}

/// Reload records the hashes of the bytes actually parsed, before migration.
/// Opening a recovery conflict can read stashed files, so it keeps its separate
/// baseline of the files at their live paths.
fn read_project_snapshot(
    root: &Path,
    conflict: Option<&crate::asset_files::Marker>,
    mut baseline: Option<&mut BTreeMap<String, String>>,
) -> Result<(Project, bool, Option<u32>), String> {
    let mut read = |relative: &str, path: &Path, limit| {
        let bytes = read_limited(path, limit)?;
        if let Some(hashes) = baseline.as_deref_mut() {
            hashes.insert(relative.to_owned(), digest(&bytes));
        }
        Ok::<_, String>(bytes)
    };
    let bytes = read(
        MANIFEST,
        &confined(root, MANIFEST, false)?,
        MAX_OWNED_FILE_BYTES,
    )?;
    let mut manifest = parse_manifest(bytes)?;
    let version = refuse_newer(&manifest)?;
    let fields = manifest
        .as_object_mut()
        .ok_or("Unsupported project manifest")?;
    // The manifest lists files; the project document holds their contents.
    for key in ["flow", "rust_modules"] {
        if fields.contains_key(key) {
            return Err(format!("Unsupported project manifest field: {key}"));
        }
    }
    let scene_graph = match fields.remove("scene_graph") {
        None => false,
        Some(serde_json::Value::Bool(value)) => value,
        Some(_) => return Err("Project manifest field scene_graph must be a boolean".into()),
    };
    let scripts = take_array(fields, "scripts")?;
    if fields
        .remove("scene")
        .and_then(|v| v.as_str().map(str::to_owned))
        .as_deref()
        != Some(SCENE)
        || scripts.len() > 128
    {
        return Err("Unsupported project manifest".into());
    }
    if let Some(settings) = fields.get_mut("settings") {
        manifest_settings::decode(settings);
    }
    let source_path = |relative: &str| match conflict {
        Some(marker) => marker.source_path(root, relative),
        None => confined(root, relative, false),
    };
    let mut sources = serde_json::Map::new();
    for path in scripts {
        let path = path
            .as_str()
            .ok_or("Project manifest scripts must be paths")?
            .to_owned();
        mir_engine::validate_script_path(&path)?;
        let source = String::from_utf8(read(
            &path,
            &source_path(&path)?,
            mir_engine::MAX_SCRIPT_BYTES as u64,
        )?)
        .map_err(|e| e.to_string())?;
        sources.insert(path, source.into());
    }
    let mut read_json = |relative: &str, limit: u64| -> Result<serde_json::Value, String> {
        let bytes = read(relative, &source_path(relative)?, limit)?;
        mir_engine::migrate::read_document(&mut serde_json::Deserializer::from_slice(&bytes))
            .map_err(|e| format!("{relative}: {e}"))
    };
    fields.insert("scene".into(), read_json(SCENE, MAX_SCENE_BYTES)?);
    fields.insert("scripts".into(), sources.into());
    if scene_graph {
        fields.insert(
            "flow".into(),
            read_json("scenes/graph.json", 8 * 1024 * 1024)?,
        );
    }
    let mut assets = serde_json::Map::new();
    let mut animation_ids = Vec::new();
    for id in take_array(fields, "animation_assets")? {
        let id: Uuid = serde_json::from_value(id).map_err(|e| e.to_string())?;
        animation_ids.push(id);
        if assets.contains_key(&id.to_string()) {
            return Err(format!("Duplicate animation asset ID: {id}"));
        }
        assets.insert(
            id.to_string(),
            read_json(&animation_path(id), MAX_ANIMATION_BYTES)?,
        );
    }
    if !assets.is_empty() {
        fields.insert("animation_assets".into(), assets.into());
    }
    let mut prefabs = serde_json::Map::new();
    for id in take_array(fields, "prefabs")? {
        let id: Uuid = serde_json::from_value(id).map_err(|e| e.to_string())?;
        let relative = prefab_path(id);
        if prefabs.contains_key(&id.to_string()) {
            return Err(format!("Duplicate prefab ID: {id}"));
        }
        let bytes = read(
            &relative,
            &confined(root, &relative, false)?,
            MAX_PREFAB_BYTES,
        )?;
        let prefab =
            mir_engine::Prefab::from_file(&bytes).map_err(|e| format!("{relative}: {e}"))?;
        if prefab.id != id {
            return Err(format!(
                "{relative}: the file holds prefab {}, not the {id} the manifest lists",
                prefab.id
            ));
        }
        prefabs.insert(
            id.to_string(),
            serde_json::to_value(&prefab).map_err(|e| format!("{relative}: {e}"))?,
        );
    }
    if !prefabs.is_empty() {
        fields.insert("prefabs".into(), prefabs.into());
    }
    let project = serde_json::from_value(manifest).map_err(|error| {
        // The assembled document has no file positions; at the current schema, parse
        // each file on its own to name the file and line of the problem.
        if version != Some(mir_engine::SCHEMA_VERSION) {
            return error.to_string();
        }
        let located = |relative: &str, check: fn(&[u8]) -> Result<(), serde_json::Error>| {
            let path = confined(root, relative, false).ok()?;
            let bytes = read_limited(&path, 8 * 1024 * 1024).ok()?;
            check(&bytes).err().map(|e| format!("{relative}: {e}"))
        };
        located(SCENE, |b| {
            serde_json::from_slice::<mir_engine::Scene>(b).map(drop)
        })
        .or_else(|| {
            scene_graph
                .then(|| {
                    located("scenes/graph.json", |b| {
                        serde_json::from_slice::<mir_engine::authoring::SceneGraph>(b).map(drop)
                    })
                })
                .flatten()
        })
        .or_else(|| {
            animation_ids.iter().find_map(|id| {
                located(&animation_path(*id), |b| {
                    serde_json::from_slice::<mir_engine::animation::AnimationAsset>(b).map(drop)
                })
            })
        })
        .unwrap_or_else(|| error.to_string())
    })?;
    Ok((project, scene_graph, version))
}

/// Copies the project files that a save replaces into a new folder under `.mir/backup/`,
/// before the first save after an upgrade from schema version `from`, and returns the
/// folder. `originals` maps each file to the hash it has on disk now, still in the old
/// schema. `backup.json` in the folder lists the versions and the SHA-256 of every
/// copied file. A failed backup removes its folder.
fn back_up_old_schema(
    root: &Path,
    project: Uuid,
    from: u32,
    originals: &BTreeMap<String, String>,
) -> Result<String, String> {
    let mut folder = None;
    for attempt in 1..=1000 {
        let name = if attempt == 1 {
            format!(".mir/backup/schema-v{from}")
        } else {
            format!(".mir/backup/schema-v{from}-{attempt}")
        };
        // Creates `.mir/backup` but not the folder, which must be new.
        let dir = confined(root, &name, true)?;
        match fs::create_dir(&dir) {
            Ok(()) => {
                folder = Some(name);
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.to_string()),
        }
    }
    let folder = folder.ok_or("Too many schema backups in .mir/backup")?;
    copy_old_schema(root, project, from, originals, &folder).inspect_err(|_| {
        if let Ok(dir) = confined(root, &folder, false) {
            let _ = fs::remove_dir_all(dir);
        }
    })?;
    Ok(folder)
}

fn copy_old_schema(
    root: &Path,
    project: Uuid,
    from: u32,
    originals: &BTreeMap<String, String>,
    folder: &str,
) -> Result<(), String> {
    let mut files = BTreeMap::new();
    for (relative, hash) in originals
        .iter()
        .filter(|(_, hash)| hash.as_str() != "missing")
    {
        let path = confined(root, relative, false)?;
        let bytes = read_limited(&path, MAX_OWNED_FILE_BYTES)?;
        if digest(&bytes) != *hash {
            return Err(format!("External file changed during save: {relative}"));
        }
        atomic_write(
            &confined(root, &format!("{folder}/{relative}"), true)?,
            &bytes,
        )?;
        files.insert(relative.clone(), hash.clone());
    }
    let record = serde_json::json!({
        "project": project,
        "from_schema_version": from,
        "to_schema_version": mir_engine::SCHEMA_VERSION,
        "files": files,
    });
    atomic_write(
        &confined(root, &format!("{folder}/backup.json"), false)?,
        &serde_json::to_vec_pretty(&record).map_err(|e| e.to_string())?,
    )
}

fn project_files(project: &Project, owned_graph: bool) -> Result<Vec<(String, Vec<u8>)>, String> {
    let scene_path = "scenes/main.mirscene";
    let scene = serde_json::to_vec_pretty(&project.scene).map_err(|e| e.to_string())?;
    if scene.len() as u64 > MAX_SCENE_BYTES {
        return Err(format!("{scene_path} exceeds 4 MiB"));
    }
    let mut files = vec![(scene_path.into(), scene)];
    files.extend(
        project
            .scripts
            .iter()
            .map(|(path, source)| (path.clone(), source.as_bytes().to_owned())),
    );
    let has_graph = owned_graph || !project.flow.is_empty();
    if has_graph {
        let graph = serde_json::to_vec_pretty(&project.flow).map_err(|e| e.to_string())?;
        if graph.len() > 8 * 1024 * 1024 {
            return Err("Scene graph exceeds 8 MiB".into());
        }
        files.push(("scenes/graph.json".into(), graph));
    }
    for (id, asset) in &project.animation_assets {
        let bytes = serde_json::to_vec_pretty(asset).map_err(|e| e.to_string())?;
        if bytes.len() as u64 > MAX_ANIMATION_BYTES {
            return Err("Animation asset exceeds 4 MiB".into());
        }
        files.push((animation_path(*id), bytes));
    }
    for (id, prefab) in &project.prefabs {
        let bytes = prefab.to_file()?;
        if bytes.len() as u64 > MAX_PREFAB_BYTES {
            return Err(format!("Prefab {} exceeds 8 MiB", prefab.name));
        }
        files.push((prefab_path(*id), bytes));
    }
    let manifest = Manifest {
        scene_graph: has_graph,
        schema_version: project.schema_version,
        id: project.id,
        name: project.name.clone(),
        settings: project.settings.clone(),
        scene: scene_path.into(),
        scripts: project.scripts.keys().cloned().collect(),
        components: project.components.clone(),
        systems: project.systems.clone(),
        events: project.events.clone(),
        timers: project.timers.clone(),
        textures: project.textures.clone(),
        sprite_sheets: project.sprite_sheets.clone(),
        sound_clips: project.sound_clips.clone(),
        animation_assets: project.animation_assets.keys().copied().collect(),
        prefabs: project.prefabs.keys().copied().collect(),
    };
    let bytes = toml::to_string_pretty(&manifest)
        .map_err(|e| e.to_string())?
        .into_bytes();
    if bytes.len() as u64 > MAX_OWNED_FILE_BYTES {
        return Err(format!("{MANIFEST} exceeds the 8 MiB project manifest limit"));
    }
    files.push((MANIFEST.into(), bytes));
    Ok(files)
}

// Never replace a readable draft or begin a save with a journal we cannot reopen.
fn write_recovery(path: &Path, value: &impl Serialize) -> Result<(), String> {
    let bytes = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_RECOVERY_BYTES {
        return Err("Recovery document exceeds 24 MiB".into());
    }
    atomic_write(path, &bytes)
}

fn animation_path(id: Uuid) -> String {
    format!("assets/animations/{id}.miranimset")
}

/// Largest prefab file a project opens, in bytes; the editor's import limit.
pub(crate) const MAX_PREFAB_BYTES: u64 = 8 * 1024 * 1024;

/// Project path of the prefab file for prefab `id`.
pub fn prefab_path(id: Uuid) -> String {
    format!("prefabs/{id}.mircomposition")
}

pub fn recover_asset_document(root: &Path, id: Uuid, revision: u64) -> Result<bool, String> {
    let session = confined(root, ".mir/recovery/session.json", false)?;
    if !session.exists() {
        return Ok(false);
    }
    let record: Recovery = serde_json::from_slice(&read_limited(&session, MAX_RECOVERY_BYTES)?)
        .map_err(|e| e.to_string())?;
    if record.project.id != id || record.revision != revision {
        return Ok(false);
    }
    if pending_save(root)?.is_none() {
        let mut before = record.baseline;
        // Older drafts only tracked the original path of a renamed script. Never
        // promote one to a pending save over changes at its new destination.
        for (path, source) in &record.project.scripts {
            before.entry(path.clone()).or_insert_with(|| digest(source.as_bytes()));
        }
        for (relative, hash) in &before {
            if file_hash(&confined(root, relative, false)?)? != *hash {
                return Err(RECOVERY_CONFLICT.into());
            }
        }
        let files = project_files(&record.project, before.contains_key("scenes/graph.json"))?;
        let after = files.into_iter().map(|(p, b)| (p, digest(&b))).collect();
        let journal = SaveJournal {
            project: record.project,
            revision,
            before,
            after,
            backup: None,
        };
        write_recovery(&confined(root, PENDING_SAVE, true)?, &journal)?;
    }
    Ok(true)
}

fn project_hashes(
    root: &Path,
    project: &Project,
    has_graph: bool,
) -> Result<BTreeMap<String, String>, String> {
    ["mir.project.toml", "scenes/main.mirscene"]
        .into_iter()
        .chain(has_graph.then_some("scenes/graph.json"))
        .chain(project.scripts.keys().map(String::as_str))
        .map(str::to_owned)
        .chain(project.animation_assets.keys().map(|id| animation_path(*id)))
        .chain(project.prefabs.keys().map(|id| prefab_path(*id)))
        .map(|relative| {
            let hash = file_hash(&confined(root, &relative, false)?)?;
            Ok((relative.to_owned(), hash))
        })
        .collect()
}

// Inspect every stash before reversing file moves or retiring the recovery draft.
// Opening the project again may delete these folders, so an unreadable owner
// marker must not be mistaken for a folder that belongs to someone else.
fn recovery_stashes(root: &Path) -> Result<Vec<std::ffi::OsString>, String> {
    let directory = root.join(".mir/file-history");
    match directory.canonicalize() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", directory.display())),
        Ok(actual) if actual != directory => return Err("Linked asset history directory".into()),
        Ok(_) => {}
    }
    let mut stashes = Vec::new();
    for entry in fs::read_dir(&directory).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        if !name.to_str().is_some_and(|s| s.starts_with("edit-"))
            || !entry.file_type().map_err(|e| e.to_string())?.is_dir()
        {
            continue;
        }
        let owner = entry.path().join(".owner");
        if owner.try_exists().map_err(|e| format!("{}: {e}", owner.display()))?
            && read_limited(&owner, 32)? == b"MIR asset history v1"
        {
            stashes.push(name);
        }
    }
    Ok(stashes)
}

/// Resolves a conflict between the recovery draft and project files changed outside MIR by
/// keeping the files. Copies the draft to `session.json` in a new folder under
/// `.mir/backup/` and checks the copy, moves asset files that edits stashed and a crashed
/// session left behind (`.mir/file-history/edit-*`, which opening deletes) into
/// `file-history/` there, then removes the draft. Refuses when the project is open
/// elsewhere, when an interrupted save is pending, or when the draft does not conflict.
/// Returns the backup folder relative to the project folder.
pub fn discard_conflicting_recovery(path: &Path) -> Result<String, String> {
    let root = path.canonicalize().map_err(|e| e.to_string())?;
    disk_schema_version(&root)?;
    let _lock = lock_project(&root)?;
    let marker = crate::asset_files::recover_for_open(&root)?;
    if pending_save(&root)?.is_some() {
        return Err("An interrupted save is pending; reopen the project to finish it. Nothing was discarded.".into());
    }
    let draft = confined(&root, RECOVERY, false)?;
    if !draft.is_file() {
        return Err("There is no recovery draft to discard.".into());
    }
    let bytes = read_limited(&draft, MAX_RECOVERY_BYTES)?;
    let record: Recovery = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    let (project, scene_graph) = read_project_files(&root, marker.as_ref())?;
    if record.project.id != project.id {
        return Err("Recovery record belongs to another project".into());
    }
    if marker.is_none() && record.baseline == project_hashes(&root, &project, scene_graph)? {
        return Err("The recovery draft does not conflict with the project files; save it instead. Nothing was discarded.".into());
    }
    let stashes = recovery_stashes(&root)?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default();
    let mut attempt = 0;
    let (relative, folder) = loop {
        let relative = match attempt {
            0 => format!(".mir/backup/recovery-{stamp}"),
            n => format!(".mir/backup/recovery-{stamp}-{n}"),
        };
        // Creates `.mir/backup` but not the folder, which must be new.
        let folder = confined(&root, &relative, true)?;
        match fs::create_dir(&folder) {
            Ok(()) => break (relative, folder),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && attempt < 100 => {
                attempt += 1;
            }
            Err(error) => return Err(format!("{relative}: {error}")),
        }
    };
    let copy = folder.join("session.json");
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&copy)
        .and_then(|mut file| file.write_all(&bytes).and_then(|()| file.sync_all()))
        .map_err(|e| format!("{relative}/session.json: {e}"))?;
    if read_limited(&copy, MAX_RECOVERY_BYTES)? != bytes {
        return Err(format!("{relative}/session.json does not match the recovery draft. Nothing was discarded."));
    }
    if let Some(marker) = marker {
        marker.discard(&root, &folder)?;
    }
    if !stashes.is_empty() {
        let kept = folder.join("file-history");
        fs::create_dir(&kept).map_err(|e| e.to_string())?;
        for name in stashes {
            let original = root.join(".mir/file-history").join(&name);
            fs::rename(&original, kept.join(name))
                .map_err(|e| format!("{}: {e}", original.display()))?;
        }
    }
    fs::remove_file(&draft).map_err(|e| e.to_string())?;
    Ok(relative)
}

impl ProjectSession {
    /// Reload external saves without releasing the session lock or overwriting a draft.
    /// A changed document invalidates Undo and advances the shared MCP revision.
    pub fn refresh_saved_files(&mut self) -> Result<bool, String> {
        if self.verify_baseline().is_ok() {
            return Ok(false);
        }
        if self.recovered || self.recovery_conflict || self.editor.revision != self.editor.saved_revision {
            return Err("External changes conflict with unsaved recovery; save or resolve the draft before reloading".into());
        }
        check_recovery_versions(&self.root)?;
        let mut baseline = BTreeMap::new();
        let (project, _, version) = read_project_snapshot(&self.root, None, Some(&mut baseline))?;
        if project.id != self.editor.project.id {
            return Err("Project identity changed; end the development session and reopen it".into());
        }
        // The final baseline check below compares every source against its
        // original bytes, including files renamed during parsing.
        let mut editor = Editor::new(project)?;
        let revision = self.editor.revision.checked_add(1).ok_or("Project revision exhausted")?;
        editor.revision = revision;
        editor.saved_revision = revision;
        checked_baseline(&self.root, &baseline, None)?;
        self.editor = editor;
        self.baseline = baseline;
        self.asset_history.clear();
        self.migrated_from = version.filter(|&v| v < mir_engine::SCHEMA_VERSION);
        Ok(true)
    }

    pub fn verify_baseline(&self) -> Result<(), String> {
        checked_baseline(&self.root, &self.baseline, None).map(|_| ())
    }

    // A rename can grow the manifest, scene graph or prefabs beyond their read
    // limits. Check the proposed document while no recovery marker or move exists.
    pub(crate) fn preflight_file_edit(&self, project: &Project) -> Result<(), String> {
        project_files(project, self.baseline.contains_key("scenes/graph.json")).map(|_| ())
    }

    // Track both ends of a script move. The new file must have the exact contents
    // of the editor source, even if an external app edits it during the rename.
    pub fn update_file_baseline(
        &mut self,
        old_project: &Project,
        new_project: &Project,
    ) -> Result<(), String> {
        let mut changes = Vec::new();
        for (path, source) in &new_project.scripts {
            if !old_project.scripts.contains_key(path) {
                changes.push((path.clone(), digest(source.as_bytes())));
            }
        }
        for path in old_project
            .scripts
            .keys()
            .filter(|p| !new_project.scripts.contains_key(*p))
        {
            changes.push((
                path.clone(),
                file_hash(&confined(&self.root, path, false)?)?,
            ));
        }
        for id in old_project
            .animation_assets
            .keys()
            .filter(|id| !new_project.animation_assets.contains_key(*id))
        {
            let path = animation_path(*id);
            changes.push((
                path.clone(),
                file_hash(&confined(&self.root, &path, false)?)?,
            ));
        }
        self.baseline.extend(changes);
        Ok(())
    }

    pub fn opened_digest(&self, path: &str) -> Option<&str> {
        self.baseline.get(path).map(String::as_str)
    }

    pub fn create(path: &Path, project: Project) -> Result<Self, String> {
        let editor = Editor::new(project)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        fs::create_dir(path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                "Project folder already exists; choose a new folder".into()
            } else {
                e.to_string()
            }
        })?;
        let root = path.canonicalize().map_err(|e| e.to_string())?;
        let lock = lock_project(&root)?;
        let mut session = Self {
            root,
            editor,
            baseline: BTreeMap::new(),
            recovered: false,
            migrated_from: None,
            recovery_conflict: false,
            worlds: BTreeMap::new(),
            _lock: lock,
            asset_history: BTreeMap::new(),
        };
        atomic_write(
            &session.root.join("GAME_DESIGN.md"),
            include_bytes!("../../../docs/templates/GAME_DESIGN.md"),
        )?;
        session.save()?;
        Ok(session)
    }
    pub fn open(path: &Path) -> Result<Self, String> {
        Self::open_with(path, false)
    }

    /// Like [`ProjectSession::open`], but when the recovery draft conflicts with files
    /// changed outside MIR, opens the files on disk for reading instead of failing. Such a
    /// session reports [`ProjectSession::recovery_conflict`] and refuses to commit or save
    /// until [`discard_conflicting_recovery`] backs the draft up and removes it.
    pub fn open_despite_recovery_conflict(path: &Path) -> Result<Self, String> {
        Self::open_with(path, true)
    }

    /// Whether this session holds the files on disk while a conflicting recovery draft waits.
    pub fn recovery_conflict(&self) -> bool {
        self.recovery_conflict
    }

    fn open_with(path: &Path, read_conflict: bool) -> Result<Self, String> {
        let root = path.canonicalize().map_err(|e| e.to_string())?;
        // Refuse a newer schema before taking the lock or recovering anything, so the
        // folder stays exactly as the newer MIR left it.
        let disk_version = disk_schema_version(&root)?;
        let lock = lock_project(&root)?;
        let marker = crate::asset_files::recover_for_open(&root)?;
        if marker.is_some() && !read_conflict {
            return Err(RECOVERY_CONFLICT.into());
        }
        let pending = pending_save(&root)?;
        let has_pending = pending.is_some();
        let legacy_pending = matches!(pending, Some(PendingSave::Legacy(_)));
        let (project, revision, baseline) = match pending {
            Some(PendingSave::Journal(journal)) => {
                let baseline = checked_baseline(&root, &journal.before, Some(&journal.after))?;
                (journal.project, journal.revision, baseline)
            }
            Some(PendingSave::Legacy(project)) => {
                let baseline = project_hashes(&root, &project, !project.flow.is_empty())?;
                (project, 1, baseline)
            }
            None => {
                let (project, scene_graph) = read_project_files(&root, marker.as_ref())?;
                let baseline = project_hashes(&root, &project, scene_graph)?;
                (project, 0, baseline)
            }
        };
        let worlds = regions::load(&root, &project, has_pending)?;
        let mut editor = Editor::new(project)?;
        editor.revision = revision;
        let recovery = confined(&root, ".mir/recovery/session.json", false)?;
        let mut recovered = has_pending;
        if recovery.exists() {
            let record: Recovery =
                serde_json::from_slice(&read_limited(&recovery, MAX_RECOVERY_BYTES)?)
                    .map_err(|e| e.to_string())?;
            if record.project.id != editor.project.id {
                return Err("Recovery record belongs to another project".into());
            }
            if !has_pending && (marker.is_some() || record.baseline != baseline) {
                if !read_conflict {
                    return Err(RECOVERY_CONFLICT.into());
                }
                // Leave the draft and the stashes it may refer to untouched.
                return Ok(Self {
                    root,
                    editor,
                    baseline,
                    recovered: false,
                    migrated_from: disk_version.filter(|&v| v < mir_engine::SCHEMA_VERSION),
                    recovery_conflict: true,
                    worlds,
                    _lock: lock,
                    asset_history: BTreeMap::new(),
                });
            }
            // The interrupted save may predate edits committed to the draft.
            if !has_pending || record.revision > revision || legacy_pending {
                editor = Editor::new(record.project)?;
                editor.revision = record.revision.max(revision);
                recovered = true;
            }
        }
        crate::asset_files::discard_old_stashes(&root);
        if recovered {
            editor.revision = editor.revision.max(1);
        }
        Ok(Self {
            root,
            editor,
            baseline,
            recovered,
            worlds,
            migrated_from: disk_version.filter(|&v| v < mir_engine::SCHEMA_VERSION),
            recovery_conflict: false,
            _lock: lock,
            asset_history: BTreeMap::new(),
        })
    }
    /// Apply one validated document transaction and record it in the recovery journal.
    pub fn apply_transaction(&mut self, tx: &mir_editor_core::Transaction) -> Result<(), String> {
        let mut next = self.editor.clone();
        next.apply(tx)?;
        if next.revision == self.editor.revision {
            // A no-op still acknowledges its request ID. Keep that in-memory record
            // without writing a recovery file for an unchanged document.
            self.editor = next;
            return Ok(());
        }
        self.commit_editor(next)
    }
    /// Undo or redo one history entry, including any file moves it recorded.
    pub fn change_history(&mut self, base_revision: u64, redo: bool) -> Result<(), String> {
        let id = self.editor.next_history_id(redo);
        let mut next = self.editor.clone();
        if redo {
            next.redo(base_revision)?;
        } else {
            next.undo(base_revision)?;
        }
        if let Some(batch) = id.and_then(|id| self.asset_history.get(&id).cloned()) {
            crate::asset_files::commit(self, next, &batch, redo)
        } else {
            self.commit_editor(next)
        }
    }
    pub fn commit_editor(&mut self, next: Editor) -> Result<(), String> {
        if next.revision == self.editor.revision {
            return Ok(());
        }
        if crate::asset_files::has_marker(&self.root)? {
            self.save()?;
        }
        self.commit_file_document(next)
    }

    pub fn commit_file_document(&mut self, next: Editor) -> Result<(), String> {
        if self.recovery_conflict {
            return Err(RECOVERY_CONFLICT.into());
        }
        for (id, texture) in &next.project.textures {
            if self.editor.project.textures.get(id) != Some(texture) {
                crate::assets::texture_bytes(&self.root, texture)?;
            }
        }
        let record = Recovery {
            project: next.project.clone(),
            revision: next.revision,
            baseline: self.baseline.clone(),
        };
        write_recovery(&confined(&self.root, RECOVERY, true)?, &record)?;
        self.asset_history.retain(|id, _| next.retains_history(*id));
        self.editor = next;
        Ok(())
    }
    pub fn save(&mut self) -> Result<(), String> {
        if self.recovery_conflict {
            return Err(RECOVERY_CONFLICT.into());
        }
        crate::asset_files::verify_marker(&self.root, self.editor.project.id, self.editor.revision)?;
        let project = &self.editor.project;
        let files = project_files(project, self.baseline.contains_key("scenes/graph.json"))?;
        // Any backup an interrupted save made. Files an older build's interrupted save
        // already rewrote are still in its schema, so the backup takes the files as they
        // are now.
        let (mut before, mut backup) = match pending_save(&self.root)? {
            Some(PendingSave::Journal(journal)) => {
                if journal.project.id != project.id {
                    return Err("Pending save belongs to another project".into());
                }
                let actual = checked_baseline(&self.root, &journal.before, Some(&journal.after))
                    .map_err(save_advice)?;
                (actual, journal.backup)
            }
            _ => (
                checked_baseline(&self.root, &self.baseline, None).map_err(save_advice)?,
                None,
            ),
        };
        let originals = before.clone();
        let dropped = dropped_files(&self.root);
        let mut after = BTreeMap::new();
        let mut targets = BTreeSet::new();
        for (relative, bytes) in &files {
            let path = confined(&self.root, relative, false)?;
            if !targets.insert(path.clone()) {
                return Err(format!(
                    "Project files share the same destination: {relative}"
                ));
            }
            let expected = digest(bytes);
            if !before.contains_key(relative) {
                let actual = file_hash(&path)?;
                // Redo may reattach an identical script already written before Undo, and
                // Undo may bring back a file an earlier save dropped.
                if actual != "missing"
                    && actual != expected
                    && dropped.get(relative) != Some(&actual)
                {
                    return Err(format!("Untracked file already exists: {relative}"));
                }
                before.insert(relative.clone(), actual);
            }
            after.insert(relative.clone(), expected);
        }
        let mut created = None;
        if let (Some(from), None) = (self.migrated_from, &backup) {
            let folder = back_up_old_schema(&self.root, project.id, from, &originals)?;
            created = Some(folder.clone());
            backup = Some(folder);
        }
        let journal = SaveJournal {
            project: project.clone(),
            revision: self.editor.revision,
            before,
            after,
            backup,
        };
        let pending = confined(&self.root, PENDING_SAVE, true)?;
        write_recovery(&pending, &journal).inspect_err(|_| {
            // No journal records the new backup, so the next attempt makes another.
            if let Some(dir) = created
                .as_deref()
                .and_then(|f| confined(&self.root, f, false).ok())
            {
                let _ = fs::remove_dir_all(dir);
            }
        })?;
        crate::asset_files::clear_marker(&self.root)?;
        for (relative, bytes) in &files {
            let path = confined(&self.root, relative, true)?;
            let actual = file_hash(&path)?;
            if actual != journal.after[relative] {
                if actual != journal.before[relative] {
                    return Err(format!("External file changed during save: {relative}"));
                }
                atomic_write(&path, bytes)?;
            }
        }
        for scene in std::iter::once(&project.scene).chain(&project.flow.scenes) {
            if let Some(world) = self.worlds.get_mut(&scene.id) {
                world.save_scene(scene)?;
            }
        }
        update_dropped_files(&self.root, &dropped, &journal)?;
        self.baseline = journal.after;
        let recovery = confined(&self.root, ".mir/recovery/session.json", false)?;
        if recovery.exists() {
            fs::remove_file(recovery).map_err(|e| e.to_string())?;
        }
        fs::remove_file(pending).map_err(|e| e.to_string())?;
        self.editor.saved_revision = self.editor.revision;
        self.recovered = false;
        self.migrated_from = None;
        Ok(())
    }
}

#[cfg(any(test, feature = "test-support"))]
pub fn legacy_icon_fixture() -> mir_engine::GameIcon {
    // The legacy editor embedded a normalized, uncompressed 32-bit DIB in its ICO container.
    let mut data = vec![0; 70];
    data[2] = 1;
    data[4] = 1;
    data[6] = 1;
    data[7] = 1;
    data[10] = 1;
    data[12] = 32;
    data[14..18].copy_from_slice(&48u32.to_le_bytes());
    data[18..22].copy_from_slice(&22u32.to_le_bytes());
    data[22..26].copy_from_slice(&40u32.to_le_bytes());
    data[26..30].copy_from_slice(&1i32.to_le_bytes());
    data[30..34].copy_from_slice(&2i32.to_le_bytes());
    data[34] = 1;
    data[36] = 32;
    data[62..66].copy_from_slice(&[30, 20, 10, 255]);
    mir_engine::GameIcon {
        name: "original-image.png".into(),
        data,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mir_editor_core::{Edit, Transaction};
    #[test]
    fn sheet_metadata_and_cropped_sprites_survive_history_recovery_and_disk_save() {
        use mir_engine::texture::{SpriteSheet, TextureRegion};

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("sheet");
        let mut project = Project::new("Sheet".into(), "empty").unwrap();
        project.scene.entities.push(mir_engine::Entity::sprite("Pose", [0.; 3], [1.; 3], [1.; 4]));
        let mut session = ProjectSession::create(&root, project).unwrap();
        let manifest = root.join("mir.project.toml");
        assert!(!fs::read_to_string(&manifest).unwrap().contains("sprite_sheets"));
        let bytes = include_bytes!("../../mir-engine/tests/fixtures/sprite.png");
        let (id, texture) = crate::assets::stage_texture(&session, "sheet.png", bytes).unwrap();
        let rect = TextureRegion { x: texture.width - 1, y: texture.height - 1, width: 1, height: 1 };
        let sheet = SpriteSheet::Named { regions: BTreeMap::from([("눈.오른쪽".into(), rect)]) };
        let mut entity = session.editor.project.scene.entities[0].clone();
        let visual = entity.visual.as_mut().unwrap();
        visual.texture = Some(id);
        visual.region = Some(rect);
        let tx = Transaction {
            project_id: session.editor.project.id,
            base_revision: session.editor.revision,
            request_id: Uuid::new_v4(),
            label: "Select one texel".into(),
            operations: vec![
                Edit::RegisterTexture { id, texture },
                Edit::SetSpriteSheet { texture: id, sheet: Some(sheet.clone()) },
                Edit::Update { entity },
            ],
        };
        session.apply_transaction(&tx).unwrap();
        let after = session.editor.project.clone();
        session.change_history(session.editor.revision, false).unwrap();
        assert!(session.editor.project.sprite_sheets.is_empty());
        assert!(session.editor.project.textures.is_empty());
        session.change_history(session.editor.revision, true).unwrap();
        assert_eq!(session.editor.project, after);
        drop(session);
        // The recovery journal must preserve the selection before any manual save.
        let mut recovered = ProjectSession::open(&root).unwrap();
        assert!(recovered.recovered);
        assert_eq!(recovered.editor.project, after);
        recovered.save().unwrap();
        drop(recovered);
        let saved = ProjectSession::open(&root).unwrap();
        assert!(!saved.recovered);
        assert_eq!(saved.editor.project, after);
        assert_eq!(saved.editor.project.sprite_sheets[&id].named("눈.오른쪽").unwrap(), rect);
        // Use the canonical root the host passes to the export pipeline.
        // Windows can spell the temporary directory differently after opening it.
        let game = crate::assets::game_package(&saved.root, &saved.editor.project).unwrap();
        assert_eq!(game.texture_bytes(id).unwrap().as_slice(), bytes);
        assert_eq!(game.project.sprite_sheets[&id], sheet);
        assert_eq!(game.project.scene.entities[0].visual.as_ref().unwrap().region, Some(rect));
    }

    #[test]
    fn manifest_roundtrips_empty_secondary_and_named_action_binding_slots() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("controls");
        let mut project = Project::new("Controls".into(), "scene-flow-2d").unwrap();
        project.settings.bindings.0[0].keys = [Some("KeyJ".into()), None];
        project.settings.bindings.add("interact").unwrap();
        project.settings.bindings.0.last_mut().unwrap().keys[1] = Some("KeyE".into());
        project.settings.bindings.add("map").unwrap();
        let map = project.settings.bindings.0.last_mut().unwrap();
        for (index, key) in [(1, "KeyM"), (2, "F1"), (3, "MetaLeft"), (4, "PadAxis:LeftStickY+")] {
            map.set_source(index, Some(key.into()));
        }
        map.deadzone = 300;
        let expected = project.settings.clone();
        drop(ProjectSession::create(&root, project).unwrap());
        let manifest = std::fs::read_to_string(root.join("mir.project.toml")).unwrap();
        assert!(manifest.contains(
            "deadzone = 300\nname = \"map\"\nsources = [\n    \"\",\n    \"KeyM\",\n    \"F1\",\n    \"MetaLeft\",\n    \"PadAxis:LeftStickY+\",\n]"
        ));
        assert_eq!(
            ProjectSession::open(&root).unwrap().editor.project.settings,
            expected
        );
    }
    #[test]
    fn catalog_size_is_checked_before_replacing_the_saved_manifest_or_draft() {
        use mir_engine::localization::{GameLanguage, Message};

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("catalog");
        let mut project = Project::new("Localized".into(), "empty").unwrap();
        project.scripts.insert("scripts/a.rs".into(), "// Source".into());
        let mut session = ProjectSession::create(&root, project).unwrap();
        let extend = |session: &mut ProjectSession, range: std::ops::RangeInclusive<u128>| {
            let mut settings = session.editor.project.settings.clone();
            for n in range {
                settings.localization.messages.insert(Uuid::from_u128(n), Message {
                    key: format!("line.{n}"),
                    translations: BTreeMap::from([
                        (GameLanguage::English, "x".repeat(256)),
                        (GameLanguage::Korean, "한".repeat(256)),
                        (GameLanguage::Japanese, "日".repeat(256)),
                    ]),
                });
            }
            apply(session, vec![Edit::UpdateSettings { settings }]);
        };
        extend(&mut session, 1..=3800);
        session.save().unwrap();
        let saved = fs::read(root.join(MANIFEST)).unwrap();
        assert!(saved.len() > 4 * 1024 * 1024);
        // Each replacement adds one UTF-8 byte. Fill the remaining space so a
        // normal asset rename, by itself, would tip the manifest over its limit.
        let mut extra = MAX_OWNED_FILE_BYTES as usize - saved.len();
        let mut settings = session.editor.project.settings.clone();
        for message in settings.localization.messages.values_mut() {
            let n = extra.min(256);
            if n == 0 {
                break;
            }
            let text = message.translations.get_mut(&GameLanguage::English).unwrap();
            text.replace_range(..n, &"é".repeat(n));
            extra -= n;
        }
        assert_eq!(extra, 0);
        apply(&mut session, vec![Edit::UpdateSettings { settings }]);
        session.save().unwrap();
        let saved = fs::read(root.join(MANIFEST)).unwrap();
        assert_eq!(saved.len() as u64, MAX_OWNED_FILE_BYTES);
        let expected = session.editor.project.settings.clone();
        let rename = crate::asset_files::AssetOperation::Rename {
            path: "scripts/a.rs".into(),
            name: "longer.rs".into(),
        };
        let error = crate::asset_files::apply(&mut session, rename).unwrap_err();
        assert!(error.contains("8 MiB project manifest"), "{error}");
        assert!(root.join("scripts/a.rs").is_file());
        assert!(!root.join("scripts/longer.rs").exists());
        assert!(!crate::asset_files::has_marker(&session.root).unwrap());
        assert!(!root.join(RECOVERY).exists());
        drop(session);
        let mut session = ProjectSession::open(&root).unwrap();
        assert_eq!(session.editor.project.settings, expected);

        extend(&mut session, 3801..=4400);
        let draft = fs::read(root.join(RECOVERY)).unwrap();
        assert!(session.save().unwrap_err().contains("8 MiB project manifest"));
        assert_eq!(fs::read(root.join(MANIFEST)).unwrap(), saved);
        assert_eq!(fs::read(root.join(RECOVERY)).unwrap(), draft);
        assert!(!root.join(PENDING_SAVE).exists());
        session.change_history(session.editor.revision, false).unwrap();
        session.save().unwrap();
        drop(session);
        assert_eq!(ProjectSession::open(&root).unwrap().editor.project.settings, expected);
    }
    #[test]
    fn reload_tracks_the_original_bytes_and_rejects_intervening_edits() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("flow");
        let mut project = Project::new("Route".into(), "scene-flow-2d").unwrap();
        let script = "scripts/a.rs";
        project.scripts.insert(script.into(), "// one".into());
        let mut session = ProjectSession::create(&root, project).unwrap();
        let mut hashes = BTreeMap::new();
        let (snapshot, graph, _) =
            read_project_snapshot(&session.root, None, Some(&mut hashes)).unwrap();
        assert!(graph);
        assert_eq!(hashes, project_hashes(&session.root, &snapshot, graph).unwrap());
        // Even semantically identical files must conflict after a rename.
        let manifest = root.join(MANIFEST);
        let mut bytes = fs::read(&manifest).unwrap();
        bytes.extend_from_slice(b"\n# resaved\n");
        atomic_write(&manifest, &bytes).unwrap();
        assert!(checked_baseline(&session.root, &hashes, None).is_err());
        assert!(session.refresh_saved_files().unwrap());
        assert_eq!(session.baseline[MANIFEST], digest(&bytes));
        let revision = session.editor.revision;
        let scene = fs::read(root.join(SCENE)).unwrap();
        fs::write(root.join(SCENE), "{").unwrap();
        fs::write(root.join(script), "// two").unwrap();
        assert!(session.refresh_saved_files().is_err());
        assert_eq!(session.editor.revision, revision);
        assert_eq!(session.editor.project.scripts[script], "// one");
        fs::write(root.join(SCENE), scene).unwrap();
        assert!(session.refresh_saved_files().unwrap());
        assert_eq!(session.editor.project.scripts[script], "// two");
        assert!(!session.refresh_saved_files().unwrap());
    }

    #[test]
    fn scene_graph_save_reopen_and_undo_preserve_start_and_loading_scene() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("flow");
        let p = Project::new("Route".into(), "scene-flow-2d").unwrap();
        let link = p.flow.links[0].clone();
        let mut session = ProjectSession::create(&root, p).unwrap();
        apply(&mut session, vec![Edit::SelectScene { id: link.to }]);
        let revision = session.editor.revision;
        session.editor.undo(revision).unwrap();
        assert_eq!(session.editor.project.scene.id, link.from);
        let revision = session.editor.revision;
        session.editor.redo(revision).unwrap();
        session.save().unwrap();
        drop(session);
        let reopened = ProjectSession::open(&root).unwrap();
        let doc = &reopened.editor.project;
        assert_eq!(doc.scene.id, link.to);
        assert_eq!(doc.flow.links[0], link);
        assert_eq!(
            mir_engine::runtime::Runtime::new(doc)
                .unwrap()
                .active_scene()
                .id,
            link.from
        );
    }
    #[test]
    fn save_schema_and_migrations_survive_manifest_and_package() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("save-schema");
        let mut project = Project::new("Save schema".into(), "empty").unwrap();
        let previous = uuid::Uuid::new_v4();
        let current = uuid::Uuid::new_v4();
        project.settings.game_variables.insert(current, mir_engine::gameplay::Variable {
            name: "Progress".into(), initial: 0.,
        });
        project.settings.save = Some(serde_json::from_value(serde_json::json!({
            "version": 2, "variables": [current],
            "migrations": [{"from": 1, "rename_variables": {previous.to_string(): current}}]
        })).unwrap());
        let expected = project.settings.save.clone();
        drop(ProjectSession::create(&root, project).unwrap());
        let reopened = ProjectSession::open(&root).unwrap().editor.project;
        assert_eq!(reopened.settings.save, expected);
        let package = mir_engine::package::GamePackage::new(reopened);
        let bytes = serde_json::to_vec(&package).unwrap();
        let decoded: mir_engine::package::GamePackage = serde_json::from_slice(&bytes).unwrap();
        decoded.validate().unwrap();
        assert_eq!(decoded.project.settings.save, expected);
    }

    #[test]
    fn prefabs_save_as_composition_files_and_reopen_with_their_instances() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("prefabs");
        let mut project = Project::new("Prefabs".into(), "empty").unwrap();
        let mut root_node = mir_engine::Entity::empty("Lamp", [0.; 3]);
        root_node.group = true;
        let mut bulb = mir_engine::Entity::sprite("Bulb", [0., 1., 0.], [1.; 3], [1., 0., 0., 1.]);
        bulb.parent = Some(root_node.id);
        let prefab = Uuid::from_u128(0x1a3b);
        project.prefabs.insert(
            prefab,
            mir_engine::Prefab {
                id: prefab,
                name: "Lamp".into(),
                max_instances: 2,
                entities: vec![root_node, bulb],
            },
        );
        let mut session = ProjectSession::create(&root, project).unwrap();
        apply(
            &mut session,
            vec![Edit::PlacePrefab {
                prefab,
                root_id: Uuid::from_u128(0x99),
                transform: Default::default(),
                parent: None,
            }],
        );
        session.save().unwrap();
        let expected = session.editor.project.clone();
        drop(session);
        let file = root.join(prefab_path(prefab));
        assert!(
            fs::read_to_string(&file)
                .unwrap()
                .contains("\"max_instances\": 2")
        );
        assert!(
            fs::read_to_string(root.join("mir.project.toml"))
                .unwrap()
                .contains(&prefab.to_string())
        );
        let mut session = ProjectSession::open(&root).unwrap();
        assert_eq!(session.editor.project.prefabs, expected.prefabs);
        assert_eq!(
            session.editor.project.scene.entities,
            expected.scene.entities
        );
        assert!(
            session
                .editor
                .project
                .scene
                .entities
                .iter()
                .all(|e| e.prefab.as_ref().is_some_and(|link| link.prefab == prefab))
        );
        assert_eq!(
            crate::asset_files::prefab_id(&prefab_path(prefab), &session.editor.project),
            Some(prefab)
        );
        // Deleting the prefab unlinks its instances and drops it from the manifest; the
        // file stays as a loose file and the project still opens.
        apply(&mut session, vec![Edit::DeletePrefab { id: prefab }]);
        session.save().unwrap();
        drop(session);
        assert!(file.is_file());
        let reopened = ProjectSession::open(&root).unwrap();
        assert!(reopened.editor.project.prefabs.is_empty());
        assert_eq!(reopened.editor.project.scene.entities.len(), 2);
        drop(reopened);
        // A prefab file whose ID does not match its name is refused.
        let manifest = fs::read_to_string(root.join("mir.project.toml")).unwrap();
        let other = Uuid::from_u128(0x1a3c);
        fs::copy(&file, root.join(prefab_path(other))).unwrap();
        let manifest = format!("prefabs = [\"{other}\"]\n{manifest}");
        fs::write(root.join("mir.project.toml"), manifest).unwrap();
        let error = ProjectSession::open(&root).err().unwrap();
        assert!(error.contains(&prefab_path(other)), "{error}");
    }

    fn nightwatch_motion_project() -> (PathBuf, Project) {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/nightwatch-harbour")
            .canonicalize()
            .unwrap();
        let doc: Manifest =
            toml::from_str(&fs::read_to_string(root.join("mir.project.toml")).unwrap()).unwrap();
        let mut project = Project::new(doc.name, "empty").unwrap();
        project.scene = serde_json::from_slice(&fs::read(root.join(doc.scene)).unwrap()).unwrap();
        project.settings = doc.settings;
        project.textures = doc.textures;
        project.sprite_sheets = doc.sprite_sheets;
        (root, project)
    }

    #[test]
    fn harbour_camera_eases_through_a_dash_and_keeps_the_hud_pickable() {
        use mir_engine::runtime::{Input, Runtime};
        let (_, mut p) = nightwatch_motion_project();
        let index = |name: &str| {
            p.scene
                .entities
                .iter()
                .position(|e| e.name == name)
                .unwrap()
        };
        let (sky, bed, deck, button) = (
            index("Estuary sky"),
            index("Channel bed"),
            index("Landing"),
            index("Harbour settings"),
        );
        let mut rt = Runtime::new(&p).unwrap();
        let start = rt.play_camera().unwrap();
        assert_eq!(
            start.center[..2],
            p.scene.entities[0].transform.position[..2]
        );
        let screen_x = |scene: &mir_engine::Scene, i: usize, camera_x: f32| {
            scene.entities[i].transform.position[0] - camera_x
        };
        let initial = rt.presentation_snapshot();
        let mut max_lag = 0_f32;
        let mut mid_lag = 0.;
        for tick in 1..=130 {
            rt.step(
                1. / 60.,
                Input {
                    move_x: if tick <= 12 { 1. } else { 0. },
                    jump: tick == 1,
                    dash: tick == 5,
                    ..Default::default()
                },
            );
            let scene = rt.presentation_snapshot();
            let camera = rt.play_camera().unwrap();
            let lag = scene.entities[0].transform.position[0] - camera.center[0];
            max_lag = max_lag.max(lag.abs());
            if tick == 23 {
                mid_lag = lag;
            }
            let travel = camera.center[0] - start.center[0];
            for (i, ratio) in [(sky, 0.2), (bed, 0.55), (deck, 1.), (button, 0.)] {
                let shift =
                    screen_x(&scene, i, camera.center[0]) - screen_x(&initial, i, start.center[0]);
                assert!((shift + ratio * travel).abs() < 2e-5);
            }
            let position = scene.entities[button].transform.position;
            let x = 320. + (position[0] - camera.center[0]) * 180. / camera.zoom;
            let y = 180. - (position[1] - camera.center[1]) * 180. / camera.zoom;
            assert_eq!(
                camera.pick(&scene, x, y, 640., 360.),
                Some(scene.entities[button].id.to_string())
            );
        }
        let last = rt.snapshot().entities[0].transform.position;
        let center = rt.play_camera().unwrap().center;
        assert!(
            max_lag > 0.6 && max_lag < 2.7 && mid_lag > 0.1,
            "lag {max_lag} / {mid_lag}"
        );
        assert!((center[0] - last[0]).abs() < 0.01);
        assert_eq!(
            rt.snapshot().entities[sky].transform,
            p.scene.entities[sky].transform
        );
        p.scene.player_camera = None;
        for e in &mut p.scene.entities {
            e.camera = None;
        }
        let fixed = Runtime::new(&p).unwrap();
        assert!(fixed.play_camera().is_none());
        let mut presented = fixed.presentation_snapshot();
        let world = fixed.snapshot();
        assert_eq!(
            world.entities[button].transform,
            p.scene.entities[button].transform
        );
        assert_ne!(
            presented.entities[button].transform,
            world.entities[button].transform
        );
        presented.entities[button] = world.entities[button].clone();
        assert_eq!(presented, world);
    }

    #[test]
    fn harbour_deck_steps_and_water_crossings_follow_the_listener() {
        use mir_engine::runtime::{Input, Runtime};
        let (root, project) = nightwatch_motion_project();
        let package = crate::assets::game_package(&root, &project).unwrap();
        let water = project
            .scene
            .entities
            .iter()
            .filter_map(|e| e.audio_volume)
            .find(|v| v.enter.is_some())
            .unwrap();
        let foot = project
            .scene
            .entities
            .iter()
            .find_map(|e| e.audio_volume?.step)
            .unwrap();
        let wet = project
            .scene
            .entities
            .iter()
            .find_map(|e| e.audio_volume?.wet_step)
            .unwrap();
        for id in [foot, wet, water.enter.unwrap(), water.exit.unwrap()] {
            let s = project
                .scene
                .entities
                .iter()
                .find(|e| e.id == id)
                .unwrap()
                .sound
                .as_ref()
                .unwrap();
            assert!(!s.autoplay);
            let bytes = package.sound_bytes(s.source.as_ref().unwrap()).unwrap();
            assert_eq!(&bytes[..4], b"RIFF");
        }
        let mut rt = Runtime::new(&project).unwrap();
        let mut heard = vec![];
        let mut submerged = false;
        let mut advance = |rt: &mut Runtime, x: f32, jump: bool, n: usize| {
            for _ in 0..n {
                rt.step(
                    1. / 60.,
                    Input {
                        move_x: x,
                        jump,
                        ..Default::default()
                    },
                );
                let mix = rt.listener_mix();
                if mix.cutoff_hz == water.cutoff_hz {
                    submerged = true;
                    assert_eq!(mix.playback_rate, water.playback_rate);
                } else {
                    assert_eq!((mix.cutoff_hz, mix.playback_rate), (0., 1.));
                }
                heard.extend(mix.cues.iter().map(|cue| cue.sound));
            }
        };
        advance(&mut rt, 0., false, 30);
        advance(&mut rt, 1., false, 42);
        advance(&mut rt, 0., false, 480);
        advance(&mut rt, 0., true, 18);
        advance(&mut rt, -1., false, 37);
        advance(&mut rt, 0., false, 60);
        assert!(submerged);
        let entry = heard
            .iter()
            .position(|id| Some(*id) == water.enter)
            .unwrap();
        let exit = heard
            .iter()
            .rposition(|id| Some(*id) == water.exit)
            .unwrap();
        assert!(entry >= 1 && exit > entry, "{heard:?}");
        assert!(heard[..entry].iter().all(|id| *id == foot));
        assert_eq!(
            heard[entry..=exit],
            [water.enter.unwrap(), water.exit.unwrap()]
        );
        assert_eq!(rt.listener_mix().playback_rate, 1.);
        let mut wet_gains = vec![];
        let mut dry_after = 0;
        for tick in 0..360 {
            // Pace a short section of the same pier while the soles dry.
            let x = if tick / 14 % 2 == 0 { 1. } else { -1. };
            rt.step(
                1. / 60.,
                Input {
                    move_x: x,
                    ..Default::default()
                },
            );
            let cues = &rt.listener_mix().cues;
            if let Some(layer) = cues.iter().find(|c| c.sound == wet) {
                assert!(cues.iter().any(|c| c.sound == foot));
                assert!(tick < (water.drying_seconds * 60.) as usize);
                wet_gains.push(layer.gain);
            } else if tick >= 240 && cues.iter().any(|c| c.sound == foot) {
                dry_after += 1;
            }
        }
        assert!(
            wet_gains.len() >= 3 && wet_gains.windows(2).all(|g| g[1] < g[0]),
            "{wet_gains:?}"
        );
        assert!(dry_after > 2);
        for _ in 0..120 {
            rt.step(1. / 60., Default::default());
            assert!(rt.listener_mix().cues.is_empty());
        }
    }
    #[test]
    fn harbour_water_lifts_gently_and_a_single_water_jump_reaches_the_pier() {
        use mir_engine::runtime::{Input, Runtime};
        let (_, project) = nightwatch_motion_project();
        let y = |rt: &Runtime| rt.snapshot().entities[0].transform.position[1];
        let step = |rt: &mut Runtime, x, jump| {
            rt.step(
                1. / 60.,
                Input {
                    move_x: x,
                    jump,
                    ..Default::default()
                },
            )
        };
        let mut rt = Runtime::new(&project).unwrap();
        for _ in 0..20 {
            step(&mut rt, 0., false);
        }
        for _ in 0..42 {
            step(&mut rt, 1., false);
        }
        let mut lowest = y(&rt);
        let mut fastest_rise = 0f32;
        for _ in 0..480 {
            let before = y(&rt);
            step(&mut rt, 0., false);
            lowest = lowest.min(y(&rt));
            fastest_rise = fastest_rise.max((y(&rt) - before) * 60.);
        }
        let surface = y(&rt);
        assert!(
            lowest < -1.6 && (surface + 1.17).abs() < 0.04,
            "{lowest} .. {surface}"
        );
        assert!(
            (0.3..0.8).contains(&fastest_rise),
            "passive rise {fastest_rise}"
        );
        step(&mut rt, 0., true);
        assert!(y(&rt) > surface + 0.09);
        for _ in 0..16 {
            step(&mut rt, 0., false);
        }
        let in_air = y(&rt);
        step(&mut rt, 0., true);
        assert!(
            y(&rt) - in_air < 0.06,
            "airborne re-press from {in_air} to {:?}, starting at {surface}",
            rt.snapshot().entities[0].transform.position
        );
        for _ in 0..37 {
            step(&mut rt, -1., true);
        }
        let deck = y(&rt);
        for _ in 0..60 {
            step(&mut rt, 0., true);
        }
        assert!(
            (deck + 0.025).abs() < 0.001 && (y(&rt) - deck).abs() < 0.001,
            "landed at {deck}"
        );
    }

    #[test]
    fn harbour_water_jump_can_reverse_a_submerged_fall_before_resurfacing() {
        use mir_engine::runtime::{Input, Runtime};
        let (_, mut project) = nightwatch_motion_project();
        let mut diver = Runtime::new(&project).unwrap();
        let field = project
            .scene
            .entities
            .iter_mut()
            .find_map(|e| e.physics_field.as_mut())
            .unwrap();
        field.water_jump_speed = 0.;
        let mut passive = Runtime::new(&project).unwrap();
        let y = |rt: &Runtime| rt.snapshot().entities[0].transform.position[1];
        for tick in 0..150 {
            let submerged = y(&diver) < -1.8;
            let before = y(&diver);
            let input = Input {
                move_x: if (20..62).contains(&tick) { 1. } else { 0. },
                jump: submerged,
                ..Default::default()
            };
            diver.step(1. / 60., input.clone());
            passive.step(1. / 60., input);
            if submerged {
                assert!(y(&diver) > before + 0.08 && y(&passive) < before);
                return;
            }
        }
        panic!("Player did not enter open water");
    }
    #[test]
    fn harbour_air_trail_fades_on_water_contact_while_swimming() {
        use mir_engine::runtime::{Input, Runtime};
        let (_, mut project) = nightwatch_motion_project();
        // Clear the breakwater on an airborne dash, then descend into the tidal field.
        project.scene.entities[0].transform.position = [-5.9, 1.4, 0.2];
        let water = project
            .scene
            .entities
            .iter()
            .find(|e| e.water.is_some())
            .unwrap();
        let surface = water.transform.position[1] + water.visual.as_ref().unwrap().size[1] * 0.5;
        let player = &project.scene.entities[0];
        let half = player.visual.as_ref().unwrap().size[1] * 0.5;
        let dt = 1. / 60.;
        let lifetime = (player.emitter.as_ref().unwrap().lifetime / dt).ceil() as usize;
        let mut play = Runtime::new(&project).unwrap();
        let mut contact = None;
        let mut previous_alpha = 0.;
        for tick in 0..180 {
            let x = if tick == 0 {
                -1.
            } else if contact.is_some() {
                if tick % 30 < 15 { 0.4 } else { -0.4 }
            } else {
                0.
            };
            play.step(
                dt,
                Input {
                    move_x: x,
                    dash: tick == 0,
                    ..Default::default()
                },
            );
            let frame = play.snapshot();
            let marks = &frame.entities[project.scene.entities.len()..];
            let alpha = marks
                .iter()
                .map(|m| m.visual.as_ref().unwrap().color[3])
                .fold(0., f32::max);
            if frame.entities[0].transform.position[1] - half <= surface && contact.is_none() {
                assert!(
                    previous_alpha > 0. && alpha > 0.,
                    "entering water erased existing ink"
                );
                contact = Some(tick);
            }
            if let Some(entry) = contact {
                assert!(
                    alpha <= previous_alpha + 1e-5,
                    "swimming spawned fresh ink at tick {tick}"
                );
                if tick == entry + lifetime + 1 {
                    assert!(marks.is_empty());
                    return;
                }
            }
            previous_alpha = alpha;
        }
        panic!("The player did not enter the harbour in time to verify the fade");
    }

    #[test]
    fn harbour_underwater_dash_emits_a_burst_without_an_airborne_tail() {
        use mir_engine::runtime::{Input, Runtime};
        let (_, mut project) = nightwatch_motion_project();
        project.scene.entities[0].transform.position = [-4.8, -2.5, 0.2];
        let mut swimmer = Runtime::new(&project).unwrap();
        // A dash with follow-to-landing disabled is the reference for the burst alone.
        let player = &mut project.scene.entities[0];
        player
            .player_controller
            .as_mut()
            .unwrap()
            .platformer
            .as_mut()
            .unwrap()
            .animation
            .as_mut()
            .unwrap()
            .follow_to_landing = false;
        let dt = 1. / 60.;
        let burst = (player.dash.as_ref().unwrap().duration / dt).ceil() as usize;
        let lifetime = (player.emitter.as_ref().unwrap().lifetime / dt).ceil() as usize;
        let mut reference = Runtime::new(&project).unwrap();
        let mut saw_pose = false;
        let mut saw_ribbon = false;
        for tick in 0..=burst + lifetime + 20 {
            let input = Input {
                move_x: if tick < burst + 10 { -1. } else { 0.4 },
                dash: tick == 5,
                jump: tick == burst + 12,
                ..Default::default()
            };
            swimmer.step(dt, input.clone());
            reference.step(dt, input);
            let frame = swimmer.presentation_snapshot();
            let expected = reference.presentation_snapshot();
            let marks = &frame.entities[project.scene.entities.len()..];
            assert_eq!(
                marks,
                &expected.entities[project.scene.entities.len()..],
                "tick {tick}"
            );
            if tick < 5 || tick > 5 + burst + lifetime {
                assert!(marks.is_empty());
            }
            if (5..5 + burst).contains(&tick) {
                saw_pose |= marks
                    .iter()
                    .any(|m| m.visual.as_ref().unwrap().texture.is_some());
                saw_ribbon |= marks.iter().any(|m| m.disc_material);
            }
            if tick == 5 + burst + 1 {
                assert!(!marks.is_empty(), "burst must fade after release");
            }
        }
        assert!(saw_pose && saw_ribbon);
    }
    #[test]
    fn nightwatch_legacy_and_independent_goal_replay_match_through_restart() {
        use mir_engine::runtime::{Input, Runtime};
        let (_, mut legacy) = nightwatch_motion_project();
        // Place the existing beacon on the keeper's short jump/dash path.
        legacy.scene.entities[1].transform.position = [-2.15, 1.1, 0.1];
        assert!(legacy.scene.entities[0].goal_rule.is_none());
        let mut modern = legacy.clone();
        let actor = &mut modern.scene.entities[0];
        let rule = actor.goal_rule().unwrap();
        actor.set_goal_rule(Some(rule));
        let serialized = serde_json::to_value(&actor).unwrap();
        assert!(serialized.pointer("/components/mir.goal_rule").is_some());
        assert!(
            serialized
                .pointer("/components/mir.player_controller/platformer/goal")
                .is_none()
        );
        let spawn = actor.transform.position;
        let mut a = Runtime::new(&legacy).unwrap();
        let mut b = Runtime::new(&modern).unwrap();
        let mut won = false;
        for tick in 0..=170 {
            let input = Input {
                jump: tick == 20 || tick == 170,
                dash: tick == 27,
                move_x: if (27..170).contains(&tick) { 1. } else { 0. },
                ..Default::default()
            };
            a.step(1. / 60., input.clone());
            b.step(1. / 60., input);
            assert_eq!(a.events.current(), b.events.current());
            let old = a.snapshot();
            let new = b.snapshot();
            assert_eq!(old.entities[0].transform, new.entities[0].transform);
            assert_eq!(old.entities[2].ui, new.entities[2].ui);
            won |= new.entities[2].ui.is_some();
            if tick == 170 {
                assert_eq!(new.entities[0].transform.position, spawn);
                assert!(new.entities[2].ui.is_none());
            }
        }
        assert!(won);
    }
    #[test]
    fn aerial_ink_finishes_on_the_actual_deck_even_after_reaching_a_goal() {
        use mir_engine::runtime::{Input, Runtime};
        // Relocate the beacon onto the airborne dash path above the starting deck.
        let (_, mut project) = nightwatch_motion_project();
        project.scene.entities[1].transform.position = [-2.15, 1.1, 0.1];
        let mut play = Runtime::new(&project).unwrap();
        let mut won_y = None;
        for tick in 0..170 {
            play.step(
                1. / 60.,
                Input {
                    jump: tick == 20,
                    dash: tick == 27,
                    move_x: if tick >= 27 { 1. } else { 0. },
                    ..Default::default()
                },
            );
            let scene = play.snapshot();
            if scene.entities[2].ui.is_some() {
                won_y.get_or_insert(scene.entities[0].transform.position[1]);
            }
        }
        let scene = play.snapshot();
        let standing_y = scene.entities[0].transform.position[1];
        assert!(won_y.unwrap() > standing_y + 0.3);
        assert!((standing_y + 0.025).abs() < 0.001);
        assert_eq!(scene.entities.len(), project.scene.entities.len());
        assert_eq!(play.events.achievements().len(), 1);
    }

    #[test]
    fn keeper_motion_tracks_physics_locks_dash_facing_and_expires_ink() {
        use mir_engine::runtime::{Input, Runtime};
        let (root, mut project) = nightwatch_motion_project();
        let clips = project.scene.entities[0].motion_clips().unwrap().clone();
        let package = super::super::assets::game_package(&root, &project).unwrap();
        assert!(clips.textures().all(|id| package.textures.contains_key(id)));
        assert!(
            mir_engine::package::check_player_features(
                b"MIR_PACKAGE_V4_1 MIR_LIGHT_FIELDS_1 MIR_PLAYER_ENTITY_CAMERA_1 MIR_SCENE_AUTHORING_1",
                &project
            )
            .unwrap_err()
            .contains("animation")
        );
        let mut animated = Runtime::new(&project).unwrap();
        project.scene.entities[0]
            .player_controller
            .as_mut()
            .unwrap()
            .platformer
            .as_mut()
            .unwrap()
            .animation = None;
        let mut reference = Runtime::new(&project).unwrap();
        let tick = |rt: &mut Runtime, reference: &mut Runtime, x, jump, dash| {
            let input = Input {
                move_x: x,
                jump,
                dash,
                ..Default::default()
            };
            rt.step(1. / 60., input.clone());
            reference.step(1. / 60., input);
            let s = rt.snapshot();
            for mark in &s.entities[project.scene.entities.len()..] {
                let visual = mark.visual.as_ref().unwrap();
                let expected = if visual.texture.is_none() {
                    [1.; 3]
                } else {
                    [0.; 3]
                };
                assert_eq!(visual.color[..3], expected);
            }
            let actor = &s.entities[0];
            assert_eq!(actor.transform, reference.snapshot().entities[0].transform);
            let v = actor.visual.as_ref().unwrap();
            let frame = v.texture.unwrap();
            let left = v.flip_x;
            (s, frame, left)
        };
        let mut idle = BTreeSet::new();
        for i in 0..100 {
            let (_, id, left) = tick(&mut animated, &mut reference, 0., false, false);
            if i > 15 {
                assert!(clips.idle.contains(&id) && !left);
                idle.insert(id);
            }
        }
        assert!(idle.len() > 2);
        for x in [1., -1.] {
            let mut run = BTreeSet::new();
            for _ in 0..10 {
                let (_, id, left) = tick(&mut animated, &mut reference, x, false, false);
                assert!(clips.run.contains(&id) && left == (x < 0.));
                run.insert(id);
            }
            assert!(run.len() >= 4);
        }
        assert!(tick(&mut animated, &mut reference, 0., false, false).2);
        // Keep both full airborne dashes above the starting pier.
        for _ in 0..25 {
            tick(&mut animated, &mut reference, 1., false, false);
        }
        for x in [-1., 1.] {
            let mut air = BTreeSet::new();
            let (_, takeoff, facing) = tick(&mut animated, &mut reference, x, true, false);
            assert!(clips.jump.contains(&takeoff) && facing == (x < 0.));
            for _ in 0..6 {
                air.insert(tick(&mut animated, &mut reference, 0., false, false).1);
            }
            let mut dash_frames = BTreeSet::new();
            for i in 0..13 {
                let opposite = if i == 0 { 0. } else { -x };
                let (s, id, left) = tick(&mut animated, &mut reference, opposite, false, i == 0);
                assert!(clips.dash.contains(&id) && left == (x < 0.));
                dash_frames.insert(id);
                let ghosts: Vec<_> = s.entities[project.scene.entities.len()..]
                    .iter()
                    .filter(|e| e.visual.as_ref().unwrap().texture.is_some())
                    .collect();
                assert!(!ghosts.is_empty());
                for ghost in ghosts {
                    let v = ghost.visual.as_ref().unwrap();
                    assert_eq!(v.color[..3], [0.; 3]);
                    assert!(clips.dash.contains(&v.texture.unwrap()) && v.flip_x == left);
                    assert!(
                        (ghost.transform.position[0] - s.entities[0].transform.position[0]) * x
                            <= 0.0001
                    );
                }
            }
            assert!(dash_frames.len() >= 4);
            let mut saw_jump_echo = false;
            let mut landed = false;
            for i in 0..115 {
                let (s, id, _) = tick(&mut animated, &mut reference, 0., false, false);
                let marks = &s.entities[project.scene.entities.len()..];
                if clips.jump.contains(&id) {
                    air.insert(id);
                    saw_jump_echo |= marks.iter().any(|e| {
                        e.visual
                            .as_ref()
                            .unwrap()
                            .texture
                            .is_some_and(|t| clips.jump.contains(&t))
                    });
                } else if clips.idle.contains(&id) && !landed {
                    landed = true;
                    let actor = &s.entities[0];
                    let floor =
                        actor.transform.position[1] - actor.visual.as_ref().unwrap().size[1] * 0.5;
                    // The last sampled segment terminates at this actual support surface.
                    assert!(marks.iter().filter(|e| e.disc_material).any(|e| {
                        let end = e.transform.position[1]
                            - (e.transform.rotation[2]
                                * e.transform.rotation[3]
                                * e.visual.as_ref().unwrap().size[0])
                                .abs();
                        (end - floor).abs() < 0.015
                    }));
                }
                if i == 114 {
                    assert!(clips.idle.contains(&id));
                    assert!(marks.is_empty());
                }
            }
            assert!(saw_jump_echo && landed);
            assert!(air.len() >= 3);
        }
    }

    #[test]
    fn shared_material_and_scene_production_survive_reopen_and_bake() {
        use mir_engine::{
            Entity, package::GamePackage,
            material::{MaterialAsset, MaterialGraph, MaterialInput, PostEffect},
        };
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("production");
        let mut project = Project::new("Production".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let mut sprite = Entity::sprite("Panel", [0.; 3], [1.; 3], [1.; 4]);
        project.scene.entities.push(sprite.clone());
        let mut session = ProjectSession::create(&root, project.clone()).unwrap();
        let id = Uuid::new_v4();
        let mut mix = mir_engine::audio_mix::Mix::default();
        mix.music.gain = 0.5;
        sprite.visual.as_mut().unwrap().material_asset = Some(id);
        let tx = Transaction {
            project_id: project.id,
            base_revision: session.editor.revision,
            request_id: Uuid::new_v4(),
            label: "Production setup".into(),
            operations: vec![
                Edit::SetMaterialAsset {
                    id,
                    asset: Some(MaterialAsset {
                        name: "Panel".into(),
                        surface: Default::default(),
                        texture: None,
                        program: None,
                        graph: Some(MaterialGraph {
                            nodes: Vec::new(),
                            output: [MaterialInput::Blue, MaterialInput::Green, MaterialInput::Red],
                        }),
                    }),
                },
                Edit::Update { entity: sprite },
                Edit::SetSceneProduction {
                    scene: project.scene.id,
                    post_process: vec![PostEffect::Invert],
                    audio_mix: mix.clone(),
                },
            ],
        };
        session.editor.apply(&tx).unwrap();
        session.save().unwrap();
        drop(session);
        let reopened = ProjectSession::open(&root).unwrap();
        assert!(reopened.editor.project.settings.materials.contains_key(&id));
        assert_eq!(reopened.editor.project.scene.audio_mix, mix);
        use mir_engine::runtime::{Runtime, checkpoint};
        let authored = &reopened.editor.project;
        let runtime = Runtime::new(authored).unwrap();
        let game_id = checkpoint::game_id(authored).unwrap();
        let mut encoder = checkpoint::Encoder::new(authored);
        let bytes = encoder.encode(&game_id, 1, &checkpoint::Trace::default(), &runtime).unwrap();
        checkpoint::restore(authored, &game_id, bytes).unwrap();
        drop(reopened);
        let output = temp.path().join("game.json");
        crate::compiler::compile_saved_project(&root, &output).unwrap();
        let package = GamePackage::from_json(&std::fs::read(output).unwrap()).unwrap();
        assert!(package.project.settings.materials.is_empty());
        let sprite = package.project.scene.entities[0].visual.as_ref().unwrap();
        assert!(sprite.material_asset.is_none());
        assert_eq!(sprite.material_program.as_ref().unwrap().source(), "out b g r");
        assert_eq!(package.project.scene.post_process, [PostEffect::Invert]);
        assert_eq!(package.project.scene.audio_mix, mix);
    }

    #[test]
    fn game_title_icon_and_capacities_round_trip_without_external_icon_file() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("settings");
        let mut project = Project::new("Project".into(), "empty").unwrap();
        project.settings = ProjectSettings {
            materials: Default::default(),
            state_tables: Default::default(),
            localization: Default::default(),
            game_icons: Default::default(),
            bindings: Default::default(),
            editor_grid_2d: Some(0.25),
            game_title: "별도의 게임 타이틀".into(),
            icon: Some(legacy_icon_fixture()),
            two_dimensional: true,
            light_limit: 4,
            max_entities: 9,
            max_components: 4,
            max_systems: 2,
            max_component_instances: Default::default(),
            game_variables: Default::default(),
            save_game_progress: false,
            save: None,
            ui_fonts: Vec::new(),
            script_limits: mir_engine::ScriptLimits {
                fuel_per_callback: 400_000,
                memory_bytes: 4 * 1024 * 1024,
                commands_per_callback: 512,
                consecutive_traps: 7,
            },
            time: mir_engine::time::TimeSettings {
                timers: 8,
                tweens: 16,
            },
            physics: mir_engine::PhysicsSettings {
                version: mir_engine::PhysicsVersion::V2,
                ..Default::default()
            },
        };
        let session = ProjectSession::create(&root, project.clone()).unwrap();
        drop(session);
        assert!(!root.join("original-image.png").exists());
        let reopened = ProjectSession::open(&root).unwrap();
        assert_eq!(reopened.editor.project, project);
    }
    #[test]
    fn localization_survives_undo_save_and_package_playback() {
        use mir_engine::localization::{GameLanguage, Message};
        use mir_engine::package::{GamePackage, PLAYER_LOCALIZATION, PLAYER_UI_GROUP_CAPABILITY, check_player_features};
        use mir_engine::runtime::Runtime;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("localized");
        let mut p = Project::new("Messages".into(), "empty").unwrap();
        let label = mir_engine::Entity::ui_control(mir_engine::UiKind::Label, [0.; 3]);
        p.scene.entities.push(label.clone());
        let mut session = ProjectSession::create(&root, p.clone()).unwrap();
        let id = Uuid::new_v4();
        let mut settings = p.settings.clone();
        settings.localization.default_language = GameLanguage::Japanese;
        settings.localization.messages.insert(id, Message {
            key: "harbour.enter".into(),
            translations: BTreeMap::from([
                (GameLanguage::Japanese, "港へ".into()),
                (GameLanguage::English, "Enter harbour".into()),
            ]),
        });
        let mut linked = label.clone();
        linked.ui.as_mut().unwrap().translation = Some(id);
        let mut tx = Transaction {
            project_id: p.id, base_revision: 0, request_id: Uuid::new_v4(),
            label: "Localize harbour".into(),
            operations: vec![Edit::UpdateSettings { settings: settings.clone() }, Edit::Update { entity: linked }],
        };
        session.editor.apply(&tx).unwrap();
        session.editor.undo(1).unwrap();
        assert_eq!(session.editor.project, p);
        session.editor.redo(2).unwrap();
        settings.localization.messages.get_mut(&id).unwrap().key = "harbour.enter_button".into();
        tx.operations = vec![Edit::UpdateSettings { settings }];
        tx.base_revision = 3;
        tx.request_id = Uuid::new_v4();
        session.editor.apply(&tx).unwrap();

        // A used key cannot be deleted from underneath a control, even by another editor.
        tx.base_revision = 4;
        tx.request_id = Uuid::new_v4();
        tx.operations = vec![Edit::UpdateSettings { settings: p.settings.clone() }];
        assert!(session.editor.apply(&tx).is_err());
        session.save().unwrap();
        drop(session);
        let reopened = ProjectSession::open(&root).unwrap();
        let p = &reopened.editor.project;
        assert_eq!(
            p.settings.localization.messages[&id].key,
            "harbour.enter_button"
        );
        assert!(
            check_player_features(b"MIR_PACKAGE_V4_1 old player", p)
                .unwrap_err()
                .contains("localization")
        );
        let path = crate::export::game_json(p, &reopened.root).unwrap();
        let game = GamePackage::from_json(&fs::read(path).unwrap()).unwrap();
        let markers =
            format!("{PLAYER_LOCALIZATION} {PLAYER_UI_GROUP_CAPABILITY} MIR_PACKAGE_V4_1");
        check_player_features(markers.as_bytes(), &game.project).unwrap();

        for mut run in [Runtime::from_current_scene(p).unwrap(), Runtime::new(&game.project).unwrap()] {
            let caption = |run: &Runtime| run.snapshot().entities.into_iter()
                .find(|e| e.id == label.id).unwrap().ui.unwrap().caption;
            assert_eq!(caption(&run), "港へ");
            run.options.language = GameLanguage::English;
            assert_eq!(caption(&run), "Enter harbour");
            run.options.language = GameLanguage::Korean;
            assert_eq!(caption(&run), "港へ");
        }
    }

    #[test]
    fn custom_components_and_systems_round_trip_through_manifest_and_scene() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("custom");
        let mut project = Project::new("Custom".into(), "starter-2d").unwrap();
        project.settings.game_title = "저장한 게임 타이틀".into();
        project.settings.max_entities = 32;
        project.settings.max_components = 4;
        project.settings.max_systems = 2;
        project.components.insert(
            "Speed".into(),
            ComponentDefinition {
                fields: BTreeMap::from([
                    (
                        "value".into(),
                        mir_engine::FieldDefinition {
                            kind: mir_engine::FieldType::Number,
                            default: serde_json::json!(2.0),
                        },
                    ),
                    (
                        "label".into(),
                        mir_engine::FieldDefinition {
                            kind: mir_engine::FieldType::String,
                            default: serde_json::json!("이동"),
                        },
                    ),
                    (
                        "active".into(),
                        mir_engine::FieldDefinition {
                            kind: mir_engine::FieldType::Boolean,
                            default: serde_json::json!(true),
                        },
                    ),
                ]),
            },
        );
        project.scene.entities[0].components.insert(
            "Speed".into(),
            BTreeMap::from([
                ("value".into(), serde_json::json!(4.5)),
                ("label".into(), serde_json::json!("플레이어")),
                ("active".into(), serde_json::json!(false)),
            ]),
        );
        project.systems.push(SystemDefinition {
            name: "Move".into(),
            script: "scripts/move.rs".into(),
            query: vec!["Speed".into()],
            enabled: true,
            while_paused: false,
        });
        project.scripts.insert(
            "scripts/move.rs".into(),
            "use mir_script::prelude::*; pub fn on_update(_: &mut Game) {}".into(),
        );
        project.components.insert(
            "LargeSchema".into(),
            ComponentDefinition {
                fields: (0..24)
                    .map(|index| {
                        (
                            format!("text{index}"),
                            mir_engine::FieldDefinition {
                                kind: mir_engine::FieldType::String,
                                default: serde_json::json!("a".repeat(4096)),
                            },
                        )
                    })
                    .collect(),
            },
        );
        // Structured field types; the entity and asset defaults are null, which TOML omits.
        project.components.insert(
            "Patrol".into(),
            serde_json::from_value(serde_json::json!({"fields": {
                "offset": {"type": "vec2", "default": [0.5, -1]},
                "tint": {"type": "color", "default": [1, 0.5, 0, 1]},
                "target": {"type": "entity"},
                "cue": {"type": "asset", "asset": "sound"},
                "mode": {"type": "enum", "options": ["idle", "chase"], "default": "idle"},
                "stops": {"type": "list", "item": {"type": "number"}, "max": 4, "default": [1, 2]},
                "who": {"type": "list", "item": {"type": "entity"}, "max": 2},
            }}))
            .unwrap(),
        );
        let other = mir_engine::Entity::sprite("Other", [1., 0., 0.], [1.; 3], [1.; 4]);
        project.scene.entities[0].components.insert(
            "Patrol".into(),
            BTreeMap::from([
                ("offset".into(), serde_json::json!([2, 3])),
                ("tint".into(), serde_json::json!([0, 0, 1, 1])),
                ("target".into(), serde_json::json!(other.id.to_string())),
                ("cue".into(), serde_json::json!("sounds/hit.ogg")),
                ("mode".into(), serde_json::json!("chase")),
                ("stops".into(), serde_json::json!([])),
                (
                    "who".into(),
                    serde_json::json!([null, other.id.to_string()]),
                ),
            ]),
        );
        project.scene.entities.push(other);
        let session = ProjectSession::create(&root, project.clone()).unwrap();
        assert!(fs::metadata(root.join("mir.project.toml")).unwrap().len() > 64 * 1024);
        // The integer spellings above are kept as floats from the start, in memory as on disk.
        let mut expected = project.clone();
        expected.canonicalize_numbers();
        assert_ne!(expected, project);
        assert_eq!(session.editor.project, expected);
        drop(session);
        let reopened = ProjectSession::open(&root).unwrap();
        assert_eq!(reopened.editor.project, expected);
        assert!(!reopened.recovered);
    }
    #[test]
    fn events_round_trip_through_manifest() {
        use mir_engine::direction::{Action, Cue, Sequence, Trigger};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("events");
        let mut project = Project::new("Events".into(), "starter-2d").unwrap();
        // Entity and sound defaults are null, which TOML omits.
        project.events.insert(
            "door_bell".into(),
            serde_json::from_value(serde_json::json!({"fields": {
                "volume": {"type": "number", "default": 0.5},
                "loud": {"type": "boolean", "default": false},
                "label": {"type": "string", "default": "현관"},
                "offset": {"type": "vec2", "default": [1, -2]},
                "tint": {"type": "color", "default": [1, 0.5, 0, 1]},
                "visitor": {"type": "entity"},
                "chime": {"type": "asset", "asset": "sound"},
                "icon": {"type": "asset", "asset": "texture"},
                "room": {"type": "enum", "options": ["hall", "cellar"], "default": "cellar"},
            }}))
            .unwrap(),
        );
        project.events.insert("tick".into(), Default::default());
        project.timers.push(mir_engine::time::TimerDefinition {
            id: Uuid::new_v4(),
            name: "chime".into(),
            ticks: 90,
            repeat: true,
            clock: mir_engine::time::Clock::Real,
            event: "tick".into(),
        });
        let player = project.scene.entities[0].id;
        project.scene.sequences.push(Sequence {
            id: Uuid::new_v4(),
            name: "Ring".into(),
            trigger: Trigger::UserEvent {
                event: "door_bell".into(),
                entity: Some(player),
            },
            repeat: true,
            condition: None,
            cues: vec![Cue {
                id: Uuid::new_v4(),
                tick: 0,
                action: Action::ReleaseCamera,
            }],
            timing_constraints: Vec::new(),
            clock: Default::default(),
        });
        let session = ProjectSession::create(&root, project.clone()).unwrap();
        drop(session);
        let manifest = fs::read_to_string(root.join("mir.project.toml")).unwrap();
        assert!(
            manifest.contains("[events.door_bell.fields.room]"),
            "{manifest}"
        );
        assert!(manifest.contains("[[timers]]"), "{manifest}");
        let reopened = ProjectSession::open(&root).unwrap();
        assert_eq!(reopened.editor.project, project);
    }
    #[test]
    fn legacy_graph_event_payload_is_preserved_on_open_and_normalized_on_save() {
        use mir_engine::{
            EventEmission,
            direction::Trigger,
            game_state::Value,
            logic_graph::{Graph, LOCALS, Node, Operation},
        };

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("legacy-events");
        let mut project = Project::new("Events".into(), "starter-2d").unwrap();
        project.events.insert(
            "alarm".into(),
            serde_json::from_value(serde_json::json!({
                "fields": {"count": {"type": "number", "default": 0}}
            }))
            .unwrap(),
        );
        let entry = Uuid::new_v4();
        let emission = EventEmission {
            event: "alarm".into(),
            target: Some(project.scene.entities[0].id),
            payload: BTreeMap::from([("count".into(), serde_json::json!(7.0))]),
        };
        project.scene.logic_graphs.push(Graph {
            id: Uuid::new_v4(),
            name: "Send alarm".into(),
            trigger: Trigger::SceneStarted,
            repeat: false,
            entry,
            locals: [Value::Number(0.); LOCALS],
            nodes: vec![Node {
                id: entry,
                position: [24, 32],
                operation: Operation::EmitUserEvent(emission.clone()),
                next: None,
                otherwise: None,
            }],
            clock: Default::default(),
        });
        drop(ProjectSession::create(&root, project).unwrap());

        let scene_path = root.join(SCENE);
        let saved = fs::read(&scene_path).unwrap();
        let mut scene: serde_json::Value = serde_json::from_slice(&saved).unwrap();
        let operation = scene["logic_graphs"][0]["nodes"][0]["operation"]
            .as_object_mut()
            .unwrap();
        let payload = operation.remove("payload").unwrap();
        operation.insert("fields".into(), payload);
        let legacy = serde_json::to_vec_pretty(&scene).unwrap();
        fs::write(&scene_path, &legacy).unwrap();

        let mut opened = ProjectSession::open(&root).unwrap();
        assert_eq!(fs::read(&scene_path).unwrap(), legacy);
        assert_eq!(
            opened.editor.project.scene.logic_graphs[0].nodes[0].operation,
            Operation::EmitUserEvent(emission.clone()),
        );
        opened.save().unwrap();
        drop(opened);
        let canonical: serde_json::Value =
            serde_json::from_slice(&fs::read(&scene_path).unwrap()).unwrap();
        let operation = &canonical["logic_graphs"][0]["nodes"][0]["operation"];
        assert_eq!(operation["payload"]["count"], serde_json::json!(7.0));
        assert!(operation.get("fields").is_none());
        let reopened = ProjectSession::open(&root).unwrap();
        assert_eq!(
            reopened.editor.project.scene.logic_graphs[0].nodes[0].operation,
            Operation::EmitUserEvent(emission),
        );
        drop(reopened);

        scene["logic_graphs"][0]["nodes"][0]["operation"]["payload"] =
            serde_json::json!({"count": 8});
        let ambiguous = serde_json::to_vec_pretty(&scene).unwrap();
        fs::write(&scene_path, &ambiguous).unwrap();
        let error = ProjectSession::open(&root).err().expect("ambiguous payload");
        assert!(error.contains("duplicate field") && error.contains("payload"), "{error}");
        assert_eq!(fs::read(&scene_path).unwrap(), ambiguous);
    }

    #[test]
    fn manifest_without_events_unchanged() {
        let project = Project::new("Plain".into(), "starter-2d").unwrap();
        let files = project_files(&project, false).unwrap();
        let manifest = files
            .iter()
            .find(|(path, _)| path == "mir.project.toml")
            .map(|(_, bytes)| String::from_utf8(bytes.clone()).unwrap())
            .unwrap();
        assert!(!manifest.contains("events"), "{manifest}");
        assert!(!manifest.contains("timers"), "{manifest}");
        let json = serde_json::to_string(&project).unwrap();
        assert!(!json.contains("\"events\""));
    }
    #[test]
    fn saving_a_path_the_project_wrote_and_dropped_overwrites_its_orphan() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("orphans");
        let mut project = Project::new("Orphans".into(), "empty").unwrap();
        let id = Uuid::from_u128(0x0f01);
        let mut lamp = mir_engine::Entity::empty("Lamp", [0.; 3]);
        lamp.group = true;
        let prefab = mir_engine::Prefab {
            id,
            name: "Lamp".into(),
            max_instances: 1,
            entities: vec![lamp],
        };
        project.prefabs.insert(id, prefab.clone());
        let mut session = ProjectSession::create(&root, project).unwrap();
        let file = root.join(prefab_path(id));
        // Delete -> save -> undo -> edit -> save. Saving never deletes files, so the
        // undone prefab finds the file this project wrote before the delete.
        apply(&mut session, vec![Edit::DeletePrefab { id }]);
        session.save().unwrap();
        assert!(file.is_file());
        session
            .change_history(session.editor.revision, false)
            .unwrap();
        let renamed = mir_engine::Prefab {
            name: "Renamed".into(),
            ..prefab.clone()
        };
        apply(&mut session, vec![Edit::SetPrefab { prefab: renamed }]);
        session.save().unwrap();
        assert!(fs::read_to_string(&file).unwrap().contains("Renamed"));
        // The record of dropped files outlives the session.
        let write = |session: &mut ProjectSession, path: &str, source: &str| {
            apply(
                session,
                vec![Edit::WriteScript {
                    path: path.into(),
                    source: source.into(),
                }],
            )
        };
        write(&mut session, "scripts/a.rs", "// first\n");
        session.save().unwrap();
        session
            .change_history(session.editor.revision, false)
            .unwrap();
        session.save().unwrap();
        drop(session);
        let script = root.join("scripts/a.rs");
        assert!(script.is_file());
        let mut session = ProjectSession::open(&root).unwrap();
        write(&mut session, "scripts/a.rs", "// second\n");
        session.save().unwrap();
        assert_eq!(fs::read_to_string(&script).unwrap(), "// second\n");
        // A file this project never wrote stays protected.
        fs::write(root.join("scripts/b.rs"), "// external\n").unwrap();
        write(&mut session, "scripts/b.rs", "// mine\n");
        let error = session.save().unwrap_err();
        assert!(
            error.contains("Untracked file already exists: scripts/b.rs"),
            "{error}"
        );
        session
            .change_history(session.editor.revision, false)
            .unwrap();
        // So does an orphan that changed after the project dropped it.
        apply(&mut session, vec![Edit::DeletePrefab { id }]);
        session.save().unwrap();
        fs::write(&file, "external").unwrap();
        apply(&mut session, vec![Edit::SetPrefab { prefab }]);
        let error = session.save().unwrap_err();
        assert!(
            error.contains("Untracked file already exists: prefabs/"),
            "{error}"
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), "external");
        assert_eq!(
            fs::read_to_string(root.join("scripts/b.rs")).unwrap(),
            "// external\n"
        );
    }
    #[cfg(unix)]
    #[test]
    fn reopening_right_after_close_survives_child_processes_spawned_meanwhile() {
        use std::sync::atomic::{AtomicBool, Ordering};
        // A child forked between open and exec briefly shares the lock file description.
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let spawned = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let spawners: Vec<_> = (0..4)
            .map(|_| {
                let (stop, spawned) = (stop.clone(), spawned.clone());
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        if std::process::Command::new("true").status().is_ok() {
                            spawned.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                })
            })
            .collect();
        let refusals = (0..3000)
            .filter(|_| {
                // Each lock is dropped at the end of its statement.
                let first = lock_project(&root).is_err();
                first | lock_project(&root).is_err()
            })
            .count();
        stop.store(true, Ordering::Relaxed);
        spawners.into_iter().for_each(|h| h.join().unwrap());
        assert_eq!(refusals, 0);
        // Without children the test would pass without exercising anything.
        assert!(spawned.load(Ordering::Relaxed) > 0, "no child process was spawned");
    }
    #[cfg(unix)]
    #[test]
    fn atomic_write_creates_files_with_the_umask_and_keeps_existing_modes() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        // A plain write shows the mode the process umask gives a new file.
        let reference = temp.path().join("reference");
        fs::write(&reference, b"x").unwrap();
        let fresh = temp.path().join("fresh");
        atomic_write(&fresh, b"new").unwrap();
        assert_eq!(mode(&fresh), mode(&reference));
        let existing = temp.path().join("existing");
        fs::write(&existing, b"old").unwrap();
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o755)).unwrap();
        atomic_write(&existing, b"replaced").unwrap();
        assert_eq!(fs::read(&existing).unwrap(), b"replaced");
        assert_eq!(mode(&existing), 0o755);
    }
    #[test]
    fn rejects_concurrent_writer_and_releases_lock_on_close() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        let session =
            ProjectSession::create(&root, Project::new("Test".into(), "empty").unwrap()).unwrap();
        assert!(ProjectSession::open(&root).is_err());
        drop(session);
        assert!(ProjectSession::open(&root).is_ok());
    }
    #[test]
    fn recovers_unsaved_edits_and_refuses_external_overwrite() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        let mut p = Project::new("Test".into(), "starter-2d").unwrap();
        p.scripts.insert("scripts/player.rs".into(), crate::script_templates::ENTITY.into());
        let mut session = ProjectSession::create(&root, p).unwrap();
        let unchanged = Transaction {
            request_id: Uuid::new_v4(),
            project_id: session.editor.project.id,
            base_revision: 0,
            label: "Reapply".into(),
            operations: vec![Edit::Update {
                entity: session.editor.project.scene.entities[0].clone(),
            }],
        };
        session.apply_transaction(&unchanged).unwrap();
        assert_eq!(session.editor.revision, 0);
        assert!(!root.join(super::RECOVERY).exists());
        let mut reused = unchanged.clone();
        reused.label = "Reused ID".into();
        assert!(session.apply_transaction(&reused).is_err());
        let mut next = session.editor.clone();
        next.apply(&Transaction {
            request_id: Uuid::new_v4(),
            project_id: next.project.id,
            base_revision: 0,
            label: "Rename".into(),
            operations: vec![Edit::RenameProject {
                name: "Recovered".into(),
            }],
        })
        .unwrap();
        session.commit_editor(next).unwrap();
        session.apply_transaction(&unchanged).unwrap();
        assert_eq!(session.editor.revision, 1);
        drop(session);
        let mut reopened = ProjectSession::open(&root).unwrap();
        assert!(reopened.recovered);
        assert_eq!(reopened.editor.project.name, "Recovered");
        reopened.save().unwrap();
        fs::write(root.join("scripts/player.rs"), "// externally edited").unwrap();
        assert!(reopened.save().is_err());
    }
    #[test]
    fn empty_and_sprite_templates_survive_edit_save_reload_and_play() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("templates");
        let mut session =
            ProjectSession::create(&root, Project::new("Templates".into(), "empty").unwrap())
                .unwrap();
        let empty = mir_engine::Entity::empty("Logic", [1., 2., 0.]);
        let sprite = mir_engine::Entity::sprite("Actor", [3., 4., 0.], [1.; 3], [1.; 4]);
        apply(
            &mut session,
            vec![
                Edit::Create {
                    entity: empty.clone(),
                },
                Edit::Create {
                    entity: sprite.clone(),
                },
            ],
        );
        session.save().unwrap();
        drop(session);
        let reopened = ProjectSession::open(&root).unwrap();
        let runtime = mir_engine::runtime::Runtime::new(&reopened.editor.project).unwrap();
        assert_eq!(runtime.snapshot().entities, [empty.clone(), sprite.clone()]);
        assert!(
            empty.visual.is_none()
                && empty.body.is_none()
                && empty.script.is_none()
                && empty.components.is_empty()
        );
        assert!(sprite.visual.unwrap().shape == mir_engine::Shape::Sprite && sprite.body.is_none());
    }

    #[test]
    fn sound_clip_survives_undo_redo_and_reopen() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("test");
        let mut session =
            ProjectSession::create(&root, Project::new("Audio".into(), "empty").unwrap()).unwrap();
        let path = String::from("assets/sounds/test.ogg");
        let clip = mir_engine::SoundClip {
            start: None,
            end: Some(1.2),
            breakpoint: Some(0.6),
            looping: true,
        };
        apply(
            &mut session,
            vec![Edit::SetSoundClip {
                path: path.clone(),
                clip: clip.clone(),
            }],
        );
        session.editor.undo(session.editor.revision).unwrap();
        assert!(!session.editor.project.sound_clips.contains_key(&path));
        session.editor.redo(session.editor.revision).unwrap();
        session.save().unwrap();
        drop(session);
        assert_eq!(
            ProjectSession::open(&root)
                .unwrap()
                .editor
                .project
                .sound_clips[&path],
            clip
        );
    }
    const SCHEMA_V1_FILES: [&str; 5] = [
        "mir.project.toml",
        "scenes/main.mirscene",
        "scenes/graph.json",
        "scripts/drift.rs",
        "assets/animations/2f6978ef-66d0-58e7-960b-425c1a22e8ef.miranimset",
    ];
    // The same project as one JSON document, written by the schema version 1 writer.
    const SCHEMA_V1_JSON: &str = include_str!("../../mir-engine/tests/fixtures/schema-v1.json");

    // The same project saved by the schema version 2 writer.
    const SCHEMA_V2_JSON: &str = include_str!("../../mir-engine/tests/fixtures/schema-v2.json");

    fn schema_v1_copy(temp: &tempfile::TempDir) -> PathBuf {
        fixture_copy(temp, "schema-v1")
    }

    fn schema_v2_copy(temp: &tempfile::TempDir) -> PathBuf {
        fixture_copy(temp, "schema-v2")
    }

    fn fixture_copy(temp: &tempfile::TempDir, name: &str) -> PathBuf {
        let source = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name);
        let root = temp.path().join(name);
        for relative in SCHEMA_V1_FILES {
            let to = root.join(relative);
            fs::create_dir_all(to.parent().unwrap()).unwrap();
            fs::copy(source.join(relative), to).unwrap();
        }
        root
    }

    /// Snapshot all file bytes except the live session lock, which Windows exclusively
    /// locks against reads. Keep the lock's path so we still catch missing or extra files.
    fn folder_snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut files = BTreeMap::new();
        let mut pending = vec![root.to_owned()];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    pending.push(path);
                } else {
                    let relative = path.strip_prefix(root).unwrap();
                    let bytes = if relative == Path::new(".mir/project.lock") {
                        assert!(path.is_file());
                        Vec::new()
                    } else {
                        fs::read(&path).unwrap()
                    };
                    files.insert(relative.to_owned(), bytes);
                }
            }
        }
        files
    }

    fn set_schema_version(document: &mut serde_json::Value, version: u32) {
        document["schema_version"] = serde_json::json!(version);
    }

    #[test]
    fn schema_v2_fixture_opens_saves_and_reopens_with_the_same_ids_and_content() {
        let temp = tempfile::tempdir().unwrap();
        let root = schema_v2_copy(&temp);
        let original = folder_snapshot(&root);
        let expected: Project = serde_json::from_str(SCHEMA_V2_JSON).unwrap();
        let mut session = ProjectSession::open(&root).unwrap();
        assert_eq!(session.migrated_from, None);
        assert_eq!(session.editor.project, expected);
        let opened = folder_snapshot(&root);
        assert!(opened.contains_key(Path::new(".mir/project.lock")));
        assert_eq!(
            opened.len(),
            original.len() + 1,
            "opening adds only the lock file"
        );
        assert!(
            original
                .iter()
                .all(|(path, bytes)| opened.get(path) == Some(bytes))
        );
        apply(
            &mut session,
            vec![Edit::RenameProject {
                name: "Renamed".into(),
            }],
        );
        session.save().unwrap();
        drop(session);
        let reopened = ProjectSession::open(&root).unwrap();
        let mut renamed = expected.clone();
        renamed.name = "Renamed".into();
        assert_eq!(reopened.editor.project, renamed);
        let saved = folder_snapshot(&root);
        for relative in SCHEMA_V1_FILES.iter().skip(1) {
            assert_eq!(
                saved[Path::new(relative)],
                original[Path::new(relative)],
                "{relative}"
            );
        }
        assert!(
            !root.join(".mir/backup").exists(),
            "a current schema needs no backup"
        );
    }

    #[test]
    fn schema_v1_fixture_opens_as_v2_and_its_first_save_writes_the_v2_files() {
        let temp = tempfile::tempdir().unwrap();
        let root = schema_v1_copy(&temp);
        let original = folder_snapshot(&root);
        let current = folder_snapshot(&schema_v2_copy(&temp));
        let mut session = ProjectSession::open(&root).unwrap();
        assert_eq!(session.migrated_from, Some(1));
        let expected: Project = serde_json::from_str(SCHEMA_V2_JSON).unwrap();
        assert_eq!(session.editor.project, expected);
        // Opening only reads: the old files stay until the artist saves.
        let opened = folder_snapshot(&root);
        assert!(opened.contains_key(Path::new(".mir/project.lock")));
        assert_eq!(opened.len(), original.len() + 1);
        assert!(
            original
                .iter()
                .all(|(path, bytes)| opened.get(path) == Some(bytes))
        );
        session.save().unwrap();
        assert_eq!(session.migrated_from, None);
        let saved = folder_snapshot(&root);
        for relative in SCHEMA_V1_FILES {
            let path = Path::new(relative);
            assert_eq!(saved[path], current[path], "{relative}");
            assert_eq!(
                saved[&Path::new(".mir/backup/schema-v1").join(relative)],
                original[path],
                "{relative}"
            );
        }
        drop(session);
        let reopened = ProjectSession::open(&root).unwrap();
        assert_eq!(reopened.migrated_from, None);
        assert_eq!(reopened.editor.project, expected);
    }

    #[test]
    fn newer_schema_is_refused_without_touching_the_folder() {
        let temp = tempfile::tempdir().unwrap();
        let root = schema_v1_copy(&temp);
        let manifest = root.join("mir.project.toml");
        let text = fs::read_to_string(&manifest).unwrap();
        let newer = mir_engine::SCHEMA_VERSION + 1;
        fs::write(
            &manifest,
            text.replace("schema_version = 1", &format!("schema_version = {newer}")),
        )
        .unwrap();
        let before = folder_snapshot(&root);
        let error = ProjectSession::open(&root).err().unwrap();
        assert!(
            error.contains("newer MIR") && error.contains(&newer.to_string()),
            "{error}"
        );
        assert_eq!(folder_snapshot(&root), before);
        assert!(!root.join(".mir").exists());
    }

    #[test]
    fn newer_recovery_records_are_refused_before_locking_or_recovering() {
        let newer = mir_engine::SCHEMA_VERSION + 1;
        let mut project: serde_json::Value = serde_json::from_str(SCHEMA_V1_JSON).unwrap();
        set_schema_version(&mut project, newer);
        for (record, body) in [
            (
                ".mir/recovery/session.json",
                serde_json::json!({ "project": project, "revision": 3, "baseline": {} }),
            ),
            (
                PENDING_SAVE,
                serde_json::json!({ "project": project, "revision": 3, "before": {}, "after": {} }),
            ),
            (PENDING_SAVE, project.clone()),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let root = schema_v1_copy(&temp);
            fs::create_dir_all(root.join(".mir/recovery")).unwrap();
            fs::write(root.join(record), serde_json::to_vec(&body).unwrap()).unwrap();
            let before = folder_snapshot(&root);
            let error = ProjectSession::open(&root).err().unwrap();
            assert!(error.contains("newer MIR"), "{record}: {error}");
            assert_eq!(folder_snapshot(&root), before, "{record}");
        }
    }

    #[test]
    fn schema_v1_recovery_records_load_as_the_current_schema() {
        let expected: Project = serde_json::from_str(SCHEMA_V1_JSON).unwrap();
        let project: serde_json::Value = serde_json::from_str(SCHEMA_V1_JSON).unwrap();
        // A draft written by an older build after one unsaved edit.
        let temp = tempfile::tempdir().unwrap();
        let root = schema_v1_copy(&temp);
        let baseline = {
            let session = ProjectSession::open(&root).unwrap();
            session.baseline.clone()
        };
        fs::create_dir_all(root.join(".mir/recovery")).unwrap();
        let mut draft = project.clone();
        draft["name"] = serde_json::json!("Unsaved");
        fs::write(
            root.join(".mir/recovery/session.json"),
            serde_json::to_vec(
                &serde_json::json!({ "project": draft, "revision": 4, "baseline": baseline }),
            )
            .unwrap(),
        )
        .unwrap();
        let session = ProjectSession::open(&root).unwrap();
        assert!(session.recovered);
        assert_eq!(session.editor.project.name, "Unsaved");
        assert_eq!(
            session.editor.project.schema_version,
            mir_engine::SCHEMA_VERSION
        );
        drop(session);
        // The oldest interrupted saves stored only the project.
        let temp = tempfile::tempdir().unwrap();
        let root = schema_v1_copy(&temp);
        fs::create_dir_all(root.join(".mir/recovery")).unwrap();
        fs::write(root.join(PENDING_SAVE), SCHEMA_V1_JSON).unwrap();
        let mut session = ProjectSession::open(&root).unwrap();
        assert!(session.recovered);
        assert_eq!(session.editor.project, expected);
        session.save().unwrap();
        assert!(!root.join(PENDING_SAVE).exists());
    }

    #[test]
    fn first_save_after_an_upgrade_backs_up_the_old_files_once() {
        let temp = tempfile::tempdir().unwrap();
        let root = schema_v1_copy(&temp);
        let original = folder_snapshot(&root);
        let mut session = ProjectSession::open(&root).unwrap();
        let old = 1;
        assert_eq!(session.migrated_from, Some(old));
        apply(
            &mut session,
            vec![Edit::RenameProject {
                name: "Upgraded".into(),
            }],
        );
        session.save().unwrap();
        assert_eq!(session.migrated_from, None);
        let backup = root.join(format!(".mir/backup/schema-v{old}"));
        let record: serde_json::Value =
            serde_json::from_slice(&fs::read(backup.join("backup.json")).unwrap()).unwrap();
        assert_eq!(record["from_schema_version"], old);
        assert_eq!(record["to_schema_version"], mir_engine::SCHEMA_VERSION);
        assert_eq!(
            record["project"],
            serde_json::json!(session.editor.project.id)
        );
        assert_eq!(
            record["files"].as_object().unwrap().len(),
            SCHEMA_V1_FILES.len()
        );
        for relative in SCHEMA_V1_FILES {
            assert_eq!(
                fs::read(backup.join(relative)).unwrap(),
                original[Path::new(relative)],
                "{relative}"
            );
        }
        apply(
            &mut session,
            vec![Edit::RenameProject {
                name: "Again".into(),
            }],
        );
        session.save().unwrap();
        assert_eq!(fs::read_dir(root.join(".mir/backup")).unwrap().count(), 1);
        drop(session);
        assert_eq!(
            ProjectSession::open(&root).unwrap().editor.project.name,
            "Again"
        );
    }

    #[test]
    fn an_interrupted_upgrade_save_resumes_with_its_first_backup() {
        let temp = tempfile::tempdir().unwrap();
        let root = schema_v1_copy(&temp);
        let original = folder_snapshot(&root);
        let mut session = ProjectSession::open(&root).unwrap();
        let old = 1;
        assert_eq!(session.migrated_from, Some(old));
        apply(
            &mut session,
            vec![
                Edit::RenameProject {
                    name: "Upgraded".into(),
                },
                Edit::RenameScene {
                    name: "Upgraded room".into(),
                },
            ],
        );
        // Crash after the backup and journal, once the scene was replaced.
        let folder = back_up_old_schema(
            &session.root,
            session.editor.project.id,
            old,
            &session.baseline,
        )
        .unwrap();
        let files = project_files(&session.editor.project, true).unwrap();
        let journal = SaveJournal {
            project: session.editor.project.clone(),
            revision: session.editor.revision,
            before: session.baseline.clone(),
            after: files
                .iter()
                .map(|(path, bytes)| (path.clone(), digest(bytes)))
                .collect(),
            backup: Some(folder.clone()),
        };
        atomic_write(
            &root.join(PENDING_SAVE),
            &serde_json::to_vec(&journal).unwrap(),
        )
        .unwrap();
        let (scene, bytes) = files.iter().find(|(path, _)| path == SCENE).unwrap();
        assert_ne!(bytes, &original[Path::new(SCENE)]);
        atomic_write(&root.join(scene), bytes).unwrap();
        drop(session);
        let mut session = ProjectSession::open(&root).unwrap();
        assert!(session.recovered);
        // The manifest was not replaced yet, so the session still knows the upgrade.
        assert_eq!(session.migrated_from, Some(old));
        session.save().unwrap();
        let backups: Vec<_> = fs::read_dir(root.join(".mir/backup")).unwrap().collect();
        assert_eq!(backups.len(), 1, "the resumed save keeps its first backup");
        for relative in SCHEMA_V1_FILES {
            assert_eq!(
                fs::read(root.join(&folder).join(relative)).unwrap(),
                original[Path::new(relative)]
            );
        }
        assert_eq!(session.editor.project.name, "Upgraded");
        assert!(!root.join(PENDING_SAVE).exists());
        drop(session);
        let reopened = ProjectSession::open(&root).unwrap();
        assert_eq!(reopened.editor.project.name, "Upgraded");
        assert_eq!(reopened.editor.project.scene.name, "Upgraded room");
    }

    #[test]
    fn asset_changes_in_an_upgraded_project_save_its_backup_first() {
        let temp = tempfile::tempdir().unwrap();
        let root = schema_v1_copy(&temp);
        let original = folder_snapshot(&root);
        let mut session = ProjectSession::open(&root).unwrap();
        assert_eq!(session.migrated_from, Some(1));
        crate::asset_files::apply(
            &mut session,
            crate::asset_files::AssetOperation::Rename {
                path: "scripts/drift.rs".into(),
                name: "glide.rs".into(),
            },
        )
        .unwrap();
        let backup = session.root.join(".mir/backup/schema-v1");
        assert_eq!(
            fs::read(backup.join("scripts/drift.rs")).unwrap(),
            original[Path::new("scripts/drift.rs")]
        );
        assert!(root.join("scripts/glide.rs").exists());
    }

    #[test]
    fn resuming_an_older_builds_interrupted_save_backs_up_the_files_as_they_are() {
        let temp = tempfile::tempdir().unwrap();
        let root = schema_v1_copy(&temp);
        let mut session = ProjectSession::open(&root).unwrap();
        apply(
            &mut session,
            vec![Edit::RenameScene {
                name: "Half saved".into(),
            }],
        );
        // The older build wrote its journal (no backup) and replaced the scene.
        interrupt_after_scene(&session);
        let scene = fs::read(root.join(SCENE)).unwrap();
        drop(session);
        let mut session = ProjectSession::open(&root).unwrap();
        assert_eq!(session.migrated_from, Some(1));
        session.save().unwrap();
        let backup = session.root.join(".mir/backup/schema-v1");
        assert_eq!(fs::read(backup.join(SCENE)).unwrap(), scene);
        for relative in SCHEMA_V1_FILES {
            assert!(backup.join(relative).is_file(), "{relative}");
        }
    }

    #[test]
    fn a_bad_scene_file_is_reported_with_its_path_and_line() {
        let temp = tempfile::tempdir().unwrap();
        let root = schema_v2_copy(&temp);
        let scene = fs::read_to_string(root.join(SCENE)).unwrap();
        fs::write(
            root.join(SCENE),
            scene.replacen("\"name\":", "\"nmae\":", 1),
        )
        .unwrap();
        let error = ProjectSession::open(&root).err().unwrap();
        assert!(
            error.starts_with("scenes/main.mirscene: ") && error.contains("line"),
            "{error}"
        );
        fs::write(
            root.join(SCENE),
            scene.replacen("\"name\":", "\"name\": \"Twice\", \"name\":", 1),
        )
        .unwrap();
        let error = ProjectSession::open(&root).err().unwrap();
        assert!(
            error.contains("scenes/main.mirscene") && error.contains("duplicate field"),
            "{error}"
        );
    }

    fn apply(session: &mut ProjectSession, operations: Vec<Edit>) {
        let mut next = session.editor.clone();
        next.apply(&Transaction {
            request_id: Uuid::new_v4(),
            project_id: next.project.id,
            base_revision: next.revision,
            label: "Test edit".into(),
            operations,
        })
        .unwrap();
        session.commit_editor(next).unwrap();
    }

    fn interrupt_after_scene(session: &ProjectSession) {
        let files = project_files(
            &session.editor.project,
            session.baseline.contains_key("scenes/graph.json"),
        )
        .unwrap();
        let journal = SaveJournal {
            project: session.editor.project.clone(),
            revision: session.editor.revision,
            before: session.baseline.clone(),
            after: files
                .iter()
                .map(|(path, bytes)| (path.clone(), digest(bytes)))
                .collect(),
            backup: None,
        };
        atomic_write(
            &session.root.join(PENDING_SAVE),
            &serde_json::to_vec(&journal).unwrap(),
        )
        .unwrap();
        let (path, bytes) = &files[0];
        assert_eq!(path, "scenes/main.mirscene");
        atomic_write(&session.root.join(path), bytes).unwrap();
    }

    #[test]
    fn a_conflicting_draft_opens_the_files_for_reading_and_is_discarded_only_after_a_backup() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        let mut session =
            ProjectSession::create(&root, Project::new("Game".into(), "starter-2d").unwrap())
                .unwrap();
        let mut player = session.editor.project.scene.entities[0].clone();
        player.name = "Draft name".into();
        apply(&mut session, vec![Edit::Update { entity: player }]);
        let scene = root.join("scenes/main.mirscene");
        let external = fs::read_to_string(&scene).unwrap().replacen("\"name\"", "\"name\" ", 1);
        fs::write(&scene, &external).unwrap();
        let error = session.save().unwrap_err();
        assert!(error.contains("External file changed: scenes/main.mirscene"), "{error}");
        assert!(!error.contains("Reopen"), "{error}");
        drop(session);

        let draft = fs::read(root.join(RECOVERY)).unwrap();
        assert!(ProjectSession::open(&root).err().unwrap().contains("conflict with recovery"));
        let mut reading = ProjectSession::open_despite_recovery_conflict(&root).unwrap();
        assert!(reading.recovery_conflict());
        assert_ne!(reading.editor.project.scene.entities[0].name, "Draft name");
        // Neither an edit nor a save may replace the draft.
        let mut renamed = reading.editor.project.scene.entities[0].clone();
        renamed.name = "Lost".into();
        let mut next = reading.editor.clone();
        next.apply(&Transaction {
            request_id: Uuid::new_v4(),
            project_id: next.project.id,
            base_revision: next.revision,
            label: "Rename".into(),
            operations: vec![Edit::Update { entity: renamed }],
        })
        .unwrap();
        assert!(reading.commit_editor(next).is_err());
        assert!(reading.save().is_err());
        assert_eq!(fs::read(root.join(RECOVERY)).unwrap(), draft);
        // The project is locked while a session holds it.
        assert!(discard_conflicting_recovery(&root).is_err());
        drop(reading);

        // An asset stash a crashed session left behind is kept with the draft.
        let stash = root.join(".mir/file-history/edit-left");
        fs::create_dir_all(&stash).unwrap();
        fs::write(stash.join(".owner"), b"MIR asset history v1").unwrap();
        fs::write(stash.join("0"), b"deleted texture").unwrap();
        let unrelated = root.join(".mir/file-history/edit-unowned");
        fs::create_dir(&unrelated).unwrap();
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let locked = fs::OpenOptions::new().read(true).share_mode(0)
                .open(stash.join(".owner")).unwrap();
            assert!(discard_conflicting_recovery(&root).is_err());
            assert_eq!(fs::read(root.join(RECOVERY)).unwrap(), draft);
            assert_eq!(fs::read(stash.join("0")).unwrap(), b"deleted texture");
            drop(locked);
        }
        let backup = discard_conflicting_recovery(&root).unwrap();
        assert!(backup.starts_with(".mir/backup/recovery-"), "{backup}");
        assert_eq!(fs::read(root.join(&backup).join("session.json")).unwrap(), draft);
        assert_eq!(
            fs::read(root.join(&backup).join("file-history/edit-left/0")).unwrap(),
            b"deleted texture"
        );
        assert!(!stash.exists());
        assert!(unrelated.is_dir());
        assert!(!root.join(RECOVERY).exists());
        assert_eq!(fs::read_to_string(&scene).unwrap(), external);
        let reopened = ProjectSession::open(&root).unwrap();
        assert!(!reopened.recovery_conflict() && !reopened.recovered);
        drop(reopened);
        // Without a conflicting draft there is nothing to discard.
        assert!(discard_conflicting_recovery(&root).is_err());
    }

    #[test]
    fn retries_a_partial_save_and_preserves_external_edits() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        let mut session =
            ProjectSession::create(&root, { let mut project = Project::new("Game".into(), "starter-2d").unwrap(); project.scripts.insert("scripts/player.rs".into(), crate::script_templates::ENTITY.into()); project })
                .unwrap();

        let mut player = session.editor.project.scene.entities[0].clone();
        player.name = "Changed player".into();
        apply(&mut session, vec![Edit::Update { entity: player }]);
        interrupt_after_scene(&session);

        let script = root.join("scripts/player.rs");
        let original = fs::read(&script).unwrap();
        let external = b"// changed from outside MIR";
        fs::write(&script, external).unwrap();
        assert!(
            session
                .save()
                .unwrap_err()
                .contains("External file changed")
        );
        assert_eq!(fs::read(&script).unwrap(), external);
        assert!(root.join(PENDING_SAVE).is_file());

        fs::write(&script, original).unwrap();
        session.save().unwrap();
        let saved = session.editor.project.clone();
        assert_eq!(session.editor.saved_revision, session.editor.revision);
        assert!(!root.join(PENDING_SAVE).exists());
        drop(session);
        assert_eq!(ProjectSession::open(&root).unwrap().editor.project, saved);
    }

    #[test]
    fn an_interrupted_save_does_not_hide_later_draft_edits() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        let mut session =
            ProjectSession::create(&root, Project::new("Game".into(), "starter-2d").unwrap())
                .unwrap();
        let mut player = session.editor.project.scene.entities[0].clone();
        player.name = "Older draft".into();
        apply(
            &mut session,
            vec![Edit::Update {
                entity: player.clone(),
            }],
        );
        interrupt_after_scene(&session);
        player.name = "Latest draft".into();
        apply(&mut session, vec![Edit::Update { entity: player }]);
        let latest = session.editor.project.clone();
        let revision = session.editor.revision;
        drop(session);

        let mut recovered = ProjectSession::open(&root).unwrap();
        assert!(recovered.recovered);
        assert_eq!(recovered.editor.project, latest);
        assert_eq!(recovered.editor.revision, revision);
        recovered.save().unwrap();
        drop(recovered);
        assert_eq!(ProjectSession::open(&root).unwrap().editor.project, latest);
    }

    #[test]
    fn first_edit_after_an_interrupted_clean_save_is_recovered() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        let mut session =
            ProjectSession::create(&root, Project::new("Game".into(), "empty").unwrap()).unwrap();
        assert_eq!(session.editor.revision, 0);
        interrupt_after_scene(&session);
        apply(
            &mut session,
            vec![Edit::RenameProject {
                name: "First edit".into(),
            }],
        );
        drop(session);

        let recovered = ProjectSession::open(&root).unwrap();
        assert!(recovered.recovered);
        assert_eq!(recovered.editor.revision, 1);
        assert_eq!(recovered.editor.project.name, "First edit");
    }

    #[test]
    fn script_drafts_with_large_json_escaping_round_trip() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        let mut session =
            ProjectSession::create(&root, Project::new("Game".into(), "empty").unwrap()).unwrap();
        // The aggregate raw script budget is 2 MiB. These bytes are encoded with
        // six characters per byte by JSON serialization.
        let operations = (0..16)
            .map(|i| Edit::WriteScript {
                path: format!("scripts/test-{i}.rs"),
                source: "\u{1}".repeat(mir_engine::MAX_SCRIPT_BYTES),
            })
            .collect();
        apply(&mut session, operations);
        let latest = session.editor.project.clone();
        assert!(
            fs::metadata(root.join(".mir/recovery/session.json"))
                .unwrap()
                .len()
                > 8 * 1024 * 1024
        );
        drop(session);
        let recovered = ProjectSession::open(&root).unwrap();
        assert_eq!(recovered.editor.project, latest);
    }

    #[test]
    fn interrupted_save_loads_durable_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        let session =
            ProjectSession::create(&root, Project::new("Test".into(), "empty").unwrap()).unwrap();
        let mut next = session.editor.project.clone();
        next.name = "Pending".into();
        atomic_write(
            &confined(&session.root, ".mir/recovery/pending-save.json", true).unwrap(),
            &serde_json::to_vec(&next).unwrap(),
        )
        .unwrap();
        drop(session);
        let mut reopened = ProjectSession::open(&root).unwrap();
        assert_eq!(reopened.editor.project.name, "Pending");
        reopened.save().unwrap();
        assert!(!reopened.recovered);
    }
}

#[cfg(test)]
mod portable_path_tests {
    use super::*;
    #[test]
    fn project_names_use_portable_filesystem_semantics() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        for name in [
            "assets/NUL.png",
            "assets/CONIN$",
            "scripts/Lpt2.rs",
            "assets/.. /x",
            "assets/image.",
        ] {
            assert!(confined(&root, name, false).is_err(), "{name}");
        }
        assert!(confined(&root, "assets/console.png", false).is_ok());
    }
}
