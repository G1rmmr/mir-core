//! Build-time, per-project cache. Artifacts are private generated data, not
//! authored files. A failed/cancelled package build never publishes new entries.
use super::{COMMON_ARGS, MODULE_ARGS, SDK_ARGS, SDK_SOURCE, compile_with, compiler, wrappers};
use mir_compiler::{Cancellation, CompiledRust, RustBuildReport};
use mir_engine::{
    MAX_RUST_MODULE_BYTES,
    runtime::{Diagnostic, DiagnosticSeverity},
};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs,
    path::{Path, PathBuf},
    process::Command,
};

const CACHE_DIR: &str = ".mir/cache/rust-v1";
const SDK_MAX_BYTES: usize = 64 * 1024 * 1024;
const HEADER_BYTES: usize = 128; // SHA256 key + SHA256 payload (ASCII hex)

fn hash(parts: &[&[u8]]) -> String {
    let mut digest = Sha256::new();
    for part in parts {
        digest.update((part.len() as u64).to_le_bytes());
        digest.update(part);
    }
    format!("{:x}", digest.finalize())
}

fn sdk_key(identity: &str, common: &str, sdk_flags: &str, source: &str) -> String {
    hash(&[
        b"mir.sdk.v1",
        identity.as_bytes(),
        common.as_bytes(),
        sdk_flags.as_bytes(),
        source.as_bytes(),
    ])
}

fn module_key(sdk: &str, module_flags: &str, wrapper: &str, source: &str) -> String {
    hash(&[
        b"mir.module.v1",
        sdk.as_bytes(),
        module_flags.as_bytes(),
        wrapper.as_bytes(),
        source.as_bytes(),
    ])
}

fn executable(name: &OsStr) -> Option<PathBuf> {
    let path = Path::new(name);
    if path.is_absolute() || path.components().count() > 1 {
        return path.is_file().then(|| path.to_owned());
    }
    let search = std::env::var_os("PATH")?;
    std::env::split_paths(&search).find_map(|dir| {
        let path = dir.join(name);
        if path.is_file() {
            Some(path)
        } else if cfg!(windows) && path.extension().is_none() {
            let path = path.with_extension("exe");
            path.is_file().then_some(path)
        } else {
            None
        }
    })
}

fn file_stamp(path: &Path, digest: &mut Sha256) -> Result<(), String> {
    let metadata = path
        .metadata()
        .map_err(|error| format!("{}: {error}", path.display()))?;
    digest.update(path.as_os_str().as_encoded_bytes());
    digest.update(metadata.len().to_le_bytes());
    if let Ok(modified) = metadata.modified() {
        digest.update(format!("{modified:?}").as_bytes());
    }
    Ok(())
}

fn directory_stamps(dir: &Path, digest: &mut Sha256) -> Result<(), String> {
    if !dir.is_dir() {
        return Ok(());
    }
    let mut paths = fs::read_dir(dir)
        .map_err(|e| e.to_string())?
        .map(|entry| entry.map(|e| e.path()).map_err(|e| e.to_string()))
        .collect::<Result<Vec<_>, _>>()?;
    paths.sort();
    for path in paths {
        if path.is_file() {
            file_stamp(&path, digest)?;
        }
    }
    Ok(())
}

/// Resolve ordinary rustup proxies without running rustc. The real compiler
/// path, executable digest, versioned distribution manifest and installed target
/// files distinguish toolchain updates. Opaque custom launchers with no known
/// toolchain are compiled normally without disk reuse, since their dependencies
/// cannot be inferred safely without invoking them.
fn compiler_identity(dir: &Path) -> Result<(OsString, Option<String>), String> {
    let configured = compiler();
    let chosen = executable(&configured).ok_or_else(|| {
        format!("Could not locate rustc ({configured:?}). Install Rust with the wasm32-unknown-unknown target or set MIR_SCRIPT_RUSTC.")
    })?;
    let mut digest = Sha256::new();
    digest.update(chosen.as_os_str().as_encoded_bytes());
    digest.update(fs::read(&chosen).map_err(|e| e.to_string())?);
    for name in [
        "PATH",
        "RUSTUP_HOME",
        "RUSTUP_TOOLCHAIN",
        "RUSTC_BOOTSTRAP",
        "LD_LIBRARY_PATH",
        "DYLD_LIBRARY_PATH",
    ] {
        digest.update(name.as_bytes());
        if let Some(value) = std::env::var_os(name) {
            digest.update(value.as_encoded_bytes());
        }
        digest.update([0]);
    }
    let sibling = chosen.with_file_name(format!("rustup{}", std::env::consts::EXE_SUFFIX));
    let rustup = if sibling.is_file() {
        Some(sibling)
    } else {
        None
    };
    let rustup_resolved = rustup.and_then(|rustup| {
        let output = Command::new(rustup)
            .current_dir(dir)
            .args(["which", "rustc"])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let real = PathBuf::from(String::from_utf8(output.stdout).ok()?.trim());
        real.is_file().then_some(real)
    });
    let custom = std::env::var_os("MIR_SCRIPT_RUSTC").is_some();
    // Pin a rustup proxy to the exact resolved toolchain for the duration of
    // this build, so a default-version switch between SDK and guest cannot
    // accidentally combine two different versions.
    let actual = if custom {
        &chosen
    } else {
        rustup_resolved.as_ref().unwrap_or(&chosen)
    };
    let Some(sysroot) = actual.parent().and_then(Path::parent) else {
        return Ok((chosen.into_os_string(), None));
    };
    let lib = sysroot.join("lib");
    let rustlib = lib.join("rustlib");
    let target_lib = rustlib.join("wasm32-unknown-unknown/lib");
    if !target_lib.is_dir() {
        return Ok((chosen.into_os_string(), None));
    }
    digest.update(actual.as_os_str().as_encoded_bytes());
    digest.update(fs::read(actual).map_err(|e| e.to_string())?);
    directory_stamps(&lib, &mut digest)?;
    directory_stamps(&sysroot.join("bin"), &mut digest)?;
    if let Ok(manifest) = fs::read(rustlib.join("multirust-channel-manifest.toml")) {
        digest.update(manifest);
    }
    directory_stamps(&target_lib, &mut digest)?;
    // rust-lld is installed in the host rustlib directory, not the target lib.
    let mut hosts = fs::read_dir(&rustlib)
        .map_err(|e| e.to_string())?
        .map(|entry| entry.map(|value| value.path()).map_err(|e| e.to_string()))
        .collect::<Result<Vec<_>, _>>()?;
    hosts.sort();
    for host in hosts {
        directory_stamps(&host.join("bin"), &mut digest)?;
        directory_stamps(&host.join("bin/gcc-ld"), &mut digest)?;
    }
    Ok((
        actual.as_os_str().to_owned(),
        Some(format!("{:x}", digest.finalize())),
    ))
}

/// Cache artifacts are never allowed to alias authored files, even via a
/// symlink that remains inside the canonical project root.
fn cache_path(root: &Path, slot: &str, create: bool) -> Result<PathBuf, String> {
    let relative = format!("{CACHE_DIR}/{slot}");
    let mut expected = root.to_owned();
    for part in relative.split('/') {
        expected.push(part);
        match expected.symlink_metadata() {
            Ok(_) if expected.canonicalize().map_err(|e| e.to_string())? != expected => {
                return Err("Rust cache directory or entry is a link".into());
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    let path = crate::confined(root, &relative, create)?;
    if path != expected {
        return Err("Rust cache directory or entry is a link".into());
    }
    Ok(path)
}

fn read_entry(root: Option<&Path>, slot: &str, key: &str, limit: usize) -> Option<Vec<u8>> {
    let path = cache_path(root?, slot, false).ok()?;
    let data = crate::read_limited(&path, (limit + HEADER_BYTES) as u64).ok()?;
    if data.len() <= HEADER_BYTES || data.get(..64)? != key.as_bytes() {
        return None;
    }
    let payload = data.get(HEADER_BYTES..)?;
    if data.get(64..HEADER_BYTES)? != hash(&[payload]).as_bytes() {
        return None;
    }
    Some(payload.to_vec())
}

struct Pending {
    slot: String,
    key: String,
    bytes: Vec<u8>,
}

pub(crate) struct CachedBuild {
    pub compiled: CompiledRust,
    pub pending: CachePublication,
}

#[derive(Default)]
pub(crate) struct CachePublication(Vec<Pending>);

impl CachePublication {
    /// Best-effort caching must never prevent users from building a project.
    /// One atomically replaced file per script path bounds revisions and allows
    /// concurrent builds to race without ever reading partial output.
    pub(crate) fn publish(self, root: &Path) {
        for entry in self.0 {
            let result = (|| {
                let path = cache_path(root, &entry.slot, true)?;
                let mut data = Vec::with_capacity(HEADER_BYTES + entry.bytes.len());
                data.extend_from_slice(entry.key.as_bytes());
                data.extend_from_slice(hash(&[&entry.bytes]).as_bytes());
                data.extend_from_slice(&entry.bytes);
                crate::atomic_write(&path, &data)
            })();
            if let Err(error) = result {
                tracing::debug!(%error, "Could not publish Rust build cache");
            }
        }
    }
}

pub(crate) fn compile_cached(
    root: Option<&Path>,
    scripts: &BTreeMap<String, String>,
    cancellation: &Cancellation,
) -> Result<CachedBuild, Diagnostic> {
    let mut sources = scripts
        .iter()
        .filter(|(path, _)| path.ends_with(".rs"))
        .peekable();
    let mut report = RustBuildReport::default();
    let mut modules = BTreeMap::new();
    let mut pending = CachePublication::default();
    let Some(&(first, _)) = sources.peek() else {
        return Ok(CachedBuild {
            compiled: CompiledRust {
                modules,
                report: Some(report),
            },
            pending,
        });
    };
    let diagnostic = |path: &str, message: String| Diagnostic {
        severity: DiagnosticSeverity::Error,
        entity: None,
        file: path.into(),
        message,
    };
    cancellation
        .checkpoint()
        .map_err(|e| diagnostic(first, e))?;
    let dir = tempfile::tempdir().map_err(|e| diagnostic(first, e.to_string()))?;
    let dir = dir.path();
    let (compiler, identity) = if root.is_some() {
        compiler_identity(dir).map_err(|e| diagnostic(first, e))?
    } else {
        (compiler(), None)
    };
    let root = root.filter(|_| identity.is_some());
    let identity = identity.unwrap_or_default();
    let common_flags = COMMON_ARGS.join("\0");
    let sdk_flags = SDK_ARGS.join("\0");
    let module_flags = MODULE_ARGS.join("\0");
    let sdk_key = sdk_key(&identity, &common_flags, &sdk_flags, SDK_SOURCE);
    let mut sdk_ready = false;
    for (path, source) in sources {
        cancellation.checkpoint().map_err(|e| diagnostic(path, e))?;
        let wrapper = wrappers(source).map_err(|e| diagnostic(path, e))?;
        let key = module_key(&sdk_key, &module_flags, &wrapper, source);
        let slot = format!("script-{}", hash(&[path.as_bytes()]));
        if let Some(bytes) = read_entry(root, &slot, &key, MAX_RUST_MODULE_BYTES) {
            report.reused_modules.insert(path.clone());
            modules.insert(path.clone(), bytes);
            continue;
        }
        let build = || -> Result<Vec<u8>, String> {
            if !sdk_ready {
                let sdk = if let Some(bytes) = read_entry(root, "sdk", &sdk_key, SDK_MAX_BYTES) {
                    report.sdk_reused = true;
                    bytes
                } else {
                    fs::write(dir.join("sdk.rs"), SDK_SOURCE).map_err(|e| e.to_string())?;
                    report.rustc_invocations += 1;
                    compile_with(&compiler, dir, SDK_ARGS)?;
                    cancellation.checkpoint()?;
                    let bytes =
                        crate::read_limited(&dir.join("libmir_script.rlib"), SDK_MAX_BYTES as u64)?;
                    if root.is_some() {
                        pending.0.push(Pending {
                            slot: "sdk".into(),
                            key: sdk_key.clone(),
                            bytes: bytes.clone(),
                        });
                    }
                    bytes
                };
                fs::write(dir.join("libmir_script.rlib"), sdk).map_err(|e| e.to_string())?;
                sdk_ready = true;
            }
            fs::write(dir.join("script.rs"), source).map_err(|e| e.to_string())?;
            fs::write(dir.join("game.rs"), wrapper).map_err(|e| e.to_string())?;
            report.rustc_invocations += 1;
            compile_with(&compiler, dir, MODULE_ARGS)?;
            cancellation.checkpoint()?;
            crate::read_limited(&dir.join("game.wasm"), MAX_RUST_MODULE_BYTES as u64)
        };
        // The compiler closure mutates the cache transaction/statistics.
        let bytes = build().map_err(|e| diagnostic(path, e))?;
        if root.is_some() {
            pending.0.push(Pending {
                slot,
                key,
                bytes: bytes.clone(),
            });
        }
        modules.insert(path.clone(), bytes);
    }
    // Every module hit implies the SDK did not need to run, even if its
    // independent cache file had been manually removed.
    if !sdk_ready {
        report.sdk_reused = true;
    }
    cancellation
        .checkpoint()
        .map_err(|e| diagnostic(first, e))?;
    Ok(CachedBuild {
        compiled: CompiledRust {
            modules,
            report: Some(report),
        },
        pending,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sdk_compiler_flags_and_source_changes_invalidate_dependents() {
        let base = sdk_key("compiler A", "wasm32", "sdk flags", "SDK A");
        let guest = module_key(&base, "guest flags", "wrapper", "ship");
        for changed in [
            sdk_key("compiler B", "wasm32", "sdk flags", "SDK A"),
            sdk_key("compiler A", "other target", "sdk flags", "SDK A"),
            sdk_key("compiler A", "wasm32", "changed SDK flags", "SDK A"),
            sdk_key("compiler A", "wasm32", "sdk flags", "SDK B"),
        ] {
            assert_ne!(base, changed);
            assert_ne!(
                guest,
                module_key(&changed, "guest flags", "wrapper", "ship")
            );
        }
        assert_ne!(
            guest,
            module_key(&base, "changed guest flags", "wrapper", "ship")
        );
        assert_ne!(guest, module_key(&base, "guest flags", "wrapper 2", "ship"));
        assert_ne!(guest, module_key(&base, "guest flags", "wrapper", "other"));
    }

    #[cfg(unix)]
    #[test]
    fn cache_does_not_follow_a_link_to_an_authored_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join(CACHE_DIR)).unwrap();
        let source = root.join("source.rs");
        fs::write(&source, b"authored").unwrap();
        std::os::unix::fs::symlink(&source, root.join(CACHE_DIR).join("sdk")).unwrap();
        CachePublication(vec![Pending {
            slot: "sdk".into(),
            key: hash(&[b"key"]),
            bytes: b"generated".to_vec(),
        }])
        .publish(&root);
        assert_eq!(fs::read(source).unwrap(), b"authored");
    }

    #[test]
    fn cache_entries_verify_key_payload_and_size() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let key = hash(&[b"sdk"]);
        let slot = "sdk";
        let value = b"payload";
        CachePublication(vec![Pending {
            slot: slot.into(),
            key: key.clone(),
            bytes: value.to_vec(),
        }])
        .publish(&root);
        assert_eq!(
            read_entry(Some(&root), slot, &key, 64).as_deref(),
            Some(value.as_slice())
        );
        assert!(read_entry(Some(&root), slot, &hash(&[b"new"]), 64).is_none());
        assert!(read_entry(Some(&root), slot, &key, 1).is_none());
        let path = root.join(CACHE_DIR).join(slot);
        let mut bytes = fs::read(&path).unwrap();
        bytes[HEADER_BYTES] ^= 1;
        fs::write(path, bytes).unwrap();
        assert!(read_entry(Some(&root), slot, &key, 64).is_none());
    }
}
