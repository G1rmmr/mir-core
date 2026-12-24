//! Shapes of the project document, read from the types the engine deserializes.
//!
//! The document types reject unknown fields, and serde names the accepted ones in
//! that error. Probing each type with a field that cannot exist therefore lists
//! its real fields, so the answers follow the code without a hand-written copy.
use mir_editor_core::Edit;
use mir_engine::{Collider2D, Entity, Project, Scene, UiKind, native::NativeComponent};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use uuid::Uuid;

const PROBE: &str = "__mir_probe";

pub const TOPICS: [&str; 11] = [
    "overview",
    "entity",
    "edits",
    "components",
    "events",
    "time",
    "physics",
    "scenes",
    "input",
    "debug",
    "scripts",
];

/// Names serde lists after "expected" in an unknown-field or unknown-variant error.
fn expected(error: &str) -> Vec<String> {
    let Some((_, tail)) = error.split_once("expected") else {
        return Vec::new();
    };
    tail.split('`')
        .skip(1)
        .step_by(2)
        .map(str::to_owned)
        .collect()
}

fn rejection<T: DeserializeOwned>(value: Value) -> Option<String> {
    serde_json::from_value::<T>(value)
        .err()
        .map(|e| e.to_string())
}

pub fn entity_fields() -> Vec<String> {
    rejection::<Entity>(json!({ PROBE: 0 })).map_or_else(Vec::new, |e| expected(&e))
}

pub fn edit_operations() -> Vec<String> {
    rejection::<Edit>(json!({ "type": PROBE })).map_or_else(Vec::new, |e| expected(&e))
}

fn edit_fields(operation: &str) -> Vec<String> {
    rejection::<Edit>(json!({ "type": operation, PROBE: 0 }))
        .filter(|error| error.contains("unknown field"))
        .map_or_else(Vec::new, |e| expected(&e))
}

/// Describe one entity field: its sub-fields when it is a record, otherwise the
/// kind of value serde expects in its place.
fn entity_field(base: &Map<String, Value>, field: &str) -> Value {
    let mut probe = base.clone();
    probe.insert(field.to_owned(), json!({ PROBE: 0 }));
    match rejection::<Entity>(Value::Object(probe)) {
        Some(error) if error.contains("unknown field") => json!({ "fields": expected(&error) }),
        Some(error) => match error.split_once("expected ") {
            Some((_, kind)) if error.starts_with("invalid type") => json!({ "value": kind }),
            _ => json!({ "value": "object", "note": error }),
        },
        None => json!({ "value": "object" }),
    }
}

fn templates() -> Value {
    let mut camera = Entity::empty("Camera", [0.; 3]);
    camera.camera = Some(Default::default());
    json!({
        "empty": Entity::empty("Empty", [0.; 3]),
        "sprite": Entity::sprite("Sprite", [0.; 3], [1.; 3], [1.; 4]),
        "label": Entity::ui_control(UiKind::Label, [0.; 3]),
        "button": Entity::ui_control(UiKind::Button, [0.; 3]),
        "panel": Entity::ui_control(UiKind::Panel, [0.; 3]),
        "camera": camera,
    })
}

/// Build an entity from a named template, as `create_entity` does.
pub fn template(kind: &str, name: &str, position: [f32; 3]) -> Result<Entity, String> {
    let mut entity = match kind {
        "empty" | "camera" => Entity::empty(name, position),
        "sprite" => Entity::sprite(name, position, [1.; 3], [1.; 4]),
        "label" => Entity::ui_control(UiKind::Label, position),
        "button" => Entity::ui_control(UiKind::Button, position),
        "panel" => Entity::ui_control(UiKind::Panel, position),
        _ => {
            return Err(
                "Unknown template; use empty, sprite, label, button, panel or camera".into(),
            );
        }
    };
    if kind == "camera" {
        entity.camera = Some(Default::default());
    }
    if let Some(ui) = &mut entity.ui {
        ui.caption = name.to_owned();
    }
    entity.name = name.to_owned();
    Ok(entity)
}

fn overview() -> Value {
    json!({
        "workflow": [
            "Call project_info for project_id and revision. Every write takes both and fails when the revision is stale; read project_info again and retry.",
            "Find things with query_entities and get_entity, or read any part of the document with read and a JSON pointer.",
            "Change one entity with patch_entity (JSON merge patch; null removes a field, except inside a project component's fields, where null is the value). Use create_entity for a new one.",
            "Everything else is an edit operation in apply_edits. One call is one transaction and one Undo step.",
            "Entity edits apply to the editing scene. Switch scenes with the select_scene operation.",
            "Edits stay in a recovery draft until save_project writes the project files.",
        ],
        "topics": {
            "entity": "entity fields, templates and standard components. Supply entity_id to fit a collider to the entity.",
            "edits": "every apply_edits operation with its fields and examples",
            "components": "the project's own component and system definitions",
            "events": "the project's user events: declarations, field types, limits and how rules send and receive them",
            "time": "time scale, project timers and tweens: limits, easings, tween targets and how rules and scripts use them",
            "physics": "physics versions, gravity, body properties, colliders, character tuning, joints and force or impulse commands",
            "scenes": "scene graph, persistent entities, additive scenes, each world's row capacity, scene commands and pausing the game",
            "input": "the input segments accepted by run, and the project's input bindings: actions, their key sources and the valid key names",
            "debug": "the debug tool: its actions, held input, events and checkpoints",
            "scripts": "starter Rust script source and how scripts attach to entities and systems",
        },
        "permissions": {
            "scripts": crate::Permission::Scripts.summary(),
            "build": crate::Permission::Build.summary(),
            "run": crate::Permission::Run.summary(),
            "export": crate::Permission::Export.summary(),
            "note": "These are off unless the server was started with --allow. When one is off the server asks the user if the client supports MCP elicitation, and refuses otherwise.",
        },
    })
}

fn entity(scene: &Scene, target: Option<&Entity>) -> Value {
    let Value::Object(base) = json!(Entity::empty("Probe", [0.; 3])) else {
        unreachable!("entities serialize as objects")
    };
    let fields: Map<String, Value> = entity_fields()
        .into_iter()
        .map(|field| {
            let description = entity_field(&base, &field);
            (field, description)
        })
        .collect();
    let standard: Map<String, Value> = mir_engine::native::REGISTRY
        .iter()
        .map(|component| {
            // A generic 1×1 collider would silently resize a body's existing visual box.
            let attach = match target {
                Some(entity) => component.attach_value_in(entity, scene),
                None if component.name == Collider2D::NAME => None,
                None => component.attach_value(),
            };
            (
                component.name.to_owned(),
                json!({
                    "schema": component.json_schema(),
                    "attach": attach,
                }),
            )
        })
        .collect();
    json!({
        "fields": fields,
        "standard_components": standard,
        "collider_shapes": collider_shapes(),
        "templates": templates(),
        "notes": [
            "Fields left out of an entity keep their defaults; a serialized entity omits them too.",
            "transform.position is [x, y, z], rotation is a quaternion [x, y, z, w], scale is [x, y, z].",
            "visual.texture and animation frames refer to texture IDs from list_assets or import_texture.",
            "visual.viewport_texture refers to an active camera entity UUID in the same 2D scene; use it on a world sprite or HUD panel in place of a PNG or material. It samples the previous completed camera frame.",
            "components holds the entity's components by name. Standard components are engine behavior under mir. names; standard_components gives the JSON Schema of each value and, where one exists, the value to attach it with. Set one with a patch such as {\"components\": {\"mir.glow\": {}}} and remove it with null in its place.",
            "For mir.collider, pass entity_id to describe_schema with topic entity. Its attach value fits the current visual size and world scale, including parent groups. Without an entity_id it is null.",
            "For mir.joint, choose a kind and a target body. Call query_entities with joint_owner set to the owner's UUID to list eligible targets. See the physics topic for body properties.",
            "components also holds values for the project's own components; see the components topic.",
            "For exact value shapes, read an existing entity that already uses the field.",
        ],
    })
}

fn edits(project: &Project) -> Value {
    let operations: Map<String, Value> = edit_operations()
        .into_iter()
        .map(|operation| {
            let fields = edit_fields(&operation);
            (operation, json!(fields))
        })
        .collect();
    let sample = Entity::sprite("Crate", [2., 0., 0.], [1.; 3], [1.; 4]);
    let id = sample.id;
    json!({
        "operations": operations,
        "examples": [
            Edit::Create { entity: sample },
            Edit::Delete { id },
            Edit::SelectScene { id: project.scene.id },
            Edit::RenameScene { name: "Harbour".into() },
            Edit::WriteScript { path: "scripts/patrol.rs".into(), source: "// Rust source".into() },
            Edit::UpsertSystem { system: mir_engine::SystemDefinition {
                name: "Patrol".into(),
                script: "scripts/patrol.rs".into(),
                query: vec!["Patroller".into()],
                enabled: true,
                while_paused: false,
            } },
            Edit::CreatePrefab { id: Uuid::nil(), name: "Crate".into(), root: id, max_instances: 0 },
            Edit::SetPhysicsVersion { version: mir_engine::PhysicsVersion::V2 },
            Edit::PlacePrefab {
                prefab: Uuid::nil(),
                root_id: Uuid::nil(),
                transform: mir_engine::Transform { position: [4., 0., 0.], ..Default::default() },
                parent: None,
            },
            Edit::ApplyPrefabOverrides { entity: id, pointers: vec!["/visual/color".into()] },
            Edit::Update { entity: {
                let mut hero = Entity::sprite("Hero", [0.; 3], [1.; 3], [1.; 4]);
                hero.id = id;
                hero.gameplay.persist = true;
                hero
            } },
            Edit::SceneGraph { graph: {
                let mut graph = project.flow.clone();
                graph.additive = vec![mir_engine::authoring::AdditiveSet {
                    base: project.scene.id,
                    scenes: graph.scenes.iter().take(1).map(|scene| scene.id).collect(),
                }];
                graph.additive.retain(|set| !set.scenes.is_empty());
                graph
            } },
        ],
        "notes": [
            "Each operation is an object whose type is the operation name.",
            "create merges its entity over an empty one, so set only the fields you need; it gets a new id unless you give one, and the result lists created IDs.",
            "update replaces the whole entity; prefer patch_entity for a partial change.",
            "write_script needs the scripts permission.",
            "Prefabs: create_prefab turns a root entity and its descendants into a prefab (max_instances above 0 lets rules and scripts spawn it at runtime); place_prefab adds a linked instance; set_prefab changes the source and every instance follows; apply_prefab_overrides and revert_prefab_overrides move instance values to or from the source; unlink_prefab_instance and delete_prefab leave ordinary entities. A linked entity that is not an instance root cannot be deleted or reparented on its own. Use the nil UUID in the examples with real IDs.",
            "set_physics_version switches settings.physics.version between v1 and v2 (see the physics topic); update_settings refuses to change it.",
            "To set world gravity, read /settings, change physics.gravity to [x, y] and submit all settings with update_settings. Within one transaction, switch to v2 before setting custom gravity or reset gravity to [0, -9.8] before switching to v1.",
            "For apply_force and apply_impulse without a script, see command_examples in the physics topic. set_sequences and set_logic_graphs each replace the complete list for that scene. Keep existing sequences and graphs when adding a new one.",
            "update_settings replaces every project setting except physics.version. settings.script_limits (fuel_per_callback, memory_bytes, commands_per_callback, consecutive_traps) can raise each script callback's budget up to the engine caps but not lower it below the defaults; out-of-range values reject the transaction.",
            "Timers: define_timer declares or replaces a timer by id; delete_timer checks rules, graphs and statically known Rust timer names. Tween cues and nodes keep the components and fields they animate from being deleted. See the time topic.",
            "A rejected operation names the fields it accepts, and nothing in the transaction is applied.",
        ],
    })
}

fn components(project: &Project) -> Value {
    json!({
        "components": project.components,
        "systems": project.systems,
        "field_types": mir_engine::FIELD_TYPE_NAMES,
        "notes": [
            "Define or change a component with the define_component operation, then set its values under an entity's components field.",
            "A field is {\"type\": …, \"default\": …}. asset adds \"asset\": \"texture\" or \"sound\", enum adds \"options\", list adds \"item\" and \"max\". Entity and asset fields default to null. In a merge patch (patch_entity, create_entity, update_prefab, apply_edits create) null inside a component's fields sets that value to null; null in place of the whole component removes it.",
            "A system runs its script for entities that have every component in its query.",
        ],
        "example": Edit::DefineComponent {
            name: "Health".into(),
            definition: serde_json::from_value(json!({"fields": {"points": {"type": "number", "default": 3}}}))
                .expect("component example matches the engine type"),
        },
    })
}

fn events(project: &Project) -> Value {
    json!({
        "events": project.events,
        "field_types": mir_engine::FIELD_TYPE_NAMES,
        "limits": {
            "events": mir_engine::MAX_EVENTS,
            "fields_per_event": mir_engine::MAX_EVENT_FIELDS,
            "text_bytes": mir_engine::MAX_EVENT_TEXT_BYTES,
            "max_list_entries": mir_engine::MAX_LIST_LENGTH,
            "events_per_tick": mir_engine::MAX_USER_EVENTS_PER_TICK,
            "payload_bytes_per_tick": mir_engine::MAX_USER_PAYLOAD_BYTES_PER_TICK,
        },
        "notes": [
            "Use define_event to declare or replace an event. delete_event refuses while a scene rule, logic graph or timer references it.",
            "rename_event changes the canonical name in rules, graphs, timers and statically resolved Rust calls. Former names remain reserved for dynamic script lookups. The operation uses the scripts permission.",
            "Project timers send a declared event when they run out; see the time topic.",
            "Fields use component field types, including bounded lists of numbers, booleans, strings, enum options, entities and assets. Fields an emit leaves unset keep their defaults. Each list entry and its text counts toward the same tick payload budget.",
            "Rust scripts emit with game.emit(name) or game.emit_to(name, target), set fields, then send(). Listeners receive the event on the next tick, ordered by sender entity and then emit order.",
            "Use emit_user_event as a rule cue's action or a logic node's operation. The optional target must name an entity in the same scene. Omit it to broadcast. The optional payload sets literal fields using their declared types.",
            "A scene rule or logic graph listens with the trigger {\"kind\": \"user_event\", \"event\": name}; add \"entity\" to take only events broadcast or addressed to that entity.",
            "Emits beyond the per-tick limits are dropped and send() returns false; the first drop of a run reports one diagnostic.",
            "The debug tool reports user events under the name user, with the event name and payload.",
        ],
        "emit_example": {"kind": "emit_user_event", "event": "door_bell", "payload": {"volume": 0.5}},
        "rename_example": Edit::RenameEvent { name: "door_bell".into(), new_name: "door_chime".into() },
        "example": Edit::DefineEvent {
            name: "door_bell".into(),
            definition: serde_json::from_value(json!({"fields": {
                "volume": {"type": "number", "default": 1},
                "room": {"type": "enum", "options": ["hall", "cellar"], "default": "hall"},
            }}))
            .expect("event example matches the engine type"),
        },
    })
}

fn time(project: &Project) -> Value {
    use mir_engine::time::{self as time, Clock, Easing, TimerDefinition, TweenSpec, TweenTarget};
    let timer = TimerDefinition {
        id: Uuid::nil(),
        name: "spawn_wave".into(),
        ticks: 300,
        repeat: true,
        clock: Clock::Game,
        event: "wave".into(),
    };
    let tween = TweenSpec {
        target: TweenTarget::Color {
            entity: Uuid::nil(),
        },
        from: None,
        to: [1., 0.2, 0.2, 1.],
        ticks: 30,
        easing: Easing::QuadOut,
        clock: Clock::Game,
    };
    json!({
        "timers": project.timers,
        "settings": project.settings.time,
        "limits": {
            "max_time_scale": time::MAX_TIME_SCALE,
            "max_ticks": time::MAX_TIME_TICKS,
            "timer_definitions": time::MAX_TIMER_DEFINITIONS,
            "running_timers": time::MAX_RUNNING_TIMERS,
            "running_tweens": time::MAX_RUNNING_TWEENS,
        },
        "easings": Easing::ALL.iter().map(|easing| easing.name()).collect::<Vec<_>>(),
        "notes": [
            "The game always runs 60 fixed ticks per second. The time scale (0 to 4, rounded to thousandths, 1 by default) multiplies the game time each tick: bodies, navigation, animations, script dt and everything on the game clock. 0 pauses the game.",
            "While paused, scripts still run with dt 0, rule and graph triggers still fire and tick-0 cues still run, so a rule on a button press can resume with {\"kind\": \"set_time_scale\", \"scale\": 1}. Real-clock timers, tweens, rules and graphs keep going.",
            "A change of time scale takes effect at the start of the next tick. Gameplay commands: set_time_scale {scale}, start_timer {timer, target}, cancel_timer {timer, target}; target null means every listener.",
            "Timers count ticks of their clock (game or real) and send their declared user event when they run out; it arrives the tick after. repeat restarts them. Starting a running timer restarts it. settings.time.timers and settings.time.tweens (1 to 1024) reserve room for running timers and tweens; a start beyond them is refused with one diagnostic.",
            "Tweens move a property from its value at the start (or from) to to over ticks, along an easing, computed in closed form so replays match. Targets: position, rotation, scale (entities without a body), color (entities with a visual), light_opacity (entities with a light), field (a number, vec2 or color field of a project component on the entity) and time_scale. A new tween on the same target replaces the running one.",
            "Values are a number or a list of up to 4 numbers: 2 for 2D position and scale, 3 in 3D; rotation is radians around Z in 2D and a quaternion in 3D; color is RGBA in 0..1.",
            "A scene rule cue {\"kind\": \"tween\", \"tween\": …} and a logic graph node operation of the same shape start a tween. Rules and graphs have a clock field (game by default); game-clock rule cues and graph waits stop while paused.",
            "Rust scripts: game.time_scale(), game.set_time_scale(s), game.start_timer(name), game.cancel_timer(name, target), game.timer_remaining(name, target), and game.tween(entity, property, to, ticks).easing(…).start().",
        ],
        "example": Edit::DefineTimer { timer },
        "tween_cue_action": mir_engine::direction::Action::Tween { tween },
    })
}

/// The shapes of `mir.collider`, for the entity and physics topics.
fn collider_shapes() -> Value {
    use mir_engine::collider::{
        CONVEX_POINTS, DENSITY_RANGE, MAX_SHAPES, POLYLINE_POINTS, SIZE_RANGE,
    };
    json!({
        "shapes": {
            "box": "size [w, h] (full extents), optional offset [x, y] and angle in degrees.",
            "circle": "radius, optional offset.",
            "capsule": "radius and height (total, tip to tip, greater than twice the radius), along +Y before the optional angle; optional offset.",
            "convex": format!("points [[x, y], ...]: {}-{} points in counterclockwise order that are their own convex hull (no repeated, collinear or inner points), each corner turning at least 2 degrees and every side at least 0.001 long.", CONVEX_POINTS.start(), CONVEX_POINTS.end()),
            "polyline": format!("points [[x, y], ...]: {}-{} points joined by segments, closed adds the last-to-first segment. Hollow, so static and kinematic bodies only.", POLYLINE_POINTS.start(), POLYLINE_POINTS.end()),
        },
        "limits": [
            format!("1-{MAX_SHAPES} shapes; two or more make one compound body whose mass and centre of mass come from all of them."),
            format!("Sizes, radii and heights {}-{} world units; offsets and points within +-10000.", SIZE_RANGE.start(), SIZE_RANGE.end()),
            format!("density {}-{} (default 1) sets the mass of dynamic bodies; friction and restitution 0-1 override the body's values when set.", DENSITY_RANGE.start(), DENSITY_RANGE.end()),
        ],
        "notes": [
            "Physics v2 only. Requires a 2D body. A player controller can use a dynamic body with one to eight solid shapes. Players cannot use sensors, polylines or one_way.",
            "Explicit collider coordinates are world units from the entity's origin, turned with its rotation; scaling does not change their dimensions, and a negative world-scale determinant mirrors the shapes.",
            "A body without mir.collider collides as the box of its visual size times its world scale. In v2 this box updates during play when its size changes, including parent transforms.",
            "one_way defaults to false. On a solid static or kinematic body, set it to true to let characters and dynamic bodies pass from below and land on upward-facing surfaces (+Y).",
            "sensor: true makes the shapes pass through bodies; sensor events are not reported yet.",
            "Sensors, raycasts and goal checks still use the entity's box.",
        ],
        "example": mir_engine::Collider2D {
            shapes: vec![
                mir_engine::ColliderShape::Box { size: [1., 0.5], offset: [0., -0.25], angle: 0. },
                mir_engine::ColliderShape::Circle { radius: 0.5, offset: [0., 0.5] },
            ],
            ..Default::default()
        },
    })
}

/// Complete edits so callers can see both command wrappers and the graph's entry link.
fn physics_command_examples(scene: Uuid) -> [Edit; 2] {
    use mir_engine::{
        direction::{Action, Cue, Sequence, Trigger},
        game_state::Value as Local,
        gameplay::Command,
        logic_graph::{Graph, LOCALS, Node, Operation},
        time::Clock,
    };
    let entity = Uuid::nil();
    let entry = Uuid::new_v4();
    [
        Edit::SetSequences {
            scene,
            sequences: vec![Sequence {
                id: Uuid::new_v4(),
                name: "Push crate".into(),
                trigger: Trigger::SceneStarted,
                repeat: false,
                condition: None,
                cues: vec![Cue {
                    id: Uuid::new_v4(),
                    tick: 0,
                    action: Action::Gameplay {
                        command: Command::ApplyForce {
                            entity,
                            force: [30., 0.],
                        },
                    },
                }],
                timing_constraints: vec![],
                clock: Clock::Game,
            }],
        },
        Edit::SetLogicGraphs {
            scene,
            graphs: vec![Graph {
                id: Uuid::new_v4(),
                name: "Lift crate".into(),
                trigger: Trigger::SceneStarted,
                repeat: false,
                entry,
                locals: [Local::Number(0.); LOCALS],
                nodes: vec![Node {
                    id: entry,
                    position: [0, 0],
                    operation: Operation::Command {
                        command: Command::ApplyImpulse {
                            entity,
                            impulse: [0., 4.],
                        },
                    },
                    next: None,
                    otherwise: None,
                }],
                clock: Clock::Game,
            }],
        },
    ]
}

fn physics(project: &Project) -> Value {
    json!({
        "version": project.settings.physics.version,
        "gravity": project.settings.physics.gravity,
        "command_examples": physics_command_examples(project.scene.id),
        "versions": {
            "v1": "Legacy files omit physics.version and continue to use v1. New authored projects explicitly select v2. Bodies move by axis-swept boxes. A scene with rapier_props simulates its dynamic bodies without a player controller or goal rule in Rapier; rapier_player_push lets platformer players push them.",
            "v2": "Each scene world gets one Rapier world. Static bodies and tiles are fixed colliders. Dynamic bodies simulate translation and rotation. A player with a dynamic body uses a kinematic character controller.",
        },
        "joint": {
            "component": "mir.joint",
            "example": mir_engine::Joint2D::new(mir_engine::JointKind::Revolute, Uuid::nil()),
            "notes": [
                "Replace the example's nil target with the UUID of a different static, kinematic or dynamic body in the same scene. Attach to a dynamic body. Neither endpoint can be a player, persistent, additive or runtime-spawned. Each owner can have one joint. Do not add a reverse joint to the same pair.",
                "Set anchor and target_anchor in each body's local axes in unscaled world units. Both default to [0, 0]. contacts_enabled defaults to false, disabling collisions between the linked bodies.",
                "revolute allows rotation around the anchors. fixed locks the relative pose. prismatic slides along the owner's local axis (minimum length 0.001, default [1, 0]). distance holds the anchors apart at distance (0.001 to 10000, default 1).",
                "Deleting the target detaches the joint. A prefab that contains joints must include both endpoints and have max_instances 0."
            ],
        },
        "character_tuning": {
            "component": "mir.player_controller",
            "field": "tuning",
            "defaults": mir_engine::CharacterTuning::default(),
            "notes": [
                "Set only the fields you need. Non-default tuning requires physics v2 and a dynamic body. See the entity topic for allowed ranges.",
                "max_slope_degrees limits climbing and slide_slope_degrees sets when sliding starts. Both angles are measured from horizontal.",
                "step_height is the maximum automatic step up, step_width the minimum landing width and snap_distance the ground snap distance, all in world units. Zero height or distance disables the respective feature.",
                "For platformer jumps, coyote_time allows jumping after leaving a ledge and jump_buffer remembers a press before landing, both in seconds. Releasing jump early multiplies upward speed once by jump_release_factor."
            ],
        },
        "v2_rules": [
            "Characters use up +Y and an offset of 0.01 world units. Configure movement and jumps with mir.player_controller.tuning. A controller can move freely without a body if it has no platformer, custom collider or non-default tuning.",
            "A character walking into a dynamic body sets its horizontal speed to 0.58 times the character's drive (the v1 push rule), and the body collides with the character.",
            "settings.physics.gravity is world acceleration [x, y] with each component in -1000 to 1000. The default is [0, -9.8]. Dynamic bodies and characters scale it by body.gravity / 9.8. Jump and floor tests still use +Y as up.",
            "For dynamic bodies without a player controller, body.mass (0.001 to 10000) overrides the mass from shape density. Set body.lock_rotation to true with angular_velocity 0 to prevent rotation.",
            "body.friction_combine and body.restitution_combine each default to max. When the two sides differ, precedence from highest to lowest is max, multiply, min, average. Tiles use max.",
            "mir.joint connects a dynamic body to another body in the same scene. See joint for its kinds and limits.",
            "apply_force applies a force for one physics step. apply_impulse gives a one-time impulse. Both accept world vectors [x, y] with finite components in -1000000 to 1000000.",
            "Use either command in a sequence cue's gameplay action or a logic graph node's command operation. In command_examples replace each nil entity with the UUID of a dynamic body without a player controller authored in that scene. Merge the examples with existing lists before calling apply_edits. Each operation replaces the full list.",
            "Rust scripts can call game.apply_force(entity, [x, y]) and game.apply_impulse(entity, [x, y]) on active dynamic bodies without a player controller. Script commands take effect only after a successful callback.",
            "Doors open by disabling their collider. Physics fields add buoyancy and drag to dynamic bodies and characters before each step.",
            "Static bodies may spawn from prefabs and sit in persistent subtrees and additive scenes; reserved rows enter the world disabled and are enabled when they spawn.",
            "Persistent dynamic bodies carry their position, angle, linear and angular velocity between scene worlds.",
            "mir.collider gives a body one to eight shapes (box, circle, capsule, convex polygon, polyline) in place of its visual box; see collider_shapes.",
            "Kinematic bodies (body kind \"kinematic\") follow scripted positions and velocities, turn by their angular velocity, ignore gravity and push dynamic bodies and characters. Characters ride translating platforms until they jump or step off. Scripted position changes sweep over the tick. Spawning and entering a scene place bodies without sweeping.",
            "Kinematic contacts with static or other kinematic bodies use solid overlaps at the end of the tick. Crossing without ending in contact does not trigger an event for those pairs.",
            "Standing characters retain contact on static shapes, including circles, capsules, convex polygons and polylines.",
            "Sensors, raycasts and goal checks keep the v1 box tests.",
            "rapier_props and rapier_player_push are refused in v2.",
        ],
        "switching": [
            "Use the set_physics_version operation; update_settings cannot change physics.version.",
            "Switching to v2 turns off every scene's rapier_props and rapier_player_push in the same transaction. Switching back to v1 is refused while v2 content remains, including custom gravity, mass, locked rotation, non-default combine rules, joints and custom colliders.",
            "Bodies move differently after a switch, so replays, checkpoints and state hashes recorded with the other version no longer match.",
            "A package of a v2 project needs a player that supports physics v2.",
        ],
        "collider_shapes": collider_shapes(),
        "example": Edit::SetPhysicsVersion { version: mir_engine::PhysicsVersion::V2 },
    })
}

fn scenes(project: &Project) -> Value {
    use mir_engine::gameplay::{Command, SceneMode};
    use mir_engine::runtime::schedule::systems;
    let capacity: Map<String, Value> = project
        .scenes()
        .map(|scene| {
            let capacity = mir_engine::scene_graph::world_capacity(project, scene);
            (
                scene.id.to_string(),
                json!({
                    "name": scene.name,
                    "authored": capacity.authored,
                    "spawn_rows": capacity.spawn_rows,
                    "additive_rows": capacity.additive_rows(),
                    "persist_rows": capacity.persist_rows,
                    "world_rows": capacity.rows(),
                }),
            )
        })
        .collect();
    let paused: Map<String, Value> = systems()
        .map(|system| {
            (
                system.name.to_owned(),
                json!(format!("{:?}", system.while_paused)),
            )
        })
        .collect();
    json!({
        "start": project.flow.start,
        "additive": project.flow.additive,
        "capacity": capacity,
        "max_entities": project.settings.max_entities,
        "max_additive_scenes": mir_engine::scene_graph::MAX_ADDITIVE_SCENES,
        "commands": [
            Command::EnterScene { scene: Uuid::nil(), mode: SceneMode::Replace },
            Command::EnterScene { scene: Uuid::nil(), mode: SceneMode::Additive },
            Command::UnloadScene { scene: Uuid::nil() },
            Command::SetPaused { paused: true },
        ],
        "paused_behavior": paused,
        "notes": [
            "A scene change replaces the running world. Game variables, records, the time scale, both clocks, timers without a target or addressed to a persistent entity, the user events of the last tick (also those on_stop sends) and the pause carry over. Everything else starts fresh; achievements stay with each scene world as before.",
            "Persistent entities: set gameplay.persist on a scene root (update or patch_entity). Its whole subtree leaves with its transform, velocity, component values and script state and enters the next scene; its script does not run on_start again or on_stop on the way. Another scene may place the same subtree with the same IDs, also persistent, so play can start there; the carried one takes its place.",
            "Persistent nodes may hold only what a spawnable prefab node may hold (no player controller, camera, UI, light, emitter, standard puzzle or NPC components, sensor, sprite pool or static body), and no dynamic body when a scene simulates props with Rapier. A room restart starts the ones the scene authors over and keeps the ones that entered from another scene.",
            "Additive scenes: scene_graph.additive lists, per base scene, up to 8 scenes that may be open on top of it. Their entities join the base world with their authored IDs, so scripts can address them; rule and graph entity references (triggers, timer targets, spawn anchors) still validate only against entities the base scene authors. They may not hold persistent entities, rules, logic graphs, tiles or outgoing links, and their IDs must differ from the base's, each other's and every persistent ID.",
            "Every world reserves rows for all scenes declared additive for its base and for every persistent subtree it does not author itself; capacity lists each scene's world rows, which must stay within max_entities.",
            "Commands: enter_scene {scene, mode} (mode replace by default, or additive), unload_scene {scene}, set_paused {paused}. Additive opens and unloads apply at the next tick boundary, where on_start and on_stop run. A rule or graph may only open a scene declared for its base; a script asking for another gets nothing and the scene reports it once.",
            "Pausing: set_paused stops game time like time scale 0 but keeps the time scale for the resume. Only scripts with gameplay.while_paused and systems with while_paused run while paused, with the real tick interval; rules, graphs and real-clock timers and tweens keep going. The editor's own pause and the player's settings panel stop stepping instead.",
            "Rust scripts: game.enter_scene(scene), game.load_scene(scene) -> Option<SceneHandle>, game.unload_scene(handle), game.scene_handle(scene), game.paused(), game.set_paused(on), game.is_persistent(entity).",
        ],
    })
}

fn input(project: &Project) -> Value {
    use mir_engine::input::{
        MAX_ACTION_SOURCES, MAX_CUSTOM_ACTIONS, MAX_TOUCHES, PAD_SLOTS, TEXT_BYTES, sources,
    };
    json!({
        "segment": {"ticks": 60, "move_x": 1.0, "move_y": 0.0, "jump": false, "dash": false, "actions": []},
        "frame_segment": {"ticks": 1, "frame": {
            "move_x": 1.0, "actions": 0, "analog": [],
            "device": {"pointer": [32768, 32768], "viewport": [1280, 720], "wheel": [0, 256]}
        }},
        "frame_limits": {"pad_slots": PAD_SLOTS, "touch_slots": MAX_TOUCHES, "text_bytes": TEXT_BYTES},
        "bindings": {
            "current": project.settings.bindings,
            "custom_actions": project.settings.bindings.custom_actions().collect::<Vec<_>>(),
            "key_names": sources::KEY_NAMES.as_slice(),
            "reserved_keys": sources::RESERVED_KEYS,
            "reserved_pad_buttons": sources::RESERVED_PAD_BUTTONS,
            "pad_buttons": sources::PAD_BUTTONS,
            "pad_axes": sources::PAD_AXES,
            "mouse_buttons": sources::MOUSE_BUTTONS,
            "touch_zones": sources::TOUCH_ZONES,
            "default_deadzone": sources::DEFAULT_DEADZONE,
            "deadzone_range": [sources::DEADZONES.start(), sources::DEADZONES.end()],
            "max_sources_per_action": MAX_ACTION_SOURCES,
            "max_custom_actions": MAX_CUSTOM_ACTIONS,
            "example": [
                {"name": "left", "keys": ["KeyA", "ArrowLeft"]},
                {"name": "right", "keys": ["KeyD", "ArrowRight"]},
                {"name": "up", "keys": ["KeyW", "ArrowUp"]},
                {"name": "down", "keys": ["KeyS", "ArrowDown"]},
                {"name": "jump", "keys": ["Space", "Pad:South"]},
                {"name": "dash", "keys": ["ShiftLeft", "ShiftRight"]},
                {"name": "interact", "sources": ["KeyE", null, "Enter"]},
                {"name": "aim", "sources": ["Mouse:Right", "PadAxis:RightStickX+", "PadAxis:RightStickX-"], "deadzone": 300},
            ],
        },
        "notes": [
            "Bindings live in settings.bindings. Change them by reading /settings and submitting all settings with update_settings; leaving bindings out resets them to the default WASD and arrow layout, which /settings omits.",
            "Each action row has a name and its sources. A row with at most two sources uses keys: [first, second], where either may be null; a row with more uses sources: [first, second, ...], where only the first two may be null. Rows exactly left, right, up, down, jump and dash may also be written as six two-element key arrays.",
            "left, right, up, down, jump and dash drive built-in movement; other names are project actions that scripts read with game.action(name) and run segments hold through actions. A source can be bound to only one action.",
            "Sources are keyboard keys named by their W3C KeyboardEvent.code (key_names), gamepad buttons (pad_buttons, the W3C standard gamepad order), stick directions (pad_axes, up is + on Y), mouse buttons (mouse_buttons), and a 3 by 3 viewport grid of touch_zones, ordered from top left to bottom right. reserved_keys open settings, move focus, toggle debug or save and load checkpoints, and reserved_pad_buttons opens settings, so they cannot be bound.",
            "A stick direction is held at or past the action's deadzone, in thousandths (default_deadzone unless the row sets deadzone, within deadzone_range). A left mouse press on a game UI button is a click, not Mouse:Left. Games that bind no gamepad source keep the fixed gamepad controls (D-pad and left stick move, south jumps, west or right shoulder dashes); binding any gamepad source turns them off.",
            "run takes a list of segments and holds each one for its ticks. The game runs 60 fixed ticks per second.",
            "Named move_x and move_y are clamped to -1..1. Frame axes must be in range. Fields left out are neutral. Set input_end to stop, neutral (default), or loop to control playback after the last recorded tick. Empty input stops at tick zero with stop and supplies neutral input otherwise.",
            "actions lists project-defined names held during the segment. run and debug step ignore undeclared names and return warnings once per distinct name. Use move_x, move_y, jump and dash for built-in controls.",
            "For indexed input, supply a frame instead of the named fields. frame.actions is an unsigned bit mask, with bit 0 for bindings.custom_actions[0]. For values above 2^53-1 use a decimal string to preserve all 64 bits. frame.analog holds signed values from -32767 to 32767 in that order. A frame referencing an undeclared index is rejected.",
            "frame.device stores normalized pointer and touch positions (0 to 65535, origin top left), viewport size, mouse_buttons bits, wheel increments (256 per line), pads, touches and committed text. Supply the exact slot count for pads and touches, with null in vacant slots.",
            "clicked_button is the ID of a UI button clicked on every tick of the segment, so one click is a segment of 1 tick. This is the format of a mir replay input file. Use the same policy with mir replay --input-end and run input_end to get matching state hashes (start scene, same revision). For compatibility CLI playback defaults to loop and MCP run defaults to neutral. debug's held input calls it click and presses it on the first tick only.",
        ],
    })
}

fn debug() -> Value {
    use crate::debug;
    json!({
        "actions": {
            "start": "Compile the current revision and start a game at tick 0. scene is start (default) or editing. Replaces a running session.",
            "step": "Advance ticks (default 1) while holding input. Stops early on a script error or an event named in stop_on_events. Reports the events of those ticks and, with inspect, the listed entities afterwards.",
            "inspect": "Read the running game without advancing it: the listed entities in full, or every entity's id, name and position, plus the game variables.",
            "save": "Name the current tick as a checkpoint.",
            "restore": "Return to a checkpoint by name, or to an earlier tick of the current timeline by tick. Ticks after it are dropped from the timeline.",
            "capture": "Write a PNG of the game's screen under .mir/debug/ and return its path. Needs a build with the capture feature and a GPU.",
            "status": "Report the session without changing it.",
            "stop": "End the session.",
        },
        "input_fields": debug::input_fields(),
        "input_example": {"move_x": 1.0, "jump": true, "actions": []},
        "events": debug::EVENTS,
        "example": [
            {"action": "start", "scene": "editing"},
            {"action": "step", "ticks": 120, "input": {"move_x": 1.0}, "stop_on_events": ["goal_reached"]},
            {"action": "save", "name": "at the door"},
            {"action": "restore", "name": "at the door"},
        ],
        "notes": [
            "Every answer has a session block: tick, scene, state_hash, won, time_scale and the checkpoints. The same input from the same start gives the same state_hash.",
            "The game keeps the revision it was started from. document_changed turns true when the project is edited afterwards; start again to play the new revision.",
            "input is held for every tick of one step and is neutral when left out. click or frame.clicked_button presses a UI button on the first tick only. Wheel, text and touch transitions also last one tick. The input topic describes indexed frames and warnings.",
            "A checkpoint is the input up to its tick. restore replays it and refuses when the state differs from the one saved.",
            "start, step and restore run project scripts and need the run permission.",
        ],
    })
}

fn scripts(project: &Project) -> Value {
    json!({
        "entity_template": mir_project::script_templates::ENTITY,
        "system_template": mir_project::script_templates::SYSTEM,
        "existing": project.scripts.keys().collect::<Vec<_>>(),
        "notes": [
            "Write source with the write_script operation (scripts permission), under scripts/ with a .rs extension.",
            "Attach an entity script by setting the entity's script field to the path. A system names its script in upsert_system.",
            "check with compile_scripts reports rustc errors (build permission).",
        ],
    })
}

pub fn describe(project: &Project, topic: &str, target: Option<&Entity>) -> Result<Value, String> {
    Ok(match topic {
        "overview" => overview(),
        "entity" => entity(&project.scene, target),
        "edits" => edits(project),
        "components" => components(project),
        "events" => events(project),
        "time" => time(project),
        "physics" => physics(project),
        "scenes" => scenes(project),
        "input" => input(project),
        "debug" => debug(),
        "scripts" => scripts(project),
        _ => return Err(format!("Unknown topic; use one of {}", TOPICS.join(", "))),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probes_list_the_fields_the_engine_accepts() {
        let fields = entity_fields();
        for field in [
            "id",
            "name",
            "parent",
            "transform",
            "visual",
            "camera",
            "components",
        ] {
            assert!(
                fields.iter().any(|f| f == field),
                "{field} missing from {fields:?}"
            );
        }
        let operations = edit_operations();
        for operation in ["create", "update", "delete", "write_script", "select_scene"] {
            assert!(
                operations.iter().any(|o| o == operation),
                "{operation} missing"
            );
        }
        assert_eq!(edit_fields("create"), ["entity"]);
        assert_eq!(edit_fields("write_script"), ["path", "source"]);
    }

    #[test]
    fn entity_topic_describes_records_and_plain_values() {
        let mut project = Project::new("Shapes".into(), "empty").unwrap();
        project.settings.physics.version = mir_engine::PhysicsVersion::V2;
        let description = describe(&project, "entity", None).unwrap();
        let fields = &description["fields"];
        assert!(
            fields["camera"]["fields"]
                .as_array()
                .is_some_and(|f| f.iter().any(|f| f == "zoom")),
            "{}",
            fields["camera"]
        );
        assert!(
            fields["group"]["value"]
                .as_str()
                .is_some_and(|v| v.contains("bool")),
            "{}",
            fields["group"]
        );
        // Standard components are described under their file names.
        let standard = &description["standard_components"];
        assert_eq!(standard["mir.collider"].get("attach"), Some(&Value::Null));
        let physics = describe(&project, "physics", None).unwrap();
        let defaults = physics["character_tuning"]["defaults"].as_object().unwrap();
        let tuning = &standard["mir.player_controller"]["schema"]["properties"]["tuning"];
        let properties = tuning["properties"].as_object().unwrap();
        assert_eq!(defaults.len(), 8);
        assert!(defaults.keys().all(|key| properties.contains_key(key)));
        assert_eq!(
            standard["mir.collider"]["schema"]["properties"]["one_way"]["type"],
            "boolean"
        );
        assert_eq!(
            standard.as_object().unwrap().len(),
            mir_engine::native::REGISTRY.len()
        );
        assert_eq!(
            standard["mir.dash"]["schema"]["properties"]["speed"]["maximum"], 100.0,
            "{}",
            standard["mir.dash"]
        );
        // What the schema offers to attach is a value the engine accepts.
        let mut glowing = json!(Entity::empty("Probe", [0.; 3]));
        glowing["components"]["mir.glow"] = standard["mir.glow"]["attach"].clone();
        let glowing: Entity = serde_json::from_value(glowing).unwrap();
        assert!(json!(glowing)["components"]["mir.glow"].is_object());
        assert!(
            fields["name"]["value"]
                .as_str()
                .is_some_and(|v| v.contains("string")),
            "{}",
            fields["name"]
        );
        // A physics v2 player can use the compound collider example.
        let mut body = json!(Entity::sprite("Crate", [0.; 3], [1.; 3], [1.; 4]));
        body["body"] = json!(mir_engine::RigidBody2D::default());
        body["components"]["mir.player_controller"] =
            standard["mir.player_controller"]["attach"].clone();
        body["components"]["mir.player_controller"]["tuning"] = json!({"step_height": 0.5});
        body["components"]["mir.collider"] = description["collider_shapes"]["example"].clone();
        let body: Entity = serde_json::from_value(body).unwrap();
        assert_eq!(body.collider.as_ref().unwrap().shapes.len(), 2);
        project.scene.entities.push(body);
        project.validate().unwrap();
        assert_eq!(
            description["collider_shapes"]["shapes"].as_object().unwrap().len(),
            5
        );
        // Every template is an entity the engine reads back unchanged.
        for (name, template) in description["templates"].as_object().unwrap() {
            let entity: Entity = serde_json::from_value(template.clone()).unwrap();
            assert_eq!(&json!(entity), template, "{name}");
        }
    }

    #[test]
    fn every_edit_example_is_an_operation_the_editor_reads() {
        let project = Project::new("Schema".into(), "empty").unwrap();
        for example in edits(&project)["examples"].as_array().unwrap() {
            serde_json::from_value::<Edit>(example.clone()).unwrap();
        }
        serde_json::from_value::<Edit>(components(&project)["example"].clone()).unwrap();
        for topic in TOPICS {
            describe(&project, topic, None).unwrap();
        }
        assert!(describe(&project, "nope", None).is_err());
    }

    #[test]
    fn the_scenes_topic_lists_commands_capacity_and_paused_behavior() {
        let project = Project::new("Schema".into(), "scene-flow-2d").unwrap();
        let scenes = describe(&project, "scenes", None).unwrap();
        let commands = scenes["commands"].as_array().unwrap();
        assert_eq!(commands.len(), 4);
        assert_eq!(commands[1]["mode"], "additive");
        assert!(commands[0].get("mode").is_none());
        assert_eq!(scenes["paused_behavior"]["scripts"], "MarkedOnly");
        assert_eq!(scenes["paused_behavior"]["rapier"], "Skips");
        assert_eq!(
            scenes["capacity"].as_object().unwrap().len(),
            project.scenes().count()
        );
        // The persist example is an update the editor accepts.
        let examples = edits(&project)["examples"].as_array().unwrap().clone();
        assert!(
            examples
                .iter()
                .any(|e| e["entity"]["gameplay"]["persist"] == true)
        );
    }
}
