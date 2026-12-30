//! Strict, owner-independent audit of the qualified PDF profile. No native handles.
use crate::{Error, Result, checkpoint, font::Font, paint::Paint, pdf, require, supported_text};
use lopdf::{Dictionary, Document, Object, ObjectId, content::Operation};
use std::{
    collections::BTreeMap,
    sync::{Arc, atomic::AtomicBool},
};

pub const IDENTITY: [f64; 6] = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
#[derive(Debug, Clone)]
pub struct Run {
    pub text: String,
    pub font_name: String,
    pub matrix: [f64; 6],
    pub size: f64,
    pub operation: usize,
    pub font_program_hash: [u8; 32],
    pub cmap_hash: [u8; 32],
    pub fill: Paint,
    pub stroke: Paint,
    pub(crate) font: Arc<Font>,
    pub(crate) resource: Arc<[u8]>,
}
#[derive(Debug, Clone)]
pub struct Audit {
    pub page: u32,
    pub target: Run,
    pub runs: Vec<Run>,
}
#[derive(Clone)]
struct State {
    font: Arc<[u8]>,
    size: f64,
    char_space: f64,
    word_space: f64,
    scale: f64,
    leading: f64,
    mode: f64,
    rise: f64,
    translation: [f64; 2],
    fill: Paint,
    stroke: Paint,
}
impl Default for State {
    fn default() -> Self {
        Self {
            font: Arc::from([]),
            size: 0.0,
            char_space: 0.0,
            word_space: 0.0,
            scale: 100.0,
            leading: 0.0,
            mode: 0.0,
            rise: 0.0,
            translation: [0.0, 0.0],
            fill: Paint::default(),
            stroke: Paint::default(),
        }
    }
}
fn numbers<const N: usize>(args: &[Object]) -> Result<[f64; N]> {
    require(args.len() == N, "invalid_numeric_operand")?;
    let mut result = [0.0; N];
    for (out, arg) in result.iter_mut().zip(args) {
        *out = pdf::number(arg)?;
    }
    Ok(result)
}
fn resource(doc: &Document, id: ObjectId) -> Result<&Dictionary> {
    let value = pdf::inherited(doc, id, b"Resources")?
        .ok_or_else(|| Error::new("missing_page_resources"))?;
    pdf::dict(doc, value)
}
pub(crate) fn page_runs(
    doc: &Document,
    page_id: ObjectId,
    cancel: &AtomicBool,
) -> Result<Vec<Run>> {
    checkpoint(cancel)?;
    let page = doc
        .get_dictionary(page_id)
        .map_err(|_| Error::new("invalid_page_reference"))?;
    require(
        pdf::opt(doc, page, b"UserUnit")?
            .map(pdf::number)
            .transpose()?
            .unwrap_or(1.0)
            == 1.0,
        "nondefault_user_unit",
    )?;
    require(!page.has(b"Group"), "page_transparency_group")?;
    let value = pdf::get(doc, page, b"Contents").map_err(|_| Error::new("page_has_no_content"))?;
    let streams: Vec<&Object> = if let Object::Array(values) = value {
        values.iter().collect()
    } else {
        vec![value]
    };
    require(
        !streams.is_empty() && streams.len() <= 32,
        "invalid_content_stream_count",
    )?;
    let resources = resource(doc, page_id)?;
    let fonts = pdf::dict(doc, pdf::get(doc, resources, b"Font")?)?;
    // Aliases of one PDF font must not decode/retain its program once per name.
    // Addresses identify immutable objects only within this audit invocation.
    let mut cache: BTreeMap<usize, Arc<Font>> = BTreeMap::new();
    let mut font_cost = 0;
    let (mut state, mut stack) = (State::default(), Vec::new());
    let (mut inside, mut known) = (false, false);
    let (mut matrix, mut line) = (IDENTITY, IDENTITY);
    let (mut runs, mut bytes, mut ordinal, mut text_bytes) = (Vec::new(), 0, 0, 0);
    for (stream_index, stream) in streams.iter().enumerate() {
        let data = pdf::stream_bytes(doc, stream, 4 * 1024 * 1024 - bytes)?;
        bytes += data.len();
        for Operation {
            operator,
            operands: args,
        } in pdf::operations(&data, cancel)?
        {
            checkpoint(cancel)?;
            require(ordinal < 50_000, "too_many_content_operations")?;
            ordinal += 1;
            let mut shown: Option<Vec<u8>> = None;
            match operator.as_str() {
                "q" => {
                    require(
                        args.is_empty() && stack.len() < 64,
                        "invalid_graphics_stack",
                    )?;
                    stack.push(state.clone());
                }
                "Q" => {
                    require(args.is_empty(), "invalid_graphics_stack")?;
                    state = stack
                        .pop()
                        .ok_or_else(|| Error::new("invalid_graphics_stack"))?;
                }
                "cm" => {
                    let values = numbers::<6>(&args)?;
                    require(values[..4] == IDENTITY[..4], "transformed_graphics_matrix")?;
                    state.translation[0] += values[4];
                    state.translation[1] += values[5];
                    require(
                        state.translation.iter().all(|n| n.is_finite()),
                        "nonfinite_numeric_operand",
                    )?;
                }
                "W" | "W*" => return Err(Error::new("clip_path_requires_audit")),
                "Do" | "BI" | "ID" | "EI" => {
                    return Err(Error::new("xobject_or_inline_image_requires_audit"));
                }
                "BMC" | "BDC" | "EMC" | "MP" | "DP" | "BX" | "EX" => {
                    return Err(Error::new("marked_or_compatibility_content_requires_audit"));
                }
                "gs" => {
                    require(args.len() == 1, "invalid_extgstate_operand")?;
                    let name = args[0]
                        .as_name()
                        .map_err(|_| Error::new("invalid_extgstate_operand"))?;
                    let table = pdf::dict(doc, pdf::get(doc, resources, b"ExtGState")?)?;
                    let gs = pdf::dict(doc, pdf::get(doc, table, name)?)?;
                    require(
                        gs.iter().all(|(k, _)| {
                            matches!(k.as_slice(), b"Type" | b"BM" | b"CA" | b"ca" | b"SMask")
                        }),
                        "unqualified_extgstate",
                    )?;
                    require(
                        pdf::opt(doc, gs, b"CA")?
                            .map(pdf::number)
                            .transpose()?
                            .unwrap_or(1.0)
                            == 1.0
                            && pdf::opt(doc, gs, b"ca")?
                                .map(pdf::number)
                                .transpose()?
                                .unwrap_or(1.0)
                                == 1.0
                            && pdf::opt(doc, gs, b"BM")?.is_none_or(|v| {
                                pdf::is_name(Some(v), b"Normal")
                                    || pdf::is_name(Some(v), b"Compatible")
                            })
                            && pdf::opt(doc, gs, b"SMask")?
                                .is_none_or(|v| pdf::is_name(Some(v), b"None")),
                        "transparent_extgstate",
                    )?;
                }
                "BT" => {
                    require(!inside && args.is_empty(), "unbalanced_text_object")?;
                    inside = true;
                    known = true;
                    matrix = IDENTITY;
                    line = IDENTITY;
                }
                "ET" => {
                    require(inside && args.is_empty(), "unbalanced_text_object")?;
                    inside = false;
                    known = false;
                }
                "Tf" => {
                    require(args.len() == 2, "invalid_font_operand")?;
                    state.font = Arc::from(
                        args[0]
                            .as_name()
                            .map_err(|_| Error::new("invalid_font_operand"))?,
                    );
                    state.size = pdf::number(&args[1])?;
                }
                "Tc" | "Tw" | "Tz" | "TL" | "Tr" | "Ts" => {
                    let [v] = numbers::<1>(&args)?;
                    match operator.as_str() {
                        "Tc" => state.char_space = v,
                        "Tw" => state.word_space = v,
                        "Tz" => state.scale = v,
                        "TL" => state.leading = v,
                        "Tr" => state.mode = v,
                        _ => state.rise = v,
                    }
                }
                "Tm" => {
                    require(inside, "invalid_text_matrix")?;
                    matrix = numbers::<6>(&args)?;
                    line = matrix;
                    known = true;
                }
                "Td" | "TD" | "T*" | "'" | "\"" => {
                    require(
                        inside && line[..4] == IDENTITY[..4],
                        "unqualified_line_position",
                    )?;
                    let (dx, dy) = if matches!(operator.as_str(), "Td" | "TD") {
                        let [x, y] = numbers::<2>(&args)?;
                        if operator == "TD" {
                            state.leading = -y;
                        }
                        (x, y)
                    } else {
                        let count = match operator.as_str() {
                            "T*" => 0,
                            "'" => 1,
                            _ => 3,
                        };
                        require(args.len() == count, "invalid_quote_operand")?;
                        if operator == "\"" {
                            state.word_space = pdf::number(&args[0])?;
                            state.char_space = pdf::number(&args[1])?;
                        }
                        (0.0, -state.leading)
                    };
                    line[4] += dx;
                    line[5] += dy;
                    matrix = line;
                    known = true;
                    if matches!(operator.as_str(), "'" | "\"") {
                        shown = Some(
                            pdf::string(
                                args.last()
                                    .ok_or_else(|| Error::new("invalid_quote_operand"))?,
                            )?
                            .to_vec(),
                        );
                    }
                }
                "Tj" | "TJ" => {
                    require(args.len() == 1, "invalid_text_show_operand")?;
                    shown = Some(if operator == "TJ" {
                        let mut joined = Vec::new();
                        for item in pdf::array(&args[0])? {
                            if let Object::String(v, _) = item {
                                joined.extend_from_slice(v);
                            } else {
                                require(pdf::number(item)? == 0.0, "tj_position_adjustment")?;
                            }
                        }
                        joined
                    } else {
                        pdf::string(&args[0])?.to_vec()
                    });
                }
                "g" | "rg" | "k" => state.fill = Paint::read(&operator, &args)?,
                "G" | "RG" | "K" => state.stroke = Paint::read(&operator, &args)?,
                "m" | "l" | "c" | "v" | "y" | "h" | "re" | "S" | "s" | "f" | "F" | "f*" | "B"
                | "B*" | "b" | "b*" | "n" | "w" | "J" | "j" | "M" | "d" | "ri" | "i" => {}
                _ => return Err(Error::detail("unqualified_content_operator", operator)),
            }
            if let Some(raw) = shown {
                require(inside && known, "text_show_without_qualified_position")?;
                require(
                    state.char_space == 0.0 && state.word_space == 0.0,
                    "nondefault_text_spacing",
                )?;
                require(state.scale == 100.0, "nondefault_horizontal_scale")?;
                require(state.rise == 0.0, "nondefault_text_rise")?;
                require(state.mode == 0.0, "nondefault_text_render_mode")?;
                require(matrix[..4] == IDENTITY[..4], "transformed_text_matrix")?;
                require(
                    (1.0..=144.0).contains(&state.size),
                    "missing_or_invalid_text_font",
                )?;
                let definition = pdf::get(doc, fonts, &state.font)?;
                let font_id = std::ptr::from_ref(definition).addr();
                if let std::collections::btree_map::Entry::Vacant(slot) = cache.entry(font_id) {
                    let parsed = Font::parse(doc, definition, cancel)?;
                    font_cost += parsed.retained_cost();
                    require(font_cost <= 16 * 1024 * 1024, "decoded_font_cache_limit")?;
                    slot.insert(Arc::new(parsed));
                }
                let font = Arc::clone(
                    cache
                        .get(&font_id)
                        .ok_or_else(|| Error::new("missing_or_invalid_text_font"))?,
                );
                let text = font.decode(&raw)?;
                text_bytes += text.len();
                require(
                    runs.len() < 4096 && text_bytes <= 256 * 1024,
                    "too_many_text_runs_or_bytes",
                )?;
                let mut actual = matrix;
                actual[4] += state.translation[0];
                actual[5] += state.translation[1];
                require(
                    actual.iter().all(|n| n.is_finite()),
                    "nonfinite_numeric_operand",
                )?;
                runs.push(Run {
                    text,
                    font_name: font.name.clone(),
                    matrix: actual,
                    size: state.size,
                    operation: ordinal,
                    font_program_hash: font.program_hash,
                    cmap_hash: font.cmap_hash,
                    fill: state.fill,
                    stroke: state.stroke,
                    resource: state.font.clone(),
                    font,
                });
                known = false;
            }
        }
        if stream_index + 1 < streams.len() {
            require(
                stack.is_empty() && !inside,
                "cross_stream_graphics_or_text_state",
            )?;
            require(
                state.translation == [0.0; 2]
                    && state.char_space == 0.0
                    && state.word_space == 0.0
                    && state.scale == 100.0
                    && state.mode == 0.0
                    && state.rise == 0.0,
                "cross_stream_nondefault_state",
            )?;
        }
    }
    require(!inside && stack.is_empty(), "unbalanced_content_state")?;
    Ok(runs)
}
/// Shared coordinate contract for the editor picker and replacement audit.
/// Raw PDF bounds may only be normalized directly for these page boxes.
/// Page and display frame for annotations. Unlike text editing, which still
/// requires an upright page at the origin, annotations follow crop and rotation.
pub(crate) fn annotation_page(
    doc: &Document,
    page: u32,
) -> Result<(lopdf::ObjectId, crate::geometry::Frame)> {
    let pages = pdf::pages(doc)?;
    let id = page
        .checked_sub(1)
        .and_then(|n| pages.get(n as usize).copied())
        .ok_or_else(|| Error::new("invalid_page_or_page_limit"))?;
    let rectangle = |object: &lopdf::Object| -> Result<[f64; 4]> {
        let [a, b, c, d] = numbers::<4>(pdf::array(object)?)?;
        Ok([a.min(c), b.min(d), a.max(c), b.max(d)])
    };
    let media = rectangle(
        pdf::inherited(doc, id, b"MediaBox")?.ok_or_else(|| Error::new("missing_media_box"))?,
    )?;
    let crop = pdf::inherited(doc, id, b"CropBox")?
        .map(rectangle)
        .transpose()?
        .unwrap_or(media);
    let visible = [
        crop[0].max(media[0]),
        crop[1].max(media[1]),
        crop[2].min(media[2]),
        crop[3].min(media[3]),
    ];
    let rotation = pdf::inherited(doc, id, b"Rotate")?
        .map(pdf::number)
        .transpose()?
        .unwrap_or(0.0)
        .rem_euclid(360.0);
    let unit = pdf::inherited(doc, id, b"UserUnit")?
        .map(pdf::number)
        .transpose()?
        .unwrap_or(1.0);
    require(
        rotation % 90.0 == 0.0
            && visible[2] > visible[0]
            && visible[3] > visible[1]
            && visible.iter().all(|n| n.abs() <= 1_000_000.0)
            && unit == 1.0,
        "page_rotation_or_boxes",
    )?;
    Ok((
        id,
        crate::geometry::Frame {
            crop: visible.map(|n| n as f32),
            rotate: rotation as u16,
        },
    ))
}
pub(crate) fn edit_page(doc: &Document, page: u32) -> Result<lopdf::ObjectId> {
    let pages = pdf::pages(doc)?;
    let index = page
        .checked_sub(1)
        .map(|n| n as usize)
        .filter(|i| *i < pages.len())
        .ok_or_else(|| Error::new("invalid_page_or_page_limit"))?;
    let id = pages[index];
    let media = pdf::array(
        pdf::inherited(doc, id, b"MediaBox")?.ok_or_else(|| Error::new("missing_media_box"))?,
    )?;
    let media = numbers::<4>(media)?;
    let crop = pdf::inherited(doc, id, b"CropBox")?
        .map(pdf::array)
        .transpose()?
        .map(numbers::<4>)
        .transpose()?
        .unwrap_or(media);
    let rotation = pdf::inherited(doc, id, b"Rotate")?
        .map(pdf::number)
        .transpose()?
        .unwrap_or(0.0);
    let unit = pdf::inherited(doc, id, b"UserUnit")?
        .map(pdf::number)
        .transpose()?
        .unwrap_or(1.0);
    require(
        rotation % 360.0 == 0.0
            && media == crop
            && media[0] == 0.0
            && media[1] == 0.0
            && media[2] > 0.0
            && media[3] > 0.0
            && unit == 1.0,
        "page_rotation_or_boxes",
    )?;
    Ok(id)
}
pub(crate) fn audit_document(
    doc: &Document,
    page: u32,
    expected: &str,
    replacement: Option<&str>,
    cancel: &AtomicBool,
    locate_repeat: impl FnOnce(&[Run]) -> Result<usize>,
) -> Result<Audit> {
    require(
        supported_text(expected) && replacement.is_none_or(supported_text),
        "unqualified_request_text",
    )?;
    require(replacement != Some(expected), "no_change")?;
    let id = edit_page(doc, page)?;
    let runs = page_runs(doc, id, cancel)?;
    let mut matches = runs.iter().filter(|run| run.text == expected);
    let ambiguous = || Error::new("expected_text_run_not_unique");
    let first = matches.next().ok_or_else(ambiguous)?;
    let target = if let Some(second) = matches.next() {
        // Text drawn repeatedly at the same origin cannot be separated by a
        // click, even when PDFium suppresses a duplicate in its text page.
        if second.matrix[4..] == first.matrix[4..]
            && matches.all(|run| run.matrix[4..] == first.matrix[4..])
        {
            return Err(ambiguous());
        }
        runs.get(locate_repeat(&runs)?)
            .filter(|run| run.text == expected)
            .ok_or_else(ambiguous)?
    } else {
        first
    }
    .clone();
    target
        .font
        .qualify(expected, replacement.unwrap_or(expected), cancel)?;
    Ok(Audit { page, target, runs })
}
pub fn preflight(
    source: &[u8],
    page: u32,
    expected: &str,
    replacement: &str,
    cancel: &AtomicBool,
) -> Result<Audit> {
    checkpoint(cancel)?;
    require(
        source.len() <= crate::pdf_buffer_budget(),
        "pdf_memory_budget",
    )?;
    let doc = pdf::load(source)?;
    checkpoint(cancel)?;
    // Text-only callers have no independently selected object or coordinates.
    audit_document(&doc, page, expected, Some(replacement), cancel, |_| {
        Err(Error::new("expected_text_run_not_unique"))
    })
}
