//! Existing embedded Type1 text in mixed pages. Only one independently decoded
//! show is rewritten; unrelated graphics, fonts and operators remain opaque.
use crate::{
    Error, Result, audit, checkpoint,
    formatting::Style,
    paint::Paint,
    pdf, require,
    type1::{self, Font as Type1Font},
};
use lopdf::{
    Document, Object, ObjectId,
    content::{Content, Operation},
};
use std::{
    collections::BTreeMap,
    sync::{Arc, atomic::AtomicBool},
};

#[derive(Clone)]
struct State {
    font: Vec<u8>,
    size: f32,
    fill: Option<Paint>,
    mode: f64,
    tc: f64,
    tw: f64,
    tz: f64,
    rise: f64,
    leading: f64,
    clipped: bool,
    ctm: [f64; 6],
}
impl Default for State {
    fn default() -> Self {
        Self {
            font: vec![],
            size: 0.0,
            fill: Some(Paint::default()),
            mode: 0.0,
            tc: 0.0,
            tw: 0.0,
            tz: 100.0,
            rise: 0.0,
            leading: 0.0,
            clipped: false,
            ctm: audit::IDENTITY,
        }
    }
}
enum SourceFont {
    Type1(Type1Font),
    TrueType(crate::font::Font),
}
impl SourceFont {
    fn name(&self) -> &str {
        match self {
            Self::Type1(f) => &f.name,
            Self::TrueType(f) => &f.name,
        }
    }
    fn encode(&self, text: &str, space: f64, cancel: &AtomicBool) -> Result<(Vec<Object>, f64)> {
        match self {
            Self::Type1(f) => f.encode(text, space),
            Self::TrueType(f) => Ok((
                vec![Object::String(
                    f.encode(text, cancel)?,
                    lopdf::StringFormat::Hexadecimal,
                )],
                f.advance(text, cancel)?,
            )),
        }
    }
    fn show(&self, op: &Operation, cancel: &AtomicBool) -> Result<(String, f64, f64, Vec<Object>)> {
        if let Self::Type1(f) = self {
            return f.show(op);
        }
        let Self::TrueType(f) = self else {
            unreachable!()
        };
        let mut text = String::new();
        let mut advance = 0.0;
        let mut prefix = Vec::new();
        let mut seen = false;
        let parts = if op.operator == "TJ" {
            pdf::array(
                op.operands
                    .first()
                    .ok_or_else(|| Error::new("type1_show"))?,
            )?
            .to_vec()
        } else {
            vec![
                op.operands
                    .last()
                    .ok_or_else(|| Error::new("type1_show"))?
                    .clone(),
            ]
        };
        for part in parts {
            checkpoint(cancel)?;
            if let Object::String(b, _) = part {
                let s = f.decode(&b)?;
                advance += f.advance(&s, cancel)?;
                seen |= !s.is_empty();
                text.push_str(&s);
            } else {
                let n = pdf::number(&part)?;
                require(n.abs() <= 100000.0, "type1_show")?;
                advance -= n;
                if !seen {
                    prefix.push(part);
                } else if (-2000.0..=-120.0).contains(&n) {
                    text.push(' ');
                }
            }
        }
        Ok((text, advance, 333.0, prefix))
    }
}
pub(crate) struct Audit {
    page: ObjectId,
    parts: Vec<Object>,
    stream: usize,
    index: usize,
    ops: Vec<Operation>,
    font: Arc<SourceFont>,
    state: State,
    advance: f64,
    space: f64,
    prefix: Vec<Object>,
}
fn compact(s: &str) -> String {
    s.chars().filter(|c| !matches!(c, ' ' | '\u{a0}')).collect()
}
pub(crate) fn available_font(
    doc: &Document,
    page: u32,
    font_name: &str,
    truetype: bool,
) -> Result<bool> {
    let id = audit::edit_page(doc, page)?;
    let Some(r) = pdf::inherited(doc, id, b"Resources")? else {
        return Ok(false);
    };
    let Ok(fonts) = pdf::dict(doc, r)
        .and_then(|r| pdf::get(doc, r, b"Font"))
        .and_then(|f| pdf::dict(doc, f))
    else {
        return Ok(false);
    };
    Ok(fonts.iter().take(64).any(|(resource, v)| {
        let Ok(f) = pdf::dict(doc, v) else {
            return false;
        };
        if (truetype || resource.starts_with(b"PFInstalled"))
            && pdf::is_name(f.get(b"Subtype").ok(), b"Type0")
        {
            return true;
        }
        if !pdf::is_name(f.get(b"Subtype").ok(), b"Type1") {
            return false;
        }
        let Ok(name) = pdf::get(doc, f, b"BaseFont")
            .and_then(|v| v.as_name().map_err(|_| Error::new("invalid_font_name")))
        else {
            return false;
        };
        if !font_name.is_empty()
            && type1::base_name(std::str::from_utf8(name).unwrap_or("")) != font_name
        {
            return false;
        }
        pdf::get(doc, f, b"FontDescriptor")
            .and_then(|v| pdf::dict(doc, v))
            .is_ok_and(|d| d.has(b"FontFile"))
    }))
}
pub(crate) fn inspect(
    doc: &Document,
    page: u32,
    target: &crate::native::Object,
    objects: &[crate::native::Object],
    cancel: &AtomicBool,
    truetype: bool,
) -> Result<Audit> {
    let font_name = target.font.as_str();
    let expected = compact(&target.text);
    let same_text = objects
        .iter()
        .filter(|o| {
            o.kind == "Text"
                && o.font == target.font
                && (o.size - target.size).abs() <= 0.0001
                && compact(&o.text) == expected
        })
        .count();
    let ordinal = objects
        .iter()
        .take(target.index)
        .filter(|o| o.kind == "Text")
        .count();
    let mut shows = 0;
    let mut matches = 0;
    let mut line = audit::IDENTITY;
    let mut positioned = false;
    let page = audit::edit_page(doc, page)?;
    let resources = pdf::inherited(doc, page, b"Resources")?
        .ok_or_else(|| Error::new("missing_page_resources"))?;
    let fonts = pdf::dict(doc, pdf::get(doc, pdf::dict(doc, resources)?, b"Font")?)?;
    let contents = pdf::get(
        doc,
        doc.get_dictionary(page)
            .map_err(|_| Error::new("invalid_page_reference"))?,
        b"Contents",
    )?;
    let parts = match contents {
        Object::Array(a) => a.clone(),
        v => vec![v.clone()],
    };
    require(
        !parts.is_empty() && parts.len() <= 32,
        "invalid_content_stream_count",
    )?;
    let mut state = State::default();
    let mut stack = Vec::new();
    let mut inside = false;
    let mut found = None;
    let mut cache: BTreeMap<Vec<u8>, Option<Arc<SourceFont>>> = BTreeMap::new();
    let mut bytes = 0;
    for (stream, part) in parts.iter().enumerate() {
        let data = pdf::stream_bytes(doc, part, 4 * 1024 * 1024 - bytes)?;
        bytes += data.len();
        let ops = pdf::operations(&data, cancel)?;
        for (index, op) in ops.iter().enumerate() {
            checkpoint(cancel)?;
            let a = &op.operands;
            let number = || {
                a.first()
                    .ok_or_else(|| Error::new("invalid_numeric_operand"))
                    .and_then(pdf::number)
            };
            // Text shows advance the text cursor, but leave the line matrix
            // intact. Only use independently known origins to resolve repeats.
            if same_text > 1 {
                match op.operator.as_str() {
                    "BT" => {
                        line = audit::IDENTITY;
                        positioned = true;
                    }
                    "Tm" => {
                        require(a.len() == 6, "invalid_text_matrix")?;
                        for (n, v) in line.iter_mut().zip(a) {
                            *n = pdf::number(v)?;
                        }
                        positioned = true;
                    }
                    "TL" => state.leading = number()?,
                    "Td" | "TD" | "T*" | "'" | "\"" => {
                        let (x, y) = if matches!(op.operator.as_str(), "Td" | "TD") {
                            require(a.len() == 2, "invalid_numeric_operand")?;
                            let y = pdf::number(&a[1])?;
                            if op.operator == "TD" {
                                state.leading = -y;
                            }
                            (pdf::number(&a[0])?, y)
                        } else {
                            (0., -state.leading)
                        };
                        line[4] += line[0] * x + line[2] * y;
                        line[5] += line[1] * x + line[3] * y;
                        positioned = true;
                    }
                    _ => {}
                }
            }
            match op.operator.as_str() {
                "q" => {
                    require(stack.len() < 64, "invalid_graphics_stack")?;
                    stack.push(state.clone());
                }
                "Q" => {
                    state = stack
                        .pop()
                        .ok_or_else(|| Error::new("invalid_graphics_stack"))?
                }
                "cm" => {
                    require(a.len() == 6, "invalid_numeric_operand")?;
                    let mut next = [0.0; 6];
                    for (n, v) in next.iter_mut().zip(a) {
                        *n = pdf::number(v)?;
                    }
                    state.ctm = crate::position::concatenate(state.ctm, next);
                }
                "BT" => {
                    require(!inside, "unbalanced_text_object")?;
                    inside = true;
                }
                "ET" => {
                    require(inside, "unbalanced_text_object")?;
                    inside = false;
                }
                "Tf" => {
                    require(a.len() == 2, "invalid_font_operand")?;
                    state.font = a[0]
                        .as_name()
                        .map_err(|_| Error::new("invalid_font_operand"))?
                        .to_vec();
                    require(state.font.len() <= 128, "type1_encoding_limit")?;
                    state.size = pdf::number(&a[1])? as f32;
                }
                "Tc" => state.tc = number()?,
                "Tw" => state.tw = number()?,
                "Tz" => state.tz = number()?,
                "Tr" => state.mode = number()?,
                "Ts" => state.rise = number()?,
                "g" | "rg" | "k" => state.fill = Some(Paint::read(&op.operator, a)?),
                "cs" | "sc" | "scn" => state.fill = None,
                "W" | "W*" => state.clipped = true,
                "Tj" | "TJ" | "'" | "\"" => {
                    require(inside, "unbalanced_text_object")?;
                    let at_origin = std::mem::take(&mut positioned);
                    let current = shows;
                    shows += 1;
                    if op.operator == "\"" {
                        require(a.len() == 3, "invalid_quote_operand")?;
                        state.tw = pdf::number(&a[0])?;
                        state.tc = pdf::number(&a[1])?;
                    }
                    if !cache.contains_key(&state.font) {
                        require(cache.len() < 64, "type1_encoding_limit")?;
                        let parsed = pdf::get(doc, fonts, &state.font)
                            .and_then(|v| pdf::dict(doc, v))
                            .and_then(|f| {
                                let name = pdf::get(doc, f, b"BaseFont")?
                                    .as_name()
                                    .map_err(|_| Error::new("invalid_font_name"))?;
                                require(
                                    type1::base_name(std::str::from_utf8(name).unwrap_or(""))
                                        == font_name,
                                    "type1_profile_unavailable",
                                )?;
                                if (truetype || state.font.starts_with(b"PFInstalled"))
                                    && pdf::is_name(f.get(b"Subtype").ok(), b"Type0")
                                {
                                    crate::font::Font::parse(
                                        doc,
                                        &Object::Dictionary(f.clone()),
                                        cancel,
                                    )
                                    .map(SourceFont::TrueType)
                                } else {
                                    Type1Font::parse(doc, f, cancel).map(SourceFont::Type1)
                                }
                            });
                        if let Err(e) = &parsed
                            && e.code == "cancelled"
                        {
                            return Err(e.clone());
                        }
                        cache.insert(state.font.clone(), parsed.ok().map(Arc::new));
                    }
                    let Some(font) = cache.get(&state.font).and_then(|f| f.as_ref()) else {
                        continue;
                    };
                    let Ok((text, advance, space, prefix)) = font.show(op, cancel) else {
                        continue;
                    };
                    if compact(&text) != expected
                        || (state.size - target.size).abs() > 0.0001
                        || type1::base_name(font.name()) != font_name
                    {
                        continue;
                    }
                    matches += 1;
                    if same_text > 1 {
                        if current != ordinal {
                            continue;
                        }
                        let matrix = crate::position::concatenate(state.ctm, line);
                        require(
                            at_origin
                                && prefix.is_empty()
                                && matrix
                                    .iter()
                                    .zip(target.matrix)
                                    .all(|(a, b)| (*a - f64::from(b)).abs() <= 0.001),
                            "type1_target_not_unique",
                        )?;
                    }
                    require(found.is_none(), "type1_target_not_unique")?;
                    require(
                        state.mode == 0.0
                            && state.tc == 0.0
                            && state.tw == 0.0
                            && state.tz == 100.0
                            && state.rise == 0.0
                            && !state.clipped,
                        "type1_target_state",
                    )?;
                    found = Some(Audit {
                        page,
                        parts: parts.clone(),
                        stream,
                        index,
                        ops: ops.clone(),
                        font: Arc::clone(font),
                        state: state.clone(),
                        advance,
                        space,
                        prefix,
                    });
                }
                _ => {}
            }
        }
    }
    require(!inside && stack.is_empty(), "unbalanced_content_state")?;
    if same_text > 1 && matches != 0 {
        require(
            matches == same_text
                && found.is_some()
                && shows == objects.iter().filter(|o| o.kind == "Text").count(),
            "type1_target_not_unique",
        )?;
    }
    found.ok_or_else(|| Error::new("type1_profile_unavailable"))
}
fn same(a: &Object, b: &Object) -> bool {
    match (a, b) {
        (Object::Integer(_) | Object::Real(_), Object::Integer(_) | Object::Real(_)) => {
            pdf::number(a)
                .ok()
                .zip(pdf::number(b).ok())
                .is_some_and(|(a, b)| (a - b).abs() <= 0.000001)
        }
        (Object::String(a, _), Object::String(b, _)) => a == b,
        (Object::Array(a), Object::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
        }
        _ => a == b,
    }
}
fn tf(resource: &[u8], points: f32) -> Operation {
    Operation::new(
        "Tf",
        vec![Object::Name(resource.to_vec()), Object::Real(points)],
    )
}
pub(crate) fn rewrite(
    doc: &mut Document,
    a: &Audit,
    replacement: &str,
    expected: &str,
    style: &Style,
    cancel: &AtomicBool,
    imported: Option<&crate::system_fonts::Import>,
) -> Result<Vec<u8>> {
    let offset = crate::position::validate(style.offset)?;
    require(
        style.font.is_none() || imported.is_some(),
        "type1_font_change_unavailable",
    )?;
    let points = style.points.unwrap_or(a.state.size);
    require(
        points.is_finite() && (1.0..=144.0).contains(&points),
        "format_invalid_size",
    )?;
    require(
        imported.is_some()
            || offset != [0.0; 2]
            || replacement != expected
            || (points - a.state.size).abs() > 0.0001
            || style
                .rgb
                .is_some_and(|rgb| a.state.fill.and_then(Paint::rgb8) != Some(rgb)),
        "no_change",
    )?;
    if style.rgb.is_some() {
        require(a.state.fill.is_some(), "type1_color_space")?;
        let r = pdf::inherited(doc, a.page, b"Resources")?
            .ok_or_else(|| Error::new("missing_page_resources"))?;
        if let Some(spaces) = pdf::opt(doc, pdf::dict(doc, r)?, b"ColorSpace")? {
            require(
                !pdf::dict(doc, spaces)?.has(b"DefaultRGB"),
                "format_default_rgb",
            )?;
        }
    }
    let old = &a.ops[a.index];
    let mut injected = crate::position::start(offset, a.state.ctm)?;
    if imported.is_some() || (points - a.state.size).abs() > 0.0001 {
        injected.push(tf(
            imported.map_or(a.state.font.as_slice(), |i| i.resource.as_slice()),
            points,
        ));
    }
    if let Some(rgb) = style.rgb {
        injected.push(Paint::from_rgb8(rgb).operation());
    }
    let (mut text, advance) = if let Some(i) = imported {
        let mut parts = a.prefix.clone();
        parts.push(Object::String(
            i.font.encode(replacement, cancel)?,
            lopdf::StringFormat::Hexadecimal,
        ));
        let prefix = a
            .prefix
            .iter()
            .map(pdf::number)
            .collect::<Result<Vec<_>>>()?
            .iter()
            .sum::<f64>();
        (parts, i.font.advance(replacement, cancel)? - prefix)
    } else if replacement == expected {
        let parts = if old.operator == "TJ" {
            pdf::array(&old.operands[0])?.to_vec()
        } else {
            vec![old.operands.last().unwrap().clone()]
        };
        (parts, a.advance)
    } else {
        let (encoded, advance) = a.font.encode(replacement, a.space, cancel)?;
        let mut parts = a.prefix.clone();
        parts.extend(encoded);
        let prefix = a
            .prefix
            .iter()
            .map(pdf::number)
            .collect::<Result<Vec<_>>>()?
            .iter()
            .sum::<f64>();
        (parts, advance - prefix)
    };
    // Preserve the text cursor for following objects in the SAME BT. A shorter
    // replacement must not pull the next word/line backwards.
    let correction = advance - a.advance * f64::from(a.state.size) / f64::from(points);
    if correction.abs() > 0.000001 {
        text.push(Object::Real(correction as f32));
    }
    if matches!(old.operator.as_str(), "'" | "\"") {
        injected.push(Operation::new("T*", vec![]));
    }
    injected.push(Operation::new("TJ", vec![Object::Array(text)]));
    if imported.is_some() || (points - a.state.size).abs() > 0.0001 {
        injected.push(tf(&a.state.font, a.state.size));
    }
    if style.rgb.is_some() {
        injected.push(a.state.fill.unwrap().operation());
    }
    crate::position::finish(&mut injected, offset);
    let mut wanted = a.ops.clone();
    wanted.splice(a.index..a.index + 1, injected);
    let mut stream = pdf::resolve(doc, &a.parts[a.stream])?
        .as_stream()
        .map_err(|_| Error::new("missing_or_invalid_stream"))?
        .clone();
    stream.set_plain_content(
        Content {
            operations: wanted.clone(),
        }
        .encode()
        .map_err(|e| Error::detail("format_content_encode", e))?,
    );
    let mut parts = a.parts.clone();
    parts[a.stream] = Object::Reference(doc.add_object(stream));
    doc.get_dictionary_mut(a.page)
        .map_err(|_| Error::new("invalid_page_reference"))?
        .set("Contents", Object::Array(parts));
    checkpoint(cancel)?;
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes)
        .map_err(|e| Error::detail("format_pdf_encode", e))?;
    require(
        bytes.len() <= crate::pdf_buffer_budget(),
        "candidate_bytes_limit",
    )?;
    // Verify the exact operator rewrite independently of native text extraction.
    let reopened = pdf::load(&bytes)?;
    let page = reopened
        .get_dictionary(a.page)
        .map_err(|_| Error::new("invalid_page_reference"))?;
    let parts = pdf::array(pdf::get(&reopened, page, b"Contents")?)?;
    let data = pdf::stream_bytes(&reopened, &parts[a.stream], 4 * 1024 * 1024)?;
    let actual = pdf::operations(&data, cancel)?;
    require(
        actual.len() == wanted.len()
            && actual.iter().zip(&wanted).all(|(a, b)| {
                a.operator == b.operator
                    && a.operands.len() == b.operands.len()
                    && a.operands.iter().zip(&b.operands).all(|(a, b)| same(a, b))
            }),
        "type1_operator_mismatch",
    )?;
    for (index, part) in parts.iter().enumerate() {
        if index != a.stream {
            require(
                pdf::stream_bytes(&reopened, part, 4 * 1024 * 1024)?
                    == pdf::stream_bytes(doc, &a.parts[index], 4 * 1024 * 1024)?,
                "type1_other_stream_changed",
            )?;
        }
    }
    Ok(bytes)
}
