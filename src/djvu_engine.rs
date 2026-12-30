//! Read-only DjVu adapter. Decoder resources remain on the document worker.
#[path = "djvu_legacy.rs"]
mod legacy;
use crate::document_reader::{
    DocumentReader, MAX_SELECTION_GLYPHS, MAX_SELECTION_TEXT_BYTES, PageSize, PageTextLayout,
    RenderSize, RenderedPage, TextGlyph, TextRect,
};
use crate::format::DocumentFormat;
use djvu_rs::{
    Document, Error as DjvuError, Rotation,
    djvu_document::DocError,
    djvu_render::{RenderOptions, render_pixmap},
};
use std::{
    io::{self, ErrorKind, Read},
    ops::Range,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};

struct ZoneGeometry<'a> {
    width: u32,
    height: u32,
    rotation: Rotation,
    cancelled: &'a AtomicBool,
    require_leaves: bool,
    remaining: usize,
}

impl ZoneGeometry<'_> {
    fn collect(
        &mut self,
        zones: &[djvu_rs::text::TextZone],
        text: &str,
        base: usize,
        depth: usize,
        visit: &mut impl FnMut(TextGlyph) -> bool,
    ) -> bool {
        use djvu_rs::text::TextZoneKind;
        if depth > 128 {
            return false;
        }
        let mut cursor = 0;
        for zone in zones {
            if self.cancelled.load(Ordering::Relaxed) || self.remaining == 0 {
                return false;
            }
            self.remaining -= 1;
            if zone.text.is_empty() {
                continue;
            }
            let Some(offset) = text[cursor..].find(&zone.text) else {
                return false;
            };
            let start = cursor + offset;
            if text[cursor..start]
                .chars()
                .any(|ch| !ch.is_whitespace() && !ch.is_control())
            {
                return false;
            }
            if !zone.children.is_empty() {
                if !self.collect(&zone.children, &zone.text, base + start, depth + 1, visit) {
                    return false;
                }
            } else if matches!(zone.kind, TextZoneKind::Word | TextZoneKind::Character) {
                let rotated = zone.rect.rotate(self.width, self.height, self.rotation);
                let (w, h) = if matches!(self.rotation, Rotation::Cw90 | Rotation::Ccw90) {
                    (self.height, self.width)
                } else {
                    (self.width, self.height)
                };
                if let Some(mut rect) = TextRect::clipped(
                    rotated.x as f32 / w as f32,
                    rotated.y as f32 / h as f32,
                    rotated.width as f32 / w as f32,
                    rotated.height as f32 / h as f32,
                ) {
                    rect.coarse = zone.kind == TextZoneKind::Word;
                    if !visit(TextGlyph {
                        range: base + start..base + start + zone.text.len(),
                        rect,
                    }) {
                        return false;
                    }
                } else if self.require_leaves {
                    return false;
                }
            } else if self.require_leaves
                && zone
                    .text
                    .chars()
                    .any(|ch| !ch.is_whitespace() && !ch.is_control())
            {
                return false;
            }
            cursor = start + zone.text.len();
        }
        // djvu-rs exposes zone strings, not their original offsets. Require
        // full ordered coverage (apart from separators), so repeated words
        // with missing zones cannot be attached to the wrong occurrence.
        text[cursor..]
            .chars()
            .all(|ch| ch.is_whitespace() || ch.is_control())
    }
}

fn internal_outline_page(
    url: &str,
    ids: &std::collections::HashMap<String, Option<usize>>,
    count: usize,
) -> Option<usize> {
    let fragment = url.strip_prefix('#')?;
    if fragment.len() > 4096 {
        return None;
    }
    let mut decoded = Vec::with_capacity(fragment.len());
    let mut input = fragment.as_bytes().iter().copied();
    while let Some(byte) = input.next() {
        if byte == b'%' {
            let hex = |value: u8| (value as char).to_digit(16).map(|value| value as u8);
            decoded.push(hex(input.next()?)? * 16 + hex(input.next()?)?);
        } else {
            decoded.push(byte);
        }
    }
    let fragment = std::str::from_utf8(&decoded).ok()?;
    let numeric = |text: &str| -> Option<usize> {
        if text.is_empty() || !text.bytes().all(|ch| ch.is_ascii_digit()) {
            return None;
        }
        text.parse::<usize>()
            .ok()?
            .checked_sub(1)
            .filter(|page| *page < count)
    };
    if fragment.bytes().all(|byte| byte.is_ascii_digit()) {
        return numeric(fragment);
    }
    if let Some(page) = ids.get(fragment) {
        return page.filter(|index| *index < count);
    }
    let digits = fragment
        .strip_prefix("page=")
        .or_else(|| fragment.strip_prefix("page_"))
        .or_else(|| fragment.strip_prefix("page"))?;
    numeric(digits)
}

pub struct DjvuAdapter {
    document: Document,
}

// Reserve four shares for the live viewer, export input, mutable book and
// output/verification. Legacy repairs reuse the owned input. The output is
// dropped before reopening, so verification never needs a fifth file buffer.
pub(crate) fn book_limit() -> usize {
    paperflow_edit::snapshot_budget() / 4
}

pub(crate) const MEMORY: &str = "Недостаточно памяти для обработки DjVu.";

fn read_limited(reader: impl Read, length: u64, limit: usize) -> io::Result<Vec<u8>> {
    let length = usize::try_from(length).map_err(|_| ErrorKind::OutOfMemory)?;
    if length > limit {
        return Err(ErrorKind::OutOfMemory.into());
    }
    // Narrow the budget to the stat result. One probe byte detects a growing
    // file without allowing read_to_end to double a full-size allocation.
    let probe = length.checked_add(1).ok_or(ErrorKind::OutOfMemory)?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(probe)
        .map_err(|_| ErrorKind::OutOfMemory)?;
    reader
        .take(u64::try_from(probe).map_err(|_| ErrorKind::OutOfMemory)?)
        .read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(ErrorKind::OutOfMemory.into());
    }
    if bytes.len() != length {
        return Err(io::Error::other("Файл изменился во время чтения."));
    }
    Ok(bytes)
}

pub(crate) fn read_book(path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    let file = std::fs::File::open(path)?;
    let length = file.metadata()?.len();
    let mut bytes = read_limited(file, length, limit)?;
    legacy::repair(&mut bytes, limit)?;
    Ok(bytes)
}

impl DjvuAdapter {
    pub fn open(path: &Path) -> Result<Self, String> {
        Self::open_with_limit(path, book_limit())
    }

    fn open_with_limit(path: &Path, limit: usize) -> Result<Self, String> {
        let bytes = read_book(path, limit).map_err(|error| match error.kind() {
            ErrorKind::OutOfMemory => MEMORY.to_owned(),
            _ => format!("Не удалось прочесть {}: {error}", path.display()),
        })?;
        Self::from_bytes(bytes)
    }

    /// Display-oriented INFO pixels and DPI, before scaling to page points.
    pub(crate) fn display_geometry(&self, index: usize) -> Option<(u16, u16, u16)> {
        let page = self.document.inner().page(index).ok()?;
        let (mut width, mut height) = (page.width(), page.height());
        if width == 0 || height == 0 {
            return None;
        }
        if matches!(page.rotation(), Rotation::Cw90 | Rotation::Ccw90) {
            std::mem::swap(&mut width, &mut height);
        }
        Some((width, height, page.dpi()))
    }

    fn from_bytes(bytes: Vec<u8>) -> Result<Self, String> {
        // Owned backing defers bundled pages' compressed chunk copies until
        // access. INFO metadata remains available without decoding images.
        let document = Document::from_bytes(bytes).map_err(|error| match error {
            DjvuError::FormatError(message) if message == DocError::NoResolver.to_string() => {
                "Многофайловые DjVu пока не поддерживаются. Откройте объединённый файл DjVu."
                    .to_owned()
            }
            error => {
                eprintln!("DjVu open error: {error}");
                "Не удалось открыть DjVu. Файл повреждён или имеет неподдерживаемую структуру."
                    .to_owned()
            }
        })?;
        Ok(Self { document })
    }
}

impl DocumentReader for DjvuAdapter {
    fn format(&self) -> DocumentFormat {
        DocumentFormat::Djvu
    }

    fn outline(
        &self,
        cancelled: &AtomicBool,
    ) -> Result<crate::document_reader::DocumentOutline, String> {
        use crate::document_reader::{MAX_OUTLINE_DEPTH, OutlineBuilder};
        use std::collections::HashMap;
        if cancelled.load(Ordering::Acquire) {
            return Err("Чтение оглавления отменено".into());
        }
        let document = self.document.inner();
        let mut builder = OutlineBuilder::default();
        if document.bookmarks().is_empty() {
            return printed_outline(self, document.page_count(), cancelled);
        }
        let mut ids = HashMap::new();
        for (index, component) in document
            .component_directory()
            .map_err(|e| e.to_string())?
            .into_iter()
            .filter(|entry| entry.kind == 'P')
            .enumerate()
        {
            ids.entry(component.id)
                .and_modify(|page| *page = None)
                .or_insert(Some(index));
        }
        let mut stack = vec![(document.bookmarks().iter(), None, 0)];
        while let Some((iter, parent, depth)) = stack.last_mut() {
            if cancelled.load(Ordering::Acquire) {
                return Err("Чтение оглавления отменено".into());
            }
            let Some(bookmark) = iter.next() else {
                stack.pop();
                continue;
            };
            let (parent, depth) = (*parent, *depth);
            let page = internal_outline_page(&bookmark.url, &ids, document.page_count());
            let Some(index) = builder.push(&bookmark.title, parent, page, depth) else {
                break;
            };
            if !bookmark.children.is_empty() {
                if depth < MAX_OUTLINE_DEPTH {
                    stack.push((bookmark.children.iter(), Some(index), depth + 1));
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
        let page = self
            .document
            .inner()
            .page(index)
            .map_err(|e| e.to_string())?
            .clone();
        let Some(layer) = page.text_layer_shared().map_err(|error| {
            eprintln!("DjVu selection text error on page {}: {error}", index + 1);
            "Не удалось прочитать текстовый слой страницы DjVu".to_string()
        })?
        else {
            return Ok(None);
        };
        if layer
            .text
            .chars()
            .all(|ch| ch.is_whitespace() || ch.is_control())
        {
            return Ok(None);
        }
        if layer.text.len() > MAX_SELECTION_TEXT_BYTES {
            return Err("Текстовая страница слишком велика для выделения".into());
        }
        if layer.zones.is_empty() {
            return Err(
                "В DjVu есть текст, но нет координат слов. Поиск остаётся доступен.".into(),
            );
        }
        if page.width() == 0 || page.height() == 0 {
            return Err("Неверные размеры страницы DjVu".into());
        }
        let mut geometry = ZoneGeometry {
            width: page.width().into(),
            height: page.height().into(),
            rotation: page.rotation(),
            cancelled,
            require_leaves: true,
            remaining: 200_000,
        };
        let mut glyphs: Vec<TextGlyph> = Vec::new();
        let mut visited = 0;
        let verified = geometry.collect(&layer.zones, &layer.text, 0, 0, &mut |mut glyph| {
            if visited == MAX_SELECTION_GLYPHS {
                return false;
            }
            visited += 1;
            // DjVu Word strings commonly include their following separator.
            // Keep it between selected units, rather than at the outer anchors.
            let raw = &layer.text[glyph.range.clone()];
            let separator = |ch: char| ch.is_whitespace() || ch.is_control();
            let start = raw.trim_start_matches(separator);
            glyph.range.start += raw.len() - start.len();
            glyph.range.end = glyph.range.start + start.trim_end_matches(separator).len();
            if glyph.range.is_empty() {
                return true;
            }
            if let Some(previous) = glyphs.last_mut()
                && previous.rect.coarse
                && glyph.rect.coarse
                && previous.rect == glyph.rect
                && layer.text[previous.range.end..glyph.range.start]
                    .chars()
                    .all(separator)
            {
                // Several OCR words can share a line/group rectangle. Mouse
                // coordinates cannot distinguish them: select the whole group.
                previous.range.end = glyph.range.end;
                return true;
            }
            glyphs.push(glyph);
            true
        });
        if cancelled.load(Ordering::Acquire) {
            return Ok(None);
        }
        if !verified || glyphs.is_empty() {
            return Err(
                "Не удалось точно сопоставить текст и OCR-зоны DjVu. Поиск остаётся доступен."
                    .into(),
            );
        }
        PageTextLayout::new(layer.text.clone(), glyphs).map(Some)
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
        let page = self
            .document
            .inner()
            .page(index)
            .map_err(|e| e.to_string())?
            .clone();
        let Some(layer) = page.text_layer_shared().map_err(|e| e.to_string())? else {
            return Ok(empty());
        };
        if layer.text != expected
            || layer.zones.is_empty()
            || page.width() == 0
            || page.height() == 0
        {
            return Ok(empty());
        }
        let mut geometry = ZoneGeometry {
            width: page.width().into(),
            height: page.height().into(),
            rotation: page.rotation(),
            cancelled,
            require_leaves: false,
            remaining: 200_000,
        };
        let mut rects = empty();
        if !geometry.collect(&layer.zones, expected, 0, 0, &mut |glyph| {
            let first = ranges.partition_point(|r| r.end <= glyph.range.start);
            for (i, range) in ranges.iter().enumerate().skip(first) {
                if range.start >= glyph.range.end {
                    break;
                }
                if rects[i].len() < 256 {
                    rects[i].push(glyph.rect);
                }
            }
            true
        }) {
            return Ok(empty());
        }
        Ok(rects)
    }

    fn page_text(&self, index: usize) -> Result<Option<String>, String> {
        if index >= self.document.page_count() {
            return Err(format!(
                "Страница {} вне диапазона",
                index.saturating_add(1)
            ));
        }
        let page = self
            .document
            .inner()
            .page(index)
            .map_err(|error| format!("Не удалось прочесть страницу DjVu: {error}"))?
            .clone();
        // Cache the decoded TXTz/TXTa layer only on this temporary page. Return
        // owned text without cloning the zone tree or retaining caches on all
        // pages of a book. No image decoder is involved.
        let result = page
            .text_layer_shared()
            .map(|layer| layer.map(|layer| layer.text.clone()));
        drop(page);
        result.map_err(|error| {
            eprintln!("DjVu text error on page {}: {error}", index + 1);
            "Не удалось прочитать текстовый слой страницы DjVu. Данные повреждены или используют неподдерживаемое кодирование.".into()
        })
    }

    fn page_count(&self) -> Result<usize, String> {
        Ok(self.document.page_count())
    }

    fn page_sizes(&self) -> Vec<Option<PageSize>> {
        (0..self.document.page_count())
            .map(|index| {
                let (w, h, dpi) = self.display_geometry(index)?;
                let scale = 72.0 / f32::from(if dpi == 0 { 300 } else { dpi });
                let (width, height) = (f32::from(w) * scale, f32::from(h) * scale);
                Some(PageSize { width, height })
            })
            .collect()
    }

    fn render_page(&self, index: usize) -> Result<RenderedPage, String> {
        render_djvu(self, index, None, false)
    }

    fn render_page_at(&self, index: usize, size: RenderSize) -> Result<RenderedPage, String> {
        size.validate()?;
        render_djvu(self, index, Some(size), false)
    }
    fn render_smoothed(&self, index: usize, size: RenderSize) -> Result<RenderedPage, String> {
        size.validate()?;
        render_djvu(self, index, Some(size), true)
    }
}

fn render_djvu(
    document: &DjvuAdapter,
    index: usize,
    target: Option<RenderSize>,
    smooth: bool,
) -> Result<RenderedPage, String> {
    if index >= document.document.page_count() {
        return Err(format!(
            "Страница {} вне диапазона",
            index.saturating_add(1)
        ));
    }
    let start = Instant::now();
    let page = document
        .document
        .inner()
        .page(index)
        .map_err(|error| format!("Не удалось прочесть страницу DjVu: {error}"))?
        .clone();
    if page.width() == 0 || page.height() == 0 {
        return Err("Неверные размеры страницы DjVu".into());
    }
    let mut options = target.map_or_else(
        || RenderOptions::fit_to_box(&page, 950, 1350),
        |size| RenderOptions::fit_to_box(&page, size.width, size.height),
    );
    if let Some(size) = target {
        // The compositor takes native orientation; its INFO rotation
        // produces the requested display-oriented dimensions afterwards.
        (options.width, options.height) =
            if matches!(page.rotation(), Rotation::Cw90 | Rotation::Ccw90) {
                (size.height, size.width)
            } else {
                (size.width, size.height)
            };
    }
    // The decoder's own downscaling makes glyphs look heavy. Render closer to
    // the scan resolution and average the pixels down to the requested size.
    let shown = (options.width, options.height);
    let factor = target
        .filter(|s| smooth && s.width.max(s.height) > 256)
        .map_or(1.0, |_| {
            supersample_factor((page.width().into(), page.height().into()), shown)
        });
    options.width = (f64::from(options.width) * factor) as u32;
    options.height = (f64::from(options.height) * factor) as u32;
    let result = render_pixmap(&page, &options);
    // Clone resets a lazy page's raw-chunk and decoded-layer caches. Drop
    // this temporary page on success/error; only shared dictionaries stay
    // with the document. The UI owns the bounded RGBA preview cache.
    drop(page);
    let raster = result.map_err(|error| {
            eprintln!("DjVu render error on page {}: {error}", index + 1);
            "Не удалось показать страницу DjVu. Данные повреждены или используют неподдерживаемое кодирование.".to_owned()
        })?;
    let expected = (raster.width as usize)
        .checked_mul(raster.height as usize)
        .and_then(|pixels| pixels.checked_mul(4));
    if raster.width == 0 || raster.height == 0 || expected != Some(raster.data.len()) {
        return Err("Неверный размер RGBA-буфера DjVu".into());
    }
    let (width, height, data) = match target {
        Some(size)
            if factor > 1.0 && (size.width, size.height) != (raster.width, raster.height) =>
        {
            let data = area_downsample(
                &raster.data,
                (raster.width as usize, raster.height as usize),
                (size.width as usize, size.height as usize),
            );
            (size.width, size.height, data)
        }
        _ => (raster.width, raster.height, raster.data),
    };
    if target.is_some_and(|size| size.width != width || size.height != height) {
        return Err("DjVu-декодер вернул неверное разрешение страницы".into());
    }
    Ok(RenderedPage {
        rgba: data,
        width,
        height,
        elapsed: start.elapsed(),
    })
}

// A printed table of contents often survives as OCR even without a NAVM chunk.
// Inspect only the ends of the book, and never override native bookmarks.
fn printed_outline(
    reader: &DjvuAdapter,
    count: usize,
    cancelled: &AtomicBool,
) -> Result<crate::document_reader::DocumentOutline, String> {
    use crate::document_reader::OutlineBuilder;
    let mut votes = [0usize; 17];
    let mut entries = Vec::new();
    let mut continuation = None;
    let mut previous = 0;
    for index in (0..count.min(16)).chain(count.saturating_sub(16).max(16)..count) {
        if cancelled.load(Ordering::Acquire) {
            return Err("Чтение оглавления отменено".into());
        }
        let Ok(Some(text)) = reader.page_text(index) else {
            continue;
        };
        if text.len() > 128 * 1024 {
            continue;
        }
        let lines: Vec<&str> = text
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .take(400)
            .collect();
        let heading = lines.iter().take(3).position(|line| {
            if line.len() > 65 {
                return false;
            }
            let key: String = line
                .chars()
                .filter(|c| c.is_alphabetic())
                .flat_map(char::to_lowercase)
                .collect();
            matches!(
                key.as_str(),
                "оглавление" | "содержание" | "contents" | "tableofcontents"
            )
        });
        if heading.is_none() {
            for line in lines.iter().take(3).chain(lines.iter().rev().take(2)) {
                if let Ok(page) = line.parse::<usize>()
                    && page > 0
                    && page.abs_diff(index + 1) <= 8
                {
                    votes[index + 9 - page] += 1;
                    break;
                }
            }
        }
        let Some(start) = heading
            .map(|n| n + 1)
            .or_else(|| (continuation == Some(index)).then_some(0))
        else {
            continue;
        };
        let mut group = Vec::new();
        let mut prefix = String::new();
        let mut last = previous;
        for line in &lines[start..] {
            let raw = line.trim_end_matches(['.', ' ', '·']);
            let label = raw.trim_end_matches(|c: char| c.is_ascii_digit());
            let number = raw[label.len()..].parse::<usize>().ok();
            let title = label.trim_end_matches([' ', '.', '·', '…', '-', '_', '\t']);
            if number.is_none()
                || title.is_empty()
                || (raw.starts_with("Глава ") && raw.split_whitespace().count() == 2)
            {
                if prefix.len() < 180 && raw.chars().any(char::is_alphabetic) {
                    if !prefix.is_empty() {
                        prefix.push(' ');
                    }
                    prefix.push_str(raw);
                }
                continue;
            }
            let n = number.unwrap();
            if n == 0 || n > count + 8 || n < last || title.ends_with([',', '(', '/']) {
                prefix.clear();
                continue;
            }
            let name = if prefix.is_empty() {
                title.to_string()
            } else {
                format!("{prefix} {title}")
            };
            prefix.clear();
            if name.chars().filter(|c| c.is_alphabetic()).take(3).count() < 3 || name.len() > 480 {
                continue;
            }
            group.push((name, n));
            last = n;
        }
        if group.len() >= 3 && group.first().unwrap().1 < last {
            entries.extend(group);
            previous = last;
            continuation = Some(index + 1);
        } else {
            continuation = None;
        }
    }
    let mut ranked: Vec<_> = votes.into_iter().enumerate().collect();
    ranked.sort_by_key(|&(_, n)| std::cmp::Reverse(n));
    let offset = if ranked[0].1 >= 2 && ranked[0].1 > ranked[1].1 {
        ranked[0].0 as isize - 8
    } else {
        0
    };
    let mut builder = OutlineBuilder::default();
    for (name, page) in entries {
        let Some(target) = (page - 1).checked_add_signed(offset).filter(|p| *p < count) else {
            continue;
        };
        if builder.push(&name, None, Some(target), 0).is_none() {
            break;
        }
    }
    Ok(builder.outline)
}

/// How much larger than the shown size to decode: never above the scan's own
/// resolution, 2x, or a temporary buffer of 8 megapixels.
fn supersample_factor(native: (u32, u32), shown: (u32, u32)) -> f64 {
    let (w, h) = (f64::from(shown.0), f64::from(shown.1));
    // djvu-rs 0.46 uses a binary max-pooled JB2 mask when round(1.5 / scale)
    // reaches 4. Above that width its native coverage filter already smooths.
    let min_width = (f64::from(native.0) * 3.0 / 7.0).floor() + 1.0;
    if w >= min_width {
        return 1.0;
    }
    ((min_width + 1.0) / w)
        .max(2.0)
        .min(f64::from(native.0) / w)
        .min(f64::from(native.1) / h)
        .min((8_000_000.0 / (w * h)).sqrt())
        .clamp(1.0, 8.0)
}

/// Exact area averaging of an RGBA image; `from` must not be smaller than `to`.
fn area_downsample(data: &[u8], from: (usize, usize), to: (usize, usize)) -> Vec<u8> {
    // Source cells covered by destination cell `i`, with their integer weights.
    let spans = |from: usize, to: usize, i: usize| {
        let (lo, hi) = (i * from, (i + 1) * from);
        (lo / to..hi.div_ceil(to)).map(move |j| (j, (hi.min((j + 1) * to) - lo.max(j * to)) as u64))
    };
    if from == (2 * to.0, 2 * to.1) {
        let mut out = vec![0u8; to.0 * to.1 * 4];
        for (pair, dest) in data
            .chunks_exact(from.0 * 8)
            .zip(out.chunks_exact_mut(to.0 * 4))
        {
            let (top, bottom) = pair.split_at(from.0 * 4);
            for ((a, b), pixel) in top
                .as_chunks::<8>()
                .0
                .iter()
                .zip(bottom.as_chunks::<8>().0)
                .zip(dest.as_chunks_mut::<4>().0)
            {
                for c in 0..4 {
                    pixel[c] = ((u16::from(a[c])
                        + u16::from(a[c + 4])
                        + u16::from(b[c])
                        + u16::from(b[c + 4])
                        + 2)
                        / 4) as u8;
                }
            }
        }
        return out;
    }
    let mut out = Vec::with_capacity(to.0 * to.1 * 4);
    let mut row = vec![0u64; to.0 * 4];
    let total = (from.0 * from.1) as u64;
    for y in 0..to.1 {
        row.fill(0);
        for (sy, wy) in spans(from.1, to.1, y) {
            let line = &data[sy * from.0 * 4..(sy + 1) * from.0 * 4];
            for (x, sum) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                for (sx, wx) in spans(from.0, to.0, x) {
                    for (c, value) in sum.iter_mut().enumerate() {
                        *value += u64::from(line[sx * 4 + c]) * wx * wy;
                    }
                }
            }
        }
        out.extend(row.iter().map(|sum| ((sum + total / 2) / total) as u8));
    }
    out
}
