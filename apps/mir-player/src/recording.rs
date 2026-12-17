//! Opt-in capture of the exact live frames passed to the fixed simulation.
//! Checkpoint and settings commands have no representation in this replay format.
use mir_engine::{input::InputFrame, runtime::exposure_trace};
use std::{fs, io, path::PathBuf};

pub(super) struct Recording {
    destination: PathBuf,
    frames: Vec<InputFrame>,
}

/// Fail before launching a window if the destination is already taken. The
/// final publish must also refuse any file created while the player was open.
pub(super) fn destination(path: PathBuf) -> Result<PathBuf, String> {
    let path = std::path::absolute(path).map_err(|e| e.to_string())?;
    match fs::symlink_metadata(&path) {
        Ok(_) => return Err(format!("Refusing to overwrite {}", path.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("Cannot inspect {}: {error}", path.display())),
    }
    if !path.parent().is_some_and(|parent| parent.is_dir()) {
        return Err(format!("Choose an existing folder for {}", path.display()));
    }
    Ok(path)
}

impl Recording {
    pub fn new(destination: PathBuf) -> Self {
        Self {
            destination,
            frames: Vec::with_capacity(exposure_trace::MAX_TICKS),
        }
    }

    pub fn push(&mut self, input: InputFrame) -> Result<(), &'static str> {
        if self.frames.len() == exposure_trace::MAX_TICKS {
            return Err("Input recording exceeds 36,000 ticks. No recording was written.");
        }
        self.frames.push(input);
        Ok(())
    }

    /// Encode only on a clean shutdown. A failed encode, interrupted write or
    /// conflicting destination must leave the requested path untouched.
    pub fn finish(self) -> Result<(), String> {
        let path = self.destination;
        let error = |e: io::Error| format!("Cannot save recording {}: {e}", path.display());
        let mut temp =
            tempfile::NamedTempFile::new_in(path.parent().ok_or("Missing recording folder")?)
                .map_err(error)?;
        exposure_trace::write_frames(temp.as_file_mut(), &self.frames)
            .map_err(|e| format!("Cannot encode recording {}: {e}", path.display()))?;
        temp.as_file().sync_all().map_err(error)?;
        temp.persist_noclobber(&path).map_err(|e| error(e.error))?;
        println!(
            "Recorded {} input ticks to {}",
            self.frames.len(),
            path.display()
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Bindings, KeyCode, Options, controls::Controls, read_replay};
    use std::{ffi::OsString, path::Path};

    fn parse(path: &Path, extra: &[&str]) -> Result<Options, String> {
        Options::parse(
            [
                OsString::from("--record-inputs"),
                path.as_os_str().to_owned(),
            ]
            .into_iter()
            .chain(extra.iter().copied().map(OsString::from)),
        )
    }

    #[test]
    fn recording_is_opt_in_and_requires_a_fresh_live_session() {
        assert!(Options::parse([]).unwrap().record_inputs.is_none());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new.json");
        for incompatible in [
            &["--smoke"][..],
            &["--help"],
            &["--capabilities"],
            &["--probe-graphics"],
            &["--trace-exposures", "2"],
            &["--frames", "20"],
            &["--benchmark-fx"],
            &["--profile-inputs", "trace.json", "--replay-ticks", "10"],
            &["--checkpoint-dir", "saves"],
            &["--record-inputs", "second.json"],
        ] {
            assert!(parse(&path, incompatible).is_err(), "{incompatible:?}");
        }
        for missing in [vec!["--record-inputs"], vec!["--record-inputs", "--smoke"]] {
            assert!(Options::parse(missing.into_iter().map(OsString::from)).is_err());
        }
        assert!(!path.exists());
    }

    #[test]
    fn records_live_actions_and_committed_utf8_in_v2_on_close() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("동작 기록.json");
        let options = parse(&path, &["game.json"]).unwrap();
        let mut recording = options.record_inputs.map(Recording::new).unwrap();
        let mut bindings = Bindings::default();
        bindings.add("interact").unwrap();
        bindings.0.last_mut().unwrap().keys[0] = Some("KeyE".into());
        let mut controls = Controls::new(&bindings);
        controls.key(&bindings, false, KeyCode::KeyE, true);
        controls.text("한글🎮");
        let first = controls.tick(&bindings, false);
        let second = controls.tick(&bindings, false);
        assert!(first.actions.contains(0) && second.actions.contains(0));
        assert_eq!(first.device.text(), "한글🎮");
        assert_eq!(second.device.text(), "");
        for frame in [first, second, second] {
            recording.push(frame).unwrap();
        }
        assert!(!path.exists());
        recording.finish().unwrap();
        let json: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(json["version"], 2);
        assert_eq!(json["segments"][1]["ticks"], 2);
        assert_eq!(
            read_replay(&path, &bindings).unwrap(),
            [first, second, second]
        );
    }

    #[test]
    fn existing_and_concurrently_created_files_are_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("existing.json");
        let mut recording = Recording::new(destination(path.clone()).unwrap());
        recording.push(InputFrame::default()).unwrap();
        fs::write(&path, b"existing content").unwrap();
        assert!(parse(&path, &[]).is_err());
        assert!(recording.finish().is_err());
        assert_eq!(fs::read(&path).unwrap(), b"existing content");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn capture_is_bounded_and_does_not_publish_an_empty_or_aborted_run() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aborted.json");
        assert!(Recording::new(path.clone()).finish().is_err());
        let mut recording = Recording::new(path.clone());
        let base = recording.frames.as_ptr();
        for _ in 0..exposure_trace::MAX_TICKS {
            recording.push(InputFrame::default()).unwrap();
        }
        assert!(recording.push(InputFrame::default()).is_err());
        assert_eq!(recording.frames.as_ptr(), base);
        drop(recording);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
