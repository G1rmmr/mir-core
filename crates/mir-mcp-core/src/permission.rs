//! Actions that stay off until the user allows them.
use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Permission {
    /// Write Rust script source into the project.
    Scripts,
    /// Run rustc on the project's scripts and write a game package.
    Build,
    /// Compile and execute the game without a window.
    Run,
    /// Write a distributable game to a path outside the project folder.
    Export,
}

impl Permission {
    pub const ALL: [Self; 4] = [Self::Scripts, Self::Build, Self::Run, Self::Export];

    pub fn name(self) -> &'static str {
        match self {
            Self::Scripts => "scripts",
            Self::Build => "build",
            Self::Run => "run",
            Self::Export => "export",
        }
    }

    /// What the permission lets a tool do, phrased for the person who decides.
    pub fn summary(self) -> &'static str {
        match self {
            Self::Scripts => "write Rust script source into the project",
            Self::Build => "run rustc on the project's scripts and write a game package",
            Self::Run => "compile the project's scripts and run the game without a window",
            Self::Export => "write a distributable game to a folder you name, outside the project",
        }
    }

    /// Parse `--allow` values: a comma-separated list of names, or `all`.
    pub fn parse_list(text: &str) -> Result<BTreeSet<Self>, String> {
        let mut granted = BTreeSet::new();
        for item in text
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
        {
            if item == "all" {
                granted.extend(Self::ALL);
                continue;
            }
            granted.insert(
                Self::ALL
                    .into_iter()
                    .find(|permission| permission.name() == item)
                    .ok_or_else(|| {
                        format!("Unknown permission {item}; use scripts, build, run, export or all")
                    })?,
            );
        }
        Ok(granted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lists_and_rejects_unknown_names() {
        assert_eq!(
            Permission::parse_list("build, run").unwrap(),
            BTreeSet::from([Permission::Build, Permission::Run])
        );
        assert_eq!(Permission::parse_list("all").unwrap().len(), 4);
        assert!(Permission::parse_list("").unwrap().is_empty());
        assert!(Permission::parse_list("build,shell").is_err());
    }
}
