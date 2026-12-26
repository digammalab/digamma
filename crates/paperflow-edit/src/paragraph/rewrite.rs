use super::*;
mod flow;
mod original;
use crate::{paint::Paint, position, system_fonts};
use lopdf::{
    Document, Object as Value, ObjectId, Stream,
    content::{Content, Operation},
    dictionary,
};
use original::Patches;
use std::collections::BTreeSet;

fn content(doc: &Document, id: ObjectId) -> Result<Vec<Value>> {
    let d = doc
        .get_dictionary(id)
        .map_err(|_| Error::new("invalid_page_reference"))?;
    let Ok(raw) = d.get(b"Contents") else {
        return Ok(vec![]);
    };
    Ok(match pdf::resolve(doc, raw)? {
        Value::Array(a) => a.clone(),
        Value::Stream(_) => vec![raw.clone()],
        _ => return Err(Error::new("invalid_content_syntax")),
    })
}
fn encoded(operations: Vec<Operation>) -> Result<Vec<u8>> {
    Content { operations }
        .encode()
        .map_err(|_| Error::new("format_content_encode"))
}
fn stream(doc: &mut Document, data: Vec<u8>) -> Value {
    let mut s = Stream::new(dictionary! {}, data);
    let _ = s.compress();
    Value::Reference(doc.add_object(s))
}
fn shows(op: &Operation) -> bool {
    match op.operator.as_str() {
        "Tj" | "'" | "\"" => op
            .operands
            .last()
            .is_some_and(|s| s.as_str().is_ok_and(|s| !s.is_empty())),
        "TJ" => op.operands.first().is_some_and(|a| {
            a.as_array()
                .is_ok_and(|arr| arr.iter().any(|s| s.as_str().is_ok_and(|s| !s.is_empty())))
        }),
        _ => false,
    }
}
// Only replace the streams containing selected show operators. Never mutate
// a stream in place: the same stream may be shared by several pages.
#[allow(clippy::too_many_arguments)]
fn modify(
    doc: &mut Document,
    parts: &mut [Value],
    objects: &[Object],
    selected: &BTreeSet<usize>,
    patches: &Patches,
    motion: Option<[f32; 2]>,
    shifts: &std::collections::BTreeMap<usize, [f32; 2]>,
    cancel: &AtomicBool,
) -> Result<()> {
    let mut native = objects.iter().filter(|o| o.kind == "Text");
    let mut ctm = [1., 0., 0., 1., 0., 0.];
    let mut stack = vec![];
    let mut found = 0;
    let mut applied = [0f32; 2];
    let mut left = 16 * 1024 * 1024;
    for part in parts {
        let data = pdf::stream_bytes(doc, part, left)?;
        left = left
            .checked_sub(data.len())
            .ok_or_else(|| Error::new("decoded_stream_or_filter_limit"))?;
        let ops = pdf::operations(&data, cancel)?;
        let mut out = Vec::new();
        let mut changed = false;
        for mut op in ops {
            match op.operator.as_str() {
                "Tm" | "T*" | "Td" | "TD" | "BT" | "'" | "\"" => applied = [0.; 2],
                "q" => stack.push(ctm),
                "Q" => {
                    ctm = stack
                        .pop()
                        .ok_or_else(|| Error::detail("paragraph_mapping", "stack"))?
                }
                "cm" => {
                    let m = op
                        .operands
                        .iter()
                        .map(pdf::number)
                        .collect::<Result<Vec<_>>>()?;
                    ctm = position::concatenate(
                        ctm,
                        m.try_into()
                            .map_err(|_| Error::detail("paragraph_mapping", "ctm"))?,
                    );
                }
                _ => {}
            }
            if shows(&op) {
                let current = native
                    .next()
                    .ok_or_else(|| Error::detail("paragraph_mapping", "native-count"))?;
                if let Some(&to) = shifts.get(&current.index) {
                    let [a, b, _, _, _, _] = current.matrix;
                    let len = (a * a + b * b) * current.size;
                    require(len.is_finite() && len > 1e-8, "paragraph_mapping")?;
                    let adjust =
                        -1000. * ((to[0] - applied[0]) * a + (to[1] - applied[1]) * b) / len;
                    require(
                        adjust.is_finite() && adjust.abs() < 1e7,
                        "paragraph_mapping",
                    )?;
                    if adjust.abs() > 0.001 {
                        out.push(Operation::new(
                            "TJ",
                            vec![Value::Array(vec![Value::Real(adjust)])],
                        ));
                        changed = true;
                    }
                    applied = to;
                }
                if selected.contains(&current.index) {
                    found += 1;
                    let patch = patches.get(&current.index);
                    if motion == Some([0., 0.]) && patch.is_none() {
                        out.push(op);
                        continue;
                    }
                    changed = true;
                    if let Some(delta) = motion
                        && patch.is_none_or(|p| !p.text.is_empty())
                    {
                        if let Some(p) = patch {
                            op =
                                p.op.clone()
                                    .ok_or_else(|| Error::new("paragraph_mapping"))?;
                            if let Some(size) = p.size {
                                out.push(Operation::new(
                                    "Tf",
                                    vec![Value::Name(p.font.clone()), Value::Real(size)],
                                ));
                            }
                            if let Some(rgb) = p.color {
                                out.push(Paint::from_rgb8(rgb).operation());
                            }
                            if p.scale != 1. {
                                out.push(command("Tz", &[p.tz * p.scale]));
                            }
                        }
                        // Restore only the translation. A Q here would also restore PDFium's
                        // text cursor and break a following run in the same BT.
                        out.extend(position::start(delta, ctm)?.into_iter().skip(1));
                        out.push(op);
                        out.extend(
                            position::start([-delta[0], -delta[1]], ctm)?
                                .into_iter()
                                .skip(1),
                        );
                        if let Some(p) = patch {
                            if p.scale != 1. {
                                out.push(command("Tz", &[p.tz]));
                            }
                            if let Some(color) = p.restore {
                                out.push(color.operation());
                            }
                            if p.size.is_some() {
                                out.push(Operation::new(
                                    "Tf",
                                    vec![Value::Name(p.font.clone()), Value::Real(current.size)],
                                ));
                            }
                        }
                        continue;
                    }
                    // Preserve implicit newlines, word and character spacing on quote operators.
                    if op.operator == "TJ" {
                        op.operands = vec![Value::Array(vec![])];
                    } else if let Some(last) = op.operands.last_mut() {
                        *last = Value::string_literal("");
                    }
                }
            }
            out.push(op);
        }
        if changed {
            *part = stream(doc, encoded(out)?);
        }
    }
    require(
        native.next().is_none() && found == selected.len() && stack.is_empty(),
        "paragraph_mapping",
    )
    .map_err(|_| Error::detail("paragraph_mapping", "operator-count"))
}

fn wrap(text: &str, width: f32, advance: impl Fn(char) -> Result<f32>) -> Result<Vec<String>> {
    let mut lines = Vec::new();
    for paragraph in text.split('\n') {
        let mut line = String::new();
        let mut used = 0.;
        for word in paragraph.split_inclusive(char::is_whitespace) {
            let w = word
                .trim_end()
                .chars()
                .try_fold(0., |sum, c| advance(c).map(|v| v + sum))?;
            if used + w > width && !line.trim().is_empty() {
                lines.push(line.trim_end().to_owned());
                line.clear();
                used = 0.;
            }
            for ch in word.chars() {
                let v = advance(ch)?;
                if used + v > width && !ch.is_whitespace() && !line.is_empty() {
                    lines.push(line.trim_end().to_owned());
                    line.clear();
                    used = 0.;
                }
                line.push(ch);
                used += v;
            }
        }
        lines.push(line.trim_end().to_owned());
    }
    require(lines.len() <= 1024, "paragraph_text_limit")?;
    Ok(lines)
}
fn command(name: &str, v: &[f32]) -> Operation {
    Operation::new(name, v.iter().copied().map(Value::Real).collect())
}
fn paint(
    doc: &mut Document,
    frame: Frame,
    block: &Block,
    edit: &Edit,
    delta: [f32; 2],
    cancel: &AtomicBool,
) -> Result<(Vec<u8>, Vec<String>)> {
    let o = &block.object;
    let [left, _, right, _] = o.bounds;
    let (w, h) = frame.size();
    let em = edit.style.points.unwrap_or(o.size);
    require((1.0..=144.).contains(&em), "format_invalid_size")?;
    let x = left + delta[0];
    let mut y = o.matrix[5] + delta[1];
    let width = edit
        .width
        .unwrap_or((right - left + 0.3 * em).max(em * 5.))
        .min(w - x);
    require(
        x >= -0.1 && width >= em * 0.5 && width <= w + 0.1 && y <= h,
        "paragraph_bounds",
    )?;
    let mut ops = vec![Operation::new("q", vec![])];
    let [x0, y0] = frame.to_user([0., 0.]);
    let [dx, dy] = frame.delta_to_user([1., 0.]);
    let [ux, uy] = frame.delta_to_user([0., 1.]);
    ops.push(command("cm", &[dx, dy, ux, uy, x0, y0]));
    if let Some([l, b, r, t]) = edit.cover {
        require(
            l >= -1. && b >= -1. && r <= w + 1. && t <= h + 1. && l < r && b < t,
            "paragraph_bounds",
        )?;
        ops.extend([
            command("g", &[1.]),
            command("re", &[l, b, r - l, t - b]),
            command("f", &[]),
        ]);
    }
    let mut inserted = vec![];
    if !edit.text.trim().is_empty() {
        let token = edit.token;
        let fonts = system_fonts::choices(token.key, token.page, cancel)?;
        let font = edit
            .style
            .font
            .as_ref()
            .or_else(|| preferred_font(&o.font, &fonts).map(|i| &fonts[i].token))
            .ok_or_else(|| Error::new("format_invalid_font"))?;
        require(
            font.key == token.key && font.page == token.page && font.is_installed(),
            "format_stale_font",
        )?;
        let alphabet = edit
            .text
            .chars()
            .filter(|&c| c != '\n')
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<String>();
        let imported = system_fonts::embed(doc, font, &alphabet, cancel)?;
        let lines = wrap(&edit.text, width, |c| {
            imported.font.glyph_width(c).map(|v| v * em)
        })?;
        let leading = (o.matrix[3] / o.size).clamp(1.02, 1.6) * em;
        let rgb = edit.style.rgb.unwrap_or([o.fill[0], o.fill[1], o.fill[2]]);
        ops.extend([
            Paint::from_rgb8(rgb).operation(),
            command("BT", &[]),
            Operation::new("Tf", vec![Value::Name(imported.resource), Value::Real(em)]),
        ]);
        for line in lines {
            if !line.is_empty() {
                require(y >= 0. && y < h, "paragraph_bounds")?;
                ops.push(command("Tm", &[1., 0., 0., 1., x, y]));
                let bytes = imported.font.encode(&line, cancel)?;
                ops.push(Operation::new(
                    "Tj",
                    vec![Value::String(bytes, lopdf::StringFormat::Hexadecimal)],
                ));
                inserted.push(line);
            }
            y -= leading;
        }
        ops.push(command("ET", &[]));
    }
    ops.push(command("Q", &[]));
    Ok((encoded(ops)?, inserted))
}

fn verify(
    (before, after): (&[Object], &[Object]),
    removed: &BTreeSet<usize>,
    motion: Option<[f32; 2]>,
    patches: &Patches,
    added: &[String],
    flowing: bool,
    frame: Frame,
) -> Result<()> {
    // For the correction tool all original content streams remain byte-for-byte
    // unchanged. PDFium can infer different word breaks under the new overlay.
    let correction = removed.is_empty();
    let mut actual = after.iter();
    let compact = |s: &str| {
        normalize_hyphens(s)
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
    };
    for old in before {
        let changed = removed.contains(&old.index);
        let patch = patches.get(&old.index);
        if changed && (motion.is_none() || patch.is_some_and(|p| p.text.is_empty())) {
            continue;
        }
        let new = actual
            .next()
            .ok_or_else(|| Error::detail("paragraph_mapping", "missing"))?;
        let [dx, dy] = if changed {
            motion.unwrap_or_default()
        } else {
            [0., 0.]
        };
        let expected = patch.map_or(&old.text, |p| &p.text);
        let expected_fill = patch
            .and_then(|p| p.color)
            .map_or(old.fill, |[r, g, b]| [r, g, b, old.fill[3]]);
        let size = patch.and_then(|p| p.size).unwrap_or(old.size);
        let mut matrix = old.matrix;
        if let Some(p) = patch {
            matrix[0] *= p.scale;
            matrix[1] *= p.scale;
            let [x, y] = frame.to_display([old.matrix[4], old.matrix[5]]);
            let [nx, ny] = frame.to_display([new.matrix[4], new.matrix[5]]);
            let old_bounds = frame.rect_to_display(old.bounds);
            let bounds = frame.rect_to_display(new.bounds);
            require(
                bounds[2] - nx <= p.limit - x + 0.12
                    && bounds[0] - nx
                        >= old_bounds[0] - x - old.size * matrix[3].abs() * 0.22 - 0.2
                    && bounds[2] > bounds[0]
                    && (ny - y).is_finite(),
                "paragraph_fit",
            )?;
        }
        require(
            old.kind == new.kind
                && old.font == new.font
                && expected_fill == new.fill
                && old.embedded == new.embedded
                && (size - new.size).abs() < 0.0001
                && old.render_mode == new.render_mode
                && (old.kind != "Shading" || old.bounds == new.bounds)
                && (correction || compact(expected) == compact(&new.text))
                && matrix
                    .iter()
                    .zip(new.matrix)
                    .zip([0., 0., 0., 0., dx, dy])
                    .all(|((&v, n), d)| (v + d - n).abs() < 0.05),
            "paragraph_mapping",
        )
        .map_err(|_| {
            Error::detail(
                "paragraph_mapping",
                if old.kind != new.kind {
                    "kind"
                } else if old.font != new.font {
                    "font"
                } else if expected_fill != new.fill {
                    "color"
                } else if compact(expected) != compact(&new.text) {
                    "text"
                } else {
                    "position"
                },
            )
        })?;
        if changed {
            inside(new, frame)?;
        }
    }
    if correction {
        require(
            actual
                .next()
                .is_some_and(|o| o.kind == "Path" && o.fill == [255, 255, 255, 255]),
            "paragraph_output",
        )?;
    }
    for line in added {
        let new = actual
            .next()
            .ok_or_else(|| Error::new("paragraph_output"))?;
        require(
            new.kind == "Text" && (flowing || new.embedded) && compact(&new.text) == compact(line),
            "paragraph_output",
        )?;
        inside(new, frame)?;
    }
    require(actual.next().is_none(), "paragraph_mapping")
        .map_err(|_| Error::detail("paragraph_mapping", "extra"))
}
fn inside(o: &Object, frame: Frame) -> Result<()> {
    let (lim_x, lim_y) = frame.size();
    let [l, b, r, t] = frame.rect_to_display(o.bounds);
    require(
        l >= -0.8 && b >= -0.8 && r <= lim_x + 0.8 && t <= lim_y + 0.8,
        "paragraph_bounds",
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply(
    pdfium: &Pdfium,
    source: &[u8],
    doc: &mut Document,
    id: ObjectId,
    frame: Frame,
    objects: Vec<Object>,
    block: Block,
    edit: &Edit,
    cancel: &AtomicBool,
) -> Result<(Vec<u8>, Option<ProofLayout>)> {
    let plan = original::plan(&block, edit, &objects, frame)?;
    if let Some(mut patches) = plan {
        let result = original::encode(doc, id, &content(doc, id)?, &objects, &mut patches, cancel)
            .and_then(|_| {
                apply_pass(
                    pdfium,
                    source,
                    doc,
                    id,
                    frame,
                    &objects,
                    &block,
                    edit,
                    cancel,
                    true,
                    &mut patches,
                    false,
                    &Default::default(),
                )
            });
        match result {
            Err(e)
                if matches!(e.code, "paragraph_glyph" | "paragraph_fit")
                    && edit.text != edit.expected =>
            {
                checkpoint(cancel)?;
                *doc = pdf::load(source)?;
            }
            other => return other,
        }
    }
    apply_pass(
        pdfium,
        source,
        doc,
        id,
        frame,
        &objects,
        &block,
        edit,
        cancel,
        false,
        &mut Patches::new(),
        false,
        &Default::default(),
    )
}
#[allow(clippy::too_many_arguments)]
fn apply_pass(
    pdfium: &Pdfium,
    source: &[u8],
    doc: &mut Document,
    id: ObjectId,
    frame: Frame,
    objects: &[Object],
    block: &Block,
    edit: &Edit,
    cancel: &AtomicBool,
    preserve: bool,
    patches: &mut Patches,
    fitted: bool,
    shifts: &std::collections::BTreeMap<usize, [f32; 2]>,
) -> Result<(Vec<u8>, Option<ProofLayout>)> {
    let page = edit.token.page;
    let first_new = doc
        .max_id
        .checked_add(1)
        .ok_or_else(|| Error::new("too_many_pdf_objects"))?;
    require(first_new < u32::MAX - 100, "too_many_pdf_objects")?;
    let mut parts = content(doc, id)?;
    let delta = position::validate(edit.style.offset)?;

    let motion = preserve.then(|| frame.delta_to_user(delta));
    let original_page = doc
        .get_object(id)
        .map_err(|_| Error::new("invalid_page_reference"))?
        .clone();
    let mut flow = if !preserve && edit.cover.is_none() && edit.style.font.is_none() {
        Some(flow::paint(
            pdfium, source, doc, id, &parts, frame, objects, block, edit, delta, cancel,
        )?)
    } else {
        None
    };
    let selected = flow.as_ref().map_or_else(
        || block.members.iter().copied().collect::<BTreeSet<_>>(),
        |f| f.selected.clone(),
    );
    if edit.cover.is_none() {
        modify(
            doc, &mut parts, objects, &selected, patches, motion, shifts, cancel,
        )?;
    }
    let mut added = vec![];
    if motion.is_none() {
        let (ink, text) = if let Some(f) = &mut flow {
            (
                std::mem::take(&mut f.ink),
                f.drawn
                    .iter()
                    .map(|r| edit.text[r.range.clone()].to_owned())
                    .collect(),
            )
        } else {
            paint(doc, frame, block, edit, delta, cancel)?
        };
        added = text;
        parts.insert(0, stream(doc, b"q\n".to_vec()));
        parts.push(stream(doc, [b"\nQ\n".as_slice(), &ink].concat()));
    }
    let mut updated = doc
        .get_dictionary(id)
        .map_err(|_| Error::new("invalid_page_reference"))?
        .clone();
    updated.set("Contents", Value::Array(parts));
    // Append one page dictionary and private objects only. The original byte prefix
    // stays intact, including shared content streams, annotations and other pages.
    doc.objects.insert(id, original_page);
    let private = doc.objects.split_off(&(first_new, 0));
    let last = doc.max_id;
    doc.max_id = first_new - 1;
    checkpoint(cancel)?;
    let mut update = lopdf::IncrementalDocument::create_from(source.to_vec(), std::mem::take(doc));
    update.new_document.max_id = last;
    update.new_document.objects = private;
    update
        .new_document
        .objects
        .insert(id, Value::Dictionary(updated));
    let mut bytes = Vec::new();
    update
        .save_to(&mut bytes)
        .map_err(|_| Error::new("format_pdf_encode"))?;
    drop(update);
    require(
        bytes.starts_with(source) && bytes.len() <= crate::pdf_buffer_budget(),
        "candidate_bytes_limit",
    )?;
    let reopened = pdf::load(&bytes)?;
    require(
        crate::audit::annotation_page(&reopened, page)? == (id, frame),
        "paragraph_output",
    )?;
    drop(reopened);
    let after = native::catalog(pdfium, &bytes, page, cancel)?;
    // A following show can depend on the exact advance of the previous
    // show. Measure from a reopened PDF, independent of the font's metrics.
    if edit.cover.is_none() && shifts.is_empty() && (!preserve || !patches.is_empty()) {
        let mut corrections = std::collections::BTreeMap::new();
        let mut fit = false;
        for (old, new) in objects
            .iter()
            .filter(|o| {
                o.kind == "Text"
                    && if preserve {
                        patches.get(&o.index).is_none_or(|p| !p.text.is_empty())
                    } else {
                        !selected.contains(&o.index)
                    }
            })
            .collect::<Vec<_>>()
            .into_iter()
            .zip(after.iter().filter(|o| o.kind == "Text"))
        {
            let [dx, dy] = if selected.contains(&old.index) {
                motion.unwrap_or_default()
            } else {
                [0.; 2]
            };
            let d = [
                old.matrix[4] + dx - new.matrix[4],
                old.matrix[5] + dy - new.matrix[5],
            ];
            if !fitted && let Some(p) = patches.get_mut(&old.index) {
                let origin = frame.to_display([old.matrix[4], old.matrix[5]])[0];
                let right = frame.rect_to_display(new.bounds)[2]
                    - frame.to_display([new.matrix[4], new.matrix[5]])[0];
                if right > p.limit - origin + 0.1 {
                    p.scale = (p.limit - origin) / right;
                    require(
                        (0.88..1.).contains(&p.scale) && p.tz.is_finite(),
                        "paragraph_fit",
                    )?;
                    fit = true;
                }
            }
            if d[0].abs().max(d[1].abs()) > 0.04 {
                corrections.insert(old.index, d);
            }
        }
        if fit || !corrections.is_empty() {
            if fit {
                corrections.clear();
            }
            drop(bytes);
            let mut fresh = pdf::load(source)?;
            return apply_pass(
                pdfium,
                source,
                &mut fresh,
                id,
                frame,
                objects,
                block,
                edit,
                cancel,
                preserve,
                patches,
                true,
                &corrections,
            );
        }
    }
    verify(
        (objects, &after),
        &selected,
        motion,
        patches,
        &added,
        flow.is_some(),
        frame,
    )?;
    if let Some(f) = &flow {
        flow::verify(f, objects, &after, frame)?;
    }
    checkpoint(cancel)?;
    Ok((bytes, flow.map(|f| f.proof)))
}
