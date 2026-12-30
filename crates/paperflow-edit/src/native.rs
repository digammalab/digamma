//! PDFium operations stay on the session owner thread.
use crate::{
    Error, Result,
    audit::{self, IDENTITY},
    checkpoint, digest, integrity, pdf, require,
};
use pdfium_render::prelude::*;
use std::sync::atomic::AtomicBool;

/// The transaction already verified byte equality with the live buffer. Check
/// the committed digest and the graph on disk, then use the immutable source
/// (when available) as a separate reference for pages we never edited.
pub(crate) fn validate_copy(
    pdfium: &Pdfium,
    original: Option<&[u8]>,
    expected_hash: [u8; 32],
    written: &[u8],
    edited_pages: &std::collections::BTreeSet<u32>,
    targeted_pages: &std::collections::BTreeSet<u32>,
    cancel: &AtomicBool,
) -> Result<()> {
    checkpoint(cancel)?;
    require(digest(written) == expected_hash, "save_bytes_mismatch")?;
    let after = pdf::load(written)?;
    let ids = pdf::pages(&after)?;
    integrity::snapshot(&after, 0, cancel)?;
    let original = original.map(|bytes| document(pdfium, bytes)).transpose()?;
    let reopened = document(pdfium, written)?;
    require(
        original
            .as_ref()
            .is_none_or(|doc| doc.pages().len() == reopened.pages().len())
            && usize::try_from(reopened.pages().len()).ok() == Some(ids.len()),
        "save_page_count_mismatch",
    )?;
    for (index, id) in ids.iter().enumerate() {
        checkpoint(cancel)?;
        let page = reopened.pages().get(index as i32).map_err(native_error)?;
        let text = page.text().map_err(native_error)?;
        require((0..=1_000_000).contains(&text.len()), "save_text_limit")?;
        let number = (index + 1) as u32;
        if edited_pages.contains(&number) {
            let objects = objects(&page, cancel)?;
            if targeted_pages.contains(&number) {
                // The targeted rewrite already proved the original object
                // relationships. Check the full resource graph for readability.
                integrity::validate_resources(&after, &ids, *id, cancel)?;
                continue;
            }
            let runs = audit::page_runs(&after, *id, cancel)?;
            let independent: Vec<_> = runs.iter().map(|r| r.text.as_str()).collect();
            let native: Vec<_> = objects
                .iter()
                .filter(|o| o.kind == "Text")
                .map(|o| o.text.as_str())
                .collect();
            require(independent == native, "save_independent_text_mismatch")?;
        } else if let Some(original) = &original {
            let old_page = original.pages().get(index as i32).map_err(native_error)?;
            let old_text = old_page.text().map_err(native_error)?;
            require((0..=1_000_000).contains(&old_text.len()), "save_text_limit")?;
            require(text.all() == old_text.all(), "save_reopened_text_mismatch")?;
        }
    }
    checkpoint(cancel)
}

fn native_error(error: impl ToString) -> Error {
    Error::detail("native_error", error)
}
#[derive(Debug, Clone, PartialEq)]
pub struct Object {
    pub index: usize,
    pub kind: String,
    pub text: String,
    pub font: String,
    pub embedded: bool,
    pub size: f32,
    pub bounds: [f32; 4],
    pub matrix: [f32; 6],
    pub render_mode: String,
    pub transparent: bool,
    pub fill: [u8; 4],
    pub stroke: [u8; 4],
    pub stroke_width: f32,
}
impl Object {
    pub fn fingerprint(&self) -> [u8; 32] {
        digest(format!("{self:?}").as_bytes())
    }
}
fn color(value: PdfColor) -> [u8; 4] {
    [value.red(), value.green(), value.blue(), value.alpha()]
}
fn objects(page: &PdfPage<'_>, cancel: &AtomicBool) -> Result<Vec<Object>> {
    require(page.objects().len() <= 16384, "too_many_native_objects")?;
    let text_page = page.text().map_err(native_error)?;
    let page_chars = text_page.len();
    let mut bytes = 0;
    // chars_for_object scans every character on the page. Bound total work
    // on documents with many fragments ending in actual spaces.
    let mut remaining = 250_000;
    page.objects()
        .iter()
        .enumerate()
        .map(|(index, object)| {
            checkpoint(cancel)?;
            let rect = object.bounds().map_err(native_error)?.to_rect();
            // PDFium exposes no FPDFPageObj_GetMatrix for shading objects.
            // Retain their bounds and ordering but never treat them as editable text.
            let matrix = if object.object_type() == PdfPageObjectType::Shading {
                PdfMatrix::identity()
            } else {
                object.matrix().map_err(native_error)?
            };
            // Image/Form objects have no text/path paint style. Asking PDFium
            // for their stroke width can fail before the UI can report that
            // the page has no standalone text. They remain non-editable.
            let has_paint = object.as_text_object().is_some() || object.as_path_object().is_some();
            let mut result = Object {
                index,
                kind: format!("{:?}", object.object_type()),
                text: String::new(),
                font: String::new(),
                embedded: false,
                size: 0.0,
                bounds: [
                    rect.left().value,
                    rect.bottom().value,
                    rect.right().value,
                    rect.top().value,
                ],
                matrix: [
                    matrix.a(),
                    matrix.b(),
                    matrix.c(),
                    matrix.d(),
                    matrix.e(),
                    matrix.f(),
                ],
                render_mode: String::new(),
                transparent: object.has_transparency(),
                fill: if has_paint {
                    color(object.fill_color().map_err(native_error)?)
                } else {
                    [0; 4]
                },
                stroke: if has_paint {
                    color(object.stroke_color().map_err(native_error)?)
                } else {
                    [0; 4]
                },
                stroke_width: if has_paint {
                    object.stroke_width().map_err(native_error)?.value
                } else {
                    0.0
                },
            };
            if let Some(text) = object.as_text_object() {
                result.text = text_page.for_object(text);
                if let Some(raw) = result.text.strip_suffix(' ')
                    && (1..=remaining).contains(&page_chars)
                {
                    remaining -= page_chars;
                    // PDFium can append a layout separator before the next
                    // column. A space actually encoded in the PDF must stay.
                    if let Ok(chars) = text_page.chars_for_object(text)
                        && chars
                            .iter()
                            .map(|c| c.unicode_char())
                            .eq(raw.chars().map(Some))
                        && let Some(last) = chars.last_char_index()
                        && let Ok(next) = text_page.chars().get(last + 1)
                        && next.unicode_char() == Some(' ')
                        && next.is_generated().unwrap_or(false)
                    {
                        result.text.pop();
                    }
                }
                require(result.text.len() <= 4096, "native_text_object_limit")?;
                result.font = text.font().name();
                result.embedded = text.font().is_embedded().map_err(native_error)?;
                result.size = text.unscaled_font_size().value;
                result.render_mode = format!("{:?}", text.render_mode());
            }
            bytes += result.text.len()
                + result.font.len()
                + result.kind.len()
                + result.render_mode.len();
            require(bytes <= 1024 * 1024, "native_catalog_bytes_limit")?;
            Ok(result)
        })
        .collect()
}
pub(crate) fn document<'a>(pdfium: &'a Pdfium, bytes: &'a [u8]) -> Result<PdfDocument<'a>> {
    let doc = pdfium
        .load_pdf_from_byte_slice(bytes, None)
        .map_err(native_error)?;
    require(!doc.pages().is_empty(), "invalid_page_or_page_limit")?;
    require(
        doc.permissions()
            .security_handler_revision()
            .map_err(native_error)?
            == PdfSecurityHandlerRevision::Unprotected,
        "encrypted_document",
    )?;
    require(doc.signatures().is_empty(), "signature_present")?;
    Ok(doc)
}
pub(crate) fn catalog(
    pdfium: &Pdfium,
    bytes: &[u8],
    page: u32,
    cancel: &AtomicBool,
) -> Result<Vec<Object>> {
    checkpoint(cancel)?;
    let doc = document(pdfium, bytes)?;
    let index = page
        .checked_sub(1)
        .ok_or_else(|| Error::new("invalid_page_or_page_limit"))?;
    let page = doc
        .pages()
        .get(i32::try_from(index).map_err(|_| Error::new("invalid_page"))?)
        .map_err(native_error)?;
    objects(&page, cancel)
}
fn target_geometry(object: &Object) -> Result<()> {
    require(object.kind == "Text", "not_root_text")?;
    require(
        !object.transparent && object.render_mode == "FilledUnstroked",
        "transparency_or_render_mode",
    )?;
    require(
        object
            .bounds
            .iter()
            .chain(&object.matrix)
            .all(|n| n.is_finite())
            && object.size.is_finite()
            && (1.0..=144.0).contains(&object.size)
            && object.bounds[2] > object.bounds[0]
            && object.bounds[3] > object.bounds[1]
            && object.matrix[..4]
                .iter()
                .zip(IDENTITY)
                .all(|(a, b)| (f64::from(*a) - b).abs() <= 0.0001),
        "object_transform_or_bounds",
    )
}
#[derive(Clone, Copy)]
pub(crate) struct Replacement<'a> {
    pub page: u32,
    pub index: usize,
    pub fingerprint: [u8; 32],
    pub expected: &'a str,
    pub replacement: &'a str,
}
#[derive(Debug, Default, Clone, Copy)]
pub struct PrepareMetrics {
    pub native_entries: u64,
    pub serialized_candidates: u64,
}

fn distinct_object<'a>(before: &'a [Object], request: Replacement<'_>) -> Result<&'a Object> {
    let target = before
        .get(request.index)
        .ok_or_else(|| Error::new("invalid_object_index"))?;
    require(
        target.fingerprint() == request.fingerprint,
        "object_fingerprint_mismatch",
    )?;
    require(
        target.text == request.expected
            && !before.iter().any(|other| {
                other.index != target.index
                    && other.kind == "Text"
                    && (other.text == target.text || other.matrix[4..] == target.matrix[4..])
                    && other.bounds[0].max(target.bounds[0]) < other.bounds[2].min(target.bounds[2])
                    && other.bounds[1].max(target.bounds[1]) < other.bounds[3].min(target.bounds[3])
            }),
        "native_selection_not_unique_or_stale",
    )?;
    Ok(target)
}

fn same_position(run: &audit::Run, object: &Object) -> bool {
    run.matrix
        .iter()
        .zip(object.matrix)
        .all(|(a, b)| (*a - f64::from(b)).abs() <= 0.001)
}

// Keep the native catalog for the caller when a repeat required it during
// preflight. The ordinal is among text objects only: paths also have PDFium IDs.
fn strict_audit<'a>(
    pdfium: &'a Pdfium,
    source: &'a [u8],
    parsed: &lopdf::Document,
    request: Replacement<'_>,
    replacement: Option<&str>,
    cancel: &AtomicBool,
) -> Result<(audit::Audit, PdfDocument<'a>, Option<Vec<Object>>)> {
    let mut loaded = None;
    let load = || {
        let doc = document(pdfium, source)?;
        let page = doc
            .pages()
            .get((request.page - 1) as i32)
            .map_err(native_error)?;
        let before = objects(&page, cancel)?;
        drop(page);
        Ok::<_, Error>((doc, before))
    };
    let audit = audit::audit_document(
        parsed,
        request.page,
        request.expected,
        replacement,
        cancel,
        |runs| {
            let (_, objects) = loaded.insert(load()?);
            let target = distinct_object(objects, request)?;
            let ordinal = objects[..request.index]
                .iter()
                .filter(|o| o.kind == "Text")
                .count();
            require(
                runs.len() == objects.iter().filter(|o| o.kind == "Text").count()
                    && runs
                        .get(ordinal)
                        .is_some_and(|run| same_position(run, target))
                    && !runs.iter().enumerate().any(|(i, run)| {
                        i != ordinal && run.text == request.expected && same_position(run, target)
                    }),
                "expected_text_run_not_unique",
            )?;
            Ok(ordinal)
        },
    )?;
    match loaded {
        Some((doc, before)) => Ok((audit, doc, Some(before))),
        None => Ok((audit, document(pdfium, source)?, None)),
    }
}

fn validate_selection(
    page: &PdfPage<'_>,
    cached: Option<Vec<Object>>,
    audit: &audit::Audit,
    request: Replacement<'_>,
    cancel: &AtomicBool,
) -> Result<Vec<Object>> {
    let Replacement {
        index,
        expected,
        replacement,
        ..
    } = request;
    let before = match cached {
        Some(before) => before,
        None => objects(page, cancel)?,
    };
    let target = distinct_object(&before, request)?;
    target_geometry(target)?;
    require(
        before.iter().filter(|o| o.text == expected).count()
            == audit.runs.iter().filter(|r| r.text == expected).count(),
        "expected_text_run_not_unique",
    )?;
    require(
        target.font == audit.target.font_name
            && (f64::from(target.size) - audit.target.size).abs() <= 0.0001
            && same_position(&audit.target, target),
        "native_geometry_or_font_disagrees_with_audit",
    )?;
    if target.embedded {
        let object = page.objects().get(index).map_err(native_error)?;
        let data = object
            .as_text_object()
            .ok_or_else(|| Error::new("not_root_text"))?
            .font()
            .data()
            .map_err(native_error)?;
        require(
            data.len() <= 8 * 1024 * 1024 && digest(&data) == audit.target.font_program_hash,
            "native_font_program_disagrees_with_audit",
        )?;
    } else {
        require(
            matches!(
                target.font.as_str(),
                "Helvetica" | "Courier" | "Times-Roman"
            ) && expected.is_ascii()
                && replacement.is_ascii(),
            "unqualified_external_font",
        )?;
    }
    Ok(before)
}
/// The same original-object checks as replace, without set_text/save/metrics or
/// publication. The returned UI proof is tied to the caller's exact token.
pub(crate) fn inspect(
    pdfium: &Pdfium,
    source: &[u8],
    request: Replacement<'_>,
    cancel: &AtomicBool,
) -> Result<()> {
    checkpoint(cancel)?;
    let parsed = pdf::load(source)?;
    let (audit, doc, before) = strict_audit(pdfium, source, &parsed, request, None, cancel)?;
    integrity::snapshot(&parsed, request.page, cancel)?;
    let page = doc
        .pages()
        .get((request.page - 1) as i32)
        .map_err(native_error)?;
    validate_selection(&page, before, &audit, request, cancel)?;
    checkpoint(cancel)
}
pub(crate) fn format_options(
    pdfium: &Pdfium,
    source: &[u8],
    request: Replacement<'_>,
    key: crate::session::Key,
    cancel: &AtomicBool,
) -> Result<Vec<crate::formatting::FontChoice>> {
    checkpoint(cancel)?;
    let parsed = pdf::load(source)?;
    let (audit, doc, before) = strict_audit(pdfium, source, &parsed, request, None, cancel)?;
    integrity::snapshot(&parsed, request.page, cancel)?;
    let page = doc
        .pages()
        .get((request.page - 1) as i32)
        .map_err(native_error)?;
    validate_selection(&page, before, &audit, request, cancel)?;
    let mut result = crate::formatting::choices(&parsed, &audit, key, cancel)?;
    if audit.target.font.map.is_some() {
        result.extend(crate::system_fonts::choices(key, request.page, cancel)?);
    }
    Ok(result)
}
pub(crate) fn replace_formatted(
    pdfium: &Pdfium,
    source: &[u8],
    request: Replacement<'_>,
    key: crate::session::Key,
    style: &crate::formatting::Style,
    cancel: &AtomicBool,
    metrics: &mut PrepareMetrics,
) -> Result<Vec<u8>> {
    checkpoint(cancel)?;
    require(
        source.len() <= crate::pdf_buffer_budget(),
        "pdf_memory_budget",
    )?;
    require(
        crate::supported_text(request.replacement),
        "unqualified_request_text",
    )?;
    let mut parsed = pdf::load(source)?;
    let (audit, doc, before) = strict_audit(pdfium, source, &parsed, request, None, cancel)?;
    let style =
        crate::formatting::resolve(&parsed, &audit, key, style, request.replacement, cancel)?;
    let before_integrity = integrity::snapshot(&parsed, request.page, cancel)?;
    let page_index = (request.page - 1) as i32;
    let before = {
        let page = doc.pages().get(page_index).map_err(native_error)?;
        validate_selection(
            &page,
            before,
            &audit,
            Replacement {
                replacement: request.expected,
                ..request
            },
            cancel,
        )?
    };
    drop(doc);
    let target = &before[request.index];
    checkpoint(cancel)?;
    metrics.native_entries = metrics.native_entries.saturating_add(1);
    let candidate =
        crate::formatting::rewrite(&mut parsed, &audit, &style, request.replacement, cancel)?;
    metrics.serialized_candidates = metrics.serialized_candidates.saturating_add(1);
    checkpoint(cancel)?;
    let reopened = document(pdfium, &candidate)?;
    let page = reopened.pages().get(page_index).map_err(native_error)?;
    let after = objects(&page, cancel)?;
    require(before.len() == after.len(), "native_object_count_changed")?;
    let new = &after[request.index];
    target_geometry(new)?;
    placement(
        &parsed,
        request.page,
        &before,
        new,
        request.index,
        style.grow || style.offset != [0.0; 2],
    )?;
    // Oversized text can overlap neighbouring text-page regions. Reject its
    // geometry first so the user gets the actionable frame/size refusal.
    for (i, (old, new)) in before.iter().zip(&after).enumerate() {
        if i != request.index {
            require(old == new, "native_neighbor_changed")?;
        }
    }
    require(
        new.text == request.replacement
            && new.font == style.font.name
            && (new.size - style.points).abs() <= 0.0001
            && new.embedded == style.font.map.is_some(),
        "format_native_style_mismatch",
    )?;
    if let Some(rgb) = style.rgb {
        require(
            new.fill == [rgb[0], rgb[1], rgb[2], 255],
            "format_native_color_mismatch",
        )?;
    }
    let mut normalized = new.clone();
    normalized.text = target.text.clone();
    normalized.bounds = target.bounds;
    normalized.font = target.font.clone();
    normalized.size = target.size;
    normalized.embedded = target.embedded;
    let expected_matrix = crate::position::matrix(target.matrix, style.offset);
    require(
        new.matrix
            .iter()
            .zip(expected_matrix)
            .all(|(a, b)| (*a - b).abs() <= 0.002),
        "format_position_mismatch",
    )?;
    normalized.matrix = target.matrix;
    if style.rgb.is_some() {
        normalized.fill = target.fill;
    }
    require(normalized == *target, "native_target_style_changed")?;
    if new.embedded {
        let object = page.objects().get(request.index).map_err(native_error)?;
        let data = object
            .as_text_object()
            .ok_or_else(|| Error::new("not_root_text"))?
            .font()
            .data()
            .map_err(native_error)?;
        require(
            data.len() <= 8 * 1024 * 1024 && digest(&data) == style.font.program_hash,
            "native_font_program_disagrees_with_audit",
        )?;
    }
    drop(page);
    drop(reopened);
    let after_doc = pdf::load(&candidate)?;
    let ids = pdf::pages(&after_doc)?;
    let after_runs = audit::page_runs(&after_doc, ids[(request.page - 1) as usize], cancel)?;
    require(
        audit.runs.len() == after_runs.len(),
        "independent_output_run_count_mismatch",
    )?;
    for (old, new) in audit.runs.iter().zip(after_runs) {
        let changed = old.operation == audit.target.operation;
        let mut expected_matrix = old.matrix;
        if changed {
            expected_matrix[4] += f64::from(style.offset[0]);
            expected_matrix[5] += f64::from(style.offset[1]);
        }
        let (text, font, size, program, cmap) = if changed {
            (
                request.replacement,
                style.font.name.as_str(),
                f64::from(style.points),
                style.font.program_hash,
                style.font.cmap_hash,
            )
        } else {
            (
                old.text.as_str(),
                old.font_name.as_str(),
                old.size,
                old.font_program_hash,
                old.cmap_hash,
            )
        };
        require(
            new.text == text
                && new.font_name == font
                && (new.size - size).abs() <= 0.0001
                && new.font_program_hash == program
                && new.cmap_hash == cmap
                && new
                    .matrix
                    .iter()
                    .zip(expected_matrix)
                    .all(|(a, b)| (*a - b).abs() <= 0.001),
            "format_independent_style_mismatch",
        )?;
        let fill = if changed {
            style
                .rgb
                .map(crate::paint::Paint::from_rgb8)
                .unwrap_or(old.fill)
        } else {
            old.fill
        };
        require(
            new.fill.close(fill) && new.stroke.close(old.stroke),
            "format_independent_color_mismatch",
        )?;
    }
    require(
        before_integrity == integrity::snapshot(&after_doc, request.page, cancel)?,
        "independent_output_integrity_mismatch",
    )?;
    checkpoint(cancel)?;
    Ok(candidate)
}
fn targeted_source(
    pdfium: &Pdfium,
    source: &[u8],
    request: Replacement<'_>,
    cancel: &AtomicBool,
    truetype: bool,
) -> Result<(lopdf::Document, crate::targeted::Audit, Vec<Object>)> {
    checkpoint(cancel)?;
    require(
        crate::supported_text(request.expected),
        "unqualified_request_text",
    )?;
    let parsed = pdf::load(source)?;
    audit::edit_page(&parsed, request.page)?;
    // Keep strict-profile refusal precedence and avoid native enumeration for
    // pages that cannot use this additional existing-Type1 profile.
    require(
        crate::targeted::available_font(&parsed, request.page, "", truetype)?,
        "type1_profile_unavailable",
    )?;
    let before = {
        let doc = document(pdfium, source)?;
        let page = doc
            .pages()
            .get((request.page - 1) as i32)
            .map_err(native_error)?;
        objects(&page, cancel)?
    };
    let target = before
        .get(request.index)
        .ok_or_else(|| Error::new("invalid_object_index"))?;
    require(target.embedded, "type1_profile_unavailable")?;
    require(
        crate::targeted::available_font(&parsed, request.page, &target.font, truetype)?,
        "type1_profile_unavailable",
    )?;
    distinct_object(&before, request)?;
    require(
        target.kind == "Text" && !target.transparent && target.render_mode == "FilledUnstroked",
        "transparency_or_render_mode",
    )?;
    require(
        target.size.is_finite()
            && (1.0..=144.0).contains(&target.size)
            && target
                .bounds
                .iter()
                .chain(&target.matrix)
                .all(|n| n.is_finite())
            && target.bounds[2] > target.bounds[0]
            && target.bounds[3] > target.bounds[1]
            && target.matrix[0] > 0.0
            && target.matrix[3] > 0.0
            && target.matrix[1].abs() < 0.0001
            && target.matrix[2].abs() < 0.0001,
        "object_transform_or_bounds",
    )?;
    let audit = crate::targeted::inspect(&parsed, request.page, target, &before, cancel, truetype)?;
    Ok((parsed, audit, before))
}
pub(crate) fn inspect_targeted(
    pdfium: &Pdfium,
    source: &[u8],
    request: Replacement<'_>,
    cancel: &AtomicBool,
) -> Result<()> {
    let (parsed, _, _) = targeted_source(pdfium, source, request, cancel, false)?;
    integrity::snapshot(&parsed, request.page, cancel)?;
    checkpoint(cancel)
}
pub(crate) fn annotation_entry(
    pdfium: &Pdfium,
    source: &[u8],
    key: crate::session::Key,
    page: u32,
    index: usize,
    cancel: &AtomicBool,
) -> Result<crate::annotation::Entry> {
    let e = crate::annotation::entry(source, key, page, index, cancel)?;
    let doc = document(pdfium, source)?;
    let p = doc.pages().get((page - 1) as i32).map_err(native_error)?;
    let a = p.annotations().get(index).map_err(native_error)?;
    let kind = if e.mark.style.kind == crate::annotation::Kind::StrikeOut {
        "Strikeout"
    } else {
        e.mark.style.kind.name(!e.mark.rects.is_empty())
    };
    let b = a.bounds().map_err(native_error)?;
    require(
        format!("{:?}", a.annotation_type()) == kind
            && a.creator().unwrap_or_default() == e.mark.author
            && a.contents().unwrap_or_default() == e.mark.contents
            && [
                b.left().value,
                b.bottom().value,
                b.right().value,
                b.top().value,
            ]
            .iter()
            .zip(e.bounds)
            .all(|(a, b)| (*a - b).abs() <= 0.01),
        "annotation_stale_selection",
    )?;
    Ok(e)
}
pub(crate) fn update_annotation(
    pdfium: &Pdfium,
    source: &[u8],
    change: &crate::annotation::Change,
    cancel: &AtomicBool,
) -> Result<Vec<u8>> {
    let t = change.token;
    let e = annotation_entry(pdfium, source, t.key, t.page, t.index, cancel)?;
    require(e.token == t, "annotation_stale_selection")?;
    let output = crate::annotation::update(source, change, cancel)?;
    let a = document(pdfium, source)?;
    let b = document(pdfium, &output)?;
    let p = a.pages().get((t.page - 1) as i32).map_err(native_error)?;
    let q = b.pages().get((t.page - 1) as i32).map_err(native_error)?;
    require(
        p.annotations().len() == q.annotations().len()
            && objects(&p, cancel)? == objects(&q, cancel)?
            && p.text().map_err(native_error)?.all() == q.text().map_err(native_error)?.all(),
        "annotation_original_changed",
    )?;
    let updated = q.annotations().get(t.index).map_err(native_error)?;
    let bounds = updated.bounds().map_err(native_error)?;
    let offset = {
        let doc = pdf::load(source)?;
        audit::annotation_page(&doc, t.page)?
            .1
            .delta_to_user(change.offset.unwrap_or([0.0; 2]))
    };
    require(
        updated.creator().unwrap_or_default() == change.author
            && updated.contents().unwrap_or_default() == change.contents
            && [
                bounds.left().value,
                bounds.bottom().value,
                bounds.right().value,
                bounds.top().value,
            ]
            .iter()
            .enumerate()
            .all(|(i, n)| (*n - e.bounds[i] - offset[i % 2]).abs() <= 0.002),
        "annotation_output_mismatch",
    )?;
    drop(updated);
    drop(q);
    drop(p);
    drop(b);
    drop(a);
    checkpoint(cancel)?;
    Ok(output)
}
pub(crate) fn remove_annotation(
    pdfium: &Pdfium,
    source: &[u8],
    token: crate::annotation::Token,
    cancel: &AtomicBool,
) -> Result<Vec<u8>> {
    let e = annotation_entry(pdfium, source, token.key, token.page, token.index, cancel)?;
    require(e.token == token, "annotation_stale_selection")?;
    let (output, removed) = crate::annotation::remove_counted(source, token, cancel)?;
    let before = document(pdfium, source)?;
    let after = document(pdfium, &output)?;
    let a = before
        .pages()
        .get((token.page - 1) as i32)
        .map_err(native_error)?;
    let b = after
        .pages()
        .get((token.page - 1) as i32)
        .map_err(native_error)?;
    require(
        a.annotations().len() == b.annotations().len() + removed
            && objects(&a, cancel)? == objects(&b, cancel)?
            && a.text().map_err(native_error)?.all() == b.text().map_err(native_error)?.all(),
        "annotation_output_mismatch",
    )?;
    drop(b);
    drop(a);
    drop(after);
    drop(before);
    checkpoint(cancel)?;
    Ok(output)
}
pub(crate) fn annotate(
    pdfium: &Pdfium,
    source: &[u8],
    mark: &crate::annotation::Mark,
    cancel: &AtomicBool,
) -> Result<Vec<u8>> {
    let output = crate::annotation::rewrite(source, mark, cancel)?;
    let before = document(pdfium, source)?;
    let after = document(pdfium, &output)?;
    require(
        before.pages().len() == after.pages().len(),
        "annotation_original_changed",
    )?;
    let p = (mark.page - 1) as i32;
    let a = before.pages().get(p).map_err(native_error)?;
    let b = after.pages().get(p).map_err(native_error)?;
    require(
        objects(&a, cancel)? == objects(&b, cancel)?
            && a.text().map_err(native_error)?.all() == b.text().map_err(native_error)?.all(),
        "annotation_original_changed",
    )?;
    require(
        b.annotations().len() == a.annotations().len() + 1,
        "annotation_output_mismatch",
    )?;
    if let Some(target) = &mark.reply_to {
        let parent = a.annotations().get(target.index).map_err(native_error)?;
        let kind = if target.highlight {
            PdfPageAnnotationType::Highlight
        } else {
            PdfPageAnnotationType::Text
        };
        require(
            a.annotations().len() == target.count
                && parent.annotation_type() == kind
                && target.matches(
                    &parent.creator().unwrap_or_default(),
                    &parent.contents().unwrap_or_default(),
                ),
            "annotation_stale_selection",
        )?;
        let reply = b.annotations().get(target.count).map_err(native_error)?;
        require(
            reply.annotation_type() == PdfPageAnnotationType::Text
                && reply.creator().unwrap_or_default() == mark.author
                && reply.contents().unwrap_or_default() == mark.contents,
            "annotation_output_mismatch",
        )?;
    }
    drop(b);
    drop(a);
    drop(after);
    drop(before);
    checkpoint(cancel)?;
    Ok(output)
}
pub(crate) fn replace_targeted(
    pdfium: &Pdfium,
    source: &[u8],
    request: Replacement<'_>,
    style: &crate::formatting::Style,
    cancel: &AtomicBool,
    metrics: &mut PrepareMetrics,
) -> Result<Vec<u8>> {
    require(
        crate::supported_text(request.replacement),
        "unqualified_request_text",
    )?;
    let installed = style.font.as_ref().is_some_and(|t| t.is_installed());
    let offset = crate::position::validate(style.offset)?;
    let (mut parsed, audit, before) = targeted_source(pdfium, source, request, cancel, installed)?;
    let original = integrity::snapshot(&parsed, request.page, cancel)?;
    let imported = if let Some(token) = style.font.as_ref().filter(|_| installed) {
        Some(crate::system_fonts::embed(
            &mut parsed,
            token,
            request.replacement,
            cancel,
        )?)
    } else {
        None
    };
    let candidate = crate::targeted::rewrite(
        &mut parsed,
        &audit,
        request.replacement,
        request.expected,
        style,
        cancel,
        imported.as_ref(),
    )?;
    metrics.native_entries = metrics.native_entries.saturating_add(1);
    metrics.serialized_candidates = metrics.serialized_candidates.saturating_add(1);
    let reopened = document(pdfium, &candidate)?;
    let page = reopened
        .pages()
        .get((request.page - 1) as i32)
        .map_err(native_error)?;
    let after = objects(&page, cancel)?;
    require(before.len() == after.len(), "native_object_count_changed")?;
    let new = &after[request.index];
    placement(
        &parsed,
        request.page,
        &before,
        new,
        request.index,
        style.grow || offset != [0.0; 2],
    )?;
    // Text-page extraction can merge overlapping words. Report the geometric
    // refusal first, then require exact text for every candidate that fits.
    require(
        new.text == request.replacement,
        "independent_output_run_mismatch",
    )?;
    for (index, (old, new)) in before.iter().zip(&after).enumerate() {
        let mut normalized = new.clone();
        let mut expected_matrix = old.matrix;
        if index == request.index {
            expected_matrix = crate::position::matrix(old.matrix, offset);
            if let Some(i) = &imported {
                require(
                    new.font == i.font.name && new.embedded,
                    "format_native_style_mismatch",
                )?;
                normalized.font = old.font.clone();
                normalized.embedded = old.embedded;
            }
            require(
                (new.size - style.points.unwrap_or(old.size)).abs() <= 0.0001,
                "format_native_style_mismatch",
            )?;
            if let Some(rgb) = style.rgb {
                require(
                    new.fill == [rgb[0], rgb[1], rgb[2], 255],
                    "format_native_color_mismatch",
                )?;
                normalized.fill = old.fill;
            }
            normalized.text = old.text.clone();
            normalized.size = old.size;
            normalized.bounds = old.bounds;
        }
        require(
            normalized
                .matrix
                .iter()
                .zip(expected_matrix)
                .all(|(a, b)| (*a - b).abs() <= 0.002),
            "native_neighbor_changed",
        )
        .map_err(|e| {
            Error::detail(
                e.code,
                format!(
                    "object {index} matrix {:?} -> {:?}",
                    old.matrix, normalized.matrix
                ),
            )
        })?;
        require(
            normalized
                .bounds
                .iter()
                .zip(old.bounds)
                .all(|(a, b)| (*a - b).abs() <= 0.002),
            "native_neighbor_changed",
        )
        .map_err(|e| {
            Error::detail(
                e.code,
                format!(
                    "object {index} bounds {:?} -> {:?}",
                    old.bounds, normalized.bounds
                ),
            )
        })?;
        normalized.matrix = old.matrix;
        normalized.bounds = old.bounds;
        require(normalized == *old, "native_neighbor_changed").map_err(|e| {
            Error::detail(
                e.code,
                format!("object {index} attributes {old:?} -> {normalized:?}"),
            )
        })?;
    }
    drop(page);
    drop(reopened);
    let mut after = pdf::load(&candidate)?;
    integrity::resources_unchanged(&parsed, &after, request.page, cancel)?;
    if let Some(i) = &imported {
        let id = audit::edit_page(&after, request.page)?;
        after
            .get_dictionary_mut(id)
            .map_err(|_| Error::new("invalid_page_reference"))?
            .set("Resources", i.original_resources.clone());
    }
    require(
        original == integrity::snapshot(&after, request.page, cancel)?,
        "independent_output_integrity_mismatch",
    )?;
    checkpoint(cancel)?;
    Ok(candidate)
}
fn check_page_bounds(doc: &lopdf::Document, page: u32, bounds: [f32; 4]) -> Result<()> {
    // Ink bounds use PDF coordinates. A crop can be inherited or extend
    // outside the media rectangle. Use the same intersection as annotations.
    let (_, frame) = audit::annotation_page(doc, page)?;
    let [left, bottom, right, top] = frame.crop;
    require(
        bounds.iter().all(|n| n.is_finite())
            && bounds[2] > bounds[0]
            && bounds[3] > bounds[1]
            && bounds[0] >= left
            && bounds[1] >= bottom
            && bounds[2] <= right
            && bounds[3] <= top,
        "replacement_outside_page",
    )
}

fn placement(
    doc: &lopdf::Document,
    page: u32,
    before: &[Object],
    new: &Object,
    index: usize,
    grow: bool,
) -> Result<()> {
    let old = &before[index];
    check_page_bounds(doc, page, new.bounds)?;
    if !grow {
        return require(
            new.bounds[0] >= old.bounds[0] - 2.0
                && new.bounds[1] >= old.bounds[1] - 2.0
                && new.bounds[2] <= old.bounds[2] + 2.0
                && new.bounds[3] <= old.bounds[3] + 2.0,
            "replacement_exceeds_bounds",
        );
    }
    for (n, o) in before.iter().enumerate() {
        if n == index || (o.kind == "Text" && o.text.trim().is_empty()) {
            continue;
        }
        // A background already containing the full original object may
        // contain a longer line too. Other graphics must not be covered.
        if o.kind != "Text"
            && o.bounds[0] <= old.bounds[0]
            && o.bounds[1] <= old.bounds[1]
            && o.bounds[2] >= old.bounds[2]
            && o.bounds[3] >= old.bounds[3]
        {
            continue;
        }
        let overlap = [
            new.bounds[0].max(o.bounds[0]),
            new.bounds[1].max(o.bounds[1]),
            new.bounds[2].min(o.bounds[2]),
            new.bounds[3].min(o.bounds[3]),
        ];
        if overlap[2] - overlap[0] > 0.01 && overlap[3] - overlap[1] > 0.01 {
            // Retain the existing two-point ink-frame tolerance: changing
            // first/last letters changes their bearings even in shorter text.
            // Growth beyond that frame may not cover another object.
            const INK_TOLERANCE: f32 = 2.0;
            require(
                overlap[0] >= old.bounds[0] - INK_TOLERANCE
                    && overlap[1] >= old.bounds[1] - INK_TOLERANCE
                    && overlap[2] <= old.bounds[2] + INK_TOLERANCE
                    && overlap[3] <= old.bounds[3] + INK_TOLERANCE,
                "replacement_overlaps_text",
            )?;
        }
    }
    Ok(())
}
pub(crate) fn replace(
    pdfium: &Pdfium,
    source: &[u8],
    request: Replacement<'_>,
    cancel: &AtomicBool,
    metrics: &mut PrepareMetrics,
) -> Result<Vec<u8>> {
    let Replacement {
        page: page_number,
        index,
        replacement,
        ..
    } = request;
    checkpoint(cancel)?;
    let parsed = pdf::load(source)?;
    let (audit, doc, before) =
        strict_audit(pdfium, source, &parsed, request, Some(replacement), cancel)?;
    let before_integrity = integrity::snapshot(&parsed, page_number, cancel)?;
    metrics.native_entries = metrics.native_entries.saturating_add(1);
    let page_index = (page_number - 1) as i32;
    let mut page = doc.pages().get(page_index).map_err(native_error)?;
    let before = validate_selection(&page, before, &audit, request, cancel)?;
    let target = &before[index];
    checkpoint(cancel)?;
    let mut object = page.objects().get(index).map_err(native_error)?;
    object
        .as_text_object_mut()
        .ok_or_else(|| Error::new("not_root_text"))?
        .set_text(replacement)
        .map_err(native_error)?;
    let rect = object.bounds().map_err(native_error)?.to_rect();
    require(
        rect.left().value >= target.bounds[0] - 2.0
            && rect.bottom().value >= target.bounds[1] - 2.0
            && rect.right().value <= target.bounds[2] + 2.0
            && rect.top().value <= target.bounds[3] + 2.0,
        "replacement_exceeds_bounds",
    )?;
    drop(object);
    checkpoint(cancel)?;
    page.regenerate_content().map_err(native_error)?;
    drop(page);
    checkpoint(cancel)?;
    let candidate = doc.save_to_bytes().map_err(native_error)?;
    drop(doc);
    metrics.serialized_candidates = metrics.serialized_candidates.saturating_add(1);
    require(
        candidate.len() <= crate::pdf_buffer_budget(),
        "candidate_bytes_limit",
    )?;
    checkpoint(cancel)?;
    let reopened = document(pdfium, &candidate)?;
    let page = reopened.pages().get(page_index).map_err(native_error)?;
    let after = objects(&page, cancel)?;
    require(before.len() == after.len(), "native_object_count_changed")?;
    for (i, (old, new)) in before.iter().zip(&after).enumerate() {
        if i != index {
            require(old == new, "native_neighbor_changed")?;
        }
    }
    let new = after
        .get(index)
        .ok_or_else(|| Error::new("invalid_object_index"))?;
    check_page_bounds(&parsed, page_number, new.bounds)?;
    let mut normalized = new.clone();
    normalized.text = target.text.clone();
    normalized.bounds = target.bounds;
    require(
        new.text == replacement && normalized == *target,
        "native_target_style_changed",
    )?;
    drop(page);
    drop(reopened);
    let after_doc = pdf::load(&candidate)?;
    let ids = pdf::pages(&after_doc)?;
    let after_runs = audit::page_runs(&after_doc, ids[(page_number - 1) as usize], cancel)?;
    require(
        audit.runs.len() == after_runs.len(),
        "independent_output_run_count_mismatch",
    )?;
    for (old, new) in audit.runs.iter().zip(after_runs) {
        let wanted = if old.operation == audit.target.operation {
            replacement
        } else {
            &old.text
        };
        require(
            new.text == wanted
                && new.font_name == old.font_name
                && old.fill.close_after_regeneration(new.fill)
                && old.stroke.close_after_regeneration(new.stroke)
                && (new.size - old.size).abs() <= 0.0001
                && new
                    .matrix
                    .iter()
                    .zip(old.matrix)
                    .all(|(a, b)| (*a - b).abs() <= 0.001),
            "independent_output_run_mismatch",
        )?;
    }
    require(
        before_integrity == integrity::snapshot(&after_doc, page_number, cancel)?,
        "independent_output_integrity_mismatch",
    )?;
    checkpoint(cancel)?;
    Ok(candidate)
}
#[derive(Debug)]
pub struct Pixels {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}
pub(crate) fn render(
    pdfium: &Pdfium,
    bytes: &[u8],
    page: u32,
    width: u16,
    height: u16,
    hidden: &[usize],
    cancel: &AtomicBool,
) -> Result<Pixels> {
    checkpoint(cancel)?;
    require(
        (1..=2048).contains(&width) && (1..=2048).contains(&height),
        "invalid_render_size",
    )?;
    let doc = document(pdfium, bytes)?;
    let index = page
        .checked_sub(1)
        .ok_or_else(|| Error::new("invalid_page_or_page_limit"))?;
    let page = doc
        .pages()
        .get(i32::try_from(index).map_err(|_| Error::new("invalid_page"))?)
        .map_err(native_error)?;
    // This document is private to this render. Do not regenerate, remove
    // or save objects here. PDFium composites all other layers as usual.
    for &slot in hidden {
        checkpoint(cancel)?;
        let mut object = page.objects().get(slot).map_err(native_error)?;
        require(
            // The paragraph mask can also carry a recognized fraction
            // rule or accent. Only inactivate these in this private render.
            object.as_text_object().is_some() || object.as_path_object().is_some(),
            "native_selection_not_unique_or_stale",
        )?;
        object.set_inactive().map_err(native_error)?;
    }
    let bitmap = page
        .render_with_config(
            &PdfRenderConfig::new()
                .set_target_width(i32::from(width))
                .set_target_height(i32::from(height)),
        )
        .map_err(native_error)?;
    checkpoint(cancel)?;
    let rgba = bitmap.as_rgba_bytes();
    require(rgba.len() <= 16 * 1024 * 1024, "render_bytes_limit")?;
    Ok(Pixels {
        width: bitmap.width() as u32,
        height: bitmap.height() as u32,
        rgba,
    })
}
