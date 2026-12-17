use super::*;
use super::test_support::session;
fn history(s: &mut ProjectSession, redo: bool) -> Result<(), String> {
    s.change_history(s.editor.revision, redo)?;
    s.save()
}
#[test]
fn folder_move_rewrites_entity_system_and_sound_references_and_reopens() {
    let (_temp, mut s) = session();
    let mut source = mir_engine::Entity::sprite("Bell", [0.; 3], [1.; 3], [1.; 4]);
    source.sound = Some(mir_engine::Sound2D {
        source: Some("audio/bell.wav".into()),
        ..Default::default()
    });
    let prefab = Uuid::new_v4();
    let mut next = s.editor.clone();
    let mut document = next.project.clone();
    document.prefabs.insert(prefab, mir_engine::Prefab {
        id: prefab,
        name: "Bell".into(),
        max_instances: 0,
        entities: vec![source],
    });
    fs::write(s.root.join("audio/bell.wav"), b"bell").unwrap();
    next.record_file_edit(Uuid::new_v4(), document).unwrap();
    s.commit_editor(next).unwrap();
    s.save().unwrap();
    assert!(!permissions(&s.editor.project, "audio/bell.wav").delete);
    assert!(apply(
        &mut s,
        AssetOperation::Delete { paths: vec!["audio/bell.wav".into()] },
    ).is_err());
    assert_eq!(fs::read(s.root.join("audio/bell.wav")).unwrap(), b"bell");
    let before = s.editor.project.clone();
    for (path, name) in [("scripts/actors", "pilots"), ("audio", "sounds")] {
        apply(
            &mut s,
            AssetOperation::Rename {
                path: path.into(),
                name: name.into(),
            },
        )
        .unwrap();
        s.save().unwrap();
    }
    let after = s.editor.project.clone();
    assert_eq!(
        after.scene.entities[0].script.as_deref(),
        Some("scripts/pilots/ship.rs")
    );
    assert_eq!(after.systems[0].script, "scripts/pilots/ship.rs");
    assert!(after.sound_clips.contains_key("sounds/water.ogg"));
    assert_eq!(
        after.prefabs[&prefab].entities[0].sound.as_ref().unwrap().source.as_deref(),
        Some("sounds/bell.wav")
    );
    assert_eq!(
        after.scene.entities[0]
            .sound
            .as_ref()
            .unwrap()
            .source
            .as_deref(),
        Some("sounds/water.ogg")
    );
    assert!(!s.root.join("scripts/actors").exists());
    assert!(
        apply(
            &mut s,
            AssetOperation::Delete {
                paths: vec!["scripts/pilots".into(), "sounds".into()]
            }
        )
        .is_err()
    );
    history(&mut s, false).unwrap();
    history(&mut s, false).unwrap();
    assert_eq!(s.editor.project, before);
    history(&mut s, true).unwrap();
    history(&mut s, true).unwrap();
    assert_eq!(s.editor.project, after);
    let root = s.root.clone();
    drop(s);
    assert_eq!(ProjectSession::open(&root).unwrap().editor.project, after);
}
#[test]
fn external_folder_and_multi_copy_cut_delete_restore_files_and_refuse_external_changes() {
    let (temp, mut s) = session();
    let folder = temp.path().join("art");
    fs::create_dir_all(folder.join("empty")).unwrap();
    fs::write(folder.join("a.txt"), b"content").unwrap();
    let icon = temp.path().join("icon.txt");
    fs::write(&icon, b"icon").unwrap();
    apply(
        &mut s,
        AssetOperation::Import {
            paths: vec![folder.clone(), folder.join("a.txt"), icon],
            folder: "".into(),
        },
    )
    .unwrap();
    s.save().unwrap();
    let pair = vec!["art".to_string(), "icon.txt".to_string()];
    apply(
        &mut s,
        AssetOperation::Paste {
            paths: pair.clone(),
            folder: "".into(),
            cut: false,
        },
    )
    .unwrap();
    assert!(s.root.join("art copy/empty").is_dir());
    assert!(s.root.join("icon copy.txt").exists());
    fs::create_dir(s.root.join("target")).unwrap();
    apply(
        &mut s,
        AssetOperation::Paste {
            paths: pair.clone(),
            folder: "target".into(),
            cut: true,
        },
    )
    .unwrap();
    s.save().unwrap();
    fs::write(s.root.join("target/art/a.txt"), b"external").unwrap();
    assert!(history(&mut s, false).is_err());
    assert!(s.root.join("target/icon.txt").exists());
    fs::write(s.root.join("target/art/a.txt"), b"content").unwrap();
    history(&mut s, false).unwrap();
    apply(&mut s, AssetOperation::Delete { paths: pair }).unwrap();
    assert!(!s.root.join("art").exists());
    assert!(!s.root.join("icon.txt").exists());
    history(&mut s, false).unwrap();
    assert_eq!(fs::read(s.root.join("icon.txt")).unwrap(), b"icon");
    assert!(s.root.join("art/empty").is_dir());
    assert_eq!(fs::read(folder.join("a.txt")).unwrap(), b"content");
}
#[test]
fn protected_paths_conflicts_recursive_destinations_and_links_are_rejected_atomically() {
    let (_temp, mut s) = session();
    let base = s.editor.revision;
    for path in [
        "MIR.PROJECT.TOML",
        "mir.project.toml",
        "scenes",
        ".mir",
        "../outside",
        "scripts/../mir.project.toml",
        "assets/.mir-textures",
    ] {
        assert!(
            apply(
                &mut s,
                AssetOperation::Delete {
                    paths: vec!["audio".into(), path.into()]
                }
            )
            .is_err(),
            "{path}"
        );
    }
    assert!(
        apply(
            &mut s,
            AssetOperation::Paste {
                paths: vec!["audio".into()],
                folder: "audio".into(),
                cut: false
            }
        )
        .is_err()
    );
    let root = s.root.clone();
    assert!(
        apply(
            &mut s,
            AssetOperation::Import {
                paths: vec![root],
                folder: "".into()
            }
        )
        .is_err()
    );
    fs::write(s.root.join("b.txt"), b"b").unwrap();
    fs::write(s.root.join("c.txt"), b"c").unwrap();
    assert!(
        apply(
            &mut s,
            AssetOperation::Rename {
                path: "b.txt".into(),
                name: "c.txt".into()
            }
        )
        .is_err()
    );
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(s.root.join("b.txt"), s.root.join("link.txt")).unwrap();
        assert!(
            apply(
                &mut s,
                AssetOperation::Delete {
                    paths: vec!["link.txt".into()]
                }
            )
            .is_err()
        );
    }
    assert_eq!(s.editor.revision, base);
    assert_eq!(fs::read(s.root.join("audio/water.ogg")).unwrap(), b"music");
}
#[test]
fn case_only_rename_and_undo_preserve_script_references() {
    let (_dir, mut s) = session();
    apply(
        &mut s,
        AssetOperation::Rename {
            path: "scripts/actors/ship.rs".into(),
            name: "Ship.rs".into(),
        },
    )
    .unwrap();
    s.save().unwrap();
    assert!(spelled(&s.root.join("scripts/actors/Ship.rs")).unwrap());
    assert_eq!(s.editor.project.systems[0].script, "scripts/actors/Ship.rs");
    history(&mut s, false).unwrap();
    assert!(spelled(&s.root.join("scripts/actors/ship.rs")).unwrap());
}
#[test]
fn reopen_recovers_committed_script_move_before_autosave() {
    let (_temp, mut s) = session();
    let root = s.root.clone();
    apply(
        &mut s,
        AssetOperation::Rename {
            path: "scripts/actors".into(),
            name: "fleet".into(),
        },
    )
    .unwrap();
    let expected = s.editor.project.clone();
    drop(s);
    let mut reopened = ProjectSession::open(&root).unwrap();
    assert_eq!(reopened.editor.project, expected);
    reopened.save().unwrap();
    assert!(root.join("scripts/fleet/ship.rs").exists());
    assert!(!root.join(MARKER).exists());

    // Repeat the operation with an unrelated external scene edit before saving.
    // A read-only session must see the old manifest without moving the user's files.
    apply(&mut reopened, AssetOperation::Rename {
        path: "scripts/fleet".into(),
        name: "pilots".into(),
    }).unwrap();
    let scene = root.join("scenes/main.mirscene");
    let mut external = fs::read(&scene).unwrap();
    external.push(b'\n');
    fs::write(&scene, &external).unwrap();
    let marker = fs::read(root.join(MARKER)).unwrap();
    drop(reopened);
    assert_eq!(ProjectSession::open(&root).err().unwrap(), project::RECOVERY_CONFLICT);
    let mut reading = ProjectSession::open_despite_recovery_conflict(&root).unwrap();
    assert!(reading.recovery_conflict());
    assert_eq!(reading.editor.project, expected);
    assert!(reading.save().is_err());
    assert!(root.join("scripts/pilots/ship.rs").is_file());
    assert_eq!(fs::read(root.join(MARKER)).unwrap(), marker);
    drop(reading);
    let backup = project::discard_conflicting_recovery(&root).unwrap();
    assert_eq!(fs::read(root.join(backup).join("asset-files.json")).unwrap(), marker);
    assert!(!root.join(MARKER).exists());
    assert!(root.join("scripts/fleet/ship.rs").is_file());
    assert!(!root.join("scripts/pilots").exists());
    assert_eq!(fs::read(&scene).unwrap(), external);
    let mut reopened = ProjectSession::open(&root).unwrap();
    assert_eq!(reopened.editor.project, expected);

    // An external editor can change the destination between rename and autosave.
    // Preserve both the draft and the user's new file, even on explicit discard.
    let original = "scripts/fleet/ship.rs";
    let moved = "scripts/fleet/captain.rs";
    apply(&mut reopened, AssetOperation::Rename {
        path: original.into(),
        name: "captain.rs".into(),
    }).unwrap();
    assert!(reopened.opened_digest(moved).is_some());
    let source = "// External changes\nuse mir_script::prelude::*;";
    fs::write(root.join(moved), source).unwrap();
    assert!(reopened.save().is_err());
    drop(reopened);
    let draft = fs::read(root.join(".mir/recovery/session.json")).unwrap();
    assert_eq!(ProjectSession::open(&root).err().unwrap(), project::RECOVERY_CONFLICT);
    let reading = ProjectSession::open_despite_recovery_conflict(&root).unwrap();
    assert!(reading.recovery_conflict());
    assert_eq!(reading.editor.project.scripts[original], source);
    assert!(!root.join(".mir/recovery/pending-save.json").exists());
    assert!(!root.join(original).exists());
    drop(reading);
    let backup = project::discard_conflicting_recovery(&root).unwrap();
    assert_eq!(fs::read(root.join(backup).join("session.json")).unwrap(), draft);
    assert_eq!(fs::read_to_string(root.join(moved)).unwrap(), source);
    assert_eq!(ProjectSession::open(&root).unwrap().editor.project.scripts[original], source);
}
#[test]
fn reopen_rolls_back_completed_part_of_uncommitted_batch() {
    let (_temp, s) = session();
    let root = s.root.clone();
    let batch = FileBatch::new(&root).unwrap();
    for n in ["a", "b"] {
        fs::write(root.join(n), n).unwrap();
    }
    let moves = ["a", "b"].map(|n| Movement {
        source: n.into(),
        destination: format!("{n}.moved"),
        digest: fingerprint(&root.join(n)).unwrap(),
    });
    write_marker(
        &root,
        &Marker {
            project: s.editor.project.id,
            revision: 7,
            forward: true,
            moves: moves.into(),
        },
    )
    .unwrap();
    fs::rename(root.join("a"), root.join("a.moved")).unwrap();
    drop(s);
    drop(batch);
    let _reopened = ProjectSession::open(&root).unwrap();
    assert!(root.join("a").is_file());
    assert!(root.join("b").is_file());
    assert!(!root.join("a.moved").exists());
}

#[test]
fn source_edits_and_mixed_history_preserve_external_files_and_undo_order() {
    let (_dir, mut s) = session();
    let source = "scripts/actors/ship.rs";
    let actual = s.root.join(source);
    let original = fs::read(&actual).unwrap();
    fs::write(&actual, b"external").unwrap();
    assert!(
        apply(
            &mut s,
            AssetOperation::Rename {
                path: source.into(),
                name: "fleet.rs".into()
            }
        )
        .is_err()
    );
    assert_eq!(fs::read(&actual).unwrap(), b"external");
    fs::write(&actual, &original).unwrap();
    fs::write(s.root.join("wave.png"), b"art").unwrap();
    apply(
        &mut s,
        AssetOperation::Rename {
            path: "wave.png".into(),
            name: "crest.png".into(),
        },
    )
    .unwrap();
    s.save().unwrap();
    let tx = mir_editor_core::Transaction {
        project_id: s.editor.project.id,
        request_id: Uuid::new_v4(),
        base_revision: s.editor.revision,
        label: "Rename game".into(),
        operations: vec![mir_editor_core::Edit::RenameProject {
            name: "Changed".into(),
        }],
    };
    s.apply_transaction(&tx).unwrap();
    s.save().unwrap();
    history(&mut s, false).unwrap();
    assert!(s.root.join("crest.png").exists());
    history(&mut s, false).unwrap();
    assert!(s.root.join("wave.png").exists());
    history(&mut s, true).unwrap();
    assert!(s.root.join("crest.png").exists());
    apply(
        &mut s,
        AssetOperation::Delete {
            paths: vec!["crest.png".into()],
        },
    )
    .unwrap();
    assert!(!s.editor.snapshot().can_redo);
}

#[test]
fn permissions_agree_with_managed_files_and_in_use_paths() {
    let (_dir, s) = session();
    let p = &s.editor.project;
    let manifest = permissions(p, "mir.project.toml");
    assert!(!manifest.copy && !manifest.rename && !manifest.cut && !manifest.delete);
    let script = permissions(p, "scripts/actors/ship.rs");
    assert!(script.copy && script.cut && script.rename && !script.delete);
    assert!(!permissions(p, "audio").delete);
    let ordinary = permissions(p, "cover.png");
    assert!(ordinary.copy && ordinary.cut && ordinary.rename && ordinary.delete);
}
