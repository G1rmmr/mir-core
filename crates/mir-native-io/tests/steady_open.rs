#![cfg(any(windows, unix))]

use mir_native_io::PreparedReadPath;
use std::{
    alloc::{GlobalAlloc, Layout, System},
    fs,
    io::Read,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
};

struct Count;
static ACTIVE: AtomicBool = AtomicBool::new(false);
static CALLS: AtomicUsize = AtomicUsize::new(0);

fn record() {
    if ACTIVE.load(Relaxed) {
        CALLS.fetch_add(1, Relaxed);
    }
}

unsafe impl GlobalAlloc for Count {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        record();
        unsafe { System.alloc(l) }
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        record();
        unsafe { System.alloc_zeroed(l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        record();
        unsafe { System.realloc(p, l, n) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) }
    }
}

#[global_allocator]
static ALLOC: Count = Count;

struct Cleanup(std::path::PathBuf);
impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// Separate integration-test process: no unrelated test threads are counted.
#[test]
fn prepared_reads_do_not_allocate_and_follow_atomic_replacement() -> std::io::Result<()> {
    use std::time::{SystemTime, UNIX_EPOCH};
    let dir = std::env::temp_dir().join(format!(
        "mir-prepared-read-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    ));
    fs::create_dir(&dir)?;
    let _cleanup = Cleanup(dir.clone());
    // Long, Unicode path, including when Windows requires a verbatim prefix.
    let deep = dir
        .canonicalize()?
        .join("가".repeat(48))
        .join("b".repeat(170))
        .join("c".repeat(170));
    fs::create_dir_all(&deep)?;
    let path = deep.join("shader.wgsl");
    fs::write(&path, b"old")?;
    let prepared = PreparedReadPath::new(path.clone())?;
    let mut old = prepared.open()?;
    let mut old_data = [0; 3];
    old.read_exact(&mut old_data)?;
    assert_eq!(&old_data, b"old");
    drop(old);
    let replacement = deep.join("replacement.wgsl");
    fs::write(&replacement, b"new")?;
    fs::rename(replacement, &path)?;
    let mut correct = true;
    CALLS.store(0, Relaxed);
    ACTIVE.store(true, Relaxed);
    let result = (|| {
        for _ in 0..20 {
            let mut data = [0; 3];
            prepared.open()?.read_exact(&mut data)?;
            correct &= &data == b"new";
        }
        Ok::<(), std::io::Error>(())
    })();
    ACTIVE.store(false, Relaxed);
    result?;
    assert!(correct);
    assert_eq!(CALLS.load(Relaxed), 0);
    fs::remove_file(&path)?;
    assert_eq!(
        prepared.open().unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    Ok(())
}
