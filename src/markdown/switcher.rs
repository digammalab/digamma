//! Quick filename lookup and cancellable full-text search across Markdown notes.
mod content;
use super::*;
use crate::NoteMatch;
use std::{
    collections::HashSet,
    sync::{Arc, mpsc},
};

#[derive(Clone)]
enum Target {
    Tab(u64),
    File(PathBuf),
}

struct Entry {
    target: Target,
    row: NoteMatch,
    name: String,
    path: String,
}

fn normalized(value: &str) -> String {
    value.to_lowercase().replace('ё', "е").replace('\\', "/")
}

// Count skipped characters in an ordered subsequence. Work on characters so
// that Russian names rank exactly like Latin names of the same length.
fn gaps(value: &str, query: &str) -> Option<usize> {
    let mut chars = value.chars();
    let mut gaps = 0;
    for wanted in query.chars() {
        gaps += chars.position(|c| c == wanted)?;
    }
    Some(gaps)
}

impl Entry {
    fn new(
        path: &Path,
        root: Option<&Path>,
        target: Target,
        current: bool,
        dirty: bool,
        draft: bool,
    ) -> Self {
        let label = path.file_name().unwrap_or_default().to_string_lossy();
        let name = normalized(&path.file_stem().unwrap_or_default().to_string_lossy());
        let relative = root
            .and_then(|root| path.strip_prefix(root).ok())
            .unwrap_or(path);
        let parent = relative.parent().unwrap_or(Path::new(""));
        let location = if draft {
            "Без файла".to_owned()
        } else if parent.as_os_str().is_empty() {
            root.and_then(Path::file_name)
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        } else {
            folder::display(parent)
        };
        let row = NoteMatch {
            name: label.as_ref().into(),
            location: location.into(),
            opened: matches!(target, Target::Tab(_)),
            current,
            dirty,
            ..Default::default()
        };
        Self {
            target,
            row,
            name,
            path: normalized(&folder::display(relative)),
        }
    }

    fn score(&self, query: &str) -> Option<usize> {
        if query == self.name {
            return Some(0);
        }
        query.split_whitespace().try_fold(0, |sum, term| {
            let cost = if self.name.starts_with(term) {
                1
            } else if self.name.contains(term) {
                2
            } else if self.path.contains(term) {
                3
            } else if let Some(n) = gaps(&self.name, term) {
                5 + n.min(50)
            } else {
                60 + gaps(&self.path, term)?
            };
            Some(sum + cost)
        })
    }
}

#[derive(Default)]
struct Picker {
    entries: Vec<Entry>,
    order: Vec<usize>,
    status: &'static str,
    restore_search: bool,
    text_mode: bool,
    search: Option<content::Search>,
    hits: Vec<content::Hit>,
    rows: Rc<VecModel<NoteMatch>>,
}

impl Picker {
    fn load(&mut self, tabs: &TabManager, root: Option<&Path>, files: Vec<PathBuf>) {
        self.entries.clear();
        let mut sources = Vec::new();
        let mut seen = HashSet::new();
        let current = tabs.shown_note_index();
        for i in 0..tabs.len() {
            let Some(s) = tabs.session_at(i) else {
                continue;
            };
            let Some(note) = &s.markdown else { continue };
            if let Some(path) = &note.file.path {
                if root.is_some_and(|root| !folder::contains(root, path)) {
                    continue;
                }
                seen.insert(path.clone());
            }
            if self.text_mode {
                sources.push(content::Source::Open(note.text.clone()));
            }
            self.entries.push(Entry::new(
                &s.path,
                root,
                Target::Tab(s.generation),
                Some(i) == current,
                note.dirty(),
                note.untitled(),
            ));
        }
        for path in files {
            if !seen.contains(&path) {
                if self.text_mode {
                    sources.push(content::Source::File(path.clone()));
                }
                self.entries.push(Entry::new(
                    &path,
                    root,
                    Target::File(path.clone()),
                    false,
                    false,
                    false,
                ));
            }
        }
        self.search = self.text_mode.then(|| content::Search::new(sources));
    }

    fn filter(&mut self, query: &str) {
        let query = normalized(query.trim());
        let mut ranks: Vec<_> = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(i, entry)| {
                Some((
                    entry.score(&query)?,
                    !entry.row.opened,
                    entry.row.current,
                    &entry.path,
                    i,
                ))
            })
            .collect();
        ranks.sort_unstable();
        self.order = ranks.into_iter().map(|rank| rank.4).collect();
    }

    fn show(&mut self, ui: &AppWindow, query: &str) {
        if let Some(search) = &mut self.search {
            self.order.clear();
            self.hits.clear();
            self.rows = Rc::new(VecModel::default());
            ui.set_md_switcher_rows(self.rows.clone().into());
            let started = search.start(query);
            ui.set_md_switcher_busy(started == Ok(true) || self.status == "Чтение папки…");
            let message = match started {
                Ok(true) => "Идёт поиск…".into(),
                Ok(false) => format!("{} · {}", self.status, self.entries.len()),
                Err(reason) => reason.into(),
            };
            ui.set_md_switcher_status(message.into());
            return;
        }
        self.filter(query);
        let matches = self
            .order
            .iter()
            .map(|&i| self.entries[i].row.clone())
            .collect::<Vec<_>>();
        ui.set_md_switcher_status(format!("{} · {}", self.status, matches.len()).into());
        ui.set_md_switcher_rows(ModelRc::new(VecModel::from(matches)));
    }

    fn poll(&mut self, ui: &AppWindow) {
        let Some(search) = &mut self.search else {
            return;
        };
        let batch = match search.poll() {
            Ok(Some(batch)) => batch,
            Ok(None) => return,
            Err(reason) => {
                ui.set_md_switcher_busy(false);
                ui.set_md_switcher_status(reason.into());
                return;
            }
        };
        for hit in batch.hits {
            let mut row = self.entries[hit.source].row.clone();
            row.line = hit.line as i32;
            row.before = hit.before.as_str().into();
            row.matched = hit.matched.as_str().into();
            row.after = hit.after.as_str().into();
            self.order.push(hit.source);
            self.hits.push(hit);
            self.rows.push(row);
        }
        let busy = !batch.done || self.status == "Чтение папки…";
        ui.set_md_switcher_busy(busy);
        let mut status = format!("Найдено · {}", self.hits.len());
        if busy {
            status.push_str(" · Поиск…");
        } else if batch.limited || self.status == "Часть списка" {
            status.push_str(" · Часть результатов");
        }
        if batch.skipped != 0 {
            status.push_str(&format!(" · Пропущено файлов · {}", batch.skipped));
        }
        ui.set_md_switcher_status(status.into());
    }
}

pub(super) fn setup(
    ui: &AppWindow,
    tabs: &Rc<RefCell<TabManager>>,
    viewport: &Arc<RenderViewport>,
    tree: Rc<RefCell<folder::Tree>>,
) {
    let picker = Rc::new(RefCell::new(Picker::default()));
    let timer = Rc::new(slint::Timer::default());
    let watch = Rc::new(slint::Timer::default());
    let weak = ui.as_weak();
    let state = picker.clone();
    ui.on_md_switcher_filter(move |query| {
        if let Some(ui) = weak.upgrade() {
            state.borrow_mut().show(&ui, &query);
        }
    });

    let weak = ui.as_weak();
    let state = picker.clone();
    let sessions = tabs.clone();
    let pending = timer.clone();
    let progress = watch.clone();
    let start = Rc::new(move |text_mode: bool| {
        let Some(ui) = weak.upgrade() else { return };
        let from_book = ui.get_has_document() && ui.get_project_open();
        if (ui.get_md_token().is_empty() && !from_book)
            || ui.get_md_switcher_open()
            || ui.get_md_nav_open()
        {
            return;
        }
        pending.stop();
        progress.stop();
        ui.set_md_switcher_content(text_mode);
        ui.set_md_switcher_busy(false);
        completion::close_popup(&ui);
        ui.set_md_menu_dismiss(ui.get_md_menu_dismiss().wrapping_add(1));
        ui.set_md_menu_open(false);
        ui.set_md_pressed(false);
        ui.set_md_switcher_query(Default::default());
        let root = folder::search_root(&ui, &sessions.borrow());
        let cached = root
            .as_deref()
            .and_then(|path| tree.borrow().cached_paths(path));
        let loading = root.is_some() && cached.is_none();
        let (files, complete) = cached.unwrap_or_default();
        let mut picker = state.borrow_mut();
        picker.text_mode = text_mode;
        picker.restore_search = ui.get_search_input_focused();
        picker.status = if loading {
            "Чтение папки…"
        } else if root.is_none() {
            "Открытые заметки"
        } else if complete {
            "Заметки"
        } else {
            "Часть списка"
        };
        picker.load(&sessions.borrow(), root.as_deref(), files);
        picker.show(&ui, "");
        ui.set_md_switcher_open(true);
        if text_mode {
            let tick = Rc::downgrade(&progress);
            let (state, weak) = (state.clone(), weak.clone());
            progress.start(
                slint::TimerMode::Repeated,
                Duration::from_millis(32),
                move || {
                    let Some(ui) = weak.upgrade() else { return };
                    if ui.get_md_switcher_open() {
                        state.borrow_mut().poll(&ui);
                    } else {
                        *state.borrow_mut() = Picker::default();
                        if let Some(timer) = tick.upgrade() {
                            timer.stop();
                        }
                    }
                },
            );
        }
        // A saved root can be available before the tree is opened this session.
        // Keep open drafts usable immediately while disk traversal runs.
        let Some(root) = root.filter(|_| loading) else {
            return;
        };
        let (send, recv) = mpsc::channel();
        let _ = std::thread::Builder::new()
            .name("md-paths".into())
            .spawn(move || {
                let files = folder::note_paths(&root);
                let _ = send.send((root, files));
            });
        let tick = Rc::downgrade(&pending);
        let (state, weak, sessions) = (state.clone(), weak.clone(), sessions.clone());
        pending.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(32),
            move || {
                let Some(ui) = weak.upgrade() else { return };
                let result = recv.try_recv();
                if ui.get_md_switcher_open() && matches!(result, Err(mpsc::TryRecvError::Empty)) {
                    return;
                }
                if let Some(timer) = tick.upgrade() {
                    timer.stop();
                }
                if !ui.get_md_switcher_open() {
                    return;
                }
                if let Ok((root, (files, complete))) = result
                    && folder::search_root(&ui, &sessions.borrow()).as_ref() == Some(&root)
                {
                    let mut picker = state.borrow_mut();
                    picker.status = if complete {
                        "Заметки"
                    } else {
                        "Часть списка"
                    };
                    picker.load(&sessions.borrow(), Some(&root), files);
                    picker.show(&ui, &ui.get_md_switcher_query());
                } else {
                    ui.set_md_switcher_busy(false);
                    state.borrow_mut().status = "Открытые заметки";
                    ui.set_md_switcher_status("Папка недоступна".into());
                }
            },
        );
    });
    let names = start.clone();
    ui.on_md_quick_open(move || names(false));
    ui.on_md_text_search(move || start(true));

    let weak = ui.as_weak();
    let tabs = tabs.clone();
    let viewport = viewport.clone();
    ui.on_md_switcher_pick(move |index| {
        let Some(ui) = weak.upgrade() else { return };
        if !ui.get_md_switcher_open() {
            return;
        }
        let mut state = picker.borrow_mut();
        let target = state
            .order
            .get(index as usize)
            .map(|&i| state.entries[i].target.clone());
        if index >= 0 && target.is_none() {
            return;
        }
        let previous = ui.get_md_token();
        match target {
            Some(Target::Tab(id)) => {
                let mut sessions = tabs.borrow_mut();
                if let Some(i) = sessions.index_for_generation(id) {
                    crate::select_tab(&ui, &mut sessions, &viewport, i);
                } else {
                    ui.set_md_switcher_status("Вкладка уже закрыта".into());
                    return;
                }
            }
            Some(Target::File(path)) => {
                if super::open(&ui, &tabs, &viewport, Some(path)).is_err() {
                    ui.set_md_switcher_status("Не удалось открыть заметку. Обновите папку.".into());
                    return;
                }
            }
            None => {}
        }
        timer.stop();
        watch.stop();
        ui.set_md_switcher_busy(false);
        ui.set_md_switcher_open(false);
        ui.set_md_switcher_rows(ModelRc::default());
        if let Some(hit) = state.hits.get(index as usize) {
            if ui.get_search_open() && !ui.get_split() {
                ui.invoke_close_search();
            }
            if let Some(note) = tabs
                .borrow_mut()
                .shown_note_mut()
                .and_then(|s| s.markdown.as_mut())
            {
                if note.render_at.is_some() {
                    note.render();
                }
                let start = note.starts.get(hit.line - 1).map(|p| p + hit.offset);
                if let Some(start) = start
                    && note.text.get(start..start + hit.matched.len()) == Some(hit.matched.as_str())
                {
                    note.close_finder();
                    note.close_navigation();
                    note.leave_planner();
                    note.reading_rows = None;
                    note.reveal_match(start..start + hit.matched.len());
                    note.sync(&ui);
                } else {
                    ui.set_status_text("Заметка изменилась. Повторите поиск.".into());
                }
            }
        } else if previous == ui.get_md_token() {
            if state.restore_search {
                ui.invoke_focus_search_input();
            } else if previous.is_empty() && ui.get_has_document() {
                ui.invoke_focus_document();
            } else if let Some(note) = tabs
                .borrow_mut()
                .shown_note_mut()
                .and_then(|s| s.markdown.as_mut())
                && note.view.editing
                && !note.view.source
            {
                note.view.serial = note.view.serial.wrapping_add(1);
                note.sync_tab(&ui);
            }
        }
        if previous != ui.get_md_token() && ui.get_layout_width() < 970. {
            ui.set_project_open(false);
        }
        *state = Picker::default();
    });
}
