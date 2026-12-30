//! Build replacements against the *resource*, never the reported family name.
//! Two subsets with the same name can assign different bytes to the same letter.
use super::*;
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct Patch {
    pub text: String,
    pub limit: f32,
    pub scale: f32,
    pub tz: f32,
    pub spacing: [f32; 2],
    pub op: Option<Operation>,
    pub color: Option<[u8; 3]>,
    pub restore: Option<Paint>,
    pub size: Option<f32>,
    pub font: Vec<u8>,
}
pub(super) type Patches = BTreeMap<usize, Patch>;

pub(super) fn plan(
    block: &Block,
    edit: &Edit,
    objects: &[Object],
    frame: Frame,
) -> Result<Option<Patches>> {
    if edit.cover.is_some() || edit.style.font.is_some() {
        return Ok(None);
    }
    let layout = Layout::from_block(block, objects, frame);
    require(!layout.runs.is_empty(), "paragraph_mapping")?;
    if edit.width.is_some() || edit.text.contains('\n') {
        return Ok(None);
    }
    require(
        edit.style.points.is_none_or(|v| (1.0..=144.).contains(&v)),
        "format_invalid_size",
    )?;
    let resize = edit
        .style
        .points
        .filter(|p| (p - block.object.size).abs() > 0.001);
    let ranges = layout
        .ranges(&edit.expected, &edit.text)
        .ok_or_else(|| Error::new("paragraph_reflow"))?;
    if layout.edits_join(block, edit, &ranges)
        || layout.runs.iter().zip(&ranges).any(|(r, range)| {
            block.inline.pieces.contains_key(&r.index)
                && edit.expected[r.range.clone()] != edit.text[range.clone()]
        })
    {
        return Ok(None);
    }
    let mut patches = Patches::new();
    for (i, (run, range)) in layout.runs.iter().zip(ranges).enumerate() {
        let part = &edit.text[range];
        if part == &edit.expected[run.range.clone()] && edit.style.rgb.is_none() && resize.is_none()
        {
            continue;
        }
        let o = &objects[run.index];
        if opaque_symbol(&o.text) {
            return Ok(None);
        }
        let size = resize.map(|points| o.size * points / run.size);
        if let Some(points) = resize
            && points > run.size
        {
            let below = run.origin[1] - points * 0.22;
            let above = run.origin[1] + points * 0.82;
            // Do not bump a neighbouring line when enlarging the type.
            for other in objects
                .iter()
                .filter(|v| v.kind == "Text" && v.index != o.index)
            {
                let [l, b, r, t] = frame.rect_to_display(other.bounds);
                if l < run.bounds[2]
                    && r > run.bounds[0]
                    && ((b >= run.bounds[3] && b < above) || (t <= run.bounds[1] && t > below))
                {
                    return Err(Error::new("paragraph_fit"));
                }
            }
        }
        let raw = normalize_hyphens(&o.text).replace(char::is_control, " ");
        let mut text = String::new();
        if block.joins.contains(&run.index) {
            // A colour-only edit still needs the original line-final mark.
            text.push_str(&raw);
        } else if !part.trim().is_empty() {
            text.push_str(&raw[..raw.len() - raw.trim_start().len()]);
            text.push_str(part);
            text.push_str(&raw[raw.trim_end().len()..]);
        }
        let edge = run.bounds[2];
        // Take free space at the end of a short line, but do not enter a
        // neighbouring column or consume the gap before another styled run.
        let mut limit = block.object.bounds[2].max(edge + 0.25 * run.size);
        if layout
            .runs
            .get(i + 1)
            .is_some_and(|r| (r.origin[1] - run.origin[1]).abs() < run.size * 0.4)
        {
            let gap = layout.runs[i + 1].bounds[0] - edge;
            limit = edge + (gap * 0.35).clamp(0., run.size * 0.12);
        } else {
            for other in objects.iter().filter(|o| o.index != run.index) {
                let [l, b, _, t] = frame.rect_to_display(other.bounds);
                if l >= edge - 0.1 && b < run.bounds[3] && t > run.bounds[1] {
                    limit = limit.min(l - 0.1 * run.size);
                }
            }
        }
        patches.insert(
            run.index,
            Patch {
                text,
                limit: limit.max(edge),
                scale: 1.,
                color: edit.style.rgb,
                size,
                ..Default::default()
            },
        );
    }
    require(
        !patches.is_empty() || edit.text == edit.expected,
        "paragraph_reflow",
    )?;
    Ok(Some(patches))
}

#[derive(Default)]
pub(super) struct Alphabet {
    // Use observed codes first. Never infer that a missing letter exists
    // merely because an embedded subset declares WinAnsi.
    codes: BTreeMap<char, Option<Vec<u8>>>,
    observed: BTreeSet<Vec<u8>>,
}
pub(super) fn raw(op: &Operation) -> Vec<u8> {
    if op.operator == "TJ" {
        op.operands[0]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s.as_str().ok())
            .flatten()
            .copied()
            .collect()
    } else {
        op.operands.last().unwrap().as_str().unwrap().to_vec()
    }
}
pub(super) fn clean(text: &str) -> String {
    normalize_hyphens(text).replace(char::is_control, " ")
}

// PDFium can synthesize spaces and line endings between show operators.
// Identify the characters that have actual codes before slicing any bytes.
fn physical(text: &str, count: usize) -> Option<Vec<bool>> {
    let n = text.chars().count();
    if n == count {
        return Some(vec![true; n]);
    }
    for visible in [text.trim_end(), text.trim_start(), text.trim()] {
        if visible.chars().count() == count {
            let start = if text.starts_with(visible) {
                0
            } else {
                n - count
            };
            return Some(
                (0..n)
                    .map(|i| (start..start + count).contains(&i))
                    .collect(),
            );
        }
    }
    let mask = text.chars().map(|c| !c.is_whitespace()).collect::<Vec<_>>();
    (mask.iter().filter(|v| **v).count() == count).then_some(mask)
}

impl Alphabet {
    pub(super) fn learn(&mut self, o: &Object, op: &Operation, unit: usize) {
        let data = raw(op);
        if opaque_symbol(&o.text) {
            return;
        }
        let text = clean(&o.text);
        let Some(mask) = physical(&text, data.len() / unit) else {
            return;
        };
        if !data.len().is_multiple_of(unit) {
            return;
        }
        for (c, bytes) in text
            .chars()
            .zip(mask)
            .filter_map(|(c, real)| real.then_some(c))
            .zip(data.chunks_exact(unit))
        {
            self.observed.insert(bytes.to_vec());
            self.codes
                .entry(c)
                .and_modify(|v| {
                    if v.as_deref() != Some(bytes) {
                        *v = None
                    }
                })
                .or_insert_with(|| Some(bytes.to_vec()));
        }
    }
    pub(super) fn glyph(
        &self,
        local: &Alphabet,
        enc: Option<&lopdf::Encoding<'_>>,
        c: char,
        unit: usize,
        embedded: bool,
    ) -> Option<Vec<u8>> {
        if let Some(Some(bytes)) = local.codes.get(&c).or_else(|| self.codes.get(&c)) {
            return Some(bytes.clone());
        }
        let enc = enc?;
        let s = c.to_string();
        let bytes = enc.string_to_bytes(&s);
        (bytes.len() == unit
            && enc.bytes_to_string(&bytes).is_ok_and(|v| v == s)
            && (!embedded
                || self.observed.contains(&bytes)
                || matches!(enc, lopdf::Encoding::UnicodeMapEncoding(_))))
        .then_some(bytes)
    }
    fn encode(
        &self,
        local: &Alphabet,
        font: &lopdf::Dictionary,
        doc: &Document,
        text: &str,
        unit: usize,
        embedded: bool,
    ) -> Result<Vec<u8>> {
        let mut encoding = None;
        let mut result = Vec::new();
        for c in text.chars() {
            if let Some(Some(bytes)) = local.codes.get(&c).or_else(|| self.codes.get(&c)) {
                result.extend_from_slice(bytes);
                continue;
            }
            if encoding.is_none() {
                encoding = Some(
                    font.get_font_encoding_with_limit(doc, 1024 * 1024)
                        .map_err(|_| Error::new("paragraph_glyph"))?,
                );
            }
            let bytes = self
                .glyph(local, encoding.as_ref(), c, unit, embedded)
                .ok_or_else(|| Error::new("paragraph_glyph"))?;
            result.extend(bytes);
        }
        Ok(result)
    }
}

// Replace just the changed byte range. Preserve the kerning and spacing
// numbers in a TJ array, including leading and trailing cursor adjustments.
fn splice(op: &mut Operation, start: usize, end: usize, insert: &[u8]) -> Result<()> {
    let list = if op.operator == "TJ" {
        op.operands[0]
            .as_array_mut()
            .map_err(|_| Error::new("paragraph_mapping"))?
            .as_mut_slice()
    } else {
        std::slice::from_mut(op.operands.last_mut().unwrap())
    };
    let mut at = 0;
    let mut written = 0;
    for item in list {
        if let Value::String(bytes, format) = item {
            let next = at + bytes.len();
            if next >= start && at <= end {
                let l = start.saturating_sub(at);
                let r = end.min(next) - at;
                let n = if next >= end {
                    insert.len()
                } else {
                    (written + r - l).min(insert.len())
                };
                bytes.splice(l..r, insert[written..n].iter().copied());
                *format = lopdf::StringFormat::Hexadecimal;
                written = n;
            }
            at = next;
        } else if at > start && at < end && end - start != insert.len() {
            // Pair kerning from the removed letters has no counterpart.
            *item = Value::Integer(0);
        }
    }
    require(written == insert.len() && end <= at, "paragraph_mapping")
}

pub(super) fn unit(doc: &Document, font: &lopdf::Dictionary) -> Result<usize> {
    if pdf::is_name(pdf::opt(doc, font, b"Subtype")?, b"Type0") {
        require(
            pdf::is_name(pdf::opt(doc, font, b"Encoding")?, b"Identity-H"),
            "paragraph_glyph",
        )?;
        Ok(2)
    } else {
        Ok(1)
    }
}

// Isolate a local replacement when an unrelated glyph elsewhere in the
// same string has no Unicode mapping (e.g. TeX ligatures). Only accept a
// unique sequence of whole codes with matching context. Reopening must
// still reproduce the entire logical string and all neighbouring runs.
#[allow(clippy::too_many_arguments)]
fn locate(
    font: &lopdf::Dictionary,
    doc: &Document,
    alphabet: &Alphabet,
    source: &[u8],
    width: usize,
    old: &str,
    prefix: usize,
    suffix: usize,
    local: &mut Alphabet,
) -> Option<(usize, usize)> {
    let old = old.chars().collect::<Vec<_>>();
    let end = old.len() - suffix;
    let enc = font.get_font_encoding_with_limit(doc, 1024 * 1024).ok()?;
    let code = |c: char| -> Option<Vec<u8>> {
        if let Some(Some(bytes)) = alphabet.codes.get(&c) {
            return Some(bytes.clone());
        }
        let bytes = enc.string_to_bytes(&c.to_string());
        (bytes.len() == width && enc.bytes_to_string(&bytes).ok()? == c.to_string())
            .then_some(bytes)
    };
    let mut mid = Vec::new();
    for &c in &old[prefix..end] {
        mid.extend(code(c)?)
    }
    let mut left = Vec::new();
    let mut right = Vec::new();
    for &c in old[..prefix].iter().rev().take(12) {
        if c.is_whitespace() {
            break;
        }
        if let Some(bytes) = code(c) {
            left.push(bytes)
        } else {
            break;
        }
    }
    for &c in old[end..].iter().take(12) {
        if c.is_whitespace() {
            break;
        }
        if let Some(bytes) = code(c) {
            right.push(bytes)
        } else {
            break;
        }
    }
    let mut best = None;
    let mut score = 0;
    for start in (0..=source.len().checked_sub(mid.len())?).step_by(width) {
        if source[start..start + mid.len()] != mid {
            continue;
        }
        let a = left
            .iter()
            .zip(source[..start].rchunks_exact(width))
            .take_while(|(a, b)| a.as_slice() == *b)
            .count();
        let b = right
            .iter()
            .zip(source[start + mid.len()..].chunks_exact(width))
            .take_while(|(a, b)| a.as_slice() == *b)
            .count();
        let len = a + b + mid.len() / width;
        if len > score {
            best = Some(start);
            score = len
        } else if len == score {
            best = None
        }
    }
    let start = best?;
    if score < 2 {
        return None;
    }
    for (&c, bytes) in old[prefix..end].iter().zip(mid.chunks_exact(width)) {
        local.codes.insert(c, Some(bytes.to_vec()));
    }
    Some((start, start + mid.len()))
}

pub(super) fn scan(
    doc: &Document,
    id: ObjectId,
    parts: &[Value],
    objects: &[Object],
    patches: &mut Patches,
    cancel: &AtomicBool,
) -> Result<BTreeMap<Vec<u8>, Alphabet>> {
    let resources =
        pdf::inherited(doc, id, b"Resources")?.ok_or_else(|| Error::new("paragraph_glyph"))?;
    let fonts = pdf::dict(doc, pdf::get(doc, pdf::dict(doc, resources)?, b"Font")?)?;
    let mut state = (Vec::<u8>::new(), 100f32, Some(Paint::default()), [0f32; 2]);
    let mut stack = vec![];
    let mut alphabets = BTreeMap::<Vec<u8>, Alphabet>::new();
    let mut native = objects.iter().filter(|o| o.kind == "Text");
    let mut left = 16 * 1024 * 1024;
    for part in parts {
        let data = pdf::stream_bytes(doc, part, left)?;
        left = left
            .checked_sub(data.len())
            .ok_or_else(|| Error::new("decoded_stream_or_filter_limit"))?;
        for op in pdf::operations(&data, cancel)? {
            match op.operator.as_str() {
                "q" => {
                    require(stack.len() < 256, "paragraph_mapping")?;
                    stack.push(state.clone())
                }
                "Q" => state = stack.pop().ok_or_else(|| Error::new("paragraph_mapping"))?,
                "rg" | "g" | "k" => state.2 = Paint::read(&op.operator, &op.operands).ok(),
                "sc" | "cs" | "scn" => state.2 = None,
                "Tf" => {
                    state.0 = op
                        .operands
                        .first()
                        .and_then(|v| v.as_name().ok())
                        .unwrap_or_default()
                        .to_vec()
                }
                "Tc" | "Tw" | "\"" => {
                    let spacing = |i| -> Result<f32> {
                        let value = op
                            .operands
                            .get(i)
                            .ok_or_else(|| Error::new("paragraph_mapping"))?;
                        Ok(pdf::number(value)? as f32)
                    };
                    match op.operator.as_str() {
                        "Tc" => state.3[0] = spacing(0)?,
                        "Tw" => state.3[1] = spacing(0)?,
                        _ => state.3 = [spacing(1)?, spacing(0)?],
                    }
                }
                "Tz" => {
                    state.1 = pdf::number(
                        op.operands
                            .first()
                            .ok_or_else(|| Error::new("paragraph_mapping"))?,
                    )? as f32
                }
                "gs" => {
                    // An ExtGState may select a font by indirect reference.
                    if let Some(name) = op.operands.first().and_then(|s| s.as_name().ok())
                        && let Ok(gs) = pdf::get(doc, pdf::dict(doc, resources)?, b"ExtGState")
                        && let Ok(entry) = pdf::get(doc, pdf::dict(doc, gs)?, name)
                        && pdf::dict(doc, entry)?.has(b"Font")
                    {
                        state.0.clear();
                    }
                }
                _ => {}
            }
            if !shows(&op) {
                continue;
            }
            let o = native
                .next()
                .ok_or_else(|| Error::new("paragraph_mapping"))?;
            let font = pdf::get(doc, fonts, &state.0).and_then(|f| pdf::dict(doc, f));
            if let Ok(font) = font
                && let Ok(width) = unit(doc, font)
            {
                alphabets
                    .entry(state.0.clone())
                    .or_default()
                    .learn(o, &op, width);
            }
            if let Some(p) = patches.get_mut(&o.index)
                && !p.text.is_empty()
            {
                if p.color.is_some() {
                    require(state.2.is_some(), "paragraph_reflow")?;
                    p.restore = state.2;
                }
                if p.size.is_some() {
                    require(!state.0.is_empty(), "paragraph_glyph")?;
                }
                p.font = state.0.clone();
                p.tz = state.1;
                p.spacing = state.3;
                p.op = Some(op);
            }
        }
    }
    require(
        native.next().is_none() && stack.is_empty(),
        "paragraph_mapping",
    )?;
    Ok(alphabets)
}

pub(super) fn encode(
    doc: &Document,
    id: ObjectId,
    parts: &[Value],
    objects: &[Object],
    patches: &mut Patches,
    cancel: &AtomicBool,
) -> Result<()> {
    if patches.is_empty() || patches.values().all(|p| p.text.is_empty()) {
        return Ok(());
    }
    let alphabets = scan(doc, id, parts, objects, patches, cancel)?;
    let resources =
        pdf::inherited(doc, id, b"Resources")?.ok_or_else(|| Error::new("paragraph_glyph"))?;
    let fonts = pdf::dict(doc, pdf::get(doc, pdf::dict(doc, resources)?, b"Font")?)?;
    for (&index, p) in patches.iter_mut() {
        checkpoint(cancel)?;
        let o = &objects[index];
        if p.text.is_empty() || p.text == clean(&o.text) {
            continue;
        }
        let mut op = p.op.take().ok_or_else(|| Error::new("paragraph_mapping"))?;
        let name = p.font.clone();
        let font = pdf::dict(
            doc,
            pdf::get(doc, fonts, &name).map_err(|_| Error::new("paragraph_glyph"))?,
        )?;
        let width = unit(doc, font)?;
        // A simple font may provide both /Encoding (glyph names) and an
        // explicit /ToUnicode. Use the latter for reverse lookups. Keep
        // the font dictionary in the actual PDF entirely untouched.
        let table;
        let font = if width == 1 && font.has(b"ToUnicode") && font.has(b"Encoding") {
            table =
                dictionary! {"Type"=>"Font","ToUnicode"=>font.get(b"ToUnicode").unwrap().clone()};
            &table
        } else {
            font
        };
        let old = clean(&o.text);
        let source = raw(&op);
        let n = old.chars().count();
        require(source.len().is_multiple_of(width), "paragraph_glyph")?;

        let prefix = old
            .chars()
            .zip(p.text.chars())
            .take_while(|(a, b)| a == b)
            .count();
        let suffix = old
            .chars()
            .rev()
            .take(n - prefix)
            .zip(p.text.chars().rev().take(p.text.chars().count() - prefix))
            .take_while(|(a, b)| a == b)
            .count();
        let middle = p
            .text
            .chars()
            .skip(prefix)
            .take(p.text.chars().count() - prefix - suffix)
            .collect::<String>();
        let mut local = Alphabet::default();
        local.learn(o, &op, width);
        let alphabet = &alphabets[&name];
        let (start, end) = if let Some(mask) = physical(&old, source.len() / width) {
            let offset = |n| mask[..n].iter().filter(|v| **v).count() * width;
            (offset(prefix), offset(n - suffix))
        } else if let Some(range) = locate(
            font, doc, alphabet, &source, width, &old, prefix, suffix, &mut local,
        ) {
            range
        } else {
            // Align physical codes and PDFium's logical text even when the
            // page mixes encoded spaces, TJ gaps and extracted ligatures.
            let enc = font
                .get_font_encoding_with_limit(doc, 1024 * 1024)
                .map_err(|_| Error::detail("paragraph_glyph", "map"))?;
            let mut observed = BTreeMap::new();
            for (&c, code) in &alphabet.codes {
                if let Some(code) = code {
                    observed.insert(code.as_slice(), c);
                }
            }
            let mut chars = Vec::new();
            for (j, bytes) in source.chunks_exact(width).enumerate() {
                let s = if let Some(c) = observed.get(bytes) {
                    c.to_string()
                } else {
                    enc.bytes_to_string(bytes).unwrap_or_default()
                };
                if s.is_empty() || s.contains(char::REPLACEMENT_CHARACTER) {
                    return Err(Error::detail("paragraph_glyph", "decode"));
                }
                for c in clean(&s).chars().filter(|c| !c.is_whitespace()) {
                    chars.push((j * width, c));
                }
                if s.chars().count() == 1 {
                    local
                        .codes
                        .insert(s.chars().next().unwrap(), Some(bytes.to_vec()));
                }
            }
            let text = old
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect::<String>();
            if !chars.iter().map(|(_, c)| *c).eq(text.chars()) {
                return Err(Error::detail(
                    "paragraph_glyph",
                    if source.len() / width > n {
                        "long"
                    } else {
                        "short"
                    },
                ));
            }
            let a = old
                .chars()
                .take(prefix)
                .filter(|c| !c.is_whitespace())
                .count();
            let b = chars.len()
                - old
                    .chars()
                    .rev()
                    .take(suffix)
                    .filter(|c| !c.is_whitespace())
                    .count();
            let start = chars.get(a).map_or(source.len(), |p| p.0);
            let end = if b > a { chars[b - 1].0 + width } else { start };
            require(
                (a == 0 || chars[a - 1].0 < start) && (b == chars.len() || chars[b].0 >= end),
                "paragraph_glyph",
            )?;
            (start, end)
        };
        let insert = alphabet
            .encode(&local, font, doc, &middle, width, o.embedded)
            .map_err(|_| Error::detail("paragraph_glyph", "alphabet"))?;
        splice(&mut op, start, end, &insert)?;
        p.op = Some(op);
    }
    Ok(())
}
