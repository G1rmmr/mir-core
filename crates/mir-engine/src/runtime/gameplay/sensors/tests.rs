use super::*;
use crate::{
    Body, BodyKind, Collider2D, ColliderShape, GoalRule, PhysicsVersion, PlayerController2D,
    Project,
    gameplay::Sensor,
    runtime::{Input, events::Event},
};

const DT: f32 = 1. / 60.;

fn room() -> Project {
    let mut level = Project::new("Sensor test".into(), "empty").unwrap();
    level.settings.two_dimensional = true;
    level.settings.physics.version = PhysicsVersion::V2;
    level
}

fn sprite(name: &str, x: f32) -> Entity {
    Entity::sprite(name, [x, 0., 0.], [0.1, 0.1, 1.], [1.; 4])
}

fn edges(rt: &Runtime, id: Uuid) -> Vec<(Uuid, bool)> {
    rt.events
        .current()
        .iter()
        .filter_map(|ev| match ev {
            Event::Sensor {
                sensor,
                entity,
                entered,
            } if *sensor == id => Some((*entity, *entered)),
            _ => None,
        })
        .collect()
}

#[test]
fn bodyless_controller_and_pooled_sprite_cross_between_samples_without_repeating() {
    let mut p = room();
    let mut line = sprite("Line", 0.);
    line.gameplay.sensor = Some(Sensor {
        size: [0.2, 1.],
        mask: 2,
    });
    let mut actor = sprite("Controller", -1.);
    actor.gameplay.layer = 1;
    actor.player_controller = Some(PlayerController2D {
        speed: 120.,
        ..Default::default()
    });
    actor.goal_rule = Some(GoalRule {
        target: line.id,
        victory_label: None,
    });
    let mut template = sprite("Pooled", 10.);
    template.gameplay.layer = 1;
    template.gameplay.spawn_capacity = 1;
    let (sensor, player, prototype) = (line.id, actor.id, template.id);
    p.scene.entities.extend([line, actor, template]);
    let mut rt = Runtime::new(&p).unwrap();
    for _ in 0..2 {
        let spawned = rt
            .gameplay
            .spawn(prototype, [1., 0.], [-120., 0.], &rt.authored, &mut rt.events)
            .unwrap();
        rt.step(
            DT,
            Input {
                move_x: 1.,
                ..Default::default()
            },
        );
        let mut ids = [player, spawned];
        ids.sort_unstable();
        let [a, b] = ids;
        assert_eq!(
            edges(&rt, sensor),
            [(a, true), (a, false), (b, true), (b, false)]
        );
        let (pos, reached) = rt.player_outcome(player).unwrap();
        assert!(reached && (pos[0] - 1.).abs() < 0.001);
        rt.game_paused = true;
        rt.step(DT, Input::default());
        assert!(edges(&rt, sensor).is_empty());
        rt.game_paused = false;
        rt.step(DT, Input::default());
        assert!(edges(&rt, sensor).is_empty());
        rt.rewind();
    }
}

#[test]
fn pure_sensor_uses_both_masks_but_authored_trigger_filters_independently() {
    let mut project = room();
    let mut gate = sprite("Gate", 0.);
    gate.body = Some(Body {
        kind: BodyKind::Static,
        ..Default::default()
    });
    gate.collider = Some(Collider2D {
        sensor: true,
        shapes: vec![
            ColliderShape::Circle {
                radius: 0.5,
                offset: [-0.1, 0.],
            },
            ColliderShape::Circle {
                radius: 0.5,
                offset: [0.1, 0.],
            },
        ],
        ..Default::default()
    });
    gate.gameplay.layer = 2;
    gate.gameplay.collision_mask = 2;
    let mut actor = sprite("Actor", 0.);
    actor.body = Some(Body {
        gravity: 0.,
        ..Default::default()
    });
    actor.gameplay.layer = 1;
    actor.gameplay.collision_mask = 4;
    let mut filtered = sprite("Filtered", 0.);
    filtered.body = actor.body.clone();
    filtered.gameplay.layer = 1;
    filtered.gameplay.collision_mask = 1;
    let mut point = Entity::empty("Point", [0.; 3]);
    point.gameplay.layer = 1;
    let (sensor, id, filtered_id, point_id) = (gate.id, actor.id, filtered.id, point.id);
    project
        .scene
        .entities
        .extend([gate, actor, filtered, point]);
    for explicit in [false, true] {
        if explicit {
            project.scene.entities[0].gameplay.sensor = Some(Sensor {
                size: [90., 90.],
                mask: 2,
            });
        }
        let mut rt = Runtime::new(&project).unwrap();
        let mut targets = if explicit {
            vec![id, filtered_id, point_id]
        } else {
            vec![id]
        };
        targets.sort_unstable();
        rt.step(DT, Input::default());
        assert_eq!(
            edges(&rt, sensor),
            targets.iter().map(|&e| (e, true)).collect::<Vec<_>>()
        );
        rt.step(DT, Input::default());
        assert!(edges(&rt, sensor).is_empty());
        let h = rt.entity_handle(sensor).unwrap();
        rt.transforms.get_mut(h).unwrap().position[0] = 5.;
        rt.step(DT, Input::default());
        assert_eq!(
            edges(&rt, sensor),
            targets.iter().map(|&e| (e, false)).collect::<Vec<_>>()
        );
        rt.step(DT, Input::default());
        assert!(edges(&rt, sensor).is_empty());
    }
}

#[test]
fn refit_moves_a_trigger_across_tree_branches_and_reports_only_the_new_pair() {
    let mut p = room();
    for n in 0..17 {
        let mut sensor = Entity::empty("Trigger", [n as f32 * 5., 0., 0.]);
        sensor.gameplay.sensor = Some(Sensor {
            size: [0.5, 0.5],
            mask: 8,
        });
        p.scene.entities.push(sensor);
    }
    let mut actor = sprite("Tagged", 100.);
    actor.gameplay.layer = 3;
    let target = actor.id;
    let sensor = p.scene.entities[0].id;
    p.scene.entities.push(actor);
    let mut rt = Runtime::new(&p).unwrap();
    let row = rt.entity_handle(sensor).unwrap();
    for (x, edge) in [
        (0., None),
        (100., Some(true)),
        (100., None),
        (10., Some(false)),
    ] {
        rt.transforms.get_mut(row).unwrap().position[0] = x;
        rt.step(DT, Input::default());
        assert_eq!(
            edges(&rt, sensor),
            edge.map(|e| (target, e)).into_iter().collect::<Vec<_>>()
        );
    }
}
