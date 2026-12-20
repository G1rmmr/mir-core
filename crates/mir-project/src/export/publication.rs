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

const LOCK_MAGIC: &[u8; 8] = b"MIRPUB01";

fn lock_path(output: &Path) -> Result<PathBuf, String> {
    let key = format!("{:x}", Sha256::digest(output.as_os_str().as_encoded_bytes()));
    Ok(std::env::temp_dir().join(format!("mir-game-publication-{key}.lock")))
}

fn open_lock(output: &Path) -> Result<File, String> {
    let path = lock_path(output)?;
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "android"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    if !metadata.is_file() {
        return Err("Publication lock is not a regular file".into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err("Publication lock must not be a reparse point".into());
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 {
            return Err("Publication lock must not be hard-linked".into());
        }
    }
    Ok(file)
}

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
        // A shared subdirectory of the OS temp directory can be owned by an
        // unrelated account and block every export. Use a direct, destination-
        // specific temp file instead, outside the output folder so failed builds
        // can clean up newly created directories. Keep the inode to avoid split locks.
        let mut lock = open_lock(&output)?;
        lock.lock().map_err(|error| error.to_string())?;
        if lock.metadata().map_err(|error| error.to_string())?.len() != 0 {
            let mut magic = [0; 8];
            lock.read_exact(&mut magic).map_err(|error| error.to_string())?;
            if &magic != LOCK_MAGIC {
                return Err("Output publication lock belongs to another file".into());
            }
        }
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
        lock.seek(SeekFrom::Start(0)).map_err(|error| error.to_string())?;
        lock.write_all(LOCK_MAGIC).map_err(|error| error.to_string())?;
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
        let mut magic = [0; 8];
        self.lock.read_exact(&mut magic).map_err(|error| error.to_string())?;
        if &magic != LOCK_MAGIC {
            return Err("Output publication lock changed during build".into());
        }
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

    #[test]
    fn destination_locks_are_independent_and_unrelated_files_are_preserved() {
        let directory = tempfile::tempdir().unwrap();
        let directory = directory.path().canonicalize().unwrap();
        let first = directory.join("one.json");
        let second = directory.join("two.json");
        let id = Uuid::new_v4();
        let publication = Publication::begin(&first, id).unwrap();
        assert!(lock_path(&first).unwrap().is_file());
        assert_ne!(lock_path(&first).unwrap(), lock_path(&second).unwrap());
        let sidecar = lock_path(&second).unwrap();
        fs::write(&sidecar, b"not owned by MIR").unwrap();
        assert!(Publication::begin(&second, id).is_err());
        assert_eq!(fs::read(&sidecar).unwrap(), b"not owned by MIR");
        drop(publication);
        fs::remove_file(lock_path(&first).unwrap()).unwrap();
        fs::remove_file(sidecar).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn publication_lock_cannot_follow_a_link() {
        let directory = tempfile::tempdir().unwrap();
        let directory = directory.path().canonicalize().unwrap();
        let output = directory.join("game.json");
        let victim = directory.join("unrelated");
        fs::write(&victim, b"unchanged").unwrap();
        std::os::unix::fs::symlink(&victim, lock_path(&output).unwrap()).unwrap();
        assert!(Publication::begin(&output, Uuid::new_v4()).is_err());
        assert_eq!(fs::read(&victim).unwrap(), b"unchanged");
        fs::remove_file(lock_path(&output).unwrap()).unwrap();
    }
}
