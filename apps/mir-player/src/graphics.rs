use mir_engine::{
    Project,
    render::{Renderer, View},
};
use wgpu::Backends;

mod preferences;
pub use preferences::GraphicsPreferences;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GraphicsApi {
    #[default]
    Auto,
    Dx12,
    Vulkan,
    Metal,
}

impl GraphicsApi {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "dx12" => Ok(Self::Dx12),
            "vulkan" => Ok(Self::Vulkan),
            "metal" => Ok(Self::Metal),
            _ => Err(format!(
                "Unknown graphics API {value:?}. Choose auto, dx12, vulkan, or metal."
            )),
        }
    }

    fn backend(self) -> Option<Backends> {
        match self {
            Self::Auto => None,
            Self::Dx12 => Some(Backends::DX12),
            Self::Vulkan => Some(Backends::VULKAN),
            Self::Metal => Some(Backends::METAL),
        }
    }
}

pub fn initialize<T>(
    choice: Option<GraphicsApi>,
    saved: GraphicsApi,
    create: impl FnMut(Backends) -> Result<T, String>,
) -> Result<T, String> {
    let requested = if choice.is_none() {
        Backends::from_env().or_else(|| saved.backend())
    } else {
        None
    };
    initialize_with(
        std::env::consts::OS,
        choice,
        requested,
        wgpu::Instance::enabled_backend_features(),
        create,
    )
}

fn initialize_with<T>(
    platform: &str,
    choice: Option<GraphicsApi>,
    requested: Option<Backends>,
    enabled: Backends,
    mut create: impl FnMut(Backends) -> Result<T, String>,
) -> Result<T, String> {
    if let Some(backend) = choice.and_then(GraphicsApi::backend) {
        if !enabled.contains(backend) {
            return Err(format!(
                "Graphics API {backend:?} is unavailable in this build"
            ));
        }
        return create(backend)
            .map_err(|error| format!("Cannot initialize graphics API {backend:?}: {error}"));
    }

    let preferred = match platform {
        "windows" => [Backends::DX12, Backends::VULKAN],
        "macos" => [Backends::METAL, Backends::all() - Backends::METAL],
        _ => [Backends::all(), Backends::empty()],
    };
    let requested = requested.filter(|_| choice.is_none());
    if let Some(requested) = requested
        && !requested.intersects(enabled)
    {
        eprintln!(
            "Requested graphics backend {requested:?} unavailable in this build; trying platform defaults"
        );
    }
    let mut tried = Vec::with_capacity(3);
    let mut failures = Vec::with_capacity(3);
    for candidate in requested.into_iter().chain(preferred) {
        let backends = candidate & enabled;
        if backends.is_empty() || tried.contains(&backends) {
            continue;
        }
        tried.push(backends);
        match create(backends) {
            Ok(value) => return Ok(value),
            Err(error) => {
                eprintln!("Cannot initialize graphics backend {backends:?}: {error}");
                failures.push(format!("{backends:?}: {error}"));
            }
        }
    }
    if failures.is_empty() {
        Err("No supported graphics backend is enabled in this build".into())
    } else {
        Err(format!(
            "Cannot initialize graphics ({})",
            failures.join(", ")
        ))
    }
}

// AppKit can block before the first window callback in a session with no GPU.
// Only replay captures need this preflight. The surface still decides whether
// the selected adapter can actually present a frame.
#[cfg(target_os = "macos")]
pub fn check_capture_adapter(choice: Option<GraphicsApi>, saved: GraphicsApi) -> Result<(), String> {
    initialize(choice, saved, |backends| {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends,
            ..Default::default()
        });
        if instance.enumerate_adapters(backends).is_empty() {
            return Err("No compatible GPU adapter for rendering".into());
        }
        Ok(())
    })
    .map_err(|e| format!("Capture unavailable before window creation: {e}"))
}

pub fn renderer_error(error: String) -> String {
    if error.contains("No compatible GPU adapter for rendering") {
        format!("{error}. MIR requires a graphics adapter; --probe-graphics checks availability.")
    } else {
        error
    }
}

/// The last frame's draw calls by pass, for probe and benchmark output.
pub fn draws(gpu: &Renderer) -> serde_json::Value {
    let stats = gpu.last_frame_stats();
    serde_json::json!({
        "world": stats.world_draws,
        "reflection": stats.reflection_draws,
        "controls": stats.hud_draws,
        "quads": stats.quads
    })
}

pub fn probe(baseline: bool, choice: Option<GraphicsApi>) -> Result<(), String> {
    const WIDTH: u32 = 320;
    const HEIGHT: u32 = 180;
    let mut gpu = initialize(choice, GraphicsApi::Auto, |backends| {
        pollster::block_on(Renderer::offscreen_profiled_with_backends(
            WIDTH, HEIGHT, backends,
        ))
    })?;
    let mut project = Project::new("MIR graphics probe".into(), "starter-2d")?;
    if baseline {
        project.scene.graphics = Default::default();
    }
    gpu.set_material_programs_enabled(!baseline);
    gpu.render(&project.scene, &View::default(), None)?;
    let pixels = gpu.pixels()?;
    if pixels.len() != (WIDTH * HEIGHT * 4) as usize {
        return Err("Graphics probe did not return a complete RGBA frame".into());
    }
    println!(
        "{}",
        serde_json::json!({
            "target_os": std::env::consts::OS,
            "target_arch": std::env::consts::ARCH,
            "adapter": gpu.adapter_name,
            "backend": format!("{:?}", gpu.adapter_backend),
            "post_filters": cfg!(feature = "post-fx"),
            "audio": cfg!(feature = "audio"),
            "baseline": baseline,
            "rgba_bytes": pixels.len(),
            "viewport_gpu_ms": gpu.viewport_gpu_ms()?,
            "draws": draws(&gpu)
        })
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_player_build_does_not_enable_gl() {
        assert!(!wgpu::Instance::enabled_backend_features().contains(Backends::GL));
    }

    #[test]
    fn windows_uses_dx12_then_vulkan_on_initialization_failure() {
        let enabled = Backends::DX12 | Backends::VULKAN | Backends::GL;
        let mut attempts = Vec::new();
        let result = initialize_with("windows", None, None, enabled, |backend| {
            attempts.push(backend);
            match backend {
                Backends::DX12 => Err("Could not open device".into()),
                backend => Ok(backend),
            }
        });
        assert_eq!(result.unwrap(), Backends::VULKAN);
        assert_eq!(attempts, [Backends::DX12, Backends::VULKAN]);
        assert_eq!(
            initialize_with("windows", None, None, enabled, Ok).unwrap(),
            Backends::DX12
        );
    }

    #[test]
    fn macos_prefers_metal_and_auto_overrides_the_environment() {
        let enabled = Backends::METAL | Backends::VULKAN;
        assert_eq!(
            initialize_with("macos", None, None, enabled, Ok).unwrap(),
            Backends::METAL
        );
        assert_eq!(
            initialize_with(
                "macos",
                Some(GraphicsApi::Auto),
                Some(Backends::VULKAN),
                enabled,
                Ok
            )
            .unwrap(),
            Backends::METAL
        );
    }

    #[test]
    fn environment_is_tried_first_without_retrying_the_same_failed_backend() {
        let enabled = Backends::DX12 | Backends::VULKAN;
        let mut attempts = Vec::new();
        let error = initialize_with(
            "windows",
            None,
            Some(Backends::VULKAN),
            enabled,
            |backend| {
                attempts.push(backend);
                Err::<(), _>(format!("Adapter unavailable for {backend:?}"))
            },
        )
        .unwrap_err();
        assert_eq!(attempts, [Backends::VULKAN, Backends::DX12]);
        assert!(error.contains("Adapter unavailable for Backends(VULKAN)"));
        assert!(error.contains("Adapter unavailable for Backends(DX12)"));
    }

    #[test]
    fn explicit_api_overrides_environment_and_surfaces_its_own_failure() {
        let mut attempts = Vec::new();
        let error = initialize_with(
            "windows",
            Some(GraphicsApi::Vulkan),
            Some(Backends::DX12),
            Backends::DX12 | Backends::VULKAN,
            |backend| {
                attempts.push(backend);
                Err::<(), _>("Could not open device".into())
            },
        )
        .unwrap_err();
        assert_eq!(attempts, [Backends::VULKAN]);
        assert!(error.contains("VULKAN") && error.contains("Could not open device"));

        let error = initialize_with(
            "macos",
            Some(GraphicsApi::Dx12),
            None,
            Backends::METAL,
            |_| -> Result<(), _> { panic!("unsupported backend must not be initialized") },
        )
        .unwrap_err();
        assert!(error.contains("DX12") && error.contains("unavailable"));
    }
}
