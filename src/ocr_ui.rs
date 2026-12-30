//! Session-scoped OCR. Only owned layouts and typed replies cross the UI boundary.
use crate::{
    AppWindow,
    djvu_ocr::{Revision, revision},
    document_reader::{PageTextLayout, RenderSize},
    document_session::DocumentSession,
    document_version::Key,
    document_worker::WorkerRequest,
    ocr::Language,
    ocr_store,
};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
};

use slint::Model;

const CHANGED: &str = "Файл изменился. Откройте книгу заново.";
const UNAVAILABLE: &str = "Сервис распознавания недоступен";

/// Opening a background tab must not replace the active tab's OCR notice.
pub fn restore(s: &mut DocumentSession) {
    let notice = match ocr_store::load(&s.resolved_path) {
        Ok(stored) if !stored.pages.is_empty() => {
            let count = stored.pages.len();
            let outline = crate::outline_from_text::compose_from_stored(&stored, s.count);
            s.selection.ocr = stored.layouts;
            if !outline.nodes.is_empty() {
                s.outline.replace_synthesized(outline);
            }
            format!("Восстановлен текст {count} страниц из профиля")
        }
        Ok(_) => String::new(),
        Err(reason) => format!("Распознанный текст не загружен. {reason}"),
    };
    s.ocr_restore_notice.set(notice);
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Ticket {
    key: Key,
    page: usize,
    revision: Option<Revision>,
}

enum Work {
    Render(RenderSize),
    Save(Arc<PageTextLayout>),
}

enum Outcome {
    Native,
    Recognized(PageTextLayout),
    Saved(Result<(), &'static str>),
    Failed(String),
    Fatal(String),
}

pub enum Task {
    Recognition(Recognition),
    Removal(Removal),
}

pub struct Removal {
    ticket: Ticket,
    path: PathBuf,
    cancelled: Arc<AtomicBool>,
    reply: mpsc::Receiver<Result<(), &'static str>>,
}

impl Drop for Removal {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

pub struct Recognition {
    ticket: Ticket,
    path: PathBuf,
    batch: bool,
    done: usize,
    skipped: usize,
    failed: usize,
    used: usize,
    stored: bool,
    unsaved: usize,
    pending: Option<Arc<PageTextLayout>>,
    cancelled: Arc<AtomicBool>,
    request: mpsc::SyncSender<(Ticket, Work)>,
    reply: mpsc::Receiver<(Ticket, Outcome)>,
}

impl Drop for Recognition {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

fn bytes(l: &PageTextLayout) -> usize {
    l.text.capacity()
        + l.glyphs.capacity() * std::mem::size_of::<crate::document_reader::TextGlyph>()
}

impl Recognition {
    fn belongs_to(&self, s: &DocumentSession) -> bool {
        s.key() == Some(self.ticket.key)
            && s.version.accepts(self.ticket.key)
            && s.resolved_path == self.path
            && self.ticket.page < s.count
    }

    fn source_current(&self, s: &DocumentSession) -> bool {
        self.ticket.revision == s.djvu_revision && revision(&self.path) == self.ticket.revision
    }

    fn schedule(&self, s: &DocumentSession, ui: &AppWindow) -> bool {
        let Some(row) = s.pages.row_data(self.ticket.page) else {
            return false;
        };
        let scale = 2400.0 / row.width_pt.max(row.height_pt).max(1.0);
        let size = RenderSize {
            width: (row.width_pt * scale).round().max(1.0) as u32,
            height: (row.height_pt * scale).round().max(1.0) as u32,
        };
        let n = self.ticket.page + 1;
        ui.set_ocr_notice(if self.batch {
            format!("Страница {n} из {} · Распознано {}", s.count, self.done).into()
        } else {
            format!("Распознаём страницу {n}…").into()
        });
        self.request
            .try_send((self.ticket, Work::Render(size)))
            .is_ok()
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
    let tx = tx.clone();
    start_with(s, ui, page, batch, move |ticket, size, language, flag| {
        let (render, pixels) = mpsc::channel();
        if tx
            .send(WorkerRequest::OcrRaster {
                key: ticket.key,
                index: ticket.page,
                size,
                cancelled: flag.clone(),
                reply: render,
            })
            .is_err()
        {
            return Outcome::Fatal(UNAVAILABLE.into());
        }
        let Ok(result) = pixels.recv() else {
            return Outcome::Fatal(UNAVAILABLE.into());
        };
        if flag.load(Ordering::Acquire) {
            return Outcome::Fatal("Остановлено".into());
        }
        match result {
            Ok(None) => Outcome::Native,
            Err(e) => Outcome::Failed(e),
            Ok(Some(image)) => match crate::ocr::recognize(image, language, flag) {
                Ok(layout) => Outcome::Recognized(layout),
                Err(e) if e == crate::ocr::EMPTY => Outcome::Failed(e),
                Err(e) => Outcome::Fatal(e),
            },
        }
    });
}

fn start_with(
    s: &mut DocumentSession,
    ui: &AppWindow,
    page: usize,
    batch: bool,
    mut recognize: impl FnMut(Ticket, RenderSize, Language, &Arc<AtomicBool>) -> Outcome
    + Send
    + 'static,
) {
    let Some(key) = s.key() else { return };
    if s.djvu_export.is_some()
        || s.editor.mode
        || s.ocr_task.is_some()
        || !s.visible.contains(&page)
        || page >= s.count
        || !s.version.accepts(key)
    {
        return;
    }
    let language = match ui.get_ocr_language() {
        1 => Language::English,
        2 => Language::Mixed,
        _ => Language::Russian,
    };
    let cancelled = Arc::new(AtomicBool::new(false));
    let flag = cancelled.clone();
    let path = s.resolved_path.clone();
    let stamp = s.djvu_revision;
    if revision(&path) != stamp {
        ui.set_ocr_notice(CHANGED.into());
        return;
    }
    let (request, work) = mpsc::sync_channel::<(Ticket, Work)>(1);
    let (send, reply) = mpsc::sync_channel(1);
    // One page at a time: render -> UI approval -> durable save -> UI ack.
    // The existing OCR thread is also the writer. It never owns a Slint
    // object or a decoder and never holds the profile lock during OCR.
    let worker = std::thread::Builder::new()
        .name("Digamma OCR".into())
        .spawn(move || {
            let mut pending = None;
            while let Ok((ticket, job)) = work.recv() {
                if flag.load(Ordering::Acquire) || ticket.key != key || ticket.revision != stamp {
                    break;
                }
                let outcome = match job {
                    Work::Render(size) => {
                        let permit = ocr_store::prepare(&path);
                        let result = recognize(ticket, size, language, &flag);
                        if matches!(result, Outcome::Recognized(_)) {
                            pending = Some((ticket, permit));
                        }
                        result
                    }
                    Work::Save(layout) => {
                        let Some((approved, permit)) = pending.take() else {
                            break;
                        };
                        if approved != ticket {
                            break;
                        }
                        let current = || {
                            !flag.load(Ordering::Acquire)
                                && stamp.is_some()
                                && revision(&path) == stamp
                        };
                        let result = permit.and_then(|permit| {
                            permit.store(language.tag(), ticket.page, &layout, current)
                        });
                        Outcome::Saved(result)
                    }
                };
                if flag.load(Ordering::Acquire) || send.send((ticket, outcome)).is_err() {
                    break;
                }
            }
        });
    let task = Recognition {
        ticket: Ticket {
            key,
            page: if batch { 0 } else { page },
            revision: stamp,
        },
        path: s.resolved_path.clone(),
        batch,
        done: 0,
        failed: 0,
        skipped: 0,
        used: s.selection.ocr.values().map(|l| bytes(l)).sum(),
        stored: false,
        unsaved: 0,
        pending: None,
        cancelled,
        request,
        reply,
    };
    if worker.is_err() || !task.schedule(s, ui) {
        ui.set_ocr_notice("Не удалось запустить распознавание".into());
        return;
    }
    s.ocr_task = Some(Task::Recognition(task));
    ui.set_ocr_busy(true);
}

fn finish(s: &mut DocumentSession, ui: &AppWindow, task: Recognition, notice: String) {
    task.cancelled.store(true, Ordering::Release);
    ui.set_ocr_busy(false);
    if !task.belongs_to(s) {
        return;
    }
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
    if task.stored {
        rebuild_outline(s);
    }
    if (task.done > 0 || task.stored) && !s.search.query.is_empty() {
        crate::clear_search_highlights(s);
        s.search.edit(s.search.query.clone(), s.count);
        crate::show_search(ui, &s.search);
    }
}

// The selection map contains only acknowledged results (including explicitly
// warned in-memory text). Finishing a batch must not reload the profile on UI.
fn rebuild_outline(s: &mut DocumentSession) {
    let mut composer = crate::outline_from_text::Composer::new(s.count);
    for (&index, layout) in &s.selection.ocr {
        composer.feed(index, &layout.text);
    }
    s.outline.replace_synthesized(composer.finish());
}

pub fn remove(s: &mut DocumentSession, ui: &AppWindow, page: Option<usize>) {
    if s.djvu_export.is_some() || (s.ocr_task.is_none() && s.selection.ocr.is_empty()) {
        return;
    }
    if s.djvu_revision.is_none() || s.djvu_revision != revision(&s.resolved_path) {
        ui.set_ocr_notice(CHANGED.into());
        return;
    }
    // Cancel first without treating an in-flight save as acknowledged.
    // The profile lock and generation fence a late commit from this or another tab.
    if s.ocr_task.take().is_some() {
        ui.set_ocr_busy(false);
    }
    if let Some(page) = page {
        match ocr_store::needs_migration(&s.resolved_path) {
            Ok(true) => return remove_legacy(s, ui, page),
            Err(error) => return ui.set_ocr_notice(error.into()),
            Ok(false) => (),
        }
    }
    let result = ocr_store::remove(&s.resolved_path, page);
    finish_remove(s, ui, page, result);
}

fn remove_legacy(s: &mut DocumentSession, ui: &AppWindow, page: usize) {
    let Some(key) = s.key() else { return };
    if page >= s.count || !s.version.accepts(key) {
        return;
    }
    let ticket = Ticket {
        key,
        page,
        revision: s.djvu_revision,
    };
    let path = s.resolved_path.clone();
    let cancelled = Arc::new(AtomicBool::new(false));
    let flag = cancelled.clone();
    let (send, reply) = mpsc::sync_channel(1);
    let worker = std::thread::Builder::new()
        .name("Digamma OCR removal".into())
        .spawn(move || {
            let current = || !flag.load(Ordering::Acquire) && revision(&path) == ticket.revision;
            let result = ocr_store::remove_page_if(&path, page, current);
            let _ = send.send(result);
        });
    if worker.is_err() {
        return ui.set_ocr_notice(UNAVAILABLE.into());
    }
    s.ocr_task = Some(Task::Removal(Removal {
        ticket,
        path: s.resolved_path.clone(),
        cancelled,
        reply,
    }));
    ui.set_ocr_busy(true);
    ui.set_ocr_notice("Удаление распознавания страницы…".into());
}

fn poll_remove(s: &mut DocumentSession, ui: &AppWindow, removal: Removal) {
    let ticket = removal.ticket;
    if !s.version.accepts(ticket.key) || s.resolved_path != removal.path || ticket.page >= s.count {
        ui.set_ocr_busy(false);
        return;
    }
    let result = match removal.reply.try_recv() {
        Err(mpsc::TryRecvError::Empty) => {
            s.ocr_task = Some(Task::Removal(removal));
            return;
        }
        Err(_) => Err(UNAVAILABLE),
        Ok(result) => result,
    };
    ui.set_ocr_busy(false);
    if revision(&removal.path) != ticket.revision || s.djvu_revision != ticket.revision {
        return ui.set_ocr_notice(CHANGED.into());
    }
    finish_remove(s, ui, Some(ticket.page), result);
}

fn finish_remove(
    s: &mut DocumentSession,
    ui: &AppWindow,
    page: Option<usize>,
    result: Result<(), &'static str>,
) {
    if let Err(e) = result {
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
    rebuild_outline(s);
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
        let Task::Recognition(task) = task else {
            ui.set_ocr_busy(false);
            ui.set_ocr_notice("Остановлено".into());
            return;
        };
        let text = if task.batch {
            task.summary("Остановлено")
        } else {
            "Остановлено".into()
        };
        finish(s, ui, task, text);
    }
}

pub fn poll(s: &mut DocumentSession, ui: &AppWindow) {
    let Some(task) = s.ocr_task.take() else {
        if ui.get_ocr_busy() {
            ui.set_ocr_busy(false);
            ui.set_ocr_notice("".into());
        }
        return;
    };
    let mut task = match task {
        Task::Recognition(task) => task,
        Task::Removal(removal) => return poll_remove(s, ui, removal),
    };
    let page = task.ticket.page;
    if !task.belongs_to(s) || (!task.batch && !s.visible.contains(&page)) || s.editor.mode {
        finish(s, ui, task, "Распознавание остановлено".into());
        return;
    }
    let outcome = match task.reply.try_recv() {
        Err(mpsc::TryRecvError::Empty) => {
            s.ocr_task = Some(Task::Recognition(task));
            return;
        }
        Err(_) if task.pending.is_some() => Outcome::Saved(Err(UNAVAILABLE)),
        Err(_) => Outcome::Fatal(UNAVAILABLE.into()),
        Ok((ticket, result)) if ticket == task.ticket => result,
        Ok(_) => return finish(s, ui, task, "Устаревший результат распознавания".into()),
    };
    // Stat only on a reply, never on every idle timer tick.
    if !task.source_current(s) {
        return finish(s, ui, task, CHANGED.into());
    }
    let outcome = if let Outcome::Recognized(layout) = outcome {
        if task.ticket.revision.is_none() {
            return finish(s, ui, task, CHANGED.into());
        }
        task.used = task
            .used
            .saturating_sub(s.selection.ocr.get(&page).map_or(0, |l| bytes(l)))
            .saturating_add(bytes(&layout));
        if task.used > paperflow_edit::snapshot_budget() / 8 {
            let text = task.summary("Недостаточно памяти");
            return finish(s, ui, task, text);
        }
        let layout = Arc::new(layout);
        task.pending = Some(layout.clone());
        if task
            .request
            .try_send((task.ticket, Work::Save(layout)))
            .is_ok()
        {
            s.ocr_task = Some(Task::Recognition(task));
            return;
        }
        Outcome::Saved(Err(UNAVAILABLE))
    } else {
        outcome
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
        Outcome::Recognized(_) => unreachable!("recognition is handled before acknowledgement"),
        Outcome::Saved(Err(ocr_store::STALE)) => {
            return finish(
                s,
                ui,
                task,
                "Кэш распознавания изменился. Повторите операцию.".into(),
            );
        }
        Outcome::Saved(stored) => {
            let Some(layout) = task.pending.take() else {
                return finish(s, ui, task, UNAVAILABLE.into());
            };
            let words = layout.glyphs.len();
            task.stored |= stored.is_ok();
            task.unsaved += usize::from(stored.is_err());
            let storage_note = stored.err();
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
        task.ticket.page += 1;
        if task.schedule(s, ui) {
            s.ocr_task = Some(Task::Recognition(task));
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
