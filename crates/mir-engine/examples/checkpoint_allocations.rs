//! Compare first and warmed replay saves against the one-shot encoder.
//! cargo run --release -p mir-engine --example checkpoint_allocations
use mir_engine::{
    Entity, Prefab, Project,
    direction::{Action, Cue, Sequence, Trigger},
    gameplay::Command,
    prefab::MAX_SPAWN_ROWS,
    runtime::{
        Input, Runtime,
        checkpoint::{self, Encoder, Trace},
    },
};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    hint::black_box,
    time::Instant,
};
use uuid::Uuid;

thread_local! {
    static ALLOCS: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
}

struct CountingAllocator;
#[global_allocator]
static HEAP: CountingAllocator = CountingAllocator;

fn record(size: usize) {
    let _ = ALLOCS.try_with(|counts| {
        let (calls, bytes) = counts.get();
        counts.set((calls + 1, bytes + size));
    });
}

// SAFETY: All memory operations are delegated unchanged to System.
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

fn fixture(rows: usize, mode: &str) -> Project {
    let mut project = Project::new("Checkpoint allocation probe".into(), "empty").unwrap();
    project.id = Uuid::from_u128(1);
    project.scene.id = Uuid::from_u128(2);
    project.settings.two_dimensional = true;
    let mut cues = Vec::new();
    // One slot per prefab lets a normal, replayable scene rule leave gaps between slots.
    let width = if rows <= 1 { 1 } else { 16 };
    for slot in 0..rows / width {
        let id = Uuid::from_u128(1000 + slot as u128);
        let root = 10_000 + (slot * width) as u128;
        let entities = (0..width)
            .map(|node| {
                let mut e = Entity::sprite(
                    &format!("Slot {slot} node {node}"),
                    [0.; 3],
                    [1.; 3],
                    [1.; 4],
                );
                e.id = Uuid::from_u128(root + node as u128);
                if node != 0 {
                    e.parent = Some(Uuid::from_u128(root));
                }
                e
            })
            .collect();
        project.prefabs.insert(
            id,
            Prefab {
                id,
                name: format!("Slot {slot}"),
                max_instances: 1,
                entities,
            },
        );
        if mode == "full" || (mode == "alternating" && slot % 2 == 1) {
            cues.push(Cue {
                id: Uuid::from_u128(100_000 + slot as u128),
                tick: 0,
                action: Action::Gameplay {
                    command: Command::SpawnPrefab {
                        prefab: id,
                        anchor: None,
                        offset: [slot as f32, 0.],
                        rotation: 0.,
                        velocity: [0.; 2],
                    },
                },
            });
        }
    }
    if !cues.is_empty() {
        project.scene.sequences.push(Sequence {
            id: Uuid::from_u128(3),
            name: "Activate".into(),
            trigger: Trigger::SceneStarted,
            repeat: false,
            condition: None,
            cues,
            timing_constraints: vec![],
            clock: Default::default(),
        });
    }
    project.validate().unwrap();
    project
}

fn measure<T>(save: impl FnOnce() -> T) -> (T, (usize, usize, u128)) {
    ALLOCS.set((0, 0));
    let start = Instant::now();
    let bytes = black_box(save());
    let nanos = start.elapsed().as_nanos();
    let (calls, size) = ALLOCS.get();
    (bytes, (calls, size, nanos))
}

fn run(rows: usize, mode: &str) {
    let project = fixture(rows, mode);
    let game = checkpoint::game_id(&project).unwrap();
    let mut trace = Trace::default();
    let mut world = Runtime::new(&project).unwrap();
    let initial = Runtime::new(&project).unwrap();
    for _ in 0..3 {
        trace
            .record(checkpoint::Action::Tick(Input::default()))
            .unwrap();
        world.step(1. / 60., Input::default());
    }
    let scene = world.active_scene();
    assert_eq!(scene.entities.len(), rows);
    let live = scene.entities.iter().filter(|e| !e.id.is_nil()).count();
    assert_eq!(
        live,
        match mode {
            "full" => rows,
            "alternating" => rows / 2,
            _ => 0,
        }
    );
    let reference = checkpoint::encode(&game, 1, &trace, &world).unwrap();
    let mut reused = Encoder::new(&project);
    reused.prepare_worlds(&initial);
    assert_eq!(reused.encode(&game, 1, &trace, &world).unwrap(), reference);
    const SAMPLES: usize = 20;
    let mut samples = [[(0, 0, 0); SAMPLES]; 3];
    for i in 0..SAMPLES {
        let (once, stats) = measure(|| checkpoint::encode(&game, 1, &trace, &world).unwrap());
        assert_eq!(once, reference);
        samples[0][i] = stats;
        let mut first = Encoder::new(&project);
        first.prepare_worlds(&initial);
        let (bytes, stats) = measure(|| first.encode(&game, 1, &trace, &world).unwrap());
        assert_eq!(bytes, reference);
        assert_eq!(stats.0, 0, "first prepared save, rows={rows}, mode={mode}");
        samples[1][i] = stats;
        let (bytes, stats) = measure(|| reused.encode(&game, 1, &trace, &world).unwrap());
        assert_eq!(bytes, reference);
        samples[2][i] = stats;
    }
    let (_, _, mut restored) = checkpoint::restore(&project, &game, &reference).unwrap();
    world.step(1. / 60., Input::default());
    restored.step(1. / 60., Input::default());
    assert_eq!(
        checkpoint::state_hash(&world).unwrap(),
        checkpoint::state_hash(&restored).unwrap()
    );
    for (kind, mut values) in ["one-shot", "first", "warm"].into_iter().zip(samples) {
        values.sort_unstable_by_key(|v| v.2);
        let (_, _, p95) = values[(SAMPLES * 95).div_ceil(100) - 1];
        let calls = values.iter().map(|v| v.0).max().unwrap();
        let bytes = values.iter().map(|v| v.1).max().unwrap();
        println!("{rows},{mode},{live},{kind},{calls},{bytes},{p95}");
    }
}

fn main() {
    println!("rows,mode,live,encoder,max_calls,max_bytes,p95_ns");
    for rows in [0, 1, 1024, MAX_SPAWN_ROWS] {
        for mode in ["idle", "alternating", "full"] {
            run(rows, mode);
        }
    }
}
