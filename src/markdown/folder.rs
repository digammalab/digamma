//! Root selection is shared by all tabs, but links in the file stay relative
//! to the note. Moving a whole collection does not require rewriting links.
use super::*;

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
            if kind.is_symlink() {
                continue;
            }
            if kind.is_dir() {
                if !matches!(name.to_str(), Some("target" | "node_modules")) {
                    dirs.push(item.path());
                }
            } else if kind.is_file() && supported(&item.path()) && !accept(item.path()) {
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
        let start = crate::library::notes_root().or_else(|| {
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
    ui.set_project_open(false);
    ui.set_project_member(false);
    ui.set_project_epoch(ui.get_project_epoch().wrapping_add(1));
    crate::library::set_notes_root(chosen);
    for session in tabs.borrow_mut().sessions_mut() {
        if let Some(note) = &mut session.markdown {
            note.project = false;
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
struct Tree {
    root: PathBuf,
    entries: Vec<(PathBuf, usize, bool)>,
    folded: HashSet<PathBuf>,
    visible: Vec<usize>,
}
impl Tree {
    fn build(root: PathBuf) -> (Self, usize, bool) {
        let mut files = Vec::new();
        let complete = visit(&root, |path| {
            if files.len() >= 2000 {
                return false;
            }
            files.push(path);
            true
        });
        let count = files.len();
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
                last.0 = true;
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
            entries.push((path, depth, false));
        }
        (
            Self {
                root,
                entries,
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
            let name = if *folder {
                path.file_name()
            } else {
                path.file_stem()
            }
            .unwrap_or_default();
            rows.push(crate::ProjectEntry {
                label: name.to_string_lossy().as_ref().into(),
                depth: *depth as i32,
                folder: *folder,
                folded: closed,
                path: path.to_string_lossy().as_ref().into(),
            });
        }
        ui.set_project_files(ModelRc::new(VecModel::from(rows)));
    }
}

fn member(ui: &AppWindow, tabs: &RefCell<TabManager>, enabled: bool) {
    if let Some(note) = tabs
        .borrow_mut()
        .active_mut()
        .and_then(|s| s.markdown.as_mut())
    {
        note.project = enabled;
        ui.set_project_member(enabled);
        ui.set_project_active(note.view.file_path.clone());
    }
}

fn open_note(
    ui: &AppWindow,
    tabs: &RefCell<TabManager>,
    viewport: &RenderViewport,
    path: PathBuf,
) -> io::Result<()> {
    super::open(ui, tabs, viewport, Some(path))?;
    member(ui, tabs, true);
    Ok(())
}
pub(super) fn linked(
    ui: &AppWindow,
    tabs: &RefCell<TabManager>,
    viewport: &RenderViewport,
    path: PathBuf,
) -> io::Result<()> {
    let inside = ui.get_project_member()
        && crate::library::notes_root().is_some_and(|root| path.starts_with(root));
    if inside {
        open_note(ui, tabs, viewport, path)
    } else {
        super::open(ui, tabs, viewport, Some(path))
    }
}

pub(super) fn setup(
    ui: &AppWindow,
    tabs: &Rc<RefCell<TabManager>>,
    viewport: &std::sync::Arc<RenderViewport>,
) {
    let weak = ui.as_weak();
    let tabs = tabs.clone();
    let viewport = viewport.clone();
    let tree = Rc::new(RefCell::new(Tree::default()));
    let timer = Rc::new(slint::Timer::default());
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
                if let Err(e) = open_note(&ui, &tabs, &viewport, path) {
                    error(e);
                }
            }
            return;
        }
        let pick = index == -1 || crate::library::notes_root().is_none();
        if pick {
            let before = ui.get_project_epoch();
            choose(&ui, &tabs, false);
            if before == ui.get_project_epoch() {
                return;
            }
        }
        let Some(root) = crate::library::notes_root() else {
            return;
        };
        if !pick {
            member(&ui, &tabs, true);
        }
        ui.set_project_open(true);
        if index == -2 && tree.borrow().root == root && !tree.borrow().entries.is_empty() {
            tree.borrow_mut().show(&ui);
            return;
        }
        let epoch = ui.get_project_epoch().wrapping_add(1);
        ui.set_project_epoch(epoch);
        ui.set_project_files(ModelRc::default());
        ui.set_project_status("Чтение папки…".into());
        let (send, recv) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = send.send(Tree::build(root));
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
                ui.set_project_title(
                    next.root
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .as_ref()
                        .into(),
                );
                next.show(&ui);
                *tree.borrow_mut() = next;
                ui.set_project_status(
                    format!(
                        "Заметки · {count}{}",
                        if complete {
                            ""
                        } else {
                            " · часть списка"
                        }
                    )
                    .into(),
                );
                if !pick || ui.get_md_token() != initial || !ui.get_project_open() {
                    return;
                }
                if let Some(path) = first {
                    if let Err(e) = open_note(&ui, &tabs, &viewport, path) {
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
