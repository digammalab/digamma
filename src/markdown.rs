//! Local UTF-8 notes. No external content or embedded HTML is executed.
use crate::{AppWindow, MarkdownTab, NoteBlock, NoteCell, RenderViewport, TabManager};
mod backlinks;
mod callout;
mod completion;
mod export;
pub(crate) use completion::close_popup;
pub(crate) mod desk;
mod disk;
pub(crate) use disk::review::poll as poll_diff;
pub(crate) mod drafts;
mod folder;
mod inline;
pub(crate) use backlinks::refresh_links;
mod code;
mod find;
mod links;
mod lists;
mod live;
mod math;
mod media;
mod outline;
mod pairs;
mod parse;
mod planner;
mod reading;
mod render;
mod science;
mod sections;
mod switcher;
mod syntax;
use render::blocks;
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::time::{Duration, Instant};
use std::{
    cell::RefCell,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    rc::Rc,
};

pub fn supported(path: &Path) -> bool {
    path.extension()
        .and_then(|v| v.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("md") || s.eq_ignore_ascii_case("markdown"))
}

const NOTE_LIMIT: usize = 4 * 1024 * 1024;

#[derive(Default)]
struct Note {
    path: Option<PathBuf>,
    original: Vec<u8>,
    bom: bool,
    crlf: bool,
}
impl Note {
    fn read_bytes(path: &Path) -> io::Result<Vec<u8>> {
        let file = std::fs::File::open(path)?;
        let size = file.metadata()?.len();
        Self::read_limited(file, size)
    }

    fn read_limited(reader: impl Read, size: u64) -> io::Result<Vec<u8>> {
        if size > NOTE_LIMIT as u64 {
            return Err(io::Error::other("Заметка больше 4 МиБ"));
        }
        // The file may grow after metadata(). One extra byte distinguishes
        // an exact fit from a truncated read, including on the save guard.
        let mut bytes = Vec::with_capacity(size as usize + 1);
        reader.take(NOTE_LIMIT as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > NOTE_LIMIT {
            return Err(io::Error::other("Заметка больше 4 МиБ"));
        }
        Ok(bytes)
    }

    fn read(path: PathBuf) -> io::Result<(Self, String)> {
        let path = path.canonicalize()?;
        let original = Self::read_bytes(&path)?;
        let text = std::str::from_utf8(&original)
            .map_err(|_| io::Error::other("Нужна кодировка UTF-8"))?;
        let bom = text.starts_with('\u{feff}');
        let crlf = disk::prefer_crlf(text);
        let text = text
            .strip_prefix('\u{feff}')
            .unwrap_or(text)
            .replace("\r\n", "\n");
        Ok((
            Self {
                path: Some(path),
                original,
                bom,
                crlf,
            },
            text,
        ))
    }
    fn save(&mut self, path: &Path, text: &str) -> io::Result<()> {
        if !supported(path) {
            return Err(io::Error::other("Укажите расширение .md или .markdown"));
        }
        if text.len() > NOTE_LIMIT {
            return Err(io::Error::other("Заметка больше 4 МиБ"));
        }
        let mut bytes = if self.bom {
            vec![239, 187, 191]
        } else {
            Vec::new()
        };
        disk::encode_lines(&mut bytes, &self.original, text, self.crlf);
        if self.path.as_deref() == Some(path) && !path.try_exists()? {
            return Err(disk::missing());
        }
        if bytes.len() > NOTE_LIMIT {
            return Err(io::Error::other("Заметка больше 4 МиБ"));
        }
        let mut temp = tempfile::NamedTempFile::new_in(
            path.parent().ok_or_else(|| io::Error::other("Нет папки"))?,
        )?;
        temp.write_all(&bytes)?;
        temp.as_file().sync_all()?;
        if self.path.as_deref() == Some(path) {
            disk::replace(temp, path, &self.original)?;
        } else {
            temp.persist_noclobber(path).map_err(|e| {
                if e.error.kind() == io::ErrorKind::AlreadyExists {
                    io::Error::other("Файл уже существует. Выберите новое имя.")
                } else {
                    e.error
                }
            })?;
        }
        self.original = bytes;
        self.path = Some(path.canonicalize().unwrap_or_else(|_| path.to_owned()));
        Ok(())
    }
}
pub fn error(e: impl std::fmt::Display) {
    rfd::MessageDialog::new()
        .set_title("Digamma · Markdown")
        .set_description(e.to_string())
        .set_level(rfd::MessageLevel::Error)
        .show();
}
fn save_warning(e: &io::Error) -> Option<&'static str> {
    if cfg!(windows) && matches!(e.raw_os_error(), Some(32 | 33 | 1224)) {
        Some(
            "Файл занят другой программой. Закройте его в ней и повторите сохранение или выберите «Сохранить как…». Изменения остались в редакторе.",
        )
    } else if e.kind() == io::ErrorKind::PermissionDenied {
        Some(
            "Нет доступа к записи. Проверьте права на папку и не открыт ли файл в другой программе. Можно выбрать «Сохранить как…».",
        )
    } else {
        None
    }
}
pub(crate) struct State {
    paper: Option<String>,
    search: backlinks::Search,
    finder: find::Finder,
    completion: completion::Completion,
    file: Note,
    watch: disk::Watch,
    source_run: Option<(Instant, usize)>,
    draft: drafts::Tracker,
    view: MarkdownTab,
    clean: slint::SharedString,
    text: slint::SharedString,
    render_at: Option<Instant>,
    parse: parse::Pipeline,
    reading_rows: Option<std::ops::RangeInclusive<i32>>,
    outline: outline::Index,
    starts: Vec<usize>,
    undo: Vec<live::Snapshot>,
    redo: Vec<live::Snapshot>,
    pairs: pairs::Tracker,
    folds: callout::Folds,
    sections: sections::Sections,
}

fn line_starts(text: &str) -> Vec<usize> {
    std::iter::once(0)
        .chain(text.match_indices('\n').map(|(i, _)| i + 1))
        .collect()
}

// Count displayed words in the whole note, including folded prose. Update
// just the affected rows when typing instead of scanning the draft on each key.
fn word_count(row: &NoteBlock) -> i32 {
    use unicode_segmentation::UnicodeSegmentation;
    if row.code
        || row.meta != 0
        || row.rule
        || row.divider
        || row.covered
        || (!row.science.is_empty() && row.science != "inline")
    {
        return 0;
    }
    if row.table {
        return row
            .cells
            .iter()
            .map(|c| c.value.unicode_words().count() as i32)
            .sum();
    }
    row.value.unicode_words().count() as i32
}

impl State {
    fn new(generation: u64, file: Note, text: String) -> Self {
        let text: slint::SharedString = text.into();
        let rows = blocks(&text);
        let view = MarkdownTab {
            words: rows.iter().map(word_count).sum(),
            token: generation.to_string().into(),
            file_path: file
                .path
                .as_ref()
                .map(|p| p.to_string_lossy().as_ref().into())
                .unwrap_or_default(),
            initial: text.clone(),
            editing: file.path.is_none(),
            dirty: false,
            has_sections: rows.iter().any(|b| b.section_end > 0),
            blocks: ModelRc::new(VecModel::from(rows)),
            ..Default::default()
        };
        Self {
            paper: None,
            search: Default::default(),
            finder: Default::default(),
            completion: Default::default(),
            file,
            watch: Default::default(),
            source_run: None,
            draft: Default::default(),
            view,
            clean: text.clone(),
            starts: line_starts(&text),
            undo: vec![],
            redo: vec![],
            pairs: Default::default(),
            folds: Default::default(),
            sections: Default::default(),
            text,
            render_at: None,
            parse: Default::default(),
            reading_rows: None,
            outline: Default::default(),
        }
    }
    pub fn dirty(&self) -> bool {
        self.view.dirty
    }
    pub fn untitled(&self) -> bool {
        self.file.path.is_none()
    }

    fn paper_key(&self) -> Option<String> {
        self.paper.clone().or_else(|| {
            let path = self.file.path.as_ref()?;
            crate::library::desk(|d| {
                d.papers
                    .iter()
                    .find(|(_, p)| p.note.as_ref() == Some(path))
                    .map(|(k, _)| k.clone())
            })
        })
    }

    fn suggested_card(&self) -> Option<PathBuf> {
        let source = Path::new(self.paper.as_ref()?);
        if self.untitled()
            && crate::library::vault_root().is_some_and(|root| source.starts_with(root))
        {
            return Some(source.with_extension("md"));
        }
        (self.untitled() && desk::mdtt::is_pdf(source) && self.text.starts_with("---\ncitekey:"))
            .then(|| desk::mdtt::suggested_note(source))
    }

    fn save_to(&mut self, path: &Path) -> io::Result<()> {
        let key = self.paper_key();
        let moved = self.file.path.as_deref() != Some(path);
        let updated = key.as_deref().filter(|_| moved).and_then(|k| {
            desk::mdtt::relocate(&self.text, Path::new(k), self.file.path.as_deref(), path)
        });
        let body = updated.as_deref().unwrap_or(&self.text);
        // A linked note may have no YAML, and a new card may still be a draft.
        // Validate the new binding before the guarded write in either case.
        let publish = key
            .clone()
            .map(|k| desk::mdtt::prepare_save(k, path, &self.clean, body))
            .transpose()?;
        // Do not change the draft or its binding if the guarded file write fails.
        self.file.save(path, body)?;
        // The note is already on disk even if the index cannot be replaced.
        // Keep the new text and retry its association on the next save.
        if let Some(publish) = publish {
            if let Err(e) = publish() {
                self.paper = key;
                crate::library::binding_warning(&format!(
                    "Файл сохранён. Не удалось обновить связь с книгой. {e}"
                ));
            } else {
                self.paper = None;
            }
        }
        if let Some(text) = &updated
            && text != self.text.as_str()
        {
            self.change(text.as_str().into());
            self.render();
            self.focus(self.view.row, self.view.col, self.view.caret);
        } else if moved {
            self.refresh_plan();
        }
        if self.view.plan.mode != 0 {
            self.view.plan.error = false;
            self.view.plan.notice = "Доска сохранена в Markdown".into();
        }
        self.mark_clean();
        self.view.status = Default::default();
        Ok(())
    }
    fn mark_clean(&mut self) {
        self.clear_watch();
        self.source_run = None;
        self.clean = self.text.clone();
        self.view.dirty = false;
        self.discard_draft();
    }
    pub(crate) fn discard_draft(&mut self) {
        self.draft.discard();
    }
    fn change(&mut self, text: slint::SharedString) {
        self.parse.cancel();
        self.source_run = None;
        // Full source replacements cannot carry over generated delimiters.
        self.pairs = Default::default();
        self.close_navigation();
        self.close_finder();
        self.view.initial = text.clone();
        self.view.select_all = false;
        self.text = text;
        self.view.dirty = self.text != self.clean;
        if self.view.dirty {
            self.draft.changed(Instant::now());
        } else {
            self.discard_draft();
        }
        self.view.status = Default::default();
        self.render_at = Some(Instant::now() + Duration::from_millis(120));
    }
    fn render(&mut self) {
        self.parse.cancel();
        self.clear_loading();
        self.render_at = None;
        let (starts, mut fresh) = render::structure(&self.text);
        self.sections.rebase(&self.view, &fresh);
        callout::apply(&mut fresh, &self.folds);
        self.sections.apply(&mut fresh, &mut self.view);
        self.starts = starts;
        self.publish_rows(fresh.len(), fresh.into_iter().enumerate(), false);
    }

    fn row_changed(old: &NoteBlock, b: &NoteBlock) -> bool {
        old.raw != b.raw
            || old.list_item != b.list_item
            || old.meta != b.meta
            || old.meta_key != b.meta_key
            || old.code != b.code
            || old.language != b.language
            || old.lex_state != b.lex_state
            || old.code_head != b.code_head
            || old.code_tail != b.code_tail
            || old.level != b.level
            || old.section_end != b.section_end
            || old.section_folded != b.section_folded
            || old.muted != b.muted
            || old.science != b.science
            || old.body != b.body
            || old.covered != b.covered
            || old.math_first != b.math_first
            || old.math_last != b.math_last
            || old.divider != b.divider
            || old.fence != b.fence
            || old.rule != b.rule
            || old.table != b.table
            || old.header != b.header
            || old.quotes != b.quotes
            || old.callout != b.callout
            || old.tone != b.tone
            || old.outer != b.outer
            || old.head != b.head
            || old.fold != b.fold
            || old.hidden != b.hidden
            || (b.table && old.cells.iter().ne(b.cells.iter()))
    }

    // The synchronous path receives all rows. The worker path has already
    // removed unchanged ones during the time-sliced comparison.
    fn publish_rows(
        &mut self,
        len: usize,
        changes: impl Iterator<Item = (usize, NoteBlock)>,
        styled: bool,
    ) {
        let rows = self
            .view
            .blocks
            .as_any()
            .downcast_ref::<VecModel<NoteBlock>>()
            .unwrap();
        while rows.row_count() > len {
            self.view.words -= word_count(&rows.row_data(rows.row_count() - 1).unwrap());
            rows.remove(rows.row_count() - 1);
        }
        for (i, mut b) in changes {
            if let Some(old) = rows.row_data(i) {
                if styled || Self::row_changed(&old, &b) {
                    if !styled && !b.table {
                        render::refresh(&mut b);
                    }
                    self.view.words += word_count(&b) - word_count(&old);
                    // Keep the focused TextInput alive while its contents change.
                    if old.cells.row_count() == b.cells.row_count() {
                        for (j, mut cell) in b.cells.iter().enumerate() {
                            let previous = old.cells.row_data(j);
                            // A task toggle does not change the rendered body,
                            // so its search offsets remain valid in reading mode.
                            if !self.view.editing
                                && b.task_state != 0
                                && old.task_state != 0
                                && let Some(prior) =
                                    previous.as_ref().filter(|v| v.value == cell.value)
                            {
                                cell.marks = prior.marks.clone();
                            }
                            if previous.as_ref() != Some(&cell) {
                                old.cells.set_row_data(j, cell);
                            }
                        }
                        b.cells = old.cells;
                    }
                    rows.set_row_data(i, b);
                }
            } else {
                if !styled && !b.table {
                    render::refresh(&mut b);
                }
                self.view.words += word_count(&b);
                rows.push(b)
            }
        }
        self.refresh_plan();
    }
    fn sync_tab(&self, ui: &AppWindow) {
        let rows = ui.get_md_tabs();
        let index = rows.iter().position(|row| row.token == self.view.token);
        if let Some(i) = index {
            rows.set_row_data(i, self.view.clone());
        }
    }
    fn sync(&self, ui: &AppWindow) {
        self.sync_tab(ui);
        self.sync_planner(ui);
        ui.set_md_editing(self.view.editing);
        ui.set_md_finder_open(self.view.finder.open);
    }
    pub fn tick(&mut self, ui: &AppWindow) {
        self.check_disk(ui);
        self.poll_names(ui);
        if self.advance_preview() {
            self.sync(ui);
        }
    }
    // Passive panes share the same debounce and generation as the editor.
    pub(crate) fn flush_preview(&mut self, ui: &AppWindow) {
        if self.advance_preview() {
            self.sync_tab(ui);
        }
    }
    pub fn activate(&self, ui: &AppWindow) {
        self.search.refresh.set(true);
        ui.set_active_tool(0);
        ui.set_palette_open(false);
        ui.set_context_open(false);
        ui.set_md_token(self.view.token.clone());
        self.sync_planner(ui);
        ui.set_md_editing(self.view.editing);
        ui.set_md_finder_open(self.view.finder.open);
    }
    pub fn detach(&self, ui: &AppWindow) {
        let rows = ui.get_md_tabs();
        let index = rows.iter().position(|row| row.token == self.view.token);
        if let Some(i) = index {
            model(&rows).remove(i);
        }
    }
}

fn model(rows: &ModelRc<MarkdownTab>) -> &VecModel<MarkdownTab> {
    rows.as_any().downcast_ref().expect("Markdown tab model")
}

pub fn open(
    ui: &AppWindow,
    st: &RefCell<TabManager>,
    visible: &RenderViewport,
    path: Option<PathBuf>,
) -> io::Result<()> {
    ui.set_recent_open(false);
    if let Some(path) = &path {
        let index = st.borrow().index_for_path(path);
        if let Some(i) = index {
            crate::select_tab(ui, &mut st.borrow_mut(), visible, i);
            crate::library::remember(path);
            return Ok(());
        }
    }
    let (file, text) = match path {
        Some(p) => Note::read(p)?,
        None => (Note::default(), String::new()),
    };
    let mut tabs = st.borrow_mut();
    let name = if let Some(path) = &file.path {
        crate::library::remember(path);
        path.clone()
    } else {
        (1..)
            .map(|i| {
                PathBuf::from(if i == 1 {
                    "Новая заметка.md".into()
                } else {
                    format!("Новая заметка {i}.md")
                })
            })
            .find(|p| {
                !(0..tabs.len()).any(|i| {
                    tabs.session_at(i)
                        .is_some_and(|s| s.path.file_name() == p.file_name())
                })
            })
            .unwrap()
    };
    if let Some(prev) = tabs.active_mut() {
        crate::suspend_session(ui, prev);
    }
    let id = tabs.open(name);
    let s = tabs.active_mut().unwrap();
    let note = State::open_note(id, file, text);
    if note.untitled() {
        s.resolved_path.clear();
    }
    model(&ui.get_md_tabs()).push(note.view.clone());
    s.markdown = Some(note);
    crate::show_active_tab(ui, &tabs, visible);
    Ok(())
}

fn save(ui: &AppWindow, st: &RefCell<TabManager>, as_new: bool) -> io::Result<()> {
    let id = st.borrow().shown_note().map(|s| s.generation);
    if let Some(id) = id {
        save_note(ui, st, id, as_new)?;
    }
    Ok(())
}

// Closing an inactive tab must never save the visible editor in its place.
pub(crate) fn save_note(
    ui: &AppWindow,
    st: &RefCell<TabManager>,
    id: u64,
    as_new: bool,
) -> io::Result<bool> {
    let (existing, suggestion) = {
        let tabs = st.borrow();
        let Some(s) = tabs
            .index_for_generation(id)
            .and_then(|i| tabs.session_at(i))
        else {
            return Ok(false);
        };
        let Some(note) = &s.markdown else {
            return Ok(false);
        };
        (
            note.file.path.clone(),
            note.suggested_card()
                .unwrap_or_else(|| PathBuf::from(s.path.file_name().unwrap_or_default())),
        )
    };
    let path = match existing {
        Some(p) if !as_new => p,
        _ => {
            let Some(mut p) = disk::pick_new_path(&suggestion)? else {
                return Ok(false);
            };
            if p.extension().is_none() {
                p.set_extension("md");
            }
            if p.exists() {
                return Err(io::Error::other("Файл уже существует. Выберите новое имя."));
            }
            p
        }
    };
    let mut tabs = st.borrow_mut();
    if tabs
        .index_for_path(&path)
        .is_some_and(|i| tabs.session_at(i).is_some_and(|s| s.generation != id))
    {
        return Err(io::Error::other("Файл открыт в другой вкладке."));
    }
    let shown = tabs.shown_note().is_some_and(|s| s.generation == id);
    let Some(s) = tabs.session_mut(id) else {
        return Ok(false);
    };
    let Some(note) = &mut s.markdown else {
        return Ok(false);
    };
    let new_location = note.file.path.as_deref() != Some(&path);
    if let Err(e) = note.save_to(&path) {
        // A writer can preserve mtime and length. Force a full probe after
        // a rejected in-place save so a comparison remains reachable.
        if !new_location {
            note.watch = disk::Watch::default();
        }
        return Err(e);
    }
    let binding_pending = note.paper.is_some();
    if binding_pending {
        desk::sync_vault(ui);
        ui.global::<crate::Desk>().set_vault_notice(true);
    }
    note.view.file_path = note
        .file
        .path
        .as_ref()
        .unwrap()
        .to_string_lossy()
        .as_ref()
        .into();
    if new_location {
        note.reset_search();
        note.completion = Default::default();
    }
    s.path = path.clone();
    s.resolved_path = crate::DocumentSession::resolve_path(&path);
    note.dismiss();
    if note.render_at.is_some() {
        note.render();
    }
    if shown {
        note.sync(ui);
    } else {
        note.sync_tab(ui);
    }
    crate::library::remember(&path);
    crate::show_tab_strip(ui, &tabs);
    // The file may be saved while its library binding still needs attention.
    // Keep the tab open so the warning is visible and the binding can be retried.
    Ok(!binding_pending)
}

pub fn setup(
    ui: &AppWindow,
    tabs: &Rc<RefCell<TabManager>>,
    visible: &std::sync::Arc<RenderViewport>,
    worker: &std::sync::mpsc::Sender<crate::WorkerRequest>,
) {
    #[cfg(not(test))]
    science::enable_background();
    disk::review::setup(ui, tabs);
    desk::setup(ui, tabs, visible, worker);
    folder::setup(ui, tabs, visible, worker);
    backlinks::setup(ui, tabs, visible);
    media::setup(ui, tabs);
    export::setup(ui, tabs);
    pairs::setup(ui, tabs);
    planner::setup(ui, tabs);
    ui.on_md_science(|kind, body, width, align, size, family, caret, dpi| {
        science::arrange((&kind, &body), width, align, size, &family, caret, dpi)
    });
    ui.on_md_math_hit(|part, size, family, x| science::hit(&part, size, &family, x));
    ui.on_md_styles(|text| ModelRc::new(VecModel::from(inline::runs(&text))));
    ui.on_md_syntax(|text, tag, state| {
        ModelRc::new(VecModel::from(syntax::runs(&text, &tag, state)))
    });
    ui.set_md_tabs(ModelRc::new(VecModel::<MarkdownTab>::default()));
    let weak = ui.as_weak();
    let side_tabs = tabs.clone();
    let side_view = visible.clone();
    ui.on_side_action(move |expand| {
        let Some(ui) = weak.upgrade() else { return };
        let mut tabs = side_tabs.borrow_mut();
        if !ui.get_split() {
            return;
        }
        if expand {
            if let Some(i) = tabs.shown_note_index() {
                crate::select_tab(&ui, &mut tabs, &side_view, i);
            }
        } else if let Some(s) = tabs.active_mut() {
            s.side_note = None;
            crate::show_tab_strip(&ui, &tabs);
            ui.invoke_focus_document();
        }
    });
    let weak = ui.as_weak();
    let side_tabs = tabs.clone();
    ui.on_zoom_note(move |steps| {
        if let Some(ui) = weak.upgrade()
            && let Some(s) = side_tabs.borrow_mut().shown_note_mut()
        {
            s.zoom_percent = if steps == 0 {
                100
            } else {
                (s.zoom_percent + 25 * steps).clamp(50, 200)
            };
            ui.set_side_zoom(s.zoom_percent);
        }
    });
    let weak = ui.as_weak();
    let st = tabs.clone();
    let viewport = visible.clone();
    let link_tabs = tabs.clone();
    let link_ui = ui.as_weak();
    let worker = worker.clone();
    ui.on_md_link(move |token, url| {
        let worker = worker.clone();
        let (weak, st, viewport) = (link_ui.clone(), link_tabs.clone(), viewport.clone());
        slint::Timer::single_shot(Duration::ZERO, move || {
            if let Some(ui) = weak.upgrade()
                && ui.get_md_token() == token
                && let Err(e) = links::follow(&ui, &st, &viewport, &worker, &url)
                && let Some(n) = st
                    .borrow_mut()
                    .shown_note_mut()
                    .and_then(|s| s.markdown.as_mut())
            {
                n.view.status = e.to_string().into();
                if n.view.plan.mode != 0 {
                    n.view.plan.notice = n.view.status.clone();
                    n.view.plan.error = true;
                }
                n.sync(&ui);
            }
        });
    });
    // Position changes include native mouse and keyboard movement without edits.
    // They never trigger a model refresh, which would disturb the insertion point.
    let position_tabs = tabs.clone();
    ui.on_md_position(move |token, mode, row, col, caret| {
        if let Ok(mut tabs) = position_tabs.try_borrow_mut()
            && let Some(n) = tabs.shown_note_mut().and_then(|s| s.markdown.as_mut())
            && n.view.token == token
        {
            n.remember_position(&mode, row, col, caret);
        }
    });
    let action_ui = ui.as_weak();
    let action_tabs = tabs.clone();
    ui.on_md_action(move |token, cmd, r, c, value, a, p| {
        let Some(ui) = action_ui.upgrade() else {
            return;
        };
        if cmd == "compare-disk" {
            disk::review::open(&ui, &action_tabs, &token);
            return;
        }
        if matches!(
            cmd.as_str(),
            "nav-outline" | "nav-line" | "nav-tasks" | "find-open" | "find-replace"
        ) && ui.get_search_open()
            && !ui.get_split()
            && ui.get_md_token() == token
        {
            ui.invoke_close_search();
        }
        let mut tabs = action_tabs.borrow_mut();
        if let Some(session) = tabs.shown_note_mut()
            && let Some(n) = &mut session.markdown
            && n.view.token == token
        {
            if cmd.starts_with("find-") {
                n.leave_planner();
                let dirty = n.dirty();
                n.do_find(&cmd, &value);
                n.sync(&ui);
                if dirty != n.dirty() {
                    crate::show_tab_strip(&ui, &tabs);
                }
                return;
            }
            // View state only: neither the text nor the dirty flag changes.
            if cmd.starts_with("nav-") {
                n.leave_planner();
                n.close_finder();
                n.navigate(&cmd, r, &value);
                n.sync(&ui);
                return;
            }
            if cmd == "copy-code" {
                n.copy_code(r);
                n.sync(&ui);
                return;
            }
            if cmd == "section-toggle" && r >= 0 {
                n.toggle_section(r as usize);
                n.sync(&ui);
                return;
            }
            if cmd == "callout-toggle" {
                n.toggle_callout(r.max(0) as usize);
                n.sync(&ui);
                return;
            }
            if !n.view.editing && !matches!(cmd.as_str(), "task-toggle" | "task-undo" | "task-redo")
            {
                if cmd == "read-cell"
                    && a == p
                    && !ui.get_split()
                    && session.search.visible
                    && let Some(index) = n.find_at(r, c, p)
                    && index < session.search.hits.len()
                {
                    session.search.selected = Some(index);
                    n.reveal_find(&ui, &session.search);
                    crate::show_search(&ui, &session.search);
                    ui.invoke_focus_search_input();
                    return;
                }
                n.read_action(&cmd, r, c, a, p);
                n.sync(&ui);
                return;
            }
            let dirty = n.dirty();
            if cmd == "task-toggle"
                && !n.view.editing
                && ui.get_search_input_focused()
                && !ui.get_split()
            {
                ui.invoke_focus_document();
            }
            match cmd.as_str() {
                "hint-up" | "hint-down" | "accept-link" | "pick" => n.choose(&cmd, r),
                "dismiss" => n.dismiss(),
                _ => {
                    n.dismiss();
                    n.action(&cmd, r, c, &value, a, p);
                    if cmd == "edit" || cmd == "link" {
                        n.suggest(cmd == "link");
                    } else if cmd == "fenced-code" || cmd == "code-language" {
                        n.suggest_language(true);
                    }
                }
            }
            n.sync(&ui);
            if dirty != n.dirty() {
                crate::show_tab_strip(&ui, &tabs)
            }
        }
    });
    let visible = visible.clone();
    ui.on_new_markdown(move || {
        if let Some(ui) = weak.upgrade()
            && let Err(e) = open(&ui, &st, &visible, None)
        {
            error(e);
        }
    });
    let weak = ui.as_weak();
    let st = tabs.clone();
    ui.on_md_save(move |as_new| {
        if let Some(ui) = weak.upgrade()
            && let Err(e) = save(&ui, &st, as_new)
        {
            if let Some(message) = save_warning(&e) {
                rfd::MessageDialog::new()
                    .set_title("Digamma · Заметка не сохранена")
                    .set_description(message)
                    .set_level(rfd::MessageLevel::Warning)
                    .show();
            } else {
                error(e);
            }
        }
    });
    let weak = ui.as_weak();
    let st = tabs.clone();
    ui.on_md_toggle(move || {
        let Some(ui) = weak.upgrade() else { return };
        if ui.get_search_open() && !ui.get_split() {
            ui.invoke_close_search();
        }
        if let Some(n) = st
            .borrow_mut()
            .shown_note_mut()
            .and_then(|s| s.markdown.as_mut())
        {
            n.leave_planner();
            n.toggle_edit();
            n.sync(&ui);
        }
    });
    let weak = ui.as_weak();
    let st = tabs.clone();
    ui.on_md_input(move |token, text| {
        let Some(ui) = weak.upgrade() else { return };
        let mut tabs = st.borrow_mut();
        if let Some(n) = tabs.shown_note_mut().and_then(|s| s.markdown.as_mut())
            && n.view.token == token
            && n.view.editing
        {
            let dirty = n.dirty();
            n.source_input(text, Instant::now());
            n.sync(&ui);
            if n.dirty() != dirty {
                crate::show_tab_strip(&ui, &tabs);
            }
        }
    });
}
