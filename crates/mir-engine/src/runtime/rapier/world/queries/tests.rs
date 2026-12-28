use super::*;
use crate::{Body, BodyKind, Collider2D, ColliderShape, Entity, PhysicsVersion, Project};

const ALL: u32 = u32::MAX;
const NONE: Uuid = Uuid::nil();

fn scene() -> Project {
    let mut p = Project::new("Query geometry".into(), "empty").unwrap();
    p.settings.two_dimensional = true;
    p.settings.physics.version = PhysicsVersion::V2;
    p
}

fn solid(x: f32, shapes: Vec<ColliderShape>) -> Entity {
    let mut e = Entity::sprite("Target", [x, 0., 0.], [6., 6., 1.], [1.; 4]);
    e.body = Some(Body {
        kind: BodyKind::Static,
        ..Default::default()
    });
    e.collider = Some(Collider2D {
        shapes,
        ..Default::default()
    });
    e.gameplay.layer = 2;
    e
}

fn circle(y: f32) -> ColliderShape {
    ColliderShape::Circle {
        radius: 0.5,
        offset: [0., y],
    }
}

fn close(v: [f32; 2], expected: [f32; 2]) {
    for (a, b) in v.into_iter().zip(expected) {
        assert!((a - b).abs() < 0.001, "{v:?} vs {expected:?}");
    }
}

#[test]
fn single_overlap_prefers_first_slot_even_with_compound_parts() {
    let mut p = scene();
    let first = solid(0., vec![circle(0.1), circle(-0.1)]);
    let second = solid(0.1, vec![circle(0.)]);
    let (a, b) = (first.id, second.id);
    p.scene.entities.extend([first, second]);
    let mut runtime = Runtime::new(&p).unwrap();
    runtime.refresh_gameplay_view();
    let probe = QueryShape::Circle { radius: 0.25 };
    for (mask, skip, expected) in [(4, NONE, Some(a)), (4, a, Some(b)), (2, NONE, None)] {
        let hit = runtime.overlap_shape(probe, [0.6, 0.], mask, skip);
        assert_eq!(hit.map(|h| h.entity), expected);
        assert_eq!(
            runtime.gameplay.read.overlap_shape(probe, [0.6, 0.], mask, skip),
            hit
        );
    }
}

#[test]
fn casts_report_the_target_surface_and_leave_the_compound_gap_empty() {
    let mut p = scene();
    let target = solid(3., vec![circle(1.), circle(-1.)]);
    let id = target.id;
    p.scene.entities.push(target);
    let mut runtime = Runtime::new(&p).unwrap();
    runtime.refresh_gameplay_view();
    let view = &runtime.gameplay.read;
    let probe = QueryShape::Circle { radius: 0.25 };
    let (from, to) = ([0., 1.], [6., 1.]);
    let hit = runtime.raycast_hit(from, to, 4, NONE).unwrap();
    assert_eq!(hit.entity, id);
    close(hit.point, [2.5, 1.]);
    close(hit.normal, [-1., 0.]);
    assert!((hit.fraction - 2.5 / 6.).abs() < 1e-5);
    assert_eq!(view.raycast(from, to, 4, NONE), Some(hit.fraction));
    let sweep = runtime.shape_cast(probe, from, to, 4, NONE).unwrap();
    assert_eq!(sweep.entity, id);
    close(sweep.point, hit.point);
    close(sweep.normal, hit.normal);
    assert!((sweep.fraction - 2.25 / 6.).abs() < 1e-5);
    assert_eq!(view.shape_cast(probe, from, to, 4, NONE), Some(sweep));
    let overlap = runtime.overlap_shape(probe, [2.375, 1.], 4, NONE).unwrap();
    assert_eq!(overlap.fraction, 0.);
    close(overlap.point, hit.point);
    close(overlap.normal, hit.normal);
    assert_eq!(
        view.overlap_shape(probe, [2.375, 1.], 4, NONE),
        Some(overlap)
    );
    assert_eq!(runtime.raycast_hit([0.; 2], [6., 0.], ALL, NONE), None);
    assert_eq!(
        runtime.shape_cast(probe, [0.; 2], [6., 0.], ALL, NONE),
        None
    );
    assert_eq!(runtime.overlap_shape(probe, [3., 0.], ALL, NONE), None);
    let box_at = |angle| QueryShape::Box {
        half_extents: [0.2, 0.8],
        angle,
    };
    assert!(
        runtime
            .shape_cast(box_at(0.), [0.; 2], [6., 0.], ALL, NONE)
            .is_some()
    );
    assert_eq!(
        runtime.shape_cast(box_at(90.), [0.; 2], [6., 0.], ALL, NONE),
        None
    );
}

#[test]
fn mirrored_hull_and_segment_use_current_ecs_transforms_before_rapier_steps() {
    let mut p = scene();
    let target = solid(
        0.,
        vec![
            ColliderShape::Convex {
                points: vec![[0., 1.], [2., 1.], [0., 3.]],
            },
            ColliderShape::Polyline {
                points: vec![[3., 1.], [3., 3.]],
                closed: false,
            },
        ],
    );
    let id = target.id;
    p.scene.entities.push(target);
    let mut runtime = Runtime::new(&p).unwrap();
    let handle = runtime.entity_handle(id).unwrap();
    runtime.refresh_gameplay_view();
    assert!(
        runtime
            .raycast_hit([-1., 1.5], [1., 1.5], ALL, NONE)
            .is_some()
    );
    let pose = runtime.transforms.get_mut(handle).unwrap();
    pose.scale[1] = -1.;
    pose.position[0] = 1.;
    let (from, to) = ([0., -1.5], [3., -1.5]);
    assert_eq!(runtime.gameplay.read.raycast_hit(from, to, ALL, NONE), None);
    let hit = runtime.raycast_hit(from, to, ALL, NONE).unwrap();
    close(hit.point, [1., -1.5]);
    close(hit.normal, [-1., 0.]);
    assert_eq!(runtime.raycast_hit([0., 1.5], [3., 1.5], ALL, NONE), None);
    let line = runtime
        .raycast_hit([5., -2.], [3., -2.], ALL, NONE)
        .unwrap();
    close(line.point, [4., -2.]);
    close(line.normal, [1., 0.]);
    runtime.refresh_gameplay_view();
    assert_eq!(
        runtime.gameplay.read.raycast_hit(from, to, ALL, NONE),
        Some(hit)
    );
    let physics = runtime.physics_v2.as_deref().unwrap();
    let body = (Some(handle.slot()), runtime.world_matrix(handle), [3.; 2]);
    let point = |x, y| {
        (
            None,
            glam::Mat4::from_translation(glam::vec3(x, y, 0.)),
            [0.; 2],
        )
    };
    assert!(physics.intersects_shapes(body, point(1.25, -1.5)));
    assert!(!physics.intersects_shapes(body, point(2.75, -2.)));
    assert!(physics.intersects_shapes(point(1.25, -1.5), body));
}

#[test]
fn active_solids_are_ordered_by_fraction_then_slot_and_filtered_by_mask_and_id() {
    let mut p = scene();
    let mut first = solid(4., vec![circle(0.)]);
    first.body = Some(Body::default());
    let mut second = solid(4., vec![circle(0.)]);
    second.gameplay.layer = 1;
    let mut sensor = solid(1., vec![circle(0.)]);
    sensor.collider.as_mut().unwrap().sensor = true;
    let near = solid(2., vec![circle(0.)]);
    let (moving, fixed, nearest) = (first.id, second.id, near.id);
    p.scene.entities.extend([first, second, sensor, near]);
    let mut runtime = Runtime::new(&p).unwrap();
    runtime.refresh_gameplay_view();
    for (mask, ignore, expected) in [
        (ALL, NONE, Some(nearest)),
        (ALL, nearest, Some(moving)),
        (2, NONE, Some(fixed)),
        (2, fixed, None),
        (0, NONE, None),
    ] {
        let hit = runtime.raycast_hit([0.; 2], [8., 0.], mask, ignore);
        assert_eq!(hit.map(|h| h.entity), expected);
        assert_eq!(
            hit,
            runtime
                .gameplay
                .read
                .raycast_hit([0.; 2], [8., 0.], mask, ignore)
        );
    }
}

#[test]
fn transient_crossings_resolve_relative_motion_without_filling_compound_gaps() {
    let mut p = scene();
    let mut trigger = solid(3., vec![circle(-1.), circle(1.)]);
    trigger.collider.as_mut().unwrap().sensor = true;
    let id = trigger.id;
    p.scene.entities.push(trigger);
    let runtime = Runtime::new(&p).unwrap();
    let physics = runtime.physics_v2.as_deref().unwrap();
    let handle = runtime.entity_handle(id).unwrap();
    let sensor = (Some(handle.slot()), runtime.world_matrix(handle), [3.; 2]);
    let at = |x, y, h| {
        (
            None,
            glam::Mat4::from_translation(glam::vec3(x, y, 0.)),
            [h; 2],
        )
    };
    // The sensor moves from -3 to +3, the other body does not move at all.
    let relative = [-6., 0.];
    for half in [0., 0.125] {
        assert!(physics.swept_sensor(sensor, None, at(0., 1., half), relative));
        assert!(!physics.swept_sensor(sensor, None, at(0., 0., half), relative));
        assert!(!physics.swept_sensor(sensor, None, at(0., 1., half), [0.; 2]));
        assert!(!physics.swept_sensor(sensor, None, at(3., 1., half), relative));
        assert!(!physics.swept_sensor(sensor, None, at(-3., 1., half), relative));
    }
    // A point grazing the outer edge of a circle never enters the trigger.
    assert!(!physics.swept_sensor(sensor, None, at(0., 1.5, 0.), relative));
    // A legacy gameplay area substitutes its own geometry for the two parts.
    let area = rapier2d::prelude::ColliderBuilder::cuboid(0.2, 0.2)
        .translation(Vector::new(3., 0.))
        .sensor(true)
        .build();
    assert!(physics.swept_sensor(sensor, Some(&area), at(0., 0., 0.1), relative));
    assert!(!physics.swept_sensor(sensor, Some(&area), at(0., 1., 0.1), relative));
}

#[test]
fn long_casts_keep_disc_witnesses_and_do_not_hit_a_near_miss() {
    let mut p = scene();
    let target = solid(0., vec![circle(0.)]);
    let id = target.id;
    p.scene.entities.push(target);
    let runtime = Runtime::new(&p).unwrap();
    let from = [-8192., 0.];
    let to = [8192., 0.];
    let probe = QueryShape::Circle { radius: 0.25 };
    let ray = |a, b| runtime.raycast_hit(a, b, ALL, NONE);
    let sweep = |a, b| runtime.shape_cast(probe, a, b, ALL, NONE);
    for (hit, radius) in [
        (ray(from, to).unwrap(), 0.5),
        (sweep(from, to).unwrap(), 0.75),
    ] {
        assert_eq!(hit.entity, id);
        assert_eq!(hit.fraction, (8192. - radius) / 16384.);
        close(hit.normal, [-1., 0.]);
        close(hit.point, [-0.5, 0.]);
    }
    assert_eq!(ray(from, [-0.5, 0.]).unwrap().fraction, 1.);
    assert_eq!(sweep(from, [-0.75, 0.]).unwrap().fraction, 1.);
    assert_eq!(sweep([-0.75, 0.], to).unwrap().fraction, 0.);
    assert_eq!(ray([-8192., 0.51], [8192., 0.51]), None);
    // These diagonals overlap the bounding boxes but miss the actual discs.
    assert_eq!(ray([-8192., -8191.25], [8192., 8192.75]), None);
    assert_eq!(sweep([-8192., -8190.875], [8192., 8193.125]), None);
    let physics = runtime.physics_v2.as_deref().unwrap();
    let origin = (
        Some(runtime.entity_handle(id).unwrap().slot()),
        glam::Mat4::IDENTITY,
        [0.; 2],
    );
    let point = (
        None,
        glam::Mat4::from_translation(glam::vec3(to[0], 0., 0.)),
        [0.; 2],
    );
    assert!(physics.swept_sensor(origin, None, point, [16384., 0.]));
}

#[test]
fn shallow_segment_crossings_and_collinear_endpoints_are_distinct_from_parallel_misses() {
    let mut p = scene();
    p.scene.entities.push(solid(
        0.,
        vec![ColliderShape::Polyline {
            points: vec![[-1., 0.], [1., 0.]],
            closed: false,
        }],
    ));
    let runtime = Runtime::new(&p).unwrap();
    let ray = |a, b| runtime.raycast_hit(a, b, ALL, NONE);
    let hit = ray([-1., -0.0001], [1., 0.0001]).unwrap();
    assert_eq!(hit.fraction, 0.5);
    close(hit.point, [0.; 2]);
    close(hit.normal, [0., -1.]);
    assert_eq!(ray([-1., 0.0001], [1., 0.0001]), None);
    assert_eq!(ray([-2., 0.], [-1., 0.]).unwrap().fraction, 1.);
    assert_eq!(ray([2., 0.], [-2., 0.]).unwrap().fraction, 0.25);
    assert_eq!(ray([0., 0.], [-2., 0.]).unwrap().fraction, 0.);
    assert_eq!(ray([2., 0.], [3., 0.]), None);
}

#[test]
fn point_and_short_rays_keep_finite_witnesses_and_bad_shapes_are_rejected() {
    let mut p = scene();
    p.scene.entities.push(solid(
        0.,
        vec![
            circle(2.),
            ColliderShape::Polyline {
                points: vec![[0., -1.], [0., 1.]],
                closed: false,
            },
        ],
    ));
    let runtime = Runtime::new(&p).unwrap();
    let ray = |a, b| runtime.raycast_hit(a, b, ALL, NONE);
    let inside = ray([0., 2.], [0., 2.]).unwrap();
    assert_eq!(inside.fraction, 0.);
    assert_eq!(inside.normal, [0.; 2]);
    close(inside.point, [0., 2.]);
    assert_eq!(ray([0.45, 2.45], [0.45, 2.45]), None);
    let edge = ray([-1e-6, 0.], [1e-6, 0.]).unwrap();
    close(edge.point, [0., 0.]);
    close(edge.normal, [-1., 0.]);
    assert!((edge.fraction - 0.5).abs() < 0.0001);
    assert_eq!(ray([f32::NAN, 0.], [0., 2.]), None);
    for invalid in [
        QueryShape::Circle { radius: 0. },
        QueryShape::Circle {
            radius: f32::INFINITY,
        },
        QueryShape::Box {
            half_extents: [-1., 1.],
            angle: 0.,
        },
        QueryShape::Box {
            half_extents: [1.; 2],
            angle: f32::NAN,
        },
    ] {
        assert!(
            runtime
                .overlap_shape(invalid, [0., 2.], ALL, NONE)
                .is_none()
        );
    }
}

#[test]
fn distinct_overlaps_keep_lowest_slots_even_when_snapshot_order_changes() {
    let mut project = scene();
    for _ in 0..=MAX_OVERLAPS {
        project.scene.entities.push(solid(0., vec![circle(0.), circle(0.)]));
    }
    let mut world = Runtime::new(&project).unwrap();
    world.refresh_gameplay_view();
    let shape = QueryShape::Circle { radius: 0.25 };
    let center = [0.6, 0.];
    let first = world.overlap_shape(shape, center, ALL, NONE).unwrap();
    let read = std::rc::Rc::get_mut(&mut world.gameplay.read).unwrap();
    read.queries.as_mut().unwrap().leaves.reverse();
    for n in [0, 1, MAX_OVERLAPS, MAX_OVERLAPS + 1] {
        let mut hits = [QueryHit::default(); MAX_OVERLAPS + 1];
        let mut snapshot = hits;
        let count = n.min(MAX_OVERLAPS);
        assert_eq!(world.overlap_shape_into(shape, center, ALL, NONE, &mut hits[..n]), (count, true));
        assert_eq!(world.gameplay.read.overlap_shape_into(shape, center, ALL, NONE, &mut snapshot[..n]), (count, true));
        assert_eq!(hits, snapshot);
        for (hit, entity) in hits[..count].iter().zip(&project.scene.entities) {
            assert_eq!(hit.entity, entity.id);
        }
        assert_eq!(hits[count], QueryHit::default());
        if count > 0 {
            assert_eq!(hits[0], first);
        }
    }
    let mut hits = [QueryHit::default(); MAX_OVERLAPS];
    assert_eq!(world.overlap_shape_into(shape, center, 4, first.entity, &mut hits), (MAX_OVERLAPS, false));
    assert_eq!(world.overlap_shape_into(shape, center, 1, NONE, &mut []), (0, false));
}

#[test]
fn tiles_merge_last_and_sensors_are_excluded() {
    let mut p = scene();
    let mut sensor = solid(0., vec![circle(0.)]);
    sensor.collider.as_mut().unwrap().sensor = true;
    let body = solid(0., vec![circle(0.)]);
    let id = body.id;
    p.scene.entities.extend([sensor, body]);
    let mut world = Runtime::new(&p).unwrap();
    world.tile_colliders = vec![([0.; 3], [2.; 2], 0., 0.); 2];
    let mut hits = [QueryHit::default(); 2];
    let shape = QueryShape::Circle { radius: 0.25 };
    assert_eq!(world.overlap_shape_into(shape, [0.; 2], ALL, NONE, &mut hits), (2, false));
    assert_eq!(hits.map(|h| h.entity), [id, NONE]);
    assert_eq!(world.overlap_shape_into(shape, [0.; 2], 1, NONE, &mut hits[..1]), (1, false));
    assert!(hits[0].entity.is_nil());
    p.settings.physics.version = PhysicsVersion::V1;
    for entity in &mut p.scene.entities { entity.collider = None; }
    let legacy = Runtime::new(&p).unwrap();
    assert_eq!(legacy.overlap_shape_into(shape, [0.; 2], ALL, NONE, &mut hits), (0, false));
}
