//! In-game controls use screen-height units (ten per viewport) so camera motion never moves them.
use crate::{Entity, UiKind, camera::View};
use glam::{Mat4, Quat, Vec3};
use uuid::Uuid;

pub(crate) const BASE: u128 = 0xa55e_5182_a385_45c3_a741_000000010000;
pub(crate) const WINDOW_ELEMENTS: usize = 16;
pub(crate) const MARGIN: f32 = 0.18;
pub(crate) const HEADER: f32 = 0.48;
const LOG_BODY: f32 = 0.99;

pub(crate) struct Screen<'a> {
    pub aspect: f32,
    view: &'a View,
    half_height: f32,
    inverse: Option<Mat4>,
}
impl<'a> Screen<'a> {
    pub fn new(view: &'a View, aspect: f32) -> Self {
        let (fitted_aspect, half_height) = if view.mode == "2d" && view.framing.has_projection() {
            let height = view.framing.virtual_resolution.map_or(4096, |r| r[1]);
            let width = (height as f32 * aspect).round().max(1.) as u32;
            let half = view.frame_2d(width, height).half_extent;
            (half[0] / half[1], half[1])
        } else {
            (aspect, view.zoom)
        };
        Self {
            view,
            aspect: fitted_aspect,
            half_height,
            inverse: (view.mode == "3d").then(|| view.matrix(aspect).inverse()),
        }
    }
    pub fn place(&self, entity: &mut Entity, center: [f32; 2], size: [f32; 2], layer: f32) {
        let (origin, rotation, unit) = if let Some(inverse) = self.inverse {
            let depth = 0.95 - (layer - 875.) * 0.003;
            let origin = inverse.project_point3(Vec3::new(0., 0., depth));
            let right = inverse.project_point3(Vec3::new(1. / self.aspect, 0., depth)) - origin;
            let up = inverse.project_point3(Vec3::new(0., 1., depth)) - origin;
            let rotation = Quat::from_mat3(&glam::Mat3::from_cols(
                right.normalize(),
                up.normalize(),
                right.cross(up).normalize(),
            ));
            (origin, rotation, up.length() / 5.)
        } else {
            (
                Vec3::from(self.view.center) + Vec3::Z * layer,
                Quat::from_rotation_z(self.view.framing.rotation),
                self.half_height / 5.,
            )
        };
        entity.parent = None;
        entity.transform = Default::default();
        entity.transform.position =
            (origin + rotation * Vec3::new(center[0] * unit, center[1] * unit, 0.)).to_array();
        entity.transform.rotation = rotation.to_array();
        entity.visual.as_mut().unwrap().size = [size[0] * unit, size[1] * unit, 1.];
    }
    pub fn control(
        &self,
        id: Uuid,
        kind: UiKind,
        caption: String,
        center: [f32; 2],
        size: [f32; 2],
        layer: f32,
        color: [f32; 4],
    ) -> Entity {
        let mut e = Entity::ui_control_with_id(id, kind, [0.; 3]);
        e.ui.as_mut().unwrap().caption = caption;
        e.visual.as_mut().unwrap().color = color;
        self.place(&mut e, center, size, layer);
        e
    }
}

/// An in-game debug window opened from the game menu.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DebugWindow {
    /// Runtime log window.
    #[default]
    Log,
    /// Profiler window; while visible, the runtime times each step.
    Profiler,
}
impl DebugWindow {
    pub(crate) const BOTH: [Self; 2] = [Self::Log, Self::Profiler];
    pub(crate) fn id(self, slot: usize) -> Uuid {
        Uuid::from_u128(BASE + (8 * self as usize + slot) as u128)
    }
    /// Returns the window whose header control has the entity ID `id`.
    pub fn from_header(id: Uuid) -> Option<Self> {
        Self::BOTH.into_iter().find(|w| w.id(1) == id)
    }
    pub(crate) fn from_fold(id: Uuid) -> Option<Self> {
        Self::BOTH.into_iter().find(|w| w.id(3) == id)
    }
}
/// The display state of one debug window.
#[derive(Clone, Debug, Default)]
pub struct WindowState {
    /// Whether the window is shown.
    pub visible: bool,
    /// Whether the window is folded to its header.
    pub minimized: bool,
    position: Option<[f32; 2]>,
}
/// The state of the log and profiler windows during play.
#[derive(Clone, Debug, Default)]
pub struct DebugWindows {
    windows: [WindowState; 2],
    pub(crate) front: DebugWindow,
}
impl DebugWindows {
    /// Returns the state of window `w`.
    pub fn get(&self, w: DebugWindow) -> &WindowState {
        &self.windows[w as usize]
    }
    pub(crate) fn set_visible(&mut self, w: DebugWindow, visible: bool) {
        self.windows[w as usize].visible = visible;
    }
    pub(crate) fn fold(&mut self, w: DebugWindow) {
        self.front = w;
        self.windows[w as usize].minimized = !self.get(w).minimized;
    }
    pub(crate) fn visible(&self) -> bool {
        self.windows.iter().any(|w| w.visible)
    }
    fn height(&self, w: DebugWindow) -> f32 {
        if self.get(w).minimized {
            HEADER
        } else {
            HEADER
                + match w {
                    DebugWindow::Log => LOG_BODY,
                    DebugWindow::Profiler => 0.64,
                }
        }
    }
    pub(crate) fn rect(&self, w: DebugWindow, aspect: f32) -> [f32; 4] {
        let width = 3.6_f32.min((aspect * 10. - MARGIN * 2.).max(0.1));
        let top = 1.08
            + if w == DebugWindow::Profiler
                && self.get(DebugWindow::Log).visible
                && self.get(DebugWindow::Log).position.is_none()
            {
                HEADER + LOG_BODY + 0.12
            } else {
                0.
            };
        let [x, y] = self.get(w).position.unwrap_or([MARGIN, top]);
        let height = self.height(w);
        [
            x.clamp(MARGIN, (10. * aspect - MARGIN - width).max(MARGIN)),
            y.clamp(MARGIN, 10. - MARGIN - height),
            width,
            height,
        ]
    }
    pub(crate) fn move_by(&mut self, w: DebugWindow, delta: [f32; 2], aspect: f32) {
        if !self.get(w).visible || !delta.iter().all(|v| v.is_finite()) {
            return;
        }
        self.front = w;
        if delta == [0.; 2] {
            return;
        }
        // Once a window is dragged, the other visible window keeps its screen position.
        let [x, y, width, height] = self.rect(w, aspect);
        let peer = if w == DebugWindow::Log {
            DebugWindow::Profiler
        } else {
            DebugWindow::Log
        };
        if self.get(peer).visible && self.get(peer).position.is_none() {
            let [x, y, _, _] = self.rect(peer, aspect);
            self.windows[peer as usize].position = Some([x, y]);
        }
        self.windows[w as usize].position = Some([
            (x + delta[0]).clamp(MARGIN, (10. * aspect - width - MARGIN).max(MARGIN)),
            (y + delta[1]).clamp(MARGIN, 10. - MARGIN - height),
        ]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Project,
        runtime::{Input, Runtime},
    };

    #[test]
    fn settings_and_diagnostic_windows_work_independently_across_moves_and_toggles() {
        let mut project = Project::new("Panels".into(), "platformer-2d").unwrap();
        project.settings.bindings.0[4].keys = [Some("KeyJ".into()), None];
        let mut gear = Entity::ui_control(UiKind::Button, [30., 80., 0.]);
        let u = gear.ui.as_mut().unwrap();
        u.settings_button = true;
        u.caption = "⚙".into();
        let gear_id = gear.id;
        project.scene.entities.push(gear);
        let mut rt = Runtime::new(&project).unwrap();
        let aspect = 16. / 9.;
        rt.record_presentation(0., 0, aspect);
        let click = |rt: &mut Runtime, id| {
            rt.step(
                1. / 60.,
                Input {
                    clicked_button: Some(id),
                    ..Default::default()
                },
            )
        };
        let find = |rt: &Runtime, prefix: &str| {
            rt.presentation_snapshot()
                .entities
                .into_iter()
                .find(|e| e.ui.as_ref().is_some_and(|u| u.caption.starts_with(prefix)))
                .unwrap()
                .id
        };
        let picked = |rt: &Runtime, x: f32, y: f32| {
            rt.play_camera()
                .unwrap_or_default()
                .pick(&rt.presentation_snapshot(), x, y, 1600., 900.)
                .unwrap()
        };
        assert_eq!(picked(&rt, 50., 50.), gear_id.to_string());
        click(&mut rt, gear_id);
        assert!(rt.options.opened);
        find(&rt, "이동 A/D, 점프 J");
        let logs = find(&rt, "디버그 로그 보기");
        click(&mut rt, logs);
        assert!(rt.options.windows.get(DebugWindow::Log).visible && !rt.options.debug);
        assert!(!rt.options.windows.get(DebugWindow::Profiler).visible);
        let profiler = find(&rt, "프로파일러 보기");
        click(&mut rt, profiler);
        rt.toggle_settings();
        let log_before = rt.options.windows.rect(DebugWindow::Log, aspect);
        let prof_before = rt.options.windows.rect(DebugWindow::Profiler, aspect);
        assert_eq!(log_before[0], prof_before[0]);
        assert!(prof_before[1] > log_before[1] + log_before[3]);
        let header = DebugWindow::Log.id(1);
        assert_eq!(
            picked(
                &rt,
                (log_before[0] + 0.6) * 90.,
                (log_before[1] + 0.2) * 90.
            ),
            header.to_string()
        );
        rt.move_debug_window(DebugWindow::Log, [5., 2.]);
        let log_after = rt.options.windows.rect(DebugWindow::Log, aspect);
        assert_eq!(log_after[0], log_before[0] + 5.);
        assert_eq!(
            rt.options.windows.rect(DebugWindow::Profiler, aspect),
            prof_before
        );
        let fold = DebugWindow::Log.id(3);
        assert_eq!(
            picked(
                &rt,
                (log_after[0] + log_after[2] - 0.2) * 90.,
                (log_after[1] + 0.20) * 90.
            ),
            fold.to_string()
        );
        click(&mut rt, fold);
        assert!(rt.options.windows.get(DebugWindow::Log).minimized);
        assert_eq!(
            rt.options.windows.rect(DebugWindow::Profiler, aspect),
            prof_before
        );
        assert!(
            !rt.presentation_snapshot()
                .entities
                .iter()
                .any(|e| e.id == DebugWindow::Log.id(4))
        );
        assert!(
            rt.presentation_snapshot()
                .entities
                .iter()
                .any(|e| e.id == DebugWindow::Profiler.id(4))
        );
        click(&mut rt, fold);
        rt.toggle_debug();
        rt.toggle_debug();
        assert!(!rt.options.debug && rt.options.windows.get(DebugWindow::Log).visible);
        assert_eq!(rt.options.windows.rect(DebugWindow::Log, aspect), log_after);
        rt.toggle_settings();
        let logs = find(&rt, "디버그 로그 보기");
        click(&mut rt, logs);
        rt.toggle_settings();
        assert!(
            rt.options.windows.get(DebugWindow::Profiler).visible
                && !rt.options.windows.get(DebugWindow::Log).visible
        );
        rt.move_debug_window(DebugWindow::Profiler, [99., 99.]);
        let [x, y, w, h] = rt.options.windows.rect(DebugWindow::Profiler, 0.65);
        assert!(x >= 0. && x + w <= 6.5 && y + h <= 10.);
    }
}
