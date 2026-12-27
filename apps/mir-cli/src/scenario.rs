//! A test always starts from the authored state. Never open a player's save slot.
use super::{Args, Result, find_player, load_game};
use mir_engine::{
    authoring::FrameClip,
    runtime::{Runtime, exposure_trace},
};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
};
use uuid::Uuid;
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scenario {
    inputs: PathBuf,
    checks: Vec<Check>,
    #[serde(default)]
    tolerance: BTreeMap<String, u8>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Check {
    tick: usize,
    entities: Option<usize>,
    #[serde(default)]
    variables: BTreeMap<Uuid, f64>,
    event: Option<String>,
    baseline: Option<PathBuf>,
}
fn compare(dir: &Path, tick: usize, expected: &Path, tolerance: u8) -> Result<()> {
    let base = dir.join(format!("{tick}-baseline.png"));
    fs::copy(expected, &base).map_err(|e| format!("baseline {}: {e}", expected.display()))?;
    let read = |p: PathBuf| {
        image::open(p)
            .map(|i| i.into_rgba8())
            .map_err(|e| e.to_string())
    };
    let a = read(base)?;
    let b = read(dir.join(format!("{tick}-actual.png")))?;
    let (w, h) = (a.width().max(b.width()), a.height().max(b.height()));
    if u64::from(w) * u64::from(h) > 64 * 1024 * 1024 {
        return Err("Image comparison exceeds pixel budget".into());
    }
    let mut first = None;
    let diff = image::RgbaImage::from_fn(w, h, |x, y| {
        let delta = match (a.get_pixel_checked(x, y), b.get_pixel_checked(x, y)) {
            (Some(a), Some(b)) => {
                a.0.iter()
                    .zip(b.0)
                    .map(|(v, u)| v.abs_diff(u))
                    .max()
                    .unwrap()
            }
            (None, None) => 0,
            _ => 255,
        };
        if delta > tolerance {
            first.get_or_insert((x, y, delta));
        }
        image::Rgba([delta, delta, delta, 255])
    });
    diff.save(dir.join(format!("{tick}-diff.png")))
        .map_err(|e| e.to_string())?;
    if a.dimensions() != b.dimensions() {
        return Err(format!(
            "tick {tick}: expected {:?}, got {:?}",
            a.dimensions(),
            b.dimensions()
        ));
    }
    if let Some((x, y, d)) = first {
        return Err(format!(
            "tick {tick}: first pixel ({x},{y}) delta {d} exceeds {tolerance}"
        ));
    }
    Ok(())
}
pub fn run(args: Args) -> Result<()> {
    args.exact(2)?;
    let game = load_game(&args.path(0, "project or package")?)?;
    game.validate()?;
    let path = args.path(1, "scenario.json")?;
    let root = path.parent().unwrap_or(Path::new("."));
    let scenario: Scenario =
        serde_json::from_slice(&mir_project::read_limited(&path, 1024 * 1024)?)
            .map_err(|e| e.to_string())?;
    let bytes = mir_project::read_limited(&root.join(&scenario.inputs), 8 * 1024 * 1024)?;
    let mut unknown = None;
    let frames = exposure_trace::read_bound_frames(
        &bytes[..],
        &game.project.settings.bindings,
        |_| Ok(()),
        |name, _| unknown = Some(name.to_owned()),
    )?;
    if let Some(name) = unknown {
        return Err(format!("Undeclared action {name}"));
    }
    let mut runtime = Runtime::new(&game.project)?;
    exposure_trace::check_diagnostics(&runtime, 0, "scenario")?;
    let mut completed = 0;
    let mut captures = Vec::new();
    for check in &scenario.checks {
        let tick = check.tick;
        if tick <= completed || tick > exposure_trace::MAX_TICKS {
            return Err("Expected increasing positive ticks within 36000".into());
        }
        if check.entities.is_none()
            && check.variables.is_empty()
            && check.event.is_none()
            && check.baseline.is_none()
        {
            return Err(format!("No assertion at tick {tick}"));
        }
        while completed < tick {
            runtime.step_frame(
                FrameClip::EXPOSURE_TICK_SECONDS,
                &frames[completed % frames.len()],
            );
            completed += 1;
            exposure_trace::check_diagnostics(&runtime, completed, "scenario")?;
        }
        if let Some(expected) = check.entities {
            let actual = runtime.snapshot().entities.len();
            if actual != expected {
                return Err(format!(
                    "headless tick {tick}: expected {expected} entities, got {actual}"
                ));
            }
        }
        for (&id, &expected) in &check.variables {
            let actual = runtime.game_variable(id);
            if actual != Some(expected) {
                return Err(format!(
                    "headless tick {tick}: variable {id} expected {expected}, got {actual:?}"
                ));
            }
        }
        if let Some(name) = &check.event {
            let events = runtime.events.current();
            if !events.iter().any(|e| {
                let value = serde_json::json!(e);
                value.get(name).is_some()
                    || value == name.as_str()
                    || runtime
                        .events
                        .user_event_json(e)
                        .is_some_and(|(n, _)| n == name)
            }) {
                return Err(format!(
                    "headless tick {tick}: expected event {name}, got {}",
                    serde_json::json!(events)
                ));
            }
        }
        if let Some(base) = &check.baseline {
            captures.push((tick, root.join(base)));
        }
    }
    if completed == 0 {
        return Err("No checks".into());
    }
    println!("headless: passed {completed} ticks");
    if captures.is_empty() {
        return Ok(());
    }
    let os = std::env::consts::OS;
    let player = find_player(args.value("--player").map(PathBuf::from))
        .map_err(|e| format!("native {os} unverified: {e}"))?;
    let dir = args
        .value("--output")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("mir-test-results"));
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let out = dir.join(Uuid::new_v4().to_string());
    fs::create_dir(&out).map_err(|e| e.to_string())?;
    println!("native {os} artifacts: {}", out.display());
    let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
    let pkg = tmp.path().join("game.json");
    let inputs = tmp.path().join("inputs.json");
    fs::write(&pkg, game.to_json()?)
        .and_then(|_| fs::write(&inputs, &bytes))
        .map_err(|e| e.to_string())?;
    let mut cmd = Command::new(player);
    cmd.env_remove("MIR_EDITOR_DEBUG_PIPE")
        .arg(pkg)
        .arg("--profile-inputs")
        .arg(inputs)
        .arg("--replay-ticks")
        .arg(completed.to_string());
    for (tick, _) in &captures {
        cmd.arg("--capture-tick")
            .arg(tick.to_string())
            .arg(out.join(format!("{tick}-actual.png")));
    }
    let res = cmd
        .output()
        .map_err(|e| format!("native {os} unverified: {e}"))?;
    let stdout = String::from_utf8_lossy(&res.stdout);
    let renderer = stdout.lines().find(|s| s.starts_with("Renderer:"));
    if !res.status.success() || renderer.is_none() {
        return Err(format!(
            "native {os} unverified ({}): {}",
            res.status,
            String::from_utf8_lossy(&res.stderr)
        ));
    }
    let renderer = renderer.unwrap();
    let backend = renderer
        .rsplit_once('(')
        .and_then(|(_, v)| v.split_once(')'))
        .map(|(b, _)| b)
        .unwrap_or("unknown");
    let tol = scenario
        .tolerance
        .get(&format!("{os}/{backend}"))
        .or_else(|| scenario.tolerance.get(os))
        .copied()
        .unwrap_or(0);
    println!("native {os} {renderer} tolerance={tol}");
    fs::write(
        out.join("environment.txt"),
        format!("{os} {renderer} tolerance={tol}"),
    )
    .map_err(|e| e.to_string())?;
    let mut result = Ok(());
    for (tick, base) in captures {
        let check = compare(&out, tick, &base, tol);
        if result.is_ok() {
            result = check;
        }
    }
    result?;
    println!("native {os}: passed");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn inclusive_tolerance_and_evidence() {
        let d = tempfile::tempdir().unwrap();
        let base = d.path().join("expected.png");
        image::RgbaImage::from_pixel(2, 1, image::Rgba([1, 2, 3, 4]))
            .save(&base)
            .unwrap();
        image::RgbaImage::from_pixel(2, 1, image::Rgba([1, 2, 3, 7]))
            .save(d.path().join("5-actual.png"))
            .unwrap();
        compare(d.path(), 5, &base, 3).unwrap();
        assert!(
            compare(d.path(), 5, &base, 2)
                .unwrap_err()
                .contains("(0,0)")
        );
        for name in ["actual", "diff", "baseline"] {
            assert!(d.path().join(format!("5-{name}.png")).exists());
        }
    }
}
