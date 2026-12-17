use super::windows_to;
use crate::project::ProjectSession;
use mir_engine::{
    package,
    runtime::{Input, Runtime, events::Event, exposure_trace},
};
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

#[test]
#[ignore = "requires a native Windows player template and visible GPU output"]
fn windows_rooms_play_save_exit_restore_and_reach_the_same_ending() {
    let template = fs::read(
        std::env::var_os("MIR_TEST_NATIVE_PLAYER_FULL")
            .expect("Set MIR_TEST_NATIVE_PLAYER_FULL to the current mir-player.exe"),
    )
    .unwrap();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
    let scratch = tempfile::tempdir().unwrap();
    let evidence = std::env::var_os("MIR_RELEASE_PROOF_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| scratch.path().join("proof"));
    fs::create_dir_all(&evidence).unwrap();
    let evidence = evidence.canonicalize().unwrap();
    for name in ["pressure-plate-room"] {
        let source = fixtures.join(name);
        let local = scratch.path().join(name);
        copy_project(&source, &local);
        let session = ProjectSession::open(&local).unwrap();
        let release = scratch.path().join(format!("{name}-release"));
        fs::create_dir(&release).unwrap();
        let result = windows_to(
            &session.editor.project,
            &local,
            Some(&template),
            Some(&release),
        )
        .unwrap();
        let executable = PathBuf::from(result["executable"].as_str().unwrap());
        let game = package::read_game(&mut fs::File::open(&executable).unwrap())
            .unwrap()
            .unwrap();
        // The release folder holds the game and the third-party notices beside it.
        assert_eq!(fs::read_dir(&release).unwrap().count(), 2);
        assert_eq!(
            fs::read_to_string(release.join(super::THIRD_PARTY_NOTICES_NAME)).unwrap(),
            super::THIRD_PARTY_NOTICES
        );
        drop(session);

        let inputs =
            exposure_trace::read_inputs(fs::File::open(source.join("replay.json")).unwrap())
                .unwrap();
        let mut runtime = Runtime::new(&game.project).unwrap();
        let mut opened = None;
        let mut win = None;
        for (index, input) in inputs.iter().enumerate() {
            runtime.step(1. / 60., input.clone());
            if runtime
                .events
                .current()
                .iter()
                .any(|event| matches!(event, Event::DoorOpened { .. }))
            {
                opened.get_or_insert(index + 1);
            }
            if runtime.room_won() {
                win = Some(index + 1);
                break;
            }
        }
        let save_tick = opened.expect("door should open") + 10;
        let win_tick = win.expect("release should reach the exit");
        assert!(save_tick < win_tick);
        let proof = evidence.join(name);
        fs::create_dir_all(&proof).unwrap();
        let (prefix, suffix, whole) = (
            proof.join("prefix.json"),
            proof.join("suffix.json"),
            proof.join("whole.json"),
        );
        write_inputs(&prefix, &inputs[..save_tick]);
        write_inputs(&suffix, &inputs[save_tick..win_tick]);
        write_inputs(&whole, &inputs[..win_tick]);
        let save = proof.join("checkpoint");
        assert!(!save.exists(), "use a fresh proof folder");
        let resumed = proof.join("resumed-ending.png");
        let uninterrupted = proof.join("uninterrupted-ending.png");
        let play = |replay: &Path,
                    slot: &Path,
                    save_at: Option<usize>,
                    capture: Option<(usize, &Path)>| {
            let mut cmd = Command::new(&executable);
            cmd.current_dir(&release)
                .args(["--frames", "540", "--profile-inputs"])
                .arg(replay)
                .arg("--checkpoint-dir")
                .arg(slot);
            if let Some(tick) = save_at {
                cmd.arg("--save-at-replay-tick").arg(tick.to_string());
            }
            if let Some((tick, path)) = capture {
                cmd.arg("--capture-tick").arg(tick.to_string()).arg(path);
            }
            let output = cmd.output().unwrap();
            assert!(
                output.status.success(),
                "{name} replay {} exited with {}\n{}\n{}",
                replay.display(),
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        let first = play(&prefix, &save, Some(save_tick), None);
        assert!(fs::read_dir(&save).unwrap().any(|item| {
            item.unwrap()
                .path()
                .extension()
                .is_some_and(|ext| ext == "json")
        }));
        let second = play(&suffix, &save, None, Some((win_tick - save_tick, &resumed)));
        let baseline = play(
            &whole,
            &proof.join("fresh"),
            None,
            Some((win_tick, &uninterrupted)),
        );
        assert_eq!(fs::read(resumed).unwrap(), fs::read(uninterrupted).unwrap());
        println!(
            "{name}: {} bytes, checkpoint at {save_tick}, victory at {win_tick}",
            fs::metadata(&executable).unwrap().len()
        );
        print!("{first}{second}{baseline}");
    }
}

fn copy_project(source: &Path, destination: &Path) {
    fs::create_dir(destination).unwrap();
    for file in fs::read_dir(source).unwrap().map(Result::unwrap) {
        let name = file.file_name();
        if name == ".git" || name == ".mir" {
            continue;
        }
        if file.file_type().unwrap().is_dir() {
            copy_project(&file.path(), &destination.join(name));
        } else {
            fs::copy(file.path(), destination.join(name)).unwrap();
        }
    }
}

fn write_inputs(path: &Path, inputs: &[Input]) {
    let records: Vec<_> = inputs
        .iter()
        .map(|input| {
            let mut record = serde_json::to_value(input).unwrap();
            record["ticks"] = json!(1);
            record
        })
        .collect();
    fs::write(path, serde_json::to_vec(&records).unwrap()).unwrap();
}
