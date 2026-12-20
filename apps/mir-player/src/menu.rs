use mir_engine::{
    Scene, UiKind,
    authoring::GameOptions,
    render::View,
    runtime::{PresentationFrame, ROOM_RESTART_CONTROL, Runtime},
};
use uuid::Uuid;

use crate::graphics::{GraphicsApi, GraphicsPreferences};

pub const SETTINGS_BUTTON_CAPACITY: usize = GameOptions::PANEL_ELEMENTS + 4;

pub(super) enum UiAction {
    Click(Uuid),
    Text(String),
}

impl UiAction {
    pub fn apply(self, frame: &mut mir_engine::input::InputFrame) {
        match self {
            Self::Click(id) => frame.clicked_button = Some(id),
            Self::Text(text) => frame.device.push_text(&text),
        }
    }
}

#[derive(Default)]
pub(super) struct TextEntry {
    pub field: Option<Uuid>,
    pub preedit: String,
    ime_enabled: bool,
}

impl TextEntry {
    pub fn select(&mut self, field: Option<Uuid>) -> bool {
        if self.field == field {
            return false;
        }
        self.field = field;
        self.preedit.clear();
        true
    }

    pub fn update_preedit(&mut self, value: &str) {
        self.preedit.clear();
        if self.ime_enabled {
            self.preedit.extend(value.chars().filter(|ch| !ch.is_control()).take(64));
        }
    }

    pub fn allow_ime(&mut self, allow: bool) -> bool {
        if self.ime_enabled == allow {
            return false;
        }
        self.ime_enabled = allow;
        if !allow {
            self.preedit.clear();
        }
        true
    }

    pub fn commit(&mut self) -> bool {
        self.preedit.clear();
        self.ime_enabled
    }
}

pub fn scene<'a>(
    frame: &'a mut PresentationFrame,
    runtime: &Runtime,
    view: &View,
    graphics: &GraphicsPreferences,
) -> &'a mut Scene {
    let panel = runtime
        .options
        .opened
        .then(|| graphics.panel(runtime.options.language))
        .flatten();
    frame.update_mut_with_graphics_api(runtime, view, panel)
}

pub fn focus_order(scene: &Scene, options: &GameOptions, buttons: &mut Vec<Uuid>) {
    buttons.clear();
    if options.opened {
        buttons.extend(options.focus_order());
        buttons.extend(scene.entities.iter().filter_map(|entity| {
            entity.ui.as_ref().filter(|ui| ui.kind == UiKind::Button)?;
            GraphicsApi::from_control(entity.id).map(|_| entity.id)
        }));
        return;
    }
    if scene
        .entities
        .iter()
        .any(|entity| entity.id == ROOM_RESTART_CONTROL)
    {
        buttons.push(ROOM_RESTART_CONTROL);
        return;
    }
    buttons.extend(
        scene
            .entities
            .iter()
            .filter(|entity| {
                entity.visual.as_ref().is_some_and(|visual| visual.color[3] > 0.)
                    && entity
                        .ui
                        .as_ref()
                        .is_some_and(|ui| ui.kind.focusable())
                    && mir_engine::hud::DebugWindow::from_header(entity.id).is_none()
            })
            .map(|entity| entity.id),
    );
}

pub fn pointer_target(
    scene: &Scene,
    view: &View,
    targets: &[Uuid],
    pixel: [f32; 2],
    size: [f32; 2],
) -> Option<Uuid> {
    view.pick_visible(scene, pixel[0], pixel[1], size[0], size[1], |id| {
        targets.contains(&id) || mir_engine::hud::DebugWindow::from_header(id).is_some()
    })
}

pub fn move_focus(buttons: &[Uuid], focus: Option<Uuid>, backwards: bool) -> Option<Uuid> {
    let current = focus.and_then(|id| buttons.iter().position(|&candidate| candidate == id));
    if backwards {
        return current
            .and_then(|index| index.checked_sub(1))
            .and_then(|index| buttons.get(index))
            .or_else(|| buttons.last())
            .copied();
    }
    current
        .and_then(|index| buttons.get(index + 1))
        .or_else(|| buttons.first())
        .copied()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mir_engine::{
        render::View,
        runtime::{Input, PresentationFrame, Runtime},
    };

    #[test]
    fn authored_title_and_settings_use_visible_buttons_in_reading_order() {
        let project = mir_engine::authoring::title_project("Title".into()).unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        let mut frame = PresentationFrame::default();
        let view = View::default();
        let title = frame.update(&runtime, &view);
        let mut buttons = Vec::new();
        focus_order(title, &runtime.options, &mut buttons);
        assert_eq!(buttons.len(), 2);
        assert_eq!(move_focus(&buttons, None, false), Some(buttons[0]));
        assert_eq!(
            move_focus(&buttons, Some(buttons[0]), true),
            Some(buttons[1])
        );
        assert_eq!(
            move_focus(&buttons, Some(buttons[1]), false),
            Some(buttons[0])
        );
        let main = project
            .flow
            .links
            .iter()
            .find(|link| link.from == title.id)
            .unwrap()
            .to;
        assert_ne!(title.id, main);
        runtime.step(
            1. / 60.,
            Input {
                clicked_button: Some(buttons[0]),
                ..Default::default()
            },
        );
        for _ in 0..32 {
            runtime.step(1. / 60., Input::default());
        }
        assert_eq!(runtime.active_scene().id, main);

        runtime.record_presentation(0., 0, 640. / 400.);
        runtime.toggle_settings();
        let settings = frame.update(&runtime, &view);
        let mut options = Vec::new();
        focus_order(settings, &runtime.options, &mut options);
        assert!(!options.iter().any(|id| buttons.contains(id)));
        let mut focus = None;
        for &id in &options {
            focus = move_focus(&options, focus, false);
            assert_eq!(focus, Some(id));
            let button = settings
                .entities
                .iter()
                .find(|entity| entity.id == id)
                .unwrap();
            assert_eq!(button.ui.as_ref().unwrap().kind, UiKind::Button);
        }
        let scene_before_close = runtime.snapshot();
        runtime.activate_paused_control(options[0]);
        assert_eq!(runtime.snapshot(), scene_before_close);
        assert!(!runtime.options.opened);
    }

    #[test]
    fn pointer_and_tab_visit_the_same_visible_controls_at_minimum_size() {
        let mut project = mir_engine::Project::new("Focus".into(), "empty").unwrap();
        let field = mir_engine::Entity::ui_control(UiKind::TextField, [0., 0., 0.]);
        let mut hidden = mir_engine::Entity::ui_control(UiKind::Button, [0., 0., 0.1]);
        hidden.visual.as_mut().unwrap().color[3] = 0.;
        let overlay = mir_engine::Entity::ui_control(UiKind::Label, [0., 0., 0.2]);
        let button = mir_engine::Entity::ui_control(UiKind::Button, [0., -2., 0.]);
        let (field_id, button_id) = (field.id, button.id);
        project.scene.entities.extend([field, hidden, overlay, button]);
        let view = View { mode: "2d".into(), ..View::default() };
        let mut order = Vec::new();
        focus_order(&project.scene, &GameOptions::default(), &mut order);
        assert_eq!(order, [field_id, button_id]);
        assert_eq!(move_focus(&order, Some(button_id), false), Some(field_id));
        assert_eq!(pointer_target(&project.scene, &view, &order, [320., 200.], [640., 400.]), Some(field_id));
        assert_eq!(pointer_target(&project.scene, &view, &order, [500., 200.], [640., 400.]), None);
    }

    #[test]
    fn abandoning_a_field_rejects_the_native_cancel_commit() {
        let mut entry = TextEntry::default();
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        assert!(entry.select(Some(first)));
        assert!(entry.allow_ime(true));
        entry.update_preedit("한");
        assert!(entry.commit()); // Explicitly confirmed text is accepted.
        entry.update_preedit("글");
        assert!(entry.select(None));
        assert!(entry.allow_ime(false));
        assert!(entry.preedit.is_empty());
        // A native END callback during disassociation must not publish 글.
        assert!(!entry.commit());
        assert!(entry.select(Some(second)));
        assert!(entry.allow_ime(true));
        entry.update_preedit("새");
        assert!(entry.commit()); // The next field still accepts valid input.
    }

    #[test]
    fn korean_preedit_cancels_and_only_a_focused_window_accepts_commit() {
        let mut entry = TextEntry::default();
        assert!(!entry.commit());
        let field = Uuid::new_v4();
        assert!(entry.select(Some(field)));
        assert!(entry.allow_ime(true));
        entry.update_preedit("ㅎ");
        entry.update_preedit("한글");
        assert_eq!(entry.preedit, "한글");
        entry.update_preedit("");
        assert!(entry.preedit.is_empty());
        entry.update_preedit("한글");
        assert!(entry.commit());
        assert!(entry.preedit.is_empty());
        entry.update_preedit("ㅎ");
        assert!(entry.allow_ime(false));
        assert!(entry.preedit.is_empty());
        assert!(!entry.commit());
    }
}
