//! Rasterize the interior of a convex quad on Metal's sample grid.
use super::{Mat4, Quad};
use std::ops::Range;

const SUBPIXELS: i64 = 256;
const CENTER: i64 = SUBPIXELS / 2;

type Point = [i32; 2];

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Coverage {
    vertices: [Point; 4],
    bounds: [usize; 4],
}

impl Coverage {
    pub(super) fn bounds(&self) -> [usize; 4] {
        self.bounds
    }

    pub(super) fn row(&self, y: usize) -> Range<usize> {
        let [left, top, right, bottom] = self.bounds;
        if !(top..bottom).contains(&y) {
            return 0..0;
        }
        let mut first = left as i64;
        let mut last = right as i64 - 1;
        let sample_y = y as i64 * SUBPIXELS + CENTER;
        for i in 0..4 {
            let [ax, ay] = self.vertices[i].map(i64::from);
            let [bx, by] = self.vertices[(i + 1) % 4].map(i64::from);
            let dx = bx - ax;
            let dy = by - ay;
            // The interior is left of this directed edge in the integer
            // coordinate system. Only top and left edges own samples on it.
            let bias = i64::from(!(dy < 0 || (dy == 0 && dx > 0)));
            let constant = dx * (sample_y - ay) - dy * (CENTER - ax) - bias;
            if dy > 0 {
                last = last.min(constant.div_euclid(dy * SUBPIXELS));
            } else if dy < 0 {
                first = first.max(-constant.div_euclid(-dy * SUBPIXELS));
            } else if constant < 0 {
                return 0..0;
            }
        }
        if first > last {
            0..0
        } else {
            first as usize..last as usize + 1
        }
    }
}

pub(super) fn project(quad: &Quad, m: Mat4, width: usize, height: usize) -> Option<Coverage> {
    // A clipped primitive can gain vertices before rasterization. Leave
    // that case to Metal, and accept only a single plane in a bounded target.
    if !m.is_finite()
        || !(2..=2048).contains(&width)
        || !(2..=2048).contains(&height)
        || m.x_axis != glam::Vec4::X * m.x_axis.x
        || m.y_axis != glam::Vec4::Y * m.y_axis.y
        || m.z_axis != glam::Vec4::Z * m.z_axis.z
        || m.x_axis.x <= 0.
        || m.y_axis.y <= 0.
        || m.w_axis.w != 1.
        || !quad.corners[0][2].is_finite()
    {
        return None;
    }

    let mut vertices = [[0; 2]; 4];
    let mut uncertain = [(0, 0, 0); 2];
    let mut count = 0;
    let z = quad.corners[0][2];
    for (index, [x, y, depth]) in quad.corners.into_iter().enumerate() {
        if depth != z {
            return None;
        }
        for (axis, [lower, upper]) in [
            snap(x, m.x_axis.x, m.w_axis.x, width)?,
            snap(y, -m.y_axis.y, -m.w_axis.y, height)?,
        ]
        .into_iter()
        .enumerate()
        {
            vertices[index][axis] = lower;
            if lower != upper {
                *uncertain.get_mut(count)? = (index, axis, upper);
                count += 1;
            }
        }
    }

    // Verify the same ordered convex outline before and after quantization.
    // The shared diagonal of the two GPU triangles then has no effect on
    // coverage. Normalize winding so each edge test has the same sign.
    let world_turn = |i: usize| {
        let [ax, ay, _] = quad.corners[i].map(f64::from);
        let [bx, by, _] = quad.corners[(i + 1) % 4].map(f64::from);
        let [cx, cy, _] = quad.corners[(i + 2) % 4].map(f64::from);
        (bx - ax) * (cy - ay) - (by - ay) * (cx - ax)
    };
    let flipped = world_turn(0) > 0.;
    if (0..4).any(|i| {
        let turn = world_turn(i);
        turn == 0. || (turn > 0.) != flipped
    }) {
        return None;
    }
    let baseline = coverage(vertices, flipped)?;
    for mask in 1..(1 << count) {
        let mut alternate = vertices;
        for (bit, &(index, axis, upper)) in uncertain[..count].iter().enumerate() {
            if mask & (1 << bit) != 0 {
                alternate[index][axis] = upper;
            }
        }
        let other = coverage(alternate, flipped)?;
        let top = baseline.bounds[1].min(other.bounds[1]);
        let bottom = baseline.bounds[3].max(other.bounds[3]);
        if bottom - top > 128 || (top..bottom).any(|y| baseline.row(y) != other.row(y)) {
            return None;
        }
    }
    Some(baseline)
}

fn coverage(mut vertices: [Point; 4], flipped: bool) -> Option<Coverage> {
    if flipped {
        vertices.swap(1, 3);
    }
    if (0..4).any(|i| turn(vertices[i], vertices[(i + 1) % 4], vertices[(i + 2) % 4]) <= 0) {
        return None;
    }
    let bounds = |axis: usize| {
        let coordinates = vertices.map(|vertex| i64::from(vertex[axis]));
        let mut first = coordinates[0];
        let mut last = first;
        for coordinate in coordinates[1..].iter().copied() {
            first = first.min(coordinate);
            last = last.max(coordinate);
        }
        let first = -((CENTER - first).div_euclid(SUBPIXELS));
        let end = (last - CENTER).div_euclid(SUBPIXELS) + 1;
        (first as usize, end as usize)
    };
    let (left, right) = bounds(0);
    let (top, bottom) = bounds(1);
    Some(Coverage {
        vertices,
        bounds: [left, top, right, bottom],
    })
}

fn turn(a: Point, b: Point, c: Point) -> i64 {
    let [ax, ay] = a.map(i64::from);
    let [bx, by] = b.map(i64::from);
    let [cx, cy] = c.map(i64::from);
    (bx - ax) * (cy - ay) - (by - ay) * (cx - ax)
}

fn snap(value: f32, scale: f32, offset: f32, extent: usize) -> Option<[i32; 2]> {
    let half = extent as f32 * 0.5;
    let exact_clip = f64::from(value) * f64::from(scale) + f64::from(offset);
    let pixel = (exact_clip + 1.) * f64::from(half);
    if !pixel.is_finite() || !(1.0..extent as f64 - 1.).contains(&pixel) {
        return None;
    }
    let mut lower = pixel as f32;
    let mut upper = lower;
    for clip in [value.mul_add(scale, offset), value * scale + offset] {
        for sample in [
            (clip + 1.) * half,
            clip * half + half,
            clip.mul_add(half, half),
        ] {
            lower = lower.min(sample);
            upper = upper.max(sample);
        }
    }
    // Expand the floating-point interval before quantizing so exact ties
    // include either direction. Narrow intervals need at most two positions.
    let lower = (f64::from(lower.next_down()) * SUBPIXELS as f64).round();
    let upper = (f64::from(upper.next_up()) * SUBPIXELS as f64).round();
    (upper - lower <= 1.).then_some([lower as i32, upper as i32])
}
