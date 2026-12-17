//! Scene-authored volumes and the world bounds used by physics debugging.
use crate::{BodyKind, Scene};
use glam::{Mat4, Vec2, Vec3};
use serde::{Deserialize, Serialize};

/// A rectangular water-like volume that applies buoyancy, drag and listener echo to what it contains.
///
/// Every field is optional in files and takes the value from [`Default`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PhysicsField2D {
    /// Width and height in local world units, each 0.001-10000; defaults to 4 by 2.
    pub size: [f32; 2],
    /// Upward acceleration in world units/s².
    pub buoyancy: f32,
    /// Additional velocity damping in 1/s.
    pub drag: f32,
    /// Upward launch speed for a platformer touching this volume. Zero disables it.
    #[serde(skip_serializing_if = "crate::scene::is_zero")]
    pub water_jump_speed: f32,
    /// Wet mix for the listener, 0..1.
    pub echo: f32,
}
impl Default for PhysicsField2D {
    fn default() -> Self {
        Self {
            size: [4., 2.],
            buoyancy: 9.8,
            drag: 1.,
            water_jump_speed: 0.,
            echo: 0.35,
        }
    }
}
impl PhysicsField2D {
    /// Checks size, buoyancy (0-1000), drag (0-100), water jump speed (0-1000) and echo (0-1) ranges.
    pub fn validate(&self) -> Result<(), String> {
        if self.size.iter().all(|v| (0.001..=10000.).contains(v))
            && (0.0..=1000.).contains(&self.buoyancy)
            && (0.0..=100.).contains(&self.drag)
            && (0.0..=1000.).contains(&self.water_jump_speed)
            && (0.0..=1.).contains(&self.echo)
        {
            Ok(())
        } else {
            Err("Invalid physics field dimensions, buoyancy, drag, water jump speed or echo".into())
        }
    }
    /// Returns true when `position` lies inside the field, given the inverse of its world matrix.
    pub fn contains(&self, inverse: Mat4, position: Vec3) -> bool {
        let point = inverse.transform_point3(position).truncate().abs();
        point.cmple(Vec2::from(self.size) * 0.5).all()
    }
}
pub(crate) fn collider_size(matrix: Mat4, size: [f32; 3]) -> [f32; 2] {
    let extent = matrix.x_axis.abs() * size[0] + matrix.y_axis.abs() * size[1];
    [extent.x, extent.y]
}
/// World-space footprint of a water sprite. Entity Z is its drawing layer.
pub(crate) struct WaterArea {
    center: Vec2,
    half_axes: [Vec2; 2],
    extent: Vec2,
}
impl WaterArea {
    pub(crate) fn new(world: Mat4, size: [f32; 2]) -> Self {
        let x = world.x_axis.truncate().truncate() * (size[0] * 0.5);
        let y = world.y_axis.truncate().truncate() * (size[1] * 0.5);
        Self {
            center: world.w_axis.truncate().truncate(),
            half_axes: [x, y],
            extent: x.abs() + y.abs(),
        }
    }

    /// Separating axes of the collider AABB and the transformed (possibly sheared) sprite.
    pub(crate) fn touches(&self, center: Vec2, half: Vec2) -> bool {
        let delta = center - self.center;
        if delta.abs().cmpgt(self.extent + half).any() {
            return false;
        }
        let [x, y] = self.half_axes;
        [x.perp(), y.perp()].into_iter().all(|normal| {
            delta.dot(normal).abs()
                <= x.dot(normal).abs() + y.dot(normal).abs() + half.dot(normal.abs())
        })
    }
}
/// Kind of debug outline drawn by [`outlines`].
#[derive(Clone, Copy)]
pub enum Outline {
    /// Static body collider or solid tile run.
    Static,
    /// Non-static body collider.
    Dynamic,
    /// Joint anchors, their connection and the prismatic slide direction.
    Joint,
    /// Physics field volume.
    Field,
    /// Audio volume.
    Audio,
}
/// Calls `draw` with the world-space outline of every audio volume, physics field, body
/// collider, joint and solid tile run in `scene`, as a path of points; a closed outline repeats
/// its first point at the end. A body draws its `mir.collider` shapes, or else the box of
/// its visual size that it collides with.
pub fn outlines(scene: &Scene, mut draw: impl FnMut(Outline, &[Vec3])) {
    fn corners(matrix: Mat4, size: [f32; 2]) -> [Vec3; 5] {
        [[-0.5, -0.5], [0.5, -0.5], [0.5, 0.5], [-0.5, 0.5], [-0.5, -0.5]]
            .map(|[x, y]| matrix.transform_point3(Vec3::new(x * size[0], y * size[1], 0.)))
    }
    let world = scene.world_matrices();
    for e in &scene.entities {
        let matrix = world[&e.id];
        if let Some(volume) = e.audio_volume {
            draw(Outline::Audio, &corners(matrix, volume.size));
        }
        if let Some(field) = &e.physics_field {
            draw(Outline::Field, &corners(matrix, field.size));
        }
        if let Some(joint) = e.joint
            && let Some(&target) = world.get(&joint.target)
        {
            // Offsets are authored in world units. Follow rotation and handedness
            // without stretching the anchors when a visual or its parent is scaled.
            let offset = |basis: Mat4, [x, y]: [f32; 2]| {
                let axis = Vec2::from_angle(basis.x_axis.y.atan2(basis.x_axis.x));
                let y = if crate::collider::mirrored(basis) { -y } else { y };
                axis.rotate(Vec2::new(x, y)).extend(0.)
            };
            let start = matrix.w_axis.truncate();
            let end = target.w_axis.truncate();
            let a = start + offset(matrix, joint.anchor);
            let b = end + offset(target, joint.target_anchor);
            let mark = |p: Vec3| {
                let x = Vec3::X * 0.075;
                let y = Vec3::Y * 0.075;
                [p + x, p + y, p - x, p - y, p + x]
            };
            for [from, to] in [[start, a], [a, b], [b, end]] {
                if (to - from).truncate().length_squared() > 1e-8 {
                    draw(Outline::Joint, &[from, to]);
                }
            }
            draw(Outline::Joint, &mark(a));
            if (a - b).truncate().length_squared() > 1e-8 {
                draw(Outline::Joint, &mark(b));
            }
            if joint.kind == crate::JointKind::Prismatic {
                let axis = offset(matrix, joint.axis).normalize_or_zero() * 0.5;
                draw(Outline::Joint, &[a - axis, a + axis]);
            }
        }
        if let (Some(b), Some(v)) = (&e.body, &e.visual) {
            let kind = if b.kind == BodyKind::Static {
                Outline::Static
            } else {
                Outline::Dynamic
            };
            match &e.collider {
                Some(collider) => collider.outlines(matrix, |points| draw(kind, points)),
                None => draw(
                    kind,
                    &corners(
                        Mat4::from_translation(matrix.w_axis.truncate()),
                        collider_size(matrix, v.size),
                    ),
                ),
            }
        }
    }
    for (pos, size, _, _) in crate::tilemap::ground_runs(&scene.tiles, &scene.layers) {
        draw(
            Outline::Static,
            &corners(Mat4::from_translation(pos.into()), size),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Body, Entity, Project,
        runtime::{Input, Runtime},
    };
    #[test]
    fn joint_overlay_mirrors_anchors_without_scaling_slide_distances() {
        let mut project = Project::new("Joint overlay".into(), "empty").unwrap();
        let mut source = Entity::sprite("Body", [1., 2., 0.], [1.; 3], [1.; 4]);
        let mut target = Entity::sprite("Rail", [4., 3., 0.], [1.; 3], [1.; 4]);
        source.body = Some(Body::default());
        target.body = Some(Body { kind: BodyKind::Static, ..Default::default() });
        source.transform.scale = [2., -3., 1.];
        target.transform.rotation = glam::Quat::from_rotation_z(std::f32::consts::FRAC_PI_2).to_array();
        source.joint = Some(crate::Joint2D {
            anchor: [0., 1.],
            target_anchor: [1., 0.],
            axis: [0., 5.],
            ..crate::Joint2D::new(crate::JointKind::Prismatic, target.id)
        });
        project.scene.entities.extend([source, target]);
        let mut lines = Vec::new();
        outlines(&project.scene, |kind, points| {
            if matches!(kind, Outline::Joint) && points.len() == 2 {
                lines.push([points[0], points[1]]);
            }
        });
        assert!(lines.iter().any(|[a,b]| a.abs_diff_eq(Vec3::new(1., 1., 0.), 1e-5)
            && b.abs_diff_eq(Vec3::new(4., 4., 0.), 1e-5)));
        assert!(lines.contains(&[Vec3::new(1., 1.5, 0.), Vec3::new(1., 0.5, 0.)]));
    }

    #[test]
    fn legacy_fields_keep_water_jumps_disabled_across_round_trips() {
        let mut field: PhysicsField2D =
            serde_json::from_str(r#"{"size":[3,2],"buoyancy":18,"drag":2.8,"echo":0.82}"#).unwrap();
        assert_eq!(field.water_jump_speed, 0.);
        assert!(
            serde_json::to_value(field)
                .unwrap()
                .get("water_jump_speed")
                .is_none()
        );
        field.water_jump_speed = -1.;
        assert!(field.validate().is_err());
    }
    #[test]
    fn rotated_overlapping_volumes_apply_and_release_without_mutating_bodies() {
        let mut p = Project::new("Field test".into(), "empty").unwrap();
        let mut body = Entity::sprite("Diver", [0., 0.8, 0.], [0.2, 0.3, 1.], [1.; 4]);
        body.body = Some(Body {
            gravity: 0.,
            ..Default::default()
        });
        body.player_controller = Some(Default::default());
        let mut parent = Entity::empty("Rotated basin", [0.; 3]);
        parent.transform.rotation =
            glam::Quat::from_rotation_z(std::f32::consts::FRAC_PI_2).to_array();
        let mut f = Entity::empty("Water", [0.; 3]);
        f.parent = Some(parent.id);
        f.physics_field = Some(PhysicsField2D {
            size: [2., 0.4],
            buoyancy: 6.,
            drag: 0.,
            echo: 0.35,
            ..Default::default()
        });
        let mut f2 = f.clone();
        f2.id = uuid::Uuid::new_v4();
        f2.physics_field.as_mut().unwrap().echo = 0.8;
        p.scene.entities = vec![body, parent, f, f2];
        let mut r = Runtime::new(&p).unwrap();
        let dt = 1. / 60.;
        r.step(dt, Input::default());
        assert!(
            (r.snapshot().entities[0].transform.position[1] - 0.8 - 12. * dt * dt).abs() < 1e-5
        );
        assert_eq!(r.listener_echo, 0.8);
        for _ in 0..12 {
            r.step(
                dt,
                Input {
                    move_x: 1.,
                    ..Default::default()
                },
            );
        }
        assert_eq!(r.listener_echo, 0.);
        let height = |r: &Runtime| r.snapshot().entities[0].transform.position[1];
        let y = height(&r);
        r.step(dt, Input::default());
        let y1 = height(&r);
        r.step(dt, Input::default());
        assert!((height(&r) - y1 - (y1 - y)).abs() < 1e-5);
        assert_eq!(r.snapshot().entities[0].body, p.scene.entities[0].body);
    }
    #[test]
    fn drag_attenuates_existing_momentum_and_invalid_fields_fail_validation() {
        let mut p = Project::new("Drag".into(), "empty").unwrap();
        let mut body = Entity::sprite("Body", [0.; 3], [1.; 3], [1.; 4]);
        body.body = Some(Body {
            gravity: 0.,
            initial_velocity: [6., 0.],
            ..Default::default()
        });
        let mut f = Entity::empty("Drag", [0.; 3]);
        f.physics_field = Some(PhysicsField2D {
            drag: 12.,
            buoyancy: 0.,
            ..Default::default()
        });
        p.scene.entities = vec![body, f];
        let mut r = Runtime::new(&p).unwrap();
        r.step(1. / 60., Input::default());
        assert!(
            (r.snapshot().entities[0].transform.position[0] - 0.1 * (-0.2f32).exp()).abs() < 1e-5
        );
        p.scene.entities[1].physics_field.as_mut().unwrap().echo = f32::NAN;
        assert!(p.validate().is_err());
    }
}
