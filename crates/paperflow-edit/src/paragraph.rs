//! Paragraphs are reconstructed in displayed page points. Every edit resolves the
//! selection again against the current revision, never against a UI object index alone.
use crate::{
    Error, Result, checkpoint,
    formatting::{FontChoice, Style},
    geometry::Frame,
    native, pdf, require,
    session::{Entry, Key, Object, ObjectToken},
};
use pdfium_render::prelude::Pdfium;
use std::sync::atomic::AtomicBool;
mod inline;
mod rewrite;
mod runs;
pub use runs::{Layout, Run};

pub fn valid(text: &str) -> bool {
    text.len() <= 32768
        && text.lines().count() <= 512
        && text.chars().all(|c| !c.is_control() || c == '\n')
}

#[derive(Clone, Debug)]
pub struct Fragment {
    pub bounds: [f32; 4],
    pub text: String,
}

/// Only valid for the exact revision and page that produced this selection.
/// Object ordinals never come from the front end.
#[derive(Clone, Debug)]
pub struct Mask {
    pub(crate) token: ObjectToken,
    pub(crate) members: Vec<usize>,
    pub layout: Layout,
    pub attached_paths: Vec<usize>,
    pub(crate) image_above: bool,
}
impl Mask {
    pub fn token(&self) -> ObjectToken {
        self.token
    }
}
pub struct Catalog {
    pub scan_ocr: bool,
    pub masks: Vec<Mask>,
    pub entries: Vec<Entry>,
    pub fonts: Vec<FontChoice>,
}

#[derive(Clone, Debug)]
pub struct Edit {
    pub token: ObjectToken,
    pub expected: String,
    pub text: String,
    pub style: Style,
    pub width: Option<f32>,
    // Explicit white correction for image-only scans and nested page forms.
    pub cover: Option<[f32; 4]>,
}

#[derive(Clone, Debug)]
pub struct ProofLayout {
    pub layout: Layout,
    pub substitutes: usize,
    /// Maximum reduction of the original baseline spacing in page points.
    pub tighter_by: f32,
    pub variable_spacing: bool,
    /// Ordinary word spaces shortened to avoid an extra line.
    pub compact_spaces: bool,
    /// Intersecting links that could not be tied to a single unchanged label.
    pub unmapped_links: usize,
}

/// A failed fit, measured in displayed PDF points, with no document text.
/// The visible intersection is rounded outwards so thin marks remain visible.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Conflict {
    pub area: [i32; 4],
    pub available: i32,
    pub required: i32,
    /// Optional upward move in whole points. Only applied by a user action.
    pub lift: i32,
    /// Optional increase of the right edge, already tested in page points.
    pub widen: i32,
}
impl Conflict {
    fn error(self, code: &'static str) -> Error {
        Error {
            conflict: Some(Box::new(self)),
            ..Error::new(code)
        }
    }
}

#[derive(Clone)]
struct Block {
    object: Object,
    members: Vec<usize>,
    centered: bool,
    hanging: f32,
    // Signed displacement from the parent baseline, in display points.
    scripts: std::collections::BTreeMap<usize, f32>,
    inline: inline::Parts,
    // The logical paragraph omits these line-final discretionary marks.
    // The original object is retained, including the mark, until reflow.
    joins: std::collections::BTreeSet<usize>,
}
impl Block {
    fn token(&self, key: Key, page: u32) -> ObjectToken {
        ObjectToken {
            key,
            page,
            index: self.object.index,
            fingerprint: self.object.fingerprint(),
        }
    }
}
#[derive(Clone)]
struct Line {
    obj: Object,
    hanging: f32,
    ids: Vec<usize>,
}
fn union(a: &mut [f32; 4], b: [f32; 4]) {
    a[0] = a[0].min(b[0]);
    a[1] = a[1].min(b[1]);
    a[2] = a[2].max(b[2]);
    a[3] = a[3].max(b[3]);
}
// PDFium can return a discretionary hyphen as U+0002 or U+00AD,
// depending on the following line. Keep it visible when editing the run.
fn normalize_hyphens(text: &str) -> String {
    text.replace(['\u{2}', '\u{ad}'], "-")
}
// Some legacy scientific fonts report a printable symbol as a single
// control code. An object replacement character occupies its position in
// the draft. Only its original font and PDF code can paint it.
const SYMBOL: char = '\u{fffc}';
fn opaque_symbol(s: &str) -> bool {
    let mut chars = s.trim().chars();
    matches!(
        chars.next(),
        Some('\x01' | '\x03'..='\x08' | '\x0e'..='\x1a' | '\u{f0a5}')
    ) && chars.next().is_none()
}
fn adjacent(objects: &[Object], prev: usize, next: usize) -> bool {
    next == prev + 1
        || (next == prev + 2
            && objects.get(prev + 1).is_some_and(|o| {
                o.kind == "Text" && o.text.chars().all(char::is_whitespace) && !o.text.is_empty()
            }))
}
fn han(c: char) -> bool {
    matches!(c, '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '\u{20000}'..='\u{2fa1f}')
}
fn cjk_close(c: char) -> bool {
    "，。、；：？！）】》」』".contains(c)
}
fn cjk_open(c: char) -> bool {
    "（【《「『".contains(c)
}
fn cjk(c: char) -> bool {
    han(c) || cjk_close(c) || cjk_open(c)
}
// Bearings and the unused half of full-width punctuation are not
// word spaces. Keep real gaps (and actual encoded spaces) intact.
fn cjk_join(left: &str, right: &str) -> bool {
    left.ends_with(cjk) && right.starts_with(cjk)
}
fn private_letter(c: char) -> bool {
    ('\u{e000}'..='\u{f8ff}').contains(&c)
}

// With an unusable character map PDFium may emit many control bytes
// interspersed with plausible ASCII. Re-encoding such words renders
// unrelated letters even if extracted text compares equal.
fn unreadable(s: &str) -> bool {
    !opaque_symbol(s)
        && s.chars()
            .any(|c| c.is_control() && !matches!(c, '\t' | '\r' | '\n' | '\u{2}' | '\u{1b}'))
}

fn display(mut o: Object, frame: Frame) -> Option<Object> {
    if o.kind != "Text"
        || o.text.trim().is_empty()
        || unreadable(&o.text)
        || o.transparent
        || !(o.render_mode == "FilledUnstroked"
            || (o.render_mode == "FilledThenStroked"
                && opaque_symbol(&o.text)
                && o.stroke == o.fill
                && (0.0..=1.0).contains(&o.stroke_width)))
        || !o.bounds.iter().chain(&o.matrix).all(|n| n.is_finite())
    {
        return None;
    }
    let [a, b, c, d, x, y] = o.matrix;
    let [ex, ey] = frame.to_display([x, y]);
    let [mx, my] = frame.to_display([x + a, y + b]);
    let [nx, ny] = frame.to_display([x + c, y + d]);
    if mx <= ex
        || ny <= ey
        || (my - ey).abs() > (mx - ex) * 0.08
        || (nx - ex).abs() > (ny - ey) * 0.3
    {
        return None;
    }
    o.bounds = frame.rect_to_display(o.bounds);
    let [l, b, r, t] = o.bounds;
    let (w, h) = frame.size();
    if l >= w || r <= 0. || t <= 0. || b >= h || r <= l || t <= b {
        return None;
    }
    o.size = (o.size * (ny - ey) * 100.0).round() / 100.;
    if !(1.0..=144.0).contains(&o.size) {
        return None;
    }
    o.matrix = [1., 0., 0., 1., ex, ey];
    o.text = if opaque_symbol(&o.text) {
        SYMBOL.to_string()
    } else {
        normalize_hyphens(&o.text).replace(char::is_control, " ")
    };
    if o.text.trim().is_empty() {
        return None;
    }
    Some(o)
}
// PDFium reports a discretionary hyphen as U+0002 or U+00AD.
// Require a real line transition, two letters on each side and a
// lowercase continuation. Keep literal '-', nonbreaking hyphens,
// formula signs, initials, list markers and intentional spaces.
fn discretionary(left: &str, right: &str, raw: &str) -> bool {
    let Some(stem) = left.strip_suffix('-') else {
        return false;
    };
    raw.trim_end().ends_with(['\u{2}', '\u{ad}'])
        && stem
            .chars()
            .rev()
            .take_while(|c| c.is_alphabetic())
            .take(2)
            .count()
            == 2
        && right.starts_with(char::is_lowercase)
        && right.chars().nth(1).is_some_and(char::is_alphabetic)
}

// A narrow column gutter may look like an ordinary space in justified
// text. Require aligned starts across at least three nearby baselines
// with room for prose on both sides. A single wide word gap is not enough.
fn gutter(rows: &[&[Object]], row: usize, left: f32, right: &Object, em: f32) -> bool {
    let x = right.bounds[0];
    if x - left < 0.62 * em {
        return false;
    }
    let aligned = |line: &&[Object]| {
        let i = line.partition_point(|o| o.bounds[0] < x - 0.38 * em);
        if i == 0 || i == line.len() {
            return false;
        }
        let other = &line[i];
        let gap = other.bounds[0] - line[i - 1].bounds[2];
        (other.bounds[0] - x).abs() <= 0.38 * em
            && (other.matrix[5] - right.matrix[5]).abs() <= 3.6 * em
            && (other.size / em - 1.).abs() <= 0.28
            && gap >= 0.58 * em
            && line[i - 1].bounds[2] <= left + 0.32 * em
            && line[i - 1].bounds[2] - line[0].bounds[0] > 5. * em
            && line[line.len() - 1].bounds[2] - x > 5. * em
    };
    rows[row.saturating_sub(5)..(row + 6).min(rows.len())]
        .iter()
        .filter(|line| aligned(line))
        .nth(2)
        .is_some()
}

// Justified lines occasionally have several unusually wide, equal
// spaces. Require an adjacent line of prose with the same outer edges;
// a lone wide gap is still a column break.
fn spread_line(rows: &[&[Object]], i: usize) -> bool {
    let line = rows[i];
    let em = line[0].size;
    let left = line[0].bounds[0];
    let right = line.last().unwrap().bounds[2];
    if line.len() < 3 || right - left < 16. * em {
        return false;
    }
    let mut gaps = line
        .windows(2)
        .map(|p| (p[1].bounds[0] - p[0].bounds[2]) / em)
        .filter(|&gap| gap > 1.28);
    let Some(first) = gaps.next() else {
        return false;
    };
    if first > 1.65
        || !gaps.next().is_some_and(|g| (g - first).abs() < 0.12)
        || gaps.any(|g| (g - first).abs() > 0.12)
    {
        return false;
    }
    rows[i.saturating_sub(2)..i].iter().any(|other| {
        (0.9..1.65).contains(&((other[0].matrix[5] - line[0].matrix[5]) / em))
            && (other[0].bounds[0] - left).abs() < 0.4 * em
            && (other.last().unwrap().bounds[2] - right).abs() < 0.4 * em
            && other.iter().any(|v| v.text.split_whitespace().count() >= 3)
            && !other
                .windows(2)
                .any(|p| p[1].bounds[0] - p[0].bounds[2] > em * 1.28)
    })
}

fn bullet(s: &str) -> bool {
    s.trim_start().starts_with(['•', '●', '▪', '◦'])
}

fn caption(s: &str) -> bool {
    let head = s
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_end_matches('.')
        .to_lowercase();
    matches!(
        head.as_str(),
        "figure" | "fig" | "рис" | "рисунок" | "table" | "таблица"
    )
}

fn caption_tail(first: &Object, next: &Object) -> bool {
    let [l, _, r, _] = first.bounds;
    let [x, _, z, _] = next.bounds;
    let em = first.size;
    caption(&first.text)
        && (r - l) > 16. * em
        && z - x > 5. * em
        && (x - l) > 1.2 * em
        && ((x + z) - (l + r)).abs() < 0.75 * em
        && next.text.starts_with(char::is_lowercase)
        && next.text.split_whitespace().count() >= 3
        && !first.text.ends_with(['.', '!', '?'])
}

fn group(
    mut words: Vec<Object>,
    source: &[Object],
    scripts: &std::collections::BTreeMap<usize, f32>,
    parts: &inline::Parts,
) -> Vec<Block> {
    words.sort_by(|a, b| b.matrix[5].total_cmp(&a.matrix[5]));
    let mut rows = Vec::new();
    let mut tail = &mut words[..];
    while let Some(first) = tail.first() {
        let baseline = first.matrix[5];
        let threshold = first.size * 0.25;
        let count = tail.partition_point(|o| baseline - o.matrix[5] <= threshold);
        let (row, rest) = tail.split_at_mut(count);
        row.sort_by(|a, b| a.bounds[0].total_cmp(&b.bounds[0]));
        rows.push(&*row);
        tail = rest;
    }
    let mut lines = Vec::<Line>::new();
    for (row_id, row) in rows.iter().enumerate() {
        let gap_limit = if spread_line(&rows, row_id) {
            1.65
        } else {
            1.28
        };
        let mut last: Option<Line> = None;
        for (pos, word) in row.iter().enumerate() {
            if let Some(line) = last.as_mut() {
                let gap = word.bounds[0] - line.obj.bounds[2];
                let em = line.obj.size;
                let previous = *line.ids.last().unwrap();
                let attached = parts.attached(previous, word.index)
                    || (scripts.contains_key(&word.index)
                        && adjacent(source, previous, word.index));
                let marker = line.ids.len() == 1
                    && bullet(&line.obj.text)
                    && line.obj.text.trim().chars().count() == 1;
                // Some captions begin with a small bold label set in a
                // separate text object. Use the body size for the block.
                let label = line.ids.len() == 1
                    && line.obj.text.len() <= 32
                    && caption(&line.obj.text)
                    && line.obj.text.contains(|c: char| c.is_ascii_digit())
                    && word.text.split_whitespace().count() >= 3;
                let small_label = label
                    && (1.26..=1.42).contains(&(word.size / em))
                    && (word.matrix[5] - line.obj.matrix[5]).abs() < 0.1 * em;
                if (attached || gap >= -0.32 * em)
                    && !parts.separated(previous, word.index)
                    && gap <= if marker { 2. * em } else { gap_limit * em }
                    && !gutter(&rows, row_id, line.obj.bounds[2], word, em)
                    && (small_label || (word.size / em - 1.).abs() < 0.26)
                    && line.obj.text.len() + word.text.len() < 16384
                {
                    if small_label {
                        line.obj.size = word.size;
                    } else if marker || (label && gap >= 0.7 * em) {
                        line.hanging = word.matrix[4] - line.obj.bounds[0];
                    }
                    // PDFium sometimes inserts spaces in both objects of
                    // N_f. Keep whitespace between real words, never use a
                    // synthetic gap as a break inside the recognized pair.
                    let punctuation = gap < 0.27 * em
                        && word
                            .text
                            .trim_start()
                            .starts_with([',', '.', ';', ':', ')', ']'])
                        && (scripts.contains_key(&previous)
                            || (!line.obj.text.ends_with(char::is_whitespace)
                                && !word.text.starts_with(char::is_whitespace)));
                    let pair = cjk_join(line.obj.text.trim_end(), word.text.trim_start())
                        && (gap <= 0.45 * em
                            || line.obj.text.trim_end().ends_with(cjk_close)
                            || word.text.trim_start().starts_with(cjk_open));
                    let prev = &row[pos - 1];
                    // Full-width marks often leave a large bearing on the
                    // inside as well as a synthetic space from PDFium.
                    let bracket = (word.text.trim_start().starts_with(cjk_close)
                        || prev.text.trim_end().ends_with(cjk_open))
                        && gap < 0.65 * em;
                    // In a PDF with one object per digit, bearings around
                    // a narrow 1 can be wider than a normal word space.
                    let digits = prev.index + 1 == word.index
                        && prev.font == word.font
                        && prev.text.trim().len() == 1
                        && word.text.trim().len() == 1
                        && prev
                            .text
                            .trim()
                            .starts_with(|c: char| c.is_ascii_alphanumeric())
                        && word
                            .text
                            .trim()
                            .starts_with(|c: char| c.is_ascii_alphanumeric())
                        && (prev.text.trim().starts_with(|c: char| c.is_ascii_digit())
                            || word.text.trim().starts_with(|c: char| c.is_ascii_digit()))
                        && (0.32..=if prev
                            .text
                            .trim()
                            .starts_with(|c: char| c.is_ascii_uppercase())
                        {
                            0.76
                        } else {
                            0.56
                        })
                            .contains(&((word.matrix[4] - prev.matrix[4]) / em))
                        && (prev.matrix[5] - word.matrix[5]).abs() < 0.05 * em;
                    if attached || punctuation || pair || bracket || digits {
                        line.obj.text.truncate(line.obj.text.trim_end().len());
                        line.obj.text.push_str(word.text.trim_start());
                    } else {
                        if gap > em * 0.14
                            && !line.obj.text.ends_with(' ')
                            && !word.text.starts_with(' ')
                        {
                            line.obj.text.push(' ');
                        }
                        line.obj.text.push_str(&word.text);
                    }
                    line.ids.push(word.index);
                    union(&mut line.obj.bounds, word.bounds);
                    continue;
                }
            }
            if let Some(old) = last.take() {
                lines.push(old)
            }
            last = Some(Line {
                obj: word.clone(),
                hanging: 0.,
                ids: vec![word.index],
            });
        }
        if let Some(old) = last {
            lines.push(old)
        }
    }
    // Left edges and baseline spacing keep parallel columns independent. A short
    // last line ends a paragraph even when the next one has no vertical gap.
    let mut groups: Vec<(Block, f32, f32, usize)> = vec![];
    for line in lines {
        let mut o = line.obj;
        o.text = o.text.trim().into();
        let [left, _, right, _] = o.bounds;
        let base = o.matrix[5];
        let parent = groups.iter_mut().rev().take(32).find(|(g, prev, end, n)| {
            let em = g.object.size;
            let gap = (*prev - base) / em;
            let width = g.object.bounds[2] - g.object.bounds[0];
            let indent = (left - g.object.bounds[0]) / em;
            let indented = *n == 1
                && (-3.0..=-2.1).contains(&indent)
                && width >= 15. * em
                && (right - end).abs() < 0.24 * em
                && o.text.starts_with(char::is_lowercase)
                && !g.object.text.ends_with(['.', '!', '?'])
                && g.object.text.split_whitespace().count() >= 3;
            let continuation =
                g.hanging > 0. && (left - g.object.bounds[0] - g.hanging).abs() < 0.38 * em;
            // A standalone tall delimiter belongs to the neighbouring
            // equation, even when its text baseline falls near this one.
            let delimiter = line.ids.len() == 1
                && o.bounds[3] - o.bounds[1] > 1.8 * em
                && o.text.chars().count() == 1;
            !delimiter
                && !bullet(&o.text)
                && (0.73..1.66).contains(&gap)
                && (o.size / em - 1.).abs() < 0.115
                && (indent.abs() < if *n == 1 && indent < 0. { 2.1 } else { 0.95 }
                    || indented
                    || continuation
                    || caption_tail(&g.object, &o))
                && (*end - g.object.bounds[0]) >= width * 0.78
                && (*n > 1 || right - left < width * 1.65)
                && width > em * 4.
                && g.object.text.len() + o.text.len() < 30000
                && *n < 120
        });
        if let Some((g, prev, last, n)) = parent {
            if *n == 1 && (left - g.object.bounds[0] - g.hanging).abs() > 0.38 * g.object.size {
                g.hanging = 0.;
            }
            g.centered |= g.hanging == 0. && caption_tail(&g.object, &o);
            let end = *g.members.last().expect("group has a first line");
            if source
                .get(end)
                .is_some_and(|last| discretionary(&g.object.text, &o.text, &last.text))
            {
                g.object.text.pop();
                g.joins.insert(end);
            } else if !g.object.text.ends_with('-') && !cjk_join(&g.object.text, &o.text) {
                g.object.text.push(' ');
            }
            g.object.text.push_str(&o.text);
            union(&mut g.object.bounds, o.bounds);
            g.members.extend(line.ids);
            *prev = base;
            *last = right;
            *n += 1;
            g.object.matrix[3] = (g.object.matrix[5] - base) / (*n - 1) as f32;
        } else {
            o.kind = "Paragraph".into();
            o.matrix[3] = o.size * 1.18;
            groups.push((
                Block {
                    object: o,
                    members: line.ids,
                    centered: false,
                    hanging: line.hanging,
                    scripts: Default::default(),
                    inline: Default::default(),
                    joins: Default::default(),
                },
                base,
                right,
                1,
            ));
        }
    }
    groups.into_iter().map(|g| g.0).collect()
}
// Only independent glyphs can move as a single show. Neighboring
// controls often form a bracket, a stacked accent, or part of a font
// with no usable character map. Keep those out of the editable text.
fn isolated(words: &[Object], index: usize) -> bool {
    let sign = &words[index];
    let em = sign.size;
    let same_line = |o: &Object| (o.matrix[5] - sign.matrix[5]).abs() < 0.32 * em;
    let nearby = &words[index.saturating_sub(2)..(index + 3).min(words.len())];
    if nearby
        .iter()
        .any(|o| o.index != sign.index && same_line(o) && o.text.contains(SYMBOL))
    {
        return false;
    }
    let prev = index
        .checked_sub(1)
        .map(|p| &words[p])
        .filter(|o| same_line(o));
    let next = words.get(index + 1).filter(|o| same_line(o));
    if prev.is_some_and(|o| o.bounds[2] > sign.bounds[0] + 0.03 * em)
        || next.is_some_and(|o| o.bounds[0] < sign.bounds[2] - 0.03 * em)
    {
        return false;
    }
    // A symbol must not bridge two originally independent text frames.
    !matches!((prev,next), (Some(a),Some(b)) if a.size >= 0.85*em && b.size >= 0.85*em && b.bounds[0]-a.bounds[2] > 1.28*em)
}

fn blocks(objects: &[Object], frame: Frame) -> Vec<Block> {
    let mut words = objects
        .iter()
        .cloned()
        .filter_map(|o| display(o, frame))
        .collect::<Vec<_>>();
    let rejected: std::collections::BTreeSet<_> = words
        .iter()
        .enumerate()
        .filter(|(i, o)| opaque_symbol(&objects[o.index].text) && !isolated(&words, *i))
        .map(|(_, o)| o.index)
        .collect();
    if !rejected.is_empty() {
        words.retain(|o| !rejected.contains(&o.index));
    }
    let mut scripts = std::collections::BTreeMap::new();
    // A small isolated subscript or superscript in a scientific caption
    // must travel with the preceding letter. Match in stream order *and*
    // by geometry. Only normalize the grouping copies, never the originals.
    for i in (1..words.len()).rev() {
        let (prefix, rest) = words.split_at_mut(i);
        let anchor = &prefix[i - 1];
        let digit = &mut rest[0];
        let text = digit.text.trim();
        let gap = (digit.bounds[0] - anchor.bounds[2]) / anchor.size;
        let dy = digit.matrix[5] - anchor.matrix[5];
        let rise = dy / anchor.size;
        let footnote = rise >= 0.25
            && text.chars().all(|c| c.is_ascii_digit())
            && anchor
                .text
                .trim_end()
                .ends_with(['.', ',', ';', ':', '!', '?', '”']);
        let indexed = text.chars().all(|c| {
            c.is_alphanumeric()
                || private_letter(c)
                || matches!(
                    c,
                    SYMBOL | '%' | '+' | '-' | '−' | '°' | '◦' | '′' | '″' | '∗' | '*'
                )
        });
        // Some formula fonts map lowered labels to ASCII punctuation.
        // Match them only under a tightly adjoining base, never in prose.
        let label = rise < -0.08
            && gap.abs() <= 0.1
            && text.starts_with(['@', '#', '%'])
            && text.chars().all(|c| c.is_ascii_punctuation());
        let base = anchor.text.trim_end();
        let base_letter = base.ends_with(|c: char| {
            c.is_alphanumeric()
                || private_letter(c)
                || matches!(c, ')' | ']' | '}' | '*' | '∗' | SYMBOL)
        });
        if adjacent(objects, anchor.index, digit.index)
            && (1..=4).contains(&text.chars().count())
            && (indexed || label)
            && (footnote || base_letter)
            && (0.40..=0.84).contains(&(digit.size / anchor.size))
            // The ink of an italic V can extend over a lowered index.
            // Accept the overhang only when the two ink boxes are
            // vertically separated and their origins still advance.
            && ((-0.16..=0.14).contains(&gap)
                || (gap > 0.14 && gap <= 0.17 && (footnote || base.ends_with(private_letter) || (base.ends_with([')',']','}']) && rise < 0.)))
                || ((-0.38..-0.16).contains(&gap)
                    && digit.matrix[4] > anchor.matrix[4]
                    && digit.bounds[0] > anchor.bounds[0]
                    && (digit.bounds[3] <= anchor.bounds[1]
                        || digit.bounds[1] >= anchor.bounds[3])))
            && ((-0.44..=-0.08).contains(&rise) || (0.14..=0.65).contains(&rise)
                || (text.starts_with(SYMBOL) && (-0.55..-0.44).contains(&rise))
                || (rise < -0.035 && gap <= 0. && text.chars().count()==1 && text.starts_with(char::is_uppercase)))
        {
            scripts.insert(digit.index, dy);
            digit.size = anchor.size;
            digit.matrix[5] = anchor.matrix[5];
        }
    }
    // A minus and its digits may use different font resources. Attach
    // adjacent pieces only when they share the original raised baseline.
    // Do this after recognizing the first piece, before sorting the line.
    for i in 1..words.len() {
        let (prefix, rest) = words.split_at_mut(i);
        let sign = &prefix[i - 1];
        let Some(&dy) = scripts.get(&sign.index) else {
            continue;
        };
        let digit = &mut rest[0];
        let text = digit.text.trim();
        let gap = (digit.bounds[0] - sign.bounds[2]) / sign.size;
        // Numbered citations can be split into separate superscript
        // numbers and commas by the authoring application.
        let number = |s: &str| (1..=4).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit());
        let prior = sign.text.trim();
        let citation = dy > 0.25 * sign.size
            && ((number(prior) && text == ",") || (prior == "," && number(text)));
        if digit.index == sign.index + 1
            && (citation
                || ((matches!(prior, "-" | "−" | "+") || prior.starts_with(SYMBOL))
                    && (number(text)
                        || (dy > 0.
                            && text.chars().count() == 1
                            && text.starts_with(|c| ('α'..='ω').contains(&c)))))
                || (prior.chars().count() == 1
                    && prior.starts_with(char::is_uppercase)
                    && text.chars().count() == 1
                    && (text.starts_with(char::is_lowercase)
                        || (text.starts_with(char::is_uppercase) && gap.abs() <= 0.1))
                    && dy < 0.
                    && gap <= 0.12))
            && (-0.08..=0.25).contains(&gap)
            && (digit.matrix[5] - sign.matrix[5] - dy).abs() <= 0.06 * sign.size
            && (0.40..=0.84).contains(&(digit.size / sign.size))
        {
            scripts.insert(digit.index, digit.matrix[5] - sign.matrix[5]);
            digit.size = sign.size;
            digit.matrix[5] = sign.matrix[5];
        }
    }
    let parts = inline::detect(&mut words, objects, frame, &scripts);
    let mut groups = group(words, objects, &scripts, &parts);
    for block in &mut groups {
        block.inline = parts.subset(&block.members);
    }
    if !scripts.is_empty() {
        for block in &mut groups {
            for pair in block.members.windows(2) {
                if adjacent(objects, pair[0], pair[1])
                    && let Some(&dy) = scripts.get(&pair[1])
                {
                    block.scripts.insert(pair[1], dy);
                }
            }
        }
    }
    groups
}

pub fn corrections(key: Key, page: u32, fragments: Vec<Fragment>) -> Vec<Entry> {
    let words = fragments
        .into_iter()
        .enumerate()
        .filter_map(|(index, f)| {
            let [l, b, r, t] = f.bounds;
            if !f.bounds.iter().all(|n| n.is_finite())
                || r <= l
                || t <= b
                || f.text.trim().is_empty()
            {
                return None;
            }
            let size = ((t - b) * 1.05).clamp(2., 144.);
            Some(Object {
                index,
                kind: "Text".into(),
                font: "Arial".into(),
                embedded: false,
                size,
                bounds: f.bounds,
                matrix: [1., 0., 0., 1., l, b + size * 0.14],
                text: f.text,
                render_mode: "FilledUnstroked".into(),
                transparent: false,
                fill: [0, 0, 0, 255],
                stroke: [0; 4],
                stroke_width: 0.,
            })
        })
        .collect();
    group(words, &[], &Default::default(), &Default::default())
        .into_iter()
        .map(|mut b| {
            b.object.kind = "Correction".into();
            Entry {
                token: b.token(key, page),
                object: b.object,
            }
        })
        .collect()
}

// Substituted Type 1 metrics depend on PDFium's most recently rendered
// font. Load this page's substitutes before measuring the objects in a
// fresh document, both for selection and for revalidation after preview.
// Keep the original token and exact bounds checks.
fn uses_external_type1(doc: &lopdf::Document, id: lopdf::ObjectId) -> bool {
    let Some(fonts) = pdf::inherited(doc, id, b"Resources")
        .ok()
        .flatten()
        .and_then(|v| pdf::dict(doc, v).ok())
        .and_then(|r| pdf::get(doc, r, b"Font").ok())
        .and_then(|v| pdf::dict(doc, v).ok())
    else {
        return false;
    };
    fonts.iter().any(|(_, v)| {
        let Ok(f) = pdf::dict(doc, v) else {
            return false;
        };
        pdf::is_name(f.get(b"Subtype").ok(), b"Type1")
            && f.has(b"Widths")
            && pdf::get(doc, f, b"FontDescriptor")
                .and_then(|v| pdf::dict(doc, v))
                .is_ok_and(|d| {
                    ![b"FontFile".as_slice(), b"FontFile2", b"FontFile3"]
                        .iter()
                        .any(|k| d.has(k))
                })
    })
}

// Resolve a legacy map on a private page revision. A mapping must not
// change any ink before the user's first edit, even in a different run.
fn readable_page(
    pdfium: &Pdfium,
    doc: &mut lopdf::Document,
    source: &[u8],
    id: lopdf::ObjectId,
    page: u32,
    frame: Frame,
    cancel: &AtomicBool,
) -> Result<Option<Vec<u8>>> {
    // PDFium can finalize substitute metrics on the first paint. Do it
    // before calculating a selection token, including on the first open.
    if uses_external_type1(doc, id) {
        native::render(pdfium, source, page, 64, 80, &[], cancel)?;
    }
    let Some(decoded) = rewrite::recover(doc, source, id, cancel)? else {
        return Ok(None);
    };
    let (w, h) = frame.size();
    let scale = 1000. / w.max(h);
    let render = |bytes: &[u8]| {
        native::render(
            pdfium,
            bytes,
            page,
            (w * scale).round().max(1.) as u16,
            (h * scale).round().max(1.) as u16,
            &[],
            cancel,
        )
    };
    if render(source)?.rgba != render(&decoded)?.rgba {
        *doc = pdf::load(source)?;
        return Ok(None);
    }
    Ok(Some(decoded))
}

// A visible page number can coexist with a complete invisible search
// layer. Never turn its words into editable ink or select a cover for
// the user. This classification affects only the empty-hit hint.
fn scan_with_hidden_text(objects: &[Object]) -> bool {
    objects.iter().any(|o| o.kind == "Image")
        && objects
            .iter()
            .filter(|o| {
                o.kind == "Text" && o.render_mode == "Invisible" && !o.text.trim().is_empty()
            })
            .nth(7)
            .is_some()
        && objects
            .iter()
            .filter(|o| o.kind == "Text" && o.render_mode != "Invisible")
            .flat_map(|o| o.text.trim().chars())
            .nth(12)
            .is_none()
}

pub(crate) fn catalog(
    pdfium: &Pdfium,
    source: &[u8],
    key: Key,
    page: u32,
    cover: bool,
    cancel: &AtomicBool,
) -> Result<Catalog> {
    let mut doc = pdf::load(source)?;
    let (id, frame) = crate::audit::annotation_page(&doc, page)?;
    let decoded = if cover {
        None
    } else {
        readable_page(pdfium, &mut doc, source, id, page, frame, cancel)?
    };
    let source = decoded.as_deref().unwrap_or(source);
    drop(doc);
    let mut masks = Vec::new();
    let mut scan_ocr = false;
    let entries = if cover {
        vec![]
    } else {
        let objects = native::catalog(pdfium, source, page, cancel)?;
        scan_ocr = scan_with_hidden_text(&objects);
        let last_image = objects.iter().rfind(|o| o.kind == "Image").map(|o| o.index);
        blocks(&objects, frame)
            .into_iter()
            .map(|b| {
                let token = b.token(key, page);
                masks.push(Mask {
                    token,
                    image_above: last_image.is_some_and(|i| b.members.iter().any(|&j| j < i)),
                    layout: Layout::from_block(&b, &objects, frame),
                    attached_paths: b.inline.paths.keys().copied().collect(),
                    members: b
                        .members
                        .into_iter()
                        .chain(b.inline.paths.keys().copied())
                        .collect(),
                });
                Entry {
                    token,
                    object: b.object,
                }
            })
            .collect()
    };
    if !masks.is_empty() {
        runs::stops(pdfium, source, page, frame, &entries, &mut masks, cancel)?;
    }
    Ok(Catalog {
        scan_ocr,
        masks,
        entries,
        fonts: crate::system_fonts::choices(key, page, cancel)?,
    })
}

pub fn preferred_font(original: &str, fonts: &[FontChoice]) -> Option<usize> {
    let family = original
        .split('+')
        .next_back()
        .unwrap_or(original)
        .to_lowercase();
    let bold = family.contains("bold") || family.contains("cmbx");
    let italic = family.contains("italic") || family.contains("oblique") || family.contains("cmti");
    let base = if [
        "roman", "times", "serif", "cmr", "cmbx", "garamond", "minion",
    ]
    .iter()
    .any(|s| family.contains(s))
        && !family.contains("sans")
    {
        "times"
    } else if family.contains("cour") || family.contains("mono") {
        "courier"
    } else {
        "arial"
    };
    fonts
        .iter()
        .enumerate()
        .min_by_key(|(_, font)| {
            let n = font
                .name
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_lowercase();
            if family == n {
                return 0;
            }
            1 + 100 * usize::from(!n.starts_with(base))
                + 10 * usize::from(n.contains("bold") != bold)
                + 5 * usize::from(n.contains("italic") != italic)
        })
        .map(|(i, _)| i)
}
pub(crate) fn prepare(
    pdfium: &Pdfium,
    source: &[u8],
    edit: &Edit,
    cancel: &AtomicBool,
) -> Result<Vec<u8>> {
    Ok(prepare_layout(pdfium, source, edit, cancel)?.0)
}
pub(crate) fn prepare_layout(
    pdfium: &Pdfium,
    source: &[u8],
    edit: &Edit,
    cancel: &AtomicBool,
) -> Result<(Vec<u8>, Option<ProofLayout>)> {
    checkpoint(cancel)?;
    require(valid(&edit.text), "paragraph_text_limit")?;
    let mut doc = pdf::load(source)?;
    let token = edit.token;
    let (id, frame) = crate::audit::annotation_page(&doc, token.page)?;
    let decoded = if edit.cover.is_some() {
        None
    } else {
        readable_page(pdfium, &mut doc, source, id, token.page, frame, cancel)?
    };
    let source = decoded.as_deref().unwrap_or(source);
    if decoded.is_some() {
        doc = pdf::load(source)?;
        require(
            crate::audit::annotation_page(&doc, token.page)? == (id, frame),
            "paragraph_output",
        )?;
    }
    let objects = native::catalog(pdfium, source, token.page, cancel)?;
    let block = if let Some(bounds) = edit.cover {
        let mut choices = corrections(
            token.key,
            token.page,
            vec![Fragment {
                bounds,
                text: "…".into(),
            }],
        );
        let mut o = choices
            .pop()
            .ok_or_else(|| Error::new("paragraph_bounds"))?
            .object;
        o.index = token.index;
        o.size = edit.style.points.unwrap_or(o.size);
        o.matrix[5] = bounds[3] - 0.84 * o.size;
        o.matrix[3] = o.size * 1.16;
        Block {
            object: o,
            members: vec![],
            centered: false,
            hanging: 0.,
            scripts: Default::default(),
            inline: Default::default(),
            joins: Default::default(),
        }
    } else {
        blocks(&objects, frame)
            .into_iter()
            .find(|b| b.token(token.key, token.page) == token && b.object.text == edit.expected)
            .ok_or_else(|| Error::new("native_selection_not_unique_or_stale"))?
    };
    rewrite::apply(
        pdfium, source, &mut doc, id, frame, objects, block, edit, cancel,
    )
}
