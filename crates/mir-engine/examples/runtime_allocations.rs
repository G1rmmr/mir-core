//! Count CPU allocator calls for a saved game and an input replay.
#[path = "runtime_allocations/node_clone.rs"]
mod node_clone;
#[path = "runtime_allocations/queries.rs"]
mod queries;
#[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
#[path = "runtime_allocations/render_profile.rs"]
mod render_profile;
#[path = "runtime_allocations/multi_strip.rs"]
mod multi_strip;
#[path = "runtime_allocations/scale.rs"]
mod scale;
#[path = "runtime_allocations/tile_contacts.rs"]
mod tile_contacts;

use mir_engine::{
    Body, BodyKind, Entity, Project,
    package::GamePackage,
    runtime::{Input, PresentationFrame, Runtime},
};
use serde::Deserialize;
use std::{
    alloc::{GlobalAlloc, Layout, System},
    hint::black_box,
    sync::atomic::{AtomicUsize, Ordering},
};

struct CountingAllocator;
#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;
static CALLS: AtomicUsize = AtomicUsize::new(0);
static BYTES: AtomicUsize = AtomicUsize::new(0);
static TRACE_TICK: AtomicUsize = AtomicUsize::new(0);
static TRACES: AtomicUsize = AtomicUsize::new(0);
thread_local! {
    static IN_TRACE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
#[cfg(feature = "native-audio")]
thread_local! {
    static THREAD_ALLOCATIONS: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

#[cfg(feature = "native-audio")]
fn other_threads() -> (usize, usize) {
    let (local_calls, local_bytes) = THREAD_ALLOCATIONS.get();
    (
        CALLS.load(Ordering::Relaxed) - local_calls,
        BYTES.load(Ordering::Relaxed) - local_bytes,
    )
}

fn record(size: usize) {
    let tick = TRACE_TICK.load(Ordering::Relaxed);
    if tick != 0 {
        let nested = IN_TRACE.try_with(std::cell::Cell::get).unwrap_or(true);
        if nested {
            return;
        }
        if TRACES.load(Ordering::Relaxed) < 8 && TRACES.fetch_add(1, Ordering::Relaxed) < 8 {
            let _ = IN_TRACE.try_with(|busy| {
                busy.set(true);
                let thread = std::thread::current();
                let stack = std::backtrace::Backtrace::force_capture();
                eprintln!("ALLOC_TRACE tick={tick} bytes={size} thread={:?}\n{stack:#?}", thread.name());
                busy.set(false);
            });
        }
    }
    CALLS.fetch_add(1, Ordering::Relaxed);
    BYTES.fetch_add(size, Ordering::Relaxed);
    #[cfg(feature = "native-audio")]
    let _ = THREAD_ALLOCATIONS.try_with(|count| {
        let (calls, bytes) = count.get();
        count.set((calls + 1, bytes + size));
    });
}
// Count requests, including reallocations. System performs each operation with its original layout.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        record(size);
        unsafe { System.realloc(ptr, layout, size) }
    }
}
#[derive(Default, Debug)]
struct Sample {
    count: usize,
    calls: usize,
    bytes: usize,
}
impl Sample {
    fn merge(&mut self, sample: Self) {
        self.count += sample.count;
        self.calls += sample.calls;
        self.bytes += sample.bytes;
    }
    fn record<T>(&mut self, f: impl FnOnce() -> T) -> T {
        let calls = CALLS.load(Ordering::Relaxed);
        let bytes = BYTES.load(Ordering::Relaxed);
        let result = black_box(f());
        self.count += 1;
        self.calls += CALLS.load(Ordering::Relaxed) - calls;
        self.bytes += BYTES.load(Ordering::Relaxed) - bytes;
        result
    }
}
struct Transition {
    tick: usize,
    calls: usize,
    bytes: usize,
    frame_calls: usize,
    frame_bytes: usize,
    scene: String,
    restart: bool,
}

#[derive(Deserialize, serde::Serialize)]
struct Replay {
    ticks: usize,
    #[serde(flatten)]
    input: Input,
}

fn rapier_fixture(speed: f32) -> Result<(GamePackage, Vec<Replay>), Box<dyn std::error::Error>> {
    let mut project = Project::new("Rapier allocation fixture".into(), "empty")?;
    project.settings.two_dimensional = true;
    project.scene.rapier_props = true;

    for x in [-6., 6.] {
        let mut wall = Entity::sprite("Wall", [x, 0., 0.], [1., 12., 1.], [1.; 4]);
        wall.body = Some(Body {
            kind: BodyKind::Static,
            restitution: 1.,
            ..Default::default()
        });
        project.scene.entities.push(wall);
    }
    for (x, vx) in [(-3., speed), (3., -speed)] {
        let mut prop = Entity::sprite("Crate", [x, 0., 0.], [1.; 3], [1.; 4]);
        prop.body = Some(Body {
            gravity: 0.,
            restitution: 1.,
            initial_velocity: [vx, 0.],
            ..Default::default()
        });
        project.scene.entities.push(prop);
    }
    let replay = vec![Replay {
        ticks: 720,
        input: Input::default(),
    }];
    Ok((GamePackage::new(project), replay))
}

fn particle_fixture() -> Result<(GamePackage, Vec<Replay>), Box<dyn std::error::Error>> {
    use mir_engine::{Emitter, ParticleBurst, ParticleShape2D, ParticleSystem2D};
    let mut project = Project::new("Particle pool allocation fixture".into(), "empty")?;
    // Keep the emitter seed and replay identity stable across GPU runs.
    project.id = uuid::Uuid::from_u128(0x2f00);
    project.scene.id = uuid::Uuid::from_u128(0x2f01);
    project.settings.two_dimensional = true;
    let mut source = Entity::sprite("Emitter", [0.; 3], [0.25, 0.25, 1.], [1.; 4]);
    source.id = uuid::Uuid::from_u128(0x2f02);
    source.emitter = Some(Emitter {
        speed: 1.,
        lifetime: 0.5,
        system: Some(ParticleSystem2D {
            capacity: 1024,
            rate: 2400,
            bursts: vec![ParticleBurst { tick: 1, count: 1024 }],
            shape: ParticleShape2D::Disk { radius: 1. },
            gravity: [0., -1.],
            ..Default::default()
        }),
        ..Default::default()
    });
    project.scene.entities.push(source);
    project.validate()?;
    Ok((GamePackage::new(project), vec![Replay { ticks: 360, input: Input::default() }]))
}

fn gameplay_fixture(logic: bool) -> Result<(GamePackage, Vec<Replay>), Box<dyn std::error::Error>> {
    use mir_engine::{
        direction::{Action, Cue, Sequence, Trigger},
        gameplay::{Command, Sensor, Variable},
    };
    use uuid::Uuid;
    let mut project = Project::new("Gameplay allocation fixture".into(), "empty")?;
    project.settings.two_dimensional = true;
    let counter = Uuid::new_v4();
    project.settings.game_variables.insert(
        counter,
        Variable {
            name: "hits".into(),
            initial: 0.,
        },
    );
    let mut ball = Entity::sprite("Ball", [0.; 3], [0.25, 0.25, 1.], [1.; 4]);
    ball.gameplay.layer = 1;
    ball.gameplay.spawn_capacity = 8;
    let prototype = ball.id;
    let mut sensor = Entity::empty("Target", [2., 0., 0.]);
    sensor.gameplay.sensor = Some(Sensor {
        size: [0.5; 2],
        mask: 2,
    });
    let target = sensor.id;
    project.scene.entities.extend([ball, sensor]);
    let repeat = |name: &str, trigger, actions: Vec<Action>| Sequence {
        id: Uuid::new_v4(),
        name: name.into(),
        trigger,
        repeat: true,
        condition: None,
        cues: actions
            .into_iter()
            .map(|action| Cue {
                id: Uuid::new_v4(),
                tick: 0,
                action,
            })
            .collect(),
        timing_constraints: Vec::new(),
        clock: Default::default(),
    };
    project.scene.sequences.extend([
        repeat(
            "Fire",
            Trigger::ActionPressed {
                action: "jump".into(),
            },
            vec![Action::Gameplay {
                command: Command::Spawn {
                    prototype,
                    offset: [0.; 2],
                    velocity: [60., 0.],
                },
            }],
        ),
        repeat(
            "Hit",
            Trigger::Sensor {
                entity: target,
                entered: true,
            },
            vec![
                Action::DespawnSensorTarget,
                Action::Gameplay {
                    command: Command::AddVariable {
                        variable: counter,
                        delta: 1.,
                    },
                },
            ],
        ),
    ]);
    if logic {
        use mir_engine::{
            game_state::{Address, Field, Table, Value},
            logic_graph::{Graph, Node, Operand, Operation},
        };
        let group_id = Uuid::new_v4();
        let mut group = Entity::empty("Projectile assembly", [0.; 3]);
        group.id = group_id;
        group.group = true;
        group.gameplay.spawn_capacity = 8;
        project.scene.entities[0].parent = Some(group_id);
        project.scene.entities[0].gameplay.spawn_capacity = 0;
        project.scene.entities.push(group);
        let address = Address {
            table: Uuid::new_v4(),
            row: Uuid::new_v4(),
            field: Uuid::new_v4(),
        };
        project.settings.state_tables.insert(
            address.table,
            Table {
                name: "Progress".into(),
                capacity: 16,
                fields: vec![Field {
                    id: address.field,
                    name: "Hits".into(),
                    default: Value::Number(0.),
                }],
                initial_rows: std::collections::BTreeSet::from([address.row]),
            },
        );
        for sequence in std::mem::take(&mut project.scene.sequences) {
            let update = sequence.name == "Hit";
            let mut operations = sequence
                .cues
                .into_iter()
                .map(|cue| match cue.action {
                    Action::Gameplay {
                        command:
                            Command::Spawn {
                                offset, velocity, ..
                            },
                    } => Operation::Command {
                        command: Command::Spawn {
                            prototype: group_id,
                            offset,
                            velocity,
                        },
                    },
                    Action::Gameplay { command } => Operation::Command { command },
                    Action::DespawnSensorTarget => Operation::DespawnEventTarget,
                    _ => unreachable!(),
                })
                .collect::<Vec<_>>();
            if update {
                operations.push(Operation::WriteState {
                    address,
                    value: Operand::Variable { id: counter },
                });
            }
            let ids = operations
                .iter()
                .map(|_| Uuid::new_v4())
                .collect::<Vec<_>>();
            project.scene.logic_graphs.push(Graph {
                id: sequence.id,
                name: sequence.name,
                trigger: sequence.trigger,
                repeat: sequence.repeat,
                entry: ids[0],
                locals: [Value::Number(0.); mir_engine::logic_graph::LOCALS],
                nodes: operations
                    .into_iter()
                    .enumerate()
                    .map(|(i, operation)| Node {
                        id: ids[i],
                        position: [0, 0],
                        operation,
                        next: ids.get(i + 1).copied(),
                        otherwise: None,
                    })
                    .collect(),
                clock: Default::default(),
            });
        }
    }
    let trace = (0..180)
        .flat_map(|_| {
            [
                Replay {
                    ticks: 1,
                    input: Input {
                        jump: true,
                        ..Default::default()
                    },
                },
                Replay {
                    ticks: 3,
                    input: Input::default(),
                },
            ]
        })
        .collect();
    Ok((GamePackage::new(project), trace))
}

/// An emitter script sends a broadcast and a targeted user event with text every tick, a
/// listener script reads them, and a scene rule counts the targeted deliveries.
fn user_events_fixture(markers: bool) -> Result<(GamePackage, Vec<Replay>), Box<dyn std::error::Error>> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use mir_engine::{
        EventEmission,
        direction::{Action, Cue, Sequence, Trigger},
        gameplay::{Command, Variable},
        logic_graph::{Graph, Node, Operation},
    };
    use uuid::Uuid;
    let mut project = Project::new("User event allocation fixture".into(), "empty")?;
    project.events.insert(
        "pulse".into(),
        serde_json::from_value(serde_json::json!({"fields": {
            "strength": {"type": "number", "default": 1},
            "label": {"type": "string", "default": "pulse"},
            "mode": {"type": "enum", "options": ["soft", "hard"], "default": "soft"},
            "labels": {"type": "list", "item": {"type": "string"}, "max": 4, "default": ["pulse", "기본"]},
        }}))?,
    );
    let counter = Uuid::from_u128(0x99);
    project.settings.game_variables.insert(
        counter,
        Variable {
            name: "deliveries".into(),
            initial: 0.,
        },
    );
    let listener = Uuid::from_u128(0x33 | 0x44 << 64);
    for (name, id, path) in [
        (
            "Emitter",
            Uuid::from_u128(0x11 | 0x22 << 64),
            "scripts/emit.rs",
        ),
        ("Listener", listener, "scripts/listen.rs"),
    ] {
        let mut entity = Entity::empty(name, [0.; 3]);
        entity.id = id;
        entity.script = Some(path.into());
        project.scene.entities.push(entity);
        project
            .scripts
            .insert(path.into(), "// User event allocation fixture".into());
    }
    // "pulse" at 0, "label" at 5, "strength" at 10, "mode" at 18, "hard" at 22,
    // "a longer text payload" at 27.
    let data = "pulselabelstrengthmodehardaa longer text payloadlabels";
    let emit = wat::parse_str(format!(
        r#"(module
        (import "mir_v1" "user_event_begin" (func $begin (param i32 i32 i64 i64) (result i32)))
        (import "mir_v1" "user_event_number" (func $number (param i32 i32 f64)))
        (import "mir_v1" "user_event_text" (func $text (param i32 i32 i32 i32)))
        (import "mir_v1" "user_event_send" (func $send (result i32)))
        (memory (export "memory") 1)
        (data (i32.const 0) "{data}")
        (func (export "mir_fixed_update") (param f32 f32 f32 i32)
            (drop (call $begin (i32.const 0) (i32.const 5) (i64.const 0) (i64.const 0)))
            (call $text (i32.const 5) (i32.const 5) (i32.const 27) (i32.const 21))
            (if (i32.ne (call $send) (i32.const 1)) (then unreachable))
            (drop (call $begin (i32.const 0) (i32.const 5) (i64.const {lo}) (i64.const {hi})))
            (call $number (i32.const 10) (i32.const 8) (f64.const 3))
            (call $text (i32.const 18) (i32.const 4) (i32.const 22) (i32.const 4))
            (if (i32.ne (call $send) (i32.const 1)) (then unreachable))))"#,
        lo = listener.as_u128() as u64 as i64,
        hi = (listener.as_u128() >> 64) as u64 as i64,
    ))?;
    project
        .rust_modules
        .insert("scripts/emit.rs".into(), STANDARD.encode(&emit));
    let listen = wat::parse_str(format!(
        r#"(module
        (import "mir_v1" "move_by" (func $move (param f32 f32 f32)))
        (import "mir_v1" "event_count" (func $count (result i32)))
        (import "mir_v1" "event_user_is" (func $is (param i32 i32 i32) (result i32)))
        (import "mir_v1" "event_user_number" (func $number (param i32 i32 i32) (result f64)))
        (import "mir_v1" "event_user_text" (func $text (param i32 i32 i32 i32 i32) (result i32)))
        (import "mir_v1" "event_user_list_len" (func $len (param i32 i32 i32) (result i32)))
        (import "mir_v1" "event_user_list_text" (func $entry (param i32 i32 i32 i32 i32 i32) (result i32)))
        (memory (export "memory") 1)
        (data (i32.const 0) "{data}")
        (func (export "mir_fixed_update") (param f32 f32 f32 i32) (local $i i32)
            (block $done (loop $next
                (br_if $done (i32.ge_u (local.get $i) (call $count)))
                (if (call $is (local.get $i) (i32.const 0) (i32.const 5)) (then
                    (if (i32.lt_s (call $text (local.get $i) (i32.const 5) (i32.const 5) (i32.const 1024) (i32.const 256)) (i32.const 1))
                        (then unreachable))
                    (if (i32.lt_s (call $len (local.get $i) (i32.const 48) (i32.const 6)) (i32.const 1))
                        (then unreachable))
                    (if (i32.lt_s (call $entry (local.get $i) (i32.const 48) (i32.const 6) (i32.const 0) (i32.const 1024) (i32.const 256)) (i32.const 1))
                        (then unreachable))
                    (call $move (f32.demote_f64 (call $number (local.get $i) (i32.const 10) (i32.const 8))) (f32.const 0) (f32.const 0))))
                (local.set $i (i32.add (local.get $i) (i32.const 1)))
                (br $next)))))"#
    ))?;
    project
        .rust_modules
        .insert("scripts/listen.rs".into(), STANDARD.encode(&listen));
    let emission = EventEmission {
        event: "pulse".into(),
        target: Some(listener),
        payload: [
            ("label".into(), "authored pulse".into()),
            ("labels".into(), serde_json::json!(["authored"])),
        ].into_iter().collect(),
    };
    let trigger = Trigger::UserEvent { event: "pulse".into(), entity: Some(listener) };
    let node = Uuid::new_v4();
    project.scene.logic_graphs.push(Graph {
        id: Uuid::new_v4(),
        name: "Graph pulse".into(),
        trigger: trigger.clone(),
        repeat: true,
        entry: node,
        locals: [mir_engine::game_state::Value::Number(0.); mir_engine::logic_graph::LOCALS],
        nodes: vec![Node {
            id: node, position: [0, 0], operation: Operation::EmitUserEvent(emission.clone()),
            next: None, otherwise: None,
        }],
        clock: Default::default(),
    });
    project.scene.sequences.push(Sequence {
        id: Uuid::new_v4(),
        name: "Count deliveries".into(),
        trigger,
        repeat: true,
        condition: None,
        cues: vec![
            Cue {
                id: Uuid::new_v4(),
                tick: 0,
                action: Action::Gameplay {
                    command: Command::AddVariable {
                        variable: counter,
                        delta: 1.,
                    },
                },
            },
            Cue { id: Uuid::new_v4(), tick: 0, action: Action::EmitUserEvent(emission) },
        ],
        timing_constraints: Vec::new(),
        clock: Default::default(),
    });
    project.validate()?;
    let replay = vec![Replay {
        ticks: 720,
        input: Input::default(),
    }];
    let mut game = GamePackage::new(project);
    if markers {
        use mir_engine::animation::{AnimationAsset, AnimationSet};
        use mir_engine::authoring::{FrameClip, FrameExposure};
        let png = include_bytes!("../tests/fixtures/sprite.png");
        let image = Uuid::from_u128(901);
        let asset = Uuid::from_u128(902);
        let project = &mut game.project;
        project.events.insert("step".into(), Default::default());
        project.textures.insert(image, mir_engine::texture::TextureAsset::from_png("walk.png".into(), png)?);
        game.textures.insert(image, STANDARD.encode(png));
        let clip = FrameClip {
            looping: true,
            exposures_v1: [1, 2, 1].map(|ticks| {
                let mut key = FrameExposure::new(image, ticks, [2, 2]);
                key.event = Some("step".into());
                key
            }).into(),
            ..Default::default()
        };
        project.animation_assets.insert(asset, AnimationAsset {
            name: "Walk".into(),
            set: AnimationSet::new("Walk".into(), Some(clip), None),
        });
        for id in [903, 904] {
            let mut entity = Entity::sprite("Walker", [0.; 3], [1.; 3], [1.; 4]);
            entity.id = Uuid::from_u128(id);
            entity.animation_asset = Some(asset);
            project.scene.entities.push(entity);
        }
        game.validate()?;
    }
    Ok((game, replay))
}

/// Every `mir_v2` group in one scene: lifecycle, collision and sensor callbacks, user
/// events each tick, random numbers, transforms, cross-entity fields, a component query,
/// tint, UI text and sound cues. With `traps`, one more script fails every seventh tick
/// (its diagnostics allocate, so that run is not measured for zero allocations).
fn script_v2_fixture(
    traps: bool,
) -> Result<(GamePackage, Vec<Replay>), Box<dyn std::error::Error>> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use mir_engine::{
        ComponentDefinition, FieldDefinition, FieldType, SystemDefinition,
        gameplay::{Sensor, Variable},
    };
    use std::collections::BTreeMap;
    use uuid::Uuid;
    let mut project = Project::new("Script ABI v2 allocation fixture".into(), "empty")?;
    // Compare the same game and replay hashes across render backends.
    project.id = Uuid::from_u128(0x2f10);
    project.scene.id = Uuid::from_u128(0x2f11);
    project.settings.two_dimensional = true;
    project.settings.script_limits.consecutive_traps = 3;
    project.events.insert(
        "pulse".into(),
        serde_json::from_value(serde_json::json!({"fields": {}}))?,
    );
    project.components.insert(
        "Pulsing".into(),
        ComponentDefinition {
            fields: BTreeMap::from([(
                "level".into(),
                FieldDefinition {
                    kind: FieldType::Number,
                    default: 0.into(),
                },
            )]),
        },
    );
    let variables = [
        (0x91, "events"),
        (0x92, "collisions"),
        (0x93, "sensors"),
        (0x94, "starts"),
    ];
    for (id, name) in variables {
        project.settings.game_variables.insert(
            Uuid::from_u128(id),
            Variable {
                name: name.into(),
                initial: 0.,
            },
        );
    }
    let halves = |id: Uuid| {
        (
            id.as_u128() as u64 as i64,
            (id.as_u128() >> 64) as u64 as i64,
        )
    };
    let id = |n: u128| Uuid::from_u128(n | 0x77 << 64);
    let mut add = |mut entity: Entity, n: u128, script: Option<&str>| {
        entity.id = id(n);
        entity.script = script.map(Into::into);
        project.scene.entities.push(entity);
    };
    for (n, x) in [(1, -6.), (2, 6.)] {
        let mut wall = Entity::sprite("Wall", [x, 0., 0.], [1., 12., 1.], [1.; 4]);
        wall.body = Some(Body {
            kind: BodyKind::Static,
            restitution: 1.,
            ..Default::default()
        });
        add(wall, n, None);
    }
    let mut crate_body = Entity::sprite("Crate", [-3., 0., 0.], [1.; 3], [1.; 4]);
    crate_body.body = Some(Body {
        gravity: 0.,
        restitution: 1.,
        initial_velocity: [12., 0.],
        ..Default::default()
    });
    add(crate_body, 3, Some("scripts/crate.rs"));
    let mut sensor = Entity::empty("Gate", [0., 0., 0.]);
    sensor.gameplay.sensor = Some(Sensor {
        size: [1., 12.],
        mask: u32::MAX,
    });
    add(sensor, 4, Some("scripts/gate.rs"));
    add(
        Entity::empty("Director", [0., 20., 0.]),
        5,
        Some("scripts/director.rs"),
    );
    let mut target = Entity::sprite("Target", [0., 30., 0.], [1.; 3], [1.; 4]);
    target.components.insert(
        "Pulsing".into(),
        BTreeMap::from([("level".into(), 0.into())]),
    );
    add(target, 6, None);
    add(Entity::empty("Marker", [0., 40., 0.]), 7, None);
    let mut label = Entity::ui_control(mir_engine::UiKind::Label, [0., 0., 0.]);
    label.ui.as_mut().unwrap().caption = "Waiting".into();
    add(label, 8, None);
    let mut speaker = Entity::empty("Speaker", [0., 50., 0.]);
    speaker.sound = Some(mir_engine::Sound2D {
        source: Some("sounds/tick.wav".into()),
        autoplay: false,
        ..Default::default()
    });
    add(speaker, 9, None);
    if traps {
        add(
            Entity::empty("Faulty", [0., 60., 0.]),
            10,
            Some("scripts/faulty.rs"),
        );
    }
    project.systems.push(SystemDefinition {
        name: "Pulse".into(),
        script: "scripts/pulse.rs".into(),
        query: vec!["Pulsing".into()],
        enabled: true,
        while_paused: false,
    });
    let bump = |variable: u128| {
        let (lo, hi) = halves(Uuid::from_u128(variable));
        format!("(call $add (i64.const {lo}) (i64.const {hi}) (f64.const 1))")
    };
    let (marker, target, label, speaker) =
        (halves(id(7)), halves(id(6)), halves(id(8)), halves(id(9)));
    // "Pulsing" at 0, "level" at 7, "pulse" at 12, "Score!" at 17.
    let module = |body: &str| {
        format!(
            r#"(module
            (import "mir_v1" "game_add_variable" (func $add (param i64 i64 f64)))
            (import "mir_v1" "user_event_begin" (func $begin (param i32 i32 i64 i64) (result i32)))
            (import "mir_v1" "user_event_send" (func $send (result i32)))
            (import "mir_v1" "event_user_is" (func $is (param i32 i32 i32) (result i32)))
            (import "mir_v2" "tick" (func $tick (result i64)))
            (import "mir_v2" "random_u32" (func $random (result i32)))
            (import "mir_v2" "set_position" (func $set (param i64 i64 f32 f32 f32)))
            (import "mir_v2" "set_field_number" (func $field (param i64 i64 i32 i32 i32 i32 f64)))
            (import "mir_v2" "query_begin" (func $query (param i32 i32) (result i32)))
            (import "mir_v2" "query_entity" (func $at (param i32 i32) (result i64)))
            (import "mir_v2" "set_tint" (func $tint (param i64 i64 f32 f32 f32 f32)))
            (import "mir_v2" "set_ui_text" (func $text (param i64 i64 i32 i32) (result i32)))
            (import "mir_v2" "play_sound" (func $play (param i64 i64 f32) (result i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "PulsinglevelpulseScore!")
            {body})"#
        )
    };
    let lifecycle = |name: &str, body: &str| {
        format!(r#"(func (export "{name}") (param f32 f32 f32 i32 i32) {body})"#)
    };
    let modules = [
        ("scripts/crate.rs", lifecycle("mir_collision", &bump(0x92))),
        ("scripts/gate.rs", lifecycle("mir_sensor", &bump(0x93))),
        (
            "scripts/director.rs",
            [
                lifecycle("mir_start", &bump(0x94)),
                lifecycle(
                    "mir_event",
                    &format!(
                        "(if (call $is (local.get 4) (i32.const 12) (i32.const 5)) (then {}))",
                        bump(0x91)
                    ),
                ),
                format!(
                    r#"(func (export "mir_fixed_update") (param f32 f32 f32 i32) (local $r i32)
                    (local.set $r (call $random))
                    (call $set (i64.const {m0}) (i64.const {m1})
                        (f32.convert_i32_u (i32.and (local.get $r) (i32.const 255))) (f32.const 40) (f32.const 0))
                    (call $field (i64.const {t0}) (i64.const {t1}) (i32.const 0) (i32.const 7) (i32.const 7) (i32.const 5)
                        (f64.convert_i32_u (i32.and (local.get $r) (i32.const 1023))))
                    (if (i32.ne (call $query (i32.const 0) (i32.const 7)) (i32.const 1)) (then unreachable))
                    (if (i64.ne (call $at (i32.const 0) (i32.const 0)) (i64.const {t0})) (then unreachable))
                    (call $tint (i64.const {t0}) (i64.const {t1})
                        (f32.div (f32.convert_i32_u (i32.and (local.get $r) (i32.const 255))) (f32.const 255))
                        (f32.const 0.5) (f32.const 0.5) (f32.const 1))
                    (if (i32.eqz (call $text (i64.const {l0}) (i64.const {l1}) (i32.const 17) (i32.const 6))) (then unreachable))
                    (if (i32.eqz (call $play (i64.const {s0}) (i64.const {s1}) (f32.const 0.25))) (then unreachable)))"#,
                    m0 = marker.0, m1 = marker.1, t0 = target.0, t1 = target.1,
                    l0 = label.0, l1 = label.1, s0 = speaker.0, s1 = speaker.1,
                ),
            ]
            .concat(),
        ),
        (
            "scripts/pulse.rs",
            r#"(func (export "mir_update") (param f32 f32 f32 i32)
                (if (i64.lt_s (call $tick) (i64.const 1)) (then unreachable))
                (drop (call $begin (i32.const 12) (i32.const 5) (i64.const 0) (i64.const 0)))
                (if (i32.ne (call $send) (i32.const 1)) (then unreachable)))"#
                .to_owned(),
        ),
        (
            "scripts/faulty.rs",
            r#"(func (export "mir_fixed_update") (param f32 f32 f32 i32)
                (if (i64.eqz (i64.rem_u (call $tick) (i64.const 7))) (then unreachable)))"#
                .to_owned(),
        ),
    ];
    for (path, body) in modules {
        project
            .scripts
            .insert(path.into(), "// Script ABI v2 allocation fixture".into());
        project
            .rust_modules
            .insert(path.into(), STANDARD.encode(wat::parse_str(module(&body))?));
    }
    project.validate()?;
    let replay = vec![Replay {
        ticks: 720,
        input: Input::default(),
    }];
    Ok((GamePackage::new(project), replay))
}

fn compare_gameplay_rules() -> Result<(), Box<dyn std::error::Error>> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use mir_engine::{
        direction::{Action, Cue, Sequence, Trigger},
        gameplay::{Command, Variable},
    };
    use std::time::Instant;
    use uuid::Uuid;

    const COMMANDS: usize = 64;
    const WARMUP: usize = 300;
    const SAMPLES: usize = 3_000;
    let counter = Uuid::from_u128(17);
    let mut project = Project::new("Rule timing".into(), "empty")?;
    project.scene.entities.push(Entity::empty("Logic", [0.; 3]));
    project.settings.game_variables.insert(
        counter,
        Variable {
            name: "counter".into(),
            initial: 0.,
        },
    );
    let mut rules = project.clone();
    for index in 0..COMMANDS {
        rules.scene.sequences.push(Sequence {
            id: Uuid::new_v4(),
            name: format!("Increment {index}"),
            trigger: Trigger::ActionPressed {
                action: "jump".into(),
            },
            repeat: true,
            condition: None,
            cues: vec![Cue {
                id: Uuid::new_v4(),
                tick: 0,
                action: Action::Gameplay {
                    command: Command::AddVariable {
                        variable: counter,
                        delta: 1.,
                    },
                },
            }],
            timing_constraints: Vec::new(),
            clock: Default::default(),
        });
    }

    let mut graphs = project.clone();
    use mir_engine::logic_graph::{Graph, Node, Operation};
    let ids = std::array::from_fn::<_, COMMANDS, _>(|_| Uuid::new_v4());
    graphs.scene.logic_graphs.push(Graph {
        id: Uuid::new_v4(),
        name: "Increment counters".into(),
        trigger: Trigger::ActionPressed {
            action: "jump".into(),
        },
        repeat: true,
        entry: ids[0],
        locals: [mir_engine::game_state::Value::Number(0.); mir_engine::logic_graph::LOCALS],
        nodes: ids
            .iter()
            .enumerate()
            .map(|(i, &id)| Node {
                id,
                position: [0, 0],
                operation: Operation::Command {
                    command: Command::AddVariable {
                        variable: counter,
                        delta: 1.,
                    },
                },
                next: ids.get(i + 1).copied(),
                otherwise: None,
            })
            .collect(),
        clock: Default::default(),
    });
    let mut wasm = project.clone();
    let script = "scripts/timing.rs";
    wasm.scene.entities[0].script = Some(script.into());
    wasm.scripts
        .insert(script.into(), "// MIR SDK ABI benchmark".into());
    let module = wat::parse_str(format!(
        r#"(module
        (import "mir_v1" "state" (func $state (param i32) (result f64)))
        (import "mir_v1" "set_state" (func $set (param i32 f64)))
        (import "mir_v1" "game_add_variable" (func $add (param i64 i64 f64)))
        (func (export "mir_fixed_update") (param f32 f32 f32 i32) (local $i i32)
            (if (i32.eqz (i32.and (local.get 3) (i32.const 1)))
                (then (call $set (i32.const 0) (f64.const 0)) return))
            (if (f64.ne (call $state (i32.const 0)) (f64.const 0)) (then return))
            (call $set (i32.const 0) (f64.const 1))
            (local.set $i (i32.const {COMMANDS}))
            (loop $next
                (call $add (i64.const 17) (i64.const 0) (f64.const 1))
                (local.set $i (i32.sub (local.get $i) (i32.const 1)))
                (br_if $next (local.get $i)))))"#
    ))?;
    wasm.rust_modules
        .insert(script.into(), STANDARD.encode(&module));

    for active in [false, true] {
        for (name, authored) in [
            ("baseline", &project),
            ("scene rules", &rules),
            ("logic graph", &graphs),
            ("Wasm SDK ABI", &wasm),
        ] {
            let start = Instant::now();
            let mut runtime = Runtime::from_current_scene(authored)?;
            let load_ms = start.elapsed().as_secs_f64() * 1000.;
            for _ in 0..WARMUP {
                runtime.step(1. / 60., Input::default());
                runtime.step(
                    1. / 60.,
                    Input {
                        jump: active,
                        ..Default::default()
                    },
                );
            }
            let mut sample = Sample::default();
            let mut timings = Vec::with_capacity(SAMPLES);
            for _ in 0..SAMPLES {
                runtime.step(1. / 60., Input::default());
                let start = Instant::now();
                sample.record(|| {
                    runtime.step(
                        1. / 60.,
                        Input {
                            jump: active,
                            ..Default::default()
                        },
                    )
                });
                timings.push(start.elapsed());
            }
            let expected = if active && name != "baseline" {
                (WARMUP + SAMPLES) * COMMANDS
            } else {
                0
            };
            assert_eq!(runtime.game_variable(counter), Some(expected as f64));
            assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
            assert_eq!(sample.calls, 0, "{name} allocated during simulation");
            timings.sort_unstable();
            let us = |p: usize| timings[(p * SAMPLES).div_ceil(100) - 1].as_secs_f64() * 1e6;
            let scenario = if active { "64 commands" } else { "idle" };
            println!(
                "{scenario}, {name}: p50 {:.2} µs, p95 {:.2} µs, p99 {:.2} µs, {} allocations, load {load_ms:.2} ms",
                us(50),
                us(95),
                us(99),
                sample.calls
            );
        }
    }
    println!("Wasm guest size: {} bytes", module.len());
    Ok(())
}

/// A gun script fires a two-node bullet prefab every sixth tick into three slots, despawning
/// the oldest bullet as it fires, so every other shot is refused while the slot frees at
/// the next boundary. Bullets detach their component before the slot is reused.
fn prefab_spawn_fixture(
    trail_tags: &[&str],
) -> Result<(GamePackage, Vec<Replay>), Box<dyn std::error::Error>> {
    use mir_engine::{ComponentDefinition, FieldDefinition, FieldType, Prefab};
    let mut project = Project::new("Prefab spawn allocation fixture".into(), "empty")?;
    project.settings.two_dimensional = true;
    project.components.insert(
        "Damage".into(),
        ComponentDefinition {
            fields: [
                ("amount".into(), FieldDefinition {
                    kind: FieldType::Number,
                    default: serde_json::json!(1),
                }),
                ("channel".into(), FieldDefinition {
                    kind: FieldType::String,
                    default: serde_json::json!(""),
                }),
                ("offset".into(), FieldDefinition {
                    kind: FieldType::Vec2,
                    default: serde_json::json!([0, 0]),
                }),
                ("tags".into(), FieldDefinition {
                    kind: FieldType::List { item: Box::new(FieldType::String), max: 3 },
                    default: serde_json::json!([]),
                }),
            ].into(),
        },
    );
    let mut bullet = Entity::sprite("Bullet", [0.; 3], [0.2, 0.2, 1.], [1., 1., 0., 1.]);
    bullet.body = Some(Body {
        gravity: 0.,
        ..Default::default()
    });
    bullet.components.insert(
        "Damage".into(),
        [
            ("amount".into(), serde_json::json!(3)),
            ("channel".into(), serde_json::json!("charged spark")),
            ("offset".into(), serde_json::json!([1.5, -2.5])),
            ("tags".into(), serde_json::json!(["plasma", "charged"])),
        ].into(),
    );
    let detach_script = "scripts/detach_damage.rs";
    project.systems.push(mir_engine::SystemDefinition {
        name: "DetachDamage".into(),
        script: detach_script.into(),
        query: vec!["Damage".into()],
        enabled: true,
        while_paused: false,
    });
    let mut trail = Entity::sprite("Trail", [-0.3, 0., 0.], [0.1; 3], [1., 0.5, 0., 1.]);
    trail.parent = Some(bullet.id);
    // Both reserved rows have independently owned structured fields, and the system
    // detaches both before the slot is reused. The child deliberately differs from
    // the root so an incorrect copy between dense rows is detected.
    trail.components.insert(
        "Damage".into(),
        [
            ("amount".into(), serde_json::json!(7)),
            ("channel".into(), serde_json::json!("trail residue")),
            ("offset".into(), serde_json::json!([-3.5, 4.5])),
            ("tags".into(), serde_json::json!(trail_tags)),
        ].into(),
    );
    let prefab = uuid::Uuid::from_u128(0xb011e7);
    project.prefabs.insert(
        prefab,
        Prefab {
            id: prefab,
            name: "Bullet".into(),
            max_instances: 3,
            entities: vec![bullet, trail],
        },
    );
    let path = "scripts/gun.rs";
    let mut gun = Entity::sprite("Gun", [-4., 0., 0.], [0.5; 3], [0.5, 0.5, 0.5, 1.]);
    gun.script = Some(path.into());
    project.scene.entities.push(gun);
    project
        .scripts
        .insert(path.into(), "// Prefab spawn allocation fixture".into());
    let wat = r#"(module
        (import "mir_v2" "tick" (func $tick (result i64)))
        (import "mir_v2" "spawn" (func $spawn (param i64 i64 f32 f32 f32 f32 f32) (result i32)))
        (import "mir_v2" "spawned" (func $spawned (param i32) (result i64)))
        (import "mir_v2" "despawn" (func $despawn (param i64 i64) (result i32)))
        (memory (export "memory") 1)
        (global $slot (mut i32) (i32.const 0))
        (func (export "mir_fixed_update") (param f32 f32 f32 i32) (local $at i32)
            (if (i64.eqz (i64.rem_u (call $tick) (i64.const 6))) (then
                (local.set $at (i32.mul (global.get $slot) (i32.const 16)))
                (if (i64.ne (i64.load (local.get $at)) (i64.const 0)) (then
                    (drop (call $despawn (i64.load (local.get $at)) (i64.load offset=8 (local.get $at))))))
                (if (call $spawn (i64.const 0xb011e7) (i64.const 0)
                        (f32.const -4) (f32.const 0) (f32.const 0.5) (f32.const 6) (f32.const 1))
                    (then
                        (i64.store (local.get $at) (call $spawned (i32.const 0)))
                        (i64.store offset=8 (local.get $at) (call $spawned (i32.const 1)))))
                (global.set $slot (i32.rem_u (i32.add (global.get $slot) (i32.const 1)) (i32.const 3)))))))"#;
    use base64::Engine as _;
    project
        .scripts
        .insert(detach_script.into(), "// Detach the spawned component".into());
    let detach = r#"(module
        (import "mir_v1" "remove_component" (func $detach (param i32 i32)))
        (import "mir_v2" "tick" (func $tick (result i64)))
        (memory (export "memory") 1)
        (data (i32.const 0) "Damage")
        (func (export "mir_update") (param f32 f32 f32 i32)
            (if (i64.eq (i64.rem_u (call $tick) (i64.const 6)) (i64.const 3))
                (then (call $detach (i32.const 0) (i32.const 6))))))"#;
    project.rust_modules.insert(
        detach_script.into(),
        base64::engine::general_purpose::STANDARD.encode(wat::parse_str(detach)?),
    );
    project.rust_modules.insert(
        path.into(),
        base64::engine::general_purpose::STANDARD.encode(wat::parse_str(wat)?),
    );
    project.validate()?;
    let replay = vec![Replay {
        ticks: 720,
        input: Input::default(),
    }];
    Ok((GamePackage::new(project), replay))
}

/// The paths the plain spawn fixture leaves out. Every sixth tick a gun script fires a
/// bullet (prefab default velocity off), spawns a body-less spark parented under it and
/// emits a user event; a scene rule then spawns an animated flash at the gun and reparents
/// an authored entity. Three ticks later the script queries the flashes, including spawned
/// rows, and despawns them, and parents another authored entity under the bullet that
/// leaves next, so despawning it cascades to its spark and detaches that entity.
fn prefab_cascade_fixture() -> Result<(GamePackage, Vec<Replay>), Box<dyn std::error::Error>> {
    use base64::Engine as _;
    use mir_engine::{
        ComponentDefinition, FieldDefinition, FieldType, Prefab,
        animation::{AnimationSet, State},
        direction::{Action, Cue, Sequence, Trigger},
        gameplay::Command,
    };
    use uuid::Uuid;
    let mut project = Project::new("Prefab cascade allocation fixture".into(), "empty")?;
    project.settings.two_dimensional = true;
    for name in ["Damage", "Glow"] {
        project.components.insert(
            name.into(),
            ComponentDefinition {
                fields: [(
                    "amount".into(),
                    FieldDefinition {
                        kind: FieldType::Number,
                        default: serde_json::json!(1),
                    },
                )]
                .into(),
            },
        );
    }
    project.events.insert(
        "fire".into(),
        serde_json::from_value(serde_json::json!({"fields": {}}))?,
    );
    let mut bullet = Entity::sprite("Bullet", [0.; 3], [0.2, 0.2, 1.], [1., 1., 0., 1.]);
    bullet.body = Some(Body {
        gravity: 0.,
        ..Default::default()
    });
    bullet.components.insert(
        "Damage".into(),
        [("amount".to_string(), serde_json::json!(3))].into(),
    );
    let mut spark = Entity::sprite("Spark", [0.; 3], [0.1; 3], [1., 0.8, 0.2, 1.]);
    spark.components.insert(
        "Damage".into(),
        [("amount".to_string(), serde_json::json!(1))].into(),
    );
    let mut flash = Entity::sprite("Flash", [0.; 3], [0.4; 3], [1., 1., 1., 1.]);
    flash.components.insert(
        "Glow".into(),
        [("amount".to_string(), serde_json::json!(2))].into(),
    );
    let state = State::new("Burst".into());
    flash.animation_set = Some(AnimationSet {
        entry: state.id,
        states: vec![state],
        start_png: None,
        joints: Vec::new(),
    });
    let (bullet_id, spark_id, flash_id) = (
        Uuid::from_u128(0xb011e7),
        Uuid::from_u128(0x5a4c),
        Uuid::from_u128(0xf1a5),
    );
    for (id, name, entity, max_instances) in [
        (bullet_id, "Bullet", bullet, 3),
        (spark_id, "Spark", spark, 3),
        (flash_id, "Flash", flash, 2),
    ] {
        project.prefabs.insert(
            id,
            Prefab {
                id,
                name: name.into(),
                max_instances,
                entities: vec![entity],
            },
        );
    }
    let path = "scripts/gun.rs";
    let mut gun = Entity::sprite("Gun", [-4., 0., 0.], [0.5; 3], [0.5, 0.5, 0.5, 1.]);
    gun.script = Some(path.into());
    let gun_id = gun.id;
    let mut tag = Entity::sprite("Tag", [0., 0.5, 0.], [0.1; 3], [0., 1., 0., 1.]);
    tag.id = Uuid::from_u128(0x7a6);
    let mut badge = Entity::sprite("Badge", [0., -0.5, 0.], [0.1; 3], [0., 0., 1., 1.]);
    badge.id = Uuid::from_u128(0x7a7);
    project.scene.entities.extend([gun, tag, badge]);
    project
        .scripts
        .insert(path.into(), "// Prefab cascade allocation fixture".into());
    let wat = r#"(module
        (import "mir_v1" "user_event_begin" (func $begin (param i32 i32 i64 i64) (result i32)))
        (import "mir_v1" "user_event_send" (func $send (result i32)))
        (import "mir_v2" "tick" (func $tick (result i64)))
        (import "mir_v2" "spawn" (func $spawn (param i64 i64 f32 f32 f32 f32 f32) (result i32)))
        (import "mir_v2" "spawned" (func $spawned (param i32) (result i64)))
        (import "mir_v2" "despawn" (func $despawn (param i64 i64) (result i32)))
        (import "mir_v2" "set_parent" (func $parent (param i64 i64 i64 i64)))
        (import "mir_v2" "query_begin" (func $query (param i32 i32) (result i32)))
        (import "mir_v2" "query_entity" (func $at (param i32 i32) (result i64)))
        (memory (export "memory") 1)
        (data (i32.const 64) "Glowfire")
        (global $slot (mut i32) (i32.const 0))
        (func (export "mir_fixed_update") (param f32 f32 f32 i32)
            (local $at i32) (local $i i32) (local $n i32) (local $lo i64) (local $hi i64)
            (local.set $n (call $query (i32.const 64) (i32.const 4)))
            (local.set $at (i32.mul (global.get $slot) (i32.const 16)))
            (if (i64.eq (i64.rem_u (call $tick) (i64.const 6)) (i64.const 3)) (then
                (block $done (loop $next
                    (br_if $done (i32.ge_u (local.get $i) (local.get $n)))
                    (drop (call $despawn (call $at (local.get $i) (i32.const 0))
                        (call $at (local.get $i) (i32.const 1))))
                    (local.set $i (i32.add (local.get $i) (i32.const 1)))
                    (br $next)))
                (call $parent (i64.const 0x7a6) (i64.const 0)
                    (i64.load (local.get $at)) (i64.load offset=8 (local.get $at)))))
            (if (i64.eqz (i64.rem_u (call $tick) (i64.const 6))) (then
                (if (i64.ne (i64.load (local.get $at)) (i64.const 0)) (then
                    (drop (call $despawn (i64.load (local.get $at)) (i64.load offset=8 (local.get $at))))))
                (if (call $spawn (i64.const 0xb011e7) (i64.const 0)
                        (f32.const -4) (f32.const 0) (f32.const 0.5) (f32.const 6) (f32.const 1))
                    (then
                        (local.set $lo (call $spawned (i32.const 0)))
                        (local.set $hi (call $spawned (i32.const 1)))
                        (i64.store (local.get $at) (local.get $lo))
                        (i64.store offset=8 (local.get $at) (local.get $hi))
                        (if (call $spawn (i64.const 0x5a4c) (i64.const 0)
                                (f32.const -4) (f32.const 0) (f32.const 0) (f32.const nan) (f32.const nan))
                            (then (call $parent (call $spawned (i32.const 0)) (call $spawned (i32.const 1))
                                (local.get $lo) (local.get $hi))))))
                (if (i32.ne (call $begin (i32.const 68) (i32.const 4) (i64.const 0) (i64.const 0)) (i32.const 1))
                    (then unreachable))
                (if (i32.ne (call $send) (i32.const 1)) (then unreachable))
                (global.set $slot (i32.rem_u (i32.add (global.get $slot) (i32.const 1)) (i32.const 3)))))))"#;
    project.rust_modules.insert(
        path.into(),
        base64::engine::general_purpose::STANDARD.encode(wat::parse_str(wat)?),
    );
    let cue = |command| Cue {
        id: Uuid::new_v4(),
        tick: 0,
        action: Action::Gameplay { command },
    };
    project.scene.sequences.push(Sequence {
        id: Uuid::new_v4(),
        name: "Flash".into(),
        trigger: Trigger::UserEvent {
            event: "fire".into(),
            entity: None,
        },
        repeat: true,
        condition: None,
        cues: vec![
            cue(Command::SpawnPrefab {
                prefab: flash_id,
                anchor: Some(gun_id),
                offset: [0.5, 0.5],
                rotation: 0.,
                velocity: [0.; 2],
            }),
            cue(Command::SetParent {
                entity: Uuid::from_u128(0x7a7),
                parent: Some(gun_id),
            }),
        ],
        timing_constraints: Vec::new(),
        clock: Default::default(),
    });
    project.validate()?;
    let replay = vec![Replay {
        ticks: 720,
        input: Input::default(),
    }];
    Ok((GamePackage::new(project), replay))
}

/// Scripted spawns: a gun script fires a bullet every fifth tick into three slots and sends
/// it a targeted user event. Each bullet carries a body, a number component and a `mir_v2`
/// script with every lifecycle callback; it bounces off a wall and despawns itself after 20
/// ticks, so rows are refused and reused. Its spark child runs a `mir_v1` tick script.
/// Game variables count starts, stops, events, collisions and starts that saw state left
/// by an earlier occupant.
fn prefab_scripts_fixture() -> Result<(GamePackage, Vec<Replay>), Box<dyn std::error::Error>> {
    use base64::Engine as _;
    use mir_engine::{ComponentDefinition, FieldDefinition, FieldType, Prefab, gameplay::Variable};
    use uuid::Uuid;
    let mut project = Project::new("Prefab script allocation fixture".into(), "empty")?;
    project.settings.two_dimensional = true;
    for (id, name) in [
        (0xa1, "starts"),
        (0xa2, "stops"),
        (0xa3, "dirty"),
        (0xa4, "events"),
        (0xa5, "collisions"),
    ] {
        project.settings.game_variables.insert(
            Uuid::from_u128(id),
            Variable {
                name: name.into(),
                initial: 0.,
            },
        );
    }
    project.events.insert(
        "Ping".into(),
        serde_json::from_value(serde_json::json!({"fields": {}}))?,
    );
    project.components.insert(
        "Damage".into(),
        ComponentDefinition {
            fields: [(
                "amount".into(),
                FieldDefinition {
                    kind: FieldType::Number,
                    default: serde_json::json!(1),
                },
            )]
            .into(),
        },
    );
    let mut wall = Entity::sprite("Wall", [-2., 0., 0.], [0.5, 6., 1.], [1.; 4]);
    wall.body = Some(Body {
        kind: BodyKind::Static,
        restitution: 1.,
        ..Default::default()
    });
    project.scene.entities.push(wall);
    let mut bullet = Entity::sprite("Bullet", [0.; 3], [0.2, 0.2, 1.], [1., 1., 0., 1.]);
    bullet.body = Some(Body {
        gravity: 0.,
        restitution: 1.,
        ..Default::default()
    });
    bullet.components.insert(
        "Damage".into(),
        [("amount".to_string(), serde_json::json!(3))].into(),
    );
    bullet.script = Some("scripts/bullet.rs".into());
    let mut spark = Entity::sprite("Spark", [-0.3, 0., 0.], [0.1; 3], [1., 0.5, 0., 1.]);
    spark.parent = Some(bullet.id);
    spark.script = Some("scripts/spark.rs".into());
    let prefab = Uuid::from_u128(0xb011e7);
    project.prefabs.insert(
        prefab,
        Prefab {
            id: prefab,
            name: "Bullet".into(),
            max_instances: 3,
            entities: vec![bullet, spark],
        },
    );
    let mut gun = Entity::sprite("Gun", [-4., 0., 0.], [0.5; 3], [0.5, 0.5, 0.5, 1.]);
    gun.script = Some("scripts/gun.rs".into());
    project.scene.entities.push(gun);
    let bump = |n: u32| format!("(call $add (i64.const {n}) (i64.const 0) (f64.const 1))");
    let modules = [
        (
            "scripts/gun.rs",
            r#"(module
            (import "mir_v1" "user_event_begin" (func $begin (param i32 i32 i64 i64) (result i32)))
            (import "mir_v1" "user_event_send" (func $send (result i32)))
            (import "mir_v2" "tick" (func $tick (result i64)))
            (import "mir_v2" "spawn" (func $spawn (param i64 i64 f32 f32 f32 f32 f32) (result i32)))
            (import "mir_v2" "spawned" (func $spawned (param i32) (result i64)))
            (memory (export "memory") 1)
            (data (i32.const 0) "Ping")
            (func (export "mir_fixed_update") (param f32 f32 f32 i32)
                (if (i64.eqz (i64.rem_u (call $tick) (i64.const 5))) (then
                    (if (call $spawn (i64.const 0xb011e7) (i64.const 0)
                            (f32.const -3.5) (f32.const 0) (f32.const 0) (f32.const 6) (f32.const 0.5))
                        (then
                            (if (i32.ne (call $begin (i32.const 0) (i32.const 4)
                                    (call $spawned (i32.const 0)) (call $spawned (i32.const 1)))
                                    (i32.const 1))
                                (then unreachable))
                            (if (i32.ne (call $send) (i32.const 1)) (then unreachable))))))))"#
                .to_owned(),
        ),
        (
            "scripts/bullet.rs",
            format!(
                r#"(module
            (import "mir_v1" "game_add_variable" (func $add (param i64 i64 f64)))
            (import "mir_v1" "state" (func $get (param i32) (result f64)))
            (import "mir_v1" "set_state" (func $set (param i32 f64)))
            (import "mir_v2" "random_u32" (func $random (result i32)))
            (import "mir_v2" "despawn" (func $despawn (param i64 i64) (result i32)))
            (import "mir_v1" "game_variable" (func $var (param i64 i64) (result f64)))
            (memory (export "memory") 1)
            (global $g (export "g") (mut i32) (i32.const 0))
            (func (export "mir_start") (param f32 f32 f32 i32 i32)
                (if (i32.or (i32.or (f64.ne (call $get (i32.const 0)) (f64.const 0)) (global.get $g))
                        (i32.load (i32.const 1024)))
                    (then {dirty}))
                (call $set (i32.const 0) (f64.const 1))
                (global.set $g (i32.const 1))
                (i32.store (i32.const 1024) (call $random))
                (i32.store (i32.const 1024) (i32.or (i32.load (i32.const 1024)) (i32.const 1)))
                {starts})
            (func (export "mir_fixed_update") (param f32 f32 f32 i32)
                (call $set (i32.const 1) (f64.add (call $get (i32.const 1)) (f64.const 1)))
                (if (f64.eq (call $get (i32.const 1)) (f64.const 20))
                    (then (if (i32.ne (call $despawn (i64.const 0) (i64.const 0)) (i32.const 1))
                        (then unreachable)))))
            (func (export "mir_stop") (param f32 f32 f32 i32 i32)
                ;; A world read makes the despawn boundary refresh the gameplay view.
                (drop (call $var (i64.const 0xa2) (i64.const 0)))
                {stops})
            (func (export "mir_event") (param f32 f32 f32 i32 i32) {events})
            (func (export "mir_collision") (param f32 f32 f32 i32 i32) {collisions}))"#,
                dirty = bump(0xa3),
                starts = bump(0xa1),
                stops = bump(0xa2),
                events = bump(0xa4),
                collisions = bump(0xa5),
            ),
        ),
        (
            "scripts/spark.rs",
            r#"(module
            (import "mir_v1" "move_by" (func $move (param f32 f32 f32)))
            (func (export "mir_fixed_update") (param f32 f32 f32 i32)
                (call $move (f32.const 0) (f32.const 0.01) (f32.const 0))))"#
                .to_owned(),
        ),
    ];
    for (path, module) in modules {
        project
            .scripts
            .insert(path.into(), "// Prefab script allocation fixture".into());
        project.rust_modules.insert(
            path.into(),
            base64::engine::general_purpose::STANDARD.encode(wat::parse_str(module)?),
        );
    }
    project.validate()?;
    let replay = vec![Replay {
        ticks: 720,
        input: Input::default(),
    }];
    Ok((GamePackage::new(project), replay))
}

/// Time scale, timers and tweens in one scene. A `mir_v2` script cycles the scale (1, 0,
/// 0.5 every 240 ticks), starts a timer every 30 ticks, reads its remaining ticks every tick
/// and tweens its position and a component field every 20 ticks. A button press runs a logic
/// graph that sets 4x and drops back to 1x after a real-clock wait. Rules count the expiry
/// events of a one-shot game timer and a repeating one; a repeating real timer replays a
/// sequence that tweens a light and a sprite color on the game clock.
fn time_fixture() -> Result<(GamePackage, Vec<Replay>), Box<dyn std::error::Error>> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use mir_engine::{
        ComponentDefinition, FieldDefinition, FieldType,
        direction::{Action, Cue, Sequence, Trigger},
        gameplay::{Command, Variable},
        logic_graph::{Graph, LOCALS, Node, Operation},
        time::{Clock, Easing, TimerDefinition, TweenSpec, TweenTarget},
    };
    use uuid::Uuid;
    let mut project = Project::new("Time allocation fixture".into(), "empty")?;
    // Compare checkpoint hashes across independent runs of the fixture.
    project.id = Uuid::from_u128(0x5700);
    project.scene.id = Uuid::from_u128(0x5701);
    project.settings.two_dimensional = true;
    for name in ["pulse_event", "beat_event", "metro_event", "burst_event"] {
        project.events.insert(name.into(), Default::default());
    }
    let timer = |id: u128, name: &str, ticks, repeat, clock, event: &str| TimerDefinition {
        id: Uuid::from_u128(id),
        name: name.into(),
        ticks,
        repeat,
        clock,
        event: event.into(),
    };
    project.timers = vec![
        timer(0x71, "pulse", 5, false, Clock::Game, "pulse_event"),
        timer(0x72, "beat", 1, true, Clock::Game, "beat_event"),
        timer(0x73, "metronome", 3, true, Clock::Real, "metro_event"),
        timer(0x74, "burst", 8, false, Clock::Game, "burst_event"),
    ];
    let (pulses, beats) = (Uuid::from_u128(0xb1), Uuid::from_u128(0xb2));
    for (id, name) in [(pulses, "pulses"), (beats, "beats")] {
        project.settings.game_variables.insert(
            id,
            Variable {
                name: name.into(),
                initial: 0.,
            },
        );
    }
    project.components.insert(
        "Gauge".into(),
        ComponentDefinition {
            fields: [(
                "level".to_owned(),
                FieldDefinition {
                    kind: FieldType::Number,
                    default: serde_json::json!(0),
                },
            )]
            .into(),
        },
    );
    let mut mover = Entity::sprite("Mover", [0.; 3], [0.5, 0.5, 1.], [1.; 4]);
    mover.id = Uuid::from_u128(0x7e1);
    mover.script = Some("scripts/clock.rs".into());
    mover.components.insert(
        "Gauge".into(),
        [("level".to_owned(), serde_json::json!(0))].into(),
    );
    let mut lamp = Entity::sprite("Lamp", [2., 0., 0.], [0.5, 0.5, 1.], [1.; 4]);
    lamp.id = Uuid::from_u128(0x7e2);
    lamp.light = Some(Default::default());
    let mut swatch = Entity::sprite("Swatch", [-2., 0., 0.], [0.5, 0.5, 1.], [1.; 4]);
    swatch.id = Uuid::from_u128(0x7e3);
    let mut button = Entity::ui_control(mir_engine::UiKind::Button, [0., 2., 0.]);
    button.id = Uuid::from_u128(0x7e4);
    let (lamp_id, swatch_id, button_id) = (lamp.id, swatch.id, button.id);
    project.scene.entities.extend([mover, lamp, swatch, button]);
    project.scripts.insert(
        "scripts/clock.rs".into(),
        "// Time allocation fixture".into(),
    );
    let clock = wat::parse_str(
        r#"(module
        (import "mir_v2" "tick" (func $tick (result i64)))
        (import "mir_v2" "set_time_scale" (func $scale (param f32) (result i32)))
        (import "mir_v2" "timer_start" (func $start (param i32 i32 i64 i64 i32) (result i32)))
        (import "mir_v2" "timer_remaining" (func $remaining (param i32 i32 i64 i64) (result i64)))
        (import "mir_v2" "tween_begin" (func $begin (param i64 i64 i32 i32 i32 i32)))
        (import "mir_v2" "tween_field" (func $field (param i32 i32 i32 i32)))
        (import "mir_v2" "tween_to" (func $to (param f32 f32 f32 f32)))
        (import "mir_v2" "tween_commit" (func $commit (result i32)))
        (memory (export "memory") 1)
        (data (i32.const 0) "pulseGaugelevel")
        (global $seen (mut i64) (i64.const 0))
        (func (export "mir_fixed_update") (param f32 f32 f32 i32) (local $t i64) (local $phase i64)
            (local.set $t (call $tick))
            (local.set $phase (i64.rem_u (local.get $t) (i64.const 240)))
            (if (i64.eqz (local.get $phase)) (then (drop (call $scale (f32.const 1)))))
            (if (i64.eq (local.get $phase) (i64.const 60)) (then (drop (call $scale (f32.const 0)))))
            (if (i64.eq (local.get $phase) (i64.const 120)) (then (drop (call $scale (f32.const 0.5)))))
            (if (i64.eqz (i64.rem_u (local.get $t) (i64.const 30))) (then
                (if (i32.eqz (call $start (i32.const 0) (i32.const 5) (i64.const 0) (i64.const 0) (i32.const 0)))
                    (then unreachable))))
            (global.set $seen (i64.add (global.get $seen)
                (call $remaining (i32.const 0) (i32.const 5) (i64.const 0) (i64.const 0))))
            (if (i64.eqz (i64.rem_u (local.get $t) (i64.const 20))) (then
                (call $begin (i64.const 0) (i64.const 0) (i32.const 0) (i32.const 10) (i32.const 6) (i32.const 0))
                (call $to (f32.convert_i64_u (i64.rem_u (i64.div_u (local.get $t) (i64.const 20)) (i64.const 7)))
                    (f32.const 0) (f32.const 0) (f32.const 0))
                (if (i32.eqz (call $commit)) (then unreachable))
                (call $begin (i64.const 0) (i64.const 0) (i32.const 5) (i32.const 8) (i32.const 2) (i32.const 1))
                (call $field (i32.const 5) (i32.const 5) (i32.const 10) (i32.const 5))
                (call $to (f32.const 3) (f32.const 0) (f32.const 0) (f32.const 0))
                (if (i32.eqz (call $commit)) (then unreachable))))))"#,
    )?;
    project
        .rust_modules
        .insert("scripts/clock.rs".into(), STANDARD.encode(&clock));
    let next_id = std::cell::Cell::new(0x5800_u128);
    let fresh = || {
        let id = next_id.get();
        next_id.set(id + 1);
        Uuid::from_u128(id)
    };
    let cue = |tick, action| Cue {
        id: fresh(),
        tick,
        action,
    };
    let rule = |trigger, repeat, cues| Sequence {
        id: fresh(),
        name: "Time rule".into(),
        trigger,
        repeat,
        condition: None,
        cues,
        timing_constraints: Vec::new(),
        clock: Clock::Game,
    };
    let command = |command| Action::Gameplay { command };
    let count = |event: &str, variable| {
        rule(
            Trigger::UserEvent {
                event: event.into(),
                entity: None,
            },
            true,
            vec![cue(
                0,
                command(Command::AddVariable {
                    variable,
                    delta: 1.,
                }),
            )],
        )
    };
    project.scene.sequences = vec![
        rule(
            Trigger::SceneStarted,
            false,
            vec![
                cue(
                    0,
                    command(Command::StartTimer {
                        timer: Uuid::from_u128(0x72),
                        target: None,
                    }),
                ),
                cue(
                    0,
                    command(Command::StartTimer {
                        timer: Uuid::from_u128(0x73),
                        target: None,
                    }),
                ),
            ],
        ),
        count("pulse_event", pulses),
        count("beat_event", beats),
        rule(
            Trigger::UserEvent {
                event: "metro_event".into(),
                entity: None,
            },
            true,
            vec![
                cue(
                    0,
                    Action::Tween {
                        tween: TweenSpec {
                            target: TweenTarget::LightOpacity { entity: lamp_id },
                            from: None,
                            to: [0.25, 0., 0., 0.],
                            ticks: 2,
                            easing: Easing::SmoothStep,
                            clock: Clock::Game,
                        },
                    },
                ),
                cue(
                    1,
                    Action::Tween {
                        tween: TweenSpec {
                            target: TweenTarget::Color { entity: swatch_id },
                            from: Some([0., 0., 1., 1.]),
                            to: [1., 0., 0., 1.],
                            ticks: 1,
                            easing: Easing::Linear,
                            clock: Clock::Game,
                        },
                    },
                ),
            ],
        ),
    ];
    // Expire a batch together while the periodic timers and script tweens remain live.
    for i in 0..16 {
        let mut sprite = Entity::sprite("Burst", [0.; 3], [1.; 3], [1.; 4]);
        let entity = Uuid::from_u128(0x800 + i);
        sprite.id = entity;
        project.scene.entities.push(sprite);
        let cues = &mut project.scene.sequences[0].cues;
        cues.push(cue(
            0,
            command(Command::StartTimer {
                timer: Uuid::from_u128(0x74),
                target: Some(entity),
            }),
        ));
        cues.push(cue(
            0,
            Action::Tween {
                tween: TweenSpec {
                    target: TweenTarget::Position { entity },
                    from: None,
                    to: [i as f32 + 1., 0., 0., 0.],
                    ticks: 8,
                    easing: Easing::Linear,
                    clock: Clock::Game,
                },
            },
        ));
    }
    let node = |id: u128, operation, next: Option<u128>| Node {
        id: Uuid::from_u128(id),
        position: [0; 2],
        operation,
        next: next.map(Uuid::from_u128),
        otherwise: None,
    };
    project.scene.logic_graphs.push(Graph {
        id: fresh(),
        name: "Fast forward".into(),
        trigger: Trigger::ButtonPressed { entity: button_id },
        repeat: true,
        entry: Uuid::from_u128(0x81),
        locals: [mir_engine::game_state::Value::Number(0.); LOCALS],
        nodes: vec![
            node(
                0x81,
                Operation::Command {
                    command: Command::SetTimeScale { scale: 4. },
                },
                Some(0x82),
            ),
            node(0x82, Operation::Wait { ticks: 30 }, Some(0x83)),
            node(
                0x83,
                Operation::Command {
                    command: Command::SetTimeScale { scale: 1. },
                },
                None,
            ),
        ],
        clock: Clock::Real,
    });
    project.validate()?;
    // Press the button at ticks 179, 419 and 659 for the 4x phase of each 240-tick cycle.
    let press = Input {
        clicked_button: Some(button_id),
        ..Default::default()
    };
    let mut replay = Vec::new();
    for _ in 0..3 {
        replay.push(Replay {
            ticks: 179,
            input: Input::default(),
        });
        replay.push(Replay {
            ticks: 1,
            input: press.clone(),
        });
        replay.push(Replay {
            ticks: 60,
            input: Input::default(),
        });
    }
    Ok((GamePackage::new(project), replay))
}

/// Installs fixture modules as `mir_v2` scripts.
fn install_modules(
    project: &mut Project,
    modules: &[(&str, String)],
) -> Result<(), Box<dyn std::error::Error>> {
    use base64::Engine as _;
    for (path, module) in modules {
        project
            .scripts
            .insert((*path).into(), "// Session allocation fixture".into());
        project.rust_modules.insert(
            (*path).into(),
            base64::engine::general_purpose::STANDARD.encode(wat::parse_str(module)?),
        );
    }
    Ok(())
}

fn counters(project: &mut Project, names: &[(u128, &str)]) {
    use mir_engine::gameplay::Variable;
    for &(id, name) in names {
        project.settings.game_variables.insert(
            uuid::Uuid::from_u128(id),
            Variable {
                name: name.into(),
                initial: 0.,
            },
        );
    }
}

/// A persistent hero (moving dynamic body, component, script) crossing between two scenes
/// every 120 ticks. A director script in each scene asks for the other one; the hero's
/// script counts its updates (0xd1) and starts (0xd2) in game variables.
fn persist_fixture() -> Result<(GamePackage, Vec<Replay>), Box<dyn std::error::Error>> {
    use uuid::Uuid;
    let mut project = Project::new("Persistent entity allocation fixture".into(), "empty")?;
    project.settings.two_dimensional = true;
    counters(
        &mut project,
        &[(0xd1, "updates"), (0xd2, "starts"), (0xd3, "crossings")],
    );
    project.components.insert(
        "Stats".into(),
        serde_json::from_value(
            serde_json::json!({"fields": {"hp": {"type": "number", "default": 5}}}),
        )?,
    );
    let (a, b) = (Uuid::from_u128(0x5ce0a), Uuid::from_u128(0x5ce0b));
    project.scene.id = a;
    project.scene.name = "A".into();
    let mut hero = Entity::sprite("Hero", [0.; 3], [0.5, 0.5, 1.], [1.; 4]);
    hero.id = Uuid::from_u128(0x4e40);
    hero.gameplay.persist = true;
    hero.body = Some(Body {
        gravity: 0.,
        initial_velocity: [0.5, 0.],
        ..Default::default()
    });
    hero.components.insert(
        "Stats".into(),
        [("hp".to_owned(), serde_json::json!(5))].into(),
    );
    hero.script = Some("scripts/hero.rs".into());
    let mut director = Entity::empty("Director", [0.; 3]);
    director.id = Uuid::from_u128(0xd1a);
    director.script = Some("scripts/to_b.rs".into());
    project.scene.entities.extend([hero, director]);
    let mut scene_b = Project::new("B".into(), "empty")?.scene;
    scene_b.id = b;
    scene_b.name = "B".into();
    let mut director = Entity::empty("Director", [0.; 3]);
    director.id = Uuid::from_u128(0xd1b);
    director.script = Some("scripts/to_a.rs".into());
    let mut wall = Entity::sprite("Crate", [3., 3., 0.], [0.5, 0.5, 1.], [1.; 4]);
    wall.id = Uuid::from_u128(0xc4a7e);
    scene_b.entities.extend([director, wall]);
    project.flow.start = Some(a);
    project.flow.scenes.push(scene_b);
    let director = |to: u128| {
        format!(
            r#"(module
            (import "mir_v1" "game_enter_scene" (func $enter (param i64 i64)))
            (import "mir_v1" "game_add_variable" (func $add (param i64 i64 f64)))
            (import "mir_v2" "tick" (func $tick (result i64)))
            (func (export "mir_fixed_update") (param f32 f32 f32 i32)
                (if (i64.eq (i64.rem_u (call $tick) (i64.const 120)) (i64.const 119)) (then
                    (call $add (i64.const 0xd3) (i64.const 0) (f64.const 1))
                    (call $enter (i64.const {to}) (i64.const 0))))))"#
        )
    };
    let hero = r#"(module
        (import "mir_v1" "game_add_variable" (func $add (param i64 i64 f64)))
        (import "mir_v2" "entity_persistent" (func $persistent (param i64 i64) (result i32)))
        (memory (export "memory") 1)
        (global $ticks (export "ticks") (mut i32) (i32.const 0))
        (func (export "mir_start") (param f32 f32 f32 i32 i32)
            (call $add (i64.const 0xd2) (i64.const 0) (f64.const 1)))
        (func (export "mir_fixed_update") (param f32 f32 f32 i32)
            (if (i32.eqz (call $persistent (i64.const 0) (i64.const 0))) (then unreachable))
            (global.set $ticks (i32.add (global.get $ticks) (i32.const 1)))
            (i32.store (i32.const 64) (global.get $ticks))
            (call $add (i64.const 0xd1) (i64.const 0) (f64.const 1))))"#;
    install_modules(
        &mut project,
        &[
            ("scripts/hero.rs", hero.to_owned()),
            ("scripts/to_b.rs", director(0x5ce0b)),
            ("scripts/to_a.rs", director(0x5ce0a)),
        ],
    )?;
    project.validate()?;
    let replay = vec![Replay {
        ticks: 720,
        input: Input::default(),
    }];
    Ok((GamePackage::new(project), replay))
}

/// Cross between A and B every 120 ticks. Attach a Buff at phase 30, remove it at
/// 150 and reattach at 270 of each 360-tick cycle. Grow its label and shrink and
/// regrow its list on separate ticks so the columns and presentation both see the
/// changes. Verify the first two arrivals in script and the last in the snapshot.
fn persist_components_fixture() -> Result<(GamePackage, Vec<Replay>), Box<dyn std::error::Error>> {
    use uuid::Uuid;
    let mut project = Project::new("Persistent composition allocation fixture".into(), "empty")?;
    project.settings.two_dimensional = true;
    counters(
        &mut project,
        &[
            (0xe1, "attaches"),
            (0xe2, "detaches"),
            (0xe3, "crossings"),
            (0xe4, "checked_arrivals"),
        ],
    );
    project.components.insert(
        "Stats".into(),
        serde_json::from_value(serde_json::json!({"fields": {
            "hp": {"type": "number", "default": 1},
        }}))?,
    );
    project.components.insert(
        "Buff".into(),
        serde_json::from_value(serde_json::json!({"fields": {
            "power": {"type": "number", "default": 1},
            "label": {"type": "string", "default": ""},
            "offset": {"type": "vec2", "default": [0, 0]},
            "trail": {"type": "list", "item": {"type": "number"}, "max": 4},
        }}))?,
    );
    let (a, b) = (Uuid::from_u128(0x5ce1a), Uuid::from_u128(0x5ce1b));
    project.scene.id = a;
    project.scene.name = "A".into();
    let mut hero = Entity::sprite("Hero", [0.; 3], [0.5, 0.5, 1.], [1.; 4]);
    hero.id = Uuid::from_u128(0x4e41);
    hero.gameplay.persist = true;
    hero.components.insert(
        "Stats".into(),
        [("hp".to_owned(), serde_json::json!(5))].into(),
    );
    let mut director = Entity::empty("Director", [0.; 3]);
    director.script = Some("scripts/to_b.rs".into());
    project.scene.entities.extend([hero, director]);
    let mut scene_b = Project::new("B".into(), "empty")?.scene;
    scene_b.id = b;
    scene_b.name = "B".into();
    let mut director = Entity::empty("Director", [0.; 3]);
    director.script = Some("scripts/to_a.rs".into());
    let mut guard = Entity::sprite("Guard", [3., 3., 0.], [0.5, 0.5, 1.], [1.; 4]);
    guard.components.insert(
        "Stats".into(),
        [("hp".to_owned(), serde_json::json!(2))].into(),
    );
    scene_b.entities.extend([director, guard]);
    project.flow.start = Some(a);
    project.flow.scenes.push(scene_b);
    project.systems.push(mir_engine::SystemDefinition {
        name: "Buffer".into(),
        script: "scripts/buffer.rs".into(),
        query: vec!["Stats".into()],
        enabled: true,
        while_paused: false,
    });
    let director = |to: u128| {
        format!(
            r#"(module
            (import "mir_v1" "game_enter_scene" (func $enter (param i64 i64)))
            (import "mir_v1" "game_add_variable" (func $add (param i64 i64 f64)))
            (import "mir_v2" "tick" (func $tick (result i64)))
            (func (export "mir_fixed_update") (param f32 f32 f32 i32)
                (if (i64.eq (i64.rem_u (call $tick) (i64.const 120)) (i64.const 119)) (then
                    (call $add (i64.const 0xe3) (i64.const 0) (f64.const 1))
                    (call $enter (i64.const {to}) (i64.const 0))))))"#
        )
    };
    // Only the hero has `hp` 5; the guard's `Stats` keeps the system matching in B too.
    let buffer = r#"(module
        (import "mir_v1" "add_component" (func $attach (param i32 i32)))
        (import "mir_v1" "remove_component" (func $detach (param i32 i32)))
        (import "mir_v1" "has_component" (func $has (param i32 i32) (result i32)))
        (import "mir_v1" "number" (func $get (param i32 i32 i32 i32) (result f64)))
        (import "mir_v1" "set_number" (func $set (param i32 i32 i32 i32 f64)))
        (import "mir_v1" "set_text" (func $text (param i32 i32 i32 i32 i32 i32)))
        (import "mir_v1" "len" (func $len (param i32 i32 i32 i32) (result i32)))
        (import "mir_v1" "set_len" (func $resize (param i32 i32 i32 i32 i32)))
        (import "mir_v1" "number_at" (func $at (param i32 i32 i32 i32 i32) (result f64)))
        (import "mir_v1" "set_number_at" (func $write (param i32 i32 i32 i32 i32 f64)))
        (import "mir_v1" "game_add_variable" (func $add (param i64 i64 f64)))
        (import "mir_v2" "tick" (func $tick (result i64)))
        (memory (export "memory") 1)
        (data (i32.const 0) "StatshpBuffpower")
        (data (i32.const 16) "label")
        (data (i32.const 21) "offset")
        (data (i32.const 27) "trail")
        (data (i32.const 32) "charged:0123456789ABCDEF0123456789ABCDEF")
        (func $size (param $n i32)
            (call $resize (i32.const 7) (i32.const 4) (i32.const 27) (i32.const 5) (local.get $n)))
        (func $buff (param $power f64)
            (call $attach (i32.const 7) (i32.const 4))
            (call $set (i32.const 7) (i32.const 4) (i32.const 11) (i32.const 5) (local.get $power))
            (call $text (i32.const 7) (i32.const 4) (i32.const 16) (i32.const 5) (i32.const 32) (i32.const 7))
            (call $write (i32.const 7) (i32.const 4) (i32.const 21) (i32.const 6) (i32.const 0) (local.get $power))
            (call $write (i32.const 7) (i32.const 4) (i32.const 21) (i32.const 6) (i32.const 1) (f64.neg (local.get $power)))
            (call $size (i32.const 4))
            (call $write (i32.const 7) (i32.const 4) (i32.const 27) (i32.const 5) (i32.const 0) (local.get $power))
            ;; The last entry must reset to zero after truncation and regrowth.
            (call $write (i32.const 7) (i32.const 4) (i32.const 27) (i32.const 5) (i32.const 3) (f64.const 99))
            (call $add (i64.const 0xe1) (i64.const 0) (f64.const 1)))
        (func (export "mir_update") (param f32 f32 f32 i32) (local $phase i64)
            (if (f64.ne (call $get (i32.const 0) (i32.const 5) (i32.const 5) (i32.const 2))
                    (f64.const 5)) (then return))
            (local.set $phase (i64.rem_u (call $tick) (i64.const 360)))
            (if (i64.eq (local.get $phase) (i64.const 30)) (then
                (call $buff (f64.add (f64.const 7)
                    (f64.convert_i64_u (i64.div_u (call $tick) (i64.const 360)))))))
            (if (i32.or (i64.eq (local.get $phase) (i64.const 31)) (i64.eq (local.get $phase) (i64.const 271))) (then
                (call $size (i32.const 1))
                (call $text (i32.const 7) (i32.const 4) (i32.const 16) (i32.const 5) (i32.const 32) (i32.const 40))))
            (if (i32.or (i64.eq (local.get $phase) (i64.const 32)) (i64.eq (local.get $phase) (i64.const 272))) (then
                (if (i32.ne (call $len (i32.const 7) (i32.const 4) (i32.const 27) (i32.const 5)) (i32.const 1))
                    (then unreachable))
                (call $size (i32.const 4))))
            (if (i64.eq (local.get $phase) (i64.const 121)) (then
                (if (f64.ne (call $at (i32.const 7) (i32.const 4) (i32.const 27) (i32.const 5) (i32.const 3))
                        (f64.const 0)) (then unreachable))
                (call $add (i64.const 0xe4) (i64.const 0) (f64.const 1))))
            (if (i64.eq (local.get $phase) (i64.const 150)) (then
                (call $detach (i32.const 7) (i32.const 4))
                (call $add (i64.const 0xe2) (i64.const 0) (f64.const 1))))
            (if (i64.eq (local.get $phase) (i64.const 241)) (then
                (if (call $has (i32.const 7) (i32.const 4)) (then unreachable))
                (call $add (i64.const 0xe4) (i64.const 0) (f64.const 1))))
            (if (i64.eq (local.get $phase) (i64.const 270)) (then
                (call $buff (f64.add (f64.const 9)
                    (f64.convert_i64_u (i64.div_u (call $tick) (i64.const 360)))))))))"#;
    install_modules(
        &mut project,
        &[
            ("scripts/buffer.rs", buffer.to_owned()),
            ("scripts/to_b.rs", director(0x5ce1b)),
            ("scripts/to_a.rs", director(0x5ce1a)),
        ],
    )?;
    project.validate()?;
    let replay = vec![Replay {
        ticks: 720,
        input: Input::default(),
    }];
    Ok((GamePackage::new(project), replay))
}

/// A base scene whose director opens an additive overlay every 40 ticks and closes it 20
/// ticks later, and pauses the game for 60 ticks in the middle with the overlay open. The overlay's two scripted
/// entities count their starts (0xc1) and stops (0xc2) in game variables.
fn additive_fixture() -> Result<(GamePackage, Vec<Replay>), Box<dyn std::error::Error>> {
    use uuid::Uuid;
    let mut project = Project::new("Additive scene allocation fixture".into(), "empty")?;
    project.settings.two_dimensional = true;
    counters(
        &mut project,
        &[(0xc1, "starts"), (0xc2, "stops"), (0xc3, "paused_ticks")],
    );
    let overlay_id = Uuid::from_u128(0x0e1a);
    let mut director = Entity::empty("Director", [0.; 3]);
    director.script = Some("scripts/director.rs".into());
    director.gameplay.while_paused = true;
    project.scene.entities.push(director);
    let mut overlay = Project::new("Overlay".into(), "empty")?.scene;
    overlay.id = overlay_id;
    overlay.name = "Overlay".into();
    for (n, x) in [(0x0b1u128, 1.), (0x0b2, 2.)] {
        let mut prop = Entity::sprite("Prop", [x, 1., 0.], [0.5, 0.5, 1.], [1.; 4]);
        prop.id = Uuid::from_u128(n);
        prop.body = Some(Body {
            gravity: 0.,
            initial_velocity: [0., 0.25],
            ..Default::default()
        });
        prop.script = Some("scripts/prop.rs".into());
        overlay.entities.push(prop);
    }
    project.flow.start = Some(project.scene.id);
    project.flow.scenes.push(overlay);
    project
        .flow
        .additive
        .push(mir_engine::authoring::AdditiveSet {
            base: project.scene.id,
            scenes: vec![overlay_id],
        });
    let director = r#"(module
        (import "mir_v2" "tick" (func $tick (result i64)))
        (import "mir_v2" "scene_load" (func $load (param i64 i64) (result i64)))
        (import "mir_v2" "scene_unload" (func $unload (param i64) (result i32)))
        (import "mir_v2" "scene_loaded" (func $loaded (param i64 i64) (result i64)))
        (import "mir_v2" "game_paused" (func $paused (result i32)))
        (import "mir_v2" "set_game_paused" (func $pause (param i32) (result i32)))
        (import "mir_v1" "game_add_variable" (func $add (param i64 i64 f64)))
        (global $handle (export "handle") (mut i64) (i64.const -1))
        (global $real (export "real") (mut i32) (i32.const 0))
        (func (export "mir_fixed_update") (param f32 f32 f32 i32) (local $t i64)
            (global.set $real (i32.add (global.get $real) (i32.const 1)))
            (if (call $paused) (then
                (call $add (i64.const 0xc3) (i64.const 0) (f64.const 1))
                (if (i32.eq (global.get $real) (i32.const 420))
                    (then (drop (call $pause (i32.const 0)))))
                (return)))
            (if (i32.eq (global.get $real) (i32.const 360))
                (then (drop (call $pause (i32.const 1)))))
            (local.set $t (i64.rem_u (call $tick) (i64.const 40)))
            (if (i64.eqz (local.get $t)) (then
                (global.set $handle (call $load (i64.const 0x0e1a) (i64.const 0)))
                (if (i64.lt_s (global.get $handle) (i64.const 0)) (then unreachable))))
            ;; The tick keeps counting while paused, so a load may have been skipped.
            (if (i32.and (i64.eq (local.get $t) (i64.const 20))
                    (i64.ge_s (global.get $handle) (i64.const 0))) (then
                (if (i64.ne (call $loaded (i64.const 0x0e1a) (i64.const 0)) (global.get $handle))
                    (then unreachable))
                (if (i32.ne (call $unload (global.get $handle)) (i32.const 1)) (then unreachable))
                ;; The handle is stale once unloaded.
                (if (call $unload (global.get $handle)) (then unreachable))
                (global.set $handle (i64.const -1))))))"#;
    let prop = r#"(module
        (import "mir_v1" "game_add_variable" (func $add (param i64 i64 f64)))
        (memory (export "memory") 1)
        (func (export "mir_start") (param f32 f32 f32 i32 i32)
            (if (i32.load (i32.const 64)) (then unreachable))
            (i32.store (i32.const 64) (i32.const 1))
            (call $add (i64.const 0xc1) (i64.const 0) (f64.const 1)))
        (func (export "mir_stop") (param f32 f32 f32 i32 i32)
            (call $add (i64.const 0xc2) (i64.const 0) (f64.const 1))))"#;
    install_modules(
        &mut project,
        &[
            ("scripts/director.rs", director.to_owned()),
            ("scripts/prop.rs", prop.to_owned()),
        ],
    )?;
    project.validate()?;
    let replay = vec![Replay {
        ticks: 720,
        input: Input::default(),
    }];
    Ok((GamePackage::new(project), replay))
}

/// Scene changes through every kind of scene world: scene A (a director, a prop and a system,
/// all scripted, and an additive overlay with a scripted prop), scene B (no entity scripts;
/// a button links back to A through the loading scene L). The director opens the overlay
/// and leaves it open when it enters B, and on every other visit pauses the game first, so
/// B, L and A are entered paused and the director resumes. Starts check that memory and
/// globals were reset: the director (0xf1), the prop (0xf2) and the overlay prop (0xf4)
/// count their starts; the system counts updates (0xf3) and starts (0xf5).
fn scene_flow_fixture() -> Result<(GamePackage, Vec<Replay>), Box<dyn std::error::Error>> {
    use mir_engine::authoring::{AdditiveSet, SceneLink, Trigger};
    use uuid::Uuid;
    let mut project = Project::new("Scene flow allocation fixture".into(), "empty")?;
    project.settings.two_dimensional = true;
    counters(
        &mut project,
        &[
            (0xf1, "visits"),
            (0xf2, "prop_starts"),
            (0xf3, "system_updates"),
            (0xf4, "overlay_starts"),
            (0xf5, "system_starts"),
        ],
    );
    project.components.insert(
        "Stats".into(),
        serde_json::from_value(
            serde_json::json!({"fields": {"hp": {"type": "number", "default": 5}}}),
        )?,
    );
    let (a, b, loading, overlay_id) = (
        Uuid::from_u128(0x5f0a),
        Uuid::from_u128(0x5f0b),
        Uuid::from_u128(0x5f0c),
        Uuid::from_u128(0x5f0d),
    );
    project.scene.id = a;
    project.scene.name = "A".into();
    let mut director = Entity::empty("Director", [0.; 3]);
    director.script = Some("scripts/director.rs".into());
    director.gameplay.while_paused = true;
    let mut prop = Entity::sprite("Prop", [1., 0., 0.], [0.5, 0.5, 1.], [1.; 4]);
    prop.script = Some("scripts/prop.rs".into());
    prop.components.insert(
        "Stats".into(),
        [("hp".to_owned(), serde_json::json!(5))].into(),
    );
    project.scene.entities.extend([director, prop]);
    let mut scene_b = Project::new("B".into(), "empty")?.scene;
    scene_b.id = b;
    scene_b.name = "B".into();
    let back = Entity::ui_control(mir_engine::UiKind::Button, [0.; 3]);
    let back_id = back.id;
    let mut wall = Entity::sprite("Crate", [3., 3., 0.], [0.5, 0.5, 1.], [1.; 4]);
    wall.id = Uuid::from_u128(0xc4a7f);
    scene_b.entities.extend([back, wall]);
    let mut scene_l = Project::new("Loading".into(), "empty")?.scene;
    scene_l.id = loading;
    scene_l.name = "Loading".into();
    let mut overlay = Project::new("Overlay".into(), "empty")?.scene;
    overlay.id = overlay_id;
    overlay.name = "Overlay".into();
    let mut overlay_prop = Entity::sprite("Overlay prop", [2., 1., 0.], [0.5, 0.5, 1.], [1.; 4]);
    overlay_prop.id = Uuid::from_u128(0x0b3);
    overlay_prop.script = Some("scripts/overlay_prop.rs".into());
    overlay.entities.push(overlay_prop);
    project.flow.start = Some(a);
    project.flow.scenes.extend([scene_b, scene_l, overlay]);
    project.flow.links.push(SceneLink {
        from: b,
        to: a,
        trigger: Trigger::Button(back_id),
        loading: Some(loading),
    });
    project.flow.additive.push(AdditiveSet {
        base: a,
        scenes: vec![overlay_id],
    });
    project.systems.push(mir_engine::SystemDefinition {
        name: "Ticker".into(),
        script: "scripts/ticker.rs".into(),
        query: vec!["Stats".into()],
        enabled: true,
        while_paused: false,
    });
    let director = r#"(module
        (import "mir_v2" "scene_load" (func $load (param i64 i64) (result i64)))
        (import "mir_v2" "scene_loaded" (func $loaded (param i64 i64) (result i64)))
        (import "mir_v2" "game_paused" (func $paused (result i32)))
        (import "mir_v2" "set_game_paused" (func $pause (param i32) (result i32)))
        (import "mir_v1" "game_enter_scene" (func $enter (param i64 i64)))
        (import "mir_v1" "game_add_variable" (func $add (param i64 i64 f64)))
        (import "mir_v1" "game_variable" (func $var (param i64 i64) (result f64)))
        (memory (export "memory") 1)
        (global $n (export "n") (mut i32) (i32.const 0))
        (func (export "mir_start") (param f32 f32 f32 i32 i32)
            (if (global.get $n) (then unreachable))
            (if (i32.load (i32.const 64)) (then unreachable))
            (i32.store (i32.const 64) (i32.const 1))
            (call $add (i64.const 0xf1) (i64.const 0) (f64.const 1)))
        (func (export "mir_fixed_update") (param f32 f32 f32 i32)
            (global.set $n (i32.add (global.get $n) (i32.const 1)))
            (if (i32.eq (global.get $n) (i32.const 1)) (then
                ;; The overlay opened in the last visit closed with that world.
                (if (i64.ge_s (call $loaded (i64.const 0x5f0d) (i64.const 0)) (i64.const 0))
                    (then unreachable))
                (if (call $paused) (then (drop (call $pause (i32.const 0)))))))
            (if (i32.eq (global.get $n) (i32.const 10)) (then
                (if (i64.lt_s (call $load (i64.const 0x5f0d) (i64.const 0)) (i64.const 0))
                    (then unreachable))))
            (if (i32.and (i32.eq (global.get $n) (i32.const 30))
                    (i32.trunc_f64_u (f64.sub (call $var (i64.const 0xf1) (i64.const 0))
                        (f64.mul (f64.const 2) (f64.floor (f64.div
                            (call $var (i64.const 0xf1) (i64.const 0)) (f64.const 2)))))))
                (then (drop (call $pause (i32.const 1)))))
            (if (i32.eq (global.get $n) (i32.const 40))
                (then (call $enter (i64.const 0x5f0b) (i64.const 0))))))"#;
    let prop = r#"(module
        (import "mir_v1" "game_add_variable" (func $add (param i64 i64 f64)))
        (import "mir_v2" "set_field_number" (func $set (param i64 i64 i32 i32 i32 i32 f64)))
        (memory (export "memory") 1)
        (global $ticks (export "ticks") (mut i32) (i32.const 0))
        (data (i32.const 0) "Statshp")
        (func (export "mir_start") (param f32 f32 f32 i32 i32)
            (if (global.get $ticks) (then unreachable))
            (if (i32.load (i32.const 64)) (then unreachable))
            (i32.store (i32.const 64) (i32.const 1))
            (call $add (i64.const 0xf2) (i64.const 0) (f64.const 1)))
        (func (export "mir_fixed_update") (param f32 f32 f32 i32)
            (global.set $ticks (i32.add (global.get $ticks) (i32.const 1)))
            (call $set (i64.const 0) (i64.const 0) (i32.const 0) (i32.const 5) (i32.const 5)
                (i32.const 2) (f64.convert_i32_u (global.get $ticks)))))"#;
    let overlay_prop = r#"(module
        (import "mir_v1" "game_add_variable" (func $add (param i64 i64 f64)))
        (memory (export "memory") 1)
        (func (export "mir_start") (param f32 f32 f32 i32 i32)
            (if (i32.load (i32.const 64)) (then unreachable))
            (i32.store (i32.const 64) (i32.const 1))
            (call $add (i64.const 0xf4) (i64.const 0) (f64.const 1))))"#;
    let ticker = r#"(module
        (import "mir_v1" "game_add_variable" (func $add (param i64 i64 f64)))
        (memory (export "memory") 1)
        (global $updates (export "updates") (mut i32) (i32.const 0))
        (func (export "mir_start") (param f32 f32 f32 i32 i32)
            (if (global.get $updates) (then unreachable))
            (call $add (i64.const 0xf5) (i64.const 0) (f64.const 1)))
        (func (export "mir_update") (param f32 f32 f32 i32)
            (global.set $updates (i32.add (global.get $updates) (i32.const 1)))
            (call $add (i64.const 0xf3) (i64.const 0) (f64.const 1))))"#;
    install_modules(
        &mut project,
        &[
            ("scripts/director.rs", director.to_owned()),
            ("scripts/prop.rs", prop.to_owned()),
            ("scripts/overlay_prop.rs", overlay_prop.to_owned()),
            ("scripts/ticker.rs", ticker.to_owned()),
        ],
    )?;
    project.validate()?;
    let click = Input {
        clicked_button: Some(back_id),
        ..Default::default()
    };
    let replay = (0..24)
        .flat_map(|_| {
            [
                Replay {
                    ticks: 29,
                    input: Input::default(),
                },
                Replay {
                    ticks: 1,
                    input: click.clone(),
                },
            ]
        })
        .collect();
    Ok((GamePackage::new(project), replay))
}

const ROOM: &str = include_str!("../../../examples/pressure-plate-room/scenes/main.mirscene");
const ROOM_REPLAY: &str = include_str!("../../../examples/pressure-plate-room/replay.json");

/// The pressure plate room example played three times through its replay, which wins the
/// room and restarts it.
fn room_restart_fixture() -> Result<(GamePackage, Vec<Replay>), Box<dyn std::error::Error>> {
    let mut project = Project::new("Pressure Plate Room".into(), "empty")?;
    project.settings.two_dimensional = true;
    project.scene = serde_json::from_str(ROOM)?;
    project.validate()?;
    let mut rows = Vec::new();
    for _ in 0..3 {
        rows.extend(serde_json::from_str::<Vec<Replay>>(ROOM_REPLAY)?);
    }
    Ok((GamePackage::new(project), rows))
}

/// A persistent scripted hero enters the pressure plate room from scene A; the room is won
/// and restarted three times, and the hero, which entered from another scene, stays with its
/// state. The hero counts updates (0xd1) and starts (0xd2).
fn persist_restart_fixture() -> Result<(GamePackage, Vec<Replay>), Box<dyn std::error::Error>> {
    use uuid::Uuid;
    let mut project = Project::new("Persistent restart allocation fixture".into(), "empty")?;
    project.settings.two_dimensional = true;
    counters(&mut project, &[(0xd1, "updates"), (0xd2, "starts")]);
    project.components.insert(
        "Stats".into(),
        serde_json::from_value(
            serde_json::json!({"fields": {"hp": {"type": "number", "default": 5}}}),
        )?,
    );
    let room: mir_engine::Scene = serde_json::from_str(ROOM)?;
    let room_id = room.id;
    project.scene.id = Uuid::from_u128(0x7a0a);
    project.scene.name = "A".into();
    let mut hero = Entity::sprite("Hero", [-6., 4., 0.], [0.5, 0.5, 1.], [1.; 4]);
    hero.id = Uuid::from_u128(0x4e41);
    hero.gameplay.persist = true;
    hero.components.insert(
        "Stats".into(),
        [("hp".to_owned(), serde_json::json!(5))].into(),
    );
    hero.script = Some("scripts/hero.rs".into());
    let mut director = Entity::empty("Director", [0.; 3]);
    director.script = Some("scripts/to_room.rs".into());
    project.scene.entities.extend([hero, director]);
    project.flow.start = Some(project.scene.id);
    project.flow.scenes.push(room);
    let (low, high) = {
        let id = room_id.as_u128();
        (id as u64 as i64, (id >> 64) as u64 as i64)
    };
    let director = format!(
        r#"(module
        (import "mir_v1" "game_enter_scene" (func $enter (param i64 i64)))
        (func (export "mir_start") (param f32 f32 f32 i32 i32)
            (call $enter (i64.const {low}) (i64.const {high}))))"#
    );
    let hero = r#"(module
        (import "mir_v1" "game_add_variable" (func $add (param i64 i64 f64)))
        (import "mir_v2" "entity_persistent" (func $persistent (param i64 i64) (result i32)))
        (memory (export "memory") 1)
        (global $ticks (export "ticks") (mut i32) (i32.const 0))
        (func (export "mir_start") (param f32 f32 f32 i32 i32)
            (call $add (i64.const 0xd2) (i64.const 0) (f64.const 1)))
        (func (export "mir_fixed_update") (param f32 f32 f32 i32)
            (if (i32.eqz (call $persistent (i64.const 0) (i64.const 0))) (then unreachable))
            (global.set $ticks (i32.add (global.get $ticks) (i32.const 1)))
            ;; Memory keeps the count too, so a restart that lost it would trap.
            (if (i32.ne (i32.load (i32.const 64)) (i32.sub (global.get $ticks) (i32.const 1)))
                (then unreachable))
            (i32.store (i32.const 64) (global.get $ticks))
            (call $add (i64.const 0xd1) (i64.const 0) (f64.const 1))))"#;
    install_modules(
        &mut project,
        &[
            ("scripts/hero.rs", hero.to_owned()),
            ("scripts/to_room.rs", director),
        ],
    )?;
    project.validate()?;
    let mut rows = vec![Replay {
        ticks: PERSIST_RESTART_LEAD,
        input: Input::default(),
    }];
    for _ in 0..3 {
        rows.extend(serde_json::from_str::<Vec<Replay>>(ROOM_REPLAY)?);
    }
    Ok((GamePackage::new(project), rows))
}

/// The pressure plate room with Rapier props beside it, won and restarted three times
/// through its replay, then left for scene B and entered again twice, so its cached world
/// is rewound both ways. The gate becomes a Rapier fixed collider that the plate disables
/// and enables. The props are two crates at 42 units/s between bouncy walls, which
/// continuous collision detection clamps, and a stack of [`TOWER_LEVELS`] crates on a
/// floor: contact pairs exist at load, the fast crates add and drop pairs past the
/// load-time count, merging and splitting their islands, and the stack falls asleep and
/// wakes. Taller stacks grow an island past its pooled capacity of four bodies, which
/// allocates once in the first run. A weightless crate rests on top of the gate, so opening the gate
/// removes a contact pair and a broad-phase adjacency entry of a disabled collider before
/// every rewind, and the rewound run must step without allocating. A latching switch opens
/// a second gate with a crate on top that stays open until each restart, so the restart
/// restores the adjacency entry of a collider that is still disabled. After the replays the room's director enters B at
/// [`RAPIER_EXITS`]; B's director enters the room again 60 ticks later.
fn rapier_restart_fixture() -> Result<(GamePackage, Vec<Replay>), Box<dyn std::error::Error>> {
    use uuid::Uuid;
    let mut project = Project::new("Pressure Plate Room".into(), "empty")?;
    project.settings.two_dimensional = true;
    project.scene = serde_json::from_str(ROOM)?;
    project.scene.rapier_props = true;
    let room = project.scene.id;
    let body = |kind: BodyKind| Body {
        kind,
        ..Default::default()
    };
    // Far right of the room, so the runner never meets the props.
    let x0 = 60.;
    for x in [-12., 12.] {
        let mut wall = Entity::sprite("Wall", [x0 + x, 6., 0.], [1., 14., 1.], [1.; 4]);
        wall.body = Some(Body {
            restitution: 1.,
            ..body(BodyKind::Static)
        });
        project.scene.entities.push(wall);
    }
    let mut floor = Entity::sprite("Floor", [x0, -0.5, 0.], [24., 1., 1.], [1.; 4]);
    floor.body = Some(Body {
        friction: 0.6,
        ..body(BodyKind::Static)
    });
    project.scene.entities.push(floor);
    for (x, vx) in [(-6., 42.), (6., -42.)] {
        let mut prop = Entity::sprite("Fast crate", [x0 + x, 9., 0.], [1.; 3], [1.; 4]);
        prop.body = Some(Body {
            gravity: 0.,
            restitution: 1.,
            initial_velocity: [vx, 0.],
            ..body(BodyKind::Dynamic)
        });
        project.scene.entities.push(prop);
    }
    for level in 0..TOWER_LEVELS {
        let mut prop = Entity::sprite(
            "Tower crate",
            [x0, level as f32 + 0.5, 0.],
            [1.; 3],
            [1.; 4],
        );
        prop.body = Some(Body {
            friction: 0.6,
            ..body(BodyKind::Dynamic)
        });
        project.scene.entities.push(prop);
    }
    // On top of the gate (0.4 x 3.6 at the origin), touching it.
    let mut gate_crate = Entity::sprite("Gate crate", [0., 2.3, 0.], [1.; 3], [1.; 4]);
    gate_crate.body = Some(Body {
        gravity: 0.,
        ..body(BodyKind::Dynamic)
    });
    project.scene.entities.push(gate_crate);
    // A latching copy of the floor switch opens a second gate far left of the room, and
    // that gate stays open until each rewind. Its adjacency entry (the crate on top)
    // exists in the load snapshot and is gone when the snapshot is restored.
    let runner = project.scene.entities[0].id;
    let x1 = -60.;
    let mut latch_gate = Entity::sprite("Latch gate", [x1, 0., 0.], [0.4, 3.6, 1.], [1.; 4]);
    latch_gate.body = Some(body(BodyKind::Static));
    let latch_gate_id = latch_gate.id;
    project.scene.entities.push(latch_gate);
    let mut latch_crate = Entity::sprite("Latch gate crate", [x1, 2.3, 0.], [1.; 3], [1.; 4]);
    latch_crate.body = Some(Body {
        gravity: 0.,
        ..body(BodyKind::Dynamic)
    });
    project.scene.entities.push(latch_crate);
    let mut latch_switch =
        Entity::sprite("Latch switch", [-0.6, -0.35, 0.], [2., 0.4, 1.], [1.; 4]);
    latch_switch.pressure_plate = Some(mir_engine::PressurePlate {
        actor: Some(runner),
        door: Some(latch_gate_id),
        latch: true,
    });
    project.scene.entities.push(latch_switch);
    let mut director = Entity::empty("Director", [0.; 3]);
    director.script = Some("scripts/to_b.rs".into());
    project.scene.entities.push(director);
    let mut scene_b = Project::new("B".into(), "empty")?.scene;
    scene_b.id = Uuid::from_u128(0x7b7b);
    scene_b.name = "B".into();
    let mut director = Entity::empty("Director", [0.; 3]);
    director.script = Some("scripts/to_room.rs".into());
    scene_b.entities.push(director);
    project.flow.start = Some(room);
    project.flow.scenes.push(scene_b);
    let mut rows = Vec::new();
    for _ in 0..3 {
        rows.extend(serde_json::from_str::<Vec<Replay>>(ROOM_REPLAY)?);
    }
    let replayed: usize = rows.iter().map(|row| row.ticks).sum();
    rows.push(Replay {
        ticks: 240,
        input: Input::default(),
    });
    // `game_enter_scene` takes effect on the next tick, so the scene changes one tick
    // after the director asks for it.
    let director = |target: u128, ticks: [usize; 2]| {
        let id = target as u64 as i64;
        let high = (target >> 64) as u64 as i64;
        let [first, second] = ticks.map(|tick| tick - 1);
        format!(
            r#"(module
            (import "mir_v1" "game_enter_scene" (func $enter (param i64 i64)))
            (import "mir_v2" "tick" (func $tick (result i64)))
            (func (export "mir_fixed_update") (param f32 f32 f32 i32)
                (if (i32.or (i64.eq (call $tick) (i64.const {first}))
                        (i64.eq (call $tick) (i64.const {second}))) (then
                    (call $enter (i64.const {id}) (i64.const {high}))))))"#
        )
    };
    let exits = RAPIER_EXITS.map(|tick| replayed + tick);
    install_modules(
        &mut project,
        &[
            ("scripts/to_b.rs", director(0x7b7b, exits)),
            (
                "scripts/to_room.rs",
                director(room.as_u128(), exits.map(|tick| tick + 60)),
            ),
        ],
    )?;
    project.validate()?;
    Ok((GamePackage::new(project), rows))
}

const FORCE_PROBE: uuid::Uuid = uuid::Uuid::from_u128(0xf02ce);
const SWEEP_PROBE: uuid::Uuid = uuid::Uuid::from_u128(0xf02cf);
const LARGE_ISLAND_TAIL: uuid::Uuid = uuid::Uuid::from_u128(0x151a);
const LARGE_ISLAND_FLOOR: uuid::Uuid = uuid::Uuid::from_u128(0x151b);
const LARGE_ISLAND_STOP: uuid::Uuid = uuid::Uuid::from_u128(0x151c);

/// A single island of 128 dynamic bodies whose initially separated shapes
/// contact after the simulation starts.
fn large_island_fixture(
    floor_contacts: bool,
) -> Result<(GamePackage, Vec<Replay>), Box<dyn std::error::Error>> {
    use mir_engine::{Joint2D, JointKind};
    let mut project = Project::new("Large physics island allocation fixture".into(), "empty")?;
    // The state hash includes the scene and entity IDs. Fix them before creating
    // any joint so fresh processes compare the same world, rather than fresh UUIDs.
    let base = if floor_contacts { 0x152000 } else { 0x151000 };
    project.id = uuid::Uuid::from_u128(base);
    project.scene.id = uuid::Uuid::from_u128(base + 1);
    project.settings.two_dimensional = true;
    project.settings.physics.version = mir_engine::PhysicsVersion::V2;
    let y = if floor_contacts { 3. } else { 0. };
    for index in 0..128 {
        let mut link = Entity::sprite("Link", [index as f32 * 0.3, y, 0.], [0.25; 3], [1.; 4]);
        link.id = if index == 127 {
            LARGE_ISLAND_TAIL
        } else {
            uuid::Uuid::from_u128(base + 2 + index as u128)
        };
        link.body = Some(Body {
            gravity: if floor_contacts { 9.8 } else { 0. },
            initial_velocity: if floor_contacts { [0., 0.] } else { [2., 0.] },
            ..Default::default()
        });
        if let Some(previous) = project.scene.entities.last() {
            link.joint = Some(Joint2D {
                anchor: [-0.15, 0.],
                target_anchor: [0.15, 0.],
                ..Joint2D::new(JointKind::Fixed, previous.id)
            });
        }
        project.scene.entities.push(link);
    }
    let mut stop = if floor_contacts {
        let mut floor = Entity::sprite("Floor", [19., 0., 0.], [40., 0.3, 1.], [1.; 4]);
        floor.id = LARGE_ISLAND_FLOOR;
        floor.gameplay.report_contacts = true;
        floor
    } else {
        let mut stop = Entity::sprite("Stop", [40., 0., 0.], [0.3, 2., 1.], [1.; 4]);
        stop.id = LARGE_ISLAND_STOP;
        stop.gameplay.report_contacts = true;
        stop
    };
    stop.body = Some(Body { kind: BodyKind::Static, ..Default::default() });
    project.scene.entities.push(stop);
    project.validate()?;
    Ok((GamePackage::new(project), vec![Replay { ticks: 600, input: Input::default() }]))
}

/// A 2D mechanical rig beside the pressure-plate room. Its normal win/restart
/// input exercises the deployed world's rewind three times. The 64 independent
/// sliders occupy a full parallel solver color in the vendored Rapier build.
fn joint_fixture() -> Result<(GamePackage, Vec<Replay>), Box<dyn std::error::Error>> {
    use mir_engine::{Joint2D, JointKind};

    let (package, rows) = room_restart_fixture()?;
    let mut project = package.project;
    project.settings.physics.version = mir_engine::PhysicsVersion::V2;
    let body = |name: &str, x, y, kind, velocity| {
        let mut e = Entity::sprite(name, [x, y, 0.], [0.25, 0.25, 1.], [1.; 4]);
        e.body = Some(Body {
            kind,
            gravity: 0.,
            initial_velocity: velocity,
            ..Default::default()
        });
        e
    };
    let entities = &mut project.scene.entities;
    let pin = body("Pin", 40., 0., BodyKind::Static, [0.; 2]);
    let mut arm = body("Arm", 41., 0., BodyKind::Dynamic, [0., -2.]);
    arm.joint = Some(Joint2D {
        anchor: [-1., 0.],
        ..Joint2D::new(JointKind::Revolute, pin.id)
    });
    let lift = body("Lift", 50., 0., BodyKind::Kinematic, [1.5, 0.]);
    let mut load = body("Load", 50., -1., BodyKind::Dynamic, [0., 2.]);
    load.joint = Some(Joint2D {
        anchor: [0., 1.],
        ..Joint2D::new(JointKind::Fixed, lift.id)
    });
    // Coincident anchors demand a separating impulse. A max-length rope cannot
    // pass this check. Different masses also test the joint's impulse sharing.
    let mut light = body("Light end", 60., 0., BodyKind::Dynamic, [1., 0.]);
    let mut heavy = body("Heavy end", 60., 0., BodyKind::Dynamic, [1., 0.]);
    light.body.as_mut().unwrap().mass = Some(1.);
    heavy.body.as_mut().unwrap().mass = Some(3.);
    light.joint = Some(Joint2D {
        distance: 2.,
        ..Joint2D::new(JointKind::Distance, heavy.id)
    });
    let mut probe = body("Probe", 70., 0., BodyKind::Dynamic, [0.; 2]);
    probe.id = FORCE_PROBE;
    probe.body.as_mut().unwrap().mass = Some(2.);
    entities.extend([pin, arm, lift, load, light, heavy, probe]);

    // A mass-2 box travels two units in one tick. It crosses a sensor completely
    // on tick 1, then must stop at an identically sized solid obstacle on tick 2.
    // No event subscription: the sensor sweep must not allocate a hit buffer.
    let mut sweep = body("Sweep probe", 70., 8., BodyKind::Dynamic, [0.; 2]);
    sweep.id = SWEEP_PROBE;
    sweep.body.as_mut().unwrap().mass = Some(2.);
    entities.push(sweep);
    for (name, x, sensor) in [("Silent sensor", 71., true), ("Stop", 73., false)] {
        let mut obstacle = body(name, x, 8., BodyKind::Static, [0.; 2]);
        obstacle.collider = Some(mir_engine::Collider2D {
            sensor,
            ..mir_engine::Collider2D::boxed([0.08, 1.])
        });
        entities.push(obstacle);
    }

    let rail = body("Rail", 80., -3., BodyKind::Static, [0.; 2]);
    for i in 0..64 {
        // The first two sliders share a contact briefly. Their joint-bearing
        // islands merge on impact and split again as the sliders rebound.
        let vx = if i == 1 { -1. } else { 1. };
        let mut slider = body("Slider", 80. + i as f32, 0., BodyKind::Dynamic, [vx, 2.]);
        if i < 2 {
            slider.body.as_mut().unwrap().restitution = 1.;
            // A single contact point makes this a head-on elastic impact.
            // Keep the same diameter as the other sliders' visual width.
            slider.collider = Some(mir_engine::Collider2D {
                shapes: vec![mir_engine::ColliderShape::Circle {
                    radius: 0.125,
                    offset: [0.; 2],
                }],
                ..Default::default()
            });
        }
        slider.joint = Some(Joint2D {
            target_anchor: [i as f32, 3.],
            ..Joint2D::new(JointKind::Prismatic, rail.id)
        });
        entities.push(slider);
    }
    entities.push(rail);
    project.validate()?;
    Ok((GamePackage::new(project), rows))
}

/// At one second, compare the four kinds' actual motion and constraint errors.
/// Retain every position so warm-start impulses left over from a previous run
/// cannot silently alter the result after a restart.
fn joint_sample(world: &Runtime) -> Result<[[f32; 2]; 70], String> {
    let position = |e: &Entity| {
        world
            .entity_position_2d(e.id)
            .filter(|p| p.iter().all(|v| v.is_finite()))
            .ok_or_else(|| format!("Missing or non-finite position for {}", e.name))
    };
    let entities = &world.active_scene().entities;
    let mut sample = [[0.; 2]; 70];
    for (i, name) in ["Arm", "Lift", "Load", "Light end", "Heavy end", "Probe"]
        .iter()
        .enumerate()
    {
        sample[i] = position(
            entities
                .iter()
                .find(|e| e.name == *name)
                .ok_or_else(|| format!("Missing {name}"))?,
        )?;
    }
    let [arm, lift, load, light, heavy, probe, ..] = sample;
    // For mass 2, one second of +4 force gives dx = 1 (plus integration
    // error). A single +4 impulse on the other axis gives exactly dy = 2.
    if (probe[0] - 71.).abs() > 0.03 || (probe[1] - 2.).abs() > 0.03 {
        return Err(format!(
            "Force/impulse probe at tick 60: expected [71, 2], got {probe:?}"
        ));
    }
    let radius = (arm[0] - 40.).hypot(arm[1]);
    let separation = (light[0] - heavy[0]).hypot(light[1] - heavy[1]);
    let centre = (light[0] + 3. * heavy[0]) * 0.25;
    if !(0.97..=1.03).contains(&radius)
        || arm[1] > -0.5
        || (lift[0] - 51.5).abs() > 0.03
        || (load[0] - lift[0]).abs() > 0.04
        || (load[1] - lift[1] + 1.).abs() > 0.04
        || (separation - 2.).abs() > 0.04
        || (centre - 61.).abs() > 0.04
    {
        return Err(format!(
            "Joint paths at tick 60: arm {arm:?}, lift {lift:?}, load {load:?}, ends {light:?}/{heavy:?}"
        ));
    }
    let mut sliders = entities.iter().filter(|e| e.name == "Slider");
    for (i, point) in sample[6..].iter_mut().enumerate() {
        let slider = sliders.next().ok_or("Missing slider")?;
        *point = position(slider)?;
        let dx = point[0] - slider.transform.position[0];
        // Equal masses swap velocities where the two quarter-unit circles touch.
        let expected = match i {
            0 => -0.25,
            1 => 0.25,
            _ => 1.,
        };
        if (dx - expected).abs() > 0.06 || point[1].abs() > 0.03 {
            return Err(format!(
                "Prismatic slider {i} at tick 60: dx {dx}, expected {expected}, y {}",
                point[1]
            ));
        }
    }
    Ok(sample)
}

/// Parallel lanes share a single input trace. Each pair differs only in one tuning
/// value; a character that never moves or always jumps cannot satisfy both lanes.
fn character_fixture() -> Result<(GamePackage, Vec<Replay>), Box<dyn std::error::Error>> {
    use mir_engine::{CharacterTuning, Collider2D, ColliderShape, Platformer, PlayerController2D};

    fn platform(name: &str, x: f32, top: f32, width: f32, height: f32) -> Entity {
        let mut e = Entity::sprite(
            name,
            [x, top - height * 0.5, 0.],
            [width, height, 1.],
            [1.; 4],
        );
        e.body = Some(Body {
            kind: BodyKind::Static,
            ..Default::default()
        });
        e
    }

    fn player(name: &str, x: f32, y: f32, speed: f32, tuning: CharacterTuning) -> Entity {
        // Much shorter visual than collider: sweeping the sprite box would put the
        // character origin near y = 0.16 instead of 0.61 on level ground.
        let mut e = Entity::sprite(name, [x, y, 0.], [0.3, 0.3, 1.], [1.; 4]);
        e.body = Some(Body {
            gravity: 20.,
            ..Default::default()
        });
        e.collider = Some(Collider2D {
            shapes: vec![ColliderShape::Capsule {
                radius: 0.12,
                height: 1.2,
                offset: [0.; 2],
                angle: 0.,
            }],
            ..Default::default()
        });
        e.player_controller = Some(PlayerController2D {
            pad_slot: None,
            speed,
            tuning,
            platformer: Some(Platformer {
                jump_speed: 9.,
                fall_limit: -100.,
                ..Platformer::new(y)
            }),
        });
        e
    }

    let mut project = Project::new("Character controls".into(), "empty")?;
    project.settings.two_dimensional = true;
    project.settings.physics.version = mir_engine::PhysicsVersion::V2;
    let lanes = &mut project.scene.entities;
    for (name, x, snap_distance) in [("Snap", 0., 0.5), ("No snap", 12., 0.)] {
        lanes.push(platform("Floor", x + 3., 0., 10., 1.));
        lanes.push(platform("Step", x + 2.7, 0.32, 2.5, 0.32));
        let tuning = CharacterTuning {
            step_height: 0.4,
            step_width: 0.3,
            snap_distance,
            ..Default::default()
        };
        lanes.push(player(name, x, 0.61, 6., tuning));
    }
    for (name, x, max_slope_degrees) in [("Climb", 24., 35.), ("Blocked", 36., 10.)] {
        lanes.push(platform("Floor", x + 3., 0., 10., 1.));
        let mut ramp = platform("Ramp", x, 1., 6., 2.);
        ramp.collider = Some(Collider2D {
            shapes: vec![ColliderShape::Convex {
                points: vec![[1., 0.], [7., 0.], [7., 2.]],
            }],
            ..Default::default()
        });
        lanes.push(ramp);
        let tuning = CharacterTuning {
            max_slope_degrees,
            slide_slope_degrees: 10.,
            ..Default::default()
        };
        lanes.push(player(name, x, 0.61, 6., tuning));
    }
    for (name, x, coyote_time) in [("Coyote", 48., 0.2), ("Too late", 60., 0.)] {
        lanes.push(platform("Ledge", x + 1., 0., 6., 1.));
        let tuning = CharacterTuning {
            coyote_time,
            ..Default::default()
        };
        lanes.push(player(name, x, 0.61, 6., tuning));
    }
    for (name, x, jump_buffer) in [("Buffered", 72., 0.2), ("Too early", 84., 0.)] {
        lanes.push(platform("Floor", x, 0., 6., 1.));
        let tuning = CharacterTuning {
            jump_buffer,
            ..Default::default()
        };
        lanes.push(player(name, x, 10.4, 0., tuning));
    }
    for (name, x, jump_release_factor) in [("Full jump", 96., 1.), ("Short jump", 108., 0.2)] {
        lanes.push(platform("Floor", x, 0., 6., 1.));
        let mut ledge = platform("One way", x, 1.5, 4., 0.15);
        ledge.collider = Some(Collider2D {
            one_way: true,
            ..Collider2D::boxed([4., 0.15])
        });
        lanes.push(ledge);
        let tuning = CharacterTuning {
            jump_release_factor,
            ..Default::default()
        };
        lanes.push(player(name, x, 0.61, 0., tuning));
    }
    let mut deck = platform("Deck", 120., 0., 6., 0.3);
    deck.body = Some(Body {
        kind: BodyKind::Kinematic,
        initial_velocity: [2., 0.],
        ..Default::default()
    });
    let mut rider = player("Rider", 120., 0.61, 0., CharacterTuning::default());
    // Only the second part touches the deck. The upper box alone would sink 0.2.
    rider.collider = Some(Collider2D {
        shapes: vec![
            ColliderShape::Box {
                size: [0.3, 0.8],
                offset: [0.; 2],
                angle: 0.,
            },
            ColliderShape::Circle {
                radius: 0.15,
                offset: [0., -0.45],
            },
        ],
        ..Default::default()
    });
    lanes.extend([deck, rider]);
    project.validate()?;
    let row = |ticks, move_x, jump| Replay {
        ticks,
        input: Input {
            move_x,
            jump,
            ..Input::default()
        },
    };
    Ok((
        GamePackage::new(project),
        vec![
            row(10, 0., false),
            row(45, 1., false),
            row(6, 0., true),
            row(59, 0., false),
        ],
    ))
}

/// Probe after the timed step. Use displacement from each lane's spawn x and
/// absolute height. Collect failures together so one bad lane cannot mask others.
fn check_character_tick(world: &Runtime, tick: usize, failures: &mut Vec<String>) {
    let mut check = |name: &str,
                     dx: std::ops::RangeInclusive<f32>,
                     y: std::ops::RangeInclusive<f32>| {
        let position = world
            .active_scene()
            .entities
            .iter()
            .find(|e| e.name == name)
            .and_then(|e| {
                let [x, y] = world.entity_position_2d(e.id)?;
                Some([x - e.transform.position[0], y])
            });
        if !position.is_some_and(|[advance, height]| dx.contains(&advance) && y.contains(&height)) {
            failures.push(format!(
                "tick {tick} {name}: expected dx {dx:?}, y {y:?}, got {position:?}"
            ));
        }
    };
    match tick {
        35 => {
            // Above the step, before the jump input.
            for name in ["Snap", "No snap"] {
                check(name, 2.3..=2.7, 0.89..=0.97);
            }
        }
        53 => {
            // Only a few ticks past the step's far edge. Gravity alone is too slow.
            check("Snap", 4.15..=4.45, 0.58..=0.65);
            check("No snap", 4.15..=4.45, 0.78..=0.96);
        }
        55 => {
            check("Climb", 3.5..=4.6, 1.4..=1.9);
            check("Blocked", 0.8..=1.2, 0.58..=0.7);
            check("Deck", 1.80..=1.86, -0.16..=-0.14);
            check("Rider", 1.70..=1.90, 0.58..=0.65);
            // At the input edge the first pair must have walked off the ledge,
            // and the second pair must still be falling towards their floor.
            for name in ["Coyote", "Too late"] {
                check(name, 4.4..=4.6, 0.45..=0.60);
            }
            for name in ["Buffered", "Too early"] {
                check(name, -0.01..=0.01, 1.7..=1.95);
            }
        }
        61 => {
            check("Coyote", 4.4..=4.6, 1.15..=1.5);
            check("Too late", 4.4..=4.6, 0.1..=0.45);
            for name in ["Full jump", "Short jump"] {
                check(name, -0.01..=0.01, 1.3..=1.5);
            }
        }
        81 => {
            check("Buffered", -0.01..=0.01, 2.25..=2.65);
            check("Too early", -0.01..=0.01, 0.58..=0.65);
            check("Full jump", -0.01..=0.01, 2.45..=2.65);
            check("Short jump", -0.01..=0.01, 0.58..=0.8);
        }
        120 => {
            // Must come to rest on top, not fall back through the ledge.
            check("Full jump", -0.01..=0.01, 2.08..=2.15);
            check("Short jump", -0.01..=0.01, 0.58..=0.65);
        }
        _ => {}
    }
}

/// A physics v2 platformer room: a character steps on a latching plate that opens a gate,
/// pushes two crates through it into a water field where two more crates float, jumps
/// in the water and walks back. A script cycles two dynamic debris
/// slots and two static ledge slots, so reserved rows enter and leave the Rapier world.
fn physics_v2_project() -> Result<Project, Box<dyn std::error::Error>> {
    use mir_engine::{Platformer, PlayerController2D, Prefab, PressurePlate};
    let mut project = Project::new("Physics v2 room".into(), "empty")?;
    project.settings.two_dimensional = true;
    project.settings.physics.version = mir_engine::PhysicsVersion::V2;
    let fixed = |name: &str, position: [f32; 2], size: [f32; 2], friction: f32| {
        let mut entity = Entity::sprite(name, [position[0], position[1], 0.], [size[0], size[1], 1.], [1.; 4]);
        entity.body = Some(Body {
            kind: BodyKind::Static,
            friction,
            ..Default::default()
        });
        entity
    };
    project.scene.entities.push(fixed("Floor", [0., -0.5], [40., 1.], 0.6));
    project.scene.entities.push(fixed("Left wall", [-20., 9.], [1., 20.], 0.));
    project.scene.entities.push(fixed("Right wall", [20., 9.], [1., 20.], 0.));
    let mut player = Entity::sprite("Player", [-10., 0.61, 0.], [0.8, 1.2, 1.], [0.3, 0.6, 1., 1.]);
    // The director script moves the player by this ID.
    player.id = uuid::Uuid::from_u128(0x91a7e2);
    player.body = Some(Body {
        gravity: 20.,
        ..Default::default()
    });
    player.player_controller = Some(PlayerController2D {
        pad_slot: None,
        speed: 5.,
        platformer: Some(Platformer {
            jump_speed: 9.,
            ..Platformer::new(0.61)
        }),
        tuning: Default::default(),
    });
    let player_id = player.id;
    project.scene.entities.push(player);
    // Two crates to push, a tower behind the start and two crates in the water.
    for (index, (x, y)) in [
        (-5., 0.5), (-3.9, 0.5), (-15., 0.5), (-15., 1.5), (-15., 2.5), (10., 2.), (11.5, 2.5),
    ].into_iter().enumerate() {
        let name = if index == 0 { "Pushed crate" } else { "Crate" };
        let mut prop = Entity::sprite(name, [x, y, 0.], [1.; 3], [0.7, 0.5, 0.3, 1.]);
        prop.body = Some(Body {
            friction: 0.5,
            restitution: 0.1,
            ..Default::default()
        });
        project.scene.entities.push(prop);
    }
    let gate = fixed("Gate", [2.5, 2.], [0.4, 4.], 0.);
    let gate_id = gate.id;
    project.scene.entities.push(gate);
    let mut plate = Entity::sprite("Plate", [-7.5, 0.15, 0.], [1.5, 0.3, 1.], [0.8, 0.8, 0.2, 1.]);
    plate.pressure_plate = Some(PressurePlate {
        actor: Some(player_id),
        door: Some(gate_id),
        latch: true,
    });
    project.scene.entities.push(plate);
    let mut water = Entity::sprite("Water", [11., 1.5, 0.], [6., 3., 1.], [0.2, 0.4, 0.9, 0.4]);
    water.physics_field = Some(mir_engine::fields::PhysicsField2D {
        size: [6., 3.],
        buoyancy: 14.,
        drag: 1.5,
        water_jump_speed: 6.,
        ..Default::default()
    });
    project.scene.entities.push(water);
    let mut debris = Entity::sprite("Debris", [0.; 3], [0.5, 0.5, 1.], [0.5; 4]);
    debris.body = Some(Body {
        friction: 0.4,
        ..Default::default()
    });
    let mut ledge = Entity::sprite("Ledge", [0.; 3], [2., 0.3, 1.], [0.4; 4]);
    ledge.body = Some(Body {
        kind: BodyKind::Static,
        ..Default::default()
    });
    for (id, name, entity) in [(0xdeb215_u128, "Debris", debris), (0x1ed9e_u128, "Ledge", ledge)] {
        let id = uuid::Uuid::from_u128(id);
        project.prefabs.insert(
            id,
            Prefab {
                id,
                name: name.into(),
                max_instances: 2,
                entities: vec![entity],
            },
        );
    }
    let path = "scripts/dropper.rs";
    let mut dropper = Entity::empty("Dropper", [0.; 3]);
    dropper.script = Some(path.into());
    project.scene.entities.push(dropper);
    project
        .scripts
        .insert(path.into(), "// Physics v2 allocation fixture".into());
    // Every 40 ticks one debris slot is despawned and refilled above the tower; every
    // 90 ticks one ledge slot is despawned and placed again. Near the end the script
    // places the player at x -8, then below the fall limit, so the character body is
    // teleported once by a move and once by a respawn.
    let wat = r#"(module
        (import "mir_v2" "tick" (func $tick (result i64)))
        (import "mir_v2" "set_position" (func $set_position (param i64 i64 f32 f32 f32)))
        (import "mir_v2" "spawn" (func $spawn (param i64 i64 f32 f32 f32 f32 f32) (result i32)))
        (import "mir_v2" "spawned" (func $spawned (param i32) (result i64)))
        (import "mir_v2" "despawn" (func $despawn (param i64 i64) (result i32)))
        (memory (export "memory") 1)
        (global $debris (mut i32) (i32.const 0))
        (global $ledge (mut i32) (i32.const 0))
        (func $cycle (param $at i32) (param $prefab i64) (param $x f32) (param $y f32) (param $vx f32)
            (if (i64.ne (i64.load (local.get $at)) (i64.const 0)) (then
                (drop (call $despawn (i64.load (local.get $at)) (i64.load offset=8 (local.get $at))))))
            (if (call $spawn (local.get $prefab) (i64.const 0)
                    (local.get $x) (local.get $y) (f32.const 0) (local.get $vx) (f32.const 0))
                (then
                    (i64.store (local.get $at) (call $spawned (i32.const 0)))
                    (i64.store offset=8 (local.get $at) (call $spawned (i32.const 1))))))
        (func (export "mir_fixed_update") (param f32 f32 f32 i32)
            (if (i64.eq (i64.rem_u (call $tick) (i64.const 40)) (i64.const 5)) (then
                (call $cycle (i32.mul (global.get $debris) (i32.const 16)) (i64.const 0xdeb215)
                    (f32.const 3.5) (f32.const 7) (f32.const 0.5))
                (global.set $debris (i32.xor (global.get $debris) (i32.const 1)))))
            (if (i64.eq (i64.rem_u (call $tick) (i64.const 90)) (i64.const 45)) (then
                (call $cycle (i32.add (i32.const 32) (i32.mul (global.get $ledge) (i32.const 16)))
                    (i64.const 0x1ed9e)
                    (f32.add (f32.const -14) (f32.convert_i32_u (i32.mul (global.get $ledge) (i32.const 4))))
                    (f32.const 3) (f32.const 0))
                (global.set $ledge (i32.xor (global.get $ledge) (i32.const 1)))))
            (if (i64.eq (call $tick) (i64.const 700)) (then
                (call $set_position (i64.const 0x91a7e2) (i64.const 0)
                    (f32.const -8) (f32.const 0.61) (f32.const 0))))
            (if (i64.eq (call $tick) (i64.const 710)) (then
                (call $set_position (i64.const 0x91a7e2) (i64.const 0)
                    (f32.const -8) (f32.const -50) (f32.const 0))))))"#;
    use base64::Engine as _;
    project.rust_modules.insert(
        path.into(),
        base64::engine::general_purpose::STANDARD.encode(wat::parse_str(wat)?),
    );
    Ok(project)
}

/// Input rows of the physics v2 room: 720 ticks of walking, pushing, jumping and
/// standing still.
fn physics_v2_replay() -> Vec<Replay> {
    let row = |ticks: usize, move_x: f32, jump: bool| Replay {
        ticks,
        input: Input {
            move_x,
            jump,
            ..Input::default()
        },
    };
    vec![
        row(30, 0., false),
        row(200, 1., false),
        row(1, 1., true),
        row(150, 1., false),
        row(1, 1., true),
        row(60, 1., false),
        row(1, 0., true),
        row(40, 0., false),
        row(170, -1., false),
        row(1, -1., true),
        row(66, -1., false),
    ]
}

fn physics_v2_fixture() -> Result<(GamePackage, Vec<Replay>), Box<dyn std::error::Error>> {
    let project = physics_v2_project()?;
    project.validate()?;
    Ok((GamePackage::new(project), physics_v2_replay()))
}

/// [`rapier_restart_fixture`] as a physics v2 project: the pressure plate room is won and
/// restarted three times with the character controller, the gates are fixed colliders and
/// every crate is a Rapier body; then the game leaves for scene B and returns, twice. A
/// persistent spinning crate travels with each scene change and keeps its Rapier state.
fn physics_v2_restart_fixture() -> Result<(GamePackage, Vec<Replay>), Box<dyn std::error::Error>> {
    let (package, rows) = rapier_restart_fixture()?;
    let mut project = package.project;
    project.settings.physics.version = mir_engine::PhysicsVersion::V2;
    project.scene.rapier_props = false;
    let mut carried = Entity::sprite("Carried crate", [60., 3., 0.], [0.8, 0.8, 1.], [0.9, 0.3, 0.3, 1.]);
    carried.id = uuid::Uuid::from_u128(0xca22);
    carried.gameplay.persist = true;
    carried.body = Some(Body {
        initial_velocity: [2., 0.],
        angular_velocity: 3.,
        friction: 0.3,
        ..Default::default()
    });
    project.scene.entities.push(carried);
    let mut floor = Entity::sprite("B floor", [60., -0.5, 0.], [24., 1., 1.], [1.; 4]);
    floor.body = Some(Body {
        kind: BodyKind::Static,
        friction: 0.5,
        ..Default::default()
    });
    project.flow.scenes[0].entities.push(floor);
    project.validate()?;
    Ok((GamePackage::new(project), rows))
}

/// A physics v2 room of collider shapes: circles, capsules, convex polygons and a compound
/// hammer (a box and a circle on one body) tumble down a polyline slope into a valley, a
/// turning kinematic paddle stirs them, and a script cycles two spawn slots of a circle
/// pebble and two of a static convex shelf, so reserved rows with colliders enter and leave
/// the world.
fn collider_shapes_fixture() -> Result<(GamePackage, Vec<Replay>), Box<dyn std::error::Error>> {
    use mir_engine::{Collider2D, ColliderShape, Prefab};
    let mut project = Project::new("Collider shapes room".into(), "empty")?;
    project.settings.two_dimensional = true;
    project.settings.physics.version = mir_engine::PhysicsVersion::V2;
    let body = |name: &str, position: [f32; 2], kind: BodyKind, shapes: Vec<ColliderShape>| {
        let mut entity = Entity::sprite(name, [position[0], position[1], 0.], [1.; 3], [0.6; 4]);
        entity.body = Some(Body {
            kind,
            friction: 0.5,
            restitution: 0.1,
            ..Default::default()
        });
        entity.collider = Some(Collider2D {
            shapes,
            ..Default::default()
        });
        entity
    };
    let rect = |size: [f32; 2], offset: [f32; 2]| ColliderShape::Box {
        size,
        offset,
        angle: 0.,
    };
    let circle = |radius: f32, offset: [f32; 2]| ColliderShape::Circle { radius, offset };
    let polygon = |corners: usize, radius: f32| ColliderShape::Convex {
        points: (0..corners)
            .map(|i| {
                let angle = i as f32 * std::f32::consts::TAU / corners as f32 + 0.3;
                [radius * angle.cos(), radius * angle.sin()]
            })
            .collect(),
    };
    project.scene.entities.push(body(
        "Ground",
        [0., 0.],
        BodyKind::Static,
        vec![
            rect([40., 1.], [0., -0.5]),
            rect([1., 20.], [-19.5, 10.]),
            rect([1., 20.], [19.5, 10.]),
        ],
    ));
    project.scene.entities.push(body(
        "Slope",
        [0., 0.],
        BodyKind::Static,
        vec![ColliderShape::Polyline {
            points: vec![[-18., 10.], [-8., 4.], [-2., 2.5], [4., 3.], [8., 5.]],
            closed: false,
        }],
    ));
    let mut tumblers = Vec::new();
    for (index, x) in [-16.5_f32, -15., -13.5, -12.].into_iter().enumerate() {
        let y = 11.5 - (x + 16.5) * 0.4;
        tumblers.push(body("Ball", [x, y], BodyKind::Dynamic, vec![circle(0.35 + 0.05 * index as f32, [0.; 2])]));
        tumblers.push(body(
            "Capsule",
            [x + 0.4, y + 1.6],
            BodyKind::Dynamic,
            vec![ColliderShape::Capsule {
                radius: 0.3,
                height: 1.2,
                offset: [0.; 2],
                angle: 30. * index as f32,
            }],
        ));
        tumblers.push(body("Polygon", [x - 0.3, y + 3.2], BodyKind::Dynamic, vec![polygon(3 + index, 0.5)]));
    }
    tumblers.push(body(
        "Hammer",
        [-10., 11.],
        BodyKind::Dynamic,
        vec![rect([1.6, 0.3], [0.4, 0.]), circle(0.45, [-0.6, 0.])],
    ));
    project.scene.entities.extend(tumblers);
    let mut paddle = Entity::sprite("Paddle", [1., 4.5, 0.], [3., 0.3, 1.], [0.8; 4]);
    paddle.body = Some(Body {
        kind: BodyKind::Kinematic,
        angular_velocity: 90.,
        ..Default::default()
    });
    project.scene.entities.push(paddle);
    let pebble = body("Pebble", [0.; 2], BodyKind::Dynamic, vec![circle(0.3, [0.; 2])]);
    let shelf = body("Shelf", [0.; 2], BodyKind::Static, vec![polygon(5, 0.8)]);
    for (id, name, entity) in [(0x9eb_u128, "Pebble", pebble), (0x5e1f_u128, "Shelf", shelf)] {
        let id = uuid::Uuid::from_u128(id);
        project.prefabs.insert(
            id,
            Prefab {
                id,
                name: name.into(),
                max_instances: 2,
                entities: vec![entity],
            },
        );
    }
    let path = "scripts/feeder.rs";
    let mut feeder = Entity::empty("Feeder", [0.; 3]);
    feeder.script = Some(path.into());
    project.scene.entities.push(feeder);
    project
        .scripts
        .insert(path.into(), "// Collider shapes allocation fixture".into());
    // Every 60 ticks one pebble slot is despawned and a pebble spawned at the top of the
    // slope; every 120 ticks one shelf slot is despawned and a shelf spawned in the valley.
    // A despawned row frees its slot only after the tick, so a spawn while both slots are
    // taken is refused and that slot stays empty until its next turn.
    let wat = r#"(module
        (import "mir_v2" "tick" (func $tick (result i64)))
        (import "mir_v2" "spawn" (func $spawn (param i64 i64 f32 f32 f32 f32 f32) (result i32)))
        (import "mir_v2" "spawned" (func $spawned (param i32) (result i64)))
        (import "mir_v2" "despawn" (func $despawn (param i64 i64) (result i32)))
        (memory (export "memory") 1)
        (global $pebble (mut i32) (i32.const 0))
        (global $shelf (mut i32) (i32.const 0))
        (func $cycle (param $at i32) (param $prefab i64) (param $x f32) (param $y f32) (param $vx f32)
            (if (i64.ne (i64.load (local.get $at)) (i64.const 0)) (then
                (drop (call $despawn (i64.load (local.get $at)) (i64.load offset=8 (local.get $at))))))
            (if (call $spawn (local.get $prefab) (i64.const 0)
                    (local.get $x) (local.get $y) (f32.const 0) (local.get $vx) (f32.const 0))
                (then
                    (i64.store (local.get $at) (call $spawned (i32.const 0)))
                    (i64.store offset=8 (local.get $at) (call $spawned (i32.const 1))))))
        (func (export "mir_fixed_update") (param f32 f32 f32 i32)
            (if (i64.eq (i64.rem_u (call $tick) (i64.const 60)) (i64.const 10)) (then
                (call $cycle (i32.mul (global.get $pebble) (i32.const 16)) (i64.const 0x9eb)
                    (f32.add (f32.const -16) (f32.convert_i32_u (global.get $pebble))) (f32.const 13)
                    (f32.const 1))
                (global.set $pebble (i32.xor (global.get $pebble) (i32.const 1)))))
            (if (i64.eq (i64.rem_u (call $tick) (i64.const 120)) (i64.const 70)) (then
                (call $cycle (i32.add (i32.const 32) (i32.mul (global.get $shelf) (i32.const 16)))
                    (i64.const 0x5e1f)
                    (f32.add (f32.const 10) (f32.convert_i32_u (i32.mul (global.get $shelf) (i32.const 4))))
                    (f32.const 6) (f32.const 0))
                (global.set $shelf (i32.xor (global.get $shelf) (i32.const 1)))))))"#;
    use base64::Engine as _;
    project.rust_modules.insert(
        path.into(),
        base64::engine::general_purpose::STANDARD.encode(wat::parse_str(wat)?),
    );
    project.validate()?;
    Ok((
        GamePackage::new(project),
        vec![Replay {
            ticks: 720,
            input: Input::default(),
        }],
    ))
}

/// A plank, a log and a wheel meet the short segments between two slopes. A second
/// isolated plank spans most of a full 255-segment strip, exhausting the solver colors.
fn collider_strip_fixture() -> Result<(GamePackage, Vec<Replay>), Box<dyn std::error::Error>> {
    use mir_engine::{Collider2D, ColliderShape};
    let mut project = Project::new("Collider strip".into(), "empty")?;
    project.settings.two_dimensional = true;
    project.settings.physics.version = mir_engine::PhysicsVersion::V2;
    let body = |name: &str, position: [f32; 2], kind: BodyKind, shape: ColliderShape| {
        let mut entity = Entity::sprite(name, [position[0], position[1], 0.], [1.; 3], [0.6; 4]);
        entity.body = Some(Body {
            kind,
            friction: 0.5,
            restitution: 0.1,
            ..Default::default()
        });
        entity.collider = Some(Collider2D {
            shapes: vec![shape],
            ..Default::default()
        });
        entity
    };
    let mut points = vec![[-7., 4.]];
    points.extend((0..=40).map(|i| [-5. + i as f32 * 0.25, 0.]));
    points.push([7., 4.]);
    project.scene.entities.push(body(
        "Strip",
        [0.; 2],
        BodyKind::Static,
        ColliderShape::Polyline {
            points,
            closed: false,
        },
    ));
    project.scene.entities.push(body(
        "Plank",
        [-2., 1.],
        BodyKind::Dynamic,
        ColliderShape::Box {
            size: [4., 0.5],
            offset: [0.; 2],
            angle: 5.,
        },
    ));
    project.scene.entities.push(body(
        "Log",
        [2.5, 2.],
        BodyKind::Dynamic,
        ColliderShape::Capsule {
            radius: 0.25,
            height: 3.,
            offset: [0.; 2],
            angle: 90.,
        },
    ));
    project.scene.entities.push(body(
        "Wheel",
        [-5.5, 5.],
        BodyKind::Dynamic,
        ColliderShape::Circle {
            radius: 1.5,
            offset: [0.; 2],
        },
    ));
    project.scene.entities.push(body(
        "Dense strip",
        [20., 0.],
        BodyKind::Static,
        ColliderShape::Polyline {
            points: (0..=255).map(|i| [-5. + 10. * i as f32 / 255., 0.]).collect(),
            closed: false,
        },
    ));
    project.scene.entities.push(body(
        "Wide plank",
        [20., 1.],
        BodyKind::Dynamic,
        ColliderShape::Box {
            size: [9., 0.5],
            offset: [0.; 2],
            angle: 0.,
        },
    ));
    project.validate()?;
    Ok((
        GamePackage::new(project),
        vec![Replay {
            ticks: 600,
            input: Input::default(),
        }],
    ))
}

/// Ticks after the room replays of [`rapier_restart_fixture`] at which the room's director
/// asks for scene B.
const RAPIER_EXITS: [usize; 2] = [40, 160];

/// Crates stacked on the floor of [`rapier_restart_fixture`].
const TOWER_LEVELS: usize = 2;

/// Ticks before the room's first tick in [`persist_restart_fixture`]: A's first tick asks
/// for the room and the next tick enters it.
const PERSIST_RESTART_LEAD: usize = 2;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let source = args
        .next()
        .ok_or("Expected game.json path, --particle-fixture, --render-growth-fixture, --gameplay-fixture, --logic-fixture, --user-events-fixture, --script-v2-fixture, --script-v2-traps-fixture, --prefab-spawn-fixture, --prefab-spawn-mixed-fixture, --node-clone-fixture, --prefab-cascade-fixture, --prefab-scripts-fixture, --time-fixture, --persist-fixture, --persist-components-fixture, --additive-fixture, --scene-flow-fixture, --room-restart-fixture, --persist-restart-fixture, --rapier-restart-fixture, --physics-v2-fixture, --physics-v2-restart-fixture, --character-fixture, --tile-contact-fixture, --joint-fixture, --queries-fixture, --collider-shapes-fixture, --collider-scale-fixture, --collider-strip-fixture, --collider-two-strips-fixture, --collider-four-strips-fixture, --collider-bridge-strips-fixture, --large-island-fixture, --large-island-contacts-fixture, --compare-gameplay-rules, --rapier-fixture, or --rapier-ccd-fixture")?;
    if source == "--compare-gameplay-rules" {
        return compare_gameplay_rules();
    }
    let trail_tags: Option<&[&str]> = if source == "--prefab-spawn-fixture" {
        Some(&["residue", "trail"])
    } else if source == "--prefab-spawn-mixed-fixture" {
        Some(&["residue"])
    } else {
        None
    };
    let (game, trace) = if source == "--particle-fixture" {
        particle_fixture()?
    } else if source == "--render-growth-fixture" {
        // Particles grow beyond upload/visibility capacities established by
        // the first 30 frames while secondary cameras and effects are active.
        (GamePackage::from_json(include_bytes!("runtime_allocations/render_growth.json"))?,
            vec![Replay { ticks: 108, input: Input::default() }])
    } else if source == "--rapier-fixture" {
        rapier_fixture(3.)?
    } else if source == "--rapier-ccd-fixture" {
        rapier_fixture(42.)?
    } else if source == "--gameplay-fixture" || source == "--logic-fixture" {
        gameplay_fixture(source == "--logic-fixture")?
    } else if source == "--user-events-fixture" || source == "--exposure-events-fixture" {
        user_events_fixture(source == "--exposure-events-fixture")?
    } else if source == "--script-v2-fixture" || source == "--script-v2-traps-fixture" {
        script_v2_fixture(source == "--script-v2-traps-fixture")?
    } else if let Some(trail_tags) = trail_tags {
        prefab_spawn_fixture(trail_tags)?
    } else if source == "--node-clone-fixture" {
        node_clone::fixture()?
    } else if source == "--prefab-cascade-fixture" {
        prefab_cascade_fixture()?
    } else if source == "--prefab-scripts-fixture" {
        prefab_scripts_fixture()?
    } else if source == "--time-fixture" {
        time_fixture()?
    } else if source == "--persist-fixture" {
        persist_fixture()?
    } else if source == "--persist-components-fixture" {
        persist_components_fixture()?
    } else if source == "--additive-fixture" {
        additive_fixture()?
    } else if source == "--scene-flow-fixture" {
        scene_flow_fixture()?
    } else if source == "--room-restart-fixture" {
        room_restart_fixture()?
    } else if source == "--rapier-restart-fixture" {
        rapier_restart_fixture()?
    } else if source == "--persist-restart-fixture" {
        persist_restart_fixture()?
    } else if source == "--physics-v2-fixture" {
        physics_v2_fixture()?
    } else if source == "--physics-v2-restart-fixture" {
        physics_v2_restart_fixture()?
    } else if source == "--character-fixture" {
        character_fixture()?
    } else if source == "--tile-contact-fixture" {
        tile_contacts::fixture()?
    } else if source == "--joint-fixture" {
        joint_fixture()?
    } else if source == "--large-island-fixture" || source == "--large-island-contacts-fixture" {
        large_island_fixture(source == "--large-island-contacts-fixture")?
    } else if source == "--queries-fixture" {
        queries::fixture()?
    } else if source == "--collider-shapes-fixture" {
        collider_shapes_fixture()?
    } else if source == "--collider-scale-fixture" {
        scale::fixture()?
    } else if source == "--collider-strip-fixture" {
        collider_strip_fixture()?
    } else if let Some(layout) = multi_strip::Layout::from_flag(&source) {
        multi_strip::fixture(layout)?
    } else {
        let game = GamePackage::from_json(&std::fs::read(&source)?)?;
        let trace = serde_json::from_slice(&std::fs::read(
            args.next().ok_or("Expected input trace path")?,
        )?)?;
        (game, trace)
    };
    let package = !source.to_string_lossy().starts_with("--");
    let options: Vec<_> = args.collect();
    if let [option, path] = options.as_slice()
        && option == "--write-player-fixture"
    {
        if source != "--persist-fixture" {
            return Err("--write-player-fixture requires --persist-fixture".into());
        }
        std::fs::write(path, game.to_json()?)?;
        return Ok(());
    }
    let mut load = Sample::default();
    // An exported package starts where the native player and the server start it: at the
    // flow's start scene, through its loading scene. Fixtures start in their current scene.
    let mut world = load.record(|| {
        if package {
            Runtime::new(&game.project)
        } else {
            Runtime::from_current_scene(&game.project)
        }
    })?;
    let (mut require_zero_simulation, mut require_zero_display, mut require_zero_transitions) =
        (false, false, false);
    #[cfg(feature = "render")]
    let mut require_zero_render = false;
    #[cfg(all(feature = "render-allocation-audit", not(target_arch = "wasm32")))]
    let mut require_zero_postload = false;
    #[cfg(feature = "render")]
    let mut require_dynamic_shadow = false;
    let (mut tick_timings, mut print_hash, mut hash_trace) = (false, false, false);
    let mut compare_snapshot = false;
    for option in &options {
        match option.to_str() {
            Some("--tick-timings") => tick_timings = true,
            Some("--print-hash") => print_hash = true,
            Some("--compare-snapshot") => compare_snapshot = true,
            Some("--hash-trace") => hash_trace = true,
            Some("--render") if cfg!(feature = "render") => {}
            Some("--profile-render") if cfg!(all(feature = "render-profiling", not(target_arch = "wasm32"))) => {}
            #[cfg(feature = "render")]
            Some("--require-zero-render") => require_zero_render = true,
            #[cfg(all(feature = "render-allocation-audit", not(target_arch = "wasm32")))]
            Some("--require-zero-render-from-load") => {
                require_zero_render = true;
                require_zero_postload = true;
            }
            #[cfg(feature = "render")]
            Some("--require-dynamic-shadow") => require_dynamic_shadow = true,
            Some("--audio") if cfg!(feature = "native-audio") => {}
            Some("--require-zero-simulation") => require_zero_simulation = true,
            Some("--require-zero-display") => require_zero_display = true,
            Some("--require-zero-transitions") => require_zero_transitions = true,
            _ => return Err(format!("Unknown option or missing Cargo feature: {option:?}").into()),
        }
    }
    // As the native player and the server do: prepare every scene world before play, and
    // keep one presentation frame per scene, refreshed once for each prepared world.
    let mut preparation = Sample::default();
    preparation.record(|| world.prepare_deployment())?;
    let mut frame_scene = world.active_scene().id;
    let mut frame = PresentationFrame::default();
    // Keep the transferred frame independent of the borrowed display frame.
    // A single owner returns its storage before the next presentation.
    let (mut transfer, mut spare_frames) = preparation.record(|| {
        let spares: Vec<_> = game
            .project
            .scenes()
            .filter(|scene| scene.id != frame_scene)
            .map(|scene| (scene.id, PresentationFrame::default(), Box::<PresentationFrame>::default()))
            .collect();
        (Box::<PresentationFrame>::default(), spares)
    });
    preparation.record(|| {
        for prepared in world.prepared_worlds() {
            let view = prepared.play_camera().unwrap_or_default();
            let id = prepared.active_scene().id;
            if id == frame_scene {
                black_box(frame.update(prepared, &view));
                black_box(transfer.update(prepared, &view));
            } else if let Some((_, spare, other)) =
                spare_frames.iter_mut().find(|(scene, ..)| *scene == id)
            {
                black_box(spare.update(prepared, &view));
                black_box(other.update(prepared, &view));
            }
        }
    });
    #[cfg(feature = "native-audio")]
    let prepare_audio = |world: &mut Runtime| -> Result<_, String> {
        world.options.volume_step = Some(0);
        let (audio, warnings) =
            mir_engine::audio::SceneAudio::for_scene_with_script_sounds(
                world.active_scene(),
                world.script_sounds(),
                |path| game.sound_bytes(path),
            );
        if let Some(warning) = warnings.first() {
            return Err(format!(
                "Audio setup: {}: {}",
                warning.file, warning.message
            ));
        }
        Ok(audio)
    };
    #[cfg(feature = "native-audio")]
    let mut audio = options
        .iter()
        .any(|arg| arg == "--audio")
        .then(|| prepare_audio(&mut world))
        .transpose()?;
    #[cfg(feature = "native-audio")]
    let (mut mixing, mut cue_ticks, mut cues) = (Sample::default(), Sample::default(), 0);
    #[cfg(feature = "render")]
    let render_requested = options.iter().any(|arg| arg == "--render");
    #[cfg(feature = "render")]
    let trace_render = std::env::var_os("MIR_TRACE_RENDER_ALLOCATIONS").is_some();
    #[cfg(feature = "render")]
    if (require_zero_render || require_dynamic_shadow) && !render_requested {
        return Err("Render allocation/shadow checks require --render".into());
    }
    #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
    let mut profile_report = if options.iter().any(|arg| arg == "--profile-render") {
        if !render_requested || require_zero_render {
            return Err("--profile-render requires --render without --require-zero-render".into());
        }
        Some(render_profile::Report::default())
    } else {
        None
    };
    #[cfg(feature = "render")]
    let mut renderer = if render_requested {
        use mir_engine::render::Renderer;
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
        let mut renderer = if profile_report.is_some() {
            pollster::block_on(Renderer::offscreen_with_pass_profiling(1280, 720))?
        } else {
            pollster::block_on(Renderer::offscreen(1280, 720))?
        };
        #[cfg(not(all(feature = "render-profiling", not(target_arch = "wasm32"))))]
        let mut renderer = pollster::block_on(Renderer::offscreen(1280, 720))?;
        renderer.load_textures(&game)?;
        // Match native player startup. A hidden restart control can first
        // appear long after warmup, and must already have a resident raster.
        #[cfg(not(target_arch = "wasm32"))]
        renderer.prepare_deployment(&world, &Default::default(), false)?;
        println!(
            "GPU: {} ({:?}) at 1280×720; 30 warmup frames",
            renderer.adapter_name, renderer.adapter_backend
        );
        Some(renderer)
    } else {
        None
    };
    #[cfg(all(feature = "render-allocation-audit", not(target_arch = "wasm32")))]
    let gpu_startup = require_zero_render.then(wgpu::hal::resource_audit::snapshot);
    #[cfg(feature = "render")]
    let mut early_render = Sample::default();
    #[cfg(all(feature = "render-allocation-audit", not(target_arch = "wasm32")))]
    let (mut gpu_audit_frames, mut gpu_after_first_30_frames) = (0, None);
    #[cfg(feature = "render")]
    let (mut submission, mut completion, mut timings) =
        (Sample::default(), Sample::default(), Vec::new());
    #[cfg(feature = "render")]
    let mut shadow_paths = [0u64; 5];
    let mut cameras = Sample::default();
    let (mut ticks, mut first, mut warm, mut owned) = (
        Sample::default(),
        Sample::default(),
        Sample::default(),
        Sample::default(),
    );
    let mut scene_frames = 0;
    let mut transitions = Sample::default();
    // Each scene change: replay tick, the tick's and the next frame's allocations, the
    // entered scene and whether it restarted the same scene.
    let mut changes: Vec<Transition> = Vec::new();
    let mut first_allocating_tick = None;
    // First reused display frame after the first of its scene that allocated.
    let mut first_allocating_frame = None;
    // Spawned, despawned and refused spawns seen across the replay.
    let mut spawn_events = [0usize; 3];
    let mut verified_templates = 0usize;
    let mut awaiting_detach = std::collections::HashSet::new();
    let mut detached_components = 0usize;
    let mut spawned_slots = std::collections::HashSet::new();
    let mut reused_slots = 0usize;
    // Times the cascade fixture's tag joined a bullet and was detached by its despawn.
    let mut tag_moves = [0usize; 2];
    let mut tag_parent = None;
    #[cfg(feature = "native-audio")]
    let before_workers = other_threads();
    // Wall-clock time of each simulation tick that stayed in its scene, for --tick-timings.
    let (mut v2_ticks, mut farthest) = (0_usize, f32::MIN);
    let mut character_failures = Vec::new();
    let mut joint_samples = Vec::new();
    let mut island_farthest = (source == "--large-island-fixture").then_some(f32::NEG_INFINITY);
    let mut island_floor_contacts = (source == "--large-island-contacts-fixture")
        .then(|| std::collections::HashSet::with_capacity(128));
    let mut first_floor_tick = None;
    let mut first_stop_tick = None;
    let mut query_probe = (source == "--queries-fixture").then(queries::Probe::default);
    let mut scale_probe = (source == "--collider-scale-fixture").then(scale::Probe::default);
    let mut multi_strip_probe = multi_strip::Layout::from_flag(&source).map(multi_strip::Probe::new);
    let mut clone_probe =
        (source == "--node-clone-fixture").then(|| node_clone::Probe::new(&game.project));
    let mut durations: Vec<std::time::Duration> =
        Vec::with_capacity(trace.iter().map(|row| row.ticks).sum());
    if print_hash || hash_trace {
        use sha2::{Digest, Sha256};
        use mir_engine::runtime::checkpoint::{game_id, state_hash};
        println!("game id: {}", game_id(&game.project)?);
        println!("input hash: {}", hex::encode(Sha256::digest(serde_json::to_vec(&trace)?)));
        println!("initial state hash: {}", state_hash(&world)?);
    }
    for row in trace {
        for _ in 0..row.ticks {
            let input = row.input.clone();
            let before = world.scene_generation;
            let scene_before = world.active_scene().id;
            let mut step = Sample::default();
            let joint_tick = (source == "--joint-fixture").then(|| {
                ticks.count + transitions.count + 1 - changes.last().map_or(0, |c| c.tick)
            });
            let started = std::time::Instant::now();
            TRACE_TICK.store(ticks.count + transitions.count + 1, Ordering::Relaxed);
            let stepped = step.record(|| {
                if query_probe.is_some() {
                    queries::query(&world)?;
                }
                if let Some(probe) = &multi_strip_probe {
                    probe.before_step(&mut world, ticks.count + transitions.count + 1)?;
                }
                if let Some(tick @ 1..=60) = joint_tick {
                    if tick == 1 && !world.apply_impulse(FORCE_PROBE, [0., 4.]) {
                        return Err("Impulse rejected in the joint fixture");
                    }
                    if tick == 1 && !world.apply_impulse(SWEEP_PROBE, [240., 0.]) {
                        return Err("Sweep impulse rejected in the joint fixture");
                    }
                    if !world.apply_force(FORCE_PROBE, [4., 0.]) {
                        return Err("Force rejected in the joint fixture");
                    }
                }
                world.step(1. / 60., input);
                if source == "--tile-contact-fixture" {
                    tile_contacts::verify(&world, ticks.count + transitions.count + 1)?;
                }
                Ok(())
            });
            TRACE_TICK.store(0, Ordering::Relaxed);
            stepped?;
            let elapsed = started.elapsed();
            if tick_timings && before == world.scene_generation {
                durations.push(elapsed);
            }
            // Diagnostics run outside the allocation and tick timing samples. Use
            // a separate execution when investigating the first divergent tick.
            if hash_trace {
                println!("state hash at tick {}: {}",
                    ticks.count + transitions.count + 1,
                    mir_engine::runtime::checkpoint::state_hash(&world)?);
            }
            if joint_tick == Some(60) {
                joint_samples.push(joint_sample(&world)?);
            }
            if let Some(farthest) = &mut island_farthest {
                let [x, _] = world.entity_position_2d(LARGE_ISLAND_TAIL).ok_or("Missing island tail")?;
                *farthest = farthest.max(x);
            }
            if let Some(probe) = &mut query_probe {
                probe.observe(&world, ticks.count + transitions.count + 1)?;
            }
            if let Some(probe) = &mut scale_probe {
                probe.observe(&world, before)?;
            }
            if let Some(probe) = &mut multi_strip_probe {
                probe.observe(&world, ticks.count + transitions.count + 1);
            }
            if let Some(tick @ 1..=2) = joint_tick {
                let [x, y] = world.entity_position_2d(SWEEP_PROBE).ok_or("Missing sweep probe")?;
                let expected = if tick == 1 { 72. } else { 73. - 0.125 - 0.04 };
                if !((x - expected).abs() < 0.02 && (y - 8.).abs() < 0.001) {
                    return Err(format!(
                        "CCD probe at tick {tick}: expected [{expected}, 8], got [{x}, {y}]"
                    ).into());
                }
            }
            if source == "--character-fixture" {
                check_character_tick(
                    &world,
                    ticks.count + transitions.count + 1,
                    &mut character_failures,
                );
            }
            if source == "--physics-v2-fixture" {
                // Outside the measured step: how far right the player got.
                v2_ticks += 1;
                if v2_ticks % 10 == 0
                    && let Some(player) = world.snapshot().entities.iter().find(|e| e.name == "Player")
                {
                    farthest = farthest.max(player.transform.position[0]);
                }
            }
            for event in world.events.current() {
                match event {
                    mir_engine::runtime::events::Event::Collision {
                        entities,
                        entered: true,
                        ..
                    } if source == "--large-island-fixture"
                        && entities.contains(&LARGE_ISLAND_STOP) =>
                    {
                        first_stop_tick.get_or_insert(ticks.count + 1);
                    }
                    mir_engine::runtime::events::Event::Collision {
                        entities,
                        entered: true,
                        ..
                    } if entities.contains(&LARGE_ISLAND_FLOOR) =>
                    {
                        let Some(contacts) = &mut island_floor_contacts else {
                            continue;
                        };
                        first_floor_tick.get_or_insert(ticks.count + 1);
                        let other = if entities[0] == LARGE_ISLAND_FLOOR {
                            entities[1]
                        } else {
                            entities[0]
                        };
                        contacts.insert(other);
                    }
                    mir_engine::runtime::events::Event::Spawned { .. } => spawn_events[0] += 1,
                    mir_engine::runtime::events::Event::Despawned { .. } => spawn_events[1] += 1,
                    mir_engine::runtime::events::Event::SpawnRejected { .. } => {
                        spawn_events[2] += 1
                    }
                    _ => {}
                }
            }
            if source == "--prefab-cascade-fixture" {
                let parent = world
                    .active_scene()
                    .entities
                    .iter()
                    .find(|e| e.id == uuid::Uuid::from_u128(0x7a6))
                    .and_then(|e| e.parent);
                if parent != tag_parent {
                    tag_moves[usize::from(parent.is_none())] += 1;
                    tag_parent = parent;
                }
            }
            if before == world.scene_generation {
                if step.calls != 0 && first_allocating_tick.is_none() {
                    first_allocating_tick = Some((ticks.count + transitions.count + 1, step.calls));
                }
                ticks.merge(step);
            } else {
                let entered = world.active_scene();
                changes.push(Transition {
                    tick: ticks.count + transitions.count + 1,
                    calls: step.calls,
                    bytes: step.bytes,
                    frame_calls: 0,
                    frame_bytes: 0,
                    scene: entered.name.clone(),
                    restart: entered.id == scene_before,
                });
                transitions.merge(step);
                scene_frames = 0;
                let next = world.active_scene().id;
                if next != frame_scene
                    && let Some((id, spare, other)) =
                        spare_frames.iter_mut().find(|(scene, ..)| *scene == next)
                {
                    std::mem::swap(&mut frame_scene, id);
                    std::mem::swap(&mut frame, spare);
                    std::mem::swap(&mut transfer, other);
                }
                #[cfg(feature = "native-audio")]
                if audio.is_some() {
                    audio = Some(prepare_audio(&mut world)?);
                }
            }
            scene_frames += 1;
            let view = cameras.record(|| {
                let view = world.play_camera().unwrap_or_default();
                #[cfg(feature = "render")]
                if require_dynamic_shadow {
                    // Change only the presentation camera; simulation/replay state is untouched.
                    let mut moving = view;
                    moving.center[0] += ((scene_frames % 30) as f32 - 15.) * 0.025;
                    return moving;
                }
                view
            });
            transfer = owned.record(|| {
                transfer.update(&world, &view);
                transfer
            });
            let presented = transfer.scene().expect("updated presentation");
            black_box(presented);
            if compare_snapshot {
                // Explicit, allocating reference outside the measured path.
                // Reusable frames keep dormant spawn slots. Documents omit them.
                let mut document = presented.clone();
                document.entities.retain(|entity| !entity.id.is_nil());
                if document != world.presentation_snapshot_for(&view) {
                    return Err(format!("Presentation mismatch at tick {}", owned.count).into());
                }
            }
            let mut sample = Sample::default();
            let scene = sample.record(|| frame.update(&world, &view));
            black_box(&*scene);
            if let Some(probe) = &mut clone_probe {
                probe.observe(scene, ticks.count)?;
            }
            if let Some(trail_tags) = trail_tags {
                for row in &scene.entities {
                    if !row.components.contains_key("Damage") && awaiting_detach.remove(&row.id) {
                        detached_components += 1;
                    }
                }
                // Verify the actual reactivated row, not a permanently live template.
                for event in world.events.current() {
                    if let mir_engine::runtime::events::Event::Spawned { entity, .. } = event {
                        let (slot, root) = scene
                            .entities
                            .iter()
                            .enumerate()
                            .find(|(_, row)| row.id == *entity)
                            .ok_or("Missing spawned row in the reused frame")?;
                        if !spawned_slots.insert(slot) {
                            reused_slots += 1;
                        }
                        let values = root.components.get("Damage")
                            .ok_or("Missing spawned component in the reused frame")?;
                        if values["amount"] != 3
                            || values["channel"] != "charged spark"
                            || values["offset"][0] != 1.5
                            || values["offset"][1] != -2.5
                            || values["tags"].as_array().is_none_or(|tags| {
                                tags.len() != 2 || tags[0] != "plasma" || tags[1] != "charged"
                            })
                        {
                            return Err("Spawned template lost its component values".into());
                        }
                        verified_templates += 1;
                        awaiting_detach.insert(*entity);
                        let child = scene.entities.iter().find(|row| row.parent == Some(*entity))
                            .ok_or("Missing spawned child in the reused frame")?;
                        let values = child.components.get("Damage")
                            .ok_or("Missing spawned child component")?;
                        if values["amount"] != 7
                            || values["channel"] != "trail residue"
                            || values["offset"][0] != -3.5
                            || values["offset"][1] != 4.5
                            || values["tags"].as_array().is_none_or(|tags| {
                                tags.len() != trail_tags.len()
                                    || tags.iter().zip(trail_tags).any(|(tag, expected)| tag != *expected)
                            })
                        {
                            return Err("Spawned child lost its independent component values".into());
                        }
                        verified_templates += 1;
                        awaiting_detach.insert(child.id);
                    }
                }
            }
            if scene_frames == 1 {
                if before != world.scene_generation
                    && let Some(change) = changes.last_mut()
                {
                    change.frame_calls = sample.calls;
                    change.frame_bytes = sample.bytes;
                }
                first.merge(sample);
            } else {
                if sample.calls != 0 && first_allocating_frame.is_none() {
                    first_allocating_frame = Some((ticks.count + transitions.count, sample.calls));
                }
                warm.merge(sample);
            }
            #[cfg(feature = "native-audio")]
            if let Some(audio) = &mut audio {
                let issued = world.listener_mix().cues.len();
                cues += issued;
                let sample = if issued == 0 {
                    &mut mixing
                } else {
                    &mut cue_ticks
                };
                sample.record(|| audio.update_mix(&world));
                std::thread::sleep(std::time::Duration::from_secs_f64(1. / 60.));
            }
            #[cfg(feature = "render")]
            if let Some(renderer) = &mut renderer {
                let started = std::time::Instant::now();
                #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
                if let Some(report) = &mut profile_report {
                    renderer.render(scene, &view, None)?;
                    if scene_frames > 30 {
                        report.frame(renderer, started.elapsed());
                        let paths = renderer.shadow_stats();
                        for (total,value) in shadow_paths.iter_mut().zip([paths.polar_lights, paths.distance_lights,
                            paths.refined_lights, u32::from(paths.field_built), u32::from(paths.field_reused)]) {
                            *total += u64::from(value);
                        }
                    }
                    report.poll(renderer, false);
                    continue;
                }
                if scene_frames > 30 {
                    if trace_render {
                        TRACE_TICK.store(ticks.count + transitions.count, Ordering::Relaxed);
                    }
                    let result = submission.record(|| renderer.render(scene, &view, None));
                    TRACE_TICK.store(0, Ordering::Relaxed);
                    result?;
                    let paths = renderer.shadow_stats();
                    for (total,value) in shadow_paths.iter_mut().zip([paths.polar_lights, paths.distance_lights,
                        paths.refined_lights, u32::from(paths.field_built), u32::from(paths.field_reused)]) {
                        *total += u64::from(value);
                    }
                    completion.record(|| renderer.wait_for_gpu());
                    timings.push(started.elapsed());
                } else {
                    if trace_render {
                        TRACE_TICK.store(ticks.count + transitions.count, Ordering::Relaxed);
                    }
                    let result = early_render.record(|| {
                        let result = renderer.render(scene, &view, None);
                        if result.is_ok() {
                            renderer.wait_for_gpu();
                        }
                        result
                    });
                    TRACE_TICK.store(0, Ordering::Relaxed);
                    result?;
                }
                #[cfg(all(feature = "render-allocation-audit", not(target_arch = "wasm32")))]
                if gpu_startup.is_some() {
                    gpu_audit_frames += 1;
                    if gpu_audit_frames == 30 {
                        gpu_after_first_30_frames = Some(wgpu::hal::resource_audit::snapshot());
                    }
                }
            }
        }
    }
    #[cfg(all(feature = "render-allocation-audit", not(target_arch = "wasm32")))]
    let mut gpu_postload_requests = 0;
    #[cfg(all(feature = "render-allocation-audit", not(target_arch = "wasm32")))]
    if let Some(startup) = gpu_startup {
        let current = wgpu::hal::resource_audit::snapshot();
        let after_first_30 = gpu_after_first_30_frames.unwrap_or(current);
        println!("MIR GPU resource audit rendered_frames={gpu_audit_frames}");
        if let Some(renderer) = &renderer {
            println!("Moving plane frames: {}", renderer.moving_plane_frames());
            println!("Retained offscreen frames: {}", renderer.retained_offscreen_frames());
        }
        for (index, name) in wgpu::hal::resource_audit::NAMES.into_iter().enumerate() {
            let startup = startup[index];
            let first_30 = after_first_30[index] - startup;
            let after_30 = current[index] - after_first_30[index];
            let postload = first_30 + after_30;
            println!(
                "MIR GPU resource audit {name} startup={startup} postload={postload} first_30_frames={first_30} after_30_frames={after_30}"
            );
            gpu_postload_requests += postload;
        }
    }
    #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
    if let (Some(mut report), Some(renderer)) = (profile_report, renderer.as_mut()) {
        report.poll(renderer, true);
        report.print();
    }
    #[cfg(feature = "render")]
    if renderer.is_some() {
        println!("Measured shadow routes polar/jfa/refined/field builds/reuses: {shadow_paths:?}");
        if require_dynamic_shadow && (shadow_paths[1] + shadow_paths[2] == 0 || shadow_paths[3] < 2) {
            return Err("Dynamic shadow verification did not execute multiple actual field rebuilds".into());
        }
    }
    #[cfg(feature = "native-audio")]
    let after_workers = other_threads();
    println!(
        "{} ({} authored entities)",
        game.project.scene.name,
        game.project.scene.entities.len()
    );
    for (name, sample) in [
        ("scene load", &load),
        ("deployment preparation", &preparation),
        ("scene transition ticks", &transitions),
        ("simulation", &ticks),
        ("play camera", &cameras),
        ("owned presentation", &owned),
        ("first reused frame", &first),
        ("remaining reused frames", &warm),
    ] {
        println!(
            "{name}: {} samples, {} calls, {} requested bytes",
            sample.count, sample.calls, sample.bytes
        );
    }
    for change in &changes {
        println!(
            "  tick {}: {} {} — tick {} calls, {} bytes; next frame {} calls, {} bytes",
            change.tick,
            if change.restart { "restart" } else { "enter" },
            change.scene,
            change.calls,
            change.bytes,
            change.frame_calls,
            change.frame_bytes
        );
    }
    #[cfg(feature = "native-audio")]
    if mixing.count + cue_ticks.count > 0 {
        println!(
            "ticks with cues: {} ticks, {} calls, {} requested bytes",
            cue_ticks.count, cue_ticks.calls, cue_ticks.bytes
        );
        println!(
            "background threads throughout replay: {} calls, {} requested bytes",
            after_workers.0 - before_workers.0,
            after_workers.1 - before_workers.1
        );
        mixing.merge(cue_ticks);
        println!(
            "audio mix: {} ticks, {} cues, {} calls, {} requested bytes",
            mixing.count, cues, mixing.calls, mixing.bytes
        );
    }
    #[cfg(feature = "render")]
    if source == "--particle-fixture" {
        if let Some(renderer) = &renderer {
            println!("Particle pool final frame: {:?}", renderer.last_frame_stats());
        }
    }
    #[cfg(feature = "render")]
    if early_render.count != 0 {
        println!("render warmup incl. GPU fence: {} frames, {} calls, {} requested bytes",
            early_render.count, early_render.calls, early_render.bytes);
    }
    #[cfg(feature = "render")]
    if !timings.is_empty() {
        timings.sort_unstable();
        let percentile =
            |p: usize| timings[(p * timings.len()).div_ceil(100) - 1].as_secs_f64() * 1000.;
        println!(
            "wgpu recording and submission: {} calls, {} requested bytes",
            submission.calls, submission.bytes
        );
        println!(
            "GPU fence wait: {} calls, {} requested bytes",
            completion.calls, completion.bytes
        );
        println!(
            "render incl. GPU fence: {} frames, {} calls, {} requested bytes, p50 {:.2} ms, p95 {:.2} ms, p99 {:.2} ms",
            submission.count,
            submission.calls + completion.calls,
            submission.bytes + completion.bytes,
            percentile(50),
            percentile(95),
            percentile(99)
        );
    }
    if tick_timings && !durations.is_empty() {
        durations.sort_unstable();
        let percentile = |p: usize| {
            durations[(p * durations.len()).div_ceil(100) - 1].as_secs_f64() * 1000.
        };
        println!(
            "tick timings: {} ticks, p50 {:.4} ms, p95 {:.4} ms, p99 {:.4} ms, max {:.4} ms",
            durations.len(),
            percentile(50),
            percentile(95),
            percentile(99),
            durations.last().unwrap().as_secs_f64() * 1000.
        );
    }
    if print_hash || hash_trace {
        println!(
            "state hash: {}",
            mir_engine::runtime::checkpoint::state_hash(&world)?
        );
    }
    if let Some(probe) = query_probe {
        probe.finish(&world, ticks.count)?;
    }
    if let Some(probe) = scale_probe {
        probe.finish(&world)?;
    }
    if let Some(probe) = multi_strip_probe {
        probe.finish(&world, ticks.count)?;
    }
    if let Some(probe) = clone_probe {
        probe.finish(&world, ticks.count, spawn_events)?;
    }
    if source == "--joint-fixture" {
        if changes.len() != 3
            || !changes.iter().all(|change| change.restart)
            || !world.reusable()
            || !world.diagnostics.is_empty()
            || joint_samples.len() != 4
            || !joint_samples.windows(2).all(|pair| pair[0] == pair[1])
        {
            return Err(format!(
                "Joint replay diverged: {} samples, {} transitions, reusable {}, diagnostics {:?}",
                joint_samples.len(),
                changes.len(),
                world.reusable(),
                world.diagnostics.first()
            )
            .into());
        }
        println!(
            "joints: 67 constraints, force and impulse, CCD sensor and solid, 70 matching positions after each of 3 restarts"
        );
    }
    if source == "--character-fixture" {
        if ticks.count != 120 || !world.diagnostics.is_empty() || !character_failures.is_empty() {
            return Err(format!(
                "Character fixture: {} ticks, diagnostics {:?}, missed paths {character_failures:?}",
                ticks.count, world.diagnostics.first()
            )
            .into());
        }
        println!("characters: step, snap, slope, coyote time, buffered and short jumps, one-way landing and compound rider verified");
    }
    if source == "--tile-contact-fixture" {
        if ticks.count != 150 || !world.diagnostics.is_empty() {
            return Err("Tile contact fixture did not complete 150 ticks cleanly".into());
        }
        println!("tiles: resting floor, compound deduplication, corner contacts, and exit verified");
    }
    if source == "--physics-v2-fixture" || source == "--physics-v2-restart-fixture" {
        let scene = world.snapshot();
        let [spawned, despawned, _] = spawn_events;
        let restart = source == "--physics-v2-restart-fixture";
        let entered = |name: &str, restart: bool| {
            changes
                .iter()
                .filter(|change| change.scene == name && change.restart == restart)
                .count()
        };
        let moves = (
            entered("Pressure Plate Room", true),
            entered("B", false),
            entered("Pressure Plate Room", false),
        );
        let reusable = world.prepared_worlds().all(Runtime::reusable);
        let carried = scene.entities
            .iter()
            .any(|e| e.id == uuid::Uuid::from_u128(0xca22));
        // The room's path: the player got through the gate (x 2.5, too tall to jump over)
        // to the water (x 8 to 14), and the first crate was pushed off its start (x -5).
        let x_at = |name: &str| {
            scene
                .entities
                .iter()
                .find(|e| e.name == name)
                .map(|e| e.transform.position[0])
                .filter(|x| x.is_finite())
                .ok_or_else(|| format!("Missing {name} or non-finite x in the physics v2 fixture"))
        };
        let (passed, paths) = if restart {
            (
                moves == (3, 2, 2) && reusable && carried,
                format!("restarts/exits/returns {moves:?}, every world reusable {reusable}, carried crate present {carried}"),
            )
        } else {
            let pushed = x_at("Pushed crate")? + 5.;
            let player_x = x_at("Player")?;
            (
                spawned >= 10
                    && despawned + 4 >= spawned
                    && farthest.is_finite()
                    && farthest >= 8.
                    && pushed >= 3.
                    && (-11.5..-10.).contains(&player_x),
                format!("{spawned} spawned, {despawned} despawned, player reached x {farthest:.2}, crate pushed {pushed:.2}, player ended at x {player_x:.2}"),
            )
        };
        if !passed || !world.diagnostics.is_empty() {
            return Err(format!(
                "The physics v2 fixture missed its paths: {paths}, diagnostics {:?}",
                world.diagnostics.first()
            )
            .into());
        }
        println!("physics v2{}: {paths}", if restart { " restart" } else { "" });
    }
    if source == "--collider-shapes-fixture" {
        let [spawned, despawned, rejected] = spawn_events;
        let scene = world.snapshot();
        let mut counts = [0_usize; 4];
        let mut inside = true;
        let mut downhill = 0;
        for entity in &scene.entities {
            let index = match entity.name.as_str() {
                "Ball" => 0,
                "Capsule" => 1,
                "Polygon" => 2,
                "Hammer" => 3,
                _ => continue,
            };
            counts[index] += 1;
            let [x, y, _] = entity.transform.position;
            inside &= (-19.0..19.).contains(&x) && (-0.1..20.).contains(&y);
            downhill += usize::from(x > -8.);
        }
        // 18 spawn attempts, six rejected while slots await end-of-tick reclamation.
        // Require all original tumblers and a strict majority past the bend at x -8.
        let total: usize = counts.iter().sum();
        if !world.diagnostics.is_empty()
            || spawn_events != [12, 10, 6]
            || counts != [4, 4, 4, 1]
            || !inside
            || 2 * downhill <= total
        {
            return Err(format!(
                "The collider shapes fixture missed its paths: {spawned} spawned, {despawned} despawned, {rejected} rejected, counts {counts:?}, all inside {inside}, {downhill} of {total} downhill, diagnostics {:?}",
                world.diagnostics.first()
            )
            .into());
        }
        println!(
            "collider shapes: {spawned} spawned, {despawned} despawned, {downhill} of {total} shapes past the slope bend, {rejected} rejected"
        );
    }
    if source == "--collider-strip-fixture" {
        let scene = world.snapshot();
        let at = |name: &str| {
            scene.entities.iter().find(|e| e.name == name)
                .map(|e| e.transform.position)
                .ok_or_else(|| format!("Missing {name} in the collider strip fixture"))
        };
        let resting = [at("Plank")?, at("Log")?, at("Wheel")?, at("Wide plank")?];
        // Require actual landing, not just staying inside the room at the spawn point.
        let on_strip = resting[..2].iter().all(|[x, y, _]| {
            (-7.0..7.).contains(x) && (*y - 0.25).abs() < 0.03
        }) && (-7.0..7.).contains(&resting[2][0])
            && (1.4..2.5).contains(&resting[2][1])
            && (resting[3][0] - 20.).abs() < 0.1
            && (resting[3][1] - 0.25).abs() < 0.03;
        if !world.diagnostics.is_empty() || !on_strip {
            return Err(format!(
                "The collider strip fixture missed its paths: {resting:?}, diagnostics {:?}",
                world.diagnostics.first()
            )
            .into());
        }
        println!("collider strip: bodies at {resting:?}");
    }
    if source == "--gameplay-fixture" || source == "--logic-fixture" {
        let id = *game
            .project
            .settings
            .game_variables
            .keys()
            .next()
            .expect("fixture counter");
        if world.game_variable(id) != Some(180.) {
            return Err("The gameplay fixture did not register all 180 hits".into());
        }
        if source == "--logic-fixture" {
            use mir_engine::game_state::{Address, Value};
            let (&table, schema) = game.project.settings.state_tables.iter().next().unwrap();
            let address = Address {
                table,
                row: *schema.initial_rows.first().unwrap(),
                field: schema.fields[0].id,
            };
            if world.game_state(address) != Some(Value::Number(180.)) {
                return Err("The graph did not write all 180 hits to the record".into());
            }
        }
        println!("gameplay: 180 spawn/sensor/despawn cycles");
    }
    if source == "--user-events-fixture" || source == "--exposure-events-fixture" {
        let id = *game
            .project
            .settings
            .game_variables
            .keys()
            .next()
            .expect("fixture counter");
        let listener = uuid::Uuid::from_u128(0x33 | 0x44 << 64);
        let position = world.entity_position_2d(listener);
        if world.game_variable(id) != Some(719.)
            || position != Some([4312., 0.])
            || !world.diagnostics.is_empty()
        {
            return Err(format!(
                "The user event fixture did not deliver every event: {:?}, {position:?}, {:?}",
                world.game_variable(id),
                world.diagnostics
            )
            .into());
        }
        println!("user events: 2,874 script, rule and graph events read; 719 rule deliveries");
    }
    if source == "--script-v2-fixture" || source == "--script-v2-traps-fixture" {
        let variable = |n: u128| world.game_variable(uuid::Uuid::from_u128(n)).unwrap_or(0.);
        let (events, collisions, sensors, starts) = (
            variable(0x91),
            variable(0x92),
            variable(0x93),
            variable(0x94),
        );
        let traps = world.diagnostics.len();
        let expected_traps = if source == "--script-v2-traps-fixture" {
            // One failure every seventh tick, reported up to 100 times per script.
            (720 / 7).min(mir_engine::MAX_CONSECUTIVE_TRAPS as usize)
        } else {
            0
        };
        if events != 719.
            || collisions < 2.
            || sensors < 2.
            || starts != 1.
            || traps != expected_traps
        {
            return Err(format!(
                "The script v2 fixture missed callbacks: {events} events, {collisions} collisions, {sensors} sensor overlaps, {starts} starts, {traps} diagnostics: {:?}",
                world.diagnostics.first()
            )
            .into());
        }
        println!(
            "script v2: {events} on_event, {collisions} on_collision, {sensors} on_sensor, {starts} on_start, {traps} trap diagnostics"
        );
    }
    if trail_tags.is_some() {
        let [spawned, despawned, rejected] = spawn_events;
        // This replay makes 120 requests in 720 ticks. A missed callback or
        // incorrect reuse of a full slot must fail even when allocations are zero.
        if ticks.count != 720
            || spawn_events != [90, 87, 30]
            || reused_slots != 87
            || verified_templates != spawned * 2
            || detached_components != spawned * 2
            || !world.diagnostics.is_empty()
        {
            return Err(format!(
                "The prefab spawn fixture did not cycle its slots: {} ticks, {spawned} spawned, {verified_templates} verified, {detached_components} detached, {despawned} despawned, {rejected} refused, {reused_slots} reused, diagnostics {:?}",
                ticks.count,
                world.diagnostics.first(),
            )
            .into());
        }
        println!("prefab spawns: {spawned} spawned, {detached_components} detached, {despawned} despawned, {rejected} refused, {reused_slots} reused");
    }
    if source == "--prefab-cascade-fixture" {
        let [spawned, despawned, rejected] = spawn_events;
        if spawned < 150
            || despawned + 8 < spawned
            || tag_moves[1] < 10
            || !world.diagnostics.is_empty()
        {
            return Err(format!(
                "The prefab cascade fixture did not cycle its slots: {spawned} spawned, {despawned} despawned, {rejected} refused, tag moves {tag_moves:?}, diagnostics {:?}",
                world.diagnostics.first()
            )
            .into());
        }
        let [joined, detached] = tag_moves;
        println!(
            "prefab cascade: {spawned} spawned, {despawned} despawned, {rejected} refused, tag joined a bullet {joined} times and was detached {detached} times"
        );
    }
    if source == "--prefab-scripts-fixture" {
        let [spawned, despawned, rejected] = spawn_events;
        let variable = |n: u128| world.game_variable(uuid::Uuid::from_u128(n)).unwrap_or(-1.);
        let (starts, stops, dirty, events, collisions) = (
            variable(0xa1),
            variable(0xa2),
            variable(0xa3),
            variable(0xa4),
            variable(0xa5),
        );
        if spawned < 50
            || starts != spawned as f64
            || stops != despawned as f64
            || dirty != 0.
            || events + 1. < spawned as f64
            || collisions < 2.
            || rejected == 0
            || !world.diagnostics.is_empty()
        {
            return Err(format!(
                "The prefab script fixture missed callbacks: {spawned} spawned, {despawned} despawned, {rejected} refused, {starts} on_start, {stops} on_stop, {dirty} dirty starts, {events} on_event, {collisions} on_collision, diagnostics {:?}",
                world.diagnostics.first()
            )
            .into());
        }
        println!(
            "prefab scripts: {spawned} spawned, {despawned} despawned, {rejected} refused; {starts} on_start, {stops} on_stop, {events} on_event, {collisions} on_collision, {dirty} starts saw stale state"
        );
    }
    if source == "--time-fixture" {
        let variable = |n: u128| world.game_variable(uuid::Uuid::from_u128(n)).unwrap_or(-1.);
        let (pulses, beats) = (variable(0xb1), variable(0xb2));
        let snapshot = world.snapshot();
        let entity = |n: u128| {
            snapshot
                .entities
                .iter()
                .find(|e| e.id == uuid::Uuid::from_u128(n))
                .expect("fixture entity")
        };
        let mover = entity(0x7e1);
        let level = mover.components["Gauge"]["level"].as_f64();
        let light = entity(0x7e2).light.as_ref().map(|light| light.color[3]);
        for i in 0..16 {
            if entity(0x800 + i).transform.position[0] != i as f32 + 1. {
                return Err(format!("Simultaneous tween {i} did not finish").into());
            }
        }
        if pulses < 10.
            || beats < 300.
            || mover.transform.position[0] != 0.
            || level != Some(3.)
            || light != Some(0.25)
            || world.time_scale() != 1.
            || !world.diagnostics.is_empty()
        {
            return Err(format!(
                "The time fixture did not reach its end state: {pulses} pulses, {beats} beats, mover at {:?}, level {level:?}, light {light:?}, scale {}, diagnostics {:?}",
                mover.transform.position,
                world.time_scale(),
                world.diagnostics.first()
            )
            .into());
        }
        println!(
            "time: scale cycled 1, 0, 0.5, 4; {pulses} pulse and {beats} beat deliveries; tweens ended on their targets"
        );
    }
    if source == "--persist-fixture" {
        let variable = |n: u128| world.game_variable(uuid::Uuid::from_u128(n)).unwrap_or(-1.);
        let (updates, starts, crossings) = (variable(0xd1), variable(0xd2), variable(0xd3));
        let hero = uuid::Uuid::from_u128(0x4e40);
        let hp = world
            .snapshot()
            .entities
            .iter()
            .find(|e| e.id == hero)
            .and_then(|e| e.components["Stats"]["hp"].as_f64());
        if updates < 700.
            || starts != 1.
            || crossings < 5.
            || transitions.count < 5
            || hp != Some(5.)
            || !world.diagnostics.is_empty()
        {
            return Err(format!(
                "The persistent entity fixture lost its hero: {updates} updates, {starts} starts, {crossings} crossings, {} transitions, hp {hp:?}, diagnostics {:?}",
                transitions.count,
                world.diagnostics.first()
            )
            .into());
        }
        println!(
            "persistent entity: {crossings} crossings, {updates} hero updates, {starts} on_start"
        );
    }
    if source == "--persist-components-fixture" {
        let variable = |n: u128| world.game_variable(uuid::Uuid::from_u128(n)).unwrap_or(-1.);
        let (attaches, detaches, crossings) = (variable(0xe1), variable(0xe2), variable(0xe3));
        let hero = uuid::Uuid::from_u128(0x4e41);
        let snapshot = world.snapshot();
        let components = snapshot
            .entities
            .iter()
            .find(|e| e.id == hero)
            .map(|e| &e.components);
        let field = |name: &str, key: &str| {
            components
                .and_then(|c| c.get(name))
                .and_then(|c| c[key].as_f64())
        };
        let (hp, power) = (field("Stats", "hp"), field("Buff", "power"));
        let arrivals = variable(0xe4);
        let buff = components.and_then(|c| c.get("Buff"));
        // The last attach, at tick 630 of the second cycle, set power 9 + 1.
        let retained = buff.is_some_and(|fields| {
            fields["label"] == "charged:0123456789ABCDEF0123456789ABCDEF"
                && fields["offset"] == serde_json::json!([10.0, -10.0])
                && fields["trail"] == serde_json::json!([10.0, 0.0, 0.0, 0.0])
        });
        if !retained
            || arrivals != 4.
            || attaches != 4.
            || detaches != 2.
            || crossings != 6.
            || transitions.count != 6
            || hp != Some(5.)
            || power != Some(10.)
            || !world.diagnostics.is_empty()
        {
            return Err(format!(
                "The persistent composition fixture lost its buff: {attaches} attaches, {detaches} detaches, {crossings} crossings, {arrivals} checked arrivals, {} transitions, hp {hp:?}, buff {buff:?}, diagnostics {:?}",
                transitions.count,
                world.diagnostics.first()
            )
            .into());
        }
        println!(
            "persistent composition: {crossings} crossings, {attaches} attaches, {detaches} detaches, {arrivals} checked arrivals, power {power:?}"
        );
    }
    if source == "--additive-fixture" {
        let variable = |n: u128| world.game_variable(uuid::Uuid::from_u128(n)).unwrap_or(-1.);
        let (starts, stops, paused) = (variable(0xc1), variable(0xc2), variable(0xc3));
        if starts < 20.
            || stops + 2. < starts
            || paused != 60.
            || transitions.count != 0
            || !world.diagnostics.is_empty()
        {
            return Err(format!(
                "The additive scene fixture did not cycle its overlay: {starts} on_start, {stops} on_stop, {paused} paused ticks, {} transitions, diagnostics {:?}",
                transitions.count,
                world.diagnostics.first()
            )
            .into());
        }
        println!("additive scenes: {starts} on_start, {stops} on_stop, {paused} paused ticks");
    }
    let restarts = changes.iter().filter(|change| change.restart).count();
    if source == "--scene-flow-fixture" {
        let variable = |n: u128| world.game_variable(uuid::Uuid::from_u128(n)).unwrap_or(-1.);
        let (visits, props, updates, overlays, systems) = (
            variable(0xf1),
            variable(0xf2),
            variable(0xf3),
            variable(0xf4),
            variable(0xf5),
        );
        if visits < 5.
            || props != visits
            || overlays != visits
            || updates < 100.
            || systems < visits
            || changes.len() < 15
            || !world.diagnostics.is_empty()
        {
            return Err(format!(
                "The scene flow fixture did not cycle its scenes: {visits} visits to A, {props} prop starts, {overlays} overlay starts, {updates} system updates, {systems} system starts, {} changes, diagnostics {:?}",
                changes.len(),
                world.diagnostics.first()
            )
            .into());
        }
        println!(
            "scene flow: {} changes, {visits} visits to A, {overlays} overlay starts, {updates} system updates, {systems} system starts",
            changes.len()
        );
    }
    if source == "--room-restart-fixture" {
        if restarts != 3 || !world.diagnostics.is_empty() {
            return Err(format!(
                "The room restart fixture restarted {restarts} times, diagnostics {:?}",
                world.diagnostics.first()
            )
            .into());
        }
        println!("room restarts: {restarts}");
    }
    if source == "--rapier-restart-fixture" {
        let entered = |name: &str, restart: bool| {
            changes
                .iter()
                .filter(|change| change.scene == name && change.restart == restart)
                .count()
        };
        let (restarted, left, returned) = (
            entered("Pressure Plate Room", true),
            entered("B", false),
            entered("Pressure Plate Room", false),
        );
        let reusable = world.prepared_worlds().all(Runtime::reusable);
        if (restarted, left, returned) != (3, 2, 2) || !reusable || !world.diagnostics.is_empty() {
            return Err(format!(
                "The Rapier restart fixture made {restarted} restarts, {left} exits and {returned} returns, every world reusable {reusable}, diagnostics {:?}",
                world.diagnostics.first()
            )
            .into());
        }
        println!("rapier restarts: {restarted} restarts, {left} exits to B, {returned} returns");
    }
    if source == "--persist-restart-fixture" {
        let variable = |n: u128| world.game_variable(uuid::Uuid::from_u128(n)).unwrap_or(-1.);
        let (updates, starts) = (variable(0xd1), variable(0xd2));
        let hero = world
            .snapshot()
            .entities
            .iter()
            .any(|e| e.id == uuid::Uuid::from_u128(0x4e41));
        if restarts != 3
            || starts != 1.
            || !hero
            || updates < (ticks.count - 1) as f64
            || !world.diagnostics.is_empty()
        {
            return Err(format!(
                "The persistent restart fixture lost its hero: {restarts} restarts, {updates} updates, {starts} on_start, hero present {hero}, diagnostics {:?}",
                world.diagnostics.first()
            )
            .into());
        }
        println!(
            "persistent restart: {restarts} restarts, {updates} hero updates, {starts} on_start"
        );
    }
    if let Some(farthest) = island_farthest {
        let first = first_stop_tick.ok_or("No wall contacts in the large island fixture")?;
        if ticks.count != 600 || first <= 1 || !(39.5..40.).contains(&farthest) || !world.diagnostics.is_empty() {
            return Err(format!("Large island did not reach the stop: max tail x={farthest}, {:?}", world.diagnostics).into());
        }
        println!("Large island: 128 dynamic bodies, maximum tail x={farthest:.3}, first wall contact at tick {first}");
    }
    if let Some(contacts) = island_floor_contacts {
        let first = first_floor_tick.ok_or("No floor contacts in the large island fixture")?;
        if ticks.count != 600 || first <= 1 || contacts.len() != 128 || !world.diagnostics.is_empty() {
            return Err(format!(
                "Large island floor contact coverage: {} of 128 bodies in {} ticks, first at {first}, diagnostics {:?}",
                contacts.len(), ticks.count, world.diagnostics
            ).into());
        }
        println!("Large island: all 128 dynamic bodies contacted the floor, first at tick {first}");
    }
    if require_zero_transitions {
        if changes.is_empty() {
            return Err("The replay did not change scenes".into());
        }
        if let Some(change) = changes
            .iter()
            .find(|change| change.calls != 0 || change.frame_calls != 0)
        {
            return Err(format!(
                "Expected zero scene change allocations: {} requests across {} changes and {} requests in their first frames; first at replay tick {} ({} into {}: {} tick requests, {} frame requests)",
                transitions.calls,
                changes.len(),
                changes.iter().map(|change| change.frame_calls).sum::<usize>(),
                change.tick,
                if change.restart { "restart" } else { "enter" },
                change.scene,
                change.calls,
                change.frame_calls
            )
            .into());
        }
    }
    if require_zero_display {
        if owned.count == 0 || owned.calls != 0 {
            return Err(format!(
                "Expected zero owned presentation allocations: {} requests across {} frames",
                owned.calls, owned.count
            ).into());
        }
        if warm.count == 0 {
            return Err("The replay did not measure any reused display frames".into());
        }
        if let Some((tick, calls)) = first_allocating_frame {
            return Err(format!(
                "Expected zero display frame allocations: {} requests across {} reused frames; first after replay tick {tick} ({calls} requests)",
                warm.calls, warm.count
            )
            .into());
        }
    }
    if require_zero_simulation {
        if ticks.count == 0 {
            return Err("The replay did not measure any non-transition simulation ticks".into());
        }
        if let Some((tick, calls)) = first_allocating_tick {
            return Err(format!(
                "Expected zero simulation allocations: {} requests across {} measured ticks; first at replay tick {tick} ({calls} requests)",
                ticks.calls, ticks.count
            )
            .into());
        }
    }
    #[cfg(feature = "render")]
    if require_zero_render {
        #[cfg(all(feature = "render-allocation-audit", not(target_arch = "wasm32")))]
        if require_zero_postload && (gpu_postload_requests != 0 || early_render.calls != 0) {
            return Err(format!(
                "After deployment preparation: {gpu_postload_requests} GPU resource requests, {} warmup render allocations",
                early_render.calls
            )
            .into());
        }
        if submission.count == 0 {
            return Err("The replay did not measure any render frames after warmup".into());
        }
        if submission.calls != 0 || completion.calls != 0 {
            return Err(format!(
                "Expected zero render allocations across {} frames: {} recording and submission requests ({} B), {} fence wait requests ({} B)",
                submission.count, submission.calls, submission.bytes, completion.calls, completion.bytes,
            )
            .into());
        }
    }
    Ok(())
}
