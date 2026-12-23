//! Opt-in development protocol only. A complete package is staged by mir dev before
//! publication. Runtime and render resources are prepared before replacing the live game.
use super::{Player, controls, menu};
use mir_engine::{
    package::{GamePackage, MAX_PACKAGE_BYTES},
    runtime::{PresentationFrame, Runtime},
};
use std::{
    fs,
    io::Read,
    path::PathBuf,
    time::{Duration, Instant},
};

pub(super) struct Session {
    root: PathBuf,
    attempted: u64,
    active: u64,
    presented: u64,
    next_poll: Instant,
}

pub(super) enum Update {
    Ended,
    Package(u64, PathBuf),
}

impl Session {
    pub(super) fn new(root: PathBuf) -> Self {
        Self {
            root,
            attempted: 1,
            active: 1,
            presented: 0,
            next_poll: Instant::now(),
        }
    }
    pub(super) fn next(&mut self) -> Option<Update> {
        let now = Instant::now();
        if now < self.next_poll {
            return None;
        }
        self.next_poll = now + Duration::from_millis(200);
        // The independent cleanup process removes the session even when the
        // coordinator is killed. A missing or unreadable marker alone is not EOF.
        let generation = match fs::read_to_string(self.root.join("generation")) {
            Ok(value) => value.parse::<u64>().ok()?,
            Err(_) if matches!(self.root.try_exists(), Ok(false)) => return Some(Update::Ended),
            Err(_) => return None,
        };
        if generation <= self.attempted {
            return None;
        }
        self.attempted = generation;
        Some(Update::Package(
            generation,
            self.root.join(format!("game-{generation}.json")),
        ))
    }
    fn acknowledge(&self, generation: u64) {
        let _ = fs::write(self.root.join("ack"), generation.to_string());
    }
}

impl Player {
    pub(super) fn report_dev_presentation(&mut self) {
        use winit::raw_window_handle::HasWindowHandle;
        let (Some(dev), Some(window), Some(renderer)) =
            (&mut self.dev, &self.window, &self.renderer) else { return; };
        if dev.presented == dev.active { return; }
        dev.presented = dev.active;
        eprintln!("mir-player dev: presented generation {} pid={} window={:?} native={:?} backend={:?} frames={}",
            dev.active, std::process::id(), window.id(),
            window.window_handle().map(|handle| handle.as_raw()),
            renderer.adapter_backend, renderer.presented_frames);
    }

    pub(super) fn apply_dev_reload(&mut self, generation: u64, path: PathBuf) {
        let result = (|| {
            let mut bytes = Vec::new();
            fs::File::open(path)
                .map_err(|e| e.to_string())?
                .take(MAX_PACKAGE_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
                .map_err(|e| e.to_string())?;
            let game = GamePackage::from_json(&bytes)?;
            if game.project.id != self.project.id {
                return Err("Package belongs to another project".into());
            }
            self.replace_dev_game(game)
        })();
        self.dev.as_ref().unwrap().acknowledge(generation);
        match result {
            Ok(()) => {
                self.dev.as_mut().unwrap().active = generation;
                eprintln!("mir-player dev: applied generation {generation}; restarted game state, kept window");
            }
            Err(error) => eprintln!(
                "mir-player dev: rejected generation {generation}: {error}; retained prior game"
            ),
        }
    }

    fn replace_dev_game(&mut self, game: GamePackage) -> Result<(), String> {
        let project = game.project.clone();
        let mut runtime = Runtime::new(&project)?;
        runtime.prepare_deployment()?;
        runtime.options.set_audio_available(cfg!(feature = "audio"));
        let window = self
            .window
            .as_ref()
            .ok_or("Development window not available")?
            .clone();
        // Keep the exact native surface and device; only game-specific resources
        // change. A rejected package leaves the previous renderer intact.
        self.renderer.as_mut().ok_or("Development renderer unavailable")?
            .replace_development_package(&game, &runtime, &self.view, self.graphics_baseline)?;
        let frame_scene = runtime.active_scene().id;
        let mut spare_frames: Vec<_> = project
            .scenes()
            .filter(|scene| scene.id != frame_scene)
            .map(|scene| (scene.id, PresentationFrame::default()))
            .collect();
        for world in runtime.prepared_worlds().skip(1) {
            if let Some((_, frame)) = spare_frames
                .iter_mut()
                .find(|(id, _)| *id == world.active_scene().id)
            {
                frame.update(world, &world.play_camera().unwrap_or_default());
            }
        }
        #[cfg(feature = "audio")]
        {
            let mut audio =
                mir_engine::audio::GameAudio::new(&project, |path| game.sound_bytes(path));
            for warning in audio.enter(runtime.active_scene(), |path| game.sound_bytes(path)) {
                eprintln!("Audio warning ({}): {}", warning.file, warning.message);
            }
            self.audio = audio;
        }
        self.set_ui_focus(None);
        self.controls = controls::Controls::new(&project.settings.bindings);
        self.focus_buttons = Vec::with_capacity(
            project
                .scenes()
                .map(|s| s.entities.len())
                .max()
                .unwrap_or(0)
                .max(menu::SETTINGS_BUTTON_CAPACITY),
        );
        self.scoped_text_input = project
            .scenes()
            .flat_map(|scene| &scene.entities)
            .any(|entity| {
                entity
                    .ui
                    .as_ref()
                    .is_some_and(|ui| ui.kind == mir_engine::UiKind::TextField)
            });
        self.ui_actions.clear();
        self.pressed_button = None;
        self.menu_focus = None;
        self.text_entry = menu::TextEntry::default();
        self.composition_caption.clear();
        self.material_warnings.clear();
        self.renderer_recovery_attempted = false;
        self.game = game;
        self.project = project;
        self.runtime = runtime;
        self.frame_scene = frame_scene;
        self.spare_frames = spare_frames;
        self.frame = PresentationFrame::default();
        self.prepare_scene_frame();
        self.last = Instant::now();
        self.last_presentation = self.last;
        self.accumulator = 0.;
        self.redraw_dirty = true;
        window.set_title(self.project.game_title());
        self.sync_ime();
        window.request_redraw();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_session_directory_removal_ends_development_play() {
        let folder = tempfile::tempdir().unwrap();
        let marker = folder.path().join("generation");
        let mut session = Session::new(folder.path().to_owned());
        let mut poll = || {
            session.next_poll = Instant::now();
            session.next()
        };

        fs::write(&marker, "1").unwrap();
        assert!(poll().is_none());
        fs::remove_file(&marker).unwrap();
        assert!(poll().is_none());
        fs::write(&marker, "invalid").unwrap();
        assert!(poll().is_none());
        fs::write(&marker, "2").unwrap();
        assert!(matches!(
            poll(),
            Some(Update::Package(2, path)) if path == folder.path().join("game-2.json")
        ));
        assert!(poll().is_none());
        folder.close().unwrap();
        assert!(matches!(poll(), Some(Update::Ended)));
    }
}
