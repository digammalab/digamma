use crate::{Error, Result, checkpoint, require};
use lopdf::{
    Dictionary, Document, LoadOptions, Object, ObjectId, Stream,
    content::{Content, Operation},
};
use std::{collections::BTreeSet, sync::atomic::AtomicBool};

// Some legacy producers put padding before the header EOL or point
// linearized /Prev at whitespace preceding the main xref. Keep offsets,
// original bytes and strict parsing. Never scan streams for a substitute xref.
fn parser_input(bytes: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    let mut view = std::borrow::Cow::Borrowed(bytes);
    if bytes.get(8) == Some(&b' ')
        && bytes[5].is_ascii_digit()
        && bytes[6] == b'.'
        && bytes[7].is_ascii_digit()
    {
        view.to_mut()[8] = b'\n';
    }
    let prefix = &bytes[..bytes.len().min(4096)];
    let Some(first) = prefix.windows(11).position(|w| w == b"/Linearized") else {
        return view;
    };
    let Some(xref) = prefix
        .windows(6)
        .position(|w| w == b"\nxref\r" || w == b"\nxref\n")
    else {
        return view;
    };
    if first >= xref || xref > 1024 {
        return view;
    }
    let Some(trailer) = prefix[xref..]
        .windows(7)
        .position(|w| w == b"trailer")
        .map(|i| i + xref)
    else {
        return view;
    };
    let Some(end) = prefix[trailer..]
        .windows(2)
        .position(|w| w == b">>")
        .map(|i| i + trailer)
    else {
        return view;
    };
    let Some(prev) = prefix[trailer..end]
        .windows(5)
        .position(|w| w == b"/Prev")
        .map(|i| i + trailer + 5)
    else {
        return view;
    };
    let mut start = prev;
    while start < end && prefix[start].is_ascii_whitespace() {
        start += 1;
    }
    let digits = prefix[start..end]
        .iter()
        .take_while(|c| c.is_ascii_digit())
        .count();
    let Some(offset) = std::str::from_utf8(&prefix[start..start + digits])
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
    else {
        return view;
    };
    if offset > end
        && bytes
            .get(offset..)
            .is_some_and(|s| s.starts_with(b"\r\nxref\r") || s.starts_with(b"\r\nxref\n"))
    {
        let actual = (offset + 2).to_string();
        if digits == actual.len() {
            view.to_mut()[start..start + digits].copy_from_slice(actual.as_bytes())
        }
    }
    view
}
pub(crate) fn load(bytes: &[u8]) -> Result<Document> {
    require(bytes.starts_with(b"%PDF-"), "unsupported_format")?;
    let doc = Document::load_mem_with_options(
        &parser_input(bytes),
        LoadOptions {
            strict: true,
            max_decompressed_size: Some(8 * 1024 * 1024),
            ..LoadOptions::default()
        },
    )
    .map_err(|e| Error::detail("pdf_parse_error", e))?;
    require(
        !doc.was_encrypted() && !doc.is_encrypted() && !doc.trailer.has(b"Encrypt"),
        "encrypted_document",
    )?;
    require(doc.objects.len() <= 200_000, "too_many_pdf_objects")?;
    for object in doc.objects.values() {
        if let Ok(dict) = object.as_dict() {
            require(
                !is_name(dict.get(b"Type").ok(), b"Sig") && !is_name(dict.get(b"FT").ok(), b"Sig"),
                "signature_present",
            )?;
        }
    }
    Ok(doc)
}
pub(crate) fn resolve<'a>(doc: &'a Document, object: &'a Object) -> Result<&'a Object> {
    doc.dereference(object)
        .map(|(_, v)| v)
        .map_err(|e| Error::detail("invalid_object_reference", e))
}
pub(crate) fn dict<'a>(doc: &'a Document, object: &'a Object) -> Result<&'a Dictionary> {
    resolve(doc, object)?
        .as_dict()
        .map_err(|_| Error::new("invalid_dictionary"))
}
pub(crate) fn get<'a>(doc: &'a Document, dict: &'a Dictionary, key: &[u8]) -> Result<&'a Object> {
    resolve(
        doc,
        dict.get(key)
            .map_err(|_| Error::new("missing_dictionary_entry"))?,
    )
}
pub(crate) fn opt<'a>(
    doc: &'a Document,
    dict: &'a Dictionary,
    key: &[u8],
) -> Result<Option<&'a Object>> {
    dict.get(key).ok().map(|v| resolve(doc, v)).transpose()
}
pub(crate) fn is_name(object: Option<&Object>, name: &[u8]) -> bool {
    object.and_then(|v| v.as_name().ok()) == Some(name)
}
pub(crate) fn number(object: &Object) -> Result<f64> {
    let n = match object {
        Object::Integer(n) => *n as f64,
        Object::Real(n) => f64::from(*n),
        _ => return Err(Error::new("invalid_numeric_operand")),
    };
    require(n.is_finite(), "nonfinite_numeric_operand")?;
    Ok(n)
}
pub(crate) fn integer(object: &Object, max: u32) -> Result<u32> {
    let n = number(object)?;
    require(
        n.fract() == 0.0 && n >= 0.0 && n <= f64::from(max),
        "invalid_integer_operand",
    )?;
    Ok(n as u32)
}
pub(crate) fn string(object: &Object) -> Result<&[u8]> {
    object
        .as_str()
        .map_err(|_| Error::new("invalid_string_operand"))
}
pub(crate) fn array(object: &Object) -> Result<&[Object]> {
    object
        .as_array()
        .map(Vec::as_slice)
        .map_err(|_| Error::new("invalid_array_operand"))
}
pub(crate) fn stream_bytes(doc: &Document, object: &Object, limit: usize) -> Result<Vec<u8>> {
    let stream = resolve(doc, object)?
        .as_stream()
        .map_err(|_| Error::new("missing_or_invalid_stream"))?;
    decoded(stream, limit)
}
pub(crate) fn decoded(stream: &Stream, limit: usize) -> Result<Vec<u8>> {
    stream
        .get_plain_content_with_limit(limit)
        .map_err(|e| Error::detail("decoded_stream_or_filter_limit", e))
}
pub(crate) fn operations(bytes: &[u8], cancel: &AtomicBool) -> Result<Vec<Operation>> {
    let mut result = Vec::new();
    for op in Content::decode_iter(bytes) {
        checkpoint(cancel)?;
        require(result.len() < 50_000, "too_many_content_operations")?;
        result.push(op.map_err(|e| Error::detail("invalid_content_syntax", e))?);
    }
    Ok(result)
}

pub(crate) fn pages(doc: &Document) -> Result<Vec<ObjectId>> {
    fn visit(
        doc: &Document,
        value: &Object,
        active: &mut BTreeSet<ObjectId>,
        result: &mut Vec<ObjectId>,
        depth: usize,
        visited: &mut usize,
    ) -> Result<()> {
        *visited += 1;
        require(
            depth <= 64 && *visited <= doc.objects.len(),
            "page_tree_limit",
        )?;
        let id = value
            .as_reference()
            .map_err(|_| Error::new("invalid_page_reference"))?;
        require(active.insert(id), "cyclic_page_tree")?;
        let node = dict(doc, value)?;
        if is_name(node.get(b"Type").ok(), b"Page") {
            result.push(id);
        } else {
            require(
                is_name(node.get(b"Type").ok(), b"Pages"),
                "invalid_page_tree",
            )?;
            for child in array(get(doc, node, b"Kids")?)? {
                visit(doc, child, active, result, depth + 1, visited)?;
            }
        }
        // Each page tree node may be reached only once, including across siblings.
        Ok(())
    }
    let mut result = Vec::new();
    let root = doc.catalog().map_err(|_| Error::new("missing_catalog"))?;
    visit(
        doc,
        root.get(b"Pages")
            .map_err(|_| Error::new("missing_pages"))?,
        &mut BTreeSet::new(),
        &mut result,
        0,
        &mut 0,
    )?;
    require(!result.is_empty(), "invalid_page_or_page_limit")?;
    Ok(result)
}
pub(crate) fn inherited<'a>(
    doc: &'a Document,
    id: ObjectId,
    key: &[u8],
) -> Result<Option<&'a Object>> {
    let mut current = doc
        .get_object(id)
        .map_err(|_| Error::new("invalid_page_reference"))?;
    let mut seen = BTreeSet::new();
    for _ in 0..64 {
        let value = dict(doc, current)?;
        if let Some(found) = opt(doc, value, key)? {
            return Ok(Some(found));
        }
        let Ok(parent) = value.get(b"Parent") else {
            return Ok(None);
        };
        let parent_id = parent
            .as_reference()
            .map_err(|_| Error::new("invalid_page_parent"))?;
        require(seen.insert(parent_id), "cyclic_page_parent")?;
        current = resolve(doc, parent)?;
    }
    Err(Error::new("page_parent_limit"))
}
