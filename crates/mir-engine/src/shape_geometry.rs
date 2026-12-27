//! Bounded tessellation and picking of authored planar visuals. Bézier paths use
//! a conservative drawing quad and immutable prepared contours for picking.
use crate::Shape;
use glam::Vec2;

const MAX_POINTS: usize = 32;
const LIMIT: f32 = 10_000.;
const MIN_SIZE: f32 = 0.0001;

impl Shape {
    /// Whether this visual is a procedural two-dimensional primitive.
    pub fn is_planar_primitive(&self) -> bool {
        !matches!(self, Self::Sprite | Self::Cube)
    }

    /// Validate the primitive's coordinates and topology. Coordinates use the local
    /// shape space before multiplication by visual size and the entity transform.
    pub fn validate_geometry(&self) -> Result<(), &'static str> {
        let width = |w: f32| (MIN_SIZE..=LIMIT).contains(&w);
        match self {
            Self::Sprite | Self::Cube => Ok(()),
            Self::VectorPath { path, .. } => path.geometry().map(|_| ()),
            Self::Line { from, to, width: w } => {
                if !width(*w) {
                    return Err("Line width must be finite and in 0.0001..=10000");
                }
                validate_points(&[*from, *to], 2)
            }
            Self::Polyline { points, width: w } => {
                if !width(*w) {
                    return Err("Polyline width must be finite and in 0.0001..=10000");
                }
                validate_points(points, 2)?;
                for triple in points.windows(3) {
                    let a = Vec2::from(triple[1]) - Vec2::from(triple[0]);
                    let b = Vec2::from(triple[2]) - Vec2::from(triple[1]);
                    if a.normalize().dot(b.normalize()) < -0.9999 {
                        return Err("Polyline cannot reverse direction at a join");
                    }
                }
                Ok(())
            }
            Self::Polygon { points } => {
                validate_points(points, 3)?;
                let n = points.len();
                if Vec2::from(points[0]).distance(Vec2::from(points[n - 1])) < MIN_SIZE {
                    return Err("Polygon must not repeat its first point at the end");
                }
                // Simple polygon required. Non-neighboring edges may neither cross nor touch.
                for i in 0..n {
                    let a = points[i];
                    let b = points[(i + 1) % n];
                    let next = points[(i + 2) % n];
                    if cross(a, b, next) == 0. {
                        return Err("Polygon consecutive edges must not be collinear");
                    }
                    for j in i + 2..n {
                        if i == 0 && j == n - 1 {
                            continue;
                        }
                        if intersects(a, b, points[j], points[(j + 1) % n]) {
                            return Err("Polygon edges cannot intersect or touch");
                        }
                    }
                }
                if !triangulate(points, |_| {}) {
                    return Err("Polygon has no valid filled interior");
                }
                Ok(())
            }
            Self::Circle { radius } if width(*radius) => Ok(()),
            Self::Circle { .. } => Err("Circle radius must be finite and in 0.0001..=10000"),
        }
    }

    /// Upper bound on the instance buffer slots required by a visual.
    #[cfg(feature = "render")]
    pub(crate) fn planar_quad_count(&self) -> usize {
        match self {
            Self::Line { .. } | Self::Circle { .. } | Self::VectorPath { .. } => 1,
            Self::Polyline { points, .. } => points.len().saturating_sub(1),
            Self::Polygon { points } => points.len().saturating_sub(2),
            _ => 0,
        }
    }

    /// Upper bound on the number of convex walls used by a body with this visual.
    #[cfg(feature = "render")]
    pub(crate) fn planar_wall_count(&self) -> usize {
        match self {
            // A stroke's joins may form a concave quadrilateral when segments are shorter
            // than their miters. The two rasterized triangles are individually convex.
            Self::Polyline { points, .. } => points.len().saturating_sub(1).saturating_mul(2),
            _ => self.planar_quad_count(),
        }
    }

    /// Decompose a primitive into quads (a triangle repeats its last corner). Returns
    /// false for unsupported or degenerate geometry. A circle's quad is its bounding
    /// square and the sprite shader masks the disc.
    pub(crate) fn planar_quads(&self, mut emit: impl FnMut([Vec2; 4])) -> bool {
        match self {
            Self::Line { from, to, width } => stroke(&[*from, *to], *width, emit),
            Self::Polyline { points, width } => stroke(points, *width, emit),
            Self::Polygon { points } => triangulate(points, |[a, b, c]| {
                emit([a.into(), b.into(), c.into(), c.into()])
            }),
            Self::VectorPath { path, .. } => {
                let Ok(geometry) = path.geometry() else { return false };
                emit(geometry.corners());
                true
            }
            Self::Circle { radius } => {
                let r = *radius;
                emit([
                    Vec2::new(-r, -r),
                    Vec2::new(r, -r),
                    Vec2::new(r, r),
                    Vec2::new(-r, r),
                ]);
                true
            }
            _ => false,
        }
    }

    /// Hit-test the same local geometry rendered by the world draw list.
    pub(crate) fn contains_planar_point(&self, p: Vec2) -> bool {
        if let Self::VectorPath { path, .. } = self {
            return path.geometry().is_ok_and(|g| g.hit(p.as_dvec2()));
        }
        if let Self::Circle { radius } = self {
            return p.length_squared() <= radius * radius;
        }
        let hit_triangle = |a: Vec2, b: Vec2, c: Vec2| {
            let area = (b - a).perp_dot(c - a);
            if area == 0. {
                return false;
            }
            let edges = [
                (b - a).perp_dot(p - a),
                (c - b).perp_dot(p - b),
                (a - c).perp_dot(p - c),
            ];
            edges
                .iter()
                .all(|v| if area > 0. { *v >= 0. } else { *v <= 0. })
        };
        let mut hit = false;
        self.planar_quads(|[a, b, c, d]| {
            hit |= hit_triangle(a, b, c) || hit_triangle(a, c, d);
        }) && hit
    }
}

fn validate_points(points: &[[f32; 2]], minimum: usize) -> Result<(), &'static str> {
    if !(minimum..=MAX_POINTS).contains(&points.len()) {
        return Err("Invalid point count: expected 2–32 for lines or 3–32 for polygons");
    }
    if points
        .iter()
        .flatten()
        .any(|v| !(-LIMIT..=LIMIT).contains(v))
    {
        return Err("Shape coordinates must be finite and between -10000 and 10000");
    }
    if points
        .windows(2)
        .any(|w| Vec2::from(w[0]).distance(Vec2::from(w[1])) < MIN_SIZE)
    {
        return Err("Consecutive shape points must be distinct by at least 0.0001");
    }
    Ok(())
}

fn cross(a: [f32; 2], b: [f32; 2], c: [f32; 2]) -> f64 {
    let a = a.map(f64::from);
    let b = b.map(f64::from);
    let c = c.map(f64::from);
    (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
}

fn intersects(a: [f32; 2], b: [f32; 2], c: [f32; 2], d: [f32; 2]) -> bool {
    let [ab_c, ab_d, cd_a, cd_b] = [
        cross(a, b, c),
        cross(a, b, d),
        cross(c, d, a),
        cross(c, d, b),
    ];
    let between = |a: [f32; 2], b: [f32; 2], x: [f32; 2]| {
        (0..2).all(|axis| (a[axis].min(b[axis])..=a[axis].max(b[axis])).contains(&x[axis]))
    };
    (ab_c * ab_d < 0. && cd_a * cd_b < 0.)
        || ab_c == 0. && between(a, b, c)
        || ab_d == 0. && between(a, b, d)
        || cd_a == 0. && between(c, d, a)
        || cd_b == 0. && between(c, d, b)
}

fn stroke(points: &[[f32; 2]], width: f32, mut emit: impl FnMut([Vec2; 4])) -> bool {
    if !(2..=MAX_POINTS).contains(&points.len()) {
        return false;
    }
    let p = |i| Vec2::from(points[i]);
    let normal = |i| (p(i + 1) - p(i)).normalize_or_zero().perp();
    let half = width * 0.5;
    let mut before = normal(0) * half;
    for i in 0..points.len() - 1 {
        let n = normal(i);
        let end = if i + 2 == points.len() {
            n * half
        } else {
            let miter = (n + normal(i + 1)).normalize_or_zero();
            miter * (half / miter.dot(n).max(0.25))
        };
        emit([p(i) - before, p(i + 1) - end, p(i + 1) + end, p(i) + before]);
        before = end;
    }
    true
}

// Ear clipping over an index array. Accept either winding (including concave input).
fn triangulate(points: &[[f32; 2]], mut emit: impl FnMut([[f32; 2]; 3])) -> bool {
    let mut n = points.len();
    if !(3..=MAX_POINTS).contains(&n) {
        return false;
    }
    let area: f64 = (1..n - 1)
        .map(|i| cross(points[0], points[i], points[i + 1]))
        .sum();
    if area == 0. || !area.is_finite() {
        return false;
    }
    let sign = area.signum();
    let mut indices: [usize; MAX_POINTS] = std::array::from_fn(|i| i);
    // Emit CCW triangles regardless of the authored winding.
    let mut triangle = |mut p: [[f32; 2]; 3]| {
        if sign < 0. {
            p.swap(1, 2);
        }
        emit(p);
    };
    while n > 3 {
        let Some(i) = (0..n).find(|&i| {
            let corners = [indices[(i + n - 1) % n], indices[i], indices[(i + 1) % n]];
            let [a, b, c] = corners.map(|j| points[j]);
            cross(a, b, c) * sign > 0.
                && indices[..n].iter().all(|&j| {
                    corners.contains(&j) || {
                        let p = points[j];
                        [cross(a, b, p), cross(b, c, p), cross(c, a, p)]
                            .iter()
                            .any(|x| x * sign < 0.)
                    }
                })
        }) else {
            return false;
        };
        triangle([
            points[indices[(i + n - 1) % n]],
            points[indices[i]],
            points[indices[(i + 1) % n]],
        ]);
        indices.copy_within(i + 1..n, i);
        n -= 1;
    }
    triangle([points[indices[0]], points[indices[1]], points[indices[2]]]);
    true
}

#[cfg(test)]
pub(crate) fn fixture() -> crate::Project {
    let mut project = crate::Project::new("Planar shapes".into(), "empty").unwrap();
    project.scene.entities.clear();
    project.scene.graphics = Default::default();
    let layer = project.scene.layers[0].id;
    for (i, shape) in [
        Shape::Line {
            from: [-0.8, 0.],
            to: [0.8, 0.],
            width: 0.4,
        },
        Shape::Polyline {
            points: [[-0.6, -0.6], [0., 0.], [0.6, -0.6]].into(),
            width: 0.4,
        },
        Shape::Polygon {
            points: [
                [-0.8, -0.8],
                [0.8, -0.8],
                [0.8, 0.],
                [0., 0.],
                [0., 0.8],
                [-0.8, 0.8],
            ]
            .into(),
        },
        Shape::Circle { radius: 0.8 },
    ]
    .into_iter()
    .enumerate()
    {
        let mut entity = crate::Entity::sprite(
            &format!("Shape {i}"),
            [-4.5 + i as f32 * 3., 0., 0.],
            [1.; 3],
            [
                [1., 0., 0., 1.],
                [0., 1., 0., 1.],
                [0., 0., 1., 1.],
                [1., 1., 0., 1.],
            ][i],
        );
        entity.transform.rotation = glam::Quat::from_rotation_z(0.25).to_array();
        entity.transform.scale = [1.2, 0.8, 1.];
        entity.draw_layer = Some(layer);
        let visual = entity.visual.as_mut().unwrap();
        visual.shape = shape;
        visual.sort_order = i as i32;
        visual.unlit = true;
        project.scene.entities.push(entity);
    }
    project
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn planar_shapes_round_trip_package_and_picking() {
        let project = fixture();
        project.validate().unwrap();
        let serialized = serde_json::to_string(&project).unwrap();
        let reloaded: crate::Project = serde_json::from_str(&serialized).unwrap();
        assert_eq!(project, reloaded);
        assert_eq!(
            serde_json::to_string(&Shape::Sprite).unwrap(),
            r#""sprite""#
        );
        assert_eq!(serde_json::to_string(&Shape::Cube).unwrap(), r#""cube""#);
        let game = crate::package::GamePackage::new(project.clone());
        let restored = crate::package::GamePackage::from_json(&game.to_json().unwrap()).unwrap();
        assert_eq!(restored.project, game.project);
        let view = crate::camera::View {
            grid: false,
            ..Default::default()
        };
        let screen = |p: glam::Vec3| {
            let c = view.matrix(1.).project_point3(p);
            ((c.x + 1.) * 64., (1. - c.y) * 64.)
        };
        for (entity, local) in project.scene.entities.iter().zip([
            Vec2::ZERO,
            Vec2::ZERO,
            Vec2::new(-0.4, -0.4),
            Vec2::ZERO,
        ]) {
            let (x, y) = screen(entity.transform.matrix().transform_point3(local.extend(0.)));
            assert_eq!(
                view.pick(&project.scene, x, y, 128., 128.),
                Some(entity.id.to_string())
            );
        }
        // The concave corner and the corner outside the disc must not pick a bounding box.
        for (index, local) in [(2, Vec2::new(0.4, 0.4)), (3, Vec2::new(0.75, 0.75))] {
            let (x, y) = screen(
                project.scene.entities[index]
                    .transform
                    .matrix()
                    .transform_point3(local.extend(0.)),
            );
            assert_eq!(view.pick(&project.scene, x, y, 128., 128.), None);
        }
        let mut invalid = project;
        invalid.scene.entities[3].visual.as_mut().unwrap().shape = Shape::Circle { radius: -1. };
        assert!(invalid.validate().unwrap_err().contains("Circle radius"));
    }

    #[test]
    fn planar_body_uses_explicit_v2_collider_and_its_visual_occluder() {
        use crate::{
            Body, BodyKind, Collider2D, PhysicsVersion, effects,
            runtime::{Input, Runtime},
        };
        let mut project = fixture();
        project.scene.entities = vec![project.scene.entities.remove(2)];
        project.settings.physics.version = PhysicsVersion::V2;
        let body = &mut project.scene.entities[0];
        body.body = Some(Body {
            kind: BodyKind::Dynamic,
            gravity: 9.8,
            ..Default::default()
        });
        assert!(
            project
                .validate()
                .unwrap_err()
                .contains("explicit physics v2 collider")
        );
        project.scene.entities[0].collider = Some(Collider2D::boxed([0.5, 0.5]));
        project.validate().unwrap();
        let matrices = project.scene.world_matrices();
        let walls = effects::occluders(&project.scene, &Default::default(), &matrices);
        assert_eq!(walls.len(), 4); // concave polygon is decomposed into convex triangles
        assert!(
            walls
                .iter()
                .all(|wall| wall.outline.len() == 3 && wall.owner == 2)
        );
        let initial = project.scene.entities[0].transform.position[1];
        let mut runtime = Runtime::new(&project).unwrap();
        runtime.step(1. / 60., Input::default());
        assert!(runtime.snapshot().entities[0].transform.position[1] < initial);
        project.settings.physics.version = PhysicsVersion::V1;
        assert!(project.validate().is_err());
    }

    #[test]
    fn planar_geometry_checks_shape_topology_and_hits() {
        let concave = Shape::Polygon {
            points: [
                [-1., -1.],
                [1., -1.],
                [1., 0.],
                [0., 0.],
                [0., 1.],
                [-1., 1.],
            ]
            .into(),
        };
        let Shape::Polygon { points } = &concave else {
            unreachable!()
        };
        for shape in [
            concave.clone(),
            Shape::Polygon {
                points: points.iter().copied().rev().collect::<Vec<_>>().into(),
            },
        ] {
            assert!(shape.validate_geometry().is_ok());
            let mut count = 0;
            assert!(shape.planar_quads(|_| count += 1));
            assert_eq!(count, 4);
            assert!(shape.contains_planar_point(Vec2::new(-0.5, 0.5)));
            assert!(!shape.contains_planar_point(Vec2::new(0.5, 0.5)));
        }
        let malformed = [
            Shape::Polygon {
                points: [[0., 0.], [1., 1.], [0., 1.], [1., 0.]].into(),
            },
            Shape::Polygon {
                points: [[0., 0.], [1., 0.]].into(),
            },
            Shape::Line {
                from: [0.; 2],
                to: [0.; 2],
                width: 1.,
            },
            Shape::Circle { radius: f32::NAN },
            Shape::Polyline {
                points: [[0., 0.], [1., 0.], [0., 0.]].into(),
                width: 0.2,
            },
        ];
        for shape in malformed {
            assert!(shape.validate_geometry().is_err(), "{shape:?}");
        }
        let circle = Shape::Circle { radius: 1. };
        assert!(!circle.contains_planar_point(Vec2::new(0.9, 0.9)));
        assert!(circle.contains_planar_point(Vec2::new(0.9, 0.)));
        let line = Shape::Line {
            from: [-1., 0.],
            to: [1., 0.],
            width: 0.2,
        };
        assert!(line.contains_planar_point(Vec2::new(0., 0.05)));
        assert!(!line.contains_planar_point(Vec2::new(0., 0.2)));
    }
}
