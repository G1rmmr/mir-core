//! Standard components: engine-defined behavior stored in an entity's `components` map.
//!
//! Since schema version 2 a scene file keeps each standard component under a namespaced
//! key such as `mir.pressure_plate`, next to the project's custom components. Custom
//! component names are identifiers and cannot contain `.`, so the two never collide. In
//! memory each standard component stays a typed field of [`Entity`], and the runtime keeps
//! its per-type storage, so the tick path does not change.
//!
//! The game ID and checkpoint state hash still serialize entities with these components as
//! top-level fields, as schema version 1 did, so checkpoints and replays recorded by
//! earlier builds keep matching. [`Entity::flat_document`] gives the same layout to
//! editors that address fields by JSON pointer.
use crate::{Entity, GoalRule, PlayerController2D, PressurePlate};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};
use uuid::Uuid;

/// Prefix of every standard component key.
pub const PREFIX: &str = "mir.";

/// A standard component: an engine type stored under a namespaced key.
pub trait NativeComponent: Serialize + DeserializeOwned {
    /// Key in the entity's `components` map, starting with [`PREFIX`].
    const NAME: &'static str;
    /// Fields that editors and tools list, in display order. See [`FieldSpec`].
    const FIELDS: &'static [FieldSpec] = &[];
    /// Calls `visit` with every entity this component refers to.
    fn references(&self, _visit: &mut dyn FnMut(Uuid)) {}
    /// Replaces every entity reference with the result of `map`.
    fn remap(&mut self, _map: &mut dyn FnMut(Uuid) -> Result<Uuid, String>) -> Result<(), String> {
        Ok(())
    }
}

fn remap_option(
    id: &mut Option<Uuid>,
    map: &mut dyn FnMut(Uuid) -> Result<Uuid, String>,
) -> Result<(), String> {
    *id = id.map(&mut *map).transpose()?;
    Ok(())
}

/// Value kind and fixed bounds of a standard component field.
///
/// Bounds are the ones the engine's validation always applies. Conditions that depend on
/// other fields or on the scene (a guard's sight radius within its search radius, a fall
/// limit below the spawn position, a cue that must name a sound entity) stay in validation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FieldKind {
    /// A JSON object holding the fields whose pointers start with this one.
    Group,
    /// A finite number in `min..=max`.
    Number {
        /// Smallest accepted value.
        min: f32,
        /// Largest accepted value.
        max: f32,
    },
    /// An integer in `min..=max`.
    Integer {
        /// Smallest accepted value.
        min: i64,
        /// Largest accepted value.
        max: i64,
    },
    /// `true` or `false`.
    Boolean,
    /// Two numbers, each in `min..=max`.
    Vec2 {
        /// Smallest accepted component.
        min: f32,
        /// Largest accepted component.
        max: f32,
    },
    /// RGBA, each component in `0..=1`.
    Color,
    /// The UUID of an entity in the same scene.
    Entity(EntityRole),
    /// The UUID of a texture in the project.
    Texture,
    /// One of the listed strings.
    Choice(&'static [&'static str]),
    /// An object whose `tag` key names one of `cases`; the case lists the object's other
    /// fields, with pointers relative to the object.
    Tagged {
        /// Key that names the case, such as `kind`.
        tag: &'static str,
        /// Each case's tag value and fields.
        cases: &'static [(&'static str, &'static [FieldSpec])],
    },
    /// A list of `item` values with `min..=max` entries.
    List {
        /// Kind of every entry.
        item: &'static FieldKind,
        /// Fewest entries.
        min: u16,
        /// Most entries.
        max: u16,
    },
}

/// Entities an entity field accepts. Editors use it to narrow their choices; validation
/// still decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntityRole {
    /// Any entity in the scene.
    Any,
    /// An entity with a visual.
    Visual,
    /// An entity with a sound.
    Sound,
    /// A UI entity.
    Ui,
    /// Another eligible body, as selected by [`crate::Project::joint_targets`].
    JointTarget,
}

/// A field of a standard component.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FieldSpec {
    /// Path from the component object in the file layout, with `/` between object keys,
    /// such as `speed` or `platformer/jump_speed`.
    pub pointer: &'static str,
    /// Value kind and bounds.
    pub kind: FieldKind,
    /// The field may be absent. Omission can restore a non-null default.
    pub optional: bool,
    /// The field accepts an explicit JSON `null`.
    pub nullable: bool,
}

const fn spec(pointer: &'static str, kind: FieldKind) -> FieldSpec {
    FieldSpec {
        pointer,
        kind,
        optional: false,
        nullable: false,
    }
}
const fn optional(pointer: &'static str, kind: FieldKind) -> FieldSpec {
    FieldSpec {
        nullable: true,
        ..defaulted(pointer, kind)
    }
}
const fn defaulted(pointer: &'static str, kind: FieldKind) -> FieldSpec {
    FieldSpec {
        optional: true,
        ..spec(pointer, kind)
    }
}
const fn number(min: f32, max: f32) -> FieldKind {
    FieldKind::Number { min, max }
}
const fn integer(min: i64, max: i64) -> FieldKind {
    FieldKind::Integer { min, max }
}
const fn vec2(min: f32, max: f32) -> FieldKind {
    FieldKind::Vec2 { min, max }
}
const ENTITY: FieldKind = FieldKind::Entity(EntityRole::Any);
const COLLIDER_SIZE: FieldKind = number(0.001, 10000.);
const COLLIDER_OFFSET: FieldKind = vec2(-10000., 10000.);
const COLLIDER_ANGLE: FieldKind = number(-360., 360.);
/// Shapes of `mir.collider`, by `kind`.
const COLLIDER_SHAPES: &[(&str, &[FieldSpec])] = &[
    (
        "box",
        &[
            spec("size", vec2(0.001, 10000.)),
            defaulted("offset", COLLIDER_OFFSET),
            defaulted("angle", COLLIDER_ANGLE),
        ],
    ),
    (
        "circle",
        &[
            spec("radius", COLLIDER_SIZE),
            defaulted("offset", COLLIDER_OFFSET),
        ],
    ),
    (
        "capsule",
        &[
            spec("radius", COLLIDER_SIZE),
            spec("height", COLLIDER_SIZE),
            defaulted("offset", COLLIDER_OFFSET),
            defaulted("angle", COLLIDER_ANGLE),
        ],
    ),
    (
        "convex",
        &[spec(
            "points",
            FieldKind::List {
                item: &COLLIDER_OFFSET,
                min: 3,
                max: 16,
            },
        )],
    ),
    (
        "polyline",
        &[
            spec(
                "points",
                FieldKind::List {
                    item: &COLLIDER_OFFSET,
                    min: 2,
                    max: 256,
                },
            ),
            defaulted("closed", FieldKind::Boolean),
        ],
    ),
];
const SOUND: FieldKind = FieldKind::Entity(EntityRole::Sound);
const FRAMES: FieldKind = FieldKind::List {
    item: &FieldKind::Texture,
    min: 1,
    max: 64,
};

/// Draws the sprite with the glow material.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Glow {}
/// Turns on the film grain post-process for the scene in game views.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FilmGrain {}
/// Turns on the scanline post-process for the scene in game views.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Scanlines {}
/// Draws an untextured sprite with the disc material.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DiscMaterial {}
/// Animated water surface.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Water {
    /// Animation phase in radians. Play advances the presentation copy only.
    pub phase: f32,
}

impl NativeComponent for crate::acoustics::AudioVolume {
    const NAME: &'static str = "mir.audio_volume";
    const FIELDS: &'static [FieldSpec] = &[
        spec("size", vec2(0.001, 10000.)),
        spec("cutoff_hz", number(0., 20000.)),
        spec("playback_rate", number(0.1, 1.)),
        spec("step_distance", number(0.05, 100.)),
        spec("drying_seconds", number(0., 120.)),
        optional("step", SOUND),
        optional("wet_step", SOUND),
        optional("enter", SOUND),
        optional("exit", SOUND),
    ];
    fn references(&self, visit: &mut dyn FnMut(Uuid)) {
        [self.enter, self.exit, self.step, self.wet_step]
            .into_iter()
            .flatten()
            .for_each(visit);
    }
    fn remap(&mut self, map: &mut dyn FnMut(Uuid) -> Result<Uuid, String>) -> Result<(), String> {
        for cue in [
            &mut self.enter,
            &mut self.exit,
            &mut self.step,
            &mut self.wet_step,
        ] {
            remap_option(cue, map)?;
        }
        Ok(())
    }
}
/// Physics v2 only. Convex points must be their counterclockwise hull, a capsule's height
/// must exceed twice its radius, and polylines need a static or kinematic body; validation
/// checks those.
impl NativeComponent for crate::collider::Collider2D {
    const NAME: &'static str = "mir.collider";
    const FIELDS: &'static [FieldSpec] = &[
        spec(
            "shapes",
            FieldKind::List {
                item: &FieldKind::Tagged {
                    tag: "kind",
                    cases: COLLIDER_SHAPES,
                },
                min: 1,
                max: 8,
            },
        ),
        defaulted("sensor", FieldKind::Boolean),
        defaulted("one_way", FieldKind::Boolean),
        optional("friction", number(0., 1.)),
        optional("restitution", number(0., 1.)),
        defaulted("density", number(0.001, 10000.)),
    ];
}
impl NativeComponent for crate::effects::Dash2D {
    const NAME: &'static str = "mir.dash";
    const FIELDS: &'static [FieldSpec] = &[
        spec("speed", number(0.1, 100.)),
        spec("duration", number(0.01, 2.)),
        optional("ribbon_color", FieldKind::Color),
    ];
}
impl NativeComponent for DiscMaterial {
    const NAME: &'static str = "mir.disc_material";
}
impl NativeComponent for crate::runtime::door_sequence::DoorSequence {
    const NAME: &'static str = "mir.door_sequence";
    const FIELDS: &'static [FieldSpec] = &[
        spec("ticks", integer(1, 300)),
        spec("camera_offset", vec2(-16., 16.)),
        spec("socket", vec2(-16., 16.)),
        spec("particles", integer(0, 16)),
        spec("seed", integer(0, u32::MAX as i64)),
        optional("sound", SOUND),
    ];
    fn references(&self, visit: &mut dyn FnMut(Uuid)) {
        self.sound.into_iter().for_each(visit);
    }
    fn remap(&mut self, map: &mut dyn FnMut(Uuid) -> Result<Uuid, String>) -> Result<(), String> {
        remap_option(&mut self.sound, map)
    }
}
impl NativeComponent for FilmGrain {
    const NAME: &'static str = "mir.film_grain";
}
impl NativeComponent for Glow {
    const NAME: &'static str = "mir.glow";
}
impl NativeComponent for GoalRule {
    const NAME: &'static str = "mir.goal_rule";
    const FIELDS: &'static [FieldSpec] = &[
        spec("target", FieldKind::Entity(EntityRole::Visual)),
        optional("victory_label", FieldKind::Entity(EntityRole::Ui)),
    ];
    fn references(&self, visit: &mut dyn FnMut(Uuid)) {
        visit(self.target);
        self.victory_label.into_iter().for_each(visit);
    }
    fn remap(&mut self, map: &mut dyn FnMut(Uuid) -> Result<Uuid, String>) -> Result<(), String> {
        self.target = map(self.target)?;
        remap_option(&mut self.victory_label, map)
    }
}
impl NativeComponent for crate::Joint2D {
    const NAME: &'static str = "mir.joint";
    const FIELDS: &'static [FieldSpec] = &[
        spec(
            "kind",
            FieldKind::Choice(&["revolute", "prismatic", "fixed", "distance"]),
        ),
        spec("target", FieldKind::Entity(EntityRole::JointTarget)),
        defaulted("anchor", COLLIDER_OFFSET),
        defaulted("target_anchor", COLLIDER_OFFSET),
        defaulted("axis", COLLIDER_OFFSET),
        defaulted("distance", COLLIDER_SIZE),
        defaulted("contacts_enabled", FieldKind::Boolean),
    ];
    fn references(&self, visit: &mut dyn FnMut(Uuid)) {
        visit(self.target);
    }
    fn remap(&mut self, map: &mut dyn FnMut(Uuid) -> Result<Uuid, String>) -> Result<(), String> {
        self.target = map(self.target)?;
        Ok(())
    }
}
impl NativeComponent for crate::runtime::navigation::NpcFollow {
    const NAME: &'static str = "mir.npc_follow";
    const FIELDS: &'static [FieldSpec] = &[
        optional("companion", ENTITY),
        spec("speed", number(0.01, 8.)),
        spec("search_radius", integer(1, 16)),
    ];
    fn references(&self, visit: &mut dyn FnMut(Uuid)) {
        self.companion.into_iter().for_each(visit);
    }
    fn remap(&mut self, map: &mut dyn FnMut(Uuid) -> Result<Uuid, String>) -> Result<(), String> {
        remap_option(&mut self.companion, map)
    }
}
impl NativeComponent for crate::runtime::navigation::NpcGuard {
    const NAME: &'static str = "mir.npc_guard";
    const FIELDS: &'static [FieldSpec] = &[
        spec(
            "waypoints",
            FieldKind::List {
                item: &vec2(-32000., 32000.),
                min: 1,
                max: 16,
            },
        ),
        optional("target", ENTITY),
        spec("speed", number(0.01, 8.)),
        spec("search_radius", integer(1, 16)),
        spec("sight_radius", number(0.25, 16.)),
        spec("attack_radius", number(0.1, 16.)),
        spec("attack_interval", integer(1, 3600)),
        spec("attack_signal", integer(0, u16::MAX as i64)),
        optional("detect_signal", integer(0, u16::MAX as i64)),
        optional("lose_signal", integer(0, u16::MAX as i64)),
    ];
    fn references(&self, visit: &mut dyn FnMut(Uuid)) {
        self.target.into_iter().for_each(visit);
    }
    fn remap(&mut self, map: &mut dyn FnMut(Uuid) -> Result<Uuid, String>) -> Result<(), String> {
        remap_option(&mut self.target, map)
    }
}
impl NativeComponent for crate::fields::PhysicsField2D {
    const NAME: &'static str = "mir.physics_field";
    const FIELDS: &'static [FieldSpec] = &[
        spec("size", vec2(0.001, 10000.)),
        spec("buoyancy", number(0., 1000.)),
        spec("drag", number(0., 100.)),
        defaulted("water_jump_speed", number(0., 1000.)),
        spec("echo", number(0., 1.)),
    ];
}
impl NativeComponent for PlayerController2D {
    const NAME: &'static str = "mir.player_controller";
    /// The legacy `platformer/goal` and `platformer/victory_label` are left out; new
    /// projects use `mir.goal_rule`. `platformer/fall_limit` must also lie below the spawn
    /// position. Physics v2 accepts custom tuning on dynamic bodies.
    const FIELDS: &'static [FieldSpec] = &[
        spec("speed", number(0., 1000.)),
        optional("pad_slot", integer(0, crate::input::PAD_SLOTS as i64 - 1)),
        optional("platformer", FieldKind::Group),
        spec("platformer/jump_speed", number(0.01, 1000.)),
        spec("platformer/fall_limit", number(f32::MIN, f32::MAX)),
        optional("platformer/animation", FieldKind::Group),
        spec("platformer/animation/idle", FRAMES),
        spec("platformer/animation/run", FRAMES),
        spec("platformer/animation/jump", FRAMES),
        spec("platformer/animation/dash", FRAMES),
        defaulted(
            "platformer/animation/push",
            FieldKind::List {
                item: &FieldKind::Texture,
                min: 0,
                max: 64,
            },
        ),
        spec("platformer/animation/idle_seconds", number(0.01, 60.)),
        spec("platformer/animation/stride_length", number(0.01, 100.)),
        defaulted("platformer/animation/trail_anchor", vec2(-0.5, 0.5)),
        defaulted("platformer/animation/follow_to_landing", FieldKind::Boolean),
        defaulted("tuning", FieldKind::Group),
        defaulted("tuning/max_slope_degrees", number(0., 90.)),
        defaulted("tuning/slide_slope_degrees", number(0., 90.)),
        defaulted("tuning/step_height", number(0., 10000.)),
        defaulted("tuning/step_width", number(0.001, 10000.)),
        defaulted("tuning/snap_distance", number(0., 10000.)),
        defaulted("tuning/coyote_time", number(0., 1.)),
        defaulted("tuning/jump_buffer", number(0., 1.)),
        defaulted("tuning/jump_release_factor", number(0., 1.)),
    ];
    fn references(&self, visit: &mut dyn FnMut(Uuid)) {
        if let Some(motion) = &self.platformer {
            [motion.legacy_goal, motion.legacy_victory_label]
                .into_iter()
                .flatten()
                .for_each(visit);
        }
    }
    fn remap(&mut self, map: &mut dyn FnMut(Uuid) -> Result<Uuid, String>) -> Result<(), String> {
        if let Some(motion) = &mut self.platformer {
            remap_option(&mut motion.legacy_goal, map)?;
            remap_option(&mut motion.legacy_victory_label, map)?;
        }
        Ok(())
    }
}
impl NativeComponent for PressurePlate {
    const NAME: &'static str = "mir.pressure_plate";
    const FIELDS: &'static [FieldSpec] = &[
        optional("actor", ENTITY),
        optional("door", ENTITY),
        defaulted("latch", FieldKind::Boolean),
    ];
    fn references(&self, visit: &mut dyn FnMut(Uuid)) {
        [self.actor, self.door]
            .into_iter()
            .flatten()
            .for_each(visit);
    }
    fn remap(&mut self, map: &mut dyn FnMut(Uuid) -> Result<Uuid, String>) -> Result<(), String> {
        remap_option(&mut self.actor, map)?;
        remap_option(&mut self.door, map)
    }
}
impl NativeComponent for Scanlines {
    const NAME: &'static str = "mir.scanlines";
}
impl NativeComponent for Water {
    const NAME: &'static str = "mir.water";
    const FIELDS: &'static [FieldSpec] = &[spec("phase", number(f32::MIN, f32::MAX))];
}

/// A registered standard component.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Registration {
    /// Key in the entity's `components` map.
    pub name: &'static str,
    /// Top-level field that holds the component in schema version 1 and in
    /// [`Entity::flat_document`].
    pub field: &'static str,
    /// The component's [`NativeComponent::FIELDS`].
    pub fields: &'static [FieldSpec],
}

impl Registration {
    /// JSON pointer of `spec` in [`Entity::flat_document`]. Water keeps its phase as the
    /// bare number it was in schema version 1.
    pub fn flat_pointer(&self, spec: &FieldSpec) -> String {
        if self.name == Water::NAME {
            format!("/{}", self.field)
        } else {
            format!("/{}/{}", self.field, spec.pointer)
        }
    }

    /// The value an editor attaches when it adds this component, or `None` when the
    /// component needs a choice first, such as a goal rule's target.
    pub fn attach_value(&self) -> Option<Value> {
        fn json<T: Default + Serialize>() -> Option<Value> {
            serde_json::to_value(T::default()).ok()
        }
        match self.name {
            "mir.audio_volume" => json::<crate::acoustics::AudioVolume>(),
            "mir.collider" => json::<crate::collider::Collider2D>(),
            "mir.dash" => json::<crate::effects::Dash2D>(),
            "mir.physics_field" => json::<crate::fields::PhysicsField2D>(),
            "mir.player_controller" => json::<PlayerController2D>(),
            "mir.pressure_plate" => json::<PressurePlate>(),
            "mir.water" => json::<Water>(),
            "mir.disc_material" | "mir.film_grain" | "mir.glow" | "mir.scanlines" => {
                Some(Value::Object(Map::new()))
            }
            _ => None,
        }
    }

    /// Fits a component to an entity in isolation. For grouped entities use
    /// [`Self::attach_value_in`] so the collider includes inherited scale.
    pub fn attach_value_for(&self, entity: &Entity) -> Option<Value> {
        if self.name == crate::collider::Collider2D::NAME {
            let size = entity.visual.as_ref().map_or([1.; 2], |visual| {
                [
                    visual.size[0] * entity.transform.scale[0],
                    visual.size[1] * entity.transform.scale[1],
                ]
            });
            return serde_json::to_value(crate::collider::Collider2D::boxed(size)).ok();
        }
        self.attach_value()
    }

    /// Fits a component to an entity in its editing scene, including any parent groups.
    pub fn attach_value_in(&self, entity: &Entity, scene: &crate::Scene) -> Option<Value> {
        if self.name == crate::collider::Collider2D::NAME {
            let size = entity.collider_fit_size(scene);
            return serde_json::to_value(crate::collider::Collider2D::boxed(size)).ok();
        }
        self.attach_value()
    }

    /// JSON Schema of the component value in the file layout, for tools such as MCP.
    pub fn json_schema(&self) -> Value {
        fields_schema(self.fields)
    }
}

/// JSON Schema of an object holding `fields`.
fn fields_schema(fields: &[FieldSpec]) -> Value {
    let mut root = object_schema();
    for spec in fields {
        let mut node = &mut root;
        let mut keys = spec.pointer.split('/').peekable();
        while let Some(key) = keys.next() {
            if keys.peek().is_none() {
                let mut leaf = match spec.kind {
                    FieldKind::Group => object_schema(),
                    kind => kind_schema(kind),
                };
                if spec.nullable {
                    nullable(&mut leaf);
                }
                if !spec.optional {
                    node["required"].as_array_mut().unwrap().push(key.into());
                }
                node["properties"][key] = leaf;
            } else {
                node = &mut node["properties"][key];
            }
        }
    }
    root
}

fn object_schema() -> Value {
    serde_json::json!({"type": "object", "properties": {}, "required": []})
}

fn nullable(schema: &mut Value) {
    let kind = schema["type"].take();
    schema["type"] = serde_json::json!([kind, "null"]);
}

fn kind_schema(kind: FieldKind) -> Value {
    use serde_json::json;
    let bounded = |min: f64, max: f64| {
        let mut schema = json!({"type": "number"});
        if min > f64::from(f32::MIN) {
            schema["minimum"] = json!(min);
        }
        if max < f64::from(f32::MAX) {
            schema["maximum"] = json!(max);
        }
        schema
    };
    match kind {
        FieldKind::Group => object_schema(),
        FieldKind::Number { min, max } => bounded(min.into(), max.into()),
        FieldKind::Integer { min, max } => {
            json!({"type": "integer", "minimum": min, "maximum": max})
        }
        FieldKind::Boolean => json!({"type": "boolean"}),
        FieldKind::Vec2 { min, max } => {
            json!({"type": "array", "items": bounded(min.into(), max.into()), "minItems": 2, "maxItems": 2})
        }
        FieldKind::Color => {
            json!({"type": "array", "items": {"type": "number", "minimum": 0, "maximum": 1}, "minItems": 4, "maxItems": 4})
        }
        FieldKind::Entity(_) | FieldKind::Texture => json!({"type": "string", "format": "uuid"}),
        FieldKind::Choice(choices) => json!({"type": "string", "enum": choices}),
        FieldKind::Tagged { tag, cases } => {
            let variants: Vec<Value> = cases
                .iter()
                .map(|(name, fields)| {
                    let mut schema = fields_schema(fields);
                    schema["properties"][tag] = json!({"const": name});
                    schema["required"].as_array_mut().unwrap().insert(0, json!(tag));
                    schema["additionalProperties"] = json!(false);
                    schema
                })
                .collect();
            json!({"type": "object", "oneOf": variants})
        }
        FieldKind::List { item, min, max } => {
            json!({"type": "array", "items": kind_schema(*item), "minItems": min, "maxItems": max})
        }
    }
}

/// Standard components sorted by name.
pub const REGISTRY: [Registration; 16] = {
    const fn r<T: NativeComponent>(field: &'static str) -> Registration {
        Registration {
            name: T::NAME,
            field,
            fields: T::FIELDS,
        }
    }
    use crate::runtime::navigation::{NpcFollow, NpcGuard};
    [
        r::<crate::acoustics::AudioVolume>("audio_volume"),
        r::<crate::collider::Collider2D>("collider"),
        r::<crate::effects::Dash2D>("dash"),
        r::<DiscMaterial>("disc_material"),
        r::<crate::runtime::door_sequence::DoorSequence>("door_sequence"),
        r::<FilmGrain>("film_grain"),
        r::<Glow>("glow"),
        r::<GoalRule>("goal_rule"),
        r::<crate::Joint2D>("joint"),
        r::<NpcFollow>("npc_follow"),
        r::<NpcGuard>("npc_guard"),
        r::<crate::fields::PhysicsField2D>("physics_field"),
        r::<PlayerController2D>("player_controller"),
        r::<PressurePlate>("pressure_plate"),
        r::<Scanlines>("scanlines"),
        r::<Water>("water"),
    ]
};

/// Returns the registered standard component called `name`.
pub fn find(name: &str) -> Option<Registration> {
    REGISTRY.iter().copied().find(|r| r.name == name)
}

/// Calls `visit` for every entity that a standard component of `entity` refers to.
pub fn references(entity: &Entity, visit: &mut dyn FnMut(Uuid)) {
    let Entity {
        audio_volume,
        door_sequence,
        goal_rule,
        joint,
        npc_follow,
        npc_guard,
        player_controller,
        pressure_plate,
        ..
    } = entity;
    audio_volume.iter().for_each(|c| c.references(visit));
    door_sequence.iter().for_each(|c| c.references(visit));
    goal_rule.iter().for_each(|c| c.references(visit));
    joint.iter().for_each(|c| c.references(visit));
    npc_follow.iter().for_each(|c| c.references(visit));
    npc_guard.iter().for_each(|c| c.references(visit));
    player_controller.iter().for_each(|c| c.references(visit));
    pressure_plate.iter().for_each(|c| c.references(visit));
}

/// Replaces every entity reference held by a standard component of `entity`.
pub fn remap(
    entity: &mut Entity,
    map: &mut dyn FnMut(Uuid) -> Result<Uuid, String>,
) -> Result<(), String> {
    let Entity {
        audio_volume,
        door_sequence,
        goal_rule,
        joint,
        npc_follow,
        npc_guard,
        player_controller,
        pressure_plate,
        ..
    } = entity;
    if let Some(c) = audio_volume {
        c.remap(map)?;
    }
    if let Some(c) = door_sequence {
        c.remap(map)?;
    }
    if let Some(c) = goal_rule {
        c.remap(map)?;
    }
    if let Some(c) = joint {
        c.remap(map)?;
    }
    if let Some(c) = npc_follow {
        c.remap(map)?;
    }
    if let Some(c) = npc_guard {
        c.remap(map)?;
    }
    if let Some(c) = player_controller {
        c.remap(map)?;
    }
    if let Some(c) = pressure_plate {
        c.remap(map)?;
    }
    Ok(())
}

fn take<T: NativeComponent>(
    components: &mut crate::scene::ComponentValues,
) -> Result<Option<T>, String> {
    components
        .remove(T::NAME)
        .map(|fields| {
            serde_json::from_value(Value::Object(fields.into_iter().collect()))
                .map_err(|e| format!("{}: {e}", T::NAME))
        })
        .transpose()
}

/// Moves the standard components read into `entity.components` to their typed fields.
pub(crate) fn extract(entity: &mut Entity) -> Result<(), String> {
    let components = &mut entity.components;
    entity.audio_volume = take(components)?;
    entity.collider = take(components)?;
    entity.dash = take(components)?;
    entity.disc_material = take::<DiscMaterial>(components)?.is_some();
    entity.door_sequence = take(components)?;
    entity.film_grain = take::<FilmGrain>(components)?.is_some();
    entity.glow = take::<Glow>(components)?.is_some();
    entity.goal_rule = take(components)?;
    entity.joint = take(components)?;
    entity.npc_follow = take(components)?;
    entity.npc_guard = take(components)?;
    entity.physics_field = take(components)?;
    entity.player_controller = take(components)?;
    entity.pressure_plate = take(components)?;
    entity.scanlines = take::<Scanlines>(components)?.is_some();
    entity.water = take::<Water>(components)?.map(|w| w.phase);
    if let Some(name) = components.keys().find(|name| name.starts_with(PREFIX)) {
        return Err(format!("Unknown standard component: {name}"));
    }
    Ok(())
}

/// Serializes the custom components of an entity merged with its standard components, in
/// key order.
pub(crate) struct FileComponents<'a>(pub(crate) &'a Entity);

impl Serialize for FileComponents<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let e = self.0;
        let mut map = serializer.serialize_map(None)?;
        let (before, after): (Vec<_>, Vec<_>) = e
            .components
            .iter()
            .partition(|(name, _)| name.as_str() < PREFIX);
        for (name, fields) in before {
            map.serialize_entry(name, fields)?;
        }
        macro_rules! entry {
            ($name:literal, $value:expr) => {
                if let Some(value) = $value {
                    map.serialize_entry($name, &value)?;
                }
            };
        }
        entry!("mir.audio_volume", e.audio_volume.as_ref());
        entry!("mir.collider", e.collider.as_ref());
        entry!("mir.dash", e.dash.as_ref());
        entry!(
            "mir.disc_material",
            e.disc_material.then_some(DiscMaterial {})
        );
        entry!("mir.door_sequence", e.door_sequence.as_ref());
        entry!("mir.film_grain", e.film_grain.then_some(FilmGrain {}));
        entry!("mir.glow", e.glow.then_some(Glow {}));
        entry!("mir.goal_rule", e.goal_rule.as_ref());
        entry!("mir.joint", e.joint.as_ref());
        entry!("mir.npc_follow", e.npc_follow.as_ref());
        entry!("mir.npc_guard", e.npc_guard.as_ref());
        entry!("mir.physics_field", e.physics_field.as_ref());
        entry!("mir.player_controller", e.player_controller.as_ref());
        entry!("mir.pressure_plate", e.pressure_plate.as_ref());
        entry!("mir.scanlines", e.scanlines.then_some(Scanlines {}));
        entry!("mir.water", e.water.map(|phase| Water { phase }));
        for (name, fields) in after {
            map.serialize_entry(name, fields)?;
        }
        map.end()
    }
}

/// Moves the standard components of a schema version 1 entity from its top-level fields
/// to its `components` map. Values are kept as they are; `false` markers and `null`
/// values are dropped, as schema version 1 omitted them.
pub(crate) fn entity_v1_to_v2(entity: &mut Map<String, Value>) -> Result<(), String> {
    let mut moved = Vec::new();
    for registration in REGISTRY {
        let Some(value) = entity.remove(registration.field) else {
            continue;
        };
        let value = match (registration.field, value) {
            (_, Value::Null) | (_, Value::Bool(false)) => continue,
            ("glow" | "film_grain" | "scanlines" | "disc_material", Value::Bool(true)) => {
                Value::Object(Map::new())
            }
            ("water", phase @ Value::Number(_)) => serde_json::json!({ "phase": phase }),
            (field, value @ Value::Object(_))
                if !matches!(
                    field,
                    "glow" | "film_grain" | "scanlines" | "disc_material" | "water"
                ) =>
            {
                value
            }
            (field, _) => return Err(format!("Entity field {field} has an invalid value")),
        };
        moved.push((registration.name, value));
    }
    if moved.is_empty() {
        return Ok(());
    }
    let components = entity
        .entry("components")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or("Entity components must be an object")?;
    for (name, value) in moved {
        if components.insert(name.into(), value).is_some() {
            return Err(format!("Entity has {name} twice"));
        }
    }
    Ok(())
}

/// Runs `f` with projects and entities serializing in the schema version 1 layout: the
/// layout of the game ID and checkpoint state hash, and of files that builds before schema
/// version 2 read. The project's `schema_version` serializes as 1.
pub fn schema_v1_layout<R>(f: impl FnOnce() -> R) -> R {
    crate::scene::fingerprint_layout(f)
}

impl Entity {
    /// Size of the implicit physics v2 box in the body's local axes, in world units.
    /// An explicitly authored shape ignores scale, so apply it once when fitting.
    pub fn collider_fit_size(&self, scene: &crate::Scene) -> [f32; 2] {
        let Some(visual) = &self.visual else {
            return [1.; 2];
        };
        let mut matrix = self.transform.matrix();
        let mut parent = self.parent;
        // Only visit the ancestry of the selected entity. Bound the walk like WorldTransforms.
        for _ in 0..128 {
            let Some(id) = parent else { break };
            let Some(group) = scene.entities.iter().find(|e| e.id == id) else {
                break;
            };
            matrix = group.transform.matrix() * matrix;
            parent = group.parent;
        }
        [
            visual.size[0] * matrix.x_axis.truncate().length(),
            visual.size[1] * matrix.y_axis.truncate().length(),
        ]
    }

    /// Returns the entity as JSON with each standard component as a top-level field named
    /// by [`Registration::field`], the layout of schema version 1. Editors that address
    /// properties by JSON pointer use it with [`Entity::from_flat_document`].
    pub fn flat_document(&self) -> Value {
        crate::scene::fingerprint_layout(|| serde_json::to_value(self))
            .expect("entities serialize to JSON")
    }

    /// Reads an entity from the layout of [`Entity::flat_document`].
    pub fn from_flat_document(mut document: Value) -> Result<Self, String> {
        entity_v1_to_v2(
            document
                .as_object_mut()
                .ok_or("An entity must be a JSON object")?,
        )?;
        serde_json::from_value(document).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_is_sorted_and_matches_the_trait_names() {
        assert!(REGISTRY.windows(2).all(|w| w[0].name < w[1].name));
        for r in REGISTRY {
            assert_eq!(r.name, format!("{PREFIX}{}", r.field));
        }
        let names = [
            crate::acoustics::AudioVolume::NAME,
            crate::collider::Collider2D::NAME,
            crate::effects::Dash2D::NAME,
            DiscMaterial::NAME,
            crate::runtime::door_sequence::DoorSequence::NAME,
            FilmGrain::NAME,
            Glow::NAME,
            GoalRule::NAME,
            crate::Joint2D::NAME,
            crate::runtime::navigation::NpcFollow::NAME,
            crate::runtime::navigation::NpcGuard::NAME,
            crate::fields::PhysicsField2D::NAME,
            PlayerController2D::NAME,
            PressurePlate::NAME,
            Scanlines::NAME,
            Water::NAME,
        ];
        assert_eq!(names, REGISTRY.map(|r| r.name));
    }

    fn out_of_range(kind: FieldKind, current: &Value) -> Vec<Value> {
        let outside = |min: f32, max: f32| {
            let mut values = Vec::new();
            if max < f32::MAX {
                values.push(f64::from(max) + f64::from(max).abs() * 0.01 + 0.001);
            }
            if min > f32::MIN {
                values.push(f64::from(min) - f64::from(min).abs() * 0.01 - 0.001);
            }
            values
        };
        match kind {
            FieldKind::Number { min, max } => {
                outside(min, max).into_iter().map(Value::from).collect()
            }
            FieldKind::Integer { min, max } => vec![(max + 1).into(), (min - 1).into()],
            FieldKind::Vec2 { min, max } => outside(min, max)
                .into_iter()
                .map(|v| serde_json::json!([v, current[1]]))
                .collect(),
            FieldKind::Color => vec![serde_json::json!([1.5, 0, 0, 1])],
            FieldKind::Choice(_) => vec![serde_json::json!("unknown")],
            _ => Vec::new(),
        }
    }

    fn keys(value: &Value, prefix: &str, out: &mut Vec<String>) {
        for (key, child) in value.as_object().into_iter().flatten() {
            let path = format!("{prefix}{key}");
            out.push(path.clone());
            if child.is_object() {
                keys(child, &format!("{path}/"), out);
            }
        }
    }

    /// Edits that each put one value under `pointer` out of its bounds: numbers, vectors
    /// and colors past their limits, lists one entry short or long, and each entry of a
    /// list and each field of a tagged object, which also gets an unknown tag.
    fn out_of_range_edits(
        kind: FieldKind,
        pointer: &str,
        current: &Value,
        out: &mut Vec<(String, Value)>,
    ) {
        match kind {
            FieldKind::List { item, min, max } => {
                let items = current.as_array().unwrap();
                let resized = |len: usize| {
                    Value::Array(items.iter().cycle().take(len).cloned().collect())
                };
                if min > 0 {
                    out.push((pointer.into(), resized(usize::from(min) - 1)));
                }
                out.push((pointer.into(), resized(usize::from(max) + 1)));
                for (index, entry) in items.iter().enumerate() {
                    out_of_range_edits(*item, &format!("{pointer}/{index}"), entry, out);
                }
            }
            FieldKind::Tagged { tag, cases } => {
                let name = current[tag].as_str().unwrap();
                let (_, fields) = cases.iter().find(|(case, _)| *case == name).unwrap();
                for key in current.as_object().unwrap().keys() {
                    assert!(
                        key == tag || fields.iter().any(|spec| spec.pointer == key),
                        "{pointer}/{key} has no field spec"
                    );
                }
                out.push((format!("{pointer}/{tag}"), Value::from("unknown")));
                for spec in *fields {
                    let field = current.get(spec.pointer).filter(|v| !v.is_null());
                    assert!(spec.optional || field.is_some(), "{pointer}/{} is required", spec.pointer);
                    if let Some(field) = field {
                        if spec.optional && !spec.nullable {
                            out.push((format!("{pointer}/{}", spec.pointer), Value::Null));
                        }
                        out_of_range_edits(spec.kind, &format!("{pointer}/{}", spec.pointer), field, out);
                    }
                }
            }
            kind => out.extend(
                out_of_range(kind, current)
                    .into_iter()
                    .map(|bad| (pointer.to_owned(), bad)),
            ),
        }
    }

    /// The schema version 2 fixture as a physics v2 project with a `mir.collider` of every
    /// shape kind on a static body: the fixture is a physics v1 project, and v1 refuses
    /// `mir.collider`.
    fn physics_v2_document(text: &str) -> Value {
        let mut document: Value = serde_json::from_str(text).unwrap();
        document["settings"]["physics"] = serde_json::json!({"version": "v2"});
        let entities = document["scene"]["entities"].as_array_mut().unwrap();
        let runner = entities
            .iter_mut()
            .find(|e| e["components"]["mir.player_controller"].is_object())
            .unwrap();
        runner["components"]["mir.player_controller"]["tuning"] = serde_json::json!({
            "max_slope_degrees": 50, "slide_slope_degrees": 35,
            "step_height": 0.25, "step_width": 0.3, "snap_distance": 0.1,
            "coyote_time": 0.08, "jump_buffer": 0.12, "jump_release_factor": 0.5
        });
        let ledge = entities
            .iter_mut()
            .find(|e| e["body"]["kind"] == "static")
            .unwrap();
        ledge["components"]["mir.collider"] = serde_json::json!({
            "shapes": [
                {"kind": "box", "size": [1.5, 0.5], "offset": [0.25, -0.1], "angle": 10},
                {"kind": "circle", "radius": 0.4, "offset": [-0.5, 0.2]},
                {"kind": "capsule", "radius": 0.2, "height": 1, "offset": [0.5, 0.3], "angle": -30},
                {"kind": "convex", "points": [[-0.3, 0], [0.3, 0], [0.4, 0.4], [0, 0.6]]},
                {"kind": "polyline", "points": [[-1, -0.25], [0, -0.3], [1, -0.25]], "closed": true}
            ],
            "sensor": false,
            "one_way": true,
            "friction": 0.4,
            "restitution": 0.2,
            "density": 2
        });
        let mut pendulum = Entity::sprite("Pendulum", [0.; 3], [1.; 3], [1.; 4]);
        pendulum.body = Some(crate::Body::default());
        pendulum.joint = Some(crate::Joint2D {
            kind: crate::JointKind::Prismatic,
            target: serde_json::from_value(ledge["id"].clone()).unwrap(),
            anchor: [0., 0.5],
            target_anchor: [0.5, 0.],
            axis: [0., 1.],
            distance: 2.,
            contacts_enabled: true,
        });
        entities.push(serde_json::to_value(pendulum).unwrap());
        document
    }

    #[test]
    fn field_specs_cover_the_fixture_and_match_the_validation_bounds() {
        let text = include_str!("../tests/fixtures/schema-v2.json");
        let rejects = |document: Value| {
            serde_json::from_value::<crate::Project>(document)
                .map_err(|e| e.to_string())
                .and_then(|project| project.validate())
                .is_err()
        };
        let legacy = ["platformer/goal", "platformer/victory_label"];
        let mut seen = std::collections::BTreeSet::new();
        let mut shape_kinds = std::collections::BTreeSet::new();
        for document in [serde_json::from_str::<Value>(text).unwrap(), physics_v2_document(text)] {
            serde_json::from_value::<crate::Project>(document.clone())
                .unwrap()
                .validate()
                .unwrap();
            let entities = document["scene"]["entities"].as_array().unwrap();
            for (index, entity) in entities.iter().enumerate() {
                for (name, value) in entity["components"].as_object().into_iter().flatten() {
                    let Some(registration) = find(name) else {
                        continue;
                    };
                    seen.insert(registration.name);
                    let mut present = Vec::new();
                    keys(value, "", &mut present);
                    for key in &present {
                        assert!(
                            registration.fields.iter().any(|s| s.pointer == key)
                                || legacy.contains(&key.as_str()),
                            "{name}/{key} has no field spec"
                        );
                    }
                    for shape in value["shapes"].as_array().into_iter().flatten() {
                        shape_kinds.insert(shape["kind"].as_str().unwrap().to_owned());
                    }
                    for spec in registration.fields {
                        let pointer = format!("/{}", spec.pointer);
                        let parent = spec.pointer.rsplit_once('/').map(|(p, _)| format!("/{p}"));
                        let parent_present =
                            parent.is_none_or(|p| value.pointer(&p).is_some_and(|v| !v.is_null()));
                        let field = value.pointer(&pointer).filter(|v| !v.is_null());
                        assert!(
                            spec.optional || !parent_present || field.is_some(),
                            "{name}/{} is required",
                            spec.pointer
                        );
                        let Some(field) = field else {
                            continue;
                        };
                        if spec.optional {
                            let mut edited = document.clone();
                            *edited["scene"]["entities"][index]["components"][name.as_str()]
                                .pointer_mut(&pointer)
                                .unwrap() = Value::Null;
                            assert_eq!(
                                serde_json::from_value::<crate::Project>(edited).is_ok(),
                                spec.nullable,
                                "{name}{pointer} nullability"
                            );
                        }
                        let mut edits = Vec::new();
                        out_of_range_edits(spec.kind, &pointer, field, &mut edits);
                        for (at, bad) in edits {
                            let mut edited = document.clone();
                            *edited["scene"]["entities"][index]["components"][name.as_str()]
                                .pointer_mut(&at)
                                .unwrap() = bad.clone();
                            assert!(rejects(edited), "{name}{at} accepts {bad}");
                        }
                    }
                }
            }
        }
        assert_eq!(seen.len(), REGISTRY.len(), "{seen:?}");
        let cases = COLLIDER_SHAPES.iter().map(|(kind, _)| kind.to_string()).collect();
        assert_eq!(shape_kinds, cases);
    }

    #[test]
    fn attach_values_parse_and_schemas_nest_groups() {
        for registration in REGISTRY {
            if let Some(value) = registration.attach_value() {
                let mut entity =
                    serde_json::to_value(Entity::sprite("A", [0.; 3], [1.; 3], [1.; 4])).unwrap();
                entity["components"][registration.name] = value;
                serde_json::from_value::<Entity>(entity).unwrap();
            }
            assert_eq!(registration.json_schema()["type"], "object");
        }
        let player = find("mir.player_controller").unwrap().json_schema();
        assert_eq!(player["required"], serde_json::json!(["speed"]));
        let tuning = &player["properties"]["tuning"];
        assert_eq!(tuning["type"], "object");
        assert_eq!(tuning["required"], serde_json::json!([]));
        assert_eq!(tuning["properties"]["jump_buffer"]["type"], "number");
        assert_eq!(
            player["properties"]["platformer"]["type"],
            serde_json::json!(["object", "null"])
        );
        assert_eq!(
            player["properties"]["platformer"]["properties"]["jump_speed"]["minimum"].as_f64(),
            Some(0.01f32.into())
        );
        assert!(
            player["properties"]["platformer"]["properties"]["fall_limit"]
                .get("minimum")
                .is_none()
        );
        assert!(find("mir.goal_rule").unwrap().attach_value().is_none());
        let joint = find("mir.joint").unwrap();
        assert!(joint.attach_value().is_none());
        assert_eq!(
            joint.json_schema()["required"],
            serde_json::json!(["kind", "target"])
        );
        // A collider attaches as one box of the entity's visual size times its scale.
        let collider = find("mir.collider").unwrap();
        let schema = collider.json_schema();
        assert_eq!(schema["required"], serde_json::json!(["shapes"]));
        assert_eq!(schema["properties"]["one_way"]["type"], "boolean");
        assert_eq!(
            schema["properties"]["friction"]["type"],
            serde_json::json!(["number", "null"])
        );
        let mut entity = Entity::sprite("Crate", [0.; 3], [2., 0.5, 1.], [1.; 4]);
        entity.transform.scale = [1.5, 2., 1.];
        assert_eq!(
            collider.attach_value_for(&entity),
            Some(serde_json::json!({"shapes": [{"kind": "box", "size": [3.0, 1.0]}]}))
        );
        let shapes = &schema["properties"]["shapes"];
        assert_eq!(shapes["maxItems"], 8);
        let variants = shapes["items"]["oneOf"].as_array().unwrap();
        assert_eq!(variants.len(), 5);
        assert_eq!(variants[1]["properties"]["kind"]["const"], "circle");
        assert_eq!(variants[1]["required"], serde_json::json!(["kind", "radius"]));
        assert_eq!(variants[4]["properties"]["points"]["maxItems"], 256);
        assert_eq!(
            kind_schema(FieldKind::Choice(&["velocity", "none"])),
            serde_json::json!({"type": "string", "enum": ["velocity", "none"]})
        );
        let water = find("mir.water").unwrap();
        assert_eq!(water.flat_pointer(&water.fields[0]), "/water");
    }
}
