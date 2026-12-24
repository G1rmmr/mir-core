use super::*;
use crate::effects::Dash2D;
use glam::{Vec2, Vec3};
use std::collections::VecDeque;
const STRANDS: usize = 4;
#[derive(Clone, Copy, Default, PartialEq, Debug)]
enum Degree {
    #[default]
    Quadratic,
    Cubic,
}
#[derive(Default, Clone, Copy)]
struct Strand {
    degree: Degree,
    controls: [f32; 2],
    width: f32,
    delay: f32,
    emitted: usize,
    last: Option<RibbonKnot>,
    midpoint: Option<RibbonKnot>,
    axial_lag: f32,
}
impl Strand {
    fn offset(&self, t: f32) -> f32 {
        let u = 1. - t;
        match self.degree {
            Degree::Quadratic => 2. * u * t * self.controls[0],
            Degree::Cubic => 3. * u * t * (u * self.controls[0] + t * self.controls[1]),
        }
    }
    fn next(&self, samples: usize) -> Option<(f32, f32)> {
        if self.emitted >= samples {
            return None;
        }
        let t = self.emitted as f32 / samples.saturating_sub(1).max(1) as f32;
        Some((self.delay + (1. - self.delay) * t, t))
    }
}
#[derive(Clone, Copy)]
struct RibbonKnot {
    origin: Vec3,
    bend: Vec3,
    born: f32,
}
impl RibbonKnot {
    fn lerp(self, other: Self, t: f32) -> Self {
        Self {
            origin: self.origin.lerp(other.origin, t),
            bend: self.bend.lerp(other.bend, t),
            born: self.born + (other.born - self.born) * t,
        }
    }
    fn position(self, now: f32, life: f32, attached: bool) -> Vec3 {
        let age = (now - self.born).max(0.);
        // Ink first touches the runner's hip, then opens outward as the runner moves away.
        let spread = if attached {
            let t = (age / 0.085).min(1.);
            t * t * (3. - 2. * t)
        } else {
            1.
        };
        self.origin + self.bend * (spread + 0.3 * (age / life).min(1.))
    }
}
struct Mark {
    start: RibbonKnot,
    end: RibbonKnot,
    width: f32,
    attached: bool,
    reaches_foot: bool,
}
enum Trace {
    Ribbon(Mark),
    Pose {
        transform: Transform,
        texture: Uuid,
        flip_x: bool,
        opacity: f32,
    },
}
struct Sample {
    born: f32,
    trace: Trace,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DashContact {
    Air,
    Ground,
    Water,
}

#[derive(Clone, Copy)]
pub(super) struct DashPose<'a> {
    pub clips: &'a crate::motion::MotionClips,
    pub flip_x: bool,
    pub world: glam::Mat4,
    pub anchor: Vec3,
    pub contact: DashContact,
    pub foot: Vec3,
    pub texture: Uuid,
}

#[derive(Default)]
enum AirTrail {
    #[default]
    Off,
    Following {
        release_time: f32,
        last_stamp: f32,
        hip: Vec3,
    },
    Finished,
}

pub(super) struct DashState {
    config: Dash2D,
    facing: Vec2,
    direction: Vec2,
    remaining: f32,
    air_trail: AirTrail,
    marks: VecDeque<Sample>,
    count: usize,
    capacity: usize,
    life: f32,
    random: u64,
    strands: [Strand; STRANDS],
}
impl DashState {
    pub fn new(id: Uuid, config: Dash2D, fx: Option<&Emitter>, extra: usize) -> Self {
        let bits = id.as_u128();
        let random = (bits as u64) ^ (bits >> 64) as u64;
        let count = fx.map_or(0, |e| e.particles as usize);
        Self {
            config,
            facing: Vec2::X,
            direction: Vec2::X,
            remaining: 0.,
            air_trail: AirTrail::Off,
            marks: VecDeque::with_capacity(if count == 0 { 0 } else { count + extra }),
            count,
            capacity: count + extra,
            life: fx.map_or(1., |e| e.lifetime),
            random,
            strands: [Strand::default(); STRANDS],
        }
    }
    pub(crate) fn finish_air_boost(&mut self) -> bool {
        if matches!(self.air_trail, AirTrail::Following { .. }) {
            self.remaining = 0.;
            return true;
        }
        false
    }

    pub fn reset(&mut self) {
        self.remaining = 0.;
        self.facing = Vec2::X;
        self.air_trail = AirTrail::Off;
        self.marks.clear();
    }

    pub fn restart(&mut self, id: Uuid) {
        self.reset();
        let bits = id.as_u128();
        self.random = (bits as u64) ^ (bits >> 64) as u64;
        self.direction = Vec2::X;
        self.strands = [Strand::default(); STRANDS];
    }

    pub fn progress(&self, dt: f32) -> Option<f32> {
        (self.remaining > 0.).then(|| 1. - (self.remaining - dt).max(0.) / self.config.duration)
    }

    fn record(&mut self, born: f32, trace: Trace) {
        if self.marks.len() == self.capacity {
            self.marks.pop_front();
        }
        self.marks.push_back(Sample { born, trace });
    }

    fn record_pose(
        &mut self,
        born: f32,
        center: Vec3,
        pose: DashPose<'_>,
        texture: Uuid,
        opacity: f32,
    ) {
        let (scale, rotation, _) = pose.world.to_scale_rotation_translation();
        self.record(
            born,
            Trace::Pose {
                texture,
                flip_x: pose.flip_x,
                opacity,
                transform: Transform {
                    scale: scale.to_array(),
                    rotation: rotation.to_array(),
                    position: (center - Vec3::Z * 0.003).to_array(),
                },
            },
        );
    }

    // Successive rounded spans meet at a shared midpoint. Both tangents there
    // point along the same measured travel segment, even when the dash stops.
    fn ribbon_knot(
        &mut self,
        index: usize,
        mut knot: RibbonKnot,
        width: f32,
        attached: bool,
        smooth: bool,
        landed: bool,
    ) {
        let strand = &mut self.strands[index];
        if smooth && let Some(previous) = strand.last {
            // Attached ink starts on the hip. As it ages it settles onto a path
            // that carries the incoming horizontal momentum through release.
            let dt = knot.born - previous.born;
            if dt > 0. {
                let axis = self.direction.extend(0.);
                let tau = (self.config.duration * 0.46).clamp(0.03, 0.10);
                let speed = (knot.origin - previous.origin).dot(axis) / dt;
                let decay = (-dt / tau).exp();
                strand.axial_lag = strand.axial_lag * decay + speed * tau * (1. - decay);
                if !landed {
                    knot.bend -= axis * strand.axial_lag;
                }
            }
        }
        let previous = strand.last.replace(knot).unwrap_or(knot);
        let from = strand.midpoint.unwrap_or(previous);
        let to = if smooth {
            previous.lerp(knot, 0.5)
        } else {
            knot
        };
        strand.midpoint = Some(to);
        let mut segment = |start, end| {
            self.record(
                knot.born,
                Trace::Ribbon(Mark {
                    start,
                    end,
                    width,
                    attached,
                    reaches_foot: landed,
                }),
            )
        };
        if smooth {
            let incoming = (previous.origin + previous.bend) - (from.origin + from.bend);
            let outgoing = (to.origin + to.bend) - (previous.origin + previous.bend);
            let corner = incoming
                .normalize_or_zero()
                .dot(outgoing.normalize_or_zero());
            let steps = if corner < 0.96
                && incoming.length_squared() > 0.000001
                && outgoing.length_squared() > 0.000001
            {
                4
            } else {
                1
            };
            let mut start = from;
            for step in 1..=steps {
                let t = step as f32 / steps as f32;
                let end = from.lerp(previous, t).lerp(previous.lerp(to, t), t);
                segment(start, end);
                start = end;
            }
            if landed {
                segment(to, knot);
            }
        } else {
            segment(from, knot);
        }
    }

    fn follow_air_path(&mut self, start: Vec3, end: Vec3, now: f32, dt: f32, pose: DashPose<'_>) {
        let AirTrail::Following {
            release_time,
            last_stamp,
            hip,
        } = &mut self.air_trail
        else {
            return;
        };
        if dt <= 0. {
            return;
        }
        let landed = pose.contact == DashContact::Ground;
        let t = (now - *release_time).max(0.);
        let descending = ((start.y - end.y) / dt / 4.).clamp(0., 1.);
        // Lower the attachment from the hip toward the feet as downward speed builds.
        let anchor = if landed {
            pose.foot
        } else {
            hip.lerp(pose.anchor, (t / 0.15).clamp(0., 1.))
                .lerp(pose.foot, descending * descending)
        };
        let origin = end + anchor - Vec3::Z * 0.005;
        if !landed
            && self.strands[0].last.is_some_and(|p| {
                now - p.born < 1. / 45. || origin.distance_squared(p.origin) < 0.0004
            })
        {
            return;
        }
        let stamp =
            !landed && now - *last_stamp >= 0.095 && (end - start).length_squared() > 0.0001;
        if stamp {
            *last_stamp = now;
        }
        if landed {
            self.air_trail = AirTrail::Finished;
        }
        let shrink = 0.25 + 0.75 * (-3. * t).exp();
        for index in 0..self.count.min(STRANDS) {
            let strand = self.strands[index];
            if strand.last.is_none() {
                continue;
            }
            let phase = (t / 0.15).clamp(0., 1.);
            let bend = if landed {
                Vec3::ZERO
            } else {
                Vec3::X
                    * (strand.offset(1. - (-4. * t).exp())
                        * 0.48
                        * phase
                        * phase
                        * (3. - 2. * phase)
                        * shrink)
            };
            let knot = RibbonKnot {
                origin,
                bend,
                born: now,
            };
            self.ribbon_knot(
                index,
                knot,
                strand.width * 0.58 * shrink,
                true,
                true,
                landed,
            );
        }
        if stamp {
            self.record_pose(now, end, pose, pose.texture, 0.52 * shrink.sqrt());
        }
    }

    fn begin(&mut self) {
        self.direction = self.facing;
        self.air_trail = AirTrail::Off;
        self.remaining = self.config.duration;
        let spread = (self.config.speed * self.config.duration * 0.135).clamp(0.055, 0.68);
        let mut random = || {
            self.random = self
                .random
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((self.random >> 40) as u32) as f32 / 16777216.
        };
        let active = self.count.clamp(1, STRANDS);
        let mut order = [0, 1, 2, 3];
        for end in (1..active).rev() {
            let index = (random() * (end + 1) as f32) as usize;
            order.swap(index, end);
        }
        let quadratics = 1 + (random() * active.saturating_sub(1) as f32) as usize;
        for (index, strand) in self.strands.iter_mut().take(active).enumerate() {
            let strength =
                spread * (0.44 + 0.72 * (order[index] as f32 + 0.8 * random()) / active as f32);
            let sign = if order[index] % 2 == 0 { 1. } else { -1. };
            *strand = Strand {
                degree: if order[index] < quadratics {
                    Degree::Quadratic
                } else {
                    Degree::Cubic
                },
                controls: [sign * strength, sign * strength * (2. * random() - 0.65)],
                width: 0.085 + 0.095 * random(),
                delay: if index == 0 {
                    0.
                } else {
                    (index as f32 + 0.27 * random()) * 0.075
                },
                ..Default::default()
            };
        }
    }
    pub(crate) fn drive(&mut self, drive: &mut [f32; 2], pressed: bool, dt: f32) {
        if self.remaining <= 0. {
            if let Some(dir) = Vec2::from_array(*drive).try_normalize() {
                self.facing = dir;
            }
            if pressed {
                self.begin();
            }
        }
        if self.remaining > 0. && dt > 0. {
            *drive =
                (self.direction * self.config.speed * (self.remaining.min(dt) / dt)).to_array();
        }
    }
    pub fn advance(
        &mut self,
        start: Vec3,
        end: Vec3,
        now: f32,
        dt: f32,
        pose: Option<DashPose<'_>>,
    ) {
        while self
            .marks
            .front()
            .is_some_and(|m| now - m.born >= self.life)
        {
            self.marks.pop_front();
        }
        if self.count == 0 {
            self.remaining = (self.remaining - dt).max(0.);
            return;
        }
        if let Some(pose) = pose {
            // Water ends the post-dash descent. The active burst and the lifetime of
            // samples already emitted belong to the dash itself.
            if pose.contact == DashContact::Water
                && matches!(self.air_trail, AirTrail::Following { .. })
            {
                self.air_trail = AirTrail::Off;
            } else if self.remaining == self.config.duration
                && pose.clips.follow_to_landing
                && pose.contact == DashContact::Air
            {
                self.air_trail = AirTrail::Following {
                    release_time: now - dt + self.config.duration,
                    last_stamp: now - dt,
                    hip: pose.anchor,
                };
            }
            if matches!(self.air_trail, AirTrail::Following { .. })
                && (self.remaining <= 0. || pose.contact == DashContact::Ground)
            {
                self.follow_air_path(start, end, now, dt, pose);
                self.remaining = (self.remaining - dt).max(0.);
                return;
            }
        }
        if self.remaining <= 0. || matches!(self.air_trail, AirTrail::Finished) {
            self.remaining = (self.remaining - dt).max(0.);
            return;
        }
        let age = self.config.duration - self.remaining;
        let active = self.remaining.min(dt);
        let strands = self.count.clamp(1, STRANDS);
        let slices = self.count.div_ceil(strands);
        let direction = (end - start)
            .truncate()
            .try_normalize()
            .unwrap_or(self.direction);
        let normal = Vec3::new(-direction.y, direction.x, 0.);
        loop {
            let next = self.strands[..strands]
                .iter()
                .enumerate()
                .filter_map(|(i, s)| {
                    let samples = self.count / strands + usize::from(i < self.count % strands);
                    s.next(samples).map(|(when, t)| (i, when, t))
                })
                .min_by(|a, b| a.1.total_cmp(&b.1));
            let Some((index, when, t)) = next else { break };
            let birth = when * self.config.duration;
            if birth > age + active + 0.00001 {
                break;
            }
            let offset = (birth - age).clamp(0., active);
            let center = start.lerp(end, offset / active);
            let born = now - dt + offset;
            let slice = self.strands[index].emitted;
            // Sample four silhouettes along the swept path, aligned to the ribbon emissions.
            if let Some(pose) = pose
                && index == 0
                && (slice == 0 || slice * 4 / slices != (slice - 1) * 4 / slices)
            {
                self.record_pose(born, center, pose, pose.clips.dash_frame(t), 0.9);
            }
            let strand = self.strands[index];
            self.strands[index].emitted += 1;
            let attached = pose.is_some();
            let knot = RibbonKnot {
                origin: center + pose.map_or(Vec3::ZERO, |p| p.anchor) - Vec3::Z * 0.005,
                bend: normal * strand.offset(t) * if attached { 0.82 } else { 1. },
                born,
            };
            let width = strand.width * if attached { 0.58 } else { 1. };
            self.ribbon_knot(
                index,
                knot,
                width,
                attached,
                matches!(self.air_trail, AirTrail::Following { .. }),
                false,
            );
        }
        self.remaining = (self.remaining - dt).max(0.);
    }
}
pub(super) fn add_particles(
    scene: &mut Scene,
    elapsed: f32,
    trails: &SparseSet<DashState>,
    ids: &[Uuid],
    particles: &mut Vec<Entity>,
) {
    debug_assert!(particles.is_empty());
    for emitter in &scene.entities {
        let (Some(fx), Some(source)) = (&emitter.emitter, &emitter.visual) else {
            continue;
        };
        if emitter.dash.is_some() || fx.system.is_some() {
            continue;
        }
        for slot in 0..fx.particles {
            let birth = fx.lifetime * f32::from(slot) / f32::from(fx.particles);
            if elapsed < birth {
                continue;
            }
            let age = (elapsed - birth) % fx.lifetime;
            let fraction = 1. - age / fx.lifetime;
            let angle = f32::from(slot) * 2.3999631;
            let mut color = source.color;
            color[3] *= fraction;
            let position = [
                angle.cos() * fx.speed * age,
                angle.sin() * fx.speed * age,
                0.001,
            ];
            let id = ids[particles.len()];
            particles.push(Entity {
                gameplay: Default::default(),
                npc_follow: None,
                npc_guard: None,
                door_sequence: None,
                goal_rule: None,
                pressure_plate: None,
                camera: None,
                parallax: None,
                id,
                name: String::new(),
                parent: Some(emitter.id),
                dash: None,
                light: None,
                water: None,
                audio_volume: None,
                collider: None,
                joint: None,
                animation_set: None,
                animation_asset: None,
                physics_field: None,
                film_grain: false,
                glow: emitter.glow,
                group: false,
                ui: None,
                sound: None,
                emitter: None,
                disc_material: emitter.disc_material,
                scanlines: false,
                transform: Transform {
                    position,
                    ..Default::default()
                },
                draw_layer: emitter.draw_layer,
                visual: Some(Visual {
                    material_program: None,
                    material_asset: None,
                    render_protection: None,
                    animation: None,
                    render_pivot: None,
                    render_trim: None,
                    material: None,
                    bounce_albedo: None,
                    unlit: true,
                    shape: Shape::Sprite,
                    color,
                    region: source.region,
                    flip_x: source.flip_x,
                    flip_y: source.flip_y,
                    pivot: [0.5; 2],
                    sort_order: source.sort_order,
                    blend: source.blend,
                    nine_slice: [0; 4],
                    repeat: [1.; 2],
                    texture: source.texture,
                    viewport_texture: None,
                    size: [source.size[0] * 0.15, source.size[1] * 0.15, 1.],
                }),
                body: None,
                player_controller: None,
                script: None,
                components: Default::default(),
                prefab: None,
            });
        }
    }
    for (handle, trail) in trails.iter() {
        let source = &scene.entities[handle.slot()];
        let (Some(fx), Some(v)) = (&source.emitter, &source.visual) else {
            continue;
        };
        for sample in &trail.marks {
            let age = (elapsed - sample.born).max(0.);
            let lifetime = match sample.trace {
                Trace::Ribbon(_) => fx.lifetime,
                Trace::Pose { .. } => fx.lifetime.min(0.32),
            };
            let fade = 1. - age / lifetime;
            if fade <= 0. {
                continue;
            }
            let mut particle = Entity::empty_with_id(ids[particles.len()], "", [0.; 3]);
            let (size, alpha, texture, flip_x) = match &sample.trace {
                Trace::Pose {
                    transform,
                    texture,
                    flip_x,
                    opacity,
                } => {
                    particle.transform.clone_from(transform);
                    (
                        v.size,
                        opacity * fade * fade.sqrt(),
                        Some(*texture),
                        *flip_x,
                    )
                }
                Trace::Ribbon(mark) => {
                    let start = mark.start.position(elapsed, lifetime, mark.attached);
                    let end = mark.end.position(elapsed, lifetime, mark.attached);
                    let delta = (end - start).truncate();
                    particle.transform.position = ((start + end) * 0.5).to_array();
                    particle.transform.rotation =
                        glam::Quat::from_rotation_z(delta.to_angle()).to_array();
                    particle.disc_material = true;
                    let width = v.size[1] * mark.width * (0.35 + 0.65 * fade);
                    (
                        [
                            (delta.length()
                                * if mark.reaches_foot {
                                    1.03
                                } else if mark.attached {
                                    1.14
                                } else {
                                    1.5
                                })
                            .max(width),
                            width,
                            1.,
                        ],
                        (fade * 2.).min(1.) * fade.sqrt(),
                        None,
                        false,
                    )
                }
            };
            let mut color = match sample.trace {
                Trace::Ribbon(_) => trail.config.ribbon_color.unwrap_or([0., 0., 0., 1.]),
                Trace::Pose { .. } => [0., 0., 0., 1.],
            };
            color[3] *= v.color[3] * alpha;
            particle.visual = Some(Visual {
                material_program: None,
                material_asset: None,
                render_protection: None,
                animation: None,
                render_pivot: None,
                render_trim: None,
                material: None,
                bounce_albedo: None,
                unlit: true,
                shape: Shape::Sprite,
                size,
                color,
                region: texture.and(v.region),
                texture,
                viewport_texture: None,
                flip_x,
                flip_y: v.flip_y,
                // A silhouette sits on the body origin exactly as the sprite it copies.
                pivot: match sample.trace {
                    Trace::Pose { .. } => v.pivot,
                    Trace::Ribbon(_) => [0.5; 2],
                },
                sort_order: 0,
                blend: crate::BlendMode::Alpha,
                nine_slice: [0; 4],
                repeat: [1.; 2],
            });
            particles.push(particle);
        }
    }
    scene.entities.append(particles);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn every_multi_strand_dash_mixes_degrees_and_staggers_real_emissions() {
        for count in 2..=7 {
            let fx = Emitter {
                particles: count,
                ..Default::default()
            };
            let mut trail = DashState::new(Uuid::from_u128(606), Default::default(), Some(&fx), 64);
            let n = usize::from(count).min(STRANDS);
            let mut quadratic_seen = [false; STRANDS];
            let mut cubic_seen = [false; STRANDS];
            for _ in 0..64 {
                trail.reset();
                trail.begin();
                let strands = &trail.strands[..n];
                assert!(strands.iter().any(|s| s.degree == Degree::Quadratic));
                assert!(strands.iter().any(|s| s.degree == Degree::Cubic));
                assert!(strands.windows(2).all(|s| s[0].delay + 0.045 < s[1].delay));
                for (i, strand) in strands.iter().enumerate() {
                    quadratic_seen[i] |= strand.degree == Degree::Quadratic;
                    cubic_seen[i] |= strand.degree == Degree::Cubic;
                    let max_bend = (0..=100)
                        .map(|j| strand.offset(j as f32 / 100.).abs())
                        .fold(0., f32::max);
                    assert!(max_bend < trail.config.speed * trail.config.duration * 0.13);
                }
                let dt = trail.config.duration / 60.;
                let mut now = 0.;
                for _ in 0..60 {
                    trail.advance(Vec3::X * now, Vec3::X * (now + dt), now + dt, dt, None);
                    now += dt;
                }
                assert_eq!(trail.marks.len(), usize::from(count));
                assert!(
                    trail
                        .marks
                        .iter()
                        .zip(trail.marks.iter().skip(1))
                        .all(|(a, b)| a.born <= b.born + 1e-6)
                );
                let first: Vec<_> = trail
                    .marks
                    .iter()
                    .filter(|s| matches!(&s.trace,Trace::Ribbon(m) if m.start.origin==m.end.origin))
                    .map(|s| s.born)
                    .collect();
                assert_eq!(first.len(), n);
                assert!(first.windows(2).all(|t| t[1] - t[0] > dt));
            }
            assert!(quadratic_seen[..n].iter().all(|x| *x) && cubic_seen[..n].iter().all(|x| *x));
        }
    }
    #[test]
    fn settled_ink_keeps_moving_forward_as_the_runner_starts_to_drop() {
        let fx = Emitter::default();
        let mut trail = DashState::new(Uuid::from_u128(7), Default::default(), Some(&fx), 128);
        trail.begin();
        let mut released = Vec3::ZERO;
        for i in 0usize..=24 {
            let t = i as f32 / 60.;
            let falling = i.saturating_sub(13) as f32 / 60.;
            let raw = Vec3::new(
                i.min(13) as f32 * 14. / 60.,
                1. - 12. * falling * falling,
                0.,
            );
            trail.ribbon_knot(
                0,
                RibbonKnot {
                    origin: raw,
                    bend: Vec3::ZERO,
                    born: t,
                },
                0.05,
                true,
                true,
                false,
            );
            let knot = trail.strands[0].last.unwrap();
            assert_eq!(knot.position(t, 1., true), raw);
            let settled = knot.position(t + 0.12, 1., true);
            if i == 13 {
                released = settled;
            }
            if i == 20 {
                assert!(
                    settled.x > released.x + 0.45
                        && settled.x < raw.x
                        && settled.y < released.y - 0.12
                );
            }
        }
    }
    #[test]
    fn release_rounds_a_right_angle_and_finishes_at_the_contact_point() {
        let mut trail = DashState::new(
            Uuid::from_u128(7),
            Default::default(),
            Some(&Emitter::default()),
            64,
        );
        trail.begin();
        let points = [
            [-2., 0., 0.],
            [-1., 0., 0.],
            [0., 0., 0.],
            [0., -1., 0.],
            [0., -2., 0.],
        ];
        for (i, p) in points.iter().enumerate() {
            trail.ribbon_knot(
                0,
                RibbonKnot {
                    origin: (*p).into(),
                    bend: Vec3::ZERO,
                    born: i as f32 / 60.,
                },
                0.04,
                true,
                true,
                i + 1 == points.len(),
            );
        }
        let mut last = None;
        let mut tangent: Option<Vec3> = None;
        for s in &trail.marks {
            let Trace::Ribbon(m) = &s.trace else {
                panic!("expected ribbon");
            };
            if let Some(prev) = last {
                assert_eq!(m.start.origin, prev);
            }
            last = Some(m.end.origin);
            if let Some(dir) = (m.end.origin - m.start.origin).try_normalize() {
                if let Some(prev) = tangent {
                    assert!(dir.dot(prev) > 0.87, "visible corner");
                }
                tangent = Some(dir);
            }
        }
        assert_eq!(last, Some(Vec3::new(0., -2., 0.)));
    }

    #[test]
    fn bezier_control_points_are_fixed_across_frames_and_resample_per_dash() {
        let sample = || {
            DashState::new(
                Uuid::from_u128(7),
                Default::default(),
                Some(&Emitter::default()),
                0,
            )
        };
        let mut a = sample();
        let mut b = sample();
        a.begin();
        b.begin();
        let coefficients = a.strands.map(|s| s.controls);
        assert_eq!(coefficients, b.strands.map(|s| s.controls));
        for (i, strand) in a.strands.iter().enumerate() {
            assert_eq!(strand.offset(0.), 0.);
            assert_eq!(strand.offset(1.), 0.);
            assert_ne!(strand.offset(0.45), 0.);
            if i > 0 {
                assert_ne!(strand.controls, a.strands[i - 1].controls);
            }
        }
        a.drive(&mut [1., 0.], false, 1. / 60.);
        assert_eq!(coefficients, a.strands.map(|s| s.controls));
        a.begin();
        assert_ne!(coefficients, a.strands.map(|s| s.controls));
    }
}
