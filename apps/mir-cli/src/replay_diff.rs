//! Offline diagnostics only: both worlds start fresh and receive the same recording.
//! Sampling allocates outside fixed steps; it is never part of normal playback.
use super::{Args, Result, input_end, load_game};
use mir_engine::{
    authoring::FrameClip,
    input::InputFrame,
    package::GamePackage,
    runtime::{
        Runtime,
        checkpoint::{game_id, state_hash},
        exposure_trace::{self, InputEndPolicy},
    },
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use uuid::Uuid;

fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn bindings(game: &GamePackage) -> Value {
    json!(game.project.settings.bindings)
}

fn frames(
    game: &GamePackage,
    bytes: &[u8],
    allow_empty: bool,
    side: &str,
) -> Result<Vec<InputFrame>> {
    exposure_trace::read_bound_frames_with_empty(
        bytes,
        &game.project.settings.bindings,
        allow_empty,
        |_| Ok(()),
        |name, segment| {
            eprintln!("mir diff: {side} segment {segment} ignores undeclared action {name:?}")
        },
    )
}

fn entity_sample(runtime: &Runtime, selector: &str) -> Value {
    let id = Uuid::parse_str(selector).ok();
    let snapshot = runtime.snapshot();
    let matched: BTreeMap<_, _> = snapshot
        .entities
        .iter()
        .filter(|entity| id.map_or(entity.name == selector, |id| entity.id == id))
        .map(|entity| {
            (
                entity.id,
                json!({
                    "entity": entity,
                    "position": runtime.entity_position_2d(entity.id),
                }),
            )
        })
        .collect();
    json!({"count": matched.len(), "entities": matched})
}

fn variable_sample(game: &GamePackage, runtime: &Runtime, selector: &str) -> Value {
    let id = Uuid::parse_str(selector).ok();
    let matched: BTreeMap<_, _> = game
        .project
        .settings
        .game_variables
        .iter()
        .filter(|(key, variable)| id.map_or(variable.name == selector, |id| **key == id))
        .map(|(key, variable)| {
            (
                *key,
                json!({
                    "name": variable.name, "value": runtime.game_variable(*key),
                }),
            )
        })
        .collect();
    json!(matched)
}

fn events(runtime: &Runtime) -> Value {
    let values: Vec<Value> = runtime
        .events
        .current()
        .iter()
        .map(|event| {
            if let Some((name, payload)) = runtime.events.user_event_json(event) {
                json!({"event": event, "name": name, "payload": payload})
            } else {
                json!(event)
            }
        })
        .collect();
    json!({
        "events": values,
        "dropped_user_events": runtime.events.dropped_user_events(),
        "dropped_gameplay_events": runtime.events.dropped_gameplay_events(),
    })
}

fn first(slot: &mut Value, tick: usize, before: Value, after: Value) {
    if slot.is_null() && before != after {
        *slot = json!({"tick": tick, "before": before, "after": after});
    }
}

struct Comparison {
    hash: Value,
    scene: Value,
    input: Value,
    events: Value,
    entities: BTreeMap<String, Value>,
    counts: BTreeMap<String, Value>,
    variables: BTreeMap<String, Value>,
}

impl Comparison {
    fn sample(
        &mut self,
        tick: usize,
        before: &Runtime,
        after: &Runtime,
        a: &GamePackage,
        b: &GamePackage,
    ) -> Result<()> {
        if self.hash.is_null() {
            first(
                &mut self.hash,
                tick,
                json!(state_hash(before)?),
                json!(state_hash(after)?),
            );
        }
        if self.scene.is_null() {
            let scene = |world: &Runtime| json!({"id": world.active_scene().id, "generation": world.scene_generation});
            first(&mut self.scene, tick, scene(before), scene(after));
        }
        if self.events.is_null() {
            first(&mut self.events, tick, events(before), events(after));
        }
        for (selector, change) in &mut self.entities {
            let count = self.counts.get_mut(selector).expect("same selectors");
            if change.is_null() || count.is_null() {
                let left = entity_sample(before, selector);
                let right = entity_sample(after, selector);
                first(count, tick, left["count"].clone(), right["count"].clone());
                first(change, tick, left, right);
            }
        }
        for (selector, change) in &mut self.variables {
            if change.is_null() {
                first(
                    change,
                    tick,
                    variable_sample(a, before, selector),
                    variable_sample(b, after, selector),
                );
            }
        }
        Ok(())
    }

    fn differs(&self) -> bool {
        [&self.hash, &self.scene, &self.input, &self.events]
            .into_iter()
            .chain(self.entities.values())
            .chain(self.counts.values())
            .chain(self.variables.values())
            .any(|value| !value.is_null())
    }
}

pub(super) fn run(args: Args) -> Result<()> {
    args.exact(3)?;
    let a_path = args.path(0, "before project or package")?;
    let b_path = args.path(1, "after project or package")?;
    let recording = args.path(2, "input recording")?;
    let explicit = input_end(&args)?;
    let policy = explicit.unwrap_or(InputEndPolicy::Loop);
    // Read once, so even a concurrent edit cannot give the worlds different recordings.
    let bytes = mir_project::read_limited(&recording, 8 * 1024 * 1024)?;
    let a = load_game(&a_path)?;
    let b = load_game(&b_path)?;
    a.validate()?;
    b.validate()?;
    let af = frames(&a, &bytes, explicit.is_some(), "before")?;
    let bf = frames(&b, &bytes, explicit.is_some(), "after")?;
    if af.len() != bf.len() {
        return Err("Recording resolved to different lengths".into());
    }
    let ticks = args.ticks()?.unwrap_or(af.len());
    let selectors = |flag: &str| -> BTreeMap<String, Value> {
        args.flags
            .iter()
            .filter(|(name, _)| name == flag)
            .filter_map(|(_, value)| value.as_ref())
            .map(|value| (value.to_string_lossy().into_owned(), Value::Null))
            .collect()
    };
    let mut comparison = Comparison {
        hash: Value::Null,
        scene: Value::Null,
        input: Value::Null,
        events: Value::Null,
        entities: selectors("--entity"),
        counts: selectors("--entity"),
        variables: selectors("--variable"),
    };
    let mut before = Runtime::new(&a.project)?;
    let mut after = Runtime::new(&b.project)?;
    let meta = |game: &GamePackage, runtime: &Runtime, path: &std::path::Path| -> Result<Value> {
        Ok(json!({
            "path": path, "game_id": game_id(&game.project)?,
            "package_version": game.package_version(),
            "package_sha256": digest(&game.to_json()?),
            "start_scene": runtime.active_scene().id,
            "bindings": bindings(game),
        }))
    };
    let a_meta = meta(&a, &before, &a_path)?;
    let b_meta = meta(&b, &after, &b_path)?;
    exposure_trace::check_diagnostics(&before, 0, "before")?;
    exposure_trace::check_diagnostics(&after, 0, "after")?;
    comparison.sample(0, &before, &after, &a, &b)?;
    let neutral = InputFrame::default();
    let mut completed = 0;
    for (index, (left, right)) in policy
        .frames(af.iter(), ticks, &neutral)
        .zip(policy.frames(bf.iter(), ticks, &neutral))
        .enumerate()
    {
        completed = index + 1;
        if comparison.input.is_null() {
            first(&mut comparison.input, completed, json!(left), json!(right));
        }
        before.step_frame(FrameClip::EXPOSURE_TICK_SECONDS, left);
        after.step_frame(FrameClip::EXPOSURE_TICK_SECONDS, right);
        exposure_trace::check_diagnostics(&before, completed, "before")?;
        exposure_trace::check_diagnostics(&after, completed, "after")?;
        comparison.sample(completed, &before, &after, &a, &b)?;
    }
    let differs = comparison.differs();
    let report = json!({
        "mode": "fresh_replay_not_checkpoint_restore",
        "before": a_meta, "after": b_meta, "recording": recording,
        "recording_sha256": digest(&bytes),
        "input_end": policy, "requested_ticks": ticks, "completed_ticks": completed,
        "different": differs,
        "first_hash_difference": comparison.hash,
        "first_scene_difference": comparison.scene,
        "first_input_difference": comparison.input,
        "first_event_difference": comparison.events,
        "first_entity_differences": comparison.entities,
        "first_entity_count_differences": comparison.counts,
        "first_variable_differences": comparison.variables,
        "final_hashes": {"before": state_hash(&before)?, "after": state_hash(&after)?},
    });
    if args.has("--json") {
        println!("{report}");
    } else {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|error| error.to_string())?
        );
    }
    if differs {
        Err("Replay difference detected".into())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn first_difference_survives_reconvergence() {
        let mut difference = Value::Null;
        first(&mut difference, 2, json!(1), json!(2));
        first(&mut difference, 3, json!(1), json!(1));
        first(&mut difference, 4, json!(3), json!(4));
        assert_eq!(difference, json!({"tick": 2, "before": 1, "after": 2}));
    }
}
