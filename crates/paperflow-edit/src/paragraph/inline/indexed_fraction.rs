//! A variable and the following stacked fraction can each have an upper
//! and a lower index. In the text layer all nine shows are independent.
//! The existing single-index pass may already have normalised some of
//! them, so use the original display coordinates for recognition.

use super::*;

fn indexed(triple: &[Object], em: f32) -> bool {
    let (a, up, down) = (&triple[0], &triple[1], &triple[2]);
    one(a)
        && a.text.trim().starts_with(char::is_alphabetic)
        && (a.size - em).abs() <= 0.06 * em
        && (0.50..=0.82).contains(&(up.size / em))
        && (up.size - down.size).abs() <= 0.06 * em
        && (0.2..=0.65).contains(&((up.matrix[5] - a.matrix[5]) / em))
        && (0.1..=0.5).contains(&((a.matrix[5] - down.matrix[5]) / em))
        && (up.matrix[4] - down.matrix[4]).abs() <= 0.19 * em
        && down.bounds[3] < up.bounds[1]
        && [up, down].iter().all(|o| {
            let text = o.text.trim();
            (1..=2).contains(&text.chars().count())
                && text.chars().all(char::is_alphanumeric)
                && (0.30..=0.90).contains(&((o.matrix[4] - a.matrix[4]) / em))
        })
}

fn rule(group: &[Object], rect: [f32; 4]) -> bool {
    let [l, b, r, t] = rect;
    let (em, y) = (group[0].size, group[0].matrix[5]);
    (0.7..=2.3).contains(&((r - l) / em))
        && (0.0..0.14).contains(&((t - b) / em))
        && (0.1..=0.4).contains(&((b - y) / em))
        && t <= y + 0.45 * em
        && (0.0..=0.65).contains(&((l - group[0].bounds[2]) / em))
        && group[..3].iter().all(|o| o.bounds[2] < l)
        && group[3..]
            .iter()
            .all(|o| o.bounds[0] >= l - 0.05 * em && o.bounds[2] <= r + 0.05 * em)
        && group[3..6].iter().all(|o| o.bounds[1] >= t - 0.03 * em)
        && group[6..].iter().all(|o| o.bounds[3] <= b + 0.03 * em)
        && (0.45..=1.1).contains(&((group[3].matrix[5] - y) / em))
        && (0.45..=1.1).contains(&((y - group[6].matrix[5]) / em))
}

pub(super) fn detect(
    words: &mut [Object],
    objects: &[Object],
    frame: Frame,
    paths: &[(usize, [f32; 4])],
    parts: &mut Parts,
) {
    if paths.is_empty() {
        return;
    }
    for i in 0..words.len().saturating_sub(8) {
        let w = &words[i..i + 9];
        if !one(&w[0])
            || !one(&w[3])
            || !one(&w[6])
            || w[3].matrix[5] < w[0].matrix[5] + 0.38 * w[0].size
            || w[6].matrix[5] > w[0].matrix[5] - 0.38 * w[0].size
            || w.iter().any(|o| parts.pieces.contains_key(&o.index))
        {
            continue;
        }
        let Some(raw) = w
            .iter()
            .map(|o| display(objects[o.index].clone(), frame))
            .collect::<Option<Vec<_>>>()
        else {
            continue;
        };
        let em = raw[0].size;
        let y = raw[0].matrix[5];
        let anchor = raw[3].index;
        if !raw.as_chunks::<3>().0.iter().all(|part| indexed(part, em)) {
            continue;
        }
        // A tall delimiter on the left spans a larger expression and
        // is not part of this group. Do not join across that delimiter.
        let isolated = raw[0]
            .index
            .checked_sub(1)
            .and_then(|n| objects.get(n))
            .is_some_and(|prev| {
                let [_, bottom, right, top] = frame.rect_to_display(prev.bounds);
                prev.kind == "Text"
                    && top - bottom > 1.8 * em
                    && bottom < y
                    && top > y
                    && (-0.1..0.45).contains(&((raw[0].bounds[0] - right) / em))
            });
        // On first write the rule sits between the two shows. Reflow
        // moves only its geometry, so it may precede the rewritten text.
        let start = paths.partition_point(|p| p.1[0] < raw[0].bounds[2]);
        let mut candidates = paths[start..]
            .iter()
            .take(64)
            .take_while(|p| p.1[0] <= raw[0].bounds[2] + em)
            .filter(|&&(id, rect)| !parts.paths.contains_key(&id) && rule(&raw, rect));
        let Some(&(id, rect)) = candidates.next() else {
            continue;
        };
        if candidates.next().is_some()
            || !raw.windows(2).enumerate().all(|(j, p)| {
                p[0].index + 1 == p[1].index
                    || (j == 5 && p[0].index + 1 == id && id + 1 == p[1].index)
            })
        {
            continue;
        }
        parts.paths.insert(id, anchor);
        if isolated {
            parts.isolated_edges.extend([raw[0].index, raw[8].index]);
        } else if let Some(after) = words.get(i + 9)
            && after.index == raw[8].index + 1
            && after.text.trim_start().starts_with('(')
            && (after.size - em).abs() <= 0.06 * em
            && (after.matrix[5] - y).abs() <= 0.06 * em
            && (0.0..0.35).contains(&((after.bounds[0] - rect[2]) / em))
        {
            parts.arguments.insert(after.index);
        }
        words[i..i + 9].clone_from_slice(&raw);
        place(&mut words[i..i + 9], y, em, None, parts);
        // The rule can extend beyond every glyph, especially a narrow
        // denominator. Keep the next open parenthesis clear of the rule.
        if let Some(last) = parts.pieces.get_mut(&raw[8].index) {
            last.step = last.step.max(rect[2] - raw[0].matrix[4] + 0.07 * em);
        }
    }
}
