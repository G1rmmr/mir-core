use serde_json::Value;

pub(super) fn print(report: &Value, json: bool) -> super::Result<()> {
    if json {
        let mut report = report.clone();
        report["ok"] = Value::Bool(true);
        println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
        );
        return Ok(());
    }
    println!("Build report");
    let budgets = report["budgets"]
        .as_object()
        .ok_or("Missing build budgets")?;
    for (label, budget) in budgets {
        if budget.is_object() {
            println!(
                "{label}: {} / {} ({} remaining)",
                budget["used"], budget["limit"], budget["remaining"]
            );
        } else {
            println!("{label}: {budget}");
        }
    }
    let package = &report["portable_package_bytes"];
    println!(
        "portable_package_bytes: {} / {} ({} remaining)",
        package["used"], package["limit"], package["remaining"]
    );
    for (label, entries) in [
        ("Texture", &report["textures"]),
        ("Unused texture", &report["unused_texture_paths"]),
        ("Wasm", &report["guests"]),
        ("Scene", &report["scene_builds"]),
        ("Clip", &report["clip_builds"]),
        ("Sound", &report["sounds"]),
    ] {
        if let Some(entries) = entries.as_object() {
            for (id, info) in entries {
                println!("{label} {id}: {info}");
            }
        }
    }
    if !report["atlas"].is_null() {
        println!("Atlas: {}", report["atlas"]);
    }
    if !report["rust_build"].is_null() {
        println!("Rust cache: {}", report["rust_build"]);
    }
    Ok(())
}
