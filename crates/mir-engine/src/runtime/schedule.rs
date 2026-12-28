//! Fixed-tick schedule: the native systems a tick runs, each with a declared stage and order.
//!
//! [`Runtime`] advances one tick by running the native systems that [`systems`] lists, in order. The table keeps the
//! order the tick has always used, so replays and state hashes do not change. A system ends the
//! tick early when it replaces the world (entering a scene, restarting a room); the rest of the
//! table then does not run. Standard components (see [`crate::native`]) name the systems that
//! perform their behaviour in [`SystemInfo::components`]; the four presentation markers and
//! `mir.water`'s phase are read while presenting a frame and have no tick system.

use super::{Diagnostic, ROOM_RESTART_CONTROL, Runtime, events};
use crate::input::InputFrame;
use uuid::Uuid;

/// Stage of the fixed tick a native system runs in. Stages run in declaration order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Stage {
    /// Reads player input: settings buttons, pending scene changes, room restart, graphics
    /// switches, door sequences that hold input, and the tick's input events; then applies
    /// the prefab spawns, despawns and parent changes requested in the previous tick,
    /// advances the clocks (applying a requested time scale) and fires due timers.
    Input,
    /// Runs project systems in declaration order, then entity scripts.
    Script,
    /// Applies gameplay commands that scripts issued.
    PrePhysics,
    /// Moves bodies: kinematic movement with the standard gameplay components, then Rapier
    /// (physics v1), or the physics v2 world.
    Physics,
    /// Reacts to the moved world: contacts, navigation, sprite pools, sensors, the listener,
    /// door sequences, animation, logic graphs, direction, tweens and scene links.
    PostPhysics,
    /// Prepares presentation state such as the follow camera.
    Presentation,
}

/// What a native system does while the game is paused by a `set_paused` command (or game
/// time stands still at time scale 0).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PausedBehavior {
    /// Runs as usual.
    Runs,
    /// Does nothing; its state is kept for the resume.
    Skips,
    /// Advances only what counts on the real clock; game-clock timers and tweens stand
    /// still.
    RealClockOnly,
    /// Runs only the scripts and systems marked `while_paused`, with the real tick interval
    /// (at time scale 0 without a pause command every script runs with interval 0).
    MarkedOnly,
}

/// Public description of a native system.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemInfo {
    /// Stable name of the system.
    pub name: &'static str,
    /// Stage the system runs in.
    pub stage: Stage,
    /// Standard components (`mir.` names) whose behaviour the system performs; empty for
    /// engine features that no component owns.
    pub components: &'static [&'static str],
    /// What the system does while the game is paused.
    pub while_paused: PausedBehavior,
}

/// Native systems in the order a tick runs them.
pub fn systems() -> impl ExactSizeIterator<Item = SystemInfo> {
    SYSTEMS.iter().map(|s| s.info)
}

/// State one tick passes between systems.
pub(super) struct TickContext<'a> {
    /// The host's tick interval, unscaled.
    pub real_dt: f32,
    /// Game-time interval: `real_dt` times the time scale from the `clock` system on.
    pub dt: f32,
    /// Whole game ticks this tick crossed (0 to 4), set by the `clock` system.
    pub game_ticks: u32,
    /// Game time stands still this tick: the time scale is 0 or the game is paused.
    pub paused: bool,
    pub input: InputFrame,
    pub pad_input_blocked: bool,
    pub movement: Option<&'a [(Uuid, [f32; 2])]>,
}

/// Whether the tick continues after a system.
#[derive(PartialEq, Eq)]
pub(super) enum Flow {
    Continue,
    /// The world was replaced; the rest of the tick does not run.
    EndTick,
}

pub(super) struct NativeSystem {
    pub info: SystemInfo,
    pub run: for<'a> fn(&mut Runtime, &mut TickContext<'a>) -> Flow,
}

const fn system(
    name: &'static str,
    stage: Stage,
    components: &'static [&'static str],
    run: for<'a> fn(&mut Runtime, &mut TickContext<'a>) -> Flow,
) -> NativeSystem {
    NativeSystem {
        info: SystemInfo {
            name,
            stage,
            components,
            while_paused: paused_behavior(name),
        },
        run,
    }
}

/// The paused behaviour of system `name`, matching the branches its closure takes when
/// [`TickContext::paused`] is set.
const fn paused_behavior(name: &str) -> PausedBehavior {
    const fn eq(a: &str, b: &str) -> bool {
        let (a, b) = (a.as_bytes(), b.as_bytes());
        if a.len() != b.len() {
            return false;
        }
        let mut i = 0;
        while i < a.len() {
            if a[i] != b[i] {
                return false;
            }
            i += 1;
        }
        true
    }
    const SKIPS: [&str; 8] = [
        "kinematics",
        "rapier",
        "physics_v2",
        "contacts",
        "navigation",
        "sprite_pools",
        "listener",
        "animators",
    ];
    if eq(name, "scripts") {
        return PausedBehavior::MarkedOnly;
    }
    if eq(name, "timers") || eq(name, "tweens") {
        return PausedBehavior::RealClockOnly;
    }
    let mut i = 0;
    while i < SKIPS.len() {
        if eq(name, SKIPS[i]) {
            return PausedBehavior::Skips;
        }
        i += 1;
    }
    PausedBehavior::Runs
}

use Flow::Continue;
use Stage::*;

pub(super) const SYSTEMS: &[NativeSystem] = &[
    system("sound_cues", Input, &[], |rt, _| {
        rt.acoustics.mix.cues.clear();
        Continue
    }),
    system("settings_ui", Input, &[], |rt, cx| {
        cx.pad_input_blocked |= rt.options.opened;
        if rt
            .options
            .activate(&rt.authored, cx.input.clicked_button, &mut rt.graphics)
        {
            cx.input.clicked_button = None;
        }
        Continue
    }),
    system("pending_scene", Input, &[], |rt, cx| {
        if let Some((target, left)) = rt.session.pending_scene {
            if left <= cx.real_dt {
                if let Err(message) = rt.enter_scene(target, None) {
                    rt.session.pending_scene = None;
                    rt.diagnostics.push(Diagnostic {
                        severity: crate::runtime::DiagnosticSeverity::Error,
                        entity: None,
                        file: "scene graph".into(),
                        message,
                    });
                }
                return Flow::EndTick;
            }
            rt.session.pending_scene = Some((target, left - cx.real_dt));
        }
        Continue
    }),
    system(
        "room_restart",
        Input,
        &[
            "mir.goal_rule",
            "mir.player_controller",
            "mir.pressure_plate",
        ],
        |rt, cx| {
            let input = &cx.input;
            if (input.jump && !rt.jump_down || input.clicked_button == Some(ROOM_RESTART_CONTROL))
                && rt.room_won()
            {
                if let Err(message) = rt.restart_puzzle() {
                    rt.diagnostics.push(Diagnostic {
                        severity: crate::runtime::DiagnosticSeverity::Error,
                        entity: None,
                        file: "pressure plate".into(),
                        message,
                    });
                }
                return Flow::EndTick;
            }
            Continue
        },
    ),
    system("graphics_switches", Input, &[], |rt, cx| {
        if let Some(effect) = cx.input.clicked_button.and_then(|id| rt.switches.get(&id)) {
            let on = effect.switch(&mut rt.graphics);
            *on = !*on;
        }
        Continue
    }),
    system(
        "door_sequence_input",
        Input,
        &["mir.door_sequence"],
        |rt, cx| {
            if !rt.door_sequences.advance(&rt.authored, &mut cx.input) {
                cx.pad_input_blocked = true;
                cx.movement = cx.movement.map(|_| &[][..]);
            }
            Continue
        },
    ),
    system("input_events", Input, &[], |rt, cx| {
        rt.events.begin(&cx.input);
        Continue
    }),
    system("spawn_boundary", Input, &[], |rt, _| {
        // Timers its callbacks start count from this tick's clock, set by `clock` next.
        rt.time.begin_early();
        rt.spawn_boundary();
        Continue
    }),
    system("clock", Input, &[], |rt, cx| {
        let paused = rt.session.paused;
        rt.game_paused = paused;
        rt.time.advance(paused);
        cx.dt = rt.time.game_dt(cx.real_dt, paused);
        cx.game_ticks = rt.time.game_ticks();
        cx.paused = paused || rt.time.paused();
        if rt.player_pads.is_some() {
            let blocked = cx.paused
                || cx.pad_input_blocked
                || cx.movement.is_some()
                || rt.live_input_policy().capture_navigation;
            rt.player_pads.as_mut().unwrap().sample(&cx.input, blocked);
        }
        rt.elapsed += cx.dt;
        for (index, pool) in &mut rt.particle_pools {
            pool.advance(rt.authored.entities[*index].emitter.as_ref().unwrap(), cx.game_ticks);
        }
        Continue
    }),
    system("timers", Input, &[], |rt, _| {
        rt.expire_timers();
        Continue
    }),
    system("scripts", Script, &[], |rt, cx| {
        // Scripts marked to run while the game is paused get the real interval.
        let dt = if rt.game_paused { cx.real_dt } else { cx.dt };
        rt.step_scripts(dt, &cx.input);
        Continue
    }),
    system("gameplay_commands", PrePhysics, &[], |rt, _| {
        for index in 0..rt.gameplay.commands.len() {
            rt.apply_gameplay_command(rt.gameplay.commands[index]);
        }
        rt.gameplay.commands.clear();
        Continue
    }),
    system(
        "kinematics",
        Physics,
        &[
            "mir.dash",
            "mir.goal_rule",
            "mir.physics_field",
            "mir.player_controller",
            "mir.pressure_plate",
            "mir.water",
        ],
        |rt, cx| {
            if rt.physics == crate::PhysicsVersion::V2 {
                return Continue;
            }
            if cx.paused {
                // Nothing moves, but jump edges still track the input for room restarts.
                rt.track_jump(&cx.input);
            } else {
                rt.step_physics(cx.dt, &cx.input, cx.movement);
            }
            Continue
        },
    ),
    system("rapier", Physics, &[], |rt, cx| {
        if !cx.paused && rt.physics == crate::PhysicsVersion::V1 {
            rt.step_rapier(cx.dt);
        }
        Continue
    }),
    system(
        "physics_v2",
        Physics,
        &[
            "mir.collider",
            "mir.dash",
            "mir.goal_rule",
            "mir.joint",
            "mir.physics_field",
            "mir.player_controller",
            "mir.pressure_plate",
            "mir.water",
        ],
        |rt, cx| {
            if rt.physics != crate::PhysicsVersion::V2 {
                return Continue;
            }
            if cx.paused {
                rt.track_jump(&cx.input);
            } else {
                // The kinematic tick moves characters with the character controller and
                // keeps the v1 gameplay rules; then the Rapier world steps.
                rt.step_physics(cx.dt, &cx.input, cx.movement);
                rt.step_physics_v2(cx.dt);
                // Dynamic actors and targets now have this tick's final poses.
                rt.sample_goals();
            }
            Continue
        },
    ),
    system("contacts", PostPhysics, &[], |rt, cx| {
        // Paused physics records no contacts; keep the last set so a pause and resume
        // don't report every touching pair as separated and then entered again.
        if !cx.paused {
            rt.gameplay.publish_contacts(&mut rt.events);
        }
        Continue
    }),
    system(
        "navigation",
        PostPhysics,
        &["mir.npc_follow", "mir.npc_guard"],
        |rt, cx| {
            if !cx.paused {
                rt.advance_navigation(cx.dt, cx.game_ticks);
            }
            Continue
        },
    ),
    system("sprite_pools", PostPhysics, &[], |rt, cx| {
        if !cx.paused {
            rt.gameplay.advance(cx.dt);
        }
        Continue
    }),
    system("sensors", PostPhysics, &[], |rt, cx| {
        rt.sample_gameplay_sensors(!cx.paused);
        Continue
    }),
    system(
        "listener",
        PostPhysics,
        &["mir.audio_volume", "mir.physics_field"],
        |rt, cx| {
            if !cx.paused {
                rt.sample_listener(cx.dt);
            }
            Continue
        },
    ),
    system(
        "door_sequence_events",
        PostPhysics,
        &["mir.door_sequence"],
        |rt, _| {
            rt.sample_door_sequences();
            Continue
        },
    ),
    system("animators", PostPhysics, &[], |rt, cx| {
        if cx.paused {
            return Continue;
        }
        for (h, animator) in rt.animators.iter_mut() {
            let entity = &rt.authored.entities[h.slot()];
            let mut assigned = rt.player_pads.as_ref().and_then(|pads| pads.frame(entity)).copied();
            if let (Some(input), Some(players)) = (&mut assigned, cx.movement) {
                let [x, y] = players.iter()
                    .find_map(|(id, axes)| (*id == entity.id).then_some(*axes))
                    .unwrap_or_default();
                input.move_x = super::input_axis(x);
                input.move_y = super::input_axis(y);
            }
            let input = assigned.as_ref().unwrap_or(&cx.input);
            let set = entity.animation_set.as_ref().unwrap();
            let finished = if let Some(states) = rt.exposure_events.get(&h.slot()) {
                let markers = &states[animator.state_index()];
                let mut emit = |index: usize| {
                    if let Some(event) = markers[index] {
                        rt.events.emit_exposure(event, entity.id);
                    }
                };
                if animator.take_entry().is_some() && !markers.is_empty() {
                    emit(0);
                }
                let finished = animator.advance_with_entries(set, cx.dt, input, Some(&mut emit));
                if let Some(state) = animator.take_entry()
                    && let Some(&Some(event)) = states[state].first()
                {
                    rt.events.emit_exposure(event, entity.id);
                }
                finished
            } else {
                animator.advance(set, cx.dt, input)
            };
            if finished {
                rt.direction.animation_finished(entity.id);
            }
        }
        Continue
    }),
    system("logic_graphs", PostPhysics, &[], |rt, cx| {
        rt.step_logic_graphs(&cx.input, cx.game_ticks);
        Continue
    }),
    system("direction", PostPhysics, &[], |rt, cx| {
        rt.step_direction(&cx.input, cx.game_ticks);
        Continue
    }),
    system("tweens", PostPhysics, &[], |rt, _| {
        rt.step_tweens();
        Continue
    }),
    system("scene_links", PostPhysics, &["mir.goal_rule"], |rt, cx| {
        if rt.session.pending_scene.is_some() {
            return Continue;
        }
        let Some(catalog) = &rt.session.router else {
            return Continue;
        };
        use crate::authoring::Trigger;
        let link = catalog.flow.links.iter().find(|l| {
            l.from == rt.authored.id
                && match l.trigger {
                    Trigger::Button(id) => cx.input.clicked_button == Some(id),
                    Trigger::Goal => rt
                        .events
                        .current()
                        .iter()
                        .any(|e| matches!(e, events::Event::GoalReached { .. })),
                }
        });
        let Some(link) = link else {
            return Continue;
        };
        let (id, pending) = link
            .loading
            .map_or((link.to, None), |loading| (loading, Some((link.to, 0.5))));
        // The entered world takes the tick's events, as if it had produced them.
        if let Err(message) = rt.follow_link(id, pending) {
            rt.diagnostics.push(Diagnostic {
                severity: crate::runtime::DiagnosticSeverity::Error,
                entity: None,
                file: "scene graph".into(),
                message,
            });
        }
        Flow::EndTick
    }),
    system("follow_camera", Presentation, &[], |rt, cx| {
        if let Some((handle, _)) = rt.followed {
            let target = rt.world_position(handle);
            if let Some((_, state)) = &mut rt.followed {
                state.advance(target, cx.real_dt);
            }
        }
        rt.advance_secondary_cameras(cx.real_dt);
        Continue
    }),
];

impl Runtime {
    pub(super) fn step_game(
        &mut self,
        dt: f32,
        input: InputFrame,
        movement: Option<&[(Uuid, [f32; 2])]>,
    ) {
        self.tick_diagnostics = self.diagnostics.len();
        let mut cx = TickContext {
            real_dt: dt,
            dt,
            game_ticks: 1,
            paused: false,
            input,
            pad_input_blocked: false,
            movement,
        };
        for system in SYSTEMS {
            if (system.run)(self, &mut cx) == Flow::EndTick {
                break;
            }
        }
        self.finish_event_budgets();
    }

    pub(super) fn finish_event_budgets(&mut self) {
        if let Some((limit, dropped)) = self.events.finish_gameplay() {
            self.diagnostics.push(Diagnostic {
                severity: super::DiagnosticSeverity::Notice,
                entity: None,
                file: "gameplay events".into(),
                message: format!(
                    "Gameplay event buffer full: events beyond {limit} per tick are dropped ({dropped} so far in this scene)."
                ),
            });
        }
        if self.events.take_user_overflow() {
            self.diagnostics.push(Diagnostic {
                severity: super::DiagnosticSeverity::Notice,
                entity: None,
                file: "user events".into(),
                message: format!(
                    "User event buffer full: events beyond {} or {} payload bytes per tick are dropped ({} so far in this scene).",
                    crate::MAX_USER_EVENTS_PER_TICK,
                    crate::MAX_USER_PAYLOAD_BYTES_PER_TICK,
                    self.events.dropped_user_events()
                ),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The order `step_game` used before the schedule was declared, with the 1.7 `timers`
    /// and `tweens` systems, which do nothing in worlds that use neither, and the 2.0
    /// `physics_v2` system, which does nothing in physics v1 worlds.
    const TICK_ORDER: [&str; 27] = [
        "sound_cues",
        "settings_ui",
        "pending_scene",
        "room_restart",
        "graphics_switches",
        "door_sequence_input",
        "input_events",
        "spawn_boundary",
        "clock",
        "timers",
        "scripts",
        "gameplay_commands",
        "kinematics",
        "rapier",
        "physics_v2",
        "contacts",
        "navigation",
        "sprite_pools",
        "sensors",
        "listener",
        "door_sequence_events",
        "animators",
        "logic_graphs",
        "direction",
        "tweens",
        "scene_links",
        "follow_camera",
    ];

    #[test]
    fn the_schedule_keeps_the_tick_order_and_stages_never_go_back() {
        assert_eq!(systems().map(|s| s.name).collect::<Vec<_>>(), TICK_ORDER);
        assert!(
            systems()
                .zip(systems().skip(1))
                .all(|(a, b)| a.stage <= b.stage)
        );
    }

    #[test]
    fn every_standard_component_with_tick_behaviour_names_a_registered_system() {
        const PRESENTED_ONLY: [&str; 4] = [
            "mir.disc_material",
            "mir.film_grain",
            "mir.glow",
            "mir.scanlines",
        ];
        for system in systems() {
            for name in system.components {
                assert!(crate::native::find(name).is_some(), "{name}");
            }
        }
        for registration in &crate::native::REGISTRY {
            let ticked = systems().any(|s| s.components.contains(&registration.name));
            assert_ne!(
                ticked,
                PRESENTED_ONLY.contains(&registration.name),
                "{}",
                registration.name
            );
        }
    }
}
