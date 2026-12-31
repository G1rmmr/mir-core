//! Multiple headless rooms sharing one authored project and explicit snapshot schema.
use crate::AuthorityPackage;
use mir_engine::{
    game_state::{Address, Value},
    runtime::Runtime,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use uuid::Uuid;

pub const MAX_CLIENTS: usize = 64;
pub const MAX_MESSAGE: usize = 4096;
const MAX_SEATS: usize = 8;
const INPUT_HORIZON: u64 = 12;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub rooms: u8,
    pub seats: u8,
    #[serde(default)]
    pub entities: Vec<Uuid>,
    #[serde(default)]
    pub variables: Vec<Uuid>,
    #[serde(default)]
    pub records: Vec<Address>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    Match,
    List,
    Leave,
    Move {
        room: Uuid,
        tick: u64,
        axes: [f32; 2],
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Message {
    Seated {
        room: Uuid,
        seat: usize,
        tick: u64,
    },
    Snapshot(Snapshot),
    Lobby {
        occupied: usize,
        capacity: usize,
        active_rooms: usize,
    },
    Full,
    Left,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub room: Uuid,
    pub tick: u64,
    pub scene: Uuid,
    pub players: Vec<Option<Pose>>,
    pub entities: Vec<(Uuid, Option<[f32; 2]>)>,
    pub variables: Vec<(Uuid, f64)>,
    pub records: Vec<(Address, Option<Value>)>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Pose {
    pub id: Uuid,
    pub xy: [f32; 2],
}

#[derive(Clone, Copy, Default)]
struct Seat {
    client: Option<u64>,
    inputs: [Option<(u64, [f32; 2])>; INPUT_HORIZON as usize],
}

struct Room {
    id: Uuid,
    runtime: Runtime,
    tick: u64,
    seats: Vec<Seat>,
}

impl Room {
    fn actors(&self) -> [Option<Uuid>; MAX_SEATS] {
        let mut actors = [None; MAX_SEATS];
        for (out, entity) in actors.iter_mut().zip(
            self.runtime
                .active_scene()
                .entities
                .iter()
                .filter(|entity| entity.player_controller.is_some()),
        ) {
            *out = Some(entity.id);
        }
        actors
    }

    fn step(&mut self) {
        self.tick += 1;
        let actors = self.actors();
        let mut movement = [(Uuid::nil(), [0.; 2]); MAX_SEATS];
        let mut count = 0;
        for (seat, actor) in self.seats.iter_mut().zip(actors) {
            let pending = seat.inputs[self.tick as usize % INPUT_HORIZON as usize].take();
            if let Some(actor) = actor {
                let axes = pending
                    .filter(|&(tick, _)| tick == self.tick)
                    .map_or([0.; 2], |(_, axes)| axes);
                movement[count] = (actor, axes);
                count += 1;
            }
        }
        self.runtime
            .step_player_movement(1. / 60., &movement[..count]);
        for diagnostic in self.runtime.tick_diagnostics() {
            eprintln!("room {} at tick {}: {diagnostic}", self.id, self.tick);
        }
    }

    fn snapshot(&self, config: &Config) -> Snapshot {
        let position = |id| self.runtime.entity_position_2d(id);
        Snapshot {
            room: self.id,
            tick: self.tick,
            scene: self.runtime.active_scene().id,
            players: self.actors()[..self.seats.len()]
                .iter()
                .map(|id| {
                    let id = (*id)?;
                    Some(Pose {
                        id,
                        xy: position(id)?,
                    })
                })
                .collect(),
            entities: config
                .entities
                .iter()
                .map(|&id| (id, position(id)))
                .collect(),
            variables: config
                .variables
                .iter()
                .filter_map(|&id| Some((id, self.runtime.game_variable(id)?)))
                .collect(),
            records: config
                .records
                .iter()
                .map(|&address| (address, self.runtime.game_state(address)))
                .collect(),
        }
    }
}

pub struct Sessions {
    project: AuthorityPackage,
    config: Config,
    rooms: Vec<Room>,
}

impl Sessions {
    pub fn new(project: AuthorityPackage, config: Config) -> Result<Self, String> {
        let schema = &project.project;
        let total = usize::from(config.rooms) * usize::from(config.seats);
        if !schema.settings.two_dimensional
            || config.rooms == 0
            || !(1..=MAX_SEATS).contains(&usize::from(config.seats))
            || total > MAX_CLIENTS
            || config.entities.len() > 12
            || config.variables.len() > 8
            || config.records.len() > 6
        {
            return Err("Invalid 2D room, seat or replication capacity".into());
        }
        if schema.scenes().any(|scene| {
            let actors = scene
                .entities
                .iter()
                .filter_map(|entity| entity.player_controller.as_ref());
            actors.clone().count() > usize::from(config.seats)
                || !actors
                    .clone()
                    .all(|controller| controller.platformer.is_none())
        }) {
            return Err("Session scenes require top-down actors that fit the seat count".into());
        }
        let mut seen = BTreeSet::new();
        for &id in &config.entities {
            if !seen.insert(id)
                || !schema
                    .scenes()
                    .any(|scene| scene.entities.iter().any(|e| e.id == id))
            {
                return Err(format!("Unknown or repeated replicated entity {id}"));
            }
        }
        seen.clear();
        for &id in &config.variables {
            if !seen.insert(id) || !schema.settings.game_variables.contains_key(&id) {
                return Err(format!("Unknown or repeated replicated variable {id}"));
            }
        }
        for (index, address) in config.records.iter().enumerate() {
            if address.row.is_nil()
                || config.records[..index].contains(address)
                || !schema
                    .settings
                    .state_tables
                    .get(&address.table)
                    .is_some_and(|table| table.fields.iter().any(|field| field.id == address.field))
            {
                return Err("Invalid replicated record address".into());
            }
        }
        let mut runtime = project.runtime()?;
        runtime.prepare_deployment()?;
        Ok(Self {
            rooms: Vec::with_capacity(usize::from(config.rooms)),
            project,
            config,
        })
    }

    fn assignment(&self, client: u64) -> Option<(usize, usize)> {
        self.rooms.iter().enumerate().find_map(|(room, instance)| {
            Some((
                room,
                instance
                    .seats
                    .iter()
                    .position(|seat| seat.client == Some(client))?,
            ))
        })
    }

    pub fn disconnect(&mut self, client: u64) {
        if let Some((room, seat)) = self.assignment(client) {
            self.rooms[room].seats[seat] = Seat::default();
            if self.rooms[room]
                .seats
                .iter()
                .all(|seat| seat.client.is_none())
            {
                self.rooms.remove(room);
            }
        }
    }

    pub fn receive(&mut self, client: u64, command: Command) -> Result<Option<Message>, String> {
        match command {
            Command::Match => {
                if let Some((room, seat)) = self.assignment(client) {
                    let room = &self.rooms[room];
                    return Ok(Some(Message::Seated {
                        room: room.id,
                        seat,
                        tick: room.tick,
                    }));
                }
                let vacant = self
                    .rooms
                    .iter()
                    .position(|room| room.seats.iter().any(|seat| seat.client.is_none()));
                let room = match vacant {
                    Some(index) => &mut self.rooms[index],
                    None if self.rooms.len() < usize::from(self.config.rooms) => {
                        let mut runtime = self.project.runtime()?;
                        runtime.prepare_deployment()?;
                        self.rooms.push(Room {
                            id: Uuid::new_v4(),
                            runtime,
                            tick: 0,
                            seats: vec![Seat::default(); usize::from(self.config.seats)],
                        });
                        self.rooms.last_mut().unwrap()
                    }
                    None => return Ok(Some(Message::Full)),
                };
                let seat = room
                    .seats
                    .iter()
                    .position(|seat| seat.client.is_none())
                    .unwrap();
                room.seats[seat].client = Some(client);
                Ok(Some(Message::Seated {
                    room: room.id,
                    seat,
                    tick: room.tick,
                }))
            }
            Command::List => Ok(Some(Message::Lobby {
                occupied: self
                    .rooms
                    .iter()
                    .flat_map(|room| &room.seats)
                    .filter(|seat| seat.client.is_some())
                    .count(),
                capacity: usize::from(self.config.rooms) * usize::from(self.config.seats),
                active_rooms: self.rooms.len(),
            })),
            Command::Leave => {
                self.disconnect(client);
                Ok(Some(Message::Left))
            }
            Command::Move { room, tick, axes } => {
                if let Some((index, seat)) = self.assignment(client) {
                    let instance = &mut self.rooms[index];
                    if instance.id == room
                        && tick > instance.tick
                        && tick - instance.tick <= INPUT_HORIZON
                        && axes.into_iter().all(|axis| (-1.0..=1.).contains(&axis))
                    {
                        let slot = &mut instance.seats[seat].inputs
                            [tick as usize % INPUT_HORIZON as usize];
                        if slot.is_none() {
                            *slot = Some((tick, axes));
                        }
                    }
                }
                Ok(None)
            }
        }
    }

    pub fn step(&mut self) {
        for room in &mut self.rooms {
            room.step();
        }
    }

    pub fn snapshots(&self) -> impl Iterator<Item = (impl Iterator<Item = u64> + '_, Message)> {
        self.rooms
            .iter()
            .filter(|room| room.tick % 3 == 0)
            .map(|room| {
                let clients = room.seats.iter().filter_map(|seat| seat.client);
                (clients, Message::Snapshot(room.snapshot(&self.config)))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mir_engine::{
        Body, BodyKind, Entity, PlayerController2D, Project,
        direction::{Action, Cue, Sequence, Trigger},
        gameplay::{Command as GameCommand, Variable},
        package::GamePackage,
    };

    #[test]
    fn matches_isolated_rooms_and_replicates_public_state_after_scene_transition() {
        let mut project = Project::new("Room fixture".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let mut next = Project::new("Destination".into(), "empty").unwrap().scene;
        for i in 0..2 {
            let mut actor = Entity::sprite("Actor", [i as f32 * 3., 0., 0.], [0.5; 3], [1.; 4]);
            actor.body = Some(Body {
                kind: BodyKind::Dynamic,
                gravity: 0.,
                ..Default::default()
            });
            actor.player_controller = Some(PlayerController2D::default());
            next.entities.push(actor);
        }
        let variable = Uuid::new_v4();
        let hidden = Uuid::new_v4();
        for (id, name) in [(variable, "score"), (hidden, "secret")] {
            project.settings.game_variables.insert(
                id,
                Variable {
                    name: name.into(),
                    initial: 0.,
                },
            );
        }
        let sequence = |command| Sequence {
            id: Uuid::new_v4(),
            name: "Start".into(),
            trigger: Trigger::SceneStarted,
            repeat: false,
            condition: None,
            cues: vec![Cue {
                id: Uuid::new_v4(),
                tick: 0,
                action: Action::Gameplay { command },
            }],
            timing_constraints: Vec::new(),
            clock: Default::default(),
        };
        project
            .scene
            .sequences
            .push(sequence(GameCommand::EnterScene {
                scene: next.id,
                mode: Default::default(),
            }));
        next.sequences.push(sequence(GameCommand::SetVariable {
            variable,
            value: 7.,
        }));
        let (target, actor) = (next.id, next.entities[0].id);
        project.flow.start = Some(project.scene.id);
        project.flow.scenes.push(next);
        let mut game = GamePackage::new(project);
        game.record_pool_plan().unwrap();
        let package = AuthorityPackage::from_game(game).unwrap();
        let mut sessions = Sessions::new(
            package,
            Config {
                rooms: 2,
                seats: 2,
                entities: vec![actor],
                variables: vec![variable],
                records: Vec::new(),
            },
        )
        .unwrap();
        let match_room = |sessions: &mut Sessions, client| match sessions
            .receive(client, Command::Match)
            .unwrap()
            .unwrap()
        {
            Message::Seated { room, seat, .. } => (room, seat),
            _ => panic!("Expected a seat"),
        };
        let (first, 0) = match_room(&mut sessions, 1) else {
            panic!("wrong seat")
        };
        assert_eq!(match_room(&mut sessions, 2), (first, 1));
        let (second, 0) = match_room(&mut sessions, 3) else {
            panic!("wrong seat")
        };
        assert_ne!(first, second);
        for _ in 0..3 {
            sessions.step();
        }
        sessions
            .receive(
                3,
                Command::Move {
                    room: first,
                    tick: 4,
                    axes: [-1., 0.],
                },
            )
            .unwrap();
        sessions
            .receive(
                1,
                Command::Move {
                    room: first,
                    tick: 4,
                    axes: [1., 0.],
                },
            )
            .unwrap();
        sessions
            .receive(
                1,
                Command::Move {
                    room: first,
                    tick: 4,
                    axes: [-1., 0.],
                },
            )
            .unwrap();
        for _ in 0..3 {
            sessions.step();
        }
        let mut packets = sessions.snapshots();
        let (clients, Message::Snapshot(state)) = packets.next().unwrap() else {
            panic!("missing first snapshot")
        };
        assert_eq!(clients.collect::<Vec<_>>(), [1, 2]);
        assert_eq!(state.scene, target);
        assert_eq!(state.variables, [(variable, 7.)]);
        assert!(state.players[0].as_ref().unwrap().xy[0] > 0.);
        assert!(
            serde_json::from_slice::<Message>(
                &serde_json::to_vec(&Message::Snapshot(state)).unwrap()
            )
            .is_ok()
        );
        let (clients, Message::Snapshot(state)) = packets.next().unwrap() else {
            panic!("missing second snapshot")
        };
        assert_eq!(clients.collect::<Vec<_>>(), [3]);
        assert_eq!(state.players[0].as_ref().unwrap().xy[0], 0.);
        drop(packets);
        sessions.disconnect(1);
        sessions.disconnect(2);
        assert_eq!(sessions.rooms.len(), 1);
        assert_eq!(sessions.rooms[0].id, second);
    }
}
