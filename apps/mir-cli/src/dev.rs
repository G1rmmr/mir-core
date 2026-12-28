//! Development-only coordinator: owns the project lock, serializes builds and shares
//! its revision with an optional stdio MCP connection. No watcher in normal run.
use super::{Args, Result, find_player, open};
mod session_folder;
mod trace;
mod wake;
mod web;
use mir_mcp_core::{Permission, debug::Debugger, server, tools};
use mir_project::{
    compiler::{self, PackageCache},
    project::ProjectSession,
};
pub(super) use session_folder::{SESSION_FOLDER_COMMAND, maintain_session_folder};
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
    time::SystemTime,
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
    for name in wake::SOURCES {
        visit(&root.join(name), &mut result)?;
    }
    Ok(result)
}

struct DevBackend {
    shared: Shared,
    debugger: Debugger,
    live: Option<PathBuf>,
    save: bool,
    signal: std::sync::mpsc::SyncSender<()>,
}
impl server::Backend for DevBackend {
    fn call(&mut self, name: &str, arguments: serde_json::Value) -> Result<serde_json::Value> {
        if name == "live" {
            return super::inspect::request(
                self.live.as_deref().ok_or("Live inspection disabled")?,
                arguments,
            );
        }
        if self.live.is_some() && name == "save_project" && !self.save {
            return Err("Project save requires --save-project".into());
        }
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
            let mut result = self.debugger.call(&document, arguments)?;
            if result.is_object() {
                result["source"] = serde_json::json!("headless");
            }
            return Ok(result);
        }
        let revision = session.editor.revision;
        let result = tools::execute(&mut session, name, arguments).map(|outcome| outcome.value);
        if session.editor.revision != revision {
            let _ = self.signal.try_send(());
        }
        result
    }
}

enum Build {
    Native(Vec<u8>),
    Web(tempfile::TempDir),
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
    let (player, preview) = if args.has("--web") {
        if explicit.is_some() || args.has("--inspect") || args.value("--trace").is_some() {
            return Err("--web cannot use native --player, --inspect or --trace".into());
        }
        (None, Some(web::Preview::start(super::web_runtime(&args)?)?))
    } else {
        if args.value("--runtime").is_some() {
            return Err("--runtime requires --web".into());
        }
        (Some(find_player(explicit)?), None)
    };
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
    let mut changes = wake::Changes::new(&root);
    let shared = Arc::new(Mutex::new(session));
    let finished = Arc::new(AtomicBool::new(false));
    let folder = session_folder::SessionFolder::start()?;
    let mut trace = args
        .value("--trace")
        .map(|p| {
            let path = std::path::absolute(p).map_err(|e| e.to_string())?;
            let parent = path
                .parent()
                .ok_or("Missing trace directory")?
                .canonicalize()
                .map_err(|e| e.to_string())?;
            if ["assets", "scripts", "scenes", "prefabs"]
                .iter()
                .any(|d| parent.starts_with(root.join(d)))
            {
                return Err("Place the trace outside watched sources".into());
            }
            trace::Trace::new(path, folder.path())
        })
        .transpose()?;
    let control = args.has("--control");
    let save = args.has("--save-project");
    let inspect = args.has("--inspect");
    if control && !inspect || save && !(inspect && mcp) {
        return Err("--control requires --inspect; --save-project requires --inspect --mcp".into());
    }
    let live = inspect.then(|| folder.path().to_owned());
    if inspect {
        eprintln!("mir inspect {}", folder.path().display());
    }
    if mcp {
        let session_for_mcp = shared.clone();
        let signal = changes.sender.clone();
        let finished = finished.clone();
        thread::spawn(move || {
            let backend = DevBackend {
                shared: session_for_mcp,
                signal: signal.clone(),
                live,
                save,
                debugger: Debugger::default(),
            };
            let config = server::Config {
                name: "mir",
                version: env!("CARGO_PKG_VERSION"),
                instructions: mir_mcp_core::headless::instructions(),
                tools: {
                    let mut list = tools::catalog();
                    if inspect {
                        list.retain(|tool| {
                            let name = tool["name"].as_str().unwrap_or_default();
                            tool["annotations"]["readOnlyHint"] == true
                                || name == "debug"
                                || (save && name == "save_project")
                                || (control && name != "save_project")
                        });
                        list.push(serde_json::json!({"name":"live","description":"Native player. For control, supply the revision from inspect.","inputSchema":{"type":"object","properties":{"action":{"enum":["inspect","pause","resume","step","break"]},"entity":{"type":"string"},"revision":{"type":"integer"},"event":{"enum":mir_mcp_core::debug::EVENTS}},"required":["action"],"additionalProperties":false}}));
                    }
                    list
                },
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
            let _ = signal.try_send(());
        });
    }
    let mut cache = PackageCache::default();
    let mut child: Option<Player> = None;
    let mut generation = 0_u64;
    let mut publication: Option<std::sync::mpsc::SyncSender<()>> = None;
    let mut cleaned_through = 0;
    let mut last_attempt: Option<(SourceStamp, u64)> = None;
    let mut observed = None;
    let mut last_error = None;
    let mut last_stale = None;
    eprintln!(
        "mir dev: watching {}; {} to end the session",
        root.display(),
        if preview.is_some() {
            "press Ctrl+C"
        } else {
            "close the player"
        }
    );
    loop {
        if let Some(t) = &mut trace {
            t.collect()
        }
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
        let scan_start = trace.as_ref().map(|_| SystemTime::now());
        let sources = match stamp(&root) {
            Ok(sources) => sources,
            Err(error) => {
                if last_error.as_ref() != Some(&error) {
                    eprintln!("mir dev: {error}; waiting for source files");
                }
                last_error = Some(error);
                observed = None;
                changes.wait(false);
                continue;
            }
        };
        let scan = scan_start.map(|start| (start, SystemTime::now()));
        let snapshot = {
            let mut session = shared
                .lock()
                .map_err(|_| "Development session is unavailable")?;
            #[cfg(windows)]
            let unchanged = changes.metadata_only()
                && last_error.is_none()
                && last_attempt.as_ref().is_some_and(|(stamp, revision)| {
                    stamp == &sources && *revision == session.editor.revision
                });
            #[cfg(not(windows))]
            let unchanged = false;
            let refresh = if unchanged {
                Ok(false)
            } else {
                session.refresh_saved_files()
            };
            match refresh {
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
        let mut settling = false;
        if let Some(revision) = snapshot {
            let key = (sources, revision);
            if observed.as_ref() != Some(&key) && last_attempt.as_ref() != Some(&key) {
                settling = true;
                if let Some(t) = &mut trace {
                    t.detect(&key.0, revision, scan)
                }
            }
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
                if let Some(t) = &mut trace {
                    t.compiling()
                }
                let build = if let Some(web) = &preview {
                    web.build(&document, &root, folder.path()).map(Build::Web)
                } else {
                    compiler::build_development_with_cache(&document, &root, &mut cache).and_then(
                        |(game, report)| {
                            if let Some(t) = &mut trace {
                                t.compiled(&report)
                            }
                            game.to_json().map(Build::Native)
                        },
                    )
                };
                match build {
                    Ok(build) => {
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
                            if let Some(t) = &mut trace {
                                t.abort("cancelled");
                                t.detect(&key.0, revision, None)
                            }
                            last_stale = Some(reason);
                            last_attempt = None;
                            settling = true;
                        } else {
                            last_stale = None;
                            generation = generation
                                .checked_add(1)
                                .ok_or("Development generation exhausted")?;
                            match build {
                                Build::Web(site) => {
                                    preview.as_ref().unwrap().publish(generation, site)
                                }
                                Build::Native(bytes) => {
                                    let publish_start = trace.as_ref().map(|_| SystemTime::now());
                                    let package = folder.publish(generation, &bytes)?;
                                    if let (Some(t), Some(start)) = (&mut trace, publish_start) {
                                        t.publish(generation, start)
                                    }
                                    if let Some(signal) = &publication {
                                        let _ = signal.try_send(());
                                    }
                                    if child.is_none() {
                                        let mut command = Command::new(player.as_ref().unwrap());
                                        command
                                            .arg(&package)
                                            .arg("--dev-session")
                                            .arg(folder.path())
                                            .env("MIR_DEV_WAKE", "1")
                                            .stdin(Stdio::piped())
                                            .stdout(Stdio::inherit());
                                        command.env_remove("MIR_DEV_TIMING");
                                        if trace.is_some() {
                                            command
                                                .env("MIR_DEV_TIMING", "1")
                                                .env("MIR_RENDER_PROFILE", "1");
                                        }
                                        command
                                            .env_remove("MIR_LIVE")
                                            .env_remove("MIR_EDITOR_DEBUG_PIPE");
                                        if inspect {
                                            command.env(
                                                "MIR_LIVE",
                                                if control { "control" } else { "read" },
                                            );
                                        }
                                        if mcp {
                                            command.stdout(Stdio::null());
                                        }
                                        let mut process =
                                            Player(command.spawn().map_err(|e| {
                                                format!("Cannot start player: {e}")
                                            })?);
                                        publication =
                                            process.0.stdin.take().map(wake::publication_pipe);
                                        child = Some(process);
                                    }
                                    eprintln!(
                                        "mir dev: revision {revision}, generation {generation}; {}",
                                        if generation == 1 {
                                            "initial build"
                                        } else {
                                            "published change; player decides preserve or restart"
                                        }
                                    );
                                }
                            }
                        }
                    }
                    Err(e) => {
                        if let Some(t) = &mut trace {
                            t.abort("failed")
                        }
                        eprintln!("mir dev: build failed; retaining last successful game: {e}")
                    }
                }
            }
            observed = Some(key);
        } else {
            if let Some(t) = &mut trace {
                t.abort("failed")
            }
            observed = None;
            last_attempt = None;
        }
        // The player acknowledges every attempted generation. Never remove an unread package.
        if let Ok(ack) = fs::read_to_string(folder.path().join("ack")) {
            if let Ok(ack) = ack.parse::<u64>()
                && ack > cleaned_through
                && ack <= generation
            {
                let mut complete = true;
                for entry in fs::read_dir(folder.path()).map_err(|e| e.to_string())? {
                    let entry = entry.map_err(|e| e.to_string())?;
                    if let Some(n) = entry.file_name().to_str().and_then(|name| {
                        name.strip_prefix("game-")?
                            .strip_suffix(".json")?
                            .parse::<u64>()
                            .ok()
                    }) {
                        if n < ack && n < generation {
                            complete &= fs::remove_file(entry.path()).is_ok();
                        }
                    }
                }
                if complete {
                    cleaned_through = ack;
                }
            }
        }
        changes.wait(settling);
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
