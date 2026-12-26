//! Read-only qualification. Never synthesize an AP in the stored PDF.
use crate::pdf;
use lopdf::{Dictionary, Object};

fn plain_style(note: &Dictionary) -> Option<f32> {
    // Appearance, optional content, RichText, callouts and custom effects
    // must keep their native rendering. Unknown keys fail closed.
    for (key, value) in note.iter() {
        match key.as_slice() {
            b"Type" | b"Subtype" | b"Rect" | b"Contents" | b"DA" | b"T" | b"P" | b"M"
            | b"CreationDate" | b"NM" | b"Subj" => (),
            b"F" if matches!(value, Object::Integer(0 | 4)) => (),
            b"Rotate" if pdf::number(value).ok()? == 0. => (),
            b"Border"
                if value.as_array().ok()?.len() == 3
                    && value
                        .as_array()
                        .ok()?
                        .iter()
                        .all(|n| pdf::number(n).ok() == Some(0.)) => {}
            _ => return None,
        }
    }
    let da = std::str::from_utf8(note.get(b"DA").ok()?.as_str().ok()?).ok()?;
    let mut args = da.split_ascii_whitespace();
    let font = args.next()?;
    let size = args.next()?.parse::<f32>().ok()?;
    (matches!(font, "/Helv" | "/Helvetica")
        && (1.0..=144.0).contains(&size)
        && args.eq(["Tf", "0", "g"]))
    .then_some(size)
}

pub const MAX_ANNOTATIONS: usize = 64;
pub const MAX_REPLACEMENTS: usize = 8;

pub fn arabic_candidate(contents: &str) -> bool {
    contents.len() <= 4096
        && contents
            .chars()
            .any(|c| matches!(c, '\u{0620}'..='\u{064a}'))
        && contents
            .chars()
            .all(|c| matches!(c, ' '..='~' | '\r' | '\n' | '\u{0600}'..='\u{06ff}'))
}

/// One dictionary pass per page, independent of the number of candidates.
/// A native index is never inferred from the filtered list in the inspector.
pub fn plain_arabic_sizes(
    bytes: &[u8],
    index: usize,
    count: usize,
    candidates: &[(usize, String)],
) -> Option<Vec<(usize, f32)>> {
    if bytes.len() > crate::pdf_buffer_budget()
        || !(1..=MAX_ANNOTATIONS).contains(&count)
        || candidates.is_empty()
        || candidates.len() > MAX_REPLACEMENTS
    {
        return None;
    }
    let doc = pdf::load(bytes).ok()?;
    let id = *pdf::pages(&doc).ok()?.get(index)?;
    if let Some(angle) = pdf::inherited(&doc, id, b"Rotate").ok()?
        && pdf::number(angle).ok()? != 0.
    {
        return None;
    }
    let page = doc.get_dictionary(id).ok()?;
    let entries = pdf::array(pdf::get(&doc, page, b"Annots").ok()?).ok()?;
    if entries.len() != count {
        return None;
    }
    for entry in entries {
        let other = pdf::dict(&doc, entry).ok()?;
        // Reply/popup relationships, optional layers and arbitrary geometry
        // need separate visibility and stacking rules.
        if !matches!(
            other.get(b"Subtype").ok()?.as_name().ok()?,
            b"FreeText" | b"Highlight" | b"Text" | b"Link"
        ) || [b"IRT".as_slice(), b"Parent", b"Popup", b"OC", b"CL"]
            .iter()
            .any(|key| other.has(key))
        {
            return None;
        }
        let rect = pdf::array(pdf::get(&doc, other, b"Rect").ok()?).ok()?;
        let [x0, y0, x1, y1] = rect else {
            return None;
        };
        let (x0, y0, x1, y1) = (
            pdf::number(x0).ok()?,
            pdf::number(y0).ok()?,
            pdf::number(x1).ok()?,
            pdf::number(y1).ok()?,
        );
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        if let Some(quads) = pdf::opt(&doc, other, b"QuadPoints").ok()? {
            let q = pdf::array(quads).ok()?;
            if q.is_empty() || q.len() > 2048 || q.len() % 8 != 0 {
                return None;
            }
            for [x, y] in q.as_chunks::<2>().0 {
                if !(x0..=x1).contains(&pdf::number(x).ok()?)
                    || !(y0..=y1).contains(&pdf::number(y).ok()?)
                {
                    return None;
                }
            }
        }
    }
    let mut accepted = Vec::new();
    for (slot, contents) in candidates {
        let note = pdf::dict(&doc, entries.get(*slot)?).ok()?;
        if !pdf::is_name(note.get(b"Subtype").ok(), b"FreeText")
            || !arabic_candidate(contents)
            || lopdf::decode_text_string(note.get(b"Contents").ok()?).ok()? != *contents
        {
            return None;
        }
        if let Some(points) = plain_style(note) {
            accepted.push((*slot, points));
        }
    }
    Some(accepted)
}
