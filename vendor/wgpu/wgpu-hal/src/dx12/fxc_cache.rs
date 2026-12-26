//! Best-effort cache of release FXC bytecode. The D3D12 session owns the
//! backing files, synchronization, disk budget and per-adapter invalidation.
use std::{
    ffi::{CStr, OsString},
    io::{Read, Write},
    os::windows::ffi::OsStringExt,
    sync::OnceLock,
};
use windows::{
    core::{w, Interface, GUID},
    Win32::{
        Graphics::{
            Direct3D::{Fxc, ID3DBlob},
            Direct3D12::{
                ID3D12Device, ID3D12Device9, ID3D12ShaderCacheSession,
                D3D12_SHADER_CACHE_FLAG_DRIVER_VERSIONED, D3D12_SHADER_CACHE_MODE_DISK,
                D3D12_SHADER_CACHE_SESSION_DESC,
            },
        },
        Security::Cryptography::{BCryptHash, BCRYPT_SHA256_ALG_HANDLE},
        System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW},
    },
};

type Digest = [u8; 32];
const HEADER: usize = 32;
const MAX_BYTECODE: usize = 4 * 1024 * 1024;

pub(super) fn hash(data: &[u8]) -> Option<Digest> {
    let mut out = [0; 32];
    // BCryptHash takes a 32-bit byte count. All pointers are borrowed for this call.
    u32::try_from(data.len()).ok()?;
    unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, None, data, &mut out) }
        .ok()
        .ok()?;
    Some(out)
}

// The binary and its input digest travel together inside the executable.
// Do not accept external cache records or project assets through this API.
type Baked = (Digest, &'static str, &'static str, &'static [u8]);
static BUILTINS: OnceLock<(&'static [Baked], bool)> = OnceLock::new();

/// Install a process-wide immutable table of built-in MIR shaders once.
///
/// # Safety
/// Every entry must contain trusted FXC output from the exact HLSL whose
/// SHA-256 is supplied, with the given entry point, profile, source name
/// "MIR primitive shader" and only D3DCOMPILE_ENABLE_STRICTNESS enabled.
/// Supplying arbitrary bytecode would bypass the validation of the shader.
pub unsafe fn install_fxc_shaders(shaders: &'static [Baked]) {
    BUILTINS.get_or_init(|| {
        let disabled = std::env::var_os("MIR_FXC_PRECOMPILED").as_deref() == Some("0".as_ref());
        let trace = std::env::var_os("MIR_FXC_CACHE").as_deref() == Some("trace".as_ref());
        (if disabled { &[] } else { shaders }, trace)
    });
}

fn lookup(
    shaders: &[Baked],
    source: &str,
    name: Option<&CStr>,
    entry: &str,
    profile: &str,
    flags: u32,
) -> Option<&'static [u8]> {
    if shaders.is_empty()
        || flags != Fxc::D3DCOMPILE_ENABLE_STRICTNESS
        || name?.to_bytes() != b"MIR primitive shader"
    {
        return None;
    }
    // Use the final HLSL, including register allocation and linked VS outputs.
    let digest = hash(source.as_bytes())?;
    let &(_, _, _, bytes) = shaders
        .iter()
        .find(|&&(id, ep, stage, _)| id == digest && ep == entry && stage == profile)?;
    Some(bytes)
}

pub(super) fn precompiled(
    source: &str,
    name: Option<&CStr>,
    entry: &str,
    profile: &str,
    flags: u32,
) -> Option<ID3DBlob> {
    let &(shaders, trace) = BUILTINS.get()?;
    let bytes = lookup(shaders, source, name, entry, profile, flags)?;
    let blob = make_blob(bytes)?;
    if trace {
        let _ = writeln!(std::io::stderr(), "MIR FXC baked {entry} {profile}");
    }
    Some(blob)
}

fn make_blob(bytes: &[u8]) -> Option<ID3DBlob> {
    // SAFETY: the fresh, exclusively owned blob is exactly bytes.len() bytes.
    // It retains the same lifetime through PSO creation as a compiler result.
    unsafe {
        let blob = Fxc::D3DCreateBlob(bytes.len()).ok()?;
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), blob.GetBufferPointer().cast(), bytes.len());
        Some(blob)
    }
}

fn compiler_id() -> Option<Digest> {
    // Hash the DLL used by the existing static import once per process.
    // Never search for or load another compiler to satisfy a cache lookup.
    let module = unsafe { GetModuleHandleW(w!("d3dcompiler_47.dll")) }.ok()?;
    let mut path = [0; 1024];
    let len = unsafe { GetModuleFileNameW(module, &mut path) } as usize;
    if len == 0 || len >= path.len() {
        return None;
    }
    let file = std::fs::File::open(OsString::from_wide(&path[..len])).ok()?;
    let size = file.metadata().ok()?.len();
    if size == 0 || size > 32 * 1024 * 1024 {
        return None;
    }
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(size as usize).ok()?;
    bytes.resize(size as usize, 0);
    file.take(size).read_exact(&mut bytes).ok()?;
    hash(&bytes)
}

fn key(
    compiler: &Digest,
    source: &str,
    name: Option<&CStr>,
    entry: &str,
    profile: &str,
    flags: u32,
) -> Option<Digest> {
    // Hash the final HLSL, after Naga applied constants, layouts and bounds checks.
    let mut input = Vec::with_capacity(128);
    input.extend_from_slice(compiler);
    input.extend_from_slice(&hash(source.as_bytes())?);
    input.extend_from_slice(&flags.to_le_bytes());
    // A present empty C string has a terminator and differs from a null name.
    let name = name.map_or(&[][..], CStr::to_bytes_with_nul);
    for field in [name, entry.as_bytes(), profile.as_bytes()] {
        input.extend_from_slice(&(field.len() as u64).to_le_bytes());
        input.extend_from_slice(field);
    }
    hash(&input)
}

fn encode(key: &Digest, code: &[u8]) -> Option<Vec<u8>> {
    if !(32..=MAX_BYTECODE).contains(&code.len()) || !code.starts_with(b"DXBC") {
        return None;
    }
    let mut record = Vec::with_capacity(HEADER + code.len());
    record.extend_from_slice(key);
    record.extend_from_slice(code);
    let checksum = hash(&record)?;
    record[..HEADER].copy_from_slice(&checksum);
    Some(record)
}

fn valid_size(size: usize) -> bool {
    (HEADER + 32..=HEADER + MAX_BYTECODE).contains(&size)
}

fn decode<'a>(key: &Digest, record: &'a mut [u8]) -> Option<&'a [u8]> {
    if !valid_size(record.len()) || !record[HEADER..].starts_with(b"DXBC") {
        return None;
    }
    // Bind the corruption check to the requested key as well as the whole value.
    let stored: Digest = record[..HEADER].try_into().ok()?;
    record[..HEADER].copy_from_slice(key);
    (hash(record)? == stored).then_some(&record[HEADER..])
}

pub(super) struct Cache {
    session: ID3D12ShaderCacheSession,
    compiler: Digest,
    trace: bool,
}

pub(super) struct Entry<'a> {
    cache: &'a Cache,
    key: Digest,
}

impl Cache {
    pub(super) fn open(raw: &ID3D12Device) -> Option<Self> {
        let setting = std::env::var_os("MIR_FXC_CACHE");
        if setting.as_deref() == Some("0".as_ref()) {
            return None;
        }
        let trace = setting.as_deref() == Some("trace".as_ref());
        let cache = Self::create(raw, trace);
        if trace && cache.is_none() {
            let _ = writeln!(std::io::stderr(), "MIR FXC cache unavailable");
        }
        cache
    }

    fn create(raw: &ID3D12Device, trace: bool) -> Option<Self> {
        static COMPILER: OnceLock<Option<Digest>> = OnceLock::new();
        let device = raw.cast::<ID3D12Device9>().ok()?;
        let compiler = (*COMPILER.get_or_init(compiler_id))?;
        let desc = D3D12_SHADER_CACHE_SESSION_DESC {
            Identifier: GUID::from_u128(0x6ebdfcae_dbe3_462f_9e60_f08462ab1667),
            Mode: D3D12_SHADER_CACHE_MODE_DISK,
            Flags: D3D12_SHADER_CACHE_FLAG_DRIVER_VERSIONED,
            MaximumInMemoryCacheSizeBytes: 4 * 1024 * 1024,
            MaximumInMemoryCacheEntries: 256,
            MaximumValueFileSizeBytes: 64 * 1024 * 1024,
            Version: 1,
        };
        let mut session = None;
        // SAFETY: desc and the typed out parameter live through the call.
        unsafe { device.CreateShaderCacheSession(&desc, &mut session) }.ok()?;
        Some(Self {
            session: session?,
            compiler,
            trace,
        })
    }

    pub(super) fn entry(
        &self,
        source: &str,
        name: Option<&CStr>,
        ep: &str,
        profile: &str,
        flags: u32,
    ) -> Option<Entry<'_>> {
        Some(Entry {
            cache: self,
            key: key(&self.compiler, source, name, ep, profile, flags)?,
        })
    }
}

impl Entry<'_> {
    fn trace(&self, event: &str) {
        if self.cache.trace {
            let _ = writeln!(std::io::stderr(), "MIR FXC cache {event}");
        }
    }

    pub(super) fn load(&self) -> Option<ID3DBlob> {
        let blob = self.read();
        self.trace(if blob.is_some() { "hit" } else { "miss" });
        blob
    }

    fn read(&self) -> Option<ID3DBlob> {
        let key = self.key.as_ptr().cast();
        let len = self.key.len() as u32;
        let mut size = 0;
        let session = &self.cache.session;
        // SAFETY: a null value queries the size. The second call is bounded
        // by the supplied capacity. Never accept a size change or partial read.
        unsafe { session.FindValue(key, len, std::ptr::null_mut(), &mut size) }.ok()?;
        if !valid_size(size as usize) {
            return None;
        }
        let mut record = vec![0; size as usize];
        unsafe { session.FindValue(key, len, record.as_mut_ptr().cast(), &mut size) }.ok()?;
        if size as usize != record.len() {
            return None;
        }
        let bytes = decode(&self.key, &mut record)?;
        make_blob(bytes)
    }

    pub(super) fn store(&self, blob: &ID3DBlob) {
        // SAFETY: the successful FXC result owns this initialized, immutable range.
        let bytes = unsafe {
            std::slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize())
        };
        let Some(record) = encode(&self.key, bytes) else {
            return;
        };
        // A concurrent insertion, full disk or driver error only skips persistence.
        let result = unsafe {
            self.cache.session.StoreValue(
                self.key.as_ptr().cast(),
                self.key.len() as u32,
                record.as_ptr().cast(),
                record.len() as u32,
            )
        };
        self.trace(if result.is_ok() {
            "stored"
        } else {
            "store skipped"
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtins_require_an_exact_release_match() {
        let name = CStr::from_bytes_with_nul(b"MIR primitive shader\0").unwrap();
        let flags = Fxc::D3DCOMPILE_ENABLE_STRICTNESS;
        let source = "primitive";
        let entries: &[Baked] = &[(
            hash(source.as_bytes()).unwrap(),
            "main",
            "ps_5_1",
            b"expected",
        )];
        let find = |s, n, ep, stage, f| lookup(entries, s, n, ep, stage, f);
        assert_eq!(
            find(source, Some(name), "main", "ps_5_1", flags),
            Some(&b"expected"[..])
        );
        assert!(find("changed", Some(name), "main", "ps_5_1", flags).is_none());
        assert!(find(source, None, "main", "ps_5_1", flags).is_none());
        assert!(find(source, Some(name), "other", "ps_5_1", flags).is_none());
        assert!(find(source, Some(name), "main", "vs_5_1", flags).is_none());
        assert!(find(
            source,
            Some(name),
            "main",
            "ps_5_1",
            flags | Fxc::D3DCOMPILE_DEBUG
        )
        .is_none());
    }

    #[test]
    fn compiler_inputs_are_distinct() {
        let name = CStr::from_bytes_with_nul(b"scene\0").unwrap();
        let expected = key(&[0; 32], "hlsl", None, "main", "ps_5_1", 1).unwrap();
        for other in [
            key(&[1; 32], "hlsl", None, "main", "ps_5_1", 1),
            key(&[0; 32], "hlsL", None, "main", "ps_5_1", 1),
            key(&[0; 32], "hlsl", Some(name), "main", "ps_5_1", 1),
            key(&[0; 32], "hlsl", None, "other", "ps_5_1", 1),
            key(&[0; 32], "hlsl", None, "main", "vs_5_1", 1),
            key(&[0; 32], "hlsl", None, "main", "ps_5_1", 2),
        ] {
            assert_ne!(expected, other.unwrap());
        }
    }

    #[test]
    fn invalid_records_are_misses() {
        let k = [1; 32];
        let mut code = [0; 96];
        assert!(encode(&k, &code).is_none());
        code[..4].copy_from_slice(b"DXBC");
        let record = encode(&k, &code).unwrap();
        assert_eq!(decode(&k, &mut record.clone()), Some(code.as_slice()));
        assert!(decode(&[2; 32], &mut record.clone()).is_none());
        for n in 0..record.len() {
            assert!(decode(&k, &mut record[..n].to_vec()).is_none());
        }
        for i in [0, 32, 73, record.len() - 1] {
            let mut changed = record.clone();
            changed[i] ^= 1;
            assert!(decode(&k, &mut changed).is_none());
        }
        assert!(!valid_size(HEADER + MAX_BYTECODE + 1));
    }
}
