//! Versioned replay checkpoints for a fixed-input single-player session.
use super::{Input, Runtime};

pub(super) mod external;
mod schema;
use crate::Project;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, io::{self, Write}};
use uuid::Uuid;

/// Largest checkpoint file accepted or written, in bytes (8 MiB).
pub const MAX_CHECKPOINT_BYTES: usize = 8 * 1024 * 1024;
const MAX_TICKS: u32 = 360_000;
const MAX_RUNS: usize = 65_536;
const VERSION: u32 = 2;
// Versions 3 and 4 belong to progress saves, not replay checkpoints.
const FRAME_VERSION: u32 = 5;
const PROGRESS_VERSION: u32 = 3;
const STRUCTURED_PROGRESS_VERSION: u32 = 4;
const SAVE_VERSION: u32 = 6;

/// One recorded player action, replayed in order to rebuild a session.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "op",
    content = "input",
    rename_all = "snake_case",
    deny_unknown_fields
)]
#[expect(
    clippy::large_enum_variant,
    reason = "Frame is recorded every tick into preallocated runs. Boxing it would allocate per input."
)]
pub enum Action {
    /// Advances one fixed 1/60 s tick with this input; replay requires both move axes in `-1..=1`.
    Tick(Input),
    /// An indexed tick, captured without allocating names or storing host-specific coordinates.
    Frame(#[serde(with = "crate::input::packed")] crate::input::InputFrame),
    /// Opens or closes the in-game settings menu.
    ToggleSettings,
    /// Toggles the debug overlay.
    ToggleDebug,
    /// Activates the settings menu control with this ID while the menu is open.
    PausedControl(uuid::Uuid),
    /// A force submitted by the host through [`Runtime::apply_force`].
    ApplyForce(Uuid, [f32; 2]),
    /// An impulse submitted by the host through [`Runtime::apply_impulse`].
    ApplyImpulse(Uuid, [f32; 2]),
    /// A host camera effect change through [`Runtime::set_camera_effects`].
    SetCameraEffects(Uuid, crate::camera::CameraEffects),
}

// Keep the inline action within one frame plus an aligned discriminant.
const _: () =
    assert!(size_of::<Action>() <= size_of::<crate::input::InputFrame>() + align_of::<Action>());

impl Action {
    fn valid_load(&self) -> bool {
        match self {
            Self::ApplyForce(id, v) | Self::ApplyImpulse(id, v) => {
                !id.is_nil() && super::valid_force(*v)
            }
            Self::SetCameraEffects(id, effects) => !id.is_nil() && effects.validate().is_ok(),
            _ => false,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Run {
    repeat: u32,
    action: Action,
}

/// Run-length encoded record of a session's actions since the game started.
///
/// Holds at most 360,000 ticks and 65,536 runs; consecutive identical ticks share a run.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Trace {
    #[serde(deserialize_with = "read_runs")]
    runs: Vec<Run>,
    ticks: u32,
}

fn read_runs<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<Run>, D::Error> {
    super::exposure_trace::bounded_runs::<D, Run, MAX_RUNS>(d)
}

impl Trace {
    /// Reserves room for the maximum number of runs so recording does not reallocate.
    pub fn reserve_recording_capacity(&mut self) {
        self.runs.reserve_exact(MAX_RUNS.saturating_sub(self.runs.len()));
    }

    /// Install a verified recording without dropping the live player's run buffer.
    /// On cold start, take the incoming buffer when the runs would not fit.
    pub fn replace_recording(&mut self, restored: Self) {
        if self.runs.capacity() < restored.runs.len() {
            *self = restored;
        } else {
            self.runs.clear();
            self.runs.extend(restored.runs);
            self.ticks = restored.ticks;
        }
    }

    /// Appends an action, merging a tick identical to the previous one into its run.
    /// A tick's movement axes are stored as the game reads them, clamped to -1..1 with NaN as
    /// 0, so every recorded trace replays.
    ///
    /// Fails on an invalid load or when a tick would exceed 360,000 ticks or a new run
    /// would exceed 65,536 runs. Record only successful host calls. Script and gameplay
    /// loads replay as part of the tick that issued them.
    pub fn record(&mut self, mut action: Action) -> Result<(), String> {
        if matches!(action, Action::ApplyForce(..) | Action::ApplyImpulse(..) | Action::SetCameraEffects(..))
            && !action.valid_load()
        {
            return Err("Invalid checkpoint force, impulse or camera effects".into());
        }
        if let Action::Tick(input) = &mut action && let Some(frame) = input.frame.take() {
            action = Action::Frame(*frame);
        }
        if let Action::Frame(frame) = &mut action {
            frame.move_x = super::input_axis(frame.move_x);
            frame.move_y = super::input_axis(frame.move_y);
            frame.validate(crate::input::MAX_CUSTOM_ACTIONS)?;
        }
        if let Action::Tick(input) = &mut action {
            input.move_x = super::input_axis(input.move_x);
            input.move_y = super::input_axis(input.move_y);
        }
        let is_tick = matches!(action, Action::Tick(_) | Action::Frame(_));
        if is_tick && self.ticks == MAX_TICKS {
            return Err("Checkpoint reached its fixed-tick limit".into());
        }
        if let Some(previous) = self.runs.last_mut()
            && is_tick
            && previous.action == action
        {
            previous.repeat += 1;
        } else {
            if self.runs.len() >= MAX_RUNS {
                return Err("Checkpoint reached its input recording limit".into());
            }
            self.runs.push(Run { repeat: 1, action });
        }
        self.ticks += u32::from(is_tick);
        Ok(())
    }

    fn replay(&self, project: &Project) -> Result<Runtime, String> {
        self.replay_until(project, self.ticks, false)
    }

    /// Recreate a preview at a recorded tick without mutating the currently playing world.
    pub fn preview_at(&self, project: &Project, tick: u32) -> Result<Runtime, String> {
        self.replay_until(project, tick, true)
    }

    fn validate_run(run: &Run, tick_count: &mut u32, ticks: u32, action_count: usize) -> Result<(), String> {
        match &run.action {
            Action::Tick(_) | Action::Frame(_) if run.repeat > 0 => {
                match &run.action {
                    Action::Frame(frame) => frame.validate(action_count)?,
                    Action::Tick(input) if ![input.move_x, input.move_y]
                        .into_iter().all(|axis| (-1.0..=1.0).contains(&axis)) =>
                        return Err("Checkpoint contains an invalid input run".into()),
                    _ => {}
                }
                *tick_count = tick_count
                    .checked_add(run.repeat)
                    .filter(|&n| n <= ticks)
                    .ok_or("Checkpoint tick count is invalid")?;
            }
            Action::ToggleSettings | Action::ToggleDebug | Action::PausedControl(_)
                if run.repeat == 1 => {}
            action if run.repeat == 1 && action.valid_load() => (),
            _ => return Err("Checkpoint contains an invalid input run".into()),
        }
        Ok(())
    }

    fn replay_until(&self, project: &Project, stop: u32, preview: bool) -> Result<Runtime, String> {
        if self.runs.len() > MAX_RUNS || self.ticks > MAX_TICKS {
            return Err("Checkpoint exceeds the replay limit".into());
        }
        let mut tick_count = 0u32;
        let action_count = project.settings.bindings.custom_actions().count();
        for run in &self.runs {
            Self::validate_run(run, &mut tick_count, self.ticks, action_count)?;
        }
        if tick_count != self.ticks || stop > tick_count {
            return Err("Checkpoint tick count does not match its input".into());
        }
        let mut runtime = if preview {
            Runtime::from_current_scene(project)?
        } else {
            Runtime::new(project)?
        };
        Self::play_runs(&mut runtime, &self.runs, stop)?;
        Ok(runtime)
    }

    fn play_runs(runtime: &mut Runtime, runs: &[Run], stop: u32) -> Result<(), String> {
        let mut remaining = stop;
        for run in runs {
            match &run.action {
                Action::Tick(_) | Action::Frame(_) => {
                    let frame = match &run.action {
                        Action::Tick(input) => runtime.input_frame(input),
                        Action::Frame(frame) => *frame,
                        _ => unreachable!(),
                    };
                    let advances = run.repeat.min(remaining);
                    for _ in 0..advances {
                        runtime.step_frame(1. / 60., &frame);
                    }
                    remaining -= advances;
                    if advances < run.repeat {
                        break;
                    }
                }
                Action::ToggleSettings => runtime.toggle_settings(),
                Action::ToggleDebug => runtime.toggle_debug(),
                Action::PausedControl(button) => runtime.activate_paused_control(*button),
                Action::ApplyForce(id, force) => {
                    if !runtime.apply_force(*id, *force) {
                        return Err("Checkpoint force target is unavailable".into());
                    }
                }
                Action::SetCameraEffects(id, effects) => runtime.set_camera_effects(*id, *effects)?,
                Action::ApplyImpulse(id, impulse) => {
                    if !runtime.apply_impulse(*id, *impulse) {
                        return Err("Checkpoint impulse target is unavailable".into());
                    }
                }
            }
        }
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Checkpoint<Game = String, InputTrace = Trace> {
    version: u32,
    generation: u64,
    game: Game,
    state_hash: Game,
    trace: InputTrace,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Legacy {
    version: u32,
    generation: u64,
    game: String,
    inputs: Vec<Input>,
}

#[derive(Deserialize)]
struct Header {
    version: u32,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Progress<Game = String, Values = BTreeMap<Uuid, f64>, Records = BTreeMap<Uuid, crate::game_state::Rows>> {
    version: u32,
    generation: u64,
    game: Game,
    scene: Uuid,
    values: Values,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    records: Option<Records>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Envelope<Text = String> {
    sha256: Text,
    payload: Text,
}

/// Returns the hex SHA-256 of the serialized project, identifying the game build a checkpoint belongs to.
///
/// The project serializes in the schema version 1 layout here, so a game keeps its ID, and
/// its checkpoints, when the file format changes.
pub fn game_id(project: &Project) -> Result<String, String> {
    let bytes = crate::scene::fingerprint_layout(|| serde_json::to_vec(project))
        .map_err(|error| error.to_string())?;
    Ok(sha(&bytes))
}

fn sha(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn hash_scene(runtime: &Runtime, scene: &crate::Scene) -> Result<[u8; 32], String> {
    // Entities hash in the schema version 1 layout, so recorded hashes stay valid.
    crate::scene::fingerprint_layout(|| hash_scene_fields(runtime, scene))
}

fn hash_scene_fields(runtime: &Runtime, scene: &crate::Scene) -> Result<[u8; 32], String> {
    struct HashWriter(Sha256);
    impl Write for HashWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.update(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut hash = HashWriter(Sha256::new());
    serde_json::to_writer(
        &mut hash,
        &(
            scene,
            runtime.scene_generation,
            runtime.events.achievement_ids(),
            runtime.events.current(),
            runtime.options.opened,
            runtime.options.language,
            runtime.options.volume_step,
            runtime.options.resolution,
        ),
    )
    .map_err(|error| error.to_string())?;
    if let Some(pads) = &runtime.player_pads {
        serde_json::to_writer(&mut hash, &pads.held()).map_err(|error| error.to_string())?;
    }
    if runtime.events.user_declared() {
        serde_json::to_writer(&mut hash, &runtime.events.user_payload_view())
            .map_err(|error| error.to_string())?;
    }
    if !scene.sequences.is_empty() {
        serde_json::to_writer(&mut hash, &runtime.directed_camera())
            .map_err(|error| error.to_string())?;
        for sequence in runtime.sequence_progress() {
            serde_json::to_writer(&mut hash, &sequence).map_err(|error| error.to_string())?;
        }
    }
    if runtime.gameplay.enabled() {
        runtime.gameplay.hash_state(&mut hash).map_err(|error| error.to_string())?;
    }
    if let Some(spawner) = &runtime.spawner {
        spawner
            .hash_state(&mut hash)
            .map_err(|error| error.to_string())?;
        serde_json::to_writer(&mut hash, &runtime.pending_parent)
            .map_err(|error| error.to_string())?;
        // Only worlds whose spawnable prefabs carry scripts hash their script state.
        if runtime.spawn_instances < runtime.instances.len() {
            runtime
                .hash_spawn_scripts(&mut hash)
                .map_err(|error| error.to_string())?;
        }
    }
    runtime.logic.hash(&mut hash).map_err(|error| error.to_string())?;
    for (_, pool) in &runtime.particle_pools {
        pool.hash(&mut hash).map_err(|error| error.to_string())?;
    }
    // Only worlds that declare timers or used time hash it, so other hashes stay the same.
    if runtime.time.active() {
        runtime
            .time
            .hash(&mut hash)
            .map_err(|error| error.to_string())?;
    }
    // Only physics v2 worlds hash their Rapier bodies, so v1 hashes stay the same.
    if runtime.physics == crate::PhysicsVersion::V2
        && let Some(physics) = &runtime.physics_v2
    {
        physics.hash_state(&runtime.velocities, &mut hash).map_err(|error| error.to_string())?;
        // Identical poses can have different jump opportunities next tick. Leave old
        // recordings byte-for-byte unchanged when no controller has an active window.
        for (handle, platform) in runtime.platformers.iter() {
            if platform.jump != Default::default() {
                serde_json::to_writer(
                    &mut hash,
                    &(
                        handle.slot(),
                        &platform.jump,
                        platform.grounded,
                        runtime.jump_down,
                    ),
                )
                .map_err(|error| error.to_string())?;
            }
        }
    }
    // Only sessions that paused the game by command hash the flag.
    if runtime.session.pause_touched {
        serde_json::to_writer(&mut hash, &runtime.session.paused)
            .map_err(|error| error.to_string())?;
    }
    Ok(hash.0.finalize().into())
}

/// Returns the hex SHA-256 of the runtime's checkpoint state, used to verify that a replay matches.
pub fn state_hash(runtime: &Runtime) -> Result<String, String> {
    Ok(hex::encode(hash_scene(
        runtime,
        &runtime.checkpoint_snapshot(),
    )?))
}

struct Limited<'a>(&'a mut Vec<u8>);
impl Write for Limited<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_CHECKPOINT_BYTES - self.0.len() {
            return Err(io::Error::other("Checkpoint exceeds the file size limit"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> { Ok(()) }
}

fn hex_digest<'a>(digest: &[u8], buffer: &'a mut [u8; 64]) -> &'a str {
    hex::encode_to_slice(digest, &mut buffer[..]).expect("SHA-256 hex length");
    std::str::from_utf8(buffer).expect("hex is ASCII")
}

fn encode_into(
    payload: &mut Vec<u8>,
    output: &mut Vec<u8>,
    game: &str,
    generation: u64,
    trace: &Trace,
    state: &[u8; 32],
) -> Result<(), String> {
    let mut hex = [0; 64];
    payload.clear();
    serde_json::to_writer(
        Limited(payload),
        &Checkpoint {
            version: if trace.runs.iter().any(|r| matches!(r.action, Action::Frame(_))) {
                FRAME_VERSION
            } else { VERSION },
            generation,
            game,
            state_hash: hex_digest(state, &mut hex),
            trace,
        },
    )
    .map_err(|error| error.to_string())?;
    seal(payload, output, &mut hex)
}

fn seal(payload: &[u8], output: &mut Vec<u8>, hex: &mut [u8; 64]) -> Result<(), String> {
    output.clear();
    serde_json::to_writer(
        Limited(output),
        &Envelope {
            sha256: hex_digest(&Sha256::digest(payload), hex),
            payload: std::str::from_utf8(payload).expect("serde_json emits UTF-8"),
        },
    )
    .map_err(|error| error.to_string())
}

/// The native save slot keeps a serialization scene per authored world. Hidden visuals are
/// returned after hashing so a closed door or restored label can reuse its owned data.
pub struct Encoder {
    table_keys: Vec<Uuid>,
    progress_scene: Uuid,
    replay_point: Option<ReplayPoint>,
    progress: Option<ProgressSource>,
    scenes: Vec<crate::Scene>,
    material_error: Option<String>,
    hidden: Vec<super::HiddenPresentation>,
    spawn_rows: SpawnRows,
    component_spares: BTreeMap<Uuid, super::ComponentSpares>,
    payload: Vec<u8>,
    output: Vec<u8>,
}

struct ProgressSource {
    scratch: super::progress::Scratch,
    project: Uuid,
    schema: crate::save::Schema,
    layouts: BTreeMap<Uuid, Vec<Uuid>>,
}

// Keep Scene's derived serialization (including field order and skipped defaults)
// identical to the one-shot encoder. The same buffers serve every resident scene.
#[derive(Default)]
struct SpawnRows {
    dormant: Vec<crate::Entity>,
    moved_from: Vec<usize>,
}

impl SpawnRows {
    fn with_live<T>(
        &mut self,
        scene: &mut crate::Scene,
        read: impl FnOnce(&crate::Scene) -> T,
    ) -> T {
        let rows = &mut scene.entities;
        let Some(first) = rows.iter().position(|row| row.id.is_nil()) else {
            return read(scene);
        };
        // Each active row after the first hole moves once into a consecutive
        // destination. Record only the source so we can undo swaps in reverse.
        let mut live = first;
        for source in first + 1..rows.len() {
            if !rows[source].id.is_nil() {
                rows.swap(live, source);
                self.moved_from.push(source);
                live += 1;
            }
        }
        if live == 0 {
            // A spawn-only scene can lend its entire allocation without moving rows.
            let all = std::mem::take(rows);
            let result = read(scene);
            scene.entities = all;
            return result;
        }
        self.dormant.extend(rows.drain(live..));
        let result = read(scene);
        // Restore indices even on a hashing error, before replacing hidden parts.
        let rows = &mut scene.entities;
        rows.append(&mut self.dormant);
        for source in self.moved_from.drain(..).rev() {
            live -= 1;
            rows.swap(live, source);
        }
        result
    }
}

impl Encoder {
    /// Prepares baked copies of every project scene and preallocates the output buffers.
    ///
    /// The first material bake error is kept and returned by every replay-mode [`Encoder::encode`] call.
    pub fn new(project: &Project) -> Self {
        let progress = project.settings.save.as_ref().map(|schema| ProgressSource {
            scratch: Default::default(),
            project: project.id,
            schema: schema.clone(),
            layouts: schema.prefabs.iter().filter_map(|id| project.prefabs.get(id)
                .map(|prefab| (*id, prefab.entities.iter().map(|entity| entity.id).collect()))).collect(),
        });
        let mut material_error = None;
        let scenes = project.scenes().filter(|_| progress.is_none()).cloned().map(|mut scene| {
            scene.bake_animations(&project.animation_assets);
            if let Err(error) = scene.bake_materials(&project.settings.materials) {
                material_error.get_or_insert(error);
            }
            scene
        }).collect::<Vec<_>>();
        let hidden = Vec::with_capacity(scenes.iter().map(|s| s.entities.len()).max().unwrap_or(0));
        Self {
            table_keys: Vec::with_capacity(project.settings.state_tables.values()
                .map(|t| usize::from(t.capacity)).max().unwrap_or(0)
                .max(project.settings.game_variables.len())),
            progress_scene: Uuid::nil(),
            replay_point: None,
            progress,
            scenes,
            material_error,
            hidden,
            spawn_rows: SpawnRows::default(),
            component_spares: BTreeMap::new(),
            payload: Vec::with_capacity(MAX_CHECKPOINT_BYTES),
            output: Vec::with_capacity(MAX_CHECKPOINT_BYTES + 2),
        }
    }

    /// Prepare replay snapshot rows for each world before gameplay starts.
    /// Progress saves never copy a presentation scene. The on-demand path
    /// remains available to hosts that do not cache all worlds.
    pub fn prepare_worlds(&mut self, runtime: &Runtime) {
        if let Some(source) = &mut self.progress {
            source.scratch.prepare(runtime, &source.schema);
            return;
        }
        if runtime.gameplay.save_game_progress {
            return;
        }
        for world in runtime.prepared_worlds() {
            let Some(scene) = self.scenes.iter_mut().find(|s| s.id == world.active_scene().id) else {
                continue;
            };
            let start = scene.entities.len();
            if let Some(rows) = world.authored.entities.get(start..) {
                scene.entities.extend_from_slice(rows);
            }
            self.hidden.reserve(scene.entities.len());
            // Inactive rows do not carry a live component map. Seed them
            // from the template before the first activation, as for display.
            for (row, template) in scene.entities[world.authored_count..].iter_mut().zip(&world.row_templates) {
                row.components.clone_from(&template.components);
            }
            if world.component_spares.is_ready() {
                let spares = world.components.prepare_maps(
                    &world.component_definitions,
                    scene.entities.iter_mut().map(|row| &mut row.components),
                );
                self.component_spares.insert(scene.id, spares);
            }
            if world.spawner.is_some() {
                let slots = world.authored.entities.len().saturating_sub(world.authored_count);
                self.spawn_rows.dormant.reserve_exact(slots);
                self.spawn_rows.moved_from.reserve_exact(slots);
            }
        }
    }

    /// Read one slot into the idle output buffer. Keep one byte beyond the
    /// limit so restore can distinguish a truncated input from an oversized one.
    pub fn read_slot(&mut self, input: impl std::io::Read) -> std::io::Result<&[u8]> {
        use std::io::Read;
        self.output.clear();
        input.take((MAX_CHECKPOINT_BYTES + 1) as u64).read_to_end(&mut self.output)?;
        Ok(&self.output)
    }

    /// Serializes the session into the encoder's reused buffer and returns it.
    ///
    /// When the game saves progress, writes the active scene ID, game variables and state
    /// records instead of the trace. Otherwise fails on a material error or a scene outside
    /// the project; both modes fail on output over [`MAX_CHECKPOINT_BYTES`].
    pub fn encode(&mut self, game: &str, generation: u64, trace: &Trace, runtime: &Runtime) -> Result<&[u8], String> {
        self.replay_point = None;
        if let Some(source) = &mut self.progress {
            if runtime.project_id != source.project {
                return Err("Cannot save the runtime of another project".into());
            }
            self.payload.clear();
            let progress = super::progress::Progress::capture(
                SAVE_VERSION, generation, source.project, &source.schema, &source.layouts, runtime,
                &mut source.scratch,
            );
            serde_json::to_writer(Limited(&mut self.payload), &progress).map_err(|error| error.to_string())?;
            seal(&self.payload, &mut self.output, &mut [0; 64])?;
            return Ok(&self.output);
        }
        if runtime.gameplay.save_game_progress {
            self.payload.clear();
            serde_json::to_writer(Limited(&mut self.payload), &Progress {
                version: if runtime.gameplay.states.is_empty() { PROGRESS_VERSION } else { STRUCTURED_PROGRESS_VERSION },
                generation,
                game,
                scene: runtime.active_scene().id,
                values: &runtime.gameplay.values,
                records: (!runtime.gameplay.states.is_empty()).then_some(&runtime.gameplay.states),
            }).map_err(|error| error.to_string())?;
            seal(&self.payload, &mut self.output, &mut [0; 64])?;
            return Ok(&self.output);
        }
        let state = self.replay_state(runtime)?;
        encode_into(&mut self.payload, &mut self.output, game, generation, trace, &state)?;
        self.replay_point = Some(ReplayPoint {
            state,
            ticks: trace.ticks,
            runs: trace.runs.len(),
            repeat: trace.runs.last().map_or(0, |run| run.repeat),
        });
        Ok(&self.output)
    }

    /// Bookmark of the latest successfully encoded replay. Keep only after publication.
    pub fn replay_point(&self) -> Option<ReplayPoint> {
        self.replay_point
    }

    fn replay_state(&mut self, runtime: &Runtime) -> Result<[u8; 32], String> {
        if let Some(error) = &self.material_error {
            return Err(error.clone());
        }
        let scene = self.scenes.iter_mut().find(|s| s.id == runtime.active_scene().id)
            .ok_or("Checkpoint scene does not belong to the project")?;
        if scene.entities.len() < runtime.authored.entities.len() {
            // Reserved spawn rows; extended once per scene.
            let start = scene.entities.len();
            scene
                .entities
                .extend_from_slice(&runtime.authored.entities[start..]);
            // Every row may be hidden once.
            self.hidden.reserve(scene.entities.len());
        }
        let mut fallback = super::ComponentSpares::default();
        let spares = self.component_spares.get_mut(&scene.id).unwrap_or(&mut fallback);
        runtime.write_snapshot(scene, None, Some(&mut self.hidden), spares);
        let state = if runtime.spawner.is_some() {
            self.spawn_rows.with_live(scene, |live| hash_scene(runtime, live))
        } else {
            hash_scene(runtime, scene)
        };
        for saved in self.hidden.drain(..) {
            scene.entities[saved.index].visual = saved.visual;
            scene.entities[saved.index].ui = saved.ui;
        }
        state
    }
}

/// Position in an append-only recording, including a possibly coalesced last tick.
#[derive(Clone, Copy)]
pub struct ReplayPoint {
    state: [u8; 32],
    runs: usize,
    ticks: u32,
    repeat: u32,
}

/// Fingerprint the complete file, including its generation and envelope.
pub fn slot_digest(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// Spare scene worlds for transactional native replay and progress restoration.
/// Unsupported layouts and migrations use the compatibility loader.
pub struct ReplayWorld(Box<Runtime>);

impl ReplayWorld {
    /// Prepare a spare world for replay or progress, returning None for unsupported layouts.
    pub fn prepare(project: &Project) -> Result<Option<Self>, String> {
        let mut world = Runtime::new(project)?;
        // Deployment also lets a single-room puzzle rewind when a replay restarts it.
        if !world.reusable() || !world.diagnostics.is_empty() {
            return Ok(None);
        }
        world.prepare_deployment()?;
        Ok(Some(Self(Box::new(world))))
    }

    fn reset_for(&mut self, project: &Project, live: &Runtime) -> bool {
        let start = project.flow.start_loading.or(project.flow.start).unwrap_or(project.scene.id);
        if !self.reset_for_scene(project, live, start) {
            return false;
        }
        self.0.session.pending_scene = project.flow.start_loading.and(project.flow.start)
            .map(|id| (id, 0.5));
        true
    }

    // Start from a clean cached world without running the previous scene's stop
    // handlers or carrying its events, entities, timers or persistent progress.
    fn reset_for_scene(&mut self, project: &Project, live: &Runtime, scene: Uuid) -> bool {
        let world = self.0.as_mut();
        if world.project_id != project.id || live.project_id != project.id
            || !live.reusable() || !world.reusable()
            || world.prepared_worlds().any(|w| w.scripts_grew()) || live.scripts_grew()
        {
            return false;
        }
        if world.authored.id != scene {
            let Some(mut cache) = world.session.cached_scenes.take() else { return false };
            let Some(entry) = cache.iter_mut().find(|e| e.world.authored.id == scene) else {
                world.session.cached_scenes = Some(cache);
                return false;
            };
            std::mem::swap(world, &mut entry.world);
            std::mem::swap(&mut world.session, &mut entry.world.session);
            entry.visited = true;
            world.session.cached_scenes = Some(cache);
        }
        if let Some(router) = world.session.router.as_deref_mut() {
            if router.select_scene(scene).is_err() {
                return false;
            }
        }
        world.session.restart_visits();
        world.session.pending_scene = None;
        world.graphics = world.authored.graphics;
        world.gameplay.reset_tables();
        world.rewind();
        if !world.diagnostics.is_empty() {
            return false;
        }
        world.telemetry.restart_log(&world.scene_name);
        world.options = crate::authoring::GameOptions::with_language(project.settings.localization.default_language);
        world.session.paused = false;
        world.session.pause_touched = false;
        world.scene_generation = 0;
        world.gameplay.next_id = 0;
        for (id, value) in &mut world.gameplay.values {
            let Some(variable) = project.settings.game_variables.get(id) else { return false };
            *value = variable.initial;
        }
        true
    }

    /// Commit only after verification. On failure the caller can still do a cold load.
    pub fn try_restore(
        &mut self, project: &Project, live: &mut Runtime, trace: &mut Trace,
        point: ReplayPoint, encoder: &mut Encoder,
    ) -> bool {
        if project.settings.save_game_progress || point.runs > trace.runs.len()
            || point.ticks > trace.ticks || !self.reset_for(project, live)
        {
            return false;
        }
        let world = self.0.as_mut();
        if Trace::play_runs(world, &trace.runs[..point.runs], point.ticks).is_err()
            || encoder.replay_state(world).ok() != Some(point.state)
        {
            return false;
        }
        trace.runs.truncate(point.runs);
        if let Some(last) = trace.runs.last_mut() {
            last.repeat = point.repeat;
        }
        trace.ticks = point.ticks;
        std::mem::swap(live, world);
        true
    }
}

/// Writes a replay checkpoint of `trace` with the runtime's state hash into a new buffer.
pub fn encode(game: &str, generation: u64, trace: &Trace, runtime: &Runtime) -> Result<Vec<u8>, String> {
    let mut output = Vec::new();
    encode_into(&mut Vec::new(), &mut output, game, generation, trace,
        &hash_scene(runtime, &runtime.checkpoint_snapshot())?)?;
    Ok(output)
}

/// Restores a session from checkpoint bytes, returning its generation, trace and runtime.
///
/// Replay checkpoints are replayed from the start and must reproduce the recorded state
/// hash when one is stored; progress saves start the saved scene with the saved variables and an empty trace.
/// Rejects damaged data, oversized files, unsupported versions, and saves from another
/// game build or variable schema.
pub fn restore(
    project: &Project,
    game: &str,
    bytes: &[u8],
) -> Result<(u64, Trace, Runtime), String> {
    restore_slot(project, game, bytes).map_err(|failure| match failure {
        SlotFailure::Damaged(message) | SlotFailure::Protected(message) => message,
    })
}

/// Only an invalid outer envelope can be moved to a damaged-save backup.
/// A valid envelope may contain a newer or otherwise incompatible game.
#[derive(Debug)]
pub enum SlotFailure {
    /// The saved bytes are incomplete or fail integrity checks.
    Damaged(String),
    /// The intact slot must be preserved because this build cannot load it.
    Protected(String),
}

/// Check the envelope once and retain its classification even when replay fails.
pub fn restore_slot(
    project: &Project,
    game: &str,
    bytes: &[u8],
) -> Result<(u64, Trace, Runtime), SlotFailure> {
    let envelope = read_envelope(bytes).map_err(SlotFailure::Damaged)?;
    restore_payload(project, game, &envelope.payload).map_err(SlotFailure::Protected)
}

fn restore_payload(
    project: &Project,
    game: &str,
    payload: &str,
) -> Result<(u64, Trace, Runtime), String> {
    let parse = |error: serde_json::Error| error.to_string();
    let header: Header = serde_json::from_str(payload).map_err(parse)?;
    if header.version == SAVE_VERSION {
        let progress: super::progress::Progress = serde_json::from_str(payload).map_err(parse)?;
        return Ok((progress.generation, Trace::default(), progress.restore(project)?));
    }
    restore_legacy(project, game, payload, header.version)
}

/// Migrates an existing legacy-layout checkpoint to an explicitly supplied CanonicalV1 project.
///
/// Both projects are validated; the destination must equal the canonical projection of the
/// source. Layout changes that also switch single-scene routing are refused. V2/V5 must
/// first pass their original replay/state-hash check, then reproduce the same canonical state
/// in the destination. V3/V4 validate and compare the restored progress state (they contain
/// no recorded replay or state hash). V6 has no game-build ID and is returned byte-for-byte
/// unchanged only after both restores agree. V1 is not supported because it lacks a state hash.
/// The returned data must pass destination restore before being released; this API does not
/// read, overwrite or delete any files, nor does normal restore attempt migration implicitly.
pub fn migrate_layout_checkpoint(
    legacy: &Project,
    canonical: &Project,
    bytes: &[u8],
) -> Result<Vec<u8>, String> {
    let projected = crate::package::RuntimeLayout::CanonicalV1.project(legacy)?;
    canonical.validate()?;
    if legacy.flow.has_routing() != canonical.flow.has_routing() {
        return Err("Layout checkpoint migration cannot change scene routing".into());
    }
    // Compare the full typed documents as well as their wire form (e.g. signed zero).
    if projected != *canonical || json_bytes(&projected)? != json_bytes(canonical)? {
        return Err("Destination is not the canonical layout projection of the legacy project".into());
    }
    let envelope = read_envelope(bytes)?;
    let header: Header = serde_json::from_str(&envelope.payload).map_err(|error| error.to_string())?;
    if !matches!(header.version, VERSION | FRAME_VERSION | PROGRESS_VERSION
        | STRUCTURED_PROGRESS_VERSION | SAVE_VERSION)
    {
        return Err(format!("Checkpoint version {} cannot migrate layout", header.version));
    }
    let old_game = game_id(legacy)?;
    let new_game = game_id(canonical)?;
    let (generation, trace, original) = restore(legacy, &old_game, bytes)?;
    let migrated = match header.version {
        VERSION | FRAME_VERSION => {
            let replayed = trace.replay(canonical)?;
            verify_canonical_state(&original, &replayed)?;
            // Preserve the original replay format and trace, even for a V5 trace with no frames.
            let mut record: Checkpoint = serde_json::from_str(&envelope.payload)
                .map_err(|error| error.to_string())?;
            record.game = new_game.clone();
            record.state_hash = state_hash(&replayed)?;
            bounded_envelope(&record)?
        }
        PROGRESS_VERSION | STRUCTURED_PROGRESS_VERSION => {
            let mut progress: Progress = serde_json::from_str(&envelope.payload)
                .map_err(|error| error.to_string())?;
            progress.game = new_game.clone();
            bounded_envelope(&progress)?
        }
        SAVE_VERSION => bytes.to_vec(),
        _ => unreachable!(),
    };
    let (restored_generation, restored_trace, restored) = restore(canonical, &new_game, &migrated)?;
    if generation != restored_generation || json_bytes(&trace)? != json_bytes(&restored_trace)? {
        return Err("Migrated checkpoint changed its generation or trace".into());
    }
    verify_canonical_state(&original, &restored)?;
    Ok(migrated)
}

fn json_bytes(value: &impl Serialize) -> Result<Vec<u8>, String> {
    serde_json::to_vec(value).map_err(|error| error.to_string())
}

fn bounded_envelope(value: &impl Serialize) -> Result<Vec<u8>, String> {
    let mut payload = Vec::new();
    serde_json::to_writer(Limited(&mut payload), value).map_err(|error| error.to_string())?;
    let mut output = Vec::new();
    seal(&payload, &mut output, &mut [0; 64])?;
    Ok(output)
}

fn verify_canonical_state(original: &Runtime, candidate: &Runtime) -> Result<(), String> {
    let (mut before, mut after) = (original.checkpoint_snapshot(), candidate.checkpoint_snapshot());
    crate::package::clear_scene_layout(&mut before);
    crate::package::clear_scene_layout(&mut after);
    if before != after || json_bytes(&before)? != json_bytes(&after)?
        || hash_scene(original, &before)? != hash_scene(candidate, &after)?
        || original.session.pending_scene != candidate.session.pending_scene
        || original.session.router.is_some() != candidate.session.router.is_some()
        || original.session.room_restart.is_some() != candidate.session.room_restart.is_some()
        || original.last_input() != candidate.last_input()
        || json_bytes(&original.diagnostics)? != json_bytes(&candidate.diagnostics)?
    {
        return Err("Migrated checkpoint did not reproduce the original canonical state".into());
    }
    Ok(())
}

/// Whether a slot is unreadable or fails its integrity check. A valid envelope with an
/// unsupported schema still belongs to its owner and must be kept.
pub fn is_damaged(bytes: &[u8]) -> bool {
    read_envelope(bytes).is_err()
}

fn read_envelope(bytes: &[u8]) -> Result<Envelope, String> {
    if bytes.len() > MAX_CHECKPOINT_BYTES {
        return Err("Checkpoint exceeds the file size limit".into());
    }
    let envelope: Envelope = serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
    if sha(envelope.payload.as_bytes()) != envelope.sha256 {
        return Err("Checkpoint contains damaged data".into());
    }
    Ok(envelope)
}

fn restore_legacy(
    project: &Project, game: &str, payload: &str, version: u32,
) -> Result<(u64, Trace, Runtime), String> {
    let parse = |error: serde_json::Error| error.to_string();
    if matches!(version, PROGRESS_VERSION | STRUCTURED_PROGRESS_VERSION) {
        let progress: Progress = serde_json::from_str(payload).map_err(parse)?;
        if !project.settings.save_game_progress || progress.game != game || progress.generation == 0
            || !progress.values.keys().eq(project.settings.game_variables.keys())
            || progress.values.values().any(|&value| !crate::gameplay::valid_value(value))
            || (version == STRUCTURED_PROGRESS_VERSION) != progress.records.is_some()
        {
            return Err("Progress save does not match this game and its variable schema".into());
        }
        let mut document = project.clone();
        document.select_scene(progress.scene)?;
        let mut runtime = Runtime::from_current_scene(&document)?;
        runtime.gameplay.values = progress.values;
        if let Some(records) = progress.records {
            runtime.gameplay.states.restore(records)?;
        } else if !project.settings.state_tables.is_empty() {
            return Err("Checkpoint is missing the structured game state".into());
        }
        return Ok((progress.generation, Trace::default(), runtime));
    }
    let (generation, project_id, trace, expected) = match version {
        1 => {
            let old: Legacy = serde_json::from_str(payload).map_err(parse)?;
            debug_assert_eq!(old.version, 1);
            let mut trace = Trace::default();
            for input in old.inputs {
                trace.record(Action::Tick(input))?;
            }
            (old.generation, old.game, trace, None)
        }
        VERSION | FRAME_VERSION => {
            let record: Checkpoint = serde_json::from_str(payload).map_err(parse)?;
            if record.version == VERSION && record.trace.runs.iter().any(|r| matches!(r.action, Action::Frame(_))) {
                return Err("Indexed input requires a version 5 checkpoint".into());
            }
            (
                record.generation,
                record.game,
                record.trace,
                Some(record.state_hash),
            )
        }
        version => return Err(format!("Unsupported checkpoint version {version}")),
    };
    if project_id != game || generation == 0 {
        return Err("Checkpoint does not belong to this game build".into());
    }
    let runtime = trace.replay(project)?;
    if let Some(expected) = expected
        && expected != state_hash(&runtime)?
    {
        return Err("Checkpoint replay produced a different state hash".into());
    }
    Ok((generation, trace, runtime))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacing_a_recording_reuses_capacity_and_discards_the_previous_tail() {
        let mut live = Trace::default();
        live.reserve_recording_capacity();
        let original = live.runs.as_ptr();
        for x in [0., 1., 0.] {
            live.record(Action::Tick(Input { move_x: x, ..Default::default() })).unwrap();
        }
        let mut saved = Trace::default();
        saved.record(Action::Tick(Input::default())).unwrap();
        let expected = serde_json::to_vec(&saved).unwrap();
        let counts = allocation_counter::measure(|| {
            live.replace_recording(saved);
            live.reserve_recording_capacity();
        });
        assert_eq!(counts.count_total, 0);
        assert_eq!(live.runs.as_ptr(), original);
        assert_eq!(serde_json::to_vec(&live).unwrap(), expected);
        live.replace_recording(Trace::default());
        assert_eq!(live.ticks, 0);
        assert!(live.runs.is_empty());
        assert_eq!(live.runs.as_ptr(), original);
    }

    #[test]
    fn slot_failure_protects_intact_but_incompatible_payloads() {
        let project = Project::new("Recovery".into(), "empty").unwrap();
        let game = game_id(&project).unwrap();
        let world = Runtime::new(&project).unwrap();
        let bytes = encode(&game, 1, &Trace::default(), &world).unwrap();
        assert!(matches!(restore_slot(&project, "other", &bytes), Err(SlotFailure::Protected(_))));
        let truncated = &bytes[..bytes.len() / 2];
        assert!(matches!(restore_slot(&project, &game, truncated), Err(SlotFailure::Damaged(_))));
    }

    #[test]
    fn prepared_replay_preserves_live_state_on_failure_and_rewinds_coalesced_runs() {
        for template in ["empty", "starter-2d"] {
            let project = Project::new("Replay".into(), template).unwrap();
            let mut live = Runtime::new(&project).unwrap();
            live.prepare_deployment().unwrap();
            let mut storage = None;
            let init = allocation_counter::measure(|| {
                storage = ReplayWorld::prepare(&project).unwrap();
            });
            println!("replay_memory {template} retained={} peak={} requested={}", init.bytes_current, init.bytes_max, init.bytes_total);
            let mut storage = storage.unwrap();
            let mut encoder = Encoder::new(&project);
            encoder.prepare_worlds(&live);
            let game = game_id(&project).unwrap();
            let mut trace = Trace::default();
            let input = live.input_frame(&Input::default());
            for _ in 0..3 {
                trace.record(Action::Frame(input)).unwrap();
                live.step_frame(1. / 60., &input);
            }
            let saved = encoder.encode(&game, 1, &trace, &live).unwrap().to_vec();
            let point = encoder.replay_point().unwrap();
            let expected = state_hash(&live).unwrap();
            for _ in 0..3 {
                trace.record(Action::Frame(input)).unwrap();
                live.step_frame(1. / 60., &input);
                trace.record(Action::ToggleDebug).unwrap();
                live.toggle_debug();
                let before = state_hash(&live).unwrap();
                let mut wrong = point;
                wrong.state[0] ^= 1;
                assert!(!storage.try_restore(&project, &mut live, &mut trace, wrong, &mut encoder));
                assert_eq!(state_hash(&live).unwrap(), before);
                assert!(live.options.debug);
                assert_eq!(trace.ticks, 4);
                let calls = allocation_counter::measure(|| {
                    assert!(storage.try_restore(&project, &mut live, &mut trace, point, &mut encoder));
                });
                println!("prepared_restore {template} calls={} bytes={}", calls.count_total, calls.bytes_total);
                assert_eq!(calls.count_total, 0);
                assert!(!live.options.debug);
                assert_eq!(state_hash(&live).unwrap(), expected);
                assert_eq!(encoder.encode(&game, 1, &trace, &live).unwrap(), saved);
            }
        }
    }

    #[test]
    fn prepared_replay_restores_and_reopens_a_single_room_restart() {
        let mut project = Project::new("Pressure Plate Room".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        project.scene = serde_json::from_str(include_str!(
            "../../../../examples/pressure-plate-room/scenes/main.mirscene"
        ))
        .unwrap();
        let inputs = super::super::exposure_trace::read_inputs(
            include_str!("../../../../examples/pressure-plate-room/replay.json").as_bytes(),
        )
        .unwrap();
        let game = game_id(&project).unwrap();
        let mut live = Runtime::new(&project).unwrap();
        assert!(live.session.room_restart.is_some());
        live.prepare_deployment().unwrap();
        let mut trace = Trace::default();
        for (tick, input) in inputs.iter().take(154).enumerate() {
            let frame = live.input_frame(input);
            trace.record(Action::Frame(frame)).unwrap();
            live.step_frame(1. / 60., &frame);
            if tick == 152 {
                assert!(live.room_won());
            }
        }
        assert_eq!(live.scene_generation, 1);
        assert!(!live.room_won());

        let mut encoder = Encoder::new(&project);
        encoder.prepare_worlds(&live);
        let saved = encoder.encode(&game, 1, &trace, &live).unwrap().to_vec();
        let point = encoder.replay_point().unwrap();
        let expected = state_hash(&live).unwrap();
        let mut reopened = None;
        let cold = allocation_counter::measure(|| {
            let (_, recording, mut restored) = restore(&project, &game, &saved).unwrap();
            restored.prepare_deployment().unwrap();
            reopened = Some((recording, restored));
        });
        let (reopened_trace, reopened) = reopened.unwrap();
        assert_eq!(state_hash(&reopened).unwrap(), expected);
        assert_eq!(encoder.encode(&game, 1, &reopened_trace, &reopened).unwrap(), saved);

        let mut spare = ReplayWorld::prepare(&project).unwrap().unwrap();
        for _ in 0..2 {
            trace.record(Action::ToggleDebug).unwrap();
            live.toggle_debug();
            let calls = allocation_counter::measure(|| {
                assert!(spare.try_restore(&project, &mut live, &mut trace, point, &mut encoder));
            });
            println!(
                "room_restore cold calls={} bytes={} prepared calls={} bytes={}",
                cold.count_total, cold.bytes_total, calls.count_total, calls.bytes_total,
            );
            assert_eq!(state_hash(&live).unwrap(), expected);
            assert!(!live.options.debug);
            assert_eq!(encoder.encode(&game, 1, &trace, &live).unwrap(), saved);
            assert_eq!(calls.count_total, 0);
        }
    }

    #[test]
    fn slot_reads_reuse_encoder_storage_even_for_oversized_input() {
        let project = Project::new("Read".into(), "empty").unwrap();
        let mut encoder = Encoder::new(&project);
        let long = vec![7; MAX_CHECKPOINT_BYTES + 3];
        let observed = allocation_counter::measure(|| {
            for input in [&long[..], &long[..5], &[][..]] {
                let bytes = encoder.read_slot(input).unwrap();
                assert_eq!(bytes, &input[..input.len().min(MAX_CHECKPOINT_BYTES + 1)]);
            }
        });
        assert_eq!(observed.count_total, 0);
    }

    #[test]
    fn compacted_rows_restore_exact_order_on_hash_error() {
        let mut scene = Project::new("Rows".into(), "empty").unwrap().scene;
        let mut scratch = SpawnRows::default();
        for mask in 0..64 {
            scene.entities = (0..6)
                .map(|index| {
                    let mut row = crate::Entity::ui_control(crate::UiKind::Label, [0.; 3]);
                    row.name = format!("Row {index}");
                    if mask & (1 << index) == 0 {
                        row.id = Uuid::nil();
                    }
                    row
                })
                .collect();
            let before = scene.clone();
            let expected: Vec<_> = before.entities.iter().filter(|e| !e.id.is_nil()).collect();
            let result = scratch.with_live(&mut scene, |live| {
                assert!(live.entities.iter().eq(expected));
                Err::<(), _>("hash failed")
            });
            assert_eq!(result, Err("hash failed"));
            assert_eq!(scene, before);
            assert!(scratch.dormant.is_empty() && scratch.moved_from.is_empty());
        }
    }

    #[test]
    fn replay_encoder_restores_hidden_parts_after_failure_and_slot_reuse() {
        use crate::{
            Entity, UiKind,
            authoring::{SceneLink, Trigger},
        };
        let mut project = Project::new("Reuse".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let button = Entity::ui_control(UiKind::Button, [0.; 3]);
        let button_id = button.id;
        project.scene.entities.push(button);
        let other = Project::new("Other".into(), "empty").unwrap().scene;
        let other_id = other.id;
        project.flow.start = Some(project.scene.id);
        project.flow.links.push(SceneLink {
            from: project.scene.id,
            to: other_id,
            trigger: Trigger::Button(button_id),
            loading: None,
        });
        project.flow.scenes.push(other);
        let prefab = Uuid::new_v4();
        project.prefabs.insert(
            prefab,
            crate::Prefab {
                id: prefab,
                name: "Shot".into(),
                max_instances: 3,
                entities: vec![Entity::sprite("Shot", [0.; 3], [1.; 3], [0.5; 4])],
            },
        );
        project.validate().unwrap();
        let mut world = Runtime::new(&project).unwrap();
        let mut encoder = Encoder::new(&project);
        let trace = Trace::default();
        let compare = |encoder: &mut Encoder, world: &Runtime| {
            assert_eq!(
                encoder.encode("game", 1, &trace, world).unwrap(),
                encode("game", 1, &trace, world).unwrap()
            );
        };
        let spawn = |w: &mut Runtime, x| w.request_spawn(prefab, [x, 0.], 0., None).unwrap();
        let first = spawn(&mut world, 1.);
        let second = spawn(&mut world, 2.);
        world.step(1. / 60., Input::default());
        compare(&mut encoder, &world);
        assert!(world.spawner.as_mut().unwrap().request_despawn(first));
        world.step(1. / 60., Input::default());
        for id in [button_id, second] {
            let handle = world.resolve(id).unwrap();
            let _ = world.overrides.hidden.insert(handle, true);
        }
        let oversized = "x".repeat(MAX_CHECKPOINT_BYTES);
        assert!(encoder.encode(&oversized, 1, &trace, &world).is_err());
        let saved = &encoder
            .scenes
            .iter()
            .find(|s| s.id == project.scene.id)
            .unwrap()
            .entities;
        assert_eq!(saved[0].ui, project.scene.entities[0].ui);
        assert!(saved[1].id.is_nil());
        assert_eq!(saved[2].id, second);
        assert!(saved[2].visual.is_some());
        compare(&mut encoder, &world);
        world.overrides.hidden.clear();
        let next = spawn(&mut world, 3.);
        let last = spawn(&mut world, 4.);
        world.step(1. / 60., Input::default());
        assert_ne!(first, next);
        assert_eq!(world.active_scene().entities[1].id, next);
        assert_eq!(world.active_scene().entities[3].id, last);
        compare(&mut encoder, &world);
        for scene in [other_id, project.scene.id] {
            world.enter_scene(scene, None).unwrap();
            compare(&mut encoder, &world);
        }
        // Reuse the same scene buffers with a fresh, fully recorded session.
        let mut world = Runtime::new(&project).unwrap();
        let mut trace = Trace::default();
        let input = Input {
            clicked_button: Some(button_id),
            ..Default::default()
        };
        trace.record(Action::Tick(input.clone())).unwrap();
        world.step(1. / 60., input);
        assert_eq!(world.active_scene().id, other_id);
        let game = game_id(&project).unwrap();
        let bytes = encoder.encode(&game, 2, &trace, &world).unwrap();
        assert_eq!(bytes, encode(&game, 2, &trace, &world).unwrap());
        let (_, _, mut restored) = restore(&project, &game, bytes).unwrap();
        world.step(1. / 60., Input::default());
        restored.step(1. / 60., Input::default());
        assert_eq!(state_hash(&world).unwrap(), state_hash(&restored).unwrap());
    }

    fn layout_project() -> Project {
        use crate::{game_state::Value, logic_graph::{Graph, Node, Operation, LOCALS}};
        let mut project = Project::new("Layout checkpoint".into(), "starter-2d").unwrap();
        project.flow.start = Some(project.scene.id);
        project.flow.positions.insert(project.scene.id, [12., 34.]);
        project.settings.editor_grid_2d = Some(2.);
        let entry = Uuid::new_v4();
        project.scene.logic_graphs.push(Graph {
            id: Uuid::new_v4(), name: "Layout".into(),
            trigger: crate::direction::Trigger::SceneStarted,
            repeat: false, entry, locals: [Value::Number(0.); LOCALS],
            nodes: vec![Node { id: entry, position: [28, -17], operation: Operation::Return,
                next: None, otherwise: None }], clock: Default::default(),
        });
        project
    }

    fn canonical(project: &Project) -> Project {
        crate::package::RuntimeLayout::CanonicalV1.project(project).unwrap()
    }

    fn version(bytes: &[u8]) -> u32 {
        serde_json::from_str::<Header>(&read_envelope(bytes).unwrap().payload).unwrap().version
    }

    #[test]
    fn layout_checkpoint_migrates_replay_versions_two_and_five() {
        let old = layout_project();
        let new = canonical(&old);
        let old_id = game_id(&old).unwrap();
        let new_id = game_id(&new).unwrap();
        assert_ne!(old_id, new_id);
        for indexed in [false, true] {
            let mut trace = Trace::default();
            let mut runtime = Runtime::new(&old).unwrap();
            for move_x in [1., 1., -1.] {
                if indexed {
                    let frame = crate::input::InputFrame { move_x, ..Default::default() };
                    trace.record(Action::Frame(frame)).unwrap();
                    runtime.step_frame(1. / 60., &frame);
                } else {
                    let input = Input { move_x, ..Default::default() };
                    trace.record(Action::Tick(input.clone())).unwrap();
                    runtime.step(1. / 60., input);
                }
            }
            let original = encode(&old_id, 9, &trace, &runtime).unwrap();
            assert_eq!(version(&original), if indexed { FRAME_VERSION } else { VERSION });
            let migrated = migrate_layout_checkpoint(&old, &new, &original).unwrap();
            assert_eq!(version(&migrated), version(&original));
            assert_ne!(original, migrated);
            assert!(restore(&new, &new_id, &original).is_err());
            assert!(restore(&old, &old_id, &migrated).is_err());
            let (generation, restored_trace, mut restored) = restore(&new, &new_id, &migrated).unwrap();
            assert_eq!(generation, 9);
            assert_eq!(json_bytes(&trace).unwrap(), json_bytes(&restored_trace).unwrap());
            verify_canonical_state(&runtime, &restored).unwrap();
            assert_ne!(state_hash(&runtime).unwrap(), state_hash(&restored).unwrap());
            assert!(restore(&old, &old_id, &original).is_ok());
            // Continue both restored sessions with the same subsequent input.
            for move_x in [0., -1., 1., 0.] {
                let frame = crate::input::InputFrame { move_x, ..Default::default() };
                runtime.step_frame(1. / 60., &frame);
                restored.step_frame(1. / 60., &frame);
                verify_canonical_state(&runtime, &restored).unwrap();
            }
        }
    }

    #[test]
    fn layout_checkpoint_refuses_incompatible_or_unverified_replays() {
        let old = layout_project();
        let new = canonical(&old);
        let old_id = game_id(&old).unwrap();
        let trace = Trace::default();
        let runtime = Runtime::new(&old).unwrap();
        let bytes = encode(&old_id, 1, &trace, &runtime).unwrap();
        let mut edited = new.clone();
        edited.name.push_str(" changed");
        assert!(migrate_layout_checkpoint(&old, &edited, &bytes).is_err());
        assert!(migrate_layout_checkpoint(&old, &old, &bytes).is_err());
        assert!(migrate_layout_checkpoint(&old, &new, b"damaged").is_err());
        let mut record: Checkpoint = serde_json::from_str(&read_envelope(&bytes).unwrap().payload).unwrap();
        record.state_hash = "0".repeat(64);
        let wrong_hash = bounded_envelope(&record).unwrap();
        assert!(!is_damaged(&wrong_hash));
        assert!(migrate_layout_checkpoint(&old, &new, &wrong_hash).is_err());
        let no_hash = bounded_envelope(&serde_json::json!({
            "version":1, "generation":1, "game":old_id, "inputs":[],
        })).unwrap();
        assert!(restore(&old, &game_id(&old).unwrap(), &no_hash).is_ok());
        assert!(migrate_layout_checkpoint(&old, &new, &no_hash).is_err());

        let mut unrouted = new;
        unrouted.flow.start = None;
        let error = migrate_layout_checkpoint(&old, &unrouted, &bytes).unwrap_err();
        assert!(error.contains("scene routing"), "{error}");
    }

    #[test]
    fn layout_checkpoint_migrates_positions_without_scene_routing() {
        let mut old = layout_project();
        old.flow.start = None;
        let new = canonical(&old);
        assert!(!old.flow.is_empty() && new.flow.is_empty());
        assert!(Runtime::from_current_scene(&old).unwrap().session.router.is_none());
        let mut original = Runtime::new(&old).unwrap();
        assert!(original.session.router.is_none());
        let old_id = game_id(&old).unwrap();
        let new_id = game_id(&new).unwrap();
        let mut trace = Trace::default();
        let input = Input { move_x: 1., ..Default::default() };
        trace.record(Action::Tick(input.clone())).unwrap();
        original.step(1. / 60., input);
        let bytes = encode(&old_id, 2, &trace, &original).unwrap();
        let migrated = migrate_layout_checkpoint(&old, &new, &bytes).unwrap();
        assert_eq!(version(&migrated), VERSION);
        let (generation, restored_trace, mut restored) = restore(&new, &new_id, &migrated).unwrap();
        assert_eq!(generation, 2);
        assert_eq!(json_bytes(&trace).unwrap(), json_bytes(&restored_trace).unwrap());
        for move_x in [0., -1., 1.] {
            let input = Input { move_x, ..Default::default() };
            original.step(1. / 60., input.clone());
            restored.step(1. / 60., input);
            verify_canonical_state(&original, &restored).unwrap();
        }
        assert!(restore(&old, &old_id, &bytes).is_ok());
    }

    #[test]
    fn layout_checkpoint_verifies_legacy_and_schema_progress_saves() {
        use crate::game_state::{Field, Table, Value};
        let old = layout_project();
        let variable = Uuid::new_v4();
        let table = Uuid::new_v4();
        for format in [PROGRESS_VERSION, STRUCTURED_PROGRESS_VERSION, SAVE_VERSION] {
            let mut old = old.clone();
            old.settings.game_variables.insert(variable, crate::gameplay::Variable { name: "Score".into(), initial: 0. });
            old.settings.save_game_progress = format != SAVE_VERSION;
            if format == STRUCTURED_PROGRESS_VERSION {
                old.settings.state_tables.insert(table, Table { name: "Inventory".into(), capacity: 1,
                    fields: vec![Field { id: Uuid::new_v4(), name: "Count".into(), default: Value::Integer(7) }],
                    initial_rows: [Uuid::new_v4()].into_iter().collect() });
            }
            if format == SAVE_VERSION {
                old.settings.save = Some(serde_json::from_value(serde_json::json!({
                    "version":1, "variables":[variable],
                })).unwrap());
            }
            let new = canonical(&old);
            let mut runtime = Runtime::new(&old).unwrap();
            runtime.gameplay.values.insert(variable, 42.);
            let mut encoder = Encoder::new(&old);
            let old_id = game_id(&old).unwrap();
            let new_id = game_id(&new).unwrap();
            let original = encoder.encode(&old_id, 3, &Trace::default(), &runtime).unwrap();
            assert_eq!(version(original), format);
            let migrated = migrate_layout_checkpoint(&old, &new, original).unwrap();
            assert_eq!(version(&migrated), format);
            assert_eq!(migrated.as_slice() == original, format == SAVE_VERSION);
            let (generation, trace, restored) = restore(&new, &new_id, &migrated).unwrap();
            assert_eq!(generation, 3);
            assert_eq!(trace.ticks, 0);
            assert_eq!(restored.game_variable(variable), Some(42.));
            let (_, _, before) = restore(&old, &old_id, original).unwrap();
            verify_canonical_state(&before, &restored).unwrap();
        }
    }

    /// A project whose custom component values and defaults spell the same numbers as JSON
    /// integers or as floats.
    fn number_spelling(base: &serde_json::Value, integers: bool) -> Project {
        let n = |value: i64| -> serde_json::Value {
            if integers { value.into() } else { (value as f64).into() }
        };
        let mut document = base.clone();
        document["components"] = serde_json::json!({"Stat": {"fields": {
            "v": {"type": "number", "default": n(3)},
            "p": {"type": "vec2", "default": [n(0), n(-2)]},
            "c": {"type": "color", "default": [n(1), n(0), n(0), n(1)]},
            "l": {"type": "list", "item": {"type": "number"}, "max": 4, "default": [n(5)]},
            "s": {"type": "string", "default": "7"},
        }}});
        document["events"] = serde_json::json!({"Hit": {"fields": {
            "amount": {"type": "number", "default": n(2)},
        }}});
        document["scene"]["entities"][0]["components"]["Stat"] = serde_json::json!({
            "v": n(1), "p": [n(1), n(2)], "c": [n(1), n(0), n(0), n(1)], "l": [n(4), n(0)],
            "s": "1",
        });
        serde_json::from_value(document).unwrap()
    }

    #[test]
    fn integer_and_float_spellings_give_one_game_and_state() {
        let base =
            serde_json::to_value(Project::new("Spelling".into(), "starter-2d").unwrap()).unwrap();
        let (integers, floats) = (number_spelling(&base, true), number_spelling(&base, false));
        integers.validate().unwrap();
        assert_eq!(integers, floats);
        assert_eq!(serde_json::to_string(&integers).unwrap(), serde_json::to_string(&floats).unwrap());
        assert_eq!(game_id(&integers).unwrap(), game_id(&floats).unwrap());
        let stat = &integers.scene.entities[0].components["Stat"];
        assert_eq!(serde_json::to_string(&stat["p"]).unwrap(), "[1.0,2.0]");
        assert_eq!(stat["s"], "1");
        let (mut a, mut b) = (Runtime::new(&integers).unwrap(), Runtime::new(&floats).unwrap());
        for _ in 0..3 {
            a.step(1. / 60., Input::default());
            b.step(1. / 60., Input::default());
        }
        assert_eq!(state_hash(&a).unwrap(), state_hash(&b).unwrap());

        // Values built in Rust skip the parser until they are canonicalized.
        let mut edited = floats.clone();
        edited.scene.entities[0].components.get_mut("Stat").unwrap().insert("v".into(), 1.into());
        edited.components.get_mut("Stat").unwrap().fields.get_mut("v").unwrap().default = 3.into();
        assert_ne!(game_id(&edited).unwrap(), game_id(&floats).unwrap());
        edited.canonicalize_numbers();
        assert_eq!(game_id(&edited).unwrap(), game_id(&floats).unwrap());
    }

    #[test]
    fn restores_legacy_inputs_and_diagnoses_newer_versions() {
        let project = Project::new("Checkpoint format".into(), "empty").unwrap();
        let game = game_id(&project).unwrap();
        let body = |version| {
            let payload = serde_json::json!({
                "version":version, "generation":4, "game":game,
                "inputs":[Input::default(), Input::default()],
            })
            .to_string();
            serde_json::to_vec(&Envelope {
                sha256: sha(payload.as_bytes()),
                payload,
            })
            .unwrap()
        };
        let (generation, trace, restored) = restore(&project, &game, &body(1)).unwrap();
        assert_eq!(generation, 4);
        assert_eq!(trace.ticks, 2);
        let mut direct = Runtime::new(&project).unwrap();
        for _ in 0..2 {
            direct.step(1. / 60., Input::default());
        }
        assert_eq!(state_hash(&restored).unwrap(), state_hash(&direct).unwrap());
        let Err(error) = restore(&project, &game, &body(9)) else {
            panic!("An unknown version must be refused");
        };
        assert_eq!(error, "Unsupported checkpoint version 9");
    }

    #[test]
    fn device_samples_no_script_reads_do_not_split_runs() {
        use crate::input::InputFrame;
        // No script imports a device read, so pointer motion and pad noise are not
        // observable: the observed frames share one run and replay to the live state.
        let project = Project::new("Pointer".into(), "starter-2d").unwrap();
        let mut live = Runtime::new(&project).unwrap();
        let (mut observed, mut raw) = (Trace::default(), Trace::default());
        let mut frame = InputFrame { move_x: 1., ..Default::default() };
        frame.device.set_viewport(800., 600.);
        for tick in 0..120 {
            frame.device.set_pointer(tick as f32 / 120., 0.5);
            frame.device.add_wheel(0., 1.);
            observed.record(Action::Frame(live.observed_frame(&frame))).unwrap();
            raw.record(Action::Frame(frame)).unwrap();
            live.step_frame(1. / 60., &frame);
        }
        assert_eq!(observed.runs.len(), 1);
        assert_eq!(raw.runs.len(), 120);
        let replayed = observed.replay(&project).unwrap();
        assert_eq!(state_hash(&replayed).unwrap(), state_hash(&live).unwrap());
        assert_eq!(replayed.last_input(), &live.observed_frame(live.last_input()));
    }

    #[test]
    fn out_of_range_axes_are_recorded_as_the_game_reads_them() {
        let project = Project::new("Axes".into(), "starter-2d").unwrap();
        let game = game_id(&project).unwrap();
        let mut trace = Trace::default();
        let mut live = Runtime::new(&project).unwrap();
        for (move_x, move_y) in [(5., -7.), (1., -1.), (f32::NAN, 0.5)] {
            let input = Input {
                move_x,
                move_y,
                ..Default::default()
            };
            trace.record(Action::Tick(input.clone())).unwrap();
            live.step(1. / 60., input);
        }
        let Action::Tick(first) = &trace.runs[0].action else {
            panic!("{:?}", trace.runs[0]);
        };
        assert_eq!((first.move_x, first.move_y), (1., -1.));
        // The clamped first tick and the in-range second tick share a run.
        assert_eq!(trace.runs.len(), 2);
        let Action::Tick(last) = &trace.runs[1].action else {
            panic!("{:?}", trace.runs[1]);
        };
        assert_eq!((last.move_x, last.move_y), (0., 0.5));
        let bytes = encode(&game, 1, &trace, &live).unwrap();
        let (_, _, restored) = restore(&project, &game, &bytes).unwrap();
        assert_eq!(state_hash(&restored).unwrap(), state_hash(&live).unwrap());
    }

    #[test]
    fn state_hash_unchanged_without_event_declarations() {
        let project = Project::new("No events".into(), "starter-2d").unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        runtime.step(1. / 60., Input::default());
        assert!(!runtime.events.user_declared());
        // The hash still covers exactly the fields it covered before user events existed.
        let mut declared = project.clone();
        declared.events.insert("unused".into(), Default::default());
        let mut with_events = Runtime::new(&declared).unwrap();
        with_events.step(1. / 60., Input::default());
        assert!(with_events.events.user_declared());
        assert_ne!(
            state_hash(&runtime).unwrap(),
            state_hash(&with_events).unwrap()
        );
        assert_eq!(
            game_id(&project).unwrap(),
            game_id(&{
                let mut copy = declared.clone();
                copy.events.clear();
                copy
            })
            .unwrap()
        );
    }

    #[test]
    fn pending_user_event_survives_checkpoint_restore() {
        let (project, counter) = crate::runtime::direction::tests::user_event_rules(&[(
            crate::direction::Trigger::UserEvent {
                event: "ping".into(),
                entity: None,
            },
            1.,
        )]);
        let game = game_id(&project).unwrap();
        let jump = Input {
            jump: true,
            ..Default::default()
        };
        let mut trace = Trace::default();
        let mut live = Runtime::new(&project).unwrap();
        for input in [Input::default(), jump] {
            trace.record(Action::Tick(input.clone())).unwrap();
            live.step(1. / 60., input);
        }
        // Saved in the tick of the emit: the event is queued but not yet delivered.
        assert!(
            live.events
                .current()
                .iter()
                .any(|e| matches!(e, crate::runtime::events::Event::User { .. }))
        );
        let bytes = encode(&game, 1, &trace, &live).unwrap();
        let (_, _, mut restored) = restore(&project, &game, &bytes).unwrap();
        assert_eq!(state_hash(&restored).unwrap(), state_hash(&live).unwrap());
        live.step(1. / 60., Input::default());
        restored.step(1. / 60., Input::default());
        assert_eq!(restored.game_variable(counter), Some(1.));
        assert_eq!(state_hash(&restored).unwrap(), state_hash(&live).unwrap());
    }
}
