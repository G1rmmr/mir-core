use super::Renderer;
use crate::{
    Entity, Prefab, Project, UiKind,
    camera::View,
    direction::{Action, Cue, Sequence, Trigger},
    effects::{GraphicsEffect, Light2D},
    gameplay::Command,
    material::MaterialProgram,
    package::{GamePackage, PLAYER_TILE_PLANES, native_tile_data, read_native_game},
    runtime::{Input, Runtime},
    texture::TextureAsset,
    tilemap::{Layer, Tile},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::{fs, path::PathBuf, time::Instant};
use uuid::Uuid;
use wgpu::hal::resource_audit::{NAMES, snapshot};

struct Archive(PathBuf);

impl Drop for Archive {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn report(stage: &str, start: Instant, before: [usize; NAMES.len()]) -> [usize; NAMES.len()] {
    let after = snapshot();
    let delta = std::array::from_fn(|i| after[i] - before[i]);
    println!(
        "deployment {stage}: {:?}, {:?}",
        start.elapsed(),
        NAMES.into_iter().zip(delta).collect::<Vec<_>>()
    );
    delta
}

// This includes single-use commands and encoders as well as device storage.
// GPU readback and the explicit resize are measured separately from each draw.
fn assert_first_use(stage: &str, delta: [usize; NAMES.len()]) {
    for (name, count) in NAMES.into_iter().zip(delta) {
        assert_eq!(count, 0, "{stage} requested {name}");
    }
}

#[test]
#[ignore = "requires a native GPU adapter and --test-threads=1 for process-wide counters"]
fn deployment_prepares_first_effect_and_streamed_tile_before_resize_draw() {
    let mut project = Project::new("Deployment readiness".into(), "empty").unwrap();
    project.settings.two_dimensional = true;
    let mut button = Entity::ui_control(UiKind::Button, [0.; 3]);
    button.ui.as_mut().unwrap().toggle_effect = Some(GraphicsEffect::Bloom);
    let button_id = button.id;
    let mut indirect = Entity::ui_control(UiKind::Button, [1.; 3]);
    indirect.ui.as_mut().unwrap().toggle_effect = Some(GraphicsEffect::Gi);
    let indirect_id = indirect.id;
    let mut emitter = Entity::sprite("Glow", [64.5, 0.5, 0.], [0.5, 0.5, 1.], [0.2, 0.8, 1., 1.]);
    emitter.light = Some(Light2D {
        color: [0.2, 0.8, 1., 1.],
        radius: 2.,
        ..Default::default()
    });
    project.scene.entities.extend([button, indirect, emitter]);
    let prefab = Uuid::from_u128(43);
    let program = MaterialProgram::V1 {
        source: "out g r b".into(),
    };
    let mut sprite = Entity::sprite(
        "Spawned sprite",
        [0.; 3],
        [0.5, 0.5, 1.],
        [0.2, 0.1, 0.8, 1.],
    );
    sprite.visual.as_mut().unwrap().material_program = Some(program.clone());
    project.prefabs.insert(
        prefab,
        Prefab {
            id: prefab,
            name: "Shaded spawn".into(),
            max_instances: 1,
            entities: vec![sprite],
        },
    );
    project.scene.sequences.push(Sequence {
        id: Uuid::new_v4(),
        name: "Spawn on Bloom".into(),
        trigger: Trigger::ButtonPressed { entity: button_id },
        repeat: false,
        condition: None,
        cues: vec![Cue {
            id: Uuid::new_v4(),
            tick: 0,
            action: Action::Gameplay {
                command: Command::SpawnPrefab {
                    prefab,
                    anchor: None,
                    offset: [65.5, 0.5],
                    rotation: 0.,
                    velocity: [0.; 2],
                },
            },
        }],
        timing_constraints: Vec::new(),
        clock: Default::default(),
    });

    let tile_id = Uuid::from_u128(42);
    let png = include_bytes!("../../tests/fixtures/architecture-baseline/a.png");
    project.textures.insert(
        tile_id,
        TextureAsset::from_png("Tile.png".into(), png).unwrap(),
    );
    project.scene.tiles.push(Tile {
        cell: [64, 0],
        layer: Layer::Ground,
        texture: Some(tile_id),
        region: None,
    });
    let mut game = GamePackage::new(project);
    game.textures.insert(tile_id, STANDARD.encode(png));
    let data = native_tile_data(PLAYER_TILE_PLANES.as_bytes(), &game)
        .unwrap()
        .unwrap();
    let archive =
        Archive(std::env::temp_dir().join(format!("mir-deployment-{}.mir", Uuid::new_v4())));
    fs::write(&archive.0, data).unwrap();
    let streamed = read_native_game(&mut fs::File::open(&archive.0).unwrap())
        .unwrap()
        .unwrap();
    let view = View {
        grid: false,
        zoom: 2.,
        ..Default::default()
    };
    let mut runtime = Runtime::new(&streamed.project).unwrap();
    runtime.prepare_deployment().unwrap();
    let mut gpu = pollster::block_on(Renderer::offscreen(128, 96)).unwrap();
    println!("adapter: {} ({:?})", gpu.adapter_name, gpu.adapter_backend);
    let start = Instant::now();
    let before = snapshot();
    gpu.load_streamed_textures(&streamed).unwrap();
    gpu.prepare_deployment(&runtime, &view, false).unwrap();
    gpu.wait_for_gpu();
    report("prepare", start, before);
    assert_eq!(streamed.archived_texture_reads(), Some((0, 0)));

    let scene = runtime.presentation_snapshot_for(&view);
    assert!(!scene.graphics.bloom);
    assert!(!scene.graphics.gi);
    assert!(
        !scene
            .entities
            .iter()
            .any(|entity| entity.name == "Spawned sprite")
    );
    let prepared = gpu
        .material_pipelines
        .iter()
        .find(|slot| slot.program == program)
        .unwrap();
    assert!(prepared.resident && prepared.pipeline.is_ok());
    gpu.render(&scene, &view, None).unwrap();
    let tile_slot = gpu.textures[&tile_id].storage.clone();
    let far = View {
        center: [64.5, 0.5, 0.],
        ..view
    };
    runtime.step(
        1. / 60.,
        Input {
            clicked_button: Some(button_id),
            ..Default::default()
        },
    );
    // The spawn cue requests its row on the input tick and activates it at
    // the next spawn boundary. Neither tick has drawn the effect yet.
    runtime.step(1. / 60., Input::default());
    let after_toggle = runtime.presentation_snapshot_for(&far);
    assert!(after_toggle.graphics.bloom);
    assert!(
        after_toggle
            .entities
            .iter()
            .any(|entity| entity.name == "Spawned sprite")
    );
    let start = Instant::now();
    let before = snapshot();
    gpu.render(&after_toggle, &far, None).unwrap();
    gpu.wait_for_gpu();
    let first = report("first-bloom-and-tile-miss", start, before);
    let original = gpu.pixels().unwrap();
    assert!(streamed.archived_texture_reads().unwrap().0 > 0);
    assert_eq!(gpu.textures[&tile_id].storage, tile_slot);

    let mut reference = pollster::block_on(Renderer::offscreen(128, 96)).unwrap();
    reference.load_textures(&game).unwrap();
    // Exercise independent, on-demand filter creation with eager image
    // storage. This is the pixel reference for the reserved path.
    reference.filters = None;
    reference.render(&after_toggle, &far, None).unwrap();
    assert_eq!(original, reference.pixels().unwrap());
    let mut without_bloom = after_toggle.clone();
    without_bloom.graphics.bloom = false;
    reference.render(&without_bloom, &far, None).unwrap();
    assert_ne!(
        original,
        reference.pixels().unwrap(),
        "Bloom changed no output pixels"
    );

    let button_texture = gpu.controls[&button_id].active().storage.clone();
    let button_group = gpu.controls[&button_id].active().bind_group.clone();
    gpu.resize_deployment(129, 97, &runtime, &far);
    assert_eq!(gpu.controls[&button_id].active().bind_group, button_group);
    gpu.render(&after_toggle, &far, None).unwrap();
    gpu.wait_for_gpu();
    assert_eq!(gpu.controls[&button_id].active().storage, button_texture);
    let before = snapshot();
    gpu.resize_deployment(129, 97, &runtime, &far);
    assert_eq!(
        snapshot(),
        before,
        "an unchanged size should request no GPU resources"
    );
    assert_eq!(gpu.controls[&button_id].active().bind_group, button_group);

    let start = Instant::now();
    let before = snapshot();
    // A height change crosses the button's glyph-raster size tier as well
    // as changing the render-target dimensions and light-transport ratio.
    gpu.resize_deployment(210, 173, &runtime, &far);
    report("resize", start, before);
    runtime.step(
        1. / 60.,
        Input {
            clicked_button: Some(indirect_id),
            ..Default::default()
        },
    );
    let after_resize = runtime.presentation_snapshot_for(&far);
    assert!(after_resize.graphics.gi);
    let start = Instant::now();
    let before = snapshot();
    gpu.render(&after_resize, &far, None).unwrap();
    gpu.wait_for_gpu();
    let resized = report("first-resized-draw-and-indirect-light", start, before);
    assert_eq!(gpu.textures[&tile_id].storage, tile_slot);
    reference.resize(210, 173);
    reference.filters = None;
    reference.render(&after_resize, &far, None).unwrap();
    assert_eq!(gpu.pixels().unwrap(), reference.pixels().unwrap());
    assert_first_use("first bloom and tile miss", first);
    assert_first_use("first resized draw", resized);

    // A consumed pass is never reused. The next live frame still observes a
    // changed camera and must agree with the independent renderer.
    let moved = View {
        center: [65.5, 0.5, 0.],
        ..far
    };
    let moved_scene = runtime.presentation_snapshot_for(&moved);
    let prior = gpu.pixels().unwrap();
    gpu.render(&moved_scene, &moved, None).unwrap();
    reference.render(&moved_scene, &moved, None).unwrap();
    let pixels = gpu.pixels().unwrap();
    assert_ne!(pixels, prior);
    assert_eq!(pixels, reference.pixels().unwrap());
}
