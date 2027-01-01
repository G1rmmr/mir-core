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
