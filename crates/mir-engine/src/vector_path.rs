//! Authoring and bounded preparation of local-space Bézier paths.
//!
//! Scene validation prepares immutable fill and stroke geometry once. Clones
//! share it across picking, presentation snapshots and spawned instances.
#[doc(hidden)]
pub mod geometry;
pub(crate) mod stroke;
use std::sync::OnceLock;

/// Distinct authored rows are bounded across scenes and prefabs before uploading.
pub const MAX_SCENE_PATHS: usize = 64;
/// Total prepared edge budget across all scenes and prefabs in a project.
pub const MAX_SCENE_EDGES: usize = 16_384;

use serde::{
    Deserialize, Deserializer, Serialize,
    de::{Error, SeqAccess, Visitor},
};
use std::{fmt, ops::Range, sync::Arc};

/// Maximum number of authored commands in one path, including contour markers.
pub const MAX_PATH_COMMANDS: usize = 128;
/// Maximum number of prepared line segments per path.
pub const MAX_PATH_EDGES: usize = 4096;
const COORD_LIMIT: f32 = 10_000.0;
const MIN_SIZE: f32 = 0.0001;
const MAX_SUBDIVISION_DEPTH: u8 = 16;

/// All points use the same local XY units as planar shapes.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum PathCommand {
    /// Start a new contour at the given point without drawing a segment.
    MoveTo([f32; 2]),
    /// Draw a straight segment from the current point to this endpoint.
    LineTo([f32; 2]),
    /// Draw a quadratic Bézier curve from the current point.
    QuadraticTo {
        /// Control point shared by the start and end tangents.
        control: [f32; 2],
        /// Endpoint that becomes the new current point.
        to: [f32; 2],
    },
    /// Draw a cubic Bézier curve from the current point.
    CubicTo {
        /// Control point adjacent to the start of the curve.
        control1: [f32; 2],
        /// Control point adjacent to the end of the curve.
        control2: [f32; 2],
        /// Endpoint that becomes the new current point.
        to: [f32; 2],
    },
    /// Connect the current point to the contour's start and end the contour.
    Close,
}

/// Interior classification, including holes and self-intersections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FillRule {
    /// Fill points whose signed winding number is nonzero.
    NonZero,
    /// Fill points where a ray crosses the path an odd number of times.
    EvenOdd,
}

/// Shape of the stroke at each end of an open contour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StrokeCap {
    /// End the stroke flush with the endpoint.
    Butt,
    /// Extend the stroke with a semicircle centered on the endpoint.
    Round,
    /// Extend the stroke by half its width along the segment direction.
    Square,
}

/// How consecutive stroke segments meet at a corner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StrokeJoin {
    /// Miter limit is four half-widths, falling back to a bevel.
    Miter,
    /// Round the outer corner with an arc centered on the vertex.
    Round,
    /// Connect the two outer edges with a straight cut across the corner.
    Bevel,
}

/// Outline settings applied to every contour of a vector path.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathStroke {
    /// Full stroke width in local units, in the inclusive range 0.0001 to 10,000.
    pub width: f32,
    /// Treatment of open contour endpoints.
    pub cap: StrokeCap,
    /// Treatment of corners, including the seam of a closed contour.
    pub join: StrokeJoin,
}

/// Validated immutable path data. Cloning shares commands instead of copying
/// their heap storage. Fill and stroke can be enabled independently.
#[derive(Debug, Clone, Serialize)]
pub struct VectorPath {
    commands: Arc<[PathCommand]>,
    fill: Option<FillRule>,
    stroke: Option<PathStroke>,
    #[serde(skip)]
    scene: Arc<OnceLock<Result<geometry::Geometry, &'static str>>>,
}

impl PartialEq for VectorPath {
    fn eq(&self, rhs: &Self) -> bool {
        self.fill == rhs.fill
            && self.stroke == rhs.stroke
            && (Arc::ptr_eq(&self.commands, &rhs.commands) || self.commands == rhs.commands)
    }
}

pub(crate) fn validate_project(project: &crate::Project) -> Result<(), String> {
    let mut remaining = MAX_SCENE_EDGES;
    let paths = project
        .scenes()
        .flat_map(|s| &s.entities)
        .chain(project.prefabs.values().flat_map(|p| &p.entities))
        .filter_map(|e| match &e.visual.as_ref()?.shape {
            crate::Shape::VectorPath { path, .. } => Some(path),
            _ => None,
        });
    for (i, path) in paths.enumerate() {
        if i >= MAX_SCENE_PATHS {
            return Err("Vector path count exceeds project budget".into());
        }
        remaining = remaining
            .checked_sub(path.geometry()?.edges.len())
            .ok_or("Vector path edge budget exceeded across scenes and prefabs")?;
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PathWire {
    #[serde(deserialize_with = "bounded_commands")]
    commands: Vec<PathCommand>,
    fill: Option<FillRule>,
    stroke: Option<PathStroke>,
}

impl<'de> Deserialize<'de> for VectorPath {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = PathWire::deserialize(deserializer)?;
        Self::new(wire.commands, wire.fill, wire.stroke).map_err(D::Error::custom)
    }
}

fn bounded_commands<'de, D: Deserializer<'de>>(de: D) -> Result<Vec<PathCommand>, D::Error> {
    struct Bounded;
    impl<'de> Visitor<'de> for Bounded {
        type Value = Vec<PathCommand>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "at most {MAX_PATH_COMMANDS} path commands")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut commands =
                Vec::with_capacity(seq.size_hint().unwrap_or(0).min(MAX_PATH_COMMANDS));
            while let Some(cmd) = seq.next_element()? {
                if commands.len() == MAX_PATH_COMMANDS {
                    return Err(A::Error::custom("Path command limit exceeded"));
                }
                commands.push(cmd);
            }
            Ok(commands)
        }
    }
    de.deserialize_seq(Bounded)
}

impl VectorPath {
    /// Validate the commands and create a path with a fill, a stroke, or both.
    ///
    /// Each contour must start with [`PathCommand::MoveTo`] and contain at least
    /// one segment. A fill requires every contour to end with [`PathCommand::Close`].
    ///
    /// # Errors
    ///
    /// Returns an error for invalid contours, degenerate segments, out-of-range
    /// coordinates or widths, missing paint, or more than [`MAX_PATH_COMMANDS`] commands.
    pub fn new(
        commands: Vec<PathCommand>,
        fill: Option<FillRule>,
        stroke: Option<PathStroke>,
    ) -> Result<Self, &'static str> {
        if commands.is_empty() || commands.len() > MAX_PATH_COMMANDS {
            return Err("Path requires 1..=128 commands");
        }
        if fill.is_none() && stroke.is_none() {
            return Err("Path requires fill or stroke");
        }
        if stroke.is_some_and(|s| !(MIN_SIZE..=COORD_LIMIT).contains(&s.width)) {
            return Err("Path stroke width must be finite and in 0.0001..=10000");
        }

        let mut current = None;
        let mut has_segment = false;
        let mut contours = 0;
        let valid = |p: [f32; 2]| p.iter().all(|v| (-COORD_LIMIT..=COORD_LIMIT).contains(v));
        for cmd in &commands {
            match *cmd {
                PathCommand::MoveTo(p) => {
                    if current.is_some() && (!has_segment || fill.is_some()) {
                        return Err("Empty or unclosed filled path contour");
                    }
                    if !valid(p) {
                        return Err("Invalid path coordinate");
                    }
                    contours += 1;
                    current = Some(p);
                    has_segment = false;
                    continue;
                }
                PathCommand::Close => {
                    if current.is_none() || !has_segment {
                        return Err("Close requires a nonempty contour");
                    }
                    current = None;
                    continue;
                }
                _ => {}
            }
            let from = current.ok_or("Path segment requires MoveTo")?;
            let distinct = |p: [f32; 2]| {
                let x = f64::from(p[0]) - f64::from(from[0]);
                let y = f64::from(p[1]) - f64::from(from[1]);
                x * x + y * y >= f64::from(MIN_SIZE).powi(2)
            };
            let (points, to) = match *cmd {
                PathCommand::LineTo(p) => ([p, p, p], p),
                PathCommand::QuadraticTo { control, to } => ([control, to, to], to),
                PathCommand::CubicTo {
                    control1,
                    control2,
                    to,
                } => ([control1, control2, to], to),
                _ => unreachable!(),
            };
            if !points.iter().copied().all(valid) {
                return Err("Invalid path coordinate");
            }
            if !points.iter().copied().any(distinct) {
                return Err("Degenerate path segment");
            }
            current = Some(to);
            has_segment = true;
        }
        if contours == 0 || (current.is_some() && (!has_segment || fill.is_some())) {
            return Err("Empty or unclosed filled path contour");
        }
        Ok(Self {
            commands: commands.into(),
            scene: Arc::default(),
            fill,
            stroke,
        })
    }

    pub(crate) fn geometry(&self) -> Result<&geometry::Geometry, &'static str> {
        self.scene
            .get_or_init(|| geometry::Geometry::build(self, 512))
            .as_ref()
            .map_err(|e| *e)
    }

    /// Borrow the authored commands in drawing order, including contour markers.
    pub fn commands(&self) -> &[PathCommand] {
        &self.commands
    }
    /// Return the interior rule, or `None` for a stroke-only path.
    pub fn fill(&self) -> Option<FillRule> {
        self.fill
    }
    /// Return the outline settings, or `None` for a fill-only path.
    pub fn stroke(&self) -> Option<PathStroke> {
        self.stroke
    }

    /// Prepare a bounded polyline approximation in local units, outside the
    /// frame loop. A failed budget returns no partial geometry.
    ///
    /// Each subcurve's control hull must fit within the tolerance of its stored
    /// chord. Endpoints stay in f64 so large offsets do not erase subdivisions.
    /// Choose a tolerance appropriate to the projected size.
    pub fn prepare(&self, tolerance: f32) -> Result<PreparedPath, &'static str> {
        if !(MIN_SIZE..=COORD_LIMIT).contains(&tolerance) {
            return Err("Invalid path flatness tolerance");
        }
        let mut edges = Vec::new();
        let mut contours = Vec::new();
        let mut start = [0.; 2];
        let mut current = start;
        let mut first = 0;
        let mut active = false;
        let to64 = |p: [f32; 2]| p.map(f64::from);
        let tol2 = f64::from(tolerance).powi(2);
        for &cmd in self.commands() {
            match cmd {
                PathCommand::MoveTo(p) => {
                    if active {
                        contours.push(PathContour {
                            edges: first..edges.len(),
                            closed: false,
                        });
                    }
                    first = edges.len();
                    current = p;
                    start = p;
                    active = true;
                }
                PathCommand::LineTo(to) => {
                    push_edge(&mut edges, to64(current), to64(to))?;
                    current = to;
                }
                PathCommand::QuadraticTo { control, to } => {
                    subdivide(
                        [to64(current), to64(control), to64(to)],
                        tol2,
                        0,
                        &mut edges,
                    )?;
                    current = to;
                }
                PathCommand::CubicTo {
                    control1,
                    control2,
                    to,
                } => {
                    subdivide(
                        [to64(current), to64(control1), to64(control2), to64(to)],
                        tol2,
                        0,
                        &mut edges,
                    )?;
                    current = to;
                }
                PathCommand::Close => {
                    push_edge(&mut edges, to64(current), to64(start))?;
                    contours.push(PathContour {
                        edges: first..edges.len(),
                        closed: true,
                    });
                    active = false;
                }
            }
        }
        if active {
            contours.push(PathContour {
                edges: first..edges.len(),
                closed: false,
            });
        }
        Ok(PreparedPath {
            edges: edges.into(),
            contours: contours.into(),
            fill: self.fill,
            stroke: self.stroke,
        })
    }
}

/// Directed CPU reference edge in authored local coordinates. A lower-precision
/// GPU representation must account for quantization in its own error budget.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PathEdge {
    /// Start of the directed segment in local XY coordinates.
    pub from: [f64; 2],
    /// End of the directed segment in local XY coordinates.
    pub to: [f64; 2],
}
/// One contour in the flattened edge list of a [`PreparedPath`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathContour {
    /// Half-open range of indices into [`PreparedPath::edges`].
    pub edges: Range<usize>,
    /// Whether the authored contour ended with [`PathCommand::Close`].
    pub closed: bool,
}
/// Immutable polyline approximation produced by [`VectorPath::prepare`].
/// Clones share the edge and contour arrays.
#[derive(Debug, Clone)]
pub struct PreparedPath {
    edges: Arc<[PathEdge]>,
    contours: Arc<[PathContour]>,
    fill: Option<FillRule>,
    stroke: Option<PathStroke>,
}
impl PreparedPath {
    /// Borrow all directed segments in contour order.
    pub fn edges(&self) -> &[PathEdge] {
        &self.edges
    }
    /// Borrow the edge ranges and closure flags in authored contour order.
    pub fn contours(&self) -> &[PathContour] {
        &self.contours
    }
    /// Return the original stroke settings, if the path has an outline.
    pub fn stroke(&self) -> Option<PathStroke> {
        self.stroke
    }

    /// Allocation-free CPU reference for fill membership. The half-open ray
    /// crossing convention counts shared vertices once. No antialiasing or
    /// stroke coverage is applied here.
    pub fn contains_fill(&self, point: [f32; 2]) -> bool {
        self.contains_fill_f64(point.map(f64::from))
    }

    /// Test a point without narrowing high-precision local coordinates to f32.
    pub fn contains_fill_f64(&self, point: [f64; 2]) -> bool {
        let Some(rule) = self.fill else {
            return false;
        };
        if !point.iter().all(|v| v.is_finite()) {
            return false;
        }
        let [x, y] = point;
        let mut winding = 0i32;
        for edge in self.edges() {
            let [ax, ay] = edge.from;
            let [bx, by] = edge.to;
            let up = ay <= y && y < by;
            let down = by <= y && y < ay;
            if (up || down) && x < ax + (y - ay) * (bx - ax) / (by - ay) {
                winding += if up { 1 } else { -1 };
            }
        }
        match rule {
            FillRule::NonZero => winding != 0,
            FillRule::EvenOdd => winding % 2 != 0,
        }
    }
}

fn push_edge(edges: &mut Vec<PathEdge>, from: [f64; 2], to: [f64; 2]) -> Result<(), &'static str> {
    if from == to {
        return Ok(());
    }
    if edges.len() == MAX_PATH_EDGES {
        return Err("Path edge budget exceeded");
    }
    edges.push(PathEdge { from, to });
    Ok(())
}

fn distance_to_chord_sq(p: [f64; 2], a: [f64; 2], b: [f64; 2]) -> f64 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let length_sq = dx * dx + dy * dy;
    let t = if length_sq > 0. {
        (((p[0] - a[0]) * dx + (p[1] - a[1]) * dy) / length_sq).clamp(0., 1.)
    } else {
        0.
    };
    (p[0] - (a[0] + t * dx)).powi(2) + (p[1] - (a[1] + t * dy)).powi(2)
}

fn subdivide<const N: usize>(
    mut points: [[f64; 2]; N],
    tol2: f64,
    depth: u8,
    edges: &mut Vec<PathEdge>,
) -> Result<(), &'static str> {
    // A loose tolerance can collapse a loop to a point or two opposing chords.
    // Sample a quadratic at least at its midpoint and a cubic at quarters
    // (its midpoint can also coincide with both endpoints). A control hull
    // already on the chord needs no extra edges.
    let limit = if usize::from(depth) < N - 2 { 0. } else { tol2 };
    if points[1..N - 1]
        .iter()
        .all(|p| distance_to_chord_sq(*p, points[0], points[N - 1]) <= limit)
    {
        return push_edge(edges, points[0], points[N - 1]);
    }
    if depth == MAX_SUBDIVISION_DEPTH {
        return Err("Path subdivision depth exceeded");
    }
    let mut left = [[0.; 2]; N];
    let mut right = left;
    left[0] = points[0];
    right[N - 1] = points[N - 1];
    for level in 1..N {
        for i in 0..N - level {
            points[i] = [
                (points[i][0] + points[i + 1][0]) * 0.5,
                (points[i][1] + points[i + 1][1]) * 0.5,
            ];
        }
        left[level] = points[0];
        right[N - level - 1] = points[N - level - 1];
    }
    subdivide(left, tol2, depth + 1, edges)?;
    subdivide(right, tol2, depth + 1, edges)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use PathCommand::*;

    fn square(min: f32, max: f32) -> [PathCommand; 5] {
        [
            MoveTo([min, min]),
            LineTo([max, min]),
            LineTo([max, max]),
            LineTo([min, max]),
            Close,
        ]
    }
    pub(crate) fn ring() -> VectorPath {
        VectorPath::new(
            [square(-1., 1.), square(-0.4, 0.4)].concat(),
            Some(FillRule::EvenOdd),
            None,
        )
        .unwrap()
    }

    pub(crate) fn artwork() -> crate::Project {
        let mut project = crate::Project::new("Vector artwork".into(), "empty").unwrap();
        project.scene.entities.clear();
        project.scene.graphics = Default::default();
        let stroke = VectorPath::new(
            vec![
                MoveTo([-1., 0.]),
                QuadraticTo {
                    control: [0., 2.],
                    to: [1., 0.],
                },
                LineTo([1., -1.]),
            ],
            None,
            Some(PathStroke {
                width: 0.4,
                cap: StrokeCap::Round,
                join: StrokeJoin::Miter,
            }),
        )
        .unwrap();
        for (i, path) in [ring(), stroke].into_iter().enumerate() {
            let mut e = crate::Entity::sprite(
                "Art",
                [i as f32 * 4. - 2., 0., 0.],
                [1.; 3],
                if i == 0 {
                    [1., 0., 0., 1.]
                } else {
                    [0., 1., 0., 1.]
                },
            );
            e.draw_layer = Some(project.scene.layers[0].id);
            let v = e.visual.as_mut().unwrap();
            v.unlit = true;
            v.shape = crate::Shape::VectorPath {
                path,
                direct: false,
            };
            project.scene.entities.push(e);
        }
        project
    }

    #[test]
    fn vector_body_requires_an_explicit_v2_collider_and_respects_shape_limits() {
        let mut project = artwork();
        project.settings.physics.version = crate::PhysicsVersion::V2;
        project.scene.entities[0].body = Some(crate::Body {
            kind: crate::BodyKind::Static,
            ..Default::default()
        });
        assert!(project.validate().unwrap_err().contains("explicit physics v2 collider"));
        project.scene.entities[0].collider = Some(crate::Collider2D {
            shapes: vec![crate::ColliderShape::Polyline {
                points: vec![[-1., 0.], [0., 1.], [1., 0.]],
                closed: false,
            }],
            ..Default::default()
        });
        project.validate().unwrap();
        let encoded = serde_json::to_vec(&project).unwrap();
        let decoded: crate::Project = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(decoded.scene.entities[0].collider, project.scene.entities[0].collider);
        decoded.validate().unwrap();

        project.scene.entities[0].body.as_mut().unwrap().kind = crate::BodyKind::Dynamic;
        assert!(project.validate().unwrap_err().contains("olyline"));
        project.scene.entities[0].body.as_mut().unwrap().kind = crate::BodyKind::Static;
        project.settings.physics.version = crate::PhysicsVersion::V1;
        assert!(project.validate().unwrap_err().contains("explicit physics v2 collider"));
    }

    #[test]
    fn stroke_caps_joins_and_limit() {
        let make = |cap, join, end| {
            VectorPath::new(
                vec![MoveTo([0., 0.]), LineTo([2., 0.]), LineTo(end)],
                None,
                Some(PathStroke {
                    width: 1.,
                    cap,
                    join,
                }),
            )
            .unwrap()
        };
        let hit = |p: &VectorPath, x, y| p.geometry().unwrap().hit(glam::dvec2(x, y));
        use StrokeCap::*;
        use StrokeJoin::{Bevel, Miter};
        let flat = make(Butt, Bevel, [2., 2.]);
        let square = make(Square, Miter, [2., 2.]);
        let round = make(Round, StrokeJoin::Round, [2., 2.]);
        assert!(!hit(&flat, -0.2, 0.));
        assert!(hit(&round, -0.2, 0.) && !hit(&round, -0.45, 0.45));
        assert!(hit(&square, -0.45, 0.45) && hit(&square, 2.4, 2.4));
        assert!(!hit(&flat, 2.3, -0.3) && hit(&round, 2.3, -0.3));
        assert!(hit(&square, 2.45, -0.45) && !hit(&round, 2.45, -0.45));
        assert!(!hit(&make(Butt, Miter, [0., 0.01]), 5., -0.2));
        let closed = VectorPath::new(
            self::square(-1., 1.).to_vec(),
            None,
            Some(PathStroke {
                width: 0.4,
                cap: Butt,
                join: Miter,
            }),
        )
        .unwrap();
        assert!(hit(&closed, -1.15, -1.15) && !hit(&closed, 0., 0.));
    }

    #[test]
    fn vector_scene_round_trip_picks_transformed_holes_and_open_curves() {
        let mut p = artwork();
        p.scene.entities[0].transform.rotation = glam::Quat::from_rotation_z(0.47).to_array();
        p.scene.entities[0].transform.scale = [-1.25, 0.7, 1.];
        p.validate().unwrap();
        let game = crate::package::GamePackage::new(p);
        let bytes = game.to_json().unwrap();
        let restored = crate::package::GamePackage::from_json(&bytes).unwrap();
        assert_eq!(game.project, restored.project);
        assert_eq!(bytes, restored.to_json().unwrap());
        let scene = &restored.project.scene;
        let view = crate::camera::View::default();
        for (index, x, y, expected) in [
            (0, 0., 0., false),
            (0, 0.7, 0., true),
            (1, 0., 1., true),
            (1, 0., 0., false),
            (1, 1., -1.1, true),
        ] {
            let entity = &scene.entities[index];
            let world = entity
                .transform
                .matrix()
                .transform_point3(glam::vec3(x, y, 0.));
            let clip = view.matrix(1.).project_point3(world);
            assert_eq!(
                view.pick(scene, (clip.x + 1.) * 64., (1. - clip.y) * 64., 128., 128.),
                expected.then(|| entity.id.to_string())
            );
        }
    }

    #[test]
    fn scene_budgets_and_shared_preparation() {
        let mut p = artwork();
        let path = ring();
        assert!(std::ptr::eq(
            path.geometry().unwrap(),
            path.clone().geometry().unwrap()
        ));
        let mut e = p.scene.entities[0].clone();
        for _ in 2..MAX_SCENE_PATHS {
            e.id = uuid::Uuid::new_v4();
            p.scene.entities.push(e.clone());
        }
        validate_project(&p).unwrap();
        p.scene.entities.push(e);
        assert!(validate_project(&p).is_err());
    }

    #[test]
    fn scene_limits_are_independent_of_the_standalone_reference() {
        let arches = |count| {
            let mut commands = Vec::new();
            for _ in 0..count {
                commands.extend([
                    MoveTo([-1., 0.]),
                    QuadraticTo {
                        control: [0., 2.],
                        to: [1., 0.],
                    },
                    Close,
                ]);
            }
            VectorPath::new(commands, Some(FillRule::NonZero), None).unwrap()
        };
        let per = arches(1).geometry().unwrap().edges.len();
        let too_many = arches(512 / per + 1);
        assert!(geometry::Geometry::new(&too_many).unwrap().edges.len() > 512);
        assert!(too_many.geometry().unwrap_err().contains("512"));
        let path = arches(512 / per);
        let limit = MAX_SCENE_EDGES / path.geometry().unwrap().edges.len();
        assert!(limit < MAX_SCENE_PATHS);
        let mut project = artwork();
        let mut artwork = project.scene.entities.remove(0);
        artwork.visual.as_mut().unwrap().shape = crate::Shape::VectorPath {
            path,
            direct: false,
        };
        project.scene.entities = vec![artwork.clone(); limit];
        validate_project(&project).unwrap();
        project.scene.entities.push(artwork);
        assert!(
            validate_project(&project)
                .unwrap_err()
                .contains("edge budget")
        );
    }

    #[test]
    fn fill_rules_and_roundtrip() {
        let commands = [square(-2., 2.), square(-1., 1.)].concat();
        for (rule, center) in [(FillRule::NonZero, true), (FillRule::EvenOdd, false)] {
            let path = VectorPath::new(commands.clone(), Some(rule), None).unwrap();
            let loaded: VectorPath =
                serde_json::from_str(&serde_json::to_string(&path).unwrap()).unwrap();
            assert_eq!(loaded, path);
            let p = loaded.prepare(0.01).unwrap();
            assert_eq!(p.contains_fill([0., 0.]), center);
            assert!(p.contains_fill([1.5, 0.]));
            assert!(!p.contains_fill([3., 0.]));
            assert_eq!(p.contours().len(), 2);
        }
    }
    #[test]
    fn self_crossings_and_opposite_winding() {
        let mut commands = square(-2., 2.).to_vec();
        commands.extend([
            MoveTo([-1., -1.]),
            LineTo([-1., 1.]),
            LineTo([1., 1.]),
            LineTo([1., -1.]),
            Close,
        ]);
        let p = VectorPath::new(commands, Some(FillRule::NonZero), None)
            .unwrap()
            .prepare(0.01)
            .unwrap();
        assert!(!p.contains_fill([0., 0.]));
        let bow = vec![
            MoveTo([-2., -2.]),
            LineTo([2., 2.]),
            LineTo([-2., 2.]),
            LineTo([2., -2.]),
            Close,
        ];
        let p = VectorPath::new(bow, Some(FillRule::EvenOdd), None)
            .unwrap()
            .prepare(0.01)
            .unwrap();
        assert!(p.contains_fill([0., 1.]));
        assert!(p.contains_fill([0., -1.]));
        assert!(!p.contains_fill([1.9, 0.]));
    }
    #[test]
    fn bezier_refines_and_is_repeatable() {
        let commands = vec![
            MoveTo([0., 0.]),
            QuadraticTo {
                control: [1., 2.],
                to: [2., 0.],
            },
            CubicTo {
                control1: [3., -2.],
                control2: [-1., -2.],
                to: [0., 0.],
            },
            Close,
        ];
        let path = VectorPath::new(commands, Some(FillRule::NonZero), None).unwrap();
        let coarse = path.prepare(0.1).unwrap();
        let fine = path.prepare(0.001).unwrap();
        assert!(fine.edges().len() > coarse.edges().len());
        assert_eq!(fine.edges(), path.prepare(0.001).unwrap().edges());
        assert!(fine.contains_fill([1., 0.]));
        assert!(!fine.contains_fill([1., 2.]));
        assert!(fine.edges().windows(2).all(|w| w[0].to == w[1].from));
    }
    #[test]
    fn open_strokes_and_invalid_input() {
        let open = vec![MoveTo([0., 0.]), LineTo([1., 0.])];
        let stroke = PathStroke {
            width: 0.2,
            cap: StrokeCap::Round,
            join: StrokeJoin::Bevel,
        };
        assert!(VectorPath::new(open.clone(), Some(FillRule::EvenOdd), None).is_err());
        let p = VectorPath::new(open, None, Some(stroke))
            .unwrap()
            .prepare(0.01)
            .unwrap();
        assert!(!p.contours()[0].closed);
        assert_eq!(p.stroke(), Some(stroke));
        assert!(!p.contains_fill([0., 0.]));
        assert!(
            VectorPath::new(
                vec![MoveTo([f32::NAN, 0.]), Close],
                Some(FillRule::EvenOdd),
                None
            )
            .is_err()
        );
        assert!(VectorPath::new(vec![LineTo([1., 0.])], None, Some(stroke)).is_err());
        let json = serde_json::json!({"commands":vec![MoveTo([0.,0.]); MAX_PATH_COMMANDS+1],"fill":"even_odd"});
        assert!(serde_json::from_value::<VectorPath>(json).is_err());
    }
    #[test]
    fn loose_tolerance_preserves_closed_curves_and_tiny_strokes() {
        let loop_at = |size| CubicTo {
            control1: [size, 0.],
            control2: [0., size],
            to: [0., 0.],
        };
        for rule in [FillRule::EvenOdd, FillRule::NonZero] {
            let path =
                VectorPath::new(vec![MoveTo([0., 0.]), loop_at(1.), Close], Some(rule), None)
                    .unwrap();
            for tolerance in [1., COORD_LIMIT] {
                let p = path.prepare(tolerance).unwrap();
                assert!(p.contains_fill([0.2, 0.2]));
                assert!(!p.contains_fill([0.5, 0.5]));
            }
        }

        let stroke = PathStroke {
            width: 1.,
            cap: StrokeCap::Round,
            join: StrokeJoin::Round,
        };
        let path = VectorPath::new(
            vec![
                MoveTo([0., 0.]),
                loop_at(0.0002),
                Close,
                MoveTo([0., 0.]),
                QuadraticTo {
                    control: [0., 0.0002],
                    to: [0., 0.],
                },
                Close,
                // Both endpoints and the midpoint coincide on this retraced cubic.
                MoveTo([0., 0.]),
                CubicTo {
                    control1: [0., 0.0002],
                    control2: [0., -0.0002],
                    to: [0., 0.],
                },
                Close,
            ],
            None,
            Some(stroke),
        )
        .unwrap();
        let p = path.prepare(0.001).unwrap();
        assert_eq!(p.contours().len(), 3);
        for contour in p.contours() {
            let edges = &p.edges()[contour.edges.clone()];
            assert!(contour.closed && !edges.is_empty());
            assert_eq!(edges[0].from, edges.last().unwrap().to);
            assert!(edges.iter().all(|e| e.from != e.to));
            assert!(edges.windows(2).all(|w| w[0].to == w[1].from));
        }
    }

    #[test]
    fn close_cannot_flatten_curved_fill_into_retraced_chord() {
        // The two arcs have distinct endpoints but the same chord.
        let path = VectorPath::new(
            vec![
                MoveTo([-1., 0.]),
                QuadraticTo {
                    control: [0., 1.],
                    to: [1., 0.],
                },
                QuadraticTo {
                    control: [0., -1.],
                    to: [-1., 0.],
                },
                Close,
            ],
            Some(FillRule::EvenOdd),
            None,
        )
        .unwrap();
        let p = path.prepare(COORD_LIMIT).unwrap();
        assert!(p.contains_fill([0., 0.25]));
        assert!(p.contains_fill([0., -0.25]));
    }

    #[test]
    fn stored_edges_respect_flatness_far_from_origin() {
        for x in [-10000_f32, 9000., 9999.] {
            let path = VectorPath::new(
                vec![
                    MoveTo([x, x]),
                    QuadraticTo {
                        control: [x + 0.5, x + 1.],
                        to: [x + 1., x],
                    },
                    Close,
                ],
                Some(FillRule::NonZero),
                None,
            )
            .unwrap();
            let p = path.prepare(MIN_SIZE).unwrap();
            let x = f64::from(x);
            // The two samples would round to the same f32 point at this offset.
            assert!(p.contains_fill_f64([x + 0.5, x + 0.5 - 0.0002]));
            assert!(!p.contains_fill_f64([x + 0.5, x + 0.5 + 0.0002]));
            // Sample the exact parabola. Exclude the straight closing edge.
            let arc = &p.edges()[..p.edges().len() - 1];
            for i in 0..=1000 {
                let t = f64::from(i) / 1000.;
                let point = [x + t, x + 2. * t * (1. - t)];
                let error_sq = arc
                    .iter()
                    .map(|edge| distance_to_chord_sq(point, edge.from, edge.to))
                    .fold(f64::INFINITY, f64::min);
                assert!(
                    error_sq <= f64::from(MIN_SIZE).powi(2),
                    "x={x} t={t} error={}",
                    error_sq.sqrt()
                );
            }
        }
    }

    #[test]
    fn over_budget_preparation_fails() {
        let mut commands = vec![MoveTo([-10000., 0.])];
        for i in 0..100 {
            let sign = if i % 2 == 0 { 1. } else { -1. };
            commands.push(CubicTo {
                control1: [-10000. * sign, 10000.],
                control2: [10000. * sign, -10000.],
                to: [10000. * sign, 0.],
            });
        }
        commands.push(Close);
        let path = VectorPath::new(commands, Some(FillRule::EvenOdd), None).unwrap();
        assert!(path.prepare(MIN_SIZE).is_err());
    }
}
