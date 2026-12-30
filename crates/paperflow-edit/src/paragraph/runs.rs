use super::*;
use std::ops::Range;

/// Byte offsets refer to the displayed paragraph, including synthetic spaces.
#[derive(Clone, Debug)]
pub struct Run {
    pub index: usize,
    pub range: Range<usize>,
    pub bounds: [f32; 4],
    pub origin: [f32; 2],
    pub size: f32,
    pub font: String,
    pub fill: [u8; 4],
    /// Original glyph origins, relative to the left ink edge.
    pub stops: Vec<f32>,
}
#[derive(Clone, Debug, Default)]
pub struct Layout {
    pub runs: Vec<Run>,
    // Index of the line-final run and byte position of a literal '-' or
    // ambiguous separator. Never scan ordinary punctuation inside a line.
    pub(super) review: Vec<(usize, usize)>,
}

// Some legacy fonts report punctuation instead of Cyrillic letters.
// Do not guess the spelling. A literal line-final hyphen can still be
// inspected and deleted explicitly; an unknown space needs more evidence.
fn reviewable(text: &str, at: usize) -> bool {
    match text.as_bytes().get(at) {
        Some(b'-') => {
            text[..at].ends_with(|c: char| !c.is_whitespace())
                && text[at + 1..].starts_with(|c: char| !c.is_whitespace())
        }
        Some(b' ') => {
            text[..at].ends_with(char::is_alphabetic)
                && text[at + 1..].starts_with(char::is_lowercase)
        }
        _ => false,
    }
}

impl Layout {
    pub(super) fn from_block(b: &Block, objects: &[Object], frame: Frame) -> Self {
        let mut runs = Vec::with_capacity(b.members.len());
        let mut at = 0;
        for &index in &b.members {
            let Some(o) = objects.get(index).cloned().and_then(|o| display(o, frame)) else {
                return Self::default();
            };
            let text = o.text.trim();
            let text = if b.joins.contains(&index) {
                text.strip_suffix('-').unwrap_or(text)
            } else {
                text
            };
            let rest = &b.object.text[at..];
            let start = at + rest.len() - rest.trim_start().len();
            if !b.object.text[start..].starts_with(text) {
                return Self::default();
            }
            at = start + text.len();
            runs.push(Run {
                index,
                range: start..at,
                bounds: o.bounds,
                origin: [o.matrix[4], o.matrix[5]],
                size: o.size,
                font: o.font,
                fill: o.fill,
                stops: vec![],
            });
        }
        let mut review = Vec::new();
        for (i, pair) in runs.windows(2).enumerate() {
            let (left, right) = (&pair[0], &pair[1]);
            if left.origin[1] - right.origin[1] < left.size * 0.68 || b.joins.contains(&left.index)
            {
                continue;
            }
            let end = left.range.end;
            let text = &b.object.text;
            let offset = if text[..end].ends_with('-') {
                end - 1
            } else if objects[left.index].text.trim_end().ends_with('\u{1b}')
                && right.range.start == end + 1
                && text.as_bytes().get(end) == Some(&b' ')
            {
                end
            } else {
                continue;
            };
            if reviewable(text, offset) {
                review.push((i, offset));
            }
        }
        Self { runs, review }
    }
    fn mapped_separator(
        &self,
        i: usize,
        at: usize,
        before: &str,
        after: &str,
        ranges: &[Range<usize>],
    ) -> Option<usize> {
        let pos = ranges
            .get(i)?
            .end
            .checked_sub(self.runs.get(i)?.range.end.checked_sub(at)?)?;
        (after.as_bytes().get(pos)? == before.as_bytes().get(at)? && reviewable(after, pos))
            .then_some(pos)
    }
    /// Review one ambiguous line ending at a time in the live draft.
    pub fn review_offsets(&self, before: &str, after: &str) -> Vec<i32> {
        if self.review.is_empty() {
            return vec![];
        }
        let Some(ranges) = self.styled_ranges(before, after) else {
            return vec![];
        };
        self.review
            .iter()
            .filter_map(|&(i, at)| {
                self.mapped_separator(i, at, before, after, &ranges)
                    .map(|p| p as i32)
            })
            .collect()
    }
    pub(super) fn edits_join(&self, block: &Block, edit: &Edit, ranges: &[Range<usize>]) -> bool {
        if self.review.iter().any(|&(i, at)| {
            self.mapped_separator(i, at, &edit.expected, &edit.text, ranges)
                .is_none()
        }) {
            return true;
        }
        // Resizing or replacing a base alone would leave the index in
        // its old position. Recompose the pair with its relative size.
        if !block.scripts.is_empty()
            && (edit
                .style
                .points
                .is_some_and(|p| (p - block.object.size).abs() > 0.001)
                || self
                    .runs
                    .iter()
                    .zip(ranges)
                    .enumerate()
                    .any(|(i, (run, range))| {
                        (block.scripts.contains_key(&run.index)
                            || self
                                .runs
                                .get(i + 1)
                                .is_some_and(|next| block.scripts.contains_key(&next.index)))
                            && edit.expected[run.range.clone()] != edit.text[range.clone()]
                    }))
        {
            return true;
        }
        !block.joins.is_empty()
            && self
                .runs
                .iter()
                .zip(ranges)
                .enumerate()
                .any(|(i, (run, range))| {
                    (block.joins.contains(&run.index)
                        || (i > 0 && block.joins.contains(&self.runs[i - 1].index)))
                        && edit.expected[run.range.clone()] != edit.text[range.clone()]
                })
    }
    pub fn mixed(&self) -> bool {
        self.runs.windows(2).any(|p| {
            p[0].font != p[1].font || (p[0].size - p[1].size).abs() > 0.02 || p[0].fill != p[1].fill
        })
    }
    /// Preserve boundaries even when several independent words are edited.
    /// Separators added during grouping have no PDF object of their own.
    pub fn ranges(&self, before: &str, after: &str) -> Option<Vec<Range<usize>>> {
        if after.contains('\n') {
            return None;
        }
        self.styled_ranges(before, after)
    }
    pub(super) fn styled_ranges(&self, before: &str, after: &str) -> Option<Vec<Range<usize>>> {
        if self.runs.is_empty() {
            return None;
        }
        let map = boundaries(before, after)?;
        let mut prev = 0;
        let mut ranges = Vec::<Range<usize>>::with_capacity(self.runs.len());
        for run in &self.runs {
            let mut start = *map.get(run.range.start)?;
            let end = *map.get(run.range.end)?;
            if start > prev {
                let gap = after.get(prev..start)?;
                if !gap.trim().is_empty() {
                    // Insertion at the start of a run after an inferred word space.
                    start = prev + gap.len() - gap.trim_start().len();
                }
            }
            if start < prev || after.get(start..end).is_none() {
                return None;
            }
            ranges.push(start..end);
            prev = end;
        }
        ranges.last_mut()?.end = after.len();
        Some(ranges)
    }
}

// Trim shared ends first. A local change in a 30 KiB block only needs a
// distance matrix for the changed middle, bounded even for a large paste.
fn boundaries(old: &str, new: &str) -> Option<Vec<usize>> {
    let a: Vec<_> = old.chars().collect();
    let b: Vec<_> = new.chars().collect();
    let x: Vec<_> = old
        .char_indices()
        .map(|(i, _)| i)
        .chain([old.len()])
        .collect();
    let y: Vec<_> = new
        .char_indices()
        .map(|(i, _)| i)
        .chain([new.len()])
        .collect();
    let left = a.iter().zip(&b).take_while(|(c, d)| c == d).count();
    let right = a[left..]
        .iter()
        .rev()
        .zip(b[left..].iter().rev())
        .take_while(|(c, d)| c == d)
        .count();
    let mut result = vec![0; old.len() + 1];
    for i in 0..=left {
        result[x[i]] = y[i];
    }
    for i in 0..=right {
        result[x[a.len() - i]] = y[b.len() - i];
    }
    let (a, b) = (&a[left..a.len() - right], &b[left..b.len() - right]);
    let (mut i, mut j) = (a.len(), b.len());
    let stride = j + 1;
    let count = (i + 1) * stride;
    if count > 2_000_000 {
        return None;
    }
    let mut cost = vec![0u32; count];
    for (col, c) in cost[..stride].iter_mut().enumerate() {
        *c = col as u32;
    }
    for row in 1..=i {
        let start = row * stride;
        cost[start] = row as u32;
        for col in 1..=j {
            let k = start + col;
            cost[k] = (cost[k - 1].min(cost[k - stride]) + 1)
                .min(cost[k - stride - 1] + u32::from(a[row - 1] != b[col - 1]));
        }
    }
    while i > 0 {
        result[x[left + i]] = y[left + j];
        let k = i * stride + j;
        if j > 0 && cost[k] == cost[k - stride - 1] + u32::from(a[i - 1] != b[j - 1]) {
            i -= 1;
            j -= 1;
        } else if cost[k] == cost[k - stride] + 1 {
            i -= 1;
        } else {
            j -= 1;
        }
    }
    // Text inserted after a space inherits the following style.
    if left > 0 && old[..x[left]].ends_with(char::is_whitespace) {
        result[x[left]] = y[left];
    }
    result[0] = 0;
    Some(result)
}

/// Take positions directly from PDFium rather than re-shaping the paragraph
/// with a Windows font. Missing or reordered glyphs use proportional hits.
pub(super) fn stops(
    pdfium: &Pdfium,
    bytes: &[u8],
    page: u32,
    frame: Frame,
    entries: &[Entry],
    masks: &mut [Mask],
    cancel: &AtomicBool,
) -> Result<()> {
    let doc = native::document(pdfium, bytes)?;
    let Ok(sheet) = doc.pages().get((page - 1) as i32) else {
        return Ok(());
    };
    let Ok(text) = sheet.text() else {
        return Ok(());
    };
    let chars = text.chars();
    if chars.len() > 65536 {
        return Ok(());
    }
    let mut lines = std::collections::BTreeMap::<i32, Vec<(f32, char)>>::new();
    for glyph in chars.iter() {
        checkpoint(cancel)?;
        if let (Ok((x, y)), Some(c)) = (glyph.origin(), glyph.unicode_char()) {
            let [x, y] = frame.to_display([x.value, y.value]);
            if x.is_finite() && y.is_finite() {
                lines
                    .entry((y * 10.).round() as i32)
                    .or_default()
                    .push((x, c));
            }
        }
    }
    for line in lines.values_mut() {
        line.sort_by(|a, b| a.0.total_cmp(&b.0));
    }
    for (entry, mask) in entries.iter().zip(masks) {
        for run in &mut mask.layout.runs {
            let Some(line) = lines.get(&((run.origin[1] * 10.).round() as i32)) else {
                continue;
            };
            let start = line.partition_point(|(x, _)| *x < run.origin[0] - 0.2);
            let visible = &entry.object.text[run.range.clone()];
            let mut glyphs = line[start..].iter().peekable();
            while glyphs.peek().is_some_and(|(_, c)| c.is_whitespace()) {
                glyphs.next();
            }
            let mut locations = Vec::new();
            for c in visible.chars() {
                let Some(&(x, g)) = glyphs.next() else { break };
                if c != g && !(c.is_whitespace() && g.is_whitespace()) {
                    break;
                }
                locations.push(x - run.bounds[0]);
            }
            if locations.len() == visible.chars().count()
                && locations
                    .last()
                    .is_some_and(|v| *v < run.bounds[2] - run.bounds[0])
            {
                locations.push(run.bounds[2] - run.bounds[0]);
                run.stops = locations;
            }
        }
    }
    Ok(())
}
