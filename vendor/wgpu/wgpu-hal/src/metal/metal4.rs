//! Metal 4 presentation for the standalone player. Copies, solid render passes
//! and direct drawable uploads share the same queue and wgpu fence ordering.
use std::{
    fmt,
    ptr::NonNull,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
};

use metal::foreign_types::ForeignTypeRef as _;
use objc::{
    class, msg_send,
    runtime::{Object, BOOL, YES},
    sel, sel_impl,
};

use super::SurfaceTexture;

mod pixels;

pub(super) const COPY_SLOTS: usize = 3;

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

// This wrapper is used for Metal queues, allocators, command buffers, residency
// sets and commit options. The queue mutex serializes recording and submission.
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

#[derive(Clone, Debug)]
pub(super) struct Copy {
    pub source: metal::Texture,
    pub target: metal::Texture,
    pub size: metal::MTLSize,
    pub residency: std::sync::Arc<Owned>,
    pub retain_references: bool,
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

#[derive(Debug, Default)]
struct FeedbackState {
    submitted: AtomicU64,
    finished: AtomicU64,
    failed: AtomicBool,
}

impl FeedbackState {
    fn finish(&self, failed: bool) {
        if failed {
            self.failed.store(true, Ordering::Relaxed);
        }
        self.finished
            .store(self.submitted.load(Ordering::Acquire), Ordering::Release);
    }

    fn poll(&self, value: u64) -> Result<bool, crate::DeviceError> {
        if self.finished.load(Ordering::Acquire) < value {
            return Ok(false);
        }
        if self.failed.load(Ordering::Relaxed) {
            return Err(crate::DeviceError::Lost);
        }
        Ok(true)
    }
}

#[cfg(test)]
mod feedback_tests {
    use super::{FeedbackState, Ordering};

    #[test]
    fn a_reused_slot_retires_only_its_notified_submissions() {
        let state = FeedbackState::default();
        state.submitted.store(1, Ordering::Release);
        assert!(matches!(state.poll(1), Ok(false)));
        state.finish(false);
        assert!(matches!(state.poll(1), Ok(true)));

        state.submitted.store(2, Ordering::Release);
        assert!(matches!(state.poll(1), Ok(true)));
        assert!(matches!(state.poll(2), Ok(false)));
        state.finish(false);
        assert!(matches!(state.poll(2), Ok(true)));
    }

    #[test]
    fn a_failed_notification_reports_device_loss() {
        let state = FeedbackState::default();
        state.submitted.store(1, Ordering::Release);
        state.finish(true);
        assert!(matches!(state.poll(1), Err(crate::DeviceError::Lost)));
    }
}

#[derive(Debug)]
pub(super) struct Feedback {
    state: Arc<FeedbackState>,
    value: u64,
}

impl Feedback {
    pub fn poll(&self) -> Result<bool, crate::DeviceError> {
        self.state.poll(self.value)
    }
}

// The heap block captures only an Arc of atomics. Metal copies it for its
// feedback queue, and the submission mutex serializes registration.
struct FeedbackHandler(block::RcBlock<(*mut Object,), ()>);
unsafe impl Send for FeedbackHandler {}

/// One opaque rectangle, from top left to bottom right, before projection.
#[derive(Clone, Copy, Debug, Default)]
#[repr(C)]
pub struct SolidRect {
    pub bounds: [f32; 4],
    pub color: [f32; 4],
    pub depth: f32,
    pub padding: [f32; 3],
}

const MAX_SOLID_RECTS: usize = 16;

#[repr(C)]
#[derive(Clone, Debug)]
struct SolidUniforms {
    projection: [[f32; 4]; 4],
    rectangles: [SolidRect; MAX_SOLID_RECTS],
}

#[derive(Clone, Debug)]
pub(super) struct Solid {
    pub target: metal::Texture,
    pipeline: metal::RenderPipelineState,
    clear: wgt::Color,
    uniforms: SolidUniforms,
    rect_count: usize,
}

impl Solid {
    pub fn encode_legacy(&self, command: &metal::CommandBufferRef) {
        let pass = metal::RenderPassDescriptor::new();
        let color = pass.color_attachments().object_at(0).unwrap();
        color.set_texture(Some(&self.target));
        color.set_load_action(metal::MTLLoadAction::Clear);
        color.set_store_action(metal::MTLStoreAction::Store);
        color.set_clear_color(super::conv::map_clear_color(&self.clear));
        #[cfg(feature = "resource-audit")]
        crate::resource_audit::record(crate::resource_audit::Request::MetalRender);
        let encoder = super::heap_scope!(LegacyRender, command.new_render_command_encoder(pass));
        if self.rect_count != 0 {
            encoder.set_render_pipeline_state(&self.pipeline);
            encoder.set_vertex_bytes(
                0,
                std::mem::size_of::<SolidUniforms>() as u64,
                (&self.uniforms as *const SolidUniforms).cast(),
            );
            encoder.draw_primitives_instanced(metal::MTLPrimitiveType::Triangle, 0, 6, self.rect_count as u64);
        }
        encoder.end_encoding();
    }
}

fn solid_pipelines(device: &metal::DeviceRef) -> Option<[metal::RenderPipelineState; 2]> {
    let library = device.new_library_with_source(
        r#"
        #include <metal_stdlib>
        using namespace metal;
        struct Rect { float4 bounds; float4 color; float4 depth; };
        struct Frame { float4x4 projection; Rect rectangles[16]; };
        struct Vertex { float4 position [[position]]; float4 color [[flat]]; };
        vertex Vertex solid_vertex(uint vertex_id [[vertex_id]], uint instance [[instance_id]],
                                   constant Frame &frame [[buffer(0)]]) {
            const uint corners[6] = {0, 1, 2, 0, 2, 3};
            const uint corner = corners[vertex_id];
            const Rect rect = frame.rectangles[instance];
            const float4 position = float4(corner == 1 || corner == 2 ? rect.bounds.z : rect.bounds.x,
                                          corner < 2 ? rect.bounds.w : rect.bounds.y, rect.depth.x, 1);
            return {frame.projection * position, rect.color};
        }
        fragment float4 solid_fragment(Vertex input [[stage_in]]) { return input.color; }
        "#, &metal::CompileOptions::new(),
    ).inspect_err(|error| log::warn!("Could not compile the Metal 4 solid renderer: {error}")).ok()?;
    let vertex = library.get_function("solid_vertex", None).ok()?;
    let fragment = library.get_function("solid_fragment", None).ok()?;
    let descriptor = metal::RenderPipelineDescriptor::new();
    descriptor.set_vertex_function(Some(&vertex));
    descriptor.set_fragment_function(Some(&fragment));
    let color = descriptor.color_attachments().object_at(0)?;
    color.set_pixel_format(metal::MTLPixelFormat::BGRA8Unorm);
    let linear = device.new_render_pipeline_state(&descriptor).ok()?;
    color.set_pixel_format(metal::MTLPixelFormat::BGRA8Unorm_sRGB);
    let srgb = device.new_render_pipeline_state(&descriptor).ok()?;
    Some([linear, srgb])
}

struct SolidSlot {
    vertices: metal::Buffer,
    residency: Owned,
    arguments: Owned,
    pass: Owned,
}

impl SolidSlot {
    fn new(device: &metal::DeviceRef) -> Option<Self> {
        let vertices = device.new_buffer(
            std::mem::size_of::<SolidUniforms>() as u64,
            metal::MTLResourceOptions::StorageModeShared,
        );
        #[cfg(feature = "resource-audit")]
        crate::resource_audit::record(crate::resource_audit::Request::MetalBuffer);
        unsafe {
            let descriptor = Owned::from_new(msg_send![class!(MTLResidencySetDescriptor), new])?;
            let _: () = msg_send![descriptor.ptr(), setInitialCapacity: 1usize];
            let residency = Owned::from_new(msg_send![device.as_ptr(),
                newResidencySetWithDescriptor: descriptor.ptr()
                error: std::ptr::null_mut::<*mut Object>()
            ])?;
            let _: () = msg_send![residency.ptr(), addAllocation: vertices.as_ptr()];
            let _: () = msg_send![residency.ptr(), commit];
            let descriptor = Owned::from_new(msg_send![class!(MTL4ArgumentTableDescriptor), new])?;
            let _: () = msg_send![descriptor.ptr(), setMaxBufferBindCount: 1usize];
            let arguments = Owned::from_new(msg_send![device.as_ptr(),
                newArgumentTableWithDescriptor: descriptor.ptr()
                error: std::ptr::null_mut::<*mut Object>()
            ])?;
            let address: u64 = msg_send![vertices.as_ptr(), gpuAddress];
            let _: () = msg_send![arguments.ptr(), setAddress: address atIndex: 0usize];
            let pass = Owned::from_new(msg_send![class!(MTL4RenderPassDescriptor), new])?;
            Some(Self { vertices, residency, arguments, pass })
        }
    }
}

struct Slot {
    command: Owned,
    allocator: Owned,
    commit_options: Owned,
    handler: FeedbackHandler,
    feedback: Arc<FeedbackState>,
    in_flight: u64,
    solid: Option<SolidSlot>,
}

pub(super) struct Queue {
    raw: Owned,
    // Used in both directions. Each event has exactly one signalling queue.
    source_ready: metal::SharedEvent,
    copy_done: metal::SharedEvent,
    slots: [Slot; COPY_SLOTS],
    sequence: u64,
    solid_pipelines: Option<[metal::RenderPipelineState; 2]>,
    solid_pixels: Vec<u32>,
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
            let solid_pipelines = solid_pipelines(device);
            let make_slot = || {
                let command = Owned::from_new(msg_send![raw_device, newCommandBuffer])?;
                let allocator = Owned::from_new(msg_send![raw_device, newCommandAllocator])?;
                let commit_options = Owned::from_new(msg_send![class!(MTL4CommitOptions), new])?;
                let feedback = Arc::new(FeedbackState::default());
                let callback_state = Arc::clone(&feedback);
                let handler = block::ConcreteBlock::new(move |result: *mut Object| {
                    let error: *mut Object = msg_send![result, error];
                    callback_state.finish(!error.is_null());
                })
                .copy();
                #[cfg(feature = "resource-audit")]
                crate::resource_audit::record(crate::resource_audit::Request::Metal4CommandBuffer);
                Some(Slot {
                    command,
                    allocator,
                    commit_options,
                    handler: FeedbackHandler(handler),
                    feedback,
                    in_flight: 0,
                    solid: solid_pipelines.as_ref().and_then(|_| SolidSlot::new(device)),
                })
            };
            Some(Self {
                raw,
                source_ready: device.new_shared_event(),
                copy_done: device.new_shared_event(),
                slots: [make_slot()?, make_slot()?, make_slot()?],
                sequence: 0,
                solid_pipelines,
                solid_pixels: Vec::new(),
            })
        }
    }

    pub fn reserve_solid_pixels(&mut self, extent: wgt::Extent3d) {
        if !cfg!(all(target_os = "macos", target_arch = "aarch64"))
            || self.solid_pipelines.is_none()
            || extent.width > pixels::MAX_EXTENT
            || extent.height > pixels::MAX_EXTENT
        {
            return;
        }
        // The queue mutex serializes uploads even across multiple surfaces.
        let count = (extent.width * extent.height) as usize;
        let extra = count.saturating_sub(self.solid_pixels.len());
        if extra > 0 && self.solid_pixels.try_reserve_exact(extra).is_ok() {
            self.solid_pixels.resize(count, 0);
        }
    }

    pub fn submit_shared_copy(
        &mut self,
        copy: &Copy,
        surface: &SurfaceTexture,
        event: &metal::SharedEventRef,
        previous: u64,
        signal: u64,
    ) -> Result<bool, crate::DeviceError> {
        let width = copy.target.width();
        let height = copy.target.height();
        let format = copy.target.pixel_format();
        let textures: [&metal::TextureRef; 2] = [&copy.source, &copy.target];
        if !matches!(
            format,
            metal::MTLPixelFormat::BGRA8Unorm | metal::MTLPixelFormat::BGRA8Unorm_sRGB
        ) || copy.source.pixel_format() != format
            || copy.source.as_ptr() == copy.target.as_ptr()
            || width == 0
            || height == 0
            || width > u64::from(pixels::MAX_EXTENT)
            || height > u64::from(pixels::MAX_EXTENT)
            || copy.size.width != width
            || copy.size.height != height
            || copy.size.depth != 1
            || copy.source.storage_mode() != metal::MTLStorageMode::Shared
            || !matches!(copy.target.storage_mode(),
                metal::MTLStorageMode::Shared | metal::MTLStorageMode::Managed)
            || textures.iter().any(|texture| {
                texture.texture_type() != metal::MTLTextureType::D2
                    || texture.width() != width
                    || texture.height() != height
                    || texture.sample_count() != 1
                    || texture.framebuffer_only()
            })
            || self.solid_pixels.len() < (width * height) as usize
        {
            return Ok(false);
        }

        super::heap_scope!(ModernSubmit, {
            self.wait_for_drawable_on_cpu(surface, event, previous)?;
            let region = metal::MTLRegion::new_2d(0, 0, width, height);
            // Only read shared memory after the producer fence. A managed
            // drawable is write-only here: replace the entire image, never
            // read a potentially stale CPU copy of its previous contents.
            copy.source.get_bytes(self.solid_pixels.as_mut_ptr().cast(), width * 4, region, 0);
            copy.target.replace_region(region, 0, self.solid_pixels.as_ptr().cast(), width * 4);
            let _: () = unsafe { msg_send![self.raw.ptr(), signalEvent: event.as_ptr() value: signal] };
            Ok::<(), crate::DeviceError>(())
        })?;
        Ok(true)
    }

    /// Reserve a free allocator before adding GPU waits to the legacy command.
    /// If all allocators are busy the caller can record the copy using Metal 3.
    pub fn encode_copy(
        &mut self,
        legacy: &metal::CommandBufferRef,
        copy: &Copy,
        surface: &SurfaceTexture,
    ) -> Option<Feedback> {
        let residency = surface.layer_residency.as_ref()?;
        let completed = self.copy_done.signaled_value();
        let Some(slot) = self
            .slots
            .iter_mut()
            .find(|slot| {
                slot.in_flight <= completed
                    && slot.feedback.poll(slot.in_flight).is_ok_and(|finished| finished)
            })
        else {
            return None;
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
                return None;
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
                slot.feedback.submitted.store(value, Ordering::Release);
                let handler: &block::Block<(*mut Object,), ()> = &slot.handler.0;
                let _: () = msg_send![slot.commit_options.ptr(), addFeedbackHandler: handler as *const _];
                let _: () = msg_send![queue,
                    commit: &cmd as *const *mut Object count: 1usize options: slot.commit_options.ptr()
                ];
                let _: () = msg_send![queue, signalEvent: self.copy_done.as_ptr() value: value];
            });
        }
        slot.in_flight = value;
        #[cfg(feature = "resource-audit")]
        {
            crate::resource_audit::record(crate::resource_audit::Request::Metal4CopyEncoder);
            crate::resource_audit::record_activity(crate::resource_audit::Activity::Metal4Copy);
        }
        Some(Feedback {
            state: Arc::clone(&slot.feedback),
            value,
        })
    }

    pub fn solid(
        &self,
        target: &super::Texture,
        clear: wgt::Color,
        projection: [[f32; 4]; 4],
        rects: &[SolidRect],
    ) -> Option<Solid> {
        let pipeline = match target.raw.pixel_format() {
            metal::MTLPixelFormat::BGRA8Unorm => &self.solid_pipelines.as_ref()?[0],
            metal::MTLPixelFormat::BGRA8Unorm_sRGB => &self.solid_pipelines.as_ref()?[1],
            _ => return None,
        };
        if !target.metal4_drawable || rects.len() > MAX_SOLID_RECTS {
            return None;
        }
        let mut rectangles = [SolidRect::default(); MAX_SOLID_RECTS];
        rectangles[..rects.len()].copy_from_slice(rects);
        Some(Solid {
            target: target.raw.clone(),
            pipeline: pipeline.clone(),
            clear,
            uniforms: SolidUniforms { projection, rectangles },
            rect_count: rects.len(),
        })
    }

    pub fn submit_solid(
        &mut self,
        draw: &Solid,
        surface: &SurfaceTexture,
        event: &metal::SharedEventRef,
        previous: u64,
        signal: u64,
    ) -> Result<Option<arrayvec::ArrayVec<Feedback, COPY_SLOTS>>, crate::DeviceError> {
        let mut feedback = arrayvec::ArrayVec::new();
        if pixels::compose(draw, &mut self.solid_pixels) {
            super::heap_scope!(ModernSubmit, {
                self.upload_solid(draw, surface, event, previous, signal)
            })?;
        } else if let Some(completion) = self.render_solid(draw, surface, event, previous, signal) {
            feedback.push(completion);
        } else {
            return Ok(None);
        }
        Ok(Some(feedback))
    }

    fn upload_solid(
        &mut self,
        draw: &Solid,
        surface: &SurfaceTexture,
        event: &metal::SharedEventRef,
        previous: u64,
        signal: u64,
    ) -> Result<(), crate::DeviceError> {
        let width = draw.target.width();
        let height = draw.target.height();
        self.wait_for_drawable_on_cpu(surface, event, previous)?;
        // replaceRegion consumes the full BGRA image synchronously. There is
        // no command buffer to retire, but the normal fence still orders present.
        draw.target.replace_region(
            metal::MTLRegion::new_2d(0, 0, width, height),
            0,
            self.solid_pixels.as_ptr().cast(),
            width * 4,
        );
        let _: () = unsafe { msg_send![self.raw.ptr(), signalEvent: event.as_ptr() value: signal] };
        Ok(())
    }

    fn wait_for_drawable_on_cpu(
        &mut self,
        surface: &SurfaceTexture,
        event: &metal::SharedEventRef,
        previous: u64,
    ) -> Result<(), crate::DeviceError> {
        // waitForDrawable orders the GPU queue only. Bridge it to the CPU
        // before overwriting the drawable, including any earlier submission.
        self.sequence += 1;
        let ready = self.sequence;
        let queue = self.raw.ptr();
        unsafe {
            if previous != 0 {
                let _: () = msg_send![queue, waitForEvent: event.as_ptr() value: previous];
            }
            let _: () = msg_send![queue, waitForDrawable: surface.drawable.as_ptr()];
            let _: () = msg_send![queue, signalEvent: self.copy_done.as_ptr() value: ready];
            let available: BOOL = msg_send![self.copy_done.as_ptr(),
                waitUntilSignaledValue: ready timeoutMS: 5000u64];
            if available != YES {
                return Err(crate::DeviceError::Lost);
            }
        }
        Ok(())
    }

    fn render_solid(
        &mut self,
        draw: &Solid,
        surface: &SurfaceTexture,
        event: &metal::SharedEventRef,
        previous: u64,
        signal: u64,
    ) -> Option<Feedback> {
        let residency = surface.layer_residency.as_ref()?;
        let completed = self.copy_done.signaled_value();
        let slot = self.slots.iter_mut().find(|slot| {
            slot.solid.is_some()
                && slot.in_flight <= completed
                && slot.feedback.poll(slot.in_flight).is_ok_and(|finished| finished)
        })?;
        let resources = slot.solid.as_ref()?;
        self.sequence += 1;
        let value = self.sequence;
        let command = slot.command.ptr();
        let queue = self.raw.ptr();
        unsafe {
            std::ptr::copy_nonoverlapping(&draw.uniforms, resources.vertices.contents().cast(), 1);
            super::heap_scope!(ModernRecording, {
                let _: () = msg_send![slot.allocator.ptr(), reset];
                let _: () = msg_send![command, beginCommandBufferWithAllocator: slot.allocator.ptr()];
            });
            let _: () = msg_send![command, useResidencySet: resources.residency.ptr()];
            let _: () = msg_send![command, useResidencySet: residency.ptr()];
            let attachments: *mut Object = msg_send![resources.pass.ptr(), colorAttachments];
            let color: *mut Object = msg_send![attachments, objectAtIndexedSubscript: 0usize];
            let _: () = msg_send![color, setTexture: draw.target.as_ptr()];
            let _: () = msg_send![color, setLoadAction: metal::MTLLoadAction::Clear as usize];
            let _: () = msg_send![color, setStoreAction: metal::MTLStoreAction::Store as usize];
            let clear = super::conv::map_clear_color(&draw.clear);
            let color_ref = metal::foreign_types::ForeignTypeRef::from_ptr(color.cast());
            let color_ref: &metal::RenderPassColorAttachmentDescriptorRef = color_ref;
            color_ref.set_clear_color(clear);
            #[cfg(feature = "resource-audit")]
            crate::resource_audit::record(crate::resource_audit::Request::Metal4RenderEncoder);
            let encoder: *mut Object =
                super::heap_scope!(ModernRenderEncoder, msg_send![command, renderCommandEncoderWithDescriptor: resources.pass.ptr()]);
            let _: () = msg_send![color, setTexture: std::ptr::null_mut::<Object>()];
            if encoder.is_null() {
                let _: () = msg_send![command, endCommandBuffer];
                return None;
            }
            if draw.rect_count != 0 {
                let _: () = msg_send![encoder, setRenderPipelineState: draw.pipeline.as_ptr()];
                let _: () = msg_send![encoder, setArgumentTable: resources.arguments.ptr() atStages: 1usize];
                let _: () = msg_send![encoder,
                    drawPrimitives: metal::MTLPrimitiveType::Triangle as usize
                    vertexStart: 0usize vertexCount: 6usize instanceCount: draw.rect_count
                ];
            }
            let _: () = msg_send![encoder, endEncoding];
            let _: () = msg_send![command, endCommandBuffer];
            super::heap_scope!(ModernSubmit, {
                if previous != 0 {
                    let _: () = msg_send![queue, waitForEvent: event.as_ptr() value: previous];
                }
                let _: () = msg_send![queue, waitForDrawable: surface.drawable.as_ptr()];
                slot.feedback.submitted.store(value, Ordering::Release);
                let handler: &block::Block<(*mut Object,), ()> = &slot.handler.0;
                let _: () = msg_send![slot.commit_options.ptr(), addFeedbackHandler: handler as *const _];
                let commands: *const *mut Object = &command;
                let _: () = msg_send![queue, commit: commands count: 1usize options: slot.commit_options.ptr()];
                let _: () = msg_send![queue, signalEvent: event.as_ptr() value: signal];
                let _: () = msg_send![queue, signalEvent: self.copy_done.as_ptr() value: value];
            });
        }
        slot.in_flight = value;
        Some(Feedback { state: Arc::clone(&slot.feedback), value })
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
