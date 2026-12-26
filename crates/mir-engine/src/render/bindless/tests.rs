use super::*;
use crate::{
    Entity, Project,
    package::GamePackage,
    render::{Renderer, View},
    texture::{DecodedTexture, TextureAsset, TextureRegion, encode_png},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};

#[test]
fn bindless_capabilities_reserve_room_for_other_bindings() {
    let mut limits = Limits::downlevel_webgl2_defaults();
    assert_eq!(
        capacity(wgpu::Features::TEXTURE_BINDING_ARRAY, &limits),
        None
    );
    limits.max_sampled_textures_per_shader_stage = OTHER_TEXTURES + 2;
    assert_eq!(capacity(FEATURES, &limits), None);
    limits.max_sampled_textures_per_shader_stage = OTHER_TEXTURES + 12;
    assert_eq!(capacity(FEATURES, &limits), Some(12));
    limits.max_bindings_per_bind_group = 6;
    assert_eq!(capacity(FEATURES, &limits), None);
}

#[test]
fn bindless_shader_validates_for_both_parameter_map_formats() {
    for views in [SpriteViews::SrgbAndLinear, SpriteViews::SrgbOnly] {
        let source = source(views);
        let module = naga::front::wgsl::parse_str(&source)
            .unwrap_or_else(|error| panic!("{}", error.emit_to_string(&source)));
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        )
        .validate(&module)
        .unwrap_or_else(|error| panic!("{}", error.emit_to_string(&source)));
        assert!(
            source
                .matches("sprite_table[u32(in.user_parameters.w)]")
                .count()
                >= 2
        );
    }
}

fn png(seed: u8) -> Vec<u8> {
    encode_png(&DecodedTexture {
        width: 4,
        height: 4,
        rgba: (0..16)
            .flat_map(|i: u8| {
                [
                    seed.wrapping_add(i * 13),
                    i * 17,
                    255 - i * 17,
                    if i % 3 == 0 { 128 } else { 255 },
                ]
            })
            .collect(),
    })
    .unwrap()
}

fn fixture(count: usize, with_materials: bool) -> (GamePackage, [Uuid; 4]) {
    let mut project = Project::new("Bindless sprite parity".into(), "empty").unwrap();
    project.settings.two_dimensional = true;
    let ids = [11, 22, 33, 44].map(Uuid::from_u128);
    let images = [17, 29, 42, 90].map(png);
    for (i, (&id, image)) in ids.iter().zip(&images).enumerate() {
        project.textures.insert(
            id,
            TextureAsset::from_png(format!("Patch-{i}.png"), image).unwrap(),
        );
    }
    for index in 0..count {
        let mut patch = Entity::sprite(
            "Patch",
            [
                (index % 20) as f32 * 0.22 - 2.0,
                (index % 11) as f32 * 0.21 - 1.0,
                0.,
            ],
            [0.8, 0.65, 1.0],
            [0.4, 0.7, 0.9, 0.63],
        );
        let visual = patch.visual.as_mut().unwrap();
        visual.texture = Some(ids[if index % 2 == 0 { index / 2 % 2 } else { 2 }]);
        visual.unlit = true;
        if index % 3 == 0 {
            visual.region = Some(TextureRegion {
                x: 1,
                y: 0,
                width: 3,
                height: 4,
            });
            visual.repeat = [1.5, 2.0];
        }
        if with_materials && index == count / 2 {
            visual.material = Some(crate::authoring::Material2D {
                parameter_map: Some(ids[3]),
                emission: 0.4,
                ..Default::default()
            });
        }
        if with_materials && index == count / 2 + 5 {
            visual.material_program = Some(crate::material::MaterialProgram::V1 {
                source: "out g r b".into(),
            });
        }
        project.scene.entities.push(patch);
    }
    let mut game = GamePackage::new(project);
    for (id, image) in ids.into_iter().zip(images) {
        game.textures.insert(id, STANDARD.encode(image));
    }
    assert_eq!(
        game.pack_textures(&ids[..2].iter().copied().collect())
            .unwrap(),
        2
    );
    assert_eq!(game.atlas.pages.len(), 1);
    (game, ids)
}

fn assert_parity(direct: &mut Renderer, table: &mut Renderer, scene: &crate::Scene, view: &View) {
    direct.render(scene, view, None).unwrap();
    table.render(scene, view, None).unwrap();
    let expected = direct.pixels().unwrap();
    let actual = table.pixels().unwrap();
    let differences = expected.iter().zip(&actual).filter(|(a, b)| a != b).count();
    assert_eq!(differences, 0, "sprite texture parity");
}

#[test]
#[ignore = "requires native texture binding arrays and MIR_BINDLESS_TEXTURES=1"]
fn bindless_preserves_atlas_order_uv_materials_and_in_flight_replacement() {
    let (mut game, ids) = fixture(196, true);
    let mut direct = pollster::block_on(Renderer::offscreen(128, 128)).unwrap();
    let mut table = pollster::block_on(Renderer::offscreen(128, 128)).unwrap();
    direct.bindless = None;
    assert!(
        table.bindless.is_some(),
        "enable MIR_BINDLESS_TEXTURES=1 on a texture-array adapter"
    );
    println!(
        "bindless parity on {} ({:?}); visibility={}",
        table.adapter_name,
        table.adapter_backend,
        table.visibility.is_some()
    );
    for gpu in [&mut direct, &mut table] {
        gpu.load_textures(&game).unwrap();
    }
    let view = View {
        zoom: 3.8,
        grid: false,
        ..Default::default()
    };
    for (smooth, bloom) in [
        (false, false),
        (true, false),
        (true, cfg!(feature = "post-fx")),
    ] {
        game.project.scene.smooth_sprites = smooth;
        game.project.scene.graphics.bloom = bloom;
        assert_parity(&mut direct, &mut table, &game.project.scene, &view);
        let stats = table.last_frame_stats();
        assert!(stats.bindless_draws > 0);
        assert!(stats.world_texture_bindings < direct.last_frame_stats().world_texture_bindings);
        assert_eq!(table.gpu_pixels(), direct.gpu_pixels());
    }
    // Keep a submission in flight while the old texture table gets replaced.
    table.render(&game.project.scene, &view, None).unwrap();
    for gpu in [&mut direct, &mut table] {
        gpu.retain_textures(&[ids[0], ids[1], ids[3]]);
        gpu.set_texture(ids[2], &png(175)).unwrap();
    }
    assert_parity(&mut direct, &mut table, &game.project.scene, &view);
    assert!(table.last_frame_stats().bindless_draws > 0);

    let capacity = table.bindless.as_ref().unwrap().slots;
    let small = png(32);
    for gpu in [&mut direct, &mut table] {
        for index in 0..capacity {
            gpu.set_texture(Uuid::from_u128(1000 + index as u128), &small)
                .unwrap();
        }
    }
    assert_parity(&mut direct, &mut table, &game.project.scene, &view);
    assert_eq!(table.last_frame_stats().bindless_draws, 0);
    assert!(table.bindless.as_ref().unwrap().table.is_none());
    for gpu in [&mut direct, &mut table] {
        gpu.retain_textures(&ids);
    }

    let mut a = crate::runtime::Runtime::from_current_scene(&game.project).unwrap();
    let mut b = crate::runtime::Runtime::from_current_scene(&game.project).unwrap();
    for _ in 0..4 {
        a.step_frame(1. / 60., &Default::default());
        b.step_frame(1. / 60., &Default::default());
        direct.render(a.active_scene(), &view, None).unwrap();
        table.render(b.active_scene(), &view, None).unwrap();
        assert!(table.last_frame_stats().bindless_draws > 0);
        assert_eq!(direct.pixels().unwrap(), table.pixels().unwrap());
        assert_eq!(
            crate::runtime::checkpoint::state_hash(&a).unwrap(),
            crate::runtime::checkpoint::state_hash(&b).unwrap()
        );
    }
}

#[cfg(feature = "render-profiling")]
#[test]
#[ignore = "requires native bindless support and MIR_BINDLESS_TEXTURES=1"]
fn bindless_profiles_binding_changes_submit_time_and_texture_bytes() {
    use std::time::Instant;
    const SAMPLES: usize = 80;
    let view = View {
        zoom: 3.8,
        grid: false,
        ..Default::default()
    };
    for count in [48, 512] {
        let (mut game, _) = fixture(count, false);
        if count == 512
            && let Some(path) = std::env::var_os("MIR_BINDLESS_PROFILE_FIXTURE")
        {
            std::fs::write(path, game.to_json().unwrap()).unwrap();
        }
        let mut expected = None;
        for bindless in [false, true] {
            let mut gpu =
                pollster::block_on(Renderer::offscreen_with_pass_profiling(192, 192)).unwrap();
            assert!(gpu.bindless.is_some());
            if !bindless {
                gpu.bindless = None;
            }
            gpu.load_textures(&game).unwrap();
            let mut render = Vec::with_capacity(SAMPLES);
            let mut submit = Vec::with_capacity(SAMPLES);
            for frame in 0..(20 + SAMPLES) {
                game.project.scene.entities[0]
                    .visual
                    .as_mut()
                    .unwrap()
                    .color[0] = (frame % 2) as f32;
                let start = Instant::now();
                gpu.render(&game.project.scene, &view, None).unwrap();
                if frame >= 20 {
                    render.push(start.elapsed().as_secs_f64() * 1000.);
                    submit.push(gpu.cpu_render_profile().unwrap().submit.as_secs_f64() * 1000.);
                }
                gpu.flush_render_profile(|_| {}).unwrap();
            }
            render.sort_unstable_by(f64::total_cmp);
            submit.sort_unstable_by(f64::total_cmp);
            let p95 = (SAMPLES * 95).div_ceil(100) - 1;
            let p99 = (SAMPLES * 99).div_ceil(100) - 1;
            let bytes = gpu.gpu_pixels() * 4;
            let stats = gpu.last_frame_stats();
            println!(
                "{} {:?}, sprites={count}, visibility={}, bindless={bindless}, texture_bindings={}, world_draws={}, sprite_bytes={bytes}, render_p95/p99={:.4}/{:.4}ms, submit_p95/p99={:.4}/{:.4}ms",
                gpu.adapter_name,
                gpu.adapter_backend,
                gpu.visibility.is_some(),
                stats.world_texture_bindings,
                stats.world_draws,
                render[p95],
                render[p99],
                submit[p95],
                submit[p99]
            );
            if let Some((pixels, prior_bytes)) = &expected {
                assert_eq!(&gpu.pixels().unwrap(), pixels);
                assert_eq!(bytes, *prior_bytes);
                assert_eq!(stats.world_texture_bindings, 1);
            } else {
                assert_eq!(stats.world_texture_bindings, count as u32);
                expected = Some((gpu.pixels().unwrap(), bytes));
            }
        }
    }
}
