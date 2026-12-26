//! Direction-independent sprite clips. Physics owns the body; animation only selects its appearance.
use crate::texture::TextureAsset;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

/// Platformer animation clips of registered texture frames; idle, run, jump and dash each hold 1 to 64 frames.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MotionClips {
    /// Frames shown while grounded and not moving, looped every `idle_seconds`.
    pub idle: Vec<Uuid>,
    /// Frames shown while grounded and moving, advanced by distance travelled.
    pub run: Vec<Uuid>,
    /// Ordered from takeoff through apex to descent.
    pub jump: Vec<Uuid>,
    /// Frames spread over the dash duration.
    pub dash: Vec<Uuid>,
    /// Frames shown while pushing a prop, advanced by distance, up to 64; empty by default, in which case pushing uses the run or idle clip.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub push: Vec<Uuid>,
    /// Seconds per idle cycle, 0.01 to 60.
    pub idle_seconds: f32,
    /// World distance covered by one full running cycle.
    pub stride_length: f32,
    /// Ribbon attachment relative to the sprite center, in fractions of its width and height.
    #[serde(default)]
    pub trail_anchor: [f32; 2],
    /// Whether a dash started in the air keeps its ribbon trail following the descent until landing; off by default.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub follow_to_landing: bool,
}
impl MotionClips {
    /// Iterates every frame texture of the idle, run, jump, dash and push clips.
    pub fn textures(&self) -> impl Iterator<Item = &Uuid> {
        self.idle
            .iter()
            .chain(&self.run)
            .chain(&self.jump)
            .chain(&self.dash)
            .chain(&self.push)
    }

    pub(crate) fn validate(&self, textures: &BTreeMap<Uuid, TextureAsset>) -> Result<(), String> {
        if [&self.idle, &self.run, &self.jump, &self.dash]
            .iter()
            .any(|c| !(1..=64).contains(&c.len()))
            || self.push.len() > 64
            || !(0.01..=60.).contains(&self.idle_seconds)
            || !(0.01..=100.).contains(&self.stride_length)
            || self.trail_anchor.iter().any(|v| !(-0.5..=0.5).contains(v))
            || self.textures().any(|id| !textures.contains_key(id))
        {
            return Err("Platformer animation needs four 1-64 frame clips, registered textures, a positive cycle time and stride length".into());
        }
        Ok(())
    }

    pub(crate) fn dash_frame(&self, progress: f32) -> Uuid {
        frame(&self.dash, progress)
    }
}

fn frame(frames: &[Uuid], phase: f32) -> Uuid {
    frames[((phase.clamp(0., 1.) * frames.len() as f32) as usize).min(frames.len() - 1)]
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Pose {
    #[default]
    Idle,
    Run,
    Jump,
    Dash,
    Push,
}

#[derive(Default)]
pub(crate) struct MotionState {
    pose: Pose,
    phase: f32,
    pub(crate) left: bool,
}

/// Motion observed after one physics step, used to choose and advance a clip.
#[derive(Default)]
pub(crate) struct MotionInput {
    pub dx: f32,
    pub facing: f32,
    pub grounded: bool,
    pub vertical_ratio: f32,
    pub dash: Option<f32>,
    pub pushing: bool,
}

impl MotionState {
    pub(crate) fn advance(&mut self, clips: &MotionClips, dt: f32, input: MotionInput) {
        let MotionInput {
            dx,
            facing,
            grounded,
            vertical_ratio,
            dash,
            pushing,
        } = input;
        let facing = if facing.abs() > 0.001 {
            facing
        } else {
            dx / dt
        };
        if facing.abs() > 0.001 {
            self.left = facing < 0.;
        }
        let previous = self.pose;
        self.pose = if dash.is_some() {
            Pose::Dash
        } else if !grounded {
            Pose::Jump
        } else if pushing && !clips.push.is_empty() {
            Pose::Push
        } else if dx.abs() > 0.00001 {
            Pose::Run
        } else {
            Pose::Idle
        };
        if previous != self.pose {
            self.phase = 0.;
        }
        self.phase = match self.pose {
            Pose::Dash => dash.unwrap_or_default(),
            Pose::Jump => (0.5 - vertical_ratio * 0.5).clamp(0., 1.),
            Pose::Run => (self.phase + dx.abs() / clips.stride_length).fract(),
            Pose::Push => (self.phase + dx.abs() / (clips.stride_length * 0.65)).fract(),
            Pose::Idle => (self.phase + dt / clips.idle_seconds).fract(),
        };
    }

    pub(crate) fn texture(&self, clips: &MotionClips) -> Uuid {
        let frames = match self.pose {
            Pose::Idle => &clips.idle,
            Pose::Run => &clips.run,
            Pose::Jump => &clips.jump,
            Pose::Dash => &clips.dash,
            Pose::Push => &clips.push,
        };
        frame(frames, self.phase)
    }
}
