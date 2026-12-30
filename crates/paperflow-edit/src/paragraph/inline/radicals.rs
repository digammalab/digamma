//! Compact radicals whose sign is a glyph and whose bar is a separate
//! vector path. The path can be much earlier in the stream after reflow.
use super::*;

fn sign(o: &Object) -> bool {
    o.text.trim() == "√"
        // Some MTEX fonts omit ToUnicode for the large root. Only consider
        // their code 2 with the same strict geometry as a real radical.
        || (o.text.trim() == "\u{2}" && o.font.rsplit('+').next()==Some("MTEX"))
}

fn rule(root: &Object, [l, b, r, t]: [f32; 4]) -> bool {
    let em = root.size;
    let [x, bottom, right, top] = root.bounds;
    (0.55..1.1).contains(&((right - x) / em))
        && (0.8..2.2).contains(&((top - bottom) / em))
        && (0.3..6.).contains(&((r - l) / em))
        && (0.0..0.14).contains(&((t - b) / em))
        && ((l - right) / em).abs() <= 0.12
        && ((t - top) / em).abs() < 0.08
        && ((b - root.matrix[5]) / em).abs() < 0.09
}

fn radicand(
    root: &Object,
    words: &[Object],
    objects: &[Object],
    frame: Frame,
    bar: usize,
    [l, b, r, _]: [f32; 4],
    parts: &Parts,
) -> Option<Vec<Object>> {
    let em = root.size;
    let mut raw = vec![root.clone()];
    // On the original page only the rule may intervene. The shapes
    // inside the root may include raised and lowered text in one slot.
    let start = root.index + 1 + usize::from(bar == root.index + 1);
    let mut edge = l;
    for (next, word) in (start..).zip(words.iter().take(13)) {
        let o = display(objects[word.index].clone(), frame)?;
        let [x, low, right, top] = o.bounds;
        if x >= r - 0.01 * em || top < root.bounds[1] || low > b {
            break;
        }
        if o.index != next
            || x < l - 0.08 * em
            || right > r + 0.04 * em
            || low < root.bounds[1] - 0.03 * em
            || top > b
            || x > edge + 0.58 * em
            || !(0.5..=1.05).contains(&(o.size / em))
            || !one(&o)
            || parts.paths.values().any(|&a| a == o.index)
        {
            return None;
        }
        edge = edge.max(right);
        raw.push(o);
    }
    let first = raw.get(1)?;
    if raw.len() > 13
        || (first.matrix[4] - l).abs() > 0.14 * em
        || (first.size - em).abs() > 0.08 * em
        || r - edge > 0.22 * em
        || !(0.66..1.65).contains(&((b - first.matrix[5]) / em))
    {
        return None;
    }
    // Supersede an earlier double-index match only as a whole.
    for o in &raw {
        if let Some(p) = parts.pieces.get(&o.index) {
            let count = raw
                .iter()
                .filter(|w| parts.pieces.get(&w.index).is_some_and(|q| q.root == p.root))
                .count();
            if p.count != count
                || p.previous
                    .is_some_and(|a| !raw.iter().any(|w| w.index == a))
            {
                return None;
            }
        }
    }
    Some(raw)
}

pub(super) fn detect(
    words: &mut [Object],
    objects: &[Object],
    frame: Frame,
    _scripts: &BTreeMap<usize, f32>,
    parts: &mut Parts,
) {
    if !words.iter().any(|w| sign(&objects[w.index])) {
        return;
    }
    let mut paths = objects
        .iter()
        .filter(|p| p.kind == "Path" && !p.transparent)
        .map(|p| (p.index, frame.rect_to_display(p.bounds)))
        .collect::<Vec<_>>();
    paths.sort_by(|a, b| a.1[0].total_cmp(&b.1[0]));
    for i in 0..words.len().saturating_sub(1) {
        let o = &objects[words[i].index];
        if !sign(o) {
            continue;
        }
        let Some(root) = display(o.clone(), frame) else {
            continue;
        };
        let em = root.size;
        let start = paths.partition_point(|p| p.1[0] < root.bounds[2] - 0.13 * em);
        let mut candidates = paths[start..]
            .iter()
            .take_while(|p| p.1[0] < root.bounds[2] + 0.13 * em)
            .filter(|&&(id, rect)| !parts.paths.contains_key(&id) && rule(&root, rect));
        let Some(&(id, rect)) = candidates.next() else {
            continue;
        };
        if candidates.next().is_some() {
            continue;
        }
        let Some(raw) = radicand(&root, &words[i + 1..], objects, frame, id, rect, parts) else {
            continue;
        };
        let group = &mut words[i..i + raw.len()];
        group.clone_from_slice(&raw);
        parts.paths.insert(id, root.index);
        place(group, raw[1].matrix[5], em, None, parts);
        if let Some(p) = parts.pieces.get_mut(&group.last().unwrap().index) {
            p.step = p.step.max(rect[2] - root.matrix[4] + 0.04 * em);
        }
    }
}
