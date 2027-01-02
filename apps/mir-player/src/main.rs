use allocation_audit::{Scope as AllocationScope, Stage as AllocationStage};
use mir_engine::{
    Project,
    render::{Renderer, View},
    input::{Bindings, InputFrame, sources::MOUSE_BUTTONS},
    runtime::{Runtime, exposure_trace},
};
use std::{
    collections::{BTreeMap, VecDeque},
    ffi::OsString,
    io::Read,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use winit::{
    application::ApplicationHandler,
    event::{ElementState, WindowEvent},
    event_loop::{ActiveEventLoop, EventLoop},
    keyboard::{KeyCode, PhysicalKey},
    window::{Window, WindowId},
};

mod allocation_audit;
mod benchmark;
mod checkpoint;
mod controls;
#[cfg(windows)]
mod crash;
mod debugger;
#[cfg(feature = "live-inspect")]
mod live;
mod dev_reload;
mod gamepad;
mod graphics;
mod menu;
mod recording;
const SMOKE_PRESENT_TIMEOUT: Duration = Duration::from_secs(10);
// Keep the first pending UI actions in order when input outpaces simulation.
const MAX_UI_ACTIONS: usize = 16;

#[derive(Clone, Copy)]
enum X11Startup {
    AwaitingRedraw,
    DrainRedrawWake,
    InitializeRenderer,
}

fn is_x11(event_loop: &ActiveEventLoop) -> bool {
    #[cfg(target_os = "linux")]
    {
        use winit::platform::x11::ActiveEventLoopExtX11;
        event_loop.is_x11()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = event_loop;
        false
    }
}

struct Player {
    dev: Option<dev_reload::Session>,
    debugger: Option<debugger::Debugger>,
    #[cfg(feature = "audio")]
    audio: mir_engine::audio::GameAudio,
    game: mir_engine::package::GamePackage,
    project: Project,
    runtime: Runtime,
    renderer: Option<Renderer>,
    #[cfg(feature = "shader-hot-reload")]
    shader_watch: Option<mir_engine::render::shader_reload::ShaderWatch>,
    graphics_api: Option<graphics::GraphicsApi>,
    renderer_recovery_attempted: bool,
    failed_tile: Option<uuid::Uuid>,
    graphics_preferences: graphics::GraphicsPreferences,
    graphics_baseline: bool,
    redraw_dirty: bool,
    scheduled_redraw: bool,
    resize_pending: bool,
    material_warnings: BTreeMap<String, String>,
    frame: mir_engine::runtime::PresentationFrame,
    frame_scene: uuid::Uuid,
    spare_frames: Vec<(uuid::Uuid, mir_engine::runtime::PresentationFrame)>,
    window: Option<Arc<Window>>,
    window_size: winit::dpi::PhysicalSize<u32>,
    x11_startup: Option<X11Startup>,
    controls: controls::Controls,
    focus_buttons: Vec<uuid::Uuid>,
    replay: Vec<InputFrame>,
    recording: Option<recording::Recording>,
    replay_tick: usize,
    capture: VecDeque<(usize, PathBuf)>,
    cursor: Option<winit::dpi::PhysicalPosition<f64>>,
    pressed_button: Option<uuid::Uuid>,
    ui_actions: VecDeque<menu::UiAction>,
    menu_focus: Option<uuid::Uuid>,
    text_entry: menu::TextEntry,
    scoped_text_input: bool,
    composition_caption: String,
    shift: bool,
    gamepad_device: mir_engine::input::gamepad::Device,
    window_focused: bool,
    last: Instant,
    accumulator: f32,
    view: View,
    frames: u64,
    presentation_intervals: Vec<Duration>,
    /// A warm interval arrived after `presentation_intervals` filled, so the summary covers
    /// only the start of the run.
    presentation_truncated: bool,
    last_presentation: Instant,
    mailbox_interval: Option<Duration>,
    frame_limit: Option<u64>,
    /// Stop the frame-limited run once this many input-trace ticks have been replayed.
    replay_tick_limit: Option<usize>,
    failure: Option<String>,
    checkpoint: Option<checkpoint::Slot>,
    #[cfg(windows)]
    notice: Vec<u16>,
    #[cfg(not(windows))]
    notice: String,
    save_replay_tick: Option<usize>,
    verify_no_allocations: bool,
    #[cfg(feature = "allocation-audit")]
    playback_heap: Option<(usize, usize)>,
    #[cfg(feature = "allocation-audit")]
    wasm_baseline: Option<mir_engine::wasm_allocation_audit::Counts>,
    #[cfg(all(feature = "audio", feature = "allocation-audit"))]
    pcm_baseline: Option<u64>,
    #[cfg(all(feature = "allocation-audit", target_os = "macos"))]
    playback_native_heap: Option<(usize, usize)>,
}
/// Writes the binding name of `key` into `name`, reusing its buffer.
///
/// Bindings use the W3C `KeyboardEvent.code` names, which call winit's Super keys Meta.
fn key_name(key: KeyCode, name: &mut String) {
    use std::fmt::Write;
    name.clear();
    match key {
        KeyCode::SuperLeft => name.push_str("MetaLeft"),
        KeyCode::SuperRight => name.push_str("MetaRight"),
        _ => write!(name, "{key:?}").expect("String write"),
    }
}
struct GameKeys {
    held: BTreeMap<String, bool>,
    name: String,
}
impl GameKeys {
    fn new(bindings: &Bindings) -> Self {
        Self {
            held: bindings.0.iter().flat_map(|row| row.sources())
                .chain(MOUSE_BUTTONS)
                .map(|key| (key.to_owned(), false)).collect(),
            name: String::with_capacity(64),
        }
    }

    fn set(&mut self, key: KeyCode, pressed: bool) -> bool {
        key_name(key, &mut self.name);
        self.set_current(pressed)
    }

    /// Sets a source that is not a key, such as `Mouse:Right`.
    fn set_name(&mut self, source: &str, pressed: bool) -> bool {
        self.name.clear();
        self.name.push_str(source);
        self.set_current(pressed)
    }

    fn set_current(&mut self, pressed: bool) -> bool {
        self.held.get_mut(&self.name).is_some_and(|old| std::mem::replace(old, pressed) != pressed)
    }

    fn clear(&mut self) {
        for held in self.held.values_mut() { *held = false; }
    }

    fn mouse_buttons(&self) -> u8 {
        let mut mask = 0;
        for (index, source) in MOUSE_BUTTONS.into_iter().enumerate() {
            if self.held.get(source) == Some(&true) {
                mask |= 1 << index;
            }
        }
        mask
    }

    #[cfg(test)]
    fn input_pad(&self, bindings: &Bindings, pad: Option<&mir_engine::input::sources::PadState>) -> InputFrame {
        let mut devices = mir_engine::input::DeviceInput::default();
        devices.set_pad(0, pad.copied());
        devices.set_mouse_buttons(self.mouse_buttons());
        bindings.sample_frame(&devices, |key| self.held.get(key) == Some(&true))
    }
}

impl Player {
    fn prepare_menu_buttons(&mut self) {
        let view = self.play_view();
        let scene = menu::scene(
            &mut self.frame,
            &self.runtime,
            &view,
            &self.graphics_preferences,
        );
        menu::focus_order(scene, &self.runtime.options, &mut self.focus_buttons);
    }

    fn move_focus(&mut self, backwards: bool) {
        self.prepare_menu_buttons();
        self.set_ui_focus(menu::move_focus(&self.focus_buttons, self.menu_focus, backwards));
    }

    fn set_ui_focus(&mut self, focus: Option<uuid::Uuid>) {
        let field = focus.filter(|id| {
            self.runtime.active_scene().entities.iter().any(|entity| {
                entity.id == *id && entity.ui.as_ref().is_some_and(|ui| ui.kind == mir_engine::UiKind::TextField)
            })
        });
        self.menu_focus = focus;
        if self.text_entry.select(field) {
            // Changing fields ends the window's previous IME composition.
            if let Some(window) = &self.window
                && self.text_entry.allow_ime(false)
            {
                window.set_ime_allowed(false);
            }
            self.controls.clear();
            if let Some(id) = field && self.ui_actions.len() < MAX_UI_ACTIONS {
                self.ui_actions.push_back(menu::UiAction::Click(id));
            }
        }
        self.sync_ime();
    }

    fn commit_ui_text(&mut self, text: &str) {
        use mir_engine::input::TEXT_BYTES;
        let text = &text[..text.floor_char_boundary(TEXT_BYTES)];
        if text.is_empty() {
            return;
        }
        if let Some(menu::UiAction::Text(pending)) = self.ui_actions.back_mut() {
            let limit = text.floor_char_boundary(TEXT_BYTES - pending.len());
            pending.push_str(&text[..limit]);
        } else if self.ui_actions.len() < MAX_UI_ACTIONS {
            self.ui_actions.push_back(menu::UiAction::Text(text.into()));
        }
    }

    fn sync_ime(&mut self) {
        let allow = self.text_entry.field.is_some()
            && self.window_focused && self.replay.is_empty() && !self.runtime.options.opened;
        if let Some(window) = &self.window
            && self.text_entry.allow_ime(allow)
        {
            window.set_ime_allowed(allow);
        }
    }

    fn activate_focus(&mut self, select_first: bool) -> bool {
        self.prepare_menu_buttons();
        let buttons = &self.focus_buttons;
        let id = self
            .menu_focus
            .filter(|id| buttons.contains(id))
            .or_else(|| select_first.then(|| buttons.first().copied()).flatten());
        if let Some(id) = id
            && self.ui_actions.len() < MAX_UI_ACTIONS
        {
            self.set_ui_focus(Some(id));
            if self.text_entry.field != Some(id) {
                self.ui_actions.push_back(menu::UiAction::Click(id));
            }
            true
        } else {
            false
        }
    }

    fn toggle_settings(&mut self) {
        self.pressed_button = None;
        self.ui_actions.clear();
        self.controls.clear();
        self.controls.suppress_menu_pad();
        self.record_checkpoint(mir_engine::runtime::checkpoint::Action::ToggleSettings);
        self.runtime.toggle_settings();
        if self.runtime.options.opened {
            self.gamepad_device.stop_rumble();
        }
        self.set_ui_focus(self.default_menu_focus());
    }

    fn default_menu_focus(&self) -> Option<uuid::Uuid> {
        self.runtime.options.focus_order().next().or_else(|| {
            self.runtime
                .room_won()
                .then_some(mir_engine::runtime::ROOM_RESTART_CONTROL)
        })
    }

    fn menu_active(&self) -> bool {
        self.runtime.live_input_policy().capture_navigation
    }

    fn set_source(&mut self, source: &str, pressed: bool) {
        self.controls.mouse(&self.project.settings.bindings, self.menu_active(), source, pressed);
    }

    fn poll_gamepad(&mut self) {
        use gamepad::{ACCEPT, BACK, DOWN, LEFT, RIGHT, SELECT, START, UP};
        if !self.window_focused || !self.replay.is_empty() {
            return;
        }
        let bindings = &self.project.settings.bindings;
        let samples = self.gamepad_device.sample_slots(true, bindings);
        let (changed, taps) = self.gamepad_device.take_pad_updates();
        self.controls.reset_pad_slots(changed);
        let menu = self.menu_active();
        let paused = self.debugger.as_ref().is_some_and(|d| d.blocked());
        let pressed = self.controls.pads(bindings, menu || paused, samples);
        if paused {
            self.controls.suppress_menu_pad();
        } else if !menu {
            self.controls.add_pad_taps(taps);
        }
        if pressed == 0 {
            return;
        }
        self.redraw_dirty = true;
        if pressed & START != 0 || (self.runtime.options.opened && pressed & BACK != 0) {
            self.toggle_settings();
        } else if pressed & SELECT != 0
            && !self.menu_active()
            && !bindings.0.iter().any(|action| action.sources().any(|source| source == "Pad:Select"))
        {
            if self.menu_focus.is_some() {
                self.set_ui_focus(None);
            } else {
                self.move_focus(false);
            }
        } else if self.menu_active() || self.menu_focus.is_some() {
            if pressed & (DOWN | RIGHT) != 0 {
                self.move_focus(false);
                self.controls.suppress_menu_pad();
            } else if pressed & (UP | LEFT) != 0 {
                self.move_focus(true);
                self.controls.suppress_menu_pad();
            }
            if pressed & ACCEPT != 0 && self.activate_focus(true) {
                self.controls.suppress_menu_pad();
            }
        }
    }

    fn record_checkpoint(&mut self, action: mir_engine::runtime::checkpoint::Action) {
        if self.checkpoint.as_mut().is_some_and(|slot| slot.record(action)) {
            self.checkpoint_notice(self.runtime.options.language.text(
                "입력 재생 저장 한도에 도달함",
                "Replay checkpoint limit reached",
                "リプレイの保存上限に達しました",
            ));
        }
    }

    fn report_damaged_saves(&mut self) -> bool {
        if !self.checkpoint.as_mut().is_some_and(checkpoint::Slot::take_recovered) {
            return false;
        }
        self.checkpoint_notice(self.runtime.options.language.text(
            "손상된 저장 파일을 백업하고 슬롯을 비웠습니다",
            "Damaged saves backed up. Slot is empty.",
            "壊れたセーブをバックアップし、スロットを空にしました",
        ));
        true
    }

    fn checkpoint_notice(&mut self, message: &str) {
        let Some(window) = &self.window else { return };
        self.notice.clear();
        #[cfg(windows)]
        {
            use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
            self.notice.extend(self.project.name.encode_utf16());
            self.notice.extend(" | ".encode_utf16());
            self.notice.extend(message.encode_utf16().chain(Some(0)));
            if let Ok(handle) = window.window_handle()
                && let RawWindowHandle::Win32(native) = handle.as_raw()
            {
                // Called on the window thread with a borrowed HWND and NUL-terminated title.
                unsafe {
                    windows_sys::Win32::UI::WindowsAndMessaging::SetWindowTextW(
                        native.hwnd.get() as _,
                        self.notice.as_ptr(),
                    )
                };
            }
        }
        #[cfg(not(windows))]
        {
            self.notice.push_str(&self.project.name);
            self.notice.push_str(" | ");
            self.notice.push_str(message);
            window.set_title(&self.notice);
        }
    }

    fn save_checkpoint(&mut self) -> bool {
        let Some(slot) = &mut self.checkpoint else {
            return false;
        };
        let _allocations = AllocationScope::enter(AllocationStage::Save);
        if let Err(error) = slot.save(&self.runtime) {
            eprintln!("Save checkpoint: {error}");
            self.checkpoint_notice(self.runtime.options.language.text(
                "체크포인트 저장 실패",
                "Checkpoint save failed",
                "チェックポイントの保存に失敗",
            ));
            false
        } else {
            self.checkpoint_notice(self.runtime.options.language.text(
                "체크포인트 저장됨",
                "Checkpoint saved",
                "チェックポイントを保存しました",
            ));
            true
        }
    }

    fn load_checkpoint(&mut self) {
        let Some(slot) = &mut self.checkpoint else {
            return;
        };
        let _allocations = AllocationScope::enter(AllocationStage::Restore);
        if !slot.restore_published(&self.project, &mut self.runtime) {
            let mut restored = match slot.load(&self.project) {
                Ok(Some(runtime)) => runtime,
                Ok(None) => {
                    if self.report_damaged_saves() {
                        return;
                    }
                    self.checkpoint_notice(self.runtime.options.language.text(
                        "저장된 체크포인트 없음",
                        "No checkpoint saved",
                        "保存したチェックポイントはありません",
                    ));
                    return;
                }
                Err(error) => {
                    eprintln!("Load checkpoint: {error}");
                    self.checkpoint_notice(self.runtime.options.language.text(
                        "체크포인트 복원 실패",
                        "Checkpoint restore failed",
                        "チェックポイントの復元に失敗",
                    ));
                    return;
                }
            };
            if let Err(error) = restored.prepare_deployment() {
                eprintln!("Load checkpoint: {error}");
                self.checkpoint_notice(self.runtime.options.language.text(
                    "체크포인트 복원 실패",
                    "Checkpoint restore failed",
                    "チェックポイントの復元に失敗",
                ));
                return;
            }
            self.runtime = restored;
        }
        self.runtime
            .options
            .set_audio_available(cfg!(feature = "audio"));
        #[cfg(feature = "audio")]
        {
            let warnings = self
                .audio
                .enter_restored(self.runtime.active_scene(), |path| self.game.sound_bytes(path));
            self.runtime.diagnostics.extend(warnings);
        }
        self.prepare_scene_frame();
        self.last = Instant::now();
        self.controls.reset();
        self.ui_actions.clear();
        self.pressed_button = None;
        self.set_ui_focus(self.default_menu_focus());
        self.accumulator = 0.;
        self.checkpoint_notice(self.runtime.options.language.text(
            "체크포인트 복원됨",
            "Checkpoint restored",
            "チェックポイントを復元しました",
        ));
    }

    fn prepare_scene_frame(&mut self) {
        let _allocations = AllocationScope::enter(AllocationStage::Presentation);
        let next = self.runtime.active_scene().id;
        if self.frame_scene != next
            && let Some((id, frame)) = self.spare_frames.iter_mut().find(|(id, _)| *id == next)
        {
            std::mem::swap(&mut self.frame_scene, id);
            std::mem::swap(&mut self.frame, frame);
        }
        let view = self.play_view();
        self.frame.update(&self.runtime, &view);
    }
    fn play_view(&self) -> View {
        if self.view.mode == "2d" {
            self.runtime
                .play_camera()
                .unwrap_or_else(|| self.view.clone())
        } else {
            self.view.clone()
        }
    }
}
#[cfg(not(target_os = "macos"))]
fn window_icon(
    game: &mir_engine::package::GamePackage,
    preferred: u32,
) -> Result<Option<winit::window::Icon>, String> {
    let slots = &game.project.settings.game_icons;
    let pixels = if let Some((_, id)) = slots
        .range(preferred..)
        .next()
        .or_else(|| slots.last_key_value())
    {
        if !game.project.textures.contains_key(id) {
            return Err("The game icon texture is missing.".into());
        }
        let decoded = game.texture_rgba(*id)?;
        Some((decoded.width, decoded.height, decoded.rgba))
    } else {
        game.project
            .settings
            .icon
            .as_ref()
            .and_then(|icon| icon.rgba())
    };
    pixels
        .map(|(w, h, rgba)| winit::window::Icon::from_rgba(rgba, w, h).map_err(|e| e.to_string()))
        .transpose()
}
fn player_renderer(
    window: &Arc<Window>,
    choice: Option<graphics::GraphicsApi>,
    saved: graphics::GraphicsApi,
    exclude_adapter: Option<&str>,
) -> Result<Renderer, String> {
    graphics::initialize(choice, saved, |backends| {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends,
            ..Default::default()
        });
        let surface = instance
            .create_surface(window.clone())
            .map_err(|error| format!("Cannot create game rendering surface: {error}"))?;
        #[cfg(target_os = "macos")]
        if std::env::var_os("MIR_DISABLE_METAL4").is_none() {
            // The closure only records a preference. wgpu owns the layer and
            // checks the selected GPU when it configures the surface.
            unsafe {
                surface.as_hal::<wgpu::hal::api::Metal, _, _>(|surface| {
                    if let Some(surface) = surface {
                        surface.prefer_metal4_presentation();
                    }
                });
            }
        }
        let size = window.inner_size();
        #[cfg(feature = "render-profiling")]
        let profile = std::env::var_os("MIR_RENDER_PROFILE").is_some_and(|value| value == "1");
        if let Some(excluded) = exclude_adapter {
            let adapter = instance.enumerate_adapters(backends).into_iter()
                .filter(|adapter| adapter.get_info().name != excluded && adapter.is_surface_supported(&surface))
                .min_by_key(|adapter| adapter.get_info().device_type == wgpu::DeviceType::Cpu)
                .ok_or_else(|| format!("No other presentation adapter available after losing {excluded}"))?;
            #[cfg(feature = "render-profiling")]
            if profile {
                return pollster::block_on(Renderer::new_on_adapter_with_pass_profiling(adapter, surface, size.width, size.height));
            }
            return pollster::block_on(Renderer::new_on_adapter(adapter, surface, size.width, size.height));
        }
        #[cfg(feature = "render-profiling")]
        if profile {
            return pollster::block_on(Renderer::new_with_pass_profiling(&instance, surface, size.width, size.height));
        }
        pollster::block_on(Renderer::new(&instance, surface, size.width, size.height))
    })
}

fn refresh_interval(window: &Window) -> Duration {
    let mhz = window.current_monitor()
        .and_then(|monitor| monitor.refresh_rate_millihertz())
        .filter(|&rate| rate > 0)
        .unwrap_or(60_000);
    Duration::from_secs_f64(1000.0 / f64::from(mhz))
}

impl Player {
    fn initialize_renderer(
        &mut self,
        window: &Arc<Window>,
        api: Option<graphics::GraphicsApi>,
        exclude_adapter: Option<&str>,
    ) -> Result<Renderer, String> {
        let mut renderer = player_renderer(window, api, self.graphics_preferences.saved(), exclude_adapter)?;
        self.mailbox_interval = renderer.uses_mailbox().then(|| refresh_interval(window));
        self.graphics_preferences.renderer_started(renderer.adapter_backend);
        renderer.set_material_programs_enabled(!self.graphics_baseline);
        if let Some(t) = self.dev.as_mut().and_then(|d| d.timing.as_mut()) {
            t.mark("upload")
        }
        renderer.load_streamed_textures(&self.game)?;
        renderer.prepare_frame_reuse();
        println!("Renderer: {} ({:?}), baseline graphics={}",
            renderer.adapter_name, renderer.adapter_backend, self.graphics_baseline);
        self.prepare_scene_frame();
        renderer.prepare_deployment(&self.runtime, &self.view, self.graphics_baseline)?;
        #[cfg(feature = "shader-hot-reload")]
        if let Some(watch) = &self.shader_watch {
            watch.restore(&mut renderer).map_err(|error| error.to_string())?;
        }
        #[cfg(feature = "render-profiling")]
        if let Some(status) = renderer.poll_render_profile(|_| {}) {
            eprintln!("MIR render profiling enabled; GPU timestamps supported: {}", status.timestamps_supported);
        }
        #[cfg(feature = "allocation-audit")]
        if self.verify_no_allocations {
            renderer.allocation_probe.enable(allocation_audit::thread_sample);
        }
        if let Some(t) = self.dev.as_mut().and_then(|d| d.timing.as_mut()) {
            t.mark("first frame")
        }
        renderer.presented_frames = self.frames;
        Ok(renderer)
    }

    fn recover_renderer(&mut self, error: String) -> Result<(), String> {
        let Some(failed) = self.renderer.as_ref().filter(|gpu| gpu.is_device_lost()) else {
            return Err(error);
        };
        let backend = failed.adapter_backend;
        if self.renderer_recovery_attempted || self.verify_no_allocations {
            return Err(format!("{backend:?} render failed: {error}"));
        }
        // An explicit API stays pinned. Retry on a different adapter that can
        // present to this window. In automatic mode prefer the Windows DX12 path.
        let failed_adapter = failed.adapter_name.clone();
        let (api, excluded) = match self.graphics_api {
            Some(api) if api != graphics::GraphicsApi::Auto => (api, Some(failed_adapter.as_str())),
            _ if cfg!(windows) && backend == wgpu::Backend::Vulkan => (graphics::GraphicsApi::Dx12, None),
            _ => (graphics::GraphicsApi::Auto, None),
        };
        self.renderer_recovery_attempted = true;
        let window = self.window.clone().ok_or_else(|| error.clone())?;
        eprintln!("{failed_adapter} ({backend:?}) device lost: {error}. Rebuilding graphics ({api:?}).");
        drop(self.renderer.take());
        let gpu = self.initialize_renderer(&window, Some(api), excluded)
            .map_err(|cause| format!("{backend:?} device lost: {error}. Graphics recovery failed: {cause}"))?;
        self.renderer = Some(gpu);
        self.redraw_dirty = true;
        self.last = Instant::now();
        self.last_presentation = self.last;
        window.request_redraw();
        Ok(())
    }
    fn finish_window_loading(&mut self, event_loop: &ActiveEventLoop, window: &Arc<Window>) {
        self.window_size = window.inner_size();
        match self.initialize_renderer(window, self.graphics_api, None) {
            Ok(renderer) => {
                self.renderer = Some(renderer);
                self.window_focused = window.has_focus();
                self.sync_ime();
                self.report_damaged_saves();
                self.last = Instant::now();
                self.last_presentation = self.last;
                if self.verify_no_allocations {
                    #[cfg(feature = "allocation-audit")]
                    self.wasm_baseline
                        .get_or_insert_with(mir_engine::wasm_allocation_audit::Counts::snapshot);
                    allocation_audit::start();
                    #[cfg(all(feature = "audio", feature = "allocation-audit"))]
                    self.pcm_baseline.get_or_insert_with(|| self.audio.mixed_frames());
                }
            }
            Err(e) => {
                eprintln!("{e}");
                self.failure = Some(graphics::renderer_error(e));
                event_loop.exit();
            }
        }
    }
}

impl ApplicationHandler for Player {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        #[cfg(not(target_os = "macos"))]
        let scale = event_loop
            .primary_monitor()
            .or_else(|| event_loop.available_monitors().next())
            .map_or(1., |m| m.scale_factor());
        #[cfg(windows)]
        let preferred = (16. * scale).round() as u32;
        #[cfg(not(any(windows, target_os = "macos")))]
        let preferred = (48. * scale).round() as u32;
        #[cfg(target_os = "macos")]
        let icon = None; // LaunchServices selects the ICNS slot of the enclosing bundle.
        #[cfg(not(target_os = "macos"))]
        let icon = match window_icon(&self.game, preferred) {
            Ok(icon) => icon,
            Err(error) => {
                self.failure = Some(error);
                event_loop.exit();
                return;
            }
        };
        let attributes = Window::default_attributes()
            .with_title(self.project.game_title())
            .with_window_icon(icon)
            // Some Linux compositors cannot present GPU frames to a hidden window.
            .with_visible(!cfg!(windows) || !self.bounded() || self.verify_no_allocations)
            .with_min_inner_size(winit::dpi::LogicalSize::new(640, 400))
            .with_inner_size(winit::dpi::LogicalSize::new(1280, 720));
        #[cfg(windows)]
        let attributes = match window_icon(&self.game, (32. * scale).round() as u32) {
            Ok(icon) => winit::platform::windows::WindowAttributesExtWindows::with_taskbar_icon(
                attributes, icon,
            ),
            Err(error) => {
                self.failure = Some(error);
                event_loop.exit();
                return;
            }
        };
        #[cfg(target_os = "linux")]
        let attributes = {
            let id = format!("dev.mir.game.g{}", self.project.id.simple());
            let attributes = winit::platform::x11::WindowAttributesExtX11::with_name(
                attributes,
                id.clone(),
                id.clone(),
            );
            winit::platform::wayland::WindowAttributesExtWayland::with_name(
                attributes,
                id.clone(),
                id,
            )
        };
        let window = match event_loop.create_window(attributes) {
            Ok(window) => Arc::new(window),
            Err(error) => {
                self.failure = Some(format!("Cannot create game window: {error}"));
                event_loop.exit();
                return;
            }
        };
        window.set_ime_allowed(false);
        self.window = Some(Arc::clone(&window));
        if is_x11(event_loop) {
            // Wait for the visible window's initial expose and its poll wake
            // before loading GPU resources or running the first game tick.
            self.x11_startup = Some(X11Startup::AwaitingRedraw);
            self.last_presentation = Instant::now();
        } else {
            self.finish_window_loading(event_loop, &window);
        }
    }
    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        if !matches!(event, WindowEvent::RedrawRequested)
            || (cfg!(target_os = "macos") && !self.scheduled_redraw)
        {
            self.redraw_dirty = true;
        }
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Moved(_) if self.mailbox_interval.is_some() => {
                self.mailbox_interval = self.window.as_ref().map(|w| refresh_interval(w));
            }
            // Windows can queue several intermediate client sizes while creating or
            // dragging a window. Only the final drawable size needs a swapchain.
            WindowEvent::Resized(size) => {
                self.window_size = size;
                self.resize_pending = true;
                if self.window_focused && self.replay.is_empty() {
                    self.controls.pointer(self.cursor, size);
                }
            }
            WindowEvent::MouseInput { .. }
            | WindowEvent::MouseWheel { .. }
            | WindowEvent::Touch(_)
            | WindowEvent::Ime(_)
            | WindowEvent::KeyboardInput { .. }
                if !self.window_focused || !self.replay.is_empty() => {}
            // Track the cursor while unfocused so the click that refocuses the window hits
            // the UI under it; the game's pointer waits for focus.
            WindowEvent::CursorMoved { position, .. }
                if !self.window_focused || !self.replay.is_empty() =>
            {
                self.cursor = Some(position);
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let scale = self.window.as_ref().map_or(1., |w| w.scale_factor());
                self.controls.wheel(delta, scale);
            }
            WindowEvent::Touch(touch) => {
                if self.window.is_some() {
                    self.controls.touch(
                        touch.id,
                        touch.location,
                        touch.phase,
                        self.window_size,
                    );
                }
            }
            WindowEvent::Ime(winit::event::Ime::Commit(text)) => {
                if self.text_entry.commit() {
                    self.commit_ui_text(&text);
                }
            }
            WindowEvent::Ime(winit::event::Ime::Preedit(text, _)) => {
                self.text_entry.update_preedit(&text);
            }
            WindowEvent::Ime(winit::event::Ime::Disabled) => self.text_entry.preedit.clear(),
            WindowEvent::CursorMoved { position, .. } => {
                if self.window.is_some() {
                    self.controls.pointer(Some(position), self.window_size);
                }
                if let Some(old) = self.cursor.replace(position)
                    && let Some(w) = self
                        .pressed_button
                        .and_then(mir_engine::hud::DebugWindow::from_header)
                    && self.window.is_some()
                {
                    let scale = 10. / f64::from(self.window_size.height.max(1));
                    self.runtime.move_debug_window(
                        w,
                        [
                            ((position.x - old.x) * scale) as f32,
                            ((position.y - old.y) * scale) as f32,
                        ],
                    );
                }
            }
            WindowEvent::CursorLeft { .. } => {
                self.cursor = None;
                self.controls.pointer(None, Default::default());
                self.pressed_button = None;
            }
            WindowEvent::MouseInput { state, button, .. }
                if button != winit::event::MouseButton::Left =>
            {
                use winit::event::MouseButton;
                let source = match button {
                    MouseButton::Right => Some("Mouse:Right"),
                    MouseButton::Middle => Some("Mouse:Middle"),
                    MouseButton::Back => Some("Mouse:Back"),
                    MouseButton::Forward => Some("Mouse:Forward"),
                    _ => None,
                };
                if let Some(source) = source {
                    self.set_source(source, state == ElementState::Pressed);
                }
            }
            WindowEvent::MouseInput { state, .. } => {
                let hit = self.cursor.and_then(|point| {
                    let size = self.window.as_ref()?.inner_size();
                    let view = self.play_view();
                    let scene = menu::scene(
                        &mut self.frame,
                        &self.runtime,
                        &view,
                        &self.graphics_preferences,
                    );
                    menu::focus_order(scene, &self.runtime.options, &mut self.focus_buttons);
                    menu::pointer_target(
                        scene,
                        &view,
                        &self.focus_buttons,
                        [point.x as f32, point.y as f32],
                        [size.width as f32, size.height as f32],
                    )
                });
                // A press on a game button is a click; anywhere else it is the left mouse
                // button source.
                self.set_source(
                    "Mouse:Left",
                    state == ElementState::Pressed && hit.is_none(),
                );
                if state == ElementState::Pressed {
                    self.set_ui_focus(hit.filter(|id| self.focus_buttons.contains(id)));
                    self.pressed_button = hit;
                    if let Some(w) = hit.and_then(mir_engine::hud::DebugWindow::from_header) {
                        self.runtime.move_debug_window(w, [0.; 2]);
                    }
                } else if let Some(id) = self.pressed_button.take()
                    && mir_engine::hud::DebugWindow::from_header(id).is_none()
                    && self.text_entry.field != Some(id)
                    && Some(id) == hit
                    && self.ui_actions.len() < MAX_UI_ACTIONS
                {
                    self.ui_actions.push_back(menu::UiAction::Click(id));
                }
            }
            WindowEvent::Focused(focused) => {
                self.window_focused = focused;
                self.sync_ime();
                if !focused {
                    self.pressed_button = None;
                    self.ui_actions.clear();
                    self.controls.reset();
                    self.gamepad_device.sample_slots(false, &self.project.settings.bindings);
                    self.shift = false;
                    self.accumulator = 0.;
                } else if self.replay.is_empty() && self.window.is_some() {
                    self.controls.pointer(self.cursor, self.window_size);
                }
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.shift = modifiers.state().shift_key();
            }
            WindowEvent::KeyboardInput { event, is_synthetic, .. } => {
                // winit sends ordinary typed characters here; IME compositions
                // arrive separately as Commit. Never record pre-edit or focus synthesis.
                if event.state == ElementState::Pressed && !is_synthetic
                    && (self.text_entry.field.is_some() || !self.scoped_text_input)
                    && self.text_entry.preedit.is_empty()
                    && let Some(text) = event.text.as_deref()
                    && !text.chars().any(char::is_control)
                {
                    if self.text_entry.field.is_some() {
                        self.commit_ui_text(text);
                    } else {
                        self.controls.text(text);
                    }
                }
                if let PhysicalKey::Code(key) = event.physical_key {
                    if event.state == ElementState::Released {
                        self.controls.key(&self.project.settings.bindings, self.menu_active(), key, false);
                    } else if key == KeyCode::F3 {
                        if !event.repeat {
                            self.record_checkpoint(
                                mir_engine::runtime::checkpoint::Action::ToggleDebug,
                            );
                            self.runtime.toggle_debug();
                        }
                    } else if key == KeyCode::F6 && self.checkpoint.is_some() {
                        if !event.repeat {
                            self.save_checkpoint();
                        }
                    } else if key == KeyCode::F9 && self.checkpoint.is_some() {
                        if !event.repeat {
                            self.load_checkpoint();
                        }
                    } else if key == KeyCode::Escape {
                        if !event.repeat {
                            if self.text_entry.field.is_some() {
                                self.set_ui_focus(None);
                            } else {
                                self.toggle_settings();
                            }
                        }
                    } else if key == KeyCode::Tab {
                        if !event.repeat {
                            self.move_focus(self.shift);
                        }
                    } else if (self.menu_active() || (self.menu_focus.is_some() && self.text_entry.field.is_none()))
                        && matches!(
                            key,
                            KeyCode::ArrowUp
                                | KeyCode::ArrowLeft
                                | KeyCode::ArrowDown
                                | KeyCode::ArrowRight
                        )
                    {
                        if !event.repeat {
                            self.move_focus(matches!(key, KeyCode::ArrowUp | KeyCode::ArrowLeft));
                        }
                    } else if key == KeyCode::Enter
                        && (self.menu_active() || self.menu_focus.is_some())
                    {
                        if !event.repeat {
                            self.activate_focus(self.menu_active());
                        }
                    } else if self.text_entry.field.is_none()
                        || (self.text_entry.preedit.is_empty() && matches!(key, KeyCode::Backspace | KeyCode::Delete))
                    {
                        self.controls.key(&self.project.settings.bindings, self.menu_active(), key, true);
                    }
                }
            }
            WindowEvent::RedrawRequested if self.x11_startup.is_some() => {
                if matches!(self.x11_startup, Some(X11Startup::AwaitingRedraw)) {
                    self.x11_startup = Some(X11Startup::DrainRedrawWake);
                }
            }
            WindowEvent::RedrawRequested if self.bounded() && self.run_complete() => {}
            WindowEvent::RedrawRequested => {
                if std::mem::take(&mut self.resize_pending)
                    && let Some(renderer) = &mut self.renderer
                {
                    let _allocations = AllocationScope::enter(AllocationStage::Render);
                    let size = self.window_size;
                    if size.width > 0 && size.height > 0 {
                        self.runtime.record_presentation(0., 0, size.width as f32 / size.height as f32);
                        renderer.resize_deployment(size.width, size.height, &self.runtime, &self.view);
                    }
                }
                let now = Instant::now();
                self.accumulator += (now - self.last).as_secs_f32().min(0.1);
                self.last = now;
                if let Some(debugger) = &mut self.debugger {
                    debugger.poll(&self.runtime, self.dev.as_ref().map_or(0, |s| s.active));
                }
                self.poll_gamepad();
                for _ in 0..5 {
                    if self.debugger.as_ref().is_some_and(|d| d.blocked()) {
                        self.accumulator = 0.;
                        break;
                    }
                    if self.accumulator < 1. / 60. {
                        break;
                    }
                    if self.replay_ticks_done() {
                        self.accumulator = 0.;
                        break;
                    }
                    self.redraw_dirty = true;
                    let policy = self.runtime.live_input_policy();
                    let input = if self.replay.is_empty() {
                        let mut input = self.controls.tick(&self.project.settings.bindings, policy.capture_navigation);
                        if let Some(action) = self.ui_actions.pop_front() {
                            action.apply(&mut input);
                        }
                        input
                    } else {
                        let input = self.replay[self.replay_tick % self.replay.len()];
                        self.replay_tick += 1;
                        input
                    };
                    // Recordings keep only the device samples this project's ticks read.
                    let recorded = self.runtime.observed_frame(&input);
                    let generation = self.runtime.scene_generation;
                    let size = self.runtime.options.resolution;
                    let options_open = self.runtime.options.opened;
                    let won = self.runtime.room_won();
                    let started = self.debugger.as_ref().map(|_| Instant::now());
                    let paused = self.replay.is_empty() && !policy.advance_simulation;
                    if paused {
                        if let Some(button) = input.clicked_button
                            && !self.graphics_preferences.activate(button)
                        {
                            self.record_checkpoint(
                                mir_engine::runtime::checkpoint::Action::PausedControl(button),
                            );
                            self.runtime.activate_paused_control(button);
                        }
                    } else {
                        if let Some(recording) = &mut self.recording
                            && let Err(error) = recording.push(recorded)
                        {
                            self.failure = Some(error.into());
                            event_loop.exit();
                            return;
                        }
                        if self.checkpoint.is_some() {
                            self.record_checkpoint(mir_engine::runtime::checkpoint::Action::Frame(recorded));
                        }
                        let scene = self.runtime.active_scene().id;
                        let allocations = AllocationScope::enter(AllocationStage::Tick);
                        self.runtime.step_frame(1. / 60., &input);
                        allocations.classify(if generation == self.runtime.scene_generation {
                            AllocationStage::Tick
                        } else if scene == self.runtime.active_scene().id {
                            AllocationStage::Restart
                        } else {
                            AllocationStage::Transition
                        });
                    }
                    // Local presentation output: never drive hardware from playback,
                    // debugger steps, allocation audits or an unfocused window.
                    if !paused {
                        let requests = self.runtime.take_rumble_requests();
                        if self.window_focused && self.replay.is_empty()
                            && self.debugger.is_none() && !self.bounded()
                            && !self.verify_no_allocations && !self.runtime.options.opened
                        {
                            for (slot, request) in requests.into_iter().enumerate() {
                                if let Some(request) = request {
                                    self.gamepad_device.request_rumble(slot, request);
                                }
                            }
                        }
                    }
                    if options_open != self.runtime.options.opened || won != self.runtime.room_won()
                    {
                        self.set_ui_focus(self.default_menu_focus());
                        self.controls.clear();
                        self.controls.suppress_menu_pad();
                    }
                    if let (Some(debugger), Some(started)) = (&mut self.debugger, started) {
                        debugger.advanced(started.elapsed(), &self.runtime);
                    }
                    if generation != self.runtime.scene_generation {
                        self.gamepad_device.stop_rumble();
                        self.ui_actions.clear();
                        self.set_ui_focus(None);
                        self.prepare_scene_frame();
                        #[cfg(feature = "audio")]
                        {
                            let _allocations = AllocationScope::enter(AllocationStage::Audio);
                            let warnings = self.audio.enter(self.runtime.active_scene(), |path| self.game.sound_bytes(path));
                            self.runtime.diagnostics.extend(warnings);
                        }
                    }
                    if size != self.runtime.options.resolution
                        && let Some([w, h]) = self.runtime.options.resolution
                        && let Some(window) = &self.window
                    {
                        let _ = window.request_inner_size(winit::dpi::PhysicalSize::new(w, h));
                    }
                    #[cfg(feature = "audio")]
                    if !paused {
                        let _allocations = AllocationScope::enter(AllocationStage::Audio);
                        let submitted = self.audio.update_mix(&self.runtime);
                        allocation_audit::audio_cues(submitted);
                    }
                    if self.save_replay_tick == Some(self.replay_tick) {
                        self.save_replay_tick = None;
                        if !self.save_checkpoint() {
                            self.failure =
                                Some("Unable to save the requested replay checkpoint".into());
                            event_loop.exit();
                            return;
                        }
                    }
                    self.accumulator -= 1. / 60.;
                    if self
                        .capture
                        .front()
                        .is_some_and(|(tick, _)| *tick == self.replay_tick)
                        && let Some(renderer) = &mut self.renderer
                    {
                        renderer.capture_path = self.capture.pop_front().map(|(_, path)| path);
                        break;
                    }
                }
                self.accumulator = self.accumulator.min(1. / 60.);
                let retain_frame = self.can_retain_metal_frame();
                let retain_matching_pixels = retain_frame
                    && self.scheduled_redraw
                    && self.debugger.is_none()
                    && !self.runtime.options.any_debug()
                    && (!self.bounded() || self.last_presentation.elapsed() < SMOKE_PRESENT_TIMEOUT / 2);
                let presentation = AllocationScope::enter(AllocationStage::Presentation);
                let view = self.play_view();
                let scene = menu::scene(
                    &mut self.frame,
                    &self.runtime,
                    &view,
                    &self.graphics_preferences,
                );
                let authored_graphics = scene.graphics;
                if self.graphics_baseline {
                    scene.graphics = Default::default();
                }
                let focused = self.menu_focus.and_then(|id| {
                    scene
                        .entities
                        .iter_mut()
                        .enumerate()
                        .find_map(|(index, entity)| {
                            if entity.id != id
                                || !entity
                                    .ui
                                    .as_ref()
                                    .is_some_and(|ui| ui.kind.focusable())
                            {
                                return None;
                            }
                            let visual = entity.visual.as_mut().filter(|visual| visual.color[3] > 0.)?;
                            Some((
                                index,
                                std::mem::replace(&mut visual.color, mir_engine::runtime::FOCUSED_BUTTON_COLOR),
                            ))
                        })
                });
                let composition = self.text_entry.field
                    .filter(|_| !self.text_entry.preedit.is_empty())
                    .and_then(|id| scene.entities.iter_mut().position(|entity| entity.id == id))
                    .filter(|&index| scene.entities[index].visual.is_some());
                if let Some(index) = composition
                    && let Some(ui) = scene.entities[index].ui.as_mut()
                {
                    self.composition_caption.clear();
                    self.composition_caption.push_str(&ui.caption);
                    self.composition_caption.push_str(&self.text_entry.preedit);
                    std::mem::swap(&mut self.composition_caption, &mut ui.caption);
                }
                drop(presentation);
                #[cfg(feature = "shader-hot-reload")]
                if let (Some(watch), Some(renderer)) = (&mut self.shader_watch, &mut self.renderer) {
                    self.redraw_dirty |= watch.poll(renderer, log_shader_reload);
                }
                let rendering = AllocationScope::enter(AllocationStage::Render);
                let unchanged =
                    !self.redraw_dirty && self.debugger.is_none() && !self.runtime.options.any_debug();
                let result = self
                    .renderer
                    .as_mut()
                    .map_or(Ok(()), |renderer| {
                        if retain_frame && unchanged && !renderer.is_device_lost()
                            && renderer.can_reuse_frame(scene)
                        {
                            // Core Animation keeps the last presented image visible.
                            return Ok(());
                        }
                        let result = renderer.try_present_game(scene, &view, unchanged, retain_matching_pixels);
                        #[cfg(feature = "render-profiling")]
                        renderer.poll_render_profile(|_| {});
                        result
                    });
                self.redraw_dirty = false;
                drop(rendering);
                scene.graphics = authored_graphics;
                if let Some(index) = composition
                    && let Some(ui) = scene.entities[index].ui.as_mut()
                {
                    std::mem::swap(&mut self.composition_caption, &mut ui.caption);
                }
                if let Some((index, original)) = focused {
                    scene.entities[index].visual.as_mut().unwrap().color = original;
                } else if self.text_entry.field.is_some() {
                    self.set_ui_focus(None);
                }
                if let Err(mir_engine::render::FrameError::Tile(id, message)) = &result {
                    if self.failed_tile != Some(*id) {
                        eprintln!("Tile {id}: {message}");
                        self.failed_tile = Some(*id);
                    }
                    return;
                }
                self.failed_tile = None;
                if let Err(mir_engine::render::FrameError::Renderer(error)) = result {
                    if let Err(error) = self.recover_renderer(error) {
                        eprintln!("Render failed: {error}");
                        self.failure = Some(error);
                        event_loop.exit();
                    }
                    return;
                }
                if let Some(renderer) = &self.renderer {
                    for (program, diagnostic) in renderer.material_fallbacks() {
                        if self
                            .material_warnings
                            .get(program)
                            .is_none_or(|seen| seen != diagnostic)
                        {
                            self.material_warnings.insert(program.into(), diagnostic.into());
                            eprintln!("Material fallback ({program}): {diagnostic}");
                        }
                    }
                }
                let frames = self.renderer.as_ref().map_or(0, |r| r.presented_frames);
                if frames > self.frames {
                    let now = Instant::now();
                    let interval = now - self.last_presentation;
                    // Pushes stay within the capacity reserved at startup, so a tick-bounded
                    // run that presents more often than expected keeps its first intervals
                    // instead of reallocating.
                    let warm = self.bounded() && self.frames >= 30;
                    let intervals = &mut self.presentation_intervals;
                    if warm && intervals.len() < intervals.capacity() {
                        intervals.push(interval);
                    } else if warm {
                        self.presentation_truncated = true;
                    }
                    if self.window.is_some() {
                        let size = self.window_size;
                        self.runtime.record_presentation(
                            interval.as_secs_f64() * 1000.,
                            (frames - self.frames) as u32,
                            size.width as f32 / size.height.max(1) as f32,
                        );
                    }
                    self.frames = frames;
                    self.last_presentation = now;
                    if self.dev.is_some() { self.report_dev_presentation(); }
                }
                if self.bounded() {
                    if self.run_complete() {
                        println!("Rendered {} frames", self.frames);
                        if self.verify_no_allocations && let Some(renderer) = &self.renderer {
                            println!("MIR allocation audit repeated_frames={}", renderer.repeated_frames());
                            println!("MIR allocation audit retained_solid_frames={}", renderer.retained_solid_frames());
                            println!("MIR allocation audit metal4_uncertain_coverage_frames={}", renderer.metal4_uncertain_coverage_frames());
                        }
                        if self.replay_tick > 0 {
                            println!("Replayed {} simulation ticks", self.replay_tick);
                        }
                        if let Some(metrics) = self
                            .renderer
                            .as_ref()
                            .and_then(Renderer::tile_stream_metrics)
                        {
                            println!(
                                "Tile residency: {} pixels active, {} pixels peak, {} superseded prefetches",
                                metrics.gpu_pixels,
                                metrics.peak_gpu_pixels,
                                metrics.cancelled_prefetches
                            );
                        }
                        if let Some((reads, bytes)) = self.game.archived_texture_reads() {
                            println!("Tile archive: {reads} reads, {bytes} bytes");
                        }
                        let intervals = &mut self.presentation_intervals;
                        if !intervals.is_empty() {
                            intervals.sort_unstable();
                            let ms = |p: usize| {
                                intervals[(intervals.len() * p).div_ceil(100) - 1].as_secs_f64()
                                    * 1000.
                            };
                            let fps = intervals.len() as f64
                                / intervals.iter().sum::<Duration>().as_secs_f64();
                            println!(
                                "Presentation intervals after 30 warm-up frames: n={}, mean_fps={fps:.2}, p50_ms={:.3}, p95_ms={:.3}, p99_ms={:.3}{}",
                                intervals.len(),
                                ms(50),
                                ms(95),
                                ms(99),
                                if self.presentation_truncated { " (truncated)" } else { "" }
                            );
                        }
                        event_loop.exit();
                    }
                }
            }
            _ => {}
        }
    }
    #[cfg(any(target_os = "macos", feature = "allocation-audit"))]
    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        // AppKit Quit delivers LoopExiting but can terminate the process
        // without returning from run_app. Keep ordinary window closes on the
        // post-loop path, where the event loop result is available.
        #[cfg(target_os = "macos")]
        if !_event_loop.exiting()
            && !std::thread::panicking()
            && self.failure.is_none()
            && self.capture.is_empty()
            && self.save_replay_tick.is_none()
            && let Some(recording) = self.recording.take()
            && let Err(error) = recording.finish()
        {
            eprintln!("{error}");
            self.failure = Some(error);
        }
        #[cfg(feature = "allocation-audit")]
        if self.verify_no_allocations
            && let Some(renderer) = &self.renderer
        {
            let _render = AllocationScope::enter(AllocationStage::Render);
            renderer.wait_for_gpu();
            self.playback_heap = Some(allocation_audit::totals());
            #[cfg(target_os = "macos")]
            if let Some((calls, bytes)) = wgpu::hal::resource_audit::metal_heap::totals() {
                self.playback_native_heap = Some((calls, bytes));
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        use winit::event_loop::ControlFlow;
        if let Some(startup) = self.x11_startup {
            match startup {
                X11Startup::AwaitingRedraw => {
                    let deadline = self.last_presentation + SMOKE_PRESENT_TIMEOUT;
                    if Instant::now() >= deadline {
                        self.failure = Some("X11 window did not become ready for drawing".into());
                        event_loop.exit();
                    } else {
                        event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
                    }
                    return;
                }
                X11Startup::DrainRedrawWake => {
                    self.x11_startup = Some(X11Startup::InitializeRenderer);
                    event_loop.set_control_flow(ControlFlow::Poll);
                    return;
                }
                X11Startup::InitializeRenderer => {
                    self.x11_startup = None;
                    let window = Arc::clone(self.window.as_ref().expect("X11 window is open"));
                    self.finish_window_loading(event_loop, &window);
                    if self.renderer.is_none() {
                        return;
                    }
                }
            }
        }
        if self.renderer.is_some()
            && let Some(update) = self.dev.as_mut().and_then(dev_reload::Session::next)
        {
            match update {
                dev_reload::Update::Ended => {
                    event_loop.exit();
                    return;
                }
                dev_reload::Update::Package(generation, path) => {
                    self.apply_dev_reload(generation, path)
                }
            }
        }
        let direct_redraw = is_x11(event_loop) || cfg!(target_os = "macos") || (cfg!(windows) && self.bounded());
        if self.bounded() {
            let deadline = self.last_presentation + SMOKE_PRESENT_TIMEOUT;
            if !self.run_complete() && Instant::now() >= deadline {
                self.failure = Some(match self.frame_limit {
                    Some(limit) => format!(
                        "No GPU frame presented for {} seconds ({}/{limit} rendered)",
                        SMOKE_PRESENT_TIMEOUT.as_secs(),
                        self.frames,
                    ),
                    None => format!(
                        "No GPU frame presented for {} seconds ({} rendered)",
                        SMOKE_PRESENT_TIMEOUT.as_secs(),
                        self.frames,
                    ),
                });
                event_loop.exit();
                return;
            }
            event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
        }
        if let Some(window) = &self.window {
            // Mailbox can accept frames faster than the monitor can display them.
            // Pace scheduled redraws without blocking input or GPU completion.
            if let Some(interval) = self.mailbox_interval {
                let next = self.last + interval;
                if Instant::now() < next {
                    event_loop.set_control_flow(ControlFlow::WaitUntil(next));
                    return;
                }
                event_loop.set_control_flow(ControlFlow::Wait);
            }
            // X11 and AppKit rebuild their redraw queues on each iteration.
            // Bounded Windows runs also need direct redraws for hidden surfaces.
            if direct_redraw {
                let id = window.id();
                event_loop.set_control_flow(ControlFlow::Poll);
                let previous_frames = self.frames;
                self.scheduled_redraw = true;
                self.window_event(event_loop, id, WindowEvent::RedrawRequested);
                self.scheduled_redraw = false;
                if self.can_retain_metal_frame() && previous_frames == self.frames {
                    let until_tick = Duration::from_secs_f32((1. / 60. - self.accumulator).max(0.));
                    event_loop.set_control_flow(ControlFlow::WaitUntil(self.last + until_tick));
                }
            } else {
                window.request_redraw();
            }
        }
    }
}
impl Player {
    fn can_retain_metal_frame(&self) -> bool {
        cfg!(target_os = "macos")
            && self.frame_limit.is_none()
            && self.renderer.as_ref().is_some_and(|gpu| gpu.adapter_backend == wgpu::Backend::Metal)
    }

    fn replay_ticks_done(&self) -> bool {
        self.replay_tick_limit.is_some_and(|limit| self.replay_tick >= limit)
    }

    /// A bounded run exits by itself, after a frame count, a replay tick count, or both.
    fn bounded(&self) -> bool {
        self.frame_limit.is_some() || self.replay_tick_limit.is_some()
    }

    fn run_complete(&self) -> bool {
        run_complete(self.frames, self.frame_limit, self.replay_tick, self.replay_tick_limit)
    }
}

/// A bounded run ends once it has presented its frame limit or replayed its tick limit,
/// whichever comes first.
fn run_complete(
    frames: u64,
    frame_limit: Option<u64>,
    replay_tick: usize,
    replay_tick_limit: Option<usize>,
) -> bool {
    frame_limit.is_some_and(|limit| frames >= limit)
        || replay_tick_limit.is_some_and(|limit| replay_tick >= limit)
}

/// Presentation intervals reserved for a bounded run, counted after 30 warm-up frames. A
/// tick limit alone allows four presentations per 60 Hz tick (240 Hz), up to 2^20 intervals.
fn presentation_capacity(frame_limit: Option<u64>, replay_tick_limit: Option<usize>) -> usize {
    match (frame_limit, replay_tick_limit) {
        (Some(limit), _) => limit.saturating_sub(30) as usize,
        (None, Some(ticks)) => ticks.saturating_mul(4).min(1 << 20),
        (None, None) => 0,
    }
}

#[derive(Default)]
struct Options {
    dev_session: Option<PathBuf>,
    help: bool,
    benchmark_fx: bool,
    benchmark_budget_ms: Option<f64>,
    benchmark_adaptive_first: bool,
    project: Option<PathBuf>,
    #[cfg(feature = "shader-hot-reload")]
    watch_wgsl: Option<PathBuf>,
    frame_limit: Option<u64>,
    smoke: bool,
    perspective: bool,
    capabilities: bool,
    probe_graphics: bool,
    graphics_api: Option<graphics::GraphicsApi>,
    graphics_baseline: bool,
    profile_inputs: Option<PathBuf>,
    record_inputs: Option<PathBuf>,
    exposure_ticks: Option<usize>,
    exposure_scene: Option<uuid::Uuid>,
    capture: VecDeque<(usize, PathBuf)>,
    checkpoint_dir: Option<PathBuf>,
    import_checkpoint: Option<PathBuf>,
    save_slot: Option<String>,
    save_replay_tick: Option<usize>,
    replay_tick_limit: Option<usize>,
    verify_no_allocations: bool,
}
impl Options {
    fn is_interactive(&self) -> bool {
        !self.help
            && self.import_checkpoint.is_none()
            && !self.capabilities
            && !self.probe_graphics
            && !self.smoke
            && !self.benchmark_fx
            && self.benchmark_budget_ms.is_none()
            && self.exposure_ticks.is_none()
            && self.frame_limit.is_none()
            && self.replay_tick_limit.is_none()
            && !self.verify_no_allocations
    }

    fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Self, String> {
        let mut options = Self::default();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            match arg.to_str() {
                Some("--help" | "-h") => options.help = true,
                Some("--dev-session") => {
                    if options.dev_session.is_some() { return Err("Duplicate --dev-session".into()); }
                    options.dev_session = Some(args.next().ok_or("--dev-session requires a directory")?.into());
                }
                Some("--watch-wgsl") => {
                    #[cfg(feature = "shader-hot-reload")]
                    {
                        options.watch_wgsl = Some(PathBuf::from(
                            args.next().ok_or("--watch-wgsl requires a shader directory")?,
                        ));
                    }
                    #[cfg(not(feature = "shader-hot-reload"))]
                    return Err("--watch-wgsl requires a development player built with shader-hot-reload".into());
                }
                Some("--graphics-api") => {
                    let value = args
                        .next()
                        .and_then(|value| value.into_string().ok())
                        .ok_or("--graphics-api requires auto, dx12, vulkan, or metal")?;
                    options.graphics_api = Some(graphics::GraphicsApi::parse(&value)?);
                }
                Some("--capture-tick") => {
                    let tick = args
                        .next()
                        .and_then(|v| v.to_str()?.parse::<usize>().ok())
                        .filter(|v| *v > 0)
                        .ok_or("Expected positive capture tick")?;
                    if options
                        .capture
                        .back()
                        .is_some_and(|(last, _)| tick <= *last)
                    {
                        return Err("Capture ticks must be in ascending order".into());
                    }
                    options
                        .capture
                        .push_back((tick, args.next().ok_or("Expected capture PNG path")?.into()));
                }
                Some("--record-inputs") => {
                    if options.record_inputs.is_some() {
                        return Err("--record-inputs can only be supplied once".into());
                    }
                    let path = args
                        .next()
                        .filter(|p| !p.is_empty() && !p.to_string_lossy().starts_with('-'))
                        .ok_or("--record-inputs requires a new file path")?;
                    options.record_inputs = Some(recording::destination(path.into())?);
                }
                Some("--profile-inputs") => {
                    options.profile_inputs = Some(
                        args.next()
                            .ok_or("--profile-inputs requires an input trace")?
                            .into(),
                    )
                }
                Some("--trace-exposures") => {
                    options.exposure_ticks = Some(exposure_trace::parse_tick_count(
                        args.next()
                            .and_then(|value| value.into_string().ok())
                            .as_deref()
                            .ok_or("--trace-exposures requires a tick count")?,
                    )?);
                }
                Some("--import-checkpoint") => {
                    if options.import_checkpoint.is_some() {
                        return Err("--import-checkpoint can only be supplied once".into());
                    }
                    options.import_checkpoint = Some(args.next()
                        .filter(|path| !path.is_empty() && !path.to_string_lossy().starts_with('-'))
                        .ok_or("--import-checkpoint requires a detached file")?.into());
                }
                Some("--checkpoint-dir") => {
                    options.checkpoint_dir = Some(
                        args.next()
                            .filter(|path| !path.is_empty() && !path.to_string_lossy().starts_with('-'))
                            .ok_or("--checkpoint-dir requires a save directory")?
                            .into(),
                    );
                }
                Some("--save-slot") => {
                    options.save_slot = Some(args.next().and_then(|name| name.into_string().ok())
                        .filter(|name| !name.is_empty() && name.len() <= 32 && name.bytes().all(|byte| {
                            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
                        }))
                        .ok_or("--save-slot needs 1 to 32 lowercase ASCII letters, digits, hyphens or underscores")?);
                }
                Some("--save-at-replay-tick") => {
                    options.save_replay_tick = Some(
                        args.next()
                            .and_then(|tick| tick.to_str()?.parse::<usize>().ok())
                            .filter(|tick| *tick > 0)
                            .ok_or("Expected a positive replay tick to save")?,
                    );
                }
                Some("--replay-ticks") => {
                    options.replay_tick_limit = Some(
                        args.next()
                            .and_then(|ticks| ticks.to_str()?.parse::<usize>().ok())
                            .filter(|ticks| *ticks > 0)
                            .ok_or("--replay-ticks requires a positive tick count")?,
                    );
                }
                Some("--trace-scene") => {
                    options.exposure_scene = Some(
                        args.next()
                            .and_then(|value| value.into_string().ok())
                            .and_then(|value| uuid::Uuid::parse_str(&value).ok())
                            .ok_or("--trace-scene requires a scene UUID")?,
                    );
                }
                Some("--benchmark-fx") => options.benchmark_fx = true,
                Some("--benchmark-adaptive-first") => options.benchmark_adaptive_first = true,
                Some("--benchmark-budget-ms") => {
                    let limit = args
                        .next()
                        .and_then(|value| value.to_str()?.parse::<f64>().ok())
                        .ok_or("Expected a render budget in milliseconds")?;
                    mir_engine::render::quality::GiBudget::new(limit)?;
                    options.benchmark_budget_ms = Some(limit);
                }
                Some("--smoke") => options.smoke = true,
                Some("--3d") => options.perspective = true,
                Some("--capabilities") => options.capabilities = true,
                Some("--probe-graphics") => options.probe_graphics = true,
                Some("--graphics-baseline") => options.graphics_baseline = true,
                Some("--verify-no-allocations") => {
                    if !cfg!(feature = "allocation-audit") {
                        return Err("Player template was built without allocation-audit".into());
                    }
                    options.verify_no_allocations = true;
                }
                Some("--frames" | "--smoke-frames") => {
                    let count = args
                        .next()
                        .ok_or("--frames requires a positive frame count")?;
                    let frames: u64 = count
                        .to_str()
                        .and_then(|value| value.parse().ok())
                        .ok_or("Invalid frame count")?;
                    if !(1..=10_000).contains(&frames) {
                        return Err("Frame count must be between 1 and 10000".into());
                    }
                    options.frame_limit = Some(frames);
                }
                Some(flag) if flag.starts_with("--") => {
                    return Err(format!("Unknown option: {flag}"));
                }
                _ if options.project.is_none() => options.project = Some(arg.into()),
                _ => return Err("Only one game.json path may be supplied".into()),
            }
        }
        if options.import_checkpoint.is_some()
            && (options.project.is_none()
                || (options.checkpoint_dir.is_none() && options.save_slot.is_none())
                || options.help || options.capabilities || options.probe_graphics
                || options.smoke || options.perspective || options.frame_limit.is_some()
                || options.graphics_api.is_some() || options.graphics_baseline
                || options.profile_inputs.is_some() || options.record_inputs.is_some()
                || options.exposure_ticks.is_some() || options.exposure_scene.is_some()
                || !options.capture.is_empty() || options.benchmark_fx
                || options.benchmark_budget_ms.is_some() || options.benchmark_adaptive_first
                || options.save_replay_tick.is_some() || options.replay_tick_limit.is_some()
                || options.verify_no_allocations)
        {
            return Err("--import-checkpoint requires a game package and an explicit --checkpoint-dir or --save-slot, without playback or diagnostics".into());
        }
        if options.record_inputs.is_some()
            && (!options.is_interactive()
                || options.profile_inputs.is_some()
                || options.checkpoint_dir.is_some()
                || options.save_slot.is_some())
        {
            return Err("--record-inputs requires live play without checkpoints or replay".into());
        }
        if options.graphics_baseline
            && (options.benchmark_fx || options.benchmark_budget_ms.is_some())
        {
            return Err("Use --graphics-baseline with normal player rendering, or --probe-graphics".into());
        }
        if options.probe_graphics
            && (options.project.is_some()
                || options.capabilities
                || options.smoke
                || options.frame_limit.is_some()
                || options.exposure_ticks.is_some()
                || options.benchmark_fx
                || options.benchmark_budget_ms.is_some())
        {
            return Err("--probe-graphics runs independently of a game package or other checks".into());
        }
        if options.graphics_api.is_some()
            && (options.capabilities
                || options.smoke
                || options.exposure_ticks.is_some()
                || options.benchmark_fx
                || options.benchmark_budget_ms.is_some())
        {
            return Err("--graphics-api runs with normal player rendering or --probe-graphics".into());
        }
        if !options.capture.is_empty() && options.profile_inputs.is_none() {
            return Err("Capture tick requires an input trace".into());
        }
        if options.save_replay_tick.is_some()
            && (options.profile_inputs.is_none()
                || options.checkpoint_dir.is_none()
                || options.frame_limit.is_none()
                || options.benchmark_fx
                || options.benchmark_budget_ms.is_some()
                || options.smoke)
        {
            return Err(
                "--save-at-replay-tick requires --profile-inputs, --frames and --checkpoint-dir"
                    .into(),
            );
        }
        if options.replay_tick_limit.is_some()
            && (options.profile_inputs.is_none()
                || options.exposure_ticks.is_some()
                || options.benchmark_fx
                || options.benchmark_budget_ms.is_some()
                || options.smoke)
        {
            return Err("--replay-ticks requires --profile-inputs".into());
        }
        if options.exposure_ticks.is_some()
            && (options.smoke
                || options.benchmark_fx
                || options.benchmark_budget_ms.is_some()
                || options.frame_limit.is_some())
        {
            return Err(
                "--trace-exposures runs separately from smoke, benchmark, and frame capture".into(),
            );
        }
        if options.exposure_scene.is_some() && options.exposure_ticks.is_none() {
            return Err("--trace-scene requires --trace-exposures".into());
        }
        if options.benchmark_adaptive_first && options.benchmark_budget_ms.is_none() {
            return Err("--benchmark-adaptive-first requires --benchmark-budget-ms".into());
        }
        if options.benchmark_budget_ms.is_some()
            && (options.smoke || options.benchmark_fx || !options.capture.is_empty())
        {
            return Err(
                "--benchmark-budget-ms has its own offscreen run and does not accept captures"
                    .into(),
            );
        }
        if options.profile_inputs.is_some()
            && options.frame_limit.is_none()
            && options.replay_tick_limit.is_none()
            && options.exposure_ticks.is_none()
        {
            return Err("An input trace requires --frames or --replay-ticks".into());
        }
        if options.verify_no_allocations
            && (options.capabilities
                || options.smoke
                || options.probe_graphics
                || options.exposure_ticks.is_some()
                || options.benchmark_fx
                || options.benchmark_budget_ms.is_some())
        {
            return Err("--verify-no-allocations runs with normal player rendering".into());
        }
        Ok(options)
    }
}

fn read_replay(
    path: &std::path::Path,
    bindings: &Bindings,
) -> Result<Vec<InputFrame>, Box<dyn std::error::Error>> {
    let file = std::fs::File::open(path)
        .map_err(|e| format!("Cannot open input trace {}: {e}", path.display()))?;
    exposure_trace::read_bound_frames(
        file,
        bindings,
        |_| Ok(()),
        |name, segment| {
            eprintln!(
                "mir-player: warning: input segment {segment} ignored undeclared action {name:?}."
            );
        },
    )
    .map_err(|e| format!("Cannot read input trace {}: {e}", path.display()).into())
}

fn write_exposure_trace(
    mut project: Project,
    options: &Options,
    ticks: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::io::Write;
    let mut runtime = if let Some(scene) = options.exposure_scene {
        project.select_scene(scene)?;
        Runtime::from_current_scene(&project)?
    } else {
        Runtime::new(&project)?
    };
    let inputs = options
        .profile_inputs
        .as_deref()
        .map(|path| read_replay(path, &project.settings.bindings))
        .transpose()?
        .unwrap_or_default();
    let mut output = std::io::BufWriter::new(std::io::stdout().lock());
    for tick in 0..=ticks {
        if tick != 0 {
            let frame = if inputs.is_empty() {
                InputFrame::default()
            } else {
                inputs[(tick - 1) % inputs.len()]
            };
            runtime.step_frame(1. / 60., &frame);
        }
        for notice in runtime.tick_diagnostics().iter().filter(|diagnostic| !diagnostic.is_error()) {
            eprintln!("player notice at tick {tick}: {notice}");
        }
        exposure_trace::check_diagnostics(&runtime, tick, "player")?;
        serde_json::to_writer(&mut output, &exposure_trace::Tick::capture(&runtime, tick))?;
        output.write_all(b"\n")?;
    }
    output.flush()?;
    Ok(())
}
#[cfg(feature = "shader-hot-reload")]
fn log_shader_reload(event: mir_engine::render::shader_reload::ReloadEvent) {
    use mir_engine::render::shader_reload::ReloadEvent;
    match event {
        ReloadEvent::Compiling(paths) => eprintln!("MIR WGSL compiling {} file(s)", paths.len()),
        ReloadEvent::Applied(paths) => eprintln!("MIR WGSL applied {} file(s)", paths.len()),
        ReloadEvent::Rejected(error) => eprintln!("MIR WGSL rejected {error}"),
        ReloadEvent::Current => eprintln!("MIR WGSL source matches the current pipelines"),
    }
}

fn load_project(options: &Options) -> Result<mir_engine::package::GamePackage, String> {
    use mir_engine::package::{GamePackage, read_native_game};
    use std::io::{Seek, SeekFrom};

    let read_path = |path: &std::path::Path, mut file: std::fs::File| {
        let context = |e: String| format!("Cannot read {}: {e}", path.display());
        if let Some(game) = read_native_game(&mut file).map_err(context)? {
            return Ok(game);
        }
        file.seek(SeekFrom::Start(0)).map_err(|e| context(e.to_string()))?;
        let mut bytes = Vec::new();
        file.take(mir_engine::package::MAX_PACKAGE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| context(e.to_string()))?;
        GamePackage::from_json(&bytes).map_err(|e| format!("Cannot load {}: {e}", path.display()))
    };
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let open = |path: &std::path::Path| {
        if path.is_dir() {
            return Err(format!(
                "Cannot open {}: it is a folder; pass a game package built with mir build",
                path.display()
            ));
        }
        std::fs::File::open(path).map_err(|e| format!("Cannot open {}: {e}", path.display()))
    };
    #[cfg(feature = "shader-hot-reload")]
    if options.watch_wgsl.is_some() {
        if options.project.is_none() || options.graphics_baseline || options.verify_no_allocations {
            return Err("--watch-wgsl requires an explicit game package and regular development rendering".into());
        }
        if exe.file_stem().is_some_and(|name| name == "mir-game")
            || read_native_game(&mut open(&exe)?)?.is_some()
        {
            return Err("--watch-wgsl is unavailable in exported games".into());
        }
    }
    let project = if let Some(path) = &options.project {
        read_path(path, open(path)?)?
    } else if exe.file_name().and_then(|n| n.to_str()) == Some("mir-game") {
        let dir = exe.parent().ok_or("Missing player directory")?;
        let resources = if cfg!(target_os = "macos") {
            dir.join("../Resources")
        } else {
            dir.into()
        };
        let archive = resources.join("game.mir");
        match std::fs::File::open(&archive) {
            Ok(file) => read_path(&archive, file)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let json = resources.join("game.json");
                read_path(&json, open(&json)?)?
            }
            Err(error) => return Err(format!("Cannot open {}: {error}", archive.display())),
        }
    } else {
        match read_native_game(&mut open(&exe)?)? {
            Some(game) => game,
            None => GamePackage::new(Project::new("MIR 2D Template".into(), "starter-2d")?),
        }
    };
    mir_engine::package::PlayerProfile {
        post_filters: cfg!(feature = "post-fx"),
        native_audio: cfg!(feature = "audio"),
    }
    .check(&project.project)?;
    Ok(project)
}

fn smoke(project: &Project) -> Result<(), String> {
    let diagnostics = mir_engine::runtime::validate_scripts(project);
    if !diagnostics.is_empty() {
        return Err(format!(
            "Game script compilation failed: {}",
            diagnostics[0].message
        ));
    }
    let mut runtime = Runtime::new(project)?;
    for tick in 1..=120 {
        runtime.step_frame(
            1. / 60.,
            &InputFrame {
                move_x: 1.,
                ..Default::default()
            },
        );
        for notice in runtime.tick_diagnostics().iter().filter(|diagnostic| !diagnostic.is_error()) {
            eprintln!("Game notice at tick {tick}: {notice}");
        }
        exposure_trace::check_diagnostics(&runtime, tick, "Game runtime")?;
    }
    println!(
        "MIR smoke passed: project={}, entities={}, ticks=120",
        project.name,
        runtime.snapshot().entities.len()
    );
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(all(feature = "allocation-audit", target_os = "macos"))]
    if std::env::var_os("MIR_NATIVE_HEAP_AUDIT").is_some() {
        if !unsafe { wgpu::hal::resource_audit::metal_heap::install() } {
            return Err("Native heap audit could not verify libmalloc instrumentation".into());
        }
        println!("MIR native heap positive control calls=1 bytes=305");
    }
    #[cfg(not(windows))]
    let options = Options::parse(std::env::args_os().skip(1))?;
    #[cfg(windows)]
    let options = {
        let args: Vec<_> = std::env::args_os().skip(1).collect();
        let options = Options::parse(args.iter().cloned())?;
        if options.is_interactive() && !crash::is_supervised() {
            std::process::exit(crash::supervise(&args));
        }
        options
    };
    if options.help {
        #[cfg(feature = "shader-hot-reload")]
        println!("Development option: --watch-wgsl <directory> watches a local WGSL workspace.");
        println!("{}", concat!(
            "Usage: mir-player [options] [game.json]\n\n",
            "  --graphics-api <auto|dx12|vulkan|metal>  Select the API at startup\n",
            "  --probe-graphics                       Test the graphics API without a game window\n",
            "  --frames <count>                       Exit after presenting this many frames\n",
            "  --checkpoint-dir <directory>           Set the checkpoint location\n",
            "  --import-checkpoint <copy>             Install into an empty explicitly selected slot and exit\n",
            "  --save-slot <name>                    Select a project progress slot (default: default)\n",
            "  --record-inputs <new file>             Save a v2 input replay on normal close\n",
            "      Live play from the start, without checkpoint loading or saving (F6/F9 off).\n",
            "      Records game ticks including committed UTF-8 text typed into the game.\n",
            "      Settings menu controls, such as a room restart, are not recorded.\n",
            "      Choose an existing folder. Limit 36,000 ticks (10 minutes) and 8 MiB.\n",
            "  --help, -h                             Show usage\n\n",
            "Windows tries DX12 then Vulkan. macOS prefers Metal.\n",
            "MIR tries WGPU_BACKEND first unless you pass --graphics-api."
        ));
        return Ok(());
    }
    if options.capabilities {
        println!("{}", env!("MIR_TEMPLATE_LIMITS"));
        #[cfg(feature = "audio")]
        {
            const _: () = assert!(mir_engine::ZERO_ALLOC_ENABLED);
            const PROFILE: &str = concat!(
                "MIR_PLAYER_PROFILE_V1(",
                env!("CARGO_PKG_VERSION"),
                ",",
                env!("MIR_PLAYER_TARGET"),
                ",audio,zero-alloc,",
                env!("MIR_PLAYER_VARIANT"),
                ")",
            );
            println!("{PROFILE}");
        }
        #[cfg(not(feature = "post-fx"))]
        println!("{}", mir_engine::package::PLAYER_WITHOUT_POST_FILTERS);
        #[cfg(not(feature = "audio"))]
        println!("{}", mir_engine::package::PLAYER_WITHOUT_NATIVE_AUDIO);
        println!(
            "{}",
            [
                mir_engine::package::PLAYER_PACKAGE_V4,
                mir_engine::package::PLAYER_LOCALIZATION,
                mir_engine::package::PLAYER_RUST_SCRIPTS,
                mir_engine::package::PLAYER_SCRIPT_INPUT,
                mir_engine::package::PLAYER_SCRIPT_RUMBLE,
                mir_engine::package::PLAYER_CAMERA_EFFECTS,
                mir_engine::package::PLAYER_NAMED_INPUT,
                mir_engine::package::PLAYER_INPUT_SOURCES,
                mir_engine::package::PLAYER_PAD_MOUSE_INPUT,
                mir_engine::package::PLAYER_TOUCH_INPUT,
                mir_engine::package::PLAYER_LOCAL_PAD_SLOTS,
                mir_engine::package::PLAYER_SIZED_CAPACITY,
                mir_engine::package::PLAYER_POOL_PLAN,
                mir_engine::package::PLAYER_GAME_ICON_SLOTS,
                mir_engine::package::PLAYER_ANIMATION_VOLUMES,
                mir_engine::package::PLAYER_AUTHORING,
                mir_engine::package::PLAYER_INDEPENDENT_TILE_CLIPS,
                mir_engine::package::PLAYER_BOUNCE_MATERIAL,
                mir_engine::package::PLAYER_FOLLOW_CAMERA,
                mir_engine::package::PLAYER_ENTITY_CAMERA,
                mir_engine::package::PLAYER_CAMERA_FRAMING,
                mir_engine::package::PLAYER_VIEWPORT_TEXTURE,
                mir_engine::package::PLAYER_SETTINGS_PANEL,
                mir_engine::package::PLAYER_SPOTLIGHT,
                mir_engine::package::PLAYER_WATER_JUMP,
                mir_engine::package::PLAYER_WATER_OPTICS_BLOOM,
                mir_engine::package::PLAYER_MOTION,
                mir_engine::package::PLAYER_PARTICLE_POOLS,
                mir_engine::package::PLAYER_LIGHT_FIELDS,
                mir_engine::package::PLAYER_MAP_FX_CAPABILITY,
                mir_engine::package::PLAYER_SPRITE_GRID,
                mir_engine::package::PLAYER_DRAW_LAYERS,
                mir_engine::package::PLAYER_PLATFORMER_CAPABILITY,
                mir_engine::package::PLAYER_GOAL_RULE,
                mir_engine::package::PLAYER_PRESSURE_PLATES,
                mir_engine::package::PLAYER_SOUND_CAPABILITY,
                mir_engine::package::PLAYER_UI_GROUP_CAPABILITY,
                mir_engine::package::PLAYER_TEXTURE_CAPABILITY,
                mir_engine::package::PLAYER_TEXTURE_REGIONS,
                mir_engine::package::PLAYER_SPRITE_STYLES,
                mir_engine::package::PLAYER_PLANAR_SHAPES,
                mir_engine::package::PLAYER_VECTOR_PATHS,
                mir_engine::package::PLAYER_TILE_ARCHIVE,
                mir_engine::package::PLAYER_TILE_PLANES,
                mir_engine::package::PLAYER_EXPOSURE_TIMING,
                mir_engine::package::PLAYER_EXPOSURE_GEOMETRY,
                mir_engine::package::PLAYER_EXPOSURE_EVENTS,
                mir_engine::package::PLAYER_MATERIAL_PROGRAMS,
                mir_engine::package::PLAYER_DOOR_SEQUENCES,
                mir_engine::package::PLAYER_DIRECTOR_SEQUENCES,
                mir_engine::package::PLAYER_AUTHORED_EVENTS,
                mir_engine::package::PLAYER_SCENE_WORLD_TARGETS,
                mir_engine::package::PLAYER_USER_EVENT_LISTS,
                mir_engine::package::PLAYER_USER_EVENT_ALIASES,
                mir_engine::package::PLAYER_STRUCTURED_COMPONENT_FIELDS,
                mir_engine::package::PLAYER_GAMEPLAY_RULES,
                mir_engine::package::PLAYER_SAVE_SLOTS,
                mir_engine::package::PLAYER_UI_FONTS,
                mir_engine::package::PLAYER_UI_MSDF,
                mir_engine::package::PLAYER_TEXT_FIELDS,
                mir_engine::package::PLAYER_LOGIC_GRAPHS,
                mir_engine::package::PLAYER_PRODUCTION_2D,
                mir_engine::package::PLAYER_EXTENDED_MATERIALS,
                mir_engine::package::PLAYER_PBR_RELIEF,
                mir_engine::package::PLAYER_COMPONENT_INSTANCE_LIMITS,
                mir_engine::package::PLAYER_RAPIER_PROPS,
                mir_engine::package::PLAYER_PHYSICS_V2,
                mir_engine::package::PLAYER_PHYSICS_DYNAMICS,
                mir_engine::package::PLAYER_PHYSICS_QUERIES,
                mir_engine::package::PLAYER_MULTI_OVERLAP,
                mir_engine::package::PLAYER_PHYSICS_TELEPORT,
                mir_engine::package::PLAYER_INTERACTIVE_PROPS,
                mir_engine::package::PLAYER_SMOOTH_SPRITES,
                mir_engine::package::PLAYER_FRAME_INTENT,
                mir_engine::package::PLAYER_NPC_NAVIGATION,
                mir_engine::package::NATIVE_BUNDLE_CAPABILITY,
                mir_engine::package::PLAYER_RIGIDBODY_CAPABILITY
            ]
            .join(" ")
        );
        return Ok(());
    }
    if options.probe_graphics {
        return graphics::probe(options.graphics_baseline, options.graphics_api).map_err(Into::into);
    }
    if options.dev_session.is_some() && (!options.is_interactive() || options.profile_inputs.is_some()
        || options.record_inputs.is_some() || options.project.is_none() || options.checkpoint_dir.is_some()
        || options.save_slot.is_some()) {
        return Err("--dev-session is only for an interactive development package without recording or checkpoints".into());
    }
    #[cfg(not(feature = "live-inspect"))]
    if options.dev_session.is_some() && std::env::var_os("MIR_LIVE").is_some() {
        return Err(
            "Inspection requires a development player built with --features live-inspect".into(),
        );
    }
    let mut dev = options.dev_session.clone().map(dev_reload::Session::new);
    if let Some(t) = dev.as_mut().and_then(|d| d.timing.as_mut()) {
        t.mark("decode")
    }
    let game = load_project(&options)?;
    if let Some(t) = dev.as_mut().and_then(|d| d.timing.as_mut()) {
        t.mark("initialize")
    }
    if let Some(source) = &options.import_checkpoint {
        if options.save_slot.is_some() && game.project.settings.save.is_none() {
            return Err("--save-slot requires a project save schema".into());
        }
        let directory = match &options.checkpoint_dir {
            Some(path) => match &options.save_slot {
                Some(name) => path.join(format!("slot-{name}")),
                None => path.clone(),
            },
            None => checkpoint::default_directory(&game.project, options.save_slot.as_deref())?,
        };
        let generation = checkpoint::import_detached(&directory, &game.project, source)?;
        println!("Imported checkpoint generation {generation} into {}", directory.display());
        return Ok(());
    }
    if let Some(ticks) = options.exposure_ticks {
        return write_exposure_trace(game.project, &options, ticks);
    }
    if let Some(limit) = options.benchmark_budget_ms {
        return benchmark::run_budget(&game, &options, limit).map_err(Into::into);
    }
    if options.benchmark_fx {
        if !cfg!(feature = "post-fx") {
            return Err("The effects benchmark requires a player with post-fx enabled.".into());
        }
        return benchmark::run(&game, &options).map_err(Into::into);
    }
    let project = game.project.clone();
    if options.smoke {
        return smoke(&project).map_err(Into::into);
    }
    let replay = options
        .profile_inputs
        .as_deref()
        .map(|path| read_replay(path, &project.settings.bindings))
        .transpose()?
        .unwrap_or_default();
    let recording = options.record_inputs.map(recording::Recording::new);
    if options.save_slot.is_some() && project.settings.save.is_none() {
        return Err("--save-slot requires a project save schema".into());
    }
    let (mut checkpoint, restored) = match options.checkpoint_dir {
        // A game-input replay always starts from the authored state. Never
        // open a save slot or enable F6/F9 during recording.
        _ if options.dev_session.is_some() || recording.is_some() || (options.profile_inputs.is_some() && options.save_replay_tick.is_none() && options.checkpoint_dir.is_none()) => (None, None),
        Some(path) => {
            let path = match &options.save_slot {
                Some(name) => path.join(format!("slot-{name}")),
                None => path,
            };
            let (slot, runtime) = checkpoint::Slot::open(path, &project)?;
            (Some(slot), runtime)
        }
        None => match checkpoint::default_directory(&project, options.save_slot.as_deref())
            .and_then(|path| checkpoint::Slot::open(path, &project))
        {
            Ok((slot, runtime)) => (Some(slot), runtime),
            Err(error) => {
                eprintln!("Checkpoint unavailable: {error}");
                (None, None)
            }
        },
    };
    #[cfg(feature = "audio")]
    let resuming = restored.is_some();
    let mut runtime = match restored {
        Some(runtime) => runtime,
        None => Runtime::new(&project)?,
    };
    runtime.prepare_deployment()?;
    if let Some(slot) = &mut checkpoint {
        slot.prepare_replay(&project, &runtime)?;
    }
    runtime.options.set_audio_available(cfg!(feature = "audio"));
    #[cfg(feature = "audio")]
    let mut audio = mir_engine::audio::GameAudio::new(&project, |path| game.sound_bytes(path));
    #[cfg(feature = "audio")]
    let warnings = if resuming {
        audio.enter_restored(runtime.active_scene(), |path| game.sound_bytes(path))
    } else {
        audio.enter(runtime.active_scene(), |path| game.sound_bytes(path))
    };
    #[cfg(feature = "audio")]
    for warning in warnings {
        eprintln!("Audio warning ({}): {}", warning.file, warning.message);
    }
    let frame_scene = runtime.active_scene().id;
    let mut spare_frames: Vec<_> = project.scenes().filter(|scene| scene.id != frame_scene)
        .map(|scene| (scene.id, mir_engine::runtime::PresentationFrame::default())).collect();
    for world in runtime.prepared_worlds().skip(1) {
        if let Some((_, frame)) = spare_frames.iter_mut().find(|(id, _)| *id == world.active_scene().id) {
            frame.update(world, &world.play_camera().unwrap_or_default());
        }
    }
    let frame_limit = options.frame_limit;
    let scoped_text_input = project.scenes().flat_map(|scene| &scene.entities).any(|entity| {
        entity.ui.as_ref().is_some_and(|ui| ui.kind == mir_engine::UiKind::TextField)
    });
    #[cfg(feature = "shader-hot-reload")]
    let shader_watch = match options.watch_wgsl.as_deref() {
        Some(directory) => {
            let watch = mir_engine::render::shader_reload::ShaderWatch::open(directory, &game.project)?;
            for path in watch.files() {
                eprintln!("MIR WGSL watching {}", path.display());
            }
            Some(watch)
        }
        None => None,
    };
    let mut player = Player {
        // The editor pipe owns a detached stdin reader that cannot be drained.
        debugger: if options.verify_no_allocations {
            None
        } else {
            debugger::Debugger::connect(options.dev_session.as_deref())
        },
        dev,
        graphics_preferences: graphics::GraphicsPreferences::load(project.id),
        checkpoint,
        #[cfg(windows)]
        notice: Vec::with_capacity(project.name.len() + 128),
        #[cfg(not(windows))]
        notice: String::with_capacity(project.name.len() + 128),
        save_replay_tick: options.save_replay_tick,
        verify_no_allocations: options.verify_no_allocations,
        #[cfg(feature = "allocation-audit")]
        playback_heap: None,
        #[cfg(feature = "allocation-audit")]
        wasm_baseline: None,
        #[cfg(all(feature = "audio", feature = "allocation-audit"))]
        pcm_baseline: None,
        #[cfg(all(feature = "allocation-audit", target_os = "macos"))]
        playback_native_heap: None,
        #[cfg(feature = "audio")]
        audio,
        game,
        runtime,
        controls: controls::Controls::new(&project.settings.bindings),
        focus_buttons: Vec::with_capacity(project.scenes().map(|s| s.entities.len()).max()
            .unwrap_or(0).max(menu::SETTINGS_BUTTON_CAPACITY)),
        scoped_text_input,
        project,
        renderer: None,
        #[cfg(feature = "shader-hot-reload")]
        shader_watch,
        graphics_api: options.graphics_api,
        renderer_recovery_attempted: false,
        failed_tile: None,
        graphics_baseline: options.graphics_baseline,
        redraw_dirty: true,
        scheduled_redraw: false,
        resize_pending: false,
        material_warnings: BTreeMap::new(),
        frame: Default::default(),
        frame_scene,
        spare_frames,
        window: None,
        window_size: Default::default(),
        x11_startup: None,
        replay,
        recording,
        replay_tick: 0,
        capture: options.capture,
        cursor: None,
        pressed_button: None,
        ui_actions: VecDeque::with_capacity(MAX_UI_ACTIONS),
        menu_focus: None,
        text_entry: menu::TextEntry::default(),
        composition_caption: String::with_capacity(256 * 4 + 64 * 4),
        shift: false,
        gamepad_device: mir_engine::input::gamepad::Device::open(),
        window_focused: false,
        last: Instant::now(),
        accumulator: 0.,
        view: View {
            grid: false,
            ..Default::default()
        },
        frames: 0,
        presentation_intervals: Vec::with_capacity(presentation_capacity(
            frame_limit,
            options.replay_tick_limit,
        )),
        presentation_truncated: false,
        last_presentation: Instant::now(),
        mailbox_interval: None,
        frame_limit,
        replay_tick_limit: options.replay_tick_limit,
        failure: None,
    };
    if options.perspective {
        player.view.mode = "3d".into();
    }
    #[cfg(target_os = "macos")]
    if !player.capture.is_empty() {
        graphics::check_capture_adapter(player.graphics_api, player.graphics_preferences.saved())?;
    }
    let event_result = EventLoop::new()?.run_app(&mut player);
    #[cfg(feature = "allocation-audit")]
    let mut prefetch = "no_renderer";
    let allocations = if player.verify_no_allocations {
        allocation_audit::finish_after_shutdown(
            || {
                if let Some(renderer) = &mut player.renderer {
                    let _render = AllocationScope::enter(AllocationStage::Render);
                    renderer.wait_for_gpu();
                    #[cfg(feature = "allocation-audit")]
                    {
                        prefetch = match renderer.shutdown_tile_prefetch() {
                            Ok(true) => "joined",
                            Ok(false) => "no_worker",
                            Err(error) => {
                                prefetch = "failed";
                                return Err(error);
                            }
                        };
                    }
                }
                Ok(())
            },
            || {
                #[cfg(all(feature = "audio", feature = "allocation-audit"))]
                {
                    let _audio = AllocationScope::enter(AllocationStage::Audio);
                    player.audio.shutdown()?;
                }
                Ok(())
            },
        )
    } else {
        Ok(())
    };
    #[cfg(feature = "allocation-audit")]
    if player.verify_no_allocations {
        println!("MIR allocation audit shutdown tile_prefetch={prefetch}");
        #[cfg(feature = "audio")]
        {
            let mixed = player.pcm_baseline.map_or(0, |before| {
                player.audio.mixed_frames().saturating_sub(before)
            });
            println!("MIR allocation audit mixed_pcm_frames={mixed}");
            if mixed == 0 {
                println!("MIR allocation audit resident_pcm=not_exercised");
            }
        }
        #[cfg(not(feature = "audio"))]
        println!("MIR allocation audit resident_pcm=disabled");
    }
    #[cfg(feature = "allocation-audit")]
    let wasm_counts = player.wasm_baseline.map(|baseline| {
        let counts = baseline.elapsed();
        println!("MIR Wasm allocation audit callbacks={} unhooked_callbacks={} no_memory_export={} reported_heap_requests={} reported_heap_bytes={} observed_growth_bytes={}",
            counts.callbacks, counts.unhooked_callbacks, counts.no_memory_export,
            counts.heap_requests, counts.heap_bytes, counts.growth_bytes);
        if counts.callbacks == 0 && counts.growth_bytes == 0 {
            println!("MIR Wasm allocation audit coverage=not_exercised");
        } else if counts.unhooked_callbacks != 0 || counts.no_memory_export != 0 {
            println!("MIR Wasm allocation audit coverage=incomplete");
        }
        counts
    });
    #[cfg(feature = "allocation-audit")]
    if player.verify_no_allocations && let Some(renderer) = &player.renderer {
        if let Some((calls, bytes)) = player.playback_heap {
            println!("MIR allocation audit through gameplay fence calls={calls} bytes={bytes}");
        }
        #[cfg(target_os = "macos")]
        if let Some((calls, bytes)) = player.playback_native_heap {
            println!("MIR native heap through gameplay fence calls={calls} bytes={bytes}");
        }
        for (name, count) in wgpu::hal::resource_audit::ACTIVITY_NAMES.into_iter()
            .zip(wgpu::hal::resource_audit::activity())
        {
            println!("MIR GPU activity {name} calls={count}");
        }
        for (name, samples, calls, bytes) in renderer.allocation_probe.totals() {
            println!("MIR wgpu allocation audit {name} samples={samples} calls={calls} bytes={bytes}");
        }
        let (outdated, lost, first) = renderer.allocation_probe.surface_recoveries();
        println!("MIR surface audit outdated={outdated} lost={lost} first_after_frames={first:?}");
        let mut requests = 0;
        for (name, startup, postload) in renderer.allocation_probe.gpu_requests() {
            println!("MIR GPU resource audit {name} startup={startup} postload={postload}");
            requests += postload;
        }
        if requests != 0 {
            return Err(format!("GPU resource requests after first load: {requests}").into());
        }
    }
    event_result?;
    if player.save_replay_tick.is_some() {
        return Err("Checkpoint replay tick was not reached".into());
    }
    if !player.capture.is_empty() {
        return Err("Capture tick was not reached".into());
    }
    if let Some(error) = player.failure {
        return Err(error.into());
    }
    if let Some(ticks) = player.replay_tick_limit
        && player.replay_tick < ticks
    {
        return Err(format!(
            "Replayed {} of {ticks} input ticks before the run ended",
            player.replay_tick
        )
        .into());
    }
    if let Some(limit) = player.frame_limit
        && player.frames < limit
        && !player.replay_ticks_done()
    {
        return Err(format!("Game closed before rendering {limit} frames").into());
    }
    if player.verify_no_allocations && player.frames == 0 {
        return Err("Allocation verification did not present a game frame".into());
    }
    allocations?;
    #[cfg(feature = "allocation-audit")]
    if player.verify_no_allocations {
        wasm_counts.ok_or("Missing Wasm allocation audit baseline")?.verify()?;
    }
    if let Some(recording) = player.recording {
        recording.finish()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replays_bind_names_once_and_validate_indexed_frames_before_play() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("replay.json");
        let mut bindings = Bindings::default();
        bindings.add("interact").unwrap();
        std::fs::write(
            &path,
            r#"[{"move_x":2,"move_y":0,"jump":false,"actions":["interact"],"ticks":3}]"#,
        )
        .unwrap();
        let frames = read_replay(&path, &bindings).unwrap();
        assert_eq!(frames.len(), 3);
        assert!(frames.iter().all(|f| f.move_x == 1. && f.actions.contains(0)));
        let unbound = read_replay(&path, &Bindings::default()).unwrap();
        assert_eq!(unbound.len(), 3);
        assert!(unbound.iter().all(|f| f.move_x == 1. && f.actions.is_empty()));

        let mut frame = frames[0];
        frame.device.set_pointer(0.75, 0.25);
        frame.device.set_viewport(1000., 500.);
        frame.device.push_text("안녕");
        frame.analog[0] = 18525;
        let recorded = [frame, frame, InputFrame::default()];
        exposure_trace::write_frames(std::fs::File::create(&path).unwrap(), &recorded).unwrap();
        assert_eq!(read_replay(&path, &bindings).unwrap(), recorded);
        assert!(read_replay(&path, &Bindings::default()).is_err());
    }

    #[test]
    fn native_frames_restore_from_checkpoint_without_sampling_devices() {
        use mir_engine::runtime::checkpoint::{Action, state_hash};
        let dir = tempfile::tempdir().unwrap();
        let mut project = Project::new("Frame restore".into(), "starter-2d").unwrap();
        project.settings.bindings.add("interact").unwrap();
        let (mut slot, _) = checkpoint::Slot::open(dir.path().into(), &project).unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        let mut frame = InputFrame { move_x: 1., ..Default::default() };
        frame.actions.insert(0);
        frame.analog[0] = 20000;
        frame.device.push_text("한글");
        frame.device.set_viewport(1280., 720.);
        frame.device.set_pointer(0.3, 0.8);
        frame.device.add_wheel(0., 1.);
        for _ in 0..8 {
            slot.record(Action::Frame(frame));
            runtime.step_frame(1. / 60., &frame);
            frame.device.finish_tick();
        }
        slot.save(&runtime).unwrap();
        drop(slot);
        let (_, restored) = checkpoint::Slot::open(dir.path().into(), &project).unwrap();
        assert_eq!(state_hash(&restored.unwrap()).unwrap(), state_hash(&runtime).unwrap());
    }

    #[cfg(windows)]
    #[test]
    fn crash_dialog_is_reserved_for_interactive_launches() {
        for args in [vec![], vec!["game.json", "--graphics-api", "dx12"]] {
            let options = Options::parse(args.into_iter().map(OsString::from)).unwrap();
            assert!(options.is_interactive());
        }
        for args in [
            vec!["--help"],
            vec!["--capabilities"],
            vec!["--probe-graphics"],
            vec!["--smoke"],
            vec!["--frames", "2"],
            vec!["--trace-exposures", "2"],
            vec!["--frames", "2", "--profile-inputs", "inputs.json"],
            vec!["--benchmark-fx"],
            vec!["--benchmark-budget-ms", "4", "--frames", "60"],
        ] {
            let options = Options::parse(args.into_iter().map(OsString::from)).unwrap();
            assert!(!options.is_interactive());
        }
    }

    #[test]
    fn checkpoint_import_requires_an_explicit_destination_and_runs_headlessly() {
        let options = Options::parse([
            "game.json", "--import-checkpoint", "copy.json", "--checkpoint-dir", "slot"
        ].map(OsString::from)).unwrap();
        assert!(!options.is_interactive());
        assert_eq!(options.import_checkpoint, Some(PathBuf::from("copy.json")));
        for args in [
            vec!["game.json", "--import-checkpoint", "copy.json"],
            vec!["--import-checkpoint", "copy.json", "--checkpoint-dir", "slot"],
            vec!["game.json", "--import-checkpoint", "copy.json", "--checkpoint-dir", "slot", "--smoke"],
            vec!["game.json", "--import-checkpoint", "copy.json", "--checkpoint-dir", "--smoke"],
            vec!["game.json", "--import-checkpoint", "copy.json", "--checkpoint-dir", "slot", "--profile-inputs", "trace.json"],
            vec!["game.json", "--import-checkpoint", "copy.json", "--checkpoint-dir", "slot", "--import-checkpoint", "other.json"],
        ] {
            assert!(Options::parse(args.into_iter().map(OsString::from)).is_err());
        }
    }

    #[test]
    fn benchmark_order_is_opt_in_and_requires_a_budget() {
        assert!(!Options::parse([]).unwrap().benchmark_adaptive_first);
        assert!(Options::parse(["--benchmark-adaptive-first"].map(OsString::from)).is_err());
        let options = Options::parse(
            ["--benchmark-adaptive-first", "--benchmark-budget-ms", "8"].map(OsString::from),
        ).unwrap();
        assert!(options.benchmark_adaptive_first);
        assert_eq!(options.benchmark_budget_ms, Some(8.));
    }

    #[test]
    fn baseline_is_an_explicit_render_override_and_probe_needs_no_package() {
        assert!(!Options::parse([]).unwrap().graphics_baseline);
        let args = ["--probe-graphics", "--graphics-baseline"].map(OsString::from);
        let options = Options::parse(args).unwrap();
        assert!(options.graphics_baseline && options.probe_graphics);
        assert!(Options::parse(["--probe-graphics", "game.json"].map(OsString::from)).is_err());
        assert!(
            Options::parse(["--graphics-baseline", "--benchmark-fx"].map(OsString::from)).is_err()
        );
    }

    #[test]
    fn graphics_api_is_a_validated_startup_or_probe_option() {
        let options = Options::parse(
            ["--probe-graphics", "--graphics-api", "Vulkan"].map(OsString::from),
        )
        .unwrap();
        assert_eq!(options.graphics_api, Some(graphics::GraphicsApi::Vulkan));
        for args in [
            vec!["--graphics-api"],
            vec!["--graphics-api", "unknown"],
            vec!["--graphics-api", "metal", "--smoke"],
        ] {
            assert!(Options::parse(args.into_iter().map(OsString::from)).is_err());
        }
    }

    #[test]
    fn rejects_infinite_or_malformed_smoke_options() {
        for args in [
            vec!["--frames"],
            vec!["--frames", "0"],
            vec!["--frames", "bad"],
            vec!["--unknown"],
        ] {
            assert!(Options::parse(args.into_iter().map(OsString::from)).is_err());
        }
        let options =
            Options::parse(["--smoke-frames", "3", "game.json"].map(OsString::from)).unwrap();
        assert_eq!(options.frame_limit, Some(3));
        assert_eq!(options.project, Some("game.json".into()));
    }

    #[test]
    fn replay_tick_limit_needs_an_input_trace_and_bounds_the_run_alone() {
        let options = Options::parse(
            ["--frames", "10000", "--profile-inputs", "inputs.json", "--replay-ticks", "245"]
                .map(OsString::from),
        )
        .unwrap();
        assert_eq!(options.replay_tick_limit, Some(245));
        let options = Options::parse(
            ["--profile-inputs", "inputs.json", "--replay-ticks", "245"].map(OsString::from),
        )
        .unwrap();
        assert_eq!((options.frame_limit, options.replay_tick_limit), (None, Some(245)));
        for args in [
            vec!["--replay-ticks", "5"],
            vec!["--frames", "10", "--replay-ticks", "5"],
            vec!["--profile-inputs", "inputs.json"],
            vec!["--frames", "10", "--profile-inputs", "inputs.json", "--replay-ticks", "0"],
            vec!["--frames", "10", "--profile-inputs", "inputs.json", "--replay-ticks"],
        ] {
            assert!(Options::parse(args.into_iter().map(OsString::from)).is_err());
        }
    }

    #[test]
    fn a_bounded_run_ends_at_its_tick_or_frame_limit() {
        // The tick limit alone ends a replay, whatever the presented frame count.
        assert!(run_complete(50_000, None, 245, Some(245)));
        assert!(!run_complete(50_000, None, 244, Some(245)));
        // The frame limit ends a run first when it comes first.
        assert!(run_complete(10, Some(10), 3, Some(245)));
        assert!(run_complete(10, Some(10), 0, None));
        // Neither limit reached, or no limit at all, keeps the run going.
        assert!(!run_complete(9, Some(10), 244, Some(245)));
        assert!(!run_complete(9, Some(10), 0, None));
        assert!(!run_complete(u64::MAX, None, usize::MAX, None));
    }

    #[test]
    fn presentation_capacity_follows_the_bound_of_the_run() {
        assert_eq!(presentation_capacity(Some(130), Some(245)), 100);
        assert_eq!(presentation_capacity(Some(10), None), 0);
        assert_eq!(presentation_capacity(None, Some(245)), 980);
        assert_eq!(presentation_capacity(None, Some(usize::MAX)), 1 << 20);
        assert_eq!(presentation_capacity(None, None), 0);
    }

    #[cfg(unix)]
    #[test]
    fn accepts_project_path_with_non_utf8_filename() {
        use std::os::unix::ffi::OsStringExt;

        let filename = OsString::from_vec(b"game-\xff.json".to_vec());
        let options = Options::parse([filename.clone()]).unwrap();
        assert_eq!(
            options.project.as_deref(),
            Some(std::path::Path::new(&filename))
        );
    }

    #[test]
    fn smoke_executes_scripts_and_reports_runtime_errors() {
        let mut project = Project::new("Game".into(), "starter-2d").unwrap();
        smoke(&project).unwrap();
        use base64::Engine as _;
        let path = "scripts/player.rs";
        project.scene.entities[0].script = Some(path.into());
        project.scripts.insert(
            path.into(),
            "use mir_script::prelude::*; pub fn on_fixed_update(_: &mut Game) { panic!() }".into(),
        );
        let wasm = wat::parse_str(
            r#"(module (func (export "mir_fixed_update") (param f32 f32 f32 i32) unreachable))"#,
        )
        .unwrap();
        project.rust_modules.insert(
            path.into(),
            base64::engine::general_purpose::STANDARD.encode(wasm),
        );
        assert!(smoke(&project).unwrap_err().contains("Game runtime failed"));
    }
}

#[cfg(test)]
mod key_name_tests {
    use super::*;

    /// Every winit key, in declaration order, names a bindable key or is one the player
    /// handles itself; winit's legacy `Meta` key has no browser code and stays unbound.
    #[test]
    fn winit_keys_match_the_binding_key_table() {
        let names = mir_engine::input::sources::KEY_NAMES;
        let mut name = String::new();
        let mut table = names.iter();
        for key in [
            KeyCode::Backquote,
            KeyCode::Backslash,
            KeyCode::BracketLeft,
            KeyCode::BracketRight,
            KeyCode::Comma,
            KeyCode::Digit0,
            KeyCode::Digit1,
            KeyCode::Digit2,
            KeyCode::Digit3,
            KeyCode::Digit4,
            KeyCode::Digit5,
            KeyCode::Digit6,
            KeyCode::Digit7,
            KeyCode::Digit8,
            KeyCode::Digit9,
            KeyCode::Equal,
            KeyCode::IntlBackslash,
            KeyCode::IntlRo,
            KeyCode::IntlYen,
            KeyCode::KeyA,
            KeyCode::KeyB,
            KeyCode::KeyC,
            KeyCode::KeyD,
            KeyCode::KeyE,
            KeyCode::KeyF,
            KeyCode::KeyG,
            KeyCode::KeyH,
            KeyCode::KeyI,
            KeyCode::KeyJ,
            KeyCode::KeyK,
            KeyCode::KeyL,
            KeyCode::KeyM,
            KeyCode::KeyN,
            KeyCode::KeyO,
            KeyCode::KeyP,
            KeyCode::KeyQ,
            KeyCode::KeyR,
            KeyCode::KeyS,
            KeyCode::KeyT,
            KeyCode::KeyU,
            KeyCode::KeyV,
            KeyCode::KeyW,
            KeyCode::KeyX,
            KeyCode::KeyY,
            KeyCode::KeyZ,
            KeyCode::Minus,
            KeyCode::Period,
            KeyCode::Quote,
            KeyCode::Semicolon,
            KeyCode::Slash,
            KeyCode::AltLeft,
            KeyCode::AltRight,
            KeyCode::Backspace,
            KeyCode::CapsLock,
            KeyCode::ContextMenu,
            KeyCode::ControlLeft,
            KeyCode::ControlRight,
            KeyCode::Enter,
            KeyCode::SuperLeft,
            KeyCode::SuperRight,
            KeyCode::ShiftLeft,
            KeyCode::ShiftRight,
            KeyCode::Space,
            KeyCode::Tab,
            KeyCode::Convert,
            KeyCode::KanaMode,
            KeyCode::Lang1,
            KeyCode::Lang2,
            KeyCode::Lang3,
            KeyCode::Lang4,
            KeyCode::Lang5,
            KeyCode::NonConvert,
            KeyCode::Delete,
            KeyCode::End,
            KeyCode::Help,
            KeyCode::Home,
            KeyCode::Insert,
            KeyCode::PageDown,
            KeyCode::PageUp,
            KeyCode::ArrowDown,
            KeyCode::ArrowLeft,
            KeyCode::ArrowRight,
            KeyCode::ArrowUp,
            KeyCode::NumLock,
            KeyCode::Numpad0,
            KeyCode::Numpad1,
            KeyCode::Numpad2,
            KeyCode::Numpad3,
            KeyCode::Numpad4,
            KeyCode::Numpad5,
            KeyCode::Numpad6,
            KeyCode::Numpad7,
            KeyCode::Numpad8,
            KeyCode::Numpad9,
            KeyCode::NumpadAdd,
            KeyCode::NumpadBackspace,
            KeyCode::NumpadClear,
            KeyCode::NumpadClearEntry,
            KeyCode::NumpadComma,
            KeyCode::NumpadDecimal,
            KeyCode::NumpadDivide,
            KeyCode::NumpadEnter,
            KeyCode::NumpadEqual,
            KeyCode::NumpadHash,
            KeyCode::NumpadMemoryAdd,
            KeyCode::NumpadMemoryClear,
            KeyCode::NumpadMemoryRecall,
            KeyCode::NumpadMemoryStore,
            KeyCode::NumpadMemorySubtract,
            KeyCode::NumpadMultiply,
            KeyCode::NumpadParenLeft,
            KeyCode::NumpadParenRight,
            KeyCode::NumpadStar,
            KeyCode::NumpadSubtract,
            KeyCode::Escape,
            KeyCode::Fn,
            KeyCode::FnLock,
            KeyCode::PrintScreen,
            KeyCode::ScrollLock,
            KeyCode::Pause,
            KeyCode::BrowserBack,
            KeyCode::BrowserFavorites,
            KeyCode::BrowserForward,
            KeyCode::BrowserHome,
            KeyCode::BrowserRefresh,
            KeyCode::BrowserSearch,
            KeyCode::BrowserStop,
            KeyCode::Eject,
            KeyCode::LaunchApp1,
            KeyCode::LaunchApp2,
            KeyCode::LaunchMail,
            KeyCode::MediaPlayPause,
            KeyCode::MediaSelect,
            KeyCode::MediaStop,
            KeyCode::MediaTrackNext,
            KeyCode::MediaTrackPrevious,
            KeyCode::Power,
            KeyCode::Sleep,
            KeyCode::AudioVolumeDown,
            KeyCode::AudioVolumeMute,
            KeyCode::AudioVolumeUp,
            KeyCode::WakeUp,
            KeyCode::Meta,
            KeyCode::Hyper,
            KeyCode::Turbo,
            KeyCode::Abort,
            KeyCode::Resume,
            KeyCode::Suspend,
            KeyCode::Again,
            KeyCode::Copy,
            KeyCode::Cut,
            KeyCode::Find,
            KeyCode::Open,
            KeyCode::Paste,
            KeyCode::Props,
            KeyCode::Select,
            KeyCode::Undo,
            KeyCode::Hiragana,
            KeyCode::Katakana,
            KeyCode::F1,
            KeyCode::F2,
            KeyCode::F3,
            KeyCode::F4,
            KeyCode::F5,
            KeyCode::F6,
            KeyCode::F7,
            KeyCode::F8,
            KeyCode::F9,
            KeyCode::F10,
            KeyCode::F11,
            KeyCode::F12,
            KeyCode::F13,
            KeyCode::F14,
            KeyCode::F15,
            KeyCode::F16,
            KeyCode::F17,
            KeyCode::F18,
            KeyCode::F19,
            KeyCode::F20,
            KeyCode::F21,
            KeyCode::F22,
            KeyCode::F23,
            KeyCode::F24,
            KeyCode::F25,
            KeyCode::F26,
            KeyCode::F27,
            KeyCode::F28,
            KeyCode::F29,
            KeyCode::F30,
            KeyCode::F31,
            KeyCode::F32,
            KeyCode::F33,
            KeyCode::F34,
            KeyCode::F35,
        ] {
            key_name(key, &mut name);
            if key == KeyCode::Meta {
                assert!(!names.contains(&name.as_str()));
                continue;
            }
            assert_eq!(table.next(), Some(&name.as_str()));
        }
        assert_eq!(table.next(), None);
    }
}
