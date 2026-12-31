//! Spawn evidence shared by builds and package consumers. Called before
//! publication or server conversion, never from the fixed-tick runtime.
mod demand;
mod spawns;
#[cfg(test)]
mod production_tests;

use crate::{Project, package::GamePackage};
use base64::{Engine as _, engine::general_purpose::STANDARD};
/// Per-pool request bounds and the first predicted shortage.
pub use demand::Demand;
/// A reservation, an authored command or a compiled spawn import.
pub use spawns::SpawnSource;
use std::collections::{BTreeMap, BTreeSet};

/// Collect spawn sources and demand by pool from a validated project.
///
/// Supply the complete map of module paths to compiled host imports. A script
/// that selects a target at runtime gets a separate report keyed by source ID.
/// Authored commands share a report for each scene, operation and target.
pub fn collect(
    project: &Project,
    imports: &BTreeMap<String, BTreeSet<String>>,
) -> (BTreeSet<SpawnSource>, BTreeMap<String, Demand>) {
    let mut sources = spawns::collect(project);
    for (path, operations) in imports {
        for op in operations {
            if matches!(op.as_str(), "game_spawn" | "spawn") {
                sources.insert(SpawnSource::script(path, op));
            }
        }
    }
    let demand = demand::collect(project, &mut sources);
    (sources, demand)
}

/// Check demand computed from the current build, never a serialized verdict.
///
/// Returns an error with the number of unresolved risks and the first source
/// in key order. Use [`check_repack`] when the input is an existing package.
pub fn check_distribution(reports: &BTreeMap<String, Demand>) -> Result<(), String> {
    let mut failures = reports.values().filter_map(|d| Some((d.risk_id?, d)));
    let Some((reason, first)) = failures.next() else {
        return Ok(());
    };
    let count = 1 + failures.count();
    let source = first.sources.first().map_or("", String::as_str);
    let short = match (first.first_short_batch, first.missing_slots) {
        (Some(batch), Some(slots)) => format!(" first_short_batch={batch} missing_slots={slots}"),
        _ => String::new(),
    };
    Err(format!(
        "Unresolved spawn risks={count} {reason} source={source}{short}. Check lifetime, pool capacity and repeated triggers."
    ))
}

/// Re-evaluate the original package before publishing a patch or stripping
/// server resources. Never trust a serialized verdict or a previous build report.
///
/// Rejects invalid packages, missing or stale reservations, invalid scripts and
/// unresolved spawn demand. A preview without a plan must be rebuilt from source.
pub fn check_repack(game: &GamePackage) -> Result<(), String> {
    game.validate()?;
    if game.pool_plan().is_none() {
        return Err(
            "Missing pool plan. Rebuild the game from its source project before distribution."
                .into(),
        );
    }
    let project = &game.project;
    if !project.rust_modules.is_empty()
        && let Some(error) = crate::runtime::validate_scripts(project)
            .into_iter()
            .find(|e| e.is_error())
    {
        return Err(error.to_string());
    }
    let mut imports = BTreeMap::new();
    for (path, encoded) in &project.rust_modules {
        let bytes = STANDARD
            .decode(encoded)
            .map_err(|_| format!("Invalid compiled module {path}"))?;
        imports.insert(path.clone(), crate::package::script_host_imports(&bytes)?);
    }
    let (_, demand) = collect(project, &imports);
    check_distribution(&demand)
}
