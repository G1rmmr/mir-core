use crate::Result;
use std::{
    env,
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};

pub(crate) const SESSION_FOLDER_COMMAND: &str = "--dev-session-folder";
const PREFIX: &str = "mir-dev-";

pub(super) struct SessionFolder {
    child: Child,
    path: PathBuf,
}

impl SessionFolder {
    pub(super) fn start() -> Result<Self> {
        let mut command = Command::new(env::current_exe().map_err(|error| error.to_string())?);
        command
            .arg(SESSION_FOLDER_COMMAND)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        // Keep cleanup running if a terminal sends an interrupt to the coordinator.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x08000000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut folder = Self {
            child: command
                .spawn()
                .map_err(|error| format!("Cannot start development session cleanup: {error}"))?,
            path: env::temp_dir(),
        };
        let mut name = String::new();
        let stdout = folder
            .child
            .stdout
            .take()
            .expect("session folder stdout is piped");
        BufReader::new(stdout)
            .read_line(&mut name)
            .map_err(|error| format!("Cannot read development session folder: {error}"))?;
        let name = name.trim_end_matches(['\r', '\n']);
        if !name.strip_prefix(PREFIX).is_some_and(|suffix| {
            !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
        }) {
            return Err("Could not create development session folder".into());
        }
        folder.path.push(name);
        Ok(folder)
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// The player only reads a generation after the marker becomes visible.
    /// Both files die with this session, so neither requires a disk flush for
    /// crash recovery. Keep durable writes for projects and exported files.
    pub(super) fn publish(&self, generation: u64, bytes: &[u8]) -> Result<PathBuf> {
        publish(&self.path, generation, bytes)
            .map_err(|e| format!("Cannot publish development generation {generation}: {e}"))
    }
}

fn publish(root: &Path, generation: u64, bytes: &[u8]) -> io::Result<PathBuf> {
    let package = root.join(format!("game-{generation}.json"));
    let mut data = tempfile::NamedTempFile::new_in(root)?;
    data.write_all(bytes)?;
    let mut marker = tempfile::NamedTempFile::new_in(root)?;
    write!(marker, "{generation}")?;
    data.persist_noclobber(&package)?;
    if let Err(error) = persist_marker(marker, &root.join("generation")) {
        let _ = std::fs::remove_file(&package);
        return Err(error);
    }
    Ok(package)
}

fn persist_marker(marker: tempfile::NamedTempFile, path: &Path) -> io::Result<()> {
    // A Windows reader without FILE_SHARE_DELETE can briefly prevent replacement.
    // Retry only the rename, keeping the old marker and both packages intact.
    #[cfg(windows)]
    let marker = {
        let mut marker = marker;
        for delay in [1, 2, 4, 8, 16, 32] {
            match marker.persist(path) {
                Ok(_) => return Ok(()),
                Err(e) if matches!(e.error.raw_os_error(), Some(5 | 32)) && path.is_file() => {
                    marker = e.file;
                    std::thread::sleep(std::time::Duration::from_millis(delay));
                }
                Err(e) => return Err(e.error),
            }
        }
        marker
    };
    marker.persist(path).map(|_| ()).map_err(|e| e.error)
}

impl Drop for SessionFolder {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

pub(crate) fn maintain_session_folder() -> Result<()> {
    let folder = tempfile::Builder::new()
        .prefix(PREFIX)
        .tempdir()
        .map_err(|error| format!("Cannot create development session folder: {error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(folder.path(), std::fs::Permissions::from_mode(0o700))
            .map_err(|e| e.to_string())?;
    }
    let name = folder
        .path()
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("Invalid development session folder name")?;
    {
        let mut stdout = io::stdout().lock();
        writeln!(stdout, "{name}")
            .and_then(|()| stdout.flush())
            .map_err(|error| error.to_string())?;
    }
    // EOF arrives when the coordinator closes the pipe or the OS terminates it.
    io::copy(&mut io::stdin().lock(), &mut io::sink()).map_err(|error| error.to_string())?;
    folder
        .close()
        .map_err(|error| format!("Cannot remove development session folder: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[cfg(windows)]
    #[test]
    fn a_reader_can_delay_but_never_partially_publish_a_generation() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let first = publish(root, 1, b"first").unwrap();
        let marker = root.join("generation");
        let reader = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&marker)
            .unwrap();
        assert!(publish(root, 2, b"blocked").is_err());
        assert_eq!(fs::read_to_string(&marker).unwrap(), "1");
        assert_eq!(fs::read(&first).unwrap(), b"first");
        assert_eq!(fs::read_dir(root).unwrap().count(), 2);

        let (ready, started) = std::sync::mpsc::sync_channel(0);
        let release = std::thread::spawn(move || {
            ready.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(10));
            drop(reader);
        });
        started.recv().unwrap();
        let next = publish(root, 2, b"second").unwrap();
        release.join().unwrap();
        assert_eq!(fs::read_to_string(marker).unwrap(), "2");
        assert_eq!(fs::read(first).unwrap(), b"first");
        assert_eq!(fs::read(next).unwrap(), b"second");
        assert_eq!(fs::read_dir(root).unwrap().count(), 3);
    }

    #[test]
    fn only_complete_packages_advance_the_marker() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let marker = root.join("generation");
        let first = publish(root, 1, b"first").unwrap();
        fs::write(root.join("game-2.json"), b"occupied").unwrap();
        assert!(publish(root, 2, b"second").is_err());
        assert_eq!(fs::read_to_string(&marker).unwrap(), "1");
        assert_eq!(fs::read(root.join("game-2.json")).unwrap(), b"occupied");
        let next = publish(root, 3, b"third").unwrap();
        assert_eq!(fs::read_to_string(&marker).unwrap(), "3");
        assert_eq!(fs::read(first).unwrap(), b"first");
        assert_eq!(fs::read(next).unwrap(), b"third");
        fs::remove_file(&marker).unwrap();
        fs::create_dir(&marker).unwrap();
        assert!(publish(root, 4, b"fourth").is_err());
        assert!(!root.join("game-4.json").exists());
        assert_eq!(fs::read_dir(root).unwrap().count(), 4);
    }
}
