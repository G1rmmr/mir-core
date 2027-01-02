//! Project and scene data model: entities and their components, project settings, and the validation shared by the editor, packages and runtime.
use glam::{Mat4, Quat, Vec3};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

// Explicit build limits are baked into the binary. General-purpose builds accept any addressable project capacity.
const fn build_capacity(raw: Option<&str>, default: usize) -> usize {
    let Some(raw) = raw else { return default };
    let bytes = raw.as_bytes();
    let mut value = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        assert!(
            bytes[i].is_ascii_digit(),
            "capacity must be a positive decimal integer"
        );
        value = value
            .checked_mul(10)
            .expect("capacity overflow")
            .checked_add((bytes[i] - b'0') as usize)
            .expect("capacity overflow");
        i += 1;
    }
    assert!(value > 0, "capacity must be positive");
    value
        .checked_next_power_of_two()
        .expect("capacity overflow")
}
/// Entity capacity per scene: 4096 by default. A `MIR_MAX_ENTITIES` value set at build time, rounded up to a power of two, replaces it and becomes a ceiling for project capacities.
pub const MAX_ENTITIES: usize = build_capacity(option_env!("MIR_MAX_ENTITIES"), 4096);
/// Custom component capacity: 64 by default. A `MIR_MAX_COMPONENTS` value set at build time, rounded up to a power of two, replaces it and becomes a ceiling for project capacities.
pub const MAX_COMPONENTS: usize = build_capacity(option_env!("MIR_MAX_COMPONENTS"), 64);
/// Custom system capacity: 64 by default. A `MIR_MAX_SYSTEMS` value set at build time, rounded up to a power of two, replaces it and becomes a ceiling for project capacities.
pub const MAX_SYSTEMS: usize = build_capacity(option_env!("MIR_MAX_SYSTEMS"), 64);
/// Largest accepted ICO game icon file, in bytes (256 KiB).
pub const MAX_ICON_BYTES: usize = 256 * 1024;
/// Largest accepted source of a single project script, in bytes (128 KiB).
pub const MAX_SCRIPT_BYTES: usize = 128 * 1024;
/// Largest compiled Rust script module before base64 encoding, in bytes (256 KiB).
pub const MAX_RUST_MODULE_BYTES: usize = 256 * 1024;
/// Project file schema version this build writes. Older versions are upgraded when read
/// (see [`crate::migrate`]); validation rejects any other version.
pub const SCHEMA_VERSION: u32 = 2;

thread_local! {
    static FINGERPRINT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f` with projects and entities serializing in the schema version 1 layout, which
/// the game ID and checkpoint state hash use so their values do not change with the file
/// format (see [`crate::native`]).
pub(crate) fn fingerprint_layout<R>(f: impl FnOnce() -> R) -> R {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            FINGERPRINT.set(self.0);
        }
    }
    let _restore = Restore(FINGERPRINT.replace(true));
    f()
}

/// Whether serialization is in the layout of [`fingerprint_layout`].
pub(crate) fn in_fingerprint_layout() -> bool {
    FINGERPRINT.get()
}

fn serialize_schema_version<S: serde::Serializer>(
    version: &u32,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_u32(if FINGERPRINT.get() { 1 } else { *version })
}

/// Local position, rotation and scale of an entity relative to its parent.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Transform {
    /// Translation in world units; each component is finite with magnitude at most 1,000,000.
    pub position: [f32; 3],
    /// Rotation as a unit quaternion `[x, y, z, w]`; 2D projects allow rotation about Z only.
    pub rotation: [f32; 4],
    /// Per-axis scale; each component must have magnitude of at least 0.0001.
    pub scale: [f32; 3],
}
impl Default for Transform {
    fn default() -> Self {
        Self {
            position: [0.; 3],
            rotation: [0., 0., 0., 1.],
            scale: [1.; 3],
        }
    }
}
impl Transform {
    /// Returns the local scale-rotation-translation matrix.
    pub fn matrix(&self) -> Mat4 {
        Mat4::from_scale_rotation_translation(
            Vec3::from(self.scale),
            Quat::from_array(self.rotation),
            Vec3::from(self.position),
        )
    }
}

/// Geometry drawn for a [`Visual`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Shape {
    /// Flat quad. Bodies, UI controls, textures and 2D projects require it.
    Sprite,
    /// 3D box; rejected in 2D projects.
    Cube,
    /// A solid line with flat end caps. Geometry uses XY coordinates before visual size and entity transform.
    Line {
        /// First endpoint in local shape units.
        from: [f32; 2],
        /// Last endpoint in local shape units.
        to: [f32; 2],
        /// Positive stroke width in local shape units.
        width: f32,
    },
    /// An open solid stroke with flat end caps and bounded miter joins.
    Polyline {
        /// Between 2 and 32 ordered local points. Immutable shared storage avoids cloning heap data during play.
        points: std::sync::Arc<[[f32; 2]]>,
        /// Positive stroke width in local shape units.
        width: f32,
    },
    /// A filled simple (possibly concave) polygon, without holes.
    Polygon {
        /// Between 3 and 32 ordered local points in either winding; do not repeat the first point at the end.
        points: std::sync::Arc<[[f32; 2]]>,
    },
    /// Bézier artwork in local XY units, sharing immutable geometry with picking.
    VectorPath {
        /// Bounded commands with optional fill and stroke.
        path: crate::vector_path::VectorPath,
        /// Force direct coverage for precision-sensitive features at every scale.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        direct: bool,
    },
    /// A filled circle centered on the origin before visual size and entity transform.
    Circle {
        /// Positive radius in local shape units.
        radius: f32,
    },
}

/// How a sprite's colour combines with what is already drawn behind it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlendMode {
    /// Covers the background by the sprite's alpha.
    #[default]
    Alpha,
    /// Adds the colour, weighted by alpha, so it only brightens.
    Additive,
    /// Multiplies the background by the colour where the sprite covers it, so it only darkens.
    Multiply,
    /// Inverts, multiplies and inverts again where the sprite covers it, so it only brightens
    /// and never passes white.
    Screen,
}

impl BlendMode {
    fn is_alpha(&self) -> bool {
        *self == Self::Alpha
    }
}

/// Renderable appearance of an entity.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Visual {
    /// Shared project material applied to this world sprite.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub material_asset: Option<Uuid>,
    /// Custom material program for a regular sprite; replaces the shared material's program.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub material_program: Option<crate::material::MaterialProgram>,
    /// Per-entity surface parameters, normal/height maps, and optional custom material inputs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub material: Option<crate::authoring::Material2D>,
    /// Frame clip that swaps the sprite texture over time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub animation: Option<crate::authoring::FrameClip>,
    /// Source rectangle on the sprite texture or animation frames, in PNG pixels.
    /// Omit to draw the whole image. Does not resize the sprite in the world.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<crate::texture::TextureRegion>,
    /// Presentation-only pivot normalized to the unflipped source rectangle.
    #[serde(skip)]
    pub render_pivot: Option<[f32; 2]>,
    /// Presentation-only UV bounds relative to the source rectangle, before horizontal flip.
    #[serde(skip)]
    pub render_trim: Option<[f32; 4]>,
    /// Presentation-only UV bounds of the current animation frame's protected region, relative to the source rectangle.
    #[serde(skip)]
    pub render_protection: Option<[f32; 4]>,
    /// Linear diffuse reflectance for indirect light when the sprite has a painted-in lighting grade.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bounce_albedo: Option<[f32; 3]>,
    /// Background artwork can opt out of direct surface lighting.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unlit: bool,
    /// Mirrors the sprite horizontally.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub flip_x: bool,
    /// Mirrors the sprite vertically.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub flip_y: bool,
    /// Point of the sprite placed at the entity origin, normalized to the unflipped
    /// source rectangle from its upper left: `[0.5, 0.5]` (the default) is the centre and
    /// `[0.5, 1]` the bottom middle. Rotation and scale turn about it. Moves only the
    /// drawn sprite and its selection bounds; colliders stay centred on the origin.
    /// An animation exposure's pivot replaces it while the exposure plays.
    #[serde(default = "Visual::centre", skip_serializing_if = "Visual::is_centre")]
    pub pivot: [f32; 2],
    /// Order among visuals at the same draw depth, such as one draw layer: higher draws on
    /// top. Ties fall to the layer's Y sort, then to scene order.
    #[serde(default, skip_serializing_if = "Visual::is_unordered")]
    pub sort_order: i32,
    /// How the colour combines with what is already drawn behind it.
    #[serde(default, skip_serializing_if = "BlendMode::is_alpha")]
    pub blend: BlendMode,
    /// Nine-slice borders in source pixels: left, top, right, bottom. The corners keep
    /// their proportions while the edges and the middle stretch. A corner's world size is
    /// its pixels times the smaller of the sprite's two stretches of the source. Borders
    /// wider than the source share it in proportion. All zero stretches the whole image.
    #[serde(default, skip_serializing_if = "Visual::is_unsliced")]
    pub nine_slice: [u32; 4],
    /// How many times the image repeats across the sprite's width and height, each in
    /// `(0, 1024]`. Fractions show part of the last copy. Linear filtering does not blend
    /// across the seams.
    #[serde(default = "Visual::once", skip_serializing_if = "Visual::is_once")]
    pub repeat: [f32; 2],
    /// Geometry to draw.
    pub shape: Shape,
    /// RGBA color, each channel 0 to 1.
    pub color: [f32; 4],
    /// For sprites and cubes, width, height and depth in world units. For planar shapes,
    /// per-axis geometry multiplier (use [1, 1, 1] for authored local coordinates).
    /// Each component is greater than 0 and at most 10000.
    pub size: [f32; 3],
    /// Texture asset drawn on a sprite; other geometry cannot have one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub texture: Option<Uuid>,
    /// Live output of an active camera in the same scene, identified by the camera entity UUID.
    /// Samples the previous completed frame, initially black. Exclusive with PNG textures,
    /// material assets, animation, repeat and nine-slice. Supports world sprites and HUD panels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewport_texture: Option<Uuid>,
}

/// Simulation mode of a [`RigidBody2D`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum BodyKind {
    /// Immovable collider.
    Static,
    /// Body moved by gravity, velocity and collisions.
    Dynamic,
    /// Body moved only by its velocity and by scripts, which pushes dynamic bodies and is
    /// not pushed back; physics v2 only.
    Kinematic,
}

/// How a pair of surfaces combines friction or restitution. If the two rules
/// differ, the later rule in this list takes precedence.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum CombineRule {
    /// Arithmetic mean of the two coefficients.
    Average,
    /// Smaller coefficient.
    Min,
    /// Product of the two coefficients.
    Multiply,
    /// Larger coefficient. This preserves the original contact behavior.
    #[default]
    Max,
}

impl CombineRule {
    fn is_default(&self) -> bool {
        *self == Self::Max
    }
}

/// 2D physics body attached to a sprite entity.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RigidBody2D {
    /// Static, dynamic or kinematic simulation.
    pub kind: BodyKind,
    /// Downward acceleration in world units per second squared, at most 1000 in magnitude. Defaults to 9.8.
    pub gravity: f32,
    /// Starting velocity in world units per second, each axis -1000 to 1000. Defaults to zero.
    #[serde(default, skip_serializing_if = "is_zero_velocity")]
    pub initial_velocity: [f32; 2],
    /// Starting angular velocity in degrees per second, -3600 to 3600. Defaults to 0.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub angular_velocity: f32,
    /// Exponential velocity damping rate per second, 0 to 100. Defaults to 0.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub linear_damping: f32,
    /// Bounciness of contacts, 0 to 1. Defaults to 0.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub restitution: f32,
    /// Contact friction coefficient, 0 to 1. Defaults to 0.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub friction: f32,
    /// Override total mass in physics v2. An ordinary dynamic body uses its
    /// collider density when this is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mass: Option<f32>,
    /// Keep a dynamic body's angle fixed in physics v2.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lock_rotation: bool,
    /// Physics v2 friction combination rule.
    #[serde(default, skip_serializing_if = "CombineRule::is_default")]
    pub friction_combine: CombineRule,
    /// Physics v2 restitution combination rule.
    #[serde(default, skip_serializing_if = "CombineRule::is_default")]
    pub restitution_combine: CombineRule,
}

pub(crate) fn is_zero(value: &f32) -> bool {
    *value == 0.
}
fn is_zero_velocity(value: &[f32; 2]) -> bool {
    *value == [0.; 2]
}

/// Short name for [`RigidBody2D`].
pub type Body = RigidBody2D;

impl RigidBody2D {
    pub(crate) fn has_dynamics_settings(&self) -> bool {
        self.mass.is_some()
            || self.lock_rotation
            || !self.friction_combine.is_default()
            || !self.restitution_combine.is_default()
    }
}

impl Default for RigidBody2D {
    fn default() -> Self {
        Self {
            kind: BodyKind::Dynamic,
            gravity: 9.8,
            initial_velocity: [0.; 2],
            angular_velocity: 0.,
            linear_damping: 0.,
            restitution: 0.,
            friction: 0.,
            mass: None,
            lock_rotation: false,
            friction_combine: CombineRule::default(),
            restitution_combine: CombineRule::default(),
        }
    }
}

/// Jump-and-fall movement rules for a player controller.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Platformer {
    /// Motion clips for the platformer's movement states.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub animation: Option<crate::motion::MotionClips>,
    // Older projects kept their finish rule inside movement. New edits use Entity::goal_rule.
    /// Goal target from older projects, stored as `goal`. New edits use the entity's `goal_rule`.
    #[serde(rename = "goal", default, skip_serializing_if = "Option::is_none")]
    pub legacy_goal: Option<Uuid>,
    /// Victory label from older projects, stored as `victory_label`; valid only with `legacy_goal`.
    #[serde(
        rename = "victory_label",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub legacy_victory_label: Option<Uuid>,
    /// Upward velocity set by a grounded jump, in world units per second, 0.01 to 1000.
    pub jump_speed: f32,
    /// Local Y position below which the player respawns; must be below the spawn position.
    pub fall_limit: f32,
}

impl Platformer {
    /// Creates rules with a jump speed of 7 and a fall limit 5 units below `spawn_y`.
    pub fn new(spawn_y: f32) -> Self {
        Self {
            jump_speed: 7.,
            fall_limit: spawn_y - 5.,
            animation: None,
            legacy_goal: None,
            legacy_victory_label: None,
        }
    }
}

/// Finish rule: the actor completes the level by reaching a target.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct GoalRule {
    /// Entity the actor must reach; another entity with a visual.
    pub target: Uuid,
    /// UI entity revealed when the goal is reached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub victory_label: Option<Uuid>,
}

/// A non-solid 2D sensor that controls a static sprite door while its actor overlaps it.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PressurePlate {
    /// Player sprite whose overlap presses the plate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<Uuid>,
    /// Static sprite door that the plate controls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub door: Option<Uuid>,
    /// Keeps the door latched after the actor leaves the plate.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub latch: bool,
}

impl PressurePlate {
    fn is_sprite(entity: &Entity) -> bool {
        entity.ui.is_none() && entity.visual.as_ref().is_some_and(|v| v.shape == Shape::Sprite)
    }

    /// Returns whether the entity can be a plate: a world sprite without a rigid body or player controller.
    pub fn supports_plate(entity: &Entity) -> bool {
        Self::is_sprite(entity) && entity.body.is_none() && entity.player_controller.is_none()
    }

    /// Returns whether the entity can be a plate actor: a world sprite with a player controller and a dynamic body.
    pub fn supports_actor(entity: &Entity) -> bool {
        Self::is_sprite(entity)
            && entity.player_controller.is_some()
            && entity.body.as_ref().is_some_and(|b| b.kind == BodyKind::Dynamic)
    }

    /// Returns whether the entity can be a plate door: a world sprite with a static body and no player controller.
    pub fn supports_door(entity: &Entity) -> bool {
        Self::is_sprite(entity)
            && entity.player_controller.is_none()
            && entity.body.as_ref().is_some_and(|b| b.kind == BodyKind::Static)
    }
}

/// Physics v2 character movement settings. Omitted fields retain the original movement rules.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct CharacterTuning {
    /// Steepest climbable slope in degrees, measured from horizontal.
    pub max_slope_degrees: f32,
    /// Slope angle in degrees at which the character starts sliding.
    pub slide_slope_degrees: f32,
    /// Maximum step height in world units. Zero disables automatic stepping.
    pub step_height: f32,
    /// Minimum landing width in world units when stepping up.
    pub step_width: f32,
    /// Ground snap distance in world units. Zero disables snapping.
    pub snap_distance: f32,
    /// Seconds after walking off a ledge during which the player can still jump.
    pub coyote_time: f32,
    /// Seconds to remember a jump pressed shortly before landing.
    pub jump_buffer: f32,
    /// Multiplier applied once to upward jump speed on early release. One keeps full height.
    pub jump_release_factor: f32,
}

impl Default for CharacterTuning {
    fn default() -> Self {
        Self {
            max_slope_degrees: 45.,
            slide_slope_degrees: 30.,
            step_height: 0.,
            step_width: 0.2,
            snap_distance: 0.,
            coyote_time: 0.,
            jump_buffer: 0.,
            jump_release_factor: 1.,
        }
    }
}

impl CharacterTuning {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }

    fn validate(&self) -> Result<(), String> {
        for (name, value, min, max) in [
            ("max_slope_degrees", self.max_slope_degrees, 0., 90.),
            ("slide_slope_degrees", self.slide_slope_degrees, 0., 90.),
            ("step_height", self.step_height, 0., 10000.),
            ("step_width", self.step_width, 0.001, 10000.),
            ("snap_distance", self.snap_distance, 0., 10000.),
            ("coyote_time", self.coyote_time, 0., 1.),
            ("jump_buffer", self.jump_buffer, 0., 1.),
            ("jump_release_factor", self.jump_release_factor, 0., 1.),
        ] {
            if !(min..=max).contains(&value) {
                return Err(format!(
                    "mir.player_controller.tuning.{name} must be in {min}..={max}"
                ));
            }
        }
        Ok(())
    }
}

/// Input-driven 2D movement for a player entity.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PlayerController2D {
    /// Platformer jump and fall rules; without them the player moves freely on both axes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platformer: Option<Platformer>,
    /// A zero-based local gamepad slot. None keeps the default mixed input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pad_slot: Option<u8>,
    /// Movement speed in world units per second, 0 to 1000. Defaults to 4.
    pub speed: f32,
    /// Optional v2 character controls, saved only when customized.
    #[serde(default, skip_serializing_if = "CharacterTuning::is_default")]
    pub tuning: CharacterTuning,
}
impl Default for PlayerController2D {
    fn default() -> Self {
        Self {
            speed: 4.,
            pad_slot: None,
            platformer: None,
            tuning: CharacterTuning::default(),
        }
    }
}

/// Scene object with a transform and optional components.
///
/// The standard components (`player_controller`, `dash`, `goal_rule` and the others listed
/// in [`crate::native::REGISTRY`]) are typed fields here and are saved under `mir.` keys in
/// `components`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(remote = "Self", deny_unknown_fields)]
pub struct Entity {
    /// Gameplay layer, collision mask and sensor settings; omitted when default.
    #[serde(default, skip_serializing_if = "crate::gameplay::EntitySettings::is_default")]
    pub gameplay: crate::gameplay::EntitySettings,
    /// NPC follow behavior; requires a 2D project.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub npc_follow: Option<crate::runtime::navigation::NpcFollow>,
    /// NPC guard behavior.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub npc_guard: Option<crate::runtime::navigation::NpcGuard>,
    /// Door sequence this entity drives.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub door_sequence: Option<crate::runtime::door_sequence::DoorSequence>,
    /// Finish rule for this actor. The `goal_rule` method also returns legacy platformer goals.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub goal_rule: Option<GoalRule>,
    /// Makes this sprite a pressure plate.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub pressure_plate: Option<PressurePlate>,
    /// 2D camera; at most one camera in a scene is primary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera: Option<crate::camera::Camera2D>,
    /// Fraction of 2D camera travel seen on screen. Children inherit a parent layer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallax: Option<[f32; 2]>,
    /// Inline sprite animation states; cannot be combined with `animation_asset`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub animation_set: Option<crate::animation::AnimationSet>,
    /// Shared project animation asset for this sprite; cannot be combined with `animation_set`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub animation_asset: Option<Uuid>,
    /// Acoustic volume that affects sounds within it.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub audio_volume: Option<crate::acoustics::AudioVolume>,
    /// Collision shapes that replace the body's visual box; physics v2 only.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub collider: Option<crate::collider::Collider2D>,
    /// A constraint from this dynamic body to another body in the same physics v2 scene.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub joint: Option<crate::Joint2D>,
    /// Physics field volume authored on this entity.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub physics_field: Option<crate::fields::PhysicsField2D>,
    /// Dash ability; requires a player controller and a visual.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub dash: Option<crate::effects::Dash2D>,
    /// 2D light source. The configured project budget selects lights in scene order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub light: Option<crate::effects::Light2D>,
    /// Draws the sprite with the glow material.
    #[serde(
        default,
        skip_deserializing,
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub glow: bool,
    /// Turns on the film grain post-process for the scene in game views.
    #[serde(
        default,
        skip_deserializing,
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub film_grain: bool,
    /// Water animation phase in radians. Play advances the presentation copy only.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub water: Option<f32>,
    /// Persistent ID, non-nil and unique within the scene.
    pub id: Uuid,
    /// Display name: not blank, at most 256 bytes.
    pub name: String,
    /// Parent entity whose transform this one inherits.
    pub parent: Option<Uuid>,
    /// Marks a grouping node; ancestors of 2D bodies must be groups.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub group: bool,
    /// Makes this sprite a UI control.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui: Option<UiControl>,
    /// Sound source played from this entity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sound: Option<Sound2D>,
    /// Particle emitter attached to this sprite.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emitter: Option<Emitter>,
    /// Draws an untextured sprite with the disc material.
    #[serde(
        default,
        skip_deserializing,
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub disc_material: bool,
    /// Turns on the scanline post-process for the scene in game views.
    #[serde(
        default,
        skip_deserializing,
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub scanlines: bool,
    /// Local transform relative to the parent.
    pub transform: Transform,
    /// Layer that sets the 2D draw depth; without one the Z position is used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draw_layer: Option<crate::tilemap::Layer>,
    /// Renderable appearance; `None` for empty entities.
    pub visual: Option<Visual>,
    /// 2D physics body.
    pub body: Option<RigidBody2D>,
    /// Player movement controller.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub player_controller: Option<PlayerController2D>,
    /// Path of the project script attached to this entity.
    pub script: Option<String>,
    /// Custom component values keyed by component and field name; they must match the project's definitions.
    #[serde(default)]
    pub components: ComponentValues,
    /// Link to the project prefab this entity was placed from; editor metadata that never
    /// reaches the game ID, a state hash or a game package.
    #[serde(default, skip_serializing)]
    pub prefab: Option<crate::prefab::PrefabLink>,
}

impl Serialize for Entity {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if FINGERPRINT.get() {
            return Entity::serialize(self, serializer);
        }
        // Lists every field, so a new one fails to compile until it is saved here too.
        let Entity {
            gameplay,
            npc_follow: _,
            npc_guard: _,
            door_sequence: _,
            goal_rule: _,
            pressure_plate: _,
            camera,
            parallax,
            animation_set,
            animation_asset,
            audio_volume: _,
            collider: _,
            joint: _,
            physics_field: _,
            dash: _,
            light,
            glow: _,
            film_grain: _,
            water: _,
            id,
            name,
            parent,
            group,
            ui,
            sound,
            emitter,
            disc_material: _,
            scanlines: _,
            transform,
            draw_layer,
            visual,
            body,
            player_controller: _,
            script,
            components: _,
            prefab,
        } = self;
        fn is_default_settings(settings: &&crate::gameplay::EntitySettings) -> bool {
            settings.is_default()
        }
        #[derive(Serialize)]
        struct File<'a> {
            #[serde(skip_serializing_if = "is_default_settings")]
            gameplay: &'a crate::gameplay::EntitySettings,
            #[serde(skip_serializing_if = "Option::is_none")]
            camera: Option<&'a crate::camera::Camera2D>,
            #[serde(skip_serializing_if = "Option::is_none")]
            parallax: Option<&'a [f32; 2]>,
            #[serde(skip_serializing_if = "Option::is_none")]
            animation_set: Option<&'a crate::animation::AnimationSet>,
            #[serde(skip_serializing_if = "Option::is_none")]
            animation_asset: Option<&'a Uuid>,
            #[serde(skip_serializing_if = "Option::is_none")]
            light: Option<&'a crate::effects::Light2D>,
            id: &'a Uuid,
            name: &'a String,
            parent: Option<&'a Uuid>,
            #[serde(skip_serializing_if = "std::ops::Not::not")]
            group: bool,
            #[serde(skip_serializing_if = "Option::is_none")]
            ui: Option<&'a UiControl>,
            #[serde(skip_serializing_if = "Option::is_none")]
            sound: Option<&'a Sound2D>,
            #[serde(skip_serializing_if = "Option::is_none")]
            emitter: Option<&'a Emitter>,
            transform: &'a Transform,
            #[serde(skip_serializing_if = "Option::is_none")]
            draw_layer: Option<&'a crate::tilemap::Layer>,
            visual: Option<&'a Visual>,
            body: Option<&'a RigidBody2D>,
            script: Option<&'a String>,
            components: crate::native::FileComponents<'a>,
            #[serde(skip_serializing_if = "Option::is_none")]
            prefab: Option<&'a crate::prefab::PrefabLink>,
        }
        File {
            gameplay,
            camera: camera.as_ref(),
            parallax: parallax.as_ref(),
            animation_set: animation_set.as_ref(),
            animation_asset: animation_asset.as_ref(),
            light: light.as_ref(),
            id,
            name,
            parent: parent.as_ref(),
            group: *group,
            ui: ui.as_ref(),
            sound: sound.as_ref(),
            emitter: emitter.as_ref(),
            transform,
            draw_layer: draw_layer.as_ref(),
            visual: visual.as_ref(),
            body: body.as_ref(),
            script: script.as_ref(),
            components: crate::native::FileComponents(self),
            prefab: prefab.as_ref(),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Entity {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut entity = Entity::deserialize(deserializer)?;
        crate::native::extract(&mut entity).map_err(serde::de::Error::custom)?;
        canonicalize_component_values(&mut entity.components);
        Ok(entity)
    }
}
/// Looping particle emitter drawn from a sprite.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Emitter {
    /// Number of particles, 1 to 64. Defaults to 16.
    pub particles: u8,
    /// Outward particle speed in world units per second, 0 to 100. Defaults to 2.
    pub speed: f32,
    /// Particle lifetime in seconds, 0.01 to 30. Defaults to 1.
    pub lifetime: f32,
    /// When present, uses the fixed-tick particle pool instead of the legacy looping sprite effect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<ParticleSystem2D>,
}

impl Default for Emitter {
    fn default() -> Self {
        Self {
            particles: 16,
            speed: 2.,
            lifetime: 1.,
            system: None,
        }
    }
}

/// Maximum reserved modern particle slots across all emitters in a scene.
pub const MAX_PARTICLE_SLOTS: usize = 4096;

/// A deterministic particle birth region expressed in emitter-local world units.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "shape", rename_all = "snake_case", deny_unknown_fields)]
pub enum ParticleShape2D {
    /// Emit from the origin.
    #[default]
    Point,
    /// Uniform positions inside a circle.
    Disk {
        /// Radius in local world units.
        radius: f32,
    },
    /// Uniform positions inside a rectangle.
    Rectangle {
        /// Positive X and Y extents from the center.
        half_extents: [f32; 2],
    },
}

/// A one-shot emission on an emitter's local game-tick timeline.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParticleBurst {
    /// Birth tick, starting at 1 (60 ticks per second).
    pub tick: u32,
    /// Number of births attempted at the specified tick.
    pub count: u16,
}

/// A key on the piecewise-linear particle size curve.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParticleSizeKey {
    /// Normalized particle age, 0 to 1.
    pub age: f32,
    /// Multiplier of the source sprite size, 0 to 100.
    pub value: f32,
}

/// A key on the piecewise-linear particle color curve.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParticleColorKey {
    /// Normalized particle age, 0 to 1.
    pub age: f32,
    /// RGBA multipliers of the source sprite color, 0 to 1.
    pub value: [f32; 4],
}

/// Opt-in continuous/burst particle emitter with bounded local-space storage.
/// Existing emitters without this setting keep their original visual behavior.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ParticleSystem2D {
    /// Maximum simultaneously live particles, 1 to 4096. New births are dropped when full.
    pub capacity: u16,
    /// Continuous births per second, 0 to 4096; zero permits burst-only emitters.
    pub rate: u16,
    /// Up to 32 one-shot bursts, in strictly increasing local tick order.
    pub bursts: Vec<ParticleBurst>,
    /// Region in which particles are born.
    pub shape: ParticleShape2D,
    /// Constant local-space acceleration in world units per second squared.
    pub gravity: [f32; 2],
    /// Piecewise-linear size multipliers, up to 16 keys with ages 0 and 1 at the ends.
    pub size_curve: Vec<ParticleSizeKey>,
    /// Piecewise-linear color multipliers, up to 16 keys with ages 0 and 1 at the ends.
    pub color_curve: Vec<ParticleColorKey>,
}
impl Default for ParticleSystem2D {
    fn default() -> Self {
        Self {
            capacity: 128,
            rate: 32,
            bursts: Vec::new(),
            shape: ParticleShape2D::Point,
            gravity: [0.; 2],
            size_curve: vec![
                ParticleSizeKey { age: 0., value: 0.15 },
                ParticleSizeKey { age: 1., value: 0.15 },
            ],
            color_curve: vec![
                ParticleColorKey { age: 0., value: [1.; 4] },
                ParticleColorKey { age: 1., value: [1., 1., 1., 0.] },
            ],
        }
    }
}
impl ParticleSystem2D {
    pub(crate) fn validate(&self) -> Result<(), String> {
        fn positive(n: f32) -> bool { (0.0001..=1000.).contains(&n) }
        fn ages<I: Iterator<Item = f32>>(mut keys: I, len: usize) -> bool {
            if !(2..=16).contains(&len) || keys.next() != Some(0.) {
                return false;
            }
            let mut last = 0.;
            for age in keys {
                if !age.is_finite() || age <= last || age > 1. {
                    return false;
                }
                last = age;
            }
            last == 1.
        }
        let shape_valid = match self.shape {
            ParticleShape2D::Point => true,
            ParticleShape2D::Disk { radius } => positive(radius),
            ParticleShape2D::Rectangle { half_extents } => half_extents.into_iter().all(positive),
        };
        if !(1..=MAX_PARTICLE_SLOTS as u16).contains(&self.capacity)
            || self.rate > MAX_PARTICLE_SLOTS as u16
            || self.bursts.len() > 32
            || self.bursts.iter().any(|b| b.tick == 0 || b.count == 0 || b.count as usize > MAX_PARTICLE_SLOTS)
            || self.bursts.windows(2).any(|b| b[0].tick >= b[1].tick)
            || !shape_valid
            || self.gravity.iter().any(|g| !(-1000. ..=1000.).contains(g))
            || !ages(self.size_curve.iter().map(|k| k.age), self.size_curve.len())
            || self.size_curve.iter().any(|k| !(0. ..=100.).contains(&k.value))
            || !ages(self.color_curve.iter().map(|k| k.age), self.color_curve.len())
            || self.color_curve.iter().any(|k| k.value.iter().any(|v| !(0. ..=1.).contains(v)))
        {
            return Err("Invalid particle system capacity, emission, shape, gravity or lifetime curve".into());
        }
        Ok(())
    }
}

/// Transient particle render data. It has no entity ID of its own or gameplay components.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParticleDraw {
    /// Sprite entity supplying the transform, texture, color and draw layer.
    pub owner: Uuid,
    /// Local-space displacement from the emitter.
    pub offset: [f32; 2],
    /// Sprite size multiplier.
    pub size: f32,
    /// RGBA multiplier of the emitter sprite.
    pub color: [f32; 4],
}

/// Kind of UI control.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiKind {
    /// Background panel.
    Panel,
    /// Text label.
    Label,
    /// Clickable button.
    Button,
    /// Script-managed caption that takes keyboard and IME focus.
    TextField,
}

impl UiKind {
    /// Whether this control can be focused by a player.
    pub fn focusable(self) -> bool {
        matches!(self, Self::Button | Self::TextField)
    }
}

/// Optional MSDF title outline in screen pixels, with an sRGB color.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiOutline {
    /// Outline thickness in screen pixels, from zero through three.
    pub width_px: u8,
    /// Outline color in red, green and blue sRGB channel order.
    pub color: [u8; 3],
}

/// UI control drawn as an untextured sprite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiControl {
    /// Localization message that replaces the caption; it must exist in the project catalog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub translation: Option<Uuid>,
    /// Caption shown when the game language is English and no translation applies; at most 256 characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub english: Option<String>,
    /// Marks a button as the game settings button; not allowed on other kinds or with `toggle_effect`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub settings_button: bool,
    /// Pinned HUD gear or a normal scene button. Missing values retain legacy gear captions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_gear: Option<bool>,
    /// Graphics effect this button toggles; buttons only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub toggle_effect: Option<crate::effects::GraphicsEffect>,
    /// Kind of control.
    pub kind: UiKind,
    /// Outline for distance-field labels. Raster fallback does not add an outline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outline: Option<UiOutline>,
    /// Default caption, a single line of at most 256 characters.
    pub caption: String,
}
impl UiControl {
    /// Returns whether this is the pinned HUD settings gear. Without `pinned_gear`, a settings button counts as the gear when its caption is `⚙`.
    pub fn is_settings_gear(&self) -> bool {
        self.settings_button && self.pinned_gear.unwrap_or(self.caption == "⚙")
    }
}

impl Visual {
    fn centre() -> [f32; 2] {
        [0.5; 2]
    }

    fn is_centre(pivot: &[f32; 2]) -> bool {
        *pivot == Self::centre()
    }

    fn is_unordered(order: &i32) -> bool {
        *order == 0
    }

    fn is_unsliced(borders: &[u32; 4]) -> bool {
        *borders == [0; 4]
    }

    fn once() -> [f32; 2] {
        [1.; 2]
    }

    fn is_once(repeat: &[f32; 2]) -> bool {
        *repeat == Self::once()
    }

    /// Whether the image repeats across the sprite.
    pub fn repeats(&self) -> bool {
        !Self::is_once(&self.repeat)
    }

    /// Whether the sprite draws as nine slices.
    pub fn is_sliced(&self) -> bool {
        !Self::is_unsliced(&self.nine_slice)
    }

    /// Whether the sprite uses a drawing field that older players reject.
    pub(crate) fn uses_styles(&self) -> bool {
        self.flips_or_pivots() || self.sort_order != 0 || self.blend != BlendMode::Alpha
    }

    fn flips_or_pivots(&self) -> bool {
        self.flip_y || !Self::is_centre(&self.pivot) || self.is_sliced() || self.repeats()
    }

    /// Offset of the drawn quad's centre from the entity origin, in the entity's local
    /// space before its scale, following the pivot and both mirrors.
    pub fn pivot_offset(&self) -> glam::Vec3 {
        let [x, y] = self.render_pivot.unwrap_or(self.pivot);
        if [x, y] == Self::centre() {
            return glam::Vec3::ZERO;
        }
        let x = if self.flip_x { x - 0.5 } else { 0.5 - x };
        let y = if self.flip_y { 0.5 - y } else { y - 0.5 };
        glam::Vec3::new(x * self.size[0], y * self.size[1], 0.)
    }

    pub(crate) fn indirect_albedo(&self) -> [f32; 3] {
        self.bounce_albedo
            .unwrap_or([self.color[0], self.color[1], self.color[2]])
    }
}

impl Entity {
    /// Returns the goal rule, falling back to a legacy goal stored in platformer movement.
    pub fn goal_rule(&self) -> Option<GoalRule> {
        self.goal_rule.or_else(|| {
            let motion = self.player_controller.as_ref()?.platformer.as_ref()?;
            Some(GoalRule {
                target: motion.legacy_goal?,
                victory_label: motion.legacy_victory_label,
            })
        })
    }
    /// Sets the goal rule and clears any legacy platformer goal.
    pub fn set_goal_rule(&mut self, rule: Option<GoalRule>) {
        if let Some(motion) = self
            .player_controller
            .as_mut()
            .and_then(|c| c.platformer.as_mut())
        {
            motion.legacy_goal = None;
            motion.legacy_victory_label = None;
        }
        self.goal_rule = rule;
    }
    /// Turns platformer movement on or off for the player controller, moving a legacy goal to `goal_rule` first.
    pub fn set_platformer_movement(&mut self, enabled: bool) {
        self.set_goal_rule(self.goal_rule());
        if let Some(controller) = self.player_controller.as_mut() {
            if enabled {
                controller
                    .platformer
                    .get_or_insert_with(|| Platformer::new(self.transform.position[1]));
            } else {
                controller.platformer = None;
            }
        }
    }
    /// Returns the platformer motion clips, if any.
    pub fn motion_clips(&self) -> Option<&crate::motion::MotionClips> {
        self.player_controller
            .as_ref()?
            .platformer
            .as_ref()?
            .animation
            .as_ref()
    }
    /// Creates a UI control of the given kind with a new ID.
    pub fn ui_control(kind: UiKind, position: [f32; 3]) -> Self {
        Self::ui_control_with_id(Uuid::new_v4(), kind, position)
    }
    pub(crate) fn ui_control_with_id(id: Uuid, kind: UiKind, position: [f32; 3]) -> Self {
        let (name, color) = match kind {
            UiKind::Panel => ("Panel", [0.06, 0.08, 0.10, 0.80]),
            UiKind::Label => ("Label", [1.; 4]),
            UiKind::Button => ("Button", [0.16, 0.32, 0.55, 1.]),
            UiKind::TextField => ("Text field", [0.08, 0.12, 0.18, 1.]),
        };
        let mut entity = Self::sprite_with_id(id, name, position, [2.8, 0.7, 1.], color);
        entity.ui = Some(UiControl {
            translation: None,
            english: None,
            settings_button: false,
            pinned_gear: None,
            toggle_effect: None,
            outline: None,
            kind,
            caption: if kind == UiKind::TextField { String::new() } else { name.into() },
        });
        entity
    }
    /// Creates an entity with only a name and position and a new ID.
    pub fn empty(name: &str, position: [f32; 3]) -> Self {
        Self::empty_with_id(Uuid::new_v4(), name, position)
    }
    pub(crate) fn empty_with_id(id: Uuid, name: &str, position: [f32; 3]) -> Self {
        Self {
            gameplay: Default::default(),
            id,
            name: name.into(),
            parent: None,
            camera: None,
            goal_rule: None,
            pressure_plate: None,
            door_sequence: None,
            npc_follow: None,
            npc_guard: None,
            parallax: None,
            animation_set: None,
            animation_asset: None,
            audio_volume: None,
            collider: None,
            joint: None,
            physics_field: None,
            dash: None,
            light: None,
            glow: false,
            film_grain: false,
            water: None,
            group: false,
            ui: None,
            sound: None,
            emitter: None,
            disc_material: false,
            scanlines: false,
            transform: Transform {
                position,
                ..Default::default()
            },
            draw_layer: None,
            visual: None,
            body: None,
            player_controller: None,
            script: None,
            components: BTreeMap::new(),
            prefab: None,
        }
    }

    /// Creates an untextured sprite with a new ID.
    pub fn sprite(name: &str, position: [f32; 3], size: [f32; 3], color: [f32; 4]) -> Self {
        Self::sprite_with_id(Uuid::new_v4(), name, position, size, color)
    }
    pub(crate) fn sprite_with_id(
        id: Uuid,
        name: &str,
        position: [f32; 3],
        size: [f32; 3],
        color: [f32; 4],
    ) -> Self {
        Self {
            visual: Some(Visual {
                material_asset: None,
                material_program: None,
                animation: None,
                region: None,
                render_pivot: None,
                render_trim: None,
                render_protection: None,
                material: None,
                bounce_albedo: None,
                unlit: false,
                flip_x: false,
                flip_y: false,
                pivot: [0.5; 2],
                sort_order: 0,
                blend: BlendMode::Alpha,
                nine_slice: [0; 4],
                repeat: [1.; 2],
                shape: Shape::Sprite,
                size,
                color,
                texture: None,
                viewport_texture: None,
            }),
            ..Self::empty_with_id(id, name, position)
        }
    }
}

/// One scene: its entities, tile map, and scene-wide rendering, audio and logic settings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Scene {
    /// Transient, render-only particle instances. Never written to scene documents or checkpoints.
    #[serde(skip)]
    pub particle_draws: Vec<ParticleDraw>,
    /// Presentation-only fixed-tick material time in seconds.
    #[serde(skip)]
    pub material_time: f32,
    /// Post-process effect stack.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub post_process: Vec<crate::material::PostEffect>,
    /// Audio bus mix; omitted when default.
    #[serde(default, skip_serializing_if = "crate::audio_mix::Mix::is_default")]
    pub audio_mix: crate::audio_mix::Mix,
    /// Logic graphs of this scene.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub logic_graphs: Vec<crate::logic_graph::Graph>,
    /// Directed cue sequences of this scene.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sequences: Vec<crate::direction::Sequence>,
    /// Enables the Rapier physics world for props in this scene.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rapier_props: bool,
    /// Lets platformer players push Rapier props.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rapier_player_push: bool,
    /// Editor categories. Folder membership never affects transforms or runtime ownership.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub folders: BTreeMap<String, BTreeSet<Uuid>>,
    /// Frame clips that animate tiles, keyed by tile texture ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tile_clips: BTreeMap<Uuid, crate::authoring::FrameClip>,
    /// Independent frame clips linked to definitions by stable ID.
    #[serde(default, skip_serializing_if = "crate::tile_animation::TileAnimations::is_empty")]
    pub tile_animations: crate::tile_animation::TileAnimations,
    /// Camera that follows the player; zoom 0.2 to 500.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub player_camera: Option<crate::camera::PlayerCamera2D>,
    /// Renders materials in monochrome.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub monochrome_materials: bool,
    /// Samples sprite textures with smooth filtering.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub smooth_sprites: bool,
    /// 2D graphics effect settings.
    #[serde(default, skip_serializing_if = "crate::effects::Graphics2D::disabled")]
    pub graphics: crate::effects::Graphics2D,
    /// Tile map layers in order; defaults to the built-in layers.
    #[serde(
        default = "crate::tilemap::defaults",
        skip_serializing_if = "crate::tilemap::default_layers"
    )]
    pub layers: Vec<crate::tilemap::LayerInfo>,
    /// Placed tiles, at most one per layer cell.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tiles: Vec<crate::tilemap::Tile>,
    /// Persistent scene ID.
    pub id: Uuid,
    /// Scene name.
    pub name: String,
    /// Entities of this scene.
    pub entities: Vec<Entity>,
}

/// Playback range of a sound asset, in seconds. Every field is optional.
#[derive(Default, Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct SoundClip {
    /// Loops the clip; ignored when a breakpoint is set.
    pub looping: bool,
    /// Start offset in seconds; defaults to the beginning.
    pub start: Option<f64>,
    /// End time in seconds, after `start`.
    pub end: Option<f64>,
    /// Time in seconds where playback stops instead of `end`, between `start` and `end`.
    pub breakpoint: Option<f64>,
}
/// Sound source attached to an entity.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Sound2D {
    /// Mix bus the sound plays through.
    #[serde(default, skip_serializing_if = "crate::audio_mix::Bus::is_default")]
    pub bus: crate::audio_mix::Bus,
    /// Audible radius in world units for spatial falloff, 0.05 to 10000; `None` plays without spatial falloff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub radius: Option<f32>,
    /// Project path of the sound asset (wav, ogg, mp3 or flac).
    pub source: Option<String>,
    /// Gain from 0 to 1. Defaults to 1.
    pub volume: f32,
    /// Plays the sound on start. Defaults to true; otherwise it plays only when cued.
    pub autoplay: bool,
    /// Playback range.
    pub clip: SoundClip,
}
impl Default for Sound2D {
    fn default() -> Self {
        Self {
            radius: None,
            bus: Default::default(),
            source: None,
            volume: 1.,
            autoplay: true,
            clip: SoundClip::default(),
        }
    }
}
/// Checks a sound asset path: at most 1024 bytes of `/`-separated, non-empty components of at most 255 bytes without leading dots, backslashes, colons or control characters, ending in a wav, ogg, mp3 or flac extension.
pub fn validate_sound_path(path: &str) -> Result<(), String> {
    validate_sound_path_ref(path).map_err(String::from)
}

pub(crate) fn validate_sound_path_ref(path: &str) -> Result<(), &'static str> {
    let mut parts = path.split('/');
    if path.len() > 1024
        || !parts.all(|p| {
            !p.is_empty()
                && !p.starts_with('.')
                && p.len() <= 255
                && !p.contains(['\\', ':'])
                && !p.chars().any(char::is_control)
        })
        || !path.rsplit_once('.').is_some_and(|(_, ext)| {
            ["wav", "ogg", "mp3", "flac"]
                .iter()
                .any(|e| ext.eq_ignore_ascii_case(e))
        })
    {
        return Err("Invalid sound asset path");
    }
    Ok(())
}
impl SoundClip {
    /// Checks that times are finite and within 0 to 86400 seconds, `end` follows `start`, and `breakpoint` lies between them.
    pub fn validate(&self) -> Result<(), String> {
        let start = self.start.unwrap_or(0.);
        if [self.start, self.end, self.breakpoint]
            .into_iter()
            .flatten()
            .any(|s| !s.is_finite() || s < 0. || s > 86400.)
            || self.end.is_some_and(|e| e <= start)
            || self
                .breakpoint
                .is_some_and(|b| b < start || self.end.is_some_and(|e| b > e))
        {
            return Err("Invalid audio clip range (seconds)".into());
        }
        Ok(())
    }
}

/// MIR project: settings, scenes, scripts and assets saved as one file.
///
/// Deserializing a project first upgrades the document from its `schema_version` with
/// [`crate::migrate::PROJECT`], so older saved projects load as the current schema and
/// newer ones are refused.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(remote = "Self", deny_unknown_fields)]
pub struct Project {
    /// Additional scenes and the links between them; empty for single-scene projects.
    #[serde(
        default,
        skip_serializing_if = "crate::authoring::SceneGraph::is_empty"
    )]
    pub flow: crate::authoring::SceneGraph,
    /// File schema version; must equal [`SCHEMA_VERSION`].
    #[serde(serialize_with = "serialize_schema_version")]
    pub schema_version: u32,
    /// Persistent project ID.
    pub id: Uuid,
    /// Project name: not blank, at most 128 bytes.
    pub name: String,
    /// Project-wide settings.
    #[serde(default)]
    pub settings: ProjectSettings,
    /// Top-level scene; any other scenes live in `flow`.
    pub scene: Scene,
    /// Script sources keyed by `scripts/` path; at most 128 scripts and 2 MiB in total.
    pub scripts: BTreeMap<String, String>,
    /// Base64 Wasm modules supplied by the editor when preparing a playable game.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rust_modules: BTreeMap<String, String>,
    /// Custom component definitions keyed by name.
    #[serde(default)]
    pub components: BTreeMap<String, ComponentDefinition>,
    /// Custom systems that run scripts over component queries.
    #[serde(default)]
    pub systems: Vec<SystemDefinition>,
    /// User event declarations keyed by name; scripts, scene rules and logic graphs use them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub events: BTreeMap<String, EventDefinition>,
    /// Timer definitions (see [`crate::time`]); scripts, rules and logic graphs start them
    /// and each sends its user event on expiry.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub timers: Vec<crate::time::TimerDefinition>,
    /// Texture assets keyed by ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub textures: BTreeMap<Uuid, crate::texture::TextureAsset>,
    /// Optional sprite sheets keyed by PNG texture ID. A sprite or tile stores
    /// the chosen rectangle by value, independent of later catalog edits.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sprite_sheets: BTreeMap<Uuid, crate::texture::SpriteSheet>,
    /// Playback ranges keyed by sound asset path; at most 1024.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sound_clips: BTreeMap<String, SoundClip>,
    /// Shared sprite animation assets keyed by ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub animation_assets: BTreeMap<Uuid, crate::animation::AnimationAsset>,
    /// Prefabs keyed by ID (see [`crate::prefab`]). The game ID covers only prefabs that
    /// can spawn at runtime, without instance links.
    #[serde(
        default,
        skip_serializing_if = "crate::prefab::skip_prefabs",
        serialize_with = "crate::prefab::serialize_prefabs"
    )]
    pub prefabs: BTreeMap<Uuid, crate::prefab::Prefab>,
}

impl Serialize for Project {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Project::serialize(self, serializer)
    }
}

impl<'de> Deserialize<'de> for Project {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let mut value = crate::migrate::read_document(deserializer)?;
        crate::migrate::upgrade(&mut value, &crate::migrate::PROJECT).map_err(D::Error::custom)?;
        Project::deserialize(value).map_err(D::Error::custom)
    }
}

/// Pixel sizes of the project's native application and launcher icons.
pub const GAME_ICON_SIZES: [u32; 9] = [16, 24, 32, 48, 64, 128, 256, 512, 1024];

/// Project-wide game settings and capacity limits.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectSettings {
    /// Shared materials keyed by ID; at most 256.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub materials: BTreeMap<Uuid, crate::material::MaterialAsset>,
    /// Game state tables keyed by ID.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub state_tables: BTreeMap<Uuid, crate::game_state::Table>,
    /// Game variables keyed by ID.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub game_variables: BTreeMap<Uuid, crate::gameplay::Variable>,
    /// Persists game progress between play sessions.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub save_game_progress: bool,
    /// Opt-in, versioned game progress slots.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub save: Option<crate::save::Schema>,
    /// Project-relative TrueType or OpenType files for UI text. First font is preferred.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ui_fonts: Vec<String>,
    /// Translation catalog.
    #[serde(
        default,
        skip_serializing_if = "crate::localization::Catalog::is_default"
    )]
    pub localization: crate::localization::Catalog,
    /// Input bindings.
    #[serde(default, skip_serializing_if = "crate::input::Bindings::is_default")]
    pub bindings: crate::input::Bindings,
    /// Title shown for the game, at most 256 bytes; a blank title falls back to the project name.
    pub game_title: String,
    /// Marks a 2D project, which forbids cubes and rotation about X or Y.
    pub two_dimensional: bool,
    /// ICO file used as the game's native icon.
    pub icon: Option<GameIcon>,
    /// PNG game icon textures keyed by pixel size from [`GAME_ICON_SIZES`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub game_icons: BTreeMap<u32, Uuid>,
    /// Editor 2D grid spacing in world units, 0.01 to 10000.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub editor_grid_2d: Option<f32>,
    /// Maximum simultaneous 2D lights, 0 to 16. Excess lights do not illuminate the scene.
    /// Lights are selected in scene order; 0 disables illumination, and the default is 4.
    #[serde(skip_serializing_if = "is_default_light_limit")]
    pub light_limit: usize,
    /// Maximum entities per scene, a power of two. Defaults to [`MAX_ENTITIES`].
    pub max_entities: usize,
    /// Maximum custom components, a power of two. Defaults to [`MAX_COMPONENTS`].
    pub max_components: usize,
    /// Maximum custom systems, a power of two. Defaults to [`MAX_SYSTEMS`].
    pub max_systems: usize,
    /// Per-component limit on how many entities in a scene may carry it.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub max_component_instances: BTreeMap<String, usize>,
    /// Budgets of one Rust script callback; omitted from the file while they keep their
    /// defaults.
    #[serde(skip_serializing_if = "ScriptLimits::is_default")]
    pub script_limits: ScriptLimits,
    /// Running timer and tween capacities of a scene world; omitted from the file while
    /// they keep their defaults.
    #[serde(skip_serializing_if = "crate::time::TimeSettings::is_default")]
    pub time: crate::time::TimeSettings,
    /// Physics model of the project; omitted from the file while it is the default
    /// (`v1`), so projects that never chose keep their bytes, game ID and state hashes.
    #[serde(skip_serializing_if = "PhysicsSettings::is_default")]
    pub physics: PhysicsSettings,
}

/// Physics model a project runs (`settings.physics.version`).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum PhysicsVersion {
    /// Axis-swept kinematic bodies, with Rapier only for the props of scenes that set
    /// `rapier_props`.
    #[default]
    V1,
    /// Every body in one Rapier world: static bodies and tiles as fixed colliders, every
    /// dynamic body as a Rapier body, and player controllers as kinematic characters.
    V2,
}

impl PhysicsVersion {
    /// The name the project file uses: `v1` or `v2`.
    pub fn name(self) -> &'static str {
        match self {
            Self::V1 => "v1",
            Self::V2 => "v2",
        }
    }

    /// Reads a name the project file uses.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "v1" => Some(Self::V1),
            "v2" => Some(Self::V2),
            _ => None,
        }
    }
}

/// Default physics v2 gravity in world units per second squared.
pub const DEFAULT_GRAVITY: [f32; 2] = [0., -9.8];

fn is_default_gravity(value: &[f32; 2]) -> bool {
    *value == DEFAULT_GRAVITY
}

/// Project physics settings. Changing the version changes how every body moves, so
/// editors switch it with a dedicated edit rather than a settings update.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct PhysicsSettings {
    /// Physics model; `v1` when absent.
    pub version: PhysicsVersion,
    /// Physics v2 gravity vector. Each component is in -1000 to 1000 world units per second squared.
    #[serde(skip_serializing_if = "is_default_gravity")]
    pub gravity: [f32; 2],
}

impl Default for PhysicsSettings {
    fn default() -> Self {
        Self {
            version: PhysicsVersion::default(),
            gravity: DEFAULT_GRAVITY,
        }
    }
}

impl PhysicsSettings {
    /// Whether these are the defaults, which the project file omits.
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Most fuel a project may give one script callback.
pub const MAX_SCRIPT_FUEL: u64 = 5_000_000;
/// Most linear memory a project may give one script instance, in bytes.
pub const MAX_SCRIPT_MEMORY: u32 = 16 * 1024 * 1024;
/// Most commands one script callback may queue; equal to the tick's game command queue.
pub const MAX_SCRIPT_COMMANDS: u32 = 1024;
/// Most consecutive traps a project may allow before a `mir_v2` script is disabled.
pub const MAX_CONSECUTIVE_TRAPS: u32 = 100;

/// Budgets of one Rust script callback. The defaults are the limits every script had before
/// the budgets became settings; a project may raise them up to the engine caps
/// ([`MAX_SCRIPT_FUEL`], [`MAX_SCRIPT_MEMORY`], [`MAX_SCRIPT_COMMANDS`],
/// [`MAX_CONSECUTIVE_TRAPS`]) but not lower them.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ScriptLimits {
    /// Fuel (roughly Wasm instructions) one callback may use; 200,000 by default.
    pub fuel_per_callback: u64,
    /// Linear memory of one script instance in bytes, a multiple of 64 KiB; 2 MiB by default.
    pub memory_bytes: u32,
    /// Commands one callback may queue; 256 by default.
    pub commands_per_callback: u32,
    /// Consecutive failed calls after which a `mir_v2` script is disabled; 3 by default.
    /// `mir_v1` scripts are always disabled by their first failure.
    pub consecutive_traps: u32,
}

impl Default for ScriptLimits {
    fn default() -> Self {
        Self {
            fuel_per_callback: 200_000,
            memory_bytes: 2 * 1024 * 1024,
            commands_per_callback: 256,
            consecutive_traps: 3,
        }
    }
}

impl ScriptLimits {
    /// Whether every budget has its default value.
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Checks that every budget is at least its default and at most the engine cap, and that
    /// the memory is a whole number of 64 KiB pages.
    pub fn validate(&self) -> Result<(), String> {
        let default = Self::default();
        let check = |name: &str, value: u64, min: u64, max: u64| {
            if (min..=max).contains(&value) {
                Ok(())
            } else {
                Err(format!(
                    "script_limits.{name} must be between {min} and {max} (got {value})"
                ))
            }
        };
        check(
            "fuel_per_callback",
            self.fuel_per_callback,
            default.fuel_per_callback,
            MAX_SCRIPT_FUEL,
        )?;
        check(
            "memory_bytes",
            u64::from(self.memory_bytes),
            u64::from(default.memory_bytes),
            u64::from(MAX_SCRIPT_MEMORY),
        )?;
        if !self.memory_bytes.is_multiple_of(64 * 1024) {
            return Err("script_limits.memory_bytes must be a multiple of 65536".into());
        }
        check(
            "commands_per_callback",
            u64::from(self.commands_per_callback),
            u64::from(default.commands_per_callback),
            u64::from(MAX_SCRIPT_COMMANDS),
        )?;
        check(
            "consecutive_traps",
            u64::from(self.consecutive_traps),
            1,
            u64::from(MAX_CONSECUTIVE_TRAPS),
        )
    }
}
fn is_default_light_limit(limit: &usize) -> bool {
    *limit == crate::effects::DEFAULT_LIGHT_LIMIT
}

impl Default for ProjectSettings {
    fn default() -> Self {
        Self {
            game_variables: BTreeMap::new(),
            materials: BTreeMap::new(),
            state_tables: BTreeMap::new(),
            save_game_progress: false,
            save: None,
            ui_fonts: Vec::new(),
            localization: Default::default(),
            bindings: Default::default(),
            game_title: String::new(),
            two_dimensional: false,
            icon: None,
            game_icons: BTreeMap::new(),
            editor_grid_2d: None,
            light_limit: crate::effects::DEFAULT_LIGHT_LIMIT,
            max_entities: MAX_ENTITIES,
            max_components: MAX_COMPONENTS,
            max_systems: MAX_SYSTEMS,
            max_component_instances: BTreeMap::new(),
            script_limits: ScriptLimits::default(),
            time: Default::default(),
            physics: Default::default(),
        }
    }
}
/// ICO file used as the game's native icon.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct GameIcon {
    /// File name: not blank, at most 512 bytes, without control characters.
    pub name: String,
    /// Raw ICO bytes, at most [`MAX_ICON_BYTES`].
    pub data: Vec<u8>,
}

/// Borrowed ICO image descriptors; each image is copied into an RT_ICON resource.
#[derive(Debug)]
pub struct IconImage<'a> {
    /// 16-byte ICO directory entry.
    pub directory: &'a [u8],
    /// Image data the entry points to.
    pub bytes: &'a [u8],
}
impl GameIcon {
    /// Checks the icon name and size, then parses the ICO into its images. Accepts 1 to 32 editor-normalized, uncompressed 32-bit images.
    pub fn images(&self) -> Result<Vec<IconImage<'_>>, String> {
        let bytes = &self.data;
        if self.name.trim().is_empty()
            || self.name.len() > 512
            || self.name.chars().any(char::is_control)
            || bytes.len() > MAX_ICON_BYTES
            || bytes.len() < 6
            || bytes[..4] != [0, 0, 1, 0]
        {
            return Err("Game icon must be a valid ICO file up to 256 KiB".into());
        }
        let count = u16::from_le_bytes([bytes[4], bytes[5]]) as usize;
        if !(1..=32).contains(&count) || bytes.len() < 6 + count * 16 {
            return Err("ICO image directory is invalid".into());
        }
        let mut images = Vec::with_capacity(count);
        for entry in bytes[6..6 + count * 16].as_chunks::<16>().0 {
            let length = u32::from_le_bytes(entry[8..12].try_into().unwrap()) as usize;
            let offset = u32::from_le_bytes(entry[12..16].try_into().unwrap()) as usize;
            let end = offset
                .checked_add(length)
                .ok_or("ICO image length overflow")?;
            if offset < 6 + count * 16 || length < 8 || end > bytes.len() || entry[3] != 0 {
                return Err("ICO image leaves the file bounds".into());
            }
            let image = &bytes[offset..end];
            let width = if entry[0] == 0 { 256 } else { entry[0] as u32 };
            let height = if entry[1] == 0 { 256 } else { entry[1] as u32 };
            // Persist the editor's normalized format only. This guarantees that
            // every accepted icon can supply both the PE resource and the same
            // RGBA pixels for the native window; PNG-compressed ICO frames and
            // legacy palettes need conversion in the picker before persistence.
            if image.len() < 40
                || u32::from_le_bytes(image[..4].try_into().unwrap()) != 40
                || i32::from_le_bytes(image[4..8].try_into().unwrap()) != width as i32
                || i32::from_le_bytes(image[8..12].try_into().unwrap()) != height as i32 * 2
                || u16::from_le_bytes(image[12..14].try_into().unwrap()) != 1
                || u16::from_le_bytes(image[14..16].try_into().unwrap()) != 32
                || u16::from_le_bytes(entry[4..6].try_into().unwrap()) != 1
                || u16::from_le_bytes(entry[6..8].try_into().unwrap()) != 32
                || u32::from_le_bytes(image[16..20].try_into().unwrap()) != 0
            {
                return Err(
                    "Game icons must use editor-normalized uncompressed 32-bit ICO images".into(),
                );
            }
            let row = width as usize * 4;
            let mask = (width as usize).div_ceil(32) * 4;
            if image.len() < 40 + (row + mask) * height as usize {
                return Err("ICO bitmap alpha pixels or mask are truncated".into());
            }
            images.push(IconImage {
                directory: entry,
                bytes: image,
            });
        }
        Ok(images)
    }

    /// The editor normalizes imported artwork to a 32-bit DIB ICO so the same
    /// pixels can set the native player window icon without a platform decoder.
    pub fn rgba(&self) -> Option<(u32, u32, Vec<u8>)> {
        for image in self.images().ok()? {
            let dib = image.bytes;
            if dib.len() < 40 || u32::from_le_bytes(dib[..4].try_into().ok()?) != 40 {
                continue;
            }
            let width = i32::from_le_bytes(dib[4..8].try_into().ok()?);
            let doubled_height = i32::from_le_bytes(dib[8..12].try_into().ok()?);
            if !(1..=256).contains(&width)
                || !(2..=512).contains(&doubled_height)
                || doubled_height % 2 != 0
                || u16::from_le_bytes(dib[14..16].try_into().ok()?) != 32
                || u32::from_le_bytes(dib[16..20].try_into().ok()?) != 0
            {
                continue;
            }
            let height = doubled_height as usize / 2;
            let width = width as usize;
            let pixels = dib.get(40..40 + width * height * 4)?;
            let mut rgba = vec![0; pixels.len()];
            for y in 0..height {
                for x in 0..width {
                    let source = ((height - 1 - y) * width + x) * 4;
                    let target = (y * width + x) * 4;
                    rgba[target..target + 4].copy_from_slice(&[
                        pixels[source + 2],
                        pixels[source + 1],
                        pixels[source],
                        pixels[source + 3],
                    ]);
                }
            }
            return Some((width as u32, height as u32, rgba));
        }
        None
    }
}
impl ProjectSettings {
    /// Apply this when authoring new limits. Reading an older project preserves its limits.
    pub fn align_capacities(&mut self, previous: Option<&Self>) -> Result<(), String> {
        let align = |n: usize, old: Option<usize>| {
            if Some(n) == old {
                return Ok(n);
            }
            n.checked_next_power_of_two()
                .filter(|_| n != 0)
                .ok_or_else(|| {
                    "Capacity must be positive and fit the machine address space".to_owned()
                })
        };
        let limits = (
            align(self.max_entities, previous.map(|p| p.max_entities))?,
            align(self.max_components, previous.map(|p| p.max_components))?,
            align(self.max_systems, previous.map(|p| p.max_systems))?,
        );
        (self.max_entities, self.max_components, self.max_systems) = limits;
        Ok(())
    }
    /// Checks bindings, localization, icon sizes, title, grid spacing, capacities against the build limits, the ICO icon, the script limits and the time capacities.
    pub fn validate(&self) -> Result<(), String> {
        if self.light_limit > crate::effects::MAX_LIGHT_LIMIT {
            return Err(format!("2D light limit must be 0 to {}", crate::effects::MAX_LIGHT_LIMIT));
        }
        self.bindings.validate()?;
        if self.physics.version == PhysicsVersion::V1 && self.physics.gravity != DEFAULT_GRAVITY {
            return Err("Custom project gravity requires physics v2".into());
        }
        if !self
            .physics
            .gravity
            .iter()
            .all(|v| (-1000.0..=1000.).contains(v))
        {
            return Err("Project gravity components must be in -1000..=1000".into());
        }
        self.localization.validate()?;
        if let Some(size) = self
            .game_icons
            .keys()
            .find(|size| !GAME_ICON_SIZES.contains(size))
        {
            return Err(format!("지원하지 않는 게임 아이콘 크기입니다 ({size}px)."));
        }
        if self.game_title.len() > 256 || self.game_title.chars().any(char::is_control) {
            return Err("Game title must be at most 256 bytes without control characters".into());
        }
        if self
            .editor_grid_2d
            .is_some_and(|n| !(0.01..=10000.).contains(&n))
        {
            return Err("2D grid spacing must be between 0.01 and 10000 world units".into());
        }
        if [self.max_entities, self.max_components, self.max_systems]
            .iter()
            .any(|&n| n == 0 || n.checked_next_power_of_two().is_none())
        {
            return Err("Capacity must be positive and fit the machine address space".into());
        }
        for (name, configured, ceiling) in [
            (
                "MIR_MAX_ENTITIES",
                self.max_entities,
                option_env!("MIR_MAX_ENTITIES").map(|_| MAX_ENTITIES),
            ),
            (
                "MIR_MAX_COMPONENTS",
                self.max_components,
                option_env!("MIR_MAX_COMPONENTS").map(|_| MAX_COMPONENTS),
            ),
            (
                "MIR_MAX_SYSTEMS",
                self.max_systems,
                option_env!("MIR_MAX_SYSTEMS").map(|_| MAX_SYSTEMS),
            ),
        ] {
            if let Some(max) = ceiling
                && configured > max
            {
                return Err(format!(
                    "Project capacity {configured} exceeds this build's {name}={max}"
                ));
            }
        }
        if let Some(icon) = &self.icon {
            icon.images()?;
        }
        self.script_limits.validate()?;
        self.time.validate()
    }
}

pub(crate) type ComponentValues = BTreeMap<String, BTreeMap<String, serde_json::Value>>;

/// Kind of project asset an `asset` field refers to.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AssetKind {
    /// UUID of an entry in the project's `textures` registry. Packages keep referenced
    /// textures.
    Texture,
    /// Project-relative path of a sound file. Packages keep referenced sounds.
    Sound,
}

/// Most options an `enum` field declares.
pub const MAX_ENUM_OPTIONS: usize = 64;
/// Most entries a `list` field's `max` allows.
pub const MAX_LIST_LENGTH: u16 = 64;
/// Most user events a project declares.
pub const MAX_EVENTS: usize = 64;
/// Most payload fields one user event declares.
pub const MAX_EVENT_FIELDS: usize = 16;
/// Largest string, enum option or sound path one user event field carries, in bytes.
pub const MAX_EVENT_TEXT_BYTES: usize = 256;
/// Most user events emitted in one fixed tick; further emits are dropped.
pub const MAX_USER_EVENTS_PER_TICK: usize = 256;
/// Payload budget of one fixed tick in bytes. Each field and list entry counts the size of
/// [`crate::runtime::events::UserValue`], and each text value adds its bytes. Further emits are dropped.
pub const MAX_USER_PAYLOAD_BYTES_PER_TICK: usize = 32 * 1024;
/// Serialized `type` names of the custom field types, in declaration order.
pub const FIELD_TYPE_NAMES: [&str; 9] = [
    "number", "boolean", "string", "vec2", "color", "entity", "asset", "enum", "list",
];

/// Value type of a custom component field.
///
/// In the project file a field is `{"type": …, "default": …}`. `asset` adds
/// `"asset": "texture" | "sound"`, `enum` adds `"options": [...]`, and `list` adds
/// `"item": {"type": …}` and `"max": n`.
#[derive(Debug, Clone, PartialEq)]
pub enum FieldType {
    /// Finite number with magnitude at most 1e9.
    Number,
    /// `true` or `false`.
    Boolean,
    /// String of at most 4096 bytes.
    String,
    /// `[x, y]`, each a finite number with magnitude at most 1e9.
    Vec2,
    /// `[r, g, b, a]`, each between 0 and 1.
    Color,
    /// UUID of an entity in the same scene, or `null`. Lookups of a target that no longer
    /// exists return nothing; deleting the target clears the field.
    Entity,
    /// Reference to a project asset, or `null`: a UUID for textures, a path for sounds.
    Asset(AssetKind),
    /// One of the declared option strings (1 to [`MAX_ENUM_OPTIONS`], each 1 to 64 bytes).
    Enum(Vec<String>),
    /// At most `max` values of `item`: a number, boolean, string, enum, entity or asset type.
    /// `max` is 1 to [`MAX_LIST_LENGTH`]. Entity and asset entries may be `null`.
    List {
        /// Type of each entry.
        item: Box<FieldType>,
        /// Most entries the list holds.
        max: u16,
    },
}

/// Declared field of a custom component.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "FieldFile", into = "FieldFile")]
pub struct FieldDefinition {
    /// Value type, stored as `type` with its parameters.
    pub kind: FieldType,
    /// Default value; it must match the type. Entity and asset fields default to `null` and
    /// lists to `[]`; the file omits a `null` default. List defaults hold no `null` entries.
    pub default: serde_json::Value,
}

/// File form of a field type. `type` comes first, so the three original types keep their
/// serialized bytes and the project's game ID.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TypeFile {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    asset: Option<AssetKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    options: Option<Vec<String>>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FieldFile {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    asset: Option<AssetKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    options: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    item: Option<TypeFile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max: Option<u16>,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    default: serde_json::Value,
}

impl TypeFile {
    fn of(kind: &FieldType) -> Self {
        let (name, asset, options) = match kind {
            FieldType::Number => ("number", None, None),
            FieldType::Boolean => ("boolean", None, None),
            FieldType::String => ("string", None, None),
            FieldType::Vec2 => ("vec2", None, None),
            FieldType::Color => ("color", None, None),
            FieldType::Entity => ("entity", None, None),
            FieldType::Asset(kind) => ("asset", Some(*kind), None),
            FieldType::Enum(options) => ("enum", None, Some(options.clone())),
            FieldType::List { .. } => ("list", None, None),
        };
        Self {
            kind: name.into(),
            asset,
            options,
        }
    }

    fn kind(self, list: Option<(Option<TypeFile>, Option<u16>)>) -> Result<FieldType, String> {
        let unexpected = |key: &str| Err(format!("Field type {} does not take `{key}`", self.kind));
        if self.asset.is_some() && self.kind != "asset" {
            return unexpected("asset");
        }
        if self.options.is_some() && self.kind != "enum" {
            return unexpected("options");
        }
        if self.kind != "list"
            && list
                .as_ref()
                .is_some_and(|(i, m)| i.is_some() || m.is_some())
        {
            return unexpected("item");
        }
        Ok(match self.kind.as_str() {
            "number" => FieldType::Number,
            "boolean" => FieldType::Boolean,
            "string" => FieldType::String,
            "vec2" => FieldType::Vec2,
            "color" => FieldType::Color,
            "entity" => FieldType::Entity,
            "asset" => FieldType::Asset(self.asset.ok_or("Asset fields need `asset`")?),
            "enum" => FieldType::Enum(self.options.ok_or("Enum fields need `options`")?),
            "list" => {
                let Some((Some(item), Some(max))) = list else {
                    return Err("List fields need `item` and `max`; lists do not nest".into());
                };
                FieldType::List {
                    item: Box::new(item.kind(None)?),
                    max,
                }
            }
            other => return Err(format!("Unknown component field type: {other}")),
        })
    }
}

impl From<FieldDefinition> for FieldFile {
    fn from(mut field: FieldDefinition) -> Self {
        canonical_number(&mut field.default);
        let (item, max) = match &field.kind {
            FieldType::List { item, max } => (Some(TypeFile::of(item)), Some(*max)),
            _ => (None, None),
        };
        let kind = TypeFile::of(&field.kind);
        Self {
            kind: kind.kind,
            asset: kind.asset,
            options: kind.options,
            item,
            max,
            default: field.default,
        }
    }
}

impl TryFrom<FieldFile> for FieldDefinition {
    type Error = String;
    fn try_from(file: FieldFile) -> Result<Self, String> {
        let kind = TypeFile {
            kind: file.kind,
            asset: file.asset,
            options: file.options,
        }
        .kind(Some((file.item, file.max)))?;
        let mut default = file.default;
        canonical_number(&mut default);
        let default = match (&kind, default) {
            (FieldType::List { .. }, serde_json::Value::Null) => {
                serde_json::Value::Array(Vec::new())
            }
            (FieldType::Entity | FieldType::Asset(_), value) => value,
            (_, serde_json::Value::Null) => {
                return Err("Component fields of this type need a default".into());
            }
            (_, value) => value,
        };
        Ok(Self { kind, default })
    }
}

/// Custom component schema.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ComponentDefinition {
    /// Fields keyed by name; at most 32.
    pub fields: BTreeMap<String, FieldDefinition>,
}

/// Declared user event: the payload fields available to senders and receivers.
///
/// Fields use the component field types. Defaults fill fields an emit leaves unset.
/// Strings and sound paths, including list entries, hold at most [`MAX_EVENT_TEXT_BYTES`].
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventDefinition {
    /// Payload fields keyed by name; at most [`MAX_EVENT_FIELDS`].
    pub fields: BTreeMap<String, FieldDefinition>,
    /// Former names accepted by script lookups. Authored references use the canonical name.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub aliases: BTreeSet<String>,
}

/// A scene rule or logic graph sending a declared user event with literal payload fields.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventEmission {
    /// Name of a user event declared by the project.
    pub event: String,
    /// An entity in the scene's world to address, or `None` to broadcast.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<Uuid>,
    /// Values to override. Omitted fields keep the defaults from the declaration.
    // Draft editor builds wrote `fields`. Read it without changing the saved spelling.
    #[serde(
        default,
        alias = "fields",
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "read_event_payload"
    )]
    pub payload: BTreeMap<String, serde_json::Value>,
}

fn read_event_payload<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, serde_json::Value>, D::Error> {
    let mut payload = BTreeMap::deserialize(deserializer)?;
    payload.values_mut().for_each(canonical_number);
    Ok(payload)
}

impl EventEmission {
    pub(crate) fn validate(&self, scene: &Scene, project: &Project) -> Result<(), String> {
        let definition = project.events.get(&self.event)
            .ok_or_else(|| format!("User event {:?} is not declared", self.event))?;
        if let Some(target) = self.target
            && crate::scene_graph::authored_target(project, scene, target).is_none()
        {
            return Err(format!("User event {:?} targets an entity outside the scene: {target}", self.event));
        }
        for (name, value) in &self.payload {
            let field = definition.fields.get(name)
                .ok_or_else(|| format!("User event {} has no field {name:?}", self.event))?;
            field.validate_value(value)
                .map_err(|error| format!("User event {}.{name}: {error}", self.event))?;
            if !event_text_fits(value) {
                return Err(format!("User event {}.{name}: text holds at most {MAX_EVENT_TEXT_BYTES} bytes", self.event));
            }
            let mut missing_texture = None;
            field.kind.references(value, &mut |kind, text| {
                if kind == Some(AssetKind::Texture)
                    && let Ok(id) = Uuid::parse_str(text)
                    && !project.textures.contains_key(&id)
                {
                    missing_texture.get_or_insert(id);
                }
            });
            if let Some(id) = missing_texture {
                return Err(format!("User event {}.{name} references an unknown texture {id}", self.event));
            }
        }
        Ok(())
    }
}

fn event_text_fits(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::String(text) => text.len() <= MAX_EVENT_TEXT_BYTES,
        serde_json::Value::Array(entries) => entries.iter().all(event_text_fits),
        _ => true,
    }
}

impl Scene {
    /// User events the scene's rules and logic graphs send, in authored order.
    pub fn event_emissions(&self) -> impl Iterator<Item = &EventEmission> {
        let rules = self.sequences.iter().flat_map(|rule| &rule.cues).filter_map(|cue| {
            match &cue.action {
                crate::direction::Action::EmitUserEvent(emission) => Some(emission),
                _ => None,
            }
        });
        let graphs = self.logic_graphs.iter().flat_map(|graph| &graph.nodes).filter_map(|node| {
            match &node.operation {
                crate::logic_graph::Operation::EmitUserEvent(emission) => Some(emission),
                _ => None,
            }
        });
        rules.chain(graphs)
    }

    /// Calls `visit` with each texture ID or sound path in an authored event payload.
    pub fn visit_event_assets<'a>(&'a self, project: &Project, mut visit: impl FnMut(AssetKind, &'a str)) {
        for emission in self.event_emissions() {
            if let Some(definition) = project.events.get(&emission.event) {
                for (name, value) in &emission.payload {
                    if let Some(field) = definition.fields.get(name) {
                        field.kind.references(value, &mut |kind, text| {
                            if let Some(kind) = kind {
                                visit(kind, text);
                            }
                        });
                    }
                }
            }
        }
    }
}

/// Custom system that runs a script for entities with all queried components.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SystemDefinition {
    /// Unique system name.
    pub name: String,
    /// Path of the script to run.
    pub script: String,
    /// Component names an entity must carry; unique and defined.
    pub query: Vec<String>,
    /// Whether the system runs.
    pub enabled: bool,
    /// Whether the system keeps running, with the real tick interval, while the game is
    /// paused by a `set_paused` command. Defaults to false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub while_paused: bool,
}

/// Checks that a name starts with an ASCII letter, contains only ASCII letters, digits and underscores, and is at most 64 bytes.
pub fn validate_identifier(name: &str) -> Result<(), String> {
    validate_identifier_ref(name).map_err(String::from)
}

pub(crate) fn validate_identifier_ref(name: &str) -> Result<(), &'static str> {
    if name.is_empty()
        || name.len() > 64
        || !name.as_bytes()[0].is_ascii_alphabetic()
        || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
    {
        return Err("Names must start with an ASCII letter and contain only letters, numbers or underscores (max 64)");
    }
    Ok(())
}

fn is_canonical_uuid(text: &str) -> bool {
    Uuid::parse_str(text).is_ok_and(|id| {
        !id.is_nil() && id.hyphenated().encode_lower(&mut Uuid::encode_buffer()) == text
    })
}

impl FieldType {
    pub(crate) fn accepts(&self, value: &serde_json::Value) -> bool {
        use serde_json::Value;
        let number = |v: &Value, range: std::ops::RangeInclusive<f64>| {
            v.as_f64()
                .is_some_and(|n| n.is_finite() && range.contains(&n))
        };
        let numbers = |v: &Value, len: usize, range: std::ops::RangeInclusive<f64>| {
            v.as_array()
                .is_some_and(|a| a.len() == len && a.iter().all(|n| number(n, range.clone())))
        };
        match self {
            Self::Number => number(value, -1e9..=1e9),
            Self::Boolean => value.is_boolean(),
            Self::String => value.as_str().is_some_and(|s| s.len() <= 4096),
            Self::Vec2 => numbers(value, 2, -1e9..=1e9),
            Self::Color => numbers(value, 4, 0.0..=1.0),
            Self::Entity | Self::Asset(AssetKind::Texture) => {
                value.is_null() || value.as_str().is_some_and(is_canonical_uuid)
            }
            Self::Asset(AssetKind::Sound) => {
                value.is_null()
                    || value
                        .as_str()
                        .is_some_and(|p| validate_sound_path_ref(p).is_ok())
            }
            Self::Enum(options) => value
                .as_str()
                .is_some_and(|s| options.iter().any(|o| o == s)),
            Self::List { item, max } => value
                .as_array()
                .is_some_and(|a| a.len() <= usize::from(*max) && a.iter().all(|v| item.accepts(v))),
        }
    }

    /// Resize a list of validated item types. Truncating also covers an unchanged
    /// length, without constructing (and discarding) a fresh enum string.
    pub(crate) fn resize_list_entries(&self, entries: &mut Vec<serde_json::Value>, len: usize) {
        use serde_json::Value;
        if len <= entries.len() {
            entries.truncate(len);
            return;
        }
        match self {
            Self::Number => entries.resize(len, 0.0.into()),
            Self::Boolean => entries.resize(len, false.into()),
            Self::String => entries.resize_with(len, || Value::String(String::new())),
            Self::Enum(options) => {
                // A later write can select any declared option without growing the entry.
                let capacity = options.iter().map(String::len).max().unwrap_or(0);
                entries.resize_with(len, || {
                    let mut label = String::with_capacity(capacity);
                    label.push_str(&options[0]);
                    Value::String(label)
                });
            }
            _ => entries.resize(len, Value::Null),
        }
    }

    fn validate_schema(&self, in_list: bool) -> Result<(), String> {
        match self {
            Self::Enum(options) => {
                let unique: BTreeSet<_> = options.iter().collect();
                if options.is_empty()
                    || options.len() > MAX_ENUM_OPTIONS
                    || unique.len() != options.len()
                    || options.iter().any(|o| o.is_empty() || o.len() > 64)
                {
                    return Err(format!(
                        "Enum fields need 1-{MAX_ENUM_OPTIONS} unique options of 1-64 bytes"
                    ));
                }
            }
            Self::List { item, max } => {
                if in_list {
                    return Err("Lists do not nest".into());
                }
                if matches!(item.as_ref(), Self::Vec2 | Self::Color) {
                    return Err(
                        "List entries are numbers, booleans, strings, enums, entities or assets"
                            .into(),
                    );
                }
                if !(1..=MAX_LIST_LENGTH).contains(max) {
                    return Err(format!("List fields hold 1-{MAX_LIST_LENGTH} entries"));
                }
                item.validate_schema(true)?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Calls `visit` with the referenced value of each entity (`asset`: `Some(kind)`) entry in
    /// `value`, a field of this type.
    fn references<'a>(
        &self,
        value: &'a serde_json::Value,
        visit: &mut dyn FnMut(Option<AssetKind>, &'a str),
    ) {
        let kind = match self {
            Self::Entity => None,
            Self::Asset(kind) => Some(*kind),
            Self::List { item, .. } => {
                for entry in value.as_array().into_iter().flatten() {
                    item.references(entry, visit);
                }
                return;
            }
            _ => return,
        };
        if let Some(text) = value.as_str() {
            visit(kind, text);
        }
    }
}

impl FieldDefinition {
    pub(crate) fn validate_value(&self, value: &serde_json::Value) -> Result<(), String> {
        if self.kind.accepts(value) {
            Ok(())
        } else {
            Err("Component field value has an invalid type or exceeds its limit".into())
        }
    }

    /// Checks the type's parameters and the default value.
    pub(crate) fn validate_definition(&self) -> Result<(), String> {
        self.kind.validate_schema(false)?;
        if let FieldType::List { .. } = self.kind
            && self
                .default
                .as_array()
                .is_some_and(|a| a.iter().any(|v| v.is_null()))
        {
            return Err("List defaults may not hold null entries".into());
        }
        // A default reference would outlive the entity or asset it names: deleting them only
        // clears attached values, and a flow scene may not have that entity at all.
        let reference = |kind: &FieldType| matches!(kind, FieldType::Entity | FieldType::Asset(_));
        let empty = match &self.kind {
            FieldType::List { item, .. } if reference(item) => {
                self.default.as_array().is_some_and(Vec::is_empty)
            }
            kind if reference(kind) => self.default.is_null(),
            _ => true,
        };
        if !empty {
            return Err("Entity and asset fields must default to null or an empty list".into());
        }
        self.validate_value(&self.default)
    }
}

/// Calls `visit` with each entity UUID that `entity`'s custom `entity` fields (lists included)
/// hold. Components without a definition in `definitions` are skipped.
pub fn component_entity_references(
    entity: &Entity,
    definitions: &BTreeMap<String, ComponentDefinition>,
    visit: &mut dyn FnMut(Uuid),
) {
    for (name, fields) in &entity.components {
        let Some(definition) = definitions.get(name) else {
            continue;
        };
        for (field, value) in fields {
            if let Some(spec) = definition.fields.get(field) {
                spec.kind.references(value, &mut |asset, text| {
                    if asset.is_none()
                        && let Ok(id) = Uuid::parse_str(text)
                    {
                        visit(id);
                    }
                });
            }
        }
    }
}

/// Replaces each entity UUID that `entity`'s custom `entity` fields hold with `map(id)`;
/// `None` clears the field or list entry to `null`. Components without a definition in
/// `definitions` are left unchanged.
pub fn remap_component_entities(
    entity: &mut Entity,
    definitions: &BTreeMap<String, ComponentDefinition>,
    map: &mut dyn FnMut(Uuid) -> Option<Uuid>,
) {
    fn remap(
        kind: &FieldType,
        value: &mut serde_json::Value,
        map: &mut dyn FnMut(Uuid) -> Option<Uuid>,
    ) {
        match kind {
            FieldType::Entity => {
                if let Some(id) = value.as_str().and_then(|text| Uuid::parse_str(text).ok()) {
                    *value = map(id).map_or(serde_json::Value::Null, |id| id.to_string().into());
                }
            }
            FieldType::List { item, .. } => {
                for entry in value.as_array_mut().into_iter().flatten() {
                    remap(item, entry, map);
                }
            }
            _ => {}
        }
    }
    for (name, fields) in &mut entity.components {
        let Some(definition) = definitions.get(name) else {
            continue;
        };
        for (field, value) in fields {
            if let Some(spec) = definition.fields.get(field) {
                remap(&spec.kind, value, map);
            }
        }
    }
}

/// Calls `visit` with each texture UUID or sound path that `entity`'s custom `asset` fields
/// hold, so it can rewrite them (for example after a sound file moves). Stops at the first
/// error.
pub fn edit_component_assets(
    entity: &mut Entity,
    definitions: &BTreeMap<String, ComponentDefinition>,
    visit: &mut dyn FnMut(AssetKind, &mut String) -> Result<(), String>,
) -> Result<(), String> {
    fn edit(
        kind: &FieldType,
        value: &mut serde_json::Value,
        visit: &mut dyn FnMut(AssetKind, &mut String) -> Result<(), String>,
    ) -> Result<(), String> {
        match (kind, value) {
            (FieldType::Asset(asset), serde_json::Value::String(text)) => visit(*asset, text),
            (FieldType::List { item, .. }, serde_json::Value::Array(entries)) => entries
                .iter_mut()
                .try_for_each(|entry| edit(item, entry, visit)),
            _ => Ok(()),
        }
    }
    for (name, fields) in &mut entity.components {
        let Some(definition) = definitions.get(name) else {
            continue;
        };
        for (field, value) in fields {
            if let Some(spec) = definition.fields.get(field) {
                edit(&spec.kind, value, visit)?;
            }
        }
    }
    Ok(())
}

/// Calls `visit` with the texture UUID or sound path each custom `asset` field of `entity`
/// refers to.
pub fn component_asset_references<'a>(
    entity: &'a Entity,
    definitions: &BTreeMap<String, ComponentDefinition>,
    visit: &mut dyn FnMut(AssetKind, &'a str),
) {
    for (name, fields) in &entity.components {
        let Some(definition) = definitions.get(name) else {
            continue;
        };
        for (field, value) in fields {
            if let Some(spec) = definition.fields.get(field) {
                spec.kind.references(value, &mut |asset, text| {
                    if let Some(kind) = asset {
                        visit(kind, text);
                    }
                });
            }
        }
    }
}

/// Rewrites a JSON number, or each number in a JSON array, in its canonical spelling: an
/// `f64` without negative zero, so `1`, `1.0` and `1e0` all serialize as `1.0`.
///
/// Custom component values and defaults hold numbers only in `number`, `vec2`, `color` and
/// number-list fields (custom fields have no integer type), so every number in them is
/// canonicalized. Strings, booleans and `null` are left alone. Standard `mir.` components
/// are typed fields of [`Entity`] and keep their own integer fields.
pub(crate) fn canonical_number(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Number(number) => {
            if let Some(canonical) = number
                .as_f64()
                .and_then(|n| serde_json::Number::from_f64(n + 0.0))
            {
                *number = canonical;
            }
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(canonical_number),
        _ => {}
    }
}

/// Canonicalizes every number in custom component values; see [`canonical_number`].
pub(crate) fn canonicalize_component_values(values: &mut ComponentValues) {
    values
        .values_mut()
        .flat_map(BTreeMap::values_mut)
        .for_each(canonical_number);
}

pub(crate) fn validate_component_values(
    values: &ComponentValues,
    definitions: &BTreeMap<String, ComponentDefinition>,
) -> Result<(), String> {
    for (name, fields) in values {
        let definition = definitions
            .get(name)
            .ok_or_else(|| format!("Undefined component: {name}"))?;
        if fields.len() != definition.fields.len() {
            return Err(format!(
                "Component {name} needs exactly its declared fields"
            ));
        }
        for (field, value) in fields {
            definition
                .fields
                .get(field)
                .ok_or_else(|| format!("Unknown component field: {name}.{field}"))?
                .validate_value(value)?;
        }
    }
    Ok(())
}


impl Project {
    pub(crate) fn uses_player_pad_slots(&self) -> bool {
        self.scenes()
            .flat_map(|scene| &scene.entities)
            .chain(self.prefabs.values().flat_map(|prefab| &prefab.entities))
            .any(|entity| entity.player_controller.as_ref().is_some_and(|c| c.pad_slot.is_some()))
    }

    /// Rewrites every custom component value and default, and every authored user event value, in
    /// canonical number spelling, so the same value gives the same file, game ID, package
    /// and state hash whether it was written as `1` or `1.0`.
    ///
    /// Parsing a project, scene, prefab, entity or field definition already does this; call
    /// it after building or editing values in Rust without going through serde.
    pub fn canonicalize_numbers(&mut self) {
        for scene in std::iter::once(&mut self.scene).chain(&mut self.flow.scenes) {
            for entity in &mut scene.entities {
                canonicalize_component_values(&mut entity.components);
            }
            for cue in scene.sequences.iter_mut().flat_map(|rule| &mut rule.cues) {
                if let crate::direction::Action::EmitUserEvent(emission) = &mut cue.action {
                    emission.payload.values_mut().for_each(canonical_number);
                }
            }
            for node in scene.logic_graphs.iter_mut().flat_map(|graph| &mut graph.nodes) {
                if let crate::logic_graph::Operation::EmitUserEvent(emission) = &mut node.operation {
                    emission.payload.values_mut().for_each(canonical_number);
                }
            }
        }
        for entity in self.prefabs.values_mut().flat_map(|prefab| &mut prefab.entities) {
            canonicalize_component_values(&mut entity.components);
        }
        let components = self.components.values_mut().flat_map(|c| c.fields.values_mut());
        let events = self.events.values_mut().flat_map(|e| e.fields.values_mut());
        for field in components.chain(events) {
            canonical_number(&mut field.default);
        }
    }

    /// Creates a new authored project with physics v2 explicitly selected.
    /// Legacy files with no physics version and fixed-baseline tools using
    /// [`Project::new`] retain v1 and its existing serialization and replay hashes.
    pub fn create_for_authoring(name: String, template: &str) -> Result<Self, String> {
        let mut project = Self::new(name, template)?;
        project.settings.physics.version = PhysicsVersion::V2;
        project.validate()?;
        Ok(project)
    }

    /// Creates a validated project from the `empty`, `starter-2d`, `platformer-2d` or `scene-flow-2d` template; other templates are rejected.
    pub fn new(name: String, template: &str) -> Result<Self, String> {
        if template == "scene-flow-2d" {
            return crate::authoring::title_project(name);
        }
        if !["empty", "starter-2d", "platformer-2d"].contains(&template) {
            return Err("Unknown template".into());
        }
        let mut project = Self {
            flow: Default::default(),
            schema_version: SCHEMA_VERSION,
            id: Uuid::new_v4(),
            name,
            settings: ProjectSettings::default(),
            scene: Scene {
                particle_draws: Vec::new(),
                material_time: 0.,
                post_process: Vec::new(),
                audio_mix: Default::default(),
                sequences: Vec::new(),
                logic_graphs: Vec::new(),
                rapier_props: false,
                rapier_player_push: false,
                smooth_sprites: false,
                folders: Default::default(),
                tile_clips: Default::default(),
                tile_animations: Default::default(),
                player_camera: None,
                monochrome_materials: false,
                graphics: Default::default(),
                layers: crate::tilemap::defaults(),
                tiles: Vec::new(),
                id: Uuid::new_v4(),
                name: "Main".into(),
                entities: vec![],
            },
            scripts: BTreeMap::new(),
            rust_modules: BTreeMap::new(),
            components: BTreeMap::new(),
            systems: Vec::new(),
            events: BTreeMap::new(),
            timers: Vec::new(),
            textures: BTreeMap::new(),
            sprite_sheets: BTreeMap::new(),
            sound_clips: BTreeMap::new(),
            animation_assets: BTreeMap::new(),
            prefabs: BTreeMap::new(),
        };
        if template == "starter-2d" {
            project.settings.two_dimensional = true;
            let mut player = Entity::sprite(
                "Player",
                [0., 0., 0.1],
                [0.8, 0.8, 1.],
                [0.35, 0.8, 0.65, 1.],
            );
            player.player_controller = Some(PlayerController2D::default());
            project.scene.entities.push(player);
            project.scene.entities.push(Entity::sprite(
                "Ground",
                [0., -2., 0.],
                [12., 0.4, 1.],
                [0.2, 0.28, 0.4, 1.],
            ));
        }
        if template == "platformer-2d" {
            project.settings.two_dimensional = true;
            let mut goal = Entity::sprite(
                "Beacon",
                [4., -0.35, 0.1],
                [0.55, 0.9, 1.],
                [1., 0.72, 0.27, 1.],
            );
            goal.disc_material = true;
            let mut victory = Entity::ui_control(UiKind::Label, [0., 1.5, 0.4]);
            victory.ui.as_mut().unwrap().caption = "CLEARED!   SPACE TO RESTART".into();
            victory.visual.as_mut().unwrap().size = [7., 0.65, 1.];
            let mut player = Entity::sprite(
                "Runner",
                [-4., -1.75, 0.2],
                [0.55, 0.75, 1.],
                [0.33, 0.86, 0.74, 1.],
            );
            player.body = Some(RigidBody2D {
                gravity: 16.,
                ..Default::default()
            });
            player.player_controller = Some(PlayerController2D {
                pad_slot: None,
                speed: 4.,
                platformer: Some(Platformer {
                    animation: None,
                    legacy_goal: None,
                    legacy_victory_label: None,
                    jump_speed: 7.,
                    fall_limit: -5.,
                }),
                tuning: CharacterTuning::default(),
            });
            player.goal_rule = Some(GoalRule {
                target: goal.id,
                victory_label: Some(victory.id),
            });
            project.scene.entities.extend([player, goal, victory]);
            for (name, x, y, width) in [
                ("Landing", -3.5, -2.5, 4.),
                ("Step", 0., -1.9, 1.8),
                ("Summit", 3.6, -1.2, 3.),
            ] {
                let mut ledge =
                    Entity::sprite(name, [x, y, 0.], [width, 0.5, 1.], [0.34, 0.44, 0.58, 1.]);
                ledge.body = Some(RigidBody2D {
                    kind: BodyKind::Static,
                    ..Default::default()
                });
                project.scene.entities.push(ledge);
            }
            let mut label = Entity::ui_control(UiKind::Label, [0., 2.4, 0.3]);
            label.ui.as_mut().unwrap().caption = "A / D   +   SPACE   >   BEACON".into();
            label.visual.as_mut().unwrap().size = [7., 0.55, 1.];
            project.scene.entities.push(label);
        }
        project.validate()?;
        Ok(project)
    }
    /// Refuses scene flags that physics v2 replaces: in v2 every dynamic body is a Rapier
    /// body and the player always collides with them, so `rapier_props` and
    /// `rapier_player_push` have no meaning there.
    fn validate_physics(&self) -> Result<(), String> {
        if self.settings.physics.version != PhysicsVersion::V2 {
            return Ok(());
        }
        if let Some(scene) = self
            .scenes()
            .find(|scene| scene.rapier_props || scene.rapier_player_push)
        {
            return Err(format!(
                "{}: rapier_props and rapier_player_push are physics v1 settings; physics v2 simulates every body with Rapier, so turn them off",
                scene.name
            ));
        }
        Ok(())
    }
    /// Checks the whole project, including every scene in the flow, against the format's limits and references.
    pub fn validate(&self) -> Result<(), String> {
        if self.settings.materials.len() > 256 {
            return Err("A project can contain at most 256 shared materials".into());
        }
        for (&id, asset) in &self.settings.materials {
            if id.is_nil()
                || asset.name.trim().is_empty()
                || asset.name.len() > 128
                || asset.name.chars().any(char::is_control)
                || !(0.0..=1.).contains(&asset.surface.roughness)
                || !(0.0..=1.).contains(&asset.surface.metallic)
                || !(0.0..=8.).contains(&asset.surface.emission)
                || asset.texture.is_some_and(|id| !self.textures.contains_key(&id))
                || !asset.surface.valid_parameters()
                || asset.surface.all_maps().into_iter().flatten().any(|id| !self.textures.contains_key(&id))
            {
                return Err(format!("Invalid shared material {}", asset.name));
            }
            if let Some(program) = asset.program()? {
                program.wgsl()?;
            }
        }
        for (&size, id) in &self.settings.game_icons {
            let texture = self
                .textures
                .get(id)
                .ok_or_else(|| format!("{size}px 게임 아이콘 PNG가 프로젝트에 없습니다."))?;
            texture.validate_icon_size(size)?;
        }
        for (id, asset) in &self.animation_assets {
            if id.is_nil()
                || asset.name.trim().is_empty()
                || asset.name.len() > 256
                || asset.name.chars().any(char::is_control)
            {
                return Err("Invalid animation asset name or ID".into());
            }
            asset.set.validate(self)?;
        }
        self.validate_sprite_sheets()?;
        self.validate_physics()?;
        self.validate_flow()?;
        self.validate_events()?;
        crate::time::validate_timers(self)?;
        crate::vector_path::validate_project(self)?;
        crate::prefab::validate(self)?;
        crate::scene_graph::validate(self)?;
        crate::gameplay::validate_variables(&self.settings.game_variables)?;
        crate::game_state::validate(&self.settings.state_tables)?;
        if let Some(save) = &self.settings.save {
            save.validate(self)?;
        }
        crate::ui_font::validate_paths(&self.settings.ui_fonts)?;
        if !self.flow.scenes.is_empty() {
            let mut single = self.clone();
            let others = std::mem::take(&mut single.flow).scenes;
            for scene in others {
                single.scene = scene;
                single.validate_scene(self)?;
            }
        }
        self.validate_scene(self)
    }
    /// Runtime index of the declared user event `name`: its position in name order.
    pub fn event_index(&self, name: &str) -> Option<u16> {
        self.events
            .keys()
            .position(|key| key == name)
            .map(|index| index as u16)
    }

    fn validate_events(&self) -> Result<(), String> {
        if self.events.len() > MAX_EVENTS {
            return Err(format!(
                "A project may declare at most {MAX_EVENTS} user events"
            ));
        }
        let mut aliases = BTreeSet::new();
        for (name, definition) in &self.events {
            validate_identifier(name)?;
            for alias in &definition.aliases {
                validate_identifier(alias)?;
                if self.events.contains_key(alias) || !aliases.insert(alias) {
                    return Err(format!("User event alias {alias:?} conflicts with another event name or alias"));
                }
            }
            if definition.fields.len() > MAX_EVENT_FIELDS {
                return Err(format!(
                    "User event {name} may declare at most {MAX_EVENT_FIELDS} fields"
                ));
            }
            for (field, spec) in &definition.fields {
                validate_identifier(field)?;
                spec.validate_definition()
                    .map_err(|error| format!("User event {name}.{field}: {error}"))?;
                if !event_text_fits(&spec.default) {
                    return Err(format!(
                        "User event {name}.{field}: text defaults hold at most {MAX_EVENT_TEXT_BYTES} bytes"
                    ));
                }
            }
        }
        if serde_json::to_vec(&self.events)
            .map_err(|e| e.to_string())?
            .len()
            > 64 * 1024
        {
            return Err("User event declarations exceed 64 KiB".into());
        }
        Ok(())
    }

    pub(crate) fn validate_scene(&self, catalog: &Project) -> Result<(), String> {
        crate::material::validate_post_effects(&self.scene.post_process)?;
        self.scene.audio_mix.validate()?;
        crate::gameplay::validate_scene(&self.scene, self.settings.max_entities)?;
        crate::direction::validate(&self.scene, catalog)?;
        crate::logic_graph::validate(&self.scene, catalog)?;
        if !self.scene.folders.is_empty() {
            let ids: BTreeSet<_> = self.scene.entities.iter().map(|e| e.id).collect();
            let mut assigned = BTreeSet::new();
            for (folder, members) in &self.scene.folders {
                if folder.trim().is_empty()
                    || folder.trim() != folder
                    || folder.chars().count() > 80
                    || folder.chars().any(char::is_control)
                {
                    return Err("폴더 이름은 1~80자로 입력하세요.".into());
                }
                if members
                    .iter()
                    .any(|id| !ids.contains(id) || !assigned.insert(*id))
                {
                    return Err("폴더에 다른 씬의 엔티티 또는 중복 엔티티가 있습니다.".into());
                }
            }
        }
        let primary = self.scene.game_camera().map(|(entity, _)| entity.id);
        for entity in &self.scene.entities {
            let Some(visual) = &entity.visual else { continue };
            let Some(source) = visual.viewport_texture else { continue };
            let eligible = self.scene.entities.iter().any(|camera| {
                camera.id == source && camera.camera.is_some_and(|camera| {
                    Some(source) == primary || camera.framing.viewport.is_some()
                })
            });
            if !self.settings.two_dimensional || source.is_nil() || !eligible {
                return Err(format!("{} / {}: viewport texture needs an active camera in the same 2D scene", self.scene.name, entity.name));
            }
            if visual.shape != Shape::Sprite
                || visual.texture.is_some() || visual.material.is_some()
                || visual.material_asset.is_some() || visual.material_program.is_some()
                || visual.animation.is_some() || entity.animation_set.is_some()
                || entity.animation_asset.is_some() || visual.region.is_some()
                || visual.is_sliced() || visual.repeats()
                || entity.water.is_some() || entity.light.is_some() || entity.emitter.is_some()
                || entity.disc_material || entity.glow || entity.gameplay.persist
                || entity.ui.as_ref().is_some_and(|ui| ui.kind != UiKind::Panel)
            {
                return Err(format!("{} / {}: viewport texture needs a world sprite or HUD panel without a PNG, material, animation, slicing, repeat, emitter, special shading or persistence", self.scene.name, entity.name));
            }
        }
        self.scene.tile_animations.validate_catalog(self)?;
        self.validate_texture_regions(catalog)?;
        for (id, clip) in &self.scene.tile_clips {
            if !self.textures.contains_key(id) {
                return Err("Unknown animated tile".into());
            }
            if !clip.exposures_v1.is_empty() {
                return Err("Exposure timing requires a sprite animation state".into());
            }
            clip.validate(self)?;
        }
        let mut material_sources = BTreeSet::new();
        for entity in &self.scene.entities {
            if let Some(npc) = entity.npc_follow {
                if !self.settings.two_dimensional {
                    return Err("NPC navigation requires a 2D project".into());
                }
                npc.validate(entity, &self.scene)?;
            }
            if let Some(guard) = &entity.npc_guard {
                guard.validate(entity, &self.scene)?;
            }
            if let Some(sequence) = &entity.door_sequence {
                sequence.validate(entity, &self.scene)?;
            }
            if let Some(id) = entity.ui.as_ref().and_then(|ui| ui.translation)
                && !self.settings.localization.messages.contains_key(&id)
            {
                return Err(format!(
                    "{} uses a translation missing from the project ({id}).",
                    entity.name
                ));
            }
            if entity
                .sound
                .as_ref()
                .and_then(|s| s.radius)
                .is_some_and(|v| !(0.05..=10000.).contains(&v))
                || entity.ui.as_ref().is_some_and(|u| {
                    (u.settings_button && (u.kind != UiKind::Button || u.toggle_effect.is_some()))
                        || u.english.as_ref().is_some_and(|s| {
                            s.chars().count() > 256 || s.chars().any(char::is_control)
                        })
                })
            {
                return Err("Invalid sound radius or translated caption".into());
            }
            if let Some(v) = &entity.visual {
                let shared = v.material_asset.map(|id| {
                    catalog.settings.materials.get(&id).ok_or_else(|| {
                        format!("{} / {}: missing shared material {id}", self.scene.name, entity.name)
                    })
                }).transpose()?;
                if shared.is_some() && (v.shape != Shape::Sprite || entity.ui.is_some()) {
                    return Err("Shared materials require a world sprite".into());
                }
                if let Some(clip) = &v.animation {
                    if !clip.exposures_v1.is_empty() {
                        return Err("Exposure timing requires a sprite animation state".into());
                    }
                    clip.validate(self)?;
                }
                if let Some(m) = v.material
                    && (!(0.0..=1.).contains(&m.roughness)
                        || !(0.0..=1.).contains(&m.metallic)
                        || !(0.0..=8.).contains(&m.emission)
                        || !m.valid_parameters()
                        || m.all_maps().into_iter().flatten().any(|id| !self.textures.contains_key(&id)))
                {
                    return Err("Invalid material parameters".into());
                }
                if v.material.or(shared.map(|asset| asset.surface))
                    .is_some_and(|surface| surface.all_maps().into_iter().any(|m| m.is_some()) || surface.uses_extended_inputs())
                    && (v.shape != Shape::Sprite || entity.ui.is_some() || entity.water.is_some())
                {
                    return Err("Material maps and user parameters require a regular world sprite".into());
                }
                let inherited = shared
                    .filter(|_| v.material_program.is_none())
                    .map(crate::material::MaterialAsset::program)
                    .transpose()?
                    .flatten();
                if let Some(program) = v.material_program.as_ref().or(inherited.as_ref()) {
                    if v.shape != Shape::Sprite
                        || entity.ui.is_some()
                        || entity.water.is_some()
                        || entity.disc_material
                        || entity.glow
                        || entity.light.is_some()
                    {
                        return Err(format!(
                            "{} / {}: a material program requires a regular sprite",
                            self.scene.name, entity.name,
                        ));
                    }
                    if material_sources.insert(program.clone()) {
                        if material_sources.len() > crate::material::MAX_PROGRAMS_PER_SCENE {
                            return Err(format!("{}: too many material programs", self.scene.name));
                        }
                        program.wgsl().map_err(|error| {
                            format!(
                                "{} / {} ({}) material {error}",
                                self.scene.name, entity.name, entity.id,
                            )
                        })?;
                    }
                }
            }
        }
        self.settings.validate()?;
        crate::tilemap::validate_layers(&self.scene.layers)?;
        let mut occupied = BTreeSet::new();
        if self.scene.tiles.len() > crate::tilemap::MAX_TILES
            || self.scene.tiles.iter().any(|t| {
                !self.scene.layers.iter().any(|l| l.id == t.layer)
                    || !occupied.insert((t.layer, t.cell))
                    || t.texture.is_some_and(|id| !self.textures.contains_key(&id))
            })
        {
            return Err("Invalid tile map capacity, duplicate cell or unknown tile texture".into());
        }
        let mut particles = 0;
        let mut particle_slots = 0;
        for e in &self.scene.entities {
            if let Some(sequence) = &e.door_sequence {
                particles += usize::from(sequence.particles);
            }
            if let Some(phase) = e.water
                && (!phase.is_finite()
                    || !e.visual.as_ref().is_some_and(|v| v.shape == Shape::Sprite)
                    || e.glow
                    || e.disc_material
                    || e.ui.is_some())
            {
                return Err("Water requires a sprite and a finite wave phase".into());
            }
            if e.ui
                .as_ref()
                .is_some_and(|u| u.toggle_effect.is_some() && u.kind != UiKind::Button)
            {
                return Err("Graphics toggles require UI buttons".into());
            }
            if let Some(id) = e.animation_asset
                && (e.animation_set.is_some()
                    || !self.animation_assets.contains_key(&id)
                    || !e.visual.as_ref().is_some_and(|v| v.shape == Shape::Sprite))
            {
                return Err("Invalid sprite animation asset reference".into());
            }
            if let Some(set) = &e.animation_set {
                if !e.visual.as_ref().is_some_and(|v| v.shape == Shape::Sprite) {
                    return Err("Animation set requires a sprite".into());
                }
                set.validate(self)?;
            }
            if let Some(volume) = e.audio_volume {
                volume.validate(&self.scene)?;
            }
            if let Some(field) = &e.physics_field {
                field.validate()?;
            }
            if e.light.as_ref().is_some_and(|l| {
                l.parallel_width.is_some_and(|w| !(0.05..=64.).contains(&w))
                    || !(0.1..=64.).contains(&l.radius)
                    || !(0.01..=64.).contains(&l.height)
                    || (l.beam_angle != 0. && !(5.0..=175.).contains(&l.beam_angle))
                    || l.color.iter().any(|c| !(0.0..=1.).contains(c))
            }) {
                return Err("Invalid 2D light".into());
            }
            if let Some(d) = &e.dash
                && (e.player_controller.is_none()
                    || e.visual.is_none()
                    || d.ribbon_color
                        .is_some_and(|rgba| rgba.iter().any(|v| !(0.0..=1.).contains(v)))
                    || !(0.1..=100.).contains(&d.speed)
                    || !(0.01..=2.).contains(&d.duration))
            {
                return Err("Dash needs a controller, sprite and valid speed/duration".into());
            }
            if let Some(fx) = &e.emitter {
                if !(1..=64).contains(&fx.particles)
                    || !(0.01..=30.).contains(&fx.lifetime)
                    || !(0.0..=100.).contains(&fx.speed)
                    || !e.visual.as_ref().is_some_and(|v| v.shape == Shape::Sprite)
                {
                    return Err("Emitter needs a sprite, 1-64 particles, lifetime 0.01-30 s and speed 0-100".into());
                }
                if let Some(system) = &fx.system {
                    if e.dash.is_some() || e.ui.is_some() {
                        return Err("Particle pools require a world sprite without a dash or UI control".into());
                    }
                    system.validate()?;
                    particle_slots += usize::from(system.capacity);
                } else {
                    particles += usize::from(fx.particles);
                }
            }
            if e.disc_material
                && !e
                    .visual
                    .as_ref()
                    .is_some_and(|v| v.shape == Shape::Sprite && v.texture.is_none())
            {
                return Err("Disc material requires an untextured sprite".into());
            }
        }
        if particles > 512 || particle_slots > MAX_PARTICLE_SLOTS {
            return Err("Scene particle budget exceeded".into());
        }
        if self.textures.len() > crate::texture::MAX_TEXTURES {
            return Err("Texture asset capacity exceeded".into());
        }
        if self.sound_clips.len() > 1024 {
            return Err("Too many sound clips".into());
        }
        for (path, clip) in &self.sound_clips {
            validate_sound_path(path)?;
            clip.validate()?;
        }
        let mut pixels = 0_u64;
        for (id, texture) in &self.textures {
            if id.is_nil() {
                return Err("Texture needs a persistent UUID".into());
            }
            texture.validate()?;
            pixels += u64::from(texture.width) * u64::from(texture.height);
            if pixels > crate::texture::MAX_TEXTURE_PIXELS {
                return Err(format!("Textures exceed the 64 MiB decoded image budget: {} ({pixels} pixels)", texture.path()));
            }
        }
        if self.schema_version != SCHEMA_VERSION {
            return Err("Unsupported project schema version".into());
        }
        if self.name.trim().is_empty() || self.name.len() > 128 {
            return Err("Project name must be 1-128 bytes".into());
        }
        if self.scene.entities.len() > self.settings.max_entities {
            return Err("Entity capacity exceeded".into());
        }
        if self.scripts.len() > 128
            || self.scripts.values().map(String::len).sum::<usize>() > 2 * 1024 * 1024
        {
            return Err("Script budget exceeded".into());
        }
        for (path, source) in &self.scripts {
            validate_script_path(path)?;
            if path
                .match_indices('/')
                .any(|(index, _)| self.scripts.contains_key(&path[..index]))
            {
                return Err(format!("A script path is also a directory: {path}"));
            }
            if source.len() > MAX_SCRIPT_BYTES {
                return Err("Script is too large".into());
            }
        }
        for (path, module) in &self.rust_modules {
            if !path.ends_with(".rs") || !self.scripts.contains_key(path)
                || module.is_empty() || module.len() > MAX_RUST_MODULE_BYTES.div_ceil(3) * 4 {
                return Err(format!("Invalid compiled Rust script: {path}"));
            }
        }
        if self.components.len() > self.settings.max_components
            || self.systems.len() > self.settings.max_systems
        {
            return Err("Custom component/system capacity exceeded".into());
        }
        for (name, definition) in &self.components {
            validate_identifier(name)?;
            if definition.fields.len() > 32 {
                return Err("A component may declare at most 32 fields".into());
            }
            for (name, field) in &definition.fields {
                validate_identifier(name)?;
                field.validate_definition()?;
            }
        }
        if !self.settings.max_component_instances.is_empty() {
            let mut counts = BTreeMap::new();
            for entity in &self.scene.entities {
                for name in entity.components.keys() {
                    *counts.entry(name.as_str()).or_insert(0usize) += 1;
                }
            }
            for (name, &limit) in &self.settings.max_component_instances {
                if !self.components.contains_key(name) || limit > self.settings.max_entities {
                    return Err(format!("Invalid instance limit for component {name}"));
                }
                if counts.get(name.as_str()).copied().unwrap_or(0) > limit {
                    return Err(format!("{}: component {name} exceeds its {limit} instance limit", self.scene.name));
                }
            }
        }
        let mut system_names = BTreeSet::new();
        for system in &self.systems {
            validate_identifier(&system.name)?;
            if !system_names.insert(&system.name) {
                return Err("Duplicate system name".into());
            }
            if !self.scripts.contains_key(&system.script) {
                return Err(format!("Missing system script: {}", system.script));
            }
            let query: BTreeSet<_> = system.query.iter().collect();
            if query.is_empty() || query.len() != system.query.len() {
                return Err("System query needs unique component names".into());
            }
            if system
                .query
                .iter()
                .any(|name| !self.components.contains_key(name))
            {
                return Err("System query references an undefined component".into());
            }
        }
        if serde_json::to_vec(&self.components)
            .map_err(|e| e.to_string())?
            .len()
            > 512 * 1024
        {
            return Err("Custom component schema budget exceeded".into());
        }
        if serde_json::to_vec_pretty(&self.scene)
            .map_err(|e| e.to_string())?
            .len()
            > 4 * 1024 * 1024
        {
            return Err("Scene data budget exceeded".into());
        }
        if self
            .scene
            .player_camera
            .is_some_and(|camera| !(0.2..=500.).contains(&camera.zoom))
        {
            return Err("Invalid player camera zoom".into());
        }
        if self
            .scene
            .entities
            .iter()
            .filter(|e| e.camera.is_some_and(|c| c.primary))
            .count()
            > 1
        {
            return Err("Only one camera can be primary in a scene".into());
        }
        let explicit = self.scene.entities.iter().filter(|e| {
            e.camera.is_some_and(|camera| camera.framing.viewport.is_some())
        }).count();
        let primary_explicit = self.scene.game_camera()
            .is_some_and(|(_, camera)| camera.framing.viewport.is_some());
        if explicit + usize::from(!primary_explicit) > crate::camera::MAX_SCREEN_CAMERAS {
            return Err("A scene can composite at most four Camera2D viewports".into());
        }
        let mut parents = BTreeMap::new();
        for e in &self.scene.entities {
            if e.parallax
                .is_some_and(|p| p.iter().any(|v| !(0.0..=2.).contains(v)))
            {
                return Err("Invalid parallax factor".into());
            }
            if let Some(visual) = &e.visual
                && let Some(id) = visual.texture
                && (visual.shape != Shape::Sprite || !self.textures.contains_key(&id))
            {
                return Err(
                    "Sprite references an undefined texture, or a non-sprite visual has a texture".into(),
                );
            }
            if let Some(sound) = &e.sound {
                if !(0.0..=1.0).contains(&sound.volume) {
                    return Err("Invalid Sound2D volume".into());
                }
                if let Some(path) = &sound.source {
                    validate_sound_path(path)?;
                }
                sound.clip.validate()?;
            }
            validate_component_values(&e.components, &self.components)?;
            if e.id.is_nil() || parents.insert(e.id, e).is_some() {
                return Err("Duplicate or nil entity ID".into());
            }
            if e.name.trim().is_empty() || e.name.len() > 256 {
                return Err("Invalid entity name".into());
            }
            if self.settings.two_dimensional
                && e.visual.as_ref().is_some_and(|v| v.shape == Shape::Cube)
            {
                return Err("2D 프로젝트에는 Cube를 추가할 수 없습니다.".into());
            }
            let t = &e.transform;
            if t.position
                .iter()
                .chain(t.scale.iter())
                .chain(t.rotation.iter())
                .any(|v| !v.is_finite() || v.abs() > 1_000_000.)
            {
                return Err("Invalid transform values".into());
            }
            if t.scale.iter().any(|v| v.abs() < 0.0001)
                || (Quat::from_array(t.rotation).length() - 1.).abs() > 0.001
            {
                return Err("Transform needs a unit quaternion and nonzero scale".into());
            }
            if let Some(v) = &e.visual
                && (v
                    .color
                    .iter()
                    .chain(v.bounce_albedo.iter().flatten())
                    .any(|x| !x.is_finite() || !(0.0..=1.0).contains(x))
                    || v.size
                        .iter()
                        .any(|x| !x.is_finite() || *x <= 0. || *x > 10000.))
            {
                return Err("Invalid visual size or color".into());
            }
            let v2 = self.settings.physics.version == PhysicsVersion::V2;
            if let Some(v) = &e.visual {
                if matches!(v.shape, Shape::VectorPath { .. })
                    && ((e.body.is_some() && !(v2 && e.collider.is_some()))
                        || e.emitter.is_some() || v.material.is_some()
                        || v.texture.is_some() || v.viewport_texture.is_some() || e.ui.is_some()
                        || e.water.is_some() || e.disc_material)
                {
                    return Err(format!("{}: vector paths require a plain world visual, and bodies need an explicit physics v2 collider", e.name));
                }
                v.shape.validate_geometry().map_err(|error| format!("{}: {error}", e.name))?;
                if v.shape.is_planar_primitive() && (v.animation.is_some() || v.region.is_some()
                    || v.flip_x || e.glow || e.light.is_some() || e.dash.is_some()
                    || e.motion_clips().is_some())
                {
                    return Err(format!("{}: planar shape visuals do not support sprite animation, texture regions, mirrors, glow, light visuals or dash ribbons", e.name));
                }
                if v.pivot.iter().any(|x| !x.is_finite() || x.abs() > 100.) {
                    return Err("A sprite pivot must be finite and between -100 and 100".into());
                }
                // Controls, water and lights place their area or glow at the origin.
                let fixed = e.ui.is_some() || e.water.is_some() || e.light.is_some();
                if v.flips_or_pivots() && (v.shape != Shape::Sprite || fixed) {
                    return Err(format!(
                        "{}: vertical mirroring, pivots, nine slices and repeats apply only to sprites, not cubes, UI controls, water or lights",
                        e.name
                    ));
                }
                if v.blend != BlendMode::Alpha && fixed {
                    return Err(format!(
                        "{}: UI controls, water and lights draw with alpha blending",
                        e.name
                    ));
                }
                if v.nine_slice.iter().any(|&border| border > crate::texture::MAX_TEXTURE_SIDE) {
                    return Err(format!("{}: nine-slice borders are at most 2048 pixels", e.name));
                }
                if !v.repeat.iter().all(|r| r.is_finite() && *r > 0. && *r <= 1024.) {
                    return Err(format!("{}: repeat counts are above 0 and at most 1024", e.name));
                }
                if v.repeats() && v.is_sliced() {
                    return Err(format!("{}: a sprite either repeats or draws as nine slices", e.name));
                }
            }
            if self.settings.two_dimensional && t.rotation[..2].iter().any(|v| v.abs() > 0.0001) {
                return Err("2D 프로젝트에서는 Z축 회전만 사용할 수 있습니다.".into());
            }
            if let Some(plate) = e.pressure_plate {
                let target = |id| self.scene.entities.iter().find(|t| t.id == id);
                if !PressurePlate::supports_plate(e) {
                    return Err("A pressure plate needs a 2D sprite without a rigid body or player controller".into());
                }
                if plate.actor.is_some_and(|id| target(id).is_none_or(|t| !PressurePlate::supports_actor(t))) {
                    return Err("A pressure plate actor must be a dynamic player sprite in the same scene".into());
                }
                if plate.door.is_some_and(|id| target(id).is_none_or(|t| !PressurePlate::supports_door(t))) {
                    return Err("A pressure plate door must be a static sprite in the same scene".into());
                }
            }
            if let Some(rule) = e.goal_rule() {
                let target = |id| self.scene.entities.iter().find(|t| t.id == id);
                if e.visual.is_none()
                    || rule.target == e.id
                    || target(rule.target).is_none_or(|t| t.visual.is_none())
                    || rule
                        .victory_label
                        .is_some_and(|id| target(id).is_none_or(|t| t.ui.is_none()))
                {
                    return Err("Goal rules need a visual actor, another visible target and an optional UI label".into());
                }
            }
            if let Some(controller) = &e.player_controller {
                if controller.pad_slot.is_some_and(|slot| usize::from(slot) >= crate::input::PAD_SLOTS) {
                    return Err(format!(
                        "{}: mir.player_controller.pad_slot must be in 0..{}",
                        e.name, crate::input::PAD_SLOTS
                    ));
                }
                if v2 && e.body.as_ref().is_some_and(|b| b.kind != BodyKind::Dynamic) {
                    return Err(format!(
                        "{}: a player controller needs a dynamic body",
                        e.name
                    ));
                }
                if !controller.tuning.is_default() {
                    if !v2 || e.body.is_none() {
                        return Err(format!(
                            "{}: mir.player_controller.tuning requires physics v2 and a dynamic body",
                            e.name
                        ));
                    }
                    controller
                        .tuning
                        .validate()
                        .map_err(|error| format!("{}: {error}", e.name))?;
                }
                if let Some(rules) = &controller.platformer {
                    if let Some(clips) = &rules.animation {
                        clips.validate(&self.textures)?;
                    }
                    if !rules.jump_speed.is_finite()
                        || !(0.01..=1000.).contains(&rules.jump_speed)
                        || !rules.fall_limit.is_finite()
                        || rules.fall_limit >= e.transform.position[1]
                        || e.body.as_ref().is_none_or(|b| b.kind != BodyKind::Dynamic)
                        || e.visual.is_none()
                        || (rules.legacy_victory_label.is_some() && rules.legacy_goal.is_none())
                        || (e.goal_rule.is_some() && rules.legacy_goal.is_some())
                    {
                        return Err("Platformer movement needs a dynamic sprite, valid jump speed and a fall limit below the spawn position".into());
                    }
                }
                if !(0.0..=1000.).contains(&controller.speed)
                    || e.visual.as_ref().is_some_and(|v| v.shape == Shape::Cube)
                {
                    return Err(
                        "2D 플레이어 컨트롤러에는 0~1000 범위의 속도와 평면 엔티티가 필요합니다."
                            .into(),
                    );
                }
            }
            if let Some(ui) = &e.ui
                && (ui.caption.chars().count() > 256
                    || ui.caption.chars().any(char::is_control)
                    || ui.outline.is_some_and(|o| ui.kind != UiKind::Label || o.width_px > 3)
                    || e.visual
                        .as_ref()
                        .is_none_or(|v| v.shape != Shape::Sprite || v.texture.is_some()))
            {
                return Err(
                    "UI controls need a sprite and a single-line caption of up to 256 characters"
                        .into(),
                );
            }
            if let Some(b) = &e.body {
                if !b
                    .initial_velocity
                    .iter()
                    .all(|v| (-1000.0..=1000.).contains(v))
                    || !(-3600.0..=3600.).contains(&b.angular_velocity)
                    || !(0.0..=100.).contains(&b.linear_damping)
                    || !(0.0..=1.).contains(&b.restitution)
                    || !(0.0..=1.).contains(&b.friction)
                {
                    return Err(
                        "2D Rigidbody 속도, 감쇠, 반발, 마찰 계수가 유효 범위를 벗어났습니다.".into(),
                    );
                }
                if !b.gravity.is_finite() || b.gravity.abs() > 1000. {
                    return Err("Invalid gravity".into());
                }
                if !v2 && b.has_dynamics_settings() {
                    return Err(format!(
                        "{}: mass, rotation lock and material combination rules require physics v2",
                        e.name
                    ));
                }
                if (b.mass.is_some() || b.lock_rotation)
                    && (b.kind != BodyKind::Dynamic || e.player_controller.is_some())
                {
                    return Err(format!(
                        "{}: mass and rotation lock require a dynamic body without a player controller",
                        e.name
                    ));
                }
                if b.mass.is_some_and(|mass| !(0.001..=10000.).contains(&mass)) {
                    return Err(format!("{}: body mass must be in 0.001..=10000", e.name));
                }
                if b.lock_rotation && b.angular_velocity != 0. {
                    return Err(format!(
                        "{}: lock_rotation requires zero angular_velocity",
                        e.name
                    ));
                }

                if e.visual.as_ref().is_none_or(|v| {
                    v.shape != Shape::Sprite
                        && !(v.shape.is_planar_primitive() && v2 && e.collider.is_some())
                }) || t.rotation[..2].iter().any(|v| v.abs() > 0.0001)
                {
                    return Err(
                        "2D physics requires a Sprite or a planar visual with an explicit physics v2 collider, rotating in the XY plane"
                            .into(),
                    );
                }
            }
            if let Some(b) = &e.body
                && b.kind == BodyKind::Kinematic
                && !v2
            {
                return Err(format!("{}: kinematic bodies require physics v2", e.name));
            }
            if let Some(collider) = &e.collider {
                if !v2 {
                    return Err(format!("{}: mir.collider requires physics v2", e.name));
                }
                let Some(body) = &e.body else {
                    return Err(format!("{}: mir.collider needs a 2D body", e.name));
                };
                if e.player_controller.is_some() && collider.sensor {
                    return Err(format!(
                        "{}: a player controller needs a solid mir.collider and cannot use a sensor",
                        e.name
                    ));
                }
                collider
                    .validate(&body.kind)
                    .map_err(|error| format!("{}: {error}", e.name))?;
            }
            if let Some(path) = &e.script
                && !self.scripts.contains_key(path)
            {
                return Err(format!("Missing script: {path}"));
            }
        }
        for e in &self.scene.entities {
            if let Some(joint) = &e.joint {
                joint
                    .validate(e, &parents, self.settings.physics.version)
                    .map_err(|error| format!("{}: mir.joint {error}", e.name))?;
            }
            if let Some(camera) = e.camera {
                camera.effects.validate().map_err(|error| format!("{}: {error}", e.name))?;
                if !(0.2..=500.).contains(&camera.zoom)
                    || !(0.0..=100.).contains(&camera.follow_speed)
                {
                    return Err("Camera zoom must be 0.2-500 and follow speed must be 0-100".into());
                }
                camera.framing.validate()?;
                if camera
                    .target
                    .is_some_and(|id| id == e.id || !parents.contains_key(&id))
                {
                    return Err("Camera target must be another entity in this scene".into());
                }
            }
            let mut outside = false;
            component_entity_references(e, &self.components, &mut |id| {
                outside |= !parents.contains_key(&id);
            });
            let mut missing = None;
            component_asset_references(e, &self.components, &mut |kind, text| {
                let id = Uuid::parse_str(text).ok();
                let known = match kind {
                    AssetKind::Texture => id.is_some_and(|id| self.textures.contains_key(&id)),
                    AssetKind::Sound => true,
                };
                if !known {
                    missing.get_or_insert(kind);
                }
            });
            if outside {
                return Err(format!(
                    "{}: component entity fields must reference an entity in this scene",
                    e.name
                ));
            }
            if let Some(kind) = missing {
                return Err(format!(
                    "{}: component {kind:?} asset is not in the project",
                    e.name
                ));
            }
            let mut cursor = e.parent;
            let mut ancestors = BTreeSet::from([e.id]);
            while let Some(id) = cursor {
                if !ancestors.insert(id) {
                    return Err("Hierarchy contains a cycle".into());
                }
                if ancestors.len() > 128 {
                    return Err("Hierarchy is too deep".into());
                }
                let group = parents.get(&id).ok_or("Missing parent")?;
                if e.body.is_some()
                    && (!group.group
                        || group.body.is_some()
                        || group.transform.rotation[..2]
                            .iter()
                            .any(|v| v.abs() > 0.0001))
                {
                    return Err("2D bodies require planar group ancestors".into());
                }
                cursor = group.parent;
            }
        }
        Ok(())
    }
    /// Returns the game title, or the project name when the title is blank.
    pub fn game_title(&self) -> &str {
        if self.settings.game_title.trim().is_empty() {
            &self.name
        } else {
            &self.settings.game_title
        }
    }
}

/// Checks a script path: a `.rs` file under `scripts/`, at most 200 bytes, without empty, dot, reserved Windows device or invalid-character components.
pub fn validate_script_path(path: &str) -> Result<(), String> {
    if path.len() > 200
        || !path.starts_with("scripts/")
        || !path.ends_with(".rs")
        || path.contains('\\')
        || path.split('/').any(|p| {
            p.is_empty()
                || p == "."
                || p == ".."
                || p.ends_with('.')
                || p.ends_with(' ')
                || p.chars().any(|c| c.is_control() || ":*?\"<>|".contains(c))
                || [
                    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6",
                    "COM7", "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7",
                    "LPT8", "LPT9",
                ]
                .contains(&p.split('.').next().unwrap_or("").to_uppercase().as_str())
        })
    {
        return Err("Expected a valid Rust .rs path under scripts/".into());
    }
    Ok(())
}

/// A reflected planar transform must keep its signed Z scale. A general 3D
/// decomposition can encode that same matrix with a forbidden X or Y rotation.
fn hierarchy_trs(matrix: Mat4) -> Option<Transform> {
    let planar = matrix.x_axis.z == 0.
        && matrix.y_axis.z == 0.
        && matrix.z_axis.x == 0.
        && matrix.z_axis.y == 0.;
    let (scale, rotation, position) = if planar {
        let x = matrix.x_axis.truncate().truncate();
        let y = matrix.y_axis.truncate().truncate();
        let width = x.length();
        if width == 0. {
            return None;
        }
        (
            Vec3::new(width, x.perp_dot(y) / width, matrix.z_axis.z),
            Quat::from_rotation_z(x.to_angle()),
            matrix.w_axis.truncate(),
        )
    } else {
        matrix.to_scale_rotation_translation()
    };
    let transform = Transform {
        position: position.to_array(),
        rotation: rotation.to_array(),
        scale: scale.to_array(),
    };
    matrix
        .abs_diff_eq(transform.matrix(), 0.0001)
        .then_some(transform)
}

impl Scene {
    pub(crate) fn draw_depth(&self, entity: &Entity, legacy: f32) -> f32 {
        if let Some(id) = entity.draw_layer
            && let Some((index, layer)) = self
                .layers
                .iter()
                .enumerate()
                .find(|(_, layer)| layer.id == id)
        {
            return layer.draw_depth(index);
        }
        legacy
    }

    /// How visuals at the same draw depth are painted, back to front: by
    /// [`Visual::sort_order`], then from top to bottom by world Y on a Y-sorted layer.
    /// Scene order settles what remains. `root_y` is the world Y of the entity's
    /// topmost parent, so the parts of one composition sort together and keep their
    /// scene order.
    pub(crate) fn paint_order(&self, entity: &Entity, root_y: f32) -> (i32, f32) {
        let order = entity.visual.as_ref().map_or(0, |v| v.sort_order);
        let y_sorted = entity.draw_layer.is_some_and(|id| {
            self.layers.iter().any(|layer| layer.id == id && layer.y_sort)
        });
        (order, if y_sorted { -root_y } else { 0. })
    }

    pub(crate) fn draw_matrix_2d(&self, entity: &Entity, mut matrix: Mat4) -> Mat4 {
        matrix.w_axis.z = self.draw_depth(entity, matrix.w_axis.z);
        matrix
    }

    /// Drop one or more hierarchy rows onto an entity. Existing compositions accept more children.
    pub fn compose(
        &mut self,
        id: Uuid,
        target: Uuid,
        sources: &BTreeSet<Uuid>,
    ) -> Result<Uuid, String> {
        let nodes: BTreeMap<_, _> = self.entities.iter().map(|e| (e.id, e)).collect();
        let dest = nodes.get(&target).ok_or("합성 대상을 찾을 수 없습니다.")?;
        if sources.is_empty()
            || sources.contains(&target)
            || sources.iter().any(|s| !nodes.contains_key(s))
        {
            return Err("서로 다른 엔티티를 선택하세요.".into());
        }
        let ancestors = |key: Uuid| std::iter::successors(nodes[&key].parent, |p| nodes[p].parent);
        if ancestors(target).any(|p| sources.contains(&p))
            || sources.iter().any(|s| ancestors(*s).any(|p| p == target))
        {
            return Err("부모와 자손은 이미 같은 계층에 있습니다.".into());
        }
        let folder = self
            .folders
            .iter()
            .find(|(_, ids)| ids.contains(&target))
            .map(|(name, _)| name.clone());
        let root = if dest.group {
            let world = self.world_matrices();
            let inverse = world[&target].inverse();
            let target_ancestors: BTreeSet<_> = ancestors(target).collect();
            let mut changes = Vec::new();
            let mut helpers = Vec::new();
            for &source in sources {
                if ancestors(source).any(|p| sources.contains(&p)) {
                    continue;
                }
                let local = inverse * world[&source];
                let mut entity = nodes[&source].clone();
                entity.parent = Some(target);
                if let Some(transform) = hierarchy_trs(local) {
                    entity.transform = transform;
                } else {
                    // Keep the shared ancestor basis. Only the distinct branches
                    // need inverse/forward TRS helpers to reproduce a shear.
                    let common = ancestors(source).find(|p| target_ancestors.contains(p));
                    let mut attach = target;
                    let mut append = |t: Transform| {
                        if t == Transform::default() {
                            return;
                        }
                        let mut helper = Entity::empty("변환", t.position);
                        helper.transform = t;
                        helper.group = true;
                        helper.parent = Some(attach);
                        attach = helper.id;
                        helpers.push(helper);
                    };
                    for key in std::iter::once(target)
                        .chain(ancestors(target))
                        .take_while(|&key| Some(key) != common)
                    {
                        let t = &nodes[&key].transform;
                        append(Transform {
                            scale: Vec3::from(t.scale).recip().to_array(),
                            ..Default::default()
                        });
                        append(Transform {
                            rotation: Quat::from_array(t.rotation).inverse().to_array(),
                            position: (Quat::from_array(t.rotation).inverse()
                                * -Vec3::from(t.position))
                            .to_array(),
                            ..Default::default()
                        });
                    }
                    for key in ancestors(source)
                        .take_while(|&key| Some(key) != common)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                    {
                        append(nodes[&key].transform.clone());
                    }
                    entity.parent = Some(attach);
                }
                changes.push(entity);
            }
            let mut changes: BTreeMap<_, _> = changes.into_iter().map(|e| (e.id, e)).collect();
            for e in &mut self.entities {
                if let Some(new) = changes.remove(&e.id) {
                    *e = new;
                }
            }
            self.entities.extend(helpers);
            target
        } else {
            let suffix = " 합성";
            let name_end = dest.name.floor_char_boundary(256 - suffix.len());
            let name = format!("{}{suffix}", &dest.name[..name_end]);
            let mut members = sources.clone();
            members.insert(target);
            self.group_entities(id, &members)?;
            let group_index = self.entities.iter().position(|e| e.id == id).unwrap();
            let mut group = self.entities.remove(group_index);
            group.name = name;
            // Keep the destination row visible after a large hierarchy is composed.
            let target_index = self.entities.iter().position(|e| e.id == target).unwrap();
            self.entities.insert(target_index, group);
            id
        };
        let mut children: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for e in &self.entities {
            if let Some(parent) = e.parent {
                children.entry(parent).or_default().push(e.id);
            }
        }
        let mut stack = vec![root];
        let mut moved = BTreeSet::new();
        while let Some(e) = stack.pop() {
            moved.insert(e);
            if let Some(kids) = children.get(&e) {
                stack.extend(kids);
            }
        }
        for ids in self.folders.values_mut() {
            ids.retain(|e| !moved.contains(e));
        }
        if let Some(folder) = folder {
            self.folders.entry(folder).or_default().extend(moved);
        }
        Ok(root)
    }

    /// Removes the entities in `removed` and their descendants, takes them out of folders,
    /// and clears every reference the remaining entities hold to them: standard component
    /// links, camera targets, goal rules and custom `entity` fields of the components in
    /// `definitions`. Returns the full set of removed IDs; fails if an ID is not in the scene.
    pub fn delete_with_references(
        &mut self,
        mut removed: BTreeSet<Uuid>,
        definitions: &BTreeMap<String, ComponentDefinition>,
    ) -> Result<BTreeSet<Uuid>, String> {
        if removed.is_empty()
            || self
                .entities
                .iter()
                .filter(|e| removed.contains(&e.id))
                .count()
                != removed.len()
        {
            return Err("Entity not found".into());
        }
        loop {
            let previous = removed.len();
            for e in &self.entities {
                if e.parent.is_some_and(|p| removed.contains(&p)) {
                    removed.insert(e.id);
                }
            }
            if previous == removed.len() {
                break;
            }
        }
        for members in self.folders.values_mut() {
            members.retain(|id| !removed.contains(id));
        }
        clear_references(&mut self.entities, &removed, definitions);
        Ok(removed)
    }

    /// Detach the selected subtrees as scene roots without moving their contents.
    pub fn detach_entities(&mut self, selected: &BTreeSet<Uuid>) -> Result<(), String> {
        let nodes: BTreeMap<_, _> = self.entities.iter().map(|e| (e.id, e)).collect();
        if selected.iter().any(|id| !nodes.contains_key(id)) {
            return Err("Entity not found".into());
        }
        let world = self.world_matrices();
        let mut changes = BTreeMap::new();
        for id in selected {
            let node = nodes[id];
            let ancestors = std::iter::successors(node.parent, |parent| nodes[parent].parent);
            if node.parent.is_none() || ancestors.clone().any(|parent| selected.contains(&parent)) {
                continue;
            }
            let transform = hierarchy_trs(world[id]).ok_or_else(|| format!(
                "Cannot detach '{}': its world transform contains shear. Align the rotations or use uniform parent scale first.", node.name
            ))?;
            let parallax = node
                .parallax
                .or_else(|| ancestors.filter_map(|p| nodes[&p].parallax).next());
            changes.insert(*id, (transform, parallax));
        }
        if changes.is_empty() {
            return Err("Selection is already at the scene root".into());
        }
        for node in &mut self.entities {
            if let Some((transform, parallax)) = changes.remove(&node.id) {
                node.parent = None;
                node.transform = transform;
                node.parallax = parallax;
            }
        }
        Ok(())
    }

    /// Wraps the selected entities in a new group with the given ID at their average position, keeping their world transforms. At least two entities are required.
    pub fn group_entities(&mut self, id: Uuid, selected: &BTreeSet<Uuid>) -> Result<(), String> {
        let scene = &*self;
        let nodes: BTreeMap<_, _> = scene.entities.iter().map(|e| (e.id, e)).collect();
        if selected.len() < 2
            || selected.iter().any(|id| !nodes.contains_key(id))
            || id.is_nil()
            || nodes.contains_key(&id)
        {
            return Err("Invalid group selection or ID".into());
        }
        let roots: Vec<_> = scene
            .entities
            .iter()
            .filter(|e| {
                if !selected.contains(&e.id) {
                    return false;
                }
                let mut parent = e.parent;
                while let Some(id) = parent {
                    if selected.contains(&id) {
                        return false;
                    }
                    parent = nodes[&id].parent;
                }
                true
            })
            .collect();
        let first = roots.first().ok_or("No objects selected")?;
        let parent = first
            .parent
            .filter(|p| roots.iter().all(|e| e.parent == Some(*p)));
        let world = scene.world_matrices();
        let basis = parent.map_or(Mat4::IDENTITY, |p| world[&p]);
        let pivot = roots
            .iter()
            .map(|e| {
                basis
                    .inverse()
                    .transform_point3(world[&e.id].w_axis.truncate())
            })
            .sum::<Vec3>()
            / roots.len() as f32;
        let mut group = Entity::empty("합성", pivot.to_array());
        group.parent = parent;
        group.group = true;
        group.id = id;
        let inverse = (basis * group.transform.matrix()).inverse();
        let mut new_entities = vec![group];
        let mut updates = BTreeMap::new();
        let mut proxies = BTreeMap::new();
        for root in roots {
            let mut entity = root.clone();
            entity.parent = Some(id);
            if root.parent == parent {
                entity.transform.position =
                    (Vec3::from(root.transform.position) - pivot).to_array();
            } else {
                let local = inverse * world[&root.id];
                if let Some(transform) = hierarchy_trs(local) {
                    entity.transform = transform;
                } else {
                    // Preserve a sheared world transform with its original TRS chain.
                    let mut chain = Vec::new();
                    let mut p = root.parent;
                    while let Some(key) = p {
                        chain.push(nodes[&key]);
                        p = nodes[&key].parent;
                    }
                    let mut attach = id;
                    for old in chain.into_iter().rev() {
                        attach = *proxies.entry(old.id).or_insert_with(|| {
                            let mut proxy = Entity::empty(&old.name, old.transform.position);
                            proxy.group = true;
                            proxy.parent = Some(attach);
                            proxy.transform = old.transform.clone();
                            if attach == id {
                                proxy.transform.position =
                                    (Vec3::from(proxy.transform.position) - pivot).to_array();
                            }
                            let key = proxy.id;
                            new_entities.push(proxy);
                            key
                        });
                    }
                    entity.parent = Some(attach);
                }
            }
            updates.insert(entity.id, entity);
        }
        for e in &mut self.entities {
            if let Some(update) = updates.remove(&e.id) {
                *e = update;
            }
        }
        self.entities.extend(new_entities);
        Ok(())
    }

    /// Maps each entity that has a group ancestor to its outermost group ancestor; other entities are omitted.
    pub fn group_membership(&self) -> BTreeMap<Uuid, Uuid> {
        let mut groups = BTreeMap::new();
        if !self.entities.iter().any(|e| e.group) {
            return groups;
        }
        let nodes: BTreeMap<_, _> = self.entities.iter().map(|e| (e.id, e)).collect();
        for e in &self.entities {
            let mut cursor = e.parent;
            while let Some(parent) = cursor.and_then(|p| nodes.get(&p)) {
                if parent.group {
                    groups.insert(e.id, parent.id);
                }
                cursor = parent.parent;
            }
        }
        groups
    }

    /// Returns the outermost group containing the entity, or the entity itself.
    pub fn outer_group(&self, id: Uuid) -> Uuid {
        let mut selected = id;
        let mut cursor = self
            .entities
            .iter()
            .find(|e| e.id == id)
            .and_then(|e| e.parent);
        while let Some(parent) = cursor {
            let Some(e) = self.entities.iter().find(|e| e.id == parent) else {
                break;
            };
            if e.group {
                selected = parent;
            }
            cursor = e.parent;
        }
        selected
    }

    /// Computes each entity's world matrix, keyed by ID.
    pub fn world_matrices(&self) -> BTreeMap<Uuid, Mat4> {
        let mut transforms = WorldTransforms::default();
        transforms.update(self);
        self.entities
            .iter()
            .enumerate()
            .map(|(i, e)| (e.id, transforms.at(i)))
            .collect()
    }
}

/// Per-renderer workspace. Indices refer to the current presentation scene, including transient entities.
#[derive(Default)]
pub(crate) struct WorldTransforms {
    indices: std::collections::HashMap<Uuid, usize>,
    resolved: Vec<Option<Mat4>>,
}

impl WorldTransforms {
    #[cfg(feature = "render")]
    pub(crate) fn reserve_entities(&mut self, count: usize) {
        self.indices.reserve(count.saturating_sub(self.indices.len()));
        self.resolved.reserve(count.saturating_sub(self.resolved.len()));
    }
    pub(crate) fn update(&mut self, scene: &Scene) {
        self.indices.clear();
        self.indices
            .extend(scene.entities.iter().enumerate().map(|(i, e)| (e.id, i)));
        self.resolved.clear();
        self.resolved.resize(scene.entities.len(), None);
        for index in 0..scene.entities.len() {
            self.resolve(scene, index, 0);
        }
    }
    fn resolve(&mut self, scene: &Scene, index: usize, depth: usize) -> Mat4 {
        if let Some(matrix) = self.resolved[index] {
            return matrix;
        }
        if depth > 128 {
            return Mat4::IDENTITY;
        }
        let node = &scene.entities[index];
        let parent = node.parent.and_then(|id| self.indices.get(&id).copied());
        let parent = parent.map_or(Mat4::IDENTITY, |p| self.resolve(scene, p, depth + 1));
        let matrix = parent * node.transform.matrix();
        self.resolved[index] = Some(matrix);
        matrix
    }
    #[cfg(feature = "render")]
    pub(crate) fn entity_index(&self, id: Uuid) -> Option<usize> {
        self.indices.get(&id).copied()
    }
    pub(crate) fn at(&self, index: usize) -> Mat4 {
        self.resolved[index].unwrap()
    }
    /// Index of the topmost parent of the entity at `index`, or `index` itself.
    pub(crate) fn root(&self, scene: &Scene, mut index: usize) -> usize {
        for _ in 0..128 {
            match scene.entities[index].parent.and_then(|id| self.indices.get(&id)) {
                Some(&parent) => index = parent,
                None => break,
            }
        }
        index
    }
    /// Rebase a presentation scene from the primary camera to another view. Inherited
    /// parallax layers translate as a unit, including children without their own factor.
    pub(crate) fn apply_camera_parallax(&mut self, scene: &Scene, delta: glam::Vec2) {
        if delta == glam::Vec2::ZERO { return; }
        for (index, matrix) in self.resolved.iter_mut().enumerate() {
            let mut ancestor = index;
            let mut factor = glam::Vec2::ONE;
            for _ in 0..128 {
                let entity = &scene.entities[ancestor];
                if let Some(value) = entity.parallax {
                    factor = value.into();
                    break;
                }
                match entity.parent.and_then(|id| self.indices.get(&id).copied()) {
                    Some(parent) => ancestor = parent,
                    None => break,
                }
            }
            if let Some(matrix) = matrix {
                matrix.w_axis += (delta * (glam::Vec2::ONE - factor)).extend(0.).extend(0.);
            }
        }
    }

    #[cfg(feature = "render")]
    pub(crate) fn apply_draw_layers(&mut self, scene: &Scene) {
        for (entity, matrix) in scene.entities.iter().zip(&mut self.resolved) {
            if entity.draw_layer.is_some() {
                *matrix = matrix.map(|world| scene.draw_matrix_2d(entity, world));
            }
        }
    }
    #[cfg(feature = "render")]
    pub(crate) fn contains(&self, id: &Uuid) -> bool {
        self.indices.contains_key(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn character_tuning_is_optional_and_only_custom_values_require_a_v2_body() {
        let mut project = Project::new("Runner".into(), "starter-2d").unwrap();
        let original = serde_json::to_string(&project).unwrap();
        let game_id = crate::runtime::checkpoint::game_id(&project).unwrap();
        assert!(!original.contains("\"tuning\""));
        project.scene.entities[0].player_controller =
            Some(serde_json::from_str(r#"{"speed":4,"tuning":{}}"#).unwrap());
        assert_eq!(serde_json::to_string(&project).unwrap(), original);
        assert_eq!(
            crate::runtime::checkpoint::game_id(&project).unwrap(),
            game_id
        );

        let controller: PlayerController2D =
            serde_json::from_str(r#"{"speed":4,"tuning":{"step_height":0.3}}"#).unwrap();
        assert_eq!(
            controller.tuning,
            CharacterTuning {
                step_height: 0.3,
                ..Default::default()
            }
        );
        project.scene.entities[0].player_controller = Some(controller);
        project.scene.entities[0].body = Some(RigidBody2D::default());
        assert!(
            project
                .validate()
                .unwrap_err()
                .contains("requires physics v2")
        );
        project.settings.physics.version = PhysicsVersion::V2;
        project.validate().unwrap();
        let player = &project.scene.entities[0];
        let saved = serde_json::to_value(player).unwrap();
        let tuning = &saved["components"]["mir.player_controller"]["tuning"];
        assert_eq!(tuning["max_slope_degrees"], 45.);
        assert_eq!(tuning["jump_release_factor"], 1.);
        assert_eq!(serde_json::from_value::<Entity>(saved).unwrap(), *player);
        assert_eq!(
            Entity::from_flat_document(player.flat_document()).unwrap(),
            *player
        );
        project.scene.entities[0].body = None;
        assert!(project.validate().unwrap_err().contains("dynamic body"));
    }

    #[test]
    fn character_tuning_rejects_unknown_fields_and_out_of_range_values() {
        assert!(serde_json::from_str::<CharacterTuning>(r#"{"jump_bufffer":0.1}"#).is_err());
        for (key, invalid) in [
            ("max_slope_degrees", 91.),
            ("slide_slope_degrees", -1.),
            ("step_height", -0.1),
            ("step_width", 0.),
            ("snap_distance", 10001.),
            ("coyote_time", -0.1),
            ("jump_buffer", 1.1),
            ("jump_release_factor", 1.1),
        ] {
            let tuning: CharacterTuning =
                serde_json::from_value(serde_json::json!({ (key): invalid })).unwrap();
            assert!(tuning.validate().unwrap_err().contains(key));
        }
        let invalid = CharacterTuning {
            coyote_time: f32::NAN,
            ..Default::default()
        };
        assert!(invalid.validate().unwrap_err().contains("coyote_time"));
    }

    #[test]
    fn colliders_save_under_their_component_key_and_absent_ones_write_no_bytes() {
        let mut project = Project::new("Colliders".into(), "starter-2d").unwrap();
        let v1 = serde_json::to_string(&project).unwrap();
        let fingerprint = fingerprint_layout(|| serde_json::to_string(&project)).unwrap();
        for text in [&v1, &fingerprint] {
            assert!(!text.contains("collider") && !text.contains("kinematic"));
        }
        project.settings.physics.version = PhysicsVersion::V2;
        let mut ledge = Entity::sprite("Ledge", [0., -3., 0.], [4., 0.5, 1.], [1.; 4]);
        ledge.body = Some(RigidBody2D {
            kind: BodyKind::Kinematic,
            ..Default::default()
        });
        let collider = crate::Collider2D {
            shapes: vec![
                crate::ColliderShape::Box {
                    size: [4., 0.5],
                    offset: [0.; 2],
                    angle: 0.,
                },
                crate::ColliderShape::Polyline {
                    points: vec![[-2., 0.25], [0., 0.5], [2., 0.25]],
                    closed: false,
                },
            ],
            sensor: false,
            one_way: true,
            friction: Some(0.5),
            restitution: None,
            density: 1.,
        };
        ledge.collider = Some(collider.clone());
        let file = serde_json::to_value(&ledge).unwrap();
        assert_eq!(file["body"]["kind"], "kinematic");
        assert_eq!(file["components"]["mir.collider"], serde_json::to_value(&collider).unwrap());
        assert!(file.get("collider").is_none());
        let flat = ledge.flat_document();
        assert_eq!(flat["collider"], file["components"]["mir.collider"]);
        assert!(flat["components"].get("mir.collider").is_none());
        assert_eq!(Entity::from_flat_document(flat).unwrap(), ledge);
        project.scene.entities.push(ledge);
        project.validate().unwrap();
        let text = serde_json::to_string(&project).unwrap();
        assert_eq!(serde_json::from_str::<Project>(&text).unwrap(), project);
    }
    #[test]
    fn physics_v1_writes_no_bytes_and_v2_refuses_the_rapier_scene_flags() {
        let mut project = Project::new("Physics".into(), "starter-2d").unwrap();
        let v1 = serde_json::to_vec(&project).unwrap();
        assert!(!String::from_utf8_lossy(&v1).contains("physics"));
        let game = crate::runtime::checkpoint::game_id(&project).unwrap();
        project.settings.physics.version = PhysicsVersion::V1;
        assert_eq!(crate::runtime::checkpoint::game_id(&project).unwrap(), game);
        project.settings.physics.version = PhysicsVersion::V2;
        let v2 = serde_json::to_value(&project.settings).unwrap();
        assert_eq!(v2["physics"], serde_json::json!({"version": "v2"}));
        assert_eq!(
            serde_json::from_value::<ProjectSettings>(v2).unwrap().physics.version,
            PhysicsVersion::V2
        );
        project.validate().unwrap();
        project.scene.rapier_props = true;
        assert!(project.validate().unwrap_err().contains("rapier_props"));
        project.scene.rapier_props = false;
        project.scene.rapier_player_push = true;
        assert!(project.validate().is_err());
        assert!(
            serde_json::from_value::<PhysicsSettings>(serde_json::json!({"version": "v3"}))
                .is_err()
        );
    }

    #[test]
    fn script_limits_serialize_only_when_raised_and_reject_values_past_the_caps() {
        let settings = ProjectSettings::default();
        let json = serde_json::to_value(&settings).unwrap();
        assert!(json.get("script_limits").is_none());
        let mut raised = settings.clone();
        raised.script_limits = ScriptLimits {
            fuel_per_callback: 1_000_000,
            memory_bytes: 4 * 1024 * 1024,
            commands_per_callback: 512,
            consecutive_traps: 10,
        };
        raised.validate().unwrap();
        let text = serde_json::to_string(&raised).unwrap();
        let back: ProjectSettings = serde_json::from_str(&text).unwrap();
        assert_eq!(back.script_limits, raised.script_limits);
        let partial: ProjectSettings =
            serde_json::from_str(r#"{"script_limits": {"consecutive_traps": 5}}"#).unwrap();
        assert_eq!(partial.script_limits.consecutive_traps, 5);
        assert_eq!(partial.script_limits.fuel_per_callback, 200_000);
        for (field, edit) in [
            (
                "fuel_per_callback",
                (|l: &mut ScriptLimits| l.fuel_per_callback = MAX_SCRIPT_FUEL + 1)
                    as fn(&mut ScriptLimits),
            ),
            ("memory_bytes", |l| {
                l.memory_bytes = MAX_SCRIPT_MEMORY + 64 * 1024
            }),
            ("memory_bytes", |l| l.memory_bytes = 3 * 1024 * 1024 + 1),
            ("commands_per_callback", |l| {
                l.commands_per_callback = MAX_SCRIPT_COMMANDS + 1
            }),
            ("consecutive_traps", |l| {
                l.consecutive_traps = MAX_CONSECUTIVE_TRAPS + 1
            }),
            ("consecutive_traps", |l| l.consecutive_traps = 0),
            ("fuel_per_callback", |l| l.fuel_per_callback = 1),
        ] {
            let mut limits = ScriptLimits::default();
            edit(&mut limits);
            let error = limits.validate().unwrap_err();
            assert!(error.contains(field), "{error}");
            let mut settings = ProjectSettings::default();
            settings.script_limits = limits;
            assert!(settings.validate().is_err());
        }
        assert_eq!(
            MAX_SCRIPT_COMMANDS as usize,
            crate::runtime::COMMAND_CAPACITY
        );
    }

    #[test]
    fn build_capacities_are_aligned_and_only_explicit_limits_are_ceilings() {
        assert_eq!(build_capacity(Some("65"), 64), 128);
        let settings = ProjectSettings::default();
        settings.validate().unwrap();
        let check = |name: &str, configured: Option<&str>, default, field: fn(&mut ProjectSettings) -> &mut usize| {
            let mut changed = settings.clone();
            let expected = configured.map_or(default, |raw| {
                raw.parse::<usize>().unwrap().next_power_of_two()
            });
            assert_eq!(*field(&mut changed), expected, "{name}");
            *field(&mut changed) = 0;
            assert!(changed.validate().is_err(), "{name} accepted zero");
            *field(&mut changed) = expected + 1;
            if configured.is_some() || (expected + 1).checked_next_power_of_two().is_none() {
                assert!(changed.validate().is_err(), "{name} accepted an excessive capacity");
            } else {
                changed.validate().expect("unconfigured defaults are not hard ceilings");
            }
        };
        check("MIR_MAX_ENTITIES", option_env!("MIR_MAX_ENTITIES"), 4096, |s| &mut s.max_entities);
        check("MIR_MAX_COMPONENTS", option_env!("MIR_MAX_COMPONENTS"), 64, |s| &mut s.max_components);
        check("MIR_MAX_SYSTEMS", option_env!("MIR_MAX_SYSTEMS"), 64, |s| &mut s.max_systems);
    }
    #[test]
    fn larger_world_exceeds_legacy_entity_component_and_system_limits() {
        let mut p = Project::new("Large world".into(), "empty").unwrap();
        p.settings.max_entities = 4100;
        p.settings.max_components = 65;
        p.settings.max_systems = 65;
        p.settings.align_capacities(None).unwrap();
        p.scene.entities = (0..4097).map(|_| Entity::empty("Slot", [0.; 3])).collect();
        let path = "scripts/system.rs";
        p.scripts.insert(
            path.into(),
            "use mir_script::prelude::*; pub fn on_update(_game: &mut Game) {}".into(),
        );
        for i in 0..65 {
            let name = format!("Type{i}");
            p.components.insert(
                name.clone(),
                ComponentDefinition {
                    fields: BTreeMap::new(),
                },
            );
            p.systems.push(SystemDefinition {
                name: format!("System{i}"),
                enabled: false,
                while_paused: false,
                script: path.into(),
                query: vec![name],
            });
        }
        p.systems[0].query = p.components.keys().cloned().collect();
        let runtime = crate::runtime::Runtime::new(&p).unwrap();
        assert_eq!(runtime.active_scene().entities.len(), 4097);
    }
    #[test]
    fn settings_limits_and_legacy_defaults_are_enforced() {
        let mut project = Project::new("Project name".into(), "starter-2d").unwrap();
        assert_eq!(project.game_title(), "Project name");
        project.settings.game_title = "Game title".into();
        assert_eq!(project.game_title(), "Game title");
        project.settings.max_entities = 1;
        assert!(project.validate().unwrap_err().contains("Entity capacity"));
        project.settings.max_entities = 2;
        project.settings.max_components = 1;
        project.components.insert(
            "First".into(),
            ComponentDefinition {
                fields: BTreeMap::new(),
            },
        );
        project.validate().unwrap();
        project.components.insert(
            "Second".into(),
            ComponentDefinition {
                fields: BTreeMap::new(),
            },
        );
        assert!(project.validate().unwrap_err().contains("capacity"));
        project.settings.max_components = 2;
        project.settings.max_systems = 1;
        project.scripts.insert("scripts/player.rs".into(), "use mir_script::prelude::*; pub fn on_update(_game: &mut Game) {}".into());
        for name in ["One", "Two"] {
            project.systems.push(SystemDefinition {
                name: name.into(),
                script: "scripts/player.rs".into(),
                query: vec!["First".into()],
                enabled: true,
                while_paused: false,
            });
        }
        assert!(project.validate().unwrap_err().contains("capacity"));
        project.settings.max_systems = 2;
        project.validate().unwrap();
        project.settings.max_entities = 8193;
        project.settings.max_components = 1023;
        project.settings.align_capacities(None).unwrap();
        assert_eq!(
            (
                project.settings.max_entities,
                project.settings.max_components
            ),
            (16384, 1024)
        );
        project.validate().unwrap();
        project.settings.max_entities = usize::MAX;
        assert!(project.settings.align_capacities(None).is_err());
        project.settings.max_entities = 2;
        project.settings.game_title = "bad\nwindow".into();
        assert!(project.validate().is_err());
        let mut legacy =
            serde_json::to_value(Project::new("Legacy".into(), "empty").unwrap()).unwrap();
        legacy.as_object_mut().unwrap().remove("settings");
        let restored: Project = serde_json::from_value(legacy).unwrap();
        assert_eq!(restored.settings, ProjectSettings::default());
        assert_eq!(restored.game_title(), "Legacy");
    }
    fn pixel_icon() -> GameIcon {
        let mut data = vec![0; 70];
        data[2] = 1;
        data[4] = 1;
        data[6] = 1;
        data[7] = 1;
        data[10] = 1;
        data[12] = 32;
        data[14..18].copy_from_slice(&48u32.to_le_bytes());
        data[18..22].copy_from_slice(&22u32.to_le_bytes());
        data[22..26].copy_from_slice(&40u32.to_le_bytes());
        data[26..30].copy_from_slice(&1i32.to_le_bytes());
        data[30..34].copy_from_slice(&2i32.to_le_bytes());
        data[34] = 1;
        data[36] = 32;
        data[62..66].copy_from_slice(&[30, 20, 10, 255]);
        GameIcon {
            name: "pixel.ico".into(),
            data,
        }
    }
    #[test]
    fn icon_bounds_pixels_and_dimension_consistency_are_validated() {
        let icon = pixel_icon();
        assert_eq!(icon.images().unwrap().len(), 1);
        assert_eq!(icon.rgba(), Some((1, 1, vec![10, 20, 30, 255])));
        let mut wrong = icon.clone();
        wrong.data[18..22].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(wrong.images().is_err());
        let mut wrong = icon.clone();
        wrong.data[26] = 2;
        assert!(wrong.images().is_err());
        let mut wrong = icon.clone();
        wrong.data.truncate(65);
        assert!(wrong.images().is_err());
        // Missing AND mask and alternate bitmap formats must not silently fall
        // back to the default native window icon after passing validation.
        let mut wrong = icon.clone();
        wrong.data.truncate(66);
        wrong.data[14..18].copy_from_slice(&44u32.to_le_bytes());
        assert!(wrong.images().unwrap_err().contains("mask"));
        let mut wrong = icon.clone();
        wrong.data[12] = 24;
        wrong.data[36] = 24;
        assert!(wrong.images().is_err());
        let mut wrong = icon.clone();
        wrong.data[22..30].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        assert!(wrong.images().is_err());
        let mut wrong = icon;
        wrong.data.resize(MAX_ICON_BYTES + 1, 0);
        assert!(wrong.images().is_err());
    }
    #[test]
    fn custom_component_types_references_and_legacy_defaults() {
        let mut project = Project::new("Custom".into(), "starter-2d").unwrap();
        project.components.insert(
            "Speed".into(),
            ComponentDefinition {
                fields: BTreeMap::from([(
                    "value".into(),
                    FieldDefinition {
                        kind: FieldType::Number,
                        default: serde_json::json!(2.0),
                    },
                )]),
            },
        );
        project.scene.entities[0].components.insert(
            "Speed".into(),
            BTreeMap::from([("value".into(), serde_json::json!(3.0))]),
        );
        assert!(project.validate().is_ok());
        project.scene.entities[0]
            .components
            .get_mut("Speed")
            .unwrap()
            .insert("value".into(), serde_json::json!("wrong"));
        assert!(project.validate().is_err());
        project.scene.entities[0].components.clear();
        project.systems.push(SystemDefinition {
            name: "Move".into(),
            script: "scripts/player.rs".into(),
            query: vec!["Missing".into()],
            enabled: true,
            while_paused: false,
        });
        assert!(project.validate().is_err());
        let mut legacy =
            serde_json::to_value(Project::new("Old".into(), "starter-2d").unwrap()).unwrap();
        let root = legacy.as_object_mut().unwrap();
        root.remove("components");
        root.remove("systems");
        for entity in root
            .get_mut("scene")
            .unwrap()
            .get_mut("entities")
            .unwrap()
            .as_array_mut()
            .unwrap()
        {
            entity.as_object_mut().unwrap().remove("components");
        }
        let restored: Project = serde_json::from_value(legacy).unwrap();
        assert!(restored.validate().is_ok());
        assert!(restored.components.is_empty() && restored.systems.is_empty());
    }
    #[test]
    fn rejects_cycles_and_path_escapes() {
        let mut p = Project::new("Demo".into(), "starter-2d").unwrap();
        p.scene.entities[0].parent = Some(p.scene.entities[1].id);
        p.scene.entities[1].parent = Some(p.scene.entities[0].id);
        assert!(p.validate().is_err());
        for path in [
            "../key.rs",
            "scripts/../key.rs",
            "scripts/CON.rs",
            "scripts/a:b.rs",
            "scripts/a\\b.rs",
        ] {
            assert!(validate_script_path(path).is_err(), "{path}");
        }
    }
    #[test]
    fn script_cannot_also_be_a_directory_for_another_script() {
        let mut project = Project::new("Scripts".into(), "empty").unwrap();
        project
            .scripts
            .insert("scripts/main.rs/helper.rs".into(), String::new());
        assert!(project.validate().is_ok());

        project
            .scripts
            .insert("scripts/main.rs".into(), String::new());
        assert!(project.validate().unwrap_err().contains("also a directory"));
    }

    #[test]
    fn serialized_scene_preserves_ids_and_3d_transform() {
        let mut p = Project::new("Demo".into(), "starter-2d").unwrap();
        p.settings.two_dimensional = false;
        p.scene.entities[0].transform.rotation = Quat::from_rotation_y(0.5).to_array();
        let text = serde_json::to_string(&p).unwrap();
        assert_eq!(p, serde_json::from_str::<Project>(&text).unwrap());
        p.validate().unwrap();
    }
    #[test]
    fn legacy_body_writes_only_legacy_fields_until_new_effects_are_set() {
        let classic = serde_json::json!({"kind":"dynamic","gravity":9.0});
        let mut body: RigidBody2D = serde_json::from_value(classic.clone()).unwrap();
        assert_eq!(serde_json::to_value(&body).unwrap(), classic);
        body.initial_velocity = [1., 0.];
        body.angular_velocity = 30.;
        body.linear_damping = 1.;
        body.friction = 0.3;
        body.restitution = 0.8;
        let encoded = serde_json::to_value(&body).unwrap();
        assert_eq!(encoded.as_object().unwrap().len(), 7);
        assert_eq!(body, serde_json::from_value(encoded).unwrap());
    }

    #[test]
    fn initial_physics_rejects_unsupported_rotations_and_shapes() {
        let mut p = Project::new("Demo".into(), "starter-2d").unwrap();
        p.scene.entities[0].body = Some(Body {
            kind: BodyKind::Dynamic,
            gravity: 9.8,
            ..Default::default()
        });
        p.validate().unwrap();
        p.scene.entities[0].transform.rotation = Quat::from_rotation_z(0.5).to_array();
        p.validate().unwrap();
        p.scene.entities[0].transform.rotation = Quat::from_rotation_x(0.5).to_array();
        assert!(p.validate().is_err());
        p.scene.entities[0].transform.rotation = Quat::IDENTITY.to_array();
        p.scene.entities[0].visual.as_mut().unwrap().shape = Shape::Cube;
        assert!(p.validate().is_err());
    }
}

#[cfg(test)]
mod field_type_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn component_numbers_take_one_spelling() {
        let mut values = json!([1, -0.0, 2.5, "3", true, null, [4, -0]]);
        canonical_number(&mut values);
        assert_eq!(values.to_string(), r#"[1.0,0.0,2.5,"3",true,null,[4.0,0.0]]"#);
        // A spelling difference is not a prefab override.
        let source = json!({"components": {"Stat": {"v": 1.0, "p": [1.0, 2.0]}}});
        let instance = json!({"components": {"Stat": {"v": 1, "p": [1, 2]}}});
        assert!(crate::prefab::overrides(&instance, &source, false).is_empty());
    }

    fn field(value: serde_json::Value) -> Result<FieldDefinition, String> {
        let field: FieldDefinition = serde_json::from_value(value).map_err(|e| e.to_string())?;
        field.validate_definition()?;
        Ok(field)
    }

    #[test]
    fn original_field_types_keep_their_bytes_and_new_types_round_trip() {
        for text in [
            r#"{"type":"number","default":4.0}"#,
            r#"{"type":"boolean","default":true}"#,
            r#"{"type":"string","default":"a"}"#,
            r#"{"type":"vec2","default":[0.0,1.5]}"#,
            r#"{"type":"color","default":[1.0,1.0,1.0,0.5]}"#,
            r#"{"type":"entity"}"#,
            r#"{"type":"asset","asset":"sound"}"#,
            r#"{"type":"asset","asset":"texture"}"#,
            r#"{"type":"enum","options":["idle","chase"],"default":"idle"}"#,
            r#"{"type":"list","item":{"type":"enum","options":["a","b"]},"max":4,"default":["b"]}"#,
            r#"{"type":"list","item":{"type":"entity"},"max":8,"default":[]}"#,
        ] {
            let parsed = field(serde_json::from_str(text).unwrap()).unwrap();
            assert_eq!(serde_json::to_string(&parsed).unwrap(), text);
        }
        // Integer spellings of numbers are saved as floats.
        let vec2 = field(json!({"type": "vec2", "default": [0, -0.0]})).unwrap();
        assert_eq!(serde_json::to_string(&vec2).unwrap(), r#"{"type":"vec2","default":[0.0,0.0]}"#);
        let list = field(json!({"type": "list", "item": {"type": "number"}, "max": 2})).unwrap();
        assert_eq!(list.default, json!([]));
    }

    #[test]
    fn invalid_field_schemas_are_refused() {
        for bad in [
            json!({"type": "number"}),
            json!({"type": "vec2", "default": [0]}),
            json!({"type": "color", "default": [2, 0, 0, 1]}),
            json!({"type": "enum", "options": [], "default": ""}),
            json!({"type": "enum", "options": ["a", "a"], "default": "a"}),
            json!({"type": "enum", "options": ["a"], "default": "b"}),
            json!({"type": "number", "options": ["a"], "default": 1}),
            json!({"type": "asset", "default": null}),
            json!({"type": "asset", "asset": "texture", "default": "not-a-uuid"}),
            json!({"type": "list", "item": {"type": "number"}}),
            json!({"type": "list", "item": {"type": "number"}, "max": 0}),
            json!({"type": "list", "item": {"type": "number"}, "max": 65}),
            json!({"type": "list", "item": {"type": "vec2"}, "max": 2}),
            json!({"type": "list", "item": {"type": "list"}, "max": 2}),
            json!({"type": "list", "item": {"type": "entity"}, "max": 2, "default": [null]}),
            json!({"type": "asset", "asset": "sound", "default": "sounds/hit.ogg"}),
            json!({"type": "entity", "default": "4b6f0bb6-6f1f-4b4e-9c55-5d0b43f6b1a1"}),
            json!({"type": "list", "item": {"type": "asset", "asset": "sound"}, "max": 2, "default": ["a.ogg"]}),
            json!({"type": "list", "item": {"type": "number"}, "max": 1, "default": [1, 2]}),
            json!({"type": "entity", "default": "4b6f0bb6-6f1f-4b4e-9c55-5d0b43f6b1a1", "extra": 1}),
        ] {
            assert!(field(bad.clone()).is_err(), "{bad}");
        }
        let id = Uuid::from_u128(0x4b6f0bb6_6f1f_4b4e_9c55_5d0b43f6b1a1);
        for kind in [FieldType::Entity, FieldType::Asset(AssetKind::Texture)] {
            assert!(kind.accepts(&json!(id.to_string())));
            assert!(kind.accepts(&serde_json::Value::Null));
            // All three forms parse as UUIDs, but component values must be canonical.
            for invalid in [
                id.to_string().to_uppercase(),
                id.simple().to_string(),
                Uuid::nil().to_string(),
            ] {
                assert!(!kind.accepts(&json!(invalid)), "{kind:?}: {invalid}");
            }
        }
    }

    #[test]
    fn viewport_texture_reference_survives_round_trip_and_clears_when_deleted() {
        let mut project = Project::new("Monitor".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let mut camera = Entity::empty("Camera", [0.; 3]);
        camera.camera = Some(crate::camera::Camera2D::default());
        let id = camera.id;
        let mut sprite = Entity::sprite("Monitor", [0.; 3], [1.; 3], [1.; 4]);
        sprite.visual.as_mut().unwrap().viewport_texture = Some(id);
        let mut panel = Entity::ui_control(UiKind::Panel, [0.; 3]);
        panel.visual.as_mut().unwrap().viewport_texture = Some(id);
        project.scene.entities.extend([camera, sprite, panel]);
        project.validate().unwrap();
        let bytes = serde_json::to_vec(&project).unwrap();
        let mut decoded: Project = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(project, decoded);
        assert!(decoded.render_texture_ids().is_empty());
        decoded.scene.entities[1].visual.as_mut().unwrap().region =
            Some(crate::texture::TextureRegion { x: 0, y: 0, width: 1, height: 1 });
        assert!(decoded.validate().is_err());
        decoded.scene.entities[1].visual.as_mut().unwrap().region = None;
        decoded.scene.delete_with_references(BTreeSet::from([id]), &decoded.components).unwrap();
        assert!(decoded.scene.entities.iter().all(|e| e.visual.as_ref().unwrap().viewport_texture.is_none()));
        decoded.validate().unwrap();
        assert!(!serde_json::to_string(&decoded).unwrap().contains("viewport_texture"));
    }

    #[test]
    fn scenes_require_entity_fields_in_the_scene_and_texture_assets_in_the_project() {
        let mut project = Project::new("Fields".into(), "starter-2d").unwrap();
        project.components.insert(
            "Link".into(),
            ComponentDefinition {
                fields: BTreeMap::from([
                    ("to".into(), field(json!({"type": "entity"})).unwrap()),
                    (
                        "icons".into(),
                        field(json!({"type": "list", "item": {"type": "asset", "asset": "texture"}, "max": 2}))
                            .unwrap(),
                    ),
                ]),
            },
        );
        let other = Entity::sprite("Other", [1., 0., 0.], [1.; 3], [1.; 4]);
        let other_id = other.id;
        project.scene.entities.push(other);
        let values = |to: Uuid, icons: serde_json::Value| {
            BTreeMap::from([
                ("to".to_string(), json!(to.to_string())),
                ("icons".to_string(), icons),
            ])
        };
        project.scene.entities[0]
            .components
            .insert("Link".into(), values(other_id, json!([null])));
        project.validate().unwrap();
        let mut copy = project.clone();
        copy.scene.entities[0]
            .components
            .insert("Link".into(), values(Uuid::new_v4(), json!([])));
        assert!(
            copy.validate()
                .unwrap_err()
                .contains("entity in this scene")
        );
        let mut copy = project.clone();
        copy.scene.entities[0].components.insert(
            "Link".into(),
            values(other_id, json!([Uuid::new_v4().to_string()])),
        );
        assert!(
            copy.validate()
                .unwrap_err()
                .contains("asset is not in the project")
        );
    }

    #[test]
    fn events_absent_serialize_identically() {
        let mut project = Project::new("Events".into(), "starter-2d").unwrap();
        let before = serde_json::to_string(&project).unwrap();
        let id = crate::runtime::checkpoint::game_id(&project).unwrap();
        assert!(!before.contains("\"events\""));
        let reread: Project = serde_json::from_str(&before).unwrap();
        assert!(reread.events.is_empty());
        project
            .events
            .insert("ping".into(), EventDefinition::default());
        assert!(
            serde_json::to_string(&project)
                .unwrap()
                .contains("\"events\":{\"ping\":{\"fields\":{}}}")
        );
        project.events.clear();
        assert_eq!(serde_json::to_string(&project).unwrap(), before);
        assert_eq!(crate::runtime::checkpoint::game_id(&project).unwrap(), id);
    }

    #[test]
    fn event_declarations_validate_limits() {
        let base = Project::new("Events".into(), "empty").unwrap();
        let field = |value: serde_json::Value| -> FieldDefinition {
            serde_json::from_value(value).unwrap()
        };
        let with = |name: &str, fields: Vec<(&str, FieldDefinition)>| {
            let mut project = base.clone();
            project.events.insert(
                name.into(),
                EventDefinition {
                    fields: fields
                        .into_iter()
                        .map(|(name, field)| (name.to_owned(), field))
                        .collect(),
                    ..Default::default()
                },
            );
            project.validate()
        };
        let number = || field(serde_json::json!({"type": "number", "default": 0}));
        with("ping", vec![("n", number())]).unwrap();
        assert_eq!(base.event_index("ping"), None);
        let mut many = base.clone();
        for i in 0..MAX_EVENTS {
            many.events
                .insert(format!("e{i:02}"), EventDefinition::default());
        }
        many.validate().unwrap();
        assert_eq!(many.event_index("e10"), Some(10));
        many.events
            .insert("overflow".into(), EventDefinition::default());
        assert!(many.validate().is_err());
        let fields: Vec<_> = (0..=MAX_EVENT_FIELDS)
            .map(|i| (format!("f{i:02}"), number()))
            .collect();
        assert!(
            with(
                "ping",
                fields
                    .iter()
                    .map(|(n, f)| (n.as_str(), f.clone()))
                    .collect()
            )
            .is_err()
        );
        assert!(
            with(
                "ping",
                fields[..MAX_EVENT_FIELDS]
                    .iter()
                    .map(|(n, f)| (n.as_str(), f.clone()))
                    .collect()
            )
            .is_ok()
        );
        assert!(with("ping", vec![("items", field(serde_json::json!({
            "type": "list", "item": {"type": "number"}, "max": 2, "default": [1, 2],
        })))]).is_ok());
        for invalid in [
            with(
                "ping",
                vec![(
                    "items",
                    field(
                        serde_json::json!({"type": "list", "item": {"type": "number"}, "max": 2, "default": [1, 2, 3]}),
                    ),
                )],
            ),
            with("1ping", vec![]),
            with("ping", vec![("labels", field(serde_json::json!({
                "type": "list", "item": {"type": "string"}, "max": 2,
                "default": ["a".repeat(MAX_EVENT_TEXT_BYTES + 1)],
            })))]),
            with("ping", vec![("bad name", number())]),
            with(
                "ping",
                vec![(
                    "n",
                    field(serde_json::json!({"type": "number", "default": "x"})),
                )],
            ),
            with(
                "ping",
                vec![(
                    "who",
                    field(
                        serde_json::json!({"type": "entity", "default": Uuid::new_v4().to_string()}),
                    ),
                )],
            ),
            with(
                "ping",
                vec![(
                    "label",
                    field(
                        serde_json::json!({"type": "string", "default": "a".repeat(MAX_EVENT_TEXT_BYTES + 1)}),
                    ),
                )],
            ),
        ] {
            assert!(invalid.is_err());
        }
    }
}

/// Removes the entities in `removed` from `entities` and clears the references the others
/// hold to them, as [`Scene::delete_with_references`] does for a scene. Descendants are not
/// added; the caller passes the full set.
pub(crate) fn clear_references(
    entities: &mut Vec<Entity>,
    removed: &BTreeSet<Uuid>,
    definitions: &BTreeMap<String, ComponentDefinition>,
) {
    entities.retain(|e| !removed.contains(&e.id));
    for entity in entities {
        if entity
            .joint
            .is_some_and(|joint| removed.contains(&joint.target))
        {
            entity.joint = None;
        }
        if let Some(npc) = &mut entity.npc_follow
            && npc.companion.is_some_and(|id| removed.contains(&id))
        {
            npc.companion = None;
        }
        if let Some(guard) = &mut entity.npc_guard
            && guard.target.is_some_and(|id| removed.contains(&id))
        {
            guard.target = None;
        }
        if let Some(sequence) = &mut entity.door_sequence
            && sequence.sound.is_some_and(|id| removed.contains(&id))
        {
            sequence.sound = None;
        }
        if let Some(volume) = &mut entity.audio_volume {
            for cue in [
                &mut volume.enter,
                &mut volume.exit,
                &mut volume.step,
                &mut volume.wet_step,
            ] {
                if cue.is_some_and(|id| removed.contains(&id)) {
                    *cue = None;
                }
            }
        }
        if let Some(camera) = &mut entity.camera
            && camera.target.is_some_and(|id| removed.contains(&id))
        {
            camera.target = None;
        }
        if let Some(visual) = &mut entity.visual
            && visual.viewport_texture.is_some_and(|id| removed.contains(&id))
        {
            visual.viewport_texture = None;
        }
        if let Some(plate) = &mut entity.pressure_plate {
            for link in [&mut plate.actor, &mut plate.door] {
                if link.is_some_and(|id| removed.contains(&id)) {
                    *link = None;
                }
            }
        }
        remap_component_entities(entity, definitions, &mut |id| {
            (!removed.contains(&id)).then_some(id)
        });
        if let Some(mut rule) = entity.goal_rule() {
            if removed.contains(&rule.target) {
                entity.set_goal_rule(None);
            } else if rule.victory_label.is_some_and(|id| removed.contains(&id)) {
                rule.victory_label = None;
                entity.set_goal_rule(Some(rule));
            }
        }
    }
}
