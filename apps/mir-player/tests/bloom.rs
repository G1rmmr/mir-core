use mir_engine::{
    Entity, Project,
    render::{Renderer, View},
};

#[test]
#[ignore = "requires a native GPU adapter"]
fn editor_pixels_ignore_post_processing_and_grid_while_game_pixels_retain_them() {
    let mut scene = Project::new("Editor viewport".into(), "empty")
        .unwrap()
        .scene;
    let mut sprite = Entity::sprite("Harbour", [0.; 3], [4., 3., 1.], [0.75, 0.25, 0.125, 1.]);
    sprite.film_grain = true;
    sprite.scanlines = true;
    scene.entities = vec![sprite];
    scene.graphics = mir_engine::effects::Graphics2D {
        bloom: true,
        aa: true,
        ao: true,
        gi: true,
    };
    let mut renderer = pollster::block_on(Renderer::offscreen(160, 90)).unwrap();
    let mut view = View::default();
    renderer.render_editor(&scene, &view, None, &[]).unwrap();
    let plain = renderer.pixels().unwrap();
    let bgra = renderer.pixels_bgra().unwrap();
    assert!(
        plain
            .chunks_exact(4)
            .zip(bgra.chunks_exact(4))
            .all(|(rgba, bgra)| rgba == [bgra[2], bgra[1], bgra[0], bgra[3]])
    );
    renderer.render(&scene, &view, None).unwrap();
    assert_ne!(plain, renderer.pixels().unwrap());
    view.grid = false;
    scene.graphics = Default::default();
    scene.entities[0].film_grain = false;
    scene.entities[0].scanlines = false;
    renderer.render(&scene, &view, None).unwrap();
    assert_eq!(plain, renderer.pixels().unwrap());
    let id = scene.entities[0].id;
    renderer.render_editor(&scene, &view, None, &[id]).unwrap();
    let hidden = renderer.pixels().unwrap();
    renderer
        .render_editor(&scene, &view, Some(id), &[id])
        .unwrap();
    assert_ne!(hidden, renderer.pixels().unwrap());
    renderer.resize(173, 109);
    renderer.render_editor(&scene, &view, None, &[]).unwrap();
    assert_eq!(renderer.pixels_bgra().unwrap().len(), 173 * 109 * 4);
}

#[test]
#[ignore = "requires a native GPU adapter"]
fn bloom_falls_off_smoothly_from_a_visible_one_pixel_light() {
    let mut scene = Project::new("Bloom".into(), "empty").unwrap().scene;
    let mut renderer = pollster::block_on(Renderer::offscreen(128, 128)).unwrap();
    // Exercise the quarter-resolution grid at all four pixel phases and after an odd resize.
    for (width, height) in [(128, 128), (127, 129)] {
        renderer.resize(width, height);
        let view = View {
            zoom: height as f32 / 2.,
            grid: false,
            ..Default::default()
        };
        for vertical in [true, false] {
            for phase in 0..4 {
                let (cx, cy) = (width / 2 + phase, height / 2 + phase);
                let center = [
                    cx as f32 + 0.5 - width as f32 / 2.,
                    height as f32 / 2. - cy as f32 - 0.5,
                    0.,
                ];
                let size = if vertical {
                    [1., 80., 1.]
                } else {
                    [80., 1., 1.]
                };
                scene.entities = vec![Entity::sprite("Stroke", center, size, [1.; 4])];
                scene.entities[0].light = Some(mir_engine::effects::Light2D {
                    parallel_width: None,
                    beam_angle: 0.,
                    height: 1.,
                    radius: 0.1,
                    color: [0., 0., 0., 1.],
                });
                scene.graphics.bloom = false;
                renderer.render(&scene, &view, None).unwrap();
                let unlit = renderer.pixels().unwrap();
                scene.graphics.bloom = true;
                renderer.render(&scene, &view, None).unwrap();
                let lit = renderer.pixels().unwrap();

                for side in [-1, 1] {
                    let glow = |distance: i32| {
                        let (mut x, mut y) = (cx as i32, cy as i32);
                        if vertical {
                            x += side * distance;
                        } else {
                            y += side * distance;
                        }
                        let i = 4 * (y as usize * width as usize + x as usize);
                        i32::from(lit[i]) - i32::from(unlit[i])
                    };
                    assert!(
                        glow(8) >= 4,
                        "The narrow stroke must produce a visible halo"
                    );
                    let mut minimum = glow(4);
                    for d in 5..=36 {
                        let value = glow(d);
                        assert!(
                            value <= minimum + 1,
                            "Secondary bloom peak at {d}px (phase {phase}, vertical {vertical}, side {side})"
                        );
                        minimum = minimum.min(value);
                    }
                }
            }
        }
    }
}

#[test]
#[ignore = "requires a native GPU adapter"]
fn bloom_ignores_white_sprites_and_fully_hidden_light_sources() {
    let mut scene = Project::new("Emission mask".into(), "empty").unwrap().scene;
    let mut renderer = pollster::block_on(Renderer::offscreen(128, 128)).unwrap();
    let view = View {
        grid: false,
        ..Default::default()
    };
    let white = Entity::sprite(
        "White player and ribbon",
        [0., 0., 1.],
        [2., 2., 1.],
        [1.; 4],
    );
    let mut lamp = Entity::sprite("Lamp", [0., 0., 0.], [1.; 3], [1.; 4]);
    lamp.light = Some(mir_engine::effects::Light2D {
        parallel_width: None,
        beam_angle: 0.,
        height: 1.,
        radius: 1.,
        color: [1., 0.7, 0.3, 1.],
    });
    for entities in [vec![white.clone()], vec![lamp, white]] {
        scene.entities = entities;
        scene.graphics.bloom = false;
        renderer.render(&scene, &view, None).unwrap();
        let baseline = renderer.pixels().unwrap();
        scene.graphics.bloom = true;
        renderer.render(&scene, &view, None).unwrap();
        let bloom = renderer.pixels().unwrap();
        assert!(bloom.iter().zip(baseline).all(|(a, b)| a.abs_diff(b) <= 1));
    }
}

#[test]
#[ignore = "requires a native GPU adapter"]
fn foreground_water_transmits_the_bed_and_suppresses_the_airborne_silhouette() {
    const W: usize = 384;
    const H: usize = 240;
    let mut scene = Project::new("Water optics".into(), "empty").unwrap().scene;
    let waterline = -1.15;
    let sky = Entity::sprite("Sky", [0., waterline + 6., -2.], [32., 12., 1.], [1.; 4]);
    let bed = Entity::sprite(
        "Bed",
        [0., waterline - 6., -2.],
        [32., 12., 1.],
        [0., 0., 0., 1.],
    );
    let mut water = Entity::sprite(
        "Water",
        [0., waterline - 4., -1.],
        [30., 8., 1.],
        [0., 0., 0., 1.],
    );
    water.water = Some(0.);
    scene.entities = vec![sky, bed, water];
    let view = View {
        grid: false,
        ..Default::default()
    };
    let mut gpu = pollster::block_on(Renderer::offscreen(W as u32, H as u32)).unwrap();
    let mut draw = |scene: &mir_engine::Scene, view: &View| {
        gpu.render(scene, view, None).unwrap();
        gpu.pixels().unwrap()
    };
    let white_sky = draw(&scene, &view);
    let mean = |image: &[u8], row: usize| {
        let mut sum = 0.;
        for x in W / 4..W * 3 / 4 {
            let srgb = image[4 * (row * W + x) + 1] as f32 / 255.;
            sum += ((srgb + 0.055) / 1.055).powf(2.4);
        }
        sum / (W / 2) as f32
    };
    let far = 145;
    let near = 194;
    let moved = draw(
        &scene,
        &View {
            center: [0., 1.5, 0.],
            ..view.clone()
        },
    );
    assert!(mean(&white_sky, far) > mean(&moved, far + 30) * 2.);
    scene.entities[0].visual.as_mut().unwrap().color = [0., 0., 0., 1.];
    scene.entities[1].visual.as_mut().unwrap().color = [1.; 4];
    let white_bed = draw(&scene, &view);
    let (far_r, near_r, near_t) = (
        mean(&white_sky, far),
        mean(&white_sky, near),
        mean(&white_bed, near),
    );
    eprintln!(
        "water: far reflection {far_r:.3}, near reflection {near_r:.3}, near bed {near_t:.3}"
    );
    assert!(far_r > 0.25 && near_r < 0.065 && near_t > 0.56);
    scene.entities[1].visual.as_mut().unwrap().color = [0.04, 0.09, 0.12, 1.];
    let empty = draw(&scene, &view);
    scene.entities.push(Entity::sprite(
        "Jumping white figure",
        [0., 1.4, 0.2],
        [0.17, 0.75, 1.],
        [1.; 4],
    ));
    let jumped = draw(&scene, &view);
    let mut maximum = 0;
    for y in near - 7..near + 8 {
        for x in W / 2 - 10..W / 2 + 11 {
            let i = 4 * (y * W + x) + 1;
            maximum = maximum.max(jumped[i].abs_diff(empty[i]));
        }
    }
    assert!(
        maximum <= 8,
        "near reflection retained a sharp silhouette: {maximum} sRGB levels"
    );

    // A submerged foreground sprite is composited once. Every pixel outside its
    // actual silhouette must match the empty water, even as the refraction shifts.
    scene.entities.last_mut().unwrap().transform.position[1] = -3.0;
    for phase in [0., 0.9, 2.1] {
        scene.entities[2].water = Some(phase);
        let swimmer = scene.entities.pop().unwrap();
        let water_only = draw(&scene, &view);
        scene.entities.push(swimmer);
        let with_swimmer = draw(&scene, &view);
        let without_water = {
            let water = scene.entities.remove(2);
            let swimmer_on_bed = draw(&scene, &view);
            let swimmer = scene.entities.pop().unwrap();
            let bed = draw(&scene, &view);
            scene.entities.extend([water, swimmer]);
            (swimmer_on_bed, bed)
        };
        let mut body_pixels = 0;
        for (i, (pixel, background)) in with_swimmer
            .chunks_exact(4)
            .zip(water_only.chunks_exact(4))
            .enumerate()
        {
            let range = i * 4..i * 4 + 3;
            if without_water.0[range.clone()] == without_water.1[range] {
                assert_eq!(
                    pixel,
                    background,
                    "second silhouette at ({},{}), phase {phase}",
                    i % W,
                    i / W
                );
            } else {
                assert!(pixel[0] > 240, "foreground swimmer is missing");
                body_pixels += 1;
            }
        }
        assert!(body_pixels > 10);
    }
}

#[test]
#[ignore = "requires a native GPU adapter"]
fn hooded_lamp_colors_receivers_and_moves_the_shadow_across_the_deck() {
    use mir_engine::{Body, BodyKind, effects::Light2D};
    let mut scene = Project::new("Pier".into(), "empty").unwrap().scene;
    scene.monochrome_materials = true;
    let mut sky = Entity::sprite(
        "Sky",
        [0., 0., -3.],
        [14., 9., 1.],
        [0.015, 0.006, 0.03, 1.],
    );
    sky.visual.as_mut().unwrap().unlit = true;
    let mut lamp = Entity::sprite(
        "Lamp",
        [0., 1.8, 0.2],
        [0.12, 0.14, 1.],
        [1., 0.5, 0.12, 1.],
    );
    let light = Light2D {
        parallel_width: None,
        beam_angle: 90.,
        height: 1.,
        radius: 7.,
        color: [1., 0.48, 0.09, 0.8],
    };
    let mut pier = Entity::sprite(
        "Pier",
        [-1.5, -0.58, 0.],
        [5., 0.36, 1.],
        [0.045, 0.018, 0.012, 1.],
    );
    pier.body = Some(Body {
        kind: BodyKind::Static,
        ..Default::default()
    });
    let mut walker = Entity::sprite("Walker", [-0.5, -0.03, 0.15], [0.32, 0.74, 1.], [1.; 4]);
    walker.body = Some(Body::default());
    let mut water = Entity::sprite(
        "Water",
        [0., -2.5, -1.],
        [14., 3., 1.],
        [0.003, 0.01, 0.04, 1.],
    );
    water.water = Some(0.);
    scene.entities = vec![sky, pier, water, walker, lamp.clone()];
    let (w, h) = (384, 240);
    let mut gpu = pollster::block_on(Renderer::offscreen(w, h)).unwrap();
    let view = View {
        zoom: 3.,
        grid: false,
        ..Default::default()
    };
    let mut draw = |s: &mir_engine::Scene| {
        gpu.render(s, &view, None).unwrap();
        gpu.pixels().unwrap()
    };
    let unlit = draw(&scene);
    assert!(
        unlit
            .chunks_exact(4)
            .all(|p| p[0].abs_diff(p[1]) <= 1 && p[1].abs_diff(p[2]) <= 1)
    );
    lamp.light = Some(light);
    scene.entities[4] = lamp;
    let left = draw(&scene);
    scene.entities[3].transform.position[0] = 0.5;
    let right = draw(&scene);
    let samples = |img: &[u8], x: f32, y: f32| {
        let i = 4
            * (((h as f32 * 0.5 - y * 40.) as usize) * w as usize
                + (w as f32 * 0.5 + x * 40.) as usize);
        [img[i], img[i + 1], img[i + 2]]
    };
    let left_shadow = samples(&left, -0.56, -0.46);
    let left_lit = samples(&right, -0.56, -0.46);
    let right_shadow = samples(&right, 0.56, -0.46);
    let right_lit = samples(&left, 0.56, -0.46);
    assert!(
        left_lit[0] > left_shadow[0] + 18 && right_lit[0] > right_shadow[0] + 18,
        "deck with runner to each side {left_lit:?}/{left_shadow:?}, {right_lit:?}/{right_shadow:?}"
    );
    assert!(left_lit[0] > left_lit[2] + 18);
    assert_eq!(samples(&left, 0., 2.55), samples(&unlit, 0., 2.55));
    // Down the solid face, its own top edge must never become an angular row of shadow steps.
    let face: Vec<u8> = (0..11)
        .map(|row| samples(&right, -0.45, -0.43 - row as f32 * 0.025)[0])
        .collect();
    assert!(
        face.windows(2).all(|v| v[0].abs_diff(v[1]) <= 3),
        "stepped light on deck: {face:?}"
    );
    assert!(face[10] > samples(&unlit, -0.45, -0.68)[0] + 18);
    let pool = samples(&left, 1.8, -1.4);
    assert!(
        pool[0] > pool[2] + 3,
        "water did not receive the lamp: {pool:?}"
    );

    // Look through the moving silhouette into the air between the deck and the lamp.
    // This must hold with each transport channel alone and with both enabled.
    for (gi, ao) in [(false, false), (true, false), (false, true), (true, true)] {
        scene.graphics.gi = gi;
        scene.graphics.ao = ao;
        for walker_x in [-0.5, 0., 0.5] {
            scene.entities[3].transform.position[0] = walker_x;
            let frame = draw(&scene);
            for py in 91..134 {
                for px in 132..252 {
                    let x = (px as f32 + 0.5 - 192.) / 40.;
                    if (x - walker_x).abs() < 0.20 || (x - 0.5).abs() < 0.20 {
                        continue;
                    }
                    let i = 4 * (py * w as usize + px);
                    assert_eq!(
                        frame[i..i + 3],
                        right[i..i + 3],
                        "light streak in air at ({px},{py}), walker {walker_x}, GI {gi}, AO {ao}"
                    );
                }
            }
        }
    }
    // A matte card beside the actor still receives diffuse bounce.
    scene.entities.push(Entity::sprite(
        "Matte card",
        [0.85, 0., 0.1],
        [0.26, 0.36, 1.],
        [0.045, 0.045, 0.045, 1.],
    ));
    scene.graphics.ao = false;
    scene.graphics.gi = false;
    let direct = draw(&scene);
    scene.graphics.gi = true;
    let bounced = draw(&scene);
    assert!(
        samples(&bounced, 0.85, 0.)[0] > samples(&direct, 0.85, 0.)[0],
        "the nearby matte receiver lost its indirect light: {:?} to {:?}",
        samples(&direct, 0.85, 0.),
        samples(&bounced, 0.85, 0.)
    );

    // A painted-dark post in the pier's direct shadow picks up the colour of the
    // lamp only when the adjacent timber can reflect it.
    let mut post = Entity::sprite(
        "Post",
        [-0.7, -0.88, 0.1],
        [0.22, 0.22, 1.],
        [0.012, 0.012, 0.012, 1.],
    );
    post.visual.as_mut().unwrap().bounce_albedo = Some([0.32; 3]);
    scene.entities.push(post);
    scene.entities[1].visual.as_mut().unwrap().bounce_albedo = Some([0.; 3]);
    let black_pier = samples(&draw(&scene), -0.7, -0.88);
    scene.entities[1].visual.as_mut().unwrap().bounce_albedo = Some([0.42; 3]);
    let amber = samples(&draw(&scene), -0.7, -0.88);
    let delta = |a: [u8; 3], b: [u8; 3]| {
        std::array::from_fn::<_, 3, _>(|i| i16::from(a[i]) - i16::from(b[i]))
    };
    let warm_gain = delta(amber, black_pier);
    assert!(
        warm_gain[0] >= 8 && warm_gain[0] > warm_gain[2] + 3,
        "amber bounce {warm_gain:?}"
    );
    scene.entities[4].light.as_mut().unwrap().color = [0.09, 0.48, 1., 0.8];
    let blue = samples(&draw(&scene), -0.7, -0.88);
    scene.entities[1].visual.as_mut().unwrap().bounce_albedo = Some([0.; 3]);
    let blue_gain = delta(blue, samples(&draw(&scene), -0.7, -0.88));
    assert!(
        blue_gain[2] >= 8 && blue_gain[2] > blue_gain[0] + 3,
        "blue bounce {blue_gain:?}"
    );
    scene.entities[1].visual.as_mut().unwrap().bounce_albedo = Some([0.42; 3]);
    scene.entities[4].light = None;
    let dark = samples(&draw(&scene), -0.7, -0.88);
    scene.graphics.gi = false;
    assert_eq!(samples(&draw(&scene), -0.7, -0.88), dark);
}

#[test]
#[ignore = "requires a native GPU adapter"]
fn pbr_and_toon_respond_to_a_parallel_light_while_unlit_stays_constant() {
    use mir_engine::authoring::{Material2D, Shader2D};
    let mut scene = Project::new("Materials".into(), "empty").unwrap().scene;
    let receiver = Entity::sprite(
        "Surface",
        [0., 0., 0.],
        [6., 6., 1.],
        [0.14, 0.16, 0.18, 1.],
    );
    let mut lamp = Entity::empty("Light", [0., 2., 0.]);
    lamp.light = Some(mir_engine::effects::Light2D {
        radius: 6.,
        parallel_width: Some(4.),
        ..Default::default()
    });
    scene.entities = vec![receiver, lamp];
    let mut gpu = pollster::block_on(Renderer::offscreen(96, 96)).unwrap();
    let view = View {
        zoom: 3.,
        grid: false,
        ..Default::default()
    };
    let mut images = vec![];
    for shader in [Shader2D::Standard, Shader2D::Toon, Shader2D::Unlit] {
        scene.entities[0].visual.as_mut().unwrap().material = Some(Material2D {
            shader,
            ..Default::default()
        });
        gpu.render(&scene, &view, None).unwrap();
        images.push(gpu.pixels().unwrap());
    }
    assert_ne!(images[0], images[1]);
    assert_ne!(images[0], images[2]);
    let center = (48 * 96 + 48) * 4;
    assert!(images[0][center] > images[2][center] + 5);
    assert_eq!(
        &images[0][(48 * 96 + 4) * 4..(48 * 96 + 4) * 4 + 3],
        &images[2][(48 * 96 + 4) * 4..(48 * 96 + 4) * 4 + 3]
    );
}
