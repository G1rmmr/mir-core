//! Structured cross-entity fields are read from the committed world and edited by commands.
use super::{
    AssetKind, Caller, Error, FieldItem, FieldType, FieldValue, Frame, Host, IMPORT_MODULE_V2,
    Linker, ScriptCommand, Uuid, Value, field_names, guest_text, host_error, id_part, number_value,
    parts, resolve, schema_field, script_scene, target, uuid,
};

pub(super) const TEXT_BYTES: usize = 16 * 1024;
type Address = (u64, u64, u32, u32, u32, u32);

pub(super) fn is_import(name: &str) -> bool {
    matches!(
        name,
        "field_text"
            | "field_reference_part"
            | "field_list_len"
            | "field_list_number"
            | "field_list_boolean"
            | "set_field_text"
            | "set_field_entity"
            | "set_field_texture"
            | "set_field_list_len"
            | "set_field_list_number"
            | "set_field_list_boolean"
    )
}

fn kind_at(kind: &FieldType, index: i32) -> Option<&FieldType> {
    match (kind, index) {
        (kind, -1) => Some(kind),
        (FieldType::List { item, .. }, 0..) => Some(item),
        _ => None,
    }
}

fn text_kind(kind: &FieldType) -> bool {
    matches!(
        kind,
        FieldType::String | FieldType::Enum(_) | FieldType::Asset(AssetKind::Sound)
    )
}

fn read<'a>(
    frame: &'a Frame,
    memory: &[u8],
    (lo, hi, c, n, f, m): Address,
    index: i32,
    matches: impl FnOnce(&FieldType) -> bool,
) -> Result<Option<Scalar<'a>>, Error> {
    let (component, field) = field_names(memory, c, n, f, m)?;
    let Some(entity) = resolve(frame, lo, hi) else {
        return Ok(None);
    };
    let Some((_, _, kind)) = schema_field(script_scene(frame)?, component, field) else {
        return Ok(None);
    };
    if !kind_at(kind, index).is_some_and(matches) {
        return Ok(None);
    }
    let store = &frame.lent.store;
    if index == -1 && matches!(kind, FieldType::String) {
        return Ok(store.text(entity, component, field).map(Scalar::Text));
    }
    let value = store.json(entity, component, field);
    let value = if index >= 0 {
        value
            .and_then(Value::as_array)
            .and_then(|items| items.get(index as usize))
    } else {
        value
    };
    Ok(value.map(Scalar::Json))
}

enum Scalar<'a> {
    Text(&'a str),
    Json(&'a Value),
}

impl<'a> Scalar<'a> {
    fn text(self) -> Option<&'a str> {
        match self {
            Self::Text(text) => Some(text),
            Self::Json(value) => value.as_str(),
        }
    }
}

fn queue(
    host: &mut Host,
    memory: &[u8],
    (lo, hi, c, n, f, m): Address,
    index: i32,
    value: impl FnOnce(&mut Vec<u8>, &FieldType, &[Uuid]) -> Result<FieldValue, Error>,
) -> Result<(), Error> {
    let (component, field) = field_names(memory, c, n, f, m)?;
    let frame = &mut host.frame;
    let entity = target(frame, lo, hi)?;
    let scene = frame
        .scene
        .as_deref()
        .ok_or_else(|| host_error("mir_v2 calls need a running scene."))?;
    let (component, field, kind) = schema_field(scene, component, field)
        .ok_or_else(|| host_error(format_args!("Unknown component field: {component}.{field}")))?;
    let kind =
        kind_at(kind, index).ok_or_else(|| host_error("The component field is not a list."))?;
    let value = value(&mut frame.field_text, kind, &scene.textures)?;
    host.push(ScriptCommand::SetField {
        entity,
        component,
        field,
        value,
    })
}

fn item(index: i32, value: FieldItem) -> Result<FieldValue, Error> {
    let index = u16::try_from(index)
        .map_err(|_| host_error("The component list index is out of range."))?;
    Ok(FieldValue::ListItem { index, value })
}

fn wrong_type() -> Error {
    host_error("The value does not match the component field's type.")
}

pub(super) fn register(linker: &mut Linker<Host>) -> Result<(), Error> {
    let module = IMPORT_MODULE_V2;
    linker.func_wrap(
        module,
        "field_text",
        |mut caller: Caller<Host>,
         lo: u64,
         hi: u64,
         c: u32,
         n: u32,
         f: u32,
         m: u32,
         index: i32,
         p: u32,
         cap: u32|
         -> Result<i32, Error> {
            let (mem, host) = parts(&mut caller)?;
            let Some(text) = read(&host.frame, mem, (lo, hi, c, n, f, m), index, text_kind)?
                .and_then(Scalar::text)
            else {
                return Ok(-1);
            };
            if text.len() > cap as usize {
                return Err(host_error("Guest text buffer is too small."));
            }
            let start = p as usize;
            let out = mem
                .get_mut(start..start.saturating_add(text.len()))
                .ok_or_else(|| host_error("Guest text buffer exceeds memory."))?;
            out.copy_from_slice(text.as_bytes());
            Ok(text.len() as i32)
        },
    )?;
    linker.func_wrap(
        module,
        "field_reference_part",
        |mut caller: Caller<Host>,
         lo: u64,
         hi: u64,
         c: u32,
         n: u32,
         f: u32,
         m: u32,
         index: i32,
         texture: i32,
         half: i32|
         -> Result<u64, Error> {
            let kind = match texture {
                0 => FieldType::Entity,
                1 => FieldType::Asset(AssetKind::Texture),
                _ => return Err(wrong_type()),
            };
            let (mem, host) = parts(&mut caller)?;
            let id = read(&host.frame, mem, (lo, hi, c, n, f, m), index, |declared| {
                *declared == kind
            })?
            .and_then(Scalar::text)
            .and_then(|text| Uuid::parse_str(text).ok());
            Ok(id_part(id, half))
        },
    )?;
    linker.func_wrap(
        module,
        "field_list_len",
        |mut caller: Caller<Host>,
         lo: u64,
         hi: u64,
         c: u32,
         n: u32,
         f: u32,
         m: u32|
         -> Result<i32, Error> {
            let (mem, host) = parts(&mut caller)?;
            Ok(
                match read(&host.frame, mem, (lo, hi, c, n, f, m), -1, |kind| {
                    matches!(kind, FieldType::List { .. })
                })? {
                    Some(Scalar::Json(Value::Array(items))) => items.len() as i32,
                    _ => -1,
                },
            )
        },
    )?;
    linker.func_wrap(
        module,
        "field_list_number",
        |mut caller: Caller<Host>,
         lo: u64,
         hi: u64,
         c: u32,
         n: u32,
         f: u32,
         m: u32,
         index: u32|
         -> Result<f64, Error> {
            let (mem, host) = parts(&mut caller)?;
            let index = i32::try_from(index).unwrap_or(i32::MAX);
            Ok(
                match read(&host.frame, mem, (lo, hi, c, n, f, m), index, |k| {
                    *k == FieldType::Number
                })? {
                    Some(Scalar::Json(value)) => value.as_f64().unwrap_or(f64::NAN),
                    _ => f64::NAN,
                },
            )
        },
    )?;
    linker.func_wrap(
        module,
        "field_list_boolean",
        |mut caller: Caller<Host>,
         lo: u64,
         hi: u64,
         c: u32,
         n: u32,
         f: u32,
         m: u32,
         index: u32|
         -> Result<i32, Error> {
            let (mem, host) = parts(&mut caller)?;
            let index = i32::try_from(index).unwrap_or(i32::MAX);
            Ok(
                match read(&host.frame, mem, (lo, hi, c, n, f, m), index, |k| {
                    *k == FieldType::Boolean
                })? {
                    Some(Scalar::Json(Value::Bool(value))) => i32::from(*value),
                    _ => -1,
                },
            )
        },
    )?;
    register_writes(linker)
}

fn register_writes(linker: &mut Linker<Host>) -> Result<(), Error> {
    let module = IMPORT_MODULE_V2;
    linker.func_wrap(
        module,
        "set_field_text",
        |mut caller: Caller<Host>,
         lo: u64,
         hi: u64,
         c: u32,
         n: u32,
         f: u32,
         m: u32,
         index: i32,
         p: u32,
         len: u32|
         -> Result<(), Error> {
            let (mem, host) = parts(&mut caller)?;
            let text = guest_text(mem, p, len, 4096)?;
            queue(host, mem, (lo, hi, c, n, f, m), index, |arena, kind, _| {
                match kind {
                    FieldType::String => {}
                    FieldType::Enum(options) if options.iter().any(|option| option == text) => {}
                    FieldType::Asset(AssetKind::Sound)
                        if text.is_empty() || crate::validate_sound_path(text).is_ok() => {}
                    _ => return Err(wrong_type()),
                }
                if arena.len() + text.len() > TEXT_BYTES {
                    return Err(host_error("Script component text capacity exceeded."));
                }
                let start = arena.len() as u32;
                let len = text.len() as u16;
                arena.extend_from_slice(text.as_bytes());
                if index == -1 {
                    Ok(FieldValue::Text { start, len })
                } else {
                    item(index, FieldItem::Text { start, len })
                }
            })
        },
    )?;
    for (name, expected) in [
        ("set_field_entity", FieldType::Entity),
        ("set_field_texture", FieldType::Asset(AssetKind::Texture)),
    ] {
        linker.func_wrap(
            module,
            name,
            move |mut caller: Caller<Host>,
                  lo: u64,
                  hi: u64,
                  c: u32,
                  n: u32,
                  f: u32,
                  m: u32,
                  index: i32,
                  value_lo: u64,
                  value_hi: u64|
                  -> Result<(), Error> {
                let (mem, host) = parts(&mut caller)?;
                let id = uuid(value_lo, value_hi);
                queue(
                    host,
                    mem,
                    (lo, hi, c, n, f, m),
                    index,
                    |_, kind, textures| {
                        if *kind != expected {
                            return Err(wrong_type());
                        }
                        if expected == FieldType::Asset(AssetKind::Texture)
                            && !id.is_nil()
                            && textures.binary_search(&id).is_err()
                        {
                            return Err(host_error(
                                "The texture asset is missing from the project.",
                            ));
                        }
                        if index == -1 {
                            Ok(FieldValue::Reference(id))
                        } else {
                            item(index, FieldItem::Reference(id))
                        }
                    },
                )
            },
        )?;
    }
    linker.func_wrap(
        module,
        "set_field_list_len",
        |mut caller: Caller<Host>,
         lo: u64,
         hi: u64,
         c: u32,
         n: u32,
         f: u32,
         m: u32,
         len: u32|
         -> Result<(), Error> {
            let (mem, host) = parts(&mut caller)?;
            queue(host, mem, (lo, hi, c, n, f, m), -1, |_, kind, _| {
                let FieldType::List { max, .. } = *kind else {
                    return Err(wrong_type());
                };
                if len > u32::from(max) {
                    return Err(host_error(
                        "The component list would exceed its maximum length.",
                    ));
                }
                Ok(FieldValue::ListLength(len as u16))
            })
        },
    )?;
    linker.func_wrap(
        module,
        "set_field_list_number",
        |mut caller: Caller<Host>,
         lo: u64,
         hi: u64,
         c: u32,
         n: u32,
         f: u32,
         m: u32,
         index: u32,
         value: f64|
         -> Result<(), Error> {
            let (mem, host) = parts(&mut caller)?;
            let index = i32::try_from(index).unwrap_or(i32::MAX);
            queue(host, mem, (lo, hi, c, n, f, m), index, |_, kind, _| {
                if *kind != FieldType::Number {
                    return Err(wrong_type());
                }
                item(index, FieldItem::Number(number_value(value)?))
            })
        },
    )?;
    linker.func_wrap(
        module,
        "set_field_list_boolean",
        |mut caller: Caller<Host>,
         lo: u64,
         hi: u64,
         c: u32,
         n: u32,
         f: u32,
         m: u32,
         index: u32,
         value: i32|
         -> Result<(), Error> {
            let (mem, host) = parts(&mut caller)?;
            let index = i32::try_from(index).unwrap_or(i32::MAX);
            queue(host, mem, (lo, hi, c, n, f, m), index, |_, kind, _| {
                if *kind != FieldType::Boolean || !(0..=1).contains(&value) {
                    return Err(wrong_type());
                }
                item(index, FieldItem::Boolean(value != 0))
            })
        },
    )?;
    Ok(())
}
