//! Open a MIR game package and run it headless with only `mir-engine`.
//!
//! ```text
//! mir-headless-runner <game.json | game.exe> [inputs.json] [--ticks N]
//! ```
//!
//! Build a package with `mir build <project> -o game.json`. The program advances the
//! game at the fixed 60 Hz tick, feeding the recorded inputs when given, and prints the
//! state hash after the last tick. The same package and inputs give the same hash.

use mir_engine::{
    package::{self, GamePackage},
    runtime::{Runtime, checkpoint::state_hash, exposure_trace},
};
use std::{env, fs, process::ExitCode};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut paths = Vec::new();
    let mut ticks = 600;
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--ticks" {
            let value = args.next().ok_or("--ticks needs a number")?;
            ticks = exposure_trace::parse_tick_count(&value)?;
        } else {
            paths.push(arg);
        }
    }
    let [game, rest @ ..] = paths.as_slice() else {
        return Err("usage: mir-headless-runner <game.json | game.exe> [inputs.json] [--ticks N]".into());
    };
    let game = open(game)?;
    let inputs = match rest {
        [] => Vec::new(),
        [inputs] => exposure_trace::read_inputs(
            fs::File::open(inputs).map_err(|error| format!("{inputs}: {error}"))?,
        )?,
        _ => return Err("expected at most one inputs file".into()),
    };

    game.validate()?;
    let mut runtime = Runtime::new(&game.project)?;
    for tick in 0..ticks {
        exposure_trace::step(&mut runtime, &inputs, tick);
        exposure_trace::check_diagnostics(&runtime, tick + 1, "headless-runner")?;
    }
    println!("{ticks} ticks: state {}", state_hash(&runtime)?);
    Ok(())
}

/// Read a JSON package written by `mir build`, or the package inside an exported player.
fn open(path: &str) -> Result<GamePackage, String> {
    let bytes = fs::read(path).map_err(|error| format!("{path}: {error}"))?;
    if let Some(game) = package::read_game(&mut std::io::Cursor::new(&bytes))? {
        return Ok(game);
    }
    GamePackage::from_json(&bytes)
}
