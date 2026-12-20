//! Coordinate writers to one destination, including independent MIR processes.
use super::{GamePackage, MAX_PACKAGE_BYTES, project};
use crate::compiler::Cancellation;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};
use uuid::Uuid;

pub(super) struct Publication {
    output: PathBuf,
    lock: File,
    request: Uuid,
    previous: Option<[u8; 32]>,
}

impl Publication {
    pub(super) fn begin(output: &Path, project_id: Uuid) -> Result<Self, String> {
        Self::begin_from(output, project_id, None)
    }

    pub(super) fn begin_new(output: &Path, project_id: Uuid) -> Result<Self, String> {
        Self::begin_with(output, project_id, None, true)
    }

    pub(super) fn begin_from(
        output: &Path,
        project_id: Uuid,
        base: Option<[u8; 32]>,
    ) -> Result<Self, String> {
        Self::begin_with(output, project_id, base, false)
    }

    fn begin_with(
        output: &Path,
        project_id: Uuid,
        base: Option<[u8; 32]>,
        new_only: bool,
    ) -> Result<Self, String> {
        let name = output.file_name().ok_or("Choose a game data filename")?;
        let parent = output
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        let output = parent
            .canonicalize()
            .map_err(|error| error.to_string())?
            .join(name);
        let locks = std::env::temp_dir().join("mir-game-export-locks");
        fs::create_dir_all(&locks).map_err(|error| error.to_string())?;
        let key = format!(
            "{:x}",
            Sha256::digest(output.as_os_str().as_encoded_bytes())
        );
        let mut lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(locks.join(key))
            .map_err(|error| error.to_string())?;
        lock.lock().map_err(|error| error.to_string())?;
        let previous = match read_output(&output)? {
            Some(_) if new_only => {
                return Err("Canonical layout requires a new output file; keep the legacy package".into());
            }
            Some(bytes) => {
                let prior = GamePackage::from_json(&bytes)
                    .map_err(|_| "Output filename already belongs to a non-MIR file")?;
                if prior.project.id != project_id {
                    return Err("Output filename belongs to another MIR project".into());
                }
                Some(Sha256::digest(&bytes).into())
            }
            None => None,
        };
        if base.is_some() && previous != base {
            return Err("Patch base does not match the published game".into());
        }

        let request = Uuid::new_v4();
        lock.set_len(0).map_err(|error| error.to_string())?;
        lock.write_all(request.as_bytes())
            .map_err(|error| error.to_string())?;
        lock.unlock().map_err(|error| error.to_string())?;
        Ok(Self {
            output,
            lock,
            request,
            previous,
        })
    }

    pub(super) fn publish(
        mut self,
        bytes: &[u8],
        cancellation: &Cancellation,
    ) -> Result<(), String> {
        cancellation.checkpoint()?;
        let staged = project::stage_atomic_write(&self.output, bytes)?;
        self.lock.lock().map_err(|error| error.to_string())?;
        self.lock
            .seek(SeekFrom::Start(0))
            .map_err(|error| error.to_string())?;
        let mut latest = [0; 16];
        self.lock
            .read_exact(&mut latest)
            .map_err(|error| error.to_string())?;
        if latest != *self.request.as_bytes() {
            return Err("A newer game build superseded this output".into());
        }
        let current = read_output(&self.output)?.map(|bytes| Sha256::digest(bytes).into());
        if current != self.previous {
            return Err("Game output changed during build; export again to replace it".into());
        }
        cancellation.finish(|| {
            if self.previous.is_some() {
                staged.persist(&self.output)
            } else {
                staged.persist_noclobber(&self.output)
            }
            .map_err(|error| error.error.to_string())?;
            Ok(())
        })
    }
}

fn read_output(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => {
            project::read_limited(path, MAX_PACKAGE_BYTES as u64).map(Some)
        }
        Ok(_) => Err(format!(
            "Choose a regular file path for the output: {}",
            path.display()
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mir_engine::Project;

    #[test]
    fn cancellation_and_superseded_jobs_preserve_the_last_successful_output() {
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("game.json");
        let mut doc = Project::new("Last verified".into(), "empty").unwrap();
        let encode = |doc: &Project| GamePackage::new(doc.clone()).to_json().unwrap();
        let original = encode(&doc);
        fs::write(&output, &original).unwrap();

        let superseded = Publication::begin(&output, doc.id).unwrap();
        doc.name = "New successful result".into();
        let latest = encode(&doc);
        let next = Publication::begin(&directory.path().join("./game.json"), doc.id).unwrap();
        next.publish(&latest, &Cancellation::default()).unwrap();
        let error = superseded
            .publish(&original, &Cancellation::default())
            .unwrap_err();
        assert!(error.contains("superseded"), "{error}");

        let cancelled = Publication::begin(&output, doc.id).unwrap();
        let token = Cancellation::default();
        token.cancel();
        let error = cancelled.publish(&original, &token).unwrap_err();
        assert!(error.contains("cancelled"), "{error}");
        assert_eq!(fs::read(&output).unwrap(), latest);
    }

    #[test]
    fn a_destination_changed_outside_mir_is_preserved() {
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("game.json");
        let doc = Project::new("Exported".into(), "empty").unwrap();
        let first = GamePackage::new(doc.clone()).to_json().unwrap();
        fs::write(&output, &first).unwrap();
        let next = Publication::begin(&output, doc.id).unwrap();
        fs::write(&output, b"replaced while building").unwrap();
        let error = next.publish(&first, &Cancellation::default()).unwrap_err();
        assert!(error.contains("changed during build"), "{error}");
        assert_eq!(fs::read(&output).unwrap(), b"replaced while building");
    }
}
