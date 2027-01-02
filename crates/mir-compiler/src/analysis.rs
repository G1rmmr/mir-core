//! Build-time reference and producer evidence shared by Play and export.
//! Reservations describe the current world layout, not a proof of bounded demand.
pub mod regions;
pub use mir_engine::spawn_analysis::{Demand, SpawnSource, check_repack};

use super::{Cancellation, Project};
use mir_engine::{Entity, authoring::Trigger, direction::Action, effects::GraphicsEffect};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

#[derive(Debug, Eq, PartialEq, Serialize)]
pub struct ProjectAnalysis {
    pub version: u32,
    pub input_sha256: String,
    /// Stable feature IDs mapped to authoring locations, including inactive scenes.
    pub features: BTreeMap<String, BTreeSet<String>>,
    pub demand: BTreeMap<String, Demand>,
    pub spawn_sources: BTreeSet<SpawnSource>,
    pub pools: mir_engine::scene_graph::PoolPlan,
    pub scene_rows: BTreeMap<Uuid, usize>,
    /// A dynamic writer may select any one of these, even without a static reference.
    pub dynamic_textures: BTreeSet<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub regions: Option<regions::RegionAnalysis>,
}

fn referenced_scene(command: mir_engine::gameplay::Command) -> Option<Uuid> {
    use mir_engine::gameplay::Command;
    match command {
        Command::EnterScene { scene, .. } | Command::UnloadScene { scene } => Some(scene),
        _ => None,
    }
}

fn effect_id(effect: GraphicsEffect) -> &'static str {
    match effect {
        GraphicsEffect::Bloom => "bloom",
        GraphicsEffect::Gi => "gi",
        GraphicsEffect::Ao => "ao",
        GraphicsEffect::Aa => "aa",
    }
}

impl ProjectAnalysis {
    /// Only use directly on the result returned by the current build.
    pub fn check_distribution(&self) -> Result<(), String> {
        mir_engine::spawn_analysis::check_distribution(&self.demand)
    }

    fn require(&mut self, feature: &str, location: &str) {
        self.features
            .entry(feature.into())
            .or_default()
            .insert(location.into());
    }

    fn entities(&mut self, project: &Project, scope: &str, entities: &[Entity]) {
        let mut textures = BTreeSet::new();
        for entity in entities {
            let at = format!("{scope}/entities/{}", entity.id);
            for (feature, enabled) in [
                ("ui", entity.ui.is_some()),
                (
                    "physics",
                    entity.body.is_some()
                        || entity.collider.is_some()
                        || entity.joint.is_some()
                        || entity.physics_field.is_some(),
                ),
                ("camera", entity.camera.is_some()),
                ("light", entity.light.is_some()),
                ("particles", entity.emitter.is_some()),
                ("audio", entity.sound.is_some()),
                (
                    "animation",
                    entity.animation_asset.is_some() || entity.animation_set.is_some(),
                ),
                ("visual", entity.visual.is_some()),
                (
                    "material",
                    entity.visual.as_ref().is_some_and(|v| {
                        v.material.is_some()
                            || v.material_asset.is_some()
                            || v.material_program.is_some()
                    }),
                ),
                (
                    "sprite_animation",
                    entity
                        .visual
                        .as_ref()
                        .is_some_and(|v| v.animation.is_some()),
                ),
                (
                    "sprite_region",
                    entity.visual.as_ref().is_some_and(|v| v.region.is_some()),
                ),
                ("sensor", entity.gameplay.sensor.is_some()),
                ("player_controller", entity.player_controller.is_some()),
                ("components", !entity.components.is_empty()),
            ] {
                if enabled {
                    self.require(feature, &at);
                }
            }
            if let Some(effect) = entity.ui.as_ref().and_then(|ui| ui.toggle_effect) {
                self.require(effect_id(effect), &format!("{at}/ui/toggle_effect"));
            }
            if let Some(path) = &entity.script {
                self.require(&format!("script/{path}"), &at);
            }
            mir_engine::package::visit_sound_paths(project, std::slice::from_ref(entity), |path| {
                self.require(&format!("sound/{path}"), &at);
            });
            mir_engine::collect_entity_textures(
                std::slice::from_ref(entity),
                project,
                &mut textures,
            );
            for id in &textures {
                self.require(&format!("texture/{id}"), &at);
            }
            textures.clear();
        }
    }
}

pub(super) fn collect(
    project: &Project,
    regions: Option<regions::RegionAnalysis>,
    imports: &BTreeMap<String, BTreeSet<String>>,
    input_sha256: String,
    cancellation: &Cancellation,
) -> Result<ProjectAnalysis, String> {
    let (spawn_sources, demand) = mir_engine::spawn_analysis::collect(project, imports);
    let mut result = ProjectAnalysis {
        version: 1,
        input_sha256,
        features: BTreeMap::new(),
        demand,
        spawn_sources,
        pools: mir_engine::scene_graph::PoolPlan::calculate(project)?,
        scene_rows: BTreeMap::new(),
        dynamic_textures: BTreeSet::new(),
        regions: None,
    };
    for scene in project.scenes() {
        cancellation.checkpoint()?;
        let scope = format!("scenes/{}", scene.id);
        result
            .scene_rows
            .insert(scene.id, result.pools.scenes[&scene.id].world_rows());
        result.entities(project, &scope, &scene.entities);
        for effect in [
            GraphicsEffect::Bloom,
            GraphicsEffect::Gi,
            GraphicsEffect::Ao,
            GraphicsEffect::Aa,
        ] {
            if effect.enabled(scene.graphics) {
                result.require(effect_id(effect), &format!("{scope}/graphics"));
            }
        }
        if !scene.tiles.is_empty() {
            result.require("tilemap", &scope);
        }
        if !scene.post_process.is_empty() {
            result.require("post_process", &scope);
        }
        scene.visit_event_assets(project, |kind, value| {
            let feature = match kind {
                mir_engine::AssetKind::Texture => "texture",
                mir_engine::AssetKind::Sound => "sound",
            };
            result.require(&format!("{feature}/{value}"), &format!("{scope}/events"));
        });
        for (base, clip) in &scene.tile_clips {
            let at = format!("{scope}/tile_clips/{base}");
            for id in std::iter::once(*base).chain(clip.textures()) {
                result.require(&format!("texture/{id}"), &at);
            }
        }
        if !scene.tile_animations.is_empty() {
            let at = format!("{scope}/tile_animations");
            for id in scene.tile_animations.textures() {
                result.require(&format!("texture/{id}"), &at);
            }
        }
        for tile in &scene.tiles {
            if let Some(id) = tile.texture {
                result.require(
                    &format!("texture/{id}"),
                    &format!(
                        "{scope}/tiles/{:?}/{}/{}",
                        tile.layer, tile.cell[0], tile.cell[1]
                    ),
                );
            }
        }
        for graph in &scene.logic_graphs {
            let at = format!("{scope}/logic_graphs/{}", graph.id);
            result.require("logic_graph", &at);
            for node in &graph.nodes {
                if let mir_engine::logic_graph::Operation::Command { command } = node.operation
                    && let Some(id) = referenced_scene(command)
                {
                    result.require(&format!("scene/{id}"), &format!("{at}/nodes/{}", node.id));
                }
            }
        }
        for sequence in &scene.sequences {
            let at = format!("{scope}/sequences/{}", sequence.id);
            result.require("sequence", &at);
            for cue in &sequence.cues {
                if let Action::Effect { effect, .. } = cue.action {
                    result.require(effect_id(effect), &format!("{at}/cues/{}", cue.id));
                } else if let Action::Gameplay { command } = cue.action
                    && let Some(id) = referenced_scene(command)
                {
                    result.require(&format!("scene/{id}"), &format!("{at}/cues/{}", cue.id));
                }
            }
        }
    }
    if let Some(start) = project.flow.start {
        result.require(&format!("scene/{start}"), "flow/start");
    }
    if let Some(loading) = project.flow.start_loading {
        result.require(&format!("scene/{loading}"), "flow/start_loading");
    }
    for set in &project.flow.additive {
        let at = format!("flow/additive/{}", set.base);
        result.require(&format!("scene/{}", set.base), &at);
        for scene in &set.scenes {
            result.require(&format!("scene/{scene}"), &at);
        }
    }
    for link in &project.flow.links {
        let at = match link.trigger {
            Trigger::Button(id) => format!("scenes/{}/entities/{id}/ui", link.from),
            Trigger::Goal => format!("scenes/{}/goal", link.from),
        };
        result.require(&format!("scene/{}", link.from), &at);
        result.require(&format!("scene/{}", link.to), &at);
        if let Some(id) = link.loading {
            result.require(&format!("scene/{id}"), &at);
        }
    }
    for prefab in project.prefabs.values().filter(|p| p.spawnable()) {
        result.entities(project, &format!("prefabs/{}", prefab.id), &prefab.entities);
    }
    for (size, id) in &project.settings.game_icons {
        result.require(
            &format!("texture/{id}"),
            &format!("settings/game_icons/{size}"),
        );
    }
    for path in &project.settings.ui_fonts {
        result.require("ui_font", path);
    }
    for path in project.scripts.keys() {
        result.require("script", path);
    }
    for system in &project.systems {
        result.require(
            &format!("script/{}", system.script),
            &format!("systems/{}", system.name),
        );
    }
    for (path, names) in imports {
        for operation in names {
            result.require(&format!("host/{operation}"), path);
            if operation == "set_field_texture" && result.dynamic_textures.is_empty() {
                result.dynamic_textures.extend(project.textures.keys().copied());
            }
        }
    }
    if let Some(world) = &regions {
        for (feature, locations) in &world.features {
            for location in locations {
                result.require(feature, location);
            }
        }
    }
    result.regions = regions;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mir_engine::{ComponentDefinition, Prefab, SystemDefinition, scene_graph::PoolPlan};

    #[test]
    fn shared_definitions_and_distinct_slot_phases() {
        let mut project = Project::new("Pools".into(), "empty").unwrap();
        project.scene.entities.clear();
        project.components.insert(
            "Health".into(),
            ComponentDefinition {
                fields: BTreeMap::new(),
            },
        );
        project.systems.push(SystemDefinition {
            name: "Damage".into(),
            script: "damage.rs".into(),
            query: vec!["Health".into()],
            enabled: true,
            while_paused: false,
        });
        for _ in 0..100 {
            let mut entity = Entity::empty("Unit", [0.; 3]);
            entity.components.insert("Health".into(), BTreeMap::new());
            project.scene.entities.push(entity);
        }
        project.scene.entities[0].gameplay.persist = true;
        let mut away = project.scene.clone();
        away.id = Uuid::from_u128(42);
        away.entities.clear();
        project.flow.scenes.push(away);
        let root = Entity::empty("Root", [0.; 3]);
        let mut child = Entity::empty("Child", [0.; 3]);
        child.parent = Some(root.id);
        let id = Uuid::from_u128(7);
        project.prefabs.insert(
            id,
            Prefab {
                id,
                name: "Pair".into(),
                max_instances: 3,
                entities: vec![root, child],
            },
        );
        let pools = PoolPlan::calculate(&project).unwrap();
        assert_eq!(
            (
                pools.component_definitions,
                pools.peak_component_attachments
            ),
            (1, 100)
        );
        assert_eq!(
            (pools.system_definitions, pools.system_instances_per_world),
            (1, 1)
        );
        assert_eq!(pools.peak_entity_slots, 106);
        let other = &pools.scenes[&Uuid::from_u128(42)];
        assert_eq!(other.component_attachments["Health"], 1);
        assert_eq!(
            (
                other.persistent_rows,
                other.prefab_rows[&id],
                other.entity_slots()
            ),
            (1, 6, 7)
        );
        let mut world: serde_json::Value =
            serde_json::from_slice(include_bytes!("../../../docs/world-overlap.json")).unwrap();
        world["entities"]["new"] = serde_json::json!({"features":[],"pool":"effects"});
        world["entities"]["old"] = serde_json::json!({"features":[],"pool":"effects"});
        world["ticks"][0]["reserved"] = serde_json::json!(["new", "old"]);
        world["ticks"][0]["returning"] = serde_json::json!(["old"]);
        let regions = regions::from_json(&serde_json::to_vec(&world).unwrap()).unwrap();
        let first = &regions.occupancy[0];
        assert_eq!(
            (
                first.reserved,
                first.active,
                first.returning,
                first.resident_regions
            ),
            (1, 1, 1, 2)
        );
        assert_eq!(
            (regions.peak_entities, regions.pool_peaks["effects"]),
            (3, 2)
        );
    }
}
