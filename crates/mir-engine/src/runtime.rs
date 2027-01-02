//! Play-mode runtime: builds a running world from a project and advances it one fixed tick
//! at a time from player input, then produces scene snapshots for presentation.
mod particles;
mod particle_pool;
use particles::{DashState, add_particles};
mod listener;
mod physics;
mod player_pads;
mod rapier;
pub use rapier::world::queries::{MAX_OVERLAPS, QueryHit, QueryShape};
/// Geometric tile contact sampled from a physics v2 character's live collider.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct TileContact {
    /// Identity of the contacted merged run, scoped to the active scene.
    pub run: crate::tilemap::GroundRunId,
    /// Contact point on the tile run, in world units.
    pub point: [f32; 2],
    /// Unit normal outward from the tile toward the character.
    pub normal: [f32; 2],
    /// Signed separation in world units. Negative values indicate penetration.
    pub distance: f32,
}
mod pressure_plates;
pub mod door_sequence;
pub mod navigation;
#[cfg(test)]
use crate::fields::collider_size;
mod components;
pub(crate) mod debug;
pub mod events;
mod direction;
mod logic_graph;
pub mod exposure_trace;
#[cfg(test)]
mod exposure_events;
pub mod checkpoint;
mod progress;
mod scripts;
pub(crate) mod spawn;
pub(crate) mod gameplay;
pub(crate) mod time;
pub(crate) mod session;
#[cfg(test)]
pub(crate) use gameplay::COMMAND_CAPACITY;
pub mod schedule;
mod pressure;
pub use pressure::{CapacityFault, PoolPressure};
use crate::script_vm::{Callback, ScriptCommand as Command, ScriptVm};
use crate::{scene::*, storage::*};
use crate::input::InputFrame;
pub(crate) use components::{ComponentSpares, Components, reset_fields};
use scripts::ScriptLoader;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Player input for one tick, also recorded in replay checkpoints.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Input {
    /// Horizontal movement axis, -1 (left) to 1 (right); NaN reads as 0 and larger values are clamped.
    pub move_x: f32,
    /// Vertical movement axis, -1 (down) to 1 (up); NaN reads as 0 and larger values are clamped.
    pub move_y: f32,
    /// Whether jump is held; a jump starts when it changes from released to held.
    pub jump: bool,
    /// Whether dash is held. Defaults to false.
    #[serde(default)]
    pub dash: bool,
    /// Names of input actions held this tick. Defaults to none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<String>,
    /// UI button clicked this tick, if any. Defaults to none.
    #[serde(default)]
    pub clicked_button: Option<Uuid>,
    /// Indexed sample when the trace reader bridges a v2 segment to a legacy validator.
    /// The named wire format never accepts indexed fields.
    #[serde(skip)]
    pub frame: Option<Box<InputFrame>>,
}
/// Input routing decisions for a live host, based on the current scene and menu state.
///
/// Recorded input and debugger stepping have their own scheduling rules; this value
/// never changes the behavior of [`Runtime::step_frame`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LiveInputPolicy {
    /// Route navigation to the menu instead of gameplay bindings.
    pub capture_navigation: bool,
    /// Whether an ordinary live update should advance simulation.
    pub advance_simulation: bool,
}

/// Importance of a diagnostic returned by the engine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticSeverity {
    /// A bounded operation was refused or degraded and the run can be validated.
    Notice,
    /// A script, scene or other required part of the run failed validation.
    #[default]
    Error,
}

/// A script, scene or runtime diagnostic reported to the author.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Diagnostic {
    /// Severity. Diagnostics from before severity was serialized default to errors.
    #[serde(default)]
    pub severity: DiagnosticSeverity,
    /// Affected entity, or `None` for world-level diagnostics.
    pub entity: Option<Uuid>,
    /// Script module path or a short label such as `scene graph`.
    pub file: String,
    /// Human-readable explanation.
    pub message: String,
}
impl Diagnostic {
    /// Whether this diagnostic fails an automated validation run.
    pub fn is_error(&self) -> bool {
        self.severity == DiagnosticSeverity::Error
    }
}

impl std::fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.file)?;
        if let Some(entity) = self.entity {
            write!(f, " [{entity}]")?;
        }
        write!(f, ": {}", self.message)
    }
}
struct Instance {
    script: ScriptVm,
    path: String,
    enabled: bool,
    /// Runs while the game is paused by a `set_paused` command.
    while_paused: bool,
    /// Failed calls of a `mir_v2` script.
    traps: scripts::Traps,
    /// Whether the entity is in the world: always for authored entities, while live for
    /// spawned instances.
    active: bool,
    /// Whether `on_start` is still due.
    pending_start: bool,
}

struct SystemInstance {
    matches: Vec<EntityId>,
    membership_revision: Option<u64>,
    definition: SystemDefinition,
    script: ScriptVm,
    enabled: bool,
    /// Failed calls of a `mir_v2` script.
    traps: scripts::Traps,
    /// Whether the start pass has visited this system: in the world's first tick, or the
    /// first tick it may run while the game is paused.
    started: bool,
}

pub(crate) fn input_axis(value: f32) -> f32 {
    if value.is_nan() {
        0.
    } else {
        value.clamp(-1., 1.)
    }
}

const ENTITY_CALLBACK: &str = "on_fixed_update";
const SYSTEM_CALLBACK: &str = "on_update";

/// Compiles every Rust script module in the project and reports those that fail, including
/// modules that export neither the callback their role needs (`on_fixed_update` for entity
/// scripts, `on_update` for enabled system scripts) nor a lifecycle callback, and modules on
/// spawnable prefabs whose state cannot be reset for reuse.
pub fn validate_scripts(project: &Project) -> Vec<Diagnostic> {
    // Persistent nodes and the entities of additive scenes enter worlds through reserved
    // rows, like spawned prefab nodes, so their scripts must be resettable too.
    let persistent: BTreeSet<Uuid> = crate::scene_graph::persistent_sets(project)
        .into_iter()
        .flat_map(|set| set.ids)
        .collect();
    let additive: BTreeSet<Uuid> = project
        .flow
        .additive
        .iter()
        .flat_map(|set| &set.scenes)
        .copied()
        .collect();
    let (persistent, additive) = (&persistent, &additive);
    let spawn_scripts: BTreeSet<_> = project
        .prefabs
        .values()
        .filter(|prefab| prefab.spawnable())
        .flat_map(|prefab| &prefab.entities)
        .chain(project.scenes().flat_map(|scene| {
            let whole = additive.contains(&scene.id);
            scene
                .entities
                .iter()
                .filter(move |entity| whole || persistent.contains(&entity.id))
        }))
        .filter_map(|entity| entity.script.as_ref())
        .collect();
    let entity_scripts: BTreeSet<_> = project
        .scenes()
        .flat_map(|s| &s.entities)
        .filter_map(|entity| entity.script.as_ref())
        .chain(spawn_scripts.iter().copied())
        .collect();
    let system_scripts: BTreeSet<_> = project
        .systems
        .iter()
        .filter(|system| system.enabled)
        .map(|system| &system.script)
        .collect();
    let mut diagnostics = Vec::new();
    let rust = ScriptLoader::new(&project.settings.script_limits);
    for (path, encoded) in &project.rust_modules {
        if let Err(message) = rust.validate(
            encoded,
            entity_scripts.contains(path),
            system_scripts.contains(path),
            spawn_scripts.contains(path),
        ) {
            diagnostics.push(Diagnostic {
                severity: DiagnosticSeverity::Error,
                entity: None,
                file: path.clone(),
                message,
            });
        }
    }
    diagnostics
}

const MAX_LOAD: f32 = 1_000_000.;

pub(crate) fn valid_force(vector: [f32; 2]) -> bool {
    vector.into_iter().all(|component| component.abs() <= MAX_LOAD)
}

struct MovingBody {
    flip_x: bool,
    flip_y: bool,
    pivot: [f32; 2],
    handle: EntityId,
    body: Option<RigidBody2D>,
    size: Option<[f32; 3]>,
    speed: f32,
}
struct PlatformState {
    motion: crate::motion::MotionState,
    jump: physics::JumpState,
    animation: Option<crate::motion::MotionClips>,
    jump_speed: f32,
    fall_limit: f32,
    spawn: [f32; 3],
    grounded: bool,
}
struct GoalState {
    actor_size: [f32; 3],
    target: EntityId,
    id: Uuid,
    size: [f32; 3],
    label: Option<EntityId>,
    reached: bool,
}
struct FixedCollider {
    handle: EntityId,
    size: [f32; 3],
    restitution: f32,
    friction: f32,
}
struct HiddenPresentation {
    index: usize,
    visual: Option<Visual>,
    ui: Option<UiControl>,
}

/// RGBA color drawn for a focused UI button.
pub const FOCUSED_BUTTON_COLOR: [f32; 4] = [0.15, 0.32, 0.64, 1.];

/// ID of the restart button the runtime shows after a pressure plate room is won.
pub const ROOM_RESTART_CONTROL: Uuid = Uuid::from_u128(0xa55e_5182_a385_45c3_a741_0000_0002_0000);

/// Reuses the authored scene and the transient particle buffer across presented frames.
#[derive(Default)]
pub struct PresentationFrame {
    world: Option<Uuid>,
    scene: Option<Scene>,
    particles: Vec<Entity>,
    hidden: Vec<HiddenPresentation>,
    /// Component entries of entities that lost a component, for entities that gain one.
    component_spares: ComponentSpares,
    extras: PresentationExtras,
}
#[derive(Default)]
struct PresentationExtras {
    sparks: Vec<Entity>,
    drawn_sparks: std::ops::Range<usize>,
    restart: Option<Entity>,
    drew_restart: bool,
    graphics_api: Option<crate::authoring::GraphicsApiPanel>,
    pooled_sprites: usize,
}

fn restart_button() -> Entity {
    let mut button =
        Entity::ui_control_with_id(ROOM_RESTART_CONTROL, crate::UiKind::Button, [0.; 3]);
    button.ui.as_mut().unwrap().caption = String::with_capacity("もう一度プレイ".len());
    button.visual.as_mut().unwrap().color = [0.16, 0.19, 0.22, 0.96];
    button
}

impl PresentationFrame {
    /// Last presented scene, independent of subsequent changes to the runtime.
    /// A consumer can own the frame and return it for the next update.
    pub fn scene(&self) -> Option<&Scene> {
        self.scene.as_ref()
    }

    /// Transient particle rows from the last refreshed presentation, or an empty slice.
    /// These rows are transported separately when the renderer is in another process.
    pub fn particle_draws(&self) -> &[ParticleDraw] {
        self.scene.as_ref().map_or(&[], |scene| scene.particle_draws.as_slice())
    }

    /// Refreshes the presentation copy of `runtime`'s scene for `view` and returns it.
    pub fn update<'a>(&'a mut self, runtime: &Runtime, view: &crate::camera::View) -> &'a Scene {
        self.update_mut(runtime, view)
    }

    /// Same as [`PresentationFrame::update`], returning the scene mutably.
    pub fn update_mut<'a>(
        &'a mut self,
        runtime: &Runtime,
        view: &crate::camera::View,
    ) -> &'a mut Scene {
        self.update_mut_with_graphics_api(runtime, view, None)
    }

    /// Adds the native player's graphics choices to the presentation copy.
    pub fn update_mut_with_graphics_api<'a>(
        &'a mut self,
        runtime: &Runtime,
        view: &crate::camera::View,
        graphics_api: Option<crate::authoring::GraphicsApiPanel>,
    ) -> &'a mut Scene {
        self.extras.graphics_api = graphics_api;
        if self.world != Some(runtime.entity_ids.world()) {
            self.world = Some(runtime.entity_ids.world());
            self.scene = Some(runtime.authored.clone());
            self.component_spares = ComponentSpares::default();
            let spark_count = runtime
                .authored
                .entities
                .iter()
                .filter_map(|entity| entity.door_sequence.as_ref())
                .map(|track| usize::from(track.particles))
                .sum::<usize>();
            self.extras.drawn_sparks = 0..0;
            self.extras
                .sparks
                .resize_with(spark_count, door_sequence::DoorSequences::spark);
            self.extras.drew_restart = false;
            self.extras.restart = runtime
                .puzzle
                .can_restart(&runtime.goals)
                .then(restart_button);
            let entities = &mut self.scene.as_mut().unwrap().entities;
            // Cloning authored text drops the spare capacity needed by script overrides.
            for ((handle, _), entity) in runtime.transforms.iter().zip(entities.iter_mut()) {
                if let Some(ui) = &mut entity.ui
                    && let Some((_, text)) = runtime.overrides.captions.get(handle)
                {
                    ui.caption
                        .reserve_exact(text.capacity().saturating_sub(ui.caption.len()));
                }
            }
            self.extras.pooled_sprites = runtime.gameplay.prepare_presentation(entities);
            entities.reserve(
                runtime.particle_ids.len()
                    + spark_count
                    + usize::from(self.extras.restart.is_some()),
            );
            // Reserved spawn rows start with their template's component maps, so a row
            // entering the world writes its values in place.
            for (offset, template) in runtime.row_templates.iter().enumerate() {
                entities[runtime.authored_count + offset]
                    .components
                    .clone_from(&template.components);
            }
            if runtime.component_spares.is_ready() {
                // Build live maps once and keep the template of each dormant row.
                runtime.components.write_snapshot(entities, &mut self.component_spares);
                self.component_spares = runtime.components.prepare_maps(
                    &runtime.component_definitions,
                    entities.iter_mut().map(|entity| &mut entity.components),
                );
            }
            self.hidden.clear();
            // Each row is hidden at most once per frame.
            self.hidden.reserve(runtime.authored.entities.len());
            self.particles.clear();
            self.particles.reserve(runtime.particle_ids.len());
            self.scene.as_mut().unwrap().particle_draws.reserve(runtime.particle_draw_capacity());
        }
        let scene = self.scene.as_mut().unwrap();
        if self.extras.drew_restart
            && scene
                .entities
                .last()
                .is_some_and(|e| e.id == ROOM_RESTART_CONTROL)
        {
            self.extras.restart = scene.entities.pop();
        }
        let sparks = std::mem::take(&mut self.extras.drawn_sparks);
        if sparks.end <= scene.entities.len() {
            self.extras.sparks.extend(scene.entities.drain(sparks));
        }
        let authored_count = runtime.authored.entities.len();
        scene.entities.truncate(authored_count + self.extras.pooled_sprites);
        for saved in self.hidden.drain(..) {
            scene.entities[saved.index].visual = saved.visual;
            scene.entities[saved.index].ui = saved.ui;
        }
        runtime.write_snapshot(
            scene,
            Some(&mut self.particles),
            Some(&mut self.hidden),
            &mut self.component_spares,
        );
        runtime.gameplay.present(&mut scene.entities[authored_count..authored_count + self.extras.pooled_sprites]);
        runtime.present(scene, view, None, &mut self.extras);
        scene
    }
}
pub(crate) struct CachedScene {
    world: Runtime,
    visited: bool,
}

#[derive(Clone, Copy)]
struct SecondaryCamera {
    owner: Uuid,
    target: EntityId,
    settings: crate::camera::Camera2D,
    state: crate::camera::FollowState,
}

/// Owns component storage for one running game.
pub struct Runtime {
    project_id: Uuid,
    /// State the play session carries from one scene world to the next.
    session: session::Session,
    /// IDs of every persistent node of the project, sorted.
    persistent: std::rc::Rc<[Uuid]>,
    /// The running tick is paused by a `set_paused` command; set by the `clock` system.
    game_paused: bool,
    scene_name: std::sync::Arc<str>,
    puzzle: pressure_plates::Puzzle,
    door_sequences: door_sequence::DoorSequences,
    direction: direction::Direction,
    logic: logic_graph::Logic,
    /// Time scale, clocks, timers and tweens of this scene world.
    time: time::Time,
    gameplay: gameplay::Gameplay,
    rapier: Option<Box<rapier::Props>>,
    /// Physics model of the project (`settings.physics.version`).
    physics: crate::PhysicsVersion,
    /// World acceleration per unit of the legacy per-body gravity value.
    gravity_factor: [f32; 2],
    /// The Rapier world of a physics v2 project; `None` under v1.
    physics_v2: Option<Box<rapier::world::PhysicsV2>>,
    navigation: navigation::Navigation,
    /// Player-facing settings panel state.
    pub options: crate::authoring::GameOptions,
    localization: crate::localization::Catalog,
    /// Count of scene switches since the runtime was created, incremented on each scene entry.
    pub scene_generation: u64,
    telemetry: debug::Telemetry,
    control_hints: [String; 3],
    /// Gameplay events produced by the latest tick.
    pub events: events::TickEvents,
    last_input: InputFrame,
    pointer_world: Option<[f32; 2]>,
    /// Device samples the project's scripts can read; see [`Runtime::observed_frame`].
    device_reads: scripts::DeviceReads,
    player_pads: Option<Box<player_pads::PlayerPads>>,
    dashes: SparseSet<DashState>,
    platformers: SparseSet<PlatformState>,
    goals: SparseSet<GoalState>,
    authored: Scene,
    tile_bindings: Vec<Option<crate::tile_animation::TileDefinition>>,
    particle_ids: Vec<Uuid>,
    particle_pools: Vec<(usize, particle_pool::ParticlePool)>,
    switches: BTreeMap<Uuid, crate::effects::GraphicsEffect>,
    graphics: crate::effects::Graphics2D,
    entity_ids: GenerationalPool<Uuid>,
    entity_index: BTreeMap<Uuid, EntityId>,
    membership_revision: u64,
    velocities: SparseSet<[f32; 2]>,
    transforms: SparseSet<Transform>,
    components: Components,
    component_drafts: Vec<ComponentValues>,
    /// Entries of component drafts that lost a component, for drafts that gain one.
    component_spares: ComponentSpares,
    moving: Vec<MovingBody>,
    fixed: Vec<FixedCollider>,
    water_sprites: Vec<(EntityId, [f32; 2])>,
    water_areas: Vec<crate::fields::WaterArea>,
    fields: Vec<(EntityId, crate::fields::PhysicsField2D)>,
    field_world: Vec<(glam::Mat4, crate::fields::PhysicsField2D)>,
    followed: Option<(EntityId, crate::camera::FollowState)>,
    animators: SparseSet<crate::animation::Animator>,
    // Reserved spawn rows share the same immutable marker layout across respawns.
    exposure_events: BTreeMap<usize, Vec<Vec<Option<u16>>>>,
    exposure_canvases: std::collections::BTreeMap<Uuid, [u32; 2]>,
    contacts: SparseSet<physics::Contact>,
    acoustics: crate::acoustics::Acoustics,
    listener: Option<EntityId>,
    /// Strongest echo of the physics fields containing the audio listener, 0 outside them.
    pub listener_echo: f32,
    tile_colliders: Vec<([f32; 3], [f32; 2], f32, f32)>,
    collision_scratch: Vec<([f32; 3], [f32; 2], f32, f32)>,
    collision_groups: Vec<crate::gameplay::EntitySettings>,
    parents: SparseSet<EntityId>,
    victory_visibility: SparseSet<bool>,
    jump_down: bool,
    instances: Vec<(EntityId, Uuid, Instance)>,
    systems: Vec<SystemInstance>,
    component_definitions: BTreeMap<String, ComponentDefinition>,
    /// Errors and notices reported since the scene started.
    pub diagnostics: Vec<Diagnostic>,
    pressure: pressure::Pressure,
    elapsed: f32,
    /// Presentation values `mir_v2` scripts set.
    overrides: crate::script_vm::ScriptOverrides,
    /// Scene facts for `mir_v2` scripts; `None` when no loaded script uses `mir_v2`.
    script_scene: Option<std::rc::Rc<crate::script_vm::ScriptScene>>,
    script_limits: ScriptLimits,
    /// Whether a loaded script starts sound cues.
    script_sounds: bool,
    /// Script sound cues the running tick still allows.
    script_sounds_left: u32,
    // Presentation only: last successful request per slot in the current tick.
    rumble: [Option<crate::input::RumbleRequest>; crate::input::PAD_SLOTS],
    /// Spawn slots of the project's spawnable prefabs; `None` when it spawns nothing.
    spawner: Option<Box<spawn::Spawner>>,
    /// Handle of every row, authored entities first, then the reserved spawn rows.
    row_handles: Vec<EntityId>,
    /// Activation data of each reserved spawn row.
    row_templates: Vec<spawn::RowTemplate>,
    /// Number of authored entities; reserved spawn rows follow them.
    authored_count: usize,
    /// Sorted IDs of every prefab of the project, spawnable or not.
    prefab_ids: Vec<Uuid>,
    /// Parent changes that take effect at the next tick boundary, in request order.
    pending_parent: Vec<(Uuid, Option<Uuid>)>,
    /// Authored parent of each authored row, restored when the world rewinds.
    authored_parents: Vec<Option<Uuid>>,
    /// Whether a parent change or despawn moved an authored row since the world started.
    parents_moved: bool,
    /// Whether this world has reported a full parent change queue.
    parent_overflow: bool,
    /// Whether this world has reported an additive scene request its base does not declare.
    scene_refusal_reported: bool,
    /// Length of `diagnostics` when the running tick started; a scene change during the
    /// tick moves the later ones into the entered world.
    tick_diagnostics: usize,
    /// Index in `instances` of the first script of a spawn row; spawn row scripts follow
    /// the authored entity scripts in row order.
    spawn_instances: usize,
    /// Index in `instances` of each spawn row's script, `u32::MAX` for rows without one.
    row_instance: Vec<u32>,
    /// Seed of the scene world's random streams.
    script_seed: u64,
    /// Component storage as the world was built, restored when the world is reused.
    authored_components: Components,
    /// The default camera for the current live scene rows. Scripts can override the follow.
    authored_camera: Option<(EntityId, f32, Option<f32>)>,
    authored_camera_id: Option<Uuid>,
    secondary_cameras: [Option<SecondaryCamera>; crate::camera::MAX_SCREEN_CAMERAS - 1],
    camera_follow_scripted: bool,
    /// Whether the world can return to its freshly built state in place (see
    /// [`Runtime::prepare_deployment`]): it loaded without diagnostics and every script can
    /// be reset.
    reusable: bool,
}

impl Runtime {
    /// Validates `project` and starts play at the flow's loading scene (switching to the start
    /// scene 0.5 s later) or start scene when set, or at the current scene otherwise.
    pub fn new(project: &Project) -> Result<Self, String> {
        project.validate()?;
        if !project.flow.has_routing() {
            return Self::from_single_scene(project);
        }
        let mut catalog = Box::new(project.clone());
        let pending = catalog
            .flow
            .start_loading
            .and(catalog.flow.start)
            .map(|id| (id, 0.5));
        if let Some(id) = catalog.flow.start_loading.or(catalog.flow.start) {
            catalog.select_scene(id)?;
        }
        let mut runtime = Self::build_scene(&catalog)?;
        runtime
            .session
            .enter(session::scene_index(&catalog, catalog.scene.id), false);
        runtime.session.pending_scene = pending;
        runtime.session.router = Some(catalog);
        Ok(runtime)
    }
    /// Start a disposable editor preview at the authored scene, retaining its outgoing links.
    pub fn from_current_scene(project: &Project) -> Result<Self, String> {
        project.validate()?;
        let mut runtime = Self::build_scene(project)?;
        runtime
            .session
            .enter(session::scene_index(project, project.scene.id), false);
        if project.flow.has_routing() {
            runtime.session.router = Some(Box::new(project.clone()));
        } else if runtime.puzzle.can_restart(&runtime.goals) {
            runtime.session.room_restart = Some(Box::new(project.clone()));
        }
        Ok(runtime)
    }

    fn from_single_scene(project: &Project) -> Result<Self, String> {
        let mut runtime = Self::build_scene(project)?;
        runtime
            .session
            .enter(session::scene_index(project, project.scene.id), false);
        if runtime.puzzle.can_restart(&runtime.goals) {
            runtime.session.room_restart = Some(Box::new(project.clone()));
        }
        Ok(runtime)
    }

    /// Current acoustic mix heard at the audio listener.
    pub fn listener_mix(&self) -> &crate::acoustics::ListenerMix {
        &self.acoustics.mix
    }
    /// Distance in world units from the audio listener (the world origin when there is none) to
    /// the sound entity `id`; 0 when the entity is not a sound in the active scene.
    pub fn sound_distance(&self, id: Uuid) -> f32 {
        self.sound_offset(id).length()
    }
    #[cfg(all(feature = "native-audio", not(target_arch = "wasm32")))]
    pub(crate) fn sound_time(&self) -> f32 {
        self.elapsed
    }
    fn sound_handle(&self, id: Uuid) -> Option<EntityId> {
        self.resolve(id)
            .filter(|handle| self.authored.entities[handle.slot()].sound.is_some())
    }
    pub(crate) fn sound_offset(&self, id: Uuid) -> glam::Vec2 {
        let Some(emitter) = self.sound_handle(id) else {
            return glam::Vec2::ZERO;
        };
        let listener = self
            .listener
            .map_or(glam::Vec2::ZERO, |h| self.world_position(h));
        self.world_position(emitter) - listener
    }
    fn entity_handle(&self, id: Uuid) -> Option<EntityId> {
        self.resolve(id)
    }

    /// Adds a world-space force at the centre of mass for the next active physics
    /// step. Reapply each tick for sustained thrust. Returns false for non-finite
    /// values, components outside ±1e6, or anything except an active v2 dynamic
    /// non-player body. The net force is limited to ±1e6 per component at the step.
    /// Hosts recording a checkpoint should record [`checkpoint::Action::ApplyForce`]
    /// on success, in the same order as their tick inputs.
    pub fn apply_force(&mut self, id: Uuid, force: [f32; 2]) -> bool {
        let Some(entity) = self.entity_handle(id) else { return false };
        self.physics_v2.as_deref_mut().is_some_and(|p| p.apply_force(entity, force))
    }

    /// Adds a world-space impulse at the centre of mass for the next active
    /// physics step. It changes momentum independently of the step duration.
    /// The target and value restrictions are the same as [`Self::apply_force`].
    /// Impulses and forces are accumulated and limited independently.
    /// Hosts recording a checkpoint should record [`checkpoint::Action::ApplyImpulse`]
    /// on success, in the same order as their tick inputs.
    pub fn apply_impulse(&mut self, id: Uuid, impulse: [f32; 2]) -> bool {
        let Some(entity) = self.entity_handle(id) else { return false };
        self.physics_v2.as_deref_mut().is_some_and(|p| p.apply_impulse(entity, impulse))
    }

    /// World-space XY position of an entity in the active scene.
    pub fn entity_position_2d(&self, id: Uuid) -> Option<[f32; 2]> {
        self.entity_handle(id).map(|handle| self.world_position(handle).to_array())
            .or_else(|| self.gameplay.position(id))
    }

    /// Authored scene currently being played.
    pub fn active_scene(&self) -> &Scene {
        &self.authored
    }

    /// Whether a script in this world starts sound cues; audio for the scene then prepares
    /// every entity's sound clip as a cue target (`SceneAudio::for_scene_with_script_sounds`
    /// with the `native-audio` feature).
    pub fn script_sounds(&self) -> bool {
        self.script_sounds
    }
    /// Prepares the worlds of every other scene before play, for a native player or server.
    /// A scene change then takes the entered scene's world from this cache and returns the
    /// world it leaves to it; a world entered again, or a restarted room, is rewound to its
    /// freshly built state in place. Moving an opted-in persistent spawn can allocate
    /// carry state. Worlds whose scripts
    /// cannot be reset (a module that keeps state it does not export, changes a table or
    /// drops a data segment), or that loaded with diagnostics, are built anew at each entry
    /// instead; [`Runtime::reusable`] reports it.
    pub fn prepare_deployment(&mut self) -> Result<(), String> {
        if self.session.cached_scenes.is_some() {
            return Ok(());
        }
        let mut stop_capacity = self.stop_capacity();
        let mut cached = Vec::new();
        if let Some(catalog) = self.session.router.as_deref() {
            if catalog.flow.links.iter().any(|link| link.from == link.to) {
                self.session.link_diagnostics.reserve_exact(
                    pressure::REPORT_SLOTS + pressure::SCRIPT_REPORT_SLOTS,
                );
            }
            let receives_script_reports = |id| {
                !catalog.rust_modules.is_empty()
                    && catalog.flow.links.iter().any(|link| link.loading.unwrap_or(link.to) == id)
            };
            if receives_script_reports(self.authored.id) {
                self.pressure.prepare_link_scripts(&mut self.diagnostics);
            }
            cached.reserve_exact(1 + catalog.flow.scenes.len());
            let mut source = catalog.clone();
            let mut loader = ScriptLoader::new(&catalog.settings.script_limits);
            for scene in catalog.scenes() {
                if scene.id == self.authored.id {
                    continue;
                }
                source.select_scene(scene.id)?;
                let mut world = Self::build_scene_with(&source, &mut loader)?;
                stop_capacity = stop_capacity.max(world.stop_capacity());
                if world.reusable {
                    if receives_script_reports(scene.id) {
                        world.pressure.prepare_link_scripts(&mut world.diagnostics);
                    }
                    cached.push(CachedScene {
                        world,
                        visited: false,
                    });
                }
            }
        }
        self.session.stop_reports.prepare(stop_capacity);
        for world in std::iter::once(&mut *self).chain(cached.iter_mut().map(|entry| &mut entry.world)) {
            let extra = world.diagnostics.capacity() - world.diagnostics.len() + stop_capacity;
            world.diagnostics.reserve_exact(extra);
        }
        self.session.cached_scenes = Some(cached);
        self.session.carry_scratch = Some(Box::new((self.time.scratch(), Default::default())));
        // Size the persistent entities' carry slots for the largest state each world holds.
        let mut carried = std::mem::take(&mut self.session.persist);
        let mut preparation = components::Preparation::default();
        self.warm_persistent(&mut carried, &mut preparation);
        for entry in self.session.cached_scenes.iter_mut().flatten() {
            entry.world.warm_persistent(&mut carried, &mut preparation);
        }
        self.session.persist = carried;
        Ok(())
    }

    /// Whether this world can be rewound to its freshly built state in place, so a native
    /// player reuses it when the scene is entered again or restarted. See
    /// [`Runtime::prepare_deployment`].
    pub fn reusable(&self) -> bool {
        self.reusable
    }

    /// This world followed by the scene worlds cached by [`Runtime::prepare_deployment`].
    pub fn prepared_worlds(&self) -> impl Iterator<Item = &Runtime> {
        std::iter::once(self).chain(
            self.session
                .cached_scenes
                .iter()
                .flatten()
                .map(|entry| &entry.world),
        )
    }

    fn rewind_native(&mut self) {
        self.elapsed = 0.;
        self.time.reset();
        self.overrides.camera_effects.clear();
        // Color tweens of a native world write the tint override.
        loop {
            let Some(handle) = self.overrides.tint.iter().next().map(|(handle, _)| handle) else {
                break;
            };
            self.overrides.tint.remove(handle);
        }
        self.jump_down = false;
        if let Some(pads) = &mut self.player_pads {
            pads.reset();
        }
        self.session.stop_reports.reclaim(&mut self.diagnostics, &mut self.tick_diagnostics);
        self.pressure.reset(&mut self.diagnostics);
        self.tick_diagnostics = 0;
        self.scene_refusal_reported = false;
        self.events.reset();
        self.last_input = InputFrame::default();
        self.pointer_world = None;
        self.puzzle.reset();
        self.door_sequences.reset();
        self.direction.reset();
        self.logic.reset();
        self.gameplay.reset_scene();
        self.navigation.reset();
        self.acoustics.reset();
        self.acoustics.mix.cues.clear();
        self.acoustics.mix.cutoff_hz = 0.;
        self.acoustics.mix.playback_rate = 1.;
        self.listener_echo = 0.;
        self.collision_scratch.clear();
        self.field_world.clear();
        self.water_areas.clear();
        self.reset_spawns();
        for (handle, transform) in self.transforms.iter_mut() {
            transform.clone_from(&self.authored.entities[handle.slot()].transform);
        }
        for (handle, velocity) in self.velocities.iter_mut() {
            *velocity = self.authored.entities[handle.slot()]
                .body
                .as_ref()
                .map_or([0.; 2], |body| body.initial_velocity);
        }
        self.rewind_rapier();
        self.rewind_physics_v2();
        for (handle, dash) in self.dashes.iter_mut() {
            dash.restart(self.authored.entities[handle.slot()].id);
        }
        for (_, pool) in &mut self.particle_pools {
            pool.reset();
        }
        for (_, platform) in self.platformers.iter_mut() {
            platform.grounded = false;
            platform.motion = Default::default();
            platform.jump = Default::default();
        }
        for (_, contact) in self.contacts.iter_mut() {
            *contact = Default::default();
        }
        for (_, goal) in self.goals.iter_mut() {
            goal.reached = false;
        }
        for (_, visible) in self.victory_visibility.iter_mut() {
            *visible = false;
        }
        for (handle, animator) in self.animators.iter_mut() {
            *animator = crate::animation::Animator::new(
                self.authored.entities[handle.slot()]
                    .animation_set
                    .as_ref()
                    .unwrap(),
            );
        }
        if let Some((handle, _)) = self.followed {
            let position = self.world_position(handle);
            self.followed.as_mut().unwrap().1.reset(position);
        }
    }

    /// Whether a script of this world grew its memory past its fresh size, which a rewind
    /// cannot undo; such a world is built anew instead.
    fn scripts_grew(&self) -> bool {
        self.instances
            .iter()
            .any(|(_, _, instance)| instance.script.grew())
            || self.systems.iter().any(|system| system.script.grew())
    }

    /// Returns a reusable world to the state [`Runtime::build_scene`] gave it, in place and
    /// without allocating: what [`Runtime::rewind_native`] covers, component values, script
    /// memory, globals, state slots, lifecycle flags and trap counts, system state, script
    /// presentation overrides, the camera and the random streams of the first visit.
    fn rewind(&mut self) {
        self.rewind_native();
        self.authored_camera = None;
        self.authored_camera_id = None;
        self.secondary_cameras.fill(None);
        self.followed = None;
        self.camera_follow_scripted = false;
        self.refresh_authored_camera();
        self.game_paused = false;
        self.components.copy_from(&self.authored_components);
        // Cached queries and read views compare against this revision.
        self.membership_revision += 1;
        self.overrides.hidden.clear();
        for (_, (active, caption)) in self.overrides.captions.iter_mut() {
            *active = false;
            caption.clear();
        }
        self.script_sounds_left = 0;
        self.rumble.fill(None);
        let spawn_instances = self.spawn_instances;
        for (index, (_, id, instance)) in self.instances.iter_mut().enumerate() {
            instance.traps = Default::default();
            instance.enabled = true;
            if index >= spawn_instances {
                // Rewinding the spawns retired every spawn row's script.
                continue;
            }
            instance.active = true;
            instance.pending_start = true;
            if let Err(message) = instance.script.reset() {
                instance.enabled = false;
                self.diagnostics.push(Diagnostic {
                    severity: DiagnosticSeverity::Error,
                    entity: Some(*id),
                    file: instance.path.clone(),
                    message: format!("The script could not be reset for reuse: {message}"),
                });
            }
        }
        for system in &mut self.systems {
            system.enabled = true;
            system.traps = Default::default();
            system.started = false;
            system.matches.clear();
            system.membership_revision = None;
            if let Err(message) = system.script.reset() {
                system.enabled = false;
                self.diagnostics.push(Diagnostic {
                    severity: DiagnosticSeverity::Error,
                    entity: None,
                    file: system.definition.script.clone(),
                    message: format!("The script could not be reset for reuse: {message}"),
                });
            }
        }
        self.seed_scripts(scripts::world_seed(self.authored.id));
    }

    fn enter_scene(&mut self, id: Uuid, pending: Option<(Uuid, f32)>) -> Result<(), String> {
        self.switch_world(id, pending, false)
    }

    /// Follows a scene link during a tick: the entered world also takes the tick's events,
    /// which it reports as the tick's and delivers in its first tick.
    fn follow_link(&mut self, id: Uuid, pending: Option<(Uuid, f32)>) -> Result<(), String> {
        self.switch_world_with(id, pending, false, true)
    }

    fn restart_puzzle(&mut self) -> Result<(), String> {
        self.switch_world(self.authored.id, None, true)
    }

    fn switch_world(
        &mut self,
        id: Uuid,
        pending: Option<(Uuid, f32)>,
        restart: bool,
    ) -> Result<(), String> {
        self.switch_world_with(id, pending, restart, false)
    }

    /// Replaces the running world with scene `id`'s. With `link`, the switch happens during
    /// a tick, and the tick's events and the diagnostics the left world recorded in it go
    /// with the entered world (the diagnostics before the left world's `on_stop` ones), so
    /// tools that read them after the tick still see them.
    fn switch_world_with(
        &mut self,
        id: Uuid,
        pending: Option<(Uuid, f32)>,
        restart: bool,
        link: bool,
    ) -> Result<(), String> {
        // A restart keeps buttons held at this tick from reaching scripts as new presses.
        let held_device = self.events.script_input.frame.device;
        let generation = self.scene_generation + 1;
        if let Some(catalog) = self.session.router.as_deref_mut() {
            catalog.select_scene(id)?;
        }
        let project = self
            .session
            .router
            .as_deref()
            .or(self.session.room_restart.as_deref())
            .ok_or("Scene change has no source project")?;
        // A replacing change carries time and pending user events; a restart starts
        // the room over, except for persistent entities that entered from another scene.
        let carry = !restart;
        let index = session::scene_index(project, id);
        if self.authored.id == id
            && self.session.cached_scenes.is_some()
            && self.reusable
            && !self.scripts_grew()
        {
            // The same world starts over in place, as a newly built one would.
            let visit = self.session.enter(index, restart);
            self.run_stop_pass(restart);
            self.finish_event_budgets();
            let spawned = self.extract_persistent_spawns();
            let mut carried = std::mem::take(&mut self.session.persist);
            self.extract_persistent(&mut carried, restart);
            let mut kept = carry.then(|| {
                self.session
                    .carry_scratch
                    .take()
                    .unwrap_or_else(|| Box::new((self.time.scratch(), Default::default())))
            });
            if let Some(kept) = &mut kept {
                self.carry_scene_time(&mut kept.0);
                self.events.carry_into(&mut kept.1);
                if link {
                    self.events.swap_tick(&mut kept.1);
                }
            }
            let start = if link {
                self.tick_diagnostics.min(self.diagnostics.len())
            } else {
                self.diagnostics.len()
            };
            let mut recorded = std::mem::take(&mut self.session.link_diagnostics);
            recorded.extend(self.diagnostics.drain(start..));
            self.rewind();
            self.pressure.replenish_scripts_after_self_link();
            self.diagnostics.append(&mut recorded);
            self.session.link_diagnostics = recorded;
            self.deliver_stop_reports();
            if let Some(mut kept) = kept {
                // The first carry already selected the surviving targets, and the rewind
                // has cleared the spawned rows they will occupy after admission.
                kept.0.carry_into(&mut self.time, |_| true);
                kept.1.carry_into(&mut self.events);
                if link {
                    // The rewound world's tick events are empty; take the held ones back.
                    self.events.swap_tick(&mut kept.1);
                    self.events.keep_link_carried();
                }
                self.session.carry_scratch = Some(kept);
            }
            if visit > 0 {
                self.reseed_scripts(visit);
            }
            self.admit_persistent(&mut carried);
            self.admit_persistent_spawns(spawned)?;
            self.session.persist = carried;
        } else {
            let cached = self.session.cached_scenes.as_mut().and_then(|scenes| {
                let index = scenes
                    .iter()
                    .position(|entry| entry.world.authored.id == id)?;
                Some(scenes.swap_remove(index))
            });
            let mut next = match cached {
                Some(entry) if !entry.visited => entry.world,
                Some(mut entry) if !entry.world.scripts_grew() => {
                    entry.world.rewind();
                    entry.world
                }
                _ => {
                    let mut world = Self::build_scene(project)?;
                    if self.session.cached_scenes.is_some()
                        && !project.rust_modules.is_empty()
                        && project.flow.links.iter().any(|link| link.loading.unwrap_or(link.to) == id)
                    {
                        world.pressure.prepare_link_scripts(&mut world.diagnostics);
                    }
                    world
                }
            };
            let visit = self.session.enter(index, restart);
            self.run_stop_pass(restart);
            self.finish_event_budgets();
            let spawned = self.extract_persistent_spawns();
            let mut carried = std::mem::take(&mut self.session.persist);
            self.extract_persistent(&mut carried, restart);
            if carry {
                self.carry_scene_time(&mut next.time);
                self.events.carry_into(&mut next.events);
            }
            if link {
                self.events.carry_tick_into(&mut next.events);
            }
            if link {
                let start = self.tick_diagnostics.min(self.diagnostics.len());
                for row in self.diagnostics.drain(start..) {
                    self.pressure.replace_carried(&mut next.pressure, &row);
                    next.diagnostics.push(row);
                }
            }
            std::mem::swap(&mut next.session, &mut self.session);
            std::mem::swap(&mut next.options, &mut self.options);
            std::mem::swap(&mut next.telemetry, &mut self.telemetry);
            self.gameplay.move_progress_to(&mut next.gameplay);
            next.deliver_stop_reports();
            let old = std::mem::replace(self, next);
            if visit > 0 {
                self.reseed_scripts(visit);
            }
            self.admit_persistent(&mut carried);
            self.admit_persistent_spawns(spawned)?;
            self.session.persist = carried;
            if let Some(cache) = &mut self.session.cached_scenes
                && old.reusable
                && old.authored.id != id
            {
                cache.push(CachedScene {
                    world: old,
                    visited: true,
                });
            }
        }
        if carry {
            self.rebind_carried_tweens();
        }
        self.session.pending_scene = pending;
        self.graphics = self.authored.graphics;
        self.scene_generation = generation;
        self.telemetry.enter(&self.scene_name);
        if restart {
            self.jump_down = true;
            self.events.suppress_held_jump();
            self.events.script_input.hold_device(&held_device);
            if let Some(pads) = &mut self.player_pads {
                pads.sample(&InputFrame { device: held_device, ..Default::default() }, true);
            }
        }
        for (slot, setting) in [
            &mut self.graphics.gi,
            &mut self.graphics.ao,
            &mut self.graphics.bloom,
            &mut self.graphics.aa,
        ]
        .into_iter()
        .zip(self.options.effects)
        {
            if let Some(on) = setting {
                *slot = on;
            }
        }
        Ok(())
    }

    fn build_scene(project: &Project) -> Result<Self, String> {
        Self::build_scene_with(project, &mut ScriptLoader::new(&project.settings.script_limits))
    }

    /// Builds the world of `project`'s current scene, compiling scripts through `loader`, which
    /// may be shared by the worlds of one project.
    fn build_scene_with(project: &Project, loader: &mut ScriptLoader) -> Result<Self, String> {
        let authored_count = project.scene.entities.len();
        let spawner = spawn::Spawner::new(project, authored_count);
        let spawn_rows = spawner
            .as_ref()
            .map_or_else(Vec::new, |spawner| spawner.template_rows(project));
        // Every row of the world: authored entities, then reserved spawn rows. Sparse
        // storage is sized for all of them so spawning never grows it.
        let pools = crate::scene_graph::ScenePools::calculate(project, &project.scene)?;
        let rows = pools.world_rows();
        let gameplay = gameplay::Gameplay::new(project);
        if rows != authored_count + spawn_rows.len()
            || rows + gameplay.sprite_rows() != pools.entity_slots()
            || pools.entity_slots() > project.settings.max_entities
        {
            return Err(format!("{}: world and sprite pools require {} entity slots, configured {}",
                project.scene.name, pools.entity_slots(), project.settings.max_entities));
        }
        let all_entities: std::borrow::Cow<[Entity]> = if spawn_rows.is_empty() {
            std::borrow::Cow::Borrowed(&project.scene.entities)
        } else {
            std::borrow::Cow::Owned(
                project.scene.entities.iter().chain(&spawn_rows).cloned().collect(),
            )
        };
        let device_reads = loader.device_reads(project);
        let mut runtime = Self {
            project_id: project.id,
            session: Default::default(),
            persistent: {
                let mut ids: Vec<Uuid> = crate::scene_graph::persistent_sets(project)
                    .into_iter()
                    .flat_map(|set| set.ids)
                    .collect();
                ids.sort_unstable();
                ids.into()
            },
            game_paused: false,
            scene_name: std::sync::Arc::from(project.scene.name.as_str()),
            gameplay,
            puzzle: Default::default(),
            options: crate::authoring::GameOptions::with_language(
                project.settings.localization.default_language,
            ),
            localization: project.settings.localization.clone(),
            scene_generation: 0,
            telemetry: Default::default(),
            control_hints: project.settings.bindings.control_hints(),
            dashes: SparseSet::new(rows),
            events: Default::default(),
            last_input: InputFrame::default(),
            pointer_world: None,
            device_reads,
            player_pads: project.uses_player_pad_slots()
                .then(|| Box::new(player_pads::PlayerPads::new(project.settings.bindings.clone()))),
            platformers: SparseSet::new(rows),
            goals: SparseSet::with_dense_capacity(
                rows,
                project
                    .scene
                    .entities
                    .iter()
                    .filter(|e| e.goal_rule().is_some())
                    .count(),
            ),
            tile_bindings: project.scene.tile_animations.bindings(&project.scene.tiles),
            authored: {
                let mut scene = project.scene.clone();
                scene.entities.extend(spawn_rows.iter().cloned());
                scene.bake_animations(&project.animation_assets);
                scene.bake_materials(&project.settings.materials)?;
                scene
            },
            particle_ids: Vec::new(),
            particle_pools: Vec::new(),
            switches: project
                .scene
                .entities
                .iter()
                .filter_map(|e| {
                    Some((
                        e.id,
                        e.ui.as_ref()
                            .filter(|u| u.kind == UiKind::Button)?
                            .toggle_effect?,
                    ))
                })
                .collect(),
            graphics: project.scene.graphics,
            entity_ids: GenerationalPool::new(rows),
            entity_index: BTreeMap::new(),
            membership_revision: 0,
            velocities: SparseSet::new(rows),
            transforms: SparseSet::new(rows),
            // Each draft starts with its row's authored components, so the first system call
            // on a row refreshes entries in place instead of building the map.
            component_drafts: if project.systems.iter().any(|s| s.enabled) {
                all_entities
                    .iter()
                    .map(|entity| entity.components.clone())
                    .collect()
            } else {
                Vec::new()
            },
            component_spares: ComponentSpares::default(),
            components: Components::new(
                &all_entities,
                &project.components,
                &project.settings.max_component_instances,
                project.systems.iter().any(|system| system.enabled),
            ),
            moving: Vec::new(),
            fixed: Vec::new(),
            water_sprites: Vec::new(),
            water_areas: Vec::new(),
            fields: Vec::new(),
            field_world: Vec::new(),
            followed: None,
            door_sequences: door_sequence::DoorSequences::new(&project.scene, &project.settings.bindings),
            direction: direction::Direction::new(&project.scene, project, &all_entities)?,
            logic: logic_graph::Logic::new(project)?,
            time: time::Time::new(project),
            rapier: None,
            physics: project.settings.physics.version,
            gravity_factor: if project.settings.physics.gravity == crate::DEFAULT_GRAVITY {
                [-0., -1.]
            } else {
                project.settings.physics.gravity.map(|v| v / 9.8)
            },
            physics_v2: None,
            navigation: Default::default(),
            animators: SparseSet::new(rows),
            exposure_events: all_entities.iter().enumerate().filter_map(|(row, entity)| {
                let set = entity.animation(project).filter(|set| set.has_exposure_events())?;
                let states = set.states.iter().map(|state| {
                    state.clip.exposures_v1.iter().map(|key| {
                        key.event.as_deref().and_then(|name| project.event_index(name))
                    }).collect()
                }).collect();
                Some((row, states))
            }).collect(),
            // A PNG used only by a reserved prefab or additive row still needs
            // its canvas dimensions when that row becomes visible.
            exposure_canvases: all_entities
                .iter()
                .filter_map(|entity| entity.animation(project))
                .flat_map(|set| &set.states)
                .flat_map(|state| &state.clip.exposures_v1)
                .filter_map(|key| {
                    let image = project.textures.get(&key.texture)?;
                    Some((key.texture, [image.width, image.height]))
                })
                .collect(),
            contacts: SparseSet::new(rows),
            acoustics: Default::default(),
            listener: None,
            listener_echo: 0.,
            tile_colliders: crate::tilemap::ground_runs(
                &project.scene.tiles,
                &project.scene.layers,
            ),
            collision_scratch: Vec::new(),
            collision_groups: Vec::new(),
            parents: SparseSet::new(rows),
            victory_visibility: SparseSet::new(rows),
            jump_down: false,
            instances: Vec::new(),
            systems: Vec::with_capacity(project.systems.iter().filter(|s| s.enabled).count()),
            component_definitions: project.components.clone(),
            diagnostics: Vec::with_capacity(pressure::REPORT_SLOTS),
            pressure: Default::default(),
            tick_diagnostics: 0,
            elapsed: 0.,
            overrides: Default::default(),
            script_scene: None,
            script_limits: project.settings.script_limits,
            script_sounds: false,
            script_sounds_left: 0,
            rumble: [None; crate::input::PAD_SLOTS],
            spawner: spawner.map(Box::new),
            row_handles: Vec::with_capacity(rows),
            row_templates: Vec::with_capacity(spawn_rows.len()),
            authored_count,
            prefab_ids: project.prefabs.keys().copied().collect(),
            pending_parent: Vec::new(),
            authored_parents: project.scene.entities.iter().map(|e| e.parent).collect(),
            parents_moved: false,
            parent_overflow: false,
            scene_refusal_reported: false,
            spawn_instances: 0,
            row_instance: Vec::new(),
            script_seed: 0,
            authored_components: Components::default(),
            authored_camera: None,
            authored_camera_id: None,
            secondary_cameras: [None; crate::camera::MAX_SCREEN_CAMERAS - 1],
            camera_follow_scripted: false,
            reusable: false,
        };
        let reserved: usize = project
            .scene
            .entities
            .iter()
            .filter_map(|e| e.emitter.as_ref())
            .filter(|e| e.system.is_none())
            .map(|e| usize::from(e.particles))
            .sum();
        let emitters = project
            .scene
            .entities
            .iter()
            .filter(|e| e.dash.is_some() && e.emitter.is_some())
            .count();
        let spare = (512usize - reserved) / emitters.max(1);
        let mut handles = BTreeMap::new();
        let authored: BTreeMap<_, _> = project.scene.entities.iter().map(|e| (e.id, e)).collect();
        for entity in &project.scene.entities {
            let handle = runtime
                .entity_ids
                .insert(entity.id)
                .map_err(|e| e.to_string())?;
            handles.insert(entity.id, handle);
        }
        let particles = if emitters > 0 { 512 } else { reserved };
        runtime.particle_ids = (1u128..)
            .map(Uuid::from_u128)
            .filter(|id| !handles.contains_key(id))
            .take(particles)
            .collect();
        for entity in &project.scene.entities {
            let handle = handles[&entity.id];
            runtime
                .transforms
                .insert(handle, entity.transform.clone())
                .map_err(|e| e.to_string())?;
            runtime.components.replace(handle, &entity.components).map_err(|error| error.to_string())?;
            if let Some(parent) = entity.parent {
                runtime
                    .parents
                    .insert(handle, handles[&parent])
                    .map_err(|e| e.to_string())?;
            }
            if let Some(emitter) = &entity.emitter
                && emitter.system.is_some()
            {
                runtime.particle_pools.push((handle.slot(), particle_pool::ParticlePool::new(entity.id, emitter)));
            }
            if let Some(dash) = &entity.dash {
                runtime
                    .dashes
                    .insert(
                        handle,
                        DashState::new(entity.id, dash.clone(), entity.emitter.as_ref(), spare),
                    )
                    .map_err(|e| e.to_string())?;
            }
            if entity.water.is_some()
                && let Some(v) = &entity.visual
            {
                runtime.water_sprites.push((handle, [v.size[0], v.size[1]]));
            }
            if let Some(set) = entity.animation(project) {
                runtime
                    .animators
                    .insert(handle, crate::animation::Animator::new(set))
                    .map_err(|e| e.to_string())?;
            }
            if let Some(volume) = entity.audio_volume {
                runtime
                    .acoustics
                    .regions
                    .push(crate::acoustics::Region::new(handle, volume));
            }
            if let Some(field) = entity.physics_field {
                runtime.fields.push((handle, field));
            }
            if entity.player_controller.is_some() {
                runtime.listener.get_or_insert(handle);
            }
            let size = entity.visual.as_ref().map(|v| v.size);
            if let Some(rule) = entity.goal_rule() {
                let label = rule.victory_label.map(|id| handles[&id]);
                if let Some(label) = label {
                    runtime
                        .victory_visibility
                        .insert(label, false)
                        .map_err(|e| e.to_string())?;
                }
                runtime
                    .goals
                    .insert(
                        handle,
                        GoalState {
                            actor_size: size.expect("validated visual goal actor"),
                            target: handles[&rule.target],
                            id: rule.target,
                            size: authored[&rule.target].visual.as_ref().unwrap().size,
                            label,
                            reached: false,
                        },
                    )
                    .map_err(|e| e.to_string())?;
            }
            if let Some(body) = &entity.body
                && body.kind == BodyKind::Static
            {
                if let Some(size) = size {
                    runtime.fixed.push(FixedCollider {
                        handle,
                        size,
                        restitution: body.restitution,
                        friction: body.friction,
                    });
                }
            } else if entity.body.is_some() || entity.player_controller.is_some() {
                let controller = entity.player_controller.as_ref();
                let platformer =
                    controller
                        .and_then(|c| c.platformer.as_ref())
                        .map(|rules| PlatformState {
                            motion: Default::default(),
                            jump: Default::default(),
                            spawn: entity.transform.position,
                            animation: rules.animation.clone(),
                            jump_speed: rules.jump_speed,
                            fall_limit: rules.fall_limit,
                            grounded: false,
                        });
                if let Some(state) = platformer {
                    runtime
                        .platformers
                        .insert(handle, state)
                        .map_err(|e| e.to_string())?;
                }
                runtime
                    .velocities
                    .insert(
                        handle,
                        entity
                            .body
                            .as_ref()
                            .map_or([0.; 2], |body| body.initial_velocity),
                    )
                    .map_err(|e| e.to_string())?;
                runtime
                    .contacts
                    .insert(handle, physics::Contact::default())
                    .map_err(|e| e.to_string())?;
                runtime.moving.push(MovingBody {
                    flip_x: entity.visual.as_ref().is_some_and(|v| v.flip_x),
                    flip_y: entity.visual.as_ref().is_some_and(|v| v.flip_y),
                    pivot: entity.visual.as_ref().map_or([0.5; 2], |v| v.pivot),
                    handle,
                    body: entity.body.clone(),
                    size,
                    speed: controller.map_or(0., |c| c.speed),
                });
            }
            if let Some(path) = &entity.script {
                match loader.load_rewindable(project, path, Callback::Entity) {
                    Ok(script) => {
                        runtime.instances.push((
                            handle,
                            entity.id,
                            Instance {
                                script,
                                path: path.clone(),
                                enabled: true,
                                while_paused: entity.gameplay.while_paused,
                                traps: Default::default(),
                                active: true,
                                pending_start: true,
                            },
                        ));
                    }
                    Err(e) => runtime.diagnostics.push(Diagnostic {
                        severity: DiagnosticSeverity::Error,
                        entity: Some(entity.id),
                        file: path.clone(),
                        message: e.to_string(),
                    }),
                }
            }
        }
        runtime.row_handles.extend(project.scene.entities.iter().map(|e| handles[&e.id]));
        runtime.prepare_spawn_rows(&spawn_rows)?;
        runtime.load_spawn_scripts(project, loader, &spawn_rows);
        runtime.puzzle = pressure_plates::Puzzle::new(&project.scene, &handles)?;
        for entity in &mut runtime.authored.entities {
            entity.components.clear();
        }
        for definition in &project.systems {
            if !definition.enabled {
                continue;
            }
            match loader.load_rewindable(project, &definition.script, Callback::System) {
                Ok(script) => runtime.systems.push(SystemInstance {
                    matches: Vec::with_capacity(rows),
                    membership_revision: None,
                    definition: definition.clone(),
                    script,
                    enabled: true,
                    traps: Default::default(),
                    started: false,
                }),
                Err(error) => runtime.diagnostics.push(Diagnostic {
                    severity: DiagnosticSeverity::Error,
                    entity: None,
                    file: definition.script.clone(),
                    message: error.to_string(),
                }),
            }
        }
        if runtime.authored.entities.iter().any(|entity| {
            entity.gameplay.layer != 0 || entity.gameplay.collision_mask != u32::MAX
        }) {
            runtime.collision_groups.reserve_exact(runtime.fixed.len().max(1));
        }
        runtime.field_world.reserve_exact(runtime.fields.len());
        let sequence_cues = runtime.authored.sequences.iter().flat_map(|s| &s.cues)
            .filter(|cue| matches!(cue.action, crate::direction::Action::Sound { .. }))
            .count();
        runtime
            .water_areas
            .reserve_exact(runtime.water_sprites.len());
        runtime.events.prepare(
            runtime.goals.iter().count(),
            runtime.puzzle.event_capacity(),
            project
                .settings
                .bindings
                .custom_actions()
                .map(str::to_owned)
                .collect(),
        );
        runtime.events.prepare_user(loader.user_schema(project));
        if !project.flow.links.is_empty() {
            // A scene link carries the left world's goal and achievement events in, at most
            // two per goal of the scene with the most goals.
            let goals = project
                .scenes()
                .map(|scene| scene.entities.iter().filter(|e| e.goal_rule().is_some()).count())
                .max()
                .unwrap_or(0);
            runtime.events.reserve_link_carry(goals * 2);
        }
        runtime.prepare_script_v2(project, loader, &handles);
        let camera_count = runtime.authored.entities.iter().filter(|entity| entity.camera.is_some()).count();
        if camera_count > 0 {
            runtime.overrides.camera_effects = SparseSet::with_dense_capacity(rows, camera_count);
        }
        runtime.prepare_script_inputs();
        if runtime.time.may_tween() && runtime.overrides.tint.dense_capacity() == 0 {
            // Color tweens write the script tint override, so it needs a slot per row.
            runtime.overrides.tint = SparseSet::new(rows);
        }
        let door_cues = runtime
            .authored
            .entities
            .iter()
            .filter(|entity| entity.door_sequence.as_ref().is_some_and(|track| track.sound.is_some()))
            .count();
        runtime
            .acoustics
            .mix
            .cues
            .reserve_exact(
                runtime.acoustics.regions.len() * 3
                    + door_cues
                    + sequence_cues
                    + if runtime.script_sounds { crate::script_vm::SCRIPT_SOUND_CUES } else { 0 },
            );
        runtime.telemetry.enter(&runtime.scene_name);
        runtime.entity_index = handles;
        runtime.refresh_authored_camera();
        if runtime.gameplay.enabled() {
            runtime.pending_parent.reserve_exact(gameplay::COMMAND_CAPACITY);
        }
        runtime.prepare_rapier();
        runtime.prepare_physics_v2();
        // V2 includes disabled spawn rows and may have multiple parts per fixed body.
        let obstacle_capacity = runtime.physics_v2.as_ref()
            .map_or(runtime.fixed.len(), |world| world.fixed_part_capacity());
        runtime.collision_scratch.reserve_exact(obstacle_capacity);
        runtime.navigation = navigation::Navigation::new(
            &runtime.authored, &runtime.entity_index, obstacle_capacity,
        );
        runtime.authored_components = runtime.components.clone();
        let writable = runtime.systems.iter().any(|s| s.script.inputs().component_writes);
        let structured_writes = runtime.systems.iter().map(|system| &system.script)
            .chain(runtime.instances.iter().map(|(_, _, instance)| &instance.script))
            .any(|script| script.inputs().structured_field_writes);
        runtime.components.prepare_columns(
            &project.components,
            &spawn_rows,
            writable || structured_writes,
            project.settings.save.as_ref().map(|schema| &schema.components),
        );
        if writable {
            runtime.component_spares = runtime.components.prepare_maps(
                &project.components,
                runtime.component_drafts.iter_mut(),
            );
        }
        if !runtime.instances.is_empty() || !runtime.systems.is_empty() {
            runtime.pressure.prepare_scripts(&mut runtime.diagnostics);
        }
        runtime.reusable = runtime.diagnostics.is_empty()
            && (runtime.physics == crate::PhysicsVersion::V1
                || runtime.physics_v2.as_ref().is_some_and(|world| world.rewindable()))
            && runtime.instances[..runtime.spawn_instances]
                .iter()
                .all(|(_, _, instance)| instance.script.resettable())
            && runtime.systems.iter().all(|system| system.script.resettable());
        Ok(runtime)
    }

    /// Advances the game by `dt` seconds, capped at 1/30 s per call, with one player's `input`;
    /// non-finite or non-positive `dt` is ignored.
    pub fn step(&mut self, dt: f32, input: Input) {
        let frame = self.input_frame(&input);
        self.step_frame(dt, &frame);
    }

    /// Resolve named input once per run, or copy an already indexed frame.
    pub fn input_frame(&self, input: &Input) -> InputFrame {
        InputFrame::from_input(input, self.events.names.iter().map(String::as_str))
    }

    /// Consume this tick's local controller output once, without allocating.
    /// Ignoring or consuming requests has no effect on gameplay or checkpoints.
    pub fn take_rumble_requests(&mut self) -> [Option<crate::input::RumbleRequest>; crate::input::PAD_SLOTS] {
        std::mem::take(&mut self.rumble)
    }

    /// Number of declared custom input actions.
    pub fn action_count(&self) -> usize { self.events.names.len() }

    /// The earliest error still reported by the active runtime.
    pub fn first_error(&self) -> Option<&Diagnostic> {
        self.diagnostics.iter().find(|diagnostic| diagnostic.is_error())
    }

    /// Diagnostics added by the last valid tick, including any carried into a new scene.
    pub fn tick_diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics[self.tick_diagnostics.min(self.diagnostics.len())..]
    }

    /// Bounded samples consumed by the most recent tick.
    pub fn last_input(&self) -> &InputFrame { &self.last_input }

    /// Pointer position through the 2D camera used at tick start, before any following or cuts.
    pub fn pointer_world(&self) -> Option<[f32; 2]> {
        self.pointer_world
    }

    /// `input` reduced to what this project can observe, for recording. Without
    /// script device reads, only pads used by assigned local players remain.
    /// Stepping still receives the full frame and keeps it in [`last_input`](Self::last_input).
    pub fn observed_frame(&self, input: &InputFrame) -> InputFrame {
        let mut frame = *input;
        if !self.device_reads.any {
            frame.device = Default::default();
            if self.player_pads.is_some() {
                frame.device.pads = input.device.pads;
            }
        }
        if self.player_pads.is_none() {
            frame.pad_taps = Default::default();
        }
        frame
    }

    /// Whether a compiled script of the project reads committed text (`input_text`), so the
    /// host should enable the platform's input method while the game runs.
    pub fn reads_text_input(&self) -> bool {
        self.device_reads.text
    }

    /// Advances the game like [`step`](Self::step) with a fixed-size `input` whose
    /// actions are indices into the project's
    /// [`Bindings::custom_actions`](crate::input::Bindings::custom_actions); see
    /// [`action_index`](Self::action_index). Building and passing a frame does not allocate.
    pub fn step_frame(&mut self, dt: f32, input: &InputFrame) {
        let mut frame = *input;
        frame.move_x = input_axis(frame.move_x);
        frame.move_y = input_axis(frame.move_y);
        self.step_with_movement(dt, frame, None);
    }

    /// Index of the project-defined action `name` in an [`InputFrame`]'s actions, or `None`
    /// for built-in and undeclared actions.
    pub fn action_index(&self, name: &str) -> Option<usize> {
        self.events.names.iter().position(|action| action == name)
    }

    /// Advance a fixed tick with independent, server-owned movement axes for each player.
    /// Actors absent from the list receive neutral movement. Global UI and action input is neutral.
    /// The network host validates room and seat ownership before calling this method.
    pub fn step_player_movement(&mut self, dt: f32, movement: &[(Uuid, [f32; 2])]) {
        self.step_with_movement(dt, InputFrame::default(), Some(movement));
    }

    /// World position and exit state for one authored player controller.
    pub fn player_outcome(&self, id: Uuid) -> Option<([f32; 2], bool)> {
        let handle = self
            .moving
            .iter()
            .map(|moving| moving.handle)
            .find(|&handle| self.entity_ids.get(handle).as_deref() == Some(&id))?;
        Some((
            self.world_position(handle).to_array(),
            self.goals.get(handle)?.reached,
        ))
    }

    /// Whether the pressure plate door `id` is open; `None` when it is not a puzzle door.
    pub fn puzzle_door_open(&self, id: Uuid) -> Option<bool> {
        self.puzzle.door_open(self.entity_handle(id)?)
    }

    fn step_with_movement(&mut self, dt: f32, input: InputFrame, movement: Option<&[(Uuid, [f32; 2])]>) {
        self.rumble.fill(None);
        if !dt.is_finite() || dt <= 0. {
            return;
        }
        let start = self
            .options
            .windows
            .get(crate::hud::DebugWindow::Profiler)
            .visible
            .then(web_time::Instant::now);
        let pointer_world = input.device.pointer.and_then(|_| {
            input.device.pointer_world(&self.play_camera().unwrap_or_default())
        });
        // All callbacks, including those after a camera move, use this projection.
        self.events.script_input.world = pointer_world;
        self.telemetry.tick += 1;
        let generation = self.scene_generation;
        self.step_game(dt.min(1. / 30.), input, movement);
        if self.scene_generation != generation {
            self.rumble.fill(None);
        }
        // A scene transition can replace the whole Runtime during step_game.
        self.last_input = input;
        self.pointer_world = pointer_world;
        self.telemetry.mode(&self.options);
        self.telemetry.finish(
            start
                .filter(|_| {
                    self.options
                        .windows
                        .get(crate::hud::DebugWindow::Profiler)
                        .visible
                })
                .map(|t| t.elapsed().as_secs_f64() * 1000.),
            self.events.current(),
            &self.diagnostics,
        );
    }
    /// Hides all debug overlays if any is shown, otherwise restores the previously shown ones
    /// (all of them when there is no previous state).
    pub fn toggle_debug(&mut self) {
        self.options.toggle_debug();
        self.telemetry.mode(&self.options);
    }
    /// Opens or closes the settings panel.
    pub fn toggle_settings(&mut self) {
        self.options.opened = !self.options.opened;
    }
    /// Activates the settings panel control `button`; does nothing while the panel is closed.
    pub fn activate_paused_control(&mut self, button: Uuid) {
        if self.options.opened {
            self.options.activate(&self.authored, Some(button), &mut self.graphics);
        }
    }
    /// Whether any pressure plate actor has reached its goal, winning the room.
    pub fn room_won(&self) -> bool {
        self.puzzle.won(&self.goals)
    }
    /// Drags a visible debug window by `delta` in HUD units, where the screen is 10 units tall,
    /// keeping it on screen.
    pub fn move_debug_window(&mut self, w: crate::hud::DebugWindow, delta: [f32; 2]) {
        self.options
            .windows
            .move_by(w, delta, self.telemetry.aspect());
    }
    /// Wall-clock intervals between successful presentations, independent of the fixed update rate.
    pub fn record_presentation(&mut self, elapsed_ms: f64, frames: u32, aspect: f32) {
        self.telemetry.presentation(elapsed_ms, frames, aspect);
    }


    fn world_position(&self, handle: EntityId) -> glam::Vec2 {
        let parent = physics::parent_matrix(handle, &self.parents, &self.transforms);
        parent
            .transform_point3(self.transforms.get(handle).unwrap().position.into())
            .truncate()
    }

    fn refresh_authored_camera(&mut self) {
        let mut cameras = self.authored.entities.iter().filter_map(|owner| {
            let camera = owner.camera?;
            if owner.id.is_nil() {
                return None;
            }
            let target = self.resolve(camera.target.unwrap_or(owner.id))?;
            Some((owner.id, camera, target))
        });
        let active = cameras.clone().find(|(_, camera, _)| camera.primary).or_else(|| cameras.next());
        let owner_id = active.map(|(id, _, _)| id);
        let framing = active.map_or_else(crate::camera::CameraFraming2D::default, |(_, c, _)| c.framing);
        let selected = active
            .map(|(_, camera, handle)| (handle, camera.zoom, camera.target.map(|_| camera.follow_speed)))
            .or_else(|| {
                let legacy = self.authored.player_camera?;
                let player = self.authored.entities[..self.authored_count]
                    .iter().find(|entity| entity.player_controller.is_some())?;
                Some((self.resolve(player.id)?, legacy.zoom, Some(1.)))
            });
        let changed = self.authored_camera != selected || self.authored_camera_id != owner_id;
        self.authored_camera = selected;
        self.authored_camera_id = owner_id;
        self.refresh_secondary_cameras();
        if self.camera_follow_scripted
            && let Some((_, state)) = &mut self.followed
        {
            state.framing = framing;
            return;
        }
        self.camera_follow_scripted = false;
        if changed || self.followed.is_none() {
            self.followed = selected.map(|(handle, zoom, speed)| {
                let mut state = crate::camera::FollowState::at(self.world_position(handle), zoom, speed);
                state.framing = framing;
                state.center = framing.clamp_center(state.center);
                (handle, state)
            });
        }
    }

    /// Current image effects for the given live camera entity, including runtime overrides.
    pub fn camera_effects(&self, camera: Uuid) -> Option<crate::camera::CameraEffects> {
        let handle = self.resolve(camera)?;
        let authored = self.authored.entities.get(handle.slot())?.camera?;
        Some(self.overrides.camera_effects.get(handle).copied().unwrap_or(authored.effects))
    }

    /// Override the world-image effects of a live camera. Pass the neutral default to disable them.
    /// Hosts changing this outside scripts should record [`checkpoint::Action::SetCameraEffects`].
    pub fn set_camera_effects(&mut self, camera: Uuid, effects: crate::camera::CameraEffects) -> Result<(), &'static str> {
        effects.validate()?;
        let handle = self.resolve(camera).ok_or("Camera entity is not live")?;
        if self.authored.entities.get(handle.slot()).is_none_or(|entity| entity.camera.is_none()) {
            return Err("Entity has no camera");
        }
        self.overrides.camera_effects.insert(handle, effects).map_err(|_| "Camera effect capacity exceeded")
    }

    fn play_camera_effects(&self) -> crate::camera::CameraEffects {
        self.authored_camera_id.and_then(|id| self.camera_effects(id)).unwrap_or_default()
    }

    fn refresh_secondary_cameras(&mut self) {
        let old = self.secondary_cameras;
        let mut next = [None; crate::camera::MAX_SCREEN_CAMERAS - 1];
        let mut count = 0;
        for owner in &self.authored.entities {
            let Some(camera) = owner.camera else { continue; };
            if owner.id.is_nil() || Some(owner.id) == self.authored_camera_id
                || camera.framing.viewport.is_none() || count == next.len()
            {
                continue;
            }
            let Some(target) = self.resolve(camera.target.unwrap_or(owner.id)) else { continue; };
            let previous = old.iter().flatten().find(|state| {
                state.owner == owner.id && state.target == target && state.settings == camera
            });
            let state = previous.map_or_else(|| {
                let mut state = crate::camera::FollowState::at(
                    self.world_position(target), camera.zoom,
                    camera.target.map(|_| camera.follow_speed),
                );
                state.framing = camera.framing;
                state.center = camera.framing.clamp_center(state.center);
                state
            }, |previous| previous.state);
            next[count] = Some(SecondaryCamera { owner: owner.id, target, settings: camera, state });
            count += 1;
        }
        self.secondary_cameras = next;
    }

    fn advance_secondary_cameras(&mut self, dt: f32) {
        for index in 0..self.secondary_cameras.len() {
            let Some(camera) = self.secondary_cameras[index] else { continue; };
            if self.resolve(camera.owner).is_some()
                && self.entity_ids.get(camera.target).is_some_and(|id| !id.is_nil())
            {
                let target = self.world_position(camera.target);
                self.secondary_cameras[index].as_mut().unwrap().state.advance(target, dt);
            } else {
                self.secondary_cameras[index] = None;
            }
        }
    }

    /// Camera view for play: a directed camera if one is active; otherwise the followed camera
    /// (or the origin) shifted by an active door sequence; otherwise the followed camera; otherwise
    /// a default view when the runtime routes a scene flow, and `None` when it does not.
    pub fn play_camera(&self) -> Option<crate::camera::View> {
        self.play_camera_at(None)
    }

    fn play_camera_at(&self, preview_tick: Option<u16>) -> Option<crate::camera::View> {
        if preview_tick.is_none() && let Some(camera) = self.directed_camera() {
            return Some(camera);
        }
        let sequence_offset = self.door_sequences.offset(&self.authored, preview_tick);
        if self.followed.is_none() && sequence_offset.is_none() && self.session.router.is_none() {
            return None;
        }
        let (center, zoom, framing) = self.followed.as_ref().map_or(
            (glam::Vec2::ZERO, crate::camera::View::default().zoom, Default::default()),
            |(_, state)| (state.center, state.zoom, state.framing),
        );
        let parallax_origin = center;
        let center = framing.presented_center(center, self.telemetry.tick)
            + sequence_offset.map_or(glam::Vec2::ZERO, glam::Vec2::from);
        Some(crate::camera::View {
            center: center.extend(0.).to_array(),
            zoom,
            framing,
            camera_id: self.authored_camera_id,
            effects: self.play_camera_effects(),
            overlays: self.secondary_cameras.map(|camera| camera.map(|c| {
                crate::camera::CameraOverlay {
                    camera_id: c.owner,
                    effects: self.camera_effects(c.owner).unwrap_or_default(),
                    center: c.state.framing.presented_center(c.state.center, self.telemetry.tick)
                        .extend(0.).to_array(),
                    zoom: c.state.zoom,
                    framing: c.state.framing,
                    parallax_delta: (c.state.center - parallax_origin).to_array(),
                }
            })),
            grid: false,
            ..Default::default()
        })
    }

    /// Presentation copy of the current world seen through [`Runtime::play_camera`], or the
    /// default view when it has none.
    pub fn presentation_snapshot(&self) -> Scene {
        self.presentation_snapshot_for(&self.play_camera().unwrap_or_default())
    }
    /// Presentation copy of the current world for `view`.
    /// This constructs a fresh document. For repeated ownership transfers, pass
    /// a prepared [`PresentationFrame`] to the consumer and recycle it on return.
    pub fn presentation_snapshot_for(&self, view: &crate::camera::View) -> Scene {
        let mut scene = self.snapshot();
        self.present(&mut scene, view, None, &mut PresentationExtras::default());
        scene
    }

    /// Current and final presentation tick of the door sequence that owns the camera.
    pub fn door_sequence_timing(&self) -> Option<(u16, u16)> {
        self.door_sequences.timing(&self.authored)
    }

    /// Sample a paused world's presentation without advancing simulation or sending sound cues.
    pub fn door_sequence_preview(
        &self,
        tick: u16,
        fallback: &crate::camera::View,
    ) -> Option<(crate::camera::View, Scene)> {
        let (_, duration) = self.door_sequence_timing()?;
        let tick = Some(tick.min(duration));
        let view = self
            .play_camera_at(tick)
            .unwrap_or_else(|| fallback.clone());
        let mut scene = self.snapshot();
        self.present(&mut scene, &view, tick, &mut PresentationExtras::default());
        Some((view, scene))
    }

    fn present(
        &self,
        scene: &mut Scene,
        view: &crate::camera::View,
        preview_tick: Option<u16>,
        extras: &mut PresentationExtras,
    ) {
        let start = scene.entities.len();
        self.door_sequences
            .present(&self.authored, scene, preview_tick, &mut extras.sparks);
        extras.drawn_sparks = start..scene.entities.len();
        if self.options.any_debug() {
            self.telemetry.overlay(scene, view, &self.options);
        }
        if let Some((_, camera)) = &self.followed {
            // Only the render copy is offset. Physics, script coordinates and spawn points stay in world space.
            for ((handle, _), entity) in self.transforms.iter().zip(&mut scene.entities) {
                let Some(factor) = entity.parallax else {
                    continue;
                };
                let mut inherited = glam::Vec2::ONE;
                let mut current = handle;
                while let Some(&parent) = self.parents.get(current) {
                    if let Some(factor) =
                        self.authored.entities[self.transforms.index_of(parent).unwrap()].parallax
                    {
                        inherited = factor.into();
                        break;
                    }
                    current = parent;
                }
                let offset = camera.center * (inherited - glam::Vec2::from(factor));
                let inverse =
                    physics::parent_matrix(handle, &self.parents, &self.transforms).inverse();
                let local = inverse.transform_vector3(offset.extend(0.));
                entity.transform.position =
                    (glam::Vec3::from(entity.transform.position) + local).to_array();
            }
        }
        let screen = crate::hud::Screen::new(view, self.telemetry.aspect());
        if self
            .options
            .windows
            .get(crate::hud::DebugWindow::Log)
            .visible
        {
            self.navigation
                .present(scene, &screen, self.options.language);
        }
        self.options
            .overlay(scene, &screen, &self.control_hints, extras.graphics_api);
        extras.drew_restart = self.room_won() && !self.options.opened;
        if extras.drew_restart {
            let mut button = extras.restart.take().unwrap_or_else(restart_button);
            self.place_restart_control(&mut button, &screen);
            scene.entities.push(button);
        }
    }

    #[cfg(all(feature = "render", not(target_arch = "wasm32")))]
    pub(crate) fn prepared_restart_control(
        &self,
        view: &crate::camera::View,
        aspect: f32,
    ) -> Option<Entity> {
        self.puzzle.can_restart(&self.goals).then(|| {
            let mut button = restart_button();
            self.place_restart_control(&mut button, &crate::hud::Screen::new(view, aspect));
            button
        })
    }

    #[cfg(all(
        feature = "render",
        feature = "zero-alloc",
        target_os = "macos",
        target_arch = "aarch64"
    ))]
    pub(crate) fn reserved_render_entities(&self) -> &[Entity] {
        &self.authored.entities[self.authored_count..]
    }

    fn place_restart_control(&self, button: &mut Entity, screen: &crate::hud::Screen<'_>) {
        let caption = &mut button.ui.as_mut().unwrap().caption;
        caption.clear();
        caption.push_str(
            self.options
                .language
                .text("다시 시작", "Play again", "もう一度プレイ"),
        );
        screen.place(
            button,
            [0., -3.6],
            [(screen.aspect * 8.).min(3.4), 0.70],
            897.,
        );
    }

    /// Current world as a scene document, including live spawned instances.
    pub fn snapshot(&self) -> Scene {
        // Only presentation and serialization reconstruct the authoring document.
        let mut scene = self.authored.clone();
        self.write_snapshot(
            &mut scene,
            Some(&mut Vec::new()),
            None,
            &mut ComponentSpares::default(),
        );
        let start = scene.entities.len();
        self.gameplay.prepare_presentation(&mut scene.entities);
        self.gameplay.present(&mut scene.entities[start..]);
        scene.entities.retain(|entity| !entity.id.is_nil());
        scene
    }

    fn checkpoint_snapshot(&self) -> Scene {
        let mut scene = self.authored.clone();
        self.write_snapshot(&mut scene, None, None, &mut ComponentSpares::default());
        if self.spawner.is_some() {
            // Reserved rows that are not live are not part of the world.
            scene.entities.retain(|entity| !entity.id.is_nil());
        }
        scene
    }

    fn particle_draw_capacity(&self) -> usize {
        self.particle_pools.iter().map(|(index, _)| {
            usize::from(self.authored.entities[*index].emitter.as_ref().unwrap().system.as_ref().unwrap().capacity)
        }).sum()
    }

    fn write_snapshot(
        &self,
        scene: &mut Scene,
        particles: Option<&mut Vec<Entity>>,
        mut hidden_parts: Option<&mut Vec<HiddenPresentation>>,
        component_spares: &mut ComponentSpares,
    ) {
        scene.graphics = self.graphics;
        scene.material_time = if self.authored.entities.iter().any(|entity| entity.visual.as_ref().is_some_and(|visual|
            matches!(visual.material_program, Some(crate::material::MaterialProgram::WgslV2 { .. }))))
        {
            self.elapsed
        } else {
            0.
        };
        for (index, (tile, original)) in scene.tiles.iter_mut().zip(&self.authored.tiles).enumerate() {
            tile.texture = original.texture;
            tile.region = original.region;
            if let Some(Some(definition)) = self.tile_bindings.get(index) {
                if let Some(frame) = definition.clip
                    .and_then(|clip| self.authored.tile_animations.clips.get(&clip))
                    .and_then(|clip| clip.frame(self.elapsed, definition.appearance))
                {
                    tile.texture = Some(frame.texture);
                    tile.region = frame.region;
                }
            } else if let Some(clip) = tile.texture.and_then(|id| scene.tile_clips.get(&id)) {
                tile.texture = clip.frame(self.elapsed);
                if tile.texture.is_none() {
                    tile.region = None;
                }
            }
        }
        for (index, (((handle, t), entity), original)) in self
            .transforms
            .iter()
            .zip(&mut scene.entities)
            .zip(&self.authored.entities)
            .enumerate()
        {
            entity.transform.clone_from(t);
            entity.id = original.id;
            entity.parent = original.parent;
            entity.water = original.water;
            entity.camera = original.camera.map(|mut camera| {
                if let Some(effects) = self.overrides.camera_effects.get(handle) {
                    camera.effects = *effects;
                }
                camera
            });
            if let Some(light) = &mut entity.light {
                light.color[3] = if original.id.is_nil() {
                    0.
                } else {
                    self.direction.light_opacity(index)
                        .unwrap_or_else(|| original.light.as_ref().unwrap().color[3])
                };
            }
            // A reserved row that is not live keeps its component maps, so its next
            // activation writes the values in place; rows without an ID are never shown or
            // hashed.
            if !original.id.is_nil() {
                self.components.retain_snapshot_members(
                    handle,
                    &mut entity.components,
                    component_spares,
                );
            }
            let door_open = self.puzzle.door_open(handle);
            let hidden = original.id.is_nil()
                || door_open == Some(true)
                || self.victory_visibility.get(handle) == Some(&false)
                || self.overrides.hidden.get(handle) == Some(&true);
            if let Some(open) = door_open {
                entity.body = if open { None } else { original.body.clone() };
            }
            if hidden {
                let visual = entity.visual.take();
                let ui = entity.ui.take();
                if let Some(parts) = &mut hidden_parts {
                    parts.push(HiddenPresentation { index, visual, ui });
                }
            }
            if !hidden && let Some(source) = &original.visual {
                let visual = entity.visual.get_or_insert_with(|| source.clone());
                visual.texture = source.texture;
                visual.region = source.region;
                visual.size = source.size;
                visual.shape.clone_from(&source.shape);
                visual.flip_x = source.flip_x;
                visual.flip_y = source.flip_y;
                visual.pivot = source.pivot;
                visual.sort_order = source.sort_order;
                visual.blend = source.blend;
                visual.nine_slice = source.nine_slice;
                visual.repeat = source.repeat;
                visual.render_pivot = None;
                visual.render_trim = None;
                visual.render_protection = None;
                // A cached visual may still carry the previous occupant's tint.
                visual.color = self.overrides.tint.get(handle).copied().unwrap_or(source.color);
            }
            if !hidden && let Some(source) = &original.ui {
                let ui = entity.ui.get_or_insert_with(|| source.clone());
                let language = self.options.language;
                let translated = source
                    .translation
                    .and_then(|id| self.localization.resolve(id, language))
                    .or_else(|| {
                        (language == crate::localization::GameLanguage::English)
                            .then_some(source.english.as_deref())
                            .flatten()
                    })
                    .unwrap_or(&source.caption);
                let translated = match self.overrides.captions.get(handle) {
                    Some((true, caption)) => caption.as_str(),
                    _ => translated,
                };
                ui.caption.clear();
                ui.caption.push_str(translated);
            }
            if let Some(v) = &mut entity.visual
                && let Some(clip) = &v.animation
            {
                v.texture = clip.frame(self.elapsed);
            }
            if let Some(ui) = &mut entity.ui
                && ui.settings_button
                && !ui.is_settings_gear()
                && ui.translation.is_none()
            {
                ui.caption.clear();
                ui.caption
                    .push_str(self.options.language.text("설정", "Settings", "設定"));
            }

            if let Some(platformer) = self.platformers.get(handle)
                && let Some(clips) = &platformer.animation
                && let Some(visual) = &mut entity.visual
            {
                visual.texture = Some(platformer.motion.texture(clips));
                visual.flip_x ^= platformer.motion.left;
            }
            if let (Some(animator), Some(set), Some(visual)) = (
                self.animators.get(handle),
                &entity.animation_set,
                &mut entity.visual,
            ) {
                if let Some(key) = animator.exposure(set) {
                    visual.texture = Some(key.texture);
                    if let Some([width, height]) = self.exposure_canvases.get(&key.texture) {
                        // Exposure geometry and protected-pixel digests refer to
                        // the original PNG. Present them in the selected canvas,
                        // then the draw list maps its local UVs back to the PNG.
                        let [x, y, w, h] = visual.region.map_or([0, 0, *width, *height], |r| {
                            [r.x, r.y, r.width, r.height]
                        });
                        visual.render_pivot = Some([
                            (key.pivot[0] - x as f32) / w as f32,
                            (key.pivot[1] - y as f32) / h as f32,
                        ]);
                        let local = |[left, top, rw, rh]: [u32; 4]| {
                            crate::frame_intent::PixelRegion([left - x, top - y, rw, rh]).uv([w, h])
                        };
                        visual.render_trim = key.geometry.trim.map(local);
                        visual.render_protection = key
                            .intent
                            .as_ref()
                            .and_then(|intent| intent.protected.as_ref())
                            .map(|mask| local(mask.bounds.0));
                    }
                } else {
                    visual.texture = animator.texture(set).or(visual.texture);
                }
            }
            if let Some(ui) = &mut entity.ui
                && let Some(effect) = self.switches.get(&entity.id)
            {
                ui.caption.push_str(if effect.enabled(scene.graphics) {
                    " ON"
                } else {
                    " OFF"
                });
            }
            if let Some(phase) = &mut entity.water {
                *phase = (*phase + self.elapsed).rem_euclid(std::f32::consts::TAU);
            }
        }
        self.components
            .write_snapshot(&mut scene.entities, component_spares);
        scene.particle_draws.clear();
        if let Some(particles) = particles {
            if !self.particle_ids.is_empty() {
                add_particles(
                    scene,
                    self.elapsed,
                    &self.dashes,
                    &self.particle_ids,
                    particles,
                );
            }
            for (index, pool) in &self.particle_pools {
                if scene.entities[*index].visual.is_some() {
                    pool.present(self.authored.entities[*index].emitter.as_ref().unwrap(), &mut scene.particle_draws);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// A named input and the frame a host builds with `action_index` run the same tick:
    /// same action events and the same state hash, with out-of-range axes read alike.
    #[test]
    fn frames_and_named_inputs_run_the_same_ticks() {
        let mut project = Project::new("Frames".into(), "platformer-2d").unwrap();
        project.settings.bindings.add("interact").unwrap();
        project.settings.bindings.add("map").unwrap();
        let mut named = Runtime::new(&project).unwrap();
        let mut framed = Runtime::new(&project).unwrap();
        assert_eq!(framed.action_index("map"), Some(1));
        assert_eq!(framed.action_index("jump"), None);
        assert_eq!(framed.action_index("unbound"), None);
        let mut map_changes = 0;
        for tick in 0..90 {
            let held = tick % 30 < 12;
            let input = Input {
                move_x: if held { 2. } else { f32::NAN },
                jump: tick % 20 == 5,
                actions: if held { vec!["map".into(), "unbound".into()] } else { Vec::new() },
                ..Default::default()
            };
            let mut frame = InputFrame {
                move_x: input.move_x,
                jump: input.jump,
                ..Default::default()
            };
            if held {
                frame.actions.insert(framed.action_index("map").unwrap());
            }
            named.step(1. / 60., input);
            framed.step_frame(1. / 60., &frame);
            assert_eq!(named.events.current(), framed.events.current(), "tick {tick}");
            for event in framed.events.current() {
                if let events::Event::ActionChanged { action, .. } = event {
                    assert_ne!(*action, events::Action::Custom(0), "interact was never held");
                    map_changes += usize::from(*action == events::Action::Custom(1));
                }
            }
        }
        // Pressed and released three times.
        assert_eq!(map_changes, 6);
        assert_eq!(
            checkpoint::state_hash(&named).unwrap(),
            checkpoint::state_hash(&framed).unwrap()
        );
    }

    #[test]
    fn editor_play_starts_at_authored_scene_and_preserves_export_entry() {
        let mut p = Project::new("Preview".into(), "scene-flow-2d").unwrap();
        let entry = p.flow.start.unwrap();
        let other = p
            .scenes()
            .find(|s| s.id != entry && Some(s.id) != p.flow.start_loading)
            .unwrap()
            .id;
        p.select_scene(other).unwrap();
        assert_eq!(
            Runtime::from_current_scene(&p).unwrap().active_scene().id,
            other
        );
        assert_eq!(
            Runtime::new(&p).unwrap().active_scene().id,
            p.flow.start_loading.unwrap_or(entry)
        );
    }
    #[test]
    fn platformer_jumps_and_respawns_without_any_goal() {
        let mut project = Project::new("Movement".into(), "platformer-2d").unwrap();
        let actor = &mut project.scene.entities[0];
        actor.set_goal_rule(None);
        let spawn = actor.transform.position;
        let id = actor.id;
        let encoded = serde_json::to_value(&actor).unwrap();
        assert!(
            encoded
                .pointer("/components/mir.player_controller/platformer/goal")
                .is_none()
        );
        assert!(encoded.pointer("/components/mir.goal_rule").is_none());
        let mut runtime = Runtime::new(&project).unwrap();
        let handle = runtime
            .entity_ids
            .iter()
            .find(|(_, uuid)| **uuid == id)
            .unwrap()
            .0;
        let dt = 1. / 60.;
        for _ in 0..60 {
            runtime.step(dt, Input::default());
        }
        let y = runtime.transforms.get(handle).unwrap().position[1];
        runtime.step(
            dt,
            Input {
                jump: true,
                ..Default::default()
            },
        );
        assert!(runtime.transforms.get(handle).unwrap().position[1] > y);
        runtime.transforms.get_mut(handle).unwrap().position[1] = -8.;
        runtime.step(dt, Input::default());
        assert_eq!(runtime.transforms.get(handle).unwrap().position, spawn);
        assert!(runtime.events.achievements().is_empty());
    }

    #[test]
    fn goal_rule_emits_once_without_body_or_controller() {
        let mut p = Project::new("Sensor".into(), "empty").unwrap();
        let mut actor = Entity::sprite("Actor", [0.; 3], [1.; 3], [1.; 4]);
        let target = Entity::sprite("Target", [0.; 3], [1.; 3], [1.; 4]);
        let (id, goal) = (actor.id, target.id);
        actor.set_goal_rule(Some(GoalRule {
            target: goal,
            victory_label: None,
        }));
        p.scene.entities.extend([actor, target]);
        let mut runtime = Runtime::new(&p).unwrap();
        let expected = events::Event::GoalReached { player: id, goal };
        runtime.step(1. / 60., Input::default());
        assert!(runtime.events.current().contains(&expected));
        runtime.step(1. / 60., Input::default());
        assert!(!runtime.events.current().contains(&expected));
    }
    #[test]
    fn platformer_restarts_after_falling_and_after_two_wins() {
        let project = Project::new("Beacon".into(), "platformer-2d").unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        let spawn = project.scene.entities[0].transform.position;
        let mut fell = false;
        for _ in 0..180 {
            runtime.step(
                1. / 60.,
                Input {
                    move_x: -1.,
                    ..Default::default()
                },
            );
            if runtime.snapshot().entities[0].transform.position == spawn {
                fell = true;
                break;
            }
        }
        assert!(fell);
        for _ in 0..2 {
            for tick in 0..145 {
                runtime.step(
                    1. / 60.,
                    Input {
                        move_x: if tick < 128 { 1. } else { 0. },
                        jump: matches!(tick, 30 | 76 | 140),
                        ..Default::default()
                    },
                );
                if tick == 130 {
                    assert!(runtime.snapshot().entities[2].ui.is_some());
                }
            }
            let scene = runtime.snapshot();
            assert_eq!(scene.entities[0].transform.position[0], spawn[0]);
            assert!(scene.entities[2].ui.is_none());
        }
    }
    #[test]
    fn rotated_collider_accounts_for_nonuniform_scale() {
        let mut entity = Entity::sprite("Box", [0.; 3], [3., 1., 1.], [1.; 4]);
        entity.transform.scale = [-2., 1., 1.];
        entity.transform.rotation =
            glam::Quat::from_rotation_z(std::f32::consts::FRAC_PI_2).to_array();
        let [width, height] = collider_size(
            entity.transform.matrix(),
            entity.visual.as_ref().unwrap().size,
        );
        assert!((width - 1.).abs() < 0.00001 && (height - 6.).abs() < 0.00001);
    }

    #[test]
    fn emitter_preview_is_deterministic_and_runtime_only() {
        let mut p = Project::new("Particles".into(), "starter-2d").unwrap();
        let e = &mut p.scene.entities[0];
        e.emitter = Some(Emitter {
            particles: 4,
            speed: 2.,
            lifetime: 1.,
            system: None,
        });
        e.disc_material = true;
        e.scanlines = true;
        let id = e.id;
        let mut runtime = Runtime::new(&p).unwrap();
        for _ in 0..30 {
            runtime.step(1. / 60., Input::default());
        }
        let frame = runtime.snapshot();
        assert_eq!(frame, runtime.snapshot());
        assert!(frame.entities.len() > p.scene.entities.len());
        for particle in &frame.entities[p.scene.entities.len()..] {
            assert_eq!(particle.parent, Some(id));
            assert!(particle.emitter.is_none() && particle.disc_material && !particle.scanlines);
        }
        p.scene.entities[0].emitter.as_mut().unwrap().speed = f32::NAN;
        assert!(p.validate().is_err());
    }

    #[test]
    fn particle_pools_replay_without_expanding_entities_and_keep_legacy_json() {
        let mut project = Project::new("Particle pool".into(), "empty").unwrap();
        let mut source = Entity::sprite("Source", [0.; 3], [1.; 3], [1.; 4]);
        let legacy = Emitter::default();
        assert_eq!(serde_json::to_value(&legacy).unwrap(), serde_json::json!({
            "particles": 16, "speed": 2., "lifetime": 1.
        }));
        source.emitter = Some(Emitter {
            system: Some(ParticleSystem2D {
                capacity: 16,
                rate: 60,
                bursts: vec![ParticleBurst { tick: 1, count: 4 }],
                gravity: [0., -2.],
                shape: ParticleShape2D::Disk { radius: 0.25 },
                ..Default::default()
            }),
            lifetime: 0.25,
            ..Default::default()
        });
        project.scene.entities.push(source);
        project.validate().unwrap();
        let json = serde_json::to_string(&project).unwrap();
        let restored: Project = serde_json::from_str(&json).unwrap();
        let mut a = Runtime::new(&project).unwrap();
        let mut b = Runtime::new(&restored).unwrap();
        let mut frame = PresentationFrame::default();
        let view = crate::camera::View::default();
        let ptr = frame.update(&a, &view).particle_draws.as_ptr();
        for _ in 0..120 {
            a.step(1. / 60., Input::default());
            b.step(1. / 60., Input::default());
            let scene = frame.update(&a, &view);
            assert_eq!(scene.particle_draws, b.snapshot().particle_draws);
            assert_eq!(scene.particle_draws.as_ptr(), ptr);
            assert_eq!(scene.entities.len(), 1);
            assert!(scene.particle_draws.len() <= 16);
        }
        assert_eq!(frame.update(&a, &view).particle_draws.len(), 15);
        assert_eq!(checkpoint::state_hash(&a).unwrap(), checkpoint::state_hash(&b).unwrap());
        assert!(serde_json::to_value(frame.update(&a, &view)).unwrap().get("particle_draws").is_none());
        project.scene.entities[0].emitter.as_mut().unwrap().system.as_mut().unwrap().gravity[0] = f32::NAN;
        assert!(project.validate().is_err());
    }

    pub(super) fn install_module(project: &mut Project, path: &str, module: &str) {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        project.scripts.insert(path.into(), "// Game logic".into());
        project.rust_modules.insert(
            path.into(),
            STANDARD.encode(wat::parse_str(module).unwrap()),
        );
    }

    pub(super) fn install_callback(
        project: &mut Project,
        path: &str,
        callback: &str,
        data: &str,
        body: &str,
    ) {
        let module = format!(
            r#"(module
            (import "mir_v1" "move_by" (func $move (param f32 f32 f32)))
            (import "mir_v1" "set_velocity" (func $velocity (param f32 f32)))
            (import "mir_v1" "number" (func $get (param i32 i32 i32 i32) (result f64)))
            (import "mir_v1" "set_number" (func $set (param i32 i32 i32 i32 f64)))
            (import "mir_v1" "remove_component" (func $remove (param i32 i32)))
            (import "mir_v1" "action" (func $action (param i32 i32) (result i32)))
            (import "mir_v1" "event_count" (func $count (result i32)))
            (import "mir_v1" "event_action" (func $event (param i32 i32 i32) (result i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "{data}")
            (func (export "{callback}") (param $x f32) (param $y f32) (param $dt f32) (param $flags i32) {body}))"#
        );
        install_module(project, path, &module);
    }

    /// UUIDs of the user event fixture's sender, receiver and bystander entities.
    pub(super) const USER_SENDER: u128 = 0x11 | 0x22 << 64;
    pub(super) const USER_RECEIVER: u128 = 0x33 | 0x44 << 64;
    pub(super) const USER_BYSTANDER: u128 = 0x55 | 0x66 << 64;

    /// Guest memory offsets of ASCII strings laid out in one data segment.
    pub(super) struct GuestStrings(Vec<(String, usize)>);

    impl GuestStrings {
        pub(super) fn new(strings: &[&str]) -> Self {
            let mut offset = 0;
            Self(
                strings
                    .iter()
                    .map(|text| {
                        let at = offset;
                        offset += text.len();
                        (text.to_string(), at)
                    })
                    .collect(),
            )
        }

        pub(super) fn data(&self) -> String {
            self.0.iter().map(|(text, _)| text.as_str()).collect()
        }

        /// `(i32.const pointer) (i32.const length)` of `text`.
        pub(super) fn arg(&self, text: &str) -> String {
            let (text, at) = self
                .0
                .iter()
                .find(|(known, _)| known == text)
                .expect("string is laid out");
            format!("(i32.const {at}) (i32.const {})", text.len())
        }
    }

    pub(super) const USER_STRINGS: &[&str] = &[
        "ping",
        "number",
        "flag",
        "offset",
        "tint",
        "who",
        "icon",
        "chime",
        "label",
        "mode",
        "hi",
        "b",
        "sounds/bell.ogg",
        "ghost",
    ];

    /// A project whose sender emits `ping` to the receiver and as a broadcast when jump is held,
    /// then runs `after_send`. Receiver and bystander check the payloads they read and move
    /// +x per targeted and +y per broadcast event.
    pub(super) fn user_event_project(after_send: &str) -> Project {
        let mut project = Project::new("User events".into(), "empty").unwrap();
        project.events.insert(
            "ping".into(),
            serde_json::from_value(serde_json::json!({"fields": {
                "number": {"type": "number", "default": 1},
                "flag": {"type": "boolean", "default": false},
                "offset": {"type": "vec2", "default": [0, 0]},
                "tint": {"type": "color", "default": [0, 0, 0, 1]},
                "who": {"type": "entity"},
                "icon": {"type": "asset", "asset": "texture"},
                "chime": {"type": "asset", "asset": "sound"},
                "label": {"type": "string", "default": "def"},
                "mode": {"type": "enum", "options": ["a", "b"], "default": "a"},
            }}))
            .unwrap(),
        );
        project.events.insert("ghost".into(), Default::default());
        for (name, id, path) in [
            ("Sender", USER_SENDER, "scripts/send.rs"),
            ("Receiver", USER_RECEIVER, "scripts/read.rs"),
            ("Bystander", USER_BYSTANDER, "scripts/read.rs"),
        ] {
            let mut entity = Entity::empty(name, [0.; 3]);
            entity.id = Uuid::from_u128(id);
            entity.script = Some(path.into());
            project.scene.entities.push(entity);
        }
        let s = GuestStrings::new(USER_STRINGS);
        let (lo, hi) = (
            USER_RECEIVER as u64 as i64,
            (USER_RECEIVER >> 64) as u64 as i64,
        );
        let (sender_lo, sender_hi) = (USER_SENDER as u64 as i64, (USER_SENDER >> 64) as u64 as i64);
        let send = format!(
            r#"(module
            (import "mir_v1" "user_event_begin" (func $begin (param i32 i32 i64 i64) (result i32)))
            (import "mir_v1" "user_event_number" (func $number (param i32 i32 f64)))
            (import "mir_v1" "user_event_boolean" (func $boolean (param i32 i32 i32)))
            (import "mir_v1" "user_event_vec2" (func $vec2 (param i32 i32 f64 f64)))
            (import "mir_v1" "user_event_color" (func $color (param i32 i32 f32 f32 f32 f32)))
            (import "mir_v1" "user_event_id" (func $id (param i32 i32 i64 i64)))
            (import "mir_v1" "user_event_text" (func $text (param i32 i32 i32 i32)))
            (import "mir_v1" "user_event_send" (func $send (result i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "{data}")
            (func (export "mir_fixed_update") (param f32 f32 f32 i32)
                (if (i32.eqz (i32.and (local.get 3) (i32.const 1))) (then return))
                (drop (call $begin {ping} (i64.const {lo}) (i64.const {hi})))
                (call $number {number} (f64.const 2.5))
                (call $boolean {flag} (i32.const 1))
                (call $vec2 {offset} (f64.const 3) (f64.const 4))
                (call $color {tint} (f32.const 0.25) (f32.const 0.5) (f32.const 0.75) (f32.const 1))
                (call $id {who} (i64.const {sender_lo}) (i64.const {sender_hi}))
                (call $text {label} {hi_text})
                (call $text {mode} {b})
                (call $text {chime} {bell})
                (if (i32.ne (call $send) (i32.const 1)) (then unreachable))
                (drop (call $begin {ping} (i64.const 0) (i64.const 0)))
                (if (i32.ne (call $send) (i32.const 1)) (then unreachable))
                {after_send}))"#,
            data = s.data(),
            ping = s.arg("ping"),
            number = s.arg("number"),
            flag = s.arg("flag"),
            offset = s.arg("offset"),
            tint = s.arg("tint"),
            who = s.arg("who"),
            label = s.arg("label"),
            hi_text = s.arg("hi"),
            mode = s.arg("mode"),
            b = s.arg("b"),
            chime = s.arg("chime"),
            bell = s.arg("sounds/bell.ogg"),
        );
        install_module(&mut project, "scripts/send.rs", &send);
        let read = format!(
            r#"(module
            (import "mir_v1" "move_by" (func $move (param f32 f32 f32)))
            (import "mir_v1" "event_count" (func $count (result i32)))
            (import "mir_v1" "event_user_is" (func $is (param i32 i32 i32) (result i32)))
            (import "mir_v1" "event_user_number" (func $number (param i32 i32 i32) (result f64)))
            (import "mir_v1" "event_user_boolean" (func $boolean (param i32 i32 i32) (result i32)))
            (import "mir_v1" "event_user_number_at" (func $at (param i32 i32 i32 i32 i32) (result f64)))
            (import "mir_v1" "event_user_id_part" (func $id (param i32 i32 i32 i32 i32) (result i64)))
            (import "mir_v1" "event_user_text" (func $text (param i32 i32 i32 i32 i32) (result i32)))
            (import "mir_v1" "event_user_party_part" (func $party (param i32 i32 i32) (result i64)))
            (memory (export "memory") 1)
            (data (i32.const 0) "{data}")
            (func (export "mir_fixed_update") (param f32 f32 f32 i32) (local $i i32)
                (block $done (loop $next
                    (br_if $done (i32.ge_u (local.get $i) (call $count)))
                    (if (call $is (local.get $i) {ghost}) (then unreachable))
                    (if (call $is (local.get $i) {ping}) (then
                        (if (i64.ne (call $party (local.get $i) (i32.const 0) (i32.const 0)) (i64.const {sender_lo})) (then unreachable))
                        (if (i64.ne (call $party (local.get $i) (i32.const 1) (i32.const 0)) (i64.const 0)) (then
                            (if (f64.ne (call $number (local.get $i) {number}) (f64.const 2.5)) (then unreachable))
                            (if (i32.ne (call $boolean (local.get $i) {flag}) (i32.const 1)) (then unreachable))
                            (if (f64.ne (call $at (local.get $i) {offset} (i32.const 0) (i32.const 1)) (f64.const 4)) (then unreachable))
                            (if (f64.ne (call $at (local.get $i) {tint} (i32.const 1) (i32.const 2)) (f64.const 0.75)) (then unreachable))
                            (if (i64.ne (call $id (local.get $i) {who} (i32.const 0) (i32.const 1)) (i64.const {sender_hi})) (then unreachable))
                            ;; Reading a field as another type finds nothing.
                            (if (f64.eq (call $at (local.get $i) {tint} (i32.const 0) (i32.const 0)) (call $at (local.get $i) {tint} (i32.const 0) (i32.const 0))) (then unreachable))
                            (if (f64.eq (call $at (local.get $i) {offset} (i32.const 1) (i32.const 0)) (call $at (local.get $i) {offset} (i32.const 1) (i32.const 0))) (then unreachable))
                            (if (i64.ne (call $id (local.get $i) {who} (i32.const 1) (i32.const 1)) (i64.const 0)) (then unreachable))
                            (if (i32.ne (call $text (local.get $i) {label} (i32.const 1024) (i32.const 256)) (i32.const 2)) (then unreachable))
                            (if (i32.ne (i32.load16_u (i32.const 1024)) (i32.const 0x6968)) (then unreachable))
                            (if (i32.ne (call $text (local.get $i) {mode} (i32.const 1024) (i32.const 256)) (i32.const 1)) (then unreachable))
                            (if (i32.ne (i32.load8_u (i32.const 1024)) (i32.const 98)) (then unreachable))
                            (if (i32.ne (call $text (local.get $i) {chime} (i32.const 1024) (i32.const 256)) (i32.const 15)) (then unreachable))
                            (call $move (f32.const 1) (f32.const 0) (f32.const 0)))
                        (else
                            (if (f64.ne (call $number (local.get $i) {number}) (f64.const 1)) (then unreachable))
                            (if (i32.ne (call $boolean (local.get $i) {flag}) (i32.const 0)) (then unreachable))
                            (if (i64.ne (call $id (local.get $i) {who} (i32.const 0) (i32.const 0)) (i64.const 0)) (then unreachable))
                            (if (i32.ne (call $text (local.get $i) {chime} (i32.const 1024) (i32.const 256)) (i32.const -1)) (then unreachable))
                            (if (i32.ne (call $text (local.get $i) {label} (i32.const 1024) (i32.const 256)) (i32.const 3)) (then unreachable))
                            (if (i32.ne (call $text (local.get $i) {mode} (i32.const 1024) (i32.const 256)) (i32.const 1)) (then unreachable))
                            (if (i32.ne (i32.load8_u (i32.const 1024)) (i32.const 97)) (then unreachable))
                            (call $move (f32.const 0) (f32.const 1) (f32.const 0)))))
                    (else
                        ;; An event targeted at another entity, or not a user event, reads as nothing.
                        (if (i64.ne (call $party (local.get $i) (i32.const 0) (i32.const 0)) (i64.const 0)) (then unreachable))
                        (if (f64.eq (call $number (local.get $i) {number}) (call $number (local.get $i) {number})) (then unreachable))))
                    (local.set $i (i32.add (local.get $i) (i32.const 1)))
                    (br $next)))))"#,
            data = s.data(),
            ghost = s.arg("ghost"),
            ping = s.arg("ping"),
            number = s.arg("number"),
            flag = s.arg("flag"),
            offset = s.arg("offset"),
            tint = s.arg("tint"),
            who = s.arg("who"),
            label = s.arg("label"),
            mode = s.arg("mode"),
            chime = s.arg("chime"),
        );
        install_module(&mut project, "scripts/read.rs", &read);
        project.validate().unwrap();
        project
    }

    pub(super) fn custom_project() -> Project {
        let mut project = Project::new("Custom".into(), "starter-2d").unwrap();
        project.components.insert(
            "Speed".into(),
            ComponentDefinition {
                fields: BTreeMap::from([(
                    "value".into(),
                    FieldDefinition {
                        kind: FieldType::Number,
                        default: serde_json::json!(2.0),
                    },
                )]),
            },
        );
        project.scene.entities[0].components.insert(
            "Speed".into(),
            BTreeMap::from([("value".into(), serde_json::json!(2.0))]),
        );
        project.systems.push(SystemDefinition {
            name: "Accelerate".into(),
            script: "scripts/accelerate.rs".into(),
            query: vec!["Speed".into()],
            enabled: true,
            while_paused: false,
        });
        install_callback(&mut project, "scripts/accelerate.rs", "mir_update", "Speedvalue",
            "(call $set (i32.const 0) (i32.const 5) (i32.const 5) (i32.const 5)
                 (f64.add (call $get (i32.const 0) (i32.const 5) (i32.const 5) (i32.const 5)) (f64.const 1)))");
        project.systems.push(SystemDefinition {
            name: "Move".into(),
            script: "scripts/move.rs".into(),
            query: vec!["Speed".into()],
            enabled: true,
            while_paused: false,
        });
        install_callback(
            &mut project,
            "scripts/move.rs",
            "mir_update",
            "Speedvalue",
            "(call $move (f32.mul (f32.demote_f64 (call $get (i32.const 0) (i32.const 5) (i32.const 5) (i32.const 5))) (local.get $dt)) (f32.const 0) (f32.const 0))",
        );
        project
    }
    #[test]
    fn query_systems_preserve_order_mutate_components_and_isolate_document() {
        let project = custom_project();
        let original = project.clone();
        let mut runtime = Runtime::new(&project).unwrap();
        runtime.step(1. / 60., Input::default());
        let scene = runtime.snapshot();
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
        assert_eq!(
            scene.entities[0].components["Speed"]["value"],
            serde_json::json!(3.0)
        );
        assert!((scene.entities[0].transform.position[0] - 0.05).abs() < 0.00001);
        assert_eq!(
            scene.entities[1].transform,
            project.scene.entities[1].transform
        );
        assert_eq!(project, original);
    }
    #[test]
    fn query_cache_refreshes_when_a_previous_system_removes_a_component() {
        let mut project = custom_project();
        // Warm both query caches before removing the component on the second tick.
        install_callback(
            &mut project,
            "scripts/accelerate.rs",
            "mir_update",
            "Speed",
            "(if (i32.and (local.get $flags) (i32.const 1)) (then (call $remove (i32.const 0) (i32.const 5))))",
        );
        let mut runtime = Runtime::new(&project).unwrap();
        runtime.step(1. / 60., Input::default());
        let x = runtime.snapshot().entities[0].transform.position[0];
        runtime.step(
            1. / 60.,
            Input {
                jump: true,
                ..Default::default()
            },
        );
        runtime.step(1. / 60., Input::default());
        assert!(runtime.diagnostics.is_empty());
        let scene = runtime.snapshot();
        assert!(scene.entities[0].components.is_empty());
        assert_eq!(x, scene.entities[0].transform.position[0]);
    }
    #[test]
    fn system_failure_discards_commands_and_typed_component_mutations() {
        let mut project = custom_project();
        project.systems.truncate(1);
        install_callback(
            &mut project,
            "scripts/accelerate.rs",
            "mir_update",
            "Speedvalue",
            "(call $move (f32.const 10) (f32.const 0) (f32.const 0))
             (call $set (i32.const 0) (i32.const 5) (i32.const 5) (i32.const 5) (f64.const 8))
             (call $set (i32.const 0) (i32.const 5) (i32.const 5) (i32.const 5) (f64.const nan))",
        );
        let mut runtime = Runtime::new(&project).unwrap();
        runtime.step(1. / 60., Input::default());
        runtime.step(1. / 60., Input::default());
        assert_eq!(runtime.diagnostics.len(), 1);
        assert_eq!(runtime.snapshot(), project.scene);
    }
    #[test]
    fn systems_read_and_write_structured_component_fields() {
        let mut project = Project::new("Fields".into(), "starter-2d").unwrap();
        let other = Entity::sprite("Other", [1., 0., 0.], [1.; 3], [1.; 4]);
        let other_id = other.id;
        project.scene.entities.push(other);
        let definition: ComponentDefinition =
            serde_json::from_value(serde_json::json!({"fields": {
                "stops": {"type": "list", "item": {"type": "number"}, "max": 3},
                "offset": {"type": "vec2", "default": [0, 0]},
                "target": {"type": "entity"},
                "who": {"type": "list", "item": {"type": "entity"}, "max": 2},
                "mode": {"type": "enum", "options": ["idle", "chase"], "default": "idle"},
                "cue": {"type": "asset", "asset": "sound"},
            }}))
            .unwrap();
        let mut values: BTreeMap<String, serde_json::Value> = definition
            .fields
            .iter()
            .map(|(name, field)| (name.clone(), field.default.clone()))
            .collect();
        values.insert("target".into(), other_id.to_string().into());
        project.components.insert("Patrol".into(), definition);
        project.scene.entities[0]
            .components
            .insert("Patrol".into(), values);
        project.systems.push(SystemDefinition {
            name: "Patrol".into(),
            script: "scripts/patrol.rs".into(),
            query: vec!["Patrol".into()],
            enabled: true,
            while_paused: false,
        });
        // Patrol@0 stops@6 offset@11 target@17 who@23 mode@26 chase@30 cue@35 sounds/a.ogg@38
        let module = |mode: &str| {
            format!(
                r#"(module
            (import "mir_v1" "set_len" (func $len (param i32 i32 i32 i32 i32)))
            (import "mir_v1" "set_number_at" (func $num (param i32 i32 i32 i32 i32 f64)))
            (import "mir_v1" "component_id_part" (func $id (param i32 i32 i32 i32 i32 i32) (result i64)))
            (import "mir_v1" "set_component_id" (func $set_id (param i32 i32 i32 i32 i32 i64 i64)))
            (import "mir_v1" "set_text" (func $text (param i32 i32 i32 i32 i32 i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "Patrolstopsoffsettargetwhomode{mode}cuesounds/a.ogg")
            (func (export "mir_update") (param f32 f32 f32 i32)
              (call $len (i32.const 0) (i32.const 6) (i32.const 6) (i32.const 5) (i32.const 2))
              (call $num (i32.const 0) (i32.const 6) (i32.const 6) (i32.const 5) (i32.const 1) (f64.const 5))
              (call $num (i32.const 0) (i32.const 6) (i32.const 11) (i32.const 6) (i32.const 0) (f64.const 3))
              (call $len (i32.const 0) (i32.const 6) (i32.const 23) (i32.const 3) (i32.const 1))
              (call $set_id (i32.const 0) (i32.const 6) (i32.const 23) (i32.const 3) (i32.const 0)
                (call $id (i32.const 0) (i32.const 6) (i32.const 17) (i32.const 6) (i32.const -1) (i32.const 0))
                (call $id (i32.const 0) (i32.const 6) (i32.const 17) (i32.const 6) (i32.const -1) (i32.const 1)))
              (call $text (i32.const 0) (i32.const 6) (i32.const 26) (i32.const 4) (i32.const 30) (i32.const 5))
              (call $text (i32.const 0) (i32.const 6) (i32.const 35) (i32.const 3) (i32.const 38) (i32.const 12))))"#
            )
        };
        install_module(&mut project, "scripts/patrol.rs", &module("chase"));
        project.validate().unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        runtime.step(1. / 60., Input::default());
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
        let patrol = &runtime.snapshot().entities[0].components["Patrol"];
        assert_eq!(patrol["stops"], serde_json::json!([0.0, 5.0]));
        assert_eq!(patrol["offset"], serde_json::json!([3.0, 0.0]));
        assert_eq!(patrol["who"], serde_json::json!([other_id.to_string()]));
        assert_eq!(patrol["mode"], "chase");
        assert_eq!(patrol["cue"], "sounds/a.ogg");

        // "chasx" is not an option: the commit check refuses the whole record.
        install_module(&mut project, "scripts/patrol.rs", &module("chasx"));
        let mut runtime = Runtime::new(&project).unwrap();
        runtime.step(1. / 60., Input::default());
        assert_eq!(runtime.diagnostics.len(), 1);
        assert_eq!(
            runtime.snapshot().entities[0].components,
            project.scene.entities[0].components
        );
    }
    #[test]
    fn disabled_systems_do_not_run() {
        let mut project = custom_project();
        for system in &mut project.systems {
            system.enabled = false;
        }
        let mut runtime = Runtime::new(&project).unwrap();
        runtime.step(1. / 60., Input::default());
        assert!(runtime.diagnostics.is_empty());
        assert_eq!(runtime.snapshot(), project.scene);
    }
    #[test]
    fn validation_requires_callbacks_for_active_script_roles() {
        let mut project = custom_project();
        let path = project.systems[0].script.clone();
        project.scene.entities[0].script = Some(path.clone());
        let disabled_path = project.systems[1].script.clone();
        project.systems[1].enabled = false;
        install_module(&mut project, &disabled_path, "(module)");
        install_module(&mut project, &path, "(module)");
        let diagnostics = validate_scripts(&project);
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].file, path);
        assert!(diagnostics[0].message.contains("on_fixed_update"));
        assert!(diagnostics[0].message.contains("on_update"));
        install_module(
            &mut project,
            &path,
            r#"(module
            (func (export "mir_fixed_update") (param f32 f32 f32 i32))
            (func (export "mir_update") (param f32 f32 f32 i32)))"#,
        );
        assert!(validate_scripts(&project).is_empty());
    }

    #[test]
    fn rigidbody_material_bounces_and_removes_tangent_speed_on_contact() {
        let mut p = Project::new("Material".into(), "empty").unwrap();
        let mut moving = Entity::sprite("Moving", [0., 0.6, 0.], [1.; 3], [1.; 4]);
        moving.body = Some(Body {
            gravity: 0.,
            initial_velocity: [3., -9.],
            ..Default::default()
        });
        let mut floor = Entity::sprite("Floor", [0., -0.5, 0.], [10., 1., 1.], [1.; 4]);
        floor.body = Some(Body {
            kind: BodyKind::Static,
            restitution: 0.5,
            friction: 1.,
            ..Default::default()
        });
        p.scene.entities = vec![moving, floor];
        let mut rt = Runtime::new(&p).unwrap();
        rt.step(1. / 30., Input::default());
        let first = rt.snapshot().entities[0].transform.position;
        assert!((first[1] - 0.5).abs() < 1e-5);
        rt.step(1. / 30., Input::default());
        let next = rt.snapshot().entities[0].transform.position;
        assert!((next[0] - first[0]).abs() < 1e-5 && (next[1] - 0.65).abs() < 1e-5);
    }

    #[test]
    fn initial_velocity_damping_and_angular_speed_are_simulated_only() {
        let mut p = Project::new("Spin".into(), "starter-2d").unwrap();
        let e = &mut p.scene.entities[0];
        e.body = Some(RigidBody2D {
            gravity: 0.,
            initial_velocity: [6., 0.],
            linear_damping: 10.,
            angular_velocity: -90.,
            ..Default::default()
        });
        let original = e.transform.clone();
        let dt = 1. / 60.;
        let mut rt = Runtime::new(&p).unwrap();
        rt.step(dt, Input::default());
        let t = rt.snapshot().entities[0].transform.clone();
        assert!((t.position[0] - 6. * (-10. * dt).exp() * dt).abs() < 1e-5);
        let expected = glam::Quat::from_rotation_z((-90_f32).to_radians() * dt);
        assert!(glam::Quat::from_array(t.rotation).abs_diff_eq(expected, 1e-5));
        assert_eq!(p.scene.entities[0].transform, original);
        p.scene.entities[0].body.as_mut().unwrap().restitution = 1.1;
        assert!(p.validate().is_err());
    }

    #[test]
    fn controller_drives_a_body_against_a_wall_and_older_body_defaults_load() {
        let mut p = Project::new("Controller".into(), "starter-2d").unwrap();
        assert!(p.scene.entities[0].script.is_none());
        p.scene.entities[0].body = Some(Body {
            gravity: 0.,
            ..Default::default()
        });
        let mut wall = Entity::sprite("Wall", [1., 0., 0.], [1.; 3], [1.; 4]);
        wall.body = Some(Body {
            kind: BodyKind::Static,
            ..Default::default()
        });
        p.scene.entities.push(wall);
        let mut rt = Runtime::new(&p).unwrap();
        for _ in 0..30 {
            rt.step(
                1. / 60.,
                Input {
                    move_x: 1.,
                    ..Default::default()
                },
            );
        }
        assert!((rt.snapshot().entities[0].transform.position[0] - 0.1).abs() < 1e-5);
        let mut legacy = serde_json::to_value(&p).unwrap();
        let e = &mut legacy["scene"]["entities"][0];
        let components = e["components"].as_object_mut().unwrap();
        assert!(components.remove("mir.player_controller").is_some());
        e["body"] = serde_json::json!({"kind":"dynamic","gravity":0.0});
        let old: Project = serde_json::from_value(legacy).unwrap();
        assert_eq!(old.scene.entities[0].body.as_ref().unwrap().friction, 0.);
    }

    #[test]
    fn fast_body_stops_at_nearest_thin_obstacle() {
        let mut project = Project::new("Physics".into(), "empty").unwrap();
        let path = "scripts/fast.rs".to_owned();
        install_callback(
            &mut project,
            &path,
            "mir_fixed_update",
            "",
            "(call $velocity (f32.const 1000) (f32.const 0))",
        );
        let mut moving = Entity::sprite("Moving", [0.; 3], [1.; 3], [1.; 4]);
        moving.script = Some(path);
        moving.body = Some(Body {
            kind: BodyKind::Dynamic,
            gravity: 0.,
            ..Default::default()
        });
        project.scene.entities.push(moving);
        for x in [8., 4.] {
            let mut wall = Entity::sprite("Wall", [x, 0., 0.], [0.2, 3., 1.], [1.; 4]);
            wall.body = Some(Body {
                kind: BodyKind::Static,
                gravity: 0.,
                ..Default::default()
            });
            project.scene.entities.push(wall);
        }
        for _ in 0..2 {
            let mut runtime = Runtime::new(&project).unwrap();
            runtime.step(1. / 30., Input::default());
            let position = runtime.snapshot().entities[0].transform.position;
            assert!((position[0] - 3.4).abs() < 1e-5, "{position:?}");
            project.scene.entities.swap(1, 2);
        }
    }

    #[test]
    fn falling_body_reaches_floor_without_sideways_teleport() {
        let mut project = Project::new("Physics".into(), "empty").unwrap();
        let mut moving = Entity::sprite("Moving", [0., 0.1, 0.], [1.; 3], [1.; 4]);
        moving.body = Some(Body {
            kind: BodyKind::Dynamic,
            gravity: 10.,
            ..Default::default()
        });
        let mut floor = Entity::sprite("Floor", [0., -0.5, 0.], [10., 1., 1.], [1.; 4]);
        floor.body = Some(Body {
            kind: BodyKind::Static,
            gravity: 0.,
            ..Default::default()
        });
        project.scene.entities = vec![moving, floor];
        let mut runtime = Runtime::new(&project).unwrap();
        for _ in 0..30 {
            runtime.step(1. / 60., Input::default());
        }
        assert_eq!(
            runtime.snapshot().entities[0].transform.position,
            [0., 0.5, 0.]
        );
    }

    #[test]
    fn nan_input_is_neutral_without_disabling_the_script() {
        let mut project = Project::new("Input".into(), "starter-2d").unwrap();
        // Keep the controller and guest independent. The guest writes its two
        // axes to X/Y and advances Z once for each successful invocation.
        let path = "scripts/axes.rs";
        let mut probe = Entity::empty("Script axes", [0.; 3]);
        probe.script = Some(path.into());
        let id = probe.id;
        project.scene.entities.push(probe);
        install_callback(
            &mut project,
            path,
            "mir_fixed_update",
            "",
            "(call $move (local.get $x) (local.get $y) (f32.const 1))",
        );
        let mut runtime = Runtime::new(&project).unwrap();
        let start = project.scene.entities[0].transform.position;
        runtime.step(
            1. / 60.,
            Input {
                move_x: f32::NAN,
                move_y: 1.,
                ..Default::default()
            },
        );
        let result = runtime.snapshot().entities[0].transform.position;
        assert!(runtime.diagnostics.is_empty());
        assert_eq!(result[0], start[0]);
        assert!(result[1] > start[1]);
        let probe = runtime.entity_handle(id).unwrap();
        assert_eq!(runtime.transforms.get(probe).unwrap().position, [0., 1., 1.]);
        runtime.step(
            1. / 60.,
            Input {
                move_x: 0.5,
                move_y: -1.,
                ..Default::default()
            },
        );
        assert_eq!(runtime.transforms.get(probe).unwrap().position, [0.5, 0., 2.]);
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
    }

    #[test]
    fn play_isolated_from_document() {
        let project = Project::new("Test".into(), "starter-2d").unwrap();
        let original = project.clone();
        let mut runtime = Runtime::new(&project).unwrap();
        for _ in 0..60 {
            runtime.step(
                1. / 60.,
                Input {
                    move_x: 1.,
                    ..Default::default()
                },
            );
        }
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
        assert!(runtime.snapshot().entities[0].transform.position[0] > 3.9);
        assert_eq!(project, original);
    }
    #[test]
    fn infinite_loop_terminates_and_drops_queued_changes() {
        let mut project = Project::new("Test".into(), "starter-2d").unwrap();
        project.scene.entities[0].script = Some("scripts/player.rs".into());
        install_callback(
            &mut project,
            "scripts/player.rs",
            "mir_fixed_update",
            "",
            "(call $move (f32.const 1) (f32.const 0) (f32.const 0)) (loop $forever (br $forever))",
        );
        assert!(validate_scripts(&project).is_empty());
        let mut runtime = Runtime::new(&project).unwrap();
        runtime.step(1. / 60., Input::default());
        assert_eq!(runtime.diagnostics.len(), 1);
        assert!(runtime.diagnostics[0].message.contains("fuel"));
        assert_eq!(
            runtime.snapshot().entities[0].transform.position,
            project.scene.entities[0].transform.position
        );
    }
    #[test]
    fn reused_frame_matches_owned_snapshots_through_hud_settings_and_world_replacement() {
        let p = Project::new("Frames".into(), "platformer-2d").unwrap();
        let view = crate::camera::View::default();
        let mut frame = PresentationFrame::default();
        for _ in 0..2 {
            let mut runtime = Runtime::new(&p).unwrap();
            for tick in 0..150 {
                runtime.step(
                    1. / 60.,
                    Input {
                        move_x: 1.,
                        jump: matches!(tick, 30 | 76 | 140),
                        ..Default::default()
                    },
                );
                if tick == 12 || tick == 36 {
                    runtime.toggle_settings();
                }
                if tick == 14 || tick == 45 {
                    runtime.toggle_debug();
                }
                let expected = runtime.presentation_snapshot_for(&view);
                assert_eq!(frame.update(&runtime, &view), &expected);
            }
        }
    }
    #[test]
    fn named_binding_reaches_packaged_entity_script() {
        let mut p = Project::new("Controls".into(), "starter-2d").unwrap();
        p.settings.bindings.add("interact").unwrap();
        p.settings.bindings.0.last_mut().unwrap().keys[0] = Some("KeyE".into());
        let path = "scripts/player.rs";
        p.scene.entities[0].script = Some(path.into());
        install_callback(&mut p, path, "mir_fixed_update", "interact", "
            (if (call $action (i32.const 0) (i32.const 8)) (then (call $move (f32.const 1) (f32.const 0) (f32.const 0))))
            (if (call $count) (then (if (i32.eqz (call $event (i32.const 0) (i32.const 0) (i32.const 8))) (then (call $move (f32.const 2) (f32.const 0) (f32.const 0))))))");
        let bytes = crate::package::GamePackage::new(p).to_json().unwrap();
        let p = crate::package::GamePackage::from_json(&bytes)
            .unwrap()
            .project;
        let start = p.scene.entities[0].transform.position[0];
        let mut runtime = Runtime::new(&p).unwrap();
        runtime.step(
            1. / 60.,
            p.settings.bindings.input(&BTreeSet::from(["KeyE".into()])),
        );
        runtime.step(1. / 60., Input::default());
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
        assert_eq!(
            runtime.snapshot().entities[0].transform.position[0],
            start + 3.
        );
    }

    #[test]
    fn button_click_reaches_only_the_clicked_entity_script_for_one_tick() {
        let mut p = Project::new("UI".into(), "empty").unwrap();
        let mut button = Entity::ui_control(UiKind::Button, [0.; 3]);
        let path = "scripts/click.rs";
        install_callback(
            &mut p,
            path,
            "mir_fixed_update",
            "",
            "(if (i32.and (local.get $flags) (i32.const 4)) (then (call $move (f32.const 1) (f32.const 0) (f32.const 0))))",
        );
        button.script = Some(path.into());
        let mut label = Entity::ui_control(UiKind::Label, [0.; 3]);
        label.script = Some(path.into());
        let id = button.id;
        p.scene.entities = vec![button, label];
        let bytes = crate::package::GamePackage::new(p.clone())
            .to_json()
            .unwrap();
        let p = crate::package::GamePackage::from_json(&bytes)
            .unwrap()
            .project;
        let mut runtime = Runtime::new(&p).unwrap();
        runtime.step(
            1. / 60.,
            Input {
                clicked_button: Some(id),
                ..Default::default()
            },
        );
        runtime.step(1. / 60., Default::default());
        assert!(runtime.diagnostics.is_empty());
        let scene = runtime.snapshot();
        for e in &scene.entities {
            assert_eq!(e.transform.position[0], if e.id == id { 1. } else { 0. });
        }
    }
}
