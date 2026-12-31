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
    path::{Path, PathBuf},
};

/// Keep publication failures as native codes. Formatting io::Error itself may
/// allocate for an OS message, including on a full disk.
#[derive(Debug)]
pub enum SaveFailure<'a> {
    Message(&'a str),
    Encode(String),
    Publish(io::Error),
}

impl std::fmt::Display for SaveFailure<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Message(message) => f.write_str(message),
            Self::Encode(message) => f.write_str(message),
            Self::Publish(error) => {
                write!(f, "Checkpoint publication failed ({:?}", error.kind())?;
                if let Some(code) = error.raw_os_error() {
                    write!(f, ", OS error {code}")?;
                }
                f.write_str(")")
            }
        }
    }
}

pub struct Slot {
    publication: publication::Publication,
    game: String,
    last: Option<(usize, u64)>,
    trace: Trace,
    replay: Option<checkpoint::ReplayWorld>,
    published: [Option<(u64, checkpoint::ReplayPoint)>; 2],
    fingerprints: [Option<[u8; 32]>; 2],
    encoder: checkpoint::Encoder,
    record_error: Option<String>,
    progress_mode: bool,
    protected: [bool; 2],
    recovered: bool,
    // Keep ownership until all other slot fields have been dropped.
    _lock: DirectoryLock,
}

struct DirectoryLock {
    file: File,
}

impl DirectoryLock {
    fn acquire(directory: &Path) -> Result<Self, String> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(directory.join("checkpoint.lock"))
            .map_err(|error| error.to_string())?;
        file.try_lock()
            .map_err(|error| format!("Checkpoint directory is locked: {error}"))?;
        // Only a successful acquisition creates a guard that may unlock the file.
        Ok(Self { file })
    }
}

impl Drop for DirectoryLock {
    fn drop(&mut self) {
        // A concurrent fork can temporarily inherit this open file description.
        // Closing our descriptor alone may leave the exclusive lock held until exec.
        // Unlock explicitly while we still own it, including on initialization errors.
        if let Err(error) = self.file.unlock() {
            // Drop cannot return an error; do not panic during unwinding or remove
            // the lock file. File's own Drop will still close our handle.
            let _ = writeln!(io::stderr(), "Checkpoint directory unlock failed: {error}");
        }
    }
}

pub fn default_directory(project: &Project, name: Option<&str>) -> Result<PathBuf, String> {
    let directories = directories::ProjectDirs::from("", "MIR", "MIR Games")
        .ok_or("No per-user game data directory")?;
    if project.settings.save.is_some() {
        return Ok(directories.data_local_dir().join("saves")
            .join(project.id.to_string()).join(format!("slot-{}", name.unwrap_or("default"))));
    }
    Ok(directories
        .data_local_dir()
        .join("checkpoints")
        .join(project.id.to_string())
        .join(checkpoint::game_id(project)?))
}

/// Install an explicitly selected, detached checkpoint into an empty destination slot.
/// This is a maintenance operation, not part of live playback or ordinary slot recovery.
pub fn import_detached(directory: &Path, project: &Project, source: &Path) -> Result<u64, String> {
    let source = source.canonicalize().map_err(|error| error.to_string())?;
    let parent = source.parent().ok_or("Choose a detached checkpoint file")?;
    match fs::symlink_metadata(parent.join("checkpoint.lock")) {
        Ok(_) => return Err("Copy checkpoints out of the player's save directory before importing".into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.to_string()),
    }
    let bytes = read_import(&source)?;
    let game = if project.settings.save.is_some() { String::new() } else { checkpoint::game_id(project)? };
    let (generation, _, _) = checkpoint::restore(project, &game, &bytes)?;
    if generation == 0 || generation == u64::MAX {
        return Err("Invalid checkpoint generation for import".into());
    }

    fs::create_dir_all(directory).map_err(|error| error.to_string())?;
    let directory = directory.canonicalize().map_err(|error| error.to_string())?;
    let _lock = DirectoryLock::acquire(&directory)?;
    let publication = publication::Publication::new(&directory).map_err(|error| error.to_string())?;
    // Never call Slot::load to test emptiness: recovery can move damaged files.
    // A symlink, unreadable file or directory is a conflict too.
    let ensure_empty = || -> Result<(), String> {
        for index in 0..2 {
            match fs::symlink_metadata(publication.path(index)) {
                Ok(_) => return Err("Destination checkpoint slot already exists; choose a new slot".into()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.to_string()),
            }
        }
        Ok(())
    };
    ensure_empty()?;
    let mut staged = tempfile::NamedTempFile::new_in(&directory).map_err(|error| error.to_string())?;
    staged.write_all(&bytes).map_err(|error| error.to_string())?;
    staged.as_file().sync_all().map_err(|error| error.to_string())?;
    let written = read_import(staged.path())?;
    if written != bytes {
        return Err("Staged checkpoint did not match the verified source".into());
    }
    checkpoint::restore(project, &game, &written)?;
    ensure_empty()?;
    staged.persist_noclobber(publication.path(0)).map_err(|error| error.to_string())?;
    #[cfg(unix)]
    File::open(&directory).and_then(|file| file.sync_all()).map_err(|error| error.to_string())?;
    Ok(generation)
}

fn read_import(path: &Path) -> Result<Vec<u8>, String> {
    if !fs::metadata(path).map_err(|error| error.to_string())?.is_file() {
        return Err("Expected a regular checkpoint file".into());
    }
    let file = File::open(path).map_err(|error| error.to_string())?;
    if !file.metadata().map_err(|error| error.to_string())?.is_file() {
        return Err("Expected a regular checkpoint file".into());
    }
    let mut bytes = Vec::new();
    file.take((checkpoint::MAX_CHECKPOINT_BYTES + 1) as u64)
        .read_to_end(&mut bytes).map_err(|error| error.to_string())?;
    if bytes.len() > checkpoint::MAX_CHECKPOINT_BYTES {
        return Err("Checkpoint exceeds the file size limit".into());
    }
    Ok(bytes)
}

// A complete JSON envelope must close its object or sequence. Defer all
// other decisions, including version and game mismatches, to the engine.
fn incomplete_envelope(bytes: &[u8]) -> bool {
    !matches!(bytes.iter().rev().find(|b| !b.is_ascii_whitespace()), Some(b'}' | b']'))
}

impl Slot {
    pub fn prepare_replay(&mut self, project: &Project, live: &Runtime) -> Result<(), String> {
        self.encoder.prepare_worlds(live);
        self.replay = checkpoint::ReplayWorld::prepare(project)?;
        // Slot::open verified this generation before starting the player. Reuse
        // the validated trace even before the first save of the new session.
        if !self.progress_mode && self.replay.is_some()
            && let Some((index, generation)) = self.last
            && self.encoder.encode(&self.game, generation, &self.trace, live).is_ok()
        {
            self.published[index] = self.encoder.replay_point().map(|point| (generation, point));
        }
        Ok(())
    }

    // Progress is a snapshot, not a prefix of the recording. Validate
    // both candidates and keep the first on equal generations, like load().
    fn restore_progress(&mut self, project: &Project, live: &mut Runtime) -> bool {
        let Some(world) = self.replay.as_mut() else { return false };
        let mut best = None;
        let mut fingerprints = [None; 2];
        let mut damaged = None;
        let mut buffered = None;
        for (index, fingerprint) in fingerprints.iter_mut().enumerate() {
            let file = match self.publication.open_slot(index) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => return false,
            };
            let Ok(bytes) = self.encoder.read_slot(file) else { return false };
            buffered = Some(index);
            *fingerprint = Some(checkpoint::slot_digest(bytes));
            if incomplete_envelope(bytes) {
                damaged = Some(index);
                continue;
            }
            let candidate = if project.settings.save.is_some() {
                self.encoder.schema_generation(project)
            } else {
                self.encoder.scalar_generation(project, &self.game)
            };
            let Some(generation) = candidate else {
                if !self.encoder.slot_checksum_mismatch() {
                    // Unknown formats and foreign saves must retain protection.
                    return false;
                }
                damaged = Some(index);
                continue;
            };
            if best.is_none_or(|(_, old)| generation > old) {
                best = Some((index, generation));
            }
        }
        let Some((index, generation)) = best else { return false };
        if buffered != Some(index) {
            let Ok(file) = self.publication.open_slot(index) else { return false };
            let Ok(bytes) = self.encoder.read_slot(file) else { return false };
            if Some(checkpoint::slot_digest(bytes)) != fingerprints[index] {
                return false;
            }
        }
        let restored = if project.settings.save.is_some() {
            world.try_schema_progress(project, generation, live, &mut self.encoder)
        } else {
            world.try_scalar_progress(project, &self.game, generation, live, &mut self.encoder)
        };
        if !restored {
            return false;
        }
        if let Some(broken) = damaged {
            let _ = writeln!(io::stderr().lock(), "Recovered checkpoint generation {generation}. Damaged slot {broken}.");
        }
        self.protected = [false; 2];
        self.fingerprints = fingerprints;
        self.last = Some((index, generation));
        self.record_error = None;
        true
    }

    // Reuse a known prefix or validate one complete replacement in the spare
    // world. Ambiguous changes still need the full two-slot compatibility scan.
    pub fn restore_published(&mut self, project: &Project, live: &mut Runtime) -> bool {
        if self.progress_mode {
            return self.restore_progress(project, live);
        }
        let Some(replay) = self.replay.as_mut() else { return false };
        let mut replacement = None;
        let mut available = self.published;
        let mut damaged = None;
        let mut changed = None;
        for (index, expected) in self.fingerprints.iter().enumerate() {
            let file = match self.publication.open_slot(index) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    available[index] = None;
                    continue;
                }
                Err(_) => return false,
            };
            let Ok(bytes) = self.encoder.read_slot(file) else { return false };
            let digest = checkpoint::slot_digest(bytes);
            if Some(digest) != *expected {
                if self.protected[index] {
                    return false;
                }
                if let Some(first) = changed {
                    return self.restore_external_pair(project, live, [first, digest]);
                }
                changed = Some(digest);
                if incomplete_envelope(bytes) {
                    damaged = Some((index, "Incomplete"));
                } else {
                    replacement = Some((index, digest));
                }
                available[index] = None;
            }
        }
        if let Some((index, digest)) = replacement {
            let minimum = match self.last {
                None => 1,
                Some((latest, generation)) if latest == index => generation,
                Some((_, generation)) => {
                    let Some(next) = generation.checked_add(1) else { return false };
                    next
                }
            };
            // The scan may have reused the encoder buffer for the other slot.
            if index == 0 {
                let Ok(file) = self.publication.open_slot(index) else { return false };
                let Ok(bytes) = self.encoder.read_slot(file) else { return false };
                if checkpoint::slot_digest(bytes) != digest { return false; }
            }
            if let Some((generation, point)) = replay.try_replacement(
                project, &self.game, minimum, live, &mut self.trace, &mut self.encoder,
            ) {
                self.published = [None; 2];
                self.published[index] = Some((generation, point));
                self.fingerprints[index] = Some(digest);
                self.last = Some((index, generation));
                self.record_error = None;
                return true;
            }
            if !self.encoder.slot_checksum_mismatch() {
                return false;
            }
            damaged = Some((index, "Checksum mismatch in"));
        }
        let Some((latest, _)) = self.last else { return false };
        if self.published[latest].is_none() { return false; }
        let index = if available[latest].is_some() { latest } else { 1 - latest };
        let generation = if let Some((generation, point)) = available[index] {
            if !replay.try_restore(project, live, &mut self.trace, point, &mut self.encoder) {
                return false;
            }
            generation
        } else {
            // After reopening, only the latest generation has a bookmark.
            // An older recording need not be its prefix. Verify the unchanged
            // survivor independently before discarding the current trace.
            if index == latest || self.protected[index]
                || damaged.is_some_and(|(broken, _)| broken != latest)
            {
                return false;
            }
            let Some(expected) = self.fingerprints[index] else { return false };
            let Ok(file) = self.publication.open_slot(index) else { return false };
            let Ok(bytes) = self.encoder.read_slot(file) else { return false };
            if checkpoint::slot_digest(bytes) != expected { return false; }
            let Some((generation, point)) = replay.try_replacement(
                project, &self.game, 1, live, &mut self.trace, &mut self.encoder,
            ) else { return false };
            available[index] = Some((generation, point));
            generation
        };
        if let Some((broken, reason)) = damaged {
            let _ = writeln!(io::stderr().lock(), "Recovered checkpoint generation {generation}. {reason} slot {broken}.");
        }
        // A later generation on the discarded branch is no longer a prefix.
        if index != latest {
            self.fingerprints[latest] = None;
        }
        self.published = available;
        self.last = Some((index, generation));
        self.record_error = None;
        true
    }

    // Both slots changed during the session. Order canonical candidates by
    // generation, then verify the winner in the spare world. Leave uncertain
    // formats and failures to the compatibility scan without touching live state.
    fn restore_external_pair(
        &mut self,
        project: &Project,
        live: &mut Runtime,
        digests: [[u8; 32]; 2],
    ) -> bool {
        let Some(replay) = self.replay.as_mut() else { return false };
        let mut best = None;
        let mut damaged = None;
        let read = |index: usize, encoder: &mut checkpoint::Encoder| {
            let file = self.publication.open_slot(index).ok()?;
            let bytes = encoder.read_slot(file).ok()?;
            (checkpoint::slot_digest(bytes) == digests[index]).then(|| incomplete_envelope(bytes))
        };
        for index in 0..2 {
            let Some(incomplete) = read(index, &mut self.encoder) else { return false };
            if incomplete {
                damaged = Some(index);
                continue;
            }
            if let Some(generation) = self.encoder.replay_generation(&self.game) {
                if best.is_none_or(|(_, old)| generation > old) {
                    best = Some((index, generation));
                }
            } else if self.encoder.slot_checksum_mismatch() {
                damaged = Some(index);
            } else {
                return false;
            }
        }
        let Some((index, _)) = best else { return false };
        let mut buffered = 1;
        if damaged.is_none() {
            let other = 1 - index;
            // A valid header says nothing about replay compatibility. The
            // compatibility scan protects a losing slot if its replay fails.
            if (other != buffered && read(other, &mut self.encoder).is_none())
                || !replay.verify_replacement(project, &self.game, live, &mut self.encoder)
            {
                return false;
            }
            buffered = other;
        }
        if index != buffered && read(index, &mut self.encoder).is_none() {
            return false;
        }
        let Some((generation, point)) = replay.try_replacement(
            project, &self.game, 1, live, &mut self.trace, &mut self.encoder,
        ) else { return false };
        if let Some(broken) = damaged {
            let _ = writeln!(io::stderr().lock(), "Recovered checkpoint generation {generation}. Damaged slot {broken}.");
        }
        self.published = [None; 2];
        self.published[index] = Some((generation, point));
        self.fingerprints = digests.map(Some);
        self.last = Some((index, generation));
        self.record_error = None;
        true
    }

    pub fn open(directory: PathBuf, project: &Project) -> Result<(Self, Option<Runtime>), String> {
        fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
        let lock = DirectoryLock::acquire(&directory)?;
        // Initialize the diagnostic stream before the first in-game recovery.
        drop(io::stderr().lock());
        let mut slot = Self {
            publication: publication::Publication::new(&directory)
                .map_err(|error| error.to_string())?,
            game: if project.settings.save.is_some() { String::new() } else { checkpoint::game_id(project)? },
            last: None,
            trace: Trace::default(),
            replay: None,
            published: [None; 2],
            fingerprints: [None; 2],
            encoder: checkpoint::Encoder::new(project),
            record_error: None,
            progress_mode: project.settings.save.is_some() || project.settings.save_game_progress,
            protected: [false; 2],
            recovered: false,
            _lock: lock,
        };
        let runtime = slot.load(project)?;
        // Progress saves record no inputs, so they skip the run buffer reservation.
        if !slot.progress_mode {
            slot.trace.reserve_recording_capacity();
        }
        Ok((slot, runtime))
    }

    pub fn record(&mut self, action: Action) -> bool {
        if !self.progress_mode && self.record_error.is_none() {
            self.record_error = self.trace.record(action).err();
            if let Some(error) = &self.record_error {
                eprintln!("{error}. Use a project save schema to save beyond replay limits.");
                return true;
            }
        }
        false
    }

    pub fn take_recovered(&mut self) -> bool {
        std::mem::take(&mut self.recovered)
    }

    pub fn save(&mut self, runtime: &Runtime) -> Result<(), SaveFailure<'_>> {
        if let Some(error) = &self.record_error {
            return Err(SaveFailure::Message(error));
        }
        let (index, generation) = match self.last {
            Some((index, generation)) => (
                1 - index,
                generation
                    .checked_add(1)
                    .ok_or(SaveFailure::Message("Checkpoint generation exhausted"))?,
            ),
            None => (0, 1),
        };
        if self.protected[index] {
            return Err(SaveFailure::Message(
                "An unreadable or incompatible slot must be kept. Choose another save directory or slot.",
            ));
        }
        let bytes = self
            .encoder
            .encode(&self.game, generation, &self.trace, runtime)
            .map_err(SaveFailure::Encode)?;
        self.publication
            .publish(index, |file| file.write_all(bytes))
            .map_err(SaveFailure::Publish)?;
        if self.replay.is_some() {
            self.fingerprints[index] = Some(checkpoint::slot_digest(bytes));
            self.published[index] = self.encoder.replay_point().map(|point| (generation, point));
        }
        self.last = Some((index, generation));
        Ok(())
    }

    pub fn load(&mut self, project: &Project) -> Result<Option<Runtime>, String> {
        self.published = [None; 2];
        self.fingerprints = [None; 2];
        // At most one diagnostic and one damaged index per slot.
        let mut errors = [String::new(), String::new()];
        let mut error_count = 0;
        let mut damaged = [0; 2];
        let mut damaged_count = 0;
        let mut protected = [false; 2];
        let mut best = None;
        for index in 0..2 {
            let path = self.publication.path(index);
            let file = match File::open(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => {
                    errors[error_count] = format!("{}: {error}", path.display());
                    error_count += 1;
                    protected[index] = true;
                    continue;
                }
            };
            let bytes = match self.encoder.read_slot(file) {
                Ok(bytes) => bytes,
                Err(error) => {
                    errors[error_count] = format!("{}: {error}", path.display());
                    error_count += 1;
                    protected[index] = true;
                    continue;
                }
            };
            self.fingerprints[index] = Some(checkpoint::slot_digest(bytes));
            if incomplete_envelope(bytes) {
                damaged[damaged_count] = index;
                damaged_count += 1;
                let _ = writeln!(io::stderr().lock(), "Incomplete checkpoint: {}", path.display());
                continue;
            }
            match checkpoint::restore_slot(project, &self.game, bytes) {
                Ok((generation, trace, runtime)) => {
                    if best.as_ref().is_none_or(|(old, _, _, _)| generation > *old) {
                        best = Some((generation, index, trace, runtime));
                    }
                }
                Err(failure) => {
                    let error = match failure {
                        checkpoint::SlotFailure::Damaged(error) => {
                            damaged[damaged_count] = index;
                            damaged_count += 1;
                            error
                        }
                        checkpoint::SlotFailure::Protected(error) => {
                            protected[index] = true;
                            error
                        }
                    };
                    errors[error_count] = format!("{}: {error}", path.display());
                    error_count += 1;
                }
            }
        }
        let errors = &errors[..error_count];
        let damaged = &damaged[..damaged_count];
        self.protected = protected;
        if let Some((generation, index, trace, runtime)) = best {
            for error in errors {
                eprintln!("Recovered checkpoint generation {generation}. {error}");
            }
            self.last = Some((index, generation));
            self.trace.replace_recording(trace);
            if !self.progress_mode {
                self.trace.reserve_recording_capacity();
            }
            self.record_error = None;
            Ok(Some(runtime))
        } else if protected.contains(&true) {
            Err(format!("No compatible save. {}", errors.join(" | ")))
        } else {
            if !damaged.is_empty() {
                let backup = self.publication.backup(damaged).map_err(|error| {
                    format!("Could not back up damaged saves: {error}. {}", errors.join(" | "))
                })?;
                let _ = writeln!(io::stderr().lock(), "Damaged saves moved to {}. Starting with empty slots.", backup.display());
                for error in errors {
                    let _ = writeln!(io::stderr().lock(), "{error}");
                }
                self.recovered = true;
                self.last = None;
            }
            Ok(None)
        }
    }

    #[cfg(test)]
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

    // The audit is global, so run this case in its own process like allocator_controls.
    #[cfg(feature = "allocation-audit")]
    #[test]
    fn allocator_controls_failed_save() {
        use crate::allocation_audit::{self, Scope, Stage};
        const CHILD: &str = "MIR_PLAYER_SAVE_FAILURE_CONTROL";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    std::thread::current().name().unwrap(),
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(CHILD, "1")
                .env_remove("MIR_ALLOCATION_STACKS")
                .env_remove("MIR_UNIX_ALLOCATION_STACKS")
                .output()
                .unwrap();
            assert!(
                output.status.success() && String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .any(|line| line == "MIR allocation audit save samples=2 calls=0 bytes=0"),
                "{output:?}"
            );
            return;
        }
        let project = Project::new("Save failure".into(), "empty").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (mut slot, _) = Slot::open(dir.path().into(), &project).unwrap();
        let mut live = Runtime::new(&project).unwrap();
        live.prepare_deployment().unwrap();
        slot.prepare_replay(&project, &live).unwrap();
        slot.save(&live).unwrap();
        let original = fs::read(slot.path(0)).unwrap();
        // Occupy the next destination with a directory. Staging succeeds,
        // publication fails and the temporary file must be removed.
        fs::create_dir(slot.path(1)).unwrap();
        slot.protected[1] = true;
        let mut messages = io::Cursor::new([0u8; 512]);
        allocation_audit::start();
        {
            let _scope = Scope::enter(Stage::Save);
            let error = slot.save(&live).unwrap_err();
            assert!(matches!(error, SaveFailure::Message(_)));
            writeln!(messages, "{error}").unwrap();
        }
        slot.protected[1] = false;
        {
            let _scope = Scope::enter(Stage::Save);
            let error = slot.save(&live).unwrap_err();
            assert!(matches!(error, SaveFailure::Publish(_)));
            writeln!(messages, "{error}").unwrap();
        }
        allocation_audit::finish().unwrap();
        assert!(messages.position() > 0);
        assert_eq!(slot.last, Some((0, 1)));
        assert_eq!(fs::read(slot.path(0)).unwrap(), original);
        assert!(slot.path(1).is_dir());
        assert!(!fs::read_dir(dir.path()).unwrap().any(|item|
            item.unwrap().path().extension().is_some_and(|ext| ext == "tmp")
        ));
        fs::remove_dir(slot.path(1)).unwrap();
        slot.save(&live).unwrap();
        assert_eq!(slot.last, Some((1, 2)));
    }

    #[cfg(feature = "allocation-audit")]
    #[test]
    fn allocator_controls_checkpoint_round_trip() {
        use crate::allocation_audit::{self, Scope, Stage};
        const CHILD: &str = "MIR_PLAYER_CHECKPOINT_ROUND_TRIP";
        let Ok(mode) = std::env::var(CHILD) else {
            for mode in ["replay", "progress", "variables", "schema", "table", "schema_table", "routing", "transition", "routed_progress", "schema_buffer_limit", "schema_staging_exhausted", "schema_shared_budget", "schema_long_values_last", "external_pair", "external_damaged_pair", "external_formatted_pair", "external_formatted_damaged_pair", "external_named_pair"] {
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        std::thread::current().name().unwrap(),
                        "--nocapture",
                        "--test-threads=1",
                    ])
                    .env(CHILD, mode)
                    .env_remove("MIR_ALLOCATION_STACKS")
                    .env_remove("MIR_UNIX_ALLOCATION_STACKS")
                    .output()
                    .unwrap();
                let stdout = String::from_utf8_lossy(&output.stdout);
                let restore_only = mode.starts_with("external_") && mode != "external_named_pair";
                let restores = if restore_only { 1 } else { 2 };
                let restore = format!("MIR allocation audit restore samples={restores} calls=0 bytes=0");
                assert!(
                    output.status.success()
                        && (restore_only || stdout.lines().any(|l| l == "MIR allocation audit save samples=1 calls=0 bytes=0"))
                        && stdout.lines().any(|l| l == restore),
                    "{mode}: {output:?}"
                );
            }
            return;
        };
        let dense_lists = match mode.as_str() {
            "schema_buffer_limit" => Some((18, &["Profile"][..], 1024, 1024)),
            "schema_staging_exhausted" => Some((31, &["Profile"][..], 1024, 1024)),
            "schema_shared_budget" => Some((18, &["Archive", "Profile"][..], 1024, 1024)),
            "schema_long_values_last" => Some((64, &["Profile"][..], 256, 3072)),
            _ => None,
        };
        if let Some((rows, names, first_bytes, last_bytes)) = dense_lists {
            audit_schema_buffer_limit(rows, names, first_bytes, last_bytes);
            return;
        }
        if mode == "external_named_pair" {
            audit_named_replay();
            return;
        }
        if mode.starts_with("external_") {
            audit_first_external_pair(mode.contains("damaged"), mode.contains("formatted"));
            return;
        }
        let mut project = Project::new("Round trip".into(), "empty").unwrap();
        project.settings.save_game_progress = matches!(mode.as_str(), "progress" | "variables" | "table" | "routed_progress");
        let id = uuid::Uuid::new_v4();
        if matches!(mode.as_str(), "variables" | "schema") {
            project.settings.game_variables.insert(id, mir_engine::gameplay::Variable {
                name: "Score".into(), initial: 3.5,
            });
        }
        if mode == "schema" {
            project.settings.save = Some(serde_json::from_value(serde_json::json!({
                "version": 1, "variables": [id]
            })).unwrap());
        }
        let cell = mir_engine::game_state::Address {
            table: id,
            row: uuid::Uuid::new_v4(),
            field: uuid::Uuid::new_v4(),
        };
        if matches!(mode.as_str(), "table" | "schema_table") {
            use mir_engine::game_state::{Field, Table, Value};
            if mode == "schema_table" {
                project.settings.save = Some(serde_json::from_value(serde_json::json!({
                    "version": 1, "tables": [id]
                })).unwrap());
            }
            project.settings.state_tables.insert(id, Table {
                name: "Inventory".into(),
                capacity: 1,
                fields: vec![Field {
                    id: cell.field,
                    name: "Count".into(),
                    default: Value::Integer(7),
                }],
                initial_rows: std::collections::BTreeSet::from([cell.row]),
            });
        }
        let transition = matches!(mode.as_str(), "transition" | "routed_progress");
        if transition || mode == "routing" {
            let mut other = project.scene.clone();
            other.id = id;
            other.name = "Other".into();
            project.flow.scenes.push(other);
            project.flow.start = Some(if transition { id } else { project.scene.id });
            project.flow.start_loading = transition.then_some(project.scene.id);
        }
        let dir = tempfile::tempdir().unwrap();
        let (mut slot, _) = Slot::open(dir.path().into(), &project).unwrap();
        let mut live = Runtime::new(&project).unwrap();
        live.prepare_deployment().unwrap();
        slot.prepare_replay(&project, &live).unwrap();
        if transition {
            for _ in 0..35 {
                let input = mir_engine::runtime::Input::default();
                assert!(!slot.record(Action::Tick(input.clone())));
                live.step(1. / 60., input);
            }
            assert_eq!(live.active_scene().id, id);
        }
        slot.save(&live).unwrap();
        slot.record(Action::ToggleDebug);
        live.toggle_debug();
        slot.save(&live).unwrap();
        let mut bad = fs::read(slot.path(1)).unwrap();
        bad[16] = if bad[16] == b'a' { b'b' } else { b'a' };
        fs::write(slot.path(1), bad).unwrap();
        allocation_audit::start();
        {
            let _scope = Scope::enter(Stage::Restore);
            assert!(slot.restore_published(&project, &mut live));
            assert_eq!(slot.last, Some((0, 1)));
            assert!(!live.options.debug);
        }
        {
            let _scope = Scope::enter(Stage::Save);
            slot.save(&live).unwrap();
        }
        {
            let _scope = Scope::enter(Stage::Restore);
            assert!(slot.restore_published(&project, &mut live));
            assert_eq!(slot.last, Some((1, 2)));
        }
        allocation_audit::finish().unwrap();
        if transition {
            assert_eq!(live.active_scene().id, id);
        }
        if matches!(mode.as_str(), "table" | "schema_table") {
            assert_eq!(live.game_state(cell), Some(mir_engine::game_state::Value::Integer(7)));
        }
        if matches!(mode.as_str(), "variables" | "schema") {
            assert_eq!(live.game_variable(id), Some(3.5));
        }
    }

    #[cfg(feature = "allocation-audit")]
    fn audit_schema_buffer_limit(rows: usize, names: &[&str], first_bytes: usize, last_bytes: usize) {
        use crate::allocation_audit::{self, Scope, Stage};
        use serde_json::json;

        let mut project = Project::new("Expanded component lists".into(), "empty").unwrap();
        for &name in names {
            project.components.insert(name.into(), serde_json::from_value(json!({
                "fields": {
                    "labels": {"type": "list", "item": {"type": "string"}, "max": 64, "default": []}
                }
            })).unwrap());
        }
        project.settings.save = Some(serde_json::from_value(json!({
            "version": 1, "components": names
        })).unwrap());
        for (group, &name) in names.iter().enumerate() {
            for row in 0..rows {
                let mut entity = mir_engine::Entity::empty(name, [0.; 3]);
                entity.id = uuid::Uuid::from_u128((100 + group * rows + row) as u128);
                entity.components =
                    serde_json::from_value(json!({(name): {"labels": ["별"]}})).unwrap();
                project.scene.entities.push(entity);
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let (mut slot, _) = Slot::open(dir.path().into(), &project).unwrap();
        let mut live = Runtime::new(&project).unwrap();
        live.prepare_deployment().unwrap();
        slot.prepare_replay(&project, &live).unwrap();

        // The prepared world has one short label per entity. The save fills
        // all 64 positions, with larger labels last in UUID order when sizes differ.
        let mut saved_project = project.clone();
        let first = json!(vec!["a".repeat(first_bytes); 64]);
        let last = json!(vec!["a".repeat(last_bytes); 64]);
        for (row, entity) in saved_project.scene.entities.iter_mut().enumerate() {
            let labels = if row % rows >= 50 { &last } else { &first };
            entity.components.get_mut(names[row / rows]).unwrap()
                .insert("labels".into(), labels.clone());
        }
        let source = Runtime::new(&saved_project).unwrap();
        let expected = checkpoint::state_hash(&source).unwrap();
        assert_ne!(checkpoint::state_hash(&live).unwrap(), expected);
        let mut encoder = checkpoint::Encoder::new(&project);
        let bytes = encoder.encode(&slot.game, 3, &Trace::default(), &source).unwrap();
        fs::write(slot.path(0), bytes).unwrap();

        let restore = |slot: &mut Slot, live: &mut Runtime| {
            let _scope = Scope::enter(Stage::Restore);
            if !slot.restore_published(&project, live) {
                let mut restored = slot.load(&project).unwrap().unwrap();
                restored.prepare_deployment().unwrap();
                *live = restored;
            }
        };
        allocation_audit::start();
        restore(&mut slot, &mut live);
        assert_eq!(slot.last, Some((0, 3)));
        {
            let _scope = Scope::enter(Stage::Save);
            slot.save(&live).unwrap();
        }
        restore(&mut slot, &mut live);
        let audit = allocation_audit::finish();
        assert_eq!(slot.last, Some((1, 4)));
        assert_eq!(checkpoint::state_hash(&live).unwrap(), expected);
        drop(slot);
        let (reopened, runtime) = Slot::open(dir.path().into(), &project).unwrap();
        assert_eq!(reopened.last, Some((1, 4)));
        assert_eq!(checkpoint::state_hash(&runtime.unwrap()).unwrap(), expected);
        audit.unwrap();
    }

    #[cfg(feature = "allocation-audit")]
    fn audit_named_replay() {
        use crate::allocation_audit::{self, Scope, Stage};
        use mir_engine::runtime::Input;

        let mut project = Project::new("Named replay".into(), "empty").unwrap();
        project.settings.bindings.add("문열기").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (mut slot, _) = Slot::open(dir.path().into(), &project).unwrap();
        let mut live = Runtime::new(&project).unwrap();
        live.prepare_deployment().unwrap();
        slot.prepare_replay(&project, &live).unwrap();

        let mut trace = Trace::default();
        let mut source = Runtime::new(&project).unwrap();
        for index in 0..2 {
            let input = Input { actions: vec!["문열기".into()], ..Input::default() };
            trace.record(Action::Tick(input.clone())).unwrap();
            source.step(1. / 60., input);
            let bytes = checkpoint::encode(&slot.game, index as u64 + 1, &trace, &source).unwrap();
            fs::write(slot.path(index), reformat_replay(&bytes)).unwrap();
        }
        let expected = checkpoint::state_hash(&source).unwrap();
        allocation_audit::start();
        {
            let _scope = Scope::enter(Stage::Restore);
            assert!(slot.restore_published(&project, &mut live));
            assert_eq!(slot.last, Some((1, 2)));
        }
        {
            let _scope = Scope::enter(Stage::Save);
            slot.save(&live).unwrap();
        }
        {
            let _scope = Scope::enter(Stage::Restore);
            assert!(slot.restore_published(&project, &mut live));
        }
        allocation_audit::finish().unwrap();
        drop(slot);
        let (reopened, runtime) = Slot::open(dir.path().into(), &project).unwrap();
        assert_eq!(reopened.last, Some((0, 3)));
        assert_eq!(checkpoint::state_hash(&runtime.unwrap()).unwrap(), expected);
    }

    #[cfg(feature = "allocation-audit")]
    fn audit_first_external_pair(damaged: bool, formatted: bool) {
        use crate::allocation_audit::{self, Scope, Stage};

        let project = Project::new("External pair".into(), "empty").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (mut slot, initial) = Slot::open(dir.path().into(), &project).unwrap();
        assert!(initial.is_none());
        let mut live = Runtime::new(&project).unwrap();
        live.prepare_deployment().unwrap();
        slot.prepare_replay(&project, &live).unwrap();

        let mut trace = Trace::default();
        let mut older = checkpoint::encode(&slot.game, 4, &trace, &live).unwrap();
        trace.record(Action::ToggleDebug).unwrap();
        live.toggle_debug();
        let mut newer = checkpoint::encode(&slot.game, 5, &trace, &live).unwrap();
        live.toggle_debug();
        if formatted {
            older = reformat_replay(&older);
            newer = reformat_replay(&newer);
        }
        let (a, b, winner) = if damaged {
            (&newer[..20], older.as_slice(), (1, 4))
        } else {
            (newer.as_slice(), older.as_slice(), (0, 5))
        };
        fs::write(slot.path(0), a).unwrap();
        fs::write(slot.path(1), b).unwrap();

        allocation_audit::start();
        {
            let _scope = Scope::enter(Stage::Restore);
            if !slot.restore_published(&project, &mut live) {
                live = slot.load(&project).unwrap().unwrap();
                live.prepare_deployment().unwrap();
            }
        }
        allocation_audit::finish().unwrap();
        assert_eq!(slot.last, Some(winner));
        assert_eq!(live.options.debug, !damaged);
        assert_eq!(fs::read(slot.path(0)).unwrap(), a);
        assert_eq!(fs::read(slot.path(1)).unwrap(), b);
        let expected = checkpoint::state_hash(&live).unwrap();
        if !damaged {
            fs::remove_file(slot.path(0)).unwrap();
            assert!(slot.restore_published(&project, &mut live));
            assert_eq!(slot.last, Some((1, 4)));
            assert!(!live.options.debug);
            fs::write(slot.path(0), a).unwrap();
        }
        drop(slot);
        let (reopened, runtime) = Slot::open(dir.path().into(), &project).unwrap();
        assert_eq!(reopened.last, Some(winner));
        assert_eq!(checkpoint::state_hash(&runtime.unwrap()).unwrap(), expected);
    }

    fn reformat_replay(bytes: &[u8]) -> Vec<u8> {
        let envelope: serde_json::Value = serde_json::from_slice(bytes).unwrap();
        let record: serde_json::Value =
            serde_json::from_str(envelope["payload"].as_str().unwrap()).unwrap();
        let payload = serde_json::to_string_pretty(&record).unwrap();
        use std::fmt::Write as _;
        let mut digest = String::new();
        for byte in checkpoint::slot_digest(payload.as_bytes()) {
            write!(&mut digest, "{byte:02x}").unwrap();
        }
        let payload = serde_json::to_string(&payload).unwrap().replace("\\n", "\\u000a");
        format!(" {{\n \"pay\\u006coad\" : {payload},\n \"sha256\" : \"{digest}\"\n }}\n").into_bytes()
    }

    #[test]
    fn externally_replaced_pair_uses_the_latest_generation_present_on_disk() {
        let project = Project::new("External pair".into(), "empty").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (mut slot, _) = Slot::open(dir.path().into(), &project).unwrap();
        let mut live = Runtime::new(&project).unwrap();
        live.prepare_deployment().unwrap();
        slot.prepare_replay(&project, &live).unwrap();
        for _ in 0..3 {
            slot.save(&live).unwrap();
        }
        assert_eq!(slot.last, Some((0, 3)));

        let first = checkpoint::encode(&slot.game, 1, &Trace::default(), &live).unwrap();
        let mut source = Runtime::new(&project).unwrap();
        source.toggle_debug();
        let mut trace = Trace::default();
        trace.record(Action::ToggleDebug).unwrap();
        let second = checkpoint::encode(&slot.game, 2, &trace, &source).unwrap();
        fs::write(slot.path(0), first).unwrap();
        fs::write(slot.path(1), second).unwrap();

        assert!(slot.restore_published(&project, &mut live));
        assert_eq!(slot.last, Some((1, 2)));
        assert!(live.options.debug);
        slot.save(&live).unwrap();
        assert_eq!(slot.last, Some((0, 3)));
        drop(slot);
        let (again, runtime) = Slot::open(dir.path().into(), &project).unwrap();
        assert_eq!(again.last, Some((0, 3)));
        assert!(runtime.unwrap().options.debug);
    }

    #[test]
    fn external_pair_preserves_a_losing_slot_with_an_invalid_replay() {
        let project = Project::new("External pair".into(), "empty").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (mut slot, _) = Slot::open(dir.path().into(), &project).unwrap();
        let mut live = Runtime::new(&project).unwrap();
        live.prepare_deployment().unwrap();
        slot.prepare_replay(&project, &live).unwrap();
        let before = checkpoint::state_hash(&live).unwrap();

        let mut source = Runtime::new(&project).unwrap();
        source.toggle_settings();
        let mut trace = Trace::default();
        let invalid = reformat_replay(&checkpoint::encode(&slot.game, 4, &trace, &source).unwrap());
        trace.record(Action::ToggleSettings).unwrap();
        let valid = reformat_replay(&checkpoint::encode(&slot.game, 5, &trace, &source).unwrap());
        fs::write(slot.path(0), &valid).unwrap();
        fs::write(slot.path(1), &invalid).unwrap();

        assert!(!slot.restore_published(&project, &mut live));
        assert_eq!(checkpoint::state_hash(&live).unwrap(), before);
        let restored = slot.load(&project).unwrap().unwrap();
        assert_eq!(slot.last, Some((0, 5)));
        assert!(restored.options.opened);
        assert!(slot.save(&restored).is_err());
        assert_eq!(fs::read(slot.path(0)).unwrap(), valid);
        assert_eq!(fs::read(slot.path(1)).unwrap(), invalid);
    }

    #[test]
    fn first_external_replay_can_be_extended_and_reopened() {
        let project = Project::new("Import".into(), "empty").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (mut slot, initial) = Slot::open(dir.path().into(), &project).unwrap();
        assert!(initial.is_none());
        let mut live = Runtime::new(&project).unwrap();
        live.prepare_deployment().unwrap();
        slot.prepare_replay(&project, &live).unwrap();
        let first = checkpoint::encode(&slot.game, 4, &Default::default(), &live).unwrap();
        fs::write(slot.path(0), &first).unwrap();
        slot.record(Action::ToggleDebug);
        live.toggle_debug();
        assert!(slot.restore_published(&project, &mut live));
        assert!(!live.options.debug);
        assert_eq!(slot.last, Some((0, 4)));
        slot.record(Action::ToggleDebug);
        live.toggle_debug();
        slot.save(&live).unwrap();
        assert_eq!(fs::read(slot.path(0)).unwrap(), first);
        drop(slot);
        let (again, restored) = Slot::open(dir.path().into(), &project).unwrap();
        assert_eq!(again.last, Some((1, 5)));
        assert!(restored.unwrap().options.debug);
    }

    #[test]
    fn checksum_recovery_uses_verified_survivor_before_and_after_reopen() {
        let project = Project::new("Recover".into(), "empty").unwrap();
        for reopen in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (mut slot, _) = Slot::open(dir.path().into(), &project).unwrap();
            let mut live = Runtime::new(&project).unwrap();
            live.prepare_deployment().unwrap();
            slot.prepare_replay(&project, &live).unwrap();
            slot.save(&live).unwrap();
            slot.record(Action::ToggleDebug);
            live.toggle_debug();
            slot.save(&live).unwrap();
            if reopen {
                drop(slot);
                let (mut again, restored) = Slot::open(dir.path().into(), &project).unwrap();
                live = restored.unwrap();
                live.prepare_deployment().unwrap();
                again.prepare_replay(&project, &live).unwrap();
                slot = again;
            }
            assert!(live.options.debug);
            let mut bad = fs::read(slot.path(1)).unwrap();
            bad[16] = if bad[16] == b'a' { b'b' } else { b'a' };
            fs::write(slot.path(1), &bad).unwrap();
            assert!(slot.restore_published(&project, &mut live));
            assert_eq!(slot.last, Some((0, 1)));
            assert!(!live.options.debug);
            assert_eq!(fs::read(slot.path(1)).unwrap(), bad);
            slot.save(&live).unwrap();
            drop(slot);
            let (again, restored) = Slot::open(dir.path().into(), &project).unwrap();
            assert_eq!(again.last, Some((1, 2)));
            assert!(!restored.unwrap().options.debug);
        }
    }

    #[test]
    fn prepared_restore_checks_both_generations_and_preserves_an_unknown_replacement() {
        let project = Project::new("Resume".into(), "empty").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (mut slot, _) = Slot::open(dir.path().into(), &project).unwrap();
        let mut live = Runtime::new(&project).unwrap();
        live.prepare_deployment().unwrap();
        slot.prepare_replay(&project, &live).unwrap();
        let first = checkpoint::state_hash(&live).unwrap();
        slot.save(&live).unwrap();
        let frame = live.input_frame(&Default::default());
        slot.record(Action::Frame(frame));
        live.step_frame(1. / 60., &frame);
        slot.save(&live).unwrap();
        let newer = fs::read(slot.path(1)).unwrap();
        assert!(slot.restore_published(&project, &mut live));
        fs::write(slot.path(1), &newer[..20]).unwrap();
        assert!(slot.restore_published(&project, &mut live));
        assert_eq!(slot.last, Some((0, 1)));
        assert_eq!(checkpoint::state_hash(&live).unwrap(), first);
        let foreign = checkpoint::encode("foreign", 2, &Default::default(), &live).unwrap();
        fs::write(slot.path(1), foreign).unwrap();
        assert!(!slot.restore_published(&project, &mut live));
        assert_eq!(checkpoint::state_hash(&live).unwrap(), first);
        fs::write(slot.path(1), &newer).unwrap();
        assert!(slot.restore_published(&project, &mut live));
        assert_eq!(slot.last, Some((1, 2)));
        drop(slot);
        let (mut again, reopened) = Slot::open(dir.path().into(), &project).unwrap();
        assert_eq!(again.last, Some((1, 2)));
        let mut live = reopened.unwrap();
        live.prepare_deployment().unwrap();
        again.prepare_replay(&project, &live).unwrap();
        let expected = checkpoint::state_hash(&live).unwrap();
        again.record(Action::ToggleDebug);
        live.toggle_debug();
        assert!(again.restore_published(&project, &mut live));
        assert!(!live.options.debug);
        assert_eq!(checkpoint::state_hash(&live).unwrap(), expected);
        assert_eq!(fs::read(again.path(1)).unwrap(), newer);
    }

    const CHILD_PROJECT: &str = "MIR_CHECKPOINT_TEST_PROJECT";
    const CHILD_TEST: &str =
        "checkpoint::tests::restores_open_door_and_future_events_after_two_failed_publications";
    const INTERRUPT_DIRECTORY: &str = "MIR_TEST_INTERRUPT_SAVE_DIRECTORY";
    const INTERRUPT_TEST: &str = "checkpoint::tests::killed_publication_recovers_last_save";

    fn saved_project() -> Project {
        let mut project = Project::new("Save test".into(), "empty").unwrap();
        project.settings.save = Some(serde_json::from_str(r#"{"version":1}"#).unwrap());
        project
    }

    #[test]
    fn checkpoint_import_default_locations_separate_build_ids_and_named_slots() {
        use mir_engine::package::RuntimeLayout;
        let mut old = Project::new("Slot paths".into(), "empty").unwrap();
        old.settings.editor_grid_2d = Some(2.);
        let new = RuntimeLayout::CanonicalV1.project(&old).unwrap();
        let legacy = default_directory(&old, None).unwrap();
        let canonical = default_directory(&new, None).unwrap();
        assert_ne!(legacy, canonical);
        assert_eq!(canonical.file_name().unwrap(), std::ffi::OsStr::new(&checkpoint::game_id(&new).unwrap()));
        old.settings.save = Some(serde_json::from_str(r#"{"version":1}"#).unwrap());
        let new = RuntimeLayout::CanonicalV1.project(&old).unwrap();
        assert_eq!(default_directory(&old, None).unwrap(), default_directory(&new, None).unwrap());
        assert_eq!(default_directory(&new, Some("restored")).unwrap().file_name().unwrap(), "slot-restored");
        assert_ne!(default_directory(&new, None).unwrap(), default_directory(&new, Some("restored")).unwrap());
    }

    #[test]
    fn checkpoint_import_reopens_and_continues_without_touching_originals() {
        use mir_engine::package::RuntimeLayout;
        let directory = tempfile::tempdir().unwrap();
        for named in [false, true] {
            let mut legacy = Project::new("Import checkpoint".into(), "starter-2d").unwrap();
            legacy.settings.editor_grid_2d = Some(2.);
            if named {
                legacy.settings.save = Some(serde_json::from_str(r#"{"version":1}"#).unwrap());
            }
            let canonical = RuntimeLayout::CanonicalV1.project(&legacy).unwrap();
            let old_game = checkpoint::game_id(&legacy).unwrap();
            let runtime = Runtime::new(&legacy).unwrap();
            let original = checkpoint::Encoder::new(&legacy)
                .encode(&old_game, 7, &Trace::default(), &runtime).unwrap().to_vec();
            let migrated = checkpoint::migrate_layout_checkpoint(&legacy, &canonical, &original).unwrap();
            let detached = directory.path().join(format!("detached-{named}.json"));
            fs::write(&detached, &migrated).unwrap();
            let destination = directory.path().join(format!("destination-{named}"));
            assert_eq!(import_detached(&destination, &canonical, &detached).unwrap(), 7);
            let stored = destination.join("checkpoint-a.json");
            assert_eq!(fs::read(&stored).unwrap(), migrated);
            let (mut slot, restored) = Slot::open(destination.clone(), &canonical).unwrap();
            assert!(import_detached(&destination, &canonical, &detached).unwrap_err().contains("locked"));
            let restored = restored.unwrap();
            assert_eq!(slot.last, Some((0, 7)));
            slot.save(&restored).unwrap();
            assert_eq!(slot.last, Some((1, 8)));
            drop(slot);
            assert!(import_detached(&destination, &canonical, &detached).unwrap_err().contains("already exists"));
            assert_eq!(fs::read(&detached).unwrap(), migrated);
            assert_eq!(fs::read(&stored).unwrap(), migrated);
            let (slot, again) = Slot::open(destination, &canonical).unwrap();
            assert_eq!(slot.last, Some((1, 8)));
            assert_eq!(checkpoint::state_hash(&again.unwrap()).unwrap(), checkpoint::state_hash(&restored).unwrap());
        }
    }

    #[test]
    fn checkpoint_import_conflicts_and_invalid_input_never_replace_slots() {
        let directory = tempfile::tempdir().unwrap();
        let project = Project::new("Import refusal".into(), "empty").unwrap();
        let input = directory.path().join("copy.json");
        let bytes = checkpoint::encode(&checkpoint::game_id(&project).unwrap(), 1, &Trace::default(), &Runtime::new(&project).unwrap()).unwrap();
        fs::write(&input, &bytes).unwrap();
        let destination = directory.path().join("occupied");
        fs::create_dir(&destination).unwrap();
        let conflict = destination.join("checkpoint-b.json");
        fs::write(&conflict, b"damaged but protected").unwrap();
        assert!(import_detached(&destination, &project, &input).is_err());
        assert!(!destination.join("checkpoint-a.json").exists());
        assert_eq!(fs::read(&conflict).unwrap(), b"damaged but protected");
        assert_eq!(fs::read(&input).unwrap(), bytes);
        let fresh = directory.path().join("fresh");
        let wrong = Project::new("Wrong game".into(), "empty").unwrap();
        assert!(import_detached(&fresh, &wrong, &input).is_err());
        assert!(!fresh.exists());
        fs::write(&input, b"truncated").unwrap();
        assert!(import_detached(&fresh, &project, &input).is_err());
        assert!(!fresh.exists());
        fs::write(&input, &bytes).unwrap();
        fs::write(directory.path().join("checkpoint.lock"), b"").unwrap();
        assert!(import_detached(&fresh, &project, &input).is_err());
        assert!(!fresh.exists());
    }

    #[test]
    fn slot_lock_is_exclusive_until_drop_and_reopen_preserves_checkpoints() {
        use mir_engine::input::InputFrame;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        let project = Project::new("Lock lifetime".into(), "starter-2d").unwrap();
        let (mut slot, fresh) = Slot::open(path.into(), &project).unwrap();
        assert!(fresh.is_none());

        let mut runtime = Runtime::new(&project).unwrap();
        let frame = InputFrame { move_x: 1., ..Default::default() };
        for _ in 0..2 {
            assert!(!slot.record(Action::Frame(frame)));
            runtime.step_frame(1. / 60., &frame);
            slot.save(&runtime).unwrap();
        }
        assert_eq!(slot.last, Some((1, 2)));
        let expected = checkpoint::state_hash(&runtime).unwrap();
        let before = [fs::read(slot.path(0)).unwrap(), fs::read(slot.path(1)).unwrap()];

        // Model a descriptor inherited by a concurrent fork before exec without
        // spawning processes, relying on scheduling, or introducing sleeps.
        #[cfg(unix)]
        let inherited = slot._lock.file.try_clone().unwrap();

        // An unsuccessful contender must not release the first owner's lock.
        for _ in 0..2 {
            assert!(matches!(
                Slot::open(path.into(), &project),
                Err(error) if error.contains("Checkpoint directory is locked")
            ));
        }
        assert_eq!(fs::read(slot.path(0)).unwrap(), before[0]);
        assert_eq!(fs::read(slot.path(1)).unwrap(), before[1]);

        drop(slot);
        // The duplicated Unix descriptor is still alive at this point.
        let (mut reopened, restored) = Slot::open(path.into(), &project).unwrap();
        let restored = restored.unwrap();
        assert_eq!(reopened.last, Some((1, 2)));
        assert_eq!(checkpoint::state_hash(&restored).unwrap(), expected);
        assert_eq!(fs::read(reopened.path(0)).unwrap(), before[0]);
        assert_eq!(fs::read(reopened.path(1)).unwrap(), before[1]);

        #[cfg(unix)]
        drop(inherited);
        assert!(matches!(
            Slot::open(path.into(), &project),
            Err(error) if error.contains("Checkpoint directory is locked")
        ));

        // Publication still alternates generations without replacing the last good slot.
        reopened.save(&restored).unwrap();
        assert_eq!(reopened.last, Some((0, 3)));
        assert_eq!(fs::read(reopened.path(1)).unwrap(), before[1]);
        drop(reopened);
        let (final_slot, restored) = Slot::open(path.into(), &project).unwrap();
        assert_eq!(final_slot.last, Some((0, 3)));
        assert_eq!(checkpoint::state_hash(&restored.unwrap()).unwrap(), expected);
    }

    #[cfg(unix)]
    #[test]
    fn directory_lock_releases_on_initialization_error_with_duplicate_alive() {
        let directory = tempfile::tempdir().unwrap();
        let mut inherited = None;
        // Model error propagation after acquisition, before a Slot exists.
        let result = (|| -> Result<(), String> {
            let lock = DirectoryLock::acquire(directory.path())?;
            inherited = Some(lock.file.try_clone().unwrap());
            Err("initialization failed".into())
        })();
        assert_eq!(result, Err("initialization failed".into()));
        let lock = DirectoryLock::acquire(directory.path()).unwrap();
        drop(inherited);
        assert!(DirectoryLock::acquire(directory.path()).is_err());
        drop(lock);
        assert!(DirectoryLock::acquire(directory.path()).is_ok());
    }

    #[test]
    fn killed_publication_recovers_last_save() {
        if let Some(directory) = std::env::var_os(INTERRUPT_DIRECTORY) {
            let directory = PathBuf::from(directory);
            let project: Project = serde_json::from_slice(&fs::read(directory.join("project.json")).unwrap()).unwrap();
            let (slot, restored) = Slot::open(directory, &project).unwrap();
            assert!(restored.is_some());
            slot.publication.publish(1, |file| {
                file.write_all(b"{\"partial\":")?;
                file.sync_all()?;
                println!("MIR staging write ready");
                io::stdout().flush()?;
                loop {
                    std::thread::park();
                }
            }).unwrap();
            unreachable!();
        }
        use std::{io::BufRead, process::{Command, Stdio}, time::Duration};
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        let project = saved_project();
        fs::write(path.join("project.json"), serde_json::to_vec(&project).unwrap()).unwrap();
        let (mut slot, _) = Slot::open(path.into(), &project).unwrap();
        for index in 0..360_001 {
            assert!(!slot.record(Action::Tick(mir_engine::runtime::Input {
                jump: index % 2 == 0, ..Default::default()
            })));
        }
        slot.save(&Runtime::new(&project).unwrap()).unwrap();
        let previous = fs::read(slot.path(0)).unwrap();
        drop(slot);
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", INTERRUPT_TEST, "--nocapture"])
            .env(INTERRUPT_DIRECTORY, path)
            .stdout(Stdio::piped())
            .spawn().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        let output = std::thread::spawn(move || {
            for line in io::BufReader::new(stdout).lines().map_while(Result::ok) {
                if line.contains("MIR staging write ready") {
                    let _ = send.send(());
                    break;
                }
            }
        });
        let staged = receive.recv_timeout(Duration::from_secs(20));
        let stopped = child.kill();
        assert!(!child.wait().unwrap().success());
        output.join().unwrap();
        staged.expect("Child did not reach a partial staging write");
        stopped.unwrap();
        let (mut slot, restored) = Slot::open(path.into(), &project).unwrap();
        assert_eq!(slot.last, Some((0, 1)));
        assert_eq!(fs::read(slot.path(0)).unwrap(), previous);
        assert!(!slot.path(1).exists());
        slot.save(&restored.unwrap()).unwrap();
        assert_eq!(slot.last, Some((1, 2)));
    }

    #[test]
    fn unreadable_pair_is_backed_up_and_incompatible_saves_are_preserved() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        let project = saved_project();
        fs::write(path.join("checkpoint-a.json"), b"truncated a").unwrap();
        fs::write(path.join("checkpoint-b.json"), b"truncated b").unwrap();
        let (mut slot, flipped) = Slot::open(path.into(), &project).unwrap();
        assert!(flipped.is_none());
        assert!(slot.take_recovered());
        let backup = fs::read_dir(path).unwrap().filter_map(Result::ok)
            .find(|entry| entry.file_name().to_string_lossy().starts_with("damaged-")).unwrap().path();
        assert_eq!(fs::read(backup.join("checkpoint-a.json")).unwrap(), b"truncated a");
        assert_eq!(fs::read(backup.join("checkpoint-b.json")).unwrap(), b"truncated b");
        slot.save(&Runtime::new(&project).unwrap()).unwrap();
        drop(slot);
        let mut older = project.clone();
        older.settings.save = None;
        assert!(matches!(Slot::open(path.into(), &older), Err(error) if error.contains("No compatible save")));
        assert!(path.join("checkpoint-a.json").is_file());
        let (_, restored) = Slot::open(path.into(), &project).unwrap();
        assert!(restored.is_some());
    }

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
