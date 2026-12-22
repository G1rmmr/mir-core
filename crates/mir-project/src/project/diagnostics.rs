//! Source-level diagnostics for failed project opens. Use the same persisted
//! manifest and engine types as the project reader and MCP's schema tooling.
use super::*;
use serde_json::{Value, json};

fn report(
    file: &str,
    code: &str,
    message: &str,
    entity: Option<Uuid>,
    position: Option<(usize, usize)>,
) -> Value {
    json!({
        "file": file, "code": code, "severity": "error", "message": message,
        "entity": entity, "entities": entity.into_iter().collect::<Vec<_>>(),
        "line": position.map(|p| p.0), "column": position.map(|p| p.1),
        "end_line": null, "end_column": null,
    })
}

fn toml_position(text: &str, offset: usize) -> Option<(usize, usize)> {
    let prefix = text.get(..offset)?;
    let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
    let col = prefix.rsplit('\n').next()?.chars().count() + 1;
    Some((line, col))
}

fn json_error<T: serde::de::DeserializeOwned>(
    root: &Path,
    relative: &str,
    limit: u64,
) -> Option<Value> {
    let bytes = match confined(root, relative, false).and_then(|path| read_limited(&path, limit)) {
        Ok(bytes) => bytes,
        Err(error) => return Some(report(relative, "file_read", &error, None, None)),
    };
    let error = serde_json::from_slice::<T>(&bytes).err()?;
    let line = error.line();
    // serde_json's column is a byte offset. Report character positions, like rustc.
    let column = std::str::from_utf8(&bytes)
        .ok()
        .and_then(|text| text.lines().nth(line.saturating_sub(1)))
        .and_then(|text| text.get(..error.column().saturating_sub(1)))
        .map(|prefix| prefix.chars().count() + 1);
    let entity = serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|raw| {
            let objects = raw
                .get("entities")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .chain(
                    raw.get("scenes")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .flat_map(|scene| {
                            scene
                                .get("entities")
                                .and_then(Value::as_array)
                                .into_iter()
                                .flatten()
                        }),
                );
            // The same Entity type drives the MCP schema. Attribute the error to an
            // entity only when its individual deserialization matches the first
            // document failure (do not guess based on a possibly repeated field).
            let mut invalid = objects.filter_map(|value| {
                let id = value.get("id")?.as_str()?.parse::<Uuid>().ok()?;
                let typed_error =
                    serde_json::from_value::<mir_engine::Entity>(value.clone()).err()?;
                error
                    .to_string()
                    .starts_with(&typed_error.to_string())
                    .then_some(id)
            });
            let only = invalid.next()?;
            invalid.next().is_none().then_some(only)
        });
    Some(report(
        relative,
        "json_schema",
        &error.to_string(),
        entity,
        column.map(|column| (line, column)),
    ))
}

/// The open failure remains authoritative. Inspect saved sources only when a
/// format/validation error prevented opening, never when a lock or recovery
/// conflict occurred. Older formats continue through the actual migration path.
pub fn open_failure(root: &Path, error: &str) -> Vec<Value> {
    let fallback = || vec![report(MANIFEST, "project_open", error, None, None)];
    if error.contains("already open") || error.contains("recovery") || error.contains("Recovery") {
        return fallback();
    }
    let Ok(root) = root.canonicalize() else {
        return fallback();
    };
    let Ok(bytes) =
        confined(&root, MANIFEST, false).and_then(|path| read_limited(&path, MAX_OWNED_FILE_BYTES))
    else {
        return fallback();
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return fallback();
    };
    let value = match toml::from_str::<toml::Value>(text) {
        Ok(value) => value,
        Err(e) => {
            return vec![report(
                MANIFEST,
                "toml_syntax",
                &e.to_string(),
                None,
                e.span().and_then(|s| toml_position(text, s.start)),
            )];
        }
    };
    if value
        .get("schema_version")
        .and_then(toml::Value::as_integer)
        != Some(i64::from(mir_engine::SCHEMA_VERSION))
    {
        return fallback();
    }
    let manifest = match toml::from_str::<Manifest>(text) {
        Ok(manifest) => manifest,
        Err(e) => {
            return vec![report(
                MANIFEST,
                "toml_schema",
                &e.to_string(),
                None,
                e.span().and_then(|s| toml_position(text, s.start)),
            )];
        }
    };
    if let Some(diagnostic) = json_error::<mir_engine::Scene>(&root, SCENE, MAX_SCENE_BYTES) {
        return vec![diagnostic];
    }
    if manifest.scene_graph {
        if let Some(diagnostic) = json_error::<mir_engine::authoring::SceneGraph>(
            &root,
            "scenes/graph.json",
            MAX_OWNED_FILE_BYTES,
        ) {
            return vec![diagnostic];
        }
    }
    // read_project_files has already migrated and deserialized the aggregate
    // document. On semantic failures, annotate common broken references using
    // the same scene scope and typed references as Project::validate.
    let Ok((project, _)) = read_project_files(&root, None) else {
        return fallback();
    };
    if project.validate().is_ok() {
        return fallback();
    }
    let mut diagnostics = Vec::new();
    for scene in project.scenes() {
        let file = if scene.id == project.scene.id {
            SCENE
        } else {
            "scenes/graph.json"
        };
        let ids: BTreeSet<_> = scene.entities.iter().map(|entity| entity.id).collect();
        for entity in &scene.entities {
            let mut reference = |field: &str, id: Uuid| {
                if !ids.contains(&id) {
                    diagnostics.push(report(
                        file,
                        "unknown_entity_reference",
                        &format!("{}: {field} references missing entity {id}", entity.name),
                        Some(entity.id),
                        None,
                    ));
                }
            };
            if let Some(id) = entity.parent {
                reference("parent", id);
            }
            if let Some(id) = entity.camera.and_then(|c| c.target) {
                reference("camera.target", id);
            }
            if let Some(joint) = entity.joint {
                reference("joint.target", joint.target);
            }
            mir_engine::scene::component_entity_references(
                entity,
                &project.components,
                &mut |id| reference("component", id),
            );
        }
    }
    // Include the authoritative validation failure even if it is a constraint we
    // cannot localize yet, rather than treating our annotations as exhaustive.
    if diagnostics.is_empty() {
        return fallback();
    }
    diagnostics.extend(fallback());
    diagnostics
}
