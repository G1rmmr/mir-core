//! Fixed-tick scheduling of compiled Rust callbacks.
use super::*;
use crate::script_vm::{
    Frame, Lifecycle, Program, ResetImage, SceneSlot, ScriptOverrides, ScriptScene, VmEngine,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::rc::Rc;

pub(super) struct ScriptLoader {
    limits: ScriptLimits,
    engine: std::cell::OnceCell<VmEngine>,
    programs: BTreeMap<String, Result<Program, String>>,
    /// Reset images of the modules on spawnable prefabs, by path.
    images: BTreeMap<String, Result<Rc<ResetImage>, String>>,
    /// Reset images of the modules on authored entities and systems, by path; `None` when
    /// the module cannot be reset (see [`crate::script_vm::rewindable_module`]).
    scene_images: BTreeMap<String, Option<Rc<ResetImage>>>,
    component_defaults: std::cell::OnceCell<Rc<ComponentValues>>,
    component_definitions: std::cell::OnceCell<Rc<BTreeMap<String, ComponentDefinition>>>,
    user_schema: std::cell::OnceCell<Rc<events::UserSchema>>,
    device_reads: std::cell::OnceCell<DeviceReads>,
}

/// Which raw device samples any compiled module of the project can observe.
///
/// A module observes them only through the `mir_v2` device imports; bound sources reach
/// the game as actions and analog values. The check searches the decoded modules for the
/// import names, so a name that also appears in a data segment errs toward observing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct DeviceReads {
    pub any: bool,
    pub text: bool,
}

impl DeviceReads {
    fn of(project: &Project) -> Self {
        let mut reads = Self::default();
        for encoded in project.rust_modules.values() {
            let Ok(bytes) = STANDARD.decode(encoded) else {
                continue;
            };
            let has = |name: &str| bytes.windows(name.len()).any(|w| w == name.as_bytes());
            reads.any |= crate::script_vm::input::DEVICE_IMPORTS.iter().any(|name| has(name));
            reads.text |= has("input_text");
        }
        reads
    }
}

impl ScriptLoader {
    pub fn new(limits: &ScriptLimits) -> Self {
        Self {
            limits: *limits,
            engine: Default::default(),
            programs: BTreeMap::new(),
            images: BTreeMap::new(),
            scene_images: BTreeMap::new(),
            component_defaults: Default::default(),
            component_definitions: Default::default(),
            user_schema: Default::default(),
            device_reads: Default::default(),
        }
    }

    /// Device samples the project's scripts can read, computed once per loader.
    pub fn device_reads(&self, project: &Project) -> DeviceReads {
        *self.device_reads.get_or_init(|| DeviceReads::of(project))
    }

    fn engine(&self) -> &VmEngine {
        self.engine.get_or_init(|| VmEngine::new(&self.limits))
    }

    /// Declared user events, shared by the tick's event buffer and the scripts that use them.
    pub fn user_schema(&self, project: &Project) -> Rc<events::UserSchema> {
        self.user_schema
            .get_or_init(|| Rc::new(events::UserSchema::new(project)))
            .clone()
    }

    /// The project's component schema, shared by every script that needs it.
    pub fn component_definitions(
        &self,
        project: &Project,
    ) -> Rc<BTreeMap<String, ComponentDefinition>> {
        self.component_definitions
            .get_or_init(|| Rc::new(project.components.clone()))
            .clone()
    }

    fn decode(encoded: &str) -> Result<Vec<u8>, String> {
        Ok(STANDARD
            .decode(encoded)
            .map_err(|_| "Invalid encoded Rust module")?)
    }

    fn compile(engine: &VmEngine, encoded: &str) -> Result<Program, String> {
        engine.compile(&Self::decode(encoded)?)
    }

    /// Checks one module for its roles. `spawn` marks a module on a spawnable prefab, whose
    /// state must be resettable (checked on native builds; packaged games were checked when
    /// they were built).
    pub fn validate(
        &self,
        encoded: &str,
        entity: bool,
        system: bool,
        spawn: bool,
    ) -> Result<(), String> {
        #[cfg(not(target_arch = "wasm32"))]
        if spawn {
            crate::script_vm::resettable_module(&Self::decode(encoded)?)?;
        }
        #[cfg(target_arch = "wasm32")]
        let _ = spawn;
        let vm = Self::compile(self.engine(), encoded)?.instantiate()?;
        if entity
            && system
            && !vm.has_callback(Callback::Entity)
            && !vm.has_callback(Callback::System)
            && !vm.has_any_lifecycle()
        {
            return Err(format!(
                "Missing Rust callbacks: {ENTITY_CALLBACK}, {SYSTEM_CALLBACK} or a lifecycle callback ({LIFECYCLE_CALLBACKS})"
            ));
        }
        if entity {
            require_rust_callback(&vm, Callback::Entity)?;
        }
        if system {
            require_rust_callback(&vm, Callback::System)?;
        }
        Ok(())
    }

    pub fn load(
        &mut self,
        project: &Project,
        path: &str,
        callback: Callback,
    ) -> Result<ScriptVm, String> {
        let engine = self.engine.get_or_init(|| VmEngine::new(&self.limits));
        let compiled = self.programs.entry(path.to_owned()).or_insert_with(|| {
            let encoded = project
                .rust_modules
                .get(path)
                .ok_or("Missing compiled Rust module")?;
            Self::compile(engine, encoded)
        });
        let mut vm = compiled.as_ref().map_err(Clone::clone)?.instantiate()?;
        require_rust_callback(&vm, callback)?;
        if matches!(callback, Callback::System) && vm.inputs().component_writes {
            vm.frame_mut().component_defaults = self
                .component_defaults
                .get_or_init(|| {
                    Rc::new(
                        project
                            .components
                            .iter()
                            .map(|(name, definition)| {
                                let values = definition
                                    .fields
                                    .iter()
                                    .map(|(field, spec)| (field.clone(), spec.default.clone()))
                                    .collect();
                                (name.clone(), values)
                            })
                            .collect(),
                    )
                })
                .clone();
            vm.frame_mut().component_definitions = self.component_definitions(project);
        }
        if vm.inputs().user_out || vm.inputs().user_in {
            vm.frame_mut().user_schema = self.user_schema(project);
        }
        Ok(vm)
    }

    /// Loads an entity script for a spawn row: an instance that [`ScriptVm::reset`] returns
    /// to its fresh state. Every instance of a path shares one reset image, captured from
    /// the first.
    pub fn load_spawnable(&mut self, project: &Project, path: &str) -> Result<ScriptVm, String> {
        let mut vm = self.load(project, path, Callback::Entity)?;
        if !self.images.contains_key(path) {
            let image =
                Self::check_resettable(project, path).map(|()| Rc::new(vm.capture_reset_image()));
            self.images.insert(path.to_owned(), image);
        }
        let image = self.images[path].as_ref().map_err(Clone::clone)?;
        vm.make_resettable(image.clone());
        Ok(vm)
    }

    /// Loads a script of an authored entity or a system so that [`ScriptVm::reset`] can
    /// return it to its fresh state when a native player reuses the scene world. A module
    /// that cannot be reset still loads; [`ScriptVm::resettable`] then reports `false`.
    pub fn load_rewindable(
        &mut self,
        project: &Project,
        path: &str,
        callback: Callback,
    ) -> Result<ScriptVm, String> {
        let mut vm = self.load(project, path, callback)?;
        if !self.scene_images.contains_key(path) {
            let image = Self::check_rewindable(project, path)
                .ok()
                .map(|()| Rc::new(vm.capture_reset_image()));
            self.scene_images.insert(path.to_owned(), image);
        }
        if let Some(image) = &self.scene_images[path] {
            vm.make_resettable(image.clone());
        }
        Ok(vm)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn check_rewindable(project: &Project, path: &str) -> Result<(), String> {
        let encoded = project
            .rust_modules
            .get(path)
            .ok_or("Missing compiled Rust module")?;
        crate::script_vm::rewindable_module(&Self::decode(encoded)?)
    }

    /// The web runtime does not reuse scene worlds.
    #[cfg(target_arch = "wasm32")]
    fn check_rewindable(_: &Project, _: &str) -> Result<(), String> {
        Err("Scene worlds are not reused on the web".into())
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn check_resettable(project: &Project, path: &str) -> Result<(), String> {
        let encoded = project
            .rust_modules
            .get(path)
            .ok_or("Missing compiled Rust module")?;
        crate::script_vm::resettable_module(&Self::decode(encoded)?)
    }

    /// Packaged games were checked when they were built.
    #[cfg(target_arch = "wasm32")]
    fn check_resettable(_: &Project, _: &str) -> Result<(), String> {
        Ok(())
    }
}

const LIFECYCLE_CALLBACKS: &str = "on_start, on_stop, on_event, on_collision, on_sensor";

fn require_rust_callback(vm: &ScriptVm, callback: Callback) -> Result<(), String> {
    if vm.has_callback(callback) || vm.has_any_lifecycle() {
        Ok(())
    } else {
        let name = match callback {
            Callback::Entity => ENTITY_CALLBACK,
            Callback::System => SYSTEM_CALLBACK,
        };
        Err(format!(
            "Missing Rust callback: {name} (or a lifecycle callback: {LIFECYCLE_CALLBACKS})"
        ))
    }
}

/// What a call runs: the per-tick update export or a `mir_v2` lifecycle export with its
/// event index.
#[derive(Clone, Copy)]
enum Invoke {
    Update(Callback),
    Lifecycle(Lifecycle, Callback, i32),
}

impl Invoke {
    /// Index of the callback's run of failures in [`Traps`].
    fn slot(self) -> usize {
        match self {
            Self::Update(_) => 0,
            Self::Lifecycle(lifecycle, ..) => lifecycle as usize + 1,
        }
    }

    fn callback_name(self) -> &'static str {
        match self {
            Self::Update(Callback::Entity) => ENTITY_CALLBACK,
            Self::Update(Callback::System) => SYSTEM_CALLBACK,
            Self::Lifecycle(lifecycle, ..) => lifecycle.callback(),
        }
    }
}

/// Runtime state a script call reads (lent to `mir_v2` modules) and its commands change.
pub(super) struct Sinks<'a> {
    transforms: &'a mut SparseSet<Transform>,
    velocities: &'a mut SparseSet<[f32; 2]>,
    physics: Option<&'a mut super::rapier::world::PhysicsV2>,
    components: &'a mut Components,
    animators: &'a mut SparseSet<crate::animation::Animator>,
    overrides: &'a mut ScriptOverrides,
    followed: &'a mut Option<(EntityId, crate::camera::FollowState)>,
    camera_follow_scripted: &'a mut bool,
    parents: &'a mut SparseSet<EntityId>,
    spawner: &'a mut Option<Box<super::spawn::Spawner>>,
    next_id: &'a mut u64,
    cues: &'a mut Vec<crate::acoustics::SoundCue>,
    rumble: &'a mut [Option<crate::input::RumbleRequest>; crate::input::PAD_SLOTS],
    gameplay: &'a mut Vec<crate::gameplay::Command>,
    scene: Option<&'a ScriptScene>,
    sounds_left: &'a mut u32,
    time: &'a mut super::time::Time,
    session: &'a mut super::session::Session,
}

impl Sinks<'_> {
    /// The immutable scene slots lack the fresh IDs of live spawned entities.
    fn live_id(&self, entity: EntityId) -> Option<Uuid> {
        let row = entity.slot();
        self.spawner
            .as_ref()
            .and_then(|spawner| spawner.live_id(row))
            .or_else(|| self.scene?.slots.get(row).map(|slot| slot.id))
            .filter(|id| !id.is_nil())
    }
}

macro_rules! sinks {
    ($rt:ident) => {
        Sinks {
            transforms: &mut $rt.transforms,
            velocities: &mut $rt.velocities,
            physics: $rt.physics_v2.as_deref_mut(),
            components: &mut $rt.components,
            animators: &mut $rt.animators,
            overrides: &mut $rt.overrides,
            followed: &mut $rt.followed,
            camera_follow_scripted: &mut $rt.camera_follow_scripted,
            parents: &mut $rt.parents,
            spawner: &mut $rt.spawner,
            next_id: &mut $rt.gameplay.next_id,
            cues: &mut $rt.acoustics.mix.cues,
            rumble: &mut $rt.rumble,
            gameplay: &mut $rt.gameplay.commands,
            scene: $rt.script_scene.as_deref(),
            sounds_left: &mut $rt.script_sounds_left,
            time: &mut $rt.time,
            session: &mut $rt.session,
        }
    };
}

/// Applies the queued commands of a successful call. `handle` is the entity the call
/// processed; `move_by` and `set_velocity` act on it.
fn apply_commands(sinks: &mut Sinks, handle: Option<EntityId>, frame: &mut Frame) {
    for command in frame.commands.drain(..) {
        match command {
            Command::Move(delta) => {
                if let Some(transform) = handle.and_then(|h| sinks.transforms.get_mut(h)) {
                    if let (Some(physics), Some(entity)) = (sinks.physics.as_deref_mut(), handle) {
                        physics.script_placement(entity, false);
                    }
                    for (p, d) in transform.position.iter_mut().zip(delta) {
                        *p = (*p + d).clamp(-1_000_000., 1_000_000.);
                    }
                }
            }
            Command::Velocity(v) => {
                if let Some(value) = handle.and_then(|h| sinks.velocities.get_mut(h)) {
                    *value = v;
                }
            }
            Command::ApplyForce { entity, force } => {
                let applied = sinks.physics.as_deref_mut()
                    .is_some_and(|physics| physics.apply_force(entity, force));
                debug_assert!(applied, "a validated force must still have a dynamic target");
            }
            Command::ApplyImpulse { entity, impulse } => {
                let applied = sinks.physics.as_deref_mut()
                    .is_some_and(|physics| physics.apply_impulse(entity, impulse));
                debug_assert!(applied, "a validated impulse must still have a dynamic target");
            }
            Command::Reserved => {}
            Command::Gameplay(command) => sinks.gameplay.push(command),
            Command::SetPosition { entity, value } => {
                if let Some(transform) = sinks.transforms.get_mut(entity) {
                    transform.position = value;
                    if let Some(physics) = sinks.physics.as_deref_mut() {
                        physics.script_placement(entity, false);
                    }
                }
            }
            Command::TeleportKinematic { entity, value } => {
                if let Some(transform) = sinks.transforms.get_mut(entity) {
                    transform.position = value;
                    if let Some(physics) = sinks.physics.as_deref_mut() {
                        physics.script_placement(entity, true);
                    }
                }
            }
            Command::SetRotation { entity, value } => {
                if let Some(transform) = sinks.transforms.get_mut(entity) {
                    transform.rotation = value;
                }
            }
            Command::SetScale { entity, value } => {
                if let Some(transform) = sinks.transforms.get_mut(entity) {
                    transform.scale = value;
                }
            }
            Command::SetField {
                entity,
                component,
                field,
                value,
            } => {
                let (component, field, kind) = sinks
                    .scene
                    .and_then(|scene| field_spec(scene, component, field))
                    .expect("validated field command");
                match value {
                    crate::script_vm::FieldValue::Number(_) | crate::script_vm::FieldValue::Boolean(_)
                    | crate::script_vm::FieldValue::Vec2(_) | crate::script_vm::FieldValue::Color(_) => {
                        sinks.components.set_field(entity, component, field, value);
                    }
                    _ => sinks.components.set_structured_field(entity, component, field, kind, value, &frame.field_text),
                }
            }
            Command::SetVisible { entity, visible } => {
                let _ = sinks.overrides.hidden.insert(entity, !visible);
            }
            Command::SetAnimationState { entity, state } => {
                if let Some(animator) = sinks.animators.get_mut(entity)
                    && animator.state_index() != usize::from(state)
                {
                    animator.enter(usize::from(state));
                }
            }
            Command::SetTint { entity, color } => {
                let _ = sinks.overrides.tint.insert(entity, color);
            }
            Command::SetUiText { entity, start, len } => {
                let range = usize::from(start)..usize::from(start) + usize::from(len);
                if let (Some((active, caption)), Some(bytes)) = (
                    sinks.overrides.captions.get_mut(entity),
                    frame.text.get(range),
                ) {
                    *active = true;
                    caption.clear();
                    caption.push_str(std::str::from_utf8(bytes).unwrap_or_default());
                }
            }
            Command::ClearUiText { entity } => {
                if let Some((active, _)) = sinks.overrides.captions.get_mut(entity) {
                    *active = false;
                }
            }
            Command::CameraFollow { entity } => {
                *sinks.camera_follow_scripted = true;
                let target = world_position(sinks, entity);
                if let Some((handle, _)) = sinks.followed.as_mut() {
                    *handle = entity;
                } else {
                    *sinks.followed = Some((
                        entity,
                        crate::camera::FollowState::at(
                            target,
                            crate::camera::View::default().zoom,
                            Some(1.),
                        ),
                    ));
                }
            }
            Command::CameraSetEffects { entity, effects } => {
                let _ = sinks.overrides.camera_effects.insert(entity, effects);
            }
            Command::CameraZoom(zoom) => {
                if let Some((_, state)) = sinks.followed {
                    state.zoom = zoom;
                }
            }
            Command::SetTimeScale(milli) => sinks.time.command_scale(milli),
            Command::SetPaused(paused) => {
                sinks.session.paused = paused;
                sinks.session.pause_touched = true;
            }
            Command::StartTimer { def, target, ticks } => {
                sinks.time.start_timer(def, target, ticks);
            }
            Command::CancelTimer { def, target } => {
                sinks.time.cancel_timer(def, target);
            }
            Command::Tween => {}
            Command::Rumble { slot, request } => {
                sinks.rumble[slot] = Some(request);
            }
            Command::PlaySound { entity, gain } => {
                if let Some(sound) = sinks.live_id(entity)
                    && sinks.cues.len() < sinks.cues.capacity()
                {
                    sinks.cues.push(crate::acoustics::SoundCue { sound, gain });
                }
            }
        }
    }
    frame.text.clear();
    frame.field_text.clear();
    *sinks.sounds_left = frame.sounds_left;
}

fn world_position(sinks: &Sinks, handle: EntityId) -> glam::Vec2 {
    let Some(transform) = sinks.transforms.get(handle) else {
        return glam::Vec2::ZERO;
    };
    physics::parent_matrix(handle, sinks.parents, sinks.transforms)
        .transform_point3(transform.position.into())
        .truncate()
}

/// Component and field names and type for a `SetField` command.
fn field_spec(scene: &ScriptScene, component: u16, field: u16) -> Option<(&str, &str, &FieldType)> {
    let (name, definition) = scene.definitions.iter().nth(usize::from(component))?;
    let (field, definition) = definition.fields.iter().nth(usize::from(field))?;
    Some((name.as_str(), field.as_str(), &definition.kind))
}

/// Checks the queued commands of a successful `mir_v2` call against the current world.
fn validate_commands(sinks: &Sinks, frame: &Frame, writes_own: bool) -> Result<(), String> {
    use crate::script_vm::FieldValue;
    for (position, command) in frame.commands.iter().enumerate() {
        // Validate the entire callback before changing any body's pending motion.
        if let Command::ApplyForce { entity, .. } | Command::ApplyImpulse { entity, .. } = *command
            && !sinks
                .physics
                .as_deref()
                .is_some_and(|physics| physics.accepts_force(entity))
        {
            let id = sinks.live_id(entity).unwrap_or_default();
            let name = if matches!(command, Command::ApplyForce { .. }) {
                "apply_force"
            } else {
                "apply_impulse"
            };
            return Err(format!(
                "Command rejected: {name} on entity {id} requires an active dynamic body without a player controller in physics v2"
            ));
        }
        if let Command::TeleportKinematic { entity, .. } = *command
            && (sinks.transforms.get(entity).is_none()
                || !sinks.physics.as_deref().is_some_and(|physics| physics.accepts_teleport(entity)))
        {
            let id = sinks.live_id(entity).unwrap_or_default();
            return Err(format!(
                "Command rejected: teleport_kinematic on entity {id} requires an active kinematic body in physics v2"
            ));
        }
        if let Command::SetField {
            entity,
            component: component_index,
            field: field_index,
            value,
        } = *command
        {
            let scene = sinks
                .scene
                .ok_or("Command rejected: the scene has no script data")?;
            let (component, field, _) = field_spec(scene, component_index, field_index)
                .ok_or("Command rejected: unknown component field")?;
            let id = sinks.live_id(entity).unwrap_or_default();
            // A system's direct component edits commit before its cross-entity commands.
            let draft = (writes_own && id == frame.entity).then_some(&frame.components);
            let has_component = match draft {
                Some(draft) => draft.contains_key(component),
                None => sinks.components.has(entity, component),
            };
            if !has_component {
                return Err(format!(
                    "Command rejected: entity {id} has no component {component} to set {field} on"
                ));
            }
            if let FieldValue::ListItem { index, .. } = value {
                let staged =
                    frame.commands[..position]
                        .iter()
                        .rev()
                        .find_map(|earlier| match *earlier {
                            Command::SetField {
                                entity: other,
                                component,
                                field,
                                value: FieldValue::ListLength(len),
                            } if (entity, component_index, field_index)
                                == (other, component, field) =>
                            {
                                Some(usize::from(len))
                            }
                            _ => None,
                        });
                let len = staged.or_else(|| {
                    let list = match draft {
                        Some(draft) => draft.get(component)?.get(field),
                        None => sinks.components.json(entity, component, field),
                    };
                    Some(list?.as_array()?.len())
                });
                if len.is_none_or(|len| usize::from(index) >= len) {
                    return Err(format!(
                        "Command rejected: {component}.{field} on entity {id} has no list entry at {index}"
                    ));
                }
            }
        }
    }
    Ok(())
}

struct Tick<'a> {
    input: &'a InputFrame,
    events: &'a mut events::TickEvents,
    dt: f32,
    world: &'a Rc<gameplay::WorldRead>,
    tick: u64,
    elapsed: f32,
    /// User events queued before the latest call, restored when that call is rejected.
    user_mark: events::UserMark,
}

impl Tick<'_> {
    /// Discards the user events the latest call emitted.
    fn reject_user_events(&mut self) {
        self.events.user.rollback(self.user_mark);
    }

    fn call(
        &mut self,
        vm: &mut ScriptVm,
        invoke: Invoke,
        entity: Uuid,
        remaining: usize,
        sinks: &mut Sinks,
    ) -> Result<(), crate::script_vm::CallError> {
        let inputs = vm.inputs();
        let v2 = vm.is_v2();
        self.user_mark = self.events.user.mark();
        let tween_mark = sinks.time.request_mark();
        let frame = vm.frame_mut();
        frame.tween_draft = None;
        frame.tweens_queued = 0;
        if inputs.user_out {
            std::mem::swap(&mut frame.user_out, &mut self.events.user);
        }
        if inputs.user_in {
            std::mem::swap(&mut frame.user_in, &mut self.events.user_delivered);
        }
        if inputs.actions {
            for (index, (_, pressed)) in frame.actions.iter_mut().enumerate() {
                *pressed = self.input.actions.contains(index);
            }
        }
        if inputs.events {
            // Wasmi owns its host data. Lend the world's event buffer for the call.
            std::mem::swap(&mut frame.events, &mut self.events.dispatch);
        }
        if let Some(sample) = frame.input.as_deref_mut() {
            // on_stop has neutral controls, including releases and committed text.
            *sample = if matches!(invoke, Invoke::Lifecycle(Lifecycle::Stop, ..)) {
                Default::default()
            } else {
                self.events.script_input
            };
        }
        frame.clicked_button = self.input.clicked_button;
        frame.entity = entity;
        if inputs.world_read {
            frame.world = Some(self.world.clone());
        }
        lend(frame, inputs, v2, sinks);
        let spawn_mark = frame.lent.spawner.as_deref_mut().map(|spawner| {
            spawner.last_reserved = None;
            spawner.mark(frame.lent.next_id)
        });
        frame.tick = self.tick;
        frame.scene_time = self.elapsed;
        frame.game_paused = sinks.session.paused;
        frame.scene_change_pending = sinks.session.pending_scene.is_some();
        frame.sounds_left = *sinks.sounds_left;
        let flags = self.input.jump as i32
            | ((self.input.dash as i32) << 1)
            | (((self.input.clicked_button == Some(entity)) as i32) << 2);
        let (x, y) = (input_axis(self.input.move_x), input_axis(self.input.move_y));
        let result = match invoke {
            Invoke::Update(callback) => vm.call(callback, x, y, self.dt, flags),
            Invoke::Lifecycle(lifecycle, role, index) => {
                vm.call_lifecycle(lifecycle, role, x, y, self.dt, flags, index)
            }
        };
        let frame = vm.frame_mut();
        lend(frame, inputs, v2, sinks);
        if inputs.events {
            std::mem::swap(&mut frame.events, &mut self.events.dispatch);
        }
        if inputs.user_out {
            std::mem::swap(&mut frame.user_out, &mut self.events.user);
        }
        if inputs.user_in {
            std::mem::swap(&mut frame.user_in, &mut self.events.user_delivered);
        }
        frame.world = None;
        let result = result.and_then(|()| {
            if inputs.gameplay
                && frame.commands.iter().filter(|command| matches!(command, Command::Gameplay(_))).count() > remaining
            {
                return Err("Game command capacity exceeded for this tick".into());
            }
            if v2 {
                validate_commands(sinks, frame, inputs.component_writes && matches!(invoke, Invoke::Update(Callback::System)))?;
            }
            Ok(())
        });
        if result.is_err() {
            vm.discard_commands();
            self.reject_user_events();
            Self::reject_spawns(vm.frame_mut(), sinks, spawn_mark);
            sinks.time.rollback_requests(tween_mark);
        } else {
            for (prefab, reason) in vm.frame_mut().spawn_rejected.drain(..) {
                self.events
                    .gameplay(events::Event::SpawnRejected { prefab, reason });
            }
        }
        result
    }

    /// Releases the spawns a rejected call reserved and restores the ID counter.
    fn reject_spawns(frame: &mut Frame, sinks: &mut Sinks, mark: Option<super::spawn::SpawnMark>) {
        frame.spawn_rejected.clear();
        if let (Some(mark), Some(spawner)) = (mark, sinks.spawner.as_deref_mut()) {
            spawner.rollback(mark, sinks.next_id);
        }
    }
}

/// Swaps the world state a `mir_v2` call reads between the runtime and the frame.
fn lend(frame: &mut Frame, inputs: crate::script_vm::FrameInputs, v2: bool, sinks: &mut Sinks) {
    if v2 && sinks.spawner.is_some() || frame.lent.spawner.is_some() {
        // Every `mir_v2` call can name spawned entities.
        std::mem::swap(&mut frame.lent.spawner, sinks.spawner);
        std::mem::swap(&mut frame.lent.next_id, sinks.next_id);
    }
    if inputs.spawn {
        std::mem::swap(&mut frame.lent.parents, sinks.parents);
    }
    if inputs.transforms {
        std::mem::swap(&mut frame.lent.transforms, sinks.transforms);
    }
    if inputs.world_store || inputs.query {
        std::mem::swap(&mut frame.lent.store, sinks.components);
    }
    if inputs.presentation {
        std::mem::swap(&mut frame.lent.animators, sinks.animators);
        std::mem::swap(&mut frame.lent.overrides, sinks.overrides);
    }
    if inputs.time {
        std::mem::swap(&mut frame.lent.time, sinks.time);
    }
}

/// Who failed, for the diagnostic of a failed `mir_v2` call.
struct Failure<'a> {
    callback: &'static str,
    /// Name and ID of the entity the call processed.
    entity: Option<(&'a str, Uuid)>,
    path: &'a str,
    /// Name of the project system that ran the script.
    system: Option<&'a str>,
}

struct Prefix<'a>(Option<&'a str>);
struct OnEntity<'a>(Option<(&'a str, Uuid)>);

impl std::fmt::Display for Prefix<'_> {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(name) = self.0 {
            write!(out, "System {name}: ")?;
        }
        Ok(())
    }
}

impl std::fmt::Display for OnEntity<'_> {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some((name, id)) = self.0 {
            write!(out, " on entity {name} ({id})")?;
        }
        Ok(())
    }
}

/// Most per-call trap diagnostics one script submits in a world. The disabling
/// diagnostic is submitted separately. World-level saturation is recorded by Pressure.
const TRAP_REPORTS: u32 = MAX_CONSECUTIVE_TRAPS;

/// Failed calls of a `mir_v2` script. Each callback (the update callback, `on_start`,
/// `on_stop`, `on_event`, `on_collision`, `on_sensor`) counts its own run of failures. A run
/// ends only when that callback succeeds in a tick in which it did not fail, so a call for
/// another matched entity or another event in the same tick does not end it.
#[derive(Default)]
pub(crate) struct Traps {
    consecutive: [u32; 1 + Lifecycle::ALL.len()],
    /// Tick of each callback's last failure.
    failed_at: [Option<u64>; 1 + Lifecycle::ALL.len()],
    /// Per-call diagnostics recorded in this world.
    reported: u32,
}

impl Traps {
    /// Ends every run of failures; the per-world report count stays.
    fn reset_runs(&mut self) {
        self.consecutive = Default::default();
        self.failed_at = Default::default();
    }

    /// Current run of failures of each callback.
    fn runs(&self) -> &[u32] {
        &self.consecutive
    }

    fn succeeded(&mut self, slot: usize, tick: u64) {
        if self.failed_at[slot] != Some(tick) {
            self.consecutive[slot] = 0;
        }
    }
}

/// Records one failed `mir_v2` call: a diagnostic per failure (at most [`TRAP_REPORTS`] per
/// script and world), and after `limit` failures of the same callback in a row a final
/// diagnostic and the script's disabling.
#[allow(clippy::too_many_arguments)]
fn record_trap(
    pressure: &mut pressure::Pressure,
    diagnostics: &mut Vec<Diagnostic>,
    traps: &mut Traps,
    slot: usize,
    tick: u64,
    enabled: &mut bool,
    limit: u32,
    failure: Failure,
    error: crate::script_vm::CallError,
) {
    let count = &mut traps.consecutive[slot];
    *count += 1;
    let count = *count;
    traps.failed_at[slot] = Some(tick);
    let entity = failure.entity.map(|(_, id)| id);
    if traps.reported < TRAP_REPORTS {
        traps.reported += 1;
        let more = if traps.reported == TRAP_REPORTS {
            " Further traps of this script are not reported."
        } else {
            ""
        };
        pressure.script_error(
            diagnostics, tick, entity, failure.path,
            format_args!(
                "{}{} trapped{} in {}: {error}{} Its commands from this call were discarded ({count} of {limit} consecutive traps).{more}",
                Prefix(failure.system),
                failure.callback,
                OnEntity(failure.entity),
                failure.path,
                sentence_end(&error),
            ),
        );
    }
    if count >= limit {
        *enabled = false;
        pressure.script_error(
            diagnostics, tick, entity, failure.path,
            format_args!(
                "{}Script {}{} was disabled after {limit} consecutive traps.",
                Prefix(failure.system),
                failure.path,
                OnEntity(failure.entity),
            ),
        );
    }
}

/// The period that ends a diagnostic sentence quoting `error`: none when the error already
/// ends with one, as most host errors do.
fn sentence_end(error: &str) -> &'static str {
    if error.ends_with('.') { "" } else { "." }
}

/// The lifecycle callback that receives `event` for `recipient`: a system (`None`) receives
/// every event, an entity the user events delivered to it, every refused spawn (the event
/// does not name the requester) and the collisions and sensor overlaps it takes part in.
fn lifecycle_for(event: &events::Event, recipient: Option<Uuid>) -> Option<Lifecycle> {
    use events::Event;
    match *event {
        Event::User { .. } if events::delivers_to(event, recipient) => Some(Lifecycle::Event),
        Event::SpawnRejected { .. } => Some(Lifecycle::Event),
        Event::Collision { entities, .. } if recipient.is_none_or(|id| entities.contains(&id)) => {
            Some(Lifecycle::Collision)
        }
        Event::Sensor { sensor, entity, .. }
            if recipient.is_none_or(|id| id == sensor || id == entity) =>
        {
            Some(Lifecycle::Sensor)
        }
        _ => None,
    }
}

/// Folds a UUID to 64 bits for random seeding.
pub(super) fn fold(id: u128) -> u64 {
    id as u64 ^ (id >> 64) as u64
}

/// FNV-1a of a system name, which identifies a system in random seeding.
fn fold_name(name: &str) -> u64 {
    name.bytes().fold(0xcbf29ce484222325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    })
}

/// Seed of every random stream in the scene world `scene`.
pub(super) fn world_seed(scene: Uuid) -> u64 {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(b"mir.random.v1");
    hash.update(scene.as_bytes());
    let digest = hash.finalize();
    u64::from_le_bytes(digest[..8].try_into().expect("SHA-256 has 32 bytes"))
}

/// Gameplay commands an `on_stop` callback may still apply: they change state the session
/// carries into the next scene.
fn carries_across_scenes(command: &crate::gameplay::Command) -> bool {
    use crate::gameplay::Command::*;
    matches!(
        command,
        SetVariable { .. }
            | AddVariable { .. }
            | WriteState { .. }
            | InsertStateRow { .. }
            | RemoveStateRow { .. }
    )
}

impl Runtime {
    /// Restarts every random stream of the world for its visit number `visit` (above 0),
    /// so re-entering a scene does not replay the streams of the first visit.
    pub(super) fn reseed_scripts(&mut self, visit: u32) {
        self.seed_scripts(crate::script_vm::splitmix64(
            world_seed(self.authored.id) ^ u64::from(visit),
        ));
    }

    /// Restarts every random stream of the world from the world seed `seed`: each entity
    /// script's from its entity ID, each system's from its name. Spawn rows not in the world
    /// are seeded when they enter it.
    pub(super) fn seed_scripts(&mut self, seed: u64) {
        self.script_seed = seed;
        if self.script_scene.is_none() {
            return;
        }
        for (_, id, instance) in &mut self.instances {
            if instance.script.is_v2() && !id.is_nil() {
                instance
                    .script
                    .seed_random(crate::script_vm::splitmix64(seed ^ fold(id.as_u128())));
            }
        }
        for system in &mut self.systems {
            if system.script.is_v2() {
                system.script.seed_random(crate::script_vm::splitmix64(
                    seed ^ fold_name(&system.definition.name) ^ 0x5157,
                ));
            }
        }
    }

    /// Prepares the `mir_v2` scene data, random streams, presentation overrides and sound
    /// budget once the world's scripts are loaded.
    pub(super) fn prepare_script_v2(
        &mut self,
        project: &Project,
        loader: &ScriptLoader,
        handles: &BTreeMap<Uuid, EntityId>,
    ) {
        self.script_limits = project.settings.script_limits;
        self.script_seed = world_seed(project.scene.id);
        let scripts = || {
            self.instances
                .iter()
                .map(|(_, _, instance)| &instance.script)
                .chain(self.systems.iter().map(|system| &system.script))
        };
        if !scripts().any(ScriptVm::is_v2) {
            return;
        }
        let presentation = scripts().any(|vm| vm.inputs().presentation);
        let sound = scripts().any(|vm| vm.inputs().sound);
        if scripts().any(|vm| vm.inputs().tweens) {
            self.time.reserve_tween_requests();
        }
        let scene = Rc::new(ScriptScene {
            index: handles.clone(),
            slots: self
                .authored
                .entities
                .iter()
                .map(|entity| SceneSlot {
                    id: entity.id,
                    body: entity.body.is_some() || entity.player_controller.is_some(),
                    light: entity.light.is_some(),
                    camera: entity.camera.is_some(),
                    ui: entity.ui.is_some(),
                    sound: entity
                        .sound
                        .as_ref()
                        .is_some_and(|sound| sound.source.is_some()),
                    color: entity.visual.as_ref().map(|visual| visual.color),
                    states: entity
                        .animation_set
                        .as_ref()
                        .map(|set| set.states.iter().map(|state| state.name.clone()).collect())
                        .unwrap_or_default(),
                })
                .collect(),
            two_dimensional: project.settings.two_dimensional,
            definitions: loader.component_definitions(project),
            prefabs: self.prefab_ids.clone(),
            persistent: self.persistent.clone(),
            textures: project.textures.keys().copied().collect(),
        });
        let seed = self.script_seed;
        // Every row of the world, reserved spawn rows included: a query may collect them.
        let count = self.authored.entities.len();
        for (_, id, instance) in &mut self.instances {
            let vm = &mut instance.script;
            if vm.is_v2() {
                vm.frame_mut().scene = Some(scene.clone());
                vm.reserve_query(count);
                // Spawned instances are seeded from their ID when they enter the world.
                if !id.is_nil() {
                    vm.seed_random(crate::script_vm::splitmix64(seed ^ fold(id.as_u128())));
                }
            }
        }
        for system in &mut self.systems {
            let vm = &mut system.script;
            if vm.is_v2() {
                vm.frame_mut().scene = Some(scene.clone());
                vm.reserve_query(count);
                vm.seed_random(crate::script_vm::splitmix64(
                    seed ^ fold_name(&system.definition.name) ^ 0x5157,
                ));
            }
        }
        if presentation {
            self.overrides = ScriptOverrides {
                hidden: SparseSet::new(count),
                tint: SparseSet::new(count),
                camera_effects: SparseSet::default(),
                captions: SparseSet::with_dense_capacity(
                    count,
                    project
                        .scene
                        .entities
                        .iter()
                        .filter(|e| e.ui.is_some())
                        .count(),
                ),
            };
            for entity in project.scene.entities.iter().filter(|e| e.ui.is_some()) {
                let _ = self
                    .overrides
                    .captions
                    .insert(handles[&entity.id], (false, String::with_capacity(256)));
            }
        }
        if sound {
            self.script_sounds = true;
        }
        self.script_scene = Some(scene);
    }

    pub(super) fn prepare_script_inputs(&mut self) {
        let names = &self.events.names;
        let scripts = self
            .instances
            .iter_mut()
            .map(|(_, _, instance)| &mut instance.script)
            .chain(self.systems.iter_mut().map(|system| &mut system.script));
        let mut gameplay_reads = false;
        let mut component_queries = false;
        for vm in scripts {
            let inputs = vm.inputs();
            let frame = vm.frame_mut();
            gameplay_reads |= inputs.gameplay;
            component_queries |= inputs.world_components;
            if inputs.actions {
                frame.actions.extend(names.iter().cloned().map(|name| (name, false)));
            }
        }
        // Collision and sensor callbacks need the gameplay event sources; collision
        // callbacks also report the contacts of the bodies they listen to.
        let mut contacts: Vec<Uuid> = self
            .instances
            .iter()
            .filter(|(_, id, instance)| {
                !id.is_nil() && instance.script.has_lifecycle(Lifecycle::Collision)
            })
            .map(|(_, id, _)| *id)
            .collect();
        // Spawn rows report contacts while live when their own script or a collision
        // system listens to them.
        let mut contact_rows = vec![false; self.authored.entities.len()];
        for (handle, _, instance) in &self.instances[self.spawn_instances..] {
            if instance.script.has_lifecycle(Lifecycle::Collision) {
                contact_rows[handle.slot()] = true;
            }
        }
        let mut matches = Vec::new();
        for system in &self.systems {
            if system.script.has_lifecycle(Lifecycle::Collision) {
                self.components.collect_matches(
                    &self.entity_ids,
                    &system.definition.query,
                    &mut matches,
                );
                contacts.extend(
                    matches
                        .iter()
                        .map(|handle| &self.authored.entities[handle.slot()])
                        .filter(|entity| entity.body.is_some())
                        .map(|entity| entity.id),
                );
                for (offset, template) in self.row_templates.iter().enumerate() {
                    if template.body.is_some()
                        && system
                            .definition
                            .query
                            .iter()
                            .all(|name| template.components.contains_key(name))
                    {
                        contact_rows[self.authored_count + offset] = true;
                    }
                }
            }
        }
        let contact_rows = contact_rows.contains(&true).then_some(contact_rows);
        let sensors = self
            .instances
            .iter()
            .map(|(_, _, instance)| &instance.script)
            .chain(self.systems.iter().map(|system| &system.script))
            .any(|vm| vm.has_lifecycle(Lifecycle::Sensor));
        if gameplay_reads || sensors || !contacts.is_empty() || contact_rows.is_some() {
            self.gameplay.enable(&self.authored);
        }
        if !contacts.is_empty() || contact_rows.is_some() {
            contacts.sort_unstable();
            contacts.dedup();
            self.gameplay
                .listen_for_contacts(contacts, self.authored.entities.len());
        }
        if let Some(rows) = contact_rows {
            self.gameplay.listen_for_contact_rows(rows);
        }
        if component_queries {
            Rc::get_mut(&mut self.gameplay.read)
                .expect("world is not shared during construction")
                .component_members = self.components.prepare_world_membership();
        }
        if self.gameplay.enabled() {
            let graph_commands = self
                .authored
                .logic_graphs
                .iter()
                .map(|graph| graph.nodes.len())
                .sum();
            self.events.prepare_gameplay(
                self.gameplay.reports_contacts(),
                graph_commands,
                self.spawn_slots(),
            );
        }
    }

    fn tick_for<'a>(
        events: &'a mut events::TickEvents,
        world: &'a Rc<gameplay::WorldRead>,
        input: &'a InputFrame,
        dt: f32,
        tick: u64,
        elapsed: f32,
    ) -> Tick<'a> {
        Tick {
            input,
            events,
            dt,
            world,
            tick,
            elapsed,
            user_mark: Default::default(),
        }
    }

    pub(super) fn step_scripts(&mut self, dt: f32, input: &InputFrame) {
        if self.instances.iter().any(|(_, _, instance)| {
            instance.active && instance.enabled && instance.script.inputs().world_records
        }) || self
            .systems
            .iter()
            .any(|system| system.enabled && system.script.inputs().world_records)
        {
            self.refresh_state_view();
        }
        if self.instances.iter().any(|(_, _, instance)| {
            instance.active && instance.enabled && instance.script.inputs().world_read
        }) || self
            .systems
            .iter()
            .any(|system| system.enabled && system.script.inputs().world_read)
        {
            self.refresh_gameplay_view();
            self.refresh_gameplay_membership();
        }
        if self.script_scene.is_some() {
            self.script_sounds_left = if self.script_sounds {
                crate::script_vm::SCRIPT_SOUND_CUES as u32
            } else {
                0
            };
            // A system's `on_start` waits for the first tick it may run: one the game is not
            // paused, or any tick for a system marked to run while paused.
            for index in 0..self.systems.len() {
                let system = &mut self.systems[index];
                if !system.started && (!self.game_paused || system.definition.while_paused) {
                    system.started = true;
                    self.run_system_lifecycle(index, Lifecycle::Start, -1, dt, input);
                }
            }
            // Authored entities start in the world's first tick; spawned instances in the
            // tick they enter the world, after the authored ones, in row order.
            for index in 0..self.instances.len() {
                let instance = &mut self.instances[index].2;
                if instance.active
                    && instance.pending_start
                    && (!self.game_paused || instance.while_paused)
                {
                    instance.pending_start = false;
                    self.run_instance(
                        index,
                        Invoke::Lifecycle(Lifecycle::Start, Callback::Entity, -1),
                        dt,
                        input,
                    );
                }
            }
            self.run_event_pass(dt, input);
        }
        self.step_systems(dt, input);
        for index in 0..self.instances.len() {
            self.run_instance(index, Invoke::Update(Callback::Entity), dt, input);
        }
        self.events.publish_user();
    }

    /// Calls each `mir_event`, `mir_collision` and `mir_sensor` export for the events the
    /// tick delivers: systems in declaration order, then entity scripts in scene order, then
    /// live spawned instances in row order, each for the events in delivery order.
    fn run_event_pass(&mut self, dt: f32, input: &InputFrame) {
        let count = self.events.dispatch.len();
        if count == 0 {
            return;
        }
        for index in 0..self.systems.len() {
            for event in 0..count {
                let Some(lifecycle) = lifecycle_for(&self.events.dispatch[event], None) else {
                    continue;
                };
                self.run_system_lifecycle(index, lifecycle, event as i32, dt, input);
            }
        }
        for index in 0..self.instances.len() {
            let id = self.instances[index].1;
            for event in 0..count {
                let Some(lifecycle) = lifecycle_for(&self.events.dispatch[event], Some(id)) else {
                    continue;
                };
                self.run_instance(
                    index,
                    Invoke::Lifecycle(lifecycle, Callback::Entity, event as i32),
                    dt,
                    input,
                );
            }
        }
    }

    /// Runs one callback of entity script `index` and commits or records its outcome.
    fn run_instance(&mut self, index: usize, invoke: Invoke, dt: f32, input: &InputFrame) {
        let (handle, id, instance) = &mut self.instances[index];
        let exported = match invoke {
            Invoke::Update(callback) => instance.script.has_callback(callback),
            Invoke::Lifecycle(lifecycle, ..) => instance.script.has_lifecycle(lifecycle),
        };
        // While the game is paused only marked scripts run; `on_stop` always does.
        let paused = self.game_paused
            && !instance.while_paused
            && !matches!(invoke, Invoke::Lifecycle(Lifecycle::Stop, ..));
        if !instance.active || !instance.enabled || !exported || paused {
            return;
        }
        let remaining = gameplay::COMMAND_CAPACITY - self.gameplay.commands.len();
        let mut tick = Self::tick_for(
            &mut self.events,
            &self.gameplay.read,
            input,
            dt,
            self.telemetry.tick,
            self.elapsed,
        );
        let mut sinks = sinks!(self);
        match tick.call(&mut instance.script, invoke, *id, remaining, &mut sinks) {
            Ok(()) => {
                apply_commands(&mut sinks, Some(*handle), instance.script.frame_mut());
                instance.traps.succeeded(invoke.slot(), self.telemetry.tick);
            }
            Err(message) if instance.script.is_v2() => record_trap(
                &mut self.pressure,
                &mut self.diagnostics,
                &mut instance.traps,
                invoke.slot(),
                self.telemetry.tick,
                &mut instance.enabled,
                self.script_limits.consecutive_traps,
                Failure {
                    callback: invoke.callback_name(),
                    entity: Some((&self.authored.entities[handle.slot()].name, *id)),
                    path: &instance.path,
                    system: None,
                },
                message,
            ),
            Err(message) => {
                instance.enabled = false;
                self.pressure.script_error(
                    &mut self.diagnostics, self.telemetry.tick, Some(*id), &instance.path,
                    format_args!("{message}"),
                );
            }
        }
    }

    /// Runs a lifecycle export of system `index` once, without a matched entity.
    fn run_system_lifecycle(
        &mut self,
        index: usize,
        lifecycle: Lifecycle,
        event: i32,
        dt: f32,
        input: &InputFrame,
    ) {
        let system = &mut self.systems[index];
        if !system.enabled
            || !system.script.has_lifecycle(lifecycle)
            || self.game_paused && !system.definition.while_paused && lifecycle != Lifecycle::Stop
        {
            return;
        }
        let remaining = gameplay::COMMAND_CAPACITY - self.gameplay.commands.len();
        let mut tick = Self::tick_for(
            &mut self.events,
            &self.gameplay.read,
            input,
            dt,
            self.telemetry.tick,
            self.elapsed,
        );
        let mut sinks = sinks!(self);
        let invoke = Invoke::Lifecycle(lifecycle, Callback::System, event);
        match tick.call(
            &mut system.script,
            invoke,
            Uuid::nil(),
            remaining,
            &mut sinks,
        ) {
            Ok(()) => {
                apply_commands(&mut sinks, None, system.script.frame_mut());
                system.traps.succeeded(invoke.slot(), self.telemetry.tick);
            }
            Err(message) => record_trap(
                &mut self.pressure,
                &mut self.diagnostics,
                &mut system.traps,
                invoke.slot(),
                self.telemetry.tick,
                &mut system.enabled,
                self.script_limits.consecutive_traps,
                Failure {
                    callback: lifecycle.callback(),
                    entity: None,
                    path: &system.definition.script,
                    system: Some(&system.definition.name),
                },
                message,
            ),
        }
    }

    pub(super) fn stop_capacity(&self) -> usize {
        self.systems
            .iter()
            .map(|system| &system.script)
            .chain(self.instances.iter().map(|(_, _, instance)| &instance.script))
            .filter(|vm| vm.has_lifecycle(Lifecycle::Stop))
            .take(pressure::SCRIPT_REPORT_SLOTS)
            .count()
    }

    /// Runs every `mir_stop` export before the world is replaced: systems in declaration
    /// order, then entity scripts in scene order, then live spawned instances in row order.
    /// Persistent entities' scripts are skipped because they move to the next world: all of
    /// them at a replacing change, and at a `restart` those in reserved rows, which entered
    /// from another scene and stay. Only gameplay commands that change state the session keeps are applied;
    /// user events go to the next world; everything else the callbacks queue is dropped.
    /// Stages the diagnostics of failed calls for the next world.
    pub(super) fn run_stop_pass(&mut self, restart: bool) {
        self.session.stop_reports.reclaim(&mut self.diagnostics, &mut self.tick_diagnostics);
        if self.script_scene.is_none() {
            return;
        }
        if self.session.cached_scenes.is_none() {
            self.session.stop_reports.prepare(self.stop_capacity());
        }
        let input = InputFrame::default();
        let systems = self.systems.len();
        for index in 0..systems + self.instances.len() {
            let mut tick = Self::tick_for(
                &mut self.events,
                &self.gameplay.read,
                &input,
                0.,
                self.telemetry.tick,
                self.elapsed,
            );
            let mut sinks = sinks!(self);
            let (vm, enabled, failure, row) = if index < systems {
                let system = &mut self.systems[index];
                let failure = Failure {
                    callback: Lifecycle::Stop.callback(),
                    entity: None,
                    path: &system.definition.script,
                    system: Some(&system.definition.name),
                };
                // A system that never started (paused since the world began) does not stop.
                (
                    &mut system.script,
                    system.enabled && system.started,
                    failure,
                    0,
                )
            } else {
                let (handle, id, instance) = &mut self.instances[index - systems];
                let failure = Failure {
                    callback: Lifecycle::Stop.callback(),
                    entity: Some((&self.authored.entities[handle.slot()].name, *id)),
                    path: &instance.path,
                    system: None,
                };
                (
                    &mut instance.script,
                    instance.enabled && instance.active && !instance.pending_start,
                    failure,
                    handle.slot(),
                )
            };
            if !enabled || !vm.has_lifecycle(Lifecycle::Stop) {
                continue;
            }
            // Persistent entities leave with the session; their scripts do not stop.
            if failure.entity.is_some_and(|(_, id)| {
                ((!restart || row >= self.authored_count) && self.persistent.binary_search(&id).is_ok())
                    || sinks.spawner.as_ref().is_some_and(|spawner| spawner.is_persistent_spawn(id))
            }) {
                continue;
            }
            let role = if failure.system.is_some() {
                Callback::System
            } else {
                Callback::Entity
            };
            let id = failure.entity.map_or(Uuid::nil(), |(_, id)| id);
            let invoke = Invoke::Lifecycle(Lifecycle::Stop, role, -1);
            // User events it emits are delivered in the next world's first tick.
            let result = tick.call(vm, invoke, id, gameplay::COMMAND_CAPACITY, &mut sinks);
            let commands = &mut vm.frame_mut().commands;
            match result {
                Ok(()) => commands.retain(|command| {
                    matches!(command, Command::Gameplay(command) if carries_across_scenes(command))
                }),
                Err(error) => {
                    commands.clear();
                    self.session.stop_reports.report(
                        failure.entity.map(|(_, id)| id),
                        failure.path,
                        format_args!(
                            "{}on_stop trapped{} in {}: {error}{} Its commands were discarded.",
                            Prefix(failure.system),
                            OnEntity(failure.entity),
                            failure.path,
                            sentence_end(&error),
                        ),
                    );
                }
            }
            let mut slot = 0;
            loop {
                let vm = if index < systems {
                    &mut self.systems[index].script
                } else {
                    &mut self.instances[index - systems].2.script
                };
                let Some(command) = vm.frame_mut().commands.get(slot).copied() else {
                    vm.frame_mut().commands.clear();
                    break;
                };
                slot += 1;
                if let Command::Gameplay(command) = command {
                    self.apply_gameplay_command(command);
                }
            }
        }
    }

    /// Loads the script of every reserved spawn row that has one, after the authored entity
    /// scripts, so spawned instances run after authored ones in row order. Each starts
    /// inactive.
    pub(super) fn load_spawn_scripts(
        &mut self,
        project: &Project,
        loader: &mut ScriptLoader,
        rows: &[Entity],
    ) {
        self.spawn_instances = self.instances.len();
        if self.spawner.is_none() || rows.iter().all(|entity| entity.script.is_none()) {
            return;
        }
        self.row_instance = vec![u32::MAX; rows.len()];
        let mut failed = BTreeSet::new();
        for (offset, entity) in rows.iter().enumerate() {
            let Some(path) = &entity.script else {
                continue;
            };
            match loader.load_spawnable(project, path) {
                Ok(script) => {
                    self.row_instance[offset] = self.instances.len() as u32;
                    self.instances.push((
                        self.row_handles[self.authored_count + offset],
                        Uuid::nil(),
                        Instance {
                            script,
                            path: path.clone(),
                            enabled: true,
                            while_paused: entity.gameplay.while_paused,
                            traps: Default::default(),
                            active: false,
                            pending_start: false,
                        },
                    ));
                }
                Err(message) => {
                    if failed.insert(path.clone()) {
                        self.diagnostics.push(Diagnostic {
                            severity: crate::runtime::DiagnosticSeverity::Error,
                            entity: None,
                            file: path.clone(),
                            message: format!("Prefab node {}: {message}", entity.name),
                        });
                    }
                }
            }
        }
    }

    /// Index in `instances` of the script of storage row `row`, if it is a spawn row with
    /// one.
    pub(super) fn spawn_row_instance(&self, row: usize) -> Option<usize> {
        let index = *self
            .row_instance
            .get(row.checked_sub(self.authored_count)?)?;
        (index != u32::MAX).then_some(index as usize)
    }

    /// Calls `on_stop` of the live spawned instance in `row` as it leaves the world, with
    /// neutral input and `dt` 0. Unlike the scene change pass, every command and user event
    /// applies, because the world goes on: gameplay commands run in this tick's command
    /// stage, user events are delivered next tick, and spawns and despawns it requests wait
    /// for the next boundary.
    pub(super) fn stop_spawn_row(&mut self, row: usize) {
        if let Some(index) = self.spawn_row_instance(row) {
            self.run_instance(
                index,
                Invoke::Lifecycle(Lifecycle::Stop, Callback::Entity, -1),
                0.,
                &InputFrame::default(),
            );
        }
    }

    /// Whether a live spawned instance in `rows` will run `on_stop` and reads the world, so
    /// the read views need a refresh first.
    pub(super) fn stopping_reads_world(&self, rows: std::ops::Range<usize>) -> (bool, bool) {
        let mut reads = (false, false);
        for row in rows {
            if let Some(index) = self.spawn_row_instance(row) {
                let instance = &self.instances[index].2;
                if instance.active
                    && instance.enabled
                    && instance.script.has_lifecycle(Lifecycle::Stop)
                {
                    let inputs = instance.script.inputs();
                    reads.0 |= inputs.world_read;
                    reads.1 |= inputs.world_records;
                }
            }
        }
        reads
    }

    /// Takes the script of spawn row `row` out of the world and resets it for the next
    /// occupant: memory, globals, state slots, trap runs and lifecycle flags. Trap reports
    /// stay counted, so diagnostics stay bounded per row and world.
    pub(super) fn retire_spawn_row(&mut self, row: usize) {
        let Some(index) = self.spawn_row_instance(row) else {
            return;
        };
        let (_, id, instance) = &mut self.instances[index];
        let was = *id;
        *id = Uuid::nil();
        instance.active = false;
        instance.pending_start = false;
        instance.enabled = true;
        instance.traps.reset_runs();
        if let Err(message) = instance.script.reset() {
            instance.enabled = false;
            self.diagnostics.push(Diagnostic {
                severity: crate::runtime::DiagnosticSeverity::Error,
                entity: Some(was),
                file: instance.path.clone(),
                message: format!("The script could not be reset for reuse: {message}"),
            });
        }
    }

    /// Puts the script of spawn row `row` into the world as entity `id`; `on_start` runs in
    /// this tick's script stage. Its random stream depends only on the ID, as for authored
    /// entities.
    pub(super) fn activate_spawn_row(&mut self, row: usize, id: Uuid) {
        let Some(index) = self.spawn_row_instance(row) else {
            return;
        };
        let seed = crate::script_vm::splitmix64(self.script_seed ^ fold(id.as_u128()));
        let (_, current, instance) = &mut self.instances[index];
        *current = id;
        instance.active = true;
        instance.pending_start = true;
        instance.script.seed_random(seed);
    }

    /// Writes the lifecycle state, trap runs and state slots of every spawn row script, in
    /// row order, for the state hash.
    pub(super) fn hash_spawn_scripts(
        &self,
        writer: &mut impl std::io::Write,
    ) -> Result<(), serde_json::Error> {
        for (_, id, instance) in &self.instances[self.spawn_instances..] {
            serde_json::to_writer(
                &mut *writer,
                &(
                    id,
                    instance.active,
                    instance.enabled,
                    instance.pending_start,
                    instance.traps.runs(),
                    instance.script.state_slots(),
                ),
            )?;
        }
        Ok(())
    }

    fn step_systems(&mut self, dt: f32, input: &InputFrame) {
        // Commit a match before the next declared system observes its membership and values.
        for system in &mut self.systems {
            if !system.enabled
                || !system.script.has_callback(Callback::System)
                || self.game_paused && !system.definition.while_paused
            {
                continue;
            }
            if system.membership_revision != Some(self.membership_revision) {
                self.components.collect_matches(
                    &self.entity_ids,
                    &system.definition.query,
                    &mut system.matches,
                );
                system.membership_revision = Some(self.membership_revision);
            }
            for &handle in &system.matches {
                let id = *self.entity_ids.get(handle).unwrap();
                let draft = &mut self.component_drafts[handle.slot()];
                let vm = &mut system.script;
                let inputs = vm.inputs();
                if inputs.components {
                    self.components
                        .write_script_values(handle, draft, &mut self.component_spares);
                    let frame = vm.frame_mut();
                    std::mem::swap(draft, &mut frame.components);
                    std::mem::swap(&mut self.component_spares, &mut frame.component_spares);
                }
                let remaining = gameplay::COMMAND_CAPACITY - self.gameplay.commands.len();
                let mut tick = Self::tick_for(
                    &mut self.events,
                    &self.gameplay.read,
                    input,
                    dt,
                    self.telemetry.tick,
                    self.elapsed,
                );
                let result = {
                    let mut sinks = sinks!(self);
                    tick.call(
                        vm,
                        Invoke::Update(Callback::System),
                        id,
                        remaining,
                        &mut sinks,
                    )
                };
                if inputs.components {
                    let frame = vm.frame_mut();
                    std::mem::swap(draft, &mut frame.components);
                    std::mem::swap(&mut self.component_spares, &mut frame.component_spares);
                }
                let committed = result.and_then(|()| {
                    if inputs.component_writes {
                        validate_component_values(draft, &self.component_definitions)?;
                        self.components.replace(handle, draft).map_err(|error| error.to_string().into())
                    } else {
                        Ok(false)
                    }
                });
                match committed {
                    Ok(changed) => {
                        if changed {
                            self.membership_revision += 1;
                        }
                        let mut sinks = sinks!(self);
                        apply_commands(&mut sinks, Some(handle), vm.frame_mut());
                        let update = Invoke::Update(Callback::System).slot();
                        system.traps.succeeded(update, self.telemetry.tick);
                    }
                    Err(message) => {
                        vm.frame_mut().commands.clear();
                        tick.reject_user_events();
                        if vm.is_v2() {
                            record_trap(
                                &mut self.pressure,
                                &mut self.diagnostics,
                                &mut system.traps,
                                Invoke::Update(Callback::System).slot(),
                                self.telemetry.tick,
                                &mut system.enabled,
                                self.script_limits.consecutive_traps,
                                Failure {
                                    callback: SYSTEM_CALLBACK,
                                    entity: Some((&self.authored.entities[handle.slot()].name, id)),
                                    path: &system.definition.script,
                                    system: Some(&system.definition.name),
                                },
                                message,
                            );
                            if system.enabled {
                                continue;
                            }
                            break;
                        }
                        system.enabled = false;
                        self.pressure.script_error(
                            &mut self.diagnostics, self.telemetry.tick, Some(id), &system.definition.script,
                            format_args!("System {}: {message}", system.definition.name),
                        );
                        break;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    const PATH: &str = "scripts/actor.rs";

    fn tween_project(start: &str, update: &str) -> Project {
        let mut project = Project::new("Queued tweens".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        project.settings.time.tweens = 1;
        for (id, name) in [(42, "A"), (43, "B")] {
            let mut entity = Entity::empty(name, [0.; 3]);
            entity.id = Uuid::from_u128(id);
            if id == 42 {
                entity.script = Some(PATH.into());
            }
            project.scene.entities.push(entity);
        }
        install(&mut project, &format!(r#"(module
            (import "mir_v2" "tween_begin" (func $begin (param i64 i64 i32 i32 i32 i32)))
            (import "mir_v2" "tween_to" (func $to (param f32 f32 f32 f32)))
            (import "mir_v2" "tween_commit" (func $commit (result i32)))
            (import "mir_v2" "tween_stop" (func $stop_raw (param i64 i64 i32 i32 i32 i32 i32) (result i32)))
            (memory (export "memory") 1)
            (func $play (param $id i64) (result i32)
                (call $play_timed (local.get $id) (i32.const 0)))
            (func $play_timed (param $id i64) (param $real i32) (result i32)
                (call $begin (local.get $id) (i64.const 0) (i32.const 0) (i32.const 30) (i32.const 0) (local.get $real))
                (call $to (f32.const 3) (f32.const 0) (f32.const 0) (f32.const 0))
                (call $commit))
            (func $stop (param $id i64) (result i32)
                (call $stop_raw (local.get $id) (i64.const 0) (i32.const 0)
                    (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 0)))
            (func $expect (param i32) (if (i32.eqz (local.get 0)) (then unreachable)))
            (func (export "mir_start") (param f32 f32 f32 i32 i32) {start})
            (func (export "mir_fixed_update") (param f32 f32 f32 i32) {update}))"#));
        project
    }

    fn tween_targets(world: &Runtime) -> [bool; 2] {
        [42, 43].map(|id| world.time.tween_running(&crate::time::TweenTarget::Position {
            entity: Uuid::from_u128(id),
        }))
    }

    #[test]
    fn tween_replacement_and_stop_reserve_distinct_targets_in_order() {
        for (commands, expected) in [
            ("(call $expect (call $play (i64.const 42))) (call $expect (call $stop (i64.const 42)))", [false, false]),
            ("(call $expect (call $stop (i64.const 42))) (call $expect (call $play (i64.const 43)))", [false, true]),
        ] {
            let project = tween_project(
                "(call $expect (call $play (i64.const 42)))",
                &format!("(if (local.get 3) (then {commands}))"),
            );
            for scale in [0, 1000] {
                let mut world = Runtime::new(&project).unwrap();
                world.step(1. / 60., Input::default());
                assert_eq!(tween_targets(&world), [true, false]);
                world.time.set_scale(scale);
                world.step(1. / 60., Input { jump: true, ..Default::default() });
                assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
                assert_eq!(tween_targets(&world), expected);
            }
        }
    }

    #[test]
    fn tween_reactivated_at_zero_scale_uses_its_selected_clock_on_replay() {
        for real in [0, 1] {
            let project = tween_project(
                "(call $expect (call $play (i64.const 42)))",
                &format!("(if (local.get 3) (then
                    (call $expect (call $stop (i64.const 42)))
                    (call $expect (call $play_timed (i64.const 43) (i32.const {real})))))"),
            );
            let run = || {
                let mut world = Runtime::new(&project).unwrap();
                world.step(1. / 60., Input::default());
                world.time.set_scale(0);
                world.step(1. / 60., Input { jump: true, ..Default::default() });
                world.step(1. / 60., Input::default());
                assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
                assert_eq!(tween_targets(&world), [false, true]);
                assert_eq!(logged(&world, Uuid::from_u128(43)) > 0., real == 1);
                checkpoint::state_hash(&world).unwrap()
            };
            assert_eq!(run(), run());
        }
    }

    #[test]
    fn tween_callback_budget_and_traps_restore_prior_callbacks() {
        let play = "(call $expect (call $play (i64.const 42)))";
        for (count, trap) in [(64, false), (65, false), (2, true)] {
            // mir_start has reserved B, but B was not running at callback entry.
            let commands = format!("(call $expect (i32.eqz (call $stop (i64.const 43)))) {} {}",
                play.repeat(count - 1), if trap { "unreachable" } else { "" });
            let project = tween_project("(call $expect (call $play (i64.const 43)))", &commands);
            let mut world = Runtime::new(&project).unwrap();
            world.step(1. / 60., Input::default());
            if count == 64 {
                assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
                assert_eq!(tween_targets(&world), [true, false]);
            } else {
                assert_eq!(tween_targets(&world), [false, true]);
                assert_eq!(world.diagnostics.len(), 1);
                if count == 65 {
                    assert!(world.diagnostics[0].message.contains("at most 64"));
                }
            }
        }
    }

    #[test]
    fn tween_full_target_capacity_refuses_only_new_targets_once_per_scene() {
        let project = tween_project("", r#"
            (call $expect (call $play (i64.const 42)))
            (call $expect (i32.eqz (call $play (i64.const 43))))
            (call $expect (call $play (i64.const 42)))"#);
        let mut world = Runtime::new(&project).unwrap();
        for _ in 0..3 {
            world.step(1. / 60., Input::default());
            assert_eq!(tween_targets(&world), [true, false]);
        }
        assert_eq!(world.diagnostics.len(), 1);
        assert_eq!(world.diagnostics[0].file, "time");
    }

    fn install(project: &mut Project, wat: &str) {
        project
            .scripts
            .insert(PATH.into(), "// Rust test script".into());
        project
            .rust_modules
            .insert(PATH.into(), STANDARD.encode(wat::parse_str(wat).unwrap()));
    }

    #[test]
    fn structured_field_writes_apply_in_order_or_roll_back_together() {
        let mut project = Project::new("Component fields".into(), "empty").unwrap();
        project.components.insert("Data".into(), serde_json::from_value(serde_json::json!({
            "fields": {
                "text": {"type": "string", "default": ""},
                "items": {"type": "list", "item": {"type": "number"}, "max": 3}
            }
        })).unwrap());
        let mut actor = Entity::empty("Actor", [0.; 3]);
        actor.script = Some(PATH.into());
        let mut target = Entity::empty("Target", [0.; 3]);
        target.id = Uuid::from_u128(42);
        target.components = serde_json::from_value(serde_json::json!({
            "Data": {"text": "old", "items": []}
        })).unwrap();
        project.scene.entities = vec![actor, target];
        install(&mut project, r#"(module
            (import "mir_v2" "set_field_text" (func $text (param i64 i64 i32 i32 i32 i32 i32 i32 i32)))
            (import "mir_v2" "set_field_list_len" (func $resize (param i64 i64 i32 i32 i32 i32 i32)))
            (import "mir_v2" "set_field_list_number" (func $number (param i64 i64 i32 i32 i32 i32 i32 f64)))
            (import "mir_v2" "field_list_len" (func $len (param i64 i64 i32 i32 i32 i32) (result i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "Datatextitemsnewbad")
            (func (export "mir_fixed_update") (param f32 f32 f32 i32)
                (if (i32.and (local.get 3) (i32.const 1))
                    (then
                        (call $text (i64.const 42) (i64.const 0) (i32.const 0) (i32.const 4) (i32.const 4) (i32.const 4) (i32.const -1) (i32.const 16) (i32.const 3))
                        (call $resize (i64.const 42) (i64.const 0) (i32.const 0) (i32.const 4) (i32.const 8) (i32.const 5) (i32.const 1))
                        (call $number (i64.const 42) (i64.const 0) (i32.const 0) (i32.const 4) (i32.const 8) (i32.const 5) (i32.const 1) (f64.const 99)))
                    (else
                        (call $text (i64.const 42) (i64.const 0) (i32.const 0) (i32.const 4) (i32.const 4) (i32.const 4) (i32.const -1) (i32.const 13) (i32.const 3))
                        (call $resize (i64.const 42) (i64.const 0) (i32.const 0) (i32.const 4) (i32.const 8) (i32.const 5) (i32.const 2))
                        (if (i32.ne (call $len (i64.const 42) (i64.const 0) (i32.const 0) (i32.const 4) (i32.const 8) (i32.const 5)) (i32.const 0))
                            (then unreachable))
                        (call $number (i64.const 42) (i64.const 0) (i32.const 0) (i32.const 4) (i32.const 8) (i32.const 5) (i32.const 1) (f64.const 7)))))
        )"#);
        let mut runtime = Runtime::new(&project).unwrap();
        runtime.step(1. / 60., Input::default());
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
        let frame = runtime.snapshot();
        let data = &frame.entities[1].components["Data"];
        assert_eq!(data["text"], "new");
        assert_eq!(data["items"], serde_json::json!([0.0, 7.0]));

        runtime.step(1. / 60., Input { jump: true, ..Default::default() });
        assert_eq!(&runtime.snapshot().entities[1].components["Data"], data);
        assert!(runtime.diagnostics.iter().any(|d| d.message.contains("no list entry at 1")));
    }

    const ACTOR: &str = r#"(module
        (import "mir_v1" "move_by" (func $move (param f32 f32 f32)))
        (import "mir_v1" "state" (func $get (param i32) (result f64)))
        (import "mir_v1" "set_state" (func $set (param i32 f64)))
        (func (export "mir_fixed_update") (param f32 f32 f32 i32) (local $n f64)
            (local.set $n (f64.add (call $get (i32.const 0)) (f64.const 1)))
            (call $set (i32.const 0) (local.get $n))
            (call $move (f32.demote_f64 (local.get $n)) (f32.const 0) (f32.const 0))
            (if (i32.and (local.get 3) (i32.const 4)) (then unreachable))))"#;

    #[test]
    fn rust_entity_state_resets_on_new_world_and_a_trap_discards_only_its_commands() {
        let mut project = Project::new("Actors".into(), "empty").unwrap();
        project.settings.bindings.add("interact").unwrap();
        for name in ["First", "Second"] {
            let mut entity = Entity::sprite(name, [0.; 3], [1.; 3], [1.; 4]);
            entity.script = Some(PATH.into());
            project.scene.entities.push(entity);
        }
        install(&mut project, ACTOR);
        project.flow.start = Some(project.scene.id);
        assert!(validate_scripts(&project).is_empty());
        let mut world = Runtime::from_current_scene(&project).unwrap();
        for _ in 0..2 {
            world.step(
                1. / 60.,
                Input {
                    actions: vec!["interact".into()],
                    ..Default::default()
                },
            );
            assert_eq!(world.events.current().len(), 1);
            for (_, _, instance) in &world.instances {
                let frame = instance.script.frame();
                assert!(frame.actions.is_empty() && frame.events.is_empty());
            }
            world.step(
                1. / 60.,
                Input {
                    clicked_button: Some(project.scene.entities[0].id),
                    ..Default::default()
                },
            );
            world.step(1. / 60., Input::default());
            let frame = world.snapshot();
            assert_eq!(frame.entities[0].transform.position[0], 1.);
            assert_eq!(frame.entities[1].transform.position[0], 6.);
            assert_eq!(world.diagnostics.len(), 1);
            assert_eq!(world.diagnostics[0].entity, Some(frame.entities[0].id));
            assert_eq!(world.diagnostics[0].file, PATH);
            world.enter_scene(project.scene.id, None).unwrap();
        }
    }

    #[test]
    fn read_only_system_receives_the_custom_event_and_reads_the_latest_value() {
        let mut project = super::super::tests::custom_project();
        project.settings.bindings.add("interact").unwrap();
        // An earlier system increments Speed. This system reads it without
        // importing any writes or the separate `action` function.
        project.systems[1].script = PATH.into();
        install(
            &mut project,
            r#"(module
            (import "mir_v1" "event_action" (func $event (param i32 i32 i32) (result i32)))
            (import "mir_v1" "number" (func $number (param i32 i32 i32 i32) (result f64)))
            (import "mir_v1" "move_by" (func $move (param f32 f32 f32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "Speedvalueinteract")
            (func (export "mir_update") (param f32 f32 f32 i32)
                (if (i32.eq (call $event (i32.const 0) (i32.const 10) (i32.const 8)) (i32.const 1)) (then
                    (call $move
                        (f32.demote_f64 (call $number (i32.const 0) (i32.const 5) (i32.const 5) (i32.const 5)))
                        (f32.const 0) (f32.const 0))))))"#,
        );

        let mut runtime = Runtime::new(&project).unwrap();
        let start_x = project.scene.entities[0].transform.position[0];
        runtime.step(
            1. / 60.,
            Input {
                actions: vec!["interact".into()],
                ..Default::default()
            },
        );
        runtime.step(1. / 60., Input::default());

        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
        let snapshot = runtime.snapshot();
        assert_eq!(snapshot.entities[0].transform.position[0], start_x + 3.0);
        assert_eq!(snapshot.entities[0].components["Speed"]["value"], 4.0);
    }

    #[test]
    fn rust_membership_edits_refresh_warm_queries_and_traps_restore_the_old_values() {
        let mut project = super::super::tests::custom_project();
        let wat = r#"(module
            (import "mir_v1" "add_component" (func $add (param i32 i32)))
            (import "mir_v1" "remove_component" (func $remove (param i32 i32)))
            (import "mir_v1" "has_component" (func $has (param i32 i32) (result i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "SpeedCharge")
            (func (export "mir_update") (param f32 f32 f32 i32)
                (if (i32.and (local.get 3) (i32.const 1)) (then
                    (call $remove (i32.const 0) (i32.const 5))
                    (call $add (i32.const 5) (i32.const 6))
                    (if (i32.eqz (call $has (i32.const 5) (i32.const 6))) (then unreachable))
                    (if (i32.and (local.get 3) (i32.const 4)) (then unreachable))))))"#;
        install(&mut project, wat);
        let charge = project.components["Speed"].clone();
        project.components.insert("Charge".into(), charge);
        project.systems[0].script = PATH.into();
        let charge_path = "scripts/charge.rs";
        super::super::tests::install_callback(&mut project, charge_path, "mir_update", "Chargevalue",
            "(call $set (i32.const 0) (i32.const 6) (i32.const 6) (i32.const 5)
                (f64.add (call $get (i32.const 0) (i32.const 6) (i32.const 6) (i32.const 5)) (f64.const 3)))");
        project.systems.push(SystemDefinition {
            name: "ChargeTick".into(),
            script: charge_path.into(),
            query: vec!["Charge".into()],
            enabled: true,
            while_paused: false,
        });
        for trap in [false, true] {
            let mut world = Runtime::new(&project).unwrap();
            world.step(1. / 60., Input::default());
            let id = project.scene.entities[0].id;
            world.step(
                1. / 60.,
                Input {
                    jump: true,
                    clicked_button: trap.then_some(id),
                    ..Default::default()
                },
            );
            let fields = &world.snapshot().entities[0].components;
            if trap {
                assert_eq!(fields["Speed"]["value"], 2.0);
                assert!(!fields.contains_key("Charge"));
                assert_eq!(world.diagnostics.len(), 1);
            } else {
                assert!(!fields.contains_key("Speed"));
                assert_eq!(fields["Charge"]["value"], 5.0);
                assert!(world.diagnostics.is_empty());
            }
        }
    }

    const SYSTEM: &str = r#"(module
        (import "mir_v1" "move_by" (func $move (param f32 f32 f32)))
        (import "mir_v1" "number" (func $get (param i32 i32 i32 i32) (result f64)))
        (import "mir_v1" "set_number" (func $set (param i32 i32 i32 i32 f64)))
        (memory (export "memory") 1)
        (data (i32.const 0) "Speedvalue")
        (func (export "mir_update") (param f32 f32 f32 i32) (local $n f64)
            (local.set $n (call $get (i32.const 0) (i32.const 5) (i32.const 5) (i32.const 5)))
            (call $set (i32.const 0) (i32.const 5) (i32.const 5) (i32.const 5) (f64.mul (local.get $n) (f64.const 2)))
            (call $move (f32.const 1) (f32.const 0) (f32.const 0))
            (if (i32.and (local.get 3) (i32.const 4)) (then unreachable))))"#;

    #[test]
    fn systems_commit_in_order_and_roll_back_fields_and_commands_together() {
        let mut project = super::super::tests::custom_project();
        install(&mut project, SYSTEM);
        project.systems.insert(
            1,
            SystemDefinition {
                name: "Double".into(),
                script: PATH.into(),
                query: vec!["Speed".into()],
                enabled: true,
                while_paused: false,
            },
        );
        let id = project.scene.entities[0].id;
        let starting_x = project.scene.entities[0].transform.position[0];
        let mut world = Runtime::new(&project).unwrap();
        world.step(1. / 60., Input::default());
        let first = &world.snapshot().entities[0];
        assert_eq!(first.components["Speed"]["value"], 6.);
        assert!((first.transform.position[0] - (starting_x + 1. + 6. / 60.)).abs() < 1e-5);
        world.step(
            1. / 60.,
            Input {
                clicked_button: Some(id),
                ..Default::default()
            },
        );
        let second = &world.snapshot().entities[0];
        assert_eq!(second.components["Speed"]["value"], 7.);
        assert!(
            (second.transform.position[0] - first.transform.position[0] - 7. / 60.).abs() < 1e-5
        );
        assert_eq!(world.diagnostics.len(), 1);
        assert_eq!(world.diagnostics[0].file, PATH);

        project.scene.entities[0].script = Some(PATH.into());
        assert!(
            validate_scripts(&project)
                .iter()
                .any(|d| d.file == PATH && d.message.contains(ENTITY_CALLBACK))
        );
    }

    use crate::runtime::events::Event;

    fn user_world(after_send: &str) -> (Runtime, Uuid) {
        let project = super::super::tests::user_event_project(after_send);
        let world = Runtime::new(&project).unwrap();
        (world, Uuid::from_u128(super::super::tests::USER_SENDER))
    }

    fn position(world: &Runtime, id: u128) -> [f32; 2] {
        let snapshot = world.snapshot();
        let entity = snapshot
            .entities
            .iter()
            .find(|entity| entity.id.as_u128() == id)
            .unwrap();
        [entity.transform.position[0], entity.transform.position[1]]
    }

    fn jump() -> Input {
        Input {
            jump: true,
            ..Default::default()
        }
    }

    #[test]
    fn script_emits_and_reads_user_event_payload() {
        use super::super::tests::{USER_BYSTANDER, USER_RECEIVER};
        let (mut world, _) = user_world("");
        world.step(1. / 60., jump());
        assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
        // Emitted this tick, so current() reports them and nobody has read them yet.
        assert_eq!(
            world
                .events
                .current()
                .iter()
                .filter(|e| matches!(e, Event::User { .. }))
                .count(),
            2
        );
        assert_eq!(position(&world, USER_RECEIVER), [0., 0.]);
        world.step(1. / 60., Input::default());
        assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
        assert_eq!(position(&world, USER_RECEIVER), [1., 1.]);
        world.step(1. / 60., Input::default());
        assert_eq!(position(&world, USER_RECEIVER), [1., 1.]);
        assert_eq!(position(&world, USER_BYSTANDER), [0., 1.]);
    }

    #[test]
    fn targeted_user_event_visible_only_to_target() {
        use super::super::tests::{USER_BYSTANDER, USER_RECEIVER};
        let (mut world, _) = user_world("");
        for _ in 0..3 {
            world.step(1. / 60., jump());
        }
        assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
        assert_eq!(position(&world, USER_RECEIVER), [2., 2.]);
        assert_eq!(position(&world, USER_BYSTANDER), [0., 2.]);
    }

    #[test]
    fn failed_callback_rolls_back_user_emits() {
        use super::super::tests::{USER_BYSTANDER, USER_RECEIVER};
        let (mut world, sender) =
            user_world("(if (i32.and (local.get 3) (i32.const 4)) (then unreachable))");
        world.step(
            1. / 60.,
            Input {
                jump: true,
                clicked_button: Some(sender),
                ..Default::default()
            },
        );
        assert_eq!(world.diagnostics.len(), 1);
        assert!(
            !world
                .events
                .current()
                .iter()
                .any(|e| matches!(e, Event::User { .. }))
        );
        world.step(1. / 60., Input::default());
        assert_eq!(position(&world, USER_RECEIVER), [0., 0.]);
        assert_eq!(position(&world, USER_BYSTANDER), [0., 0.]);
        assert_eq!(world.diagnostics.len(), 1);
    }

    fn emit_failure(body: &str) -> String {
        let (mut world, _) = user_world(body);
        world.step(1. / 60., jump());
        assert_eq!(world.diagnostics.len(), 1, "{body}");
        assert!(
            !world
                .events
                .current()
                .iter()
                .any(|e| matches!(e, Event::User { .. }))
        );
        world.diagnostics[0].message.clone()
    }

    #[test]
    fn user_event_type_mismatch_traps() {
        let s = super::super::tests::GuestStrings::new(super::super::tests::USER_STRINGS);
        let begin = format!(
            "(drop (call $begin {} (i64.const 0) (i64.const 0)))",
            s.arg("ping")
        );
        for (body, expected) in [
            (
                format!("{begin} (call $boolean {} (i32.const 1))", s.arg("number")),
                "type",
            ),
            (
                format!("{begin} (call $number {} (f64.const 1))", s.arg("label")),
                "type",
            ),
            (
                format!("{begin} (call $number {} (f64.const 1))", s.arg("hi")),
                "no field",
            ),
            (
                format!("(call $number {} (f64.const 1))", s.arg("number")),
                "Start a user event",
            ),
            (
                format!("{begin} (call $number {} (f64.const inf))", s.arg("number")),
                "finite",
            ),
        ] {
            let message = emit_failure(&body);
            assert!(message.contains(expected), "{body}: {message}");
        }
    }

    #[test]
    fn unknown_user_event_traps() {
        let s = super::super::tests::GuestStrings::new(super::super::tests::USER_STRINGS);
        let message = emit_failure(&format!(
            "(drop (call $begin {} (i64.const 0) (i64.const 0)))",
            s.arg("flag")
        ));
        assert!(message.contains("Unknown user event: flag"), "{message}");
        let mut project = super::super::tests::user_event_project("");
        project.events.clear();
        let mut world = Runtime::new(&project).unwrap();
        world.step(1. / 60., jump());
        assert!(
            world.diagnostics[0]
                .message
                .contains("Unknown user event: ping")
        );
    }

    #[test]
    fn color_and_enum_validated_at_emit() {
        let s = super::super::tests::GuestStrings::new(super::super::tests::USER_STRINGS);
        let begin = format!(
            "(drop (call $begin {} (i64.const 0) (i64.const 0)))",
            s.arg("ping")
        );
        for (body, expected) in [
            (
                format!(
                    "{begin} (call $color {} (f32.const 1.5) (f32.const 0) (f32.const 0) (f32.const 1))",
                    s.arg("tint")
                ),
                "between 0 and 1",
            ),
            (
                format!("{begin} (call $text {} {})", s.arg("mode"), s.arg("hi")),
                "not an option",
            ),
            (
                format!("{begin} (call $text {} {})", s.arg("chime"), s.arg("hi")),
                "sound",
            ),
            (
                format!(
                    "{begin} (call $id {} (i64.const 1) (i64.const 0))",
                    s.arg("label")
                ),
                "type",
            ),
        ] {
            let message = emit_failure(&body);
            assert!(message.contains(expected), "{body}: {message}");
        }
    }

    // ---- mir_v2 -------------------------------------------------------------------------

    pub(in crate::runtime) fn halves(id: Uuid) -> (i64, i64) {
        let id = id.as_u128();
        (id as u64 as i64, (id >> 64) as u64 as i64)
    }

    /// A module whose `$log` sets `log.x = log.x * 10 + k` through `mir_v2`, so the log
    /// entity's position records which callbacks ran in which order. `exports` are
    /// `(export, body)`; lifecycle exports get `$event`, every export gets `$flags`.
    pub(in crate::runtime) fn v2_module(
        log: Uuid,
        imports: &str,
        data: &str,
        exports: &[(&str, &str)],
    ) -> String {
        let (lo, hi) = halves(log);
        let funcs: String = exports
            .iter()
            .map(|(name, body)| {
                let event = if name.starts_with("mir_") && !matches!(*name, "mir_update" | "mir_fixed_update") {
                    "(param $event i32)"
                } else {
                    ""
                };
                format!(
                    r#"(func (export "{name}") (param $x f32) (param $y f32) (param $dt f32) (param $flags i32) {event} {body})"#
                )
            })
            .collect();
        format!(
            r#"(module
            (import "mir_v2" "position" (func $pos (param i64 i64 i32) (result f32)))
            (import "mir_v2" "set_position" (func $set (param i64 i64 f32 f32 f32)))
            {imports}
            (memory (export "memory") 1)
            (data (i32.const 0) "{data}")
            (func $log (param $k f32)
                (call $set (i64.const {lo}) (i64.const {hi})
                    (f32.add (f32.mul (call $pos (i64.const {lo}) (i64.const {hi}) (i32.const 0)) (f32.const 10)) (local.get $k))
                    (f32.const 0) (f32.const 0)))
            {funcs})"#
        )
    }

    pub(in crate::runtime) fn logged(world: &Runtime, log: Uuid) -> f32 {
        world
            .transforms
            .get(world.entity_handle(log).unwrap())
            .unwrap()
            .position[0]
    }

    pub(in crate::runtime) fn scripted(
        project: &mut Project,
        name: &str,
        path: &str,
        module: &str,
    ) -> Uuid {
        let mut entity = Entity::sprite(name, [0.; 3], [0.5, 0.5, 1.], [1.; 4]);
        entity.script = Some(path.into());
        let id = entity.id;
        project.scene.entities.push(entity);
        super::super::tests::install_module(project, path, module);
        id
    }

    pub(in crate::runtime) fn system(
        project: &mut Project,
        name: &str,
        path: &str,
        query: &[&str],
        module: &str,
    ) {
        super::super::tests::install_module(project, path, module);
        let query = if query.is_empty() {
            project
                .components
                .entry("Marker".into())
                .or_insert(ComponentDefinition {
                    fields: BTreeMap::new(),
                });
            &["Marker"][..]
        } else {
            query
        };
        project.systems.push(SystemDefinition {
            name: name.into(),
            script: path.into(),
            query: query.iter().map(|q| q.to_string()).collect(),
            enabled: true,
            while_paused: false,
        });
    }

    pub(in crate::runtime) fn log_project(name: &str) -> (Project, Uuid) {
        let mut project = Project::new(name.into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let log = Entity::empty("Log", [0.; 3]);
        let id = log.id;
        project.scene.entities.push(log);
        (project, id)
    }

    fn click(id: Uuid) -> Input {
        Input {
            clicked_button: Some(id),
            ..Default::default()
        }
    }

    #[test]
    fn on_start_runs_systems_then_entities_once_per_world() {
        let (mut project, log) = log_project("Lifecycle");
        let start = |k: u32| {
            v2_module(
                log,
                "",
                "",
                &[("mir_start", &format!("(call $log (f32.const {k}))"))],
            )
        };
        system(&mut project, "First", "scripts/a.rs", &[], &start(1));
        system(&mut project, "Second", "scripts/b.rs", &[], &start(2));
        scripted(&mut project, "One", "scripts/c.rs", &start(3));
        scripted(&mut project, "Two", "scripts/d.rs", &start(4));
        project.flow.start = Some(project.scene.id);
        assert!(
            validate_scripts(&project).is_empty(),
            "{:?}",
            validate_scripts(&project)
        );
        let mut world = Runtime::new(&project).unwrap();
        assert_eq!(logged(&world, log), 0.);
        world.step(1. / 60., Input::default());
        assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
        assert_eq!(logged(&world, log), 1234.);
        world.step(1. / 60., Input::default());
        assert_eq!(logged(&world, log), 1234.);
        world.enter_scene(project.scene.id, None).unwrap();
        assert_eq!(logged(&world, log), 0.);
        world.step(1. / 60., Input::default());
        assert_eq!(logged(&world, log), 1234.);
    }

    #[test]
    fn a_world_entered_paused_starts_only_marked_systems_and_stops_only_started_ones() {
        let (mut project, log) = log_project("PausedStart");
        // `on_stop` keeps only session writes, so it records itself in a game variable.
        let stopped = [Uuid::from_u128(81), Uuid::from_u128(82)];
        for (id, name) in stopped.iter().zip(["menu_stopped", "plain_stopped"]) {
            project.settings.game_variables.insert(
                *id,
                crate::gameplay::Variable {
                    name: name.into(),
                    initial: 0.,
                },
            );
        }
        let module = |start: u32, stop: Uuid| {
            let (lo, hi) = halves(stop);
            v2_module(
                log,
                r#"(import "mir_v1" "game_set_variable" (func $var (param i64 i64 f64)))"#,
                "",
                &[
                    ("mir_start", &format!("(call $log (f32.const {start}))")),
                    (
                        "mir_stop",
                        &format!("(call $var (i64.const {lo}) (i64.const {hi}) (f64.const 1))"),
                    ),
                ],
            )
        };
        system(
            &mut project,
            "Menu",
            "scripts/menu.rs",
            &[],
            &module(1, stopped[0]),
        );
        project.systems.last_mut().unwrap().while_paused = true;
        system(
            &mut project,
            "Plain",
            "scripts/plain.rs",
            &[],
            &module(3, stopped[1]),
        );
        project.flow.start = Some(project.scene.id);
        assert!(
            validate_scripts(&project).is_empty(),
            "{:?}",
            validate_scripts(&project)
        );
        let paused_world = || {
            let mut world = Runtime::new(&project).unwrap();
            world.apply_gameplay_command(crate::gameplay::Command::SetPaused { paused: true });
            world.step(1. / 60., Input::default());
            assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
            world
        };
        // The marked system starts while paused, before any of its other callbacks.
        let mut world = paused_world();
        assert_eq!(logged(&world, log), 1.);
        // A system that never started does not stop.
        world.run_stop_pass(false);
        world.deliver_stop_reports();
        assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
        assert_eq!(world.game_variable(stopped[0]), Some(1.));
        assert_eq!(world.game_variable(stopped[1]), Some(0.));
        // The other system starts in the first tick after the resume.
        let mut world = paused_world();
        world.apply_gameplay_command(crate::gameplay::Command::SetPaused { paused: false });
        world.step(1. / 60., Input::default());
        assert_eq!(logged(&world, log), 13.);
        world.step(1. / 60., Input::default());
        assert_eq!(logged(&world, log), 13.);
    }

    #[test]
    fn on_stop_keeps_session_writes_and_user_events_and_drops_everything_else() {
        let (mut project, log) = log_project("Stop");
        let score = Uuid::from_u128(77);
        project.settings.game_variables.insert(
            score,
            crate::gameplay::Variable {
                name: "score".into(),
                initial: 0.,
            },
        );
        project.events.insert(
            "ping".into(),
            serde_json::from_value(serde_json::json!({"fields": {}})).unwrap(),
        );
        let (lo, hi) = halves(score);
        let module = v2_module(
            log,
            r#"(import "mir_v1" "game_set_variable" (func $var (param i64 i64 f64)))
               (import "mir_v1" "user_event_begin" (func $begin (param i32 i32 i64 i64) (result i32)))
               (import "mir_v1" "user_event_send" (func $send (result i32)))"#,
            "ping",
            &[(
                "mir_stop",
                &format!(
                    "(call $var (i64.const {lo}) (i64.const {hi}) (f64.const 5))
                     (call $log (f32.const 9))
                     (drop (call $begin (i32.const 0) (i32.const 4) (i64.const 0) (i64.const 0)))
                     (drop (call $send))"
                ),
            )],
        );
        scripted(&mut project, "Keeper", "scripts/keeper.rs", &module);
        let next = Project::new("Next".into(), "empty").unwrap().scene;
        let next_id = next.id;
        project.flow.start = Some(project.scene.id);
        project.flow.scenes.push(next);
        let mut world = Runtime::new(&project).unwrap();
        world.step(1. / 60., Input::default());
        world.run_stop_pass(false);
        world.deliver_stop_reports();
        assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
        assert_eq!(world.game_variable(score), Some(5.));
        assert_eq!(logged(&world, log), 0.);
        assert!(world.gameplay.commands.is_empty());
        // Its user events wait for the next world's first tick (1.6).
        world.events.publish_user();
        assert!(
            world
                .events
                .current()
                .iter()
                .any(|e| matches!(e, Event::User { .. }))
        );

        let mut world = Runtime::new(&project).unwrap();
        world.step(1. / 60., Input::default());
        world.enter_scene(next_id, None).unwrap();
        assert_eq!(world.game_variable(score), Some(5.));
        assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
    }

    #[test]
    fn on_event_reaches_targets_entities_and_every_system_the_next_tick() {
        let mut project = super::super::tests::user_event_project("");
        let log = Entity::empty("Log", [0.; 3]);
        let log_id = log.id;
        let system_log = Entity::empty("System log", [0.; 3]);
        let system_log_id = system_log.id;
        project.scene.entities.extend([log, system_log]);
        let listen = |log| {
            v2_module(
                log,
                r#"(import "mir_v1" "event_user_is" (func $is (param i32 i32 i32) (result i32)))"#,
                "ping",
                &[(
                    "mir_event",
                    "(if (i32.ne (call $is (local.get $event) (i32.const 0) (i32.const 4)) (i32.const 1))
                        (then unreachable))
                     (call $log (f32.const 1))",
                )],
            )
        };
        scripted(
            &mut project,
            "Listener",
            "scripts/listener.rs",
            &listen(log_id),
        );
        system(
            &mut project,
            "Hub",
            "scripts/hub.rs",
            &[],
            &listen(system_log_id),
        );
        let mut world = Runtime::new(&project).unwrap();
        world.step(1. / 60., jump());
        assert_eq!(logged(&world, log_id), 0.);
        world.step(1. / 60., Input::default());
        assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
        // The listener is not the target, so it hears only the broadcast; the system hears both.
        assert_eq!(logged(&world, log_id), 1.);
        assert_eq!(logged(&world, system_log_id), 11.);
        world.step(1. / 60., Input::default());
        assert_eq!(logged(&world, log_id), 1.);
    }

    #[test]
    fn trap_diagnostics_end_the_quoted_error_with_one_period() {
        assert_eq!(sentence_end("Script state slots range from 0 to 31."), "");
        assert_eq!(sentence_end("wasm trap: unreachable"), ".");
    }

    #[test]
    fn a_refused_spawn_reaches_every_on_event_the_next_tick() {
        let (mut project, log) = log_project("Refusals");
        let system_log = Entity::empty("System log", [0.; 3]);
        let system_log_id = system_log.id;
        project.scene.entities.push(system_log);
        // The project has no such prefab, so every spawn is refused with `UnknownPrefab`.
        let (lo, hi) = halves(Uuid::from_u128(7));
        let spawner = v2_module(
            log,
            r#"(import "mir_v2" "spawn" (func $spawn (param i64 i64 f32 f32 f32 f32 f32) (result i32)))"#,
            "",
            &[
                (
                    "mir_fixed_update",
                    &format!(
                        "(drop (call $spawn (i64.const {lo}) (i64.const {hi}) (f32.const 0) (f32.const 0) (f32.const 0) (f32.const nan) (f32.const nan)))"
                    ),
                ),
                ("mir_event", "(call $log (f32.const 1))"),
            ],
        );
        scripted(&mut project, "Spawner", "scripts/spawner.rs", &spawner);
        let listener = v2_module(system_log_id, "", "", &[("mir_event", "(call $log (f32.const 1))")]);
        system(&mut project, "Hub", "scripts/hub.rs", &[], &listener);
        let mut world = Runtime::new(&project).unwrap();
        world.step(1. / 60., Input::default());
        assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
        assert!(world.events.current().iter().any(|e| matches!(
            e,
            Event::SpawnRejected {
                reason: events::SpawnRejection::UnknownPrefab,
                ..
            }
        )));
        assert_eq!((logged(&world, log), logged(&world, system_log_id)), (0., 0.));
        world.step(1. / 60., Input::default());
        assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
        // The event names no requester, so the entity and the system both hear it.
        assert_eq!((logged(&world, log), logged(&world, system_log_id)), (1., 1.));
    }

    fn body(project: &mut Project, name: &str, x: f32, kind: BodyKind, velocity: [f32; 2]) -> Uuid {
        let size = if kind == BodyKind::Static {
            [0.2, 4., 1.]
        } else {
            [0.2, 0.2, 1.]
        };
        let mut entity = Entity::sprite(name, [x, 0., 0.], size, [1.; 4]);
        entity.body = Some(crate::Body {
            kind,
            gravity: 0.,
            initial_velocity: velocity,
            ..Default::default()
        });
        let id = entity.id;
        project.scene.entities.push(entity);
        id
    }

    #[test]
    fn on_collision_runs_for_pair_members_the_tick_after_contact() {
        let (mut project, log) = log_project("Collisions");
        let wall = body(&mut project, "Wall", 1., BodyKind::Static, [0.; 2]);
        let mover = body(&mut project, "Mover", 0., BodyKind::Dynamic, [10., 0.]);
        let other_wall = body(&mut project, "Far wall", 21., BodyKind::Static, [0.; 2]);
        let other = body(&mut project, "Far mover", 20., BodyKind::Dynamic, [10., 0.]);
        let module = |k: u32| {
            v2_module(
                log,
                "",
                "",
                &[("mir_collision", &format!("(call $log (f32.const {k}))"))],
            )
        };
        super::super::tests::install_module(&mut project, "scripts/hit.rs", &module(1));
        super::super::tests::install_module(&mut project, "scripts/watch.rs", &module(2));
        for entity in &mut project.scene.entities {
            if entity.id == mover {
                entity.script = Some("scripts/hit.rs".into());
            }
        }
        scripted(&mut project, "Bystander", "scripts/watch.rs", &module(2));
        let mut world = Runtime::new(&project).unwrap();
        let mut contact_tick = None;
        for tick in 0..12 {
            world.step(1. / 60., Input::default());
            let collisions: Vec<_> = world
                .events
                .current()
                .iter()
                .filter_map(|event| match *event {
                    Event::Collision {
                        entities,
                        entered: true,
                        ..
                    } => Some(entities),
                    _ => None,
                })
                .collect();
            if !collisions.is_empty() {
                assert_eq!(collisions, vec![[mover.min(wall), mover.max(wall)]]);
                assert!(
                    !collisions
                        .iter()
                        .flatten()
                        .any(|id| [other, other_wall].contains(id))
                );
                assert_eq!(logged(&world, log), 0.);
                contact_tick = Some(tick);
                world.step(1. / 60., Input::default());
                break;
            }
        }
        assert!(contact_tick.is_some());
        assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
        assert_eq!(logged(&world, log), 1.);
    }

    #[test]
    fn on_sensor_runs_for_the_sensor_and_the_entrant() {
        let (mut project, log) = log_project("Sensors");
        let module = |k: u32| {
            v2_module(
                log,
                "",
                "",
                &[("mir_sensor", &format!("(call $log (f32.const {k}))"))],
            )
        };
        let sensor = scripted(&mut project, "Sensor", "scripts/sensor.rs", &module(1));
        scripted(&mut project, "Entrant", "scripts/entrant.rs", &module(2));
        let bystander = scripted(&mut project, "Bystander", "scripts/away.rs", &module(3));
        for entity in &mut project.scene.entities {
            if entity.id == sensor {
                entity.gameplay.sensor = Some(crate::gameplay::Sensor {
                    size: [1.; 2],
                    mask: u32::MAX,
                });
                entity.visual = None;
            }
            if entity.id == bystander {
                entity.transform.position = [50., 0., 0.];
            }
            if entity.name == "Log" {
                entity.transform.position = [0., 90., 0.];
            }
        }
        let mut world = Runtime::new(&project).unwrap();
        world.step(1. / 60., Input::default());
        assert!(
            world
                .events
                .current()
                .iter()
                .any(|e| matches!(e, Event::Sensor { entered: true, .. }))
        );
        world.step(1. / 60., Input::default());
        assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
        assert_eq!(logged(&world, log), 12.);
    }

    /// Logs 1, then traps when the entity's button is clicked.
    fn trapping(log: Uuid) -> String {
        v2_module(
            log,
            r#"(import "mir_v1" "user_event_begin" (func $begin (param i32 i32 i64 i64) (result i32)))
               (import "mir_v1" "user_event_send" (func $send (result i32)))"#,
            "ping",
            &[(
                "mir_fixed_update",
                "(call $log (f32.const 1))
                 (drop (call $begin (i32.const 0) (i32.const 4) (i64.const 0) (i64.const 0)))
                 (drop (call $send))
                 (if (i32.and (local.get $flags) (i32.const 4)) (then unreachable))",
            )],
        )
    }

    #[test]
    fn v2_traps_discard_the_call_and_disable_after_consecutive_failures() {
        let (mut project, log) = log_project("Traps");
        project.events.insert(
            "ping".into(),
            serde_json::from_value(serde_json::json!({"fields": {}})).unwrap(),
        );
        let actor = scripted(&mut project, "Actor", "scripts/actor.rs", &trapping(log));
        let mut world = Runtime::new(&project).unwrap();
        world.step(1. / 60., click(actor));
        assert_eq!(logged(&world, log), 0.);
        assert!(
            !world
                .events
                .current()
                .iter()
                .any(|e| matches!(e, Event::User { .. }))
        );
        let message = &world.diagnostics[0].message;
        for part in [
            "on_fixed_update",
            "Actor",
            &actor.to_string(),
            "scripts/actor.rs",
            "1 of 3",
        ] {
            assert!(message.contains(part), "{part}: {message}");
        }
        assert_eq!(world.diagnostics[0].entity, Some(actor));
        world.step(1. / 60., click(actor));
        world.step(1. / 60., Input::default());
        assert_eq!(logged(&world, log), 1.);
        world.step(1. / 60., click(actor));
        world.step(1. / 60., click(actor));
        assert_eq!(world.diagnostics.len(), 4);
        world.step(1. / 60., click(actor));
        assert_eq!(world.diagnostics.len(), 6);
        assert!(
            world.diagnostics[5]
                .message
                .contains("disabled after 3 consecutive traps")
        );
        world.step(1. / 60., Input::default());
        world.step(1. / 60., click(actor));
        assert_eq!(world.diagnostics.len(), 6);
        assert_eq!(logged(&world, log), 1.);

        let mut raised = project.clone();
        raised.settings.script_limits.consecutive_traps = 1;
        let mut world = Runtime::new(&raised).unwrap();
        world.step(1. / 60., click(actor));
        assert_eq!(world.diagnostics.len(), 2);
    }

    #[test]
    fn v1_traps_still_disable_on_the_first_failure_with_the_raw_message() {
        let mut project = Project::new("Legacy".into(), "empty").unwrap();
        let mut entity = Entity::sprite("Legacy", [0.; 3], [1.; 3], [1.; 4]);
        entity.script = Some(PATH.into());
        let id = entity.id;
        project.scene.entities.push(entity);
        install(&mut project, ACTOR);
        let mut world = Runtime::new(&project).unwrap();
        world.step(1. / 60., click(id));
        world.step(1. / 60., Input::default());
        assert_eq!(world.diagnostics.len(), 1);
        assert!(!world.diagnostics[0].message.contains("consecutive"));
        assert!(!world.instances[0].2.enabled);
    }

    #[test]
    fn a_failed_v2_system_match_continues_with_the_next_match() {
        let (mut project, log) = log_project("System traps");
        project.components.insert(
            "Tagged".into(),
            ComponentDefinition {
                fields: BTreeMap::new(),
            },
        );
        let mut ids = Vec::new();
        for name in ["A", "B"] {
            let mut entity = Entity::empty(name, [0.; 3]);
            entity.components.insert("Tagged".into(), BTreeMap::new());
            ids.push(entity.id);
            project.scene.entities.push(entity);
        }
        let module = v2_module(
            log,
            "",
            "",
            &[(
                "mir_update",
                "(if (i32.and (local.get $flags) (i32.const 4)) (then unreachable)) (call $log (f32.const 1))",
            )],
        );
        system(
            &mut project,
            "Tags",
            "scripts/tags.rs",
            &["Tagged"],
            &module,
        );
        let mut world = Runtime::new(&project).unwrap();
        world.step(1. / 60., click(ids[0]));
        assert_eq!(logged(&world, log), 1.);
        assert_eq!(world.diagnostics.len(), 1);
        assert!(
            world.diagnostics[0]
                .message
                .starts_with("System Tags: on_update trapped on entity A")
        );
        assert!(world.systems[0].enabled);
        // B's successful calls in the same ticks do not end A's run of failures.
        world.step(1. / 60., click(ids[0]));
        world.step(1. / 60., click(ids[0]));
        assert!(!world.systems[0].enabled, "{:?}", world.diagnostics);
    }

    #[test]
    fn a_succeeding_callback_does_not_end_another_callbacks_run_of_traps() {
        let (mut project, log) = log_project("Callback traps");
        project.events.insert(
            "ping".into(),
            serde_json::from_value(serde_json::json!({"fields": {}})).unwrap(),
        );
        scripted(&mut project, "Pinger", "scripts/pinger.rs", &trapping(log));
        let module = v2_module(
            log,
            "",
            "",
            &[("mir_fixed_update", "unreachable"), ("mir_event", "")],
        );
        scripted(&mut project, "Actor", "scripts/actor.rs", &module);
        let mut world = Runtime::new(&project).unwrap();
        for _ in 0..3 {
            world.step(1. / 60., Input::default());
        }
        assert!(world.instances[0].2.enabled);
        assert!(!world.instances[1].2.enabled, "{:?}", world.diagnostics);
        assert!(
            world
                .diagnostics
                .last()
                .unwrap()
                .message
                .contains("disabled after 3 consecutive traps")
        );
    }

    #[test]
    fn a_failed_v2_call_restores_the_stack_pointer_and_state_slots() {
        let (mut project, log) = log_project("Trap rollback");
        let module = v2_module(
            log,
            r#"(import "mir_v1" "state" (func $state (param i32) (result f64)))
               (import "mir_v1" "set_state" (func $set_state (param i32 f64)))
               (global $sp (export "__stack_pointer") (mut i32) (i32.const 65536))"#,
            "",
            &[(
                "mir_fixed_update",
                "(global.set $sp (i32.sub (global.get $sp) (i32.const 4096)))
                 (if (i32.and (local.get $flags) (i32.const 4)) (then
                    (call $set_state (i32.const 0) (f64.const 5))
                    unreachable))
                 (global.set $sp (i32.add (global.get $sp) (i32.const 4096)))
                 (call $log (f32.add
                    (f32.mul (f32.convert_i32_s (i32.div_s (global.get $sp) (i32.const 4096))) (f32.const 10))
                    (f32.demote_f64 (call $state (i32.const 0)))))",
            )],
        );
        let actor = scripted(&mut project, "Actor", "scripts/actor.rs", &module);
        let mut world = Runtime::new(&project).unwrap();
        world.step(1. / 60., click(actor));
        world.step(1. / 60., Input::default());
        assert_eq!(world.diagnostics.len(), 1);
        // A leaked frame would log 15 for the stack pointer, a kept slot 5 for the state.
        assert_eq!(logged(&world, log), 160.);
    }

    #[test]
    fn trap_diagnostics_stop_at_the_report_limit() {
        let (mut project, log) = log_project("Trap reports");
        let module = v2_module(
            log,
            "",
            "",
            &[(
                "mir_fixed_update",
                "(if (i32.and (local.get $flags) (i32.const 4)) (then unreachable))",
            )],
        );
        let actor = scripted(&mut project, "Actor", "scripts/actor.rs", &module);
        let mut world = Runtime::new(&project).unwrap();
        for _ in 0..TRAP_REPORTS + 5 {
            world.step(1. / 60., click(actor));
            world.step(1. / 60., Input::default());
        }
        assert!(world.instances[0].2.enabled);
        assert_eq!(world.diagnostics.len(), TRAP_REPORTS as usize);
        assert!(world.diagnostics.last().unwrap().message.ends_with(
            "(1 of 3 consecutive traps). Further traps of this script are not reported."
        ));
    }

    #[test]
    fn kinematic_teleport_is_pathless_and_last_position_command_wins() {
        let (mut project, log) = log_project("Kinematic placement");
        project.settings.physics.version = crate::PhysicsVersion::V2;
        let mut lift = Entity::sprite("Lift", [0.; 3], [1.; 3], [1.; 4]);
        lift.script = Some(PATH.into());
        lift.body = Some(Body {
            kind: BodyKind::Kinematic,
            gravity: 0.,
            initial_velocity: [2., 0.],
            ..Default::default()
        });
        let lift_id = lift.id;
        let mut prop = Entity::sprite("Prop", [0.99, 0., 0.], [1.; 3], [1.; 4]);
        prop.body = Some(Body { gravity: 0., ..Default::default() });
        let prop_id = prop.id;
        let mut sensor = Entity::empty("Midpoint", [3., 0., 0.]);
        sensor.gameplay.sensor = Some(crate::gameplay::Sensor {
            size: [0.5, 2.],
            mask: u32::MAX,
        });
        let sensor_id = sensor.id;
        project.scene.entities.extend([lift, prop, sensor]);

        let teleport = "(call $teleport (i64.const 0) (i64.const 0) (f32.const 6) (f32.const 0) (f32.const 0))";
        let move_to = "(call $set (i64.const 0) (i64.const 0) (f32.const 6) (f32.const 0) (f32.const 0))";
        for (commands, pathless) in [
            (teleport.to_string(), true),
            (format!("{move_to} {teleport}"), true),
            (format!("{teleport} {move_to}"), false),
            (move_to.to_string(), false),
        ] {
            let module = v2_module(
                log,
                r#"(import "mir_v2" "teleport_kinematic" (func $teleport (param i64 i64 f32 f32 f32)))"#,
                "",
                &[("mir_start", &commands)],
            );
            install(&mut project, &module);
            let mut world = Runtime::new(&project).unwrap();
            world.step(1. / 60., Input::default());
            assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
            let lift_x = world.entity_position_2d(lift_id).unwrap()[0];
            assert!((lift_x - (6. + 2. / 60.)).abs() < 1e-4, "{lift_x}");
            let prop_x = world.entity_position_2d(prop_id).unwrap()[0];
            if pathless {
                assert!((prop_x - 0.99).abs() < 1e-4, "prop swept to {prop_x}");
                assert!(!world.events.current().iter().any(|event| {
                    matches!(event, Event::Sensor { sensor, entity, .. }
                        if *sensor == sensor_id && *entity == lift_id)
                }));
            } else {
                assert!(prop_x > 1.02, "ordinary movement must still push: {prop_x}");
            }
        }
    }

    #[test]
    fn kinematic_teleport_pending_while_paused_is_hashed_and_replayed() {
        use crate::runtime::checkpoint::{self, Action, Trace};
        let (mut project, log) = log_project("Paused placement");
        project.settings.physics.version = crate::PhysicsVersion::V2;
        let mut platform = Entity::sprite("Platform", [0.; 3], [1.; 3], [1.; 4]);
        platform.script = Some(PATH.into());
        platform.gameplay.while_paused = true;
        platform.body = Some(Body { kind: BodyKind::Kinematic, ..Default::default() });
        let id = platform.id;
        project.scene.entities.push(platform);
        let module = v2_module(
            log,
            r#"(import "mir_v2" "teleport_kinematic" (func $teleport (param i64 i64 f32 f32 f32)))
               (import "mir_v2" "set_game_paused" (func $pause (param i32) (result i32)))
               (import "mir_v2" "tick" (func $tick (result i64)))"#,
            "",
            &[("mir_fixed_update", r#"
                (if (i64.eq (call $tick) (i64.const 1))
                    (then (drop (call $pause (i32.const 1)))))
                (if (i64.eq (call $tick) (i64.const 2))
                    (then
                        (call $teleport (i64.const 0) (i64.const 0)
                            (f32.const 6) (f32.const 0) (f32.const 0))))
                (if (i64.eq (call $tick) (i64.const 3))
                    (then (drop (call $pause (i32.const 0)))))"#)],
        );
        install(&mut project, &module);
        let mut world = Runtime::new(&project).unwrap();
        let mut trace = Trace::default();
        for _ in 0..2 {
            world.step(1. / 60., Input::default());
            trace.record(Action::Tick(Input::default())).unwrap();
        }
        assert!(world.game_paused());
        assert_eq!(world.entity_position_2d(id), Some([6., 0.]));
        let pending = checkpoint::state_hash(&world).unwrap();
        let game = checkpoint::game_id(&project).unwrap();
        let bytes = checkpoint::encode(&game, 1, &trace, &world).unwrap();
        let (_, _, mut restored) = checkpoint::restore(&project, &game, &bytes).unwrap();
        assert_eq!(checkpoint::state_hash(&restored).unwrap(), pending);
        // Same visible transform, different requested physical movement.
        let handle = world.entity_handle(id).unwrap();
        world.physics_v2.as_deref_mut().unwrap().script_placement(handle, false);
        assert_ne!(checkpoint::state_hash(&world).unwrap(), pending);
        world.physics_v2.as_deref_mut().unwrap().script_placement(handle, true);
        for _ in 0..3 {
            world.step(1. / 60., Input::default());
            restored.step(1. / 60., Input::default());
            assert_eq!(checkpoint::state_hash(&world).unwrap(), checkpoint::state_hash(&restored).unwrap());
        }
        assert!(!world.game_paused());
        assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
    }

    #[test]
    fn kinematic_teleport_rejects_invalid_targets_atomically() {
        let (mut project, log) = log_project("Invalid placement");
        project.settings.physics.version = crate::PhysicsVersion::V2;
        let mut actor = Entity::sprite("Actor", [0.; 3], [1.; 3], [1.; 4]);
        actor.script = Some(PATH.into());
        actor.body = Some(Body { gravity: 0., ..Default::default() });
        let actor_id = actor.id;
        project.scene.entities.push(actor);
        let module = v2_module(
            log,
            r#"(import "mir_v2" "teleport_kinematic" (func $teleport (param i64 i64 f32 f32 f32)))"#,
            "",
            &[("mir_start", "(call $log (f32.const 1)) (call $teleport (i64.const 0) (i64.const 0) (f32.const 6) (f32.const 0) (f32.const 0))")],
        );
        install(&mut project, &module);
        let mut world = Runtime::new(&project).unwrap();
        world.step(1. / 60., Input::default());
        assert_eq!(logged(&world, log), 0.);
        assert_eq!(world.entity_position_2d(actor_id).unwrap(), [0.; 2]);
        assert_eq!(world.diagnostics.len(), 1);
        assert!(world.diagnostics[0].message.contains("requires an active kinematic body"));
    }

    #[test]
    fn force_and_impulse_commit_once_and_roll_back_with_their_callback() {
        let (mut project, log) = log_project("Scripted forces");
        project.settings.physics.version = crate::PhysicsVersion::V2;
        let mut body = Entity::sprite("Box", [0.; 3], [2., 1., 1.], [1.; 4]);
        body.script = Some(PATH.into());
        body.body = Some(Body { gravity: 0., ..Default::default() });
        let id = body.id;
        let (lo, hi) = halves(id);
        let (bare_lo, bare_hi) = halves(log);
        project.scene.entities.push(body);
        let script = |after: &str| {
            v2_module(
                log,
                r#"(import "mir_v1" "state" (func $state (param i32) (result f64)))
                   (import "mir_v1" "set_state" (func $set_state (param i32 f64)))
                   (import "mir_v2" "apply_force" (func $force (param i64 i64 f32 f32)))
                   (import "mir_v2" "apply_impulse" (func $impulse (param i64 i64 f32 f32)))"#,
                "",
                &[
                    // Equal and opposite forces at the inclusive limit must cancel,
                    // even though the running sum temporarily exceeds that limit.
                    ("mir_start", &format!(
                        "(call $log (f32.const 1))
                         (call $set_state (i32.const 0) (f64.const 2))
                         (call $force (i64.const 0) (i64.const 0) (f32.const 1000000) (f32.const 0))
                         (call $force (i64.const 0) (i64.const 0) (f32.const 120) (f32.const 0))
                         (call $force (i64.const 0) (i64.const 0) (f32.const -1000000) (f32.const 0))
                         (call $impulse (i64.const {lo}) (i64.const {hi}) (f32.const 0) (f32.const -4))
                         {after}"
                    )),
                    ("mir_fixed_update", "(call $log (f32.demote_f64 (call $state (i32.const 0))))"),
                ],
            )
        };
        let velocity = |world: &Runtime| *world.velocities.get(world.entity_handle(id).unwrap()).unwrap();
        install(&mut project, &script(""));
        let mut world = Runtime::new(&project).unwrap();
        // The start callback writes 1 to the log. Each update appends its state slot.
        for expected in [12., 122., 1222.] {
            world.step(1. / 60., Input::default());
            assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
            assert_eq!(logged(&world, log), expected);
            // Mass 2: force * dt / mass = 1, impulse / mass = -2. The start callback
            // runs once, so the next two ticks must retain both velocities exactly.
            let [vx, vy] = velocity(&world);
            assert!((vx - 1.).abs() < 1e-5 && (vy + 2.).abs() < 1e-5, "{vx}, {vy}");
        }

        let invalid_target = format!(
            "(call $force (i64.const {bare_lo}) (i64.const {bare_hi}) (f32.const 1) (f32.const 0))"
        );
        for (after, expected) in [
            (invalid_target.as_str(), "active dynamic body"),
            ("(call $force (i64.const 0) (i64.const 0) (f32.const nan) (f32.const 0))", "apply_force"),
            ("(call $impulse (i64.const 0) (i64.const 0) (f32.const 0) (f32.const -1000001))", "apply_impulse"),
            ("unreachable", "trapped"),
        ] {
            install(&mut project, &script(after));
            let mut world = Runtime::new(&project).unwrap();
            for _ in 0..2 {
                world.step(1. / 60., Input::default());
                assert_eq!(logged(&world, log), 0., "{after}");
                assert_eq!(velocity(&world), [0.; 2], "{after}");
            }
            assert_eq!(world.diagnostics.len(), 1, "{:?}", world.diagnostics);
            assert!(world.diagnostics[0].message.contains(expected), "{:?}", world.diagnostics);
        }
    }

    #[test]
    fn a_command_rejected_after_the_call_discards_the_whole_call() {
        let (mut project, log) = log_project("Rejected");
        project.components.insert(
            "Speed".into(),
            ComponentDefinition {
                fields: BTreeMap::from([(
                    "value".into(),
                    FieldDefinition {
                        kind: FieldType::Number,
                        default: serde_json::json!(1.0),
                    },
                )]),
            },
        );
        let bare = Entity::empty("Bare", [0.; 3]);
        let bare_id = bare.id;
        let mut fast = Entity::empty("Fast", [0.; 3]);
        fast.components.insert(
            "Speed".into(),
            BTreeMap::from([("value".into(), serde_json::json!(1.0))]),
        );
        let fast_id = fast.id;
        project.scene.entities.extend([bare, fast]);
        let write = |target: Uuid| {
            let (lo, hi) = halves(target);
            v2_module(
                log,
                r#"(import "mir_v2" "set_field_number" (func $field (param i64 i64 i32 i32 i32 i32 f64)))"#,
                "Speedvalue",
                &[(
                    "mir_fixed_update",
                    &format!(
                        "(call $log (f32.const 1))
                         (call $field (i64.const {lo}) (i64.const {hi}) (i32.const 0) (i32.const 5) (i32.const 5) (i32.const 5) (f64.const 42))"
                    ),
                )],
            )
        };
        scripted(&mut project, "Writer", "scripts/write.rs", &write(bare_id));
        let mut world = Runtime::new(&project).unwrap();
        world.step(1. / 60., Input::default());
        assert_eq!(logged(&world, log), 0.);
        assert!(
            world.diagnostics[0].message.contains("Command rejected"),
            "{:?}",
            world.diagnostics
        );

        super::super::tests::install_module(&mut project, "scripts/write.rs", &write(fast_id));
        let mut world = Runtime::new(&project).unwrap();
        world.step(1. / 60., Input::default());
        assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
        assert_eq!(logged(&world, log), 1.);
        let snapshot = world.snapshot();
        let fast = snapshot.entities.iter().find(|e| e.id == fast_id).unwrap();
        assert_eq!(fast.components["Speed"]["value"], 42.0);
    }

    fn entity_in(world: &Runtime, id: Uuid) -> Entity {
        world
            .snapshot()
            .entities
            .into_iter()
            .find(|e| e.id == id)
            .unwrap()
    }

    #[test]
    fn transforms_visibility_and_the_2d_rotation_rule() {
        let (mut project, log) = log_project("Transforms");
        let target = Entity::sprite("Target", [0.; 3], [1.; 3], [1.; 4]);
        let target_id = target.id;
        project.scene.entities.push(target);
        let (lo, hi) = halves(target_id);
        let (s, c) = (0.5f32.sin(), 0.5f32.cos());
        let module = v2_module(
            log,
            r#"(import "mir_v2" "set_rotation" (func $rot (param i64 i64 f32 f32 f32 f32)))
               (import "mir_v2" "set_scale" (func $scale (param i64 i64 f32 f32 f32)))
               (import "mir_v2" "set_visible" (func $visible (param i64 i64 i32)))
               (import "mir_v2" "scale" (func $get_scale (param i64 i64 i32) (result f32)))"#,
            "",
            &[(
                "mir_fixed_update",
                &format!(
                    "(call $set (i64.const {lo}) (i64.const {hi}) (f32.const 3) (f32.const 4) (f32.const 0))
                     (call $rot (i64.const {lo}) (i64.const {hi}) (f32.const 0) (f32.const 0) (f32.const {s}) (f32.const {c}))
                     (call $scale (i64.const {lo}) (i64.const {hi}) (f32.add (call $get_scale (i64.const {lo}) (i64.const {hi}) (i32.const 0)) (f32.const 1)) (f32.const 2) (f32.const 1))
                     (call $visible (i64.const {lo}) (i64.const {hi}) (i32.const 0))
                     (if (i32.and (local.get $flags) (i32.const 1))
                        (then (call $rot (i64.const {lo}) (i64.const {hi}) (f32.const 1) (f32.const 0) (f32.const 0) (f32.const 0))))"
                ),
            )],
        );
        let mover = scripted(&mut project, "Mover", "scripts/move.rs", &module);
        let mut world = Runtime::new(&project).unwrap();
        world.step(1. / 60., Input::default());
        world.step(1. / 60., Input::default());
        assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
        let target = entity_in(&world, target_id);
        assert_eq!(target.transform.position, [3., 4., 0.]);
        assert!((target.transform.rotation[2] - s).abs() < 1e-6);
        assert_eq!(target.transform.scale, [3., 2., 1.]);
        assert!(target.visual.is_none());
        world.step(1. / 60., jump());
        assert!(
            world.diagnostics[0].message.contains("only about Z"),
            "{:?}",
            world.diagnostics
        );
        assert_eq!(entity_in(&world, target_id).transform.scale, [3., 2., 1.]);
        let _ = mover;
    }

    #[test]
    fn queries_are_ordered_and_cross_entity_writes_check_the_schema() {
        let (mut project, log) = log_project("Queries");
        project.components.insert(
            "Mood".into(),
            ComponentDefinition {
                fields: BTreeMap::from([(
                    "kind".into(),
                    FieldDefinition {
                        kind: FieldType::Enum(vec!["calm".into(), "angry".into()]),
                        default: serde_json::json!("calm"),
                    },
                )]),
            },
        );
        let mut ids = Vec::new();
        for name in ["First", "Second"] {
            let mut entity = Entity::empty(name, [0.; 3]);
            entity.components.insert(
                "Mood".into(),
                BTreeMap::from([("kind".into(), serde_json::json!("calm"))]),
            );
            ids.push(entity.id);
            project.scene.entities.push(entity);
        }
        let (a_lo, a_hi) = halves(ids[0]);
        let (b_lo, b_hi) = halves(ids[1]);
        let module = v2_module(
            log,
            r#"(import "mir_v2" "query_begin" (func $query (param i32 i32) (result i32)))
               (import "mir_v2" "query_entity" (func $at (param i32 i32) (result i64)))
               (import "mir_v2" "set_field_number" (func $field (param i64 i64 i32 i32 i32 i32 f64)))"#,
            "Moodkind",
            &[(
                "mir_fixed_update",
                &format!(
                    "(if (i32.ne (call $query (i32.const 0) (i32.const 4)) (i32.const 2)) (then unreachable))
                     (if (i64.ne (call $at (i32.const 0) (i32.const 0)) (i64.const {a_lo})) (then unreachable))
                     (if (i64.ne (call $at (i32.const 0) (i32.const 1)) (i64.const {a_hi})) (then unreachable))
                     (if (i64.ne (call $at (i32.const 1) (i32.const 0)) (i64.const {b_lo})) (then unreachable))
                     (if (i64.ne (call $at (i32.const 1) (i32.const 1)) (i64.const {b_hi})) (then unreachable))
                     (if (i64.ne (call $at (i32.const 2) (i32.const 0)) (i64.const 0)) (then unreachable))
                     (call $log (f32.const 1))
                     (if (i32.and (local.get $flags) (i32.const 1))
                        (then (call $field (i64.const {a_lo}) (i64.const {a_hi}) (i32.const 0) (i32.const 4) (i32.const 4) (i32.const 4) (f64.const 1))))"
                ),
            )],
        );
        scripted(&mut project, "Seeker", "scripts/seek.rs", &module);
        let mut world = Runtime::new(&project).unwrap();
        world.step(1. / 60., Input::default());
        assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
        assert_eq!(logged(&world, log), 1.);
        world.step(1. / 60., jump());
        assert!(
            world.diagnostics[0].message.contains("does not match"),
            "{:?}",
            world.diagnostics
        );
        assert_eq!(logged(&world, log), 1.);
    }

    fn random_project() -> (Project, Uuid, [Uuid; 2]) {
        let (mut project, log) = log_project("Random");
        let module = v2_module(
            log,
            r#"(import "mir_v2" "random_u32" (func $random (result i32)))"#,
            "",
            &[(
                "mir_fixed_update",
                "(call $set (i64.const 0) (i64.const 0)
                    (f32.convert_i32_u (i32.and (call $random) (i32.const 65535))) (f32.const 0) (f32.const 0))",
            )],
        );
        let a = scripted(&mut project, "A", "scripts/dice.rs", &module);
        let b = scripted(&mut project, "B", "scripts/dice.rs", &module);
        project.flow.start = Some(project.scene.id);
        (project, log, [a, b])
    }

    #[test]
    fn random_streams_repeat_per_world_and_differ_per_entity() {
        let (project, _, [a, b]) = random_project();
        let x = |world: &Runtime, id| logged(world, id);
        let mut first = Runtime::new(&project).unwrap();
        let mut second = Runtime::new(&project).unwrap();
        let mut sequence = Vec::new();
        for _ in 0..4 {
            first.step(1. / 60., Input::default());
            second.step(1. / 60., Input::default());
            assert!(first.diagnostics.is_empty(), "{:?}", first.diagnostics);
            assert_eq!(x(&first, a), x(&second, a));
            sequence.push(x(&first, a));
        }
        assert_ne!(x(&first, a), x(&first, b));
        assert!(sequence.windows(2).any(|pair| pair[0] != pair[1]));
        // A revisit draws a new stream, the same in every run; a restart repeats it.
        first.enter_scene(project.scene.id, None).unwrap();
        second.enter_scene(project.scene.id, None).unwrap();
        first.step(1. / 60., Input::default());
        second.step(1. / 60., Input::default());
        let revisit = x(&first, a);
        assert_eq!(revisit, x(&second, a));
        assert_ne!(revisit, sequence[0]);
        first.switch_world(project.scene.id, None, true).unwrap();
        first.step(1. / 60., Input::default());
        assert_eq!(x(&first, a), revisit);
    }

    #[test]
    fn tick_and_scene_time_report_the_running_tick() {
        let (mut project, _) = log_project("Clock");
        let module = v2_module(
            Uuid::nil(),
            r#"(import "mir_v2" "tick" (func $tick (result i64)))
               (import "mir_v2" "scene_time" (func $time (result f32)))"#,
            "",
            &[(
                "mir_fixed_update",
                "(call $set (i64.const 0) (i64.const 0) (f32.convert_i64_u (call $tick)) (call $time) (f32.const 0))",
            )],
        );
        let clock = scripted(&mut project, "Clock", "scripts/clock.rs", &module);
        let mut world = Runtime::new(&project).unwrap();
        for _ in 0..3 {
            world.step(1. / 60., Input::default());
        }
        assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
        let position = world
            .transforms
            .get(world.entity_handle(clock).unwrap())
            .unwrap()
            .position;
        assert_eq!(position[0], 3.);
        assert!((position[1] - 3. / 60.).abs() < 1e-5);
    }

    #[test]
    fn script_camera_effects_replay_against_the_camera_owner() {
        let (mut project, log) = log_project("Script camera");
        let mut camera = Entity::empty("Camera", [0.; 3]);
        camera.camera = Some(crate::camera::Camera2D::default());
        let id = camera.id;
        project.scene.entities.push(camera);
        let (lo, hi) = halves(id);
        let module = v2_module(
            log,
            r#"(import "mir_v2" "camera_set_effects" (func $effect (param i64 i64 f32 f32 f32 f32 i32)))"#,
            "",
            &[("mir_fixed_update", &format!("(call $effect (i64.const {lo}) (i64.const {hi}) (f32.const 1) (f32.const 0.5) (f32.const 1) (f32.const 2) (i32.const 4))"))],
        );
        scripted(&mut project, "Director", "scripts/effects.rs", &module);
        let mut runtime = Runtime::new(&project).unwrap();
        let input = Input::default();
        runtime.step(1. / 60., input.clone());
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
        let effects = runtime.play_camera().unwrap().effects;
        assert_eq!(effects.exposure_ev, 1.);
        assert_eq!(effects.gain_rgb, [0.5, 1., 2.]);
        assert_eq!(effects.blur_radius, 4);
        let mut trace = checkpoint::Trace::default();
        trace.record(checkpoint::Action::Tick(input)).unwrap();
        let game = checkpoint::game_id(&project).unwrap();
        let bytes = checkpoint::encode(&game, 1, &trace, &runtime).unwrap();
        let (_, _, restored) = checkpoint::restore(&project, &game, &bytes).unwrap();
        assert_eq!(restored.play_camera().unwrap().effects, effects);
    }

    #[test]
    fn presentation_overrides_reach_the_snapshot_and_unused_imports_keep_the_hash() {
        let (mut project, log) = log_project("Presentation");
        let mut label = Entity::ui_control(crate::UiKind::Label, [0.; 3]);
        label.ui.as_mut().unwrap().caption = "A".into();
        let label_id = label.id;
        let sprite = Entity::sprite("Sprite", [0.; 3], [1.; 3], [1.; 4]);
        let sprite_id = sprite.id;
        project.scene.entities.extend([label, sprite]);
        let (l_lo, l_hi) = halves(label_id);
        let (s_lo, s_hi) = halves(sprite_id);
        let imports = r#"(import "mir_v2" "set_tint" (func $tint (param i64 i64 f32 f32 f32 f32)))
               (import "mir_v2" "set_ui_text" (func $text (param i64 i64 i32 i32) (result i32)))
               (import "mir_v2" "clear_ui_text" (func $clear (param i64 i64)))
               (import "mir_v2" "camera_follow" (func $follow (param i64 i64)))
               (import "mir_v2" "camera_zoom" (func $zoom (param f32)))"#;
        let module = v2_module(
            log,
            imports,
            "Hello",
            &[(
                "mir_fixed_update",
                &format!(
                    "(if (i32.and (local.get $flags) (i32.const 1)) (then
                        (call $tint (i64.const {s_lo}) (i64.const {s_hi}) (f32.const 1) (f32.const 0) (f32.const 0) (f32.const 1))
                        (drop (call $text (i64.const {l_lo}) (i64.const {l_hi}) (i32.const 0) (i32.const 5)))
                        (call $follow (i64.const {s_lo}) (i64.const {s_hi}))
                        (call $zoom (f32.const 12))))
                     (if (i32.and (local.get $flags) (i32.const 2)) (then
                        (call $clear (i64.const {l_lo}) (i64.const {l_hi}))))"
                ),
            )],
        );
        scripted(&mut project, "Director", "scripts/direct.rs", &module);
        let mut legacy = project.clone();
        install_module_text(
            &mut legacy,
            "scripts/direct.rs",
            "(module (func (export \"mir_fixed_update\") (param f32 f32 f32 i32)))",
        );
        let mut world = Runtime::new(&project).unwrap();
        let mut plain = Runtime::new(&legacy).unwrap();
        for _ in 0..3 {
            world.step(1. / 60., Input::default());
            plain.step(1. / 60., Input::default());
            assert_eq!(
                checkpoint::state_hash(&world).unwrap(),
                checkpoint::state_hash(&plain).unwrap()
            );
        }
        let mut frame = crate::runtime::PresentationFrame::default();
        let view = world.play_camera().unwrap_or_default();
        frame.update(&world, &view);
        world.step(1. / 60., jump());
        let measured = allocation_counter::measure(|| {
            let scene = frame.update(&world, &view);
            let label = scene.entities.iter().find(|e| e.id == label_id).unwrap();
            assert_eq!(label.ui.as_ref().unwrap().caption, "Hello");
        });
        assert_eq!(measured.count_total, 0);
        assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
        assert_eq!(
            entity_in(&world, sprite_id).visual.unwrap().color,
            [1., 0., 0., 1.]
        );
        assert_eq!(entity_in(&world, label_id).ui.unwrap().caption, "Hello");
        assert_eq!(world.play_camera().unwrap().zoom, 12.);
        world.step(
            1. / 60.,
            Input {
                dash: true,
                ..Default::default()
            },
        );
        assert_eq!(entity_in(&world, label_id).ui.unwrap().caption, "A");
    }

    fn install_module_text(project: &mut Project, path: &str, module: &str) {
        super::super::tests::install_module(project, path, module);
    }

    #[test]
    fn rumble_is_bounded_transactional_and_independent_of_output_consumption() {
        let (mut project, log) = log_project("Rumble");
        let module = v2_module(
            log,
            r#"(import "mir_v2" "rumble" (func $rumble (param i32 f32 f32 i32) (result i32)))"#,
            "",
            &[("mir_fixed_update", r#"
                (if (call $rumble (i32.const 4) (f32.const 1) (f32.const 0) (i32.const 100))
                    (then unreachable))
                (if (call $rumble (i32.const 0) (f32.const nan) (f32.const 0) (i32.const 100))
                    (then unreachable))
                (if (i32.eqz (call $rumble (i32.const 0) (f32.const 0.25) (f32.const 0) (i32.const 100)))
                    (then unreachable))
                (if (i32.eqz (call $rumble (i32.const 0) (f32.const 2) (f32.const -1) (i32.const 9000)))
                    (then unreachable))
                (if (i32.eqz (call $rumble (i32.const 3) (f32.const 0) (f32.const 0) (i32.const 0)))
                    (then unreachable))
                (if (i32.and (local.get $flags) (i32.const 1)) (then unreachable))
            "#)],
        );
        scripted(&mut project, "Player", "scripts/rumble.rs", &module);
        let mut live = Runtime::new(&project).unwrap();
        let mut headless = Runtime::new(&project).unwrap();
        let expected = [
            crate::input::RumbleRequest::new(1., 0., 5000),
            None,
            None,
            crate::input::RumbleRequest::new(0., 0., 0),
        ];
        for _ in 0..3 {
            live.step_frame(1. / 60., &InputFrame::default());
            headless.step_frame(1. / 60., &InputFrame::default());
            assert_eq!(live.take_rumble_requests(), expected);
            assert_eq!(live.take_rumble_requests(), [None; 4]);
            assert_eq!(checkpoint::state_hash(&live).unwrap(), checkpoint::state_hash(&headless).unwrap());
        }
        assert!(live.diagnostics.is_empty(), "{:?}", live.diagnostics);
        // A forced trap after staging requests must not deliver them.
        live.step(1. / 60., Input { jump: true, ..Default::default() });
        assert_eq!(live.take_rumble_requests(), [None; 4]);
        assert!(!live.diagnostics.is_empty());
        // Nor should an ignored/invalid tick replay old output.
        headless.step_frame(0., &InputFrame::default());
        assert_eq!(headless.take_rumble_requests(), [None; 4]);
    }

    #[test]
    fn play_sound_checks_targets_and_the_tick_budget() {
        let (mut project, log) = log_project("Sound");
        let mut speaker = Entity::empty("Speaker", [0.; 3]);
        speaker.sound = Some(crate::Sound2D {
            source: Some("sounds/beep.wav".into()),
            autoplay: false,
            ..Default::default()
        });
        let speaker_id = speaker.id;
        project.scene.entities.push(speaker);
        let (lo, hi) = halves(speaker_id);
        let (log_lo, log_hi) = halves(log);
        let module = v2_module(
            log,
            r#"(import "mir_v2" "play_sound" (func $play (param i64 i64 f32) (result i32)))"#,
            "",
            &[(
                "mir_fixed_update",
                &format!(
                    "(local $i i32)
                     (if (call $play (i64.const {log_lo}) (i64.const {log_hi}) (f32.const 1)) (then unreachable))
                     (loop $l
                        (if (call $play (i64.const {lo}) (i64.const {hi}) (f32.const 0.5)) (then
                            (local.set $i (i32.add (local.get $i) (i32.const 1)))
                            (br $l))))
                     (call $set (i64.const 0) (i64.const 0) (f32.convert_i32_u (local.get $i)) (f32.const 0) (f32.const 0))"
                ),
            )],
        );
        let player = scripted(&mut project, "Player", "scripts/play.rs", &module);
        let mut world = Runtime::new(&project).unwrap();
        assert!(world.script_sounds());
        world.step(1. / 60., Input::default());
        assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
        assert_eq!(
            logged(&world, player),
            crate::script_vm::SCRIPT_SOUND_CUES as f32
        );
        let cues = &world.listener_mix().cues;
        assert_eq!(cues.len(), crate::script_vm::SCRIPT_SOUND_CUES);
        assert!(
            cues.iter()
                .all(|cue| cue.sound == speaker_id && cue.gain == 0.5)
        );
        world.step(1. / 60., Input::default());
        assert_eq!(
            world.listener_mix().cues.len(),
            crate::script_vm::SCRIPT_SOUND_CUES
        );
    }

    #[test]
    fn script_sound_cues_survive_the_listener_sampling_audio_volumes() {
        let (mut project, log) = log_project("Sound in volumes");
        let mut speaker = Entity::empty("Speaker", [0.; 3]);
        speaker.sound = Some(crate::Sound2D {
            source: Some("sounds/beep.wav".into()),
            autoplay: false,
            ..Default::default()
        });
        let speaker_id = speaker.id;
        project.scene.entities.push(speaker);
        let mut listener = Entity::sprite("Listener", [0.; 3], [0.5, 0.5, 1.], [1.; 4]);
        listener.player_controller = Some(crate::PlayerController2D::default());
        project.scene.entities.push(listener);
        let mut pool = Entity::empty("Pool", [20., 0., 0.]);
        pool.audio_volume = Some(crate::acoustics::AudioVolume::default());
        project.scene.entities.push(pool);
        let (lo, hi) = halves(speaker_id);
        let module = v2_module(
            log,
            r#"(import "mir_v2" "play_sound" (func $play (param i64 i64 f32) (result i32)))"#,
            "",
            &[(
                "mir_fixed_update",
                &format!("(drop (call $play (i64.const {lo}) (i64.const {hi}) (f32.const 1)))"),
            )],
        );
        scripted(&mut project, "Player", "scripts/play.rs", &module);
        let mut world = Runtime::new(&project).unwrap();
        for _ in 0..2 {
            world.step(1. / 60., Input::default());
            assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
            let cues = &world.listener_mix().cues;
            assert_eq!(cues.len(), 1);
            assert_eq!(cues[0].sound, speaker_id);
        }
    }
}
