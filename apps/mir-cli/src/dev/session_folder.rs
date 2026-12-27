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
