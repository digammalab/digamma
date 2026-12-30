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
    fixed_show: Option<(Operation, [f32; 2])>,
}
#[derive(PartialEq)]
struct Face {
    piece: Option<inline::Piece>,
    // Opaque symbols must remain independent shows for re-open and the next edit.
    opaque: Option<usize>,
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
    row_count: usize,
    row_ids: Vec<usize>,
    em: f32,
    max_reduction: f32,
    flexible_limit: f32,
    raised: bool,
    last_is_leader: bool,
    fixed: BTreeSet<usize>,
    tall_rows: BTreeSet<usize>,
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
    let (ranges, _) = block.inline.ranges(layout, edit)?;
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
        let piece = block.inline.pieces.get(&run.index).copied();
        let rise = piece
            .map(|p| p.rise)
            .or_else(|| block.scripts.get(&run.index).copied())
            .unwrap_or_default();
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
        let opaque = opaque_symbol(&object.text);
        faces.push(Face {
            piece,
            opaque: (opaque
                || piece.is_some()
                || block.inline.paths.values().any(|&v| v == run.index))
            .then_some(run.index),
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
        if opaque {
            let code = original::raw(patch.op.as_ref().unwrap());
            require(code.len() == width, "paragraph_glyph")?;
            multi.clear();
            multi.insert(SYMBOL.to_string(), code);
        }
        let mut next = 0;
        for (j, ch) in edit.text[start..end].char_indices() {
            if j < next {
                continue;
            }
            // A protected mark is one PDF show, not necessarily one
            // Unicode scalar. Keep e.g. both letters of a tensor index,
            // including the original kerning inside its TJ array.
            if piece.is_some() && !ch.is_whitespace() {
                let text = &edit.expected[run.range.clone()];
                require(
                    !text.is_empty() && edit.text[start + j..end].starts_with(text),
                    "paragraph_notation",
                )?;
                let op = patch.op.as_ref().unwrap();
                let bytes = original::raw(op);
                require(!bytes.is_empty(), "paragraph_glyph")?;
                let show = if op.operator == "TJ" {
                    // The run origin already includes leading positioning.
                    let items = op.operands[0]
                        .as_array()
                        .map_err(|_| Error::new("paragraph_mapping"))?;
                    let first = items
                        .iter()
                        .position(|v| v.as_str().is_ok_and(|s| !s.is_empty()))
                        .ok_or_else(|| Error::new("paragraph_mapping"))?;
                    Operation::new("TJ", vec![Value::Array(items[first..].to_vec())])
                } else {
                    Operation::new(
                        "Tj",
                        vec![Value::String(
                            bytes.clone(),
                            lopdf::StringFormat::Hexadecimal,
                        )],
                    )
                };
                glyphs.push(Glyph {
                    at: start + j,
                    len: text.len(),
                    ch,
                    run: i,
                    bytes,
                    advance: (run.bounds[2] - run.origin[0]).max(0.01),
                    substitute: None,
                    // The new Tm has unit vertical scale. Tc and Tw
                    // were expressed in the original text space.
                    fixed_show: Some((show, patch.spacing.map(|s| s * run.size / object.size))),
                });
                next = j + text.len();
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
                fixed_show: None,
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

fn step(g: &Glyph, faces: &[Face]) -> f32 {
    if !g.ch.is_whitespace()
        && let Some(p) = faces[g.run].piece
    {
        p.step
    } else {
        g.advance
    }
}
// Keep at least 0.18 em, never remove more than a fifth of a space.
// Narrow, non-breaking and mathematical spaces retain their exact width.
fn slack(g: &Glyph, faces: &[Face]) -> f32 {
    if g.ch != ' ' || faces[g.run].piece.is_some() {
        return 0.;
    }
    let em = faces[g.run].size;
    (g.advance - em * 0.18)
        .max(0.)
        .min(0.20 * g.advance)
        .min(0.07 * em)
}
fn attached(face: &Face) -> bool {
    face.piece.map_or(face.rise != 0., |p| p.previous.is_some())
}
fn space(c: char) -> bool {
    c.is_whitespace() && c != '\u{a0}' && c != '\u{202f}'
}
// Do not strand a multiplication sign between two numbers at a
// soft wrap. An explicit newline remains authoritative.
fn numeric_gap(glyphs: &[Glyph], i: usize) -> bool {
    let operator = |g: &Glyph| matches!(g.ch, '×' | '·' | '⋅' | SYMBOL);
    let digit = |g: &Glyph| g.ch.is_ascii_digit();
    let gap = |g: &Glyph| g.ch == ' ';
    (i >= 1
        && i + 3 < glyphs.len()
        && digit(&glyphs[i - 1])
        && operator(&glyphs[i + 1])
        && gap(&glyphs[i + 2])
        && digit(&glyphs[i + 3]))
        || (i >= 3
            && i + 1 < glyphs.len()
            && digit(&glyphs[i - 3])
            && gap(&glyphs[i - 2])
            && operator(&glyphs[i - 1])
            && digit(&glyphs[i + 1]))
}
// Do not split a measured value from a short unit carrying its own
// exponent (10⁻³ s⁻¹, 20 m²). Avoid guessing from arbitrary prose.
fn unit_gap(glyphs: &[Glyph], i: usize, faces: &[Face]) -> bool {
    if i == 0 || !glyphs[i - 1].ch.is_ascii_digit() {
        return false;
    }
    let rest = &glyphs[i + 1..];
    let letters = rest
        .iter()
        .take(4)
        .take_while(|g| g.ch.is_alphabetic() && !attached(&faces[g.run]))
        .count();
    (1..=3).contains(&letters)
        && rest.get(letters).is_some_and(|g| {
            let f = &faces[g.run];
            f.rise > 0. && f.piece.is_none() && (g.ch.is_ascii_digit() || matches!(g.ch, '-' | '−'))
        })
}
/// Break on a word boundary across style changes. Only split a word if it
/// cannot fit a whole line. A hard break consumes a line even when empty.
fn lines(
    glyphs: &[Glyph],
    faces: &[Face],
    width: f32,
    indent: [f32; 2],
    compact: bool,
) -> Result<Vec<std::ops::Range<usize>>> {
    let mut lines = Vec::new();
    let mut start = 0;
    while start < glyphs.len() {
        require(lines.len() < 1024, "paragraph_text_limit")?;
        let mut i = start;
        let mut used = indent[usize::from(!lines.is_empty())];
        let mut boundary = None;
        while i < glyphs.len() {
            let g = &glyphs[i];
            if g.ch == '\n' {
                break;
            }
            // Han words need no spaces between characters. A closing
            // mark stays with the preceding character, an opening mark
            // with the following one. Never cut a script off its base.
            if i > start {
                let left = glyphs[i - 1].ch;
                if (cjk(left) || cjk(g.ch))
                    && !cjk_open(left)
                    && !cjk_close(g.ch)
                    && !left.is_whitespace()
                    && !g.ch.is_whitespace()
                    && !attached(&faces[g.run])
                {
                    boundary = Some(i);
                }
            }
            if space(g.ch) {
                // Math fonts may encode a literal space before the
                // closing delimiter. It is not a soft break opportunity.
                let before_close = glyphs
                    .get(i + 1)
                    .is_some_and(|next| matches!(next.ch, ')' | ']' | '}'));
                if !before_close && !numeric_gap(glyphs, i) && !unit_gap(glyphs, i, faces) {
                    boundary = Some(i + 1)
                }
            } else if used + step(g, faces) > width + 0.001 {
                if let Some(at) = boundary {
                    i = at;
                }
                // A long unbroken token may have to split mid-word. Move
                // the entire base + script cluster when the break would
                // otherwise leave a raised or lowered glyph on its own.
                while i > start
                    && (cjk_close(glyphs[i].ch)
                        || matches!(glyphs[i].ch, ')' | ']' | '}')
                        || (space(glyphs[i].ch)
                            && glyphs
                                .get(i + 1)
                                .is_some_and(|g| matches!(g.ch, ')' | ']' | '}')))
                        || cjk_open(glyphs[i - 1].ch)
                        || attached(&faces[glyphs[i].run])
                        || faces[glyphs[i - 1].run].piece.is_some_and(|p| p.prefix()))
                {
                    i -= 1;
                }
                require(i > start, "paragraph_fit")?;
                break;
            }
            used += step(g, faces) - if compact { slack(g, faces) } else { 0. };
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

// PDFium can expose the comma after an equation and its right-aligned
// number as a single show, with one synthetic space across the column.
// Only preserve the tab for an unchanged label after punctuation.
fn equation_tab(before: &str, after: &str) -> Option<usize> {
    let (punctuation, label) = before.split_once(' ')?;
    let digits = label.strip_prefix('(')?.strip_suffix(')')?;
    if !matches!(punctuation, "," | "." | ";" | ":")
        || !(1..=5).contains(&digits.len())
        || !digits.bytes().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let body = after.strip_suffix(label)?.strip_suffix(' ')?;
    (!body.trim().is_empty()).then_some(body.len())
}

// Enter inside a table-of-contents leader can leave only the dots and
// page number on the last row. Keep that suffix against the right edge.
fn leader_tail(text: &str) -> bool {
    let tail = text.trim();
    let dots = tail.trim_end_matches(|c: char| c.is_ascii_digit());
    (1..=5).contains(&(tail.len() - dots.len()))
        && dots.chars().all(|c| c == '.' || space(c))
        && dots.matches('.').count() >= 4
}

// Infer paragraph alignment from several independent baselines.
// A short last line is normal. Exclude headings, labels and narrow boxes.
fn alignment(block: &Block, layout: &Layout, width: f32) -> (f32, bool) {
    let o = &block.object;
    let mut edges = Vec::new();
    let mut baseline = o.matrix[5];
    let mut right = o.bounds[0];
    for run in &layout.runs {
        if block.scripts.contains_key(&run.index) {
            continue;
        }
        if baseline - run.origin[1] > 0.68 * o.size {
            edges.push(right);
            baseline = run.origin[1];
            right = run.bounds[2];
        } else {
            right = right.max(run.bounds[2]);
        }
    }
    let indent = o.matrix[4] - o.bounds[0];
    let indent = if !edges.is_empty()
        && (0.45 * o.size..=3.0 * o.size).contains(&indent)
        && width - indent > 4. * o.size
    {
        indent
    } else {
        0.
    };
    let aligned = edges
        .iter()
        .filter(|&&r| o.bounds[2] - r < 0.48 * o.size)
        .count();
    let justify = edges.len() >= 3
        && aligned * 5 >= edges.len() * 4
        && o.bounds[2] - o.bounds[0] > 12. * o.size;
    (indent, justify)
}

// Do not re-typeset intact lines above the edit. Only start at a
// complete line boundary. Never separate a word with a discretionary
// hyphen from the line containing its continuation.
pub(super) fn unchanged_lines(
    block: &Block,
    objects: &[Object],
    frame: Frame,
    edit: &Edit,
) -> usize {
    if edit.cover.is_some()
        || edit.width.is_some()
        || edit.style.rgb.is_some()
        || edit.style.font.is_some()
        || edit.style.offset.unwrap_or_default() != [0.; 2]
        || edit
            .style
            .points
            .is_some_and(|p| (p - block.object.size).abs() >= 0.001)
    {
        return 0;
    }
    let layout = Layout::from_block(block, objects, frame);
    let common = edit
        .expected
        .bytes()
        .zip(edit.text.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    let mut start = 0;
    let mut baseline = block.object.matrix[5];
    for (i, r) in layout.runs.iter().enumerate().skip(1) {
        if r.range.start >= common {
            break;
        }
        if block.scripts.contains_key(&r.index) || block.inline.pieces.contains_key(&r.index) {
            continue;
        }
        if baseline - r.origin[1] > 0.68 * block.object.size {
            let prev = &layout.runs[i - 1];
            if !block.joins.contains(&prev.index)
                && edit.expected[prev.range.end..r.range.start].contains(' ')
            {
                start = i;
            }
            baseline = r.origin[1];
        }
    }
    start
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
    tightening: &[f32],
    first_run: usize,
    compact: bool,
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
    let (ranges, shifted) = block.inline.ranges(&layout, edit)?;
    let mut local = !compact
        && !shifted
        && edit.width.is_none()
        && !layout.edits_join(block, edit, &ranges)
        && !edit.text.contains('\n')
        && edit.style.rgb.is_none()
        && delta == [0.; 2]
        && (em - o.size).abs() < 0.001;
    let mut fit = vec![];
    let mut tabs = vec![];
    let mut selected = BTreeSet::new();
    let mut rows = Vec::new();
    let mut proof = ProofLayout {
        layout: Layout::default(),
        substitutes: 0,
        tighter_by: tightening.iter().copied().fold(0., f32::max),
        variable_spacing: tightening.windows(2).any(|p| (p[0] - p[1]).abs() > 0.001),
        compact_spaces: compact,
        unmapped_links: 0,
    };
    let mut max_reduction = 0.;
    let mut flexible_limit = 0.;
    let mut last_is_leader = false;
    let mut tall_rows = BTreeSet::new();
    let mut justify = false;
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
            let spare = r.bounds[2] - r.bounds[0] - len;
            if spare > 4. * r.size
                && let Some(at) =
                    equation_tab(&edit.expected[r.range.clone()], &edit.text[range.clone()])
                && let Some(gap) = glyphs[start..end]
                    .iter()
                    .position(|g| g.at == range.start + at && g.ch == ' ')
            {
                tabs.push((start + gap, spare));
            }
            rows.push((start..end, r.bounds[0], r.origin[1]));
        }
        local &= !selected.is_empty();
    }
    if local {
        for (at, spare) in tabs {
            glyphs[at].advance += spare;
            glyphs[at].bytes.clear();
        }
        for (i, range, ratio) in fit {
            faces[i].scale *= ratio;
            for g in &mut glyphs[range] {
                g.advance *= ratio;
            }
        }
    } else {
        proof.layout.runs.clear();
        let start = first_run;
        if start > 0 {
            let next = &layout.runs[start];
            let skip = glyphs.partition_point(|g| g.at < next.range.start);
            glyphs.drain(..skip);
            proof.layout.runs.extend_from_slice(&layout.runs[..start]);
            y = next.origin[1];
        }
        selected = block.members[start..].iter().copied().collect();
        rows.clear();
        let leading = em * (o.matrix[3] / o.size).clamp(1.02, 1.66);
        // A small upward move can share the deficit with the existing
        // line-spacing adjustment. Never tighten a downward or sideways drag.
        if tightening.is_empty() && delta[0] == 0. && delta[1] >= 0. && delta[1] <= 1.65 * em {
            max_reduction = (leading * 0.12).min((leading - em).max(0.));
            // Only a deliberate lift of ordinary text may redistribute
            // spacing. Never compress formulae or an explicit blank line.
            if delta[1] > 0.
                && block.inline.pieces.is_empty()
                && block.scripts.is_empty()
                && block.inline.paths.is_empty()
                && em >= 8.
                && !block.centered
            {
                flexible_limit = (leading * 0.25).min((leading - 0.9 * em).max(0.));
            }
        }
        let mut previous = 0f32;
        let mut descent = 0f32;
        let (indent, aligned) = alignment(block, &layout, width);
        let indent = if start == 0 && !block.centered {
            indent
        } else {
            0.
        };
        let hanging = block.hanging;
        // A bullet or figure number occupies its own slot. Keep the
        // following text aligned with subsequent lines of this item.
        if start == 0 && hanging > 0. {
            let at = glyphs.partition_point(|g| g.run == 0);
            if let Some(last) = at.checked_sub(1)
                && glyphs[last].ch == ' '
                && at < glyphs.len()
                && !glyphs[..last].iter().any(|g| g.ch == '\n')
            {
                let ink = glyphs[..last].iter().map(|g| step(g, &faces)).sum::<f32>();
                glyphs[last].advance = glyphs[last].advance.max(hanging - ink);
            }
        }
        // A tab stop before a bracketed unit can be painted as a
        // single enormous space in the same show as the opening '['.
        // Honour it for wrapping, then move the whole unit to the next
        // line when a narrower frame no longer reaches that column.
        if hanging > 0. && bullet(&o.text) && edit.text.trim_end().ends_with(']') {
            for at in 1..glyphs.len() {
                let bracket = &glyphs[at];
                let r = &layout.runs[bracket.run];
                if bracket.ch == '['
                    && glyphs[at - 1].ch == ' '
                    && edit.expected[r.range.clone()].trim() == "["
                    && r.bounds[2] - r.bounds[0] > em * 3.
                    && !glyphs[..at].iter().any(|g| g.ch == '\n')
                {
                    let tab = r.bounds[2] - o.bounds[0] - bracket.advance;
                    let used = glyphs[..at].iter().map(|g| step(g, &faces)).sum::<f32>();
                    if tab > used {
                        // An encoded space inside Tj would keep its font width
                        // even though the caret and wrap now use the tab stop.
                        let gap = &mut glyphs[at - 1];
                        gap.advance += tab - used;
                        gap.bytes.clear();
                    }
                    break;
                }
            }
        }
        let indents = [if start == 0 { indent } else { hanging }, hanging];
        justify = aligned && !block.centered && hanging == 0.;
        let mut breaks = lines(&glyphs, &faces, width, indents, false)?;
        if compact {
            let tighter = lines(&glyphs, &faces, width, indents, true)?;
            require(tighter.len() < breaks.len(), "paragraph_fit")?;
            breaks = tighter;
        }
        for line in breaks {
            let tallest = glyphs[line.clone()]
                .iter()
                .map(|g| faces[g.run].size)
                .fold(em, f32::max);
            // Preserve the actual ink of stacked indices and fractions.
            // Increase spacing only on the sides occupied by their ink.
            let mut up = 0.82 * tallest;
            let mut down = 0.24 * tallest;
            let mut tall = false;
            for g in &glyphs[line.clone()] {
                let face = &faces[g.run];
                if face.piece.is_some() || face.rise != 0. {
                    let r = &layout.runs[g.run];
                    let above = r.bounds[3] - r.origin[1] + face.rise;
                    let below = r.origin[1] - r.bounds[1] - face.rise;
                    up = up.max(above);
                    down = down.max(below);
                    tall |= face.piece.is_some() && (above > 0.93 * em || below > 0.45 * em);
                }
            }
            let row = rows.len();
            if tall {
                tall_rows.insert(row);
            }
            if row > 0 {
                let mut gap = leading.max(0.82 * tallest + 0.24 * previous)
                    - tightening.get(row - 1).copied().unwrap_or_default();
                if tall_rows.contains(&row) || tall_rows.contains(&(row - 1)) {
                    gap = gap.max(descent + up + em * 0.10);
                }
                y -= gap;
            }
            descent = down;
            last_is_leader = line.start > 0
                && line.end == glyphs.len()
                && leader_tail(&edit.text[glyphs[line.start].at..]);
            let start_x = if block.centered || last_is_leader {
                let span = glyphs[line.clone()]
                    .iter()
                    .map(|g| step(g, &faces))
                    .sum::<f32>();
                let measure = edit.width.unwrap_or(o.bounds[2] - o.bounds[0]).min(width);
                x + (measure - span).max(0.) * if last_is_leader { 1. } else { 0.5 }
            } else {
                x + indents[usize::from(!rows.is_empty())]
            };
            rows.push((line, start_x, y));
            previous = tallest;
        }
    }
    if !local && y < 0. {
        let top = o.matrix[5] + delta[1] + em * 0.82;
        return Err(Conflict {
            lift: 0,
            widen: 0,
            area: [x.floor() as i32, 0, (x + width).ceil() as i32, 1],
            available: top.floor().max(0.) as i32,
            required: (top - y + 0.22 * em).ceil() as i32,
        }
        .error("paragraph_bounds"));
    }
    // A very narrow frame or an explicit newline inside a formula can
    // otherwise orphan a digit even though both lines individually fit.
    if !local {
        for (row, _, _) in &rows {
            if let Some(first) = glyphs[row.clone()].iter().find(|g| !g.ch.is_whitespace()) {
                require(!attached(&faces[first.run]), "paragraph_fit")?;
            }
        }
    }
    let mut ops = vec![command("q", &[])];
    let [x0, y0] = frame.to_user([0., 0.]);
    let [dx, dy] = frame.delta_to_user([1., 0.]);
    let [ux, uy] = frame.delta_to_user([0., 1.]);
    ops.push(command("cm", &[dx, dy, ux, uy, x0, y0]));
    let mut drawn = vec![];
    let mut fixed = BTreeSet::new();
    let mut embedded = vec![];
    let row_count = rows.len();
    let mut row_ids = Vec::new();
    let margin = x + edit.width.unwrap_or(o.bounds[2] - o.bounds[0]).min(width);
    let edge = x + width;
    for (row_id, (row, mut x, y)) in rows.into_iter().enumerate() {
        checkpoint(cancel)?;
        // Justify soft wraps with a small change to spaces only. The
        // final line and rows ending at Enter retain natural spacing.
        let mut extra = 0.;
        if justify
            && row_id + 1 < row_count
            && glyphs[row.end..]
                .iter()
                .find(|g| !space(g.ch))
                .is_some_and(|g| g.ch != '\n')
        {
            let line = &glyphs[row.clone()];
            let spaces = line.iter().filter(|g| g.ch == ' ').count();
            if spaces >= 2 {
                let unused = margin - x - line.iter().map(|g| step(g, &faces)).sum::<f32>();
                let step = unused / spaces as f32;
                if (0.001..=em * 0.35).contains(&step) {
                    extra = step;
                }
            }
        }
        // Shorten only the lines that actually need the extra width,
        // sharing the deficit in proportion to each space's allowance.
        let mut ratio = 0.;
        if compact {
            let line = &glyphs[row.clone()];
            let deficit = x + line.iter().map(|g| step(g, &faces)).sum::<f32>() - edge;
            if deficit > 0.001 {
                let room = line.iter().map(|g| slack(g, &faces)).sum::<f32>();
                require(room > 0. && deficit <= room + 0.01, "paragraph_fit")?;
                ratio = (deficit / room).min(1.);
            }
        }
        let adjustment = |g: &Glyph| {
            if g.ch == ' ' {
                extra - ratio * slack(g, &faces)
            } else {
                0.
            }
        };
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
                x += first.advance + adjustment(first);
                pos += 1;
                continue;
            }
            let face = &faces[first.run];
            let slot = x;
            if let Some(piece) = face.piece
                && !local
            {
                x += piece.dx;
            }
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
            let mut spaced = vec![];
            for g in &glyphs[pos..end] {
                let stretch = adjustment(g);
                let n = edit.text[g.at..g.at + g.len].chars().count();
                for j in 1..=n {
                    stops.push(x - origin + (g.advance + stretch) * j as f32 / n as f32);
                }
                x += g.advance + stretch;
                data.extend_from_slice(&g.bytes);
                if stretch != 0. {
                    spaced.push(Value::String(
                        std::mem::take(&mut data),
                        lopdf::StringFormat::Hexadecimal,
                    ));
                    spaced.push(Value::Real(-1000. * stretch / (face.scale * face.size)));
                }
            }
            require(
                !data.is_empty() && drawn.len() < 4096,
                "paragraph_text_limit",
            )?;
            let text = Value::String(data, lopdf::StringFormat::Hexadecimal);
            let show = if let Some((op, _)) = &first.fixed_show {
                require(end == pos + 1 && !local, "paragraph_notation")?;
                fixed.insert(drawn.len());
                op.clone()
            } else if spaced.is_empty() {
                Operation::new("Tj", vec![text])
            } else {
                spaced.push(text);
                Operation::new("TJ", vec![Value::Array(spaced)])
            };
            let stroke = objects[r.index].render_mode == "FilledThenStroked";
            if stroke {
                let mut color = Paint::from_rgb8(face.rgb).operation();
                color.operator.make_ascii_uppercase();
                ops.extend([
                    command("q", &[]),
                    color,
                    command("w", &[objects[r.index].stroke_width]),
                    command("J", &[1.]),
                    command("j", &[1.]),
                ]);
            }
            ops.extend([
                Paint::from_rgb8(face.rgb).operation(),
                command("BT", &[]),
                Operation::new("Tf", vec![Value::Name(key.clone()), Value::Real(face.size)]),
                command("Tm", &[face.scale, 0., face.skew, 1., origin, y]),
            ]);
            if stroke {
                ops.push(command("Tr", &[2.]));
            }
            let spacing = first
                .fixed_show
                .as_ref()
                .map(|(_, v)| *v)
                .unwrap_or_default();
            if spacing != [0.; 2] {
                require(spacing.iter().all(|n| n.is_finite()), "paragraph_mapping")?;
                ops.extend([command("Tc", &[spacing[0]]), command("Tw", &[spacing[1]])]);
            }
            ops.push(show);
            if spacing != [0.; 2] {
                ops.extend([command("Tc", &[0.]), command("Tw", &[0.])]);
            }
            ops.push(command("ET", &[]));
            if stroke {
                ops.push(command("Q", &[]));
            }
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
                bounds: if first.fixed_show.is_some() {
                    let dx = origin - r.origin[0];
                    let dy = y - r.origin[1];
                    [
                        r.bounds[0] + dx,
                        r.bounds[1] + dy,
                        r.bounds[2] + dx,
                        r.bounds[3] + dy,
                    ]
                } else {
                    [origin, y - 0.22 * face.size, x, y + 0.82 * face.size]
                },
                stops,
            };
            if let Some(piece) = face.piece
                && !local
            {
                require(end == pos + 1, "paragraph_fit")?;
                x = slot + piece.step;
            }
            embedded.push(first.substitute.is_some() || objects[r.index].embedded);
            proof.layout.runs.push(run.clone());
            row_ids.push(row_id);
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
        row_ids,
        row_count,
        em,
        max_reduction,
        flexible_limit,
        raised: delta[1] > 0.,
        last_is_leader,
        fixed,
        tall_rows,
    })
}

// Use the measured ink of the reopened candidate, including fallback
// fonts and raised glyphs. A fit never changes horizontal glyph metrics,
// the first baseline, or any object outside the selected paragraph.
struct LineBox {
    bottom: f32,
    top: f32,
}

fn clearance(output: &Output, ink: &[LineBox], amount: f32) -> bool {
    let mut previous = f32::INFINITY;
    for (i, line) in ink.iter().enumerate() {
        if line.bottom > line.top {
            continue;
        } // an explicit blank line
        let lift = amount * i as f32;
        if previous - (line.top + lift) < 0.06 * output.em {
            return false;
        }
        previous = line.bottom + lift;
    }
    true
}

// Share a shortage across measured gaps. Keep the same reduction
// wherever possible, freezing the tightest gap first. A short row
// without ascenders can give up more space than two rows of capitals.
fn distribute(ink: &[LineBox], em: f32, limit: f32, shortage: f32) -> Option<Vec<f32>> {
    if ink.len() < 3 || limit <= 0. || ink.iter().any(|r| r.top <= r.bottom) {
        return None;
    }
    let mut capacity: Vec<_> = ink
        .windows(2)
        .map(|pair| (pair[0].bottom - pair[1].top - 0.064 * em).min(limit))
        .collect();
    if capacity.iter().any(|&v| v < 0.) || capacity.iter().sum::<f32>() < shortage {
        return None;
    }
    let mut lo = 0.;
    let mut hi = limit;
    for _ in 0..16 {
        let mid = 0.5 * (lo + hi);
        if capacity.iter().map(|&v| v.min(mid)).sum::<f32>() < shortage {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    for gap in &mut capacity {
        *gap = gap.min(hi);
    }
    Some(capacity)
}

pub(super) fn verify(
    output: &Output,
    before: &[Object],
    after: &[Object],
    frame: Frame,
) -> Result<Vec<f32>> {
    require(output.drawn.len() <= after.len(), "paragraph_output")?;
    let added = &after[after.len() - output.drawn.len()..];
    let mut ink: Vec<_> = (0..output.row_count)
        .map(|_| LineBox {
            bottom: f32::INFINITY,
            top: f32::NEG_INFINITY,
        })
        .collect();
    let mut top = f32::NEG_INFINITY;
    let mut bottom = f32::INFINITY;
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
        if output.fixed.contains(&i) {
            require(
                [l, b, r, t]
                    .iter()
                    .zip(draw.bounds)
                    .all(|(&a, b)| (a - b).abs() < 0.08),
                "paragraph_fit",
            )?;
        } else {
            require(
                r <= draw.bounds[2] + 0.32 * draw.size + 0.3,
                "paragraph_fit",
            )?;
        }
        let row = &mut ink[output.row_ids[i]];
        row.bottom = row.bottom.min(b);
        row.top = row.top.max(t);
        top = top.max(t);
        bottom = bottom.min(b);
    }
    for &row in &output.tall_rows {
        for j in [row.checked_sub(1), (row + 1 < ink.len()).then_some(row + 1)]
            .into_iter()
            .flatten()
        {
            let upper = row.min(j);
            require(
                ink[upper].bottom - ink[upper + 1].top >= 0.06 * output.em,
                "paragraph_fit",
            )?;
        }
    }
    if output.proof.tighter_by > 0. {
        require(clearance(output, &ink, 0.), "paragraph_fit")?;
    }
    // When sharing the deficit between an upward move and leading,
    // leave enough room for both the safety band and raster rounding.
    let margin = if output.raised && output.max_reduction > 0. {
        (0.13 * output.em).max(1.05)
    } else {
        0.
    };
    // A subscript or an equals sign can be thinner than the normal
    // tolerance. Keep a real gap to the equation below, including on
    // a second edit when the vector bars precede the text in the PDF.
    let stacked = output.fixed.len() >= 3;
    let lower_gap = if stacked {
        0.18 * output.em
    } else if output.last_is_leader {
        0.06 * output.em
    } else {
        0.
    };
    let mut neighbors = Vec::new();
    let mut original_bottom = f32::INFINITY;
    for o in before {
        if output.selected.contains(&o.index) {
            original_bottom = original_bottom.min(frame.rect_to_display(o.bounds)[1]);
        } else if o.kind == "Text" && !o.text.trim().is_empty()
            || o.kind == "Image"
            || o.kind == "Form"
        {
            let area = frame.rect_to_display(o.bounds);
            if area[1] < top && area[3] > bottom - lower_gap {
                neighbors.push((o.kind.as_str(), area));
            }
        }
    }
    let mut reduction = 0f32;
    let mut last_only = true;
    let mut deficit = 0f32;
    let mut obstacle: Option<Conflict> = None;
    for (i, (draw, new)) in output.drawn.iter().zip(added).enumerate() {
        let [l, b, r, t] = frame.rect_to_display(new.bounds);
        let row = output.row_ids[i];
        for &(kind, [x0, y0, x1, y1]) in &neighbors {
            if kind != "Text" && x0 <= l && x1 >= r && y0 <= b && y1 >= t {
                continue;
            }
            let left = l.max(x0);
            let right = r.min(x1);
            let low = b.max(y0);
            let high = t.min(y1);
            if right - left <= 0.08 * draw.size {
                continue;
            }
            // The usual overlap tolerance may hide an entire row of
            // dots. A leader and the next entry need a visible gap.
            let needs_gap = (stacked || (output.last_is_leader && row + 1 == output.row_count))
                && kind == "Text"
                && y1 <= original_bottom
                && y1 + lower_gap > b
                && y0 < t;
            if !needs_gap && high - low <= 0.10 * draw.size {
                continue;
            }
            let conflict = Conflict {
                lift: 0,
                widen: 0,
                area: [
                    left.floor() as i32,
                    low.min(high).floor() as i32,
                    right.ceil() as i32,
                    high.max(low).ceil() as i32,
                ],
                available: (top - y1).max(0.).floor() as i32,
                required: (top - bottom).ceil() as i32,
            };
            // Only a block directly below the original selection can be
            // cleared this way. Do not shift a line past an inline object.
            if row == 0 || y1 > original_bottom + 0.05 * output.em || output.max_reduction <= 0. {
                return Err(conflict.error("paragraph_collision"));
            }
            // A dotted leader can hit the dots before the taller page
            // number. A lift based only on the dots would be too small.
            if obstacle.as_ref().is_none_or(|old| {
                (stacked || output.last_is_leader) && conflict.available < old.available
            }) {
                obstacle = Some(conflict);
            }
            last_only &= row + 1 == output.row_count;
            deficit = deficit.max(y1 - b + (0.10 * output.em).max(1.05));
            reduction = reduction
                .max((y1 - b + margin.max(0.06 * output.em).max(lower_gap + 0.01)) / row as f32);
        }
    }
    if let Some(conflict) = obstacle
        && (reduction > output.max_reduction || !clearance(output, &ink, reduction))
    {
        if last_only
            && !output.last_is_leader
            && let Some(plan) = distribute(&ink, output.em, output.flexible_limit, deficit)
        {
            return Ok(plan);
        }
        return Err(conflict.error("paragraph_collision"));
    }
    Ok(if reduction > 0. {
        vec![reduction; ink.len() - 1]
    } else {
        Vec::new()
    })
}
