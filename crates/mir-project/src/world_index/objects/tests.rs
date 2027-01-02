use super::*;
use mir_engine::{
    Body, BodyKind, Collider2D, Entity, Project,
    vector_path::{PathStroke, StrokeCap, StrokeJoin, VectorPath},
};

fn sprite(id: u128, x: f32, y: f32, size: [f32; 3]) -> Entity {
    let mut entity = Entity::sprite("Region fixture", [x, y, 0.], size, [1.; 4]);
    entity.id = Uuid::from_u128(id);
    entity
}

fn scene(entities: Vec<Entity>) -> Scene {
    let mut scene = Project::new("Coverage fixtures".into(), "empty")
        .unwrap()
        .scene;
    scene.entities = entities;
    scene
}

#[test]
fn owner_uses_half_open_world_origin_and_references_remain_unique_after_reopen() {
    let mut invisible = sprite(3, -64.25, -0.25, [1.; 3]);
    invisible.visual = None;
    let source = scene(vec![sprite(7, 64., -64., [2.; 3]), invisible]);
    let expected = scene_coverage(&source).unwrap();
    assert_eq!(
        expected[0],
        ObjectCoverage {
            id: Uuid::from_u128(7),
            owner: RegionCoord([1, -1]),
            regions: vec![
                RegionCoord([0, -2]),
                RegionCoord([0, -1]),
                RegionCoord([1, -2]),
                RegionCoord([1, -1]),
            ],
        }
    );
    assert_eq!(
        expected[1],
        ObjectCoverage {
            id: Uuid::from_u128(3),
            owner: RegionCoord([-2, -1]),
            regions: vec![RegionCoord([-2, -1])],
        }
    );
    let reopened: Scene = serde_json::from_slice(&serde_json::to_vec(&source).unwrap()).unwrap();
    assert_eq!(scene_coverage(&reopened).unwrap(), expected);
}

#[test]
fn curve_control_points_and_stroke_cross_regions_after_parent_rotation_and_pivot() {
    let mut parent = sprite(1, 62., 61.75, [1.; 3]);
    parent.group = true;
    parent.visual = None;
    let half_turn = std::f32::consts::FRAC_1_SQRT_2;
    parent.transform.rotation = [0., 0., half_turn, half_turn];
    parent.transform.scale = [2., 1.5, 1.];
    let mut child = sprite(2, 1.25, 0., [1., 2., 1.]);
    child.parent = Some(parent.id);
    let visual = child.visual.as_mut().unwrap();
    visual.pivot = [0., 0.5];
    visual.shape = Shape::VectorPath {
        // Both endpoints stay in x region 0. The transformed cubic extends
        // across x = 64 and the outline crosses y = 64.
        path: VectorPath::new(
            vec![
                PathCommand::MoveTo([-0.25, 0.]),
                PathCommand::CubicTo {
                    control1: [-0.25, -2.],
                    control2: [0.25, -2.],
                    to: [0.25, 0.],
                },
            ],
            None,
            Some(PathStroke {
                width: 1.,
                cap: StrokeCap::Round,
                join: StrokeJoin::Miter,
            }),
        )
        .unwrap(),
        direct: false,
    };
    let coverage = scene_coverage(&scene(vec![child, parent])).unwrap();
    let child = &coverage[0];
    assert_eq!(child.owner, RegionCoord([0, 1]));
    assert_eq!(
        child.regions,
        [
            RegionCoord([0, 0]),
            RegionCoord([0, 1]),
            RegionCoord([1, 0]),
            RegionCoord([1, 1]),
        ]
    );
    assert_eq!(coverage[1].regions, [RegionCoord([0, 0])]);
}

#[test]
fn pivoted_artwork_and_independent_collision_chain_both_contribute_references() {
    let mut object = sprite(1, 63., 63., [3., 1., 1.]);
    object.visual.as_mut().unwrap().pivot = [0., 0.5];
    object.body = Some(Body {
        kind: BodyKind::Static,
        ..Default::default()
    });
    object.collider = Some(Collider2D {
        shapes: vec![ColliderShape::Polyline {
            points: vec![[0., 0.], [-4., 3.]],
            closed: false,
        }],
        ..Collider2D::default()
    });
    let coverage = scene_coverage(&scene(vec![object])).unwrap();
    assert_eq!(coverage[0].owner, RegionCoord([0, 0]));
    assert_eq!(
        coverage[0].regions,
        [
            RegionCoord([0, 0]),
            RegionCoord([0, 1]),
            RegionCoord([1, 0])
        ]
    );
}

#[test]
fn rejects_invalid_geometry_and_reference_counts_before_expanding() {
    let mut bad = sprite(1, 0., 0., [1.; 3]);
    bad.transform.position[1] = f32::NAN;
    assert!(
        scene_coverage(&scene(vec![bad.clone()]))
            .unwrap_err()
            .contains("Non-finite transform")
    );

    bad.transform.position[1] = i32::MAX as f32;
    assert!(
        scene_coverage(&scene(vec![bad.clone()]))
            .unwrap_err()
            .contains("signed world")
    );

    bad.transform.position[1] = 0.;
    bad.transform.scale = [100_000.; 3];
    assert!(
        scene_coverage(&scene(vec![bad]))
            .unwrap_err()
            .contains("too many regions")
    );
}

#[test]
fn rejects_duplicate_ids_and_unresolved_parent_chains() {
    let mut child = sprite(1, 0., 0., [1.; 3]);
    let parent = sprite(2, 0., 0., [1.; 3]);
    assert!(
        scene_coverage(&scene(vec![child.clone(), child.clone()]))
            .unwrap_err()
            .contains("Duplicate")
    );
    child.parent = Some(parent.id);
    assert_eq!(
        scene_coverage(&scene(vec![child.clone()])).unwrap_err(),
        "Missing entity parent"
    );
    child.parent = Some(child.id);
    assert!(
        scene_coverage(&scene(vec![child]))
            .unwrap_err()
            .contains("cyclic")
    );
}
