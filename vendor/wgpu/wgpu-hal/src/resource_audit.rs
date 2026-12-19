//! Process-wide counts of allocation requests issued by the HAL. Samples are monotonic.
use std::sync::atomic::{AtomicUsize, Ordering};

pub const NAMES: [&str; 19] = [
    "buffers",
    "textures",
    "texture_views",
    "swapchains",
    "vk_allocate_memory",
    "dx12_resource_memory",
    "command_buffer_batches",
    "metal_command_for_encoding",
    "metal_command_for_empty_submit",
    "metal_command_for_present",
    "metal_new_buffer",
    "metal_new_texture",
    "metal_new_texture_view",
    "metal_blit_encoder",
    "metal_render_encoder",
    "metal_compute_encoder",
    "metal4_command_buffer",
    "metal4_copy_encoder",
    "metal4_render_encoder",
];
static COUNTS: [AtomicUsize; NAMES.len()] = [const { AtomicUsize::new(0) }; NAMES.len()];

pub(crate) enum Request {
    Buffer,
    Texture,
    TextureView,
    Swapchain,
    VulkanMemory,
    Dx12Memory,
    CommandBuffers,
    MetalEncoding,
    MetalSignal,
    MetalPresent,
    MetalBuffer,
    MetalTexture,
    MetalView,
    MetalBlit,
    MetalRender,
    MetalCompute,
    Metal4CommandBuffer,
    Metal4CopyEncoder,
    Metal4RenderEncoder,
}

pub(crate) fn record(request: Request) {
    COUNTS[request as usize].fetch_add(1, Ordering::Relaxed);
}

pub fn snapshot() -> [usize; NAMES.len()] {
    std::array::from_fn(|i| COUNTS[i].load(Ordering::Relaxed))
}

/// Reused operations from the Metal 4 presentation queue.
pub const ACTIVITY_NAMES: [&str; 2] = ["metal4_copy", "metal4_present"];
static ACTIVITY: [AtomicUsize; ACTIVITY_NAMES.len()] =
    [const { AtomicUsize::new(0) }; ACTIVITY_NAMES.len()];

#[cfg(metal)]
pub(crate) enum Activity {
    Metal4Copy,
    Metal4Present,
}

#[cfg(metal)]
pub(crate) fn record_activity(activity: Activity) {
    ACTIVITY[activity as usize].fetch_add(1, Ordering::Relaxed);
}

pub fn activity() -> [usize; ACTIVITY_NAMES.len()] {
    std::array::from_fn(|i| ACTIVITY[i].load(Ordering::Relaxed))
}

#[cfg(all(metal, target_os = "macos"))]
pub mod metal_heap;
