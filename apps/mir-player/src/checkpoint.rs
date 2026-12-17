mod publication;
use mir_engine::{
    Project,
    runtime::{
        Runtime,
        checkpoint::{self, Action, Trace},
    },
};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::PathBuf,
};

pub struct Slot {
    publication: publication::Publication,
    _lock: File,
    game: String,
    last: Option<(usize, u64)>,
    trace: Trace,
    encoder: checkpoint::Encoder,
    record_error: Option<String>,
    progress_mode: bool,
}

pub fn default_directory(project: &Project) -> Result<PathBuf, String> {
    let directories = directories::ProjectDirs::from("", "MIR", "MIR Games")
        .ok_or("No per-user game data directory")?;
    Ok(directories
        .data_local_dir()
        .join("checkpoints")
        .join(project.id.to_string())
        .join(checkpoint::game_id(project)?))
}

impl Slot {
    pub fn open(directory: PathBuf, project: &Project) -> Result<(Self, Option<Runtime>), String> {
        fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(directory.join("checkpoint.lock"))
            .map_err(|error| error.to_string())?;
        lock.try_lock()
            .map_err(|error| format!("Checkpoint directory is locked: {error}"))?;
        let mut slot = Self {
            publication: publication::Publication::new(&directory)
                .map_err(|error| error.to_string())?,
            _lock: lock,
            game: checkpoint::game_id(project)?,
            last: None,
            trace: Trace::default(),
            encoder: checkpoint::Encoder::new(project),
            record_error: None,
            progress_mode: project.settings.save_game_progress,
        };
        let runtime = slot.load(project)?;
        // Progress saves record no inputs, so they skip the run buffer reservation.
        if !slot.progress_mode {
            slot.trace.reserve_recording_capacity();
        }
        Ok((slot, runtime))
    }

    pub fn record(&mut self, action: Action) {
        if !self.progress_mode && self.record_error.is_none() {
            self.record_error = self.trace.record(action).err();
        }
    }

    pub fn save(&mut self, runtime: &Runtime) -> Result<(), String> {
        if let Some(error) = &self.record_error {
            return Err(error.clone());
        }
        let (index, generation) = match self.last {
            Some((index, generation)) => (
                1 - index,
                generation
                    .checked_add(1)
                    .ok_or("Checkpoint generation exhausted")?,
            ),
            None => (0, 1),
        };
        let bytes = self
            .encoder
            .encode(&self.game, generation, &self.trace, runtime)?;
        self.publication
            .publish(index, |file| file.write_all(bytes))
            .map_err(|error| error.to_string())?;
        self.last = Some((index, generation));
        Ok(())
    }

    pub fn load(&mut self, project: &Project) -> Result<Option<Runtime>, String> {
        let mut errors = Vec::new();
        let mut best = None;
        for index in 0..2 {
            let path = self.path(index);
            let file = match File::open(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => {
                    errors.push(format!("{}: {error}", path.display()));
                    continue;
                }
            };
            let mut bytes = Vec::new();
            let read = file
                .take((checkpoint::MAX_CHECKPOINT_BYTES + 1) as u64)
                .read_to_end(&mut bytes)
                .map_err(|error| error.to_string());
            match read.and_then(|_| checkpoint::restore(project, &self.game, &bytes)) {
                Ok((generation, trace, runtime)) => {
                    if best.as_ref().is_none_or(|(old, _, _, _)| generation > *old) {
                        best = Some((generation, index, trace, runtime));
                    }
                }
                Err(error) => errors.push(format!("{}: {error}", path.display())),
            }
        }
        if let Some((generation, index, trace, runtime)) = best {
            for error in errors {
                eprintln!("Recovered checkpoint generation {generation}. {error}");
            }
            self.last = Some((index, generation));
            self.trace = trace;
            if !self.progress_mode {
                self.trace.reserve_recording_capacity();
            }
            self.record_error = None;
            Ok(Some(runtime))
        } else if errors.is_empty() {
            Ok(None)
        } else {
            Err(format!("No valid checkpoint. {}", errors.join(" | ")))
        }
    }

    fn path(&self, index: usize) -> &std::path::Path {
        self.publication.path(index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use mir_engine::runtime::{events::Event, exposure_trace};
    use mir_engine::{ComponentDefinition, FieldDefinition, FieldType, SystemDefinition};

    const CHILD_PROJECT: &str = "MIR_CHECKPOINT_TEST_PROJECT";
    const CHILD_TEST: &str =
        "checkpoint::tests::restores_open_door_and_future_events_after_two_failed_publications";

    fn add_inventory_rule(project: &mut Project) {
        let definition = |name: &str| ComponentDefinition {
            fields: [(
                name.into(),
                FieldDefinition {
                    kind: FieldType::Number,
                    default: 0.into(),
                },
            )]
            .into(),
        };
        project
            .components
            .insert("Inventory".into(), definition("keys"));
        project
            .components
            .insert("Rules".into(), definition("ready"));
        let actor = &mut project.scene.entities[0];
        actor
            .components
            .insert("Inventory".into(), [("keys".into(), 0.into())].into());
        actor
            .components
            .insert("Rules".into(), [("ready".into(), 0.into())].into());
        let path = "scripts/room.rs";
        project.systems.push(SystemDefinition {
            name: "RoomInventory".into(),
            script: path.into(),
            query: vec!["Inventory".into(), "Rules".into()],
            enabled: true,
            while_paused: false,
        });
        project.scripts.insert(
            path.into(),
            "use mir_script::prelude::*; pub fn on_update(_: &mut Game) {}".into(),
        );
        let wasm = wat::parse_str(r#"(module
            (import "mir_v1" "set_number" (func $set (param i32 i32 i32 i32 f64)))
            (memory (export "memory") 1)
            (data (i32.const 0) "InventorykeysRulesready")
            (func (export "mir_update") (param f32 f32 f32 i32)
                (if (i32.and (local.get 3) (i32.const 4)) (then
                    (call $set (i32.const 0) (i32.const 9) (i32.const 9) (i32.const 4) (f64.const 1))
                    (call $set (i32.const 13) (i32.const 5) (i32.const 18) (i32.const 5) (f64.const 1))))))"#).unwrap();
        project.rust_modules.insert(
            path.into(),
            base64::engine::general_purpose::STANDARD.encode(wasm),
        );
    }

    fn verify_inventory(runtime: &Runtime) {
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
        let actor = &runtime.snapshot().entities[0];
        assert_eq!(actor.components["Inventory"]["keys"], 1.0);
        assert_eq!(actor.components["Rules"]["ready"], 1.0);
    }

    #[test]
    fn restores_open_door_and_future_events_after_two_failed_publications() {
        if let Some(path) = std::env::var_os(CHILD_PROJECT) {
            let path = PathBuf::from(path);
            let project = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            let (slot, restored) = Slot::open(path.parent().unwrap().into(), &project).unwrap();
            let restored = restored.unwrap();
            verify_inventory(&restored);
            let envelope: serde_json::Value =
                serde_json::from_slice(&fs::read(slot.path(0)).unwrap()).unwrap();
            let payload: serde_json::Value =
                serde_json::from_str(envelope["payload"].as_str().unwrap()).unwrap();
            println!(
                "checkpoint v{} state {}",
                payload["version"],
                checkpoint::state_hash(&restored).unwrap()
            );
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let mut project = Project::new("Checkpoint fixture".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        project.scene = serde_json::from_str(include_str!(
            "../../../examples/pressure-plate-room/scenes/main.mirscene"
        ))
        .unwrap();
        add_inventory_rule(&mut project);
        // The child reads the project back through serde, which spells numbers as floats; a
        // project built in Rust has to match that for its checkpoint's game ID.
        project.canonicalize_numbers();
        let inputs = exposure_trace::read_inputs(
            include_bytes!("../../../examples/pressure-plate-room/replay.json").as_slice(),
        )
        .unwrap();
        let (mut slot, fresh) = Slot::open(directory.path().into(), &project).unwrap();
        assert!(fresh.is_none());
        assert!(Slot::open(directory.path().into(), &project).is_err());
        let mut uninterrupted = Runtime::new(&project).unwrap();
        let collect_key = mir_engine::runtime::Input {
            clicked_button: Some(project.scene.entities[0].id),
            ..Default::default()
        };
        slot.record(Action::Tick(collect_key.clone()));
        uninterrupted.step(1. / 60., collect_key);
        verify_inventory(&uninterrupted);
        let mut consumed = 0;
        for (index, input) in inputs.iter().enumerate() {
            slot.record(Action::Tick(input.clone()));
            uninterrupted.step(1. / 60., input.clone());
            if uninterrupted
                .events
                .current()
                .iter()
                .any(|event| matches!(event, Event::DoorOpened { .. }))
            {
                consumed = index + 1;
                break;
            }
        }
        assert!(consumed > 0, "The fixture has to open the door");
        slot.save(&uninterrupted).unwrap();
        let expected = checkpoint::state_hash(&uninterrupted).unwrap();
        slot.save(&uninterrupted).unwrap();
        fs::write(slot.path(1), b"{\"partial\":").unwrap();
        drop(slot);

        let fixture = directory.path().join("fixture.json");
        fs::write(&fixture, serde_json::to_vec(&project).unwrap()).unwrap();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", CHILD_TEST, "--nocapture"])
            .env(CHILD_PROJECT, &fixture)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success() && stdout.contains(&format!("checkpoint v2 state {expected}")),
            "{stdout}\n{}",
            String::from_utf8_lossy(&child.stderr)
        );
        println!("Cold restart: checkpoint v2 state {expected}");

        let (mut slot, restored) = Slot::open(directory.path().into(), &project).unwrap();
        let mut restored = restored.unwrap();
        assert_eq!(slot.last, Some((0, 1)));
        assert_eq!(checkpoint::state_hash(&restored).unwrap(), expected);
        let retained = fs::read(slot.path(0)).unwrap();
        let failure = slot.publication.publish(0, |file| {
            file.write_all(b"interrupted")?;
            Err(io::Error::from(io::ErrorKind::StorageFull))
        })
        .unwrap_err();
        assert_eq!(failure.kind(), io::ErrorKind::StorageFull);
        assert_eq!(fs::read(slot.path(0)).unwrap(), retained);
        fs::remove_file(slot.path(1)).unwrap();
        fs::create_dir(slot.path(1)).unwrap();
        assert!(slot.save(&restored).is_err());
        assert_eq!(
            checkpoint::state_hash(&slot.load(&project).unwrap().unwrap()).unwrap(),
            expected
        );

        let mut rewards = 0;
        for input in inputs.into_iter().skip(consumed) {
            uninterrupted.step(1. / 60., input.clone());
            restored.step(1. / 60., input);
            assert_eq!(uninterrupted.events.current(), restored.events.current());
            rewards += restored
                .events
                .current()
                .iter()
                .filter(|event| matches!(event, Event::AchievementUnlocked { .. }))
                .count();
        }
        assert!(rewards > 0, "The replay has to exercise the victory reward");
        assert_eq!(
            checkpoint::state_hash(&uninterrupted).unwrap(),
            checkpoint::state_hash(&restored).unwrap()
        );
    }
}
