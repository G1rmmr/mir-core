//! Collision shapes separate from a body's visual (`mir.collider`, physics v2 only).
//!
//! A body without this component collides as a box of its visual size times its
//! transform's scale, as it always has. With it, the body collides with the listed shapes
//! instead. Offsets, angles and points are world units in the entity's frame: they turn
//! with the entity's world rotation but ignore its scale, because circles and capsules have
//! no meaning under a non-uniform scale.
use serde::{Deserialize, Serialize};

/// Most shapes one collider holds; two or more make a compound collider.
pub const MAX_SHAPES: usize = 8;
/// Smallest and largest size, radius or height, in world units.
pub const SIZE_RANGE: std::ops::RangeInclusive<f32> = 0.001..=10000.;
/// Largest offset or point coordinate magnitude, in world units.
pub const MAX_COORDINATE: f32 = 10000.;
/// Fewest and most points of a convex polygon.
pub const CONVEX_POINTS: std::ops::RangeInclusive<usize> = 3..=16;
/// Fewest and most points of a polyline.
pub const POLYLINE_POINTS: std::ops::RangeInclusive<usize> = 2..=256;
/// Smallest and largest density, in mass per square world unit.
pub const DENSITY_RANGE: std::ops::RangeInclusive<f32> = 0.001..=10000.;

fn is_zero(value: &f32) -> bool {
    *value == 0.
}
fn is_origin(value: &[f32; 2]) -> bool {
    *value == [0.; 2]
}
fn one() -> f32 {
    1.
}
fn is_one(value: &f32) -> bool {
    *value == 1.
}

/// One collision shape of a [`Collider2D`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ColliderShape {
    /// A rectangle.
    Box {
        /// Width and height, each 0.001 to 10000.
        size: [f32; 2],
        /// Centre relative to the entity origin.
        #[serde(default, skip_serializing_if = "is_origin")]
        offset: [f32; 2],
        /// Turn in degrees, -360 to 360, counterclockwise.
        #[serde(default, skip_serializing_if = "is_zero")]
        angle: f32,
    },
    /// A circle.
    Circle {
        /// Radius, 0.001 to 10000.
        radius: f32,
        /// Centre relative to the entity origin.
        #[serde(default, skip_serializing_if = "is_origin")]
        offset: [f32; 2],
    },
    /// A vertical capsule: a rectangle with half circles on its top and bottom.
    Capsule {
        /// Radius of the end caps, 0.001 to 10000.
        radius: f32,
        /// Total height from the bottom of one cap to the top of the other, 0.001 to
        /// 10000 and more than twice the radius.
        height: f32,
        /// Centre relative to the entity origin.
        #[serde(default, skip_serializing_if = "is_origin")]
        offset: [f32; 2],
        /// Turn in degrees, -360 to 360, counterclockwise.
        #[serde(default, skip_serializing_if = "is_zero")]
        angle: f32,
    },
    /// A convex polygon: 3 to 16 points relative to the entity origin, counterclockwise,
    /// each a corner of the polygon (no repeated or collinear points).
    Convex {
        /// The corners.
        points: Vec<[f32; 2]>,
    },
    /// A chain of segments through 2 to 256 points relative to the entity origin; static
    /// and kinematic bodies only. Each segment collides on both sides.
    Polyline {
        /// The points the chain passes through; consecutive points differ.
        points: Vec<[f32; 2]>,
        /// Adds a segment from the last point back to the first (3 points or more).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        closed: bool,
    },
}

impl ColliderShape {
    /// The `kind` the file names this shape with.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Box { .. } => "box",
            Self::Circle { .. } => "circle",
            Self::Capsule { .. } => "capsule",
            Self::Convex { .. } => "convex",
            Self::Polyline { .. } => "polyline",
        }
    }

    /// Number of Rapier colliders the shape becomes: one segment collider per polyline
    /// segment, one collider otherwise.
    pub fn collider_count(&self) -> usize {
        match self {
            Self::Polyline { points, closed } => {
                points.len().saturating_sub(1) + usize::from(*closed)
            }
            _ => 1,
        }
    }

    /// A box, circle or capsule of `kind` sized to fit `size`, or a triangle or a
    /// two-point line inside it, for editors that switch a shape's kind.
    pub fn fitting(kind: &str, size: [f32; 2]) -> Option<Self> {
        let [w, h] = size.map(|v| v.abs().clamp(0.001, 10000.));
        Some(match kind {
            "box" => Self::Box {
                size: [w, h],
                offset: [0.; 2],
                angle: 0.,
            },
            "circle" => Self::Circle {
                radius: (w.min(h) * 0.5).max(0.001),
                offset: [0.; 2],
            },
            "capsule" => {
                let radius = (w * 0.5).min(h * 0.25).max(0.001);
                Self::Capsule {
                    radius,
                    height: h.max(radius * 2. + 0.001),
                    offset: [0.; 2],
                    angle: 0.,
                }
            }
            "convex" => {
                // Not so flat that the top corner turns less than validation's 2°.
                let h = h.max(w / 100.);
                Self::Convex {
                    points: vec![[-w * 0.5, -h * 0.5], [w * 0.5, -h * 0.5], [0., h * 0.5]],
                }
            }
            "polyline" => Self::Polyline {
                points: vec![[-w * 0.5, 0.], [w * 0.5, 0.]],
                closed: false,
            },
            _ => return None,
        })
    }

    fn validate(&self) -> Result<(), String> {
        let size = |name: &str, value: f32| {
            if SIZE_RANGE.contains(&value) {
                Ok(())
            } else {
                Err(format!(
                    "mir.collider: {} {name} must be 0.001 to 10000",
                    self.kind()
                ))
            }
        };
        let place = |offset: [f32; 2], angle: f32| {
            if offset.iter().all(|v| (-MAX_COORDINATE..=MAX_COORDINATE).contains(v))
                && (-360.0..=360.).contains(&angle)
            {
                Ok(())
            } else {
                Err(format!(
                    "mir.collider: {} offset must be -10000 to 10000 and angle -360 to 360",
                    self.kind()
                ))
            }
        };
        let points_in_range = |points: &[[f32; 2]]| {
            if points
                .iter()
                .flatten()
                .all(|v| (-MAX_COORDINATE..=MAX_COORDINATE).contains(v))
            {
                Ok(())
            } else {
                Err(format!(
                    "mir.collider: {} points must be -10000 to 10000",
                    self.kind()
                ))
            }
        };
        match self {
            Self::Box {
                size: [w, h],
                offset,
                angle,
            } => {
                size("width", *w)?;
                size("height", *h)?;
                place(*offset, *angle)
            }
            Self::Circle { radius, offset } => {
                size("radius", *radius)?;
                place(*offset, 0.)
            }
            Self::Capsule {
                radius,
                height,
                offset,
                angle,
            } => {
                size("radius", *radius)?;
                size("height", *height)?;
                if *height <= radius * 2. {
                    return Err(
                        "mir.collider: capsule height must be more than twice its radius".into(),
                    );
                }
                place(*offset, *angle)
            }
            Self::Convex { points } => {
                if !CONVEX_POINTS.contains(&points.len()) {
                    return Err("mir.collider: a convex shape has 3 to 16 points".into());
                }
                points_in_range(points)?;
                if !is_convex_hull(points) {
                    return Err("mir.collider: convex points must be the corners of a convex polygon in counterclockwise order, each corner turning at least 2° and every side at least 0.001 long".into());
                }
                Ok(())
            }
            Self::Polyline { points, closed } => {
                if !POLYLINE_POINTS.contains(&points.len()) || (*closed && points.len() < 3) {
                    return Err(
                        "mir.collider: a polyline has 2 to 256 points, and 3 or more when closed"
                            .into(),
                    );
                }
                points_in_range(points)?;
                let repeats = points.windows(2).any(|pair| pair[0] == pair[1])
                    || (*closed && points.first() == points.last());
                if repeats {
                    return Err(
                        "mir.collider: consecutive polyline points must differ".into(),
                    );
                }
                Ok(())
            }
        }
    }
}

/// Least turn at a convex corner, as the cosine of the angle between the normals of its
/// two sides. Parry drops a corner that turns less than about 1.5° when it builds the
/// polygon (and refuses a polygon left with fewer than three corners), so validation asks
/// for 2° and the runtime polygon keeps every point the file and the outline have.
const MIN_CORNER_TURN_COS: f32 = 0.999_390_8; // cos 2°

/// Whether `points` are exactly the corners of their convex hull in counterclockwise
/// order, starting at any corner: no repeated, collinear or inner points, a polygon with
/// an area, sides at least 0.001 long and corners that turn at least 2°.
pub fn is_convex_hull(points: &[[f32; 2]]) -> bool {
    let n = points.len();
    if n < 3 {
        return false;
    }
    // Side normals in f32 as parry computes them; a short side or a shallow corner fails.
    let normal = |i: usize| {
        let [a, b] = [points[i], points[(i + 1) % n]];
        let side = glam::Vec2::new(b[0] - a[0], b[1] - a[1]);
        (side.length() >= 0.001).then(|| glam::Vec2::new(side.y, -side.x).normalize())
    };
    for i in 0..n {
        let (Some(first), Some(second)) = (normal(i), normal((i + 1) % n)) else {
            return false;
        };
        if first.dot(second) > MIN_CORNER_TURN_COS {
            return false;
        }
    }
    // Widen before subtracting: two small, distinct corners seen from a
    // distant vertex can otherwise collapse onto the same ray.
    let vertex = |i: usize| glam::DVec2::from_array(points[i % n].map(f64::from));
    let mut angle = 0_f64;
    for i in 0..n {
        let incoming = vertex(i + 1) - vertex(i);
        let outgoing = vertex(i + 2) - vertex(i + 1);
        let cross = incoming.perp_dot(outgoing);
        if cross <= 0. {
            return false;
        }
        angle += cross.atan2(incoming.dot(outgoing));
    }
    // A star also turns left at each corner but winds more than once.
    (angle - std::f64::consts::TAU).abs() < 1e-6
}

/// Whether a world matrix mirrors the plane (a negative scale on one axis). The runtime
/// then flips its shapes in y before turning them by the angle of the matrix's x axis:
/// a flip in x by angle `a` is a flip in y by `a + π`.
pub fn mirrored(matrix: glam::Mat4) -> bool {
    matrix.x_axis.x * matrix.y_axis.y - matrix.x_axis.y * matrix.y_axis.x < 0.
}

/// Collision shapes of a body that replace its visual box (`mir.collider`, physics v2
/// only).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Collider2D {
    /// 1 to 8 shapes; two or more make a compound collider of one body.
    pub shapes: Vec<ColliderShape>,
    /// Makes every shape a sensor that overlaps without pushing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sensor: bool,
    /// Only the upper surfaces support bodies. A solid static or kinematic platform
    /// with this flag lets characters and dynamic bodies pass through from below.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub one_way: bool,
    /// Contact friction, 0 to 1; without it the body's friction applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub friction: Option<f32>,
    /// Bounciness, 0 to 1; without it the body's restitution applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restitution: Option<f32>,
    /// Mass per square world unit, 0.001 to 10000; defaults to 1, the density of a body
    /// without this component.
    #[serde(default = "one", skip_serializing_if = "is_one")]
    pub density: f32,
}

impl Collider2D {
    /// One box of `size` at the entity origin: what a body without this component
    /// collides with, when `size` is its visual size times its scale.
    pub fn boxed(size: [f32; 2]) -> Self {
        Self {
            shapes: vec![ColliderShape::Box {
                size: size.map(|v| v.abs().clamp(0.001, 10000.)),
                offset: [0.; 2],
                angle: 0.,
            }],
            sensor: false,
            one_way: false,
            friction: None,
            restitution: None,
            density: 1.,
        }
    }

    /// Number of Rapier colliders the shapes become.
    pub fn collider_count(&self) -> usize {
        self.shapes.iter().map(ColliderShape::collider_count).sum()
    }

    /// Checks the shape count, geometry, materials and body restrictions.
    pub fn validate(&self, body: &crate::BodyKind) -> Result<(), String> {
        if !(1..=MAX_SHAPES).contains(&self.shapes.len()) {
            return Err("mir.collider holds 1 to 8 shapes".into());
        }
        if self.one_way && (self.sensor || *body == crate::BodyKind::Dynamic) {
            return Err(
                "mir.collider: one_way requires a solid static or kinematic body".into(),
            );
        }
        for shape in &self.shapes {
            shape.validate()?;
            if matches!(shape, ColliderShape::Polyline { .. }) && *body == crate::BodyKind::Dynamic
            {
                return Err(
                    "mir.collider: a polyline can only belong to a static or kinematic body"
                        .into(),
                );
            }
        }
        if [self.friction, self.restitution]
            .into_iter()
            .flatten()
            .any(|v| !(0.0..=1.).contains(&v))
        {
            return Err("mir.collider: friction and restitution must be 0 to 1".into());
        }
        if !DENSITY_RANGE.contains(&self.density) {
            return Err("mir.collider: density must be 0.001 to 10000".into());
        }
        Ok(())
    }

    /// Calls `draw` with each shape's outline in world space under `matrix`, the entity's
    /// world matrix: a closed outline repeats its first point at the end. Scale is left
    /// out, as at runtime.
    pub fn outlines(&self, matrix: glam::Mat4, mut draw: impl FnMut(&[glam::Vec3])) {
        use glam::{Vec2, Vec3};
        let origin = matrix.w_axis.truncate();
        let turn = Vec2::from_angle(matrix.x_axis.y.atan2(matrix.x_axis.x));
        // A mirroring matrix turns by `turn` after flipping y, as the runtime places shapes.
        let flip = if mirrored(matrix) { Vec2::new(1., -1.) } else { Vec2::ONE };
        let place = |offset: [f32; 2], angle: f32, point: Vec2| {
            let local = Vec2::from_angle(angle.to_radians()).rotate(point) + Vec2::from(offset);
            origin + turn.rotate(local * flip).extend(0.)
        };
        // One closed polyline is the largest outline. Reuse its scratch
        // space for every part of the collider, including the closing point.
        let mut points = [Vec3::ZERO; *POLYLINE_POINTS.end() + 1];
        for shape in &self.shapes {
            let (count, closed) = match shape {
                ColliderShape::Box {
                    size,
                    offset,
                    angle,
                } => {
                    let corners = [[-0.5, -0.5], [0.5, -0.5], [0.5, 0.5], [-0.5, 0.5]];
                    for (out, [x, y]) in points.iter_mut().zip(corners) {
                        *out = place(*offset, *angle, Vec2::new(x * size[0], y * size[1]));
                    }
                    (4, true)
                }
                ColliderShape::Circle { radius, offset } => {
                    for (i, out) in points[..24].iter_mut().enumerate() {
                        let direction = Vec2::from_angle(i as f32 * std::f32::consts::TAU / 24.);
                        *out = place(*offset, 0., direction * *radius);
                    }
                    (24, true)
                }
                ColliderShape::Capsule {
                    radius,
                    height,
                    offset,
                    angle,
                } => {
                    let half = (height * 0.5 - radius).max(0.);
                    for (i, point) in points[..13].iter_mut().enumerate() {
                        let direction = Vec2::from_angle(i as f32 * std::f32::consts::PI / 12.);
                        *point = place(*offset, *angle, Vec2::Y * half + direction * *radius);
                    }
                    for (i, point) in points[13..26].iter_mut().enumerate() {
                        let direction = Vec2::from_angle(
                            std::f32::consts::PI + i as f32 * std::f32::consts::PI / 12.,
                        );
                        *point = place(*offset, *angle, -Vec2::Y * half + direction * *radius);
                    }
                    (26, true)
                }
                ColliderShape::Convex { points: chain }
                | ColliderShape::Polyline { points: chain, .. } => {
                    if chain.len() > *POLYLINE_POINTS.end() {
                        continue;
                    }
                    for (out, point) in points.iter_mut().zip(chain) {
                        *out = place([0.; 2], 0., Vec2::from(*point));
                    }
                    (chain.len(), !matches!(shape, ColliderShape::Polyline { closed: false, .. }))
                }
            };
            if closed && count > 0 {
                points[count] = points[0];
                draw(&points[..=count]);
            } else {
                draw(&points[..count]);
            }
        }
    }
}

impl Default for Collider2D {
    fn default() -> Self {
        Self::boxed([1.; 2])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BodyKind;

    #[test]
    fn convex_points_must_be_their_counterclockwise_hull() {
        let square = [[0., 0.], [1., 0.], [1., 1.], [0., 1.]];
        assert!(is_convex_hull(&square));
        assert!(is_convex_hull(&[[10000., 10000.], [0., 0.], [0.0012, 0.001]]));
        // Any starting corner.
        assert!(is_convex_hull(&[[1., 1.], [0., 1.], [0., 0.], [1., 0.]]));
        // Clockwise, an inner point, a collinear point, a repeat, a line, a star.
        assert!(!is_convex_hull(&[[0., 0.], [0., 1.], [1., 1.], [1., 0.]]));
        assert!(!is_convex_hull(&[[0., 0.], [1., 0.], [0.5, 0.2], [1., 1.], [0., 1.]]));
        assert!(!is_convex_hull(&[[0., 0.], [0.5, 0.], [1., 0.], [1., 1.], [0., 1.]]));
        assert!(!is_convex_hull(&[[0., 0.], [1., 0.], [1., 0.], [1., 1.]]));
        assert!(!is_convex_hull(&[[0., 0.], [1., 0.], [2., 0.]]));
        let star: Vec<[f32; 2]> = (0..5)
            .map(|i| {
                let a = i as f32 * 2. * std::f32::consts::TAU / 5.;
                [a.cos(), a.sin()]
            })
            .collect();
        assert!(!is_convex_hull(&star));
        // A corner that turns less than 2°, which parry would drop (leaving a line here),
        // and a side shorter than 0.001.
        assert!(!is_convex_hull(&[[0., 0.], [10., 0.], [5., 0.001]]));
        assert!(!is_convex_hull(&[[0., 0.], [10., 0.], [10., 1.], [5., 1.04], [0., 1.]]));
        assert!(is_convex_hull(&[[0., 0.], [10., 0.], [10., 1.], [5., 1.1], [0., 1.]]));
        assert!(!is_convex_hull(&[[0., 0.], [1., 0.], [1., 1.], [0.9995, 1.]]));
    }

    /// Shapes an editor fits to a size are valid for every size, flat, thin or mirrored
    /// (a negative scale gives a negative size).
    #[test]
    fn fitted_shapes_are_valid_and_ignore_the_sign_of_the_size() {
        for size in [[1., 1.], [10., 0.001], [0.001, 10.], [10000., 0.001], [-2., 1.]] {
            for kind in ["box", "circle", "capsule", "convex", "polyline"] {
                let shape = ColliderShape::fitting(kind, size).unwrap();
                let body = if kind == "polyline" { BodyKind::Static } else { BodyKind::Dynamic };
                let collider = Collider2D {
                    shapes: vec![shape],
                    ..Default::default()
                };
                assert_eq!(collider.validate(&body), Ok(()), "{kind} fitting {size:?}");
            }
        }
        assert_eq!(
            ColliderShape::fitting("box", [-2., 1.]),
            ColliderShape::fitting("box", [2., 1.])
        );
    }

    /// A mirrored entity's outline is mirrored, as the runtime places the shape: a circle
    /// up and to the right of an entity flipped in x is drawn up and to the left.
    #[test]
    fn mirrored_outlines_flip_their_shapes() {
        let collider = Collider2D {
            shapes: vec![ColliderShape::Circle {
                radius: 0.25,
                offset: [1., 0.5],
            }],
            ..Default::default()
        };
        let matrix = glam::Mat4::from_translation(glam::Vec3::new(5., 3., 0.))
            * glam::Mat4::from_scale(glam::Vec3::new(-1., 1., 1.));
        assert!(mirrored(matrix));
        let mut centre = None;
        collider.outlines(matrix, |points| {
            assert_eq!(points.first(), points.last());
            let ring = &points[..points.len() - 1];
            centre = Some(ring.iter().copied().sum::<glam::Vec3>() / ring.len() as f32);
        });
        let centre = centre.unwrap();
        assert!((centre - glam::Vec3::new(4., 3.5, 0.)).length() < 1e-4, "{centre}");
    }

    #[test]
    fn shapes_round_trip_and_defaults_stay_out_of_the_file() {
        let text = r#"{"shapes":[{"kind":"box","size":[1,2]},{"kind":"circle","radius":0.5,"offset":[0,0.5]},{"kind":"capsule","radius":0.25,"height":1.25,"angle":15},{"kind":"convex","points":[[0,0],[1,0],[0.5,1]]},{"kind":"polyline","points":[[0,0],[4,1],[8,1]],"closed":true}],"friction":0.25}"#;
        let collider: Collider2D = serde_json::from_str(text).unwrap();
        assert_eq!(collider.density, 1.);
        assert!(!collider.one_way);
        assert_eq!(collider.collider_count(), 1 + 1 + 1 + 1 + 3);
        let value = serde_json::to_value(&collider).unwrap();
        assert_eq!(
            value,
            serde_json::json!({"shapes":[
                {"kind":"box","size":[1.0,2.0]},
                {"kind":"circle","radius":0.5,"offset":[0.0,0.5]},
                {"kind":"capsule","radius":0.25,"height":1.25,"angle":15.0},
                {"kind":"convex","points":[[0.0,0.0],[1.0,0.0],[0.5,1.0]]},
                {"kind":"polyline","points":[[0.0,0.0],[4.0,1.0],[8.0,1.0]],"closed":true}],
                "friction":0.25})
        );
        assert_eq!(serde_json::from_value::<Collider2D>(value).unwrap(), collider);
        assert!(collider.validate(&BodyKind::Static).is_ok());
        assert!(collider.validate(&BodyKind::Kinematic).is_ok());
        // A polyline on a dynamic body is refused.
        assert!(collider.validate(&BodyKind::Dynamic).is_err());
        // Unknown fields and kinds are refused.
        for bad in [
            r#"{"shapes":[{"kind":"box","size":[1,1],"radius":1}]}"#,
            r#"{"shapes":[{"kind":"star","size":[1,1]}]}"#,
            r#"{"shapes":[],"mass":1}"#,
        ] {
            assert!(serde_json::from_str::<Collider2D>(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn limits_refuse_every_out_of_range_value() {
        let mut platform = Collider2D {
            one_way: true,
            ..Default::default()
        };
        assert!(platform.validate(&BodyKind::Static).is_ok());
        assert!(platform.validate(&BodyKind::Kinematic).is_ok());
        assert!(platform.validate(&BodyKind::Dynamic).unwrap_err().contains("one_way"));
        platform.sensor = true;
        assert!(platform.validate(&BodyKind::Static).unwrap_err().contains("one_way"));
        let valid = |shape: ColliderShape| Collider2D {
            shapes: vec![shape],
            ..Default::default()
        };
        let check = |collider: Collider2D, ok: bool| {
            assert_eq!(collider.validate(&BodyKind::Static).is_ok(), ok, "{collider:?}");
        };
        let shape = |size: [f32; 2], offset: [f32; 2], angle: f32| ColliderShape::Box {
            size,
            offset,
            angle,
        };
        check(valid(shape([0.001, 10000.], [-10000., 10000.], 360.)), true);
        check(valid(shape([0.0009, 1.], [0.; 2], 0.)), false);
        check(valid(shape([1., 10001.], [0.; 2], 0.)), false);
        check(valid(shape([1.; 2], [10000.5, 0.], 0.)), false);
        check(valid(shape([1.; 2], [0.; 2], -361.)), false);
        check(valid(shape([1.; 2], [0.; 2], f32::NAN)), false);
        let capsule = |radius, height| ColliderShape::Capsule {
            radius,
            height,
            offset: [0.; 2],
            angle: 0.,
        };
        check(valid(capsule(0.5, 1.001)), true);
        check(valid(capsule(0.5, 1.)), false);
        check(valid(capsule(0.0009, 1.)), false);
        check(
            valid(ColliderShape::Circle {
                radius: 10000.1,
                offset: [0.; 2],
            }),
            false,
        );
        let polygon = |n: usize| -> Vec<[f32; 2]> {
            (0..n)
                .map(|i| {
                    let a = i as f32 * std::f32::consts::TAU / n as f32;
                    [a.cos(), a.sin()]
                })
                .collect()
        };
        check(valid(ColliderShape::Convex { points: polygon(16) }), true);
        check(valid(ColliderShape::Convex { points: polygon(17) }), false);
        check(valid(ColliderShape::Convex { points: polygon(2) }), false);
        let line = |n: usize, closed| ColliderShape::Polyline {
            points: (0..n).map(|i| [i as f32, (i % 2) as f32]).collect(),
            closed,
        };
        check(valid(line(256, false)), true);
        check(valid(line(257, false)), false);
        check(valid(line(1, false)), false);
        check(valid(line(2, true)), false);
        check(
            valid(ColliderShape::Polyline {
                points: vec![[0., 0.], [0., 0.], [1., 0.]],
                closed: false,
            }),
            false,
        );
        let box_ = || shape([1.; 2], [0.; 2], 0.);
        check(
            Collider2D {
                shapes: vec![box_(); 8],
                ..Default::default()
            },
            true,
        );
        for shapes in [vec![], vec![box_(); 9]] {
            check(
                Collider2D {
                    shapes,
                    ..Default::default()
                },
                false,
            );
        }
        for (friction, restitution, density) in [
            (Some(1.01), None, 1.),
            (Some(-0.01), None, 1.),
            (None, Some(1.01), 1.),
            (None, None, 0.0009),
            (None, None, 10001.),
        ] {
            check(
                Collider2D {
                    friction,
                    restitution,
                    density,
                    ..Default::default()
                },
                false,
            );
        }
    }
}
