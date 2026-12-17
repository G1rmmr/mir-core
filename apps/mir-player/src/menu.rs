use mir_engine::{
    Scene, UiKind,
    authoring::GameOptions,
    render::View,
    runtime::{PresentationFrame, ROOM_RESTART_CONTROL, Runtime},
};
use uuid::Uuid;

use crate::graphics::{GraphicsApi, GraphicsPreferences};

pub const SETTINGS_BUTTON_CAPACITY: usize = GameOptions::PANEL_ELEMENTS + 4;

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

pub fn button_order(scene: &Scene, options: &GameOptions, buttons: &mut Vec<Uuid>) {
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
                entity.visual.is_some()
                    && entity
                        .ui
                        .as_ref()
                        .is_some_and(|ui| ui.kind == UiKind::Button)
                    && mir_engine::hud::DebugWindow::from_header(entity.id).is_none()
            })
            .map(|entity| entity.id),
    );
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
        button_order(title, &runtime.options, &mut buttons);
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
        button_order(settings, &runtime.options, &mut options);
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
}
