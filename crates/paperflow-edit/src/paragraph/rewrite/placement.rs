//! Some single PDF paths span an entire chart, and an image can cover
//! a page including blank margins. When geometry alone cannot establish
//! clearance, inspect a private render without the selected paragraph.
//! The proposed position still has to pass the normal writer and verifier.
use super::*;

struct Backdrop {
    pixels: native::Pixels,
    width: f32,
    height: f32,
}

impl Backdrop {
    // Measure a continuous band of uniform colour, starting just inside
    // the original block and extending upwards. Never skip over a rule.
    fn clear_top(&self, band: [f32; 4]) -> Option<f32> {
        self.clear_until(band, true)
    }

    fn clear_until(&self, [left, bottom, right, ceiling]: [f32; 4], up: bool) -> Option<f32> {
        if left < 0. || bottom < 0. || right > self.width || right <= left || ceiling <= bottom {
            return None;
        }
        let sx = self.pixels.width as f32 / self.width;
        let sy = self.pixels.height as f32 / self.height;
        let x0 = (left * sx).floor() as usize;
        let x1 = ((right * sx).ceil() as usize).min(self.pixels.width as usize);
        let y0 = ((self.height - ceiling) * sy).floor() as usize;
        let y1 = (((self.height - bottom) * sy).ceil() as usize).min(self.pixels.height as usize);
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        let stride = self.pixels.width as usize * 4;
        let rgba = &self.pixels.rgba;
        let start = (if up { y1 - 1 } else { y0 }) * stride + x0 * 4;
        let sample = rgba.get(start..start + 4)?;
        for i in 0..(y1 - y0) {
            let row = if up { y1 - 1 - i } else { y0 + i };
            let line = rgba.get(row * stride + x0 * 4..row * stride + x1 * 4)?;
            if line
                .as_chunks::<4>()
                .0
                .iter()
                .any(|p| p.iter().zip(sample).any(|(&c, &s)| c.abs_diff(s) > 6))
            {
                return Some(self.height - (row + usize::from(up)) as f32 / sy);
            }
        }
        Some(if up { ceiling.min(self.height) } else { bottom })
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn measured_lift(
    pdfium: &Pdfium,
    source: &[u8],
    frame: Frame,
    original: &[Object],
    block: &Block,
    edit: &Edit,
    conflict: &Conflict,
    cancel: &AtomicBool,
    compose: impl FnOnce(&Edit) -> Result<(Vec<u8>, Option<ProofLayout>)>,
) -> Result<Option<i32>> {
    let o = &block.object;
    let [l, b, r, t] = o.bounds;
    let em = edit.style.points.unwrap_or(o.size);
    let pad = (0.07 * em).max(0.55);
    let target = ((conflict.required - conflict.available) as f32 + pad).ceil();
    if target <= 0. || target > 2.5 * em {
        return Ok(None);
    }
    let (width, height) = frame.size();
    let scale = (2048. / width.max(height)).min(4.);
    if scale * em < 8. {
        return Ok(None);
    }
    let hidden: Vec<_> = block
        .members
        .iter()
        .chain(block.inline.paths.keys())
        .copied()
        .collect();
    let pixels = native::render(
        pdfium,
        source,
        edit.token.page,
        (width * scale).round().clamp(1., 2048.) as u16,
        (height * scale).round().clamp(1., 2048.) as u16,
        &hidden,
        cancel,
    )?;
    let backdrop = Backdrop {
        pixels,
        width,
        height,
    };
    // With a stacked fraction the first collision may be a small
    // subscript. Check the full baseline for taller neighbours as well.
    let target = if !block.inline.paths.is_empty() {
        let lower = [l - pad, (b - 2.5 * em).max(0.), r + pad, b + pad];
        let floor = backdrop.clear_until(lower, false).unwrap_or(b);
        target + (floor - conflict.area[3] as f32).max(0.).ceil()
    } else {
        target
    };
    let band = [l - pad, b + pad, r + pad, t + target + pad];
    let Some(top) = backdrop.clear_top(band) else {
        return Ok(None);
    };
    let lift = (top - t - pad + 0.001).min(target).min(1.65 * em).floor() as i32;
    if lift <= 0 {
        return Ok(None);
    }
    let mut raised = edit.clone();
    raised.style.offset = Some([0., lift as f32]);
    let (candidate, Some(proof)) = compose(&raised)? else {
        return Ok(None);
    };
    // Nonzero movement rewrites the complete paragraph. One object is
    // emitted per drawn run, excluding the caret stops on blank rows.
    let count = proof
        .layout
        .runs
        .iter()
        .filter(|r| !r.range.is_empty())
        .count();
    let objects = native::catalog(pdfium, &candidate, edit.token.page, cancel)?;
    if count == 0 || count > objects.len() {
        return Ok(None);
    }
    let mut ink = [width, height, 0., 0.];
    for drawn in objects.iter().rev().take(count) {
        if drawn.kind != "Text" {
            return Ok(None);
        }
        union(&mut ink, frame.rect_to_display(drawn.bounds));
    }
    // The writer also verifies the translated path on reopening.
    // Include its full span in the same clearance test as the glyphs.
    for (&path, &anchor) in &block.inline.paths {
        let Some(run) = proof.layout.runs.iter().find(|r| r.index == anchor) else {
            return Ok(None);
        };
        let m = original[anchor].matrix;
        let [x, y] = frame.to_display([m[4], m[5]]);
        let (dx, dy) = (run.origin[0] - x, run.origin[1] - y);
        let [l, b, r, t] = frame.rect_to_display(original[path].bounds);
        union(&mut ink, [l + dx, b + dy, r + dx, t + dy]);
    }
    let area = [ink[0] - pad, ink[1] - pad, ink[2] + pad, ink[3] + pad];
    Ok(backdrop
        .clear_top(area)
        .is_some_and(|top| top >= area[3])
        .then_some(lift))
}
