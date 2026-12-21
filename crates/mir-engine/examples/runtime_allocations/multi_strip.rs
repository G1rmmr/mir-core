//! Dense polyline contacts which start apart, land together, separate, and land again.
use super::{Body, BodyKind, Entity, GamePackage, Input, Project, Replay, Runtime};
use mir_engine::{Collider2D, ColliderShape, PhysicsVersion, runtime::events::Event};
use uuid::Uuid;

const SEGMENTS: usize = 255;
const HALF_STRIP: f32 = SEGMENTS as f32 / 64.;
const TICKS: usize = 360;
const KICK: usize = 120;

#[derive(Clone, Copy)]
pub(super) enum Layout {
    Two,
    Four,
    Bridge,
}

impl Layout {
    pub(super) fn from_flag(flag: &std::ffi::OsStr) -> Option<Self> {
        match flag.to_str()? {
            "--collider-two-strips-fixture" => Some(Self::Two),
            "--collider-four-strips-fixture" => Some(Self::Four),
            "--collider-bridge-strips-fixture" => Some(Self::Bridge),
            _ => None,
        }
    }

    fn strips(self) -> usize {
        match self {
            Self::Two | Self::Bridge => 2,
            Self::Four => 4,
        }
    }

    fn planks(self) -> usize {
        match self {
            Self::Bridge => 1,
            _ => self.strips(),
        }
    }

    fn strip_center(self, index: usize) -> f32 {
        let spacing = match self {
            Self::Bridge => 8.125,
            _ => 16.,
        };
        index as f32 * spacing
    }

    fn plank_center(self, index: usize) -> f32 {
        match self {
            Self::Bridge => self.strip_center(1) * 0.5,
            _ => self.strip_center(index),
        }
    }

    fn plank_width(self) -> f32 {
        match self {
            Self::Bridge => 16.,
            _ => 7.875,
        }
    }

    fn plank_on_strip(self, index: usize) -> usize {
        match self {
            Self::Bridge => 0,
            _ => index,
        }
    }
}

fn strip_id(index: usize) -> Uuid {
    Uuid::from_u128(0x5a00 + index as u128)
}

fn plank_id(index: usize) -> Uuid {
    Uuid::from_u128(0x5b00 + index as u128)
}

pub(super) fn fixture(
    layout: Layout,
) -> Result<(GamePackage, Vec<Replay>), Box<dyn std::error::Error>> {
    let mut project = Project::new("Simultaneous long polyline contacts".into(), "empty")?;
    project.settings.two_dimensional = true;
    project.settings.physics.version = PhysicsVersion::V2;
    project.id = Uuid::from_u128(0x5c00);
    project.scene.id = Uuid::from_u128(0x5c01);
    for index in 0..layout.strips() {
        let mut strip = Entity::sprite(
            "Dense strip",
            [layout.strip_center(index), 0., 0.],
            [1.; 3],
            [1.; 4],
        );
        strip.id = strip_id(index);
        strip.body = Some(Body {
            kind: BodyKind::Static,
            ..Default::default()
        });
        strip.collider = Some(Collider2D {
            shapes: vec![ColliderShape::Polyline {
                points: (0..=SEGMENTS)
                    .map(|i| [i as f32 / 32. - HALF_STRIP, 0.])
                    .collect(),
                closed: false,
            }],
            ..Default::default()
        });
        strip.gameplay.report_contacts = true;
        project.scene.entities.push(strip);
    }
    for index in 0..layout.planks() {
        let mut plank = Entity::sprite(
            "Wide plank",
            [layout.plank_center(index), 1., 0.],
            [1.; 3],
            [1.; 4],
        );
        plank.id = plank_id(index);
        plank.body = Some(Body {
            kind: BodyKind::Dynamic,
            mass: Some(1.),
            lock_rotation: true,
            ..Default::default()
        });
        plank.collider = Some(Collider2D {
            shapes: vec![ColliderShape::Box {
                size: [layout.plank_width(), 0.5],
                offset: [0.; 2],
                angle: 0.,
            }],
            ..Default::default()
        });
        project.scene.entities.push(plank);
    }
    project.validate()?;
    Ok((
        GamePackage::new(project),
        vec![Replay {
            ticks: TICKS,
            input: Input::default(),
        }],
    ))
}

pub(super) struct Probe {
    layout: Layout,
    entered_before: u8,
    exited_after: u8,
    entered_after: u8,
}

impl Probe {
    pub(super) fn new(layout: Layout) -> Self {
        Self {
            layout,
            entered_before: 0,
            exited_after: 0,
            entered_after: 0,
        }
    }

    // This kick uses the ordinary pre-tick impulse path inside the allocation audit.
    pub(super) fn before_step(&self, world: &mut Runtime, tick: usize) -> Result<(), &'static str> {
        if tick == KICK {
            for index in 0..self.layout.planks() {
                if !world.apply_impulse(plank_id(index), [0., 5.]) {
                    return Err("Impulse rejected for a wide plank in the long-strip fixture");
                }
            }
        }
        Ok(())
    }

    pub(super) fn observe(&mut self, world: &Runtime, tick: usize) {
        for event in world.events.current() {
            if let Event::Collision {
                entities, entered, ..
            } = event
            {
                for index in 0..self.layout.strips() {
                    if entities.contains(&strip_id(index))
                        && entities.contains(&plank_id(self.layout.plank_on_strip(index)))
                    {
                        let bit = 1 << index;
                        if tick < KICK && *entered {
                            self.entered_before |= bit;
                        } else if tick >= KICK && !*entered {
                            self.exited_after |= bit;
                        } else if self.exited_after & bit != 0 && *entered {
                            self.entered_after |= bit;
                        }
                    }
                }
            }
        }
    }

    pub(super) fn finish(&self, world: &Runtime, ticks: usize) -> Result<(), String> {
        let expected = (1 << self.layout.strips()) - 1;
        if ticks != TICKS
            || self.entered_before != expected
            || self.exited_after != expected
            || self.entered_after != expected
            || !world.diagnostics.is_empty()
        {
            return Err(format!(
                "Long strips: {ticks} ticks, first contact {:04b}, exit {:04b}, reentry {:04b}, diagnostics {:?}",
                self.entered_before, self.exited_after, self.entered_after, world.diagnostics
            ));
        }
        for index in 0..self.layout.planks() {
            let [x, y] = world
                .entity_position_2d(plank_id(index))
                .ok_or_else(|| format!("Missing wide plank {index}"))?;
            if (x - self.layout.plank_center(index)).abs() >= 0.1 || (y - 0.25).abs() >= 0.03 {
                return Err(format!("Wide plank {index} missed the strip: {x}, {y}"));
            }
        }
        println!(
            "Long strips: {} segments, {} planks, every expected strip contacted, left, and contacted again",
            self.layout.strips() * SEGMENTS,
            self.layout.planks()
        );
        Ok(())
    }
}
