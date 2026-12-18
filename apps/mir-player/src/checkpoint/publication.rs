//! Checkpoints are staged and synced in the destination directory before replacing a slot.
use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};

struct SavePath {
    path: PathBuf,
    #[cfg(windows)]
    wide: Vec<u16>,
}

impl SavePath {
    fn new(path: PathBuf) -> Self {
        #[cfg(windows)]
        let wide = {
            use std::os::windows::ffi::OsStrExt;
            path.as_os_str().encode_wide().chain(Some(0)).collect()
        };
        Self {
            path,
            #[cfg(windows)]
            wide,
        }
    }
}

pub(super) struct Publication {
    staging: SavePath,
    slots: [SavePath; 2],
    #[cfg(unix)]
    directory: File,
}

impl Publication {
    pub fn new(directory: &Path) -> io::Result<Self> {
        let directory = directory.canonicalize()?;
        Ok(Self {
            staging: SavePath::new(
                directory.join(format!(".checkpoint-{}.tmp", uuid::Uuid::new_v4())),
            ),
            slots: ["checkpoint-a.json", "checkpoint-b.json"]
                .map(|name| SavePath::new(directory.join(name))),
            #[cfg(unix)]
            directory: File::open(directory)?,
        })
    }

    pub fn path(&self, index: usize) -> &Path {
        &self.slots[index].path
    }

    pub fn backup(&self, indices: &[usize]) -> io::Result<PathBuf> {
        let directory = self.path(0).parent().expect("absolute slot path");
        let backup = directory.join(format!("damaged-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&backup)?;
        for &index in indices {
            let path = self.path(index);
            fs::rename(path, backup.join(path.file_name().expect("slot filename")))?;
        }
        #[cfg(unix)]
        {
            File::open(&backup)?.sync_all()?;
            self.directory.sync_all()?;
        }
        Ok(backup)
    }

    pub fn publish(
        &self,
        index: usize,
        write: impl FnOnce(&mut File) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut file = self.create_staging()?;
        let result = write(&mut file).and_then(|()| file.sync_all());
        drop(file);
        if let Err(error) = result.and_then(|()| self.replace(index)) {
            let _ = fs::remove_file(&self.staging.path);
            return Err(error);
        }
        #[cfg(unix)]
        self.directory.sync_all()?;
        Ok(())
    }

    #[cfg(not(windows))]
    fn create_staging(&self) -> io::Result<File> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(&self.staging.path)
    }

    #[cfg(not(windows))]
    fn replace(&self, index: usize) -> io::Result<()> {
        fs::rename(&self.staging.path, self.path(index))
    }

    #[cfg(windows)]
    fn create_staging(&self) -> io::Result<File> {
        use std::os::windows::io::FromRawHandle;
        use windows_sys::Win32::{
            Foundation::{GENERIC_WRITE, INVALID_HANDLE_VALUE},
            Storage::FileSystem::{CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL},
        };
        // The path is absolute and NUL-terminated. CREATE_NEW never opens an existing file.
        let handle = unsafe {
            CreateFileW(
                self.staging.wide.as_ptr(),
                GENERIC_WRITE,
                0,
                std::ptr::null(),
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            Err(io::Error::last_os_error())
        } else {
            // Transfer the single owning handle returned by CreateFileW to File.
            Ok(unsafe { File::from_raw_handle(handle) })
        }
    }

    #[cfg(windows)]
    fn replace(&self, index: usize) -> io::Result<()> {
        use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MoveFileExW};
        // Both NUL-terminated names are in the same directory and live through the call.
        if unsafe {
            MoveFileExW(
                self.staging.wide.as_ptr(),
                self.slots[index].wide.as_ptr(),
                MOVEFILE_REPLACE_EXISTING,
            )
        } == 0
        {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}
