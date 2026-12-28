//! Camera projection and scene picking shared by editor and player renderers.
use crate::{Scene, Shape};
use glam::{Mat4, Vec2, Vec3};
use serde::{Deserialize, Serialize};

/// A legacy scene camera that follows the player controller; used only when the scene has
/// no entity camera.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlayerCamera2D {
    /// Half the visible height in world units, 0.2 to 500.
    pub zoom: f32,
}

/// Projection-independent, optional processing of the world image before HUD composition.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CameraEffects {
    /// Manual exposure compensation, from -16 to +16 EV.
    pub exposure_ev: f32,
    /// Independent linear red, green and blue gains, each from 0 to 16.
    pub gain_rgb: [f32; 3],
    /// Gaussian blur radius in render pixels, from 0 (off) to 32.
    pub blur_radius: u32,
}

impl Default for CameraEffects {
    fn default() -> Self {
        Self { exposure_ev: 0., gain_rgb: [1.; 3], blur_radius: 0 }
    }
}

impl CameraEffects {
    /// Whether no additional image processing is required.
    pub fn is_neutral(&self) -> bool { *self == Self::default() }

    /// Number of full-resolution passes used by the color and blur effects.
    pub fn pass_count(&self) -> u32 {
        if self.blur_radius > 0 { 2 } else { u32::from(!self.is_neutral()) }
    }

    /// Check the finite, bounded parameters shared by authoring, runtime and shaders.
    pub fn validate(&self) -> Result<(), &'static str> {
        if !(-16. ..=16.).contains(&self.exposure_ev)
            || !self.gain_rgb.iter().all(|gain| (0. ..=16.).contains(gain))
            || self.blur_radius > 32
        {
            return Err("Camera effects require exposure -16..=16 EV, RGB gain 0..=16 and blur radius 0..=32 pixels");
        }
        Ok(())
    }

    /// Combined linear RGB multiplier; alpha is not affected by exposure or gain.
    pub fn color_multiplier(&self) -> [f32; 3] {
        let exposure = self.exposure_ev.exp2();
        self.gain_rgb.map(|gain| gain * exposure)
    }
}

/// An authored game camera. A camera without a target uses its own world transform.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Camera2D {
    /// Entity to follow, another entity in the same scene; defaults to none.
    pub target: Option<uuid::Uuid>,
    /// Multiplier on how quickly the camera catches up with its target, 0 to 100, where 0
    /// holds the starting view; defaults to 1. Ignored without a target.
    pub follow_speed: f32,
    /// Half the visible height in world units, 0.2 to 500; defaults to 6.
    pub zoom: f32,
    /// Whether this camera is chosen over the scene's other cameras; defaults to `false`.
    pub primary: bool,
    /// Optional framing controls; the neutral defaults retain the legacy orthographic view.
    #[serde(default, skip_serializing_if = "CameraFraming2D::is_neutral")]
    pub framing: CameraFraming2D,
    /// Optional image processing owned by this camera.
    #[serde(skip_serializing_if = "CameraEffects::is_neutral")]
    pub effects: CameraEffects,
}
impl Default for Camera2D {
    fn default() -> Self {
        Self {
            target: None,
            follow_speed: 1.,
            zoom: 6.,
            primary: false,
            framing: Default::default(),
            effects: CameraEffects::default(),
        }
    }
}
/// How the authored reference size is fitted to the output viewport.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolutionPolicy {
    /// Fit the reference scene, expanding the visible world on the longer axis.
    #[default]
    Expand,
    /// Fill the viewport, cropping the reference scene on the shorter axis.
    Keep,
    /// Fit a rectangle of the reference aspect; the surrounding pixels are cleared.
    Letterbox,
    /// Fit the largest integer multiple of the reference pixels, or fractionally fit if smaller.
    IntegerScale,
}

// JavaScript Number cannot represent every u64. Both the package project and
// WebAssembly view pass through the browser shell. Write decimal strings and
// continue accepting exact legacy integer JSON from native callers.
mod camera_integer {
    use serde::{Deserialize, Deserializer, Serialize, Serializer, de::{Error, Visitor}};

    pub(super) fn serialize<S: Serializer>(value: &u64, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(value)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
        struct Decimal;
        impl Visitor<'_> for Decimal {
            type Value = u64;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a u64 decimal string or nonnegative integer")
            }
            fn visit_u64<E: Error>(self, value: u64) -> Result<u64,E> { Ok(value) }
            fn visit_i64<E: Error>(self, value: i64) -> Result<u64,E> {
                u64::try_from(value).map_err(E::custom)
            }
            fn visit_str<E: Error>(self, value: &str) -> Result<u64,E> {
                value.parse::<u64>().map_err(E::custom)
            }
        }
        deserializer.deserialize_any(Decimal)
    }

    struct Decimal(u64);
    impl Serialize for Decimal {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            serialize(&self.0, serializer)
        }
    }
    impl<'de> Deserialize<'de> for Decimal {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            deserialize(deserializer).map(Self)
        }
    }

    pub(super) mod optional {
        use super::*;
        pub(in crate::camera) fn serialize<S: Serializer>(value: &Option<u64>, serializer: S) -> Result<S::Ok, S::Error> {
            value.map(Decimal).serialize(serializer)
        }
        pub(in crate::camera) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u64>, D::Error> {
            Option::<Decimal>::deserialize(deserializer).map(|value| value.map(|value| value.0))
        }
    }
}

/// Fixed-tick, seeded camera displacement in world units.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CameraShake2D {
    /// Independent maximum displacement along the world axes.
    pub amplitude: [f32; 2],
    /// Reproducible author-selected seed. JSON writes a decimal string to preserve all bits.
    #[serde(with = "camera_integer")]
    pub seed: u64,
    /// Number of fixed ticks between seeded offsets. Interpolates between offsets.
    pub period_ticks: u16,
}

impl CameraShake2D {
    fn offset(self, tick: u64) -> Vec2 {
        let period = u64::from(self.period_ticks.max(1));
        let index = tick / period;
        let t = (tick % period) as f32 / period as f32;
        let noise = |index: u64, axis: u64| {
            let mut x = self.seed.wrapping_add(index.wrapping_mul(2)).wrapping_add(axis);
            x = x.wrapping_add(0x9e3779b97f4a7c15);
            x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
            x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
            x ^= x >> 31;
            (x >> 40) as f32 * (2. / 16777215.) - 1.
        };
        let sample = |i| Vec2::new(noise(i, 0), noise(i, 1));
        sample(index).lerp(sample(index.wrapping_add(1)), t) * Vec2::from(self.amplitude)
    }
}

/// Orthographic composition controls. Rectangles are top-left x/y, width/height in 0–1
/// of their containing viewport. Default fields are omitted when the camera is serialized.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CameraFraming2D {
    /// Rotation around the view axis, in radians (positive is counterclockwise).
    pub rotation: f32,
    /// Optional camera center bounds, [min_x, min_y, max_x, max_y] in world units.
    pub bounds: Option<[f32; 4]>,
    /// Follow deadzone half extents in world units. Independent of rotation.
    pub deadzone: [f32; 2],
    /// Optional deterministic tick-driven shake.
    pub shake: Option<CameraShake2D>,
    /// Optional virtual resolution in pixels. Defaults to fitting the actual target aspect.
    pub virtual_resolution: Option<[u32; 2]>,
    /// How the virtual resolution is mapped to the viewport.
    pub resolution_policy: ResolutionPolicy,
    /// Optional output viewport rectangle, relative to the whole render target.
    pub viewport: Option<[f32; 4]>,
    /// Optional clip rectangle relative to the fitted viewport, without changing the projection.
    pub clip: Option<[f32; 4]>,
    /// Layer mask: bit 0 = background, bit 1 = ground, bits 2–62 = custom layers 0–60,
    /// bit 63 = unlayered entities. With no mask all layers are drawn. HUD is always drawn.
    /// JSON writes the mask as an exact unsigned decimal string.
    #[serde(default, with = "camera_integer::optional")]
    pub layer_mask: Option<u64>,
}

impl CameraFraming2D {
    /// True for the pre-framing camera behavior.
    pub fn is_neutral(&self) -> bool {
        *self == Self::default()
    }

    /// True when the view uses nondefault projection, viewport or clip controls.
    pub fn has_projection(self) -> bool {
        self.rotation != 0. || self.virtual_resolution.is_some() || self.viewport.is_some() || self.clip.is_some()
    }

    /// Checks finite, bounded camera values and rectangles.
    pub fn validate(&self) -> Result<(), String> {
        let rect = |r: [f32; 4]| {
            r.iter().all(|v| v.is_finite() && *v >= 0. && *v <= 1.)
                && r[2] > 0. && r[3] > 0. && r[0] + r[2] <= 1. && r[1] + r[3] <= 1.
        };
        if !self.rotation.is_finite()
            || self.deadzone.iter().any(|v| !v.is_finite() || *v < 0. || *v > 1_000_000.)
            || self.bounds.is_some_and(|b| b.iter().any(|v| !v.is_finite() || v.abs() > 1_000_000.)
                || b[0] > b[2] || b[1] > b[3])
            || self.shake.is_some_and(|s| s.period_ticks == 0
                || s.amplitude.iter().any(|v| !v.is_finite() || *v < 0. || *v > 500.))
            || self.virtual_resolution.is_some_and(|r| r.iter().any(|v| !(1..=16384).contains(v)))
            || (self.virtual_resolution.is_none() && self.resolution_policy != ResolutionPolicy::Expand)
            || self.viewport.is_some_and(|r| !rect(r))
            || self.clip.is_some_and(|r| !rect(r))
        {
            return Err("Invalid camera framing: bounds, deadzone, shake, virtual resolution or viewport/clip".into());
        }
        Ok(())
    }

    pub(crate) fn clamp_center(self, center: Vec2) -> Vec2 {
        self.bounds.map_or(center, |[min_x, min_y, max_x, max_y]| {
            center.clamp(Vec2::new(min_x, min_y), Vec2::new(max_x, max_y))
        })
    }

    pub(crate) fn presented_center(self, center: Vec2, tick: u64) -> Vec2 {
        self.clamp_center(center + self.shake.map_or(Vec2::ZERO, |s| s.offset(tick)))
    }

    /// Whether the camera's mask permits a world layer.
    pub fn shows_layer(self, layer: Option<crate::tilemap::Layer>) -> bool {
        use crate::tilemap::Layer;
        let Some(mask) = self.layer_mask else { return true; };
        let bit = match layer {
            Some(Layer::Background) => 0,
            Some(Layer::Ground) => 1,
            Some(Layer::Custom(id)) if id <= 60 => 2 + id,
            Some(Layer::Custom(_)) => return false,
            None => 63,
        };
        mask & (1u64 << bit) != 0
    }
}

/// Physical fit of a 2D view in the output image.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CameraFrame2D {
    /// Top-left x/y and size, in physical output pixels.
    pub rect: [u32; 4],
    /// Clipping rectangle, in physical output pixels.
    pub clip: [u32; 4],
    /// Half width and half height of the camera's world-space view.
    pub half_extent: [f32; 2],
}

fn relative_rect([x, y, width, height]: [u32; 4], rect: [f32; 4]) -> [u32; 4] {
    let axis = |length: u32, start: f32, size: f32| {
        // Both edges round identically for adjacent viewports. A sub-pixel rectangle
        // becomes an empty scissor, rather than silently occupying a neighbor's pixels.
        let first = (length as f32 * start).round().clamp(0., length as f32) as u32;
        let last = (length as f32 * (start + size)).round().clamp(0., length as f32) as u32;
        (first, last.saturating_sub(first))
    };
    let (left, w) = axis(width, rect[0], rect[2]);
    let (top, h) = axis(height, rect[1], rect[3]);
    [x + left, y + top, w, h]
}

impl CameraFrame2D {
    fn fits_point(self, x: f32, y: f32) -> bool {
        let [left, top, width, height] = self.clip;
        width > 0 && height > 0 && x >= left as f32 && y >= top as f32
            && x < (left + width) as f32 && y < (top + height) as f32
    }
}

impl Scene {
    /// Returns the first primary camera entity, or else the first camera entity, with its
    /// camera settings.
    pub fn game_camera(&self) -> Option<(&crate::Entity, Camera2D)> {
        let mut cameras = self
            .entities
            .iter()
            .filter_map(|e| e.camera.map(|c| (e, c)));
        cameras
            .clone()
            .find(|(_, c)| c.primary)
            .or_else(|| cameras.next())
    }
}

#[derive(Clone, Copy)]
pub(crate) struct FollowState {
    pub zoom: f32,
    follow_speed: Option<f32>,
    pub center: Vec2,
    velocity: Vec2,
    pub framing: CameraFraming2D,
}

impl FollowState {
    pub fn at(target: Vec2, zoom: f32, follow_speed: Option<f32>) -> Self {
        Self {
            zoom,
            follow_speed,
            center: target,
            velocity: Vec2::ZERO,
            framing: Default::default(),
        }
    }
    pub fn reset(&mut self, target: Vec2) {
        self.center = self.framing.clamp_center(target);
        self.velocity = Vec2::ZERO;
    }
    pub fn advance(&mut self, target: Vec2, dt: f32) {
        let Some(speed) = self.follow_speed else {
            self.reset(target);
            return;
        };
        if speed == 0. {
            return;
        }
        let target = if self.framing.deadzone == [0.; 2] {
            target
        } else {
            let delta = target - self.center;
            let half = Vec2::from(self.framing.deadzone);
            let inside = delta.abs().cmple(half);
            if inside.x { self.velocity.x = 0.; }
            if inside.y { self.velocity.y = 0.; }
            if inside.all() { return; }
            self.center + delta - delta.clamp(-half, half)
        };
        let target = self.framing.clamp_center(target);
        let dt = dt * speed;
        // Exact critically damped response over one physics step. Catch up more quickly
        // over a dash, with gentler vertical motion near the apex of a jump.
        let error = self.center - target;
        let distance = error.length();
        let catch_up = distance / (1. + distance);
        let omega = Vec2::new(8., 6.) + Vec2::splat(6. * catch_up);
        let decay = (-omega * dt).exp();
        let impulse = self.velocity + omega * error;
        self.center = target + (error + impulse * dt) * decay;
        self.velocity = (self.velocity - omega * impulse * dt) * decay;
        if self.framing.bounds.is_some() {
            let clamped = self.framing.clamp_center(self.center);
            if clamped.x != self.center.x { self.velocity.x = 0.; }
            if clamped.y != self.center.y { self.velocity.y = 0.; }
            self.center = clamped;
        }
    }
}

/// Maximum concurrently composited world cameras, including the primary view.
pub const MAX_SCREEN_CAMERAS: usize = 4;

/// Additional camera explicitly attached to a screen viewport.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CameraOverlay {
    /// Per-camera world image effects.
    #[serde(default, skip_serializing_if = "CameraEffects::is_neutral")]
    pub effects: CameraEffects,
    /// Authored camera identity, independent of its tracking target.
    pub camera_id: uuid::Uuid,
    /// Presented center including deterministic camera motion.
    pub center: [f32; 3],
    /// Half-height of its reference view.
    pub zoom: f32,
    /// Orthographic framing, including the explicit viewport rectangle.
    pub framing: CameraFraming2D,
    /// Translation from the primary's followed center to this camera's followed center,
    /// before shake; used to adjust the shared presentation scene's parallax.
    #[serde(default, skip_serializing_if = "zero_offset")]
    pub parallax_delta: [f32; 2],
}

fn zero_offset(value: &[f32; 2]) -> bool { *value == [0.; 2] }

impl CameraOverlay {
    /// Convert an overlay to the standalone view used in the renderer and picker.
    pub fn view(self) -> View {
        View {
            center: self.center,
            zoom: self.zoom,
            framing: self.framing,
            camera_id: Some(self.camera_id),
            effects: self.effects,
            parallax_delta: self.parallax_delta,
            grid: false,
            ..Default::default()
        }
    }
}

fn no_overlays(overlays: &[Option<CameraOverlay>; MAX_SCREEN_CAMERAS - 1]) -> bool {
    overlays.iter().all(Option::is_none)
}

/// The world-space segment visible through one output pixel.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScreenRay {
    /// Identity of the authored camera supplying the projection, if any.
    pub camera_id: Option<uuid::Uuid>,
    /// World position on the near clipping plane.
    pub origin: Vec3,
    /// Unit vector from the near plane toward the far plane.
    pub direction: Vec3,
    /// Distance along the direction from the near plane to the far plane, in world units.
    pub length: f32,
}

/// A render camera: an orthographic 2D view or an orbiting 3D view. Missing fields take the
/// defaults of a 2D view at the origin with zoom 6.
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct View {
    /// Projection, `"2d"` (orthographic) or `"3d"` (perspective); defaults to `"2d"`.
    pub mode: std::borrow::Cow<'static, str>,
    /// Point the camera looks at, in world units.
    pub center: [f32; 3],
    /// In 2D, half the visible height in world units; in 3D, half the orbit distance from
    /// `center`. Clamped to 0.2 to 500 when projecting.
    pub zoom: f32,
    /// Orbit angle around the vertical axis in radians, used in 3D.
    pub yaw: f32,
    /// Orbit elevation in radians, clamped to ±1.5 and used in 3D.
    pub pitch: f32,
    /// Whether the reference grid is drawn.
    pub grid: bool,
    /// Orthographic framing controls. Ignored by perspective views.
    #[serde(default, skip_serializing_if = "CameraFraming2D::is_neutral")]
    pub framing: CameraFraming2D,
    /// The authored camera owning this runtime view, independent of the entity it follows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera_id: Option<uuid::Uuid>,
    /// World-image effects; do not affect projection, picking or HUD.
    #[serde(skip_serializing_if = "CameraEffects::is_neutral")]
    pub effects: CameraEffects,
    /// Explicit secondary viewports, composed over the primary in array order.
    #[serde(default, skip_serializing_if = "no_overlays")]
    pub overlays: [Option<CameraOverlay>; MAX_SCREEN_CAMERAS - 1],
    /// Presentation-only translation needed when this overlay reuses a scene prepared for
    /// another camera. World drawing and picking apply the same inherited parallax correction.
    #[serde(default, skip_serializing_if = "zero_offset")]
    pub parallax_delta: [f32; 2],
}
impl Default for View {
    fn default() -> Self {
        Self {
            mode: "2d".into(),
            center: [0.; 3],
            zoom: 6.,
            yaw: 0.6,
            pitch: 0.5,
            grid: true,
            framing: Default::default(),
            camera_id: None,
            effects: CameraEffects::default(),
            overlays: [None; MAX_SCREEN_CAMERAS - 1],
            parallax_delta: [0.; 2],
        }
    }
}
impl View {
    /// Anchor the point under the cursor on the plane through the camera target.
    pub fn zoom_at(&mut self, lines: f32, x: f32, y: f32, width: f32, height: f32) {
        if width <= 0.
            || height <= 0.
            || ![lines, x, y, width, height].into_iter().all(f32::is_finite)
        {
            return;
        }
        if self.mode != "3d" && self.framing.has_projection() {
            let old = self.pointer_world_2d(x, y, width as u32, height as u32);
            if let Some(old) = old {
                self.zoom = (self.zoom * (-lines * 0.12).exp()).clamp(0.2, 500.);
                if let Some(new) = self.pointer_world_2d(x, y, width as u32, height as u32) {
                    self.center[0] += old[0] - new[0];
                    self.center[1] += old[1] - new[1];
                }
            }
            return;
        }
        let next = (self.zoom * (-lines * 0.12).exp()).clamp(0.2, 500.);
        let dx = (2. * x - width) / height;
        let dy = 1. - 2. * y / height;
        let offset = if self.mode == "3d" {
            let right = Vec3::new(self.yaw.cos(), 0., -self.yaw.sin());
            let up = Vec3::new(
                -self.yaw.sin() * self.pitch.sin(),
                self.pitch.cos(),
                -self.yaw.cos() * self.pitch.sin(),
            );
            (right * dx + up * dy) * (2. * 22.5_f32.to_radians().tan())
        } else {
            Vec3::new(dx, dy, 0.)
        };
        self.center = (Vec3::from(self.center) + offset * (self.zoom - next)).to_array();
        self.zoom = next;
    }

    /// Returns the view-projection matrix for a viewport of width-to-height ratio `aspect`.
    pub fn matrix(&self, aspect: f32) -> Mat4 {
        if self.mode != "3d" && self.framing.has_projection() {
            let h = self.framing.virtual_resolution.map_or(4096, |r| r[1]);
            let w = (h as f32 * aspect).round().max(1.) as u32;
            return self.matrix_for_size(w, h);
        }
        self.legacy_matrix(aspect)
    }

    fn legacy_matrix(&self, aspect: f32) -> Mat4 {
        let center = Vec3::from(self.center);
        let zoom = self.zoom.clamp(0.2, 500.);
        if self.mode == "3d" {
            let pitch = self.pitch.clamp(-1.5, 1.5);
            let eye = center
                + Vec3::new(
                    self.yaw.sin() * pitch.cos(),
                    pitch.sin(),
                    self.yaw.cos() * pitch.cos(),
                ) * zoom
                    * 2.;
            Mat4::perspective_rh(45_f32.to_radians(), aspect, 0.05, 5000.)
                * Mat4::look_at_rh(eye, center, Vec3::Y)
        } else {
            Mat4::orthographic_rh(-zoom * aspect, zoom * aspect, -zoom, zoom, 0.05, 5000.)
                * Mat4::look_at_rh(center + Vec3::Z * 1000., center, Vec3::Y)
        }
    }
    /// Fits the authored viewport to an actual pixel target. Both projection and clipping
    /// use the same rounded rectangle, including after a resize.
    pub fn frame_2d(&self, width: u32, height: u32) -> CameraFrame2D {
        let mut rect = relative_rect([0, 0, width, height], self.framing.viewport.unwrap_or([0., 0., 1., 1.]));
        let zoom = self.zoom.clamp(0.2, 500.);
        let mut aspect = rect[2].max(1) as f32 / rect[3].max(1) as f32;
        let mut half = [zoom * aspect, zoom];
        if let Some([rw, rh]) = self.framing.virtual_resolution {
            let reference = rw as f32 / rh as f32;
            match self.framing.resolution_policy {
                ResolutionPolicy::Expand | ResolutionPolicy::Keep => {
                    let ratio = reference / aspect;
                    let factor = if self.framing.resolution_policy == ResolutionPolicy::Expand {
                        ratio.max(1.)
                    } else {
                        ratio.min(1.)
                    };
                    half = [zoom * aspect * factor, zoom * factor];
                }
                ResolutionPolicy::Letterbox | ResolutionPolicy::IntegerScale => {
                    let mut fit = (rect[2] as f32 / rw as f32).min(rect[3] as f32 / rh as f32);
                    if self.framing.resolution_policy == ResolutionPolicy::IntegerScale && fit >= 1. {
                        fit = fit.floor();
                    }
                    let w = (rw as f32 * fit).round().min(rect[2] as f32) as u32;
                    let h = (rh as f32 * fit).round().min(rect[3] as f32) as u32;
                    rect = [rect[0] + (rect[2] - w) / 2, rect[1] + (rect[3] - h) / 2, w, h];
                    aspect = w.max(1) as f32 / h.max(1) as f32;
                    half = [zoom * aspect, zoom];
                }
            }
        }
        let clip = relative_rect(rect, self.framing.clip.unwrap_or([0., 0., 1., 1.]));
        CameraFrame2D { rect, clip, half_extent: half }
    }

    /// World-to-clip projection for the actual framebuffer dimensions.
    pub fn matrix_for_size(&self, width: u32, height: u32) -> Mat4 {
        if self.mode == "3d" || !self.framing.has_projection() {
            return self.legacy_matrix(width.max(1) as f32 / height.max(1) as f32);
        }
        let frame = self.frame_2d(width, height);
        let [x, y, w, h] = frame.rect;
        let [hx, hy] = frame.half_extent;
        let [ww, hh] = [width.max(1) as f32, height.max(1) as f32];
        let center = Vec3::from(self.center);
        let angle = self.framing.rotation;
        let up = Vec3::new(-angle.sin(), angle.cos(), 0.);
        // Map the fitted viewport's normalized clip coordinates into the full render target.
        let placement = Mat4::from_scale_rotation_translation(
            Vec3::new(w as f32 / ww, h as f32 / hh, 1.),
            glam::Quat::IDENTITY,
            Vec3::new((2. * x as f32 + w as f32) / ww - 1., 1. - (2. * y as f32 + h as f32) / hh, 0.),
        );
        placement * Mat4::orthographic_rh(-hx, hx, -hy, hy, 0.05, 5000.)
            * Mat4::look_at_rh(center + Vec3::Z * 1000., center, up)
    }

    /// Returns the frontmost camera viewport containing the screen pixel. The primary
    /// remains the fallback when no overlay covers it.
    pub fn overlay_at_pixel(&self, x: f32, y: f32, width: u32, height: u32) -> Option<View> {
        if self.mode == "3d" { return None; }
        self.overlays.iter().rev().flatten().copied().map(CameraOverlay::view)
            .find(|view| view.frame_2d(width, height).fits_point(x, y))
    }

    /// Whether there are explicitly composited secondary cameras.
    pub fn has_overlays(&self) -> bool {
        self.mode == "2d" && !no_overlays(&self.overlays)
    }

    /// Maps framebuffer pixels through the same orthographic view used for rendering.
    /// A point outside the visible clip rectangle does not hit the world.
    pub fn pointer_world_2d(&self, x: f32, y: f32, width: u32, height: u32) -> Option<[f32; 2]> {
        if let Some(view) = self.overlay_at_pixel(x, y, width, height) {
            return view.pointer_world_2d(x, y, width, height);
        }
        if self.mode == "3d" || width == 0 || height == 0 || !x.is_finite() || !y.is_finite() {
            return None;
        }
        let frame = self.frame_2d(width, height);
        if !frame.fits_point(x, y) { return None; }
        let [left, top, w, h] = frame.rect;
        let [hx, hy] = frame.half_extent;
        let offset = Vec2::new((2. * (x - left as f32) / w as f32 - 1.) * hx,
            (1. - 2. * (y - top as f32) / h as f32) * hy);
        let offset = Vec2::from_angle(self.framing.rotation).rotate(offset);
        Some((Vec2::new(self.center[0], self.center[1]) + offset).to_array())
    }

    /// Whether a 2D camera's authored mask permits this entity. Screen controls stay visible.
    pub fn shows_entity(&self, entity: &crate::Entity) -> bool {
        self.mode == "3d" || entity.ui.is_some() || crate::runtime::debug::is_overlay(entity.id)
            || self.framing.shows_layer(entity.draw_layer)
    }

    /// Axis-aligned world half extents enclosing the rotated camera's fitted rectangle.
    pub(crate) fn enclosing_half_extent(&self, aspect: f32) -> [f32; 2] {
        if !self.framing.has_projection() {
            let zoom = self.zoom.clamp(0.2, 500.);
            return [zoom * aspect, zoom];
        }
        let h = self.framing.virtual_resolution.map_or(4096, |r| r[1]);
        let w = (h as f32 * aspect).round().max(1.) as u32;
        let [hx, hy] = self.frame_2d(w, h).half_extent;
        let (sin, cos) = self.framing.rotation.sin_cos();
        [hx * cos.abs() + hy * sin.abs(), hx * sin.abs() + hy * cos.abs()]
    }

    /// Returns the ID of the entity whose visual is frontmost under the viewport pixel
    /// `(x, y)`, for a viewport of `width` by `height` pixels.
    pub fn pick(&self, scene: &Scene, x: f32, y: f32, width: f32, height: f32) -> Option<String> {
        self.pick_visible(scene, x, y, width, height, |_| true)
            .map(|id| id.to_string())
    }

    /// Unprojects a pixel into the visible world segment of the frontmost camera.
    ///
    /// The origin of the viewport is its top left. All inputs are in output pixels.
    /// As in scene picking, unframed edges are inclusive. Framed views use the
    /// half-open clip of the rounded raster size. The primary view is the fallback
    /// wherever no overlay clip contains the pixel. Returns `None` when the pixel
    /// or projection is invalid, or the chosen view's clip excludes the pixel.
    pub fn screen_ray(&self, x: f32, y: f32, width: f32, height: f32) -> Option<ScreenRay> {
        self.screen_ray_and_overlay(x, y, width, height)
            .map(|(ray, _)| ray)
    }

    fn screen_ray_and_overlay(
        &self,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
    ) -> Option<(ScreenRay, Option<View>)> {
        if ![x, y, width, height].into_iter().all(f32::is_finite)
            || width <= 0.
            || height <= 0.
            || !(0.0..=width).contains(&x)
            || !(0.0..=height).contains(&y)
        {
            return None;
        }
        let (raster_width, raster_height) = (width.round() as u32, height.round() as u32);
        let overlay = self.overlay_at_pixel(x, y, raster_width, raster_height);
        let view = overlay.as_ref().unwrap_or(self);
        let projection = if view.framing.has_projection() {
            if view.mode != "3d"
                && !view.frame_2d(raster_width, raster_height).fits_point(x, y)
            {
                return None;
            }
            view.matrix_for_size(raster_width, raster_height)
        } else {
            let aspect = width / height;
            if !aspect.is_finite() || aspect <= 0. {
                return None;
            }
            view.matrix(aspect)
        };
        let determinant = projection.determinant();
        if !determinant.is_finite() || determinant == 0. {
            return None;
        }
        let inverse = projection.inverse();
        let (nx, ny) = (x / width * 2. - 1., 1. - y / height * 2.);
        let origin = inverse.project_point3(Vec3::new(nx, ny, 0.));
        let segment = inverse.project_point3(Vec3::new(nx, ny, 1.)) - origin;
        let length = segment.length();
        if !origin.is_finite() || !length.is_finite() || length <= 0. {
            return None;
        }
        Some((
            ScreenRay {
                camera_id: view.camera_id,
                origin,
                direction: segment / length,
                length,
            },
            overlay,
        ))
    }

    /// Like [`View::pick`], considering only entities for which `visible` returns `true`.
    ///
    /// Returns `None` for non-finite input, a non-positive viewport size or a point outside the
    /// viewport. Debug overlays are skipped except UI buttons.
    pub fn pick_visible(
        &self,
        scene: &Scene,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        visible: impl Fn(uuid::Uuid) -> bool,
    ) -> Option<uuid::Uuid> {
        let (ray, overlay) = self.screen_ray_and_overlay(x, y, width, height)?;
        overlay.as_ref().unwrap_or(self).pick_ray(scene, ray, visible)
    }

    fn pick_ray(
        &self,
        scene: &Scene,
        ray: ScreenRay,
        visible: impl Fn(uuid::Uuid) -> bool,
    ) -> Option<uuid::Uuid> {
        let ScreenRay { origin: near, direction, length, .. } = ray;
        let mut transforms = crate::scene::WorldTransforms::default();
        transforms.update(scene);
        transforms.apply_camera_parallax(scene, Vec2::from(self.parallax_delta));
        let mut best = None;
        let mut distance = f32::INFINITY;
        let mut painted = (f32::NEG_INFINITY, i32::MIN, f32::NEG_INFINITY);
        for (index, entity) in scene.entities.iter().enumerate() {
            if !visible(entity.id) || !self.shows_entity(entity) {
                continue;
            }
            if crate::runtime::debug::is_overlay(entity.id)
                && !entity
                    .ui
                    .as_ref()
                    .is_some_and(|u| u.kind == crate::UiKind::Button)
            {
                continue;
            }
            let Some(visual) = &entity.visual else {
                continue;
            };
            let world = transforms.at(index);
            let world = if self.mode == "2d" {
                scene.draw_matrix_2d(entity, world)
            } else {
                world
            };
            let root_y = transforms.at(transforms.root(scene, index)).w_axis.y;
            let (order, y) = scene.paint_order(entity, root_y);
            let paint = (world.w_axis.z, order, y);
            // Picks the quad where it is drawn, about its pivot.
            let world = match visual.pivot_offset() {
                Vec3::ZERO => world,
                pivot => world * Mat4::from_translation(pivot),
            };
            let inv = world.inverse();
            let origin = inv.transform_point3(near);
            let ray = inv.transform_vector3(direction);
            if !origin.is_finite() || !ray.is_finite() {
                continue;
            }
            let mut half = Vec3::from(visual.size) * 0.5;
            if visual.shape == Shape::Sprite {
                half.z = 0.01;
            }
            let mut tmin = 0_f32;
            let mut tmax = length;
            for axis in 0..3 {
                if ray[axis] == 0. {
                    if origin[axis].abs() > half[axis] {
                        tmax = -1.;
                        break;
                    }
                } else {
                    let a = (-half[axis] - origin[axis]) / ray[axis];
                    let b = (half[axis] - origin[axis]) / ray[axis];
                    tmin = tmin.max(a.min(b));
                    tmax = tmax.min(a.max(b));
                }
            }
            // A 2D view picks the visual drawn last: by depth, Scene::paint_order, then scene
            // order. Sprite slabs of different Z scale would otherwise enter at different
            // distances. 3D picks the nearest hit and breaks exact ties the same way.
            let on_top = || {
                paint.0.total_cmp(&painted.0)
                    .then(paint.1.cmp(&painted.1))
                    .then(paint.2.total_cmp(&painted.2))
                    .is_ge()
            };
            let hit = if visual.shape.is_planar_primitive() {
                // Match the procedural geometry's plane and visual size exactly.
                // Its local vertices need not lie inside the sprite's unit box.
                if ray.z == 0. {
                    false
                } else {
                    tmin = -origin.z / ray.z;
                    (0. ..=length).contains(&tmin)
                        && visual.shape.contains_planar_point(
                            (origin + ray * tmin).truncate() / Vec3::from(visual.size).truncate(),
                        )
                }
            } else {
                tmax >= tmin
            };
            if hit && if self.mode == "2d" {
                on_top()
            } else {
                tmin < distance || tmin == distance && on_top()
            } {
                distance = tmin;
                painted = paint;
                best = Some(entity.id);
            }
        }
        best
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn camera_mask_and_shake_seed_use_lossless_decimal_json() {
        let input = r#"{"layer_mask":9223372036854775811,"shake":{"amplitude":[0.1,0.2],"period_ticks":3,"seed":18446744073709551615}}"#;
        let framing: CameraFraming2D = serde_json::from_str(input).unwrap();
        assert_eq!(framing.layer_mask, Some((1u64 << 63) | 3));
        assert_eq!(framing.shake.unwrap().seed, u64::MAX);
        let wire = serde_json::to_value(framing).unwrap();
        assert_eq!(wire["layer_mask"], "9223372036854775811");
        assert_eq!(wire["shake"]["seed"], "18446744073709551615");
        assert_eq!(serde_json::from_value::<CameraFraming2D>(wire).unwrap(), framing);
        assert!(serde_json::from_str::<CameraFraming2D>(r#"{"layer_mask":-1}"#).is_err());
        assert!(serde_json::from_str::<CameraFraming2D>(r#"{"layer_mask":"18446744073709551616"}"#).is_err());
    }

    use super::*;
    use crate::{Entity, Project};

    #[test]
    fn framing_defaults_preserve_legacy_serialization() {
        let camera = Camera2D::default();
        assert_eq!(serde_json::to_string(&camera).unwrap(),
            r#"{"target":null,"follow_speed":1.0,"zoom":6.0,"primary":false}"#);
        assert!(!serde_json::to_value(View::default()).unwrap().as_object().unwrap().contains_key("framing"));
        assert_eq!(serde_json::from_str::<Camera2D>(
            r#"{"target":null,"follow_speed":1.0,"zoom":6.0,"primary":false}"#
        ).unwrap(), camera);
    }

    #[test]
    fn virtual_resolution_fit_pointer_and_camera_rotation_agree() {
        let mut view = View { zoom: 3., grid: false, ..Default::default() };
        view.framing.virtual_resolution = Some([320, 180]);
        let frame = view.frame_2d(800, 600);
        assert_eq!(frame.rect, [0, 0, 800, 600]);
        assert!((frame.half_extent[0] - 16. / 3.).abs() < 1e-5);
        assert!((frame.half_extent[1] - 4.).abs() < 1e-5);
        view.framing.resolution_policy = ResolutionPolicy::Keep;
        assert_eq!(view.frame_2d(800, 600).half_extent, [4., 3.]);
        view.framing.resolution_policy = ResolutionPolicy::Letterbox;
        assert_eq!(view.frame_2d(800, 600).rect, [0, 75, 800, 450]);
        assert_eq!(view.frame_2d(1600, 900).rect, [0, 0, 1600, 900]);
        assert_eq!(view.frame_2d(2560, 1080).rect, [320, 0, 1920, 1080]);
        view.framing.resolution_policy = ResolutionPolicy::IntegerScale;
        assert_eq!(view.frame_2d(800, 600).rect, [80, 120, 640, 360]);
        assert_eq!(view.frame_2d(160, 90).rect, [0, 0, 160, 90]);
        assert!(view.pointer_world_2d(40., 300., 800, 600).is_none());
        view.framing.rotation = std::f32::consts::FRAC_PI_2;
        let world = Vec3::from_array([1., 2., 0.]);
        let projected = view.matrix_for_size(800, 600).project_point3(world);
        let p = view.pointer_world_2d((projected.x + 1.) * 400., (1. - projected.y) * 300., 800, 600).unwrap();
        assert!(Vec2::from(p).abs_diff_eq(world.truncate(), 1e-5));

        view.framing.clip = Some([0.25, 0., 0.5, 1.]);
        assert_eq!(view.frame_2d(800, 600).clip, [240, 120, 320, 360]);
        assert!(view.pointer_world_2d(559., 300., 800, 600).is_some());
        assert!(view.pointer_world_2d(560., 300., 800, 600).is_none());
    }

    #[test]
    fn deterministic_framing_deadzone_bounds_and_checkpoint() {
        use crate::runtime::{Runtime, checkpoint::{self, Action, Trace}};
        let framing = CameraFraming2D {
            bounds: Some([-2., -2., 2., 2.]),
            deadzone: [0.5, 0.5],
            shake: Some(CameraShake2D { amplitude: [0.1, 0.2], seed: 42, period_ticks: 3 }),
            ..Default::default()
        };
        let mut state = FollowState::at(Vec2::ZERO, 1., Some(1.));
        state.framing = framing;
        state.advance(Vec2::splat(0.25), 1. / 60.);
        assert_eq!(state.center, Vec2::ZERO);
        for _ in 0..180 { state.advance(Vec2::splat(50.), 1. / 60.); }
        assert!(state.center.abs_diff_eq(Vec2::splat(2.), 0.001));
        assert_eq!(framing.presented_center(Vec2::ZERO, 23), framing.presented_center(Vec2::ZERO, 23));
        assert_ne!(framing.presented_center(Vec2::ZERO, 23), framing.presented_center(Vec2::ZERO, 24));

        let mut project = Project::new("Framed".into(), "empty").unwrap();
        project.scene.entities.clear();
        let mut entity = Entity::empty("Camera", [0.; 3]);
        let id = entity.id;
        entity.camera = Some(Camera2D { framing, ..Default::default() });
        project.scene.entities.push(entity);
        let mut runtime = Runtime::new(&project).unwrap();
        let mut trace = Trace::default();
        for _ in 0..15 {
            let frame = crate::input::InputFrame::default();
            runtime.step_frame(1. / 60., &frame);
            trace.record(Action::Frame(frame)).unwrap();
        }
        let game = checkpoint::game_id(&project).unwrap();
        let bytes = checkpoint::encode(&game, 1, &trace, &runtime).unwrap();
        let (_, _, restored) = checkpoint::restore(&project, &game, &bytes).unwrap();
        assert_eq!(restored.play_camera().unwrap().center, runtime.play_camera().unwrap().center);
        assert_eq!(restored.play_camera().unwrap().camera_id, Some(id));
    }

    #[test]
    fn camera_effects_defaults_preserve_legacy_data_and_validate_limits() {
        let legacy = r#"{"target":null,"follow_speed":1.0,"zoom":6.0,"primary":false}"#;
        let camera: Camera2D = serde_json::from_str(legacy).unwrap();
        assert_eq!(camera.effects, CameraEffects::default());
        assert!(!serde_json::to_value(camera).unwrap().as_object().unwrap().contains_key("effects"));
        let effects = CameraEffects { exposure_ev: 1., gain_rgb: [0.5, 1., 2.], blur_radius: 8 };
        assert_eq!(effects.color_multiplier(), [1., 2., 4.]);
        assert_eq!(effects.pass_count(), 2);
        assert_eq!(CameraEffects::default().pass_count(), 0);
        assert!(effects.validate().is_ok());
        for invalid in [
            CameraEffects { exposure_ev: f32::NAN, ..effects },
            CameraEffects { gain_rgb: [-1., 1., 1.], ..effects },
            CameraEffects { blur_radius: 33, ..effects },
        ] {
            assert!(invalid.validate().is_err());
        }
    }

    #[test]
    fn camera_effects_belong_to_camera_owner_and_checkpoint_replays_changes() {
        use crate::runtime::{Runtime, checkpoint::{Action, Trace, game_id, encode, restore, state_hash}};
        let mut project = Project::new("Camera effects".into(), "empty").unwrap();
        let target = Entity::empty("Shared target", [0.; 3]);
        let mut first = Entity::empty("First camera", [0.; 3]);
        let mut second = Entity::empty("Second camera", [0.; 3]);
        first.camera = Some(Camera2D { target: Some(target.id), primary: true, ..Default::default() });
        second.camera = Some(Camera2D { target: Some(target.id), effects: CameraEffects {
            exposure_ev: -2., ..Default::default()
        }, ..Default::default() });
        let (first_id, second_id) = (first.id, second.id);
        project.scene.entities = vec![target, first, second];
        let serialized = serde_json::to_string(&project).unwrap();
        let restored_project: Project = serde_json::from_str(&serialized).unwrap();
        let game = game_id(&project).unwrap();
        assert_eq!(game_id(&restored_project).unwrap(), game);
        assert!(crate::package::PlayerProfile { post_filters: false, native_audio: false }
            .check(&project).unwrap_err().contains("camera effects"));
        let mut runtime = Runtime::new(&project).unwrap();
        assert_eq!(runtime.play_camera().unwrap().effects, CameraEffects::default());
        let mut trace = Trace::default();
        let effects = CameraEffects { exposure_ev: 1., blur_radius: 5, ..Default::default() };
        runtime.set_camera_effects(first_id, effects).unwrap();
        trace.record(Action::SetCameraEffects(first_id, effects)).unwrap();
        assert_eq!(runtime.play_camera().unwrap().effects, effects);
        assert_eq!(runtime.camera_effects(second_id).unwrap().exposure_ev, -2.);
        let bytes = encode(&game, 1, &trace, &runtime).unwrap();
        let (_, _, replayed) = restore(&project, &game, &bytes).unwrap();
        assert_eq!(replayed.play_camera().unwrap().effects, effects);
        assert_eq!(state_hash(&runtime).unwrap(), state_hash(&replayed).unwrap());
        // A camera cut to the other owner must pick its own settings despite the equal target.
        project.scene.entities[1].camera.as_mut().unwrap().primary = false;
        project.scene.entities[2].camera.as_mut().unwrap().primary = true;
        assert_eq!(Runtime::new(&project).unwrap().play_camera().unwrap().effects.exposure_ev, -2.);
    }

    #[test]
    fn explicit_secondary_camera_routes_pointer_by_topmost_viewport() {
        use crate::runtime::Runtime;
        let mut project = Project::new("Split screen".into(), "empty").unwrap();
        project.scene.entities.clear();
        let mut primary = Entity::empty("Primary", [0.; 3]);
        primary.camera = Some(Camera2D {
            primary: true, zoom: 2.,
            framing: CameraFraming2D { viewport: Some([0., 0., 0.5, 1.]), ..Default::default() },
            ..Default::default()
        });
        let mut secondary = Entity::empty("Secondary", [10., 0., 0.]);
        secondary.camera = Some(Camera2D {
            zoom: 2.,
            framing: CameraFraming2D { viewport: Some([0.5, 0., 0.5, 1.]), layer_mask: Some(1), ..Default::default() },
            ..Default::default()
        });
        let secondary_id = secondary.id;
        project.scene.entities = vec![primary, secondary];
        let mut runtime = Runtime::new(&project).unwrap();
        let view = runtime.play_camera().unwrap();
        assert!(view.has_overlays());
        assert_eq!(view.overlay_at_pixel(600., 200., 800, 400).unwrap().camera_id, Some(secondary_id));
        assert_eq!(view.pointer_world_2d(200., 200., 800, 400), Some([0., 0.]));
        assert_eq!(view.pointer_world_2d(600., 200., 800, 400), Some([10., 0.]));
        let mut frame = crate::input::InputFrame::default();
        frame.device.set_viewport(800., 400.);
        frame.device.set_pointer(0.75, 0.5);
        runtime.step_frame(1. / 60., &frame);
        assert!(Vec2::from(runtime.pointer_world().unwrap()).abs_diff_eq(Vec2::new(10., 0.), 0.001));
        let restored: View = serde_json::from_str(&serde_json::to_string(&view).unwrap()).unwrap();
        assert_eq!(restored.pointer_world_2d(600., 200., 800, 400), Some([10., 0.]));
    }

    #[test]
    fn entity_camera_tracks_parent_world_pose_at_the_authored_speed() {
        use crate::runtime::{Input, Runtime};
        let mut p = Project::new("Camera".into(), "empty").unwrap();
        let mut parent = Entity::empty("Parent", [4., 1., 0.]);
        parent.player_controller = Some(Default::default());
        let mut target = Entity::empty("Child", [2., 3., 0.]);
        target.parent = Some(parent.id);
        let mut fixed = Entity::empty("Fixed", [-6., 2., 0.]);
        fixed.camera = Some(Camera2D::default());
        let mut e = Entity::empty("Track", [0.; 3]);
        e.camera = Some(Camera2D {
            target: Some(target.id),
            zoom: 4.,
            primary: true,
            ..Default::default()
        });
        p.scene.entities = vec![parent, target, fixed, e];
        let response = |p: &Project| {
            let mut r = Runtime::new(p).unwrap();
            let start = r.play_camera().unwrap();
            for _ in 0..20 {
                r.step(
                    1. / 60.,
                    Input {
                        move_x: 1.,
                        ..Default::default()
                    },
                );
            }
            (start, r.play_camera().unwrap().center)
        };
        let (start, normal) = response(&p);
        assert_eq!(start.center, [6., 4., 0.]);
        assert_eq!(start.zoom, 4.);
        p.scene.entities[3].camera.as_mut().unwrap().follow_speed = 0.;
        assert_eq!(response(&p).1, start.center);
        p.scene.entities[3].camera.as_mut().unwrap().follow_speed = 4.;
        assert!(response(&p).1[0] > normal[0] && normal[0] > 6.);
        p.scene.entities[3].camera = None;
        assert_eq!(response(&p).1, [-6., 2., 0.]);
    }

    #[test]
    fn picking_includes_exact_float_edges_and_skips_hidden_entities() {
        let mut scene = Project::new("Edges".into(), "empty").unwrap().scene;
        let view = View::default();
        let sprite = |name| Entity::sprite(name, [0.; 3], [1000., 1000., 1.], [1.; 4]);
        scene.entities = vec![sprite("Visible"), sprite("Hidden")];
        let visible = scene.entities[0].id;
        let (w, h) = (100.75, 80.25);
        for (x, y, expected) in [
            (w / 2., h / 2., Some(visible)),
            (0., 0., Some(visible)),
            (w, h, Some(visible)),
            (101., h, None),
            (w, 80.5, None),
        ] {
            assert_eq!(view.pick_visible(&scene, x, y, w, h, |id| id == visible), expected);
            assert_eq!(view.screen_ray(x, y, w, h).is_some(), expected.is_some());
        }
    }

    #[test]
    fn picking_routes_through_clipped_rotated_overlays_in_paint_order() {
        use crate::tilemap::Layer;
        let mut scene = Project::new("Stacked viewports".into(), "empty").unwrap().scene;
        let overlay = |center, clip| CameraOverlay {
            effects: CameraEffects::default(),
            camera_id: uuid::Uuid::new_v4(),
            center: [center, 0., 0.],
            zoom: 3.,
            framing: CameraFraming2D {
                rotation: std::f32::consts::FRAC_PI_2,
                virtual_resolution: Some([100, 100]),
                resolution_policy: ResolutionPolicy::Letterbox,
                viewport: Some([0.25, 0., 0.5, 1.]),
                clip,
                layer_mask: Some(1 << 1),
                ..Default::default()
            },
            parallax_delta: [0.; 2],
        };
        let lower = overlay(20., None);
        let upper = overlay(40., Some([0.5, 0., 0.5, 1.]));
        let view = View { overlays: [Some(lower), Some(upper), None], ..Default::default() };
        let sprite = |center, layer| {
            let mut sprite = Entity::sprite("Target", [center, 0., 0.], [12., 12., 1.], [1.; 4]);
            sprite.draw_layer = Some(layer);
            sprite
        };
        let mut primary = sprite(0., Layer::Ground);
        primary.visual.as_mut().unwrap().size = [30., 30., 1.];
        scene.entities = vec![
            primary,
            sprite(20., Layer::Ground),
            sprite(40., Layer::Ground),
            sprite(40., Layer::Background),
        ];
        for (x, y, index) in [
            (0., 50., 0),
            (50., 50., 1),
            (99., 50., 1),
            (100., 50., 2),
            (149., 99., 2),
            (150., 50., 0),
            (100., 100., 0),
        ] {
            assert_eq!(
                view.pick_visible(&scene, x, y, 200., 100., |_| true),
                Some(scene.entities[index].id),
                "{x}, {y}",
            );
            let ray = view.screen_ray(x, y, 200., 100.).unwrap();
            assert_eq!(ray.camera_id, [None, Some(lower.camera_id), Some(upper.camera_id)][index]);
            if let Some(pointer) = view.pointer_world_2d(x, y, 200, 100) {
                let point = ray.origin - ray.direction * (ray.origin.z / ray.direction.z);
                assert!(point.truncate().abs_diff_eq(Vec2::from(pointer), 1e-5));
            }
        }
    }

    #[test]
    fn perspective_picking_prefers_nearer_visible_geometry() {
        let mut scene = Project::new("Perspective depth".into(), "empty").unwrap().scene;
        let view = View { mode: "3d".into(), yaw: 0., pitch: 0., ..Default::default() };
        let cube = |z| {
            let mut entity = Entity::sprite("Cube", [0., 0., z], [1.; 3], [1.; 4]);
            entity.visual.as_mut().unwrap().shape = Shape::Cube;
            entity
        };
        scene.entities = vec![cube(2.), cube(0.)];
        let near = scene.entities[0].id;
        let far = scene.entities[1].id;
        for (x, y, show_near, expected) in [
            (80., 60., true, Some(near)),
            (80., 60., false, Some(far)),
            (0., 0., true, None),
        ] {
            assert_eq!(
                view.pick_visible(&scene, x, y, 160., 120., |id| id != near || show_near),
                expected,
            );
        }
    }

    #[test]
    fn screen_ray_follows_orthographic_rotation_and_virtual_resolution() {
        let view = View {
            camera_id: Some(uuid::Uuid::new_v4()),
            center: [11., 17., 2.],
            framing: CameraFraming2D {
                rotation: 0.7,
                virtual_resolution: Some([320, 180]),
                resolution_policy: ResolutionPolicy::IntegerScale,
                clip: Some([0.25, 0., 0.5, 1.]),
                ..Default::default()
            },
            ..Default::default()
        };
        for (x, y, visible) in [
            (239., 120., false),
            (240., 119., false),
            (240., 120., true),
            (400., 300., true),
            (559., 479., true),
            (560., 479., false),
            (559., 480., false),
        ] {
            let pointer = view.pointer_world_2d(x, y, 800, 600);
            let ray = view.screen_ray(x, y, 800., 600.);
            assert_eq!((pointer.is_some(), ray.is_some()), (visible, visible), "{x}, {y}");
            if let (Some(pointer), Some(ray)) = (pointer, ray) {
                assert_eq!(ray.camera_id, view.camera_id);
                assert!(ray.direction.abs_diff_eq(Vec3::NEG_Z, 1e-5));
                let distance = (view.center[2] - ray.origin.z) / ray.direction.z;
                assert!((0. ..=ray.length).contains(&distance));
                let hit = ray.origin + ray.direction * distance;
                assert!(hit.truncate().abs_diff_eq(Vec2::from(pointer), 1e-5));
            }
        }
    }

    #[test]
    fn perspective_screen_ray_reprojects_to_the_same_pixel() {
        let view = View {
            mode: "3d".into(),
            center: [1., 2., 3.],
            ..Default::default()
        };
        let (width, height) = (640.25, 480.75);
        let matrix = view.matrix(width / height);
        for (x, y) in [(0., 0.), (100.5, 250.25), (width / 2., height / 2.), (width, height)] {
            let ray = view.screen_ray(x, y, width, height).unwrap();
            assert_eq!(ray.camera_id, None);
            assert!((ray.direction.length() - 1.).abs() < 1e-6);
            assert!(matrix.project_point3(ray.origin).z.abs() < 1e-4);
            assert!((matrix.project_point3(ray.origin + ray.direction * ray.length).z - 1.).abs() < 1e-5);
            for fraction in [0.01, 0.75] {
                let point = ray.origin + ray.direction * (ray.length * fraction);
                let ndc = matrix.project_point3(point);
                let pixel = Vec2::new((ndc.x + 1.) * width * 0.5, (1. - ndc.y) * height * 0.5);
                // The far plane is 100,000 times farther away than the near plane.
                // Allow subpixel error from the existing f32 inverse projection.
                assert!(pixel.abs_diff_eq(Vec2::new(x, y), 0.05), "{pixel:?} vs {x}, {y}");
            }
        }
    }

    #[test]
    fn screen_ray_rejects_invalid_coordinates_and_degenerate_views() {
        let view = View::default();
        for (x, y, width, height) in [
            (f32::NAN, 0., 100., 100.),
            (0., f32::INFINITY, 100., 100.),
            (-1., 0., 100., 100.),
            (0., 101., 100., 100.),
            (0., 0., 0., 100.),
            (0., 0., 100., -1.),
            (0., 0., f32::NAN, 100.),
            (0., 0., f32::MAX, f32::MIN_POSITIVE),
        ] {
            assert!(view.screen_ray(x, y, width, height).is_none());
        }
        let collapsed = View { center: [0., 0., f32::MAX], ..View::default() };
        assert!(collapsed.screen_ray(50., 50., 100., 100.).is_none());
        let clipped = View {
            framing: CameraFraming2D { clip: Some([0., 0., 0.001, 1.]), ..Default::default() },
            ..Default::default()
        };
        assert!(clipped.screen_ray(0., 0., 100., 100.).is_none());
    }

    #[test]
    fn picking_respects_paint_order_and_clipping_planes() {
        let mut scene = Project::new("Pick".into(), "empty").unwrap().scene;
        let view = View::default();
        let sprite = |name, z| Entity::sprite(name, [0., 0., z], [1.; 3], [1.; 4]);
        scene.entities = vec![
            sprite("Behind camera", 1500.),
            sprite("Beyond far plane", -5000.),
        ];
        assert_eq!(view.pick(&scene, 50., 50., 100., 100.), None);

        scene.entities.push(sprite("Bottom", 0.));
        scene.entities.push(sprite("Top", 0.));
        let top = scene.entities.last().unwrap().id.to_string();
        assert_eq!(view.pick(&scene, 50., 50., 100., 100.), Some(top));
        assert_eq!(view.pick(&scene, f32::NAN, 50., 100., 100.), None);
        assert_eq!(view.pick(&scene, 50., 50., 100., 0.), None);
    }

    #[test]
    fn picking_follows_the_pivot_and_its_mirror() {
        let mut scene = Project::new("Pivot".into(), "empty").unwrap().scene;
        let view = View { mode: "2d".into(), center: [0.; 3], zoom: 1., ..Default::default() };
        scene.entities.push(Entity::sprite("Sign", [0.; 3], [1.; 3], [1.; 4]));
        let id = Some(scene.entities[0].id.to_string());
        // World y 0.75 lies above a centred unit sprite; y -0.4 lies inside it.
        let [above, below] = [12.5, 70.].map(|y| view.pick(&scene, 50., y, 100., 100.));
        assert_eq!((above, below), (None, id.clone()));
        // The bottom middle sits on the origin, so the sprite now spans y 0 to 1.
        scene.entities[0].visual.as_mut().unwrap().pivot = [0.5, 1.];
        let [above, below] = [12.5, 70.].map(|y| view.pick(&scene, 50., y, 100., 100.));
        assert_eq!((above, below), (id.clone(), None));
        // Mirrored vertically, the same image point hangs the sprite below the origin.
        scene.entities[0].visual.as_mut().unwrap().flip_y = true;
        let [above, below] = [12.5, 70.].map(|y| view.pick(&scene, 50., y, 100., 100.));
        assert_eq!((above, below), (None, id));
    }

    #[test]
    fn picking_takes_the_sprite_painted_on_top_within_a_layer() {
        use crate::tilemap::Layer;
        let mut scene = Project::new("Order".into(), "empty").unwrap().scene;
        let view = View { mode: "2d".into(), center: [0., 0.1, 0.], zoom: 1., ..Default::default() };
        for y in [0., 0.2] {
            let mut sprite = Entity::sprite("Crate", [0., y, 0.], [1.; 3], [1.; 4]);
            sprite.draw_layer = Some(Layer::Ground);
            scene.entities.push(sprite);
        }
        let [low, high] = [0, 1].map(|i| Some(scene.entities[i].id.to_string()));
        let pick = |scene: &Scene| view.pick(scene, 50., 50., 100., 100.);
        assert_eq!(pick(&scene), high);
        // A deeper sprite slab is entered sooner, but it is not drawn on top.
        scene.entities[0].transform.scale = [1., 1., 4.];
        assert_eq!(pick(&scene), high);
        scene.layers.iter_mut().find(|l| l.id == Layer::Ground).unwrap().y_sort = true;
        assert_eq!(pick(&scene), low);
        scene.entities[1].visual.as_mut().unwrap().sort_order = 1;
        assert_eq!(pick(&scene), high);
    }

    #[test]
    fn assigned_2d_layers_control_overlapping_sprites() {
        use crate::tilemap::{Layer, apply_2d_stack_order};

        let mut scene = Project::new("Layers".into(), "empty").unwrap().scene;
        let mut back = Entity::sprite("Back", [0., 0., 10.], [1.; 3], [1.; 4]);
        let mut front = Entity::sprite("Front", [0., 0., -10.], [1.; 3], [1.; 4]);
        back.draw_layer = Some(Layer::Background);
        front.draw_layer = Some(Layer::Ground);
        let back_id = back.id.to_string();
        let front_id = front.id.to_string();
        scene.entities = vec![back, front];

        let view = View::default();
        assert_eq!(view.pick(&scene, 50., 50., 100., 100.), Some(front_id));
        scene.layers.swap(0, 1);
        apply_2d_stack_order(&mut scene.layers);
        assert_eq!(view.pick(&scene, 50., 50., 100., 100.), Some(back_id));
        assert_eq!(scene.entities[0].transform.position[2], 10.);
    }
    #[test]
    fn zoom_anchors_the_cursor_in_both_projections_even_at_the_limits() {
        for mode in ["2d", "3d"] {
            let mut view = View {
                mode: mode.into(),
                center: [3., -2., 1.],
                ..Default::default()
            };
            let screen = Vec3::new(0.45, -0.32, 0.);
            let matrix = view.matrix(2.);
            let depth = matrix.project_point3(view.center.into()).z;
            let world = matrix.inverse().project_point3(screen.with_z(depth));
            for lines in [1., -4., -100., 200.] {
                view.zoom_at(
                    lines,
                    (1. + screen.x) * 400.,
                    (1. - screen.y) * 200.,
                    800.,
                    400.,
                );
                let projected = view.matrix(2.).project_point3(world);
                assert!(
                    projected.truncate().distance(screen.truncate()) < 0.002,
                    "{mode}: {projected:?}"
                );
            }
        }
    }
}
