//! Native Wasmtime audit. The player samples process-wide counters at load and shutdown.
//! Guest allocations within existing pages require an instrumented allocator. Absence of
//! the optional hook is reported as a gap, never inferred from linear memory size.
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

static CALLBACKS: AtomicU64 = AtomicU64::new(0);
static UNHOOKED: AtomicU64 = AtomicU64::new(0);
static HIDDEN: AtomicU64 = AtomicU64::new(0);
static REQUESTS: AtomicU64 = AtomicU64::new(0);
static BYTES: AtomicU64 = AtomicU64::new(0);
static GROWTH: AtomicU64 = AtomicU64::new(0);

/// Counts relative to a quiescent baseline, for the current process.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    /// Entity, system and lifecycle entries, including traps.
    pub callbacks: u64,
    /// Entries without the guest allocator hook.
    pub unhooked_callbacks: u64,
    /// Entries where no linear memory was exported under the expected name.
    pub no_memory_export: u64,
    /// Explicit allocator requests from cooperating guests only.
    pub heap_requests: u64,
    /// Requested bytes, including failed requests.
    pub heap_bytes: u64,
    /// Successful growth in exported linear memory, including state transfers.
    pub growth_bytes: u64,
}

impl Counts {
    /// Read only at a boundary with no callbacks in flight.
    pub fn snapshot() -> Self {
        Self {
            callbacks: CALLBACKS.load(Relaxed),
            unhooked_callbacks: UNHOOKED.load(Relaxed),
            no_memory_export: HIDDEN.load(Relaxed),
            heap_requests: REQUESTS.load(Relaxed),
            heap_bytes: BYTES.load(Relaxed),
            growth_bytes: GROWTH.load(Relaxed),
        }
    }

    /// Measure the interval from this baseline to the current boundary.
    pub fn elapsed(self) -> Self {
        let now = Self::snapshot();
        Self {
            callbacks: now.callbacks - self.callbacks,
            unhooked_callbacks: now.unhooked_callbacks - self.unhooked_callbacks,
            no_memory_export: now.no_memory_export - self.no_memory_export,
            heap_requests: now.heap_requests - self.heap_requests,
            heap_bytes: now.heap_bytes - self.heap_bytes,
            growth_bytes: now.growth_bytes - self.growth_bytes,
        }
    }

    /// Reject both observed allocations and callbacks with incomplete coverage.
    /// A run without any guest callbacks does not require a guest allocator hook.
    pub fn verify(self) -> Result<(), &'static str> {
        if self.heap_requests != 0 || self.growth_bytes != 0 {
            return Err("Post-load Wasm heap request or linear memory growth detected");
        }
        if self.unhooked_callbacks != 0 || self.no_memory_export != 0 {
            return Err("Incomplete Wasm allocation audit: missing heap hook or memory export");
        }
        Ok(())
    }
}

pub(crate) fn heap_request(bytes: u32) {
    REQUESTS.fetch_add(1, Relaxed);
    BYTES.fetch_add(u64::from(bytes), Relaxed);
}

pub(crate) fn growth(bytes: usize) {
    if bytes != 0 {
        GROWTH.fetch_add(bytes as u64, Relaxed);
    }
}

pub(crate) struct Guest {
    hooked: bool,
    initial_size: usize,
}

impl Guest {
    pub(crate) fn new(module: &wasmtime::Module) -> Self {
        Self {
            hooked: module
                .imports()
                .any(|i| i.module() == "mir_audit_v1" && i.name() == "heap_request"),
            initial_size: 0,
        }
    }

    pub(crate) fn begin(&mut self, size: Option<usize>) {
        CALLBACKS.fetch_add(1, Relaxed);
        if !self.hooked {
            UNHOOKED.fetch_add(1, Relaxed);
        }
        if size.is_none() {
            HIDDEN.fetch_add(1, Relaxed);
        }
        self.initial_size = size.unwrap_or_default();
    }

    pub(crate) fn end(&self, size: Option<usize>) {
        if let Some(end) = size {
            growth(end - self.initial_size);
        }
    }
}
