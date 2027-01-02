//! State of a play session that outlives a scene world.
//!
//! A [`Runtime`] holds the running scene world and the [`Session`]. A replacing scene change
//! builds (or takes from the deployment cache) the next world and moves the session into it
//! as one value; game variables and records move with the gameplay progress as before.
//! What the session carries across a change, in order:
//!
//! 1. `on_stop` of the leaving world's scripts, except those of persistent entities. Their
//!    variable and record writes apply and their user events are delivered in the next
//!    world's first tick.
//! 2. Every live persistent node is taken out as a [`CarriedEntity`] value, by ID:
//!    transform, velocity, pending force and impulse, component values, visibility and tint overrides, and its
//!    script's memory, exported globals, state slots and random stream.
//! 3. The time scale, both clocks, timers without an entity or addressed to a persistent
//!    entity and a time scale tween; the user events of the last tick. Achievements stay
//!    with each world, as before sessions existed.
//! 4. The next world is entered; carried entities replace a copy the scene authors or
//!    occupy their reserved rows. Their scripts do not run `on_start` again.
//!
//! A room restart rebuilds the same scene without carrying time or events. Persistent
//! entities the scene authors start over with the room; those that entered from another
//! scene keep their values and stay, so a restart never loses the only copy of one.
use super::{CachedScene, Runtime, scripts::Traps};
use crate::{ComponentValues, Project, Transform, script_vm::CarriedVm};
use uuid::Uuid;

/// Most scenes the session counts visits for; a project has at most 64 scenes.
const MAX_SCENES: usize = 64;

/// Session state the running world shares with the worlds that follow it.
pub(crate) struct Session {
    /// The project with its scene graph, when play routes between scenes.
    pub router: Option<Box<Project>>,
    /// The single-scene project a won pressure plate room restarts from.
    pub room_restart: Option<Box<Project>>,
    /// Scene worlds prepared for reuse by [`Runtime::prepare_deployment`].
    pub cached_scenes: Option<Vec<CachedScene>>,
    /// Scene to enter and the seconds of real time left before it.
    pub pending_scene: Option<(Uuid, f32)>,
    /// Times each scene, by position in [`Project::scenes`], was entered.
    visits: [u32; MAX_SCENES],
    /// Carry slots of the persistent entities, by position in the sorted persistent IDs,
    /// filled between leaving one world and entering the next. [`Runtime::prepare_deployment`]
    /// sizes them, so carrying reuses their buffers.
    pub persist: Vec<CarriedEntity>,
    pub(super) stop_reports: super::pressure::StopReports,
    /// Diagnostics held across an in-place link back to the same world.
    pub link_diagnostics: Vec<super::Diagnostic>,
    /// Time and user events kept while a world restarts in place with carrying (see
    /// [`Runtime::prepare_deployment`]).
    pub carry_scratch: Option<Box<(super::time::Time, super::events::TickEvents)>>,
    /// The game is paused by a `set_paused` command.
    pub paused: bool,
    /// A `set_paused` command ran in this session, so the state hash covers the flag.
    pub pause_touched: bool,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            router: None,
            room_restart: None,
            cached_scenes: None,
            pending_scene: None,
            visits: [0; MAX_SCENES],
            persist: Vec::new(),
            carry_scratch: None,
            link_diagnostics: Vec::new(),
            stop_reports: Default::default(),
            paused: false,
            pause_touched: false,
        }
    }
}

/// One persistent node between two scene worlds.
#[derive(Default)]
pub(crate) struct CarriedEntity {
    /// The slot holds a node taken out of the leaving world.
    pub live: bool,
    pub transform: Transform,
    pub velocity: Option<[f32; 2]>,
    /// Angular velocity of a physics v2 dynamic body, radians per second; its position,
    /// angle and linear velocity travel in `transform` and `velocity`.
    pub angular_velocity: Option<f32>,
    /// Unconsumed world-space force and impulse, before the per-step clamp.
    pub pending_load: Option<([f64; 2], [f64; 2])>,
    pub components: ComponentValues,
    /// Component entries the node lost, for components it gains.
    pub component_spares: super::ComponentSpares,
    pub hidden: Option<bool>,
    pub tint: Option<[f32; 4]>,
    pub camera_effects: Option<crate::camera::CameraEffects>,
    /// The node has a script, held in `script`.
    pub scripted: bool,
    pub script: CarriedScript,
}

/// The script of a persistent node between two scene worlds.
#[derive(Default)]
pub(crate) struct CarriedScript {
    pub vm: CarriedVm,
    pub enabled: bool,
    pub traps: Traps,
    /// `on_start` already ran.
    pub started: bool,
}

pub(super) struct CarriedSpawn {
    prefab: Uuid,
    serial: u64,
    parent: Option<Uuid>,
    nodes: Vec<CarriedEntity>,
}

impl Session {
    // The selected scene occupies the first position of the restored catalog.
    pub(super) fn restart_visits(&mut self) {
        self.visits.fill(0);
        self.visits[0] = 1;
    }

    /// Counts an entry into the scene at `index` in [`Project::scenes`] and returns the
    /// visit number (0 for the first). A restart repeats the current visit's number.
    pub fn enter(&mut self, index: Option<usize>, restart: bool) -> u32 {
        let Some(visits) = index.and_then(|index| self.visits.get_mut(index)) else {
            return 0;
        };
        if restart {
            return visits.saturating_sub(1);
        }
        let number = *visits;
        *visits = visits.saturating_add(1);
        number
    }
}

/// Position of scene `id` in [`Project::scenes`].
pub(crate) fn scene_index(project: &Project, id: Uuid) -> Option<usize> {
    project.scenes().position(|scene| scene.id == id)
}

fn persistent_target(ids: &[Uuid], spawner: Option<&super::spawn::Spawner>, id: Uuid) -> bool {
    ids.binary_search(&id).is_ok() || spawner.is_some_and(|spawner| spawner.is_persistent_spawn(id))
}

impl Runtime {
    /// Whether the game is paused by a `set_paused` command. Host-side pauses (a debugger,
    /// the settings panel of the native player) stop stepping instead and are not reported
    /// here.
    pub fn game_paused(&self) -> bool {
        self.session.paused
    }

    /// Returns the live menu routing and simulation decision without allocating.
    ///
    /// A title or victory menu captures navigation but still runs simulation.
    /// The in-game settings panel skips live stepping altogether. This is
    /// independent of the script-controlled game clock and recorded playback.
    pub fn live_input_policy(&self) -> super::LiveInputPolicy {
        let settings_open = self.options.opened;
        let capture_navigation = settings_open || self.room_won() || {
            let scene = self.active_scene();
            self.session.router.as_ref().is_some_and(|project| {
                project.flow.links.iter().any(|link| {
                    link.from == scene.id
                        && matches!(link.trigger, crate::authoring::Trigger::Button(_))
                })
            }) && !scene.entities.iter().any(|entity| entity.player_controller.is_some())
        };
        super::LiveInputPolicy {
            capture_navigation,
            advance_simulation: !settings_open,
        }
    }

    /// IDs of the additive scenes open in the running world, in declaration order.
    pub fn loaded_scenes(&self) -> Vec<Uuid> {
        self.spawner
            .as_ref()
            .map_or_else(Vec::new, |spawner| spawner.loaded_scenes().collect())
    }

    /// Opens the additive scene `scene` at the next tick boundary and returns its handle.
    /// Refused while a replacing change is pending or when the base does not declare it.
    pub(super) fn request_scene_load(&mut self, scene: Uuid) -> Option<i64> {
        if self.session.pending_scene.is_some() {
            return None;
        }
        let Some(spawner) = self.spawner.as_mut() else {
            // A base without a spawner declares no additive scene. The spawner reports a
            // refusal at its boundary; without one the world reports it here.
            self.report_undeclared_scene(scene);
            return None;
        };
        spawner.request_load(scene)
    }

    /// Whether entity `id` belongs to a persistent subtree of the project.
    pub fn is_persistent(&self, id: Uuid) -> bool {
        persistent_target(&self.persistent, self.spawner.as_deref(), id)
    }

    pub(super) fn carry_scene_time(&mut self, next: &mut super::time::Time) {
        let ids = &self.persistent;
        let spawner = self.spawner.as_deref();
        self.time.carry_into(next, |id| persistent_target(ids, spawner, id));
    }

    pub(super) fn extract_persistent_spawns(&mut self) -> Vec<CarriedSpawn> {
        let Some(spawner) = &self.spawner else {
            return Vec::new();
        };
        let slots: Vec<_> = spawner
            .persistent_slots()
            .map(|slot| (spawner.prefabs[usize::from(slot.prefab)].id, slot))
            .collect();
        slots
            .into_iter()
            .map(|(prefab, slot)| {
                let row = slot.first_row as usize;
                let parent = self.authored.entities[row].parent;
                let nodes = (row..row + usize::from(slot.rows))
                    .map(|row| {
                        let mut entity = CarriedEntity::default();
                        self.carry_out(self.row_handles[row], &mut entity, true);
                        entity
                    })
                    .collect();
                CarriedSpawn {
                    prefab,
                    serial: slot.serial,
                    parent,
                    nodes,
                }
            })
            .collect()
    }

    pub(super) fn admit_persistent_spawns(
        &mut self,
        mut spawned: Vec<CarriedSpawn>,
    ) -> Result<(), String> {
        for instance in &mut spawned {
            let slot = self.admit_spawn(instance.prefab, instance.serial, instance.nodes.len())?;
            for (offset, node) in instance.nodes.iter_mut().enumerate() {
                let row = slot.first_row as usize + offset;
                self.apply_carried(self.row_handles[row], self.authored.entities[row].id, node);
            }
        }
        for instance in spawned {
            if instance.parent.is_some() {
                let root = Uuid::from_u128(
                    super::spawn::PREFAB_SPAWN_PREFIX | u128::from(instance.serial),
                );
                self.change_parent(root, instance.parent);
            }
        }
        Ok(())
    }

    /// Takes every live persistent node out of this world into its slot in `carried`, by
    /// position in the sorted persistent IDs. With `visiting_only`, only nodes in reserved
    /// rows, which entered from another scene, are taken; the copies the scene authors stay.
    pub(super) fn extract_persistent(
        &mut self,
        carried: &mut Vec<CarriedEntity>,
        visiting_only: bool,
    ) {
        let persistent = self.persistent.clone();
        if carried.len() < persistent.len() {
            carried.resize_with(persistent.len(), Default::default);
        }
        for (&id, slot) in persistent.iter().zip(carried.iter_mut()) {
            slot.live = false;
            let Some(handle) = self.resolve(id) else {
                continue;
            };
            if visiting_only && handle.slot() < self.authored_count {
                continue;
            }
            self.carry_out(handle, slot, true);
        }
    }

    /// Fills the carry slots with the persistent nodes of this world without taking them
    /// out, so each slot's buffers are large enough for the state the node holds here.
    pub(super) fn warm_persistent(
        &mut self,
        carried: &mut Vec<CarriedEntity>,
        preparation: &mut super::components::Preparation,
    ) {
        let persistent = self.persistent.clone();
        if carried.len() < persistent.len() {
            carried.resize_with(persistent.len(), Default::default);
        }
        for (&id, slot) in persistent.iter().zip(carried.iter_mut()) {
            if !slot.component_spares.is_ready() {
                // Components a system may attach later, whatever the scenes hold now.
                if !self.component_definitions.is_empty() {
                    preparation.empty_map(&mut slot.components);
                }
                slot.component_spares = super::ComponentSpares::for_definitions(
                    &self.component_definitions,
                    preparation,
                );
            }
            if let Some(handle) = self.resolve(id) {
                self.carry_out(handle, slot, false);
                slot.live = false;
            }
        }
    }

    /// Copies the node in `handle` into `slot`, reusing its buffers. With `take`, the
    /// script's trap runs move into the slot.
    fn carry_out(&mut self, handle: crate::storage::EntityId, slot: &mut CarriedEntity, take: bool) {
        slot.live = true;
        match self.transforms.get(handle) {
            Some(transform) => slot.transform.clone_from(transform),
            None => slot.transform = Transform::default(),
        }
        slot.velocity = self.velocities.get(handle).copied();
        slot.angular_velocity = self
            .physics_v2
            .as_ref()
            .and_then(|physics| physics.angular_velocity(handle.slot()));
        slot.pending_load = self
            .physics_v2
            .as_ref()
            .and_then(|physics| physics.pending_load(handle.slot()));
        self.components.write_script_values(
            handle,
            &mut slot.components,
            &mut slot.component_spares,
        );
        slot.hidden = self.overrides.hidden.get(handle).copied();
        slot.tint = self.overrides.tint.get(handle).copied();
        slot.camera_effects = self.overrides.camera_effects.get(handle).copied();
        slot.scripted = false;
        if let Some(index) = self.row_script(handle.slot()) {
            let instance = &mut self.instances[index].2;
            slot.scripted = true;
            instance.script.carry_out(&mut slot.script.vm);
            slot.script.enabled = instance.enabled;
            slot.script.traps = if take {
                std::mem::take(&mut instance.traps)
            } else {
                Traps::default()
            };
            slot.script.started = !instance.pending_start;
        }
    }

    /// Puts carried persistent nodes into this world: over the copy the scene authors, or
    /// into the subtree's reserved rows. Their scripts keep their state and do not start
    /// again.
    pub(super) fn admit_persistent(&mut self, carried: &mut [CarriedEntity]) {
        let persistent = self.persistent.clone();
        for (&id, entity) in persistent.iter().zip(carried.iter_mut()) {
            if !std::mem::take(&mut entity.live) {
                continue;
            }
            let handle = match self.entity_index.get(&id) {
                Some(&handle) => handle,
                None => {
                    let Some((slot, node)) = self.spawner.as_ref().and_then(|s| s.find(id))
                    else {
                        continue;
                    };
                    let spawner = self.spawner.as_ref().unwrap();
                    if spawner.slots[slot as usize].state != super::spawn::SlotState::Live {
                        self.activate_fixed(slot);
                    }
                    let spawner = self.spawner.as_ref().unwrap();
                    let row = spawner.slots[slot as usize].first_row as usize + usize::from(node);
                    self.row_handles[row]
                }
            };
            self.apply_carried(handle, id, entity);
        }
        self.refresh_authored_camera();
        if let Some((handle, _)) = self.followed {
            let position = self.world_position(handle);
            self.followed.as_mut().unwrap().1.reset(position);
        }
    }

    fn apply_carried(
        &mut self,
        handle: crate::storage::EntityId,
        id: Uuid,
        entity: &mut CarriedEntity,
    ) {
        if let Some(transform) = self.transforms.get_mut(handle) {
            transform.clone_from(&entity.transform);
        }
        if let (Some(velocity), Some(slot)) = (entity.velocity, self.velocities.get_mut(handle)) {
            *slot = velocity;
        }
        if let (Some(velocity), Some(physics)) =
            (entity.angular_velocity, self.physics_v2.as_deref_mut())
        {
            physics.set_angular_velocity(handle.slot(), velocity);
        }
        if let Some(physics) = self.physics_v2.as_deref_mut() {
            physics.place(handle.slot());
            // Activation resets the destination row, so restore after it is live.
            if let Some(load) = entity.pending_load.take() {
                physics.set_pending_load(handle.slot(), load);
            }
        }
        if self.components.replace(handle, &entity.components) == Ok(true) {
            self.membership_revision += 1;
        }
        if self.overrides.hidden.dense_capacity() > 0 {
            match entity.hidden {
                Some(hidden) => {
                    let _ = self.overrides.hidden.insert(handle, hidden);
                }
                None => {
                    self.overrides.hidden.remove(handle);
                }
            }
        }
        if self.overrides.tint.dense_capacity() > 0 {
            match entity.tint {
                Some(tint) => {
                    let _ = self.overrides.tint.insert(handle, tint);
                }
                None => {
                    self.overrides.tint.remove(handle);
                }
            }
        }
        if self.overrides.camera_effects.dense_capacity() > 0 {
            match entity.camera_effects {
                Some(effects) => { let _ = self.overrides.camera_effects.insert(handle, effects); }
                None => { self.overrides.camera_effects.remove(handle); }
            }
        }
        let (true, Some(index)) = (entity.scripted, self.row_script(handle.slot())) else {
            return;
        };
        let script = &mut entity.script;
        let instance = &mut self.instances[index].2;
        instance.enabled = script.enabled;
        instance.traps = std::mem::take(&mut script.traps);
        instance.pending_start = !script.started;
        if let Err(message) = instance.script.carry_in(&script.vm) {
            instance.enabled = false;
            self.diagnostics.push(super::Diagnostic {
                severity: crate::runtime::DiagnosticSeverity::Error,
                entity: Some(id),
                file: instance.path.clone(),
                message: format!("The persistent script state could not be restored: {message}"),
            });
        }
    }

    /// Index in `instances` of the script of storage row `row`: an authored entity's or a
    /// reserved row's.
    pub(super) fn row_script(&self, row: usize) -> Option<usize> {
        if row < self.authored_count {
            let handle = self.row_handles[row];
            return self.instances[..self.spawn_instances]
                .iter()
                .position(|(h, _, _)| *h == handle);
        }
        self.spawn_row_instance(row)
    }
}

#[cfg(test)]
mod tests {
    use super::super::scripts::tests::{halves, log_project, logged, v2_module};
    use super::super::tests::install_module;
    use super::*;
    use crate::gameplay::{Command, SceneMode};
    use crate::runtime::Input;
    use crate::{BodyKind, ComponentDefinition, Entity, RigidBody2D};

    const TICK: f32 = 1. / 60.;

    fn stats() -> ComponentDefinition {
        serde_json::from_value(serde_json::json!({"fields": {
            "hp": {"type": "number", "default": 0},
            "starts": {"type": "number", "default": 0},
        }}))
        .unwrap()
    }

    /// A `mir_v2` hero script: `on_start` counts its starts in memory and writes the count
    /// to `Stats.starts`; every update counts ticks in an exported global and writes the
    /// count to `Stats.hp`.
    fn hero_module() -> String {
        r#"(module
            (import "mir_v2" "set_field_number" (func $set (param i64 i64 i32 i32 i32 i32 f64)))
            (memory (export "memory") 1)
            (global $ticks (export "ticks") (mut i32) (i32.const 0))
            (data (i32.const 0) "Statshpstarts")
            (func (export "mir_start") (param f32 f32 f32 i32 i32)
                (i32.store (i32.const 64) (i32.add (i32.load (i32.const 64)) (i32.const 1)))
                (call $set (i64.const 0) (i64.const 0) (i32.const 0) (i32.const 5) (i32.const 7) (i32.const 6)
                    (f64.convert_i32_u (i32.load (i32.const 64)))))
            (func (export "mir_fixed_update") (param f32 f32 f32 i32)
                (global.set $ticks (i32.add (global.get $ticks) (i32.const 1)))
                (call $set (i64.const 0) (i64.const 0) (i32.const 0) (i32.const 5) (i32.const 5) (i32.const 2)
                    (f64.convert_i32_u (global.get $ticks)))))"#
            .into()
    }

    fn hero() -> Entity {
        let mut hero = Entity::sprite("Hero", [0.; 3], [0.5, 0.5, 1.], [1.; 4]);
        hero.gameplay.persist = true;
        hero.script = Some("scripts/hero.rs".into());
        hero.body = Some(RigidBody2D {
            kind: BodyKind::Dynamic,
            gravity: 0.,
            initial_velocity: [3., 0.],
            angular_velocity: 0.,
            linear_damping: 0.,
            restitution: 0.,
            friction: 0.,
            ..Default::default()
        });
        hero.components = serde_json::from_value(serde_json::json!({
            "Stats": {"hp": 0, "starts": 0},
            "Tag": {},
        }))
        .unwrap();
        hero
    }

    /// Scene A authors a persistent hero; scene B does not.
    fn two_scenes() -> (Project, Uuid, Uuid, Uuid) {
        let mut project = Project::new("Persist".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        project.components.insert("Stats".into(), stats());
        project.components.insert(
            "Tag".into(),
            ComponentDefinition {
                fields: Default::default(),
            },
        );
        install_module(&mut project, "scripts/hero.rs", &hero_module());
        let hero = hero();
        let hero_id = hero.id;
        project.scene.entities.push(hero);
        let mut b = Project::new("B".into(), "empty").unwrap().scene;
        b.name = "B".into();
        b.entities.push(Entity::empty("Marker", [0.; 3]));
        let b_id = b.id;
        project.flow.start = Some(project.scene.id);
        project.flow.scenes.push(b);
        (project.clone(), project.scene.id, b_id, hero_id)
    }

    fn stat(world: &Runtime, id: Uuid, field: &str) -> Option<f64> {
        world.components.number(world.resolve(id)?, "Stats", field)
    }

    #[test]
    fn live_menu_policy_does_not_confuse_capture_and_script_pause() {
        use crate::authoring::{SceneLink, Trigger};
        let mut project = Project::new("Controller menu".into(), "platformer-2d").unwrap();
        let button = Entity::ui_control(crate::UiKind::Button, [0.; 3]);
        let id = button.id;
        project.scene.entities.push(button);
        project.flow.links.push(SceneLink {
            from: project.scene.id,
            to: project.scene.id,
            trigger: Trigger::Button(id),
            loading: None,
        });
        let runtime = Runtime::new(&project).unwrap();
        assert!(!runtime.live_input_policy().capture_navigation);
        assert!(runtime.live_input_policy().advance_simulation);
        for entity in &mut project.scene.entities {
            entity.player_controller = None;
        }
        let mut runtime = Runtime::new(&project).unwrap();
        assert!(runtime.live_input_policy().capture_navigation);
        runtime.session.paused = true;
        assert!(runtime.game_paused());
        assert!(runtime.live_input_policy().advance_simulation);
        runtime.toggle_settings();
        assert!(!runtime.live_input_policy().advance_simulation);
    }

    #[test]
    fn live_menu_policy_keeps_pending_transition_and_real_timer_frozen() {
        let (mut project, _, b, _) = two_scenes();
        project.events.insert(
            "beat".into(),
            serde_json::from_value(serde_json::json!({"fields": {}})).unwrap(),
        );
        let timer = Uuid::from_u128(0x7171);
        project.timers.push(crate::time::TimerDefinition {
            id: timer, name: "beat".into(), ticks: 4, repeat: true,
            clock: crate::time::Clock::Real, event: "beat".into(),
        });
        let mut runtime = Runtime::new(&project).unwrap();
        runtime.apply_gameplay_command(Command::StartTimer { timer, target: None });
        runtime.session.pending_scene = Some((b, 0.5));
        let def = runtime.time.def_by_id(timer).unwrap();
        let remaining = runtime.time.remaining(def, Uuid::nil());
        let ticks = runtime.time.game_ticks();
        runtime.toggle_settings();
        for _ in 0..60 {
            if runtime.live_input_policy().advance_simulation {
                runtime.step(TICK, Input::default());
            }
        }
        assert_eq!(runtime.time.game_ticks(), ticks);
        assert_eq!(runtime.time.remaining(def, Uuid::nil()), remaining);
        assert_eq!(runtime.session.pending_scene, Some((b, 0.5)));
        assert!(runtime.live_input_policy().capture_navigation);
        let close = runtime.options.focus_order().next().unwrap();
        runtime.activate_paused_control(close);
        assert!(runtime.live_input_policy().advance_simulation);
        runtime.step(TICK, Input::default());
        assert_eq!(runtime.time.game_ticks(), ticks + 1);
        assert_eq!(runtime.session.pending_scene, Some((b, 0.5 - TICK)));
    }

    #[test]
    fn persistent_entity_keeps_component_values_across_two_scenes_and_back() {
        let (project, a, b, hero) = two_scenes();
        assert!(
            crate::runtime::validate_scripts(&project).is_empty(),
            "{:?}",
            crate::runtime::validate_scripts(&project)
        );
        let mut world = Runtime::new(&project).unwrap();
        for _ in 0..3 {
            world.step(TICK, Input::default());
        }
        assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
        assert_eq!(stat(&world, hero, "hp"), Some(3.));
        assert_eq!(stat(&world, hero, "starts"), Some(1.));
        let x = world.entity_position_2d(hero).unwrap()[0];
        assert!(x > 0.);

        world.enter_scene(b, None).unwrap();
        assert_eq!(world.active_scene().id, b);
        assert_eq!(stat(&world, hero, "hp"), Some(3.));
        assert_eq!(world.entity_position_2d(hero).unwrap()[0], x);
        let handle = world.resolve(hero).unwrap();
        assert_eq!(world.velocities.get(handle), Some(&[3., 0.]));
        assert!(world.components.has(handle, "Tag"));
        world.step(TICK, Input::default());
        world.step(TICK, Input::default());
        assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
        // The script's global kept counting and `on_start` did not run again.
        assert_eq!(stat(&world, hero, "hp"), Some(5.));
        assert_eq!(stat(&world, hero, "starts"), Some(1.));
        let x = world.entity_position_2d(hero).unwrap()[0];

        world.enter_scene(a, None).unwrap();
        assert_eq!(world.active_scene().id, a);
        assert_eq!(stat(&world, hero, "hp"), Some(5.));
        assert_eq!(world.entity_position_2d(hero).unwrap()[0], x);
        // The carried hero replaced the copy A authors instead of joining it.
        let heroes = world
            .snapshot()
            .entities
            .iter()
            .filter(|entity| entity.id == hero)
            .count();
        assert_eq!(heroes, 1);
        world.step(TICK, Input::default());
        assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
        assert_eq!(stat(&world, hero, "hp"), Some(6.));
        assert_eq!(stat(&world, hero, "starts"), Some(1.));
        assert!(world.is_persistent(hero));
        // Replays of the same input reach the same state.
        let mut again = Runtime::new(&project).unwrap();
        for _ in 0..3 {
            again.step(TICK, Input::default());
        }
        again.enter_scene(b, None).unwrap();
        again.step(TICK, Input::default());
        again.step(TICK, Input::default());
        again.enter_scene(a, None).unwrap();
        again.step(TICK, Input::default());
        assert_eq!(
            crate::runtime::checkpoint::state_hash(&world).unwrap(),
            crate::runtime::checkpoint::state_hash(&again).unwrap()
        );
    }

    #[test]
    fn a_room_restart_does_not_carry_persistent_entities() {
        let (project, a, _, hero) = two_scenes();
        let mut world = Runtime::new(&project).unwrap();
        for _ in 0..3 {
            world.step(TICK, Input::default());
        }
        world.switch_world(a, None, true).unwrap();
        assert_eq!(stat(&world, hero, "hp"), Some(0.));
        world.step(TICK, Input::default());
        assert_eq!(stat(&world, hero, "starts"), Some(1.));
        assert_eq!(stat(&world, hero, "hp"), Some(1.));
    }

    #[test]
    fn a_room_restart_keeps_a_persistent_entity_that_entered_from_another_scene() {
        let (project, _, b, hero) = two_scenes();
        let mut world = Runtime::new(&project).unwrap();
        for _ in 0..3 {
            world.step(TICK, Input::default());
        }
        world.enter_scene(b, None).unwrap();
        world.step(TICK, Input::default());
        assert_eq!(stat(&world, hero, "hp"), Some(4.));
        world.switch_world(b, None, true).unwrap();
        assert_eq!(world.active_scene().id, b);
        assert_eq!(stat(&world, hero, "hp"), Some(4.));
        world.step(TICK, Input::default());
        assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
        assert_eq!(stat(&world, hero, "hp"), Some(5.));
        assert_eq!(stat(&world, hero, "starts"), Some(1.));
    }

    #[test]
    fn pending_load_follows_a_persistent_body_until_its_next_active_step() {
        let (mut project, a, b, hero) = two_scenes();
        project.settings.physics.version = crate::PhysicsVersion::V2;
        let body = project.scene.entities[0].body.as_mut().unwrap();
        body.mass = Some(2.);
        body.initial_velocity = [0.; 2];
        project.validate().unwrap();
        for prepared in [false, true] {
            let mut world = Runtime::new(&project).unwrap();
            if prepared {
                world.prepare_deployment().unwrap();
            }
            let check_velocity = |world: &Runtime, expected: [f32; 2]| {
                let actual = world.velocities.get(world.resolve(hero).unwrap()).unwrap();
                for axis in 0..2 {
                    assert!(
                        (actual[axis] - expected[axis]).abs() < 1e-4,
                        "prepared={prepared} expected={expected:?} got={actual:?}"
                    );
                }
            };
            world.apply_gameplay_command(Command::SetPaused { paused: true });
            // Apply opposing loads on either side of the transition. Clamping at
            // transfer instead of the physics step would lose the small terms.
            assert!(world.apply_force(hero, [1_000_000., 0.]));
            assert!(world.apply_impulse(hero, [0., 1_000_000.]));
            world.apply_gameplay_command(Command::ApplyForce {
                entity: hero,
                force: [120., 0.],
            });
            world.apply_gameplay_command(Command::ApplyImpulse {
                entity: hero,
                impulse: [0., 6.],
            });
            world.step(TICK, Input::default());
            world.enter_scene(b, None).unwrap();
            world.switch_world(b, None, true).unwrap(); // The hero is a visitor in B.
            assert!(world.apply_force(hero, [-1_000_000., 0.]));
            assert!(world.apply_impulse(hero, [0., -1_000_000.]));
            world.step(TICK, Input::default());
            check_velocity(&world, [0.; 2]);
            world.apply_gameplay_command(Command::SetPaused { paused: false });
            for _ in 0..2 {
                world.step(TICK, Input::default());
                check_velocity(&world, [1., 3.]);
            }
            // Returning to the authored row and replacing the same scene must
            // neither revive its old queue nor discard a newly queued impulse.
            assert!(world.apply_impulse(hero, [2., 0.]));
            world.enter_scene(a, None).unwrap();
            world.enter_scene(a, None).unwrap();
            world.step(TICK, Input::default());
            check_velocity(&world, [2., 3.]);
            assert!(world.apply_force(hero, [120., 0.]));
            world.switch_world(a, None, true).unwrap(); // A owns the hero, so it restarts.
            world.step(TICK, Input::default());
            check_velocity(&world, [0.; 2]);
            assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
        }
    }

    #[test]
    fn only_scenes_that_do_not_author_a_persistent_subtree_reserve_its_rows() {
        let (project, a, b, hero) = two_scenes();
        let scene = |id| project.scenes().find(|s| s.id == id).unwrap();
        let home = crate::scene_graph::world_capacity(&project, scene(a));
        let away = crate::scene_graph::world_capacity(&project, scene(b));
        assert_eq!((home.persist_rows, away.persist_rows), (0, 1));
        // The home world holds the hero in its authored row and reserves nothing for it.
        let world = Runtime::new(&project).unwrap();
        assert!(world.spawner.is_none());
        assert!(world.resolve(hero).unwrap().slot() < world.authored_count);
        assert!(crate::scene_graph::persist_refusal(&project, scene(a), hero).is_none());
        assert!(crate::scene_graph::additive_refusal(&project, scene(b)).is_none());
    }

    #[test]
    fn validation_rejects_bad_persistent_entities_and_additive_sets() {
        let (project, a, b, hero) = two_scenes();
        project.validate().unwrap();
        // Only roots persist.
        let mut child = project.clone();
        let mut part = Entity::empty("Part", [0.; 3]);
        part.parent = Some(hero);
        part.gameplay.persist = true;
        child.scene.entities.push(part);
        assert!(child.validate().unwrap_err().contains("only a scene root"));
        // Another scene may not reuse a persistent ID for something else.
        let mut collision = project.clone();
        let mut other = Entity::empty("Impostor", [0.; 3]);
        other.id = hero;
        collision.flow.scenes[0].entities.push(other);
        assert!(collision.validate().unwrap_err().contains("reused"));
        // The same subtree, also persistent, is a singleton copy.
        let mut singleton = project.clone();
        singleton.flow.scenes[0]
            .entities
            .push(super::tests::hero_with_id(hero));
        singleton.validate().unwrap();
        // Content a reserved row cannot hold.
        let mut controller = project.clone();
        controller.scene.entities[0].player_controller = Some(Default::default());
        assert!(
            controller
                .validate()
                .unwrap_err()
                .contains("player_controller")
        );
        // Additive scenes may not hold persistent entities and must not reuse IDs.
        let mut additive = project.clone();
        additive.flow.additive.push(crate::authoring::AdditiveSet {
            base: b,
            scenes: vec![a],
        });
        assert!(additive.validate().unwrap_err().contains("persistent"));
        // The budget counts the reserved rows.
        let mut tight = project.clone();
        tight.settings.max_entities = 1;
        assert!(tight.validate().is_err());
    }

    #[test]
    fn persistent_and_additive_cameras_ui_and_lights_follow_live_scene_rows() {
        use crate::{UiKind, authoring::AdditiveSet, camera::{Camera2D, CameraEffects}, effects::Light2D, gameplay::Command};

        let mut project = Project::new("Presentation".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let mut camera = Entity::empty("Persistent camera", [2., 3., 0.]);
        camera.camera = Some(Camera2D::default());
        camera.gameplay.persist = true;
        let camera_id = camera.id;
        let mut label = Entity::ui_control(UiKind::Label, [0.; 3]);
        label.parent = Some(camera.id);
        let mut lamp = Entity::empty("Persistent lamp", [0.; 3]);
        lamp.parent = Some(camera.id);
        lamp.light = Some(Light2D::default());
        let (label_id, lamp_id) = (label.id, lamp.id);
        project.scene.entities.extend([camera, label, lamp]);

        let base = Project::new("Base".into(), "empty").unwrap().scene;
        let mut overlay = Project::new("Overlay".into(), "empty").unwrap().scene;
        let mut primary = Entity::empty("Overlay camera", [8., 9., 0.]);
        primary.camera = Some(Camera2D { primary: true, ..Default::default() });
        let overlay_camera_id = primary.id;
        let panel = Entity::ui_control(UiKind::Panel, [0.; 3]);
        let mut light = Entity::empty("Overlay lamp", [0.; 3]);
        light.light = Some(Light2D::default());
        let (panel_id, light_id) = (panel.id, light.id);
        overlay.entities.extend([primary, panel, light]);
        let (base_id, overlay_id) = (base.id, overlay.id);
        project.flow.start = Some(project.scene.id);
        project.flow.scenes.extend([base, overlay]);
        project.flow.additive.push(AdditiveSet { base: base_id, scenes: vec![overlay_id] });

        let mut runtime = Runtime::new(&project).unwrap();
        runtime.prepare_deployment().unwrap();
        let persistent_effects = CameraEffects { exposure_ev: 2., ..Default::default() };
        runtime.set_camera_effects(camera_id, persistent_effects).unwrap();
        runtime.enter_scene(base_id, None).unwrap();
        assert_eq!(runtime.play_camera().unwrap().center, [2., 3., 0.]);
        assert_eq!(runtime.play_camera().unwrap().effects, persistent_effects);
        let mut frame = crate::runtime::PresentationFrame::default();
        let presented = |frame: &mut crate::runtime::PresentationFrame, world: &Runtime, id: Uuid| {
            frame.update(world, &world.play_camera().unwrap())
                .entities.iter().find(|entity| entity.id == id).cloned()
        };
        assert!(presented(&mut frame, &runtime, label_id).unwrap().ui.is_some());
        assert!(presented(&mut frame, &runtime, lamp_id).unwrap().light.is_some());
        assert!(runtime.request_scene_load(overlay_id).is_some());
        runtime.step(TICK, Input::default());
        assert_eq!(runtime.play_camera().unwrap().center, [8., 9., 0.]);
        assert!(runtime.play_camera().unwrap().effects.is_neutral());
        let overlay_effects = CameraEffects { blur_radius: 3, ..Default::default() };
        runtime.set_camera_effects(overlay_camera_id, overlay_effects).unwrap();
        assert_eq!(runtime.play_camera().unwrap().effects, overlay_effects);
        assert!(presented(&mut frame, &runtime, panel_id).unwrap().ui.is_some());
        assert!(presented(&mut frame, &runtime, light_id).unwrap().light.is_some());
        runtime.apply_gameplay_command(Command::UnloadScene { scene: overlay_id });
        runtime.step(TICK, Input::default());
        assert_eq!(runtime.play_camera().unwrap().center, [2., 3., 0.]);
        assert_eq!(runtime.play_camera().unwrap().effects, persistent_effects);
        assert!(presented(&mut frame, &runtime, panel_id).is_none());
        assert!(presented(&mut frame, &runtime, light_id).is_none());
        assert!(frame.update(&runtime, &runtime.play_camera().unwrap()).entities.iter()
            .filter(|entity| entity.id.is_nil())
            .filter_map(|entity| entity.light.as_ref())
            .all(|light| light.color[3] == 0.));
        assert!(runtime.request_scene_load(overlay_id).is_some());
        runtime.step(TICK, Input::default());
        assert_eq!(runtime.play_camera().unwrap().center, [8., 9., 0.]);
        assert!(runtime.play_camera().unwrap().effects.is_neutral(), "reused additive camera retained its previous override");
    }

    pub(super) fn hero_with_id(id: Uuid) -> Entity {
        let mut entity = hero();
        entity.id = id;
        entity
    }

    #[test]
    fn time_scale_and_untargeted_timers_survive_a_scene_change() {
        let (mut project, _, b, _) = two_scenes();
        project.events.insert(
            "beat".into(),
            serde_json::from_value(serde_json::json!({"fields": {}})).unwrap(),
        );
        let timer = Uuid::from_u128(0x7171);
        project.timers.push(crate::time::TimerDefinition {
            id: timer,
            name: "beat".into(),
            ticks: 4,
            repeat: true,
            clock: crate::time::Clock::Real,
            event: "beat".into(),
        });
        let mut world = Runtime::new(&project).unwrap();
        world.apply_gameplay_command(Command::SetTimeScale { scale: 0.5 });
        world.apply_gameplay_command(Command::StartTimer {
            timer,
            target: None,
        });
        world.step(TICK, Input::default());
        world.step(TICK, Input::default());
        world.enter_scene(b, None).unwrap();
        assert_eq!(world.time_scale(), 0.5);
        let def = world.time.def_by_id(timer).unwrap();
        assert_eq!(world.time.remaining(def, Uuid::nil()), Some(2));
        let mut fired = 0;
        for _ in 0..3 {
            world.step(TICK, Input::default());
            fired += world
                .events
                .current()
                .iter()
                .filter(|event| matches!(event, crate::runtime::events::Event::User { .. }))
                .count();
        }
        assert_eq!(fired, 1);
    }

    #[test]
    fn a_persistent_field_tween_rebinds_and_preserves_progress_when_the_world_changes() {
        use crate::time::{Clock, Easing, Ident, TweenSpec, TweenTarget};
        let (project, a, b, hero) = two_scenes();
        for prepared in [false, true] {
            let mut world = Runtime::new(&project).unwrap();
            if prepared {
                world.prepare_deployment().unwrap();
            }
            world.step(TICK, Input::default());
            let source = world.resolve(hero).unwrap();
            let spec = TweenSpec {
                target: TweenTarget::Field {
                    entity: hero,
                    component: Ident::new("Stats").unwrap(),
                    field: Ident::new("starts").unwrap(),
                },
                from: Some([0.; 4]),
                to: [40., 0., 0., 0.],
                ticks: 4,
                easing: Easing::Linear,
                clock: Clock::Real,
            };
            assert!(world.start_tween(spec));
            world.step(TICK, Input::default());
            assert_eq!(stat(&world, hero, "starts"), Some(10.));
            world.enter_scene(b, None).unwrap();
            assert_ne!(world.resolve(hero).unwrap().slot(), source.slot());
            world.step(TICK, Input::default());
            assert_eq!(stat(&world, hero, "starts"), Some(20.));
            world.enter_scene(b, None).unwrap();
            world.step(TICK, Input::default());
            assert_eq!(stat(&world, hero, "starts"), Some(30.));
            world.enter_scene(a, None).unwrap();
            world.step(TICK, Input::default());
            assert_eq!(stat(&world, hero, "starts"), Some(40.));
            assert!(!world.time.tween_running(&spec.target));
        }
    }

    #[test]
    fn on_stop_user_events_reach_the_next_scene_in_its_first_tick() {
        let (mut project, log) = log_project("Events");
        project.events.insert(
            "ping".into(),
            serde_json::from_value(serde_json::json!({"fields": {}})).unwrap(),
        );
        let sender = v2_module(
            log,
            r#"(import "mir_v1" "user_event_begin" (func $begin (param i32 i32 i64 i64) (result i32)))
               (import "mir_v1" "user_event_send" (func $send (result i32)))"#,
            "ping",
            &[(
                "mir_stop",
                "(drop (call $begin (i32.const 0) (i32.const 4) (i64.const 0) (i64.const 0)))
                 (drop (call $send))",
            )],
        );
        super::super::scripts::tests::scripted(
            &mut project,
            "Sender",
            "scripts/sender.rs",
            &sender,
        );
        let mut next = Project::new("Next".into(), "empty").unwrap().scene;
        let listener_log = Entity::empty("Heard", [0.; 3]);
        let heard = listener_log.id;
        next.entities.push(listener_log);
        let listener = v2_module(heard, "", "", &[("mir_event", "(call $log (f32.const 1))")]);
        let mut entity = Entity::sprite("Listener", [0.; 3], [0.5, 0.5, 1.], [1.; 4]);
        entity.script = Some("scripts/listener.rs".into());
        next.entities.push(entity);
        install_module(&mut project, "scripts/listener.rs", &listener);
        let next_id = next.id;
        project.flow.start = Some(project.scene.id);
        project.flow.scenes.push(next);
        let mut world = Runtime::new(&project).unwrap();
        world.step(TICK, Input::default());
        world.enter_scene(next_id, None).unwrap();
        world.step(TICK, Input::default());
        assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
        assert_eq!(logged(&world, heard), 1.);
    }

    /// Base scene with a log entity and one additive scene whose prop logs `on_start` (1)
    /// and `on_stop` (2) into the base's log.
    fn additive_project() -> (Project, Uuid, Uuid, Uuid) {
        let (mut project, log) = log_project("Additive");
        let module = v2_module(
            log,
            "",
            "",
            &[
                ("mir_start", "(call $log (f32.const 1))"),
                ("mir_stop", "(call $log (f32.const 2))"),
            ],
        );
        install_module(&mut project, "scripts/prop.rs", &module);
        let mut overlay = Project::new("Overlay".into(), "empty").unwrap().scene;
        overlay.name = "Overlay".into();
        let mut prop = Entity::sprite("Prop", [1., 0., 0.], [0.5, 0.5, 1.], [1.; 4]);
        prop.script = Some("scripts/prop.rs".into());
        let prop_id = prop.id;
        overlay.entities.push(prop);
        let overlay_id = overlay.id;
        let spare = Project::new("Spare".into(), "empty").unwrap().scene;
        project.flow.start = Some(project.scene.id);
        project.flow.scenes.push(overlay);
        project.flow.scenes.push(spare);
        project.flow.additive.push(crate::authoring::AdditiveSet {
            base: project.scene.id,
            scenes: vec![overlay_id],
        });
        (project, log, overlay_id, prop_id)
    }

    #[test]
    fn additive_scenes_load_unload_and_reload_with_handles() {
        let (project, log, overlay, prop) = additive_project();
        project.validate().unwrap();
        assert!(crate::runtime::validate_scripts(&project).is_empty());
        let mut world = Runtime::new(&project).unwrap();
        world.step(TICK, Input::default());
        assert!(world.resolve(prop).is_none());
        let handle = world.request_scene_load(overlay).unwrap();
        assert!(world.loaded_scenes().is_empty());
        world.step(TICK, Input::default());
        assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
        assert_eq!(world.loaded_scenes(), vec![overlay]);
        assert_eq!(world.entity_position_2d(prop), Some([1., 0.]));
        assert_eq!(logged(&world, log), 1.);
        assert_eq!(world.active_scene().id, project.scene.id);
        assert!(world.spawner.as_mut().unwrap().request_unload(handle));
        world.step(TICK, Input::default());
        assert!(world.resolve(prop).is_none());
        assert_eq!(logged(&world, log), 12.);
        // The handle went stale with the unload.
        assert!(!world.spawner.as_mut().unwrap().request_unload(handle));
        let again = world.request_scene_load(overlay).unwrap();
        assert_ne!(again, handle);
        world.step(TICK, Input::default());
        assert_eq!(logged(&world, log), 121.);
        // A replacing change stops the open scene's scripts.
        let spare = project.flow.scenes[1].id;
        world.apply_gameplay_command(Command::EnterScene {
            scene: spare,
            mode: SceneMode::Replace,
        });
        assert_eq!(logged(&world, log), 121.);
        world.step(TICK, Input::default());
        assert_eq!(world.active_scene().id, spare);
        assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
    }

    #[test]
    fn an_undeclared_additive_scene_is_refused_with_one_diagnostic() {
        let (project, _, _, _) = additive_project();
        let spare = project.flow.scenes[1].id;
        let mut world = Runtime::new(&project).unwrap();
        for _ in 0..2 {
            world.apply_gameplay_command(Command::EnterScene {
                scene: spare,
                mode: SceneMode::Additive,
            });
            world.step(TICK, Input::default());
        }
        assert_eq!(world.active_scene().id, project.scene.id);
        let refusals = world
            .diagnostics
            .iter()
            .filter(|d| d.message.contains("not declared additive"))
            .count();
        assert_eq!(refusals, 1, "{:?}", world.diagnostics);
        assert!(world.loaded_scenes().is_empty());
    }

    #[test]
    fn a_goal_link_carries_the_goal_tick_events_into_the_entered_world() {
        use crate::authoring::{SceneLink, Trigger};
        use crate::runtime::events::Event;
        const ROOM: &str =
            include_str!("../../../../examples/pressure-plate-room/scenes/main.mirscene");
        const REPLAY: &str = include_str!("../../../../examples/pressure-plate-room/replay.json");
        let inputs = super::super::exposure_trace::read_inputs(REPLAY.as_bytes()).unwrap();
        let goal = |e: &Event| matches!(e, Event::GoalReached { .. });
        let unlocked = |e: &Event| matches!(e, Event::AchievementUnlocked { .. });
        // To another scene and back into the same one, built fresh or reused in place.
        let mut carried = Vec::new();
        for (to_self, prepared) in [(false, false), (false, true), (true, false), (true, true)] {
            let mut project = Project::new("Room".into(), "empty").unwrap();
            project.settings.two_dimensional = true;
            project.scene = serde_json::from_str(ROOM).unwrap();
            let room_id = project.scene.id;
            let other = Project::new("Lobby".into(), "empty").unwrap().scene;
            let to = if to_self { room_id } else { other.id };
            project.flow.start = Some(room_id);
            project.flow.links.push(SceneLink {
                from: room_id,
                to,
                trigger: Trigger::Goal,
                loading: None,
            });
            project.flow.scenes.push(other);
            let mut world = Runtime::new(&project).unwrap();
            if prepared {
                world.prepare_deployment().unwrap();
            }
            let generation = world.scene_generation;
            let tick = inputs.iter().position(|input| {
                world.step(TICK, input.clone());
                world.scene_generation != generation
            });
            assert!(tick.is_some(), "the link never fired");
            assert_eq!(world.active_scene().id, to);
            // The entered world reports the tick's events as its own and delivers them in its
            // first tick, as a world delivers its previous tick.
            let current = world.events.current();
            assert!(current.iter().any(goal), "{to_self} {prepared}");
            assert!(current.iter().any(unlocked), "{to_self} {prepared}");
            // The left world's other events of that tick (plates, contacts, sensors, signals)
            // name overlaps the entered world does not have; they stay behind.
            let left_behind = |e: &Event| {
                !matches!(
                    e,
                    Event::GoalReached { .. }
                        | Event::AchievementUnlocked { .. }
                        | Event::User { .. }
                        | Event::ActionChanged { .. }
                )
            };
            assert!(!current.iter().any(left_behind), "{to_self} {prepared} {current:?}");
            let capacity = world.events.dispatch.capacity();
            let reported = current.to_vec();
            world.step(TICK, Input::default());
            assert_eq!(world.events.dispatch.capacity(), capacity);
            let delivered = &world.events.dispatch;
            assert!(delivered.iter().any(goal), "{to_self} {prepared}");
            assert!(delivered.iter().any(unlocked), "{to_self} {prepared}");
            assert!(!delivered.iter().any(left_behind), "{to_self} {prepared} {delivered:?}");
            carried.push((reported, delivered.clone()));
            assert!(!world.events.current().iter().any(|e| goal(e) || unlocked(e)));
            world.step(TICK, Input::default());
            assert!(!world.events.dispatch.iter().any(|e| goal(e) || unlocked(e)));
        }
        // A fresh world and one restarted in place report and deliver the same events.
        assert_eq!(carried[0], carried[1]);
        assert_eq!(carried[2], carried[3]);
    }

    #[test]
    fn bounded_world_warnings_follow_links_without_losing_slots() {
        use crate::authoring::{SceneLink, Trigger};
        let mut project = Project::new("Room".into(), "empty").unwrap();
        let lobby = Project::new("Lobby".into(), "empty").unwrap().scene;
        let (a, b) = (project.scene.id, lobby.id);
        project.flow.start = Some(a);
        project.flow.scenes.push(lobby);
        project.flow.links.push(SceneLink {
            from: a, to: a, trigger: Trigger::Goal, loading: None,
        });
        let mut world = Runtime::new(&project).unwrap();
        world.prepare_deployment().unwrap();
        let unknown = Uuid::new_v4();
        for target in [a, b, a, b, a, b, a, a] {
            world.tick_diagnostics = world.diagnostics.len();
            let from = world.active_scene().id;
            let measured = allocation_counter::measure(|| {
                world.report_undeclared_scene(unknown);
                world.follow_link(target, None).unwrap();
            });
            assert_eq!(world.diagnostics.len(), 1);
            assert!(world.first_error().unwrap().message.contains(&from.to_string()));
            assert_eq!(measured.count_total, 0, "{from} -> {target}: {measured:?}");
        }
    }

    #[test]
    fn linked_script_reports_preserve_both_scenes_budgets() {
        use crate::authoring::{SceneLink, Trigger};
        use crate::runtime::pressure::SCRIPT_REPORT_SLOTS;

        let (mut project, log) = log_project("Room");
        let module = v2_module(log, "", "", &[("mir_fixed_update", "(unreachable)")]);
        super::super::scripts::tests::scripted(&mut project, "Trap", "scripts/trap.rs", &module);
        let button = Entity::ui_control(crate::UiKind::Button, [0., 0., 0.2]);
        let button_id = button.id;
        project.scene.entities.push(button);
        let lobby = Project::new("Lobby".into(), "empty").unwrap().scene;
        let (room, destination) = (project.scene.id, lobby.id);
        project.flow.start = Some(room);
        project.flow.scenes.push(lobby);
        project.flow.links.extend([
            SceneLink { from: room, to: destination, trigger: Trigger::Button(button_id), loading: None },
            SceneLink { from: room, to: room, trigger: Trigger::Goal, loading: None },
        ]);
        let mut world = Runtime::new(&project).unwrap();
        world.prepare_deployment().unwrap();

        for (visit, target) in [room, room, destination, destination, room].into_iter().enumerate() {
            world.tick_diagnostics = world.diagnostics.len();
            let measured = allocation_counter::measure(|| {
                for report in 0..SCRIPT_REPORT_SLOTS {
                    world.pressure.script_error(
                        &mut world.diagnostics,
                        world.telemetry.tick,
                        Some(log),
                        "scripts/trap.rs",
                        format_args!("Visit {visit}, trap {report}"),
                    );
                }
                world.follow_link(target, None).unwrap();
            });
            assert_eq!(world.diagnostics.len(), SCRIPT_REPORT_SLOTS);
            for (report, diagnostic) in world.diagnostics.iter().enumerate() {
                assert_eq!(diagnostic.file, "scripts/trap.rs");
                assert_eq!(diagnostic.message, format!("Visit {visit}, trap {report}"));
            }
            assert_eq!(measured.count_total, 0, "{room} -> {target}: {measured:?}");
            if target != room {
                world.enter_scene(room, None).unwrap();
            }
        }
    }

    #[test]
    fn on_stop_traps_keep_diagnostics_without_allocating_across_links() {
        use crate::authoring::{SceneLink, Trigger};

        let (mut project, log) = log_project("Room");
        let score = Uuid::from_u128(77);
        project.settings.game_variables.insert(
            score,
            crate::gameplay::Variable {
                name: "score".into(),
                initial: 0.,
            },
        );
        let (lo, hi) = halves(score);
        let module = v2_module(
            log,
            r#"(import "mir_v1" "game_set_variable" (func $var (param i64 i64 f64)))"#,
            "",
            &[(
                "mir_stop",
                &format!("(call $var (i64.const {lo}) (i64.const {hi}) (f64.const 5)) (unreachable)"),
            )],
        );
        let path = "scripts/trap.rs";
        let actor = super::super::scripts::tests::scripted(&mut project, "Trap", path, &module);
        let room = project.scene.id;
        let lobby = Project::new("Lobby".into(), "empty").unwrap().scene;
        let destination = lobby.id;
        let button = Entity::ui_control(crate::UiKind::Button, [0., 0., 0.2]);
        let button_id = button.id;
        project.scene.entities.push(button);
        project.flow.start = Some(room);
        project.flow.scenes.push(lobby);
        project.flow.links.extend([
            SceneLink {
                from: room,
                to: room,
                trigger: Trigger::Goal,
                loading: None,
            },
            SceneLink {
                from: room,
                to: destination,
                trigger: Trigger::Button(button_id),
                loading: None,
            },
        ]);
        let mut world = Runtime::new(&project).unwrap();
        world.prepare_deployment().unwrap();
        let unknown_scene = Uuid::new_v4();

        for target in [room, destination, room, destination, room] {
            world.step(TICK, Input::default());
            world.tick_diagnostics = world.diagnostics.len();
            let measured = allocation_counter::measure(|| {
                world.report_undeclared_scene(unknown_scene);
                world.follow_link(target, None).unwrap();
            });
            assert_eq!(world.active_scene().id, target);
            assert_eq!(world.game_variable(score), Some(0.));
            let [tick, stop] = world.diagnostics.as_slice() else {
                panic!("Expected a link tick diagnostic followed by a stop trap: {:?}", world.diagnostics);
            };
            assert_eq!(tick.file, "scene graph");
            assert!(tick.message.contains(&unknown_scene.to_string()));
            assert_eq!(stop.file, path);
            assert_eq!(stop.entity, Some(actor));
            assert!(stop.is_error());
            assert!(stop.message.contains("on_stop trapped on entity Trap"), "{stop:?}");
            assert!(stop.message.contains("unreachable"), "{stop:?}");
            assert!(stop.message.ends_with("Its commands were discarded."), "{stop:?}");
            assert_eq!(
                (measured.count_total, measured.bytes_total),
                (0, 0),
                "{room} -> {target}: {measured:?}"
            );
            if target != room {
                world.enter_scene(room, None).unwrap();
            }
        }
        for restart in [true, false] {
            world.step(TICK, Input::default());
            let measured = allocation_counter::measure(|| {
                if restart {
                    world.restart_puzzle().unwrap();
                } else {
                    world.enter_scene(destination, None).unwrap();
                }
            });
            assert_eq!(world.diagnostics.len(), 1);
            assert_eq!(world.first_error().unwrap().entity, Some(actor));
            assert_eq!(world.game_variable(score), Some(0.));
            assert_eq!((measured.count_total, measured.bytes_total), (0, 0));
        }
    }

    #[test]
    fn a_link_tick_diagnostic_of_the_left_world_stays_reported() {
        use crate::authoring::{SceneLink, Trigger};
        // The room's fixed update traps every tick, also the one its button link fires in;
        // the entered world keeps that tick's diagnostic, whether it is another scene or the
        // room again, built fresh or restarted in place.
        for (to_self, prepared) in [(false, false), (false, true), (true, false), (true, true)] {
            let (mut project, log) = log_project("Room");
            let module = v2_module(log, "", "", &[("mir_fixed_update", "(unreachable)")]);
            super::super::scripts::tests::scripted(
                &mut project,
                "Trap",
                "scripts/trap.rs",
                &module,
            );
            let button = Entity::ui_control(crate::UiKind::Button, [0., 0., 0.2]);
            let button_id = button.id;
            project.scene.entities.push(button);
            let room = project.scene.id;
            let other = Project::new("Lobby".into(), "empty").unwrap().scene;
            let to = if to_self { room } else { other.id };
            project.flow.start = Some(room);
            project.flow.scenes.push(other);
            project.flow.links.push(SceneLink {
                from: room,
                to,
                trigger: Trigger::Button(button_id),
                loading: None,
            });
            let mut world = Runtime::new(&project).unwrap();
            if prepared {
                world.prepare_deployment().unwrap();
            }
            world.step(TICK, Input::default());
            assert_eq!(world.diagnostics.len(), 1, "{:?}", world.diagnostics);
            let generation = world.scene_generation;
            world.step(
                TICK,
                Input {
                    clicked_button: Some(button_id),
                    ..Default::default()
                },
            );
            assert_ne!(world.scene_generation, generation);
            assert_eq!(world.active_scene().id, to);
            // Only the link tick's diagnostic comes along, not the left world's earlier ones.
            let case = format!("{to_self} {prepared} {:?}", world.diagnostics);
            assert_eq!(world.diagnostics.len(), 1, "{case}");
            assert!(world.diagnostics[0].message.contains("(2 of 3 consecutive traps)"), "{case}");
        }
    }

    #[test]
    fn a_world_without_a_spawner_reports_an_additive_request_once() {
        let mut project = Project::new("Plain".into(), "empty").unwrap();
        let other = Project::new("Other".into(), "empty").unwrap().scene;
        let other_id = other.id;
        project.flow.start = Some(project.scene.id);
        project.flow.scenes.push(other);
        let mut world = Runtime::new(&project).unwrap();
        assert!(world.spawner.is_none());
        for _ in 0..2 {
            world.apply_gameplay_command(Command::EnterScene {
                scene: other_id,
                mode: SceneMode::Additive,
            });
            world.step(TICK, Input::default());
        }
        let refusals = world
            .diagnostics
            .iter()
            .filter(|d| d.message.contains("not declared additive"))
            .count();
        assert_eq!(refusals, 1, "{:?}", world.diagnostics);
        assert_eq!(world.active_scene().id, project.scene.id);
    }

    #[test]
    fn a_script_load_scene_without_a_spawner_is_reported_once_per_world() {
        let (mut project, log) = log_project("Plain");
        let other = Project::new("Other".into(), "empty").unwrap().scene;
        let other_id = other.id;
        let (lo, hi) = halves(other_id);
        let module = v2_module(
            log,
            r#"(import "mir_v2" "scene_load" (func $load (param i64 i64) (result i64)))"#,
            "",
            &[(
                "mir_fixed_update",
                &format!(
                    "(call $log (f32.convert_i64_s (call $load (i64.const {lo}) (i64.const {hi}))))"
                ),
            )],
        );
        super::super::scripts::tests::scripted(&mut project, "Loader", "scripts/load.rs", &module);
        let room = project.scene.id;
        project.flow.start = Some(room);
        project.flow.scenes.push(other);
        for prepared in [false, true] {
            let mut world = Runtime::new(&project).unwrap();
            if prepared {
                world.prepare_deployment().unwrap();
            }
            assert!(world.spawner.is_none());
            let refusals = |world: &Runtime| {
                world
                    .diagnostics
                    .iter()
                    .filter(|d| d.message.contains("not declared additive"))
                    .count()
            };
            for _ in 0..2 {
                world.step(TICK, Input::default());
            }
            // Both calls returned no handle; the world reported the first one at the next
            // tick boundary.
            assert_eq!(logged(&world, log), -11.);
            assert_eq!(refusals(&world), 1, "{:?}", world.diagnostics);
            assert_eq!(world.diagnostics.len(), 1, "{:?}", world.diagnostics);
            // A new world of the scene reports again, once.
            for scene in [other_id, room] {
                world.apply_gameplay_command(Command::EnterScene {
                    scene,
                    mode: SceneMode::Replace,
                });
                world.step(TICK, Input::default());
            }
            for _ in 0..3 {
                world.step(TICK, Input::default());
            }
            assert_eq!(world.active_scene().id, room);
            assert_eq!(refusals(&world), 1, "{prepared} {:?}", world.diagnostics);
        }
    }

    #[test]
    fn rules_may_only_open_declared_additive_scenes() {
        let (project, _, overlay, _) = additive_project();
        let spare = project.flow.scenes[1].id;
        let base = &project.scene;
        let declared = Command::EnterScene {
            scene: overlay,
            mode: SceneMode::Additive,
        };
        let undeclared = Command::EnterScene {
            scene: spare,
            mode: SceneMode::Additive,
        };
        assert!(crate::gameplay::validate_command(declared, base, &project));
        assert!(!crate::gameplay::validate_command(
            undeclared, base, &project
        ));
        assert!(crate::gameplay::validate_command(
            Command::UnloadScene { scene: overlay },
            base,
            &project
        ));
    }

    #[test]
    fn pause_freezes_the_game_and_runs_only_marked_scripts_with_the_real_interval() {
        let (mut project, log) = log_project("Pause");
        let (lo, hi) = halves(log);
        // Each update adds dt * 60 to the log's y, so a full tick adds 1.
        let counter = |marked: &str| {
            format!(
                r#"(module
                (import "mir_v2" "position" (func $pos (param i64 i64 i32) (result f32)))
                (import "mir_v2" "set_position" (func $set (param i64 i64 f32 f32 f32)))
                (memory (export "memory") 1)
                (func (export "mir_fixed_update") (param $x f32) (param $y f32) (param $dt f32) (param $flags i32)
                    (call $set (i64.const {lo}) (i64.const {hi})
                        (f32.add (call $pos (i64.const {lo}) (i64.const {hi}) (i32.const 0)) (f32.const {marked}))
                        (f32.add (call $pos (i64.const {lo}) (i64.const {hi}) (i32.const 1)) (f32.mul (local.get $dt) (f32.const 60)))
                        (f32.const 0))))"#
            )
        };
        install_module(&mut project, "scripts/plain.rs", &counter("1"));
        install_module(&mut project, "scripts/marked.rs", &counter("100"));
        let mut plain = Entity::empty("Plain", [0.; 3]);
        plain.script = Some("scripts/plain.rs".into());
        let mut marked = Entity::empty("Marked", [0.; 3]);
        marked.script = Some("scripts/marked.rs".into());
        marked.gameplay.while_paused = true;
        let mut ball = Entity::sprite("Ball", [0.; 3], [0.5, 0.5, 1.], [1.; 4]);
        ball.body = Some(RigidBody2D {
            kind: BodyKind::Dynamic,
            gravity: 0.,
            initial_velocity: [6., 0.],
            angular_velocity: 0.,
            linear_damping: 0.,
            restitution: 0.,
            friction: 0.,
            ..Default::default()
        });
        let ball_id = ball.id;
        project.scene.entities.extend([plain, marked, ball]);
        let next = Project::new("Next".into(), "empty").unwrap().scene;
        let next_id = next.id;
        project.flow.start = Some(project.scene.id);
        project.flow.scenes.push(next);
        let mut world = Runtime::new(&project).unwrap();
        world.apply_gameplay_command(Command::SetTimeScale { scale: 0.5 });
        world.step(TICK, Input::default());
        let position = |world: &Runtime, id| world.entity_position_2d(id).unwrap();
        assert_eq!(position(&world, log), [101., 1.]);
        let ball_x = position(&world, ball_id)[0];
        world.apply_gameplay_command(Command::SetPaused { paused: true });
        assert!(world.game_paused());
        world.step(TICK, Input::default());
        world.step(TICK, Input::default());
        assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
        // Only the marked script ran, with the real interval; the ball stood still.
        assert_eq!(position(&world, log), [301., 3.]);
        assert_eq!(position(&world, ball_id)[0], ball_x);
        assert_eq!(world.time_scale(), 0.5);
        world.apply_gameplay_command(Command::SetPaused { paused: false });
        world.step(TICK, Input::default());
        assert_eq!(position(&world, log), [402., 4.]);
        assert!(position(&world, ball_id)[0] > ball_x);
        // The pause belongs to the session and survives a scene change.
        world.apply_gameplay_command(Command::SetPaused { paused: true });
        world.enter_scene(next_id, None).unwrap();
        assert!(world.game_paused());
        let hash = crate::runtime::checkpoint::state_hash(&world).unwrap();
        world.apply_gameplay_command(Command::SetPaused { paused: false });
        assert_ne!(
            hash,
            crate::runtime::checkpoint::state_hash(&world).unwrap()
        );
    }

    #[test]
    fn paused_behavior_matches_each_system() {
        use crate::runtime::schedule::{PausedBehavior::*, systems};
        for system in systems() {
            let expected = match system.name {
                "scripts" => MarkedOnly,
                "timers" | "tweens" => RealClockOnly,
                "kinematics" | "rapier" | "physics_v2" | "contacts" | "navigation" | "sprite_pools"
                | "listener" | "animators" => Skips,
                _ => Runs,
            };
            assert_eq!(system.while_paused, expected, "{}", system.name);
        }
    }

    /// Scene A of [`two_scenes`] gains a scripted prop (random stream, memory, a component
    /// field and its position), a system over its `Count` component and an additive overlay
    /// with a script that traps when its memory is not fresh; B gains the same prop.
    fn every_kind_of_scene_world() -> (Project, Uuid, Uuid, Uuid) {
        let (mut project, a, b, _) = two_scenes();
        project.components.insert(
            "Count".into(),
            serde_json::from_value(
                serde_json::json!({"fields": {"n": {"type": "number", "default": 0}}}),
            )
            .unwrap(),
        );
        project.settings.game_variables.insert(
            Uuid::from_u128(0x5157),
            crate::gameplay::Variable {
                name: "system".into(),
                initial: 0.,
            },
        );
        install_module(
            &mut project,
            "scripts/prop.rs",
            r#"(module
            (import "mir_v2" "random_u32" (func $rand (result i32)))
            (import "mir_v2" "set_position" (func $set (param i64 i64 f32 f32 f32)))
            (import "mir_v2" "set_field_number" (func $field (param i64 i64 i32 i32 i32 i32 f64)))
            (import "mir_v2" "camera_follow" (func $follow (param i64 i64)))
            (import "mir_v2" "camera_zoom" (func $zoom (param f32)))
            (import "mir_v2" "position" (func $pos (param i64 i64 i32) (result f32)))
            (import "mir_v1" "game_add_variable" (func $add (param i64 i64 f64)))
            (memory (export "memory") 1)
            (global $n (export "n") (mut i32) (i32.const 0))
            (data (i32.const 0) "Countn")
            (func (export "mir_stop") (param f32 f32 f32 i32 i32)
                (call $add (i64.const 0x5157) (i64.const 0)
                    (f64.add (f64.convert_i32_u (global.get $n))
                        (f64.promote_f32 (call $pos (i64.const 0) (i64.const 0) (i32.const 0))))))
            (func (export "mir_fixed_update") (param f32 f32 f32 i32)
                (global.set $n (i32.add (global.get $n) (i32.const 1)))
                (if (i32.eq (global.get $n) (i32.const 2)) (then
                    (call $follow (i64.const 0) (i64.const 0))
                    (call $zoom (f32.const 3))))
                (i32.store (i32.const 64) (i32.add (i32.load (i32.const 64)) (call $rand)))
                (call $set (i64.const 0) (i64.const 0)
                    (f32.convert_i32_u (i32.and (i32.load (i32.const 64)) (i32.const 255)))
                    (f32.convert_i32_u (global.get $n)) (f32.const 0))
                (call $field (i64.const 0) (i64.const 0) (i32.const 0) (i32.const 5) (i32.const 5)
                    (i32.const 1) (f64.convert_i32_u (global.get $n)))))"#,
        );
        install_module(
            &mut project,
            "scripts/system.rs",
            r#"(module
            (import "mir_v1" "game_add_variable" (func $add (param i64 i64 f64)))
            (global $u (export "u") (mut i32) (i32.const 0))
            (func (export "mir_stop") (param f32 f32 f32 i32 i32)
                (call $add (i64.const 0x5157) (i64.const 0) (f64.convert_i32_u (global.get $u))))
            (func (export "mir_update") (param f32 f32 f32 i32)
                (global.set $u (i32.add (global.get $u) (i32.const 1)))
                (call $add (i64.const 0x5157) (i64.const 0) (f64.convert_i32_u (global.get $u)))))"#,
        );
        install_module(
            &mut project,
            "scripts/overlay.rs",
            r#"(module
            (memory (export "memory") 1)
            (func (export "mir_start") (param f32 f32 f32 i32 i32)
                (if (i32.load (i32.const 64)) (then unreachable))
                (i32.store (i32.const 64) (i32.const 1))))"#,
        );
        let prop = || {
            let mut prop = Entity::sprite("Prop", [1., 0., 0.], [0.5, 0.5, 1.], [1.; 4]);
            prop.script = Some("scripts/prop.rs".into());
            prop.components = serde_json::from_value(serde_json::json!({"Count": {"n": 0}}))
                .unwrap();
            prop
        };
        project.scene.entities.push(prop());
        project.flow.scenes[0].entities.push(prop());
        project.systems.push(crate::SystemDefinition {
            name: "Counter".into(),
            script: "scripts/system.rs".into(),
            query: vec!["Count".into()],
            enabled: true,
            while_paused: false,
        });
        let mut overlay = Project::new("Overlay".into(), "empty").unwrap().scene;
        overlay.name = "Overlay".into();
        let mut ghost = Entity::sprite("Ghost", [2., 0., 0.], [0.5, 0.5, 1.], [1.; 4]);
        ghost.script = Some("scripts/overlay.rs".into());
        overlay.entities.push(ghost);
        let overlay_id = overlay.id;
        project.flow.scenes.push(overlay);
        project.flow.additive.push(crate::authoring::AdditiveSet {
            base: a,
            scenes: vec![overlay_id],
        });
        project.validate().unwrap();
        (project, a, b, overlay_id)
    }

    #[test]
    fn prepared_worlds_match_fresh_worlds_through_scripts_persistence_overlays_and_pauses() {
        let (project, a, b, overlay) = every_kind_of_scene_world();
        prepared_worlds_match_fresh_worlds(&project, a, b, overlay);
    }

    /// [`every_kind_of_scene_world`] under physics v2, with a floor, a crate tower, a turning
    /// kinematic paddle and a ball collider in both scenes and a persistent spinning crate,
    /// so restored Rapier worlds are compared too.
    #[test]
    fn prepared_physics_v2_worlds_match_fresh_worlds() {
        use crate::{Body, BodyKind};
        let (mut project, a, b, overlay) = every_kind_of_scene_world();
        project.settings.physics.version = crate::PhysicsVersion::V2;
        let crates = |entities: &mut Vec<Entity>| {
            let mut floor = Entity::sprite("Floor", [0., -3., 0.], [20., 1., 1.], [1.; 4]);
            floor.body = Some(Body {
                kind: BodyKind::Static,
                friction: 0.5,
                ..Default::default()
            });
            entities.push(floor);
            for level in 0..3 {
                let mut prop =
                    Entity::sprite("Crate", [5., level as f32 - 2., 0.], [1.; 3], [1.; 4]);
                prop.body = Some(Body {
                    friction: 0.5,
                    ..Default::default()
                });
                entities.push(prop);
            }
            // A turning kinematic paddle under a ball with a circle collider.
            let mut paddle = Entity::sprite("Paddle", [-2., -2., 0.], [2., 0.3, 1.], [1.; 4]);
            paddle.body = Some(Body {
                kind: BodyKind::Kinematic,
                angular_velocity: 120.,
                ..Default::default()
            });
            entities.push(paddle);
            let mut ball = Entity::sprite("Ball", [-2., 0., 0.], [1.; 3], [1.; 4]);
            ball.body = Some(Body::default());
            ball.collider = Some(crate::Collider2D {
                shapes: vec![crate::ColliderShape::Circle {
                    radius: 0.4,
                    offset: [0.; 2],
                }],
                ..Default::default()
            });
            entities.push(ball);
        };
        crates(&mut project.scene.entities);
        crates(&mut project.flow.scenes[0].entities);
        let mut spinner = Entity::sprite("Spinner", [-5., 0., 0.], [0.8; 3], [1.; 4]);
        spinner.gameplay.persist = true;
        spinner.body = Some(Body {
            initial_velocity: [1., 2.],
            angular_velocity: 90.,
            ..Default::default()
        });
        project.scene.entities.push(spinner);
        project.validate().unwrap();
        prepared_worlds_match_fresh_worlds(&project, a, b, overlay);
    }

    fn prepared_worlds_match_fresh_worlds(project: &Project, a: Uuid, b: Uuid, overlay: Uuid) {
        use crate::runtime::checkpoint::state_hash;
        let project = project.clone();
        assert!(
            crate::runtime::validate_scripts(&project).is_empty(),
            "{:?}",
            crate::runtime::validate_scripts(&project)
        );
        let mut fresh = Runtime::new(&project).unwrap();
        let mut reused = Runtime::new(&project).unwrap();
        reused.prepare_deployment().unwrap();
        // Every scene world was prepared, so no change below builds one.
        assert_eq!(reused.prepared_worlds().count(), project.scenes().count());
        let mut frames: [crate::runtime::PresentationFrame; 2] = Default::default();
        let view = crate::camera::View::default();
        let mut compare = |fresh: &Runtime, reused: &Runtime, step: &str| {
            assert_eq!(fresh.active_scene().id, reused.active_scene().id, "{step}");
            assert_eq!(state_hash(fresh).unwrap(), state_hash(reused).unwrap(), "{step}");
            assert_eq!(fresh.snapshot(), reused.snapshot(), "{step}");
            assert_eq!(
                fresh.play_camera().map(|view| view.matrix(1.6)),
                reused.play_camera().map(|view| view.matrix(1.6)),
                "{step}"
            );
            assert_eq!(
                fresh.presentation_snapshot_for(&view),
                reused.presentation_snapshot_for(&view),
                "{step}"
            );
            let [first, second] = &mut frames;
            assert_eq!(first.update(fresh, &view), second.update(reused, &view), "{step}");
            let messages = |world: &Runtime| {
                world
                    .diagnostics
                    .iter()
                    .map(|d| d.message.clone())
                    .collect::<Vec<_>>()
            };
            assert_eq!(messages(fresh), messages(reused), "{step}");
            assert!(fresh.diagnostics.is_empty(), "{step}: {:?}", fresh.diagnostics);
        };
        enum Do {
            Ticks(usize),
            Enter(Uuid),
            Restart,
            Command(Command),
        }
        let open = Command::EnterScene {
            scene: overlay,
            mode: SceneMode::Additive,
        };
        let script = [
            // The first world restarts on its first visit, so no visit reseeds it.
            Do::Ticks(3),
            Do::Restart,
            Do::Ticks(3),
            Do::Command(open),
            Do::Ticks(2),
            Do::Command(Command::SetPaused { paused: true }),
            Do::Enter(b),
            Do::Ticks(2),
            Do::Command(Command::SetPaused { paused: false }),
            Do::Ticks(3),
            Do::Restart,
            Do::Ticks(3),
            Do::Enter(a),
            Do::Ticks(3),
            Do::Command(open),
            Do::Ticks(2),
            Do::Restart,
            Do::Ticks(3),
            Do::Enter(b),
            Do::Ticks(2),
            Do::Enter(a),
            Do::Ticks(4),
            Do::Command(Command::SetPaused { paused: true }),
            Do::Restart,
            Do::Ticks(2),
            Do::Command(Command::SetPaused { paused: false }),
            Do::Ticks(2),
            Do::Enter(b),
            Do::Restart,
            Do::Ticks(2),
            // Not reachable through commands, which refuse the current scene, but supported:
            // a replacing change into the running scene carries time and events.
            Do::Enter(b),
            Do::Ticks(2),
        ];
        for (n, action) in script.into_iter().enumerate() {
            match action {
                Do::Ticks(count) => {
                    for tick in 0..count {
                        fresh.step(TICK, Input::default());
                        reused.step(TICK, Input::default());
                        compare(&fresh, &reused, &format!("step {n}, tick {tick}"));
                    }
                }
                Do::Enter(id) => {
                    fresh.enter_scene(id, None).unwrap();
                    reused.enter_scene(id, None).unwrap();
                    compare(&fresh, &reused, &format!("step {n}, enter"));
                }
                Do::Restart => {
                    let id = fresh.active_scene().id;
                    fresh.switch_world(id, None, true).unwrap();
                    reused.switch_world(id, None, true).unwrap();
                    compare(&fresh, &reused, &format!("step {n}, restart"));
                }
                Do::Command(command) => {
                    fresh.apply_gameplay_command(command);
                    reused.apply_gameplay_command(command);
                }
            }
        }
        assert!(fresh.game_variable(Uuid::from_u128(0x5157)).unwrap() > 0.);
    }

    #[test]
    fn worlds_without_session_features_hash_as_before() {
        // The pause flag and additive handles enter the hash only once used.
        let (project, _) = log_project("Plain");
        let mut world = Runtime::new(&project).unwrap();
        world.step(TICK, Input::default());
        let before = crate::runtime::checkpoint::state_hash(&world).unwrap();
        assert!(!world.session.pause_touched);
        assert!(world.spawner.is_none());
        let mut copy = Runtime::new(&project).unwrap();
        copy.step(TICK, Input::default());
        assert_eq!(
            before,
            crate::runtime::checkpoint::state_hash(&copy).unwrap()
        );
    }
}
