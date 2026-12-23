use crate::{Args, Result, open, project_root};
use mir_project::{project::diagnostics, rust_scripts};
use serde_json::{Value, json};

pub(super) fn generate(args: Args) -> Result<()> {
    args.exact(1)?;
    let session = open(&args.path(0, "project folder")?)?;
    let path = rust_scripts::ide::generate(&session.root, &session.editor.project)?;
    if path != session.root.join("rust-project.json") {
        println!(
            "Preserved existing rust-project.json; link this generated project in rust-analyzer:"
        );
    }
    println!("{}", path.display());
    Ok(())
}

pub(super) fn check(args: Args) -> Result<()> {
    let root = project_root(&args.path(0, "project folder")?);
    let (project_name, diagnostics): (Option<String>, Vec<Value>) = match open(&root) {
        Ok(session) => {
            let mut project = session.editor.project.clone();
            drop(session);
            let diagnostics = rust_scripts::ide::check(&mut project);
            (Some(project.name), diagnostics)
        }
        Err(error) => (None, diagnostics::open_failure(&root, &error)),
    };
    let errors = diagnostics
        .iter()
        .filter(|d| d["severity"] == "error")
        .count();
    println!(
        "{}",
        json!({
            "schema_version": 1, "ok": errors == 0, "project": project_name,
            "diagnostics": diagnostics,
        })
    );
    if errors == 0 {
        Ok(())
    } else {
        Err(format!("{errors} problem(s) found"))
    }
}
