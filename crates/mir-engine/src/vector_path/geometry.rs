//! Pack both alternatives in the same local coordinate system. Keep every
//! subtraction in f64 until after removing the path's translation.
use super::{FillRule, PathCommand as Cmd, PreparedPath, VectorPath};
use glam::DVec2;

type Cubic = [DVec2; 4];
pub type Curve = [[f32; 2]; 4];
pub type Edge = [[f32; 2]; 2];

#[derive(Debug)]
pub struct Geometry {
    pub(crate) stroke: Vec<super::stroke::Piece>,
    pub(crate) linear: PreparedPath,
    pub curves: Vec<Curve>,
    pub edges: Vec<Edge>,
    pub parity: bool,
    pub center: DVec2,
    pub extent: f64,
}

fn split([a, b, c, d]: Cubic, t: f64) -> (Cubic, Cubic) {
    let ab = a.lerp(b, t);
    let bc = b.lerp(c, t);
    let cd = c.lerp(d, t);
    let abc = ab.lerp(bc, t);
    let bcd = bc.lerp(cd, t);
    let p = abc.lerp(bcd, t);
    ([a, ab, abc, p], [p, bcd, cd, d])
}

// y'(t)/3 = a*t² + b*t + c. The second root uses the product of
// roots to avoid cancellation. Each piece then has at most one crossing.
fn monotone(mut curve: Cubic, mut emit: impl FnMut(Cubic)) {
    let [p, q, r, s] = curve.map(|v| v.y);
    let c = q - p;
    let b = 2. * (r - q - c);
    let a = (s - r) - (r - q) - b * 0.5;
    let disc = b * b - 4. * a * c;
    let mut roots = [0.; 2];
    if a == 0. {
        if b != 0. {
            roots[0] = -c / b;
        }
    } else if disc > 0. {
        let k = -0.5 * (b + disc.sqrt().copysign(b));
        roots = [k / a, c / k];
        roots.sort_unstable_by(f64::total_cmp);
    }
    let mut last = 0.;
    for t in roots {
        if t > last && t < 1. {
            let (first, rest) = split(curve, (t - last) / (1. - last));
            emit(first);
            curve = rest;
            last = t;
        }
    }
    emit(curve);
}

impl Geometry {
    pub fn new(path: &VectorPath) -> Result<Self, &'static str> {
        if path.stroke().is_some() {
            return Err("the GPU comparison only supports filled paths without strokes");
        }
        Self::build(path, super::MAX_PATH_EDGES)
    }

    pub(super) fn build(path: &VectorPath, edge_limit: usize) -> Result<Self, &'static str> {
        let mut curves = Vec::with_capacity(path.commands().len());
        let mut start = DVec2::ZERO;
        let mut p = start;
        let point = |v| glam::Vec2::from_array(v).as_dvec2();
        for &cmd in path.commands() {
            let curve = match cmd {
                Cmd::MoveTo(v) => {
                    start = point(v);
                    p = start;
                    continue;
                }
                Cmd::LineTo(_) | Cmd::Close => {
                    let end = if let Cmd::LineTo(v) = cmd {
                        point(v)
                    } else {
                        start
                    };
                    if end == p {
                        continue;
                    }
                    [p, p, end, end]
                }
                Cmd::QuadraticTo { control, to } => {
                    let q = point(control);
                    let end = point(to);
                    [p, p.lerp(q, 2. / 3.), end.lerp(q, 2. / 3.), end]
                }
                Cmd::CubicTo {
                    control1,
                    control2,
                    to,
                } => [p, point(control1), point(control2), point(to)],
            };
            p = curve[3];
            curves.push(curve);
        }
        let (lo, hi) = curves
            .iter()
            .flatten()
            .fold((DVec2::MAX, DVec2::MIN), |(lo, hi), &v| {
                (lo.min(v), hi.max(v))
            });
        let center = (lo + hi) * 0.5;
        // Leave an exterior border on all sides of the distance tile.
        let span = (hi - lo).max_element();
        // Square caps reach sqrt(2) radii. A miter extends up to four radii.
        let width = path.stroke().map_or(0., |s| f64::from(s.width));
        let extent = (span + 4. * width) * 0.55;
        let local = |v: DVec2| ((v - center) / extent).as_vec2().to_array();
        let mut pieces = Vec::with_capacity(curves.len());
        for curve in curves {
            monotone(curve, |part| pieces.push(part.map(local)));
        }
        let mut tolerance = span * 0.55 / 1024.;
        if width > 0. {
            tolerance = tolerance.min(width / 16.);
        }
        let linear = path.prepare(tolerance.max(0.0001) as f32)?;
        if linear.edges().len() > edge_limit {
            return Err("Scene vector path exceeds 512 prepared edges");
        }
        let stroke = super::stroke::outline(&linear);
        if path.fill().is_none() {
            pieces.clear();
        }
        let edges = linear
            .edges()
            .iter()
            .map(|e| [e.from, e.to].map(|p| local(DVec2::from_array(p))))
            .collect();
        Ok(Self {
            stroke,
            linear,
            curves: pieces,
            edges,
            parity: path.fill() == Some(FillRule::EvenOdd),
            center,
            extent,
        })
    }

    pub(crate) fn hit(&self, point: DVec2) -> bool {
        self.linear.contains_fill_f64(point.to_array()) || self.stroke.iter().any(|s| s.hit(point))
    }

    pub(crate) fn corners(&self) -> [glam::Vec2; 4] {
        [(-1., -1.), (1., -1.), (1., 1.), (-1., 1.)]
            .map(|(x, y)| (self.center + DVec2::new(x, y) * self.extent).as_vec2())
    }

    pub fn contains(&self, reference: &PreparedPath, p: DVec2) -> bool {
        reference.contains_fill_f64((self.center + p * self.extent).to_array())
    }
}
