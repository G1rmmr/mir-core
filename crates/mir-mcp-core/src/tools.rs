//! The tool catalog and its executor.
//!
//! The tools are generic on purpose: read the document, patch an entity, apply a
//! transaction of edit operations. Every write goes through
//! [`ProjectSession::apply_transaction`], the same validation and Undo path the
//! editor uses, and carries the project ID and revision it was based on.
use crate::{Permission, debug, schema};
use mir_editor_core::{Edit, Transaction};
use mir_engine::{
    Entity, Project,
    authoring::FrameClip,
    input::{Bindings, InputFrame},
    runtime::{
        Diagnostic, Input, Runtime,
        checkpoint::state_hash,
        exposure_trace::{InputEndPolicy, MAX_TICKS},
    },
};
use mir_project::{
    assets, compiler, confined, platform::Platform, project::ProjectSession, read_limited,
    rust_scripts,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Largest document fragment `read` returns in one call.
const MAX_READ_BYTES: usize = 256 * 1024;
const MAX_ASSET_FILES: usize = 2000;
const MAX_INSPECTED: usize = 32;
const MAX_INPUT_SEGMENTS: usize = 4096;
const PLAYER_TEMPLATE_BYTES: u64 = 256 * 1024 * 1024;

/// The tool that resolves a recovery conflict. The host runs it, because it closes and
/// reopens the project.
pub const DISCARD_RECOVERY_DRAFT: &str = "discard_recovery_draft";

/// Advice for a client whose edits conflict with files changed outside MIR.
pub const RECOVERY_CONFLICT_ADVICE: &str = "To keep the files on disk, call discard_recovery_draft: it backs the unsaved edits up under .mir/backup and discards them. To keep the edits instead, restore the changed files.";

/// Tools that only read, which stay available while a recovery conflict blocks the rest.
pub fn reads_only(name: &str) -> bool {
    catalog()
        .iter()
        .any(|tool| tool["name"] == name && tool["annotations"]["readOnlyHint"] == true)
}

/// What a tool needs when it only reads the document and the project's files.
pub struct Document<'a> {
    pub project: &'a Project,
    pub root: &'a Path,
    pub revision: u64,
}

pub struct Outcome {
    pub value: Value,
    /// The project document or its files changed, so an attached editor must refresh.
    pub changed: bool,
}

fn read_only(value: Value) -> Result<Outcome, String> {
    Ok(Outcome {
        value,
        changed: false,
    })
}

fn changed(value: Value) -> Result<Outcome, String> {
    Ok(Outcome {
        value,
        changed: true,
    })
}

/// How a tool touches its surroundings, reported to the client as MCP annotations.
#[derive(Clone, Copy)]
enum Effect {
    /// Reads only.
    Read,
    /// Adds without replacing or removing anything.
    Add,
    /// Replaces or removes project data or files.
    Replace,
    /// Runs a compiler or the game; project data is left alone.
    Execute,
}

fn tool(
    name: &str,
    description: &str,
    properties: Value,
    required: &[&str],
    effect: Effect,
) -> Value {
    let (read, destructive) = match effect {
        Effect::Read => (true, false),
        Effect::Add | Effect::Execute => (false, false),
        Effect::Replace => (false, true),
    };
    json!({
        "name": name,
        "description": description,
        "inputSchema": {
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false,
        },
        "annotations": {"readOnlyHint": read, "destructiveHint": destructive, "openWorldHint": false},
    })
}

fn write(extra: Value) -> Value {
    let mut schema = json!({
        "project_id": {"type": "string", "format": "uuid", "description": "From project_info."},
        "base_revision": {"type": "integer", "minimum": 0, "description": "The revision this change was based on, from project_info or the last write."},
    });
    schema
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    schema
}

pub fn catalog() -> Vec<Value> {
    let id = json!({"type": "string", "format": "uuid"});
    let vec3 = json!({"type": "array", "minItems": 3, "maxItems": 3, "items": {"type": "number"}});
    let path = json!({"type": "string", "minLength": 1});
    vec![
        tool(
            "project_info",
            "Read the project ID, current revision, scenes and counts. Start here; writes need the ID and revision.",
            json!({}),
            &[],
            Effect::Read,
        ),
        tool(
            "describe_schema",
            "Explain the document shapes these tools accept: entity fields and templates, edit operations, project components, run input, scripts. Read before writing an unfamiliar shape.",
            json!({
                "topic": {"type": "string", "enum": schema::TOPICS},
                "entity_id": {"type": "string", "format": "uuid", "description": "For topic entity, fit mir.collider to this entity in the editing scene, including parent scale."},
            }),
            &[],
            Effect::Read,
        ),
        tool(
            "query_entities",
            "List entities of a scene (the editing scene by default), filtered by name, parent or the fields they use. Paged.",
            json!({
                "scene_id": id,
                "joint_owner": {"type": "string", "format": "uuid", "description": "Only valid mir.joint targets for this owner in the editing scene."},
                "name_contains": {"type": "string"},
                "has": {"type": "array", "items": {"type": "string"}, "description": "Entity fields and component names that must be set, e.g. [\"camera\"], [\"visual\", \"body\"] or [\"mir.player_controller\"]."},
                "parent": {"type": ["string", "null"], "description": "A parent entity ID, or null for root entities."},
                "offset": {"type": "integer", "minimum": 0},
                "limit": {"type": "integer", "minimum": 1, "maximum": 200},
            }),
            &[],
            Effect::Read,
        ),
        tool(
            "get_entity",
            "Read one entity with all of its fields. Searches every scene unless scene_id is given.",
            json!({"entity_id": id, "scene_id": id}),
            &["entity_id"],
            Effect::Read,
        ),
        tool(
            "read",
            "Read any part of the project document by JSON pointer, e.g. /settings, /flow, /scene/entities/0, /scripts. An empty pointer lists the top-level keys.",
            json!({"pointer": {"type": "string"}}),
            &[],
            Effect::Read,
        ),
        tool(
            "list_assets",
            "List registered textures, sound clips, animation assets, scripts and the files under assets/.",
            json!({}),
            &[],
            Effect::Read,
        ),
        tool(
            "list_prefabs",
            "List the project's prefabs: name, runtime capacity (max_instances, 0 for placed-only), nodes, and the instances placed in each scene, with stale overrides and drift found in instances.",
            json!({}),
            &[],
            Effect::Read,
        ),
        tool(
            "create_prefab",
            "Turn a root entity of the editing scene and its descendants into a prefab; they become its first linked instance. max_instances above 0 lets scripts and rules spawn up to that many copies at runtime.",
            write(json!({
                "root_id": id,
                "name": {"type": "string", "minLength": 1, "maxLength": 64},
                "max_instances": {"type": "integer", "minimum": 0, "maximum": mir_engine::prefab::MAX_PREFAB_INSTANCES},
            })),
            &["project_id", "base_revision", "root_id", "name"],
            Effect::Add,
        ),
        tool(
            "place_prefab",
            "Place a linked instance of a prefab in the editing scene. Returns the root entity ID.",
            write(json!({
                "prefab_id": id,
                "position": vec3,
                "parent": {"type": ["string", "null"], "format": "uuid"},
            })),
            &["project_id", "base_revision", "prefab_id"],
            Effect::Add,
        ),
        tool(
            "update_prefab",
            "Rename a prefab, change its max_instances, or patch one of its nodes with a JSON merge patch; every instance in every scene follows in the same Undo step, keeping its overrides.",
            write(json!({
                "prefab_id": id,
                "name": {"type": "string", "minLength": 1, "maxLength": 64},
                "max_instances": {"type": "integer", "minimum": 0, "maximum": mir_engine::prefab::MAX_PREFAB_INSTANCES},
                "node_id": id,
                "patch": {"type": "object", "description": "JSON merge patch over the node given by node_id; null removes a field, except inside a project component's fields, where null is the value."},
            })),
            &["project_id", "base_revision", "prefab_id"],
            Effect::Replace,
        ),
        tool(
            "prefab_overrides",
            "Apply an instance entity's overridden fields to its prefab (updating every instance) or revert them to the prefab's values. pointers are JSON pointers such as /visual/color; empty means every override.",
            write(json!({
                "action": {"type": "string", "enum": ["apply", "revert"]},
                "entity_id": id,
                "pointers": {"type": "array", "items": {"type": "string"}},
            })),
            &["project_id", "base_revision", "action", "entity_id"],
            Effect::Replace,
        ),
        tool(
            "unlink_prefab_instance",
            "Turn the instance containing an entity into ordinary entities that no longer follow the prefab.",
            write(json!({"entity_id": id})),
            &["project_id", "base_revision", "entity_id"],
            Effect::Replace,
        ),
        tool(
            "delete_prefab",
            "Delete a prefab. Its instances stay as ordinary entities; a prefab that rules, logic graphs or other prefabs still use is refused.",
            write(json!({"prefab_id": id})),
            &["project_id", "base_revision", "prefab_id"],
            Effect::Replace,
        ),
        tool(
            "create_entity",
            "Create an entity in the editing scene from a template, optionally adjusted by a JSON merge patch (null inside a project component's fields is the field's value). Returns its ID.",
            write(json!({
                "template": {"type": "string", "enum": ["empty", "sprite", "label", "button", "panel", "camera"]},
                "name": {"type": "string", "minLength": 1, "maxLength": 128},
                "position": vec3,
                "patch": {"type": "object", "description": "Merged over the template before validation."},
            })),
            &["project_id", "base_revision", "template", "name"],
            Effect::Add,
        ),
        tool(
            "patch_entity",
            "Change fields of one entity in the editing scene with a JSON merge patch: objects merge, other values replace, null removes a field or a component. Inside a project component's fields null is the value itself, as entity and asset fields hold when unset. One Undo step; a patch that changes nothing adds none.",
            write(json!({"entity_id": id, "patch": {"type": "object"}})),
            &["project_id", "base_revision", "entity_id", "patch"],
            Effect::Replace,
        ),
        tool(
            "apply_edits",
            "Apply edit operations as one transaction and one Undo step: create, update and delete entities, switch and rename scenes, define components and systems, set project settings and more. describe_schema topic \"edits\" lists them. A create operation's entity is merged over an empty entity like a patch_entity patch, so null inside a project component's fields is the value. write_script needs the scripts permission.",
            write(json!({
                "label": {"type": "string", "maxLength": 200, "description": "Shown in the editor's history."},
                "operations": {"type": "array", "minItems": 1, "maxItems": 256, "items": {"type": "object"}},
            })),
            &["project_id", "base_revision", "operations"],
            Effect::Replace,
        ),
        tool(
            "history",
            "Undo or redo one step of the project's edit history.",
            write(json!({"action": {"type": "string", "enum": ["undo", "redo"]}})),
            &["project_id", "base_revision", "action"],
            Effect::Replace,
        ),
        tool(
            "import_texture",
            "Register a PNG that is already inside the project folder as a texture. Returns the texture ID to use in visuals and animation frames.",
            write(json!({
                "path": {"type": "string", "minLength": 1, "description": "Path relative to the project folder, e.g. assets/hero.png."},
                "name": {"type": "string", "minLength": 1, "maxLength": 128},
            })),
            &["project_id", "base_revision", "path"],
            Effect::Add,
        ),
        tool(
            "save_project",
            "Write the current revision to the project files, replacing their previous contents. Until then edits live in a recovery draft.",
            write(json!({})),
            &["project_id", "base_revision"],
            Effect::Replace,
        ),
        tool(
            DISCARD_RECOVERY_DRAFT,
            "Resolve a conflict between the unsaved edits and project files changed outside MIR by keeping the files: copy the recovery draft to .mir/backup/recovery-<time>/session.json, then discard it and reload the files on disk. Refused when there is no such conflict. Edits in the backup are not applied again; restore them by hand. Only mir mcp offers this; the editor keeps its project open.",
            write(json!({})),
            &["project_id", "base_revision"],
            Effect::Replace,
        ),
        tool(
            "check",
            "Validate the project and report problems. With compile_scripts it also compiles the Rust scripts and reports rustc errors (build permission).",
            json!({"compile_scripts": {"type": "boolean"}}),
            &[],
            Effect::Execute,
        ),
        tool(
            "build",
            "Compile the current revision, unsaved edits included, into .mir/export/game.json, replacing the previous package (build permission).",
            json!({}),
            &[],
            Effect::Replace,
        ),
        tool(
            "run",
            "Compile and run the game without a window for a number of fixed ticks (60 per second) and report the state hash, script errors and inspected entities (run permission). Runs the current revision, unsaved edits included.",
            json!({
                "ticks": {"type": "integer", "minimum": 1, "maximum": MAX_TICKS},
                "scene": {"type": "string", "enum": ["start", "editing"], "description": "start plays from the game's start scene (default); editing plays the editing scene."},
                "inputs": {"type": "array", "maxItems": MAX_INPUT_SEGMENTS, "items": {"type": "object"}, "description": "Each segment has ticks plus either a v2 frame or the named fields move_x, move_y, jump, dash, actions and clicked_button. Undeclared action names are ignored and reported in warnings. See describe_schema topic \"input\"."},
                "input_end": {"type": "string", "enum": ["stop", "neutral", "loop"], "default": "neutral", "description": "When the last recorded tick is consumed: stop early, supply neutral inputs (default), or loop the recording. For empty input, stop runs zero ticks and neutral/loop supply neutral inputs."},
                "inspect": {"type": "array", "maxItems": MAX_INSPECTED, "items": id, "description": "Entities to report after the last tick."},
            }),
            &["ticks"],
            Effect::Execute,
        ),
        tool(
            "export",
            "Export a distributable game to a folder outside the project (export permission). A relative output is resolved against the folder that holds the project; a folder inside the project is refused. web needs runtime, the folder with the built web player; windows, linux and macos need template, a mir-player built for that platform, or MIR_PLAYER_TEMPLATE.",
            json!({
                "target": {"type": "string", "enum": ["web", "windows", "linux", "macos"]},
                "output": {"type": "string", "minLength": 1, "description": "A folder outside the project: absolute, or relative to the folder that holds the project. Created when missing."},
                "runtime": path,
                "template": path,
            }),
            &["target", "output"],
            Effect::Replace,
        ),
        tool(
            "debug",
            "Keep one game running between calls and control its time. start compiles and starts the current revision, unsaved edits included; step advances fixed ticks (60 per second) with held input and reports events, script errors and inspected entities; inspect reads entities and game variables; save and restore name a checkpoint or go back to an earlier tick; capture writes a PNG of the screen where the build has a GPU renderer; status; stop. start, step and restore need the run permission. See describe_schema topic \"debug\".",
            json!({
                "action": {"type": "string", "enum": debug::ACTIONS},
                "scene": {"type": "string", "enum": ["start", "editing"], "description": "start: play from the game's start scene (default) or the editing scene."},
                "ticks": {"type": "integer", "minimum": 1, "maximum": MAX_TICKS, "description": "step: ticks to advance (default 1)."},
                "input": {"type": "object", "description": "Hold either a v2 frame or the named fields move_x, move_y, jump, dash, actions and click. A UI click lasts one tick. Undeclared action names are ignored and reported in warnings."},
                "stop_on_events": {"type": "array", "items": {"type": "string", "enum": debug::EVENTS}, "description": "step: stop after the tick in which one of these events happens."},
                "inspect": {"type": "array", "maxItems": MAX_INSPECTED, "items": id, "description": "step and inspect: entities to report in full. inspect without it lists every entity."},
                "name": {"type": "string", "minLength": 1, "maxLength": 64, "description": "save and restore: the checkpoint name."},
                "tick": {"type": "integer", "minimum": 0, "description": "restore: go back to this tick instead of a named checkpoint."},
                "width": {"type": "integer", "minimum": 16, "maximum": 2048, "description": "capture: image width (default 640)."},
                "height": {"type": "integer", "minimum": 16, "maximum": 2048, "description": "capture: image height (default 360)."},
            }),
            &["action"],
            Effect::Execute,
        ),
    ]
}

/// Permissions a call needs before it may run. The answer depends only on the
/// call, so a server can ask the user before it reaches the project.
pub fn required_permissions(name: &str, arguments: &Value) -> Vec<Permission> {
    match name {
        "check" if arguments["compile_scripts"] == true => vec![Permission::Build],
        "build" => vec![Permission::Build],
        "run" => vec![Permission::Run],
        "debug"
            if arguments["action"]
                .as_str()
                .is_some_and(|action| debug::RUNNING_ACTIONS.contains(&action)) =>
        {
            vec![Permission::Run]
        }
        "export" => vec![Permission::Export],
        "apply_edits"
            if arguments["operations"]
                .as_array()
                .is_some_and(|operations| {
                    operations
                        .iter()
                        .any(|operation| matches!(operation["type"].as_str(), Some("write_script" | "rename_event")))
                }) =>
        {
            vec![Permission::Scripts]
        }
        _ => Vec::new(),
    }
}

/// An optional argument read by hand: absent or null means not given, any other value
/// must have the declared type.
fn optional<'a, T>(
    arguments: &'a Value,
    key: &str,
    read: fn(&'a Value) -> Option<T>,
    expected: &str,
) -> Result<Option<T>, String> {
    match arguments.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => read(value)
            .map(Some)
            .ok_or_else(|| format!("{key} must be {expected}")),
    }
}

fn parse<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, String> {
    serde_json::from_value(value).map_err(|e| e.to_string())
}

fn editing_entity(project: &Project, id: Uuid) -> Result<&Entity, &'static str> {
    project.scene.entities.iter().find(|entity| entity.id == id).ok_or(
        "Entity is not in the editing scene. Switch with the select_scene operation of apply_edits.",
    )
}

/// Where a merge patch is inside an entity document.
#[derive(Clone, Copy)]
enum Level {
    Entity,
    Components,
    /// The fields of a project component, where null is a value: entity and asset
    /// fields are null when unset, and a component needs every declared field.
    ProjectFields,
    Other,
}

/// RFC 7386 JSON merge patch over an entity document, except that null is kept as the
/// value of a project component's field instead of removing it. Null in place of a
/// whole component still removes the component.
fn merge(target: &mut Value, patch: &Value) {
    merge_at(target, patch, Level::Entity);
}

fn merge_at(target: &mut Value, patch: &Value, level: Level) {
    let Value::Object(patch) = patch else {
        *target = patch.clone();
        return;
    };
    if !target.is_object() {
        *target = Value::Object(Map::new());
    }
    let fields = target.as_object_mut().unwrap();
    for (key, value) in patch {
        if value.is_null() && !matches!(level, Level::ProjectFields) {
            fields.remove(key);
            continue;
        }
        let next = match level {
            Level::Entity if key == "components" => Level::Components,
            Level::Components if !key.starts_with(mir_engine::native::PREFIX) => {
                Level::ProjectFields
            }
            _ => Level::Other,
        };
        merge_at(fields.entry(key.clone()).or_insert(Value::Null), value, next);
    }
}

fn patched(entity: &Entity, patch: &Value) -> Result<Entity, String> {
    if !patch.is_object() {
        return Err("patch must be an object".into());
    }
    let mut document = json!(entity);
    merge(&mut document, patch);
    let next: Entity = parse(document)?;
    if next.id != entity.id {
        return Err("A patch cannot change an entity's id".into());
    }
    Ok(next)
}

fn commit(
    session: &mut ProjectSession,
    label: String,
    operations: Vec<Edit>,
) -> Result<(), String> {
    session.apply_transaction(&Transaction {
        request_id: Uuid::new_v4(),
        project_id: session.editor.project.id,
        base_revision: session.editor.revision,
        label,
        operations,
    })
}

/// Entity fields that are set, beyond the ones every entity has, then the names of its
/// components: standard ones such as `mir.player_controller` and the project's own.
fn used_fields(entity: &Entity) -> Vec<String> {
    let Value::Object(mut fields) = json!(entity) else {
        return Vec::new();
    };
    let components = fields.remove("components");
    fields
        .into_iter()
        .filter(|(key, value)| {
            !matches!(key.as_str(), "id" | "name" | "parent" | "transform")
                && !value.is_null()
                && *value != json!(false)
                && value.as_object().is_none_or(|map| !map.is_empty())
        })
        .map(|(key, _)| key)
        .chain(
            components
                .as_ref()
                .and_then(Value::as_object)
                .into_iter()
                .flat_map(|components| components.keys().cloned()),
        )
        .collect()
}

fn project_info(session: &ProjectSession) -> Value {
    let project = &session.editor.project;
    json!({
        "project_id": project.id,
        "name": project.name,
        "revision": session.editor.revision,
        "unsaved": session.editor.revision != session.editor.saved_revision,
        "recovered_draft": session.recovered,
        "recovery_conflict": session.recovery_conflict(),
        "can_undo": session.editor.next_history_id(false).is_some(),
        "can_redo": session.editor.next_history_id(true).is_some(),
        "physics": {
            "version": project.settings.physics.version,
            "gravity": project.settings.physics.gravity,
        },
        "editing_scene": project.scene.id,
        "start_scene": project.flow.start,
        "scene_links": project.flow.links,
        "additive": project.flow.additive,
        "scenes": project.scenes().map(|scene| json!({"id": scene.id, "name": scene.name, "entities": scene.entities.len()})).collect::<Vec<_>>(),
        "counts": {
            "textures": project.textures.len(),
            "sound_clips": project.sound_clips.len(),
            "animation_assets": project.animation_assets.len(),
            "scripts": project.scripts.len(),
            "components": project.components.len(),
            "systems": project.systems.len(),
            "timers": project.timers.len(),
        },
        "limits": {
            "max_entities": project.settings.max_entities,
            "world_rows": project.scenes().map(|scene| (scene.id.to_string(), json!(mir_engine::scene_graph::world_capacity(project, scene).rows()))).collect::<serde_json::Map<_, _>>(),
            "max_components": project.settings.max_components,
            "max_systems": project.settings.max_systems,
            "script_limits": project.settings.script_limits,
            "time": {
                "timers": project.settings.time.timers,
                "tweens": project.settings.time.tweens,
                "max_time_scale": mir_engine::time::MAX_TIME_SCALE,
            },
        },
    })
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Query {
    scene_id: Option<Uuid>,
    joint_owner: Option<Uuid>,
    name_contains: Option<String>,
    has: Vec<String>,
    // Absent means any parent; null means root entities.
    #[serde(deserialize_with = "present")]
    parent: Option<Option<Uuid>>,
    offset: usize,
    limit: Option<usize>,
}

fn present<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<Uuid>>, D::Error> {
    Option::<Uuid>::deserialize(deserializer).map(Some)
}

fn query_entities(project: &Project, query: Query) -> Result<Value, String> {
    let scene = match query.scene_id {
        Some(id) => project
            .scenes()
            .find(|scene| scene.id == id)
            .ok_or("Unknown scene")?,
        None => &project.scene,
    };
    let limit = query.limit.unwrap_or(50);
    if !(1..=200).contains(&limit) {
        return Err("limit must be 1-200".into());
    }
    let candidates: Box<dyn Iterator<Item = &Entity> + '_> = match query.joint_owner {
        Some(owner) => {
            if scene.id != project.scene.id {
                return Err("joint_owner only applies to the editing scene".into());
            }
            Box::new(project.joint_targets(editing_entity(project, owner)?))
        }
        None => Box::new(scene.entities.iter()),
    };
    let needle = query.name_contains.map(|name| name.to_lowercase());
    let matches: Vec<(&Entity, Vec<String>)> = candidates
        .filter(|entity| {
            needle
                .as_ref()
                .is_none_or(|needle| entity.name.to_lowercase().contains(needle))
        })
        .filter(|entity| query.parent.is_none_or(|parent| entity.parent == parent))
        .map(|entity| (entity, used_fields(entity)))
        .filter(|(_, used)| query.has.iter().all(|field| used.contains(field)))
        .collect();
    Ok(json!({
        "scene_id": scene.id,
        "total": matches.len(),
        "entities": matches.iter().skip(query.offset).take(limit).map(|(entity, used)| json!({
            "id": entity.id,
            "name": entity.name,
            "parent": entity.parent,
            "position": entity.transform.position,
            "uses": used,
        })).collect::<Vec<_>>(),
    }))
}

fn read_pointer(project: &Project, pointer: &str) -> Result<Value, String> {
    let document = json!(project);
    if pointer.is_empty() {
        let keys: Vec<&String> = document
            .as_object()
            .map(|map| map.keys().collect())
            .unwrap_or_default();
        return Ok(json!({"keys": keys}));
    }
    let value = document.pointer(pointer).ok_or(
        "Nothing at this pointer. Pointers start with / and name object keys or array indexes.",
    )?;
    let bytes = serde_json::to_vec(value).map_err(|e| e.to_string())?.len();
    if bytes > MAX_READ_BYTES {
        let hint = match value {
            Value::Object(map) => format!(
                "an object with keys {:?}",
                map.keys().take(40).collect::<Vec<_>>()
            ),
            Value::Array(items) => format!("an array of {} items", items.len()),
            _ => "a long value".into(),
        };
        return Err(format!(
            "{bytes} bytes exceed the {MAX_READ_BYTES} byte limit. This is {hint}; read a narrower pointer."
        ));
    }
    Ok(json!({"pointer": pointer, "value": value}))
}

fn asset_files(directory: &Path, relative: &str, files: &mut Vec<Value>) -> Result<bool, String> {
    let mut entries: Vec<_> = std::fs::read_dir(directory)
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .collect();
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        // Dot folders hold MIR's own stores, such as content-addressed textures.
        if name.starts_with('.') {
            continue;
        }
        let path = format!("{relative}/{name}");
        let kind = entry.file_type().map_err(|e| e.to_string())?;
        if kind.is_dir() {
            if !asset_files(&entry.path(), &path, files)? {
                return Ok(false);
            }
        } else if kind.is_file() {
            if files.len() == MAX_ASSET_FILES {
                return Ok(false);
            }
            files.push(json!({"path": path, "bytes": entry.metadata().map_or(0, |m| m.len())}));
        }
    }
    Ok(true)
}

fn list_assets(session: &ProjectSession) -> Result<Value, String> {
    let project = &session.editor.project;
    let mut files = Vec::new();
    let assets = session.root.join("assets");
    let complete = !assets.is_dir() || asset_files(&assets, "assets", &mut files)?;
    Ok(json!({
        "textures": project.textures.iter().map(|(id, texture)| json!({
            "id": id, "name": texture.name, "folder": texture.folder, "width": texture.width, "height": texture.height,
        })).collect::<Vec<_>>(),
        "sound_clips": project.sound_clips.keys().collect::<Vec<_>>(),
        "animation_assets": project.animation_assets.keys().collect::<Vec<_>>(),
        "prefabs": project.prefabs.values().map(|prefab| json!({
            "id": prefab.id,
            "name": prefab.name,
            "path": mir_project::project::prefab_path(prefab.id),
        })).collect::<Vec<_>>(),
        "scripts": project.scripts.keys().collect::<Vec<_>>(),
        "files": files,
        "files_truncated": !complete,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    template: String,
    name: String,
    #[serde(default)]
    position: [f32; 3],
    #[serde(default)]
    patch: Option<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Patch {
    entity_id: Uuid,
    patch: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Edits {
    #[serde(default)]
    label: Option<String>,
    operations: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct History {
    action: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Import {
    path: String,
    #[serde(default)]
    name: Option<String>,
}

fn apply_edits(session: &mut ProjectSession, edits: Edits) -> Result<Outcome, String> {
    let mut created = Vec::new();
    let mut operations = Vec::with_capacity(edits.operations.len());
    for (index, mut operation) in edits.operations.into_iter().enumerate() {
        // A created entity is merged over an empty one, so a caller sets only what it needs.
        if operation["type"] == "create"
            && let Some(entity) = operation
                .get_mut("entity")
                .filter(|entity| entity.is_object())
        {
            let mut complete = json!(Entity::empty(
                entity["name"].as_str().unwrap_or("Entity"),
                [0.; 3]
            ));
            merge(&mut complete, entity);
            created.push(complete["id"].clone());
            *entity = complete;
        }
        operations.push(parse::<Edit>(operation).map_err(|e| format!("operations[{index}]: {e}"))?);
    }
    let count = operations.len();
    commit(
        session,
        edits.label.unwrap_or_else(|| "MCP: apply_edits".into()),
        operations,
    )?;
    changed(json!({"revision": session.editor.revision, "operations": count, "created": created}))
}

fn list_prefabs(project: &Project) -> Value {
    let diagnostics = project.diagnostics();
    json!({
        "prefabs": project.prefabs.values().map(|prefab| {
            let instances: Vec<Value> = project
                .scenes()
                .flat_map(|scene| {
                    scene
                        .entities
                        .iter()
                        .filter(|entity| {
                            entity.prefab.as_ref().is_some_and(|link| {
                                link.prefab == prefab.id && link.node == prefab.entities[0].id
                            })
                        })
                        .map(move |entity| json!({"scene_id": scene.id, "root_id": entity.id}))
                })
                .collect();
            json!({
                "id": prefab.id,
                "name": prefab.name,
                "max_instances": prefab.max_instances,
                "spawnable": prefab.spawnable(),
                "nodes": prefab.entities.iter().map(|node| json!({
                    "id": node.id, "name": node.name, "parent": node.parent,
                })).collect::<Vec<_>>(),
                "instances": instances,
            })
        }).collect::<Vec<_>>(),
        "diagnostics": diagnostics,
    })
}

/// The dedicated prefab tools, each one transaction built from one edit operation.
fn prefab_tool(session: &mut ProjectSession, name: &str, arguments: Value) -> Result<Outcome, String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Create {
        root_id: Uuid,
        name: String,
        #[serde(default)]
        max_instances: u16,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Place {
        prefab_id: Uuid,
        #[serde(default)]
        position: [f32; 3],
        #[serde(default)]
        parent: Option<Uuid>,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Update {
        prefab_id: Uuid,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        max_instances: Option<u16>,
        #[serde(default)]
        node_id: Option<Uuid>,
        #[serde(default)]
        patch: Option<Value>,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Overrides {
        action: String,
        entity_id: Uuid,
        #[serde(default)]
        pointers: Vec<String>,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Target {
        #[serde(default)]
        entity_id: Option<Uuid>,
        #[serde(default)]
        prefab_id: Option<Uuid>,
    }
    let (label, edit, result) = match name {
        "create_prefab" => {
            let create: Create = parse(arguments)?;
            let id = Uuid::new_v4();
            (
                format!("MCP: create prefab {}", create.name),
                Edit::CreatePrefab {
                    id,
                    name: create.name,
                    root: create.root_id,
                    max_instances: create.max_instances,
                },
                json!({"prefab_id": id}),
            )
        }
        "place_prefab" => {
            let place: Place = parse(arguments)?;
            let root_id = Uuid::new_v4();
            (
                "MCP: place prefab".into(),
                Edit::PlacePrefab {
                    prefab: place.prefab_id,
                    root_id,
                    transform: mir_engine::Transform {
                        position: place.position,
                        ..Default::default()
                    },
                    parent: place.parent,
                },
                json!({"root_id": root_id}),
            )
        }
        "update_prefab" => {
            let update: Update = parse(arguments)?;
            let mut prefab = session
                .editor
                .project
                .prefabs
                .get(&update.prefab_id)
                .ok_or("Prefab not found")?
                .clone();
            if let Some(name) = update.name {
                prefab.name = name;
            }
            if let Some(max) = update.max_instances {
                prefab.max_instances = max;
            }
            match (update.node_id, update.patch) {
                (Some(node), Some(patch)) => {
                    let index = prefab
                        .entities
                        .iter()
                        .position(|entity| entity.id == node)
                        .ok_or("Node not found in the prefab")?;
                    prefab.entities[index] = patched(&prefab.entities[index], &patch)?;
                }
                (None, None) => {}
                _ => return Err("node_id and patch go together".into()),
            }
            (
                format!("MCP: update prefab {}", prefab.name),
                Edit::SetPrefab { prefab },
                json!({"prefab_id": update.prefab_id}),
            )
        }
        "prefab_overrides" => {
            let overrides: Overrides = parse(arguments)?;
            let entity = overrides.entity_id;
            let pointers = overrides.pointers;
            // mir-editor-core refuses pointers the instance does not override.
            let edit = match overrides.action.as_str() {
                "apply" => Edit::ApplyPrefabOverrides { entity, pointers },
                "revert" => Edit::RevertPrefabOverrides { entity, pointers },
                _ => return Err("action must be apply or revert".into()),
            };
            ("MCP: prefab overrides".into(), edit, json!({"entity_id": entity}))
        }
        "unlink_prefab_instance" => {
            let target: Target = parse(arguments)?;
            let entity = target.entity_id.ok_or("Missing entity_id")?;
            (
                "MCP: unlink prefab instance".into(),
                Edit::UnlinkPrefabInstance { entity },
                json!({"entity_id": entity}),
            )
        }
        _ => {
            let target: Target = parse(arguments)?;
            let id = target.prefab_id.ok_or("Missing prefab_id")?;
            (
                "MCP: delete prefab".into(),
                Edit::DeletePrefab { id },
                json!({"prefab_id": id}),
            )
        }
    };
    commit(session, label, vec![edit])?;
    let mut result = result;
    result["revision"] = json!(session.editor.revision);
    changed(result)
}

fn import_texture(session: &mut ProjectSession, import: Import) -> Result<Outcome, String> {
    let file = confined(&session.root, &import.path, false)?;
    let bytes = read_limited(&file, assets::MAX_FILE_BYTES as u64)?;
    let name = match import.name {
        Some(name) => name,
        None => file.file_stem().map_or_else(
            || "Texture".into(),
            |stem| stem.to_string_lossy().into_owned(),
        ),
    };
    let (id, texture) = assets::stage_texture(session, &name, &bytes)?;
    let registered = session.editor.project.textures.contains_key(&id);
    if !registered {
        commit(
            session,
            format!("MCP: import {name}"),
            vec![Edit::RegisterTexture {
                id,
                texture: texture.clone(),
            }],
        )?;
    }
    changed(json!({
        "texture_id": id,
        "width": texture.width,
        "height": texture.height,
        "already_registered": registered,
        "revision": session.editor.revision,
    }))
}

fn diagnostic(diagnostic: &Diagnostic) -> Value {
    json!(diagnostic)
}

fn check(project: &Project, compile_scripts: bool) -> Value {
    let mut project = project.clone();
    let mut diagnostics = Vec::new();
    if compile_scripts {
        if let Err(error) = rust_scripts::prepare(&mut project) {
            diagnostics.push(diagnostic(&error));
        }
        diagnostics.extend(
            mir_engine::runtime::validate_scripts(&project)
                .iter()
                .map(diagnostic),
        );
    }
    if let Err(message) = project.validate() {
        diagnostics.push(json!({"file": "mir.project.toml", "entity": null, "message": message}));
    }
    // Prefab findings never block a change, so they are warnings.
    let warnings = project.diagnostics();
    json!({
        "ok": diagnostics.is_empty(),
        "diagnostics": diagnostics,
        "warnings": warnings,
        "scripts": project.scripts.len(),
        "scripts_compiled": compile_scripts,
    })
}

fn build(document: &Document) -> Result<Value, String> {
    let relative = ".mir/export/game.json";
    let output = confined(document.root, relative, true)?;
    let report =
        mir_project::export::game_json_with_report(document.project, document.root, &output)?;
    let report = serde_json::to_value(&report).map_err(|e| e.to_string())?;
    let count = |key: &str| report[key].as_object().map_or(0, Map::len);
    Ok(json!({
        "output": relative,
        "revision": document.revision,
        "scenes": count("scene_builds"),
        "textures": count("textures"),
        "script_modules": count("guests"),
    }))
}

/// Report each typo once per request. It is not a script diagnostic and must
/// never stop a running game, or be emitted again on checkpoint restore.
#[derive(Default)]
pub(crate) struct InputWarnings(std::collections::BTreeMap<String, usize>);

impl InputWarnings {
    pub(crate) fn frame(
        &mut self,
        bindings: &Bindings,
        mut input: Input,
        segment: usize,
    ) -> Result<InputFrame, String> {
        if let Some(frame) = input.frame.take() {
            if input != Input::default() {
                return Err(format!(
                    "Input segment {segment} mixes frame and named input fields"
                ));
            }
            frame.validate(bindings.custom_actions().count())?;
            return Ok(*frame);
        }
        for name in bindings.undeclared_actions(&input.actions) {
            self.0.entry(name.to_owned()).or_insert(segment);
        }
        Ok(InputFrame::from_input(&input, bindings.custom_actions()))
    }

    pub(crate) fn report(self, result: &mut Value) {
        if self.0.is_empty() {
            return;
        }
        result["warnings"] = Value::Array(self.0.into_iter().map(|(name, segment)| {
            Value::String(format!(
                "Input segment {segment} ignored undeclared action {name:?}. Check settings.bindings or use move_x, move_y, jump and dash for built-in controls."
            ))
        }).collect());
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Segment {
    ticks: usize,
    #[serde(default)]
    frame: Option<Box<InputFrame>>,
    #[serde(default)]
    move_x: f32,
    #[serde(default)]
    move_y: f32,
    #[serde(default)]
    jump: bool,
    #[serde(default)]
    dash: bool,
    #[serde(default)]
    actions: Vec<String>,
    /// Held like the other fields, as in a `mir replay` input file.
    #[serde(default)]
    clicked_button: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Run {
    ticks: usize,
    #[serde(default)]
    scene: Option<String>,
    #[serde(default)]
    inputs: Vec<Segment>,
    #[serde(default)]
    input_end: InputEndPolicy,
    #[serde(default)]
    inspect: Vec<Uuid>,
}

fn run(document: &Document, run: Run) -> Result<Value, String> {
    if !(1..=MAX_TICKS).contains(&run.ticks) {
        return Err(format!("ticks must be between 1 and {MAX_TICKS}"));
    }
    if run.inspect.len() > MAX_INSPECTED || run.inputs.len() > MAX_INPUT_SEGMENTS {
        return Err(format!(
            "Use at most {MAX_INSPECTED} inspected entities and {MAX_INPUT_SEGMENTS} input segments"
        ));
    }
    let editing = match run.scene.as_deref() {
        None | Some("start") => false,
        Some("editing") => true,
        Some(_) => return Err("scene must be start or editing".into()),
    };
    let mut inputs = Vec::with_capacity(run.inputs.len());
    let mut warnings = InputWarnings::default();
    let mut duration = 0;
    for (index, segment) in run.inputs.into_iter().enumerate() {
        if segment.ticks == 0 || segment.ticks > MAX_TICKS - duration {
            return Err(
                "Each input segment needs 1 or more ticks, within the tick limit in total".into(),
            );
        }
        let input = Input {
            frame: segment.frame,
            move_x: segment.move_x,
            move_y: segment.move_y,
            jump: segment.jump,
            dash: segment.dash,
            actions: segment.actions,
            clicked_button: segment.clicked_button,
        };
        let frame = warnings.frame(&document.project.settings.bindings, input, index + 1)?;
        inputs.push((segment.ticks, frame));
        duration += segment.ticks;
    }
    let entry = if editing {
        compiler::Entry::Play
    } else {
        compiler::Entry::Export
    };
    let (game, _) = compiler::PackagePlan::new(document.project, entry)?.build(document.root)?;
    game.validate()?;
    let mut runtime = if editing {
        Runtime::from_current_scene(&game.project)?
    } else {
        Runtime::new(&game.project)?
    };
    let mut completed = 0;
    let mut diagnostics = runtime.diagnostics.iter().map(diagnostic).collect::<Vec<_>>();
    let neutral = InputFrame::default();
    let frames = inputs
        .iter()
        .flat_map(|(ticks, frame)| std::iter::repeat_n(frame, *ticks));
    for (tick, frame) in run.input_end.frames(frames, run.ticks, &neutral).enumerate() {
        if runtime.first_error().is_some() {
            break;
        }
        runtime.step_frame(FrameClip::EXPOSURE_TICK_SECONDS, frame);
        completed = tick + 1;
        diagnostics.extend(runtime.tick_diagnostics().iter().map(diagnostic));
    }
    let snapshot = (!run.inspect.is_empty()).then(|| runtime.snapshot());
    let entities: Vec<Value> = run
        .inspect
        .iter()
        .map(|id| {
            let entity = snapshot
                .as_ref()
                .and_then(|scene| scene.entities.iter().find(|entity| entity.id == *id));
            json!({"id": id, "position": runtime.entity_position_2d(*id), "entity": entity})
        })
        .collect();
    let mut result = json!({
        "revision": document.revision,
        "scene": runtime.active_scene().id,
        "ticks": completed,
        "input_end": run.input_end,
        "stopped_on_error": runtime.first_error().is_some(),
        "state_hash": state_hash(&runtime)?,
        "won": runtime.room_won(),
        "diagnostics": diagnostics,
        "entities": entities,
    });
    warnings.report(&mut result);
    Ok(result)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Export {
    target: String,
    output: PathBuf,
    #[serde(default)]
    runtime: Option<PathBuf>,
    #[serde(default)]
    template: Option<PathBuf>,
}

/// Run an export into `folder`, removing the folder again if this call created it
/// and the export failed.
fn in_folder<T>(
    folder: &Path,
    export: impl FnOnce(&Path) -> Result<T, String>,
) -> Result<T, String> {
    let created = !folder.exists();
    if created {
        std::fs::create_dir_all(folder).map_err(|e| format!("{}: {e}", folder.display()))?;
    }
    let result = export(folder);
    if result.is_err() && created {
        let _ = std::fs::remove_dir(folder);
    }
    result
}

/// The folder an export writes to: `output` as given when absolute, or relative to the
/// folder that holds the project. A folder inside the project is refused, compared by
/// canonical paths so symbolic links and letter case do not hide it.
fn export_folder(root: &Path, output: &Path) -> Result<PathBuf, String> {
    if output.as_os_str().is_empty()
        || output
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return Err("output must be a folder path without .. components".into());
    }
    let root = root
        .canonicalize()
        .map_err(|e| format!("{}: {e}", root.display()))?;
    let output = if output.is_absolute() {
        output.to_path_buf()
    } else {
        root.parent()
            .ok_or("The project folder has no parent folder; give output as an absolute path")?
            .join(output)
    };
    // The folder usually does not exist yet: resolve its deepest existing ancestor.
    let mut existing = output.as_path();
    let mut missing = Vec::new();
    let resolved = loop {
        match existing.canonicalize() {
            Ok(path) => break path,
            Err(_) => {
                let (Some(name), Some(parent)) = (existing.file_name(), existing.parent()) else {
                    return Err(format!("output {} cannot be resolved", output.display()));
                };
                missing.push(name);
                existing = parent;
            }
        }
    };
    let resolved = missing.iter().rev().fold(resolved, |path, name| path.join(name));
    if resolved.starts_with(&root) {
        return Err(format!(
            "output {} is inside the project folder {}. Export to a folder outside the project, for example next to it: a relative output is resolved against {}.",
            resolved.display(),
            root.display(),
            root.parent().unwrap_or(&root).display()
        ));
    }
    Ok(resolved)
}

fn export(document: &Document, mut export: Export) -> Result<Value, String> {
    let (project, root) = (document.project, document.root);
    export.output = export_folder(root, &export.output)?;
    let template = |platform: Platform| -> Result<Vec<u8>, String> {
        let path = export
            .template
            .clone()
            .or_else(|| std::env::var_os("MIR_PLAYER_TEMPLATE").map(PathBuf::from))
            .ok_or_else(|| {
                format!(
                    "{platform} export needs template: {} built for that platform",
                    platform.template_name()
                )
            })?;
        read_limited(&path, PLAYER_TEMPLATE_BYTES)
    };
    let written = match export.target.as_str() {
        "web" => {
            let runtime = export.runtime.as_ref().ok_or(
                "web export needs runtime: a folder with mir_web_runtime.js and mir_web_runtime_bg.wasm (scripts/build-web.sh)",
            )?;
            mir_project::export::web(project, root, runtime, &export.output)?
                .display()
                .to_string()
        }
        "windows" => {
            let bytes = template(Platform::Windows)?;
            let result = in_folder(&export.output, |output| {
                mir_project::export::windows_to(project, root, Some(&bytes), Some(output))
            })?;
            result["executable"].as_str().unwrap_or_default().to_owned()
        }
        "linux" | "macos" => {
            let platform = if export.target == "linux" {
                Platform::Linux
            } else {
                Platform::Mac
            };
            let bytes = template(platform)?;
            in_folder(&export.output, |output| {
                let output = output.canonicalize().map_err(|e| e.to_string())?;
                mir_project::platform::publish(project, root, platform, &output, &bytes, false)
            })?
            .display()
            .to_string()
        }
        _ => return Err("target must be web, windows, linux or macos".into()),
    };
    Ok(json!({"target": export.target, "written": written, "revision": document.revision}))
}

/// Tools that compile or run the game. They can take long and only read the document,
/// so a host that shares its session with a UI can hand them a copy and release the session.
pub fn runs_detached(name: &str) -> bool {
    matches!(name, "check" | "build" | "run" | "export")
}

/// Run one of the [`runs_detached`] tools on a document.
pub fn execute_detached(
    document: &Document,
    name: &str,
    arguments: Value,
) -> Result<Value, String> {
    match name {
        "check" => Ok(check(
            document.project,
            optional(&arguments, "compile_scripts", Value::as_bool, "a boolean")?.unwrap_or(false),
        )),
        "build" => build(document),
        "run" => run(document, parse(arguments)?),
        "export" => export(document, parse(arguments)?),
        _ => Err("Unknown tool".into()),
    }
}

/// Run one tool against an open project.
pub fn execute(
    session: &mut ProjectSession,
    name: &str,
    mut arguments: Value,
) -> Result<Outcome, String> {
    if !arguments.is_object() {
        return Err("Expected an arguments object".into());
    }
    match name {
        "project_info" => return read_only(project_info(session)),
        "describe_schema" => {
            let topic = optional(&arguments, "topic", Value::as_str, "a string")?.unwrap_or("overview");
            let project = &session.editor.project;
            let id = optional(
                &arguments,
                "entity_id",
                |v| v.as_str()?.parse().ok(),
                "a UUID",
            )?;
            if id.is_some() && topic != "entity" {
                return Err("entity_id is only available for the entity topic".into());
            }
            let target = id.map(|id| editing_entity(project, id)).transpose()?;
            return read_only(schema::describe(project, topic, target)?);
        }
        "query_entities" => {
            return read_only(query_entities(&session.editor.project, parse(arguments)?)?);
        }
        "get_entity" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Get {
                entity_id: Uuid,
                #[serde(default)]
                scene_id: Option<Uuid>,
            }
            let get: Get = parse(arguments)?;
            let (scene, entity) = session
                .editor
                .project
                .scenes()
                .filter(|scene| get.scene_id.is_none_or(|id| scene.id == id))
                .find_map(|scene| {
                    scene
                        .entities
                        .iter()
                        .find(|e| e.id == get.entity_id)
                        .map(|e| (scene, e))
                })
                .ok_or("Unknown scene or entity")?;
            return read_only(json!({"scene_id": scene.id, "entity": entity}));
        }
        "read" => {
            let pointer = optional(&arguments, "pointer", Value::as_str, "a string")?.unwrap_or_default();
            return read_only(read_pointer(&session.editor.project, pointer)?);
        }
        "list_assets" => return read_only(list_assets(session)?),
        "list_prefabs" => return read_only(list_prefabs(&session.editor.project)),
        DISCARD_RECOVERY_DRAFT => {
            return Err(
                "This host keeps the project open, so it cannot discard the recovery draft. Close it and call discard_recovery_draft through mir mcp, or restore the changed files.".into(),
            );
        }
        // The game outlives the call, so the host keeps it: see `debug::Debugger`.
        "debug" => return Err("This server keeps no debug session".into()),
        _ if runs_detached(name) => {
            let document = Document {
                project: &session.editor.project,
                root: &session.root,
                revision: session.editor.revision,
            };
            return read_only(execute_detached(&document, name, arguments)?);
        }
        "create_entity" | "patch_entity" | "apply_edits" | "history" | "import_texture"
        | "save_project" | "create_prefab" | "place_prefab" | "update_prefab"
        | "prefab_overrides" | "unlink_prefab_instance" | "delete_prefab" => (),
        _ => return Err("Unknown tool".into()),
    }
    let fields = arguments.as_object_mut().unwrap();
    let project_id: Uuid = parse(fields.remove("project_id").ok_or("Missing project_id")?)?;
    let base_revision: u64 = parse(
        fields
            .remove("base_revision")
            .ok_or("Missing base_revision")?,
    )?;
    if project_id != session.editor.project.id || base_revision != session.editor.revision {
        return Err(format!(
            "Project or revision changed (now revision {}). Read project_info again.",
            session.editor.revision
        ));
    }
    match name {
        "create_entity" => {
            let create: Create = parse(arguments)?;
            if create.name.trim().is_empty() || create.name.len() > 128 {
                return Err("Use an entity name of 1-128 bytes".into());
            }
            let mut entity = schema::template(&create.template, &create.name, create.position)?;
            if let Some(patch) = &create.patch {
                entity = patched(&entity, patch)?;
            }
            let id = entity.id;
            commit(
                session,
                format!("MCP: create {}", create.name),
                vec![Edit::Create { entity }],
            )?;
            changed(json!({"entity_id": id, "revision": session.editor.revision}))
        }
        "patch_entity" => {
            let patch: Patch = parse(arguments)?;
            let entity = editing_entity(&session.editor.project, patch.entity_id)?;
            let next = patched(entity, &patch.patch)?;
            // A patch that changes nothing adds no revision and no Undo step.
            if next == *entity {
                return read_only(
                    json!({"entity_id": patch.entity_id, "revision": session.editor.revision}),
                );
            }
            commit(
                session,
                format!("MCP: patch {}", next.name),
                vec![Edit::Update { entity: next }],
            )?;
            changed(json!({"entity_id": patch.entity_id, "revision": session.editor.revision}))
        }
        "apply_edits" => apply_edits(session, parse(arguments)?),
        "history" => {
            let history: History = parse(arguments)?;
            let redo = match history.action.as_str() {
                "undo" => false,
                "redo" => true,
                _ => return Err("action must be undo or redo".into()),
            };
            session.change_history(base_revision, redo)?;
            changed(json!({"revision": session.editor.revision}))
        }
        "import_texture" => import_texture(session, parse(arguments)?),
        "create_prefab" | "place_prefab" | "update_prefab" | "prefab_overrides"
        | "unlink_prefab_instance" | "delete_prefab" => prefab_tool(session, name, arguments),
        "save_project" => {
            if !arguments.as_object().unwrap().is_empty() {
                return Err("Unexpected save argument".into());
            }
            session.save().map_err(|error| {
                if error.starts_with("External file changed:") {
                    format!("{error}. {RECOVERY_CONFLICT_ADVICE}")
                } else {
                    error
                }
            })?;
            changed(json!({"saved": true, "revision": session.editor.revision}))
        }
        _ => unreachable!("write tools are matched above"),
    }
}

#[cfg(test)]
mod tests;
