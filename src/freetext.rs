//! Display-only Arabic FreeText fallback. No document objects are changed.
use crate::document_reader::RenderSize;
use parley::{Alignment, FontContext, Layout, LayoutContext, PositionedLayoutItem, StyleProperty};
use pdfium_render::prelude::*;
use swash::{
    FontRef,
    scale::{Render, ScaleContext, Source},
};

pub(super) struct Mask {
    left: usize,
    top: usize,
    width: usize,
    alpha: Vec<u8>,
}
impl Mask {
    pub(super) fn paint(self, rgba: &mut [u8], stride: usize) {
        for (row, line) in self.alpha.chunks_exact(self.width).enumerate() {
            let start = ((row + self.top) * stride + self.left) * 4;
            for (p, &alpha) in rgba[start..].as_chunks_mut::<4>().0.iter_mut().zip(line) {
                for channel in &mut p[..3] {
                    *channel = ((u16::from(*channel) * u16::from(255 - alpha) + 127) / 255) as u8;
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Area {
    x: i32,
    y: i32,
    right: i32,
    bottom: i32,
}

impl Area {
    fn separate(self, other: Self) -> bool {
        // Leave two device pixels between bounds for antialiased edges.
        self.right.saturating_add(2) < other.x
            || other.right.saturating_add(2) < self.x
            || self.bottom.saturating_add(2) < other.y
            || other.bottom.saturating_add(2) < self.y
    }
    fn dimensions(self, size: RenderSize) -> Option<(usize, usize)> {
        if self.x < 0
            || self.y < 0
            || self.right > size.width as i32
            || self.bottom > size.height as i32
            || self.right <= self.x
            || self.bottom <= self.y
        {
            return None;
        }
        let width = (self.right - self.x) as usize;
        let height = (self.bottom - self.y) as usize;
        (width >= 12 && height >= 6).then_some((width, height))
    }
}

pub(super) struct Plan {
    count: usize,
    masks: Vec<(usize, Mask)>,
}

impl Plan {
    pub(super) fn single(&self) -> bool {
        self.count == 1
    }

    /// The active reader must never see temporary visibility flags. Reopen
    /// the identical byte slice on its owner thread and discard it after render.
    pub(super) fn mixed_pixels(
        &self,
        pdfium: &Pdfium,
        bytes: &[u8],
        index: i32,
        size: RenderSize,
    ) -> Option<Vec<u8>> {
        let copy = pdfium.load_pdf_from_byte_slice(bytes, None).ok()?;
        let page = copy.pages().get(index).ok()?;
        let notes = page.annotations();
        if notes.len() != self.count {
            return None;
        }
        for (slot, _) in &self.masks {
            let mut note = notes.get(*slot).ok()?;
            if note.annotation_type() != PdfPageAnnotationType::FreeText || note.is_hidden() {
                return None;
            }
            note.set_is_hidden(true).ok()?;
            if !note.is_hidden() {
                return None;
            }
        }
        let config = PdfRenderConfig::new().set_fixed_size(size.width as i32, size.height as i32);
        let bitmap = page.render_with_config(&config).ok()?;
        if bitmap.width() != size.width as i32 || bitmap.height() != size.height as i32 {
            return None;
        }
        let pixels = bitmap.as_rgba_bytes();
        (pixels.len() == size.width as usize * size.height as usize * 4).then_some(pixels)
    }

    pub(super) fn paint(self, rgba: &mut [u8], stride: usize) {
        for (_, mask) in self.masks {
            mask.paint(rgba, stride);
        }
    }
}

pub(super) fn prepare(
    page: &PdfPage<'_>,
    index: usize,
    bytes: &[u8],
    size: RenderSize,
) -> Option<Plan> {
    use paperflow_edit::freetext::{
        MAX_ANNOTATIONS, MAX_REPLACEMENTS, arabic_candidate, plain_arabic_sizes,
    };
    let annotations = page.annotations();
    let count = annotations.len();
    if !(1..=MAX_ANNOTATIONS).contains(&count) {
        return None;
    }
    let mut candidates = Vec::new();
    for slot in 0..count {
        let note = annotations.get(slot).ok()?;
        if note.annotation_type() == PdfPageAnnotationType::FreeText
            && !note.is_hidden()
            && !note.is_printable_but_not_viewable()
            && let Some(text) = note.contents()
            && arabic_candidate(&text)
        {
            if candidates.len() >= MAX_REPLACEMENTS {
                return None;
            }
            candidates.push((slot, text));
        }
    }
    let accepted = plain_arabic_sizes(bytes, index, count, &candidates)?;
    if accepted.is_empty() {
        return None;
    }
    let config = PdfRenderConfig::new().set_fixed_size(size.width as i32, size.height as i32);
    let mut areas = Vec::with_capacity(count);
    for slot in 0..count {
        let note = annotations.get(slot).ok()?;
        let bounds = note.bounds().ok()?;
        let (x, y) = page
            .points_to_pixels(bounds.left(), bounds.top(), &config)
            .ok()?;
        let (right, bottom) = page
            .points_to_pixels(bounds.right(), bounds.bottom(), &config)
            .ok()?;
        if x >= right || y >= bottom {
            return None;
        }
        areas.push(Area {
            x,
            y,
            right,
            bottom,
        });
    }
    let mut masks = Vec::new();
    let mut remaining = 4_194_304usize;
    let mut glyph_budget = 16 * 1024 * 1024usize;
    for (slot, points) in accepted {
        let area = areas[slot];
        if areas
            .iter()
            .enumerate()
            .any(|(i, &other)| i != slot && !area.separate(other))
        {
            continue;
        }
        let Some((width, height)) = area.dimensions(size) else {
            continue;
        };
        let len = width.checked_mul(height)?;
        remaining = remaining.checked_sub(len)?;
        let contents = &candidates.iter().find(|(i, _)| *i == slot)?.1;
        let text = contents.replace("\r\n", "\n").replace('\r', "\n");
        let text = text.trim();
        if text.lines().count() > 64 {
            continue;
        }
        let mut mask = Mask {
            left: area.x as usize,
            top: area.y as usize,
            width,
            alpha: vec![0; len],
        };
        let pixels = points * size.height as f32 / page.height().value;
        if FONTS
            .with(|fonts| mask.shape(&mut fonts.borrow_mut(), text, pixels, &mut glyph_budget))
            .is_some()
        {
            masks.push((slot, mask));
        }
    }
    (!masks.is_empty()).then_some(Plan { count, masks })
}
thread_local! {
    static FONTS: std::cell::RefCell<FontContext> = std::cell::RefCell::new(FontContext::new());
}

impl Mask {
    fn shape(
        &mut self,
        fonts: &mut FontContext,
        text: &str,
        pixels: f32,
        glyph_budget: &mut usize,
    ) -> Option<()> {
        const EM: f32 = 32.;
        let mut ctx = LayoutContext::new();
        let mut builder = ctx.ranged_builder(fonts, text, 1., false);
        builder.push_default(StyleProperty::FontSize(EM));
        // Leave room between Arabic diacritics and the following ascenders.
        builder.push_default(StyleProperty::LineHeight(
            parley::LineHeight::FontSizeRelative(1.45),
        ));
        builder.push_default(StyleProperty::FontFamily("Arial, sans-serif".into()));
        let mut layout: Layout<()> = builder.build(text);
        layout.break_all_lines(None);
        layout.align(Alignment::Right, Default::default());
        let height = self.alpha.len() / self.width;
        let scale = (pixels.min(128.) / EM)
            .min((self.width as f32 - 4.) / layout.full_width())
            .min((height as f32 - 4.) / layout.height());
        if !scale.is_finite() || scale <= 0. || layout.len() != text.lines().count() {
            return None;
        }
        let origin = self.width as f32 - 2. - layout.full_width() * scale;
        let mut sc = ScaleContext::new();
        for line in layout.lines() {
            let mut ink = false;
            for item in line.items() {
                let PositionedLayoutItem::GlyphRun(glyphs) = item else {
                    return None;
                };
                let run = glyphs.run();
                let data = run.font();
                let font = FontRef::from_index(data.data.as_ref(), data.index as usize)?;
                let space = font.charmap().map(' ');
                let mut scaler = sc
                    .builder(font)
                    .size(run.font_size() * scale)
                    .normalized_coords(run.normalized_coords())
                    .build();
                for glyph in glyphs.positioned_glyphs() {
                    let id = u16::try_from(glyph.id).ok()?;
                    if id == 0 {
                        return None;
                    }
                    if id == space {
                        continue;
                    }
                    let image = Render::new(&[Source::Outline]).render(&mut scaler, id)?;
                    let pos = image.placement;
                    *glyph_budget = glyph_budget.checked_sub(image.data.len())?;
                    let x = (origin + glyph.x * scale).round() as i32 + pos.left;
                    let y = (2. + glyph.y * scale).round() as i32 - pos.top;
                    if pos.width == 0 || pos.height == 0 {
                        continue;
                    }
                    if x < 0
                        || y < 0
                        || x as usize + pos.width as usize > self.width
                        || y as usize + pos.height as usize > height
                    {
                        return None;
                    }
                    for (dy, src) in image.data.chunks_exact(pos.width as usize).enumerate() {
                        let offset = (y as usize + dy) * self.width + x as usize;
                        for (dst, &a) in self.alpha[offset..].iter_mut().zip(src) {
                            *dst = (*dst).max(a);
                            ink |= a > 0;
                        }
                    }
                }
            }
            if !ink && !text.get(line.text_range())?.trim().is_empty() {
                return None;
            }
        }
        self.alpha.iter().any(|a| *a > 0).then_some(())
    }
}
