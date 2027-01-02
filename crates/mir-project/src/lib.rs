//! Saved MIR project folders, independent of any editor UI.
//!
//! A [`project::ProjectSession`] owns one locked project folder: it reads the
//! manifest, recovers interrupted saves and file operations, and writes changes
//! through the save journal. The other modules build game packages from that
//! folder, compile Rust scripts and export runnable games.
pub mod animation_file;
pub mod asset_files;
pub mod assets;
pub mod compiler;
pub mod export;
pub mod icon;
pub mod platform;
pub mod player_profiles;
pub mod project;
pub mod rust_scripts;
pub mod script_templates;
pub mod world_index;

pub use assets::{game_package, texture_bytes};
pub use project::{atomic_write, confined, read_limited};
