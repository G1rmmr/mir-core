//! One measured v2 scene exercises query geometry, sensor/goal timing and solver contacts.
use super::{Body, BodyKind, Entity, GamePackage, Input, Project, Replay, Runtime};
use mir_engine::{
    Collider2D, ColliderShape, GoalRule, PhysicsVersion,
    gameplay::Sensor,
    runtime::{QueryHit, QueryShape, events::Event},
};
use uuid::Uuid;

const BALL: Uuid = Uuid::from_u128(0x5101);
const GATE: Uuid = Uuid::from_u128(0x5102);
const WALL: Uuid = Uuid::from_u128(0x5103);
const RAILS: Uuid = Uuid::from_u128(0x5104);
const FAR: Uuid = Uuid::from_u128(0x5105);
const BEAM: Uuid = Uuid::from_u128(0x5106);
const FAST: Uuid = Uuid::from_u128(0x5107);
// Stop before the returning ball enters the goal sensor a second time.
const TICKS: usize = 64;

pub(super) fn fixture() -> Result<(GamePackage, Vec<Replay>), Box<dyn std::error::Error>> {
    let mut project = Project::new("Physics v2 queries".into(), "empty")?;
    project.settings.two_dimensional = true;
    project.settings.physics.version = PhysicsVersion::V2;
    let fixed = |id, name: &str, x, y, size| {
        let mut e = Entity::sprite(name, [x, y, 0.], size, [1.; 4]);
        e.id = id;
        e.body = Some(Body {
            kind: BodyKind::Static,
            ..Default::default()
        });
        e
    };
    let mut ball = Entity::sprite("Ball", [0.; 3], [0.5, 0.5, 1.], [1.; 4]);
    ball.id = BALL;
    ball.body = Some(Body {
        gravity: 0.,
        mass: Some(2.),
        initial_velocity: [6., 0.],
        restitution: 1.,
        ..Default::default()
    });
    ball.collider = Some(Collider2D {
        shapes: vec![ColliderShape::Circle {
            radius: 0.25,
            offset: [0.; 2],
        }],
        ..Default::default()
    });
    ball.gameplay.report_contacts = true;
    ball.set_goal_rule(Some(GoalRule {
        target: GATE,
        victory_label: None,
    }));

    // The ball starts inside the visual and the legacy sensor box. It passes
    // between the two mirrored rails at x=2 before reaching the disk at x=4.
    let rails = || {
        [-1., 1.]
            .map(|y| ColliderShape::Box {
                offset: [1., y],
                size: [1.; 2],
                angle: 0.,
            })
            .to_vec()
    };
    let mut gate = fixed(GATE, "Goal sensor", 3., 0., [6., 4., 1.]);
    gate.transform.scale[0] = -1.;
    gate.gameplay.sensor = Some(Sensor {
        size: [6., 4.],
        mask: 1,
    });
    let mut parts = rails();
    parts.push(ColliderShape::Circle {
        radius: 0.5,
        offset: [-1., 0.],
    });
    gate.collider = Some(Collider2D {
        sensor: true,
        shapes: parts,
        ..Default::default()
    });
    let wall = fixed(WALL, "Wall", 6.5, 0., [1., 2., 1.]);

    // A second lane has solid rails centered at (3,7) and (3,9).
    // Store the farther target first to catch iteration-order raycasts.
    let mut far = fixed(FAR, "Far", 6.5, 9., [1.; 3]);
    let mut solid = fixed(RAILS, "Rails", 4., 8., [4., 4., 1.]);
    solid.transform.scale[0] = -1.;
    solid.collider = Some(Collider2D {
        shapes: rails(),
        ..Default::default()
    });
    solid.gameplay.layer = 1;
    far.gameplay.layer = 1;

    // A standalone gameplay sensor has no body. Neither endpoint of
    // the first step (x=0 to x=2) overlaps the thin beam at x=1.
    let mut beam = Entity::sprite("Beam", [1., -4., 0.], [0.08, 1., 1.], [1.; 4]);
    beam.id = BEAM;
    beam.gameplay.sensor = Some(Sensor {
        size: [0.08, 1.],
        mask: 1 << 2,
    });
    let mut fast = Entity::sprite("Fast ball", [0., -4., 0.], [0.25, 0.25, 1.], [1.; 4]);
    fast.id = FAST;
    fast.gameplay.layer = 2;
    fast.body = Some(Body {
        gravity: 0.,
        mass: Some(2.),
        initial_velocity: [120., 0.],
        ..Default::default()
    });
    fast.collider = Some(Collider2D {
        shapes: vec![ColliderShape::Circle {
            radius: 0.125,
            offset: [0.; 2],
        }],
        ..Default::default()
    });
    project
        .scene
        .entities
        .extend([far, solid, wall, gate, ball, beam, fast]);
    Ok((
        GamePackage::new(project),
        vec![Replay {
            ticks: TICKS,
            input: Input::default(),
        }],
    ))
}

fn close(a: [f32; 2], b: [f32; 2]) -> bool {
    (a[0] - b[0]).abs() < 0.002 && (a[1] - b[1]).abs() < 0.002
}

fn left_face(hit: Option<QueryHit>, entity: Uuid, point: [f32; 2], fraction: f32) -> bool {
    hit.is_some_and(|h| {
        h.entity == entity
            && close(h.point, point)
            && close(h.normal, [-1., 0.])
            && (h.fraction - fraction).abs() < 0.001
    })
}

/// Called *inside* the allocator guard, before the first tick and every later tick.
pub(super) fn query(world: &Runtime) -> Result<(), &'static str> {
    let (from, to, mask, any) = ([0., 9.], [8., 9.], 1 << 1, Uuid::nil());
    let disk = QueryShape::Circle { radius: 0.25 };
    if !left_face(
        world.raycast_hit(from, to, mask, any),
        RAILS,
        [2.5, 9.],
        2.5 / 8.,
    ) || !left_face(
        world.raycast_hit(from, to, mask, RAILS),
        FAR,
        [6., 9.],
        0.75,
    ) || world.raycast_hit(from, to, 1, any).is_some()
    {
        return Err("Wrong ray target, geometry, ignore or layer filter");
    }
    if !left_face(
        world.shape_cast(disk, from, to, mask, any),
        RAILS,
        [2.5, 9.],
        2.25 / 8.,
    ) || !left_face(
        world.overlap_shape(disk, [2.375, 7.], mask, any),
        RAILS,
        [2.5, 7.],
        0.,
    ) {
        return Err("Circle cast or overlap missed the reflected rail surface");
    }
    let mut hits = [QueryHit::default(); mir_engine::runtime::MAX_OVERLAPS];
    if world.overlap_shape_into(disk, [2.375, 7.], mask, any, &mut hits) != (1, false)
        || hits[0].entity != RAILS
    {
        return Err("Wrong distinct overlap result");
    }
    let (start, end) = ([0., 8.], [5., 8.]);
    let bar = |angle| QueryShape::Box {
        half_extents: [0.6, 0.125],
        angle,
    };
    if world.raycast_hit(start, end, mask, any).is_some()
        || world.shape_cast(bar(0.), start, end, mask, any).is_some()
        || world.overlap_shape(bar(0.), [3., 8.], mask, any).is_some()
        || !world
            .shape_cast(bar(90.), start, end, mask, any)
            .is_some_and(|h| h.entity == RAILS && (h.fraction - 2.375 / 5.).abs() < 0.001)
    {
        return Err("The gap must admit the horizontal bar but stop the upright one");
    }
    let [x, _] = world
        .entity_position_2d(BALL)
        .ok_or("Missing moving ball")?;
    let ray = |ignore| world.raycast_hit([-1., 0.], [7., 0.], u32::MAX, ignore);
    if !left_face(ray(any), BALL, [x - 0.25, 0.], (x + 0.75) / 8.)
        || !left_face(ray(BALL), WALL, [6., 0.], 7. / 8.)
    {
        return Err("Ray hit a stale ball pose or a non-solid sensor");
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct Probe {
    impact: Option<usize>,
    separated: bool,
}

impl Probe {
    /// Read back the simulation outside the allocator guard.
    pub(super) fn observe(&mut self, world: &Runtime, tick: usize) -> Result<(), String> {
        let p = world.entity_position_2d(BALL).ok_or("Missing ball")?;
        if tick <= 55 && !close(p, [tick as f32 * 0.1, 0.]) {
            return Err(format!("Sensor blocked the ball at tick {tick}: {p:?}"));
        }
        if tick <= 2 {
            let fast = world.entity_position_2d(FAST).ok_or("Missing fast ball")?;
            if !close(fast, [2. * tick as f32, -4.]) {
                return Err(format!(
                    "Beam blocked the fast ball at tick {tick}: {fast:?}"
                ));
            }
        }
        // Require enter then exit on tick one. The catch-all below rejects
        // out-of-order events and any delayed or repeated notification.
        let mut crossings = 0;
        // 0.1 units per tick, combined radii 0.75. The overlap interval
        // is 3.25..=4.75, with no sample exactly on either boundary.
        let mut sensors = 0;
        let mut goals = 0;
        for event in world.events.current() {
            match *event {
                Event::Sensor {
                    sensor,
                    entity,
                    entered,
                } if sensor == BEAM
                    && entity == FAST
                    && tick == 1
                    && entered == (crossings == 0) =>
                {
                    crossings += 1;
                }
                Event::Sensor {
                    sensor,
                    entity,
                    entered,
                } if sensor == GATE && entity == BALL && entered == (tick == 33) => sensors += 1,
                Event::GoalReached { player, goal } if player == BALL && goal == GATE => goals += 1,
                Event::Collision {
                    entities,
                    entered: true,
                    contact: Some(hit),
                } if entities == [BALL, WALL]
                    && self.impact.is_none()
                    && (57..=60).contains(&tick)
                    && (hit.point[0] - 6.).abs() < 0.1
                    && hit.point[1].abs() < 0.02
                    && close(hit.normal, [1., 0.])
                    && hit.impulse.is_finite()
                    && hit.impulse > 0. =>
                {
                    self.impact = Some(tick);
                }
                Event::Collision {
                    entities,
                    entered: false,
                    contact: None,
                } if entities == [BALL, WALL]
                    && self.impact.is_some_and(|t| t < tick)
                    && !self.separated =>
                {
                    self.separated = true;
                }
                Event::Sensor { .. } | Event::GoalReached { .. } | Event::Collision { .. } => {
                    return Err(format!("Unexpected event at tick {tick}: {event:?}"));
                }
                _ => {}
            }
        }
        if tick == 1 && crossings != 2 {
            return Err(format!(
                "Expected beam entry and exit in tick one, got {crossings} events"
            ));
        }
        if sensors != usize::from(matches!(tick, 33 | 48)) || goals != usize::from(tick == 33) {
            return Err(format!(
                "Tick {tick} at {p:?}: {sensors} sensor events, {goals} goals"
            ));
        }
        Ok(())
    }

    pub(super) fn finish(self, world: &Runtime, ticks: usize) -> Result<(), String> {
        let p = world.entity_position_2d(BALL).ok_or("Missing ball")?;
        if ticks != TICKS
            || !self.separated
            || !(4.9..5.4).contains(&p[0])
            || !world.diagnostics.is_empty()
        {
            return Err(format!(
                "Expected a rebound and separation, got {p:?} after {ticks} ticks, impact {:?}, diagnostics {:?}",
                self.impact,
                world.diagnostics.first()
            ));
        }
        println!(
            "queries: mirrored hits and gap misses, beam enter then exit at 1, goal and sensor entry at 33, exit at 48, wall impact and separation"
        );
        Ok(())
    }
}
