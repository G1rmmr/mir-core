//! Bounded fixed-tick particle simulation. Authored emitters own a dense array of
//! birth records; position and lifetime curves are evaluated analytically.
use crate::{Emitter, ParticleDraw, ParticleShape2D};
use glam::Vec2;
use uuid::Uuid;

#[derive(Clone, Copy, Debug)]
struct Birth {
    tick: u64,
    serial: u64,
    origin: [f32; 2],
    velocity: [f32; 2],
}

pub(super) struct ParticlePool {
    owner: Uuid,
    tick: u64,
    serial: u64,
    lifetime_ticks: f32,
    births: Vec<Birth>,
}
impl ParticlePool {
    pub(super) fn new(owner: Uuid, emitter: &Emitter) -> Self {
        Self {
            owner,
            tick: 0,
            serial: 0,
            lifetime_ticks: emitter.lifetime * 60.,
            births: Vec::with_capacity(usize::from(emitter.system.as_ref().unwrap().capacity)),
        }
    }

    pub(super) fn reset(&mut self) {
        self.tick = 0;
        self.serial = 0;
        self.births.clear();
    }

    pub(super) fn advance(&mut self, emitter: &Emitter, game_ticks: u32) {
        let system = emitter.system.as_ref().unwrap();
        for _ in 0..game_ticks {
            self.tick += 1;
            let tick = self.tick;
            let life = self.lifetime_ticks;
            self.births
                .retain(|birth| ((tick - birth.tick) as f32) < life);
            // Integer rate accumulation avoids fractional error and frame-rate dependence.
            let rate = u64::from(system.rate);
            let mut births = ((tick as u128 * rate as u128) / 60
                - ((tick - 1) as u128 * rate as u128) / 60) as usize;
            if let Ok(index) = system
                .bursts
                .binary_search_by_key(&tick, |burst| u64::from(burst.tick))
            {
                births += usize::from(system.bursts[index].count);
            }
            let admitted = births.min(usize::from(system.capacity) - self.births.len());
            for n in 0..admitted {
                let serial = self.serial.wrapping_add(n as u64);
                let seed =
                    self.owner.as_u128() as u64 ^ (self.owner.as_u128() >> 64) as u64 ^ mix(serial);
                let a = random(seed);
                let b = random(seed ^ 0xf2e5_96af_482c_5301);
                let c = random(seed ^ 0x78a3_a21e_dff9_bbb9);
                let angle = std::f32::consts::TAU * a;
                let origin = match system.shape {
                    ParticleShape2D::Point => Vec2::ZERO,
                    ParticleShape2D::Disk { radius } => {
                        Vec2::new(angle.cos(), angle.sin()) * (b.sqrt() * radius)
                    }
                    ParticleShape2D::Rectangle { half_extents } => {
                        Vec2::new(2. * a - 1., 2. * b - 1.) * Vec2::from_array(half_extents)
                    }
                };
                let velocity_angle = std::f32::consts::TAU * c;
                self.births.push(Birth {
                    tick,
                    serial,
                    origin: origin.to_array(),
                    velocity: (Vec2::new(velocity_angle.cos(), velocity_angle.sin())
                        * emitter.speed)
                        .to_array(),
                });
            }
            // Even dropped births consume a serial so a fixed seed has a stable stream.
            self.serial = self.serial.wrapping_add(births as u64);
        }
    }

    pub(super) fn present(&self, emitter: &Emitter, out: &mut Vec<ParticleDraw>) {
        let system = emitter.system.as_ref().unwrap();
        for birth in &self.births {
            let ticks = (self.tick - birth.tick) as f32;
            let age = ticks / self.lifetime_ticks;
            let seconds = ticks / 60.;
            let offset = Vec2::from_array(birth.origin)
                + Vec2::from_array(birth.velocity) * seconds
                + Vec2::from_array(system.gravity) * (0.5 * seconds * seconds);
            let size = sample(
                &system.size_curve,
                age,
                |key| (key.age, key.value),
                |a, b, t| a + (b - a) * t,
            );
            let color = sample(
                &system.color_curve,
                age,
                |key| (key.age, key.value),
                |a, b, t| std::array::from_fn(|i| a[i] + (b[i] - a[i]) * t),
            );
            out.push(ParticleDraw {
                owner: self.owner,
                offset: offset.to_array(),
                size,
                color,
            });
        }
    }

    pub(super) fn hash(&self, out: &mut impl std::io::Write) -> Result<(), serde_json::Error> {
        // Birth identities determine all presentation values. Hash these integers rather
        // than libm's platform-dependent final bits of sin/cos on presentation-only data.
        serde_json::to_writer(
            &mut *out,
            &(self.owner, self.tick, self.serial, self.births.len()),
        )?;
        for birth in &self.births {
            serde_json::to_writer(&mut *out, &(birth.tick, birth.serial))?;
        }
        Ok(())
    }
}

fn sample<K, V: Copy>(
    keys: &[K],
    age: f32,
    get: impl Fn(&K) -> (f32, V),
    lerp: impl Fn(V, V, f32) -> V,
) -> V {
    for pair in keys.windows(2) {
        let (start, a) = get(&pair[0]);
        let (end, b) = get(&pair[1]);
        if age <= end {
            return lerp(a, b, ((age - start) / (end - start)).clamp(0., 1.));
        }
    }
    get(keys.last().unwrap()).1
}

fn mix(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    x ^ (x >> 31)
}
fn random(seed: u64) -> f32 {
    (mix(seed) >> 40) as f32 / 16_777_216.
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ParticleBurst, ParticleSizeKey, ParticleSystem2D};

    #[test]
    fn analytic_births_expire_reuse_storage_and_replay() {
        let emitter = Emitter {
            lifetime: 1.,
            speed: 0.,
            system: Some(ParticleSystem2D {
                capacity: 4,
                rate: 0,
                bursts: vec![
                    ParticleBurst { tick: 1, count: 6 },
                    ParticleBurst { tick: 61, count: 2 },
                ],
                gravity: [0., -8.],
                size_curve: vec![
                    ParticleSizeKey { age: 0., value: 1. },
                    ParticleSizeKey { age: 1., value: 3. },
                ],
                shape: ParticleShape2D::Point,
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut a = ParticlePool::new(Uuid::from_u128(73), &emitter);
        let mut b = ParticlePool::new(Uuid::from_u128(73), &emitter);
        let pointer = a.births.as_ptr();
        a.advance(&emitter, 31);
        for _ in 0..31 {
            b.advance(&emitter, 1);
        }
        let mut drawn = Vec::with_capacity(4);
        let mut replay = Vec::with_capacity(4);
        a.present(&emitter, &mut drawn);
        b.present(&emitter, &mut replay);
        assert_eq!(drawn, replay);
        assert_eq!(drawn.len(), 4);
        for particle in &drawn {
            assert_eq!(particle.offset, [0., -1.]);
            assert_eq!(particle.size, 2.);
            assert_eq!(particle.color, [1., 1., 1., 0.5]);
        }
        a.advance(&emitter, 30);
        drawn.clear();
        a.present(&emitter, &mut drawn);
        assert_eq!(drawn.len(), 2);
        assert_eq!(a.births.as_ptr(), pointer);
        assert_eq!(drawn[0].offset, [0.; 2]);
        a.reset();
        a.advance(&emitter, 31);
        drawn.clear();
        a.present(&emitter, &mut drawn);
        assert_eq!(drawn, replay);
    }

    #[test]
    fn rate_and_shapes_are_bounded_and_deterministic() {
        for shape in [
            ParticleShape2D::Disk { radius: 2. },
            ParticleShape2D::Rectangle {
                half_extents: [2., 1.],
            },
        ] {
            let emitter = Emitter {
                speed: 0.,
                system: Some(ParticleSystem2D {
                    capacity: 32,
                    rate: 30,
                    shape,
                    ..Default::default()
                }),
                ..Default::default()
            };
            let mut pool = ParticlePool::new(Uuid::from_u128(17), &emitter);
            pool.advance(&emitter, 60);
            let mut output = Vec::new();
            pool.present(&emitter, &mut output);
            assert_eq!(output.len(), 30);
            assert!(output.iter().all(|p| match shape {
                ParticleShape2D::Disk { radius } => Vec2::from_array(p.offset).length() <= radius,
                ParticleShape2D::Rectangle { half_extents } =>
                    p.offset[0].abs() <= half_extents[0] && p.offset[1].abs() <= half_extents[1],
                ParticleShape2D::Point => false,
            }));
        }
    }
}
