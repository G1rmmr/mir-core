//! Plans and assembles game data from an immutable snapshot and explicit input providers.
#![forbid(unsafe_code)]
pub mod analysis;
mod scenes;
mod budgets;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use mir_engine::{
    Project,
    authoring::SceneGraph,
    package::{
        GamePackage, RuntimeLayout, MAX_PACKAGED_TEXTURE_BYTES, NATIVE_BUNDLE_CAPABILITY, PLAYER_EXPOSURE_TIMING,
        PLAYER_TEXTURE_CAPABILITY, TextureAtlas,
        atlas::{ATLAS_GUTTER, ATLAS_PAGE_SIDE, AtlasPage, AtlasPlacement, atlas_candidates},
        check_player_features,
    },
    texture::TextureAsset,
};
use scenes::{ClipRecord, SceneBuild, SceneCache, SceneRecord};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};
use uuid::Uuid;

type EncodedTextures = BTreeMap<String, Arc<str>>;

/// A cache owned by a caller that needs independent cold and incremental builds.
#[derive(Default)]
pub struct PackageCache {
    layout: RuntimeLayout,
    scenes: SceneCache,
    pngs: EncodedTextures,
    atlas: Option<Arc<CachedAtlas>>,
}

/// Encoded atlas pages and the slot of each image on them, keyed by the set of images.
struct CachedAtlas {
    key: String,
    pages: Vec<AtlasPage>,
    slots: BTreeMap<String, AtlasPlacement>,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Entry {
    Play,
    Export,
}

/// Guest compiler cache reuse and actual compilation calls for one build.
#[derive(Clone, Default, Serialize)]
pub struct RustBuildReport {
    pub sdk_reused: bool,
    pub rustc_invocations: usize,
    pub reused_modules: BTreeSet<String>,
}

/// Compiled guest modules with optional provider-specific cache evidence.
pub struct CompiledRust {
    pub modules: BTreeMap<String, Vec<u8>>,
    pub report: Option<RustBuildReport>,
}

/// Input implementations may use files, preloaded bytes or a separate guest compiler.
pub trait Inputs {
    fn png(&self, texture: &TextureAsset) -> Result<Vec<u8>, String>;
    fn sound(&self, path: &str, max_bytes: u64) -> Result<Vec<u8>, String>;
    /// Reads a UI font asset with the given byte limit.
    fn font(&self, path: &str, _max_bytes: u64) -> Result<Vec<u8>, String> {
        Err(format!("No UI font source available for {path}"))
    }
    fn rust_modules(
        &self,
        sources: &BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, Vec<u8>>, String>;

    /// Providers without incremental compilation can retain the original adapter.
    fn rust_modules_with_report(
        &self,
        sources: &BTreeMap<String, String>,
        cancellation: &Cancellation,
    ) -> Result<CompiledRust, String> {
        cancellation.checkpoint()?;
        Ok(CompiledRust { modules: self.rust_modules(sources)?, report: None })
    }
}

#[derive(Clone, Copy)]
pub struct Target<'a> {
    entry: Entry,
    template: Option<&'a [u8]>,
    atlas: bool,
    layout: RuntimeLayout,
}

impl<'a> Target<'a> {
    /// An ordinary portable game document, without selecting a player executable.
    pub fn portable(entry: Entry) -> Self {
        Self {
            entry,
            template: None,
            atlas: false,
            layout: RuntimeLayout::Legacy,
        }
    }

    /// Include the selected player's compatibility markers and capacity limits in validation.
    pub fn native(template: &'a [u8]) -> Self {
        Self {
            entry: Entry::Export,
            template: Some(template),
            atlas: false,
            layout: RuntimeLayout::Legacy,
        }
    }

    /// Packs the images sprites draw onto atlas pages, for packages that are distributed.
    /// Editor Play and other quick builds keep one PNG per texture.
    pub fn with_atlas(self) -> Self {
        Self { atlas: true, ..self }
    }

    /// Opt into a versioned runtime projection; legacy remains the default.
    pub fn with_runtime_layout(self, layout: RuntimeLayout) -> Self {
        Self { layout, ..self }
    }

    fn check(self, project: &Project) -> Result<(), String> {
        if let Some(template) = self.template {
            if !project.textures.is_empty()
                && ![PLAYER_TEXTURE_CAPABILITY, NATIVE_BUNDLE_CAPABILITY]
                    .into_iter()
                    .any(|marker| {
                        template
                            .windows(marker.len())
                            .any(|bytes| bytes == marker.as_bytes())
                    })
            {
                return Err(
                    "Player template does not support PNG assets. Rebuild the player template."
                        .into(),
                );
            }
            check_player_features(template, project)?;
        }
        Ok(())
    }
}

/// Cancelling prevents a pending build from being returned or published. Input providers
/// may finish an operation already in progress before observing cancellation.
#[derive(Clone, Default)]
pub struct Cancellation(Arc<Mutex<bool>>);

impl Cancellation {
    pub fn cancel(&self) {
        *self.0.lock().unwrap() = true;
    }

    pub fn checkpoint(&self) -> Result<(), String> {
        self.finish(|| Ok(()))
    }

    /// Run the final, short commit step or report that cancellation already won.
    pub fn finish<T>(&self, commit: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        let cancelled = self.0.lock().unwrap();
        if *cancelled {
            return Err("Game build was cancelled".into());
        }
        commit()
    }
}

#[derive(Ord, PartialOrd, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum TextureUse {
    Scene(Uuid),
    GameIcon(u32),
    /// A spawnable prefab draws the texture.
    Prefab(Uuid),
    /// A script can select any project texture at runtime.
    ComponentScript,
}

#[derive(Serialize)]
struct TextureRecord {
    path: String,
    sha256: String,
    bytes: usize,
    used_by: BTreeSet<TextureUse>,
    reused: bool,
}

/// What a build with an atlas packed, or why it kept every PNG on its own.
#[derive(Serialize)]
struct AtlasRecord {
    /// Width and height of each page.
    pages: Vec<[u32; 2]>,
    packed: BTreeSet<Uuid>,
    /// The pages came from the previous build because the same images were packed.
    reused: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    fallback: Option<String>,
}

#[derive(Serialize)]
struct SoundRecord {
    sha256: String,
    bytes: usize,
    scenes: BTreeSet<Uuid>,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    prefabs: BTreeSet<Uuid>,
}

#[derive(Serialize)]
struct GuestRecord {
    source_sha256: String,
    sha256: String,
    bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    reused: Option<bool>,
}

#[derive(Serialize)]
pub struct BuildReport {
    /// Build-time evidence only. Never serialized into the game or replay state.
    pub analysis: analysis::ProjectAnalysis,
    budgets: budgets::BuildBudgets,
    #[serde(skip)]
    portable_json_limit: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    portable_package_bytes: Option<budgets::Budget>,
    unused_texture_paths: BTreeMap<Uuid, String>,
    entry: Entry,
    target: &'static str,
    first_scene: Uuid,
    start_scene: Uuid,
    preserved_scenes: Vec<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exposure_player_capability: Option<&'static str>,
    project_sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    runtime_layout: Option<RuntimeLayout>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_project_sha256: Option<String>,
    scene_builds: BTreeMap<Uuid, SceneRecord>,
    clip_builds: BTreeMap<String, ClipRecord>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    material_programs: BTreeMap<String, BTreeMap<Uuid, BTreeSet<Uuid>>>,
    textures: BTreeMap<Uuid, TextureRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    atlas: Option<AtlasRecord>,
    unused_textures: Vec<Uuid>,
    sounds: BTreeMap<String, SoundRecord>,
    guests: BTreeMap<String, GuestRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rust_build: Option<RustBuildReport>,
}

impl BuildReport {
    /// Record the exact serialized size of a successfully published portable package.
    pub fn record_portable_size(&mut self, bytes: usize) {
        self.portable_package_bytes = Some(budgets::Budget::new(
            bytes as u64,
            self.portable_json_limit as u64,
        ));
    }
}

/// Spawnable prefabs with animations and materials baked and editor links removed.
fn bake_prefabs(document: &Project) -> Result<BTreeMap<Uuid, mir_engine::Prefab>, String> {
    let mut source = Project {
        prefabs: document.prefabs.clone(),
        animation_assets: document.animation_assets.clone(),
        ..Project::new(document.name.clone(), "empty")?
    };
    source.strip_prefabs_for_package();
    let mut prefabs = source.prefabs;
    for prefab in prefabs.values_mut() {
        let mut scene = mir_engine::Scene {
            entities: std::mem::take(&mut prefab.entities),
            ..source.scene.clone()
        };
        scene.bake_materials(&document.settings.materials)?;
        prefab.entities = scene.entities;
    }
    Ok(prefabs)
}

pub struct PackagePlan<'a> {
    regions: Option<analysis::regions::RegionAnalysis>,
    document: &'a Project,
    target: Target<'a>,
    start_scene: Uuid,
    first_scene: Uuid,
}

impl<'a> PackagePlan<'a> {
    /// Preserves every playable scene and the start/loading policy of the target.
    pub fn new(document: &'a Project, target: Target<'a>) -> Result<Self, String> {
        document.validate()?;
        let current = document.scene.id;
        let (first_scene, start_scene) = match target.entry {
            Entry::Play => (current, current),
            Entry::Export => {
                let start = document.flow.start.unwrap_or(current);
                (document.flow.start_loading.unwrap_or(start), start)
            }
        };
        Ok(Self {
            regions: None,
            document,
            target,
            start_scene,
            first_scene,
        })
    }

    /// Include world-overlap v1 evidence without changing the project schema.
    pub fn with_world_overlap(mut self, json: &[u8]) -> Result<Self, String> {
        self.regions = Some(analysis::regions::from_json(json)?);
        Ok(self)
    }

    /// Return the package, its deterministic content hashes and the cache for the next build.
    /// The supplied cache is immutable, so failed or concurrent builds cannot corrupt it.
    pub fn build(
        self,
        inputs: &impl Inputs,
        previous: &PackageCache,
        cancellation: &Cancellation,
    ) -> Result<(GamePackage, BuildReport, PackageCache), String> {
        cancellation.checkpoint()?;
        // Project before computing scene cache keys, not after baking. Keep legacy builds
        // on their existing path and never reuse scene caches across policy versions.
        let projected;
        let empty_cache;
        let document = if self.target.layout == RuntimeLayout::Legacy {
            self.document
        } else {
            projected = self.target.layout.project(self.document)?;
            &projected
        };
        let previous = if previous.layout == self.target.layout {
            previous
        } else {
            empty_cache = PackageCache::default();
            &empty_cache
        };
        let (scene, others, mut scene_build) =
            SceneBuild::assemble(document, &previous.scenes, cancellation)?;
        for (&size, &id) in &document.settings.game_icons {
            scene_build
                .textures
                .entry(id)
                .or_default()
                .insert(TextureUse::GameIcon(size));
        }
        let prefabs = bake_prefabs(document)?;
        for (&id, prefab) in &prefabs {
            mir_engine::package::visit_sound_paths(document, &prefab.entities, |path| {
                scene_build.sounds.entry(path.to_owned()).or_default().prefabs.insert(id);
            });
            let mut used = BTreeSet::new();
            mir_engine::collect_entity_textures(&prefab.entities, document, &mut used);
            for texture in used {
                scene_build
                    .textures
                    .entry(texture)
                    .or_default()
                    .insert(TextureUse::Prefab(id));
            }
        }
        let mut imports = BTreeMap::<String, BTreeSet<String>>::new();
        let mut guests = BTreeMap::new();
        let mut rust_modules = BTreeMap::new();
        let mut rust_build = None;
        if document.scripts.keys().any(|path| path.ends_with(".rs")) {
            cancellation.checkpoint()?;
            let compiled = inputs.rust_modules_with_report(&document.scripts, cancellation)?;
            rust_build = compiled.report;
            for (path, bytes) in compiled.modules {
                let source = document.scripts.get(&path)
                    .ok_or_else(|| format!("Unknown Rust module: {path}"))?;
                if bytes.is_empty() || bytes.len() > mir_engine::MAX_RUST_MODULE_BYTES {
                    return Err(format!("Invalid compiled Rust script: {path}"));
                }
                let names = mir_engine::package::script_host_imports(&bytes)
                    .map_err(|error| format!("{path}: {error}"))?;
                if names.contains("set_field_texture") {
                    for &texture in document.textures.keys() {
                        scene_build.textures.entry(texture).or_default().insert(TextureUse::ComponentScript);
                    }
                }
                imports.insert(path.clone(), names);
                guests.insert(
                    path.clone(),
                    GuestRecord {
                        source_sha256: sha256(source.as_bytes()),
                        sha256: sha256(&bytes),
                        bytes: bytes.len(),
                        reused: rust_build.as_ref().map(|report| report.reused_modules.contains(&path)),
                    },
                );
                rust_modules.insert(path, STANDARD.encode(&bytes));
            }
        }
        let mut unused_textures = Vec::new();
        let mut used_textures = BTreeMap::new();
        for (&id, texture) in &document.textures {
            if scene_build.textures.contains_key(&id) {
                used_textures.insert(id, texture.clone());
            } else {
                unused_textures.push(id);
            }
        }
        let mut baked = Project {
            flow: SceneGraph {
                start: document.flow.start,
                start_loading: document.flow.start_loading,
                scenes: others,
                links: document.flow.links.clone(),
                positions: document.flow.positions.clone(),
                additive: document.flow.additive.clone(),
            },
            schema_version: document.schema_version,
            id: document.id,
            name: document.name.clone(),
            settings: mir_engine::ProjectSettings {
                materials: BTreeMap::new(),
                ..document.settings.clone()
            },
            scene,
            scripts: document.scripts.clone(),
            rust_modules,
            components: document.components.clone(),
            systems: document.systems.clone(),
            events: document.events.clone(),
            timers: document.timers.clone(),
            sprite_sheets: document
                .sprite_sheets
                .iter()
                .filter(|(id, _)| used_textures.contains_key(*id))
                .map(|(&id, sheet)| (id, sheet.clone()))
                .collect(),
            textures: used_textures,
            sound_clips: document.sound_clips.clone(),
            animation_assets: BTreeMap::new(),
            prefabs,
        };
        // Values edited in Rust skip the parser's canonical number spelling.
        baked.canonicalize_numbers();
        let mut game = GamePackage::from_baked_project(baked)?;

        game.project.validate()?;
        self.target.check(&game.project)?;
        if !game.project.rust_modules.is_empty()
            && let Some(error) = mir_engine::runtime::validate_scripts(&game.project)
                .into_iter()
                .find(|error| error.file.ends_with(".rs"))
        {
            return Err(format!("{}: {}", error.file, error.message));
        }

        let mut remaining = MAX_PACKAGED_TEXTURE_BYTES;
        let mut textures = BTreeMap::new();
        let mut pngs = EncodedTextures::new();
        for (id, used_by) in scene_build.textures {
            cancellation.checkpoint()?;
            let texture = game
                .project
                .textures
                .get(&id)
                .ok_or("Unknown texture in package plan")?;
            // Confirm the source still matches the document, including on a cache hit.
            let bytes = inputs.png(texture)?;
            if bytes.len() > mir_engine::texture::MAX_TEXTURE_BYTES
                || sha256(&bytes) != texture.sha256
            {
                return Err(format!(
                    "Texture data changed or is damaged: {}",
                    texture.name
                ));
            }
            remaining = budgets::consume_png(remaining, bytes.len(), &texture.path())?;
            let prior = pngs
                .get(&texture.sha256)
                .or_else(|| previous.pngs.get(&texture.sha256))
                .cloned();
            let reused = prior.is_some();
            let encoded = prior.unwrap_or_else(|| Arc::from(STANDARD.encode(&bytes)));
            game.textures.insert(id, encoded.to_string());
            pngs.insert(texture.sha256.clone(), encoded);
            textures.insert(
                id,
                TextureRecord {
                    path: texture.path(),
                    sha256: texture.sha256.clone(),
                    bytes: bytes.len(),
                    used_by,
                    reused,
                },
            );
        }

        let mut remaining = 32 * 1024 * 1024;
        let mut sounds = BTreeMap::new();
        for (path, uses) in scene_build.sounds {
            mir_engine::validate_sound_path(&path)?;
            cancellation.checkpoint()?;
            let bytes = inputs.sound(&path, remaining)?;
            remaining = remaining
                .checked_sub(bytes.len() as u64)
                .ok_or("Packaged audio exceeds 32 MiB")?;
            game.sounds.insert(path.clone(), STANDARD.encode(&bytes));
            sounds.insert(
                path,
                SoundRecord {
                    sha256: sha256(&bytes),
                    bytes: bytes.len(),
                    scenes: uses.scenes,
                    prefabs: uses.prefabs,
                },
            );
        }
        let mut remaining_fonts = mir_engine::ui_font::MAX_UI_FONT_BYTES;
        for path in &game.project.settings.ui_fonts {
            cancellation.checkpoint()?;
            let limit = remaining_fonts.min(mir_engine::ui_font::MAX_FONT_BYTES);
            let bytes = inputs.font(path, limit as u64)?;
            remaining_fonts = remaining_fonts.checked_sub(bytes.len()).ok_or("Packaged UI fonts exceed 24 MiB")?;
            mir_engine::ui_font::validate_bytes(&bytes).map_err(|error| format!("{path}: {error}"))?;
            let chars = game.project.scenes().flat_map(|s| &s.entities)
                .chain(game.project.prefabs.values().flat_map(|p| &p.entities))
                .filter_map(|e| e.ui.as_ref())
                .flat_map(|ui| ui.caption.chars().chain(ui.english.as_deref().unwrap_or("").chars()));
            game.ui_msdf.push(mir_engine::ui_msdf::build(&bytes, chars).ok().filter(|page| !page.glyphs.is_empty()));
            game.ui_fonts.insert(path.clone(), STANDARD.encode(bytes));
        }
        let (atlas, atlas_cache) = if self.target.atlas {
            cancellation.checkpoint()?;
            let (record, cache) = pack_atlas(&mut game, previous.atlas.as_ref())?;
            (Some(record), cache)
        } else {
            (None, None)
        };
        game.validate()?;
        let mut material_programs: BTreeMap<String, BTreeMap<Uuid, BTreeSet<Uuid>>> =
            BTreeMap::new();
        for scene in game.project.scenes() {
            for entity in &scene.entities {
                if let Some(program) = entity
                    .visual
                    .as_ref()
                    .and_then(|visual| visual.material_program.as_ref())
                {
                    let key = hash_value(&("mir.sprite-material.v1", program))?;
                    material_programs
                        .entry(key)
                        .or_default()
                        .entry(scene.id)
                        .or_default()
                        .insert(entity.id);
                }
            }
        }
        cancellation.checkpoint()?;
        let project_json = serde_json::to_vec(&game.project).map_err(|error| error.to_string())?;
        let source_hash = hash_value(self.document)?;
        // Include external inputs, but never cache hits or worker scheduling.
        let input_sha256 = hash_value(&(
            "mir.project-analysis.v1", &source_hash, self.target.entry, self.target.layout,
            self.target.atlas, self.target.template.map(sha256),
            guests.iter().map(|(path, record)| (path, &record.sha256)).collect::<BTreeMap<_, _>>(),
            sounds.iter().map(|(path, record)| (path, &record.sha256)).collect::<BTreeMap<_, _>>(),
            &game.ui_fonts, self.regions.as_ref().map(|r| &r.input_sha256),
        ))?;
        let analysis = analysis::collect(document, self.regions, &imports, input_sha256, cancellation)?;
        let report = BuildReport {
            analysis,
            budgets: budgets::BuildBudgets::new(document, &game, project_json.len()),
            portable_json_limit: game.portable_json_size_limit(),
            portable_package_bytes: None,
            unused_texture_paths: unused_textures.iter().map(|id| (*id, document.textures[id].path())).collect(),
            entry: self.target.entry,
            target: if self.target.template.is_some() {
                "native_template"
            } else {
                "portable"
            },
            start_scene: self.start_scene,
            first_scene: self.first_scene,
            preserved_scenes: scene_build.scenes.keys().copied().collect(),
            exposure_player_capability: scene_build.has_exposures.then_some(PLAYER_EXPOSURE_TIMING),
            project_sha256: sha256(&project_json),
            runtime_layout: (self.target.layout != RuntimeLayout::Legacy).then_some(self.target.layout),
            source_project_sha256: if self.target.layout != RuntimeLayout::Legacy {
                Some(source_hash)
            } else {
                None
            },
            scene_builds: scene_build.scenes,
            clip_builds: scene_build.clips,
            material_programs,
            textures,
            atlas,
            unused_textures,
            sounds,
            guests,
            rust_build,
        };
        Ok((
            game,
            report,
            PackageCache {
                layout: self.target.layout,
                scenes: scene_build.cache,
                pngs,
                atlas: atlas_cache,
            },
        ))
    }
}

/// Moves the PNGs that may share pages onto an atlas, unless the pages would exceed a
/// budget that the separate PNGs meet. Then the package keeps them and says why.
fn pack_atlas(
    game: &mut GamePackage,
    previous: Option<&Arc<CachedAtlas>>,
) -> Result<(AtlasRecord, Option<Arc<CachedAtlas>>), String> {
    let mut record = AtlasRecord {
        pages: Vec::new(),
        packed: BTreeSet::new(),
        reused: false,
        fallback: None,
    };
    let mut ids = atlas_candidates(&game.project);
    ids.retain(|id| game.textures.contains_key(id));
    let shas: BTreeSet<&str> = ids
        .iter()
        .map(|id| game.project.textures[id].sha256.as_str())
        .collect();
    if shas.len() < 2 {
        return Ok((record, None));
    }
    let key = sha256(
        format!("mir.atlas.v1 {ATLAS_PAGE_SIDE} {ATLAS_GUTTER} {}", Vec::from_iter(shas).join(" "))
            .as_bytes(),
    );
    let saved: Vec<(Uuid, String)> = ids.iter().map(|id| (*id, game.textures[id].clone())).collect();
    let cache = match previous.filter(|cached| cached.key == key) {
        Some(cached) => {
            game.atlas = TextureAtlas {
                pages: cached.pages.clone(),
                placements: ids
                    .iter()
                    .map(|id| (*id, cached.slots[&game.project.textures[id].sha256].clone()))
                    .collect(),
            };
            for id in &ids {
                game.textures.remove(id);
            }
            record.reused = true;
            Arc::clone(cached)
        }
        None => {
            if let Err(error) = game.pack_textures(&ids) {
                record.fallback = Some(error);
                return Ok((record, None));
            }
            let slots = game
                .atlas
                .placements
                .iter()
                .map(|(id, slot)| (game.project.textures[id].sha256.clone(), slot.clone()))
                .collect();
            Arc::new(CachedAtlas { key, pages: game.atlas.pages.clone(), slots })
        }
    };
    if let Some(reason) = atlas_over_budget(game, &saved) {
        game.atlas = TextureAtlas::default();
        game.textures.extend(saved);
        record.reused = false;
        record.fallback = Some(reason);
        return Ok((record, None));
    }
    record.pages = game.atlas.pages.iter().map(|page| [page.width, page.height]).collect();
    record.packed = ids;
    Ok((record, Some(cache)))
}

/// Why the packed package breaks a load budget that its separate PNGs keep, if it does.
fn atlas_over_budget(game: &GamePackage, saved: &[(Uuid, String)]) -> Option<String> {
    use mir_engine::texture::{MAX_TEXTURE_PIXELS, MAX_TEXTURES};
    let rendered = game.project.render_texture_ids();
    let pixels = |id: &Uuid| {
        let texture = &game.project.textures[id];
        u64::from(texture.width) * u64::from(texture.height)
    };
    let standalone: Vec<_> = rendered
        .iter()
        .filter(|id| !game.atlas.placements.contains_key(id))
        .collect();
    let page_pixels: u64 = game
        .atlas
        .pages
        .iter()
        .map(|page| u64::from(page.width) * u64::from(page.height))
        .sum();
    let packed_pixels: u64 = saved.iter().map(|(id, _)| pixels(id)).sum();
    let standalone_pixels: u64 = standalone.iter().map(|id| pixels(id)).sum();
    if page_pixels + standalone_pixels > MAX_TEXTURE_PIXELS
        && packed_pixels + standalone_pixels <= MAX_TEXTURE_PIXELS
    {
        return Some("Atlas pages exceed the 16 Mi pixel GPU budget".into());
    }
    if game.atlas.pages.len() + standalone.len() > MAX_TEXTURES
        && rendered.len() <= MAX_TEXTURES
    {
        return Some("Atlas pages exceed the GPU texture count".into());
    }
    let encoded = |png: &str| png.len() / 4 * 3;
    let page_bytes: usize = game.atlas.pages.iter().map(|page| encoded(&page.png)).sum();
    let inline_bytes: usize = game.textures.values().map(|png| encoded(png)).sum();
    let packed_bytes: usize = saved.iter().map(|(_, png)| encoded(png)).sum();
    if page_bytes + inline_bytes > MAX_PACKAGED_TEXTURE_BYTES
        && packed_bytes + inline_bytes <= MAX_PACKAGED_TEXTURE_BYTES
    {
        return Some("Atlas pages exceed the 32 MiB PNG budget".into());
    }
    None
}

fn hash_value(value: &impl Serialize) -> Result<String, String> {
    let mut digest = Sha256::new();
    serde_json::to_writer(&mut digest, value).map_err(|error| error.to_string())?;
    Ok(format!("{:x}", digest.finalize()))
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[cfg(test)]
mod tests;
