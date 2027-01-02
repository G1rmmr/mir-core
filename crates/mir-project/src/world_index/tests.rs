use super::*;
use mir_engine::{Project, tilemap};
use serde_json::{Value, json};

fn tile(local: [u8; 2]) -> RegionTile {
    RegionTile {
        local,
        layer: Layer::Ground,
        texture: None,
        region: None,
        scene_order: None,
    }
}

fn region_at(cell: [i32; 2]) -> Region {
    let (coord, local) = RegionCoord::of_cell(cell);
    Region {
        coord,
        tiles: vec![tile(local)],
    }
}

fn change_json(path: &Path, f: impl FnOnce(&mut Value)) {
    let mut data: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    f(&mut data);
    fs::write(path, serde_json::to_vec(&data).unwrap()).unwrap();
}

#[test]
fn world_index_negative_boundary_and_extreme_cells_reopen_independently() {
    let temp = tempfile::tempdir().unwrap();
    let destination = temp.path().join("large-world");
    let id = Uuid::from_u128(1);
    let mut regions: BTreeMap<RegionCoord, Vec<RegionTile>> = BTreeMap::new();
    let cells = (-48..48)
        .flat_map(|y| (-48..48).map(move |x| [x, y]))
        .chain([
            [-64, -65],
            [64, 63],
            [i32::MIN, i32::MAX],
            [i32::MAX, i32::MIN],
        ]);
    let mut count = 0;
    for cell in cells {
        let (coord, local) = RegionCoord::of_cell(cell);
        assert_eq!(coord.cell(local).unwrap(), cell);
        regions.entry(coord).or_default().push(tile(local));
        count += 1;
    }
    assert_eq!(RegionCoord::of_cell([-64, -65]).0.indices(), [-1, -2]);
    assert_eq!(RegionCoord::of_cell([-64, -65]).1, [0, 63]);
    assert!(count > MAX_TILES);
    WorldIndex::create(
        &destination,
        id,
        tilemap::defaults(),
        BTreeMap::new(),
        regions.iter().rev().map(|(coord, tiles)| Region {
            coord: *coord,
            tiles: tiles.clone(),
        }),
    )
    .unwrap();

    let reopened = WorldIndex::open(&destination).unwrap();
    assert_eq!(reopened.world_id(), id);
    assert_eq!(
        reopened.regions().map(|(_, count)| count).sum::<usize>(),
        count
    );
    assert_eq!(
        reopened
            .regions()
            .map(|(coord, _)| coord)
            .collect::<Vec<_>>(),
        regions.keys().copied().collect::<Vec<_>>()
    );
    for (coord, tiles) in &regions {
        assert_eq!(reopened.read_region(*coord).unwrap().unwrap().tiles, *tiles);
    }
    // Reopening the index and reading one region cannot depend on other files.
    let extreme = RegionCoord::of_cell([i32::MIN, i32::MAX]).0;
    fs::write(destination.join(extreme.path()), b"invalid region").unwrap();
    let reopened = WorldIndex::open(&destination).unwrap();
    let central = RegionCoord::of_cell([0, 0]).0;
    assert_eq!(
        reopened.read_region(central).unwrap().unwrap().tiles,
        regions[&central]
    );
    assert!(reopened.read_region(extreme).is_err());
    let missing = RegionCoord::of_cell([64_000, 64_000]).0;
    assert_eq!(reopened.read_region(missing).unwrap(), None);
}

#[test]
fn world_index_scene_conversion_restores_original_bytes_and_clip_keys() {
    let temp = tempfile::tempdir().unwrap();
    let destination = temp.path().join("scene-world");
    let texture = Uuid::from_u128(3);
    let alternate = Uuid::from_u128(4);
    let mut scene = Project::new("Tile scene".into(), "empty").unwrap().scene;
    let rect = TextureRegion {
        x: 1,
        y: 2,
        width: 3,
        height: 4,
    };
    // Deliberately interleave two owning regions. The layer definitions and
    // tile array order both contribute to the original scene document.
    scene.layers.reverse();
    scene.tiles = vec![
        Tile {
            cell: [0, 0],
            layer: Layer::Ground,
            texture: Some(texture),
            region: Some(rect),
        },
        Tile {
            cell: [-1, 2],
            layer: Layer::Background,
            texture: None,
            region: None,
        },
        Tile {
            cell: [2, 0],
            layer: Layer::Ground,
            texture: Some(alternate),
            region: None,
        },
    ];
    scene.tile_clips.insert(
        texture,
        FrameClip {
            frames: vec![texture, alternate],
            fps: 6.,
            looping: true,
            exposures_v1: vec![],
        },
    );
    let original = serde_json::to_vec(&scene).unwrap();
    WorldIndex::from_scene(&destination, &scene).unwrap();
    let reopened = WorldIndex::open(&destination).unwrap();
    assert_eq!(reopened.tile_clips(), &scene.tile_clips);
    scene.tiles.clear();
    scene.layers.clear();
    scene.tile_clips.clear();
    reopened.restore_scene_tiles(&mut scene).unwrap();
    assert_eq!(serde_json::to_vec(&scene).unwrap(), original);

    let coord = RegionCoord::of_cell([0, 0]).0;
    change_json(&destination.join(coord.path()), |data| {
        data["tiles"][1]["scene_order"] = data["tiles"][0]["scene_order"].clone();
    });
    assert!(reopened.restore_scene_tiles(&mut scene).is_err());
    assert_eq!(serde_json::to_vec(&scene).unwrap(), original);
}

#[test]
fn world_index_rejects_invalid_versions_owners_and_tile_references() {
    let temp = tempfile::tempdir().unwrap();
    let destination = temp.path().join("world");
    let id = Uuid::from_u128(1);
    let region = region_at([-1, 0]);
    WorldIndex::create(
        &destination,
        id,
        tilemap::defaults(),
        BTreeMap::new(),
        [region.clone()],
    )
    .unwrap();
    let path = destination.join(region.coord.path());
    let original = fs::read(&path).unwrap();
    let reopened = WorldIndex::open(&destination).unwrap();
    for (field, value) in [
        ("version", json!(2)),
        ("world", json!(Uuid::from_u128(9))),
        ("coord", json!([0, 0])),
        ("tiles", json!([])),
    ] {
        fs::write(&path, &original).unwrap();
        change_json(&path, |data| data[field] = value);
        assert!(reopened.read_region(region.coord).is_err(), "{field}");
    }
    for (field, value) in [("local", json!([64, 0])), ("layer", json!({"custom": 100}))] {
        fs::write(&path, &original).unwrap();
        change_json(&path, |data| data["tiles"][0][field] = value);
        assert!(reopened.read_region(region.coord).is_err(), "{field}");
    }
    let index = destination.join(INDEX_NAME);
    let original = fs::read(&index).unwrap();
    change_json(&index, |data| data["version"] = json!(0));
    assert!(WorldIndex::open(&destination).is_err());
    fs::write(&index, original).unwrap();
    change_json(&index, |data| {
        data["regions"][0]["coord"] = json!([i32::MAX, 0])
    });
    assert!(WorldIndex::open(&destination).is_err());
}

#[test]
fn world_index_publication_keeps_existing_data_and_discards_failed_staging() {
    let temp = tempfile::tempdir().unwrap();
    let destination = temp.path().join("world");
    let id = Uuid::from_u128(1);
    let region = region_at([0, 0]);
    let create = |regions| {
        WorldIndex::create(
            &destination,
            id,
            tilemap::defaults(),
            BTreeMap::new(),
            regions,
        )
    };
    assert!(create(vec![region.clone(), region.clone()]).is_err());
    assert!(!destination.exists());
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 0);

    // Another writer reserves the target name after the initial check.
    let racing_iter = std::iter::once_with(|| {
        fs::create_dir(&destination).unwrap();
        fs::write(destination.join("my-data"), b"keep").unwrap();
        region.clone()
    });
    let result = WorldIndex::create(
        &destination,
        id,
        tilemap::defaults(),
        BTreeMap::new(),
        racing_iter,
    );
    assert!(result.is_err());
    assert_eq!(fs::read(destination.join("my-data")).unwrap(), b"keep");
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
    assert!(create(vec![region]).is_err());
}

#[cfg(unix)]
#[test]
fn world_index_does_not_follow_region_links() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let destination = temp.path().join("world");
    let region = region_at([0, 0]);
    let id = Uuid::from_u128(1);
    WorldIndex::create(
        &destination,
        id,
        tilemap::defaults(),
        BTreeMap::new(),
        [region.clone()],
    )
    .unwrap();
    let path = destination.join(region.coord.path());
    let external = temp.path().join("external-file");
    fs::rename(&path, &external).unwrap();
    symlink(&external, &path).unwrap();
    let reopened = WorldIndex::open(&destination).unwrap();
    assert!(reopened.read_region(region.coord).is_err());
}

#[test]
fn damaged_reference_versions_and_ownership_are_not_inferred() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("crossing");
    let mut scene = Project::new("Dock".into(), "empty").unwrap().scene;
    scene.entities = vec![Entity::sprite("Edge", [64., 5., 0.], [2., 1., 1.], [1.; 4])];
    WorldIndex::from_scene(&root, &scene).unwrap();
    let index = root.join(INDEX_NAME);
    let original = fs::read(&index).unwrap();
    change_json(&index, |doc| doc["references"]["version"] = json!(999));
    assert!(WorldIndex::open(&root).is_err());
    fs::write(&index, &original).unwrap();
    change_json(&index, |doc| {
        doc["references"]["objects"][0]["owner"] = json!([0, 0])
    });
    assert!(WorldIndex::open(&root).unwrap().restore_scene().is_err());
    fs::write(&index, &original).unwrap();
    let path = root.join(RegionCoord([0, 0]).path());
    change_json(&path, |doc| doc["references"] = json!([]));
    // A correct file checksum cannot substitute for a valid boundary link.
    change_json(&index, |doc| {
        doc["regions"][0]["digest"] = json!(digest(&fs::read(&path).unwrap()))
    });
    assert!(WorldIndex::open(&root).unwrap().restore_scene().is_err());
}
