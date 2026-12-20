use rapier2d::prelude::PhysicsWorld;
use std::{
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    sync::{Arc, Condvar, Mutex, OnceLock},
};

pub(super) enum Operation {
    Prepare(super::Preparation),
    Step,
}

type Finished = (Box<PhysicsWorld>, std::thread::Result<()>);

struct Job {
    world: Box<PhysicsWorld>,
    operation: Operation,
    done: Arc<Mailbox<Finished>>,
}

/// A one-item handoff. A blocking std channel allocates its thread context and
/// waiter storage on the first contention, which can happen during a fixed tick.
struct Mailbox<T> {
    item: Mutex<Option<T>>,
    readable: Condvar,
    writable: Condvar,
}

impl<T> Mailbox<T> {
    fn new() -> Self {
        let mailbox = Self {
            item: Mutex::new(None),
            readable: Condvar::new(),
            writable: Condvar::new(),
        };
        // Initialize platforms' lazy synchronization objects during loading.
        drop(mailbox.item.lock().unwrap());
        mailbox.readable.notify_one();
        mailbox.writable.notify_one();
        mailbox
    }

    fn send(&self, value: T) {
        let mut item = self
            .writable
            .wait_while(self.item.lock().unwrap(), |item| item.is_some())
            .unwrap();
        *item = Some(value);
        drop(item);
        self.readable.notify_one();
    }

    fn recv(&self) -> T {
        let mut item = self
            .readable
            .wait_while(self.item.lock().unwrap(), |item| item.is_none())
            .unwrap();
        let value = item.take().expect("mailbox is readable");
        drop(item);
        self.writable.notify_one();
        value
    }
}

struct Runner {
    jobs: Arc<Mailbox<Job>>,
    _pool: rayon::ThreadPool,
}

pub(super) struct Executor {
    runner: &'static Runner,
    finished: Arc<Mailbox<Finished>>,
}

impl Executor {
    pub(super) fn new() -> Option<Self> {
        static RUNNER: OnceLock<Option<Runner>> = OnceLock::new();
        let runner = RUNNER
            .get_or_init(|| {
                // MIR_PHYSICS_THREADS (1 to 4) fixes the pool size for measurements; it is a
                // diagnostic, not a setting, and is read once per process.
                let threads = std::env::var("MIR_PHYSICS_THREADS")
                    .ok()
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .filter(|threads| (1..=4).contains(threads))
                    .unwrap_or_else(|| {
                        std::thread::available_parallelism().map_or(1, |n| n.get().min(4))
                    });
                let warmup = std::env::var("MIR_PHYSICS_WORKER_WARMUP").ok();
                let pool = rayon::ThreadPoolBuilder::new()
                    .num_threads(threads)
                    .thread_name(|index| format!("mir-physics-{index}"))
                    .build()
                    .ok()?;
                // `build` returns before the workers have started. Wait until every
                // worker has run one job, so their thread start (thread locals, deque
                // and epoch registration, first sleep) happens here, while the scene
                // loads, and not during the first ticks. This must come before the
                // job loop below, which keeps one worker for good.
                // Each worker also sizes its EPA buffers, which contacts between
                // overlapping round or polygonal shapes fall back on in the narrow phase.
                // The diagnostic controls separate starting the workers from
                // reserving their EPA workspaces. Unknown values keep both.
                let reserve_epa =
                    cfg!(feature = "zero-alloc") && warmup.as_deref() != Some("broadcast");
                let warmed = if warmup.as_deref() == Some("0") {
                    0
                } else {
                    pool.broadcast(|_| {
                        #[cfg(feature = "zero-alloc")]
                        if reserve_epa {
                            rapier2d::parry::query::epa::reserve_thread_workspace();
                        }
                    })
                    .len()
                };
                // A comparison must detect a missing pool or an old binary which
                // silently ignores the control. Normal launches stay quiet.
                if matches!(warmup.as_deref(), Some("0" | "1" | "broadcast")) {
                    eprintln!(
                        "MIR physics pool threads={} warmed={} epa={}",
                        pool.current_num_threads(),
                        warmed,
                        if reserve_epa { warmed } else { 0 },
                    );
                }
                let jobs = Arc::new(Mailbox::<Job>::new());
                let work = Arc::clone(&jobs);
                // Enter the physics pool once. Rayon can fan out work within the pool
                // without enqueueing a new external install job every fixed tick.
                pool.spawn(move || {
                    loop {
                        let job = work.recv();
                        let mut world = job.world;
                        let result = catch_unwind(AssertUnwindSafe(|| match job.operation {
                            Operation::Prepare(preparation) => {
                                super::prepare_world(&mut world, preparation)
                            }
                            Operation::Step => super::world::one_way::step(&mut world),
                        }));
                        job.done.send((world, result));
                    }
                });
                Some(Runner { jobs, _pool: pool })
            })
            .as_ref()?;
        Some(Self {
            runner,
            finished: Arc::new(Mailbox::new()),
        })
    }

    pub(super) fn run(&mut self, world: &mut Option<Box<PhysicsWorld>>, operation: Operation) {
        self.runner.jobs.send(Job {
            world: world.take().expect("Rapier world is available"),
            operation,
            done: Arc::clone(&self.finished),
        });
        let (finished, result) = self.finished.recv();
        *world = Some(finished);
        if let Err(error) = result {
            resume_unwind(error);
        }
    }
}
