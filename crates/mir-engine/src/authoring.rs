//! Scene routing and material/animation data shared by the editor and players.
use crate::{Project, Scene, UiKind};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Additional scenes of a project and the links that move play between them.
///
/// The project's current scene is not stored in `scenes`; an empty graph means a single-scene game.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SceneGraph {
    /// Scene where play begins; `None` starts at the project's current scene.
    pub start: Option<Uuid>,
    /// Loading scene shown for half a second before `start`; requires `start` and must differ from it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_loading: Option<Uuid>,
    /// Scenes other than the project's current one; at most 63.
    pub scenes: Vec<Scene>,
    /// Directed transitions between scenes; at most 512, one per source scene and trigger.
    pub links: Vec<SceneLink>,
    /// Editor node positions in the scene graph view, keyed by scene ID; each coordinate within ±100000.
    pub positions: BTreeMap<Uuid, [f32; 2]>,
    /// Scenes that may be opened additively on top of a base scene; at most one set per
    /// base. Defaults to none. See [`crate::scene_graph`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub additive: Vec<AdditiveSet>,
}
impl SceneGraph {
    /// Returns true when the graph has no start, scenes, links, positions or additive sets.
    pub fn is_empty(&self) -> bool {
        !self.has_routing() && self.positions.is_empty()
    }

    /// Whether play needs a scene catalog. Editor canvas positions do not select a route.
    pub(crate) fn has_routing(&self) -> bool {
        self.start.is_some()
            || self.start_loading.is_some()
            || !self.scenes.is_empty()
            || !self.links.is_empty()
            || !self.additive.is_empty()
    }
}
/// Scenes that may be open additively while `base` is the primary scene. Any subset of
/// `scenes` may be open at once, so a base world reserves rows for all of them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdditiveSet {
    /// Primary scene, entered with a replacing `enter_scene`.
    pub base: Uuid,
    /// Scenes that may join the base world; distinct, not the base, at most
    /// [`crate::scene_graph::MAX_ADDITIVE_SCENES`].
    pub scenes: Vec<Uuid>,
}
/// A transition from one scene to another when its trigger fires.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SceneLink {
    /// Source scene ID.
    pub from: Uuid,
    /// Destination scene ID.
    pub to: Uuid,
    /// Event in the source scene that follows this link.
    pub trigger: Trigger,
    /// Loading scene shown for half a second before `to`; must differ from both ends. Defaults to none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loading: Option<Uuid>,
}
/// Event that follows a [`SceneLink`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    /// Any goal in the source scene is reached.
    Goal,
    /// The given UI button in the source scene is clicked; it must be a plain button, not a toggle or settings button.
    Button(Uuid),
}
impl Project {
    /// Iterates the current scene followed by the other scenes in the scene graph.
    pub fn scenes(&self) -> impl Iterator<Item = &Scene> {
        std::iter::once(&self.scene).chain(&self.flow.scenes)
    }
    /// Makes the scene with `id` current by swapping it with the current scene.
    ///
    /// Records the previous current scene as the graph start if none was set. Fails when no scene has `id`.
    pub fn select_scene(&mut self, id: Uuid) -> Result<(), String> {
        if self.scene.id == id {
            return Ok(());
        }
        let other = self
            .flow
            .scenes
            .iter_mut()
            .find(|s| s.id == id)
            .ok_or("Scene not found")?;
        self.flow.start.get_or_insert(self.scene.id);
        std::mem::swap(other, &mut self.scene);
        Ok(())
    }
    pub(crate) fn validate_flow(&self) -> Result<(), String> {
        if self.flow.is_empty() {
            return Ok(());
        }
        if self.flow.scenes.len() > 63
            || self.flow.links.len() > 512
            || serde_json::to_vec_pretty(&self.flow)
                .map_err(|e| e.to_string())?
                .len()
                > 8 * 1024 * 1024
        {
            return Err("Scene graph capacity exceeded".into());
        }
        let ids: BTreeSet<_> = self.scenes().map(|s| s.id).collect();
        if self.scenes().any(|s| {
            s.id.is_nil()
                || s.name.trim().is_empty()
                || s.name.len() > 128
                || s.name.chars().any(char::is_control)
        }) || ids.len() != 1 + self.flow.scenes.len()
            || self.flow.start_loading.is_some_and(|id| {
                !ids.contains(&id) || self.flow.start.is_none() || self.flow.start == Some(id)
            })
            || self.flow.start.is_some_and(|id| !ids.contains(&id))
            || self.flow.positions.iter().any(|(id, p)| {
                !ids.contains(id) || p.iter().any(|v| !v.is_finite() || v.abs() > 100000.)
            })
        {
            return Err("Invalid scene IDs, start or node position".into());
        }
        let mut exits = BTreeSet::new();
        for l in &self.flow.links {
            let source = self
                .scenes()
                .find(|s| s.id == l.from)
                .ok_or("Unknown source scene")?;
            if !ids.contains(&l.to)
                || l.loading
                    .is_some_and(|id| !ids.contains(&id) || id == l.to || id == l.from)
                || !exits.insert((l.from, l.trigger))
            {
                return Err("Invalid or ambiguous scene link".into());
            }
            if let Trigger::Button(id) = l.trigger
                && !source.entities.iter().any(|e| {
                    e.id == id
                        && e.ui.as_ref().is_some_and(|u| {
                            u.kind == UiKind::Button
                                && u.toggle_effect.is_none()
                                && !u.settings_button
                        })
                })
            {
                return Err("Scene link requires a button in its source scene".into());
            }
        }
        Ok(())
    }
}
/// A sprite animation, either uniform frames at a fixed rate or timed exposures.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrameClip {
    /// Texture IDs played at `fps`; 1-256 registered textures, empty when exposures are used.
    pub frames: Vec<Uuid>,
    /// Playback rate of `frames` in frames per second, 0.25-120.
    pub fps: f32,
    /// Whether playback wraps to the start instead of holding the last frame.
    pub looping: bool,
    /// Timed exposures on the 60 Hz tick timeline; when present they replace `frames`. Defaults to empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exposures_v1: Vec<FrameExposure>,
}

/// A separately editable occurrence of an original PNG on a 60 Hz timeline.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrameExposure {
    /// Unique nonzero ID of this exposure within its clip.
    pub id: Uuid,
    /// Registered texture shown during the exposure.
    pub texture: Uuid,
    /// Duration in 60 Hz ticks, 1-3600.
    pub ticks: u16,
    /// Original PNG canvas coordinates, from the top-left edge.
    pub pivot: [f32; 2],
    /// Crop and sockets in the original PNG; empty by default.
    #[serde(default, skip_serializing_if = "ExposureGeometry::is_empty")]
    pub geometry: ExposureGeometry,
    /// Canonical name of a fieldless user event broadcast on entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
    /// Optional authored gameplay intent for this frame; none by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent: Option<crate::frame_intent::FrameIntent>,
}

/// A crop rectangle and named attachment points in the original PNG canvas.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExposureGeometry {
    /// Top-left X and Y, followed by width and height in pixels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trim: Option<[u32; 4]>,
    /// Named points in original PNG pixels; at most 32, names of 1-40 ASCII letters, digits, `_` or `-`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sockets: BTreeMap<String, [f32; 2]>,
}

impl ExposureGeometry {
    /// Returns true when there is no trim and no socket.
    pub fn is_empty(&self) -> bool {
        self.trim.is_none() && self.sockets.is_empty()
    }

    fn validate(&self, width: u32, height: u32) -> Result<(), String> {
        if let Some([x, y, w, h]) = self.trim
            && (w == 0 || h == 0 || x.checked_add(w).is_none_or(|end| end > width)
                || y.checked_add(h).is_none_or(|end| end > height))
        {
            return Err("Exposure trim must be a nonempty rectangle inside the original PNG".into());
        }
        if self.sockets.len() > 32 || self.sockets.iter().any(|(name, [x, y])| {
            name.is_empty() || name.len() > 40
                || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
                || !(0.0..=width as f32).contains(x) || !(0.0..=height as f32).contains(y)
        }) {
            return Err("Use at most 32 named sockets inside the original PNG".into());
        }
        Ok(())
    }
}

impl FrameExposure {
    /// Longest exposure in ticks (60 seconds at 60 Hz).
    pub const MAX_TICKS: u16 = 3600;

    /// Creates an exposure with a fresh ID and the pivot at the center of a `pixels` canvas.
    pub fn new(texture: Uuid, ticks: u16, pixels: [u32; 2]) -> Self {
        Self {
            id: Uuid::new_v4(),
            texture,
            ticks,
            pivot: pixels.map(|size| size as f32 / 2.),
            geometry: ExposureGeometry::default(),
            event: None,
            intent: None,
        }
    }
}

impl Default for FrameClip {
    fn default() -> Self {
        Self {
            frames: Vec::new(),
            fps: 8.,
            looping: true,
            exposures_v1: Vec::new(),
        }
    }
}
impl FrameClip {
    /// Duration of one exposure tick in seconds.
    pub const EXPOSURE_TICK_SECONDS: f32 = 1. / 60.;
    /// Most frames or exposures a clip may hold.
    pub const MAX_FRAMES: usize = 256;

    /// Returns true when any exposure has a trim or sockets.
    pub fn has_exposure_geometry(&self) -> bool {
        self.exposures_v1.iter().any(|key| !key.geometry.is_empty())
    }

    /// Number of uniform frames plus exposures.
    pub fn len(&self) -> usize {
        self.frames.len() + self.exposures_v1.len()
    }

    /// Returns true when the clip has no frames and no exposures.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Iterates the texture IDs of all frames and exposures, in order.
    pub fn textures(&self) -> impl Iterator<Item = Uuid> + '_ {
        self.frames
            .iter()
            .copied()
            .chain(self.exposures_v1.iter().map(|key| key.texture))
    }

    /// Total exposure duration in ticks.
    pub fn exposure_ticks(&self) -> u32 {
        self.exposures_v1.iter().map(|key| u32::from(key.ticks)).sum()
    }

    /// Returns the exposure shown at `tick`, wrapping when looping and holding the last one otherwise.
    ///
    /// Returns `None` when the clip has no exposure ticks.
    pub fn exposure_at(&self, tick: u64) -> Option<&FrameExposure> {
        let length = u64::from(self.exposure_ticks());
        let last = length.checked_sub(1)?;
        let mut remaining = if self.looping {
            tick % length
        } else {
            tick.min(last)
        };
        self.exposures_v1.iter().find(|key| {
            let ticks = u64::from(key.ticks);
            if remaining < ticks {
                return true;
            }
            remaining -= ticks;
            false
        })
    }

    /// Returns the texture shown `seconds` after the clip starts, using exposures when present.
    pub fn frame(&self, seconds: f32) -> Option<Uuid> {
        if !self.exposures_v1.is_empty() {
            let tick = (f64::from(seconds) / f64::from(Self::EXPOSURE_TICK_SECONDS)) as u64;
            return self.exposure_at(tick).map(|key| key.texture);
        }
        if self.frames.is_empty() {
            return None;
        }
        let tick = (seconds.max(0.) * self.fps).floor() as usize;
        self.frames
            .get(if self.looping {
                tick % self.frames.len()
            } else {
                tick.min(self.frames.len() - 1)
            })
            .copied()
    }
    /// Checks frame counts, rates, exposure durations, pivots and geometry against the project's textures.
    pub fn validate(&self, project: &Project) -> Result<(), String> {
        if !self.exposures_v1.is_empty() {
            if !self.frames.is_empty() || self.exposures_v1.len() > Self::MAX_FRAMES {
                return Err("A timed clip needs 1-256 exposures and no uniform FPS frames".into());
            }
            let mut ids = BTreeSet::new();
            for key in &self.exposures_v1 {
                let image = project
                    .textures
                    .get(&key.texture)
                    .ok_or("Unknown exposure PNG")?;
                if key.id.is_nil() || !ids.insert(key.id) {
                    return Err("Exposure keys must have unique nonzero IDs".into());
                }
                if !(1..=FrameExposure::MAX_TICKS).contains(&key.ticks) {
                    return Err("Exposure duration must be 1-3600 ticks".into());
                }
                if !(0.0..=image.width as f32).contains(&key.pivot[0])
                    || !(0.0..=image.height as f32).contains(&key.pivot[1])
                {
                    return Err("Exposure pivot must be inside the original PNG canvas".into());
                }
                if let Some(name) = &key.event
                    && !project.events.get(name).is_some_and(|event| event.fields.is_empty())
                {
                    return Err(format!("Exposure requires a declared fieldless event: {name}"));
                }
                key.geometry.validate(image.width, image.height)?;
                if let Some(intent) = &key.intent {
                    intent.validate(key, [image.width, image.height])?;
                }
            }
            return Ok(());
        }
        if self.frames.is_empty()
            || self.frames.len() > Self::MAX_FRAMES
            || !(0.25..=120.).contains(&self.fps)
            || self
                .frames
                .iter()
                .any(|id| !project.textures.contains_key(id))
        {
            return Err("Animation needs 1-256 registered frames and 0.25-120 fps".into());
        }
        Ok(())
    }
}
/// Lighting model of a 2D material.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Shader2D {
    /// Microfacet response to scene lights (the default).
    #[default]
    Standard,
    /// Like `Standard` with each lamp's intensity quantized to quarter steps.
    Toon,
    /// Base color plus emission, ignoring scene lights.
    Unlit,
}
/// Surface parameters for lit 2D drawing; every field is optional in files and defaults as in [`Default`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Material2D {
    /// Lighting model; defaults to `Standard`.
    pub shader: Shader2D,
    /// Surface roughness, 0-1; defaults to 0.55.
    pub roughness: f32,
    /// Metalness, 0-1; defaults to 0.
    pub metallic: f32,
    /// Emission strength as a multiple of the base color, 0-8; defaults to 0.
    pub emission: f32,
    /// Linear RGB multipliers for roughness, metallic and emission.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parameter_map: Option<Uuid>,
    /// Tangent-space normal map encoded in raw RGB, with +X right, +Y up and +Z toward the viewer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub normal_map: Option<Uuid>,
    /// Tangent normal XY strength, 0-4; defaults to 1 (authored normal).
    #[serde(skip_serializing_if = "Material2D::default_strength")]
    pub normal_strength: f32,
    /// Linear red-channel relief height, from zero to the authored world-unit strength.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height_map: Option<Uuid>,
    /// Maximum relief height in world units, 0-4; defaults to 1.
    #[serde(skip_serializing_if = "Material2D::default_strength")]
    pub height_strength: f32,
    /// Optional additional color texture sampled in original-image UV by WGSL v2.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra_texture: Option<Uuid>,
    /// Four finite user shader parameters in [-1024, 1024], defaulting to zero.
    #[serde(skip_serializing_if = "Material2D::default_parameters")]
    pub user_parameters: [f32; 4],
}
impl Material2D {
    fn default_parameters(parameters: &[f32; 4]) -> bool { *parameters == [0.; 4] }
    fn default_strength(value: &f32) -> bool { *value == 1. }

    /// Legacy parameter, normal and extra texture slots (stable ordering).
    pub fn maps(self) -> [Option<Uuid>; 3] {
        [self.parameter_map, self.normal_map, self.extra_texture]
    }

    /// All additional texture slots, including the relief height map.
    pub fn all_maps(self) -> [Option<Uuid>; 4] {
        [self.parameter_map, self.normal_map, self.extra_texture, self.height_map]
    }

    /// Whether the material needs the relief-capable player profile.
    pub fn uses_relief(self) -> bool {
        self.height_map.is_some() || self.normal_strength != 1. || self.height_strength != 1.
    }

    /// Whether the new material inputs differ from the legacy defaults.
    pub fn uses_extended_inputs(self) -> bool {
        self.normal_map.is_some() || self.extra_texture.is_some() || self.uses_relief()
            || !Self::default_parameters(&self.user_parameters)
    }

    /// Whether material user values fit the portable input range.
    pub fn valid_parameters(self) -> bool {
        self.user_parameters.iter().all(|v| (-1024. ..=1024.).contains(v))
            && (0. ..=4.).contains(&self.normal_strength) && (0. ..=4.).contains(&self.height_strength)
    }
}
impl Default for Material2D {
    fn default() -> Self {
        Self {
            shader: Shader2D::Standard,
            roughness: 0.55,
            metallic: 0.,
            emission: 0.,
            parameter_map: None,
            normal_map: None,
            normal_strength: 1.,
            height_map: None,
            height_strength: 1.,
            extra_texture: None,
            user_parameters: [0.; 4],
        }
    }
}

/// Player-facing settings panel state kept by the runtime during play.
#[derive(Clone, Debug, Default)]
pub struct GameOptions {
    /// Whether the settings panel is open.
    pub opened: bool,
    /// Language used for in-game text.
    pub language: crate::localization::GameLanguage,
    /// Whether collision wireframes are drawn.
    pub debug: bool,
    /// Visibility of the debug log and profiler windows.
    pub windows: crate::hud::DebugWindows,
    previous_debug: Option<[bool; 3]>,
    /// Volume in quarter steps, 0-4; `None` means full volume.
    pub volume_step: Option<u8>,
    hide_volume: bool,
    /// Chosen window size in pixels (960x540, 1280x720 or 1920x1080); `None` means automatic.
    pub resolution: Option<[u32; 2]>,
    /// Player overrides for GI, AO, bloom and FXAA, in that order; `None` keeps the scene setting.
    pub effects: [Option<bool>; 4],
}

/// Graphics API section that a native player adds to the settings panel.
#[derive(Clone, Copy)]
pub struct GraphicsApiPanel {
    /// Label of the graphics API in use.
    pub current: &'static str,
    /// Label of the graphics API saved for the next launch.
    pub next_launch: &'static str,
    /// Selectable APIs as button ID and label; `None` for unsupported ones.
    pub choices: [Option<(Uuid, &'static str)>; 4],
    /// Button ID of the saved choice, drawn as selected.
    pub selected: Uuid,
    /// Whether saving the last choice failed, which replaces the next-launch line with an error.
    pub save_failed: bool,
}

impl GameOptions {
    pub(crate) fn with_language(language: crate::localization::GameLanguage) -> Self {
        Self { language, ..Default::default() }
    }

    /// Most UI entities the settings panel adds to a scene, excluding the graphics API section; used to size render buffers.
    pub const PANEL_ELEMENTS: usize = 12 + 2 * cfg!(feature = "post-fx") as usize;
    pub(crate) const GRAPHICS_API_ELEMENTS: usize = 6;
    /// Returns true when wireframes or any debug window are visible.
    pub fn any_debug(&self) -> bool {
        self.debug || self.windows.visible()
    }
    pub(crate) fn toggle_debug(&mut self) {
        use crate::hud::DebugWindow::{Log, Profiler};
        let state = [
            self.debug,
            self.windows.get(Log).visible,
            self.windows.get(Profiler).visible,
        ];
        let next = if self.any_debug() {
            self.previous_debug = Some(state);
            [false; 3]
        } else {
            self.previous_debug.take().unwrap_or([true; 3])
        };
        self.debug = next[0];
        self.windows.set_visible(Log, next[1]);
        self.windows.set_visible(Profiler, next[2]);
    }
    /// Keep the audio control out of settings for native players built without audio.
    pub fn set_audio_available(&mut self, available: bool) {
        self.hide_volume = !available;
    }

    fn supports_control(&self, index: u8) -> bool {
        match index {
            3 => !self.hide_volume,
            7 | 8 => cfg!(feature = "post-fx"),
            _ => true,
        }
    }

    /// Volume as a gain from 0 to 1.
    pub fn volume(&self) -> f32 {
        self.volume_step.unwrap_or(4) as f32 / 4.
    }
    /// Iterates settings control IDs in keyboard and gamepad focus order; empty while the panel is closed.
    pub fn focus_order(&self) -> impl Iterator<Item = Uuid> + '_ {
        [0, 1, 4, 3, 5, 6, 7, 8, 2, 11, 12]
            .into_iter()
            .filter(|&index| self.opened && self.supports_control(index))
            .map(Self::id)
    }
    fn id(index: u8) -> Uuid {
        Uuid::from_u128(0xa55e_5182_a385_45c3_a741_0000_0000_0000 + u128::from(index))
    }
    pub(crate) fn activate(
        &mut self,
        scene: &Scene,
        click: Option<Uuid>,
        graphics: &mut crate::effects::Graphics2D,
    ) -> bool {
        use crate::hud::DebugWindow;
        let Some(clicked) = click else { return false };
        if let Some(w) = DebugWindow::from_fold(clicked) {
            if self.windows.get(w).visible {
                self.windows.fold(w);
            }
            return true;
        }
        if scene
            .entities
            .iter()
            .any(|e| e.id == clicked && e.ui.as_ref().is_some_and(|u| u.settings_button))
        {
            self.opened = !self.opened;
            return true;
        }
        if !self.opened {
            return false;
        }
        if let Some(index) = (0..9)
            .chain([11, 12])
            .find(|&i| Self::id(i) == clicked && self.supports_control(i))
        {
            match index {
                0 => self.opened = false,
                1 => self.language = self.language.next(),
                2 => self.debug = !self.debug,
                11 | 12 => {
                    let w = if index == 11 {
                        DebugWindow::Log
                    } else {
                        DebugWindow::Profiler
                    };
                    self.windows.set_visible(w, !self.windows.get(w).visible);
                }
                3 => self.volume_step = Some((self.volume_step.unwrap_or(4) + 1) % 5),
                4 => {
                    let sizes = [[960, 540], [1280, 720], [1920, 1080]];
                    let next = self
                        .resolution
                        .and_then(|s| sizes.iter().position(|v| *v == s))
                        .map_or(0, |i| (i + 1) % 3);
                    self.resolution = Some(sizes[next]);
                }
                5..=8 => {
                    let flag = match index {
                        5 => &mut graphics.gi,
                        6 => &mut graphics.ao,
                        7 => &mut graphics.bloom,
                        _ => &mut graphics.aa,
                    };
                    *flag = !*flag;
                    self.effects[index as usize - 5] = Some(*flag);
                }
                _ => {}
            }
            return true;
        }
        false
    }
    pub(crate) fn overlay(
        &self,
        scene: &mut Scene,
        screen: &crate::hud::Screen,
        hints: &[String; 3],
        graphics_api: Option<GraphicsApiPanel>,
    ) {
        use crate::hud::{DebugWindow, MARGIN};
        for gear in scene
            .entities
            .iter_mut()
            .filter(|e| e.ui.as_ref().is_some_and(|u| u.is_settings_gear()))
        {
            screen.place(
                gear,
                [-5. * screen.aspect + MARGIN + 0.38, 5. - MARGIN - 0.38],
                [0.76, 0.76],
                895.,
            );
        }
        if !self.opened {
            return;
        }
        let text = |ko: &str, en: &str, ja: &str| self.language.text(ko, en, ja).to_owned();
        let on_off = |value| {
            if value {
                text("켬", "On", "オン")
            } else {
                text("끔", "Off", "オフ")
            }
        };
        let width = (screen.aspect * 10. - 0.28).clamp(
            0.45,
            if graphics_api.is_some() { 7.6 } else { 6.1 },
        );
        let inner = width * 0.90;
        let half = inner * 0.485;
        let side = inner * 0.2575;
        let offset = if graphics_api.is_some() { 0.85 } else { 0. };
        let choices = graphics_api.map_or(0, |api| api.choices.iter().flatten().count());
        let columns = choices.clamp(1, if inner >= 5.6 { 3 } else { 2 });
        let last_row = choices.saturating_sub(1) / columns;
        let status_y = -3.68 - last_row as f32 * 0.66;
        let (panel_y, panel_height) = if graphics_api.is_some() {
            let top = 4.32;
            let bottom = status_y - 0.37;
            ((top + bottom) / 2., top - bottom)
        } else {
            (0., 6.94)
        };
        let mut add = |index, kind, caption, x, y, w, h, color| {
            let layer = if kind == UiKind::Panel { 900. } else { 902. };
            let y = if kind == UiKind::Panel { y } else { y + offset };
            scene.entities.push(screen.control(
                Self::id(index),
                kind,
                caption,
                [x, y, layer],
                [w, h],
                color,
            ));
        };
        let ink = [0.93, 0.96, 0.98, 1.];
        add(
            9,
            UiKind::Panel,
            String::new(),
            0.,
            panel_y,
            width,
            panel_height,
            [0.06, 0.075, 0.095, 0.90],
        );
        add(
            10,
            UiKind::Label,
            text("설정", "Settings", "設定"),
            -inner * 0.32,
            2.95,
            inner * 0.36,
            0.56,
            ink,
        );
        add(
            13,
            UiKind::Label,
            hints[self.language as usize].clone(),
            0.,
            2.26,
            inner,
            0.41,
            ink,
        );
        let mut button = |id, caption, x, y, w| {
            add(
                id,
                UiKind::Button,
                caption,
                x,
                y,
                w,
                0.60,
                [0.16, 0.19, 0.22, 0.96],
            )
        };
        button(0, text("닫기", "Close", "閉じる"), inner * 0.36, 2.95, inner * 0.28);
        button(
            1,
            text("언어: 한국어", "Language: English", "言語：日本語"),
            -side,
            1.60,
            half,
        );
        let resolution = self
            .resolution
            .map_or_else(|| text("자동", "Auto", "自動"), |[w, h]| format!("{w}×{h}"));
        button(
            4,
            format!("{}: {resolution}", text("해상도", "Resolution", "解像度")),
            side,
            1.60,
            half,
        );
        if self.supports_control(3) {
            button(
                3,
                format!(
                    "{}: {}%",
                    text("게임 볼륨", "Volume", "音量"),
                    self.volume_step.unwrap_or(4) * 25
                ),
                0.,
                0.96,
                inner,
            );
        }
        for (i, (name, on)) in [
            ("GI", scene.graphics.gi),
            ("AO", scene.graphics.ao),
            ("Bloom", scene.graphics.bloom),
            ("FXAA", scene.graphics.aa),
        ]
        .into_iter()
        .enumerate()
        {
            let index = 5 + i as u8;
            if !self.supports_control(index) {
                continue;
            }
            button(
                index,
                format!("{name}: {}", on_off(on)),
                if i % 2 == 0 { -side } else { side },
                0.17 - (i / 2) as f32 * 0.64,
                half,
            );
        }
        for (id, ko, en, ja, on, y) in [
            (
                2,
                "충돌 와이어프레임",
                "Collision wireframe",
                "衝突判定を表示",
                self.debug,
                -1.30,
            ),
            (
                11,
                "디버그 로그 보기",
                "Show debug log",
                "デバッグログを表示",
                self.windows.get(DebugWindow::Log).visible,
                -1.98,
            ),
            (
                12,
                "프로파일러 보기",
                "Show profiler",
                "プロファイラーを表示",
                self.windows.get(DebugWindow::Profiler).visible,
                -2.66,
            ),
        ] {
            button(
                id,
                format!("{}: {}", text(ko, en, ja), on_off(on)),
                0.,
                y,
                inner,
            );
        }
        if let Some(api) = graphics_api {
            let title = self.language.text("그래픽 API: 현재", "Graphics API: Active", "グラフィックスAPI：現在");
            scene.entities.push(screen.control(
                Self::id(14),
                UiKind::Label,
                format!("{title} {}", api.current),
                [0., -2.41, 902.],
                [inner, 0.42],
                ink,
            ));
            let step = inner / columns as f32;
            for (index, (id, label)) in api.choices.into_iter().flatten().enumerate() {
                let row = index / columns;
                let columns_in_row = (choices - row * columns).min(columns);
                let x = (index % columns) as f32 - (columns_in_row - 1) as f32 / 2.;
                let selected = id == api.selected;
                let caption = if selected { format!("● {label}") } else { label.to_owned() };
                let color = if selected {
                    [0.12, 0.35, 0.28, 0.98]
                } else {
                    [0.16, 0.19, 0.22, 0.96]
                };
                scene.entities.push(screen.control(
                    id,
                    UiKind::Button,
                    caption,
                    [x * step, -3.03 - row as f32 * 0.66, 902.],
                    [step * 0.96, 0.60],
                    color,
                ));
            }
            let (status, color) = if api.save_failed {
                (
                    text("그래픽 API 설정을 저장하지 못했습니다", "Could not save the graphics API",
                         "グラフィックスAPIを保存できませんでした"),
                    [1., 0.72, 0.58, 1.],
                )
            } else {
                let caption = self.language.text("다음 실행", "Next launch", "次回起動");
                (format!("{caption}: {}", api.next_launch), ink)
            };
            scene.entities.push(screen.control(
                Self::id(15),
                UiKind::Label,
                status,
                [0., status_y, 902.],
                [inner, 0.45],
                color,
            ));
        }
    }
}

/// Creates a project with a title scene, a loading scene and a main platformer scene.
///
/// The title's start button leads to the main scene through the loading scene, and the title and main scenes have settings buttons.
pub fn title_project(name: String) -> Result<Project, String> {
    let mut p = Project::new(name.clone(), "platformer-2d")?;
    p.scene.name = "Main".into();
    let settings = |position| {
        let mut e = crate::Entity::ui_control(UiKind::Button, position);
        e.name = "Settings".into();
        e.ui.as_mut().unwrap().settings_button = true;
        e.ui.as_mut().unwrap().caption = "설정".into();
        e
    };
    p.scene.entities.push(settings([4., 3., 0.8]));
    let main = p.scene.id;
    let mut title = Project::new(name.clone(), "empty")?.scene;
    title.name = "Title".into();
    let mut heading = crate::Entity::ui_control(UiKind::Label, [0., 1.3, 0.2]);
    heading.ui.as_mut().unwrap().caption = name;
    let mut play = crate::Entity::ui_control(UiKind::Button, [0., 0., 0.2]);
    play.name = "Start game".into();
    play.ui.as_mut().unwrap().caption = "게임 시작".into();
    play.ui.as_mut().unwrap().english = Some("Start game".into());
    let trigger = Trigger::Button(play.id);
    title.entities = vec![heading, play, settings([0., -1., 0.2])];
    let mut loading = Project::new("Loading".into(), "empty")?.scene;
    loading.name = "Loading".into();
    let mut caption = crate::Entity::ui_control(UiKind::Label, [0., 0., 0.2]);
    caption.ui.as_mut().unwrap().caption = "불러오는 중…".into();
    caption.ui.as_mut().unwrap().english = Some("Loading…".into());
    loading.entities.push(caption);
    p.flow.start = Some(title.id);
    p.flow.links.push(SceneLink {
        from: title.id,
        to: main,
        trigger,
        loading: Some(loading.id),
    });
    p.flow.scenes.extend([title, loading]);
    p.select_scene(p.flow.start.unwrap())?;
    p.validate()?;
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{Input, Runtime};
    fn tick(rt: &mut Runtime, click: Option<Uuid>) {
        rt.step(
            1. / 60.,
            Input {
                clicked_button: click,
                ..Default::default()
            },
        );
    }
    #[test]
    fn settings_panel_keeps_game_input_physics_and_tiles_alive() {
        let mut p = Project::new("Live panel".into(), "platformer-2d").unwrap();
        let mut settings = crate::Entity::ui_control(UiKind::Button, [0., 2., 0.4]);
        let id = settings.id;
        settings.ui.as_mut().unwrap().settings_button = true;
        p.scene.entities.push(settings);
        let mut rt = Runtime::new(&p).unwrap();
        tick(&mut rt, Some(id));
        let x = rt.snapshot().entities[0].transform.position[0];
        for _ in 0..12 {
            rt.step(
                1. / 60.,
                Input {
                    move_x: 1.,
                    ..Default::default()
                },
            );
        }
        assert!(rt.options.opened);
        assert!(rt.snapshot().entities[0].transform.position[0] > x + 0.1);
        let overlay = rt.presentation_snapshot();
        assert_eq!(overlay.tiles, rt.active_scene().tiles);
        let panel = overlay
            .entities
            .iter()
            .find(|e| e.ui.as_ref().is_some_and(|u| u.kind == UiKind::Panel))
            .unwrap();
        assert!(panel.visual.as_ref().unwrap().size[1] < rt.play_camera().unwrap_or_default().zoom * 1.5);
        tick(&mut rt, Some(GameOptions::id(0)));
        assert!(!rt.options.opened);
        assert_eq!(
            rt.snapshot().entities.len(),
            rt.presentation_snapshot().entities.len()
        );
    }

    #[test]
    fn title_settings_loading_main_run_from_start_independently_of_open_scene() {
        let mut p = title_project("Flow".into()).unwrap();
        let l = p.flow.links[0].clone();
        let Trigger::Button(start) = l.trigger else {
            panic!()
        };
        let settings = p
            .scene
            .entities
            .iter()
            .find(|e| e.ui.as_ref().is_some_and(|u| u.settings_button))
            .unwrap()
            .id;
        p.select_scene(l.to).unwrap();
        let mut rt = Runtime::new(&p).unwrap();
        assert_eq!(rt.active_scene().id, l.from);
        tick(&mut rt, Some(settings));
        assert!(rt.options.opened);
        let modal = rt.presentation_snapshot();
        assert_eq!(
            modal.entities.len(),
            rt.active_scene().entities.len() + GameOptions::PANEL_ELEMENTS
        );
        assert!(modal.entities.iter().any(|e| {
            e.ui.as_ref().is_some_and(|u| u.kind == UiKind::Panel)
                && e.visual
                    .as_ref()
                    .is_some_and(|v| v.color[3] > 0. && v.color[3] < 1.)
        }));
        tick(&mut rt, None);
        assert_eq!(rt.active_scene().id, l.from);
        let before = rt.snapshot().graphics;
        for index in 1..=8 {
            tick(&mut rt, Some(GameOptions::id(index)));
        }
        assert_eq!(rt.options.language, crate::localization::GameLanguage::English);
        assert!(rt.options.debug);
        assert_eq!(rt.options.volume(), 0.);
        assert_eq!(rt.options.resolution, Some([960, 540]));
        assert!(
            rt.presentation_snapshot()
                .entities
                .iter()
                .any(|e| e.ui.as_ref().is_some_and(|u| u.caption == "Close"))
        );
        tick(&mut rt, Some(GameOptions::id(0)));
        assert!(!rt.options.opened);
        tick(&mut rt, Some(start));
        assert_eq!(rt.active_scene().id, l.loading.unwrap());
        assert_eq!(
            rt.snapshot()
                .entities
                .iter()
                .filter_map(|e| e.ui.as_ref())
                .next()
                .unwrap()
                .caption,
            "Loading…"
        );
        for _ in 0..29 {
            tick(&mut rt, None);
        }
        assert_eq!(rt.active_scene().id, l.loading.unwrap());
        for _ in 0..3 {
            tick(&mut rt, None);
        }
        assert_eq!(rt.active_scene().id, l.to);
        assert_eq!(rt.scene_generation, 2);
        let after = rt.snapshot().graphics;
        assert_eq!(
            [after.gi, after.ao, after.bloom, after.aa],
            [
                !before.gi,
                !before.ao,
                before.bloom ^ cfg!(feature = "post-fx"),
                before.aa ^ cfg!(feature = "post-fx"),
            ]
        );
        assert_eq!(rt.options.volume(), 0.);
        assert!(rt.diagnostics.is_empty());
    }
    #[test]
    fn start_edge_can_display_a_loading_scene_before_title() {
        let mut p = title_project("Start".into()).unwrap();
        p.flow.start_loading = p.flow.links[0].loading;
        let mut rt = Runtime::new(&p).unwrap();
        assert_eq!(Some(rt.active_scene().id), p.flow.start_loading);
        for _ in 0..32 {
            tick(&mut rt, None);
        }
        assert_eq!(Some(rt.active_scene().id), p.flow.start);
    }
    #[test]
    fn graph_rejects_dangling_or_ambiguous_connections() {
        let original = title_project("Graph".into()).unwrap();
        let mut p = original.clone();
        let link = &mut p.flow.links[0];
        link.loading = Some(link.from);
        assert!(p.validate().is_err());
        let mut p = original.clone();
        p.flow.links.push(p.flow.links[0].clone());
        assert!(p.validate().is_err());
        let mut p = original;
        p.flow.links[0].trigger = Trigger::Button(Uuid::new_v4());
        assert!(p.validate().is_err());
    }
    #[test]
    fn sprite_and_map_follow_the_same_clock_and_keep_authored_frames() {
        let mut p = Project::new("Animation".into(), "empty").unwrap();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        for id in [a, b] {
            p.textures.insert(
                id,
                crate::texture::TextureAsset {
                    folder: None,
                    name: id.to_string(),
                    sha256: "0".repeat(64),
                    width: 2,
                    height: 1,
                },
            );
        }
        let clip = FrameClip {
            frames: vec![a, b],
            fps: 10.,
            looping: true,
            ..Default::default()
        };
        let mut e = crate::Entity::sprite("Wave", [0.; 3], [1.; 3], [1.; 4]);
        e.visual.as_mut().unwrap().animation = Some(clip.clone());
        p.scene.entities.push(e);
        p.scene.tile_clips.insert(a, clip.clone());
        let region = Some(crate::texture::TextureRegion { x: 1, y: 0, width: 1, height: 1 });
        p.scene.tiles.push(crate::tilemap::Tile {
            cell: [0, 0],
            layer: crate::tilemap::Layer::Ground,
            texture: Some(a),
            region,
        });
        let mut rt = Runtime::new(&p).unwrap();
        for _ in 0..7 {
            tick(&mut rt, None);
        }
        let frame = rt.snapshot();
        assert_eq!(frame.entities[0].visual.as_ref().unwrap().texture, Some(b));
        assert_eq!(frame.tiles[0].texture, Some(b));
        assert_eq!(frame.tiles[0].region, region);
        assert_eq!(p.scene.tiles[0].texture, Some(a));
        p.textures.get_mut(&b).unwrap().width = 1;
        assert!(p.validate().is_err(), "the second tile frame must fit the same region");
        p.scene.tiles[0].region = None;
        p.validate().unwrap();
        assert_eq!(clip.frame(0.21), Some(a));
        assert_eq!(
            FrameClip {
                looping: false,
                ..clip
            }
            .frame(0.21),
            Some(b)
        );
    }
    #[test]
    fn parallel_beam_shadows_follow_parallel_rays() {
        let mut p = Project::new("Beam".into(), "empty").unwrap();
        let mut light = crate::Entity::empty("Strip", [0., 3., 0.]);
        light.light = Some(crate::effects::Light2D {
            radius: 8.,
            parallel_width: Some(4.),
            ..Default::default()
        });
        let mut wall = crate::Entity::sprite("Blocker", [0.5, 1., 0.], [0.25, 0.4, 1.], [1.; 4]);
        wall.body = Some(crate::Body::default());
        p.scene.entities = vec![light, wall];
        let map = &crate::effects::shadow_maps(&p.scene)[0];
        let at = |x, y| map.illumination(glam::vec2(x, y));
        assert!(
            at(0.5, -2.) < 0.03 && at(-0.5, -2.) > 0.2 && at(0.5, 2.) > 0.2 && at(2.5, 1.) == 0.
        );
    }
}
