//! Starter source for game-authored scripts.
pub const ENTITY: &str = include_str!("script_templates/entity.rs");

pub const SYSTEM: &str = include_str!("script_templates/system.rs");

pub fn next_entity_path(project: &mir_engine::Project) -> String {
    (1..)
        .map(|n| {
            if n == 1 {
                "scripts/new.rs".into()
            } else {
                format!("scripts/new-{n}.rs")
            }
        })
        .find(|path| !project.scripts.keys().any(|s| s.eq_ignore_ascii_case(path)))
        .expect("finite project script list")
}
