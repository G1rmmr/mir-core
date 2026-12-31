//! Session-only measurements and diagnostics for the in-game physics overlay.
use super::{
    Diagnostic,
    events::{Action, Event},
};
use crate::{
    Entity, Scene, UiKind,
    camera::View,
    fields::{self, Outline},
};
use std::collections::VecDeque;
use uuid::Uuid;

use crate::hud::{BASE, DebugWindow, HEADER, Screen};
pub(crate) const MAX_WIRES: usize = 2048;
pub(crate) const HUD_ELEMENTS: usize = crate::hud::WINDOW_ELEMENTS;
pub(crate) fn is_overlay(id: Uuid) -> bool {
    (BASE..BASE + (HUD_ELEMENTS + MAX_WIRES) as u128).contains(&id.as_u128())
}
pub(crate) fn is_wire(id: Uuid) -> bool {
    is_overlay(id) && id.as_u128() >= BASE + HUD_ELEMENTS as u128
}

struct LogLine {
    tick: u64,
    message: LogMessage,
}
enum LogMessage {
    Scene(std::sync::Arc<str>),
    Enabled,
    Jump,
    Dash,
    Goal,
    Achievement,
    Warning(WarningText),
}
// At most 55 Unicode scalars plus an ellipsis in each preallocated ring entry.
struct WarningText {
    chars: [char; 56],
    len: u8,
}

impl WarningText {
    fn capture(chars: impl Iterator<Item = char>) -> Self {
        let mut text = Self { chars: [' '; 56], len: 0 };
        for (i, c) in chars.take(56).enumerate() {
            text.chars[i] = if i == 55 { '\u{2026}' } else { c };
            text.len += 1;
        }
        text
    }
}

impl std::fmt::Display for WarningText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use std::fmt::Write;
        for &c in &self.chars[..self.len as usize] {
            f.write_char(c)?;
        }
        Ok(())
    }
}

impl LogLine {
    fn caption(&self, language: crate::localization::GameLanguage) -> String {
        let label = |ko, en, ja| language.text(ko, en, ja);
        let message = match &self.message {
            LogMessage::Scene(name) => format!("{}: {name}", label("씬", "Scene", "シーン")),
            LogMessage::Warning(msg) => format!("{}: {msg}", label("경고", "Warning", "警告")),
            LogMessage::Enabled => label("디버그 켬", "Debug enabled", "デバッグ有効").into(),
            LogMessage::Jump => label("점프 입력", "Jump pressed", "ジャンプ入力").into(),
            LogMessage::Dash => label("돌진 입력", "Dash pressed", "ダッシュ入力").into(),
            LogMessage::Goal => label("목표 도달", "Goal reached", "ゴール到達").into(),
            LogMessage::Achievement => label("도전과제 달성", "Achievement unlocked", "実績を解除").into(),
        };
        format!("#{}  {message}", self.tick)
    }
}

#[derive(Default)]
pub(super) struct Telemetry {
    pub(super) tick: u64,
    aspect: Option<f32>,
    active: bool,
    profiling: bool,
    frame_total: f64,
    frames: u32,
    frame_ms: Option<f64>,
    tick_total: f64,
    ticks: u32,
    tick_ms: Option<f64>,
    diagnostics_read: usize,
    lines: VecDeque<LogLine>,
}
impl Telemetry {
    pub(super) fn restart_log(&mut self, scene: &std::sync::Arc<str>) {
        self.lines.clear();
        let lines = std::mem::take(&mut self.lines);
        *self = Self { lines, ..Default::default() };
        self.enter(scene);
    }


    fn push(&mut self, message: LogMessage) {
        if self.lines.len() == 32 {
            self.lines.pop_front();
        }
        self.lines.push_back(LogLine {
            tick: self.tick,
            message,
        });
    }
    pub(super) fn enter(&mut self, scene: &std::sync::Arc<str>) {
        self.diagnostics_read = 0;
        self.lines.reserve(32 - self.lines.len());
        self.push(LogMessage::Scene(scene.clone()));
    }
    pub(super) fn mode(&mut self, options: &crate::authoring::GameOptions) {
        let active = options.any_debug();
        if active && !self.active {
            self.push(LogMessage::Enabled);
        }
        self.active = active;
        let profiling = options.windows.get(DebugWindow::Profiler).visible;
        if profiling != self.profiling {
            self.profiling = profiling;
            self.frames = 0;
            self.frame_total = 0.;
            self.ticks = 0;
            self.tick_total = 0.;
            self.frame_ms = None;
            self.tick_ms = None;
        }
    }
    pub(super) fn presentation(&mut self, elapsed_ms: f64, frames: u32, aspect: f32) {
        if aspect.is_finite() && aspect > 0. {
            self.aspect = Some(aspect);
        }
        if !self.profiling || frames == 0 || !elapsed_ms.is_finite() || elapsed_ms <= 0. {
            return;
        }
        self.frame_total += elapsed_ms;
        self.frames = self.frames.saturating_add(frames);
        if self.frame_total >= 400. {
            self.frame_ms = Some(self.frame_total / f64::from(self.frames));
            self.frames = 0;
            self.frame_total = 0.;
        }
    }
    pub(super) fn finish(
        &mut self,
        elapsed_ms: Option<f64>,
        events: &[Event],
        diagnostics: &[Diagnostic],
    ) {
        if let Some(ms) = elapsed_ms {
            self.tick_total += ms;
            self.ticks += 1;
            if self.ticks >= 24 {
                self.tick_ms = Some(self.tick_total / f64::from(self.ticks));
                self.ticks = 0;
                self.tick_total = 0.;
            }
        }
        if self.active {
            for e in events {
                match e {
                    Event::ActionChanged {
                        action: Action::Jump,
                        pressed: true,
                    } => self.push(LogMessage::Jump),
                    Event::ActionChanged {
                        action: Action::Dash,
                        pressed: true,
                    } => self.push(LogMessage::Dash),
                    Event::GoalReached { .. } => self.push(LogMessage::Goal),
                    Event::AchievementUnlocked { .. } => self.push(LogMessage::Achievement),
                    _ => {}
                }
            }
        }
        for d in &diagnostics[self.diagnostics_read.min(diagnostics.len())..] {
            let chars = d
                .file
                .chars()
                .chain(": ".chars())
                .chain(d.message.chars())
                .map(|c| if c.is_control() { ' ' } else { c });
            self.push(LogMessage::Warning(WarningText::capture(chars)));
        }
        self.diagnostics_read = diagnostics.len();
    }
    pub(super) fn aspect(&self) -> f32 {
        self.aspect.unwrap_or(16. / 9.)
    }
    fn wires(&self, scene: &mut Scene, view: &View) {
        let aspect = self.aspect();
        let unit = view.zoom / 5.;
        let z = view.center[2];
        let projection = view.matrix(aspect);
        let perspective = view.mode == "3d";
        let mut wires = Vec::new();
        fields::outlines(scene, |kind, points| {
            let edges = points.len().saturating_sub(1);
            if edges == 0 || wires.len() + edges > MAX_WIRES {
                return;
            }
            let clip = |p: &glam::Vec3| projection * p.extend(1.);
            let outside = |test: fn(glam::Vec4) -> bool| points.iter().map(clip).all(test);
            if outside(|p| p.x < -p.w)
                || outside(|p| p.x > p.w)
                || outside(|p| p.y < -p.w)
                || outside(|p| p.y > p.w)
                || outside(|p| p.z < 0.)
                || outside(|p| p.z > p.w)
            {
                return;
            }
            let color = match kind {
                Outline::Static => [0.26, 0.87, 0.59, 0.92],
                Outline::Dynamic => [1.00, 0.70, 0.22, 1.0],
                Outline::Joint => [0.23, 0.89, 0.91, 1.0],
                Outline::Audio => [0.78, 0.57, 0.95, 0.90],
                Outline::Field => [0.28, 0.72, 1.00, 0.90],
            };
            for pair in points.windows(2) {
                let (a, b) = (pair[0], pair[1]);
                let delta = b - a;
                let mid = (a + b) * 0.5;
                let id = Uuid::from_u128(BASE + HUD_ELEMENTS as u128 + wires.len() as u128);
                let mut e = Entity::sprite_with_id(
                    id,
                    "Debug outline",
                    [mid.x, mid.y, if perspective { mid.z } else { z + 860. }],
                    [delta.truncate().length().max(0.001), 0.023 * unit, 1.],
                    color,
                );
                e.visual.as_mut().unwrap().unlit = true;
                e.transform.rotation =
                    glam::Quat::from_rotation_z(delta.y.atan2(delta.x)).to_array();
                wires.push(e);
            }
        });
        scene.entities.extend(wires);
    }
    pub(super) fn overlay(
        &self,
        scene: &mut Scene,
        view: &View,
        options: &crate::authoring::GameOptions,
    ) {
        if options.debug {
            self.wires(scene, view);
        }
        let screen = Screen::new(view, self.aspect());
        let label = |ko: &str, en: &str, ja: &str| options.language.text(ko, en, ja).to_owned();
        for window in DebugWindow::BOTH {
            let state = options.windows.get(window);
            if !state.visible {
                continue;
            }
            let [left, top, width, height] = options.windows.rect(window, screen.aspect);
            let x = left - 5. * screen.aspect;
            let y = 5. - top;
            let z: f32 = if options.windows.front == window {
                885.
            } else {
                880.
            };
            let ink = [0.92, 0.95, 0.97, 1.];
            let mut add = |slot, kind, caption, cx, cy, w, h, layer, color| {
                scene.entities.push(screen.control(
                    window.id(slot),
                    kind,
                    caption,
                    [x + cx, y - cy, z + layer],
                    [w, h],
                    color,
                ))
            };
            add(
                0,
                UiKind::Panel,
                String::new(),
                width / 2.,
                height / 2.,
                width,
                height,
                0.,
                [0.045, 0.056, 0.067, 0.72],
            );
            let fold = HEADER.min(width * 0.28);
            let grip = width - fold;
            add(
                1,
                UiKind::Button,
                String::new(),
                grip / 2.,
                HEADER / 2.,
                grip,
                HEADER,
                1.,
                [0.11, 0.13, 0.15, 0.70],
            );
            let title = match window {
                DebugWindow::Log => label("디버그 로그", "Debug log", "デバッグログ"),
                DebugWindow::Profiler => label("프로파일러", "Profiler", "プロファイラー"),
            };
            add(
                2,
                UiKind::Label,
                title,
                grip / 2.,
                HEADER / 2.,
                grip * 0.91,
                0.24,
                2.,
                ink,
            );
            add(
                3,
                UiKind::Button,
                if state.minimized { "+" } else { "−" }.into(),
                width - fold / 2.,
                HEADER / 2.,
                fold,
                HEADER,
                2.,
                [0.14, 0.16, 0.18, 0.83],
            );
            if state.minimized {
                continue;
            }
            let mut row = |i: usize, caption| {
                add(
                    4 + i,
                    UiKind::Label,
                    caption,
                    width / 2.,
                    HEADER + 0.18 + i as f32 * 0.227,
                    width * 0.94,
                    0.222,
                    1.,
                    ink,
                )
            };
            match window {
                DebugWindow::Log => {
                    for (i, line) in self.lines.iter().rev().take(4).enumerate() {
                        row(i, line.caption(options.language));
                    }
                }
                DebugWindow::Profiler => {
                    row(
                        0,
                        self.frame_ms.map_or_else(
                            || label("프레임 측정 중…", "Measuring frames…", "フレーム計測中…"),
                            |ms| format!("{:.0} FPS, {:.2} ms", 1000. / ms, ms),
                        ),
                    );
                    row(
                        1,
                        self.tick_ms.map_or_else(
                            || label("시뮬레이션 측정 중…", "Measuring simulation…", "シミュレーション計測中…"),
                            |ms| {
                                let time = if ms < 0.1 {
                                    format!("{:.1} µs", ms * 1000.)
                                } else {
                                    format!("{ms:.2} ms")
                                };
                                format!("{}  {time}", label("시뮬레이션", "Simulation", "シミュレーション"))
                            },
                        ),
                    );
                }
            }
        }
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
    fn toggle_shows_actual_samples_and_events_without_changing_the_world() {
        let project = Project::new("Demo".into(), "platformer-2d").unwrap();
        let mut game = Runtime::new(&project).unwrap();
        let mut baseline = Runtime::new(&project).unwrap();
        let captions = |scene: Scene| {
            scene
                .entities
                .into_iter()
                .filter(|e| is_overlay(e.id))
                .filter_map(|e| e.ui.map(|u| u.caption))
                .collect::<Vec<_>>()
        };
        game.toggle_debug();
        let before = game.presentation_snapshot();
        assert!(before.entities.iter().any(|e| is_wire(e.id)));
        assert!(captions(before).iter().any(|c| c.contains("측정 중")));
        for tick in 0..30 {
            let input = Input {
                move_x: 1.,
                jump: tick == 25,
                dash: tick == 27,
                ..Default::default()
            };
            game.step(1. / 60., input.clone());
            baseline.step(1. / 60., input);
        }
        // Exactly 25 successful presentations over half a second while physics took 30 steps.
        game.record_presentation(500., 25, 16. / 9.);
        let labels = captions(game.presentation_snapshot());
        for expected in [
            "50 FPS, 20.00 ms",
            "시뮬레이션  ",
            "#26  점프 입력",
            "#28  돌진 입력",
        ] {
            assert!(
                labels.iter().any(|s| s.contains(expected)),
                "{expected} missing from {labels:?}"
            );
        }
        game.toggle_debug();
        assert!(
            game.presentation_snapshot()
                .entities
                .iter()
                .all(|e| !is_overlay(e.id))
        );
        assert_eq!(game.snapshot(), baseline.snapshot());
        game.toggle_debug();
        assert!(
            captions(game.presentation_snapshot())
                .iter()
                .any(|c| c.contains("프레임 측정 중"))
        );
    }
    #[test]
    fn debug_cards_stay_inside_a_panned_perspective_view() {
        let p = Project::new("Perspective".into(), "platformer-2d").unwrap();
        let mut rt = Runtime::new(&p).unwrap();
        rt.toggle_debug();
        let view = View {
            mode: "3d".into(),
            center: [4., 3., 2.],
            pitch: -0.8,
            yaw: 0.9,
            ..Default::default()
        };
        for aspect in [0.7, 2.1] {
            rt.record_presentation(0., 0, aspect);
            let scene = rt.presentation_snapshot_for(&view);
            let matrices = scene.world_matrices();
            let mut panels = 0;
            for e in scene
                .entities
                .iter()
                .filter(|e| is_overlay(e.id) && e.ui.is_some())
            {
                if e.ui.as_ref().unwrap().kind == UiKind::Panel {
                    panels += 1;
                }
                let size = glam::Vec3::from(e.visual.as_ref().unwrap().size);
                let clip = view.matrix(aspect) * matrices[&e.id];
                for corner in [[-0.5, -0.5, 0.], [0.5, 0.5, 0.]] {
                    let ndc = clip.project_point3(glam::Vec3::from(corner) * size);
                    assert!(
                        ndc.x.abs() < 1. && ndc.y.abs() < 1. && (0. ..1.).contains(&ndc.z),
                        "{ndc:?}"
                    );
                }
            }
            assert_eq!(panels, 2);
        }
    }

    #[test]
    fn overlays_allow_clicks_through_and_report_diagnostics_once() {
        let mut p = Project::new("HUD".into(), "empty").unwrap();
        let mut button = Entity::ui_control(UiKind::Button, [0., 0., 0.]);
        button.visual.as_mut().unwrap().size = [60., 60., 1.];
        let id = button.id;
        p.scene.entities.push(button);
        let mut rt = Runtime::new(&p).unwrap();
        rt.toggle_debug();
        rt.diagnostics.push(Diagnostic {
            severity: crate::runtime::DiagnosticSeverity::Error,
            entity: None,
            file: "sound.wav".into(),
            message: "decode failed".into(),
        });
        rt.step(1. / 60., Input::default());
        rt.step(1. / 60., Input::default());
        rt.record_presentation(0., 0, 0.75);
        let view = View::default();
        let scene = rt.presentation_snapshot();
        let lines: Vec<_> = scene
            .entities
            .iter()
            .filter_map(|e| e.ui.as_ref())
            .map(|u| &u.caption)
            .collect();
        assert_eq!(lines.iter().filter(|s| s.contains("sound.wav")).count(), 1);
        for e in scene.entities.iter().filter(|e| is_overlay(e.id)) {
            let clip = view
                .matrix(0.75)
                .project_point3(e.transform.position.into());
            let x = (clip.x + 1.) * 150.;
            let y = (1. - clip.y) * 200.;
            let hit = view.pick(&scene, x, y, 300., 400.).unwrap();
            if e.ui.as_ref().is_some_and(|u| u.kind == UiKind::Button) {
                assert_eq!(hit, e.id.to_string());
            } else {
                assert!(
                    hit == id.to_string()
                        || DebugWindow::from_header(hit.parse().unwrap()).is_some()
                );
            }
        }
        for i in 0..40 {
            rt.telemetry.push(LogMessage::Scene(format!("test {i}").into()));
        }
        assert_eq!(rt.telemetry.lines.len(), 32);
    }
}
