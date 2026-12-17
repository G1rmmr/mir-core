//! Tools on a project folder opened in this process: no editor, window or GPU device.
use crate::{debug::Debugger, server::Backend, tools};
use mir_project::project::ProjectSession;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub struct Headless {
    root: PathBuf,
    /// Opened by the first tool call, so a client can list the tools of a project
    /// that is missing or held by another process and read why calls fail.
    session: Option<ProjectSession>,
    debugger: Debugger,
}

impl Headless {
    /// `project` is a project folder or its `mir.project.toml`.
    pub fn new(project: &Path) -> Result<Self, String> {
        Ok(Self {
            root: mir_project::project::input_root(project)?,
            session: None,
            debugger: Debugger::default(),
        })
    }

    fn session(&mut self) -> Result<&mut ProjectSession, String> {
        if self.session.is_none() {
            if !self.root.join("mir.project.toml").is_file() {
                return Err(format!(
                    "{} is not a MIR project (mir.project.toml is missing). Create one with: mir new <folder>",
                    self.root.display()
                ));
            }
            // The session holds the project lock until this process exits. A recovery
            // conflict opens the files on disk for reading; see `Headless::call`.
            let session = ProjectSession::open_despite_recovery_conflict(&self.root).map_err(|error| {
                if error.contains("already open") {
                    format!("{error}. Close the editor or the other mir command, or use the editor's own MCP connection.")
                } else {
                    error
                }
            })?;
            self.session = Some(session);
        }
        Ok(self.session.as_mut().unwrap())
    }

    /// Back the conflicting recovery draft up, discard it and reopen the files on disk.
    fn discard_recovery_draft(&mut self, arguments: Value) -> Result<Value, String> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Discard {
            project_id: uuid::Uuid,
            base_revision: u64,
        }
        let discard: Discard = serde_json::from_value(arguments).map_err(|e| e.to_string())?;
        let session = self.session()?;
        if discard.project_id != session.editor.project.id
            || discard.base_revision != session.editor.revision
        {
            return Err(format!(
                "Project or revision changed (now revision {}). Read project_info again.",
                session.editor.revision
            ));
        }
        // Refuse before closing the session, which would drop its Undo history: there must be
        // a recovery conflict, or unsaved edits whose files changed outside MIR.
        let unsaved = session.editor.revision != session.editor.saved_revision;
        if !session.recovery_conflict() && !(unsaved && session.verify_baseline().is_err()) {
            return Err(if unsaved {
                "The unsaved edits do not conflict with the project files; save them instead. Nothing was discarded."
            } else {
                "There are no unsaved edits to discard. Nothing was discarded."
            }
            .into());
        }
        // Release the project lock; the next call reopens whatever is on disk then.
        self.session = None;
        self.debugger = Debugger::default();
        let backup = mir_project::project::discard_conflicting_recovery(&self.root)?;
        let session = self.session()?;
        Ok(json!({
            "discarded": true,
            "backup": backup,
            "project_id": session.editor.project.id,
            "revision": session.editor.revision,
        }))
    }
}

impl Backend for Headless {
    fn call(&mut self, name: &str, arguments: Value) -> Result<Value, String> {
        // Reopen on every call while the draft conflicts, so restoring the changed files
        // outside MIR resolves the conflict without a restart.
        if self
            .session
            .as_ref()
            .is_some_and(ProjectSession::recovery_conflict)
        {
            self.session = None;
        }
        if name == tools::DISCARD_RECOVERY_DRAFT {
            return self.discard_recovery_draft(arguments);
        }
        if self.session()?.recovery_conflict() && !(tools::reads_only(name) || name == "check") {
            return Err(format!(
                "External file changes conflict with recovery: project files changed outside MIR after the unsaved edits in .mir/recovery. \
                 Read tools and check show the files on disk; {name} is refused so the edits are not lost. {}",
                tools::RECOVERY_CONFLICT_ADVICE
            ));
        }
        let (session, debugger) = (self.session.as_mut().unwrap(), &mut self.debugger);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if name == "debug" {
                let document = tools::Document {
                    project: &session.editor.project,
                    root: &session.root,
                    revision: session.editor.revision,
                };
                return debugger.call(&document, arguments);
            }
            tools::execute(session, name, arguments).map(|outcome| outcome.value)
        }));
        match outcome {
            Ok(result) => result,
            Err(_) => {
                // Edits are journaled before they are acknowledged, so reopening loses
                // only this session's Undo history and its debug session.
                self.session = None;
                self.debugger = Debugger::default();
                Err(format!(
                    "{name} stopped on an internal error (details on stderr). The project will reopen from its recovery draft on the next call; read project_info again."
                ))
            }
        }
    }
}

/// What a client should know before its first call.
pub fn instructions() -> String {
    "MIR project tools without the editor. Call project_info first: writes need its project_id and revision. \
     describe_schema explains entity fields, edit operations and run input. Edits are transactions with Undo \
     and stay in a recovery draft until save_project. check, build and run verify the result; debug keeps a \
     game running and steps it tick by tick. Compiling scripts, running the game, writing script source and \
     exporting need a permission the user grants with --allow or when asked."
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mir_engine::Project;
    use serde_json::json;

    #[test]
    fn a_save_conflict_leaves_reads_open_and_discarding_backs_the_draft_up() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("game");
        drop(
            ProjectSession::create(&root, Project::new("Agent".into(), "starter-2d").unwrap())
                .unwrap(),
        );
        let mut server = Headless::new(&root).unwrap();
        let info = server.call("project_info", json!({})).unwrap();
        let entity = server.call("query_entities", json!({})).unwrap()["entities"][0]["id"].clone();
        let write = |info: &Value, extra: Value| {
            let mut arguments = extra;
            arguments["project_id"] = info["project_id"].clone();
            arguments["base_revision"] = info["revision"].clone();
            arguments
        };
        server
            .call(
                "patch_entity",
                write(
                    &info,
                    json!({"entity_id": entity, "patch": {"name": "Draft"}}),
                ),
            )
            .unwrap();
        // Without a conflict the call is refused and the session, Undo included, stays.
        let info = server.call("project_info", json!({})).unwrap();
        assert!(
            server
                .call(tools::DISCARD_RECOVERY_DRAFT, write(&info, json!({})))
                .is_err()
        );
        assert_eq!(
            server.call("project_info", json!({})).unwrap()["can_undo"],
            true
        );
        let scene = root.join("scenes/main.mirscene");
        let external =
            std::fs::read_to_string(&scene)
                .unwrap()
                .replacen("\"name\"", "\"name\" ", 1);
        std::fs::write(&scene, &external).unwrap();
        let info = server.call("project_info", json!({})).unwrap();
        let error = server
            .call("save_project", write(&info, json!({})))
            .unwrap_err();
        assert!(
            error.contains("External file changed") && error.contains("discard_recovery_draft"),
            "{error}"
        );
        drop(server);

        // After a restart the files on disk are readable and writes are refused.
        let mut server = Headless::new(&root).unwrap();
        let info = server.call("project_info", json!({})).unwrap();
        assert_eq!(info["recovery_conflict"], true);
        assert!(server.call("read", json!({"pointer": "/name"})).is_ok());
        assert!(server.call("check", json!({})).is_ok());
        let error = server
            .call(
                "patch_entity",
                write(&info, json!({"entity_id": entity, "patch": {"name": "X"}})),
            )
            .unwrap_err();
        assert!(error.contains("discard_recovery_draft"), "{error}");
        let draft = std::fs::read(root.join(".mir/recovery/session.json")).unwrap();

        let discarded = server
            .call(tools::DISCARD_RECOVERY_DRAFT, write(&info, json!({})))
            .unwrap();
        let backup = discarded["backup"].as_str().unwrap();
        assert_eq!(
            std::fs::read(root.join(backup).join("session.json")).unwrap(),
            draft
        );
        let info = server.call("project_info", json!({})).unwrap();
        assert_eq!(info["recovery_conflict"], false);
        assert_eq!(info["revision"], discarded["revision"]);
        server
            .call("save_project", write(&info, json!({})))
            .unwrap();
        let parse = |text: &str| serde_json::from_str::<Value>(text).unwrap();
        assert_eq!(
            parse(&std::fs::read_to_string(&scene).unwrap()),
            parse(&external)
        );
        // Nothing conflicts any more, so nothing more is discarded.
        let info = server.call("project_info", json!({})).unwrap();
        assert!(
            server
                .call(tools::DISCARD_RECOVERY_DRAFT, write(&info, json!({})))
                .is_err()
        );
    }

    #[test]
    fn a_saved_session_keeps_its_undo_when_files_change_outside_mir() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("game");
        drop(
            ProjectSession::create(&root, Project::new("Agent".into(), "starter-2d").unwrap())
                .unwrap(),
        );
        let mut server = Headless::new(&root).unwrap();
        let write = |server: &mut Headless, extra: Value| {
            let info = server.call("project_info", json!({})).unwrap();
            let mut arguments = extra;
            arguments["project_id"] = info["project_id"].clone();
            arguments["base_revision"] = info["revision"].clone();
            arguments
        };
        let entity = server.call("query_entities", json!({})).unwrap()["entities"][0]["id"].clone();
        let patch = write(
            &mut server,
            json!({"entity_id": entity, "patch": {"name": "Saved"}}),
        );
        server.call("patch_entity", patch).unwrap();
        let save = write(&mut server, json!({}));
        server.call("save_project", save).unwrap();
        // Everything is saved, then a file changes outside MIR: there is no draft to discard,
        // so the session and its Undo history stay.
        let scene = root.join("scenes/main.mirscene");
        let external = std::fs::read_to_string(&scene)
            .unwrap()
            .replacen("\"name\"", "\"name\" ", 1);
        std::fs::write(&scene, external).unwrap();
        let discard = write(&mut server, json!({}));
        let error = server
            .call(tools::DISCARD_RECOVERY_DRAFT, discard)
            .unwrap_err();
        assert!(error.contains("no unsaved edits"), "{error}");
        assert_eq!(
            server.call("project_info", json!({})).unwrap()["can_undo"],
            true
        );
    }
}
