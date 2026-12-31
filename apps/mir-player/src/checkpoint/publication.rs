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
    backup_directory: PathBuf,
    backup_file: PathBuf,
    #[cfg(unix)]
    directory: File,
}

impl Publication {
    pub fn new(directory: &Path) -> io::Result<Self> {
        let directory = directory.canonicalize()?;
        Ok(Self {
            backup_directory: PathBuf::with_capacity(directory.as_os_str().len() + 48),
            backup_file: PathBuf::with_capacity(directory.as_os_str().len() + 80),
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

    #[cfg(not(windows))]
    pub fn open_slot(&self, index: usize) -> io::Result<File> {
        File::open(self.path(index))
    }

    #[cfg(windows)]
    pub fn open_slot(&self, index: usize) -> io::Result<File> {
        use std::os::windows::io::FromRawHandle;
        use windows_sys::Win32::{
            Foundation::{GENERIC_READ, INVALID_HANDLE_VALUE},
            Storage::FileSystem::{
                CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ,
                FILE_SHARE_WRITE, OPEN_EXISTING,
            },
        };
        // Same sharing as File::open. The directory lock remains held by Slot.
        // The absolute path is already NUL-terminated and ready for Win32.
        let handle = unsafe {
            CreateFileW(
                self.slots[index].wide.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            Err(io::Error::last_os_error())
        } else {
            // File now owns the only handle returned by CreateFileW.
            Ok(unsafe { File::from_raw_handle(handle) })
        }
    }

    pub fn backup(&mut self, indices: &[usize]) -> io::Result<&Path> {
        let directory = self.slots[0].path.parent().expect("absolute slot path");
        let backup = &mut self.backup_directory;
        backup.clear();
        backup.push(directory);
        backup.push("damaged-");
        let mut uuid = uuid::Uuid::encode_buffer();
        backup.as_mut_os_string().push(uuid::Uuid::new_v4().hyphenated().encode_lower(&mut uuid));
        fs::create_dir(&*backup)?;
        for &index in indices {
            let path = &self.slots[index].path;
            self.backup_file.clear();
            self.backup_file.push(&*backup);
            self.backup_file.push(path.file_name().expect("slot filename"));
            fs::rename(path, &self.backup_file)?;
        }
        #[cfg(unix)]
        {
            File::open(&*backup)?.sync_all()?;
            self.directory.sync_all()?;
        }
        Ok(backup.as_path())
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
            #[cfg(not(windows))]
            let _ = fs::remove_file(&self.staging.path);
            #[cfg(windows)]
            {
                // Reuse the absolute, NUL-terminated path used by CreateFileW.
                // remove_file would convert the path to a new UTF-16 buffer.
                unsafe { windows_sys::Win32::Storage::FileSystem::DeleteFileW(self.staging.wide.as_ptr()) };
            }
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
