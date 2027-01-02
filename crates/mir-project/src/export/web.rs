use super::{PackagePlan, Project, project};
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

const BROWSER_FILES: &[(&str, &[u8])] = &[
    (
        "index.html",
        include_bytes!("../../../../apps/mir-web-runtime/web/preview.html"),
    ),
    (
        "preview.js",
        include_bytes!("../../../../apps/mir-web-runtime/web/preview.js"),
    ),
    (
        "runtime-worker.js",
        include_bytes!("../../../../apps/mir-web-runtime/web/runtime-worker.js"),
    ),
    (
        "preview.css",
        include_bytes!("../../../../apps/mir-web-runtime/web/preview.css"),
    ),
];

pub fn web(
    document: &Project,
    root: &Path,
    runtime: &Path,
    output: &Path,
) -> Result<PathBuf, String> {
    write_site(document, root, runtime, output, true)
}

/// Diagnostic loopback site. Its game data lacks the distribution pool plan.
pub fn web_preview(document: &Project, root: &Path, runtime: &Path, output: &Path) -> Result<PathBuf, String> {
    write_site(document, root, runtime, output, false)
}

fn write_site(document: &Project, root: &Path, runtime: &Path, output: &Path, distribution: bool) -> Result<PathBuf, String> {
    let span = tracing::info_span!("mir.web_export", output = %output.display());
    let _scope = span.enter();
    let name = output.file_name().ok_or("Choose a web export directory")?;
    let parent = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = parent.canonicalize().map_err(|error| error.to_string())?;
    let output = parent.join(name);
    match fs::symlink_metadata(&output) {
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.to_string()),
        Ok(_) => return Err("Web export needs a new directory".into()),
    }

    let read_runtime = |name| {
        project::read_limited(&runtime.join(name), 64 * 1024 * 1024).map_err(|error| {
            format!("Browser player {name}: {error}. Build it with scripts/build-web.sh.")
        })
    };
    let javascript = read_runtime("mir_web_runtime.js")?;
    let wasm = read_runtime("mir_web_runtime_bg.wasm")?;
    if javascript.is_empty() || !wasm.starts_with(b"\0asm\x01\0\0\0") {
        return Err("Browser player files are incomplete or invalid".into());
    }

    // An older browser player without atlas support still gets one PNG per texture.
    #[cfg(not(target_arch = "wasm32"))]
    let atlas = mir_engine::package::web_player_reads_atlas(&wasm, &javascript);
    #[cfg(target_arch = "wasm32")]
    let atlas = false;
    let (mut game, report) = PackagePlan::for_web(document, atlas)?.build(root)?;
    if distribution {
        #[cfg(not(target_arch = "wasm32"))]
        let reads_plan = mir_engine::package::web_player_reads_pool_plan(&wasm, &javascript);
        #[cfg(target_arch = "wasm32")]
        let reads_plan = false;
        super::prepare_distribution(&mut game, &report, reads_plan)?;
    }
    #[cfg(not(target_arch = "wasm32"))]
    mir_engine::package::check_web_player_features(&game.project, &wasm, &javascript)?;
    let staging = tempfile::Builder::new()
        .prefix(".mir-web-")
        .tempdir_in(&parent)
        .map_err(|error| error.to_string())?;
    let stage = staging.path();
    fs::create_dir(stage.join("wasm")).map_err(|error| error.to_string())?;
    for &(path, bytes) in BROWSER_FILES {
        fs::write(stage.join(path), bytes).map_err(|error| error.to_string())?;
    }
    fs::write(stage.join("wasm/mir_web_runtime.js"), javascript)
        .map_err(|error| error.to_string())?;
    fs::write(stage.join("wasm/mir_web_runtime_bg.wasm"), wasm)
        .map_err(|error| error.to_string())?;
    let bytes = game.to_json()?;
    let output_game = stage.join("game.json");
    if distribution {
        super::regions::publish(document, root, &bytes, &output_game)?;
    }
    fs::write(output_game, bytes).map_err(|error| error.to_string())?;
    fs::write(
        stage.join(super::THIRD_PARTY_NOTICES_NAME),
        super::THIRD_PARTY_NOTICES,
    )
    .map_err(|error| error.to_string())?;
    fs::rename(stage, &output).map_err(|error| error.to_string())?;
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_export_writes_third_party_notices_beside_the_game() {
        let temp = tempfile::tempdir().unwrap();
        let runtime = temp.path().join("runtime");
        fs::create_dir(&runtime).unwrap();
        fs::write(runtime.join("mir_web_runtime.js"), b"export default 0;").unwrap();
        fs::write(runtime.join("mir_web_runtime_bg.wasm"), b"\0asm\x01\0\0\0").unwrap();
        let project = Project::new("Web notices".into(), "empty").unwrap();
        let output = web(&project, temp.path(), &runtime, &temp.path().join("site")).unwrap();
        assert!(output.join("game.json").is_file());
        assert!(!fs::read_to_string(output.join("game.json")).unwrap().contains("\"atlas\""));
        assert_eq!(
            fs::read_to_string(output.join(super::super::THIRD_PARTY_NOTICES_NAME)).unwrap(),
            super::super::THIRD_PARTY_NOTICES
        );
    }

    /// The smallest module that exports `name` and carries `marker` in a custom section.
    fn browser_player(name: &str, marker: &str) -> Vec<u8> {
        let section = |id: u8, body: &[u8]| [&[id, body.len() as u8][..], body].concat();
        let export = [&[1, name.len() as u8][..], name.as_bytes(), &[0, 0]].concat();
        let custom = [&[marker.len() as u8][..], marker.as_bytes()].concat();
        [
            &b"\0asm\x01\0\0\0"[..],
            &section(1, &[1, 0x60, 0, 0]),
            &section(3, &[1, 0]),
            &section(7, &export),
            &section(10, &[1, 2, 0, 0x0b]),
            &section(0, &custom),
        ]
        .concat()
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn web_only_marks_distribution_for_a_compatible_player() {
        use mir_engine::package::{GamePackage, PLAYER_POOL_PLAN};
        let root = tempfile::tempdir().unwrap();
        let path = root.path();
        let project = Project::new("Capacity".into(), "empty").unwrap();
        let read = |site: PathBuf| {
            GamePackage::from_json(&fs::read(site.join("game.json")).unwrap()).unwrap()
        };
        let glue = path.join("mir_web_runtime.js");
        let wasm = browser_player("pool_plan_profile", PLAYER_POOL_PLAN);
        fs::write(path.join("mir_web_runtime_bg.wasm"), wasm).unwrap();
        fs::write(&glue, b"export default 0;").unwrap();
        let old = read(web(&project, path, path, &path.join("old")).unwrap());
        assert!(old.pool_plan().is_none());
        fs::write(&glue, b"export function pool_plan_profile() {}").unwrap();
        let preview = read(web_preview(&project, path, path, &path.join("preview")).unwrap());
        assert!(mir_compiler::analysis::check_repack(&preview).is_err());
        let release = read(web(&project, path, path, &path.join("release")).unwrap());
        mir_compiler::analysis::check_repack(&release).unwrap();
    }

    #[test]
    fn web_export_refuses_extra_input_sources_before_publishing() {
        let temp = tempfile::tempdir().unwrap();
        let runtime = temp.path().join("runtime");
        fs::create_dir(&runtime).unwrap();
        let wasm_path = runtime.join("mir_web_runtime_bg.wasm");
        let js_path = runtime.join("mir_web_runtime.js");
        fs::write(&wasm_path, b"\0asm\x01\0\0\0").unwrap();
        fs::write(&js_path, b"export default 0;").unwrap();
        let mut project = Project::new("Web controls".into(), "empty").unwrap();
        project.settings.bindings.0[0].set_source(2, Some("KeyQ".into()));
        let output = temp.path().join("site");
        let error = web(&project, temp.path(), &runtime, &output).unwrap_err();
        assert!(error.contains(mir_engine::package::PLAYER_INPUT_SOURCES), "{error}");
        assert!(!output.exists());

        fs::write(
            &wasm_path,
            browser_player("input_sources_profile", mir_engine::package::PLAYER_INPUT_SOURCES),
        ).unwrap();
        fs::write(&js_path, b"export function input_sources_profile() {}").unwrap();
        let site = web(&project, temp.path(), &runtime, &output).unwrap();
        let game = mir_engine::package::GamePackage::from_json(
            &fs::read(site.join("game.json")).unwrap(),
        ).unwrap();
        assert_eq!(game.project.settings.bindings, project.settings.bindings);
    }

    #[test]
    fn web_export_packs_sprite_images_only_for_a_player_that_loads_pages() {
        use mir_engine::{Entity, texture::{DecodedTexture, TextureAsset}};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("game");
        let mut project = Project::new("Web atlas".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        for i in 0..3u8 {
            let rgba = (0..4 * 4 * 4).map(|v: u8| v.wrapping_mul(i + 1)).collect();
            let png = mir_engine::texture::encode_png(&DecodedTexture { width: 4, height: 4, rgba })
                .unwrap();
            let texture = TextureAsset::from_png(format!("{i}.png"), &png).unwrap();
            let path = root.join(texture.path());
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, &png).unwrap();
            let id = uuid::Uuid::from_u128(0x3eb + u128::from(i));
            project.textures.insert(id, texture);
            let mut sprite = Entity::sprite("Sprite", [f32::from(i), 0., 0.], [1.; 3], [1.; 4]);
            sprite.visual.as_mut().unwrap().texture = Some(id);
            project.scene.entities.push(sprite);
        }
        let export = |name: &str, wasm: &[u8], javascript: &[u8]| {
            let runtime = temp.path().join(format!("{name}-runtime"));
            fs::create_dir(&runtime).unwrap();
            fs::write(runtime.join("mir_web_runtime.js"), javascript).unwrap();
            fs::write(runtime.join("mir_web_runtime_bg.wasm"), wasm).unwrap();
            let output = web(&project, &root, &runtime, &temp.path().join(name)).unwrap();
            let json = fs::read_to_string(output.join("game.json")).unwrap();
            mir_engine::package::GamePackage::from_json(json.as_bytes()).unwrap()
        };
        let glue = b"export function texture_atlas_profile() {} viewport.set_atlas(a, t);";
        let wasm = browser_player("texture_atlas_profile", mir_engine::package::PLAYER_TEXTURE_ATLAS);
        let packed = export("packed", &wasm, glue);
        assert_eq!((packed.atlas.placements.len(), packed.textures.len()), (3, 0));
        // An older player keeps one PNG per texture.
        let old = export("old", b"\0asm\x01\0\0\0", b"export default 0;");
        assert_eq!((old.atlas.placements.len(), old.textures.len()), (0, 3));
    }
}
