//! The standalone player's final texture copy uses a Metal 4 queue. The
//! surrounding Metal queue commands and its fence retain wgpu's ordering.
use std::{fmt, ptr::NonNull};

use metal::foreign_types::ForeignTypeRef as _;
use objc::{
    class, msg_send,
    runtime::{Object, BOOL, YES},
    sel, sel_impl,
};

use super::SurfaceTexture;

#[derive(Debug)]
pub(super) struct Owned(NonNull<Object>);

impl Owned {
    unsafe fn from_new(ptr: *mut Object) -> Option<Self> {
        NonNull::new(ptr).map(Self)
    }

    unsafe fn retain(ptr: *mut Object) -> Option<Self> {
        if ptr.is_null() {
            return None;
        }
        let ptr = unsafe { msg_send![ptr, retain] };
        unsafe { Self::from_new(ptr) }
    }

    fn ptr(&self) -> *mut Object {
        self.0.as_ptr()
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        let _: () = unsafe { msg_send![self.ptr(), release] };
    }
}

// This wrapper is only used for Metal queues, allocators, command buffers and
// residency sets. The queue's mutex serializes command recording and submission.
unsafe impl Send for Owned {}
unsafe impl Sync for Owned {}

pub(super) fn layer_residency(layer: &metal::MetalLayerRef) -> Option<Owned> {
    let ptr = layer.as_ptr();
    unsafe { Owned::retain(msg_send![ptr, residencySet]) }
}

pub(super) fn texture_residency(
    device: &metal::DeviceRef,
    texture: &metal::TextureRef,
) -> Option<Owned> {
    let device = device.as_ptr();
    unsafe {
        let descriptor = Owned::from_new(msg_send![class!(MTLResidencySetDescriptor), new])?;
        let _: () = msg_send![descriptor.ptr(), setInitialCapacity: 1usize];
        let set = Owned::from_new(msg_send![device,
            newResidencySetWithDescriptor: descriptor.ptr()
            error: std::ptr::null_mut::<*mut Object>()
        ])?;
        let _: () = msg_send![set.ptr(), addAllocation: texture.as_ptr()];
        let _: () = msg_send![set.ptr(), commit];
        Some(set)
    }
}

#[derive(Debug)]
pub(super) struct Copy {
    pub source: metal::Texture,
    pub target: metal::Texture,
    pub size: metal::MTLSize,
    pub residency: std::sync::Arc<Owned>,
}

impl Copy {
    pub fn encode_legacy(&self, raw: &metal::CommandBufferRef) {
        #[cfg(feature = "resource-audit")]
        crate::resource_audit::record(crate::resource_audit::Request::MetalBlit);
        let encoder = super::heap_scope!(LegacyBlit, raw.new_blit_command_encoder());
        self.encode_on_legacy(encoder);
        encoder.end_encoding();
    }

    pub fn encode_on_legacy(&self, encoder: &metal::BlitCommandEncoderRef) {
        let zero = metal::MTLOrigin { x: 0, y: 0, z: 0 };
        encoder.copy_from_texture(
            &self.source,
            0,
            0,
            zero,
            self.size,
            &self.target,
            0,
            0,
            zero,
        );
    }
}

struct Slot {
    command: Owned,
    allocator: Owned,
    in_flight: u64,
}

pub(super) struct Queue {
    raw: Owned,
    // Used in both directions. Each event has exactly one signalling queue.
    source_ready: metal::SharedEvent,
    copy_done: metal::SharedEvent,
    slots: [Slot; 3],
    sequence: u64,
}

impl fmt::Debug for Queue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Metal4Queue").finish_non_exhaustive()
    }
}

impl Queue {
    pub fn new(device: &metal::DeviceRef) -> Option<Self> {
        let raw_device = device.as_ptr();
        unsafe {
            let available: BOOL =
                msg_send![raw_device, respondsToSelector: sel!(newMTL4CommandQueue)];
            if available != YES {
                return None;
            }
            // MTLGPUFamilyMetal4, gated by the macOS 26 queue selector above.
            let supported: BOOL = msg_send![raw_device, supportsFamily: 5002isize];
            if supported != YES {
                return None;
            }
            let raw = Owned::from_new(msg_send![raw_device, newMTL4CommandQueue])?;
            let make_slot = || {
                let command = Owned::from_new(msg_send![raw_device, newCommandBuffer])?;
                let allocator = Owned::from_new(msg_send![raw_device, newCommandAllocator])?;
                #[cfg(feature = "resource-audit")]
                crate::resource_audit::record(crate::resource_audit::Request::Metal4CommandBuffer);
                Some(Slot {
                    command,
                    allocator,
                    in_flight: 0,
                })
            };
            Some(Self {
                raw,
                source_ready: device.new_shared_event(),
                copy_done: device.new_shared_event(),
                slots: [make_slot()?, make_slot()?, make_slot()?],
                sequence: 0,
            })
        }
    }

    /// Reserve a free allocator before adding GPU waits to the legacy command.
    /// If all allocators are busy the caller can record the copy using Metal 3.
    pub fn encode_copy(
        &mut self,
        legacy: &metal::CommandBufferRef,
        copy: &Copy,
        surface: &SurfaceTexture,
    ) -> bool {
        let Some(residency) = &surface.layer_residency else {
            return false;
        };
        let completed = self.copy_done.signaled_value();
        let Some(slot) = self
            .slots
            .iter_mut()
            .find(|slot| slot.in_flight <= completed)
        else {
            return false;
        };
        self.sequence += 1;
        let value = self.sequence;
        let cmd = slot.command.ptr();
        let queue = self.raw.ptr();
        let zero = metal::MTLOrigin { x: 0, y: 0, z: 0 };
        // The classic completion fence also covers the copy. wgpu therefore
        // retains both textures until the Metal 4 command has finished.
        unsafe {
            super::heap_scope!(ModernRecording, {
                let _: () = msg_send![slot.allocator.ptr(), reset];
                let _: () = msg_send![cmd, beginCommandBufferWithAllocator: slot.allocator.ptr()];
            });
            let _: () = msg_send![cmd, useResidencySet: copy.residency.ptr()];
            let _: () = msg_send![cmd, useResidencySet: residency.ptr()];
            let encoder: *mut Object =
                super::heap_scope!(ModernCopyEncoder, msg_send![cmd, computeCommandEncoder]);
            if encoder.is_null() {
                let _: () = msg_send![cmd, endCommandBuffer];
                return false;
            }
            super::heap_scope!(ModernCopy, {
                let _: () = msg_send![encoder,
                    copyFromTexture: copy.source.as_ptr() sourceSlice: 0usize sourceLevel: 0usize
                    sourceOrigin: zero sourceSize: copy.size toTexture: copy.target.as_ptr()
                    destinationSlice: 0usize destinationLevel: 0usize destinationOrigin: zero
                ];
            });
            let _: () = msg_send![encoder, endEncoding];
            let _: () = msg_send![cmd, endCommandBuffer];

            legacy.encode_signal_event(&self.source_ready, value);
            legacy.encode_wait_for_event(&self.copy_done, value);
            super::heap_scope!(ModernSubmit, {
                let _: () = msg_send![queue, waitForEvent: self.source_ready.as_ptr() value: value];
                let _: () = msg_send![queue, waitForDrawable: surface.drawable.as_ptr()];
                let _: () = msg_send![queue, commit: &cmd as *const *mut Object count: 1usize];
                let _: () = msg_send![queue, signalEvent: self.copy_done.as_ptr() value: value];
            });
        }
        slot.in_flight = value;
        #[cfg(feature = "resource-audit")]
        {
            crate::resource_audit::record(crate::resource_audit::Request::Metal4CopyEncoder);
            crate::resource_audit::record_activity(crate::resource_audit::Activity::Metal4Copy);
        }
        true
    }

    pub fn present(&self, surface: &SurfaceTexture) -> bool {
        let frame_ready = surface.frame_ready.lock();
        let Some((event, value)) = frame_ready.as_ref() else {
            return false;
        };
        if surface.present_with_transaction {
            return false;
        }
        let queue = self.raw.ptr();
        super::heap_scope!(ModernPresent, {
            unsafe {
                let _: () = msg_send![queue, waitForEvent: event.as_ptr() value: *value];
                let _: () = msg_send![queue, signalDrawable: surface.drawable.as_ptr()];
            }
            surface.drawable.present();
        });
        #[cfg(feature = "resource-audit")]
        crate::resource_audit::record_activity(crate::resource_audit::Activity::Metal4Present);
        true
    }
}
