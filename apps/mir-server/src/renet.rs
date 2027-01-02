use crate::{
    NetcodeKey,
    udp::{ReplayLink, TICK},
};
use mir_server::{
    network::{MAX_DATAGRAM, Reply, Request, Room},
    session::{Command, MAX_CLIENTS, MAX_MESSAGE, Message, Sessions},
};
use renet2::{ChannelConfig, ConnectionConfig, RenetClient, RenetServer, SendType, ServerEvent};
use renet2_netcode::{
    ClientAuthentication, ConnectToken, NativeSocket, NetcodeClientTransport,
    NetcodeServerTransport, ServerAuthentication, ServerSetupConfig,
};
use std::{
    io,
    net::{SocketAddr, UdpSocket},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const PROTOCOL_ID: u64 = u64::from_be_bytes(*b"MIR-RNT1");
const SESSION_PROTOCOL_ID: u64 = u64::from_be_bytes(*b"MIR-RNT2");
const STATE: u8 = 0;
const CONTROL: u8 = 1;
const TOKEN_LIFETIME: u16 = 900;

fn now() -> io::Result<Duration> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)
}

fn channels() -> ConnectionConfig {
    let mut config = ConnectionConfig::from_shared_channels(vec![
        ChannelConfig {
            channel_id: CONTROL,
            max_memory_usage_bytes: 16 * 1024,
            send_type: SendType::ReliableOrdered {
                resend_time: Duration::from_millis(120),
            },
        },
        ChannelConfig {
            channel_id: STATE,
            max_memory_usage_bytes: 32 * 1024,
            send_type: SendType::Unreliable {
                ordered_reliable_substrate: false,
            },
        },
    ]);
    config.available_bytes_per_tick = 4096;
    config
}

pub(super) fn token(
    address: SocketAddr,
    seat: usize,
    signing_key: &NetcodeKey,
) -> io::Result<ConnectToken> {
    if seat >= 2 {
        return Err(io::Error::other("Renet seat must be 0 or 1"));
    }
    ConnectToken::generate(
        now()?,
        PROTOCOL_ID,
        TOKEN_LIFETIME.into(),
        seat as u64 + 1,
        10,
        0,
        vec![address],
        None,
        signing_key,
    )
    .map_err(io::Error::other)
}

pub(super) fn session_token(
    address: SocketAddr,
    client: u64,
    signing_key: &NetcodeKey,
) -> io::Result<ConnectToken> {
    if client == 0 {
        return Err(io::Error::other("Renet client ID must be positive"));
    }
    ConnectToken::generate(
        now()?, SESSION_PROTOCOL_ID, TOKEN_LIFETIME.into(), client, 10, 0,
        vec![address], None, signing_key,
    ).map_err(io::Error::other)
}

pub(super) fn serve_sessions(
    mut sessions: Sessions,
    address: SocketAddr,
    mut advertised: SocketAddr,
    authentication: ServerAuthentication,
    limit: Option<u64>,
) -> io::Result<()> {
    let socket = UdpSocket::bind(address)?;
    let local = socket.local_addr()?;
    // Let the OS choose the port without reserving and reopening a socket.
    if advertised.port() == 0 {
        advertised.set_port(local.port());
    }
    let mut transport = NetcodeServerTransport::new(
        ServerSetupConfig {
            current_time: now()?,
            max_token_lifetime: TOKEN_LIFETIME,
            max_clients: MAX_CLIENTS,
            protocol_id: SESSION_PROTOCOL_ID,
            socket_addresses: vec![vec![advertised]],
            authentication,
        },
        NativeSocket::new(socket).map_err(io::Error::other)?,
    )?;
    let mut server = RenetServer::new(channels());
    println!("MIR Renet sessions listening on {local}");
    let mut deadline = Instant::now();
    let mut previous = deadline;
    let mut packet = Vec::with_capacity(MAX_MESSAGE);
    for tick in 1.. {
        thread::sleep(deadline.saturating_duration_since(Instant::now()));
        let started = Instant::now();
        let elapsed = started - previous;
        previous = started;
        server.update(elapsed);
        if let Err(errors) = transport.update(elapsed, &mut server) {
            for error in errors {
                eprintln!("Renet transport: {error}");
            }
        }
        while let Some(event) = server.get_event() {
            if let ServerEvent::ClientDisconnected { client_id, .. } = event {
                sessions.disconnect(client_id);
            }
        }
        for client in server.clients_id() {
            for (channel, quota) in [(CONTROL, 4), (STATE, 32)] {
                for _ in 0..quota {
                    let Some(bytes) = server.receive_message(client, channel) else { break };
                    if bytes.len() > MAX_MESSAGE {
                        continue;
                    }
                    let Ok(command) = serde_json::from_slice::<Command>(&bytes) else { continue };
                    if matches!(command, Command::Move { .. }) != (channel == STATE) {
                        continue;
                    }
                    match sessions.receive(client, command) {
                        Ok(Some(reply)) => server.send_message(client, CONTROL, serde_json::to_vec(&reply)?),
                        Ok(None) => {}
                        Err(error) => {
                            eprintln!("MIR could not open a session: {error}");
                            server.send_message(client, CONTROL, serde_json::to_vec(&Message::Full)?);
                        }
                    }
                }
            }
        }
        sessions.step();
        for (clients, message) in sessions.snapshots() {
            packet.clear();
            serde_json::to_writer(&mut packet, &message)?;
            if packet.len() <= MAX_MESSAGE {
                for client in clients {
                    server.send_message(client, STATE, packet.clone());
                }
            }
        }
        transport.send_packets(&mut server);
        if limit == Some(tick) {
            break;
        }
        deadline = (deadline + TICK).max(Instant::now());
    }
    Ok(())
}

pub(super) fn serve(
    mut room: Room,
    address: SocketAddr,
    advertised: SocketAddr,
    authentication: ServerAuthentication,
    limit: Option<u64>,
) -> io::Result<()> {
    let socket = UdpSocket::bind(address)?;
    let local = socket.local_addr()?;
    let mut transport = NetcodeServerTransport::new(
        ServerSetupConfig {
            current_time: now()?,
            max_token_lifetime: TOKEN_LIFETIME,
            max_clients: 2,
            protocol_id: PROTOCOL_ID,
            socket_addresses: vec![vec![advertised]],
            authentication,
        },
        NativeSocket::new(socket).map_err(io::Error::other)?,
    )?;
    let mut server = RenetServer::new(channels());
    println!("MIR Renet authority listening on {local}");
    let mut deadline = Instant::now();
    let mut previous = deadline;
    loop {
        thread::sleep(deadline.saturating_duration_since(Instant::now()));
        let started = Instant::now();
        let elapsed = started - previous;
        previous = started;
        server.update(elapsed);
        if let Err(errors) = transport.update(elapsed, &mut server) {
            for error in errors {
                eprintln!("Renet transport: {error}");
            }
        }
        while server.get_event().is_some() {}
        for seat in 0..2 {
            let client = seat as u64 + 1;
            let Some((_, peer)) = transport.client_addr(client) else {
                continue;
            };
            for (channel, quota) in [(CONTROL, 4), (STATE, 32)] {
                for _ in 0..quota {
                    let Some(bytes) = server.receive_message(client, channel) else {
                        break;
                    };
                    if bytes.len() > MAX_DATAGRAM {
                        continue;
                    }
                    let Ok(request) = serde_json::from_slice::<Request>(&bytes) else {
                        continue;
                    };
                    let valid = match &request {
                        Request::Join { seat: target, .. } => channel == CONTROL && *target == seat,
                        Request::Move { seat: target, .. } => channel == STATE && *target == seat,
                    };
                    if valid && let Some((_, reply)) = room.receive_request(peer, request) {
                        server.send_message(client, CONTROL, serde_json::to_vec(&reply)?);
                    }
                }
            }
        }
        room.step();
        for (seat, packet) in room.snapshots().into_iter().enumerate() {
            let client = seat as u64 + 1;
            if let Some((peer, reply)) = packet
                && transport
                    .client_addr(client)
                    .is_some_and(|(_, address)| address == peer)
            {
                server.send_message(client, STATE, serde_json::to_vec(&reply)?);
            }
        }
        transport.send_packets(&mut server);
        if limit == Some(room.state().tick) {
            return Ok(());
        }
        deadline = (deadline + TICK).max(Instant::now());
    }
}

pub(super) struct Client {
    client: RenetClient,
    transport: NetcodeClientTransport,
    previous: Instant,
    requested_seat: bool,
}

impl Client {
    pub(super) fn connect(token: ConnectToken) -> io::Result<Self> {
        let address = token
            .server_addresses
            .iter()
            .flatten()
            .next()
            .ok_or_else(|| io::Error::other("Connect token has no server address"))?;
        let socket = UdpSocket::bind(if address.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        })?;
        let socket = NativeSocket::new(socket).map_err(io::Error::other)?;
        let transport = NetcodeClientTransport::new(
            now()?,
            ClientAuthentication::Secure {
                connect_token: token,
            },
            socket,
        )
        .map_err(io::Error::other)?;
        let client = RenetClient::new(channels(), false);
        Ok(Self {
            client,
            transport,
            previous: Instant::now(),
            requested_seat: false,
        })
    }

    fn poll_message<T: serde::de::DeserializeOwned>(&mut self) -> io::Result<Option<T>> {
        let now = Instant::now();
        let elapsed = now - self.previous;
        self.previous = now;
        self.client.update(elapsed);
        self.transport.update(elapsed, &mut self.client).map_err(io::Error::other)?;
        self.transport.send_packets(&mut self.client).map_err(io::Error::other)?;
        self.client.receive_message(CONTROL)
            .or_else(|| self.client.receive_message(STATE))
            .map(|message| serde_json::from_slice(&message).map_err(io::Error::other))
            .transpose()
    }
}

pub(super) fn session_client(token: ConnectToken, ticks: u64, axes: [f32; 2]) -> io::Result<()> {
    if !(1..=3600).contains(&ticks) || !axes.into_iter().all(|axis| (-1.0..=1.).contains(&axis)) {
        return Err(io::Error::other("Expected 1–3600 ticks and movement axes in [-1, 1]"));
    }
    let mut client = Client::connect(token)?;
    let deadline = Instant::now() + Duration::from_secs(12 + ticks / 60);
    let mut assignment = None;
    let mut observed = None;
    while Instant::now() < deadline {
        let message = client.poll_message::<Message>()?;
        if client.transport.is_connected() && !client.requested_seat {
            client.client.send_message(CONTROL, serde_json::to_vec(&Command::Match)?);
            client.requested_seat = true;
        }
        if let Some(message) = message {
            match message {
                Message::Full => return Err(io::Error::other("MIR sessions are full")),
                Message::Seated { room, tick, .. } => {
                    assignment = Some((room, tick));
                    println!("{}", serde_json::to_string(&message)?);
                }
                Message::Snapshot(ref state)
                    if assignment.is_some_and(|(room, _)| room == state.room)
                        && observed.is_none_or(|previous| state.tick > previous) =>
                {
                    observed = Some(state.tick);
                    println!("{}", serde_json::to_string(&message)?);
                    let (_, start) = assignment.unwrap();
                    if state.tick >= start.saturating_add(ticks) {
                        return Ok(());
                    }
                    for tick in state.tick + 1..=state.tick + 8 {
                        client.client.send_message(STATE, serde_json::to_vec(&Command::Move {
                            room: state.room, tick, axes,
                        })?);
                    }
                }
                _ => {}
            }
        }
        thread::sleep(Duration::from_millis(2));
    }
    Err(io::Error::new(io::ErrorKind::TimedOut, "MIR session did not return the requested ticks"))
}

impl ReplayLink for Client {
    fn send(&mut self, request: &Request) -> io::Result<()> {
        let channel = if matches!(request, Request::Join { .. }) {
            if self.requested_seat || !self.transport.is_connected() {
                return Ok(());
            }
            self.requested_seat = true;
            CONTROL
        } else {
            STATE
        };
        self.client
            .send_message(channel, serde_json::to_vec(request)?);
        Ok(())
    }

    fn receive(&mut self) -> io::Result<Option<Reply>> {
        let started = Instant::now();
        while started.elapsed() < Duration::from_millis(100) {
            if let Some(message) = self.poll_message()? {
                return Ok(Some(message));
            }
            thread::sleep(Duration::from_millis(2));
        }
        Ok(None)
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.transport.disconnect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mir_engine::{Project, package::GamePackage};
    use mir_server::{AuthorityPackage, network::VERSION};

    #[test]
    fn reliable_join_and_unreliable_snapshot_share_the_authority_room() {
        let mut project = Project::new("Renet room".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        project.scene = serde_json::from_str(include_str!(
            "../../../examples/pressure-plate-room-network/scenes/main.mirscene"
        ))
        .unwrap();
        let mut game = GamePackage::new(project);
        game.record_pool_plan().unwrap();
        let authority = AuthorityPackage::from_game(game).unwrap();
        let keys = [uuid::Uuid::new_v4(), uuid::Uuid::new_v4()];
        let mut room = Room::new(&authority, keys).unwrap();
        let peer: SocketAddr = "127.0.0.1:40001".parse().unwrap();
        let mut server = RenetServer::new(channels());
        let mut client = server.new_local_client(1);
        let join = Request::Join {
            version: VERSION,
            seat: 0,
            key: keys[0],
            generation: 1,
        };
        client.send_message(CONTROL, serde_json::to_vec(&join).unwrap());
        server.process_local_client(1, &mut client).unwrap();
        let request = server.receive_message(1, CONTROL).unwrap();
        let (_, reply) = room.receive(peer, &request).unwrap();
        server.send_message(1, CONTROL, serde_json::to_vec(&reply).unwrap());
        for _ in 0..3 {
            room.step();
        }
        let snapshots = room.snapshots();
        let (_, snapshot) = snapshots[0].as_ref().unwrap();
        server.send_message(1, STATE, serde_json::to_vec(snapshot).unwrap());
        server.process_local_client(1, &mut client).unwrap();
        let received = client.receive_message(CONTROL).unwrap();
        assert!(matches!(
            serde_json::from_slice::<Reply>(&received).unwrap(),
            Reply::Joined { seat: 0, .. }
        ));
        let received = client.receive_message(STATE).unwrap();
        assert!(
            matches!(serde_json::from_slice::<Reply>(&received).unwrap(), Reply::Snapshot { state, .. } if state.tick == 3)
        );
    }
}
