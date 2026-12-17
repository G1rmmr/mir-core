//! Versioned loopback transport for the two-player authority preview.
use super::{RoomSimulation, SNAPSHOT_INTERVAL, TICKS_PER_SECOND, VERSION};
use crate::AuthorityPackage;
use serde::{Deserialize, Serialize};
use std::{
    io::{self, Write},
    net::{SocketAddr, UdpSocket},
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

const INPUT_LEASE_TICKS: u32 = 12;
const MAX_DATAGRAM: usize = 512;
const PACKETS_PER_TICK: usize = 128;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Packet {
    version: u16,
    player: usize,
    token: Uuid,
    generation: u32,
    command: Command,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Command {
    Join,
    Move { sequence: u32, axes: [i8; 2] },
}

#[derive(Default, Serialize)]
struct Traffic {
    received_bytes: usize,
    sent_bytes: usize,
}

#[derive(Default, Serialize)]
struct Diagnostics {
    unauthorized: u32,
    incompatible: u32,
    invalid: u32,
    stale: u32,
    send_drops: u32,
    deadline_misses: u32,
}

struct Slot {
    token: Uuid,
    address: Option<SocketAddr>,
    generation: u32,
    sequence: u32,
    input_tick: u32,
    axes: [i8; 2],
    traffic: Traffic,
}

impl Slot {
    fn new() -> Self {
        Self {
            token: Uuid::new_v4(),
            address: None,
            generation: 0,
            sequence: 0,
            input_tick: 0,
            axes: [0; 2],
            traffic: Traffic::default(),
        }
    }

    fn axes(&self, tick: u32) -> [f32; 2] {
        if tick - self.input_tick >= INPUT_LEASE_TICKS {
            return [0.; 2];
        }
        self.axes.map(f32::from)
    }
}

#[derive(Serialize)]
struct PlayerState {
    position: [f32; 2],
    finished: bool,
}

#[derive(Serialize)]
struct Snapshot {
    version: u16,
    tick: u32,
    generation: u32,
    acknowledged_sequence: u32,
    players: [PlayerState; 2],
    door_open: bool,
    door_open_count: u64,
}

struct Session {
    simulation: RoomSimulation,
    slots: [Slot; 2],
    diagnostics: Diagnostics,
}

impl Session {
    fn new(package: &AuthorityPackage) -> Result<Self, String> {
        if !package.project.settings.two_dimensional || !package.project.flow.is_empty() {
            return Err("Network preview requires one top-down 2D scene".into());
        }
        Ok(Self {
            simulation: RoomSimulation::new(package)?,
            slots: [Slot::new(), Slot::new()],
            diagnostics: Diagnostics::default(),
        })
    }

    fn receive(&mut self, bytes: &[u8], address: SocketAddr, tick: u32) -> Option<usize> {
        let Ok(packet) = serde_json::from_slice::<Packet>(bytes) else {
            self.diagnostics.invalid += 1;
            return None;
        };
        let Some(slot) = self
            .slots
            .get_mut(packet.player)
            .filter(|s| s.token == packet.token)
        else {
            self.diagnostics.unauthorized += 1;
            return None;
        };
        slot.traffic.received_bytes += bytes.len();
        if packet.version != VERSION {
            self.diagnostics.incompatible += 1;
            return Some(packet.player);
        }
        match packet.command {
            Command::Join if packet.generation > slot.generation => {
                slot.address = Some(address);
                slot.generation = packet.generation;
                slot.sequence = 0;
                slot.axes = [0; 2];
            }
            Command::Join
                if slot.address == Some(address) && packet.generation == slot.generation => {}
            Command::Join => self.diagnostics.stale += 1,
            Command::Move { .. }
                if slot.address != Some(address) || packet.generation != slot.generation =>
            {
                self.diagnostics.unauthorized += 1;
            }
            Command::Move { sequence, .. } if sequence <= slot.sequence => {
                self.diagnostics.stale += 1
            }
            Command::Move { sequence, axes }
                if axes.into_iter().all(|axis| (-1..=1).contains(&axis)) =>
            {
                slot.sequence = sequence;
                slot.axes = axes;
                slot.input_tick = tick;
            }
            Command::Move { .. } => self.diagnostics.invalid += 1,
        }
        None
    }

    fn step(&mut self, tick: u32) {
        self.simulation
            .advance(self.slots.each_ref().map(|slot| slot.axes(tick)));
    }

    fn publish(&mut self, socket: &UdpSocket, tick: u32) -> io::Result<()> {
        let state = self.simulation.state(u64::from(tick));
        for slot in &mut self.slots {
            let Some(address) = slot.address else {
                continue;
            };
            let snapshot = Snapshot {
                version: VERSION,
                tick,
                generation: slot.generation,
                acknowledged_sequence: slot.sequence,
                players: state.players.map(|player| PlayerState {
                    position: player.position,
                    finished: player.finished,
                }),
                door_open: state.door_open,
                door_open_count: state.door_openings,
            };
            let payload = serde_json::to_vec(&snapshot)?;
            send(
                socket,
                address,
                &payload,
                &mut slot.traffic,
                &mut self.diagnostics,
            )?;
        }
        Ok(())
    }
}

fn send(
    socket: &UdpSocket,
    address: SocketAddr,
    bytes: &[u8],
    traffic: &mut Traffic,
    diagnostics: &mut Diagnostics,
) -> io::Result<()> {
    match socket.send_to(bytes, address) {
        Ok(sent) => traffic.sent_bytes += sent,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::WouldBlock
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionRefused
            ) =>
        {
            diagnostics.send_drops += 1
        }
        Err(error) => return Err(error),
    }
    Ok(())
}

pub fn serve(
    package: &AuthorityPackage,
    address: SocketAddr,
    ticks: u32,
    mut report: impl Write,
) -> Result<(), Box<dyn std::error::Error>> {
    if !address.ip().is_loopback() || !(1..=36_000).contains(&ticks) {
        return Err("Network preview requires a loopback address and 1-36000 ticks".into());
    }
    let mut session = Session::new(package)?;
    let socket = UdpSocket::bind(address)?;
    socket.set_nonblocking(true)?;
    writeln!(
        report,
        "{}",
        serde_json::json!({
            "address": socket.local_addr()?,
            "tokens": session.slots.each_ref().map(|slot| slot.token),
        })
    )?;
    report.flush()?;

    let version_error = serde_json::to_vec(&serde_json::json!({
        "error": "incompatible_version",
        "version": VERSION,
    }))?;
    let mut elapsed = Vec::with_capacity(ticks as usize);
    let start = Instant::now();
    let mut buffer = [0; MAX_DATAGRAM + 1];
    let mut next_tick = start;
    for tick in 1..=ticks {
        thread::sleep(next_tick.saturating_duration_since(Instant::now()));
        let started = Instant::now();
        for _ in 0..PACKETS_PER_TICK {
            match socket.recv_from(&mut buffer) {
                Ok((size, address)) if size <= MAX_DATAGRAM => {
                    if let Some(slot) = session.receive(&buffer[..size], address, tick) {
                        send(
                            &socket,
                            address,
                            &version_error,
                            &mut session.slots[slot].traffic,
                            &mut session.diagnostics,
                        )?;
                    }
                }
                Ok(_) => session.diagnostics.invalid += 1,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    continue;
                }
                Err(error) if error.raw_os_error() == Some(10040) => {
                    session.diagnostics.invalid += 1
                }
                Err(error) => return Err(error.into()),
            }
        }
        session.step(tick);
        if u64::from(tick).is_multiple_of(SNAPSHOT_INTERVAL) {
            session.publish(&socket, tick)?;
        }
        elapsed.push(started.elapsed().as_secs_f64() * 1e6);
        next_tick += Duration::from_secs_f64(1. / TICKS_PER_SECOND as f64);
        if Instant::now() > next_tick {
            session.diagnostics.deadline_misses += 1;
            next_tick = Instant::now();
        }
    }
    let final_state = session.simulation.state(u64::from(ticks));
    elapsed.sort_by(f64::total_cmp);
    writeln!(
        report,
        "{}",
        serde_json::json!({
            "ticks": ticks,
            "tick_p99_us": elapsed[(elapsed.len() * 99).div_ceil(100) - 1],
            "players": session.slots.each_ref().map(|slot| &slot.traffic),
            "door_open_count": final_state.door_openings,
            "finished": final_state.players.map(|player| player.finished),
            "diagnostics": session.diagnostics,
            "wall_seconds": start.elapsed().as_secs_f64(),
        })
    )?;
    report.flush()?;
    Ok(())
}
