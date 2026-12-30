//! Keep simple text links attached to an unchanged label during a native
//! paragraph reflow. Never edit a shared annotation or its destination.
use super::*;
use lopdf::Dictionary;

fn bounds(doc: &Document, a: &Dictionary, frame: Frame) -> Option<[f32; 4]> {
    let v = pdf::array(pdf::get(doc, a, b"Rect").ok()?).ok()?;
    let mut rect = [0.; 4];
    if v.len() != 4 {
        return None;
    }
    for (n, v) in rect.iter_mut().zip(v) {
        *n = pdf::number(pdf::resolve(doc, v).ok()?).ok()? as f32;
    }
    Some(frame.rect_to_display(rect))
}

fn simple(doc: &Document, annotation: &Dictionary) -> bool {
    if [
        b"QuadPoints".as_slice(),
        b"AP",
        b"AA",
        b"Popup",
        b"StructParent",
        b"IRT",
        b"OC",
    ]
    .iter()
    .any(|key| annotation.has(key))
    {
        return false;
    }
    if annotation.has(b"Dest") && !annotation.has(b"A") {
        return true;
    }
    let Ok(a) = pdf::get(doc, annotation, b"A").and_then(|a| pdf::dict(doc, a)) else {
        return false;
    };
    !a.has(b"Next")
        && matches!(
            a.get(b"S").ok().and_then(|v| v.as_name().ok()),
            Some(b"GoTo" | b"URI")
        )
}

// A single, uniquely covered PDF text object is a reliable anchor. Never
// locate by string search: reference numbers can repeat on the same page.
fn anchor(runs: &[Run], [l, b, r, t]: [f32; 4]) -> Option<usize> {
    let mut found = None;
    for (i, run) in runs.iter().enumerate() {
        let [x, y, u, v] = run.bounds;
        let x_overlap = u.min(r) - x.max(l);
        let y_overlap = v.min(t) - y.max(b);
        if x_overlap < (u - x) * 0.6 || y_overlap < (v - y) * 0.6 || run.range.is_empty() {
            continue;
        }
        if found.is_some()
            || t - b > 2. * run.size
            || x < l - 0.1 * run.size
            || u > r + 0.1 * run.size
            || r - l > u - x + 1.4 * run.size
        {
            return None;
        }
        found = Some(i);
    }
    found
}

fn target(
    old: &Run,
    range: &std::ops::Range<usize>,
    edit: &Edit,
    proof: &ProofLayout,
) -> Option<([f32; 2], f32)> {
    if range.is_empty() || edit.text[range.clone()] != edit.expected[old.range.clone()] {
        return None;
    }
    let runs = &proof.layout.runs;
    let pos = runs.partition_point(|r| r.range.end <= range.start);
    let new = runs.get(pos)?;
    if new.range.start > range.start || new.range.end < range.end || new.stops.is_empty() {
        return None;
    }
    let offset = edit.text[new.range.start..range.start].chars().count();
    let x = new.origin[0] + new.stops.get(offset)?;
    Some(([x, new.origin[1]], new.size / old.size))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn relocate(
    doc: &mut Document,
    page: &mut Dictionary,
    frame: Frame,
    block: &Block,
    objects: &[Object],
    edit: &Edit,
    mut flow: Option<&mut flow::Output>,
    delta: [f32; 2],
    cancel: &AtomicBool,
) -> Result<()> {
    if flow.is_none()
        && (delta == [0.; 2]
            || edit.expected != edit.text
            || edit.style.font.is_some()
            || edit
                .style
                .points
                .is_some_and(|p| (p - block.object.size).abs() > 0.001))
    {
        return Ok(());
    }
    let Ok(raw) = pdf::get(doc, page, b"Annots").and_then(pdf::array) else {
        return Ok(());
    };
    if raw.is_empty() || raw.len() > 4096 {
        return Ok(());
    }
    let layout = Layout::from_block(block, objects, frame);
    let Some(ranges) = layout.styled_ranges(&edit.expected, &edit.text) else {
        return Ok(());
    };
    let mut annots = raw.to_vec();
    let mut changed = false;
    let (w, h) = frame.size();
    let [left, bottom, right, top] = block.object.bounds;
    for value in &mut annots {
        checkpoint(cancel)?;
        let Ok(a) = pdf::dict(doc, value) else {
            continue;
        };
        if !pdf::is_name(a.get(b"Subtype").ok(), b"Link") {
            continue;
        }
        let Some(rect @ [l, b, r, t]) = bounds(doc, a, frame) else {
            continue;
        };
        if r <= left || l >= right || t <= bottom || b >= top || r <= l || t <= b {
            continue;
        }
        let i = anchor(&layout.runs, rect);
        if let Some(output) = flow.as_deref_mut() {
            if let Some(i) = i
                && !output.selected.contains(&layout.runs[i].index)
            {
                continue;
            }
            output.proof.unmapped_links += 1;
        }
        let Some(i) = i else {
            continue;
        };
        if !simple(doc, a) {
            continue;
        }
        let old = &layout.runs[i];
        let ([x, y], scale) = if let Some(f) = &flow {
            let Some(dest) = target(old, &ranges[i], edit, &f.proof) else {
                continue;
            };
            dest
        } else {
            ([old.origin[0] + delta[0], old.origin[1] + delta[1]], 1.)
        };
        let next = [
            x + (l - old.origin[0]) * scale,
            y + (b - old.origin[1]) * scale,
            x + (r - old.origin[0]) * scale,
            y + (t - old.origin[1]) * scale,
        ];
        if !next.iter().all(|n| n.is_finite())
            || next[0] < 0.
            || next[1] < 0.
            || next[2] > w
            || next[3] > h
        {
            continue;
        }
        if let Some(output) = flow.as_deref_mut() {
            output.proof.unmapped_links -= 1;
        }
        if next.iter().zip(rect).all(|(x, y)| (x - y).abs() < 0.01) {
            continue;
        }
        let mut copy = a.clone();
        copy.set(
            "Rect",
            Value::Array(frame.rect_to_user(next).map(Value::Real).into()),
        );
        require(doc.max_id < u32::MAX - 1, "too_many_pdf_objects")?;
        *value = Value::Reference(doc.add_object(copy));
        changed = true;
    }
    if changed {
        page.set("Annots", Value::Array(annots));
    }
    Ok(())
}
