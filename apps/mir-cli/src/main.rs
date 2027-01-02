//! `mir`: create, check, build, run, export and replay MIR projects without the editor,
//! and serve a project's tools to MCP clients.
mod build_report;
mod dev;
mod inspect;
mod scenario;
mod replay_diff;

use mir_engine::{
    Project,
    authoring::FrameClip,
    input::InputFrame,
    package::GamePackage,
    runtime::{Runtime, checkpoint::state_hash, exposure_trace},
};
use mir_project::{compiler, platform::Platform, project::ProjectSession, rust_scripts};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::ExitCode,
};

const USAGE: &str = "\
MIR command-line tools

Usage:
  mir new <dir> [--name <name>] [--template <starter-2d|empty|...>]
  mir check <project> [--json]
  mir ide <project>
  mir build <project> [-o <game.json>] [--canonical-layout] [--report [--json]]
  mir verify-regions <game.json|game.mir|game.exe>
  mir test <project|game.json> <scenario.json> [--player <mir-player>] [--output <dir>]
  mir inspect <session-dir> [--entity <uuid>] [--watch] [--revision <generation>] [--action pause|step|resume|break --event <name>]
  mir dev <project> --web [--runtime <dir>] [--mcp [--allow <permissions>]]
  mir dev <project> [--trace <new-file.json>] [--inspect [--control] [--save-project]] [--player <mir-player>] [--mcp [--allow <permissions>]]
  mir run <project|game.json> [--inputs <replay.json>] [--frames <n>] [--player <mir-player>]
  mir run <project|game.json> --headless [--ticks <n>] [--inputs <replay.json>] [--input-end <stop|neutral|loop>]
  mir export <project> --target <web|windows|linux|macos> -o <path> [--runtime <dir>] [--template <player|sdk-dir>]
  mir replay <project|game.json> <replay.json> [--ticks <n>] [--expect <state-hash>] [--input-end <stop|neutral|loop>]
  mir replay diff <before> <after> <replay.json> [--ticks <n>] [--input-end <stop|neutral|loop>] [--entity <name|uuid>] [--variable <name|uuid>] [--json]
  mir migrate-checkpoint <legacy-game.json> <canonical-game.json> <checkpoint-copy> -o <new-copy>
  mir physics <project> [v1|v2] [--gravity <x,y>]
  mir physics <project> --show-gravity
  mir mcp <project> [--allow <scripts,build,run,export|all>]
  mir --version

<project> is a folder containing mir.project.toml, or that file itself.

mir physics prints the project's physics model, or switches it and saves the project.
Use --show-gravity to read its world acceleration. Set it with --gravity 0,-9.8
(the default). Custom gravity requires v2 and each axis must be in -1000..1000.
Switching to v2 turns off every scene's rapier_props and rapier_player_push; bodies then
move differently, so replays and checkpoints recorded with the other model no longer match.

For fixed-tick replay and headless run, --input-end selects what happens after
recorded input ends: stop, continue with neutral inputs, or loop (the CLI default).
MCP run uses input_end with the same choices but defaults to neutral.

mir mcp serves the project's tools to an MCP client on stdin and stdout. Writing script
source, compiling scripts, running the game and exporting stay off unless --allow names
them; without it the server asks the user through the client, or refuses.";

type Result<T> = std::result::Result<T, String>;

fn main() -> ExitCode {
    match run(std::env::args_os().skip(1).collect()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("mir: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Parsed flags and positional arguments of one subcommand.
struct Args {
    positional: Vec<OsString>,
    flags: Vec<(String, Option<OsString>)>,
}

impl Args {
    fn parse(raw: Vec<OsString>, valued: &[&str], switches: &[&str]) -> Result<Self> {
        let mut positional = Vec::new();
        let mut flags = Vec::new();
        let mut iter = raw.into_iter();
        while let Some(arg) = iter.next() {
            let text = arg.to_string_lossy().into_owned();
            if valued.contains(&text.as_str()) {
                // An empty --allow grants nothing, as leaving it out does.
                let value = iter
                    .next()
                    .filter(|value| !value.is_empty() || text == "--allow")
                    .ok_or_else(|| format!("{text} needs a value"))?;
                flags.push((text, Some(value)));
            } else if switches.contains(&text.as_str()) {
                flags.push((text, None));
            } else if text.starts_with('-') && text.len() > 1 {
                return Err(format!("Unknown option {text}\n\n{USAGE}"));
            } else if arg.is_empty() {
                return Err(format!("Empty path argument\n\n{USAGE}"));
            } else {
                positional.push(arg);
            }
        }
        Ok(Self { positional, flags })
    }
    fn value(&self, name: &str) -> Option<&OsString> {
        self.flags
            .iter()
            .rev()
            .find(|(flag, _)| flag == name)
            .and_then(|(_, value)| value.as_ref())
    }
    fn has(&self, name: &str) -> bool {
        self.flags.iter().any(|(flag, _)| flag == name)
    }
    fn path(&self, index: usize, what: &str) -> Result<PathBuf> {
        self.positional
            .get(index)
            .map(PathBuf::from)
            .ok_or_else(|| format!("Missing {what}\n\n{USAGE}"))
    }
    fn exact(&self, count: usize) -> Result<()> {
        if self.positional.len() > count {
            return Err(format!(
                "Unexpected argument {}\n\n{USAGE}",
                self.positional[count].to_string_lossy()
            ));
        }
        Ok(())
    }
    fn ticks(&self) -> Result<Option<usize>> {
        self.value("--ticks")
            .map(|value| exposure_trace::parse_tick_count(&value.to_string_lossy()))
            .transpose()
    }
}

fn run(raw: Vec<OsString>) -> Result<()> {
    let Some((command, rest)) = raw.split_first() else {
        println!("{USAGE}");
        return Ok(());
    };
    let rest = rest.to_vec();
    match command.to_string_lossy().as_ref() {
        "-h" | "--help" | "help" => {
            println!("{USAGE}");
            Ok(())
        }
        "-V" | "--version" => {
            println!("mir {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "new" => new(Args::parse(rest, &["--name", "--template"], &[])?),
        "check" => check(Args::parse(rest, &[], &["--json"])?),
        "ide" => ide::generate(Args::parse(rest, &[], &[])?),
        "test" => scenario::run(Args::parse(rest, &["--player", "--output"], &[])?).map_err(|e| {
            let argv = std::env::args_os()
                .map(|v| format!("'{}'", v.to_string_lossy().replace('\'', "'\\''")))
                .collect::<Vec<_>>();
            format!("{e}\nReproduce: {}", argv.join(" "))
        }),
        "inspect" => inspect::run(Args::parse(
            rest,
            &["--entity", "--action", "--event", "--revision"],
            &["--watch"],
        )?),
        "dev" => dev::run(Args::parse(
            rest,
            &["--player", "--allow", "--trace", "--runtime"],
            &["--web", "--mcp", "--inspect", "--control", "--save-project"],
        )?),
        dev::SESSION_FOLDER_COMMAND if rest.is_empty() => dev::maintain_session_folder(),
        "verify-regions" => {
            let args = Args::parse(rest, &[], &[])?;
            args.exact(1)?;
            let file = args.path(0, "deployed game")?.canonicalize().map_err(|e| e.to_string())?;
            let bytes = mir_project::read_limited(&file, 321 * 1024 * 1024)?;
            mir_project::export::verify_regions(file.parent().ok_or("Missing game directory")?, &bytes)?;
            println!("Verified regional deployment for {}", file.display());
            Ok(())
        }
        "build" => build(Args::parse(rest, &["-o", "--output"], &["--canonical-layout", "--report", "--json"])?),
        "run" => play(Args::parse(
            rest,
            &["--ticks", "--frames", "--inputs", "--player", "--input-end"],
            &["--headless"],
        )?),
        "export" => export(Args::parse(
            rest,
            &["--target", "-o", "--output", "--runtime", "--template"],
            &[],
        )?),
        "replay" if rest.first().is_some_and(|arg| arg == "diff") => replay_diff::run(
            Args::parse(rest.into_iter().skip(1).collect(), &["--ticks", "--input-end", "--entity", "--variable"], &["--json"])?
        ),
        "replay" => replay(Args::parse(rest, &["--ticks", "--expect", "--input-end"], &[])?),
        "migrate-checkpoint" => migrate_checkpoint(Args::parse(rest, &["-o", "--output"], &[])?),
        "mcp" => mcp(Args::parse(rest, &["--allow"], &[])?),
        "physics" => physics(Args::parse(rest, &["--gravity"], &["--show-gravity"])?),
        other => Err(format!("Unknown command {other}\n\n{USAGE}")),
    }
}

fn new(args: Args) -> Result<()> {
    args.exact(1)?;
    let dir = args.path(0, "project folder")?;
    let name = match args.value("--name") {
        Some(name) => name.to_string_lossy().into_owned(),
        None => dir
            .canonicalize()
            .unwrap_or_else(|_| dir.clone())
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| "MIR Game".into()),
    };
    let template = args
        .value("--template")
        .map_or_else(|| "starter-2d".into(), |t| t.to_string_lossy().into_owned());
    let project = Project::create_for_authoring(name, &template).map_err(|error| {
        // A name taken from the folder fails where a default name passes: point at --name.
        if args.value("--name").is_none() && Project::new("MIR Game".into(), &template).is_ok() {
            format!("{error}; the name comes from the folder, pass --name <name>")
        } else {
            error
        }
    })?;
    // An existing folder is accepted only when empty; the session creates it again. A
    // symlink resolves to its target first, so the check, the removal and the creation all
    // use the same folder.
    let emptied = dir.is_dir();
    let dir = if emptied {
        let dir = dir.canonicalize().map_err(|e| e.to_string())?;
        if std::fs::read_dir(&dir)
            .map_err(|e| e.to_string())?
            .next()
            .is_some()
        {
            return Err(format!(
                "{} is not empty; choose a new folder",
                dir.display()
            ));
        }
        if std::env::current_dir().is_ok_and(|cwd| cwd.canonicalize().ok() == Some(dir.clone())) {
            return Err("Run mir new from outside the target folder".into());
        }
        std::fs::remove_dir(&dir).map_err(|e| e.to_string())?;
        dir
    } else {
        dir
    };
    let session = ProjectSession::create(&dir, project).inspect_err(|_| {
        if emptied {
            // Put the empty folder back so a failed create never loses it.
            let _ = std::fs::create_dir(&dir);
        }
    })?;
    println!(
        "Created {} ({template}) at {}",
        session.editor.project.name,
        session.root.display()
    );
    Ok(())
}

/// Accept either a project folder or its `mir.project.toml`.
fn project_root(path: &Path) -> PathBuf {
    if path
        .file_name()
        .is_some_and(|name| name == "mir.project.toml")
        && path.is_file()
    {
        return path.parent().map_or_else(
            || PathBuf::from("."),
            |p| {
                if p.as_os_str().is_empty() {
                    PathBuf::from(".")
                } else {
                    p.to_owned()
                }
            },
        );
    }
    path.to_owned()
}

/// Open a project the way the editor does: take the project lock, finish interrupted
/// saves and file moves, and read the recovery draft if one exists. Fails while
/// another MIR process has the project open.
fn open(path: &Path) -> Result<ProjectSession> {
    let path = &project_root(path);
    if !path.join("mir.project.toml").is_file() {
        return Err(format!(
            "{} is not a MIR project (mir.project.toml is missing)",
            path.display()
        ));
    }
    ProjectSession::open(path)
}

/// Use one transaction so a refused downgrade cannot leave gravity reset on disk.
fn physics(args: Args) -> Result<()> {
    use mir_editor_core::Edit;
    use mir_engine::PhysicsVersion;
    args.exact(2)?;
    let mut session = open(&args.path(0, "project folder")?)?;
    let settings = &session.editor.project.settings;
    let current = settings.physics.version;
    let requested = args.positional.get(1);
    let gravity = args.value("--gravity");
    if args.has("--show-gravity") {
        if requested.is_some() || gravity.is_some() {
            return Err("--show-gravity cannot be combined with changes".into());
        }
        let [x, y] = settings.physics.gravity;
        println!("{x},{y}");
        return Ok(());
    }
    if requested.is_none() && gravity.is_none() {
        println!("{}", current.name());
        return Ok(());
    }
    let version = if let Some(requested) = requested {
        let requested = requested.to_string_lossy();
        PhysicsVersion::parse(&requested)
            .ok_or_else(|| format!("Unknown physics version {requested}; use v1 or v2"))?
    } else {
        current
    };
    let mut operations = Vec::new();
    if version != current && version == PhysicsVersion::V2 {
        operations.push(Edit::SetPhysicsVersion { version });
    }
    if let Some(value) = gravity {
        let usage = "--gravity needs two numbers, for example 0,-9.8";
        let value = value.to_string_lossy();
        let (x, y) = value.split_once(',').ok_or(usage)?;
        let axis = |n: &str| {
            n.trim()
                .parse::<f32>()
                .ok()
                .filter(|v| v.is_finite())
                .ok_or(usage)
        };
        let gravity = [axis(x)?, axis(y)?];
        if gravity != settings.physics.gravity {
            let mut settings = settings.clone();
            // Gravity changes follow an upgrade and precede a downgrade.
            if version == PhysicsVersion::V2 {
                settings.physics.version = version;
            }
            settings.physics.gravity = gravity;
            operations.push(Edit::UpdateSettings { settings });
        }
    }
    if version != current && version == PhysicsVersion::V1 {
        operations.push(Edit::SetPhysicsVersion { version });
    }
    if operations.is_empty() {
        println!("{}: physics is already {}", session.editor.project.name, version.name());
        return Ok(());
    }
    session.apply_transaction(&mir_editor_core::Transaction {
        request_id: uuid::Uuid::new_v4(),
        project_id: session.editor.project.id,
        base_revision: session.editor.revision,
        label: format!("Physics {}", version.name()),
        operations,
    })?;
    session.save()?;
    if version != current {
        println!(
            "{}: physics {} -> {}; replays recorded with {} no longer match",
            session.editor.project.name,
            current.name(),
            version.name(),
            current.name()
        );
    }
    if gravity.is_some() {
        let [x, y] = session.editor.project.settings.physics.gravity;
        println!("gravity {x},{y}");
    }
    Ok(())
}

fn check(args: Args) -> Result<()> {
    args.exact(1)?;
    if args.has("--json") {
        return ide::check(args);
    }
    let session = open(&args.path(0, "project folder")?)?;
    let mut project = session.editor.project.clone();
    drop(session);
    let mut diagnostics = Vec::new();
    if let Err(diagnostic) = rust_scripts::prepare(&mut project) {
        diagnostics.push(diagnostic);
    }
    diagnostics.extend(mir_engine::runtime::validate_scripts(&project));
    if let Err(error) = project.validate() {
        diagnostics.push(mir_engine::runtime::Diagnostic {
            severity: mir_engine::runtime::DiagnosticSeverity::Error,
            entity: None,
            file: "mir.project.toml".into(),
            message: error,
        });
    }
    if diagnostics.is_empty() {
        println!("{}: no problems", project.name);
        return Ok(());
    }
    for diagnostic in &diagnostics {
        match diagnostic.entity {
            Some(entity) => eprintln!("{} [{entity}]: {}", diagnostic.file, diagnostic.message),
            None => eprintln!("{}: {}", diagnostic.file, diagnostic.message),
        }
    }
    Err(format!("{} problem(s) found", diagnostics.len()))
}

mod ide;

fn build(args: Args) -> Result<()> {
    let result = build_inner(&args);
    if args.has("--report") && args.has("--json") {
        if let Err(error) = &result {
            println!("{}", serde_json::json!({"ok": false, "error": error}));
        }
    }
    result
}

fn build_inner(args: &Args) -> Result<()> {
    args.exact(1)?;
    if args.has("--json") && !args.has("--report") {
        return Err("--json requires --report".into());
    }
    let root = project_root(&args.path(0, "project folder")?);
    open(&root)?;
    let output = args
        .value("-o")
        .or(args.value("--output"))
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join(".mir/export/game.json"));
    let parent = output.parent().unwrap_or(Path::new(""));
    let layout = if args.has("--canonical-layout") {
        if args.value("-o").or(args.value("--output")).is_none() {
            return Err("--canonical-layout requires an explicit output path; keep the legacy package for save recovery".into());
        }
        mir_engine::package::RuntimeLayout::CanonicalV1
    } else {
        mir_engine::package::RuntimeLayout::Legacy
    };
    let report = in_folder(parent, |_| compiler::compile_saved_project_with_runtime_layout(
        &root, &output, layout, &compiler::Cancellation::default(),
    )).map_err(|error| format!("{}: {error}", output.display()))?;
    let report = serde_json::to_value(&report).map_err(|e| e.to_string())?;
    if args.has("--report") {
        return build_report::print(&report, args.has("--json"));
    }
    let count = |key: &str| report[key].as_object().map_or(0, |map| map.len());
    println!(
        "Built {} ({} scene(s), {} texture(s), {} script module(s))",
        output.display(),
        count("scene_builds"),
        count("textures"),
        count("guests")
    );
    Ok(())
}

/// Operates on detached copies only, never scans or opens the player's save directories.
fn migrate_checkpoint(args: Args) -> Result<()> {
    use mir_engine::{package::{MAX_PACKAGE_BYTES, RuntimeLayout}, runtime::checkpoint};
    use std::io::Write;

    args.exact(3)?;
    let read_package = |path: &Path| {
        GamePackage::from_json(&mir_project::read_limited(path, MAX_PACKAGE_BYTES as u64)?)
    };
    let old = read_package(&args.path(0, "legacy game JSON")?)?;
    let new = read_package(&args.path(1, "canonical game JSON")?)?;
    let input = args.path(2, "detached checkpoint copy")?;
    let output = args.value("-o").or(args.value("--output")).map(PathBuf::from)
        .ok_or("Specify a new detached checkpoint output with -o")?;
    // Slot directories have a persistent lock file. Do not read from or publish directly
    // into one: this command only handles detached copies, not live slot ownership.
    for path in [&input, &output] {
        let parent = path.parent().filter(|path| !path.as_os_str().is_empty()).unwrap_or(Path::new("."));
        match std::fs::symlink_metadata(parent.join("checkpoint.lock")) {
            Ok(_) => return Err("Use a detached checkpoint copy outside the player's save directory".into()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    // Compare the full package, including sound/font bytes and texture representation,
    // not merely the project-level save identity.
    let mut projected = old.clone();
    projected.project = RuntimeLayout::CanonicalV1.project(&old.project)?;
    if projected.to_json()? != new.to_json()? {
        return Err("Packages differ by more than canonical layout (including assets)".into());
    }
    let bytes = mir_project::read_limited(&input, checkpoint::MAX_CHECKPOINT_BYTES as u64)?;
    let migrated = checkpoint::migrate_layout_checkpoint(&old.project, &new.project, &bytes)?;
    // Publish a verified, flushed sibling temporary file without replacing any destination,
    // including when another process creates it after validation.
    let parent = output.parent().filter(|path| !path.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let mut temporary = tempfile::NamedTempFile::new_in(parent).map_err(|error| error.to_string())?;
    temporary.write_all(&migrated).map_err(|error| error.to_string())?;
    temporary.as_file().sync_all().map_err(|error| error.to_string())?;
    let written = mir_project::read_limited(temporary.path(), checkpoint::MAX_CHECKPOINT_BYTES as u64)?;
    if written != migrated {
        return Err("Migrated checkpoint copy did not verify after writing".into());
    }
    checkpoint::restore(&new.project, &checkpoint::game_id(&new.project)?, &written)?;
    temporary.persist_noclobber(&output).map_err(|error| error.to_string())?;
    println!("Verified migrated checkpoint copy: {}", output.display());
    Ok(())
}

/// Load a game either from a project folder (compiled in memory) or from a game package file.
fn load_game(path: &Path) -> Result<GamePackage> {
    let path = &project_root(path);
    if path.is_dir() {
        let session = open(path)?;
        let (game, _) =
            compiler::PackagePlan::new(&session.editor.project, compiler::Entry::Export)?
                .build(&session.root)?;
        return Ok(game);
    }
    let mut file =
        std::fs::File::open(path).map_err(|e| format!("Cannot open {}: {e}", path.display()))?;
    if let Some(game) = mir_engine::package::read_native_game(&mut file)? {
        return Ok(game);
    }
    let bytes = mir_project::read_limited(path, mir_engine::package::MAX_PACKAGE_BYTES as u64)?;
    GamePackage::from_json(&bytes).map_err(|e| format!("Cannot load {}: {e}", path.display()))
}

fn open_recording(path: &Path) -> Result<std::fs::File> {
    std::fs::File::open(path).map_err(|e| format!("Cannot open {}: {e}", path.display()))
}

/// Resolve names once per segment, even when playback cycles through the trace.
fn simulate(
    game: &GamePackage,
    recording: Option<&Path>,
    ticks: Option<usize>,
    explicit_policy: Option<exposure_trace::InputEndPolicy>,
) -> Result<(usize, String)> {
    game.validate()?;
    let mut runtime = Runtime::new(&game.project)?;
    let frames = if let Some(path) = recording {
        exposure_trace::read_bound_frames_with_empty(
            open_recording(path)?,
            &game.project.settings.bindings,
            explicit_policy.is_some(),
            |_| Ok(()),
            |name, segment| {
                eprintln!(
                    "mir: warning: input segment {segment} ignored undeclared action {name:?}. Check settings.bindings or use move_x, move_y, jump and dash for built-in controls."
                );
            },
        )?
    } else {
        Vec::new()
    };
    let ticks = ticks.unwrap_or(frames.len());
    let neutral = InputFrame::default();
    let policy = explicit_policy.unwrap_or(exposure_trace::InputEndPolicy::Loop);
    exposure_trace::check_diagnostics(&runtime, 0, "mir")?;
    let mut completed = 0;
    for (tick, input) in policy.frames(frames.iter(), ticks, &neutral).enumerate() {
        runtime.step_frame(FrameClip::EXPOSURE_TICK_SECONDS, input);
        completed = tick + 1;
        for notice in runtime.tick_diagnostics().iter().filter(|diagnostic| !diagnostic.is_error()) {
            eprintln!("mir notice at tick {}: {notice}", tick + 1);
        }
        exposure_trace::check_diagnostics(&runtime, tick + 1, "mir")?;
    }
    Ok((completed, state_hash(&runtime)?))
}

fn input_end(args: &Args) -> Result<Option<exposure_trace::InputEndPolicy>> {
    args.value("--input-end")
        .map(|value| value.to_string_lossy().parse())
        .transpose()
}

fn play(args: Args) -> Result<()> {
    args.exact(1)?;
    let target = project_root(&args.path(0, "project folder or game package")?);
    let recording = args.value("--inputs").map(Path::new);
    if args.has("--headless") {
        if args.has("--frames") {
            return Err("--frames counts presented frames; use --ticks with --headless".into());
        }
        let ticks = args.ticks()?.unwrap_or(600);
        let policy = input_end(&args)?;
        let game = load_game(&target)?;
        let (ticks, hash) = simulate(&game, recording, Some(ticks), policy)?;
        if let Some(policy) = policy {
            eprintln!("Input end policy: {policy}");
        }
        println!("Ran {} for {ticks} ticks: state {hash}", game.project.name);
        return Ok(());
    }
    if args.has("--input-end") {
        return Err("--input-end applies to deterministic replay or run --headless".into());
    }
    if args.has("--ticks") {
        return Err(
            "--ticks applies to --headless; the window stops after --frames presented frames"
                .into(),
        );
    }
    // The native player validates names against its loaded package and prints
    // warnings. Only check the recording format and duration here.
    let replay_length = recording
        .map(|path| exposure_trace::input_count(open_recording(path)?))
        .transpose()?;
    // mir-player accepts at most 10000 frames. Without --frames, a trace plays for its own
    // length in fixed ticks and the tick count alone ends the run: presented frames per tick
    // depend on the display refresh rate.
    let (frames, replay_ticks) = match args.value("--frames") {
        Some(value) => (
            Some(
                value
                    .to_string_lossy()
                    .parse::<usize>()
                    .ok()
                    .filter(|frames| (1..=10_000).contains(frames))
                    .ok_or("--frames must be between 1 and 10000")?,
            ),
            None,
        ),
        None => (None, replay_length),
    };
    let player = find_player(args.value("--player").map(PathBuf::from))?;
    // Running an unverified preview must never overwrite the last good export.
    let preview;
    let package = if target.is_dir() {
        preview = tempfile::tempdir().map_err(|e| e.to_string())?;
        let output = preview.path().join("game.json");
        let game = load_game(&target)?;
        std::fs::write(&output, game.to_json()?).map_err(|e| e.to_string())?;
        output
    } else {
        target
    };
    // A fresh save directory keeps the player from resuming a previous play-through.
    let saves = tempfile::tempdir().map_err(|e| e.to_string())?;
    let mut command = std::process::Command::new(&player);
    command
        .arg(&package)
        .arg("--checkpoint-dir")
        .arg(saves.path());
    if let Some(trace) = args.value("--inputs") {
        command.arg("--profile-inputs").arg(trace);
    }
    if let Some(frames) = frames {
        command.arg("--frames").arg(frames.to_string());
    }
    if let Some(ticks) = replay_ticks {
        command.arg("--replay-ticks").arg(ticks.to_string());
    }
    let status = command
        .status()
        .map_err(|e| format!("Cannot start {}: {e}", player.display()))?;
    if !status.success() {
        return Err(format!("{} exited with {status}", player.display()));
    }
    Ok(())
}

/// The native player comes from `--player`, `MIR_PLAYER`, next to this executable, or `PATH`.
fn find_player(explicit: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(path) = explicit.or_else(|| std::env::var_os("MIR_PLAYER").map(PathBuf::from)) {
        return Ok(path);
    }
    let name = format!("mir-player{}", std::env::consts::EXE_SUFFIX);
    let beside = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(&name)));
    if let Some(path) = beside.filter(|path| path.is_file()) {
        return Ok(path);
    }
    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
        .map(|dir| dir.join(&name))
        .find(|path| path.is_file())
        .ok_or_else(|| {
            "mir-player was not found. Build it with cargo build -p mir-player, then pass --player or set MIR_PLAYER.".into()
        })
}

fn web_runtime(args: &Args) -> Result<PathBuf> {
    args.value("--runtime")
        .map(PathBuf::from)
        .or_else(|| {
            let path = std::env::current_exe().ok()?.parent()?.parent()?.join("web");
            path.join("mir_web_runtime.js").is_file().then_some(path)
        })
        .ok_or_else(|| "Web preview/export needs --runtime <dir> containing mir_web_runtime.js and mir_web_runtime_bg.wasm (scripts/build-web.sh)".into())
}

fn export(args: Args) -> Result<()> {
    args.exact(1)?;
    let root = args.path(0, "project folder")?;
    let target = args
        .value("--target")
        .ok_or("export needs --target web|windows|linux|macos")?
        .to_string_lossy()
        .into_owned();
    let output = args
        .value("-o")
        .or(args.value("--output"))
        .map(PathBuf::from)
        .ok_or("export needs -o <path>")?;
    let session = open(&root)?;
    let project = &session.editor.project;
    let template = |platform: Platform| -> Result<mir_project::player_profiles::Selection> {
        let path = args
            .value("--template")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("MIR_PLAYER_TEMPLATE").map(PathBuf::from))
            .or_else(|| {
                let exe = std::env::current_exe().ok()?;
                let bin = exe.parent()?;
                let manifest = platform.profile_manifest_name();
                let sdk = [bin.to_owned(), bin.join("player-templates")]
                    .into_iter()
                    .chain(bin.parent().map(|parent| parent.join("player-templates")))
                    .find(|dir| std::fs::symlink_metadata(dir.join(&manifest)).is_ok());
                if sdk.is_some() {
                    return sdk;
                }
                if Some(platform) != Platform::host() {
                    return None;
                }
                let path = bin.join(format!(
                    "mir-player{}", std::env::consts::EXE_SUFFIX
                ));
                path.is_file().then_some(path)
            })
            .ok_or_else(|| {
                format!(
                    "{platform} export needs --template <sdk-dir|{}>",
                    platform.template_name()
                )
            })?;
        mir_project::player_profiles::select(project, &session.root, platform, &path)
    };
    match target.as_str() {
        "web" => {
            let runtime = web_runtime(&args)?;
            let path = mir_project::export::web(project, &session.root, &runtime, &output)?;
            println!("Exported web game to {}", path.display());
        }
        "windows" => {
            let selected = template(Platform::Windows)?;
            let result = in_folder(&output, |output| {
                mir_project::export::windows_to(project, &session.root, Some(&selected.bytes), Some(output))
            })?;
            println!(
                "Exported {}",
                result["executable"].as_str().unwrap_or_default()
            );
            print_player_selection(&selected);
        }
        "linux" | "macos" => {
            let platform = if target == "linux" {
                Platform::Linux
            } else {
                Platform::Mac
            };
            let selected = template(platform)?;
            let path = in_folder(&output, |output| {
                let output = output.canonicalize().map_err(|e| e.to_string())?;
                mir_project::platform::publish(
                    project,
                    &session.root,
                    platform,
                    &output,
                    &selected.bytes,
                    false,
                )
            })?;
            println!("Exported {}", path.display());
            print_player_selection(&selected);
        }
        other => return Err(format!("Unknown export target {other}")),
    }
    Ok(())
}

fn print_player_selection(player: &mir_project::player_profiles::Selection) {
    if player.id != "manual" {
        println!(
            "Player {} ({} bytes): {}",
            player.id, player.bytes.len(), player.path.display()
        );
    }
    for rejected in &player.rejected {
        println!("Skipped player {}: {}", rejected.id, rejected.reason);
    }
}

/// Run `write` with `folder` in place, creating it and any missing parent folders. If
/// `write` fails, the folders this call created are removed again while they are empty.
fn in_folder<T>(folder: &Path, write: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
    // Folders are created one path component at a time and only those this call created
    // are recorded, so a `..` component never makes an existing folder look new.
    let mut created = Vec::new();
    let mut path = PathBuf::new();
    let mut made = Ok(());
    for component in folder.components() {
        path.push(component);
        if path.is_dir() {
            continue;
        }
        match std::fs::create_dir(&path) {
            Ok(()) => created.push(path.clone()),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && path.is_dir() => {}
            Err(error) => {
                made = Err(format!("{}: {error}", folder.display()));
                break;
            }
        }
    }
    let result = made.and_then(|()| write(folder));
    if result.is_err() {
        for created in created.iter().rev() {
            if std::fs::remove_dir(created).is_err() {
                break;
            }
        }
    }
    result
}

/// Replay an input recording from the game's start scene, as the standalone player does.
fn replay(args: Args) -> Result<()> {
    args.exact(2)?;
    // State hashes are hexadecimal, so compare them without regard to case.
    let expected = args
        .value("--expect")
        .map(|value| {
            let value = value.to_string_lossy();
            if value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                Ok(value.to_ascii_lowercase())
            } else {
                Err(format!(
                    "--expect needs a state hash of 64 hexadecimal digits, got {value}"
                ))
            }
        })
        .transpose()?;
    let policy = input_end(&args)?;
    let game = load_game(&args.path(0, "project folder or game package")?)?;
    let recording = args.path(1, "input recording")?;
    let (ticks, hash) = simulate(&game, Some(&recording), args.ticks()?, policy)?;
    if let Some(policy) = policy {
        eprintln!("Input end policy: {policy}");
    }
    // Preserve legacy stdout and clean stderr when no policy is requested.
    println!("{ticks} ticks: state {hash}");
    if let Some(expected) = expected {
        if expected != hash {
            return Err(format!(
                "State hash mismatch: expected {expected}, got {hash}"
            ));
        }
    }
    Ok(())
}

/// Serve the project's MCP tools on stdin and stdout until the client disconnects.
/// Nothing else may reach stdout while this runs.
fn mcp(args: Args) -> Result<()> {
    use mir_mcp_core::{Permission, headless, server, tools};
    args.exact(1)?;
    let backend = headless::Headless::new(&args.path(0, "project folder")?)?;
    let granted = match args.value("--allow") {
        Some(list) => Permission::parse_list(&list.to_string_lossy())?,
        None => Default::default(),
    };
    let config = server::Config {
        name: "mir",
        version: env!("CARGO_PKG_VERSION"),
        instructions: headless::instructions(),
        tools: tools::catalog(),
        required: tools::required_permissions,
        granted,
        ask_timeout: server::DEFAULT_ASK_TIMEOUT,
    };
    server::serve(backend, config, std::io::stdin(), std::io::stdout().lock())
        .map_err(|e| e.to_string())
}
