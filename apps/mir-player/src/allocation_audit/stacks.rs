//! Optional Windows call-site sampling. Symbol lookup runs after measurement stops.
use std::{
    ffi::{CString, c_void},
    ptr,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use windows_sys::Win32::System::{
    Diagnostics::Debug::{
        RtlCaptureStackBackTrace, SYMBOL_INFO, SymCleanup, SymFromAddr, SymInitialize,
    },
    Threading::GetCurrentProcess,
};

const DEPTH: usize = 10;
const CAPACITY: usize = 384;

#[derive(Clone, Copy)]
struct Site {
    frames: [usize; DEPTH],
    calls: usize,
    bytes: usize,
}

static SITES: Mutex<[Site; CAPACITY]> = Mutex::new(
    [Site {
        frames: [0; DEPTH],
        calls: 0,
        bytes: 0,
    }; CAPACITY],
);
static ENABLED: AtomicBool = AtomicBool::new(false);

pub(super) fn start() {
    ENABLED.store(
        std::env::var_os("MIR_ALLOCATION_STACKS").is_some(),
        Ordering::Relaxed,
    );
}

#[inline(never)]
pub(super) fn record(bytes: usize) {
    if !ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let mut pointers = [ptr::null_mut::<c_void>(); DEPTH];
    unsafe { RtlCaptureStackBackTrace(2, DEPTH as u32, pointers.as_mut_ptr(), ptr::null_mut()) };
    let frames = pointers.map(|pointer| pointer as usize);
    let Ok(mut sites) = SITES.try_lock() else {
        return;
    };
    if let Some(site) = sites
        .iter_mut()
        .find(|s| s.calls == 0 || s.frames == frames)
    {
        site.frames = frames;
        site.calls += 1;
        site.bytes += bytes;
    }
}

pub(super) fn report() {
    if !ENABLED.swap(false, Ordering::Relaxed) {
        return;
    }
    let mut sites = SITES.lock().unwrap();
    sites.sort_unstable_by_key(|s| std::cmp::Reverse(s.calls));
    let Some(directory) = std::env::var_os("MIR_ALLOCATION_STACKS")
        .and_then(|s| CString::new(s.to_string_lossy().as_bytes()).ok())
    else {
        return;
    };
    let process = unsafe { GetCurrentProcess() };
    if unsafe { SymInitialize(process, directory.as_ptr().cast(), 1) } == 0 {
        return;
    }
    #[repr(C)]
    struct NamedSymbol {
        header: SYMBOL_INFO,
        space: [u8; 1024],
    }
    for site in sites.iter().take_while(|site| site.calls > 0) {
        let mut names = Vec::new();
        for addr in site.frames.into_iter().take_while(|addr| *addr != 0) {
            let mut symbol = NamedSymbol {
                header: SYMBOL_INFO::default(),
                space: [0; 1024],
            };
            symbol.header.SizeOfStruct = std::mem::size_of::<SYMBOL_INFO>() as u32;
            symbol.header.MaxNameLen = 1024;
            if unsafe { SymFromAddr(process, addr as u64, ptr::null_mut(), &mut symbol.header) }
                != 0
            {
                // DbgHelp writes at most MaxNameLen bytes into the extended name buffer.
                let name = unsafe {
                    std::slice::from_raw_parts(
                        symbol.header.Name.as_ptr().cast::<u8>(),
                        symbol.header.NameLen as usize,
                    )
                };
                names.push(String::from_utf8_lossy(name).into_owned());
            } else {
                names.push(format!("{addr:x}"));
            }
        }
        println!(
            "MIR allocation site calls={} bytes={} {}",
            site.calls,
            site.bytes,
            names.join(" | ")
        );
    }
    unsafe { SymCleanup(process) };
}
