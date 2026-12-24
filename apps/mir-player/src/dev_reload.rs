//! Opt-in development protocol only. A complete package is staged by mir dev before
//! publication. Runtime and render resources are prepared before replacing the live game.
use super::{Player, controls, menu};
use mir_engine::{
    package::{GamePackage, MAX_PACKAGE_BYTES},
    runtime::{PresentationFrame, Runtime},
};
use uuid::Uuid;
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

/// Only explicitly opted-in numeric variables and individual same-size PNG/font
/// content changes are safe to apply to an existing simulation. Everything
/// else uses the existing transactional restart path.
#[derive(Debug, PartialEq)]
enum ReloadPlan {
    Preserve { assets: bool, tuning: Vec<(Uuid, f64)> },
    Restart(&'static str),
}

fn plan(old: &GamePackage, new: &GamePackage) -> Result<ReloadPlan, String> {
    use mir_engine::runtime::checkpoint::game_id;
    if old.atlas != new.atlas {
        return Ok(ReloadPlan::Restart("atlas changed"));
    }
    if old.sounds != new.sounds {
        return Ok(ReloadPlan::Restart("audio changed"));
    }
    if !old.textures.keys().eq(new.textures.keys())
        || !old.ui_fonts.keys().eq(new.ui_fonts.keys())
        || !old.project.textures.keys().eq(new.project.textures.keys())
    {
        return Ok(ReloadPlan::Restart("asset catalog changed"));
    }
    let mut normalized = new.project.clone();
    for (id, texture) in &mut normalized.textures {
        let previous = &old.project.textures[id];
        if texture.width != previous.width || texture.height != previous.height {
            return Ok(ReloadPlan::Restart("texture dimensions changed"));
        }
        if texture.sha256 != previous.sha256 {
            // Only individually stored PNG bytes may change, not atlased/streamed data.
            if !old.textures.contains_key(id) || !new.textures.contains_key(id) {
                return Ok(ReloadPlan::Restart("non-inline texture changed"));
            }
            if old.project.settings.game_icons.values().any(|icon| icon == id) {
                return Ok(ReloadPlan::Restart("game icon changed"));
            }
            texture.sha256.clone_from(&previous.sha256);
        }
    }
    let mut tuning = Vec::new();
    for (id, value) in &mut normalized.settings.game_variables {
        if let Some(previous) = old.project.settings.game_variables.get(id)
            && value.name == previous.name
            && value.name.starts_with("tuning_")
            && value.initial != previous.initial
        {
            tuning.push((*id, value.initial));
            value.initial = previous.initial;
        }
    }
    if game_id(&normalized)? != game_id(&old.project)? {
        return Ok(ReloadPlan::Restart("structure, script, physics or non-tuning settings changed"));
    }
    Ok(ReloadPlan::Preserve {
        assets: old.textures != new.textures || old.ui_fonts != new.ui_fonts,
        tuning,
    })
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
        let result: Result<&str, String> = (|| {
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
            match plan(&self.game, &game)? {
                ReloadPlan::Preserve { assets, tuning } => {
                    if !self.runtime.can_apply_development_tuning(&tuning) {
                        return Err("Development tuning targets are unavailable".into());
                    }
                    if assets {
                        self.renderer.as_mut().ok_or("Development renderer unavailable")?
                            .replace_development_package(&game, &self.runtime, &self.view, self.graphics_baseline)?;
                    }
                    // The runtime has not stepped since validation; resource staging only
                    // borrows it. No fallible work remains after changing these values.
                    let applied = self.runtime.apply_development_tuning(&tuning);
                    debug_assert!(applied);
                    self.project = game.project.clone();
                    self.game = game;
                    self.prepare_scene_frame();
                    self.redraw_dirty = true;
                    if let Some(window) = &self.window { window.request_redraw(); }
                    Ok("preserved game state")
                }
                ReloadPlan::Restart(reason) => {
                    self.replace_dev_game(game)?;
                    eprintln!("mir-player dev: restart reason: {reason}");
                    Ok("restarted game state, kept window")
                }
            }
        })();
        self.dev.as_ref().unwrap().acknowledge(generation);
        match result {
            Ok(outcome) => {
                self.dev.as_mut().unwrap().active = generation;
                eprintln!("mir-player dev: applied generation {generation}; {outcome}");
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
    fn reload_plan_retains_only_compatible_asset_and_tuning_changes() {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        use mir_engine::{Project, gameplay::Variable, texture::{TextureAsset, DecodedTexture, encode_png}};
        let texture = Uuid::from_u128(1);
        let speed = Uuid::from_u128(2);
        let score = Uuid::from_u128(3);
        let mut project = Project::new("Reload".into(), "starter-2d").unwrap();
        project.settings.game_variables.insert(speed, Variable { name: "tuning_speed".into(), initial: 4. });
        project.settings.game_variables.insert(score, Variable { name: "score".into(), initial: 0. });
        project.scene.entities[0].visual.as_mut().unwrap().texture = Some(texture);
        let mut before = GamePackage::new(project);
        let replace = |game: &mut GamePackage, width, color| {
            let bytes = encode_png(&DecodedTexture { width, height: 1, rgba: vec![color; width as usize * 4] }).unwrap();
            game.project.textures.insert(texture, TextureAsset::from_png("sprite.png".into(), &bytes).unwrap());
            game.textures.insert(texture, STANDARD.encode(bytes));
            game.validate().unwrap();
        };
        replace(&mut before, 1, 255);
        let mut after = before.clone();
        replace(&mut after, 1, 32);
        after.project.settings.game_variables.get_mut(&speed).unwrap().initial = 8.;
        assert_eq!(plan(&before, &after).unwrap(), ReloadPlan::Preserve { assets: true, tuning: vec![(speed, 8.)] });
        after.project.settings.game_variables.get_mut(&score).unwrap().initial = 5.;
        assert!(matches!(plan(&before, &after).unwrap(), ReloadPlan::Restart(_)));
        after.project.settings.game_variables.get_mut(&score).unwrap().initial = 0.;
        replace(&mut after, 2, 32);
        assert_eq!(plan(&before, &after).unwrap(), ReloadPlan::Restart("texture dimensions changed"));
        let mut changed = before.clone();
        changed.project.name.push_str(" structure");
        assert!(matches!(plan(&before, &changed).unwrap(), ReloadPlan::Restart(_)));
        let mut fonts = before.clone();
        fonts.ui_fonts.insert("assets/test.ttf".into(), "old".into());
        let mut next = fonts.clone();
        next.ui_fonts.insert("assets/test.ttf".into(), "new".into());
        assert_eq!(plan(&fonts, &next).unwrap(), ReloadPlan::Preserve { assets: true, tuning: vec![] });
    }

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
