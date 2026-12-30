//! Distribution checks only. Preview builds retain the same reservations and reports.
use super::{Demand, ProjectAnalysis, SpawnSource, demand, spawns};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use mir_engine::package::GamePackage;
use std::collections::BTreeMap;

fn check(reports: &BTreeMap<String, Demand>) -> Result<(), String> {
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

impl ProjectAnalysis {
    /// Only use directly on the result returned by the current build.
    pub fn check_distribution(&self) -> Result<(), String> {
        check(&self.demand)
    }
}

/// Re-evaluate the original package before publishing a patch or stripping
/// server resources. Never trust a serialized verdict or a previous build report.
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
        && let Some(error) = mir_engine::runtime::validate_scripts(project)
            .into_iter()
            .find(|e| e.is_error())
    {
        return Err(error.to_string());
    }
    let mut sources = spawns::collect(project);
    for (path, encoded) in &project.rust_modules {
        let bytes = STANDARD
            .decode(encoded)
            .map_err(|_| format!("Invalid compiled module {path}"))?;
        for op in mir_engine::package::script_host_imports(&bytes)? {
            if matches!(op.as_str(), "game_spawn" | "spawn") {
                sources.insert(SpawnSource::script(path, &op));
            }
        }
    }
    check(&demand::collect(project, &mut sources))
}
