//! Inline two-level notation. Recognition changes only the disposable
//! grouping copies. The original size, origin and font of every mark stay
//! available for the proof, and a rule remains a real vector path.
use super::*;
mod radicals;
mod terms;
use std::collections::BTreeMap;
mod indexed_fraction;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Piece {
    pub rise: f32,
    pub dx: f32,
    pub step: f32,
    pub previous: Option<usize>,
    root: usize,
    count: usize,
}
impl Piece {
    pub fn prefix(self) -> bool {
        self.count == 1
    }
}
#[derive(Clone, Default)]
pub(super) struct Parts {
    pub pieces: BTreeMap<usize, Piece>,
    // Grouping-only barriers at the outer edges of a delimited term.
    isolated_edges: std::collections::BTreeSet<usize>,
    // A close following parenthesis is the start of this term's argument.
    arguments: std::collections::BTreeSet<usize>,
    // Original path ordinal -> text object carrying it.
    pub paths: BTreeMap<usize, usize>,
}

impl Parts {
    pub fn separated(&self, previous: usize, current: usize) -> bool {
        !self.isolated_edges.is_empty()
            && (self.isolated_edges.contains(&previous) || self.isolated_edges.contains(&current))
            && !self.attached(previous, current)
    }

    pub fn attached(&self, previous: usize, current: usize) -> bool {
        self.pieces
            .get(&current)
            .is_some_and(|p| p.previous == Some(previous))
            || (previous + 1 == current
                && (self.arguments.contains(&current)
                    || self.pieces.get(&previous).is_some_and(|p| p.count == 1)))
    }
    pub fn subset(&self, members: &[usize]) -> Self {
        let mut result = Self::default();
        for &i in members {
            if let Some(&p) = self.pieces.get(&i) {
                result.pieces.insert(i, p);
            }
        }
        if !self.paths.is_empty() {
            let ids: std::collections::BTreeSet<_> = members.iter().copied().collect();
            for (&path, &anchor) in &self.paths {
                if ids.contains(&anchor) {
                    result.paths.insert(path, anchor);
                }
            }
        }
        result
    }
    // A letter typed immediately after a complete radical must not
    // become part of the exponent under the bar. At a word boundary,
    // start an ordinary baseline run with the following operator.
    pub fn ranges(
        &self,
        layout: &Layout,
        edit: &Edit,
    ) -> Result<(Vec<std::ops::Range<usize>>, bool)> {
        let mut ranges = layout
            .styled_ranges(&edit.expected, &edit.text)
            .ok_or_else(|| Error::new("paragraph_reflow"))?;
        let mut shifted = false;
        if !self.paths.is_empty() {
            for (i, pair) in layout.runs.windows(2).enumerate() {
                let first = &pair[0];
                let next = &pair[1];
                if !self
                    .pieces
                    .get(&first.index)
                    .is_some_and(|p| p.count > 1 && p.step > 0.)
                    || self.pieces.contains_key(&next.index)
                    || !matches!(&edit.expected[next.range.clone()], "=" | "+" | "−" | "-")
                    || !edit.expected[first.range.end..next.range.start].contains(' ')
                {
                    continue;
                }
                let original = &edit.expected[first.range.clone()];
                let assigned = &edit.text[ranges[i].clone()];
                if let Some(suffix) = assigned.strip_prefix(original)
                    && !suffix.trim().is_empty()
                    && suffix.chars().all(char::is_alphanumeric)
                    && edit.text[ranges[i].end..ranges[i + 1].start].contains(' ')
                {
                    ranges[i].end = ranges[i].start + original.len();
                    ranges[i + 1].start = ranges[i].end;
                    shifted = true;
                }
            }
        }
        Ok((ranges, shifted))
    }

    pub fn validate(&self, layout: &Layout, edit: &Edit) -> Result<()> {
        if self.pieces.is_empty() && self.paths.is_empty() {
            return Ok(());
        }
        require(edit.style.font.is_none(), "paragraph_notation")?;
        let (ranges, _) = self.ranges(layout, edit)?;
        let mut counts = BTreeMap::<usize, usize>::new();
        for p in self.pieces.values() {
            *counts.entry(p.root).or_default() += 1;
        }
        for (i, (run, range)) in layout.runs.iter().zip(&ranges).enumerate() {
            if let Some(p) = self.pieces.get(&run.index) {
                require(counts[&p.root] == p.count, "paragraph_notation")?;
                if let Some(prev) = p.previous {
                    require(
                        i > 0
                            && layout.runs[i - 1].index == prev
                            && ranges[i - 1].end == range.start
                            && !edit.text[ranges[i - 1].clone()].ends_with(char::is_whitespace)
                            && !edit.text[range.clone()].starts_with(char::is_whitespace),
                        "paragraph_notation",
                    )?;
                }
            } else if !self.paths.values().any(|&a| a == run.index) {
                continue;
            }
            if self.pieces.get(&run.index).is_some_and(|p| p.prefix()) {
                require(
                    ranges.get(i + 1).is_some_and(|next| {
                        next.start == range.end
                            && !edit.text[next.clone()].is_empty()
                            && !edit.text[range.clone()].ends_with(char::is_whitespace)
                            && !edit.text[next.clone()].starts_with(char::is_whitespace)
                    }),
                    "paragraph_notation",
                )?;
            }
            require(
                edit.expected[run.range.clone()] == *edit.text[range.clone()].trim(),
                "paragraph_notation",
            )?;
        }
        Ok(())
    }
}

fn one(o: &Object) -> bool {
    let s = o.text.trim();
    s.chars().count() == 1
        && s.starts_with(|c: char| {
            c.is_alphanumeric() || matches!(c, '∆' | 'Δ' | '+' | '−' | '-' | '∂' | '∞' | '∗')
        })
}

fn place(words: &mut [Object], base: f32, em: f32, anchor: Option<usize>, parts: &mut Parts) {
    let root = words[0].index;
    let left = words
        .iter()
        .map(|o| o.matrix[4])
        .fold(f32::INFINITY, f32::min);
    let right = words
        .iter()
        .map(|o| o.bounds[2])
        .fold(f32::NEG_INFINITY, f32::max);
    let count = words.len();
    let mut previous = anchor;
    for (j, o) in words.iter_mut().enumerate() {
        parts.pieces.insert(
            o.index,
            Piece {
                root,
                count,
                previous,
                rise: o.matrix[5] - base,
                dx: o.matrix[4] - left,
                step: if j + 1 == count {
                    right - left + 0.07 * em
                } else {
                    0.
                },
            },
        );
        previous = Some(o.index);
        // Equal left edges preserve reading order in the stable line sort.
        o.bounds[0] = left;
        o.matrix[5] = base;
        o.size = em;
    }
}

pub(super) fn detect(
    words: &mut [Object],
    objects: &[Object],
    frame: Frame,
    scripts: &BTreeMap<usize, f32>,
) -> Parts {
    let mut parts = Parts::default();
    let mut paths = objects
        .iter()
        .filter(|o| o.kind == "Path" && !o.transparent)
        .map(|o| (o.index, frame.rect_to_display(o.bounds)))
        .collect::<Vec<_>>();
    paths.sort_by(|a, b| a.1[0].total_cmp(&b.1[0]));
    let nearby = |left: f32, right: f32| {
        let first = paths.partition_point(|p| p.1[0] < left);
        let last = paths.partition_point(|p| p.1[0] <= right);
        &paths[first..last.min(first + 64)]
    };
    // Small accent marks are sometimes painted twice (fill and stroke)
    // above one isolated letter. Restrict to a tight band above its ink.
    for o in words.iter() {
        let em = o.size;
        let [l, _, r, t] = o.bounds;
        let s = o.text.trim();
        if s.chars().count() != 1
            || !(s.starts_with(char::is_alphabetic) || s.starts_with(SYMBOL))
            || scripts.contains_key(&o.index)
        {
            continue;
        }
        for &(id, [x, b, u, v]) in nearby(l, r) {
            if u <= r + 0.04 * em
                && (0.05 * em..0.27 * em).contains(&(u - x))
                && (0.05 * em..0.27 * em).contains(&(v - b))
                && b >= t - 0.01 * em
                && b < t + 0.19 * em
                && v <= o.matrix[5] + 0.93 * em
                && x > l + 0.12 * em
            {
                // Only attach contours belonging to the isolated letter.
                // A reflow can place the contour earlier in the stream.
                if (id > o.index && id - o.index <= 2) || o.font.contains("MSTT") {
                    parts.paths.insert(id, o.index);
                }
            }
        }
    }
    // Raised footnote labels often precede the first word of the
    // note. In a temperature the small raised o belongs to the unit.
    for i in 0..words.len().saturating_sub(1) {
        let o = &words[i];
        let next = &words[i + 1];
        let em = next.size;
        let base = next.matrix[5];
        let s = o.text.trim();
        let following = next.text.trim_start();
        let unit = matches!(s, "o" | "о" | "°")
            && following.starts_with(['C', 'С', 'F'])
            && i > 0
            && words[i - 1]
                .text
                .trim_end()
                .ends_with(|c: char| c.is_ascii_digit());
        let note = s.starts_with(char::is_lowercase)
            && following.starts_with(char::is_uppercase)
            && following.chars().count() >= 5
            && (i == 0 || (words[i - 1].matrix[5] - base).abs() > 0.9 * em);
        // Some press PDFs draw a raised quotation glyph on a lowered
        // baseline to produce the opening low quote. Its ink sits beside
        // the first letter, even though its origin is much further down.
        let low_quote = matches!(s, "”" | "“" | "’" | "‘")
            && following.starts_with(char::is_alphabetic)
            && (0.92..=1.08).contains(&(o.size / em))
            && (-0.74..=-0.35).contains(&((o.matrix[5] - base) / em))
            && o.bounds[1] >= base - 0.24 * em
            && o.bounds[3] < base + 0.22 * em;
        if (low_quote
            || ((unit || note)
                && one(o)
                && (0.46..=0.76).contains(&(o.size / em))
                && (0.26..0.65).contains(&((o.matrix[5] - base) / em))))
            && o.index + 1 == next.index
            && !scripts.contains_key(&o.index)
            && !scripts.contains_key(&next.index)
            && (-0.05..=0.1).contains(&((next.bounds[0] - o.bounds[2]) / em))
        {
            place(&mut words[i..i + 1], base, em, None, &mut parts);
        }
    }
    indexed_fraction::detect(words, objects, frame, &paths, &mut parts);
    // A compact fraction has a rule entirely between a numerator of one
    // or two glyphs and a denominator. Both sides must fit the same rule.
    for i in 1..words.len().saturating_sub(2) {
        let anchor = &words[i - 1];
        let base = anchor.matrix[5];
        let em = anchor.size;
        if parts.pieces.contains_key(&anchor.index) || scripts.contains_key(&anchor.index) {
            continue;
        }
        for count in [3, 2] {
            if i + count >= words.len() {
                continue;
            }
            let group = &words[i..i + count];
            let after = &words[i + count];
            let lower = group.last().unwrap();
            let top = &group[0];
            if group.iter().any(|o| {
                !one(o)
                    || !(0.5..=0.85).contains(&(o.size / em))
                    || scripts.contains_key(&o.index)
                    || parts.pieces.contains_key(&o.index)
            }) || (after.matrix[5] - base).abs() > 0.12 * em
                || (after.size / em - 1.).abs() > 0.16
                || !(0.23..0.82).contains(&((top.matrix[5] - base) / em))
                || !(0.12..0.62).contains(&((base - lower.matrix[5]) / em))
                || group[..count - 1]
                    .iter()
                    .any(|o| (o.matrix[5] - top.matrix[5]).abs() > 0.05 * em)
                || !(0.0..0.85).contains(&((top.bounds[0] - anchor.bounds[2]) / em))
            {
                continue;
            }
            let Some(&(id, _)) = nearby(top.bounds[0] - em, top.bounds[0] + 0.06 * em)
                .iter()
                .find(|&&(id, [l, b, r, t])| {
                    !parts.paths.contains_key(&id)
                        && (0.3..=2.2).contains(&((r - l) / em))
                        && t - b < 0.13 * em
                        && b > base + 0.03 * em
                        && t < base + 0.46 * em
                        && lower.bounds[3] <= b + 0.03 * em
                        && (0.0..0.8).contains(&((after.bounds[0] - r) / em))
                        && group[..count - 1]
                            .iter()
                            .all(|o| o.bounds[1] >= t - 0.03 * em)
                        && group
                            .iter()
                            .all(|o| o.bounds[0] >= l - 0.05 * em && o.bounds[2] <= r + 0.05 * em)
                })
            else {
                continue;
            };
            parts.paths.insert(id, top.index);
            place(&mut words[i..i + count], base, em, None, &mut parts);
            break;
        }
    }
    // The first script was already matched to a base. Attach a second
    // one only across the baseline and in the very same horizontal slot.
    for i in 1..words.len().saturating_sub(1) {
        let a = &words[i - 1];
        let b = &words[i];
        let c = &words[i + 1];
        let Some(&rise) = scripts.get(&b.index) else {
            continue;
        };
        let em = a.size;
        let base = a.matrix[5];
        let dy = c.matrix[5] - base;
        let Some(real) = display(objects[b.index].clone(), frame) else {
            continue;
        };
        if a.index + 1 == b.index
            && !parts.pieces.contains_key(&a.index)
            && !parts.pieces.contains_key(&b.index)
            && b.index + 1 == c.index
            && one(b)
            && one(c)
            && rise * dy < 0.
            && (0.12..=0.62).contains(&(dy.abs() / em))
            && (real.size - c.size).abs() <= em * 0.1
            && (b.matrix[4] - c.matrix[4]).abs() <= 0.17 * em
            && (b.bounds[3] <= c.bounds[1] || c.bounds[3] <= b.bounds[1])
            && !scripts.contains_key(&c.index)
            && !parts.pieces.contains_key(&c.index)
        {
            let anchor = a.index;
            words[i] = real;
            place(&mut words[i..=i + 1], base, em, Some(anchor), &mut parts);
        }
    }
    radicals::detect(words, objects, frame, scripts, &mut parts);
    terms::detect(words, objects, frame, scripts, &paths, &mut parts);
    parts
}
