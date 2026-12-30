mod udp;
mod renet;

use mir_engine::{
    package::{GamePackage, MAX_PACKAGE_BYTES, MAX_PROJECT_BYTES},
    runtime::exposure_trace,
};
use mir_server::{AuthorityPackage, AuthorityTick};
use std::{
    fs::File,
    io::{self, BufWriter, Read, Write},
    path::Path,
    time::{Duration, Instant},
};

fn read(path: &Path, limit: usize) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err("Input exceeds the authority file size limit".into());
    }
    Ok(bytes)
}

fn read_key(path: &Path) -> Result<uuid::Uuid, Box<dyn std::error::Error>> {
    Ok(std::str::from_utf8(&read(path, 64)?)?.trim().parse()?)
}

type NetcodeKey = [u8; renet2_netcode::NETCODE_KEY_BYTES];

fn netcode_key(path: &Path) -> Result<NetcodeKey, Box<dyn std::error::Error>> {
    read(path, renet2_netcode::NETCODE_KEY_BYTES)?
        .try_into()
        .map_err(|_| "Invalid Renet private key length".into())
}

fn save_new(output: &Path, write: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    let parent = output.parent().filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut staged = tempfile::NamedTempFile::new_in(parent)?;
    write(staged.as_file_mut())?;
    staged.as_file().sync_all()?;
    staged.persist_noclobber(output)?;
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [command] if command == "seat-key" => println!("{}", uuid::Uuid::new_v4()),
        [command, output] if command == "renet-key" => {
            let key: NetcodeKey = renet2_netcode::generate_random_bytes();
            save_new(Path::new(output), |file| file.write_all(&key))?;
        }
        [command, address, seat, key, output] if command == "renet-token" => {
            let address = address.to_str().ok_or("Address is not UTF-8")?.parse()?;
            let seat = seat.to_str().ok_or("Seat is not UTF-8")?.parse()?;
            let signing_key = netcode_key(Path::new(key))?;
            let token = renet::token(address, seat, &signing_key)?;
            save_new(Path::new(output), |file| token.write(file))?;
        }
        [command, address, client, key, output] if command == "session-token" => {
            let address = address.to_str().ok_or("Address is not UTF-8")?.parse()?;
            let client = client.to_str().ok_or("Client ID is not UTF-8")?.parse()?;
            let token = renet::session_token(address, client, &netcode_key(Path::new(key))?)?;
            save_new(Path::new(output), |file| token.write(file))?;
        }
        [command, world, config, address, advertised, private, rest @ ..]
            if command == "serve-sessions" && rest.len() <= 1 =>
        {
            let project = AuthorityPackage::decode(&read(Path::new(world), MAX_PROJECT_BYTES)?)?;
            let config = serde_json::from_slice(&read(Path::new(config), 16 * 1024)?)?;
            let sessions = mir_server::session::Sessions::new(project, config)?;
            let address = address.to_str().ok_or("Bind address is not UTF-8")?.parse()?;
            let advertised = advertised.to_str().ok_or("Server address is not UTF-8")?.parse()?;
            let limit = rest.first().map(|ticks| {
                exposure_trace::parse_tick_count(ticks.to_str().ok_or("Tick limit is not UTF-8")?)
                    .map(|ticks| ticks as u64)
            }).transpose()?;
            let authentication = renet2_netcode::ServerAuthentication::Secure {
                private_key: netcode_key(Path::new(private))?,
            };
            renet::serve_sessions(sessions, address, advertised, authentication, limit)?;
        }
        [command, token, ticks, x, y] if command == "client-sessions" => {
            let token = renet2_netcode::ConnectToken::read(&mut read(Path::new(token), 4096)?.as_slice())?;
            let ticks = ticks.to_str().ok_or("Tick count is not UTF-8")?.parse()?;
            let x = x.to_str().ok_or("X movement is not UTF-8")?.parse()?;
            let y = y.to_str().ok_or("Y movement is not UTF-8")?.parse()?;
            renet::session_client(token, ticks, [x, y])?;
        }
        [command, world, address, advertised, private, first, second, rest @ ..]
            if command == "serve-renet" && rest.len() <= 1 =>
        {
            let package = AuthorityPackage::decode(&read(Path::new(world), MAX_PROJECT_BYTES)?)?;
            let room = mir_server::network::Room::new(
                &package, [read_key(Path::new(first))?, read_key(Path::new(second))?],
            )?;
            let address = address.to_str().ok_or("Bind address is not UTF-8")?.parse()?;
            let advertised = advertised.to_str().ok_or("Server address is not UTF-8")?.parse()?;
            let limit = rest.first().map(|ticks| {
                exposure_trace::parse_tick_count(ticks.to_str().ok_or("Tick limit is not UTF-8")?)
                    .map(|ticks| ticks as u64)
            }).transpose()?;
            let authentication = renet2_netcode::ServerAuthentication::Secure {
                private_key: netcode_key(Path::new(private))?,
            };
            renet::serve(room, address, advertised, authentication, limit)?;
        }
        [command, token, key, generation, replay] if command == "client-renet" => {
            let token = renet2_netcode::ConnectToken::read(&mut read(Path::new(token), 4096)?.as_slice())?;
            let seat = token.client_id.checked_sub(1).filter(|id| *id < 2)
                .ok_or("Connect token has no MIR seat")? as usize;
            let generation = generation.to_str().ok_or("Generation is not UTF-8")?.parse()?;
            let inputs = udp::read_movement(File::open(replay)?)?;
            udp::replay(renet::Client::connect(token)?, seat, read_key(Path::new(key))?, generation, &inputs)?;
        }
        [command, world, address, ticks] if command == "serve" => {
            let package = AuthorityPackage::decode(&read(Path::new(world), MAX_PROJECT_BYTES)?)?;
            let address = address.to_str().ok_or("Address is not UTF-8")?.parse()?;
            let ticks = ticks.to_str().ok_or("Tick count is not UTF-8")?.parse()?;
            mir_server::network::serve(&package, address, ticks, io::stdout().lock())?;
        }
        [command, world, address, first, second, rest @ ..]
            if command == "serve" && rest.len() <= 1 =>
        {
            let package = AuthorityPackage::decode(&read(Path::new(world), MAX_PROJECT_BYTES)?)?;
            let room = mir_server::network::Room::new(
                &package,
                [read_key(Path::new(first))?, read_key(Path::new(second))?],
            )?;
            let address = address.to_str().ok_or("Address is not UTF-8")?.parse()?;
            let limit = rest
                .first()
                .map(|ticks| {
                    let ticks = ticks.to_str().ok_or("Tick limit is not UTF-8")?;
                    exposure_trace::parse_tick_count(ticks).map(|ticks| ticks as u64)
                })
                .transpose()?;
            udp::serve(room, address, limit)?;
        }
        [command, address, seat, key, generation, replay] if command == "client" => {
            let address = address.to_str().ok_or("Address is not UTF-8")?.parse()?;
            let seat = seat.to_str().ok_or("Seat is not UTF-8")?.parse()?;
            let generation = generation
                .to_str()
                .ok_or("Generation is not UTF-8")?
                .parse()?;
            let inputs = udp::read_movement(File::open(replay)?)?;
            udp::replay_client(
                address,
                seat,
                read_key(Path::new(key))?,
                generation,
                &inputs,
            )?;
        }
        [command, game, output] if command == "pack" => {
            let game = GamePackage::from_json(&read(Path::new(game), MAX_PACKAGE_BYTES)?)?;
            mir_compiler::analysis::check_repack(&game)?;
            let bytes = AuthorityPackage::from_game(game)?.encode()?;
            save_new(Path::new(output), |file| file.write_all(&bytes))?;
        }
        [command, world, replay] if command == "replay" => {
            let package = AuthorityPackage::decode(&read(Path::new(world), MAX_PROJECT_BYTES)?)?;
            let mut server = package.runtime()?;
            let inputs = package.read_replay(File::open(replay)?, |name| {
                eprintln!("Warning: ignoring undeclared action {name:?}. Check the authority project's input bindings.");
            })?;
            let deadline = Instant::now() + Duration::from_secs(60);
            let mut out = BufWriter::new(io::stdout().lock());
            exposure_trace::check_diagnostics(&server, 0, "mir-server")?;
            serde_json::to_writer(&mut out, &AuthorityTick::view(&server, 0))?;
            out.write_all(b"\n")?;
            for (index, input) in inputs.iter().enumerate() {
                if Instant::now() >= deadline {
                    return Err("Authority replay exceeded its time budget".into());
                }
                // read_replay validated all frame slots before the first output.
                server.step_frame(1. / 60., input);
                for notice in server.tick_diagnostics().iter().filter(|diagnostic| !diagnostic.is_error()) {
                    eprintln!("mir-server notice at tick {}: {notice}", index + 1);
                }
                exposure_trace::check_diagnostics(&server, index + 1, "mir-server")?;
                serde_json::to_writer(&mut out, &AuthorityTick::view(&server, index + 1))?;
                out.write_all(b"\n")?;
            }
            out.flush()?;
        }
        _ => return Err(concat!(
            "Usage:\n",
            "  mir-server pack <game.json> <authority.json>\n",
            "  mir-server replay <authority.json> <inputs.json>\n",
            "  mir-server serve <authority.json> <loopback:port> <ticks>\n",
            "  mir-server seat-key\n",
            "  mir-server serve <authority.json> <address> <seat-0.key> <seat-1.key> [ticks]\n",
            "  mir-server client <address> <seat> <seat.key> <generation> <inputs.json>\n",
            "  mir-server renet-key <private.key>\n",
            "  Start the server and wait for its listening address before issuing tokens.\n",
            "  mir-server serve-sessions <authority.json> <config.json> <bind:port> <server:port> <private.key> [ticks]\n",
            "  mir-server session-token <server:port> <client-id> <private.key> <token>\n",
            "  mir-server client-sessions <token> <ticks> <move-x> <move-y>\n",
            "  mir-server serve-renet <authority.json> <bind-address> <public-address> <private.key> <seat-0.key> <seat-1.key> [ticks]\n",
            "  mir-server renet-token <public-address> <seat> <private.key> <connect.token>\n",
            "  mir-server client-renet <connect.token> <seat.key> <generation> <inputs.json>"
        )
        .into()),
    }
    Ok(())
}
