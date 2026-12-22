//! Development-time diagnostics from the same embedded SDK and compiler as builds.
use super::{COMMON_ARGS, MODULE_ARGS, SDK_ARGS, SDK_SOURCE, compiler, wrappers};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use mir_engine::{MAX_RUST_MODULE_BYTES, Project};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

/// Generate rust-analyzer's standalone crate graph. Do not overwrite files an
/// author may have configured; publish an immutable alternative if one exists.
pub fn generate(root: &Path, project: &Project) -> Result<PathBuf, String> {
    let sysroot = Command::new(compiler())
        .args(["--print", "sysroot"])
        .output()
        .map_err(|e| format!("Could not query the MIR script compiler: {e}"))?;
    if !sysroot.status.success() {
        return Err(format!(
            "Could not query the script compiler: {}",
            String::from_utf8_lossy(&sysroot.stderr)
        ));
    }
    let sysroot = String::from_utf8(sysroot.stdout).map_err(|e| e.to_string())?;
    let sdk_hash = format!("{:x}", Sha256::digest(SDK_SOURCE.as_bytes()));
    let sdk = crate::project::confined(root, &format!(".mir/ide/{sdk_hash}/sdk.rs"), true)?;
    publish_immutable(&sdk, SDK_SOURCE.as_bytes())?;
    let mut crates = vec![json!({
        "display_name": "mir_script", "root_module": sdk,
        "edition": "2024", "target": "wasm32-unknown-unknown",
        "deps": [], "is_workspace_member": false,
    })];
    for (index, path) in project
        .scripts
        .keys()
        .filter(|path| path.ends_with(".rs"))
        .enumerate()
    {
        mir_engine::validate_script_path(path)?;
        let source = crate::project::confined(root, path, false)?;
        if !source.is_file() {
            return Err(format!(
                "Save {path} before generating the IDE configuration"
            ));
        }
        crates.push(json!({
            "display_name": format!("mir_game_script_{index}"), "root_module": source, "edition": "2024",
            "target": "wasm32-unknown-unknown", "is_workspace_member": true,
            "crate_attrs": ["no_std", "forbid(unsafe_code)"],
            "deps": [{"crate": 0, "name": "mir_script"}],
        }));
    }
    let bytes = serde_json::to_vec_pretty(&json!({
        "sysroot": sysroot.trim(), "crates": crates,
    }))
    .map_err(|e| e.to_string())?;
    let config = root.join("rust-project.json");
    // Use the literal destination for no-clobber publication, not a resolved
    // existing symlink. Even a broken symlink counts as a user's existing file.
    if let Err(error) = publish_immutable(&config, &bytes) {
        if fs::symlink_metadata(&config).is_err() {
            return Err(error);
        }
        let hash = format!("{:x}", Sha256::digest(&bytes));
        let alternative =
            crate::project::confined(root, &format!(".mir/ide/{hash}/rust-project.json"), true)?;
        publish_immutable(&alternative, &bytes)?;
        return Ok(alternative);
    }
    Ok(config)
}

fn publish_immutable(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let parent = path.parent().ok_or("IDE path has no parent")?;
    let mut staged = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
    staged.write_all(bytes).map_err(|e| e.to_string())?;
    match staged.persist_noclobber(path) {
        Ok(_) => Ok(()),
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
            if fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && !m.file_type().is_symlink())
                && crate::project::read_limited(path, bytes.len() as u64)
                    .is_ok_and(|existing| existing == bytes)
            {
                Ok(())
            } else {
                Err(format!("Preserved existing {}", path.display()))
            }
        }
        Err(error) => Err(error.error.to_string()),
    }
}

fn diagnostic(
    project: &Project,
    path: &str,
    code: &str,
    severity: &str,
    message: &str,
    span: Option<&Value>,
) -> Value {
    let entities: Vec<_> = project
        .scenes()
        .flat_map(|s| &s.entities)
        .chain(project.prefabs.values().flat_map(|p| &p.entities))
        .filter(|entity| entity.script.as_deref() == Some(path))
        .map(|entity| entity.id)
        .collect();
    json!({
        "file": path, "code": code, "severity": severity, "message": message,
        "entity": if entities.len() == 1 { Some(entities[0]) } else { None },
        "entities": entities,
        "line": span.and_then(|s| s.get("line_start")),
        "column": span.and_then(|s| s.get("column_start")),
        "end_line": span.and_then(|s| s.get("line_end")),
        "end_column": span.and_then(|s| s.get("column_end")),
    })
}

fn compiler_diagnostics(
    project: &Project,
    path: &str,
    output: &std::process::Output,
) -> Vec<Value> {
    let mut diagnostics = Vec::new();
    for line in String::from_utf8_lossy(&output.stderr).lines() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if value["$message_type"] != "diagnostic" {
            continue;
        }
        let level = value["level"].as_str().unwrap_or("error");
        if !matches!(level, "error" | "warning" | "failure-note") {
            continue;
        }
        let spans = value["spans"].as_array();
        // Never attach the generated wrapper/SDK position to the original source.
        let span = spans.and_then(|spans| {
            spans
                .iter()
                .find(|s| s["is_primary"] == true && s["file_name"] == "script.rs")
                .or_else(|| spans.iter().find(|s| s["file_name"] == "script.rs"))
        });
        let message = value["message"]
            .as_str()
            .unwrap_or("Rust compiler diagnostic");
        // Rustc emits a final redundant "aborting due to ..." diagnostic.
        if span.is_none() && message.starts_with("aborting due to ") {
            continue;
        }
        diagnostics.push(diagnostic(
            project,
            path,
            value["code"]["code"].as_str().unwrap_or("rustc"),
            if level == "warning" {
                "warning"
            } else {
                "error"
            },
            message,
            span,
        ));
    }
    if !output.status.success() && !diagnostics.iter().any(|d| d["severity"] == "error") {
        diagnostics.push(diagnostic(
            project,
            path,
            "rustc_failed",
            "error",
            &format!(
                "rustc {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
                    .chars()
                    .take(8192)
                    .collect::<String>()
            ),
            None,
        ));
    }
    diagnostics
}

fn compile_json(dir: &Path, args: &[&str]) -> Result<std::process::Output, String> {
    Command::new(compiler()).current_dir(dir)
        .args(COMMON_ARGS).arg("--error-format=json")
        .args(args).output().map_err(|e| format!("Could not start rustc ({e}); install the wasm32-unknown-unknown target or set MIR_SCRIPT_RUSTC"))
}

/// Compile every script for diagnostics and validate successful modules using the
/// runtime's actual Wasm validator. No compiler cache publication on this path.
pub fn check(project: &mut Project) -> Vec<Value> {
    let mut diagnostics = Vec::new();
    project.rust_modules.clear();
    let Some(first) = project
        .scripts
        .keys()
        .find(|path| path.ends_with(".rs"))
        .cloned()
    else {
        return diagnostics;
    };
    let dir = match tempfile::tempdir() {
        Ok(dir) => dir,
        Err(e) => {
            return vec![diagnostic(
                project,
                &first,
                "io",
                "error",
                &e.to_string(),
                None,
            )];
        }
    };
    let dir = dir.path();
    let sdk = fs::write(dir.join("sdk.rs"), SDK_SOURCE)
        .map_err(|e| e.to_string())
        .and_then(|_| compile_json(dir, SDK_ARGS));
    match sdk {
        Ok(output) if output.status.success() => {}
        Ok(output) => return compiler_diagnostics(project, &first, &output),
        Err(e) => {
            return vec![diagnostic(
                project,
                &first,
                "rustc_start",
                "error",
                &e,
                None,
            )];
        }
    }
    for (path, source) in &project.scripts {
        if !path.ends_with(".rs") {
            continue;
        }
        if let Err(error) = syn::parse_file(source) {
            let span = error.span();
            let (start, end) = (span.start(), span.end());
            let location = json!({
                "line_start": start.line, "column_start": start.column + 1,
                "line_end": end.line, "column_end": end.column + 1,
            });
            diagnostics.push(diagnostic(
                project,
                path,
                "rust_syntax",
                "error",
                &error.to_string(),
                Some(&location),
            ));
            continue;
        }
        let result = (|| {
            let wrapper = wrappers(source)?;
            fs::write(dir.join("script.rs"), source).map_err(|e| e.to_string())?;
            fs::write(dir.join("game.rs"), wrapper).map_err(|e| e.to_string())?;
            compile_json(dir, MODULE_ARGS)
        })();
        match result {
            Ok(output) => {
                diagnostics.extend(compiler_diagnostics(project, path, &output));
                if output.status.success() {
                    match crate::read_limited(&dir.join("game.wasm"), MAX_RUST_MODULE_BYTES as u64)
                    {
                        Ok(bytes) => {
                            project
                                .rust_modules
                                .insert(path.clone(), STANDARD.encode(bytes));
                        }
                        Err(e) => diagnostics.push(diagnostic(
                            project,
                            path,
                            "wasm_size",
                            "error",
                            &e,
                            None,
                        )),
                    }
                }
            }
            Err(e) => diagnostics.push(diagnostic(
                project,
                path,
                "script_source",
                "error",
                &e,
                None,
            )),
        }
    }
    for error in mir_engine::runtime::validate_scripts(project) {
        diagnostics.push(diagnostic(
            project,
            &error.file,
            "wasm_validation",
            if error.is_error() { "error" } else { "notice" },
            &error.message,
            None,
        ));
    }
    diagnostics
}
