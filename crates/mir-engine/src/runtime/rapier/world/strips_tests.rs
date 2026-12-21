use super::*;
use crate::{Body, Entity, Project, runtime::Input};
use uuid::Uuid;

/// Verify actual Rapier contact count, not only the deduplicated entity events
/// from the allocation fixture. The peak must exceed the old one-strip budget.
#[test]
fn v2_multiple_long_polylines_exceed_the_old_budget_and_rewind() {
    for (strips, bridge) in [(2, false), (4, false), (2, true)] {
        let planks = if bridge { 1 } else { strips };
        let spacing = if bridge { 8.125 } else { 16. };
        let plank_center = |i: usize| {
            if bridge {
                spacing * 0.5
            } else {
                spacing * i as f32
            }
        };
        let plank_id = |i: usize| Uuid::from_u128(0x5b00 + i as u128);
        let mut project = Project::new("Many long static polylines".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        project.settings.physics.version = PhysicsVersion::V2;
        for index in 0..strips {
            let mut strip = Entity::sprite(
                "Dense strip",
                [index as f32 * spacing, 0., 0.],
                [1.; 3],
                [1.; 4],
            );
            strip.body = Some(Body {
                kind: BodyKind::Static,
                ..Default::default()
            });
            strip.collider = Some(Collider2D {
                shapes: vec![ColliderShape::Polyline {
                    points: (0..=255).map(|i| [(i as f32 - 127.5) / 32., 0.]).collect(),
                    closed: false,
                }],
                ..Default::default()
            });
            project.scene.entities.push(strip);
        }
        for index in 0..planks {
            let mut plank = Entity::sprite(
                "Wide plank",
                [plank_center(index), 1., 0.],
                [1.; 3],
                [1.; 4],
            );
            plank.id = plank_id(index);
            plank.body = Some(Body {
                mass: Some(1.),
                lock_rotation: true,
                ..Default::default()
            });
            plank.collider = Some(Collider2D {
                shapes: vec![ColliderShape::Box {
                    size: [if bridge { 16. } else { 7.875 }, 0.5],
                    offset: [0.; 2],
                    angle: 0.,
                }],
                ..Default::default()
            });
            project.scene.entities.push(plank);
        }
        project.validate().unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        let previous_budget = planks * 64 + (256 - 56);
        let mut first = None;
        for attempt in 0..2 {
            let mut peak = 0;
            for _ in 0..60 {
                runtime.step(1. / 60., Input::default());
                let physics = runtime.physics_v2.as_ref().unwrap();
                peak = peak.max(
                    physics
                        .world()
                        .contact_pairs()
                        .filter(|p| p.has_any_active_contact())
                        .count(),
                );
            }
            assert!(
                peak > previous_budget,
                "{strips} strips, bridge={bridge}: peak {peak} <= previous budget {previous_budget}",
            );
            for index in 0..planks {
                let [x, y] = runtime.entity_position_2d(plank_id(index)).unwrap();
                assert!(
                    (x - plank_center(index)).abs() < 0.1 && (y - 0.25).abs() < 0.03,
                    "plank {index} at {x}, {y}"
                );
            }
            assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
            let hash = crate::runtime::checkpoint::state_hash(&runtime).unwrap();
            if let Some((old_peak, ref old_hash)) = first {
                assert_eq!(peak, old_peak);
                assert_eq!(&hash, old_hash, "physics diverged after the rewind");
            } else {
                first = Some((peak, hash));
            }
            if attempt == 0 {
                runtime.rewind();
            }
        }
    }
}
