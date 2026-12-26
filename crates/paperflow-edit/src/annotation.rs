//! Standard PDF markup without regenerating page content or resources.
use crate::{Error, Result, audit, checkpoint, geometry::Frame, integrity, pdf, require};
use lopdf::{Dictionary, Document, Object, Stream, dictionary};
use std::sync::atomic::AtomicBool;

#[path = "drawing.rs"]
mod drawing;
pub(crate) use drawing::pick;
pub use drawing::{Kind, Style};
#[path = "stamp.rs"]
mod stamp;
pub use stamp::Stamp;
/// Normalized top-left rectangle of the page as displayed (cropped, rotated).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}
#[derive(Debug, Clone)]
pub struct ReplyTarget {
    /// Use Mark.point as the icon center, normalized from the page's top left.
    /// Otherwise find a free position near the parent annotation.
    pub manual_position: bool,
    pub index: usize,
    pub count: usize,
    pub highlight: bool,
    pub author: String,
    pub contents: String,
}

impl ReplyTarget {
    // Match the inspector's whitespace policy, but never accept truncated fields.
    pub(crate) fn matches(&self, author: &str, contents: &str) -> bool {
        valid_text(author, 1024, false)
            && valid_text(contents, 8192, true)
            && author.trim() == self.author
            && contents.replace('\r', " ").trim() == self.contents
    }
}

#[derive(Debug, Clone)]
pub struct Mark {
    pub style: Style,
    pub reply_to: Option<ReplyTarget>,
    pub page: u32,
    /// Highlight when nonempty; otherwise a note at `point`.
    pub rects: Vec<Rect>,
    pub point: (f32, f32),
    pub author: String,
    pub contents: String,
    pub rgb: [u8; 3],
}
fn text(value: &str) -> Object {
    let bytes = [0xfe, 0xff]
        .into_iter()
        .chain(value.encode_utf16().flat_map(u16::to_be_bytes))
        .collect();
    Object::String(bytes, lopdf::StringFormat::Hexadecimal)
}
fn nums(values: impl IntoIterator<Item = f32>) -> Object {
    Object::Array(values.into_iter().map(Object::Real).collect())
}
fn valid_text(value: &str, max: usize, multiline: bool) -> bool {
    value.len() <= max
        && value
            .chars()
            .all(|c| !c.is_control() || (multiline && matches!(c, '\n' | '\r' | '\t')))
}
fn validate(mark: &Mark) -> Result<()> {
    mark.style
        .validate(!mark.rects.is_empty(), mark.reply_to.is_some())?;
    if mark.reply_to.is_some() {
        require(
            mark.rects.is_empty() && !mark.contents.trim().is_empty(),
            "reply_invalid",
        )?;
    }
    require(
        valid_text(&mark.author, 1024, false) && valid_text(&mark.contents, 8192, true),
        "annotation_text_limit",
    )?;
    require(
        mark.rects.len() <= 256
            && (mark.style.kind.drawing()
                || !mark.rects.is_empty()
                || !mark.contents.trim().is_empty()),
        "annotation_geometry",
    )?;
    require(
        [mark.point.0, mark.point.1]
            .iter()
            .all(|v| v.is_finite() && (0.0..=1.0).contains(v)),
        "annotation_geometry",
    )?;
    for r in &mark.rects {
        require(
            [r.x, r.y, r.width, r.height].iter().all(|v| v.is_finite())
                && r.x >= 0.0
                && r.y >= 0.0
                && r.width > 0.0
                && r.height > 0.0
                && r.x + r.width <= 1.00001
                && r.y + r.height <= 1.00001,
            "annotation_geometry",
        )?;
    }
    Ok(())
}
fn appearance(
    doc: &mut Document,
    bounds: [f32; 4],
    rgb: [u8; 3],
    rects: &[[f32; 4]],
    alpha: f32,
) -> Object {
    let [l, b, r, t] = bounds;
    let [red, green, blue] = rgb.map(|c| f32::from(c) / 255.0);
    let mut paint = format!("q /GS gs {red} {green} {blue} rg\n");
    for [x, y, x2, y2] in rects {
        paint.push_str(&format!("{} {} {} {} re f\n", x - l, y - b, x2 - x, y2 - y));
    }
    paint.push_str("Q\n");
    let resources = dictionary! {"ExtGState"=>dictionary!{"GS"=>dictionary!{"Type"=>"ExtGState","ca"=>alpha,"CA"=>alpha,"BM"=>"Multiply"}}};
    let stream = Stream::new(
        dictionary! {"Type"=>"XObject","Subtype"=>"Form","FormType"=>1,"BBox"=>nums([0.0,0.0,r-l,t-b]),"Resources"=>resources},
        paint.into_bytes(),
    );
    Object::Reference(doc.add_object(stream))
}
/// Highlight/underline geometry computed in the display frame.
fn markup_appearance(
    doc: &mut Document,
    frame: Frame,
    bounds: [f32; 4],
    rgb: [u8; 3],
    rects: &[[f32; 4]],
    alpha: f32,
) -> Object {
    let rects: Vec<_> = rects.iter().map(|&r| frame.rect_to_user(r)).collect();
    appearance(doc, frame.rect_to_user(bounds), rgb, &rects, alpha)
}
fn note_appearance(doc: &mut Document, rgb: [u8; 3], frame: Frame) -> Object {
    let [r, g, b] = rgb.map(|c| f32::from(c) / 255.0);
    // Viewers may ignore /C for their built-in Comment icon. An explicit,
    // font-free appearance makes the persisted color visible in both engines.
    let paint = format!(
        "q {r} {g} {b} rg 0.12 0.16 0.2 RG 0.8 w\n1 5 m 1 19 l 19 19 l 19 5 l 8 5 l 4 1 l 4 5 l h B\n4 15 m 16 15 l 4 11 m 14 11 l S Q\n"
    );
    let mut fields = dictionary! {"Type"=>"XObject","Subtype"=>"Form","FormType"=>1,"BBox"=>nums([0.0,0.0,20.0,20.0]),"Resources"=>Dictionary::new()};
    if let Some(matrix) = frame.matrix() {
        fields.set("Matrix", matrix);
    }
    Object::Reference(doc.add_object(Stream::new(fields, paint.into_bytes())))
}
fn reply_bounds(
    doc: &Document,
    page: lopdf::ObjectId,
    entries: &[Object],
    target: &ReplyTarget,
    mark: &Mark,
    frame: Frame,
    cancel: &AtomicBool,
) -> Result<[f32; 4]> {
    require(
        target.count == entries.len() && target.index < entries.len(),
        "annotation_stale_selection",
    )?;
    // Keep the new child inside the page reader's record limit.
    require(entries.len() < 256, "reply_limit")?;
    let parent = &entries[target.index];
    let id = parent
        .as_reference()
        .map_err(|_| Error::new("reply_invalid"))?;
    require(
        matches!(doc.objects.get(&id), Some(Object::Dictionary(_)))
            && entries.iter().filter(|v| *v == parent).count() == 1,
        "reply_invalid",
    )?;
    let d = pdf::dict(doc, parent)?;
    let kind: &[u8] = if target.highlight {
        b"Highlight"
    } else {
        b"Text"
    };
    require(
        pdf::is_name(d.get(b"Subtype").ok(), kind)
            && target.matches(&strings(doc, d, b"T")?, &strings(doc, d, b"Contents")?),
        "annotation_stale_selection",
    )?;
    let flags = pdf::opt(doc, d, b"F")?
        .map(|v| pdf::integer(v, 1023))
        .transpose()?
        .unwrap_or(0);
    require(
        flags & (1 | 2 | 32 | 64 | 128 | 256 | 512) == 0,
        "reply_locked",
    )?;
    require(
        ![
            b"Parent".as_slice(),
            b"OC",
            b"AA",
            b"A",
            b"State",
            b"StateModel",
        ]
        .iter()
        .any(|k| d.has(k))
            && (!d.has(b"P") || d.get(b"P").ok() == Some(&Object::Reference(page))),
        "reply_invalid",
    )?;
    // The chosen annotation must belong to this page alone. A group
    // member pointing at the selected object is not a discussion either.
    let mut remaining = 8192usize - 1; // Reserve a slot for the new reply.
    for other in pdf::pages(doc)? {
        checkpoint(cancel)?;
        let p = doc
            .get_dictionary(other)
            .map_err(|_| Error::new("invalid_page_reference"))?;
        if let Some(array) = pdf::opt(doc, p, b"Annots")? {
            let notes = pdf::array(array)?;
            require(
                notes.len() <= 4096 && notes.len() <= remaining,
                "reply_limit",
            )?;
            remaining -= notes.len();
            for entry in notes {
                if other != page {
                    require(entry != parent, "reply_invalid")?;
                }
                let Ok(note) = pdf::dict(doc, entry) else {
                    continue;
                };
                if note.get(b"IRT").ok() == Some(parent) {
                    require(
                        other == page
                            && (!note.has(b"RT") || pdf::is_name(note.get(b"RT").ok(), b"R")),
                        "reply_invalid",
                    )?;
                    require(
                        strings(doc, note, b"T")?.trim() != mark.author.trim()
                            || strings(doc, note, b"Contents")?
                                .replace("\r\n", "\n")
                                .trim()
                                != mark.contents.replace("\r\n", "\n").trim(),
                        "reply_duplicate",
                    )?;
                }
            }
        }
    }
    let mut occupied = Vec::with_capacity(entries.len());
    for entry in entries {
        checkpoint(cancel)?;
        let b: [f32; 4] = array_numbers(doc, pdf::dict(doc, entry)?, b"Rect", 4)?
            .try_into()
            .map_err(|_| Error::new("reply_position"))?;
        require(
            b.iter().all(|n| n.is_finite()) && b[0] <= b[2] && b[1] <= b[3],
            "reply_position",
        )?;
        occupied.push(frame.rect_to_display(b));
    }
    let [l, b, r, t] = occupied[target.index];
    let (w, h) = frame.size();
    require(
        l >= 0. && b >= 0. && l < r && b < t && r <= w && t <= h,
        "reply_position",
    )?;
    // Both placement modes reserve a two-point clearance around all annotations.
    let available = |x: f32, y: f32| {
        x >= 0.
            && y >= 0.
            && x + 20. <= w
            && y + 20. <= h
            && occupied
                .iter()
                .all(|[a, b, c, d]| x + 22. <= *a || x >= c + 2. || y + 22. <= *b || y >= d + 2.)
    };
    if target.manual_position {
        let x = mark.point.0 * w - 10.;
        let y = h - mark.point.1 * h - 10.;
        require(available(x, y), "reply_position")?;
        return Ok([x, y, x + 20., y + 20.]);
    }
    for step in 0..5 {
        let gap = 4. + 24. * step as f32;
        for (x, y) in [
            (r + gap, t - 20.),
            (l - gap - 20., t - 20.),
            (l, b - gap - 20.),
            (l, t + gap),
        ] {
            if available(x, y) {
                return Ok([x, y, x + 20., y + 20.]);
            }
        }
    }
    Err(Error::new("reply_position"))
}

pub(crate) fn rewrite(source: &[u8], mark: &Mark, cancel: &AtomicBool) -> Result<Vec<u8>> {
    validate(mark)?;
    checkpoint(cancel)?;
    let before = pdf::load(source)?;
    let mut doc = before.clone();
    let (id, frame) = audit::annotation_page(&doc, mark.page)?;
    let (w, h) = frame.size();
    let old = doc
        .get_dictionary(id)
        .map_err(|_| Error::new("invalid_page_reference"))?
        .get(b"Annots")
        .ok()
        .cloned();
    let mut annots = old
        .as_ref()
        .map(|v| {
            pdf::resolve(&doc, v)
                .and_then(pdf::array)
                .map(<[Object]>::to_vec)
        })
        .transpose()?
        .unwrap_or_default();
    require(annots.len() < 4096, "annotation_count_limit")?;
    let mut dict = Dictionary::new();
    dict.set("Type", "Annot");
    dict.set("P", id);
    dict.set("F", 4);
    dict.set("T", text(&mark.author));
    dict.set("Contents", text(&mark.contents));
    dict.set("C", nums(mark.rgb.map(|n| f32::from(n) / 255.0)));
    if let Some(stamp) = &mark.style.stamp {
        stamp.draw(&mut doc, &mut dict, frame)?;
    } else if mark.style.kind.drawing() {
        drawing::draw(&mut doc, &mut dict, mark, frame)?;
    } else if mark.rects.is_empty() {
        let l = (mark.point.0 * w).min((w - 20.0).max(0.0));
        let b = ((1.0 - mark.point.1) * h - 20.0).clamp(0.0, (h - 20.0).max(0.0));
        dict.set("Subtype", "Text");
        dict.set("Name", "Comment");
        dict.set("Open", false);
        let bounds = if let Some(target) = &mark.reply_to {
            let bounds = reply_bounds(&doc, id, &annots, target, mark, frame, cancel)?;
            dict.set("IRT", annots[target.index].clone());
            dict.set("RT", "R");
            bounds
        } else {
            [l, b, (l + 20.0).min(w), (b + 20.0).min(h)]
        };
        dict.set("Rect", nums(frame.rect_to_user(bounds)));
        let ap = note_appearance(&mut doc, mark.rgb, frame);
        dict.set("AP", dictionary! {"N"=>ap});
    } else {
        let rects: Vec<_> = mark
            .rects
            .iter()
            .map(|r| {
                [
                    r.x * w,
                    (1.0 - r.y - r.height).max(0.0) * h,
                    (r.x + r.width).min(1.0) * w,
                    (1.0 - r.y) * h,
                ]
            })
            .collect();
        let bounds = rects
            .iter()
            .fold([f32::MAX, f32::MAX, f32::MIN, f32::MIN], |a, r| {
                [
                    a[0].min(r[0]),
                    a[1].min(r[1]),
                    a[2].max(r[2]),
                    a[3].max(r[3]),
                ]
            });
        // Corner order follows the reading direction on the displayed page.
        let quads: Vec<f32> = rects
            .iter()
            .flat_map(|&[l, b, r, t]| [[l, t], [r, t], [l, b], [r, b]])
            .flat_map(|p| frame.to_user(p))
            .collect();
        let name = mark.style.kind.name(true);
        let alpha = if mark.style.kind == Kind::Standard {
            0.3
        } else {
            1.0
        };
        let ap = if mark.style.kind == Kind::Standard {
            markup_appearance(&mut doc, frame, bounds, mark.rgb, &rects, alpha)
        } else {
            let lines: Vec<_> = rects
                .iter()
                .map(|&[l, b, r, t]| {
                    let (y, width) = drawing::stripe(name.as_bytes(), b, t);
                    [l, y - width / 2., r, y + width / 2.]
                })
                .collect();
            markup_appearance(&mut doc, frame, bounds, mark.rgb, &lines, alpha)
        };
        dict.set("Subtype", name);
        dict.set("Rect", nums(frame.rect_to_user(bounds)));
        dict.set("QuadPoints", nums(quads));
        dict.set("CA", alpha);
        dict.set("AP", dictionary! {"N"=>ap});
    }
    let added = doc.add_object(dict.clone());
    annots.push(Object::Reference(added));
    doc.get_dictionary_mut(id)
        .map_err(|_| Error::new("invalid_page_reference"))?
        .set("Annots", annots.clone());
    let mut output = Vec::new();
    doc.save_to(&mut output)
        .map_err(|e| Error::detail("annotation_encode", e))?;
    require(
        output.len() <= crate::pdf_buffer_budget(),
        "candidate_bytes_limit",
    )?;
    checkpoint(cancel)?;
    let mut after = pdf::load(&output)?;
    require(
        after.get_dictionary(added).ok() == Some(&dict),
        "annotation_output_mismatch",
    )?;
    if let Some(ap) = pdf::opt(&doc, &dict, b"AP")? {
        let wanted = pdf::get(&doc, pdf::dict(&doc, ap)?, b"N")?;
        let actual = pdf::get(
            &after,
            pdf::dict(
                &after,
                pdf::get(
                    &after,
                    after
                        .get_dictionary(added)
                        .map_err(|_| Error::new("annotation_output_mismatch"))?,
                    b"AP",
                )?,
            )?,
            b"N",
        )?;
        require(wanted == actual, "annotation_output_mismatch")?;
    }
    let actual = pdf::array(pdf::get(
        &after,
        after
            .get_dictionary(id)
            .map_err(|_| Error::new("invalid_page_reference"))?,
        b"Annots",
    )?)?;
    require(actual == annots, "annotation_output_mismatch")?;
    if let Some(target) = &mark.reply_to {
        use crate::replies::{Index, Relation};
        // Check the serialized graph through the same bounded resolver as
        // the reader. Cycles, groups and unreachable parents cannot pass.
        require(output.len() <= crate::pdf_buffer_budget(), "reply_limit")?;
        let index = Index::from_document(&after).ok_or_else(|| Error::new("reply_invalid"))?;
        require(
            index.relation((mark.page - 1) as usize, actual.len(), actual.len() - 1)
                == Relation::Reply(target.index),
            "reply_invalid",
        )?;
    }
    // Remove only the proven addition, then compare the entire original graph
    // including page streams, existing annotations, metadata and catalog.
    let page = after
        .get_dictionary_mut(id)
        .map_err(|_| Error::new("invalid_page_reference"))?;
    if let Some(old) = old {
        page.set("Annots", old);
    } else {
        page.remove(b"Annots");
    }
    require(
        integrity::snapshot(&before, 0, cancel)? == integrity::snapshot(&after, 0, cancel)?,
        "annotation_original_changed",
    )?;
    integrity::all_resources_unchanged(&before, &after, cancel)?;
    Ok(output)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Token {
    pub key: crate::session::Key,
    pub page: u32,
    pub index: usize,
    pub fingerprint: [u8; 32],
}
#[derive(Debug, Clone)]
pub struct Entry {
    pub token: Token,
    pub mark: Mark,
    pub bounds: [f32; 4],
    /// None means preserve a non-RGB or absent source color.
    pub color: Option<[u8; 3]>,
}
#[derive(Debug, Clone)]
pub struct Change {
    pub token: Token,
    pub author: String,
    pub contents: String,
    /// None preserves both the exact original color and appearance.
    pub rgb: Option<[u8; 3]>,
    /// Relative PDF points, positive X right and positive Y up; None is zero.
    pub offset: Option<[f32; 2]>,
}
fn strings(doc: &Document, d: &Dictionary, key: &[u8]) -> Result<String> {
    pdf::opt(doc, d, key)?
        .map(lopdf::decode_text_string)
        .transpose()
        .map(|s| s.unwrap_or_default())
        .map_err(|_| Error::new("annotation_text_encoding"))
}
fn array_numbers(doc: &Document, d: &Dictionary, key: &[u8], max: usize) -> Result<Vec<f32>> {
    let a = pdf::array(pdf::get(doc, d, key)?)?;
    require(a.len() <= max, "annotation_geometry")?;
    a.iter()
        .map(|v| pdf::resolve(doc, v).and_then(pdf::number).map(|n| n as f32))
        .collect()
}
pub(crate) fn entry(
    source: &[u8],
    key: crate::session::Key,
    page: u32,
    index: usize,
    cancel: &AtomicBool,
) -> Result<Entry> {
    checkpoint(cancel)?;
    let doc = pdf::load(source)?;
    let (id, frame) = audit::annotation_page(&doc, page)?;
    let annots = pdf::array(pdf::get(
        &doc,
        doc.get_dictionary(id)
            .map_err(|_| Error::new("invalid_page_reference"))?,
        b"Annots",
    )?)?;
    require(
        annots.len() <= 4096 && index < annots.len(),
        "annotation_stale_selection",
    )?;
    let d = pdf::dict(&doc, &annots[index])?;
    let kind = match d
        .get(b"Subtype")
        .and_then(Object::as_name)
        .unwrap_or_default()
    {
        b"Text" | b"Highlight" => Kind::Standard,
        b"Underline" => Kind::Underline,
        b"StrikeOut" => Kind::StrikeOut,
        b"Ink" => Kind::Ink,
        b"Line" => Kind::Line,
        b"Square" => Kind::Square,
        b"Circle" => Kind::Circle,
        b"Stamp" if pdf::is_name(d.get(b"Name").ok(), b"DigammaSignature") => Kind::Stamp,
        _ => return Err(Error::new("annotation_type_unsupported")),
    };
    let highlight = matches!(kind, Kind::Underline | Kind::StrikeOut)
        || pdf::is_name(d.get(b"Subtype").ok(), b"Highlight");
    for k in [
        b"Popup".as_slice(),
        b"IRT",
        b"Parent",
        b"StructParent",
        b"OC",
        b"RC",
        b"AS",
        b"A",
        b"AA",
    ] {
        require(!d.has(k), "annotation_linked_unsupported")?;
    }
    let flags = pdf::opt(&doc, d, b"F")?
        .map(|v| pdf::integer(v, 1023))
        .transpose()?
        .unwrap_or(0);
    require(
        flags & (1 | 2 | 32 | 64 | 128 | 256 | 512) == 0,
        "annotation_locked",
    )?;
    let (w, h) = frame.size();
    let b = array_numbers(&doc, d, b"Rect", 4)?;
    require(b.len() == 4, "annotation_geometry")?;
    let bounds: [f32; 4] = b.try_into().unwrap();
    require(
        bounds.iter().all(|n| n.is_finite()) && bounds[2] > bounds[0] && bounds[3] > bounds[1],
        "annotation_geometry",
    )?;
    let shown = frame.rect_to_display(bounds);
    require(inside(shown, w, h), "annotation_geometry")?;
    let mut rects = Vec::new();
    if highlight {
        let q = array_numbers(&doc, d, b"QuadPoints", 2048)?;
        require(!q.is_empty() && q.len() % 8 == 0, "annotation_geometry")?;
        for q in q.as_chunks::<8>().0 {
            checkpoint(cancel)?;
            let q = quad_to_display(frame, q);
            let [l, t, r, t2, l2, b, r2, b2] = q;
            require(
                q.iter().all(|v| v.is_finite())
                    && (t - t2).abs() < 0.01
                    && (l - l2).abs() < 0.01
                    && (r - r2).abs() < 0.01
                    && (b - b2).abs() < 0.01
                    && r > l
                    && t > b
                    && l >= shown[0] - 0.05
                    && b >= shown[1] - 0.05
                    && r <= shown[2] + 0.05
                    && t <= shown[3] + 0.05,
                "annotation_geometry",
            )?;
            rects.push(Rect {
                x: l / w,
                y: (h - t) / h,
                width: (r - l) / w,
                height: (t - b) / h,
            });
        }
    }
    let author = strings(&doc, d, b"T")?;
    let contents = strings(&doc, d, b"Contents")?;
    require(
        valid_text(&author, 1024, false) && valid_text(&contents, 8192, true),
        "annotation_text_limit",
    )?;
    let color = pdf::opt(&doc, d, b"C")?
        .and_then(|v| pdf::array(v).ok())
        .filter(|a| a.len() == 3)
        .and_then(|a| {
            let c = a.iter().map(pdf::number).collect::<Result<Vec<_>>>().ok()?;
            c.iter()
                .all(|n| (0.0..=1.0).contains(n))
                .then(|| [c[0], c[1], c[2]].map(|n| (n * 255.0).round() as u8))
        });
    let fingerprint = crate::digest(format!("{:?}:{d:?}", annots[index]).as_bytes());
    Ok(Entry {
        token: Token {
            key,
            page,
            index,
            fingerprint,
        },
        mark: Mark {
            style: Style {
                kind,
                ..Default::default()
            },
            reply_to: None,
            page,
            rects,
            point: (shown[0] / w, (h - shown[3]) / h),
            author,
            contents,
            rgb: color.unwrap_or([128; 3]),
        },
        bounds,
        color,
    })
}
/// Display-frame rectangle within the page, allowing float conversion error.
fn inside([l, b, r, t]: [f32; 4], w: f32, h: f32) -> bool {
    l >= -0.001 && b >= -0.001 && r <= w + 0.001 && t <= h + 0.001 && r > l && t > b
}
fn quad_to_display(frame: Frame, q: &[f32; 8]) -> [f32; 8] {
    let mut out = [0.0; 8];
    for (to, &from) in out
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip(q.as_chunks::<2>().0)
    {
        *to = frame.to_display(from);
    }
    out
}
fn normal_appearance(doc: &Document, d: &Dictionary) -> Result<bool> {
    let Some(ap) = pdf::opt(doc, d, b"AP")? else {
        return Ok(false);
    };
    let ap = pdf::dict(doc, ap)?;
    let normal = pdf::get(doc, ap, b"N")?
        .as_stream()
        .map_err(|_| Error::new("annotation_geometry"))?;
    require(
        pdf::is_name(normal.dict.get(b"Subtype").ok(), b"Form"),
        "annotation_geometry",
    )?;
    let b = array_numbers(doc, &normal.dict, b"BBox", 4)?;
    require(
        b.len() == 4
            && b.iter().all(|n| n.is_finite() && n.abs() <= 1_000_000.0)
            && b[2] > b[0]
            && b[3] > b[1],
        "annotation_geometry",
    )?;
    if normal.dict.has(b"Matrix") {
        let m = array_numbers(doc, &normal.dict, b"Matrix", 6)?;
        require(
            m.len() == 6
                && m.iter().all(|n| n.is_finite() && n.abs() <= 1_000_000.0)
                && (f64::from(m[0]) * f64::from(m[3]) - f64::from(m[1]) * f64::from(m[2])).abs()
                    > 1e-8,
            "annotation_geometry",
        )?;
    }
    Ok(true)
}
pub(crate) fn update(source: &[u8], change: &Change, cancel: &AtomicBool) -> Result<Vec<u8>> {
    let token = change.token;
    let e = entry(source, token.key, token.page, token.index, cancel)?;
    require(e.token == token, "annotation_stale_selection")?;
    require(
        e.mark.style.kind == Kind::Standard,
        "annotation_type_unsupported",
    )?;
    require(
        valid_text(&change.author, 1024, false) && valid_text(&change.contents, 8192, true),
        "annotation_text_limit",
    )?;
    let color_changed = change.rgb.is_some_and(|c| e.color != Some(c));
    let offset = change.offset.unwrap_or([0.0; 2]);
    require(
        offset.iter().all(|n| n.is_finite() && n.abs() <= 10000.0),
        "annotation_invalid_position",
    )?;
    let moving = offset != [0.0; 2];
    require(
        change.author != e.mark.author
            || change.contents != e.mark.contents
            || color_changed
            || moving,
        "no_change",
    )?;
    let before = pdf::load(source)?;
    let mut doc = before.clone();
    let (id, frame) = audit::annotation_page(&doc, token.page)?;
    let original = doc
        .get_dictionary(id)
        .map_err(|_| Error::new("invalid_page_reference"))?
        .get(b"Annots")
        .map_err(|_| Error::new("annotation_stale_selection"))?
        .clone();
    let mut annots = pdf::array(pdf::resolve(&doc, &original)?)?.to_vec();
    let mut d = pdf::dict(&doc, &annots[token.index])?.clone();
    if change.author != e.mark.author {
        d.set("T", text(&change.author));
    }
    if change.contents != e.mark.contents {
        d.set("Contents", text(&change.contents));
    }
    let mut bounds = e.bounds;
    // Replacing a parent dictionary also detaches existing replies.
    require_unlinked(&doc, &annots[token.index], cancel)?;
    if moving {
        let has_appearance =
            normal_appearance(&doc, &d).map_err(|_| Error::new("annotation_geometry"))?;
        let (w, h) = frame.size();
        // The offset follows the displayed page.
        let [dx, dy] = frame.delta_to_user(offset);
        bounds = [
            bounds[0] + dx,
            bounds[1] + dy,
            bounds[2] + dx,
            bounds[3] + dy,
        ];
        let shown = frame.rect_to_display(bounds);
        require(
            bounds.iter().all(|n| n.is_finite()) && inside(shown, w, h),
            "annotation_position_outside_page",
        )?;
        require(bounds != e.bounds, "annotation_invalid_position")?;
        if !has_appearance && !color_changed && !e.mark.rects.is_empty() {
            // Generated Highlight caps differ by viewer and can extend beyond
            // Rect. Keep half the largest quad height clear at page edges.
            let margin = e
                .mark
                .rects
                .iter()
                .map(|r| r.height * h * 0.5)
                .fold(0.0_f32, f32::max);
            require(
                shown[0] >= margin
                    && shown[1] >= margin
                    && shown[2] <= w - margin
                    && shown[3] <= h - margin,
                "annotation_position_outside_page",
            )?;
        }
        d.set("Rect", nums(bounds));
        if d.has(b"P") {
            d.set("P", id);
        }
        if !e.mark.rects.is_empty() {
            let q = array_numbers(&doc, &d, b"QuadPoints", 2048)?;
            let mut moved = Vec::with_capacity(q.len());
            for p in q.as_chunks::<2>().0 {
                let n = [p[0] + dx, p[1] + dy];
                let [x, y] = frame.to_display(n);
                require(
                    inside([x - 0.001, y - 0.001, x, y], w, h),
                    "annotation_position_outside_page",
                )?;
                moved.extend(n);
            }
            d.set("QuadPoints", nums(moved));
        }
    }
    if color_changed {
        let rgb = change.rgb.unwrap();
        d.set("C", nums(rgb.map(|n| f32::from(n) / 255.0)));
        let ap = if e.mark.rects.is_empty() {
            d.set("Name", "Comment");
            note_appearance(&mut doc, rgb, frame)
        } else {
            let alpha = pdf::opt(&doc, &d, b"CA")?
                .map(pdf::number)
                .transpose()?
                .unwrap_or(1.0) as f32;
            require(
                alpha.is_finite() && (0.0..=1.0).contains(&alpha),
                "annotation_geometry",
            )?;
            let q = array_numbers(&doc, &d, b"QuadPoints", 2048)?;
            let rects: Vec<_> = q
                .as_chunks::<8>()
                .0
                .iter()
                .map(|q| {
                    let q = quad_to_display(frame, q);
                    [q[0], q[5], q[2], q[1]]
                })
                .collect();
            markup_appearance(
                &mut doc,
                frame,
                frame.rect_to_display(bounds),
                rgb,
                &rects,
                alpha,
            )
        };
        d.set("AP", dictionary! {"N"=>ap});
    }
    let new_id = doc.add_object(d.clone());
    annots[token.index] = Object::Reference(new_id);
    doc.get_dictionary_mut(id)
        .map_err(|_| Error::new("invalid_page_reference"))?
        .set("Annots", annots.clone());
    let mut output = Vec::new();
    doc.save_to(&mut output)
        .map_err(|e| Error::detail("annotation_encode", e))?;
    require(
        output.len() <= crate::pdf_buffer_budget(),
        "candidate_bytes_limit",
    )?;
    checkpoint(cancel)?;
    let mut after = pdf::load(&output)?;
    require(
        after.get_dictionary(new_id).ok() == Some(&d),
        "annotation_output_mismatch",
    )?;
    if color_changed {
        let ap = pdf::dict(&doc, pdf::get(&doc, &d, b"AP")?)?
            .get(b"N")
            .and_then(Object::as_reference)
            .map_err(|_| Error::new("annotation_output_mismatch"))?;
        require(
            doc.get_object(ap).ok() == after.get_object(ap).ok(),
            "annotation_output_mismatch",
        )?;
    }
    require(
        pdf::array(pdf::get(
            &after,
            after.get_dictionary(id).unwrap(),
            b"Annots",
        )?)? == annots,
        "annotation_output_mismatch",
    )?;
    // Restore only the selected page's Annots reference. The old object and
    // shared appearances remain intact, preserving every other graph edge.
    after
        .get_dictionary_mut(id)
        .unwrap()
        .set("Annots", original);
    require(
        integrity::snapshot(&before, 0, cancel)? == integrity::snapshot(&after, 0, cancel)?,
        "annotation_original_changed",
    )?;
    integrity::all_resources_unchanged(&before, &after, cancel)?;
    Ok(output)
}

// Reverse links can live on another page or in a nested direct dictionary.
// Inspect raw objects once, without following references or decoding streams.
fn unlinked(
    doc: &Document,
    value: &Object,
    target: lopdf::ObjectId,
    depth: usize,
    visits: &mut usize,
    cancel: &AtomicBool,
) -> Result<()> {
    checkpoint(cancel)?;
    *visits += 1;
    if depth > integrity::MAX_DIRECT_DEPTH {
        return Err(integrity::exceeded("direct nesting depth", "reverse links"));
    }
    if *visits > integrity::MAX_VALUES {
        return Err(integrity::exceeded("direct value count", "reverse links"));
    }
    let dict = match value {
        Object::Dictionary(d) => Some(d),
        Object::Stream(s) => Some(&s.dict),
        _ => None,
    };
    if let Some(d) = dict {
        for (k, v) in d {
            if [b"Popup".as_slice(), b"IRT", b"Parent", b"Obj"].contains(&k.as_slice()) {
                let mut value = v;
                let mut depth = 0;
                while let Object::Reference(id) = value {
                    require(*id != target, "annotation_linked_unsupported")?;
                    depth += 1;
                    if depth > integrity::MAX_DIRECT_DEPTH {
                        return Err(integrity::exceeded(
                            "reference alias chain",
                            "reverse links",
                        ));
                    }
                    value = doc
                        .objects
                        .get(id)
                        .ok_or_else(|| Error::new("invalid_object_reference"))?;
                }
            }
            unlinked(doc, v, target, depth + 1, visits, cancel)?;
        }
    } else if let Object::Array(a) = value {
        for v in a {
            unlinked(doc, v, target, depth + 1, visits, cancel)?;
        }
    }
    Ok(())
}
fn require_unlinked(doc: &Document, annotation: &Object, cancel: &AtomicBool) -> Result<()> {
    let target = doc
        .dereference(annotation)
        .map_err(|_| Error::new("invalid_object_reference"))?
        .0;
    if let Some(target) = target {
        let mut visits = 0;
        for value in doc.objects.values() {
            unlinked(doc, value, target, 0, &mut visits, cancel)?;
        }
    }
    Ok(())
}
pub(crate) fn remove(source: &[u8], token: Token, cancel: &AtomicBool) -> Result<Vec<u8>> {
    let e = entry(source, token.key, token.page, token.index, cancel)?;
    require(e.token == token, "annotation_stale_selection")?;
    let before = pdf::load(source)?;
    let mut doc = before.clone();
    let (id, _) = audit::annotation_page(&doc, token.page)?;
    let original = doc
        .get_dictionary(id)
        .map_err(|_| Error::new("invalid_page_reference"))?
        .get(b"Annots")
        .map_err(|_| Error::new("annotation_stale_selection"))?
        .clone();
    let mut annots = pdf::array(pdf::resolve(&doc, &original)?)?.to_vec();
    require_unlinked(&doc, &annots[token.index], cancel)?;
    // Detach only this occurrence. Keep old objects and shared Annots arrays
    // intact: another page may still reference the same annotation or AP.
    annots.remove(token.index);
    doc.get_dictionary_mut(id)
        .unwrap()
        .set("Annots", annots.clone());
    let mut output = Vec::new();
    doc.save_to(&mut output)
        .map_err(|e| Error::detail("annotation_encode", e))?;
    require(
        output.len() <= crate::pdf_buffer_budget(),
        "candidate_bytes_limit",
    )?;
    checkpoint(cancel)?;
    let mut after = pdf::load(&output)?;
    require(
        pdf::array(pdf::get(
            &after,
            after.get_dictionary(id).unwrap(),
            b"Annots",
        )?)? == annots,
        "annotation_output_mismatch",
    )?;
    after
        .get_dictionary_mut(id)
        .unwrap()
        .set("Annots", original);
    require(
        integrity::snapshot(&before, 0, cancel)? == integrity::snapshot(&after, 0, cancel)?,
        "annotation_original_changed",
    )?;
    integrity::all_resources_unchanged(&before, &after, cancel)?;
    Ok(output)
}
