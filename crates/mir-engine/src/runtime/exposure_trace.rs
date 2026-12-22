//! Opt-in fixed-tick sampling of the animation state and the values sent to presentation.
use super::{Input, Runtime, events::Event};
use crate::authoring::FrameClip;
use crate::input::{Bindings, InputFrame};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, io::Read};
use uuid::Uuid;

/// Longest trace in fixed ticks, ten minutes at 60 Hz.
pub const MAX_TICKS: usize = 36_000;
const MAX_INPUT_BYTES: usize = 64 * 1024;

/// What fixed-tick playback does when its recording is exhausted.
///
/// An empty recording stops immediately under Stop; otherwise it supplies neutral
/// frames. Loop repeats the original recording, never its neutral tail.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InputEndPolicy {
    /// Finish playback as soon as the recorded input ends.
    Stop,
    /// Supply neutral input for the remaining requested ticks.
    #[default]
    Neutral,
    /// Repeat the original input, or supply neutral input if it is empty.
    Loop,
}

impl std::fmt::Display for InputEndPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Stop => "stop",
            Self::Neutral => "neutral",
            Self::Loop => "loop",
        })
    }
}

impl std::str::FromStr for InputEndPolicy {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "stop" => Ok(Self::Stop),
            "neutral" => Ok(Self::Neutral),
            "loop" => Ok(Self::Loop),
            _ => Err("Input end policy must be stop, neutral or loop".into()),
        }
    }
}

impl InputEndPolicy {
    /// Resolve at most `ticks` frames, without allocating or expanding a compact
    /// recording. The caller keeps the neutral frame alive for the iterator.
    pub fn frames<'a>(
        self,
        frames: impl Iterator<Item = &'a InputFrame> + Clone,
        ticks: usize,
        neutral: &'a InputFrame,
    ) -> impl Iterator<Item = &'a InputFrame> {
        let mut frames = frames.fuse();
        let original = frames.clone();
        std::iter::from_fn(move || match frames.next() {
            Some(frame) => Some(frame),
            None => match self {
                Self::Stop => None,
                Self::Neutral => Some(neutral),
                Self::Loop => {
                    frames = original.clone();
                    Some(frames.next().unwrap_or(neutral))
                }
            },
        })
        .take(ticks)
    }
}

/// Animation state and presentation values of one exposure-timed sprite at a tick.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SpriteSample {
    /// Current animation state.
    pub state: Uuid,
    /// Current exposure of that state, if any.
    pub exposure: Option<Uuid>,
    /// Texture the presented visual draws.
    pub texture: Option<Uuid>,
    /// Exposure pivot in original PNG canvas pixels, from the top-left edge.
    pub pivot_pixels: Option<[f32; 2]>,
    /// Width and height in pixels of the exposure's PNG canvas.
    pub canvas_pixels: Option<[u32; 2]>,
    /// Pivot sent to presentation, normalized to the unflipped source rectangle.
    pub render_pivot: Option<[f32; 2]>,
    /// UV bounds sent to presentation in the original PNG, before horizontal flip; omitted when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub render_trim: Option<[f32; 4]>,
    /// Whether the presented sprite is mirrored horizontally.
    pub flip_x: Option<bool>,
}

/// State of one puzzle door at a tick.
#[derive(Debug, PartialEq, Serialize)]
pub struct DoorSample {
    /// Whether the door is open.
    pub passable: bool,
    /// Whether the door currently has a visual.
    pub visible: bool,
    /// Whether the door currently has a collision body.
    pub solid: bool,
}

/// Pressure-plate puzzle state at a tick, captured only when the scene has doors.
#[derive(Debug, PartialEq, Serialize)]
pub struct PuzzleSample {
    /// World position of each puzzle actor, keyed by entity id.
    pub actors: BTreeMap<Uuid, [f32; 2]>,
    /// State of each door, keyed by entity id.
    pub doors: BTreeMap<Uuid, DoorSample>,
    /// Whether each victory label is shown, keyed by entity id.
    pub victory_labels: BTreeMap<Uuid, bool>,
}

impl PuzzleSample {
    /// Capture puzzle state only, without copying events or traversing sprite animations.
    pub fn capture(runtime: &Runtime) -> Option<Self> {
        if runtime.puzzle.door_count() == 0 {
            return None;
        }
        let scene = runtime.snapshot();
        Some(Self {
            actors: runtime
                .puzzle
                .actor_handles()
                .map(|actor| {
                    (
                        *runtime.entity_ids.get(actor).unwrap(),
                        runtime.world_position(actor).to_array(),
                    )
                })
                .collect(),
            doors: runtime
                .transforms
                .iter()
                .filter_map(|(handle, _)| {
                    let passable = runtime.puzzle.door_open(handle)?;
                    let door = &scene.entities[handle.slot()];
                    Some((
                        door.id,
                        DoorSample {
                            passable,
                            visible: door.visual.is_some(),
                            solid: door.body.is_some(),
                        },
                    ))
                })
                .collect(),
            victory_labels: runtime
                .victory_visibility
                .iter()
                .map(|(handle, _)| {
                    let label = &scene.entities[handle.slot()];
                    (label.id, label.ui.is_some())
                })
                .collect(),
        })
    }
}

/// One sampled fixed tick of a trace.
#[derive(Debug, PartialEq, Serialize)]
pub struct Tick {
    /// Tick index; zero is sampled before the first step.
    pub tick: usize,
    /// Active scene.
    pub scene: Uuid,
    /// Runtime scene generation, which increases each time the world is switched or restarted.
    pub scene_generation: u64,
    /// Samples of sprites whose animation sets use exposures, keyed by entity id.
    pub sprites: BTreeMap<Uuid, SpriteSample>,
    /// Events emitted during this tick.
    pub events: Vec<Event>,
    /// Puzzle state, omitted for scenes without puzzle doors.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub puzzle: Option<PuzzleSample>,
}

impl Tick {
    /// Sample tick zero before the first input, then once after each fixed simulation step.
    pub fn capture(runtime: &Runtime, tick: usize) -> Self {
        let mut timed = runtime
            .animators
            .iter()
            .filter_map(|(handle, animator)| {
                let entity = runtime.authored.entities.get(handle.slot())?;
                let set = entity.animation_set.as_ref()?;
                set.has_exposures().then_some((handle, animator, set))
            })
            .peekable();
        let mut sprites = BTreeMap::new();
        if timed.peek().is_some() {
            let presentation = runtime.snapshot();
            for (handle, animator, set) in timed {
                let rendered = &presentation.entities[handle.slot()];
                let visual = rendered.visual.as_ref();
                let exposure = animator.exposure(set);
                sprites.insert(
                    rendered.id,
                    SpriteSample {
                        state: animator.state_id(set),
                        exposure: exposure.map(|key| key.id),
                        texture: visual.and_then(|visual| visual.texture),
                        pivot_pixels: exposure.map(|key| key.pivot),
                        canvas_pixels: exposure
                            .and_then(|key| runtime.exposure_canvases.get(&key.texture).copied()),
                        render_pivot: visual.and_then(|visual| visual.render_pivot),
                        render_trim: visual.and_then(|visual| visual.render_trim),
                        flip_x: visual.map(|visual| visual.flip_x),
                    },
                );
            }
        }
        Self {
            tick,
            scene: runtime.active_scene().id,
            scene_generation: runtime.scene_generation,
            sprites,
            events: runtime.events.current().to_vec(),
            puzzle: PuzzleSample::capture(runtime),
        }
    }
}

/// Parses a trace length, rejecting values outside 1 to [`MAX_TICKS`].
pub fn parse_tick_count(value: &str) -> Result<usize, String> {
    value
        .parse::<usize>()
        .ok()
        .filter(|ticks| (1..=MAX_TICKS).contains(ticks))
        .ok_or_else(|| format!("Tick count must be between 1 and {MAX_TICKS}"))
}

/// Read a named (v1) or indexed (v2) trace into one input per tick.
/// Named inputs preserve their original names. Movement axes are clamped as in the game.
pub fn read_inputs(reader: impl Read) -> Result<Vec<Input>, String> {
    read_inputs_checked(reader, |_| Ok(()))
}

/// Validates the recording duration without expanding named payloads in memory.
pub fn input_count(reader: impl Read) -> Result<usize, String> {
    expand(reader, false, |_| Ok(())).map(|ticks| ticks.len())
}

/// Validate each unexpanded segment before clamping and repeating it.
/// Prefer [`read_frames_checked`] on a host that knows its bindings.
pub fn read_inputs_checked(
    reader: impl Read,
    mut validate: impl FnMut(&Input) -> Result<(), String>,
) -> Result<Vec<Input>, String> {
    expand(reader, false, |mut input| {
        validate(&input)?;
        input.move_x = super::input_axis(input.move_x);
        input.move_y = super::input_axis(input.move_y);
        Ok(input)
    })
}

/// Validate and resolve each segment exactly once before expanding it. No action
/// names are allocated in a replay tick. Check project-specific slots in `convert`.
pub fn read_frames_checked(
    reader: impl Read,
    mut convert: impl FnMut(&Input) -> Result<InputFrame, String>,
) -> Result<Vec<InputFrame>, String> {
    expand(reader, false, |input| convert(&input))
}

/// Bind all inputs before publishing the first tick. Named legacy actions can be
/// ignored with a warning. Invalid indices in a v2 frame always reject the trace.
/// The authority may impose stricter limits before any movement is clamped.
pub fn read_bound_frames(
    reader: impl Read,
    bindings: &Bindings,
    validate: impl FnMut(&Input) -> Result<(), String>,
    warn: impl FnMut(&str, usize),
) -> Result<Vec<InputFrame>, String> {
    read_bound_frames_with_empty(reader, bindings, false, validate, warn)
}

/// Explicit playback policies can accept a well-formed, zero-length recording;
/// legacy readers retain their existing nonempty-trace validation.
pub fn read_bound_frames_with_empty(
    reader: impl Read,
    bindings: &Bindings,
    allow_empty: bool,
    mut validate: impl FnMut(&Input) -> Result<(), String>,
    mut warn: impl FnMut(&str, usize),
) -> Result<Vec<InputFrame>, String> {
    let action_count = bindings.custom_actions().count();
    let mut missing = BTreeMap::new();
    let mut segment = 0;
    let frames = expand(reader, allow_empty, |input| {
        segment += 1;
        validate(&input)?;
        for name in bindings.undeclared_actions(&input.actions) {
            if !missing.contains_key(name) {
                missing.insert(name.to_owned(), segment);
            }
        }
        let frame = InputFrame::from_input(&input, bindings.custom_actions());
        frame.validate(action_count)?;
        Ok(frame)
    })?;
    for (name, first) in missing {
        warn(&name, first);
    }
    Ok(frames)
}

const FRAME_VERSION: u32 = 2;
const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Recording {
    version: u32,
    #[serde(deserialize_with = "read_runs")]
    segments: Vec<FrameRun>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FrameRun {
    ticks: usize,
    frame: InputFrame,
}

// Enforce the run limit while decoding, before compact JSON can grow into an
// unbounded vector of fixed-size frames. Both formats use positive durations.
pub(super) fn bounded_runs<'de, D, T, const MAX: usize>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct Runs<T, const MAX: usize>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>, const MAX: usize> serde::de::Visitor<'de> for Runs<T, MAX> {
        type Value = Vec<T>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "at most {MAX} input runs")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            let mut runs = Vec::new();
            while let Some(item) = seq.next_element()? {
                if runs.len() == MAX {
                    return Err(serde::de::Error::invalid_length(MAX + 1, &self));
                }
                runs.push(item);
            }
            Ok(runs)
        }
    }
    deserializer.deserialize_seq(Runs::<T, MAX>(std::marker::PhantomData))
}

fn read_runs<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<FrameRun>, D::Error> {
    bounded_runs::<D, FrameRun, MAX_TICKS>(d)
}

fn expand<T: Clone>(
    reader: impl Read,
    allow_empty: bool,
    mut convert: impl FnMut(Input) -> Result<T, String>,
) -> Result<Vec<T>, String> {
    #[derive(Deserialize)]
    struct Segment {
        ticks: usize,
        #[serde(default, alias = "device", alias = "analog")]
        frame: Option<serde::de::IgnoredAny>,
        #[serde(flatten)]
        input: Input,
    }
    let mut bytes = Vec::new();
    reader
        .take((MAX_FRAME_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|err| err.to_string())?;
    let mut inputs = Vec::new();
    let mut append = |ticks: usize, input: Input| -> Result<(), String> {
        if ticks == 0 || ticks > MAX_TICKS - inputs.len() {
            return Err("Invalid input trace duration".into());
        }
        let sample = convert(input)?;
        inputs.extend(std::iter::repeat_n(sample, ticks));
        Ok(())
    };
    if bytes.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'{') {
        if bytes.len() > MAX_FRAME_BYTES {
            return Err("Input frame trace exceeds 8 MiB".into());
        }
        let record: Recording = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        if record.version != FRAME_VERSION {
            return Err(format!(
                "Unsupported input trace version {}",
                record.version
            ));
        }
        for FrameRun { ticks, frame } in record.segments {
            frame.validate(crate::input::MAX_CUSTOM_ACTIONS)?;
            append(
                ticks,
                Input {
                    move_x: frame.move_x,
                    move_y: frame.move_y,
                    jump: frame.jump,
                    dash: frame.dash,
                    clicked_button: frame.clicked_button,
                    frame: Some(Box::new(frame)),
                    ..Default::default()
                },
            )?;
        }
    } else {
        if bytes.len() > MAX_INPUT_BYTES {
            return Err("Input trace exceeds 64 KiB".into());
        }
        for segment in serde_json::from_slice::<Vec<Segment>>(&bytes).map_err(|e| e.to_string())? {
            if segment.frame.is_some() {
                return Err("Indexed frame data requires input trace version 2".into());
            }
            append(segment.ticks, segment.input)?;
        }
    }
    if inputs.is_empty() && !allow_empty {
        return Err("Empty input trace".into());
    }
    Ok(inputs)
}

/// Write a bounded v2 recording with adjacent identical device frames coalesced.
/// For export only. Samples are quantized at capture, before the simulation runs.
pub fn write_frames(mut writer: impl std::io::Write, frames: &[InputFrame]) -> Result<(), String> {
    if !(1..=MAX_TICKS).contains(&frames.len()) {
        return Err("Invalid input trace duration".into());
    }
    let mut segments = Vec::<FrameRun>::new();
    for &frame in frames {
        frame.validate(crate::input::MAX_CUSTOM_ACTIONS)?;
        if let Some(run) = segments.last_mut()
            && run.frame == frame
        {
            run.ticks += 1;
        } else {
            segments.push(FrameRun { ticks: 1, frame });
        }
    }
    let bytes = serde_json::to_vec(&Recording {
        version: FRAME_VERSION,
        segments,
    })
    .map_err(|e| e.to_string())?;
    if bytes.len() > MAX_FRAME_BYTES {
        return Err("Input frame trace exceeds 8 MiB".into());
    }
    writer.write_all(&bytes).map_err(|e| e.to_string())
}

/// Advance one fixed tick, cycling the supplied input or using neutral input when empty.
pub fn step(runtime: &mut Runtime, inputs: &[Input], index: usize) {
    let frame = if inputs.is_empty() {
        InputFrame::default()
    } else {
        runtime.input_frame(&inputs[index % inputs.len()])
    };
    runtime.step_frame(FrameClip::EXPOSURE_TICK_SECONDS, &frame);
}

/// Fails with the runtime's first error, naming `entry`, the tick and the file.
pub fn check_diagnostics(runtime: &Runtime, tick: usize, entry: &str) -> Result<(), String> {
    if let Some(error) = runtime.first_error() {
        return Err(format!(
            "{entry} failed at tick {tick} ({}): {}",
            error.file, error.message
        ));
    }
    Ok(())
}
