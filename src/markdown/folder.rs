//! A connected library and a plain Markdown folder coexist. The active file
//! determines which tree to show. Links in the file stay relative to the note.
use super::*;
use crate::library;

pub(super) fn root(base: &Path) -> &Path {
    base.parent().unwrap_or(base)
}

pub(super) fn scope(base: &Path, chosen: Option<&Path>) -> PathBuf {
    let dir = root(base);
    chosen
        .filter(|folder| dir.starts_with(folder))
        .unwrap_or(dir)
        .to_owned()
}

pub(super) fn configured(base: &Path) -> Option<PathBuf> {
    library::vault_root()
        .filter(|root| base.starts_with(root))
        .or_else(|| library::markdown_root().filter(|root| base.starts_with(root)))
}

pub(super) fn note_root(base: &Path) -> PathBuf {
    scope(base, configured(base).as_deref())
}

// Match open drafts against the same boundary as walk(). In particular a
// library under Documents must not leak into a loose note in Documents.
pub(super) fn contains(root: &Path, path: &Path) -> bool {
    path.starts_with(root)
        && !library::vault_root().is_some_and(|vault| {
            vault != root && vault.starts_with(root) && path.starts_with(vault)
        })
}

fn active_root(tabs: &TabManager) -> Option<PathBuf> {
    let Some(s) = tabs.active() else {
        return library::notes_root();
    };
    match &s.markdown {
        Some(note) => note
            .file
            .path
            .as_deref()
            .map(note_root)
            .or_else(library::markdown_root),
        None => library::vault_root(),
    }
}

// An explicit request from Articles may temporarily show the library while
// the active tab is an unrelated note. Search the tree the reader can see.
pub(super) fn search_root(ui: &AppWindow, tabs: &TabManager) -> Option<PathBuf> {
    if ui.get_project_open() && !ui.get_project_root().is_empty() {
        return Some(PathBuf::from(ui.get_project_root().as_str()));
    }
    active_root(tabs)
}

fn begin_load(ui: &AppWindow, path: &Path, vault: bool) -> i32 {
    let epoch = ui.get_project_epoch().wrapping_add(1);
    ui.set_project_epoch(epoch);
    ui.set_project_root(path.to_string_lossy().as_ref().into());
    ui.set_project_vault(vault);
    ui.set_project_title(
        path.file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy()
            .as_ref()
            .into(),
    );
    ui.set_project_files(ModelRc::default());
    ui.set_project_status("Чтение папки…".into());
    epoch
}

pub(super) fn activate(ui: &AppWindow, tabs: &TabManager) {
    let active = tabs
        .active()
        .map(|s| s.resolved_path.to_string_lossy())
        .unwrap_or_default();
    if ui.get_project_active().as_str() == active.as_ref() {
        return;
    }
    ui.set_project_active(active.as_ref().into());
    if !ui.get_project_open() {
        return;
    }
    let Some(path) = active_root(tabs) else {
        ui.set_project_open(false);
        return;
    };
    let vault = library::vault_root().as_ref() == Some(&path);
    if Path::new(ui.get_project_root().as_str()) == path && ui.get_project_vault() == vault {
        return;
    }
    // Drop stale rows immediately. The callback may borrow the tab manager
    // or open a file, so defer it until the tab change has finished.
    let epoch = begin_load(ui, &path, vault);
    let weak = ui.as_weak();
    slint::Timer::single_shot(Duration::ZERO, move || {
        if let Some(ui) = weak.upgrade()
            && ui.get_project_epoch() == epoch
            && ui.get_project_open()
        {
            ui.invoke_md_project(-2);
        }
    });
}

pub(super) fn relative(base: &Path, path: &Path) -> Option<PathBuf> {
    let dir = base.parent()?;
    let common = dir
        .ancestors()
        .find(|ancestor| path.starts_with(ancestor))?;
    let mut result = PathBuf::new();
    for _ in dir.strip_prefix(common).ok()?.components() {
        result.push("..")
    }
    result.push(path.strip_prefix(common).ok()?);
    Some(result)
}

pub(super) fn display(path: &Path) -> String {
    crate::win_path::display_path(path)
}

// Both consumers skip hidden directories, generated files and directory links.
// False means the traversal was interrupted or some entries were inaccessible.
pub(super) fn visit(root: &Path, mut accept: impl FnMut(PathBuf) -> bool) -> bool {
    walk(root, false, |path, _| accept(path))
}

fn walk(root: &Path, books: bool, mut accept: impl FnMut(PathBuf, bool) -> bool) -> bool {
    let mut dirs = vec![root.to_owned()];
    let mut complete = true;
    let mut remaining = 50_000;
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = dir.read_dir() else {
            complete = false;
            continue;
        };
        for entry in entries {
            if remaining == 0 {
                return false;
            }
            remaining -= 1;
            let Ok(item) = entry else {
                complete = false;
                continue;
            };
            let name = item.file_name();
            if name.to_string_lossy().starts_with('.') {
                continue;
            }
            let Ok(kind) = item.file_type() else {
                complete = false;
                continue;
            };
            #[cfg(windows)]
            if item.metadata().map_or(true, |m| {
                std::os::windows::fs::MetadataExt::file_attributes(&m) & 0x400 != 0
            }) {
                continue;
            }
            if kind.is_symlink() {
                continue;
            }
            if kind.is_dir() {
                if !matches!(name.to_str(), Some("target" | "node_modules"))
                    && (books || !item.path().join(".digammalib").is_dir())
                {
                    if books && !accept(item.path(), true) {
                        return false;
                    }
                    dirs.push(item.path());
                }
            } else if kind.is_file()
                && (supported(&item.path()) || books && crate::is_document_path(&item.path()))
                && !accept(item.path(), false)
            {
                return false;
            }
        }
    }
    complete
}

pub(super) fn choose(ui: &AppWindow, tabs: &RefCell<TabManager>, reset: bool) {
    let token = ui.get_md_token();
    let chosen = if reset {
        None
    } else {
        let start = library::markdown_root().or_else(|| {
            let t = tabs.borrow();
            Some(
                t.active()?
                    .markdown
                    .as_ref()?
                    .file
                    .path
                    .as_ref()?
                    .parent()?
                    .to_owned(),
            )
        });
        let mut picker = rfd::FileDialog::new().set_title("Корневая папка заметок Markdown");
        if let Some(path) = start {
            picker = picker.set_directory(display(&path))
        }
        let Some(path) = picker.pick_folder() else {
            return;
        };
        let Ok(path) = path.canonicalize() else {
            error("Не удалось открыть выбранную папку");
            return;
        };
        if ui.get_md_token() != token {
            return;
        }
        Some(path)
    };
    library::set_notes_root(chosen);
    reset_project(ui, tabs);
}

pub(super) fn reset_project(ui: &AppWindow, tabs: &RefCell<TabManager>) {
    ui.set_project_open(false);
    ui.set_project_files(ModelRc::default());
    ui.set_project_root(Default::default());
    ui.set_project_epoch(ui.get_project_epoch().wrapping_add(1));
    for session in tabs.borrow_mut().sessions_mut() {
        if let Some(note) = &mut session.markdown {
            note.dismiss();
            note.completion = Default::default();
            note.reset_search();
            note.sync_tab(ui);
        }
    }
}

// Paths stay in Rust. Slint receives only expanded rows, never the complete subtree.
use std::collections::HashSet;

#[derive(Default)]
pub(super) struct Tree {
    root: PathBuf,
    entries: Vec<(PathBuf, usize, bool)>,
    folded: HashSet<PathBuf>,
    visible: Vec<usize>,
    complete: bool,
    linked: HashSet<PathBuf>,
}

pub(super) fn note_paths(root: &Path) -> (Vec<PathBuf>, bool) {
    let mut files = Vec::new();
    let complete = visit(root, |path| {
        if files.len() >= 2000 {
            return false;
        }
        files.push(path);
        true
    });
    (files, complete)
}

impl Tree {
    pub(super) fn cached_paths(&self, root: &Path) -> Option<(Vec<PathBuf>, bool)> {
        (self.root == root).then(|| {
            let files = self
                .entries
                .iter()
                .filter(|(p, _, folder)| !*folder && supported(p))
                .map(|(path, _, _)| path.clone())
                .collect();
            (files, self.complete)
        })
    }

    fn build(
        root: PathBuf,
        pairs: Option<std::collections::BTreeMap<PathBuf, PathBuf>>,
    ) -> (Self, usize, bool) {
        let mut files = vec![];
        let mut dirs = HashSet::new();
        let complete = walk(&root, pairs.is_some(), |p, dir| {
            if files.len() >= 2000 {
                return false;
            }
            if dir {
                dirs.insert(p.clone());
            }
            files.push(p);
            true
        });
        let count = files.len() - dirs.len();
        let mut pairs = pairs.unwrap_or_default();
        let linked: HashSet<_> = pairs.values().cloned().collect();
        let found: HashSet<_> = files.iter().cloned().collect();
        // Keep the real folder visible if the note is filed separately.
        pairs.retain(|p, n| p.parent() == n.parent() && found.contains(p) && found.contains(n));
        let grouped: HashSet<_> = pairs.values().cloned().collect();
        files.retain(|p| !grouped.contains(p));
        // Sort directory components ahead of files at every level.
        files.sort_by_cached_key(|path| {
            let mut keys: Vec<_> = path
                .strip_prefix(&root)
                .unwrap()
                .iter()
                .map(|name| {
                    (
                        false,
                        name.to_string_lossy().to_lowercase(),
                        name.to_owned(),
                    )
                })
                .collect();
            if let Some(last) = keys.last_mut() {
                last.0 = !dirs.contains(path);
            }
            keys
        });
        let mut entries = Vec::new();
        let mut seen = HashSet::new();
        for path in files {
            let mut dir = root.clone();
            let parts = path.strip_prefix(&root).unwrap();
            let depth = parts.components().count().saturating_sub(1);
            for (d, name) in parts.iter().take(depth).enumerate() {
                dir.push(name);
                if seen.insert(dir.clone()) {
                    entries.push((dir.clone(), d, true));
                }
            }
            if dirs.contains(&path) {
                if seen.insert(path.clone()) {
                    entries.push((path, depth, true));
                }
                continue;
            }
            let child = pairs.get(&path);
            entries.push((path, depth, false));
            if let Some(note) = child {
                entries.push((note.clone(), depth + 1, false));
            }
        }
        (
            Self {
                root,
                entries,
                complete,
                linked,
                ..Default::default()
            },
            count,
            complete,
        )
    }
    fn show(&mut self, ui: &AppWindow) {
        self.visible.clear();
        let mut skip = None;
        let mut rows = Vec::new();
        for (i, (path, depth, folder)) in self.entries.iter().enumerate() {
            if skip.is_some_and(|level| *depth > level) {
                continue;
            }
            let closed = *folder && self.folded.contains(path);
            skip = closed.then_some(*depth);
            self.visible.push(i);
            let name = if *folder || !supported(path) {
                path.file_name()
            } else {
                path.file_stem()
            }
            .unwrap_or_default();
            rows.push(crate::ProjectEntry {
                label: name.to_string_lossy().as_ref().into(),
                kind: crate::library::document_icon(path),
                linked: self.linked.contains(path),
                depth: *depth as i32,
                folder: *folder,
                folded: closed,
                path: path.to_string_lossy().as_ref().into(),
            });
        }
        ui.set_project_files(ModelRc::new(VecModel::from(rows)));
    }
}

pub(super) fn setup(
    ui: &AppWindow,
    tabs: &Rc<RefCell<TabManager>>,
    viewport: &std::sync::Arc<RenderViewport>,
    worker: &std::sync::mpsc::Sender<crate::WorkerRequest>,
) {
    let worker = worker.clone();
    let weak = ui.as_weak();
    let tabs = tabs.clone();
    let viewport = viewport.clone();
    let tree = Rc::new(RefCell::new(Tree::default()));
    super::switcher::setup(ui, &tabs, &viewport, tree.clone());
    let timer = Rc::new(slint::Timer::default());
    {
        let tree = tree.clone();
        let tabs = tabs.clone();
        let weak = weak.clone();
        ui.on_project_move(move |index, target| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let model = tree.borrow();
            if !ui.get_project_vault() || library::vault_root().as_ref() != Some(&model.root) {
                return;
            }
            let entry = |i: i32| {
                model
                    .visible
                    .get(i as usize)
                    .and_then(|i| model.entries.get(*i))
            };
            let Some((from, _, false)) = entry(index) else {
                return;
            };
            let dest = if target == -1 {
                &model.root
            } else if let Some((p, _, true)) = entry(target) {
                p
            } else {
                return;
            };
            let dest = dest.clone();
            let from = from.clone();
            drop(model);
            let result = desk::collection::move_entry(&ui, &mut tabs.borrow_mut(), &from, &dest);
            if let Err(message) = result {
                error(message);
                return;
            }
            tree.borrow_mut().folded.remove(&dest);
            ui.invoke_md_project(-3);
        });
    }
    ui.on_md_project(move |index| {
        let Some(ui) = weak.upgrade() else { return };
        if index >= 0 {
            let mut model = tree.borrow_mut();
            let Some(&(ref path, _, folder)) = model
                .visible
                .get(index as usize)
                .and_then(|i| model.entries.get(*i))
            else {
                return;
            };
            let path = path.clone();
            if folder {
                if !model.folded.remove(&path) {
                    model.folded.insert(path);
                }
                model.show(&ui);
            } else {
                drop(model);
                if !supported(&path) {
                    crate::open_path(&ui, &tabs, &worker, &viewport, path);
                } else if let Err(e) = super::open(&ui, &tabs, &viewport, Some(path)) {
                    error(e);
                }
            }
            return;
        }
        // -1 is always the plain folder picker, even with a library connected.
        // -2 follows the current tab, -3 refreshes this tree, -4 opens Articles.
        let context = match index {
            -3 => search_root(&ui, &tabs.borrow()),
            -4 => library::vault_root(),
            _ => active_root(&tabs.borrow()),
        };
        let pick = index == -1 || context.is_none();
        let root = if pick {
            let before = ui.get_project_epoch();
            choose(&ui, &tabs, false);
            if before == ui.get_project_epoch() {
                return;
            }
            library::markdown_root()
        } else {
            context
        };
        let Some(root) = root else { return };
        ui.set_project_open(true);
        let vault = !pick && library::vault_root().as_ref() == Some(&root);
        if index == -2
            && tree.borrow().root == root
            && !tree.borrow().entries.is_empty()
            && ui.get_project_files().row_count() > 0
        {
            tree.borrow_mut().show(&ui);
            return;
        }
        let epoch = begin_load(&ui, &root, vault);
        let (send, recv) = std::sync::mpsc::channel();
        let pairs = vault.then(|| {
            crate::library::desk(|d| {
                d.papers
                    .iter()
                    .filter_map(|(k, p)| Some((PathBuf::from(k), p.note.clone()?)))
                    .collect()
            })
        });
        std::thread::spawn(move || {
            let _ = send.send(Tree::build(root, pairs));
        });
        let (tabs, weak, viewport, tree) =
            (tabs.clone(), weak.clone(), viewport.clone(), tree.clone());
        let tick = Rc::downgrade(&timer);
        let initial = ui.get_md_token();
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(32),
            move || {
                let result = recv.try_recv();
                if matches!(result, Err(std::sync::mpsc::TryRecvError::Empty)) {
                    return;
                }
                if let Some(t) = tick.upgrade() {
                    t.stop();
                }
                let Some(ui) = weak.upgrade() else { return };
                if epoch != ui.get_project_epoch() {
                    return;
                }
                let Ok((mut next, count, complete)) = result else {
                    ui.set_project_status("Ошибка чтения".into());
                    return;
                };
                let first = next.entries.iter().find(|e| !e.2).map(|e| e.0.clone());
                if !pick && tree.borrow().root == next.root {
                    next.folded = tree.borrow().folded.clone();
                }
                next.show(&ui);
                *tree.borrow_mut() = next;
                ui.set_project_status(
                    format!(
                        "{} · {count}{}",
                        if vault {
                            "Файлы"
                        } else {
                            "Заметки"
                        },
                        if complete {
                            ""
                        } else {
                            " · часть списка"
                        }
                    )
                    .into(),
                );
                if !pick
                    || ui.get_md_token() != initial
                    || !ui.get_project_open()
                    || ui.get_md_switcher_open()
                    || ui.get_md_diff_open()
                {
                    return;
                }
                if let Some(path) = first {
                    if let Err(e) = super::open(&ui, &tabs, &viewport, Some(path)) {
                        error(e);
                    }
                } else {
                    error(if complete {
                        "В выбранной папке нет заметок Markdown."
                    } else {
                        "Заметки не найдены. Проверьте доступ к папке."
                    });
                }
            },
        );
    });
}
