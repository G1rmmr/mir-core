pub mod network;
pub mod session;

use mir_engine::{
    Project, Scene,
    input::{BindingAction, InputFrame, MAX_CUSTOM_ACTIONS},
    package::{GamePackage, MAX_PROJECT_BYTES},
    runtime::{
        Input, Runtime,
        events::Event,
        exposure_trace::{PuzzleSample, read_bound_frames},
    },
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

const VERSION: u16 = 1;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityPackage {
    version: u16,
    project: Project,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct AuthorityTick<E = Vec<Event>> {
    pub tick: usize,
    pub puzzle: Option<PuzzleSample>,
    pub events: E,
}

impl AuthorityPackage {
    pub fn from_game(game: GamePackage) -> Result<Self, String> {
        // Validate the complete original package before pruning any source or asset.
        mir_engine::spawn_analysis::check_repack(&game)?;
        Self::strip_assets(game)
    }

    fn strip_assets(game: GamePackage) -> Result<Self, String> {
        let mut project = game.project;
        project.settings.icon = None;
        project.settings.game_icons.clear();
        project.settings.materials.clear();
        project.sound_clips.clear();
        project.sprite_sheets.clear();
        for prefab in project.prefabs.values_mut() {
            prune_entities(&mut prefab.entities);
        }
        for source in project.scripts.values_mut() {
            source.clear();
        }
        prune_scene(&mut project.scene);
        for scene in &mut project.flow.scenes {
            prune_scene(scene);
        }
        let animations: BTreeSet<_> = project
            .scenes()
            .flat_map(|scene| &scene.entities)
            .filter_map(|entity| entity.animation_asset)
            .collect();
        project
            .animation_assets
            .retain(|id, _| animations.contains(id));
        // Dimensions remain available for fixed-tick animation geometry and named sockets.
        let used = project.render_texture_ids();
        project.textures.retain(|id, _| used.contains(id));
        for asset in project.textures.values_mut() {
            asset.name = "Animation geometry".into();
        }
        let package = Self {
            version: VERSION,
            project,
        };
        package.validate()?;
        Ok(package)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() > MAX_PROJECT_BYTES {
            return Err("Authority document exceeds 8 MiB".into());
        }
        let package: Self = serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
        package.validate()?;
        Ok(package)
    }

    pub fn encode(&self) -> Result<Vec<u8>, String> {
        let bytes = serde_json::to_vec(self).map_err(|error| error.to_string())?;
        if bytes.len() > MAX_PROJECT_BYTES {
            return Err("Authority document exceeds 8 MiB".into());
        }
        Ok(bytes)
    }

    fn validate(&self) -> Result<(), String> {
        if self.version != VERSION {
            return Err(format!(
                "Authority document version {} is unsupported",
                self.version
            ));
        }
        if !self.project.sound_clips.is_empty()
            || !self.project.sprite_sheets.is_empty()
            || !self.project.settings.materials.is_empty()
            || self.project.settings.icon.is_some()
            || !self.project.settings.game_icons.is_empty()
            || self
                .project
                .scripts
                .values()
                .any(|source| !source.is_empty())
            || self.project.scenes().any(|scene| {
                !scene.post_process.is_empty()
                    || !scene.audio_mix.is_default()
                    || !scene.tile_clips.is_empty()
                    || scene
                        .tiles
                        .iter()
                        .any(|tile| tile.texture.is_some() || tile.region.is_some())
            })
            || self
                .project
                .scenes()
                .flat_map(|s| &s.entities)
                .chain(self.project.prefabs.values().flat_map(|p| &p.entities))
                .any(|e| {
                    e.sound.is_some()
                        || e.audio_volume.is_some()
                        || e.emitter.is_some()
                        || e.visual.as_ref().is_some_and(|v| {
                            v.texture.is_some()
                                || v.region.is_some()
                                || v.material_program.is_some()
                                || v.material_asset.is_some()
                                || v.animation.is_some()
                        })
                })
        {
            return Err("Authority document contains presentation assets".into());
        }
        self.project.validate()
    }

    pub fn runtime(&self) -> Result<Runtime, String> {
        Runtime::new(&self.project)
    }

    /// Validate the *whole* trace before publishing tick zero. Resolve named
    /// actions once per segment and report each ignored name once per recording.
    pub fn read_replay(
        &self,
        reader: impl std::io::Read,
        mut undeclared: impl FnMut(&str),
    ) -> Result<Vec<InputFrame>, String> {
        read_bound_frames(
            reader,
            &self.project.settings.bindings,
            AuthorityTick::validate_input,
            |name, _| undeclared(name),
        )
    }
}

impl AuthorityTick {
    /// Borrow the event batch for immediate replay output. The authority does
    /// not use the sprite samples that a full animation trace would collect.
    pub fn view(runtime: &Runtime, tick: usize) -> AuthorityTick<&[Event]> {
        AuthorityTick {
            tick,
            puzzle: PuzzleSample::capture(runtime),
            events: runtime.events.current(),
        }
    }

    pub fn capture(runtime: &Runtime, tick: usize) -> Self {
        let sample = Self::view(runtime, tick);
        Self {
            tick,
            puzzle: sample.puzzle,
            events: sample.events.to_vec(),
        }
    }

    /// Check original movement axes and action limits before client-side clamping.
    pub fn validate_input(input: &Input) -> Result<(), String> {
        if !(-1. ..=1.).contains(&input.move_x) || !(-1. ..=1.).contains(&input.move_y) {
            return Err("Authority input exceeds movement limits: move_x and move_y must be finite and in [-1, 1]".into());
        }
        if input.actions.len() > MAX_CUSTOM_ACTIONS {
            return Err(format!(
                "Authority input allows at most {MAX_CUSTOM_ACTIONS} named actions per tick"
            ));
        }
        for (index, name) in input.actions.iter().enumerate() {
            BindingAction::validate_name(name)
                .map_err(|e| format!("Invalid authority action at actions[{index}]: {e}"))?;
        }
        if let Some(frame) = input.frame.as_deref() {
            frame.validate(MAX_CUSTOM_ACTIONS)?;
        }
        Ok(())
    }

    /// Advance an individual named input, using the runtime's project action order.
    pub fn advance(runtime: &mut Runtime, tick: usize, input: Input) -> Result<Self, String> {
        Self::validate_input(&input)?;
        let frame = runtime.input_frame(&input);
        Self::advance_frame(runtime, tick, &frame)
    }

    /// Check indexed action slots before advancing, including on direct host calls.
    pub fn advance_frame(
        runtime: &mut Runtime,
        tick: usize,
        input: &InputFrame,
    ) -> Result<Self, String> {
        input.validate(runtime.action_count())?;
        runtime.step_frame(1. / 60., input);
        Ok(Self::capture(runtime, tick))
    }
}

fn prune_scene(scene: &mut Scene) {
    scene.post_process.clear();
    scene.audio_mix = Default::default();
    for sequence in &mut scene.sequences {
        sequence.cues.retain(|cue| {
            matches!(
                cue.action,
                mir_engine::direction::Action::Animation { .. }
                    | mir_engine::direction::Action::Gameplay { .. }
                    | mir_engine::direction::Action::DespawnSensorTarget
                    | mir_engine::direction::Action::Tween { .. }
            )
        });
        sequence.timing_constraints.clear();
    }
    scene.sequences.retain(|sequence| !sequence.cues.is_empty());
    prune_entities(&mut scene.entities);
    scene.tile_clips.clear();
    for tile in &mut scene.tiles {
        tile.texture = None;
        tile.region = None;
    }
}

fn prune_entities(entities: &mut [mir_engine::Entity]) {
    for entity in entities {
        entity.sound = None;
        entity.audio_volume = None;
        // Lights stay: they hold no assets, and light tweens in rules, graphs and scripts
        // must find them to run exactly as they do on clients.
        entity.emitter = None;
        if let Some(sequence) = &mut entity.door_sequence {
            sequence.sound = None;
            sequence.particles = 0;
        }
        if let Some(visual) = &mut entity.visual {
            visual.texture = None;
            visual.region = None;
            visual.material_asset = None;
            visual.material_program = None;
            visual.material = None;
            visual.animation = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mir_engine::{Entity, Sound2D, runtime::exposure_trace};

    #[test]
    fn replay_resolves_the_last_unicode_action_and_preserves_press_and_release() {
        use mir_engine::runtime::{checkpoint::state_hash, events::Action};
        let mut project = Project::new("Authority actions".into(), "empty").unwrap();
        let mut actions: Vec<_> = (0..MAX_CUSTOM_ACTIONS - 1)
            .map(|i| format!("action_{i}"))
            .collect();
        actions.push("빛".repeat(64)); // 64 Unicode characters, not 64 bytes.
        for name in &actions {
            project.settings.bindings.add(name).unwrap();
        }
        let mut standalone = Runtime::new(&project).unwrap();
        let mut game = GamePackage::new(project);
        game.record_pool_plan().unwrap();
        let package = AuthorityPackage::from_game(game).unwrap();
        let mut authority = package.runtime().unwrap();
        let trace = serde_json::to_vec(&serde_json::json!([
            {"ticks": 3, "move_x": 0., "move_y": 0., "jump": false, "actions": actions},
            {"ticks": 1, "move_x": 0., "move_y": 0., "jump": false}
        ])).unwrap();
        let frames = package
            .read_replay(trace.as_slice(), |name| panic!("{name}"))
            .unwrap();
        assert_eq!(frames.len(), 4);
        let last = MAX_CUSTOM_ACTIONS - 1;
        for (i, frame) in frames.iter().enumerate() {
            let held = i < 3;
            assert_eq!(frame.actions.contains(last), held);
            let tick = AuthorityTick::advance_frame(&mut authority, i + 1, frame).unwrap();
            standalone.step(
                1. / 60.,
                Input {
                    actions: if held { actions.clone() } else { vec![] },
                    ..Default::default()
                },
            );
            assert_eq!(tick, AuthorityTick::capture(&standalone, i + 1));
            let view = AuthorityTick::view(&authority, i + 1);
            assert_eq!(view.events.as_ptr(), authority.events.current().as_ptr());
            assert_eq!(
                serde_json::to_vec(&view).unwrap(),
                serde_json::to_vec(&tick).unwrap()
            );
            assert_eq!(
                tick.events.contains(&Event::ActionChanged {
                    action: Action::Custom(last),
                    pressed: held,
                }),
                i == 0 || i == 3
            );
        }
        assert_eq!(
            state_hash(&authority).unwrap(),
            state_hash(&standalone).unwrap()
        );
    }

    #[test]
    fn invalid_named_and_indexed_actions_do_not_advance_the_server() {
        use mir_engine::runtime::checkpoint::state_hash;
        let mut project = Project::new("Authority limits".into(), "empty").unwrap();
        project.settings.bindings.add("shoot").unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        let before = state_hash(&runtime).unwrap();
        for actions in [
            vec!["shoot".to_owned(); MAX_CUSTOM_ACTIONS + 1],
            vec!["빛".repeat(65)],
        ] {
            let input = Input {
                actions,
                ..Default::default()
            };
            assert!(AuthorityTick::advance(&mut runtime, 1, input).is_err());
        }
        let mut bad = InputFrame::default();
        bad.actions.insert(1);
        assert!(AuthorityTick::advance_frame(&mut runtime, 1, &bad).is_err());
        let mut bad = InputFrame::default();
        bad.analog[1] = 1;
        assert!(AuthorityTick::advance_frame(&mut runtime, 1, &bad).is_err());
        assert_eq!(state_hash(&runtime).unwrap(), before);
    }

    #[test]
    fn authority_rechecks_each_spawn_source_before_pruning() {
        use mir_engine::{direction::{Action, Cue, Sequence, Trigger}, gameplay::Command};
        let mut project = Project::new("Authority reservations".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let preview = GamePackage::new(project.clone());
        assert!(AuthorityPackage::from_game(preview).err().unwrap().contains("Rebuild"));
        for name in ["First", "Second"] {
            let mut shot = Entity::sprite(name, [0.; 3], [1.; 3], [1.; 4]);
            shot.gameplay.spawn_capacity = 1;
            let command = Command::Spawn {
                prototype: shot.id, offset: [0.; 2], velocity: [1.; 2],
            };
            project.scene.entities.push(shot);
            project.scene.sequences.push(Sequence {
                id: uuid::Uuid::new_v4(), name: name.into(),
                trigger: Trigger::ActionPressed { action: "jump".into() },
                repeat: true, condition: None, clock: Default::default(), timing_constraints: vec![],
                cues: vec![Cue {
                    id: uuid::Uuid::new_v4(), tick: 0, action: Action::Gameplay { command },
                }],
            });
        }
        let mut game = GamePackage::new(project);
        game.record_pool_plan().unwrap();
        for count in [2, 1] {
            let error = AuthorityPackage::from_game(game.clone()).err().unwrap();
            assert!(error.contains(&format!("risks={count} ")), "{error}");
            game.project.scene.sequences[count - 1].repeat = false;
        }
        AuthorityPackage::from_game(game).unwrap();
    }

    #[test]
    fn room_uses_the_same_fixed_tick_outcomes_without_audio_or_gpu_assets() {
        let mut project = Project::new("Authority room".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        project.scene = serde_json::from_str(include_str!(
            "../../../examples/pressure-plate-room/scenes/main.mirscene"
        ))
        .unwrap();
        let mut sound = Entity::empty("Decorative audio", [0.; 3]);
        sound.sound = Some(Sound2D {
            source: Some("assets/ambient.wav".into()),
            ..Default::default()
        });
        project.scene.entities.push(sound);
        let [tile_base, tile_frame] = [
            "00000000-0000-0000-0000-000000000001",
            "00000000-0000-0000-0000-000000000002",
        ]
        .map(|id| id.parse().unwrap());
        for id in [tile_base, tile_frame] {
            project.textures.insert(
                id,
                mir_engine::texture::TextureAsset::from_png(
                    "Tile".into(),
                    include_bytes!(
                        "../../../crates/mir-engine/tests/fixtures/architecture-baseline/a.png"
                    ),
                )
                .unwrap(),
            );
        }
        let region = mir_engine::texture::TextureRegion {
            x: 4,
            y: 0,
            width: 4,
            height: 4,
        };
        project.sprite_sheets.insert(
            tile_frame,
            mir_engine::texture::SpriteSheet::Grid {
                columns: 2,
                rows: 2,
            },
        );
        let mut decoration = Entity::sprite("Sheet", [0.; 3], [1.; 3], [1.; 4]);
        let visual = decoration.visual.as_mut().unwrap();
        visual.texture = Some(tile_frame);
        visual.region = Some(region);
        project.scene.entities.push(decoration);
        project.scene.tile_clips.insert(
            tile_base,
            mir_engine::authoring::FrameClip {
                frames: vec![tile_base, tile_frame],
                ..Default::default()
            },
        );
        project.scene.tiles.push(mir_engine::tilemap::Tile {
            cell: [20, 0],
            layer: mir_engine::tilemap::Layer::Ground,
            texture: Some(tile_base),
            region: None,
        });
        project.scene.tiles.push(mir_engine::tilemap::Tile {
            cell: [21, 0],
            layer: mir_engine::tilemap::Layer::Background,
            texture: Some(tile_frame),
            region: Some(region),
        });
        let game = GamePackage::new(project);
        let mut standalone = Runtime::new(&game.project).unwrap();
        // This fixture intentionally omits the PNGs and audio payloads to test
        // pruning alone. Such an incomplete package must fail the public entry.
        assert!(AuthorityPackage::from_game(game.clone()).is_err());
        let package = AuthorityPackage::strip_assets(game).unwrap();
        assert!(package.project.textures.is_empty());
        assert!(package.project.sprite_sheets.is_empty());
        assert!(
            package
                .project
                .scene
                .tiles
                .iter()
                .all(|tile| tile.region.is_none())
        );
        assert!(
            package
                .project
                .scene
                .entities
                .iter()
                .filter_map(|entity| entity.visual.as_ref())
                .all(|visual| visual.region.is_none())
        );
        assert!(package.project.scene.tile_clips.is_empty());
        assert_eq!(package.project.scene.tiles[0].cell, [20, 0]);
        let serialized = package.encode().unwrap();
        assert!(!String::from_utf8_lossy(&serialized).contains("ambient.wav"));
        let mut server = AuthorityPackage::decode(&serialized)
            .unwrap()
            .runtime()
            .unwrap();
        let replay = exposure_trace::read_inputs(
            include_bytes!("../../../examples/pressure-plate-room/replay.json").as_slice(),
        )
        .unwrap();
        for (index, input) in replay.into_iter().enumerate() {
            standalone.step(1. / 60., input.clone());
            let actual = AuthorityTick::advance(&mut server, index + 1, input).unwrap();
            assert_eq!(actual, AuthorityTick::capture(&standalone, index + 1));
        }
        assert!(
            AuthorityTick::advance(
                &mut server,
                246,
                Input {
                    move_x: f32::NAN,
                    ..Default::default()
                }
            )
            .is_err()
        );
    }

    #[test]
    fn light_tweens_in_graphs_keep_their_light_on_the_authority() {
        use mir_engine::{
            logic_graph::{Graph, Node, Operation},
            time::{Easing, TweenSpec, TweenTarget},
        };
        let mut project = Project::new("Authority light".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let mut lamp = Entity::empty("Lamp", [0.; 3]);
        lamp.light = Some(Default::default());
        let lamp_id = lamp.id;
        project.scene.entities.push(lamp);
        let node = uuid::Uuid::new_v4();
        project.scene.logic_graphs.push(Graph {
            id: uuid::Uuid::new_v4(),
            name: "Fade".into(),
            trigger: mir_engine::direction::Trigger::SceneStarted,
            repeat: false,
            entry: node,
            locals: [mir_engine::game_state::Value::Number(0.); mir_engine::logic_graph::LOCALS],
            nodes: vec![Node {
                id: node,
                position: [0; 2],
                operation: Operation::Tween {
                    tween: TweenSpec {
                        target: TweenTarget::LightOpacity { entity: lamp_id },
                        from: Some([1., 0., 0., 0.]),
                        to: [0.; 4],
                        ticks: 4,
                        easing: Easing::Linear,
                        clock: Default::default(),
                    },
                },
                next: None,
                otherwise: None,
            }],
            clock: Default::default(),
        });
        let mut game = GamePackage::new(project);
        game.record_pool_plan().unwrap();
        let package = AuthorityPackage::from_game(game).unwrap();
        let bytes = package.encode().unwrap();
        let mut server = AuthorityPackage::decode(&bytes).unwrap().runtime().unwrap();
        for tick in 1..=6 {
            AuthorityTick::advance(&mut server, tick, Input::default()).unwrap();
        }
        assert!(server.diagnostics.is_empty(), "{:?}", server.diagnostics);
    }
}
