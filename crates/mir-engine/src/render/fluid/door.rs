use super::GRID;
use glam::Vec2;

const HINGE: Vec2 = Vec2::new(128.0, 55.0);
const HANDLE_RADIUS: f32 = 35.5;
const PICK_RADIUS: f32 = 5.0;
const MAX_ANGLE: f32 = 1.48;
const MAX_ROTATION_PER_TICK: f32 = 0.050;
const TRACKING: f32 = 0.54;

/// Mouse-driven hinge shared by the native window and the scripted GPU check.
#[derive(Default)]
pub struct SmokeDoor {
    cursor: Option<Vec2>,
    grab_offset: Option<f32>,
    angle: f32,
    target: f32,
}

impl SmokeDoor {
    /// Returns the current door angle in radians, clamped to 0-1.48.
    pub fn angle(&self) -> f32 {
        self.angle
    }

    /// Updates the cursor from a pixel position in a viewport of the given pixel size, steering the door while it is dragged.
    pub fn cursor(&mut self, pixel: [f32; 2], viewport: [u32; 2]) {
        let size = Vec2::new(viewport[0] as f32, viewport[1] as f32);
        let grid = Vec2::new(GRID[0] as f32, GRID[1] as f32);
        let scale = (size / grid).min_element();
        if scale <= 0.0 {
            self.leave();
            return;
        }
        let cursor = (Vec2::from_array(pixel) - size * 0.5) / scale + grid * 0.5;
        self.cursor = Some(cursor);
        if let Some(offset) = self.grab_offset {
            let relative = cursor - HINGE;
            // Ignore the undefined bearing when the cursor is on the hinge.
            if relative.length_squared() > 4.0 {
                let delta = relative.x.atan2(relative.y) - offset - self.target;
                self.target = (self.target + delta.sin().atan2(delta.cos())).clamp(0.0, MAX_ANGLE);
            }
        }
    }

    /// Returns whether the cursor is over the door handle.
    pub fn hovered(&self) -> bool {
        let handle = HINGE + Vec2::new(self.angle.sin(), self.angle.cos()) * HANDLE_RADIUS;
        self.cursor
            .is_some_and(|p| p.distance_squared(handle) <= PICK_RADIUS * PICK_RADIUS)
    }

    /// Returns whether the handle is being dragged.
    pub fn dragging(&self) -> bool {
        self.grab_offset.is_some()
    }

    /// Starts dragging when the cursor is over the handle.
    pub fn press(&mut self) {
        if let Some(cursor) = self.cursor.filter(|_| self.hovered()) {
            let offset = cursor - HINGE;
            self.grab_offset = Some(offset.x.atan2(offset.y) - self.angle);
            self.target = self.angle;
        }
    }

    /// Stops dragging; the door keeps easing toward its last target.
    pub fn release(&mut self) {
        self.grab_offset = None;
    }

    /// Stops dragging and forgets the cursor, as when it leaves the viewport.
    pub fn leave(&mut self) {
        self.release();
        self.cursor = None;
    }

    pub(super) fn step(&mut self) -> f32 {
        let error = self.target - self.angle;
        let delta = if error.abs() < 0.00005 {
            error
        } else {
            (TRACKING * error).clamp(-MAX_ROTATION_PER_TICK, MAX_ROTATION_PER_TICK)
        };
        self.angle += delta;
        delta
    }
}
