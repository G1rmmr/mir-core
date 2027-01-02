//! Drive the `mir` executable the way a user without the editor would.
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

fn mir(args: &[&std::ffi::OsStr]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_mir"))
        .args(args)
        .output()
        .expect("run mir")
}

fn ok(args: &[&std::ffi::OsStr]) -> String {
    let output = mir(args);
    assert!(
        output.status.success(),
        "mir {args:?} failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn os(text: &str) -> &std::ffi::OsStr {
    text.as_ref()
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn example(name: &str, into: &Path) -> PathBuf {
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples")
        .join(name);
    let root = into.join(name);
    copy_tree(&source, &root);
    root
}

fn hash(stdout: &str) -> String {
    stdout.rsplit("state ").next().unwrap().trim().to_owned()
}

#[test]
fn replay_and_headless_warn_once_per_undeclared_name_and_keep_the_expected_hash() {
    use mir_engine::Project;
    use mir_project::project::ProjectSession;
    use serde_json::json;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("Controls");
    let mut project = Project::new("Controls".into(), "platformer-2d").unwrap();
    project.settings.bindings.add("charge_i3").unwrap();
    let index = project
        .settings
        .bindings
        .custom_actions()
        .position(|n| n == "charge_i3")
        .unwrap();
    drop(ProjectSession::create(&root, project).unwrap());
    let trace = temp.path().join("inputs.json");
    let path = root.as_os_str();
    let file = trace.as_os_str();
    let replay = [os("replay"), path, file, os("--ticks"), os("11")];
    let headless = [
        os("run"),
        path,
        os("--headless"),
        os("--inputs"),
        file,
        os("--ticks"),
        os("11"),
    ];
    let mut legacy = json!([
        {"ticks": 2, "move_x": 1, "move_y": 0, "jump": false, "actions": ["charge_i3"]},
        {"ticks": 1, "move_x": 0, "move_y": 0, "jump": false}
    ]);
    fs::write(&trace, legacy.to_string()).unwrap();
    let clean = mir(&replay);
    assert!(clean.status.success(), "{clean:?}");
    assert!(clean.stderr.is_empty());
    let expected = hash(&String::from_utf8(clean.stdout).unwrap());
    assert_eq!(expected.len(), 64);

    // Four passes over the first segment must not repeat either warning.
    legacy[0]["actions"] = json!(["charge_i3", "typo_i3", "typo_i3"]);
    legacy[1]["actions"] = json!(["typo_i3", "jump"]);
    fs::write(&trace, legacy.to_string()).unwrap();
    for args in [replay.as_slice(), headless.as_slice()] {
        let result = mir(args);
        assert!(result.status.success(), "{result:?}");
        assert_eq!(hash(&String::from_utf8(result.stdout).unwrap()), expected);
        let warnings = String::from_utf8(result.stderr).unwrap();
        assert_eq!(warnings.lines().count(), 2, "{warnings}");
        assert!(warnings.contains("segment 1 ignored undeclared action \"typo_i3\""));
        assert!(warnings.contains("segment 2 ignored undeclared action \"jump\""));
        assert!(!warnings.contains("charge_i3"));
    }

    let v2 = json!({"version": 2, "segments": [
        {"ticks": 2, "frame": {"move_x": 1, "actions": 1u64 << index}},
        {"ticks": 1, "frame": {}}
    ]});
    fs::write(&trace, v2.to_string()).unwrap();
    let mut checked = replay.to_vec();
    checked.extend([os("--expect"), os(&expected)]);
    assert_eq!(hash(&ok(&checked)), expected);
    assert_eq!(hash(&ok(&headless)), expected);
}

#[test]
fn new_check_build_and_headless_run_a_fresh_project() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("Lantern Path");
    let created = ok(&[os("new"), root.as_os_str()]);
    assert!(created.contains("Lantern Path"), "{created}");
    assert!(root.join("mir.project.toml").is_file());
    assert!(mir(&[os("new"), root.as_os_str()]).status.code() == Some(1));

    assert!(ok(&[os("check"), root.as_os_str()]).contains("no problems"));
    let game = temp.path().join("out/game.json");
    ok(&[os("build"), root.as_os_str(), os("-o"), game.as_os_str()]);
    let package = mir_engine::package::GamePackage::from_json(&fs::read(&game).unwrap()).unwrap();
    package.validate().unwrap();
    assert_eq!(package.project.name, "Lantern Path");

    let from_project = hash(&ok(&[
        os("run"),
        root.as_os_str(),
        os("--headless"),
        os("--ticks"),
        os("120"),
    ]));
    let from_package = hash(&ok(&[
        os("run"),
        game.as_os_str(),
        os("--headless"),
        os("--ticks"),
        os("120"),
    ]));
    assert_eq!(from_project.len(), 64);
    assert_eq!(from_project, from_package);
}

#[test]
fn starter_2d_packages_only_effects_and_files_selected_by_the_author() {
    use mir_editor_core::{Edit, Transaction};
    use mir_engine::{
        authoring::Material2D,
        material::{MaterialProgram, PostEffect},
        package::GamePackage,
    };
    use mir_project::{assets::stage_texture, project::ProjectSession};

    const PNG: &[u8] = include_bytes!("../../../crates/mir-engine/tests/fixtures/sprite.png");
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("Starter Effects");
    let output = temp.path().join("game.json");
    ok(&[
        os("new"),
        root.as_os_str(),
        os("--template"),
        os("starter-2d"),
    ]);
    let build = || {
        ok(&[os("build"), root.as_os_str(), os("-o"), output.as_os_str()]);
        let game = GamePackage::from_json(&fs::read(&output).unwrap()).unwrap();
        game.validate().unwrap();
        game
    };
    let base = build();
    assert!(base.project.settings.two_dimensional);
    assert!(base.project.scene.graphics.disabled());
    assert!(base.project.scene.post_process.is_empty());
    assert!(base.project.textures.is_empty() && base.textures.is_empty());
    assert!(!root.join("assets/.mir-textures").exists());
    assert!(base.project.scene.entities.iter().all(|entity| {
        entity
            .visual
            .as_ref()
            .is_some_and(|visual| visual.material_program.is_none() && visual.material.is_none())
    }));

    let save = |mut session: ProjectSession, operations| {
        let mut editor = session.editor.clone();
        editor
            .apply(&Transaction {
                request_id: uuid::Uuid::new_v4(),
                project_id: editor.project.id,
                base_revision: editor.revision,
                label: "Change starter effects".into(),
                operations,
            })
            .unwrap();
        session.commit_editor(editor).unwrap();
        session.save().unwrap();
    };
    let session = ProjectSession::open(&root).unwrap();
    let (id, texture) = stage_texture(&session, "Effect.png", PNG).unwrap();
    let stored = root.join(texture.path());
    let scene = session.editor.project.scene.clone();
    let mut entity = scene.entities[0].clone();
    let visual = entity.visual.as_mut().unwrap();
    visual.material = Some(Material2D {
        extra_texture: Some(id),
        ..Default::default()
    });
    visual.material_program = Some(MaterialProgram::WgslV2 {
        source: "fn user_material_v2(rgba: vec4<f32>, uv: vec2<f32>, time: f32, parameters: vec4<f32>, extra: vec4<f32>) -> vec4<f32> { return vec4<f32>(extra.rgb, rgba.a); }".into(),
    });
    save(
        session,
        vec![
            Edit::RegisterTexture {
                id,
                texture: texture.clone(),
            },
            Edit::Update { entity },
            Edit::SetSceneProduction {
                scene: scene.id,
                post_process: vec![PostEffect::Vignette],
                audio_mix: scene.audio_mix.clone(),
            },
        ],
    );
    let active = build();
    assert_eq!(active.project.scene.post_process, [PostEffect::Vignette]);
    assert_eq!(active.project.textures.len(), 1);
    assert_eq!(active.texture_bytes(id).unwrap(), PNG);

    save(
        ProjectSession::open(&root).unwrap(),
        vec![
            Edit::Update {
                entity: scene.entities[0].clone(),
            },
            Edit::SetSceneProduction {
                scene: scene.id,
                post_process: vec![],
                audio_mix: scene.audio_mix,
            },
        ],
    );
    let reopened = ProjectSession::open(&root).unwrap();
    assert_eq!(reopened.editor.project.textures[&id], texture);
    assert_eq!(fs::read(&stored).unwrap(), PNG);
    drop(reopened);
    let pruned = build();
    assert_eq!(pruned.project, base.project);
    assert!(pruned.textures.is_empty() && pruned.texture_bytes(id).is_err());
}

#[test]
fn all_new_authoring_templates_default_to_physics_v2_and_round_trip() {
    use mir_engine::{package::GamePackage, runtime::checkpoint::game_id, PhysicsVersion};
    use mir_project::project::ProjectSession;

    let temp = tempfile::tempdir().unwrap();
    for template in ["empty", "starter-2d", "platformer-2d", "scene-flow-2d"] {
        let root = temp.path().join(template);
        let path = root.as_os_str();
        ok(&[os("new"), path, os("--template"), os(template)]);
        assert_eq!(ok(&[os("physics"), path]).trim(), "v2");
        let session = ProjectSession::open(&root).unwrap();
        let project = &session.editor.project;
        assert_eq!(project.settings.physics.version, PhysicsVersion::V2);
        assert!(std::iter::once(&project.scene)
            .chain(&project.flow.scenes)
            .all(|scene| !scene.rapier_props && !scene.rapier_player_push));
        let expected = game_id(project).unwrap();
        drop(session);
        let reopened = ProjectSession::open(&root).unwrap();
        assert_eq!(game_id(&reopened.editor.project).unwrap(), expected);
        drop(reopened);

        let package_path = temp.path().join(format!("{template}.json"));
        ok(&[os("build"), path, os("-o"), package_path.as_os_str()]);
        let package = GamePackage::from_json(&fs::read(&package_path).unwrap()).unwrap();
        assert_eq!(package.project.settings.physics.version, PhysicsVersion::V2);
        let project_hash = hash(&ok(&[os("run"), path, os("--headless"), os("--ticks"), os("120")]));
        let package_hash = hash(&ok(&[
            os("run"), package_path.as_os_str(), os("--headless"), os("--ticks"), os("120"),
        ]));
        assert_eq!(project_hash, package_hash, "{template}");
    }
}

#[test]
fn physics_changes_gravity_and_version_atomically() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("Gravity");
    let path = root.as_os_str();
    ok(&[os("new"), path, os("--template"), os("empty")]);
    let version = || ok(&[os("physics"), path]).trim().to_owned();
    let gravity = || {
        ok(&[os("physics"), path, os("--show-gravity")])
            .trim()
            .to_owned()
    };
    let refused = |output: Output| {
        let error = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{error}");
        assert!(error.to_lowercase().contains("gravity"), "{error}");
    };
    // New authored projects use v2; switching back to v1 still works.
    assert_eq!(version(), "v2");
    assert_eq!(gravity(), "0,-9.8");
    ok(&[os("physics"), path, os("v1")]);
    assert_eq!(version(), "v1");
    for invalid in ["1", "1,2,3", "0,NaN", "1001,0"] {
        refused(mir(&[
            os("physics"),
            path,
            os("v2"),
            os("--gravity"),
            os(invalid),
        ]));
    }
    refused(mir(&[os("physics"), path, os("--gravity"), os("1,0")]));
    assert_eq!(version(), "v1");
    assert_eq!(gravity(), "0,-9.8");

    ok(&[os("physics"), path, os("v2"), os("--gravity"), os("-2,4.5")]);
    refused(mir(&[os("physics"), path, os("v1")]));
    assert_eq!(version(), "v2");
    assert_eq!(gravity(), "-2,4.5");
    ok(&[os("physics"), path, os("v1"), os("--gravity"), os("0,-9.8")]);
    assert_eq!(version(), "v1");
    assert_eq!(gravity(), "0,-9.8");
}

#[test]
fn replay_hash_matches_the_exported_package_in_the_player_runtime_and_is_checked() {
    let temp = tempfile::tempdir().unwrap();
    let root = example("pressure-plate-room", temp.path());
    let replay = root.join("replay.json");
    let stdout = ok(&[os("replay"), root.as_os_str(), replay.as_os_str()]);
    let cli = hash(&stdout);

    // mir-player --profile-inputs steps the exported package from its start scene.
    let session = mir_project::project::ProjectSession::open(&root).unwrap();
    let (game, _) = mir_project::compiler::PackagePlan::new(
        &session.editor.project,
        mir_project::compiler::Entry::Export,
    )
    .unwrap()
    .build(&session.root)
    .unwrap();
    drop(session);
    let inputs =
        mir_engine::runtime::exposure_trace::read_inputs(fs::File::open(&replay).unwrap()).unwrap();
    let mut runtime = mir_engine::runtime::Runtime::new(&game.project).unwrap();
    for tick in 0..inputs.len() {
        mir_engine::runtime::exposure_trace::step(&mut runtime, &inputs, tick);
    }
    assert_eq!(
        cli,
        mir_engine::runtime::checkpoint::state_hash(&runtime).unwrap()
    );

    ok(&[
        os("replay"),
        root.as_os_str(),
        replay.as_os_str(),
        os("--expect"),
        os(&cli),
    ]);
    let wrong = mir(&[
        os("replay"),
        root.as_os_str(),
        replay.as_os_str(),
        os("--expect"),
        os(&"0".repeat(64)),
    ]);
    assert!(!wrong.status.success());
    assert!(String::from_utf8_lossy(&wrong.stderr).contains("State hash mismatch"));
    // Hexadecimal digits match in either case; anything but 64 of them is rejected.
    ok(&[
        os("replay"),
        root.as_os_str(),
        replay.as_os_str(),
        os("--expect"),
        os(&cli.to_ascii_uppercase()),
    ]);
    for malformed in ["00", "ZZ", &format!("{}g", &cli[1..])] {
        let output = mir(&[
            os("replay"),
            root.as_os_str(),
            replay.as_os_str(),
            os("--expect"),
            os(malformed),
        ]);
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("64 hexadecimal digits"), "{stderr}");
        // The message quotes the value as the user typed it.
        assert!(stderr.contains(&format!("got {malformed}")), "{stderr}");
    }
}

/// Create a project whose only script does not parse, so it opens but fails to build.
fn broken_project(root: &Path) {
    ok(&[os("new"), root.as_os_str(), os("--template"), os("empty")]);
    {
        let mut session = mir_project::project::ProjectSession::open(&root).unwrap();
        let mut next = session.editor.clone();
        let mut project = next.project.clone();
        project
            .scripts
            .insert("scripts/broken.rs".into(), "fn on_update( {".into());
        let mut entity = mir_engine::Entity::empty("Broken", [0.; 3]);
        entity.script = Some("scripts/broken.rs".into());
        project.scene.entities.push(entity);
        next.record_file_edit(uuid_like(), project).unwrap();
        session.commit_editor(next).unwrap();
        session.save().unwrap();
    }
}

#[test]
fn check_reports_script_errors_with_a_failing_exit_code() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("broken");
    broken_project(&root);
    let output = mir(&[os("check"), root.as_os_str()]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("scripts/broken.rs"), "{stderr}");
    assert!(stderr.contains("problem(s) found"), "{stderr}");
}

fn uuid_like() -> uuid::Uuid {
    uuid::Uuid::from_u128(0x6d69_722d_636c_692d_7465_7374_0000_0001)
}

#[test]
fn preview_never_publishes_until_both_spawn_risks_are_resolved() {
    use mir_mcp_core::tools::execute;
    use mir_engine::{
        Entity, Project,
        direction::{Action, Cue, Sequence, Trigger},
        gameplay::Command as Gameplay,
        package::GamePackage,
    };
    use mir_project::project::ProjectSession;
    use uuid::Uuid;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("Shots");
    let mut project = Project::new("Shots".into(), "empty").unwrap();
    project.settings.two_dimensional = true;
    drop(ProjectSession::create(&root, project.clone()).unwrap());
    let build = [os("build"), root.as_os_str(), os("--report"), os("--json")];
    ok(&build);
    let output = root.join(".mir/export/game.json");
    let prior = fs::read(&output).unwrap();
    let site = temp.path().join("site");
    let runtime = temp.path().join("runtime");
    fs::create_dir(&runtime).unwrap();
    fs::write(runtime.join("mir_web_runtime.js"), b"export default 0;").unwrap();
    fs::write(runtime.join("mir_web_runtime_bg.wasm"), b"\0asm\x01\0\0\0").unwrap();
    let export = [
        os("export"),
        root.as_os_str(),
        os("--target"),
        os("web"),
        os("--runtime"),
        runtime.as_os_str(),
        os("-o"),
        site.as_os_str(),
    ];

    for name in ["Primary", "Secondary"] {
        let mut shot = Entity::sprite(name, [0.; 3], [1.; 3], [1.; 4]);
        shot.gameplay.spawn_capacity = 1;
        let command = Gameplay::Spawn {
            prototype: shot.id,
            offset: [0.; 2],
            velocity: [1.; 2],
        };
        project.scene.entities.push(shot);
        project.scene.sequences.push(Sequence {
            id: Uuid::new_v4(),
            name: name.into(),
            trigger: Trigger::ActionPressed {
                action: "jump".into(),
            },
            repeat: true,
            condition: None,
            clock: Default::default(),
            timing_constraints: vec![],
            cues: vec![Cue {
                id: Uuid::new_v4(),
                tick: 0,
                action: Action::Gameplay { command },
            }],
        });
    }
    for remaining in [2, 1, 0] {
        if remaining < 2 {
            project.scene.sequences[remaining].repeat = false;
        }
        {
            let mut session = ProjectSession::open(&root).unwrap();
            let mut next = session.editor.clone();
            next.record_file_edit(Uuid::new_v4(), project.clone())
                .unwrap();
            session.commit_editor(next).unwrap();
            session.save().unwrap();
        }
        let run = ok(&[
            os("run"),
            root.as_os_str(),
            os("--headless"),
            os("--ticks"),
            os("3"),
        ]);
        assert!(run.contains("3 ticks"), "{run}");
        assert_eq!(fs::read(&output).unwrap(), prior);
        let mcp_site = temp.path().join("mcp-site");
        let mut session = ProjectSession::open(&root).unwrap();
        let mcp_build = execute(&mut session, "build", serde_json::json!({})).map(|o| o.value);
        let mcp_export = execute(
            &mut session,
            "export",
            serde_json::json!({"target":"web", "output":mcp_site, "runtime":runtime}),
        ).map(|o| o.value);
        drop(session);
        if remaining == 0 {
            mcp_build.unwrap();
            mcp_export.unwrap();
            let published = GamePackage::from_json(&fs::read(&output).unwrap()).unwrap();
            mir_engine::spawn_analysis::check_repack(&published).unwrap();
            let web = GamePackage::from_json(&fs::read(mcp_site.join("game.json")).unwrap()).unwrap();
            assert_eq!(web.project.scene.sequences, project.scene.sequences);
            ok(&build);
            ok(&export);
            break;
        }
        let expected = format!("risks={remaining} ");
        for error in [mcp_build.unwrap_err(), mcp_export.unwrap_err()] {
            assert!(error.contains(&expected), "{error}");
        }
        assert!(!mcp_site.exists());
        assert_eq!(fs::read(&output).unwrap(), prior);
        let result = mir(&build);
        assert!(!result.status.success());
        let report: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(report["ok"], false);
        assert!(
            report["error"].as_str().unwrap().contains(&expected),
            "{report}"
        );
        let web = mir(&export);
        assert!(!web.status.success());
        let error = String::from_utf8_lossy(&web.stderr);
        assert!(error.contains(&expected), "{error}");
        assert!(!site.exists());
        assert_eq!(fs::read(&output).unwrap(), prior);
    }
    let game = GamePackage::from_json(&fs::read(output).unwrap()).unwrap();
    mir_engine::spawn_analysis::check_repack(&game).unwrap();
    let web = GamePackage::from_json(&fs::read(site.join("game.json")).unwrap()).unwrap();
    for package in [game, web] {
        assert_eq!(package.project.scene.sequences, project.scene.sequences);
    }
}

#[test]
fn web_and_linux_exports_write_the_public_shell_and_bundle() {
    let temp = tempfile::tempdir().unwrap();
    let root = example("pressure-plate-room", temp.path());

    let runtime = temp.path().join("runtime");
    fs::create_dir(&runtime).unwrap();
    fs::write(
        runtime.join("mir_web_runtime.js"),
        b"export default function init() {}",
    )
    .unwrap();
    fs::write(runtime.join("mir_web_runtime_bg.wasm"), b"\0asm\x01\0\0\0").unwrap();
    let web = temp.path().join("web");
    ok(&[
        os("export"),
        root.as_os_str(),
        os("--target"),
        os("web"),
        os("-o"),
        web.as_os_str(),
        os("--runtime"),
        runtime.as_os_str(),
    ]);
    for file in [
        "index.html",
        "preview.js",
        "preview.css",
        "runtime-worker.js",
        "game.json",
        "wasm/mir_web_runtime_bg.wasm",
    ] {
        assert!(web.join(file).is_file(), "missing {file}");
    }
    assert_notices(&fs::read(web.join("THIRD-PARTY-NOTICES.txt")).unwrap());
    let shell = Path::new(env!("CARGO_MANIFEST_DIR")).join("../mir-web-runtime/web");
    assert_eq!(
        fs::read(web.join("index.html")).unwrap(),
        fs::read(shell.join("preview.html")).unwrap()
    );

    // A Linux player template is an x86-64 ELF executable carrying the bundle capability marker.
    let mut template = vec![0; 64];
    template[..6].copy_from_slice(b"\x7fELF\x02\x01");
    template[16] = 3;
    template[18] = 62;
    template.extend_from_slice(mir_engine::package::NATIVE_BUNDLE_CAPABILITY.as_bytes());
    template.extend_from_slice(mir_engine::package::PLAYER_PACKAGE_V4.as_bytes());
    // Old templates must reject the new default; add the v2 marker before testing optional features.
    let template_path = temp.path().join("mir-player-linux-x64");
    fs::write(&template_path, &template).unwrap();
    let plain = temp.path().join("plain");
    ok(&[os("new"), plain.as_os_str(), os("--template"), os("empty")]);
    let old = mir(&[
        os("export"),
        plain.as_os_str(),
        os("--target"),
        os("linux"),
        os("-o"),
        temp.path().join("old-template").as_os_str(),
        os("--template"),
        template_path.as_os_str(),
    ]);
    assert!(!old.status.success());
    assert!(String::from_utf8_lossy(&old.stderr).contains("Rebuild the player template"));
    template.extend_from_slice(mir_engine::package::PLAYER_PHYSICS_V2.as_bytes());
    fs::write(&template_path, &template).unwrap();
    let refused_dir = temp.path().join("refused");
    let refused = mir(&[
        os("export"),
        root.as_os_str(),
        os("--target"),
        os("linux"),
        os("-o"),
        refused_dir.as_os_str(),
        os("--template"),
        template_path.as_os_str(),
    ]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("Rebuild the player template"));
    assert!(
        !refused_dir.exists(),
        "a refused export leaves no folder behind"
    );
    let out = temp.path().join("linux");
    let stdout = ok(&[
        os("export"),
        plain.as_os_str(),
        os("--target"),
        os("linux"),
        os("-o"),
        out.as_os_str(),
        os("--template"),
        template_path.as_os_str(),
    ]);
    let archive = fs::read_dir(&out).unwrap().next().unwrap().unwrap().path();
    assert!(
        archive.to_string_lossy().ends_with("-linux-x64.tar"),
        "{stdout}"
    );
    // The archive is an uncompressed tar, so entry names and contents appear verbatim.
    let bytes = fs::read(&archive).unwrap();
    assert!(contains(&bytes, b"Game/THIRD-PARTY-NOTICES.txt"));
    assert_notices(&bytes);

    // The installed SDK finds a player adjacent to the CLI. Isolate the
    // executable to test the genuinely missing-template path on every OS.
    let isolated = temp.path().join(Path::new(env!("CARGO_BIN_EXE_mir")).file_name().unwrap());
    fs::copy(env!("CARGO_BIN_EXE_mir"), &isolated).unwrap();
    let missing = Command::new(&isolated)
        .args([
            os("export"),
            plain.as_os_str(),
            os("--target"),
            os("linux"),
            os("-o"),
            out.as_os_str(),
        ])
        .env_remove("MIR_PLAYER_TEMPLATE")
        .output()
        .unwrap();
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("--template"));
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// The notices name MIR Engine and carry the entries of crates every player links.
fn assert_notices(bytes: &[u8]) {
    assert!(contains(
        bytes,
        b"MIR Engine is licensed under the MIT License"
    ));
    for entry in [
        &b"\nwgpu 24.0.5 \xe2\x80\x94 MIT OR Apache-2.0"[..],
        b"\nrapier2d 0.36.1 \xe2\x80\x94 Apache-2.0",
    ] {
        assert!(contains(bytes, entry), "{}", String::from_utf8_lossy(entry));
    }
    assert!(contains(bytes, b"Apache License"));
}

#[test]
fn windows_and_macos_exports_carry_third_party_notices() {
    let temp = tempfile::tempdir().unwrap();
    let plain = temp.path().join("plain");
    ok(&[os("new"), plain.as_os_str(), os("--template"), os("empty")]);

    // A Windows player template is a PE image; the notices go beside the executable.
    let mut windows = vec![0; 256];
    windows[..2].copy_from_slice(b"MZ");
    windows[60..64].copy_from_slice(&128u32.to_le_bytes());
    windows[128..132].copy_from_slice(b"PE\0\0");
    windows.extend_from_slice(mir_engine::package::PLAYER_PACKAGE_V4.as_bytes());
    windows.extend_from_slice(mir_engine::package::PLAYER_PHYSICS_V2.as_bytes());
    let template = temp.path().join("mir-player.exe");
    fs::write(&template, &windows).unwrap();
    let out = temp.path().join("windows");
    let stdout = ok(&[
        os("export"),
        plain.as_os_str(),
        os("--target"),
        os("windows"),
        os("-o"),
        out.as_os_str(),
        os("--template"),
        template.as_os_str(),
    ]);
    let exe = fs::read_dir(&out)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "exe"))
        .unwrap_or_else(|| panic!("no executable: {stdout}"));
    assert_notices(&fs::read(exe.with_file_name("THIRD-PARTY-NOTICES.txt")).unwrap());

    // A macOS player template is an arm64 Mach-O executable with the bundle capability.
    let mut mac = vec![0; 64];
    mac[..8].copy_from_slice(&[0xcf, 0xfa, 0xed, 0xfe, 12, 0, 0, 1]);
    mac[12] = 2;
    mac.extend_from_slice(mir_engine::package::NATIVE_BUNDLE_CAPABILITY.as_bytes());
    mac.extend_from_slice(mir_engine::package::PLAYER_PACKAGE_V4.as_bytes());
    mac.extend_from_slice(mir_engine::package::PLAYER_PHYSICS_V2.as_bytes());
    let template = temp.path().join("mir-player-macos-arm64");
    fs::write(&template, &mac).unwrap();
    let out = temp.path().join("macos");
    ok(&[
        os("export"),
        plain.as_os_str(),
        os("--target"),
        os("macos"),
        os("-o"),
        out.as_os_str(),
        os("--template"),
        template.as_os_str(),
    ]);
    let archive = fs::read_dir(&out).unwrap().next().unwrap().unwrap().path();
    assert!(archive.to_string_lossy().ends_with("-macos-arm64.tar"));
    let bytes = fs::read(&archive).unwrap();
    assert!(contains(
        &bytes,
        b"Game.app/Contents/Resources/THIRD-PARTY-NOTICES.txt"
    ));
    assert_notices(&bytes);
}

#[test]
fn new_accepts_an_empty_folder_and_run_validates_options_before_building() {
    let temp = tempfile::tempdir().unwrap();
    let empty = temp.path().join("empty");
    fs::create_dir(&empty).unwrap();
    ok(&[os("new"), empty.as_os_str(), os("--template"), os("empty")]);
    assert!(empty.join("mir.project.toml").is_file());

    for bad in [
        vec![os("run"), empty.as_os_str(), os("--ticks"), os("10")],
        vec![
            os("run"),
            empty.as_os_str(),
            os("--frames"),
            os("20000"),
            os("--player"),
            os("/bin/true"),
        ],
        vec![
            os("run"),
            empty.as_os_str(),
            os("--headless"),
            os("--frames"),
            os("10"),
        ],
    ] {
        let output = mir(&bad);
        assert!(!output.status.success(), "{bad:?}");
    }
    assert!(
        !empty.join(".mir/export/game.json").exists(),
        "invalid options must not build"
    );
}

#[cfg(unix)]
#[test]
fn new_through_a_symlink_creates_the_project_in_the_linked_folder() {
    let temp = tempfile::tempdir().unwrap();
    let target = temp.path().join("target");
    let link = temp.path().join("link");
    fs::create_dir(&target).unwrap();
    std::os::unix::fs::symlink(&target, &link).unwrap();
    ok(&[os("new"), link.as_os_str(), os("--template"), os("empty")]);
    assert!(target.join("mir.project.toml").is_file());
    assert!(link.join("mir.project.toml").is_file());
}

#[test]
fn failed_build_and_export_remove_the_folders_they_created() {
    let temp = tempfile::tempdir().unwrap();
    let broken = temp.path().join("broken");
    broken_project(&broken);
    let output_root = temp.path().join("out");
    let game = output_root.join("sub/game.json");
    let output = mir(&[os("build"), broken.as_os_str(), os("-o"), game.as_os_str()]);
    assert!(!output.status.success());
    assert!(!output_root.exists(), "build left {}", output_root.display());

    let root = temp.path().join("game");
    ok(&[os("new"), root.as_os_str(), os("--template"), os("empty")]);
    let template = temp.path().join("not-a-player");
    fs::write(&template, "x").unwrap();
    let nested = temp.path().join("a");
    let output = mir(&[
        os("export"),
        root.as_os_str(),
        os("--target"),
        os("macos"),
        os("-o"),
        nested.join("b/c").as_os_str(),
        os("--template"),
        template.as_os_str(),
    ]);
    assert!(!output.status.success());
    assert!(!nested.exists(), "export left {}", nested.display());
}

/// An output path that walks through a missing folder and back out with `..` only removes
/// the folders the failed command created, never a folder that was already there.
#[cfg(unix)]
#[test]
fn failed_build_through_dot_dot_keeps_folders_that_already_existed() {
    let temp = tempfile::tempdir().unwrap();
    let broken = temp.path().join("broken");
    broken_project(&broken);
    let existing = temp.path().join("existing-empty");
    fs::create_dir(&existing).unwrap();
    let game = temp.path().join("missing/../existing-empty/sub/game.json");
    let output = mir(&[os("build"), broken.as_os_str(), os("-o"), game.as_os_str()]);
    assert!(!output.status.success());
    assert!(existing.is_dir(), "build removed the existing folder");
    assert!(!existing.join("sub").exists(), "build left existing-empty/sub");
    assert!(!temp.path().join("missing").exists(), "build left missing");
}

/// A folder name that cannot be a game name points at --name instead of failing silently.
#[test]
fn new_with_an_unusable_folder_name_suggests_name() {
    let temp = tempfile::tempdir().unwrap();
    let folder = temp.path().join("n".repeat(200));
    let output = mir(&[os("new"), folder.as_os_str()]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--name"), "{stderr}");
    assert!(!folder.exists(), "new left {}", folder.display());
    let named = mir(&[os("new"), folder.as_os_str(), os("--name"), os("Game")]);
    assert!(named.status.success(), "{}", String::from_utf8_lossy(&named.stderr));
}

#[test]
fn empty_paths_are_rejected_before_anything_runs() {
    let temp = tempfile::tempdir().unwrap();
    for args in [
        vec![os("new"), os("")],
        vec![os("check"), os("")],
        vec![os("build"), temp.path().as_os_str(), os("-o"), os("")],
        vec![os("run"), temp.path().as_os_str(), os("--inputs"), os("")],
    ] {
        let output = mir(&args);
        assert!(!output.status.success(), "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("Empty path argument") || stderr.contains("needs a value"),
            "{args:?}: {stderr}"
        );
    }
}

/// Without --frames, the window plays the whole input trace: the player stops after the
/// trace's fixed ticks, whatever the display refresh rate.
#[cfg(unix)]
#[test]
fn run_with_inputs_asks_the_player_for_the_trace_length_in_ticks() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let root = example("pressure-plate-room", temp.path());
    let replay = root.join("replay.json");
    let ticks = ok(&[os("replay"), root.as_os_str(), replay.as_os_str()]);
    let ticks = ticks.split(' ').next().unwrap().to_owned();
    let argv = temp.path().join("argv.txt");
    let player = temp.path().join("player.sh");
    fs::write(
        &player,
        format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n", argv.display()),
    )
    .unwrap();
    fs::set_permissions(&player, fs::Permissions::from_mode(0o755)).unwrap();
    ok(&[
        os("run"),
        root.as_os_str(),
        os("--inputs"),
        replay.as_os_str(),
        os("--player"),
        player.as_os_str(),
    ]);
    let argv = fs::read_to_string(&argv).unwrap();
    let argv: Vec<_> = argv.lines().collect();
    let after = |flag: &str| {
        let index = argv.iter().position(|arg| *arg == flag).unwrap();
        argv[index + 1]
    };
    assert_eq!(after("--replay-ticks"), ticks);
    // The tick count ends the run; a frame bound would depend on the display refresh rate.
    assert!(!argv.contains(&"--frames"), "{argv:?}");
}

#[test]
fn usage_errors_do_not_touch_the_project() {
    let temp = tempfile::tempdir().unwrap();
    let not_project = temp.path().join("plain");
    fs::create_dir(&not_project).unwrap();
    let output = mir(&[os("check"), not_project.as_os_str()]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("mir.project.toml"));
    assert!(fs::read_dir(&not_project).unwrap().next().is_none());
    assert!(!mir(&[os("frobnicate")]).status.success());
    assert!(!mir(&[os("build"), os("--bogus")]).status.success());
    assert!(ok(&[os("--version")]).starts_with("mir "));
}

/// The game ID and the replay state hash of every example stay the same when the saved
/// format changes, so checkpoints and replays recorded by earlier builds still match.
#[test]
fn examples_keep_their_game_ids_and_replay_hashes() {
    let temp = tempfile::tempdir().unwrap();
    let mut seen = Vec::new();
    for (name, inputs) in [
        ("pressure-plate-room", "replay.json"),
        ("pressure-plate-room-network", "seat-0.json"),
        ("ashwater-spillway", "replay.json"),
        ("nightwatch-harbour", "profile-inputs.json"),
    ] {
        let root = example(name, temp.path());
        let session = mir_project::project::ProjectSession::open(&root).unwrap();
        let (game, _) = mir_project::compiler::PackagePlan::new(
            &session.editor.project,
            mir_project::compiler::Entry::Export,
        )
        .unwrap()
        .build(&session.root)
        .unwrap();
        drop(session);
        let inputs = mir_engine::runtime::exposure_trace::read_inputs(
            fs::File::open(root.join(inputs)).unwrap(),
        )
        .unwrap();
        let mut runtime = mir_engine::runtime::Runtime::new(&game.project).unwrap();
        for tick in 0..inputs.len() {
            mir_engine::runtime::exposure_trace::step(&mut runtime, &inputs, tick);
        }
        seen.push((
            name,
            mir_engine::runtime::checkpoint::game_id(&game.project).unwrap(),
            mir_engine::runtime::checkpoint::state_hash(&runtime).unwrap(),
        ));
    }
    // Recorded with schema version 1, before the standard components moved.
    let expected = [
        (
            "pressure-plate-room",
            "4b792941a707d07d0f3c76504846de75a203f2409ac3667c21ab2314176dcb56",
            "bb77f443bf4c8b8c60022784f7e9527ec8293ef97708320166151c3182ebb204",
        ),
        (
            "pressure-plate-room-network",
            "3cd2cdb6bfa479d18e272122a18bec4983713758cee5c589d16b1ab4ca1d1e25",
            "dd9b769048c99aa47a6bbdd5344cf3f3063ec841409e394ca16168b958ed94f8",
        ),
        (
            "ashwater-spillway",
            "0f2b44ca9fb22a314a49310f56c636e9e6783a971414fc685fbc0cb729c053b5",
            "f801301dc6c7263e05eeac9de1aaaa376b67b2455b3994453980182302a093d0",
        ),
        (
            "nightwatch-harbour",
            "1ff704df22cf7c6924e771dab7c6223799e49e89c3b81224fee4ce117b0107fd",
            "f8e49c288fd1f156594bb608569fa5a9c0146b71d50b5e188c10bd596d3d910a",
        ),
    ];
    let seen: Vec<_> = seen
        .iter()
        .map(|(n, g, s)| (*n, g.as_str(), s.as_str()))
        .collect();
    assert_eq!(seen, expected);
}

#[test]
#[ignore = "requires rustc with the wasm32-unknown-unknown target"]
fn top_down_shooter_editor_play_and_player_hashes_match() {
    use mir_engine::runtime::{Runtime, checkpoint::state_hash, events::Event, exposure_trace};
    let temp = tempfile::tempdir().unwrap();
    let root = example("top-down-shooter", temp.path());
    let session = mir_project::project::ProjectSession::open(&root).unwrap();
    let mut editor = session.editor.project.clone();
    let (game, _) =
        mir_project::compiler::PackagePlan::new(&editor, mir_project::compiler::Entry::Export)
            .unwrap()
            .build(&session.root)
            .unwrap();
    drop(session);
    // The packaged game keeps only the spawnable prefabs and plays the placed rocks unlinked.
    assert_eq!(game.project.prefabs.len(), 2);
    assert!(
        game.project
            .scene
            .entities
            .iter()
            .all(|e| e.prefab.is_none())
    );
    mir_project::rust_scripts::prepare(&mut editor).unwrap();
    let inputs =
        exposure_trace::read_inputs(fs::File::open(root.join("replay.json")).unwrap()).unwrap();
    let enemy = uuid::Uuid::parse_str("93630000-0000-4000-8000-000000000300").unwrap();
    let variable =
        |n: u128| uuid::Uuid::parse_str(&format!("93630000-0000-4000-8000-{n:012x}")).unwrap();
    // `player` prepares the world the way the native player does.
    let play = |project: &mir_engine::Project, player: bool| {
        let mut runtime = Runtime::new(project).unwrap();
        if player {
            runtime.prepare_deployment().unwrap();
        }
        let (mut spawned, mut despawned, mut enemies) = (0, 0, 0);
        let mut live = std::collections::BTreeSet::new();
        for tick in 0..inputs.len() {
            exposure_trace::step(&mut runtime, &inputs, tick);
            for event in runtime.events.current() {
                match event {
                    Event::Spawned { prototype, entity } => {
                        spawned += 1;
                        enemies += usize::from(*prototype == enemy);
                        live.insert(*entity);
                    }
                    Event::Despawned { entity } => {
                        despawned += 1;
                        live.remove(entity);
                    }
                    _ => {}
                }
            }
        }
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
        let value = |n: u128| runtime.game_variable(variable(n)).unwrap();
        let (score, starts, stops) = (value(0x501), value(0x502), value(0x503));
        // Every spawned script started; those that left stopped.
        assert_eq!(starts, spawned as f64);
        assert_eq!(stops, despawned as f64);
        assert_eq!(starts - stops, live.len() as f64);
        (
            state_hash(&runtime).unwrap(),
            spawned,
            despawned,
            enemies,
            score,
        )
    };
    let (editor_hash, spawned, despawned, enemies, score) = play(&editor, false);
    let (player_hash, ..) = play(&game.project, true);
    assert!(
        spawned >= 10 && despawned >= 8 && enemies >= 5 && score >= 1.,
        "{spawned} spawned, {despawned} despawned, {enemies} enemies, score {score}"
    );
    assert_eq!(editor_hash, player_hash);
}

#[test]
#[ignore = "requires rustc with the wasm32-unknown-unknown target"]
fn twin_orbit_replay_needs_the_pointer_and_both_independent_pads() {
    use mir_engine::{
        input::InputFrame,
        runtime::{Runtime, checkpoint::state_hash, exposure_trace},
    };
    use mir_project::compiler::{Entry, PackagePlan};

    let temp = tempfile::tempdir().unwrap();
    let root = example("twin-orbit", temp.path());
    let session = mir_project::project::ProjectSession::open(&root).unwrap();
    let mut editor = session.editor.project.clone();
    let (game, _) = PackagePlan::new(&editor, Entry::Export)
        .unwrap()
        .build(&session.root)
        .unwrap();
    drop(session);
    mir_project::rust_scripts::prepare(&mut editor).unwrap();

    let trace = root.join("replay.json");
    let frames = exposure_trace::read_bound_frames(
        fs::File::open(&trace).unwrap(),
        &game.project.settings.bindings,
        |_| Ok(()),
        |name, segment| panic!("undeclared action {name} in segment {segment}"),
    )
    .unwrap();
    assert_eq!(frames.len(), 186);
    let id = |suffix: u128| uuid::Uuid::from_u128(0xa4740000_0000_4000_8000_000000000000 + suffix);
    let play = |player: bool, alter: fn(&mut InputFrame)| {
        let mut runtime = if player {
            let mut runtime = Runtime::new(&game.project).unwrap();
            runtime.prepare_deployment().unwrap();
            runtime
        } else {
            Runtime::from_current_scene(&editor).unwrap()
        };
        for mut frame in frames.iter().copied() {
            alter(&mut frame);
            runtime.step_frame(1. / 60., &frame);
            assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
        }
        let scores = [0x501, 0x502, 0x503, 0x504, 0x505, 0x506]
            .map(|n| runtime.game_variable(id(n)).unwrap());
        let ships = [0x10, 0x11].map(|n| runtime.entity_position_2d(id(n)).unwrap());
        (scores, ships, state_hash(&runtime).unwrap())
    };

    // The scripts read pads and the pointer, so recordings keep every device sample.
    for runtime in [Runtime::new(&game.project).unwrap(), Runtime::from_current_scene(&editor).unwrap()] {
        assert!(frames.iter().any(|f| f.device.pointer.is_some() && f.device.pads[1].is_some()));
        assert!(frames.iter().all(|f| runtime.observed_frame(f) == *f));
        assert!(!runtime.reads_text_input());
    }

    let deployed = play(true, |_| {});
    assert_eq!(play(false, |_| {}), deployed);
    let (scores, [[x1, y1], [x2, y2]], expected) = deployed;
    // Kills by pilot, breaches, win, pulses by pilot.
    assert_eq!(scores, [4., 4., 0., 1., 12., 12.]);
    assert!((x1 + 1.5).abs() < 0.001 && y1.abs() < 0.001);
    assert!((x2 - 2.).abs() < 0.001 && (y2 - 0.5).abs() < 0.001);

    let package = temp.path().join("twin-orbit.json");
    fs::write(&package, game.to_json().unwrap()).unwrap();
    let cli = ok(&[os("replay"), package.as_os_str(), trace.as_os_str()]);
    assert_eq!(hash(&cli), expected);

    // Keep the resolved actions and remove one raw input at a time. The first
    // pair needs the pointer, later pairs need both sticks, even with fire held.
    let missing = |alter: fn(&mut InputFrame)| {
        let ([cyan, amber, _, result, ..], _, _) = play(true, alter);
        assert_eq!(result, 0.);
        (cyan, amber)
    };
    assert_eq!(missing(|f| f.device.pointer = None), (0., 1.));
    assert_eq!(missing(|f| f.device.pads[0] = None), (1., 2.));
    assert_eq!(missing(|f| f.device.pads[1] = None), (1., 0.));
}

#[test]
fn time_scale_timers_and_tweens_match_between_editor_play_and_the_player() {
    use mir_engine::{
        ComponentDefinition, Entity, FieldDefinition, FieldType, Project,
        direction::{Action, Cue, Sequence, Trigger},
        gameplay::{Command, Variable},
        runtime::{Input, Runtime, checkpoint::state_hash},
        time::{Clock, Easing, Ident, TimerDefinition, TweenSpec, TweenTarget},
    };
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("Clockwork");
    let mut project = Project::new("Clockwork".into(), "empty").unwrap();
    project.settings.two_dimensional = true;
    project
        .events
        .insert("tick_tock".into(), Default::default());
    let beat = uuid::Uuid::from_u128(0x71);
    project.timers.push(TimerDefinition {
        id: beat,
        name: "beat".into(),
        ticks: 7,
        repeat: true,
        clock: Clock::Game,
        event: "tick_tock".into(),
    });
    let beats = uuid::Uuid::from_u128(0xb1);
    project.settings.game_variables.insert(
        beats,
        Variable {
            name: "beats".into(),
            initial: 0.,
        },
    );
    project.components.insert(
        "Gauge".into(),
        ComponentDefinition {
            fields: [(
                "level".to_owned(),
                FieldDefinition {
                    kind: FieldType::Number,
                    default: 0.into(),
                },
            )]
            .into(),
        },
    );
    let mut mover = Entity::sprite("Mover", [0.; 3], [1.; 3], [1.; 4]);
    mover
        .components
        .insert("Gauge".into(), [("level".to_owned(), 0.into())].into());
    let mover_id = mover.id;
    project.scene.entities.push(mover);
    let cue = |tick, action| Cue {
        id: uuid::Uuid::new_v4(),
        tick,
        action,
    };
    let command = |command| Action::Gameplay { command };
    let tween = |target, to: [f32; 4], ticks, easing, clock| Action::Tween {
        tween: TweenSpec {
            target,
            from: None,
            to,
            ticks,
            easing,
            clock,
        },
    };
    let scale = |scale| command(Command::SetTimeScale { scale });
    project.scene.sequences = vec![
        // Real-clock phases: normal, paused, half speed, double speed.
        Sequence {
            id: uuid::Uuid::new_v4(),
            name: "Phases".into(),
            trigger: Trigger::SceneStarted,
            repeat: false,
            condition: None,
            cues: vec![
                cue(
                    0,
                    command(Command::StartTimer {
                        timer: beat,
                        target: None,
                    }),
                ),
                cue(
                    0,
                    tween(
                        TweenTarget::Position { entity: mover_id },
                        [6., 2., 0., 0.],
                        150,
                        Easing::CubicInOut,
                        Clock::Game,
                    ),
                ),
                cue(
                    0,
                    tween(
                        TweenTarget::Color { entity: mover_id },
                        [0.2, 0.4, 1., 1.],
                        100,
                        Easing::Linear,
                        Clock::Real,
                    ),
                ),
                cue(30, scale(0.)),
                cue(60, scale(0.5)),
                cue(
                    61,
                    tween(
                        TweenTarget::Field {
                            entity: mover_id,
                            component: Ident::new("Gauge").unwrap(),
                            field: Ident::new("level").unwrap(),
                        },
                        [9., 0., 0., 0.],
                        40,
                        Easing::BackOut,
                        Clock::Game,
                    ),
                ),
                cue(120, scale(2.)),
                cue(
                    150,
                    tween(
                        TweenTarget::Rotation { entity: mover_id },
                        [1.5, 0., 0., 0.],
                        30,
                        Easing::SmoothStep,
                        Clock::Game,
                    ),
                ),
            ],
            timing_constraints: Vec::new(),
            clock: Clock::Real,
        },
        Sequence {
            id: uuid::Uuid::new_v4(),
            name: "Count".into(),
            trigger: Trigger::UserEvent {
                event: "tick_tock".into(),
                entity: None,
            },
            repeat: true,
            condition: None,
            cues: vec![cue(
                0,
                command(Command::AddVariable {
                    variable: beats,
                    delta: 1.,
                }),
            )],
            timing_constraints: Vec::new(),
            clock: Clock::Game,
        },
    ];
    project.validate().unwrap();
    drop(mir_project::project::ProjectSession::create(&root, project).unwrap());
    let session = mir_project::project::ProjectSession::open(&root).unwrap();
    let editor = session.editor.project.clone();
    assert_eq!(editor.timers.len(), 1);
    let (game, _) =
        mir_project::compiler::PackagePlan::new(&editor, mir_project::compiler::Entry::Export)
            .unwrap()
            .build(&session.root)
            .unwrap();
    drop(session);
    assert_eq!(game.project.timers, editor.timers);
    let play = |project: &Project, player: bool| {
        let mut runtime = Runtime::new(project).unwrap();
        if player {
            runtime.prepare_deployment().unwrap();
        }
        let mut hashes = Vec::new();
        for tick in 0..240 {
            runtime.step(1. / 60., Input::default());
            if tick % 30 == 29 {
                hashes.push(state_hash(&runtime).unwrap());
            }
        }
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
        let snapshot = runtime.snapshot();
        let mover = &snapshot.entities[0];
        (
            hashes,
            runtime.time_scale(),
            runtime.game_variable(beats).unwrap(),
            mover.transform.position,
            mover.components["Gauge"]["level"].as_f64(),
        )
    };
    let editor_run = play(&editor, false);
    let player_run = play(&game.project, true);
    assert_eq!(editor_run, player_run);
    let (_, scale, beats, position, level) = editor_run;
    assert_eq!(scale, 2.);
    // Game time: 30 ticks at 1, 30 paused, 60 at 0.5, 120 at 2 (the change lands a tick
    // late each time), about 300 game ticks; the beat fires every 7.
    assert!((40. ..=45.).contains(&beats), "{beats}");
    assert_eq!(position, [6., 2., 0.]);
    assert_eq!(level, Some(9.));

    let game_json = temp.path().join("clockwork.json");
    fs::write(&game_json, game.to_json().unwrap()).unwrap();
    let ticks = ["run", "--headless", "--ticks", "240"];
    let from_project = hash(&ok(&[
        os(ticks[0]),
        root.as_os_str(),
        os(ticks[1]),
        os(ticks[2]),
        os(ticks[3]),
    ]));
    let from_package = hash(&ok(&[
        os(ticks[0]),
        game_json.as_os_str(),
        os(ticks[1]),
        os(ticks[2]),
        os(ticks[3]),
    ]));
    assert_eq!(from_project, from_package);
}

#[test]
fn persistent_entity_scene_round_trip_matches_between_editor_play_and_the_player() {
    use mir_engine::{
        BodyKind, Entity, Project, RigidBody2D,
        authoring::AdditiveSet,
        direction::{Action, Cue, Sequence, Trigger},
        gameplay::{Command, SceneMode},
        runtime::{Input, Runtime, checkpoint::state_hash},
        time::Clock,
    };
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("Corridors");
    let mut project = Project::new("Corridors".into(), "empty").unwrap();
    project.settings.two_dimensional = true;
    project.components.insert(
        "Stats".into(),
        serde_json::from_value(
            serde_json::json!({"fields": {"hp": {"type": "number", "default": 3}}}),
        )
        .unwrap(),
    );
    let mut hero = Entity::sprite("Hero", [0.; 3], [0.5, 0.5, 1.], [1.; 4]);
    hero.gameplay.persist = true;
    hero.body = Some(RigidBody2D {
        kind: BodyKind::Dynamic,
        gravity: 0.,
        initial_velocity: [1.5, 0.],
        ..Default::default()
    });
    hero.components
        .insert("Stats".into(), [("hp".to_owned(), 7.into())].into());
    let hero_id = hero.id;
    project.scene.entities.push(hero);
    let mut b = Project::new("B".into(), "empty").unwrap().scene;
    b.name = "B".into();
    b.entities
        .push(Entity::sprite("Crate", [4., 4., 0.], [1.; 3], [1.; 4]));
    let mut overlay = Project::new("Overlay".into(), "empty").unwrap().scene;
    overlay.name = "Overlay".into();
    let mut lamp = Entity::sprite("Lamp", [-3., 2., 0.], [0.5; 3], [1., 1., 0., 1.]);
    lamp.body = Some(RigidBody2D {
        kind: BodyKind::Dynamic,
        gravity: 0.,
        initial_velocity: [0., -0.5],
        ..Default::default()
    });
    overlay.entities.push(lamp);
    let (a_id, b_id, overlay_id) = (project.scene.id, b.id, overlay.id);
    let cue = |tick, command| Cue {
        id: uuid::Uuid::new_v4(),
        tick,
        action: Action::Gameplay { command },
    };
    let sequence = |cues, clock| Sequence {
        id: uuid::Uuid::new_v4(),
        name: "Route".into(),
        trigger: Trigger::SceneStarted,
        repeat: false,
        condition: None,
        cues,
        timing_constraints: Vec::new(),
        clock,
    };
    project.scene.sequences = vec![sequence(
        vec![
            cue(
                10,
                Command::EnterScene {
                    scene: overlay_id,
                    mode: SceneMode::Additive,
                },
            ),
            cue(
                60,
                Command::EnterScene {
                    scene: b_id,
                    mode: SceneMode::Replace,
                },
            ),
        ],
        Clock::Game,
    )];
    b.sequences = vec![sequence(
        vec![
            cue(20, Command::SetPaused { paused: true }),
            cue(50, Command::SetPaused { paused: false }),
            cue(
                80,
                Command::EnterScene {
                    scene: a_id,
                    mode: SceneMode::Replace,
                },
            ),
        ],
        Clock::Real,
    )];
    project.flow.start = Some(a_id);
    project.flow.scenes.extend([b, overlay]);
    project.flow.additive.push(AdditiveSet {
        base: a_id,
        scenes: vec![overlay_id],
    });
    project.validate().unwrap();
    drop(mir_project::project::ProjectSession::create(&root, project).unwrap());
    let session = mir_project::project::ProjectSession::open(&root).unwrap();
    let editor = session.editor.project.clone();
    assert_eq!(editor.flow.additive.len(), 1);
    assert!(editor.scene.entities[0].gameplay.persist);
    let (game, _) =
        mir_project::compiler::PackagePlan::new(&editor, mir_project::compiler::Entry::Export)
            .unwrap()
            .build(&session.root)
            .unwrap();
    drop(session);
    let play = |project: &Project, player: bool| {
        let mut runtime = Runtime::new(project).unwrap();
        if player {
            runtime.prepare_deployment().unwrap();
        }
        let mut hashes = Vec::new();
        let mut scenes = Vec::new();
        let mut paused = 0;
        // A for 60 ticks, B for 80 real ticks with 30 paused, then A again.
        for tick in 0..190 {
            runtime.step(1. / 60., Input::default());
            paused += usize::from(runtime.game_paused());
            if scenes.last() != Some(&runtime.active_scene().id) {
                scenes.push(runtime.active_scene().id);
            }
            if tick % 30 == 29 {
                hashes.push(state_hash(&runtime).unwrap());
            }
        }
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
        let snapshot = runtime.snapshot();
        let hero = snapshot.entities.iter().find(|e| e.id == hero_id).unwrap();
        (
            hashes,
            scenes,
            paused,
            runtime.loaded_scenes(),
            hero.transform.position,
            hero.components["Stats"]["hp"].as_f64(),
        )
    };
    let editor_run = play(&editor, false);
    let player_run = play(&game.project, true);
    assert_eq!(editor_run, player_run);
    let (_, scenes, paused, loaded, position, hp) = editor_run;
    assert_eq!(scenes, vec![a_id, b_id, a_id]);
    assert!((29..=31).contains(&paused), "{paused}");
    assert_eq!(loaded, vec![overlay_id]);
    // The hero moved on in every scene and stood still while paused: about 158 moving
    // ticks at 1.5 units per second, against 4.75 units for all 190.
    assert!((3.8..4.1).contains(&position[0]), "{position:?}");
    assert_eq!(hp, Some(7.));
}

/// Ashwater Spillway switched to physics v2 replays to a pinned state hash, in memory
/// through the `set_physics_version` edit and through `mir physics` plus `mir replay`.
/// Every crate is a Rapier body and the runner moves with the character controller, so
/// this hash pins the v2 world as the v1 test above pins the v1 one. The replay was
/// recorded under v1 and does not finish the level under v2: the fallen crates are solid
/// to the runner, a tilted one blocks the first jump, and the runner never reaches the
/// goal.
#[test]
fn ashwater_v2_hash_is_pinned() {
    use mir_engine::runtime::{Runtime, checkpoint::state_hash, exposure_trace};
    let temp = tempfile::tempdir().unwrap();
    let root = example("ashwater-spillway", temp.path());
    let mut session = mir_project::project::ProjectSession::open(&root).unwrap();
    session
        .apply_transaction(&mir_editor_core::Transaction {
            request_id: uuid::Uuid::new_v4(),
            project_id: session.editor.project.id,
            base_revision: session.editor.revision,
            label: "Physics v2".into(),
            operations: vec![mir_editor_core::Edit::SetPhysicsVersion {
                version: mir_engine::PhysicsVersion::V2,
            }],
        })
        .unwrap();
    let (game, _) = mir_project::compiler::PackagePlan::new(
        &session.editor.project,
        mir_project::compiler::Entry::Export,
    )
    .unwrap()
    .build(&session.root)
    .unwrap();
    drop(session);
    let inputs =
        exposure_trace::read_inputs(fs::File::open(root.join("replay.json")).unwrap()).unwrap();
    let replay = |ticks: usize| {
        let mut runtime = Runtime::new(&game.project).unwrap();
        for tick in 0..ticks {
            exposure_trace::step(&mut runtime, &inputs, tick);
        }
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
        state_hash(&runtime).unwrap()
    };
    let (short, full) = (replay(600), replay(inputs.len()));
    assert_eq!(replay(inputs.len()), full, "a second run matches");
    println!("ashwater v2: 600 ticks {short}, {} ticks {full}", inputs.len());

    // The saved switch replays to the same hash from the command line.
    ok(&[os("physics"), root.as_os_str(), os("v2")]);
    assert_eq!(ok(&[os("physics"), root.as_os_str()]).trim(), "v2");
    let replayed = root.join("replay.json");
    assert_eq!(hash(&ok(&[os("replay"), root.as_os_str(), replayed.as_os_str()])), full);

    assert_eq!(
        (short.as_str(), full.as_str()),
        (ASHWATER_V2_600, ASHWATER_V2_FULL)
    );
}

const ASHWATER_V2_600: &str = "fcd7c50a08f97be7e901de701ac4899c7493594521ef25ba67257421647f07f8";
const ASHWATER_V2_FULL: &str = "d794112091c7def89f5a8e22a8d9f917815317f0d5a9e78680f5d08a63f30d8e";

/// The v2 input route actually reaches the beacon with the original level geometry.
/// Keep the legacy replay and its v2 hash regression above independent of this route.
#[test]
fn ashwater_v2_winning_replay_is_pinned() {
    use mir_engine::runtime::{Runtime, checkpoint, events::Event, exposure_trace};
    use mir_project::{compiler::{Entry, PackagePlan}, project::ProjectSession};
    use uuid::Uuid;

    const PLAYER: Uuid = Uuid::from_u128(0x0af5d37828a45eec98669730a20ee2db);
    const BEACON: Uuid = Uuid::from_u128(0x831c2c80b40d50f096cb0fc30489c374);
    const WIN_TICK: usize = 1313;
    const WIN_HASH: &str = "915b0916c5fd682e47d379e408dff04481e9cbe5933c6ba6a0a93b4174b1cdee";

    let temp = tempfile::tempdir().unwrap();
    let root = example("ashwater-spillway", temp.path());
    let legacy = fs::read(root.join("replay.json")).unwrap();
    let replay = root.join("replay-v2.json");
    let inputs = exposure_trace::read_inputs(fs::File::open(&replay).unwrap()).unwrap();
    assert_eq!(inputs.len(), WIN_TICK);

    let mut session = ProjectSession::open(&root).unwrap();
    // Exercise the in-memory edit, then independently the CLI's persisted switch.
    assert_eq!(session.editor.project.settings.physics.version, mir_engine::PhysicsVersion::V1);
    session.editor.apply(&mir_editor_core::Transaction {
        request_id: Uuid::new_v4(),
        project_id: session.editor.project.id,
        base_revision: session.editor.revision,
        label: "Physics v2".into(),
        operations: vec![mir_editor_core::Edit::SetPhysicsVersion {
            version: mir_engine::PhysicsVersion::V2,
        }],
    }).unwrap();
    let (game, _) = PackagePlan::new(&session.editor.project, Entry::Export)
        .unwrap().build(&session.root).unwrap();
    drop(session);

    let mut runtime = Runtime::new(&game.project).unwrap();
    let game_id = checkpoint::game_id(&game.project).unwrap();
    let mut trace = checkpoint::Trace::default();
    let mut restored: Option<Runtime> = None;
    let won = |runtime: &Runtime| runtime.events.current().iter().any(|event| {
        matches!(event, Event::GoalReached { player, goal } if *player == PLAYER && *goal == BEACON)
    });
    for (tick, input) in inputs.iter().enumerate() {
        exposure_trace::step(&mut runtime, &inputs, tick);
        trace.record(checkpoint::Action::Tick(input.clone())).unwrap();
        assert!(runtime.diagnostics.is_empty(), "{:?}", runtime.diagnostics);
        assert_eq!(won(&runtime), tick + 1 == WIN_TICK, "tick {}", tick + 1);
        if let Some(restored) = restored.as_mut() {
            exposure_trace::step(restored, &inputs, tick);
            assert_eq!(won(restored), tick + 1 == WIN_TICK);
        }
        if tick + 1 == 600 {
            let bytes = checkpoint::encode(&game_id, 1, &trace, &runtime).unwrap();
            let (_, _, world) = checkpoint::restore(&game.project, &game_id, &bytes).unwrap();
            assert_eq!(checkpoint::state_hash(&world).unwrap(), checkpoint::state_hash(&runtime).unwrap());
            restored = Some(world);
        }
    }
    assert!(runtime.player_outcome(PLAYER).unwrap().1);
    assert_eq!(checkpoint::state_hash(&runtime).unwrap(), WIN_HASH);
    assert_eq!(checkpoint::state_hash(&restored.unwrap()).unwrap(), WIN_HASH);

    ok(&[os("physics"), root.as_os_str(), os("v2")]);
    assert_eq!(hash(&ok(&[os("replay"), root.as_os_str(), replay.as_os_str(), os("--expect"), os(WIN_HASH)])), WIN_HASH);
    let package = temp.path().join("ashwater-v2.json");
    ok(&[os("build"), root.as_os_str(), os("-o"), package.as_os_str()]);
    assert_eq!(hash(&ok(&[os("replay"), package.as_os_str(), replay.as_os_str(), os("--expect"), os(WIN_HASH)])), WIN_HASH);
    assert_eq!(fs::read(root.join("replay.json")).unwrap(), legacy);
}

#[test]
fn canonical_layout_build_is_explicit_and_preserves_legacy() {
    use mir_engine::{Project, package::GamePackage, runtime::checkpoint};
    use mir_project::project::ProjectSession;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("Layout");
    let mut project = Project::new("Layout".into(), "empty").unwrap();
    project.settings.editor_grid_2d = Some(2.);
    project.flow.positions.insert(project.scene.id, [7., 9.]);
    drop(ProjectSession::create(&root, project).unwrap());
    let old = temp.path().join("legacy/game.json");
    let new = temp.path().join("canonical/game.json");
    ok(&[os("build"), root.as_os_str(), os("-o"), old.as_os_str()]);
    let original = fs::read(&old).unwrap();
    assert!(!mir(&[os("build"), root.as_os_str(), os("--canonical-layout")]).status.success());
    ok(&[os("build"), root.as_os_str(), os("--canonical-layout"), os("-o"), new.as_os_str()]);
    let legacy = GamePackage::from_json(&original).unwrap();
    let canonical = GamePackage::from_json(&fs::read(&new).unwrap()).unwrap();
    assert_eq!(legacy.project.settings.editor_grid_2d, Some(2.));
    assert_eq!(canonical.project.settings.editor_grid_2d, None);
    assert!(canonical.project.flow.is_empty());
    assert_ne!(checkpoint::game_id(&legacy.project).unwrap(), checkpoint::game_id(&canonical.project).unwrap());
    assert!(!mir(&[os("build"), root.as_os_str(), os("--canonical-layout"), os("-o"), old.as_os_str()]).status.success());
    assert_eq!(fs::read(&old).unwrap(), original);
    let reopened = ProjectSession::open(&root).unwrap();
    assert_eq!(reopened.editor.project.settings.editor_grid_2d, Some(2.));
    assert!(!reopened.editor.project.flow.positions.is_empty());
}

#[test]
fn migrate_checkpoint_copies_verified_data_without_overwriting() {
    use mir_engine::{Project, package::{GamePackage, RuntimeLayout}, runtime::{Runtime, checkpoint::{self, Action, Trace}, Input}};
    let temp = tempfile::tempdir().unwrap();
    let mut project = Project::new("Recovery".into(), "empty").unwrap();
    project.settings.editor_grid_2d = Some(2.);
    project.flow.positions.insert(project.scene.id, [12., 42.]);
    let legacy = GamePackage::new(project);
    let canonical = GamePackage::new_with_runtime_layout(&legacy.project, RuntimeLayout::CanonicalV1).unwrap();
    let old_id = checkpoint::game_id(&legacy.project).unwrap();
    let new_id = checkpoint::game_id(&canonical.project).unwrap();
    let mut runtime = Runtime::new(&legacy.project).unwrap();
    let mut trace = Trace::default();
    let input = Input::default();
    runtime.step(1. / 60., input.clone());
    trace.record(Action::Tick(input)).unwrap();
    let original = checkpoint::encode(&old_id, 7, &trace, &runtime).unwrap();
    let old = temp.path().join("old.json");
    let new = temp.path().join("new.json");
    let source = temp.path().join("original.checkpoint");
    let dest = temp.path().join("new.checkpoint");
    fs::write(&old, legacy.to_json().unwrap()).unwrap();
    fs::write(&new, canonical.to_json().unwrap()).unwrap();
    fs::write(&source, &original).unwrap();
    let args = |destination: &Path| vec![
        os("migrate-checkpoint").to_owned(), old.as_os_str().to_owned(), new.as_os_str().to_owned(),
        source.as_os_str().to_owned(), os("-o").to_owned(), destination.as_os_str().to_owned(),
    ];
    let run = |destination: &Path| {
        let args = args(destination);
        mir(&args.iter().map(|arg| arg.as_os_str()).collect::<Vec<_>>())
    };
    assert!(run(&dest).status.success());
    let migrated = fs::read(&dest).unwrap();
    assert_eq!(checkpoint::restore(&canonical.project, &new_id, &migrated).unwrap().0, 7);
    assert!(!run(&dest).status.success());
    assert!(!run(&source).status.success());
    assert_eq!(fs::read(&dest).unwrap(), migrated);
    assert_eq!(fs::read(&source).unwrap(), original);
    let slot = temp.path().join("slot");
    fs::create_dir(&slot).unwrap();
    fs::write(slot.join("checkpoint.lock"), b"").unwrap();
    assert!(!run(&slot.join("checkpoint-a.json")).status.success());
    assert!(!slot.join("checkpoint-a.json").exists());
    // A semantic change refuses publication, even with a legitimate new output path.
    let mut other = canonical.clone();
    other.project.name = "Different".into();
    fs::write(&new, other.to_json().unwrap()).unwrap();
    let denied = temp.path().join("denied.checkpoint");
    assert!(!run(&denied).status.success());
    assert!(!denied.exists());
    fs::write(&new, canonical.to_json().unwrap()).unwrap();
    fs::write(&source, &original[..original.len() - 1]).unwrap();
    assert!(!run(&denied).status.success());
    assert!(!denied.exists());
    assert_eq!(fs::read(&source).unwrap(), &original[..original.len() - 1]);
}

#[test]
fn replay_diff_equal_and_stop_policy() {
    let temp = tempfile::tempdir().unwrap();
    let root = example("pressure-plate-room", temp.path());
    let recording = root.join("replay.json");
    let report: serde_json::Value = serde_json::from_str(&ok(&[
        os("replay"), os("diff"), root.as_os_str(), root.as_os_str(), recording.as_os_str(),
        os("--ticks"), os("3"), os("--input-end"), os("stop"), os("--json"),
        os("--entity"), os("Player"),
    ])).unwrap();
    assert_eq!(report["different"], false);
    assert_eq!(report["completed_ticks"], 3);
    assert_eq!(report["input_end"], "stop");
    assert_eq!(report["first_hash_difference"], serde_json::Value::Null);
    assert_eq!(report["final_hashes"]["before"], report["final_hashes"]["after"]);
}

#[test]
#[ignore = "requires rustc with the wasm32-unknown-unknown target"]
fn replay_diff_shooter_cooldown() {
    let temp = tempfile::tempdir().unwrap();
    let before = example("top-down-shooter", temp.path());
    let after = temp.path().join("changed");
    copy_tree(&before, &after);
    let ship = after.join("scripts/ship.rs");
    let source = fs::read_to_string(&ship).unwrap();
    assert!(source.contains("COOLDOWN: f64 = 8.0"));
    fs::write(&ship, source.replace("COOLDOWN: f64 = 8.0", "COOLDOWN: f64 = 6.0")).unwrap();
    let recording = before.join("replay.json");
    let output = mir(&[
        os("replay"), os("diff"), before.as_os_str(), after.as_os_str(), recording.as_os_str(),
        os("--ticks"), os("40"), os("--entity"), os("Bullet"), os("--json"),
    ]);
    assert!(!output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&output.stderr)));
    assert_eq!(report["first_hash_difference"]["tick"], 27, "{report}");
    assert_eq!(report["first_entity_count_differences"]["Bullet"], serde_json::json!({
        "tick": 28, "before": 1, "after": 2
    }), "{report}");
    assert_eq!(report["completed_ticks"], 40);
    assert_eq!(report["different"], true);
}

#[test]
fn scenario_replays_inputs_and_fails_at_the_first_mismatch() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    ok(&[
        os("new"),
        project.as_os_str(),
        os("--template"),
        os("empty"),
    ]);
    let path = tmp.path().join("test.json");
    fs::write(
        tmp.path().join("input.json"),
        r#"[{"ticks":1,"move_x":0,"move_y":0,"jump":false}]"#,
    )
    .unwrap();
    let args = [os("test"), project.as_os_str(), path.as_os_str()];
    fs::write(
        &path,
        r#"{"inputs":"input.json","checks":[{"tick":3,"entities":0}]}"#,
    )
    .unwrap();
    assert!(ok(&args).contains("headless: passed 3"));
    fs::write(
        &path,
        r#"{"inputs":"input.json","checks":[{"tick":2,"entities":1},{"tick":3,"entities":2}]}"#,
    )
    .unwrap();
    let output = mir(&args);
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("tick 2:") && error.contains("Reproduce:"));
    fs::write(
        &path,
        r#"{"inputs":"input.json","checks":[{"tick":1,"baseline":"missing.png"}]}"#,
    )
    .unwrap();
    let missing = mir(&[
        args[0],
        args[1],
        args[2],
        os("--player"),
        tmp.path().join("missing-player").as_os_str(),
        os("--output"),
        tmp.path().as_os_str(),
    ]);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("unverified"));
    fs::write(
        &path,
        r#"{"inputs":"input.json","checks":[{"tick":1,"entities":0}]}"#,
    )
    .unwrap();
    for flag in [
        "--record-inputs",
        "--checkpoint-dir",
        "--import-checkpoint",
        "--save-slot",
    ] {
        assert!(
            !mir(&[args[0], args[1], args[2], os(flag), os("unsafe")])
                .status
                .success()
        );
    }
}

#[test]
fn inspect_sends_text_arguments_and_reconnects() {
    use std::time::{Duration, Instant};
    let dir = tempfile::tempdir().unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    fs::write(dir.path().join("live"), &id).unwrap();
    for action in ["inspect", "break"] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_mir"))
            .arg("inspect")
            .arg(dir.path())
            .args([
                "--entity",
                &id,
                "--action",
                action,
                "--event",
                "sensor",
                "--revision",
                "3",
            ])
            .spawn()
            .unwrap();
        let start = Instant::now();
        let (path, req) = loop {
            assert!(start.elapsed() < Duration::from_secs(5));
            if let Some(pair) = fs::read_dir(dir.path()).unwrap().flatten().find_map(|e| {
                Some((
                    e.path(),
                    e.file_name().to_str()?.strip_prefix("request-")?.to_owned(),
                ))
            }) {
                break pair;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let data: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            data,
            serde_json::json!({"action":action,"version":1,"session":id,"entity":id,"revision":3,"event":"sensor"})
        );
        fs::rename(path, dir.path().join(format!("reply-{req}"))).unwrap();
        assert!(child.wait().unwrap().success());
    }
    fs::remove_file(dir.path().join("live")).unwrap();
    assert!(
        !mir(&[os("inspect"), dir.path().as_os_str()])
            .status
            .success()
    );
}
