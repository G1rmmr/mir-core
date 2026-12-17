//! Door opening sequences: short tick-timed cutscenes that offset the camera, emit particles and
//! play a sound while player movement input is suppressed.
use super::{Runtime, events::Event, physics::parent_matrix};
use crate::input::InputFrame;
use crate::{Entity, Scene, acoustics::SoundCue};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub(crate) const SKIP_ACTION: &str = "skip_sequence";

/// A short presentation played when a door entity opens: a camera nudge, sparks and an optional sound.
///
/// While it plays, move, jump and dash input is suppressed; the `skip_sequence` action ends it.
/// Validation requires the door to be a static sprite.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DoorSequence {
    /// Length of the sequence in fixed ticks, from 1 to 300.
    pub ticks: u16,
    /// Camera offset in world units at the start, eased to zero by the end; each axis in `-16..=16`.
    pub camera_offset: [f32; 2],
    /// Spark origin in the door's local space; each axis in `-16..=16`.
    pub socket: [f32; 2],
    /// Number of sparks, at most 16.
    pub particles: u8,
    /// Seed for spark directions, combined with the opening tick.
    pub seed: u32,
    /// Scene entity whose manual, non-looping sound plays when the door opens; `None` by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sound: Option<Uuid>,
}

/// Presentation of a [`DoorSequence`] sampled at one tick.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DoorPose {
    /// Camera offset in world units at this tick.
    pub camera_offset: [f32; 2],
    /// Progress through the sequence in `0..1`, or `None` once it has ended.
    pub particle_fraction: Option<f32>,
}

impl DoorSequence {
    pub(crate) fn validate(&self, entity: &Entity, scene: &Scene) -> Result<(), String> {
        let coordinates_valid = self
            .camera_offset
            .into_iter()
            .chain(self.socket)
            .all(|value| (-16. ..=16.).contains(&value));
        let sound_valid = self.sound.is_none_or(|id| {
            scene.entities.iter().any(|source| {
                source.id == id
                    && source
                        .sound
                        .as_ref()
                        .is_some_and(|s| s.source.is_some() && !s.autoplay && !s.clip.looping)
            })
        });
        if !(1..=300).contains(&self.ticks)
            || self.particles > 16
            || !coordinates_valid
            || !sound_valid
            || !matches!(
                entity.body.as_ref().map(|body| &body.kind),
                Some(crate::BodyKind::Static)
            )
            || !entity
                .visual
                .as_ref()
                .is_some_and(|visual| visual.shape == crate::Shape::Sprite)
        {
            return Err(format!(
                "{} / {}: door sequence needs a static sprite, 1-300 ticks, at most 16 particles, bounded offsets and a non-looping manual sound",
                scene.name, entity.name
            ));
        }
        Ok(())
    }

    /// Scrubbing and mid-sequence preview sample presentation only.
    pub fn pose(&self, tick: u16) -> DoorPose {
        if tick >= self.ticks {
            return DoorPose {
                camera_offset: [0.; 2],
                particle_fraction: None,
            };
        }
        let progress = f32::from(tick) / f32::from(self.ticks);
        let weight = 1. - progress * progress * (3. - 2. * progress);
        DoorPose {
            camera_offset: self.camera_offset.map(|axis| axis * weight),
            particle_fraction: Some(progress),
        }
    }
}

struct Active {
    age: u16,
    authored_index: usize,
    opening_tick: u64,
    origin: [f32; 3],
}

#[derive(Default)]
pub(super) struct DoorSequences {
    active: Vec<(Uuid, Active)>,
    /// Index of the project's `skip_sequence` action, if the project declares one.
    skip_action: Option<usize>,
}

impl DoorSequences {
    pub(super) fn new(scene: &Scene, bindings: &crate::input::Bindings) -> Self {
        let count = scene
            .entities
            .iter()
            .filter(|e| e.door_sequence.is_some())
            .count();
        Self {
            active: Vec::with_capacity(count),
            skip_action: bindings.custom_actions().position(|name| name == SKIP_ACTION),
        }
    }

    pub(super) fn reset(&mut self) {
        self.active.clear();
    }

    pub(super) fn advance(&mut self, scene: &Scene, input: &mut InputFrame) -> bool {
        if self.skip_action.is_some_and(|index| input.actions.contains(index)) {
            self.active.clear();
        } else {
            self.active.retain_mut(|(_, active)| {
                active.age += 1;
                active.age
                    < scene.entities[active.authored_index]
                        .door_sequence
                        .as_ref()
                        .unwrap()
                        .ticks
            });
        }
        if !self.active.is_empty() {
            input.move_x = 0.;
            input.move_y = 0.;
            input.jump = false;
            input.dash = false;
        }
        self.active.is_empty()
    }

    pub(super) fn timing(&self, scene: &Scene) -> Option<(u16, u16)> {
        let (_, active) = self.active.first()?;
        let track = scene.entities[active.authored_index]
            .door_sequence
            .as_ref()
            .unwrap();
        Some((active.age, track.ticks))
    }

    pub(super) fn offset(&self, scene: &Scene, preview_tick: Option<u16>) -> Option<[f32; 2]> {
        let (_, active) = self.active.first()?;
        let track = scene.entities[active.authored_index]
            .door_sequence
            .as_ref()
            .unwrap();
        let pose = track.pose(preview_tick.unwrap_or(active.age));
        pose.particle_fraction.map(|_| pose.camera_offset)
    }

    pub(super) fn spark() -> Entity {
        let mut spark = Entity::sprite_with_id(
            Uuid::nil(),
            "Door spark",
            [0.; 3],
            [0.045, 0.045, 1.],
            [1., 0.58, 0.18, 1.],
        );
        spark.visual.as_mut().unwrap().unlit = true;
        spark
    }

    pub(super) fn present(
        &self,
        authored: &Scene,
        output: &mut Scene,
        preview_tick: Option<u16>,
        sparks: &mut Vec<Entity>,
    ) {
        for (index, &(door, ref active)) in self.active.iter().enumerate() {
            let track = authored.entities[active.authored_index]
                .door_sequence
                .as_ref()
                .unwrap();
            let tick = if index == 0 {
                preview_tick.unwrap_or(active.age)
            } else {
                active.age
            };
            let Some(progress) = track.pose(tick).particle_fraction else {
                continue;
            };
            for index in 0..track.particles {
                let sample = seed(track.seed, active.opening_tick, index);
                let angle = (sample & 0xffff) as f32 / 65536. * std::f32::consts::TAU;
                let reach = 0.15 + ((sample >> 16) & 255) as f32 / 512.;
                let position = [
                    active.origin[0] + angle.cos() * reach * progress,
                    active.origin[1] + angle.sin() * reach * progress,
                    active.origin[2] + 0.03,
                ];
                let id = Uuid::from_u128(
                    door.as_u128() ^ (0xfaf0_b838_6b5e_28ceu128 << 64) ^ u128::from(index),
                );
                if output.entities.iter().any(|entity| entity.id == id) {
                    continue;
                }
                let mut sprite = sparks.pop().unwrap_or_else(Self::spark);
                sprite.id = id;
                sprite.transform.position = position;
                sprite.visual.as_mut().unwrap().color[3] = 1. - progress;
                output.entities.push(sprite);
            }
        }
    }
}

fn seed(seed: u32, tick: u64, index: u8) -> u32 {
    let mut value = seed ^ (tick as u32).wrapping_mul(0x9e37_79b9) ^ u32::from(index);
    value = (value ^ (value >> 16)).wrapping_mul(0x7feb_352d);
    value = (value ^ (value >> 15)).wrapping_mul(0x846c_a68b);
    value ^ (value >> 16)
}

impl Runtime {
    pub(super) fn sample_door_sequences(&mut self) {
        for event in self.events.current() {
            let (Event::DoorOpened { door } | Event::DoorClosed { door }) = *event else {
                continue;
            };
            let slot = self
                .door_sequences
                .active
                .binary_search_by_key(&door, |(id, _)| *id);
            if matches!(event, Event::DoorClosed { .. }) {
                if let Ok(index) = slot {
                    self.door_sequences.active.remove(index);
                }
                continue;
            }
            let Some((index, entity)) = self
                .authored
                .entities
                .iter()
                .enumerate()
                .find(|(_, entity)| entity.id == door)
            else {
                continue;
            };
            let Some(track) = &entity.door_sequence else {
                continue;
            };
            let handle = self.transforms.iter().nth(index).unwrap().0;
            let world = parent_matrix(handle, &self.parents, &self.transforms)
                * self.transforms.get(handle).unwrap().matrix();
            let origin = world
                .transform_point3(glam::vec3(track.socket[0], track.socket[1], 0.))
                .to_array();
            let active = Active {
                age: 0,
                authored_index: index,
                opening_tick: self.telemetry.tick,
                origin,
            };
            match slot {
                Ok(index) => self.door_sequences.active[index].1 = active,
                Err(index) => self.door_sequences.active.insert(index, (door, active)),
            }
            if let Some(sound) = track.sound {
                self.acoustics.mix.cues.push(SoundCue { sound, gain: 1. });
            }
        }
    }
}
