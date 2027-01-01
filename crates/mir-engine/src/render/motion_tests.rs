use super::{Renderer, View};
use crate::{Entity, Project, package::GamePackage, runtime::Runtime};

#[test]
#[ignore = "requires a physical Apple Silicon Metal device"]
fn moving_opaque_rectangles_match_metal_pixels_without_gpu_requests() {
    const SIZE: u32 = 128;
    let mut project = Project::new("Moving rectangles".into(), "empty").unwrap();
    project.settings.two_dimensional = true;
    project.scene.entities.push(Entity::sprite(
        "Stationary",
        [-3., 3., 0.],
        [1., 1., 1.],
        [1.; 4],
    ));
    let moving = Entity::sprite("Moving", [-5., -2., 0.], [1.5, 1., 1.], [1.; 4]);
    let moving_id = moving.id;
    project.scene.entities.push(moving);
    let game = GamePackage::new(project);
    let mut runtime = Runtime::new(&game.project).unwrap();
    runtime.prepare_deployment().unwrap();
    // With this view one world unit spans eight pixels.
    let view = View {
        zoom: 8.,
        grid: true,
        ..View::default()
    };
    let mut scene = runtime.presentation_snapshot_for(&view);
    let moving_index = scene
        .entities
        .iter()
        .position(|entity| entity.id == moving_id)
        .unwrap();

    let create = || {
        let mut renderer = pollster::block_on(Renderer::offscreen(SIZE, SIZE)).unwrap();
        assert_eq!(renderer.adapter_backend, wgpu::Backend::Metal);
        renderer.load_textures(&game).unwrap();
        renderer
    };
    let mut prepared = create();
    let mut reference = create();
    prepared.prepare_deployment(&runtime, &view, false).unwrap();

    let mut last_pixels = Vec::new();
    // Include overlap with grid lines, a clipped right edge and a fully
    // offscreen position to check that old pixels get erased.
    for x in [-5., -1., 2., 7.75, 9.] {
        scene.entities[moving_index].transform.position[0] = x;
        reference.render(&scene, &view, None).unwrap();
        let expected = reference.pixels().unwrap();
        assert_ne!(
            expected, last_pixels,
            "reference image did not change at x={x}"
        );
        let before = wgpu::hal::resource_audit::snapshot();
        let moving_frames = prepared.moving_frames;
        prepared.render(&scene, &view, None).unwrap();
        prepared.wait_for_gpu();
        assert_eq!(
            wgpu::hal::resource_audit::snapshot(),
            before,
            "GPU request at x={x}"
        );
        assert_eq!(
            prepared.moving_frames,
            moving_frames + 1,
            "fast path missed x={x}"
        );
        assert_pixels(&prepared.pixels().unwrap(), &expected, "moving rectangle");
        last_pixels = expected;
    }

    scene.entities[moving_index].transform.position[0] = 1.;
    scene.entities[moving_index].transform.rotation =
        glam::Quat::from_rotation_z(std::f32::consts::FRAC_PI_4).to_array();
    scene.entities[moving_index].visual.as_mut().unwrap().color = [1., 0., 0., 0.5];
    reference.render(&scene, &view, None).unwrap();
    let expected = reference.pixels().unwrap();
    let before = wgpu::hal::resource_audit::snapshot();
    let moving_frames = prepared.moving_frames;
    prepared.render(&scene, &view, None).unwrap();
    prepared.wait_for_gpu();
    assert_ne!(wgpu::hal::resource_audit::snapshot(), before);
    assert_eq!(prepared.moving_frames, moving_frames);
    assert_pixels(
        &prepared.pixels().unwrap(),
        &expected,
        "rotated translucent rectangle",
    );
}

#[test]
#[ignore = "requires a physical Apple Silicon Metal device"]
fn moving_colored_rectangles_match_metal_depth_and_paint_order() {
    const SIZE: u32 = 128;
    let mut project = Project::new("Moving colored rectangles".into(), "empty").unwrap();
    project.settings.two_dimensional = true;
    project.scene.entities.extend([
        Entity::sprite("Floor", [0., 0., -0.2], [8., 4., 1.], [0.1, 0.15, 0.19, 1.]),
        Entity::sprite("Back", [0., 0., 0.15], [5., 5., 1.], [0.25, 0.66, 0.92, 1.]),
        Entity::sprite(
            "Middle",
            [0., 0., 0.2],
            [4., 4., 1.],
            [0.82, 0.28, 0.21, 1.],
        ),
    ]);
    let color = [0.27, 0.85, 0.7, 1.];
    let moving = Entity::sprite("Moving", [-1., 0., 0.3], [3., 3., 1.], color);
    let moving_id = moving.id;
    project.scene.entities.push(moving);
    let game = GamePackage::new(project);
    let mut runtime = Runtime::new(&game.project).unwrap();
    runtime.prepare_deployment().unwrap();
    let view = View {
        zoom: 8.,
        // Keep the source draw longer than the calibration pass.
        grid: true,
        ..View::default()
    };
    let mut scene = runtime.presentation_snapshot_for(&view);
    let index = scene
        .entities
        .iter()
        .position(|entity| entity.id == moving_id)
        .unwrap();
    let create = || {
        let mut renderer = pollster::block_on(Renderer::offscreen(SIZE, SIZE)).unwrap();
        assert_eq!(renderer.adapter_backend, wgpu::Backend::Metal);
        renderer.load_textures(&game).unwrap();
        renderer
    };
    let mut prepared = create();
    let mut reference = create();
    prepared.prepare_deployment(&runtime, &view, false).unwrap();
    let mut compare = |scene: &crate::Scene, case: &str, uses_plane: bool| {
        reference.render(scene, &view, None).unwrap();
        let expected = reference.pixels_bgra().unwrap();
        let before = wgpu::hal::resource_audit::snapshot();
        let moving_frames = prepared.moving_frames;
        prepared.render(scene, &view, None).unwrap();
        prepared.wait_for_gpu();
        assert_eq!(
            wgpu::hal::resource_audit::snapshot() == before,
            uses_plane,
            "GPU request count did not match the expected path for {case}",
        );
        assert_eq!(
            prepared.moving_frames,
            moving_frames + u64::from(uses_plane),
            "{case}"
        );
        assert_pixels(&prepared.pixels_bgra().unwrap(), &expected, case);
        expected
    };

    // Draw the closest rectangle first to exercise depth instead of draw order.
    scene.entities[index].visual.as_mut().unwrap().sort_order = -1;
    let near = compare(&scene, "closer rectangle drawn first", true);
    scene.entities[index].transform.position[0] = 1.;
    let moved = compare(&scene, "closer rectangle moved", true);
    assert_ne!(
        moved, near,
        "moving the rectangle must reveal different pixels"
    );

    scene.entities[index].transform.position[2] = 0.2;
    let first = compare(&scene, "equal depth drawn first", true);
    scene.entities[index].visual.as_mut().unwrap().sort_order = 1;
    let last = compare(&scene, "equal depth drawn last", true);
    let center = ((SIZE / 2 * SIZE + SIZE / 2) * 4) as usize;
    let center = center..center + 4;
    assert_ne!(first[center.clone()], last[center.clone()]);
    assert_eq!(moved[center.clone()], last[center]);

    scene.entities[index].visual.as_mut().unwrap().color = [0.11, 0.23, 0.37, 1.];
    compare(&scene, "color absent at preparation", false);
    scene.entities[index].visual.as_mut().unwrap().color = color;
    scene.entities[index].transform.rotation =
        glam::Quat::from_rotation_z(std::f32::consts::FRAC_PI_4).to_array();
    scene.entities[index].transform.position[0] = 100.;
    compare(&scene, "fully offscreen rotated rectangle", true);
    let floor = scene
        .entities
        .iter()
        .position(|e| e.name == "Floor")
        .unwrap();
    scene.entities[floor].transform.position[1] = 1.;
    compare(&scene, "floor moved behind grid", false);
    scene.entities[floor].transform.position[1] = 0.;
    compare(&scene, "restored floor", true);
    scene.entities[index].transform.position[0] = 1.;
    compare(&scene, "visible rotated rectangle", true);
    for (x, y) in [(8., 0.), (-8., 0.), (0., 8.), (0., -8.), (7.5, -7.5)] {
        scene.entities[index].transform.position = [x, y, 0.3];
        compare(&scene, "partially clipped rotated rectangle", true);
    }
    scene.entities[index].transform.position = [0., 0., 0.3];
    compare(&scene, "restored after clipping", true);
}

fn assert_pixels(actual: &[u8], expected: &[u8], case: &str) {
    assert_eq!(actual.len(), expected.len());
    if let Some(index) = actual
        .iter()
        .zip(expected)
        .position(|(left, right)| left != right)
    {
        panic!(
            "{case} pixel byte {index} was {}, expected {}",
            actual[index], expected[index]
        );
    }
}

#[test]
#[ignore = "requires a physical Apple Silicon Metal device"]
fn rotating_sprite_and_hud_match_gpu_and_invalidate_on_overlap() {
    let mut project = Project::new("Rotating HUD".into(), "empty").unwrap();
    project.settings.two_dimensional = true;
    let sprite = Entity::sprite("Spin", [0., -2., 0.], [2.5, 1., 1.], [0.17, 0.43, 0.75, 1.]);
    let mut label = Entity::ui_control(crate::UiKind::Label, [0., 2., 0.4]);
    label.ui.as_mut().unwrap().caption = "Ready".into();
    let id = sprite.id;
    // The label partially covers a fixed opaque sprite. Its preblended pixels
    // are reusable until another sprite changes that exact region.
    let mut panel = Entity::sprite("Underlay", [0., 2., 0.], [1., 1., 1.], [1.; 4]);
    let parent = Entity::empty("World group", [0.; 3]);
    panel.parent = Some(parent.id);
    project
        .scene
        .entities
        .extend([sprite, label, parent, panel]);
    let game = GamePackage::new(project);
    let mut runtime = Runtime::new(&game.project).unwrap();
    runtime.prepare_deployment().unwrap();
    let view = View {
        zoom: 8.,
        grid: true,
        ..View::default()
    };
    let mut scene = runtime.presentation_snapshot_for(&view);
    let index = scene.entities.iter().position(|e| e.id == id).unwrap();
    let make = || {
        let mut r = pollster::block_on(Renderer::offscreen(192, 128)).unwrap();
        r.load_textures(&game).unwrap();
        r
    };
    let mut reference = make();
    let mut prepared = make();
    prepared.prepare_deployment(&runtime, &view, false).unwrap();
    let mut compare = |scene: &crate::Scene| {
        reference.render(scene, &view, None).unwrap();
        let expected = reference.pixels_bgra().unwrap();
        let before = wgpu::hal::resource_audit::snapshot();
        let frames = prepared.moving_frames;
        prepared.render(scene, &view, None).unwrap();
        prepared.wait_for_gpu();
        let reused = prepared.moving_frames > frames;
        if reused {
            assert_eq!(before, wgpu::hal::resource_audit::snapshot());
        }
        assert_pixels(
            &prepared.pixels_bgra().unwrap(),
            &expected,
            "rotation and HUD",
        );
        reused
    };
    let mut hits = 0;
    for step in 0..180 {
        let transform = &mut scene.entities[index].transform;
        transform.rotation = glam::Quat::from_rotation_z(step as f32 * 0.035).to_array();
        transform.position[0] = (step as f32 * 0.12).sin();
        hits += usize::from(compare(&scene));
    }
    assert!(hits > 150, "only {hits} of 180 rotations reused");
    scene.entities[index].transform.position[1] = 2.;
    assert!(!compare(&scene));
    scene.entities[index].transform.position = [0., -2., 0.];
    scene.entities[index].transform.rotation = glam::Quat::IDENTITY.to_array();
    let label = scene.entities.iter().position(|e| e.ui.is_some()).unwrap();
    scene.entities[label].ui.as_mut().unwrap().caption = "Changed".into();
    assert!(!compare(&scene));
    scene.entities[label].ui.as_mut().unwrap().caption = "Ready".into();
    assert!(compare(&scene));
    scene.entities.remove(label);
    assert!(compare(&scene));
}

#[test]
#[ignore = "requires a physical Apple Silicon Metal device"]
fn overlapping_translucent_colors_match_metal_and_reject_unknown_alpha() {
    let mut project = Project::new("Alpha overlap".into(), "empty").unwrap();
    project.settings.two_dimensional = true;
    project.scene.entities.extend([
        Entity::sprite("Water", [0., 0., 0.], [20., 3., 1.], [0.2, 0.4, 0.9, 0.4]),
        Entity::sprite("Foam", [0., 0., 0.], [2., 2., 1.], [0.6; 4]),
    ]);
    let game = GamePackage::new(project);
    let mut runtime = Runtime::new(&game.project).unwrap();
    runtime.prepare_deployment().unwrap();
    let view = View {
        zoom: 8.,
        grid: true,
        ..View::default()
    };
    let mut scene = runtime.presentation_snapshot_for(&view);
    let index = scene
        .entities
        .iter()
        .position(|e| e.name == "Foam")
        .unwrap();
    let create = || {
        let mut renderer = pollster::block_on(Renderer::offscreen(128, 128)).unwrap();
        assert_eq!(renderer.adapter_backend, wgpu::Backend::Metal);
        renderer.load_textures(&game).unwrap();
        renderer
    };
    let mut prepared = create();
    let mut reference = create();
    prepared.prepare_deployment(&runtime, &view, false).unwrap();
    for (x, alpha, reuse) in [
        (0., 0.6, true),
        (1., 0.6, true),
        (2., 0.35, false),
        (0., 0.6, true),
    ] {
        scene.entities[index].transform.position[0] = x;
        scene.entities[index].visual.as_mut().unwrap().color[3] = alpha;
        reference.render(&scene, &view, None).unwrap();
        let expected = reference.pixels_bgra().unwrap();
        let before = wgpu::hal::resource_audit::snapshot();
        let frames = prepared.moving_frames;
        prepared.render(&scene, &view, None).unwrap();
        prepared.wait_for_gpu();
        assert_eq!(prepared.moving_frames > frames, reuse);
        if reuse {
            assert_eq!(before, wgpu::hal::resource_audit::snapshot());
        }
        assert_pixels(
            &prepared.pixels_bgra().unwrap(),
            &expected,
            "overlapping alpha",
        );
    }
}

#[test]
#[ignore = "requires a physical Apple Silicon Metal device"]
fn overlay_particles_preserve_camera_history_on_miss() {
    let game = GamePackage::from_json(include_bytes!(
        "../../examples/runtime_allocations/render_growth.json"
    ))
    .unwrap();
    let mut runtime = Runtime::new(&game.project).unwrap();
    runtime.prepare_deployment().unwrap();
    let view = runtime.play_camera().unwrap();
    let mut scene = runtime.presentation_snapshot_for(&view);
    let owner = scene
        .entities
        .iter()
        .find(|e| e.emitter.is_some())
        .unwrap()
        .id;
    let create = || {
        let mut r = pollster::block_on(Renderer::offscreen(640, 360)).unwrap();
        r.load_textures(&game).unwrap();
        r.prepare_deployment(&runtime, &view, false).unwrap();
        r
    };
    let mut prepared = create();
    let mut reference = create();
    reference.camera_targets.overlay = None;
    scene.particle_draws.push(crate::scene::ParticleDraw {
        owner,
        offset: [1., 0.],
        size: 1.,
        color: [1.; 4],
    });
    for (offset, hit) in [(1., true), (2., true), (22.5, false), (1., false)] {
        scene.particle_draws[0].offset[0] = offset;
        reference.render(&scene, &view, None).unwrap();
        let expected = reference.pixels().unwrap();
        let before = wgpu::hal::resource_audit::snapshot();
        let frames = prepared.moving_frames;
        prepared.render(&scene, &view, None).unwrap();
        prepared.wait_for_gpu();
        assert_eq!(prepared.moving_frames > frames, hit);
        if hit {
            assert_eq!(wgpu::hal::resource_audit::snapshot(), before);
        }
        assert_pixels(
            &prepared.pixels().unwrap(),
            &expected,
            "particle camera transition",
        );
    }
}

#[test]
#[ignore = "requires a physical Apple Silicon Metal device"]
fn prepared_light_rejects_moved_source() {
    let mut project = Project::new("Light plane".into(), "empty").unwrap();
    project.settings.two_dimensional = true;
    let mut lamp = Entity::sprite("Lamp", [0., 0., 0.5], [1.; 3], [1.; 4]);
    lamp.light = Some(Default::default());
    lamp.visual.as_mut().unwrap().unlit = true;
    let id = lamp.id;
    project.scene.entities.push(lamp);
    let game = GamePackage::new(project);
    let mut runtime = Runtime::new(&game.project).unwrap();
    runtime.prepare_deployment().unwrap();
    let view = View {
        grid: false,
        ..View::default()
    };
    let mut scene = runtime.presentation_snapshot_for(&view);
    let mut prepared = pollster::block_on(Renderer::offscreen(256, 144)).unwrap();
    let mut reference = pollster::block_on(Renderer::offscreen(256, 144)).unwrap();
    prepared.load_textures(&game).unwrap();
    reference.load_textures(&game).unwrap();
    prepared.prepare_deployment(&runtime, &view, false).unwrap();
    for x in [0., 2., 0.] {
        scene
            .entities
            .iter_mut()
            .find(|e| e.id == id)
            .unwrap()
            .transform
            .position[0] = x;
        reference.render(&scene, &view, None).unwrap();
        let frames = prepared.moving_frames;
        prepared.render(&scene, &view, None).unwrap();
        assert_eq!(prepared.moving_frames > frames, x == 0.);
        assert_pixels(
            &prepared.pixels().unwrap(),
            &reference.pixels().unwrap(),
            "moving light",
        );
    }
}
