//! Development-only WGSL replacement at the boundary between renderer calls.
use super::{OverlayPipelines, PrimitivePipelines, Renderer};
use crate::{
    Project,
    material::{MaterialProgram, PostEffect},
};
use mir_native_io::PreparedReadPath;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const SCAN_INTERVAL: Duration = Duration::from_millis(120);
const SOURCE_LIMIT: usize = 64 * 1024;
const POST_PRELUDE: &str =
    "fn sample_previous(uv: vec2<f32>) -> vec4<f32> { return vec4<f32>(0.0); }\n";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum Builtin {
    Water,
    Scanlines,
    Fullscreen,
    Filters,
}

impl Builtin {
    fn source(self) -> &'static str {
        match self {
            Self::Water => super::WATER_SHADER,
            Self::Scanlines => super::SCANLINES_SHADER,
            Self::Fullscreen => super::FULLSCREEN_SHADER,
            Self::Filters => include_str!("filters.wgsl"),
        }
    }

    fn filename(self) -> &'static str {
        match self {
            Self::Water => "water.wgsl",
            Self::Scanlines => "scanlines.wgsl",
            Self::Fullscreen => "fullscreen.wgsl",
            Self::Filters => "filters.wgsl",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum ShaderKey {
    Builtin(Builtin),
    Material(MaterialProgram),
    Post(PostEffect),
}

impl ShaderKey {
    fn original(&self) -> &str {
        match self {
            Self::Builtin(shader) => shader.source(),
            Self::Material(program) => program.source(),
            Self::Post(PostEffect::Wgsl { source }) => source,
            Self::Post(_) => unreachable!("only WGSL post effects are watched"),
        }
    }

    fn filename(&self) -> String {
        let kind = match self {
            Self::Builtin(shader) => return shader.filename().into(),
            Self::Material(MaterialProgram::WgslV2 { .. }) => "material-v2",
            Self::Material(_) => "material",
            Self::Post(_) => "post",
        };
        let digest = Sha256::digest(self.original().as_bytes());
        format!("{kind}-{}.wgsl", hex::encode(digest))
    }
}

/// File-relative, one-based location when the compiler can identify a source span.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SourcePosition {
    /// One-based source line.
    pub line: u32,
    /// One-based character column within the line.
    pub column: u32,
}

/// A save, validation or compilation problem. The preceding valid revision remains active.
#[derive(Clone, Debug)]
pub struct Diagnostic {
    /// Watched file responsible for the diagnostic.
    pub path: PathBuf,
    /// Location in that file, when known.
    pub position: Option<SourcePosition>,
    /// I/O or compiler diagnostic text.
    pub message: String,
}

impl std::fmt::Display for Diagnostic {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.path.display())?;
        if let Some(position) = self.position {
            write!(formatter, ":{}:{}", position.line, position.column)?;
        }
        write!(formatter, ": {}", self.message)
    }
}

/// Notifications in the order a batch is observed, built and applied.
#[derive(Clone, Debug)]
pub enum ReloadEvent {
    /// A stable batch is being validated and compiled.
    Compiling(Vec<PathBuf>),
    /// All pipelines affected by the batch have been installed.
    Applied(Vec<PathBuf>),
    /// A file or pipeline failed. No replacement from the batch was installed.
    Rejected(Diagnostic),
    /// A previously rejected edit was reverted to the active source.
    Current,
}

#[derive(PartialEq)]
enum FileRevision {
    Source(String),
    Unreadable(String),
}

struct WatchedFile {
    key: ShaderKey,
    path: PreparedReadPath,
    observed: FileRevision,
    pending: Option<FileRevision>,
}

type Sources = BTreeMap<ShaderKey, String>;

/// Polls a project's explicit WGSL workspace. It owns the saved revisions across GPU resets.
pub struct ShaderWatch {
    files: Vec<WatchedFile>,
    materials: Vec<MaterialProgram>,
    all_post: BTreeSet<PostEffect>,
    applied: Sources,
    next_scan: Instant,
    scratch: Vec<u8>,
    dirty: bool,
    rejected: bool,
}

impl ShaderWatch {
    /// Seed missing files from the project and the game renderer. Existing files are preserved.
    pub fn open(directory: &Path, project: &Project) -> std::io::Result<Self> {
        fs::create_dir_all(directory)?;
        let directory = directory.canonicalize()?;
        let mut keys = BTreeSet::from([
            ShaderKey::Builtin(Builtin::Water),
            ShaderKey::Builtin(Builtin::Scanlines),
            ShaderKey::Builtin(Builtin::Fullscreen),
        ]);
        if cfg!(feature = "post-fx") {
            keys.insert(ShaderKey::Builtin(Builtin::Filters));
        }
        let mut register_material = |program: &MaterialProgram| {
            if matches!(
                program,
                MaterialProgram::Wgsl { .. } | MaterialProgram::WgslV2 { .. }
            ) {
                keys.insert(ShaderKey::Material(program.clone()));
            }
        };
        for asset in project.settings.materials.values() {
            if let Some(program) = &asset.program {
                register_material(program);
            }
        }
        crate::package::any_visual(project, |visual| {
            if let Some(program) = &visual.material_program {
                register_material(program);
            }
            false
        });
        let all_post: BTreeSet<_> = project
            .scenes()
            .flat_map(|scene| scene.post_process.iter().cloned())
            .collect();
        for effect in &all_post {
            if matches!(effect, PostEffect::Wgsl { .. }) {
                keys.insert(ShaderKey::Post(effect.clone()));
            }
        }
        let materials = keys
            .iter()
            .filter_map(|key| match key {
                ShaderKey::Material(program) => Some(program.clone()),
                _ => None,
            })
            .collect();
        let mut files = Vec::with_capacity(keys.len());
        for key in keys {
            let path = directory.join(key.filename());
            match File::create_new(&path) {
                Ok(mut file) => file.write_all(key.original().as_bytes())?,
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
            files.push(WatchedFile {
                observed: FileRevision::Source(key.original().to_owned()),
                key,
                path: PreparedReadPath::new(path)?,
                pending: None,
            });
        }
        Ok(Self {
            files,
            materials,
            all_post,
            applied: Sources::new(),
            next_scan: Instant::now(),
            scratch: Vec::new(),
            dirty: false,
            rejected: false,
        })
    }

    /// Returns the files monitored by this watcher, including built-in shaders.
    pub fn files(&self) -> impl Iterator<Item = &Path> {
        self.files.iter().map(|file| file.path.as_path())
    }

    /// Restore the last accepted sources after recreating the renderer on a new device.
    pub fn restore(&self, renderer: &mut Renderer) -> Result<(), Diagnostic> {
        if self.applied.is_empty() {
            return Ok(());
        }
        renderer
            .apply_shader_sources(self.applied.clone(), &self.materials, self.all_post.clone())
            .map_err(|failure| self.diagnostic(failure))
    }

    /// Check for saves at a bounded rate. Call before drawing or retaining a frame.
    /// The return value signals that a replacement was installed and the host should redraw.
    pub fn poll(&mut self, renderer: &mut Renderer, emit: impl FnMut(ReloadEvent)) -> bool {
        let now = Instant::now();
        if now < self.next_scan {
            return false;
        }
        self.next_scan = now + SCAN_INTERVAL;
        self.scan(renderer, emit)
    }

    fn scan(&mut self, renderer: &mut Renderer, mut emit: impl FnMut(ReloadEvent)) -> bool {
        for file in &mut self.files {
            self.scratch.clear();
            let observation = file.path.open().and_then(|source| {
                source
                    .take((SOURCE_LIMIT + 1) as u64)
                    .read_to_end(&mut self.scratch)?;
                if self.scratch.len() > SOURCE_LIMIT {
                    return Err(std::io::Error::new(
                        ErrorKind::InvalidData,
                        "WGSL file exceeds 64 KiB",
                    ));
                }
                std::str::from_utf8(&self.scratch)
                    .map_err(|error| std::io::Error::new(ErrorKind::InvalidData, error))
            });
            if matches!((&file.observed, &observation), (FileRevision::Source(old), Ok(new)) if old == new)
            {
                file.pending = None;
                continue;
            }
            let observation = match observation {
                Ok(source) => FileRevision::Source(source.to_owned()),
                Err(error) => FileRevision::Unreadable(error.to_string()),
            };
            if file.observed == observation {
                file.pending = None;
                continue;
            }
            if file.pending.as_ref() != Some(&observation) {
                file.pending = Some(observation);
                continue;
            }
            file.pending = None;
            if let FileRevision::Unreadable(error) = &observation {
                self.rejected = true;
                emit(ReloadEvent::Rejected(Diagnostic {
                    path: file.path.as_path().to_path_buf(),
                    position: None,
                    message: error.clone(),
                }));
            }
            file.observed = observation;
            self.dirty = true;
        }
        if !self.dirty || self.files.iter().any(|file| file.pending.is_some()) {
            return false;
        }
        self.dirty = false;
        // A missing/unreadable file is a rejected source revision, just like
        // invalid WGSL. Never install the readable subset of the same save.
        // When the file becomes readable its next stable observation sets dirty.
        if self.files.iter().any(|file| matches!(file.observed, FileRevision::Unreadable(_))) {
            return false;
        }
        let mut candidate = Sources::new();
        for file in &self.files {
            let source = match &file.observed {
                FileRevision::Source(source) if source != file.key.original() => Some(source),
                FileRevision::Source(_) => None,
                FileRevision::Unreadable(_) => unreachable!("unreadable files rejected above"),
            };
            if let Some(source) = source {
                candidate.insert(file.key.clone(), source.clone());
            }
        }
        if candidate == self.applied {
            if self.rejected
                && self
                    .files
                    .iter()
                    .all(|file| matches!(file.observed, FileRevision::Source(_)))
            {
                self.rejected = false;
                emit(ReloadEvent::Current);
            }
            return false;
        }
        let paths: Vec<_> = self
            .files
            .iter()
            .filter(|file| candidate.get(&file.key) != self.applied.get(&file.key))
            .map(|file| file.path.as_path().to_path_buf())
            .collect();
        emit(ReloadEvent::Compiling(paths.clone()));
        match renderer.apply_shader_sources(
            candidate.clone(),
            &self.materials,
            self.all_post.clone(),
        ) {
            Ok(()) => {
                self.applied = candidate;
                self.rejected = false;
                emit(ReloadEvent::Applied(paths));
                true
            }
            Err(failure) => {
                self.rejected = true;
                emit(ReloadEvent::Rejected(self.diagnostic(failure)));
                false
            }
        }
    }

    fn diagnostic(&self, failure: BuildFailure) -> Diagnostic {
        let path = self
            .files
            .iter()
            .find(|file| file.key == failure.key)
            .map_or_else(
                || PathBuf::from(failure.key.filename()),
                |file| file.path.as_path().to_path_buf(),
            );
        Diagnostic {
            path,
            position: failure.position,
            message: failure.message,
        }
    }
}

struct BuildFailure {
    key: ShaderKey,
    position: Option<SourcePosition>,
    message: String,
}

fn source_text<'a>(sources: &'a Sources, key: &'a ShaderKey) -> &'a str {
    sources
        .get(key)
        .map_or_else(|| key.original(), String::as_str)
}

fn builtin_text(sources: &Sources, builtin: Builtin) -> &str {
    sources
        .get(&ShaderKey::Builtin(builtin))
        .map_or_else(|| builtin.source(), String::as_str)
}

fn validate_module(
    key: &ShaderKey,
    composed: &str,
    editable: &str,
    offset: usize,
) -> Result<(), BuildFailure> {
    validate_sections(composed, &[(key, editable, offset)])
}

fn validate_sections(
    composed: &str,
    sections: &[(&ShaderKey, &str, usize)],
) -> Result<(), BuildFailure> {
    let failure = |message, location: Option<naga::SourceLocation>| {
        let (key, editable, offset) = location
            .and_then(|location| {
                sections
                    .iter()
                    .rev()
                    .find(|(_, _, offset)| *offset <= location.offset as usize)
            })
            .copied()
            .unwrap_or(sections[0]);
        let position = location.and_then(|location| {
            let relative = (location.offset as usize).checked_sub(offset)?;
            (relative <= editable.len() && editable.is_char_boundary(relative)).then(|| {
                let prefix = &editable[..relative];
                SourcePosition {
                    line: 1 + prefix.bytes().filter(|&byte| byte == b'\n').count() as u32,
                    column: 1 + prefix
                        .rsplit('\n')
                        .next()
                        .unwrap_or_default()
                        .chars()
                        .count() as u32,
                }
            })
        });
        BuildFailure {
            key: key.clone(),
            position,
            message,
        }
    };
    let module = naga::front::wgsl::parse_str(composed)
        .map_err(|error| failure(error.emit_to_string(composed), error.location(composed)))?;
    naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::all(),
    )
    .validate(&module)
    .map_err(|error| failure(error.emit_to_string(composed), error.location(composed)))?;
    Ok(())
}

fn validate_user(key: &ShaderKey, source: &str) -> Result<(), BuildFailure> {
    let (entry, parameters, result, prelude): (&str, &[&str], &str, &str) = match key {
        ShaderKey::Material(MaterialProgram::WgslV2 { .. }) => (
            "user_material_v2",
            &["vec4", "vec2", "f32", "vec4", "vec4"],
            "vec4",
            "",
        ),
        ShaderKey::Material(_) => ("user_material", &["vec3", "vec2"], "vec3", ""),
        ShaderKey::Post(_) => ("post_effect", &["vec4", "vec2"], "vec4", POST_PRELUDE),
        ShaderKey::Builtin(_) => return Ok(()),
    };
    let composed = format!("{prelude}{source}");
    validate_module(key, &composed, source, prelude.len())?;
    crate::material::validate_wgsl_function(source, entry, parameters, result, prelude).map_err(
        |message| BuildFailure {
            key: key.clone(),
            position: Some(SourcePosition {
                line: source
                    .lines()
                    .position(|line| line.contains(entry))
                    .unwrap_or(0) as u32
                    + 1,
                column: 1,
            }),
            message,
        },
    )
}

fn scoped_gpu<T>(
    device: &wgpu::Device,
    key: &ShaderKey,
    build: impl FnOnce() -> T,
) -> Result<T, BuildFailure> {
    for filter in [
        wgpu::ErrorFilter::OutOfMemory,
        wgpu::ErrorFilter::Internal,
        wgpu::ErrorFilter::Validation,
    ] {
        device.push_error_scope(filter);
    }
    let staged = build();
    let mut first = None;
    for _ in 0..3 {
        let error = pollster::block_on(device.pop_error_scope());
        first = first.or(error);
    }
    if let Some(error) = first {
        return Err(BuildFailure {
            key: key.clone(),
            position: None,
            message: error.to_string(),
        });
    }
    Ok(staged)
}

pub(super) struct Overrides {
    sources: Sources,
    post_effects: BTreeSet<PostEffect>,
    pub reflection: Option<wgpu::RenderPipeline>,
}

impl Overrides {
    pub(super) fn water(&self) -> &str {
        builtin_text(&self.sources, Builtin::Water)
    }

    pub(super) fn material(&self, program: &MaterialProgram) -> Option<MaterialProgram> {
        let source = self
            .sources
            .get(&ShaderKey::Material(program.clone()))?
            .clone();
        match program {
            MaterialProgram::Wgsl { .. } => Some(MaterialProgram::Wgsl { source }),
            MaterialProgram::WgslV2 { .. } => Some(MaterialProgram::WgslV2 { source }),
            MaterialProgram::V1 { .. } => None,
        }
    }

    #[cfg(feature = "post-fx")]
    fn filter_base(&self, renderer: &Renderer) -> super::filters::Filters {
        let fullscreen = builtin_text(&self.sources, Builtin::Fullscreen);
        let filters = builtin_text(&self.sources, Builtin::Filters);
        super::filters::Filters::with_shader(
            &renderer.device,
            &renderer.config,
            &renderer.texture_layout,
            &format!("{fullscreen}\n{filters}"),
        )
    }

    #[cfg(feature = "post-fx")]
    fn prepare_post(
        &self,
        renderer: &Renderer,
        filters: &mut super::filters::Filters,
        effect: &PostEffect,
    ) {
        let fullscreen = builtin_text(&self.sources, Builtin::Fullscreen);
        let source = self
            .sources
            .get(&ShaderKey::Post(effect.clone()))
            .map_or_else(|| effect.wgsl(), String::as_str);
        filters.prepare_authored_shader(&renderer.device, effect, fullscreen, source);
    }

    #[cfg(feature = "post-fx")]
    pub(super) fn build_filters(&self, renderer: &Renderer) -> super::filters::Filters {
        let mut staged = self.filter_base(renderer);
        for effect in &self.post_effects {
            self.prepare_post(renderer, &mut staged, effect);
        }
        staged
    }
}

impl Renderer {
    /// Reapply accepted shader sources to staged resources before the live
    /// presentation surface is transferred. A failed compilation leaves the
    /// current renderer and surface untouched.
    pub(super) fn restore_development_overrides(
        &self,
        staged: &mut Renderer,
        project: &Project,
    ) -> Result<(), String> {
        let Some(overrides) = &self.shader_overrides else {
            return Ok(());
        };
        let mut materials = BTreeSet::new();
        let mut register = |program: &MaterialProgram| {
            if matches!(program, MaterialProgram::Wgsl { .. } | MaterialProgram::WgslV2 { .. }) {
                materials.insert(program.clone());
            }
        };
        for asset in project.settings.materials.values() {
            if let Some(program) = &asset.program { register(program); }
        }
        crate::package::any_visual(project, |visual| {
            if let Some(program) = &visual.material_program { register(program); }
            false
        });
        let post_effects: BTreeSet<_> = project.scenes()
            .flat_map(|scene| scene.post_process.iter().cloned()).collect();
        let sources = overrides.sources.iter().filter(|(key, _)| match key {
            ShaderKey::Builtin(_) => true,
            ShaderKey::Material(program) => materials.contains(program),
            ShaderKey::Post(effect) => post_effects.contains(effect),
        }).map(|(key, source)| (key.clone(), source.clone())).collect();
        staged.apply_shader_sources(sources, &materials.into_iter().collect::<Vec<_>>(), post_effects)
            .map_err(|failure| failure.message)
    }

    fn apply_shader_sources(
        &mut self,
        sources: Sources,
        known_materials: &[MaterialProgram],
        post_effects: BTreeSet<PostEffect>,
    ) -> Result<(), BuildFailure> {
        let prior = self.shader_overrides.as_ref();
        let changed = |key| sources.get(key) != prior.and_then(|old| old.sources.get(key));
        for (key, source) in &sources {
            if changed(key) {
                validate_user(key, source)?;
            }
        }
        let water = ShaderKey::Builtin(Builtin::Water);
        let scanlines = ShaderKey::Builtin(Builtin::Scanlines);
        let fullscreen = ShaderKey::Builtin(Builtin::Fullscreen);
        let filter_source = ShaderKey::Builtin(Builtin::Filters);
        let water_changed = changed(&water);
        let fullscreen_changed = changed(&fullscreen);
        let water_source = source_text(&sources, &water);
        let fullscreen_source = source_text(&sources, &fullscreen);
        let builtins = if water_changed {
            let code = super::primitive_source_with_water(
                super::DEFAULT_MATERIAL,
                self.sprite_views,
                false,
                water_source,
            );
            validate_module(&water, &code, water_source, super::DEFAULT_MATERIAL.len() + 1)?;
            Some(scoped_gpu(&self.device, &water, || {
                PrimitivePipelines::new(
                    &self.device,
                    &self.primitive_layout,
                    &self.game_hud_layout,
                    self.config.format,
                    Some(0b1111),
                    code,
                )
            })?)
        } else {
            None
        };
        let overlays = if changed(&scanlines) {
            let source = source_text(&sources, &scanlines);
            validate_module(&scanlines, source, source, 0)?;
            Some(scoped_gpu(&self.device, &scanlines, || {
                let layout = self
                    .device
                    .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                        label: Some("MIR overlay pipeline layout"),
                        bind_group_layouts: &[],
                        push_constant_ranges: &[],
                    });
                OverlayPipelines::new(
                    &self.device,
                    self.config.format,
                    self.adapter_backend,
                    source,
                    Some(&layout),
                )
            })?)
        } else {
            None
        };
        let composition = if fullscreen_changed {
            validate_module(&fullscreen, fullscreen_source, fullscreen_source, 0)?;
            Some(scoped_gpu(&self.device, &fullscreen, || {
                self.compile_camera_composition(fullscreen_source)
            })?)
        } else {
            None
        };
        let reflection = if fullscreen_changed {
            Some(scoped_gpu(&self.device, &fullscreen, || {
                super::reflection::Reflection::compile_downsample(
                    &self.device,
                    &self.texture_layout,
                    self.config.format,
                    fullscreen_source,
                )
            })?)
        } else {
            prior.and_then(|old| old.reflection.clone())
        };

        let mut material_keys: BTreeSet<_> = sources
            .keys()
            .chain(prior.into_iter().flat_map(|old| old.sources.keys()))
            .filter_map(|key| match key {
                ShaderKey::Material(program) if changed(key) || water_changed => {
                    Some(program.clone())
                }
                _ => None,
            })
            .collect();
        if water_changed {
            material_keys.extend(known_materials.iter().cloned());
            material_keys.extend(
                self.material_pipelines
                    .iter()
                    .map(|slot| slot.program.clone()),
            );
        }
        let mut materials = Vec::with_capacity(material_keys.len());
        for program in material_keys {
            let key = ShaderKey::Material(program.clone());
            let authored = source_text(&sources, &key);
            let (source, extended) = match &program {
                MaterialProgram::Wgsl { .. } => (authored.to_owned(), false),
                MaterialProgram::WgslV2 { .. } => (authored.to_owned(), true),
                MaterialProgram::V1 { .. } => (
                    program.wgsl().map_err(|message| BuildFailure {
                        key: water.clone(),
                        position: None,
                        message,
                    })?,
                    false,
                ),
            };
            let code = super::primitive_source_with_water(
                &source,
                self.sprite_views,
                extended,
                water_source,
            );
            let (origin, editable, offset) = if water_changed {
                (&water, water_source, source.len() + 1)
            } else {
                (&key, authored, 0)
            };
            validate_module(origin, &code, editable, offset)?;
            let pipeline = scoped_gpu(&self.device, origin, || {
                self.create_material_pipelines(code, 0b1111)
            })?;
            materials.push((program, pipeline));
        }
        #[cfg(feature = "post-fx")]
        let filters_origin = if fullscreen_changed {
            Some(fullscreen.clone())
        } else if changed(&filter_source) {
            Some(filter_source.clone())
        } else {
            sources
                .keys()
                .chain(prior.into_iter().flat_map(|old| old.sources.keys()))
                .find(|key| matches!(key, ShaderKey::Post(_)) && changed(key))
                .cloned()
        };
        #[cfg(feature = "post-fx")]
        if matches!(&filters_origin, Some(ShaderKey::Builtin(_))) {
            let filters = source_text(&sources, &filter_source);
            let code = format!("{fullscreen_source}\n{filters}");
            validate_sections(
                &code,
                &[
                    (&fullscreen, fullscreen_source, 0),
                    (&filter_source, filters, fullscreen_source.len() + 1),
                ],
            )?;
        }
        #[cfg(not(feature = "post-fx"))]
        let _ = &filter_source;
        let replace_reflection = fullscreen_changed;
        let overrides = Overrides {
            sources,
            post_effects,
            reflection,
        };
        #[cfg(feature = "post-fx")]
        let filters = if let Some(origin) = filters_origin {
            let mut filters = scoped_gpu(&self.device, &origin, || overrides.filter_base(self))?;
            for effect in &overrides.post_effects {
                let key = ShaderKey::Post(effect.clone());
                let origin = if fullscreen_changed {
                    &fullscreen
                } else if matches!(effect, PostEffect::Wgsl { .. }) {
                    &key
                } else {
                    &origin
                };
                scoped_gpu(&self.device, origin, || {
                    overrides.prepare_post(self, &mut filters, effect)
                })?;
            }
            Some(filters)
        } else {
            None
        };

        if let Some(pipelines) = builtins {
            // MSDF has its own shader and may already have resident modes.
            self.primitives.sprites = pipelines.sprites;
            self.primitives.game_hud_pipeline = pipelines.game_hud_pipeline;
            self.primitives.lighting = pipelines.lighting;
            self.primitives.water_capture_mask = pipelines.water_capture_mask;
        }
        if let Some(pipelines) = overlays {
            self.overlays = Some(pipelines);
        }
        if let Some(pipeline) = composition {
            self.replace_composition_pipeline(pipeline);
        }
        if replace_reflection
            && let (Some(reflection), Some(pipeline)) =
                (&mut self.reflection, &overrides.reflection)
        {
            reflection.replace_downsample(pipeline.clone());
        }
        #[cfg(feature = "post-fx")]
        if let Some(mut filters) = filters {
            if let Some(previous) = &mut self.filters {
                filters.reuse_targets(previous);
            }
            self.filters = Some(filters);
        }
        for (program, pipeline) in materials {
            match self
                .material_pipelines
                .binary_search_by(|slot| slot.program.cmp(&program))
            {
                Ok(index) => self.material_pipelines[index].pipeline = Ok(pipeline),
                Err(index) => self.material_pipelines.insert(
                    index,
                    super::MaterialSlot {
                        program,
                        pipeline: Ok(pipeline),
                        used: false,
                        resident: true,
                    },
                ),
            }
        }
        self.shader_overrides = Some(overrides);
        self.surface_image_valid = false;
        self.presented_solid_frame = None;
        self.camera_targets.clear();
        for draws in &mut self.world_draws {
            draws.invalidate_shaders();
        }
        self.hud_draws.invalidate_shaders();
        self.offscreen_draw = None;
        self.caption_frames.clear();
        #[cfg(all(target_os = "macos", target_arch = "aarch64", feature = "zero-alloc"))]
        { self.motion = None; }
        self.bundle_compilation = super::draw_bundle::Compilation::Resident;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Entity, camera::View};

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            Self(std::env::temp_dir().join(format!("mir-wgsl-{}", uuid::Uuid::new_v4())))
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn opening_watcher_preserves_existing_shader_files() {
        let project = Project::new("WGSL workspace".into(), "empty").unwrap();
        let directory = TestDirectory::new();
        let first = ShaderWatch::open(&directory.0, &project).unwrap();
        assert!(first.files().any(|file| file.ends_with("fullscreen.wgsl")));
        let water = directory.0.join("water.wgsl");
        assert_eq!(fs::read_to_string(&water).unwrap(), Builtin::Water.source());
        fs::write(&water, "// unfinished edit").unwrap();
        ShaderWatch::open(&directory.0, &project).unwrap();
        assert_eq!(fs::read_to_string(water).unwrap(), "// unfinished edit");
    }

    #[cfg(feature = "post-fx")]
    #[test]
    #[ignore = "requires a native GPU adapter"]
    fn shader_saves_apply_atomically_and_keep_last_good_pixels() {
        let directory = TestDirectory::new();
        let mut project = Project::new("WGSL recovery".into(), "empty").unwrap();
        let mut sprite = Entity::sprite("Color patch", [0.; 3], [2., 2., 1.], [1.; 4]);
        let touch = |rgb| {
            format!(
                "fn user_material(rgb: vec3<f32>, uv: vec2<f32>) -> vec3<f32> {{ return {rgb}; }}"
            )
        };
        let visual = sprite.visual.as_mut().unwrap();
        visual.unlit = true;
        visual.material_program = Some(MaterialProgram::Wgsl {
            source: touch("vec3<f32>(1.0, 0.0, 0.0)"),
        });
        project.scene.entities.push(sprite);
        let post_signature = "fn post_effect(rgba: vec4<f32>, uv: vec2<f32>) -> vec4<f32>";
        project.scene.post_process = vec![PostEffect::Wgsl {
            source: format!("{post_signature} {{ return rgba; }}"),
        }];
        let mut watch = ShaderWatch::open(&directory.0, &project).unwrap();
        let material = watch
            .files()
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("material-")
            })
            .unwrap()
            .to_owned();
        let post = watch
            .files()
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("post-")
            })
            .unwrap()
            .to_owned();
        let scanlines = directory.0.join("scanlines.wgsl");
        let mut renderer = pollster::block_on(Renderer::offscreen(32, 32)).unwrap();
        let view = View {
            grid: false,
            zoom: 1.,
            ..Default::default()
        };
        let frame = |renderer: &mut Renderer, scene: &crate::Scene| {
            renderer.render(scene, &view, None).unwrap();
            let w = renderer.config.width as usize;
            let h = renderer.config.height as usize;
            let center = (h / 2 * w + w / 2) * 4;
            let pixels = renderer.pixels().unwrap();
            <[u8; 4]>::try_from(&pixels[center..center + 4]).unwrap()
        };
        let mut events = Vec::new();
        let red = [255, 0, 0, 255];
        let blue = [0, 0, 255, 255];
        // The first watched revision is bad. The packaged source still draws a valid frame.
        fs::write(
            &material,
            "fn user_material(rgb: vec3<f32>, uv: vec2<f32>) -> vec3<f32> {\n return ?;\n}",
        )
        .unwrap();
        assert!(!watch.scan(&mut renderer, |event| events.push(event)));
        assert!(events.is_empty());
        assert!(!watch.scan(&mut renderer, |event| events.push(event)));
        let Some(ReloadEvent::Rejected(diagnostic)) = events.last() else {
            panic!("{events:?}")
        };
        assert_eq!(diagnostic.path, material);
        assert_eq!(diagnostic.position.unwrap().line, 2);
        assert_eq!(frame(&mut renderer, &project.scene), red);
        events.clear();
        assert!(!watch.scan(&mut renderer, |event| events.push(event)));
        assert!(events.is_empty());

        fs::write(&material, touch("vec3<f32>(0.0, 1.0, 0.0)")).unwrap();
        fs::write(
            &post,
            format!(
                "@group(2) @binding(0) var stray: sampler;\n{post_signature} {{ return rgba; }}"
            ),
        )
        .unwrap();
        assert!(!watch.scan(&mut renderer, |_| {}));
        assert!(!watch.scan(&mut renderer, |event| events.push(event)));
        assert!(
            matches!(events.last(), Some(ReloadEvent::Rejected(Diagnostic { path, .. })) if path == &post)
        );
        assert_eq!(frame(&mut renderer, &project.scene), red);

        // An intermediate save is replaced before the next stable observation.
        fs::write(
            &post,
            format!("{post_signature} {{ return vec4<f32>(1.0); }}"),
        )
        .unwrap();
        assert!(!watch.scan(&mut renderer, |_| {}));
        fs::write(
            &post,
            format!("{post_signature} {{ return vec4<f32>(rgba.r, rgba.b, rgba.g, rgba.a); }}"),
        )
        .unwrap();
        assert!(!watch.scan(&mut renderer, |_| {}));
        assert!(watch.scan(&mut renderer, |_| {}));
        assert_eq!(frame(&mut renderer, &project.scene), blue);
        renderer.resize(24, 24);
        assert_eq!(frame(&mut renderer, &project.scene), blue);

        // Deleting one source must also reject a simultaneous valid save.
        let previous_post = fs::read(&post).unwrap();
        fs::remove_file(&post).unwrap();
        fs::write(&material, touch("vec3<f32>(1.0, 0.0, 0.0)")).unwrap();
        events.clear();
        assert!(!watch.scan(&mut renderer, |_| {}));
        assert!(!watch.scan(&mut renderer, |event| events.push(event)));
        assert!(matches!(events.as_slice(), [ReloadEvent::Rejected(Diagnostic { path, position: None, .. })] if path == &post));
        assert_eq!(frame(&mut renderer, &project.scene), blue);
        assert!(!watch.scan(&mut renderer, |_| {}));
        // Restore the exact last-good pair (as with an IDE Undo).
        fs::write(&post, previous_post).unwrap();
        fs::write(&material, touch("vec3<f32>(0.0, 1.0, 0.0)")).unwrap();
        events.clear();
        assert!(!watch.scan(&mut renderer, |_| {}));
        assert!(!watch.scan(&mut renderer, |event| events.push(event)));
        assert!(matches!(events.as_slice(), [ReloadEvent::Current]));
        assert_eq!(frame(&mut renderer, &project.scene), blue);

        let overlay_source = Builtin::Scanlines
            .source()
            .replace("fn fragment_main(", "fn old_fragment_main(");
        let incompatible_layout = format!(
            "{overlay_source}\n@group(0) @binding(0) var<uniform> debug_color: vec4<f32>;\n@fragment fn fragment_main() -> @location(0) vec4<f32> {{ return debug_color; }}"
        );
        fs::write(&scanlines, incompatible_layout).unwrap();
        assert!(!watch.scan(&mut renderer, |_| {}));
        assert!(!watch.scan(&mut renderer, |event| events.push(event)));
        assert!(
            matches!(events.last(), Some(ReloadEvent::Rejected(Diagnostic { path, message, .. })) if path.ends_with("scanlines.wgsl") && message.contains("binding"))
        );
        assert_eq!(frame(&mut renderer, &project.scene), blue);

        fs::write(&scanlines, format!("{overlay_source}\n@fragment fn fragment_main() -> @location(0) vec4<f32> {{ return vec4<f32>(1.0, 1.0, 0.0, 1.0); }}")).unwrap();
        fs::write(
            directory.0.join("fullscreen.wgsl"),
            format!("{}\n// refreshed", Builtin::Fullscreen.source()),
        )
        .unwrap();
        fs::write(
            directory.0.join("water.wgsl"),
            format!("{}\n// refreshed", Builtin::Water.source()),
        )
        .unwrap();
        fs::write(
            directory.0.join("filters.wgsl"),
            format!("{}\n// refreshed", Builtin::Filters.source()),
        )
        .unwrap();
        assert!(!watch.scan(&mut renderer, |_| {}));
        assert!(
            watch.scan(&mut renderer, |event| events.push(event)),
            "{events:?}"
        );
        project.scene.entities[0].scanlines = true;
        assert_eq!(frame(&mut renderer, &project.scene), [255, 255, 0, 255]);

        let mut replacement = pollster::block_on(Renderer::offscreen(32, 32)).unwrap();
        watch.restore(&mut replacement).unwrap();
        assert_eq!(frame(&mut replacement, &project.scene), [255, 255, 0, 255]);
    }
}
