//! Development-only coordinator: owns the project lock, serializes builds and shares
//! its revision with an optional stdio MCP connection. No watcher in normal run.
use super::{Args, Result, find_player, open};
mod session_folder;
pub(super) use session_folder::{SESSION_FOLDER_COMMAND, maintain_session_folder};
use mir_mcp_core::{Permission, debug::Debugger, server, tools};
use mir_project::{
    compiler::{Entry, PackageCache, PackagePlan},
    project::ProjectSession,
};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, SystemTime},
};

type Shared = Arc<Mutex<ProjectSession>>;
type SourceStamp = BTreeMap<PathBuf, (u64, Option<SystemTime>)>;

fn stamp(root: &Path) -> Result<SourceStamp> {
    fn visit(path: &Path, result: &mut SourceStamp) -> Result<()> {
        let meta = match fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        if meta.file_type().is_symlink() {
            return Ok(());
        }
        if meta.is_dir() {
            for entry in fs::read_dir(path).map_err(|e| e.to_string())? {
                let entry = entry.map_err(|e| e.to_string())?;
                if entry.file_name() == ".git"
                    || entry.file_name() == ".mir"
                    || entry.file_name() == "target"
                {
                    continue;
                }
                visit(&entry.path(), result)?;
            }
        } else if meta.is_file() {
            result.insert(path.to_owned(), (meta.len(), meta.modified().ok()));
        }
        Ok(())
    }
    let mut result = BTreeMap::new();
    for name in ["mir.project.toml", "scenes", "scripts", "assets", "prefabs"] {
        visit(&root.join(name), &mut result)?;
    }
    Ok(result)
}

struct DevBackend {
    shared: Shared,
    debugger: Debugger,
}
impl server::Backend for DevBackend {
    fn call(&mut self, name: &str, arguments: serde_json::Value) -> Result<serde_json::Value> {
        let mut session = self
            .shared
            .lock()
            .map_err(|_| "Development session is unavailable")?;
        if let Err(error) = session.refresh_saved_files() {
            if !tools::reads_only(name) {
                return Err(error);
            }
        }
        if name == tools::DISCARD_RECOVERY_DRAFT {
            return Err("End mir dev before resolving a conflicting recovery draft".into());
        }
        if name == "debug" {
            let document = tools::Document {
                project: &session.editor.project,
                root: &session.root,
                revision: session.editor.revision,
            };
            return self.debugger.call(&document, arguments);
        }
        tools::execute(&mut session, name, arguments).map(|outcome| outcome.value)
    }
}

struct Player(Child);
impl Drop for Player {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

pub(super) fn run(args: Args) -> Result<()> {
    args.exact(1)?;
    let explicit = args.value("--player").map(PathBuf::from);
    let player = find_player(explicit)?;
    let mcp = args.has("--mcp");
    if !mcp && args.has("--allow") {
        return Err("--allow requires --mcp".into());
    }
    let granted = args
        .value("--allow")
        .map(|s| Permission::parse_list(&s.to_string_lossy()))
        .transpose()?
        .unwrap_or_default();
    let session = open(&args.path(0, "project folder")?)?;
    let root = session.root.clone();
    let shared = Arc::new(Mutex::new(session));
    let finished = Arc::new(AtomicBool::new(false));
    let folder = session_folder::SessionFolder::start()?;
    if mcp {
        let session_for_mcp = shared.clone();
        let finished = finished.clone();
        thread::spawn(move || {
            let backend = DevBackend {
                shared: session_for_mcp,
                debugger: Debugger::default(),
            };
            let config = server::Config {
                name: "mir",
                version: env!("CARGO_PKG_VERSION"),
                instructions: mir_mcp_core::headless::instructions(),
                tools: tools::catalog(),
                required: tools::required_permissions,
                granted,
                ask_timeout: server::DEFAULT_ASK_TIMEOUT,
            };
            if let Err(e) =
                server::serve(backend, config, std::io::stdin(), std::io::stdout().lock())
            {
                eprintln!("mir dev MCP: {e}");
            }
            finished.store(true, Ordering::Release);
        });
    }
    let mut cache = PackageCache::default();
    let mut child: Option<Player> = None;
    let mut generation = 0_u64;
    let mut last_attempt = None;
    let mut observed = None;
    let mut last_error = None;
    let mut last_stale = None;
    eprintln!(
        "mir dev: watching {}; close the player to end the session",
        root.display()
    );
    loop {
        if finished.load(Ordering::Acquire) {
            return Ok(());
        }
        if let Some(child) = &mut child {
            if let Some(status) = child.0.try_wait().map_err(|e| e.to_string())? {
                return if status.success() {
                    Ok(())
                } else {
                    Err(format!("Development player exited with {status}"))
                };
            }
        }
        let sources = match stamp(&root) {
            Ok(sources) => sources,
            Err(error) => {
                if last_error.as_ref() != Some(&error) {
                    eprintln!("mir dev: {error}; waiting for source files");
                }
                last_error = Some(error);
                observed = None;
                thread::sleep(Duration::from_millis(200));
                continue;
            }
        };
        let snapshot = {
            let mut session = shared
                .lock()
                .map_err(|_| "Development session is unavailable")?;
            match session.refresh_saved_files() {
                Ok(_) => {
                    last_error = None;
                    Some(session.editor.revision)
                }
                Err(e) => {
                    if last_error.as_ref() != Some(&e) {
                        eprintln!("mir dev: {e}; retaining last successful game");
                    }
                    last_error = Some(e);
                    None
                }
            }
        };
        if let Some(revision) = snapshot {
            let key = (sources, revision);
            // Two equal observations debounce multi-file saves and renames.
            if observed.as_ref() == Some(&key) && last_attempt.as_ref() != Some(&key) {
                last_attempt = Some(key.clone());
                let document = shared
                    .lock()
                    .map_err(|_| "Development session is unavailable")?
                    .editor
                    .project
                    .clone();
                if last_stale.is_none() {
                    eprintln!("mir dev: preparing revision {revision}");
                }
                let build = PackagePlan::new(&document, Entry::Play)
                    .and_then(|p| p.build_with_cache(&root, &mut cache))
                    .and_then(|(game, _)| game.to_json());
                match build {
                    Ok(bytes) => {
                        let session = shared
                            .lock()
                            .map_err(|_| "Development session is unavailable")?;
                        // Never publish stale or partly saved source snapshots.
                        let stale = if stamp(&root).ok().as_ref() != Some(&key.0) {
                            Some("source files changed during build".to_string())
                        } else if session.editor.revision != revision {
                            Some("project revision changed during build".to_string())
                        } else {
                            session.verify_baseline().err()
                        };
                        if let Some(reason) = stale {
                            if last_stale.as_ref() != Some(&reason) {
                                eprintln!("mir dev: waiting for stable package: {reason}");
                            }
                            last_stale = Some(reason);
                            last_attempt = None;
                        } else {
                            last_stale = None;
                            generation = generation
                                .checked_add(1)
                                .ok_or("Development generation exhausted")?;
                            let package = folder.path().join(format!("game-{generation}.json"));
                            mir_project::atomic_write(&package, &bytes)?;
                            mir_project::atomic_write(
                                &folder.path().join("generation"),
                                generation.to_string().as_bytes(),
                            )?;
                            if child.is_none() {
                                let mut command = Command::new(&player);
                                command
                                    .arg(&package)
                                    .arg("--dev-session")
                                    .arg(folder.path())
                                    .stdin(Stdio::null())
                                    .stdout(Stdio::inherit());
                                if mcp {
                                    command.stdout(Stdio::null());
                                }
                                child = Some(Player(
                                    command
                                        .spawn()
                                        .map_err(|e| format!("Cannot start player: {e}"))?,
                                ));
                            }
                            eprintln!(
                                "mir dev: revision {revision}, generation {generation}; {}",
                                if generation == 1 {
                                    "initial build"
                                } else {
                                    "restart game state in existing window (source changed)"
                                }
                            );
                        }
                    }
                    Err(e) => {
                        eprintln!("mir dev: build failed; retaining last successful game: {e}")
                    }
                }
            }
            observed = Some(key);
        } else {
            observed = None;
            last_attempt = None;
        }
        // The player acknowledges every attempted generation. Never remove an unread package.
        if let Ok(ack) = fs::read_to_string(folder.path().join("ack")) {
            if let Ok(ack) = ack.parse::<u64>() {
                for entry in fs::read_dir(folder.path()).map_err(|e| e.to_string())? {
                    let entry = entry.map_err(|e| e.to_string())?;
                    if let Some(n) = entry.file_name().to_str().and_then(|name| {
                        name.strip_prefix("game-")?
                            .strip_suffix(".json")?
                            .parse::<u64>()
                            .ok()
                    }) {
                        if n < ack && n < generation {
                            let _ = fs::remove_file(entry.path());
                        }
                    }
                }
            }
        }
        thread::sleep(Duration::from_millis(200));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn external_save_advances_revision_and_conflict_preserves_draft() {
        use mir_editor_core::{Edit, Transaction};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("game");
        let mut session = ProjectSession::create(
            &root,
            mir_engine::Project::new("Original".into(), "empty").unwrap(),
        )
        .unwrap();
        let manifest = root.join("mir.project.toml");
        let original = fs::read_to_string(&manifest).unwrap();
        let updated = original.replace("Original", "External");
        fs::write(&manifest, &updated).unwrap();
        assert!(session.refresh_saved_files().unwrap());
        assert_eq!(session.editor.project.name, "External");
        let revision = session.editor.revision;
        session
            .apply_transaction(&Transaction {
                project_id: session.editor.project.id,
                request_id: uuid::Uuid::new_v4(),
                base_revision: revision,
                label: "MCP edit".into(),
                operations: vec![Edit::RenameProject {
                    name: "Draft".into(),
                }],
            })
            .unwrap();
        let external = updated.replace("External", "SecondExternal");
        fs::write(&manifest, &external).unwrap();
        assert!(session.refresh_saved_files().is_err());
        assert!(session.save().is_err());
        assert_eq!(fs::read_to_string(&manifest).unwrap(), external);
        assert_eq!(session.editor.project.name, "Draft");
        assert_eq!(session.editor.revision, revision + 1);
    }

    #[test]
    fn watcher_excludes_outputs_and_detects_rename() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path();
        fs::create_dir_all(path.join("scripts")).unwrap();
        fs::create_dir_all(path.join(".mir/export")).unwrap();
        fs::write(path.join("scripts/a.rs"), "a").unwrap();
        let before = stamp(path).unwrap();
        fs::write(path.join(".mir/export/game.json"), "result").unwrap();
        assert_eq!(before, stamp(path).unwrap());
        fs::rename(path.join("scripts/a.rs"), path.join("scripts/b.rs")).unwrap();
        assert_ne!(before, stamp(path).unwrap());
    }
}
