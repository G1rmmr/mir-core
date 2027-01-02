use super::*;
use crate::{
    Project, package,
    runtime::{Input, Runtime},
    texture::TextureAsset,
    tilemap::Layer,
};

fn tile_appearance(texture: Uuid, x: u32) -> TileAppearance {
    TileAppearance {
        texture,
        region: Some(TextureRegion {
            x,
            y: 0,
            width: 1,
            height: 1,
        }),
    }
}

#[test]
fn texture_keyed_conversion_preserves_exact_frames_and_replay() {
    let scene = Uuid::from_u128(1);
    let base = Uuid::from_u128(4);
    let other = Uuid::from_u128(5);
    let unused = Uuid::from_u128(6);
    let clips = BTreeMap::from([
        (
            base,
            FrameClip {
                frames: vec![base, other, base],
                fps: 13.25,
                looping: true,
                ..Default::default()
            },
        ),
        (
            unused,
            FrameClip {
                frames: vec![other, base],
                fps: 29.7,
                looping: false,
                ..Default::default()
            },
        ),
    ]);
    let appearance = [tile_appearance(base, 0), tile_appearance(base, 1)];
    let definitions = TileAnimations::from_legacy(scene, appearance, &clips).unwrap();
    assert_eq!(
        TileAnimations::from_legacy(scene, appearance.into_iter().rev(), &clips).unwrap(),
        definitions
    );
    assert_eq!(definitions.legacy_clips(), clips);
    assert_ne!(
        definitions.definition(appearance[0]).unwrap().0,
        definitions.definition(appearance[1]).unwrap().0
    );
    for base in appearance {
        let clip = definitions.definition(base).unwrap().1.clip.unwrap();
        for index in 0..1_000 {
            let seconds = index as f32 / 60.;
            assert_eq!(
                definitions.clips[&clip].frame(seconds, base),
                clips[&base.texture]
                    .frame(seconds)
                    .map(|texture| TileAppearance { texture, ..base })
            );
        }
    }
}

#[test]
fn independent_clips_share_a_sheet_through_serialization_playback_and_deletion() {
    let texture = Uuid::from_u128(1);
    let water = Uuid::from_u128(2);
    let flame = Uuid::from_u128(3);
    let mut project = Project::new("Independent tile clips".into(), "empty").unwrap();
    project.textures.insert(
        texture,
        TextureAsset {
            name: "Water and flame".into(),
            folder: None,
            sha256: "0".repeat(64),
            width: 4,
            height: 1,
        },
    );
    for (cell, clip, x, ticks) in [(0, water, 0, 2), (1, flame, 2, 8)] {
        let appearance = tile_appearance(texture, x);
        project.scene.tiles.push(Tile {
            cell: [cell, 0],
            layer: Layer::Ground,
            texture: Some(texture),
            region: appearance.region,
        });
        project.scene.tile_animations.definitions.insert(
            Uuid::from_u128(7 + cell as u128),
            TileDefinition {
                appearance,
                clip: Some(clip),
            },
        );
        project.scene.tile_animations.clips.insert(
            clip,
            TileClip {
                frames: TileClipFrames::Timed(vec![
                    TileClipFrame { appearance, ticks },
                    TileClipFrame {
                        appearance: tile_appearance(texture, x + 1),
                        ticks: 12,
                    },
                ]),
                looping: true,
            },
        );
    }

    let replay = |project: &Project| {
        project.validate().unwrap();
        let mut runtime = Runtime::new(project).unwrap();
        let mut regions = vec![];
        for _ in 0..20 {
            runtime.step(1. / 60., Input::default());
            regions.push(
                runtime
                    .snapshot()
                    .tiles
                    .into_iter()
                    .map(|tile| tile.region.unwrap().x)
                    .collect::<Vec<_>>(),
            );
        }
        regions
    };
    let measure = |source: &Project| {
        let mut runtime = Runtime::new(source).unwrap();
        let view = crate::camera::View::default();
        let mut frame = crate::runtime::PresentationFrame::default();
        frame.update(&runtime, &view);
        let mut calls = 0;
        let mut bytes = 0;
        for _ in 0..120 {
            runtime.step(1. / 60., Input::default());
            let measured = allocation_counter::measure(|| {
                std::hint::black_box(frame.update(&runtime, &view));
            });
            calls += measured.count_total;
            bytes += measured.bytes_total;
        }
        (calls, bytes)
    };
    let mut static_sheet = project.clone();
    static_sheet.scene.tile_animations = TileAnimations::default();
    assert_eq!(measure(&static_sheet), (0, 0));
    assert_eq!(measure(&project), (0, 0));

    let frames = replay(&project);
    assert!(frames.contains(&vec![1, 2]));
    assert!(frames.contains(&vec![1, 3]));
    assert!(frames.contains(&vec![0, 3]));
    let encoded = serde_json::to_vec(&project).unwrap();
    let mut reopened = serde_json::from_slice::<Project>(&encoded).unwrap();
    assert_eq!(
        reopened.scene.tile_animations,
        project.scene.tile_animations
    );
    assert_eq!(replay(&reopened), frames);
    assert_eq!(reopened.render_texture_ids(), [texture].into());

    reopened.scene.tile_animations.clips.remove(&water);
    assert!(reopened.validate().unwrap_err().contains("missing clip"));
    reopened
        .scene
        .tile_animations
        .definitions
        .get_mut(&Uuid::from_u128(7))
        .unwrap()
        .clip = None;
    for (actual, before) in replay(&reopened).iter().zip(frames) {
        assert_eq!(*actual, [0, before[1]]);
    }

    let old_template = package::PLAYER_PACKAGE_V4.as_bytes();
    assert!(
        package::check_player_features(old_template, &project)
            .unwrap_err()
            .contains(package::PLAYER_INDEPENDENT_TILE_CLIPS)
    );
    let new_template = format!(
        "{} {} {} {} {}",
        package::PLAYER_PACKAGE_V4,
        package::PLAYER_MAP_FX_CAPABILITY,
        package::PLAYER_TEXTURE_REGIONS,
        package::PLAYER_TEXTURE_CAPABILITY,
        package::PLAYER_INDEPENDENT_TILE_CLIPS
    );
    package::check_player_features(new_template.as_bytes(), &project).unwrap();
}
