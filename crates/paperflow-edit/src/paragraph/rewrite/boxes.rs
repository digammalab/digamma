//! Page dimensions in a direct array are re-serialized along with Contents.
//! Even a change smaller than 0.0001 pt can alter rasterization of fine lines.
//! Keep original decimals when the four values can be matched unambiguously.
use super::*;
use lopdf::xref::XrefEntry;

const LIMIT: usize = 256 * 1024;

fn page_bytes(source: &[u8], doc: &Document, id: ObjectId) -> Option<Vec<u8>> {
    match *doc.reference_table.get(id.0)? {
        XrefEntry::Normal { offset, generation } if generation == id.1 => {
            let tail = source.get(offset as usize..)?;
            let tail = tail.get(..LIMIT).unwrap_or(tail);
            let end = tail.windows(6).position(|s| s == b"endobj")?;
            Some(tail[..end].to_vec())
        }
        XrefEntry::Compressed { container, index } if id.1 == 0 => {
            let stream = doc.get_object((container, 0)).ok()?.as_stream().ok()?;
            let first = usize::try_from(stream.dict.get(b"First").ok()?.as_i64().ok()?).ok()?;
            let data = pdf::decoded(stream, LIMIT).ok()?;
            let mut offsets = std::str::from_utf8(data.get(..first)?)
                .ok()?
                .split_ascii_whitespace()
                .map(|s| s.parse::<usize>().ok());
            if offsets.nth(usize::from(index) * 2)?? != id.0 as usize {
                return None;
            }
            let start = offsets.next()??;
            let body = data.get(first..)?;
            let end = offsets.nth(1).unwrap_or(Some(body.len()))?;
            Some(body.get(start..end)?.to_vec())
        }
        _ => None,
    }
}

fn exact(raw: &[u8], key: &[u8], values: &[Value]) -> Option<String> {
    let mut keys = raw
        .windows(key.len())
        .enumerate()
        .filter(|(_, s)| *s == key);
    let at = keys.next()?.0;
    if keys.next().is_some() || values.len() != 4 {
        return None;
    }
    let rest = &raw[at + key.len()..];
    let begin = rest.iter().position(|c| !c.is_ascii_whitespace())?;
    let rest = rest.get(begin..)?.strip_prefix(b"[")?;
    let end = rest.iter().position(|&c| c == b']')?;
    if end > 160 {
        return None;
    }
    let decimals: Vec<_> = std::str::from_utf8(&rest[..end])
        .ok()?
        .split_ascii_whitespace()
        .collect();
    if decimals.len() != 4 {
        return None;
    }
    let mut rounded = false;
    for (s, value) in decimals.iter().zip(values) {
        if !s
            .bytes()
            .all(|c| c.is_ascii_digit() || matches!(c, b'.' | b'+' | b'-'))
        {
            return None;
        }
        let number = s.parse::<f64>().ok()?;
        if number as f32 != pdf::number(value).ok()? as f32 {
            return None;
        }
        match value {
            Value::Real(v) => rounded |= v.to_string().parse::<f64>().ok()? != number,
            Value::Integer(v) if *v as f64 == number => {}
            _ => return None,
        }
    }
    rounded.then(|| decimals.join(" "))
}

pub(super) fn preserve(
    source: &[u8],
    doc: &Document,
    id: ObjectId,
    page: &mut lopdf::Dictionary,
) -> Vec<Vec<u8>> {
    let mut substitutions = Vec::new();
    let mut bytes = None;
    for name in ["MediaBox", "CropBox", "TrimBox", "BleedBox", "ArtBox"] {
        let Ok(Value::Array(values)) = page.get(name.as_bytes()) else {
            continue;
        };
        if !values.iter().any(|v| matches!(v, Value::Real(_))) {
            continue;
        }
        let raw = bytes.get_or_insert_with(|| page_bytes(source, doc, id).unwrap_or_default());
        let Some(numbers) = exact(raw, format!("/{name}").as_bytes(), values) else {
            continue;
        };
        // lopdf only writes f32 reals. Reserve precisely the right length
        // using a literal consisting solely of validated numbers and spaces.
        substitutions.push(format!("/{name}({numbers})").into_bytes());
        page.set(name, Value::string_literal(numbers));
    }
    substitutions
}

pub(super) fn finish(update: &mut [u8], substitutions: Vec<Vec<u8>>) -> Result<()> {
    for key in substitutions {
        let mut positions = update
            .windows(key.len())
            .enumerate()
            .filter(|(_, s)| *s == key);
        let at = positions
            .next()
            .ok_or_else(|| Error::new("paragraph_output"))?
            .0;
        require(positions.next().is_none(), "paragraph_output")?;
        let open = key
            .iter()
            .position(|&c| c == b'(')
            .ok_or_else(|| Error::new("paragraph_output"))?;
        // Never change object offsets or touch the pre-existing revisions.
        update[at + open] = b'[';
        update[at + key.len() - 1] = b']';
    }
    Ok(())
}
