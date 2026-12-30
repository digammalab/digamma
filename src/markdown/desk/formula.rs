//! Quote an expression from a rendered, text-backed PDF without touching the
//! library until the user has checked the editable preview.
use super::*;
use crate::{
    DocumentFormat, DocumentSession,
    document_reader::{PageTextLayout, TextRect},
    document_version::Key,
    formula_tex,
};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use std::ops::Range;

const NO_TEXT: &str =
    "Нужна страница PDF с текстовым слоем. Формулы на сканах пока не поддерживаются.";
const NOT_READY: &str = "Дождитесь загрузки страницы и выделите формулу ещё раз.";

pub(super) struct Pending {
    key: Key,
    page: usize,
    rect: TextRect,
    origin: PathBuf,
    range: Range<usize>,
    hash: String,
}

fn layout(book: &DocumentSession, page: usize) -> Result<&PageTextLayout, String> {
    if book.selection.ocr.contains_key(&page) {
        return Err(NO_TEXT.into());
    }
    book.selection
        .layouts
        .get(&page)
        .ok_or(NOT_READY)?
        .as_ref()
        .map_err(Clone::clone)?
        .as_ref()
        .ok_or_else(|| NO_TEXT.into())
}

impl Pending {
    pub(super) fn validate(&self, book: &DocumentSession) -> Result<(), String> {
        if book.key() != Some(self.key)
            || book.resolved_path != self.origin
            || book.format != Some(DocumentFormat::Pdf)
            || self.page >= book.count
            || layout(book, self.page)?
                .text
                .get(self.range.clone())
                .is_none_or(|value| citation::digest(value) != self.hash)
        {
            return Err("Исходный PDF изменился. Выделите формулу ещё раз.".into());
        }
        Ok(())
    }

    pub(super) fn quote(&self, source: &Path, note: &Path, tex: &str) -> String {
        let page = self.page + 1;
        format!(
            "$$\n{}\n$$\n\n[{}, с. {page}]({}#page={page}&dg={},{},{}&box={})\n",
            tex.trim(),
            citation::label(source),
            citation::url(source, Some(note)),
            self.range.start,
            self.range.end,
            self.hash,
            citation::area(self.rect)
        )
    }
}

fn inside(area: TextRect, glyph: TextRect) -> bool {
    (area.x..=area.x + area.width).contains(&(glyph.x + glyph.width / 2.))
        && (area.y..=area.y + area.height).contains(&(glyph.y + glyph.height / 2.))
}

fn selection(book: &DocumentSession) -> Result<(usize, TextRect), String> {
    let span = book.selection.selected.as_ref().ok_or("Выделите формулу")?;
    let page = span.start.page;
    if page != span.end.page {
        return Err("Выделите формулу на одной странице".into());
    }
    let text = layout(book, page)?;
    let (mut left, mut top, mut right, mut bottom) = (1f32, 1f32, 0f32, 0f32);
    for g in &text.glyphs {
        if g.range.start < span.end.range.end
            && g.range.end > span.start.range.start
            && text
                .text
                .get(g.range.clone())
                .is_some_and(|s| !s.trim().is_empty())
        {
            left = left.min(g.rect.x);
            right = right.max(g.rect.x + g.rect.width);
            top = top.min(g.rect.y);
            bottom = bottom.max(g.rect.y + g.rect.height);
        }
    }
    let rect = TextRect::clipped(left, top, right - left, bottom - top).ok_or(NO_TEXT)?;
    Ok((page, rect))
}

fn region(
    book: &DocumentSession,
    ui: &AppWindow,
    a: (f32, f32),
    b: (f32, f32),
) -> Result<(usize, TextRect), String> {
    let hint = "Обведите формулу внутри одной страницы PDF";
    let (page, x, y, ..) = crate::pointer_on_page(book, ui, a, false).ok_or(hint)?;
    let (end, u, v, ..) = crate::pointer_on_page(book, ui, b, false).ok_or(hint)?;
    if end != page {
        return Err(hint.into());
    }
    Ok((
        page,
        TextRect::clipped(x.min(u), y.min(v), (x - u).abs(), (y - v).abs()).ok_or(hint)?,
    ))
}

// A fraction rule is often a vector stroke with no text object. Read the
// existing page raster, combining adjacent dark runs into thin horizontal bars.
fn crop(page: Image, area: TextRect, em: f32) -> Result<(Image, Vec<TextRect>), String> {
    let pixels = page.to_rgba8().ok_or(NOT_READY)?;
    let (w, h) = (pixels.width() as f32, pixels.height() as f32);
    let margin = (em * h * 0.32).clamp(2., 24.);
    let x = (w * area.x - margin).floor().max(0.) as usize;
    let y = (h * area.y - margin).floor().max(0.) as usize;
    let width = ((area.x + area.width) * w + margin).ceil().min(w) as usize - x;
    let height = ((area.y + area.height) * h + margin).ceil().min(h) as usize - y;
    if width == 0 || height == 0 || width * height > 4_000_000 {
        return Err("Выделите меньшую область вокруг формулы".into());
    }
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(width as u32, height as u32);
    let mut runs: Vec<(usize, usize, usize, usize)> = vec![];
    let min_len = (em * h * 0.60).max(4.) as usize;
    for (dy, dest) in buffer.make_mut_slice().chunks_exact_mut(width).enumerate() {
        let offset = (dy + y) * w as usize + x;
        dest.copy_from_slice(&pixels.as_slice()[offset..offset + width]);
        let mut start = 0;
        for i in 0..=width {
            if dest.get(i).is_some_and(|p| {
                p.a > 120 && u16::from(p.r) + u16::from(p.g) + u16::from(p.b) < 585
            }) {
                continue;
            }
            if i - start >= min_len {
                if let Some(run) = runs
                    .iter_mut()
                    .rev()
                    .take(32)
                    .find(|r| r.3 == dy && r.0.abs_diff(start) <= 2 && r.1.abs_diff(i) <= 2)
                {
                    run.3 += 1;
                } else if runs.len() < 1024 {
                    runs.push((start, i, dy, dy + 1));
                }
            }
            start = i + 1;
        }
    }
    let rules = runs
        .into_iter()
        .filter(|(l, r, t, b)| r - l >= 4 * (b - t) && (b - t) as f32 <= (h * em * 0.22).max(2.))
        .filter_map(|(l, r, t, b)| {
            TextRect::clipped(
                (x + l) as f32 / w,
                (y + t) as f32 / h,
                (r - l) as f32 / w,
                (b - t) as f32 / h,
            )
        })
        .filter(|r| inside(area, *r))
        .collect();
    Ok((Image::from_rgba8(buffer), rules))
}

fn prepare(
    book: &DocumentSession,
    ui: &AppWindow,
    page: usize,
    rect: TextRect,
) -> Result<Pending, String> {
    let key = book.key().ok_or(NOT_READY)?;
    let text = layout(book, page)?;
    let mut start = usize::MAX;
    let mut end = 0;
    let mut heights = vec![];
    for glyph in text.glyphs.iter().filter(|g| inside(rect, g.rect)) {
        if glyph.rect.coarse {
            return Err(NO_TEXT.into());
        }
        start = start.min(glyph.range.start);
        end = end.max(glyph.range.end);
        heights.push(glyph.rect.height);
    }
    if heights.is_empty() {
        return Err("В рамке нет символов PDF. Выберите формулу с текстовым слоем.".into());
    }
    if end.saturating_sub(start) > citation::MAX_QUOTE_BYTES || heights.len() > 512 {
        return Err("Выделите одну короткую формулу".into());
    }
    let value = text.text.get(start..end).ok_or(NO_TEXT)?;
    heights.sort_unstable_by(f32::total_cmp);
    let row = book
        .pages
        .row_data(page)
        .filter(|r| r.loaded)
        .ok_or(NOT_READY)?;
    let (source, rules) = crop(row.bitmap, rect, heights[heights.len() / 2])?;
    let formula = formula_tex::recognize(text, rect, &rules)?;
    ui.set_formula_page((page + 1) as i32);
    ui.set_formula_source(source);
    ui.set_formula_tex(formula.tex.into());
    ui.set_formula_warning(formula.warnings.join(" · ").into());
    preview(ui);
    Ok(Pending {
        key,
        page,
        rect,
        origin: book.resolved_path.clone(),
        range: start..end,
        hash: citation::digest(value),
    })
}

fn preview(ui: &AppWindow) -> bool {
    let raw = ui.get_formula_tex();
    let tex = raw.trim();
    let mut result = crate::SciencePreview::default();
    if tex.is_empty() || tex.contains(['$', '\n', '\r', '\0']) {
        result.error = "Введите TeX одной строкой без разделителей $".into();
    } else {
        result = super::super::science::preview("math", tex, 2.);
    }
    let picture = result.parts.row_data(0).map(|p| p.picture);
    if picture.is_none() && result.error.is_empty() {
        result.error = "Проверьте выражение TeX".into();
    }
    ui.set_formula_rendered(picture.unwrap_or_default());
    ui.set_formula_error(result.error);
    ui.get_formula_error().is_empty()
}

fn close(ui: &AppWindow) {
    ui.set_formula_mode(false);
    ui.set_formula_open(false);
    ui.set_formula_rendered(Image::default());
    ui.set_formula_source(Image::default());
    ui.set_formula_tex(Default::default());
    ui.set_formula_error(Default::default());
    ui.set_formula_warning(Default::default());
}

type Corners = ((f32, f32), (f32, f32));

impl Controller {
    fn open_formula(
        &self,
        ui: &AppWindow,
        corners: Option<Corners>,
    ) -> Result<Option<Pending>, String> {
        let tabs = self.tabs.borrow();
        let book = tabs
            .active()
            .filter(|s| split::readable(s) && s.format == Some(DocumentFormat::Pdf))
            .ok_or("Откройте PDF в режиме чтения")?;
        let (page, rect) = if let Some((a, b)) = corners {
            region(book, ui, a, b)?
        } else if book.selection.selected.is_some() {
            selection(book)?
        } else {
            ui.set_formula_mode(true);
            return Ok(None);
        };
        let pending = prepare(book, ui, page, rect)?;
        ui.set_formula_open(true);
        Ok(Some(pending))
    }

    pub(super) fn install_formula(&self, ui: &AppWindow) {
        let pending = Rc::new(RefCell::new(None));
        let weak = ui.as_weak();
        let c = self.clone();
        let dialog = pending.clone();
        let start = move |corners: Option<Corners>| {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_formula_open() {
                return;
            }
            ui.set_formula_mode(false);
            ui.set_status_alert(false);
            match c.open_formula(&ui, corners) {
                Ok(value) => {
                    dialog.replace(value);
                }
                Err(e) => {
                    ui.set_status_alert(true);
                    ui.set_status_text(e.into());
                }
            }
        };
        let drag = start.clone();
        ui.on_formula_region(move |x, y, u, v| drag(Some(((x, y), (u, v)))));
        let weak = ui.as_weak();
        let c = self.clone();
        ui.on_formula_action(move |op| {
            let Some(ui) = weak.upgrade() else { return };
            match op.as_str() {
                "open" if !ui.get_formula_mode() => start(None),
                "cancel" | "open" => {
                    pending.take();
                    close(&ui);
                }
                "edit" if ui.get_formula_open() => {
                    preview(&ui);
                }
                "retry" => {
                    pending.take();
                    close(&ui);
                    ui.set_formula_mode(true);
                }
                "insert" if ui.get_formula_open() && preview(&ui) => {
                    let Some(value) = pending.take() else { return };
                    match c.beside(&ui, true, None, Some(&value)) {
                        Ok(()) => close(&ui),
                        Err(e) => {
                            pending.replace(Some(value));
                            ui.set_formula_error(e.into());
                        }
                    }
                }
                _ => {}
            }
        });
    }
}
