//! Allocation counts inside individual wgpu calls on the rendering thread.
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Clone, Copy)]
pub(super) enum Operation {
    Acquire,
    CreateEncoder,
    Finish,
    Submit,
    Present,
}
const NAMES: [&str; 5] = ["acquire", "create_encoder", "finish", "submit", "present"];

#[derive(Default)]
struct Totals {
    samples: AtomicUsize,
    calls: AtomicUsize,
    bytes: AtomicUsize,
}

/// Allocation audit of individual wgpu calls (acquire, encoder creation, finish, submit,
/// present), plus surface recoveries and GPU resource requests since it was enabled.
/// Call allocations and surface recoveries are recorded only after [`Probe::enable`].
#[derive(Default)]
pub struct Probe {
    counter: Option<fn() -> Option<(usize, usize)>>,
    totals: [Totals; NAMES.len()],
    outdated: AtomicUsize,
    lost: AtomicUsize,
    first_recovery: AtomicUsize,
    #[cfg(not(target_arch = "wasm32"))]
    initial_gpu: [usize; wgpu::hal::resource_audit::NAMES.len()],
}

impl Probe {
    /// Starts measuring with `counter`, which returns cumulative allocation `(calls, bytes)`
    /// or `None` when unavailable, and snapshots the GPU resource request counts as the
    /// baseline.
    pub fn enable(&mut self, counter: fn() -> Option<(usize, usize)>) {
        self.counter = Some(counter);
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.initial_gpu = wgpu::hal::resource_audit::snapshot();
        }
    }

    /// Returns `(name, baseline, requests since enable)` for each audited GPU resource kind.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn gpu_requests(&self) -> impl Iterator<Item = (&'static str, usize, usize)> {
        let current = wgpu::hal::resource_audit::snapshot();
        wgpu::hal::resource_audit::NAMES
            .into_iter()
            .zip(self.initial_gpu)
            .zip(current)
            .map(|((name, initial), end)| (name, initial, end - initial))
    }

    pub(super) fn surface_recovery(&self, error: &wgpu::SurfaceError, presented: u64) {
        if self.counter.is_none() {
            return;
        }
        let count = match error {
            wgpu::SurfaceError::Outdated => &self.outdated,
            wgpu::SurfaceError::Lost => &self.lost,
            _ => return,
        };
        count.fetch_add(1, Ordering::Relaxed);
        let _ = self.first_recovery.compare_exchange(
            0,
            (presented as usize).saturating_add(1),
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }

    /// Returns `(outdated, lost, first)`: counts of `Outdated` and `Lost` surface errors since
    /// enable, and the presented frame count when the first one occurred.
    pub fn surface_recoveries(&self) -> (usize, usize, Option<usize>) {
        (
            self.outdated.load(Ordering::Relaxed),
            self.lost.load(Ordering::Relaxed),
            self.first_recovery.load(Ordering::Relaxed).checked_sub(1),
        )
    }

    pub(super) fn measure<T>(&self, op: Operation, run: impl FnOnce() -> T) -> T {
        let Some(counter) = self.counter else {
            return run();
        };
        let Some((calls, bytes)) = counter() else {
            return run();
        };
        let value = run();
        if let Some((end_calls, end_bytes)) = counter() {
            let total = &self.totals[op as usize];
            total.samples.fetch_add(1, Ordering::Relaxed);
            total.calls.fetch_add(end_calls - calls, Ordering::Relaxed);
            total.bytes.fetch_add(end_bytes - bytes, Ordering::Relaxed);
        }
        value
    }

    /// Returns `(operation, samples, allocation calls, allocated bytes)` summed per audited
    /// wgpu operation.
    pub fn totals(&self) -> impl Iterator<Item = (&'static str, usize, usize, usize)> + '_ {
        NAMES.into_iter().zip(&self.totals).map(|(name, total)| {
            (
                name,
                total.samples.load(Ordering::Relaxed),
                total.calls.load(Ordering::Relaxed),
                total.bytes.load(Ordering::Relaxed),
            )
        })
    }
}
