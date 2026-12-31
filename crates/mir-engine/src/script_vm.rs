//! A bounded WebAssembly VM for game scripts. Programs share compiled code, while each
//! instance keeps its own linear memory, state slots and reusable callback frame.
mod component_fields;
#[cfg(not(target_arch = "wasm32"))]
mod trap_status;
pub(crate) type CallError = std::borrow::Cow<'static, str>;
pub(crate) mod input;

use crate::{
    AssetKind, ComponentDefinition, ComponentValues, FieldType, MAX_RUST_MODULE_BYTES,
    ScriptLimits, Transform,
    runtime::events::{Action, Event, UserEmitter, UserPayloads, UserSchema, UserValue},
    storage::{EntityId, SparseSet},
};
use serde_json::Value;
use std::collections::BTreeMap;
use std::rc::Rc;
use uuid::Uuid;
#[cfg(target_arch = "wasm32")]
use wasmi::{
    Caller, Config, EnforcedLimits, Engine, Error, Extern, ExternType, Global, Linker, Memory,
    Module, StackLimits, Store, StoreLimits, StoreLimitsBuilder, TypedFunc, Val,
};
#[cfg(not(target_arch = "wasm32"))]
use wasmtime::{
    Caller, Config, Engine, Error, Extern, ExternType, Global, Linker, Memory, Module, OptLevel,
    Store, StoreLimits, StoreLimitsBuilder, TypedFunc, Val,
};

// Wasmtime's native Val is Copy. Wasmi on the web only implements Clone.
fn global_value(value: &Val) -> Val {
    #[cfg(not(target_arch = "wasm32"))]
    {
        *value
    }
    #[cfg(target_arch = "wasm32")]
    {
        value.clone()
    }
}

fn host_error(message: impl Into<String>) -> Error {
    #[cfg(target_arch = "wasm32")]
    { Error::new(message.into()) }
    #[cfg(not(target_arch = "wasm32"))]
    { Error::msg(message.into()) }
}

const IMPORT_MODULE: &str = "mir_v1";
const IMPORT_MODULE_V2: &str = "mir_v2";
const COMPONENT_NAME_BYTES: usize = 64;
/// Bytes of UI text one callback may queue.
const TEXT_ARENA_BYTES: usize = 4096;
/// Longest UI caption one `set_ui_text` call sets.
const MAX_UI_TEXT_BYTES: usize = 256;
/// Largest absolute value a script may set on a position or rotation component.
const MAX_TRANSFORM: f32 = 1_000_000.;
/// Largest scale a script may set.
const MAX_SCALE: f32 = 10_000.;
/// Sound cues scripts may start in one tick.
pub(crate) const SCRIPT_SOUND_CUES: usize = 64;

fn is_host_module(module: &str) -> bool {
    module == IMPORT_MODULE || module == IMPORT_MODULE_V2
}

fn is_world_read_import(name: &str) -> bool {
    matches!(name, "game_position" | "game_find" | "game_find_component" | "game_raycast" | "game_variable" | "game_read_record")
}

fn is_physics_query(name: &str) -> bool {
    matches!(name, "raycast_hit" | "shape_cast" | "overlap_shape" | "overlap_shape_into")
}

fn is_game_command_import(name: &str) -> bool {
    matches!(name, "game_spawn" | "game_despawn" | "game_set_variable" | "game_add_variable" | "game_enter_scene" | "game_emit_signal" | "game_edit_row" | "game_write_record")
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn requires_gameplay_host(bytes: &[u8]) -> bool {
    imports_host(bytes, |name| is_world_read_import(name) || is_game_command_import(name) || name == "event_signal")
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn requires_record_host(bytes: &[u8]) -> bool {
    imports_host(bytes, |name| matches!(name, "game_edit_row" | "game_write_record" | "game_read_record" | "game_record_part"))
}

/// A script can use the dynamics host even when all body settings are defaults.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn requires_dynamics_host(bytes: &[u8]) -> bool {
    imports_host(bytes, |name| matches!(name, "apply_force" | "apply_impulse"))
}

/// Explicit kinematic teleport is an optional script ABI extension.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn requires_teleport_host(bytes: &[u8]) -> bool {
    imports_host(bytes, |name| name == "teleport_kinematic")
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn requires_multi_overlap_host(bytes: &[u8]) -> bool {
    imports_host(bytes, |name| name == "overlap_shape_into")
}

/// Detect optional physics query imports even without an authored collider.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn requires_queries_host(bytes: &[u8]) -> bool {
    imports_host(bytes, |name| is_physics_query(name) || name == "event_contact")
}

/// Only modules using the new script imports require an updated player.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn requires_input_host(bytes: &[u8]) -> bool {
    imports_host(bytes, input::is_import)
}

/// Camera effect imports need the same player capability as authored camera settings.
pub(crate) fn requires_camera_effects_host(bytes: &[u8]) -> bool {
    #[cfg(not(target_arch = "wasm32"))]
    { imports_host(bytes, |name| name == "camera_set_effects") }
    #[cfg(target_arch = "wasm32")]
    {
        // The native exporter checked the import table. Reserve conservatively on loading
        // the browser package without another parser dependency.
        bytes.windows(b"camera_set_effects".len()).any(|part| part == b"camera_set_effects")
    }
}

/// Whether a guest requires the controller output ABI.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn requires_rumble_host(bytes: &[u8]) -> bool {
    imports_host(bytes, |name| name == "rumble")
}

/// Whether the guest uses the list extensions of the user-event ABI.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn requires_list_events_host(bytes: &[u8]) -> bool {
    imports_host(bytes, |name| {
        name.starts_with("user_event_list_") || name.starts_with("event_user_list_")
    })
}

/// Whether the guest imports typed cross-entity text, reference or list access.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn requires_component_fields_host(bytes: &[u8]) -> bool {
    imports_host(bytes, component_fields::is_import)
}

/// Whether the guest can assign a texture to a cross-entity component field.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn writes_texture_fields(bytes: &[u8]) -> bool {
    imports_host(bytes, |name| name == "set_field_texture")
}

/// Existing raycasts switch from bounding boxes to exact shapes in physics v2.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn imports_raycast(bytes: &[u8]) -> bool {
    imports_host(bytes, |name| name == "game_raycast")
}

/// Whether the module starts sound cues, so the scene's audio prepares every clip.
#[cfg(all(feature = "native-audio", not(target_arch = "wasm32")))]
pub(crate) fn plays_sounds(bytes: &[u8]) -> bool {
    imports_host(bytes, |name| name == "play_sound")
}

#[cfg(not(target_arch = "wasm32"))]
fn imports_host(bytes: &[u8], mut uses: impl FnMut(&str) -> bool) -> bool {
    use wasmtime::wasmparser::{Parser, Payload};

    Parser::new(0).parse_all(bytes).any(|part| {
        let Ok(Payload::ImportSection(imports)) = part else {
            return false;
        };
        imports.into_imports().flatten().any(|import| {
            is_host_module(import.module) && uses(import.name)
        })
    })
}

/// Host operations referenced by a compiled guest. The compiler records these
/// before asset selection. No exports need to run to discover indirect calls.
pub fn script_host_imports(bytes: &[u8]) -> Result<std::collections::BTreeSet<String>, String> {
    let mut names = std::collections::BTreeSet::new();
    #[cfg(not(target_arch = "wasm32"))]
    imports_host(bytes, |name| {
        names.insert(name.to_owned());
        false
    });
    #[cfg(target_arch = "wasm32")]
    {
        let mut config = Config::default();
        config.enforced_limits(EnforcedLimits::strict());
        let module = Module::new(&Engine::new(&config), bytes).map_err(|e| e.to_string())?;
        for import in module.imports().filter(|i| is_host_module(i.module())) {
            names.insert(import.name().to_owned());
        }
    }
    Ok(names)
}

/// Checks that a module can be reset in place for reuse on a spawnable prefab: it must
/// export the memory it defines as `memory` and every mutable global it defines, and every
/// mutable global must be numeric (no reference or `v128`). The host can read and write only exported state, and a fresh
/// instantiation per spawn would allocate.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn resettable_module(bytes: &[u8]) -> Result<(), String> {
    use wasmtime::wasmparser::{ExternalKind, Parser, Payload, TypeRef, ValType};

    let mut imported_globals = 0u32;
    let mut imported_memories = 0u32;
    // Defined mutable globals as (index, not numeric); defined memories by index.
    let mut mutable = Vec::new();
    let mut memories = Vec::new();
    let mut exported_globals = Vec::new();
    let mut exported_memories = Vec::new();
    for part in Parser::new(0).parse_all(bytes) {
        match part.map_err(|error| error.to_string())? {
            Payload::ImportSection(imports) => {
                for import in imports.into_imports() {
                    match import.map_err(|error| error.to_string())?.ty {
                        TypeRef::Global(_) => imported_globals += 1,
                        TypeRef::Memory(_) => imported_memories += 1,
                        _ => {}
                    }
                }
            }
            Payload::GlobalSection(globals) => {
                for (index, global) in globals.into_iter().enumerate() {
                    let ty = global.map_err(|error| error.to_string())?.ty;
                    if ty.mutable {
                        mutable.push((
                            imported_globals + index as u32,
                            matches!(ty.content_type, ValType::Ref(_) | ValType::V128),
                        ));
                    }
                }
            }
            Payload::MemorySection(section) => {
                memories.extend((0..section.count()).map(|index| imported_memories + index));
            }
            Payload::ExportSection(exports) => {
                for export in exports {
                    let export = export.map_err(|error| error.to_string())?;
                    match export.kind {
                        ExternalKind::Global => exported_globals.push(export.index),
                        // The reset finds the memory by this name.
                        ExternalKind::Memory if export.name == "memory" => {
                            exported_memories.push(export.index)
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    if mutable
        .iter()
        .any(|&(index, reference)| reference || !exported_globals.contains(&index))
    {
        return Err("Scripts on spawnable prefabs must export every mutable global they define, and each must hold an i32, i64, f32 or f64, so a reused instance can be reset. MIR builds do this; rebuild the module with MIR.".into());
    }
    if memories
        .iter()
        .any(|index| !exported_memories.contains(index))
    {
        return Err("Scripts on spawnable prefabs must export the memory they define as \"memory\", so a reused instance can be reset.".into());
    }
    Ok(())
}

/// Checks that a module can be reset in place when its scene world is reused by a native
/// player: the rules of [`resettable_module`], and no instruction that changes state a reset
/// cannot restore: tables (`table.set`, `table.grow`, `table.fill`, `table.copy`,
/// `table.init`, `elem.drop`) and dropped data segments (`data.drop`).
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn rewindable_module(bytes: &[u8]) -> Result<(), String> {
    use wasmtime::wasmparser::{Operator, Parser, Payload};

    resettable_module(bytes)?;
    for part in Parser::new(0).parse_all(bytes) {
        if let Payload::CodeSectionEntry(body) = part.map_err(|error| error.to_string())? {
            let mut operators = body
                .get_operators_reader()
                .map_err(|error| error.to_string())?;
            while !operators.eof() {
                match operators.read().map_err(|error| error.to_string())? {
                    Operator::TableSet { .. }
                    | Operator::TableGrow { .. }
                    | Operator::TableFill { .. }
                    | Operator::TableCopy { .. }
                    | Operator::TableInit { .. }
                    | Operator::ElemDrop { .. }
                    | Operator::DataDrop { .. } => {
                        return Err("The module changes a table or drops a data segment, which a reset cannot restore.".into());
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

/// The state a fresh instance starts with: its linear memory and the values of its exported
/// mutable globals. A reused spawned instance is restored from it.
pub(crate) struct ResetImage {
    memory: Box<[u8]>,
    globals: Box<[Val]>,
}

/// Script state a persistent entity carries from one scene world to the next. The session
/// keeps one per persistent node and refills it, so the buffers are reused.
#[derive(Default)]
pub(crate) struct CarriedVm {
    memory: Vec<u8>,
    globals: Vec<Val>,
    state: [f64; 32],
    random: Option<Rng>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Callback {
    Entity,
    System,
}

impl Callback {
    fn export(self) -> &'static str {
        match self {
            Self::Entity => "mir_fixed_update",
            Self::System => "mir_update",
        }
    }
}

/// Optional `mir_v2` callbacks. All share the signature
/// `(move_x, move_y, dt, flags, event_index)`; start and stop pass -1 as the index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lifecycle {
    Start,
    Stop,
    Event,
    Collision,
    Sensor,
}

impl Lifecycle {
    pub(crate) const ALL: [Self; 5] = [
        Self::Start,
        Self::Stop,
        Self::Event,
        Self::Collision,
        Self::Sensor,
    ];

    pub(crate) fn export(self) -> &'static str {
        match self {
            Self::Start => "mir_start",
            Self::Stop => "mir_stop",
            Self::Event => "mir_event",
            Self::Collision => "mir_collision",
            Self::Sensor => "mir_sensor",
        }
    }

    /// Name of the SDK function behind the export.
    pub(crate) fn callback(self) -> &'static str {
        match self {
            Self::Start => "on_start",
            Self::Stop => "on_stop",
            Self::Event => "on_event",
            Self::Collision => "on_collision",
            Self::Sensor => "on_sensor",
        }
    }
}

/// A typed value a script writes into another entity's component field.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum FieldValue {
    Number(f64),
    Boolean(bool),
    Vec2([f64; 2]),
    Color([f64; 4]),
    Text { start: u32, len: u16 },
    Reference(Uuid),
    ListLength(u16),
    ListItem { index: u16, value: FieldItem },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum FieldItem {
    Number(f64),
    Boolean(bool),
    Text { start: u32, len: u16 },
    Reference(Uuid),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum ScriptCommand {
    /// A prefab spawn the call reserved; the slot is already taken, so applying it does
    /// nothing. It counts toward the callback's command limit.
    Reserved,
    Move([f32; 3]),
    Velocity([f32; 2]),
    ApplyForce {
        entity: EntityId,
        force: [f32; 2],
    },
    ApplyImpulse {
        entity: EntityId,
        impulse: [f32; 2],
    },
    Gameplay(crate::gameplay::Command),
    SetPosition {
        entity: EntityId,
        value: [f32; 3],
    },
    TeleportKinematic {
        entity: EntityId,
        value: [f32; 3],
    },
    SetRotation {
        entity: EntityId,
        value: [f32; 4],
    },
    SetScale {
        entity: EntityId,
        value: [f32; 3],
    },
    /// Field `field` of component `component`, both indices in the project's name order.
    SetField {
        entity: EntityId,
        component: u16,
        field: u16,
        value: FieldValue,
    },
    SetVisible {
        entity: EntityId,
        visible: bool,
    },
    SetAnimationState {
        entity: EntityId,
        state: u16,
    },
    SetTint {
        entity: EntityId,
        color: [f32; 4],
    },
    /// Caption bytes `start..start + len` of the callback's text arena.
    SetUiText {
        entity: EntityId,
        start: u16,
        len: u16,
    },
    ClearUiText {
        entity: EntityId,
    },
    CameraFollow {
        entity: EntityId,
    },
    CameraZoom(f32),
    CameraSetEffects { entity: EntityId, effects: crate::camera::CameraEffects },
    PlaySound {
        entity: EntityId,
        gain: f32,
    },
    Rumble {
        slot: usize,
        request: crate::input::RumbleRequest,
    },
    /// Time scale in thousandths for the next tick.
    SetTimeScale(u16),
    /// Pauses (`true`) or resumes the game.
    SetPaused(bool),
    /// Timer definition `def` for `target` (nil for none); `ticks` 0 uses its length.
    StartTimer {
        def: u16,
        target: Uuid,
        ticks: u32,
    },
    CancelTimer {
        def: u16,
        target: Uuid,
    },
    /// A tween start or stop the call queued in the lent time state; it counts toward the
    /// callback's command limit and is discarded with the call when the call fails.
    Tween,
}

/// A tween a `mir_v2` call is filling in between `tween_begin` and `tween_commit`.
#[derive(Clone, Copy)]
pub(crate) struct TweenDraft {
    entity: Uuid,
    handle: Option<EntityId>,
    property: u32,
    ticks: u32,
    easing: crate::time::Easing,
    clock: crate::time::Clock,
    from: Option<[f32; 4]>,
    to: Option<[f32; 4]>,
    field: Option<(crate::time::Ident, crate::time::Ident)>,
}

/// Most tweens one callback may start or stop.
pub(crate) const MAX_TWEENS_PER_CALLBACK: usize = 64;

/// Read-only facts about the running scene that `mir_v2` calls resolve against. Built once
/// per world when a loaded module uses `mir_v2`.
pub(crate) struct ScriptScene {
    pub index: BTreeMap<Uuid, EntityId>,
    pub slots: Vec<SceneSlot>,
    pub two_dimensional: bool,
    pub definitions: Rc<BTreeMap<String, ComponentDefinition>>,
    /// Sorted IDs of every prefab of the project, spawnable or not.
    pub prefabs: Vec<Uuid>,
    /// Sorted IDs of every persistent node of the project.
    pub persistent: Rc<[Uuid]>,
    pub textures: Vec<Uuid>,
}

/// One authored entity as `mir_v2` calls see it, in scene slot order.
pub(crate) struct SceneSlot {
    pub id: Uuid,
    /// Has a body or player controller, so physics owns its transform.
    pub body: bool,
    pub light: bool,
    pub camera: bool,
    pub ui: bool,
    pub sound: bool,
    pub color: Option<[f32; 4]>,
    pub states: Vec<String>,
}

/// Presentation values scripts set; absent entries leave the authored values.
#[derive(Default)]
pub(crate) struct ScriptOverrides {
    pub hidden: SparseSet<bool>,
    pub tint: SparseSet<[f32; 4]>,
    pub camera_effects: SparseSet<crate::camera::CameraEffects>,
    /// UI caption buffers reserved per UI entity; the flag marks an active override.
    pub captions: SparseSet<(bool, String)>,
}

/// World state lent to a `mir_v2` call for reading. The runtime swaps its own containers
/// in before the call and back after it.
#[derive(Default)]
pub(crate) struct LentWorld {
    pub transforms: SparseSet<Transform>,
    pub store: crate::runtime::Components,
    pub animators: SparseSet<crate::animation::Animator>,
    pub overrides: ScriptOverrides,
    pub parents: SparseSet<EntityId>,
    /// Spawn slots of the world; lent to every `mir_v2` call when the project spawns.
    pub spawner: Option<Box<crate::runtime::spawn::Spawner>>,
    /// The session's spawn ID counter, lent with `spawner`.
    pub next_id: u64,
    /// The world's time state, lent to modules that use time imports.
    pub time: crate::runtime::time::Time,
}

/// PCG32 (XSH RR) with a fixed increment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Rng(u64);

impl Rng {
    const MULTIPLIER: u64 = 6364136223846793005;
    const INCREMENT: u64 = 1442695040888963407;

    pub(crate) fn new(seed: u64) -> Self {
        let mut rng = Self(0);
        rng.next();
        rng.0 = rng.0.wrapping_add(seed);
        rng.next();
        rng
    }

    pub(crate) fn next(&mut self) -> u32 {
        let old = self.0;
        self.0 = old
            .wrapping_mul(Self::MULTIPLIER)
            .wrapping_add(Self::INCREMENT);
        let shifted = (((old >> 18) ^ old) >> 27) as u32;
        shifted.rotate_right((old >> 59) as u32)
    }
}

pub(crate) fn splitmix64(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E3779B97F4A7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
    z ^ (z >> 31)
}

/// Input and staged changes for one invocation. Only commit changes after a successful call.
#[derive(Default)]
pub struct Frame {
    pub(crate) input: Option<Box<input::Sample>>,
    pub actions: Vec<(String, bool)>,
    pub events: Vec<Event>,
    pub clicked_button: Option<Uuid>,
    pub entity: Uuid,
    pub components: ComponentValues,
    /// Shared project schema defaults used to attach components from system callbacks.
    pub component_defaults: Rc<ComponentValues>,
    /// Entries of components detached from `components`, lent for system callbacks so an
    /// attach reuses one instead of allocating.
    pub(crate) component_spares: crate::runtime::ComponentSpares,
    /// Shared project component schema; system callbacks that write components use it to
    /// grow lists and to write text into empty sound fields.
    pub component_definitions: Rc<std::collections::BTreeMap<String, ComponentDefinition>>,
    pub commands: Vec<ScriptCommand>,
    pub(crate) world: Option<Rc<crate::runtime::gameplay::WorldRead>>,
    /// The tick's user event emitter, lent for the call to modules that emit.
    pub(crate) user_out: UserEmitter,
    /// Payloads of the user events in `events`, lent for the call to modules that read them.
    pub(crate) user_in: UserPayloads,
    /// Declared user events; set for modules that emit or read user events.
    pub(crate) user_schema: Rc<UserSchema>,
    found: Option<Uuid>,
    record: Option<[u64; 2]>,
    /// Scene facts for `mir_v2` calls; set for `mir_v2` modules.
    pub(crate) scene: Option<Rc<ScriptScene>>,
    /// World state lent for the call to `mir_v2` modules that read it.
    pub(crate) lent: LentWorld,
    /// UI caption bytes the call's `SetUiText` commands point into.
    pub(crate) text: Vec<u8>,
    /// Bounded storage for text written to other entities' component fields.
    pub(crate) field_text: Vec<u8>,
    /// Session tick count of the running tick.
    pub(crate) tick: u64,
    /// Seconds since the scene world started.
    pub(crate) scene_time: f32,
    /// Script sound cues the tick still allows.
    pub(crate) sounds_left: u32,
    /// Prefab spawns the call requested that were refused, reported after a successful call.
    pub(crate) spawn_rejected: Vec<(Uuid, crate::runtime::events::SpawnRejection)>,
    /// The tween being filled in by the call.
    pub(crate) tween_draft: Option<TweenDraft>,
    /// Tween starts and stops the call queued.
    pub(crate) tweens_queued: usize,
    /// The game is paused by a `set_paused` command.
    pub(crate) game_paused: bool,
    /// A replacing scene change is pending, so additive scenes cannot open.
    pub(crate) scene_change_pending: bool,
    /// An additive scene a call asked for in a world without a spawner, which therefore does
    /// not declare it; the world takes and reports it at its next tick boundary.
    pub(crate) scene_refused: Option<Uuid>,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct FrameInputs {
    pub input: bool,
    pub actions: bool,
    pub events: bool,
    pub components: bool,
    pub component_writes: bool,
    pub gameplay: bool,
    pub world_read: bool,
    pub world_components: bool,
    pub world_records: bool,
    pub user_out: bool,
    pub user_in: bool,
    /// Reads or sets transforms through `mir_v2`.
    pub transforms: bool,
    /// Reads or writes other entities' components through `mir_v2`.
    pub world_store: bool,
    /// Iterates component members.
    pub query: bool,
    /// Draws random numbers.
    pub random: bool,
    /// Changes visibility, animation, tint, UI text or the camera.
    pub presentation: bool,
    /// Starts sound cues.
    pub sound: bool,
    /// Queues UI text.
    pub text_commands: bool,
    pub field_text_commands: bool,
    pub structured_field_writes: bool,
    /// Spawns prefabs, despawns or reparents entities through `mir_v2`.
    pub spawn: bool,
    /// Reads or changes the time scale, timers or tweens.
    pub time: bool,
    /// Can enqueue tween requests.
    pub tweens: bool,
}

impl FrameInputs {
    fn for_module(module: &Module) -> Self {
        let mut inputs = Self::default();
        // Indirect calls also resolve through Wasm's import table. Inspect the
        // whole module because the entity and system exports can share code.
        for import in module
            .imports()
            .filter(|import| is_host_module(import.module()))
        {
            if import.module() == IMPORT_MODULE_V2 {
                match import.name() {
                    name if input::is_import(name) => {
                        inputs.input = true;
                        inputs.actions |= name == "input_action";
                    }
                    "position" | "rotation" | "scale" | "has_transform" | "set_position"
                    | "set_rotation" | "set_scale" | "teleport_kinematic" => inputs.transforms = true,
                    "query_begin" | "query_entity" => inputs.query = true,
                    "field_number" | "field_boolean" | "field_vec2" | "field_color"
                    | "has_field" | "set_field_number" | "set_field_boolean" | "set_field_vec2"
                    | "set_field_color" => inputs.world_store = true,
                    name if component_fields::is_import(name) => {
                        inputs.world_store = true;
                        inputs.field_text_commands |= name == "set_field_text";
                        inputs.structured_field_writes |= name.starts_with("set_");
                    }
                    // Forces resolve an entity here but access physics only at commit.
                    "tick" | "scene_time" | "apply_force" | "apply_impulse" => {}
                    name if is_physics_query(name) => {
                        inputs.gameplay = true;
                        inputs.world_read = true;
                    }
                    "time_scale" | "set_time_scale" | "timer_start" | "timer_cancel"
                    | "timer_remaining" => inputs.time = true,
                    "tween_begin" | "tween_field" | "tween_from" | "tween_to" | "tween_commit"
                    | "tween_stop" => {
                        inputs.time = true;
                        inputs.tweens = true;
                        // Field tweens check that the entity carries the component.
                        inputs.world_store = true;
                    }
                    "random_u32" => inputs.random = true,
                    "set_visible"
                    | "set_animation_state"
                    | "animation_state_is"
                    | "set_tint"
                    | "tint"
                    | "clear_ui_text"
                    | "camera_follow"
                    | "camera_zoom"
                    | "camera_set_effects" => inputs.presentation = true,
                    "set_ui_text" => {
                        inputs.presentation = true;
                        inputs.text_commands = true;
                    }
                    "play_sound" => inputs.sound = true,
                    "rumble" => {},
                    "event_spawn_rejected_reason" | "event_contact" => inputs.events = true,
                    // The spawner is lent to every `mir_v2` call; the pause flag is set on
                    // every call.
                    "scene_load" | "scene_unload" | "scene_loaded" | "game_paused"
                    | "set_game_paused" | "entity_persistent" => {}
                    "prefab" | "spawn" | "spawned" | "despawn" | "set_parent" | "parent" => {
                        inputs.spawn = true;
                        inputs.gameplay = true;
                    }
                    // Unknown `mir_v2` names fail to link, so they never reach a world.
                    _ => {}
                }
                continue;
            }
            match import.name() {
                "action" => inputs.actions = true,
                "event_action" => {
                    inputs.actions = true;
                    inputs.events = true;
                }
                "event_count" | "event_kind" | "event_part" => inputs.events = true,
                "has_component" | "number" | "boolean" | "read_text" | "len" | "number_at"
                | "boolean_at" | "read_text_at" | "component_id_part" => inputs.components = true,
                "add_component" | "remove_component" | "set_number" | "set_boolean"
                | "set_text" | "set_len" | "set_number_at" | "set_boolean_at" | "set_text_at"
                | "set_component_id" => {
                    inputs.components = true;
                    inputs.component_writes = true;
                }
                "move_by" | "set_velocity" | "state" | "set_state" | "entity_part" | "game_record_part" => {}
                "event_signal" => inputs.events = true,
                "user_event_begin" | "user_event_number" | "user_event_boolean"
                | "user_event_vec2" | "user_event_color" | "user_event_id" | "user_event_text"
                | "user_event_send" => inputs.user_out = true,
                name if name.starts_with("user_event_list_") => inputs.user_out = true,
                "event_user_is"
                | "event_user_number"
                | "event_user_boolean"
                | "event_user_number_at"
                | "event_user_id_part"
                | "event_user_text"
                | "event_user_party_part" => {
                    inputs.events = true;
                    inputs.user_in = true;
                }
                name if name.starts_with("event_user_list_") => {
                    inputs.events = true;
                    inputs.user_in = true;
                }
                name if is_world_read_import(name) => {
                    inputs.gameplay = true;
                    inputs.world_read = true;
                    inputs.world_components |= name == "game_find_component";
                    inputs.world_records |= name == "game_read_record";
                }
                name if is_game_command_import(name) => inputs.gameplay = true,
                // A new host import starts conservatively until its inputs
                // are classified here.
                _ => {
                    return Self {
                        input: true,
                        actions: true,
                        events: true,
                        components: true,
                        component_writes: true,
                        gameplay: true,
                        world_read: true,
                        world_components: true,
                        world_records: true,
                        user_out: true,
                        user_in: true,
                        transforms: true,
                        world_store: true,
                        query: true,
                        random: true,
                        presentation: true,
                        sound: true,
                        text_commands: true,
                        field_text_commands: true,
                        structured_field_writes: true,
                        spawn: true,
                        time: true,
                        tweens: true,
                    };
                }
            }
        }
        for lifecycle in [Lifecycle::Event, Lifecycle::Collision, Lifecycle::Sensor] {
            if module.get_export(lifecycle.export()).is_some() {
                inputs.events = true;
            }
        }
        inputs
    }
}

struct Host {
    frame: Frame,
    state: [f64; 32],
    limits: StoreLimits,
    role: Callback,
    fuel: u64,
    max_commands: usize,
    random: Option<Rng>,
    query: Vec<EntityId>,
}

impl Host {
    fn command(&mut self, command: ScriptCommand, values: &[f32]) -> Result<(), Error> {
        if values.iter().any(|n| !n.is_finite() || n.abs() > 1000.) {
            return Err(host_error(
                "Movement and velocity must be finite and within ±1000.",
            ));
        }
        self.push(command)
    }

    fn push(&mut self, command: ScriptCommand) -> Result<(), Error> {
        if self.frame.commands.len() == self.max_commands {
            return Err(host_error("Script command capacity exceeded."));
        }
        self.frame.commands.push(command);
        Ok(())
    }
}

/// Configure one engine per script catalog; reuse the engine when compiling multiple modules.
pub(crate) struct VmEngine {
    engine: Engine,
    linker: Rc<Linker<Host>>,
    limits: ScriptLimits,
}

impl VmEngine {
    pub fn new(limits: &ScriptLimits) -> Self {
        let mut config = Config::default();
        // Wasmtime can finish compiling a small script before every worker of
        // the global Rayon pool has started. On Windows their initialization
        // can then allocate during gameplay. Keep compilation on the loader
        // thread for the allocation-free build. Physics uses its own pool.
        #[cfg(all(target_os = "windows", feature = "zero-alloc"))]
        config.parallel_compilation(false);
        #[cfg(target_arch = "wasm32")]
        config
            .consume_fuel(true)
            .enforced_limits(EnforcedLimits::strict())
            .set_stack_limits(
                StackLimits::new(128, 16_384, 64).expect("valid script stack bounds"),
            );
        #[cfg(target_arch = "wasm32")]
        let engine = Engine::new(&config);
        #[cfg(not(target_arch = "wasm32"))]
        let engine = Engine::new(config
            .consume_fuel(true)
            .cranelift_opt_level(OptLevel::Speed)
            .cranelift_nan_canonicalization(true)
            .max_wasm_stack(256 * 1024)
            .memory_reservation(u64::from(limits.memory_bytes))
            .memory_reservation_for_growth(0)
            .wasm_multi_memory(false)
            .wasm_memory64(false)
            .wasm_relaxed_simd(false)
            .wasm_backtrace_max_frames(None)
        ).expect("valid MIR script engine configuration");
        let mut linker = Linker::new(&engine);
        register_imports(&mut linker).expect("MIR host import names are unique");
        register_v2_imports(&mut linker).expect("MIR host import names are unique");
        #[cfg(all(feature = "render-allocation-audit", not(target_arch = "wasm32")))]
        linker
            .func_wrap(
                "mir_audit_v1",
                "heap_request",
                crate::wasm_allocation_audit::heap_request,
            )
            .expect("unique audit hook");
        Self {
            engine,
            linker: Rc::new(linker),
            limits: *limits,
        }
    }

    pub fn compile(&self, bytes: &[u8]) -> Result<Program, String> {
        if bytes.len() > MAX_RUST_MODULE_BYTES {
            return Err("Rust script module exceeds 256 KiB.".into());
        }
        #[cfg(not(target_arch = "wasm32"))]
        for part in wasmtime::wasmparser::Parser::new(0).parse_all(bytes) {
            if matches!(part.map_err(|error| error.to_string())?, wasmtime::wasmparser::Payload::StartSection { .. }) {
                return Err("Wasm start functions are forbidden in MIR scripts.".into());
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        let (module, lowered) = {
            Module::validate(&self.engine, bytes).map_err(|e| e.to_string())?;
            // Keep the original execution path if engine limits prevent extension.
            if let Some(copy) = trap_status::lower(bytes)
                && let Ok(module) = Module::new(&self.engine, &copy)
            {
                (module, true)
            } else {
                (Module::new(&self.engine, bytes).map_err(|e| e.to_string())?, false)
            }
        };
        #[cfg(target_arch = "wasm32")]
        let module = Module::new(&self.engine, bytes).map_err(|e| e.to_string())?;
        let is_v2 = module
            .imports()
            .any(|import| import.module() == IMPORT_MODULE_V2)
            || Lifecycle::ALL
                .iter()
                .any(|lifecycle| module.get_export(lifecycle.export()).is_some());
        Ok(Program {
            #[cfg(not(target_arch = "wasm32"))]
            lowered,
            inputs: FrameInputs::for_module(&module),
            is_v2,
            module,
            linker: self.linker.clone(),
            limits: self.limits,
        })
    }
}

pub(crate) struct Program {
    #[cfg(not(target_arch = "wasm32"))]
    lowered: bool,
    module: Module,
    linker: Rc<Linker<Host>>,
    inputs: FrameInputs,
    is_v2: bool,
    limits: ScriptLimits,
}
type Entry = TypedFunc<(f32, f32, f32, i32), ()>;
type Entry2 = TypedFunc<(f32, f32, f32, i32, i32), ()>;

impl Program {
    fn host_entry(&self, name: &'static str) -> std::borrow::Cow<'static, str> {
        #[cfg(not(target_arch = "wasm32"))]
        if self.lowered {
            let private = format!("{}.{name}", trap_status::STATUS);
            if self.module.get_export(&private).is_some() {
                return private.into();
            }
        }
        name.into()
    }

    /// Allocate isolated game state once when an entity or system starts running.
    pub fn instantiate(&self) -> Result<ScriptVm, String> {
        let limits = StoreLimitsBuilder::new()
            .memory_size(self.limits.memory_bytes as usize)
            .table_elements(1024)
            .memories(1)
            .tables(1)
            .instances(1)
            .build();
        let max_commands = self.limits.commands_per_callback as usize;
        let mut store = Store::new(
            self.module.engine(),
            Host {
                frame: Frame {
                    input: self.inputs.input.then(Box::default),
                    commands: Vec::with_capacity(max_commands),
                    ..Frame::default()
                },
                state: [0.; 32],
                limits,
                role: Callback::Entity,
                fuel: self.limits.fuel_per_callback,
                max_commands,
                random: None,
                query: Vec::new(),
            },
        );
        store.limiter(|host| &mut host.limits);
        // Module initialization can charge fuel for data and table segments.
        #[cfg(not(target_arch = "wasm32"))]
        store
            .set_fuel(self.limits.fuel_per_callback)
            .map_err(|error| error.to_string())?;
        #[cfg(target_arch = "wasm32")]
        let instance = self
            .linker
            .instantiate(&mut store, &self.module)
            .and_then(|pre| pre.ensure_no_start(&mut store).map_err(Into::into))
            .map_err(|e| e.to_string())?;
        #[cfg(not(target_arch = "wasm32"))]
        let instance = self.linker.instantiate(&mut store, &self.module)
            .map_err(|error| format!("{error:#}"))?;
        let mut entry = |role: Callback| -> Result<Option<Entry>, String> {
            let name = &*self.host_entry(role.export());
            instance
                .get_export(&mut store, name)
                .map(|_| {
                    instance
                        .get_typed_func(&mut store, name)
                        .map_err(|e| format!("{name}: {e:#}"))
                })
                .transpose()
        };
        let entity = entry(Callback::Entity)?;
        let system = entry(Callback::System)?;
        let mut lifecycle = [None, None, None, None, None];
        for (slot, kind) in lifecycle.iter_mut().zip(Lifecycle::ALL) {
            let name = &*self.host_entry(kind.export());
            *slot = instance
                .get_export(&mut store, name)
                .map(|_| {
                    instance
                        .get_typed_func::<(f32, f32, f32, i32, i32), ()>(&mut store, name)
                        .map_err(|e| format!("{name}: {e:#}"))
                })
                .transpose()?;
        }
        // Rust modules built by MIR export their shadow stack pointer; a trap skips the
        // epilogues that restore it, so a `mir_v2` instance that keeps running resets it.
        let stack_pointer = instance
            .get_global(&mut store, "__stack_pointer")
            .filter(|global| self.is_v2 && matches!(global.get(&mut store), Val::I32(_)));
        if self.inputs.random {
            store.data_mut().random = Some(Rng::new(0));
        }
        if self.inputs.text_commands {
            store.data_mut().frame.text.reserve_exact(TEXT_ARENA_BYTES);
        }
        if self.inputs.field_text_commands {
            store.data_mut().frame.field_text.reserve_exact(component_fields::TEXT_BYTES);
        }
        if self.inputs.spawn {
            store
                .data_mut()
                .frame
                .spawn_rejected
                .reserve_exact(max_commands);
        }
        let memory = instance.get_memory(&mut store, "memory");
        let mut globals = Vec::new();
        for export in self.module.exports() {
            #[cfg(not(target_arch = "wasm32"))]
            if self.lowered && export.name() == trap_status::STATUS {
                continue;
            }
            if let ExternType::Global(ty) = export.ty()
                && resettable_global(&ty)
                && let Some(global) = instance.get_global(&mut store, export.name())
            {
                globals.push(global);
            }
        }
        Ok(ScriptVm {
            #[cfg(not(target_arch = "wasm32"))]
            trap_flag: self.lowered.then(|| instance.get_global(&mut store, trap_status::STATUS)
                .expect("private trap status is exported")),
            #[cfg(all(feature = "render-allocation-audit", not(target_arch = "wasm32")))]
            audit: crate::wasm_allocation_audit::Guest::new(&self.module),
            store,
            entity,
            system,
            lifecycle,
            inputs: self.inputs,
            is_v2: self.is_v2,
            stack_pointer: stack_pointer.map(|global| (global, Val::I32(0))),
            state: [0.; 32],
            memory,
            globals: globals.into_boxed_slice(),
            reset: None,
        })
    }
}

/// Whether an exported global is mutable and numeric, so a reset restores it.
#[cfg(not(target_arch = "wasm32"))]
fn resettable_global(ty: &wasmtime::GlobalType) -> bool {
    ty.mutability().is_var() && ty.content().is_num()
}

#[cfg(target_arch = "wasm32")]
fn resettable_global(ty: &wasmi::GlobalType) -> bool {
    ty.mutability().is_mut() && ty.content().is_num()
}

pub(crate) struct ScriptVm {
    #[cfg(not(target_arch = "wasm32"))]
    trap_flag: Option<Global>,
    #[cfg(all(feature = "render-allocation-audit", not(target_arch = "wasm32")))]
    audit: crate::wasm_allocation_audit::Guest,
    store: Store<Host>,
    entity: Option<Entry>,
    system: Option<Entry>,
    lifecycle: [Option<Entry2>; 5],
    inputs: FrameInputs,
    is_v2: bool,
    /// Exported `__stack_pointer` of a `mir_v2` module and its value when the call began.
    stack_pointer: Option<(Global, Val)>,
    /// `set_state` slots when the call began; a failed `mir_v2` call restores them.
    state: [f64; 32],
    /// The exported linear memory, if any.
    memory: Option<Memory>,
    /// Exported mutable numeric globals, in export order.
    globals: Box<[Global]>,
    /// The fresh state [`ScriptVm::reset`] restores; set for instances on spawn rows.
    reset: Option<Rc<ResetImage>>,
}

impl ScriptVm {
    #[cfg(test)]
    pub fn frame(&self) -> &Frame {
        &self.store.data().frame
    }
    pub(crate) fn frame_mut(&mut self) -> &mut Frame {
        &mut self.store.data_mut().frame
    }

    pub(crate) fn inputs(&self) -> FrameInputs {
        self.inputs
    }

    /// Whether the module imports from `mir_v2` or exports a lifecycle callback.
    pub(crate) fn is_v2(&self) -> bool {
        self.is_v2
    }

    /// Restart the module's random stream from `seed`.
    pub(crate) fn seed_random(&mut self, seed: u64) {
        let host = self.store.data_mut();
        if host.random.is_some() {
            host.random = Some(Rng::new(seed));
        }
    }

    /// Copies this instance's memory and exported mutable globals. Call it on a fresh
    /// instance, before any callback.
    pub(crate) fn capture_reset_image(&mut self) -> ResetImage {
        let memory = self
            .memory
            .map(|memory| memory.data(&self.store).into())
            .unwrap_or_default();
        let globals = self
            .globals
            .iter()
            .map(|global| global.get(&mut self.store))
            .collect();
        ResetImage { memory, globals }
    }

    /// Makes [`ScriptVm::reset`] restore `image`, captured from a fresh instance of the same
    /// program.
    pub(crate) fn make_resettable(&mut self, image: Rc<ResetImage>) {
        self.reset = Some(image);
    }

    /// Returns the instance to the state it had when it was created, without allocating:
    /// memory from the reset image with any grown tail zeroed (memory does not shrink),
    /// exported mutable globals, state slots, and the queued commands, text, query and
    /// lookups of the last call. The random stream is seeded separately.
    pub(crate) fn reset(&mut self) -> Result<(), String> {
        let image = self
            .reset
            .clone()
            .ok_or("The script instance cannot be reset")?;
        if let Some(memory) = self.memory {
            let data = memory.data_mut(&mut self.store);
            let (start, tail) = data.split_at_mut(image.memory.len().min(data.len()));
            start.copy_from_slice(&image.memory[..start.len()]);
            tail.fill(0);
        }
        for (global, value) in self.globals.iter().zip(&image.globals) {
            global
                .set(&mut self.store, global_value(value))
                .map_err(|e| format!("{e:#}"))?;
        }
        self.state = [0.; 32];
        let host = self.store.data_mut();
        host.state = [0.; 32];
        host.query.clear();
        let frame = &mut host.frame;
        frame.commands.clear();
        frame.text.clear();
        frame.spawn_rejected.clear();
        frame.scene_refused = None;
        frame.found = None;
        frame.record = None;
        frame.entity = Uuid::nil();
        Ok(())
    }

    /// Copies the instance's state for a persistent entity leaving its scene world into
    /// `into`, reusing its buffers: linear memory, exported mutable globals, state slots and
    /// the random stream.
    pub(crate) fn carry_out(&mut self, into: &mut CarriedVm) {
        into.memory.clear();
        if let Some(memory) = self.memory {
            into.memory.extend_from_slice(memory.data(&self.store));
        }
        into.globals.clear();
        for global in &self.globals {
            into.globals.push(global.get(&mut self.store));
        }
        let host = self.store.data();
        into.state = host.state;
        into.random = host.random;
    }

    /// Whether the instance's memory grew past the size of its reset image, so a reset
    /// would leave it larger than a fresh instance.
    pub(crate) fn grew(&self) -> bool {
        match (&self.reset, self.memory) {
            (Some(image), Some(memory)) => memory.data(&self.store).len() > image.memory.len(),
            _ => false,
        }
    }

    /// Whether [`ScriptVm::reset`] can restore this instance.
    pub(crate) fn resettable(&self) -> bool {
        self.reset.is_some()
    }

    /// Writes state taken by [`ScriptVm::carry_out`] from an instance of the same program
    /// into this one, growing its memory when the carried memory is larger.
    pub(crate) fn carry_in(&mut self, carried: &CarriedVm) -> Result<(), String> {
        if let Some(memory) = self.memory {
            let current = memory.data(&self.store).len();
            if carried.memory.len() > current {
                let pages = (carried.memory.len() - current).div_ceil(65536) as u64;
                memory
                    .grow(&mut self.store, pages)
                    .map_err(|e| e.to_string())?;
                #[cfg(all(feature = "render-allocation-audit", not(target_arch = "wasm32")))]
                crate::wasm_allocation_audit::growth(memory.data_size(&self.store) - current);
            }
            let data = memory.data_mut(&mut self.store);
            let (start, tail) = data.split_at_mut(carried.memory.len().min(data.len()));
            start.copy_from_slice(&carried.memory[..start.len()]);
            tail.fill(0);
        }
        if self.globals.len() != carried.globals.len() {
            return Err("The carried script state belongs to another program".into());
        }
        for (global, value) in self.globals.iter().zip(&carried.globals) {
            global
                .set(&mut self.store, global_value(value))
                .map_err(|e| format!("{e:#}"))?;
        }
        self.state = carried.state;
        let host = self.store.data_mut();
        host.state = carried.state;
        if host.random.is_some() {
            host.random = carried.random;
        }
        Ok(())
    }

    /// Test-only counter migration into a fresh candidate. Never transfer guest memory.
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(crate) fn stage_counter_v2(
        &mut self,
        old: &Self,
        versions: (u32, u32),
    ) -> Result<(), &'static str> {
        if versions != (1, 2)
            || !self.is_v2
            || !old.is_v2
            || self.entity.is_none()
            || old.entity.is_none()
            || self.system.is_some()
            || old.system.is_some()
            || self.store.data().random.is_some()
            || old.store.data().random.is_some()
            || Lifecycle::ALL
                .into_iter()
                .any(|cb| self.has_lifecycle(cb) != old.has_lifecycle(cb))
        {
            return Err("restart or replay required");
        }
        let ticks = old.state_slots()[0];
        if !ticks.is_finite() || ticks < 0. || ticks.fract() != 0. {
            return Err("invalid counter");
        }
        self.store.data_mut().state[3] = ticks;
        Ok(())
    }

    /// The `set_state` slots.
    pub(crate) fn state_slots(&self) -> &[f64; 32] {
        &self.store.data().state
    }

    /// Reserve room for the members one `query_begin` collects.
    pub(crate) fn reserve_query(&mut self, entities: usize) {
        if self.inputs.query {
            self.store.data_mut().query.reserve_exact(entities);
        }
    }

    fn entry(&self, role: Callback) -> Option<&Entry> {
        match role {
            Callback::Entity => self.entity.as_ref(),
            Callback::System => self.system.as_ref(),
        }
    }

    pub(crate) fn has_callback(&self, role: Callback) -> bool {
        self.entry(role).is_some()
    }

    pub(crate) fn has_lifecycle(&self, lifecycle: Lifecycle) -> bool {
        self.lifecycle[lifecycle as usize].is_some()
    }

    pub(crate) fn has_any_lifecycle(&self) -> bool {
        self.lifecycle.iter().any(Option::is_some)
    }

    fn begin_call(&mut self, role: Callback) -> Result<(), String> {
        let host = self.store.data_mut();
        host.frame.commands.clear();
        host.frame.text.clear();
        host.frame.field_text.clear();
        host.role = role;
        let fuel = host.fuel;
        if self.is_v2 {
            self.state = host.state;
        }
        if let Some((global, saved)) = &mut self.stack_pointer {
            *saved = global.get(&mut self.store);
        }
        self.store.set_fuel(fuel).map_err(|e| e.to_string())?;
        #[cfg(all(feature = "render-allocation-audit", not(target_arch = "wasm32")))]
        self.audit.begin(self.memory.map(|m| m.data_size(&self.store)));
        Ok(())
    }

    /// A trap and a command rejected after WebAssembly returns both cancel the
    /// callback. In particular, a script may retry a rejected action next tick.
    pub(crate) fn discard_commands(&mut self) {
        let host = self.store.data_mut();
        host.frame.commands.clear();
        if self.is_v2 {
            host.state = self.state;
        }
    }

    fn end_call(&mut self, result: Result<(), Error>) -> Result<(), CallError> {
        #[cfg(all(feature = "render-allocation-audit", not(target_arch = "wasm32")))]
        self.audit.end(self.memory.map(|m| m.data_size(&self.store)));
        let result = result.map_err(|error| CallError::Owned(format!("{error:#}")));
        #[cfg(not(target_arch = "wasm32"))]
        let result = if let Some(flag) = &self.trap_flag
            && matches!(flag.get(&mut self.store), Val::I32(1))
        {
            flag.set(&mut self.store, Val::I32(0)).expect("private mutable i32");
            Err(CallError::Borrowed("wasm trap: wasm `unreachable` instruction executed"))
        } else {
            result
        };
        if let Err(error) = result {
            self.discard_commands();
            if let Some((global, saved)) = &self.stack_pointer {
                global
                    .set(&mut self.store, global_value(saved))
                    .map_err(|e| format!("{e:#}"))?;
            }
            return Err(error);
        }
        Ok(())
    }

    pub fn call(
        &mut self,
        role: Callback,
        x: f32,
        y: f32,
        dt: f32,
        flags: i32,
    ) -> Result<(), CallError> {
        let entry = self
            .entry(role)
            .cloned()
            .ok_or_else(|| format!("Missing export {}", role.export()))?;
        self.begin_call(role)?;
        let result = entry.call(&mut self.store, (x, y, dt, flags));
        self.end_call(result)
    }

    /// Call a `mir_v2` lifecycle export as `role` (which component calls are allowed).
    #[allow(clippy::too_many_arguments)]
    pub fn call_lifecycle(
        &mut self,
        lifecycle: Lifecycle,
        role: Callback,
        x: f32,
        y: f32,
        dt: f32,
        flags: i32,
        index: i32,
    ) -> Result<(), CallError> {
        let entry = self.lifecycle[lifecycle as usize]
            .clone()
            .ok_or_else(|| format!("Missing export {}", lifecycle.export()))?;
        self.begin_call(role)?;
        let result = entry.call(&mut self.store, (x, y, dt, flags, index));
        self.end_call(result)
    }
}

fn parts<'a>(caller: &'a mut Caller<'_, Host>) -> Result<(&'a mut [u8], &'a mut Host), Error> {
    let memory = caller
        .get_export("memory")
        .and_then(Extern::into_memory)
        .ok_or_else(|| host_error("Buffer arguments require an exported guest memory."))?;
    Ok(memory.data_and_store_mut(caller))
}

fn guest_text(memory: &[u8], p: u32, len: u32, max: usize) -> Result<&str, Error> {
    let start = p as usize;
    let len = len as usize;
    if len > max {
        return Err(host_error("Script string exceeds its size limit."));
    }
    let bytes = memory
        .get(start..start.saturating_add(len))
        .filter(|b| b.len() == len)
        .ok_or_else(|| host_error("Script string is outside guest memory."))?;
    std::str::from_utf8(bytes).map_err(|_| host_error("Script string is not UTF-8."))
}

fn field<'a>(
    frame: &'a Frame,
    memory: &[u8],
    c: u32,
    n: u32,
    f: u32,
    m: u32,
) -> Result<Option<&'a Value>, Error> {
    let (component, field) = field_names(memory, c, n, f, m)?;
    Ok(frame
        .components
        .get(component)
        .and_then(|fields| fields.get(field)))
}

fn field_mut<'a>(
    frame: &'a mut Frame,
    memory: &[u8],
    c: u32,
    n: u32,
    f: u32,
    m: u32,
) -> Result<&'a mut Value, Error> {
    let (component, field) = field_names(memory, c, n, f, m)?;
    component_slot_mut(frame.entity, &mut frame.components, component, field)
}

fn component_slot_mut<'a>(
    entity: Uuid,
    values: &'a mut ComponentValues,
    component: &str,
    field: &str,
) -> Result<&'a mut Value, Error> {
    if entity.is_nil() {
        return Err(host_error("Component writes need a matched entity."));
    }
    values
        .get_mut(component)
        .and_then(|fields| fields.get_mut(field))
        .ok_or_else(|| host_error("System component field is missing."))
}

fn field_definition<'a>(
    frame: &'a Frame,
    memory: &[u8],
    c: u32,
    n: u32,
    f: u32,
    m: u32,
) -> Result<Option<&'a crate::FieldDefinition>, Error> {
    let (component, field) = field_names(memory, c, n, f, m)?;
    Ok(frame
        .component_definitions
        .get(component)
        .and_then(|definition| definition.fields.get(field)))
}

/// Type of the field (`index < 0`) or of its list entries.
fn slot_kind<'a>(
    frame: &'a Frame,
    memory: &[u8],
    c: u32,
    n: u32,
    f: u32,
    m: u32,
    index: i64,
) -> Result<Option<&'a FieldType>, Error> {
    Ok(
        field_definition(frame, memory, c, n, f, m)?.map(|d| match (&d.kind, index) {
            (FieldType::List { item, .. }, 0..) => item.as_ref(),
            (kind, _) => kind,
        }),
    )
}

fn entry<'a>(
    frame: &'a Frame,
    memory: &[u8],
    c: u32,
    n: u32,
    f: u32,
    m: u32,
    index: u32,
) -> Result<Option<&'a Value>, Error> {
    Ok(field(frame, memory, c, n, f, m)?
        .and_then(Value::as_array)
        .and_then(|entries| entries.get(index as usize)))
}

fn entry_mut<'a>(
    frame: &'a mut Frame,
    memory: &[u8],
    c: u32,
    n: u32,
    f: u32,
    m: u32,
    index: u32,
) -> Result<&'a mut Value, Error> {
    field_mut(frame, memory, c, n, f, m)?
        .as_array_mut()
        .and_then(|entries| entries.get_mut(index as usize))
        .ok_or_else(|| host_error("The component field has no entry at this index."))
}

fn write_text(slot: &mut Value, text: &str, sound: bool) -> Result<(), Error> {
    match slot {
        _ if sound && text.is_empty() => *slot = Value::Null,
        Value::String(current) => {
            current.clear();
            current.push_str(text);
        }
        Value::Null if sound => *slot = Value::String(text.to_owned()),
        _ => return Err(host_error("The component field is not text.")),
    }
    Ok(())
}

fn field_names(memory: &[u8], c: u32, n: u32, f: u32, m: u32) -> Result<(&str, &str), Error> {
    Ok((
        guest_text(memory, c, n, COMPONENT_NAME_BYTES)?,
        guest_text(memory, f, m, COMPONENT_NAME_BYTES)?,
    ))
}

fn id_part(id: Option<Uuid>, half: i32) -> u64 {
    let id = id.map_or(0, |id| id.as_u128());
    if half == 0 {
        id as u64
    } else {
        (id >> 64) as u64
    }
}

fn event(frame: &Frame, index: u32) -> Result<Event, Error> {
    frame
        .events
        .get(index as usize)
        .copied()
        .ok_or_else(|| host_error("Event index exceeds the current callback's event list."))
}

fn register_imports(linker: &mut Linker<Host>) -> Result<(), Error> {
    let module = IMPORT_MODULE;
    register_gameplay_imports(linker)?;
    register_user_event_imports(linker)?;
    linker.func_wrap(
        module,
        "move_by",
        |mut c: Caller<Host>, x: f32, y: f32, z: f32| {
            let v = [x, y, z];
            if c.data().frame.entity.is_nil() {
                return Err(host_error(
                    "move_by needs an entity; pass one to set_position.",
                ));
            }
            c.data_mut().command(ScriptCommand::Move(v), &v)
        },
    )?;
    linker.func_wrap(
        module,
        "set_velocity",
        |mut c: Caller<Host>, x: f32, y: f32| {
            let v = [x, y];
            if c.data().frame.entity.is_nil() {
                return Err(host_error("set_velocity needs an entity."));
            }
            c.data_mut().command(ScriptCommand::Velocity(v), &v)
        },
    )?;
    linker.func_wrap(
        module,
        "action",
        |mut c: Caller<Host>, ptr: u32, len: u32| -> Result<i32, Error> {
            let (mem, host) = parts(&mut c)?;
            let name = guest_text(mem, ptr, len, 256)?;
            Ok(i32::from(
                host.frame
                    .actions
                    .iter()
                    .any(|(key, on)| key == name && *on),
            ))
        },
    )?;
    linker.func_wrap(
        module,
        "state",
        |c: Caller<Host>, slot: u32| -> Result<f64, Error> {
            c.data()
                .state
                .get(slot as usize)
                .copied()
                .ok_or_else(|| host_error("Script state slots range from 0 to 31."))
        },
    )?;
    linker.func_wrap(
        module,
        "set_state",
        |mut c: Caller<Host>, slot: u32, v: f64| -> Result<(), Error> {
            if !v.is_finite() {
                return Err(host_error("Script state must be finite."));
            }
            *c.data_mut()
                .state
                .get_mut(slot as usize)
                .ok_or_else(|| host_error("Script state slots range from 0 to 31."))? = v;
            Ok(())
        },
    )?;
    linker.func_wrap(
        module,
        "entity_part",
        |c: Caller<Host>, kind: i32, half: i32| {
            let frame = &c.data().frame;
            id_part(
                match kind {
                    0 => Some(frame.entity),
                    1 => frame.clicked_button,
                    2 => frame.found,
                    _ => None,
                },
                half,
            )
        },
    )?;
    linker.func_wrap(module, "event_count", |c: Caller<Host>| {
        c.data().frame.events.len() as u32
    })?;
    linker.func_wrap(
        module,
        "event_kind",
        |c: Caller<Host>, index: u32| -> Result<i32, Error> {
            Ok(match event(&c.data().frame, index)? {
                Event::ActionChanged { pressed, .. } => i32::from(pressed),
                Event::GoalReached { .. } => 2,
                Event::AchievementUnlocked { .. } => 3,
                Event::PressurePlateEntered { .. } => 4,
                Event::PressurePlateExited { .. } => 5,
                Event::DoorOpened { .. } => 6,
                Event::DoorClosed { .. } => 7,
                Event::Sensor { entered: true, .. } => 8,
                Event::Sensor { entered: false, .. } => 9,
                Event::Signal { .. } => 10,
                Event::Spawned { .. } => 11,
                Event::Despawned { .. } => 12,
                Event::Collision { entered: true, .. } => 13,
                Event::Collision { entered: false, .. } => 14,
                Event::User { .. } => 15,
                Event::SpawnRejected { .. } => 16,
            })
        },
    )?;
    linker.func_wrap(
        module,
        "event_part",
        |c: Caller<Host>, index: u32, kind: i32, half: i32| -> Result<u64, Error> {
            let id = match event(&c.data().frame, index)? {
                Event::GoalReached { player, .. } if kind == 0 => Some(player),
                Event::GoalReached { goal, .. } if kind == 1 => Some(goal),
                Event::AchievementUnlocked { goal } if kind == 1 => Some(goal),
                Event::PressurePlateEntered { plate, player }
                | Event::PressurePlateExited { plate, player } => match kind {
                    0 => Some(player),
                    2 => Some(plate),
                    _ => None,
                },
                Event::DoorOpened { door } | Event::DoorClosed { door } if kind == 3 => Some(door),
                Event::Sensor { sensor, .. } if kind == 4 => Some(sensor),
                Event::Sensor { entity, .. } if kind == 5 => Some(entity),
                Event::Spawned { entity, .. } | Event::Despawned { entity } if kind == 6 => Some(entity),
                Event::Spawned { prototype, .. } if kind == 7 => Some(prototype),
                Event::Collision { entities, .. } if kind == 8 => Some(entities[0]),
                Event::Collision { entities, .. } if kind == 9 => Some(entities[1]),
                Event::SpawnRejected { prefab, .. } if kind == 10 => Some(prefab),
                _ => None,
            };
            Ok(id_part(id, half))
        },
    )?;
    linker.func_wrap(
        module,
        "event_action",
        |mut c: Caller<Host>, index: u32, p: u32, n: u32| -> Result<i32, Error> {
            let (mem, host) = parts(&mut c)?;
            let name = guest_text(mem, p, n, 256)?;
            let Event::ActionChanged { action, pressed } = event(&host.frame, index)? else {
                return Ok(-1);
            };
            let expected = match action {
                Action::Left => "left",
                Action::Right => "right",
                Action::Up => "up",
                Action::Down => "down",
                Action::Jump => "jump",
                Action::Dash => "dash",
                Action::Custom(i) => host
                    .frame
                    .actions
                    .get(i)
                    .map_or("", |(key, _)| key.as_str()),
            };
            Ok(if name == expected {
                i32::from(pressed)
            } else {
                -1
            })
        },
    )?;
    linker.func_wrap(
        module,
        "has_component",
        |mut caller: Caller<Host>, p: u32, n: u32| -> Result<i32, Error> {
            let (mem, host) = parts(&mut caller)?;
            let name = guest_text(mem, p, n, COMPONENT_NAME_BYTES)?;
            Ok(i32::from(host.frame.components.contains_key(name)))
        },
    )?;
    for (import, attach) in [("add_component", true), ("remove_component", false)] {
        linker.func_wrap(
            module,
            import,
            move |mut caller: Caller<Host>, p: u32, n: u32| -> Result<(), Error> {
                let (mem, host) = parts(&mut caller)?;
                if host.role != Callback::System {
                    return Err(host_error(
                        "Only system callbacks may change component membership.",
                    ));
                }
                if host.frame.entity.is_nil() {
                    return Err(host_error("Component writes need a matched entity."));
                }
                let name = guest_text(mem, p, n, COMPONENT_NAME_BYTES)?;
                let frame = &mut host.frame;
                let defaults = frame
                    .component_defaults
                    .get(name)
                    .ok_or_else(|| host_error(format!("Unknown component: {name}")))?;
                if attach {
                    if !frame.components.contains_key(name) {
                        let (name, fields) = match frame.component_spares.take(name) {
                            Some((name, mut fields)) => {
                                crate::runtime::reset_fields(&mut fields, defaults);
                                (name, fields)
                            }
                            None => (name.to_owned(), defaults.clone()),
                        };
                        frame.components.insert(name, fields);
                    }
                } else if let Some(entry) = frame.components.remove_entry(name) {
                    frame.component_spares.park(entry);
                }
                Ok(())
            },
        )?;
    }
    linker.func_wrap(
        module,
        "number",
        |mut caller: Caller<Host>, c: u32, n: u32, f: u32, m: u32| -> Result<f64, Error> {
            let (mem, host) = parts(&mut caller)?;
            Ok(field(&host.frame, mem, c, n, f, m)?
                .and_then(Value::as_f64)
                .unwrap_or(f64::NAN))
        },
    )?;
    linker.func_wrap(
        module,
        "set_number",
        |mut caller: Caller<Host>, c: u32, n: u32, f: u32, m: u32, v: f64| -> Result<(), Error> {
            if !v.is_finite() || v.abs() > 1_000_000_000. {
                return Err(host_error(
                    "Component numbers must be finite and within ±1000000000.",
                ));
            }
            let (mem, host) = parts(&mut caller)?;
            let slot = field_mut(&mut host.frame, mem, c, n, f, m)?;
            if !slot.is_number() {
                return Err(host_error("The component field is not numeric."));
            }
            *slot = Value::from(v);
            Ok(())
        },
    )?;
    linker.func_wrap(
        module,
        "boolean",
        |mut caller: Caller<Host>, c: u32, n: u32, f: u32, m: u32| -> Result<i32, Error> {
            let (mem, host) = parts(&mut caller)?;
            Ok(field(&host.frame, mem, c, n, f, m)?
                .and_then(Value::as_bool)
                .map_or(-1, i32::from))
        },
    )?;
    linker.func_wrap(
        module,
        "set_boolean",
        |mut caller: Caller<Host>, c: u32, n: u32, f: u32, m: u32, v: i32| -> Result<(), Error> {
            let (mem, host) = parts(&mut caller)?;
            let slot = field_mut(&mut host.frame, mem, c, n, f, m)?;
            if !slot.is_boolean() || !(0..=1).contains(&v) {
                return Err(host_error("Invalid boolean component field or value."));
            }
            *slot = Value::Bool(v != 0);
            Ok(())
        },
    )?;
    linker.func_wrap(
        module,
        "read_text",
        |mut caller: Caller<Host>,
         c: u32,
         n: u32,
         f: u32,
         m: u32,
         p: u32,
         cap: u32|
         -> Result<i32, Error> {
            let (mem, host) = parts(&mut caller)?;
            let Some(text) = field(&host.frame, mem, c, n, f, m)?.and_then(Value::as_str) else {
                return Ok(-1);
            };
            if text.len() > cap as usize {
                return Err(host_error("Guest text buffer is too small."));
            }
            let start = p as usize;
            let out = mem
                .get_mut(start..start.saturating_add(text.len()))
                .filter(|b| b.len() == text.len())
                .ok_or_else(|| host_error("Guest text buffer exceeds memory."))?;
            out.copy_from_slice(text.as_bytes());
            Ok(text.len() as i32)
        },
    )?;
    linker.func_wrap(
        module,
        "set_text",
        |mut caller: Caller<Host>,
         c: u32,
         n: u32,
         f: u32,
         m: u32,
         p: u32,
         len: u32|
         -> Result<(), Error> {
            let (mem, host) = parts(&mut caller)?;
            let text = guest_text(mem, p, len, 4096)?;
            let sound = matches!(
                slot_kind(&host.frame, mem, c, n, f, m, -1)?,
                Some(FieldType::Asset(AssetKind::Sound))
            );
            write_text(field_mut(&mut host.frame, mem, c, n, f, m)?, text, sound)
        },
    )?;
    register_structured_component_imports(linker, module)
}

fn register_structured_component_imports(
    linker: &mut Linker<Host>,
    module: &'static str,
) -> Result<(), Error> {
    linker.func_wrap(
        module,
        "len",
        |mut caller: Caller<Host>, c: u32, n: u32, f: u32, m: u32| -> Result<i32, Error> {
            let (mem, host) = parts(&mut caller)?;
            Ok(field(&host.frame, mem, c, n, f, m)?
                .and_then(Value::as_array)
                .map_or(-1, |entries| entries.len() as i32))
        },
    )?;
    linker.func_wrap(
        module,
        "set_len",
        |mut caller: Caller<Host>, c: u32, n: u32, f: u32, m: u32, len: u32| -> Result<(), Error> {
            let (mem, host) = parts(&mut caller)?;
            let frame = &mut host.frame;
            let (component, field) = field_names(mem, c, n, f, m)?;
            let Some(FieldType::List { item, max }) = frame
                .component_definitions
                .get(component)
                .and_then(|definition| definition.fields.get(field))
                .map(|definition| &definition.kind)
            else {
                return Err(host_error("The component field is not a list."));
            };
            if len > u32::from(*max) {
                return Err(host_error(
                    "The component list would exceed its maximum length.",
                ));
            }
            let slot = component_slot_mut(frame.entity, &mut frame.components, component, field)?;
            let Value::Array(entries) = slot else {
                return Err(host_error("The component field is not a list."));
            };
            item.resize_list_entries(entries, len as usize);
            Ok(())
        },
    )?;
    linker.func_wrap(
        module,
        "number_at",
        |mut caller: Caller<Host>, c: u32, n: u32, f: u32, m: u32, i: u32| -> Result<f64, Error> {
            let (mem, host) = parts(&mut caller)?;
            Ok(entry(&host.frame, mem, c, n, f, m, i)?
                .and_then(Value::as_f64)
                .unwrap_or(f64::NAN))
        },
    )?;
    linker.func_wrap(
        module,
        "set_number_at",
        |mut caller: Caller<Host>,
         c: u32,
         n: u32,
         f: u32,
         m: u32,
         i: u32,
         v: f64|
         -> Result<(), Error> {
            if !v.is_finite() || v.abs() > 1_000_000_000. {
                return Err(host_error(
                    "Component numbers must be finite and within ±1000000000.",
                ));
            }
            let (mem, host) = parts(&mut caller)?;
            let slot = entry_mut(&mut host.frame, mem, c, n, f, m, i)?;
            if !slot.is_number() {
                return Err(host_error("The component entry is not numeric."));
            }
            *slot = Value::from(v);
            Ok(())
        },
    )?;
    linker.func_wrap(
        module,
        "boolean_at",
        |mut caller: Caller<Host>, c: u32, n: u32, f: u32, m: u32, i: u32| -> Result<i32, Error> {
            let (mem, host) = parts(&mut caller)?;
            Ok(entry(&host.frame, mem, c, n, f, m, i)?
                .and_then(Value::as_bool)
                .map_or(-1, i32::from))
        },
    )?;
    linker.func_wrap(
        module,
        "set_boolean_at",
        |mut caller: Caller<Host>,
         c: u32,
         n: u32,
         f: u32,
         m: u32,
         i: u32,
         v: i32|
         -> Result<(), Error> {
            let (mem, host) = parts(&mut caller)?;
            let slot = entry_mut(&mut host.frame, mem, c, n, f, m, i)?;
            if !slot.is_boolean() || !(0..=1).contains(&v) {
                return Err(host_error("Invalid boolean component entry or value."));
            }
            *slot = Value::Bool(v != 0);
            Ok(())
        },
    )?;
    linker.func_wrap(
        module,
        "read_text_at",
        |mut caller: Caller<Host>,
         c: u32,
         n: u32,
         f: u32,
         m: u32,
         i: u32,
         p: u32,
         cap: u32|
         -> Result<i32, Error> {
            let (mem, host) = parts(&mut caller)?;
            let Some(text) = entry(&host.frame, mem, c, n, f, m, i)?.and_then(Value::as_str) else {
                return Ok(-1);
            };
            if text.len() > cap as usize {
                return Err(host_error("Guest text buffer is too small."));
            }
            let start = p as usize;
            let out = mem
                .get_mut(start..start.saturating_add(text.len()))
                .filter(|b| b.len() == text.len())
                .ok_or_else(|| host_error("Guest text buffer exceeds memory."))?;
            out.copy_from_slice(text.as_bytes());
            Ok(text.len() as i32)
        },
    )?;
    linker.func_wrap(
        module,
        "set_text_at",
        |mut caller: Caller<Host>,
         c: u32,
         n: u32,
         f: u32,
         m: u32,
         i: u32,
         p: u32,
         len: u32|
         -> Result<(), Error> {
            let (mem, host) = parts(&mut caller)?;
            let text = guest_text(mem, p, len, 4096)?;
            let sound = matches!(
                slot_kind(&host.frame, mem, c, n, f, m, i64::from(i))?,
                Some(FieldType::Asset(AssetKind::Sound))
            );
            write_text(entry_mut(&mut host.frame, mem, c, n, f, m, i)?, text, sound)
        },
    )?;
    linker.func_wrap(
        module,
        "component_id_part",
        |mut caller: Caller<Host>,
         c: u32,
         n: u32,
         f: u32,
         m: u32,
         i: i32,
         half: i32|
         -> Result<u64, Error> {
            let (mem, host) = parts(&mut caller)?;
            let value = if i < 0 {
                field(&host.frame, mem, c, n, f, m)?
            } else {
                entry(&host.frame, mem, c, n, f, m, i as u32)?
            };
            Ok(id_part(
                value
                    .and_then(Value::as_str)
                    .and_then(|s| Uuid::parse_str(s).ok()),
                half,
            ))
        },
    )?;
    linker.func_wrap(
        module,
        "set_component_id",
        |mut caller: Caller<Host>,
         c: u32,
         n: u32,
         f: u32,
         m: u32,
         i: i32,
         lo: u64,
         hi: u64|
         -> Result<(), Error> {
            let (mem, host) = parts(&mut caller)?;
            let reference = matches!(
                slot_kind(&host.frame, mem, c, n, f, m, i64::from(i))?,
                Some(FieldType::Entity | FieldType::Asset(AssetKind::Texture))
            );
            if !reference {
                return Err(host_error(
                    "The component field does not hold an entity or asset ID.",
                ));
            }
            let slot = if i < 0 {
                field_mut(&mut host.frame, mem, c, n, f, m)?
            } else {
                entry_mut(&mut host.frame, mem, c, n, f, m, i as u32)?
            };
            let id = Uuid::from_u128(u128::from(lo) | u128::from(hi) << 64);
            if id.is_nil() {
                *slot = Value::Null;
            } else {
                let mut buffer = Uuid::encode_buffer();
                let text = id.hyphenated().encode_lower(&mut buffer);
                match slot {
                    Value::String(current) => {
                        current.clear();
                        current.push_str(text);
                    }
                    _ => *slot = Value::String(text.to_owned()),
                }
            }
            Ok(())
        },
    )?;
    Ok(())
}

/// Field `f..f+m` of the user event the callback is filling in.
fn staged_field<'a>(
    frame: &'a Frame,
    memory: &[u8],
    f: u32,
    m: u32,
) -> Result<(usize, &'a FieldType), Error> {
    let name = guest_text(memory, f, m, COMPONENT_NAME_BYTES)?;
    let event = frame
        .user_out
        .pending()
        .ok_or_else(|| host_error("Start a user event before setting its fields."))?;
    frame.user_schema.events[usize::from(event)]
        .1
        .iter()
        .enumerate()
        .find(|(_, field)| field.name == name)
        .map(|(index, field)| (index, &field.kind))
        .ok_or_else(|| host_error(format!("The user event has no field {name}.")))
}

fn field_type_error() -> Error {
    host_error("The value does not match the user event field's type.")
}

/// Entity a callback receives user events for; `None` for a system lifecycle callback,
/// which runs without a matched entity and receives every user event.
fn recipient(frame: &Frame) -> Option<Uuid> {
    Some(frame.entity).filter(|entity| !entity.is_nil())
}

/// Event `index` when it is a user event delivered to the callback's entity.
fn delivered_user_event(frame: &Frame, index: u32) -> Result<Option<Event>, Error> {
    let event = event(frame, index)?;
    Ok((matches!(event, Event::User { .. })
        && crate::runtime::events::delivers_to(&event, recipient(frame)))
    .then_some(event))
}

/// Slot and type of field `f..f+m` of event `index` when it is a delivered user event.
fn delivered_field<'a>(
    frame: &'a Frame,
    memory: &[u8],
    index: u32,
    f: u32,
    m: u32,
) -> Result<Option<(UserValue, &'a FieldType)>, Error> {
    let Some(event) = delivered_user_event(frame, index)? else {
        return Ok(None);
    };
    let name = guest_text(memory, f, m, COMPONENT_NAME_BYTES)?;
    Ok(frame
        .user_schema
        .field(&event, name)
        .and_then(|(slot, field)| Some((frame.user_in.value(&event, slot)?, &field.kind))))
}

fn checked_event_number(value: f64) -> Result<UserValue, Error> {
    if !value.is_finite() || value.abs() > 1_000_000_000. {
        return Err(host_error("User event numbers must be finite and within ±1000000000."));
    }
    Ok(UserValue::Number(value))
}

fn event_text_value(kind: &FieldType, text: &str) -> Result<Option<UserValue>, Error> {
    match kind {
        FieldType::Enum(options) => options.iter().position(|option| option == text)
            .map(|option| Some(UserValue::Option(option as u8)))
            .ok_or_else(|| host_error(format!("{text} is not an option of this enum field."))),
        FieldType::Asset(AssetKind::Sound) => {
            if !text.is_empty() {
                crate::validate_sound_path(text).map_err(host_error)?;
            }
            Ok(None)
        }
        FieldType::String => Ok(None),
        _ => Err(field_type_error()),
    }
}

fn event_text<'a>(payload: &'a UserPayloads, value: UserValue, kind: &'a FieldType) -> Option<&'a str> {
    match (value, kind) {
        (UserValue::Option(option), FieldType::Enum(options)) => {
            options.get(usize::from(option)).map(String::as_str)
        }
        (UserValue::Text { .. }, kind) => payload.text(value)
            .filter(|text| !text.is_empty() || !matches!(kind, FieldType::Asset(_))),
        _ => None,
    }
}

fn write_event_text(memory: &mut [u8], p: u32, cap: u32, text: Option<&str>) -> Result<i32, Error> {
    let Some(text) = text else {
        return Ok(-1);
    };
    if text.len() > cap as usize {
        return Err(host_error("Guest text buffer is too small."));
    }
    let start = p as usize;
    let out = memory.get_mut(start..start.saturating_add(text.len()))
        .filter(|b| b.len() == text.len())
        .ok_or_else(|| host_error("Guest text buffer exceeds memory."))?;
    out.copy_from_slice(text.as_bytes());
    Ok(text.len() as i32)
}

fn register_user_event_imports(linker: &mut Linker<Host>) -> Result<(), Error> {
    let module = IMPORT_MODULE;
    let id = |low: u64, high: u64| Uuid::from_u128(u128::from(low) | u128::from(high) << 64);
    linker.func_wrap(
        module,
        "user_event_begin",
        move |mut caller: Caller<Host>, p: u32, n: u32, lo: u64, hi: u64| -> Result<i32, Error> {
            let (mem, host) = parts(&mut caller)?;
            let name = guest_text(mem, p, n, COMPONENT_NAME_BYTES)?;
            let event = *host
                .frame
                .user_schema
                .names
                .get(name)
                .ok_or_else(|| host_error(format!("Unknown user event: {name}")))?;
            let target = Some(id(lo, hi)).filter(|target| !target.is_nil());
            let frame = &mut host.frame;
            frame
                .user_out
                .begin(&frame.user_schema, event, target)
                .map_err(host_error)?;
            Ok(1)
        },
    )?;
    linker.func_wrap(
        module,
        "user_event_number",
        |mut caller: Caller<Host>, f: u32, m: u32, v: f64| -> Result<(), Error> {
            let (mem, host) = parts(&mut caller)?;
            let (index, kind) = staged_field(&host.frame, mem, f, m)?;
            if !matches!(kind, FieldType::Number) {
                return Err(field_type_error());
            }
            host.frame.user_out.stage(index, checked_event_number(v)?);
            Ok(())
        },
    )?;
    linker.func_wrap(
        module,
        "user_event_boolean",
        |mut caller: Caller<Host>, f: u32, m: u32, v: i32| -> Result<(), Error> {
            let (mem, host) = parts(&mut caller)?;
            let (index, kind) = staged_field(&host.frame, mem, f, m)?;
            if !matches!(kind, FieldType::Boolean) || !(0..=1).contains(&v) {
                return Err(field_type_error());
            }
            host.frame.user_out.stage(index, UserValue::Boolean(v != 0));
            Ok(())
        },
    )?;
    linker.func_wrap(
        module,
        "user_event_vec2",
        |mut caller: Caller<Host>, f: u32, m: u32, x: f64, y: f64| -> Result<(), Error> {
            let (mem, host) = parts(&mut caller)?;
            let (index, kind) = staged_field(&host.frame, mem, f, m)?;
            if !matches!(kind, FieldType::Vec2) {
                return Err(field_type_error());
            }
            if [x, y]
                .iter()
                .any(|v| !v.is_finite() || v.abs() > 1_000_000_000.)
            {
                return Err(host_error(
                    "User event vectors must be finite and within ±1000000000.",
                ));
            }
            host.frame.user_out.stage(index, UserValue::Vec2([x, y]));
            Ok(())
        },
    )?;
    linker.func_wrap(
        module,
        "user_event_color",
        |mut caller: Caller<Host>,
         f: u32,
         m: u32,
         r: f32,
         g: f32,
         b: f32,
         a: f32|
         -> Result<(), Error> {
            let (mem, host) = parts(&mut caller)?;
            let (index, kind) = staged_field(&host.frame, mem, f, m)?;
            if !matches!(kind, FieldType::Color) {
                return Err(field_type_error());
            }
            let color = [r, g, b, a];
            if !color.iter().all(|c| (0.0..=1.).contains(c)) {
                return Err(host_error(
                    "User event colors hold four channels between 0 and 1.",
                ));
            }
            host.frame.user_out.stage(index, UserValue::Color(color));
            Ok(())
        },
    )?;
    linker.func_wrap(
        module,
        "user_event_id",
        move |mut caller: Caller<Host>, f: u32, m: u32, lo: u64, hi: u64| -> Result<(), Error> {
            let (mem, host) = parts(&mut caller)?;
            let (index, kind) = staged_field(&host.frame, mem, f, m)?;
            if !matches!(
                kind,
                FieldType::Entity | FieldType::Asset(AssetKind::Texture)
            ) {
                return Err(field_type_error());
            }
            host.frame.user_out.stage(index, UserValue::Id(id(lo, hi)));
            Ok(())
        },
    )?;
    linker.func_wrap(
        module,
        "user_event_text",
        |mut caller: Caller<Host>, f: u32, m: u32, p: u32, len: u32| -> Result<(), Error> {
            let (mem, host) = parts(&mut caller)?;
            let text = guest_text(mem, p, len, crate::MAX_EVENT_TEXT_BYTES)?;
            let (index, kind) = staged_field(&host.frame, mem, f, m)?;
            match event_text_value(kind, text)? {
                Some(value) => host.frame.user_out.stage(index, value),
                None => host.frame.user_out.stage_text(index, text),
            }
            Ok(())
        },
    )?;
    linker.func_wrap(
        module,
        "user_event_send",
        |mut caller: Caller<Host>| -> Result<i32, Error> {
            let frame = &mut caller.data_mut().frame;
            let entity = frame.entity;
            Ok(i32::from(frame.user_out.send(entity).map_err(host_error)?))
        },
    )?;
    linker.func_wrap(
        module,
        "event_user_is",
        |mut caller: Caller<Host>, index: u32, p: u32, n: u32| -> Result<i32, Error> {
            let (mem, host) = parts(&mut caller)?;
            let name = guest_text(mem, p, n, COMPONENT_NAME_BYTES)?;
            let frame = &host.frame;
            let event = event(frame, index)?;
            let declared = frame.user_schema.names.get(name).copied();
            Ok(i32::from(
                matches!(event, Event::User { event, .. } if Some(event) == declared)
                    && crate::runtime::events::delivers_to(&event, recipient(frame)),
            ))
        },
    )?;
    linker.func_wrap(
        module,
        "event_user_number",
        |mut caller: Caller<Host>, index: u32, f: u32, m: u32| -> Result<f64, Error> {
            let (mem, host) = parts(&mut caller)?;
            Ok(match delivered_field(&host.frame, mem, index, f, m)? {
                Some((UserValue::Number(v), _)) => v,
                _ => f64::NAN,
            })
        },
    )?;
    linker.func_wrap(
        module,
        "event_user_boolean",
        |mut caller: Caller<Host>, index: u32, f: u32, m: u32| -> Result<i32, Error> {
            let (mem, host) = parts(&mut caller)?;
            Ok(match delivered_field(&host.frame, mem, index, f, m)? {
                Some((UserValue::Boolean(v), _)) => i32::from(v),
                _ => -1,
            })
        },
    )?;
    linker.func_wrap(
        module,
        "event_user_number_at",
        |mut caller: Caller<Host>,
         index: u32,
         f: u32,
         m: u32,
         kind: u32,
         k: u32|
         -> Result<f64, Error> {
            let (mem, host) = parts(&mut caller)?;
            let k = k as usize;
            // `kind` is the type the guest expects: 0 = vec2, 1 = color.
            let field = delivered_field(&host.frame, mem, index, f, m)?;
            Ok(match (field, kind) {
                (Some((UserValue::Vec2(v), _)), 0) => v.get(k).copied().unwrap_or(f64::NAN),
                (Some((UserValue::Color(c), _)), 1) => c.get(k).map_or(f64::NAN, |c| f64::from(*c)),
                _ => f64::NAN,
            })
        },
    )?;
    linker.func_wrap(
        module,
        "event_user_id_part",
        |mut caller: Caller<Host>,
         index: u32,
         f: u32,
         m: u32,
         kind: u32,
         half: i32|
         -> Result<u64, Error> {
            let (mem, host) = parts(&mut caller)?;
            // `kind` is the type the guest expects: 0 = entity, 1 = texture asset.
            let field = delivered_field(&host.frame, mem, index, f, m)?;
            Ok(match (field, kind) {
                (Some((UserValue::Id(id), FieldType::Entity)), 0)
                | (Some((UserValue::Id(id), FieldType::Asset(AssetKind::Texture))), 1) => {
                    id_part(Some(id), half)
                }
                _ => 0,
            })
        },
    )?;
    linker.func_wrap(
        module,
        "event_user_text",
        |mut caller: Caller<Host>,
         index: u32,
         f: u32,
         m: u32,
         p: u32,
         cap: u32|
         -> Result<i32, Error> {
            let (mem, host) = parts(&mut caller)?;
            let frame = &host.frame;
            let text = delivered_field(frame, mem, index, f, m)?
                .and_then(|(value, kind)| event_text(&frame.user_in, value, kind));
            write_event_text(mem, p, cap, text)
        },
    )?;
    linker.func_wrap(
        module,
        "event_user_party_part",
        |caller: Caller<Host>, index: u32, which: i32, half: i32| -> Result<u64, Error> {
            let party = match delivered_user_event(&caller.data().frame, index)? {
                Some(Event::User { sender, .. }) if which == 0 => Some(sender),
                Some(Event::User { target, .. }) if which == 1 => target,
                _ => None,
            };
            Ok(id_part(party, half))
        },
    )?;
    register_user_event_list_imports(linker)
}

fn staged_list_entry<'a>(frame: &'a Frame, mem: &[u8], f: u32, m: u32, index: u32)
    -> Result<(usize, &'a FieldType), Error>
{
    let (field, kind) = staged_field(frame, mem, f, m)?;
    let FieldType::List { item, .. } = kind else {
        return Err(field_type_error());
    };
    let slot = frame.user_out.list_slot(field, index)
        .ok_or_else(|| host_error("User event list index exceeds its current length."))?;
    Ok((slot, item))
}

fn delivered_list<'a>(frame: &'a Frame, mem: &[u8], event: u32, f: u32, m: u32)
    -> Result<Option<(&'a [UserValue], &'a FieldType)>, Error>
{
    let Some((value, FieldType::List { item, .. })) = delivered_field(frame, mem, event, f, m)? else {
        return Ok(None);
    };
    Ok(frame.user_in.list(value).map(|items| (items, item.as_ref())))
}

fn delivered_list_entry<'a>(frame: &'a Frame, mem: &[u8], event: u32, f: u32, m: u32, index: u32)
    -> Result<Option<(UserValue, &'a FieldType)>, Error>
{
    Ok(delivered_list(frame, mem, event, f, m)?
        .and_then(|(items, kind)| Some((*items.get(index as usize)?, kind))))
}

fn register_user_event_list_imports(linker: &mut Linker<Host>) -> Result<(), Error> {
    let module = IMPORT_MODULE;
    linker.func_wrap(module, "user_event_list_resize",
        |mut caller: Caller<Host>, f: u32, m: u32, len: u32| -> Result<(), Error> {
            let (mem, host) = parts(&mut caller)?;
            let frame = &mut host.frame;
            let (slot, kind) = staged_field(frame, mem, f, m)?;
            let FieldType::List { item, max } = kind else { return Err(field_type_error()); };
            if len > u32::from(*max) {
                return Err(host_error("User event list exceeds its declared maximum length."));
            }
            let fill = UserValue::empty_entry(item);
            frame.user_out.resize_list(slot, len as u16, fill);
            Ok(())
        },
    )?;
    linker.func_wrap(module, "user_event_list_set_number",
        |mut caller: Caller<Host>, f: u32, m: u32, index: u32, value: f64| -> Result<(), Error> {
            let (mem, host) = parts(&mut caller)?;
            let (slot, kind) = staged_list_entry(&host.frame, mem, f, m, index)?;
            if !matches!(kind, FieldType::Number) { return Err(field_type_error()); }
            host.frame.user_out.stage(slot, checked_event_number(value)?);
            Ok(())
        },
    )?;
    linker.func_wrap(module, "user_event_list_set_boolean",
        |mut caller: Caller<Host>, f: u32, m: u32, index: u32, value: i32| -> Result<(), Error> {
            let (mem, host) = parts(&mut caller)?;
            let (slot, kind) = staged_list_entry(&host.frame, mem, f, m, index)?;
            if !matches!(kind, FieldType::Boolean) || !(0..=1).contains(&value) {
                return Err(field_type_error());
            }
            host.frame.user_out.stage(slot, UserValue::Boolean(value != 0));
            Ok(())
        },
    )?;
    linker.func_wrap(module, "user_event_list_set_id",
        |mut caller: Caller<Host>, f: u32, m: u32, index: u32, kind: u32, lo: u64, hi: u64| -> Result<(), Error> {
            let (mem, host) = parts(&mut caller)?;
            let (slot, item) = staged_list_entry(&host.frame, mem, f, m, index)?;
            if !matches!((item, kind), (FieldType::Entity, 0) | (FieldType::Asset(AssetKind::Texture), 1)) {
                return Err(field_type_error());
            }
            host.frame.user_out.stage(slot, UserValue::Id(uuid(lo, hi)));
            Ok(())
        },
    )?;
    linker.func_wrap(module, "user_event_list_set_text",
        |mut caller: Caller<Host>, f: u32, m: u32, index: u32, p: u32, len: u32| -> Result<(), Error> {
            let (mem, host) = parts(&mut caller)?;
            let text = guest_text(mem, p, len, crate::MAX_EVENT_TEXT_BYTES)?;
            let (slot, kind) = staged_list_entry(&host.frame, mem, f, m, index)?;
            match event_text_value(kind, text)? {
                Some(value) => host.frame.user_out.stage(slot, value),
                None => host.frame.user_out.stage_text(slot, text),
            }
            Ok(())
        },
    )?;
    linker.func_wrap(module, "event_user_list_len",
        |mut caller: Caller<Host>, event: u32, f: u32, m: u32| -> Result<i32, Error> {
            let (mem, host) = parts(&mut caller)?;
            Ok(delivered_list(&host.frame, mem, event, f, m)?.map_or(-1, |(items, _)| items.len() as i32))
        },
    )?;
    linker.func_wrap(module, "event_user_list_number",
        |mut caller: Caller<Host>, event: u32, f: u32, m: u32, index: u32| -> Result<f64, Error> {
            let (mem, host) = parts(&mut caller)?;
            Ok(match delivered_list_entry(&host.frame, mem, event, f, m, index)? {
                Some((UserValue::Number(value), _)) => value,
                _ => f64::NAN,
            })
        },
    )?;
    linker.func_wrap(module, "event_user_list_boolean",
        |mut caller: Caller<Host>, event: u32, f: u32, m: u32, index: u32| -> Result<i32, Error> {
            let (mem, host) = parts(&mut caller)?;
            Ok(match delivered_list_entry(&host.frame, mem, event, f, m, index)? {
                Some((UserValue::Boolean(value), _)) => i32::from(value),
                _ => -1,
            })
        },
    )?;
    linker.func_wrap(module, "event_user_list_id_part",
        |mut caller: Caller<Host>, event: u32, f: u32, m: u32, index: u32, kind: u32, half: i32| -> Result<u64, Error> {
            let (mem, host) = parts(&mut caller)?;
            Ok(match (delivered_list_entry(&host.frame, mem, event, f, m, index)?, kind) {
                (Some((UserValue::Id(id), FieldType::Entity)), 0)
                | (Some((UserValue::Id(id), FieldType::Asset(AssetKind::Texture))), 1) => id_part(Some(id), half),
                _ => 0,
            })
        },
    )?;
    linker.func_wrap(module, "event_user_list_text",
        |mut caller: Caller<Host>, event: u32, f: u32, m: u32, index: u32, p: u32, cap: u32| -> Result<i32, Error> {
            let (mem, host) = parts(&mut caller)?;
            let text = delivered_list_entry(&host.frame, mem, event, f, m, index)?
                .and_then(|(value, kind)| event_text(&host.frame.user_in, value, kind));
            write_event_text(mem, p, cap, text)
        },
    )?;
    Ok(())
}

fn uuid(low: u64, high: u64) -> Uuid {
    Uuid::from_u128(u128::from(low) | u128::from(high) << 64)
}

fn script_scene(frame: &Frame) -> Result<&ScriptScene, Error> {
    frame
        .scene
        .as_deref()
        .ok_or_else(|| host_error("mir_v2 calls need a running scene."))
}

/// Handle of entity `low/high` in this scene; 0 names the entity the callback processes.
fn resolve(frame: &Frame, low: u64, high: u64) -> Option<EntityId> {
    let id = match uuid(low, high) {
        id if id.is_nil() => frame.entity,
        id => id,
    };
    frame
        .scene
        .as_deref()?
        .index
        .get(&id)
        .copied()
        .or_else(|| frame.lent.spawner.as_deref()?.live_handle(id))
}

/// ID of the entity in storage slot `slot`: authored, or a live spawned entity.
fn slot_id(frame: &Frame, slot: usize) -> Option<Uuid> {
    let id = frame.scene.as_deref()?.slots.get(slot)?.id;
    if !id.is_nil() {
        return Some(id);
    }
    frame.lent.spawner.as_deref()?.live_id(slot)
}

fn target(frame: &Frame, low: u64, high: u64) -> Result<EntityId, Error> {
    script_scene(frame)?;
    resolve(frame, low, high).ok_or_else(|| {
        let id = uuid(low, high);
        if id.is_nil() {
            host_error("This callback has no entity of its own; pass an entity ID.")
        } else {
            host_error(format!("Entity {id} is not in this scene."))
        }
    })
}

fn check_transform(values: &[f32], max: f32) -> Result<(), Error> {
    if values.iter().all(|v| v.is_finite() && v.abs() <= max) {
        Ok(())
    } else {
        Err(host_error(format!(
            "Transform values must be finite and within ±{max}."
        )))
    }
}

/// Component and field indices, in the project's name order, and the field's type.
fn schema_field<'a>(
    scene: &'a ScriptScene,
    component: &str,
    field: &str,
) -> Option<(u16, u16, &'a FieldType)> {
    let (c, (_, definition)) = scene
        .definitions
        .iter()
        .enumerate()
        .find(|(_, (name, _))| name.as_str() == component)?;
    let (f, (_, spec)) = definition
        .fields
        .iter()
        .enumerate()
        .find(|(_, (name, _))| name.as_str() == field)?;
    Some((c as u16, f as u16, &spec.kind))
}

/// Entity, component and field names of a cross-entity field call.
fn foreign_field(memory: &[u8], c: u32, n: u32, f: u32, m: u32) -> Result<(&str, &str), Error> {
    field_names(memory, c, n, f, m)
}

fn number_value(value: f64) -> Result<f64, Error> {
    if value.is_finite() && value.abs() <= 1_000_000_000. {
        Ok(value)
    } else {
        Err(host_error(
            "Component numbers must be finite and within ±1000000000.",
        ))
    }
}

/// Queue a write of `value` into field `f..f+m` of component `c..c+n` on another entity.
#[allow(clippy::too_many_arguments)]
fn queue_field(
    caller: &mut Caller<'_, Host>,
    low: u64,
    high: u64,
    c: u32,
    n: u32,
    f: u32,
    m: u32,
    value: FieldValue,
) -> Result<(), Error> {
    let (memory, host) = parts(caller)?;
    let (component, field) = foreign_field(memory, c, n, f, m)?;
    let entity = target(&host.frame, low, high)?;
    let scene = script_scene(&host.frame)?;
    let (component, field, kind) = schema_field(scene, component, field)
        .ok_or_else(|| host_error(format!("Unknown component field: {component}.{field}")))?;
    let matches = matches!(
        (kind, value),
        (FieldType::Number, FieldValue::Number(_))
            | (FieldType::Boolean, FieldValue::Boolean(_))
            | (FieldType::Vec2, FieldValue::Vec2(_))
            | (FieldType::Color, FieldValue::Color(_))
    );
    if !matches {
        return Err(host_error(
            "The value does not match the component field's type.",
        ));
    }
    host.push(ScriptCommand::SetField {
        entity,
        component,
        field,
        value,
    })
}

/// Number at `index` (or the whole number for `index < 0`) of another entity's field.
#[allow(clippy::too_many_arguments)]
fn read_field(
    caller: &mut Caller<'_, Host>,
    low: u64,
    high: u64,
    c: u32,
    n: u32,
    f: u32,
    m: u32,
    kind: FieldType,
    index: i32,
) -> Result<f64, Error> {
    let (memory, host) = parts(caller)?;
    let (component, field) = foreign_field(memory, c, n, f, m)?;
    let frame = &host.frame;
    let Some(entity) = resolve(frame, low, high) else {
        return Ok(f64::NAN);
    };
    let scene = script_scene(frame)?;
    match schema_field(scene, component, field) {
        Some((_, _, declared)) if *declared == kind => {}
        _ => return Ok(f64::NAN),
    }
    let store = &frame.lent.store;
    Ok(match kind {
        FieldType::Number => store.number(entity, component, field),
        FieldType::Boolean => store.boolean(entity, component, field).map(f64::from),
        _ => store
            .json(entity, component, field)
            .and_then(Value::as_array)
            .and_then(|items| items.get(usize::try_from(index).ok()?))
            .and_then(Value::as_f64),
    }
    .unwrap_or(f64::NAN))
}

fn register_v2_imports(linker: &mut Linker<Host>) -> Result<(), Error> {
    input::register(linker)?;
    register_v2_spawn_imports(linker)?;
    register_v2_transform_imports(linker)?;
    register_v2_physics_imports(linker)?;
    register_physics_queries(linker)?;
    register_v2_entity_imports(linker)?;
    component_fields::register(linker)?;
    register_v2_time_imports(linker)?;
    register_v2_timer_imports(linker)?;
    register_v2_tween_imports(linker)?;
    register_v2_presentation_imports(linker)?;
    register_v2_sound_imports(linker)?;
    register_v2_scene_imports(linker)
}

fn register_v2_scene_imports(linker: &mut Linker<Host>) -> Result<(), Error> {
    let module = IMPORT_MODULE_V2;
    linker.func_wrap(
        module,
        "scene_load",
        |mut c: Caller<Host>, low: u64, high: u64| -> Result<i64, Error> {
            let host = c.data_mut();
            script_scene(&host.frame)?;
            if host.frame.scene_change_pending {
                return Ok(-1);
            }
            let scene = uuid(low, high);
            let Some(spawner) = host.frame.lent.spawner.as_deref_mut() else {
                // A base without a spawner declares no additive scene; the world reports the
                // first refusal at its next tick boundary, as the spawner's.
                host.frame.scene_refused.get_or_insert(scene);
                return Ok(-1);
            };
            Ok(spawner.request_load(scene).unwrap_or(-1))
        },
    )?;
    linker.func_wrap(
        module,
        "scene_unload",
        |mut c: Caller<Host>, handle: i64| -> Result<i32, Error> {
            let host = c.data_mut();
            script_scene(&host.frame)?;
            Ok(host
                .frame
                .lent
                .spawner
                .as_deref_mut()
                .is_some_and(|spawner| spawner.request_unload(handle)) as i32)
        },
    )?;
    linker.func_wrap(
        module,
        "scene_loaded",
        |c: Caller<Host>, low: u64, high: u64| -> Result<i64, Error> {
            let host = c.data();
            script_scene(&host.frame)?;
            let scene = uuid(low, high);
            Ok(host
                .frame
                .lent
                .spawner
                .as_deref()
                .and_then(|spawner| spawner.loaded_handle(scene))
                .unwrap_or(-1))
        },
    )?;
    linker.func_wrap(module, "game_paused", |c: Caller<Host>| -> i32 {
        c.data().frame.game_paused as i32
    })?;
    linker.func_wrap(
        module,
        "set_game_paused",
        |mut c: Caller<Host>, paused: i32| -> Result<i32, Error> {
            c.data_mut().push(ScriptCommand::SetPaused(paused != 0))?;
            Ok(1)
        },
    )?;
    linker.func_wrap(
        module,
        "entity_persistent",
        |c: Caller<Host>, low: u64, high: u64| -> Result<i32, Error> {
            let host = c.data();
            let id = match uuid(low, high) {
                id if id.is_nil() => host.frame.entity,
                id => id,
            };
            Ok(script_scene(&host.frame)?
                .persistent
                .binary_search(&id)
                .is_ok() as i32)
        },
    )?;
    Ok(())
}

fn register_v2_spawn_imports(linker: &mut Linker<Host>) -> Result<(), Error> {
    let module = IMPORT_MODULE_V2;
    linker.func_wrap(
        module,
        "prefab",
        |mut caller: Caller<Host>, p: u32, n: u32, half: i32| -> Result<u64, Error> {
            let (memory, host) = parts(&mut caller)?;
            let name = guest_text(memory, p, n, crate::prefab::MAX_PREFAB_NAME_CHARS * 4)?;
            let id = host
                .frame
                .lent
                .spawner
                .as_deref()
                .and_then(|s| s.by_name(name));
            Ok(id_part(id, half))
        },
    )?;
    linker.func_wrap(
        module,
        "spawn",
        |mut c: Caller<Host>,
         low: u64,
         high: u64,
         x: f32,
         y: f32,
         rotation: f32,
         vx: f32,
         vy: f32|
         -> Result<i32, Error> {
            let host = c.data_mut();
            let prefabs = &script_scene(&host.frame)?.prefabs;
            // Both velocity components NaN: the prefab's initial velocity.
            let velocity = (!(vx.is_nan() && vy.is_nan())).then_some([vx, vy]);
            if ![x, y].iter().all(|v| v.is_finite() && v.abs() <= 100_000.)
                || velocity.is_some_and(|v| !v.iter().all(|v| v.is_finite() && v.abs() <= 1000.))
                || !rotation.is_finite()
                || rotation.abs() > 1000.
            {
                return Err(host_error(
                    "Spawn position must be within ±100000, velocity within ±1000 and rotation within ±1000 radians.",
                ));
            }
            let prefab = uuid(low, high);
            let known = prefabs.binary_search(&prefab).is_ok();
            host.push(ScriptCommand::Reserved)?;
            let frame = &mut host.frame;
            let lent = &mut frame.lent;
            use crate::runtime::events::SpawnRejection;
            let refused = if known {
                SpawnRejection::NotSpawnable
            } else {
                SpawnRejection::UnknownPrefab
            };
            let result = match lent.spawner.as_deref_mut() {
                Some(spawner) => match spawner.prefab_index(prefab) {
                    Some(index) => {
                        spawner.reserve(index, [x, y], rotation, velocity, &mut lent.next_id)
                    }
                    None => Err(refused),
                },
                None => Err(refused),
            };
            match result {
                Ok(_) => Ok(1),
                Err(reason) => {
                    if let Some(spawner) = lent.spawner.as_deref_mut() {
                        spawner.last_reserved = None;
                    }
                    if frame.spawn_rejected.len() < frame.spawn_rejected.capacity() {
                        frame.spawn_rejected.push((prefab, reason));
                    }
                    Ok(0)
                }
            }
        },
    )?;
    linker.func_wrap(module, "spawned", |c: Caller<Host>, half: i32| -> u64 {
        let id = c
            .data()
            .frame
            .lent
            .spawner
            .as_deref()
            .and_then(|s| s.last_reserved);
        id_part(id, half)
    })?;
    linker.func_wrap(
        module,
        "despawn",
        |mut c: Caller<Host>, low: u64, high: u64| -> Result<i32, Error> {
            let host = c.data_mut();
            let entity = match uuid(low, high) {
                id if id.is_nil() => host.frame.entity,
                id => id,
            };
            script_scene(&host.frame)?;
            let spawned = host
                .frame
                .lent
                .spawner
                .as_deref()
                .is_some_and(|spawner| spawner.find(entity).is_some());
            if !spawned {
                return Ok(0);
            }
            host.push(ScriptCommand::Gameplay(crate::gameplay::Command::Despawn {
                entity,
            }))?;
            Ok(1)
        },
    )?;
    linker.func_wrap(
        module,
        "set_parent",
        |mut c: Caller<Host>,
         low: u64,
         high: u64,
         parent_low: u64,
         parent_high: u64|
         -> Result<(), Error> {
            let host = c.data_mut();
            let entity = match uuid(low, high) {
                id if id.is_nil() => host.frame.entity,
                id => id,
            };
            let parent = Some(uuid(parent_low, parent_high)).filter(|id| !id.is_nil());
            host.push(ScriptCommand::Gameplay(
                crate::gameplay::Command::SetParent { entity, parent },
            ))
        },
    )?;
    linker.func_wrap(
        module,
        "parent",
        |c: Caller<Host>, low: u64, high: u64, half: i32| -> u64 {
            let frame = &c.data().frame;
            let id = resolve(frame, low, high)
                .and_then(|entity| frame.lent.parents.get(entity))
                .and_then(|parent| slot_id(frame, parent.slot()));
            id_part(id, half)
        },
    )?;
    linker.func_wrap(
        module,
        "event_spawn_rejected_reason",
        |c: Caller<Host>, index: u32| -> Result<i32, Error> {
            use crate::runtime::events::SpawnRejection;
            Ok(match event(&c.data().frame, index)? {
                Event::SpawnRejected { reason, .. } => match reason {
                    SpawnRejection::Capacity => 0,
                    SpawnRejection::UnknownPrefab => 1,
                    SpawnRejection::NotSpawnable => 2,
                },
                _ => -1,
            })
        },
    )?;
    Ok(())
}

fn register_v2_transform_imports(linker: &mut Linker<Host>) -> Result<(), Error> {
    let module = IMPORT_MODULE_V2;
    for (name, part) in [("position", 0usize), ("rotation", 1), ("scale", 2)] {
        linker.func_wrap(
            module,
            name,
            move |c: Caller<Host>, low: u64, high: u64, axis: u32| -> f32 {
                let frame = &c.data().frame;
                resolve(frame, low, high)
                    .and_then(|entity| frame.lent.transforms.get(entity))
                    .and_then(|t| match part {
                        0 => t.position.get(axis as usize).copied(),
                        1 => t.rotation.get(axis as usize).copied(),
                        _ => t.scale.get(axis as usize).copied(),
                    })
                    .unwrap_or(f32::NAN)
            },
        )?;
    }
    linker.func_wrap(
        module,
        "has_transform",
        |c: Caller<Host>, low: u64, high: u64| -> i32 {
            let frame = &c.data().frame;
            i32::from(
                resolve(frame, low, high)
                    .is_some_and(|entity| frame.lent.transforms.get(entity).is_some()),
            )
        },
    )?;
    linker.func_wrap(
        module,
        "set_position",
        |mut c: Caller<Host>, low: u64, high: u64, x: f32, y: f32, z: f32| -> Result<(), Error> {
            let value = [x, y, z];
            check_transform(&value, MAX_TRANSFORM)?;
            let host = c.data_mut();
            let entity = target(&host.frame, low, high)?;
            host.push(ScriptCommand::SetPosition { entity, value })
        },
    )?;
    linker.func_wrap(
        module,
        "teleport_kinematic",
        |mut c: Caller<Host>, low: u64, high: u64, x: f32, y: f32, z: f32| -> Result<(), Error> {
            let value = [x, y, z];
            check_transform(&value, MAX_TRANSFORM)?;
            let host = c.data_mut();
            let entity = target(&host.frame, low, high)?;
            host.push(ScriptCommand::TeleportKinematic { entity, value })
        },
    )?;
    linker.func_wrap(
        module,
        "set_rotation",
        |mut c: Caller<Host>,
         low: u64,
         high: u64,
         x: f32,
         y: f32,
         z: f32,
         w: f32|
         -> Result<(), Error> {
            let value = [x, y, z, w];
            check_transform(&value, MAX_TRANSFORM)?;
            let length = value.iter().map(|v| v * v).sum::<f32>().sqrt();
            if length < 1e-6 {
                return Err(host_error("A rotation quaternion must not be zero."));
            }
            let value = value.map(|v| v / length);
            let host = c.data_mut();
            let entity = target(&host.frame, low, high)?;
            if script_scene(&host.frame)?.two_dimensional
                && value[..2].iter().any(|v| v.abs() > 0.0001)
            {
                return Err(host_error("2D projects rotate entities only about Z."));
            }
            host.push(ScriptCommand::SetRotation { entity, value })
        },
    )?;
    linker.func_wrap(
        module,
        "set_scale",
        |mut c: Caller<Host>, low: u64, high: u64, x: f32, y: f32, z: f32| -> Result<(), Error> {
            let value = [x, y, z];
            if !value
                .iter()
                .all(|v| v.is_finite() && *v > 0. && *v <= MAX_SCALE)
            {
                return Err(host_error(format!(
                    "Scale must be finite, above 0 and at most {MAX_SCALE}."
                )));
            }
            let host = c.data_mut();
            let entity = target(&host.frame, low, high)?;
            host.push(ScriptCommand::SetScale { entity, value })
        },
    )?;
    Ok(())
}

fn register_v2_physics_imports(linker: &mut Linker<Host>) -> Result<(), Error> {
    for (name, impulse) in [("apply_force", false), ("apply_impulse", true)] {
        linker.func_wrap(
            IMPORT_MODULE_V2,
            name,
            move |mut c: Caller<Host>, low: u64, high: u64, x: f32, y: f32| -> Result<(), Error> {
                let value = [x, y];
                if !crate::runtime::valid_force(value) {
                    return Err(host_error(format!(
                        "{name} requires finite components within ±1000000."
                    )));
                }
                let host = c.data_mut();
                let entity = target(&host.frame, low, high)?;
                host.push(if impulse {
                    ScriptCommand::ApplyImpulse { entity, impulse: value }
                } else {
                    ScriptCommand::ApplyForce { entity, force: value }
                })
            },
        )?;
    }
    Ok(())
}

// Query and event ABI shared by Wasmtime and Wasmi. One import evaluates the
// geometry once and returns the entire result in a caller-owned fixed buffer.
// Check the whole output range before writing any part of a result.
fn physics_output(memory: &mut [u8], ptr: u32, bytes: usize) -> Result<&mut [u8], Error> {
    memory
        .get_mut(ptr as usize..)
        .and_then(|tail| tail.get_mut(..bytes))
        .ok_or_else(|| host_error("Physics result is outside guest memory."))
}

fn overlap_output(memory: &mut [u8], ptr: u32, capacity: usize) -> Result<&mut [u8], Error> {
    if capacity > crate::runtime::MAX_OVERLAPS {
        return Err(host_error("Too many physics query results."));
    }
    physics_output(memory, ptr, capacity * 36)
}

fn write_geometry(output: &mut [u8], point: [f32; 2], normal: [f32; 2], value: f32) {
    let fields = [point[0], point[1], normal[0], normal[1], value];
    for (word, number) in output.as_chunks_mut::<4>().0.iter_mut().zip(fields) {
        word.copy_from_slice(&number.to_le_bytes());
    }
}

fn write_query_hit(
    memory: &mut [u8],
    ptr: u32,
    hit: Option<crate::runtime::QueryHit>,
) -> Result<i32, Error> {
    let Some(hit) = hit else { return Ok(0) };
    let out = physics_output(memory, ptr, 36)?;
    out[..16].copy_from_slice(&hit.entity.as_u128().to_le_bytes());
    write_geometry(&mut out[16..], hit.point, hit.normal, hit.fraction);
    Ok(1)
}

fn query_shape(kind: u32, x: f32, y: f32, angle: f32) -> Option<crate::runtime::QueryShape> {
    use crate::runtime::QueryShape;
    match kind {
        0 => Some(QueryShape::Circle { radius: x }),
        1 => Some(QueryShape::Box { half_extents: [x, y], angle }),
        _ => None,
    }
}

fn register_physics_queries(linker: &mut Linker<Host>) -> Result<(), Error> {
    let module = IMPORT_MODULE_V2;
    linker.func_wrap(
        module,
        "raycast_hit",
        |mut caller: Caller<Host>, x: f32, y: f32, tx: f32, ty: f32, mask: u32, out: u32| {
            let (memory, host) = parts(&mut caller)?;
            let frame = &host.frame;
            let hit = frame.world.as_ref().and_then(|world| {
                world.raycast_hit([x, y], [tx, ty], mask, frame.entity)
            });
            write_query_hit(memory, out, hit)
        },
    )?;
    linker.func_wrap(
        module,
        "shape_cast",
        |mut caller: Caller<Host>, kind: u32, sx: f32, sy: f32, angle: f32,
         x: f32, y: f32, tx: f32, ty: f32, mask: u32, out: u32| {
            let (memory, host) = parts(&mut caller)?;
            let frame = &host.frame;
            let hit = frame.world.as_ref().and_then(|world| {
                let shape = query_shape(kind, sx, sy, angle)?;
                world.shape_cast(shape, [x, y], [tx, ty], mask, frame.entity)
            });
            write_query_hit(memory, out, hit)
        },
    )?;
    linker.func_wrap(
        module,
        "overlap_shape",
        |mut caller: Caller<Host>, kind: u32, sx: f32, sy: f32, angle: f32,
         x: f32, y: f32, mask: u32, out: u32| {
            let (memory, host) = parts(&mut caller)?;
            let frame = &host.frame;
            let hit = frame.world.as_ref().and_then(|world| {
                let shape = query_shape(kind, sx, sy, angle)?;
                world.overlap_shape(shape, [x, y], mask, frame.entity)
            });
            write_query_hit(memory, out, hit)
        },
    )?;
    linker.func_wrap(
        module,
        "overlap_shape_into",
        |mut caller: Caller<Host>, kind: u32, sx: f32, sy: f32, angle: f32,
         x: f32, y: f32, mask: u32, out: u32, capacity: u32| -> Result<i32, Error> {
            use crate::runtime::{MAX_OVERLAPS, QueryHit};
            let (memory, host) = parts(&mut caller)?;
            let capacity = capacity as usize;
            let bytes = overlap_output(memory, out, capacity)?;
            let frame = &host.frame;
            let (Some(world), Some(shape)) = (&frame.world, query_shape(kind, sx, sy, angle)) else {
                return Ok(0);
            };
            let mut hits = [QueryHit::default(); MAX_OVERLAPS];
            let (count, truncated) = world.overlap_shape_into(
                shape, [x, y], mask, frame.entity, &mut hits[..capacity],
            );
            for (dst, hit) in bytes.chunks_exact_mut(36).zip(&hits[..count]) {
                write_query_hit(dst, 0, Some(*hit))?;
            }
            // Low byte is the count, bit 8 signals an omitted distinct hit.
            Ok(count as i32 | (i32::from(truncated) << 8))
        },
    )?;
    linker.func_wrap(
        module,
        "event_contact",
        |mut caller: Caller<Host>, index: u32, out: u32| -> Result<i32, Error> {
            let (memory, host) = parts(&mut caller)?;
            let Event::Collision { entered: true, contact: Some(info), .. } =
                event(&host.frame, index)?
            else {
                return Ok(0);
            };
            let target = physics_output(memory, out, 20)?;
            write_geometry(target, info.point, info.normal, info.impulse);
            Ok(1)
        },
    )?;
    Ok(())
}

fn register_v2_entity_imports(linker: &mut Linker<Host>) -> Result<(), Error> {
    let module = IMPORT_MODULE_V2;
    linker.func_wrap(
        module,
        "query_begin",
        |mut caller: Caller<Host>, p: u32, n: u32| -> Result<i32, Error> {
            let (memory, host) = parts(&mut caller)?;
            let name = guest_text(memory, p, n, COMPONENT_NAME_BYTES)?;
            let scene = script_scene(&host.frame)?;
            if !scene.definitions.contains_key(name) {
                return Err(host_error(format!("Unknown component: {name}")));
            }
            host.query.clear();
            if host.query.capacity() > 0 {
                host.frame.lent.store.members(name, &mut host.query);
            }
            Ok(host.query.len() as i32)
        },
    )?;
    linker.func_wrap(
        module,
        "query_entity",
        |c: Caller<Host>, index: u32, half: i32| -> u64 {
            let host = c.data();
            let id = host
                .query
                .get(index as usize)
                .and_then(|entity| slot_id(&host.frame, entity.slot()));
            id_part(id, half)
        },
    )?;
    linker.func_wrap(
        module,
        "has_field",
        |mut caller: Caller<Host>,
         low: u64,
         high: u64,
         c: u32,
         n: u32,
         f: u32,
         m: u32|
         -> Result<i32, Error> {
            let (memory, host) = parts(&mut caller)?;
            let (component, field) = foreign_field(memory, c, n, f, m)?;
            let frame = &host.frame;
            let Some(entity) = resolve(frame, low, high) else {
                return Ok(-1);
            };
            let declared = schema_field(script_scene(frame)?, component, field).is_some();
            Ok(i32::from(
                declared && frame.lent.store.has(entity, component),
            ))
        },
    )?;
    linker.func_wrap(
        module,
        "field_number",
        |mut c: Caller<Host>, low: u64, high: u64, cp: u32, n: u32, f: u32, m: u32| {
            read_field(&mut c, low, high, cp, n, f, m, FieldType::Number, -1)
        },
    )?;
    linker.func_wrap(
        module,
        "field_boolean",
        |mut c: Caller<Host>,
         low: u64,
         high: u64,
         cp: u32,
         n: u32,
         f: u32,
         m: u32|
         -> Result<i32, Error> {
            let value = read_field(&mut c, low, high, cp, n, f, m, FieldType::Boolean, -1)?;
            Ok(if value.is_nan() { -1 } else { value as i32 })
        },
    )?;
    linker.func_wrap(
        module,
        "field_vec2",
        |mut c: Caller<Host>, low: u64, high: u64, cp: u32, n: u32, f: u32, m: u32, axis: u32| {
            read_field(
                &mut c,
                low,
                high,
                cp,
                n,
                f,
                m,
                FieldType::Vec2,
                axis.min(2) as i32,
            )
        },
    )?;
    linker.func_wrap(
        module,
        "field_color",
        |mut c: Caller<Host>,
         low: u64,
         high: u64,
         cp: u32,
         n: u32,
         f: u32,
         m: u32,
         channel: u32| {
            read_field(
                &mut c,
                low,
                high,
                cp,
                n,
                f,
                m,
                FieldType::Color,
                channel.min(4) as i32,
            )
        },
    )?;
    linker.func_wrap(
        module,
        "set_field_number",
        |mut c: Caller<Host>, low: u64, high: u64, cp: u32, n: u32, f: u32, m: u32, v: f64| {
            let value = FieldValue::Number(number_value(v)?);
            queue_field(&mut c, low, high, cp, n, f, m, value)
        },
    )?;
    linker.func_wrap(
        module,
        "set_field_boolean",
        |mut c: Caller<Host>, low: u64, high: u64, cp: u32, n: u32, f: u32, m: u32, v: i32| {
            if !(0..=1).contains(&v) {
                return Err(host_error("Invalid boolean component value."));
            }
            queue_field(&mut c, low, high, cp, n, f, m, FieldValue::Boolean(v != 0))
        },
    )?;
    linker.func_wrap(
        module,
        "set_field_vec2",
        |mut c: Caller<Host>,
         low: u64,
         high: u64,
         cp: u32,
         n: u32,
         f: u32,
         m: u32,
         x: f64,
         y: f64| {
            let value = FieldValue::Vec2([number_value(x)?, number_value(y)?]);
            queue_field(&mut c, low, high, cp, n, f, m, value)
        },
    )?;
    linker.func_wrap(
        module,
        "set_field_color",
        |mut c: Caller<Host>,
         low: u64,
         high: u64,
         cp: u32,
         n: u32,
         f: u32,
         m: u32,
         r: f64,
         g: f64,
         b: f64,
         a: f64| {
            let color = [r, g, b, a];
            if !color.iter().all(|c| (0.0..=1.).contains(c)) {
                return Err(host_error(
                    "Component colors hold four channels between 0 and 1.",
                ));
            }
            queue_field(&mut c, low, high, cp, n, f, m, FieldValue::Color(color))
        },
    )?;
    linker.func_wrap(
        module,
        "set_visible",
        |mut c: Caller<Host>, low: u64, high: u64, visible: i32| -> Result<(), Error> {
            if !(0..=1).contains(&visible) {
                return Err(host_error("Visibility is 0 or 1."));
            }
            let host = c.data_mut();
            let entity = target(&host.frame, low, high)?;
            host.push(ScriptCommand::SetVisible {
                entity,
                visible: visible != 0,
            })
        },
    )?;
    Ok(())
}

fn register_v2_time_imports(linker: &mut Linker<Host>) -> Result<(), Error> {
    let module = IMPORT_MODULE_V2;
    linker.func_wrap(module, "tick", |c: Caller<Host>| c.data().frame.tick as i64)?;
    linker.func_wrap(module, "scene_time", |c: Caller<Host>| {
        c.data().frame.scene_time
    })?;
    linker.func_wrap(
        module,
        "random_u32",
        |mut c: Caller<Host>| -> Result<i32, Error> {
            let random = c
                .data_mut()
                .random
                .as_mut()
                .ok_or_else(|| host_error("This script has no random stream."))?;
            Ok(random.next() as i32)
        },
    )?;
    Ok(())
}

/// Timer definition index of the guest string `p..p+n`.
fn timer_def(memory: &[u8], frame: &Frame, p: u32, n: u32) -> Result<u16, Error> {
    let name = guest_text(memory, p, n, 64)?;
    frame
        .lent
        .time
        .def_by_name(name)
        .ok_or_else(|| host_error(format!("Unknown timer: {name}")))
}

fn register_v2_timer_imports(linker: &mut Linker<Host>) -> Result<(), Error> {
    let module = IMPORT_MODULE_V2;
    linker.func_wrap(module, "time_scale", |c: Caller<Host>| -> f32 {
        f32::from(c.data().frame.lent.time.scale_milli()) / 1000.
    })?;
    linker.func_wrap(
        module,
        "set_time_scale",
        |mut c: Caller<Host>, scale: f32| -> Result<i32, Error> {
            let Some(milli) = crate::time::quantize_time_scale(scale) else {
                return Ok(0);
            };
            c.data_mut().push(ScriptCommand::SetTimeScale(milli))?;
            Ok(1)
        },
    )?;
    linker.func_wrap(
        module,
        "timer_start",
        |mut caller: Caller<Host>,
         p: u32,
         n: u32,
         low: u64,
         high: u64,
         ticks: u32|
         -> Result<i32, Error> {
            let (memory, host) = parts(&mut caller)?;
            let def = timer_def(memory, &host.frame, p, n)?;
            if ticks > crate::time::MAX_TIME_TICKS {
                return Err(host_error(format!(
                    "Timer ticks must be at most {}.",
                    crate::time::MAX_TIME_TICKS
                )));
            }
            let target = uuid(low, high);
            let staged = host
                .frame
                .commands
                .iter()
                .filter_map(|command| match *command {
                    ScriptCommand::StartTimer { def, target, .. } => Some((def, target)),
                    _ => None,
                });
            if !host.frame.lent.time.timer_fits(def, target, staged) {
                host.frame.lent.time.refuse();
                return Ok(0);
            }
            host.push(ScriptCommand::StartTimer { def, target, ticks })?;
            Ok(1)
        },
    )?;
    linker.func_wrap(
        module,
        "timer_cancel",
        |mut caller: Caller<Host>, p: u32, n: u32, low: u64, high: u64| -> Result<i32, Error> {
            let (memory, host) = parts(&mut caller)?;
            let def = timer_def(memory, &host.frame, p, n)?;
            let target = uuid(low, high);
            let running = host.frame.lent.time.remaining(def, target).is_some();
            host.push(ScriptCommand::CancelTimer { def, target })?;
            Ok(i32::from(running))
        },
    )?;
    linker.func_wrap(
        module,
        "timer_remaining",
        |mut caller: Caller<Host>, p: u32, n: u32, low: u64, high: u64| -> Result<i64, Error> {
            let (memory, host) = parts(&mut caller)?;
            let def = timer_def(memory, &host.frame, p, n)?;
            Ok(host
                .frame
                .lent
                .time
                .remaining(def, uuid(low, high))
                .map_or(-1, |ticks| ticks as i64))
        },
    )?;
    Ok(())
}

/// The tween target of property `property` (the ABI order of
/// [`crate::time::TweenTarget::property`]) on entity `entity`.
fn tween_target(
    property: u32,
    entity: Uuid,
    field: Option<(crate::time::Ident, crate::time::Ident)>,
) -> Result<crate::time::TweenTarget, Error> {
    use crate::time::TweenTarget as T;
    Ok(match property {
        0 => T::Position { entity },
        1 => T::Rotation { entity },
        2 => T::Scale { entity },
        3 => T::Color { entity },
        4 => T::LightOpacity { entity },
        5 => {
            let (component, field) =
                field.ok_or_else(|| host_error("Field tweens need tween_field first."))?;
            T::Field {
                entity,
                component,
                field,
            }
        }
        6 => T::TimeScale,
        _ => return Err(host_error("Unknown tween property.")),
    })
}

/// Entity ID and row of `low/high` for a tween on `property`; time scale tweens have none.
fn tween_entity(
    frame: &Frame,
    low: u64,
    high: u64,
    property: u32,
) -> Result<(Uuid, Option<EntityId>), Error> {
    if property == 6 {
        return Ok((Uuid::nil(), None));
    }
    let handle = target(frame, low, high)?;
    let id = slot_id(frame, handle.slot()).unwrap_or_default();
    Ok((id, Some(handle)))
}

/// Component and field identifiers from guest strings.
fn tween_field_names(
    memory: &[u8],
    c: u32,
    n: u32,
    f: u32,
    m: u32,
) -> Result<(crate::time::Ident, crate::time::Ident), Error> {
    let (component, field) = field_names(memory, c, n, f, m)?;
    Ok((
        crate::time::Ident::new(component).map_err(host_error)?,
        crate::time::Ident::new(field).map_err(host_error)?,
    ))
}

/// Queues a tween start or stop in the lent time state.
fn queue_tween(host: &mut Host, spec: crate::time::TweenSpec, stop: bool) -> Result<bool, Error> {
    if host.frame.tweens_queued == MAX_TWEENS_PER_CALLBACK {
        return Err(host_error(format!(
            "A callback may start or stop at most {MAX_TWEENS_PER_CALLBACK} tweens."
        )));
    }
    host.frame.tweens_queued += 1;
    if !host.frame.lent.time.request(spec, stop).map_err(host_error)? {
        return Ok(false);
    }
    host.push(ScriptCommand::Tween)?;
    Ok(true)
}

fn register_v2_tween_imports(linker: &mut Linker<Host>) -> Result<(), Error> {
    let module = IMPORT_MODULE_V2;
    linker.func_wrap(
        module,
        "tween_begin",
        |mut c: Caller<Host>,
         low: u64,
         high: u64,
         property: u32,
         ticks: u32,
         easing: u32,
         flags: u32|
         -> Result<(), Error> {
            let host = c.data_mut();
            if property > 6 {
                return Err(host_error("Unknown tween property."));
            }
            if !(1..=crate::time::MAX_TIME_TICKS).contains(&ticks) {
                return Err(host_error(format!(
                    "Tween length must be 1 to {} ticks.",
                    crate::time::MAX_TIME_TICKS
                )));
            }
            let easing = *crate::time::Easing::ALL
                .get(easing as usize)
                .ok_or_else(|| host_error("Unknown easing."))?;
            if flags & !3 != 0 {
                return Err(host_error("Unknown tween flags."));
            }
            let (entity, handle) = tween_entity(&host.frame, low, high, property)?;
            host.frame.tween_draft = Some(TweenDraft {
                entity,
                handle,
                property,
                ticks,
                easing,
                clock: if flags & 1 != 0 {
                    crate::time::Clock::Real
                } else {
                    crate::time::Clock::Game
                },
                from: None,
                to: None,
                field: None,
            });
            Ok(())
        },
    )?;
    linker.func_wrap(
        module,
        "tween_field",
        |mut caller: Caller<Host>, c: u32, n: u32, f: u32, m: u32| -> Result<(), Error> {
            let (memory, host) = parts(&mut caller)?;
            let names = tween_field_names(memory, c, n, f, m)?;
            let draft = host
                .frame
                .tween_draft
                .as_mut()
                .ok_or_else(|| host_error("No tween was started."))?;
            draft.field = Some(names);
            Ok(())
        },
    )?;
    for (name, end) in [("tween_from", false), ("tween_to", true)] {
        linker.func_wrap(
            module,
            name,
            move |mut c: Caller<Host>, x: f32, y: f32, z: f32, w: f32| -> Result<(), Error> {
                let draft = c
                    .data_mut()
                    .frame
                    .tween_draft
                    .as_mut()
                    .ok_or_else(|| host_error("No tween was started."))?;
                if end {
                    draft.to = Some([x, y, z, w]);
                } else {
                    draft.from = Some([x, y, z, w]);
                }
                Ok(())
            },
        )?;
    }
    linker.func_wrap(
        module,
        "tween_commit",
        |mut c: Caller<Host>| -> Result<i32, Error> {
            let host = c.data_mut();
            let draft = host
                .frame
                .tween_draft
                .take()
                .ok_or_else(|| host_error("No tween was started."))?;
            let to = draft
                .to
                .ok_or_else(|| host_error("A tween needs an end value (tween_to)."))?;
            let target = tween_target(draft.property, draft.entity, draft.field)?;
            let scene = script_scene(&host.frame)?;
            let mut kind = None;
            if let (Some(handle), Some(slot)) = (
                draft.handle,
                draft.handle.and_then(|h| scene.slots.get(h.slot())),
            ) {
                use crate::time::TweenTarget as T;
                let refused = match target {
                    T::Position { .. } | T::Rotation { .. } | T::Scale { .. } if slot.body => {
                        Some("Entities with a body move by physics and cannot be tweened.")
                    }
                    T::Color { .. } if slot.color.is_none() => Some("Color tweens need a visual."),
                    T::LightOpacity { .. } if !slot.light => Some("Light tweens need a light."),
                    _ => None,
                };
                if let Some(message) = refused {
                    return Err(host_error(message));
                }
                if let Some((component, field)) = draft.field.filter(|_| draft.property == 5) {
                    let (_, _, declared) = schema_field(scene, component.as_str(), field.as_str())
                        .ok_or_else(|| {
                            host_error(format!("Unknown component field: {component}.{field}"))
                        })?;
                    if !host.frame.lent.store.has(handle, component.as_str()) {
                        return Err(host_error(format!(
                            "The entity has no component {component} to tween."
                        )));
                    }
                    kind = Some(declared.clone());
                }
            }
            let arity = crate::time::arity(&target, scene.two_dimensional, kind.as_ref())
                .ok_or_else(|| host_error("Only number, vec2 and color fields can be tweened."))?;
            let spec = crate::time::TweenSpec {
                target,
                from: draft.from,
                to,
                ticks: draft.ticks,
                easing: draft.easing,
                clock: draft.clock,
            };
            crate::time::check_values(&spec, arity).map_err(host_error)?;
            Ok(i32::from(queue_tween(host, spec, false)?))
        },
    )?;
    linker.func_wrap(
        module,
        "tween_stop",
        |mut caller: Caller<Host>,
         low: u64,
         high: u64,
         property: u32,
         c: u32,
         n: u32,
         f: u32,
         m: u32|
         -> Result<i32, Error> {
            let (memory, host) = parts(&mut caller)?;
            let names = if property == 5 {
                Some(tween_field_names(memory, c, n, f, m)?)
            } else {
                None
            };
            let (entity, _) = tween_entity(&host.frame, low, high, property)?;
            let target = tween_target(property, entity, names)?;
            let running = host.frame.lent.time.tween_running(&target);
            let spec = crate::time::TweenSpec {
                target,
                from: None,
                to: [0.; 4],
                ticks: 1,
                easing: crate::time::Easing::Linear,
                clock: crate::time::Clock::Game,
            };
            let queued = queue_tween(host, spec, true)?;
            Ok(i32::from(queued && running))
        },
    )?;
    Ok(())
}

fn register_v2_presentation_imports(linker: &mut Linker<Host>) -> Result<(), Error> {
    let module = IMPORT_MODULE_V2;
    linker.func_wrap(
        module,
        "set_animation_state",
        |mut caller: Caller<Host>, low: u64, high: u64, p: u32, n: u32| -> Result<i32, Error> {
            let (memory, host) = parts(&mut caller)?;
            let name = guest_text(memory, p, n, COMPONENT_NAME_BYTES)?;
            let entity = target(&host.frame, low, high)?;
            let scene = script_scene(&host.frame)?;
            let Some(state) = scene.slots[entity.slot()]
                .states
                .iter()
                .position(|state| state == name)
            else {
                return Ok(0);
            };
            host.push(ScriptCommand::SetAnimationState {
                entity,
                state: state as u16,
            })?;
            Ok(1)
        },
    )?;
    linker.func_wrap(
        module,
        "animation_state_is",
        |mut caller: Caller<Host>, low: u64, high: u64, p: u32, n: u32| -> Result<i32, Error> {
            let (memory, host) = parts(&mut caller)?;
            let name = guest_text(memory, p, n, COMPONENT_NAME_BYTES)?;
            let frame = &host.frame;
            let Some(entity) = resolve(frame, low, high) else {
                return Ok(0);
            };
            let states = &script_scene(frame)?.slots[entity.slot()].states;
            Ok(i32::from(
                frame
                    .lent
                    .animators
                    .get(entity)
                    .and_then(|animator| states.get(animator.state_index()))
                    .is_some_and(|state| state == name),
            ))
        },
    )?;
    linker.func_wrap(
        module,
        "set_tint",
        |mut c: Caller<Host>,
         low: u64,
         high: u64,
         r: f32,
         g: f32,
         b: f32,
         a: f32|
         -> Result<(), Error> {
            let color = [r, g, b, a];
            if !color.iter().all(|c| (0.0..=1.).contains(c)) {
                return Err(host_error(
                    "Tint colors hold four channels between 0 and 1.",
                ));
            }
            let host = c.data_mut();
            let entity = target(&host.frame, low, high)?;
            if script_scene(&host.frame)?.slots[entity.slot()]
                .color
                .is_none()
            {
                return Err(host_error("Only entities with a sprite have a tint."));
            }
            host.push(ScriptCommand::SetTint { entity, color })
        },
    )?;
    linker.func_wrap(
        module,
        "tint",
        |c: Caller<Host>, low: u64, high: u64, channel: u32| -> f32 {
            let frame = &c.data().frame;
            resolve(frame, low, high)
                .and_then(|entity| {
                    let authored = frame.scene.as_deref()?.slots[entity.slot()].color?;
                    let color = frame
                        .lent
                        .overrides
                        .tint
                        .get(entity)
                        .copied()
                        .unwrap_or(authored);
                    color.get(channel as usize).copied()
                })
                .unwrap_or(f32::NAN)
        },
    )?;
    linker.func_wrap(
        module,
        "set_ui_text",
        |mut caller: Caller<Host>, low: u64, high: u64, p: u32, n: u32| -> Result<i32, Error> {
            let (memory, host) = parts(&mut caller)?;
            let text = guest_text(memory, p, n, MAX_UI_TEXT_BYTES)?;
            let entity = target(&host.frame, low, high)?;
            let frame = &mut host.frame;
            let start = frame.text.len();
            if !script_scene(frame)?.slots[entity.slot()].ui
                || start + text.len() > frame.text.capacity()
            {
                return Ok(0);
            }
            frame.text.extend_from_slice(text.as_bytes());
            host.push(ScriptCommand::SetUiText {
                entity,
                start: start as u16,
                len: text.len() as u16,
            })?;
            Ok(1)
        },
    )?;
    linker.func_wrap(
        module,
        "clear_ui_text",
        |mut c: Caller<Host>, low: u64, high: u64| -> Result<(), Error> {
            let host = c.data_mut();
            let entity = target(&host.frame, low, high)?;
            if !script_scene(&host.frame)?.slots[entity.slot()].ui {
                return Ok(());
            }
            host.push(ScriptCommand::ClearUiText { entity })
        },
    )?;
    linker.func_wrap(
        module,
        "camera_follow",
        |mut c: Caller<Host>, low: u64, high: u64| -> Result<(), Error> {
            let host = c.data_mut();
            let entity = target(&host.frame, low, high)?;
            host.push(ScriptCommand::CameraFollow { entity })
        },
    )?;
    linker.func_wrap(
        module,
        "camera_zoom",
        |mut c: Caller<Host>, zoom: f32| -> Result<(), Error> {
            if !(0.2..=500.).contains(&zoom) {
                return Err(host_error("Camera zoom must be between 0.2 and 500."));
            }
            c.data_mut().push(ScriptCommand::CameraZoom(zoom))
        },
    )?;
    linker.func_wrap(
        module,
        "camera_set_effects",
        |mut c: Caller<Host>, low: u64, high: u64, exposure_ev: f32, red: f32, green: f32, blue: f32, blur_radius: u32| -> Result<(), Error> {
            let host = c.data_mut();
            let entity = target(&host.frame, low, high)?;
            let effects = crate::camera::CameraEffects { exposure_ev, gain_rgb: [red, green, blue], blur_radius };
            effects.validate().map_err(host_error)?;
            if !script_scene(&host.frame)?.slots[entity.slot()].camera {
                return Err(host_error("Entity has no camera."));
            }
            host.push(ScriptCommand::CameraSetEffects { entity, effects })
        },
    )?;
    Ok(())
}

fn register_v2_sound_imports(linker: &mut Linker<Host>) -> Result<(), Error> {
    linker.func_wrap(
        IMPORT_MODULE_V2,
        "rumble",
        |mut c: Caller<Host>, slot: u32, strong: f32, weak: f32, duration: u32| -> Result<i32, Error> {
            let slot = slot as usize;
            if slot >= crate::input::PAD_SLOTS {
                return Ok(0);
            }
            let Some(request) = crate::input::RumbleRequest::new(strong, weak, duration) else {
                return Ok(0);
            };
            c.data_mut().push(ScriptCommand::Rumble { slot, request })?;
            Ok(1)
        },
    )?;
    linker.func_wrap(
        IMPORT_MODULE_V2,
        "play_sound",
        |mut c: Caller<Host>, low: u64, high: u64, gain: f32| -> Result<i32, Error> {
            if !(0.0..=4.).contains(&gain) {
                return Err(host_error("Sound gain must be between 0 and 4."));
            }
            let host = c.data_mut();
            let entity = target(&host.frame, low, high)?;
            if !script_scene(&host.frame)?.slots[entity.slot()].sound || host.frame.sounds_left == 0
            {
                return Ok(0);
            }
            host.push(ScriptCommand::PlaySound { entity, gain })?;
            host.frame.sounds_left -= 1;
            Ok(1)
        },
    )?;
    Ok(())
}

fn register_gameplay_imports(linker: &mut Linker<Host>) -> Result<(), Error> {
    use crate::game_state::{Address, Value as RecordValue};
    use crate::gameplay::Command;
    let id = |low: u64, high: u64| Uuid::from_u128(u128::from(low) | u128::from(high) << 64);
    let address = move |tl, th, rl, rh, fl, fh| Address {
        table: id(tl, th), row: id(rl, rh), field: id(fl, fh),
    };
    linker.func_wrap(IMPORT_MODULE, "game_read_record", move |mut c: Caller<Host>, tl: u64, th: u64, rl: u64, rh: u64, fl: u64, fh: u64| {
        let frame = &mut c.data_mut().frame;
        let result = frame.world.as_ref().and_then(|world| world.game_state(address(tl, th, rl, rh, fl, fh)));
        let (kind, payload) = match result {
            Some(RecordValue::Number(v)) => (1_u32, [v.to_bits(), 0]),
            Some(RecordValue::Integer(v)) => (2, [v as u64, 0]),
            Some(RecordValue::Boolean(v)) => (3, [u64::from(v), 0]),
            Some(RecordValue::Reference(v)) => (4, [id_part(Some(v), 0), id_part(Some(v), 1)]),
            None => (0, [0, 0]),
        };
        frame.record = (kind != 0).then_some(payload);
        kind
    })?;
    linker.func_wrap(IMPORT_MODULE, "game_record_part", |c: Caller<Host>, part: u32| {
        c.data().frame.record.and_then(|value| value.get(part as usize).copied()).unwrap_or(0)
    })?;
    linker.func_wrap(IMPORT_MODULE, "game_edit_row", move |mut c: Caller<Host>, tl: u64, th: u64, rl: u64, rh: u64, insert: u32| {
        let (table, row) = (id(tl, th), id(rl, rh));
        let command = match insert {
            0 => Command::RemoveStateRow { table, row },
            1 => Command::InsertStateRow { table, row },
            _ => return Err(host_error("Invalid record row operation")),
        };
        c.data_mut().command(ScriptCommand::Gameplay(command), &[])
    })?;
    linker.func_wrap(IMPORT_MODULE, "game_write_record", move |mut c: Caller<Host>, tl: u64, th: u64, rl: u64, rh: u64, fl: u64, fh: u64, kind: u32, lo: u64, hi: u64| {
        let value = match kind {
            1 if crate::gameplay::valid_value(f64::from_bits(lo)) => RecordValue::Number(f64::from_bits(lo)),
            2 if i32::try_from(lo as i64).is_ok() => RecordValue::Integer(lo as i32),
            3 if lo <= 1 => RecordValue::Boolean(lo != 0),
            4 => RecordValue::Reference(id(lo, hi)),
            _ => return Err(host_error("Invalid record value")),
        };
        let address = address(tl, th, rl, rh, fl, fh);
        c.data_mut().command(ScriptCommand::Gameplay(Command::WriteState { address, value }), &[])
    })?;
    linker.func_wrap(IMPORT_MODULE, "game_position", move |c: Caller<Host>, lo: u64, hi: u64, axis: u32| {
        c.data().frame.world.as_ref().and_then(|world| {
            world.position(id(lo, hi)).and_then(|p| p.get(axis as usize).copied())
        }).unwrap_or(f32::NAN)
    })?;
    linker.func_wrap(IMPORT_MODULE, "game_find", |mut c: Caller<Host>, x: f32, y: f32, radius: f32, mask: u32| {
        let frame = &mut c.data_mut().frame;
        frame.found = frame.world.as_ref().and_then(|world| world.find([x, y], radius, mask, None));
    })?;
    linker.func_wrap(IMPORT_MODULE, "game_find_component", |mut caller: Caller<Host>, x: f32, y: f32, radius: f32, mask: u32, ptr: u32, len: u32| -> Result<(), Error> {
        let (memory, host) = parts(&mut caller)?;
        let name = guest_text(memory, ptr, len, COMPONENT_NAME_BYTES)?;
        let frame = &mut host.frame;
        frame.found = frame.world.as_ref().and_then(|world| world.find([x, y], radius, mask, Some(name)));
        Ok(())
    })?;
    linker.func_wrap(IMPORT_MODULE, "game_raycast", |c: Caller<Host>, x: f32, y: f32, to_x: f32, to_y: f32, mask: u32| {
        let frame = &c.data().frame;
        frame.world.as_ref().and_then(|world| world.raycast([x, y], [to_x, to_y], mask, frame.entity))
            .unwrap_or(f32::NAN)
    })?;
    linker.func_wrap(IMPORT_MODULE, "game_variable", move |c: Caller<Host>, lo: u64, hi: u64| {
        c.data().frame.world.as_ref().and_then(|world| world.variable(id(lo, hi))).unwrap_or(f64::NAN)
    })?;
    linker.func_wrap(IMPORT_MODULE, "game_set_variable", move |mut c: Caller<Host>, lo: u64, hi: u64, value: f64| {
        if !crate::gameplay::valid_value(value) {
            return Err(host_error("Invalid game variable value"));
        }
        c.data_mut().command(ScriptCommand::Gameplay(Command::SetVariable { variable: id(lo, hi), value }), &[])
    })?;
    linker.func_wrap(IMPORT_MODULE, "game_add_variable", move |mut c: Caller<Host>, lo: u64, hi: u64, delta: f64| {
        if !crate::gameplay::valid_value(delta) {
            return Err(host_error("Invalid game variable delta"));
        }
        c.data_mut().command(ScriptCommand::Gameplay(Command::AddVariable { variable: id(lo, hi), delta }), &[])
    })?;
    linker.func_wrap(IMPORT_MODULE, "game_spawn", move |mut c: Caller<Host>, lo: u64, hi: u64, x: f32, y: f32, vx: f32, vy: f32| {
        if !crate::gameplay::valid_vector([x, y], 100_000.) {
            return Err(host_error("Invalid spawn offset"));
        }
        c.data_mut().command(ScriptCommand::Gameplay(Command::Spawn {
            prototype: id(lo, hi), offset: [x, y], velocity: [vx, vy],
        }), &[vx, vy])
    })?;
    linker.func_wrap(IMPORT_MODULE, "game_despawn", move |mut c: Caller<Host>, lo: u64, hi: u64| {
        c.data_mut().command(ScriptCommand::Gameplay(Command::Despawn { entity: id(lo, hi) }), &[])
    })?;
    linker.func_wrap(IMPORT_MODULE, "game_enter_scene", move |mut c: Caller<Host>, lo: u64, hi: u64| {
        c.data_mut().command(ScriptCommand::Gameplay(Command::EnterScene { scene: id(lo, hi), mode: Default::default() }), &[])
    })?;
    linker.func_wrap(IMPORT_MODULE, "game_emit_signal", |mut c: Caller<Host>, channel: u32| {
        let channel = u16::try_from(channel).map_err(|_| host_error("Signal channel exceeds 65535"))?;
        c.data_mut().command(ScriptCommand::Gameplay(Command::EmitSignal { channel }), &[])
    })?;
    linker.func_wrap(IMPORT_MODULE, "event_signal", |c: Caller<Host>, index: u32| -> Result<i32, Error> {
        Ok(match event(&c.data().frame, index)? {
            Event::Signal { channel } => i32::from(channel),
            _ => -1,
        })
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn fixture(wat: &str) -> ScriptVm {
        VmEngine::new(&ScriptLimits::default())
            .compile(&wat::parse_str(wat).unwrap())
            .unwrap()
            .instantiate()
            .unwrap()
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn lowered_unreachable_only_returns_to_the_host_and_clears_its_status() {
        let mut vm = fixture(r#"(module
            (import "mir_v2" "tick" (func (result i64)))
            (global $sp (export "__stack_pointer") (mut i32) (i32.const 8))
            (func $actor (export "mir_fixed_update") (param f32 f32 f32 i32)
                (if (local.get 3) (then
                    (global.set $sp (i32.const 4))
                    unreachable)))
            (func (export "mir_update") (param f32 f32 f32 i32)
                (call $actor (f32.const 0) (f32.const 0) (f32.const 0) (i32.const 1))
                (global.set $sp (i32.const 0))))"#);
        assert_eq!(vm.globals.len(), 1);
        for _ in 0..2 {
            let error = vm.call(Callback::Entity, 0., 0., 0., 1).unwrap_err();
            assert!(matches!(error, CallError::Borrowed(_)));
            assert!(error.contains("unreachable"));
            assert!(matches!(vm.globals[0].get(&mut vm.store), Val::I32(8)));
            vm.call(Callback::Entity, 0., 0., 0., 0).unwrap();
            // A nested call cannot simply return to guest code after a trap.
            let nested = vm.call(Callback::System, 0., 0., 0., 0).unwrap_err();
            assert!(nested.contains("unreachable"));
            assert!(matches!(vm.globals[0].get(&mut vm.store), Val::I32(8)));
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn guest_cannot_address_or_spoof_private_trap_status() {
        let invalid = r#"(module (func (export "mir_fixed_update") (param f32 f32 f32 i32)
            (global.set 0 (i32.const 1)) unreachable))"#;
        assert!(compile(invalid, &ScriptLimits::default()).is_err());
        let mut vm = fixture(r#"(module
            (global (export "__mir_unreachable") (mut i32) (i32.const 1))
            (func (export "__mir_unreachable.mir_fixed_update") (param f32 f32 f32 i32) unreachable)
            (func (export "mir_fixed_update") (param f32 f32 f32 i32)))"#);
        assert!(vm.trap_flag.is_none());
        vm.call(Callback::Entity, 0., 0., 0., 0).unwrap();
    }

    #[test]
    fn overlap_output_checks_the_entire_guest_slice_before_writing() {
        use crate::runtime::MAX_OVERLAPS;
        let mut memory = [0x55; MAX_OVERLAPS * 36];
        for (ptr, capacity) in [(1, MAX_OVERLAPS), (u32::MAX, 1), (0, MAX_OVERLAPS + 1), (0, usize::MAX)] {
            assert!(overlap_output(&mut memory, ptr, capacity).is_err());
            assert!(memory.iter().all(|b| *b == 0x55));
        }
        assert_eq!(overlap_output(&mut memory, 0, MAX_OVERLAPS).unwrap().len(), memory.len());
        assert!(overlap_output(&mut memory, 0, 0).unwrap().is_empty());
    }

    #[test]
    fn query_results_distinguish_tiles_from_misses_and_reject_short_buffers_atomically() {
        let tile = crate::runtime::QueryHit {
            entity: Uuid::nil(),
            point: [3., -4.],
            normal: [0., 1.],
            fraction: 0.125,
        };
        let mut memory = [0xab; 37];
        for ptr in [2, u32::MAX] {
            assert!(write_query_hit(&mut memory, ptr, Some(tile)).is_err());
            assert_eq!(memory, [0xab; 37]);
        }
        assert_eq!(write_query_hit(&mut memory, 1, Some(tile)).unwrap(), 1);
        assert_eq!(memory[0], 0xab);
        assert_eq!(&memory[1..17], &[0; 16]);
        assert_eq!(
            &memory[17..],
            &[3f32, -4., 0., 1., 0.125].map(f32::to_le_bytes).concat()
        );
        let old = memory;
        assert_eq!(write_query_hit(&mut memory, 1, None).unwrap(), 0);
        assert_eq!(memory, old);
    }

    #[test]
    fn wasm_contact_reports_a_zero_impulse_but_no_data_for_exits_sensors_or_v1() {
        use crate::runtime::events::ContactInfo;
        let mut vm = fixture(r#"(module
            (import "mir_v2" "event_contact" (func $hit (param i32 i32) (result i32)))
            (memory (export "memory") 1)
            (func (export "mir_fixed_update") (param f32 f32 f32 i32)
                (if (i32.ne (call $hit (i32.const 0) (i32.const 65516)) (i32.const 1)) (then unreachable))
                (if (f32.ne (f32.load (i32.const 65516)) (f32.const -2)) (then unreachable))
                (if (f32.ne (f32.load (i32.const 65520)) (f32.const 3)) (then unreachable))
                (if (f32.ne (f32.load (i32.const 65528)) (f32.const -1)) (then unreachable))
                (if (f32.ne (f32.load (i32.const 65532)) (f32.const 0)) (then unreachable))
                (if (call $hit (i32.const 1) (i32.const 65516)) (then unreachable))
                (if (call $hit (i32.const 2) (i32.const 65516)) (then unreachable))
                (if (call $hit (i32.const 3) (i32.const 65516)) (then unreachable))
            ))"#);
        let entities = [Uuid::from_u128(3), Uuid::from_u128(4)];
        vm.frame_mut().events.extend([
            Event::Collision {
                entities,
                entered: true,
                contact: Some(ContactInfo { point: [-2., 3.], normal: [0., -1.], impulse: 0. }),
            },
            Event::Collision { entities, entered: false, contact: None },
            Event::Sensor { sensor: entities[0], entity: entities[1], entered: true },
            Event::Collision { entities, entered: true, contact: None },
        ]);
        vm.call(Callback::Entity, 0., 0., 1. / 60., 0).unwrap();
    }

    #[test]
    fn typed_fields_and_events_cross_the_same_memory_boundary_as_guest_code() {
        let mut vm = fixture(
            r#"(module
            (import "mir_v1" "event_count" (func $count (result i32)))
            (import "mir_v1" "event_action" (func $action (param i32 i32 i32) (result i32)))
            (import "mir_v1" "event_part" (func $part (param i32 i32 i32) (result i64)))
            (import "mir_v1" "boolean" (func $bool (param i32 i32 i32 i32) (result i32)))
            (import "mir_v1" "set_boolean" (func $set_bool (param i32 i32 i32 i32 i32)))
            (import "mir_v1" "read_text" (func $text (param i32 i32 i32 i32 i32 i32) (result i32)))
            (import "mir_v1" "set_text" (func $set_text (param i32 i32 i32 i32 i32 i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "Dooropenlabelcopyinteract")
            (func (export "mir_update") (param f32 f32 f32 i32)
                (local $length i32)
                (if (i32.ne (call $count) (i32.const 2)) (then unreachable))
                (if (i32.ne (call $action (i32.const 0) (i32.const 17) (i32.const 8)) (i32.const 0)) (then unreachable))
                (if (i64.ne (call $part (i32.const 1) (i32.const 1) (i32.const 1)) (i64.const 42)) (then unreachable))
                (if (call $bool (i32.const 0) (i32.const 4) (i32.const 4) (i32.const 4)) (then unreachable))
                (call $set_bool (i32.const 0) (i32.const 4) (i32.const 4) (i32.const 4) (i32.const 1))
                (local.set $length (call $text (i32.const 0) (i32.const 4) (i32.const 8) (i32.const 5) (i32.const 32) (i32.const 4096)))
                (call $set_text (i32.const 0) (i32.const 4) (i32.const 13) (i32.const 4) (i32.const 32) (local.get $length))
            ))"#,
        );
        let frame = vm.frame_mut();
        frame.entity = Uuid::from_u128(1);
        frame.actions.push(("interact".into(), false));
        frame.events.extend([
            Event::ActionChanged {
                action: Action::Custom(0),
                pressed: false,
            },
            Event::AchievementUnlocked {
                goal: Uuid::from_u128(42u128 << 64),
            },
        ]);
        frame.components.insert(
            "Door".into(),
            BTreeMap::from([
                ("open".into(), false.into()),
                ("label".into(), "港へ".into()),
                ("copy".into(), "".into()),
            ]),
        );
        vm.call(Callback::System, 0., 0., 1. / 60., 0).unwrap();
        assert_eq!(vm.frame().components["Door"]["open"], true);
        assert_eq!(vm.frame().components["Door"]["copy"], "港へ");
    }

    #[test]
    fn enum_list_resizing_preserves_live_entries_and_resets_the_tail() {
        let mut vm = fixture(
            r#"(module
            (import "mir_v1" "set_len" (func $len (param i32 i32 i32 i32 i32)))
            (import "mir_v1" "set_text_at" (func $set (param i32 i32 i32 i32 i32 i32 i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "Unitmodesrunning")
            (func (export "mir_update") (param f32 f32 f32 i32)
                (call $len (i32.const 0) (i32.const 4) (i32.const 4) (i32.const 5) (local.get 3))
                (if (f32.gt (local.get 0) (f32.const 0)) (then
                    (call $set (i32.const 0) (i32.const 4) (i32.const 4) (i32.const 5)
                        (i32.const 0) (i32.const 9) (i32.const 7))))))"#,
        );
        let frame = vm.frame_mut();
        frame.entity = Uuid::from_u128(1);
        let definition: crate::ComponentDefinition = serde_json::from_value(serde_json::json!({
            "fields": {"modes": {"type": "list", "item": {
                "type": "enum", "options": ["a", "running"]
            }, "max": 2}}
        }))
        .unwrap();
        frame.component_definitions = Rc::new(BTreeMap::from([("Unit".into(), definition)]));
        frame.components.insert(
            "Unit".into(),
            BTreeMap::from([("modes".into(), Value::Array(Vec::with_capacity(2)))]),
        );
        let modes = |vm: &ScriptVm| vm.frame().components["Unit"]["modes"].clone();
        vm.call(Callback::System, 0., 0., 1. / 60., 2).unwrap();
        assert_eq!(modes(&vm), serde_json::json!(["a", "a"]));
        for entry in vm.frame().components["Unit"]["modes"].as_array().unwrap() {
            let Value::String(label) = entry else {
                panic!("missing enum default")
            };
            assert!(label.capacity() >= "running".len());
        }
        vm.call(Callback::System, 1., 0., 1. / 60., 2).unwrap();
        vm.call(Callback::System, 0., 0., 1. / 60., 1).unwrap();
        assert_eq!(modes(&vm), serde_json::json!(["running"]));
        vm.call(Callback::System, 0., 0., 1. / 60., 0).unwrap();
        vm.call(Callback::System, 0., 0., 1. / 60., 1).unwrap();
        assert_eq!(modes(&vm), serde_json::json!(["a"]));
        assert!(vm.call(Callback::System, 0., 0., 1. / 60., 3).is_err());
        assert_eq!(modes(&vm), serde_json::json!(["a"]));
    }

    #[test]
    fn invalid_calls_discard_queued_commands_and_reject_unknown_imports() {
        let mut vm = fixture(
            r#"(module
            (import "mir_v1" "move_by" (func $move (param f32 f32 f32)))
            (func (export "mir_fixed_update") (param f32 f32 f32 i32)
                (call $move (f32.const 1) (f32.const 0) (f32.const 0))
                (call $move (f32.const nan) (f32.const 0) (f32.const 0))))"#,
        );
        assert!(vm.call(Callback::Entity, 0., 0., 1. / 60., 0).is_err());
        assert!(vm.frame().commands.is_empty());
        let bytes = wat::parse_str(r#"(module (import "other" "service" (func)))"#).unwrap();
        assert!(
            VmEngine::new(&ScriptLimits::default())
                .compile(&bytes)
                .unwrap()
                .instantiate()
                .is_err()
        );
    }

    #[test]
    fn the_vm_enforces_memory_and_callback_signature_limits() {
        let engine = VmEngine::new(&ScriptLimits::default());
        for invalid in [
            "(module (memory 64))",
            "(module (func (export \"mir_update\") (result i32) i32.const 0))",
        ] {
            let bytes = wat::parse_str(invalid).unwrap();
            assert!(engine.compile(&bytes).unwrap().instantiate().is_err());
        }
    }

    #[test]
    fn for_module_classifies_user_imports() {
        let inputs = |import: &str, signature: &str| {
            let wat = format!(r#"(module (import "mir_v1" "{import}" (func {signature})))"#);
            VmEngine::new(&ScriptLimits::default())
                .compile(&wat::parse_str(wat).unwrap())
                .unwrap()
                .inputs
        };
        let emit = inputs("user_event_send", "(result i32)");
        assert!(
            emit.user_out && !emit.user_in && !emit.events && !emit.gameplay && !emit.components
        );
        let read = inputs("event_user_number", "(param i32 i32 i32) (result f64)");
        assert!(read.user_in && read.events && !read.user_out && !read.gameplay && !read.actions);
        let other = inputs("event_count", "(result i32)");
        assert!(!other.user_in && !other.user_out);
    }

    fn compile(wat: &str, limits: &ScriptLimits) -> Result<Program, String> {
        VmEngine::new(limits).compile(&wat::parse_str(wat).unwrap())
    }

    #[test]
    fn v1_and_v2_imports_link_together_and_unknown_v2_names_fail() {
        let both = r#"(module
            (import "mir_v1" "move_by" (func (param f32 f32 f32)))
            (import "mir_v2" "tick" (func (result i64)))
            (func (export "mir_fixed_update") (param f32 f32 f32 i32)))"#;
        let program = compile(both, &ScriptLimits::default()).unwrap();
        assert!(program.is_v2);
        program.instantiate().unwrap();
        let unknown = r#"(module (import "mir_v2" "teleport" (func)))"#;
        assert!(
            compile(unknown, &ScriptLimits::default())
                .unwrap()
                .instantiate()
                .is_err()
        );
        let wrong = r#"(module (func (export "mir_event") (param f32 f32 f32 i32)))"#;
        let error = compile(wrong, &ScriptLimits::default())
            .unwrap()
            .instantiate()
            .err()
            .unwrap();
        assert!(error.contains("mir_event"), "{error}");
    }

    #[test]
    fn v2_is_detected_from_an_import_or_a_lifecycle_export_alone() {
        let limits = ScriptLimits::default();
        let import = r#"(module (import "mir_v2" "scene_time" (func (result f32))))"#;
        assert!(compile(import, &limits).unwrap().is_v2);
        let export = r#"(module (func (export "mir_start") (param f32 f32 f32 i32 i32)))"#;
        let program = compile(export, &limits).unwrap();
        assert!(program.is_v2);
        let vm = program.instantiate().unwrap();
        assert!(vm.has_lifecycle(Lifecycle::Start) && !vm.has_lifecycle(Lifecycle::Stop));
        let v1 = r#"(module (import "mir_v1" "move_by" (func (param f32 f32 f32)))
            (func (export "mir_fixed_update") (param f32 f32 f32 i32)))"#;
        assert!(!compile(v1, &limits).unwrap().is_v2);
        let events = r#"(module (func (export "mir_sensor") (param f32 f32 f32 i32 i32)))"#;
        assert!(compile(events, &limits).unwrap().inputs.events);
    }

    #[test]
    fn for_module_classifies_every_v2_import_without_the_fallback() {
        let cases: &[(&str, &str, fn(FrameInputs) -> bool)] = &[
            ("input_action", "(param i32 i32 i32) (result f32)", |i| i.input && i.actions),
            ("input_pointer", "(param i32) (result f32)", |i| i.input),
            ("input_pad", "(param i32 i32) (result f32)", |i| i.input),
            ("input_touch", "(param i32 i32) (result i32)", |i| i.input),
            ("input_text", "(param i32 i32) (result i32)", |i| i.input),
            ("position", "(param i64 i64 i32) (result f32)", |i| {
                i.transforms
            }),
            ("rotation", "(param i64 i64 i32) (result f32)", |i| {
                i.transforms
            }),
            ("scale", "(param i64 i64 i32) (result f32)", |i| {
                i.transforms
            }),
            ("has_transform", "(param i64 i64) (result i32)", |i| {
                i.transforms
            }),
            ("set_position", "(param i64 i64 f32 f32 f32)", |i| {
                i.transforms
            }),
            ("set_rotation", "(param i64 i64 f32 f32 f32 f32)", |i| {
                i.transforms
            }),
            ("set_scale", "(param i64 i64 f32 f32 f32)", |i| i.transforms),
            ("teleport_kinematic", "(param i64 i64 f32 f32 f32)", |i| i.transforms),
            ("apply_force", "(param i64 i64 f32 f32)", |i| !i.transforms),
            ("apply_impulse", "(param i64 i64 f32 f32)", |i| !i.transforms),
            ("raycast_hit", "(param f32 f32 f32 f32 i32 i32) (result i32)", |i| i.world_read),
            ("shape_cast", "(param i32 f32 f32 f32 f32 f32 f32 f32 i32 i32) (result i32)", |i| i.world_read),
            ("overlap_shape_into", "(param i32 f32 f32 f32 f32 f32 i32 i32 i32) (result i32)", |i| i.world_read),
            ("overlap_shape", "(param i32 f32 f32 f32 f32 f32 i32 i32) (result i32)", |i| i.world_read),
            ("event_contact", "(param i32 i32) (result i32)", |i| i.events && !i.world_read),
            ("query_begin", "(param i32 i32) (result i32)", |i| i.query),
            ("query_entity", "(param i32 i32) (result i64)", |i| i.query),
            (
                "has_field",
                "(param i64 i64 i32 i32 i32 i32) (result i32)",
                |i| i.world_store,
            ),
            (
                "field_number",
                "(param i64 i64 i32 i32 i32 i32) (result f64)",
                |i| i.world_store,
            ),
            (
                "field_boolean",
                "(param i64 i64 i32 i32 i32 i32) (result i32)",
                |i| i.world_store,
            ),
            (
                "field_vec2",
                "(param i64 i64 i32 i32 i32 i32 i32) (result f64)",
                |i| i.world_store,
            ),
            (
                "field_color",
                "(param i64 i64 i32 i32 i32 i32 i32) (result f64)",
                |i| i.world_store,
            ),
            (
                "set_field_number",
                "(param i64 i64 i32 i32 i32 i32 f64)",
                |i| i.world_store,
            ),
            (
                "set_field_boolean",
                "(param i64 i64 i32 i32 i32 i32 i32)",
                |i| i.world_store,
            ),
            (
                "set_field_vec2",
                "(param i64 i64 i32 i32 i32 i32 f64 f64)",
                |i| i.world_store,
            ),
            (
                "set_field_color",
                "(param i64 i64 i32 i32 i32 i32 f64 f64 f64 f64)",
                |i| i.world_store,
            ),
            ("set_visible", "(param i64 i64 i32)", |i| i.presentation),
            ("tick", "(result i64)", |i| !i.transforms && !i.random),
            ("scene_time", "(result f32)", |i| !i.transforms && !i.random),
            ("random_u32", "(result i32)", |i| i.random),
            (
                "set_animation_state",
                "(param i64 i64 i32 i32) (result i32)",
                |i| i.presentation,
            ),
            (
                "animation_state_is",
                "(param i64 i64 i32 i32) (result i32)",
                |i| i.presentation,
            ),
            ("set_tint", "(param i64 i64 f32 f32 f32 f32)", |i| {
                i.presentation
            }),
            ("tint", "(param i64 i64 i32) (result f32)", |i| {
                i.presentation
            }),
            ("set_ui_text", "(param i64 i64 i32 i32) (result i32)", |i| {
                i.presentation && i.text_commands
            }),
            ("clear_ui_text", "(param i64 i64)", |i| i.presentation),
            ("camera_follow", "(param i64 i64)", |i| i.presentation),
            ("camera_zoom", "(param f32)", |i| i.presentation),
            ("camera_set_effects", "(param i64 i64 f32 f32 f32 f32 i32)", |i| i.presentation),
            ("rumble", "(param i32 f32 f32 i32) (result i32)", |i| !i.input && !i.sound),
            ("play_sound", "(param i64 i64 f32) (result i32)", |i| {
                i.sound
            }),
            ("time_scale", "(result f32)", |i| i.time),
            ("set_time_scale", "(param f32) (result i32)", |i| i.time),
            (
                "timer_start",
                "(param i32 i32 i64 i64 i32) (result i32)",
                |i| i.time,
            ),
            (
                "timer_cancel",
                "(param i32 i32 i64 i64) (result i32)",
                |i| i.time,
            ),
            (
                "timer_remaining",
                "(param i32 i32 i64 i64) (result i64)",
                |i| i.time,
            ),
            ("tween_begin", "(param i64 i64 i32 i32 i32 i32)", |i| {
                i.time && i.world_store
            }),
            ("tween_field", "(param i32 i32 i32 i32)", |i| i.time),
            ("tween_from", "(param f32 f32 f32 f32)", |i| i.time),
            ("tween_to", "(param f32 f32 f32 f32)", |i| i.time),
            ("tween_commit", "(result i32)", |i| i.time),
            (
                "tween_stop",
                "(param i64 i64 i32 i32 i32 i32 i32) (result i32)",
                |i| i.time,
            ),
            ("scene_load", "(param i64 i64) (result i64)", |i| !i.spawn),
            ("scene_unload", "(param i64) (result i32)", |i| !i.spawn),
            ("scene_loaded", "(param i64 i64) (result i64)", |i| !i.spawn),
            ("game_paused", "(result i32)", |i| !i.time),
            ("set_game_paused", "(param i32) (result i32)", |i| !i.time),
            ("entity_persistent", "(param i64 i64) (result i32)", |i| {
                !i.world_store
            }),
        ];
        for (name, signature, expected) in cases {
            let wat = format!(r#"(module (import "mir_v2" "{name}" (func {signature})))"#);
            let program = compile(&wat, &ScriptLimits::default()).unwrap();
            let inputs = program.inputs;
            // The conservative fallback turns on every v1 input.
            assert!(
                inputs.actions == (*name == "input_action")
                    && inputs.input == input::is_import(name)
                    && inputs.gameplay == is_physics_query(name)
                    && !inputs.user_out,
                "{name}"
            );
            assert!(expected(inputs), "{name}");
            program
                .instantiate()
                .unwrap_or_else(|error| panic!("{name}: {error}"));
        }
        // A time import with the wrong signature, or a name that is not registered, fails
        // to link.
        for wat in [
            r#"(module (import "mir_v2" "timer_start" (func (param i32 i32) (result i32))))"#,
            r#"(module (import "mir_v2" "timer_pause" (func)))"#,
            r#"(module (import "mir_v2" "scene_load" (func (param i64) (result i64))))"#,
        ] {
            let program = compile(wat, &ScriptLimits::default()).unwrap();
            assert!(program.instantiate().is_err(), "{wat}");
        }
    }

    #[test]
    fn project_limits_bound_fuel_memory_and_commands() {
        let spin = r#"(module (func (export "mir_fixed_update") (param f32 f32 f32 i32)
            (local $i i32)
            (loop $l (local.set $i (i32.add (local.get $i) (i32.const 1)))
                (br_if $l (i32.lt_u (local.get $i) (i32.const 100000))))))"#;
        let default = ScriptLimits::default();
        let mut vm = compile(spin, &default).unwrap().instantiate().unwrap();
        assert!(vm.call(Callback::Entity, 0., 0., 0., 0).is_err());
        let raised = ScriptLimits {
            fuel_per_callback: crate::MAX_SCRIPT_FUEL,
            ..default
        };
        let mut vm = compile(spin, &raised).unwrap().instantiate().unwrap();
        vm.call(Callback::Entity, 0., 0., 0., 0).unwrap();

        // 32 pages = 2 MiB; growing by one more page fails unless the limit allows it.
        let grow = r#"(module (memory (export "memory") 32)
            (global $got (mut i32) (i32.const 0))
            (func (export "mir_fixed_update") (param f32 f32 f32 i32)
                (if (i32.eq (memory.grow (i32.const 1)) (i32.const -1)) (then unreachable))))"#;
        let mut vm = compile(grow, &default).unwrap().instantiate().unwrap();
        assert!(vm.call(Callback::Entity, 0., 0., 0., 0).is_err());
        let bigger = ScriptLimits {
            memory_bytes: 4 * 1024 * 1024,
            ..default
        };
        let mut vm = compile(grow, &bigger).unwrap().instantiate().unwrap();
        vm.call(Callback::Entity, 0., 0., 0., 0).unwrap();

        let flood = r#"(module (import "mir_v1" "move_by" (func $move (param f32 f32 f32)))
            (func (export "mir_fixed_update") (param f32 f32 f32 i32) (local $i i32)
                (loop $l
                    (call $move (f32.const 0) (f32.const 0) (f32.const 0))
                    (local.set $i (i32.add (local.get $i) (i32.const 1)))
                    (br_if $l (i32.lt_u (local.get $i) (i32.const 300))))))"#;
        let mut vm = compile(flood, &default).unwrap().instantiate().unwrap();
        vm.frame_mut().entity = Uuid::from_u128(1);
        let error = vm.call(Callback::Entity, 0., 0., 0., 0).unwrap_err();
        assert!(error.contains("capacity"), "{error}");
        let more = ScriptLimits {
            commands_per_callback: 512,
            ..default
        };
        let mut vm = compile(flood, &more).unwrap().instantiate().unwrap();
        vm.frame_mut().entity = Uuid::from_u128(1);
        vm.call(Callback::Entity, 0., 0., 0., 0).unwrap();
        assert_eq!(vm.frame().commands.len(), 300);
    }

    #[test]
    fn ui_text_reports_a_full_arena_instead_of_trapping() {
        let wat = r#"(module
            (import "mir_v2" "set_ui_text" (func $text (param i64 i64 i32 i32) (result i32)))
            (memory (export "memory") 1)
            (func (export "mir_fixed_update") (param f32 f32 f32 i32) (local $i i32) (local $ok i32)
                (loop $l
                    (local.set $ok (call $text (i64.const 0) (i64.const 0) (i32.const 0) (i32.const 256)))
                    (if (i32.eqz (local.get $ok)) (then (return)))
                    (local.set $i (i32.add (local.get $i) (i32.const 1)))
                    (br_if $l (i32.lt_u (local.get $i) (i32.const 32))))
                unreachable))"#;
        let mut vm = compile(wat, &ScriptLimits::default())
            .unwrap()
            .instantiate()
            .unwrap();
        let id = Uuid::from_u128(5);
        let mut index = BTreeMap::new();
        let mut pool = crate::storage::GenerationalPool::new(1);
        index.insert(id, pool.insert(id).unwrap());
        vm.frame_mut().entity = id;
        vm.frame_mut().scene = Some(Rc::new(ScriptScene {
            index,
            slots: vec![SceneSlot {
                id,
                camera: false,
                ui: true,
                sound: false,
                color: None,
                states: Vec::new(),
                body: false,
                light: false,
            }],
            two_dimensional: true,
            definitions: Rc::default(),
            prefabs: Vec::new(),
            persistent: Rc::from([]),
            textures: Vec::new(),
        }));
        vm.call(Callback::Entity, 0., 0., 0., 0).unwrap();
        // 4096 bytes hold sixteen 256-byte captions; the seventeenth returns 0.
        assert_eq!(vm.frame().commands.len(), 16);
        assert_eq!(vm.frame().text.len(), TEXT_ARENA_BYTES);
    }

    #[test]
    fn pcg32_streams_are_reproducible_and_seed_dependent() {
        let mut a = Rng::new(42);
        let mut b = Rng::new(42);
        let mut c = Rng::new(43);
        let first: Vec<u32> = (0..8).map(|_| a.next()).collect();
        assert_eq!(first, (0..8).map(|_| b.next()).collect::<Vec<_>>());
        assert_ne!(first, (0..8).map(|_| c.next()).collect::<Vec<_>>());
    }
}
