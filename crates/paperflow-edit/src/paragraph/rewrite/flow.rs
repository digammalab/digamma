//! Compose a paragraph from source-font fragments. The original page resources
//! stay attached to the page. Extra TrueType faces are used per missing glyph.
use super::*;
use pdfium_render::prelude::{PdfPageObjectsCommon, PdfPoints};
use std::collections::BTreeMap;

// A single PDF code can stand for several Unicode scalars, especially
// in scientific papers. Keep the atomic code across line breaks. Only
// use these clusters in the resource and run that actually supplied them.
fn clusters(
    op: &Operation,
    unit: usize,
    encoding: Option<&lopdf::Encoding<'_>>,
    original: &str,
) -> BTreeMap<String, Vec<u8>> {
    let raw = original::raw(op);
    let mut result = BTreeMap::new();
    if raw.len() == unit
        && (2..=6).contains(&original.chars().count())
        && !original.contains(char::is_whitespace)
    {
        result.insert(original.to_string(), raw);
        return result;
    }
    if raw.len().is_multiple_of(unit)
        && raw.len() / unit < original.chars().count()
        && let Some(enc) = encoding
    {
        for code in raw.chunks_exact(unit) {
            if let Ok(s) = enc.bytes_to_string(code)
                && (2..=6).contains(&s.chars().count())
                && !s.contains(char::is_whitespace)
                && original.contains(&s)
                && !s.contains(char::REPLACEMENT_CHARACTER)
            {
                result.insert(s, code.to_vec());
            }
        }
    }
    result
}

struct Glyph {
    at: usize,
    len: usize,
    ch: char,
    run: usize,
    bytes: Vec<u8>,
    advance: f32,
    substitute: Option<usize>,
}
#[derive(PartialEq)]
struct Face {
    key: Vec<u8>,
    rise: f32,
    scale: f32,
    skew: f32,
    rgb: [u8; 3],
    size: f32,
}
pub(super) struct Output {
    pub ink: Vec<u8>,
    pub drawn: Vec<Run>,
    pub proof: ProofLayout,
    pub selected: BTreeSet<usize>,
    pub embedded: Vec<bool>,
}

// PDFium can infer spaces between glyphs, omit a discretionary hyphen or
// expand a ligature. Pairing chars and bytes by position then misidentifies
// the following letters. Read each used code in isolation with the *actual*
// font resource. The second show gives a measured advance even for fonts
// without a Widths array. This temporary page never enters the user's PDF.
#[derive(Default)]
struct Samples {
    letters: BTreeMap<char, Vec<u8>>,
    decoded: BTreeMap<Vec<u8>, String>,
    clusters: BTreeMap<String, Vec<u8>>,
    advances: BTreeMap<u16, f64>,
}

fn samples(
    pdfium: &Pdfium,
    doc: &Document,
    font: &lopdf::Dictionary,
    codes: BTreeSet<Vec<u8>>,
    cancel: &AtomicBool,
) -> Result<Samples> {
    let mut probe = Document::with_version("1.5");
    probe.max_id = doc.max_id;
    let pages = probe.new_object_id();
    let id = probe.add_object(font.clone());
    let mut ops = vec![
        command("BT", &[]),
        Operation::new("Tf", vec![Value::Name(b"F".to_vec()), Value::Integer(10)]),
    ];
    require(codes.len() <= 4096, "paragraph_text_limit")?;
    for (i, code) in codes.iter().enumerate() {
        let x = 20. + 140. * (i / 512) as f32;
        let y = 20. + 20. * (i % 512) as f32;
        let show = Operation::new(
            "Tj",
            vec![Value::String(
                code.clone(),
                lopdf::StringFormat::Hexadecimal,
            )],
        );
        ops.extend([command("Tm", &[1., 0., 0., 1., x, y]), show.clone(), show]);
    }
    ops.push(command("ET", &[]));
    let program = stream(&mut probe, encoded(ops)?);
    let page = probe.add_object(dictionary! {
        "Type"=>"Page","Parent"=>pages,
        "MediaBox"=>vec![0.into(),0.into(),1200.into(),10300.into()],
        "Contents"=>program,"Resources"=>dictionary!{"Font"=>dictionary!{"F"=>id}}
    });
    probe.objects.insert(
        pages,
        Value::Dictionary(
            dictionary! {"Type"=>"Pages","Kids"=>vec![Value::Reference(page)],"Count"=>1},
        ),
    );
    let root = probe.add_object(dictionary! {"Type"=>"Catalog","Pages"=>pages});
    probe.trailer.set("Root", root);
    // Keep only indirect dependencies of this font. Bound even cyclic or
    // unusually deep resource graphs and fall back to the normal encoding.
    let mut budget = 32 * 1024 * 1024usize;
    for _ in 0..12 {
        checkpoint(cancel)?;
        let refs = probe.traverse_objects(|_| {});
        require(refs.len() <= 1024, "paragraph_glyph")?;
        let mut added = false;
        for key in refs {
            if let std::collections::btree_map::Entry::Vacant(slot) = probe.objects.entry(key)
                && let Some(obj) = doc.objects.get(&key)
            {
                if let Value::Stream(s) = obj {
                    budget = budget
                        .checked_sub(s.content.len())
                        .ok_or_else(|| Error::new("paragraph_glyph"))?;
                }
                slot.insert(obj.clone());
                added = true;
            }
        }
        if !added {
            break;
        }
    }
    probe.renumber_objects();
    let mut bytes = Vec::new();
    probe
        .save_to(&mut bytes)
        .map_err(|_| Error::new("paragraph_glyph"))?;
    let file = native::document(pdfium, &bytes)?;
    let sheet = file
        .pages()
        .get(0)
        .map_err(|_| Error::new("paragraph_glyph"))?;
    let text = sheet.text().map_err(|_| Error::new("paragraph_glyph"))?;
    let mut out = Samples::default();
    let mut objects = sheet.objects().iter();
    for code in codes {
        checkpoint(cancel)?;
        let first = objects
            .next()
            .ok_or_else(|| Error::new("paragraph_glyph"))?;
        let second = objects
            .next()
            .ok_or_else(|| Error::new("paragraph_glyph"))?;
        let t = first
            .as_text_object()
            .ok_or_else(|| Error::new("paragraph_glyph"))?;
        let pos = |o: &pdfium_render::prelude::PdfPageObject<'_>| {
            o.matrix()
                .map(|m| m.e())
                .map_err(|_| Error::new("paragraph_glyph"))
        };
        let advance = pos(&second)? - pos(&first)?;
        let key = if code.len() == 1 {
            code[0] as u16
        } else {
            u16::from_be_bytes([code[0], code[1]])
        };
        if advance > 0. {
            out.advances.insert(key, f64::from(advance) * 100.);
        }
        let s = normalize_hyphens(&text.for_object(t));
        let s = s.trim_matches(['\r', '\n']);
        if s.contains(char::REPLACEMENT_CHARACTER) || s.contains(char::is_control) {
            continue;
        }
        out.decoded.insert(code.clone(), s.to_string());
        match s.chars().count() {
            1 => {
                out.letters.entry(s.chars().next().unwrap()).or_insert(code);
            }
            2..=6 if !s.contains(char::is_whitespace) => {
                out.clusters.insert(s.to_owned(), code);
            }
            _ => {}
        }
    }
    Ok(out)
}

fn advances(
    doc: &Document,
    font: &lopdf::Dictionary,
    unit: usize,
) -> Result<(BTreeMap<u16, f64>, f64)> {
    if unit == 2 {
        let child = pdf::array(pdf::get(doc, font, b"DescendantFonts")?)?
            .first()
            .ok_or_else(|| Error::new("paragraph_glyph"))?;
        return crate::font::widths(doc, pdf::dict(doc, child)?);
    }
    let mut map = BTreeMap::new();
    if let Some(widths) = pdf::opt(doc, font, b"Widths")? {
        let first = pdf::integer(pdf::get(doc, font, b"FirstChar")?, 255)? as u16;
        for (i, w) in pdf::array(widths)?.iter().take(256).enumerate() {
            map.insert(first + i as u16, pdf::number(pdf::resolve(doc, w)?)?);
        }
    }
    Ok((map, 0.))
}

#[allow(clippy::too_many_arguments)]
fn shape(
    pdfium: &Pdfium,
    source: &[u8],
    doc: &Document,
    id: ObjectId,
    parts: &[Value],
    frame: Frame,
    objects: &[Object],
    layout: &Layout,
    block: &Block,
    edit: &Edit,
    cancel: &AtomicBool,
) -> Result<(Vec<Face>, Vec<Glyph>)> {
    let ranges = layout
        .styled_ranges(&edit.expected, &edit.text)
        .ok_or_else(|| Error::new("paragraph_reflow"))?;
    let mut patches = layout
        .runs
        .iter()
        .map(|r| {
            (
                r.index,
                original::Patch {
                    text: original::clean(&objects[r.index].text),
                    ..Default::default()
                },
            )
        })
        .collect::<Patches>();
    let tables = original::scan(doc, id, parts, objects, &mut patches, cancel)?;
    let resources =
        pdf::inherited(doc, id, b"Resources")?.ok_or_else(|| Error::new("paragraph_glyph"))?;
    let fonts = pdf::dict(doc, pdf::get(doc, pdf::dict(doc, resources)?, b"Font")?)?;
    let native_doc = native::document(pdfium, source)?;
    let page = native_doc
        .pages()
        .get((edit.token.page - 1) as i32)
        .map_err(|_| Error::new("invalid_page"))?;
    let mut glyphs = Vec::new();
    let mut faces = Vec::new();
    let mut metrics = BTreeMap::new();
    let mut cmap = BTreeMap::new();
    let mut measured = BTreeMap::new();
    let mut needed = BTreeMap::<String, BTreeSet<char>>::new();
    let mut seen = BTreeMap::new();
    for (i, run) in layout.runs.iter().enumerate() {
        checkpoint(cancel)?;
        let patch = &patches[&run.index];
        let key = &patch.font;
        let object = &objects[run.index];
        let font = pdf::dict(
            doc,
            pdf::get(doc, fonts, key).map_err(|_| Error::new("paragraph_glyph"))?,
        )?;
        let width = original::unit(doc, font)?;
        let alphabet = tables
            .get(key)
            .ok_or_else(|| Error::new("paragraph_glyph"))?;
        let mut local = original::Alphabet::default();
        local.learn(
            object,
            patch
                .op
                .as_ref()
                .ok_or_else(|| Error::new("paragraph_mapping"))?,
            width,
        );
        let [a, b, c, d, _, _] = object.matrix;
        let z = frame.to_display([0., 0.])[0];
        let scale = (frame.to_display([a, b])[0] - z) * object.size / run.size;
        let skew = (frame.to_display([c, d])[0] - z) * object.size / run.size;
        let rise = block.scripts.get(&run.index).copied().unwrap_or_default();
        let size = edit
            .style
            .points
            .filter(|v| (*v - block.object.size).abs() > 0.001)
            .map(|em| {
                if rise == 0. {
                    em
                } else {
                    em * run.size / block.object.size
                }
            })
            .unwrap_or(run.size);
        require(
            (0.05..=10.).contains(&scale) && (1.0..=144.).contains(&size),
            "paragraph_reflow",
        )?;
        faces.push(Face {
            key: key.clone(),
            rise: rise * size / run.size,
            scale,
            skew,
            size,
            rgb: edit
                .style
                .rgb
                .unwrap_or([run.fill[0], run.fill[1], run.fill[2]]),
        });
        if !metrics.contains_key(key) {
            require(metrics.len() < 128, "paragraph_text_limit")?;
            let mut metric = advances(doc, font, width)?;
            let mut codes = BTreeSet::new();
            for p in patches.values().filter(|p| &p.font == key) {
                if let Some(op) = &p.op {
                    codes.extend(original::raw(op).chunks_exact(width).map(<[u8]>::to_vec));
                }
            }
            if width == 1 && metric.0.is_empty() && !object.embedded {
                codes.extend((32u8..=255).map(|c| vec![c]));
            }
            let sample = samples(pdfium, doc, font, codes, cancel).unwrap_or_default();
            checkpoint(cancel)?;
            for (&code, &w) in &sample.advances {
                if metric.0.get(&code).is_none_or(|v| *v <= 0.) {
                    metric.0.insert(code, w);
                }
            }
            measured.insert(key.clone(), sample);
            metrics.insert(key.clone(), metric);
            // Prefer a font's explicit Unicode map to its glyph names.
            let table = if width == 1 && font.has(b"ToUnicode") {
                Some(
                    dictionary! {"Type"=>"Font","ToUnicode"=>font.get(b"ToUnicode").unwrap().clone()},
                )
            } else {
                None
            };
            let enc = table
                .as_ref()
                .and_then(|d| d.get_font_encoding_with_limit(doc, 1024 * 1024).ok())
                .and_then(|enc| match enc {
                    lopdf::Encoding::UnicodeMapEncoding(map) => {
                        Some(lopdf::Encoding::UnicodeMapEncoding(map))
                    }
                    _ => None,
                })
                .or_else(|| font.get_font_encoding_with_limit(doc, 1024 * 1024).ok());
            cmap.insert(key.clone(), enc);
        }
        let (widths, default) = &metrics[key];
        let native_object = page
            .objects()
            .get(run.index)
            .map_err(|_| Error::new("paragraph_mapping"))?;
        let native_font = native_object
            .as_text_object()
            .ok_or_else(|| Error::new("paragraph_mapping"))?
            .font();
        // Keep separators in the input, including a manual break falling
        // exactly between two different fonts or across an inferred space.
        let start = if i == 0 { 0 } else { ranges[i].start };
        let end = ranges.get(i + 1).map_or(edit.text.len(), |r| r.start);
        let mut multi = clusters(
            patch.op.as_ref().unwrap(),
            width,
            cmap[key].as_ref(),
            &edit.expected[run.range.clone()],
        );
        let sample = &measured[key];
        multi.retain(|s, b| sample.decoded.get(b).is_none_or(|decoded| decoded == s));
        multi.extend(
            sample
                .clusters
                .iter()
                .filter(|(s, _)| edit.expected[run.range.clone()].contains(s.as_str()))
                .map(|(s, b)| (s.clone(), b.clone())),
        );
        let mut next = 0;
        for (j, ch) in edit.text[start..end].char_indices() {
            if j < next {
                continue;
            }
            let cluster = multi
                .iter()
                .filter(|(s, _)| edit.text[start + j..end].starts_with(s.as_str()))
                .max_by_key(|(s, _)| s.len());
            let len = cluster.map_or(ch.len_utf8(), |(s, _)| s.len());
            next = j + len;
            let mut glyph = Glyph {
                at: start + j,
                len,
                ch,
                run: i,
                bytes: vec![],
                advance: 0.,
                substitute: None,
            };
            if ch != '\n' {
                if let Some(bytes) = cluster.map(|(_, b)| b.clone()).or_else(|| {
                    sample.letters.get(&ch).cloned().or_else(|| {
                        if ch.is_whitespace() {
                            return None;
                        }
                        alphabet
                            .glyph(&local, cmap[key].as_ref(), ch, width, object.embedded)
                            .filter(|b| sample.decoded.get(b).is_none_or(|s| s.chars().eq([ch])))
                    })
                }) {
                    let code = if width == 1 {
                        u16::from(bytes[0])
                    } else {
                        u16::from_be_bytes([bytes[0], bytes[1]])
                    };
                    let units = *seen.entry((key.clone(), code)).or_insert_with(|| {
                        let w = widths.get(&code).unwrap_or(default);
                        if *w > 0. {
                            *w as f32 / 1000.
                        } else {
                            native_font
                                .glyphs()
                                .get(code)
                                .map_or(0., |g| g.width_at_font_size(PdfPoints::new(1.)).value)
                        }
                    });
                    if units <= 0. && cluster.is_some() {
                        glyph.advance = (run.bounds[2] - run.bounds[0]) * size / run.size;
                        glyph.bytes = bytes;
                    } else if units.is_finite() && (0.001..=5.).contains(&units) {
                        glyph.advance = units * scale * size;
                        glyph.bytes = bytes;
                    }
                }
                if glyph.bytes.is_empty() {
                    if cluster.is_some() {
                        return Err(Error::new("paragraph_glyph"));
                    }
                    if ch.is_whitespace() {
                        glyph.advance = size * scale * 0.28;
                    } else {
                        needed.entry(run.font.clone()).or_default().insert(ch);
                    }
                }
            }
            glyphs.push(glyph);
        }
    }
    require(needed.len() <= 32, "paragraph_text_limit")?;
    if !needed.is_empty() {
        let choices = system_fonts::choices(edit.token.key, edit.token.page, cancel)?;
        let mut mapping = BTreeMap::new();
        for (family, letters) in needed {
            checkpoint(cancel)?;
            mapping.insert(
                family.clone(),
                system_fonts::fallbacks(&family, &choices, &letters, cancel)?,
            );
        }
        for g in glyphs
            .iter_mut()
            .filter(|g| g.bytes.is_empty() && !g.ch.is_whitespace())
        {
            g.substitute = Some(mapping[&layout.runs[g.run].font][&g.ch]);
        }
    }
    Ok((faces, glyphs))
}

fn supply(
    doc: &mut Document,
    edit: &Edit,
    faces: &[Face],
    glyphs: &mut [Glyph],
    cancel: &AtomicBool,
) -> Result<BTreeMap<usize, (Vec<u8>, String)>> {
    let mut groups = BTreeMap::<usize, BTreeSet<char>>::new();
    for g in glyphs.iter() {
        if let Some(i) = g.substitute {
            groups.entry(i).or_default().insert(g.ch);
        }
    }
    require(groups.len() <= 12, "paragraph_text_limit")?;
    let mut out = BTreeMap::new();
    if groups.is_empty() {
        return Ok(out);
    }
    let choices = system_fonts::choices(edit.token.key, edit.token.page, cancel)?;
    for (idx, set) in groups {
        let alphabet = set.into_iter().collect::<String>();
        let token = &choices[idx].token;
        let imported = system_fonts::embed(doc, token, &alphabet, cancel)?;
        let map = imported
            .font
            .map
            .as_ref()
            .ok_or_else(|| Error::new("paragraph_glyph"))?;
        for g in glyphs.iter_mut().filter(|g| g.substitute == Some(idx)) {
            let face = &faces[g.run];
            g.advance = imported.font.glyph_width(g.ch)? * face.scale * face.size;
            g.bytes = map
                .reverse
                .get(&g.ch)
                .ok_or_else(|| Error::new("paragraph_glyph"))?
                .to_be_bytes()
                .to_vec();
        }
        out.insert(idx, (imported.resource, imported.font.name));
    }
    Ok(out)
}

fn space(c: char) -> bool {
    c.is_whitespace() && c != '\u{a0}' && c != '\u{202f}'
}
/// Break on a word boundary across style changes. Only split a word if it
/// cannot fit a whole line. A hard break consumes a line even when empty.
fn lines(glyphs: &[Glyph], width: f32) -> Result<Vec<std::ops::Range<usize>>> {
    let mut lines = Vec::new();
    let mut start = 0;
    while start < glyphs.len() {
        require(lines.len() < 1024, "paragraph_text_limit")?;
        let mut i = start;
        let mut used = 0.;
        let mut boundary = None;
        while i < glyphs.len() {
            let g = &glyphs[i];
            if g.ch == '\n' {
                break;
            }
            if space(g.ch) {
                boundary = Some(i + 1)
            } else if used + g.advance > width + 0.001 {
                require(i > start, "paragraph_fit")?;
                if let Some(at) = boundary {
                    i = at;
                }
                break;
            }
            used += g.advance;
            i += 1;
        }
        let mut end = i;
        while end > start && space(glyphs[end - 1].ch) {
            end -= 1;
        }
        lines.push(start..end);
        start = i + usize::from(glyphs.get(i).is_some_and(|g| g.ch == '\n'));
    }
    Ok(lines)
}

// Keep independent runs on their original baselines for a local
// substitution. Reflow only when the replacement needs more space.
#[allow(clippy::too_many_arguments)]
pub(super) fn paint(
    pdfium: &Pdfium,
    source: &[u8],
    doc: &mut Document,
    id: ObjectId,
    parts: &[Value],
    frame: Frame,
    objects: &[Object],
    block: &Block,
    edit: &Edit,
    delta: [f32; 2],
    cancel: &AtomicBool,
) -> Result<Output> {
    let layout = Layout::from_block(block, objects, frame);
    let (mut faces, mut glyphs) = shape(
        pdfium, source, doc, id, parts, frame, objects, &layout, block, edit, cancel,
    )?;
    let imports = supply(doc, edit, &faces, &mut glyphs, cancel)?;
    let o = &block.object;
    let (w, h) = frame.size();
    let x = o.bounds[0] + delta[0];
    let em = edit.style.points.unwrap_or(o.size);
    let mut y = o.matrix[5] + delta[1];
    let width = edit
        .width
        .unwrap_or((o.bounds[2] - o.bounds[0] + 0.3 * o.size).max(o.size * 5.))
        .min(w - x);
    require(
        width.is_finite() && width >= em * 0.5 && x >= -0.1 && x < w && y <= h,
        "paragraph_bounds",
    )?;
    let ranges = layout
        .styled_ranges(&edit.expected, &edit.text)
        .ok_or_else(|| Error::new("paragraph_reflow"))?;
    let mut local = edit.width.is_none()
        && !edit.text.contains('\n')
        && edit.style.rgb.is_none()
        && delta == [0.; 2]
        && (em - o.size).abs() < 0.001;
    let mut fit = vec![];
    let mut selected = BTreeSet::new();
    let mut rows = Vec::new();
    let mut proof = ProofLayout {
        layout: Layout::default(),
        substitutes: 0,
    };
    if local {
        for (i, (r, range)) in layout.runs.iter().zip(&ranges).enumerate() {
            if edit.text[range.clone()] == edit.expected[r.range.clone()] {
                let mut retained = r.clone();
                retained.range = range.clone();
                proof.layout.runs.push(retained);
                continue;
            }
            selected.insert(r.index);
            let start = glyphs.partition_point(|g| g.at < range.start);
            let end = glyphs.partition_point(|g| g.at < range.end);
            let len = glyphs[start..end].iter().map(|g| g.advance).sum::<f32>();
            let right = layout
                .runs
                .get(i + 1)
                .filter(|next| (next.origin[1] - r.origin[1]).abs() < r.size * 0.4)
                .map_or(x + width, |next| next.bounds[0] - r.size * 0.09);
            if r.bounds[0] + len > right + 0.2 {
                let ratio = (right - r.bounds[0]) / len;
                if !(0.88..1.).contains(&ratio) {
                    local = false;
                    break;
                }
                fit.push((i, start..end, ratio));
            }
            rows.push((start..end, r.bounds[0], r.origin[1]));
        }
        local &= !selected.is_empty();
    }
    if local {
        for (i, range, ratio) in fit {
            faces[i].scale *= ratio;
            for g in &mut glyphs[range] {
                g.advance *= ratio;
            }
        }
    } else {
        proof.layout.runs.clear();
        selected = block.members.iter().copied().collect();
        rows.clear();
        let leading = em * (o.matrix[3] / o.size).clamp(1.02, 1.66);
        let mut previous = 0f32;
        for line in lines(&glyphs, width)? {
            let tallest = glyphs[line.clone()]
                .iter()
                .map(|g| faces[g.run].size)
                .fold(em, f32::max);
            if !rows.is_empty() {
                y -= leading.max(0.82 * tallest + 0.24 * previous);
            }
            require(y >= 0., "paragraph_bounds")?;
            rows.push((line, x, y));
            previous = tallest;
        }
    }
    // A very narrow frame or an explicit newline inside a formula can
    // otherwise orphan a digit even though both lines individually fit.
    if !local {
        for (row, _, _) in &rows {
            if let Some(first) = glyphs[row.clone()].iter().find(|g| !g.ch.is_whitespace()) {
                require(faces[first.run].rise == 0., "paragraph_fit")?;
            }
        }
    }
    let mut ops = vec![command("q", &[])];
    let [x0, y0] = frame.to_user([0., 0.]);
    let [dx, dy] = frame.delta_to_user([1., 0.]);
    let [ux, uy] = frame.delta_to_user([0., 1.]);
    ops.push(command("cm", &[dx, dy, ux, uy, x0, y0]));
    let mut drawn = vec![];
    let mut embedded = vec![];
    for (row, mut x, y) in rows {
        checkpoint(cancel)?;
        let mut pos = row.start;
        if row.is_empty() && !local {
            let at = glyphs[pos].at;
            proof.layout.runs.push(Run {
                index: o.index,
                range: at..at,
                origin: [x, y],
                size: em,
                font: o.font.clone(),
                fill: o.fill,
                bounds: [x, y - em * 0.2, x, y + em * 0.8],
                stops: vec![0.],
            });
        }
        while pos < row.end {
            let first = &glyphs[pos];
            if first.ch.is_whitespace() {
                x += first.advance;
                pos += 1;
                continue;
            }
            let face = &faces[first.run];
            let y = if local { y } else { y + face.rise };
            let r = &layout.runs[first.run];
            let (key, name) = if let Some(idx) = first.substitute {
                let (key, name) = &imports[&idx];
                (key, name)
            } else {
                (&face.key, &r.font)
            };
            let mut end = pos + 1;
            while end < row.end
                && &faces[glyphs[end].run] == face
                && glyphs[end].substitute == first.substitute
                && !glyphs[end].bytes.is_empty()
                && glyphs[end].at - first.at < 4000
            {
                end += 1;
            }
            while end > pos + 1 && glyphs[end - 1].ch.is_whitespace() {
                end -= 1;
            }
            let last = &glyphs[end - 1];
            let bytes = first.at..last.at + last.len;
            let origin = x;
            let mut stops = vec![0.];
            let mut data = vec![];
            for g in &glyphs[pos..end] {
                let n = edit.text[g.at..g.at + g.len].chars().count();
                for j in 1..=n {
                    stops.push(x - origin + g.advance * j as f32 / n as f32);
                }
                x += g.advance;
                data.extend_from_slice(&g.bytes);
            }
            require(
                !data.is_empty() && drawn.len() < 4096,
                "paragraph_text_limit",
            )?;
            ops.extend([
                Paint::from_rgb8(face.rgb).operation(),
                command("BT", &[]),
                Operation::new("Tf", vec![Value::Name(key.clone()), Value::Real(face.size)]),
                command("Tm", &[face.scale, 0., face.skew, 1., origin, y]),
                Operation::new(
                    "Tj",
                    vec![Value::String(data, lopdf::StringFormat::Hexadecimal)],
                ),
                command("ET", &[]),
            ]);
            if first.substitute.is_some() {
                proof.substitutes += end - pos;
            }
            let [red, green, blue] = face.rgb;
            let run = Run {
                index: r.index,
                range: bytes,
                origin: [origin, y],
                size: face.size,
                font: name.clone(),
                fill: [red, green, blue, 255],
                bounds: [origin, y - 0.22 * face.size, x, y + 0.82 * face.size],
                stops,
            };
            embedded.push(first.substitute.is_some() || objects[r.index].embedded);
            proof.layout.runs.push(run.clone());
            drawn.push(run);
            pos = end;
        }
    }
    if !local && edit.text.ends_with('\n') {
        let at = edit.text.len();
        let y = proof.layout.runs.last().map_or(y, |r| r.origin[1]) - o.matrix[3];
        proof.layout.runs.push(Run {
            index: o.index,
            range: at..at,
            origin: [x, y],
            size: em,
            font: o.font.clone(),
            fill: o.fill,
            bounds: [x, y - em * 0.2, x, y + em * 0.8],
            stops: vec![0.],
        });
    }
    proof.layout.runs.sort_by_key(|r| r.range.start);
    let actual = proof
        .layout
        .runs
        .iter()
        .flat_map(|r| edit.text[r.range.clone()].chars())
        .filter(|c| !c.is_whitespace());
    require(
        actual.eq(edit.text.chars().filter(|c| !c.is_whitespace())),
        "paragraph_mapping",
    )?;
    ops.push(command("Q", &[]));
    Ok(Output {
        ink: encoded(ops)?,
        drawn,
        proof,
        selected,
        embedded,
    })
}

pub(super) fn verify(
    output: &Output,
    before: &[Object],
    after: &[Object],
    frame: Frame,
) -> Result<()> {
    require(output.drawn.len() <= after.len(), "paragraph_output")?;
    let added = &after[after.len() - output.drawn.len()..];
    let neighbors = before
        .iter()
        .filter(|o| {
            !output.selected.contains(&o.index)
                && (o.kind == "Text" && !o.text.trim().is_empty()
                    || o.kind == "Image"
                    || o.kind == "Form")
        })
        .map(|o| (o.kind.as_str(), frame.rect_to_display(o.bounds)))
        .collect::<Vec<_>>();
    for (i, (draw, new)) in output.drawn.iter().zip(added).enumerate() {
        let [nx, ny] = frame.to_display([new.matrix[4], new.matrix[5]]);
        let [l, b, r, t] = frame.rect_to_display(new.bounds);
        require(
            new.font == draw.font
                && new.fill == draw.fill
                && new.embedded == output.embedded[i]
                && (nx - draw.origin[0]).abs() < 0.05
                && (ny - draw.origin[1]).abs() < 0.05
                && (new.size - draw.size).abs() < 0.01
                && t > b
                && r > l,
            "paragraph_output",
        )?;
        require(
            r <= draw.bounds[2] + 0.32 * draw.size + 0.3,
            "paragraph_fit",
        )?;
        for &(kind, [x0, y0, x1, y1]) in &neighbors {
            if kind != "Text" && x0 <= l && x1 >= r && y0 <= b && y1 >= t {
                continue;
            }
            if r.min(x1) - l.max(x0) > 0.08 * draw.size && t.min(y1) - b.max(y0) > 0.10 * draw.size
            {
                return Err(Error::new("paragraph_collision"));
            }
        }
    }
    Ok(())
}
