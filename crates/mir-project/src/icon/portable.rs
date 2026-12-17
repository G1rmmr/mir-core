//! Customize a Windows player template on macOS or Linux before its MIR payload is appended.
use super::Frames;
use editpe::{Image, ResourceEntryName, constants::RT_GROUP_ICON};

pub fn apply(template: &[u8], icon: &mir_engine::GameIcon) -> Result<Vec<u8>, String> {
    icon.images()?;
    replace(template, &icon.data)
}

pub fn apply_slots(template: &[u8], frames: &Frames) -> Result<Vec<u8>, String> {
    replace(template, &frames.ico()?)
}

fn replace(template: &[u8], ico: &[u8]) -> Result<Vec<u8>, String> {
    let mut image =
        Image::parse(template).map_err(|e| format!("Cannot read the Windows PE template: {e}"))?;
    let mut resources = image.resource_directory().cloned().unwrap_or_default();
    let kind = ResourceEntryName::ID(u32::from(RT_GROUP_ICON));
    let named = ResourceEntryName::from_string("MAINICON");
    let ordinal = ResourceEntryName::ID(1);
    let original = resources
        .root()
        .get(&kind)
        .and_then(|entry| entry.as_table());
    let first = original.and_then(|table| table.entries().first().copied().cloned());
    let had_named_icon = original.is_some_and(|table| table.get(&named).is_some());

    // editpe assigns unused image IDs so groups retained from the template can still
    // resolve their original frames. MIR also exposes its game icon at Win32 ordinal 1.
    resources
        .set_main_icon(ico)
        .map_err(|e| format!("Cannot create the Windows icon: {e}"))?;
    let groups = resources
        .root_mut()
        .get_mut(&kind)
        .and_then(|entry| entry.as_table_mut())
        .ok_or("The Windows icon group is missing.")?;
    let main = groups
        .get(&named)
        .cloned()
        .ok_or("The default Windows icon is missing.")?;
    if !had_named_icon {
        groups.remove(&named);
    }
    if let Some(first) = first
        && first != ordinal
    {
        groups.insert(first, main.clone());
    }
    groups.insert(ordinal, main);
    image
        .set_resource_directory(resources)
        .map_err(|e| format!("Cannot write the Windows PE resources: {e}"))?;
    Ok(image.data().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use editpe::{
        ResourceDirectory,
        constants::{RT_ICON, RT_RCDATA},
    };
    use std::{fs, io::Cursor};

    const TEMPLATE: &[u8] = include_bytes!("../../tests/fixtures/icon-template-x64.pe");

    fn data(directory: &ResourceDirectory, kind: u16, id_num: u16) -> &[u8] {
        let id = |value: u16| ResourceEntryName::ID(u32::from(value));
        let table = directory.root().get(id(kind)).unwrap().as_table().unwrap();
        let languages = table.get(id(id_num)).unwrap().as_table().unwrap();
        languages
            .get(languages.entries()[0])
            .unwrap()
            .as_data()
            .unwrap()
            .data()
    }

    #[test]
    fn cross_host_export_preserves_x64_program_resources_and_game_payload() {
        let root = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let game = crate::icon::test_game(root.path());
        let publish = |project: &mir_engine::Project, template: &[u8]| {
            crate::export::windows_to(project, root.path(), Some(template), Some(out.path()))
        };
        let mut plain = game.clone();
        plain.settings.game_icons.clear();
        // The fixture predates the package version 3 marker; a template carries it as data.
        let template = [TEMPLATE, mir_engine::package::PLAYER_PACKAGE_V4.as_bytes()].concat();
        let result = publish(&plain, &template).unwrap();
        let path = result["executable"].as_str().unwrap();
        assert!(fs::read(path).unwrap().starts_with(&template));

        publish(&game, &template).unwrap();
        let bytes = fs::read(path).unwrap();
        let source = Image::parse(TEMPLATE).unwrap();
        let exported = Image::parse(bytes.as_slice()).unwrap();
        assert_eq!(source.coff_header().machine, exported.coff_header().machine);
        let original_entry_point = source.standard_header().address_of_entry_point;
        let exported_entry_point = exported.standard_header().address_of_entry_point;
        assert_eq!(original_entry_point, exported_entry_point);
        let resources = exported.resource_directory().unwrap();
        let original = data(source.resource_directory().unwrap(), RT_RCDATA, 87);
        assert_eq!(original, b"MIR-fixture-resource");
        assert_eq!(data(resources, RT_RCDATA, 87), original);
        let group = data(resources, RT_GROUP_ICON, 1);
        assert_eq!(&group[..6], &[0, 0, 1, 0, 7, 0]);
        assert_eq!(group.len(), 6 + 14 * 7);
        for (entry, size) in group[6..]
            .chunks_exact(14)
            .zip([16, 24, 32, 48, 64, 128, 256])
        {
            let id = u16::from_le_bytes(entry[12..14].try_into().unwrap());
            assert_eq!((entry[0], entry[1]), (size as u8, size as u8));
            crate::icon::assert_frame(data(resources, RT_ICON, id), size);
        }
        let embedded = mir_engine::package::read_game(&mut Cursor::new(&bytes))
            .unwrap()
            .unwrap();
        assert_eq!(
            embedded.project.settings.game_icons,
            game.settings.game_icons
        );
        for (&size, &id) in &game.settings.game_icons {
            crate::icon::assert_frame(&embedded.texture_bytes(id).unwrap(), size);
        }
        assert!(publish(&game, b"truncated PE").is_err());
        assert_eq!(fs::read(path).unwrap(), bytes);
    }
}
