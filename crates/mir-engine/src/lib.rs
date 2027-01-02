//! MIR's 2D engine: the project and scene model, the portable game package, and the
//! deterministic fixed-tick runtime with physics, scripting, rendering and audio.
//!
//! The MIR editor, the standalone player (`mir-player`), the authority server
//! (`mir-server`), the browser runtime (`mir-web-runtime`) and the `mir` command all run
//! games through this crate. A program that only needs to load and simulate a game uses
//! three items:
//!
//! ```no_run
//! use mir_engine::package::GamePackage;
//! use mir_engine::runtime::{checkpoint::state_hash, exposure_trace, Runtime};
//!
//! # fn main() -> Result<(), String> {
//! // A package written by `mir build <project> -o game.json`.
//! let game = GamePackage::from_json(&std::fs::read("game.json").map_err(|e| e.to_string())?)?;
//! game.validate()?;
//! let mut runtime = Runtime::new(&game.project)?;
//! for tick in 0..600 {
//!     // No recorded inputs: every tick receives neutral input.
//!     exposure_trace::step(&mut runtime, &[], tick);
//! }
//! println!("{}", state_hash(&runtime)?);
//! # Ok(())
//! # }
//! ```
//!
//! `examples/headless-runner` in the repository is the same program as a crate outside
//! the workspace.
//!
//! # Where to start
//!
//! - [`package`]: reading and validating game packages, including the payload inside an
//!   exported player executable.
//! - [`scene`] (re-exported at the crate root): [`Project`], [`Scene`] and [`Entity`],
//!   the authored data that the editor saves and packages carry.
//! - [`runtime`]: [`runtime::Runtime`] advances a project at a fixed 60 Hz tick from
//!   [`runtime::Input`]. [`runtime::checkpoint`] saves and restores it and computes the
//!   state hash. The same package and the same inputs always give the same hash.
//! - `render` (feature `render`): the wgpu renderer used by the player, the editor
//!   viewport and the browser.
//! - `audio` (feature `native-audio`): native sound output.
//!
//! The other modules hold the data and rules those parts share: tile maps, textures,
//! materials, animation, camera, input bindings, gameplay rules, logic graphs, directed
//! sequences and localization.
//!
//! # Feature flags
//!
//! | Feature | Default | Effect |
//! | --- | --- | --- |
//! | `post-fx` | yes | Authored full-screen post effects in the renderer. |
//! | `zero-alloc` | yes | Uses MIR's vendored wgpu and Rapier to reserve runtime storage and Wasmtime to return native guest trap codes without building an error object. Requires the MIR workspace's `[patch.crates-io]` entries. Turn default features off to build against the crates.io releases of wgpu, Rapier and Wasmtime. The game rules are the same, but the first frames and ticks may allocate, a lost GPU device during presentation panics inside wgpu instead of returning an error, and the vendored Rapier schedules its broad-phase tree optimization differently, so physics-heavy scenes can produce a different state hash. Compare replay hashes only between builds with the same setting. |
//! | `render` | no | The wgpu renderer and the text rasterizer it needs (`ui-raster`). |
//! | `ui-raster` | no | Text and control rasterization used by `render`; it has no API of its own. |
//! | `native-audio` | no | Native audio output with rodio and oddio. Not available on `wasm32`. |
//! | `render-allocation-audit` | no | Counts GPU and allocator work per renderer call. Implies `render` and `zero-alloc`. |
//!
//! # Versioning and supported Rust
//!
//! The crate is versioned together with the rest of MIR and is in its 0.x series. A
//! change of the minor version (0.7 to 0.8) may change public items and the package,
//! checkpoint and project formats; a patch version does not. Every release keeps
//! reading older projects, packages and checkpoints. The public items will change
//! substantially while the runtime is generalized from its puzzle-platformer origins
//! into a general 2D runtime, and 1.0 follows that work.
//!
//! The minimum supported Rust version is the workspace's `rust-version`, currently
//! 1.100. Raising it is allowed in a minor release and is noted in the release notes.
#![forbid(unsafe_code)]

pub(crate) mod acoustics;
/// Whether this build uses the preallocated runtime. Used for native SDK capability reporting.
pub const ZERO_ALLOC_ENABLED: bool = cfg!(feature = "zero-alloc");

pub mod animation;
pub mod authoring;
pub mod camera;
pub mod collider;
pub mod direction;
pub mod effects;
pub mod fields;
pub mod frame_intent;
pub mod hud;
pub mod inbetween;
pub mod input;
pub mod joint;
pub mod localization;
pub mod material;
pub mod motion;
pub mod migrate;
pub mod native;
pub mod package;
pub mod prefab;
pub mod composition;
#[cfg(feature = "render")]
pub mod render;
pub mod runtime;
pub mod save;
pub mod ui_font;
pub mod ui_msdf;
pub mod gameplay;
pub mod game_state;
pub mod logic_graph;
pub mod scene;
pub mod scene_graph;
/// Compare authored spawn demand with the reservations available for distribution.
pub mod spawn_analysis;
pub(crate) mod script_vm;
#[cfg(all(feature = "render-allocation-audit", not(target_arch = "wasm32")))]
/// Instrument native script execution for the player allocation audit.
pub mod wasm_allocation_audit;
pub mod storage;
pub mod texture;
pub mod tile_animation;
pub mod tilemap;
pub mod time;

mod shape_geometry;
/// Bounded authoring and preparation of Bézier vector paths.
pub mod vector_path;
pub use scene::*;
pub use collider::{Collider2D, ColliderShape};
pub use joint::{Joint2D, JointKind};
pub use prefab::{DiagnosticKind, Prefab, PrefabLink, ProjectDiagnostic};
pub use texture::collect_entity_textures;

#[cfg(feature = "ui-raster")]
#[cfg_attr(not(feature = "render"), allow(dead_code))]
pub(crate) mod ui_raster;

#[cfg(all(feature = "native-audio", not(target_arch = "wasm32")))]
pub mod audio;
pub mod audio_mix;
