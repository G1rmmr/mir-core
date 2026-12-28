//! Portable animation sets. On import, resolve PNGs by content and commit one document edit.
use crate::{
    assets,
    project::{self, ProjectSession},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use mir_editor_core::Edit;
use mir_engine::{
    animation::{AnimationAsset, AnimationSet},
    texture::MAX_TEXTURES,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};
use uuid::Uuid;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    version: u32,
    animation: AnimationSet,
    textures: BTreeMap<Uuid, Image>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Image {
    name: String,
    png: String,
}
const LIMIT: u64 = 48 * 1024 * 1024;

fn version_for(animation: &AnimationSet) -> u32 {
    if animation.has_exposure_events() {
        5
    } else if animation
        .states
        .iter()
        .flat_map(|state| &state.clip.exposures_v1)
        .any(|key| key.intent.is_some())
    {
        4
    } else if animation.has_exposure_geometry() {
        3
    } else if animation.has_exposures() {
        2
    } else {
        1
    }
}

/// Register unique PNGs, preserving every requested frame and its order in the clip.
pub fn stage_frames(
    session: &ProjectSession,
    paths: &[std::path::PathBuf],
    target: Option<(Uuid, Uuid)>,
) -> Result<Vec<Edit>, String> {
    if paths.len() > MAX_TEXTURES {
        return Err("Too many PNG files".into());
    }
    stage_frame_pngs(session, paths.iter().map(|path| {
        let name = path.file_name().and_then(|name| name.to_str()).ok_or("Invalid PNG path")?;
        let bytes = project::read_limited(path, mir_engine::texture::MAX_TEXTURE_BYTES as u64)?;
        Ok((name.to_owned(), bytes))
    }), target)
}

pub fn stage_frame_pngs(
    session: &ProjectSession,
    pngs: impl IntoIterator<Item = Result<(String, Vec<u8>), String>>,
    target: Option<(Uuid, Uuid)>,
) -> Result<Vec<Edit>, String> {
    let mut ids = BTreeMap::new();
    let mut operations = vec![];
    let mut frames = Vec::new();
    for png in pngs {
        let (name, bytes) = png?;
        let (id, texture) = assets::stage_texture(session, &name, &bytes)?;
        let first_use = !ids.contains_key(&texture.sha256);
        let canonical = *ids.entry(texture.sha256.clone()).or_insert(id);
        frames.push((canonical, [texture.width, texture.height]));
        if first_use && !session.editor.project.textures.contains_key(&id) {
            operations.push(Edit::RegisterTexture { id, texture });
        }
    }
    if !frames.is_empty()
        && let Some((id, state)) = target
    {
        let mut asset = session
            .editor
            .project
            .animation_assets
            .get(&id)
            .cloned()
            .ok_or("Animation asset no longer exists")?;
        let state = asset
            .set
            .states
            .iter_mut()
            .find(|s| s.id == state)
            .ok_or("Animation state no longer exists")?;
        if state.clip.exposures_v1.is_empty() {
            state.clip.frames.extend(frames.into_iter().map(|(id, _)| id));
        } else {
            use mir_editor_core::exposure::exposure_key_id;
            use mir_engine::authoring::FrameExposure;
            let ticks = state.clip.exposures_v1.last().unwrap().ticks;
            let mut ordinal = state.clip.exposures_v1.len();
            for (texture, canvas) in frames {
                let id = loop {
                    let id = exposure_key_id(state.id, ordinal, texture);
                    ordinal += 1;
                    if !state.clip.exposures_v1.iter().any(|key| key.id == id) {
                        break id;
                    }
                };
                let mut key = FrameExposure::new(texture, ticks, canvas);
                key.id = id;
                state.clip.exposures_v1.push(key);
            }
        }
        operations.push(Edit::SetAnimationAsset { id, asset });
    }
    Ok(operations)
}

pub fn export(session: &ProjectSession, entity: Uuid, path: &Path) -> Result<(), String> {
    let project = &session.editor.project;
    let animation = project
        .scene
        .entities
        .iter()
        .find(|e| e.id == entity)
        .and_then(|e| e.animation(project))
        .ok_or("Select an animation set")?;
    write(session, animation, path)
}
pub fn export_asset(session: &ProjectSession, id: Uuid, path: &Path) -> Result<(), String> {
    let asset = session
        .editor
        .project
        .animation_assets
        .get(&id)
        .ok_or("Animation asset no longer exists")?;
    write(session, &asset.set, path)
}
fn write(session: &ProjectSession, animation: &AnimationSet, path: &Path) -> Result<(), String> {
    let project = &session.editor.project;
    let mut textures = BTreeMap::new();
    let mut remaining = mir_engine::package::MAX_PACKAGED_TEXTURE_BYTES;
    for id in animation.textures().collect::<BTreeSet<_>>() {
        let asset = &project.textures[&id];
        let bytes = assets::texture_bytes(&session.root, asset)?;
        remaining = remaining
            .checked_sub(bytes.len())
            .ok_or("Animation images exceed 32 MiB")?;
        textures.insert(
            id,
            Image {
                name: asset.name.clone(),
                png: STANDARD.encode(bytes),
            },
        );
    }
    let bytes = serde_json::to_vec(&File {
        version: version_for(animation),
        animation: animation.clone(),
        textures,
    })
    .map_err(|e| e.to_string())?;
    project::atomic_write(path, &bytes)
}
pub fn import(session: &ProjectSession, target: Uuid, path: &Path) -> Result<Vec<Edit>, String> {
    let mut entity = session
        .editor
        .project
        .scene
        .entities
        .iter()
        .find(|e| e.id == target)
        .filter(|e| {
            e.visual
                .as_ref()
                .is_some_and(|v| v.shape == mir_engine::Shape::Sprite)
        })
        .cloned()
        .ok_or("Select a sprite")?;
    let (mut ops, animation) = read(session, path)?;
    entity.animation_set = Some(animation);
    entity.animation_asset = None;
    ops.push(Edit::Update { entity });
    Ok(ops)
}
pub fn import_asset(session: &ProjectSession, id: Uuid, path: &Path) -> Result<Vec<Edit>, String> {
    let (mut ops, set) = read(session, path)?;
    let name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Animation")
        .to_owned();
    ops.push(Edit::SetAnimationAsset {
        id,
        asset: AnimationAsset { name, set },
    });
    Ok(ops)
}
fn read(session: &ProjectSession, path: &Path) -> Result<(Vec<Edit>, AnimationSet), String> {
    let file: File =
        serde_json::from_slice(&project::read_limited(path, LIMIT)?).map_err(|e| e.to_string())?;
    let mut animation = file.animation;
    let used: BTreeSet<_> = animation.textures().collect();
    let expected_version = version_for(&animation);
    if file.version != expected_version
        || used.len() > MAX_TEXTURES
        || used != file.textures.keys().copied().collect()
    {
        return Err("Unsupported animation file or incomplete texture table".into());
    }
    let mut remap = BTreeMap::new();
    let mut registered = BTreeMap::new();
    let mut ops = vec![];
    let mut remaining = mir_engine::package::MAX_PACKAGED_TEXTURE_BYTES;
    for (old, image) in file.textures {
        let bytes = STANDARD.decode(image.png).map_err(|e| e.to_string())?;
        remaining = remaining
            .checked_sub(bytes.len())
            .ok_or("Animation images exceed 32 MiB")?;
        let (id, texture) = assets::stage_texture(session, &image.name, &bytes)?;
        let first_use = !registered.contains_key(&texture.sha256);
        let canonical = *registered.entry(texture.sha256.clone()).or_insert(id);
        remap.insert(old, canonical);
        if first_use && !session.editor.project.textures.contains_key(&id) {
            ops.push(Edit::RegisterTexture { id, texture });
        }
    }
    for id in animation.start_png.iter_mut().chain(
        animation
            .states
            .iter_mut()
            .flat_map(|state| &mut state.clip.frames),
    ) {
        *id = remap[id];
    }
    for key in animation
        .states
        .iter_mut()
        .flat_map(|state| &mut state.clip.exposures_v1)
    {
        if let Some(intent) = &mut key.intent
            && let Some(original) = &mut intent.original
        {
            if *original != key.texture {
                return Err(format!(
                    "Exposure {} does not match its original drawing",
                    key.id
                ));
            }
            *original = remap[original];
        }
        key.texture = remap[&key.texture];
    }
    Ok((ops, animation))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mir_editor_core::Transaction;
    use mir_engine::{
        Project,
        animation::{Condition, Joint, State, Transition},
        runtime::{Input, Runtime},
    };
    fn apply_edit(session: &mut ProjectSession, operations: Vec<Edit>) {
        session
            .editor
            .apply(&Transaction {
                project_id: session.editor.project.id,
                base_revision: session.editor.revision,
                request_id: Uuid::new_v4(),
                label: String::from("Author animation"),
                operations,
            })
            .unwrap();
    }
    #[test]
    fn exposure_event_file_and_project_reopen_with_the_same_marker() {
        use mir_engine::authoring::FrameExposure;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("Studio");
        let mut project = Project::new("Studio".into(), "empty").unwrap();
        project.events.insert("step".into(), Default::default());
        let mut session = ProjectSession::create(&root, project).unwrap();
        let (id, texture) = assets::stage_texture(
            &session,
            "walk.png",
            include_bytes!("../../mir-engine/tests/fixtures/sprite.png"),
        ).unwrap();
        let mut set = AnimationSet::new("Walk".into(), None, None);
        let mut key = FrameExposure::new(id, 2, [2, 2]);
        key.event = Some("step".into());
        set.states[0].clip.exposures_v1.push(key);
        let asset = AnimationAsset { name: "Walk".into(), set };
        let walker = Uuid::new_v4();
        apply_edit(&mut session, vec![
            Edit::RegisterTexture { id, texture },
            Edit::SetAnimationAsset { id: walker, asset: asset.clone() },
        ]);
        session.save().unwrap();
        let path = temp.path().join("walk.miranim");
        export_asset(&session, walker, &path).unwrap();
        drop(session);
        let session = ProjectSession::open(&root).unwrap();
        assert_eq!(session.editor.project.animation_assets[&walker], asset);
        let (_, imported) = read(&session, &path).unwrap();
        assert_eq!(version_for(&imported), 5);
        assert_eq!(imported, asset.set);
    }

    #[test]
    fn exposure_recovery_retains_both_keys_and_external_edits_until_conflict_is_resolved() {
        use std::fs;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("exposure-recovery");
        let mut session =
            ProjectSession::create(&root, Project::new("Recovery".into(), "empty").unwrap())
                .unwrap();
        let id = Uuid::new_v4();
        let mut asset = AnimationAsset {
            name: "Doors".into(),
            set: AnimationSet::new("Open".into(), None, None),
        };
        let a = temp.path().join("a.png");
        let png =
            include_bytes!("../../../crates/mir-engine/tests/fixtures/architecture-baseline/a.png");
        fs::write(&a, png).unwrap();
        apply_edit(
            &mut session,
            vec![Edit::SetAnimationAsset {
                id,
                asset: asset.clone(),
            }],
        );
        let ops = stage_frames(&session, &[a.clone(), a], Some((id, asset.set.entry))).unwrap();
        apply_edit(&mut session, ops);
        let clip = &mut asset.set.states[0].clip;
        let textures = &session.editor.project.animation_assets[&id].set.states[0]
            .clip
            .frames;
        clip.exposures_v1 = vec![
            mir_engine::authoring::FrameExposure::new(textures[0], 3, [8, 8]),
            mir_engine::authoring::FrameExposure::new(textures[1], 2, [8, 8]),
        ];
        for key in &mut clip.exposures_v1 {
            key.pivot = [3., 4.];
        }
        apply_edit(
            &mut session,
            vec![Edit::SetAnimationAsset {
                id,
                asset: asset.clone(),
            }],
        );
        session.save().unwrap();

        let path = root
            .join("assets/animations")
            .join(format!("{id}.miranimset"));
        let original = fs::read(&path).unwrap();
        let mut next = session.editor.clone();
        asset.set.states[0].clip.exposures_v1[0].ticks = 4;
        next.apply(&Transaction {
            project_id: next.project.id,
            base_revision: next.revision,
            request_id: Uuid::new_v4(),
            label: "Extend first exposure".into(),
            operations: vec![Edit::SetAnimationAsset {
                id,
                asset: asset.clone(),
            }],
        })
        .unwrap();
        session.commit_editor(next).unwrap();
        let mut external = original.clone();
        external.extend_from_slice(b"\n");
        fs::write(&path, &external).unwrap();
        assert!(
            session
                .save()
                .unwrap_err()
                .contains("External file changed")
        );
        drop(session);
        let recovery_path = root.join(".mir/recovery/session.json");
        let recovery = fs::read(&recovery_path).unwrap();
        let error = ProjectSession::open(&root)
            .err()
            .expect("external change conflicts with recovery");
        assert!(
            error.contains("External file changes conflict with recovery"),
            "{error}"
        );
        assert_eq!(fs::read(&path).unwrap(), external);
        assert_eq!(fs::read(&recovery_path).unwrap(), recovery);

        fs::write(&path, original).unwrap();
        let mut recovered = ProjectSession::open(&root).unwrap();
        assert!(recovered.recovered);
        assert_eq!(recovered.editor.project.animation_assets[&id], asset);
        let keys = &asset.set.states[0].clip.exposures_v1;
        assert_ne!(keys[0].id, keys[1].id);
        assert_eq!(keys[0].texture, keys[1].texture);
        assert_eq!(
            crate::texture_bytes(
                &recovered.root,
                &recovered.editor.project.textures[&keys[0].texture],
            )
            .unwrap(),
            png
        );
        recovered.save().unwrap();
        drop(recovered);
        let reopened = ProjectSession::open(&root).unwrap();
        assert!(!reopened.recovered);
        assert_eq!(reopened.editor.project.animation_assets[&id], asset);
    }

    #[test]
    fn importing_multiple_pngs_appends_ordered_frames_to_the_selected_state_in_one_edit() {
        let temp = tempfile::tempdir().unwrap();
        let mut session = ProjectSession::create(
            &temp.path().join("Assets"),
            Project::new("Assets".into(), "empty").unwrap(),
        )
        .unwrap();
        let id = Uuid::new_v4();
        let asset = AnimationAsset {
            name: "Lamp".into(),
            set: AnimationSet::new("On".into(), None, None),
        };
        let state = asset.set.entry;
        apply_edit(&mut session, vec![Edit::SetAnimationAsset { id, asset }]);
        let paths = [temp.path().join("a.png"), temp.path().join("b.png")];
        for path in &paths {
            std::fs::write(
                path,
                include_bytes!("../../../crates/mir-engine/tests/fixtures/sprite.png"),
            )
            .unwrap();
        }
        let ops = stage_frames(&session, &paths, Some((id, state))).unwrap();
        apply_edit(&mut session, ops);
        let clip = &session.editor.project.animation_assets[&id].set.states[0].clip;
        assert_eq!(clip.frames.len(), 2);
        assert_eq!(clip.frames[0], clip.frames[1]);
        assert_eq!(session.editor.project.textures.len(), 1);
        session.editor.undo(session.editor.revision).unwrap();
        assert!(
            session.editor.project.animation_assets[&id].set.states[0]
                .clip
                .frames
                .is_empty()
        );
        assert!(session.editor.project.textures.is_empty());
    }
    #[test]
    fn standalone_asset_reopens_edits_shared_instances_and_bakes_referenced_frames() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("Studio");
        let mut session =
            ProjectSession::create(&root, Project::new("Studio".into(), "starter-2d").unwrap())
                .unwrap();
        let (png, texture) = assets::stage_texture(
            &session,
            "poster.png",
            include_bytes!("../../../crates/mir-engine/tests/fixtures/sprite.png"),
        )
        .unwrap();
        let mut asset = AnimationAsset {
            name: "Keeper".into(),
            set: AnimationSet::new("Idle".into(), None, Some(png)),
        };
        asset.set.states[0].clip.frames.push(png);
        let id = Uuid::new_v4();
        apply_edit(
            &mut session,
            vec![
                Edit::RegisterTexture { id: png, texture },
                Edit::SetAnimationAsset {
                    id,
                    asset: asset.clone(),
                },
            ],
        );
        session.save().unwrap();
        let path = temp.path().join("keeper.miranim");
        export_asset(&session, id, &path).unwrap();
        drop(session);
        let mut session = ProjectSession::open(&root).unwrap();
        assert_eq!(session.editor.project.animation_assets[&id], asset);
        assert!(
            session
                .editor
                .project
                .scene
                .entities
                .iter()
                .all(|e| e.animation_asset.is_none())
        );
        let mut copy = session.editor.project.scene.entities[0].clone();
        copy.id = Uuid::new_v4();
        let scene = session.editor.project.scene.id;
        let target = session.editor.project.scene.entities[0].id;
        apply_edit(
            &mut session,
            vec![
                Edit::Create {
                    entity: copy.clone(),
                },
                Edit::LinkAnimationAsset {
                    scene,
                    entity: target,
                    asset: Some(id),
                },
                Edit::LinkAnimationAsset {
                    scene,
                    entity: copy.id,
                    asset: Some(id),
                },
            ],
        );
        asset.set.states[0].clip.fps = 31.;
        apply_edit(
            &mut session,
            vec![Edit::SetAnimationAsset {
                id,
                asset: asset.clone(),
            }],
        );
        for entity in [target, copy.id] {
            let p = &session.editor.project;
            assert_eq!(
                p.scene
                    .entities
                    .iter()
                    .find(|e| e.id == entity)
                    .unwrap()
                    .animation(p)
                    .unwrap()
                    .states[0]
                    .clip
                    .fps,
                31.
            );
        }
        let imported = Uuid::new_v4();
        let ops = import_asset(&session, imported, &path).unwrap();
        apply_edit(&mut session, ops);
        assert_eq!(
            session.editor.project.animation_assets[&imported].name,
            "keeper"
        );
        session.editor.undo(session.editor.revision).unwrap();
        assert!(
            !session
                .editor
                .project
                .animation_assets
                .contains_key(&imported)
        );
        session.save().unwrap();
        drop(session);
        let session = ProjectSession::open(&root).unwrap();
        let game = assets::game_package(&session.root, &session.editor.project).unwrap();
        game.validate().unwrap();
        assert!(game.project.animation_assets.is_empty());
        assert!(game.textures.contains_key(&png));
        for id in [target, copy.id] {
            let e = game
                .project
                .scene
                .entities
                .iter()
                .find(|e| e.id == id)
                .unwrap();
            assert_eq!(e.animation_set.as_ref(), Some(&asset.set));
            assert!(e.animation_asset.is_none());
        }
        let mut rt = Runtime::new(&session.editor.project).unwrap();
        rt.step(0.016, Input::default());
        for id in [target, copy.id] {
            assert_eq!(
                rt.snapshot()
                    .entities
                    .iter()
                    .find(|e| e.id == id)
                    .unwrap()
                    .visual
                    .as_ref()
                    .unwrap()
                    .texture,
                Some(png)
            );
        }
    }
    #[test]
    fn portable_rig_and_state_graph_survive_import_undo_reopen_and_packaging() {
        let tmp = tempfile::tempdir().unwrap();
        let make = |name: &str| {
            ProjectSession::create(
                &tmp.path().join(name),
                Project::new(name.into(), "starter-2d").unwrap(),
            )
            .unwrap()
        };
        let mut a = make("A");
        let png = include_bytes!("../../../crates/mir-engine/tests/fixtures/sprite.png");
        let (_, asset) = assets::stage_texture(&a, "sprite.png", png).unwrap();
        let id = Uuid::new_v4();
        let mut entity = a.editor.project.scene.entities[0].clone();
        let mut set = AnimationSet::new("Idle".into(), None, Some(id));
        let mut step = State::new("Run".into());
        step.clip.frames = vec![id, id];
        step.clip.looping = false;
        set.states[0].transitions.push(Transition {
            target: step.id,
            condition: Condition::Move,
            enabled: true,
        });
        set.states.push(step);
        set.joints = vec![
            Joint {
                point: [0.5, 0.3],
                parent: None,
            },
            Joint {
                point: [0.5, 0.7],
                parent: Some(0),
            },
        ];
        entity.animation_set = Some(set.clone());
        let apply = |s: &mut ProjectSession, ops| {
            s.editor
                .apply(&Transaction {
                    project_id: s.editor.project.id,
                    base_revision: s.editor.revision,
                    request_id: Uuid::new_v4(),
                    label: "Set".into(),
                    operations: ops,
                })
                .unwrap()
        };
        apply(
            &mut a,
            vec![
                Edit::RegisterTexture { id, texture: asset },
                Edit::Update {
                    entity: entity.clone(),
                },
            ],
        );
        let file = tmp.path().join("walk.miranim");
        export(&a, entity.id, &file).unwrap();
        let mut b = make("B");
        let target = b.editor.project.scene.entities[0].id;
        let ops = import(&b, target, &file).unwrap();
        apply(&mut b, ops);
        let restored = b.editor.project.scene.entities[0]
            .animation_set
            .clone()
            .unwrap();
        assert_eq!(restored.joints, set.joints);
        assert_eq!(restored.states[0].transitions, set.states[0].transitions);
        let remapped = restored.start_png.unwrap();
        assert_ne!(remapped, id);
        assert_eq!(restored.states[1].clip.frames, [remapped, remapped]);
        b.editor.undo(b.editor.revision).unwrap();
        assert!(b.editor.project.scene.entities[0].animation_set.is_none());
        assert!(!b.editor.project.textures.contains_key(&remapped));
        b.editor.redo(b.editor.revision).unwrap();
        b.save().unwrap();
        let root = b.root.clone();
        drop(b);
        let b = ProjectSession::open(&root).unwrap();
        let game = assets::game_package(&b.root, &b.editor.project).unwrap();
        game.validate().unwrap();
        let mut rt = Runtime::new(&game.project).unwrap();
        rt.step(
            0.016,
            Input {
                move_x: 1.,
                ..Default::default()
            },
        );
        assert_eq!(
            rt.snapshot().entities[0].visual.as_ref().unwrap().texture,
            Some(remapped)
        );
        let mut cycle = restored;
        cycle.joints[0].parent = Some(1);
        assert!(cycle.validate(&b.editor.project).is_err());
    }
}
