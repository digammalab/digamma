//! Formatting within the existing strict text profile. Only already-present,
//! qualified page fonts are reused; native objects never cross this boundary.
use crate::{
    Error, Result,
    audit::{self, Audit, Run},
    checkpoint,
    font::Font,
    paint::Paint,
    pdf, require,
    session::Key,
};
use lopdf::{
    Document, Object, StringFormat,
    content::{Content, Operation},
};
use std::{
    collections::BTreeSet,
    sync::{Arc, atomic::AtomicBool},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FontToken {
    pub key: Key,
    pub page: u32,
    pub resource: Vec<u8>,
    pub fingerprint: [u8; 32],
}
impl FontToken {
    pub fn is_installed(&self) -> bool {
        crate::system_fonts::is_installed(self)
    }
}
#[derive(Debug, Clone)]
pub struct FontChoice {
    pub token: FontToken,
    pub name: String,
    pub embedded: bool,
}
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Style {
    pub font: Option<FontToken>,
    pub points: Option<f32>,
    /// Opaque DeviceRGB bytes. None preserves the exact source paint space.
    pub rgb: Option<[u8; 3]>,
    /// Permit a longer line in free page space, retaining neighbour checks.
    pub grow: bool,
    /// Page points: positive X right, positive Y up; None preserves position.
    pub offset: Option<[f32; 2]>,
}

pub(crate) struct Resolved {
    pub font: Arc<Font>,
    resource: Vec<u8>,
    pub points: f32,
    pub rgb: Option<[u8; 3]>,
    pub grow: bool,
    pub offset: [f32; 2],
}
fn fonts(doc: &Document, page: u32) -> Result<&lopdf::Dictionary> {
    let id = audit::edit_page(doc, page)?;
    let resources = pdf::inherited(doc, id, b"Resources")?
        .ok_or_else(|| Error::new("missing_page_resources"))?;
    let resources = pdf::dict(doc, resources)?;
    pdf::dict(doc, pdf::get(doc, resources, b"Font")?)
}
pub(crate) fn choices(
    doc: &Document,
    audit: &Audit,
    key: Key,
    cancel: &AtomicBool,
) -> Result<Vec<FontChoice>> {
    let fonts = fonts(doc, audit.page)?;
    let mut result = Vec::new();
    let mut seen = BTreeSet::new();
    let mut cost = 0;
    seen.insert(audit.target.font.fingerprint());
    for (resource, value) in fonts.iter().take(64) {
        checkpoint(cancel)?;
        if resource.len() > 128 {
            continue;
        }
        let font = match Font::parse(doc, value, cancel) {
            Ok(font) => font,
            Err(error) if error.code == "cancelled" => return Err(error),
            Err(_) => continue,
        };
        cost += font.retained_cost();
        if cost > 16 * 1024 * 1024 {
            break;
        }
        let fingerprint = font.fingerprint();
        if !font.native_qualified() || font.name.len() > 128 || !seen.insert(fingerprint) {
            continue;
        }
        if result.len() >= 32 {
            break;
        }
        result.push(FontChoice {
            token: FontToken {
                key,
                page: audit.page,
                resource: resource.clone(),
                fingerprint,
            },
            name: font.name,
            embedded: font.map.is_some(),
        });
    }
    result.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(result)
}
pub(crate) fn resolve(
    doc: &Document,
    audit: &Audit,
    key: Key,
    style: &Style,
    replacement: &str,
    cancel: &AtomicBool,
) -> Result<Resolved> {
    let offset = crate::position::validate(style.offset)?;
    if style.rgb.is_some() {
        // rg can be remapped by DefaultRGB, so raw RGB bytes would not mean
        // the color chosen in the UI. Do not silently use a managed space.
        let id = audit::edit_page(doc, audit.page)?;
        let resources = pdf::inherited(doc, id, b"Resources")?
            .ok_or_else(|| Error::new("missing_page_resources"))?;
        if let Some(spaces) = pdf::opt(doc, pdf::dict(doc, resources)?, b"ColorSpace")? {
            require(
                !pdf::dict(doc, spaces)?.has(b"DefaultRGB"),
                "format_default_rgb",
            )?;
        }
    }
    let points = style.points.unwrap_or(audit.target.size as f32);
    require(
        points.is_finite() && (1.0..=144.0).contains(&points),
        "format_invalid_size",
    )?;
    let (resource, font) = if let Some(token) = &style.font {
        require(
            token.key == key && token.page == audit.page,
            "format_stale_font",
        )?;
        require(token.resource.len() <= 128, "format_invalid_font")?;
        let font = Font::parse(
            doc,
            pdf::get(doc, fonts(doc, audit.page)?, &token.resource)?,
            cancel,
        )?;
        require(font.native_qualified(), "format_font_unqualified")?;
        require(font.fingerprint() == token.fingerprint, "format_stale_font")?;
        (token.resource.clone(), Arc::new(font))
    } else {
        (
            audit.target.resource.to_vec(),
            Arc::clone(&audit.target.font),
        )
    };
    font.qualify(replacement, replacement, cancel)?;
    require(
        replacement != audit.target.text
            || offset != [0.0; 2]
            || (f64::from(points) - audit.target.size).abs() > 0.0001
            || font.fingerprint() != audit.target.font.fingerprint()
            || style
                .rgb
                .is_some_and(|rgb| audit.target.fill.rgb8() != Some(rgb)),
        "no_change",
    )?;
    Ok(Resolved {
        font,
        resource,
        points,
        rgb: style.rgb,
        grow: style.grow,
        offset,
    })
}

fn tf(resource: &[u8], points: f32) -> Operation {
    Operation::new(
        "Tf",
        vec![Object::Name(resource.to_vec()), Object::Real(points)],
    )
}
fn patch(
    operations: Vec<Operation>,
    index: usize,
    old: &Run,
    style: &Resolved,
    encoded: Vec<u8>,
) -> Result<Vec<u8>> {
    let mut result = Vec::with_capacity(operations.len() + 4);
    for (i, mut op) in operations.into_iter().enumerate() {
        if i == index {
            result.extend(crate::position::start(style.offset, audit::IDENTITY)?);
            result.push(tf(&style.resource, style.points));
            if let Some(rgb) = style.rgb {
                result.push(Paint::from_rgb8(rgb).operation());
            }
            let text = Object::String(encoded.clone(), StringFormat::Hexadecimal);
            match op.operator.as_str() {
                "Tj" | "'" => op.operands = vec![text],
                "TJ" => op.operands = vec![Object::Array(vec![text])],
                "\"" => {
                    *op.operands
                        .last_mut()
                        .ok_or_else(|| Error::new("format_show_operand"))? = text
                }
                _ => return Err(Error::new("format_show_operand")),
            }
        }
        result.push(op);
        if i == index {
            result.push(tf(&old.resource, old.size as f32));
            if style.rgb.is_some() {
                result.push(old.fill.operation());
            }
            crate::position::finish(&mut result, style.offset);
        }
    }
    Content { operations: result }
        .encode()
        .map_err(|e| Error::detail("format_content_encode", e))
}

pub(crate) fn rewrite(
    doc: &mut Document,
    audit: &Audit,
    style: &Resolved,
    replacement: &str,
    cancel: &AtomicBool,
) -> Result<Vec<u8>> {
    let page = audit::edit_page(doc, audit.page)?;
    let raw = pdf::get(
        doc,
        doc.get_dictionary(page)
            .map_err(|_| Error::new("invalid_page_reference"))?,
        b"Contents",
    )?;
    let array = matches!(raw, Object::Array(_));
    let mut parts = if let Object::Array(parts) = raw {
        parts.clone()
    } else {
        vec![raw.clone()]
    };
    let encoded = style.font.encode(replacement, cancel)?;
    let (mut ordinal, mut cost, mut changed) = (0, 0, false);
    for part in &mut parts {
        checkpoint(cancel)?;
        let raw = pdf::resolve(doc, part)?;
        let stream = raw
            .as_stream()
            .map_err(|_| Error::new("missing_or_invalid_stream"))?;
        let bytes = pdf::decoded(stream, 4 * 1024 * 1024 - cost)?;
        cost += bytes.len();
        let operations = pdf::operations(&bytes, cancel)?;
        let end = ordinal + operations.len();
        if (ordinal + 1..=end).contains(&audit.target.operation) {
            let mut stream = stream.clone();
            stream.set_plain_content(patch(
                operations,
                audit.target.operation - ordinal - 1,
                &audit.target,
                style,
                encoded.clone(),
            )?);
            // A shared content stream/array must never change another page.
            *part = Object::Reference(doc.add_object(stream));
            changed = true;
        }
        ordinal = end;
    }
    require(changed, "format_show_operand")?;
    doc.get_dictionary_mut(page)
        .map_err(|_| Error::new("invalid_page_reference"))?
        .set(
            b"Contents",
            if array {
                Object::Array(parts)
            } else {
                parts.remove(0)
            },
        );
    checkpoint(cancel)?;
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes)
        .map_err(|e| Error::detail("format_pdf_encode", e))?;
    require(
        bytes.len() <= crate::pdf_buffer_budget(),
        "candidate_bytes_limit",
    )?;
    Ok(bytes)
}
