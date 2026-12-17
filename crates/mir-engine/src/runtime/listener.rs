use super::{Runtime, physics::parent_matrix};
use glam::{Vec2, Vec3};
impl Runtime {
    /// Returns whether a fixed collider box (open doors excluded) or solid tile run blocks the straight line from the listener to the sound's emitter, using the boxes from the last physics step.
    ///
    /// Unknown sounds are not occluded, a box containing either endpoint does not block, and without a listener the origin is used.
    pub fn sound_occluded(&self, sound: uuid::Uuid) -> bool {
        let Some(emitter) = self.sound_handle(sound) else {
            return false;
        };
        let listener = self
            .listener
            .map_or(Vec2::ZERO, |handle| self.world_position(handle));
        let source = self.world_position(emitter);
        self.collision_scratch
            .iter()
            .chain(&self.tile_colliders)
            .any(|(position, size, ..)| {
                let center = Vec2::new(position[0], position[1]);
                let half = Vec2::from_array(*size) * 0.5;
                blocks_sound(listener, source, center - half, center + half)
            })
    }

    pub(super) fn sample_listener(&mut self, dt: f32) {
        let Some(listener) = self.listener else {
            return;
        };
        let world = |handle| {
            parent_matrix(handle, &self.parents, &self.transforms)
                * self.transforms.get(handle).unwrap().matrix()
        };
        let position = world(listener).w_axis.truncate();
        self.listener_echo = self
            .field_world
            .iter()
            .filter(|(inv, f)| f.contains(*inv, position))
            .map(|(_, f)| f.echo)
            .fold(0., f32::max);
        if self.acoustics.regions.is_empty() {
            return;
        }
        let contact = self.contacts.get(listener);
        if contact.is_some_and(|c| c.respawned) {
            self.acoustics.reset();
        }
        let before = contact.map_or(position, |c| c.start);
        let feet = position - Vec3::Y * contact.map_or(0., |c| c.half_height);
        self.acoustics.sample(
            before,
            position,
            feet,
            contact.is_some_and(|c| c.grounded),
            dt,
            |h| world(h).inverse(),
        );
    }
}

fn blocks_sound(start: Vec2, end: Vec2, low: Vec2, high: Vec2) -> bool {
    let inside = |point: Vec2| point.cmpgt(low).all() && point.cmplt(high).all();
    // A source attached to a wall or a listener already inside it does not cross the wall.
    if inside(start) || inside(end) {
        return false;
    }
    let delta = end - start;
    let mut enter: f32 = 0.;
    let mut exit: f32 = 1.;
    for axis in 0..2 {
        if delta[axis].abs() <= f32::EPSILON {
            if start[axis] <= low[axis] || start[axis] >= high[axis] {
                return false;
            }
            continue;
        }
        let a = (low[axis] - start[axis]) / delta[axis];
        let b = (high[axis] - start[axis]) / delta[axis];
        enter = enter.max(a.min(b));
        exit = exit.min(a.max(b));
    }
    exit - enter > f32::EPSILON
}
