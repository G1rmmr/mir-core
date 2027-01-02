//! The same renderer is used by the browser viewport and winit player.
mod draw_bundle;
mod draw_list;
mod sprite_quality;
pub use sprite_quality::{JointSamples, VectorLayer, rasterize_vector_group};
mod startup;
use startup::{LightingPipelines, PipelineNeeds};
mod visibility;
mod vector;
mod bindless;
mod control_texture;
#[cfg(not(target_arch = "wasm32"))]
mod caption_hints;
#[cfg(all(target_os = "macos", feature = "zero-alloc"))]
mod first_draw;
mod solid_frame;
#[cfg(all(target_os = "macos", target_arch = "aarch64", feature = "zero-alloc"))]
mod motion;
#[cfg(all(test, target_os = "macos", target_arch = "aarch64", feature = "render-allocation-audit"))]
mod motion_tests;
#[cfg(feature = "render-allocation-audit")]
pub mod allocation_probe;

macro_rules! wgpu_call {
    ($renderer:expr, $op:ident, $call:expr) => {{
        #[cfg(feature = "render-allocation-audit")]
        { $renderer.allocation_probe.measure(allocation_probe::Operation::$op, || $call) }
        #[cfg(not(feature = "render-allocation-audit"))]
        { $call }
    }};
}

#[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
macro_rules! profile_region {
    ($renderer:expr, $name:literal) => {
        $renderer.profiler.as_ref().map(|profiler| {
            profiler.region(tracy_client::span_location!($name))
        })
    };
}

#[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
macro_rules! finish_region {
    ($renderer:expr, $region:ident, $field:ident) => {
        if let Some(region) = $region {
            $renderer.profiler.as_mut().unwrap().cpu.$field += region.elapsed();
        }
    };
}

// The pass label also identifies the timestamp in the profiling report.
macro_rules! pass_timestamps {
    ($batch:expr, $label:expr, $fallback:expr) => {{
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
        let writes = $batch.and_then(|batch| batch.writes($label));
        #[cfg(not(all(feature = "render-profiling", not(target_arch = "wasm32"))))]
        let writes: Option<wgpu::RenderPassTimestampWrites<'_>> = None;
        writes.or_else(|| $fallback)
    }};
}
mod filters;
mod graph;
#[cfg(not(target_arch = "wasm32"))]
pub mod fluid;
pub mod quality;
mod reflection;
#[cfg(not(target_arch = "wasm32"))]
mod tile_stream;
#[cfg(not(target_arch = "wasm32"))]
mod timing;
#[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
pub mod profiling;
#[cfg(all(feature = "shader-hot-reload", not(target_arch = "wasm32")))]
pub mod shader_reload;
#[cfg(not(target_arch = "wasm32"))]
pub use tile_stream::TileStreamMetrics;
mod transport;
mod distance_field;
mod shadow_classifier;
mod shadow_inputs;
use shadow_classifier::{FrameInput as ShadowFrameInput, ViewClassifiers, ViewHistoryKey, ShadowPath};
mod radiance_cascades;
pub use radiance_cascades::RadianceCascadeQuality;

/// Selects the optional GPU distance-field path; polar shadows remain the default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DistanceShadowMode {
    /// Original owner-aware polar shadow maps.
    #[default]
    Polar,
    /// GPU distance-field soft shadows with polar fallback.
    DistanceField,
    /// Select the lowest estimated cost safe shadow route per light.
    Adaptive,
    /// Original experimental conservative combination for comparative profiling.
    LegacyCombined,
    /// Display the distance field over the completed view.
    Debug,
}
/// Shadow work selected for the most recently encoded view.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShadowStats {
    /// Number of lights using only polar sampling.
    pub polar_lights: u32,
    /// Number of owner-independent field lights.
    pub distance_lights: u32,
    /// Number of field lights with prepared polar fallback.
    pub refined_lights: u32,
    /// Lights eligible for independent distance-field sampling before the cost gate.
    pub eligible_distance_lights: u32,
    /// Lights eligible for the hybrid path before the cost gate.
    pub eligible_refined_lights: u32,
    /// Polar rows rebuilt on CPU (excluding cached rows).
    pub polar_rows_built: u32,
    /// Whether a field update was scheduled.
    pub field_built: bool,
    /// Whether a valid previously submitted field was reused.
    pub field_reused: bool,
}
mod camera_targets;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod advanced_probe;
pub use crate::camera::View;
use crate::{Scene, effects::{SHADOW_SAMPLES, MAX_LIGHT_LIMIT, DEFAULT_LIGHT_LIMIT}};
use glam::{Mat4, Vec3};
use std::collections::BTreeMap;
use uuid::Uuid;
use wgpu::util::DeviceExt;
use draw_list::{DrawList, DrawStyle, TextureSource};
pub use draw_list::FrameStats;

#[derive(Clone, Copy)]
enum RenderMode<'a> {
    Game { quad_slot: Option<usize>, retain_matching_pixels: bool },
    Editor { hidden: &'a [Uuid] },
}

#[derive(Clone, Copy)]
enum TimingMode {
    Disabled,
    #[cfg(not(target_arch = "wasm32"))]
    Viewport,
    #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
    Passes,
    #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
    Inspectable,
}

struct RenderSurface {
    surface: Option<wgpu::Surface<'static>>,
    config: wgpu::SurfaceConfiguration,
    canvas_config: Option<wgpu::SurfaceConfiguration>,
}

struct DeviceRenderOptions {
    windowed: bool,
    timing: TimingMode,
    enable_visibility: bool,
    distance_field_supported: bool,
    radiance_supported: bool,
    bindless_requested: bool,
    bindless_slots: Option<usize>,
}

/// Largest single write of quads, the size the vendored wgpu still serves from its
/// reserved upload pool.
const UPLOAD_CHUNK: usize = 1024 * 1024;

#[cfg(not(target_arch = "wasm32"))]
fn direct_tile_upload(backend: wgpu::Backend) -> bool {
    cfg!(all(target_os = "macos", target_arch = "aarch64")) && backend == wgpu::Backend::Metal
}

/// Quad chunks [`Renderer::prepare_deployment`] reserves; see there.
#[cfg(all(feature = "zero-alloc", not(target_arch = "wasm32")))]
const MAX_QUAD_CHUNKS: usize = 4;

/// One quad of the scene, drawn as one instance of two triangles. The vertex shader
/// picks each corner's position and coordinates by its vertex index, in the corner order
/// `[0, 1, 2, 0, 2, 3]`.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Quad {
    // World positions of the four corners.
    corners: [[f32; 3]; 4],
    color: [f32; 4],
    // Texture coordinates as `[u, v]` where the canvas has u = 0 and v = 0, then
    // `[u, v]` where it has u = 1 and v = 1. Every step that maps coordinates (mirror,
    // trim, region, atlas page) is affine on each axis, so these four values give every
    // corner exactly the coordinates it would get on its own. Corners 0 and 3 sit at
    // u = 0, corners 2 and 3 at v = 0.
    uv: [f32; 4],
    disc: f32,
    // Emitter intensity bits, or two 16-bit Q3.13 material strengths for a lit mapped sprite.
    // This preserves the 192-byte quad stride and the 31-component portable varying limit.
    emission_or_relief: u32,
    receives_light: f32,
    bounce_albedo: [f32; 3],
    surface: [f32; 4],
    protected_uv: [f32; 4],
    // Sheet origin and size in texels. Width and height carry repeat and linear
    // flags in their top bits. With linear filtering uv is relative to this slot in texels.
    sheet: [u16; 4],
    // Coordinates on the original PNG for packed or linearly filtered quads, so that
    // protection and user materials see the same values as with the PNG on its own.
    // Laid out like uv; negative when uv already is on the original PNG.
    image_uv: [f32; 4],
    // Coordinates on the sprite canvas before its region was applied, for effects that
    // cover the logical sprite. Laid out like uv; negative when no region or page changed uv.
    local: [f32; 4],
    user_parameters: [f32; 4],
}

impl Quad {
    /// Applies a per-axis map to the texture coordinates of every corner.
    fn map_uv(&mut self, map: impl Fn(f32, f32) -> [f32; 2]) {
        let [u0, v0, u1, v1] = self.uv;
        let ([u0, v0], [u1, v1]) = (map(u0, v0), map(u1, v1));
        self.uv = [u0, v0, u1, v1];
    }
}

mod primitive_shader;
use primitive_shader::{DEFAULT_MATERIAL, SpriteViews, primitive_source};
#[cfg(not(target_arch = "wasm32"))]
use primitive_shader::{WATER_SHADER, primitive_source_with_water};
#[cfg(test)]
use primitive_shader::primitive_source_with_inputs;
#[cfg(all(test, feature = "post-fx"))]
use primitive_shader::BLOOM_OUTPUT_SHADER;

// The signed angular bin wraps in shadow_depth with a bit mask.
const _: () = assert!(SHADOW_SAMPLES.is_power_of_two());

impl SpriteViews {
    fn for_adapter(flags: wgpu::DownlevelFlags) -> Self {
        if flags.contains(wgpu::DownlevelFlags::VIEW_FORMATS) {
            Self::SrgbAndLinear
        } else {
            Self::SrgbOnly
        }
    }

    fn formats(self) -> &'static [wgpu::TextureFormat] {
        match self {
            Self::SrgbAndLinear => &[wgpu::TextureFormat::Rgba8Unorm],
            Self::SrgbOnly => &[],
        }
    }
}

type MaterialMapKey = (Option<Uuid>, [Option<Uuid>; 4], bool);

struct TextureBinding<'a> {
    layout: &'a wgpu::BindGroupLayout,
    views: SpriteViews,
    sampler: &'a wgpu::Sampler,
    smooth_sampler: Option<&'a wgpu::Sampler>,
}

#[derive(Clone)]
struct GpuTexture {
    #[cfg(not(target_arch = "wasm32"))]
    storage: wgpu::Texture,
    quality: Option<Box<sprite_quality::Filtered>>,
    view: wgpu::TextureView,
    parameter_view: wgpu::TextureView,
    bind_group: wgpu::BindGroup,
    smooth_bind_group: Option<wgpu::BindGroup>,
    dimensions: [u32; 2],
    pixels: u64,
}

struct MaterialSlot {
    program: crate::material::MaterialProgram,
    pipeline: Result<MaterialPipelines, String>,
    used: bool,
    resident: bool,
}

/// The sprite pipelines of one shader, indexed by [`crate::BlendMode`]. Alpha is always
/// built; another mode is built when a loaded game uses it, or at its first draw.
#[derive(Clone)]
struct MaterialPipelines {
    shader: wgpu::ShaderModule,
    msdf: bool,
    color: [Option<wgpu::RenderPipeline>; 4],
    #[cfg(feature = "post-fx")]
    bloom: [Option<wgpu::RenderPipeline>; 4],
}

const BLEND_MODES: [crate::BlendMode; 4] = [
    crate::BlendMode::Alpha,
    crate::BlendMode::Additive,
    crate::BlendMode::Multiply,
    crate::BlendMode::Screen,
];

/// Bit of a blend mode in a set of modes.
fn blend_bit(mode: crate::BlendMode) -> u8 {
    1 << mode as u8
}

impl MaterialPipelines {
    fn new(
        device: &wgpu::Device,
        layout: &wgpu::PipelineLayout,
        shader: wgpu::ShaderModule,
        format: wgpu::TextureFormat,
        modes: u8,
    ) -> Self {
        let mut pipelines = Self::empty(shader, false);
        pipelines.ensure(device, layout, format, modes | blend_bit(crate::BlendMode::Alpha));
        pipelines
    }

    fn empty(shader: wgpu::ShaderModule, msdf: bool) -> Self {
        Self {
            shader,
            msdf,
            color: Default::default(),
            #[cfg(feature = "post-fx")]
            bloom: Default::default(),
        }
    }

    /// Builds the pipelines of the modes in `modes` that are not built yet.
    fn ensure(
        &mut self,
        device: &wgpu::Device,
        layout: &wgpu::PipelineLayout,
        format: wgpu::TextureFormat,
        modes: u8,
    ) {
        self.ensure_builtin(device, layout, format, modes, false);
    }

    fn ensure_builtin(
        &mut self,
        device: &wgpu::Device,
        layout: &wgpu::PipelineLayout,
        format: wgpu::TextureFormat,
        modes: u8,
        parallel: bool,
    ) {
        use crate::BlendMode::*;
        for (index, mode) in BLEND_MODES.into_iter().enumerate() {
            if modes & blend_bit(mode) == 0 || self.color[index].is_some() {
                continue;
            }
            let fragment = match (self.msdf, mode) {
                (false, Alpha | Additive) => "fs_main",
                (false, Multiply | Screen) => "fs_premultiplied",
                (true, Alpha | Additive) => "fs_msdf_main",
                (true, Multiply | Screen) => "fs_msdf_premultiplied",
            };
            let color = || {
                primitive_pipeline(
                    device,
                    layout,
                    &self.shader,
                    format,
                    fragment,
                    PrimitiveBlend::Sprite(mode),
                    false,
                )
            };
            #[cfg(not(feature = "post-fx"))]
            {
                let _ = parallel;
                self.color[index] = Some(color());
            }
            #[cfg(feature = "post-fx")]
            {
                let fragment = match (self.msdf, mode) {
                    (false, Alpha | Additive) => "fs_lit",
                    (false, Multiply) => "fs_lit_multiply",
                    (false, Screen) => "fs_lit_screen",
                    (true, Alpha | Additive) => "fs_msdf_lit",
                    (true, Multiply) => "fs_msdf_lit_multiply",
                    (true, Screen) => "fs_msdf_lit_screen",
                };
                let bloom = || {
                    primitive_pipeline(
                        device,
                        layout,
                        &self.shader,
                        format,
                        fragment,
                        PrimitiveBlend::Sprite(mode),
                        true,
                    )
                };
                let (color, bloom) = startup::pair(parallel, color, bloom);
                self.color[index] = Some(color);
                self.bloom[index] = Some(bloom);
            }
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
fn material_shader(source: &str) -> Result<String, String> {
    let material = crate::material::MaterialProgram::V1 {
        source: source.to_owned(),
    };
    Ok(primitive_source(&material.wgsl()?, SpriteViews::SrgbAndLinear))
}

const FULLSCREEN_SHADER: &str = include_str!("render/fullscreen.wgsl");
const SCANLINES_SHADER: &str = include_str!("scanlines.wgsl");

#[derive(Clone)]
struct PrimitivePipelines {
    sprites: MaterialPipelines,
    msdf: MaterialPipelines,
    game_hud_pipeline: wgpu::RenderPipeline,
    lighting: Option<LightingPipelines>,
    water_capture_mask: Option<wgpu::RenderPipeline>,
}

impl PrimitivePipelines {
    fn new(
        device: &wgpu::Device,
        pipeline_layout: &wgpu::PipelineLayout,
        game_hud_layout: &wgpu::PipelineLayout,
        format: wgpu::TextureFormat,
        eager_modes: Option<u8>,
        source: String,
    ) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("MIR primitive shader"),
            source: wgpu::ShaderSource::Wgsl(source.into()),
        });
        let sprites = match eager_modes {
            Some(modes) => MaterialPipelines::new(device, pipeline_layout, shader.clone(), format, modes),
            None => MaterialPipelines::empty(shader.clone(), false),
        };
        let msdf = MaterialPipelines::empty(shader.clone(), true);
        let game_hud_pipeline = primitive_pipeline(
            device,
            game_hud_layout,
            &shader,
            format,
            "fs_game_hud",
            PrimitiveBlend::Sprite(crate::BlendMode::Alpha),
            false,
        );
        let mut pipelines = Self {
            sprites, msdf, game_hud_pipeline, lighting: None, water_capture_mask: None,
        };
        if eager_modes.is_some() {
            pipelines.prepare_world(device, pipeline_layout, format, PipelineNeeds::ALL, false);
        }
        pipelines
    }
}

#[derive(Clone)]
struct OverlayPipelines {
    post: wgpu::RenderPipeline,
    grain: wgpu::RenderPipeline,
    hud_depth_reset: Option<wgpu::RenderPipeline>,
}

fn inline_desktop_controls(backend: wgpu::Backend) -> bool {
    (cfg!(windows) && backend == wgpu::Backend::Dx12)
        || (cfg!(any(windows, target_os = "linux")) && backend == wgpu::Backend::Vulkan)
}

impl OverlayPipelines {
    fn new(
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        adapter_backend: wgpu::Backend,
        source: &str,
        layout: Option<&wgpu::PipelineLayout>,
    ) -> Self {
        let post_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Scanlines"),
            source: wgpu::ShaderSource::Wgsl(source.into()),
        });
        let hud_depth_reset = (adapter_backend == wgpu::Backend::Metal
            || inline_desktop_controls(adapter_backend)).then(|| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("Reset depth for game controls"),
                layout,
                vertex: wgpu::VertexState {
                    module: &post_shader,
                    entry_point: Some("depth_reset_vertex"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: Default::default(),
                depth_stencil: Some(wgpu::DepthStencilState {
                    format: wgpu::TextureFormat::Depth32Float,
                    depth_write_enabled: true,
                    depth_compare: wgpu::CompareFunction::Always,
                    stencil: Default::default(),
                    bias: Default::default(),
                }),
                multisample: Default::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &post_shader,
                    entry_point: Some("depth_reset_fragment"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::empty(),
                    })],
                }),
                multiview: None,
                cache: None,
            })
        });
        let create_post = |label, fragment, blend| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(label),
                layout,
                vertex: wgpu::VertexState {
                    module: &post_shader,
                    entry_point: Some("vertex_main"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &post_shader,
                    entry_point: Some(fragment),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: Some(blend),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview: None,
                cache: None,
            })
        };
        let post = create_post(
            "Scanlines",
            "fragment_main",
            wgpu::BlendState::ALPHA_BLENDING,
        );
        // 2 * source * destination gives balanced, luminance-relative film grain.
        let grain = create_post(
            "Film grain",
            "grain_fragment",
            wgpu::BlendState {
                color: wgpu::BlendComponent {
                    src_factor: wgpu::BlendFactor::Dst,
                    dst_factor: wgpu::BlendFactor::Src,
                    operation: wgpu::BlendOperation::Add,
                },
                alpha: wgpu::BlendComponent {
                    src_factor: wgpu::BlendFactor::Zero,
                    dst_factor: wgpu::BlendFactor::One,
                    operation: wgpu::BlendOperation::Add,
                },
            },
        );
        Self { post, grain, hud_depth_reset }
    }
}

struct FrameImage {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
}
impl FrameImage {
    fn copy_to(&self, encoder: &mut wgpu::CommandEncoder, output: &wgpu::Texture) {
        encoder.copy_texture_to_texture(self.texture.as_image_copy(), output.as_image_copy(), self.texture.size());
    }
}

/// Caption-cache counters since the last font/page replacement.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UiMsdfStats {
    /// Decoded MSDF page bytes held by the loaded UI fonts.
    pub atlas_bytes: u64,
    /// Texture bytes held by cached MSDF captions.
    pub caption_texture_bytes: u64,
    /// MSDF caption texture uploads since the font cache was reset.
    pub caption_uploads: u64,
}

/// Native players may retain the last frame on a failed tile read without
/// restarting a healthy graphics device or formatting a message every tick.
#[derive(Debug)]
pub enum FrameError {
    /// Tile identifier and static cause of a deferred streaming failure.
    Tile(Uuid, &'static str),
    /// An error from the rendering backend.
    Renderer(String),
}

impl From<String> for FrameError {
    fn from(error: String) -> Self { Self::Renderer(error) }
}

impl From<&'static str> for FrameError {
    fn from(error: &'static str) -> Self { Self::Renderer(error.to_owned()) }
}

impl FrameError {
    fn into_message(self) -> String {
        match self {
            Self::Tile(id, message) => format!("{message}: {id}"),
            Self::Renderer(error) => error,
        }
    }
}

#[derive(PartialEq)]
struct OffscreenDraw {
    quads: u32,
    world_end: u32,
    binding: Option<(DrawStyle, wgpu::BindGroup)>,
}

// A caption can change pixels even when every vertex is identical.
// Keep the actual bind group and the exact inputs used for the prepared pass.
struct CaptionFrame {
    image: FrameImage,
    draw: OffscreenDraw,
    geometry: Vec<Quad>,
    camera: [f32; 16],
    lamps: [[f32; 4]; MAX_LIGHT_LIMIT * 3 + 2],
    stats: FrameStats,
}

impl OffscreenDraw {
    #[cfg(not(target_arch = "wasm32"))]
    fn from_batches(
        batches: &[(std::ops::Range<u32>, DrawStyle)],
        controls: &BTreeMap<Uuid, control_texture::ControlTextures>,
        textures: &BTreeMap<Uuid, GpuTexture>,
        smooth: bool,
        quads: u32,
    ) -> Option<Self> {
        // Restrict reuse to plain geometry and at most one immutable sprite or control
        // texture. A different caption can have identical vertices and UUID.
        let (world_end, rest) = match batches {
            [(range, style), rest @ ..] if *style == DrawStyle::default() => (range.end, rest),
            _ => (0, batches),
        };
        let binding = match rest {
            [] if world_end == quads => None,
            [(range, style)] if range.start == world_end && range.end == quads
                && style.material.is_none() => {
                let group = match style.texture? {
                    TextureSource::Control(id) => &controls.get(&id)?.active().bind_group,
                    TextureSource::Asset(id) => {
                        let texture = textures.get(&id)?;
                        if smooth { texture.smooth_bind_group.as_ref().unwrap_or(&texture.bind_group) }
                        else { &texture.bind_group }
                    }
                    _ => return None,
                };
                Some((*style, group.clone()))
            }
            _ => return None,
        };
        Some(Self { quads, world_end, binding })
    }
}

/// wgpu renderer that draws scenes to a window surface or an offscreen texture.
pub struct Renderer {
    #[cfg(not(target_arch = "wasm32"))]
    timing_mode: TimingMode,
    graph_cache: graph::Cache,
    #[cfg(all(feature = "shader-hot-reload", not(target_arch = "wasm32")))]
    shader_overrides: Option<shader_reload::Overrides>,
    #[cfg(all(feature = "shader-hot-reload", not(target_arch = "wasm32")))]
    game_hud_layout: wgpu::PipelineLayout,
    #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
    profiler: Option<profiling::Profiler>,
    #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
    diagnostic_frame: Option<profiling::RenderFrame>,
    #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
    bindless_requested: bool,
    /// Allocation counts inside wgpu calls made by this renderer.
    #[cfg(feature = "render-allocation-audit")]
    pub allocation_probe: allocation_probe::Probe,
    frame_image: Option<FrameImage>,
    camera_targets: camera_targets::CameraTargets,
    surface_image_valid: bool,
    last_camera_effects: crate::camera::CameraEffects,
    solid_rasterizer_verified: bool,
    presented_solid_frame: Option<solid_frame::SolidFrame>,
    retained_solid_frames: u64,
    retained_offscreen_frames: u64,
    // The vertex and uniform bytes are compared against the existing upload
    // mirrors. Keep the remaining draw identity, including the actual UI raster.
    offscreen_draw: Option<OffscreenDraw>,
    #[cfg(all(target_os = "macos", target_arch = "aarch64", feature = "zero-alloc"))]
    motion: Option<Vec<(Uuid, motion::Plane)>>,
    #[cfg(all(target_os = "macos", feature = "zero-alloc"))]
    first_draws: first_draw::Deployment,
    moving_frames: u64,
    caption_frames: Vec<CaptionFrame>,
    caption_output: Option<wgpu::Texture>,
    metal4_uncertain_coverage_frames: u64,
    repeated_frames: u64,
    game_submissions: Option<[Option<wgpu::SubmissionIndex>; 2]>,
    surface: Option<wgpu::Surface<'static>>,
    offscreen: Option<wgpu::Texture>,
    offscreen_view: Option<wgpu::TextureView>,
    readback: std::sync::Mutex<Option<wgpu::Buffer>>,
    #[cfg(not(target_arch = "wasm32"))]
    viewport_timer: Option<timing::ViewportTimer>,
    #[cfg(all(feature = "post-fx", not(target_arch = "wasm32")))]
    camera_effect_timer: Option<timing::ViewportTimer>,
    #[cfg(feature = "post-fx")]
    filters: Option<filters::Filters>,
    transport: Option<filters::Target>,
    distance_field_supported: bool,
    radiance_supported: bool,
    distance_mode: DistanceShadowMode,
    distance_field: Option<distance_field::DistanceField>,
    shadow_classifier: ViewClassifiers,
    polar_cache: crate::effects::PolarMapCache,
    field_cache_hint: Option<(u64, Mat4)>,
    shadow_stats: ShadowStats,
    radiance_quality: Option<RadianceCascadeQuality>,
    radiance_cascades: Option<radiance_cascades::RadianceCascades>,
    lamp_layout: wgpu::BindGroupLayout,
    transport_sampler: wgpu::Sampler,
    device: wgpu::Device,
    device_lost: std::sync::Arc<std::sync::atomic::AtomicBool>,
    queue: wgpu::Queue,
    // Render targets and pipelines use config.format. The WebGPU canvas
    // itself is configured with its required base UNORM format and an sRGB view.
    config: wgpu::SurfaceConfiguration,
    canvas_config: Option<wgpu::SurfaceConfiguration>,
    primitives: PrimitivePipelines,
    overlays: Option<OverlayPipelines>,
    parallel_pipelines: bool,
    /// Blend modes the loaded game draws, built ahead for every sprite shader.
    blend_modes: u8,
    primitive_layout: wgpu::PipelineLayout,
    vector_camera_layout: wgpu::BindGroupLayout,
    vector_cache: Option<vector::Cache>,
    bindless: Option<bindless::Bindless>,
    material_pipelines: Vec<MaterialSlot>,
    material_programs_enabled: bool,
    reflection: Option<reflection::Reflection>,
    lamp_data: wgpu::Buffer,
    last_lamps: Option<[[f32; 4]; MAX_LIGHT_LIMIT * 3 + 2]>,
    last_camera: Option<[f32; 16]>,
    last_shadow: Vec<[f32; 4]>,
    last_shadow_valid: [bool; MAX_LIGHT_LIMIT],
    last_transport: Vec<u8>,
    lamp_group: wgpu::BindGroup,
    camera: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    texture_layout: wgpu::BindGroupLayout,
    sprite_views: SpriteViews,
    material_maps: BTreeMap<MaterialMapKey, wgpu::BindGroup>,
    sampler: wgpu::Sampler,
    white: GpuTexture,
    light_depth: wgpu::Texture,
    textures: BTreeMap<Uuid, GpuTexture>,
    // Atlas pages of the loaded package, and where each packed texture sits on them.
    pages: Vec<GpuTexture>,
    placements: BTreeMap<Uuid, draw_list::Placed>,
    #[cfg(not(target_arch = "wasm32"))]
    tile_stream: Option<tile_stream::TileStream>,
    silhouettes: crate::effects::Silhouettes,
    controls: BTreeMap<Uuid, control_texture::ControlTextures>,
    #[cfg(not(target_arch = "wasm32"))]
    caption_hints: BTreeMap<Uuid, Vec<String>>,
    msdf_uploads: u64,
    ui_fonts: Option<crate::ui_raster::GameFonts>,
    draw: DrawList,
    frame_stats: FrameStats,
    world_draws: [draw_bundle::DrawBundle; 2],
    bundle_compilation: draw_bundle::Compilation,
    hud_draws: draw_bundle::DrawBundle,
    uploaded_quads: Vec<Quad>,
    visibility: Option<visibility::Visibility>,
    quads: wgpu::Buffer,
    alternate_quads: Option<wgpu::Buffer>,
    depth: wgpu::TextureView,
    transforms: crate::scene::WorldTransforms,
    occluders: crate::effects::OccluderScratch,
    light_maps: Vec<crate::effects::ShadowMap>,
    light_limit: usize,
    transport_scratch: transport::TransportScratch,
    #[cfg(test)]
    transport_rows: usize,
    /// PNG path that the next fully rendered frame is saved to; cleared once used.
    pub capture_path: Option<std::path::PathBuf>,
    /// Name of the GPU adapter in use.
    pub adapter_name: String,
    /// Graphics backend of the GPU adapter in use.
    pub adapter_backend: wgpu::Backend,
    /// Frames finished since creation or the last [`Renderer::reset_frame_sequence`].
    pub presented_frames: u64,
}

#[derive(Clone, Copy)]
enum PrimitiveBlend {
    Sprite(crate::BlendMode),
    DirectLight,
}

fn primitive_pipeline(
    device: &wgpu::Device,
    pipeline_layout: &wgpu::PipelineLayout,
    shader: &wgpu::ShaderModule,
    format: wgpu::TextureFormat,
    fragment: &str,
    blend: PrimitiveBlend,
    with_emission: bool,
) -> wgpu::RenderPipeline {
    use wgpu::{BlendComponent, BlendFactor as F};
    let color = |src_factor, dst_factor| wgpu::BlendState {
        color: BlendComponent { src_factor, dst_factor, operation: wgpu::BlendOperation::Add },
        alpha: BlendComponent::OVER,
    };
    // Light discs, additive sprites (straight alpha) and multiply and screen sprites
    // (premultiplied by their fragment entry points). The emission target blends the same
    // way, since WebGL2 cannot blend its targets independently. Every sprite mode writes
    // depth like alpha sprites do, so depth-tested draws behind it stay hidden.
    let write_depth = !matches!(blend, PrimitiveBlend::DirectLight);
    let blend = match blend {
        PrimitiveBlend::DirectLight => color(F::One, F::One),
        PrimitiveBlend::Sprite(crate::BlendMode::Alpha) => wgpu::BlendState::ALPHA_BLENDING,
        PrimitiveBlend::Sprite(crate::BlendMode::Additive) => color(F::SrcAlpha, F::One),
        PrimitiveBlend::Sprite(crate::BlendMode::Multiply) => color(F::Dst, F::OneMinusSrcAlpha),
        PrimitiveBlend::Sprite(crate::BlendMode::Screen) => color(F::One, F::OneMinusSrc),
    };
    let attachment = Some(wgpu::ColorTargetState {
        format,
        blend: Some(blend),
        write_mask: if fragment == "fs_water_mask" {
            wgpu::ColorWrites::empty()
        } else {
            wgpu::ColorWrites::ALL
        },
    });
    let attachments = [attachment.clone(), attachment];
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(fragment),
            layout: Some(pipeline_layout),
            vertex: wgpu::VertexState {
                module: shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                // One instance per quad; the 12 corner floats arrive as three vec4.
                buffers: &[wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<Quad>() as u64,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &wgpu::vertex_attr_array![0=>Float32x4,1=>Float32x4,2=>Float32x4,3=>Float32x4,4=>Float32x4,5=>Float32,6=>Uint32,7=>Float32,8=>Float32x3,9=>Float32x4,10=>Float32x4,11=>Uint16x4,12=>Float32x4,13=>Float32x4,14=>Float32x4],
                }],
            },
            primitive: wgpu::PrimitiveState {
                cull_mode: None,
                ..Default::default()
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: wgpu::TextureFormat::Depth32Float,
                depth_write_enabled: write_depth,
                depth_compare: wgpu::CompareFunction::LessEqual,
                stencil: Default::default(),
                bias: Default::default(),
            }),
            multisample: Default::default(),
            fragment: Some(wgpu::FragmentState {
                module: shader,
                entry_point: Some(fragment),
                compilation_options: Default::default(),
                targets: &attachments[..if with_emission {2} else {1}],
            }),
            multiview: None,
            cache: None,
        })
}

fn presentation_mode(
    windows: bool,
    backend: wgpu::Backend,
    vendor: u32,
    modes: &[wgpu::PresentMode],
) -> wgpu::PresentMode {
    // Win32 NVIDIA Vulkan (observed on 610.91) can lose the device even
    // presenting a clear-only FIFO frame. Mailbox keeps synchronized scanout.
    if windows && backend == wgpu::Backend::Vulkan && vendor == 0x10de
        && modes.contains(&wgpu::PresentMode::Mailbox)
    {
        wgpu::PresentMode::Mailbox
    } else {
        wgpu::PresentMode::Fifo
    }
}

fn surface_configuration(
    caps: &wgpu::SurfaceCapabilities,
    width: u32,
    height: u32,
    max_dimension: u32,
) -> Result<wgpu::SurfaceConfiguration, String> {
    let format = caps
        .formats
        .iter()
        .copied()
        .find(|f| f.is_srgb())
        .or_else(|| caps.formats.first().copied())
        .ok_or("The rendering surface has no compatible texture formats")?;
    let alpha_mode = caps
        .alpha_modes
        .first()
        .copied()
        .ok_or("The rendering surface has no compatible alpha modes")?;
    Ok(wgpu::SurfaceConfiguration {
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
            | (caps.usages & (wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST)),
        format,
        width: width.clamp(1, max_dimension),
        height: height.clamp(1, max_dimension),
        present_mode: wgpu::PresentMode::Fifo,
        alpha_mode,
        view_formats: vec![],
        desired_maximum_frame_latency: 2,
    })
}


// WebGPU's canvas only accepts base UNORM formats. Render through a compatible
// sRGB view, so both direct drawing and composition encode linear color just
// like native sRGB swapchains. Intermediate textures use the same sRGB format
// and decode on sampling; no extra fullscreen conversion or pass is necessary.
fn render_surface_configuration(
    mut config: wgpu::SurfaceConfiguration,
    web_canvas: bool,
) -> (wgpu::SurfaceConfiguration, Option<wgpu::SurfaceConfiguration>) {
    if !web_canvas {
        return (config, None);
    }
    let format = match config.format {
        wgpu::TextureFormat::Bgra8Unorm => wgpu::TextureFormat::Bgra8UnormSrgb,
        wgpu::TextureFormat::Rgba8Unorm => wgpu::TextureFormat::Rgba8UnormSrgb,
        _ => return (config, None),
    };
    let mut canvas = config.clone();
    canvas.view_formats.push(format);
    config.format = format;
    (config, Some(canvas))
}

impl Renderer {
    fn world_clear(monochrome: bool) -> wgpu::Color {
        wgpu::Color {
            r: if monochrome { 0.032 } else { 0.026 },
            g: 0.032,
            b: if monochrome { 0.032 } else { 0.045 },
            a: 1.,
        }
    }

    /// True when the surface can replace queued frames without pacing the producer.
    pub fn uses_mailbox(&self) -> bool {
        self.surface.is_some() && self.config.present_mode == wgpu::PresentMode::Mailbox
    }

    /// Creates a renderer that presents to `surface`, sized `width` by `height` pixels.
    pub async fn new(
        instance: &wgpu::Instance,
        surface: wgpu::Surface<'static>,
        width: u32,
        height: u32,
    ) -> Result<Self, String> {
        Self::initialize(instance, Some(surface), width, height, TimingMode::Disabled, None).await
    }
    /// Create a window renderer on a previously selected presentation-capable adapter.
    pub async fn new_on_adapter(
        adapter: wgpu::Adapter,
        surface: wgpu::Surface<'static>,
        width: u32,
        height: u32,
    ) -> Result<Self, String> {
        Self::initialize_adapter(adapter, Some(surface), width, height, TimingMode::Disabled).await
    }
    /// Creates a renderer that draws into an offscreen texture of `width` by `height` pixels.
    /// Respects `WGPU_BACKEND` just like the profiled offscreen renderer.
    pub async fn offscreen(width: u32, height: u32) -> Result<Self, String> {
        let descriptor = wgpu::InstanceDescriptor {
            backends: wgpu::Backends::all().with_env(),
            ..Default::default()
        };
        Self::initialize(&wgpu::Instance::new(&descriptor), None, width, height, TimingMode::Disabled, None).await
    }

    /// Creates a native offscreen renderer with Tracy CPU spans and asynchronous pass timestamps.
    #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
    pub async fn offscreen_with_pass_profiling(width: u32, height: u32) -> Result<Self, String> {
        let descriptor = wgpu::InstanceDescriptor {
            backends: wgpu::Backends::all().with_env(),
            ..Default::default()
        };
        Self::initialize(&wgpu::Instance::new(&descriptor), None, width, height, TimingMode::Passes, None).await
    }

    /// Creates an offscreen renderer that can start frame diagnostics without reopening the device.
    #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
    pub async fn offscreen_inspectable(width: u32, height: u32) -> Result<Self, String> {
        let descriptor = wgpu::InstanceDescriptor {
            backends: wgpu::Backends::all().with_env(),
            ..Default::default()
        };
        Self::initialize(&wgpu::Instance::new(&descriptor), None, width, height, TimingMode::Inspectable, None).await
    }

    /// Starts or releases frame diagnostics on an inspectable offscreen renderer.
    #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
    pub fn set_frame_diagnostics(&mut self, enabled: bool) {
        if enabled && self.profiler.is_none() {
            self.profiler = Some(profiling::Profiler::inspect(&self.device, self.adapter_backend));
        } else if !enabled && self.profiler.as_ref().is_some_and(|profiler| profiler.inspecting) {
            self.profiler = None;
            self.diagnostic_frame = None;
        }
    }

    /// Transfers the last captured graph and CPU timings to the caller.
    #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
    pub fn take_frame_diagnostics(&mut self) -> Option<profiling::RenderFrame> {
        self.diagnostic_frame.take().filter(|frame| !frame.views.is_empty())
    }

    /// Polls GPU view timings and visibility counters without waiting for a submission.
    #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
    pub fn poll_frame_diagnostics(&mut self, read: impl FnMut(profiling::ViewReadback)) {
        if let Some(profile) = &mut self.profiler && profile.inspecting {
            profile.poll_views(&self.device, &self.queue, |_| {}, read);
        }
    }

    /// Creates a profiled renderer for an existing presentation surface.
    #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
    pub async fn new_with_pass_profiling(
        instance: &wgpu::Instance,
        surface: wgpu::Surface<'static>,
        width: u32,
        height: u32,
    ) -> Result<Self, String> {
        Self::initialize(instance, Some(surface), width, height, TimingMode::Passes, None).await
    }

    /// Creates a profiled window renderer on a previously selected adapter.
    #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
    pub async fn new_on_adapter_with_pass_profiling(
        adapter: wgpu::Adapter,
        surface: wgpu::Surface<'static>,
        width: u32,
        height: u32,
    ) -> Result<Self, String> {
        Self::initialize_adapter(adapter, Some(surface), width, height, TimingMode::Passes).await
    }

    /// Returns CPU timings for the last render call when profiling is enabled.
    #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
    pub fn cpu_render_profile(&self) -> Option<profiling::CpuRenderProfile> {
        self.profiler.as_ref().map(|profiler| profiler.cpu)
    }

    /// Delivers completed GPU timestamp samples without waiting for the GPU.
    /// Poll regularly to return the bounded readback buffers to the renderer.
    /// Metal may need an additional poll after a separate counter resolve submission.
    /// Use [Self::flush_render_profile] to explicitly wait for all recorded samples.
    #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
    pub fn poll_render_profile(
        &mut self,
        read: impl FnMut(profiling::GpuPassTiming),
    ) -> Option<profiling::GpuProfileStatus> {
        let profiler = self.profiler.as_mut()?;
        profiler.poll(&self.device, &self.queue, read);
        Some(profiler.status)
    }
    /// Waits for recorded GPU passes and any deferred timestamp resolve, then delivers
    /// their samples. Intended for benchmarks or the end of a capture, not per-frame rendering.
    #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
    pub fn flush_render_profile(
        &mut self,
        mut read: impl FnMut(profiling::GpuPassTiming),
    ) -> Option<profiling::GpuProfileStatus> {
        self.profiler.as_ref()?;
        self.wait_for_gpu();
        self.poll_render_profile(&mut read)?;
        // A Metal poll may have just submitted the resolve of completed samples.
        if self.adapter_backend == wgpu::Backend::Metal {
            self.wait_for_gpu();
            self.poll_render_profile(&mut read)?;
        }
        self.profiler.as_ref().map(|profiler| profiler.status)
    }
    /// Requests optional GPU timestamps for the main scene pass only.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn offscreen_profiled(width: u32, height: u32) -> Result<Self, String> {
        Self::offscreen_profiled_with_backends(width, height, wgpu::Backends::all().with_env()).await
    }

    /// Requests optional GPU timestamps with the caller's set of backends.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn offscreen_profiled_with_backends(
        width: u32,
        height: u32,
        backends: wgpu::Backends,
    ) -> Result<Self, String> {
        let adapter = std::env::var("MIR_BENCHMARK_ADAPTER").ok();
        Self::initialize(
            &wgpu::Instance::new(&wgpu::InstanceDescriptor { backends, ..Default::default() }),
            None,
            width,
            height,
            TimingMode::Viewport,
            adapter.as_deref(),
        )
        .await
    }

    /// Returns the GPU time of the last profiled scene pass in milliseconds, or `None` before the first frame or without timestamp profiling.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn viewport_gpu_ms(&mut self) -> Result<Option<f64>, String> {
        if self.presented_frames == 0 {
            return Ok(None);
        }
        match &mut self.viewport_timer {
            Some(timer) => timer.milliseconds(&self.device, &self.queue),
            None => Ok(None),
        }
    }

    async fn initialize(
        instance: &wgpu::Instance,
        surface: Option<wgpu::Surface<'static>>,
        width: u32,
        height: u32,
        timing: TimingMode,
        adapter_name: Option<&str>,
    ) -> Result<Self, String> {
        let adapter = if let Some(name) = adapter_name {
            #[cfg(not(target_arch = "wasm32"))]
            {
                instance
                    .enumerate_adapters(wgpu::Backends::all())
                    .into_iter()
                    .find(|adapter| adapter.get_info().name.eq_ignore_ascii_case(name))
                    .ok_or_else(|| format!("Benchmark GPU adapter unavailable: {name}"))?
            }
            #[cfg(target_arch = "wasm32")]
            return Err(format!("Cannot select benchmark GPU adapter {name} on the web"));
        } else {
            instance
                .request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::HighPerformance,
                    compatible_surface: surface.as_ref(),
                    force_fallback_adapter: false,
                })
                .await
                .ok_or("No compatible GPU adapter for rendering")?
        };
        Self::initialize_adapter(adapter, surface, width, height, timing).await
    }

    async fn initialize_adapter(
        adapter: wgpu::Adapter,
        surface: Option<wgpu::Surface<'static>>,
        width: u32,
        height: u32,
        timing: TimingMode,
    ) -> Result<Self, String> {
        Self::initialize_adapter_with_limits(
            adapter,
            surface,
            width,
            height,
            timing,
            wgpu::Limits::downlevel_webgl2_defaults(),
        )
        .await
    }

    async fn initialize_adapter_with_limits(
        adapter: wgpu::Adapter,
        surface: Option<wgpu::Surface<'static>>,
        width: u32,
        height: u32,
        timing: TimingMode,
        mut limits: wgpu::Limits,
    ) -> Result<Self, String> {
        let info = adapter.get_info();
        let adapter_name = info.name;
        let adapter_backend = info.backend;
        let sprite_views = SpriteViews::for_adapter(adapter.get_downlevel_capabilities().flags);
        #[cfg(test)]
        eprintln!("Renderer: {adapter_name} ({adapter_backend:?}), sprite views: {sprite_views:?}");
        let mut required_features = if !matches!(timing, TimingMode::Disabled) {
            adapter.features() & wgpu::Features::TIMESTAMP_QUERY
        } else {
            wgpu::Features::empty()
        };
        if cfg!(all(feature = "zero-alloc", target_os = "macos", target_arch = "aarch64"))
            && adapter_backend == wgpu::Backend::Metal
            // Preserve the optional GPU visibility path for offscreen renders.
            && (surface.is_some()
                || !std::env::var_os("MIR_GPU_VISIBILITY").is_some_and(|value| value == "1"))
        {
            required_features |= adapter.features() & wgpu::Features::MAPPABLE_PRIMARY_BUFFERS;
        }
        let enable_visibility = !cfg!(target_arch = "wasm32")
            && !required_features.contains(wgpu::Features::MAPPABLE_PRIMARY_BUFFERS)
            && std::env::var_os("MIR_GPU_VISIBILITY").is_some_and(|value| value == "1")
            && visibility::request_limits(&adapter, &mut limits);
        let distance_field_supported = distance_field::request_limits(&adapter, &mut limits);
        let radiance_supported = adapter.get_texture_format_features(wgpu::TextureFormat::Rgba32Float)
            .allowed_usages.contains(wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST)
            && adapter.get_texture_format_features(wgpu::TextureFormat::Rgba16Float).allowed_usages
                .contains(wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT);
        let bindless_requested = !cfg!(target_arch = "wasm32")
            && std::env::var_os("MIR_BINDLESS_TEXTURES").is_some_and(|v| v == "1");
        let bindless_slots = if bindless_requested {
            bindless::request(&adapter, &mut limits, &mut required_features)
        } else {
            None
        };
        let (device, queue) = adapter
            .request_device(
                &wgpu::DeviceDescriptor {
                    label: Some("MIR device"),
                    required_features,
                    required_limits: limits.using_resolution(adapter.limits()),
                    memory_hints: Default::default(),
                },
                None,
            )
            .await
            .map_err(|e| e.to_string())?;
        let device_lost = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let lost = device_lost.clone();
        device.set_device_lost_callback(move |reason, _| {
            if reason != wgpu::DeviceLostReason::Destroyed {
                lost.store(true, std::sync::atomic::Ordering::Release);
            }
        });
        let caps = surface
            .as_ref()
            .map(|s| s.get_capabilities(&adapter))
            .unwrap_or_else(|| wgpu::SurfaceCapabilities {
                // BGRA is the native image layout consumed by GPUI. PNG and RGBA callers
                // still receive RGBA from read_pixels, on either adapter format.
                formats: vec![wgpu::TextureFormat::Bgra8UnormSrgb],
                alpha_modes: vec![wgpu::CompositeAlphaMode::Opaque],
                usages: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST,
                ..Default::default()
            });
        let mut config = surface_configuration(
            &caps,
            width,
            height,
            device.limits().max_texture_dimension_2d,
        )?;
        config.present_mode = presentation_mode(
            cfg!(windows), adapter_backend, info.vendor, &caps.present_modes,
        );
        let (config, canvas_config) = render_surface_configuration(
            config,
            cfg!(target_arch = "wasm32") && surface.is_some(),
        );
        if let Some(s) = &surface {
            // Surface::configure reports through the device error handler.
            // Return an initialization error so the player can try its next backend.
            let filters = [
                wgpu::ErrorFilter::OutOfMemory,
                wgpu::ErrorFilter::Internal,
                wgpu::ErrorFilter::Validation,
            ];
            for filter in filters {
                device.push_error_scope(filter);
            }
            s.configure(&device, canvas_config.as_ref().unwrap_or(&config));
            let mut error = None;
            for _ in filters {
                error = error.or(device.pop_error_scope().await);
            }
            if let Some(error) = error {
                return Err(format!("Cannot configure the rendering surface: {error}"));
            }
        }
        let windowed = surface.is_some();
        Self::from_device(
            RenderSurface {
                surface,
                config,
                canvas_config,
            },
            device,
            queue,
            device_lost,
            (adapter_name, adapter_backend, sprite_views),
            DeviceRenderOptions { windowed, timing, enable_visibility, distance_field_supported, radiance_supported, bindless_requested, bindless_slots },
            None,
        ).await
    }

    async fn from_device(
        RenderSurface {
            surface,
            config,
            canvas_config,
        }: RenderSurface,
        device: wgpu::Device,
        queue: wgpu::Queue,
        device_lost: std::sync::Arc<std::sync::atomic::AtomicBool>,
        (adapter_name, adapter_backend, sprite_views): (String, wgpu::Backend, SpriteViews),
        options: DeviceRenderOptions,
        previous: Option<&Self>,
    ) -> Result<Self, String> {
        let DeviceRenderOptions { windowed, timing, enable_visibility, distance_field_supported, radiance_supported, bindless_requested, bindless_slots } = options;
        let _ = (timing, bindless_requested);
        #[cfg(all(windows, feature = "zero-alloc"))]
        if adapter_backend == wgpu::Backend::Dx12 {
            mir_fxc::install();
        }
        let format = config.format;
        let required_features = device.features();
        // A replacement borrows the live device and format. It needs fresh mutable
        // state, but not a second set of compiled pipelines or a throwaway target.
        let offscreen = (surface.is_none() && previous.is_none())
            .then(|| Self::color_target(&device, &config));
        let shared_quads = required_features.contains(wgpu::Features::MAPPABLE_PRIMARY_BUFFERS);
        let mut uniform_usage = wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST;
        if shared_quads {
            uniform_usage |= wgpu::BufferUsages::MAP_WRITE;
        }
        let camera = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("Camera"),
            contents: bytemuck::cast_slice(&Mat4::IDENTITY.to_cols_array()),
            usage: uniform_usage,
        });
        let create_layout = || device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Camera layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let layout = previous.map_or_else(create_layout, |r| r.vector_camera_layout.clone());
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Camera"),
            layout: &layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: camera.as_entire_binding(),
            }],
        });
        let create_texture_layout = || device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Sprite texture layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 5,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
            ],
        });
        let texture_layout = previous.map_or_else(create_texture_layout, |r| r.texture_layout.clone());
        let create_sampler = || device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("Sprite nearest clamp sampler"),
            ..Default::default()
        });
        let sampler = previous.map_or_else(create_sampler, |r| r.sampler.clone());
        let create_transport_sampler = || device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("Linear clamp for light fields and UI"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let transport_sampler = previous.map_or_else(create_transport_sampler, |r| r.transport_sampler.clone());
        let create_white = || Self::upload_texture(
            &device,
            &queue,
            TextureBinding {
                layout: &texture_layout,
                views: sprite_views,
                sampler: &sampler,
                smooth_sampler: None,
            },
            [1, 1],
            &[255; 4],
            false,
        );
        let white = previous.map_or_else(create_white, |r| r.white.clone());
        let light_depth = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("Polar blocker depths and owners"),
            size: wgpu::Extent3d {
                width: SHADOW_SAMPLES as u32,
                height: MAX_LIGHT_LIMIT as u32,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba32Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let lamp_data = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("2D lamp data"),
            contents: bytemuck::cast_slice(&[[0f32; 4]; MAX_LIGHT_LIMIT * 3 + 2]),
            usage: uniform_usage,
        });
        let create_lamp_layout = || device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Surface illumination"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
            ],
        });
        let lamp_layout = previous.map_or_else(create_lamp_layout, |r| r.lamp_layout.clone());
        let depth_view = light_depth.create_view(&Default::default());
        let lamp_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Surface illumination"),
            layout: &lamp_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&depth_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: lamp_data.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&depth_view),
                },
            ],
        });
        let create_pipeline_layout = || device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("MIR pipeline layout"),
            bind_group_layouts: &[&layout, &texture_layout, &lamp_layout, &texture_layout],
            push_constant_ranges: &[],
        });
        let pipeline_layout = previous.map_or_else(create_pipeline_layout, |r| r.primitive_layout.clone());
        let game_hud_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("Game HUD pipeline layout"),
            bind_group_layouts: &[&layout, &texture_layout],
            push_constant_ranges: &[],
        });
        let bindless = if let Some(old) = previous {
            old.bindless.as_ref().map(bindless::Bindless::without_textures)
        } else if let Some(slots) = bindless_slots {
            device.push_error_scope(wgpu::ErrorFilter::Validation);
            let table = bindless::Bindless::new(&device, slots, format, sprite_views, &layout, &lamp_layout, &texture_layout);
            let error = device.pop_error_scope().await;
            #[cfg(test)]
            if let Some(error) = &error {
                eprintln!("Bindless unavailable: {error}");
            }
            error.is_none().then_some(table)
        } else {
            None
        };
        let selective = adapter_backend == wgpu::Backend::Dx12;
        let parallel_pipelines = selective && startup::parallel_enabled(&device);
        let (primitives, overlays) = if let Some(old) = previous {
            (old.primitives.clone(), old.overlays.clone())
        } else {
            let primitives = PrimitivePipelines::new(
                &device, &pipeline_layout, &game_hud_layout, format, (!selective).then_some(0),
                primitive_source(DEFAULT_MATERIAL, sprite_views),
            );
            let overlays = (!selective).then(|| {
                OverlayPipelines::new(&device, format, adapter_backend, SCANLINES_SHADER, None)
            });
            (primitives, overlays)
        };
        let capacity = 1;
        let visibility = if let Some(old) = previous {
            old.visibility.as_ref().map(visibility::Visibility::without_buffers)
        } else if enable_visibility {
            device.push_error_scope(wgpu::ErrorFilter::Validation);
            let visibility = visibility::Visibility::new(&device);
            let error = device.pop_error_scope().await;
            #[cfg(test)]
            if let Some(error) = &error {
                eprintln!("GPU visibility disabled: {error}");
            }
            error.is_none().then_some(visibility)
        } else {
            None
        };
        let quad_bytes = (capacity * std::mem::size_of::<Quad>()) as u64;
        let quads = Self::create_quad_buffer(&device, quad_bytes, shared_quads, visibility.is_some());
        let alternate_quads = (shared_quads && windowed).then(|| Self::create_quad_buffer(&device, quad_bytes, true, false));
        let depth = Self::make_depth(&device, &config);
        #[cfg(not(target_arch = "wasm32"))]
        let viewport_timer = (matches!(timing, TimingMode::Viewport)
            && required_features.contains(wgpu::Features::TIMESTAMP_QUERY))
            .then(|| timing::ViewportTimer::new(&device, adapter_backend));
        #[allow(unused_mut)]
        let mut renderer = Self {
            #[cfg(not(target_arch = "wasm32"))]
            timing_mode: timing,
            graph_cache: graph::Cache::default(),
            #[cfg(all(feature = "shader-hot-reload", not(target_arch = "wasm32")))]
            shader_overrides: None,
            #[cfg(all(feature = "shader-hot-reload", not(target_arch = "wasm32")))]
            game_hud_layout,
            #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
            profiler: matches!(timing, TimingMode::Passes).then(|| profiling::Profiler::new(&device, adapter_backend)),
            #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
            diagnostic_frame: None,
            #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
            bindless_requested,
            surface,
            offscreen_view: offscreen
                .as_ref()
                .map(|texture| texture.create_view(&Default::default())),
            offscreen,
            readback: Default::default(),
            #[cfg(not(target_arch = "wasm32"))]
            viewport_timer,
            #[cfg(all(feature = "post-fx", not(target_arch = "wasm32")))]
            camera_effect_timer: (matches!(timing, TimingMode::Viewport)
                && required_features.contains(wgpu::Features::TIMESTAMP_QUERY))
                .then(|| timing::ViewportTimer::new(&device, adapter_backend)),
            #[cfg(feature = "post-fx")]
            filters: None,
            transport: None,
            transport_sampler,
            device_lost,
            device,
            queue,
            config,
            canvas_config,
            primitives,
            overlays,
            parallel_pipelines,
            blend_modes: 0,
            primitive_layout: pipeline_layout,
            vector_camera_layout: layout,
            vector_cache: None,
            bindless,
            #[cfg(feature = "render-allocation-audit")]
            allocation_probe: Default::default(),
            frame_image: None,
            camera_targets: Default::default(),
            surface_image_valid: false,
            last_camera_effects: Default::default(),
            solid_rasterizer_verified: false,
            presented_solid_frame: None,
            retained_solid_frames: 0,
            retained_offscreen_frames: 0,
            offscreen_draw: None,
            #[cfg(all(target_os = "macos", target_arch = "aarch64", feature = "zero-alloc"))]
            motion: None,
            #[cfg(all(target_os = "macos", feature = "zero-alloc"))]
            first_draws: first_draw::Deployment::default(),
            moving_frames: 0,
            caption_frames: Vec::new(),
            caption_output: None,
            metal4_uncertain_coverage_frames: 0,
            repeated_frames: 0,
            game_submissions: None,
            material_pipelines: Vec::new(),
            material_programs_enabled: true,
            reflection: None,
            last_lamps: None,
            last_camera: None,
            last_shadow: Vec::new(),
            last_shadow_valid: [false; MAX_LIGHT_LIMIT],
            last_transport: Vec::new(),
            lamp_data,
            lamp_group,
            lamp_layout,
            distance_field_supported,
            radiance_supported,
            distance_mode: DistanceShadowMode::Polar,
            distance_field: None,
            shadow_classifier: Default::default(),
            polar_cache: Default::default(),
            field_cache_hint: None,
            shadow_stats: Default::default(),
            radiance_quality: None,
            radiance_cascades: None,
            camera,
            bind_group,
            texture_layout,
            sprite_views,
            material_maps: BTreeMap::new(),
            sampler,
            white,
            light_depth,
            textures: BTreeMap::new(),
            pages: Vec::new(),
            placements: BTreeMap::new(),
            #[cfg(not(target_arch = "wasm32"))]
            tile_stream: None,
            silhouettes: Default::default(),
            controls: BTreeMap::new(),
            #[cfg(not(target_arch = "wasm32"))]
            caption_hints: BTreeMap::new(),
            msdf_uploads: 0,
            ui_fonts: None,
            draw: DrawList {
                quads: Vec::with_capacity(capacity),
                ..Default::default()
            },
            frame_stats: Default::default(),
            world_draws: Default::default(),
            bundle_compilation: draw_bundle::Compilation::Adaptive,
            hud_draws: Default::default(),
            uploaded_quads: Vec::new(),
            visibility,
            quads,
            alternate_quads,
            depth,
            transforms: Default::default(),
            occluders: Default::default(),
            light_maps: Vec::new(),
            light_limit: DEFAULT_LIGHT_LIMIT,
            transport_scratch: Default::default(),
            #[cfg(test)]
            transport_rows: transport::AUTHORED_ROWS,
            capture_path: None,
            adapter_name,
            adapter_backend,
            presented_frames: 0,
        };
        // Developer opt-in only; packaged scenes retain their original CPU/polar paths.
        #[cfg(not(target_arch = "wasm32"))]
        {
            match std::env::var("MIR_GPU_DISTANCE_SHADOWS").as_deref() {
                Ok("1") => { renderer.set_distance_shadow_mode(DistanceShadowMode::DistanceField); }
                Ok("adaptive") => { renderer.set_distance_shadow_mode(DistanceShadowMode::Adaptive); }
                Ok("legacy") => { renderer.set_distance_shadow_mode(DistanceShadowMode::LegacyCombined); }
                Ok("debug") => { renderer.set_distance_shadow_mode(DistanceShadowMode::Debug); }
                _ => {}
            }
            match std::env::var("MIR_GPU_RADIANCE_CASCADES").as_deref() {
                Ok("low") => { renderer.set_radiance_cascade_quality(Some(RadianceCascadeQuality::Low)); }
                Ok("high") => { renderer.set_radiance_cascade_quality(Some(RadianceCascadeQuality::High)); }
                _ => {}
            }
        }
        Ok(renderer)
    }
    fn upload_sprite(&self, image: &crate::texture::DecodedTexture) -> GpuTexture {
        Self::upload_texture(
            &self.device,
            &self.queue,
            TextureBinding {
                layout: &self.texture_layout,
                views: self.sprite_views,
                sampler: &self.sampler,
                smooth_sampler: Some(&self.transport_sampler),
            },
            [image.width, image.height],
            &image.rgba,
            false,
        )
    }

    fn upload_texture(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        binding: TextureBinding<'_>,
        dimensions: [u32; 2],
        rgba: &[u8],
        msdf: bool,
    ) -> GpuTexture {
        Self::upload_levels(device, queue, binding, dimensions, rgba, msdf, None)
    }

    fn upload_levels(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        TextureBinding {
            layout,
            views,
            sampler,
            smooth_sampler,
        }: TextureBinding<'_>,
        [width, height]: [u32; 2],
        rgba: &[u8],
        msdf: bool,
        half: Option<&[u8]>,
    ) -> GpuTexture {
        let views = if msdf { SpriteViews::SrgbOnly } else { views };
        let size = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some(if rgba.is_empty() { "MIR tile plane" } else { "MIR Sprite texture" }),
            size,
            mip_level_count: 1 + u32::from(half.is_some()),
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: if msdf { wgpu::TextureFormat::Rgba8Unorm } else { wgpu::TextureFormat::Rgba8UnormSrgb },
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: views.formats(),
        });
        // A reserved streamed slot receives pixels only on first visibility.
        if !rgba.is_empty() {
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                rgba,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(width * 4),
                    rows_per_image: Some(height),
                },
                size,
            );
        }
        if let Some(bytes) = half {
            let width = (width / 2).max(1);
            queue.write_texture(
                wgpu::TexelCopyTextureInfo { texture: &texture, mip_level: 1, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
                bytes,
                wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(width * 4), rows_per_image: Some((height / 2).max(1)) },
                wgpu::Extent3d { width, height: (height / 2).max(1), depth_or_array_layers: 1 },
            );
        }
        let view = texture.create_view(&Default::default());
        let parameter_view = match views {
            SpriteViews::SrgbAndLinear => texture.create_view(&wgpu::TextureViewDescriptor {
                format: Some(wgpu::TextureFormat::Rgba8Unorm),
                ..Default::default()
            }),
            SpriteViews::SrgbOnly => view.clone(),
        };
        let bind = |sampler| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("MIR Sprite texture"),
                layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::TextureView(&parameter_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: wgpu::BindingResource::TextureView(&parameter_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 4,
                        resource: wgpu::BindingResource::TextureView(&view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 5,
                        resource: wgpu::BindingResource::TextureView(&parameter_view),
                    },
                ],
            })
        };
        GpuTexture {
            #[cfg(not(target_arch = "wasm32"))]
            storage: texture,
            quality: None,
            bind_group: bind(sampler),
            smooth_bind_group: smooth_sampler.map(bind),
            dimensions: [width, height],
            view,
            parameter_view,
            pixels: u64::from(width) * u64::from(height),
        }
    }
    /// GPU time spent in the last camera effect passes, excluding world drawing and other
    /// filters. Zero when profiling is supported and the rendered view had neutral effects.
    #[cfg(all(feature = "post-fx", not(target_arch = "wasm32")))]
    pub fn camera_effect_gpu_ms(&mut self) -> Result<Option<f64>, String> {
        if self.presented_frames == 0 {
            return Ok(None);
        }
        match &mut self.camera_effect_timer {
            Some(_) if self.last_camera_effects.is_neutral() => Ok(Some(0.)),
            Some(timer) => timer.milliseconds(&self.device, &self.queue),
            None => Ok(None),
        }
    }

    /// Logical size in bytes of full-resolution transient color targets currently reserved
    /// by post-processing, excluding quarter-resolution bloom targets and driver overhead.
    #[cfg(feature = "post-fx")]
    pub fn full_resolution_filter_bytes(&self) -> u64 {
        self.filters.as_ref().map_or(0, filters::Filters::full_pixels)
            * u64::from(self.config.format.block_copy_size(None).unwrap_or(0))
    }

    /// Decodes and uploads a PNG texture under `id`; does nothing if `id` is already loaded.
    ///
    /// Fails when the PNG is invalid or the texture count or pixel budget would be exceeded.
    pub fn set_texture(&mut self, id: Uuid, bytes: &[u8]) -> Result<(), String> {
        if self.textures.contains_key(&id) {
            return Ok(());
        }
        let decoded = crate::texture::decode_png(bytes)?;
        let pixels = u64::from(decoded.width) * u64::from(decoded.height);
        if self.gpu_textures() >= crate::texture::MAX_TEXTURES
            || self.gpu_pixels() + pixels > crate::texture::MAX_TEXTURE_PIXELS
        {
            return Err("GPU texture budget exceeded".into());
        }
        self.install_sprite(id, &decoded);
        Ok(())
    }

    fn install_sprite(&mut self, id: Uuid, decoded: &crate::texture::DecodedTexture) {
        self.occluders.regions.upload(id, decoded.width, decoded.height, &decoded.rgba);
        self.silhouettes.insert(
            id,
            crate::effects::alpha_outline(decoded.width, decoded.height, &decoded.rgba),
        );
        self.textures.insert(id, self.upload_sprite(decoded));
    }
    /// Textures and atlas pages resident on the GPU.
    fn gpu_textures(&self) -> usize {
        self.textures.len() + self.pages.len() + self.textures.values().filter(|t| t.quality.is_some()).count()
    }
    /// Pixels of the textures and atlas pages resident on the GPU.
    fn gpu_pixels(&self) -> u64 {
        self.textures.values().chain(&self.pages).map(|texture| texture.pixels).sum()
    }
    fn load_atlas(&mut self, game: &crate::package::GamePackage) -> Result<(), String> {
        self.set_atlas(&game.atlas, &game.project.textures)
    }
    /// Replaces the atlas pages with `atlas` and prepares shadow outlines for every packed
    /// texture from its own pixels, as if it had been loaded alone. `textures` is the
    /// project's texture metadata. The browser player calls this with the package's atlas.
    pub fn set_atlas(
        &mut self,
        atlas: &crate::package::TextureAtlas,
        textures: &BTreeMap<Uuid, crate::texture::TextureAsset>,
    ) -> Result<(), String> {
        atlas.validate(textures)?;
        self.pages.clear();
        for id in std::mem::take(&mut self.placements).into_keys() {
            self.silhouettes.remove(&id);
        }
        // A packed id must not keep a standalone upload from an earlier game.
        self.textures.retain(|id, _| !atlas.placements.contains_key(id));
        let mut decoded = Vec::with_capacity(atlas.pages.len());
        for page in 0..atlas.pages.len() {
            let image = atlas.decode_page(page)?;
            let pixels = u64::from(image.width) * u64::from(image.height);
            if self.gpu_textures() >= crate::texture::MAX_TEXTURES
                || self.gpu_pixels() + pixels > crate::texture::MAX_TEXTURE_PIXELS
            {
                return Err("GPU texture budget exceeded by atlas pages".into());
            }
            self.pages.push(self.upload_sprite(&image));
            decoded.push(image);
        }
        for (&id, placement) in &atlas.placements {
            let texture = textures.get(&id).ok_or("Missing texture metadata")?;
            let page = &decoded[placement.page as usize];
            let image = atlas.crop(id, texture, page)?;
            self.occluders.regions.upload(id, image.width, image.height, &image.rgba);
            self.silhouettes.insert(
                id,
                crate::effects::alpha_outline(image.width, image.height, &image.rgba),
            );
            self.placements.insert(
                id,
                draw_list::Placed {
                    page: placement.page,
                    origin: [placement.x, placement.y],
                    page_size: [page.width, page.height],
                    size: [image.width, image.height],
                },
            );
        }
        Ok(())
    }
    /// Where texture `id` lives on the GPU: its own texture or a slot on an atlas page.
    /// A texture uploaded on its own wins over a stale slot of an earlier game.
    fn texture_info(&self, id: Uuid) -> Option<draw_list::TextureInfo> {
        if let Some(texture) = self.textures.get(&id) {
            return Some(draw_list::TextureInfo { size: texture.dimensions, placed: None });
        }
        self.placements.get(&id).map(|placed| draw_list::TextureInfo {
            size: placed.size,
            placed: Some(*placed),
        })
    }
    /// Drops every uploaded texture whose id is not in `ids`, with its derived material maps.
    pub fn retain_textures(&mut self, ids: &[Uuid]) {
        self.placements.retain(|id, _| ids.contains(id));
        if self.placements.is_empty() {
            self.pages.clear();
        }
        self.textures.retain(|id, _| ids.contains(id));
        self.silhouettes.retain(|id, _| ids.contains(id));
        self.occluders.regions.retain(ids);
        self.material_maps.retain(|(base, maps, _), _| {
            maps.iter().flatten().all(|id| ids.contains(id)) && base.is_none_or(|id| ids.contains(&id))
        });
    }

    fn prepare_material_maps(&mut self, scene: &Scene) {
        for (base, maps) in scene.entities.iter().filter_map(|entity| {
            let visual = entity.visual.as_ref()?;
            Some((visual.texture, visual.material?.all_maps()))
        }) {
            self.prepare_material_map(base, maps, scene.smooth_sprites);
        }
    }

    fn preload_material_maps(&mut self, project: &crate::Project) {
        for scene in project.scenes() {
            for entity in scene.entities.iter().chain(project.prefabs.values().flat_map(|prefab| &prefab.entities)) {
                let Some(visual) = &entity.visual else { continue };
                let shared = visual.material_asset.and_then(|id| project.settings.materials.get(&id));
                let surface = visual.material.or(shared.map(|asset| asset.surface));
                let Some(maps) = surface.map(|surface| surface.all_maps()) else { continue };
                if maps.iter().all(Option::is_none) { continue; }
                let base = visual.texture.or_else(|| shared.and_then(|asset| asset.texture));
                self.prepare_material_map(base, maps, scene.smooth_sprites);
                for texture in visual.animation.iter().flat_map(|clip| clip.textures())
                    .chain(entity.animation(project).into_iter().flat_map(|set| set.textures()))
                    .chain(entity.motion_clips().into_iter().flat_map(|clips| clips.textures().copied()))
                {
                    self.prepare_material_map(Some(texture), maps, scene.smooth_sprites);
                }
            }
        }
    }

    fn prepare_material_map(&mut self, base: Option<Uuid>, maps: [Option<Uuid>; 4], smooth: bool) {
        if maps.iter().all(Option::is_none) { return; }
        let get = |id: Option<Uuid>| match id {
            Some(id) => self.textures.get(&id),
            None => Some(&self.white),
        };
        let [Some(parameters), Some(normal), Some(extra), Some(height)] = maps.map(get) else { return };
        let diffuse = match base {
            Some(id) => {
                let Some(texture) = self.textures.get(&id) else { return };
                texture
            }
            None => &self.white,
        };
        self.material_maps.entry((base, maps, smooth)).or_insert_with(|| {
            self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("Sprite material maps"),
                layout: &self.texture_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0, resource: wgpu::BindingResource::TextureView(&diffuse.view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1, resource: wgpu::BindingResource::Sampler(
                            if smooth { &self.transport_sampler } else { &self.sampler }
                        ),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2, resource: wgpu::BindingResource::TextureView(&parameters.parameter_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3, resource: wgpu::BindingResource::TextureView(&normal.parameter_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 4, resource: wgpu::BindingResource::TextureView(&extra.view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 5, resource: wgpu::BindingResource::TextureView(&height.parameter_view),
                    },
                ],
            })
        });
    }
    // Metal shared buffers can accept a direct CPU copy only when the queue has
    // no pending writes or submissions using them. Never wait for a busy buffer.
    fn try_shared_upload(&self, buffer: &wgpu::Buffer, bytes: &[u8]) -> bool {
        #[cfg(all(feature = "zero-alloc", target_os = "macos"))]
        if buffer.usage().contains(wgpu::BufferUsages::MAP_WRITE) {
            return self.queue.try_write_idle_buffer(buffer, bytes);
        }
        let _ = (buffer, bytes);
        false
    }

    fn create_quad_buffer(device: &wgpu::Device, size: u64, shared: bool, storage: bool) -> wgpu::Buffer {
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("MIR scene quads"),
            size,
            usage: wgpu::BufferUsages::VERTEX
                | wgpu::BufferUsages::COPY_DST
                | if storage { wgpu::BufferUsages::STORAGE } else { wgpu::BufferUsages::empty() }
                | if shared { wgpu::BufferUsages::MAP_WRITE } else { wgpu::BufferUsages::empty() },
            mapped_at_creation: shared,
        });
        if shared {
            buffer.unmap();
        }
        buffer
    }

    /// Makes room for `count` quads in the instance buffer and both CPU lists. A package
    /// reserves its exact need at load; a frame that outgrows the buffer (editor, browser,
    /// or a package past its reservation) doubles it, so growth reallocates rarely.
    fn prepare_quads(&mut self, count: usize, frame: bool) -> Result<(), String> {
        let current = self.quads.size() as usize / std::mem::size_of::<Quad>();
        if count <= current {
            return Ok(());
        }
        // Doubling never asks for more than the device allows; the exact need is checked below.
        let limit = (self.device.limits().max_buffer_size / std::mem::size_of::<Quad>() as u64)
            .min(u32::MAX as u64) as usize;
        let count = if frame {
            count.max(current.saturating_mul(2).max(64).min(limit))
        } else {
            count
        };
        let bytes = count
            .checked_mul(std::mem::size_of::<Quad>())
            .ok_or("Too many render quads")? as u64;
        if bytes > self.device.limits().max_buffer_size || count > u32::MAX as usize {
            return Err("Scene geometry exceeds this GPU's vertex buffer limit".into());
        }
        {
            self.draw.quads
                .try_reserve_exact(count.saturating_sub(self.draw.quads.len()))
                .map_err(|e| e.to_string())?;
            self.uploaded_quads.clear();
            self.uploaded_quads
                .try_reserve_exact(count)
                .map_err(|e| e.to_string())?;
            let shared = self.quads.usage().contains(wgpu::BufferUsages::MAP_WRITE);
            self.quads = Self::create_quad_buffer(&self.device, bytes, shared, self.visibility.is_some());
            self.alternate_quads = self.alternate_quads.is_some().then(|| Self::create_quad_buffer(&self.device, bytes, true, false));
        }
        Ok(())
    }
    /// Prepares rendering for a game package and uploads all of its render textures.
    pub fn load_textures(&mut self, game: &crate::package::GamePackage) -> Result<(), String> {
        self.load_textures_with_quality(game, &[])
    }

    /// Opt in selected standalone images before their first upload. Atlas slots and
    /// already-resident textures retain their existing representation.
    pub fn load_textures_with_quality(
        &mut self,
        game: &crate::package::GamePackage,
        quality: &[Uuid],
    ) -> Result<(), String> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.tile_stream = None;
        }
        self.prepare_game_rendering(game, true)?;
        self.load_atlas(game)?;
        for id in game.project.render_texture_ids() {
            if game.atlas.placements.contains_key(&id) {
                continue;
            }
            let bytes = game.texture_bytes(id)?;
            if quality.contains(&id) && self.texture_info(id).is_none() {
                self.set_quality_texture(id, &bytes)?;
            } else {
                self.set_texture(id, &bytes)?;
            }
        }
        self.occluders.regions.prepare(&game.project);
        self.preload_material_maps(&game.project);
        #[cfg(all(feature = "zero-alloc", not(target_arch = "wasm32")))]
        if self.surface.is_none() {
            // Offscreen players also need a capacity-based upload pool: a warmup
            // with a small particle count cannot establish the maximum write size.
            self.wait_for_gpu();
            self.reserve_render_resources(game.project.scenes().any(|scene| scene.graphics.gi || scene.graphics.ao))?;
        }
        Ok(())
    }

    /// Replace the UI font database with decoded package fonts in preference order.
    /// An empty list restores the platform font stack used by legacy projects.
    pub fn set_ui_fonts(&mut self, fonts: Vec<Vec<u8>>) -> Result<(), String> {
        self.ui_fonts = crate::ui_raster::GameFonts::new(fonts)?;
        self.msdf_uploads = 0;
        self.controls.clear();
        Ok(())
    }

    /// Install the optional build-time atlas pages in the current packaged font order.
    pub fn set_ui_msdf(&mut self, pages: &[Option<crate::ui_msdf::Atlas>]) -> Result<(), String> {
        if let Some(fonts) = self.ui_fonts.as_mut() {
            fonts.set_pages(pages)?;
            if fonts.has_msdf() && self.adapter_backend != wgpu::Backend::Dx12 {
                self.primitives.msdf.ensure(&self.device, &self.primitive_layout, self.config.format,
                    self.blend_modes | blend_bit(crate::BlendMode::Alpha));
            }
        } else if !pages.is_empty() {
            return Err("MSDF pages require packaged fonts".into());
        }
        self.controls.clear();
        self.msdf_uploads = 0;
        Ok(())
    }

    /// Cache memory and uploads of distance-field captions; base game bitmap captions excluded.
    pub fn ui_msdf_stats(&self) -> UiMsdfStats {
        UiMsdfStats {
            atlas_bytes: self.ui_fonts.as_ref().map_or(0, crate::ui_raster::GameFonts::msdf_bytes),
            caption_texture_bytes: self.controls.values().map(control_texture::ControlTextures::msdf_bytes).sum(),
            caption_uploads: self.msdf_uploads,
        }
    }

    /// Stage a development package on the existing presentation device and commit
    /// only after all fallible resource preparation succeeds. The native surface
    /// (including its configured swapchain) is never recreated or reconfigured.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn replace_development_package(
        &mut self,
        game: &crate::package::GamePackage,
        runtime: &crate::runtime::Runtime,
        view: &View,
        baseline: bool,
    ) -> Result<(), String> {
        if self.surface.is_none() || self.is_device_lost() {
            return Err("Development presentation surface is unavailable".into());
        }
        let mut staged = self.stage_development_renderer()?;
        staged.set_distance_shadow_mode(self.distance_mode);
        staged.set_radiance_cascade_quality(self.radiance_quality);
        staged.set_material_programs_enabled(!baseline);
        staged.load_streamed_textures(game)?;
        #[cfg(feature = "shader-hot-reload")]
        self.restore_development_overrides(&mut staged, &game.project)?;
        // Reuse the one configured surface; DXGI and CAMetalLayer must not have
        // competing swapchains/layers for the same native window. Preparation
        // renders to scratch targets, not the visible surface.
        self.wait_for_gpu();
        staged.offscreen_view = None;
        staged.offscreen = None;
        staged.surface = self.surface.take();
        staged.prepare_frame_reuse();
        if let Err(error) = staged.prepare_deployment(runtime, view, baseline) {
            self.surface = staged.surface.take();
            return Err(error);
        }
        staged.presented_frames = self.presented_frames;
        *self = staged;
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn stage_development_renderer(&self) -> Result<Self, String> {
        // Active shader overrides must be revalidated against the new package.
        #[cfg(feature = "shader-hot-reload")]
        let previous = self.shader_overrides.is_none().then_some(self);
        #[cfg(not(feature = "shader-hot-reload"))]
        let previous = Some(self);
        #[cfg(feature = "render-profiling")]
        let bindless_requested = self.bindless_requested;
        #[cfg(not(feature = "render-profiling"))]
        let bindless_requested = self.bindless.is_some();
        pollster::block_on(Self::from_device(
            RenderSurface {
                surface: None,
                config: self.config.clone(),
                canvas_config: self.canvas_config.clone(),
            },
            self.device.clone(), self.queue.clone(), self.device_lost.clone(),
            (self.adapter_name.clone(), self.adapter_backend, self.sprite_views),
            DeviceRenderOptions {
                windowed: self.surface.is_some(),
                timing: self.timing_mode,
                enable_visibility: self.visibility.is_some(),
                distance_field_supported: self.distance_field_supported,
                radiance_supported: self.radiance_supported,
                bindless_requested,
                bindless_slots: self.bindless.as_ref().map(bindless::Bindless::slots),
            },
            previous,
        ))
    }

    /// Prepare native Play and exported games, staging tile-only textures for the visible chunks.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn load_streamed_textures(
        &mut self,
        game: &crate::package::GamePackage,
    ) -> Result<(), String> {
        if !game.project.settings.two_dimensional
            || game.project.scenes().all(|scene| scene.tiles.is_empty())
        {
            return self.load_textures(game);
        }
        let (sprites, mut tiles) = game.project.render_texture_sets();
        // Packed tiles are resident on their atlas pages, so only the rest stream.
        tiles.retain(|id| !game.atlas.placements.contains_key(id));
        let stream = tile_stream::TileStream::new(game, tiles)?;
        self.prepare_game_rendering(game, false)?;
        self.load_atlas(game)?;
        for id in sprites {
            if game.atlas.placements.contains_key(&id) {
                continue;
            }
            self.set_texture(id, &game.texture_bytes(id)?)?;
        }
        stream.validate_plane_budget(
            self.gpu_textures(), self.gpu_pixels(), self.device.limits().max_texture_dimension_2d,
            |id| self.textures.contains_key(&id),
        )?;
        for (id, dimensions, outline) in stream.plane_slots() {
            // Wgpu clears partially written textures on demand. Initialize
            // split-copy destinations now using the still-empty CPU scratch.
            let [width, height] = dimensions;
            let padded = (width * 4).next_multiple_of(256) as usize * height as usize;
            let blank = if padded > UPLOAD_CHUNK && !direct_tile_upload(self.adapter_backend) {
                stream.zero_plane(width as usize * height as usize * 4)
            } else {
                &[]
            };
            let texture = Self::upload_texture(
                &self.device, &self.queue,
                TextureBinding {
                    layout: &self.texture_layout, views: self.sprite_views,
                    sampler: &self.sampler, smooth_sampler: Some(&self.transport_sampler),
                },
                dimensions, blank, false,
            );
            self.textures.insert(id, texture);
            self.silhouettes.insert(id, outline.iter().copied().map(glam::Vec2::from_array).collect());
        }
        self.occluders.regions.prepare(&game.project);
        self.preload_material_maps(&game.project);
        self.tile_stream = Some(stream);
        #[cfg(feature = "zero-alloc")]
        if self.surface.is_none() && self.tile_stream.as_ref().is_some_and(|s| s.uses_planes()) {
            self.queue.submit([]);
            self.wait_for_gpu();
            self.reserve_render_resources(game.project.scenes().any(|s| s.graphics.gi || s.graphics.ao))?;
        }
        Ok(())
    }

    /// Returns shadow diagnostics for the last view.
    pub fn shadow_stats(&self) -> ShadowStats { self.shadow_stats }

    /// Draw calls and quads of the last rendered frame.
    pub fn last_frame_stats(&self) -> FrameStats {
        self.frame_stats
    }

    /// Returns tile streaming metrics when textures were loaded with streaming.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn tile_stream_metrics(&self) -> Option<TileStreamMetrics> {
        self.tile_stream.as_ref().map(|stream| stream.metrics)
    }

    /// Cancel pending tile requests and wait for any in-flight PNG decode to finish.
    ///
    /// Call before ending the allocation audit. Returns true if a worker was joined,
    /// false if none was running or it was already joined, and an error if it panicked.
    /// Tiles remain available through synchronous decoding until the next package load.
    #[cfg(all(feature = "render-allocation-audit", not(target_arch = "wasm32")))]
    pub fn shutdown_tile_prefetch(&mut self) -> Result<bool, &'static str> {
        match &mut self.tile_stream {
            Some(stream) => stream.shutdown_prefetch(),
            None => Ok(false),
        }
    }

    // Fixed capacity for the runtime HUD, collision wires and particle pool.
    const EXTRA_RENDER_ROWS: usize = crate::authoring::GameOptions::PANEL_ELEMENTS
        + crate::authoring::GameOptions::GRAPHICS_API_ELEMENTS
        + crate::runtime::debug::HUD_ELEMENTS
        + crate::runtime::debug::MAX_WIRES
        + 512;
    const EXTRA_DRAW_SLOTS: usize = Self::EXTRA_RENDER_ROWS + 4;

    /// Sets the active 2D light budget for an authored preview or a game.
    /// Reserves CPU shadow storage for the maximum configured active light count.
    pub fn set_light_limit(&mut self, limit: usize) -> Result<(), String> {
        if limit > MAX_LIGHT_LIMIT {
            return Err(format!("2D light limit must be 0 to {MAX_LIGHT_LIMIT}"));
        }
        self.light_limit = limit;
        while self.light_maps.len() < limit {
            self.light_maps.push(crate::effects::ShadowMap {
                depths: Vec::with_capacity(SHADOW_SAMPLES),
                blockers: Vec::with_capacity(SHADOW_SAMPLES),
                ..Default::default()
            });
        }
        self.last_shadow.reserve((SHADOW_SAMPLES * limit).saturating_sub(self.last_shadow.len()));
        self.last_lamps = None;
        self.last_shadow.clear();
        self.last_shadow_valid.fill(false);
        self.surface_image_valid = false;
        self.presented_solid_frame = None;
        Ok(())
    }

    fn prepare_game_rendering(
        &mut self,
        game: &crate::package::GamePackage,
        all_tiles: bool,
    ) -> Result<(), String> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.caption_hints = caption_hints::collect(&game.project);
        }
        #[cfg(all(target_os = "macos", feature = "zero-alloc"))]
        { self.first_draws = first_draw::Deployment::new(&game.project); }
        self.set_light_limit(game.project.settings.light_limit)?;
        self.set_ui_fonts(game.ui_font_bytes()?)?;
        self.set_ui_msdf(&game.ui_msdf)?;
        self.preload_paths(&game.project)?;
        if game.project.settings.two_dimensional && [
            crate::effects::GraphicsEffect::Gi, crate::effects::GraphicsEffect::Ao,
        ].into_iter().any(|effect| crate::package::any_toggleable_graphics_effect(&game.project, effect)) {
            self.prepare_transport();
        }
        #[cfg(feature = "post-fx")]
        self.prepare_post_filters(&game.project)?;
        self.camera_targets.clear();
        // Explicit secondary views may become active through additive scenes. Reserve
        // the bounded composition targets before deployment instead of growing on a tick.
        let camera_count = game.project.scenes().map(|scene| {
            scene.entities.iter().filter(|entity| entity.camera.is_some()).count()
        }).sum::<usize>();
        let uses_captures = crate::package::any_visual(&game.project, |visual| visual.viewport_texture.is_some());
        let uses_overlays = camera_count > 1 && game.project.scenes().any(|scene| {
            scene.entities.iter().any(|entity| entity.camera
                .is_some_and(|camera| camera.framing.viewport.is_some()))
        });
        if uses_captures || uses_overlays {
            self.ensure_camera_targets(camera_count.clamp(1, crate::camera::MAX_SCREEN_CAMERAS))?;
        }
        let extras = Self::EXTRA_RENDER_ROWS;
        let mut quads = 0;
        let mut draws = 0;
        let mut max_entities = 0;
        let mut particle_slots = 0;
        let max_body_shape_pieces = game.project.scenes().flat_map(|scene| &scene.entities)
            .chain(game.project.prefabs.values().filter(|p| p.spawnable()).flat_map(|p| &p.entities))
            .filter(|entity| entity.body.is_some())
            .filter_map(|entity| entity.visual.as_ref())
            .map(|v| v.shape.planar_wall_count())
            .max().unwrap_or(0);
        let mut planar_wall_capacity = 0;
        for slot in &mut self.material_pipelines {
            slot.resident = false;
        }
        // Build the blend modes the game uses before its first frame, so the frames
        // themselves create no pipelines.
        self.blend_modes = 0;
        crate::package::any_visual(&game.project, |visual| {
            self.blend_modes |= blend_bit(visual.blend);
            false
        });
        if game.project.settings.two_dimensional && self.material_programs_enabled {
            self.prepare_prefab_materials(&game.project)?;
        }
        let needs = PipelineNeeds::package(&game.project);
        self.primitives.prepare_world(
            &self.device, &self.primitive_layout, self.config.format, needs, self.parallel_pipelines,
        );
        if needs.water && self.reflection.is_none() {
            self.reflection = Some(self.create_reflection());
        }
        if needs.overlays || (needs.controls && inline_desktop_controls(self.adapter_backend)) {
            self.overlays.get_or_insert_with(|| OverlayPipelines::new(
                &self.device, self.config.format, self.adapter_backend, SCANLINES_SHADER, None,
            ));
        }
        // Packaged captions go through fs_game_hud. Editor previews may also
        // draw them into the world and prepare their own mode on demand.
        if self.adapter_backend != wgpu::Backend::Dx12
            && self.ui_fonts.as_ref().is_some_and(crate::ui_raster::GameFonts::has_msdf)
        {
            self.primitives.msdf.ensure(&self.device, &self.primitive_layout, self.config.format, self.blend_modes);
        }
        let per_entity = if crate::package::any_visual(&game.project, crate::Visual::is_sliced) {
            9
        } else {
            6
        };
        // The largest geometry may appear in a persistent or spawned row. Keep the
        // legacy sprite reserve for ordinary authored rows instead of multiplying the
        // whole scene's row count by a single complex polygon's quad count.
        let mut max_planar_extra = 0;
        crate::package::any_visual(&game.project, |visual| {
            max_planar_extra = max_planar_extra.max(
                visual.shape.planar_quad_count().saturating_sub(per_entity),
            );
            false
        });
        #[cfg(not(target_arch = "wasm32"))]
        let mut has_controls = false;
        for authored in game.project.scenes() {
            let resolved = if game.project.settings.materials.is_empty() {
                None
            } else {
                let mut scene = authored.clone();
                scene.bake_materials(&game.project.settings.materials)?;
                Some(scene)
            };
            let scene = resolved.as_ref().unwrap_or(authored);
            if game.project.settings.two_dimensional {
                self.prepare_materials(scene, &View::default());
                for slot in &mut self.material_pipelines {
                    slot.resident |= slot.used;
                }
            }
            let pooled_entities =
                crate::gameplay::validate_scene(scene, game.project.settings.max_entities)?;
            // Every world reserves rows for spawnable prefab instances, the scenes it may
            // open additively and the persistent entities.
            let scene_entities =
                crate::scene_graph::world_capacity(&game.project, scene).rows() + pooled_entities;
            if max_body_shape_pieces > 0 {
                let authored_extra = scene.entities.iter().filter(|e| e.body.is_some())
                    .filter_map(|e| e.visual.as_ref())
                    .map(|v| v.shape.planar_wall_count().saturating_sub(1)).sum::<usize>();
                let reserved_extra = (scene_entities - scene.entities.len())
                    .saturating_mul(max_body_shape_pieces.saturating_sub(1));
                planar_wall_capacity = planar_wall_capacity.max(
                    scene_entities.saturating_add(authored_extra)
                        .saturating_add(reserved_extra).saturating_add(scene.tiles.len()),
                );
            }
            max_entities = max_entities.max(scene_entities);
            particle_slots = particle_slots.max(scene.entities.iter()
                .filter_map(|entity| entity.emitter.as_ref()?.system.as_ref())
                .map(|system| usize::from(system.capacity))
                .sum::<usize>());
            let tiles = if all_tiles { scene.tiles.len() } else { 0 };
            let authored_shape_extra = scene.entities.iter().filter_map(|e| e.visual.as_ref())
                .map(|v| v.shape.planar_quad_count().saturating_sub(per_entity))
                .sum::<usize>();
            let reserved_shape_extra = (scene_entities - scene.entities.len())
                .saturating_mul(max_planar_extra);
            quads = quads.max(scene_entities * per_entity + tiles + authored_shape_extra + reserved_shape_extra);
            draws = draws.max(scene_entities + tiles);
            #[cfg(not(target_arch = "wasm32"))]
            {
                has_controls = has_controls
                    || scene
                        .entities
                        .iter()
                        .any(|entity| entity.ui.is_some() || entity.goal_rule().is_some());
            }
        }
        if planar_wall_capacity > 0 {
            self.occluders.reserve_planar_walls(planar_wall_capacity)?;
        }
        // The slack is the former 4096 + 3072 vertices of headroom, in quads.
        self.prepare_quads(quads + extras + 683 + 512 + particle_slots + self.light_limit.saturating_sub(DEFAULT_LIGHT_LIMIT), false)?;
        let draw_capacity = draws + Self::EXTRA_DRAW_SLOTS + particle_slots;
        if let Some(visibility) = &mut self.visibility {
            visibility.reserve(&self.device, &self.camera, &self.quads, draw_capacity);
        }
        self.transforms.reserve_entities(max_entities + extras);
        self.world_draws[0].prepare_package(draw_capacity);
        self.world_draws[1].prepare_package(if needs.water { draw_capacity } else { 0 });
        self.hud_draws.prepare_package(max_entities + extras);
        self.controls.clear();
        // Packaged native zero-allocation games can change draw ranges long
        // after loading (goal captions, spawned entities, scene transitions).
        // A briefly stable list must not trigger late bundle compilation.
        // Native deployment still explicitly preloads resident bundles before
        // presentation; unpreloaded lists are recorded directly during play.
        self.bundle_compilation = if cfg!(all(feature = "zero-alloc", not(target_arch = "wasm32")))
            || particle_slots != 0
        {
            draw_bundle::Compilation::Resident
        } else {
            draw_bundle::Compilation::Adaptive
        };
        self.draw.order
            .try_reserve_exact(draw_capacity.saturating_sub(self.draw.order.len()))
            .map_err(|e| e.to_string())?;
        self.draw.keys
            .try_reserve_exact(draw_capacity.saturating_sub(self.draw.keys.len()))
            .map_err(|e| e.to_string())?;
        self.draw.batches
            .try_reserve_exact(draw_capacity.saturating_sub(self.draw.batches.len()))
            .map_err(|e| e.to_string())?;
        #[cfg(not(target_arch = "wasm32"))]
        if has_controls {
            if self.ui_fonts.is_none() {
                crate::ui_raster::prepare_fonts();
            }
            if game.project.settings.two_dimensional {
                // Goal labels can enter the presentation long after their scene's first frame.
                // Share one bounded caption budget across every authored scene.
                let mut remaining = 4 * 1024 * 1024;
                for scene in game.project.scenes() {
                    self.preload_goal_captions(scene, &mut remaining);
                }
            }
        }
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn preload_goal_captions(&mut self, scene: &Scene, remaining: &mut usize) {
        let labels: std::collections::BTreeSet<_> = scene
            .entities
            .iter()
            .filter_map(|entity| entity.goal_rule()?.victory_label)
            .collect();
        if labels.is_empty() {
            return;
        }

        let mut view = View::default();
        if let Some((_, camera)) = scene.game_camera() {
            view.zoom = camera.zoom;
            view.framing = camera.framing;
        } else if let Some(camera) = scene.player_camera
            && scene
                .entities
                .iter()
                .any(|entity| entity.player_controller.is_some())
        {
            view.zoom = camera.zoom;
        }
        let projection = view.matrix_for_size(self.config.width, self.config.height);
        let matrices = scene.world_matrices();
        // Bound the cost of captions that may never be shown in this play session.
        for entity in scene
            .entities
            .iter()
            .filter(|entity| labels.contains(&entity.id))
        {
            let (Some(ui), Some(visual)) = (&entity.ui, &entity.visual) else {
                continue;
            };
            let matrix = matrices[&entity.id]
                * Mat4::from_translation(visual.pivot_offset())
                * Mat4::from_scale(Vec3::from(visual.size));
            let size = self.control_size(ui, projection * matrix);
            let bytes = self.control_texture_budget(ui, size);
            if bytes <= *remaining {
                // A goal label is absent from the runtime transforms until the goal is
                // reached. Transient textures would be pruned on the first hidden frame.
                self.cache_control_texture(entity.id, ui, visual.color, size, true);
                *remaining -= bytes;
            }
        }
    }

    #[cfg(all(test, not(target_arch = "wasm32")))]
    fn prepare_streamed_tiles(&mut self, scene: &Scene, view: &View) -> Result<Option<Vec<bool>>, FrameError> {
        self.stage_visible_tiles(scene, view,
            #[cfg(all(target_os = "macos", feature = "zero-alloc"))]
            None,
        )
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn stage_visible_tiles(
        &mut self,
        scene: &Scene,
        view: &View,
        #[cfg(all(target_os = "macos", feature = "zero-alloc"))]
        first_draw: Option<&mut Option<wgpu::hal::metal::DrawScope>>,
    ) -> Result<Option<Vec<bool>>, FrameError> {
        let resident_pixels = self.gpu_pixels();
        let resident_textures = self.gpu_textures();
        let Some(stream) = self.tile_stream.as_mut() else {
            return Ok(None);
        };
        let aspect = self.config.width as f32 / self.config.height as f32;
        let plan = stream.plan(scene, view, aspect);
        #[cfg(all(target_os = "macos", feature = "zero-alloc"))]
        if let Some(scope) = first_draw && scope.is_none() && stream.has_unloaded_plane(&plan.required) {
            *scope = self.first_draws.activate(scene, view, true);
        }
        if stream.resident_pngs() {
            if let Some(&id) = plan.required.iter().find(|id| !self.textures.contains_key(*id)) {
                stream.cancel_plan(plan);
                return Err(FrameError::Tile(id, "Cannot load tile PNG"));
            }
        } else if stream.uses_planes() {
            let batch = stream.upload_batch;
            let mut writes = 0;
            let result = stream.fill_planes(&plan.required, |id, rgba| {
                let slot = self.textures.get(&id).ok_or("Missing reserved tile texture")?;
                let [width, height] = slot.dimensions;
                // Bound each padded copy by the vendored upload pool's 1 MiB limit.
                let row = width * 4;
                let rows = if direct_tile_upload(self.adapter_backend) {
                    height
                } else {
                    UPLOAD_CHUNK as u32 / row.next_multiple_of(256)
                };
                for (i, chunk) in rgba.chunks((rows * row) as usize).enumerate() {
                    if writes == batch {
                        self.queue.submit([]);
                        let _ = self.device.poll(wgpu::Maintain::Wait);
                        writes = 0;
                    }
                    let y = i as u32 * rows;
                    let mut copy = slot.storage.as_image_copy();
                    copy.origin.y = y;
                    self.queue.write_texture(
                        copy, chunk,
                        wgpu::TexelCopyBufferLayout {
                            offset: 0, bytes_per_row: Some(row), rows_per_image: None,
                        },
                        wgpu::Extent3d { width, height: rows.min(height - y), depth_or_array_layers: 1 },
                    );
                    writes += 1;
                }
                Ok(())
            });
            if let Err((id, message)) = result {
                stream.cancel_plan(plan);
                return Err(FrameError::Tile(id, message));
            }
        }
        if stream.uses_planes() || stream.resident_pngs() {
            let active = plan.required.iter().map(|id| self.textures[id].pixels).sum();
            let reserved = self.textures.iter().filter(|(id, _)| stream.manages(**id))
                .map(|(_, texture)| texture.pixels).sum();
            stream.publish(&plan, active, reserved);
            return Ok(Some(stream.recycle_plan(plan)));
        }
        let mut staged = Vec::new();
        let mut staging_pixels = resident_pixels;
        let mut peak_managed = self
            .textures
            .iter()
            .filter(|(id, _)| stream.manages(**id))
            .map(|(_, gpu)| gpu.pixels)
            .sum::<u64>();
        for &id in &plan.required {
            if self.textures.contains_key(&id) {
                continue;
            }
            let decoded = stream.decode(id)?;
            let pixels = u64::from(decoded.width) * u64::from(decoded.height);
            if staging_pixels + pixels > crate::texture::MAX_TEXTURE_PIXELS
                || resident_textures + staged.len() >= crate::texture::MAX_TEXTURES
            {
                return Err("GPU texture budget exceeded while staging tile chunks".into());
            }
            staging_pixels += pixels;
            peak_managed += pixels;
            let silhouette =
                crate::effects::alpha_outline(decoded.width, decoded.height, &decoded.rgba);
            let texture = Self::upload_texture(
                &self.device,
                &self.queue,
                TextureBinding {
                    layout: &self.texture_layout,
                    views: self.sprite_views,
                    sampler: &self.sampler,
                    smooth_sampler: Some(&self.transport_sampler),
                },
                [decoded.width, decoded.height],
                &decoded.rgba,
                false,
            );
            staged.push((id, texture, silhouette));
        }
        // Publish all the new resources before releasing any of the previous frame's tiles.
        for (id, texture, silhouette) in staged {
            self.textures.insert(id, texture);
            self.silhouettes.insert(id, silhouette);
        }
        let keep = |id: &Uuid| !stream.manages(*id) || plan.required.binary_search(id).is_ok();
        self.textures.retain(|id, _| keep(id));
        self.silhouettes.retain(|id, _| keep(id));
        let active = plan
            .required
            .iter()
            .map(|id| self.textures[id].pixels)
            .sum();
        stream.publish(&plan, active, peak_managed);
        Ok(Some(stream.recycle_plan(plan)))
    }
    fn draw_lights(&mut self, list: &mut DrawList, count: usize) {
        let lights = &self.light_maps[..count];
        if lights.is_empty() {
            return;
        }
        let mut packed = [[1., 1., 0., 0.]; SHADOW_SAMPLES * MAX_LIGHT_LIMIT];
        let packed = &mut packed[..SHADOW_SAMPLES * lights.len()];
        let start = list.quads.len() as u32;
        for (slot, light) in lights.iter().enumerate() {
            for (i, d) in light.depths.iter().enumerate() {
                let (owner, behind) = light.blockers[i];
                packed[slot * SHADOW_SAMPLES + i] =
                    [d / light.radius, behind / light.radius, owner as f32, 0.];
            }
            let [x, y] = light.center.to_array();
            let r = light.radius;
            let z = crate::effects::LIGHT_PLANE;
            quad(
                &mut list.quads,
                [
                    [x - r, y - r, z],
                    [x + r, y - r, z],
                    [x + r, y + r, z],
                    [x - r, y + r, z],
                ],
                Mat4::IDENTITY,
                light.color,
            );
            list.quads.last_mut().unwrap().disc = -1. - slot as f32;
        }
        let mut first = lights.len();
        let mut end = 0;
        for (slot, light) in lights.iter().enumerate() {
            if light.depths.is_empty() {
                self.last_shadow_valid[slot] = false;
                continue;
            }
            let row = slot * SHADOW_SAMPLES..(slot + 1) * SHADOW_SAMPLES;
            if !self.last_shadow_valid[slot] || self.last_shadow.get(row.clone()) != Some(&packed[row]) {
                first = first.min(slot);
                end = slot + 1;
            }
        }
        self.last_shadow_valid[lights.len()..].fill(false);
        if end > first {
            self.last_shadow.resize(packed.len(), [1., 1., 0., 0.]);
            let range = first * SHADOW_SAMPLES..end * SHADOW_SAMPLES;
            self.last_shadow[range.clone()].copy_from_slice(&packed[range.clone()]);
            for slot in first..end {
                self.last_shadow_valid[slot] = !lights[slot].depths.is_empty();
            }
            let texture = &self.light_depth;
            let mut copy = texture.as_image_copy();
            copy.origin.y = first as u32;
            self.queue.write_texture(
                copy,
                bytemuck::cast_slice(&packed[range]),
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(SHADOW_SAMPLES as u32 * 16),
                    rows_per_image: Some((end-first) as u32),
                },
                wgpu::Extent3d { width: SHADOW_SAMPLES as u32, height: (end-first) as u32, depth_or_array_layers: 1 },
            );
        }
        list.batch(
            start,
            DrawStyle {
                texture: Some(TextureSource::LightDepth),
                ..Default::default()
            },
        );
    }
    fn make_depth(device: &wgpu::Device, config: &wgpu::SurfaceConfiguration) -> wgpu::TextureView {
        device
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("MIR depth"),
                size: wgpu::Extent3d {
                    width: config.width,
                    height: config.height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Depth32Float,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            })
            .create_view(&Default::default())
    }
    fn color_target(device: &wgpu::Device, config: &wgpu::SurfaceConfiguration) -> wgpu::Texture {
        Self::named_target(device, config, "Offscreen game view")
    }
    fn named_target(device: &wgpu::Device, config: &wgpu::SurfaceConfiguration, label: &str) -> wgpu::Texture {
        device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width: config.width,
                height: config.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: config.format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC
                | (config.usage & wgpu::TextureUsages::COPY_DST),
            view_formats: &[],
        })
    }
    /// Render into a persistent target when the surface supports a final copy.
    /// This also lets unchanged frames present the previous composition.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn prepare_frame_reuse(&mut self) {
        if self.surface.is_some()
            && self.config.usage.contains(wgpu::TextureUsages::COPY_DST)
            && !(cfg!(all(feature = "zero-alloc", target_os = "macos"))
                && self.adapter_backend == wgpu::Backend::Metal)
        {
            self.create_frame_image();
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn pin_control(
        &mut self,
        id: Uuid,
        ui: &crate::UiControl,
        tint: [f32; 4],
        size: [u32; 2],
        remaining: &mut usize,
    ) -> bool {
        let bytes = self.control_texture_budget(ui, size);
        let focused = ui.kind.focusable().then_some(crate::runtime::FOCUSED_BUTTON_COLOR);
        let mut uploaded = false;
        for color in std::iter::once(tint).chain(focused) {
            if bytes > *remaining {
                break;
            }
            if let Some(already_budgeted) =
                self.controls.get_mut(&id).and_then(|e| e.select_for_preparation(ui, color, size))
            {
                if !already_budgeted {
                    *remaining -= bytes;
                }
                continue;
            }
            self.cache_control_texture(id, ui, color, size, true);
            *remaining -= bytes;
            uploaded = true;
        }
        uploaded
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn pin_game_control(
        &mut self,
        id: Uuid,
        ui: &crate::UiControl,
        color: [f32; 4],
        size: [u32; 2],
        remaining: &mut usize,
    ) -> bool {
        if ui.toggle_effect.is_some() {
            // Runtime presentation adds the state to the caption. The authored
            // caption by itself is never drawn for a deployed effects button.
            let mut variant = ui.clone();
            let base_len = variant.caption.len();
            let mut uploaded = false;
            for suffix in [" OFF", " ON"] {
                variant.caption.truncate(base_len);
                variant.caption.push_str(suffix);
                uploaded |= self.pin_control(id, &variant, color, size, remaining);
            }
            uploaded
        } else {
            self.pin_control(id, ui, color, size, remaining)
        }
    }

    /// Prepare the package's authored controls and the runtime's restart button
    /// while the player is loading. Keep generated, changing HUD text replaceable.
    #[cfg(not(target_arch = "wasm32"))]
    fn prepare_game_controls(&mut self, runtime: &crate::runtime::Runtime, fallback: &View) -> bool {
        let aspect = self.config.width as f32 / self.config.height as f32;
        let mut remaining = 16 * 1024 * 1024usize;
        let mut pending = Vec::new();
        let mut uploaded = false;
        for world in runtime.prepared_worlds() {
            let view = if fallback.mode == "2d" {
                world.play_camera().unwrap_or_else(|| fallback.clone())
            } else {
                fallback.clone()
            };
            let projection = view.matrix_for_size(self.config.width, self.config.height);
            let mut preload = |entity: &crate::Entity, matrix: Mat4| {
                let (Some(ui), Some(visual)) = (&entity.ui, &entity.visual) else {
                    return;
                };
                let size = self.control_size(
                    ui,
                    projection
                        * matrix
                        * Mat4::from_translation(visual.pivot_offset())
                        * Mat4::from_scale(Vec3::from(visual.size)),
                );
                uploaded |= self.pin_game_control(entity.id, ui, visual.color, size, &mut remaining);
                if ui.kind != crate::UiKind::Panel
                    && let Some(captions) = self.caption_hints.get(&entity.id).cloned()
                {
                    pending.push((entity.id, ui.clone(), visual.color, size, captions));
                }
            };
            let scene = world.active_scene();
            let matrices = scene.world_matrices();
            for entity in &scene.entities {
                if entity.ui.is_some() {
                    preload(entity, matrices[&entity.id]);
                }
            }
            if let Some(button) = world.prepared_restart_control(&view, aspect) {
                preload(&button, button.transform.matrix());
            }
        }
        // Authored controls in every world take priority over optional script
        // variants. Dynamic values still go through the normal exact raster match.
        for (id, mut ui, color, size, captions) in pending {
            for caption in captions {
                ui.caption = caption;
                uploaded |= self.pin_game_control(id, &ui, color, size, &mut remaining);
            }
        }
        uploaded
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn prepare_image(&mut self, scene: &Scene, view: &View, prepared: &mut Vec<CaptionFrame>) -> Result<(), String> {
        let texture = Self::named_target(&self.device, &self.config, "MIR prepared image");
        let image = FrameImage { view: texture.create_view(&Default::default()), texture };
        let scratch = self.offscreen.replace(image.texture.clone());
        let scratch_view = self.offscreen_view.replace(image.view.clone());
        self.offscreen_draw = None;
        let rendered = self.render(scene, view, None);
        self.offscreen = scratch;
        self.offscreen_view = scratch_view;
        rendered?;
        if let Some(draw) = self.offscreen_draw.take()
            && draw.binding.is_some()
            && let Some(geometry) = self.uploaded_quads.get(..draw.quads as usize)
            && let (Some(camera), Some(lamps)) = (self.last_camera, self.last_lamps)
        {
            prepared.push(CaptionFrame {
                image, draw, geometry: geometry.to_vec(), camera, lamps, stats: self.frame_stats,
            });
        }
        Ok(())
    }

    /// Compile resident draws from the package before entering the game loop.
    /// No game tick or surface presentation takes place during this pass.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn prepare_deployment(
        &mut self,
        runtime: &crate::runtime::Runtime,
        fallback: &View,
        baseline: bool,
    ) -> Result<(), String> {
        if let Some(mut stream) = self.tile_stream.take() {
            let result = stream.prepare_pngs(|id, image| {
                if self.textures.contains_key(&id) {
                    return Ok(());
                }
                let pixels = u64::from(image.width) * u64::from(image.height);
                if self.gpu_textures() >= crate::texture::MAX_TEXTURES
                    || self.gpu_pixels() + pixels > crate::texture::MAX_TEXTURE_PIXELS
                {
                    return Err("GPU texture budget exceeded while preparing PNG tiles".into());
                }
                let outline = crate::effects::alpha_outline(image.width, image.height, &image.rgba);
                self.silhouettes.insert(id, outline);
                self.textures.insert(id, self.upload_sprite(image));
                Ok(())
            });
            self.tile_stream = Some(stream);
            result?;
        }
        self.caption_frames.clear();
        // Up to 24 MiB for the initial image and two hints. Other captions, sizes
        // and complex scenes continue through the regular renderer.
        let cache_images = self.adapter_backend == wgpu::Backend::Metal
            && self.config.width <= 2048 && self.config.height <= 2048
            && self.config.width * self.config.height <= 2 * 1024 * 1024
            && matches!(self.config.format, wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb
                | wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Rgba8UnormSrgb)
            && (self.surface.is_none() || self.config.usage.contains(wgpu::TextureUsages::COPY_DST))
            && self.frame_image.is_none() && self.visibility.is_none() && self.bindless.is_none()
            && matches!(self.timing_mode, TimingMode::Disabled);
        let variants = if cache_images && self.caption_hints.len() == 1 {
            self.caption_hints.iter().next().map(|(&id, hints)| (id, hints.iter().take(2).cloned().collect::<Vec<_>>()))
        } else { None };
        #[cfg(all(target_os = "macos", target_arch = "aarch64", feature = "zero-alloc"))]
        { self.motion = None; self.camera_targets.overlay = None; }
        self.prepare_game_controls(runtime, fallback);
        if cfg!(all(target_os = "macos", target_arch = "aarch64"))
            && self.adapter_backend == wgpu::Backend::Metal
            && self.frame_image.is_none()
        {
            self.solid_rasterizer_verified = solid_frame::verify_rasterizer(&self.device, &self.queue);
        }
        if self
            .tile_stream
            .as_ref()
            .is_none_or(|stream| !stream.has_streamed_images())
        {
            let target = Self::color_target(&self.device, &self.config);
            let surface = self.surface.take();
            // Prime the same command pools for headless deployments. Preserve
            // the caller's output and keep preparation out of frame profiles.
            let view = self.offscreen_view.replace(target.create_view(&Default::default()));
            let output = self.offscreen.replace(target);
            let last_output = self.caption_output.take();
            let mut prepared = Vec::new();
            #[cfg(all(target_os = "macos", target_arch = "aarch64", feature = "zero-alloc"))]
            let mut motion = Vec::new();
            #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
            let profiler = self.profiler.take();
            let result: Result<(), String> = runtime.prepared_worlds().try_for_each(|world| {
                let view = if fallback.mode == "2d" {
                    world.play_camera().unwrap_or_else(|| fallback.clone())
                } else {
                    fallback.clone()
                };
                let mut scene = world.presentation_snapshot_for(&view);
                if baseline {
                    scene.graphics = Default::default();
                }
                self.bundle_compilation = draw_bundle::Compilation::Adaptive;
                self.render(&scene, &view, None)?;
                self.bundle_compilation = draw_bundle::Compilation::Preload;
                if self.alternate_quads.is_some() {
                    for slot in [0, 1] {
                        self.render_scene(&scene, &view, None, RenderMode::Game {
                            quad_slot: Some(slot),
                            retain_matching_pixels: false,
                        }).map_err(FrameError::into_message)?;
                    }
                } else {
                    self.render(&scene, &view, None)?;
                }
                #[cfg(all(target_os = "macos", target_arch = "aarch64", feature = "zero-alloc"))]
                // Each world owns its immutable backdrop, HUD selections and scratch.
                // Bound the combined pixel budget for cached scene transitions.
                if motion.len() < 4 && self.solid_rasterizer_verified
                    && self.config.width <= 2048 && self.config.height <= 2048
                    && self.config.width * self.config.height <= 2 * 1024 * 1024
                    && self.config.width * self.config.height * (motion.len() as u32 + 1) <= 4 * 1024 * 1024
                    && self.config.format == wgpu::TextureFormat::Bgra8UnormSrgb
                    && self.config.usage.contains(wgpu::TextureUsages::COPY_DST)
                    && self.visibility.is_none() && self.bindless.is_none() && self.vector_cache.is_none()
                    && matches!(self.timing_mode, TimingMode::Disabled)
                {
                    if view.has_overlays() && surface.is_none() && self.frame_image.is_none()
                        && self.offscreen.as_ref().is_some_and(|t| t.usage().contains(wgpu::TextureUsages::COPY_DST)) {
                        self.prepare_overlay(&scene, &view)?;
                    }
                    let mut prepare = |renderer: &mut Self, scene: &Scene, view: &View| -> Result<(), String> {
                        if let Some(plane) = motion::Plane::prepare(renderer, scene, view, world, variants.as_ref())? {
                            motion.push((scene.id, plane));
                        }
                        Ok(())
                    };
                    // A cached room may inherit the previous play camera on entry.
                    // Sample that grid-free view, within the same memory budget.
                    if view.grid && !std::ptr::eq(runtime, world) {
                        let mut play = view.clone();
                        play.grid = false;
                        let mut room = world.presentation_snapshot_for(&play);
                        if baseline { room.graphics = Default::default(); }
                        self.render(&room, &play, None)?;
                        prepare(self, &room, &play)?;
                    } else {
                        prepare(self, &scene, &view)?;
                        for (index, alpha) in motion::Plane::light_states(&scene) {
                            if motion.len() >= 4 || self.config.width * self.config.height * (motion.len() as u32 + 1) > 4 * 1024 * 1024 { break; }
                            let mut variant = scene.clone();
                            variant.entities[index].light.as_mut().unwrap().color[3] = alpha;
                            self.render(&variant, &view, None)?;
                            if let Some(plane) = motion::Plane::prepare(self, &variant, &view, world, variants.as_ref())? {
                                motion.push((scene.id, plane));
                            }
                        }
                    }
                }
                if let Some((id, hints)) = &variants
                    && prepared.is_empty()
                    && let Some(index) = scene.entities.iter().position(|e| e.id == *id && e.ui.is_some())
                {
                    self.bundle_compilation = draw_bundle::Compilation::Resident;
                    let authored = scene.entities[index].ui.as_ref().unwrap().caption.clone();
                    for caption in std::iter::once(&authored).chain(hints.iter().filter(|s| **s != authored)) {
                        scene.entities[index].ui.as_mut().unwrap().caption.clone_from(caption);
                        self.prepare_image(&scene, &view, &mut prepared)?;
                    }
                } else if cache_images && variants.is_none() && prepared.is_empty()
                    && self.draw.batches.last().is_some_and(|(_, style)| matches!(style.texture, Some(TextureSource::Asset(_))))
                {
                    self.bundle_compilation = draw_bundle::Compilation::Resident;
                    self.prepare_image(&scene, &view, &mut prepared)?;
                }
                Ok(())
            });
            self.wait_for_gpu();
            self.caption_output = last_output;
            self.caption_frames = prepared;
            #[cfg(all(target_os = "macos", target_arch = "aarch64", feature = "zero-alloc"))]
            { self.motion = (!motion.is_empty()).then_some(motion); }
            self.offscreen_view = view;
            self.offscreen = output;
            #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
            { self.profiler = profiler; }
            self.surface = surface;
            self.reset_frame_sequence();
            result?;
        }
        self.bundle_compilation = draw_bundle::Compilation::Resident;
        #[cfg(all(target_os = "macos", feature = "zero-alloc"))]
        self.prepare_first_draws();
        self.occluders.reserve_animated_outlines(&self.silhouettes);
        #[cfg(feature = "zero-alloc")]
        self.reserve_render_resources(runtime.prepared_worlds().any(|world| {
            let graphics = world.active_scene().graphics;
            graphics.gi || graphics.ao
        }))?;
        Ok(())
    }

    #[cfg(all(feature = "zero-alloc", not(target_arch = "wasm32")))]
    fn reserve_render_resources(&mut self, transport_expected: bool) -> Result<(), String> {
        let transport_upload = if transport_expected || self.transport.is_some() {
            #[cfg(test)]
            let rows = self.transport_rows;
            #[cfg(not(test))]
            let rows = transport::AUTHORED_ROWS;
            transport::max_upload_capacity_bytes(rows)
        } else {
            0
        };
        // Reserve the largest possible steady-state uploads, including the
        // visibility job list. Omit unused slots; the native pool is bounded.
        let mut uploads = [0; 5 + MAX_QUAD_CHUNKS];
        uploads[..5].copy_from_slice(&[
            transport_upload,
            (SHADOW_SAMPLES * self.light_limit * 16) as u64,
            self.lamp_data.size(),
            self.camera.size(),
            self.visibility.as_ref().map_or(0, visibility::Visibility::job_capacity_bytes),
        ]);
        let mut remaining = self.quads.size();
        for slot in &mut uploads[5..] {
            *slot = remaining.min(UPLOAD_CHUNK as u64);
            remaining -= *slot;
        }
        let mut slots = arrayvec::ArrayVec::<u64, 16>::from_iter(uploads);
        if let Some(field) = &self.distance_field {
            slots.push(field.upload_capacity_bytes());
        }
        if let Some(field) = &self.radiance_cascades {
            slots.push(field.upload_capacity_bytes());
            slots.extend([64; 4]); // each cascade and resolve parameter uniform
        }
        if let Some(stream) = &mut self.tile_stream
            && stream.plane_slots().next().is_some()
        {
            slots.retain(|size| *size != 0);
            let mut largest = 0;
            let mut writes = 0;
            for (_, [width, height], _) in stream.plane_slots() {
                let pitch = (width * 4).next_multiple_of(256) as usize;
                largest = largest.max((pitch * height as usize).min(UPLOAD_CHUNK));
                writes += (height as usize).div_ceil(UPLOAD_CHUNK / pitch);
            }
            let batch = writes.min(slots.remaining_capacity());
            if batch == 0 {
                return Err("No upload capacity for streamed tiles".into());
            }
            stream.upload_batch = batch;
            slots.extend(std::iter::repeat_n(largest as u64, batch));
        }
        self.device.reserve_frame_resources(2, self.draw.order.capacity(), &slots)
    }

    fn create_frame_image(&mut self) {
        let texture = Self::color_target(&self.device, &self.config);
        let view = texture.create_view(&Default::default());
        self.frame_image = Some(FrameImage {
            texture,
            view,
        });
    }

    /// Returns whether the graphics device has been lost.
    pub fn is_device_lost(&self) -> bool {
        self.device_lost.load(std::sync::atomic::Ordering::Acquire)
    }

    fn acquire(&self, surface: &wgpu::Surface<'_>) -> Result<Option<wgpu::SurfaceTexture>, String> {
        match wgpu_call!(self, Acquire, surface.get_current_texture()) {
            Ok(frame) => Ok(Some(frame)),
            Err(_error @ (wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated)) => {
                #[cfg(feature = "render-allocation-audit")]
                self.allocation_probe.surface_recovery(&_error, self.presented_frames);
                surface.configure(&self.device, self.canvas_config.as_ref().unwrap_or(&self.config));
                Ok(None)
            }
            Err(wgpu::SurfaceError::Timeout) => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    }

    // Every consumer of an acquired surface image must use the render
    // attachment format, not the canvas's base format. Keep native default
    // views unchanged, including the callers' Metal fast paths.
    fn surface_texture_view(&self, frame: &wgpu::SurfaceTexture) -> wgpu::TextureView {
        if self.canvas_config.is_some() {
            frame.texture.create_view(&wgpu::TextureViewDescriptor {
                format: Some(self.config.format),
                ..Default::default()
            })
        } else {
            frame.texture.create_view(&Default::default())
        }
    }

    fn frame_encoder(&self, label: &'static str) -> wgpu::CommandEncoder {
        wgpu_call!(
            self,
            CreateEncoder,
            self.device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some(label) })
        )
    }

    fn submit_frame(&self, encoder: wgpu::CommandEncoder) -> wgpu::SubmissionIndex {
        // `finish_for_submit` and `submit_one` are vendored entry points that skip the
        // per-submission collections; both still validate and queue the commands.
        #[cfg(feature = "zero-alloc")]
        {
            let buffer = wgpu_call!(self, Finish, encoder.finish_for_submit());
            wgpu_call!(self, Submit, self.queue.submit_one(buffer))
        }
        #[cfg(not(feature = "zero-alloc"))]
        {
            let buffer = wgpu_call!(self, Finish, encoder.finish());
            wgpu_call!(self, Submit, self.queue.submit(std::iter::once(buffer)))
        }
    }

    fn finish_frame(&mut self, frame: Option<wgpu::SurfaceTexture>, submission: wgpu::SubmissionIndex) -> Result<(), String> {
        if let Some(pending) = &mut self.game_submissions {
            pending[1] = Some(submission);
        }
        if let Some(frame) = frame {
            // Only the vendored wgpu reports presentation errors to the caller.
            #[cfg(feature = "zero-alloc")]
            wgpu_call!(self, Present, frame.try_present())?;
            // Upstream `present` panics on a device error, so skip it once the device is
            // known to be lost; a loss during the call itself still panics in wgpu.
            #[cfg(not(feature = "zero-alloc"))]
            {
                if self.is_device_lost() {
                    return Err("GPU device lost".into());
                }
                wgpu_call!(self, Present, frame.present());
            }
            self.surface_image_valid = true;
        }
        self.presented_frames = self.presented_frames.saturating_add(1);
        Ok(())
    }

    /// Returns how many frames were presented by copying the previous image instead of rendering.
    pub fn repeated_frames(&self) -> u64 { self.repeated_frames }

    /// Returns how often a solid composition matched the displayed pixels.
    pub fn retained_solid_frames(&self) -> u64 { self.retained_solid_frames }

    /// Frames updated from opaque sprite coverage on a prepared Metal background.
    pub fn moving_plane_frames(&self) -> u64 { self.moving_frames }

    /// Completed offscreen frames that reused identical pixels without a GPU submission.
    pub fn retained_offscreen_frames(&self) -> u64 { self.retained_offscreen_frames }

    /// Metal 4 recordings using GPU projection in place of CPU pixel bounds.
    pub fn metal4_uncertain_coverage_frames(&self) -> u64 { self.metal4_uncertain_coverage_frames }

    /// Whether the displayed composition still represents the scene. The caller
    /// also checks for input, simulation, or window changes before retaining it.
    pub fn can_reuse_frame(&self, scene: &Scene) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        let streaming = self.tile_stream.as_ref().is_some_and(|stream| stream.has_streamed_images());
        #[cfg(target_arch = "wasm32")]
        let streaming = false;
        !streaming
            && !self.camera_targets.active()
            && self.capture_path.is_none()
            && self.surface.is_some()
            && self.surface_image_valid
            && !scene.entities.iter().any(|entity| entity.film_grain
                || entity.visual.as_ref().is_some_and(|visual| visual.viewport_texture.is_some() || matches!(visual.material_program,
                    Some(crate::material::MaterialProgram::WgslV2 { .. }))))
    }

    /// The caller invalidates unchanged state on simulation, window and UI input.
    pub fn present_game(
        &mut self,
        scene: &Scene,
        view: &View,
        unchanged: bool,
    ) -> Result<(), String> {
        self.present_game_with_retention(scene, view, unchanged, false)
    }

    /// Permit an idle window to keep the same image when a new solid composition
    /// covers exactly the same pixels.
    pub fn present_game_with_retention(
        &mut self,
        scene: &Scene,
        view: &View,
        unchanged: bool,
        retain_matching_pixels: bool,
    ) -> Result<(), String> {
        self.try_present_game(scene, view, unchanged, retain_matching_pixels)
            .map_err(FrameError::into_message)
    }

    /// Present a game frame with distinct errors for unavailable tile data.
    pub fn try_present_game(
        &mut self,
        scene: &Scene,
        view: &View,
        unchanged: bool,
        retain_matching_pixels: bool,
    ) -> Result<(), FrameError> {
        if self.is_device_lost() {
            return Err("Graphics device lost".into());
        }
        // Retire the oldest of the two configured in-flight frames before it
        // lends its tracking and upload storage to the next game frame.
        let pending = self.game_submissions.get_or_insert([None, None]);
        if let Some(oldest) = pending[0].take() {
            let _ = self.device.poll(wgpu::Maintain::WaitForSubmissionIndex(oldest));
        }
        pending[0] = pending[1].take();
        if unchanged && !view.has_overlays() && self.last_camera_effects == view.effects && self.can_reuse_frame(scene)
            && let Some(surface) = &self.surface
            && let Some(image) = &self.frame_image
        {
            if let Some(frame) = self.acquire(surface)? {
                let mut encoder = self.frame_encoder("MIR repeat frame");
                image.copy_to(&mut encoder, &frame.texture);
                let submission = self.submit_frame(encoder);
                self.finish_frame(Some(frame), submission)?;
                self.repeated_frames = self.repeated_frames.saturating_add(1);
            }
            return Ok(());
        }
        let quad_slot = self.alternate_quads.as_ref().map(|_| (self.presented_frames % 2) as usize);
        self.render_scene(scene, view, None, RenderMode::Game { quad_slot, retain_matching_pixels })
    }

    /// Resets the presented and repeated frame counters and invalidates the cached frame image.
    pub fn reset_frame_sequence(&mut self) {
        self.presented_frames = 0;
        self.repeated_frames = 0;
        self.surface_image_valid = false;
        self.presented_solid_frame = None;
        self.retained_solid_frames = 0;
        self.retained_offscreen_frames = 0;
        self.moving_frames = 0;
        self.offscreen_draw = None;
        self.metal4_uncertain_coverage_frames = 0;
    }
    /// Saves the offscreen frame as a PNG at a path that must not already exist.
    pub fn save_offscreen(&self, path: &std::path::Path) -> Result<(), String> {
        self.save_png(self.caption_output.as_ref().or(self.offscreen.as_ref()).ok_or("No offscreen frame")?, path)
    }
    fn save_png(&self, output: &wgpu::Texture, path: &std::path::Path) -> Result<(), String> {
        let rgba = self.read_pixels(output, false)?;
        let file = std::fs::File::create_new(path).map_err(|e| e.to_string())?;
        let mut encoder = png::Encoder::new(file, self.config.width, self.config.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .map_err(|e| e.to_string())?
            .write_image_data(&rgba)
            .map_err(|e| e.to_string())
    }
    #[cfg(test)]
    pub(crate) fn use_candidate_transport(&mut self) {
        self.transport_rows = transport::CANDIDATE_ROWS;
    }

    #[cfg(test)]
    pub(crate) fn transport_working_bytes(&self) -> usize {
        self.transport_scratch.allocated_bytes()
            + self.last_transport.capacity()
            + self.transport.as_ref().map_or(0, |target| {
                let (width, height) = target.dimensions();
                width as usize * height as usize * 4
            })
    }

    /// Blocks until the GPU has finished all submitted work.
    pub fn wait_for_gpu(&self) {
        let _ = self.device.poll(wgpu::Maintain::Wait);
    }
    /// Reads back the offscreen frame as RGBA bytes.
    pub fn pixels(&self) -> Result<Vec<u8>, String> {
        self.read_pixels(self.caption_output.as_ref().or(self.offscreen.as_ref()).ok_or("No offscreen frame")?, false)
    }
    /// GPUI's image atlas consumes BGRA bytes on all platforms.
    pub fn pixels_bgra(&self) -> Result<Vec<u8>, String> {
        self.read_pixels(self.caption_output.as_ref().or(self.offscreen.as_ref()).ok_or("No offscreen frame")?, true)
    }
    /// Configures experimental distance-field shadows. Returns false if the adapter
    /// cannot support the requested mode; polar shadows remain active in that case.
    pub fn set_distance_shadow_mode(&mut self, mode: DistanceShadowMode) -> bool {
        let supported = mode == DistanceShadowMode::Polar || self.distance_field_supported;
        let mode = if supported { mode } else { DistanceShadowMode::Polar };
        if self.distance_mode != mode {
            self.distance_mode = mode;
            self.rebuild_distance_field();
            self.surface_image_valid = false;
        }
        supported
    }

    fn rebuild_distance_field(&mut self) {
        self.shadow_classifier.reset();
        self.field_cache_hint = None;
        self.distance_field = (self.distance_mode != DistanceShadowMode::Polar).then(|| {
            // Adaptive reserves a smaller bounded field once, never reallocates a tier per frame.
            let edge = if self.distance_mode == DistanceShadowMode::Adaptive { 512 } else { 1024 };
            let [width, height] = shadow_inputs::field_size(self.config.width, self.config.height, edge);
            let mut field = distance_field::DistanceField::new(&self.device, width, height);
            if self.distance_mode == DistanceShadowMode::Debug {
                field.prepare_debug(&self.device, self.config.format);
            }
            field
        });
        let legacy = self.light_depth.create_view(&Default::default());
        let field = self.distance_field.as_ref().map_or(&legacy, |field| field.view());
        self.lamp_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Surface illumination"),
            layout: &self.lamp_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&legacy) },
                wgpu::BindGroupEntry { binding: 1, resource: self.lamp_data.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(field) },
            ],
        });
    }

    /// Selects a GPU indirect-light quality tier. None preserves the existing CPU
    /// transport implementation; unsupported per-view configurations use CPU transport.
    pub fn set_radiance_cascade_quality(&mut self, quality: Option<RadianceCascadeQuality>) -> bool {
        let supported = quality.is_none() || self.radiance_supported;
        let quality = quality.filter(|_| supported);
        if self.radiance_quality != quality {
            self.radiance_quality = quality;
            self.radiance_cascades = quality.map(|_| radiance_cascades::RadianceCascades::new(&self.device));
            self.surface_image_valid = false;
        }
        supported
    }

    /// Bytes uploaded for the latest radiance cascade preparation, including uniforms.
    pub fn gpu_radiance_upload_bytes(&self) -> u64 {
        self.radiance_cascades.as_ref().map_or(0, |field| field.upload_bytes())
    }

    /// Logical bytes reserved for the optional GPU lighting paths (not physical VRAM).
    pub fn gpu_lighting_reserved_bytes(&self) -> u64 {
        self.distance_field.as_ref().map_or(0, |field| field.reserved_bytes())
            + self.radiance_cascades.as_ref().map_or(0, |field| field.allocated_bytes())
    }

    /// Resizes the render target in pixels, clamped to the device's texture limit; zero sizes are ignored.
    pub fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        let max = self.device.limits().max_texture_dimension_2d;
        let w = width.min(max);
        let h = height.min(max);
        if self.config.width == w && self.config.height == h {
            return;
        }
        #[cfg(all(target_os = "macos", feature = "zero-alloc"))]
        self.first_draws.clear();
        self.offscreen_draw = None;
        self.caption_frames.clear();
        #[cfg(all(target_os = "macos", target_arch = "aarch64", feature = "zero-alloc"))]
        { self.motion = None; self.camera_targets.overlay = None; }
        self.caption_output = None;
        self.surface_image_valid = false;
        self.config.width = w;
        self.config.height = h;
        self.resize_camera_targets();
        if let Some(reflection) = &mut self.reflection {
            reflection.resize(&self.device, &self.config, &self.texture_layout);
        }
        if self.transport.is_some() {
            self.prepare_transport();
        }
        if self.distance_field.is_some() { self.rebuild_distance_field(); }
        if let Some(canvas) = &mut self.canvas_config {
            canvas.width = w;
            canvas.height = h;
        }
        if let Some(s) = &self.surface {
            s.configure(&self.device, self.canvas_config.as_ref().unwrap_or(&self.config));
        } else {
            let texture = Self::color_target(&self.device, &self.config);
            self.offscreen_view = Some(texture.create_view(&Default::default()));
            self.offscreen = Some(texture);
        }
        #[cfg(feature = "post-fx")]
        if let Some(filters) = &mut self.filters {
            filters.resize(&self.device, w, h);
        }
        self.depth = Self::make_depth(&self.device, &self.config);
        if self.frame_image.is_some() { self.create_frame_image(); }
    }

    /// Resize a deployed game, including authored control rasters for the new viewport.
    /// Rebuild rasters at the resize boundary and keep the same bounded cache budget.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn resize_deployment(
        &mut self,
        width: u32,
        height: u32,
        runtime: &crate::runtime::Runtime,
        view: &View,
    ) {
        let old_size = [self.config.width, self.config.height];
        self.resize(width, height);
        if old_size != [self.config.width, self.config.height] {
            for textures in self.controls.values_mut() {
                textures.start_preparation();
            }
            #[cfg(all(target_os = "macos", feature = "zero-alloc"))]
            self.prepare_first_draws();
            let uploaded = self.prepare_game_controls(runtime, view);
            self.controls.retain(|_, textures| textures.finish_preparation());
            if uploaded {
                // Return the staging slots used by new control rasters to the
                // bounded upload pool before the first draw at this size.
                self.queue.submit([]);
                self.wait_for_gpu();
            }
        }
    }

    #[cfg(feature = "post-fx")]
    fn prepare_post_filters(&mut self, project: &crate::Project) -> Result<(), String> {
        use crate::{effects::GraphicsEffect, package};

        let bloom = package::any_toggleable_graphics_effect(project, GraphicsEffect::Bloom);
        let fxaa = package::any_toggleable_graphics_effect(project, GraphicsEffect::Aa);
        // Native scripts may move from neutral grading to the two-pass blur.
        let camera = if package::uses_camera_effects(project) {
            graph::CameraFilter::Blur
        } else {
            graph::CameraFilter::Neutral
        };
        let authored = project.scenes().map(|scene| scene.post_process.len()).max().unwrap_or(0);
        if authored > crate::material::MAX_POST_EFFECTS {
            return Err("A scene can run at most eight authored post-processing passes".into());
        }
        let (full, quarter, _steps) = graph::post_filter_slots(bloom, fxaa, camera, authored as u8)?;
        // Streaming deliberately skips priming by drawing the scene. Budget
        // world and filters plus the optional HUD and overlay before the
        // allocator sizes every in-flight encoder, including pending writes.
        #[cfg(all(windows, feature = "zero-alloc"))]
        self.device.expect_frame_passes(_steps + 2);
        if full == 0 && quarter == 0 {
            return Ok(());
        }
        self.ensure_filters();
        let filters = self.filters.as_mut().unwrap();
        filters.prepare_targets(&self.device, full, quarter);
        for scene in project.scenes() {
            filters.prepare_authored(&self.device, &scene.post_process);
        }
        Ok(())
    }

    /// Prepare bounded camera effects before changing a view's effects during play.
    /// No effect resources are needed for a game that never activates camera processing.
    #[cfg(feature = "post-fx")]
    pub fn prepare_camera_effects(&mut self) {
        self.ensure_filters();
        self.filters.as_mut().unwrap().prepare_targets(&self.device, 2, 0);
    }

    #[cfg(feature = "post-fx")]
    fn ensure_filters(&mut self) {
        if self.filters.is_none() {
            #[cfg(all(feature = "shader-hot-reload", not(target_arch = "wasm32")))]
            if let Some(overrides) = &self.shader_overrides {
                self.filters = Some(overrides.build_filters(self));
                return;
            }
            self.filters = Some(filters::Filters::new(&self.device, &self.config, &self.texture_layout));
        }
    }

    fn create_reflection(&self) -> reflection::Reflection {
        let reflection = reflection::Reflection::new(&self.device, &self.config, &self.texture_layout);
        #[cfg(all(feature = "shader-hot-reload", not(target_arch = "wasm32")))]
        let reflection = {
            let mut reflection = reflection;
            if let Some(pipeline) = self.shader_overrides.as_ref().and_then(|sources| sources.reflection.clone()) {
                reflection.replace_downsample(pipeline);
            }
            reflection
        };
        reflection
    }

    fn prepare_transport(&mut self) {
        #[cfg(test)]
        let rows = self.transport_rows;
        #[cfg(not(test))]
        let rows = transport::AUTHORED_ROWS;
        let (width, height) = transport::dimensions(self.config.width as f32 / self.config.height as f32, rows);
        self.transport_scratch.reserve(width, height);
        self.last_transport.reserve_exact((width * height * 4).saturating_sub(self.last_transport.len()));
        let size = (width as u32, height as u32);
        if self.transport.as_ref().is_none_or(|target| target.dimensions() != size) {
            self.last_transport.clear();
            self.transport = Some(Self::transport_target(&self.device, &self.texture_layout, &self.transport_sampler, size));
        }
    }

    fn transport_target(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        (width, height): (u32, u32),
    ) -> filters::Target {
        filters::Target::new(device, "MIR indirect light transport", layout, sampler, width, height, wgpu::TextureFormat::Rgba8Unorm)
    }

    /// Renders a game frame of `scene`; `selected` is an optional entity UUID string, and one that does not parse selects nothing.
    pub fn render(
        &mut self,
        scene: &Scene,
        view: &View,
        selected: Option<&str>,
    ) -> Result<(), String> {
        self.render_scene(
            scene,
            view,
            selected.and_then(|id| id.parse().ok()),
            RenderMode::Game { quad_slot: None, retain_matching_pixels: false },
        ).map_err(FrameError::into_message)
    }

    /// Draw authored geometry and materials. The editor composites its own guides after this pass.
    pub fn render_editor(
        &mut self,
        scene: &Scene,
        view: &View,
        selected: Option<Uuid>,
        hidden: &[Uuid],
    ) -> Result<(), String> {
        self.render_scene(scene, view, selected, RenderMode::Editor { hidden }).map_err(FrameError::into_message)
    }

    /// Allows comparison with the authored built-in material on the same device.
    pub fn set_material_programs_enabled(&mut self, enabled: bool) {
        self.material_programs_enabled = enabled;
    }

    /// Returns `(source, error)` for each material program in use that failed to compile and falls back to the built-in material.
    pub fn material_fallbacks(&self) -> impl Iterator<Item = (&str, &str)> {
        self.material_pipelines.iter().filter_map(|slot| {
            slot.pipeline
                .as_ref()
                .err()
                .filter(|_| slot.used)
                .map(|error| (slot.program.source(), error.as_str()))
        })
    }

    fn prepare_materials(&mut self, scene: &Scene, view: &View) {
        self.prepare_material_maps(scene);
        for slot in &mut self.material_pipelines {
            slot.used = false;
        }
        for program in scene
            .entities
            .iter()
            .filter_map(|entity| entity.visual.as_ref()?.material_program.as_ref())
        {
            self.prepare_material_program(program, self.material_programs_enabled && view.mode == "2d", false);
        }
        self.material_pipelines
            .retain(|slot| slot.used || slot.resident);
    }

    fn prepare_prefab_materials(&mut self, project: &crate::Project) -> Result<(), String> {
        // Resolve the same precedence as scene material baking. An unreferenced
        // catalog entry must not compile a pipeline during deployment.
        for visual in project.prefabs.values().filter(|prefab| prefab.spawnable())
            .flat_map(|prefab| &prefab.entities).filter_map(|entity| entity.visual.as_ref())
        {
            if let Some(program) = &visual.material_program {
                self.prepare_material_program(program, true, true);
            } else if let Some(id) = visual.material_asset {
                let asset = project.settings.materials.get(&id).ok_or_else(|| format!("Missing material {id}"))?;
                if let Some(program) = asset.program()? {
                    self.prepare_material_program(&program, true, true);
                }
            }
        }
        Ok(())
    }

    fn prepare_material_program(&mut self, program: &crate::material::MaterialProgram, compile: bool, resident: bool) {
        match self.material_pipelines.binary_search_by(|slot| slot.program.cmp(program)) {
            Ok(index) => {
                let slot = &mut self.material_pipelines[index];
                slot.used |= !resident;
                slot.resident |= resident;
            }
            Err(index) if compile => {
                let pipeline = self.compile_material(program);
                #[cfg(not(target_arch = "wasm32"))]
                if let Err(error) = &pipeline {
                    eprintln!("MIR material on {:?}: using the built-in material ({error})", self.adapter_backend);
                }
                self.material_pipelines.insert(index, MaterialSlot {
                    program: program.clone(),
                    pipeline,
                    used: !resident,
                    resident,
                });
            }
            Err(_) => {}
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn compile_material(&self, program: &crate::material::MaterialProgram) -> Result<MaterialPipelines, String> {
        #[cfg(feature = "shader-hot-reload")]
        let active_program = self.shader_overrides.as_ref().and_then(|overrides| overrides.material(program));
        #[cfg(feature = "shader-hot-reload")]
        let program = active_program.as_ref().unwrap_or(program);
        #[cfg(feature = "shader-hot-reload")]
        let water = self.shader_overrides.as_ref().map_or(WATER_SHADER, |overrides| overrides.water());
        #[cfg(not(feature = "shader-hot-reload"))]
        let water = WATER_SHADER;
        let wgsl = primitive_source_with_water(&program.wgsl()?, self.sprite_views,
            matches!(program, crate::material::MaterialProgram::WgslV2 { .. }), water);
        self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let pipelines = self.create_material_pipelines(wgsl, self.blend_modes);
        match pollster::block_on(self.device.pop_error_scope()) {
            Some(error) => Err(error.to_string()),
            None => Ok(pipelines),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn create_material_pipelines(&self, wgsl: String, modes: u8) -> MaterialPipelines {
        let shader = self
            .device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("User 2D material"),
                source: wgpu::ShaderSource::Wgsl(wgsl.into()),
            });
        MaterialPipelines::new(
            &self.device,
            &self.primitive_layout,
            shader,
            self.config.format,
            modes,
        )
    }

    #[cfg(target_arch = "wasm32")]
    fn compile_material(&self, _: &crate::material::MaterialProgram) -> Result<MaterialPipelines, String> {
        Err("Custom material pipelines are unavailable on this backend".into())
    }

    fn control_size(&self, ui: &crate::UiControl, clip: Mat4) -> [u32; 2] {
        if ui.kind == crate::UiKind::Panel && !ui.is_settings_gear() {
            return [1, 1];
        }
        let screen = |p| {
            clip.project_point3(p).truncate()
                * glam::Vec2::new(self.config.width as f32, self.config.height as f32)
                * 0.5
        };
        let extent = |axis| screen(axis * 0.5).distance(screen(axis * -0.5));
        crate::ui_raster::dimensions(extent(Vec3::X), extent(Vec3::Y))
    }

    fn control_texture_budget(&self, ui: &crate::UiControl, size: [u32; 2]) -> usize {
        let bytes = (size[0] * size[1] * 4) as usize;
        if ui.kind == crate::UiKind::Label && size[1] >= 48
            && self.ui_fonts.as_ref().is_some_and(crate::ui_raster::GameFonts::has_msdf) {
            let [w,h] = crate::ui_raster::distance_dimensions(size);
            bytes.max((w*h*4) as usize)
        } else { bytes }
    }

    fn prepare_control_texture(
        &mut self,
        id: Uuid,
        ui: &crate::UiControl,
        color: [f32; 4],
        size: [u32; 2],
    ) {
        self.cache_control_texture(id, ui, color, size, false);
    }

    fn cache_control_texture(&mut self, id: Uuid, ui: &crate::UiControl, color: [f32; 4], size: [u32; 2], pin: bool) {
        if self.controls.get_mut(&id).is_some_and(|entry| entry.select(ui, color, size, pin)) {
            return;
        }
        let distance = self.ui_fonts.as_mut().and_then(|fonts| fonts.distance_caption(
            ui, size, crate::runtime::debug::is_overlay(id)));
        let msdf = distance.is_some();
        let (pixels, minimum_height) = if let Some(distance) = distance {
            self.msdf_uploads = self.msdf_uploads.saturating_add(1);
            (distance.pixels, distance.minimum_height)
        } else {
            (crate::ui_raster::rasterize_entity(id, ui, color, size, self.ui_fonts.as_mut()), 0)
        };
        let size = if msdf { [pixels.width, pixels.height] } else { size };
        let texture = Self::upload_texture(
            &self.device,
            &self.queue,
            TextureBinding {
                layout: &self.texture_layout,
                views: self.sprite_views,
                sampler: &self.transport_sampler,
                smooth_sampler: None,
            },
            [pixels.width, pixels.height],
            &pixels.rgba,
            msdf,
        );
        self.controls.entry(id).or_default().insert(control_texture::Raster {
            ui: ui.clone(), color, texture, size, msdf, minimum_height, keep: pin,
        }, pin);
    }

    fn render_scene(
        &mut self,
        scene: &Scene,
        view: &View,
        selected: Option<Uuid>,
        mode: RenderMode<'_>,
    ) -> Result<(), FrameError> {
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
        if let Some(profiler) = &mut self.profiler {
            profiler.cpu = profiling::CpuRenderProfile {
                frame: self.presented_frames + 1,
                ..profiling::CpuRenderProfile::default()
            };
            self.diagnostic_frame = profiler.inspecting.then(|| profiling::RenderFrame {
                frame: profiler.cpu.frame, timestamps_supported: profiler.status.timestamps_supported,
                views: Vec::new(),
            });
        }
        let composite = view.has_overlays() || (view.mode == "2d" && scene.entities.iter().any(|entity| {
            entity.visual.as_ref().is_some_and(|visual| visual.viewport_texture.is_some())
        }));
        let result = if composite {
            self.offscreen_draw = None;
            self.render_composite(scene, view, selected, mode)
        } else {
            if self.camera_targets.active() {
                self.camera_targets.clear();
            }
            self.render_single(scene, view, selected, mode, None)
        };
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
        if self.profiler.is_some() {
            let bytes = self.profile_reserved_bytes();
            let profiler = self.profiler.as_mut().unwrap();
            profiler.cpu.reserved_bytes = bytes;
            profiler.end_frame();
        }
        result
    }

    #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
    fn profile_reserved_bytes(&self) -> u64 {
        let width = self.config.width;
        let height = self.config.height;
        let pixels = u64::from(width) * u64::from(height);
        let color_bytes = u64::from(self.config.format.block_copy_size(None).unwrap_or(0));
        let mut color_pixels = self.camera_output_pixels()
            + pixels * self.caption_frames.len() as u64
            + pixels * (u64::from(self.offscreen.is_some()) + u64::from(self.frame_image.is_some()));
        if let Some(reflection) = &self.reflection {
            for mip in 0..reflection.levels.len() {
                color_pixels += u64::from((width >> mip).max(1)) * u64::from((height >> mip).max(1));
            }
        }
        #[cfg(feature = "post-fx")]
        if let Some(filters) = &self.filters {
            color_pixels += filters.reserved_pixels();
        }
        let transport_bytes = self.transport.as_ref().map_or(0, |target| {
            let (width, height) = target.dimensions();
            u64::from(width) * u64::from(height) * 4
        });
        self.quads.size() + self.alternate_quads.as_ref().map_or(0, wgpu::Buffer::size)
            + self.visibility.as_ref().map_or(0, visibility::Visibility::reserved_bytes)
            + color_pixels * color_bytes + pixels * 4 + transport_bytes + self.gpu_lighting_reserved_bytes()
    }

    fn render_single(
        &mut self,
        scene: &Scene,
        view: &View,
        selected: Option<Uuid>,
        mode: RenderMode<'_>,
        camera_output: Option<(&wgpu::Texture, &wgpu::TextureView)>,
    ) -> Result<(), FrameError> {
        let previous_draw = self.offscreen_draw.take();
        // Camera textures alternate bind groups with each completed composition.
        // Reuse preloaded bundles or record directly for these views.
        let bundle_compilation = if self.bundle_compilation == draw_bundle::Compilation::Adaptive
            && camera_output.is_some()
            && scene.entities.iter().any(|entity| {
                entity.visual.as_ref().is_some_and(|visual| visual.viewport_texture.is_some())
            })
        {
            draw_bundle::Compilation::Resident
        } else {
            self.bundle_compilation
        };
        let framing_active = view.mode == "2d" && view.framing.has_projection();
        let clip = if framing_active {
            view.frame_2d(self.config.width, self.config.height).clip
        } else {
            [0, 0, self.config.width, self.config.height]
        };
        let clipped = clip != [0, 0, self.config.width, self.config.height];
        view.effects.validate().map_err(str::to_owned)?;
        #[cfg(not(feature = "post-fx"))]
        if !view.effects.is_neutral() {
            return Err("Camera effects require a renderer with post-fx enabled".into());
        }
        let (game, quad_slot, retain_matching_pixels) = match mode {
            RenderMode::Game { quad_slot, retain_matching_pixels } => (true, quad_slot, retain_matching_pixels),
            RenderMode::Editor { .. } => (false, None, false),
        };
        #[cfg(all(target_os = "macos", feature = "zero-alloc"))]
        let mut first_draw = if game && camera_output.is_none() {
            self.first_draws.activate(scene, view, false)
        } else { None };
        #[cfg(not(target_arch = "wasm32"))]
        let visible_tiles = self.stage_visible_tiles(scene, view,
            #[cfg(all(target_os = "macos", feature = "zero-alloc"))]
            (game && camera_output.is_none()).then_some(&mut first_draw),
        )?;
        #[cfg(target_arch = "wasm32")]
        let visible_tiles: Option<Vec<bool>> = None;
        self.prepare_materials(scene, view);
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
        let tile_geometry = profile_region!(self, "MIR tile and grid geometry");
        self.draw.clear();
        if game && view.grid {
            self.grid(view);
            self.draw.batch(0, DrawStyle::default());
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64", feature = "zero-alloc"))]
        let after_grid = self.draw.quads.len();
        for (layer_index, layer) in scene.layers.iter().enumerate().filter(|(_, l)| {
            l.visible && (view.mode != "2d" || view.framing.shows_layer(Some(l.id)))
        }) {
            for (_, tile) in scene.tiles.iter().enumerate().filter(|(index, tile)| {
                tile.layer == layer.id
                    && visible_tiles.as_ref().is_none_or(|visible| visible[*index])
            }) {
                let start = self.draw.quads.len() as u32;
                quad(
                    &mut self.draw.quads,
                    layer.corners_for_view(tile.cell, layer_index, view.mode == "2d"),
                    Mat4::IDENTITY,
                    layer.color(tile.texture),
                );
                let info = tile.texture.and_then(|id| self.texture_info(id));
                draw_list::map_texture(
                    &mut self.draw.quads[start as usize..],
                    tile.region,
                    info,
                    scene.smooth_sprites,
                )?;
                if let Some(albedo) = layer.grid.and_then(|g| g.bounce_albedo) {
                    for quad in &mut self.draw.quads[start as usize..] {
                        quad.bounce_albedo = albedo;
                    }
                }
                self.draw.batch(
                    start,
                    DrawStyle {
                        texture: tile.texture.map(|id| draw_list::asset_source(id, info)),
                        ..Default::default()
                    },
                );
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let (Some(stream), Some(visible)) = (&mut self.tile_stream, visible_tiles) {
            stream.recycle_visibility(visible);
        }
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
        finish_region!(self, tile_geometry, geometry);
        self.transforms.update(scene);
        if view.mode == "2d" {
            self.transforms.apply_camera_parallax(scene, glam::Vec2::from(view.parallax_delta));
            self.transforms.apply_draw_layers(scene);
        }
        self.controls.retain(|id, entry| entry.is_resident() || self.transforms.contains(id));
        let projection = view.matrix_for_size(self.config.width, self.config.height);
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
        let sorting = profile_region!(self, "MIR sort draw order");
        self.draw.sort(scene, &self.transforms, mode, selected);
        if view.mode == "2d" && view.framing.layer_mask.is_some() {
            self.draw.order.retain(|&i| {
                if let Some(entity) = scene.entities.get(i) { return view.shows_entity(entity); }
                scene.particle_draws.get(i - scene.entities.len())
                    .and_then(|particle| self.transforms.entity_index(particle.owner))
                    .is_some_and(|owner| view.shows_entity(&scene.entities[owner]))
            });
        }
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
        finish_region!(self, sorting, sort);
        let mut flags = if game {
            scene.graphics
        } else {
            Default::default()
        };
        if view.mode != "2d" {
            flags.gi = false;
            flags.ao = false;
        }
        #[cfg(not(feature = "post-fx"))]
        {
            flags.bloom = false;
            flags.aa = false;
        }
        #[cfg(feature = "post-fx")]
        let custom_passes: &[_] = if game && self.material_programs_enabled {
            &scene.post_process
        } else {
            &[]
        };
        #[cfg(feature = "post-fx")]
        if custom_passes.len() > crate::material::MAX_POST_EFFECTS {
            return Err("A scene can run at most eight authored post-processing passes".into());
        }
        #[cfg(feature = "post-fx")]
        let filter = flags.bloom || flags.aa || !custom_passes.is_empty() || !view.effects.is_neutral();
        #[cfg(not(feature = "post-fx"))]
        let filter = false;
        #[cfg(feature = "post-fx")]
        if filter && self.filters.is_none() {
            self.ensure_filters();
        }
        #[cfg(feature = "post-fx")]
        if !custom_passes.is_empty() {
            self.filters.as_mut().unwrap().prepare_authored(&self.device, custom_passes);
        }
        let transport = flags.gi || flags.ao;
        let wall_count = if transport || self.distance_mode != DistanceShadowMode::Polar || scene.entities.iter().any(|e| e.light.is_some()) {
            self.occluders
                .update(scene, &self.silhouettes, |i| self.transforms.at(i))
        } else {
            0
        };
        let walls = &self.occluders.walls[..wall_count];
        let light_count = crate::effects::light_parameters_into(
            scene, |i| self.transforms.at(i), &mut self.light_maps, self.light_limit,
        );
        let revision = self.occluders.shadow_revision();
        let supported = view.mode == "2d" && clip[2] > 0 && clip[3] > 0
            && self.distance_field.is_some();
        let edge = if self.distance_mode == DistanceShadowMode::Adaptive { 512 } else { 1024 };
        let field_size = shadow_inputs::field_size(self.config.width, self.config.height, edge);
        let frame_input = ShadowFrameInput {
            supported,
            field_cached: revision != u64::MAX && self.field_cache_hint == Some((revision, projection)),
            field_pixels: field_size[0] * field_size[1],
            flood_dispatches: field_size[0].max(field_size[1]).next_power_of_two().ilog2() as u8 + 1,
        };
        let mut inputs = shadow_inputs::collect(scene, walls, &self.light_maps[..light_count],
            projection, field_size, [self.config.width, self.config.height], flags.gi,
            matches!(self.distance_mode, DistanceShadowMode::Adaptive | DistanceShadowMode::DistanceField) && supported);
        for (input, cached) in inputs.iter_mut().zip(crate::effects::polar_cache_hits(scene,
            &self.light_maps[..light_count], revision, &self.polar_cache)) {
            input.polar_cached = cached;
        }
        let adaptive = matches!(self.distance_mode, DistanceShadowMode::Adaptive | DistanceShadowMode::DistanceField);
        let legacy = matches!(self.distance_mode, DistanceShadowMode::LegacyCombined | DistanceShadowMode::Debug);
        let classifier = self.shadow_classifier.get(ViewHistoryKey {
            scene: scene.id, camera: view.camera_id, size: [self.config.width, self.config.height], clip,
        });
        let mut plan = if self.distance_mode == DistanceShadowMode::Adaptive {
            classifier.classify(frame_input, &inputs[..light_count])
        } else {
            classifier.classify_forced(ShadowFrameInput {
                supported: frame_input.supported && adaptive, ..frame_input
            }, &inputs[..light_count])
        };
        let needs_field = plan.needs_field || (legacy && (light_count > 0 || self.distance_mode == DistanceShadowMode::Debug));
        let distance_active = supported && needs_field
            && self.distance_field.as_mut().is_some_and(|field| field.prepare(&self.queue, walls, projection));
        if !distance_active {
            plan.fallback_to_polar();
        }
        let distance_build = distance_active && self.distance_field.as_ref().unwrap().needs_update();
        let polar_selected: [bool; MAX_LIGHT_LIMIT] = std::array::from_fn(|i| i < light_count && (!adaptive || plan.needs_polar(i)));
        let polar_rebuilt = crate::effects::build_light_maps_cached(
            scene, walls, &mut self.light_maps[..light_count], &polar_selected[..light_count],
            if wall_count == 0 && !scene.entities.iter().any(|e| e.light.is_some()) { u64::MAX } else { revision },
            &mut self.polar_cache,
        );
        self.shadow_stats = ShadowStats {
            polar_lights: plan.paths[..light_count].iter().filter(|&&p| p == ShadowPath::Polar).count() as u32,
            distance_lights: plan.paths[..light_count].iter().filter(|&&p| p == ShadowPath::DistanceField).count() as u32,
            refined_lights: plan.paths[..light_count].iter().filter(|&&p| p == ShadowPath::Refined).count() as u32,
            eligible_distance_lights: inputs[..light_count].iter().filter(|&&input|
                shadow_classifier::candidate(frame_input, input) == ShadowPath::DistanceField).count() as u32,
            eligible_refined_lights: inputs[..light_count].iter().filter(|&&input|
                shadow_classifier::candidate(frame_input, input) == ShadowPath::Refined).count() as u32,
            polar_rows_built: polar_rebuilt as u32,
            field_built: distance_build,
            field_reused: distance_active && !distance_build,
        };
        let lights = &self.light_maps[..light_count];
        let radiance_active = transport && clip[2] > 0 && clip[3] > 0
            && self.radiance_quality.is_some_and(|quality| {
                self.radiance_cascades.as_mut().is_some_and(|field| field.prepare(
                    &self.device, &self.queue, &self.texture_layout, &self.transport_sampler, view,
                    self.config.width as f32 / self.config.height as f32, flags, walls, lights,
                    framing_active.then_some(projection), quality,
                ))
            });
        let radiance_build = radiance_active && self.radiance_cascades.as_ref().unwrap().needs_update();
        if transport && !radiance_active && clip[2] > 0 && clip[3] > 0 {
            #[cfg(test)]
            let rows = self.transport_rows;
            #[cfg(not(test))]
            let rows = transport::AUTHORED_ROWS;
            let (w, h, map) = self.transport_scratch.gather_projected(
                transport::GridView {
                    view,
                    aspect: self.config.width as f32 / self.config.height as f32,
                    rows,
                    projection: framing_active.then_some(projection),
                },
                flags,
                walls,
                lights,
            );
            if self
                .transport
                .as_ref()
                .is_none_or(|t| t.dimensions() != (w, h))
            {
                self.last_transport.clear();
                self.transport = Some(Self::transport_target(
                    &self.device, &self.texture_layout, &self.transport_sampler, (w, h),
                ));
            }
            if self.last_transport != map {
                self.transport.as_ref().unwrap().write(&self.queue, map);
                self.last_transport.clear();
                self.last_transport.extend_from_slice(map);
            }
        }
        let hud = game
            || scene.entities.iter().any(|e| {
                e.ui.as_ref()
                    .is_some_and(|u| u.toggle_effect.is_some() || u.kind == crate::UiKind::Panel)
            });
        let mut params = [[0f32; 4]; MAX_LIGHT_LIMIT * 3 + 2];
        let mode = MAX_LIGHT_LIMIT * 3;
        params[mode + 1][0] = light_count as f32;
        params[mode + 1][2] = u8::from(distance_active) as f32;
        // No time-dependent uniform writes for legacy materials.
        if scene.entities.iter().any(|entity| entity.visual.as_ref().is_some_and(|visual|
            matches!(visual.material_program, Some(crate::material::MaterialProgram::WgslV2 { .. }))))
        {
            params[mode + 1][1] = if scene.material_time.is_finite() { scene.material_time } else { 0. };
        }
        params[mode][0] = u8::from(scene.monochrome_materials) as f32;
        if (flags.gi || flags.ao) && clip[2] > 0 && clip[3] > 0 {
            params[mode][2] = 1. / self.config.width as f32;
            params[mode][3] = 1. / self.config.height as f32;
        }
        for (i, light) in lights.iter().enumerate() {
            params[i * 3] = [light.center.x, light.center.y, light.radius, -1.];
            params[i * 3 + 2] = light.color;
            if let Some((axis, spread)) = light.cone {
                params[i * 3] = [light.center.x, light.center.y, light.radius, 1.];
                params[i * 3 + 1] = [axis.x, axis.y, spread, 0.];
                params[i * 3 + 2] = light.color;
                params[mode][1] = 1.;
            }
            params[i * 3 + 1][3] = light.height;
            let route = if legacy && distance_active { 4 } else { plan.paths[i] as u8 };
            params[i * 3][3] *= f32::from(route + 1);
        }
        let lamps_changed = self.last_lamps != Some(params);
        if lamps_changed {
            let bytes = bytemuck::cast_slice(&params);
            if !self.try_shared_upload(&self.lamp_data, bytes) {
                self.queue.write_buffer(&self.lamp_data, 0, bytes);
            }
            self.last_lamps = Some(params);
        }
        let pass = draw_list::EntityPass {
            game,
            selected,
            two_dimensional: view.mode == "2d",
            projection,
            light_count,
        };
        // The list and transforms leave `self` while the entity pass borrows the renderer's resources.
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
        let entity_geometry = profile_region!(self, "MIR entity geometry");
        let mut list = std::mem::take(&mut self.draw);
        let transforms = std::mem::take(&mut self.transforms);
        if let Some(paths) = &mut self.vector_cache { paths.begin_view(); }
        let built = list.entities(scene, &transforms, self, &pass);
        self.transforms = transforms;
        self.draw = list;
        let has_hud_draws = built?;
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
        finish_region!(self, entity_geometry, geometry);
        let scan = game && scene.entities.iter().any(|entity| entity.scanlines);
        let grain = game && scene.entities.iter().any(|entity| entity.film_grain);
        let flat_pass = camera_output.is_none()
            && game
            && view.mode == "2d"
            && !clipped
            && !distance_active
            && flags.disabled()
            && scene.post_process.is_empty()
            && view.effects.is_neutral()
            && !scene.monochrome_materials
            && !scan
            && !grain;
        let simple_pass = flat_pass && light_count == 0;
        #[cfg(not(target_arch = "wasm32"))]
        if simple_pass && !self.caption_frames.is_empty() && self.capture_path.is_none()
            && !view.has_overlays() && !self.camera_targets.active() && !self.is_device_lost()
            && self.visibility.is_none() && self.bindless.is_none() && self.vector_cache.is_none()
            && matches!(self.timing_mode, TimingMode::Disabled)
            && let Some(draw) = OffscreenDraw::from_batches(&self.draw.batches, &self.controls, &self.textures, scene.smooth_sprites, self.draw.quads.len() as u32)
            && let Some(cached) = self.caption_frames.iter().find(|item| {
                item.draw == draw && item.camera == projection.to_cols_array() && item.lamps == params
                    && bytemuck::cast_slice::<_, u8>(&item.geometry) == bytemuck::cast_slice::<_, u8>(&self.draw.quads)
            })
        {
            let stats = cached.stats;
            if let Some(surface) = &self.surface {
                self.surface_image_valid = false;
                let Some(frame) = self.acquire(surface)? else { return Ok(()) };
                let mut encoder = self.frame_encoder("MIR prepared caption");
                cached.image.copy_to(&mut encoder, &frame.texture);
                let submission = self.submit_frame(encoder);
                self.finish_frame(Some(frame), submission)?;
            } else {
                self.caption_output = Some(cached.image.texture.clone());
                self.retained_offscreen_frames = self.retained_offscreen_frames.saturating_add(1);
                self.presented_frames = self.presented_frames.saturating_add(1);
            }
            self.frame_stats = stats;
            self.presented_solid_frame = None;
            self.last_camera_effects = view.effects;
            return Ok(());
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64", feature = "zero-alloc"))]
        if flat_pass && (light_count == 0 || (wall_count == 0 && params[mode][1] == 0.)) && self.capture_path.is_none() && self.frame_image.is_none()
            && !view.has_overlays() && !self.camera_targets.active() && !self.is_device_lost()
            && self.visibility.is_none() && self.bindless.is_none() && self.vector_cache.is_none()
            && matches!(self.timing_mode, TimingMode::Disabled)
            && self.bundle_compilation == draw_bundle::Compilation::Resident
            && let Some((_, plane)) = self.motion.as_mut().and_then(|planes| planes.iter_mut().find(|(id, plane)| *id == scene.id && plane.matches_lamp(light_count, &params)))
            && let Some((texture, changed)) = plane.draw(&self.queue, &self.draw, &self.controls, projection, view.grid, after_grid, || {
                // The previous drawable copy may still own the shared source.
                if let Some(pending) = &mut self.game_submissions
                    && let Some(last) = pending[0].take()
                {
                    let _ = self.device.poll(wgpu::Maintain::WaitForSubmissionIndex(last));
                }
            })
        {
            if let Some(surface) = &self.surface {
                self.surface_image_valid = false;
                let Some(frame) = self.acquire(surface)? else { return Ok(()) };
                let mut encoder = self.frame_encoder("MIR moving sprites");
                encoder.copy_texture_to_texture(texture.as_image_copy(), frame.texture.as_image_copy(), texture.size());
                let submission = self.submit_frame(encoder);
                self.finish_frame(Some(frame), submission)?;
            } else {
                if !changed && self.caption_output.as_ref() == Some(&texture) {
                    self.retained_offscreen_frames = self.retained_offscreen_frames.saturating_add(1);
                }
                self.caption_output = Some(texture);
                self.presented_frames = self.presented_frames.saturating_add(1);
            }
            self.moving_frames = self.moving_frames.saturating_add(1);
            self.frame_stats = FrameStats {
                world_draws: draw_list::world_batches(&self.draw.batches, false, true).count() as u32,
                hud_draws: draw_list::hud_batches(&self.draw.batches).count() as u32,
                world_texture_bindings: 1,
                quads: self.draw.quads.len() as u32, ..Default::default()
            };
            self.presented_solid_frame = None;
            self.last_camera_effects = view.effects;
            return Ok(());
        }
        let solid_eligible = simple_pass && !view.grid && self.solid_rasterizer_verified
            && self.surface.is_some() && !has_hud_draws;
        let solid_frame = solid_eligible.then(|| {
            solid_frame::SolidFrame::new(&self.draw, projection, self.config.width, self.config.height)
        }).flatten();
        if retain_matching_pixels
            && self.can_reuse_frame(scene)
            && solid_frame.is_some()
            && solid_frame == self.presented_solid_frame
        {
            self.retained_solid_frames = self.retained_solid_frames.saturating_add(1);
            return Ok(());
        }
        #[cfg(all(feature = "zero-alloc", target_os = "macos"))]
        let metal_geometry = if solid_eligible && solid_frame.is_none() {
            solid_frame::metal_geometry(&self.draw, projection)
        } else {
            None
        };
        if let Some(bindless) = &mut self.bindless {
            if let Some(old) = bindless.prepare(
                &self.device, &self.pages, &self.textures, &self.white,
                [&self.sampler, &self.transport_sampler],
            ) {
                for draws in &mut self.world_draws {
                    draws.retire_textures(&old);
                }
            }
            if game {
                bindless.merge(&mut self.draw);
            }
        }
        // Offscreen callers and the editor can submit scenes without loading a package.
        // Resolve their actual batches before encoding. Do not build world pipelines
        // for the HUD, bindless draws or light discs.
        let mut needs = PipelineNeeds::default();
        for (_, style) in &self.draw.batches {
            if !draw_list::is_world(style, false, hud) {
                if !game {
                    if style.msdf {
                        needs.msdf |= blend_bit(crate::BlendMode::Alpha);
                    } else {
                        needs.sprites |= blend_bit(crate::BlendMode::Alpha);
                    }
                }
                continue;
            }
            match style.texture {
                Some(TextureSource::Bindless | TextureSource::Vector(_)) => continue,
                Some(TextureSource::LightDepth) => {
                    needs.lighting = true;
                    continue;
                }
                Some(TextureSource::Reflection) => needs.water = true,
                _ => {}
            }
            let mode = blend_bit(style.blend);
            if style.msdf {
                needs.msdf |= mode;
            } else if let Some(slot) = style.material
                && let Ok(pipelines) = &mut self.material_pipelines[slot].pipeline
            {
                pipelines.ensure(&self.device, &self.primitive_layout, self.config.format, mode);
            } else {
                needs.sprites |= mode;
            }
        }
        self.primitives.prepare_world(
            &self.device, &self.primitive_layout, self.config.format, needs, self.parallel_pipelines,
        );
        if scan || grain {
            self.overlays.get_or_insert_with(|| OverlayPipelines::new(
                &self.device, self.config.format, self.adapter_backend, SCANLINES_SHADER, None,
            ));
        }
        let quads = self.draw.quads.len() as u32;
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
        let upload = profile_region!(self, "MIR instance and camera upload");
        let camera = projection.to_cols_array();
        let camera_changed = self.last_camera != Some(camera);
        if camera_changed {
            let bytes = bytemuck::cast_slice(&camera);
            if !self.try_shared_upload(&self.camera, bytes) {
                self.queue.write_buffer(&self.camera, 0, bytes);
            }
            self.last_camera = Some(camera);
        }
        let mut quads_changed = false;
        if !self.draw.quads.is_empty() {
            self.prepare_quads(self.draw.quads.len(), true)?;
        }
        let quad_buffer = if quad_slot == Some(1) {
            self.alternate_quads.as_ref().expect("second instance buffer")
        } else {
            &self.quads
        };
        if !self.draw.quads.is_empty() {
            let current: &[u8] = bytemuck::cast_slice(&self.draw.quads);
            let uploaded: &[u8] = bytemuck::cast_slice(&self.uploaded_quads);
            if quad_slot.is_some() {
                quads_changed = true;
                #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
                if let Some(profiler) = &mut self.profiler {
                    profiler.cpu.instance_upload_bytes += current.len();
                }
                #[cfg(feature = "zero-alloc")]
                if !self.queue.try_write_idle_buffer(quad_buffer, current) {
                    for (index, chunk) in current.chunks(UPLOAD_CHUNK).enumerate() {
                        self.queue.write_buffer(quad_buffer, (index * UPLOAD_CHUNK) as u64, chunk);
                    }
                }
                self.uploaded_quads.clear();
            } else if uploaded.get(..current.len()) != Some(current) {
                quads_changed = true;
                let bytes = if self.try_shared_upload(&self.quads, current) {
                    current.len()
                } else if self.visibility.is_some() {
                    visibility::upload_changed(&self.queue, &self.quads, &self.uploaded_quads, &self.draw.quads)
                } else {
                    // Bounded chunks use the reserved upload pool.
                    for (index, chunk) in current.chunks(UPLOAD_CHUNK).enumerate() {
                        self.queue.write_buffer(&self.quads, (index * UPLOAD_CHUNK) as u64, chunk);
                    }
                    current.len()
                };
                #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
                if let Some(profiler) = &mut self.profiler {
                    profiler.cpu.instance_upload_bytes += bytes;
                }
                let _ = bytes;
                std::mem::swap(&mut self.uploaded_quads, &mut self.draw.quads);
            }
        }
        let batches = &self.draw.batches;
        let visible = clip[2] > 0 && clip[3] > 0;
        let reflect = visible && batches.iter()
            .any(|(_, style)| style.texture == Some(TextureSource::Reflection));
        let visibility_dispatch = if let Some(visibility) = &mut self.visibility {
            if game && visible {
                let occluder = if view.mode == "2d" && !reflect && !flags.bloom && quads != 0 {
                    visibility::opaque_candidate(batches, &self.uploaded_quads[..quads as usize])
                } else {
                    None
                };
                visibility.prepare(
                    &self.device,
                    &self.queue,
                    &self.camera,
                    quad_buffer,
                    visibility::FrameInput {
                        batches,
                        quads,
                        occluder,
                        inputs_changed: camera_changed || quads_changed,
                    },
                )
            } else {
                visibility.invalidate();
                None
            }
        } else {
            None
        };
        if let Some(dispatch) = visibility_dispatch {
            #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
            if let Some(profiler) = &mut self.profiler {
                profiler.cpu.visibility_upload_bytes += dispatch.uploaded_bytes;
            }
            let _ = dispatch.uploaded_bytes;
        }
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
        finish_region!(self, upload, upload);
        let stats = FrameStats {
            world_draws: draw_list::world_batches(batches, false, hud).count() as u32,
            reflection_draws: if reflect {
                draw_list::world_batches(batches, true, hud).count() as u32
            } else {
                0
            },
            hud_draws: if hud && has_hud_draws {
                draw_list::hud_batches(batches).count() as u32
            } else {
                0
            },
            quads,
            ..Default::default()
        };
        // Only reuse the private target for a complete, unprofiled game pass.
        // The grid, if enabled, is part of the compared vertex data.
        // Preparation renders into a different scratch target. Never retain it.
        #[cfg(target_arch = "wasm32")]
        let offscreen_draw = None;
        #[cfg(not(target_arch = "wasm32"))]
        let offscreen_draw = if simple_pass
            && self.adapter_backend == wgpu::Backend::Metal
            && self.surface.is_none() && self.offscreen.is_some()
            && self.bundle_compilation == draw_bundle::Compilation::Resident
            && self.capture_path.is_none() && self.visibility.is_none()
            && self.bindless.is_none() && self.vector_cache.is_none()
            && matches!(self.timing_mode, TimingMode::Disabled)
            && !view.has_overlays() && !self.camera_targets.active()
            && !self.is_device_lost()
        {
            OffscreenDraw::from_batches(batches, &self.controls, &self.textures, scene.smooth_sprites, quads)
        } else {
            None
        };
        if offscreen_draw.is_some() && previous_draw == offscreen_draw
            && !camera_changed && !lamps_changed && !quads_changed
        {
            self.offscreen_draw = offscreen_draw;
            self.retained_offscreen_frames = self.retained_offscreen_frames.saturating_add(1);
            self.presented_frames = self.presented_frames.saturating_add(1);
            // last_frame_stats describes the image still on the target. No
            // replacement draw list was submitted, so keep its binding counts too.
            return Ok(());
        }
        let frame = if camera_output.is_none() && let Some(surface) = &self.surface {
            self.surface_image_valid = false;
            let Some(frame) = self.acquire(surface)? else { return Ok(()) };
            Some(frame)
        } else {
            None
        };
        // A frame the surface could not provide records nothing, so it keeps the previous counts.
        self.frame_stats = stats;
        if reflect && self.reflection.is_none() {
            self.reflection = Some(self.create_reflection());
        }
        let output = camera_output.map(|(texture, _)| texture).or(frame.as_ref().map(|f| &f.texture))
            .or(self.offscreen.as_ref())
            .unwrap();
        if !reflect {
            self.world_draws[1].clear();
        }
        if !hud || !has_hud_draws {
            self.hud_draws.clear();
        }
        let surface_view = frame.as_ref().filter(|_| self.frame_image.is_none())
            .map(|frame| {
                #[cfg(feature = "zero-alloc")]
                if cfg!(target_os = "macos") && self.adapter_backend == wgpu::Backend::Metal {
                    return frame.color_attachment();
                }
                self.surface_texture_view(frame)
            });
        let target = camera_output.map(|(_, view)| view)
            .or(self.frame_image.as_ref().map(|image| &image.view))
            .or(surface_view.as_ref())
            .or(self.offscreen_view.as_ref())
            .unwrap();
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
        let encode = profile_region!(self, "MIR encode render passes");
        let mut encoder = self.frame_encoder("MIR frame");
        if let Some(paths) = &self.vector_cache { paths.encode(&mut encoder); }
        let clear = Self::world_clear(scene.monochrome_materials);
        #[cfg(all(feature = "zero-alloc", target_os = "macos"))]
        if self.frame_image.is_none() && let Some(acquired) = frame.as_ref() {
            let recorded = if let Some(solid) = solid_frame.as_ref() {
                let (rects, count) = solid.metal_rects(self.config.width, self.config.height);
                encoder.try_draw_solid_surface(acquired, clear, Mat4::IDENTITY.to_cols_array_2d(), &rects[..count])
            } else if let Some((rects, count)) = metal_geometry {
                let recorded = encoder.try_draw_solid_surface(acquired, clear, projection.to_cols_array_2d(), &rects[..count]);
                if recorded {
                    self.metal4_uncertain_coverage_frames += 1;
                }
                recorded
            } else {
                false
            };
            if recorded {
                #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
                finish_region!(self, encode, encode);
                let submission = self.submit_frame(encoder);
                if let Some(path) = self.capture_path.take() {
                    self.save_png(output, &path)?;
                }
                self.finish_frame(frame, submission)?;
                self.presented_solid_frame = solid_frame;
                self.last_camera_effects = view.effects;
                return Ok(());
            }
        }
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
        let mut pass_batch = self.profiler.as_mut()
            .and_then(|profiler| profiler.begin(self.presented_frames + 1, view.camera_id));
        let transport_group = if radiance_active {
            self.radiance_cascades.as_ref().unwrap().group()
        } else {
            self.transport.as_ref().map_or(&self.white.bind_group, |field| &field.group)
        };
        let has_controls = hud && has_hud_draws;
        let hud_depth_reset = self.overlays.as_ref().and_then(|p| p.hud_depth_reset.as_ref()).filter(|_| {
            game && has_controls && !scan && !grain && !filter
        });
        #[cfg(not(target_arch = "wasm32"))]
        let hud_depth_reset = hud_depth_reset.filter(|_| self.viewport_timer.is_none());
        let plan = self.graph_cache.view(graph::ViewKey {
            visibility: match visibility_dispatch {
                Some(dispatch) if dispatch.compute => graph::Visibility::Cull,
                Some(_) => graph::Visibility::Resident,
                None => graph::Visibility::Direct,
            },
            distance_field: distance_build,
            distance_cached: distance_active && !distance_build,
            distance_debug: distance_active && self.distance_mode == DistanceShadowMode::Debug,
            radiance_cascades: radiance_build,
            radiance_cached: radiance_active && !radiance_build,
            reflection_levels: if reflect { self.reflection.as_ref().unwrap().levels.len() as u8 } else { 0 },
            bloom: flags.bloom,
            fxaa: flags.aa,
            camera: if view.effects.is_neutral() { graph::CameraFilter::Neutral }
                else if view.effects.blur_radius == 0 { graph::CameraFilter::Color }
                else { graph::CameraFilter::Blur },
            #[cfg(feature = "post-fx")]
            authored: custom_passes.len() as u8,
            #[cfg(not(feature = "post-fx"))]
            authored: 0,
            overlay: visible && (scan || grain),
            hud: visible && has_controls && hud_depth_reset.is_none(),
            copy_to_output: camera_output.is_none() && self.frame_image.is_some(),
        })?;
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
        let mut diagnostics = self.diagnostic_frame.as_ref().map(|frame| {
            if let Some(batch) = &mut pass_batch {
                batch.view = Some(frame.views.len());
            }
            profiling::RenderView::plan(&plan, view.camera_id, false)
        });
        #[cfg(feature = "post-fx")]
        if filter {
            let filters = self.filters.as_mut().unwrap();
            filters.prepare_targets(&self.device, plan.full_slots, plan.quarter_slots);
            filters.prepare_camera(&self.queue, view.effects, clip);
        }
        if has_controls {
            for (range, style) in draw_list::hud_batches(&self.draw.batches) {
                let pipeline = if game {
                    &self.primitives.game_hud_pipeline
                } else if style.msdf {
                    self.primitives.msdf.color[0].as_ref().expect("MSDF alpha pipeline prepared with font pages")
                } else {
                    self.primitives.sprites.color[0].as_ref().unwrap()
                };
                let group = match &style.texture {
                    Some(TextureSource::DebugWire) => &self.white.bind_group,
                    Some(TextureSource::Control(id)) => &self.controls[id].active().bind_group,
                    Some(TextureSource::ViewportControl(id)) => self.camera_targets.binding(*id, scene.smooth_sprites)
                        .unwrap_or(&self.white.bind_group),
                    _ => continue,
                };
                self.hud_draws.push(pipeline, group, range.clone());
            }
            self.hud_draws.prepare(&self.device, draw_bundle::Bindings {
                camera: self.bind_group.clone(),
                lighting: (!game).then(|| (self.lamp_group.clone(), transport_group.clone())),
                quads: quad_buffer.clone(),
                indirect: None,
                format: self.config.format,
                emission: false,
            }, bundle_compilation);
        }
        for (index, step) in plan.steps.iter().enumerate() {
            #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
            let started = diagnostics.as_ref().map(|_| std::time::Instant::now());
            #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
            if let Some(batch) = &pass_batch && batch.view.is_some() {
                batch.step.set(Some(index));
            }
            let _ = index;
            match step.kind {
                graph::PassKind::Visibility => {
                    let label = "MIR visibility";
                    let timestamps = pass_timestamps!(pass_batch.as_ref(), label, None).map(|writes| {
                        wgpu::ComputePassTimestampWrites {
                            query_set: writes.query_set,
                            beginning_of_pass_write_index: writes.beginning_of_pass_write_index,
                            end_of_pass_write_index: writes.end_of_pass_write_index,
                        }
                    });
                    self.visibility.as_mut().unwrap().encode(
                        &mut encoder, visibility_dispatch.unwrap(), label, timestamps,
                    );
                }
                graph::PassKind::DistanceField => {
                    self.distance_field.as_ref().unwrap().encode_with_timestamps(
                        &mut encoder, pass_timestamps!(pass_batch.as_ref(), "MIR distance field", None),
                    );
                }
                graph::PassKind::RadianceCascades => {
                    self.radiance_cascades.as_ref().unwrap().encode(
                        &mut encoder,
                        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
                        pass_batch.as_ref(),
                    );
                }
                graph::PassKind::Reflection | graph::PassKind::World => {
                    let reflect_pass = step.kind == graph::PassKind::Reflection;
                    let color = if reflect_pass {
                        &self.reflection.as_ref().unwrap().levels[0].0
                    } else {
                        #[cfg(feature = "post-fx")]
                        {
                            match step.writes[0] {
                                graph::Attachment::Fixed(graph::Storage::ViewColor) => target,
                                attachment => self.filters.as_ref().unwrap().color_view(attachment, target),
                            }
                        }
                        #[cfg(not(feature = "post-fx"))]
                        { target }
                    };
                    #[cfg(feature = "post-fx")]
                    let mask = (step.writes.len() == 3).then(|| {
                        self.filters.as_ref().unwrap().color_view(step.writes[1], target)
                    });
                    #[cfg(not(feature = "post-fx"))]
                    let mask: Option<&wgpu::TextureView> = None;
                    let attachments = [
                        Some(wgpu::RenderPassColorAttachment {
                            view: color,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(clear),
                                store: wgpu::StoreOp::Store,
                            },
                        }),
                        mask.map(|view| wgpu::RenderPassColorAttachment {
                            view,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                                store: wgpu::StoreOp::Store,
                            },
                        }),
                    ];
                    let label = if reflect_pass { "Water reflection source" } else { "MIR viewport" };
                    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some(label),
                        color_attachments: &attachments[..if mask.is_some() { 2 } else { 1 }],
                        depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                            view: &self.depth,
                            depth_ops: Some(wgpu::Operations {
                                load: wgpu::LoadOp::Clear(1.),
                                // No later pass reads world depth. Keep the Vulkan pass
                                // key stable when controls appear for the first time.
                                store: if !reflect_pass && (hud_depth_reset.is_some()
                                    || inline_desktop_controls(self.adapter_backend)) {
                                    wgpu::StoreOp::Discard
                                } else {
                                    wgpu::StoreOp::Store
                                },
                            }),
                            stencil_ops: None,
                        }),
                        timestamp_writes: pass_timestamps!(pass_batch.as_ref(), label, {
                            #[cfg(not(target_arch = "wasm32"))]
                            {
                                self.viewport_timer
                                    .as_ref()
                                    .filter(|_| !reflect_pass)
                                    .map(timing::ViewportTimer::writes)
                            }
                            #[cfg(target_arch = "wasm32")]
                            None
                        }),
                        occlusion_query_set: None,
                    });
                    if clip[2] == 0 || clip[3] == 0 { continue; }
                    if clipped {
                        pass.set_scissor_rect(clip[0], clip[1], clip[2], clip[3]);
                    }
                    let draws = &mut self.world_draws[usize::from(reflect_pass)];
                    for (batch, (range, style)) in draw_list::indexed_world_batches(&self.draw.batches, reflect_pass, hud) {
                        let args = visibility_dispatch.map(|_| batch as u64 * 16);
                        let table = (style.texture == Some(TextureSource::Bindless))
                            .then(|| self.bindless.as_ref().expect("bindless batch"));
                        let group = match &style.texture {
                            Some(TextureSource::Vector(slot)) => &self.vector_cache.as_ref().unwrap().entries[*slot].group,
                            Some(TextureSource::Bindless) => table.unwrap().group(scene.smooth_sprites),
                            Some(TextureSource::DebugWire) => unreachable!("debug wires draw in the controls pass"),
                            Some(TextureSource::LightDepth) => &self.white.bind_group,
                            Some(TextureSource::Reflection) if reflect_pass => {
                                draws.push_with_args(self.primitives.water_capture_mask.as_ref().expect("reflection mask prepared"), &self.white.bind_group, range.clone(), args);
                                continue;
                            }
                            Some(TextureSource::Reflection) => &self.reflection.as_ref().unwrap().sampled,
                            Some(TextureSource::Control(id)) => &self.controls[id].active().bind_group,
                            Some(TextureSource::Viewport(id) | TextureSource::ViewportControl(id)) =>
                                self.camera_targets.binding(*id, scene.smooth_sprites).unwrap_or(&self.white.bind_group),
                            Some(TextureSource::Page(page)) => {
                                let texture = &self.pages[*page as usize];
                                if scene.smooth_sprites {
                                    texture.smooth_bind_group.as_ref().unwrap_or(&texture.bind_group)
                                } else {
                                    &texture.bind_group
                                }
                            }
                            Some(TextureSource::Filtered(id)) => &self.textures[id].quality.as_ref().unwrap().bind,
                            Some(TextureSource::Asset(id)) => {
                                let texture = self.textures.get(id).unwrap_or(&self.white);
                                if scene.smooth_sprites {
                                    texture.smooth_bind_group.as_ref().unwrap_or(&texture.bind_group)
                                } else {
                                    &texture.bind_group
                                }
                            }
                            Some(TextureSource::Mapped(base, maps)) =>
                                &self.material_maps[&(*base, *maps, scene.smooth_sprites)],
                            None => &self.white.bind_group,
                        };
                        let direct = style.texture == Some(TextureSource::LightDepth);
                        let sprites = if matches!(style.texture, Some(TextureSource::Vector(_))) {
                            &self.vector_cache.as_ref().unwrap().pipelines
                        } else if let Some(table) = table {
                            self.frame_stats.bindless_draws += 1;
                            &table.pipelines
                        } else if style.msdf {
                            &self.primitives.msdf
                        } else {
                            style.material.and_then(|slot| self.material_pipelines[slot].pipeline.as_ref().ok())
                                .unwrap_or(&self.primitives.sprites)
                        };
                        let mode = style.blend as usize;
                        let built = "blend pipelines are built after the entity pass";
                        let pipeline = if direct {
                                &self.primitives.lighting.as_ref().expect(built).direct
                            } else {
                                sprites.color[mode].as_ref().expect(built)
                            };
                        #[cfg(feature = "post-fx")]
                        let pipeline = if mask.is_none() {
                                pipeline
                            } else if direct {
                                &self.primitives.lighting.as_ref().expect(built).emissive
                            } else {
                                sprites.bloom[mode].as_ref().expect(built)
                            };
                        draws.push_with_args(pipeline, group, range.clone(), args);
                    }
                    let (vertices, indirect) = visibility_dispatch.map_or((quad_buffer, None), |_| {
                        let (visible, args) = self.visibility.as_ref().unwrap().buffers();
                        (visible, Some(args.clone()))
                    });
                    draws.prepare(&self.device, draw_bundle::Bindings {
                        camera: self.bind_group.clone(),
                        lighting: Some((self.lamp_group.clone(), transport_group.clone())),
                        quads: vertices.clone(),
                        indirect,
                        format: self.config.format,
                        emission: mask.is_some(),
                    }, bundle_compilation);
                    self.frame_stats.world_texture_bindings += draws.texture_changes();
                    draws.draw(&mut pass);
                    if !reflect_pass && let Some(reset) = hud_depth_reset {
                        // Preserve the independent HUD depth test without another render pass.
                        pass.set_pipeline(reset);
                        pass.draw(0..3, 0..1);
                        self.hud_draws.draw(&mut pass);
                    }
                }
                graph::PassKind::ReflectionMip(index) => {
                    self.reflection.as_ref().unwrap().encode_mip(
                        index,
                        &mut encoder,
                        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
                        pass_batch.as_ref(),
                    );
                }
                #[cfg(feature = "post-fx")]
                graph::PassKind::Filter(effect) => {
                    self.filters.as_ref().unwrap().encode(
                        step,
                        effect,
                        &mut encoder,
                        filters::FilterView {
                            output: target,
                            authored: custom_passes,
                            clip,
                        },
                        #[cfg(not(target_arch = "wasm32"))]
                        self.camera_effect_timer.as_ref(),
                        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
                        pass_batch.as_ref(),
                    );
                }
                graph::PassKind::Overlay => {
                    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("Post-process scanlines"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: target,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Load,
                                store: wgpu::StoreOp::Store,
                            },
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: pass_timestamps!(pass_batch.as_ref(), "Post-process scanlines", None),
                        occlusion_query_set: None,
                    });
                    if clipped {
                        pass.set_scissor_rect(clip[0], clip[1], clip[2], clip[3]);
                    }
                    if scan {
                        pass.set_pipeline(&self.overlays.as_ref().expect("overlay prepared").post);
                        pass.draw(0..3, 0..1);
                    }
                    if grain {
                        pass.set_pipeline(&self.overlays.as_ref().expect("overlay prepared").grain);
                        let seed = (self.presented_frames.saturating_add(self.retained_solid_frames) % 65521) as u32;
                        pass.draw(0..3, seed..seed + 1);
                    }
                }
                graph::PassKind::Hud => {
                    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("Game controls"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: target,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Load,
                                store: wgpu::StoreOp::Store,
                            },
                        })],
                        depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                            view: &self.depth,
                            depth_ops: Some(wgpu::Operations {
                                load: wgpu::LoadOp::Clear(1.),
                                store: wgpu::StoreOp::Discard,
                            }),
                            stencil_ops: None,
                        }),
                        timestamp_writes: pass_timestamps!(pass_batch.as_ref(), "Game controls", None),
                        occlusion_query_set: None,
                    });
                    if clipped {
                        pass.set_scissor_rect(clip[0], clip[1], clip[2], clip[3]);
                    }
                    self.hud_draws.draw(&mut pass);
                }
                graph::PassKind::DistanceDebug => {
                    self.distance_field.as_ref().unwrap().encode_debug(&mut encoder, target);
                }
                graph::PassKind::PresentCopy => {
                    self.frame_image.as_ref().unwrap().copy_to(&mut encoder, output);
                }
                _ => unreachable!("view render plan contains a non-view pass"),
            }
            #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
            if let Some(started) = started {
                diagnostics.as_mut().unwrap().passes[index].cpu_ms = Some(started.elapsed().as_secs_f64() * 1000.);
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(timer) = &self.viewport_timer {
            timer.resolve_inline(&mut encoder);
        }
        #[cfg(all(feature = "post-fx", not(target_arch = "wasm32")))]
        if !view.effects.is_neutral() && let Some(timer) = &self.camera_effect_timer {
            timer.resolve_inline(&mut encoder);
        }
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
        if let Some(batch) = &mut pass_batch {
            if diagnostics.is_some() && visibility_dispatch.is_some() {
                let (_, args) = self.visibility.as_ref().unwrap().buffers();
                batch.capture_cull(&mut encoder, args,
                    self.draw.batches.iter().map(|(_, style)| draw_list::is_world(style, false, hud)));
            }
            batch.resolve_inline(&mut encoder);
        }
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
        if let Some(mut view) = diagnostics {
            let before = if visible {
                draw_list::world_batches(&self.draw.batches, false, hud)
                    .map(|(range, _)| range.end - range.start).sum()
            } else {
                0
            };
            view.instances_before = Some(before);
            view.indirect = visibility_dispatch.is_some();
            view.instances_after = (!view.indirect).then_some(before);
            view.draws = self.frame_stats;
            view.gpu_pending = pass_batch.as_ref().is_some_and(|batch| batch.readback_bytes() != 0);
            use profiling::TexturePath;
            view.textures = if view.draws.bindless_draws != 0 {
                TexturePath::Bindless
            } else if let Some(bindless) = &self.bindless {
                if bindless.over_capacity(self.gpu_textures()) { TexturePath::SlotLimit }
                else { TexturePath::NoCompatibleRuns }
            } else if self.bindless_requested {
                TexturePath::Unsupported
            } else {
                TexturePath::Disabled
            };
            self.diagnostic_frame.as_mut().unwrap().views.push(view);
        }
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
        finish_region!(self, encode, encode);
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
        let submit = profile_region!(self, "MIR submit render commands");
        let submission = self.submit_frame(encoder);
        if let Some(paths) = &mut self.vector_cache { paths.submitted(); }
        if radiance_build {
            self.radiance_cascades.as_mut().unwrap().mark_submitted();
        }
        if distance_build {
            self.distance_field.as_mut().unwrap().mark_submitted();
            self.field_cache_hint = Some((revision, projection));
        }
        #[cfg(all(feature = "render-profiling", not(target_arch = "wasm32")))]
        {
            finish_region!(self, submit, submit);
            if let Some(batch) = pass_batch {
                self.profiler.as_mut().unwrap().submitted(batch, &self.queue);
            }
        }
        if camera_output.is_some() {
            // Each subview reuses prepared draw and upload resources. Finish that work
            // before lending the same storage to the next view.
            #[cfg(not(target_arch = "wasm32"))]
            let _ = self.device.poll(wgpu::Maintain::WaitForSubmissionIndex(submission));
            #[cfg(target_arch = "wasm32")]
            let _ = submission;
            return Ok(());
        }
        if let Some(path) = self.capture_path.take() {
            self.save_png(output, &path)?;
        }
        self.finish_frame(frame, submission)?;
        self.caption_output = None;
        self.offscreen_draw = offscreen_draw;
        self.presented_solid_frame = solid_frame;
        self.last_camera_effects = view.effects;
        Ok(())
    }
    fn read_pixels(&self, texture: &wgpu::Texture, output_bgra: bool) -> Result<Vec<u8>, String> {
        use wgpu::TextureFormat::*;
        let bgra = match self.config.format {
            Bgra8Unorm | Bgra8UnormSrgb => true,
            Rgba8Unorm | Rgba8UnormSrgb => false,
            _ => return Err("Unsupported screenshot format".into()),
        };
        if !self.config.usage.contains(wgpu::TextureUsages::COPY_SRC) {
            return Err("Surface does not support frame capture".into());
        }
        let (w, h) = (self.config.width, self.config.height);
        let stride = (w * 4).div_ceil(256) * 256;
        let size = u64::from(stride) * u64::from(h);
        let mut staging = self
            .readback
            .lock()
            .map_err(|_| "Frame capture interrupted")?;
        if staging.as_ref().is_none_or(|buffer| buffer.size() != size) {
            *staging = Some(self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("Frame capture"),
                size,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            }));
        }
        let buffer = staging.as_ref().unwrap();
        let mut enc = self.device.create_command_encoder(&Default::default());
        enc.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride),
                    rows_per_image: Some(h),
                },
            },
            texture.size(),
        );
        self.queue.submit(Some(enc.finish()));
        let slice = buffer.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        let _ = self.device.poll(wgpu::Maintain::Wait);
        rx.recv()
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for row in slice.get_mapped_range().chunks_exact(stride as usize) {
            rgba.extend_from_slice(&row[..(w * 4) as usize]);
        }
        buffer.unmap();
        if bgra != output_bgra {
            for pixel in rgba.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
        }
        Ok(rgba)
    }
    fn grid(&mut self, view: &View) {
        let extent = 30.;
        let width = 0.008;
        for i in -30..=30 {
            let x = i as f32;
            let color = if i == 0 {
                [0.18, 0.35, 0.3, 1.]
            } else {
                [0.07, 0.085, 0.11, 1.]
            };
            if view.mode == "3d" {
                quad(
                    &mut self.draw.quads,
                    [
                        [x - width, 0., -extent],
                        [x + width, 0., -extent],
                        [x + width, 0., extent],
                        [x - width, 0., extent],
                    ],
                    Mat4::IDENTITY,
                    color,
                );
                quad(
                    &mut self.draw.quads,
                    [
                        [-extent, 0., x - width],
                        [extent, 0., x - width],
                        [extent, 0., x + width],
                        [-extent, 0., x + width],
                    ],
                    Mat4::IDENTITY,
                    color,
                );
            } else {
                quad(
                    &mut self.draw.quads,
                    [
                        [x - width, -extent, -0.1],
                        [x + width, -extent, -0.1],
                        [x + width, extent, -0.1],
                        [x - width, extent, -0.1],
                    ],
                    Mat4::IDENTITY,
                    color,
                );
                quad(
                    &mut self.draw.quads,
                    [
                        [-extent, x - width, -0.1],
                        [extent, x - width, -0.1],
                        [extent, x + width, -0.1],
                        [-extent, x + width, -0.1],
                    ],
                    Mat4::IDENTITY,
                    color,
                );
            }
        }
    }
}
impl draw_list::Resources for Renderer {
    fn filtered(&self, id: Uuid) -> Option<&[[f32; 4]]> {
        Some(&self.textures.get(&id)?.quality.as_ref()?.bounds)
    }
    fn vector_path(&mut self, path: &crate::vector_path::VectorPath, direct: bool, blend: crate::BlendMode, clip: Mat4) -> Result<(usize, bool), String> {
        self.path_slot(path, direct, blend, clip)
    }
    fn texture(&self, id: Uuid) -> Option<draw_list::TextureInfo> {
        self.texture_info(id)
    }
    fn viewport(&self, id: Uuid) -> Option<(draw_list::TextureInfo, [f32; 4])> {
        Some((self.viewport_texture_info(id)?, self.viewport_uv(id)?))
    }
    fn mapped(&self, base: Option<Uuid>, maps: [Option<Uuid>; 4], smooth: bool) -> bool {
        self.material_maps.contains_key(&(base, maps, smooth))
    }
    fn material_slot(&self, program: &crate::material::MaterialProgram) -> Option<usize> {
        if !self.material_programs_enabled {
            return None;
        }
        self.material_pipelines
            .binary_search_by(|slot| slot.program.cmp(program))
            .ok()
    }
    fn prepare_control(&mut self, id: Uuid, ui: &crate::UiControl, color: [f32; 4], clip: Mat4) {
        let size = self.control_size(ui, clip);
        self.prepare_control_texture(id, ui, color, size);
    }
    fn control_is_msdf(&self, id: Uuid) -> bool { self.controls.get(&id).is_some_and(control_texture::ControlTextures::is_msdf) }
    fn lights(&mut self, list: &mut DrawList, count: usize) {
        self.draw_lights(list, count);
    }
}

fn quad(out: &mut Vec<Quad>, corners: [[f32; 3]; 4], matrix: Mat4, color: [f32; 4]) {
    out.push(Quad {
        corners: corners.map(|corner| matrix.transform_point3(Vec3::from(corner)).to_array()),
        color,
        disc: 0.,
        emission_or_relief: 0,
        receives_light: 1.,
        surface: [0.; 4],
        protected_uv: [0.; 4],
        sheet: [0; 4],
        image_uv: [-1.; 4],
        local: [-1.; 4],
        user_parameters: [0.; 4],
        bounce_albedo: [color[0], color[1], color[2]],
        uv: [0., 0., 1., 1.],
    });
}

/// Mean, nearest-rank P99 and maximum RGB error over all channels of two RGBA frames.
#[cfg(all(test, not(target_arch = "wasm32")))]
pub(crate) fn rgb_error(reference: &[u8], candidate: &[u8]) -> (f64, usize, usize) {
    assert_eq!(reference.len(), candidate.len());
    assert!(!reference.is_empty() && reference.len().is_multiple_of(4));
    let mut histogram = [0usize; 256];
    for (a, b) in reference.chunks_exact(4).zip(candidate.chunks_exact(4)) {
        assert_eq!(a[3], b[3], "output alpha");
        for channel in 0..3 {
            histogram[usize::from(a[channel].abs_diff(b[channel]))] += 1;
        }
    }
    let channels = reference.len() / 4 * 3;
    let mean = histogram
        .iter()
        .enumerate()
        .map(|(delta, count)| delta * count)
        .sum::<usize>() as f64
        / channels as f64;
    let mut samples = 0;
    let p99 = histogram
        .iter()
        .position(|count| {
            samples += count;
            samples >= (channels * 99).div_ceil(100)
        })
        .unwrap();
    (
        mean,
        p99,
        histogram.iter().rposition(|count| *count > 0).unwrap(),
    )
}

#[cfg(all(test, not(target_arch = "wasm32"), feature = "post-fx", feature = "render-allocation-audit"))]
mod deployment_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(all(not(target_arch = "wasm32"), feature = "render-allocation-audit"))]
    #[ignore = "requires a native GPU adapter"]
    fn prepared_script_caption_matches_fallback_and_restores_authored_pixels() {
        use crate::{Entity, Project, UiKind, package::GamePackage, runtime::Runtime};
        let mut project = Project::new("Captions".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let label = Entity::ui_control(UiKind::Label, [0.; 3]);
        let id = label.id;
        project.scene.entities.push(label);
        let game = GamePackage::new(project);
        let mut runtime = Runtime::new(&game.project).unwrap();
        runtime.prepare_deployment().unwrap();
        let view = runtime.play_camera().unwrap_or_default();
        let original = runtime.presentation_snapshot_for(&view);
        let mut changed = original.clone();
        let caption = "점수 42";
        changed.entities.iter_mut().find(|e| e.id == id).unwrap()
            .ui.as_mut().unwrap().caption = caption.into();
        let mut gpu = pollster::block_on(Renderer::offscreen(640, 360)).unwrap();
        gpu.load_textures(&game).unwrap();
        gpu.caption_hints.insert(id, vec![caption.into()]);
        gpu.prepare_deployment(&runtime, &view, false).unwrap();
        gpu.render(&original, &view, None).unwrap();
        let initial_stats = gpu.last_frame_stats();
        let initial = gpu.pixels().unwrap();
        let before = wgpu::hal::resource_audit::snapshot();
        gpu.render(&changed, &view, None).unwrap();
        let after = wgpu::hal::resource_audit::snapshot();
        assert_eq!(&after[1..3], &before[1..3], "texture or view created");
        let prepared = gpu.pixels().unwrap();
        assert_ne!(initial, prepared);
        if gpu.adapter_backend == wgpu::Backend::Metal && gpu.visibility.is_none() && gpu.bindless.is_none() {
            let prepared_stats = gpu.last_frame_stats();
            for (scene, pixels, stats, retained) in [
                (&changed, &prepared, prepared_stats, 3),
                (&original, &initial, initial_stats, 4),
                (&changed, &prepared, prepared_stats, 5),
            ] {
                let before = wgpu::hal::resource_audit::snapshot();
                gpu.render(scene, &view, None).unwrap();
                gpu.wait_for_gpu();
                assert_eq!(wgpu::hal::resource_audit::snapshot(), before);
                assert_eq!(gpu.retained_offscreen_frames(), retained);
                assert_eq!(gpu.last_frame_stats(), stats);
                assert_eq!(gpu.pixels().unwrap().as_slice(), pixels.as_slice());
            }
            gpu.resize(320, 180);
            gpu.resize(640, 360);
            gpu.render(&changed, &view, None).unwrap();
            assert_eq!(gpu.retained_offscreen_frames(), 5);
            assert_eq!(gpu.pixels().unwrap(), prepared);
        }
        gpu.render(&original, &view, None).unwrap();
        assert_eq!(initial, gpu.pixels().unwrap());
        gpu.controls.remove(&id);
        gpu.render(&changed, &view, None).unwrap();
        assert_eq!(prepared, gpu.pixels().unwrap());
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    #[ignore = "requires a native GPU adapter"]
    fn offscreen_preparation_preserves_output_and_primes_the_first_frame() {
        use crate::{Project, package::GamePackage, runtime::Runtime};
        let game = GamePackage::new(Project::new("Preparation".into(), "starter-2d").unwrap());
        let mut runtime = Runtime::new(&game.project).unwrap();
        runtime.prepare_deployment().unwrap();
        let view = View::default();
        let scene = runtime.presentation_snapshot_for(&view);
        let mut gpu = pollster::block_on(Renderer::offscreen(128, 128)).unwrap();
        gpu.load_textures(&game).unwrap();
        let before = gpu.pixels().unwrap();
        gpu.prepare_deployment(&runtime, &view, false).unwrap();
        assert_eq!(gpu.presented_frames, 0);
        assert_eq!(gpu.pixels().unwrap(), before);
        gpu.render(&scene, &view, None).unwrap();
        let first = gpu.pixels().unwrap();
        assert_ne!(first, before);
        gpu.render(&scene, &view, None).unwrap();
        assert_eq!(gpu.pixels().unwrap(), first);
    }

    #[test]
    #[cfg(all(not(target_arch = "wasm32"), feature = "render-allocation-audit"))]
    #[ignore = "requires a native GPU adapter"]
    fn deployed_png_tiles_reuse_gpu_storage_and_preserve_frames_on_failure() {
        use crate::{Project, package::{GamePackage, PLAYER_TILE_ARCHIVE, native_tile_data, read_native_game},
            runtime::Runtime, texture::TextureAsset, tilemap::{Tile, Layer}};
        use base64::{Engine as _, engine::general_purpose::STANDARD};

        // One RGBA tile exceeds the 8 MiB decoded cache. The small tile
        // exercises the same physical cameras on a V1 archive without planes.
        let mut game = GamePackage::new(Project::new("PNG".into(), "empty").unwrap());
        game.project.settings.two_dimensional = true;
        let ids = [Uuid::new_v4(), Uuid::new_v4()];
        for (i, side) in [1536usize, 8].into_iter().enumerate() {
            let mut png = Vec::new();
            {
                let mut encoder = png::Encoder::new(&mut png, side as u32, side as u32);
                encoder.set_color(png::ColorType::Rgba);
                encoder.set_depth(png::BitDepth::Eight);
                encoder.write_header().unwrap()
                    .write_image_data(&[52, 98, 123 + i as u8 * 70, 255].repeat(side * side)).unwrap();
            }
            let id = ids[i];
            game.project.textures.insert(id, TextureAsset::from_png(format!("tile{i}.png"), &png).unwrap());
            game.textures.insert(id, STANDARD.encode(png));
            game.project.scene.tiles.push(Tile {
                cell: [i as i16 * 64, 0], layer: Layer::Ground, texture: Some(id), region: None,
            });
        }
        game.validate().unwrap();
        let mut runtime = Runtime::new(&game.project).unwrap();
        runtime.prepare_deployment().unwrap();
        let mut eager = pollster::block_on(Renderer::offscreen(128, 128)).unwrap();
        eager.load_textures(&game).unwrap();
        let camera = |i: usize| View {
            center: [0.5 + i as f32 * 64., 0.5, 0.], zoom: 2., grid: false, ..Default::default()
        };
        let scene = &game.project.scene;
        let mut archive = native_tile_data(PLAYER_TILE_ARCHIVE.as_bytes(), &game).unwrap().unwrap();
        let path = std::env::temp_dir().join(format!("mir-v1-{}.mir", Uuid::new_v4()));
        std::fs::write(&path, &archive).unwrap();
        let open = || read_native_game(&mut std::fs::File::open(&path).unwrap()).unwrap().unwrap();
        let disk = open();
        for (mode, source) in [("inline", &game), ("v1", &disk)] {
            let mut gpu = pollster::block_on(Renderer::offscreen(128, 128)).unwrap();
            gpu.load_streamed_textures(source).unwrap();
            assert_eq!(source.archived_texture_reads().unwrap_or_default(), (0, 0));
            gpu.prepare_deployment(&runtime, &camera(0), false).unwrap();
            let reads = source.archived_texture_reads();
            for i in [0, 1, 0] {
                let view = camera(i);
                let before = wgpu::hal::resource_audit::snapshot();
                let sample = allocation_counter::measure(|| {
                    let visible = gpu.prepare_streamed_tiles(scene, &view).unwrap().unwrap();
                    gpu.tile_stream.as_mut().unwrap().recycle_visibility(visible);
                });
                let after = wgpu::hal::resource_audit::snapshot();
                println!("png mode={mode} tile={i} calls={} bytes={} textures={}",
                    sample.count_total, sample.bytes_total, after[1] - before[1]);
                assert_eq!((sample.count_total, sample.bytes_total), (0, 0));
                assert_eq!(before, after);
                gpu.render(scene, &view, None).unwrap();
                eager.render(scene, &view, None).unwrap();
                assert_eq!(gpu.pixels().unwrap(), eager.pixels().unwrap());
            }
            assert_eq!(source.archived_texture_reads(), reads);
            assert_eq!(gpu.shutdown_tile_prefetch(), Ok(false));
        }
        drop(disk);
        let offset = if ids[1] < ids[0] { 0 } else { game.texture_bytes(ids[0]).unwrap().len() };
        archive[offset] ^= 1;
        std::fs::write(&path, archive).unwrap();
        let damaged = open();
        let mut gpu = pollster::block_on(Renderer::offscreen(128, 128)).unwrap();
        gpu.load_streamed_textures(&damaged).unwrap();
        gpu.prepare_deployment(&runtime, &camera(0), false).unwrap();
        gpu.render(scene, &camera(0), None).unwrap();
        let previous = gpu.pixels().unwrap();
        let view = camera(1);
        let failed = allocation_counter::measure(|| {
            for _ in 0..2 {
                assert!(matches!(gpu.prepare_streamed_tiles(scene, &view),
                    Err(FrameError::Tile(id, _)) if id == ids[1]));
            }
        });
        assert_eq!((failed.count_total, failed.bytes_total), (0, 0));
        assert_eq!(gpu.pixels().unwrap(), previous);
        drop(gpu);
        drop(damaged);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn mailbox_only_on_supported_windows_nvidia_vulkan_surfaces() {
        use wgpu::{Backend::*, PresentMode::*};
        let modes = &[Fifo, Immediate, Mailbox];
        assert_eq!(presentation_mode(true, Vulkan, 0x10de, modes), Mailbox);
        assert_eq!(presentation_mode(false, Vulkan, 0x10de, modes), Fifo);
        assert_eq!(presentation_mode(true, Dx12, 0x10de, modes), Fifo);
        assert_eq!(presentation_mode(true, Vulkan, 0x8086, modes), Fifo);
        assert_eq!(presentation_mode(true, Vulkan, 0x10de, &[Fifo, Immediate]), Fifo);
        assert_eq!(presentation_mode(true, Vulkan, 0x10de, &[]), Fifo);
    }

    #[test]
    fn sprite_textures_only_request_supported_view_formats() {
        use wgpu::DownlevelFlags as Flags;
        let single = SpriteViews::for_adapter(Flags::all() - Flags::VIEW_FORMATS);
        assert_eq!(single, SpriteViews::SrgbOnly);
        assert!(single.formats().is_empty());

        let dual = SpriteViews::for_adapter(Flags::VIEW_FORMATS);
        assert_eq!(dual, SpriteViews::SrgbAndLinear);
        assert_eq!(dual.formats(), &[wgpu::TextureFormat::Rgba8Unorm]);
    }

    #[test]
    #[ignore = "requires a native GPU adapter"]
    #[cfg(not(target_arch = "wasm32"))]
    fn development_staging_reuses_pipelines_but_isolates_package_resources() {
        use crate::{Entity, Project, package::GamePackage, texture::{DecodedTexture, TextureAsset, encode_png}};
        use base64::{Engine as _, engine::general_purpose::STANDARD};

        let id = Uuid::new_v4();
        let mut project = Project::new("Staging".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let mut sprite = Entity::sprite("Surface", [0.; 3], [5., 5., 1.], [1.; 4]);
        let visual = sprite.visual.as_mut().unwrap();
        visual.texture = Some(id);
        visual.unlit = true;
        project.scene.entities = vec![sprite];
        let package = |rgba: [u8; 4]| {
            let png = encode_png(&DecodedTexture { width: 1, height: 1, rgba: rgba.to_vec() }).unwrap();
            let mut project = project.clone();
            project.textures.insert(id, TextureAsset::from_png("Sprite".into(), &png).unwrap());
            let mut game = GamePackage::new(project);
            game.textures.insert(id, STANDARD.encode(png));
            game
        };
        let red = package([255, 0, 0, 255]);
        let green = package([0, 255, 0, 255]);
        let mut live = pollster::block_on(Renderer::offscreen(64, 64)).unwrap();
        eprintln!("Development staging on {:?} ({})", live.adapter_backend, live.adapter_name);
        let draw = |gpu: &mut Renderer, game: &GamePackage| {
            gpu.render(&game.project.scene, &View::default(), None).unwrap();
            gpu.pixels().unwrap()
        };
        live.load_streamed_textures(&red).unwrap();
        let original = draw(&mut live, &red);
        let mut invalid = green.clone();
        invalid.textures.insert(id, "corrupt".into());
        let mut failed = live.stage_development_renderer().unwrap();
        assert!(failed.load_streamed_textures(&invalid).is_err());
        drop(failed);
        assert_eq!(draw(&mut live, &red), original);

        let mut staged = live.stage_development_renderer().unwrap();
        assert!(staged.offscreen.is_none());
        assert_eq!(live.primitives.game_hud_pipeline, staged.primitives.game_hud_pipeline);
        assert_eq!(live.primitives.sprites.color, staged.primitives.sprites.color);
        assert_ne!(live.camera, staged.camera);
        assert!(staged.textures.is_empty());
        staged.load_streamed_textures(&green).unwrap();
        assert_ne!(live.textures[&id].view, staged.textures[&id].view);
        let target = Renderer::color_target(&staged.device, &staged.config);
        staged.offscreen_view = Some(target.create_view(&Default::default()));
        staged.offscreen = Some(target);
        let updated = draw(&mut staged, &green);
        assert_ne!(original, updated);
        assert_eq!(draw(&mut live, &red), original);
        let mut fresh = pollster::block_on(Renderer::offscreen(64, 64)).unwrap();
        fresh.load_streamed_textures(&green).unwrap();
        assert_eq!(updated, draw(&mut fresh, &green));
    }

    #[test]
    #[ignore = "requires a native GPU adapter"]
    fn viewport_texture_samples_previous_completed_camera_and_resizes() {
        let mut project = crate::Project::new("Viewport capture".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        project.scene.graphics = Default::default();
        let mut main = crate::Entity::empty("Main", [0.;3]);
        main.camera = Some(crate::camera::Camera2D { primary: true, zoom: 1., ..Default::default() });
        let mut source = crate::Entity::empty("Source", [10.,0.,0.]);
        source.camera = Some(crate::camera::Camera2D {
            zoom: 1.,
            framing: crate::camera::CameraFraming2D { viewport: Some([0.,0.,0.25,0.25]), ..Default::default() },
            ..Default::default()
        });
        let mut monitor = crate::Entity::sprite("Monitor", [0.;3], [0.6,0.6,1.], [1.;4]);
        monitor.visual.as_mut().unwrap().viewport_texture = Some(source.id);
        let mut patch = crate::Entity::sprite("Patch", [10.,0.,0.], [4.,4.,1.], [1.,0.,0.,1.]);
        patch.visual.as_mut().unwrap().unlit = true;
        project.scene.entities.extend([main,source,monitor,patch]);
        project.validate().unwrap();
        let runtime = crate::runtime::Runtime::from_current_scene(&project).unwrap();
        let view = runtime.play_camera().unwrap();
        assert!(view.has_overlays());
        let mut scene = runtime.presentation_snapshot_for(&view);
        let mut gpu = pollster::block_on(Renderer::offscreen(64,64)).unwrap();
        let assert_center = |gpu:&Renderer, width:usize, height:usize, expected:[u8;3]| {
            let frame=gpu.pixels().unwrap();
            let start=(height/2*width+width/2)*4;
            let pixel=&frame[start..start+3];
            assert!(pixel.iter().zip(expected).all(|(&a,b)| a.abs_diff(b)<=2), "center={pixel:?}, expected={expected:?}");
        };
        gpu.render(&scene,&view,None).unwrap();
        assert_center(&gpu,64,64,[0,0,0]);
        gpu.render(&scene,&view,None).unwrap();
        assert_center(&gpu,64,64,[255,0,0]);
        scene.entities.iter_mut().find(|e| e.name=="Patch").unwrap().visual.as_mut().unwrap().color = [0.,1.,0.,1.];
        gpu.render(&scene,&view,None).unwrap();
        assert_center(&gpu,64,64,[255,0,0]);
        gpu.render(&scene,&view,None).unwrap();
        assert_center(&gpu,64,64,[0,255,0]);
        gpu.resize(80,48);
        gpu.render(&scene,&view,None).unwrap();
        assert_center(&gpu,80,48,[0,0,0]);
        gpu.render(&scene,&view,None).unwrap();
        assert_center(&gpu,80,48,[0,255,0]);
    }

    #[test]
    #[ignore = "requires a native GPU adapter"]
    fn material_parameters_use_raw_bytes_before_filtering_the_same_sprite_png() {
        use crate::authoring::{Material2D, Shader2D};
        let mut gpu = pollster::block_on(Renderer::offscreen(129, 129)).unwrap();
        let id = Uuid::new_v4();
        // Red is a constant sRGB colour. Blue controls emission as a raw UNORM value.
        let png = crate::texture::encode_png(&crate::texture::DecodedTexture {
            width: 2,
            height: 2,
            rgba: vec![128, 0, 128, 255, 128, 0, 0, 255, 128, 0, 0, 255, 128, 0, 255, 255],
        }).unwrap();
        gpu.set_texture(id, &png).unwrap();
        let mut scene = crate::Project::new("Parameters".into(), "empty").unwrap().scene;
        let mut sprite = crate::Entity::sprite("Surface", [0.; 3], [1.; 3], [1.; 4]);
        sprite.visual.as_mut().unwrap().texture = Some(id);
        scene.entities.push(sprite);
        let view = View { center: [0.; 3], zoom: 1., grid: false, ..Default::default() };
        let mut red = |smooth, parameter_map, emission, x: usize| {
            scene.smooth_sprites = smooth;
            scene.entities[0].visual.as_mut().unwrap().material = Some(Material2D {
                shader: Shader2D::Unlit,
                emission,
                parameter_map,
                ..Default::default()
            });
            gpu.render(&scene, &view, None).unwrap();
            gpu.pixels().unwrap()[(x * 129 + x) * 4]
        };
        // The centre pixel is exactly between the four texels.
        for (smooth, x, value) in [(false, 48, 128.), (true, 64, (128. + 255.) / 4.)] {
            let base = red(smooth, None, 0., x);
            let reference = red(smooth, None, value / 255., x);
            let mapped = red(smooth, Some(id), 1., x);
            assert!(base.abs_diff(128) <= 1 && reference > base + 10, "{base}, {reference}");
            assert!(mapped.abs_diff(reference) <= 1, "smooth={smooth}: {mapped} vs {reference}");
        }
        assert_eq!(gpu.gpu_textures(), 1);
        assert_eq!(gpu.gpu_pixels(), 4);
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    #[ignore = "requires a native GPU adapter"]
    fn planar_shapes_match_editor_play_and_packaged_pixels() {
        use crate::{package::GamePackage, runtime::Runtime};
        let project = crate::shape_geometry::fixture();
        let play = Runtime::from_current_scene(&project).unwrap();
        let game = GamePackage::new(project.clone());
        let game = GamePackage::from_json(&game.to_json().unwrap()).unwrap();
        let standalone = Runtime::new(&game.project).unwrap();
        let mut gpu = pollster::block_on(Renderer::offscreen(128, 128)).unwrap();
        gpu.load_textures(&game).unwrap();
        let view = View { grid: false, ..Default::default() };
        gpu.render_editor(&project.scene, &view, None, &[]).unwrap();
        let editor = gpu.pixels().unwrap();
        gpu.render(&play.presentation_snapshot_for(&view), &view, None).unwrap();
        assert_eq!(editor, gpu.pixels().unwrap());
        gpu.render(&standalone.presentation_snapshot_for(&view), &view, None).unwrap();
        assert_eq!(editor, gpu.pixels().unwrap());

        // Confirm visible interior colors and background in the concave corner/disc bounds.
        for (index, local, rgb) in [
            (0, glam::Vec2::ZERO, [255, 0, 0]),
            (1, glam::Vec2::new(0.25, -0.25), [0, 255, 0]),
            (2, glam::Vec2::new(-0.4, -0.4), [0, 0, 255]),
            (3, glam::Vec2::ZERO, [255, 255, 0]),
        ] {
            let point = project.scene.entities[index].transform.matrix().transform_point3(local.extend(0.));
            let p = view.matrix(1.).project_point3(point);
            let x = ((p.x + 1.) * 64.) as usize;
            let y = ((1. - p.y) * 64.) as usize;
            let start = (y * 128 + x) * 4;
            assert_eq!(&editor[start..start + 3], &rgb, "shape {index}");
        }
    }

    #[test]
    fn primitive_interstage_components_fit_webgl2_limit() {
        use wgpu::naga::{Binding, TypeInner, VectorSize};
        let extended = "fn user_material_v2(rgba: vec4<f32>, uv: vec2<f32>, time: f32, parameters: vec4<f32>, extra: vec4<f32>) -> vec4<f32> { return rgba * parameters + extra; }";
        for views in [SpriteViews::SrgbAndLinear, SpriteViews::SrgbOnly] {
            for (material, v2) in [(DEFAULT_MATERIAL, false), (extended, true)] {
                let source = primitive_source_with_inputs(material, views, v2);
                let module = wgpu::naga::front::wgsl::parse_str(&source).unwrap();
                wgpu::naga::valid::Validator::new(wgpu::naga::valid::ValidationFlags::all(), wgpu::naga::valid::Capabilities::default())
                    .validate(&module).unwrap();
                let (_, output) = module.types.iter().find(|(_, ty)| ty.name.as_deref() == Some("Output")).unwrap();
                let TypeInner::Struct { members, .. } = &output.inner else { panic!("Expected vertex output struct") };
                let components = members.iter()
                    .filter(|member| matches!(member.binding, Some(Binding::Location { .. })))
                    .map(|member| match module.types[member.ty].inner {
                        TypeInner::Scalar(_) => 1,
                        TypeInner::Vector { size, .. } => match size {
                            VectorSize::Bi => 2,
                            VectorSize::Tri => 3,
                            VectorSize::Quad => 4,
                        },
                        _ => panic!("Unexpected interstage type"),
                    }).sum::<u32>();
                assert!(components <= wgpu::Limits::downlevel_webgl2_defaults().max_inter_stage_shader_components,
                    "primitive shader needs {components} varying components");
            }
        }
    }

    #[test]
    fn extended_material_shader_profiles_validate() {
        use crate::material::MaterialProgram;
        let program = MaterialProgram::WgslV2 {
            source: "fn user_material_v2(rgba: vec4<f32>, uv: vec2<f32>, time: f32, parameters: vec4<f32>, extra: vec4<f32>) -> vec4<f32> {
                return vec4<f32>(extra.r * parameters.x, time, rgba.b, parameters.w);
            }".into(),
        };
        let wgsl = program.wgsl().unwrap();
        assert_eq!(serde_json::from_str::<MaterialProgram>(&serde_json::to_string(&program).unwrap()).unwrap(), program);
        for views in [SpriteViews::SrgbAndLinear, SpriteViews::SrgbOnly] {
            let source = primitive_source_with_inputs(&wgsl, views, true);
            let module = wgpu::naga::front::wgsl::parse_str(&source).unwrap();
            wgpu::naga::valid::Validator::new(wgpu::naga::valid::ValidationFlags::all(), wgpu::naga::valid::Capabilities::default())
                .validate(&module).unwrap();
        }
        let malformed = MaterialProgram::WgslV2 { source: wgsl.replace("time: f32", "time: vec4<f32>") };
        assert!(malformed.wgsl().is_err());
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    #[ignore = "requires a native GPU adapter"]
    fn extended_material_inputs_change_pixels_and_alpha() {
        use crate::{Entity, Project, authoring::{Material2D, Shader2D}, material::MaterialProgram};
        let mut gpu = pollster::block_on(Renderer::offscreen(64, 64)).unwrap();
        let extra = Uuid::new_v4();
        let png = crate::texture::encode_png(&crate::texture::DecodedTexture {
            width: 1, height: 1, rgba: vec![255, 0, 0, 255],
        }).unwrap();
        gpu.set_texture(extra, &png).unwrap();
        let mut scene = Project::new("Extended material".into(), "empty").unwrap().scene;
        let mut sprite = Entity::sprite("Material", [0.; 3], [1.; 3], [1.; 4]);
        let v = sprite.visual.as_mut().unwrap();
        v.material = Some(Material2D {
            shader: Shader2D::Unlit, extra_texture: Some(extra), user_parameters: [0.5, 0., 0., 0.5],
            ..Default::default()
        });
        v.material_program = Some(MaterialProgram::WgslV2 {
            source: "fn user_material_v2(rgba: vec4<f32>, uv: vec2<f32>, time: f32, parameters: vec4<f32>, extra: vec4<f32>) -> vec4<f32> {
                return vec4<f32>(extra.r * parameters.x, time, extra.b, parameters.w);
            }".into(),
        });
        scene.entities.push(sprite);
        scene.entities.push(Entity::sprite("Black backdrop", [0., 0., -0.1], [4., 4., 1.], [0., 0., 0., 1.]));
        let view = View { grid: false, zoom: 1., ..Default::default() };
        let sample = |gpu: &Renderer| -> [u8; 4] {
            let pixels = gpu.pixels().unwrap();
            pixels[(32 * 64 + 32)*4..(32 * 64 + 33)*4].try_into().unwrap()
        };
        scene.material_time = 0.25;
        gpu.render(&scene, &view, None).unwrap();
        assert!(gpu.material_fallbacks().next().is_none());
        let start = sample(&gpu);
        // 0.5 red × 0.5 alpha and 0.25 green × 0.5 alpha over black.
        assert!(start[0].abs_diff(137) <= 2 && start[1].abs_diff(99) <= 2 && start[2] <= 2, "{start:?}");
        scene.material_time = 0.5;
        gpu.render(&scene, &view, None).unwrap();
        let next = sample(&gpu);
        assert_eq!(start[0], next[0]);
        assert!(next[1].abs_diff(137) <= 2, "{next:?}");
        scene.entities[0].visual.as_mut().unwrap().material.as_mut().unwrap().user_parameters[3] = 1.;
        gpu.render(&scene, &view, None).unwrap();
        let opaque = sample(&gpu);
        assert!(opaque[0].abs_diff(188) <= 2 && opaque[1].abs_diff(188) <= 2, "{opaque:?}");
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    #[ignore = "requires a native GPU adapter"]
    fn normal_map_responds_to_opposite_light_directions() {
        use crate::{Entity, Project, authoring::Material2D, effects::Light2D};
        let mut gpu = pollster::block_on(Renderer::offscreen(64, 64)).unwrap();
        let normal = Uuid::new_v4();
        let png = crate::texture::encode_png(&crate::texture::DecodedTexture {
            width: 1, height: 1, rgba: vec![243, 128, 182, 255],
        }).unwrap();
        gpu.set_texture(normal, &png).unwrap();
        let mut scene = Project::new("Normal map".into(), "empty").unwrap().scene;
        let mut sprite = Entity::sprite("Surface", [0.; 3], [0.7, 0.7, 1.], [0.12, 0.12, 0.12, 1.]);
        sprite.visual.as_mut().unwrap().material = Some(Material2D { normal_map: Some(normal), ..Default::default() });
        let mut light = Entity::empty("Lamp", [0.9, 0., 0.]);
        light.light = Some(Light2D { radius: 3., color: [1., 1., 1., 0.3], ..Default::default() });
        scene.entities.extend([sprite, light]);
        let view = View { grid: false, zoom: 1.5, ..Default::default() };
        let sample = |gpu: &Renderer| -> u8 { gpu.pixels().unwrap()[(32 * 64 + 32) * 4] };
        gpu.render(&scene, &view, None).unwrap();
        let right = sample(&gpu);
        scene.entities[1].transform.position[0] = -0.9;
        gpu.render(&scene, &view, None).unwrap();
        let left = sample(&gpu);
        assert!(right > left + 10, "{right}, {left}");
        scene.entities[0].visual.as_mut().unwrap().material.as_mut().unwrap().normal_map = None;
        gpu.render(&scene, &view, None).unwrap();
        let flat_left = sample(&gpu);
        scene.entities[1].transform.position[0] = 0.9;
        gpu.render(&scene, &view, None).unwrap();
        let flat_right = sample(&gpu);
        assert!(flat_left.abs_diff(flat_right) <= 3, "{flat_left}, {flat_right}");
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    #[ignore = "requires a native GPU adapter"]
    fn pbr_relief_follows_mirror_rotation_filter_and_emitter_height() {
        use crate::{Entity, Project, authoring::Material2D, effects::Light2D, texture::{DecodedTexture, encode_png}};
        let mut gpu = pollster::block_on(Renderer::offscreen(65, 65)).unwrap();
        let [base, ramp, half_height] = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
        for (id, width, rgba) in [
            (base, 1, vec![255; 4]),
            (ramp, 4, vec![0,0,0,255, 85,0,0,255, 170,0,0,255, 255,0,0,255]),
            (half_height, 1, vec![128,0,0,255]),
        ] {
            gpu.set_texture(id, &encode_png(&DecodedTexture { width, height: 1, rgba }).unwrap()).unwrap();
        }
        let mut scene = Project::new("Relief".into(), "empty").unwrap().scene;
        let mut sprite = Entity::sprite("Surface", [0.; 3], [0.7, 0.7, 1.], [0.12,0.12,0.12,1.]);
        sprite.visual.as_mut().unwrap().texture = Some(base);
        sprite.visual.as_mut().unwrap().material = Some(Material2D::default());
        let mut lamp = Entity::empty("Lamp", [-0.9,0.,0.]);
        lamp.light = Some(Light2D { radius: 3., color: [1.,1.,1.,0.3], ..Default::default() });
        scene.entities = vec![sprite, lamp];
        let view = View { grid: false, zoom: 1.5, ..Default::default() };
        let sample = |gpu: &mut Renderer, scene: &crate::Scene| -> u8 {
            gpu.render(scene, &view, None).unwrap();
            gpu.pixels().unwrap()[(32 * 65 + 32) * 4]
        };
        let flat = sample(&mut gpu, &scene);
        scene.entities[0].visual.as_mut().unwrap().material = Some(Material2D {
            height_map: Some(ramp), height_strength: 0., ..Default::default()
        });
        assert_eq!(sample(&mut gpu, &scene), flat);
        scene.entities[0].visual.as_mut().unwrap().material.as_mut().unwrap().height_strength = 0.7;
        for smooth in [false, true] {
            scene.smooth_sprites = smooth;
            scene.entities[1].transform.position = [-0.9,0.,0.];
            scene.entities[0].visual.as_mut().unwrap().flip_x = false;
            let left = sample(&mut gpu, &scene);
            scene.entities[1].transform.position = [0.9,0.,0.];
            let right = sample(&mut gpu, &scene);
            assert!(left > right + 3, "ramp smooth={smooth} left={left} right={right}");
            scene.entities[0].visual.as_mut().unwrap().flip_x = true;
            let mirror = sample(&mut gpu, &scene);
            assert!(mirror > right + 3, "ramp mirrored={mirror} right={right}");
        }
        scene.entities[0].visual.as_mut().unwrap().flip_x = false;
        scene.entities[0].transform.rotation = glam::Quat::from_rotation_z(std::f32::consts::FRAC_PI_2).to_array();
        scene.entities[1].transform.position = [0.,-0.9,0.];
        let below = sample(&mut gpu, &scene);
        scene.entities[1].transform.position = [0.,0.9,0.];
        let above = sample(&mut gpu, &scene);
        assert!(below > above + 3, "rotated ramp below={below} above={above}");
        scene.entities[0].visual.as_mut().unwrap().material = Some(Material2D {
            height_map: Some(half_height), ..Default::default()
        });
        scene.entities[1].transform.position = [0.,0.,0.];
        scene.entities[1].light.as_mut().unwrap().height = 0.4;
        let blocked = sample(&mut gpu, &scene);
        scene.entities[1].light.as_mut().unwrap().height = 0.6;
        let lit = sample(&mut gpu, &scene);
        // Raw 128 is ~0.502, not gamma-decoded ~0.216: lamp 0.4 must sit below it.
        assert!(lit > blocked + 3, "raw relief: blocked={blocked} lit={lit}");
    }

    #[test]
    #[cfg(all(feature = "post-fx", not(target_arch = "wasm32")))]
    #[ignore = "requires a native GPU adapter"]
    fn shared_wgsl_material_feeds_authored_passes_in_order() {
        use crate::{
            Entity, Project,
            authoring::{Material2D, Shader2D},
            material::{MaterialAsset, MaterialProgram, PostEffect},
            package::GamePackage,
            runtime::Runtime,
        };
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        let mut project = Project::new("Post pass fixture".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let parameter_map = Uuid::new_v4();
        let mut png = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png, 1, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.write_header().unwrap().write_image_data(&[255, 255, 0, 255]).unwrap();
        }
        project.textures.insert(parameter_map, crate::texture::TextureAsset::from_png("Parameters".into(), &png).unwrap());
        let id = Uuid::new_v4();
        project.settings.materials.insert(id, MaterialAsset {
            name: "Red".into(),
            surface: Material2D {
                shader: Shader2D::Unlit,
                emission: 1.,
                parameter_map: Some(parameter_map),
                ..Default::default()
            },
            texture: None,
            graph: None,
            program: Some(MaterialProgram::Wgsl {
                source: "fn user_material(rgb: vec3<f32>, uv: vec2<f32>) -> vec3<f32> {
                    return vec3<f32>(0.32, 0.0, 0.0);
                }".into(),
            }),
        });
        let mut sprite = Entity::sprite("Surface", [0.; 3], [5., 5., 1.], [1.; 4]);
        sprite.visual.as_mut().unwrap().material_asset = Some(id);
        project.scene.entities.push(sprite);
        project.scene.post_process = vec![
            PostEffect::Invert,
            PostEffect::Wgsl {
                source: "fn post_effect(rgba: vec4<f32>, uv: vec2<f32>) -> vec4<f32> {
                    return vec4<f32>(0.0, rgba.g, 0.0, 1.0);
                }".into(),
            },
        ];
        let mut game = GamePackage::new(project);
        game.textures.insert(parameter_map, STANDARD.encode(png));
        let runtime = Runtime::new(&game.project).unwrap();
        let mut renderer = pollster::block_on(Renderer::offscreen(64, 64)).unwrap();
        renderer.load_textures(&game).unwrap();
        let view = View::default();
        let mut scene = runtime.presentation_snapshot_for(&view);
        renderer.render(&scene, &view, None).unwrap();
        assert!(renderer.material_fallbacks().next().is_none());
        let pixels = renderer.pixels().unwrap();
        let center = (32 * 64 + 32) * 4;
        let [r, g, b, _]: [u8; 4] = pixels[center..center + 4].try_into().unwrap();
        assert!(r < 5 && g > 245 && b < 5, "expected green, got {r}, {g}, {b}");
        scene.post_process.clear();
        renderer.render(&scene, &view, None).unwrap();
        let mapped = renderer.pixels().unwrap()[center];
        scene.entities[0].visual.as_mut().unwrap().material.as_mut().unwrap().parameter_map = None;
        renderer.render(&scene, &view, None).unwrap();
        let unmapped = renderer.pixels().unwrap()[center];
        assert!(unmapped > mapped + 20, "mapped {mapped}, unmapped {unmapped}");
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    #[ignore = "requires a native GPU adapter"]
    fn packaged_rendering_reserves_each_prefab_and_pooled_composition_row() {
        use crate::{
            Entity, Prefab, Project,
            package::GamePackage,
            runtime::{PresentationFrame, Runtime},
        };

        let mut renderer = pollster::block_on(Renderer::offscreen(64, 64)).unwrap();
        // The fixed allowance alone could cover the entire smaller package.
        // Load it first so it cannot inherit capacity from the larger pool.
        let fixed = Renderer::EXTRA_DRAW_SLOTS;
        let mut check = |project: Project, expected: usize| {
            let game = GamePackage::new(project);
            game.validate().unwrap();
            renderer.load_textures(&game).unwrap();
            let runtime = Runtime::new(&game.project).unwrap();
            let mut frame = PresentationFrame::default();
            let prepared = frame.update(&runtime, &View::default()).entities.len();
            assert_eq!(prepared, expected);
            for (buffer, capacity) in [
                ("order", renderer.draw.order.capacity()),
                ("keys", renderer.draw.keys.capacity()),
                ("batches", renderer.draw.batches.capacity()),
            ] {
                assert!(
                    capacity >= fixed + prepared,
                    "{buffer}: reserved {capacity} slots for {prepared} entities plus {fixed} fixed"
                );
            }
        };

        let mut project = Project::new("Spawn rendering".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let mut root = Entity::sprite("Bullet", [0.; 3], [1.; 3], [1.; 4]);
        root.group = false;
        let mut trail = Entity::sprite("Trail", [0.; 3], [1.; 3], [1.; 4]);
        trail.parent = Some(root.id);
        let id = uuid::Uuid::from_u128(0xb011e7);
        project.prefabs.insert(
            id,
            Prefab {
                id,
                name: "Bullet".into(),
                max_instances: 200,
                entities: vec![root, trail],
            },
        );
        project.scene.entities.push(Entity::sprite("Gun", [0.; 3], [1.; 3], [1.; 4]));
        check(project, 1 + 200 * 2);

        let mut project = Project::new("Composition rendering".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let mut root = Entity::empty("Assembly", [0.; 3]);
        root.group = true;
        root.gameplay.spawn_capacity = 112;
        let mut parent = root.id;
        project.scene.entities.push(root);
        for index in 0..32 {
            let mut part = Entity::sprite(&format!("Part {index}"), [0.; 3], [1.; 3], [1.; 4]);
            part.parent = Some(parent);
            parent = part.id;
            project.scene.entities.push(part);
        }
        let mut sprite = Entity::sprite("Standalone", [0.; 3], [1.; 3], [1.; 4]);
        sprite.gameplay.spawn_capacity = 4;
        project.scene.entities.push(sprite);
        check(project, 33 + 1 + 112 * 33 + 4);
    }

    #[test]
    fn fragment_profiles_do_not_duplicate_shadow_traversal() {
        use wgpu::naga::{Expression, Function, Module, front::wgsl};

        // FXC inlines calls even in mutually exclusive branches. Count static
        // paths in the parsed shader so this regression is visible on any OS.
        fn traversals(module: &Module, function: &Function) -> usize {
            if function.name.as_deref() == Some("jfa_shadow") {
                return 1;
            }
            function.expressions.iter().map(|(_, expr)| match expr {
                Expression::CallResult(handle) => traversals(module, &module.functions[*handle]),
                _ => 0,
            }).sum()
        }

        let source = primitive_source(DEFAULT_MATERIAL, SpriteViews::SrgbAndLinear);
        let module = wgsl::parse_str(&source).unwrap();
        for entry in &module.entry_points {
            let expected = match entry.name.as_str() {
                "fs_light" | "fs_main" | "fs_premultiplied" | "fs_light_lit"
                | "fs_lit" | "fs_lit_multiply" | "fs_lit_screen" => 1,
                _ => 0,
            };
            assert_eq!(traversals(&module, &entry.function), expected, "{}", entry.name);
        }
    }

    #[test]
    fn player_profiles_validate_their_wgsl_entry_points() {
        use wgpu::naga::{
            front::wgsl,
            valid::{Capabilities, ValidationFlags, Validator},
        };

        let check = |source: &str, expected: &[&str]| {
            let module = wgsl::parse_str(source).unwrap();
            Validator::new(ValidationFlags::all(), Capabilities::default())
                .validate(&module)
                .unwrap();
            let names: Vec<_> = module
                .entry_points
                .iter()
                .map(|ep| ep.name.as_str())
                .collect();
            assert_eq!(names, expected);
        };
        for views in [SpriteViews::SrgbAndLinear, SpriteViews::SrgbOnly] {
            check(
                &{
                    let src = primitive_source(DEFAULT_MATERIAL, views);
                    #[cfg(feature = "post-fx")]
                    let src = src.strip_suffix(BLOOM_OUTPUT_SHADER).unwrap().to_owned();
                    src
                },
                &["vs_main", "fs_light", "fs_water_mask", "fs_main", "fs_premultiplied",
                    "fs_msdf_main", "fs_msdf_premultiplied", "fs_game_hud"],
            );
        }
        check(reflection::DOWNSAMPLE_SHADER, &["vs", "downsample"]);
        #[cfg(not(target_arch = "wasm32"))]
        {
            let custom = material_shader(
                "a add u v\nbb min a 0.8\nc max r g\nd abs -0.4\ne step d bb\nf mix c e 0.3\ngg sub 0.4 0.9\nh mul gg f\nout f b h",
            ).unwrap();
            let module = wgsl::parse_str(&custom).unwrap();
            Validator::new(ValidationFlags::all(), Capabilities::default())
                .validate(&module)
                .unwrap();
        }
        #[cfg(feature = "post-fx")]
        {
            check(
                &primitive_source(DEFAULT_MATERIAL, SpriteViews::SrgbAndLinear),
                &[
                    "vs_main",
                    "fs_light",
                    "fs_water_mask",
                    "fs_main",
                    "fs_premultiplied",
                    "fs_msdf_main",
                    "fs_msdf_premultiplied",
                    "fs_game_hud",
                    "fs_lit",
                    "fs_light_lit",
                    "fs_lit_multiply",
                    "fs_lit_screen",
                    "fs_msdf_lit",
                    "fs_msdf_lit_multiply",
                    "fs_msdf_lit_screen",
                ],
            );
            check(
                filters::POST_SHADER,
                &[
                    "vs",
                    "extract",
                    "horizontal",
                    "vertical",
                    "composite",
                    "fxaa",
                    "camera_grade",
                    "camera_blur_x",
                    "camera_blur_y",
                ],
            );
        }
    }

    #[test]
    #[cfg(all(feature = "post-fx", not(target_arch = "wasm32")))]
    #[ignore = "requires a native GPU adapter"]
    fn camera_effects_profile_pass_cost() {
        use crate::{Entity, Project, camera::CameraEffects};
        let mut scene = Project::new("Camera profile".into(), "empty").unwrap().scene;
        for (x, color) in [(-1., [0.25, 0.5, 0.25, 1.]), (1., [0.8, 0.4, 0.2, 1.])] {
            let mut sprite = Entity::sprite("Patch", [x, 0., 0.], [2., 4., 1.], color);
            sprite.visual.as_mut().unwrap().unlit = true;
            scene.entities.push(sprite);
        }
        let (width, height) = (1280, 720);
        let mut gpu = pollster::block_on(Renderer::offscreen_profiled(width, height)).unwrap();
        let mut view = View { zoom: 1., grid: false, ..Default::default() };
        for (name, effects, passes) in [
            ("neutral", CameraEffects::default(), 0),
            ("color", CameraEffects { exposure_ev: 1., ..Default::default() }, 1),
            ("blur8", CameraEffects { blur_radius: 8, ..Default::default() }, 2),
        ] {
            view.effects = effects;
            let mut gpu_ms = Vec::new();
            let mut waited_ms = Vec::new();
            for index in 0..50 {
                let start = std::time::Instant::now();
                gpu.render(&scene, &view, None).unwrap();
                gpu.wait_for_gpu();
                if index >= 10 {
                    waited_ms.push(start.elapsed().as_secs_f64() * 1000.);
                    gpu_ms.extend(gpu.camera_effect_gpu_ms().unwrap());
                }
            }
            waited_ms.sort_by(f64::total_cmp);
            gpu_ms.sort_by(f64::total_cmp);
            let p99 = |values: &[f64]| values.last().copied();
            let bytes = gpu.full_resolution_filter_bytes();
            assert_eq!(effects.pass_count(), passes);
            assert_eq!(bytes, width as u64 * height as u64 * 4 * passes as u64);
            println!("camera_effect={name} passes={passes} filter_target_bytes={bytes} gpu_p99_ms={:?} waited_p99_ms={:?}", p99(&gpu_ms), p99(&waited_ms));
        }
    }

    #[test]
    #[cfg(feature = "post-fx")]
    #[ignore = "requires a native GPU adapter"]
    fn camera_effects_grade_linear_world_and_blur_edges() {
        use crate::{Entity, Project, camera::CameraEffects};
        let mut scene = Project::new("Camera effects".into(), "empty").unwrap().scene;
        scene.graphics = Default::default();
        let mut sprite = Entity::sprite("Gray patch", [0.; 3], [4., 4., 1.], [0.25, 0.25, 0.25, 1.]);
        sprite.visual.as_mut().unwrap().unlit = true;
        scene.entities.push(sprite);
        let mut gpu = pollster::block_on(Renderer::offscreen(64, 64)).unwrap();
        let mut view = View { zoom: 1., grid: false, ..Default::default() };
        let center = (32 * 64 + 32) * 4;
        gpu.render(&scene, &view, None).unwrap();
        let neutral = gpu.pixels().unwrap();
        assert!(gpu.filters.is_none());
        let srgb = |linear: f32| ((1.055 * linear.powf(1. / 2.4) - 0.055) * 255.).round() as i32;
        gpu.prepare_camera_effects();
        for (ev, want) in [(1., 0.5), (-1., 0.125)] {
            view.effects.exposure_ev = ev;
            gpu.render(&scene, &view, None).unwrap();
            let p = gpu.pixels().unwrap();
            for channel in 0..3 {
                assert!((i32::from(p[center+channel]) - srgb(want)).abs() <= 2);
            }
            assert_eq!(p[center+3], neutral[center+3]);
        }
        view.effects = CameraEffects { gain_rgb: [2., 1., 1.], ..Default::default() };
        gpu.render(&scene, &view, None).unwrap();
        let gained = gpu.pixels().unwrap();
        assert!((i32::from(gained[center]) - srgb(0.5)).abs() <= 2);
        assert_eq!(&gained[center+1..center+4], &neutral[center+1..center+4]);
        // A vertical black/white edge runs through x=32. A blur mixes across the edge.
        scene.entities.clear();
        for (center, color) in [(-0.5, [0., 0., 0., 1.]), (0.5, [1.; 4])] {
            let mut sprite = Entity::sprite("Edge half", [center, 0., 0.], [1., 2., 1.], color);
            sprite.visual.as_mut().unwrap().unlit = true;
            scene.entities.push(sprite);
        }
        view.effects = CameraEffects::default();
        gpu.render(&scene, &view, None).unwrap();
        let sharp = gpu.pixels().unwrap();
        let a = (32 * 64 + 31) * 4;
        let b = a + 4;
        view.effects.blur_radius = 8;
        gpu.render(&scene, &view, None).unwrap();
        let blurred = gpu.pixels().unwrap();
        assert!(blurred[a] > sharp[a] && blurred[b] < sharp[b]);
        view.effects = CameraEffects::default();
        gpu.render(&scene, &view, None).unwrap();
        assert_eq!(gpu.pixels().unwrap(), sharp);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    #[ignore = "requires a native GPU adapter"]
    fn msdf_gpu_outline_and_cache() {
        use crate::{Entity, UiKind, UiOutline};
        let font = include_bytes!("../tests/fixtures/ui-fonts/latin.ttf");
        let mut gpu = pollster::block_on(Renderer::offscreen(512, 256)).unwrap();
        gpu.set_ui_fonts(vec![font.to_vec()]).unwrap();
        gpu.set_ui_msdf(&[Some(crate::ui_msdf::build(font, []).unwrap())]).unwrap();
        let mut scene = crate::Project::new("MSDF probe".into(), "empty").unwrap().scene;
        let mut title = Entity::ui_control(UiKind::Label, [0.;3]);
        title.ui.as_mut().unwrap().caption = "A".into();
        let id = title.id;
        scene.entities.push(title);
        let view = View { zoom: 0.8, grid: false, ..Default::default() };
        gpu.render(&scene, &view, None).unwrap();
        let original = gpu.pixels().unwrap();
        assert!(gpu.controls[&id].is_msdf());
        let before = gpu.ui_msdf_stats();
        assert_eq!(before.caption_uploads, 1);
        scene.entities[0].ui.as_mut().unwrap().outline = Some(UiOutline { width_px: 3, color: [255,0,0] });
        gpu.render(&scene, &view, None).unwrap();
        let outlined = gpu.pixels().unwrap();
        assert_ne!(outlined, original);
        assert!(outlined.chunks_exact(4).any(|p| p[0] > 150 && p[1] < 100 && p[2] < 100));
        assert_eq!(before, gpu.ui_msdf_stats(), "outline changes must not upload again");
        for zoom in [0.8, 0.65, 0.5] {
            gpu.render(&scene, &View { zoom, ..view.clone() }, None).unwrap();
        }
        assert_eq!(before, gpu.ui_msdf_stats());
        println!("MSDF backend {:?}, atlas {} B, caption {} B, uploads {}",gpu.adapter_backend,before.atlas_bytes,before.caption_texture_bytes,before.caption_uploads);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    #[ignore = "requires a native GPU adapter"]
    fn hidden_goal_caption_keeps_preloaded_texture_until_revealed() {
        use crate::{Entity, Project, UiKind, package::GamePackage};
        let mut project = Project::new("Goal caption".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let mut label = Entity::ui_control(UiKind::Label, [0.; 3]);
        label.ui.as_mut().unwrap().caption = "Goal reached".into();
        let id = label.id;
        let target = Entity::sprite("Goal", [1., 0., 0.], [0.5, 0.5, 1.], [1.; 4]);
        let mut actor = Entity::sprite("Actor", [-1., 0., 0.], [0.5, 0.5, 1.], [1.; 4]);
        actor.set_goal_rule(Some(crate::GoalRule { target: target.id, victory_label: Some(id) }));
        project.scene.entities.extend([target, actor, label]);
        let game = GamePackage::new(project);
        let mut gpu = pollster::block_on(Renderer::offscreen(192, 108)).unwrap();
        gpu.load_textures(&game).unwrap();
        assert!(gpu.controls[&id].is_resident());
        let group = gpu.controls[&id].active().bind_group.clone();
        let mut scene = game.project.scene.clone();
        let label = scene.entities.pop().unwrap();
        let view = View { grid: false, ..Default::default() };
        gpu.render(&scene, &view, None).unwrap();
        gpu.render(&scene, &view, None).unwrap();
        assert!(gpu.controls[&id].is_resident(), "Hidden goal labels must remain resident");
        scene.entities.push(label);
        gpu.render(&scene, &view, None).unwrap();
        // Adaptive mode would compile the visible HUD/draw list on its second
        // unchanged frame. A loaded zero-allocation package must record it
        // directly instead; no render bundle was preloaded in this offscreen test.
        gpu.render(&scene, &view, None).unwrap();
        assert_eq!(gpu.controls[&id].active().bind_group, group, "Showing the label should reuse its prepared texture");
        #[cfg(feature = "zero-alloc")]
        {
            assert!(gpu.bundle_compilation == draw_bundle::Compilation::Resident);
            assert!(gpu.last_frame_stats().hud_draws > 0);
            assert!(!gpu.hud_draws.has_compiled_bundle());
            assert!(!gpu.world_draws[0].has_compiled_bundle());
        }
    }

    #[test]
    #[ignore = "requires a native GPU adapter"]
    fn game_control_composition_and_texture_reuse() {
        use crate::{Entity, Project, UiKind};

        let mut scene = Project::new("Game controls".into(), "empty").unwrap().scene;
        let mut button = Entity::ui_control(UiKind::Button, [0.; 3]);
        let id = button.id;
        button.ui.as_mut().unwrap().caption = "Play".into();
        let mut caption_back = Entity::ui_control(UiKind::Button, [0., 1., 0.]);
        caption_back.ui.as_mut().unwrap().caption.clear();
        let mut caption = Entity::ui_control(UiKind::Label, [0., 1., 0.01]);
        caption.ui.as_mut().unwrap().caption = "Harbour reached".into();
        caption.visual.as_mut().unwrap().color = [1., 0., 1., 1.];
        let world = Entity::sprite(
            "World",
            [0., 0., 0.5],
            [12., 8., 1.],
            [0.12, 0.28, 0.6, 1.],
        );
        scene.entities.extend([button, caption, world, caption_back]);
        let mut gpu = pollster::block_on(Renderer::offscreen(192, 108)).unwrap();
        let view = View {
            zoom: 2.,
            grid: false,
            ..Default::default()
        };
        let interior = |pixels: &[u8]| {
            (48..60)
                .flat_map(|y| &pixels[(y * 192 + 80) * 4..(y * 192 + 112) * 4])
                .copied()
                .collect::<Vec<_>>()
        };
        let caption_area = |pixels: &[u8]| {
            (20..34)
                .flat_map(|y| &pixels[(y * 192 + 62) * 4..(y * 192 + 130) * 4])
                .copied()
                .collect::<Vec<_>>()
        };
        gpu.render(&scene, &view, None).unwrap();
        let frame = gpu.pixels().unwrap();
        if inline_desktop_controls(gpu.adapter_backend) {
            // DX12 prepares only the pipelines reachable from a loaded package.
            // Keep the standalone renderer below free to edit captions on demand.
            let mut project = Project::new("Packaged controls".into(), "empty").unwrap();
            project.scene = scene.clone();
            let mut packaged = pollster::block_on(Renderer::offscreen(192, 108)).unwrap();
            packaged.load_textures(&crate::package::GamePackage::new(project)).unwrap();
            packaged.render(&scene, &view, None).unwrap();
            let inline = packaged.pixels().unwrap();
            let overlays = packaged.overlays.as_mut().expect("loaded HUD pipelines");
            assert!(overlays.hud_depth_reset.take().is_some());
            packaged.render(&scene, &view, None).unwrap();
            assert_eq!(inline, packaged.pixels().unwrap(), "Inline HUD changed the composited image");
        }
        gpu.create_frame_image();
        gpu.render(&scene, &view, None).unwrap();
        assert_eq!(frame, gpu.pixels().unwrap(), "The presentation copy changed the composited image");
        let clean = interior(&frame);
        let clean_caption = caption_area(&frame);
        assert!(
            clean_caption.chunks_exact(4).any(|p| p[0] > 128 && p[2] > 128 && p[1] < 110),
            "the HUD caption has no visible ink"
        );
        let original = gpu.controls[&id].active().bind_group.clone();

        let assert_hud = |rendered: &[u8]| {
            assert_eq!(interior(rendered), clean);
            assert_eq!(caption_area(rendered), clean_caption);
            assert_ne!(rendered, frame, "the effect should still change the world");
        };
        #[cfg(feature = "post-fx")]
        {
            let mut effected = view.clone();
            effected.effects.exposure_ev = -1.;
            effected.effects.blur_radius = 8;
            gpu.render(&scene, &effected, None).unwrap();
            assert_hud(&gpu.pixels().unwrap());
        }
        for (grain, scanlines, monochrome) in [
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ] {
            scene.entities[2].film_grain = grain;
            scene.entities[2].scanlines = scanlines;
            scene.monochrome_materials = monochrome;
            gpu.render(&scene, &view, None).unwrap();
            assert_hud(&gpu.pixels().unwrap());
        }
        scene.entities[2].film_grain = true;
        scene.entities[2].scanlines = true;
        scene.graphics = crate::effects::Graphics2D {
            gi: true,
            ao: true,
            bloom: true,
            aa: true,
        };
        gpu.render(&scene, &view, None).unwrap();
        assert_hud(&gpu.pixels().unwrap());

        scene.entities[0].ui.as_mut().unwrap().english = Some("Unused alternate caption".into());
        scene.entities[0].visual.as_mut().unwrap().color[3] = 0.5;
        gpu.render(&scene, &view, None).unwrap();
        assert_eq!(gpu.controls[&id].active().bind_group, original);
        assert_ne!(interior(&gpu.pixels().unwrap()), clean);

        scene.entities[0].ui.as_mut().unwrap().caption = "Resume".into();
        gpu.render(&scene, &view, None).unwrap();
        assert_ne!(gpu.controls[&id].active().bind_group, original);
    }

    #[test]
    #[ignore = "requires a native GPU adapter"]
    fn custom_material_matches_play_and_packaged_pixels_and_preserves_composition() {
        use crate::{
            Entity, Project, UiKind, material::MaterialProgram, package::GamePackage,
            runtime::{Input, Runtime, exposure_trace::Tick},
        };
        let mut project = Project::new("Custom material".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let back = Entity::sprite("Back", [0.; 3], [64., 48., 1.], [1., 0., 0., 1.]);
        let mut front =
            Entity::sprite("Front", [0., 0., 0.01], [48., 24., 1.], [0.2, 0.7, 0., 0.5]);
        front.visual.as_mut().unwrap().material_program = Some(MaterialProgram::V1 {
            source: "stripe step 0.5 u\nout 0 stripe 1".into(),
        });
        let stroke = Entity::sprite("Outline", [0.5, 0., 0.02], [1., 20., 1.], [1.; 4]);
        let mut label = Entity::ui_control(UiKind::Label, [0., 42., 0.1]);
        label.visual.as_mut().unwrap().size = [80., 20., 1.];
        label.ui.as_mut().unwrap().caption = "OPEN".into();
        project.scene.entities = vec![back, front, stroke, label];
        let mut play = Runtime::from_current_scene(&project).unwrap();
        let game = GamePackage::new(project.clone());
        let game = GamePackage::from_json(&game.to_json().unwrap()).unwrap();
        let mut standalone = Runtime::new(&game.project).unwrap();
        for tick in 1..=8 {
            play.step(1. / 60., Input::default());
            standalone.step(1. / 60., Input::default());
            assert_eq!(Tick::capture(&play, tick), Tick::capture(&standalone, tick));
        }
        let mut renderer = pollster::block_on(Renderer::offscreen_profiled(128, 128)).unwrap();
        let view = View {
            zoom: 64.,
            grid: false,
            ..Default::default()
        };
        let mut draw = |scene: &Scene, enabled: bool| {
            renderer.set_material_programs_enabled(enabled);
            renderer.render(scene, &view, None).unwrap();
            assert!(
                renderer.material_fallbacks().next().is_none(),
                "{:?}",
                renderer.material_fallbacks().collect::<Vec<_>>()
            );
            renderer.pixels().unwrap()
        };
        let authored = draw(&play.presentation_snapshot_for(&view), true);
        assert_eq!(
            authored,
            draw(&standalone.presentation_snapshot_for(&view), true)
        );
        let fallback = draw(&standalone.presentation_snapshot_for(&view), false);
        project.scene.entities[1]
            .visual
            .as_mut()
            .unwrap()
            .material_program = None;
        assert_eq!(fallback, draw(&project.scene, true));
        let pixel = |image: &[u8], x: usize, y: usize| -> [u8; 4] {
            let start = (y * 128 + x) * 4;
            image[start..start + 4].try_into().unwrap()
        };
        let left = pixel(&authored, 52, 64);
        let right = pixel(&authored, 76, 64);
        assert!(left[0] > 150 && left[2] > 150 && left[1] <= 1, "{left:?}");
        assert!(
            right[0] > 150 && right[1] > 150 && right[2] > 150,
            "{right:?}"
        );
        assert_eq!(pixel(&authored, 64, 64), [255; 4]);
        assert_eq!(pixel(&authored, 64, 64), pixel(&fallback, 64, 64));
        assert_eq!(&authored[..128 * 36 * 4], &fallback[..128 * 36 * 4]);
        assert!(
            authored[..128 * 36 * 4]
                .chunks_exact(4)
                .any(|p| p[0] > 220 && p[1] > 220)
        );
        assert!(
            authored
                .chunks_exact(4)
                .zip(fallback.chunks_exact(4))
                .all(|(a, b)| a[3] == b[3])
        );
        assert!(renderer.material_pipelines.is_empty());
        let mut samples = |scene: &Scene| {
            let mut times = Vec::new();
            for frame in 0..20 {
                renderer.render(scene, &view, None).unwrap();
                if let Some(ms) = renderer.viewport_gpu_ms().unwrap()
                    && frame >= 4
                {
                    times.push(ms);
                }
            }
            times.sort_by(f64::total_cmp);
            (times.get(times.len() / 2).copied(), times.last().copied())
        };
        let material = samples(&play.presentation_snapshot_for(&view));
        let default = samples(&project.scene);
        println!(
            "{} viewport GPU ms (median, max): material {material:?}, default {default:?}",
            renderer.adapter_name
        );
    }

    #[test]
    #[ignore = "requires a native GPU adapter"]
    fn vertical_mirror_and_pivot_move_the_drawn_sprite() {
        let mut bytes = Vec::new();
        // Red and green on top, blue and white below.
        let image: [[u8; 4]; 4] = [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255], [255; 4]];
        {
            let mut encoder = png::Encoder::new(&mut bytes, 2, 2);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.write_header().unwrap().write_image_data(bytemuck::cast_slice(&image)).unwrap();
        }
        let texture = Uuid::new_v4();
        let mut gpu = pollster::block_on(Renderer::offscreen(128, 128)).unwrap();
        gpu.set_texture(texture, &bytes).unwrap();
        let mut scene = crate::Project::new("Mirror".into(), "empty").unwrap().scene;
        let mut sprite = crate::Entity::sprite("Sign", [0.; 3], [1.; 3], [1.; 4]);
        sprite.visual.as_mut().unwrap().texture = Some(texture);
        scene.entities.push(sprite);
        let view = View { center: [0.; 3], zoom: 1., grid: false, ..Default::default() };
        let mut frame = |flip_x, flip_y, pivot| {
            let visual = scene.entities[0].visual.as_mut().unwrap();
            (visual.flip_x, visual.flip_y, visual.pivot) = (flip_x, flip_y, pivot);
            gpu.render(&scene, &view, None).unwrap();
            let pixels = gpu.pixels().unwrap();
            // The upper left quarter of the sprite, and the same point one sprite lower.
            [(40, 40), (40, 72), (40, 8), (40, 104)].map(|(x, y): (usize, usize)| {
                let start = (y * 128 + x) * 4;
                <[u8; 4]>::try_from(&pixels[start..start + 4]).unwrap()
            })
        };
        let centre = [0.5; 2];
        assert_eq!(frame(false, false, centre)[..2], [image[0], image[2]]);
        assert_eq!(frame(false, true, centre)[..2], [image[2], image[0]]);
        assert_eq!(frame(true, true, centre)[..2], [image[3], image[1]]);
        // With the bottom middle on the origin the sprite spans y 0 to 1 (rows 0 to 63);
        // mirrored, that image point stays on the origin and the sprite hangs below it.
        let raised = frame(false, false, [0.5, 1.]);
        assert_eq!(raised[2], image[0]);
        assert!(!image.contains(&raised[3]));
        let hanging = frame(false, true, [0.5, 1.]);
        assert_eq!(hanging[1], image[2]);
        assert!(!image.contains(&hanging[2]));
    }

    #[test]
    #[ignore = "requires a native GPU adapter"]
    fn order_in_layer_and_y_sort_decide_which_sprite_covers() {
        use crate::tilemap::Layer;
        let mut gpu = pollster::block_on(Renderer::offscreen(64, 64)).unwrap();
        let mut scene = crate::Project::new("Order".into(), "empty").unwrap().scene;
        let [red, blue] = [[1., 0., 0., 1.], [0., 0., 1., 1.]];
        for (y, color) in [(0., red), (0.2, blue)] {
            let mut sprite = crate::Entity::sprite("Crate", [0., y, 0.], [1.; 3], color);
            sprite.draw_layer = Some(Layer::Ground);
            scene.entities.push(sprite);
        }
        let view = View { mode: "2d".into(), center: [0., 0.1, 0.], zoom: 1., grid: false, ..Default::default() };
        let mut centre = |scene: &crate::Scene| {
            gpu.render(scene, &view, None).unwrap();
            let pixels = gpu.pixels().unwrap();
            let start = (32 * 64 + 32) * 4;
            [pixels[start], pixels[start + 2]]
        };
        // Scene order puts the higher blue crate on top.
        assert_eq!(centre(&scene), [0, 255]);
        scene.layers.iter_mut().find(|l| l.id == Layer::Ground).unwrap().y_sort = true;
        assert_eq!(centre(&scene), [255, 0]);
        scene.entities[1].visual.as_mut().unwrap().sort_order = 1;
        assert_eq!(centre(&scene), [0, 255]);
    }

    #[test]
    #[ignore = "requires a native GPU adapter"]
    fn blend_modes_combine_with_the_background_in_linear_light() {
        use crate::BlendMode;
        let mut gpu = pollster::block_on(Renderer::offscreen(32, 32)).unwrap();
        let mut scene = crate::Project::new("Blend".into(), "empty").unwrap().scene;
        let background = [0.5, 0.25, 1.];
        for (z, color) in [(-0.5, [0.5, 0.25, 1., 1.]), (0., [0.5, 0.5, 0.5, 0.5])] {
            let mut sprite = crate::Entity::sprite("Quad", [0., 0., z], [4.; 3], color);
            sprite.visual.as_mut().unwrap().unlit = true;
            scene.entities.push(sprite);
        }
        let view = View { mode: "2d".into(), center: [0.; 3], zoom: 1., grid: false, ..Default::default() };
        let encode = |linear: f32| {
            let v = linear.clamp(0., 1.);
            let srgb = if v <= 0.0031308 { v * 12.92 } else { 1.055 * v.powf(1. / 2.4) - 0.055 };
            (srgb * 255.).round() as i32
        };
        // Foreground colour c = 0.5 at alpha a = 0.5 over the background b.
        let expected: [(BlendMode, fn(f32) -> f32); 4] = [
            (BlendMode::Alpha, |b| 0.25 + b * 0.5),
            (BlendMode::Additive, |b| 0.25 + b),
            (BlendMode::Multiply, |b| b * 0.75),
            (BlendMode::Screen, |b| 0.25 + b * 0.75),
        ];
        for (mode, blend) in expected {
            scene.entities[1].visual.as_mut().unwrap().blend = mode;
            gpu.render(&scene, &view, None).unwrap();
            let pixels = gpu.pixels().unwrap();
            let start = (16 * 32 + 16) * 4;
            for channel in 0..3 {
                let want = encode(blend(background[channel]));
                let got = i32::from(pixels[start + channel]);
                assert!((got - want).abs() <= 1, "{mode:?} channel {channel}: {got} != {want}");
            }
        }
        // The blend mode is part of the batch, so the two sprites take two draws.
        assert_eq!(gpu.last_frame_stats().world_draws, 2);

        // With bloom every mode draws through its two-target pipeline: black still darkens
        // under alpha and multiply and leaves the light showing under screen and additive.
        scene.graphics.bloom = true;
        scene.entities[0].light = Some(crate::effects::Light2D { radius: 2., ..Default::default() });
        scene.entities[0].visual.as_mut().unwrap().color = [1.; 4];
        let front = scene.entities[1].visual.as_mut().unwrap();
        front.color = [0., 0., 0., 1.];
        front.size = [16., 16., 1.];
        for (mode, dark) in [
            (BlendMode::Alpha, true),
            (BlendMode::Multiply, true),
            (BlendMode::Screen, false),
            (BlendMode::Additive, false),
        ] {
            scene.entities[1].visual.as_mut().unwrap().blend = mode;
            gpu.render(&scene, &view, None).unwrap();
            let pixels = gpu.pixels().unwrap();
            let start = (16 * 32 + 16) * 4;
            assert_eq!(pixels[start..start + 3].iter().all(|&c| c <= 2), dark, "{mode:?}: {:?}", &pixels[start..start + 3]);
        }
    }

    #[test]
    #[ignore = "requires a native GPU adapter"]
    fn nine_slices_keep_corners_and_stretch_the_middle() {
        use crate::texture::TextureRegion;
        let [red, yellow, magenta, cyan, green, blue, grey] = [
            [255, 0, 0, 255], [255, 255, 0, 255], [255, 0, 255, 255], [0, 255, 255, 255],
            [0, 255, 0, 255], [0, 0, 255, 255], [128, 128, 128, 255],
        ];
        // A 3×3 frame on a 4×3 sheet whose last column is grey padding.
        let image = [
            red, green, yellow, grey,
            green, blue, green, grey,
            magenta, green, cyan, grey,
        ];
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, 4, 3);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.write_header().unwrap().write_image_data(bytemuck::cast_slice(&image)).unwrap();
        }
        let id = Uuid::new_v4();
        let mut gpu = pollster::block_on(Renderer::offscreen(128, 128)).unwrap();
        gpu.set_texture(id, &bytes).unwrap();
        let mut scene = crate::Project::new("Slices".into(), "empty").unwrap().scene;
        let mut sprite = crate::Entity::sprite("Panel", [0.; 3], [3., 1., 1.], [1.; 4]);
        let visual = sprite.visual.as_mut().unwrap();
        visual.texture = Some(id);
        visual.region = Some(TextureRegion { x: 0, y: 0, width: 3, height: 3 });
        visual.nine_slice = [1; 4];
        scene.entities.push(sprite);
        // 32 pixels per world unit; a source pixel spans the smaller stretch, 1/3 unit.
        let view = View { mode: "2d".into(), center: [0.; 3], zoom: 2., grid: false, ..Default::default() };
        let at = |gpu: &mut Renderer, scene: &crate::Scene, points: &[[f32; 2]]| {
            gpu.render(scene, &view, None).unwrap();
            let pixels = gpu.pixels().unwrap();
            points
                .iter()
                .map(|[x, y]| {
                    let (px, py) = ((64. + x * 32.) as usize, (64. - y * 32.) as usize);
                    let start = (py * 128 + px) * 4;
                    [pixels[start], pixels[start + 1], pixels[start + 2], 255]
                })
                .collect::<Vec<_>>()
        };
        let points = [[-1.4, 0.4], [1.4, 0.4], [-1.4, -0.4], [1.4, -0.4], [-1., 0.], [0., 0.4], [0., 0.]];
        assert_eq!(at(&mut gpu, &scene, &points), [red, yellow, magenta, cyan, blue, green, blue]);
        assert_eq!(gpu.last_frame_stats().quads, 9);
        // Mirroring mirrors the whole frame, corners included.
        scene.entities[0].visual.as_mut().unwrap().flip_x = true;
        assert_eq!(at(&mut gpu, &scene, &points), [yellow, red, cyan, magenta, blue, green, blue]);
        // Without slices the left fifth of the width is the left edge.
        let visual = scene.entities[0].visual.as_mut().unwrap();
        visual.flip_x = false;
        visual.nine_slice = [0; 4];
        assert_eq!(at(&mut gpu, &scene, &[[-1., 0.]]), [green]);
    }

    #[test]
    #[ignore = "requires a native GPU adapter"]
    fn repeats_wrap_within_the_image_or_its_region() {
        use crate::texture::TextureRegion;
        let [red, blue, grey] = [[255, 0, 0, 255], [0, 0, 255, 255], [128, 128, 128, 255]];
        let png = |pixels: &[[u8; 4]]| {
            let mut bytes = Vec::new();
            {
                let mut encoder = png::Encoder::new(&mut bytes, pixels.len() as u32, 1);
                encoder.set_color(png::ColorType::Rgba);
                encoder.set_depth(png::BitDepth::Eight);
                encoder.write_header().unwrap().write_image_data(bytemuck::cast_slice(pixels)).unwrap();
            }
            bytes
        };
        let [pair, padded] = [Uuid::new_v4(), Uuid::new_v4()];
        let mut gpu = pollster::block_on(Renderer::offscreen(128, 128)).unwrap();
        gpu.set_texture(pair, &png(&[red, blue])).unwrap();
        gpu.set_texture(padded, &png(&[red, blue, grey])).unwrap();
        let mut scene = crate::Project::new("Repeat".into(), "empty").unwrap().scene;
        let mut sprite = crate::Entity::sprite("Fence", [0.; 3], [4., 1., 1.], [1.; 4]);
        let visual = sprite.visual.as_mut().unwrap();
        visual.texture = Some(pair);
        visual.repeat = [2., 1.];
        scene.entities.push(sprite);
        let view = View { mode: "2d".into(), center: [0.; 3], zoom: 2., grid: false, ..Default::default() };
        let row = |gpu: &mut Renderer, scene: &crate::Scene| {
            gpu.render(scene, &view, None).unwrap();
            let pixels = gpu.pixels().unwrap();
            [-1.5f32, -0.5, 0.5, 1.5].map(|x| {
                let start = (64 * 128 + (64. + x * 32.) as usize) * 4;
                [pixels[start], pixels[start + 1], pixels[start + 2], 255]
            })
        };
        assert_eq!(row(&mut gpu, &scene), [red, blue, red, blue]);
        assert_eq!(gpu.last_frame_stats().quads, 1);
        // A region wraps inside itself, never into the rest of the sheet.
        let visual = scene.entities[0].visual.as_mut().unwrap();
        visual.texture = Some(padded);
        visual.region = Some(TextureRegion { x: 0, y: 0, width: 2, height: 1 });
        assert_eq!(row(&mut gpu, &scene), [red, blue, red, blue]);
        scene.smooth_sprites = true;
        assert!(row(&mut gpu, &scene).iter().all(|c| c[1] < 64), "no grey bleeds in");
        scene.smooth_sprites = false;
        scene.entities[0].visual.as_mut().unwrap().flip_x = true;
        assert_eq!(row(&mut gpu, &scene), [blue, red, blue, red]);
        // A fraction shows part of the last copy.
        let visual = scene.entities[0].visual.as_mut().unwrap();
        visual.flip_x = false;
        visual.repeat = [1.5, 1.];
        assert_eq!(row(&mut gpu, &scene), [red, blue, blue, red]);
    }

    #[test]
    #[ignore = "requires a native GPU adapter"]
    fn sheet_regions_match_standalone_images_for_sprites_and_tiles() {
        use crate::{texture::TextureRegion, tilemap::{Layer, Tile}};

        fn png(width: u32, height: u32, pixels: &[[u8; 4]]) -> Vec<u8> {
            let mut bytes = Vec::new();
            {
                let mut encoder = png::Encoder::new(&mut bytes, width, height);
                encoder.set_color(png::ColorType::Rgba);
                encoder.set_depth(png::BitDepth::Eight);
                encoder.write_header().unwrap().write_image_data(bytemuck::cast_slice(pixels)).unwrap();
            }
            bytes
        }

        // Contrasting neighbors expose leakage from all four borders, including
        // a single-texel tile. A gradient exposes a half-texel inset on the quad.
        let image = [
            [255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255], [255; 4],
            [0, 0, 0, 255], [255, 255, 0, 255], [0, 255, 255, 255], [0, 0, 255, 255],
        ];
        let tile = [0, 255, 0, 255];
        let mut atlas = [[255, 0, 255, 255]; 64];
        atlas[9..13].copy_from_slice(&image[..4]);
        atlas[17..21].copy_from_slice(&image[4..]);
        atlas[54] = tile;
        let [sheet, sprite_id, tile_id] = std::array::from_fn(|_| Uuid::new_v4());
        let mut gpu = pollster::block_on(Renderer::offscreen(128, 128)).unwrap();
        gpu.set_texture(sheet, &png(8, 8, &atlas)).unwrap();
        gpu.set_texture(sprite_id, &png(4, 2, &image)).unwrap();
        gpu.set_texture(tile_id, &png(1, 1, &[tile])).unwrap();

        let mut scene = crate::Project::new("Sheet".into(), "empty").unwrap().scene;
        let mut sprite = crate::Entity::sprite("Frame", [-0.5, 0.5, 0.], [1.; 3], [1.; 4]);
        let visual = sprite.visual.as_mut().unwrap();
        visual.texture = Some(sprite_id);
        visual.render_trim = Some([0.25, 0., 1., 1.]);
        scene.entities.push(sprite);
        scene.tiles.push(Tile {
            cell: [0, 0],
            layer: Layer::Ground,
            texture: Some(tile_id),
            region: None,
        });
        let view = View { center: [0., 0.5, 0.], zoom: 1., grid: false, ..Default::default() };
        for smooth in [false, true] {
            for flip in [false, true] {
                scene.smooth_sprites = smooth;
                scene.entities[0].visual.as_mut().unwrap().flip_x = flip;
                gpu.render(&scene, &view, None).unwrap();
                assert_eq!(gpu.last_frame_stats().world_draws, 2);
                assert_eq!(gpu.last_frame_stats().quads, 2);
                let reference = gpu.pixels().unwrap();
                assert_eq!(reference.len(), 128 * 128 * 4);
                let mut packed = scene.clone();
                let visual = packed.entities[0].visual.as_mut().unwrap();
                visual.texture = Some(sheet);
                visual.region = Some(TextureRegion { x: 1, y: 1, width: 4, height: 2 });
                packed.tiles[0].texture = Some(sheet);
                packed.tiles[0].region = Some(TextureRegion { x: 6, y: 6, width: 1, height: 1 });
                gpu.render(&packed, &view, None).unwrap();
                let pixels = gpu.pixels().unwrap();
                assert_eq!(gpu.last_frame_stats().world_draws, 1);
                assert_eq!(gpu.last_frame_stats().quads, 2);
                assert_eq!(pixels.len(), reference.len());
                let pixel = |x: usize| {
                    let start = (32 * 128 + x) * 4;
                    &pixels[start..start + 4]
                };
                assert_eq!(pixel(64), &tile);
                assert_eq!(pixel(if flip { 0 } else { 63 }), &image[3]);
                assert_eq!(
                    pixels.iter().zip(&reference).position(|(a, b)| a != b),
                    None,
                    "first differing byte with smooth={smooth}, flip={flip}"
                );
            }
        }
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    #[ignore = "requires a native GPU adapter"]
    fn atlas_pages_render_the_same_frame_with_fewer_draws() {
        use crate::{
            package::GamePackage,
            texture::{DecodedTexture, TextureAsset, TextureRegion},
            tilemap::{Layer, Tile},
        };
        use base64::{Engine as _, engine::general_purpose::STANDARD};

        // Hard edges, translucent texels and distinct neighbours expose any sampling
        // across a slot border or a shifted texel.
        fn image(width: u32, height: u32, seed: u32) -> DecodedTexture {
            let rgba = (0..width * height)
                .flat_map(|i| {
                    let v = i.wrapping_mul(2654435761).wrapping_add(seed.wrapping_mul(40503));
                    [(v >> 8) as u8, (v >> 16) as u8, (v >> 24) as u8, [255, 255, 160, 0][(v & 3) as usize]]
                })
                .collect();
            DecodedTexture { width, height, rgba }
        }
        let mut project = crate::Project::new("Atlas parity".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let mut game = GamePackage::new(project.clone());
        let mut add = |project: &mut crate::Project, image: DecodedTexture| {
            let png = crate::texture::encode_png(&image).unwrap();
            let id = Uuid::new_v4();
            project.textures.insert(id, TextureAsset::from_png(format!("{id}.png"), &png).unwrap());
            game.textures.insert(id, STANDARD.encode(png));
            id
        };
        let trimmed = add(&mut project, image(4, 2, 1));
        let sheet = add(&mut project, image(8, 8, 2));
        let material = add(&mut project, image(3, 3, 3));
        let caster = add(&mut project, image(5, 4, 4));
        let mapped = add(&mut project, image(2, 2, 5));
        let map = add(&mut project, image(2, 2, 6));
        let normal = add(&mut project, image(2, 2, 7));
        let height = add(&mut project, image(2, 2, 8));
        let sprite = |name, x: f32, y: f32, texture| {
            let mut entity = crate::Entity::sprite(name, [x, y, 0.], [0.7, 0.45, 1.], [1.; 4]);
            entity.visual.as_mut().unwrap().texture = Some(texture);
            entity
        };
        let mut a = sprite("Trimmed", -0.6, 0.5, trimmed);
        a.visual.as_mut().unwrap().render_trim = Some([0.25, 0., 1., 1.]);
        let mut b = sprite("Region", 0.2, 0.5, sheet);
        let visual = b.visual.as_mut().unwrap();
        visual.region = Some(TextureRegion { x: 1, y: 3, width: 5, height: 4 });
        visual.render_trim = Some([0.2, 0.25, 1., 0.75]);
        // Repeats wrap within the region and nine slices map each slice, packed or not.
        visual.repeat = [2., 1.5];
        let mut c = sprite("Material", -0.6, -0.1, material);
        c.visual.as_mut().unwrap().material_program =
            Some(crate::material::MaterialProgram::V1 { source: "out u v b".into() });
        let mut d = sprite("Caster", 0.2, -0.1, caster);
        d.body = Some(crate::Body { kind: crate::BodyKind::Static, ..Default::default() });
        // Its shadow outline comes from the region mask built from the cropped image.
        d.visual.as_mut().unwrap().region = Some(TextureRegion { x: 1, y: 0, width: 4, height: 4 });
        d.visual.as_mut().unwrap().nine_slice = [1; 4];
        let mut e = sprite("Mapped", -0.2, -0.6, mapped);
        e.visual.as_mut().unwrap().repeat = [2., 1.5];
        e.visual.as_mut().unwrap().material = Some(crate::authoring::Material2D {
            parameter_map: Some(map),
            normal_map: Some(normal),
            height_map: Some(height),
            normal_strength: 0.75,
            height_strength: 0.4,
            emission: 1.,
            ..Default::default()
        });
        let mut lamp = crate::Entity::empty("Lamp", [0.9, 0.9, 0.]);
        lamp.light = Some(crate::effects::Light2D::default());
        // The custom material and the parameter map each need their own draw, so the three
        // plain packed sprites come first and share one.
        project.scene.entities = vec![a, b, d, c, e, lamp];
        // Tiles share packed images with sprites, one through a region.
        project.scene.tiles = vec![
            Tile {
                cell: [-1, -1],
                layer: Layer::Ground,
                texture: Some(sheet),
                region: Some(TextureRegion { x: 6, y: 6, width: 2, height: 1 }),
            },
            Tile { cell: [0, -1], layer: Layer::Ground, texture: Some(trimmed), region: None },
        ];
        game.project = project;
        game.validate().unwrap();

        let mut packed = game.clone();
        let candidates = crate::package::atlas::atlas_candidates(&packed.project);
        assert_eq!(candidates, [trimmed, sheet, material, caster].into_iter().collect());
        assert_eq!(packed.pack_textures(&candidates).unwrap(), 4);
        packed.validate().unwrap();
        assert_eq!(packed.atlas.pages.len(), 1);

        let view = View { center: [0., 0., 0.], zoom: 1.2, grid: false, ..Default::default() };
        let mut gpu = pollster::block_on(Renderer::offscreen_profiled(160, 160)).unwrap();
        println!("Atlas parity: {} ({:?})", gpu.adapter_name, gpu.adapter_backend);
        let frame = |gpu: &mut Renderer, game: &GamePackage, scene: &Scene, streamed: bool| {
            if streamed {
                gpu.load_streamed_textures(game).unwrap();
            } else {
                gpu.load_textures(game).unwrap();
            }
            gpu.render(scene, &view, None).unwrap();
            (gpu.pixels().unwrap(), gpu.last_frame_stats())
        };
        // The native player streams tile-only images; editor Play and tests load eagerly.
        for (smooth, streamed) in [(false, false), (true, false), (false, true), (true, true)] {
            for flip in [false, true] {
                let mut scene = game.project.scene.clone();
                scene.smooth_sprites = smooth;
                for entity in &mut scene.entities {
                    if let Some(visual) = &mut entity.visual {
                        visual.flip_x = flip;
                    }
                }
                let (reference, standalone) = frame(&mut gpu, &game, &scene, streamed);
                let (pixels, atlas) = frame(&mut gpu, &packed, &scene, streamed);
                assert_eq!(atlas.quads, standalone.quads);
                assert!(
                    atlas.world_draws + 3 == standalone.world_draws,
                    "{atlas:?} vs {standalone:?}"
                );
                assert_eq!(pixels.len(), reference.len());
                if let Some((i, (page, png))) = pixels.chunks_exact(4)
                    .zip(reference.chunks_exact(4))
                    .enumerate()
                    .find(|(_, (a, b))| a != b)
                {
                    panic!(
                        "pixel ({}, {}): atlas={page:?}, PNG={png:?}, smooth={smooth}, streamed={streamed}, flip={flip}",
                        i % 160, i / 160,
                    );
                }
                assert!(reference.chunks_exact(4).any(|p| p != [0, 0, 0, 255] && p[3] != 0));
            }
        }
    }

    #[test]
    #[ignore = "requires a native GPU adapter"]
    fn protected_rgba_follows_the_trim_and_horizontal_flip() {
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, 4, 2);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.write_header().unwrap().write_image_data(&[235, 145, 42, 128].repeat(8)).unwrap();
        }
        let texture = Uuid::new_v4();
        let mut scene = crate::Project::new("Trimmed face".into(), "empty").unwrap().scene;
        let mut sprite = crate::Entity::sprite("Face", [8., 0., 0.], [48., 24., 1.], [1.; 4]);
        let visual = sprite.visual.as_mut().unwrap();
        visual.texture = Some(texture);
        visual.render_trim = Some([0.25, 0., 1., 1.]);
        visual.render_protection = Some([0.25, 0., 0.5, 1.]);
        visual.material_program = Some(crate::material::MaterialProgram::V1 { source: "out 0 0 1".into() });
        scene.entities.push(sprite);
        let mut gpu = pollster::block_on(Renderer::offscreen(128, 128)).unwrap();
        gpu.set_texture(texture, &bytes).unwrap();
        let view = View { zoom: 64., grid: false, ..Default::default() };
        let mut draw = |scene: &Scene, enabled| {
            gpu.set_material_programs_enabled(enabled);
            gpu.render(scene, &view, None).unwrap();
            gpu.pixels().unwrap()
        };
        let pixel = |rgba: &[u8], x: usize| -> [u8; 4] {
            let start = (64 * 128 + x) * 4;
            rgba[start..start + 4].try_into().unwrap()
        };
        for region in [None, Some(crate::texture::TextureRegion { x: 3, y: 0, width: 1, height: 2 })] {
            scene.entities[0].visual.as_mut().unwrap().region = region;
            for (flip, protected, exposed) in [(false, 66, 78), (true, 78, 66)] {
                scene.entities[0].visual.as_mut().unwrap().flip_x = flip;
                let reference = draw(&scene, false);
                let changed = draw(&scene, true);
                assert_eq!(pixel(&changed, protected), pixel(&reference, protected));
                assert_ne!(pixel(&changed, exposed), pixel(&reference, exposed));
                assert_eq!(pixel(&changed, exposed)[3], pixel(&reference, exposed)[3]);
            }
        }
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    #[ignore = "requires a native GPU adapter"]
    fn streamed_tile_chunks_match_eager_frames_and_keep_the_previous_frame_on_failure() {
        use crate::{
            Entity, Project,
            package::GamePackage,
            texture::TextureAsset,
            tilemap::{Layer, Tile},
        };
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        // Exercise the unaligned row and split-upload path under the allocation audit.
        const SIDE: usize = if cfg!(feature = "render-allocation-audit") { 513 } else { 128 };
        let [left, near, far, shared] = std::array::from_fn(|_| Uuid::new_v4());
        let mut project = Project::new("Streamed tiles".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let mut packed = BTreeMap::new();
        for (index, id) in [left, near, far, shared].into_iter().enumerate() {
            let mut png = Vec::new();
            {
                let mut encoder = png::Encoder::new(&mut png, SIDE as u32, SIDE as u32);
                encoder.set_color(png::ColorType::Rgba);
                encoder.set_depth(png::BitDepth::Eight);
                let color = [50 + index as u8 * 45, 160, 70, 255];
                encoder
                    .write_header()
                    .unwrap()
                    .write_image_data(&color.repeat(SIDE * SIDE))
                    .unwrap();
            }
            project.textures.insert(
                id,
                TextureAsset::from_png(format!("tile-{index}.png"), &png).unwrap(),
            );
            packed.insert(id, STANDARD.encode(png));
        }
        let mut sprite = Entity::sprite("Pinned", [-31.5, 1.5, 0.], [1.; 3], [1.; 4]);
        sprite.visual.as_mut().unwrap().texture = Some(shared);
        project.scene.entities.push(sprite);
        project.scene.tiles = [
            ([-32, 0], left),
            ([-8, 0], near),
            ([64, 0], far),
            ([64, 1], shared),
        ]
        .map(|(cell, texture)| Tile {
            cell,
            layer: Layer::Ground,
            texture: Some(texture),
            region: None,
        })
        .to_vec();
        let mut game = GamePackage::new(project);
        game.textures = packed;
        game.validate().unwrap();
        let scene = &game.project.scene;
        let mut eager = pollster::block_on(Renderer::offscreen(128, 128)).unwrap();
        let mut streamed = pollster::block_on(Renderer::offscreen(128, 128)).unwrap();
        let now = std::time::Instant::now();
        eager.load_textures(&game).unwrap();
        let eager_load = now.elapsed();
        let now = std::time::Instant::now();
        streamed.load_streamed_textures(&game).unwrap();
        let stream_load = now.elapsed();
        assert_eq!(streamed.textures.len(), 4);
        let camera = |x| View {
            center: [x, 0.5, 0.],
            zoom: 2.,
            grid: false,
            ..Default::default()
        };
        let (mut eager_frames, mut streamed_frames) = (Vec::new(), Vec::new());
        for (x, texture) in [
            (-31.5, left),
            (64.5, far),
            (-7.5, near),
            (-31.5, left),
            (64.5, far),
        ] {
            let view = camera(x);
            let now = std::time::Instant::now();
            eager.render(scene, &view, None).unwrap();
            let reference = eager.pixels().unwrap();
            eager_frames.push(now.elapsed());
            let now = std::time::Instant::now();
            #[cfg(feature = "render-allocation-audit")]
            {
                let before = wgpu::hal::resource_audit::snapshot();
                let sample = allocation_counter::measure(|| {
                    let visible = streamed.prepare_streamed_tiles(scene, &view).unwrap().unwrap();
                    streamed.tile_stream.as_mut().unwrap().recycle_visibility(visible);
                });
                let after = wgpu::hal::resource_audit::snapshot();
                let requests = std::array::from_fn::<_, 19, _>(|i| after[i] - before[i]);
                println!("inline_upload x={x} calls={} bytes={} hal={requests:?}", sample.count_total, sample.bytes_total);
                assert_eq!((sample.count_total, sample.bytes_total), (0, 0));
                assert_eq!(requests, [0; 19]);
            }
            streamed.render(scene, &view, None).unwrap();
            let pixels = streamed.pixels().unwrap();
            streamed_frames.push(now.elapsed());
            assert_eq!(pixels, reference);
            assert_eq!(streamed.textures.len(), 4);
            assert!(
                streamed.textures.contains_key(&texture) && streamed.textures.contains_key(&shared)
            );
        }
        let metrics = streamed.tile_stream_metrics().unwrap();
        assert_eq!(metrics.gpu_pixels, (SIDE * SIDE) as u64);
        assert_eq!(metrics.peak_gpu_pixels, (3 * SIDE * SIDE) as u64);
        println!(
            "{}: preload eager {eager_load:?}, streamed {stream_load:?}; frame/readback eager {eager_frames:?}, streamed {streamed_frames:?}; tile GPU {metrics:?}",
            streamed.adapter_name
        );

        let mut broken = game.clone();
        broken.textures.insert(far, "corrupt".into());
        let mut recovery = pollster::block_on(Renderer::offscreen(128, 128)).unwrap();
        recovery.load_streamed_textures(&broken).unwrap();
        recovery.render(scene, &camera(-31.5), None).unwrap();
        let preserved = recovery.pixels().unwrap();
        assert!(recovery.render(scene, &camera(64.5), None).is_err());
        assert_eq!(recovery.pixels().unwrap(), preserved);
        assert!(recovery.textures.contains_key(&left) && recovery.textures.contains_key(&shared));
        assert!(!recovery.textures.contains_key(&far));
        assert_eq!(recovery.tile_stream_metrics().unwrap().prepared_frames, 1);
        recovery.render(scene, &camera(-31.5), None).unwrap();
        assert_eq!(recovery.pixels().unwrap(), preserved);

        // Version 2 loads the original sprite and reserves the three tile
        // slots without reading a single plane. Camera reversals reuse them.
        let mut data = crate::package::native_tile_data(
            crate::package::PLAYER_TILE_PLANES.as_bytes(), &game,
        ).unwrap().unwrap();
        let path = std::env::temp_dir().join(format!("mir-stream-{}.mir", Uuid::new_v4()));
        std::fs::write(&path, &data).unwrap();
        let disk = crate::package::read_native_game(&mut std::fs::File::open(&path).unwrap()).unwrap().unwrap();
        let mut planes = pollster::block_on(Renderer::offscreen(128, 128)).unwrap();
        planes.load_streamed_textures(&disk).unwrap();
        assert_eq!(disk.archived_texture_reads(), Some((0, 0)));
        let slots = [left, near, far].map(|id| planes.textures[&id].storage.clone());
        for x in [-31.5, 64.5, -7.5, -31.5, 64.5] {
            let view = camera(x);
            eager.render(scene, &view, None).unwrap();
            #[cfg(feature = "render-allocation-audit")]
            {
                let before = wgpu::hal::resource_audit::snapshot();
                let sample = allocation_counter::measure(|| {
                    let visible = planes.prepare_streamed_tiles(scene, &view).unwrap().unwrap();
                    planes.tile_stream.as_mut().unwrap().recycle_visibility(visible);
                });
                assert_eq!(sample.count_total, 0);
                let after = wgpu::hal::resource_audit::snapshot();
                let requests = std::array::from_fn::<_, 19, _>(|i| after[i] - before[i]);
                println!("plane_upload x={x} calls={} bytes={} hal={requests:?}", sample.count_total, sample.bytes_total);
            }
            planes.render(scene, &view, None).unwrap();
            assert_eq!(planes.pixels().unwrap(), eager.pixels().unwrap());
            assert_eq!(slots, [left, near, far].map(|id| planes.textures[&id].storage.clone()));
        }
        assert_eq!(disk.archived_texture_reads(), Some((3, (3 * SIDE * SIDE * 4) as u64)));
        drop(planes);
        drop(disk);

        let mut ids = [left, near, far];
        ids.sort_unstable();
        let start: usize = ids.iter().map(|&id| game.texture_bytes(id).unwrap().len()).sum();
        data[start + ids.binary_search(&far).unwrap() * SIDE * SIDE * 4] ^= 1;
        std::fs::write(&path, &data).unwrap();
        let disk = crate::package::read_native_game(&mut std::fs::File::open(&path).unwrap()).unwrap().unwrap();
        let mut planes = pollster::block_on(Renderer::offscreen(128, 128)).unwrap();
        planes.load_streamed_textures(&disk).unwrap();
        planes.render(scene, &camera(-31.5), None).unwrap();
        let previous = planes.pixels().unwrap();
        let broken_view = camera(64.5);
        let failure = allocation_counter::measure(|| {
            for _ in 0..2 {
                assert!(matches!(planes.prepare_streamed_tiles(scene, &broken_view),
                    Err(FrameError::Tile(id, "Damaged tile plane")) if id == far));
            }
        });
        assert_eq!(failure.count_total, 0);
        assert!(planes.render(scene, &broken_view, None).is_err());
        assert_eq!(planes.pixels().unwrap(), previous);
        planes.render(scene, &camera(-31.5), None).unwrap();
        assert_eq!(planes.pixels().unwrap(), previous);
        drop(planes);
        drop(disk);
        std::fs::remove_file(path).unwrap();

    }

    #[test]
    fn web_canvas_uses_compatible_srgb_attachment_without_changing_native_surface() {
        for (base, srgb) in [
            (wgpu::TextureFormat::Bgra8Unorm, wgpu::TextureFormat::Bgra8UnormSrgb),
            (wgpu::TextureFormat::Rgba8Unorm, wgpu::TextureFormat::Rgba8UnormSrgb),
        ] {
            let mut caps = wgpu::SurfaceCapabilities::default();
            caps.formats = vec![base];
            let initial = surface_configuration(&caps, 640, 480, 4096).unwrap();
            let (native, canvas) = render_surface_configuration(initial.clone(), false);
            assert_eq!(native.format, base);
            assert!(canvas.is_none());
            let (render, canvas) = render_surface_configuration(initial, true);
            let canvas = canvas.unwrap();
            assert_eq!(render.format, srgb);
            assert_eq!(canvas.format, base);
            assert_eq!(canvas.view_formats, vec![srgb]);
            assert_eq!((render.width, render.height), (canvas.width, canvas.height));
            assert!(render.view_formats.is_empty());
        }
    }

    #[test]
    fn initial_surface_size_fits_gpu_and_missing_capabilities_return_errors() {
        let mut caps = wgpu::SurfaceCapabilities::default();
        assert!(surface_configuration(&caps, 1, 1, 4096).is_err());

        caps.formats = vec![
            wgpu::TextureFormat::Bgra8Unorm,
            wgpu::TextureFormat::Bgra8UnormSrgb,
        ];
        let config = surface_configuration(&caps, u32::MAX, 0, 4096).unwrap();
        assert_eq!(config.width, 4096);
        assert_eq!(config.height, 1);
        assert_eq!(config.format, wgpu::TextureFormat::Bgra8UnormSrgb);

        caps.alpha_modes.clear();
        assert!(surface_configuration(&caps, 1, 1, 4096).is_err());
    }
}
