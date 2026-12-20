//! Compile the authored snapshot for Play and export. The player only loads Wasm.
use base64::{Engine as _, engine::general_purpose::STANDARD};
use mir_engine::{MAX_RUST_MODULE_BYTES, Project, runtime::Diagnostic};
use std::{collections::BTreeMap, ffi::OsString, fs, path::Path, process::Command};
use syn::visit::{self, Visit};

/// Source used both for the Wasm library and for rust-analyzer in an IDE draft.
pub const SDK_SOURCE: &str = include_str!("../../../crates/mir-script/src/lib.rs");

/// MIR builds a single, self-contained script. Source may not ask rustc to
/// read another file, run a macro, or choose linker inputs on the author's machine.
#[derive(Default)]
struct SourceCheck {
    error: Option<&'static str>,
}

impl<'ast> Visit<'ast> for SourceCheck {
    fn visit_attribute(&mut self, attr: &'ast syn::Attribute) {
        if attr.path().is_ident("doc")
            && let syn::Meta::NameValue(meta) = &attr.meta
            && matches!(&meta.value, syn::Expr::Lit(lit) if matches!(lit.lit, syn::Lit::Str(_)))
        {
            return;
        }
        if attr.path().is_ident("derive")
            && attr
                .parse_nested_meta(|meta| {
                    if [
                        "Copy",
                        "Clone",
                        "Default",
                        "Debug",
                        "PartialEq",
                        "Eq",
                        "PartialOrd",
                        "Ord",
                        "Hash",
                    ]
                    .iter()
                    .any(|allowed| meta.path.is_ident(allowed))
                    {
                        Ok(())
                    } else {
                        Err(meta.error("unsupported derive"))
                    }
                })
                .is_ok()
        {
            return;
        }
        self.error
            .get_or_insert("MIR scripts support documentation and built-in derive attributes.");
    }

    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if item.content.is_none() {
            self.error
                .get_or_insert("Define helper modules inline in the script.");
        } else {
            visit::visit_item_mod(self, item);
        }
    }

    fn visit_macro(&mut self, _: &'ast syn::Macro) {
        self.error.get_or_insert("Function-like macros are unavailable in MIR scripts. Use a function or a match expression.");
    }

    fn visit_item_extern_crate(&mut self, _: &'ast syn::ItemExternCrate) {
        self.error
            .get_or_insert("Use mir_script::prelude::* to access the game API.");
    }
}

/// How MIR calls a callback: once per tick, at a world boundary, or for one event.
#[derive(Clone, Copy)]
enum Kind {
    Tick,
    Lifecycle,
    Event,
}

fn wrappers(source: &str) -> Result<String, String> {
    let file = syn::parse_file(source).map_err(|err| format!("Invalid Rust syntax: {err}"))?;
    let mut check = SourceCheck::default();
    check.visit_file(&file);
    if let Some(error) = check.error {
        return Err(error.into());
    }
    let mut wrapper = String::from(
        "#![no_std]\n#[forbid(unsafe_code)]\nmod script;\n\
         #[panic_handler]\nfn panic(_: &core::panic::PanicInfo<'_>) -> ! { core::arch::wasm32::unreachable() }\n",
    );
    let mut count = 0;
    for (callback, export, kind) in [
        ("on_fixed_update", "mir_fixed_update", Kind::Tick),
        ("on_update", "mir_update", Kind::Tick),
        ("on_start", "mir_start", Kind::Lifecycle),
        ("on_stop", "mir_stop", Kind::Lifecycle),
        ("on_event", "mir_event", Kind::Event),
        ("on_collision", "mir_collision", Kind::Event),
        ("on_sensor", "mir_sensor", Kind::Event),
    ] {
        let Some(function) = file.items.iter().find_map(|item| match item {
            // A private helper may share a lifecycle name; only `pub fn` is a callback.
            syn::Item::Fn(f)
                if f.sig.ident == callback
                    && (matches!(kind, Kind::Tick)
                        || matches!(f.vis, syn::Visibility::Public(_))) =>
            {
                Some(f)
            }
            _ => None,
        }) else {
            continue;
        };
        let line = match kind {
            Kind::Tick => format!(
                "#[unsafe(no_mangle)]\npub extern \"C\" fn {export}(x: f32, y: f32, dt: f32, flags: i32) {{\n\
                 mir_script::__private::dispatch(x, y, dt, flags, script::{callback});\n}}\n"
            ),
            Kind::Lifecycle | Kind::Event => {
                let (arity, signature, call) = if matches!(kind, Kind::Event) {
                    (
                        2,
                        "(game: &mut Game, event: Event)",
                        "dispatch_event(x, y, dt, flags, index, ",
                    )
                } else {
                    (
                        1,
                        "(game: &mut Game)",
                        "dispatch_lifecycle(x, y, dt, flags, ",
                    )
                };
                if function.sig.inputs.len() != arity {
                    return Err(format!("{callback} takes {signature}."));
                }
                let index = if matches!(kind, Kind::Event) {
                    "index"
                } else {
                    "_index"
                };
                format!(
                    "#[unsafe(no_mangle)]\npub extern \"C\" fn {export}(x: f32, y: f32, dt: f32, flags: i32, {index}: i32) {{\n\
                     mir_script::__private::{call}script::{callback});\n}}\n"
                )
            }
        };
        wrapper.push_str(&line);
        count += 1;
    }
    if count == 0 {
        return Err(
            "Define pub fn on_fixed_update(game: &mut Game), pub fn on_update(game: &mut Game), or a lifecycle callback (on_start, on_stop, on_event, on_collision, on_sensor)."
                .into(),
        );
    }
    Ok(wrapper)
}

fn compiler() -> OsString {
    if let Some(configured) = std::env::var_os("MIR_SCRIPT_RUSTC") {
        return configured;
    }
    // The SDK installer owns a versioned, self-contained WASM compiler. It
    // never changes the user's default Rust toolchain or global PATH.
    let host = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Some("x86_64-pc-windows-gnu"),
        ("linux", "x86_64") => Some("x86_64-unknown-linux-gnu"),
        ("macos", "aarch64") => Some("aarch64-apple-darwin"),
        _ => None,
    };
    if let (Some(host), Ok(exe)) = (host, std::env::current_exe())
        && let Some(root) = exe.parent().and_then(Path::parent)
    {
        let bundled = root
            .join("rustup/toolchains")
            .join(format!("1.100.1-{host}"))
            .join("bin")
            .join(format!("rustc{}", std::env::consts::EXE_SUFFIX));
        if bundled.is_file() {
            return bundled.into_os_string();
        }
    }
    // GUI apps may start without the shell's rustup directory on PATH.
    if let Some(base) = directories::BaseDirs::new() {
        let rustup = base.home_dir().join(".cargo/bin").join(if cfg!(windows) {
            "rustc.exe"
        } else {
            "rustc"
        });
        if rustup.is_file() {
            return rustup.into_os_string();
        }
    }
    "rustc".into()
}

fn compile(dir: &Path, args: &[&str]) -> Result<(), String> {
    let output = Command::new(compiler())
        .current_dir(dir)
        .args(["--edition=2024", "--target", "wasm32-unknown-unknown", "-C", "opt-level=s", "-C", "panic=abort"])
        .args(args)
        .output()
        .map_err(|err| format!("Could not start rustc ({err}). Install Rust with the wasm32-unknown-unknown target or set MIR_SCRIPT_RUSTC."))?;
    if output.status.success() {
        return Ok(());
    }
    let details = String::from_utf8_lossy(&output.stderr[..output.stderr.len().min(8192)]);
    if details.contains("can't find crate for `core`")
        || details.contains("target may not be installed")
    {
        return Err("The Rust toolchain needs the WebAssembly target. Run `rustup target add wasm32-unknown-unknown`.".into());
    }
    Err(format!("rustc {}\n{}", output.status, details.trim()))
}

/// Build the project's Rust sources from the current document, including unsaved edits.
pub fn prepare(project: &mut Project) -> Result<(), Diagnostic> {
    project.rust_modules = compile_modules(&project.scripts)?
        .into_iter()
        .map(|(path, module)| (path, STANDARD.encode(module)))
        .collect();
    Ok(())
}

pub fn compile_modules(
    scripts: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, Vec<u8>>, Diagnostic> {
    let mut sources = scripts
        .iter()
        .filter(|(path, _)| path.ends_with(".rs"))
        .peekable();
    let Some(&(first, _)) = sources.peek() else {
        return Ok(BTreeMap::new());
    };
    let report = |path: &str, message: String| Diagnostic {
        severity: mir_engine::runtime::DiagnosticSeverity::Error,
        entity: None,
        file: path.into(),
        message,
    };
    let dir = tempfile::tempdir().map_err(|e| report(first, e.to_string()))?;
    let dir = dir.path();
    fs::write(dir.join("sdk.rs"), SDK_SOURCE).map_err(|e| report(first, e.to_string()))?;
    compile(
        dir,
        &[
            "--crate-name",
            "mir_script",
            "--crate-type",
            "rlib",
            "sdk.rs",
            "-o",
            "libmir_script.rlib",
        ],
    )
    .map_err(|e| report(first, e))?;
    let mut modules = BTreeMap::new();
    for (path, source) in sources {
        let build = || -> Result<Vec<u8>, String> {
            let wrapper = wrappers(source)?;
            fs::write(dir.join("script.rs"), source).map_err(|e| e.to_string())?;
            fs::write(dir.join("game.rs"), wrapper).map_err(|e| e.to_string())?;
            compile(
                dir,
                &[
                    "--crate-type",
                    "cdylib",
                    "--extern",
                    "mir_script=libmir_script.rlib",
                    "-C",
                    "strip=symbols",
                    "-C",
                    "link-arg=-zstack-size=65536",
                    // MIR restores the shadow stack pointer after a trap.
                    "-C",
                    "link-arg=--export=__stack_pointer",
                    "game.rs",
                    "-o",
                    "game.wasm",
                ],
            )?;
            crate::read_limited(&dir.join("game.wasm"), MAX_RUST_MODULE_BYTES as u64)
        };
        modules.insert(path.clone(), build().map_err(|e| report(path, e))?);
    }
    Ok(modules)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapper_exposes_only_authored_roles_and_excludes_external_build_inputs() {
        let entity = "/// Move once per tick.\npub fn on_fixed_update(game: &mut Game) {}";
        assert!(wrappers(entity).unwrap().contains("fn mir_fixed_update("));
        assert!(!wrappers(entity).unwrap().contains("fn mir_update("));
        assert!(wrappers("mod external;").is_err());
        assert!(wrappers("#[path = \"helper.rs\"] mod helper;").is_err());
        assert!(wrappers("const FILE: &str = include_str!(\"asset\");").is_err());
        assert!(wrappers("#[doc = include_str!(\"asset\")] fn on_update() {}").is_err());
        assert!(wrappers("#[derive(Default)] struct State { score: u32 } pub fn on_update(game: &mut Game) {}").is_ok());
    }

    #[test]
    fn lifecycle_callbacks_get_wrappers_and_their_signatures_are_checked() {
        let started = wrappers("pub fn on_start(game: &mut Game) {}").unwrap();
        assert!(started.contains("fn mir_start(x: f32, y: f32, dt: f32, flags: i32, _index: i32)"));
        assert!(started.contains("dispatch_lifecycle(x, y, dt, flags, script::on_start)"));
        assert!(!started.contains("fn mir_fixed_update("));
        for callback in ["on_event", "on_collision", "on_sensor"] {
            let wrapper = wrappers(&format!(
                "pub fn {callback}(game: &mut Game, event: Event) {{}}"
            ))
            .unwrap();
            assert!(
                wrapper.contains("dispatch_event(x, y, dt, flags, index, script::"),
                "{wrapper}"
            );
            assert_eq!(
                wrappers(&format!("pub fn {callback}(game: &mut Game) {{}}")).unwrap_err(),
                format!("{callback} takes (game: &mut Game, event: Event).")
            );
        }
        assert_eq!(
            wrappers("pub fn on_stop(game: &mut Game, event: Event) {}").unwrap_err(),
            "on_stop takes (game: &mut Game)."
        );
        let all = wrappers(
            "pub fn on_fixed_update(game: &mut Game) {} pub fn on_stop(game: &mut Game) {}",
        )
        .unwrap();
        assert!(all.contains("fn mir_fixed_update(") && all.contains("fn mir_stop("));
        assert!(
            wrappers("pub fn helper() {}")
                .unwrap_err()
                .contains("on_start, on_stop")
        );
        let helper = wrappers(
            "pub fn on_fixed_update(game: &mut Game) {} fn on_start() {} fn on_event(n: u32) {}",
        )
        .unwrap();
        assert!(!helper.contains("fn mir_start(") && !helper.contains("fn mir_event("));
    }

    #[test]
    #[ignore = "requires rustc with the wasm32-unknown-unknown target"]
    fn rust_script_save_export_and_playback() {
        use crate::project::ProjectSession;
        use mir_engine::{
            ComponentDefinition, Entity, FieldDefinition, FieldType, SystemDefinition,
            game_state::{Address, Field, Table, Value},
            package::GamePackage,
            runtime::{Input, Runtime},
        };
        let data = tempfile::tempdir().unwrap();
        let root = data.path().join("game");
        let mut project = Project::new("Script test".into(), "empty").unwrap();
        let path = "scripts/keeper.rs";
        let score = uuid::Uuid::from_u128(17);
        project.settings.game_variables.insert(score, mir_engine::gameplay::Variable {
            name: "score".into(),
            initial: 0.,
        });
        let address = Address {
            table: uuid::Uuid::from_u128(21), row: uuid::Uuid::from_u128(22), field: uuid::Uuid::from_u128(23),
        };
        project.settings.state_tables.insert(address.table, Table {
            name: "Inventory".into(), capacity: 2, initial_rows: Default::default(),
            fields: vec![Field { id: address.field, name: "HealthChange".into(), default: Value::Integer(0) }],
        });
        let mut keeper = Entity::empty("Keeper", [0.; 3]);
        keeper.script = Some(path.into());
        keeper
            .components
            .insert("Speed".into(), BTreeMap::from([("x".into(), 1.into())]));
        keeper.components.insert("Runner".into(), BTreeMap::new());
        project.scene.entities = vec![keeper, Entity::empty("Untagged", [0.; 3])];
        project.components.insert("Runner".into(), ComponentDefinition { fields: BTreeMap::new() });
        project.components.insert(
            "Speed".into(),
            ComponentDefinition {
                fields: BTreeMap::from([(
                    "x".into(),
                    FieldDefinition {
                        kind: FieldType::Number,
                        default: 1.into(),
                    },
                )]),
            },
        );
        project.systems.push(SystemDefinition {
            name: "Wind".into(),
            script: path.into(),
            query: vec!["Speed".into()],
            enabled: true,
            while_paused: false,
        });
        project.scripts.insert(
            path.into(),
            r#"
use mir_script::prelude::*;

pub fn on_update(game: &mut Game) {
    if game.find_with_component("Speed", [0.0, 0.0], 100.0, 1) != Some(game.entity())
        || game.find_with_component("Runner", [0.0, 0.0], 100.0, 1) != Some(game.entity())
        || game.find_with_component("Missing", [0.0, 0.0], 100.0, 1).is_some()
    {
        return;
    }
    game.add_variable(EntityId(17), 2.0);
    let speed = game.number("Speed", "x").unwrap_or(0.0) + 1.0;
    game.set_number("Speed", "x", speed);
    game.move_by(speed as f32, 0.0, 0.0);
}

pub fn on_fixed_update(game: &mut Game) {
    game.add_variable(EntityId(17), 1.0);
    let address = StateAddress { table: EntityId(21), row: EntityId(22), field: EntityId(23) };
    match game.read_record(address) {
        None => {
            game.insert_record(address.table, address.row);
            game.write_record(address, StateValue::Integer(-7));
        }
        Some(StateValue::Integer(-7)) => {
            game.insert_record(address.table, EntityId(24));
            game.remove_record(address.table, EntityId(24));
            game.write_record(address, StateValue::Integer(-8));
        }
        Some(StateValue::Integer(-8)) => game.write_record(address, StateValue::Integer(-9)),
        _ => {}
    }
    let ticks = game.state(0) + 1.0;
    game.set_state(0, ticks);
    game.move_by(0.0, ticks as f32 * game.move_x(), 0.0);
}
"#
            .into(),
        );
        drop(ProjectSession::create(&root, project).unwrap());
        let root = root.canonicalize().unwrap();
        let mut project = ProjectSession::open(&root).unwrap().editor.project.clone();
        assert!(project.rust_modules.is_empty());
        let output = crate::export::game_json(&project, &root).unwrap();
        let bytes = fs::read(&output).unwrap();
        let game = GamePackage::from_json(&bytes).unwrap();
        assert!(game.project.rust_modules.contains_key(path));
        for mut runtime in [
            Runtime::new(&game.project).unwrap(),
            Runtime::from_current_scene(&game.project).unwrap(),
        ] {
            for _ in 0..3 {
                runtime.step(
                    1. / 60.,
                    Input {
                        move_x: 1.,
                        ..Default::default()
                    },
                );
            }
            assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
            assert_eq!(runtime.game_variable(score), Some(9.));
            assert_eq!(runtime.game_state(address), Some(Value::Integer(-9)));
            assert_eq!(runtime.game_state(Address { row: uuid::Uuid::from_u128(24), ..address }), None);
            let scene = runtime.snapshot();
            assert_eq!(scene.entities[0].transform.position, [9., 6., 0.]);
            assert_eq!(
                scene.entities[0].components["Speed"]["x"].as_f64(),
                Some(4.0)
            );
        }
        if let Some(capture) = std::env::var_os("MIR_TEST_RUST_GAME") {
            fs::write(capture, &bytes).unwrap();
        }
        project
            .scripts
            .insert(path.into(), "pub fn on_update(game: &mut Game) {".into());
        assert!(
            crate::export::game_json(&project, &root)
                .unwrap_err()
                .contains(path)
        );
        assert_eq!(fs::read(output).unwrap(), bytes);
    }

    #[test]
    #[ignore = "requires rustc with the wasm32-unknown-unknown target"]
    fn rust_lifecycle_script_builds_and_plays_with_the_v2_api() {
        use mir_engine::{
            ComponentDefinition, Entity, FieldDefinition, FieldType,
            runtime::{Input, Runtime},
        };
        let mut project = Project::new("Lifecycle script".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        project.settings.physics.version = mir_engine::PhysicsVersion::V2;
        project.settings.script_limits.consecutive_traps = 5;
        project.events.insert(
            "ping".into(),
            serde_json::from_value(
                serde_json::json!({"fields": {"n": {"type": "number", "default": 0}}}),
            )
            .unwrap(),
        );
        project.components.insert(
            "Score".into(),
            ComponentDefinition {
                fields: BTreeMap::from([(
                    "value".into(),
                    FieldDefinition {
                        kind: FieldType::Number,
                        default: 0.into(),
                    },
                )]),
            },
        );
        let path = "scripts/life.rs";
        let mut actor = Entity::sprite("Actor", [0.; 3], [1.; 3], [1.; 4]);
        actor.script = Some(path.into());
        let mut target = Entity::sprite("Target", [5., 0., 0.], [1.; 3], [1.; 4]);
        target.id = uuid::Uuid::from_u128(40);
        target.body = Some(mir_engine::Body { gravity: 0., ..Default::default() });
        target
            .components
            .insert("Score".into(), BTreeMap::from([("value".into(), 0.into())]));
        project.scene.entities = vec![actor, target];
        project.scripts.insert(
            path.into(),
            r#"
use mir_script::prelude::*;

pub fn on_start(game: &mut Game) {
    let me = game.entity();
    game.set_position(me, [1.0, 2.0, 0.0]);
    game.set_rotation(me, 1.0);
    game.apply_force(EntityId(40), [120.0, 0.0]);
    game.apply_impulse(EntityId(40), [0.0, -3.0]);
}

pub fn on_fixed_update(game: &mut Game) {
    let target = EntityId(40);
    let mut found = 0;
    for entity in game.query("Score") {
        if entity == target {
            found += 1;
        }
    }
    let roll = game.random_range(0, 10);
    if found == 1 && (0..10).contains(&roll) && game.tick() >= 1 {
        let score = game.field_number(target, "Score", "value").unwrap_or(-100.0);
        game.set_field_number(target, "Score", "value", score + 1.0);
        game.set_tint(target, [1.0, 0.0, 0.0, 1.0]);
        game.emit("ping").number("n", score + 1.0).send();
    }
}

pub fn on_event(game: &mut Game, event: Event) {
    if event.user("ping") {
        let me = game.entity();
        let [x, y, z] = game.position_of(me).unwrap_or([0.0; 3]);
        game.set_position(me, [x + 1.0, y, z]);
    }
}
"#
            .into(),
        );
        prepare(&mut project).unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        for _ in 0..2 {
            runtime.step(1. / 60., Input::default());
        }
        let [x, y, _] = runtime.snapshot().entities[1].transform.position;
        runtime.step(1. / 60., Input::default());
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
        let scene = runtime.snapshot();
        // A unit mass keeps its velocity after the single start callback.
        let [next_x, next_y, _] = scene.entities[1].transform.position;
        assert!((next_x - x - 2. / 60.).abs() < 1e-5);
        assert!((next_y - y + 3. / 60.).abs() < 1e-5);
        let actor = &scene.entities[0];
        // on_start set x to 1; the pings from ticks 1 and 2 arrived in ticks 2 and 3.
        assert_eq!(actor.transform.position, [3., 2., 0.]);
        assert!((game_angle(actor.transform.rotation) - 1.).abs() < 1e-5);
        assert_eq!(
            scene.entities[1].components["Score"]["value"].as_f64(),
            Some(3.0)
        );
        assert_eq!(
            scene.entities[1].visual.as_ref().unwrap().color,
            [1., 0., 0., 1.]
        );
    }

    #[test]
    #[ignore = "requires rustc with the wasm32-unknown-unknown target"]
    fn rust_input_snapshots_cross_the_wasm_boundary() {
        use mir_engine::{
            Entity,
            camera::Camera2D,
            gameplay::Variable,
            input::{DeviceInput, TouchPhase, sources::PadState},
            runtime::Runtime,
        };

        let mut project = Project::new("Script input".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let bindings = &mut project.settings.bindings;
        bindings.add("brake").unwrap();
        bindings.add("charge").unwrap();
        bindings
            .0
            .last_mut()
            .unwrap()
            .set_source(0, Some("PadAxis:RightStickX+".into()));

        // Each counter records successful observations in the guest, never on the host.
        let probes = [
            (10, "started"),
            (11, "actions"),
            (12, "pointer"),
            (13, "touch"),
            (14, "pads"),
            (15, "bounds"),
        ];
        for (id, name) in probes {
            project.settings.game_variables.insert(
                uuid::Uuid::from_u128(id),
                Variable {
                    name: name.into(),
                    initial: 0.,
                },
            );
        }
        let path = "scripts/input.rs";
        let mut actor = Entity::sprite("Observer", [2., -1., 0.], [1.; 3], [1.; 4]);
        actor.camera = Some(Camera2D {
            zoom: 4.,
            ..Default::default()
        });
        actor.script = Some(path.into());
        project.scene.entities = vec![actor];
        project.scripts.insert(path.into(), r#"
use mir_script::prelude::*;

pub fn on_start(game: &mut Game) {
    if game.pressed("charge") && game.mouse_pressed(0) && game.pad_pressed(1, 7)
        && game.pointer_world() == Some([10., 3.]) && game.input_text().as_str() == "미르🌐"
    {
        game.add_variable(EntityId(10), 1.);
    }
    // The new zoom must not affect this tick's pointer in on_fixed_update.
    game.camera_zoom(3.);
}

pub fn on_fixed_update(game: &mut Game) {
    let tick = game.tick();
    let held = tick <= 2;
    let first = tick == 1;
    let strength = match tick { 1 => 0.75, 2 => 0.625, _ => 0. };
    if game.action("charge") == held && game.pressed("charge") == first
        && game.released("charge") == (tick == 3) && (game.axis("charge") - strength).abs() < 0.0001
        && !game.pressed("brake") && game.axis("brake") == 0. && !game.released("unknown")
        && game.jump() == held && game.pressed("jump") == first && game.released("jump") == (tick == 3)
    {
        game.add_variable(EntityId(11), 1.);
    }
    let world = match tick { 1 => Some([10., 3.]), 2 => Some([8., 2.]), _ => None };
    let scroll = if first { [0.5, -2.] } else { [0.; 2] };
    let text = if first { "미르🌐" } else { "" };
    if game.pointer() == held.then_some([1., 0.]) && game.pointer_world() == world
        && game.mouse_button(0) == held && game.mouse_pressed(0) == first
        && game.mouse_released(0) == (tick == 3) && game.wheel() == scroll
        && game.input_text().as_str() == text
    {
        game.add_variable(EntityId(12), 1.);
    }
    let contact = game.touch(0).map(|t| (t.id, t.position, t.phase));
    let id = 0xfedc_ba98_7654_3210_u64;
    let expected = match tick {
        1 => Some((id, [0., 1.], TouchPhase::Start)),
        2 => Some((id, [1., 0.], TouchPhase::Move)),
        3 => Some((id, [1., 0.], TouchPhase::End)),
        _ => None,
    };
    let extra = match tick { 1 => Some(TouchPhase::Tap), 2 => Some(TouchPhase::Cancel), _ => None };
    if contact == expected && game.touch(1).map(|t| t.phase) == extra {
        game.add_variable(EntityId(13), 1.);
    }
    let second = tick <= 3;
    let pad0_x = if held { 1. } else { 0. };
    let pad1_x = if second { -1. } else { 0. };
    if game.pad_connected(0) == held && game.pad_connected(1) == second
        && game.pad_button(0, 0) == held && game.pad_button(1, 7) == second
        && !game.pad_button(0, 7) && !game.pad_button(1, 0)
        && game.pad_pressed(0, 0) == first && game.pad_pressed(1, 7) == first
        && game.pad_released(0, 0) == (tick == 3) && game.pad_released(1, 7) == (tick == 4)
        && game.pad_axis(0, 0) == pad0_x && game.pad_axis(1, 0) == pad1_x
    {
        game.add_variable(EntityId(14), 1.);
    }
    if !game.pad_connected(4) && !game.pad_button(usize::MAX, 0) && !game.pad_button(0, 17)
        && game.pad_axis(0, 4) == 0. && game.pad_axis(1, usize::MAX) == 0.
        && !game.mouse_button(5) && game.touch(8).is_none()
    {
        game.add_variable(EntityId(15), 1.);
    }
}
"#.into());
        prepare(&mut project).unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        // This guest reads committed text, so the player enables its input method.
        assert!(runtime.reads_text_input());
        let mut device = DeviceInput::default();
        let contact = 0xfedc_ba98_7654_3210;
        device.set_viewport(800., 400.);
        device.set_pointer(1., 0.);
        device.set_mouse_buttons(1);
        device.add_wheel(0.5, -2.);
        device.push_text("미르🌐");
        device.touch(contact, 0., 1., TouchPhase::Start);
        device.touch(2, 0., 0., TouchPhase::Tap);
        device.set_pad(
            1,
            Some(PadState {
                buttons: 1 << 7,
                axes: [-1., 0., 0., 0.],
            }),
        );
        for tick in 1..=5 {
            if tick <= 2 {
                let strength = if tick == 1 { 0.75 } else { 0.625 };
                device.set_pad(
                    0,
                    Some(PadState {
                        buttons: 1,
                        axes: [1., 0., strength, 0.],
                    }),
                );
            }
            match tick {
                2 => {
                    device.touch(contact, 1., 0., TouchPhase::Move);
                    device.touch(3, 0., 0., TouchPhase::Start);
                    device.touch(3, 0., 0., TouchPhase::Cancel);
                }
                3 => {
                    device.clear_pointer();
                    device.set_mouse_buttons(0);
                    device.touch(contact, 1., 0., TouchPhase::End);
                    device.set_pad(0, None); // Leave the second pad in its original slot.
                }
                4 => device.set_pad(1, None),
                _ => {}
            }
            let frame = project
                .settings
                .bindings
                .sample_frame(&device, |key| tick <= 2 && key == "Space");
            runtime.step_frame(1. / 60., &frame);
            device.finish_tick();
            assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
            for (id, name) in probes {
                let expected = if id == 10 { 1. } else { tick as f64 };
                assert_eq!(
                    runtime.game_variable(uuid::Uuid::from_u128(id)),
                    Some(expected),
                    "script input {name} failed at tick {tick}"
                );
            }
        }
    }

    #[test]
    #[ignore = "requires rustc with the wasm32-unknown-unknown target"]
    fn rust_physics_queries_and_collision_details_cross_the_wasm_boundary() {
        use mir_engine::{
            Body, BodyKind, Collider2D, ColliderShape, Entity, PhysicsVersion,
            runtime::{Input, Runtime},
        };
        let mut project = Project::new("Physics script".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        project.settings.physics.version = PhysicsVersion::V2;
        let score = uuid::Uuid::from_u128(11);
        project.settings.game_variables.insert(score, mir_engine::gameplay::Variable {
            name: "verified".into(),
            initial: 0.,
        });
        let path = "scripts/probe.rs";
        let mut actor = Entity::sprite("Probe", [0.; 3], [1.; 3], [1.; 4]);
        actor.script = Some(path.into());
        actor.id = uuid::Uuid::from_u128(12);
        actor.body = Some(Body {
            gravity: 0.,
            initial_velocity: [4., 0.],
            ..Default::default()
        });
        actor.collider = Some(Collider2D {
            shapes: vec![ColliderShape::Circle { radius: 0.5, offset: [0.; 2] }],
            ..Default::default()
        });
        // A wide visual and a small physical circle distinguish the two ray paths.
        let mut wall = Entity::sprite("Bounce", [2., 0., 0.], [3., 3., 1.], [1.; 4]);
        wall.id = uuid::Uuid::from_u128(0x12345678_90abcdef_fedcba09_87654321);
        wall.body = Some(Body {
            kind: BodyKind::Static,
            restitution: 1.,
            ..Default::default()
        });
        wall.collider = actor.collider.clone();
        project.scene.entities = vec![actor, wall];
        project.scripts.insert(
            path.into(),
            r#"
use mir_script::prelude::*;
const WALL: EntityId = EntityId(0x12345678_90abcdef_fedcba09_87654321);
const SCORE: EntityId = EntityId(11);

pub fn on_start(game: &mut Game) {
    let from = [0., 0.];
    let to = [4., 0.];
    let Some(ray) = game.raycast_hit(from, to, 1) else { return };
    if ray.entity == Some(WALL) && (ray.point[0] - 1.5).abs() < 0.001
        && ray.normal[0] < -0.99 && (ray.fraction - 0.375).abs() < 0.001
        && game.raycast(from, to, 1) == Some(ray.fraction)
        && game.raycast_hit(from, to, 0).is_none()
    {
        game.add_variable(SCORE, 1.);
    }
    let circle = QueryShape::Circle { radius: 0.25 };
    if let Some(hit) = game.shape_cast(circle, from, to, 1) {
        if hit.entity == Some(WALL) && (hit.fraction - 0.3125).abs() < 0.001
            && (hit.point[0] - 1.5).abs() < 0.001 && hit.normal[0] < -0.99
        {
            game.add_variable(SCORE, 2.);
        }
    }
    let rect = |angle| QueryShape::Box { half_extents: [0.05, 0.25], angle };
    let p = [1.3, 0.];
    if game.overlap_shape(rect(0.), p, 1).is_none()
        && game.overlap_shape(rect(90.), p, 1).and_then(|h| h.entity) == Some(WALL)
    {
        game.add_variable(SCORE, 4.);
    }
}

pub fn on_collision(game: &mut Game, event: Event) {
    if event.collision_bodies() != Some([game.entity(), WALL]) { return; }
    match (event.kind(), event.contact()) {
        (EventKind::CollisionStarted, Some(c)) if c.normal[0] > 0.99
            && (c.point[0] - 1.5).abs() < 0.05 && c.impulse > 0. => game.add_variable(SCORE, 8.),
        (EventKind::CollisionEnded, None) => game.add_variable(SCORE, 16.),
        _ => {}
    }
}
"#.into(),
        );
        prepare(&mut project).unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        runtime.step(1. / 60., Input::default());
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
        assert_eq!(runtime.game_variable(score), Some(7.));
        let mut changes = vec![7.];
        for _ in 0..40 {
            runtime.step(1. / 60., Input::default());
            let value = runtime.game_variable(score).unwrap();
            if Some(&value) != changes.last() {
                changes.push(value);
            }
        }
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
        assert_eq!(changes, [7., 15., 31.]);
    }

    #[test]
    #[ignore = "requires rustc with the wasm32-unknown-unknown target"]
    fn rust_v2_script_keeps_running_after_many_scattered_traps() {
        use mir_engine::{
            Entity,
            runtime::{Input, Runtime},
        };
        let mut project = Project::new("Scattered traps".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let path = "scripts/flaky.rs";
        let mut actor = Entity::sprite("Actor", [0.; 3], [1.; 3], [1.; 4]);
        actor.script = Some(path.into());
        project.scene.entities = vec![actor];
        project.scripts.insert(
            path.into(),
            r#"
use mir_script::prelude::*;

pub fn on_start(game: &mut Game) {
    let me = game.entity();
    game.set_rotation(me, -3.5);
}

pub fn on_fixed_update(game: &mut Game) {
    // An 8 KiB frame on the shadow stack; 20 leaked frames would overflow its 64 KiB.
    let mut frame = [0u8; 8192];
    core::hint::black_box(&mut frame);
    if game.tick() % 2 == 1 {
        core::hint::black_box(None::<u8>).unwrap();
    }
    let me = game.entity();
    let [x, _, z] = game.position_of(me).unwrap_or([0.0; 3]);
    let angle = game.rotation_of(me).unwrap_or(10.0);
    game.set_position(me, [x + 1.0, angle, z]);
}
"#
            .into(),
        );
        prepare(&mut project).unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        for _ in 0..40 {
            runtime.step(1. / 60., Input::default());
        }
        assert_eq!(
            runtime.diagnostics.len(),
            20,
            "{:?}",
            runtime.diagnostics.last()
        );
        assert!(
            runtime
                .diagnostics
                .iter()
                .all(|d| d.message.contains("(1 of 3 consecutive traps)"))
        );
        let [x, angle, _] = runtime.snapshot().entities[0].transform.position;
        assert_eq!(x, 20.);
        // -3.5 radians reads back within -π to π.
        assert!(
            (angle - (std::f32::consts::TAU - 3.5)).abs() < 1e-4,
            "{angle}"
        );
        compare_web_frames(&project, 40);
    }

    #[test]
    #[ignore = "requires rustc with the wasm32-unknown-unknown target"]
    fn rust_prefab_spawn_builds_and_plays_with_the_v2_api() {
        use crate::project::ProjectSession;
        use mir_engine::{
            Body, Entity, Prefab,
            package::GamePackage,
            runtime::{Input, Runtime, events::Event},
        };
        let data = tempfile::tempdir().unwrap();
        let root = data.path().join("game");
        let mut project = Project::new("Spawning".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let mut bullet = Entity::sprite("Bullet", [0.; 3], [0.2, 0.2, 1.], [1., 1., 0., 1.]);
        bullet.body = Some(Body {
            gravity: 0.,
            ..Default::default()
        });
        let prefab = uuid::Uuid::from_u128(0xb011e7);
        project.prefabs.insert(
            prefab,
            Prefab {
                id: prefab,
                name: "Bullet".into(),
                max_instances: 1,
                entities: vec![bullet],
            },
        );
        let path = "scripts/gun.rs";
        let mut gun = Entity::sprite("Gun", [2., 1., 0.], [0.5; 3], [1.; 4]);
        gun.script = Some(path.into());
        project.scene.entities = vec![gun];
        project.scripts.insert(
            path.into(),
            r#"
use mir_script::prelude::*;

pub fn on_fixed_update(game: &mut Game) {
    let Some(bullet) = game.prefab("Bullet") else { return };
    if game.tick() == 1 {
        let me = game.entity();
        let [x, y, _] = game.position_of(me).unwrap_or([0.0; 3]);
        if let Some(id) = game.spawn_prefab(bullet).at(x, y).velocity(6.0, 0.0).send() {
            game.set_state(0, (id.0 & 0xffff) as f64);
        }
        // The only instance is reserved, so a second spawn is refused.
        if game.spawn_prefab(bullet).send().is_none() {
            game.set_state(1, 1.0);
        }
    }
    if game.tick() == 30 {
        let id = EntityId(0x6d69_7270_0000_0000_0000_0000_0000_0000 | game.state(0) as u128);
        if game.parent_of(id).is_none() && game.despawn_spawned(id) {
            game.set_state(2, 1.0);
        }
    }
}

pub fn on_event(game: &mut Game, event: Event) {
    if event.kind() == EventKind::SpawnRejected
        && event.spawn_rejection() == Some(SpawnRejection::Capacity)
    {
        game.set_state(3, 1.0);
    }
}
"#
            .into(),
        );
        drop(ProjectSession::create(&root, project).unwrap());
        let root = root.canonicalize().unwrap();
        assert!(
            root.join(format!("prefabs/{prefab}.mircomposition"))
                .is_file()
        );
        let project = ProjectSession::open(&root).unwrap().editor.project.clone();
        assert_eq!(project.prefabs[&prefab].max_instances, 1);
        let output = crate::export::game_json(&project, &root).unwrap();
        let game = GamePackage::from_json(&fs::read(&output).unwrap()).unwrap();
        assert!(game.project.prefabs.contains_key(&prefab));
        let mut runtime = Runtime::new(&game.project).unwrap();
        let mut seen = (false, false);
        for tick in 1..=32 {
            runtime.step(1. / 60., Input::default());
            for event in runtime.events.current() {
                match event {
                    Event::Spawned { prototype, .. } if *prototype == prefab => seen.0 = true,
                    Event::Despawned { .. } if tick > 30 => seen.1 = true,
                    _ => {}
                }
            }
            if tick == 20 {
                let bullet = runtime
                    .snapshot()
                    .entities
                    .into_iter()
                    .find(|e| e.name == "Bullet")
                    .expect("the spawned bullet");
                assert!(bullet.transform.position[0] > 2.5, "{:?}", bullet.transform);
            }
        }
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
        assert_eq!(seen, (true, true));
        assert!(
            runtime
                .snapshot()
                .entities
                .iter()
                .all(|e| e.name != "Bullet")
        );
        compare_web_frames(&game.project, 32);
    }

    #[test]
    #[ignore = "requires rustc with the wasm32-unknown-unknown target"]
    fn rust_spawned_prefab_scripts_run_lifecycle_callbacks() {
        use crate::project::ProjectSession;
        use mir_engine::{
            Body, Entity, Prefab,
            gameplay::Variable,
            package::GamePackage,
            runtime::{Input, Runtime, checkpoint::state_hash, events::Event},
        };
        let data = tempfile::tempdir().unwrap();
        let root = data.path().join("game");
        let mut project = Project::new("Spawned scripts".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        for (id, name) in [(0xa1, "starts"), (0xa2, "stops"), (0xa3, "dirty")] {
            project.settings.game_variables.insert(
                uuid::Uuid::from_u128(id),
                Variable {
                    name: name.into(),
                    initial: 0.,
                },
            );
        }
        let mut bullet = Entity::sprite("Bullet", [0.; 3], [0.2, 0.2, 1.], [1., 1., 0., 1.]);
        bullet.body = Some(Body {
            gravity: 0.,
            ..Default::default()
        });
        bullet.script = Some("scripts/bullet.rs".into());
        let prefab = uuid::Uuid::from_u128(0xb011e7);
        project.prefabs.insert(
            prefab,
            Prefab {
                id: prefab,
                name: "Bullet".into(),
                max_instances: 2,
                entities: vec![bullet],
            },
        );
        let mut gun = Entity::sprite("Gun", [-4., 0., 0.], [0.5; 3], [1.; 4]);
        gun.script = Some("scripts/gun.rs".into());
        project.scene.entities = vec![gun];
        project.scripts.insert(
            "scripts/gun.rs".into(),
            r#"
use mir_script::prelude::*;

pub fn on_fixed_update(game: &mut Game) {
    if game.tick() % 10 == 1 {
        if let Some(bullet) = game.prefab("Bullet") {
            let _ = game.spawn_prefab(bullet).at(-3.5, 0.0).velocity(4.0, 0.0).send();
        }
    }
}
"#
            .into(),
        );
        project.scripts.insert(
            "scripts/bullet.rs".into(),
            r#"
use core::sync::atomic::{AtomicU32, Ordering};
use mir_script::prelude::*;

const STARTS: EntityId = EntityId(0xa1);
const STOPS: EntityId = EntityId(0xa2);
const DIRTY: EntityId = EntityId(0xa3);

/// Set by every occupant; a reused instance must start with it cleared.
static LIVED: AtomicU32 = AtomicU32::new(0);

pub fn on_start(game: &mut Game) {
    if LIVED.load(Ordering::Relaxed) != 0 || game.state(0) != 0.0 {
        game.add_variable(DIRTY, 1.0);
    }
    LIVED.store(1, Ordering::Relaxed);
    game.set_state(0, 1.0);
    game.add_variable(STARTS, 1.0);
}

pub fn on_fixed_update(game: &mut Game) {
    let ticks = game.state(1) + 1.0;
    game.set_state(1, ticks);
    if ticks == 15.0 {
        let me = game.entity();
        let _ = game.despawn_spawned(me);
    }
}

pub fn on_stop(game: &mut Game) {
    game.add_variable(STOPS, 1.0);
}
"#
            .into(),
        );
        drop(ProjectSession::create(&root, project).unwrap());
        let root = root.canonicalize().unwrap();
        let mut editor = ProjectSession::open(&root).unwrap().editor.project.clone();
        let output = crate::export::game_json(&editor, &root).unwrap();
        let game = GamePackage::from_json(&fs::read(&output).unwrap()).unwrap();
        prepare(&mut editor).unwrap();
        let play = |project: &Project| {
            assert!(mir_engine::runtime::validate_scripts(project).is_empty());
            let mut runtime = Runtime::new(project).unwrap();
            let (mut spawned, mut despawned) = (0, 0);
            for _ in 0..120 {
                runtime.step(1. / 60., Input::default());
                for event in runtime.events.current() {
                    match event {
                        Event::Spawned { .. } => spawned += 1,
                        Event::Despawned { .. } => despawned += 1,
                        _ => {}
                    }
                }
            }
            assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
            let variable = |id: u128| runtime.game_variable(uuid::Uuid::from_u128(id)).unwrap();
            assert!(spawned >= 10 && despawned >= 9, "{spawned} {despawned}");
            assert_eq!(variable(0xa1), f64::from(spawned));
            assert_eq!(variable(0xa2), f64::from(despawned));
            // Real Rust statics and state slots were reset for every reused instance.
            assert_eq!(variable(0xa3), 0.);
            state_hash(&runtime).unwrap()
        };
        assert_eq!(play(&game.project), play(&editor));
        compare_web_frames(&game.project, 120);
    }

    #[test]
    fn sdk_easing_order_matches_the_engine() {
        let body = SDK_SOURCE
            .split_once("pub enum Easing {")
            .and_then(|(_, rest)| rest.split_once("\n}"))
            .unwrap()
            .0;
        let sdk: Vec<&str> = body
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with("//") && !line.starts_with('#'))
            .map(|line| line.trim_end_matches(','))
            .collect();
        let engine: Vec<String> = mir_engine::time::Easing::ALL
            .iter()
            .map(|easing| {
                easing
                    .name()
                    .split('_')
                    .map(|word| word[..1].to_uppercase() + &word[1..])
                    .collect()
            })
            .collect();
        assert_eq!(sdk, engine);
    }

    #[test]
    #[ignore = "requires rustc with the wasm32-unknown-unknown target"]
    fn rust_script_slows_time_starts_a_timer_and_tweens_on_its_event() {
        use mir_engine::{
            Entity,
            runtime::{Input, Runtime},
            time::{Clock, TimerDefinition},
        };
        let mut project = Project::new("Time script".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        project.events.insert("ding".into(), Default::default());
        project.timers.push(TimerDefinition {
            id: uuid::Uuid::from_u128(5),
            name: "bell".into(),
            ticks: 4,
            repeat: false,
            clock: Clock::Game,
            event: "ding".into(),
        });
        let errors = uuid::Uuid::from_u128(9);
        project.settings.game_variables.insert(
            errors,
            mir_engine::gameplay::Variable {
                name: "errors".into(),
                initial: 0.,
            },
        );
        let path = "scripts/clock.rs";
        let mut actor = Entity::sprite("Actor", [0.; 3], [1.; 3], [1.; 4]);
        actor.script = Some(path.into());
        project.scene.entities = vec![actor];
        project.scripts.insert(
            path.into(),
            r#"
use mir_script::prelude::*;

pub fn on_start(game: &mut Game) {
    if !game.set_time_scale(0.5) || game.set_time_scale(5.0) || !game.start_timer("bell") {
        game.add_variable(EntityId(9), 1.0);
    }
}

pub fn on_fixed_update(game: &mut Game) {
    let step = game.dt() * 60.0;
    game.move_by(step, 0.0, 0.0);
    // In tick 2 the game clock reads 1500 of the timer's 5000: 3.5 ticks round up to 4.
    if game.tick() == 2 && game.timer_remaining("bell", EntityId(0)) != Some(4) {
        game.add_variable(EntityId(9), 1.0);
    }
    if game.tick() == 1 && game.time_scale() != 1.0 {
        game.add_variable(EntityId(9), 1.0);
    }
}

pub fn on_event(game: &mut Game, event: Event) {
    if event.user("ding") {
        let me = game.entity();
        let started = game
            .tween(me, TweenProperty::Color, &[1.0, 0.0, 0.0, 1.0], 2)
            .easing(Easing::QuadOut)
            .real_time()
            .start();
        if !started {
            game.add_variable(EntityId(9), 1.0);
        }
    }
}
"#
            .into(),
        );
        prepare(&mut project).unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        let color = |runtime: &Runtime| {
            runtime.snapshot().entities[0]
                .visual
                .as_ref()
                .unwrap()
                .color
        };
        for _ in 0..9 {
            runtime.step(1. / 60., Input::default());
        }
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
        assert_eq!(runtime.time_scale(), 0.5);
        // Started at game time 1000 (tick 0 runs at scale 1), due at 5000: the game clock
        // reads 1000 + 500·t after tick t, so it expires in tick 8 and arrives in tick 9.
        assert_eq!(color(&runtime), [1.; 4]);
        for _ in 0..3 {
            runtime.step(1. / 60., Input::default());
        }
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
        assert_eq!(color(&runtime), [1., 0., 0., 1.]);
        assert_eq!(runtime.game_variable(errors), Some(0.));
        // One full step at scale 1, then eleven half steps.
        let x = runtime.snapshot().entities[0].transform.position[0];
        assert!((x - 6.5).abs() < 1e-4, "{x}");
        compare_web_frames(&project, 12);
    }

    #[test]
    #[ignore = "requires rustc with the wasm32-unknown-unknown target"]
    fn rust_persistent_hero_keeps_its_statics_and_a_director_opens_scenes_and_pauses() {
        use mir_engine::{
            Entity,
            authoring::AdditiveSet,
            runtime::{Input, Runtime},
        };
        let mut project = Project::new("Session script".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let var = |n: u128, name: &str, project: &mut Project| {
            project.settings.game_variables.insert(
                uuid::Uuid::from_u128(n),
                mir_engine::gameplay::Variable {
                    name: name.into(),
                    initial: 0.,
                },
            );
            uuid::Uuid::from_u128(n)
        };
        let errors = var(9, "errors", &mut project);
        let updates = var(10, "updates", &mut project);
        let starts = var(11, "starts", &mut project);
        let mut hero = Entity::sprite("Hero", [0.; 3], [1.; 3], [1.; 4]);
        hero.script = Some("scripts/hero.rs".into());
        hero.gameplay.persist = true;
        let hero_id = hero.id;
        let mut director = Entity::empty("Director", [0.; 3]);
        director.script = Some("scripts/director.rs".into());
        director.gameplay.while_paused = true;
        project.scene.entities = vec![hero, director];
        let mut b = Project::new("B".into(), "empty").unwrap().scene;
        b.id = uuid::Uuid::from_u128(0xb);
        b.name = "B".into();
        let mut overlay = Project::new("Overlay".into(), "empty").unwrap().scene;
        overlay.id = uuid::Uuid::from_u128(0x0e);
        overlay.name = "Overlay".into();
        overlay
            .entities
            .push(Entity::sprite("Lamp", [2.; 3], [1.; 3], [1.; 4]));
        project.flow.start = Some(project.scene.id);
        project.flow.additive.push(AdditiveSet {
            base: project.scene.id,
            scenes: vec![overlay.id],
        });
        project.flow.scenes.extend([b, overlay]);
        project.scripts.insert(
            "scripts/hero.rs".into(),
            r#"
use core::sync::atomic::{AtomicU32, Ordering};
use mir_script::prelude::*;

static UPDATES: AtomicU32 = AtomicU32::new(0);

pub fn on_start(game: &mut Game) {
    game.add_variable(EntityId(11), 1.0);
}

pub fn on_fixed_update(game: &mut Game) {
    if !game.is_persistent(EntityId(0)) {
        game.add_variable(EntityId(9), 1.0);
    }
    let updates = UPDATES.fetch_add(1, Ordering::Relaxed) + 1;
    game.set_variable(EntityId(10), updates as f64);
}
"#
            .into(),
        );
        project.scripts.insert(
            "scripts/director.rs".into(),
            r#"
use core::sync::atomic::{AtomicU32, Ordering};
use mir_script::prelude::*;

const OVERLAY: EntityId = EntityId(0x0e);
static REAL: AtomicU32 = AtomicU32::new(0);

fn fail(game: &mut Game) {
    game.add_variable(EntityId(9), 1.0);
}

pub fn on_fixed_update(game: &mut Game) {
    let real = REAL.fetch_add(1, Ordering::Relaxed) + 1;
    match real {
        2 => {
            let handle: Option<SceneHandle> = game.load_scene(OVERLAY);
            // Asking again returns the same handle; an undeclared scene gets none.
            if handle.is_none()
                || game.load_scene(OVERLAY) != handle
                || game.load_scene(EntityId(0xb)).is_some()
            {
                fail(game);
            }
        }
        4 => {
            let Some(handle) = game.scene_handle(OVERLAY) else {
                return fail(game);
            };
            if !game.unload_scene(handle) || game.unload_scene(handle) {
                fail(game);
            }
        }
        6 => {
            if game.paused() || !game.set_paused(true) {
                fail(game);
            }
        }
        9 => {
            if !game.paused() {
                fail(game);
            }
            game.set_paused(false);
        }
        11 => game.enter_scene(EntityId(0xb)),
        _ => {}
    }
}
"#
            .into(),
        );
        prepare(&mut project).unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        // A native player reuses every scene world: SDK modules can be reset in place, and
        // reused worlds play exactly as newly built ones.
        let mut deployed = Runtime::new(&project).unwrap();
        deployed.prepare_deployment().unwrap();
        assert_eq!(deployed.prepared_worlds().count(), project.scenes().count());
        assert!(deployed.prepared_worlds().all(Runtime::reusable));
        let overlay_id = uuid::Uuid::from_u128(0x0e);
        let mut seen = Vec::new();
        for _ in 0..16 {
            runtime.step(1. / 60., Input::default());
            deployed.step(1. / 60., Input::default());
            assert_eq!(
                mir_engine::runtime::checkpoint::state_hash(&runtime),
                mir_engine::runtime::checkpoint::state_hash(&deployed)
            );
            seen.push((
                runtime.loaded_scenes() == [overlay_id],
                runtime.game_paused(),
            ));
        }
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
        assert_eq!(runtime.game_variable(errors), Some(0.));
        assert_eq!(runtime.active_scene().id, uuid::Uuid::from_u128(0xb));
        assert!(runtime.is_persistent(hero_id));
        // The overlay opened at the boundary after tick 2 and closed after tick 4; the game
        // paused from tick 7 through tick 9.
        assert_eq!(seen[2], (true, false));
        assert_eq!(seen[4], (false, false));
        assert_eq!(seen[7], (false, true));
        assert!(!seen[10].1);
        // The hero skipped three paused ticks and the transition tick, kept its static
        // counter across the scene change and started once.
        assert_eq!(runtime.game_variable(updates), Some(12.));
        assert_eq!(runtime.game_variable(starts), Some(1.));
        compare_web_frames(&project, 16);
    }

    // Point MIR_WEB_RUNTIME_JS at the Node binding generated from mir-web-runtime.wasm.
    // Without it these fixtures continue to run only the native guest checks.
    fn compare_web_frames(project: &Project, ticks: usize) {
        use mir_engine::{input::InputFrame, runtime::{PresentationFrame, Runtime}};
        use serde_json::json;

        let Some(binding) = std::env::var_os("MIR_WEB_RUNTIME_JS") else {
            return;
        };
        let folder = tempfile::tempdir().unwrap();
        let fixture = folder.path().join("frames.json");
        let mut runtime = Runtime::new(project).unwrap();
        let mut presentation = PresentationFrame::default();
        let frames: Vec<_> = (0..ticks).map(|_| {
            runtime.step_frame(1. / 60., &InputFrame::default());
            let view = runtime.play_camera().unwrap_or_default();
            let frame = presentation.update(&runtime, &view);
            json!({
                "scene": runtime.active_scene().id,
                "entities": serde_json::to_string(&frame.entities).unwrap(),
                "diagnostics": runtime.diagnostics.len(),
            })
        }).collect();
        fs::write(&fixture, serde_json::to_vec(&json!({"project": project, "frames": frames})).unwrap()).unwrap();
        let node = r#"
const assert = require('node:assert/strict');
const data = JSON.parse(require('node:fs').readFileSync(process.argv[2], 'utf8'));
const { PlaySession } = require(process.argv[1]);
const session = new PlaySession(JSON.stringify(data.project));
for (const [index, native] of data.frames.entries()) {
  session.advance_frame(1 / 60);
  const { entities } = JSON.parse(session.frame_json());
  assert.deepEqual(entities, JSON.parse(native.entities), `scene presentation on tick ${index + 1}`);
  assert.equal(JSON.parse(session.presentation_options()).scene, native.scene);
  assert.equal(JSON.parse(session.diagnostics()).length, native.diagnostics);
}
"#;
        let output = Command::new("node")
            .args(["-e", node])
            .arg(binding)
            .arg(fixture)
            .output()
            .expect("Node is required when MIR_WEB_RUNTIME_JS is set");
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        println!("Wasmi and native frames match for {} ({ticks} ticks)", project.name);
    }

    fn game_angle(rotation: [f32; 4]) -> f32 {
        2. * rotation[2].atan2(rotation[3])
    }

    #[test]
    #[ignore = "requires rustc with the wasm32-unknown-unknown target"]
    fn rust_sdk_structured_fields_nested_queries_and_3d_rotation() {
        use mir_engine::{Entity, input::InputFrame, runtime::Runtime, texture::TextureAsset};
        use serde_json::json;

        let mut project = Project::new("SDK fields and 3D rotation".into(), "empty").unwrap();
        let asset = uuid::Uuid::from_u128(0xa5);
        let texture = TextureAsset::from_png(
            "assets/sample.png".into(),
            include_bytes!("../../mir-engine/tests/fixtures/sprite.png"),
        ).unwrap();
        project.textures.insert(asset, texture);
        project.components = serde_json::from_value(json!({
            "Data": {"fields": {
                "offset": {"type": "vec2", "default": [2, -3]},
                "tint": {"type": "color", "default": [1, 0.5, 0.25, 1]},
                "label": {"type": "string", "default": ""},
                "target": {"type": "entity"},
                "image": {"type": "asset", "asset": "texture"},
                "weights": {"type": "list", "item": {"type": "number"}, "max": 3}
            }},
            "Marker": {"fields": {}}
        })).unwrap();
        let path = "scripts/fields.rs";
        let mut actor = Entity::empty("Actor", [0.; 3]);
        actor.id = uuid::Uuid::from_u128(0xa1);
        actor.script = Some(path.into());
        let mut peer = Entity::empty("Peer", [0.; 3]);
        peer.id = uuid::Uuid::from_u128(0xa2);
        let defaults: std::collections::BTreeMap<_, _> = project.components["Data"].fields.iter()
            .map(|(name, field)| (name.clone(), field.default.clone()))
            .collect();
        let mut values = defaults.clone();
        values.insert("image".into(), json!(asset));
        actor.components.insert("Data".into(), values);
        peer.components.insert("Data".into(), defaults);
        peer.components.insert("Marker".into(), Default::default());
        let peer_id = peer.id;
        project.scene.entities = vec![actor, peer];
        project.scripts.insert(path.into(), r#"
use mir_script::prelude::*;

const PEER: EntityId = EntityId(0xa2);
const ROTATION: [f32; 4] = [0.0, 0.6, 0.0, 0.8];

fn check(ok: bool) {
    if !ok {
        core::hint::black_box(None::<u8>).unwrap();
    }
}

pub fn on_fixed_update(game: &mut Game) {
    let me = game.entity();
    if game.tick() == 1 {
        let mut outer = game.query("Data");
        check(outer.next() == Some(me));
        check(game.query("Marker").next() == Some(PEER));
        check(outer.next().is_none());
        check(game.query("Data").count() == 2);
        let offset = game.field_vec2(me, "Data", "offset").unwrap();
        let tint = game.field_color(me, "Data", "tint").unwrap();
        let image = game.field_asset(me, "Data", "image");
        check(image == Some(AssetId(0xa5)));
        game.set_field_vec2(PEER, "Data", "offset", [offset[0] + 1.0, offset[1]]);
        game.set_field_color(PEER, "Data", "tint", tint);
        game.set_field_text(PEER, "Data", "label", "준비");
        game.set_field_entity(PEER, "Data", "target", Some(me));
        game.set_field_asset(PEER, "Data", "image", image);
        game.set_field_len(PEER, "Data", "weights", 2);
        game.set_field_number_at(PEER, "Data", "weights", 1, 7.0);
        game.set_rotation_quat(PEER, ROTATION);
    } else {
        check(game.field_vec2(PEER, "Data", "offset") == Some([3.0, -3.0]));
        check(game.field_color(PEER, "Data", "tint") == Some([1.0, 0.5, 0.25, 1.0]));
        check(game.field_text(PEER, "Data", "label").unwrap().as_str() == "준비");
        check(game.field_entity(PEER, "Data", "target") == Some(me));
        check(game.field_asset(PEER, "Data", "image") == Some(AssetId(0xa5)));
        check(game.field_number_at(PEER, "Data", "weights", 1) == Some(7.0));
        for (actual, expected) in game.rotation_quat_of(PEER).unwrap().into_iter().zip(ROTATION) {
            check((actual - expected).abs() < 0.00001);
        }
    }
}
"#.into());
        prepare(&mut project).unwrap();
        let mut runtime = Runtime::new(&project).unwrap();
        for _ in 0..2 {
            runtime.step_frame(1. / 60., &InputFrame::default());
        }
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
        let snapshot = runtime.snapshot();
        let peer = snapshot.entities.iter().find(|entity| entity.id == peer_id).unwrap();
        assert_eq!(peer.components["Data"]["weights"], json!([0.0, 7.0]));
        compare_web_frames(&project, 2);
    }
}
