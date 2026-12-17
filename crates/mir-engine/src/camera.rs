//! Camera projection and scene picking shared by editor and player renderers.
use crate::{Scene, Shape};
use glam::{Mat4, Vec2, Vec3};
use serde::{Deserialize, Serialize};

/// A legacy scene camera that follows the player controller; used only when the scene has
/// no entity camera.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlayerCamera2D {
    /// Half the visible height in world units, 0.2 to 500.
    pub zoom: f32,
}

/// An authored game camera. A camera without a target uses its own world transform.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Camera2D {
    /// Entity to follow, another entity in the same scene; defaults to none.
    pub target: Option<uuid::Uuid>,
    /// Multiplier on how quickly the camera catches up with its target, 0 to 100, where 0
    /// holds the starting view; defaults to 1. Ignored without a target.
    pub follow_speed: f32,
    /// Half the visible height in world units, 0.2 to 500; defaults to 6.
    pub zoom: f32,
    /// Whether this camera is chosen over the scene's other cameras; defaults to `false`.
    pub primary: bool,
}
impl Default for Camera2D {
    fn default() -> Self {
        Self {
            target: None,
            follow_speed: 1.,
            zoom: 6.,
            primary: false,
        }
    }
}
impl Scene {
    /// Returns the first primary camera entity, or else the first camera entity, with its
    /// camera settings.
    pub fn game_camera(&self) -> Option<(&crate::Entity, Camera2D)> {
        let mut cameras = self
            .entities
            .iter()
            .filter_map(|e| e.camera.map(|c| (e, c)));
        cameras
            .clone()
            .find(|(_, c)| c.primary)
            .or_else(|| cameras.next())
    }
}

pub(crate) struct FollowState {
    pub zoom: f32,
    follow_speed: Option<f32>,
    pub center: Vec2,
    velocity: Vec2,
}

impl FollowState {
    pub fn at(target: Vec2, zoom: f32, follow_speed: Option<f32>) -> Self {
        Self {
            zoom,
            follow_speed,
            center: target,
            velocity: Vec2::ZERO,
        }
    }
    pub fn reset(&mut self, target: Vec2) {
        self.center = target;
        self.velocity = Vec2::ZERO;
    }
    pub fn advance(&mut self, target: Vec2, dt: f32) {
        let Some(speed) = self.follow_speed else {
            self.reset(target);
            return;
        };
        if speed == 0. {
            return;
        }
        let dt = dt * speed;
        // Exact critically damped response over one physics step. Catch up more quickly
        // over a dash, with gentler vertical motion near the apex of a jump.
        let error = self.center - target;
        let distance = error.length();
        let catch_up = distance / (1. + distance);
        let omega = Vec2::new(8., 6.) + Vec2::splat(6. * catch_up);
        let decay = (-omega * dt).exp();
        let impulse = self.velocity + omega * error;
        self.center = target + (error + impulse * dt) * decay;
        self.velocity = (self.velocity - omega * impulse * dt) * decay;
    }
}

/// A render camera: an orthographic 2D view or an orbiting 3D view. Missing fields take the
/// defaults of a 2D view at the origin with zoom 6.
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct View {
    /// Projection, `"2d"` (orthographic) or `"3d"` (perspective); defaults to `"2d"`.
    pub mode: std::borrow::Cow<'static, str>,
    /// Point the camera looks at, in world units.
    pub center: [f32; 3],
    /// In 2D, half the visible height in world units; in 3D, half the orbit distance from
    /// `center`. Clamped to 0.2 to 500 when projecting.
    pub zoom: f32,
    /// Orbit angle around the vertical axis in radians, used in 3D.
    pub yaw: f32,
    /// Orbit elevation in radians, clamped to ±1.5 and used in 3D.
    pub pitch: f32,
    /// Whether the reference grid is drawn.
    pub grid: bool,
}
impl Default for View {
    fn default() -> Self {
        Self {
            mode: "2d".into(),
            center: [0.; 3],
            zoom: 6.,
            yaw: 0.6,
            pitch: 0.5,
            grid: true,
        }
    }
}
impl View {
    /// Anchor the point under the cursor on the plane through the camera target.
    pub fn zoom_at(&mut self, lines: f32, x: f32, y: f32, width: f32, height: f32) {
        if width <= 0.
            || height <= 0.
            || ![lines, x, y, width, height].into_iter().all(f32::is_finite)
        {
            return;
        }
        let next = (self.zoom * (-lines * 0.12).exp()).clamp(0.2, 500.);
        let dx = (2. * x - width) / height;
        let dy = 1. - 2. * y / height;
        let offset = if self.mode == "3d" {
            let right = Vec3::new(self.yaw.cos(), 0., -self.yaw.sin());
            let up = Vec3::new(
                -self.yaw.sin() * self.pitch.sin(),
                self.pitch.cos(),
                -self.yaw.cos() * self.pitch.sin(),
            );
            (right * dx + up * dy) * (2. * 22.5_f32.to_radians().tan())
        } else {
            Vec3::new(dx, dy, 0.)
        };
        self.center = (Vec3::from(self.center) + offset * (self.zoom - next)).to_array();
        self.zoom = next;
    }

    /// Returns the view-projection matrix for a viewport of width-to-height ratio `aspect`.
    pub fn matrix(&self, aspect: f32) -> Mat4 {
        let center = Vec3::from(self.center);
        let zoom = self.zoom.clamp(0.2, 500.);
        if self.mode == "3d" {
            let pitch = self.pitch.clamp(-1.5, 1.5);
            let eye = center
                + Vec3::new(
                    self.yaw.sin() * pitch.cos(),
                    pitch.sin(),
                    self.yaw.cos() * pitch.cos(),
                ) * zoom
                    * 2.;
            Mat4::perspective_rh(45_f32.to_radians(), aspect, 0.05, 5000.)
                * Mat4::look_at_rh(eye, center, Vec3::Y)
        } else {
            Mat4::orthographic_rh(-zoom * aspect, zoom * aspect, -zoom, zoom, 0.05, 5000.)
                * Mat4::look_at_rh(center + Vec3::Z * 1000., center, Vec3::Y)
        }
    }
    /// Returns the ID of the entity whose visual is frontmost under the viewport pixel
    /// `(x, y)`, for a viewport of `width` by `height` pixels.
    pub fn pick(&self, scene: &Scene, x: f32, y: f32, width: f32, height: f32) -> Option<String> {
        self.pick_visible(scene, x, y, width, height, |_| true)
            .map(|id| id.to_string())
    }
    /// Like [`View::pick`], considering only entities for which `visible` returns `true`.
    ///
    /// Returns `None` for non-finite input, a non-positive viewport size or a point outside the
    /// viewport. Debug overlays are skipped except UI buttons.
    pub fn pick_visible(
        &self,
        scene: &Scene,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        visible: impl Fn(uuid::Uuid) -> bool,
    ) -> Option<uuid::Uuid> {
        if ![x, y, width, height].into_iter().all(f32::is_finite)
            || width <= 0.
            || height <= 0.
            || !(0.0..=width).contains(&x)
            || !(0.0..=height).contains(&y)
        {
            return None;
        }
        let inverse = self.matrix(width / height).inverse();
        let near = inverse.project_point3(Vec3::new(x / width * 2. - 1., 1. - y / height * 2., 0.));
        let far = inverse.project_point3(Vec3::new(x / width * 2. - 1., 1. - y / height * 2., 1.));
        let segment = far - near;
        let length = segment.length();
        if !length.is_finite() || length <= 0. {
            return None;
        }
        let direction = segment / length;
        let matrices = scene.world_matrices();
        let parents: std::collections::HashMap<_, _> =
            scene.entities.iter().map(|e| (e.id, e.parent)).collect();
        let root_y = |mut id: uuid::Uuid| {
            for _ in 0..128 {
                match parents.get(&id).copied().flatten() {
                    Some(parent) if matrices.contains_key(&parent) => id = parent,
                    _ => break,
                }
            }
            matrices[&id].w_axis.y
        };
        let mut best = None;
        let mut distance = f32::INFINITY;
        let mut painted = (f32::NEG_INFINITY, i32::MIN, f32::NEG_INFINITY);
        for entity in &scene.entities {
            if !visible(entity.id) {
                continue;
            }
            if crate::runtime::debug::is_overlay(entity.id)
                && !entity
                    .ui
                    .as_ref()
                    .is_some_and(|u| u.kind == crate::UiKind::Button)
            {
                continue;
            }
            let Some(visual) = &entity.visual else {
                continue;
            };
            let world = matrices[&entity.id];
            let world = if self.mode == "2d" {
                scene.draw_matrix_2d(entity, world)
            } else {
                world
            };
            let (order, y) = scene.paint_order(entity, root_y(entity.id));
            let paint = (world.w_axis.z, order, y);
            // Picks the quad where it is drawn, about its pivot.
            let world = match visual.pivot_offset() {
                Vec3::ZERO => world,
                pivot => world * Mat4::from_translation(pivot),
            };
            let inv = world.inverse();
            let origin = inv.transform_point3(near);
            let ray = inv.transform_vector3(direction);
            if !origin.is_finite() || !ray.is_finite() {
                continue;
            }
            let mut half = Vec3::from(visual.size) * 0.5;
            if visual.shape == Shape::Sprite {
                half.z = 0.01;
            }
            let mut tmin = 0_f32;
            let mut tmax = length;
            for axis in 0..3 {
                if ray[axis] == 0. {
                    if origin[axis].abs() > half[axis] {
                        tmax = -1.;
                        break;
                    }
                } else {
                    let a = (-half[axis] - origin[axis]) / ray[axis];
                    let b = (half[axis] - origin[axis]) / ray[axis];
                    tmin = tmin.max(a.min(b));
                    tmax = tmax.min(a.max(b));
                }
            }
            // A 2D view picks the visual drawn last: by depth, Scene::paint_order, then scene
            // order. Sprite slabs of different Z scale would otherwise enter at different
            // distances. 3D picks the nearest hit and breaks exact ties the same way.
            let on_top = || {
                paint.0.total_cmp(&painted.0)
                    .then(paint.1.cmp(&painted.1))
                    .then(paint.2.total_cmp(&painted.2))
                    .is_ge()
            };
            let hit = tmax >= tmin;
            if hit && if self.mode == "2d" {
                on_top()
            } else {
                tmin < distance || tmin == distance && on_top()
            } {
                distance = tmin;
                painted = paint;
                best = Some(entity.id);
            }
        }
        best
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Entity, Project};

    #[test]
    fn entity_camera_tracks_parent_world_pose_at_the_authored_speed() {
        use crate::runtime::{Input, Runtime};
        let mut p = Project::new("Camera".into(), "empty").unwrap();
        let mut parent = Entity::empty("Parent", [4., 1., 0.]);
        parent.player_controller = Some(Default::default());
        let mut target = Entity::empty("Child", [2., 3., 0.]);
        target.parent = Some(parent.id);
        let mut fixed = Entity::empty("Fixed", [-6., 2., 0.]);
        fixed.camera = Some(Camera2D::default());
        let mut e = Entity::empty("Track", [0.; 3]);
        e.camera = Some(Camera2D {
            target: Some(target.id),
            zoom: 4.,
            primary: true,
            ..Default::default()
        });
        p.scene.entities = vec![parent, target, fixed, e];
        let response = |p: &Project| {
            let mut r = Runtime::new(p).unwrap();
            let start = r.play_camera().unwrap();
            for _ in 0..20 {
                r.step(
                    1. / 60.,
                    Input {
                        move_x: 1.,
                        ..Default::default()
                    },
                );
            }
            (start, r.play_camera().unwrap().center)
        };
        let (start, normal) = response(&p);
        assert_eq!(start.center, [6., 4., 0.]);
        assert_eq!(start.zoom, 4.);
        p.scene.entities[3].camera.as_mut().unwrap().follow_speed = 0.;
        assert_eq!(response(&p).1, start.center);
        p.scene.entities[3].camera.as_mut().unwrap().follow_speed = 4.;
        assert!(response(&p).1[0] > normal[0] && normal[0] > 6.);
        p.scene.entities[3].camera = None;
        assert_eq!(response(&p).1, [-6., 2., 0.]);
    }

    #[test]
    fn picking_respects_paint_order_and_clipping_planes() {
        let mut scene = Project::new("Pick".into(), "empty").unwrap().scene;
        let view = View::default();
        let sprite = |name, z| Entity::sprite(name, [0., 0., z], [1.; 3], [1.; 4]);
        scene.entities = vec![
            sprite("Behind camera", 1500.),
            sprite("Beyond far plane", -5000.),
        ];
        assert_eq!(view.pick(&scene, 50., 50., 100., 100.), None);

        scene.entities.push(sprite("Bottom", 0.));
        scene.entities.push(sprite("Top", 0.));
        let top = scene.entities.last().unwrap().id.to_string();
        assert_eq!(view.pick(&scene, 50., 50., 100., 100.), Some(top));
        assert_eq!(view.pick(&scene, f32::NAN, 50., 100., 100.), None);
        assert_eq!(view.pick(&scene, 50., 50., 100., 0.), None);
    }

    #[test]
    fn picking_follows_the_pivot_and_its_mirror() {
        let mut scene = Project::new("Pivot".into(), "empty").unwrap().scene;
        let view = View { mode: "2d".into(), center: [0.; 3], zoom: 1., ..Default::default() };
        scene.entities.push(Entity::sprite("Sign", [0.; 3], [1.; 3], [1.; 4]));
        let id = Some(scene.entities[0].id.to_string());
        // World y 0.75 lies above a centred unit sprite; y -0.4 lies inside it.
        let [above, below] = [12.5, 70.].map(|y| view.pick(&scene, 50., y, 100., 100.));
        assert_eq!((above, below), (None, id.clone()));
        // The bottom middle sits on the origin, so the sprite now spans y 0 to 1.
        scene.entities[0].visual.as_mut().unwrap().pivot = [0.5, 1.];
        let [above, below] = [12.5, 70.].map(|y| view.pick(&scene, 50., y, 100., 100.));
        assert_eq!((above, below), (id.clone(), None));
        // Mirrored vertically, the same image point hangs the sprite below the origin.
        scene.entities[0].visual.as_mut().unwrap().flip_y = true;
        let [above, below] = [12.5, 70.].map(|y| view.pick(&scene, 50., y, 100., 100.));
        assert_eq!((above, below), (None, id));
    }

    #[test]
    fn picking_takes_the_sprite_painted_on_top_within_a_layer() {
        use crate::tilemap::Layer;
        let mut scene = Project::new("Order".into(), "empty").unwrap().scene;
        let view = View { mode: "2d".into(), center: [0., 0.1, 0.], zoom: 1., ..Default::default() };
        for y in [0., 0.2] {
            let mut sprite = Entity::sprite("Crate", [0., y, 0.], [1.; 3], [1.; 4]);
            sprite.draw_layer = Some(Layer::Ground);
            scene.entities.push(sprite);
        }
        let [low, high] = [0, 1].map(|i| Some(scene.entities[i].id.to_string()));
        let pick = |scene: &Scene| view.pick(scene, 50., 50., 100., 100.);
        assert_eq!(pick(&scene), high);
        // A deeper sprite slab is entered sooner, but it is not drawn on top.
        scene.entities[0].transform.scale = [1., 1., 4.];
        assert_eq!(pick(&scene), high);
        scene.layers.iter_mut().find(|l| l.id == Layer::Ground).unwrap().y_sort = true;
        assert_eq!(pick(&scene), low);
        scene.entities[1].visual.as_mut().unwrap().sort_order = 1;
        assert_eq!(pick(&scene), high);
    }

    #[test]
    fn assigned_2d_layers_control_overlapping_sprites() {
        use crate::tilemap::{Layer, apply_2d_stack_order};

        let mut scene = Project::new("Layers".into(), "empty").unwrap().scene;
        let mut back = Entity::sprite("Back", [0., 0., 10.], [1.; 3], [1.; 4]);
        let mut front = Entity::sprite("Front", [0., 0., -10.], [1.; 3], [1.; 4]);
        back.draw_layer = Some(Layer::Background);
        front.draw_layer = Some(Layer::Ground);
        let back_id = back.id.to_string();
        let front_id = front.id.to_string();
        scene.entities = vec![back, front];

        let view = View::default();
        assert_eq!(view.pick(&scene, 50., 50., 100., 100.), Some(front_id));
        scene.layers.swap(0, 1);
        apply_2d_stack_order(&mut scene.layers);
        assert_eq!(view.pick(&scene, 50., 50., 100., 100.), Some(back_id));
        assert_eq!(scene.entities[0].transform.position[2], 10.);
    }
    #[test]
    fn zoom_anchors_the_cursor_in_both_projections_even_at_the_limits() {
        for mode in ["2d", "3d"] {
            let mut view = View {
                mode: mode.into(),
                center: [3., -2., 1.],
                ..Default::default()
            };
            let screen = Vec3::new(0.45, -0.32, 0.);
            let matrix = view.matrix(2.);
            let depth = matrix.project_point3(view.center.into()).z;
            let world = matrix.inverse().project_point3(screen.with_z(depth));
            for lines in [1., -4., -100., 200.] {
                view.zoom_at(
                    lines,
                    (1. + screen.x) * 400.,
                    (1. - screen.y) * 200.,
                    800.,
                    400.,
                );
                let projected = view.matrix(2.).project_point3(world);
                assert!(
                    projected.truncate().distance(screen.truncate()) < 0.002,
                    "{mode}: {projected:?}"
                );
            }
        }
    }
}
