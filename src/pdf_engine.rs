//! A single worker owns PDFium and its active PDF document.
//! All interaction with Slint goes through owned RGBA pixels in an event loop callback.
use crate::document_reader::{
    DocumentReader, LinkTarget, MAX_SELECTION_GLYPHS, MAX_SELECTION_TEXT_BYTES, PageLink, PageSize,
    PageTextLayout, RenderSize, RenderedPage, TextGlyph, TextRect, push_text_rect,
};
use crate::format::DocumentFormat;
use pdfium_render::prelude::*;
#[path = "freetext.rs"]
mod freetext;
use std::path::{Path, PathBuf};
use std::time::Instant;
use std::{
    ops::Range,
    sync::atomic::{AtomicBool, Ordering},
};

fn candidate_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    #[cfg(any(debug_assertions, test))]
    if let Some(path) = std::env::var_os("PAPERFLOW_PDFIUM_DLL") {
        paths.push(PathBuf::from(path));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        paths.push(parent.join("pdfium.dll"));
    }
    // The development checkout is not a DLL search location on a user's machine.
    // env! embeds the absolute path even with rustc's --remap-path-prefix.
    #[cfg(any(debug_assertions, test))]
    paths.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("vendor/pdfium/pdfium.dll"));
    paths
}

pub fn initialize() -> Result<Pdfium, String> {
    let paths = candidate_paths();
    let dll = paths
        .iter()
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| {
            format!(
                "Не найдена pdfium.dll. Положите комплектную библиотеку рядом с программой. Проверены: {}",
                paths
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join("; ")
            )
        })?;
    let bindings = Pdfium::bind_to_library(dll)
        .map_err(|error| format!("Ошибка PDFium ({}): {error}", dll.display()))?;
    Ok(Pdfium::new(bindings))
}

pub fn load_document<'a>(
    pdfium: &'a Pdfium,
    path: &Path,
) -> Result<Box<dyn DocumentReader + 'a>, String> {
    if !path.is_file() {
        return Err(format!("Файл не найден: {}", path.display()));
    }
    pdfium
        .load_pdf_from_file(path, None)
        .map(|document| Box::new(document) as Box<dyn DocumentReader>)
        .map_err(open_error)
}

fn open_error(error: PdfiumError) -> String {
    match error {
            PdfiumError::PdfiumLibraryInternalError(PdfiumInternalError::FormatError) => {
                "Не удалось открыть PDF. Файл повреждён или имеет неверный формат.".into()
            }
            PdfiumError::PdfiumLibraryInternalError(PdfiumInternalError::PasswordError) =>
                "PDF защищён паролем. Ввод пароля в этой версии пока не поддерживается. Откройте доступный исходник или другой документ.".into(),
            PdfiumError::PdfiumLibraryInternalError(PdfiumInternalError::SecurityError) =>
                "Не удалось открыть PDF: способ защиты не поддерживается модулем просмотра.".into(),
            PdfiumError::PdfiumLibraryInternalError(PdfiumInternalError::FileError) =>
                "Не удалось прочитать PDF. Проверьте доступность файла и повторите открытие.".into(),
            error => {
                eprintln!("PDF open: {error}");
                "Не удалось открыть PDF в модуле просмотра. Попробуйте другой файл или исправный авторский исходник.".into()
            }
    }
}

/// PDFium owns the cursor and shares immutable snapshot bytes with the edit
/// ledger. Neither a borrowed byte slice nor a second persistent Vec is kept.
#[allow(dead_code, reason = "Some standalone readers only open files")]
pub fn load_snapshot<'a>(
    pdfium: &'a Pdfium,
    bytes: std::sync::Arc<[u8]>,
) -> Result<Box<dyn DocumentReader + 'a>, String> {
    pdfium
        .load_pdf_from_reader(std::io::Cursor::new(bytes), None)
        .map(|document| Box::new(document) as Box<dyn DocumentReader>)
        .map_err(|error| format!("Не удалось открыть снимок PDF: {error}"))
}

impl DocumentReader for PdfDocument<'_> {
    fn format(&self) -> DocumentFormat {
        DocumentFormat::Pdf
    }

    fn metadata(
        &self,
        cancelled: &AtomicBool,
    ) -> Result<crate::document_reader::DocumentMetadata, String> {
        use crate::document_reader::{DocumentMetadata, inspection_text};
        use PdfDocumentMetadataTagType as Tag;
        let mut result = DocumentMetadata::default();
        for (tag, label) in [
            (Tag::Title, "Название"),
            (Tag::Author, "Автор"),
            (Tag::Subject, "Тема"),
            (Tag::Keywords, "Ключевые слова"),
            (Tag::Creator, "Приложение"),
            (Tag::Producer, "PDF-процессор"),
            (Tag::CreationDate, "Создан (PDF)"),
            (Tag::ModificationDate, "Изменён (PDF)"),
        ] {
            if cancelled.load(Ordering::Acquire) {
                return Err("Чтение свойств отменено".into());
            }
            let (value, limited) = inspection_text(
                self.metadata()
                    .get(tag)
                    .map(|v| v.value().to_owned())
                    .as_deref()
                    .unwrap_or_default(),
                4096,
                false,
            );
            result.limited |= limited;
            result.fields.push((label, value));
        }
        Ok(result)
    }

    fn annotations_page(
        &self,
        index: usize,
        max_records: usize,
        text_budget: usize,
        cancelled: &AtomicBool,
    ) -> Result<crate::document_reader::PageAnnotations, String> {
        use crate::document_reader::{AnnotationRecord, PageAnnotations, inspection_text};
        use PdfPageAnnotationType as Kind;
        if cancelled.load(Ordering::Acquire) {
            return Err("Чтение комментариев отменено".into());
        }
        let index_native = i32::try_from(index).map_err(|_| "Неверная страница PDF")?;
        let page = self.pages().get(index_native).map_err(|e| e.to_string())?;
        let annotations = page.annotations();
        let mut result = PageAnnotations::default();
        let mut bytes = 0;
        let budget = text_budget.min(256 * 1024);
        let limit = max_records.min(256);
        let count = annotations.len();
        result.limited = count > 4096;
        for source_index in 0..count.min(4096) {
            if cancelled.load(Ordering::Acquire) {
                return Err("Чтение комментариев отменено".into());
            }
            let annotation = match annotations.get(source_index as _) {
                Ok(annotation) => annotation,
                Err(_) => {
                    // Broken references or null entries must not discard valid
                    // neighbors on the same page. Keep their original indices.
                    result.had_errors = true;
                    continue;
                }
            };
            let kind = match annotation.annotation_type() {
                Kind::Text => "Заметка",
                Kind::FreeText => "Текст",
                Kind::Highlight => "Подсветка",
                Kind::Underline => "Подчёркивание",
                Kind::Squiggly => "Волнистая линия",
                Kind::Strikeout => "Зачёркивание",
                Kind::Line => "Линия",
                Kind::Square => "Прямоугольник",
                Kind::Circle => "Эллипс",
                Kind::Polygon => "Многоугольник",
                Kind::Polyline => "Ломаная",
                Kind::Ink => "Рукописная пометка",
                Kind::Stamp => "Штамп",
                Kind::Caret => "Вставка",
                Kind::FileAttachment => "Вложение",
                Kind::Redacted => "Область удаления",
                _ => continue, // Links, widgets and popup companions aren't review comments.
            };
            if result.records.len() == limit {
                result.limited = true;
                break;
            }
            let mut read = |value: Option<String>, cap, multiline| {
                let (value, limited) =
                    inspection_text(value.as_deref().unwrap_or_default(), cap, multiline);
                result.limited |= limited;
                value
            };
            let record = AnnotationRecord {
                page: index,
                source_index,
                source_count: count,
                relation: Default::default(),
                kind,
                author: read(annotation.creator(), 1024, false),
                contents: read(annotation.contents(), 8192, true),
                created: read(annotation.creation_date(), 128, false),
                modified: read(annotation.modification_date(), 128, false),
                rect: annotation
                    .bounds()
                    .ok()
                    .and_then(|bounds| annotation_rect(&page, bounds)),
            };
            if bytes + record.text_bytes() > budget {
                result.limited = true;
                break;
            }
            bytes += record.text_bytes();
            result.records.push(record);
        }
        Ok(result)
    }

    fn outline(
        &self,
        cancelled: &AtomicBool,
    ) -> Result<crate::document_reader::DocumentOutline, String> {
        use crate::document_reader::{MAX_OUTLINE_DEPTH, OutlineBuilder};
        let count = self.page_count()?;
        let bookmarks = self.bookmarks();
        let mut stack = Vec::new();
        if let Some(root) = bookmarks.root() {
            stack.push((root, None, 0));
        }
        let mut seen = std::collections::HashSet::new();
        let mut builder = OutlineBuilder::default();
        while let Some((bookmark, parent, depth)) = stack.pop() {
            if cancelled.load(Ordering::Acquire) {
                return Err("Чтение оглавления отменено".into());
            }
            if !seen.insert(bookmark.clone()) {
                builder.outline.limited = true;
                continue;
            }
            let direct = bookmark
                .destination()
                .and_then(|dest| dest.page_index().ok());
            let page = direct
                .or_else(|| {
                    bookmark.action().and_then(|action| {
                        action
                            .as_local_destination_action()
                            .and_then(|local| local.destination().ok())
                            .and_then(|dest| dest.page_index().ok())
                    })
                })
                .and_then(|index| usize::try_from(index).ok())
                .filter(|index| *index < count);
            let Some(index) =
                builder.push(&bookmark.title().unwrap_or_default(), parent, page, depth)
            else {
                break;
            };
            if let Some(sibling) = bookmark.next_sibling() {
                stack.push((sibling, parent, depth));
            }
            if let Some(child) = bookmark.first_child() {
                if depth < MAX_OUTLINE_DEPTH {
                    stack.push((child, Some(index), depth + 1));
                } else {
                    builder.outline.limited = true;
                }
            }
        }
        Ok(builder.outline)
    }

    fn page_text_layout(
        &self,
        index: usize,
        cancelled: &AtomicBool,
    ) -> Result<Option<PageTextLayout>, String> {
        if cancelled.load(Ordering::Acquire) {
            return Ok(None);
        }
        let Some(mut text) = self.page_text(index)? else {
            return Ok(None);
        };
        if text.len() > MAX_SELECTION_TEXT_BYTES {
            return Err("Текстовая страница слишком велика для выделения".into());
        }
        let index = i32::try_from(index).map_err(|_| "Неверный индекс страницы PDF")?;
        let page = self.pages().get(index).map_err(|e| e.to_string())?;
        let mut glyphs = Vec::new();
        let verified = visit_glyphs(&page, &text, None, None, cancelled, |_, glyph| {
            if glyphs.len() == MAX_SELECTION_GLYPHS {
                return false;
            }
            glyphs.push(glyph);
            true
        })?;
        if cancelled.load(Ordering::Acquire) {
            return Ok(None);
        }
        if !verified {
            // Clipping, ligatures and zero-width symbols can make bounded
            // extraction diverge. Build both ranges and text from the same
            // visible native glyphs. Never reuse these offsets for search.
            glyphs.clear();
            text.clear();
            if !visit_glyphs(&page, "", None, Some(&mut text), cancelled, |_, glyph| {
                if glyphs.len() == MAX_SELECTION_GLYPHS {
                    return false;
                }
                glyphs.push(glyph);
                true
            })? {
                return Err("Не удалось точно сопоставить текст и символы этой страницы".into());
            }
        }
        if glyphs.is_empty() {
            return Ok(None);
        }
        let text = order_math_layer(text, &mut glyphs);
        PageTextLayout::new(text, glyphs).map(Some)
    }

    fn selection_text(
        &self,
        index: usize,
        cancelled: &AtomicBool,
    ) -> Result<Option<String>, String> {
        // Copy offsets always refer to the displayed layout, including rebuilt glyph runs.
        Ok(self
            .page_text_layout(index, cancelled)?
            .map(|layout| layout.text))
    }

    fn page_links(&self, index: usize, cancelled: &AtomicBool) -> Vec<PageLink> {
        read_links(self, index, cancelled).unwrap_or_default()
    }

    fn page_highlights(
        &self,
        index: usize,
        expected: &str,
        ranges: &[Range<usize>],
        cancelled: &AtomicBool,
    ) -> Result<Vec<Vec<TextRect>>, String> {
        let empty = || vec![Vec::new(); ranges.len()];
        if ranges.is_empty() || cancelled.load(Ordering::Acquire) {
            return Ok(empty());
        }
        let index = i32::try_from(index).map_err(|_| "Неверный индекс страницы PDF")?;
        let page = self.pages().get(index).map_err(|e| e.to_string())?;
        let mut result = empty();
        if !visit_glyphs(
            &page,
            expected,
            Some(ranges),
            None,
            cancelled,
            |hit, glyph| {
                push_text_rect(&mut result[hit], glyph.rect);
                true
            },
        )? {
            return Ok(empty());
        }
        Ok(result)
    }

    fn page_text(&self, index: usize) -> Result<Option<String>, String> {
        if index >= self.page_count()? {
            return Err(format!(
                "Страница {} вне диапазона",
                index.saturating_add(1)
            ));
        }
        let index = i32::try_from(index).map_err(|_| "Слишком большой индекс страницы PDF")?;
        let page = self
            .pages()
            .get(index)
            .map_err(|error| format!("Не удалось прочесть страницу PDF: {error}"))?;
        let text = page
            .text()
            .map_err(|error| format!("Не удалось извлечь текст PDF: {error}"))?;
        match text.len() {
            count if count < 0 => Err("Не удалось получить число символов PDF".into()),
            0 => Ok(None),
            _ => {
                // PdfPageText::all() builds a rectangle from rotated display
                // width/height. Text extraction uses unrotated PDF coordinates;
                // use the visible CropBox (or MediaBox) in that same space.
                let bounds = visible_box(&page)
                    .map_err(|error| format!("Не удалось получить область текста PDF: {error}"))?;
                if ![
                    bounds.left().value,
                    bounds.right().value,
                    bounds.top().value,
                    bounds.bottom().value,
                ]
                .into_iter()
                .all(f32::is_finite)
                    || bounds.width().value <= 0.0
                    || bounds.height().value <= 0.0
                {
                    return Err("Неверные границы текстовой области PDF".into());
                }
                Ok(Some(text.inside_rect(bounds)))
            }
        }
    }

    fn page_count(&self) -> Result<usize, String> {
        usize::try_from(self.pages().len()).map_err(|_| "Неверное число страниц PDF".into())
    }

    /// Displayed width and height in PDF points, in page order.
    fn page_sizes(&self) -> Vec<Option<PageSize>> {
        let pages = self.pages();
        pages
            .as_range()
            .map(|index| {
                let size = pages.page_size(index).ok()?;
                let (width, height) = (size.width().value, size.height().value);
                let aspect = width / height;
                (width > 0.0 && height > 0.0 && aspect.is_finite() && aspect > 0.0)
                    .then_some(PageSize { width, height })
            })
            .collect()
    }

    fn render_page(&self, page_index: usize) -> Result<RenderedPage, String> {
        render_pdf(self, page_index, None, None, true)
    }

    fn render_page_at(&self, page_index: usize, size: RenderSize) -> Result<RenderedPage, String> {
        size.validate()?;
        render_pdf(self, page_index, Some(size), None, true)
    }
    fn render_for_ocr(&self, index: usize, size: RenderSize) -> Result<RenderedPage, String> {
        size.validate()?;
        render_pdf(self, index, Some(size), None, false)
    }
    fn render_view(
        &self,
        index: usize,
        size: RenderSize,
        source: Option<(&[u8], &Pdfium)>,
    ) -> Result<RenderedPage, String> {
        size.validate()?;
        render_pdf(self, index, Some(size), source, true)
    }
}

/// Stream only requested geometry for search, or every glyph for selection.
/// Both features use exactly the same verified text and display transform.
fn annotation_rect(page: &PdfPage<'_>, bounds: PdfRect) -> Option<TextRect> {
    const DEVICE: f32 = 100_000.0;
    let config = PdfRenderConfig::new().set_fixed_size(DEVICE as i32, DEVICE as i32);
    let a = page
        .points_to_pixels(bounds.left(), bounds.top(), &config)
        .ok()?;
    let b = page
        .points_to_pixels(bounds.right(), bounds.bottom(), &config)
        .ok()?;
    TextRect::clipped(
        a.0.min(b.0) as f32 / DEVICE,
        a.1.min(b.1) as f32 / DEVICE,
        (a.0 - b.0).unsigned_abs() as f32 / DEVICE,
        (a.1 - b.1).unsigned_abs() as f32 / DEVICE,
    )
}

fn math_symbol(c: char) -> bool {
    ('\u{1d400}'..='\u{1d7ff}').contains(&c)
}

// Some Chromium PDFs draw MathJax as a second pass after the body of the
// page. Only interleave that trailing layer when its first mathematical
// glyph returns well above the preceding text. Keep each original run intact.
fn order_math_layer(text: String, glyphs: &mut Vec<TextGlyph>) -> String {
    let Some(split) = glyphs
        .windows(2)
        .position(|pair| {
            let a = pair[0].rect;
            let b = pair[1].rect;
            b.y + (4. * a.height.max(b.height)).max(0.055) < a.y
                && text[pair[1].range.clone()].starts_with(math_symbol)
        })
        .map(|i| i + 1)
    else {
        return text;
    };
    // Do not reorder ordinary multi-column prose or bidirectional runs.
    let suffix = &text[glyphs[split].range.start..];
    if suffix
        .chars()
        .filter(|c| c.is_alphabetic() && !math_symbol(*c))
        .count()
        > suffix.chars().filter(|c| math_symbol(*c)).count()
        || glyphs[..split]
            .windows(2)
            .any(|p| p[1].rect.y + 0.07 < p[0].rect.y)
    {
        return text;
    }
    let mut runs = Vec::<(Range<usize>, f32, f32, f32)>::new();
    for (i, g) in glyphs.iter().enumerate() {
        let r = g.rect;
        if let Some((span, _, _, _)) = runs.last_mut() {
            let prev = &glyphs[i - 1];
            let gap = &text[prev.range.end..g.range.start];
            if i != split
                && !gap.contains(['\n', '\r'])
                && gap.trim().is_empty()
                && r.x >= prev.rect.x - 0.003
                && r.x - prev.rect.x - prev.rect.width < 0.012
            {
                span.end = i + 1;
                continue;
            }
        }
        runs.push((i..i + 1, r.y + r.height * 0.5, r.x, r.height));
    }
    // Fail closed on any unmapped non-whitespace (e.g. zero-width marks).
    if glyphs.iter().map(|g| g.range.len()).sum::<usize>()
        != text
            .chars()
            .filter(|c| !c.is_whitespace())
            .map(char::len_utf8)
            .sum::<usize>()
    {
        return text;
    }
    runs.sort_by(|a, b| a.1.total_cmp(&b.1));
    let mut result = String::with_capacity(text.len());
    let mut ordered = Vec::with_capacity(glyphs.len());
    let mut i = 0;
    while i < runs.len() {
        let mut end = i + 1;
        while end < runs.len() {
            // Superscripts of a formula can sit above its baseline.
            let tolerance = if runs[i].0.start >= split && runs[end].0.start >= split {
                1.15
            } else {
                0.65
            };
            if runs[end].1 - runs[i].1 > tolerance * runs[i].3.max(runs[end].3) {
                break;
            }
            end += 1;
        }
        runs[i..end].sort_by(|a, b| a.2.total_cmp(&b.2));
        if !result.is_empty() {
            result.push('\n');
        }
        for (j, (range, _, _, _)) in runs[i..end].iter().enumerate() {
            let start = glyphs[range.start].range.start;
            let part = &text[start..glyphs[range.end - 1].range.end];
            if j > 0 && !part.starts_with(['.', ',', ';', ':', ')', ']']) {
                result.push(' ');
            }
            let base = result.len();
            result.push_str(part);
            for g in &glyphs[range.clone()] {
                ordered.push(TextGlyph {
                    range: base + (g.range.start - start)..base + (g.range.end - start),
                    rect: g.rect,
                });
            }
        }
        i = end;
    }
    *glyphs = ordered;
    result
}

// PDFium can expose one non-BMP character as two UTF-16 slots (e.g. MathJax).
// Consume only well-formed pairs. Never lose alignment on an isolated surrogate.
fn glyph_scalar(first: u32, second: impl FnOnce() -> Option<u32>) -> Option<char> {
    if !(0xd800..=0xdbff).contains(&first) {
        return char::from_u32(first);
    }
    let low = second().filter(|v| (0xdc00..=0xdfff).contains(v))?;
    char::from_u32(0x10000 + ((first - 0xd800) << 10) + (low - 0xdc00))
}

const MAX_PAGE_LINKS: usize = 2000;

/// Page size of the virtual device used to map PDF points to normalized ones.
const LINK_DEVICE: f32 = 100_000.0;

fn normalized(page: &PdfPage<'_>, x: PdfPoints, y: PdfPoints) -> Option<(f32, f32)> {
    let config = PdfRenderConfig::new().set_fixed_size(LINK_DEVICE as i32, LINK_DEVICE as i32);
    let (x, y) = page.points_to_pixels(x, y, &config).ok()?;
    Some((x as f32 / LINK_DEVICE, y as f32 / LINK_DEVICE))
}

fn page_target(document: &PdfDocument<'_>, destination: &PdfDestination<'_>) -> Option<LinkTarget> {
    let number = destination.page_index().ok()?;
    let page = usize::try_from(number).ok()?;
    let (x, y) = match destination.view_settings().ok() {
        Some(PdfDestinationViewSettings::SpecificCoordinatesAndZoom(x, y, _)) => (x, y),
        Some(
            PdfDestinationViewSettings::FitPageHorizontallyToWindow(y)
            | PdfDestinationViewSettings::FitBoundsHorizontallyToWindow(y),
        ) => (None, y),
        Some(PdfDestinationViewSettings::FitPageToRectangle(rect)) => {
            (Some(rect.left()), Some(rect.top()))
        }
        _ => (None, None),
    };
    let top = y.and_then(|y| {
        let target = document.pages().get(number).ok()?;
        let x = x.unwrap_or(PdfPoints::new(0.0));
        Some(normalized(&target, x, y)?.1.clamp(0.0, 1.0))
    });
    Some(LinkTarget::Page { page, top })
}

/// Internal destinations and web addresses only. Launching programs, opening
/// other files and scripts are deliberately not represented at all.
fn read_links(
    document: &PdfDocument<'_>,
    index: usize,
    cancelled: &AtomicBool,
) -> Option<Vec<PageLink>> {
    let page = document.pages().get(i32::try_from(index).ok()?).ok()?;
    let mut links = Vec::new();
    for link in page.links().iter().take(MAX_PAGE_LINKS) {
        if cancelled.load(Ordering::Acquire) {
            return None;
        }
        let target = link
            .destination()
            .and_then(|d| page_target(document, &d))
            .or_else(|| {
                let action = link.action()?;
                if let Some(local) = action.as_local_destination_action() {
                    return page_target(document, &local.destination().ok()?);
                }
                Some(LinkTarget::Uri(action.as_uri_action()?.uri().ok()?))
            });
        let (Some(target), Ok(bounds)) = (target, link.rect()) else {
            continue;
        };
        let (Some(a), Some(b)) = (
            normalized(&page, bounds.left(), bounds.top()),
            normalized(&page, bounds.right(), bounds.bottom()),
        ) else {
            continue;
        };
        if let Some(rect) = TextRect::clipped(
            a.0.min(b.0),
            a.1.min(b.1),
            (a.0 - b.0).abs(),
            (a.1 - b.1).abs(),
        ) {
            links.push(PageLink { rect, target });
        }
    }
    Some(links)
}

/// The visible area of a page in unrotated PDF coordinates.
///
/// `boundaries().crop()` and `media()` see only boxes written on the page object
/// itself. LaTeX (xdvipdfmx) puts `MediaBox` on the parent page tree node, so
/// both fail there. PDFium's bounding box follows that inheritance.
fn visible_box(page: &PdfPage<'_>) -> Result<PdfRect, PdfiumError> {
    Ok(page.boundaries().bounding()?.bounds)
}

fn visit_glyphs(
    page: &PdfPage<'_>,
    expected: &str,
    ranges: Option<&[Range<usize>]>,
    mut rebuild: Option<&mut String>,
    cancelled: &AtomicBool,
    mut visit: impl FnMut(usize, TextGlyph) -> bool,
) -> Result<bool, String> {
    let text = page.text().map_err(|e| e.to_string())?;
    let crop = visible_box(page).map_err(|e| e.to_string())?;
    // Virtual device: no bitmap is allocated. Includes crop, rotation, UserUnit.
    const DEVICE: f32 = 100_000.0;
    let config = PdfRenderConfig::new().set_fixed_size(DEVICE as i32, DEVICE as i32);
    let mut expected_chars = expected
        .char_indices()
        .filter(|(_, ch)| !ch.is_whitespace() && !ch.is_control());
    let mut hit = 0;
    let chars = text.chars();
    let mut iter = chars.iter();
    let mut n = 0usize;
    while let Some(native) = iter.next() {
        if n.is_multiple_of(256) && cancelled.load(Ordering::Relaxed) {
            return Ok(false);
        }
        n += 1;
        let mut tail = None;
        let Some(ch) = glyph_scalar(native.unicode_value(), || {
            tail = iter.next();
            tail.as_ref().map(|slot| slot.unicode_value())
        }) else {
            // Ignore malformed UTF-16 slots only during layout reconstruction.
            if rebuild.is_some() {
                continue;
            }
            return Ok(false);
        };
        if rebuild
            .as_ref()
            .is_some_and(|s| s.len() + ch.len_utf8() > MAX_SELECTION_TEXT_BYTES)
        {
            return Ok(false);
        }
        if ch.is_whitespace() || ch.is_control() {
            if ch.is_whitespace()
                && let Some(s) = rebuild.as_mut()
            {
                s.push(ch);
            }
            continue;
        }
        let bounds = native.tight_bounds().map_err(|e| e.to_string())?;
        let (mut left, mut right, mut bottom, mut top) = (
            bounds.left().value,
            bounds.right().value,
            bounds.bottom().value,
            bounds.top().value,
        );
        if let Some(tail) = tail {
            let b = tail.tight_bounds().map_err(|e| e.to_string())?;
            if b.width().value > 0. && b.height().value > 0. {
                if right <= left || top <= bottom {
                    (left, right, bottom, top) = (
                        b.left().value,
                        b.right().value,
                        b.bottom().value,
                        b.top().value,
                    );
                } else {
                    left = left.min(b.left().value);
                    right = right.max(b.right().value);
                    bottom = bottom.min(b.bottom().value);
                    top = top.max(b.top().value);
                }
            }
        }
        let left = left.max(crop.left().value);
        let right = right.min(crop.right().value);
        let bottom = bottom.max(crop.bottom().value);
        let top = top.min(crop.top().value);
        if right <= left || top <= bottom {
            continue;
        }
        let raw = if let Some(s) = rebuild.as_mut() {
            let at = s.len();
            s.push(ch);
            at
        } else {
            let Some((raw, expected_ch)) = expected_chars.next() else {
                return Ok(false);
            };
            if ch != expected_ch {
                return Ok(false);
            }
            raw
        };
        if let Some(ranges) = ranges {
            while hit < ranges.len() && ranges[hit].end <= raw {
                hit += 1;
            }
            if hit == ranges.len() || ranges[hit].start >= raw + ch.len_utf8() {
                continue;
            }
        }
        let a = page
            .points_to_pixels(PdfPoints::new(left), PdfPoints::new(top), &config)
            .map_err(|e| e.to_string())?;
        let b = page
            .points_to_pixels(PdfPoints::new(right), PdfPoints::new(bottom), &config)
            .map_err(|e| e.to_string())?;
        if let Some(rect) = TextRect::clipped(
            a.0.min(b.0) as f32 / DEVICE,
            a.1.min(b.1) as f32 / DEVICE,
            (a.0 - b.0).unsigned_abs() as f32 / DEVICE,
            (a.1 - b.1).unsigned_abs() as f32 / DEVICE,
        ) && !visit(
            hit,
            TextGlyph {
                range: raw..raw + ch.len_utf8(),
                rect,
            },
        ) {
            return Ok(false);
        }
    }
    Ok(expected_chars.next().is_none())
}

fn render_pdf(
    document: &PdfDocument<'_>,
    page_index: usize,
    target: Option<RenderSize>,
    source: Option<(&[u8], &Pdfium)>,
    annotations: bool,
) -> Result<RenderedPage, String> {
    let start = Instant::now();
    let page_count = document.page_count()?;
    if page_index >= page_count {
        return Err(format!(
            "Страница {} вне диапазона",
            page_index.saturating_add(1)
        ));
    }
    let page_index =
        i32::try_from(page_index).map_err(|_| "Слишком большой индекс страницы".to_owned())?;
    let page = document
        .pages()
        .get(page_index)
        .map_err(|e| format!("Не удалось прочесть страницу {}: {e}", page_index + 1))?;
    let config = target.map_or_else(
        || {
            PdfRenderConfig::new()
                .set_target_width(950)
                .set_maximum_height(1350)
        },
        |size| PdfRenderConfig::new().set_fixed_size(size.width as i32, size.height as i32),
    );
    let mut single = None;
    if let Some(((bytes, pdfium), size)) = source.zip(target)
        && let Some(plan) = freetext::prepare(&page, page_index as usize, bytes, size)
    {
        if plan.single() {
            single = Some(plan);
        } else if let Some(mut rgba) = plan.mixed_pixels(pdfium, bytes, page_index, size) {
            plan.paint(&mut rgba, size.width as usize);
            return Ok(RenderedPage {
                rgba,
                width: size.width,
                height: size.height,
                elapsed: start.elapsed(),
            });
        }
        // A failed secondary render falls through to the untouched reader.
    }
    let config = config.render_annotations(annotations && single.is_none());
    let bitmap = page
        .render_with_config(&config)
        .map_err(|e| format!("Ошибка рендеринга: {e}"))?;
    let width = u32::try_from(bitmap.width()).map_err(|e| e.to_string())?;
    let height = u32::try_from(bitmap.height()).map_err(|e| e.to_string())?;
    if target.is_some_and(|size| size.width != width || size.height != height) {
        return Err("PDFium вернул неверное разрешение страницы".into());
    }
    let mut rgba = bitmap.as_rgba_bytes();
    if rgba.len() != width as usize * height as usize * 4 {
        return Err(format!("Неверный размер RGBA-буфера: {}", rgba.len()));
    }
    if let Some(plan) = single {
        plan.paint(&mut rgba, width as usize);
    }
    Ok(RenderedPage {
        rgba,
        width,
        height,
        elapsed: start.elapsed(),
    })
}
