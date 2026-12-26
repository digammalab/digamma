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
    pub(crate) image_above: bool,
}
impl Mask {
    pub fn token(&self) -> ObjectToken {
        self.token
    }
}
pub struct Catalog {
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
}

#[derive(Clone)]
struct Block {
    object: Object,
    members: Vec<usize>,
    // Signed displacement from the parent baseline, in display points.
    scripts: std::collections::BTreeMap<usize, f32>,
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
fn display(mut o: Object, frame: Frame) -> Option<Object> {
    if o.kind != "Text"
        || o.text.trim().is_empty()
        || o.transparent
        || o.render_mode != "FilledUnstroked"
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
    o.text = normalize_hyphens(&o.text).replace(char::is_control, " ");
    if o.text.trim().is_empty() {
        return None;
    }
    Some(o)
}
fn group(mut words: Vec<Object>) -> Vec<Block> {
    words.sort_by(|a, b| b.matrix[5].total_cmp(&a.matrix[5]));
    let mut lines = Vec::<Line>::new();
    let mut i = 0;
    while i < words.len() {
        let baseline = words[i].matrix[5];
        let threshold = words[i].size * 0.25;
        let end = i + words[i..].partition_point(|o| baseline - o.matrix[5] <= threshold);
        words[i..end].sort_by(|a, b| a.bounds[0].total_cmp(&b.bounds[0]));
        let mut last: Option<Line> = None;
        for word in &words[i..end] {
            if let Some(line) = last.as_mut() {
                let gap = word.bounds[0] - line.obj.bounds[2];
                let em = line.obj.size;
                if gap >= -0.32 * em
                    && gap <= 1.28 * em
                    && (word.size / em - 1.).abs() < 0.26
                    && line.obj.text.len() + word.text.len() < 16384
                {
                    if gap > em * 0.14
                        && !line.obj.text.ends_with(' ')
                        && !word.text.starts_with(' ')
                    {
                        line.obj.text.push(' ');
                    }
                    line.obj.text.push_str(&word.text);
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
                ids: vec![word.index],
            });
        }
        if let Some(old) = last {
            lines.push(old)
        }
        i = end;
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
            (0.73..1.66).contains(&gap)
                && (o.size / em - 1.).abs() < 0.115
                && indent.abs() < if *n == 1 && indent < 0. { 2.1 } else { 0.95 }
                && (*end - g.object.bounds[0]) >= width * 0.78
                && (*n > 1 || right - left < width * 1.65)
                && width > em * 4.
                && g.object.text.len() + o.text.len() < 30000
                && *n < 120
        });
        if let Some((g, prev, last, n)) = parent {
            if !g.object.text.ends_with('-') {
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
                    scripts: Default::default(),
                },
                base,
                right,
                1,
            ));
        }
    }
    groups.into_iter().map(|g| g.0).collect()
}
fn blocks(objects: &[Object], frame: Frame) -> Vec<Block> {
    let mut words = objects
        .iter()
        .cloned()
        .filter_map(|o| display(o, frame))
        .collect::<Vec<_>>();
    let mut scripts = std::collections::BTreeMap::new();
    // An isolated subscript or superscript digit in a scientific caption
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
        if digit.index == anchor.index + 1
            && (1..=4).contains(&text.len())
            && text.bytes().all(|b| b.is_ascii_digit())
            && anchor.text.trim_end().ends_with(char::is_alphanumeric)
            && (0.40..=0.84).contains(&(digit.size / anchor.size))
            && (-0.16..=0.14).contains(&gap)
            && ((-0.44..=-0.08).contains(&rise) || (0.14..=0.65).contains(&rise))
        {
            scripts.insert(digit.index, dy);
            digit.size = anchor.size;
            digit.matrix[5] = anchor.matrix[5];
        }
    }
    let mut groups = group(words);
    if !scripts.is_empty() {
        for block in &mut groups {
            for pair in block.members.windows(2) {
                if pair[0] + 1 == pair[1]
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
    group(words)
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

pub(crate) fn catalog(
    pdfium: &Pdfium,
    source: &[u8],
    key: Key,
    page: u32,
    cover: bool,
    cancel: &AtomicBool,
) -> Result<Catalog> {
    let doc = pdf::load(source)?;
    let (_, frame) = crate::audit::annotation_page(&doc, page)?;
    drop(doc);
    let mut masks = Vec::new();
    let entries = if cover {
        vec![]
    } else {
        let objects = native::catalog(pdfium, source, page, cancel)?;
        let last_image = objects.iter().rfind(|o| o.kind == "Image").map(|o| o.index);
        blocks(&objects, frame)
            .into_iter()
            .map(|b| {
                let token = b.token(key, page);
                masks.push(Mask {
                    token,
                    image_above: last_image.is_some_and(|i| b.members.iter().any(|&j| j < i)),
                    layout: Layout::from_block(&b, &objects, frame),
                    members: b.members,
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
            scripts: Default::default(),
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
