use super::*;

fn project() -> Project {
    let mut project = Project::new("Prefabs".into(), "empty").unwrap();
    project.settings.two_dimensional = true;
    project
}

/// A two-node prefab: a group root and a coloured sprite child.
fn lamp(project: &mut Project, max_instances: u16) -> Uuid {
    let mut root = Entity::empty("Lamp", [0.; 3]);
    root.group = true;
    let mut bulb = Entity::sprite("Bulb", [0., 1., 0.], [1.; 3], [1., 0., 0., 1.]);
    bulb.parent = Some(root.id);
    let id = Uuid::new_v4();
    project.prefabs.insert(
        id,
        Prefab {
            id,
            name: format!("Lamp {}", project.prefabs.len()),
            max_instances,
            entities: vec![root, bulb],
        },
    );
    id
}

fn place(project: &mut Project, prefab: Uuid, x: f32) -> Uuid {
    let root = Uuid::new_v4();
    let transform = Transform {
        position: [x, 0., 0.],
        ..Default::default()
    };
    let nodes = materialize(
        &project.prefabs[&prefab],
        root,
        transform,
        None,
        &project.components,
    )
    .unwrap();
    project.scene.entities.extend(nodes);
    root
}

fn color(project: &Project, root: Uuid) -> [f32; 4] {
    let members = instance_members(&project.scene.entities, &project.prefabs, root);
    project
        .scene
        .entities
        .iter()
        .find(|e| members.contains(&e.id) && e.visual.is_some())
        .unwrap()
        .visual
        .as_ref()
        .unwrap()
        .color
}

#[test]
fn materialize_is_deterministic_and_links_every_node() {
    let mut p = project();
    let lamp = lamp(&mut p, 0);
    let root = Uuid::from_u128(7);
    let a = materialize(
        &p.prefabs[&lamp],
        root,
        Transform::default(),
        None,
        &p.components,
    )
    .unwrap();
    let b = materialize(
        &p.prefabs[&lamp],
        root,
        Transform::default(),
        None,
        &p.components,
    )
    .unwrap();
    assert_eq!(a, b);
    assert_eq!(a[0].id, root);
    assert_eq!(a[1].id, derive_id(root, p.prefabs[&lamp].entities[1].id));
    assert_eq!(a[1].parent, Some(root));
    assert!(a.iter().all(|e| e.prefab.as_ref().unwrap().prefab == lamp));
    p.scene.entities.extend(a);
    p.validate().unwrap();
}

#[test]
fn overrides_report_leaves_and_skip_identity_and_root_placement() {
    let mut p = project();
    let lamp = lamp(&mut p, 0);
    let root = place(&mut p, lamp, 3.);
    let source = &p.prefabs[&lamp];
    let mut moved = p.scene.entities[0].clone();
    moved.transform.position = [9., 9., 0.];
    moved.name = "Renamed".into();
    let found = overrides(
        &moved.flat_document(),
        &source.entities[0].flat_document(),
        true,
    );
    assert_eq!(found, vec!["/name".to_string()]);
    let mut bulb = p.scene.entities[1].clone();
    bulb.visual.as_mut().unwrap().color = [0., 1., 0., 1.];
    bulb.transform.position[0] = 2.;
    let mut source_bulb = source.entities[1].clone();
    source_bulb.id = bulb.id;
    source_bulb.parent = bulb.parent;
    let found = overrides(&bulb.flat_document(), &source_bulb.flat_document(), false);
    assert_eq!(
        found,
        vec![
            "/transform/position".to_string(),
            "/visual/color".to_string()
        ]
    );
    // An edit through record_overrides computes the same list against the remapped source.
    let index = p
        .scene
        .entities
        .iter()
        .position(|e| e.id == bulb.id)
        .unwrap();
    p.scene.entities[index] = bulb;
    record_overrides(&mut p.scene.entities, &p.prefabs, &p.components, index);
    assert_eq!(
        p.scene.entities[index].prefab.as_ref().unwrap().overrides,
        vec![
            "/transform/position".to_string(),
            "/visual/color".to_string()
        ]
    );
    assert!(instance_root(&p.scene.entities, &p.prefabs, p.scene.entities[index].id) == Some(root));
}

#[test]
fn resync_follows_source_colour_and_keeps_overrides() {
    let mut p = project();
    let lamp = lamp(&mut p, 0);
    let plain = place(&mut p, lamp, 0.);
    let custom = place(&mut p, lamp, 4.);
    let index = p.scene.entities.iter().position(|e| {
        e.prefab
            .as_ref()
            .is_some_and(|l| l.node == p.prefabs[&lamp].entities[1].id)
            && instance_root(&p.scene.entities, &p.prefabs, e.id) == Some(custom)
    });
    let index = index.unwrap();
    p.scene.entities[index].visual.as_mut().unwrap().color = [0., 0., 1., 1.];
    record_overrides(&mut p.scene.entities, &p.prefabs, &p.components, index);
    p.prefabs.get_mut(&lamp).unwrap().entities[1]
        .visual
        .as_mut()
        .unwrap()
        .color = [1., 1., 0., 1.];
    resync(&mut p, lamp).unwrap();
    assert_eq!(color(&p, plain), [1., 1., 0., 1.]);
    assert_eq!(color(&p, custom), [0., 0., 1., 1.]);
    // Placement survives.
    assert_eq!(
        p.scene
            .entities
            .iter()
            .find(|e| e.id == custom)
            .unwrap()
            .transform
            .position,
        [4., 0., 0.]
    );
    p.validate().unwrap();
}

#[test]
fn resync_adds_and_removes_nodes_clearing_references() {
    let mut p = project();
    let lamp = lamp(&mut p, 0);
    let root = place(&mut p, lamp, 0.);
    // A scene camera targets the bulb; an unlinked child hangs under the bulb.
    let bulb = p.scene.entities[1].id;
    let mut camera = Entity::empty("Camera", [0.; 3]);
    camera.camera = Some(crate::camera::Camera2D {
        target: Some(bulb),
        ..Default::default()
    });
    let mut extra = Entity::sprite("Sticker", [0.; 3], [1.; 3], [1.; 4]);
    extra.parent = Some(bulb);
    let extra_id = extra.id;
    p.scene.entities.extend([camera, extra]);
    // The bulb sits in a scene folder too.
    p.scene
        .folders
        .insert("Lights".into(), BTreeSet::from([bulb, extra_id]));
    p.validate().unwrap();
    let source = p.prefabs.get_mut(&lamp).unwrap();
    let root_node = source.entities[0].id;
    let mut shade = Entity::sprite("Shade", [0., 2., 0.], [1.; 3], [0.5; 4]);
    shade.parent = Some(root_node);
    let shade_node = shade.id;
    source.entities.remove(1);
    source.entities.push(shade);
    resync(&mut p, lamp).unwrap();
    p.validate().unwrap();
    assert!(p.scene.entities.iter().all(|e| e.id != bulb));
    assert_eq!(p.scene.folders["Lights"], BTreeSet::from([extra_id]));
    let added = derive_id(root, shade_node);
    let shade = p.scene.entities.iter().find(|e| e.id == added).unwrap();
    assert_eq!(shade.parent, Some(root));
    assert!(
        p.scene
            .entities
            .iter()
            .find(|e| e.camera.is_some())
            .unwrap()
            .camera
            .unwrap()
            .target
            .is_none()
    );
    // The unlinked child moved to the removed node's parent.
    assert_eq!(
        p.scene
            .entities
            .iter()
            .find(|e| e.id == extra_id)
            .unwrap()
            .parent,
        Some(root)
    );
}

#[test]
fn nested_prefabs_resync_two_levels() {
    let mut p = project();
    let lamp = lamp(&mut p, 0);
    // A street prefab holds two lamp instances.
    let mut street_root = Entity::empty("Street", [0.; 3]);
    street_root.group = true;
    let street_root_id = street_root.id;
    let mut street = vec![street_root];
    for x in [0., 2.] {
        let mut nodes = materialize(
            &p.prefabs[&lamp],
            Uuid::new_v4(),
            Transform {
                position: [x, 0., 0.],
                ..Default::default()
            },
            Some(street_root_id),
            &p.components,
        )
        .unwrap();
        street.append(&mut nodes);
    }
    let street_id = Uuid::new_v4();
    p.prefabs.insert(
        street_id,
        Prefab {
            id: street_id,
            name: "Street".into(),
            max_instances: 0,
            entities: street,
        },
    );
    let placed = place(&mut p, street_id, 10.);
    p.validate().unwrap();
    assert_eq!(dependants(&p.prefabs, lamp), vec![lamp, street_id]);
    p.prefabs.get_mut(&lamp).unwrap().entities[1]
        .visual
        .as_mut()
        .unwrap()
        .color = [0., 1., 1., 1.];
    resync(&mut p, lamp).unwrap();
    p.validate().unwrap();
    let colours: Vec<_> = p
        .scene
        .entities
        .iter()
        .filter(|e| instance_root(&p.scene.entities, &p.prefabs, e.id) == Some(placed))
        .filter_map(|e| e.visual.as_ref().map(|v| v.color))
        .collect();
    assert_eq!(colours, vec![[0., 1., 1., 1.]; 2]);
    // A scene instance links only to its outermost prefab.
    assert!(
        p.scene
            .entities
            .iter()
            .filter_map(|e| e.prefab.as_ref())
            .all(|l| l.prefab == street_id)
    );
}

#[test]
fn cycles_and_deep_nesting_are_refused() {
    let mut p = project();
    let a = lamp(&mut p, 0);
    let b = lamp(&mut p, 0);
    // a contains b and b contains a.
    let link = |prefab: Uuid, node: Uuid| PrefabLink {
        prefab,
        node,
        overrides: Vec::new(),
    };
    let a_root = p.prefabs[&a].entities[0].id;
    let b_root = p.prefabs[&b].entities[0].id;
    p.prefabs.get_mut(&a).unwrap().entities[1].prefab = Some(link(b, b_root));
    p.prefabs.get_mut(&b).unwrap().entities[1].prefab = Some(link(a, a_root));
    assert!(
        cycle_check(&p.prefabs)
            .unwrap_err()
            .contains("contains itself")
    );
    // A chain deeper than the limit.
    let mut chain = BTreeMap::new();
    let ids: Vec<Uuid> = (0..=MAX_PREFAB_DEPTH).map(|_| Uuid::new_v4()).collect();
    for (i, id) in ids.iter().enumerate() {
        let mut node = Entity::empty("Node", [0.; 3]);
        node.id = Uuid::from_u128(i as u128 + 1);
        if let Some(inner) = ids.get(i + 1) {
            node.prefab = Some(link(*inner, Uuid::from_u128(i as u128 + 2)));
        }
        chain.insert(
            *id,
            Prefab {
                id: *id,
                name: format!("Level {i}"),
                max_instances: 0,
                entities: vec![node],
            },
        );
    }
    assert!(cycle_check(&chain).unwrap_err().contains("levels deep"));
}

#[test]
fn diagnostics_report_stale_overrides_and_drift() {
    let mut p = project();
    let lamp = lamp(&mut p, 0);
    place(&mut p, lamp, 0.);
    let bulb = 1;
    p.scene.entities[bulb]
        .prefab
        .as_mut()
        .unwrap()
        .overrides
        .push("/components/Gone/value".into());
    p.scene.entities[bulb].visual.as_mut().unwrap().color = [0.2; 4];
    let found = p.diagnostics();
    assert!(found.iter().any(|d| d.kind == DiagnosticKind::StaleOverride
        && d.pointer.as_deref() == Some("/components/Gone/value")));
    assert!(
        found
            .iter()
            .any(|d| d.kind == DiagnosticKind::Drift
                && d.pointer.as_deref() == Some("/visual/color"))
    );
}

#[test]
fn links_and_placed_only_prefabs_never_change_the_game_id() {
    let mut p = project();
    let lamp = lamp(&mut p, 0);
    place(&mut p, lamp, 1.);
    p.validate().unwrap();
    let mut flat = p.clone();
    flat.prefabs.clear();
    for e in &mut flat.scene.entities {
        e.prefab = None;
    }
    let id = crate::runtime::checkpoint::game_id(&p).unwrap();
    assert_eq!(id, crate::runtime::checkpoint::game_id(&flat).unwrap());
    // A spawnable prefab is part of the game.
    p.prefabs.get_mut(&lamp).unwrap().max_instances = 2;
    p.validate().unwrap();
    assert_ne!(id, crate::runtime::checkpoint::game_id(&p).unwrap());
    // The saved project keeps prefabs and links.
    let saved = serde_json::to_string(&p).unwrap();
    let back: Project = serde_json::from_str(&saved).unwrap();
    assert_eq!(back, p);
}

#[test]
fn spawnable_prefabs_refuse_scene_only_content_and_overflowing_capacity() {
    let mut p = project();
    let lamp = lamp(&mut p, 4);
    p.validate().unwrap();
    p.prefabs.get_mut(&lamp).unwrap().entities[1].camera = Some(Default::default());
    let error = p.validate().unwrap_err();
    assert!(error.contains("cannot hold camera"), "{error}");
    p.prefabs.get_mut(&lamp).unwrap().entities[1].camera = None;
    p.prefabs.get_mut(&lamp).unwrap().max_instances = MAX_PREFAB_INSTANCES;
    p.settings.max_entities = 1000;
    let error = p.validate().unwrap_err();
    assert!(error.contains("entity budget"), "{error}");
}

#[test]
fn spawnable_prefab_scripts_count_against_max_spawn_scripts() {
    let mut p = project();
    p.settings.max_entities = 4096;
    p.scripts.insert("scripts/bulb.rs".into(), "// bulb".into());
    let lamp = lamp(&mut p, MAX_SPAWN_SCRIPTS as u16);
    p.prefabs.get_mut(&lamp).unwrap().entities[1].script = Some("scripts/bulb.rs".into());
    p.validate().unwrap();
    let error = {
        let prefab = p.prefabs.get_mut(&lamp).unwrap();
        prefab.max_instances += 1;
        p.validate().unwrap_err()
    };
    assert!(error.contains("script instances"), "{error}");
}

#[test]
fn settings_errors_are_not_reported_as_prefab_errors() {
    let mut plain = project();
    plain.settings.time.timers = 0;
    let expected = plain.validate().unwrap_err();
    assert!(expected.starts_with("time.timers"), "{expected}");
    let mut with_prefab = plain.clone();
    lamp(&mut with_prefab, 0);
    assert_eq!(with_prefab.validate().unwrap_err(), expected);
}
