//! Sprite state graphs and authoring rigs, independent of a particular game controller.
use crate::{
    Project,
    authoring::{FrameClip, FrameExposure},
    input::InputFrame,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use uuid::Uuid;

/// Condition that fires a [`Transition`], checked once per animation step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Condition {
    /// The current state's clip has reached its end.
    Finished,
    /// The absolute move input exceeds 0.001 on either axis.
    Move,
    /// The absolute move input is at most 0.001 on both axes.
    Rest,
    /// The input's `jump` flag is set.
    Jump,
    /// The input's `dash` flag is set.
    Dash,
}
/// Edge from one animation state to another.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Transition {
    /// ID of the state to switch to; must name a state in the same set.
    pub target: Uuid,
    /// Condition that fires the transition.
    pub condition: Condition,
    /// Whether the transition is considered; disabled transitions never fire.
    pub enabled: bool,
}
/// One state of an [`AnimationSet`] with its clip and outgoing transitions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    /// Identifier, unique within the set.
    pub id: Uuid,
    /// Display name: not blank, at most 64 characters, without control characters.
    pub name: String,
    /// Frames played while the state is active; its rate must be 0.25 to 120 fps.
    pub clip: FrameClip,
    /// Outgoing transitions, at most 64; the first enabled one whose condition holds fires.
    pub transitions: Vec<Transition>,
}
impl State {
    /// Creates a state with a fresh random ID, a default clip and no transitions.
    pub fn new(name: String) -> Self {
        Self {
            id: Uuid::new_v4(),
            name,
            clip: FrameClip::default(),
            transitions: vec![],
        }
    }
}
/// A rig joint, optionally parented to another joint.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Joint {
    /// Position in the rig image, normalized so each axis lies in `0..=1`.
    pub point: [f32; 2],
    /// Index of the parent joint in [`AnimationSet::joints`], or `None` for a root; cycles are rejected.
    pub parent: Option<usize>,
}
/// A sprite state graph with an optional rig image and skeleton.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnimationSet {
    /// States of the graph, at most 64, with unique IDs.
    pub states: Vec<State>,
    /// ID of the state an animator starts in.
    pub entry: Uuid,
    /// Project texture used as the rig image, if any.
    pub start_png: Option<Uuid>,
    /// Skeleton joints over the rig image, at most 128.
    pub joints: Vec<Joint>,
}
/// A named project asset, shared by any number of authored sprite instances.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnimationAsset {
    /// Display name of the asset.
    pub name: String,
    /// The shared state graph and rig.
    pub set: AnimationSet,
}
impl crate::Entity {
    /// Returns the entity's animation: the referenced project asset if set, otherwise its inline set.
    pub fn animation<'a>(&'a self, project: &'a Project) -> Option<&'a AnimationSet> {
        if let Some(id) = self.animation_asset {
            project.animation_assets.get(&id).map(|asset| &asset.set)
        } else {
            self.animation_set.as_ref()
        }
    }
}
impl crate::Scene {
    /// Replaces each entity's asset reference with an inline copy of that asset's set.
    ///
    /// References to assets missing from `assets` are left unchanged.
    pub fn bake_animations(&mut self, assets: &std::collections::BTreeMap<Uuid, AnimationAsset>) {
        for entity in &mut self.entities {
            if let Some(asset) = entity.animation_asset.and_then(|id| assets.get(&id)) {
                entity.animation_set = Some(asset.set.clone());
                entity.animation_asset = None;
            }
        }
    }
}
impl AnimationSet {
    /// Returns whether any state's clip has timeline exposures.
    pub fn has_exposures(&self) -> bool {
        self.states.iter().any(|state| !state.clip.exposures_v1.is_empty())
    }

    /// Returns whether a timed exposure broadcasts a user event.
    pub fn has_exposure_events(&self) -> bool {
        self.states.iter().any(|state| state.clip.exposures_v1.iter().any(|key| key.event.is_some()))
    }

    /// Returns whether any state's clip has an exposure with geometry.
    pub fn has_exposure_geometry(&self) -> bool {
        self.states.iter().any(|state| state.clip.has_exposure_geometry())
    }

    /// Creates a set with one entry state named `name`, playing `clip` if given.
    pub fn new(name: String, clip: Option<FrameClip>, start_png: Option<Uuid>) -> Self {
        let mut state = State::new(name);
        if let Some(c) = clip {
            state.clip = c;
        }
        Self {
            entry: state.id,
            states: vec![state],
            start_png,
            joints: vec![],
        }
    }
    /// Iterates the texture IDs the set uses: the rig image, then each state's clip textures.
    pub fn textures(&self) -> impl Iterator<Item = Uuid> + '_ {
        self.start_png.into_iter().chain(
            self.states
                .iter()
                .flat_map(|s| s.clip.textures()),
        )
    }
    /// Checks the set against `project`.
    ///
    /// Rejects duplicate state IDs, a missing entry, more than 64 states, a rig image
    /// missing from the project, more than 128 joints, joints outside the rig or in a
    /// broken hierarchy, invalid state names, transitions to missing states, and clips
    /// outside 0.25 to 120 fps or failing clip validation.
    pub fn validate(&self, project: &Project) -> Result<(), String> {
        let ids: BTreeSet<_> = self.states.iter().map(|s| s.id).collect();
        if self.states.len() > 64 || ids.len() != self.states.len() || !ids.contains(&self.entry) {
            return Err("Animation needs unique states and a valid entry".into());
        }
        if self
            .start_png
            .is_some_and(|id| !project.textures.contains_key(&id))
            || self.joints.len() > 128
        {
            return Err("Invalid rig image or joint count".into());
        }
        for (i, j) in self.joints.iter().enumerate() {
            if !j.point.iter().all(|v| (0.0..=1.).contains(v)) {
                return Err("Joint outside rig".into());
            }
            let mut parent = j.parent;
            let mut seen = BTreeSet::from([i]);
            while let Some(p) = parent {
                if p >= self.joints.len() || !seen.insert(p) {
                    return Err("Invalid skeleton hierarchy".into());
                }
                parent = self.joints[p].parent;
            }
        }
        for state in &self.states {
            if state.name.trim().is_empty()
                || state.name.chars().count() > 64
                || state.name.chars().any(char::is_control)
                || state.transitions.len() > 64
                || state.transitions.iter().any(|t| !ids.contains(&t.target))
                || !(0.25..=120.).contains(&state.clip.fps)
            {
                return Err("Invalid animation state or transition".into());
            }
            if !state.clip.is_empty() {
                state.clip.validate(project)?;
            }
        }
        Ok(())
    }
}
pub(crate) struct Animator {
    state: usize,
    elapsed: f32,
    ticks: f64,
    entry_pending: bool,
}
impl Animator {
    pub fn new(set: &AnimationSet) -> Self {
        Self {
            state: set.states.iter().position(|s| s.id == set.entry).unwrap(),
            elapsed: 0.,
            ticks: 0.,
            entry_pending: true,
        }
    }
    pub fn advance(&mut self, set: &AnimationSet, dt: f32, input: &InputFrame) -> bool {
        self.advance_with_entries(set, dt, input, None)
    }

    /// Reports crossed source exposures in (old, new] before applying a transition.
    /// The caller handles initial entry and entry into the destination state separately.
    pub(crate) fn advance_with_entries(
        &mut self,
        set: &AnimationSet,
        dt: f32,
        input: &InputFrame,
        entries: Option<&mut dyn FnMut(usize)>,
    ) -> bool {
        let state = &set.states[self.state];
        let clip = &state.clip;
        let duration = clip.frames.len().max(1) as f32 / clip.fps;
        let length = f64::from(clip.exposure_ticks());
        let already_finished = if length > 0. { self.ticks >= length } else { self.elapsed >= duration };
        let finished = if length > 0. {
            let previous = self.ticks;
            self.ticks += f64::from(dt) / f64::from(FrameClip::EXPOSURE_TICK_SECONDS);
            if let Some(emit) = entries
                && self.ticks > previous
                && self.ticks.is_finite()
            {
                let end = self.ticks as u64;
                let period = length as u64;
                let last_cycle = if clip.looping { end / period } else { 0 };
                'cycles: for cycle in 0..=last_cycle {
                    let mut boundary = cycle * period;
                    for (index, exposure) in clip.exposures_v1.iter().enumerate() {
                        if boundary > end {
                            break 'cycles;
                        }
                        if boundary > previous as u64 {
                            emit(index);
                        }
                        let Some(next) = boundary.checked_add(u64::from(exposure.ticks)) else {
                            break 'cycles;
                        };
                        boundary = next;
                    }
                }
            }
            self.ticks >= length
        } else {
            self.elapsed += dt;
            self.elapsed >= duration
        };
        let moving = input.move_x.abs().max(input.move_y.abs()) > 0.001;
        let transition = state.transitions.iter().find(|edge| {
            edge.enabled
                && match edge.condition {
                    Condition::Finished => finished,
                    Condition::Move => moving,
                    Condition::Rest => !moving,
                    Condition::Jump => input.jump,
                    Condition::Dash => input.dash,
                }
        });
        if let Some(edge) = transition {
            self.enter(set.states.iter().position(|s| s.id == edge.target).unwrap());
        } else if length > 0. {
            self.ticks = if clip.looping {
                self.ticks % length
            } else {
                self.ticks.min(length)
            };
        } else if clip.looping {
            self.elapsed %= duration;
        } else {
            self.elapsed = self.elapsed.min(duration);
        }
        finished && !already_finished
    }

    pub(crate) fn enter(&mut self, state: usize) {
        self.entry_pending = true;
        self.state = state;
        self.elapsed = 0.;
        self.ticks = 0.;
    }
    pub(crate) fn take_entry(&mut self) -> Option<usize> {
        std::mem::take(&mut self.entry_pending).then_some(self.state)
    }
    pub(crate) fn state_index(&self) -> usize {
        self.state
    }
    pub(crate) fn state_id(&self, set: &AnimationSet) -> Uuid {
        set.states[self.state].id
    }

    pub fn exposure<'a>(&self, set: &'a AnimationSet) -> Option<&'a FrameExposure> {
        set.states[self.state].clip.exposure_at(self.ticks as u64)
    }

    pub fn texture(&self, set: &AnimationSet) -> Option<Uuid> {
        let clip = &set.states[self.state].clip;
        if let Some(exposure) = self.exposure(set) {
            return Some(exposure.texture);
        }
        clip.frame(self.elapsed).or(set.start_png)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn looping_exposure_sampling_at_four_rates() {
        let texture = Uuid::new_v4();
        let set = AnimationSet::new(
            "Walk".into(),
            Some(FrameClip {
                exposures_v1: [1, 2, 1]
                    .map(|ticks| FrameExposure::new(texture, ticks, [8, 8]))
                    .into(),
                looping: true,
                ..Default::default()
            }),
            None,
        );
        let frames = &set.states[0].clip.exposures_v1;
        for (rate, expected) in [
            (0., [0; 9]),
            (0.5, [0, 0, 1, 1, 1, 1, 2, 2, 0]),
            (1., [0, 1, 1, 2, 0, 1, 1, 2, 0]),
            (4., [0; 9]),
        ] {
            let mut animator = Animator::new(&set);
            let mut crossed = Vec::new();
            for index in expected {
                assert_eq!(animator.exposure(&set).unwrap().id, frames[index].id);
                animator.advance_with_entries(
                    &set,
                    FrameClip::EXPOSURE_TICK_SECONDS * rate,
                    &InputFrame::default(),
                    Some(&mut |index| crossed.push(index)),
                );
            }
            let expected: &[usize] = match rate {
                0. => &[],
                0.5 => &[1, 2, 0],
                1. => &[1, 2, 0, 1, 2, 0, 1],
                _ => &[1, 2, 0].repeat(9),
            };
            assert_eq!(crossed, expected);
        }
    }

    #[test]
    fn nonlooping_exposures_hold_or_transition_after_the_last_tick() {
        let texture = Uuid::new_v4();
        let first = FrameExposure::new(texture, 3, [8, 8]);
        let last = FrameExposure::new(texture, 2, [8, 8]);
        assert_ne!(first.id, last.id);
        let mut set = AnimationSet::new(
            "Opening".into(),
            Some(FrameClip {
                exposures_v1: vec![first.clone(), last.clone()],
                looping: false,
                ..Default::default()
            }),
            None,
        );
        let mut complete = State::new("Open".into());
        let open = FrameExposure::new(Uuid::new_v4(), 1, [8, 8]);
        complete.clip.exposures_v1.push(open.clone());
        set.states.push(complete.clone());

        let run = |set: &AnimationSet| {
            let mut animator = Animator::new(set);
            (0..8)
                .map(|_| {
                    let sample = (animator.state_id(set), animator.exposure(set).unwrap().id);
                    animator.advance(set, FrameClip::EXPOSURE_TICK_SECONDS, &InputFrame::default());
                    sample
                })
                .collect::<Vec<_>>()
        };
        let head = (set.entry, first.id);
        let tail = (set.entry, last.id);
        assert_eq!(run(&set), [head, head, head, tail, tail, tail, tail, tail]);
        set.states[0].transitions.push(Transition {
            target: complete.id,
            condition: Condition::Finished,
            enabled: true,
        });
        let finished = (complete.id, open.id);
        assert_eq!(
            run(&set),
            [head, head, head, tail, tail, finished, finished, finished]
        );
    }

    #[test]
    fn enabled_transitions_reset_local_time_and_nonlooping_state_holds() {
        let ids = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
        let mut set = AnimationSet::new(
            "Idle".into(),
            Some(FrameClip {
                frames: vec![ids[0]],
                fps: 10.,
                looping: true,
                ..Default::default()
            }),
            None,
        );
        let mut run = State::new("Run".into());
        run.clip = FrameClip {
            frames: vec![ids[1], ids[2]],
            fps: 10.,
            looping: false,
            ..Default::default()
        };
        run.transitions.push(Transition {
            target: set.entry,
            condition: Condition::Rest,
            enabled: true,
        });
        set.states[0].transitions.push(Transition {
            target: run.id,
            condition: Condition::Move,
            enabled: false,
        });
        set.states.push(run);
        let mut animator = Animator::new(&set);
        let go = InputFrame {
            move_x: 1.,
            ..Default::default()
        };
        animator.advance(&set, 0.12, &go);
        assert_eq!(animator.texture(&set), Some(ids[0]));
        set.states[0].transitions[0].enabled = true;
        animator.advance(&set, 0.01, &go);
        assert_eq!(animator.texture(&set), Some(ids[1]));
        for _ in 0..100 {
            animator.advance(&set, 0.01, &go);
        }
        assert_eq!(animator.texture(&set), Some(ids[2]));
        animator.advance(&set, 0.01, &Default::default());
        assert_eq!(animator.texture(&set), Some(ids[0]));
    }
}
