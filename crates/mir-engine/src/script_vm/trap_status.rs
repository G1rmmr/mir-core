//! Lower explicit traps in host-entered callbacks without altering guest call sites.
//! Each affected callback has a private copy with the same signature. Only the
//! host invokes that copy. A guest that calls a callback directly or indirectly
//! must still unwind the *whole* guest stack, so it always runs the original.
//! Validate the original module first: no guest index may name added definitions.
use super::{Callback, Lifecycle};
use wasmtime::wasmparser::{ExternalKind, Operator, Parser, Payload, TypeRef};

pub(super) const STATUS: &str = "__mir_unreachable";

fn leb(mut value: u32, out: &mut Vec<u8>) {
    while value >= 128 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn section(id: u8, data: &[u8], out: &mut Vec<u8>) {
    out.push(id);
    leb(data.len() as u32, out);
    out.extend_from_slice(data);
}

fn export(name: &str, kind: u8, index: u32, out: &mut Vec<u8>) {
    leb(name.len() as u32, out);
    out.extend_from_slice(name.as_bytes());
    out.push(kind);
    leb(index, out);
}

pub(super) fn lower(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut sections = Vec::new();
    let mut functions = Vec::new();
    let mut callbacks = Vec::new();
    let (mut imports, mut globals, mut defined_globals, mut exports) = (0u32, 0u32, 0, 0);
    let (mut types, mut names, mut code) = (Vec::new(), Vec::new(), Vec::new());
    let mut entries = 0u32;
    let mut extra = 0u32;
    let mut aliases = 0u32;
    for part in Parser::new(0).parse_all(bytes) {
        let part = part.ok()?;
        if let Some((id, range)) = part.as_section() {
            sections.push((id, bytes.get(range.start as usize..range.end as usize)?));
        }
        match part {
            Payload::ImportSection(reader) => {
                for item in reader.into_imports() {
                    match item.ok()?.ty {
                        TypeRef::Func(_) | TypeRef::FuncExact(_) => imports += 1,
                        TypeRef::Global(_) => globals += 1,
                        _ => {}
                    }
                }
            }
            Payload::FunctionSection(reader) => {
                for item in reader {
                    functions.push(item.ok()?);
                }
            }
            Payload::GlobalSection(reader) => {
                defined_globals = reader.count();
                globals = globals.checked_add(defined_globals)?;
            }
            Payload::ExportSection(reader) => {
                exports = reader.count();
                for item in reader {
                    let item = item.ok()?;
                    if item.name.starts_with(STATUS) {
                        return None;
                    }
                    if item.kind == ExternalKind::Func
                        && (item.name == Callback::Entity.export()
                            || item.name == Callback::System.export()
                            || Lifecycle::ALL.iter().any(|l| item.name == l.export()))
                    {
                        callbacks.push((item.name, item.index));
                    }
                }
            }
            Payload::CodeSectionEntry(body) => {
                let index = imports + entries;
                entries += 1;
                if !callbacks.iter().any(|&(_, i)| i == index) {
                    continue;
                }
                let mut reader = body.get_operators_reader().ok()?;
                let mut start = body.range().start as usize;
                let mut copy = Vec::new();
                while !reader.eof() {
                    let at = reader.original_position() as usize;
                    if matches!(reader.read().ok()?, Operator::Unreachable) {
                        copy.extend_from_slice(bytes.get(start..at)?);
                        copy.extend_from_slice(&[0x41, 1, 0x24]); // i32.const 1; global.set
                        leb(globals, &mut copy);
                        copy.push(0x0f); // return, discarding the operand stack
                        start = reader.original_position() as usize;
                    }
                }
                if copy.is_empty() {
                    continue;
                }
                copy.extend_from_slice(bytes.get(start..body.range().end as usize)?);
                leb(copy.len() as u32, &mut code);
                code.extend_from_slice(&copy);
                leb(*functions.get(entries as usize - 1)?, &mut types);
                for &(name, i) in &callbacks {
                    if i == index {
                        export(
                            &format!("{STATUS}.{name}"),
                            0,
                            imports + functions.len() as u32 + extra,
                            &mut names,
                        );
                        aliases += 1;
                    }
                }
                extra += 1;
            }
            _ => {}
        }
    }
    if extra == 0 {
        return None;
    }
    export(STATUS, 3, globals, &mut names);
    let flag = [0x7f, 1, 0x41, 0, 0x0b]; // mutable i32 initialized to zero
    let mut out = bytes.get(..8)?.to_vec();
    let mut has_globals = false;
    for (id, data) in sections {
        if id == 7 && !has_globals {
            section(6, &[&[1u8][..], &flag].concat(), &mut out);
        }
        let (count, suffix): (u32, &[u8]) = match id {
            3 => (entries + extra, &types),
            6 => {
                has_globals = true;
                (defined_globals + 1, &flag)
            }
            7 => (exports + aliases + 1, &names),
            10 => (entries + extra, &code),
            _ => {
                section(id, data, &mut out);
                continue;
            }
        };
        // Original vector counts may use non-minimal unsigned LEB encodings.
        let first = data.iter().position(|byte| byte & 0x80 == 0)? + 1;
        let mut payload = Vec::new();
        leb(count, &mut payload);
        payload.extend_from_slice(&data[first..]);
        payload.extend_from_slice(suffix);
        section(id, &payload, &mut out);
    }
    Some(out)
}
