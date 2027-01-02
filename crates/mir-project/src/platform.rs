use crate::project;
use mir_engine::Project;
use std::{
    fmt, fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    Windows,
    Linux,
    Mac,
}
impl fmt::Display for Platform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Windows => "Windows x64",
            Self::Linux => "Linux x64",
            Self::Mac => "macOS Apple Silicon",
        })
    }
}
impl Platform {
    pub fn host() -> Option<Self> {
        match (std::env::consts::OS, std::env::consts::ARCH) {
            ("windows", "x86_64") => Some(Self::Windows),
            ("linux", "x86_64") => Some(Self::Linux),
            ("macos", "aarch64") => Some(Self::Mac),
            _ => None,
        }
    }
    pub fn template_name(self) -> &'static str {
        match self {
            Self::Windows => "mir-player-windows-x64.exe",
            Self::Linux => "mir-player-linux-x64",
            Self::Mac => "mir-player-macos-arm64",
        }
    }
    pub fn target_id(self) -> &'static str {
        match self {
            Self::Windows => "windows-x64",
            Self::Linux => "linux-x64",
            Self::Mac => "macos-arm64",
        }
    }
    pub fn profile_manifest_name(self) -> String {
        format!("player-profiles-{}.json", self.target_id())
    }
    fn bundled_templates() -> Option<PathBuf> {
        let bin = std::env::current_exe().ok()?;
        let dir = bin.parent()?;
        let resources = if cfg!(target_os = "macos") && dir.ends_with("Contents/MacOS") {
            dir.parent()?.join("Resources")
        } else {
            dir.to_owned()
        };
        Some(resources.join("player-templates"))
    }
    fn bundled_path(self) -> Option<PathBuf> {
        Some(Self::bundled_templates()?.join(self.template_name()))
    }
    /// The installed SDK profile catalog, preferring the executable's resources.
    pub fn profile_manifest_path(self, user_data: &Path) -> Option<PathBuf> {
        let name = self.profile_manifest_name();
        Self::bundled_templates()
            .into_iter()
            .chain(std::iter::once(user_data.join("player-templates")))
            .map(|dir| dir.join(&name))
            .find(|path| fs::symlink_metadata(path).is_ok())
    }
    pub fn template_path(self, user_data: &Path) -> PathBuf {
        self.bundled_path()
            .filter(|p| p.is_file())
            .unwrap_or_else(|| {
                user_data
                    .join("player-templates")
                    .join(self.template_name())
            })
    }
    pub fn available(self, user_data: &Path, embedded_windows: bool) -> bool {
        self.profile_manifest_path(user_data).is_some()
            || (self == Self::Windows
            && (embedded_windows || super::export::template_path().is_ok_and(|p| p.is_file())))
            || self.template_path(user_data).is_file()
    }
}

pub(crate) fn verify(platform: Platform, bytes: &[u8]) -> Result<(), String> {
    let matches = match platform {
        Platform::Linux => {
            bytes.get(..6) == Some(b"\x7fELF\x02\x01")
                && bytes.get(18..20) == Some(&[62, 0])
                && bytes
                    .get(16..18)
                    .is_some_and(|ty| ty == [2, 0] || ty == [3, 0])
        }
        Platform::Mac => {
            bytes.get(..8) == Some(&[0xcf, 0xfa, 0xed, 0xfe, 12, 0, 0, 1])
                && bytes.get(12..16) == Some(&[2, 0, 0, 0])
        }
        Platform::Windows => false,
    };
    let marker = mir_engine::package::NATIVE_BUNDLE_CAPABILITY.as_bytes();
    if !matches || !bytes.windows(marker.len()).any(|s| s == marker) {
        return Err(format!(
            "A MIR {} player for {platform} is required",
            env!("CARGO_PKG_VERSION")
        ));
    }
    Ok(())
}

fn entry(
    out: &mut tar::Builder<impl Write>,
    path: &str,
    mode: u32,
    bytes: &[u8],
) -> io::Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_size(bytes.len() as u64);
    header.set_mode(mode);
    header.set_mtime(0);
    header.set_cksum();
    out.append_data(&mut header, path, bytes)
}

fn xml_text(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn desktop_name(text: &str) -> String {
    text.replace('\\', "\\\\").replace(['\r', '\n', '\t'], " ")
}

fn bundle_metadata(
    game: &mir_engine::package::GamePackage,
    platform: Platform,
) -> Result<Vec<(String, u32, Vec<u8>)>, String> {
    let project = &game.project;
    let icons = crate::icon::Frames::load(game)?;
    let mut files = Vec::new();
    if platform == Platform::Mac {
        let icon_key = if let Some(icons) = icons {
            files.push((
                "Game.app/Contents/Resources/Game.icns".into(),
                0o644,
                icons.icns()?,
            ));
            "<key>CFBundleIconFile</key><string>Game.icns</string>"
        } else {
            ""
        };
        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>CFBundleExecutable</key><string>mir-game</string><key>CFBundleIdentifier</key><string>dev.mir.game.{}</string><key>CFBundleName</key><string>{}</string><key>CFBundlePackageType</key><string>APPL</string><key>CFBundleVersion</key><string>1</string>{icon_key}</dict></plist>"#,
            project.id,
            xml_text(project.game_title())
        );
        files.push((
            "Game.app/Contents/Info.plist".into(),
            0o644,
            plist.into_bytes(),
        ));
    } else if platform == Platform::Linux {
        let id = format!("dev.mir.game.g{}", project.id.simple());
        let mut desktop = format!(
            "[Desktop Entry]\nType=Application\nName={}\nExec=mir-game\nTerminal=false\nCategories=Game;\nStartupWMClass={id}\n",
            desktop_name(project.game_title())
        );
        if let Some(icons) = icons {
            desktop.push_str(&format!("Icon={id}\n"));
            for size in mir_engine::GAME_ICON_SIZES {
                files.push((
                    format!("Game/share/icons/hicolor/{size}x{size}/apps/{id}.png"),
                    0o644,
                    icons.png(size)?.into_owned(),
                ));
            }
        }
        files.push((
            format!("Game/share/applications/{id}.desktop"),
            0o644,
            desktop.into_bytes(),
        ));
        files.push((
            "Game/install-launcher.sh".into(),
            0o755,
            include_str!("icon/install-launcher.sh")
                .replace("@APP_ID@", &id)
                .into_bytes(),
        ));
    }
    Ok(files)
}

pub fn publish(
    project: &Project,
    root: &Path,
    platform: Platform,
    destination: &Path,
    template: &[u8],
    launch: bool,
) -> Result<PathBuf, String> {
    verify(platform, template)?;
    if launch && Platform::host() != Some(platform) {
        return Err("Run a game for this platform on its target OS.".into());
    }
    let (mut game, report) = crate::compiler::PackagePlan::for_native(project, template)?.build(root)?;
    crate::export::prepare_native(&mut game, &report, template)?;
    let metadata = bundle_metadata(&game, platform)?;
    let (game, data_name) = match mir_engine::package::native_tile_data(template, &game)? {
        Some(bytes) => (bytes, "game.mir"),
        None => (game.to_json()?, "game.json"),
    };
    let regions = crate::export::regions::prepare(project, root, &game)?;
    let base = super::export::game_filename(project.game_title());
    let base = base.trim_end_matches(".exe");
    let (exe, resources) = if platform == Platform::Mac {
        (
            "Game.app/Contents/MacOS/mir-game",
            "Game.app/Contents/Resources",
        )
    } else {
        ("Game/mir-game", "Game")
    };
    let data = format!("{resources}/{data_name}");
    let notices = format!("{resources}/{}", super::export::THIRD_PARTY_NOTICES_NAME);
    // Export and launch consume the very same relative paths, file modes and bytes.
    let visit_files =
        |write: &mut dyn FnMut(&str, u32, &[u8]) -> Result<(), String>| -> Result<(), String> {
            let files = [
                (exe, 0o755, template),
                (data.as_str(), 0o644, game.as_slice()),
                (
                    notices.as_str(),
                    0o644,
                    super::export::THIRD_PARTY_NOTICES.as_bytes(),
                ),
            ]
            .into_iter()
            .chain(
                metadata
                    .iter()
                    .map(|(name, mode, bytes)| (name.as_str(), *mode, bytes.as_slice())),
            );
            for (name, mode, bytes) in files {
                write(name, mode, bytes)?;
            }
            if let Some(regions) = &regions {
                regions.visit(|name, bytes| write(&format!("{resources}/{name}"), 0o644, bytes))?;
            }
            Ok(())
        };
    let tag = if platform == Platform::Mac {
        "macos-arm64"
    } else {
        "linux-x64"
    };
    let path = destination.join(format!("{base}-{tag}.tar"));
    let mut archive = project::new_temp_file_for(&path).map_err(|e| e.to_string())?;
    {
        let mut writer = tar::Builder::new(archive.as_file_mut());
        visit_files(&mut |name, mode, bytes| {
            entry(&mut writer, name, mode, bytes).map_err(|e| e.to_string())
        })?;
        writer.finish().map_err(|e| e.to_string())?;
    }
    archive.persist_noclobber(&path).map_err(|e| {
        format!(
            "Cannot write {}: {}. If a file with this name exists, choose another folder",
            path.display(),
            e.error
        )
    })?;
    if launch {
        let stage = tempfile::tempdir().map_err(|e| e.to_string())?;
        visit_files(&mut |name, mode, bytes| {
            let path = stage.path().join(name);
            fs::create_dir_all(path.parent().expect("fixed bundle entry has parent"))
                .map_err(|e| e.to_string())?;
            fs::write(&path, bytes).map_err(|e| e.to_string())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&path, fs::Permissions::from_mode(mode))
                    .map_err(|e| e.to_string())?;
            }
            #[cfg(not(unix))]
            let _ = mode;
            Ok(())
        })?;
        let mut command = if platform == Platform::Mac {
            let mut command = std::process::Command::new("/usr/bin/open");
            command
                .args(["-n", "-W"])
                .arg(stage.path().join("Game.app"));
            command
        } else {
            std::process::Command::new(stage.path().join(exe))
        };
        let mut child = command
            .current_dir(stage.path())
            .spawn()
            .map_err(|e| format!("Created {}, but it failed to start: {e}", path.display()))?;
        std::thread::spawn(move || {
            let _ = child.wait();
            drop(stage);
        });
    }
    Ok(path)
}

pub fn template(platform: Platform, data: &Path) -> Result<Vec<u8>, String> {
    let path = platform.template_path(data);
    project::read_limited(&path, 256 * 1024 * 1024).map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Read;
    pub(crate) fn header(platform: Platform) -> Vec<u8> {
        let mut bytes = vec![0; 64];
        match platform {
            Platform::Linux => {
                bytes[..6].copy_from_slice(b"\x7fELF\x02\x01");
                bytes[16] = 3;
                bytes[18] = 62;
            }
            Platform::Mac => {
                bytes[..8].copy_from_slice(&[0xcf, 0xfa, 0xed, 0xfe, 12, 0, 0, 1]);
                bytes[12] = 2;
            }
            _ => unreachable!(),
        }
        bytes.extend_from_slice(mir_engine::package::NATIVE_BUNDLE_CAPABILITY.as_bytes());
        bytes.extend_from_slice(mir_engine::package::PLAYER_PACKAGE_V4.as_bytes());
        bytes
    }
    #[test]
    fn unix_archives_preserve_independent_icon_frames_and_installable_metadata() {
        let source = tempfile::tempdir().unwrap();
        let project = crate::icon::test_game(source.path());
        let app_id = format!("dev.mir.game.g{}", project.id.simple());
        for platform in [Platform::Linux, Platform::Mac] {
            let destination = tempfile::tempdir().unwrap();
            let mut template = header(platform);
            template.extend_from_slice(mir_engine::package::PLAYER_GAME_ICON_SLOTS.as_bytes());
            let path = publish(
                &project,
                source.path(),
                platform,
                destination.path(),
                &template,
                false,
            )
            .unwrap();
            let unpack = destination.path().join("Game's $harbour %42");
            fs::create_dir(&unpack).unwrap();
            tar::Archive::new(fs::File::open(path).unwrap())
                .unpack(&unpack)
                .unwrap();
            if platform == Platform::Linux {
                let game = unpack.join("Game");
                for size in mir_engine::GAME_ICON_SIZES {
                    let bytes = fs::read(game.join(format!(
                        "share/icons/hicolor/{size}x{size}/apps/{app_id}.png"
                    )))
                    .unwrap();
                    crate::icon::assert_frame(&bytes, size);
                }
                let desktop =
                    fs::read_to_string(game.join(format!("share/applications/{app_id}.desktop")))
                        .unwrap();
                assert!(desktop.contains(&format!("Icon={app_id}\n")));
                #[cfg(unix)]
                {
                    let data = destination.path().join("private XDG data");
                    assert!(
                        std::process::Command::new("sh")
                            .arg(game.join("install-launcher.sh"))
                            .env("XDG_DATA_HOME", &data)
                            .env("HOME", destination.path())
                            .status()
                            .unwrap()
                            .success()
                    );
                    let installed =
                        fs::read_to_string(data.join(format!("applications/{app_id}.desktop")))
                            .unwrap();
                    assert!(installed.contains("%%42"));
                    assert!(installed.contains("mir-game\"\n"));
                    crate::icon::assert_frame(
                        &fs::read(data.join(format!("icons/hicolor/32x32/apps/{app_id}.png")))
                            .unwrap(),
                        32,
                    );
                }
            } else {
                let contents = unpack.join("Game.app/Contents");
                let plist = fs::read_to_string(contents.join("Info.plist")).unwrap();
                assert!(plist.contains("<key>CFBundleIconFile</key><string>Game.icns</string>"));
                assert!(plist.contains("Harbour &amp; Lighthouse"));
                let path = contents.join("Resources/Game.icns");
                let icns = fs::read(&path).unwrap();
                assert_eq!(&icns[..4], b"icns");
                assert_eq!(
                    u32::from_be_bytes(icns[4..8].try_into().unwrap()) as usize,
                    icns.len()
                );
                let mut at = 8;
                let mut counts = 0;
                while at < icns.len() {
                    let length =
                        u32::from_be_bytes(icns[at + 4..at + 8].try_into().unwrap()) as usize;
                    let size = match &icns[at..at + 4] {
                        b"ic11" => 32,
                        b"ic12" => 64,
                        b"ic07" => 128,
                        b"ic08" | b"ic13" => 256,
                        b"ic09" | b"ic14" => 512,
                        b"ic10" => 1024,
                        b"is32" | b"s8mk" | b"il32" | b"l8mk" | b"ih32" | b"h8mk" => {
                            at += length;
                            counts += 1;
                            continue;
                        }
                        _ => panic!("unknown ICNS record"),
                    };
                    crate::icon::assert_frame(&icns[at + 8..at + length], size);
                    at += length;
                    counts += 1;
                }
                assert_eq!(counts, 14);
                #[cfg(target_os = "macos")]
                {
                    let set = unpack.join("decoded.iconset");
                    let status = std::process::Command::new("/usr/bin/iconutil")
                        .args(["-c", "iconset", "-o"])
                        .arg(&set)
                        .arg(&path)
                        .status()
                        .unwrap();
                    assert!(status.success());
                    for size in [16, 32, 48] {
                        crate::icon::assert_frame(
                            &fs::read(set.join(format!("icon_{size}x{size}.png"))).unwrap(),
                            size,
                        );
                    }
                    crate::icon::assert_frame(
                        &fs::read(set.join("icon_16x16@2x.png")).unwrap(),
                        32,
                    );
                }
            }
        }
    }

    #[test]
    fn native_bundles_store_tile_resources_on_disk_with_capable_templates() {
        use mir_engine::{
            package::{PLAYER_MAP_FX_CAPABILITY, PLAYER_TILE_ARCHIVE, PLAYER_TILE_PLANES, read_native_game},
            texture::TextureAsset,
            tilemap::{Layer, Tile},
        };
        let source = tempfile::tempdir().unwrap();
        let mut project = Project::new("Streamed map".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let png =
            include_bytes!("../../../crates/mir-engine/tests/fixtures/architecture-baseline/a.png");
        let asset = TextureAsset::from_png("Tile.png".into(), png).unwrap();
        let path = source.path().join(asset.path());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, png).unwrap();
        let id = uuid::Uuid::new_v4();
        project.textures.insert(id, asset);
        project.scene.tiles.push(Tile {
            cell: [16, 0],
            layer: Layer::Ground,
            texture: Some(id),
            region: None,
        });
        for (platform, path, capability) in [
            (Platform::Linux, "Game/game.mir", PLAYER_TILE_ARCHIVE),
            (Platform::Linux, "Game/game.mir", PLAYER_TILE_PLANES),
            (Platform::Mac, "Game.app/Contents/Resources/game.mir", PLAYER_TILE_PLANES),
        ] {
            let destination = tempfile::tempdir().unwrap();
            let mut player = header(platform);
            player.extend_from_slice(PLAYER_MAP_FX_CAPABILITY.as_bytes());
            player.extend_from_slice(capability.as_bytes());
            let output = publish(
                &project,
                source.path(),
                platform,
                destination.path(),
                &player,
                false,
            )
            .unwrap();
            tar::Archive::new(fs::File::open(output).unwrap())
                .unpack(destination.path())
                .unwrap();
            let mut file = fs::File::open(destination.path().join(path)).unwrap();
            let game = read_native_game(&mut file).unwrap().unwrap();
            assert_eq!(game.archived_texture_reads(), Some((0, 0)));
            assert_eq!(game.texture_bytes(id).unwrap(), png);
        }
    }

    #[test]
    fn unix_archives_bundle_regions_beside_both_game_data_formats() {
        use mir_engine::{
            package::{PLAYER_MAP_FX_CAPABILITY, PLAYER_TILE_PLANES},
            texture::TextureAsset,
            tilemap::{Layer, Tile},
        };

        let source = tempfile::tempdir().unwrap();
        let mut project = Project::new("Regional map".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        let png =
            include_bytes!("../../../crates/mir-engine/tests/fixtures/architecture-baseline/a.png");
        let texture = TextureAsset::from_png("Tile.png".into(), png).unwrap();
        let texture_path = texture.path();
        let texture_id = uuid::Uuid::new_v4();
        project.textures.insert(texture_id, texture);
        for x in [-1, 64] {
            project.scene.tiles.push(Tile {
                cell: [x, 0],
                layer: Layer::Ground,
                texture: Some(texture_id),
                region: None,
            });
        }
        let mut session =
            project::ProjectSession::create(&source.path().join("project"), project).unwrap();
        let texture_path = session.root.join(texture_path);
        fs::create_dir_all(texture_path.parent().unwrap()).unwrap();
        fs::write(texture_path, png).unwrap();
        session.save_with_regions().unwrap();

        for (platform, resources) in [
            (Platform::Linux, "Game"),
            (Platform::Mac, "Game.app/Contents/Resources"),
        ] {
            for (game_name, tile_capability) in
                [("game.json", ""), ("game.mir", PLAYER_TILE_PLANES)]
            {
                let mut player = header(platform);
                player.extend_from_slice(PLAYER_MAP_FX_CAPABILITY.as_bytes());
                player.extend_from_slice(tile_capability.as_bytes());
                let destination = tempfile::tempdir().unwrap();
                let output = publish(
                    &session.editor.project,
                    &session.root,
                    platform,
                    destination.path(),
                    &player,
                    false,
                )
                .unwrap();
                tar::Archive::new(fs::File::open(output).unwrap())
                    .unpack(destination.path())
                    .unwrap();
                let resources = destination.path().join(resources);
                let game = fs::read(resources.join(game_name)).unwrap();
                assert!(resources.join("regions").is_dir());
                crate::export::verify_regions(&resources, &game).unwrap();
            }
        }
    }

    #[test]
    fn unix_output_preserves_player_bytes_permissions_and_valid_game() {
        for platform in [Platform::Linux, Platform::Mac] {
            let dst = tempfile::tempdir().unwrap();
            let source = tempfile::tempdir().unwrap();
            let project = Project::new("Portable".into(), "empty").unwrap();
            let bytes = header(platform);
            let arc =
                publish(&project, source.path(), platform, dst.path(), &bytes, false).unwrap();
            let mut archive = tar::Archive::new(fs::File::open(arc).unwrap());
            let mut has_player = false;
            let mut has_game = false;
            let mut has_notices = false;
            for entry in archive.entries().unwrap() {
                let mut entry = entry.unwrap();
                let name = entry.path().unwrap().into_owned();
                let mut data = Vec::new();
                entry.read_to_end(&mut data).unwrap();
                if name.ends_with("mir-game") {
                    assert_eq!(data, bytes);
                    assert_eq!(entry.header().mode().unwrap(), 0o755);
                    has_player = true;
                } else if name.ends_with("game.json") {
                    assert_eq!(
                        mir_engine::package::GamePackage::from_json(&data)
                            .unwrap()
                            .project,
                        project
                    );
                    has_game = true;
                } else if name.ends_with("THIRD-PARTY-NOTICES.txt") {
                    let folder = if platform == Platform::Mac {
                        "Game.app/Contents/Resources"
                    } else {
                        "Game"
                    };
                    assert_eq!(name.parent().unwrap(), Path::new(folder));
                    assert_eq!(entry.header().mode().unwrap(), 0o644);
                    assert_eq!(data, crate::export::THIRD_PARTY_NOTICES.as_bytes());
                    has_notices = true;
                }
            }
            assert!(has_player && has_game && has_notices);
            assert!(publish(&project, source.path(), platform, dst.path(), &bytes, false).is_err());
        }
        assert!(verify(Platform::Mac, &header(Platform::Linux)).is_err());
        assert!(verify(Platform::Linux, &header(Platform::Mac)).is_err());
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[ignore = "requires full and minimal native mir-player builds"]
    fn native_player_profiles_export_identical_base_game_and_reject_missing_effects() {
        use mir_engine::runtime::exposure_trace;
        use std::process::Command;

        let platform = Platform::host().unwrap();
        let player = |name| {
            fs::read(std::env::var_os(name).unwrap_or_else(|| panic!("Set {name}"))).unwrap()
        };
        let full = player("MIR_TEST_NATIVE_PLAYER_FULL");
        let minimal = player("MIR_TEST_NATIVE_PLAYER_MINIMAL");
        let contains = |binary: &[u8], pattern: &[u8]| {
            binary.windows(pattern.len()).any(|part| part == pattern)
        };
        for effect_shader in [b"@fragment fn fxaa".as_slice(), b"@fragment fn fs_lit"] {
            assert!(contains(&full, effect_shader));
            assert!(!contains(&minimal, effect_shader));
        }
        assert!(contains(&minimal, b"@fragment fn downsample"));

        let temp = tempfile::tempdir().unwrap();
        let source = temp.path();
        let mut project = Project::new("Profile Comparison".into(), "empty").unwrap();
        project.settings.two_dimensional = true;
        project.scene = serde_json::from_str(include_str!(
            "../../../examples/pressure-plate-room/scenes/main.mirscene"
        ))
        .unwrap();
        let png =
            include_bytes!("../../../crates/mir-engine/tests/fixtures/architecture-baseline/a.png");
        let texture =
            mir_engine::texture::TextureAsset::from_png("Runner.png".into(), png).unwrap();
        let png_path = source.join(texture.path());
        fs::create_dir_all(png_path.parent().unwrap()).unwrap();
        fs::write(png_path, png).unwrap();
        let texture_id = uuid::Uuid::new_v4();
        project.scene.entities[0].visual.as_mut().unwrap().texture = Some(texture_id);
        project.textures.insert(texture_id, texture);
        let trace = source.join("replay.json");
        let replay = include_bytes!("../../../examples/pressure-plate-room/replay.json");
        fs::write(&trace, replay).unwrap();
        let ticks = exposure_trace::read_inputs(replay.as_slice())
            .unwrap()
            .len();

        let unpack = |label, project: &Project, player: &[u8]| {
            let path = source.join(label);
            fs::create_dir(&path).unwrap();
            let archive = publish(project, source, platform, &path, player, false).unwrap();
            println!(
                "{label} archive {} bytes",
                fs::metadata(&archive).unwrap().len()
            );
            tar::Archive::new(fs::File::open(archive).unwrap())
                .unpack(&path)
                .unwrap();
            if platform == Platform::Mac {
                (
                    path.join("Game.app/Contents/MacOS/mir-game"),
                    path.join("Game.app/Contents/Resources/game.json"),
                )
            } else {
                (path.join("Game/mir-game"), path.join("Game/game.json"))
            }
        };
        let run = |path: &Path| {
            let output = Command::new(path)
                .args(["--trace-exposures", &ticks.to_string(), "--profile-inputs"])
                .arg(&trace)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            output.stdout
        };

        let (full_exe, full_game) = unpack("full-base", &project, &full);
        let (min_exe, min_game) = unpack("minimal-base", &project, &minimal);
        let full_game = fs::read(full_game).unwrap();
        assert_eq!(full_game, fs::read(min_game).unwrap());
        let game = mir_engine::package::GamePackage::from_json(&full_game).unwrap();
        assert_eq!(game.texture_bytes(texture_id).unwrap(), png);
        let expected = run(&full_exe);
        assert_eq!(expected, run(&min_exe));
        assert_eq!(expected.split(|&byte| byte == b'\n').count(), ticks + 2);

        project.scene.graphics.bloom = true;
        let (effect_exe, _) = unpack("full-bloom", &project, &full);
        assert_eq!(expected, run(&effect_exe));
        assert!(
            publish(&project, source, platform, source, &minimal, false)
                .unwrap_err()
                .contains("requires Bloom or FXAA")
        );
        println!("{ticks} matching replay ticks and byte-identical base game data");
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[ignore = "requires an actual native mir-player supplied by installer CI"]
    fn packaged_native_player_runs_smoke_when_template_is_provided() {
        let template = std::env::var_os("MIR_TEST_NATIVE_PLAYER")
            .expect("set MIR_TEST_NATIVE_PLAYER to a native player binary");
        let platform = Platform::host().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let project = Project::new("Native export".into(), "starter-2d").unwrap();
        let archive = publish(
            &project,
            dst.path(),
            platform,
            dst.path(),
            &fs::read(template).unwrap(),
            false,
        )
        .unwrap();
        tar::Archive::new(fs::File::open(archive).unwrap())
            .unpack(dst.path())
            .unwrap();
        let exe = if platform == Platform::Mac {
            "Game.app/Contents/MacOS/mir-game"
        } else {
            "Game/mir-game"
        };
        let output = std::process::Command::new(dst.path().join(exe))
            .arg("--smoke")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("Native export"));
    }
}
