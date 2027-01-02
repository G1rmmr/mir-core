//! Finds a bounded set of captions worth rasterizing during deployment.
//! These are cache hints. The guest may write to memory or compute other captions at runtime.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
};
use uuid::Uuid;
use wasmtime::wasmparser::{DataKind, Encoding, Operator, Parser, Payload, TypeRef};

const MAX_CAPTIONS: usize = 128;
const MAX_CAPTION_BYTES: usize = 256;
const MAX_MODULES: usize = 256;
const MAX_MODULE_ENCODED_BYTES: usize = 1024 * 1024;
const MAX_SCAN_ENCODED_BYTES: usize = 8 * 1024 * 1024;
const MAX_DATA_SEGMENTS: usize = 256;

pub(super) fn collect(project: &crate::Project) -> BTreeMap<Uuid, Vec<String>> {
    let mut captions = BTreeMap::<Uuid, Vec<String>>::new();
    let mut remaining = MAX_CAPTIONS;
    let mut scan_bytes = MAX_SCAN_ENCODED_BYTES;
    for encoded in project.rust_modules.values().take(MAX_MODULES) {
        if encoded.len() > MAX_MODULE_ENCODED_BYTES {
            continue;
        }
        let Some(budget) = scan_bytes.checked_sub(encoded.len()) else {
            break;
        };
        scan_bytes = budget;
        let Ok(bytes) = STANDARD.decode(encoded) else {
            continue;
        };
        let Some(hints) = module_captions(&bytes) else {
            continue;
        };
        for (id, text) in hints {
            let values = captions.entry(id).or_default();
            if !values.iter().any(|value| value == text) {
                values.push(text.to_owned());
                remaining -= 1;
                if remaining == 0 {
                    return captions;
                }
            }
        }
    }
    captions
}

#[derive(Clone, Copy)]
enum Constant {
    Missing,
    I64(i64),
    I32(i32),
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
struct CaptionCall {
    id: Uuid,
    offset: u32,
    len: u32,
}

fn module_captions(bytes: &[u8]) -> Option<Vec<(Uuid, &str)>> {
    let mut imports = BTreeSet::new();
    let mut calls = BTreeSet::new();
    let mut segments = Vec::new();
    for payload in Parser::new(0).parse_all(bytes) {
        match payload.ok()? {
            Payload::Version {
                encoding: Encoding::Component,
                ..
            } => return None,
            Payload::ImportSection(section) => {
                let mut functions = 0;
                for import in section.into_imports() {
                    let import = import.ok()?;
                    if matches!(import.ty, TypeRef::Func(_) | TypeRef::FuncExact(_)) {
                        if import.module == "mir_v2" && import.name == "set_ui_text" {
                            imports.insert(functions);
                        }
                        functions += 1;
                    }
                }
            }
            Payload::CodeSectionStart { .. } if imports.is_empty() => return Some(Vec::new()),
            Payload::CodeSectionEntry(body) => {
                let mut constants = [Constant::Missing; 4];
                let mut ops = body.get_operators_reader().ok()?;
                while !ops.eof() {
                    let value = match ops.read().ok()? {
                        Operator::I64Const { value } => Constant::I64(value),
                        Operator::I32Const { value } => Constant::I32(value),
                        op => {
                            if let Operator::Call { function_index } = op
                                && imports.contains(&function_index)
                                && calls.len() < MAX_CAPTIONS
                                && let [
                                    Constant::I64(low),
                                    Constant::I64(high),
                                    Constant::I32(offset),
                                    Constant::I32(len),
                                ] = constants
                                && (1..=MAX_CAPTION_BYTES as i32).contains(&len)
                            {
                                calls.insert(CaptionCall {
                                    id: Uuid::from_u128(
                                        (low as u64 as u128) | (high as u64 as u128) << 64,
                                    ),
                                    offset: offset as u32,
                                    len: len as u32,
                                });
                            }
                            constants = [Constant::Missing; 4];
                            continue;
                        }
                    };
                    constants.rotate_left(1);
                    constants[3] = value;
                }
            }
            Payload::DataSection(section) if !calls.is_empty() => {
                if section.count() as usize > MAX_DATA_SEGMENTS {
                    return None;
                }
                for segment in section {
                    let segment = segment.ok()?;
                    let DataKind::Active {
                        memory_index: 0,
                        offset_expr,
                    } = segment.kind
                    else {
                        continue;
                    };
                    let mut ops = offset_expr.get_operators_reader();
                    let Operator::I32Const { value } = ops.read().ok()? else {
                        return None;
                    };
                    if !ops.is_end_then_eof() {
                        return None;
                    }
                    let start = u32::from_ne_bytes(value.to_ne_bytes());
                    let end = start.checked_add(segment.data.len().try_into().ok()?)?;
                    segments.push((start..end, segment.data));
                }
            }
            _ => {}
        }
    }
    Some(
        calls
            .into_iter()
            .filter_map(|call| {
                let end = call.offset.checked_add(call.len)?;
                let text = initialized_text(&segments, call.offset..end)?;
                Some((call.id, text))
            })
            .collect(),
    )
}

fn initialized_text<'a>(segments: &[(Range<u32>, &'a [u8])], span: Range<u32>) -> Option<&'a str> {
    // Later active segments overwrite earlier bytes. A partially overlapping
    // segment cannot be interpreted as one contiguous source for the hint.
    let (range, bytes) = segments.iter().rev().find(|(range, _)| {
        range.start < range.end && range.start < span.end && span.start < range.end
    })?;
    let start = span.start.checked_sub(range.start)? as usize;
    let end = span.end.checked_sub(range.start)? as usize;
    std::str::from_utf8(bytes.get(start..end)?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_a_korean_caption_at_a_constant_memory_offset() {
        let wasm = wat::parse_str(
            r#"(module
            (import "other" "global" (global i32))
            (import "other" "call" (func))
            (import "mir_v2" "set_ui_text" (func $text (param i64 i64 i32 i32) (result i32)))
            (memory (export "memory") 1)
            (data (i32.const 40) "prefix한글suffix")
            (func (drop (call $text (i64.const -1) (i64.const 7) (i32.const 46) (i32.const 6)))))"#,
        )
        .unwrap();
        let id = Uuid::from_u128((7 << 64) | u64::MAX as u128);
        let mut project = crate::Project::new("Captions".into(), "empty").unwrap();
        project
            .rust_modules
            .insert("scripts/one.rs".into(), STANDARD.encode(&wasm));
        project
            .rust_modules
            .insert("scripts/two.rs".into(), STANDARD.encode(&wasm));
        assert_eq!(
            collect(&project),
            BTreeMap::from([(id, vec!["한글".into()])])
        );
    }

    #[test]
    fn skips_computed_arguments_and_unreadable_data() {
        let wasm = wat::parse_str(
            r#"(module
            (import "mir_v2" "set_ui_text" (func $text (param i64 i64 i32 i32) (result i32)))
            (memory 1)
            (data (i32.const 20) "hello ")
            (data (i32.const 25) "\ff")
            (func (param i32)
                (drop (call $text (i64.const 1) (i64.const 0) (local.get 0) (i32.const 5)))
                (drop (call $text (i64.const 1) (i64.const 0) (i32.const 24) (i32.const 2)))
                (drop (call $text (i64.const 1) (i64.const 0) (i32.const 25) (i32.const 1)))
                (drop (call $text (i64.const 1) (i64.const 0) (i32.const -1) (i32.const 2)))
                (drop (call $text (i64.const 1) (i64.const 0) (i32.const 20) (i32.const 257)))))"#,
        )
        .unwrap();
        assert_eq!(module_captions(&wasm), Some(Vec::new()));
        assert_eq!(module_captions(&wasm[..wasm.len() - 1]), None);
    }
}
