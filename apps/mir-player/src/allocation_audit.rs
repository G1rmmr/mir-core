//! Optional checker for Rust allocator requests in a packaged native player.

#[cfg(all(windows, feature = "allocation-audit"))]
mod stacks;

#[derive(Clone, Copy)]
pub(crate) enum Stage {
    Tick,
    Transition,
    Restart,
    Presentation,
    Render,
    #[cfg(any(feature = "audio", feature = "allocation-audit"))]
    Audio,
    Save,
    Restore,
    #[cfg(feature = "allocation-audit")]
    Other,
}

#[cfg(feature = "allocation-audit")]
mod enabled {
    use super::Stage;
    use std::{
        alloc::{GlobalAlloc, Layout, System},
        cell::Cell,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    const STAGES: [(Stage, &str); 9] = [
        (Stage::Tick, "tick"),
        (Stage::Transition, "transition"),
        (Stage::Restart, "restart"),
        (Stage::Presentation, "presentation"),
        (Stage::Render, "render"),
        (Stage::Audio, "audio"),
        (Stage::Save, "save"),
        (Stage::Restore, "restore"),
        (Stage::Other, "other"),
    ];

    struct Totals {
        samples: AtomicUsize,
        calls: AtomicUsize,
        bytes: AtomicUsize,
    }

    impl Totals {
        const fn new() -> Self {
            Self {
                samples: AtomicUsize::new(0),
                calls: AtomicUsize::new(0),
                bytes: AtomicUsize::new(0),
            }
        }

        fn record(&self, calls: usize, bytes: usize) {
            self.calls.fetch_add(calls, Ordering::Relaxed);
            self.bytes.fetch_add(bytes, Ordering::Relaxed);
        }
    }

    static ACTIVE: AtomicBool = AtomicBool::new(false);
    static RECORDING: AtomicUsize = AtomicUsize::new(0);
    static TOTALS: [Totals; STAGES.len()] = [const { Totals::new() }; STAGES.len()];
    static AUDIO_CUES: AtomicUsize = AtomicUsize::new(0);
    static REQUESTS: AtomicUsize = AtomicUsize::new(0);
    static BYTES: AtomicUsize = AtomicUsize::new(0);
    #[cfg(unix)]
    static TRACES: AtomicUsize = AtomicUsize::new(0);
    #[cfg(unix)]
    static TRACE_ENABLED: AtomicBool = AtomicBool::new(false);

    #[derive(Clone, Copy, Default)]
    struct Sample {
        calls: usize,
        bytes: usize,
    }

    thread_local! {
        static SAMPLE: Cell<Option<Sample>> = const { Cell::new(None) };
        #[cfg(unix)]
        static IN_TRACE: Cell<bool> = const { Cell::new(false) };
    }

    pub(crate) fn thread_sample() -> Option<(usize, usize)> {
        SAMPLE.get().map(|sample| (sample.calls, sample.bytes))
    }

    struct Allocator;

    #[global_allocator]
    static ALLOCATOR: Allocator = Allocator;

    fn record(bytes: usize) {
        if !ACTIVE.load(Ordering::Relaxed) {
            return;
        }
        #[cfg(unix)]
        if TRACE_ENABLED.load(Ordering::Relaxed) {
            if IN_TRACE.try_with(Cell::get).unwrap_or(true) {
                return;
            }
            if TRACES.load(Ordering::Relaxed) < 18 && TRACES.fetch_add(1, Ordering::Relaxed) < 18 {
                let _ = IN_TRACE.try_with(|busy| {
                    busy.set(true);
                    let thread = std::thread::current();
                    let stack = std::backtrace::Backtrace::force_capture();
                    eprintln!("PLAYER_ALLOC bytes={bytes} thread={:?}\n{stack:#?}", thread.name());
                    busy.set(false);
                });
            }
        }
        RECORDING.fetch_add(1, Ordering::SeqCst);
        if ACTIVE.load(Ordering::SeqCst) {
            #[cfg(windows)]
            super::stacks::record(bytes);
            REQUESTS.fetch_add(1, Ordering::Relaxed);
            BYTES.fetch_add(bytes, Ordering::Relaxed);
            let scoped = SAMPLE.try_with(|slot| {
                if let Some(mut sample) = slot.get() {
                    sample.calls += 1;
                    sample.bytes += bytes;
                    slot.set(Some(sample));
                    true
                } else {
                    false
                }
            });
            if !matches!(scoped, Ok(true)) {
                TOTALS[Stage::Other as usize].record(1, bytes);
            }
        }
        RECORDING.fetch_sub(1, Ordering::SeqCst);
    }

    // SAFETY: Counting changes neither layouts nor pointers. All memory operations go to System.
    unsafe impl GlobalAlloc for Allocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            record(layout.size());
            unsafe { System.alloc(layout) }
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            record(layout.size());
            unsafe { System.alloc_zeroed(layout) }
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            record(size);
            unsafe { System.realloc(ptr, layout, size) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) }
        }
    }

    pub(crate) struct Scope {
        stage: Stage,
        previous: Option<Option<Sample>>,
    }

    impl Scope {
        pub(crate) fn enter(stage: Stage) -> Self {
            Self {
                stage,
                previous: ACTIVE
                    .load(Ordering::Relaxed)
                    .then(|| SAMPLE.replace(Some(Sample::default()))),
            }
        }

        pub(crate) fn classify(mut self, stage: Stage) {
            self.stage = stage;
        }
    }

    impl Drop for Scope {
        fn drop(&mut self) {
            if let Some(previous) = self.previous {
                let sample = SAMPLE.replace(previous).expect("active allocation scope");
                let totals = &TOTALS[self.stage as usize];
                totals.samples.fetch_add(1, Ordering::Relaxed);
                totals.record(sample.calls, sample.bytes);
            }
        }
    }

    pub(crate) fn start() {
        #[cfg(unix)]
        TRACE_ENABLED.store(std::env::var_os("MIR_UNIX_ALLOCATION_STACKS").is_some(), Ordering::Relaxed);
        #[cfg(windows)]
        super::stacks::start();
        #[cfg(target_os = "macos")]
        wgpu::hal::resource_audit::metal_heap::start();
        ACTIVE.store(true, Ordering::SeqCst);
    }

    #[cfg(feature = "audio")]
    pub(crate) fn audio_cues(count: usize) {
        if ACTIVE.load(Ordering::Relaxed) {
            AUDIO_CUES.fetch_add(count, Ordering::Relaxed);
        }
    }

    pub(crate) fn totals() -> (usize, usize) {
        (
            REQUESTS.load(Ordering::Relaxed),
            BYTES.load(Ordering::Relaxed),
        )
    }

    pub(crate) fn finish() -> Result<(), &'static str> {
        if !ACTIVE.swap(false, Ordering::SeqCst) {
            return Err("Allocation verification did not reach the end of initial loading");
        }
        while RECORDING.load(Ordering::SeqCst) != 0 {
            std::hint::spin_loop();
        }
        #[cfg(windows)]
        super::stacks::report();
        #[cfg(target_os = "macos")]
        wgpu::hal::resource_audit::metal_heap::finish();
        let calls = REQUESTS.load(Ordering::Relaxed);
        let bytes = BYTES.load(Ordering::Relaxed);
        println!("MIR allocation audit total calls={calls} bytes={bytes}");
        for (stage, name) in STAGES {
            let totals = &TOTALS[stage as usize];
            println!(
                "MIR allocation audit {name} samples={} calls={} bytes={}",
                totals.samples.load(Ordering::Relaxed),
                totals.calls.load(Ordering::Relaxed),
                totals.bytes.load(Ordering::Relaxed),
            );
        }
        println!(
            "MIR allocation audit audio_cues={}",
            AUDIO_CUES.load(Ordering::Relaxed)
        );
        if calls == 0 {
            Ok(())
        } else {
            Err("Post-load Rust allocator requests detected")
        }
    }
}

#[cfg(not(feature = "allocation-audit"))]
mod enabled {
    use super::Stage;

    pub(crate) struct Scope;

    impl Scope {
        pub(crate) fn enter(_: Stage) -> Self {
            Self
        }

        pub(crate) fn classify(self, _: Stage) {}
    }

    pub(crate) fn start() {}

    #[cfg(feature = "audio")]
    pub(crate) fn audio_cues(_: usize) {}

    pub(crate) fn finish() -> Result<(), &'static str> {
        Err("Player template was built without allocation-audit")
    }
}

pub(crate) use enabled::{Scope, finish, start};

/// Keep process-wide recording live until both producer groups are quiescent.
/// A failed join must neither skip the other shutdown nor leave recording armed.
pub(crate) fn finish_after_shutdown(
    render: impl FnOnce() -> Result<(), &'static str>,
    audio: impl FnOnce() -> Result<(), &'static str>,
) -> Result<(), &'static str> {
    let rendered = render();
    let stopped = audio();
    let measured = finish();
    rendered.and(stopped).and(measured)
}

#[cfg(feature = "audio")]
pub(crate) use enabled::audio_cues;

#[cfg(feature = "allocation-audit")]
pub(crate) use enabled::{thread_sample, totals};

#[cfg(all(test, feature = "allocation-audit"))]
mod tests;
