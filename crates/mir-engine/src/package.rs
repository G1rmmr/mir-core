//! Portable Windows game packages: a native player followed by a bounded project payload.
//!
//! The footer checksum detects damaged copies; it is not a signature or trust boundary.
use crate::{Project, effects::GraphicsEffect};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom};
use uuid::Uuid;

pub mod atlas;
mod pe_certificate;
mod tile_archive;

pub use atlas::TextureAtlas;
pub(crate) use tile_archive::TileArchive;

/// Maximum size in bytes of the serialized project JSON in a package (8 MiB).
pub const MAX_PROJECT_BYTES: usize = 8 * 1024 * 1024;
/// Maximum size in bytes of a whole game package payload (64 MiB).
pub const MAX_PACKAGE_BYTES: usize = 64 * 1024 * 1024;
/// Maximum total size in bytes of the PNG files packaged in a game (32 MiB), measured as encoded PNG data.
pub const MAX_PACKAGED_TEXTURE_BYTES: usize = 32 * 1024 * 1024;
/// Compatibility marker, not a signature or authenticity check.
pub const NATIVE_BUNDLE_CAPABILITY: &str =
    concat!("MIR_NATIVE_BUNDLE_1_", env!("CARGO_PKG_VERSION"));
/// Marker in a player built without post-processing; such a player rejects authored post effects, Bloom and FXAA.
pub const PLAYER_WITHOUT_POST_FILTERS: &str = "MIR_PLAYER_WITHOUT_POST_FILTERS_1";
/// Marker for per-camera exposure, gain, blur and the script command that changes them.
pub const PLAYER_CAMERA_EFFECTS: &str = "MIR_PLAYER_CAMERA_EFFECTS_1";
/// Marker in a player built without audio; such a player rejects scenes with sound sources.
pub const PLAYER_WITHOUT_NATIVE_AUDIO: &str = "MIR_PLAYER_WITHOUT_NATIVE_AUDIO_1";

/// Versioned build-time projection of authoring data into a runtime project.
///
/// Legacy is the default to preserve deployed package identities and save locations.
/// CanonicalV1 removes only the three layout fields explicitly covered by this policy.
/// In CanonicalV1 a positions-only flow is an empty (single-scene) flow.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeLayout {
    /// Preserve legacy package identity, authoring layout and save locations.
    #[default]
    Legacy,
    /// Remove editor-only layout from the validated runtime copy before baking.
    CanonicalV1,
}

impl RuntimeLayout {
    /// Validate the original authoring data before stripping anything. Never mutate it.
    pub fn project(self, source: &Project) -> Result<Project, String> {
        source.validate()?;
        let mut project = source.clone();
        if self == Self::CanonicalV1 {
            project.flow.positions.clear();
            project.settings.editor_grid_2d = None;
            clear_scene_layout(&mut project.scene);
            for scene in &mut project.flow.scenes {
                clear_scene_layout(scene);
            }
            project.validate()?;
        }
        Ok(project)
    }
}

pub(crate) fn clear_scene_layout(scene: &mut crate::Scene) {
    for node in scene.logic_graphs.iter_mut().flat_map(|graph| &mut graph.nodes) {
        node.position = [0, 0];
    }
}

/// Visit the sound paths a scene or a spawnable prefab needs in a package.
/// Custom component fields and built-in sound components share the same file budget.
pub fn visit_sound_paths<'a>(
    project: &Project,
    entities: &'a [crate::Entity],
    mut visit: impl FnMut(&'a str),
) {
    for entity in entities {
        if let Some(path) = entity.sound.as_ref().and_then(|sound| sound.source.as_deref()) {
            visit(path);
        }
        crate::component_asset_references(entity, &project.components, &mut |kind, path| {
            if kind == crate::AssetKind::Sound {
                visit(path);
            }
        });
    }
}

/// Visits the sound paths a scene needs, including assets sent in authored event payloads.
pub fn visit_scene_sound_paths<'a>(project: &Project, scene: &'a crate::Scene, mut visit: impl FnMut(&'a str)) {
    visit_sound_paths(project, &scene.entities, &mut visit);
    scene.visit_event_assets(project, |kind, path| {
        if kind == crate::AssetKind::Sound {
            visit(path);
        }
    });
}

enum EffectOwner<'a> {
    Scene(&'a crate::Scene),
    Prefab(&'a crate::Prefab),
    Script(&'a str),
}

impl std::fmt::Display for EffectOwner<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Scene(scene) => write!(f, "Scene '{}'", scene.name),
            Self::Prefab(prefab) => write!(f, "Prefab '{}'", prefab.name),
            Self::Script(path) => write!(f, "Script '{path}'"),
        }
    }
}

/// Where the first requirement for a post-processing player comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PostFxSource {
    /// A scene that uses an effect or can enable it during play.
    Scene {
        /// Stable identifier of the scene.
        id: Uuid,
        /// Scene name at the time the requirement was detected.
        name: String,
    },
    /// A spawnable prefab whose entities can activate an effect.
    Prefab {
        /// Stable identifier of the prefab.
        id: Uuid,
        /// Prefab name at the time the requirement was detected.
        name: String,
    },
    /// A compiled script that imports a camera effect function.
    Script {
        /// Project script path associated with the import.
        path: String,
    },
}

impl PostFxSource {
    /// Includes effects that start disabled but can be enabled by a cue or button.
    /// For script imports, use the compiled project.
    pub fn first(project: &Project) -> Option<Self> {
        post_fx_requirement(project).map(|(source, _)| match source {
            EffectOwner::Scene(scene) => Self::Scene { id: scene.id, name: scene.name.clone() },
            EffectOwner::Prefab(prefab) => Self::Prefab { id: prefab.id, name: prefab.name.clone() },
            EffectOwner::Script(path) => Self::Script { path: path.to_owned() },
        })
    }
}

/// Find the first authored scene, spawnable prefab or compiled script requiring camera effects.
fn camera_effects_source(project: &Project) -> Option<EffectOwner<'_>> {
    let active = |entities: &[crate::Entity]| entities.iter().any(|entity| {
        entity.camera.is_some_and(|camera| !camera.effects.is_neutral())
    });
    if let Some(scene) = project.scenes().find(|scene| active(&scene.entities)) {
        return Some(EffectOwner::Scene(scene));
    }
    if let Some(prefab) = project.prefabs.values().find(|prefab| prefab.spawnable() && active(&prefab.entities)) {
        return Some(EffectOwner::Prefab(prefab));
    }
    for (path, encoded) in &project.rust_modules {
        if !STANDARD.decode(encoded).is_ok_and(|bytes| crate::script_vm::requires_camera_effects_host(&bytes)) {
            continue;
        }
        let attached = |entity: &crate::Entity| entity.script.as_ref() == Some(path);
        if let Some(prefab) = project.prefabs.values().find(|prefab| {
            prefab.spawnable() && prefab.entities.iter().any(attached)
        }) {
            return Some(EffectOwner::Prefab(prefab));
        }
        if project.scenes().flat_map(|scene| &scene.entities).any(attached)
            || project.systems.iter().any(|system| system.enabled && &system.script == path)
        {
            return Some(EffectOwner::Script(path));
        }
    }
    None
}

fn entities_toggle_effect(entities: &[crate::Entity], effect: GraphicsEffect) -> bool {
    entities.iter().any(|entity| entity.ui.as_ref().is_some_and(|ui| ui.toggle_effect == Some(effect)))
}

fn scene_enables_effect(scene: &crate::Scene, effect: GraphicsEffect) -> bool {
    let mut graphics = scene.graphics;
    *effect.switch(&mut graphics)
        || scene.sequences.iter().flat_map(|sequence| &sequence.cues).any(|cue| {
            matches!(cue.action, crate::direction::Action::Effect { effect: action, enabled: true } if action == effect)
        })
        || entities_toggle_effect(&scene.entities, effect)
}

fn toggleable_effect_source(project: &Project, effect: GraphicsEffect) -> Option<EffectOwner<'_>> {
    project.scenes().find(|scene| scene_enables_effect(scene, effect)).map(EffectOwner::Scene)
        .or_else(|| project.prefabs.values()
            .find(|prefab| prefab.spawnable() && entities_toggle_effect(&prefab.entities, effect))
            .map(EffectOwner::Prefab))
}

#[cfg(feature = "render")]
pub(crate) fn any_toggleable_graphics_effect(project: &Project, effect: GraphicsEffect) -> bool {
    toggleable_effect_source(project, effect).is_some()
}

fn post_fx_requirement(project: &Project) -> Option<(EffectOwner<'_>, &'static str)> {
    if let Some(source) = camera_effects_source(project) {
        return Some((source, "camera effects"));
    }
    if let Some(scene) = project.scenes().find(|scene| !scene.post_process.is_empty()) {
        return Some((EffectOwner::Scene(scene), "authored post-processing"));
    }
    [GraphicsEffect::Bloom, GraphicsEffect::Aa]
        .into_iter()
        .find_map(|effect| toggleable_effect_source(project, effect))
        .map(|source| (source, "Bloom or FXAA"))
}

/// Whether the project needs camera effect pipelines before its first frame.
#[cfg(all(feature = "render", feature = "post-fx"))]
pub(crate) fn uses_camera_effects(project: &Project) -> bool {
    camera_effects_source(project).is_some()
}

/// Both native export and the player check the same feature requirements.
#[derive(Clone, Copy)]
pub struct PlayerProfile {
    /// Whether the player renders post-processing, Bloom and FXAA.
    pub post_filters: bool,
    /// Whether the player plays sound.
    pub native_audio: bool,
}

impl PlayerProfile {
    /// Checks that every scene of `project` uses only features this player supports, naming the first offending scene in the error.
    pub fn check(self, project: &Project) -> Result<(), String> {
        if !self.post_filters && let Some((source, requirement)) = post_fx_requirement(project) {
            return Err(format!("{source} requires {requirement}. Use a player with post-fx enabled."));
        }
        if !self.native_audio {
            let plays_sound = |entities: &[crate::Entity]| {
                entities.iter().any(|e| e.sound.as_ref().is_some_and(|s| s.source.is_some()))
            };
            if let Some(scene) = project.scenes().find(|s| plays_sound(&s.entities)) {
                return Err(format!(
                    "Scene '{}' requires sound playback. Use a player with audio enabled.",
                    scene.name
                ));
            }
            if let Some(prefab) = project.prefabs.values().find(|p| p.spawnable() && plays_sound(&p.entities)) {
                return Err(format!(
                    "Prefab '{}' requires sound playback. Use a player with audio enabled.",
                    prefab.name
                ));
            }
        }
        Ok(())
    }
}
/// Player marker for live settings panels: UI settings buttons and panel UI elements.
pub const PLAYER_SETTINGS_PANEL: &str = "MIR_LIVE_SETTINGS_PANEL_3";
/// Player marker for animation sets, audio volumes and pinned UI gears.
pub const PLAYER_ANIMATION_VOLUMES: &str = "MIR_ANIMATION_SETS_AUDIO_VOLUMES_1";
/// Player marker for scene flow graphs and authored 2D components such as tile clips, animated or material visuals, and positional sound.
pub const PLAYER_AUTHORING: &str = "MIR_SCENE_AUTHORING_1";
/// Player marker for tile definitions and independent per-frame clips.
pub const PLAYER_INDEPENDENT_TILE_CLIPS: &str = "MIR_PLAYER_INDEPENDENT_TILE_CLIPS_1";
/// Player marker for fixed-tick, dedicated two-dimensional particle pools.
pub const PLAYER_PARTICLE_POOLS: &str = "MIR_PLAYER_PARTICLE_POOLS_1";
/// Player marker for platformer motion clips, dash effects and horizontally mirrored sprites.
pub const PLAYER_MOTION: &str = "MIR_PLATFORMER_MOTION_4";
/// Player marker for indirect-light (bounce albedo) materials.
pub const PLAYER_BOUNCE_MATERIAL: &str = "MIR_BOUNCE_ALBEDO_1";
/// Player marker for Camera2D entities.
pub const PLAYER_ENTITY_CAMERA: &str = "MIR_PLAYER_ENTITY_CAMERA_1";
/// Player marker for advanced orthographic camera framing.
pub const PLAYER_CAMERA_FRAMING: &str = "MIR_PLAYER_CAMERA_FRAMING_1";
/// Player marker for live camera viewport textures used by sprites and HUD panels.
pub const PLAYER_VIEWPORT_TEXTURE: &str = "MIR_PLAYER_VIEWPORT_TEXTURE_1";
/// Player marker for the scene follow camera and parallax layers.
pub const PLAYER_FOLLOW_CAMERA: &str = "MIR_PLAYER_CAMERA_PARALLAX_1";
/// Player marker for directional (beam) lights, unlit visuals and monochrome materials.
pub const PLAYER_SPOTLIGHT: &str = "MIR_SPOTLIGHT_MATERIALS_1";
/// Player marker for 2D lighting, physics fields and UI effect toggles.
pub const PLAYER_LIGHT_FIELDS: &str = "MIR_LIGHT_FIELDS_1";
/// Player marker for water optics and light-source bloom.
pub const PLAYER_WATER_OPTICS_BLOOM: &str = "MIR_WATER_OPTICS_LIGHT_BLOOM_1";
/// Player marker for jumping out of water physics fields.
pub const PLAYER_WATER_JUMP: &str = "MIR_FIELD_WATER_JUMP_1";
/// Player marker for package version 4, which may pack textures into atlas pages. Every
/// package this build exports needs it.
pub const PLAYER_PACKAGE_V4: &str = "MIR_PACKAGE_V4_1";
/// Player marker for non-default game localization settings.
pub const PLAYER_LOCALIZATION: &str = "MIR_PLAYER_LOCALIZATION_1";
/// Player marker for compiled Rust script modules.
pub const PLAYER_RUST_SCRIPTS: &str = "MIR_RUST_SCRIPT_ABI_1";
/// Player marker for the `mir_v2` input-frame script imports.
pub const PLAYER_SCRIPT_INPUT: &str = "MIR_SCRIPT_INPUT_1";
/// Player marker for script-requested local controller output.
pub const PLAYER_SCRIPT_RUMBLE: &str = "MIR_SCRIPT_RUMBLE_1";
/// Player marker for custom named input actions beyond the legacy binding layout.
pub const PLAYER_NAMED_INPUT: &str = "MIR_PLAYER_NAMED_INPUT_1";
/// Player marker for bindings with more than two sources per action or keys beyond the
/// first-release key set.
pub const PLAYER_INPUT_SOURCES: &str = "MIR_PLAYER_INPUT_SOURCES_1";
/// Player marker for gamepad and mouse binding sources and action deadzones.
pub const PLAYER_PAD_MOUSE_INPUT: &str = "MIR_PLAYER_INPUT_SOURCES_2";
/// Player supports normalized touch-zone bindings.
pub const PLAYER_TOUCH_INPUT: &str = "MIR_PLAYER_INPUT_SOURCES_3";
/// Player supports per-controller local gamepad slots and slot-aware recorded taps.
pub const PLAYER_LOCAL_PAD_SLOTS: &str = "MIR_PLAYER_LOCAL_PAD_SLOTS_1";
/// Player marker for project capacities above 4096 entities, 64 components or 64 systems.
pub const PLAYER_SIZED_CAPACITY: &str = "MIR_PLAYER_SIZED_CAPACITY_1";
/// The player understands the optional deployment pool plan.
pub const PLAYER_POOL_PLAN: &str = "MIR_PLAYER_POOL_PLAN_1";

/// Both halves of the web runtime must advertise the new package field.
#[cfg(not(target_arch = "wasm32"))]
pub fn web_player_reads_pool_plan(wasm: &[u8], javascript: &[u8]) -> bool {
    web_profile(wasm, javascript, PLAYER_POOL_PLAN, "pool_plan_profile")
}

/// Player marker for PNG game icons.
pub const PLAYER_GAME_ICON_SLOTS: &str = "MIR_PLAYER_GAME_ICON_SLOTS_1";
/// Player marker for sprite-derived tile grids on layers.
pub const PLAYER_SPRITE_GRID: &str = "MIR_SPRITE_GRID_1";
/// Player marker for entity draw layers and layer stack depth.
pub const PLAYER_DRAW_LAYERS: &str = "MIR_PLAYER_DRAW_LAYERS_1";
/// Player marker for tile maps, custom input bindings and 2D effects such as dash, lights, glow, water and film grain.
pub const PLAYER_MAP_FX_CAPABILITY: &str = "MIR_MAP_FX_INPUT_2";
/// Player marker for pressure plates and linked doors.
pub const PLAYER_PRESSURE_PLATES: &str = "MIR_PLAYER_PRESSURE_PLATES_1";
/// Player marker for independent goal rules and platformer movement without a legacy goal.
pub const PLAYER_GOAL_RULE: &str = "MIR_PLAYER_GOAL_RULE_1";
/// Player marker for platformer player controllers.
pub const PLAYER_PLATFORMER_CAPABILITY: &str = "MIR_PLAYER_PLATFORMER_1";
/// Player marker for Sound2D components.
pub const PLAYER_SOUND_CAPABILITY: &str = "MIR_PLAYER_SOUND2D_1";
/// Player marker for UI elements and entity groups.
pub const PLAYER_UI_GROUP_CAPABILITY: &str = "MIR_PLAYER_UI_GROUP_1";
/// Player marker for per-frame exposure timing and pivots in animations.
pub const PLAYER_EXPOSURE_TIMING: &str = "MIR_PLAYER_EXPOSURES_1";
/// Player marker for exposure trim and sockets.
pub const PLAYER_EXPOSURE_GEOMETRY: &str = "MIR_PLAYER_EXPOSURE_GEOMETRY_1";
/// Player understands fieldless exposure entry events.
pub const PLAYER_EXPOSURE_EVENTS: &str = "MIR_PLAYER_EXPOSURE_EVENTS_1";
/// Player marker for custom sprite material programs.
pub const PLAYER_MATERIAL_PROGRAMS: &str = "MIR_PLAYER_MATERIAL_PROGRAMS_1";
/// Player marker for door sequences.
pub const PLAYER_DOOR_SEQUENCES: &str = "MIR_PLAYER_DOOR_SEQUENCES_1";
/// Player marker for scene director sequences.
pub const PLAYER_DIRECTOR_SEQUENCES: &str = "MIR_PLAYER_DIRECTOR_SEQUENCES_1";
/// Player capability for sending user events from scene rules and logic graphs.
pub const PLAYER_AUTHORED_EVENTS: &str = "MIR_PLAYER_AUTHORED_EVENTS_1";
/// Player capability for scene content and authored targets that span scene worlds.
pub const PLAYER_SCENE_WORLD_TARGETS: &str = "MIR_PLAYER_SCENE_WORLD_TARGETS_1";
/// Player capability for list payloads and the corresponding script imports.
pub const PLAYER_USER_EVENT_LISTS: &str = "MIR_PLAYER_USER_EVENT_LISTS_1";
/// Player capability for former event names resolved by script lookups.
pub const PLAYER_USER_EVENT_ALIASES: &str = "MIR_PLAYER_USER_EVENT_ALIASES_1";
/// Player capability for scripts accessing structured fields of other entities.
pub const PLAYER_STRUCTURED_COMPONENT_FIELDS: &str = "MIR_PLAYER_STRUCTURED_COMPONENT_FIELDS_1";
/// Player marker for gameplay rules and progress, including Rust scripts that import the gameplay host.
pub const PLAYER_GAMEPLAY_RULES: &str = "MIR_PLAYER_GAMEPLAY_RULES_1";
/// Native player marker for versioned progress slots.
pub const PLAYER_SAVE_SLOTS: &str = "MIR_PLAYER_SAVE_SLOTS_1";
/// Player capability for project-owned UI fonts.
pub const PLAYER_UI_FONTS: &str = "MIR_PLAYER_UI_FONTS_1";
/// Player marker for baked linear MSDF font pages and optional label outlines.
pub const PLAYER_UI_MSDF: &str = "MIR_PLAYER_UI_MSDF_1";
/// Native player capability for focusable UI text fields.
pub const PLAYER_TEXT_FIELDS: &str = "MIR_PLAYER_TEXT_FIELDS_1";
/// Player marker for structured state tables, logic graphs and runtime compositions, including Rust scripts that import game state.
pub const PLAYER_LOGIC_GRAPHS: &str = "MIR_PLAYER_LOGIC_GRAPHS_1";
/// Player marker for authored post effects, audio mix strips, WGSL materials, parameter maps and NPC guards.
pub const PLAYER_PRODUCTION_2D: &str = "MIR_PLAYER_PRODUCTION_2D_1";
/// Native player marker for configurable light budgets and extended sprite materials.
pub const PLAYER_EXTENDED_MATERIALS: &str = "MIR_PLAYER_EXTENDED_MATERIALS_1";
/// Player marker for authored normal strength, relief maps and emitter height.
pub const PLAYER_PBR_RELIEF: &str = "MIR_PLAYER_PBR_RELIEF_1";
/// Player marker for per-component instance limits.
pub const PLAYER_COMPONENT_INSTANCE_LIMITS: &str = "MIR_PLAYER_COMPONENT_INSTANCE_LIMITS_1";
/// Player marker for scenes that simulate props with Rapier.
pub const PLAYER_RAPIER_PROPS: &str = "MIR_PLAYER_RAPIER_PROPS_1";
/// Player capability marker for projects that run physics v2 (one Rapier world for every
/// body, kinematic character controllers).
pub const PLAYER_PHYSICS_V2: &str = "MIR_PHYSICS_V2_1";
/// Player support for custom gravity, body dynamics, joints and force/impulse imports.
pub const PLAYER_PHYSICS_DYNAMICS: &str = "MIR_PHYSICS_DYNAMICS_1";
/// Player support for shape-aware sensors, goals, queries and contact details.
pub const PLAYER_PHYSICS_QUERIES: &str = "MIR_PHYSICS_QUERIES_1";
/// Supports the bounded mir_v2 overlap_shape_into import.
pub const PLAYER_MULTI_OVERLAP: &str = "MIR_MULTI_OVERLAP_1";
/// Player capability for the pathless kinematic placement script import.
pub const PLAYER_PHYSICS_TELEPORT: &str = "MIR_PHYSICS_TELEPORT_1";
/// Player marker for latched pressure plates and pushable props.
pub const PLAYER_INTERACTIVE_PROPS: &str = "MIR_PLAYER_INTERACTIVE_PROPS_1";
/// Player marker for smooth (filtered) sprite sampling.
pub const PLAYER_SMOOTH_SPRITES: &str = "MIR_PLAYER_SMOOTH_SPRITES_1";
/// Player marker for protected frame intent on animation exposures.
pub const PLAYER_FRAME_INTENT: &str = "MIR_PLAYER_FRAME_INTENT_1";
/// Player marker for NPC follow navigation.
pub const PLAYER_NPC_NAVIGATION: &str = "MIR_PLAYER_NPC_NAVIGATION_1";
/// Player marker for packages with embedded PNG textures.
pub const PLAYER_TEXTURE_CAPABILITY: &str = "MIR_PLAYER_PACKAGE_V2_PNG";
/// Player marker for sprite sheets and subrectangles on sprites and tiles.
pub const PLAYER_TEXTURE_REGIONS: &str = "MIR_TEXTURE_REGIONS_1";
/// Player marker for the R5 sprite drawing fields: vertical mirroring, pivots, order
/// in layer, Y-sorted layers, blend modes, nine slices and repeats.
/// The version moves with each field added, so a player built before it is refused.
pub const PLAYER_SPRITE_STYLES: &str = "MIR_SPRITE_STYLES_2";
/// Player marker for line, polyline, polygon and circle visuals.
pub const PLAYER_PLANAR_SHAPES: &str = "MIR_PLANAR_SHAPES_1";
/// Player marker for bounded Bézier fills and strokes.
pub const PLAYER_VECTOR_PATHS: &str = "MIR_VECTOR_PATHS_1";

fn uses_vector_paths(project: &Project) -> bool {
    any_visual(project, |v| matches!(v.shape, crate::Shape::VectorPath { .. }))
}
/// Browser player marker for package atlas pages. Native players read them with
/// [`PLAYER_PACKAGE_V4`].
pub const PLAYER_TEXTURE_ATLAS: &str = "MIR_TEXTURE_ATLAS_1";
/// Player marker for disk-backed tile archives that load PNGs on demand.
pub const PLAYER_TILE_ARCHIVE: &str = "MIR_PLAYER_TILE_ARCHIVE_1";
/// Native players that reserve GPU slots and stream verified RGBA planes.
pub const PLAYER_TILE_PLANES: &str = "MIR_PLAYER_TILE_PLANES_2";
/// Player marker for extended rigidbody properties and player controllers.
pub const PLAYER_RIGIDBODY_CAPABILITY: &str = "MIR_PLAYER_RIGIDBODY2D_1";
/// Game package format version this build writes. Older versions are upgraded when read
/// (see [`crate::migrate::PACKAGE`]); version 1 is plain project JSON.
pub const PACKAGE_VERSION: u32 = 4;
const MAGIC: &[u8; 16] = b"MIR_GAME_V1\0\0\0\0\0";
const MAGIC_V2: &[u8; 16] = b"MIR_GAME_V2\0\0\0\0\0";
const FOOTER_BYTES: u64 = 32;

/// A playable game: a project with baked animations plus its encoded texture and sound data.
///
/// Deserializing a package first upgrades it from its `package_version` with
/// [`crate::migrate::PACKAGE`]; the embedded project upgrades its own schema.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(remote = "Self", deny_unknown_fields)]
pub struct GamePackage {
    package_version: u32,
    /// Older packages derive the same sizes from their project at load time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pool_plan: Option<crate::scene_graph::PoolPlan>,
    /// Project with animation assets baked into its scenes.
    pub project: Project,
    /// Base64 encoded PNGs, only in distribution packages, never editor history.
    pub textures: BTreeMap<Uuid, String>,
    /// Base64 encoded sound files keyed by the source path that entities reference; empty by default.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sounds: BTreeMap<String, String>,
    /// Base64 font bytes indexed by their project-relative asset paths.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub ui_fonts: BTreeMap<String, String>,
    /// Build-time linear glyph pages, in project font order. Legacy packages omit them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ui_msdf: Vec<Option<crate::ui_msdf::Atlas>>,
    /// Atlas pages holding the textures that are neither inline PNGs nor archived.
    #[serde(default, skip_serializing_if = "TextureAtlas::is_empty")]
    pub atlas: TextureAtlas,
    #[serde(skip)]
    archive: Option<TileArchive>,
}

impl Serialize for GamePackage {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        GamePackage::serialize(self, serializer)
    }
}

impl<'de> Deserialize<'de> for GamePackage {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let mut value = crate::migrate::read_document(deserializer)?;
        crate::migrate::upgrade(&mut value, &crate::migrate::PACKAGE).map_err(D::Error::custom)?;
        GamePackage::deserialize(value).map_err(D::Error::custom)
    }
}

impl GamePackage {
    /// Package format version; validation accepts only [`PACKAGE_VERSION`].
    pub fn package_version(&self) -> u32 {
        self.package_version
    }

    /// Bakes the project's animation assets into every scene, drops the assets and starts an empty package.
    ///
    /// Placed prefab instances lose their editor links, and prefabs that cannot spawn at
    /// runtime are left out.
    pub fn new(mut project: Project) -> Self {
        project.strip_prefabs_for_package();
        project.scene.bake_animations(&project.animation_assets);
        for scene in &mut project.flow.scenes {
            scene.bake_animations(&project.animation_assets);
        }
        project.animation_assets.clear();
        Self::with_baked_project(project)
    }

    /// Validated direct packaging using an explicit runtime layout policy.
    pub fn new_with_runtime_layout(project: &Project, layout: RuntimeLayout) -> Result<Self, String> {
        let package = Self::new(layout.project(project)?);
        package.project.validate()?;
        Ok(package)
    }

    /// Validated assembly from baked data using an explicit runtime layout policy.
    pub fn from_baked_project_with_runtime_layout(
        project: &Project,
        layout: RuntimeLayout,
    ) -> Result<Self, String> {
        Self::from_baked_project(layout.project(project)?)
    }

    /// Start package assembly from scenes already baked by the project compiler.
    pub fn from_baked_project(project: Project) -> Result<Self, String> {
        if !project.animation_assets.is_empty()
            || project
                .scenes()
                .flat_map(|scene| &scene.entities)
                .chain(project.prefabs.values().flat_map(|prefab| &prefab.entities))
                .any(|entity| entity.animation_asset.is_some())
        {
            return Err("Game package contains unbaked animation assets".into());
        }
        if project.prefabs.values().any(|prefab| !prefab.spawnable())
            || project
                .scenes()
                .flat_map(|scene| &scene.entities)
                .chain(project.prefabs.values().flat_map(|prefab| &prefab.entities))
                .any(|entity| entity.prefab.is_some())
        {
            return Err("Game package contains editor-only prefab data".into());
        }
        Ok(Self::with_baked_project(project))
    }

    fn with_baked_project(project: Project) -> Self {
        Self {
            package_version: PACKAGE_VERSION,
            pool_plan: None,
            project,
            textures: BTreeMap::new(),
            sounds: BTreeMap::new(),
            ui_fonts: BTreeMap::new(),
            ui_msdf: Vec::new(),
            atlas: TextureAtlas::default(),
            archive: None,
        }
    }
    /// Returns the PNG bytes of texture `id`, reading archived textures from disk and verifying them against the project metadata.
    pub fn texture_bytes(&self, id: Uuid) -> Result<Vec<u8>, String> {
        if let Some(png) = self.textures.get(&id) {
            return Self::decode_texture_bytes(png);
        }
        if self.atlas.placements.contains_key(&id) {
            return Err(format!("Texture {id} is packed in an atlas page"));
        }
        let bytes = self
            .archived_texture(id)
            .ok_or("Missing texture data")?
            .read(id)?;
        self.project
            .textures
            .get(&id)
            .ok_or("Missing texture metadata")?
            .verify_png_bytes(&bytes)?;
        Ok(bytes)
    }

    /// Decodes texture `id` to RGBA, cropping it from its atlas page when it is packed.
    pub fn texture_rgba(&self, id: Uuid) -> Result<crate::texture::DecodedTexture, String> {
        let texture = self.project.textures.get(&id).ok_or("Missing texture metadata")?;
        match self.atlas.placements.get(&id) {
            Some(placement) => {
                let page = self.atlas.decode_page(placement.page as usize)?;
                self.atlas.crop(id, texture, &page)
            }
            None => texture.decode(&self.texture_bytes(id)?),
        }
    }

    pub(crate) fn archived_texture(&self, id: Uuid) -> Option<&TileArchive> {
        self.archive
            .as_ref()
            .filter(|archive| archive.index().ranges.contains_key(&id))
    }

    /// Number of archived texture reads and total bytes read so far, or `None` without a disk-backed archive.
    pub fn archived_texture_reads(&self) -> Option<(u64, u64)> {
        self.archive.as_ref().map(TileArchive::reads)
    }

    pub(crate) fn decode_texture_bytes(png: &str) -> Result<Vec<u8>, String> {
        if png.len() > crate::texture::MAX_TEXTURE_BYTES.div_ceil(3) * 4 {
            return Err("Encoded texture exceeds the 8 MiB budget".into());
        }
        STANDARD
            .decode(png)
            .map_err(|_| "Invalid texture encoding".into())
    }
    /// Decodes the packaged sound file for source `path`.
    pub fn sound_bytes(&self, path: &str) -> Result<Vec<u8>, String> {
        STANDARD
            .decode(self.sounds.get(path).ok_or("Missing sound data")?)
            .map_err(|e| e.to_string())
    }
    /// Decode UI fonts in the order declared by the project.
    pub fn ui_font_bytes(&self) -> Result<Vec<Vec<u8>>, String> {
        decode_ui_fonts(&self.project.settings.ui_fonts, &self.ui_fonts)
    }

    /// Include a checked layout for players that support pool metadata.
    pub fn record_pool_plan(&mut self) -> Result<(), String> {
        self.project.validate()?;
        self.pool_plan = Some(crate::scene_graph::PoolPlan::for_deployment(&self.project)?);
        Ok(())
    }

    /// Pool reservations recorded by a compatible exporter, absent in legacy and preview packages.
    pub fn pool_plan(&self) -> Option<&crate::scene_graph::PoolPlan> {
        self.pool_plan.as_ref()
    }

    fn has_assets(&self) -> bool {
        self.pool_plan.is_some() ||
        !self.textures.is_empty() || !self.sounds.is_empty() || !self.ui_fonts.is_empty() || !self.atlas.is_empty()
    }
    /// Maximum size of the JSON written by [Self::to_json] for this package.
    pub fn portable_json_size_limit(&self) -> usize {
        if self.has_assets()
            || self.archive.as_ref().is_some_and(|archive| !archive.index().ranges.is_empty())
        {
            MAX_PACKAGE_BYTES
        } else {
            MAX_PROJECT_BYTES
        }
    }
    /// Validates the package for export: version, project, compiled Rust scripts, size budgets, exact texture and sound sets, and protected exposure pixels.
    pub fn validate(&self) -> Result<(), String> {
        self.check(true)
    }
    pub(crate) fn validate_playback(&self) -> Result<(), String> {
        self.check(false)
    }
    fn check(&self, strict_audio: bool) -> Result<(), String> {
        if self.package_version != PACKAGE_VERSION {
            return Err("Unsupported game package version".into());
        }
        self.project.validate()?;
        if let Some(plan) = &self.pool_plan
            && *plan != crate::scene_graph::PoolPlan::for_deployment(&self.project)?
        {
            return Err("Package pool plan does not match project. Rebuild from source.".into());
        }
        self.ui_font_bytes()?;
        crate::ui_msdf::validate_pages(&self.ui_msdf, self.project.settings.ui_fonts.len())?;
        for path in self.project.scripts.keys().filter(|p| p.ends_with(".rs")) {
            if !self.project.rust_modules.contains_key(path) {
                return Err(format!("Missing compiled Rust script: {path}"));
            }
        }
        if serde_json::to_vec(&self.project)
            .map_err(|e| e.to_string())?
            .len()
            > MAX_PROJECT_BYTES
        {
            return Err("Game document exceeds the 8 MiB project budget".into());
        }
        let archived = self
            .archive
            .as_ref()
            .map_or(0, |archive| archive.index().ranges.len());
        // Every texture is exactly one of: an inline PNG, an archived PNG or an atlas slot.
        if self.textures.len() + archived + self.atlas.placements.len()
            != self.project.textures.len()
            || self.atlas.placements.keys().any(|id| {
                self.textures.contains_key(id) || self.archived_texture(*id).is_some()
            })
        {
            return Err("Game package is missing textures or contains unregistered data".into());
        }
        self.atlas.validate(&self.project.textures)?;
        let mut required = std::collections::BTreeSet::new();
        let mut protected = BTreeMap::<Uuid, Vec<_>>::new();
        for scene in self.project.scenes() {
            visit_scene_sound_paths(&self.project, scene, |path| { required.insert(path); });
        }
        let prefabs = self.project.prefabs.values().filter(|p| p.spawnable()).map(|p| &p.entities);
        for entities in prefabs.clone() {
            visit_sound_paths(&self.project, entities, |path| { required.insert(path); });
        }
        for entities in self.project.scenes().map(|scene| &scene.entities).chain(prefabs) {
            for entity in entities {
                for state in entity
                    .animation(&self.project)
                    .into_iter()
                    .flat_map(|set| &set.states)
                {
                    for key in &state.clip.exposures_v1 {
                        if let Some(mask) = key
                            .intent
                            .as_ref()
                            .and_then(|intent| intent.protected.as_ref())
                        {
                            protected
                                .entry(key.texture)
                                .or_default()
                                .push((key.id, mask));
                        }
                    }
                }
            }
        }
        if self
            .sounds
            .keys()
            .any(|key| !required.contains(key.as_str()))
            || (strict_audio && required.len() != self.sounds.len())
        {
            return Err("Sound asset count mismatch".into());
        }
        let mut audio_bytes = 0;
        for path in required {
            let Some(encoded) = self.sounds.get(path) else {
                continue;
            };
            if encoded.len() > MAX_PACKAGE_BYTES || (strict_audio && encoded.is_empty()) {
                return Err("Invalid sound asset size".into());
            }
            audio_bytes += if strict_audio {
                STANDARD
                    .decode(encoded)
                    .map_err(|_| "Invalid sound encoding")?
                    .len()
            } else {
                let padding = encoded
                    .as_bytes()
                    .iter()
                    .rev()
                    .take(2)
                    .take_while(|&&b| b == b'=')
                    .count();
                (encoded.len().div_ceil(4) * 3).saturating_sub(padding)
            };
            if audio_bytes > 32 * 1024 * 1024 {
                return Err("Packaged audio exceeds 32 MiB".into());
            }
        }
        let mut total = 0;
        let mut pages = Vec::with_capacity(self.atlas.pages.len());
        for page in 0..self.atlas.pages.len() {
            total += self.atlas.page_bytes(page)?.len();
            if total > MAX_PACKAGED_TEXTURE_BYTES {
                return Err("Packaged PNGs exceed 32 MiB".into());
            }
            pages.push(self.atlas.decode_page(page)?);
        }
        for (id, texture) in &self.project.textures {
            if !strict_audio
                && !protected.contains_key(id)
                && let Some(archive) = self.archived_texture(*id)
            {
                total += archive.index().ranges[id].len();
                if total > MAX_PACKAGED_TEXTURE_BYTES {
                    return Err("Packaged PNGs exceed 32 MiB".into());
                }
                continue;
            }
            let image = if let Some(placement) = self.atlas.placements.get(id) {
                self.atlas.crop(*id, texture, &pages[placement.page as usize])?
            } else {
                let bytes = self.texture_bytes(*id)?;
                total += bytes.len();
                if total > MAX_PACKAGED_TEXTURE_BYTES {
                    return Err("Packaged PNGs exceed 32 MiB".into());
                }
                texture.decode(&bytes)?
            };
            if let Some(checks) = protected.get(id) {
                let mut hashes = BTreeMap::new();
                for (key, mask) in checks {
                    let digest = match hashes.entry(mask.bounds.0) {
                        std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                        std::collections::btree_map::Entry::Vacant(entry) => {
                            entry.insert(mask.bounds.rgba_sha256(&image)?)
                        }
                    };
                    if *digest != mask.rgba_sha256 {
                        return Err(format!(
                            "Exposure {key}: protected RGBA pixels changed in {:?}",
                            mask.bounds.0
                        ));
                    }
                }
            }
        }
        Ok(())
    }
    /// Parses a package, or a plain project JSON that is packaged without assets, and validates it for playback.
    pub fn from_json(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() > MAX_PACKAGE_BYTES {
            return Err("Game package exceeds 64 MiB".into());
        }
        let value: serde_json::Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        let game = if value.get("package_version").is_some() {
            serde_json::from_value(value).map_err(|e| e.to_string())?
        } else {
            if bytes.len() > MAX_PROJECT_BYTES {
                return Err("Game document exceeds 8 MiB".into());
            }
            Self::new(serde_json::from_value(value).map_err(|e| e.to_string())?)
        };
        game.validate_playback()?;
        Ok(game)
    }
    /// Serializes the validated package, inlining archived textures; games without textures or sounds are written as plain project JSON.
    pub fn to_json(&self) -> Result<Vec<u8>, String> {
        if let Some(archive) = &self.archive {
            let mut materialized = self.clone();
            materialized.archive = None;
            for &id in archive.index().ranges.keys() {
                materialized
                    .textures
                    .insert(id, STANDARD.encode(self.texture_bytes(id)?));
            }
            return materialized.to_json();
        }
        self.validate()?;
        // Preserve the existing plain JSON export for games without image data.
        let bytes = if self.has_assets() {
            serde_json::to_vec(self)
        } else {
            serde_json::to_vec(&self.project)
        }
        .map_err(|e| e.to_string())?;
        if bytes.len() > MAX_PACKAGE_BYTES {
            return Err("Game package exceeds 64 MiB".into());
        }
        Ok(bytes)
    }
}

/// Decode an exact set of packaged font assets with bounded allocation.
pub fn decode_ui_fonts(paths: &[String], assets: &BTreeMap<String, String>) -> Result<Vec<Vec<u8>>, String> {
    use crate::ui_font::{MAX_FONT_BYTES, MAX_UI_FONT_BYTES, validate_bytes, validate_paths};
    validate_paths(paths)?;
    if paths.len() != assets.len() {
        return Err("UI font asset count does not match the project".into());
    }
    let mut remaining = MAX_UI_FONT_BYTES;
    paths.iter().map(|path| {
        let encoded = assets.get(path).ok_or_else(|| format!("Missing UI font {path}"))?;
        if encoded.len() > remaining.min(MAX_FONT_BYTES).div_ceil(3) * 4 {
            return Err(format!("Packaged UI font exceeds its byte budget: {path}"));
        }
        let bytes = STANDARD.decode(encoded).map_err(|error| format!("Invalid font {path}: {error}"))?;
        remaining = remaining.checked_sub(bytes.len()).ok_or("Packaged UI fonts exceed 24 MiB")?;
        validate_bytes(&bytes).map_err(|error| format!("{path}: {error}"))?;
        Ok(bytes)
    }).collect()
}

/// Build native bundle data when the player understands disk-backed tile resources.
pub fn native_tile_data(template: &[u8], game: &GamePackage) -> Result<Option<Vec<u8>>, String> {
    let planes = template.windows(PLAYER_TILE_PLANES.len()).any(|part| part == PLAYER_TILE_PLANES.as_bytes());
    if !planes && !template
        .windows(PLAYER_TILE_ARCHIVE.len())
        .any(|part| part == PLAYER_TILE_ARCHIVE.as_bytes())
    {
        return Ok(None);
    }
    tile_archive::encode(game, planes)
}

/// Open an embedded game while keeping its archived tile PNGs on disk until requested.
pub fn read_native_game(file: &mut std::fs::File) -> Result<Option<GamePackage>, String> {
    let end = payload_end(file)?;
    if let Some((mut game, index)) = tile_archive::read_manifest(file, end)? {
        game.archive = Some(TileArchive::new(
            file.try_clone().map_err(|e| e.to_string())?,
            index,
        ));
        game.validate_playback()?;
        return Ok(Some(game));
    }
    read_legacy_game(file, end)
}

fn checksum(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
    })
}

/// Append a validated game to an unsigned PE player template.
pub fn windows_executable(template: &[u8], project: &Project) -> Result<Vec<u8>, String> {
    windows_game(template, &GamePackage::new(project.clone()))
}

// Read limits from the template itself, including cross-platform executables that
// the editor cannot run. A zero denotes a general-purpose build for that dimension.
fn template_limits(bytes: &[u8]) -> Option<[u64; 3]> {
    let prefix = b"MIR_CAPACITY_V1(";
    for (i, s) in bytes.windows(prefix.len()).enumerate() {
        if s != prefix {
            continue;
        }
        let tail = &bytes[i + prefix.len()..];
        let Some(end) = tail.iter().take(64).position(|&b| b == b')') else {
            continue;
        };
        let Ok(text) = std::str::from_utf8(&tail[..end]) else {
            continue;
        };
        let mut parts = text.split(',');
        if let (Some(a), Some(b), Some(c), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
            && let (Ok(a), Ok(b), Ok(c)) = (a.parse(), b.parse(), c.parse())
        {
            return Some([a, b, c]);
        }
    }
    None
}

// A pre-query v2 player understands the same document fields but would test
// visual rectangles instead of the authored shapes. Check the entire game,
// including scenes and prefab instances that only become active later.
fn uses_shape_rules(project: &Project) -> bool {
    if project.settings.physics.version != crate::PhysicsVersion::V2 {
        return false;
    }
    let uses_rules = |entities: &[crate::Entity]| {
        entities.iter().any(|e| {
            e.emits_sensor_events()
                || e.gameplay.report_contacts
                || e.goal_rule().is_some()
                || e.pressure_plate
                    .and_then(|p| p.actor.zip(p.door))
                    .is_some_and(|(actor, _)| {
                        entities.iter().any(|a| a.id == actor && a.collider.is_some())
                    })
        })
    };
    project.scenes().any(|scene| uses_rules(&scene.entities))
        || project.prefabs.values().any(|p| p.spawnable() && uses_rules(&p.entities))
}

// Compiled module imports decide whether the input ABI is needed. Neither an
// action binding nor a method name in a script's source implies an import.
#[cfg(not(target_arch = "wasm32"))]
fn input_script(project: &Project) -> Option<&str> {
    script_with_imports(project, crate::script_vm::requires_input_host)
}

#[cfg(not(target_arch = "wasm32"))]
fn script_with_imports(project: &Project, matches: impl Fn(&[u8]) -> bool) -> Option<&str> {
    project.rust_modules.iter().find_map(|(path, encoded)| {
        STANDARD
            .decode(encoded)
            .is_ok_and(|bytes| matches(&bytes))
            .then_some(path.as_str())
    })
}

pub use crate::script_vm::script_host_imports;

/// Whether a compiled script may assign any project texture to another entity's field.
#[cfg(not(target_arch = "wasm32"))]
pub fn script_writes_texture_fields(bytes: &[u8]) -> bool {
    crate::script_vm::writes_texture_fields(bytes)
}

// Like regions, a later scene or a spawned prefab may be the first to use them.
fn uses_sprite_styles(project: &Project) -> bool {
    project.scenes().any(|scene| scene.layers.iter().any(|layer| layer.y_sort))
        || any_visual(project, crate::Visual::uses_styles)
}

/// Whether a visual of any scene or spawnable prefab satisfies `test`.
pub(crate) fn any_visual(project: &Project, mut test: impl FnMut(&crate::Visual) -> bool) -> bool {
    let mut entity = |entity: &crate::Entity| entity.visual.as_ref().is_some_and(&mut test);
    project.scenes().any(|scene| scene.entities.iter().any(&mut entity))
        || project
            .prefabs
            .values()
            .any(|prefab| prefab.spawnable() && prefab.entities.iter().any(&mut entity))
}

fn uses_pbr_relief(project: &Project) -> bool {
    any_visual(project, |visual| visual.material.is_some_and(|surface| surface.uses_relief()))
        || project.settings.materials.values().any(|asset| asset.surface.uses_relief())
        || project.scenes().flat_map(|scene| &scene.entities)
            .chain(project.prefabs.values().filter(|prefab| prefab.spawnable()).flat_map(|prefab| &prefab.entities))
            .any(|entity| entity.light.as_ref().is_some_and(|light| light.height != 1.))
}

// A package may first encounter a region in a later scene or a spawned prefab.
// Sheet metadata also needs a compatible reader even before a region is selected.
fn uses_texture_regions(project: &Project) -> bool {
    let has_region =
        |entity: &crate::Entity| entity.visual.as_ref().is_some_and(|v| v.region.is_some());
    !project.sprite_sheets.is_empty()
        || project.scenes().any(|scene| {
            scene.tiles.iter().any(|tile| tile.region.is_some())
                || scene.entities.iter().any(has_region)
        })
        || project
            .prefabs
            .values()
            .any(|prefab| prefab.spawnable() && prefab.entities.iter().any(has_region))
}

#[cfg(not(target_arch = "wasm32"))]
fn web_profile(wasm: &[u8], javascript: &[u8], marker: &str, name: &str) -> bool {
    use wasmtime::wasmparser::{ExternalKind, Parser, Payload};

    let has_export = Parser::new(0).parse_all(wasm).any(|part| {
        let Ok(Payload::ExportSection(exports)) = part else {
            return false;
        };
        exports
            .into_iter()
            .flatten()
            .any(|export| export.kind == ExternalKind::Func && export.name == name)
    });
    let binding = format!("function {name}(");
    has_export
        && wasm.windows(marker.len()).any(|s| s == marker.as_bytes())
        && javascript
            .windows(binding.len())
            .any(|s| s == binding.as_bytes())
}

/// Whether the browser player and its bindings load atlas pages; web export packs
/// textures only for such a player.
#[cfg(not(target_arch = "wasm32"))]
pub fn web_player_reads_atlas(wasm: &[u8], javascript: &[u8]) -> bool {
    web_profile(wasm, javascript, PLAYER_TEXTURE_ATLAS, "texture_atlas_profile")
        && javascript.windows(b"set_atlas(".len()).any(|s| s == b"set_atlas(")
}

// Keep native and browser export requirements in sync. These describe the
// authored bindings, independently of whether a script reads raw input frames.
fn input_source_requirements(
    project: &Project,
) -> [(bool, &'static str, &'static str, &'static str); 4] {
    let bindings = &project.settings.bindings;
    [
        (
            bindings.uses_input_sources(),
            PLAYER_INPUT_SOURCES,
            "input_sources_profile",
            "input sources beyond two first-release keys per action",
        ),
        (
            bindings.uses_pad_or_mouse(),
            PLAYER_PAD_MOUSE_INPUT,
            "pad_mouse_input_profile",
            "gamepad and mouse input sources",
        ),
        (
            bindings.0.iter().any(|row| {
                row.sources()
                    .any(|s| crate::input::sources::TOUCH_ZONES.contains(&s))
            }),
            PLAYER_TOUCH_INPUT,
            "touch_input_profile",
            "touch input sources",
        ),
        (
            project.uses_player_pad_slots(),
            PLAYER_LOCAL_PAD_SLOTS,
            "local_pad_slots_profile",
            "assigned local gamepad slots",
        ),
    ]
}

fn uses_exposure_events(project: &Project) -> bool {
    project.animation_assets.values().any(|asset| asset.set.has_exposure_events())
            || project.scenes().flat_map(|scene| &scene.entities)
                .chain(project.prefabs.values().flat_map(|prefab| &prefab.entities))
                .filter_map(|entity| entity.animation_set.as_ref())
                .any(crate::animation::AnimationSet::has_exposure_events)
}

fn uses_particle_pools(project: &Project) -> bool {
    project.scenes().any(|scene| scene.entities.iter().any(|entity|
        entity.emitter.as_ref().is_some_and(|emitter| emitter.system.is_some())))
}

fn uses_camera_framing(project: &Project) -> bool {
    project.scenes().any(|scene| scene.entities.iter().any(|entity|
        entity.camera.as_ref().is_some_and(|camera| !camera.framing.is_neutral())))
}

/// Current builds with packaged fonts may contain optional distance-field pages.
/// An outline also changes the project schema even without a packaged font.
fn uses_ui_msdf(project: &Project) -> bool {
    !project.settings.ui_fonts.is_empty()
        || project.scenes().flat_map(|s| &s.entities)
            .chain(project.prefabs.values().flat_map(|p| &p.entities))
            .any(|e| e.ui.as_ref().is_some_and(|ui| ui.outline.is_some()))
}

/// Checks the WebAssembly player and generated bindings for all features the
/// exported game requires, including games that have no Rust scripts.
#[cfg(not(target_arch = "wasm32"))]
pub fn check_web_player_features(
    project: &Project,
    wasm: &[u8],
    javascript: &[u8],
) -> Result<(), String> {
    if uses_exposure_events(project)
        && !web_profile(wasm, javascript, PLAYER_EXPOSURE_EVENTS, "exposure_events_profile")
    {
        return Err(format!("Exposure events require {PLAYER_EXPOSURE_EVENTS}. Rebuild the browser player."));
    }
    if project.scenes().any(|scene| !scene.tile_animations.is_empty())
        && !web_profile(wasm, javascript, PLAYER_INDEPENDENT_TILE_CLIPS, "independent_tile_clips_profile")
    {
        return Err(format!("Independent tile clips require {PLAYER_INDEPENDENT_TILE_CLIPS}. Rebuild the browser player with matching JavaScript and Wasm files."));
    }
    if uses_particle_pools(project)
        && (!web_profile(wasm, javascript, PLAYER_PARTICLE_POOLS, "particle_pools_profile")
            || !javascript.windows(b"particle_draws_json(".len()).any(|s| s == b"particle_draws_json(")
            || !javascript.windows(b"render_with_particles(".len()).any(|s| s == b"render_with_particles("))
    {
        return Err(format!("Particle pools require {PLAYER_PARTICLE_POOLS}. Rebuild the browser player with matching JavaScript and Wasm files."));
    }
    if uses_camera_framing(project)
        && !web_profile(wasm, javascript, PLAYER_CAMERA_FRAMING, "camera_framing_profile")
    {
        return Err(format!("Camera framing requires {PLAYER_CAMERA_FRAMING}. Rebuild the browser player with matching JavaScript and Wasm files."));
    }
    if let Some(source) = camera_effects_source(project)
        && !web_profile(
            wasm,
            javascript,
            PLAYER_CAMERA_EFFECTS,
            "camera_effects_profile",
        )
    {
        return Err(format!(
            "{source} requires camera effects ({PLAYER_CAMERA_EFFECTS}). Rebuild the browser player with matching JavaScript and Wasm files."
        ));
    }
    if any_visual(project, |visual| matches!(visual.material_program, Some(crate::material::MaterialProgram::WgslV2 { .. })))
        || project.settings.materials.values().any(|asset| matches!(asset.program, Some(crate::material::MaterialProgram::WgslV2 { .. }))) {
        return Err("WGSL v2 custom material pipelines currently require the native player".into());
    }
    let extended = project.settings.light_limit != crate::effects::DEFAULT_LIGHT_LIMIT
        || project.scenes().any(|scene| scene.entities.iter().filter(|e| e.light.is_some()).count() > crate::effects::DEFAULT_LIGHT_LIMIT)
        || any_visual(project, |visual| visual.material.is_some_and(|surface| surface.uses_extended_inputs()))
        || project.settings.materials.values().any(|asset| asset.surface.uses_extended_inputs());
    if extended && !web_profile(wasm, javascript, PLAYER_EXTENDED_MATERIALS, "extended_materials_profile") {
        return Err(format!("Rebuild the browser player for configurable 2D lights and extended maps ({PLAYER_EXTENDED_MATERIALS})"));
    }
    if uses_pbr_relief(project) && !web_profile(wasm, javascript, PLAYER_PBR_RELIEF, "pbr_relief_profile") {
        return Err(format!("Rebuild the browser player for 2D material relief ({PLAYER_PBR_RELIEF})"));
    }
    if any_visual(project, |visual| visual.viewport_texture.is_some())
        && !web_profile(wasm, javascript, PLAYER_VIEWPORT_TEXTURE, "viewport_texture_profile")
    {
        return Err(format!("Live viewport textures require {PLAYER_VIEWPORT_TEXTURE}. Rebuild the browser player with scripts/build-web.sh and use its matching JavaScript and Wasm files."));
    }
    if uses_texture_regions(project)
        && !web_profile(
            wasm,
            javascript,
            PLAYER_TEXTURE_REGIONS,
            "texture_regions_profile",
        )
    {
        return Err(format!(
            "Sprite sheets and texture regions require {PLAYER_TEXTURE_REGIONS}. Rebuild the browser player with scripts/build-web.sh and use its matching JavaScript and Wasm files."
        ));
    }
    if uses_vector_paths(project) && !web_profile(wasm, javascript, PLAYER_VECTOR_PATHS, "vector_paths_profile") {
        return Err(format!("Rebuild the browser player for vector paths ({PLAYER_VECTOR_PATHS})"));
    }
    if any_visual(project, |v| v.shape.is_planar_primitive() && !matches!(v.shape, crate::Shape::VectorPath { .. }))
        && !web_profile(wasm, javascript, PLAYER_PLANAR_SHAPES, "planar_shapes_profile")
    {
        return Err(format!(
            "Planar shape visuals require {PLAYER_PLANAR_SHAPES}. Rebuild the browser player with scripts/build-web.sh and use its matching JavaScript and Wasm files."
        ));
    }
    if uses_sprite_styles(project)
        && !web_profile(wasm, javascript, PLAYER_SPRITE_STYLES, "sprite_styles_profile")
    {
        return Err(format!(
            "Sprite mirroring, pivots and drawing styles require {PLAYER_SPRITE_STYLES}. Rebuild the browser player with scripts/build-web.sh and use its matching JavaScript and Wasm files."
        ));
    }
    if !project.settings.ui_fonts.is_empty()
        && !web_profile(wasm, javascript, PLAYER_UI_FONTS, "ui_fonts_profile")
    {
        return Err("Packaged UI fonts require a browser player with ui_fonts_profile. Rebuild the browser player.".into());
    }
    if uses_ui_msdf(project)
        && (!web_profile(wasm, javascript, PLAYER_UI_MSDF, "ui_msdf_profile")
            || !javascript.windows(b"set_ui_msdf(".len()).any(|s| s == b"set_ui_msdf("))
    {
        return Err("MSDF UI fonts or outlines require a browser player with ui_msdf_profile and set_ui_msdf. Rebuild the browser player.".into());
    }
    if uses_authored_events(project)
        && !web_profile(wasm, javascript, PLAYER_AUTHORED_EVENTS, "authored_events_profile")
    {
        return Err(format!(
            "Events sent from scene rules or logic graphs require {PLAYER_AUTHORED_EVENTS}. Rebuild the browser player with matching JavaScript and Wasm files."
        ));
    }
    if uses_scene_world_targets(project)
        && !web_profile(wasm, javascript, PLAYER_SCENE_WORLD_TARGETS, "scene_world_targets_profile")
    {
        return Err(format!(
            "Layered scene content and cross-scene authored targets require {PLAYER_SCENE_WORLD_TARGETS}. Rebuild the browser player with matching JavaScript and Wasm files."
        ));
    }
    if uses_user_event_lists(project)
        && !web_profile(wasm, javascript, PLAYER_USER_EVENT_LISTS, "user_event_lists_profile")
    {
        return Err(format!(
            "User event list fields require {PLAYER_USER_EVENT_LISTS}. Rebuild the browser player with matching JavaScript and Wasm files."
        ));
    }
    if uses_event_aliases(project)
        && !web_profile(wasm, javascript, PLAYER_USER_EVENT_ALIASES, "user_event_aliases_profile")
    {
        return Err(format!(
            "Renamed user events require {PLAYER_USER_EVENT_ALIASES}. Rebuild the browser player with matching JavaScript and Wasm files."
        ));
    }
    if let Some(path) = script_with_imports(project, crate::script_vm::requires_component_fields_host)
        && !web_profile(wasm, javascript, PLAYER_STRUCTURED_COMPONENT_FIELDS, "structured_component_fields_profile")
    {
        return Err(format!(
            "{path} requires {PLAYER_STRUCTURED_COMPONENT_FIELDS}. Rebuild the browser player with matching JavaScript and Wasm files."
        ));
    }
    for (required, marker, profile, feature) in input_source_requirements(project) {
        if required && !web_profile(wasm, javascript, marker, profile) {
            return Err(format!(
                "{feature} require {marker}. Rebuild the browser player with scripts/build-web.sh and use its matching JavaScript and Wasm files."
            ));
        }
    }
    if let Some(path) = script_with_imports(project, crate::script_vm::requires_teleport_host)
        && !web_profile(wasm, javascript, PLAYER_PHYSICS_TELEPORT, "physics_teleport_profile")
    {
        return Err(format!(
            "{path} requires {PLAYER_PHYSICS_TELEPORT}. Rebuild the browser player with matching JavaScript and Wasm files."
        ));
    }
    if let Some(path) = script_with_imports(project, crate::script_vm::requires_rumble_host)
        && (!web_profile(wasm, javascript, PLAYER_SCRIPT_RUMBLE, "script_rumble_profile")
            || !javascript.windows(b"take_rumble_requests(".len())
                .any(|s| s == b"take_rumble_requests("))
    {
        return Err(format!(
            "{path} requires {PLAYER_SCRIPT_RUMBLE}. Rebuild the browser player with matching JavaScript and Wasm files."
        ));
    }
    check_web_script_input(project, wasm, javascript)
}

fn uses_authored_events(project: &Project) -> bool {
    project.scenes().any(|scene| scene.event_emissions().next().is_some())
}

fn uses_scene_world_targets(project: &Project) -> bool {
    use crate::{direction::{Action, Trigger}, gameplay::Command, logic_graph::Operation};

    let persistent = crate::scene_graph::persistent_sets(project);
    project.scenes().any(|scene| {
        let additive = project.flow.additive.iter().any(|set| set.scenes.contains(&scene.id));
        let layered_content = scene.entities.iter().any(|entity| {
            (entity.camera.is_some() || entity.ui.is_some() || entity.light.is_some())
                && (additive || persistent.iter().any(|set| {
                    set.home == scene.id && set.ids.contains(&entity.id)
                }))
        });
        let outside_scene = |id| scene.entities.iter().all(|entity| entity.id != id);
        let trigger_target = |trigger: &Trigger| match trigger {
            Trigger::ButtonPressed { entity }
            | Trigger::PlateEntered { entity }
            | Trigger::DoorOpened { entity }
            | Trigger::GoalReached { entity }
            | Trigger::AnimationFinished { entity }
            | Trigger::Sensor { entity, .. }
            | Trigger::Collision { entity, .. } => Some(*entity),
            Trigger::UserEvent { entity, .. } => *entity,
            _ => None,
        };
        let command_target = |command| match command {
            Command::ApplyForce { entity, .. } | Command::ApplyImpulse { entity, .. } => Some(entity),
            Command::SpawnPrefab { anchor, .. } | Command::SpawnPaidBatch { anchor, .. } => anchor,
            Command::StartTimer { target, .. } | Command::CancelTimer { target, .. } => target,
            _ => None,
        };
        layered_content
            || scene.sequences.iter().any(|sequence| {
                trigger_target(&sequence.trigger).is_some_and(outside_scene)
                    || sequence.cues.iter().any(|cue| {
                        let target = match &cue.action {
                            Action::Animation { entity, .. } | Action::Light { entity, .. } => Some(*entity),
                            Action::Gameplay { command } => command_target(*command),
                            Action::EmitUserEvent(event) => event.target,
                            Action::Tween { tween } => tween.target.entity(),
                            _ => None,
                        };
                        target.is_some_and(outside_scene)
                    })
            })
            || scene.logic_graphs.iter().any(|graph| {
                trigger_target(&graph.trigger).is_some_and(outside_scene)
                    || graph.nodes.iter().any(|node| {
                        let target = match &node.operation {
                            Operation::Command { command } => command_target(*command),
                            Operation::EmitUserEvent(event) => event.target,
                            Operation::Tween { tween } => tween.target.entity(),
                            _ => None,
                        };
                        target.is_some_and(outside_scene)
                    })
            })
    })
}

fn uses_event_aliases(project: &Project) -> bool {
    project.events.values().any(|event| !event.aliases.is_empty())
}

fn uses_user_event_lists(project: &Project) -> bool {
    if project.events.values().any(|event| {
        event.fields.values().any(|field| matches!(field.kind, crate::FieldType::List { .. }))
    }) {
        return true;
    }
    #[cfg(not(target_arch = "wasm32"))]
    return project.rust_modules.values().any(|module| {
        STANDARD.decode(module).is_ok_and(|bytes| crate::script_vm::requires_list_events_host(&bytes))
    });
    #[cfg(target_arch = "wasm32")]
    false
}

/// Check the browser template and its generated bindings before exporting a
/// game whose compiled scripts read input frames. Older games still run with
/// the pre-frame browser template and its legacy input adapter.
#[cfg(not(target_arch = "wasm32"))]
pub fn check_web_script_input(
    project: &Project,
    wasm: &[u8],
    javascript: &[u8],
) -> Result<(), String> {
    let Some(path) = input_script(project) else {
        return Ok(());
    };
    if !web_profile(
        wasm,
        javascript,
        PLAYER_SCRIPT_INPUT,
        "script_input_profile",
    ) || !javascript
        .windows(b"advance_frame(".len())
        .any(|s| s == b"advance_frame(")
    {
        return Err(format!(
            "{path} requires {PLAYER_SCRIPT_INPUT}. Rebuild the browser player with scripts/build-web.sh and use its matching JavaScript and Wasm files."
        ));
    }
    Ok(())
}

/// Checks that the player template's capability markers and capacity limits cover every feature `project` uses.
pub fn check_player_features(template: &[u8], project: &Project) -> Result<(), String> {
    let includes = |marker: &str| {
        template
            .windows(marker.len())
            .any(|bytes| bytes == marker.as_bytes())
    };
    if !includes(PLAYER_PACKAGE_V4) {
        return Err(format!(
            "Rebuild the player template to read package version {PACKAGE_VERSION}"
        ));
    }
    if project.scenes().any(|scene| !scene.tile_animations.is_empty())
        && !includes(PLAYER_INDEPENDENT_TILE_CLIPS)
    {
        return Err(format!("Rebuild the player template for independent tile clips ({PLAYER_INDEPENDENT_TILE_CLIPS})"));
    }
    if let Some(source) = camera_effects_source(project)
        && !includes(PLAYER_CAMERA_EFFECTS)
    {
        return Err(format!(
            "{source} requires camera effects ({PLAYER_CAMERA_EFFECTS}). Rebuild the player template."
        ));
    }
    if any_visual(project, |visual| visual.viewport_texture.is_some()) && !includes(PLAYER_VIEWPORT_TEXTURE) {
        return Err(format!("Rebuild the player template for live viewport textures ({PLAYER_VIEWPORT_TEXTURE})"));
    }
    if uses_texture_regions(project) && !includes(PLAYER_TEXTURE_REGIONS) {
        return Err(format!(
            "Rebuild the player template for sprite sheets and texture regions ({PLAYER_TEXTURE_REGIONS})"
        ));
    }
    if uses_vector_paths(project) && !includes(PLAYER_VECTOR_PATHS) {
        return Err(format!("Rebuild the player template for vector paths ({PLAYER_VECTOR_PATHS})"));
    }
    if any_visual(project, |v| v.shape.is_planar_primitive() && !matches!(v.shape, crate::Shape::VectorPath { .. })) && !includes(PLAYER_PLANAR_SHAPES) {
        return Err(format!("Rebuild the player template for planar shape visuals ({PLAYER_PLANAR_SHAPES})"));
    }
    if uses_sprite_styles(project) && !includes(PLAYER_SPRITE_STYLES) {
        return Err(format!(
            "Rebuild the player template for sprite mirroring, pivots and drawing styles ({PLAYER_SPRITE_STYLES})"
        ));
    }
    if (project.settings.light_limit != crate::effects::DEFAULT_LIGHT_LIMIT
        || project.scenes().any(|scene| scene.entities.iter().filter(|e| e.light.is_some()).count() > crate::effects::DEFAULT_LIGHT_LIMIT)
        || any_visual(project, |visual| {
            matches!(visual.material_program, Some(crate::material::MaterialProgram::WgslV2 { .. }))
                || visual.material.is_some_and(|surface| surface.uses_extended_inputs())
        })
        || project.settings.materials.values().any(|asset| {
            matches!(asset.program, Some(crate::material::MaterialProgram::WgslV2 { .. }))
                || asset.surface.uses_extended_inputs()
        }))
        && !includes(PLAYER_EXTENDED_MATERIALS) {
        return Err(format!("Rebuild the player template for configurable 2D lights and extended materials ({PLAYER_EXTENDED_MATERIALS})"));
    }
    if uses_pbr_relief(project) && !includes(PLAYER_PBR_RELIEF) {
        return Err(format!("Rebuild the player template for 2D material relief ({PLAYER_PBR_RELIEF})"));
    }
    PlayerProfile {
        post_filters: !includes(PLAYER_WITHOUT_POST_FILTERS),
        native_audio: !includes(PLAYER_WITHOUT_NATIVE_AUDIO),
    }
    .check(project)?;
    if project
        .scenes()
        .flat_map(|scene| &scene.entities)
        .filter_map(|entity| entity.animation(project))
        .any(crate::animation::AnimationSet::has_exposures)
        && !template
            .windows(PLAYER_EXPOSURE_TIMING.len())
            .any(|marker| marker == PLAYER_EXPOSURE_TIMING.as_bytes())
    {
        return Err("Rebuild the player template for per-frame exposure timing and pivots".into());
    }
    if uses_exposure_events(project) && !includes(PLAYER_EXPOSURE_EVENTS)
    {
        return Err(format!("Rebuild the player template for exposure events ({PLAYER_EXPOSURE_EVENTS})"));
    }
    let uses_exposure_geometry = project.scenes().any(|scene| {
        scene.tile_clips.values().any(crate::authoring::FrameClip::has_exposure_geometry)
            || scene.entities.iter().any(|entity| {
                entity.animation(project).is_some_and(crate::animation::AnimationSet::has_exposure_geometry)
                    || entity.visual.as_ref().and_then(|visual| visual.animation.as_ref())
                        .is_some_and(crate::authoring::FrameClip::has_exposure_geometry)
            })
    });
    if uses_exposure_geometry
        && !template.windows(PLAYER_EXPOSURE_GEOMETRY.len())
            .any(|marker| marker == PLAYER_EXPOSURE_GEOMETRY.as_bytes())
    {
        return Err("Rebuild the player template for exposure trim and sockets".into());
    }
    if project.scenes().flat_map(|scene| &scene.entities).any(|entity| entity.pressure_plate.is_some())
        && !template.windows(PLAYER_PRESSURE_PLATES.len())
            .any(|marker| marker == PLAYER_PRESSURE_PLATES.as_bytes())
    {
        return Err("Rebuild the player template for pressure plates and linked doors".into());
    }
    if let Some(limits) = template_limits(template) {
        for ((name, requested), max) in [
            ("MIR_MAX_ENTITIES", project.settings.max_entities),
            ("MIR_MAX_COMPONENTS", project.settings.max_components),
            ("MIR_MAX_SYSTEMS", project.settings.max_systems),
        ]
        .into_iter()
        .zip(limits)
        {
            if max != 0 && requested as u64 > max {
                return Err(format!(
                    "Player template {name}={max}, project requests {requested}"
                ));
            }
        }
    }
    for (required, marker, feature) in [
        (
            project
                .scenes()
                .flat_map(|s| &s.entities)
                .any(|e| e.npc_follow.is_some()),
            PLAYER_NPC_NAVIGATION,
            "NPC navigation",
        ),
        (
            project
                .scenes()
                .flat_map(|s| &s.entities)
                .filter_map(|e| e.animation(project))
                .flat_map(|set| &set.states)
                .any(|state| {
                    state
                        .clip
                        .exposures_v1
                        .iter()
                        .any(|key| key.intent.is_some())
                }),
            PLAYER_FRAME_INTENT,
            "protected frame intent",
        ),
        (
            project
                .scenes()
                .flat_map(|s| &s.entities)
                .any(|e| e.door_sequence.is_some()),
            PLAYER_DOOR_SEQUENCES,
            "door sequences",
        ),
        (
            project.scenes().any(|scene| !scene.sequences.is_empty()),
            PLAYER_DIRECTOR_SEQUENCES,
            "director sequences",
        ),
        (
            uses_authored_events(project),
            PLAYER_AUTHORED_EVENTS,
            "events sent from scene rules or logic graphs",
        ),
        (
            uses_scene_world_targets(project),
            PLAYER_SCENE_WORLD_TARGETS,
            "layered scene content and cross-scene authored targets",
        ),
        (
            uses_user_event_lists(project),
            PLAYER_USER_EVENT_LISTS,
            "user event list fields",
        ),
        (
            uses_event_aliases(project),
            PLAYER_USER_EVENT_ALIASES,
            "renamed user events",
        ),
        (
            crate::gameplay::authored_gameplay(project),
            PLAYER_GAMEPLAY_RULES,
            "gameplay rules and progress",
        ),
        (
            project.settings.save.is_some(),
            PLAYER_SAVE_SLOTS,
            "versioned save slots",
        ),
        (
            !project.settings.ui_fonts.is_empty(),
            PLAYER_UI_FONTS,
            "packaged UI fonts",
        ),
        (
            uses_ui_msdf(project),
            PLAYER_UI_MSDF,
            "MSDF UI font pages and outlines",
        ),
        (
            project.scenes().flat_map(|scene| &scene.entities)
                .any(|entity| entity.ui.as_ref().is_some_and(|ui| ui.kind == crate::UiKind::TextField)),
            PLAYER_TEXT_FIELDS,
            "UI text fields",
        ),
        (
            !project.settings.materials.is_empty()
                || project.scenes().any(|scene| {
                    !scene.post_process.is_empty() || !scene.audio_mix.is_default()
                        || scene.entities.iter().any(|entity| {
                            entity.npc_guard.is_some()
                                || entity.sound.as_ref().is_some_and(|sound| !sound.bus.is_default())
                                || entity.visual.as_ref().is_some_and(|visual| {
                                    matches!(visual.material_program, Some(crate::material::MaterialProgram::Wgsl { .. }))
                                        || visual.material.is_some_and(|surface| surface.parameter_map.is_some())
                                })
                        })
                }),
            PLAYER_PRODUCTION_2D,
            "authored post effects, audio strips, WGSL or NPC guards",
        ),
        (
            !project.settings.state_tables.is_empty() || project.scenes().any(|scene| {
                !scene.logic_graphs.is_empty() || scene.entities.iter().any(|entity| entity.group && entity.gameplay.spawn_capacity != 0)
            }),
            PLAYER_LOGIC_GRAPHS,
            "structured state, logic graphs and runtime compositions",
        ),
        (
            !project.settings.max_component_instances.is_empty(),
            PLAYER_COMPONENT_INSTANCE_LIMITS,
            "component instance limits",
        ),
        (
            project.scenes().any(|scene| scene.rapier_props),
            PLAYER_RAPIER_PROPS,
            "Rapier props",
        ),
        (
            project.settings.physics.version == crate::PhysicsVersion::V2,
            PLAYER_PHYSICS_V2,
            "physics v2",
        ),
        (
            project.settings.physics.gravity != crate::DEFAULT_GRAVITY
                || project.has_physics_commands()
                || project.scenes().flat_map(|scene| &scene.entities)
                    .chain(project.prefabs.values().filter(|p| p.spawnable()).flat_map(|p| &p.entities))
                    .any(|entity| {
                        entity.joint.is_some()
                            || entity.body.as_ref().is_some_and(|body| body.has_dynamics_settings())
                    }),
            PLAYER_PHYSICS_DYNAMICS,
            "physics v2 dynamics",
        ),
        (
            uses_shape_rules(project),
            PLAYER_PHYSICS_QUERIES,
            "physics v2 shape queries and contacts",
        ),
        (
            project.scenes().any(|scene| {
                scene.rapier_player_push || scene.entities.iter().any(|entity| {
                    entity.pressure_plate.is_some_and(|plate| plate.latch)
                        || entity.player_controller.as_ref()
                            .and_then(|controller| controller.platformer.as_ref())
                            .and_then(|platformer| platformer.animation.as_ref())
                            .is_some_and(|clips| !clips.push.is_empty())
                })
            }),
            PLAYER_INTERACTIVE_PROPS,
            "latched pressure plates and pushable props",
        ),
        (
            project.scenes().any(|scene| scene.smooth_sprites),
            PLAYER_SMOOTH_SPRITES,
            "smooth sprite sampling",
        ),
        (
            project.scenes().flat_map(|s| &s.entities).any(|entity| {
                entity
                    .visual
                    .as_ref()
                    .is_some_and(|visual| visual.material_program.is_some())
            }),
            PLAYER_MATERIAL_PROGRAMS,
            "custom sprite materials",
        ),
        (!project.rust_modules.is_empty(), PLAYER_RUST_SCRIPTS, "Rust scripts"),
        (!project.settings.localization.is_default(), PLAYER_LOCALIZATION, "game localization"),
        (!project.settings.game_icons.is_empty(), PLAYER_GAME_ICON_SLOTS, "PNG game icons"),
        (
            project.scenes().any(|scene| {
                scene
                    .entities
                    .iter()
                    .any(|entity| entity.draw_layer.is_some())
                    || scene.layers.iter().any(|layer| layer.stack_depth.is_some())
            }),
            PLAYER_DRAW_LAYERS,
            "2D draw layers",
        ),
        (
            project.scenes().flat_map(|s| &s.entities).any(|e| {
                e.goal_rule.is_some()
                    || e.player_controller
                        .as_ref()
                        .and_then(|c| c.platformer.as_ref())
                        .is_some_and(|m| m.legacy_goal.is_none())
            }),
            PLAYER_GOAL_RULE,
            "independent goal rules and platformer movement",
        ),
        (
            !project.settings.bindings.is_legacy_layout(),
            PLAYER_NAMED_INPUT,
            "custom input actions",
        ),
    ] {
        if required
            && !template
                .windows(marker.len())
                .any(|window| window == marker.as_bytes())
        {
            return Err(format!("Rebuild the player template for {feature}"));
        }
    }
    for (required, marker, _, feature) in input_source_requirements(project) {
        if required && !includes(marker) {
            return Err(format!("Rebuild the player template for {feature}"));
        }
    }
    if (project.settings.max_entities > 4096
        || project.settings.max_components > 64
        || project.settings.max_systems > 64)
        && !includes(PLAYER_SIZED_CAPACITY)
    {
        return Err("Rebuild the player template for expanded project capacities".into());
    }
    if project.scenes().flat_map(|s| &s.entities).any(|e| {
        e.animation_set.is_some()
            || e.audio_volume.is_some()
            || e.ui.as_ref().is_some_and(|u| u.pinned_gear.is_some())
    }) && !template
        .windows(PLAYER_ANIMATION_VOLUMES.len())
        .any(|w| w == PLAYER_ANIMATION_VOLUMES.as_bytes())
    {
        return Err("Rebuild the player template for animation sets and audio volumes".into());
    }
    if project
        .scenes()
        .any(|s| s.entities.iter().any(|e| e.camera.is_some()))
        && !template
            .windows(PLAYER_ENTITY_CAMERA.len())
            .any(|w| w == PLAYER_ENTITY_CAMERA.as_bytes())
    {
        return Err("Rebuild the player template for Camera2D entities".into());
    }
    if uses_camera_framing(project) && !template.windows(PLAYER_CAMERA_FRAMING.len())
        .any(|window| window == PLAYER_CAMERA_FRAMING.as_bytes())
    {
        return Err(format!("Rebuild the player template for advanced Camera2D framing ({PLAYER_CAMERA_FRAMING})"));
    }
    let authored = !project.flow.is_empty()
        || !project.scene.tile_clips.is_empty()
        || project.scene.entities.iter().any(|e| {
            e.visual
                .as_ref()
                .is_some_and(|v| v.animation.is_some() || v.material.is_some())
                || e.light.as_ref().is_some_and(|l| l.parallel_width.is_some())
                || e.sound.as_ref().is_some_and(|s| s.radius.is_some())
                || e.ui
                    .as_ref()
                    .is_some_and(|u| u.settings_button || u.english.is_some())
        });
    if authored
        && !template
            .windows(PLAYER_AUTHORING.len())
            .any(|w| w == PLAYER_AUTHORING.as_bytes())
    {
        return Err("Rebuild the player for scene graphs and authored 2D components".into());
    }
    if uses_particle_pools(project)
        && !template.windows(PLAYER_PARTICLE_POOLS.len()).any(|w| w == PLAYER_PARTICLE_POOLS.as_bytes())
    {
        return Err(format!("Rebuild the player template for particle pools ({PLAYER_PARTICLE_POOLS})"));
    }
    if project.scene.entities.iter().any(|e| {
        e.motion_clips().is_some()
            || (e.dash.is_some() && e.emitter.is_some())
            || e.dash.as_ref().is_some_and(|d| d.ribbon_color.is_some())
            || e.visual.as_ref().is_some_and(|v| v.flip_x)
    }) && !template
        .windows(PLAYER_MOTION.len())
        .any(|w| w == PLAYER_MOTION.as_bytes())
    {
        return Err("Rebuild the player for platformer animation and sprite mirroring".into());
    }
    if (project.scene.monochrome_materials
        || project.scene.entities.iter().any(|e| {
            e.visual.as_ref().is_some_and(|v| v.unlit)
                || e.light.as_ref().is_some_and(|l| l.beam_angle > 0.)
        }))
        && !template
            .windows(PLAYER_SPOTLIGHT.len())
            .any(|w| w == PLAYER_SPOTLIGHT.as_bytes())
    {
        return Err("Rebuild the player for directional lighting and monochrome materials".into());
    }
    if project
        .scene
        .entities
        .iter()
        .any(|e| e.physics_field.is_some_and(|f| f.water_jump_speed > 0.))
        && !template
            .windows(PLAYER_WATER_JUMP.len())
            .any(|w| w == PLAYER_WATER_JUMP.as_bytes())
    {
        return Err("Rebuild the player for water jumps".into());
    }
    if (project.scene.graphics.bloom
        || project.scene.entities.iter().any(|e| {
            e.water.is_some()
                || e.ui.as_ref().is_some_and(|ui| {
                    ui.toggle_effect == Some(crate::effects::GraphicsEffect::Bloom)
                })
        }))
        && !template
            .windows(PLAYER_WATER_OPTICS_BLOOM.len())
            .any(|w| w == PLAYER_WATER_OPTICS_BLOOM.as_bytes())
    {
        return Err("Rebuild the player for water optics and light-source bloom".into());
    }
    if (!project.scene.graphics.disabled()
        || project.scene.entities.iter().any(|e| {
            e.physics_field.is_some() || e.ui.as_ref().is_some_and(|u| u.toggle_effect.is_some())
        }))
        && !template
            .windows(PLAYER_LIGHT_FIELDS.len())
            .any(|w| w == PLAYER_LIGHT_FIELDS.as_bytes())
    {
        return Err("Rebuild the player for 2D lighting and physics fields".into());
    }
    if project
        .scenes()
        .any(|s| s.layers.iter().any(|l| l.grid.is_some()))
        && !template
            .windows(PLAYER_SPRITE_GRID.len())
            .any(|w| w == PLAYER_SPRITE_GRID.as_bytes())
    {
        return Err("Rebuild the player for sprite-derived tile grids".into());
    }
    if (!project.scene.tiles.is_empty()
        || !project.settings.bindings.is_default()
        || project.scene.entities.iter().any(|e| {
            e.dash.is_some() || e.light.is_some() || e.glow || e.water.is_some() || e.film_grain
        }))
        && !template
            .windows(PLAYER_MAP_FX_CAPABILITY.len())
            .any(|w| w == PLAYER_MAP_FX_CAPABILITY.as_bytes())
    {
        return Err("Rebuild the player for tile maps, input bindings and 2D effects".into());
    }
    if project.scene.entities.iter().any(|e| {
        e.player_controller
            .as_ref()
            .is_some_and(|c| c.platformer.is_some())
    }) && !template
        .windows(PLAYER_PLATFORMER_CAPABILITY.len())
        .any(|w| w == PLAYER_PLATFORMER_CAPABILITY.as_bytes())
    {
        return Err("Rebuild the player template for platformer support".into());
    }
    if project.scene.entities.iter().any(|e| e.sound.is_some())
        && !template
            .windows(PLAYER_SOUND_CAPABILITY.len())
            .any(|w| w == PLAYER_SOUND_CAPABILITY.as_bytes())
    {
        return Err("Rebuild the player template for Sound2D support".into());
    }
    if project
        .scene
        .entities
        .iter()
        .any(|e| e.ui.is_some() || e.group)
        && !template
            .windows(PLAYER_UI_GROUP_CAPABILITY.len())
            .any(|w| w == PLAYER_UI_GROUP_CAPABILITY.as_bytes())
    {
        return Err("This scene requires a player template with UI and group support.".into());
    }
    let extended = project.scene.entities.iter().any(|entity| {
        entity.player_controller.is_some()
            || entity.body.as_ref().is_some_and(|body| {
                body.initial_velocity != [0.; 2]
                    || body.angular_velocity != 0.
                    || body.linear_damping != 0.
                    || body.restitution != 0.
                    || body.friction != 0.
            })
    });
    let marker = PLAYER_RIGIDBODY_CAPABILITY.as_bytes();
    if extended && !template.windows(marker.len()).any(|bytes| bytes == marker) {
        return Err(
            "이 게임의 2DRigidbody 또는 플레이어 컨트롤러를 지원하는 플레이어 템플릿이 필요합니다."
                .into(),
        );
    }
    if (project.scene.player_camera.is_some()
        || project.scene.entities.iter().any(|e| e.parallax.is_some()))
        && !template
            .windows(PLAYER_FOLLOW_CAMERA.len())
            .any(|w| w == PLAYER_FOLLOW_CAMERA.as_bytes())
    {
        return Err("Rebuild the player for the follow camera and parallax layers".into());
    }
    if project
        .scene
        .entities
        .iter()
        .any(|e| e.visual.as_ref().is_some_and(|v| v.bounce_albedo.is_some()))
        && !template
            .windows(PLAYER_BOUNCE_MATERIAL.len())
            .any(|b| b == PLAYER_BOUNCE_MATERIAL.as_bytes())
    {
        return Err("Rebuild the player for indirect-light materials".into());
    }
    if project.scenes().any(|s| {
        s.entities.iter().any(|e| {
            e.ui.as_ref()
                .is_some_and(|ui| ui.settings_button || ui.kind == crate::UiKind::Panel)
        })
    }) && !template
        .windows(PLAYER_SETTINGS_PANEL.len())
        .any(|w| w == PLAYER_SETTINGS_PANEL.as_bytes())
    {
        return Err("Rebuild the player for live settings panels".into());
    }
    #[cfg(not(target_arch = "wasm32"))]
    if !project.rust_modules.is_empty()
        && !includes(PLAYER_SCRIPT_INPUT)
        && let Some(path) = input_script(project)
    {
        return Err(format!(
            "{path} requires {PLAYER_SCRIPT_INPUT}. Rebuild the player template for Rust input frame imports."
        ));
    }
    #[cfg(not(target_arch = "wasm32"))]
    if !includes(PLAYER_PHYSICS_TELEPORT)
        && let Some(path) = script_with_imports(project, crate::script_vm::requires_teleport_host)
    {
        return Err(format!(
            "{path} requires {PLAYER_PHYSICS_TELEPORT}. Rebuild the player template for kinematic teleport."
        ));
    }
    #[cfg(not(target_arch = "wasm32"))]
    if !includes(PLAYER_SCRIPT_RUMBLE)
        && let Some(path) = script_with_imports(project, crate::script_vm::requires_rumble_host)
    {
        return Err(format!(
            "{path} requires {PLAYER_SCRIPT_RUMBLE}. Rebuild the player template for controller output."
        ));
    }
    #[cfg(not(target_arch = "wasm32"))]
    if !includes(PLAYER_STRUCTURED_COMPONENT_FIELDS)
        && let Some(path) = script_with_imports(project, crate::script_vm::requires_component_fields_host)
    {
        return Err(format!(
            "{path} requires {PLAYER_STRUCTURED_COMPONENT_FIELDS}. Rebuild the player template for structured component fields."
        ));
    }
    #[cfg(not(target_arch = "wasm32"))]
    if !includes(PLAYER_GAMEPLAY_RULES)
        && project.rust_modules.values().any(|encoded| {
            STANDARD.decode(encoded).is_ok_and(|bytes| {
                crate::script_vm::requires_gameplay_host(&bytes)
            })
        })
    {
        return Err("Rebuild the player template for Rust gameplay imports".into());
    }
    #[cfg(not(target_arch = "wasm32"))]
    if !includes(PLAYER_LOGIC_GRAPHS) && project.rust_modules.values().any(|encoded| {
        STANDARD.decode(encoded).is_ok_and(|bytes| crate::script_vm::requires_record_host(&bytes))
    }) {
        return Err("Rebuild the player template for Rust game state imports".into());
    }
    #[cfg(not(target_arch = "wasm32"))]
    if !project.rust_modules.is_empty()
        && !includes(PLAYER_PHYSICS_DYNAMICS)
        && project.rust_modules.values().any(|encoded| {
            STANDARD.decode(encoded).is_ok_and(|bytes| crate::script_vm::requires_dynamics_host(&bytes))
        })
    {
        return Err("Rebuild the player template for Rust physics v2 dynamics imports".into());
    }
    #[cfg(not(target_arch = "wasm32"))]
    if !project.rust_modules.is_empty()
        && !includes(PLAYER_PHYSICS_QUERIES)
        && project.rust_modules.values().any(|encoded| {
            STANDARD.decode(encoded).is_ok_and(|bytes| {
                // The legacy fraction-only ray still has its original ABI.
                // It must use actual collider shapes when the game runs v2.
                crate::script_vm::requires_queries_host(&bytes)
                    || (project.settings.physics.version == crate::PhysicsVersion::V2
                        && crate::script_vm::imports_raycast(&bytes))
            })
        })
    {
        return Err("Rebuild the player template for Rust physics query imports".into());
    }
    #[cfg(not(target_arch = "wasm32"))]
    if !project.rust_modules.is_empty()
        && !includes(PLAYER_MULTI_OVERLAP)
        && project.rust_modules.values().any(|encoded| {
            STANDARD.decode(encoded).is_ok_and(|bytes| crate::script_vm::requires_multi_overlap_host(&bytes))
        })
    {
        return Err("Rebuild the player template for overlap_shape_into (MIR_MULTI_OVERLAP_1)".into());
    }
    Ok(())
}

/// Validate the Windows template before writing or replacing a game.
/// New SDK profiles require the x86-64 PE32+ executable header.
pub fn check_windows_player_template(template: &[u8], require_x64: bool) -> Result<(), String> {
    if template.len() < 64 || &template[..2] != b"MZ" {
        return Err("Player template is not a Windows executable".into());
    }
    let pe_offset = u32::from_le_bytes(template[60..64].try_into().unwrap()) as usize;
    if template.get(pe_offset..pe_offset.saturating_add(4)) != Some(b"PE\0\0") {
        return Err("Player template has no valid PE header".into());
    }
    if require_x64
        && (template.get(pe_offset + 4..pe_offset + 6) != Some(&[0x64, 0x86])
            || template.get(pe_offset + 24..pe_offset + 26) != Some(&[0x0b, 0x02])
            || template.get(pe_offset + 22).is_none_or(|flags| flags & 0x02 == 0)
            || template.get(pe_offset + 23).is_none_or(|flags| flags & 0x20 != 0))
    {
        return Err("The SDK requires a Windows x64 executable player".into());
    }
    if pe_certificate::certificate_start(&mut std::io::Cursor::new(template), template.len() as u64)?.is_some() {
        return Err("Use an unsigned player template and sign the finished game executable".into());
    }
    if read_embedded(&mut std::io::Cursor::new(template))?.is_some() {
        return Err("Player template already contains a game".into());
    }
    Ok(())
}

/// Appends a validated game to an unsigned Windows PE player template, as a tile archive when the player supports it, otherwise as JSON with a checksummed footer.
pub fn windows_game(template: &[u8], game: &GamePackage) -> Result<Vec<u8>, String> {
    game.validate()?;
    if (!game.textures.is_empty() || !game.atlas.is_empty())
        && !template
            .windows(PLAYER_TEXTURE_CAPABILITY.len())
            .any(|bytes| bytes == PLAYER_TEXTURE_CAPABILITY.as_bytes())
    {
        return Err(
            "Player template does not support PNG assets. Rebuild the player template.".into(),
        );
    }
    check_windows_player_template(template, false)?;
    check_player_features(template, &game.project)?;
    if let Some(archive) = native_tile_data(template, game)? {
        let mut result = Vec::with_capacity(template.len() + archive.len());
        result.extend_from_slice(template);
        result.extend_from_slice(&archive);
        return Ok(result);
    }
    let payload = game.to_json()?;
    let mut result = Vec::with_capacity(template.len() + payload.len() + FOOTER_BYTES as usize);
    result.extend_from_slice(template);
    result.extend_from_slice(&payload);
    result.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    result.extend_from_slice(&checksum(&payload).to_le_bytes());
    result.extend_from_slice(if game.has_assets() {
        MAGIC_V2
    } else {
        MAGIC
    });
    Ok(result)
}

/// Read only the footer and project, rather than loading the native executable into memory.
pub fn read_embedded<R: Read + Seek>(reader: &mut R) -> Result<Option<Project>, String> {
    Ok(read_game(reader)?.map(|game| game.project))
}

/// Reads the embedded game from a player executable, loading archived textures into memory; returns `None` when no game is embedded.
pub fn read_game<R: Read + Seek>(reader: &mut R) -> Result<Option<GamePackage>, String> {
    let end = payload_end(reader)?;
    if let Some((mut game, index)) = tile_archive::read_manifest(reader, end)? {
        for &id in index.ranges.keys() {
            game.textures
                .insert(id, STANDARD.encode(index.read(reader, id)?));
        }
        game.validate_playback()?;
        return Ok(Some(game));
    }
    read_legacy_game(reader, end)
}

fn payload_end(reader: &mut (impl Read + Seek)) -> Result<u64, String> {
    let size = reader.seek(SeekFrom::End(0)).map_err(|e| e.to_string())?;
    let Some(certificate) = pe_certificate::certificate_start(reader, size)? else {
        return Ok(size);
    };
    // Authenticode aligns the certificate table with up to seven zero bytes.
    let mut tail = [0; 23];
    reader.seek(SeekFrom::Start(certificate - tail.len() as u64)).map_err(|e| e.to_string())?;
    reader.read_exact(&mut tail).map_err(|e| e.to_string())?;
    for padding in 0..8 {
        let split = tail.len() - padding;
        if tail[split..].iter().any(|&byte| byte != 0) {
            break;
        }
        let magic = &tail[split - 16..split];
        if [MAGIC, MAGIC_V2, tile_archive::MAGIC, tile_archive::PLANES].iter().any(|expected| magic == *expected) {
            return Ok(certificate - padding as u64);
        }
    }
    Ok(certificate)
}

fn read_legacy_game<R: Read + Seek>(reader: &mut R, size: u64) -> Result<Option<GamePackage>, String> {
    if size < FOOTER_BYTES {
        return Ok(None);
    }
    reader
        .seek(SeekFrom::Start(size - FOOTER_BYTES))
        .map_err(|e| e.to_string())?;
    let mut footer = [0; FOOTER_BYTES as usize];
    reader.read_exact(&mut footer).map_err(|e| e.to_string())?;
    if &footer[16..] != MAGIC && &footer[16..] != MAGIC_V2 {
        return Ok(None);
    }
    let length = u64::from_le_bytes(footer[..8].try_into().unwrap());
    let expected = u64::from_le_bytes(footer[8..16].try_into().unwrap());
    let limit = if &footer[16..] == MAGIC {
        MAX_PROJECT_BYTES
    } else {
        MAX_PACKAGE_BYTES
    };
    if length == 0 || length > limit as u64 || length > size - FOOTER_BYTES {
        return Err("Invalid embedded game length".into());
    }
    reader
        .seek(SeekFrom::Start(size - FOOTER_BYTES - length))
        .map_err(|e| e.to_string())?;
    let mut payload = vec![0; length as usize];
    reader.read_exact(&mut payload).map_err(|e| e.to_string())?;
    if checksum(&payload) != expected {
        return Err("Embedded game is damaged (checksum mismatch)".into());
    }
    Ok(Some(GamePackage::from_json(&payload)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn component_pool_checks_reserved_prefab_instances_without_changing_source_limits() {
        let mut project = Project::new("Pool".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        project.components.insert("Health".into(), crate::ComponentDefinition {
            fields: Default::default(),
        });
        let mut entity = crate::Entity::sprite("Unit", [0.; 3], [1.; 3], [1.; 4]);
        entity.components.insert("Health".into(), Default::default());
        let id = uuid::Uuid::from_u128(42);
        project.prefabs.insert(id, crate::Prefab {
            id, name: "Unit".into(), max_instances: 3, entities: vec![entity],
        });
        for limit in [None, Some(4), Some(3), Some(2)] {
            project.settings.max_component_instances = limit.into_iter()
                .map(|limit| ("Health".to_owned(), limit)).collect();
            project.validate().unwrap();
            let mut game = GamePackage::new(project.clone());
            let result = game.record_pool_plan();
            assert_eq!(game.project.settings.max_component_instances, project.settings.max_component_instances);
            if limit == Some(2) {
                assert!(result.unwrap_err().contains("Health needs 3 reserved instances"));
                assert!(game.pool_plan().is_none());
                // Even a matching serialized plan cannot bypass the limit.
                game.pool_plan = Some(crate::scene_graph::PoolPlan::calculate(&game.project).unwrap());
                assert!(game.validate_playback().unwrap_err().contains("configured 2"));
            } else {
                result.unwrap();
                let reopened = GamePackage::from_json(&game.to_json().unwrap()).unwrap();
                assert_eq!(reopened.pool_plan(), game.pool_plan());
                assert_eq!(reopened.project.settings.max_component_instances, project.settings.max_component_instances);
            }
        }
    }

    #[test]
    fn released_game_formats_remain_readable() {
        let v1 = include_bytes!("../tests/fixtures/architecture-baseline/game-v1.footer");
        let game = read_game(&mut Cursor::new(v1)).unwrap().unwrap();
        assert_eq!(game.project.id, Uuid::from_u128(101));
        assert_eq!(game.project.scene.id, Uuid::from_u128(102));
        assert!(game.project.scene.entities.is_empty());
        game.validate().unwrap();

        let v2 = include_bytes!("../tests/fixtures/architecture-baseline/game-v2.json");
        let game = GamePackage::from_json(v2).unwrap();
        game.validate().unwrap();
        assert_eq!(game.project.id, Uuid::from_u128(101));
        let sprite = &game.project.scene.entities[0];
        assert_eq!(sprite.id, Uuid::from_u128(103));
        assert_eq!(
            sprite.visual.as_ref().unwrap().texture,
            Some(Uuid::from_u128(110))
        );
        assert_eq!(
            game.texture_bytes(Uuid::from_u128(110)).unwrap(),
            include_bytes!("../tests/fixtures/sprite.png")
        );
    }

    #[test]
    fn package_capacity_checks_world_and_definition_limits() {
        use crate::{ComponentDefinition, Entity, SystemDefinition};

        let defaults = Project::new("Limits".into(), "empty").unwrap();
        for mut project in [defaults.clone(), {
            let mut explicit = defaults;
            explicit.settings.max_entities = 4;
            explicit.settings.max_components = 4;
            explicit.settings.max_systems = 4;
            explicit
        }] {
            let (entities, components, systems) = (
                project.settings.max_entities,
                project.settings.max_components,
                project.settings.max_systems,
            );
            let path = "scripts/system.rs";
            project
                .scripts
                .insert(path.into(), "// system script".into());
            for offset in [-1isize, 0, 1] {
                let entities = entities.saturating_add_signed(offset);
                let components = components.saturating_add_signed(offset);
                let systems = systems.saturating_add_signed(offset);
                project.scene.entities = (0..entities)
                    .map(|_| Entity::empty("Slot", [0.; 3]))
                    .collect();
                project.components = (0..components)
                    .map(|i| {
                        (
                            format!("Type{i}"),
                            ComponentDefinition {
                                fields: Default::default(),
                            },
                        )
                    })
                    .collect();
                project.systems = (0..systems)
                    .map(|i| SystemDefinition {
                        name: format!("System{i}"),
                        script: path.into(),
                        query: vec!["Type0".into()],
                        enabled: false,
                        while_paused: false,
                    })
                    .collect();
                if offset <= 0 {
                    let mut game = GamePackage::new(project.clone());
                    game.record_pool_plan().unwrap();
                    let plan = game.pool_plan().unwrap();
                    assert_eq!(plan.peak_entity_slots, entities);
                    assert_eq!(plan.component_definitions, components);
                    assert_eq!(plan.system_definitions, systems);
                    assert_eq!(plan.system_instances_per_world, 0);
                    continue;
                }
                let error = GamePackage::new(project.clone())
                    .record_pool_plan()
                    .unwrap_err();
                assert!(error.contains("Entity capacity exceeded"), "{error}");
                project.scene.entities.pop();
                let error = GamePackage::new(project.clone())
                    .record_pool_plan()
                    .unwrap_err();
                assert!(
                    error.contains("Custom component/system capacity exceeded"),
                    "{error}"
                );
                project
                    .components
                    .remove(&format!("Type{}", components - 1));
                let error = GamePackage::new(project.clone())
                    .record_pool_plan()
                    .unwrap_err();
                assert!(
                    error.contains("Custom component/system capacity exceeded"),
                    "{error}"
                );
            }
        }
    }

    #[test]
    fn package_capacity_checks_independent_prefab_row_and_script_limits() {
        use crate::prefab::{MAX_PREFAB_INSTANCES, MAX_SPAWN_ROWS, MAX_SPAWN_SCRIPTS};

        for (limit, error_unit, script) in [
            (MAX_SPAWN_ROWS, "entity rows", None),
            (
                MAX_SPAWN_SCRIPTS,
                "script instances",
                Some("scripts/idle.rs"),
            ),
        ] {
            let mut project = Project::new("Prefab limits".into(), "empty").unwrap();
            if let Some(path) = script {
                project
                    .scripts
                    .insert(path.into(), "// entity script".into());
            }
            for delta in [-1isize, 0, 1] {
                let requested = limit.saturating_add_signed(delta);
                project.prefabs.clear();
                let max = usize::from(MAX_PREFAB_INSTANCES);
                for (i, start) in (0..requested).step_by(max).enumerate() {
                    let id = Uuid::new_v4();
                    let mut node = crate::Entity::empty("Unit", [0.; 3]);
                    node.script = script.map(str::to_owned);
                    project.prefabs.insert(
                        id,
                        crate::Prefab {
                            id,
                            name: format!("Unit{i}"),
                            entities: vec![node],
                            max_instances: (requested - start).min(max) as u16,
                        },
                    );
                }
                let mut game = GamePackage::new(project.clone());
                let result = game.record_pool_plan();
                if delta <= 0 {
                    result.unwrap();
                    let pools = &game.pool_plan().unwrap().scenes[&project.scene.id];
                    assert_eq!(pools.world_rows(), requested);
                    assert_eq!(
                        pools.entity_scripts,
                        if script.is_some() { requested } else { 0 }
                    );
                } else {
                    let error = result.unwrap_err();
                    assert!(
                        error.contains(&format!(
                            "reserve {requested} {error_unit}; the limit is {limit}"
                        )),
                        "{error}"
                    );
                }
            }
        }
    }

    #[test]
    fn template_rejects_a_project_above_its_explicit_build_limits() {
        let mut project = Project::new("Export".into(), "empty").unwrap();
        let template = v4(b"native MIR_CAPACITY_V1(4096,64,64)");
        for (name, limit, field) in [
            (
                "MIR_MAX_ENTITIES",
                4096,
                (|p: &mut Project| &mut p.settings.max_entities) as fn(&mut Project) -> &mut usize,
            ),
            ("MIR_MAX_COMPONENTS", 64, |p: &mut Project| {
                &mut p.settings.max_components
            }),
            ("MIR_MAX_SYSTEMS", 64, |p: &mut Project| {
                &mut p.settings.max_systems
            }),
        ] {
            project.settings.max_entities = 4096;
            project.settings.max_components = 64;
            project.settings.max_systems = 64;
            for requested in [limit - 1, limit, limit + 1] {
                *field(&mut project) = requested;
                let result = check_player_features(&template, &project);
                if requested <= limit {
                    result.unwrap();
                } else {
                    let error = result.unwrap_err();
                    assert!(
                        error.contains(&format!("{name}={limit}, project requests {requested}")),
                        "{error}"
                    );
                }
            }
        }
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn msdf_exports_reject_stale_player_templates() {
        let mut project = Project::new("MSDF capabilities".into(), "empty").unwrap();
        project.settings.ui_fonts = vec!["assets/font.ttf".into()];
        let old = format!("{PLAYER_UI_FONTS}");
        let current = format!("{old} {PLAYER_UI_MSDF}");
        assert!(check_player_features(&v4(old.as_bytes()), &project).unwrap_err().contains("MSDF"));
        check_player_features(&v4(current.as_bytes()), &project).unwrap();
        let old_wasm = wat::parse_str(format!(r#"(module (memory 1) (data (i32.const 0) "{old}") (func (export "ui_fonts_profile")))"#)).unwrap();
        let current_wasm = wat::parse_str(format!(r#"(module (memory 1) (data (i32.const 0) "{current}") (func (export "ui_fonts_profile")) (func (export "ui_msdf_profile")))"#)).unwrap();
        let old_glue = b"function ui_fonts_profile() {}";
        assert!(check_web_player_features(&project, &old_wasm, old_glue).unwrap_err().contains("MSDF"));
        let glue = b"function ui_fonts_profile() {} function ui_msdf_profile() {} set_ui_msdf(";
        check_web_player_features(&project, &current_wasm, glue).unwrap();
        assert!(check_web_player_features(&project, &current_wasm, b"function ui_fonts_profile() {} function ui_msdf_profile() {}").is_err());
    }

    #[test]
    fn custom_controls_and_large_worlds_require_compatible_player_templates() {
        let mut project = Project::new("Controls".into(), "empty").unwrap();
        project.settings.bindings.add("interact").unwrap();
        assert!(
            check_player_features(&v4(b"old"), &project)
                .unwrap_err()
                .contains("custom input actions")
        );
        project.settings.max_entities = 8192;
        let named = PLAYER_NAMED_INPUT.as_bytes();
        assert!(
            check_player_features(&v4(named), &project)
                .unwrap_err()
                .contains("expanded project capacities")
        );
        let supported =
            format!("{PLAYER_NAMED_INPUT} {PLAYER_SIZED_CAPACITY} {PLAYER_MAP_FX_CAPABILITY}");
        check_player_features(&v4(supported.as_bytes()), &project).unwrap();
        for (index, source) in [(0, "F1"), (2, "KeyE"), (0, "Pad:North"), (0, "Mouse:Right")] {
            let mut sources = project.clone();
            sources.settings.bindings.0[6].set_source(index, Some(source.into()));
            assert!(
                check_player_features(&v4(supported.as_bytes()), &sources)
                    .unwrap_err()
                    .contains("input sources")
            );
            let keys = format!("{supported} {PLAYER_INPUT_SOURCES}");
            let pad_or_mouse = source.contains(':');
            assert_eq!(
                check_player_features(&v4(keys.as_bytes()), &sources).is_err(),
                pad_or_mouse
            );
            let all = format!("{keys} {PLAYER_PAD_MOUSE_INPUT}");
            check_player_features(&v4(all.as_bytes()), &sources).unwrap();
        }
        let mut touch = project.clone();
        touch.settings.bindings.0[6].set_source(0, Some("Touch:Center".into()));
        let previous = format!("{supported} {PLAYER_INPUT_SOURCES} {PLAYER_PAD_MOUSE_INPUT}");
        assert!(check_player_features(&v4(previous.as_bytes()), &touch).unwrap_err().contains("touch input"));
        check_player_features(&v4(format!("{previous} {PLAYER_TOUCH_INPUT}").as_bytes()), &touch).unwrap();
    }

    #[test]
    fn edited_draw_layers_require_a_compatible_player() {
        let mut project = Project::new("Layers".into(), "empty").unwrap();
        assert!(check_player_features(&v4(b"old"), &project).is_ok());
        crate::tilemap::apply_2d_stack_order(&mut project.scene.layers);
        assert!(
            check_player_features(&v4(b"old"), &project)
                .unwrap_err()
                .contains("2D draw layers")
        );
        assert!(check_player_features(&v4(PLAYER_DRAW_LAYERS.as_bytes()), &project).is_ok());
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn web_export_packs_only_for_a_browser_player_that_loads_pages() {
        let browser = |exports: &str, marker: &str| {
            wat::parse_str(format!(
                r#"(module (memory 1) (data (i32.const 0) "{marker}") {exports})"#
            ))
            .unwrap()
        };
        let export = r#"(func (export "texture_atlas_profile"))"#;
        let glue = b"function texture_atlas_profile() {} viewport.set_atlas(a, t)";
        assert!(web_player_reads_atlas(&browser(export, PLAYER_TEXTURE_ATLAS), glue));
        assert!(!web_player_reads_atlas(&browser("", PLAYER_TEXTURE_ATLAS), glue));
        assert!(!web_player_reads_atlas(&browser(export, ""), glue));
        assert!(!web_player_reads_atlas(
            &browser(export, PLAYER_TEXTURE_ATLAS),
            b"function texture_atlas_profile() {}"
        ));
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn check_browser_profile(
        project: &Project,
        marker: &str,
        export: &str,
        glue: &[u8],
        stale_glue: &[u8],
    ) -> String {
        let browser = |exports: &str, marker: &str| {
            wat::parse_str(format!(
                r#"(module (memory 1) (data (i32.const 0) "{marker}") {exports})"#
            ))
            .unwrap()
        };
        let wasm = browser(export, marker);
        check_web_player_features(project, &wasm, glue).unwrap();
        // The marker, WebAssembly export and JavaScript binding are all required.
        for stale in [browser("", marker), browser(export, "")] {
            let error = check_web_player_features(project, &stale, glue).unwrap_err();
            assert!(error.contains(marker), "{error}");
        }
        let error = check_web_player_features(project, &wasm, stale_glue).unwrap_err();
        assert!(error.contains(marker), "{error}");
        error
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn assigned_local_pads_require_matching_player_profiles() {
        let mut project = Project::new("Pads".into(), "starter-2d").unwrap();
        let controller = project.scene.entities[0].player_controller.as_mut().unwrap();
        controller.pad_slot = Some(0);
        assert!(check_web_player_features(&project, b"legacy", b"legacy")
            .unwrap_err().contains(PLAYER_LOCAL_PAD_SLOTS));
        let wasm = wat::parse_str(format!(
            r#"(module (memory 1) (data (i32.const 0) "{PLAYER_LOCAL_PAD_SLOTS}")
                (func (export "local_pad_slots_profile")))"#
        )).unwrap();
        check_web_player_features(&project, &wasm, b"function local_pad_slots_profile()").unwrap();
        assert!(check_web_player_features(&project, &wasm, b"old glue").is_err());
        let legacy = format!("{PLAYER_PACKAGE_V4} {PLAYER_RIGIDBODY_CAPABILITY}");
        let error = check_player_features(legacy.as_bytes(), &project).unwrap_err();
        assert!(error.contains("assigned local gamepad slots"), "{error}");
        let current = format!("{legacy} {PLAYER_LOCAL_PAD_SLOTS}");
        check_player_features(current.as_bytes(), &project).unwrap();
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn web_input_sources_require_matching_capabilities() {
        let plain = Project::new("Web input".into(), "empty").unwrap();
        check_web_player_features(&plain, b"legacy", b"legacy").unwrap();
        let profiles = [
            (PLAYER_INPUT_SOURCES, "input_sources_profile"),
            (PLAYER_PAD_MOUSE_INPUT, "pad_mouse_input_profile"),
            (PLAYER_TOUCH_INPUT, "touch_input_profile"),
        ];
        // Test legacy-named actions, extra slots, extended keys, pad axes/buttons,
        // mouse, touch, and a custom deadzone with no special binding.
        let mut named = plain.clone();
        named.settings.bindings.add("interact").unwrap();
        check_web_player_features(&named, b"legacy", b"legacy").unwrap();
        for (slot, source, deadzone, required) in [
            (2, "KeyE", 500, 0b001),
            (0, "F1", 500, 0b001),
            (0, "Pad:North", 500, 0b011),
            (0, "PadAxis:LeftStickX+", 500, 0b011),
            (0, "Mouse:Right", 500, 0b011),
            (0, "Touch:Center", 500, 0b101),
            (0, "KeyQ", 250, 0b011),
        ] {
            let mut project = named.clone();
            let row = &mut project.settings.bindings.0[6];
            row.set_source(slot, Some(source.into()));
            row.deadzone = deadzone;
            project.validate().unwrap();

            let browser = |skip: Option<(usize, usize)>| {
                let mut exports = String::new();
                let mut glue = String::new();
                let mut data = String::new();
                for (index, (marker, name)) in profiles.iter().enumerate() {
                    if required & (1 << index) == 0 {
                        continue;
                    }
                    if skip != Some((index, 0)) {
                        data.push_str(marker);
                        data.push(' ');
                    }
                    if skip != Some((index, 1)) {
                        exports.push_str(&format!(r#"(func (export "{name}"))"#));
                    }
                    if skip != Some((index, 2)) {
                        glue.push_str(&format!("export function {name}() {{}} "));
                    }
                }
                let wasm = wat::parse_str(format!(
                    r#"(module (memory 1) (data (i32.const 0) "{data}") {exports})"#
                )).unwrap();
                (wasm, glue)
            };
            let (wasm, glue) = browser(None);
            check_web_player_features(&project, &wasm, glue.as_bytes()).unwrap();
            for (index, (marker, _)) in profiles.iter().enumerate() {
                if required & (1 << index) == 0 {
                    continue;
                }
                for missing in 0..3 {
                    let (wasm, glue) = browser(Some((index, missing)));
                    let error = check_web_player_features(&project, &wasm, glue.as_bytes())
                        .unwrap_err();
                    assert!(error.contains(marker), "{source}: {error}");
                }
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn live_viewport_textures_need_matching_player_capabilities() {
        let mut project = Project::new("Live viewport".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let mut camera = crate::Entity::empty("Camera", [0.; 3]);
        camera.camera = Some(crate::camera::Camera2D::default());
        let mut sprite = crate::Entity::sprite("Monitor", [0.; 3], [1.; 3], [1.; 4]);
        sprite.visual.as_mut().unwrap().viewport_texture = Some(camera.id);
        project.scene.entities.extend([camera, sprite]);
        project.validate().unwrap();
        assert!(check_player_features(&v4(PLAYER_ENTITY_CAMERA.as_bytes()), &project)
            .unwrap_err().contains(PLAYER_VIEWPORT_TEXTURE));
        let native = format!("{PLAYER_ENTITY_CAMERA} {PLAYER_VIEWPORT_TEXTURE}");
        check_player_features(&v4(native.as_bytes()), &project).unwrap();
        check_browser_profile(
            &project, PLAYER_VIEWPORT_TEXTURE, r#"(func (export "viewport_texture_profile"))"#,
            b"export function viewport_texture_profile() {}", b"legacy",
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn layered_scene_content_requires_the_scene_world_player_capability() {
        let mut project = Project::new("Scene world".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let mut camera = crate::Entity::empty("Camera", [0.; 3]);
        camera.camera = Some(crate::camera::Camera2D::default());
        project.scene.entities.push(camera);
        let native = PLAYER_ENTITY_CAMERA;
        check_player_features(&v4(native.as_bytes()), &project).unwrap();
        check_web_player_features(&project, b"legacy", b"legacy").unwrap();

        project.scene.entities[0].gameplay.persist = true;
        project.validate().unwrap();
        assert!(check_player_features(&v4(native.as_bytes()), &project).unwrap_err()
            .contains("layered scene content and cross-scene authored targets"));
        let current = format!("{native} {PLAYER_SCENE_WORLD_TARGETS} {PLAYER_GAMEPLAY_RULES}");
        check_player_features(&v4(current.as_bytes()), &project).unwrap();
        check_browser_profile(
            &project, PLAYER_SCENE_WORLD_TARGETS, r#"(func (export "scene_world_targets_profile"))"#,
            b"export function scene_world_targets_profile() {}", b"legacy",
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn authored_event_assets_and_templates_cover_the_payload() {
        use serde_json::json;

        let mut project = Project::new("Authored event assets".into(), "empty").unwrap();
        let texture = Uuid::from_u128(75);
        let png = include_bytes!("../tests/fixtures/sprite.png");
        project.textures.insert(
            texture,
            crate::texture::TextureAsset::from_png("sprite.png".into(), png).unwrap(),
        );
        project.events.insert("ring".into(), serde_json::from_value(json!({"fields": {
            "icon": {"type": "asset", "asset": "texture", "default": null},
            "clip": {"type": "asset", "asset": "sound", "default": null},
        }})).unwrap());
        let native = format!("{PLAYER_DIRECTOR_SEQUENCES} {PLAYER_AUTHORING}");
        check_player_features(&v4(native.as_bytes()), &project).unwrap();
        check_web_player_features(&project, b"legacy", b"legacy").unwrap();

        project.scene.sequences.push(serde_json::from_value(json!({
            "id": Uuid::new_v4(), "name": "Ring", "trigger": {"kind": "scene_started"},
            "cues": [{"id": Uuid::new_v4(), "tick": 0, "action": {
                "kind": "emit_user_event", "event": "ring",
                "payload": {"icon": texture, "clip": "sounds/bell.wav"}
            }}]
        })).unwrap());
        project.validate().unwrap();
        assert_eq!(project.render_texture_ids().into_iter().collect::<Vec<_>>(), [texture]);
        let mut sounds = Vec::new();
        visit_scene_sound_paths(&project, &project.scene, |path| sounds.push(path));
        assert_eq!(sounds, ["sounds/bell.wav"]);
        let error = check_player_features(&v4(native.as_bytes()), &project).unwrap_err();
        assert!(error.contains("events sent from scene rules or logic graphs"), "{error}");
        check_player_features(&v4(format!("{native} {PLAYER_AUTHORED_EVENTS}").as_bytes()), &project).unwrap();
        check_browser_profile(
            &project, PLAYER_AUTHORED_EVENTS, r#"(func (export "authored_events_profile"))"#,
            b"export function authored_events_profile() {}", b"legacy",
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn user_event_list_declarations_and_guest_imports_require_matching_players() {
        use serde_json::json;
        let mut project = Project::new("User event lists".into(), "empty").unwrap();
        check_player_features(&v4(b"legacy"), &project).unwrap();
        project.events.insert("track".into(), serde_json::from_value(json!({"fields": {
            "effects": {"type": "list", "max": 4, "item": {"type": "asset", "asset": "sound"}},
        }})).unwrap());
        project.validate().unwrap();
        let error = check_player_features(&v4(b"legacy"), &project).unwrap_err();
        assert!(error.contains("user event list fields"), "{error}");
        check_player_features(&v4(PLAYER_USER_EVENT_LISTS.as_bytes()), &project).unwrap();
        check_browser_profile(
            &project, PLAYER_USER_EVENT_LISTS, r#"(func (export "user_event_lists_profile"))"#,
            b"export function user_event_lists_profile() {}", b"legacy",
        );
        let path = "scripts/listener.rs";
        project.events.clear();
        let wasm = wat::parse_str(r#"(module
            (import "mir_v1" "event_user_list_len" (func (param i32 i32 i32) (result i32))))"#).unwrap();
        project.rust_modules.insert(path.into(), STANDARD.encode(wasm));
        let error = check_player_features(&v4(PLAYER_RUST_SCRIPTS.as_bytes()), &project).unwrap_err();
        assert!(error.contains("user event list fields"), "{error}");
        assert!(check_web_player_features(&project, b"legacy", b"legacy")
            .unwrap_err().contains(PLAYER_USER_EVENT_LISTS));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn former_user_event_names_require_matching_players() {
        let mut project = Project::new("Event aliases".into(), "empty").unwrap();
        project.events.insert("chime".into(), crate::EventDefinition {
            aliases: ["bell".into()].into_iter().collect(),
            ..Default::default()
        });
        let error = check_player_features(&v4(b"legacy"), &project).unwrap_err();
        assert!(error.contains("renamed user events"), "{error}");
        check_player_features(&v4(PLAYER_USER_EVENT_ALIASES.as_bytes()), &project).unwrap();
        check_browser_profile(
            &project, PLAYER_USER_EVENT_ALIASES, r#"(func (export "user_event_aliases_profile"))"#,
            b"export function user_event_aliases_profile() {}", b"legacy",
        );
        project.events.insert("bell".into(), Default::default());
        assert!(project.validate().unwrap_err().contains("conflicts with another event"));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn texture_regions_require_matching_native_and_browser_players_without_scripts() {
        use crate::texture::{SpriteSheet, TextureAsset, TextureRegion};

        let mut project = Project::new("Regions".into(), "empty").unwrap();
        let texture = Uuid::from_u128(75);
        let png = include_bytes!("../tests/fixtures/sprite.png");
        project.textures.insert(
            texture,
            TextureAsset::from_png("sprite.png".into(), png).unwrap(),
        );
        let old = template();
        check_player_features(&old, &project).unwrap();
        check_web_player_features(&project, b"legacy", b"legacy").unwrap();

        let region = TextureRegion {
            x: 1,
            y: 0,
            width: 1,
            height: 2,
        };
        let needs_regions = |project: &Project| {
            assert!(
                check_player_features(&old, project)
                    .unwrap_err()
                    .contains(PLAYER_TEXTURE_REGIONS)
            );
            assert!(
                check_web_player_features(project, b"legacy", b"legacy")
                    .unwrap_err()
                    .contains(PLAYER_TEXTURE_REGIONS)
            );
        };
        project.sprite_sheets.insert(
            texture,
            SpriteSheet::Grid {
                columns: 2,
                rows: 1,
            },
        );
        needs_regions(&project);
        project.sprite_sheets.clear();

        let mut later = Project::new("Later".into(), "empty").unwrap().scene;
        later.tiles.push(crate::tilemap::Tile {
            layer: crate::tilemap::Layer::Ground,
            cell: [0, 0],
            texture: Some(texture),
            region: Some(region),
        });
        project.flow.scenes.push(later);
        needs_regions(&project);
        project.flow.scenes.clear();

        let mut sprite = crate::Entity::sprite("Cut", [0.; 3], [1.; 3], [1.; 4]);
        let visual = sprite.visual.as_mut().unwrap();
        visual.texture = Some(texture);
        visual.region = Some(region);
        let id = Uuid::from_u128(76);
        project.prefabs.insert(
            id,
            crate::Prefab {
                id,
                name: "Cut".into(),
                max_instances: 1,
                entities: vec![sprite.clone()],
            },
        );
        needs_regions(&project);
        project.prefabs.clear();
        project.scene.entities.push(sprite);
        needs_regions(&project);

        let mut game = GamePackage::new(project.clone());
        game.textures.insert(texture, STANDARD.encode(png));
        let mut current = old;
        current.extend_from_slice(PLAYER_TEXTURE_REGIONS.as_bytes());
        let packaged = windows_game(&current, &game).unwrap();
        let loaded = read_game(&mut Cursor::new(packaged)).unwrap().unwrap();
        assert_eq!(loaded.project, project);

        check_browser_profile(
            &project,
            PLAYER_TEXTURE_REGIONS,
            r#"(func (export "texture_regions_profile"))"#,
            b"export function texture_regions_profile(){}",
            b"export function old_texture_regions_profile(){}",
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn sprite_styles_in_any_scene_or_spawnable_prefab_need_a_player_that_draws_them() {
        let mut project = Project::new("Styles".into(), "empty").unwrap();
        let old = template();
        check_player_features(&old, &project).unwrap();
        check_web_player_features(&project, b"legacy", b"legacy").unwrap();
        let mut sprite = crate::Entity::sprite("Sign", [0.; 3], [1.; 3], [1.; 4]);
        sprite.visual.as_mut().unwrap().pivot = [0.5, 1.];
        let id = Uuid::from_u128(77);
        project.prefabs.insert(
            id,
            crate::Prefab { id, name: "Sign".into(), max_instances: 1, entities: vec![sprite.clone()] },
        );
        let mut later = Project::new("Later".into(), "empty").unwrap().scene;
        sprite.visual.as_mut().unwrap().pivot = [0.5; 2];
        sprite.visual.as_mut().unwrap().flip_y = true;
        later.entities.push(sprite);
        for prefab in [true, false] {
            let mut project = project.clone();
            if prefab {
                assert!(project.prefabs[&id].spawnable());
            } else {
                project.prefabs.clear();
                project.flow.scenes.push(later.clone());
            }
            let error = check_player_features(&old, &project).unwrap_err();
            assert!(error.contains(PLAYER_SPRITE_STYLES), "{error}");
            let current = [&old, PLAYER_SPRITE_STYLES.as_bytes(), b" ", PLAYER_AUTHORING.as_bytes()].concat();
            check_player_features(&current, &project).unwrap();
            check_browser_profile(
                &project,
                PLAYER_SPRITE_STYLES,
                r#"(func (export "sprite_styles_profile"))"#,
                b"export function sprite_styles_profile(){}",
                b"export function old_sprite_styles_profile(){}",
            );
        }
        // A Y-sorted layer or an order in layer needs the same player.
        let mut layered = Project::new("Layered".into(), "empty").unwrap();
        layered.scene.layers[0].y_sort = true;
        assert!(check_player_features(&old, &layered).unwrap_err().contains(PLAYER_SPRITE_STYLES));
        let mut ordered = Project::new("Ordered".into(), "empty").unwrap();
        let mut sprite = crate::Entity::sprite("Sign", [0.; 3], [1.; 3], [1.; 4]);
        sprite.visual.as_mut().unwrap().sort_order = -3;
        ordered.scene.entities.push(sprite);
        assert!(check_player_features(&old, &ordered).unwrap_err().contains(PLAYER_SPRITE_STYLES));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn vector_paths_require_native_and_web_reader_support() {
        let project = crate::vector_path::tests::artwork();
        let old = [
            &template()[..],
            PLAYER_DRAW_LAYERS.as_bytes(),
            PLAYER_SPOTLIGHT.as_bytes(),
            PLAYER_PLANAR_SHAPES.as_bytes(),
        ].concat();
        assert!(check_player_features(&old, &project).unwrap_err().contains(PLAYER_VECTOR_PATHS));
        check_player_features(&[old.as_slice(), PLAYER_VECTOR_PATHS.as_bytes()].concat(), &project).unwrap();
        check_browser_profile(
            &project, PLAYER_VECTOR_PATHS,
            r#"(func (export "vector_paths_profile"))"#,
            b"export function vector_paths_profile(){}",
            b"export function old_vector_paths_profile(){}",
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn planar_shapes_require_compatible_export_readers() {
        let mut project = Project::new("Circle".into(), "empty").unwrap();
        let mut entity = crate::Entity::sprite("Circle", [0.;3], [1.;3], [1.;4]);
        entity.visual.as_mut().unwrap().shape = crate::Shape::Circle { radius: 1. };
        project.scene.entities.push(entity);
        let old = template();
        let error = check_player_features(&old, &project).unwrap_err();
        assert!(error.contains(PLAYER_PLANAR_SHAPES), "{error}");
        let current = [&old, PLAYER_PLANAR_SHAPES.as_bytes()].concat();
        check_player_features(&current, &project).unwrap();
        check_browser_profile(
            &project,
            PLAYER_PLANAR_SHAPES,
            r#"(func (export "planar_shapes_profile"))"#,
            b"export function planar_shapes_profile(){}",
            b"export function old_planar_shapes_profile(){}",
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn kinematic_teleport_requires_updated_players() {
        let mut project = Project::new("Teleport".into(), "empty").unwrap();
        project.settings.physics.version = crate::PhysicsVersion::V2;
        let module = wat::parse_str(r#"(module
            (import "mir_v2" "teleport_kinematic" (func (param i64 i64 f32 f32 f32))))"#).unwrap();
        project.rust_modules.insert("scripts/teleport.rs".into(), STANDARD.encode(module));
        let old = v4(format!("{PLAYER_RUST_SCRIPTS} {PLAYER_PHYSICS_V2}").as_bytes());
        assert!(check_player_features(&old, &project).unwrap_err().contains(PLAYER_PHYSICS_TELEPORT));
        let current = [&old, PLAYER_PHYSICS_TELEPORT.as_bytes()].concat();
        check_player_features(&current, &project).unwrap();
        check_browser_profile(
            &project, PLAYER_PHYSICS_TELEPORT, r#"(func (export "physics_teleport_profile"))"#,
            b"export function physics_teleport_profile(){}",
            b"export function old_physics_teleport_profile(){}",
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn particle_pools_require_the_matching_native_and_web_sidecar_protocol() {
        let mut project = Project::new("Particles".into(), "empty").unwrap();
        let mut emitter = crate::Entity::sprite("Source", [0.;3], [1.;3], [1.;4]);
        emitter.emitter = Some(crate::Emitter::default());
        project.scene.entities.push(emitter);
        let legacy = v4(PLAYER_MAP_FX_CAPABILITY.as_bytes());
        check_player_features(&legacy, &project).unwrap();
        check_web_player_features(&project, b"legacy", b"legacy").unwrap();
        project.scene.entities[0].emitter.as_mut().unwrap().system = Some(Default::default());
        assert!(check_player_features(&legacy, &project).unwrap_err().contains(PLAYER_PARTICLE_POOLS));
        let native = v4(format!("{PLAYER_PARTICLE_POOLS} {PLAYER_MAP_FX_CAPABILITY}").as_bytes());
        check_player_features(&native, &project).unwrap();
        let export = r#"(func (export "particle_pools_profile"))"#;
        let glue = b"function particle_pools_profile() {} particle_draws_json() {} render_with_particles() {}";
        check_browser_profile(&project, PLAYER_PARTICLE_POOLS, export, glue,
            b"function particle_pools_profile() {} particle_draws_json() {}");
        check_browser_profile(&project, PLAYER_PARTICLE_POOLS, export, glue,
            b"function particle_pools_profile() {} render_with_particles() {}");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn camera_framing_requires_a_matching_web_player() {
        let mut project = Project::new("Camera framing".into(), "empty").unwrap();
        let mut camera = crate::Entity::empty("Camera", [0.;3]);
        camera.camera = Some(Default::default());
        project.scene.entities.push(camera);
        check_web_player_features(&project, b"legacy", b"legacy").unwrap();
        project.scene.entities[0].camera.as_mut().unwrap().framing.rotation = 1.;
        check_browser_profile(&project, PLAYER_CAMERA_FRAMING,
            r#"(func (export "camera_framing_profile"))"#,
            b"function camera_framing_profile() {}", b"legacy");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn relief_defaults_preserve_legacy_files_and_new_profiles_are_explicit() {
        use crate::{authoring::Material2D, effects::Light2D};
        let mut project = Project::new("Relief profile".into(), "empty").unwrap();
        let surface = serde_json::from_str::<Material2D>("{}").unwrap();
        assert_eq!(surface, Material2D::default());
        let serialized = serde_json::to_value(surface).unwrap();
        for key in ["height_map", "height_strength", "normal_strength"] {
            assert!(serialized.get(key).is_none());
        }
        let light = serde_json::from_str::<Light2D>(r#"{"radius":5,"color":[1,1,1,1]}"#).unwrap();
        assert_eq!(light.height, 1.);
        assert!(serde_json::to_value(&light).unwrap().get("height").is_none());
        let mut lamp = crate::Entity::empty("Lamp", [0.; 3]);
        lamp.light = Some(light);
        project.scene.entities.push(lamp);
        let legacy = v4(PLAYER_MAP_FX_CAPABILITY.as_bytes());
        check_player_features(&legacy, &project).unwrap();
        check_web_player_features(&project, b"legacy", b"legacy").unwrap();
        project.scene.entities.last_mut().unwrap().light.as_mut().unwrap().height = 2.;
        assert!(check_player_features(&legacy, &project).unwrap_err().contains(PLAYER_PBR_RELIEF));
        check_player_features(&v4(format!("{PLAYER_PBR_RELIEF} {PLAYER_MAP_FX_CAPABILITY}").as_bytes()), &project).unwrap();
        check_browser_profile(&project, PLAYER_PBR_RELIEF,
            r#"(func (export "pbr_relief_profile"))"#,
            b"function pbr_relief_profile() {}", b"legacy");
        project.scene.entities.last_mut().unwrap().light.as_mut().unwrap().height = 0.;
        assert!(project.validate().unwrap_err().contains("Invalid 2D light"));
    }

    #[test]
    fn relief_texture_is_validated_and_excluded_from_atlas() {
        use crate::{authoring::Material2D, texture::{DecodedTexture, TextureAsset, encode_png}};
        let mut project = Project::new("Relief map".into(), "empty").unwrap();
        let [base, height, plain] = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
        let png = encode_png(&DecodedTexture { width: 1, height: 1, rgba: vec![128; 4] }).unwrap();
        for id in [base, height, plain] {
            project.textures.insert(id, TextureAsset::from_png(id.to_string(), &png).unwrap());
        }
        let mut sprite = crate::Entity::sprite("Mapped", [0.; 3], [1.; 3], [1.; 4]);
        let visual = sprite.visual.as_mut().unwrap();
        visual.texture = Some(base);
        visual.material = Some(Material2D { height_map: Some(height), ..Default::default() });
        let mut plain_sprite = crate::Entity::sprite("Plain", [1., 0., 0.], [1.; 3], [1.; 4]);
        plain_sprite.visual.as_mut().unwrap().texture = Some(plain);
        project.scene.entities = vec![sprite, plain_sprite];
        project.validate().unwrap();
        assert!(project.render_texture_ids().contains(&height));
        let candidates = atlas::atlas_candidates(&project);
        assert!(candidates.contains(&plain) && !candidates.contains(&base) && !candidates.contains(&height));
        project.scene.entities[0].visual.as_mut().unwrap().material.as_mut().unwrap().height_strength = 4.01;
        assert!(project.validate().is_err());
        project.scene.entities[0].visual.as_mut().unwrap().material.as_mut().unwrap().height_strength = 1.;
        project.textures.remove(&height);
        assert!(project.validate().is_err());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn camera_effects_require_matching_native_and_browser_players() {
        let mut project = Project::new("Camera filter".into(), "empty").unwrap();
        let legacy = v4(PLAYER_RUST_SCRIPTS.as_bytes());
        check_player_features(&legacy, &project).unwrap();
        let current = v4(format!("{PLAYER_RUST_SCRIPTS} {PLAYER_CAMERA_EFFECTS} {PLAYER_ENTITY_CAMERA}").as_bytes());
        let module = wat::parse_str(r#"(module
            (import "mir_v2" "camera_set_effects" (func (param i64 i64 f32 f32 f32 f32 i32))))"#).unwrap();
        project.rust_modules.insert("scripts/camera.rs".into(), STANDARD.encode(module));
        let mut scripted = crate::Entity::empty("Effect script", [0.; 3]);
        scripted.script = Some("scripts/camera.rs".into());
        project.scene.entities.push(scripted);
        assert!(check_player_features(&legacy, &project).unwrap_err().contains(PLAYER_CAMERA_EFFECTS));
        check_player_features(&current, &project).unwrap();
        assert!(PlayerProfile { post_filters: false, native_audio: false }.check(&project)
            .unwrap_err().contains("scripts/camera.rs"));
        check_browser_profile(
            &project, PLAYER_CAMERA_EFFECTS, r#"(func (export "camera_effects_profile"))"#,
            b"export function camera_effects_profile(){}",
            b"",
        );
        project.scene.entities.clear();
        check_player_features(&legacy, &project).unwrap();
        project.rust_modules.clear();
        let mut camera = crate::Entity::empty("Camera", [0.; 3]);
        camera.camera = Some(crate::camera::Camera2D { effects: crate::camera::CameraEffects {
            exposure_ev: 1., ..Default::default()
        }, ..Default::default() });
        project.scene.name = "QA effects scene".into();
        project.scene.entities.push(camera);
        let expected = "Scene 'QA effects scene'";
        let native = check_player_features(&legacy, &project).unwrap_err();
        assert!(native.contains(expected) && native.contains(PLAYER_CAMERA_EFFECTS), "{native}");
        let web = check_browser_profile(
            &project, PLAYER_CAMERA_EFFECTS, r#"(func (export "camera_effects_profile"))"#,
            b"export function camera_effects_profile(){}", b"",
        );
        assert!(web.contains(expected), "{web}");
        let disabled = PlayerProfile { post_filters: false, native_audio: false }.check(&project).unwrap_err();
        assert!(disabled.contains(expected), "{disabled}");
        check_player_features(&current, &project).unwrap();
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn script_rumble_requires_updated_players_without_requiring_device_reads() {
        let mut project = Project::new("Rumble".into(), "empty").unwrap();
        let module = wat::parse_str(r#"(module
            (import "mir_v2" "rumble" (func (param i32 f32 f32 i32) (result i32))))"#).unwrap();
        project.rust_modules.insert("scripts/rumble.rs".into(), STANDARD.encode(module));
        let old = v4(PLAYER_RUST_SCRIPTS.as_bytes());
        assert!(check_player_features(&old, &project).unwrap_err().contains(PLAYER_SCRIPT_RUMBLE));
        let current = v4(format!("{PLAYER_RUST_SCRIPTS} {PLAYER_SCRIPT_RUMBLE}").as_bytes());
        check_player_features(&current, &project).unwrap();
        check_browser_profile(
            &project, PLAYER_SCRIPT_RUMBLE, r#"(func (export "script_rumble_profile"))"#,
            b"export function script_rumble_profile(){} class PlaySession { take_rumble_requests(){} }",
            b"export function script_rumble_profile(){}",
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn script_input_profile_follows_compiled_imports_even_with_default_bindings() {
        let mut project = Project::new("Script input".into(), "empty").unwrap();
        let old = v4(format!("{PLAYER_RUST_SCRIPTS} {PLAYER_TOUCH_INPUT}").as_bytes());
        let path = "scripts/controls.rs";
        let legacy = wat::parse_str(
            r#"(module
            (import "mir_v2" "scene_time" (func (result f32)))
            (memory 1)
            (data (i32.const 0) "mir_v2 input_action"))"#,
        )
        .unwrap();
        project
            .rust_modules
            .insert(path.into(), STANDARD.encode(legacy));
        check_player_features(&old, &project).unwrap();
        check_web_player_features(&project, b"\0asm", b"legacy").unwrap();

        let module = wat::parse_str(
            r#"(module
            (import "mir_v2" "input_action" (func (param i32 i32 i32) (result f32))))"#,
        )
        .unwrap();
        project
            .rust_modules
            .insert(path.into(), STANDARD.encode(module));
        let error = check_player_features(&old, &project).unwrap_err();
        assert!(
            error.contains(path) && error.contains(PLAYER_SCRIPT_INPUT),
            "{error}"
        );
        let current = v4(format!("{PLAYER_RUST_SCRIPTS} {PLAYER_SCRIPT_INPUT}").as_bytes());
        check_player_features(&current, &project).unwrap();

        let error = check_browser_profile(
            &project,
            PLAYER_SCRIPT_INPUT,
            r#"(func (export "script_input_profile"))"#,
            b"export function script_input_profile(){} class PlaySession { advance_frame(){} }",
            b"class PlaySession { advance_frame(){} }",
        );
        assert!(
            error.contains(path) && error.contains("build-web.sh"),
            "{error}"
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn structured_component_imports_require_matching_player_templates() {
        let mut project = Project::new("Component fields".into(), "empty").unwrap();
        let path = "scripts/fields.rs";
        project.scripts.insert(path.into(), "pub fn on_start(_: &mut Game) {}".into());
        let module = wat::parse_str(r#"(module
            (import "mir_v2" "field_list_len" (func (param i64 i64 i32 i32 i32 i32) (result i32))))"#).unwrap();
        project.rust_modules.insert(path.into(), STANDARD.encode(module));
        let error = check_player_features(&v4(PLAYER_RUST_SCRIPTS.as_bytes()), &project).unwrap_err();
        assert!(error.contains(path) && error.contains(PLAYER_STRUCTURED_COMPONENT_FIELDS));
        let current = format!("{PLAYER_RUST_SCRIPTS} {PLAYER_STRUCTURED_COMPONENT_FIELDS}");
        check_player_features(&v4(current.as_bytes()), &project).unwrap();
        let error = check_browser_profile(
            &project, PLAYER_STRUCTURED_COMPONENT_FIELDS,
            r#"(func (export "structured_component_fields_profile"))"#,
            b"export function structured_component_fields_profile() {}", b"legacy",
        );
        assert!(error.contains(path) && error.contains(PLAYER_STRUCTURED_COMPONENT_FIELDS));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn world_query_imports_require_a_compatible_player_without_authored_rules() {
        let mut project = Project::new("World query".into(), "empty").unwrap();
        let script = "scripts/query.rs".to_owned();
        let legacy_module = wat::parse_str(r#"(module (import "mir_v1" "state" (func)))"#).unwrap();
        project.rust_modules.insert(script.clone(), STANDARD.encode(legacy_module));
        check_player_features(&v4(PLAYER_RUST_SCRIPTS.as_bytes()), &project).unwrap();

        let query_module = wat::parse_str(
            r#"(module (import "mir_v1" "game_position" (func (param i64 i64 i32) (result f32))))"#,
        )
        .unwrap();
        project
            .rust_modules
            .insert(script, STANDARD.encode(query_module));
        let error =
            check_player_features(&v4(PLAYER_RUST_SCRIPTS.as_bytes()), &project).unwrap_err();
        assert!(error.contains("Rust gameplay imports"));
        let markers = format!("{PLAYER_RUST_SCRIPTS} {PLAYER_GAMEPLAY_RULES}");
        check_player_features(&v4(markers.as_bytes()), &project).unwrap();
    }
    #[test]
    fn v2_scripts_and_raised_limits_export_with_the_current_markers() {
        let mut project = Project::new("Lifecycle".into(), "empty").unwrap();
        let mut actor = crate::Entity::empty("Actor", [0.; 3]);
        actor.script = Some("scripts/life.rs".into());
        project.scene.entities.push(actor);
        project
            .scripts
            .insert("scripts/life.rs".into(), "// v2".into());
        let module = wat::parse_str(
            r#"(module
                (import "mir_v2" "set_position" (func (param i64 i64 f32 f32 f32)))
                (import "mir_v2" "random_u32" (func (result i32)))
                (func (export "mir_start") (param f32 f32 f32 i32 i32)))"#,
        )
        .unwrap();
        project
            .rust_modules
            .insert("scripts/life.rs".into(), STANDARD.encode(module));
        project.settings.script_limits.fuel_per_callback = 1_000_000;
        project.settings.script_limits.consecutive_traps = 10;
        check_player_features(&v4(PLAYER_RUST_SCRIPTS.as_bytes()), &project).unwrap();
        let package = GamePackage::new(project.clone());
        let read = GamePackage::from_json(&package.to_json().unwrap()).unwrap();
        assert_eq!(
            read.project.settings.script_limits,
            project.settings.script_limits
        );
        crate::runtime::Runtime::new(&read.project).unwrap();
    }
    #[test]
    fn corrupt_optional_audio_does_not_block_playback_or_disable_export_checks() {
        let mut project = Project::new("Beacon".into(), "platformer-2d").unwrap();
        project.scene.entities[0].sound = Some(crate::Sound2D {
            source: Some("assets/music.wav".into()),
            ..Default::default()
        });
        let mut game = GamePackage::new(project);
        for value in [None, Some("broken?")] {
            if let Some(value) = value {
                game.sounds.insert("assets/music.wav".into(), value.into());
            }
            let loaded = GamePackage::from_json(&serde_json::to_vec(&game).unwrap()).unwrap();
            assert!(loaded.sound_bytes("assets/music.wav").is_err());
            assert!(game.to_json().is_err());
        }
    }
    #[test]
    fn texture_package_roundtrips_and_requires_matching_image_bytes() {
        let bytes = include_bytes!("../tests/fixtures/sprite.png");
        let mut project = Project::new("Images".into(), "starter-2d").unwrap();
        let id = Uuid::new_v4();
        project.textures.insert(
            id,
            crate::texture::TextureAsset::from_png("sprite.png".into(), bytes).unwrap(),
        );
        project.scene.entities[0].visual.as_mut().unwrap().texture = Some(id);
        let mut game = GamePackage::new(project.clone());
        assert!(game.validate().is_err());
        game.textures.insert(id, STANDARD.encode(bytes));
        let mut old_template = template();
        old_template[160..160 + PLAYER_TEXTURE_CAPABILITY.len()].fill(0);
        assert!(
            windows_game(&old_template, &game)
                .unwrap_err()
                .contains("does not support PNG")
        );
        let packaged = windows_game(&template(), &game).unwrap();
        assert_eq!(&packaged[packaged.len() - 16..], MAGIC_V2);
        let restored = read_game(&mut Cursor::new(packaged)).unwrap().unwrap();
        assert_eq!(restored.project, project);
        assert_eq!(restored.textures, game.textures);
        let json = game.to_json().unwrap();
        assert_eq!(
            GamePackage::from_json(&json).unwrap().textures,
            game.textures
        );
        game.textures.insert(id, STANDARD.encode(b"broken PNG"));
        assert!(game.validate().is_err());
        game.textures.clear();
        assert!(windows_game(&template(), &game).is_err());
        let mut invalid = project;
        invalid.textures.clear();
        assert!(invalid.validate().is_err());
    }

    /// A project whose `count` sprites each draw their own generated PNG, with the package
    /// holding every PNG inline.
    fn sprite_game(count: u8) -> (GamePackage, Vec<(Uuid, crate::texture::DecodedTexture)>) {
        let mut project = Project::new("Atlas".into(), "starter-2d").unwrap();
        let template = project.scene.entities[0].clone();
        project.scene.entities.clear();
        let mut images = Vec::new();
        let mut game = GamePackage::new(project.clone());
        for i in 0..count {
            // The third image is square so that it can also be a 32 px game icon.
            let (width, height) = match i {
                2 => (32, 32),
                _ => (3 + u32::from(i), 2 + u32::from(i % 3)),
            };
            let image = crate::texture::DecodedTexture {
                width,
                height,
                rgba: (0..width * height * 4).map(|v| (v as u8).wrapping_mul(17) ^ i).collect(),
            };
            let png = crate::texture::encode_png(&image).unwrap();
            let id = Uuid::from_u128(500 + u128::from(i));
            let asset = crate::texture::TextureAsset::from_png(format!("{i}.png"), &png).unwrap();
            project.textures.insert(id, asset);
            let mut entity = template.clone();
            entity.id = Uuid::from_u128(600 + u128::from(i));
            entity.visual.as_mut().unwrap().texture = Some(id);
            project.scene.entities.push(entity);
            game.textures.insert(id, STANDARD.encode(png));
            images.push((id, image));
        }
        game.project = project;
        game.validate().unwrap();
        (game, images)
    }

    #[test]
    fn atlas_packages_keep_each_texture_once_and_detect_damage() {
        let (mut game, images) = sprite_game(3);
        let icon = images[2].0;
        game.project.settings.game_icons.insert(32, icon);
        let candidates = atlas::atlas_candidates(&game.project);
        assert_eq!(candidates, images[..2].iter().map(|(id, _)| *id).collect());
        // The test template has no icon marker; the icon's image simply stays inline.
        game.project.settings.game_icons.clear();
        let project = game.project.clone();
        assert_eq!(game.pack_textures(&candidates).unwrap(), 2);
        assert_eq!(game.textures.keys().collect::<Vec<_>>(), vec![&icon]);
        assert_eq!(game.project, project, "packing never changes the project or its game id");
        game.validate().unwrap();
        for (id, image) in &images {
            assert_eq!(&game.texture_rgba(*id).unwrap().rgba, &image.rgba);
        }
        assert!(game.texture_bytes(images[0].0).unwrap_err().contains("atlas"));

        // Native executables and JSON both carry the atlas.
        let packaged = windows_game(&template(), &game).unwrap();
        assert_eq!(&packaged[packaged.len() - 16..], MAGIC_V2);
        let restored = read_game(&mut Cursor::new(packaged)).unwrap().unwrap();
        assert_eq!(restored.atlas, game.atlas);
        assert_eq!(restored.textures, game.textures);
        let json = game.to_json().unwrap();
        assert_eq!(GamePackage::from_json(&json).unwrap().atlas, game.atlas);

        // Every texture is in exactly one place, on a page that matches its hash.
        let id = images[0].0;
        let mut twice = game.clone();
        twice.textures.insert(id, game.atlas.pages[0].png.clone());
        assert!(twice.validate().is_err());
        let mut moved = game.clone();
        moved.atlas.placements.get_mut(&id).unwrap().x += 1;
        assert!(moved.validate().unwrap_err().contains("damaged"));
        let mut outside = game.clone();
        outside.atlas.placements.get_mut(&id).unwrap().y = outside.atlas.pages[0].height;
        assert!(outside.validate().unwrap_err().contains("past its atlas page"));
        let mut swapped = game.clone();
        swapped.atlas.pages[0].sha256 = "0".repeat(64);
        assert!(swapped.validate().unwrap_err().contains("damaged"));
        let mut unused = game.clone();
        unused.atlas.pages.push(unused.atlas.pages[0].clone());
        assert!(unused.validate().unwrap_err().contains("unused page"));
        // Pages are bounded before any of them is decoded.
        let mut huge = game.clone();
        huge.atlas.pages[0].width = 2048;
        huge.atlas.pages[0].height = 2048;
        for _ in 0..4 {
            huge.atlas.pages.push(huge.atlas.pages[0].clone());
        }
        assert!(huge.validate().unwrap_err().contains("16 Mi pixel"));
        let mut again = game.clone();
        assert!(again.pack_textures(&candidates).is_err());
    }

    #[test]
    fn released_v3_packages_read_as_packages_without_an_atlas() {
        let v3 = include_bytes!("../tests/fixtures/architecture-baseline/game-v3.json");
        let game = GamePackage::from_json(v3).unwrap();
        game.validate().unwrap();
        assert!(game.atlas.is_empty());
        assert_eq!(
            game.texture_bytes(Uuid::from_u128(110)).unwrap(),
            include_bytes!("../tests/fixtures/sprite.png")
        );
        let written: serde_json::Value = serde_json::from_slice(&game.to_json().unwrap()).unwrap();
        assert_eq!(written["package_version"], PACKAGE_VERSION);
        assert!(written.get("atlas").is_none());
    }

    fn template() -> Vec<u8> {
        let mut bytes = vec![0; 256];
        bytes[..2].copy_from_slice(b"MZ");
        bytes[60..64].copy_from_slice(&128u32.to_le_bytes());
        bytes[128..132].copy_from_slice(b"PE\0\0");
        bytes[160..160 + PLAYER_TEXTURE_CAPABILITY.len()]
            .copy_from_slice(PLAYER_TEXTURE_CAPABILITY.as_bytes());
        bytes[200..200 + PLAYER_RIGIDBODY_CAPABILITY.len()]
            .copy_from_slice(PLAYER_RIGIDBODY_CAPABILITY.as_bytes());
        bytes[230..230 + PLAYER_PACKAGE_V4.len()].copy_from_slice(PLAYER_PACKAGE_V4.as_bytes());
        bytes
    }

    /// A template with `markers` that reads the current package version.
    fn v4(markers: &[u8]) -> Vec<u8> {
        [markers, b" ", PLAYER_PACKAGE_V4.as_bytes()].concat()
    }

    #[test]
    fn templates_without_the_current_package_marker_are_refused() {
        let project = Project::new("Game".into(), "empty").unwrap();
        let error = check_player_features(b"old", &project).unwrap_err();
        assert!(error.contains("package version 4"), "{error}");
        check_player_features(&v4(b"old"), &project).unwrap();
    }

    #[test]
    fn package_remains_readable_before_the_pe_certificate_table() {
        let mut player = template();
        player.resize(400, 0);
        let optional = 128 + 24;
        let directory = optional + 144;
        player[148..150].copy_from_slice(&152u16.to_le_bytes());
        player[optional..optional + 2].copy_from_slice(&0x20bu16.to_le_bytes());
        player[optional + 108..optional + 112].copy_from_slice(&16u32.to_le_bytes());
        let project = Project::new("Signed fixture".into(), "empty").unwrap();
        let mut executable = windows_executable(&player, &project).unwrap();
        let length = executable.len().next_multiple_of(8);
        executable.resize(length, 0);
        executable[directory..directory + 4].copy_from_slice(&(length as u32).to_le_bytes());
        executable[directory + 4..directory + 8].copy_from_slice(&16u32.to_le_bytes());
        executable.extend_from_slice(&16u32.to_le_bytes());
        executable.extend_from_slice(&0x200u16.to_le_bytes());
        executable.extend_from_slice(&2u16.to_le_bytes());
        executable.extend_from_slice(&[1; 8]);
        assert_eq!(read_embedded(&mut Cursor::new(&executable)).unwrap(), Some(project.clone()));
        assert!(windows_executable(&executable, &project).unwrap_err().contains("unsigned player template"));

        executable.push(1);
        assert!(read_embedded(&mut Cursor::new(executable)).unwrap_err().contains("certificate table bounds"));
    }

    #[test]
    fn minimal_profiles_check_all_packaged_scenes_and_gameplay_toggles() {
        use crate::effects::GraphicsEffect;

        let mut project = Project::new("Profile check".into(), "empty").unwrap();
        let mut other = Project::new("Another room".into(), "empty").unwrap().scene;
        let profile = PlayerProfile {
            post_filters: false,
            native_audio: false,
        };
        assert!(profile.check(&project).is_ok());
        let mut toggle = crate::Entity::ui_control(crate::UiKind::Button, [0.; 3]);
        toggle.ui.as_mut().unwrap().toggle_effect = Some(GraphicsEffect::Aa);
        other.entities.push(toggle);
        project.flow.scenes.push(other);
        assert!(
            profile
                .check(&project)
                .unwrap_err()
                .contains("Bloom or FXAA")
        );
        project.flow.scenes[0].entities[0]
            .ui
            .as_mut()
            .unwrap()
            .toggle_effect = None;
        project.flow.scenes[0].entities[0].sound = Some(crate::Sound2D {
            source: Some("assets/sounds/ring.wav".into()),
            ..Default::default()
        });
        assert!(
            profile
                .check(&project)
                .unwrap_err()
                .contains("sound playback")
        );
        assert!(
            PlayerProfile {
                post_filters: true,
                native_audio: true
            }
            .check(&project)
            .is_ok()
        );
    }

    #[test]
    fn native_export_requires_dynamics_only_for_projects_using_them() {
        let mut old = template();
        for marker in [PLAYER_PHYSICS_V2, PLAYER_AUTHORING, PLAYER_GAMEPLAY_RULES] {
            old.extend_from_slice(marker.as_bytes());
        }
        let mut current = old.clone();
        current.extend_from_slice(PLAYER_PHYSICS_DYNAMICS.as_bytes());
        let needs_dynamics = |project: &Project| {
            let error = windows_executable(&old, project).unwrap_err();
            assert!(error.contains("physics v2 dynamics"), "{error}");
            let bytes = windows_executable(&current, project).unwrap();
            assert_eq!(read_embedded(&mut Cursor::new(bytes)).unwrap().as_ref(), Some(project));
        };
        let mut project = Project::new("Dynamics".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let mut body = crate::Entity::sprite("Box", [0.; 3], [1.; 3], [1.; 4]);
        body.body = Some(crate::Body::default());
        project.scene.entities.push(body.clone());
        windows_executable(&old, &project).unwrap();
        project.settings.physics.version = crate::PhysicsVersion::V2;
        windows_executable(&old, &project).unwrap();

        project.settings.physics.gravity = [1., 0.];
        needs_dynamics(&project);
        project.settings.physics.gravity = crate::DEFAULT_GRAVITY;
        let mut other = project.scene.clone();
        other.id = Uuid::from_u128(73);
        other.name = "Second".into();
        other.entities[0].id = Uuid::from_u128(74);
        project.flow.scenes.push(other);
        for settings in [
            crate::Body { lock_rotation: true, ..Default::default() },
            crate::Body { friction_combine: crate::CombineRule::Min, ..Default::default() },
            crate::Body { restitution_combine: crate::CombineRule::Average, ..Default::default() },
        ] {
            project.flow.scenes[0].entities[0].body = Some(settings);
            needs_dynamics(&project);
        }
        project.flow.scenes.clear();
        body.id = Uuid::from_u128(75);
        body.transform.position[0] = 2.;
        project.scene.entities[0].joint = Some(crate::Joint2D::new(crate::JointKind::Fixed, body.id));
        project.scene.entities.push(body.clone());
        needs_dynamics(&project);
        project.scene.entities.clear();
        body.body.as_mut().unwrap().mass = Some(2.);
        let id = Uuid::from_u128(76);
        project.prefabs.insert(id, crate::Prefab {
            id,
            name: "Spawned box".into(),
            max_instances: 1,
            entities: vec![body],
        });
        needs_dynamics(&project);
    }

    #[test]
    fn native_export_requires_shape_rules_even_without_script_imports() {
        let mut old = template();
        for marker in [
            PLAYER_PHYSICS_V2, PLAYER_AUTHORING, PLAYER_GAMEPLAY_RULES, PLAYER_GOAL_RULE,
            PLAYER_PLATFORMER_CAPABILITY, PLAYER_PRESSURE_PLATES,
        ] {
            old.extend_from_slice(marker.as_bytes());
        }
        let mut current = old.clone();
        current.extend_from_slice(PLAYER_PHYSICS_QUERIES.as_bytes());
        let requires_queries = |project: &Project| {
            let error = windows_executable(&old, project).unwrap_err();
            assert!(error.contains("physics v2 shape queries"), "{error}");
            let bytes = windows_executable(&current, project).unwrap();
            assert_eq!(read_embedded(&mut Cursor::new(bytes)).unwrap().as_ref(), Some(project));
        };

        let mut project = Project::new("Shape rules".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let mut actor = crate::Entity::sprite("Actor", [0.; 3], [1.; 3], [1.; 4]);
        actor.body = Some(crate::Body::default());
        let mut door = crate::Entity::sprite("Door", [2., 0., 0.], [1.; 3], [1.; 4]);
        door.body = Some(crate::Body { kind: crate::BodyKind::Static, ..Default::default() });
        project.scene.entities.extend([actor.clone(), door.clone()]);
        let mut other = project.scene.clone();
        other.id = Uuid::from_u128(81);
        other.name = "Second".into();
        other.entities.truncate(1);
        other.entities[0].id = Uuid::from_u128(82);
        other.entities[0].gameplay.sensor = Some(crate::gameplay::Sensor {
            size: [1.; 2], mask: u32::MAX,
        });
        project.flow.scenes.push(other);
        // Existing v1 sensor games still run with their original player.
        windows_executable(&old, &project).unwrap();
        project.settings.physics.version = crate::PhysicsVersion::V2;
        requires_queries(&project);
        project.flow.scenes.clear();
        project.scene.entities[0].gameplay.report_contacts = true;
        requires_queries(&project);
        project.scene.entities[0].gameplay.report_contacts = false;

        actor.player_controller = Some(crate::PlayerController2D::default());
        actor.collider = Some(crate::Collider2D::boxed([0.5; 2]));
        project.scene.entities[0] = actor.clone();
        windows_executable(&old, &project).unwrap();
        project.scene.entities[0].goal_rule = Some(crate::GoalRule {
            target: door.id, victory_label: None,
        });
        requires_queries(&project);
        project.scene.entities[0].goal_rule = None;
        let mut platformer = crate::Platformer::new(0.);
        platformer.legacy_goal = Some(door.id);
        project.scene.entities[0].player_controller.as_mut().unwrap().platformer = Some(platformer);
        assert!(check_player_features(&old, &project).unwrap_err().contains("physics v2 shape queries"));
        check_player_features(&current, &project).unwrap();
        project.scene.entities[0] = actor.clone();
        let mut plate = crate::Entity::sprite("Plate", [1., 0., 0.], [1.; 3], [1.; 4]);
        plate.pressure_plate = Some(crate::PressurePlate {
            actor: Some(actor.id), door: Some(door.id), latch: false,
        });
        project.scene.entities.push(plate);
        requires_queries(&project);
        project.scene.entities[0].collider = None;
        windows_executable(&old, &project).unwrap();

        // A runtime prefab's sensor can be absent from every authored scene.
        project.scene.entities.clear();
        door.collider = Some(crate::Collider2D {
            sensor: true,
            ..crate::Collider2D::boxed([1.; 2])
        });
        let id = Uuid::from_u128(83);
        project.prefabs.insert(id, crate::Prefab {
            id,
            name: "Sensor".into(),
            max_instances: 1,
            entities: vec![door],
        });
        requires_queries(&project);
    }

    #[test]
    fn older_player_accepts_legacy_physics_and_rejects_unsupported_behaviour() {
        let mut old = template();
        old[200..200 + PLAYER_RIGIDBODY_CAPABILITY.len()].fill(0);
        let mut project = Project::new("Room".into(), "starter-2d").unwrap();
        assert!(
            windows_executable(&old, &project)
                .unwrap_err()
                .contains("플레이어 템플릿")
        );
        project.scene.entities[0].player_controller = None;
        project.scene.entities[0].body = Some(crate::Body::default());
        assert!(windows_executable(&old, &project).is_ok());
        project.scene.entities[0].body.as_mut().unwrap().restitution = 0.5;
        assert!(
            windows_executable(&old, &project)
                .unwrap_err()
                .contains("2DRigidbody")
        );
        assert!(windows_executable(&template(), &project).is_ok());
    }

    #[test]
    fn standalone_game_roundtrip_and_plain_player() {
        let source = template();
        assert!(read_embedded(&mut Cursor::new(&source)).unwrap().is_none());
        let mut project = Project::new("포터블 게임".into(), "starter-2d").unwrap();
        project.settings.game_title = "Embedded title".into();
        project.settings.max_entities = 12;
        project.settings.max_components = 3;
        project.settings.max_systems = 4;
        let package = windows_executable(&source, &project).unwrap();
        assert!(package.starts_with(&source));
        assert_eq!(
            read_embedded(&mut Cursor::new(&package)).unwrap(),
            Some(project)
        );
        assert!(
            windows_executable(&package, &Project::new("Other".into(), "empty").unwrap()).is_err()
        );
    }

    #[test]
    fn rejects_damage_lengths_and_non_executable_template() {
        let project = Project::new("Game".into(), "empty").unwrap();
        assert!(windows_executable(b"not an executable", &project).is_err());
        let package = windows_executable(&template(), &project).unwrap();
        let mut damaged = package.clone();
        damaged[260] ^= 1;
        assert!(
            read_embedded(&mut Cursor::new(damaged))
                .unwrap_err()
                .contains("checksum")
        );
        let mut oversized = package;
        let footer = oversized.len() - FOOTER_BYTES as usize;
        oversized[footer..footer + 8].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(
            read_embedded(&mut Cursor::new(oversized))
                .unwrap_err()
                .contains("length")
        );
    }
}
