//! A debug session: one game that stays running between calls and advances only
//! when the client says so.
//!
//! The game is deterministic for a given input sequence, so the session keeps the
//! input it was given and a checkpoint is a position in that sequence plus the
//! state hash expected there. Restoring replays the input and checks the hash.
use crate::tools::{Document, InputWarnings};
use mir_engine::{
    authoring::FrameClip,
    input::InputFrame,
    package::GamePackage,
    runtime::{Input, Runtime, checkpoint::state_hash, events::Event, exposure_trace::MAX_TICKS},
};
use mir_project::compiler;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use uuid::Uuid;

/// Ticks one session may advance in total: 100 minutes of game time.
const MAX_SESSION_TICKS: u32 = 360_000;
const MAX_CHECKPOINTS: usize = 32;
const MAX_NAME_BYTES: usize = 64;
/// Events and diagnostics reported by one step; the rest are counted.
const MAX_REPORTED: usize = 256;
const MAX_INSPECTED: usize = 32;
const MAX_LISTED: usize = 500;
#[cfg(feature = "capture")]
const CAPTURE_SIDE: std::ops::RangeInclusive<u32> = 16..=2048;

pub const ACTIONS: [&str; 8] = [
    "start", "step", "inspect", "save", "restore", "capture", "status", "stop",
];
/// Actions that compile or run project scripts.
pub const RUNNING_ACTIONS: [&str; 3] = ["start", "step", "restore"];
pub const EVENTS: [&str; 14] = [
    "action_changed",
    "goal_reached",
    "achievement_unlocked",
    "pressure_plate_entered",
    "pressure_plate_exited",
    "door_opened",
    "door_closed",
    "sensor",
    "collision",
    "signal",
    "spawned",
    "despawned",
    "spawn_rejected",
    "user",
];

/// The name an event is reported and matched under: its serialized variant name.
fn event_name(event: &Event) -> &'static str {
    match event {
        Event::ActionChanged { .. } => "action_changed",
        Event::GoalReached { .. } => "goal_reached",
        Event::AchievementUnlocked { .. } => "achievement_unlocked",
        Event::PressurePlateEntered { .. } => "pressure_plate_entered",
        Event::PressurePlateExited { .. } => "pressure_plate_exited",
        Event::DoorOpened { .. } => "door_opened",
        Event::DoorClosed { .. } => "door_closed",
        Event::Sensor { .. } => "sensor",
        Event::Collision { .. } => "collision",
        Event::Signal { .. } => "signal",
        Event::Spawned { .. } => "spawned",
        Event::Despawned { .. } => "despawned",
        Event::SpawnRejected { .. } => "spawn_rejected",
        Event::User { .. } => "user",
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Call {
    action: String,
    #[serde(default)]
    scene: Option<String>,
    #[serde(default)]
    ticks: Option<u32>,
    #[serde(default)]
    input: Option<Held>,
    #[serde(default)]
    stop_on_events: Vec<String>,
    #[serde(default)]
    inspect: Vec<Uuid>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    tick: Option<u32>,
    #[serde(default)]
    #[cfg_attr(not(feature = "capture"), allow(dead_code))]
    width: Option<u32>,
    #[serde(default)]
    #[cfg_attr(not(feature = "capture"), allow(dead_code))]
    height: Option<u32>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Held {
    move_x: f32,
    move_y: f32,
    jump: bool,
    dash: bool,
    actions: Vec<String>,
    /// A UI button pressed on the first tick of the step.
    click: Option<Uuid>,
    frame: Option<Box<InputFrame>>,
}

/// The fields `input` accepts, read from the type that parses it.
pub fn input_fields() -> Vec<String> {
    let error = serde_json::from_value::<Held>(json!({"__mir_probe": 0}))
        .err()
        .map(|error| error.to_string())
        .unwrap_or_default();
    error
        .split_once("expected")
        .map(|(_, names)| {
            names
                .split('`')
                .skip(1)
                .step_by(2)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Input held for a number of consecutive ticks.
type Recording = Vec<(u32, InputFrame)>;

fn record(recording: &mut Recording, input: &InputFrame) {
    match recording.last_mut() {
        Some((repeat, last)) if last == input => *repeat += 1,
        _ => recording.push((1, *input)),
    }
}

fn new_runtime(game: &GamePackage, editing: bool) -> Result<Runtime, String> {
    if editing {
        Runtime::from_current_scene(&game.project)
    } else {
        Runtime::new(&game.project)
    }
}

/// Run the first `ticks` ticks of a recording from the beginning.
fn replay(
    game: &GamePackage,
    editing: bool,
    recording: &Recording,
    ticks: u32,
) -> Result<(Runtime, Recording), String> {
    let mut runtime = new_runtime(game, editing)?;
    let mut replayed = Recording::new();
    let mut remaining = ticks;
    for (repeat, input) in recording {
        let advance = remaining.min(*repeat);
        for _ in 0..advance {
            runtime.step_frame(FrameClip::EXPOSURE_TICK_SECONDS, input);
        }
        if advance > 0 {
            replayed.push((advance, *input));
        }
        remaining -= advance;
        if remaining == 0 {
            break;
        }
    }
    if remaining > 0 {
        return Err("The recording is shorter than the requested tick".into());
    }
    Ok((runtime, replayed))
}

struct Checkpoint {
    tick: u32,
    state_hash: String,
    recording: Recording,
}

struct Session {
    game: GamePackage,
    editing: bool,
    /// The document revision the game was compiled from.
    revision: u64,
    runtime: Runtime,
    tick: u32,
    recording: Recording,
    /// Diagnostics already reported to the client.
    reported: usize,
    checkpoints: BTreeMap<String, Checkpoint>,
    #[cfg(feature = "capture")]
    renderer: Option<((u32, u32), mir_engine::render::Renderer)>,
}

impl Session {
    fn state(&self, document: &Document) -> Result<Value, String> {
        let scene = self.runtime.active_scene();
        Ok(json!({
            "tick": self.tick,
            "scene": scene.id,
            "scene_name": scene.name,
            "state_hash": state_hash(&self.runtime)?,
            "won": self.runtime.room_won(),
            "time_scale": self.runtime.time_scale(),
            "paused": self.runtime.game_paused(),
            "loaded_scenes": self.runtime.loaded_scenes(),
            "dropped_user_events": self.runtime.events.dropped_user_events(),
            "dropped_gameplay_events": self.runtime.events.dropped_gameplay_events(),
            "revision": self.revision,
            // The running game keeps the document it was started from.
            "document_changed": document.revision != self.revision,
            "checkpoints": self.checkpoints.iter()
                .map(|(name, checkpoint)| json!({"name": name, "tick": checkpoint.tick}))
                .collect::<Vec<_>>(),
        }))
    }

    fn new_diagnostics(&mut self) -> (Vec<Value>, usize) {
        let (mut diagnostics, mut omitted) = (Vec::new(), 0);
        self.collect_diagnostics(&mut diagnostics, &mut omitted);
        (diagnostics, omitted)
    }

    fn collect_diagnostics(&mut self, diagnostics: &mut Vec<Value>, omitted: &mut usize) -> bool {
        let fresh = &self.runtime.diagnostics[self.reported.min(self.runtime.diagnostics.len())..];
        let room = MAX_REPORTED - diagnostics.len();
        diagnostics.extend(fresh.iter().take(room).map(|diagnostic| json!(diagnostic)));
        *omitted += fresh.len().saturating_sub(room);
        self.reported = self.runtime.diagnostics.len();
        fresh.iter().any(mir_engine::runtime::Diagnostic::is_error)
    }

    fn inspect(&self, ids: &[Uuid]) -> Result<Value, String> {
        if ids.len() > MAX_INSPECTED {
            return Err(format!(
                "Inspect at most {MAX_INSPECTED} entities in one call"
            ));
        }
        let snapshot = self.runtime.snapshot();
        let position = |id| self.runtime.entity_position_2d(id);
        let variables: Vec<Value> = self
            .game
            .project
            .settings
            .game_variables
            .iter()
            .map(|(id, variable)| {
                json!({"id": id, "name": variable.name, "value": self.runtime.game_variable(*id)})
            })
            .collect();
        if ids.is_empty() {
            return Ok(json!({
                "total": snapshot.entities.len(),
                "entities": snapshot.entities.iter().take(MAX_LISTED)
                    .map(|entity| json!({"id": entity.id, "name": entity.name, "position": position(entity.id)}))
                    .collect::<Vec<_>>(),
                "variables": variables,
            }));
        }
        Ok(json!({
            "entities": ids.iter().map(|id| {
                let entity = snapshot.entities.iter().find(|entity| entity.id == *id);
                json!({"id": id, "position": position(*id), "entity": entity})
            }).collect::<Vec<_>>(),
            "variables": variables,
        }))
    }

    fn step(&mut self, call: Call) -> Result<Value, String> {
        let ticks = call.ticks.unwrap_or(1);
        if !(1..=MAX_TICKS as u32).contains(&ticks) {
            return Err(format!("ticks must be between 1 and {MAX_TICKS}"));
        }
        if ticks > MAX_SESSION_TICKS - self.tick {
            return Err(format!(
                "A debug session ends at tick {MAX_SESSION_TICKS}. Restore an earlier tick or start again."
            ));
        }
        for name in &call.stop_on_events {
            if !EVENTS.contains(&name.as_str()) {
                return Err(format!(
                    "Unknown event {name}; use one of {}",
                    EVENTS.join(", ")
                ));
            }
        }
        let held = call.input.unwrap_or_default();
        let axis = |value: f32| {
            value
                .is_finite()
                .then(|| value.clamp(-1., 1.))
                .ok_or("move_x and move_y must be numbers")
        };
        let input = Input {
            move_x: axis(held.move_x)?,
            move_y: axis(held.move_y)?,
            jump: held.jump,
            dash: held.dash,
            actions: held.actions,
            clicked_button: held.click,
            frame: held.frame,
        };
        // An edit between calls may have changed the document's action indices.
        // The running game and its checkpoints use the bindings from start.
        let mut warnings = InputWarnings::default();
        let mut input = warnings.frame(&self.game.project.settings.bindings, input, 1)?;
        // Scene changes are counted tick by tick, so leaving a scene and coming back within
        // the step still reports a change. With a scene graph every new scene world is a
        // scene change, also a link back into the same scene; without one it is a room
        // restart, which is not.
        let routed = !self.game.project.flow.is_empty();
        let mut scene = self.runtime.active_scene().id;
        let mut scene_changed = false;
        let mut generation = self.runtime.scene_generation;
        let (mut events, mut events_omitted) = (Vec::new(), 0usize);
        let (mut diagnostics, mut diagnostics_omitted) = (Vec::new(), 0usize);
        let mut stopped_by = "ticks";
        let mut advanced = 0;
        for _ in 0..ticks {
            self.runtime
                .step_frame(FrameClip::EXPOSURE_TICK_SECONDS, &input);
            record(&mut self.recording, &input);
            self.tick += 1;
            advanced += 1;
            // Held buttons persist. Clicks, text, wheel and touch transitions
            // are consumed once, as on an interactive host.
            input.clicked_button = None;
            input.device.finish_tick();
            let mut matched = false;
            // A scene link that replaced the world during the tick carries that tick's events
            // into the entered world.
            for event in self.runtime.events.current() {
                let name = event_name(event);
                matched |= call.stop_on_events.iter().any(|wanted| wanted == name);
                if events.len() < MAX_REPORTED {
                    let mut reported = json!({"tick": self.tick, "event": event});
                    if let Some((name, payload)) = self.runtime.events.user_event_json(event) {
                        reported["name"] = name.into();
                        reported["payload"] = payload;
                    }
                    events.push(reported);
                } else {
                    events_omitted += 1;
                }
            }
            let now = self.runtime.active_scene().id;
            let new_world = self.runtime.scene_generation != generation;
            scene_changed |= now != scene || (routed && new_world);
            scene = now;
            // A new scene world (a scene change or a room restart) starts the game's
            // diagnostics over, beginning with those the left world recorded in the tick and
            // its `on_stop` diagnostics.
            if new_world || self.runtime.diagnostics.len() < self.reported {
                generation = self.runtime.scene_generation;
                self.reported = 0;
            }
            if self.collect_diagnostics(&mut diagnostics, &mut diagnostics_omitted) {
                stopped_by = "diagnostic";
                break;
            }
            if matched {
                stopped_by = "event";
                break;
            }
        }
        let mut result = json!({
            "advanced": advanced,
            "stopped_by": stopped_by,
            "scene_changed": scene_changed,
            "events": events,
            "events_omitted": events_omitted,
            "diagnostics": diagnostics,
            "diagnostics_omitted": diagnostics_omitted,
        });
        warnings.report(&mut result);
        if !call.inspect.is_empty() {
            result["inspected"] = self.inspect(&call.inspect)?["entities"].take();
        }
        Ok(result)
    }

    fn save(&mut self, name: &str) -> Result<Value, String> {
        if name.is_empty() || name.len() > MAX_NAME_BYTES {
            return Err(format!(
                "Use a checkpoint name of 1 to {MAX_NAME_BYTES} bytes"
            ));
        }
        if !self.checkpoints.contains_key(name) && self.checkpoints.len() == MAX_CHECKPOINTS {
            return Err(format!(
                "A session keeps {MAX_CHECKPOINTS} checkpoints. Save over an existing name."
            ));
        }
        let state_hash = state_hash(&self.runtime)?;
        let replaced = self
            .checkpoints
            .insert(
                name.into(),
                Checkpoint {
                    tick: self.tick,
                    state_hash,
                    recording: self.recording.clone(),
                },
            )
            .is_some();
        Ok(json!({"saved": name, "replaced": replaced}))
    }

    fn restore(&mut self, call: &Call) -> Result<Value, String> {
        let (recording, tick, expected) = match (&call.name, call.tick) {
            (Some(name), None) => {
                let checkpoint = self
                    .checkpoints
                    .get(name)
                    .ok_or_else(|| format!("No checkpoint named {name}"))?;
                (
                    &checkpoint.recording,
                    checkpoint.tick,
                    Some(&checkpoint.state_hash),
                )
            }
            (None, Some(tick)) if tick <= self.tick => (&self.recording, tick, None),
            (None, Some(_)) => {
                return Err(format!(
                    "The session is at tick {}; restore a tick at or before it",
                    self.tick
                ));
            }
            (Some(_), Some(_)) => {
                return Err("restore takes a checkpoint name or a tick, not both".into());
            }
            (None, None) => return Err("restore needs a checkpoint name or a tick".into()),
        };
        let (runtime, replayed) = replay(&self.game, self.editing, recording, tick)?;
        if let Some(expected) = expected
            && *expected != state_hash(&runtime)?
        {
            // The session is left where it was.
            return Err("Replaying the checkpoint's input gave a different state, so it was not restored. A script may depend on something other than its input.".into());
        }
        self.reported = runtime.diagnostics.len();
        self.runtime = runtime;
        self.recording = replayed;
        self.tick = tick;
        Ok(json!({"restored_tick": tick}))
    }

    #[cfg(feature = "capture")]
    fn capture(&mut self, document: &Document, call: &Call) -> Result<Value, String> {
        use mir_engine::{camera::View, render::Renderer, runtime::PresentationFrame};
        let size = (call.width.unwrap_or(640), call.height.unwrap_or(360));
        if !CAPTURE_SIDE.contains(&size.0) || !CAPTURE_SIDE.contains(&size.1) {
            return Err(format!(
                "width and height must be between {} and {}",
                CAPTURE_SIDE.start(),
                CAPTURE_SIDE.end()
            ));
        }
        if self.renderer.as_ref().is_none_or(|(held, _)| *held != size) {
            self.renderer = None;
            let mut renderer = pollster::block_on(Renderer::offscreen(size.0, size.1)).map_err(|error| {
                format!("Screen capture needs a GPU adapter and none could be used here ({error}). Stepping, events and entity snapshots work without one.")
            })?;
            renderer.load_streamed_textures(&self.game)?;
            self.renderer = Some((size, renderer));
        }
        let renderer = &mut self.renderer.as_mut().unwrap().1;
        // The aspect ratio only places screen-space UI; it is not part of the game state.
        self.runtime
            .record_presentation(0., 0, size.0 as f32 / size.1 as f32);
        let view = View {
            grid: false,
            ..self.runtime.play_camera().unwrap_or_default()
        };
        let mut frame = PresentationFrame::default();
        renderer.render(frame.update(&self.runtime, &view), &view, None)?;
        let relative = format!(
            ".mir/debug/tick-{:06}-{}.png",
            self.tick,
            &Uuid::new_v4().simple().to_string()[..8]
        );
        renderer.save_offscreen(&mir_project::confined(document.root, &relative, true)?)?;
        Ok(json!({"image": relative, "width": size.0, "height": size.1}))
    }

    #[cfg(not(feature = "capture"))]
    fn capture(&mut self, _: &Document, _: &Call) -> Result<Value, String> {
        Err("This build cannot capture the screen: rendering needs a GPU and is left out of the default build. Rebuild with `--features capture` on a machine with a GPU, or capture from the editor. Stepping, events and entity snapshots work without it.".into())
    }
}

/// Holds at most one debug session for a project.
#[derive(Default)]
pub struct Debugger {
    session: Option<Session>,
}

impl Debugger {
    /// Whether a game is being debugged.
    pub fn is_running(&self) -> bool {
        self.session.is_some()
    }

    pub fn call(&mut self, document: &Document, arguments: Value) -> Result<Value, String> {
        let call: Call = serde_json::from_value(arguments).map_err(|error| error.to_string())?;
        if call.action == "start" {
            return self.start(document, &call);
        }
        if !ACTIONS.contains(&call.action.as_str()) {
            return Err(format!("action must be one of {}", ACTIONS.join(", ")));
        }
        if call.action == "stop" {
            let stopped = self.session.take();
            return Ok(
                json!({"stopped": stopped.is_some(), "tick": stopped.map(|session| session.tick)}),
            );
        }
        let session = self
            .session
            .as_mut()
            .ok_or("No debug session is running. Call debug with action start first.")?;
        let mut result = match call.action.as_str() {
            "step" => session.step(call)?,
            "inspect" => session.inspect(&call.inspect)?,
            "save" => session.save(call.name.as_deref().unwrap_or_default())?,
            "restore" => session.restore(&call)?,
            "capture" => session.capture(document, &call)?,
            _ => json!({}),
        };
        result["session"] = session.state(document)?;
        Ok(result)
    }

    fn start(&mut self, document: &Document, call: &Call) -> Result<Value, String> {
        let editing = match call.scene.as_deref() {
            None | Some("start") => false,
            Some("editing") => true,
            Some(_) => return Err("scene must be start or editing".into()),
        };
        let entry = if editing {
            compiler::Entry::Play
        } else {
            compiler::Entry::Export
        };
        let (game, _) =
            compiler::PackagePlan::new(document.project, entry)?.build(document.root)?;
        game.validate()?;
        let runtime = new_runtime(&game, editing)?;
        let replaced = self.session.is_some();
        let mut session = Session {
            game,
            editing,
            revision: document.revision,
            runtime,
            tick: 0,
            recording: Recording::new(),
            reported: 0,
            checkpoints: BTreeMap::new(),
            #[cfg(feature = "capture")]
            renderer: None,
        };
        let (diagnostics, diagnostics_omitted) = session.new_diagnostics();
        let result = json!({
            "started": true,
            "replaced_session": replaced,
            "diagnostics": diagnostics,
            "diagnostics_omitted": diagnostics_omitted,
            "session": session.state(document)?,
        });
        self.session = Some(session);
        Ok(result)
    }
}

#[cfg(test)]
mod tests;
