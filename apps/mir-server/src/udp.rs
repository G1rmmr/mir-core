use mir_engine::{input::InputFrame, runtime::exposure_trace};
use mir_server::AuthorityTick;
use mir_server::network::{
    INPUT_HORIZON, MAX_DATAGRAM, Reply, Request, Room, TICKS_PER_SECOND, VERSION,
};
use std::{
    io,
    net::{SocketAddr, UdpSocket},
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

pub(super) const TICK: Duration = Duration::from_nanos(1_000_000_000 / TICKS_PER_SECOND);
const CLIENT_DEADLINE: Duration = Duration::from_secs(60);
const PACKETS_PER_TICK: usize = 64;

pub fn serve(mut room: Room, address: SocketAddr, limit: Option<u64>) -> io::Result<()> {
    let socket = UdpSocket::bind(address)?;
    socket.set_nonblocking(true)?;
    println!("MIR authority listening on {}", socket.local_addr()?);
    let mut next_tick = Instant::now();
    let mut datagram = [0; MAX_DATAGRAM + 1];
    let mut p99_samples = Vec::with_capacity(600);
    let mut bytes = [0; 2];
    loop {
        thread::sleep(next_tick.saturating_duration_since(Instant::now()));
        let started = Instant::now();
        for _ in 0..PACKETS_PER_TICK {
            let (len, sender) = match socket.recv_from(&mut datagram) {
                Ok(received) => received,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error)
                    if error.kind() == io::ErrorKind::Interrupted || peer_unreachable(&error) =>
                {
                    continue;
                }
                Err(error) => return Err(error),
            };
            if let Some((seat, reply)) = room.receive(sender, &datagram[..len]) {
                let written = send(&reply, |data| socket.send_to(data, sender))?;
                if matches!(reply, Reply::Joined { .. }) {
                    bytes[seat] += written;
                }
            }
        }
        room.step();
        for (seat, packet) in room.snapshots().into_iter().enumerate() {
            if let Some((recipient, reply)) = packet {
                bytes[seat] += send(&reply, |data| socket.send_to(data, recipient))?;
            }
        }
        p99_samples.push(started.elapsed().as_micros());
        let tick = room.state().tick;
        if p99_samples.len() == 600 || limit == Some(tick) {
            p99_samples.sort_unstable();
            let p99 = p99_samples[(99 * p99_samples.len()).div_ceil(100) - 1];
            println!(
                "ticks={} wall_tick_p99_us={p99} udp_payload_out_by_seat={bytes:?}",
                p99_samples.len()
            );
            p99_samples.clear();
            bytes.fill(0);
        }
        if limit == Some(tick) {
            return Ok(());
        }
        next_tick = (next_tick + TICK).max(Instant::now());
    }
}

fn peer_unreachable(error: &io::Error) -> bool {
    // Winsock can report an ICMP response to a prior UDP send on the next socket call.
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionRefused
    )
}

fn send(
    message: &impl serde::Serialize,
    transmit: impl FnOnce(&[u8]) -> io::Result<usize>,
) -> io::Result<usize> {
    let data = serde_json::to_vec(message)?;
    if data.len() > MAX_DATAGRAM {
        return Err(io::Error::other(
            "Encoded game message exceeded its datagram limit",
        ));
    }
    match transmit(&data) {
        Ok(written) => Ok(written),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) || peer_unreachable(&error) =>
        {
            Ok(0)
        }
        Err(error) => Err(error),
    }
}

const MOVEMENT_ONLY: &str = "Network replay v1 accepts movement axes only";

fn is_movement(frame: &InputFrame) -> bool {
    // Keep the v1 wire allowlist even as new device fields are added to InputFrame.
    frame == &InputFrame {
        move_x: frame.move_x,
        move_y: frame.move_y,
        ..Default::default()
    } && [frame.move_x, frame.move_y].iter().all(|axis| (-1. ..=1.).contains(axis))
}

/// Both UDP and Renet validate the source *before* binding a client socket.
/// An empty action table would otherwise silently discard forbidden named inputs.
pub(super) fn read_movement(reader: impl io::Read) -> Result<Vec<InputFrame>, String> {
    exposure_trace::read_frames_checked(reader, |input| {
        AuthorityTick::validate_input(input)?;
        if !input.actions.is_empty() {
            return Err(MOVEMENT_ONLY.into());
        }
        let frame = InputFrame::from_input(input, std::iter::empty());
        if !is_movement(&frame) {
            return Err(MOVEMENT_ONLY.into());
        }
        Ok(frame)
    })
}

pub fn replay_client(
    address: SocketAddr,
    seat: usize,
    key: Uuid,
    generation: u64,
    inputs: &[InputFrame],
) -> io::Result<()> {
    let socket = UdpSocket::bind(if address.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    })?;
    socket.connect(address)?;
    socket.set_read_timeout(Some(Duration::from_millis(100)))?;
    replay(Udp { socket, buffer: [0; MAX_DATAGRAM + 1] }, seat, key, generation, inputs)
}

pub(super) trait ReplayLink {
    fn send(&mut self, request: &Request) -> io::Result<()>;
    fn receive(&mut self) -> io::Result<Option<Reply>>;
}

struct Udp {
    socket: UdpSocket,
    buffer: [u8; MAX_DATAGRAM + 1],
}

impl ReplayLink for Udp {
    fn send(&mut self, request: &Request) -> io::Result<()> {
        send(request, |data| self.socket.send(data)).map(|_| ())
    }

    fn receive(&mut self) -> io::Result<Option<Reply>> {
        receive(&self.socket, &mut self.buffer)
    }
}

pub(super) fn replay(
    mut link: impl ReplayLink,
    seat: usize,
    key: Uuid,
    generation: u64,
    inputs: &[InputFrame],
) -> io::Result<()> {
    if seat > 1 || generation == 0 || !inputs.iter().all(is_movement) {
        return Err(io::Error::other(
            "Network replay v1 accepts seat 0 or 1, a positive generation and movement axes only",
        ));
    }
    let deadline = Instant::now() + CLIENT_DEADLINE;
    let join = Request::Join {
        version: VERSION,
        seat,
        key,
        generation,
    };
    let (mut state, session) = loop {
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Authority did not accept the seat",
            ));
        }
        link.send(&join)?;
        match link.receive()? {
            Some(Reply::Joined {
                version: VERSION,
                seat: assigned,
                generation: accepted,
                session,
                state,
            }) if assigned == seat && accepted == generation => break (state, session),
            Some(Reply::Incompatible { version }) => {
                return Err(io::Error::other(format!(
                    "Authority requires protocol v{version}"
                )));
            }
            _ => continue,
        }
    };
    let start_tick = state.tick + INPUT_HORIZON / 2;
    let mut needs_send = true;
    while Instant::now() < deadline {
        if state.finished() {
            println!("{}", serde_json::to_string(&state)?);
            return Ok(());
        }
        if needs_send {
            // Replay overlapping future windows so one missing snapshot or input does not
            // consume the corresponding move. The server applies each frame at most once.
            for tick in start_tick.max(state.tick + 1)..=state.tick + INPUT_HORIZON {
                if let Some(frame) = inputs.get((tick - start_tick) as usize) {
                    link.send(
                        &Request::Move {
                            version: VERSION,
                            seat,
                            session,
                            tick,
                            axes: [frame.move_x, frame.move_y],
                        },
                    )?;
                }
            }
            needs_send = false;
        }
        match link.receive()? {
            Some(Reply::Snapshot {
                version: VERSION,
                generation: observed,
                state: confirmed,
            }) if observed == generation && confirmed.tick > state.tick => {
                state = confirmed;
                needs_send = true;
            }
            None => needs_send = true,
            _ => {}
        }
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "Both seats did not finish before the replay deadline",
    ))
}

fn receive(socket: &UdpSocket, buffer: &mut [u8; MAX_DATAGRAM + 1]) -> io::Result<Option<Reply>> {
    match socket.recv(buffer) {
        Ok(len) if len <= MAX_DATAGRAM => Ok(serde_json::from_slice(&buffer[..len]).ok()),
        Ok(_) => Ok(None),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::WouldBlock
                    | io::ErrorKind::TimedOut
                    | io::ErrorKind::Interrupted
            ) || peer_unreachable(&error) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clients_reject_non_movement_before_clamping_or_dropping_fields() {
        let base = serde_json::json!({"ticks": 2, "move_x": -1, "move_y": 0.5, "jump": false});
        let read = |segment| {
            let bytes = serde_json::to_vec(&[segment]).unwrap();
            read_movement(bytes.as_slice())
        };
        let frames = read(base.clone()).unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!([frames[1].move_x, frames[1].move_y], [-1., 0.5]);
        for (field, value) in [
            ("move_x", serde_json::json!(1.1)),
            ("jump", serde_json::json!(true)),
            ("actions", serde_json::json!(["unbound"])),
        ] {
            let mut segment = base.clone();
            segment[field] = value;
            assert!(read(segment).is_err(), "accepted {field}");
        }
        let read_indexed = |last| {
            let mut bytes = Vec::new();
            exposure_trace::write_frames(&mut bytes, &[frames[0], last]).unwrap();
            read_movement(bytes.as_slice())
        };
        assert_eq!(read_indexed(frames[1]).unwrap(), frames);
        let mut forbidden = [frames[0]; 4];
        forbidden[0].actions.insert(0);
        forbidden[1].analog[0] = 1;
        forbidden[2].device.push_text("가");
        forbidden[3].device.set_pointer(0., 0.);
        for frame in forbidden {
            assert_eq!(read_indexed(frame).unwrap_err(), MOVEMENT_ONLY);
        }
    }
}
