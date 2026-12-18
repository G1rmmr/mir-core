//! Fixed-tick two-seat co-op. Only this module's allowlisted projection crosses the wire.
mod preview;
pub use preview::serve;

use crate::AuthorityPackage;
use mir_engine::{authoring::FrameClip, runtime::Runtime, runtime::events::Event};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use uuid::Uuid;

pub const VERSION: u16 = 1;
pub const SNAPSHOT_INTERVAL: u64 = 3;
pub const INPUT_HORIZON: u64 = 12;
pub const MAX_DATAGRAM: usize = 1200;
pub const TICKS_PER_SECOND: u64 = 60;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Join {
        version: u16,
        seat: usize,
        key: Uuid,
        generation: u64,
    },
    Move {
        version: u16,
        seat: usize,
        session: Uuid,
        tick: u64,
        axes: [f32; 2],
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlayerState {
    pub actor: Uuid,
    pub position: [f32; 2],
    pub finished: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    pub tick: u64,
    pub players: [PlayerState; 2],
    pub door: Uuid,
    pub door_open: bool,
    pub door_openings: u64,
}

impl State {
    pub fn finished(&self) -> bool {
        self.players.iter().all(|player| player.finished)
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Reply {
    Joined {
        version: u16,
        seat: usize,
        generation: u64,
        session: Uuid,
        state: State,
    },
    Snapshot {
        version: u16,
        generation: u64,
        state: State,
    },
    Incompatible {
        version: u16,
    },
}

#[derive(Debug, Clone, Copy)]
struct Connection {
    peer: SocketAddr,
    generation: u64,
    session: Uuid,
}

struct Seat {
    key: Uuid,
    connection: Option<Connection>,
    scheduled: [Option<(u64, [f32; 2])>; INPUT_HORIZON as usize],
}

/// Both wire formats advance this single authoritative simulation.
struct RoomSimulation {
    runtime: Runtime,
    actors: [Uuid; 2],
    door: Uuid,
    door_openings: u64,
}

impl RoomSimulation {
    fn new(package: &AuthorityPackage) -> Result<Self, String> {
        let runtime = package.runtime()?;
        let scene = runtime.active_scene();
        let mut players = scene
            .entities
            .iter()
            .filter(|entity| entity.player_controller.is_some());
        let (Some(first), Some(second), None) = (players.next(), players.next(), players.next())
        else {
            return Err("Network room requires two player controllers".into());
        };
        let actors = [first.id, second.id];
        if [first, second].iter().any(|entity| {
            entity
                .player_controller
                .as_ref()
                .unwrap()
                .platformer
                .is_some()
                || runtime.player_outcome(entity.id).is_none()
        }) {
            return Err("Both seats require top-down controllers and exit rules".into());
        }
        let mut doors = scene.entities.iter().filter_map(|entity| {
            let plate = entity.pressure_plate?;
            plate.actor.and(plate.door)
        });
        let door = doors
            .next()
            .ok_or("Network room requires a linked pressure plate")?;
        if doors.any(|other| other != door) || runtime.puzzle_door_open(door).is_none() {
            return Err("Network room requires one shared gate".into());
        }
        Ok(Self {
            runtime,
            actors,
            door,
            door_openings: 0,
        })
    }

    fn advance(&mut self, axes: [[f32; 2]; 2]) {
        let movement = std::array::from_fn::<_, 2, _>(|i| (self.actors[i], axes[i]));
        self.runtime
            .step_player_movement(FrameClip::EXPOSURE_TICK_SECONDS, &movement);
        for diagnostic in self.runtime.tick_diagnostics() {
            eprintln!("{}: {diagnostic}", self.runtime.active_scene().name);
        }
        if self
            .runtime
            .events
            .current()
            .contains(&Event::DoorOpened { door: self.door })
        {
            self.door_openings += 1;
        }
    }

    fn state(&self, tick: u64) -> State {
        State {
            tick,
            players: self.actors.map(|actor| {
                let (position, finished) = self
                    .runtime
                    .player_outcome(actor)
                    .expect("validated room retains authored controller and exit");
                PlayerState {
                    actor,
                    position,
                    finished,
                }
            }),
            door: self.door,
            door_open: self.runtime.puzzle_door_open(self.door).unwrap(),
            door_openings: self.door_openings,
        }
    }
}

pub struct Room {
    simulation: RoomSimulation,
    seats: [Seat; 2],
    tick: u64,
    completed: bool,
}

impl Room {
    /// Seats are assigned in authored entity order and stay reserved for the life of the room.
    pub fn new(package: &AuthorityPackage, keys: [Uuid; 2]) -> Result<Self, String> {
        if keys[0] == keys[1] || keys.iter().any(Uuid::is_nil) {
            return Err("Network room requires two distinct seat keys".into());
        }
        let project = &package.project;
        if !project.settings.two_dimensional
            || project.scenes().count() != 1
            || !project.flow.links.is_empty()
            || !project.systems.is_empty()
            || project
                .scene
                .entities
                .iter()
                .any(|entity| entity.script.is_some())
        {
            return Err(
                "Network v1 requires one 2D room with no game scripts or scene transitions".into(),
            );
        }
        let simulation = RoomSimulation::new(package)?;
        if simulation.runtime.active_scene().id != project.scene.id
            || project
                .scene
                .entities
                .iter()
                .filter_map(|e| e.pressure_plate)
                .any(|plate| {
                    !plate
                        .actor
                        .is_some_and(|id| simulation.actors.contains(&id))
                        || plate.door != Some(simulation.door)
                })
        {
            return Err(
                "Network v1 supports one shared gate with plates assigned to its seats".into(),
            );
        }
        Ok(Self {
            simulation,
            seats: keys.map(|key| Seat {
                key,
                connection: None,
                scheduled: Default::default(),
            }),
            tick: 0,
            completed: false,
        })
    }

    pub fn state(&self) -> State {
        self.simulation.state(self.tick)
    }

    /// Return a unicast reply to a valid join. Invalid and unauthenticated datagrams are ignored.
    pub fn receive(&mut self, peer: SocketAddr, bytes: &[u8]) -> Option<(usize, Reply)> {
        if bytes.len() > MAX_DATAGRAM {
            return None;
        }
        self.receive_request(peer, serde_json::from_slice(bytes).ok()?)
    }

    pub fn receive_request(&mut self, peer: SocketAddr, message: Request) -> Option<(usize, Reply)> {
        match message {
            Request::Join {
                version,
                seat,
                key,
                generation,
            } => {
                let slot = self.seats.get_mut(seat)?;
                if key != slot.key || generation == 0 {
                    return None;
                }
                if version != VERSION {
                    return Some((seat, Reply::Incompatible { version: VERSION }));
                }
                let session = match slot.connection {
                    Some(connection)
                        if connection.generation > generation
                            || (connection.generation == generation && connection.peer != peer) =>
                    {
                        return None;
                    }
                    Some(connection) if connection.generation == generation => connection.session,
                    _ => {
                        let session = Uuid::new_v4();
                        slot.connection = Some(Connection {
                            peer,
                            generation,
                            session,
                        });
                        slot.scheduled.fill(None);
                        session
                    }
                };
                Some((
                    seat,
                    Reply::Joined {
                        version: VERSION,
                        seat,
                        generation,
                        session,
                        state: self.state(),
                    },
                ))
            }
            Request::Move {
                version,
                seat,
                session,
                tick,
                axes,
            } => {
                if version != VERSION
                    || !(1..=INPUT_HORIZON).contains(&tick.saturating_sub(self.tick))
                    || !axes.iter().all(|axis| (-1. ..=1.).contains(axis))
                {
                    return None;
                }
                let slot = self.seats.get_mut(seat)?;
                let connection = slot.connection?;
                if connection.peer == peer && connection.session == session {
                    let index = (tick % INPUT_HORIZON) as usize;
                    // The first valid input for a tick wins, so retransmission is idempotent.
                    slot.scheduled[index].get_or_insert((tick, axes));
                }
                None
            }
        }
    }

    pub fn step(&mut self) {
        self.tick += 1;
        if self.completed {
            return;
        }
        let axes = self.seats.each_mut().map(|seat| {
            let index = (self.tick % INPUT_HORIZON) as usize;
            seat.scheduled[index]
                .take()
                .filter(|(tick, _)| *tick == self.tick)
                .map_or([0.; 2], |(_, axes)| axes)
        });
        self.simulation.advance(axes);
        self.completed = self.state().finished();
    }

    pub fn snapshots(&self) -> [Option<(SocketAddr, Reply)>; 2] {
        if !self.tick.is_multiple_of(SNAPSHOT_INTERVAL) {
            return [None, None];
        }
        let state = self.state();
        self.seats.each_ref().map(|seat| {
            let Connection {
                peer, generation, ..
            } = seat.connection?;
            Some((
                peer,
                Reply::Snapshot {
                    version: VERSION,
                    generation,
                    state,
                },
            ))
        })
    }
}
