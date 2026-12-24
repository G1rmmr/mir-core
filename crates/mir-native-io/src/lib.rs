//! Small native I/O boundary. Preparing a file name may allocate; opening the
//! prepared name for a read does not perform a Rust heap allocation.
#![deny(unsafe_op_in_unsafe_fn)]

use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
};

/// A path prepared outside a steady-state polling loop. Every open resolves
/// the current file, rather than holding a stale handle across atomic saves.
pub struct PreparedReadPath {
    path: PathBuf,
    #[cfg(windows)]
    wide: Box<[u16]>,
    #[cfg(unix)]
    narrow: std::ffi::CString,
}

impl PreparedReadPath {
    /// Prepare an absolute path, normally joined to a canonicalized directory.
    /// A file need not exist yet. Embedded NULs are rejected on Windows.
    pub fn new(path: PathBuf) -> io::Result<Self> {
        if !path.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected an absolute file path",
            ));
        }
        #[cfg(windows)]
        let wide = {
            use std::os::windows::ffi::OsStrExt;
            let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
            if wide.contains(&0) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "file path contains a NUL",
                ));
            }
            wide.push(0);
            wide.into_boxed_slice()
        };
        #[cfg(unix)]
        let narrow = {
            use std::os::unix::ffi::OsStrExt;
            std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "file path contains a NUL")
            })?
        };
        Ok(Self {
            path,
            #[cfg(windows)]
            wide,
            #[cfg(unix)]
            narrow,
        })
    }

    /// The path used for diagnostics.
    pub fn as_path(&self) -> &Path {
        &self.path
    }

    /// Open the current file read-only. On Windows allow other processes to
    /// read, write, delete and replace the file, just as std's default open does.
    #[cfg(windows)]
    pub fn open(&self) -> io::Result<File> {
        use std::os::windows::io::FromRawHandle;
        use windows_sys::Win32::{
            Foundation::{GENERIC_READ, INVALID_HANDLE_VALUE},
            Storage::FileSystem::{
                CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ,
                FILE_SHARE_WRITE, OPEN_EXISTING,
            },
        };
        // SAFETY: the owned wide name is absolute, NUL-terminated and has no
        // interior NUL. It is alive for the call. No security/template pointers
        // are supplied; OPEN_EXISTING never creates a file.
        let handle = unsafe {
            CreateFileW(
                self.wide.as_ptr(),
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
            // SAFETY: this is a newly owned valid file handle. File takes sole
            // ownership and closes it exactly once.
            Ok(unsafe { File::from_raw_handle(handle) })
        }
    }

    /// Open the current file read-only. The pre-encoded POSIX name also avoids
    /// allocating for long paths that do not fit std's stack scratch space.
    #[cfg(unix)]
    pub fn open(&self) -> io::Result<File> {
        use std::os::fd::FromRawFd;
        loop {
            // SAFETY: the CString is NUL-terminated and lives across the call;
            // no creation flag is set, so open takes only two arguments.
            let fd = unsafe { libc::open(self.narrow.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
            if fd >= 0 {
                // SAFETY: open returned a newly owned descriptor.
                return Ok(unsafe { File::from_raw_fd(fd) });
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }

    /// Open the current file read-only on other targets.
    #[cfg(not(any(windows, unix)))]
    pub fn open(&self) -> io::Result<File> {
        File::open(&self.path)
    }
}
