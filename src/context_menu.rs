//! Revision-scoped page menu and annotation composer. No native handles here.
use crate::worker_documents::{EditCommand, EditResult};
use crate::{
    AppWindow, document_reader::PageSize, document_session::DocumentSession, document_version::Key,
    document_worker::WorkerRequest, format::DocumentFormat, tab_manager::TabManager,
    text_selection::Span,
};
use paperflow_edit::annotation::{Change, Entry, Mark, Rect, ReplyTarget};
use slint::{ComponentHandle, Model};
use std::{cell::RefCell, rc::Rc, sync::mpsc};
use unicode_segmentation::UnicodeSegmentation;

pub(crate) const COLORS: [[u8; 3]; 6] = [
    [255, 218, 87],
    [91, 167, 245],
    [101, 195, 132],
    [245, 139, 145],
    [187, 145, 235],
    [244, 170, 95],
];
struct Point {
    key: Key,
    page: usize,
    xy: (f32, f32),
    size: PageSize,
}
struct Paste {
    at: Point,
    text: String,
    chosen: bool,
}
#[path = "djvu_notes.rs"]
mod djvu_notes;
#[path = "annotation_tools.rs"]
pub(crate) mod tools;
struct Loading {
    picked: bool,
    removing: bool,
    key: Key,
    selection: (usize, usize),
    size: PageSize,
    author: String,
    contents: String,
    reply: mpsc::Receiver<paperflow_edit::Result<EditResult>>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
}
impl Drop for Loading {
    fn drop(&mut self) {
        self.cancel
            .store(true, std::sync::atomic::Ordering::Release);
    }
}
#[derive(Default)]
pub struct State {
    local: djvu_notes::Local,
    gesture: Option<tools::Gesture>,
    quick: Option<(Key, Mark, PageSize)>,
    at: Option<Point>,
    compose: Option<(Key, Mark, PageSize)>,
    preparing: Option<(Key, Mark, PageSize)>,
    paste: Option<Paste>,
    author: String,
    // Editing an existing note may load someone else's name into the form.
    new_author: String,
    by_author: bool,
    color: usize,
    problem: String,
    editing: Option<Entry>,
    loading: Option<Loading>,
    keep_color: bool,
    deleting: Option<(Entry, PageSize)>,
    offset_x: String,
    offset_y: String,
}
impl State {
    pub fn refresh_local(&mut self) {
        if self.compose.is_none() && self.local.delete.is_none() {
            self.local = Default::default();
        }
    }
    pub fn show_local(&self, ui: &AppWindow) {
        self.local.show(ui);
    }
    pub fn select_local(&mut self, ui: &AppWindow, page: usize, index: usize) -> bool {
        self.local.select(ui, page, index)
    }
    fn place_reply(&mut self, key: Key, position: Option<(f32, f32)>) -> bool {
        let Some((draft_key, mark, _)) = &mut self.compose else {
            return false;
        };
        let Some(target) = &mut mark.reply_to else {
            return false;
        };
        if *draft_key != key
            || position.is_some_and(|(x, y)| !(0.0..=1.0).contains(&x) || !(0.0..=1.0).contains(&y))
        {
            return false;
        }
        target.manual_position = position.is_some();
        mark.point = position.unwrap_or_default();
        self.problem.clear();
        true
    }
    fn offset(&self) -> Option<[f32; 2]> {
        let parse = |text: &str| {
            if text.trim().is_empty() {
                return Some(0.0);
            }
            text.trim()
                .replace(',', ".")
                .parse::<f32>()
                .ok()
                .filter(|n| n.is_finite() && n.abs() <= 10000.0)
        };
        Some([parse(&self.offset_x)?, -parse(&self.offset_y)?])
    }
    pub fn at_risk(&self) -> bool {
        if let Some(e) = &self.editing {
            return self.compose.as_ref().is_some_and(|(_, m, _)| {
                m.contents != e.mark.contents
                    || self.author != e.mark.author
                    || (!self.keep_color && e.color != Some(effective(self)))
                    || self.offset().is_none_or(|v| v != [0.0; 2])
            });
        }
        self.compose.as_ref().is_some_and(|(_, m, _)| {
            !m.contents.trim().is_empty() || !m.rects.is_empty() || m.style.kind.drawing()
        })
    }
}
fn may_write(s: &DocumentSession) -> bool {
    s.format == Some(DocumentFormat::Pdf)
        && s.editor.mode_available()
        && !s.editor.busy()
        && !s.editor.changed_draft()
        && s.editor.candidate.is_none()
        && s.context.quick.is_none()
        && s.context.loading.is_none()
        && s.context.compose.is_none()
        && s.context.deleting.is_none()
}
fn effective(state: &State) -> [u8; 3] {
    COLORS[state.color]
}
impl State {
    fn recall_color(&mut self) {
        if self.by_author
            && let Some(index) = crate::library::author(&self.author)
        {
            self.color = index;
        }
    }
    pub fn committed(&mut self, before: Key) -> bool {
        if let Some((key, mark, _)) = self.preparing.take()
            && before == key
        {
            if self.by_author {
                crate::library::assign(&mark.author, self.color);
            }
            return self.editing.is_none() && !mark.contents.trim().is_empty();
        }
        false
    }
}
fn sample(ui: &AppWindow, state: &State) {
    let [r, g, b] = effective(state);
    ui.set_note_color_sample(slint::Color::from_rgb_u8(r, g, b));
}
fn reply_record(s: &DocumentSession) -> Option<&crate::document_reader::AnnotationRecord> {
    let panel = &s.inspector;
    let record = panel.scan.records.get(panel.visible_selection()?)?;
    (panel.open
        && panel.comments
        && panel.reply_list.is_none()
        && matches!(record.kind, "Заметка" | "Подсветка")
        && record.page < s.count
        && record.page < 32)
        .then_some(record)
}
fn can_revise_reply(s: &DocumentSession) -> bool {
    !s.editor.busy()
        && s.editor.candidate.is_some()
        && s.editor.reply_preview.is_some()
        && s.context
            .preparing
            .as_ref()
            .is_some_and(|(k, m, _)| Some(*k) == s.key() && m.reply_to.is_some())
}
pub fn show(ui: &AppWindow, s: &DocumentSession) {
    ui.set_tool_available(may_write(s));
    ui.set_pen_color(s.context.color as i32);
    let [red, green, blue] = effective(&s.context);
    ui.set_pen_sample(slint::Color::from_rgb_u8(red, green, blue));
    ui.set_comment_can_edit(may_write(s) && s.inspector.editable_selection().is_some());
    ui.set_comment_reply_available(reply_record(s).is_some());
    ui.set_comment_can_reply(may_write(s));
    ui.set_revise_reply_available(can_revise_reply(s));
    ui.set_note_editing(s.context.editing.is_some());
    ui.set_note_can_prepare(
        (s.format == Some(DocumentFormat::Djvu) || s.editor.mode_available())
            && s.context.compose.is_some()
            && (s.context.editing.is_none()
                || (s.context.at_risk() && s.context.offset().is_some())),
    );
    ui.set_note_open(s.context.compose.is_some());
    ui.set_delete_note_open(s.context.deleting.is_some() || s.context.local.delete.is_some());
    if let Some((e, _)) = &s.context.deleting {
        ui.set_delete_note_text(
            format!(
                "{} · страница {}\n{}\n{}\n\nУдаление можно отменить через Ctrl+Z.",
                e.mark.style.kind.label(!e.mark.rects.is_empty()),
                e.token.page,
                crate::review_authors::display_name(&e.mark.author),
                e.mark.contents.chars().take(500).collect::<String>(),
            )
            .into(),
        );
    }
    ui.set_note_busy(s.editor.busy());
    ui.set_note_warning(s.editor.issue.is_some() && s.context.problem.is_empty());
    ui.set_note_notice(
        if !s.context.problem.is_empty() {
            s.context.problem.as_str()
        } else if s.format==Some(DocumentFormat::Djvu) {
            "Пометка сохранится в профиле Digamma на этом устройстве. Файл DjVu останется прежним."
        } else if s.editor.issue.as_ref().is_some_and(|issue| issue.code == "reply_position") {
            "Нет места для значка. Выберите точку подальше от края листа и других пометок, затем повторите проверку."
        } else if s.editor.issue.is_some() {
            s.editor.notice.as_str()
        } else if s.editor.busy() {
            "Подготавливаем документ…"
        } else if s.context.compose.as_ref().is_some_and(|(_,m,_)| m.reply_to.is_some()) {
            "Выберите место без текста и рисунков. При сохранении проверим границы страницы и пересечения с пометками."
        } else {
            "Изменение появится на странице. Для записи в файл сохраните копию PDF."
        }
        .into(),
    );
    if let Some((_, m, _)) = &s.context.compose {
        ui.set_reply_page((m.page) as i32 - 1);
        ui.set_reply_manual(m.reply_to.as_ref().is_some_and(|t| t.manual_position));
        ui.set_reply_x(m.point.0);
        ui.set_reply_y(m.point.1);
        ui.set_note_reply_label(
            m.reply_to
                .as_ref()
                .map(|t| {
                    let name = crate::review_authors::display_name(&t.author);
                    let excerpt = t.contents.split_whitespace().collect::<Vec<_>>().join(" ");
                    format!(
                        "Стр. {} · {} · {}",
                        m.page,
                        name,
                        if excerpt.is_empty() {
                            "Без текста"
                        } else {
                            &excerpt
                        }
                    )
                })
                .unwrap_or_default()
                .into(),
        );
        ui.set_note_author(s.context.author.as_str().into());
        ui.set_note_offset_x(s.context.offset_x.as_str().into());
        ui.set_note_offset_y(s.context.offset_y.as_str().into());
        ui.set_note_contents(m.contents.as_str().into());
        ui.set_note_by_author(s.context.by_author);
        ui.set_note_color_index(if s.context.editing.is_some() {
            if s.context.keep_color {
                0
            } else {
                s.context.color as i32 + 1
            }
        } else {
            s.context.color as i32
        });
        ui.set_note_is_highlight(!m.rects.is_empty() || m.style.kind.drawing());
        ui.set_mark_label(m.style.kind.label(!m.rects.is_empty()).into());
        if s.context.keep_color && s.context.editing.is_some() {
            let [r, g, b] = m.rgb;
            ui.set_note_color_sample(slint::Color::from_rgb_u8(r, g, b));
        } else {
            sample(ui, &s.context);
        }
    }
}
fn word(text: &str, range: std::ops::Range<usize>) -> std::ops::Range<usize> {
    text.unicode_word_indices()
        .find_map(|(i, w)| {
            let r = i..i + w.len();
            (range.start < r.end && range.end > r.start).then_some(r)
        })
        .unwrap_or(range)
}
fn select_word(s: &mut DocumentSession, ui: &AppWindow, pointer: (f32, f32)) {
    if let Some(mut a) = crate::selection_anchor(s, ui, pointer, false) {
        if let Some(Ok(Some(layout))) = s.selection.layouts.get(&a.page) {
            a.range = word(&layout.text, a.range);
        }
        s.selection.cancel_copy();
        s.selection.drag = None;
        s.selection.selected = Some(Span::between(&a, &a));
        crate::paint_selection(ui, s);
    }
}
fn markup(s: &DocumentSession, at: &Point) -> Result<Vec<Rect>, &'static str> {
    let Some(span) = &s.selection.selected else {
        return Ok(vec![]);
    };
    if span.start.page != at.page || span.end.page != at.page {
        return Err(
            "Для пометки выделите текст на одной странице и нажмите на ней правой кнопкой.",
        );
    }
    let rects = s.selection.rects(at.page);
    if rects.is_empty()
        || rects.len() > 256
        || (s.format != Some(DocumentFormat::Djvu) && rects.iter().any(|r| r.coarse))
    {
        return Err(
            "Нет точных координат выделения. Выделите текст заново после загрузки страницы.",
        );
    }
    Ok(rects
        .iter()
        .map(|r| Rect {
            x: r.x,
            y: r.y,
            width: r.width,
            height: r.height,
        })
        .collect())
}
pub fn poll(ui: &AppWindow, s: &mut DocumentSession, tx: &mpsc::Sender<WorkerRequest>) {
    djvu_notes::poll(ui, s);
    if !s.editor.busy()
        && let Some((key, mark, size)) = s.context.quick.take()
        && s.key() == Some(key)
        && s.editor.mode_available()
        && s.editor.pdf_bound()
    {
        if !s.editor.prepare_annotation(key, size, mark, tx) {
            s.editor.annotation_error("annotation_stale_selection");
        }
        crate::edit_ui::show(ui, s);
    }
    if s.context
        .deleting
        .as_ref()
        .is_some_and(|(e, _)| Some(e.token.key) != s.key())
    {
        s.context.deleting = None;
    }
    if s.context
        .editing
        .as_ref()
        .is_some_and(|e| Some(e.token.key) != s.key())
    {
        s.context.editing = None;
    }
    if !s.editor.busy()
        && let Some(load) = s.context.loading.take()
        && s.key() == Some(load.key)
        && (load.picked
            || s.inspector
                .editable_selection()
                .and_then(|i| s.inspector.scan.records.get(i))
                .is_some_and(|r| (r.page, r.source_index) == load.selection))
        && s.editor.selected.is_none()
        && !s.editor.changed_draft()
        && s.editor.candidate.is_none()
    {
        match load.reply.try_recv() {
            Ok(Ok(EditResult::Annotation(e)))
                if e.token.key == load.key
                    && e.token.page as usize == load.selection.0 + 1
                    && (load.picked
                        || crate::document_reader::inspection_text(
                            &e.mark.author,
                            1024,
                            false,
                        )
                        .0 == load.author
                            && crate::document_reader::inspection_text(
                                &e.mark.contents,
                                8192,
                                true,
                            )
                            .0 == load.contents) =>
            {
                if load.picked {
                    ui.set_active_tool(0);
                }
                if !load.removing && e.mark.style.kind != paperflow_edit::annotation::Kind::Standard
                {
                    s.editor.annotation_error("annotation_type_unsupported");
                    crate::edit_ui::show(ui, s);
                    return;
                }
                if load.removing {
                    s.context.deleting = Some((e, load.size));
                } else {
                    s.context.author = e.mark.author.clone();
                    s.context.by_author = false;
                    s.context.keep_color = true;
                    s.context.offset_x = "0".into();
                    s.context.offset_y = "0".into();
                    s.context.compose = Some((load.key, e.mark.clone(), load.size));
                    s.context.editing = Some(e);
                }
                s.context.problem.clear();
                show(ui, s);
                if !load.removing {
                    ui.invoke_focus_note();
                } else {
                    ui.invoke_focus_delete_cancel();
                }
            }
            Ok(Err(e)) => {
                s.editor.annotation_error(e.code);
                crate::edit_ui::show(ui, s);
            }
            Ok(_) => {
                s.editor.annotation_error("annotation_stale_selection");
                crate::edit_ui::show(ui, s);
            }
            Err(mpsc::TryRecvError::Empty) => {
                s.context.loading = Some(load);
            }
            Err(_) => {
                s.editor.annotation_error("worker_unavailable");
                crate::edit_ui::show(ui, s);
            }
        }
    }
    // The pending annotation also carries the author preference until commit.
    if !s.editor.busy()
        && s.editor.candidate.is_none()
        && let Some(draft) = s.context.preparing.take()
        && s.key() == Some(draft.0)
        && s.editor.issue.is_some()
    {
        s.context.compose = Some(draft);
    }
    if let Some(paste) = s.context.paste.take()
        && s.key() == Some(paste.at.key)
    {
        if s.editor.busy() {
            s.context.paste = Some(paste);
        } else if !paste.chosen {
            s.editor.choose(
                paste.at.key,
                (paste.at.page + 1) as u32,
                paste.at.size,
                paste.at.xy,
                &mut s.version.guard,
                tx,
            );
            s.context.paste = Some(Paste {
                chosen: true,
                ..paste
            });
        } else if s.editor.can_edit_text() {
            s.editor.change_text(paste.text, &mut s.version.guard, tx);
            ui.invoke_focus_edit_field();
        }
    }
    show(ui, s);
}
pub fn install(
    window: &AppWindow,
    tabs: &Rc<RefCell<TabManager>>,
    tx: &mpsc::Sender<WorkerRequest>,
) {
    tools::install(window, tabs, tx);
    djvu_notes::install(window, tabs);
    {
        let weak = window.as_weak();
        let tabs = Rc::clone(tabs);
        window.on_save_djvu_text(move || {
            if let Some(ui) = weak.upgrade()
                && let Some(s) = tabs.borrow_mut().active_mut()
            {
                crate::djvu_ocr::start(s, &ui, false);
            }
        });
    }
    {
        let weak = window.as_weak();
        let tabs = Rc::clone(tabs);
        let tx = tx.clone();
        window.on_reply_comment(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut tabs = tabs.borrow_mut();
            let Some(s) = tabs.active_mut().filter(|s| may_write(s)) else {
                return;
            };
            let Some(key) = s.key() else { return };
            let Some(record) = reply_record(s).cloned() else {
                return;
            };
            let Some(row) = s.pages.row_data(record.page) else {
                return;
            };
            let size = PageSize {
                width: row.width_pt,
                height: row.height_pt,
            };
            s.context.author.clone_from(&s.context.new_author);
            s.context.recall_color();
            let mark = Mark {
                style: Default::default(),
                reply_to: Some(ReplyTarget {
                    manual_position: false,
                    index: record.source_index,
                    count: record.source_count,
                    highlight: record.kind == "Подсветка",
                    author: record.author,
                    contents: record.contents,
                }),
                page: (record.page + 1) as u32,
                rects: Vec::new(),
                point: (0., 0.),
                author: s.context.author.clone(),
                contents: String::new(),
                rgb: effective(&s.context),
            };
            s.jump_to = Some(record.page);
            s.jump_rect = record.rect;
            s.editor.begin_annotation(key, &mut s.version.guard, &tx);
            s.context.editing = None;
            s.context.keep_color = false;
            s.context.problem.clear();
            s.context.compose = Some((key, mark, size));
            show(&ui, s);
            crate::edit_ui::show(&ui, s);
            ui.invoke_focus_note();
        });
    }
    for removing in [false, true] {
        let weak = window.as_weak();
        let tabs = Rc::clone(tabs);
        let tx = tx.clone();
        let action = move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let mut tabs = tabs.borrow_mut();
            let Some(s) = tabs.active_mut() else {
                return;
            };
            if !may_write(s) {
                return;
            }
            let Some(record) = s
                .inspector
                .editable_selection()
                .and_then(|i| s.inspector.scan.records.get(i))
                .cloned()
            else {
                return;
            };
            let Some(key) = s.key() else {
                return;
            };
            let Some(row) = s.pages.row_data(record.page) else {
                return;
            };
            s.jump_to = Some(record.page);
            s.jump_rect = record.rect;
            s.editor.begin_annotation(key, &mut s.version.guard, &tx);
            let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (reply_tx, reply) = mpsc::channel();
            if tx
                .send(WorkerRequest::Edit {
                    command: EditCommand::Annotation {
                        key,
                        page: (record.page + 1) as u32,
                        index: record.source_index,
                        cancel: std::sync::Arc::clone(&cancel),
                    },
                    reply: reply_tx,
                })
                .is_ok()
            {
                s.context.loading = Some(Loading {
                    picked: false,
                    removing,
                    key,
                    selection: (record.page, record.source_index),
                    size: PageSize {
                        width: row.width_pt,
                        height: row.height_pt,
                    },
                    author: record.author,
                    contents: record.contents,
                    reply,
                    cancel,
                });
            }
            crate::edit_ui::show(&ui, s);
        };
        if removing {
            window.on_remove_comment(action);
        } else {
            window.on_edit_comment(action);
        }
    }
    {
        let weak = window.as_weak();
        let tabs = Rc::clone(tabs);
        let tx = tx.clone();
        window.on_delete_note_finish(move |prepare| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let mut tabs = tabs.borrow_mut();
            let Some(s) = tabs.active_mut() else {
                return;
            };
            if let Some(index) = s.context.local.delete.take() {
                if prepare {
                    s.context.local.remove(&ui, &s.resolved_path, index);
                }
                ui.set_delete_note_open(false);
                ui.invoke_focus_document();
                return;
            }
            if let Some((entry, size)) = s.context.deleting.take()
                && prepare
                && s.key() == Some(entry.token.key)
                && !s.editor.prepare_annotation_removal(entry.token, size, &tx)
            {
                s.context.deleting = Some((entry, size));
            }
            show(&ui, s);
            crate::edit_ui::show(&ui, s);
            if s.context.deleting.is_some() {
                ui.invoke_focus_delete_cancel();
            } else {
                ui.invoke_focus_document();
            }
        });
    }
    {
        let weak = window.as_weak();
        let tabs = Rc::clone(tabs);
        window.on_context_request(move |x, y| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let mut tabs = tabs.borrow_mut();
            let Some(s) = tabs.active_mut() else {
                return;
            };
            let Some(key) = s.key() else {
                return;
            };
            let Some((page, px, py, ..)) = crate::pointer_on_page(s, &ui, (x, y), false) else {
                return;
            };
            let Some(row) = s.pages.row_data(page) else {
                return;
            };
            s.selection.drag = None;
            if !s.editor.mode && s.selection.selected.is_none() {
                select_word(s, &ui, (x, y));
            }
            let writable = may_write(s);
            let paste = arboard::Clipboard::new()
                .and_then(|mut c| c.get_text())
                .ok()
                .is_some_and(|t| paperflow_edit::supported_text(&t));
            ui.set_context_can_copy(s.selection.selected.is_some() || s.editor.selected.is_some());
            ui.set_context_can_paste(writable && paste);
            ui.set_context_can_mark(
                (writable || ui.get_is_djvu()) && !s.editor.mode && s.selection.selected.is_some(),
            );
            ui.set_context_can_comment(writable || ui.get_is_djvu());
            ui.set_context_can_select(!s.editor.mode);
            if !s.editor.mode {
                let path = s.resolved_path.to_string_lossy();
                ui.set_context_registered(crate::library::desk(|d| {
                    d.papers.contains_key(path.as_ref())
                }));
                ui.set_context_multi_page(
                    s.selection
                        .selected
                        .as_ref()
                        .is_some_and(|span| span.start.page != span.end.page),
                );
            }
            ui.set_context_has_ocr(!s.selection.ocr.is_empty());
            ui.set_context_page_ocr(s.selection.ocr.contains_key(&page));
            ui.set_context_can_ocr(
                !s.editor.mode
                    && (s.selection.ocr.contains_key(&page)
                        || !matches!(s.selection.layouts.get(&page), Some(Ok(Some(_))))),
            );
            ui.set_context_x(x);
            ui.set_context_y(y);
            s.context.at = Some(Point {
                key,
                page,
                xy: (px, py),
                size: PageSize {
                    width: row.width_pt,
                    height: row.height_pt,
                },
            });
            ui.set_context_open(true);
        });
    }
    {
        let weak = window.as_weak();
        let tabs = Rc::clone(tabs);
        let tx = tx.clone();
        {
            let weak = weak.clone();
            let tabs = tabs.clone();
            window.on_stop_ocr(move || {
                if let Some(ui) = weak.upgrade()
                    && let Some(s) = tabs.borrow_mut().active_mut()
                {
                    crate::ocr_ui::stop(s, &ui);
                }
            });
        }
        window.on_context_action(move |action| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            ui.set_context_open(false);
            let mut tabs = tabs.borrow_mut();
            let Some(s) = tabs.active_mut() else {
                return;
            };
            let Some(at) = s.context.at.take() else {
                return;
            };
            if s.key() != Some(at.key) {
                return;
            }
            match action {
                11..=14 if !s.editor.mode && s.format.is_some() => {
                    // Desk borrows the same tab manager and must see the selection intact.
                    drop(tabs);
                    let op = match action {
                        11 => "quote-book",
                        12 => "current-paper",
                        14 => "quote-library",
                        _ => "papers",
                    };
                    ui.global::<crate::Desk>().invoke_action(op.into(), 0);
                    return;
                }
                7 | 10 => crate::djvu_ocr::start(s, &ui, action == 10),
                8 | 9 => crate::ocr_ui::remove(s, &ui, (action == 8).then_some(at.page)),
                5 | 6 => crate::ocr_ui::start(s, &ui, at.page, action == 6, &tx),
                0 => {
                    if s.editor.mode {
                        if let Some(e) = &s.editor.selected {
                            let result = arboard::Clipboard::new()
                                .and_then(|mut c| c.set_text(e.object.text.clone()));
                            s.editor.notice = if result.is_ok() {
                                "Текст объекта скопирован"
                            } else {
                                "Не удалось открыть буфер обмена"
                            }
                            .into();
                        }
                    } else {
                        drop(tabs);
                        ui.invoke_copy_selection();
                        return;
                    }
                }
                1 if may_write(s) => {
                    if let Ok(text) = arboard::Clipboard::new().and_then(|mut c| c.get_text())
                        && paperflow_edit::supported_text(&text)
                    {
                        s.editor.cancel(false, &mut s.version.guard, &tx);
                        s.editor.enable(at.key, &tx);
                        s.context.paste = Some(Paste {
                            at,
                            text,
                            chosen: false,
                        });
                    }
                }
                2 if !s.editor.mode => {
                    let pointer = (ui.get_context_x(), ui.get_context_y());
                    select_word(s, &ui, pointer);
                }
                3 | 4 if may_write(s) || ui.get_is_djvu() => {
                    s.context.local.edit = None;
                    s.context.editing = None;
                    s.context.keep_color = false;
                    let rects = match markup(s, &at) {
                        Ok(r) => r,
                        Err(e) => {
                            s.selection.message = e.into();
                            crate::paint_selection(&ui, s);
                            return;
                        }
                    };
                    if action == 3 && rects.is_empty() {
                        return;
                    }
                    s.context.author.clone_from(&s.context.new_author);
                    s.context.recall_color();
                    s.context.keep_color = false;
                    let rgb = effective(&s.context);
                    s.context.problem.clear();
                    let mark = Mark {
                        style: Default::default(),
                        reply_to: None,
                        page: (at.page + 1) as u32,
                        rects,
                        point: at.xy,
                        author: s.context.author.clone(),
                        contents: String::new(),
                        rgb,
                    };
                    if !ui.get_is_djvu() {
                        s.editor.begin_annotation(at.key, &mut s.version.guard, &tx);
                    }
                    s.context.compose = Some((at.key, mark, at.size));
                    show(&ui, s);
                    ui.invoke_focus_note();
                }
                _ => {}
            }
            crate::edit_ui::show(&ui, s);
        });
    }
    {
        let weak = window.as_weak();
        let tabs = Rc::clone(tabs);
        window.on_place_reply(move |manual, x, y| {
            let Some(ui) = weak.upgrade() else { return };
            let mut tabs = tabs.borrow_mut();
            let Some(s) = tabs.active_mut() else { return };
            let Some(key) = s.key() else { return };
            if !s.editor.busy() && s.context.place_reply(key, manual.then_some((x, y))) {
                if s.editor.issue.is_some() {
                    s.context.problem = "Выберите свободное место и сохраните ответ.".into();
                }
                show(&ui, s);
            }
        });
    }
    {
        let weak = window.as_weak();
        let tabs = Rc::clone(tabs);
        let tx = tx.clone();
        window.on_revise_reply(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut tabs = tabs.borrow_mut();
            let Some(s) = tabs.active_mut() else { return };
            if !can_revise_reply(s) {
                return;
            }
            s.editor.cancel(false, &mut s.version.guard, &tx);
            s.editor.notice = "Проверьте и сохраните ответ.".into();
            s.context.compose = s.context.preparing.take();
            show(&ui, s);
            crate::edit_ui::show(&ui, s);
            ui.invoke_focus_note();
        });
    }
    {
        let weak = window.as_weak();
        let tabs = Rc::clone(tabs);
        window.on_note_change(move |field, value| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let mut tabs = tabs.borrow_mut();
            let Some(s) = tabs.active_mut() else {
                return;
            };
            if s.context.compose.is_none() {
                return;
            }
            s.context.problem.clear();
            match field {
                0 => {
                    s.context.author = value.to_string();
                    s.context.recall_color();
                }
                1 => {
                    if let Some((_, m, _)) = &mut s.context.compose {
                        m.contents = value.to_string();
                    }
                }
                2 if s.context.editing.is_some() => s.context.offset_x = value.to_string(),
                3 if s.context.editing.is_some() => s.context.offset_y = value.to_string(),
                _ => {}
            }
            if s.context.editing.is_some() && s.context.offset().is_none() {
                s.context.problem =
                    "Введите X/Y от −10000 до 10000 пт. Плюс X — вправо, плюс Y — вниз.".into();
            }
            if !s.context.keep_color {
                sample(&ui, &s.context);
            }
        });
    }
    {
        let weak = window.as_weak();
        let tabs = Rc::clone(tabs);
        window.on_note_palette(move |index, by_author| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let mut tabs = tabs.borrow_mut();
            let Some(s) = tabs.active_mut() else {
                return;
            };
            if s.context.editing.is_some() && index == 0 && (!by_author || s.context.by_author) {
                s.context.keep_color = true;
                s.context.by_author = false;
                show(&ui, s);
                return;
            }
            let index = if s.context.editing.is_some() {
                index - 1
            } else {
                index
            };
            if let Ok(index) = usize::try_from(index.max(0))
                && index < COLORS.len()
            {
                let just_linked = by_author && !s.context.by_author;
                s.context.color = index;
                s.context.by_author = by_author;
                if just_linked {
                    s.context.recall_color();
                }
                s.context.keep_color = false;
                sample(&ui, &s.context);
            }
        });
    }
    {
        let weak = window.as_weak();
        let tabs = Rc::clone(tabs);
        let tx = tx.clone();
        window.on_note_finish(move |prepare| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let mut tabs = tabs.borrow_mut();
            let Some(s) = tabs.active_mut() else {
                return;
            };
            if !prepare {
                s.context.compose = None;
                s.context.editing = None;
                s.context.local.edit = None;
                ui.set_note_open(false);
                ui.invoke_focus_document();
                return;
            }
            if s.editor.busy() || (!ui.get_is_djvu() && !s.editor.mode_available()) {
                return;
            }
            if s.context.by_author && s.context.author.trim().is_empty() {
                s.context.problem =
                    "Укажите имя автора или отключите связь цвета с автором.".into();
                show(&ui, s);
                return;
            }
            let offset = if s.context.editing.is_some() {
                let Some(offset) = s.context.offset() else {
                    s.context.problem = "Проверьте смещение X/Y перед сохранением.".into();
                    show(&ui, s);
                    return;
                };
                Some(offset)
            } else {
                None
            };
            let rgb = effective(&s.context);
            let author = s.context.author.clone();
            if let Some((key, mut mark, size)) = s.context.compose.take() {
                mark.rgb = rgb;
                mark.author = author;
                if s.context.editing.is_none()
                    && mark.rects.is_empty()
                    && !mark.style.kind.drawing()
                    && mark.contents.trim().is_empty()
                {
                    s.context.compose = Some((key, mark, size));
                    s.context.problem = "Введите комментарий.".into();
                    ui.set_note_notice(s.context.problem.as_str().into());
                    return;
                }
                if s.format == Some(DocumentFormat::Djvu) && s.key() == Some(key) {
                    let is_new = s.context.local.edit.is_none();
                    if let Err(e) = s.context.local.save(&s.resolved_path, s.count, &mark) {
                        s.context.compose = Some((key, mark, size));
                        s.context.problem = e.into();
                        show(&ui, s);
                        return;
                    }
                    if is_new {
                        s.context.new_author.clone_from(&mark.author);
                    }
                    if s.context.by_author {
                        crate::library::assign(&mark.author, s.context.color);
                    }
                    s.context.local.show(&ui);
                    s.selection.clear();
                    crate::paint_selection(&ui, s);
                    crate::set_inspector(&ui, s, true, true);
                    ui.set_note_open(false);
                    ui.invoke_focus_document();
                    return;
                }
                let accepted = if s.key() != Some(key) {
                    false
                } else if let Some(e) = &s.context.editing {
                    s.editor.prepare_annotation_update(
                        Change {
                            token: e.token,
                            author: mark.author.clone(),
                            contents: mark.contents.clone(),
                            rgb: (!s.context.keep_color).then_some(mark.rgb),
                            offset,
                        },
                        size,
                        &tx,
                    )
                } else {
                    s.editor.prepare_annotation(key, size, mark.clone(), &tx)
                };
                if !accepted {
                    s.context.compose = Some((key, mark, size));
                    return;
                }
                if s.context.editing.is_none() {
                    s.context.new_author.clone_from(&mark.author);
                }
                s.context.preparing = Some((key, mark, size));
                ui.set_note_open(false);
                crate::edit_ui::show(&ui, s);
                ui.invoke_focus_document();
            }
        });
    }
}
