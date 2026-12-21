#![cfg(any(target_arch = "wasm32", test))]
mod input;

use input::WebInput;
use mir_engine::{
    Project,
    runtime::{Input, Runtime},
};
#[cfg(target_arch = "wasm32")]
use mir_engine::{
    Scene,
    render::{Renderer, View},
};
use wasm_bindgen::prelude::*;
fn js_error(e: impl ToString) -> JsValue {
    JsValue::from_str(&e.to_string())
}

/// Capability advertised to the exporter for sprite and tile texture regions.
#[wasm_bindgen]
pub fn texture_regions_profile() -> String {
    mir_engine::package::PLAYER_TEXTURE_REGIONS.into()
}

/// Capability advertised to the exporter for sprite mirroring, pivots and drawing styles.
#[wasm_bindgen]
pub fn sprite_styles_profile() -> String {
    mir_engine::package::PLAYER_SPRITE_STYLES.into()
}

/// Capability advertised to the exporter for packages with UI fonts.
#[wasm_bindgen]
pub fn ui_fonts_profile() -> String {
    mir_engine::package::PLAYER_UI_FONTS.into()
}

/// Capability advertised to the exporter for package atlas pages.
#[wasm_bindgen]
pub fn texture_atlas_profile() -> String {
    mir_engine::package::PLAYER_TEXTURE_ATLAS.into()
}

/// Capability for extended key bindings and additional input sources.
#[wasm_bindgen]
pub fn input_sources_profile() -> String {
    mir_engine::package::PLAYER_INPUT_SOURCES.into()
}

/// Capability for gamepad and mouse bindings and custom deadzones.
#[wasm_bindgen]
pub fn pad_mouse_input_profile() -> String {
    mir_engine::package::PLAYER_PAD_MOUSE_INPUT.into()
}

/// Capability for touch-zone bindings.
#[wasm_bindgen]
pub fn touch_input_profile() -> String {
    mir_engine::package::PLAYER_TOUCH_INPUT.into()
}

/// Capability for pathless kinematic placement in compiled game scripts.
#[wasm_bindgen]
pub fn physics_teleport_profile() -> String {
    mir_engine::package::PLAYER_PHYSICS_TELEPORT.into()
}

/// Capability for script-requested local controller output.
#[wasm_bindgen]
pub fn script_rumble_profile() -> String {
    mir_engine::package::PLAYER_SCRIPT_RUMBLE.into()
}

/// Version of the input imports available to compiled game scripts.
#[wasm_bindgen]
pub fn script_input_profile() -> String {
    mir_engine::package::PLAYER_SCRIPT_INPUT.into()
}

/// Capability for sending user events from scene rules and logic graphs.
#[wasm_bindgen]
pub fn authored_events_profile() -> String {
    mir_engine::package::PLAYER_AUTHORED_EVENTS.into()
}

/// Capability for layered scene content and cross-scene authored targets.
#[wasm_bindgen]
pub fn scene_world_targets_profile() -> String {
    mir_engine::package::PLAYER_SCENE_WORLD_TARGETS.into()
}

/// Capability for list payloads in user events.
#[wasm_bindgen]
pub fn user_event_lists_profile() -> String {
    mir_engine::package::PLAYER_USER_EVENT_LISTS.into()
}

/// Capability for scripts looking up user events by a former name.
#[wasm_bindgen]
pub fn user_event_aliases_profile() -> String {
    mir_engine::package::PLAYER_USER_EVENT_ALIASES.into()
}

/// Capability checked before exporting games that access other entities' structured fields.
#[wasm_bindgen]
pub fn structured_component_fields_profile() -> String {
    mir_engine::package::PLAYER_STRUCTURED_COMPONENT_FIELDS.into()
}

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen]
pub struct Viewport {
    renderer: Renderer,
}
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen]
impl Viewport {
    pub fn set_texture(&mut self, id: &str, bytes: &[u8]) -> Result<(), JsValue> {
        self.renderer
            .set_texture(id.parse().map_err(js_error)?, bytes)
            .map_err(js_error)
    }
    /// Loads a package's atlas pages; `textures` is the project's texture metadata.
    /// Call after `retain_textures`, which keeps only the ids it is given.
    pub fn set_atlas(&mut self, atlas: &str, textures: &str) -> Result<(), JsValue> {
        let atlas = serde_json::from_str(atlas).map_err(js_error)?;
        let textures = serde_json::from_str(textures).map_err(js_error)?;
        self.renderer.set_atlas(&atlas, &textures).map_err(js_error)
    }
    /// Reload the font database from the ordered project paths and encoded package assets.
    pub fn set_ui_fonts(&mut self, paths: &str, assets: &str) -> Result<(), JsValue> {
        let paths: Vec<String> = serde_json::from_str(paths).map_err(js_error)?;
        let assets = serde_json::from_str(assets).map_err(js_error)?;
        let fonts = mir_engine::package::decode_ui_fonts(&paths, &assets).map_err(js_error)?;
        self.renderer.set_ui_fonts(fonts).map_err(js_error)
    }
    pub fn is_debug_header(&self, id: &str) -> bool {
        id.parse()
            .ok()
            .and_then(mir_engine::hud::DebugWindow::from_header)
            .is_some()
    }
    pub fn retain_textures(&mut self, ids: &str) -> Result<(), JsValue> {
        self.renderer
            .retain_textures(&serde_json::from_str::<Vec<_>>(ids).map_err(js_error)?);
        Ok(())
    }
    pub fn resize(&mut self, width: u32, height: u32) {
        self.renderer.resize(width, height);
    }
    pub fn render(
        &mut self,
        scene: &str,
        view: &str,
        selected: Option<String>,
    ) -> Result<(), JsValue> {
        let scene: Scene = serde_json::from_str(scene).map_err(js_error)?;
        let view: View = serde_json::from_str(view).map_err(js_error)?;
        self.renderer
            .render(&scene, &view, selected.as_deref())
            .map_err(js_error)
    }
    pub fn pick(
        &self,
        scene: &str,
        view: &str,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
    ) -> Result<Option<String>, JsValue> {
        let scene: Scene = serde_json::from_str(scene).map_err(js_error)?;
        let view: View = serde_json::from_str(view).map_err(js_error)?;
        Ok(view.pick(&scene, x, y, width, height))
    }
    pub fn adapter_name(&self) -> String {
        self.renderer.adapter_name.clone()
    }
}
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen]
pub async fn create_viewport(canvas: web_sys::HtmlCanvasElement) -> Result<Viewport, JsValue> {
    console_error_panic_hook::set_once();
    let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor::default());
    let width = canvas.width();
    let height = canvas.height();
    let surface = instance
        .create_surface(wgpu::SurfaceTarget::Canvas(canvas))
        .map_err(js_error)?;
    Ok(Viewport {
        renderer: Renderer::new(&instance, surface, width, height)
            .await
            .map_err(js_error)?,
    })
}
#[wasm_bindgen]
pub struct PlaySession {
    runtime: Runtime,
    input: WebInput,
    frame: mir_engine::runtime::PresentationFrame,
}
#[wasm_bindgen]
impl PlaySession {
    #[wasm_bindgen(constructor)]
    pub fn new(project: &str) -> Result<Self, JsValue> {
        console_error_panic_hook::set_once();
        let project: Project = serde_json::from_str(project).map_err(js_error)?;
        Ok(Self {
            runtime: Runtime::new(&project).map_err(js_error)?,
            input: WebInput::new(project.settings.bindings),
            frame: mir_engine::runtime::PresentationFrame::default(),
        })
    }
    pub fn step(&mut self, dt: f32, input: &str) -> Result<String, JsValue> {
        self.advance(dt, input)?;
        self.frame_json()
    }
    pub fn advance(&mut self, dt: f32, input: &str) -> Result<(), JsValue> {
        let input: Input = serde_json::from_str(input).map_err(js_error)?;
        self.runtime.step(dt, input);
        Ok(())
    }
    /// Step without serializing input, resolving action names or allocating a key list per tick.
    pub fn advance_frame(&mut self, dt: f32) {
        self.runtime.step_frame(dt, &self.input.next());
    }
    /// Consume one tick's controller requests, tagged with its scene generation.
    pub fn take_rumble_requests(&mut self) -> Option<String> {
        let requests = self.runtime.take_rumble_requests();
        (!self.runtime.options.opened && requests.iter().any(Option::is_some)).then(|| {
            serde_json::to_string(&(self.runtime.scene_generation, requests))
                .expect("validated finite rumble requests")
        })
    }
    pub fn clear_input(&mut self) {
        self.input.clear();
    }
    pub fn key(&mut self, code: &str, down: bool) {
        self.input.key(code, down);
    }
    pub fn arrows(&mut self, directions: u8) {
        self.input.arrows(directions);
    }
    pub fn mouse_buttons(&mut self, buttons: u8) {
        self.input.mouse(buttons);
    }
    pub fn pointer(&mut self, x: f32, y: f32, width: f32, height: f32) {
        self.input.device.set_viewport(width, height);
        self.input.device.set_pointer(x, y);
    }
    pub fn clear_pointer(&mut self) {
        self.input.device.clear_pointer();
    }
    pub fn wheel(&mut self, x: f32, y: f32) {
        self.input.device.add_wheel(x, y);
    }
    pub fn commit_text(&mut self, text: &str) {
        self.input.device.push_text(text);
    }
    /// A web PointerEvent ID is a 32-bit integer, so no BigInt bridge is needed.
    pub fn touch(&mut self, id: u32, phase: u8, x: f32, y: f32, width: f32, height: f32) {
        use mir_engine::input::TouchPhase;
        let phase = match phase {
            0 => TouchPhase::Start,
            1 => TouchPhase::Move,
            2 => TouchPhase::End,
            3 => TouchPhase::Cancel,
            _ => return,
        };
        self.input.device.set_viewport(width, height);
        self.input.device.touch(u64::from(id), x, y, phase);
    }
    pub fn pad(&mut self, slot: usize, buttons: u32, lx: f32, ly: f32, rx: f32, ry: f32) {
        self.input.pad(
            slot,
            Some(mir_engine::input::sources::PadState {
                buttons,
                axes: [lx, ly, rx, ry],
            }),
        );
    }
    pub fn disconnect_pad(&mut self, slot: usize) {
        self.input.pad(slot, None);
    }
    pub fn click(&mut self, id: &str) {
        self.input.click(id);
    }
    pub fn frame_json(&mut self) -> Result<String, JsValue> {
        let camera = self.runtime.play_camera().unwrap_or_default();
        serde_json::to_string(self.frame.update(&self.runtime, &camera)).map_err(js_error)
    }
    pub fn play_camera(&self) -> Option<String> {
        self.runtime
            .play_camera()
            .and_then(|v| serde_json::to_string(&v).ok())
    }
    pub fn toggle_settings(&mut self) {
        self.runtime.toggle_settings();
    }
    pub fn move_debug_window(&mut self, id: &str, dx: f32, dy: f32) {
        if let Some(w) = id
            .parse()
            .ok()
            .and_then(mir_engine::hud::DebugWindow::from_header)
        {
            self.runtime.move_debug_window(w, [dx, dy]);
        }
    }
    pub fn toggle_debug(&mut self) {
        self.runtime.toggle_debug();
    }
    pub fn record_presentation(&mut self, ms: f64, frames: u32, aspect: f32) {
        self.runtime.record_presentation(ms, frames, aspect);
    }
    pub fn presentation_options(&self) -> String {
        let runtime = &self.runtime;
        let gains: std::collections::BTreeMap<_, _> = runtime
            .active_scene()
            .entities
            .iter()
            .filter_map(|e| {
                let sound = e.sound.as_ref()?;
                let distance_gain = sound.radius.map_or(1., |radius| {
                    (1. - runtime.sound_distance(e.id) / radius)
                        .clamp(0., 1.)
                        .powi(2)
                });
                Some((
                    e.id,
                    sound.volume * distance_gain * runtime.options.volume(),
                ))
            })
            .collect();
        serde_json::json!({"debug":runtime.options.windows.get(mir_engine::hud::DebugWindow::Profiler).visible,"scene":runtime.active_scene().id,"generation":runtime.scene_generation,"resolution":runtime.options.resolution,"gains":gains}).to_string()
    }
    pub fn listener_echo(&self) -> f32 {
        self.runtime.listener_echo
    }
    pub fn sound_cues(&self) -> String {
        let runtime = &self.runtime;
        serde_json::to_string(&(runtime.scene_generation, &runtime.listener_mix().cues))
            .unwrap_or_default()
    }
    pub fn diagnostics(&self) -> String {
        serde_json::to_string(&self.runtime.diagnostics).unwrap_or_default()
    }
}
