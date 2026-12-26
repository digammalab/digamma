//! Local UTF-8 notes. No external content or embedded HTML is executed.
use crate::{AppWindow, MarkdownTab, NoteBlock, NoteCell, RenderViewport, TabManager};
mod backlinks;
mod callout;
mod completion;
pub(crate) use completion::close_popup;
pub(crate) mod desk;
mod folder;
mod inline;
pub(crate) use backlinks::refresh_links;
mod links;
mod live;
mod math;
mod media;
mod reading;
mod render;
mod science;
use render::blocks;
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::time::{Duration, Instant};
use std::{
    cell::RefCell,
    io::{self, Write},
    path::{Path, PathBuf},
    rc::Rc,
};

pub fn supported(path: &Path) -> bool {
    path.extension()
        .and_then(|v| v.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("md") || s.eq_ignore_ascii_case("markdown"))
}

#[derive(Default)]
struct Note {
    path: Option<PathBuf>,
    original: Vec<u8>,
    bom: bool,
    crlf: bool,
}
impl Note {
    fn read(path: PathBuf) -> io::Result<(Self, String)> {
        let path = path.canonicalize()?;
        if std::fs::metadata(&path)?.len() > 4 * 1024 * 1024 {
            return Err(io::Error::other("Заметка больше 4 МиБ"));
        }
        let original = std::fs::read(&path)?;
        let text = std::str::from_utf8(&original)
            .map_err(|_| io::Error::other("Нужна кодировка UTF-8"))?;
        let bom = text.starts_with('\u{feff}');
        let crlf = text.contains("\r\n");
        let text = text.trim_start_matches('\u{feff}').replace("\r\n", "\n");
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
        let mut bytes = if self.bom {
            vec![239, 187, 191]
        } else {
            Vec::new()
        };
        if self.crlf {
            bytes.extend_from_slice(text.replace("\r\n", "\n").replace('\n', "\r\n").as_bytes());
        } else {
            bytes.extend_from_slice(text.as_bytes());
        }
        if bytes.len() > 4 * 1024 * 1024 {
            return Err(io::Error::other("Заметка больше 4 МиБ"));
        }
        let mut temp = tempfile::NamedTempFile::new_in(
            path.parent().ok_or_else(|| io::Error::other("Нет папки"))?,
        )?;
        temp.write_all(&bytes)?;
        temp.as_file().sync_all()?;
        if self.path.as_deref() == Some(path) {
            if std::fs::read(path)? != self.original {
                return Err(io::Error::other(
                    "Файл изменён другой программой. Сохраните под новым именем.",
                ));
            }
            temp.persist(path)?;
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
pub(crate) struct State {
    project: bool,
    paper: Option<String>,
    search: backlinks::Search,
    completion: completion::Completion,
    file: Note,
    view: MarkdownTab,
    clean: slint::SharedString,
    text: slint::SharedString,
    render_at: Option<Instant>,
    starts: Vec<usize>,
    undo: Vec<live::Snapshot>,
    redo: Vec<live::Snapshot>,
    folds: callout::Folds,
}

fn line_starts(text: &str) -> Vec<usize> {
    std::iter::once(0)
        .chain(text.match_indices('\n').map(|(i, _)| i + 1))
        .collect()
}

impl State {
    fn new(generation: u64, file: Note, text: String) -> Self {
        let text: slint::SharedString = text.into();
        let view = MarkdownTab {
            token: generation.to_string().into(),
            file_path: file
                .path
                .as_ref()
                .map(|p| p.to_string_lossy().as_ref().into())
                .unwrap_or_default(),
            initial: text.clone(),
            editing: file.path.is_none(),
            dirty: false,
            status: "Markdown · UTF-8".into(),
            blocks: ModelRc::new(VecModel::from(blocks(&text))),
            ..Default::default()
        };
        Self {
            project: false,
            paper: None,
            search: Default::default(),
            completion: Default::default(),
            file,
            view,
            clean: text.clone(),
            starts: line_starts(&text),
            undo: vec![],
            redo: vec![],
            folds: Default::default(),
            text,
            render_at: None,
        }
    }
    pub fn dirty(&self) -> bool {
        self.view.dirty
    }
    pub fn untitled(&self) -> bool {
        self.file.path.is_none()
    }
    fn change(&mut self, text: slint::SharedString) {
        self.view.initial = text.clone();
        self.view.select_all = false;
        self.text = text;
        self.view.dirty = self.text != self.clean;
        self.view.status = if self.view.dirty {
            "Черновик · UTF-8".into()
        } else {
            "Markdown · UTF-8".into()
        };
        self.render_at = Some(Instant::now() + Duration::from_millis(120));
    }
    fn render(&mut self) {
        self.render_at = None;
        let (starts, mut fresh) = render::structure(&self.text);
        callout::apply(&mut fresh, &self.folds);
        self.starts = starts;
        let rows = self
            .view
            .blocks
            .as_any()
            .downcast_ref::<VecModel<NoteBlock>>()
            .unwrap();
        while rows.row_count() > fresh.len() {
            rows.remove(rows.row_count() - 1);
        }
        for (i, mut b) in fresh.into_iter().enumerate() {
            if let Some(old) = rows.row_data(i) {
                if old.raw != b.raw
                    || old.meta != b.meta
                    || old.meta_key != b.meta_key
                    || old.code != b.code
                    || old.level != b.level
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
                {
                    if !b.table {
                        render::refresh(&mut b);
                    }
                    // Keep the focused TextInput alive while its contents change.
                    if old.cells.row_count() == b.cells.row_count() {
                        for (j, cell) in b.cells.iter().enumerate() {
                            if old.cells.row_data(j).as_ref() != Some(&cell) {
                                old.cells.set_row_data(j, cell);
                            }
                        }
                        b.cells = old.cells;
                    }
                    rows.set_row_data(i, b);
                }
            } else {
                if !b.table {
                    render::refresh(&mut b);
                }
                rows.push(b)
            }
        }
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
        ui.set_md_editing(self.view.editing);
    }
    pub fn tick(&mut self, ui: &AppWindow) {
        self.poll_names(ui);
        if self.render_at.is_some_and(|time| time <= Instant::now()) {
            self.render();
            self.sync(ui);
        }
    }
    pub fn activate(&self, ui: &AppWindow) {
        self.search.refresh.set(true);
        ui.set_active_tool(0);
        ui.set_palette_open(false);
        ui.set_context_open(false);
        ui.set_project_member(self.project);
        ui.set_project_active(self.view.file_path.clone());
        ui.set_md_token(self.view.token.clone());
        ui.set_md_editing(self.view.editing);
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
            if let Some(note) = st
                .borrow_mut()
                .active_mut()
                .and_then(|s| s.markdown.as_mut())
            {
                note.project = false;
                ui.set_project_member(false);
            }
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
    let note = State::new(id, file, text);
    if note.untitled() {
        s.resolved_path.clear();
    }
    model(&ui.get_md_tabs()).push(note.view.clone());
    s.markdown = Some(note);
    crate::show_active_tab(ui, &tabs, visible);
    Ok(())
}

fn save(ui: &AppWindow, st: &RefCell<TabManager>, as_new: bool) -> io::Result<()> {
    let (id, existing, name) = {
        let tabs = st.borrow();
        let Some(s) = tabs.active() else {
            return Ok(());
        };
        let Some(note) = &s.markdown else {
            return Ok(());
        };
        (
            s.generation,
            note.file.path.clone(),
            s.path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
        )
    };
    let path = match existing {
        Some(p) if !as_new => p,
        _ => {
            let Some(mut p) = rfd::FileDialog::new()
                .add_filter("Markdown", &["md", "markdown"])
                .set_file_name(name)
                .save_file()
            else {
                return Ok(());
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
    let Some(s) = tabs.active_mut().filter(|s| s.generation == id) else {
        return Ok(());
    };
    let Some(note) = &mut s.markdown else {
        return Ok(());
    };
    let new_location = note.file.path.as_deref() != Some(&path);
    note.file.save(&path, &note.text)?;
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
    ui.set_project_active(note.view.file_path.clone());
    if !crate::library::notes_root().is_some_and(|root| path.starts_with(root)) {
        note.project = false;
        ui.set_project_member(false);
    }
    if let Some(key) = note.paper.take() {
        let _ = crate::library::edit_desk(|d| {
            if let Some(p) = d.papers.get_mut(&key) {
                p.note = note.file.path.clone();
            }
        });
    }
    note.clean = note.text.clone();
    note.view.dirty = false;
    note.view.status = "Сохранено · UTF-8".into();
    if note.render_at.is_some() {
        note.render();
    }
    note.sync(ui);
    crate::library::remember(&path);
    crate::show_tab_strip(ui, &tabs);
    Ok(())
}

pub fn setup(
    ui: &AppWindow,
    tabs: &Rc<RefCell<TabManager>>,
    visible: &std::sync::Arc<RenderViewport>,
    worker: &std::sync::mpsc::Sender<crate::WorkerRequest>,
) {
    desk::setup(ui, tabs, visible, worker);
    folder::setup(ui, tabs, visible);
    backlinks::setup(ui, tabs, visible);
    media::setup(ui, tabs);
    ui.on_md_science(|kind, body, width, align, size, family, caret, dpi| {
        science::arrange((&kind, &body), width, align, size, &family, caret, dpi)
    });
    ui.on_md_math_hit(|part, size, family, x| science::hit(&part, size, &family, x));
    ui.on_md_styles(|text| ModelRc::new(VecModel::from(inline::runs(&text))));
    ui.set_md_tabs(ModelRc::new(VecModel::<MarkdownTab>::default()));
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
                    .active_mut()
                    .and_then(|s| s.markdown.as_mut())
            {
                n.view.status = e.to_string().into();
                n.sync(&ui);
            }
        });
    });
    let action_ui = ui.as_weak();
    let action_tabs = tabs.clone();
    ui.on_md_action(move |token, cmd, r, c, value, a, p| {
        let Some(ui) = action_ui.upgrade() else {
            return;
        };
        let mut tabs = action_tabs.borrow_mut();
        if let Some(session) = tabs.active_mut()
            && let Some(n) = &mut session.markdown
            && n.view.token == token
        {
            // View state only: neither the text nor the dirty flag changes.
            if cmd == "callout-toggle" {
                n.toggle_callout(r.max(0) as usize);
                n.sync(&ui);
                return;
            }
            if !n.view.editing {
                if cmd == "read-cell"
                    && a == p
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
            match cmd.as_str() {
                "hint-up" | "hint-down" | "accept-link" | "pick" => n.choose(&cmd, r),
                "dismiss" => n.dismiss(),
                _ => {
                    n.dismiss();
                    n.action(&cmd, r, c, &value, a, p);
                    if cmd == "edit" || cmd == "link" {
                        n.suggest(cmd == "link");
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
            error(e);
        }
    });
    let weak = ui.as_weak();
    let st = tabs.clone();
    ui.on_md_toggle(move || {
        let Some(ui) = weak.upgrade() else { return };
        if ui.get_search_open() {
            ui.invoke_close_search();
        }
        if let Some(n) = st
            .borrow_mut()
            .active_mut()
            .and_then(|s| s.markdown.as_mut())
        {
            if n.render_at.is_some() {
                n.render();
            }
            n.view.editing = !n.view.editing;
            n.view.source = false;
            n.focus(n.view.row, n.view.col, n.view.caret);
            n.sync(&ui);
        }
    });
    let weak = ui.as_weak();
    let st = tabs.clone();
    ui.on_md_input(move |token, text| {
        let Some(ui) = weak.upgrade() else { return };
        let mut tabs = st.borrow_mut();
        if let Some(n) = tabs.active_mut().and_then(|s| s.markdown.as_mut())
            && n.view.token == token
            && n.view.editing
        {
            let dirty = n.dirty();
            n.undo.clear();
            n.redo.clear();
            n.change(text);
            n.sync(&ui);
            if n.dirty() != dirty {
                crate::show_tab_strip(&ui, &tabs);
            }
        }
    });
}
