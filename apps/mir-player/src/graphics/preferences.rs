use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use mir_engine::{authoring::GraphicsApiPanel, localization::GameLanguage};
use uuid::Uuid;
use wgpu::{Backend, Backends};

use super::GraphicsApi;

const API_CHOICE_ID: u128 = 0xa55e_5182_a385_45c3_a741_000000030000;
const SELECTABLE_APIS: [GraphicsApi; 4] = [
    GraphicsApi::Auto,
    GraphicsApi::Dx12,
    GraphicsApi::Vulkan,
    GraphicsApi::Metal,
];

impl GraphicsApi {
    fn code(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Dx12 => "dx12",
            Self::Vulkan => "vulkan",
            Self::Metal => "metal",
        }
    }

    fn label(self, language: GameLanguage) -> &'static str {
        match self {
            Self::Auto => language.text("자동", "Auto", "自動"),
            Self::Dx12 => "DX12",
            Self::Vulkan => "Vulkan",
            Self::Metal => "Metal",
        }
    }

    fn control(self) -> Uuid {
        Uuid::from_u128(API_CHOICE_ID + self as u128)
    }

    pub fn from_control(id: Uuid) -> Option<Self> {
        SELECTABLE_APIS.into_iter().find(|api| api.control() == id)
    }
}

fn active_label(backend: Backend) -> &'static str {
    match backend {
        Backend::Dx12 => "DX12",
        Backend::Vulkan => "Vulkan",
        Backend::Metal => "Metal",
        Backend::Gl => "OpenGL",
        Backend::BrowserWebGpu => "WebGPU",
        Backend::Empty => "Empty",
    }
}

pub struct GraphicsPreferences {
    file: Option<PathBuf>,
    saved: GraphicsApi,
    active: Option<Backend>,
    available: Backends,
    save_failed: bool,
}

impl GraphicsPreferences {
    pub fn load(project: Uuid) -> Self {
        let file = directories::ProjectDirs::from("", "MIR", "MIR Games").map(|directories| {
            directories
                .config_dir()
                .join("games")
                .join(project.to_string())
                .join("graphics-api")
        });
        Self::load_from(file)
    }

    fn load_from(file: Option<PathBuf>) -> Self {
        let saved = file
            .as_deref()
            .map_or(GraphicsApi::Auto, |path| match read_choice(path) {
                Ok(choice) => choice,
                Err(error) if error.kind() == io::ErrorKind::NotFound => GraphicsApi::Auto,
                Err(error) => {
                    eprintln!(
                        "Cannot read graphics API preference from {}: {error}",
                        path.display()
                    );
                    GraphicsApi::Auto
                }
            });
        Self {
            file,
            saved,
            active: None,
            available: Backends::empty(),
            save_failed: false,
        }
    }

    pub fn saved(&self) -> GraphicsApi {
        self.saved
    }

    pub fn renderer_started(&mut self, actual: Backend) {
        self.active = Some(actual);
        self.available = actual.into();
        let selectable = Backends::DX12 | Backends::VULKAN | Backends::METAL;
        let alternate = (selectable & wgpu::Instance::enabled_backend_features()) - self.available;
        if alternate.is_empty() {
            return;
        }
        // Enumerate without creating another surface for the player's window.
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends: alternate,
            ..Default::default()
        });
        let minimum = wgpu::Limits::downlevel_webgl2_defaults();
        for adapter in instance.enumerate_adapters(alternate) {
            let limits = adapter.limits();
            if minimum
                .clone()
                .using_resolution(limits.clone())
                .check_limits(&limits)
            {
                self.available |= adapter.get_info().backend.into();
            }
        }
    }

    fn supports(&self, api: GraphicsApi) -> bool {
        api.backend()
            .is_none_or(|backend| self.available.contains(backend))
    }

    pub fn panel(&self, language: GameLanguage) -> Option<GraphicsApiPanel> {
        Some(GraphicsApiPanel {
            current: active_label(self.active?),
            next_launch: self.saved.label(language),
            choices: SELECTABLE_APIS.map(|api| {
                self.supports(api)
                    .then(|| (api.control(), api.label(language)))
            }),
            selected: self.saved.control(),
            save_failed: self.save_failed,
        })
    }

    /// Returns true for a player setting control so it stays out of game input and saves.
    pub fn activate(&mut self, button: Uuid) -> bool {
        let Some(api) = GraphicsApi::from_control(button) else {
            return false;
        };
        if self.active.is_some() && self.supports(api) {
            match self.write_choice(api) {
                Ok(()) => {
                    self.saved = api;
                    self.save_failed = false;
                }
                Err(error) => {
                    eprintln!("Cannot save graphics API preference: {error}");
                    self.save_failed = true;
                }
            }
        }
        true
    }

    fn write_choice(&self, api: GraphicsApi) -> io::Result<()> {
        let path = self.file.as_deref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "No per-user game settings directory",
            )
        })?;
        let directory = path.parent().expect("graphics API preference has a parent");
        fs::create_dir_all(directory)?;
        let mut staging = tempfile::NamedTempFile::new_in(directory)?;
        writeln!(staging, "{}", api.code())?;
        staging.as_file().sync_all()?;
        staging.persist(path).map_err(|error| error.error)?;
        Ok(())
    }
}

fn read_choice(path: &Path) -> io::Result<GraphicsApi> {
    const MAX_BYTES: u64 = 32;
    let mut text = String::new();
    fs::File::open(path)?
        .take(MAX_BYTES + 1)
        .read_to_string(&mut text)?;
    if text.len() as u64 > MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Graphics preference is too large",
        ));
    }
    GraphicsApi::parse(text.trim())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mir_engine::{
        Project,
        render::View,
        runtime::{PresentationFrame, Runtime},
    };

    #[test]
    fn menu_lists_available_apis_and_persists_the_next_launch_choice() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("game").join("graphics-api");
        let mut preferences = GraphicsPreferences::load_from(Some(file.clone()));
        preferences.active = Some(Backend::Dx12);
        preferences.available = Backends::DX12 | Backends::VULKAN;
        let project = Project::new("Settings".into(), "starter-2d").unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        runtime.options.language = GameLanguage::English;
        let mut frame = PresentationFrame::default();
        let view = View::default();
        let closed = crate::menu::scene(&mut frame, &runtime, &view, &preferences);
        assert!(
            closed
                .entities
                .iter()
                .all(|e| GraphicsApi::from_control(e.id).is_none())
        );
        runtime.toggle_settings();

        let scene = crate::menu::scene(&mut frame, &runtime, &view, &preferences);
        let mut focus = Vec::new();
        crate::menu::button_order(scene, &runtime.options, &mut focus);
        let choices: Vec<_> = focus
            .into_iter()
            .filter_map(GraphicsApi::from_control)
            .collect();
        assert_eq!(
            choices,
            [GraphicsApi::Auto, GraphicsApi::Dx12, GraphicsApi::Vulkan]
        );
        assert!(preferences.activate(GraphicsApi::Metal.control()));
        assert!(!file.exists());
        assert!(preferences.activate(GraphicsApi::Auto.control()));
        assert_eq!(fs::read_to_string(&file).unwrap(), "auto\n");

        let before = runtime.snapshot();
        assert!(preferences.activate(GraphicsApi::Vulkan.control()));
        let scene = crate::menu::scene(&mut frame, &runtime, &view, &preferences);
        let captions: Vec<_> = scene
            .entities
            .iter()
            .filter_map(|e| e.ui.as_ref())
            .map(|ui| ui.caption.as_str())
            .collect();
        assert!(captions.contains(&"Graphics API: Active DX12"));
        assert!(captions.contains(&"Next launch: Vulkan"));
        assert_eq!(runtime.snapshot(), before);
        assert_eq!(
            GraphicsPreferences::load_from(Some(file.clone())).saved(),
            GraphicsApi::Vulkan
        );
        assert!(preferences.activate(GraphicsApi::Auto.control()));
        assert_eq!(
            GraphicsPreferences::load_from(Some(file)).saved(),
            GraphicsApi::Auto
        );
    }

    #[test]
    fn failed_write_keeps_the_saved_choice_and_is_reported_in_the_panel() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("blocked").join("graphics-api");
        fs::write(file.parent().unwrap(), b"not a directory").unwrap();
        let mut preferences = GraphicsPreferences::load_from(Some(file));
        preferences.active = Some(Backend::Metal);
        preferences.available = Backends::METAL;
        assert!(preferences.activate(GraphicsApi::Metal.control()));
        let panel = preferences.panel(GameLanguage::English).unwrap();
        assert_eq!(panel.next_launch, "Auto");
        assert!(panel.save_failed);
    }
}
