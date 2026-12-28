use super::{GoalState, events::TickEvents, physics::parent_matrix};
use crate::{
    Scene, Transform,
    fields::collider_size,
    storage::{EntityId, SparseSet},
};
use std::collections::BTreeMap;
use uuid::Uuid;

struct Plate {
    id: Uuid,
    handle: EntityId,
    size: [f32; 3],
    actor_id: Uuid,
    actor: EntityId,
    actor_size: [f32; 3],
    door: EntityId,
    occupied: bool,
    latches: bool,
}

struct Door {
    id: Uuid,
    open: bool,
    requested_open: bool,
    latched: bool,
}

#[derive(Default)]
pub(super) struct Puzzle {
    plates: Vec<Plate>,
    doors: Option<SparseSet<Door>>,
}

impl Puzzle {
    pub(super) fn new(scene: &Scene, handles: &BTreeMap<Uuid, EntityId>) -> Result<Self, String> {
        let mut puzzle = Self::default();
        for entity in &scene.entities {
            let Some(plate) = entity.pressure_plate else {
                continue;
            };
            let (Some(actor), Some(door)) = (plate.actor, plate.door) else {
                continue;
            };
            let target = handles[&actor];
            let door_handle = handles[&door];
            let doors = puzzle
                .doors
                .get_or_insert_with(|| SparseSet::new(handles.len()));
            if doors.get(door_handle).is_none() {
                doors
                    .insert(
                        door_handle,
                        Door {
                            id: door,
                            open: false,
                            requested_open: false,
                            latched: false,
                        },
                    )
                    .map_err(|err| err.to_string())?;
            }
            puzzle.plates.push(Plate {
                id: entity.id,
                handle: handles[&entity.id],
                size: entity.visual.as_ref().expect("validated plate").size,
                actor_id: actor,
                actor: target,
                actor_size: scene.entities[target.slot()]
                    .visual
                    .as_ref()
                    .expect("validated actor")
                    .size,
                door: door_handle,
                occupied: false,
                latches: plate.latch,
            });
        }
        Ok(puzzle)
    }

    pub(super) fn reset(&mut self) {
        for plate in &mut self.plates {
            plate.occupied = false;
        }
        if let Some(doors) = &mut self.doors {
            for (_, door) in doors.iter_mut() {
                door.open = false;
                door.requested_open = false;
                door.latched = false;
            }
        }
    }

    pub(super) fn door_count(&self) -> usize {
        self.doors.as_ref().map_or(0, |doors| doors.iter().count())
    }

    pub(super) fn event_capacity(&self) -> usize {
        self.plates.len() + self.door_count()
    }

    pub(super) fn door_open(&self, handle: EntityId) -> Option<bool> {
        self.doors.as_ref()?.get(handle).map(|door| door.open)
    }

    pub(super) fn actor_handles(&self) -> impl Iterator<Item = EntityId> {
        self.plates.iter().map(|plate| plate.actor)
    }

    pub(super) fn can_restart(&self, goals: &SparseSet<GoalState>) -> bool {
        self.plates
            .iter()
            .any(|plate| goals.get(plate.actor).is_some())
    }

    pub(super) fn won(&self, goals: &SparseSet<GoalState>) -> bool {
        self.plates
            .iter()
            .any(|plate| goals.get(plate.actor).is_some_and(|goal| goal.reached))
    }

    pub(super) fn sample(
        &mut self,
        parents: &SparseSet<EntityId>,
        transforms: &SparseSet<Transform>,
        events: &mut TickEvents,
        physics: Option<&super::rapier::world::PhysicsV2>,
    ) {
        let Some(doors) = &mut self.doors else { return };
        let world = |handle| {
            parent_matrix(handle, parents, transforms) * transforms.get(handle).unwrap().matrix()
        };
        for (_, door) in doors.iter_mut() {
            door.requested_open = false;
        }
        for plate in &mut self.plates {
            let sensor = world(plate.handle);
            let actor = world(plate.actor);
            let sensor_size = collider_size(sensor, plate.size);
            let actor_size = collider_size(actor, plate.actor_size);
            let occupied = if let Some(physics) = physics.filter(|p| p.has_authored_shape(plate.actor.slot())) {
                physics.intersects_shapes(
                    (None, sensor, sensor_size.map(|v| v * 0.5)),
                    (Some(plate.actor.slot()), actor, actor_size.map(|v| v * 0.5)),
                )
            } else {
                (0..2).all(|axis| {
                    (sensor.w_axis[axis] - actor.w_axis[axis]).abs()
                        < (sensor_size[axis] + actor_size[axis]) * 0.5
                })
            };
            if occupied != plate.occupied {
                events.pressure_plate(plate.id, plate.actor_id, occupied);
                plate.occupied = occupied;
            }
            let door = doors.get_mut(plate.door).unwrap();
            door.latched |= plate.latches && occupied;
            door.requested_open |= occupied || door.latched;
        }
        for (_, door) in doors.iter_mut() {
            if door.requested_open != door.open {
                door.open = door.requested_open;
                events.door(door.id, door.open);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Entity, Project,
        runtime::{Input, PresentationFrame, Runtime, events::Event, exposure_trace},
    };
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    const ROOM: &str =
        include_str!("../../../../examples/pressure-plate-room/scenes/main.mirscene");
    const REPLAY: &str = include_str!("../../../../examples/pressure-plate-room/replay.json");

    fn room() -> Project {
        let mut project = Project::new("Pressure Plate Room".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        project.scene = serde_json::from_str(ROOM).unwrap();
        project
    }

    #[test]
    fn open_door_is_excluded_from_both_overlap_paths() {
        use crate::runtime::{QueryHit, QueryShape};
        let mut project = room();
        project.settings.physics.version = crate::PhysicsVersion::V2;
        project.scene.entities[2].gameplay.layer = 2;
        let door = project.scene.entities[2].id;
        project.scene.entities[0].transform.position = [-0.6, 0., 0.3];
        let mut world = Runtime::new(&project).unwrap();
        let shape = QueryShape::Circle { radius: 0.05 };
        for open in [false, true] {
            if open {
                world.step(1. / 60., Input::default());
            }
            world.refresh_gameplay_view();
            let mut hits = [QueryHit::default(); 4];
            let mut snapshot = hits;
            let result = world.overlap_shape_into(shape, [0.; 2], u32::MAX, Uuid::nil(), &mut hits);
            assert_eq!(world.gameplay.read.overlap_shape_into(
                shape, [0.; 2], u32::MAX, Uuid::nil(), &mut snapshot,
            ), result);
            assert_eq!(hits, snapshot);
            assert_eq!(hits[..result.0].iter().any(|h| h.entity == door), !open);
        }
    }

    #[test]
    fn prepared_worlds_match_fresh_worlds_through_reentry_restart_and_saves() {
        use crate::authoring::{SceneLink, Trigger};
        use crate::runtime::checkpoint::{Encoder, Trace, encode};
        let mut project = room();
        let room_id = project.scene.id;
        let other = Project::new("Lobby".into(), "empty").unwrap().scene;
        let other_id = other.id;
        let button = Entity::ui_control(crate::UiKind::Button, [0.; 3]);
        let button_id = button.id;
        project.scene.entities.push(button);
        project.flow.start = Some(room_id);
        project.flow.links.push(SceneLink {
            from: room_id,
            to: other_id,
            trigger: Trigger::Button(button_id),
            loading: None,
        });
        project.flow.scenes.push(other);
        let inputs = exposure_trace::read_inputs(REPLAY.as_bytes()).unwrap();
        let mut direct = Runtime::new(&project).unwrap();
        let mut resident = Runtime::new(&project).unwrap();
        resident.prepare_deployment().unwrap();
        let mut encoder = Encoder::new(&project);
        let trace = Trace::default();
        let mut frame = PresentationFrame::default();
        for pass in 0..2 {
            for (i, input) in inputs.iter().cloned().enumerate() {
                direct.step(1. / 60., input.clone());
                resident.step(1. / 60., input);
                assert_eq!(direct.events.current(), resident.events.current());
                assert_eq!(direct.room_won(), resident.room_won());
                assert_eq!(direct.scene_generation, resident.scene_generation);
                let view = direct.play_camera().unwrap_or_default();
                assert_eq!(
                    view.matrix(1.6),
                    resident.play_camera().unwrap_or_default().matrix(1.6)
                );
                assert_eq!(
                    &direct.presentation_snapshot_for(&view),
                    frame.update(&resident, &view),
                    "pass {pass}, tick {i}"
                );
                if matches!(i, 102 | 152 | 153 | 154) {
                    assert_eq!(
                        encoder.encode("test", 1, &trace, &resident).unwrap(),
                        encode("test", 1, &trace, &direct).unwrap()
                    );
                }
            }
            for id in [other_id, room_id] {
                direct.enter_scene(id, None).unwrap();
                resident.enter_scene(id, None).unwrap();
                assert_eq!(resident.snapshot(), direct.snapshot());
            }
        }
    }

    #[test]
    fn pressure_plates_block_open_win_and_restart_with_fresh_script_state() {
        let mut project = room();
        let [actor, plate, door, exit, label] =
            std::array::from_fn(|i| project.scene.entities[i].id);
        let path = "scripts/counter.rs";
        let mut counter = Entity::empty("Counter", [0.; 3]);
        counter.script = Some(path.into());
        let marker = counter.id;
        project.scripts.insert(path.into(), "// test guest".into());
        project.rust_modules.insert(
            path.into(),
            STANDARD.encode(
                wat::parse_str(
                    r#"
            (module
              (import "mir_v1" "state" (func $get (param i32) (result f64)))
              (import "mir_v1" "set_state" (func $set (param i32 f64)))
              (import "mir_v1" "move_by" (func $move (param f32 f32 f32)))
              (import "mir_v1" "event_count" (func $count (result i32)))
              (import "mir_v1" "event_kind" (func $kind (param i32) (result i32)))
              (import "mir_v1" "event_part" (func $part (param i32 i32 i32) (result i64)))
              (func (export "mir_fixed_update") (param f32 f32 f32 i32)
                (local $n f64) (local $i i32)
                (local.set $n (f64.add (call $get (i32.const 0)) (f64.const 1)))
                (call $set (i32.const 0) (local.get $n))
                (call $move (f32.demote_f64 (local.get $n)) (f32.const 0) (f32.const 0))
                (block $end (loop $events
                  (br_if $end (i32.ge_u (local.get $i) (call $count)))
                  (if (i32.eq (call $kind (local.get $i)) (i32.const 4)) (then
                    (if (i64.eqz (call $part (local.get $i) (i32.const 2) (i32.const 1)))
                      (then unreachable))
                    (call $move (f32.const 0) (f32.const 1) (f32.const 0))))
                  (local.set $i (i32.add (local.get $i) (i32.const 1)))
                  (br $events)))))
        "#,
                )
                .unwrap(),
            ),
        );
        project.scene.entities.push(counter);
        let inputs = exposure_trace::read_inputs(REPLAY.as_bytes()).unwrap();
        let mut world = Runtime::new(&project).unwrap();
        let mut frame = PresentationFrame::default();
        let mut outcomes = Vec::new();
        for (i, input) in inputs.into_iter().enumerate() {
            let tick = i + 1;
            world.step(1. / 60., input);
            assert!(world.diagnostics.is_empty(), "{:?}", world.diagnostics);
            let view = crate::camera::View::default();
            let scene = frame.update(&world, &view);
            let find = |id| {
                scene
                    .entities
                    .iter()
                    .find(|entity| entity.id == id)
                    .unwrap()
            };
            let gate = find(door);
            for event in world.events.current() {
                if !matches!(
                    event,
                    Event::ActionChanged { .. } | Event::AchievementUnlocked { .. }
                ) {
                    outcomes.push(*event);
                }
                if matches!(event, Event::DoorOpened { .. } | Event::DoorClosed { .. }) {
                    let open = matches!(event, Event::DoorOpened { .. });
                    assert_eq!(gate.visual.is_none(), open);
                    assert_eq!(gate.body.is_none(), open);
                }
            }
            match tick {
                73 => {
                    assert!((find(actor).transform.position[0] + 0.45).abs() < 1e-5);
                    assert!(gate.body.is_some());
                }
                103 => {
                    assert!(gate.body.is_none());
                    assert_eq!(find(marker).transform.position[1], 1.);
                }
                153 => {
                    assert!(find(actor).transform.position[0] > 2.5);
                    assert!(find(label).ui.is_some());
                    assert!(gate.body.is_some());
                }
                154 => {
                    assert_eq!(world.scene_generation, 1);
                    assert_eq!(find(actor).transform.position[0], -3.);
                    assert_eq!(find(marker).transform.position, [0.; 3]);
                    assert!(find(label).ui.is_none());
                    assert!(gate.body.is_some());
                }
                155 => assert_eq!(find(marker).transform.position, [1., 0., 0.]),
                _ => {}
            }
        }
        let lap = [
            Event::PressurePlateEntered {
                plate,
                player: actor,
            },
            Event::DoorOpened { door },
            Event::PressurePlateExited {
                plate,
                player: actor,
            },
            Event::DoorClosed { door },
            Event::GoalReached {
                player: actor,
                goal: exit,
            },
        ];
        assert_eq!(outcomes, lap.repeat(2));
    }

    #[cfg(feature = "render")]
    #[test]
    #[ignore = "requires a GPU adapter"]
    fn pressure_plate_opens_the_door_in_the_presented_gpu_frame() {
        let mut project = room();
        project.scene.entities[0].transform.position[0] = -0.7;
        let mut world = Runtime::from_current_scene(&project).unwrap();
        let mut renderer =
            pollster::block_on(crate::render::Renderer::offscreen(320, 180)).unwrap();
        let view = crate::camera::View {
            grid: false,
            ..Default::default()
        };
        let mut frame = PresentationFrame::default();
        renderer
            .render(frame.update(&world, &view), &view, None)
            .unwrap();
        let closed = renderer.pixels().unwrap();

        world.step(1. / 60., Input::default());
        let presented = frame.update(&world, &view);
        assert_eq!(presented.entities[0].transform.position[0], -0.7);
        assert!(presented.entities[2].visual.is_none());
        assert!(presented.entities[2].body.is_none());
        renderer.render(presented, &view, None).unwrap();
        let opened = renderer.pixels().unwrap();

        let center = (90 * 320 + 160) * 4;
        assert_ne!(closed[center..center + 4], opened[center..center + 4]);
        assert!(
            closed
                .chunks_exact(4)
                .zip(opened.chunks_exact(4))
                .filter(|(before, after)| before != after)
                .count()
                > 100
        );
    }

    #[cfg(all(feature = "render", not(target_arch = "wasm32")))]
    #[test]
    #[ignore = "requires a native GPU adapter"]
    fn flashlight_door_preserves_protected_pixels_and_clears_after_a_cut() {
        use crate::{
            Body, BodyKind, Scene, UiKind,
            effects::Light2D,
            material::MaterialProgram,
            render::{Renderer, View},
        };
        let mut project = room();
        let door = project.scene.entities[2].id;
        project.scene.entities.truncate(3);
        let actor = &mut project.scene.entities[0];
        actor.goal_rule = None;
        actor.transform.position = [-3., -1.8, 0.15];
        let actor_id = actor.id;
        project.scene.entities[1].transform.position = [-3., -1.8, 0.01];
        let door_entity = &mut project.scene.entities[2];
        door_entity.transform.position = [-0.45, 0.65, 0.05];
        door_entity.visual.as_mut().unwrap().size = [0.75, 0.09, 1.];
        let mut wall = Entity::sprite("Wall", [0.50, 0.65, 0.05], [0.40, 0.09, 1.], [0.14; 4]);
        wall.visual.as_mut().unwrap().color[3] = 1.;
        wall.body = Some(Body {
            kind: BodyKind::Static,
            ..Default::default()
        });
        let mut lamp = Entity::empty("Moving flashlight", [3., 4.05, 0.1]);
        lamp.parent = Some(actor_id);
        lamp.light = Some(Light2D {
            radius: 6.,
            beam_angle: 74.,
            color: [1., 0.6, 0.25, 0.85],
            ..Default::default()
        });
        let mut receiver = Entity::sprite(
            "Matte receiver",
            [0., -0.45, 0.2],
            [2.5, 0.54, 1.],
            [0.17, 0.12, 0.09, 1.],
        );
        receiver.visual.as_mut().unwrap().material_program = Some(MaterialProgram::V1 {
            source: "mul_blue mul b 0.8\nout r g mul_blue".into(),
        });
        let mut edge = Entity::sprite(
            "Protected outline",
            [0., -0.78, 0.21],
            [2.5, 0.06, 1.],
            [1.; 4],
        );
        edge.visual.as_mut().unwrap().unlit = true;
        let mut subtitle = Entity::ui_control(UiKind::Label, [0., 1.25, 0.4]);
        subtitle.ui.as_mut().unwrap().caption = "OPEN THE DOOR".into();
        project
            .scene
            .entities
            .extend([wall, lamp, receiver, edge, subtitle]);
        let mut runtime = Runtime::new(&project).unwrap();
        let closed = runtime.snapshot();
        runtime.step(1. / 60., Input::default());
        assert!(
            runtime
                .events
                .current()
                .contains(&Event::DoorOpened { door })
        );
        let open = runtime.snapshot();
        assert!(open.entities[2].body.is_none());
        runtime.step(
            1. / 60.,
            Input {
                move_x: 1.,
                ..Default::default()
            },
        );
        let moved = runtime.snapshot();
        assert_ne!(
            open.entities[0].transform.position,
            moved.entities[0].transform.position
        );

        let view = View {
            zoom: 2.,
            grid: false,
            ..Default::default()
        };
        let cut = View {
            center: [-0.24, 0.1, 0.],
            ..view.clone()
        };
        let mut gpu = pollster::block_on(Renderer::offscreen_profiled(320, 180)).unwrap();
        let draw = |gpu: &mut Renderer, scene: &Scene, view: &View, name: &str| {
            gpu.render(scene, view, None).unwrap();
            if let Some(folder) = std::env::var_os("MIR_LIGHTING_CAPTURES") {
                gpu.save_offscreen(&std::path::Path::new(&folder).join(format!("{name}.png")))
                    .unwrap();
            }
            gpu.pixels().unwrap()
        };
        let dark = draw(&mut gpu, &closed, &view, "closed-direct");
        let light = draw(&mut gpu, &open, &view, "open-direct");
        let moving = draw(&mut gpu, &moved, &view, "moving-direct");
        assert_ne!(
            moving, light,
            "moving the flashlight must change the render"
        );
        let mut indirect = open.clone();
        indirect.graphics.gi = true;
        let bounced = draw(&mut gpu, &indirect, &view, "open-indirect");
        let mut indirect_closed = closed.clone();
        indirect_closed.graphics.gi = true;
        let _ = draw(&mut gpu, &indirect_closed, &view, "closed-indirect");
        let after_cut = draw(&mut gpu, &indirect, &cut, "open-indirect-cut");
        let mut fresh = pollster::block_on(Renderer::offscreen(320, 180)).unwrap();
        assert_eq!(
            after_cut,
            draw(&mut fresh, &indirect, &cut, "open-indirect-cut-fresh")
        );
        assert_eq!(
            light,
            draw(&mut gpu, &open, &view, "open-direct-after-indirect"),
            "disabling GI after a cut must reproduce the direct-light baseline"
        );
        let pixel = |img: &[u8], x: f32, y: f32| -> [u8; 4] {
            let px = (160. + x * 45.) as usize;
            let py = (90. - y * 45.) as usize;
            let i = (py * 320 + px) * 4;
            img[i..i + 4].try_into().unwrap()
        };
        let before = pixel(&dark, -0.62, -0.45);
        let after = pixel(&light, -0.62, -0.45);
        assert!(
            after[0] > before[0] + 8,
            "door shadow: {before:?} to {after:?}"
        );
        let wall_before = pixel(&dark, 0.88, -0.45);
        let wall_after = pixel(&light, 0.88, -0.45);
        assert!(
            wall_after[0].abs_diff(wall_before[0]) <= 2,
            "wall shadow: {wall_before:?} to {wall_after:?}"
        );
        assert_eq!(pixel(&light, 0., -0.78), [255; 4]);
        assert_eq!(pixel(&light, 0., -0.78), pixel(&bounced, 0., -0.78));
        assert_eq!(&light[..320 * 55 * 4], &bounced[..320 * 55 * 4]);
        assert!(
            light
                .chunks_exact(4)
                .zip(bounced.chunks_exact(4))
                .all(|(a, b)| a[3] == b[3])
        );
        let mut candidate = pollster::block_on(Renderer::offscreen(320, 180)).unwrap();
        candidate.use_candidate_transport();
        let candidate_frame = draw(&mut candidate, &indirect, &view, "candidate-open");
        assert_eq!(pixel(&candidate_frame, 0., -0.78), pixel(&light, 0., -0.78));
        assert_eq!(&candidate_frame[..320 * 55 * 4], &light[..320 * 55 * 4]);
        assert!(
            candidate_frame
                .chunks_exact(4)
                .zip(light.chunks_exact(4))
                .all(|(a, b)| a[3] == b[3])
        );
        let _ = draw(
            &mut candidate,
            &indirect_closed,
            &view,
            "candidate-before-cut",
        );
        let after_cut = draw(&mut candidate, &indirect, &cut, "candidate-after-cut");
        let mut fresh = pollster::block_on(Renderer::offscreen(320, 180)).unwrap();
        fresh.use_candidate_transport();
        assert_eq!(
            after_cut,
            draw(&mut fresh, &indirect, &cut, "candidate-fresh-cut")
        );
        assert_eq!(
            light,
            draw(&mut candidate, &open, &view, "candidate-fallback")
        );

        let mut meets_budget = true;
        for (width, height) in [(320, 180), (640, 360)] {
            let profile = |enabled, reduced| {
                let mut gpu =
                    pollster::block_on(Renderer::offscreen_profiled(width, height)).unwrap();
                if reduced {
                    gpu.use_candidate_transport();
                }
                let mut scenes = [closed.clone(), open.clone(), moved.clone()];
                for scene in &mut scenes {
                    scene.graphics.gi = enabled;
                }
                let mut timings = Vec::with_capacity(120);
                let mut submission_times = Vec::with_capacity(120);
                let mut fence_times = Vec::with_capacity(120);
                let mut timestamps = Vec::with_capacity(120);
                for frame in 0..150 {
                    let phase = frame % 24;
                    let scene = &scenes[usize::from(phase >= 8) + usize::from(phase >= 16)];
                    let camera = if phase < 16 { &view } else { &cut };
                    let started = std::time::Instant::now();
                    gpu.render(scene, camera, None).unwrap();
                    let submitted = started.elapsed();
                    gpu.wait_for_gpu();
                    let elapsed = started.elapsed();
                    if frame >= 30 {
                        timings.push(elapsed.as_secs_f64() * 1000.);
                        submission_times.push(submitted.as_secs_f64() * 1000.);
                        fence_times.push((elapsed - submitted).as_secs_f64() * 1000.);
                        timestamps.extend(gpu.viewport_gpu_ms().unwrap());
                    }
                }
                timings.sort_by(f64::total_cmp);
                submission_times.sort_by(f64::total_cmp);
                fence_times.sort_by(f64::total_cmp);
                timestamps.sort_by(f64::total_cmp);
                let p99 = |data: &[f64]| {
                    data.get((data.len() * 99).div_ceil(100).saturating_sub(1))
                        .copied()
                };
                gpu.render(&scenes[2], &cut, None).unwrap();
                (
                    p99(&timings).unwrap(),
                    (p99(&submission_times).unwrap(), p99(&fence_times).unwrap()),
                    (p99(&timestamps), timestamps.len()),
                    gpu.transport_working_bytes(),
                    gpu.pixels().unwrap(),
                )
            };
            let (direct_ms, direct_phases, direct_gpu, direct_bytes, base_pixels) =
                profile(false, false);
            let (authored_ms, authored_phases, authored_gpu, authored_bytes, authored_pixels) =
                profile(true, false);
            let (candidate_ms, candidate_phases, candidate_gpu, candidate_bytes, candidate_pixels) =
                profile(true, true);
            for (base, candidate) in base_pixels.chunks_exact(4).zip(candidate_pixels.chunks_exact(4)) {
                assert_eq!(base[3], candidate[3]);
                if base == [255; 4] {
                    assert_eq!(base, candidate);
                }
            }
            let (mean, p99_delta, _) = crate::render::rgb_error(&authored_pixels, &candidate_pixels);
            let passes = candidate_pixels != base_pixels
                && mean <= 3.0
                && p99_delta <= 12
                && candidate_ms <= 4.0
                && candidate_ms <= authored_ms * 0.8
                && candidate_bytes * 10 <= authored_bytes * 7;
            meets_budget &= passes;
            println!(
                "{width}x{height}: render/wait p99 ms direct={direct_ms:.3} authored={authored_ms:.3} candidate={candidate_ms:.3}; main pass GPU (p99 ms, valid samples) {direct_gpu:?}/{authored_gpu:?}/{candidate_gpu:?}; light transport bytes {direct_bytes}/{authored_bytes}/{candidate_bytes}; RGB MAE {mean:.3} p99 {p99_delta}; pass={passes}",
            );
            println!(
                "{width}x{height}: p99 (submission ms, GPU fence wait ms) direct={direct_phases:.3?} authored={authored_phases:.3?} candidate={candidate_phases:.3?}",
            );
        }
        println!(
            "{}: candidate satisfies configured comparison gates={meets_budget}",
            gpu.adapter_name
        );

        let legacy_2d = crate::package::GamePackage::from_json(include_bytes!(
            "../../../mir-compiler/tests/fixtures/game-v2-parity.json"
        ))
        .unwrap();
        let legacy_3d = crate::package::GamePackage::from_json(include_bytes!(
            "../../tests/fixtures/architecture-baseline/game-v2.json"
        ))
        .unwrap();
        let preview = |project: &Project| {
            let mut runtime = Runtime::new(project).unwrap();
            runtime.step(1. / 60., Input::default());
            runtime.snapshot()
        };
        let mut legacy_gpu = pollster::block_on(Renderer::offscreen(320, 180)).unwrap();
        legacy_gpu.load_textures(&legacy_2d).unwrap();
        let legacy_frame = preview(&legacy_2d.project);
        assert!(!draw(&mut legacy_gpu, &legacy_frame, &view, "legacy-2d").is_empty());

        legacy_gpu.load_textures(&legacy_3d).unwrap();
        let mut legacy_3d = legacy_3d.project;
        let mut cube = Entity::sprite("Legacy cube", [0., 0., 0.], [0.5; 3], [1.; 4]);
        cube.visual.as_mut().unwrap().shape = crate::Shape::Cube;
        legacy_3d.scene.entities.push(cube);
        let mut frame_3d = preview(&legacy_3d);
        frame_3d.graphics = Default::default();
        let view_3d = View {
            mode: "3d".into(),
            ..view.clone()
        };
        legacy_gpu.reset_frame_sequence();
        let original = draw(&mut legacy_gpu, &frame_3d, &view_3d, "legacy-3d");
        frame_3d.graphics.gi = true;
        legacy_gpu.reset_frame_sequence();
        legacy_gpu.use_candidate_transport();
        assert_eq!(
            original,
            draw(&mut legacy_gpu, &frame_3d, &view_3d, "legacy-3d-fallback")
        );
    }

    #[test]
    fn pressure_plates_share_a_door_until_the_last_actor_overlap_ends() {
        let mut project = room();
        let mut extra = project.scene.entities[1].clone();
        let door = extra.pressure_plate.unwrap().door.unwrap();
        extra.id = Uuid::new_v4();
        extra.transform.position[0] += 2.;
        project.scene.entities.push(extra);
        let mut runtime = Runtime::new(&project).unwrap();
        let mut openings = 0;
        let mut closings = 0;
        for _ in 0..100 {
            runtime.step(
                1. / 60.,
                Input {
                    move_x: 1.,
                    ..Default::default()
                },
            );
            openings += usize::from(
                runtime
                    .events
                    .current()
                    .contains(&Event::DoorOpened { door }),
            );
            closings += usize::from(
                runtime
                    .events
                    .current()
                    .contains(&Event::DoorClosed { door }),
            );
        }
        assert_eq!((openings, closings), (1, 1));
    }

    #[test]
    fn door_open_dispatches_one_cue_and_restores_control_after_play_or_skip() {
        use crate::{
            Sound2D,
            runtime::door_sequence::{DoorSequence, SKIP_ACTION},
        };
        let mut project = room();
        project.scene.entities[0].transform.position[0] = -0.7;
        let door = project.scene.entities[2].id;
        let mut sound = Entity::empty("Gate latch", [0.; 3]);
        sound.sound = Some(Sound2D {
            source: Some("assets/door.wav".into()),
            autoplay: false,
            ..Default::default()
        });
        let sound_id = sound.id;
        project.scene.entities.push(sound);
        let sequence = DoorSequence {
            ticks: 4,
            camera_offset: [0.4, 0.2],
            particles: 4,
            socket: [0.1, 0.2],
            seed: 17,
            sound: Some(sound_id),
        };
        project.scene.entities[2].door_sequence = Some(sequence.clone());
        // Skipping needs the project to declare the action; an undeclared name is ignored.
        project.settings.bindings.add(SKIP_ACTION).unwrap();
        let mut normal = Runtime::new(&project).unwrap();
        let mut skipped = Runtime::new(&project).unwrap();
        let mut quiet = project.clone();
        let quiet_sequence = quiet.scene.entities[2].door_sequence.as_mut().unwrap();
        quiet_sequence.particles = 1;
        quiet_sequence.sound = None;
        let mut quiet = Runtime::new(&quiet).unwrap();
        for runtime in [&mut normal, &mut skipped, &mut quiet] {
            runtime.step(1. / 60., Input::default());
            assert!(
                runtime
                    .events
                    .current()
                    .contains(&Event::DoorOpened { door })
            );
            assert!(runtime.snapshot().entities[2].body.is_none());
            assert_eq!(
                &runtime.play_camera().unwrap().center[..2],
                &sequence.pose(0).camera_offset
            );
        }
        assert_eq!(normal.listener_mix().cues.len(), 1);
        assert_eq!(normal.listener_mix().cues[0].sound, sound_id);
        assert!(quiet.listener_mix().cues.is_empty());
        assert_eq!(
            normal.presentation_snapshot(),
            skipped.presentation_snapshot()
        );
        let fallback = crate::camera::View::default();
        let before_scrub = super::super::checkpoint::state_hash(&normal).unwrap();
        let events = normal.events.current().to_vec();
        let (preview_view, preview_scene) = normal.door_sequence_preview(1, &fallback).unwrap();
        let (end_view, end_scene) = normal
            .door_sequence_preview(sequence.ticks, &fallback)
            .unwrap();
        assert_eq!(normal.door_sequence_timing(), Some((0, sequence.ticks)));
        assert_eq!(normal.listener_mix().cues.len(), 1);
        assert_eq!(normal.events.current(), events);
        assert_eq!(
            super::super::checkpoint::state_hash(&normal).unwrap(),
            before_scrub
        );
        assert_eq!(end_view.center, fallback.center);
        assert!(end_scene.entities[2].body.is_none());
        assert!(!end_scene.entities.iter().any(|e| e.name == "Door spark"));
        normal.step(
            1. / 60.,
            Input {
                dash: true,
                ..Default::default()
            },
        );
        assert!(!normal.events.current().contains(&Event::ActionChanged {
            action: crate::runtime::events::Action::Dash,
            pressed: true,
        }));
        quiet.step(1. / 60., Input::default());
        let first_spark = |frame: Scene| {
            frame
                .entities
                .into_iter()
                .find(|e| e.name == "Door spark")
                .unwrap()
                .transform
        };
        assert_eq!(
            first_spark(normal.presentation_snapshot()),
            first_spark(quiet.presentation_snapshot())
        );
        assert_eq!(preview_view.center, normal.play_camera().unwrap().center);
        assert_eq!(
            first_spark(preview_scene),
            first_spark(normal.presentation_snapshot())
        );
        assert_eq!(
            &normal.play_camera().unwrap().center[..2],
            &sequence.pose(1).camera_offset
        );
        let next = Input {
            move_x: 1.,
            ..Default::default()
        };
        skipped.step(
            1. / 60.,
            Input {
                actions: vec![SKIP_ACTION.into()],
                ..Default::default()
            },
        );
        assert!(skipped.play_camera().is_none());
        for _ in 0..2 {
            normal.step(1. / 60., next.clone());
            quiet.step(1. / 60., next.clone());
            assert_eq!(
                normal.snapshot().entities[0].transform,
                quiet.snapshot().entities[0].transform
            );
            assert_eq!(normal.events.current(), quiet.events.current());
            assert!(normal.listener_mix().cues.is_empty());
            skipped.step(1. / 60., Input::default());
        }
        normal.step(1. / 60., next.clone());
        skipped.step(1. / 60., next);
        assert!(normal.play_camera().is_none());
        assert!(sequence.pose(sequence.ticks).particle_fraction.is_none());
        assert_eq!(
            normal.snapshot().entities[0].transform,
            skipped.snapshot().entities[0].transform
        );
        assert!(normal.snapshot().entities[2].body.is_none());
        assert!(normal.listener_mix().cues.is_empty() && skipped.listener_mix().cues.is_empty());
    }

    #[test]
    fn spatial_sound_uses_the_same_gate_and_tile_colliders_as_physics() {
        let mut project = room();
        let door = project.scene.entities[2].id;
        let mut sound = Entity::empty("Beyond the gate", [3., 0.3, 0.]);
        sound.sound = Some(crate::Sound2D {
            radius: Some(10.),
            ..Default::default()
        });
        let source = sound.id;
        project.scene.entities.push(sound);
        let mut walled = project.clone();
        walled.scene.tiles.push(crate::tilemap::Tile {
            cell: [1, 0],
            layer: crate::tilemap::Layer::Ground,
            texture: None,
            region: None,
        });
        let mut plain = Runtime::new(&project).unwrap();
        let mut blocked = Runtime::new(&walled).unwrap();
        let inputs = exposure_trace::read_inputs(REPLAY.as_bytes()).unwrap();
        for (index, input) in inputs.into_iter().enumerate() {
            plain.step(1. / 60., input.clone());
            blocked.step(1. / 60., input);
            if index == 0 {
                assert!(plain.sound_occluded(source));
            }
            if plain.events.current().contains(&Event::DoorOpened { door }) {
                assert!(plain.snapshot().entities[2].body.is_none());
                assert!(!plain.sound_occluded(source));
                assert!(blocked.sound_occluded(source));
                return;
            }
        }
        panic!("fixture did not open the gate");
    }
}
