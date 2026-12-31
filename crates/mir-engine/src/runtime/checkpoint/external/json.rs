//! Borrow the value boundaries for fixed checkpoint objects. The caller still
//! deserializes every value and verifies the decoded payload's checksum.

/// Locate all fields exactly once, independent of key order or whitespace.
pub(in crate::runtime::checkpoint) fn fields<'a, const N: usize>(
    text: &'a [u8],
    names: [&[u8]; N],
) -> Option<[&'a [u8]; N]> {
    let mut values = [None; N];
    object(text, N, |key, value| {
        let slot = names.iter().position(|name| *name == key.as_bytes())?;
        if values[slot].is_some() {
            return None;
        }
        values[slot] = Some(value);
        Some(())
    })?;
    Some(values.map(Option::unwrap))
}

pub(super) fn object<'a>(
    text: &'a [u8],
    count: usize,
    mut field: impl FnMut(&str, &'a [u8]) -> Option<()>,
) -> Option<()> {
    let mut remaining = count;
    members(text, |key, value| {
        remaining = remaining.checked_sub(1)?;
        field(key, value)
    })?;
    (remaining == 0).then_some(())
}

pub(super) fn members<'a>(
    text: &'a [u8],
    mut field: impl FnMut(&str, &'a [u8]) -> Option<()>,
) -> Option<()> {
    let mut input = trim_start(trim_start(text).strip_prefix(b"{")?);
    if let Some(tail) = input.strip_prefix(b"}") {
        return trim_start(tail).is_empty().then_some(());
    }
    loop {
        let name_len = string_len(input)?;
        let mut key = [0; 64];
        let key = fixed_string(&input[..name_len], &mut key)?;
        input = trim_start(trim_start(&input[name_len..]).strip_prefix(b":")?);
        let len = value_len(input)?;
        field(key, &input[..len])?;
        let tail = trim_start(&input[len..]);
        if let Some(tail) = tail.strip_prefix(b"}") {
            return trim_start(tail).is_empty().then_some(());
        }
        input = trim_start(tail.strip_prefix(b",")?);
    }
}

pub(super) fn array<'a>(
    text: &'a [u8],
    mut item: impl FnMut(&'a [u8]) -> Option<()>,
) -> Option<()> {
    let mut input = trim_start(trim_start(text).strip_prefix(b"[")?);
    if let Some(tail) = input.strip_prefix(b"]") {
        return trim_start(tail).is_empty().then_some(());
    }
    loop {
        let len = value_len(input)?;
        item(&input[..len])?;
        let tail = trim_start(&input[len..]);
        if let Some(tail) = tail.strip_prefix(b"]") {
            return trim_start(tail).is_empty().then_some(());
        }
        input = trim_start(tail.strip_prefix(b",")?);
    }
}

fn trim_start(mut input: &[u8]) -> &[u8] {
    while matches!(input.first(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
        input = &input[1..];
    }
    input
}

fn string_len(input: &[u8]) -> Option<usize> {
    let mut tail = input.strip_prefix(b"\"")?;
    loop {
        match *tail.first()? {
            b'"' => return Some(input.len() - tail.len() + 1),
            b'\\' => tail = tail.get(2..)?,
            0..=31 => return None,
            _ => tail = &tail[1..],
        }
    }
}

fn value_len(input: &[u8]) -> Option<usize> {
    match *input.first()? {
        b'"' => string_len(input),
        b'{' | b'[' => {
            let (mut depth, mut end) = (0u32, 0);
            // This pass only locates the boundary. A typed parser checks the
            // nested value, including delimiters, escapes and depth limits.
            loop {
                match *input.get(end)? {
                    b'"' => {
                        end += string_len(&input[end..])?;
                        continue;
                    }
                    b'{' | b'[' => depth = depth.checked_add(1)?,
                    b'}' | b']' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(end + 1);
                        }
                    }
                    _ => {}
                }
                end += 1;
            }
        }
        _ => {
            let len = input.iter().position(|b| matches!(b, b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n'))?;
            (len != 0).then_some(len)
        }
    }
}

pub(super) fn fixed_string<'a>(raw: &[u8], output: &'a mut [u8]) -> Option<&'a str> {
    let mut len = 0usize;
    unescape(raw, |part| {
        let end = len.checked_add(part.len())?;
        output.get_mut(len..end)?.copy_from_slice(part);
        len = end;
        Some(())
    })?;
    std::str::from_utf8(&output[..len]).ok()
}

/// Decode a complete JSON string into storage supplied by the caller.
pub(super) fn unescape(raw: &[u8], mut emit: impl FnMut(&[u8]) -> Option<()>) -> Option<()> {
    let mut body = raw.strip_prefix(b"\"")?.strip_suffix(b"\"")?;
    // Validate before decoding. Removing escapes must not make an invalid
    // source UTF-8 sequence appear valid.
    std::str::from_utf8(body).ok()?;
    while let Some(end) = body.iter().position(|b| matches!(b, b'\\' | b'"' | 0..=31)) {
        emit(&body[..end])?;
        body = body[end..].strip_prefix(b"\\")?;
        let escape = *body.first()?;
        body = &body[1..];
        let byte = match escape {
            b'"' | b'\\' | b'/' => escape,
            b'b' => 8,
            b'f' => 12,
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            b'u' => {
                let first = code_unit(&mut body)?;
                let scalar = if (0xd800..=0xdbff).contains(&first) {
                    body = body.strip_prefix(b"\\u")?;
                    let second = code_unit(&mut body)?;
                    if !(0xdc00..=0xdfff).contains(&second) {
                        return None;
                    }
                    0x10000 + ((first - 0xd800) << 10) + (second - 0xdc00)
                } else {
                    first
                };
                let mut utf8 = [0; 4];
                emit(char::from_u32(scalar)?.encode_utf8(&mut utf8).as_bytes())?;
                continue;
            }
            _ => return None,
        };
        emit(&[byte])?;
    }
    emit(body)
}

fn code_unit(body: &mut &[u8]) -> Option<u32> {
    let (digits, tail) = body.split_at_checked(4)?;
    let number = digits.iter().try_fold(0, |n, &digit| {
        Some(n * 16 + char::from(digit).to_digit(16)?)
    })?;
    *body = tail;
    Some(number)
}
