//! Strict zero-copy RFC 8259 byte parser for the common unescaped `CompactSavedIdList` wire
//! format. Any escaped string, floating-point number, or unknown key falls back to `serde_json`.

use tarnish::Result;

use super::IdList;

/// Parse a `CompactSavedIdList` JSON object directly from UTF-8 bytes without building an
/// intermediate `Value` tree. Returns `None` to fall back to `serde_json` whenever the input uses
/// syntax outside the strict fast subset (or fails RFC 8259 syntax so `serde_json` reports the
/// canonical error).
pub(super) fn parse_compact_json_fast(bytes: &[u8]) -> Option<Result<IdList>> {
    let mut index = skip_ws(bytes, 0);
    if bytes.get(index) != Some(&b'{') {
        return None;
    }
    index = skip_ws(bytes, index + 1);

    let mut bunch_ids: Option<Vec<&str>> = None;
    let mut signed_counts: Option<Vec<i64>> = None;
    let mut deltas: Option<Vec<usize>> = None;
    let mut values: Option<Vec<u64>> = None;

    if bytes.get(index) != Some(&b'}') {
        loop {
            let (key, next) = parse_plain_str(bytes, index)?;
            index = skip_ws(bytes, next);
            if bytes.get(index) != Some(&b':') {
                return None;
            }
            index = skip_ws(bytes, index + 1);
            match key {
                "bunchIds" => {
                    let (parsed, next) = parse_array(bytes, index, parse_plain_str)?;
                    bunch_ids = Some(parsed);
                    index = next;
                }
                "signedCounts" => {
                    let (parsed, next) = parse_array(bytes, index, parse_i64)?;
                    signed_counts = Some(parsed);
                    index = next;
                }
                "startCounterDeltas" => {
                    let (parsed, next) = parse_array(bytes, index, parse_usize)?;
                    deltas = Some(parsed);
                    index = next;
                }
                "startCounterValues" => {
                    let (parsed, next) = parse_array(bytes, index, parse_u64)?;
                    values = Some(parsed);
                    index = next;
                }
                _ => return None,
            }
            index = skip_ws(bytes, index);
            match bytes.get(index) {
                Some(&b',') => {
                    index = skip_ws(bytes, index + 1);
                    // Reject trailing commas (RFC 8259).
                    if bytes.get(index) == Some(&b'}') {
                        return None;
                    }
                }
                Some(&b'}') => break,
                _ => return None,
            }
        }
    }

    // Consume closing '}' and ensure no trailing non-whitespace bytes remain.
    index = skip_ws(bytes, index + 1);
    if index != bytes.len() {
        return None;
    }

    let bunch_ids = bunch_ids?;
    let signed_counts = signed_counts?;
    let deltas = deltas?;
    let values = values?;

    Some(IdList::build_runs(
        &bunch_ids,
        &signed_counts,
        &deltas,
        &values,
    ))
}

#[inline]
fn skip_ws(bytes: &[u8], mut index: usize) -> usize {
    while index < bytes.len() && matches!(bytes[index], b' ' | b'\t' | b'\n' | b'\r') {
        index += 1;
    }
    index
}

#[inline]
fn parse_plain_str(bytes: &[u8], index: usize) -> Option<(&str, usize)> {
    if bytes.get(index) != Some(&b'"') {
        return None;
    }
    let start = index + 1;
    let mut cursor = start;
    while cursor < bytes.len() {
        let byte = bytes[cursor];
        if byte == b'"' {
            let text = std::str::from_utf8(&bytes[start..cursor]).ok()?;
            return Some((text, cursor + 1));
        }
        // Backslashes require unescaping; control bytes < 0x20 are illegal in RFC 8259 strings.
        if byte == b'\\' || byte < 0x20 {
            return None;
        }
        cursor += 1;
    }
    None
}

type ElemParser<'a, T> = fn(&'a [u8], usize) -> Option<(T, usize)>;

fn parse_array<'a, T>(
    bytes: &'a [u8],
    index: usize,
    parse_elem: ElemParser<'a, T>,
) -> Option<(Vec<T>, usize)> {
    if bytes.get(index) != Some(&b'[') {
        return None;
    }
    let mut cursor = skip_ws(bytes, index + 1);
    let mut out = Vec::new();
    if bytes.get(cursor) == Some(&b']') {
        return Some((out, cursor + 1));
    }
    loop {
        let (elem, next) = parse_elem(bytes, cursor)?;
        out.push(elem);
        cursor = skip_ws(bytes, next);
        match bytes.get(cursor) {
            Some(&b',') => {
                cursor = skip_ws(bytes, cursor + 1);
                if bytes.get(cursor) == Some(&b']') {
                    return None;
                }
            }
            Some(&b']') => return Some((out, cursor + 1)),
            _ => return None,
        }
    }
}

fn parse_u64(bytes: &[u8], mut cursor: usize) -> Option<(u64, usize)> {
    let first = *bytes.get(cursor)?;
    if !first.is_ascii_digit() {
        return None;
    }
    if first == b'0' {
        // RFC 8259 forbids leading zeros like `01`; fallback handles decimals/exponents like `0.0`.
        if bytes
            .get(cursor + 1)
            .is_some_and(|next| next.is_ascii_digit() || matches!(next, b'.' | b'e' | b'E'))
        {
            return None;
        }
        return Some((0, cursor + 1));
    }
    let mut acc: u64 = 0;
    while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
        acc = acc
            .checked_mul(10)?
            .checked_add((bytes[cursor] - b'0') as u64)?;
        cursor += 1;
    }
    if bytes
        .get(cursor)
        .is_some_and(|next| matches!(next, b'.' | b'e' | b'E'))
    {
        return None;
    }
    Some((acc, cursor))
}

fn parse_usize(bytes: &[u8], cursor: usize) -> Option<(usize, usize)> {
    let (value, next) = parse_u64(bytes, cursor)?;
    Some((usize::try_from(value).ok()?, next))
}

fn parse_i64(bytes: &[u8], mut cursor: usize) -> Option<(i64, usize)> {
    let negative = if bytes.get(cursor) == Some(&b'-') {
        cursor += 1;
        true
    } else {
        false
    };
    let (magnitude, next) = parse_u64(bytes, cursor)?;
    let value = if negative {
        if magnitude == (i64::MAX as u64) + 1 {
            i64::MIN
        } else {
            -i64::try_from(magnitude).ok()?
        }
    } else {
        i64::try_from(magnitude).ok()?
    };
    Some((value, next))
}
