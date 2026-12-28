//! Physics v2 queries. Use the prepared parts but place them at the current ECS
//! pose. Between ticks Rapier can still contain a previous transform or a
//! disabled spawn slot, and a script batch must see a single immutable view.
use super::{Kind, PhysicsV2, Runtime, coordinates, place};
use crate::gameplay::valid_vector;
use crate::runtime::gameplay::WorldRead;
use glam::DVec2;
use rapier2d::parry::bounding_volume::{Aabb, BoundingVolume};
use rapier2d::parry::query::{self, Ray, ShapeCastOptions};
use rapier2d::parry::shape::{Ball, Cuboid, Shape, SharedShape};
use rapier2d::prelude::{Collider, Pose, Vector};
use uuid::Uuid;

#[cfg(test)]
mod tests;

/// Geometry translated by a physics v2 shape query. Dimensions are in world
/// units, between 0.0001 and 100,000 inclusive.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum QueryShape {
    /// A disc centered at the query position.
    Circle {
        /// Positive radius.
        radius: f32,
    },
    /// A rectangle centered at the query position.
    Box {
        /// Half width and half height before rotation.
        half_extents: [f32; 2],
        /// Fixed counterclockwise rotation in degrees.
        angle: f32,
    },
}

/// First hit along a finite segment, or an overlap at the start.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct QueryHit {
    /// Target entity. Tiles have no entity and use the nil UUID.
    pub entity: Uuid,
    /// World-space point on the target, or the ray origin for a ray starting inside.
    pub point: [f32; 2],
    /// Outward world-space target normal, zero for rays starting inside.
    pub normal: [f32; 2],
    /// Fraction of the translation completed at impact, in 0..=1.
    pub fraction: f32,
}

// Slot, world matrix and axis-aligned fallback half extents. Bodyless goals,
// triggers and sprites can meet exact physics shapes too.
type Endpoint = (Option<usize>, glam::Mat4, [f32; 2]);

enum ShapeRef<'a> {
    Shared(&'a SharedShape),
    Box(Cuboid),
}

impl ShapeRef<'_> {
    fn shape(&self) -> &dyn Shape {
        match self {
            Self::Shared(shape) => shape.as_ref(),
            Self::Box(shape) => shape,
        }
    }

    fn snapshot(&self) -> Geometry {
        match self {
            Self::Shared(shape) => Geometry::Part((*shape).clone()),
            Self::Box(shape) => Geometry::Box(*shape),
        }
    }
}

impl PhysicsV2 {
    /// Visit prepared parts without constructing a compound. Select the mirror
    /// from the ECS matrix even if the next Rapier sync has not run yet.
    fn visit_parts(
        &self,
        slot: usize,
        matrix: glam::Mat4,
        mut visit: impl FnMut(Pose, ShapeRef<'_>, bool) -> bool,
    ) -> bool {
        let Some(row) = self.row(slot).filter(|r| r.active) else {
            return false;
        };
        let reversed = row
            .initial_mirror
            .is_some_and(|m| m != crate::collider::mirrored(matrix));
        let (center, mut angle) = coordinates(matrix);
        if matches!(row.kind, Kind::Character(_)) && row.initial_mirror.is_none() {
            // The legacy visual-only controller keeps an axis-aligned box.
            angle = 0.;
        }
        let world = self.world();
        for part in &self.parts[row.parts()] {
            let collider = &world.colliders[part.collider];
            // Use the ECS pose and scale, including changes not yet sent to Rapier.
            // An inline box also keeps script snapshots from sharing the live Arc.
            let shape = if row.implicit_size.is_some() {
                let current = collider.shape().as_cuboid().unwrap().half_extents;
                ShapeRef::Box(Cuboid::new(row.implicit_half(matrix, current).unwrap()))
            } else {
                ShapeRef::Shared(match &part.orientations {
                    Some(pair) => &pair[usize::from(reversed)],
                    None => collider.shared_shape(),
                })
            };
            let (offset, local) = part.local_pose(reversed);
            let (center, angle) = place(center, angle, offset, local);
            if visit(Pose::new(center, angle), shape, collider.is_sensor()) {
                return true;
            }
        }
        false
    }

    fn visit_endpoint(
        &self,
        (slot, matrix, half): Endpoint,
        mut visit: impl FnMut(Pose, &dyn Shape) -> bool,
    ) -> bool {
        if let Some(slot) = slot.filter(|&s| self.row(s).is_some()) {
            return self.visit_parts(slot, matrix, |at, shape, _| visit(at, shape.shape()));
        }
        let at = Pose::new(Vector::new(matrix.w_axis.x, matrix.w_axis.y), 0.);
        visit(at, &Cuboid::new(Vector::from_array(half)))
    }

    pub(in crate::runtime) fn query_bounds(&self, endpoint: Endpoint) -> Option<Aabb> {
        let mut bounds: Option<Aabb> = None;
        self.visit_endpoint(endpoint, |at, shape| {
            let next = shape.compute_aabb(&at);
            bounds = Some(bounds.map_or(next, |prev| prev.merged(&next)));
            false
        });
        bounds
    }

    pub(in crate::runtime) fn intersects_shapes(&self, a: Endpoint, b: Endpoint) -> bool {
        self.visit_endpoint(a, |at, left| {
            let bounds = left.compute_aabb(&at);
            self.visit_endpoint(b, |other, right| {
                bounds.intersects(&right.compute_aabb(&other))
                    && intersects(&at, left, &other, right)
            })
        })
    }

    pub(in crate::runtime) fn intersects_sensor(
        &self,
        at: &Pose,
        sensor: &Collider,
        target: Endpoint,
    ) -> bool {
        let bounds = sensor.shape().compute_aabb(at);
        self.visit_endpoint(target, |other, shape| {
            bounds.intersects(&shape.compute_aabb(&other))
                && intersects(at, sensor.shape(), &other, shape)
        })
    }

    /// A transient enter/exit between samples. In the sensor's final frame the
    /// other object's start is its final pose minus the relative translation.
    /// An overlap of *any* part at either endpoint belongs to the normal event
    /// path, even if a different part also crosses along the way.
    pub(in crate::runtime) fn swept_sensor(
        &self,
        sensor: Endpoint,
        volume: Option<&Collider>,
        other: Endpoint,
        relative: [f32; 2],
    ) -> bool {
        let delta = Vector::from_array(relative);
        if !delta.is_finite() || delta == Vector::ZERO {
            return false;
        }
        let mut crossed = false;
        let mut check = |at: Pose, area: &dyn Shape| {
            let bounds = area.compute_aabb(&at);
            self.visit_endpoint(other, |end, shape| {
                let mut start = end;
                start.translation -= delta;
                let swept = shape.compute_aabb(&start).merged(&shape.compute_aabb(&end));
                if !bounds.intersects(&swept) {
                    return false;
                }
                if intersects(&at, area, &start, shape) || intersects(&at, area, &end, shape) {
                    return true;
                }
                if !crossed {
                    let probe = (!is_point(shape)).then_some(shape);
                    crossed = cast(&at, area, &start, end.translation, probe).is_some_and(
                        |(t, _, normal)| {
                            // Tangential motion alone does not enter a trigger.
                            t > 0. && t < 1. && normal.dot(delta) < 0.
                        },
                    );
                }
                false
            })
        };
        let occupied = match volume {
            Some(volume) => check(*volume.position(), volume.shape()),
            None => self.visit_endpoint(sensor, check),
        };
        crossed && !occupied
    }
}

fn is_point(shape: &dyn Shape) -> bool {
    shape
        .as_cuboid()
        .is_some_and(|c| c.half_extents == Vector::ZERO)
}

fn intersects(a: &Pose, left: &dyn Shape, b: &Pose, right: &dyn Shape) -> bool {
    // A tagged node without a visual has a position but no extent. Do not
    // feed a degenerate support map to GJK or inflate it into a solid box.
    if is_point(left) {
        return right.contains_point(b, a.translation);
    }
    if is_point(right) {
        return left.contains_point(a, b.translation);
    }
    query::intersection_test(a, left, b, right).is_ok_and(|hit| hit.intersecting)
}

fn wide(v: Vector) -> DVec2 {
    DVec2::from_array(v.to_array().map(f64::from))
}

fn narrow(v: DVec2) -> Vector {
    Vector::from_array(v.to_array().map(|x| x as f32))
}

/// A ray or translated disc against a disc, after initial overlap handling.
/// Subtracting the squared distance and squared projection in f32 can erase
/// the entire radius on a long cast. Use the perpendicular offset instead,
/// and keep the unrounded time through the computation of the normal.
fn cast_disc(
    center: Vector,
    radius: f32,
    from: Vector,
    to: Vector,
    probe_radius: f32,
) -> Option<(f64, Vector, Vector)> {
    let offset = wide(from) - wide(center);
    let delta = wide(to) - wide(from);
    let r = f64::from(radius) + f64::from(probe_radius);
    let length2 = delta.length_squared();
    let side = delta.perp_dot(offset);
    let discriminant = r * r * length2 - side * side;
    if discriminant < 0. || length2 == 0. {
        return None;
    }
    let t = (-offset.dot(delta) - discriminant.sqrt()) / length2;
    if !(0. ..=1.).contains(&t) {
        return None;
    }
    let normal = (offset + delta * t).normalize_or_zero();
    Some((
        t,
        narrow(wide(center) + normal * f64::from(radius)),
        narrow(normal),
    ))
}

/// In 2D a cross product distinguishes shallow crossings from parallel
/// segments even when a squared cosine would round to one.
fn cast_segment(
    pose: &Pose,
    a: Vector,
    b: Vector,
    from: Vector,
    to: Vector,
) -> Option<(f64, Vector, Vector)> {
    let origin = wide(from) - wide(pose.translation);
    let delta = wide(to) - wide(from);
    let a = wide(pose.rotation * a);
    let edge = wide(pose.rotation * b) - a;
    let offset = a - origin;
    let denom = delta.perp_dot(edge);
    let t = if denom == 0. {
        let d2 = delta.length_squared();
        if d2 == 0. || offset.perp_dot(delta) != 0. {
            return None;
        }
        let u = offset.dot(delta) / d2;
        let v = (offset + edge).dot(delta) / d2;
        if u.max(v) < 0. {
            return None;
        }
        u.min(v).max(0.)
    } else {
        let along = offset.perp_dot(delta) / denom;
        if !(0. ..=1.).contains(&along) {
            return None;
        }
        offset.perp_dot(edge) / denom
    };
    if !(0. ..=1.).contains(&t) {
        return None;
    }
    let mut normal = edge.perp().normalize_or_zero();
    if normal.dot(delta) > 0. {
        normal = -normal;
    }
    Some((t, narrow(wide(from) + delta * t), narrow(normal)))
}

// Shared by host and script queries and by sensors crossing between ticks.
// Starting overlaps are handled by each caller before reaching this path.
fn cast(
    at: &Pose,
    target: &dyn Shape,
    start: &Pose,
    to: Vector,
    probe: Option<&dyn Shape>,
) -> Option<(f64, Vector, Vector)> {
    let from = start.translation;
    if from == to {
        return None;
    }
    if let Some(ball) = target.as_ball() {
        let radius = match probe {
            None => Some(0.),
            Some(shape) => shape.as_ball().map(|b| b.radius),
        };
        if let Some(radius) = radius {
            return cast_disc(at.translation, ball.radius, from, to, radius);
        }
    }
    let delta = to - from;
    let Some(probe) = probe else {
        if let Some(segment) = target.as_segment() {
            return cast_segment(at, segment.a, segment.b, from, to);
        }
        let span = delta.abs().max_element();
        let ray = Ray::new(from, delta / span);
        let hit = target.cast_ray_and_get_normal(at, &ray, span, true)?;
        return Some((
            f64::from(hit.time_of_impact) / f64::from(span),
            ray.point_at(hit.time_of_impact),
            hit.normal,
        ));
    };
    // The first witness stays in the stationary target's local coordinates.
    let hit = query::cast_shapes(
        at,
        Vector::ZERO,
        target,
        start,
        delta,
        probe,
        ShapeCastOptions::with_max_time_of_impact(1.),
    )
    .ok()??;
    Some((
        f64::from(hit.time_of_impact),
        *at * hit.witness1,
        at.rotation * hit.normal1,
    ))
}

// A script view holds references to load-time shapes, never to the live world.
// Implicit and tile cuboids fit inline, without allocating or sharing mutable Arcs.
enum Geometry {
    Part(SharedShape),
    Box(Cuboid),
}

impl Geometry {
    fn shape(&self) -> &dyn Shape {
        match self {
            Self::Part(shape) => shape.as_ref(),
            Self::Box(shape) => shape,
        }
    }
}

#[derive(Clone, Copy)]
struct Target {
    slot: usize,
    id: Uuid,
    layer: u32,
}

impl Target {
    const TILE: Self = Self {
        slot: usize::MAX,
        id: Uuid::nil(),
        layer: 1,
    };
}

struct Leaf {
    target: Target,
    pose: Pose,
    geometry: Geometry,
    bounds: Aabb,
}

pub(in crate::runtime) struct Snapshot {
    leaves: Vec<Leaf>,
}

impl Snapshot {
    pub(in crate::runtime) fn new(physics: &PhysicsV2, tiles: usize) -> Self {
        Self {
            leaves: Vec::with_capacity(physics.parts.len() + tiles),
        }
    }

    pub(in crate::runtime) fn clear(&mut self) {
        self.leaves.clear();
    }

    pub(in crate::runtime) fn push_body(
        &mut self,
        physics: &PhysicsV2,
        slot: usize,
        matrix: glam::Mat4,
        id: Uuid,
        layer: u32,
        door_open: bool,
    ) {
        if door_open || id.is_nil() {
            return;
        }
        physics.visit_parts(slot, matrix, |pose, shape, sensor| {
            if !sensor {
                self.leaves.push(Leaf {
                    target: Target { slot, id, layer },
                    pose,
                    geometry: shape.snapshot(),
                    bounds: shape.shape().compute_aabb(&pose),
                });
            }
            false
        });
    }

    pub(in crate::runtime) fn push_tile(&mut self, center: [f32; 2], half: [f32; 2]) {
        let center = Vector::from_array(center);
        let half = Vector::from_array(half);
        self.leaves.push(Leaf {
            target: Target::TILE,
            pose: Pose::new(center, 0.),
            geometry: Geometry::Box(Cuboid::new(half)),
            bounds: Aabb::from_half_extents(center, half),
        });
    }
}

// Query inputs are built on the stack. A zero-length segment means a point
// test for a ray, or an overlap query for a shape.
enum Probe {
    Point,
    Disc(Ball),
    Rect(Cuboid),
}

impl Probe {
    fn shape(&self) -> Option<&dyn Shape> {
        match self {
            Self::Point => None,
            Self::Disc(shape) => Some(shape),
            Self::Rect(shape) => Some(shape),
        }
    }
}

/// Maximum number of distinct overlaps written by a single query.
pub const MAX_OVERLAPS: usize = 32;

fn collect_overlaps(
    shape: QueryShape, center: [f32; 2], mask: u32, ignore: Uuid, output: &mut [QueryHit],
    scan: impl FnOnce(Search<'_>) -> Option<QueryHit>,
) -> (usize, bool) {
    let capacity = output.len().min(MAX_OVERLAPS);
    let mut slots = [0; MAX_OVERLAPS];
    let mut count = 0;
    let mut truncated = false;
    let mut insert = |slot: usize, hit: QueryHit| {
        let Err(index) = slots[..count].binary_search(&slot) else { return };
        truncated |= count == capacity;
        if index < capacity {
            count = (count + 1).min(capacity);
            slots.copy_within(index..count - 1, index + 1);
            output.copy_within(index..count - 1, index + 1);
            slots[index] = slot;
            output[index] = hit;
        }
    };
    if let Some(mut search) = Search::new(Some(shape), center, center, mask, ignore) {
        search.collect = Some(&mut insert);
        scan(search);
    }
    (count, truncated)
}

struct Search<'a> {
    collect: Option<&'a mut dyn FnMut(usize, QueryHit)>,
    at: Pose,
    to: Vector,
    probe: Probe,
    bounds: Aabb,
    mask: u32,
    ignore: Uuid,
    best: Option<(usize, f64, QueryHit)>,
}

impl Search<'_> {
    fn new(
        shape: Option<QueryShape>,
        from: [f32; 2],
        to: [f32; 2],
        mask: u32,
        ignore: Uuid,
    ) -> Option<Self> {
        if mask == 0 || !valid_vector(from, 1e6) || !valid_vector(to, 1e6) {
            return None;
        }
        let valid = |scalar: f32| (0.0001..=100_000.).contains(&scalar);
        let (probe, angle) = match shape {
            None => (Probe::Point, 0.),
            Some(QueryShape::Circle { radius }) if valid(radius) => {
                (Probe::Disc(Ball::new(radius)), 0.)
            }
            Some(QueryShape::Box {
                half_extents,
                angle,
            }) if half_extents.into_iter().all(valid) && angle.is_finite() => (
                Probe::Rect(Cuboid::new(Vector::from_array(half_extents))),
                angle.to_radians(),
            ),
            _ => return None,
        };
        let from = Vector::from_array(from);
        let to = Vector::from_array(to);
        let at = Pose::new(from, angle);
        let bounds = match probe.shape() {
            Some(shape) => shape
                .compute_aabb(&at)
                .merged(&shape.compute_aabb(&Pose::new(to, angle))),
            None => Aabb::new(from.min(to), from.max(to)),
        };
        Some(Self {
            at,
            to,
            probe,
            bounds,
            mask,
            ignore,
            collect: None,
            best: None,
        })
    }

    fn accepts(&self, target: Target) -> bool {
        target.layer & self.mask != 0 && (target.id.is_nil() || target.id != self.ignore)
    }

    fn hit(&self, at: &Pose, target: &dyn Shape) -> Option<(f64, Vector, Vector)> {
        let Some(probe) = self.probe.shape() else {
            let origin = self.at.translation;
            if target.contains_point(at, origin) {
                return Some((0., origin, Vector::ZERO));
            }
            return cast(at, target, &self.at, self.to, None);
        };
        if intersects(at, target, &self.at, probe) {
            // Ask for a witness only after exact overlap. A small prediction
            // lets Parry return the contact of two exactly tangent balls too.
            if let Ok(Some(hit)) = query::contact(at, target, &self.at, probe, 1.0e-4) {
                return Some((0., hit.point1, hit.normal1));
            }
            let center = self.at.translation;
            let projection = target.project_point(at, center, false);
            let d = center - projection.point;
            return Some((
                0.,
                projection.point,
                if projection.is_inside { -d } else { d },
            ));
        }
        cast(at, target, &self.at, self.to, Some(probe))
    }

    fn consider(&mut self, target: Target, pose: &Pose, shape: &dyn Shape, bounds: Aabb) {
        if !self.bounds.intersects(&bounds) {
            return;
        }
        let Some((fraction, point, normal)) = self.hit(pose, shape) else {
            return;
        };
        if !(0. ..=1.).contains(&fraction) || !point.is_finite() {
            return;
        }
        // Script snapshots and host scans can visit rows in different orders.
        // Keep the first part within a slot. Tiles follow all named entities.
        if let Some((slot, best, _)) = self.best
            && (best < fraction || (best == fraction && slot <= target.slot))
        {
            return;
        }
        let hit = QueryHit {
            entity: target.id,
            point: point.to_array(),
            normal: normal.normalize_or_zero().to_array(),
            fraction: fraction as f32,
        };
        if let Some(collect) = &mut self.collect {
            collect(target.slot, hit);
        } else {
            self.best = Some((target.slot, fraction, hit));
        }
    }
}

impl Snapshot {
    fn cast_query(&self, mut search: Search) -> Option<QueryHit> {
        for leaf in &self.leaves {
            if search.accepts(leaf.target) {
                search.consider(leaf.target, &leaf.pose, leaf.geometry.shape(), leaf.bounds);
            }
        }
        search.best.map(|(_, _, hit)| hit)
    }

    #[cfg(test)]
    pub(super) fn raycast_hit(
        &self, from: [f32; 2], to: [f32; 2], mask: u32, ignore: Uuid,
    ) -> Option<QueryHit> {
        self.cast_query(Search::new(None, from, to, mask, ignore)?)
    }
}

impl WorldRead {
    fn cast_query(&self, search: Search) -> Option<QueryHit> {
        self.queries.as_ref()?.cast_query(search)
    }

    pub(crate) fn raycast_hit(
        &self,
        from: [f32; 2],
        to: [f32; 2],
        mask: u32,
        ignore: Uuid,
    ) -> Option<QueryHit> {
        self.cast_query(Search::new(None, from, to, mask, ignore)?)
    }

    pub(crate) fn shape_cast(
        &self,
        shape: QueryShape,
        from: [f32; 2],
        to: [f32; 2],
        mask: u32,
        ignore: Uuid,
    ) -> Option<QueryHit> {
        self.cast_query(Search::new(Some(shape), from, to, mask, ignore)?)
    }

    pub(crate) fn overlap_shape(
        &self,
        shape: QueryShape,
        center: [f32; 2],
        mask: u32,
        ignore: Uuid,
    ) -> Option<QueryHit> {
        self.shape_cast(shape, center, center, mask, ignore)
    }

    /// Write the first contact per solid in slot order, then at most one tile.
    /// Returns (written, truncated). At most MAX_OVERLAPS entries are written.
    /// An empty buffer still reports whether anything overlapped.
    pub(crate) fn overlap_shape_into(
        &self, shape: QueryShape, center: [f32; 2], mask: u32, ignore: Uuid,
        output: &mut [QueryHit],
    ) -> (usize, bool) {
        collect_overlaps(shape, center, mask, ignore, output, |search| self.cast_query(search))
    }
}

impl Runtime {
    fn cast_query(&self, mut search: Search) -> Option<QueryHit> {
        let physics = self.physics_v2.as_deref()?;
        for row in &physics.rows {
            if !row.active || self.puzzle.door_open(row.entity) == Some(true) {
                continue;
            }
            let slot = row.entity.slot();
            let entity = &self.authored.entities[slot];
            let target = Target {
                slot,
                id: entity.id,
                layer: entity.gameplay.layer_bit(),
            };
            if target.id.is_nil() || !search.accepts(target) {
                continue;
            }
            physics.visit_parts(
                slot,
                self.world_matrix(row.entity),
                |pose, shape, sensor| {
                    if !sensor {
                        search.consider(target, &pose, shape.shape(), shape.shape().compute_aabb(&pose));
                    }
                    false
                },
            );
        }
        if search.accepts(Target::TILE) {
            for &(center, size, _, _) in &self.tile_colliders {
                let center = Vector::new(center[0], center[1]);
                let half = Vector::from_array(size) * 0.5;
                search.consider(
                    Target::TILE,
                    &Pose::new(center, 0.),
                    &Cuboid::new(half),
                    Aabb::from_half_extents(center, half),
                );
            }
        }
        search.best.map(|(_, _, hit)| hit)
    }

    /// First solid hit on a world-space segment in physics v2. Only targets
    /// whose layer bit is set in `mask` participate. Pass a nil `ignore` UUID
    /// to exclude no entity. Tiles use bit 0. Sensors and open doors are skipped.
    /// Equal fractions prefer the earlier scene slot, then the first authored part.
    /// A point inside a target hits at fraction zero even for a zero-length ray.
    /// Invalid coordinates (non-finite or beyond ±1,000,000) and v1 return `None`.
    pub fn raycast_hit(
        &self,
        from: [f32; 2],
        to: [f32; 2],
        mask: u32,
        ignore: Uuid,
    ) -> Option<QueryHit> {
        self.cast_query(Search::new(None, from, to, mask, ignore)?)
    }

    /// Translate a circle or oriented box from `from` to `to` in physics v2.
    /// Same filters as [`Self::raycast_hit`]. A starting overlap hits at zero.
    pub fn shape_cast(
        &self,
        shape: QueryShape,
        from: [f32; 2],
        to: [f32; 2],
        mask: u32,
        ignore: Uuid,
    ) -> Option<QueryHit> {
        self.cast_query(Search::new(Some(shape), from, to, mask, ignore)?)
    }

    /// First solid overlapped by a shape at `center` in physics v2. Same
    /// filters as [`Self::raycast_hit`]. Returns a contact on the target.
    pub fn overlap_shape(
        &self,
        shape: QueryShape,
        center: [f32; 2],
        mask: u32,
        ignore: Uuid,
    ) -> Option<QueryHit> {
        self.shape_cast(shape, center, center, mask, ignore)
    }

    /// Write the first contact per solid in slot order, then at most one tile.
    /// Returns (written, truncated). At most MAX_OVERLAPS entries are written.
    /// An empty buffer still reports whether anything overlapped.
    pub fn overlap_shape_into(
        &self, shape: QueryShape, center: [f32; 2], mask: u32, ignore: Uuid,
        output: &mut [QueryHit],
    ) -> (usize, bool) {
        collect_overlaps(shape, center, mask, ignore, output, |search| self.cast_query(search))
    }
}
