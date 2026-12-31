use mir_engine::{Project, package::GamePackage, runtime::exposure_trace};
use mir_server::{
    AuthorityPackage,
    network::{MAX_DATAGRAM, Reply, Request, Room, VERSION},
};
use std::{net::SocketAddr, time::Instant};
use uuid::Uuid;

const SCENE: &str =
    include_str!("../../../examples/pressure-plate-room-network/scenes/main.mirscene");
const TRACE_0: &[u8] = include_bytes!("../../../examples/pressure-plate-room-network/seat-0.json");
const TRACE_1: &[u8] = include_bytes!("../../../examples/pressure-plate-room-network/seat-1.json");

fn package() -> AuthorityPackage {
    let mut project = Project::new("Private project name".into(), "empty").unwrap();
    project.settings.two_dimensional = true;
    project.scene = serde_json::from_str(SCENE).unwrap();
    let mut game = GamePackage::new(project);
    game.record_pool_plan().unwrap();
    AuthorityPackage::from_game(game).unwrap()
}

fn address(port: u16) -> SocketAddr {
    ([127, 0, 0, 1], port).into()
}

fn receive(room: &mut Room, from: SocketAddr, message: &Request) -> Option<Reply> {
    room.receive(from, &serde_json::to_vec(message).unwrap())
        .map(|(_, reply)| reply)
}

fn join(
    room: &mut Room,
    seat: usize,
    key: Uuid,
    from: SocketAddr,
    generation: u64,
) -> (Uuid, mir_server::network::State) {
    match receive(
        room,
        from,
        &Request::Join {
            version: VERSION,
            seat,
            key,
            generation,
        },
    ) {
        Some(Reply::Joined { session, state, .. }) => (session, state),
        other => panic!("expected a joined reply, received {other:?}"),
    }
}

#[test]
fn two_seats_finish_once_with_loss_reordering_late_join_and_reconnection() {
    let keys = [Uuid::new_v4(), Uuid::new_v4()];
    let peers = [address(21001), address(21002), address(21003)];
    let mut room = Room::new(&package(), keys).unwrap();
    let (mut first_session, initial) = join(&mut room, 0, keys[0], peers[0], 1);
    assert_eq!(join(&mut room, 0, keys[0], peers[0], 1).0, first_session);
    assert!(matches!(
        receive(
            &mut room,
            peers[1],
            &Request::Join {
                version: VERSION + 1,
                seat: 1,
                key: keys[1],
                generation: 1
            }
        ),
        Some(Reply::Incompatible { version: VERSION })
    ));
    assert!(
        receive(
            &mut room,
            peers[1],
            &Request::Join {
                version: VERSION,
                seat: 0,
                key: keys[1],
                generation: 1
            }
        )
        .is_none()
    );
    assert!(room.receive(peers[1], &[0; MAX_DATAGRAM + 1]).is_none());

    let inputs = [TRACE_0, TRACE_1].map(|trace| exposure_trace::read_inputs(trace).unwrap());
    let mut delivered: [Option<mir_server::network::State>; 2] = [None; 2];
    let mut sent = [0; 2];
    let mut samples = Vec::new();
    let mut second = None;
    let mut first_peer = peers[0];
    for tick in 1..=280 {
        let started = Instant::now();
        if tick == 48 {
            let (session, late) = join(&mut room, 1, keys[1], peers[1], 1);
            assert_eq!(late.tick, tick - 1);
            assert!(late.door_open && late.door_openings == 1);
            assert_eq!(
                late.players[1], initial.players[1],
                "seat 0 cannot move seat 1"
            );
            second = Some(session);
        }
        if tick == 75 {
            // A queued command from the previous peer must not survive connection replacement.
            receive(
                &mut room,
                first_peer,
                &Request::Move {
                    version: VERSION,
                    seat: 0,
                    session: first_session,
                    tick: tick + 3,
                    axes: [-1., 0.],
                },
            );
            let previous = room.state();
            first_peer = peers[2];
            let (session, resumed) = join(&mut room, 0, keys[0], first_peer, 2);
            assert_eq!(resumed, previous);
            assert_ne!(session, first_session);
            assert!(
                receive(
                    &mut room,
                    peers[0],
                    &Request::Join {
                        version: VERSION,
                        seat: 0,
                        key: keys[0],
                        generation: 1,
                    }
                )
                .is_none()
            );
            receive(
                &mut room,
                peers[0],
                &Request::Move {
                    version: VERSION,
                    seat: 0,
                    session,
                    tick: tick + 1,
                    axes: [-1., 0.],
                },
            );
            receive(
                &mut room,
                first_peer,
                &Request::Move {
                    version: VERSION,
                    seat: 0,
                    session: first_session,
                    tick: tick + 2,
                    axes: [-1., 0.],
                },
            );
            first_session = session;
        }
        for (seat, connection) in [
            Some((first_peer, first_session)),
            second.map(|s| (peers[1], s)),
        ]
        .into_iter()
        .enumerate()
        {
            let Some((peer, session)) = connection else {
                continue;
            };
            // Send overlapping windows in reverse order, drop one transmission every eighth
            // tick, and include a conflicting duplicate. Earlier accepted inputs always win.
            for delivery in (0..=3).rev() {
                let target = tick + delivery;
                if (target + tick).is_multiple_of(8) {
                    continue;
                }
                let start = if seat == 0 { 1 } else { 52 };
                let axes = target
                    .checked_sub(start)
                    .and_then(|i| inputs[seat].get(i as usize))
                    .map_or([0.; 2], |input| [input.move_x, input.move_y]);
                receive(
                    &mut room,
                    peer,
                    &Request::Move {
                        version: VERSION,
                        seat,
                        session,
                        tick: target,
                        axes,
                    },
                );
                receive(
                    &mut room,
                    peer,
                    &Request::Move {
                        version: VERSION,
                        seat,
                        session,
                        tick: target,
                        axes: [-1., -1.],
                    },
                );
            }
        }
        room.step();
        if tick == 79 {
            assert_eq!(
                room.state().players[0].position,
                delivered[0].unwrap().players[0].position
            );
        }
        for (seat, packet) in room.snapshots().into_iter().enumerate() {
            let Some((peer, payload)) = packet else {
                continue;
            };
            assert_eq!(peer, if seat == 0 { first_peer } else { peers[1] });
            let json = serde_json::to_string(&payload).unwrap();
            assert!(
                json.len() <= MAX_DATAGRAM
                    && !json.contains("session")
                    && !json.contains("Private")
            );
            assert!(!keys.iter().any(|key| json.contains(&key.to_string())));
            sent[seat] += json.len();
            let Reply::Snapshot { state, .. } = serde_json::from_str(&json).unwrap() else {
                unreachable!()
            };
            // A lost snapshot is healed by the next full state.
            if !tick.is_multiple_of(12) {
                delivered[seat] = Some(state);
            }
        }
        samples.push(started.elapsed().as_micros());
    }
    let [first, second] = delivered.map(Option::unwrap);
    assert_eq!(first, second);
    assert!(first.finished(), "{first:?}");
    assert_eq!(first.door_openings, 1);
    samples.sort_unstable();
    let p99 = samples[(samples.len() * 99).div_ceil(100) - 1];
    println!(
        "Both seats finished at {:?}; simulated transport tick p99={p99} us, snapshot payload bytes={sent:?}",
        first.players
    );
}

#[test]
#[ignore = "requires local UDP sockets and three child processes"]
fn udp_authority_and_two_cli_clients_finish_the_same_room() {
    use std::{
        fs,
        net::UdpSocket,
        process::{Child, Command, Stdio},
        thread,
        time::Duration,
    };
    struct Server(Child);
    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let work = tempfile::tempdir().unwrap();
    let binary = env!("CARGO_BIN_EXE_mir-server");
    let world = work.path().join("authority.json");
    fs::write(&world, package().encode().unwrap()).unwrap();
    let keys = [0, 1].map(|seat| {
        let file = work.path().join(format!("{seat}.key"));
        fs::write(&file, Uuid::new_v4().to_string()).unwrap();
        file
    });
    let traces = [TRACE_0, TRACE_1].map(|bytes| {
        let file = tempfile::NamedTempFile::new_in(work.path()).unwrap();
        fs::write(file.path(), bytes).unwrap();
        file
    });
    let listener = UdpSocket::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    drop(listener);
    let server_log = tempfile::NamedTempFile::new_in(work.path()).unwrap();
    let server_errors = tempfile::NamedTempFile::new_in(work.path()).unwrap();
    let mut server = Server(
        Command::new(binary)
            .args(["serve", world.to_str().unwrap(), &address])
            .args(&keys)
            .arg("330")
            .stdout(server_log.reopen().unwrap())
            .stderr(server_errors.reopen().unwrap())
            .spawn()
            .unwrap(),
    );
    let client = |seat: usize| {
        Command::new(binary)
            .args([
                "client",
                &address,
                &seat.to_string(),
                keys[seat].to_str().unwrap(),
                "1",
                traces[seat].path().to_str().unwrap(),
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let first = client(0);
    thread::sleep(Duration::from_millis(800));
    let second = client(1);
    let players = [first, second].map(|child| {
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<mir_server::network::State>(&output.stdout).unwrap()
    });
    assert_eq!(players[0].players, players[1].players);
    assert!(
        players
            .iter()
            .all(|state| state.finished() && state.door_openings == 1)
    );
    let status = server.0.wait().unwrap();
    assert!(
        status.success(),
        "Authority exited with {status}\n{}",
        fs::read_to_string(server_errors.path()).unwrap()
    );
    let result = fs::read_to_string(server_log.path()).unwrap();
    assert!(result.contains("wall_tick_p99_us=") && result.contains("udp_payload_out_by_seat="));
    println!("{result}");
}
