//! Session-scoped OCR. This module owns only immutable layouts and reply channels.
use crate::{
    AppWindow,
    document_reader::{PageTextLayout, RenderSize},
    document_session::DocumentSession,
    document_version::Key,
    document_worker::WorkerRequest,
};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};

use slint::Model;

enum Outcome {
    Native,
    Recognized(PageTextLayout),
    Failed(String),
    Fatal(String),
}

pub struct Task {
    key: Key,
    page: usize,
    batch: bool,
    done: usize,
    skipped: usize,
    failed: usize,
    used: usize,
    /// Result is persisted into the profile sidecar on arrival.
    stored: bool,
    unsaved: usize,
    language: crate::ocr::Language,
    cancelled: Arc<AtomicBool>,
    request: mpsc::Sender<(usize, RenderSize)>,
    reply: mpsc::Receiver<Outcome>,
}

impl Drop for Task {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

fn bytes(l: &PageTextLayout) -> usize {
    l.text.capacity()
        + l.glyphs.capacity() * std::mem::size_of::<crate::document_reader::TextGlyph>()
}

impl Task {
    fn schedule(&self, s: &DocumentSession, ui: &AppWindow) -> bool {
        let Some(row) = s.pages.row_data(self.page) else {
            return false;
        };
        let scale = 2400.0 / row.width_pt.max(row.height_pt).max(1.0);
        let size = RenderSize {
            width: (row.width_pt * scale).round().max(1.0) as u32,
            height: (row.height_pt * scale).round().max(1.0) as u32,
        };
        let n = self.page + 1;
        ui.set_ocr_notice(if self.batch {
            format!("Страница {n} из {} · Распознано {}", s.count, self.done).into()
        } else {
            format!("Распознаём страницу {n}…").into()
        });
        self.request.send((self.page, size)).is_ok()
    }
    fn summary(&self, title: &str) -> String {
        format!(
            "{title} · Распознано {} · С текстом {} · Без результата {}",
            self.done, self.skipped, self.failed
        )
    }
}

pub fn start(
    s: &mut DocumentSession,
    ui: &AppWindow,
    page: usize,
    batch: bool,
    tx: &mpsc::Sender<WorkerRequest>,
) {
    let Some(key) = s.key() else { return };
    if s.djvu_export.is_some()
        || s.editor.mode
        || s.ocr_task.is_some()
        || !s.visible.contains(&page)
        || page >= s.count
    {
        return;
    }
    let language = match ui.get_ocr_language() {
        1 => crate::ocr::Language::English,
        2 => crate::ocr::Language::Mixed,
        _ => crate::ocr::Language::Russian,
    };
    let cancelled = Arc::new(AtomicBool::new(false));
    let flag = cancelled.clone();
    let tx = tx.clone();
    let (request, work) = mpsc::channel();
    let (send, reply) = mpsc::channel();
    // Exactly one raster in flight. The UI acknowledges each page before the
    // next request, leaving the document worker available between pages.
    let worker = std::thread::Builder::new()
        .name("Digamma OCR".into())
        .spawn(move || {
            while let Ok((index, size)) = work.recv() {
                if flag.load(Ordering::Acquire) {
                    break;
                }
                let (render, pixels) = mpsc::channel();
                if tx
                    .send(WorkerRequest::OcrRaster {
                        key,
                        index,
                        size,
                        cancelled: flag.clone(),
                        reply: render,
                    })
                    .is_err()
                {
                    break;
                }
                let Ok(result) = pixels.recv() else { break };
                if flag.load(Ordering::Acquire) {
                    break;
                }
                let outcome = match result {
                    Ok(None) => Outcome::Native,
                    Err(e) => Outcome::Failed(e),
                    Ok(Some(image)) => match crate::ocr::recognize(image, language, &flag) {
                        Ok(layout) => Outcome::Recognized(layout),
                        Err(e) if e == crate::ocr::EMPTY => Outcome::Failed(e),
                        Err(e) => Outcome::Fatal(e),
                    },
                };
                if send.send(outcome).is_err() {
                    break;
                }
            }
        });
    let task = Task {
        key,
        page: if batch { 0 } else { page },
        batch,
        done: 0,
        failed: 0,
        skipped: 0,
        used: s.selection.ocr.values().map(|l| bytes(l)).sum(),
        stored: false,
        unsaved: 0,
        language,
        cancelled,
        request,
        reply,
    };
    if worker.is_err() || !task.schedule(s, ui) {
        ui.set_ocr_notice("Не удалось запустить распознавание".into());
        return;
    }
    s.ocr_task = Some(task);
    ui.set_ocr_busy(true);
}

fn finish(s: &mut DocumentSession, ui: &AppWindow, task: Task, notice: String) {
    ui.set_ocr_busy(false);
    ui.set_context_has_ocr(!s.selection.ocr.is_empty());
    let notice = if task.batch && task.unsaved > 0 {
        format!("{notice} · Не сохранено в профиль: {}", task.unsaved)
    } else if task.stored && s.format == Some(crate::format::DocumentFormat::Pdf) {
        format!("{notice} · OCR сохранён в профиле. Файл PDF не изменён.")
    } else {
        notice
    };
    ui.set_ocr_notice(notice.into());
    // Newly stored OCR text can produce a better outline from the TOC pages.
    if task.stored && task.batch {
        rebuild_stored_outline(s);
    }
    if (task.done > 0 || task.stored) && !s.search.query.is_empty() {
        crate::clear_search_highlights(s);
        s.search.edit(s.search.query.clone(), s.count);
        crate::show_search(ui, &s.search);
    }
}

/// Recompute the synthesized outline when stored OCR text is available.
fn rebuild_stored_outline(s: &mut DocumentSession) {
    if s.format.is_none() {
        return;
    }
    let Ok(stored) = crate::ocr_store::load(&s.resolved_path) else {
        return;
    };
    if stored.pages.is_empty() {
        return;
    }
    let outline = crate::outline_from_text::compose_from_stored(&stored, s.count);
    if outline.nodes.is_empty() {
        return;
    }
    s.outline.replace_synthesized(outline);
}

pub fn remove(s: &mut DocumentSession, ui: &AppWindow, page: Option<usize>) {
    if s.ocr_task.is_some() || s.djvu_export.is_some() || s.selection.ocr.is_empty() {
        return;
    }
    if s.format == Some(crate::format::DocumentFormat::Djvu)
        && s.djvu_revision != crate::djvu_ocr::revision(&s.resolved_path)
    {
        ui.set_ocr_notice("Файл изменился. Откройте книгу заново.".into());
        return;
    }
    if let Err(e) = crate::ocr_store::remove(&s.resolved_path, page) {
        ui.set_ocr_notice(e.into());
        return;
    }
    s.selection.clear();
    for &index in s.selection.ocr.keys() {
        if page.is_none_or(|i| i == index) {
            s.selection.pending.remove(&index);
            s.selection.layouts.remove(&index);
        }
    }
    s.selection.ocr.retain(|&i, _| page.is_some_and(|p| p != i));
    ui.set_context_has_ocr(!s.selection.ocr.is_empty());
    let mut composer = crate::outline_from_text::Composer::new(s.count);
    for (&index, layout) in &s.selection.ocr {
        composer.feed(index, &layout.text);
    }
    s.outline.replace_synthesized(composer.finish());
    crate::paint_selection(ui, s);
    crate::refresh_hover(s, ui);
    if !s.search.query.is_empty() {
        crate::clear_search_highlights(s);
        s.search.edit(s.search.query.clone(), s.count);
        crate::show_search(ui, &s.search);
    }
    ui.set_ocr_notice(if page.is_some() {
        "Распознавание страницы удалено".into()
    } else {
        "Распознавание документа удалено".into()
    });
}

pub fn stop(s: &mut DocumentSession, ui: &AppWindow) {
    if let Some(task) = s.ocr_task.take() {
        let text = if task.batch {
            task.summary("Остановлено")
        } else {
            "Остановлено".into()
        };
        finish(s, ui, task, text);
    }
}

pub fn poll(s: &mut DocumentSession, ui: &AppWindow) {
    let Some(mut task) = s.ocr_task.take() else {
        if ui.get_ocr_busy() {
            ui.set_ocr_busy(false);
            ui.set_ocr_notice("".into());
        }
        return;
    };
    let page = task.page;
    if s.key() != Some(task.key) || (!task.batch && !s.visible.contains(&page)) || s.editor.mode {
        finish(s, ui, task, "Распознавание остановлено".into());
        return;
    }
    let outcome = match task.reply.try_recv() {
        Err(mpsc::TryRecvError::Empty) => {
            s.ocr_task = Some(task);
            return;
        }
        Err(_) => Outcome::Fatal("Сервис распознавания недоступен".into()),
        Ok(result) => result,
    };
    let notice = match outcome {
        Outcome::Fatal(e) => return finish(s, ui, task, e),
        Outcome::Native => {
            task.skipped += 1;
            "На странице уже есть текст".to_owned()
        }
        Outcome::Failed(e) => {
            task.failed += 1;
            e
        }
        Outcome::Recognized(layout) => {
            task.used -= s.selection.ocr.get(&page).map_or(0, |l| bytes(l));
            task.used += bytes(&layout);
            if task.used > paperflow_edit::snapshot_budget() / 8 {
                let text = task.summary("Недостаточно памяти");
                return finish(s, ui, task, text);
            }
            if s.format == Some(crate::format::DocumentFormat::Djvu)
                && s.djvu_revision != crate::djvu_ocr::revision(&s.resolved_path)
            {
                return finish(s, ui, task, "Файл изменился. Откройте книгу заново.".into());
            }
            let words = layout.glyphs.len();
            // Persist the page into the profile sidecar before it becomes
            // visible, so a crash right after recognition keeps the result.
            let stored =
                crate::ocr_store::store_page(&s.resolved_path, task.language.tag(), page, &layout);
            task.stored |= stored.is_ok();
            task.unsaved += usize::from(stored.is_err());
            let storage_note = stored.err();
            let layout = Arc::new(layout);
            s.selection.ocr.insert(page, layout.clone());
            ui.set_context_has_ocr(true);
            task.done += 1;
            if s.visible.contains(&page) {
                if !task.batch
                    || s.selection
                        .selected
                        .as_ref()
                        .is_some_and(|span| span.range(page, layout.text.len()).is_some())
                {
                    s.selection.clear();
                }
                s.selection.pending.remove(&page);
                s.selection
                    .layouts
                    .insert(page, Ok(Some((*layout).clone())));
                if !task.batch {
                    ui.set_active_tool(0);
                }
                crate::paint_selection(ui, s);
                crate::refresh_hover(s, ui);
            }
            format!(
                "Стр. {} · Распознано слов: {words}. Выделите текст мышью.{}",
                page + 1,
                storage_note
                    .map(|e| format!(" Текст не сохранён: {e}"))
                    .unwrap_or_default()
            )
        }
    };
    if task.batch && page + 1 < s.count {
        task.page += 1;
        if task.schedule(s, ui) {
            s.ocr_task = Some(task);
        } else {
            finish(s, ui, task, "Не удалось продолжить распознавание".into());
        }
        return;
    }
    let text = if task.batch {
        task.summary("Готово")
    } else {
        notice
    };
    finish(s, ui, task, text);
}
