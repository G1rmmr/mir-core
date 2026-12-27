//! A union of convex pieces, evaluated once per sample. Overlapping joins
//! must not blend a translucent stroke with itself.
use super::{PreparedPath, StrokeCap, StrokeJoin};
use glam::DVec2 as V;

#[derive(Debug)]
pub(crate) enum Piece {
    Disc(V, f64),
    Quad([V; 4]),
}

impl Piece {
    pub(crate) fn hit(&self, p: V) -> bool {
        match *self {
            Self::Disc(center, radius) => p.distance_squared(center) <= radius * radius,
            Self::Quad(q) => {
                let side = |i: usize| (q[(i + 1) % 4] - q[i]).perp_dot(p - q[i]);
                (0..4).all(|i| side(i) >= 0.) || (0..4).all(|i| side(i) <= 0.)
            }
        }
    }
}

pub(super) fn outline(path: &PreparedPath) -> Vec<Piece> {
    let Some(stroke) = path.stroke() else {
        return Vec::new();
    };
    let r = f64::from(stroke.width) / 2.;
    let mut pieces = Vec::with_capacity(2 * path.edges().len() + path.contours().len());
    for contour in path.contours() {
        let edges = &path.edges()[contour.edges.clone()];
        for (i, edge) in edges.iter().enumerate() {
            let mut a = V::from(edge.from);
            let mut b = V::from(edge.to);
            let dir = (b - a).normalize();
            let n = dir.perp() * r;
            if !contour.closed {
                for (end, p, extension) in
                    [(i == 0, &mut a, -dir), (i + 1 == edges.len(), &mut b, dir)]
                {
                    if end {
                        match stroke.cap {
                            StrokeCap::Butt => (),
                            StrokeCap::Square => *p += extension * r,
                            StrokeCap::Round => pieces.push(Piece::Disc(*p, r)),
                        }
                    }
                }
            }
            pieces.push(Piece::Quad([a - n, b - n, b + n, a + n]));
            if !contour.closed && i + 1 == edges.len() {
                continue;
            }
            let next = (V::from(edges[(i + 1) % edges.len()].to) - b).normalize();
            if stroke.join == StrokeJoin::Round {
                pieces.push(Piece::Disc(b, r));
                continue;
            }
            let cross = dir.perp_dot(next);
            if cross.abs() < 1e-12 {
                continue;
            }
            let outside = -cross.signum();
            let u = dir.perp() * outside;
            let v = next.perp() * outside;
            let bisector = (u + v) * 0.5;
            let tip = if stroke.join == StrokeJoin::Miter && bisector.length_squared() >= 1. / 16. {
                b + bisector * (r / bisector.length_squared())
            } else {
                b + v * r
            };
            pieces.push(Piece::Quad([b, b + u * r, tip, b + v * r]));
        }
    }
    pieces
}
