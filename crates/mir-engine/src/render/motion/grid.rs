//! Measure the viewport's half-subpixel transition before rendering the game.
//! Clip coordinates and the viewport multiply/add can have different ULPs.
//! Use only monotone observations with the same floating point exponents.
use super::{Renderer, solid_frame};
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct Grid {
    axes: [BTreeMap<(u32, u32, u32), (f64, f64)>; 2],
}

fn key(clip: f32, half: f32) -> (u32, u32, u32) {
    (
        clip.to_bits() >> 23,
        (clip * half).to_bits() >> 23,
        clip.mul_add(half, half).to_bits() >> 23,
    )
}

impl Grid {
    pub(super) fn measure(renderer: &Renderer, width: usize, height: usize) -> Self {
        let mut grid = Self::default();
        if width.min(height) < 96 {
            return grid;
        }
        let count = (width + height + 4) * 32;
        let mut vertices = Vec::with_capacity(6 * count);
        let mut probes = Vec::with_capacity(count);
        for (axis, (size, cross)) in [(width, height), (height, width)].into_iter().enumerate() {
            let half = size as f32 * 0.5;
            let regular = (0..size).map(|i| (i, 0.));
            // A vertical edge at the two central pixel centers misses the
            // exponent transition at |clip * half| = 0.5. Tilt the edge so
            // its midpoint still crosses the sample at the desired snap.
            // Keep these probes outside both ordinary calibration strips.
            let central = [(size / 2 - 1, -0.125), (size / 2, 0.125)]
                .into_iter()
                .filter(|_| size >= 132 && size % 2 == 0);
            for (i, shift) in regular.chain(central) {
                // Each probe covers one sample iff its trailing edge
                // snaps past the sample. Keep the two strips disjoint.
                let target = i as f64 + 0.5 + shift + 1. / 512.;
                // Center the fine sweep on the first viewport float that
                // rounds to the transition, including near the screen center.
                let midpoint = (target + f64::from((target as f32).next_down())) * 0.5;
                let center = ((midpoint - half as f64) / half as f64) as f32;
                for j in 0..32 {
                    let line = if shift != 0. {
                        j + 32
                    } else if (axis == 0 && (64..96).contains(&i)) || (axis == 1 && i < 32) {
                        // Move a block of horizontal probes down 64 rows so
                        // vertical probes can measure the top of the viewport.
                        j + 64
                    } else {
                        j
                    };
                    // Sweep neighboring clip floats and a wider interval
                    // for values near zero, where a clip ULP is tiny.
                    let clip = if j < 16 {
                        f32::from_bits(center.to_bits() + j as u32 - 8)
                    } else {
                        ((target - half as f64 + (j as f64 - 24.) * (half as f64 / 16777216.) / 4.)
                            / half as f64) as f32
                    };
                    let start = (i as f32 - half) / half;
                    let a = 2. * line as f32 / cross as f32 - 1.;
                    let b = 2. * (line + 1) as f32 / cross as f32 - 1.;
                    let end = if shift == 0. {
                        clip
                    } else {
                        // On a descending bottom edge the top-left fill rule
                        // includes an exact tie. Move the fixed endpoint back
                        // one subpixel so the same transition is measured.
                        let bias = if axis == 1 && shift < 0. {
                            1. / 256.
                        } else {
                            0.
                        };
                        (i as f32 + 0.5 - shift as f32 - bias - half) / half
                    };
                    for [x, y] in [
                        [start, a],
                        [clip, a],
                        [end, b],
                        [start, a],
                        [end, b],
                        [start, b],
                    ] {
                        vertices.push(if axis == 0 { [x, -y] } else { [y, -x] });
                    }
                    let delta = (clip as f64 * half as f64 + half as f64) - target;
                    probes.push((axis, i, line, key(clip, half), delta));
                }
            }
        }
        solid_frame::sample_grid(
            &renderer.device,
            &renderer.queue,
            width as u32,
            height as u32,
            &vertices,
            |pixels, stride| {
                for (axis, i, line, k, d) in probes {
                    let (x, y) = if axis == 0 { (i, line) } else { (line, i) };
                    let bounds = grid.axes[axis]
                        .entry(k)
                        .or_insert((f64::NEG_INFINITY, f64::INFINITY));
                    if pixels[y * stride + x * 4] == 0 {
                        bounds.0 = bounds.0.max(d);
                    } else {
                        bounds.1 = bounds.1.min(d);
                    }
                }
                true
            },
        );
        grid
    }

    pub(super) fn measured(&self, axis: usize) -> bool {
        !self.axes[axis].is_empty()
    }

    pub(super) fn resolve(&self, axis: usize, clip: f32, half: f32, low: i32) -> Option<i32> {
        let &(below, above) = self.axes[axis].get(&key(clip, half))?;
        if below >= above || !below.is_finite() || !above.is_finite() {
            return None;
        }
        let delta = clip as f64 * half as f64 + half as f64 - (low as f64 + 0.5) / 256.;
        if delta <= below {
            Some(low)
        } else if delta >= above {
            Some(low + 1)
        } else {
            None
        }
    }
}
