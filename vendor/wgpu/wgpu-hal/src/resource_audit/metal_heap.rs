//! Optional macOS libmalloc instrumentation for a standalone diagnostic process.
//! The callback never allocates. Whole-process totals include worker threads.
//! Named API scopes count the main thread only and may overlap Rust's audit.
use std::{
    ffi::c_int,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
};

type Logger = unsafe extern "C" fn(u32, usize, usize, usize, usize, u32);
extern "C" {
    static mut malloc_logger: Option<Logger>;
    fn pthread_main_np() -> c_int;
    fn malloc(size: usize) -> *mut std::ffi::c_void;
    fn free(ptr: *mut std::ffi::c_void);
}

#[derive(Clone, Copy)]
pub(crate) enum Api {
    Drawable,
    LegacyCommand,
    LegacyPassDescriptor,
    LegacyRender,
    LegacyBlit,
    LegacySubmit,
    LegacyPresent,
    ModernRecording,
    ModernCopyEncoder,
    ModernRenderEncoder,
    ModernCopy,
    ModernSubmit,
    ModernPresent,
}

const API_NAMES: [&str; 13] = [
    "next_drawable",
    "legacy_command_buffer",
    "legacy_pass_descriptor",
    "legacy_render_encoder",
    "legacy_blit_encoder",
    "legacy_submit",
    "legacy_present",
    "metal4_begin_recording",
    "metal4_copy_encoder",
    "metal4_render_encoder",
    "metal4_copy",
    "metal4_submit",
    "metal4_present",
];
static ACTIVE: AtomicBool = AtomicBool::new(false);
static INSTALLED: AtomicBool = AtomicBool::new(false);
static CURRENT: AtomicUsize = AtomicUsize::new(0);
static CALLS: AtomicUsize = AtomicUsize::new(0);
static BYTES: AtomicUsize = AtomicUsize::new(0);
static SCOPES: [Scope; API_NAMES.len()] = [const { Scope::new() }; API_NAMES.len()];

struct Scope {
    invocations: AtomicUsize,
    allocating: AtomicUsize,
    calls: AtomicUsize,
    bytes: AtomicUsize,
}
impl Scope {
    const fn new() -> Self {
        Self {
            invocations: AtomicUsize::new(0),
            allocating: AtomicUsize::new(0),
            calls: AtomicUsize::new(0),
            bytes: AtomicUsize::new(0),
        }
    }
}

unsafe extern "C" fn observe(kind: u32, _: usize, a: usize, b: usize, _: usize, _: u32) {
    if kind & 2 == 0 || !ACTIVE.load(Relaxed) {
        return;
    }
    let size = if kind & 4 == 0 { a } else { b };
    CALLS.fetch_add(1, Relaxed);
    BYTES.fetch_add(size, Relaxed);
    if unsafe { pthread_main_np() } != 0 {
        if let Some(scope) = CURRENT
            .load(Relaxed)
            .checked_sub(1)
            .and_then(|i| SCOPES.get(i))
        {
            scope.calls.fetch_add(1, Relaxed);
            scope.bytes.fetch_add(size, Relaxed);
        }
    }
}

/// Install before the audited player enters its event loop.
///
/// # Safety
/// Only call in the diagnostic executable, before other threads can install a
/// malloc logger. The process-wide logger is reserved for this audit.
pub unsafe fn install() -> bool {
    let prior = unsafe { malloc_logger };
    if prior.is_some() {
        return false;
    }
    unsafe { malloc_logger = Some(observe) };
    ACTIVE.store(true, Relaxed);
    let ptr = unsafe { malloc(std::hint::black_box(305)) };
    std::hint::black_box(ptr);
    unsafe { free(ptr) };
    ACTIVE.store(false, Relaxed);
    let valid = CALLS.swap(0, Relaxed) == 1 && BYTES.swap(0, Relaxed) == 305;
    INSTALLED.store(valid, Relaxed);
    if !valid {
        unsafe { malloc_logger = None };
    }
    valid
}

pub fn start() {
    ACTIVE.store(INSTALLED.load(Relaxed), Relaxed);
}

pub fn totals() -> Option<(usize, usize)> {
    INSTALLED
        .load(Relaxed)
        .then(|| (CALLS.load(Relaxed), BYTES.load(Relaxed)))
}

pub fn finish() {
    ACTIVE.store(false, Relaxed);
    if let Some((calls, bytes)) = totals() {
        println!("MIR native heap total calls={calls} bytes={bytes}");
        for (name, scope) in API_NAMES.iter().zip(&SCOPES) {
            println!(
                "MIR native heap {name} invocations={} allocating={} calls={} bytes={}",
                scope.invocations.load(Relaxed),
                scope.allocating.load(Relaxed),
                scope.calls.load(Relaxed),
                scope.bytes.load(Relaxed)
            );
        }
    }
}

pub(crate) fn measure<T>(api: Api, operation: impl FnOnce() -> T) -> T {
    if !ACTIVE.load(Relaxed) || unsafe { pthread_main_np() } == 0 {
        return operation();
    }
    struct Guard {
        prior: usize,
        baseline: usize,
        scope: &'static Scope,
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            CURRENT.store(self.prior, Relaxed);
            self.scope.invocations.fetch_add(1, Relaxed);
            if self.scope.calls.load(Relaxed) > self.baseline {
                self.scope.allocating.fetch_add(1, Relaxed);
            }
        }
    }
    let scope = &SCOPES[api as usize];
    let _guard = Guard {
        prior: CURRENT.swap(api as usize + 1, Relaxed),
        baseline: scope.calls.load(Relaxed),
        scope,
    };
    operation()
}
