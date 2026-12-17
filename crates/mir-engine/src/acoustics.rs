//! Authored listener volumes. Cue IDs refer to ordinary Sound2D entities in this scene.
use crate::{Scene, storage::EntityId};
use glam::{Mat4, Vec2, Vec3};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AudioVolume {
    pub size: [f32; 2],
    /// Zero bypasses the low-pass filter.
    pub cutoff_hz: f32,
    pub playback_rate: f32,
    pub step_distance: f32,
    /// How long a listener leaving this volume carries water onto other surfaces.
    pub drying_seconds: f32,
    pub step: Option<Uuid>,
    /// An additive sole/water layer for footsteps on this surface.
    pub wet_step: Option<Uuid>,
    pub enter: Option<Uuid>,
    pub exit: Option<Uuid>,
}
impl Default for AudioVolume {
    fn default() -> Self {
        Self {
            size: [4., 2.],
            cutoff_hz: 0.,
            playback_rate: 1.,
            step_distance: 0.85,
            drying_seconds: 0.,
            wet_step: None,
            step: None,
            enter: None,
            exit: None,
        }
    }
}
impl AudioVolume {
    pub(crate) fn validate(self, scene: &Scene) -> Result<(), String> {
        if !self.size.iter().all(|v| (0.001..=10000.).contains(v))
            || !(0.0..=20000.).contains(&self.cutoff_hz)
            || !(0.1..=1.).contains(&self.playback_rate)
            || !(0.0..=120.).contains(&self.drying_seconds)
            || !(0.05..=100.).contains(&self.step_distance)
        {
            return Err("Invalid audio volume size, cutoff, playback rate or step distance".into());
        }
        for id in [self.step, self.wet_step, self.enter, self.exit]
            .into_iter()
            .flatten()
        {
            if !scene
                .entities
                .iter()
                .any(|e| e.id == id && e.sound.is_some())
            {
                return Err("Audio volume cue must reference a sound in this scene".into());
            }
        }
        Ok(())
    }
    fn contains(&self, inverse: Mat4, point: Vec3, margin: f32) -> bool {
        inverse
            .transform_point3(point)
            .truncate()
            .abs()
            .cmple(Vec2::from(self.size) * 0.5 + Vec2::splat(margin))
            .all()
    }
}
pub(crate) struct Region {
    pub handle: EntityId,
    pub volume: AudioVolume,
    inside: Option<bool>,
    travelled: f32,
    step_due: bool,
}
impl Region {
    pub fn new(handle: EntityId, volume: AudioVolume) -> Self {
        Self {
            handle,
            volume,
            inside: None,
            travelled: 0.,
            step_due: false,
        }
    }
}
#[derive(Clone, Copy, Debug, Serialize)]
pub struct SoundCue {
    pub sound: Uuid,
    pub gain: f32,
}
pub struct ListenerMix {
    pub cutoff_hz: f32,
    pub playback_rate: f32,
    pub cues: Vec<SoundCue>,
}
impl Default for ListenerMix {
    fn default() -> Self {
        Self {
            cutoff_hz: 0.,
            playback_rate: 1.,
            cues: Vec::new(),
        }
    }
}
#[derive(Default)]
pub(crate) struct Acoustics {
    pub regions: Vec<Region>,
    pub mix: ListenerMix,
    drying_duration: f32,
    drying_left: f32,
}
impl Acoustics {
    pub fn reset(&mut self) {
        self.drying_left = 0.;
        self.drying_duration = 0.;
        for region in &mut self.regions {
            region.inside = None;
            region.travelled = 0.;
        }
    }
    pub fn sample(
        &mut self,
        before: Vec3,
        position: Vec3,
        foot: Vec3,
        grounded: bool,
        dt: f32,
        inverse: impl Fn(EntityId) -> Mat4,
    ) {
        let mix = &mut self.mix;
        // The tick's first system clears the cues; scripts may already have queued some.
        mix.cutoff_hz = 0.;
        mix.playback_rate = 1.;
        let mut saturation = 0_f32;
        for region in &mut self.regions {
            let field = region.volume;
            let inverse = inverse(region.handle);
            // A small release margin keeps buoyant bodies bobbing at the surface from retriggering splashes.
            let margin = if region.inside == Some(true) {
                (field.size[1] * 0.02).min(0.08)
            } else {
                0.
            };
            let inside = field.contains(inverse, position, margin);
            let previous = region
                .inside
                .replace(inside)
                .unwrap_or_else(|| field.contains(inverse, before, 0.));
            if inside != previous {
                if let Some(sound) = if inside { field.enter } else { field.exit } {
                    mix.cues.push(SoundCue { sound, gain: 1. });
                }
            }
            if inside {
                saturation = saturation.max(field.drying_seconds);
                mix.playback_rate = mix.playback_rate.min(field.playback_rate);
                if field.cutoff_hz > 0. && (mix.cutoff_hz == 0. || field.cutoff_hz < mix.cutoff_hz)
                {
                    mix.cutoff_hz = field.cutoff_hz;
                }
            }
            region.step_due = false;
            if (field.step.is_some() || field.wet_step.is_some())
                && grounded
                && field.contains(inverse, foot, 0.)
            {
                region.travelled += (position.x - before.x).abs();
                if region.travelled >= field.step_distance {
                    region.step_due = true;
                    region.travelled %= field.step_distance;
                }
            } else {
                region.travelled = 0.;
            }
        }
        // Resolve contact sounds after sampling all volumes so scene order cannot change the mix.
        let wet_gain = if saturation > 0. {
            self.drying_duration = saturation;
            self.drying_left = saturation;
            0.
        } else if self.drying_left > 0. {
            self.drying_left = (self.drying_left - dt).max(0.);
            let fraction = self.drying_left / self.drying_duration;
            fraction * fraction * (3. - 2. * fraction)
        } else {
            0.
        };
        for region in self.regions.iter().filter(|r| r.step_due) {
            if let Some(sound) = region.volume.step {
                mix.cues.push(SoundCue { sound, gain: 1. });
            }
            if let Some(sound) = region.volume.wet_step.filter(|_| wet_gain > 0.) {
                mix.cues.push(SoundCue {
                    sound,
                    gain: wet_gain,
                });
            }
        }
    }
}
