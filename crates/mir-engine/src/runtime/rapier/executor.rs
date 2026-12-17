use rapier2d::prelude::PhysicsWorld;
use std::{
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    sync::{
        Mutex, OnceLock,
        mpsc::{Receiver, SyncSender, sync_channel},
    },
};

pub(super) enum Operation {
    Prepare(super::Preparation),
    Step,
}

type Finished = (Box<PhysicsWorld>, std::thread::Result<()>);

struct Job {
    world: Box<PhysicsWorld>,
    operation: Operation,
    done: SyncSender<Finished>,
}

struct Runner {
    jobs: SyncSender<Job>,
    _pool: rayon::ThreadPool,
}

pub(super) struct Executor {
    runner: &'static Runner,
    done: SyncSender<Finished>,
    finished: Mutex<Receiver<Finished>>,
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
                pool.broadcast(|_| {
                    #[cfg(feature = "zero-alloc")]
                    rapier2d::parry::query::epa::reserve_thread_workspace();
                });
                let (jobs, work) = sync_channel::<Job>(1);
                // Enter the physics pool once. Rayon can fan out work within the pool
                // without enqueueing a new external install job every fixed tick.
                pool.spawn(move || {
                    while let Ok(job) = work.recv() {
                        let mut world = job.world;
                        let result = catch_unwind(AssertUnwindSafe(|| match job.operation {
                            Operation::Prepare(preparation) => {
                                super::prepare_world(&mut world, preparation)
                            }
                            Operation::Step => super::world::one_way::step(&mut world),
                        }));
                        let _ = job.done.send((world, result));
                    }
                });
                Some(Runner { jobs, _pool: pool })
            })
            .as_ref()?;
        let (done, finished) = sync_channel(1);
        Some(Self {
            runner,
            done,
            finished: Mutex::new(finished),
        })
    }

    pub(super) fn run(&mut self, world: &mut Option<Box<PhysicsWorld>>, operation: Operation) {
        self.runner
            .jobs
            .send(Job {
                world: world.take().expect("Rapier world is available"),
                operation,
                done: self.done.clone(),
            })
            .unwrap_or_else(|_| panic!("MIR physics worker stopped accepting jobs"));
        let (finished, result) = self
            .finished
            .get_mut()
            .expect("MIR physics reply channel is available")
            .recv()
            .expect("MIR physics worker stopped");
        *world = Some(finished);
        if let Err(error) = result {
            resume_unwind(error);
        }
    }
}
