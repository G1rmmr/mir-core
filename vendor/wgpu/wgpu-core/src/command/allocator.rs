use super::{compute_command::ArcComputeCommand, render_command::ArcRenderCommand, BasePass};
use crate::lock::{rank, Mutex};
use crate::track::Tracker;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;

/// A pool of free [`wgpu_hal::CommandEncoder`]s, owned by a `Device`.
///
/// Each encoder in this list is in the "closed" state.
///
/// Since a raw [`CommandEncoder`][ce] is itself a pool for allocating
/// raw [`CommandBuffer`][cb]s, this is a pool of pools.
///
/// [`wgpu_hal::CommandEncoder`]: hal::CommandEncoder
/// [ce]: hal::CommandEncoder
/// [cb]: hal::Api::CommandBuffer
pub(crate) struct CommandAllocator {
    spilled_lists: Mutex<Vec<super::CommandList>>,
    largest_recording: std::sync::atomic::AtomicUsize,
    free_encoders: Mutex<Vec<Box<dyn hal::DynCommandEncoder>>>,
    free_trackers: Arc<Mutex<Vec<Tracker>>>,
    render_pass: Mutex<Option<BasePass<ArcRenderCommand>>>,
    compute_pass: Mutex<Option<BasePass<ArcComputeCommand>>>,
}

impl CommandAllocator {
    pub(crate) fn new() -> Self {
        Self {
            spilled_lists: Mutex::new(rank::COMMAND_ALLOCATOR_FREE_ENCODERS, Vec::new()),
            largest_recording: Default::default(),
            free_encoders: Mutex::new(rank::COMMAND_ALLOCATOR_FREE_ENCODERS, Vec::new()),
            render_pass: Mutex::new(rank::COMMAND_ALLOCATOR_FREE_ENCODERS, None),
            compute_pass: Mutex::new(rank::COMMAND_ALLOCATOR_FREE_ENCODERS, None),
            free_trackers: Arc::new(Mutex::new(
                rank::COMMAND_ALLOCATOR_FREE_ENCODERS,
                Vec::new(),
            )),
        }
    }

    pub(crate) fn reserve_frames(
        &self,
        device: &crate::device::Device,
        queue: &dyn hal::DynQueue,
        frames: usize,
        draws: usize,
    ) -> Result<(), crate::device::DeviceError> {
        // Each queued frame may own both a draw encoder and a pending write encoder.
        let count = frames * 2 + 1;
        let native_lists = self.frame_recordings();
        let mut ready = Vec::with_capacity(count);
        for _ in 0..count {
            let mut encoder = self
                .acquire_encoder(device.raw(), queue)
                .map_err(crate::device::DeviceError::from_hal)?;
            Self::prepare_recording_storage(encoder.as_mut(), native_lists)?;
            ready.push(encoder);
        }
        self.free_encoders.lock().extend(ready);
        if native_lists > super::CommandList::new().inline_size() {
            let mut slots = self.spilled_lists.lock();
            while slots.len() < frames + 1 {
                slots.push(super::CommandList::new());
            }
            for slot in &mut *slots {
                slot.reserve(native_lists);
            }
        }
        let buffers = device.tracker_indices.buffers.size();
        let textures = device.tracker_indices.textures.size();
        {
            let mut pool = self.free_trackers.lock();
            let size = pool.len().max(count);
            pool.resize_with(size, Tracker::new);
            for tracker in &mut *pool {
                tracker.buffers.set_size(buffers);
                tracker.textures.set_size(textures);
                tracker.buffers.reserve_transitions(buffers.min(32));
                tracker.textures.reserve_transitions(textures.min(32));
                // Color, resolve and depth references live until the whole submission retires.
                tracker.views.reserve(native_lists.saturating_mul(3));
                tracker.render_pipelines.reserve(draws + 4);
                tracker.bind_groups.reserve(draws + 8);
                tracker.bundles.reserve(4);
            }
        }
        let mut pass = self.render_pass.lock();
        pass.get_or_insert_with(|| BasePass::new(&None))
            .commands
            .reserve(draws * 3 + 16);
        Ok(())
    }

    #[cfg(windows)]
    pub(crate) fn expect_dx12_passes(&self, passes: usize) {
        // Each render pass may need a transition list and a draw list. The
        // allocator adds its normal submission tail and clamps the final total.
        self.largest_recording.fetch_max(
            passes.min(64) * 2,
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    pub(crate) fn frame_recordings(&self) -> usize {
        // Include the final surface transition and copy in addition to the loaded passes.
        (self
            .largest_recording
            .load(std::sync::atomic::Ordering::Relaxed)
            + 2)
        .clamp(8, 128)
    }

    pub(crate) fn prepare_recording_storage(
        encoder: &mut dyn hal::DynCommandEncoder,
        count: usize,
    ) -> Result<(), crate::device::DeviceError> {
        // A draw encoder can record several native lists before one submission
        // (passes, clears and barriers). None of these empty recordings is submitted.
        let mut recordings = smallvec::SmallVec::<[hal::RecordedCommandBuffer; 8]>::new();
        for _ in 0..count {
            unsafe {
                encoder
                    .begin_encoding(None)
                    .map_err(crate::device::DeviceError::from_hal)?;
                recordings.push(
                    encoder
                        .end_recorded()
                        .map_err(crate::device::DeviceError::from_hal)?,
                );
            }
        }
        unsafe { encoder.reset_recorded(&mut recordings.drain(..)) };
        Ok(())
    }

    pub(crate) fn acquire_render_pass(&self, label: &crate::Label) -> BasePass<ArcRenderCommand> {
        let cached = self.render_pass.lock().take();
        if let Some(mut pass) = cached {
            match label.as_deref() {
                Some(text) => {
                    let name = pass.label.get_or_insert_with(String::new);
                    name.clear();
                    name.push_str(text);
                }
                None => pass.label = None,
            }
            pass
        } else {
            BasePass::new(label)
        }
    }

    pub(crate) fn release_render_pass(&self, mut pass: BasePass<ArcRenderCommand>) {
        pass.commands.clear();
        pass.dynamic_offsets.clear();
        pass.string_data.clear();
        pass.push_constant_data.clear();
        *self.render_pass.lock() = Some(pass);
    }

    pub(crate) fn acquire_compute_pass(&self, label: &crate::Label) -> BasePass<ArcComputeCommand> {
        let cached = self.compute_pass.lock().take();
        if let Some(mut pass) = cached {
            match label.as_deref() {
                Some(text) => {
                    let name = pass.label.get_or_insert_with(String::new);
                    name.clear();
                    name.push_str(text);
                }
                None => pass.label = None,
            }
            pass
        } else {
            BasePass::new(label)
        }
    }

    pub(crate) fn release_compute_pass(&self, mut pass: BasePass<ArcComputeCommand>) {
        pass.commands.clear();
        pass.dynamic_offsets.clear();
        pass.string_data.clear();
        pass.push_constant_data.clear();
        *self.compute_pass.lock() = Some(pass);
    }

    pub(crate) fn command_list(&self) -> super::CommandList {
        self.spilled_lists.lock().pop().unwrap_or_default()
    }

    pub(crate) fn retire_list(&self, list: &mut super::CommandList, used: usize) {
        self.largest_recording
            .fetch_max(used, std::sync::atomic::Ordering::Relaxed);
        if list.spilled() {
            debug_assert!(list.is_empty());
            self.spilled_lists.lock().push(std::mem::take(list));
        }
    }

    pub(crate) fn acquire_tracker(&self) -> CommandTracker {
        let tracker = self.free_trackers.lock().pop().unwrap_or_else(Tracker::new);
        CommandTracker {
            tracker,
            pool: self.free_trackers.clone(),
        }
    }

    /// Return a fresh [`wgpu_hal::CommandEncoder`] in the "closed" state.
    ///
    /// If we have free encoders in the pool, take one of those. Otherwise,
    /// create a new one on `device`.
    ///
    /// [`wgpu_hal::CommandEncoder`]: hal::CommandEncoder
    pub(crate) fn acquire_encoder(
        &self,
        device: &dyn hal::DynDevice,
        queue: &dyn hal::DynQueue,
    ) -> Result<Box<dyn hal::DynCommandEncoder>, hal::DeviceError> {
        let mut free_encoders = self.free_encoders.lock();
        match free_encoders.pop() {
            Some(encoder) => Ok(encoder),
            None => unsafe {
                let hal_desc = hal::CommandEncoderDescriptor { label: None, queue };
                device.create_command_encoder(&hal_desc)
            },
        }
    }

    /// Add `encoder` back to the free pool.
    pub(crate) fn release_encoder(&self, encoder: Box<dyn hal::DynCommandEncoder>) {
        let mut free_encoders = self.free_encoders.lock();
        free_encoders.push(encoder);
    }
}

/// The queue retains this tracker until its submission fence completes.
pub(crate) struct CommandTracker {
    tracker: Tracker,
    pool: Arc<Mutex<Vec<Tracker>>>,
}

impl Deref for CommandTracker {
    type Target = Tracker;
    fn deref(&self) -> &Tracker {
        &self.tracker
    }
}

impl DerefMut for CommandTracker {
    fn deref_mut(&mut self) -> &mut Tracker {
        &mut self.tracker
    }
}

impl Drop for CommandTracker {
    fn drop(&mut self) {
        // Release resource owners outside the pool lock. A cleared tracker cannot
        // keep its device alive when it returns to the device-owned pool.
        self.tracker.clear();
        let empty = std::mem::replace(&mut self.tracker, Tracker::new());
        self.pool.lock().push(empty);
    }
}
