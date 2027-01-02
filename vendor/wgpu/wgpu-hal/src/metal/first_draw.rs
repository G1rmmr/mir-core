//! A Metal encoder is single-use. Prepare an empty sibling of a validated render
//! pass while building a deployment graph. The first real pass still records all
//! its bindings and draws and follows the normal queue submission path.

use super::{QuerySet, TextureView};
use metal::foreign_types::ForeignType as _;
use parking_lot::Mutex;
use std::{
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    thread::{self, ThreadId},
};

// Keep at least 15/16 of the native queue's capacity available to regular work.
const MAX_PENDING: usize = 128;

#[derive(PartialEq)]
struct PassKey {
    colors: arrayvec::ArrayVec<(usize, u8, [u64; 4]), 2>,
    depth: Option<(usize, u8, u32)>,
}

impl PassKey {
    fn from(desc: &crate::RenderPassDescriptor<QuerySet, TextureView>) -> Option<Self> {
        if desc.multiview.is_some()
            || desc.sample_count != 1
            || desc.color_attachments.len() > 2
            || desc.timestamp_writes.is_some()
            || desc.occlusion_query_set.is_some()
        {
            return None;
        }
        let mut colors = arrayvec::ArrayVec::new();
        for color in desc.color_attachments {
            let color = color.as_ref()?;
            if color.resolve_target.is_some() {
                return None;
            }
            let c = color.clear_value;
            colors.push((
                color.target.view.raw.as_ptr() as usize,
                color.ops.bits(),
                [c.r.to_bits(), c.g.to_bits(), c.b.to_bits(), c.a.to_bits()],
            ));
        }
        let depth = if let Some(d) = &desc.depth_stencil_attachment {
            if d.target.view.aspects != crate::FormatAspects::DEPTH {
                return None;
            }
            Some((
                d.target.view.raw.as_ptr() as usize,
                d.depth_ops.bits(),
                d.clear_value.0.to_bits(),
            ))
        } else {
            None
        };
        Some(Self { colors, depth })
    }
}

type Render = (metal::CommandBuffer, metal::RenderCommandEncoder);
type Blit = (metal::CommandBuffer, metal::BlitCommandEncoder);

struct Batch {
    render: Vec<(PassKey, Render)>,
    upload: Option<Blit>,
    count: Arc<AtomicUsize>,
}

impl Drop for Batch {
    fn drop(&mut self) {
        // Unused command buffers were never enqueued. Close their encoders
        // before releasing the buffers and the retained attachment references.
        for (_, (_, encoder)) in &self.render {
            encoder.end_encoding();
        }
        if let Some((_, encoder)) = &self.upload {
            encoder.end_encoding();
        }
        self.count.fetch_sub(
            self.render.len() + usize::from(self.upload.is_some()),
            Ordering::Relaxed,
        );
    }
}

struct Active {
    preparing: bool,
    owner: ThreadId,
    batch: Batch,
}

/// Device-local first-use reservations. Idle encoders never lock the collection.
#[derive(Default)]
pub struct FirstDrawPool {
    count: Arc<AtomicUsize>,
    enabled: AtomicBool,
    active: Mutex<Option<Active>>,
}

/// Valid only for the queue and attachment views that created this batch.
pub struct FirstDraw {
    pool: Arc<FirstDrawPool>,
    batch: Batch,
}

/// Closes an activation on return, error or unwind.
pub struct DrawScope(Arc<FirstDrawPool>);

impl Drop for DrawScope {
    fn drop(&mut self) {
        let mut slot = self.0.active.lock();
        self.0.enabled.store(false, Ordering::Release);
        let unused = slot.take();
        drop(slot);
        drop(unused);
    }
}

impl super::Device {
    /// Shared with this device's command encoders.
    pub fn first_draw_pool(&self) -> Arc<FirstDrawPool> {
        self.first_draws.clone()
    }
}

impl FirstDrawPool {
    fn start(self: &Arc<Self>, batch: Batch, preparing: bool) -> Option<DrawScope> {
        let mut slot = self.active.lock();
        if slot.is_some() {
            return None;
        }
        *slot = Some(Active {
            owner: thread::current().id(),
            preparing,
            batch,
        });
        self.enabled.store(true, Ordering::Release);
        Some(DrawScope(self.clone()))
    }

    /// Observe ordinary, validated Metal pass descriptors during graph preparation.
    pub fn prepare(self: &Arc<Self>, passes: usize, record: impl FnOnce()) -> Option<FirstDraw> {
        if passes == 0 || self.count.load(Ordering::Relaxed).saturating_add(passes) >= MAX_PENDING {
            return None;
        }
        let scope = self.start(
            Batch {
                render: Vec::new(),
                upload: None,
                count: self.count.clone(),
            },
            true,
        )?;
        record();
        let batch = std::mem::replace(
            &mut self.active.lock().as_mut()?.batch,
            Batch {
                render: Vec::new(),
                upload: None,
                count: self.count.clone(),
            },
        );
        drop(scope);
        if batch.render.len() != passes || batch.upload.is_none() {
            return None;
        }
        Some(FirstDraw {
            pool: self.clone(),
            batch,
        })
    }

    pub(super) fn render(
        &self,
        raw_queue: &Mutex<metal::CommandQueue>,
        desc: &crate::RenderPassDescriptor<QuerySet, TextureView>,
        descriptor: Option<&metal::RenderPassDescriptorRef>,
    ) -> Option<Render> {
        if !self.enabled.load(Ordering::Acquire) {
            return None;
        }
        let key = PassKey::from(desc)?;
        let mut slot = self.active.lock();
        let active = slot
            .as_mut()
            .filter(|a| a.owner == thread::current().id())?;
        let batch = &mut active.batch;
        if !active.preparing && descriptor.is_none() {
            let index = batch.render.iter().position(|(k, _)| *k == key)?;
            self.count.fetch_sub(1, Ordering::Relaxed);
            return Some(batch.render.swap_remove(index).1);
        }
        // The mutex serializes reservations. The ordinary queue retains the
        // attachments even when regular short-lived buffers use unretained refs.
        if !active.preparing {
            return None;
        }
        let descriptor = descriptor?;
        let needed = 1 + usize::from(batch.upload.is_none());
        if self.count.load(Ordering::Relaxed) + needed > MAX_PENDING {
            return None;
        }
        let queue = raw_queue.lock();
        let new_buffer = || {
            #[cfg(feature = "resource-audit")]
            crate::resource_audit::record(crate::resource_audit::Request::MetalEncoding);
            super::heap_scope!(LegacyCommand, queue.new_command_buffer()).to_owned()
        };
        if batch.upload.is_none() {
            let raw = new_buffer();
            #[cfg(feature = "resource-audit")]
            crate::resource_audit::record(crate::resource_audit::Request::MetalBlit);
            let blit = super::heap_scope!(LegacyBlit, raw.new_blit_command_encoder()).to_owned();
            batch.upload = Some((raw, blit));
        }
        let raw = new_buffer();
        #[cfg(feature = "resource-audit")]
        crate::resource_audit::record(crate::resource_audit::Request::MetalRender);
        let render =
            super::heap_scope!(LegacyRender, raw.new_render_command_encoder(descriptor)).to_owned();
        batch.render.push((key, (raw, render)));
        self.count.fetch_add(needed, Ordering::Relaxed);
        None
    }

    pub(super) fn upload(&self) -> Option<Blit> {
        if !self.enabled.load(Ordering::Acquire) {
            return None;
        }
        let mut slot = self.active.lock();
        let active = slot
            .as_mut()
            .filter(|a| !a.preparing && a.owner == thread::current().id())?;
        let upload = active.batch.upload.take()?;
        self.count.fetch_sub(1, Ordering::Relaxed);
        Some(upload)
    }
}

impl FirstDraw {
    /// Use these one-shot encoders only on the calling thread, during this scope.
    pub fn activate(self) -> Option<DrawScope> {
        self.pool.start(self.batch, false)
    }
}
