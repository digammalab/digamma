use super::*;
use crate::{Desk, DeskRow, library};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::Sender,
};
mod adoption;
pub(crate) mod citation;
pub(super) mod collection;
mod formula;
pub(super) mod index;
pub(super) mod mdtt;
mod split;
mod templates;
fn file_name(p: &Path) -> String {
    p.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

mod bars;
pub(crate) use bars::sync_tools;
use library::Paper;
use std::collections::{BTreeMap, BTreeSet};

fn row(key: &str, label: &str, detail: String, mark: &str, actions: [&str; 3]) -> DeskRow {
    DeskRow {
        key: key.into(),
        label: label.into(),
        detail: detail.into(),
        path: Default::default(),
        symbol: mark.into(),
        shade: -1,
        primary: actions[0].into(),
        secondary: actions[1].into(),
        extra: actions[2].into(),
        enabled: false,
    }
}
fn default_paper(key: &str) -> Paper {
    Paper {
        title: Path::new(key)
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        ..Default::default()
    }
}
fn sessions(t: &TabManager) -> impl Iterator<Item = &crate::DocumentSession> {
    (0..t.len()).filter_map(|i| t.session_at(i))
}
fn note_key(s: &crate::DocumentSession) -> &Path {
    s.markdown
        .as_ref()
        .and_then(|n| n.file.path.as_deref())
        .unwrap_or(&s.path)
}

fn draft_for(t: &TabManager, key: &str) -> Option<PathBuf> {
    sessions(t)
        .find(|s| s.markdown.as_ref().and_then(|v| v.paper.as_deref()) == Some(key))
        .map(|s| s.path.clone())
}

#[derive(Clone)]
struct Controller {
    tabs: Rc<RefCell<TabManager>>,
    visible: Arc<RenderViewport>,
    tx: Sender<crate::WorkerRequest>,
    cache: Rc<RefCell<index::Index>>,
    cancel: Rc<RefCell<Arc<AtomicBool>>>,
}
impl Controller {
    fn list(&self, ui: &AppWindow) {
        let d = ui.global::<Desk>();
        let t = self.tabs.borrow();
        sync_vault(ui);
        let mut rows = vec![];
        let cache = self.cache.borrow();
        let mut status = match d.get_section() {
            0 => {
                let mut papers = library::desk(|data| data.papers.clone());
                for s in sessions(&t).filter(|s| s.markdown.is_none()) {
                    let k = collection::managed(&s.resolved_path)
                        .to_string_lossy()
                        .into_owned();
                    papers.entry(k.clone()).or_insert_with(|| default_paper(&k));
                }
                for (k, p) in papers {
                    let path = Path::new(&k);
                    let pdf = mdtt::is_pdf(path);
                    let kind = mdtt::book_type(path);
                    let has_note = p.note.is_some() || draft_for(&t, &k).is_some();
                    let m = p.mechanics;
                    let detail = [
                        kind.into(),
                        p.author,
                        p.year,
                        p.doi,
                        m.journal,
                        m.materials,
                        m.models,
                        m.methods,
                        m.regime,
                        m.citekey,
                        file_name(path),
                    ]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" · ");
                    let mut article = row(
                        &k,
                        &p.title,
                        detail,
                        "§",
                        [
                            "Открыть",
                            if has_note {
                                "Открыть конспект"
                            } else {
                                "Создать конспект"
                            },
                            if pdf {
                                "Карточка МДТТ"
                            } else {
                                "Карточка"
                            },
                        ],
                    );
                    article.path = folder::display(path).into();
                    rows.push(article);
                }
                rows.sort_by_key(|r| r.label.to_lowercase());
                if library::vault_root().is_some() {
                    "Добавление и цитирование сохраняют копию книги в библиотеке. Оригинал остаётся на месте.".to_owned()
                } else {
                    "Выберите папку библиотеки для хранения книг и конспектов вместе.".to_owned()
                }
            }
            1 => {
                if d.get_has_book() {
                    if let Some(book) = t.active().filter(|s| split::readable(s)) {
                        let source = collection::managed(&book.resolved_path);
                        let linked = library::desk(|data| {
                            data.papers
                                .get(source.to_string_lossy().as_ref())?
                                .note
                                .clone()
                        });
                        let selected = book.selection.selected.is_some();
                        if selected || linked.is_some() {
                            let title = if selected {
                                "Цитировать в библиотеку".to_owned()
                            } else {
                                format!("Открыть рядом с {}", mdtt::book_type(&book.resolved_path))
                            };
                            rows.push(row(
                                "side",
                                &title,
                                split::description(&source, linked.as_deref()),
                                "§",
                                [
                                    if selected {
                                        "Цитировать"
                                    } else {
                                        "Открыть"
                                    },
                                    "",
                                    "",
                                ],
                            ));
                        }
                    }
                    rows.push(row(
                        "new",
                        "Новая заметка",
                        "Выделенный фрагмент или ссылка на текущую страницу".into(),
                        "+",
                        ["Цитировать", "", ""],
                    ));
                    for s in sessions(&t).filter(|s| s.markdown.is_some()) {
                        let path = note_key(s);
                        rows.push(row(
                            &s.generation.to_string(),
                            &file_name(path),
                            format!("Добавить в конец · {}", folder::display(path)),
                            "Т",
                            ["Цитировать", "", ""],
                        ));
                    }
                    for (i, (path, line, label)) in cache.sources.iter().enumerate() {
                        rows.push(row(
                            &format!("back{i}"),
                            &file_name(path),
                            format!("Строка {} · {label}", line + 1),
                            "↩",
                            ["К ссылке", "", ""],
                        ));
                    }
                }
                format!(
                    "Обратные ссылки на книгу · {}. Проверено заметок · {}",
                    cache.sources.len(),
                    cache.scanned
                )
            }
            2 => {
                let filter = d.get_filter();
                let mut files = BTreeSet::<&PathBuf>::new();
                for (tag, paths) in &cache.tags {
                    if filter.is_empty() {
                        let mut item = row(
                            tag,
                            tag,
                            format!("Заметок · {}", paths.len()),
                            "#",
                            [
                                "Заметки",
                                "Цвет",
                                if d.get_has_note() {
                                    "Вставить"
                                } else {
                                    ""
                                },
                            ],
                        );
                        item.shade = index::tint(tag) as i32;
                        rows.push(item);
                    } else if tag == filter.as_str() || tag.starts_with(&format!("{filter}/")) {
                        files.extend(paths);
                    }
                }
                for path in files {
                    let mut item = row(
                        &path.to_string_lossy(),
                        &file_name(path),
                        folder::display(path),
                        "#",
                        ["Открыть", "", ""],
                    );
                    item.shade = index::tint(&filter) as i32;
                    rows.push(item);
                }
                format!(
                    "{} · Проверено заметок · {}",
                    if filter.is_empty() {
                        "Теги папки и открытых заметок"
                    } else {
                        filter.as_str()
                    },
                    cache.scanned
                )
            }
            3 => {
                let mut paths = BTreeSet::new();
                for s in sessions(&t).filter(|s| !s.resolved_path.as_os_str().is_empty()) {
                    paths.insert(s.resolved_path.clone());
                    if s.markdown.is_some()
                        && let Some(parent) = s.resolved_path.parent()
                    {
                        paths.insert(parent.to_owned());
                    }
                }
                paths.extend(folder::search_root(ui, &t));
                paths.extend(
                    ui.get_project_files()
                        .iter()
                        .map(|r| PathBuf::from(r.path.as_str())),
                );
                library::desk(|data| {
                    paths.extend(data.icons.keys().map(PathBuf::from));
                    for p in paths {
                        let k = p.to_string_lossy();
                        let mark = data.icons.get(k.as_ref()).map_or("◇", String::as_str);
                        rows.push(row(
                            &k,
                            &file_name(&p),
                            folder::display(&p),
                            mark,
                            ["Значок", "", ""],
                        ));
                    }
                });
                "Значки вкладок и дерева папки. Сначала сохраните новую заметку.".into()
            }
            4 => {
                let pdf = t
                    .active()
                    .is_some_and(|s| s.format == Some(crate::DocumentFormat::Pdf));
                let add = if d.get_has_note() {
                    "Вставить"
                } else {
                    "Новая заметка"
                };
                for &(name, body) in templates::BUILTINS {
                    rows.push(row(
                        name,
                        name,
                        if body.starts_with("{{mdtt}}") {
                            "Метаданные, свойства материалов, уравнения, методика и результаты"
                                .into()
                        } else {
                            body.replace('\n', " ").chars().take(100).collect()
                        },
                        "Т",
                        [
                            if pdf && body.starts_with("{{mdtt}}") {
                                "К статье"
                            } else {
                                add
                            },
                            "Копия",
                            "",
                        ],
                    ));
                }
                library::desk(|data| {
                    for (name, body) in &data.templates {
                        rows.push(row(
                            name,
                            name,
                            body.replace('\n', " ").chars().take(100).collect(),
                            "Т",
                            [add, "Изменить", ""],
                        ));
                    }
                });
                "Для вставки в текущую заметку включите Live Preview. Переменные подставляются один раз.".into()
            }
            _ => match bars::rows(&t, d.get_bar(), true) {
                Ok(v) => {
                    rows = v;
                    "Стрелки меняют порядок команд. Сброс действует только на выбранную панель."
                        .into()
                }
                Err(e) => e,
            },
        };
        if d.get_scanning() {
            status = "Читаю заметки на компьютере…".into();
        } else if matches!(d.get_section(), 1 | 2) && cache.incomplete {
            status.push_str(" · Часть файлов пропущена");
        }
        let q = d.get_query().to_lowercase();
        if !q.trim().is_empty() {
            rows.retain(|r| {
                let hay = format!("{} {} {}", r.label, r.detail, r.path).to_lowercase();
                q.split_whitespace().all(|word| hay.contains(word))
            });
        }
        d.set_rows(ModelRc::new(VecModel::from(rows)));
        d.set_status(status.into());
    }

    fn stop(&self, ui: &AppWindow) {
        self.cancel.borrow().store(true, Ordering::Relaxed);
        ui.global::<Desk>().set_scanning(false);
    }
    fn close(&self, ui: &AppWindow) {
        self.stop(ui);
        ui.global::<Desk>().set_opened(false);
    }
    fn scan(&self, ui: &AppWindow, book: bool) {
        let t = self.tabs.borrow();
        let path = t
            .active()
            .filter(|s| book && s.markdown.is_none())
            .map(|s| collection::managed(&s.resolved_path));
        if book && path.is_none() {
            return;
        }
        let registered = path
            .as_ref()
            .map(|p| citation::url(p, None))
            .unwrap_or_default();
        let root = if book {
            library::notes_root()
        } else {
            folder::search_root(ui, &t)
        };
        let drafts = sessions(&t)
            .filter(|s| {
                s.resolved_path.as_os_str().is_empty()
                    || root
                        .as_ref()
                        .is_none_or(|r| folder::contains(r, &s.resolved_path))
            })
            .filter_map(|s| {
                Some((
                    note_key(s).to_owned(),
                    s.markdown.as_ref()?.text.to_string(),
                ))
            })
            .collect::<BTreeMap<_, _>>();
        let linked = path.as_ref().and_then(|p| {
            library::desk(|d| d.papers.get(p.to_string_lossy().as_ref())?.note.clone())
        });
        let flag = Arc::new(AtomicBool::new(false));
        self.cancel.replace(flag.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        ui.global::<Desk>().set_scanning(true);
        std::thread::spawn(move || {
            let mut drafts = drafts;
            if let Some(p) = linked
                && !drafts.contains_key(&p)
                && let Ok((_, s)) = Note::read(p.clone())
            {
                drafts.insert(p, s);
            }
            let _ = tx.send(index::scan(root, drafts, path, registered, &flag));
        });
        self.clone()
            .poll(ui.as_weak(), rx, self.cancel.borrow().clone());
    }
    fn poll(
        self,
        weak: slint::Weak<AppWindow>,
        rx: std::sync::mpsc::Receiver<index::Index>,
        flag: Arc<AtomicBool>,
    ) {
        slint::Timer::single_shot(Duration::from_millis(45), move || {
            if flag.load(Ordering::Relaxed) {
                return;
            }
            let Some(ui) = weak.upgrade() else { return };
            let d = ui.global::<Desk>();
            match rx.try_recv() {
                Ok(idx) => {
                    self.cache.replace(idx);
                    d.set_scanning(false);
                    if d.get_form() == 0 {
                        self.list(&ui);
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => self.poll(weak, rx, flag),
                Err(_) => {
                    d.set_scanning(false);
                    d.set_status("Не удалось прочитать папку".into());
                }
            }
        });
    }

    fn show_note(&self, ui: &AppWindow, path: &Path, line: Option<usize>) -> Result<(), String> {
        let existing = {
            let t = self.tabs.borrow();
            sessions(&t).position(|s| s.markdown.is_some() && note_key(s) == path)
        };
        if let Some(i) = existing {
            crate::select_tab(ui, &mut self.tabs.borrow_mut(), &self.visible, i);
        } else {
            open(ui, &self.tabs, &self.visible, Some(path.to_owned()))
                .map_err(|e| e.to_string())?;
        }
        if let Some(line) = line
            && let Some(n) = self
                .tabs
                .borrow_mut()
                .active_mut()
                .and_then(|s| s.markdown.as_mut())
        {
            n.focus(line as i32, 0, 0);
            n.view.editing = true;
            n.view.source = false;
            n.sync(ui);
        }
        self.close(ui);
        Ok(())
    }

    fn insert(
        &self,
        ui: &AppWindow,
        body: &str,
        paper: Option<String>,
        target: Option<&str>,
    ) -> Result<(), String> {
        let d = ui.global::<Desk>();
        if target.is_none() && paper.is_none() && d.get_has_note() {
            self.close(ui);
            d.set_command("template".into());
            d.set_insertion(body.into());
            d.set_request(d.get_request().wrapping_add(1));
            return Ok(());
        }
        if let Some(key) = target
            && key != "new"
        {
            let i = self
                .tabs
                .borrow()
                .index_for_generation(key.parse().map_err(|_| "Вкладка закрыта")?)
                .ok_or("Вкладка закрыта")?;
            crate::select_tab(ui, &mut self.tabs.borrow_mut(), &self.visible, i);
        } else {
            open(ui, &self.tabs, &self.visible, None).map_err(|e| e.to_string())?;
        }
        let mut t = self.tabs.borrow_mut();
        if body.starts_with("{{mdtt}}")
            && let Some(source) = paper.as_deref()
            && let Some(name) = Path::new(source).with_extension("md").file_name()
            && !sessions(&t).any(|s| s.path.file_name() == Some(name))
            && let Some(s) = t.active_mut()
        {
            // The draft stays untitled until the guarded save. Keep its tab name unique.
            s.path = PathBuf::from(name);
        }
        let n = t
            .active_mut()
            .and_then(|s| s.markdown.as_mut())
            .ok_or("Выберите заметку")?;
        if let Some(key) = paper {
            n.paper = Some(key);
        }
        n.view.editing = true;
        n.view.source = false;
        n.add_fragment(
            if target.is_some() {
                "append"
            } else {
                "template"
            },
            body,
            0,
            0,
        );
        n.sync(ui);
        crate::show_tab_strip(ui, &t);
        self.close(ui);
        Ok(())
    }

    fn paper(&self, ui: &AppWindow, op: &str, k: &str) -> Result<(), String> {
        let d = ui.global::<Desk>();
        let local;
        let k = if op != "primary" && library::vault_root().is_some() {
            local = collection::import(Path::new(k))?;
            local.to_str().ok_or("Недопустимый путь книги")?
        } else {
            k
        };
        let p =
            library::desk(|data| data.papers.get(k).cloned()).unwrap_or_else(|| default_paper(k));
        match op {
            "extra" => {
                mdtt::show(
                    &d,
                    Path::new(k),
                    &p,
                    p.note.is_some() || draft_for(&self.tabs.borrow(), k).is_some(),
                );
                d.set_key(k.into());
                d.set_name(p.title.into());
                d.set_author(p.author.into());
                d.set_year(p.year.into());
                d.set_doi(p.doi.into());
                d.set_status(folder::display(Path::new(k)).into());
                d.set_form(1);
            }
            "secondary" | "mdtt" => {
                if let Some(path) = p.note {
                    return self.show_note(ui, &path, None);
                }
                let draft = draft_for(&self.tabs.borrow(), k);
                if let Some(path) = draft {
                    return self.show_note(ui, &path, None);
                }
                if op == "mdtt" {
                    return self.insert(ui, mdtt::template(&p), Some(k.into()), None);
                }
                library::edit_desk(|data| {
                    data.papers.entry(k.into()).or_insert(p);
                })?;
                let template = templates::ARTICLE.replace(
                    "{{selection}}",
                    &format!("[Источник]({}#page=1)", citation::url(Path::new(k), None)),
                );
                return self.insert(ui, &template, Some(k.into()), None);
            }
            _ => {
                let path = PathBuf::from(k);
                if !path.is_file() || !crate::is_document_path(&path) || supported(&path) {
                    return Err("Файл книги недоступен".into());
                }
                self.close(ui);
                crate::open_path(ui, &self.tabs, &self.tx, &self.visible, path);
            }
        }
        Ok(())
    }

    fn cite(&self, ui: &AppWindow, k: &str) -> Result<(), String> {
        if k == "side" {
            return self.show_beside(ui, false);
        }
        if let Some(id) = k.strip_prefix("back") {
            let cache = self.cache.borrow();
            let (p, line, _) = cache
                .sources
                .get(id.parse::<usize>().map_err(|_| "Ссылка устарела")?)
                .ok_or("Обновите список")?;
            return self.show_note(ui, p, Some(*line));
        }
        let (text, adoption) = {
            let t = self.tabs.borrow();
            let book = t
                .active()
                .filter(|s| s.markdown.is_none())
                .ok_or("Откройте книгу")?;
            let note = k
                .parse()
                .ok()
                .and_then(|id| t.index_for_generation(id))
                .and_then(|i| t.session_at(i)?.markdown.as_ref()?.file.path.as_deref());
            let source = collection::import(&book.resolved_path)?;
            let adoption = adoption::Adoption::plan(&t, book, &source)?;
            let text = citation::quote_from(book, note, &source)?;
            if text.contains("](digamma-book:") {
                let key = source.to_string_lossy().into_owned();
                library::edit_desk(|data| {
                    data.papers
                        .entry(key.clone())
                        .or_insert_with(|| default_paper(&key));
                })?;
            }
            (text, adoption)
        };
        self.insert(ui, &text, None, Some(k))?;
        if let Some(adoption) = adoption
            && let Some(book) = self.tabs.borrow_mut().session_mut(adoption.key.session)
        {
            adoption.start(self, ui, book, None);
        }
        Ok(())
    }

    fn save(&self, ui: &AppWindow, op: &str, i: i32) -> Result<(), String> {
        let d = ui.global::<Desk>();
        let key = d.get_key().to_string();
        let name = d.get_name().trim().to_string();
        if op == "save" && (name.is_empty() || name.len() > 512) {
            return Err("Введите название до 512 байт".into());
        }
        let remove = op == "remove";
        if remove {
            let question = if d.get_form() == 1 {
                "Убрать карточку? Файлы останутся. Ссылки digamma-book на эту книгу перестанут работать до повторного добавления."
            } else {
                "Удалить этот шаблон?"
            };
            if rfd::MessageDialog::new()
                .set_title("Digamma")
                .set_description(question)
                .set_buttons(rfd::MessageButtons::YesNo)
                .show()
                != rfd::MessageDialogResult::Yes
            {
                return Ok(());
            }
        }
        match d.get_form() {
            1 => {
                if remove {
                    library::edit_desk(|data| {
                        data.papers.remove(&key);
                    })?;
                } else {
                    let current =
                        library::desk(|data| data.papers.get(&key).cloned()).unwrap_or_default();
                    let p = mdtt::read(&d, current)?;
                    if op == "prompt" {
                        let prompt = mdtt::prompt(&p, Path::new(&key));
                        arboard::Clipboard::new()
                            .and_then(|mut cb| cb.set_text(prompt))
                            .map_err(|_| "Не удалось записать промпт в буфер обмена")?;
                        d.set_status("Промпт и шаблон скопированы. Приложите статью к запросу в выбранной модели.".into());
                        return Ok(());
                    }
                    library::edit_desk(|data| {
                        data.papers.insert(key.clone(), p);
                    })?;
                    if op == "mdtt" {
                        return self.paper(ui, op, &key);
                    }
                }
            }
            2 => {
                let body = d.get_body().to_string();
                if !remove {
                    if templates::BUILTINS.iter().any(|e| e.0 == name)
                        || name != key && library::desk(|v| v.templates.contains_key(&name))
                    {
                        return Err("Это имя шаблона уже занято".into());
                    }
                    if body.is_empty() || body.len() > 65536 {
                        return Err("Введите текст шаблона до 64 КиБ".into());
                    }
                }
                library::edit_desk(|data| {
                    data.templates.remove(&key);
                    if !remove {
                        data.templates.insert(name, body);
                    }
                })?;
            }
            3 => {
                let symbol =
                    ["★", "◆", "Т", "✓", "Δ", "♥", "☀", "☑", "π", "Σ", "∞", "●"][i as usize];
                library::edit_desk(|data| {
                    if op == "default" {
                        data.icons.remove(&key);
                    } else {
                        data.icons.insert(key, symbol.into());
                    }
                })?;
            }
            4 => {
                library::edit_desk(|data| {
                    if op == "default" {
                        data.tags.remove(&key);
                    } else {
                        data.tags.insert(key, i as usize);
                    }
                })?;
                for s in self.tabs.borrow_mut().sessions_mut() {
                    if let Some(n) = &mut s.markdown
                        && n.text.contains('#')
                    {
                        n.render();
                        for (i, mut b) in n.view.blocks.iter().enumerate() {
                            if !b.table && b.raw.contains('#') {
                                render::refresh(&mut b);
                                n.view.blocks.set_row_data(i, b);
                            }
                        }
                        n.sync_tab(ui);
                    }
                }
            }
            _ => return Ok(()),
        }
        d.set_version(d.get_version().wrapping_add(1));
        crate::show_tab_strip(ui, &self.tabs.borrow());
        d.set_form(0);
        self.list(ui);
        Ok(())
    }

    fn act(&self, ui: &AppWindow, op: &str, i: i32) -> Result<(), String> {
        let d = ui.global::<Desk>();
        if matches!(op, "vault" | "disconnect" | "check" | "tree") {
            if op == "tree" {
                self.close(ui);
                ui.invoke_md_project(-4);
                return Ok(());
            }
            if op == "disconnect" {
                library::close_vault();
            } else {
                let root = if op == "check" {
                    library::vault_root().ok_or("Выберите папку библиотеки")?
                } else {
                    let mut dialog = rfd::FileDialog::new().set_title("Папка библиотеки Digamma");
                    if let Some(dir) = library::notes_root() {
                        dialog = dialog.set_directory(folder::display(&dir));
                    }
                    let Some(chosen) = dialog.pick_folder() else {
                        return Ok(());
                    };
                    chosen
                };
                library::open_vault(&root)?;
            }
            folder::reset_project(ui, &self.tabs);
            d.set_version(d.get_version().wrapping_add(1));
            sync_tools(ui, &self.tabs.borrow());
            self.list(ui);
            return Ok(());
        }
        if op == "quote-library" {
            return self.show_beside(ui, true);
        }
        if matches!(op, "quote-book" | "current-paper") {
            let key = {
                let tabs = self.tabs.borrow();
                let book = tabs
                    .active()
                    .filter(|s| split::readable(s))
                    .ok_or("Откройте PDF или DjVu для чтения")?;
                let path = if op == "current-paper" {
                    collection::import(&book.resolved_path)?
                } else {
                    book.resolved_path.clone()
                };
                path.to_string_lossy().into_owned()
            };
            if op == "quote-book" {
                return self.act(ui, "section", 1);
            }
            if !library::desk(|data| data.papers.contains_key(&key)) {
                library::edit_desk(|data| {
                    data.papers
                        .entry(key.clone())
                        .or_insert_with(|| default_paper(&key));
                })?;
            }
            self.act(ui, "section", 0)?;
            return self.paper(ui, "extra", &key);
        }
        let section = match op {
            "section" => Some(i),
            "papers" => Some(0),
            "templates" => Some(4),
            "tags" => Some(2),
            "icons" => Some(3),
            "bars" => Some(5),
            _ => None,
        };
        if let Some(page) = section {
            self.stop(ui);
            ui.set_project_open(false);
            ui.set_recent_open(false);
            ui.set_context_open(false);
            ui.set_palette_open(false);
            sync_tools(ui, &self.tabs.borrow());
            d.set_section(page);
            d.set_form(0);
            d.set_filter("".into());
            d.set_query("".into());
            d.set_bar(0);
            d.set_opened(true);
            self.cache.replace(index::Index::default());
            if matches!(page, 1 | 2) {
                self.scan(ui, page == 1);
            }
            self.list(ui);
            return Ok(());
        }
        match op {
            "close" => {
                if d.get_form() > 0 {
                    d.set_form(0);
                    self.list(ui)
                } else {
                    self.close(ui)
                }
            }
            "source" => {
                let key = bars::source(&self.tabs.borrow()).ok_or("Источник не назначен")?;
                self.paper(ui, "primary", &key)?;
            }
            "execute" => {
                if let Some(item) = d.get_rows().row_data(i as usize) {
                    self.close(ui);
                    d.set_command(item.key);
                    d.set_insertion("".into());
                    d.set_request(d.get_request().wrapping_add(1));
                }
            }
            "query" => self.list(ui),
            "bar" => {
                d.set_bar(i);
                self.list(ui);
            }
            "reset" => {
                bars::change(&self.tabs.borrow(), d.get_bar(), "reset", "")?;
                sync_tools(ui, &self.tabs.borrow());
                self.list(ui);
            }
            "add" if d.get_section() == 0 => {
                if let Some(files) = rfd::FileDialog::new()
                    .add_filter("PDF и DjVu", &["pdf", "djvu", "djv"])
                    .pick_files()
                {
                    for path in files {
                        if !crate::is_document_path(&path) || supported(&path) {
                            continue;
                        }
                        let path = path.canonicalize().map_err(|e| e.to_string())?;
                        if library::vault_root().is_some() {
                            collection::import(&path)?;
                            ui.set_project_files(ModelRc::default());
                        } else {
                            let k = path.to_string_lossy().into_owned();
                            library::edit_desk(|data| {
                                data.papers
                                    .entry(k.clone())
                                    .or_insert_with(|| default_paper(&k));
                            })?;
                        }
                    }
                    d.set_query("".into());
                    self.list(ui);
                }
            }
            "add" => {
                d.set_key("".into());
                d.set_name("".into());
                d.set_body("".into());
                d.set_form(2);
                d.set_status("Сохранится в локальном профиле".into());
            }
            "save" | "remove" | "symbol" | "shade" | "default" | "mdtt" | "prompt" => {
                return self.save(ui, op, i);
            }
            "primary" | "secondary" | "extra" => {
                let Some(item) = d.get_rows().row_data(i as usize) else {
                    return Ok(());
                };
                let k = item.key.as_str();
                match d.get_section() {
                    0 => return self.paper(ui, op, k),
                    1 => return self.cite(ui, k),
                    2 if !d.get_filter().is_empty() => {
                        return self.show_note(ui, Path::new(k), None);
                    }
                    2 if op == "primary" => {
                        d.set_filter(item.key);
                        d.set_query("".into());
                        self.list(ui);
                    }
                    2 if op == "extra" => return self.insert(ui, &format!("{k} "), None, None),
                    2 | 3 => {
                        d.set_key(item.key);
                        d.set_name(item.label);
                        d.set_status(item.detail);
                        d.set_form(if d.get_section() == 2 { 4 } else { 3 });
                    }
                    4 => {
                        let builtin = templates::BUILTINS.iter().find(|e| e.0 == k);
                        let body = builtin
                            .map(|e| e.1.to_string())
                            .or_else(|| library::desk(|data| data.templates.get(k).cloned()))
                            .ok_or("Шаблон не найден")?;
                        if op == "primary" {
                            if builtin.is_some() && body.starts_with("{{mdtt}}") {
                                let source = self
                                    .tabs
                                    .borrow()
                                    .active()
                                    .filter(|s| s.format == Some(crate::DocumentFormat::Pdf))
                                    .map(|s| s.resolved_path.to_string_lossy().into_owned());
                                if let Some(key) = source {
                                    self.paper(ui, "extra", &key)?;
                                    d.set_compact_card(body == mdtt::LIST);
                                    return Ok(());
                                }
                            }
                            return self.insert(ui, &body, None, None);
                        }
                        d.set_key(if builtin.is_some() {
                            "".into()
                        } else {
                            k.into()
                        });
                        d.set_name(if builtin.is_some() {
                            format!("{k} · копия").into()
                        } else {
                            k.into()
                        });
                        d.set_body(body.into());
                        d.set_form(2);
                        d.set_status("Сохранится в локальном профиле".into());
                    }
                    _ => {
                        bars::change(&self.tabs.borrow(), d.get_bar(), op, k)?;
                        sync_tools(ui, &self.tabs.borrow());
                        self.list(ui);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}

pub(super) fn sync_vault(ui: &AppWindow) {
    let d = ui.global::<Desk>();
    d.set_vault(
        library::vault_root()
            .as_deref()
            .map(folder::display)
            .unwrap_or_default()
            .into(),
    );
    d.set_vault_warning(library::vault_warning().into());
}
pub(super) fn setup(
    ui: &AppWindow,
    tabs: &Rc<RefCell<TabManager>>,
    visible: &Arc<RenderViewport>,
    tx: &Sender<crate::WorkerRequest>,
) {
    let c = Controller {
        tabs: tabs.clone(),
        visible: visible.clone(),
        tx: tx.clone(),
        cache: Default::default(),
        cancel: Default::default(),
    };
    let weak = ui.as_weak();
    let d = ui.global::<Desk>();
    sync_vault(ui);
    d.set_vault_notice(!d.get_vault_warning().is_empty());
    c.install_quote_drag(ui);
    c.install_formula(ui);
    d.on_icon(|key, _| {
        library::desk(|data| data.icons.get(key.as_str()).cloned().unwrap_or_default()).into()
    });
    d.on_action(move |op, i| {
        if let Some(ui) = weak.upgrade()
            && let Err(e) = c.act(&ui, &op, i)
        {
            if ui.get_desk_open() {
                ui.global::<Desk>().set_status(e.into())
            } else {
                error(e)
            }
        }
    });
}
