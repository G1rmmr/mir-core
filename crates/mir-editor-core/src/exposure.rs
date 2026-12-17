use mir_engine::{
    Project,
    animation::AnimationSet,
    authoring::{ExposureGeometry, FrameClip, FrameExposure},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::Edit;

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(
    tag = "kind",
    content = "id",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum ExposureTarget {
    Shared(Uuid),
    Embedded(Uuid),
}

impl ExposureTarget {
    pub fn set(self, project: &Project) -> Option<&AnimationSet> {
        match self {
            Self::Shared(id) => Some(&project.animation_assets.get(&id)?.set),
            Self::Embedded(id) => project
                .scene
                .entities
                .iter()
                .find(|entity| entity.id == id)?
                .animation_set
                .as_ref(),
        }
    }

    pub fn clip(self, project: &Project, state: Uuid) -> Option<&FrameClip> {
        self.set(project)?
            .states
            .iter()
            .find(|item| item.id == state)
            .map(|item| &item.clip)
    }

    pub fn clip_edit(
        self,
        project: &Project,
        state: Uuid,
        clip: FrameClip,
    ) -> Result<Edit, String> {
        let replace = |set: &mut AnimationSet| {
            set.states
                .iter_mut()
                .find(|item| item.id == state)
                .ok_or("Animation state is no longer available")?
                .clip = clip;
            Ok::<_, String>(())
        };
        Ok(match self {
            Self::Shared(id) => {
                let mut asset = project
                    .animation_assets
                    .get(&id)
                    .ok_or("Missing animation asset")?
                    .clone();
                replace(&mut asset.set)?;
                Edit::SetAnimationAsset { id, asset }
            }
            Self::Embedded(id) => {
                let mut entity = project
                    .scene
                    .entities
                    .iter()
                    .find(|entity| entity.id == id)
                    .ok_or("Missing animated entity")?
                    .clone();
                replace(
                    entity
                        .animation_set
                        .as_mut()
                        .ok_or("Missing animation set")?,
                )?;
                Edit::Update { entity }
            }
        })
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExposureChange {
    pub target: ExposureTarget,
    pub state: Uuid,
    pub index: usize,
    pub ticks: u16,
    pub pivot: [f32; 2],
    pub geometry: ExposureGeometry,
}

pub fn initial_ticks(fps: f32, index: usize) -> u16 {
    let step = 60. / f64::from(fps);
    let start = (step * index as f64).round();
    let end = (step * (index + 1) as f64).round();
    ((end - start) as u16).max(1)
}

pub fn exposure_key_id(state: Uuid, index: usize, texture: Uuid) -> Uuid {
    let mut digest = Sha256::new();
    digest.update(state.as_bytes());
    digest.update(texture.as_bytes());
    digest.update((index as u64).to_le_bytes());
    let mut id: [u8; 16] = digest.finalize()[..16].try_into().unwrap();
    id[6] = (id[6] & 0x0f) | 0x80;
    id[8] = (id[8] & 0x3f) | 0x80;
    Uuid::from_bytes(id)
}

impl ExposureChange {
    pub fn edit(self, project: &Project) -> Result<Option<Edit>, String> {
        let original = self
            .target
            .clip(project, self.state)
            .ok_or("Animation state is no longer available")?;
        let mut clip = original.clone();
        if clip.exposures_v1.is_empty() {
            let fps = clip.fps;
            clip.exposures_v1 = clip
                .frames
                .drain(..)
                .enumerate()
                .map(|(index, texture)| {
                    let image = project.textures.get(&texture).ok_or("Missing frame PNG")?;
                    let mut key = FrameExposure::new(
                        texture,
                        initial_ticks(fps, index),
                        [image.width, image.height],
                    );
                    key.id = exposure_key_id(self.state, index, texture);
                    Ok(key)
                })
                .collect::<Result<_, String>>()?;
        }
        let key = clip
            .exposures_v1
            .get_mut(self.index)
            .ok_or("Exposure is no longer available")?;
        key.ticks = self.ticks;
        key.pivot = self.pivot;
        key.geometry = self.geometry;
        clip.validate(project)?;
        if &clip == original {
            return Ok(None);
        }
        self.target.clip_edit(project, self.state, clip).map(Some)
    }
}
