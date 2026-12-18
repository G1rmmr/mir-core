//! Bake and index a scene only when its source or a referenced animation set changes.
use super::{TextureUse, hash_value};
use mir_engine::{
    Project, Scene,
    authoring::FrameClip,
    tilemap::chunks::{ChunkId, ChunkRecord, TileChunks},
};
#[cfg(not(target_arch = "wasm32"))]
use rayon::prelude::*;
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    sync::Arc,
};
use uuid::Uuid;

#[derive(Default)]
pub(super) struct SceneCache {
    scenes: BTreeMap<Uuid, Arc<BakedScene>>,
    clips: BTreeMap<String, Arc<ClipPlan>>,
}

struct BakedScene {
    input_sha256: String,
    content_sha256: String,
    scene: Scene,
    textures: BTreeSet<Uuid>,
    sounds: BTreeSet<String>,
    clips: BTreeMap<String, Arc<ClipPlan>>,
    tile_chunks: TileChunks,
    tile_records: Vec<ChunkRecord>,
    bodies: BTreeMap<Uuid, String>,
}

#[derive(Clone, Serialize)]
struct ClipPlan {
    frame_count: usize,
    exposure_ticks: u32,
    textures: BTreeSet<Uuid>,
}

#[derive(Serialize)]
pub(super) struct SceneRecord {
    input_sha256: String,
    content_sha256: String,
    clip_keys: Vec<String>,
    reused: bool,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    sequences: BTreeMap<Uuid, SequenceRecord>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tile_chunks: Vec<ChunkRecord>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    removed_tile_chunks: Vec<ChunkId>,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    changed_solid_chunks: BTreeSet<ChunkId>,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    changed_collision_bodies: BTreeSet<Uuid>,
}

#[derive(Serialize)]
struct SequenceRecord {
    name: String,
    cues: usize,
    last_tick: u32,
    timing_constraints: usize,
}

#[derive(Serialize)]
pub(super) struct ClipRecord {
    scene_ids: BTreeSet<Uuid>,
    #[serde(flatten)]
    plan: ClipPlan,
    reused: bool,
}

type TextureUses = BTreeMap<Uuid, BTreeSet<TextureUse>>;
#[derive(Default)]
pub(super) struct SoundUses {
    pub(super) scenes: BTreeSet<Uuid>,
    pub(super) prefabs: BTreeSet<Uuid>,
}

pub(super) struct SceneBuild {
    pub(super) cache: SceneCache,
    pub(super) scenes: BTreeMap<Uuid, SceneRecord>,
    pub(super) clips: BTreeMap<String, ClipRecord>,
    pub(super) textures: TextureUses,
    pub(super) sounds: BTreeMap<String, SoundUses>,
    pub(super) has_exposures: bool,
}

impl SceneBuild {
    pub(super) fn assemble(
        document: &Project,
        previous: &SceneCache,
        cancellation: &super::Cancellation,
    ) -> Result<(Scene, Vec<Scene>, Self), String> {
        let mut shared_keys = BTreeMap::new();
        let mut result = Self {
            cache: SceneCache::default(),
            scenes: BTreeMap::new(),
            clips: BTreeMap::new(),
            textures: BTreeMap::new(),
            sounds: BTreeMap::new(),
            has_exposures: false,
        };
        let jobs = document
            .scenes()
            .map(|source| {
                cancellation.checkpoint()?;
                let mut dependencies = BTreeMap::new();
                for id in source.entities.iter().filter_map(|e| e.animation_asset) {
                    let digest = match shared_keys.entry(id) {
                        Entry::Occupied(key) => key.into_mut(),
                        Entry::Vacant(key) => {
                            let asset = document
                                .animation_assets
                                .get(&id)
                                .ok_or("Missing scene animation asset")?;
                            key.insert(hash_value(&asset.set)?)
                        }
                    };
                    dependencies.insert(id, digest.clone());
                }
                Ok((source, dependencies.into_iter().collect::<Vec<_>>()))
            })
            .collect::<Result<Vec<_>, String>>()?;
        let bake = |(source, dependencies)| {
            Self::bake_scene(source, dependencies, document, previous, cancellation)
        };
        #[cfg(not(target_arch = "wasm32"))]
        let artifacts: Vec<_> = if jobs.len() > 1 {
            jobs.into_par_iter().map(bake).collect()
        } else {
            jobs.into_iter().map(bake).collect()
        };
        #[cfg(target_arch = "wasm32")]
        let artifacts: Vec<_> = jobs.into_iter().map(bake).collect();
        // Merge in document order so worker scheduling cannot change the package or errors.
        let mut scenes = artifacts
            .into_iter()
            .map(|artifact| {
                let (artifact, reused) = artifact?;
                let old = previous.scenes.get(&artifact.scene.id);
                Ok(result.record_scene(artifact, reused, old, previous))
            });
        let main = scenes.next().expect("a project always has a current scene")?;
        let others = scenes.collect::<Result<_, String>>()?;
        Ok((main, others, result))
    }

    fn bake_scene(
        source: &Scene,
        dependencies: Vec<(Uuid, String)>,
        document: &Project,
        previous: &SceneCache,
        cancellation: &super::Cancellation,
    ) -> Result<(Arc<BakedScene>, bool), String> {
        cancellation.checkpoint()?;
        let materials: Vec<_> = source.entities.iter()
            .filter_map(|entity| entity.visual.as_ref()?.material_asset)
            .filter_map(|id| document.settings.materials.get(&id))
            .collect();
        let event_definitions: BTreeMap<_, _> = source.event_emissions()
            .filter_map(|emission| Some((&emission.event, document.events.get(&emission.event)?)))
            .collect();
        // Component and event definitions decide which values are texture and sound references.
        let input_sha256 = hash_value(&(
            "mir.scene-bake.v4",
            source,
            dependencies,
            materials,
            &document.components,
            event_definitions,
        ))?;
        let old = previous.scenes.get(&source.id);
        if let Some(artifact) = old.filter(|artifact| artifact.input_sha256 == input_sha256) {
            return Ok((Arc::clone(artifact), true));
        }
        let mut scene = source.clone();
        scene.folders.clear();
        // Prefab links are editor data; placed instances play as ordinary entities.
        for entity in &mut scene.entities {
            entity.prefab = None;
        }
        scene.bake_animations(&document.animation_assets);
        scene.bake_materials(&document.settings.materials)?;
        let textures = scene.render_texture_ids(document);
        let mut sounds = BTreeSet::new();
        mir_engine::package::visit_scene_sound_paths(document, &scene, |path| {
            sounds.insert(path.to_owned());
        });
        let clips = Self::plan_clips(&scene, previous)?;
        let empty = TileChunks::default();
        let (tile_chunks, tile_records) = TileChunks::build_with_checkpoint(
            &scene.tiles,
            &scene.layers,
            old.map_or(&empty, |old| &old.tile_chunks),
            || cancellation.checkpoint(),
        )?;
        let matrices = scene.world_matrices();
        let bodies = scene
            .entities
            .iter()
            .filter_map(|entity| {
                Some((
                    entity.id,
                    entity.body.as_ref()?,
                    matrices[&entity.id].to_cols_array(),
                ))
            })
            .map(|(id, body, matrix)| Ok((id, hash_value(&(body, matrix))?)))
            .collect::<Result<_, String>>()?;
        Ok((
            Arc::new(BakedScene {
                input_sha256,
                content_sha256: hash_value(&scene)?,
                scene,
                textures,
                sounds,
                clips,
                tile_chunks,
                tile_records,
                bodies,
            }),
            false,
        ))
    }

    fn record_scene(
        &mut self,
        artifact: Arc<BakedScene>,
        reused: bool,
        old: Option<&Arc<BakedScene>>,
        previous: &SceneCache,
    ) -> Scene {
        let id = artifact.scene.id;
        for &texture in &artifact.textures {
            self.textures
                .entry(texture)
                .or_default()
                .insert(TextureUse::Scene(id));
        }
        for path in &artifact.sounds {
            self.sounds
                .entry(path.clone())
                .or_default()
                .scenes
                .insert(id);
        }
        for (key, plan) in &artifact.clips {
            self.cache.clips.insert(key.clone(), Arc::clone(plan));
            self.has_exposures |= plan.exposure_ticks != 0;
            let record = self.clips.entry(key.clone()).or_insert_with(|| ClipRecord {
                scene_ids: BTreeSet::new(),
                plan: plan.as_ref().clone(),
                reused: previous.clips.contains_key(key),
            });
            record.scene_ids.insert(id);
        }
        let mut tile_chunks = artifact.tile_records.clone();
        if reused {
            for chunk in &mut tile_chunks {
                chunk.reused = true;
            }
        }
        let (removed_tile_chunks, changed_solid_chunks, changed_collision_bodies) = if reused {
            (Vec::new(), BTreeSet::new(), BTreeSet::new())
        } else {
            let removed = old.map_or_else(Vec::new, |old| {
                let existing: BTreeSet<_> = tile_chunks.iter().map(|record| record.id).collect();
                old.tile_records
                    .iter()
                    .filter_map(|record| (!existing.contains(&record.id)).then_some(record.id))
                    .collect()
            });
            let solid = changed_keys(
                &solid_chunks(old.map_or(&[], |scene| &scene.tile_records)),
                &solid_chunks(&tile_chunks),
            );
            let bodies = changed_keys(
                old.map_or(&BTreeMap::new(), |scene| &scene.bodies),
                &artifact.bodies,
            );
            (removed, solid, bodies)
        };
        self.scenes.insert(
            id,
            SceneRecord {
                input_sha256: artifact.input_sha256.clone(),
                content_sha256: artifact.content_sha256.clone(),
                clip_keys: artifact.clips.keys().cloned().collect(),
                reused,
                sequences: artifact.scene.sequences.iter().map(|sequence| (sequence.id, SequenceRecord {
                    name: sequence.name.clone(),
                    cues: sequence.cues.len(),
                    last_tick: sequence.cues.last().map_or(0, |cue| cue.tick),
                    timing_constraints: sequence.timing_constraints.len(),
                })).collect(),
                tile_chunks,
                removed_tile_chunks,
                changed_solid_chunks,
                changed_collision_bodies,
            },
        );
        let scene = artifact.scene.clone();
        self.cache.scenes.insert(id, artifact);
        scene
    }

    fn plan_clips(
        scene: &Scene,
        previous: &SceneCache,
    ) -> Result<BTreeMap<String, Arc<ClipPlan>>, String> {
        let mut plans = BTreeMap::new();
        for clip in frame_clips(scene) {
            let key = hash_value(&("mir.frame-clip.v1", clip))?;
            let plan = plans
                .get(&key)
                .or_else(|| previous.clips.get(&key))
                .cloned()
                .unwrap_or_else(|| {
                    Arc::new(ClipPlan {
                        frame_count: clip.len(),
                        exposure_ticks: clip.exposure_ticks(),
                        textures: clip.textures().collect(),
                    })
                });
            plans.insert(key, plan);
        }
        Ok(plans)
    }
}

fn solid_chunks(records: &[ChunkRecord]) -> BTreeMap<ChunkId, &str> {
    records
        .iter()
        .filter_map(|record| Some((record.id, record.solid_geometry_sha256.as_deref()?)))
        .collect()
}

fn changed_keys<K: Copy + Ord, V: PartialEq>(
    previous: &BTreeMap<K, V>,
    next: &BTreeMap<K, V>,
) -> BTreeSet<K> {
    previous
        .iter()
        .filter_map(|(key, value)| (next.get(key) != Some(value)).then_some(*key))
        .chain(next.keys().filter(|key| !previous.contains_key(*key)).copied())
        .collect()
}

fn frame_clips(scene: &Scene) -> impl Iterator<Item = &FrameClip> {
    let states = scene
        .entities
        .iter()
        .filter_map(|e| e.animation_set.as_ref())
        .flat_map(|set| set.states.iter().map(|state| &state.clip));
    let sprites = scene
        .entities
        .iter()
        .filter_map(|e| e.visual.as_ref()?.animation.as_ref());
    states.chain(sprites).chain(scene.tile_clips.values())
}
