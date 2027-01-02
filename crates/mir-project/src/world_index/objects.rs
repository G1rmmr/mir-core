use super::{MAX_REGIONS, RegionCoord};
use mir_engine::{ColliderShape, MAX_ENTITIES, Scene, Shape, vector_path::PathCommand};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Upper bound on all object-to-region references in a world index.
pub const MAX_OBJECT_REGION_REFS: usize = 65_536;

/// Spatial references for one authored entity. Only `owner` stores the entity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObjectCoverage {
    pub id: Uuid,
    /// The region containing the entity's world-space origin.
    pub owner: RegionCoord,
    /// Sorted, unique regions covering the origin, geometry, and colliders.
    pub regions: Vec<RegionCoord>,
}

/// Compute authored coverage in scene order on the shared unit grid. Regions
/// use inclusive lower and exclusive upper bounds. The visual pivot affects
/// coverage, but ownership stays with the entity origin. Reference bounds
/// conservatively cover rendered geometry and authored colliders. They are
/// independent of the current camera, simulation state, and draw layer grids.
pub fn scene_coverage(scene: &Scene) -> Result<Vec<ObjectCoverage>, String> {
    if scene.entities.len() > MAX_ENTITIES {
        return Err("Scene exceeds the entity limit".into());
    }
    let mut parents = BTreeMap::new();
    for entity in &scene.entities {
        if entity.id.is_nil() || parents.insert(entity.id, entity.parent).is_some() {
            return Err("Duplicate or nil entity ID".into());
        }
    }
    // Match the hierarchy depth bound in scene validation. Reject malformed
    // input before world_matrices can fall back to identity or skip a parent.
    for &id in parents.keys() {
        let mut cursor = Some(id);
        for _ in 0..128 {
            let Some(current) = cursor else { break };
            cursor = *parents.get(&current).ok_or("Missing entity parent")?;
        }
        if cursor.is_some() {
            return Err("Entity hierarchy is cyclic or too deep".into());
        }
    }

    let matrices = scene.world_matrices();
    let mut remaining = MAX_OBJECT_REGION_REFS;
    let mut coverage = Vec::with_capacity(scene.entities.len());
    for entity in &scene.entities {
        let world = matrices[&entity.id];
        if !world.is_finite() {
            return Err(format!("Non-finite transform for entity {}", entity.id));
        }
        let origin = [world.w_axis.x, world.w_axis.y].map(f64::from);
        let owner = region_at(origin)?;
        let mut regions = BTreeSet::from([owner]);
        if let Some(visual) = &entity.visual {
            let center = world.transform_point3(visual.pivot_offset());
            let x = world.x_axis * visual.size[0];
            let y = world.y_axis * visual.size[1];
            let z = world.z_axis * visual.size[2];
            let transform = VisualTransform {
                center: [center.x, center.y].map(f64::from),
                x: [x.x, x.y].map(f64::from),
                y: [y.x, y.y].map(f64::from),
                z: [z.x, z.y].map(f64::from),
            };
            visual_bounds(&visual.shape, transform)?.add_regions(&mut regions, remaining)?;
            if entity.body.is_some() && entity.collider.is_none() {
                // The implicit box remains centered at the entity origin. Its
                // circumscribed radius covers both axis-aligned and rotated bodies.
                let a = (f64::from(x.truncate().length()) * 0.5).max(0.0001);
                let b = (f64::from(y.truncate().length()) * 0.5).max(0.0001);
                let radius = a.hypot(b);
                Bounds::point(origin)
                    .expanded([radius; 2])
                    .add_regions(&mut regions, remaining)?;
            }
        }
        if let Some(collider) = &entity.collider {
            let mut shapes = collider.shapes.iter();
            let mut result = Ok(());
            collider.outlines(world, |points| {
                if result.is_err() {
                    return;
                }
                result = (|| {
                    let shape = shapes.next().ok_or("Missing collider shape")?;
                    // Circle and capsule outlines approximate round parts with
                    // 15-degree chords. Include the sagitta outside each chord.
                    let padding = match shape {
                        ColliderShape::Circle { radius, .. }
                        | ColliderShape::Capsule { radius, .. } => {
                            f64::from(*radius) * (1. - (std::f64::consts::PI / 24.).cos())
                        }
                        _ => 0.,
                    };
                    Bounds::from_points(points.iter().map(|p| [p.x, p.y].map(f64::from)))?
                        .expanded([padding; 2])
                        .add_regions(&mut regions, remaining)
                })();
            });
            result?;
            if shapes.next().is_some() {
                return Err("Invalid collider outline".into());
            }
        }
        remaining = remaining
            .checked_sub(regions.len())
            .ok_or("Too many object region references")?;
        coverage.push(ObjectCoverage {
            id: entity.id,
            owner,
            regions: regions.into_iter().collect(),
        });
    }
    Ok(coverage)
}

fn region_at(world: [f64; 2]) -> Result<RegionCoord, String> {
    let cell = world.map(f64::floor);
    if !cell
        .iter()
        .all(|n| (f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(n))
    {
        return Err("Object is outside the signed world coordinates".into());
    }
    Ok(RegionCoord::of_cell(cell.map(|n| n as i32)).0)
}

#[derive(Clone, Copy)]
struct Bounds {
    low: [f64; 2],
    high: [f64; 2],
}

impl Bounds {
    fn point(point: [f64; 2]) -> Self {
        Self {
            low: point,
            high: point,
        }
    }

    fn from_points(points: impl IntoIterator<Item = [f64; 2]>) -> Result<Self, String> {
        let mut points = points.into_iter().map(|point| {
            if point.iter().all(|n| n.is_finite()) {
                Ok(point)
            } else {
                Err("Non-finite object geometry")
            }
        });
        let mut bounds = Self::point(points.next().ok_or("Missing object geometry")??);
        for point in points {
            let point = point?;
            for (axis, coordinate) in point.into_iter().enumerate() {
                bounds.low[axis] = bounds.low[axis].min(coordinate);
                bounds.high[axis] = bounds.high[axis].max(coordinate);
            }
        }
        Ok(bounds)
    }

    fn expanded(mut self, padding: [f64; 2]) -> Self {
        for (axis, amount) in padding.into_iter().enumerate() {
            self.low[axis] -= amount;
            self.high[axis] += amount;
        }
        self
    }

    fn add_regions(self, out: &mut BTreeSet<RegionCoord>, remaining: usize) -> Result<(), String> {
        let [min_x, min_y] = region_at(self.low)?.indices();
        let [max_x, max_y] = region_at(self.high)?.indices();
        let width = i64::from(max_x) - i64::from(min_x) + 1;
        let height = i64::from(max_y) - i64::from(min_y) + 1;
        let limit = MAX_REGIONS.min(remaining);
        if width * height > limit as i64 {
            return Err("Object covers too many regions".into());
        }
        for x in min_x..=max_x {
            for y in min_y..=max_y {
                out.insert(RegionCoord([x, y]));
                if out.len() > limit {
                    return Err("Too many object region references".into());
                }
            }
        }
        Ok(())
    }
}

struct VisualTransform {
    center: [f64; 2],
    x: [f64; 2],
    y: [f64; 2],
    z: [f64; 2],
}

impl VisualTransform {
    fn point(&self, [x, y, z]: [f64; 3]) -> [f64; 2] {
        [0, 1]
            .map(|axis| self.center[axis] + self.x[axis] * x + self.y[axis] * y + self.z[axis] * z)
    }

    fn span(&self, points: impl IntoIterator<Item = [f32; 2]>) -> Result<Bounds, String> {
        Bounds::from_points(
            points
                .into_iter()
                .map(|[x, y]| self.point([x.into(), y.into(), 0.])),
        )
    }

    fn radius(&self, r: f64) -> [f64; 2] {
        [0, 1].map(|axis| self.x[axis].hypot(self.y[axis]) * r)
    }
}

fn visual_bounds(shape: &Shape, transform: VisualTransform) -> Result<Bounds, String> {
    const QUAD: [[f32; 2]; 4] = [[-0.5, -0.5], [0.5, -0.5], [0.5, 0.5], [-0.5, 0.5]];
    match shape {
        Shape::Sprite => transform.span(QUAD),
        Shape::Cube => Bounds::from_points(
            QUAD.into_iter()
                .flat_map(|[x, y]| [-0.5, 0.5].map(|z| transform.point([x.into(), y.into(), z]))),
        ),
        Shape::Circle { radius } => {
            Ok(Bounds::point(transform.center).expanded(transform.radius(f64::from(*radius))))
        }
        Shape::Line { from, to, width } => Ok(transform
            .span([*from, *to])?
            .expanded(transform.radius(f64::from(*width) * 0.5))),
        Shape::Polyline { points, width } => Ok(transform
            .span(points.iter().copied())?
            .expanded(transform.radius(f64::from(*width) * 2.))),
        Shape::Polygon { points } => transform.span(points.iter().copied()),
        Shape::VectorPath { path, .. } => {
            // An affine transform preserves the Bézier convex hull. Include
            // control points, so curved segments can reach beyond their ends.
            let points = path
                .commands()
                .iter()
                .flat_map(|cmd| match *cmd {
                    PathCommand::MoveTo(p) | PathCommand::LineTo(p) => [Some(p), None, None],
                    PathCommand::QuadraticTo { control, to } => [Some(control), Some(to), None],
                    PathCommand::CubicTo {
                        control1,
                        control2,
                        to,
                    } => [Some(control1), Some(control2), Some(to)],
                    PathCommand::Close => [None; 3],
                })
                .flatten();
            // The renderer limits a miter to four stroke radii. This also
            // bounds square and round caps under nonuniform scale and shear.
            let padding = path
                .stroke()
                .map_or(0., |stroke| f64::from(stroke.width) * 2.);
            Ok(transform.span(points)?.expanded(transform.radius(padding)))
        }
    }
}

#[cfg(test)]
mod tests;
