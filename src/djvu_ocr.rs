//! Export a new, self-contained book. Never rewrite a viewer-backed file.
use crate::{
    AppWindow,
    djvu_engine::{DjvuAdapter, MEMORY, book_limit, read_book},
    document_reader::{DocumentReader, OcrPages, PageTextLayout},
    document_session::DocumentSession,
    format::DocumentFormat,
};
use djvu_rs::{
    Document, Rotation,
    djvu_mut::DjVuDocumentMut,
    text::{Rect, TextLayer, TextZone, TextZoneKind},
};
use std::{
    fs,
    io::{ErrorKind, Write},
    path::Path,
    sync::{atomic::AtomicBool, mpsc},
    time::SystemTime,
};

pub type Revision = (u64, SystemTime);
pub fn revision(path: &Path) -> Option<Revision> {
    let meta = fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()?))
}

type Result<T> = std::result::Result<T, &'static str>;
const CHANGED: &str = "Файл изменился или недоступен. Откройте книгу заново.";
const INVALID: &str = "Не удалось изменить структуру DjVu. Копия не создана.";
const VERIFY: &str = "Проверка текстового слоя не пройдена. Копия не создана.";

fn axis(v: f32, size: f32, extent: u32) -> (u32, u32) {
    let start = ((v * extent as f32).round() as u32).min(extent - 1);
    let end = (((v + size) * extent as f32).round() as u32).clamp(start + 1, extent);
    (start, end - start)
}

fn layer(layout: &PageTextLayout, w: u32, h: u32, rotation: Rotation) -> Result<TextLayer> {
    // DjVu zones store signed 16-bit deltas in unrotated INFO coordinates.
    if w == 0 || h == 0 || w.max(h) > i16::MAX as u32 || layout.glyphs.is_empty() {
        return Err("Размер страницы или зоны OCR не поддерживаются.");
    }
    let (dw, dh, inverse) = match rotation {
        Rotation::Cw90 => (h, w, Rotation::Ccw90),
        Rotation::Ccw90 => (h, w, Rotation::Cw90),
        other => (w, h, other),
    };
    let mut lines: Vec<TextZone> = Vec::new();
    let mut words = Vec::new();
    let mut first = 0;
    for (i, g) in layout.glyphs.iter().enumerate() {
        let (x, width) = axis(g.rect.x, g.rect.width, dw);
        let (y, height) = axis(g.rect.y, g.rect.height, dh);
        let rect = Rect {
            x,
            y,
            width,
            height,
        }
        .rotate(dw, dh, inverse);
        let text = &layout.text[g.range.clone()];
        words.push(TextZone {
            kind: TextZoneKind::Word,
            rect,
            text: text.into(),
            children: vec![],
        });
        if let Some(next) = layout.glyphs.get(i + 1)
            && !layout.text[g.range.end..next.range.start].contains('\n')
        {
            continue;
        }
        let mut r = words[0].rect.clone();
        for word in &words[1..] {
            let b = &word.rect;
            let right = (r.x + r.width).max(b.x + b.width);
            let bottom = (r.y + r.height).max(b.y + b.height);
            r.x = r.x.min(b.x);
            r.y = r.y.min(b.y);
            r.width = right - r.x;
            r.height = bottom - r.y;
        }
        lines.push(TextZone {
            kind: TextZoneKind::Line,
            rect: r,
            text: layout.text[layout.glyphs[first].range.start..g.range.end].into(),
            children: std::mem::take(&mut words),
        });
        first = i + 1;
    }
    Ok(TextLayer {
        text: layout.text.clone(),
        zones: vec![TextZone {
            kind: TextZoneKind::Page,
            rect: Rect {
                x: 0,
                y: 0,
                width: w,
                height: h,
            },
            text: layout.text.clone(),
            children: lines,
        }],
    })
}

// None means the user explicitly requested removal of every embedded layer.
fn rewrite(bytes: Vec<u8>, count: usize, pages: Option<&OcrPages>) -> Result<(Vec<u8>, usize)> {
    let mut book = DjVuDocumentMut::from_bytes(&bytes).map_err(|_| INVALID)?;
    let source = Document::from_bytes(bytes).map_err(|_| INVALID)?;
    if count == 0 || book.page_count() != count || source.page_count() != count {
        return Err(INVALID);
    }
    let mut changed = 0;
    if let Some(pages) = pages {
        for (&index, layout) in pages {
            let page = source.inner().page(index).map_err(|_| INVALID)?.clone();
            if page
                .text_layer_shared()
                .map_err(|_| INVALID)?
                .is_some_and(|l| {
                    l.text
                        .chars()
                        .any(|c| !c.is_whitespace() && !c.is_control())
                })
            {
                return Err("На странице уже есть встроенный текст. Копия не создана.");
            }
            let text = layer(
                layout,
                page.width().into(),
                page.height().into(),
                page.rotation(),
            )?;
            book.page_mut(index)
                .map_err(|_| INVALID)?
                .set_text_layer(&text)
                .map_err(|_| INVALID)?;
            changed += 1;
        }
    } else {
        for i in 0..count {
            let page = source.inner().page(i).map_err(|_| INVALID)?.clone();
            if page.text_layer_shared().map_err(|_| INVALID)?.is_some() {
                book.page_mut(i).map_err(|_| INVALID)?.remove_text_layer();
                changed += 1;
            }
        }
    }
    if changed == 0 {
        return Err("Нет текстового слоя для этой операции.");
    }
    drop(source);
    Ok((book.try_into_bytes().map_err(|_| INVALID)?, changed))
}

// Rounding normally moves an edge by <= 0.5 px. A subpixel word can
// expand to one pixel, moving its far edge by up to 1.5 px. Compare both
// snapped edges so that even a one-pixel translation fails. Only allow
// f32 error from normalization, clipping and adding the width back.
fn matches_axis(v: f32, len: f32, actual: f32, size: f32, extent: u16) -> bool {
    let (start, width) = axis(v, len, extent.into());
    let extent = f32::from(extent);
    let tolerance = 4.0 * f32::EPSILON * extent;
    (actual * extent - start as f32).abs() <= tolerance
        && ((actual + size) * extent - (start + width) as f32).abs() <= tolerance
}

fn verify_layout(check: &DjvuAdapter, index: usize, original: &PageTextLayout) -> Result<()> {
    // page_text_layout goes through ZoneGeometry::collect, including rotation
    // and disambiguation of repeated words by their ordered UTF-8 ranges.
    let restored = check
        .page_text_layout(index, &AtomicBool::new(false))
        .map_err(|_| VERIFY)?
        .ok_or(VERIFY)?;
    let (w, h, _) = check.display_geometry(index).ok_or(VERIFY)?;
    if restored.text != original.text
        || restored.glyphs.len() != original.glyphs.len()
        || !restored
            .glyphs
            .iter()
            .zip(&original.glyphs)
            .all(|(got, want)| {
                let (a, b) = (got.rect, want.rect);
                got.range == want.range
                    && matches_axis(b.x, b.width, a.x, a.width, w)
                    && matches_axis(b.y, b.height, a.y, a.height, h)
            })
    {
        return Err(VERIFY);
    }
    Ok(())
}

fn export(
    src: &Path,
    dest: &Path,
    expected: Revision,
    count: usize,
    pages: Option<&OcrPages>,
) -> Result<usize> {
    if dest.exists() {
        return Err("Выберите новое имя. Существующие файлы не заменяются.");
    }
    if revision(src) != Some(expected) {
        return Err(CHANGED);
    }
    let limit = book_limit();
    if expected.0 > limit as u64 {
        return Err(MEMORY);
    }
    let bytes = read_book(src, limit).map_err(|error| match error.kind() {
        ErrorKind::OutOfMemory => MEMORY,
        _ => CHANGED,
    })?;
    if revision(src) != Some(expected) {
        return Err(CHANGED);
    }
    let (output, changed) = rewrite(bytes, count, pages)?;
    if output.len() > limit {
        return Err(MEMORY);
    }
    let mut temp = tempfile::Builder::new()
        .suffix(".djvu")
        .tempfile_in(dest.parent().ok_or(INVALID)?)
        .map_err(|_| "Не удалось создать файл в выбранной папке.")?;
    temp.write_all(&output)
        .and_then(|_| temp.as_file().sync_all())
        .map_err(|_| "Не удалось записать копию DjVu.")?;
    drop(output);
    // Reopen the actual bytes via Digamma, independently of the profile cache.
    let check =
        DjvuAdapter::open(temp.path()).map_err(|e| if e == MEMORY { MEMORY } else { VERIFY })?;
    if check.page_count().map_err(|_| VERIFY)? != count {
        return Err(VERIFY);
    }
    if let Some(pages) = pages {
        for (&index, original) in pages {
            verify_layout(&check, index, original)?;
        }
    } else {
        for i in 0..count {
            if check.page_text(i).map_err(|_| VERIFY)?.is_some() {
                return Err(VERIFY);
            }
        }
    }
    drop(check);
    if revision(src) != Some(expected) {
        return Err(CHANGED);
    }
    temp.persist_noclobber(dest)
        .map_err(|_| "Не удалось сохранить копию. Выберите новое имя и проверьте доступ.")?;
    Ok(changed)
}

pub fn start(s: &mut DocumentSession, ui: &AppWindow, strip: bool) {
    if s.format != Some(DocumentFormat::Djvu)
        || s.ocr_task.is_some()
        || s.djvu_export.is_some()
        || (!strip && s.selection.ocr.is_empty())
    {
        return;
    }
    let Some(stamp) = s.djvu_revision else {
        ui.set_ocr_notice(CHANGED.into());
        return;
    };
    let src = s.resolved_path.clone();
    let suffix = if strip { "без текста" } else { "OCR" };
    let name = s.path.file_stem().unwrap_or_default().to_string_lossy();
    let mut dialog = rfd::FileDialog::new()
        .set_title("Сохранить новую копию DjVu")
        .add_filter("DjVu", &["djvu", "djv"])
        .set_file_name(format!("{name} — {suffix}.djvu"));
    if let Some(dir) = s.path.parent() {
        dialog = dialog.set_directory(dir);
    }
    let Some(mut dest) = dialog.save_file() else {
        return;
    };
    if dest.extension().is_none() {
        dest.set_extension("djvu");
    }
    if !dest
        .extension()
        .is_some_and(|v| v.eq_ignore_ascii_case("djvu") || v.eq_ignore_ascii_case("djv"))
    {
        ui.set_ocr_notice("Выберите расширение .djvu или .djv.".into());
        return;
    }
    let count = s.count;
    let pages = (!strip).then(|| s.selection.ocr.clone());
    let (send, recv) = mpsc::channel();
    if std::thread::Builder::new()
        .name("Digamma DjVu export".into())
        .spawn(move || {
            let message = match export(&src, &dest, stamp, count, pages.as_ref()) {
                Ok(n) => format!(
                    "Сохранена копия {} · Страниц изменено: {n}",
                    dest.file_name().unwrap_or_default().to_string_lossy()
                ),
                Err(e) => e.to_owned(),
            };
            let _ = send.send(message);
        })
        .is_err()
    {
        ui.set_ocr_notice("Не удалось начать сохранение.".into());
        return;
    }
    s.djvu_export = Some(recv);
    ui.set_djvu_saving(true);
    ui.set_ocr_notice("Сохранение копии DjVu…".into());
}

pub fn poll(s: &mut DocumentSession, ui: &AppWindow) {
    let Some(rx) = &s.djvu_export else {
        return;
    };
    let notice = match rx.try_recv() {
        Err(mpsc::TryRecvError::Empty) => return,
        Err(_) => "Не удалось завершить сохранение DjVu.".to_owned(),
        Ok(text) => text,
    };
    s.djvu_export = None;
    ui.set_djvu_saving(false);
    ui.set_ocr_notice(notice.into());
}
