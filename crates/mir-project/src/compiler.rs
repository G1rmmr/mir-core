//! Filesystem and Rust toolchain adapters shared by editor Play and command-line export.

use crate::project;
use mir_engine::{Project, package::{GamePackage, RuntimeLayout}, texture::TextureAsset};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
};

pub use mir_compiler::{BuildReport, Cancellation, Entry, PackageCache};
use mir_compiler::{Inputs, Target};

pub fn patch_saved_game(
    output: &Path,
    candidate: &Path,
    base_sha256: &str,
    target_sha256: &str,
    cancellation: &Cancellation,
) -> Result<(), String> {
    crate::export::patch_game_json(output, candidate, base_sha256, target_sha256, cancellation)
}

#[derive(Default)]
struct SharedCache {
    latest_request: u64,
    completed: Arc<PackageCache>,
}

static SHARED_CACHE: LazyLock<Mutex<SharedCache>> = LazyLock::new(Mutex::default);

struct LocalInputs(PathBuf, RefCell<crate::rust_scripts::CachePublication>, BTreeMap<String, Vec<u8>>);

impl LocalInputs {
    fn new(root: &Path) -> Result<Self, String> {
        root.canonicalize().map(|root| Self(root, RefCell::default(), BTreeMap::new())).map_err(|e| e.to_string())
    }

    fn publish_rust_cache(&self) {
        self.1.take().publish(&self.0);
    }
}

impl Inputs for LocalInputs {
    fn png(&self, texture: &TextureAsset) -> Result<Vec<u8>, String> {
        if let Some(bytes) = self.2.get(&texture.sha256) {
            return Ok(bytes.clone());
        }
        crate::assets::read_texture_png(&self.0, texture)
    }

    fn sound(&self, path: &str, max_bytes: u64) -> Result<Vec<u8>, String> {
        project::read_limited(&project::confined(&self.0, path, false)?, max_bytes)
    }

    fn font(&self, path: &str, max_bytes: u64) -> Result<Vec<u8>, String> {
        project::read_limited(&project::confined(&self.0, path, false)?, max_bytes)
    }

    fn rust_modules(
        &self,
        sources: &BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, Vec<u8>>, String> {
        crate::rust_scripts::compile_modules(sources)
            .map_err(|error| format!("{}: {}", error.file, error.message))
    }

    fn rust_modules_with_report(
        &self,
        sources: &BTreeMap<String, String>,
        cancellation: &Cancellation,
    ) -> Result<mir_compiler::CompiledRust, String> {
        let built = crate::rust_scripts::compile_cached(Some(&self.0), sources, cancellation)
            .map_err(|error| format!("{}: {}", error.file, error.message))?;
        self.1.replace(built.pending);
        Ok(built.compiled)
    }
}

pub struct PackagePlan<'a>(mir_compiler::PackagePlan<'a>);

impl<'a> PackagePlan<'a> {
    pub fn new(document: &'a Project, entry: Entry) -> Result<Self, String> {
        mir_compiler::PackagePlan::new(document, Target::portable(entry)).map(Self)
    }

    /// A portable build using an explicit runtime projection.
    pub fn with_runtime_layout(document: &'a Project, entry: Entry, layout: RuntimeLayout) -> Result<Self, String> {
        mir_compiler::PackagePlan::new(document, Target::portable(entry).with_runtime_layout(layout)).map(Self)
    }

    /// A distributed `game.json`: sprite images are packed onto atlas pages.
    pub fn for_distribution(document: &'a Project) -> Result<Self, String> {
        Self::for_distribution_with_runtime_layout(document, RuntimeLayout::Legacy)
    }

    pub fn for_distribution_with_runtime_layout(document: &'a Project, layout: RuntimeLayout) -> Result<Self, String> {
        mir_compiler::PackagePlan::new(document, Target::portable(Entry::Export).with_atlas().with_runtime_layout(layout))
            .map(Self)
    }

    /// A browser game; it packs sprite images only for a browser player that reads pages.
    pub fn for_web(document: &'a Project, atlas: bool) -> Result<Self, String> {
        let target = Target::portable(Entry::Export);
        let target = if atlas { target.with_atlas() } else { target };
        mir_compiler::PackagePlan::new(document, target).map(Self)
    }

    /// A game executable or bundle for `template`, with sprite images on atlas pages.
    pub fn for_native(document: &'a Project, template: &'a [u8]) -> Result<Self, String> {
        mir_compiler::PackagePlan::new(document, Target::native(template).with_atlas()).map(Self)
    }

    pub fn build(self, root: &Path) -> Result<(GamePackage, BuildReport), String> {
        self.build_with_cancellation(root, &Cancellation::default())
    }

    pub fn build_with_cancellation(
        self,
        root: &Path,
        cancellation: &Cancellation,
    ) -> Result<(GamePackage, BuildReport), String> {
        let span = tracing::info_span!("mir.package", root = %root.display());
        let _scope = span.enter();
        let inputs = LocalInputs::new(root)?;
        let (request, previous) = {
            let mut cache = SHARED_CACHE.lock().unwrap();
            cache.latest_request = cache.latest_request.wrapping_add(1);
            (cache.latest_request, Arc::clone(&cache.completed))
        };
        let (game, report, fresh) = self.0.build(&inputs, &previous, cancellation).inspect_err(
            |error| tracing::warn!(request, %error, "Package build failed"),
        )?;
        cancellation.finish(|| {
            let mut cache = SHARED_CACHE.lock().unwrap();
            if request == cache.latest_request {
                cache.completed = Arc::new(fresh);
                inputs.publish_rust_cache();
            }
            Ok((game, report))
        })
    }

    pub fn build_with_cache(
        self,
        root: &Path,
        previous: &mut PackageCache,
    ) -> Result<(GamePackage, BuildReport), String> {
        let inputs = LocalInputs::new(root)?;
        let (game, report, fresh) =
            self.0.build(&inputs, previous, &Cancellation::default())?;
        inputs.publish_rust_cache();
        *previous = fresh;
        Ok((game, report))
    }
}

/// Build a private development preview with optional editable PNG aliases.
/// `assets/dev/<texture UUID>.png` is a source override for that exact logical
/// texture. The content-addressed store, manifest and ordinary exports remain unchanged.
pub fn build_development_with_cache(
    document: &Project,
    root: &Path,
    previous: &mut PackageCache,
) -> Result<(GamePackage, BuildReport), String> {
    let mut inputs = LocalInputs::new(root)?;
    let mut document = document.clone();
    let mut remaining = mir_engine::package::MAX_PACKAGED_TEXTURE_BYTES;
    for (id, texture) in &mut document.textures {
        let relative = format!("assets/dev/{id}.png");
        match std::fs::symlink_metadata(inputs.0.join(&relative)) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("{relative}: {error}")),
            Ok(metadata) if !metadata.is_file() || metadata.file_type().is_symlink() => {
                return Err(format!("{relative}: expected a regular PNG file"));
            }
            Ok(_) => {}
        }
        // The watcher does not follow symlinks; reject symlinked source folders too.
        for folder in ["assets", "assets/dev"] {
            if std::fs::symlink_metadata(inputs.0.join(folder)).map_err(|e| e.to_string())?.file_type().is_symlink() {
                return Err(format!("{folder}: development source folder cannot be a symlink"));
            }
        }
        let path = project::confined(&inputs.0, &relative, false)?;
        let bytes = project::read_limited(&path, mir_engine::texture::MAX_TEXTURE_BYTES as u64)?;
        let mut replacement = TextureAsset::from_png(texture.name.clone(), &bytes)
            .map_err(|error| format!("{relative}: {error}"))?;
        replacement.folder.clone_from(&texture.folder);
        if !inputs.2.contains_key(&replacement.sha256) {
            remaining = remaining.checked_sub(bytes.len())
                .ok_or_else(|| format!("{relative}: development PNG overrides exceed 32 MiB"))?;
            inputs.2.insert(replacement.sha256.clone(), bytes);
        }
        *texture = replacement;
    }
    let plan = mir_compiler::PackagePlan::new(&document, Target::portable(Entry::Play))?;
    let (game, report, fresh) = plan.build(&inputs, previous, &Cancellation::default())?;
    inputs.publish_rust_cache();
    *previous = fresh;
    Ok((game, report))
}

/// Read a saved project through MIR's normal project reader, then release its session
/// before running the same compiler and writer used by desktop export.
pub fn compile_saved_project(path: &Path, output: &Path) -> Result<BuildReport, String> {
    compile_saved_project_with_cancellation(path, output, &Cancellation::default())
}

pub fn compile_saved_project_with_cancellation(
    path: &Path,
    output: &Path,
    cancellation: &Cancellation,
) -> Result<BuildReport, String> {
    compile_saved_project_with_runtime_layout(path, output, RuntimeLayout::Legacy, cancellation)
}

pub fn compile_saved_project_with_runtime_layout(
    path: &Path,
    output: &Path,
    layout: RuntimeLayout,
    cancellation: &Cancellation,
) -> Result<BuildReport, String> {
    cancellation.checkpoint()?;
    let (document, root) = {
        let session = project::ProjectSession::open(&project::input_root(path)?)?;
        (session.editor.project.clone(), session.root.clone())
    };
    crate::export::game_json_with_runtime_layout(&document, &root, output, layout, cancellation)
}

/// Assemble a saved game and its browser player into a new static directory.
pub fn export_saved_web(path: &Path, runtime: &Path, output: &Path) -> Result<PathBuf, String> {
    let (document, root) = {
        let session = project::ProjectSession::open(&project::input_root(path)?)?;
        (session.editor.project.clone(), session.root.clone())
    };
    crate::export::web(&document, &root, runtime, output)
}

#[cfg(test)]
mod tests;
