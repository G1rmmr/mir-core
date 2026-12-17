//! Exercise both the editor's unsaved Play build and a game compiled from saved files.
use mir_editor_core::{Edit, Transaction};
use mir_engine::{
    Body, BodyKind, Collider2D, ColliderShape, Entity, GoalRule, PhysicsVersion,
    PlayerController2D, Project,
    gameplay::Sensor,
    package::GamePackage,
    runtime::{Input, QueryShape, Runtime, checkpoint, events::Event},
};
use mir_project::{
    compiler::{Entry, PackagePlan, compile_saved_project},
    project::ProjectSession,
};
use uuid::Uuid;

const SPEED: f32 = 3.75; // One sixteenth of a unit per tick.
const PUCK: Uuid = Uuid::from_u128(1);
const WALL: Uuid = Uuid::from_u128(2);
const GATE: Uuid = Uuid::from_u128(3);
const GOAL: Uuid = Uuid::from_u128(4);
const PLAYER: Uuid = Uuid::from_u128(5);

fn circle(radius: f32, x: f32) -> ColliderShape {
    ColliderShape::Circle {
        radius,
        offset: [x, 0.],
    }
}

fn scene_edits() -> Vec<Edit> {
    let sprite = |id, name: &str, x, y, kind| {
        let mut e = Entity::sprite(name, [x, y, 0.], [1.; 3], [1.; 4]);
        e.id = id;
        e.body = Some(Body {
            kind,
            gravity: 0.,
            ..Default::default()
        });
        e
    };

    // Lower lane. The visual and sensor rectangles cover a gap between the
    // actual circles. After reflection their centres are at -0.625 and 0.875.
    let mut gate = sprite(GATE, "Gate", 0., 0., BodyKind::Static);
    gate.transform.scale[0] = -1.;
    gate.visual.as_mut().unwrap().size[0] = 6.;
    gate.gameplay.sensor = Some(Sensor {
        size: [6., 1.],
        mask: 1 << 1,
    });
    gate.collider = Some(Collider2D {
        sensor: true,
        shapes: vec![circle(0.26, 0.625), circle(0.26, -0.875)],
        ..Default::default()
    });
    let mut puck = sprite(PUCK, "Puck", -2., 0., BodyKind::Dynamic);
    puck.gameplay.layer = 1;
    puck.gameplay.report_contacts = true;
    puck.body.as_mut().unwrap().initial_velocity = [SPEED, 0.];
    puck.collider = Some(Collider2D {
        shapes: vec![circle(0.125, 0.)],
        ..Default::default()
    });
    let mut wall = sprite(WALL, "Wall", 2.5, 0., BodyKind::Static);
    wall.collider = Some(Collider2D::boxed([0.5, 2.]));

    // Upper lane. At tick 80 the two circular bounds overlap but their
    // centres are still sqrt(0.5² + 0.54²) > 0.6 units apart.
    let mut goal = sprite(GOAL, "Finish", 3.5, 4.54, BodyKind::Static);
    goal.collider = Some(Collider2D {
        sensor: true,
        shapes: vec![circle(0.3, 0.)],
        ..Default::default()
    });
    let mut player = sprite(PLAYER, "Runner", -2., 4., BodyKind::Dynamic);
    player.collider = Some(Collider2D {
        shapes: vec![circle(0.3, 0.)],
        ..Default::default()
    });
    player.player_controller = Some(PlayerController2D {
        speed: SPEED,
        ..Default::default()
    });
    player.goal_rule = Some(GoalRule {
        target: GOAL,
        victory_label: None,
    });

    let mut operations = vec![Edit::SetPhysicsVersion {
        version: PhysicsVersion::V2,
    }];
    operations.extend([gate, puck, wall, goal, player].map(|entity| Edit::Create { entity }));
    operations
}

fn check_queries(world: &Runtime) {
    // Exclude the puck's layer. Both casts cross the non-blocking gate.
    let probe = QueryShape::Circle { radius: 0.25 };
    let from = [-3., 0.];
    let to = [3., 0.];
    let ray = world.raycast_hit(from, to, 1, Uuid::nil()).unwrap();
    let sweep = world.shape_cast(probe, from, to, 1, Uuid::nil()).unwrap();
    for (hit, distance) in [(ray, 5.25), (sweep, 5.)] {
        assert_eq!(hit.entity, WALL);
        assert!((hit.fraction * 6. - distance).abs() < 0.002);
        assert!((hit.point[0] - 2.25).abs() < 0.002 && hit.point[1].abs() < 0.002);
        assert!(hit.normal[0] < -0.999 && hit.normal[1].abs() < 0.002);
    }
    assert!(
        world
            .overlap_shape(probe, [1.9, 0.], 1, Uuid::nil())
            .is_none()
    );
    let overlap = world
        .overlap_shape(probe, [2.1, 0.], 1, Uuid::nil())
        .unwrap();
    assert_eq!(overlap.entity, WALL);
}

#[test]
fn physics_queries_and_events_match_editor_play_after_save_and_export() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("Two lanes");
    let mut project = Project::new("Two lanes".into(), "empty").unwrap();
    project.settings.two_dimensional = true;
    let mut session = ProjectSession::create(&root, project).unwrap();
    session
        .apply_transaction(&Transaction {
            request_id: Uuid::new_v4(),
            project_id: session.editor.project.id,
            base_revision: session.editor.revision,
            label: "Add the sensor and finish lanes".into(),
            operations: scene_edits(),
        })
        .unwrap();
    let (preview, _) = PackagePlan::new(&session.editor.project, Entry::Play)
        .unwrap()
        .build(&session.root)
        .unwrap();
    let mut play = Runtime::from_current_scene(&preview.project).unwrap();
    session.save().unwrap();
    drop(session); // The compiler reopens the project under its own lock.

    let output = temp.path().join("game.json");
    compile_saved_project(&root, &output).unwrap();
    let package = GamePackage::from_json(&std::fs::read(output).unwrap()).unwrap();
    let mut game = Runtime::new(&package.project).unwrap();
    check_queries(&play);
    check_queries(&game);

    let mut gate_edges = Vec::new();
    let mut finish_edges = Vec::new();
    let mut wins = Vec::new();
    let mut impacts = Vec::new();
    for tick in 1..=104 {
        let input = Input {
            move_x: 1.,
            ..Default::default()
        };
        play.step(1. / 60., input.clone());
        game.step(1. / 60., input);
        assert_eq!(play.events.current(), game.events.current(), "tick {tick}");
        assert_eq!(play.player_outcome(PLAYER), game.player_outcome(PLAYER));
        assert_eq!(play.entity_position_2d(PUCK), game.entity_position_2d(PUCK));

        let ([x, y], reached) = play.player_outcome(PLAYER).unwrap();
        let propelled = -2. + tick as f32 / 16.;
        assert!((x - propelled).abs() < 0.001 && (y - 4.).abs() < 0.001);
        assert_eq!(reached, tick >= 84, "tick {tick}, runner at {x}");
        let [px, py] = play.entity_position_2d(PUCK).unwrap();
        assert!(
            (px - propelled.min(2.125)).abs() < 0.01 && py.abs() < 0.001,
            "tick {tick}, puck at {px}, {py}"
        );

        for &event in play.events.current() {
            match event {
                Event::Sensor {
                    sensor,
                    entity,
                    entered,
                } if (sensor, entity) == (GATE, PUCK) => gate_edges.push((tick, entered)),
                Event::Sensor {
                    sensor,
                    entity,
                    entered,
                } if (sensor, entity) == (GOAL, PLAYER) => finish_edges.push((tick, entered)),
                Event::GoalReached { player, goal } if (player, goal) == (PLAYER, GOAL) => {
                    wins.push(tick)
                }
                Event::Collision {
                    entities,
                    entered: true,
                    contact: Some(hit),
                } if entities == [PUCK, WALL] => {
                    assert!((hit.point[0] - 2.25).abs() < 0.01 && hit.point[1].abs() < 0.01);
                    assert!(hit.normal[0] > 0.999 && hit.normal[1].abs() < 0.002);
                    assert!(hit.impulse.is_finite() && hit.impulse > 0.);
                    impacts.push(tick);
                }
                Event::Sensor { .. } | Event::Collision { .. } | Event::GoalReached { .. } => {
                    panic!("unexpected physics event at tick {tick}: {event:?}")
                }
                _ => {}
            }
        }
    }
    assert_eq!(
        gate_edges,
        [(16, true), (29, false), (40, true), (53, false)]
    );
    assert!(
        matches!(impacts.as_slice(), [66 | 67]),
        "wall impacts: {impacts:?}"
    );
    assert_eq!(finish_edges, [(84, true), (93, false)]);
    assert_eq!(wins, [84]);
    assert!(play.diagnostics.is_empty() && game.diagnostics.is_empty());
    assert_eq!(
        checkpoint::state_hash(&play).unwrap(),
        checkpoint::state_hash(&game).unwrap()
    );
}
