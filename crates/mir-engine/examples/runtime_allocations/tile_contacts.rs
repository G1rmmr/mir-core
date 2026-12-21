//! Fixed-tick allocation and deduplication check for the host tile contact query.
use super::{Body, Entity, GamePackage, Input, Project, Replay, Runtime};
use mir_engine::{
    Collider2D, ColliderShape, PhysicsVersion, Platformer, PlayerController2D,
    tilemap::{GroundRunId, Layer, Tile},
};
use uuid::Uuid;

const CHARACTER: Uuid = Uuid::from_u128(0x6a01);
const FLOOR: GroundRunId = GroundRunId {
    layer: None,
    row: -1,
    first_column: -2,
    last_column: 4,
};
const WALL: GroundRunId = GroundRunId {
    layer: None,
    row: 0,
    first_column: 2,
    last_column: 2,
};

pub(super) fn fixture() -> Result<(GamePackage, Vec<Replay>), Box<dyn std::error::Error>> {
    let mut project = Project::new("Compound character tile contacts".into(), "empty")?;
    project.settings.two_dimensional = true;
    project.settings.physics.version = PhysicsVersion::V2;
    project.id = Uuid::from_u128(0x6a02);
    project.scene.id = Uuid::from_u128(0x6a03);
    let mut player = Entity::sprite("Character", [0.5, 0.7, 0.], [1.; 3], [1.; 4]);
    player.id = CHARACTER;
    player.body = Some(Body {
        gravity: 18.,
        ..Default::default()
    });
    player.player_controller = Some(PlayerController2D {
        platformer: Some(Platformer::new(0.7)),
        ..Default::default()
    });
    // Both boxes touch one floor run. The query must emit it exactly once.
    player.collider = Some(Collider2D {
        shapes: [-0.25, 0.25]
            .map(|x| ColliderShape::Box {
                size: [0.5, 1.],
                offset: [x, 0.],
                angle: 0.,
            })
            .to_vec(),
        ..Default::default()
    });
    project.scene.entities.push(player);
    project.scene.tiles = (-2..=4)
        .map(|x| Tile {
            cell: [x, -1],
            layer: Layer::Ground,
            texture: None,
            region: None,
        })
        .chain([Tile {
            cell: [2, 0],
            layer: Layer::Ground,
            texture: None,
            region: None,
        }])
        .collect();
    project.validate()?;
    let replay = [(30, 0.), (30, 1.), (30, 0.), (15, -1.), (45, 0.)]
        .into_iter()
        .map(|(ticks, move_x)| Replay {
            ticks,
            input: Input {
                move_x,
                ..Default::default()
            },
        })
        .collect();
    Ok((GamePackage::new(project), replay))
}

pub(super) fn verify(world: &Runtime, tick: usize) -> Result<(), &'static str> {
    let (mut floors, mut walls, mut unexpected) = (0, 0, false);
    if !world.visit_character_tile_contacts(CHARACTER, |hit| match hit.run {
        FLOOR if hit.normal[1] > 0.99 => floors += 1,
        WALL if hit.normal[0] < -0.99 => walls += 1,
        _ => unexpected = true,
    }) {
        return Err("Missing v2 character for tile query");
    }
    if unexpected || floors > 1 || walls > 1 {
        return Err("Duplicate or invalid tile contact");
    }
    match tick {
        30 | 150 if (floors, walls) != (1, 0) => Err("Missing resting floor contact"),
        90 if (floors, walls) != (1, 1) => Err("Missing resting corner contacts"),
        _ => Ok(()),
    }
}
