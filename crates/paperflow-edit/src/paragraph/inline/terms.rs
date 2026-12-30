//! Some equation exporters group shows by font rather than reading order.
//! In particular, one show can carry *all* lower indices of an equality.
//! Preserve the individual shows, including their spacing, as one term.
use super::*;

fn short(o: &Object) -> bool {
    let mut chars = o.text.trim().chars().filter(|c| !c.is_whitespace());
    let mut n = 0;
    chars.all(|c| {
        n += 1;
        n <= 4
            && (c.is_alphanumeric()
                || matches!(c, '=' | '+' | '°' | '\u{f02b}' | '\u{f03d}' | '\u{f072}'))
    }) && n != 0
}

fn equality(group: &[Object]) -> Option<(f32, f32, Option<[f32; 2]>)> {
    let sign = group.iter().find(|o| o.text.contains(['=', '\u{f03d}']))?;
    let em = sign.size;
    let base = sign.matrix[5];
    if sign.bounds[2] - sign.bounds[0] < 1.5 * em || !group.iter().all(short) {
        return None;
    }
    let mut indices = 0;
    let mut left = f32::INFINITY;
    let mut right = f32::NEG_INFINITY;
    let mut end = None;
    let mut spans = 0;
    for o in group {
        left = left.min(o.bounds[0]);
        right = right.max(o.bounds[2]);
        let ratio = o.size / em;
        let rise = (o.matrix[5] - base) / em;
        if (0.50..=0.82).contains(&ratio) && (0.15..=0.56).contains(&rise.abs()) {
            indices += 1;
        } else if (0.94..=1.06).contains(&ratio) && rise.abs() < 0.06 {
            if o.bounds[0] > sign.bounds[2] + 0.45 * em {
                end = Some([sign.bounds[2], o.bounds[0]]);
            }
        } else {
            return None;
        }
        if o.bounds[2] - o.bounds[0] > 1.4 * em {
            spans += 1;
        }
    }
    if !(1..=2).contains(&indices)
        || right - left > 5.2 * em
        || (spans < 2 && !sign.text.contains('°'))
    {
        return None;
    }
    // Require overlapping horizontal projections, not four unrelated
    // short labels or an equation number at the edge of a column.
    if group
        .iter()
        .any(|o| o.bounds[2] < sign.bounds[0] - 0.18 * em || o.bounds[0] > sign.bounds[2] + em)
    {
        return None;
    }
    Some((base, em, end))
}

pub(super) fn detect(
    words: &mut [Object],
    objects: &[Object],
    frame: Frame,
    scripts: &BTreeMap<usize, f32>,
    paths: &[(usize, [f32; 4])],
    parts: &mut Parts,
) {
    for group in words
        .windows(4)
        .enumerate()
        .filter_map(|(i, g)| {
            (g.iter().any(|o| o.text.contains(['=', '\u{f03d}']))
                && g.iter().all(short)
                && g.windows(2).all(|p| p[0].index + 1 == p[1].index))
            .then_some(i)
        })
        .collect::<Vec<_>>()
    {
        let w = &mut words[group..group + 4];
        if w.iter().any(|o| parts.pieces.contains_key(&o.index)) {
            continue;
        }
        let Some(mut raw) = w
            .iter()
            .map(|o| display(objects[o.index].clone(), frame))
            .collect::<Option<Vec<_>>>()
        else {
            continue;
        };
        let Some((base, em, slash)) = equality(&raw) else {
            continue;
        };
        raw.sort_by(|a, b| a.matrix[4].total_cmp(&b.matrix[4]));
        if let Some([l, r]) = slash {
            let at = paths.partition_point(|p| p.1[0] < l);
            let mut candidates =
                paths[at..]
                    .iter()
                    .take_while(|p| p.1[0] < r)
                    .filter(|(id, [x, b, z, t])| {
                        *z < r
                            && (0.2..=0.6).contains(&((*z - *x) / em))
                            && *b < base
                            && *t > base
                            && (0.8..=1.3).contains(&((*t - *b) / em))
                            && !parts.paths.contains_key(id)
                    });
            let Some(&(path, _)) = candidates.next() else {
                continue;
            };
            if candidates.next().is_some() {
                continue;
            }
            parts.paths.insert(path, raw[0].index);
        }
        w.clone_from_slice(&raw);
        place(w, base, em, None, parts);
    }
    // A one-letter base may be painted after its own subscript(s).
    // Only touch a tight, directly neighbouring slot. Do not recruit
    // letters already identified as a different script or notation.
    for i in 1..words.len() {
        let a = &words[i];
        if !one(a)
            || !a.text.trim().starts_with(char::is_alphabetic)
            || parts.pieces.contains_key(&a.index)
            || scripts.contains_key(&a.index)
        {
            continue;
        }
        let (em, base) = (a.size, a.matrix[5]);
        let mut start = i;
        let mut x = a.bounds[2];
        let mut lower = None::<f32>;
        for j in (i.saturating_sub(2)..i).rev() {
            let mark = &words[j];
            if mark.index + 1 != words[j + 1].index
                || parts.pieces.contains_key(&mark.index)
                || scripts.contains_key(&mark.index)
                || !one(mark)
                || !mark.text.trim().starts_with(char::is_alphanumeric)
                || !(0.45..=0.80).contains(&(mark.size / em))
                || !(0.13..=0.4).contains(&((base - mark.matrix[5]) / em))
                || lower.is_some_and(|y| (mark.matrix[5] - y).abs() > 0.05 * em)
                || mark.bounds[0] < a.matrix[4] + 0.12 * em
                || (mark.bounds[0] - x).abs() > 0.3 * em
            {
                break;
            }
            lower = Some(mark.matrix[5]);
            x = mark.bounds[0];
            start = j;
        }
        // A numeric value on the far side of the equals sign can be
        // emitted with the subscript before the italic base.
        if start == i && i >= 2 && i + 1 < words.len() && words[i + 1].text.trim() == "=" {
            let mark = &words[i - 2];
            let value = &words[i - 1];
            if mark.index + 2 == a.index
                && value.index + 1 == a.index
                && !parts.pieces.contains_key(&mark.index)
                && !scripts.contains_key(&mark.index)
                && value.text.trim().starts_with(|c: char| c.is_ascii_digit())
                && value.bounds[0] > words[i + 1].bounds[2]
                && words[i + 1].bounds[0] > mark.bounds[2]
                && one(mark)
                && mark.text.trim().starts_with(|c: char| c.is_ascii_digit())
                && (0.45..=0.8).contains(&(mark.size / em))
                && (0.13..=0.4).contains(&((base - mark.matrix[5]) / em))
                && (mark.bounds[0] - a.bounds[2]).abs() <= 0.11 * em
            {
                words.swap(i - 2, i - 1);
                start = i - 1;
            }
        }
        if start == i || (words[start].bounds[0] - words[i].bounds[2]).abs() > 0.11 * em {
            continue;
        }
        words[start..=i].rotate_right(1);
        place(&mut words[start..=i], base, em, None, parts);
    }
}
