//! A library citation uses the same note, undo stack and guarded save as its tab.
use super::*;
use crate::{DocumentSession, context_menu};

pub(super) fn readable(s: &DocumentSession) -> bool {
    s.format.is_some() && !s.editor.mode && s.markdown.is_none()
}

fn suggested(source: &Path) -> PathBuf {
    if library::vault_root().is_some_and(|root| source.starts_with(root)) {
        return source.with_extension("md");
    }
    library::notes_root()
        .map(|root| {
            root.join(source.file_name().unwrap_or_default())
                .with_extension("md")
        })
        .unwrap_or_else(|| mdtt::suggested_note(source))
}

pub(super) fn description(source: &Path, linked: Option<&Path>) -> String {
    let path = linked
        .map(Path::to_owned)
        .unwrap_or_else(|| suggested(source));
    format!(
        "{} слева · {} справа",
        mdtt::book_type(source),
        file_name(&path)
    )
}

fn available_path(tabs: &TabManager, source: &Path) -> Result<PathBuf, String> {
    let base = suggested(source);
    let dir = base
        .parent()
        .ok_or("Нет папки заметок")?
        .canonicalize()
        .map_err(|e| format!("Папка заметок недоступна · {e}"))?;
    let stem = source.file_stem().unwrap_or_default().to_string_lossy();
    for i in 1..=1000 {
        let name = if i == 1 {
            format!("{stem}.md")
        } else {
            format!("{stem} ({i}).md")
        };
        let path = dir.join(name);
        if !path.try_exists().map_err(|e| e.to_string())?
            && tabs.index_for_path(&path).is_none()
            && !library::desk(|data| data.papers.values().any(|p| p.note.as_ref() == Some(&path)))
        {
            return Ok(path);
        }
    }
    Err("Не удалось подобрать свободное имя конспекта".into())
}

fn linked_path(path: &Path) -> Result<PathBuf, String> {
    path.canonicalize()
        .ok()
        .filter(|p| supported(p) && p.is_file())
        .ok_or_else(|| format!("Связанный конспект недоступен · {}", folder::display(path)))
}

/// A tab can be moved or closed. Its editor, file and generation must still agree.
fn check_tab(s: &crate::DocumentSession, key: &str, path: Option<&Path>) -> Result<(), String> {
    let n = s.markdown.as_ref().ok_or("Выберите заметку Markdown")?;
    if n.view.token.as_str() != s.generation.to_string()
        || n.paper.as_deref().is_some_and(|k| k != key)
        || n.file.path.as_deref() != path
        || path.is_some_and(|p| {
            s.resolved_path != p || crate::DocumentSession::resolve_path(&s.path) != p
        })
    {
        return Err("Вкладка конспекта изменилась. Откройте её заново.".into());
    }
    Ok(())
}

/// Resolve the destination before mutating either tab. Losing a library binding
/// must not detach a live editor or turn a missing file into a fresh draft.
fn destination(
    tabs: &TabManager,
    source: &Path,
    paper: &Paper,
) -> Result<(PathBuf, Option<u64>), String> {
    let key = source.to_string_lossy();
    if let Some(path) = &paper.note {
        let path = linked_path(path)?;
        let tab = tabs.index_for_path(&path).and_then(|i| tabs.session_at(i));
        if let Some(s) = tab {
            check_tab(s, &key, Some(&path))?;
        }
        return Ok((path, tab.map(|s| s.generation)));
    }
    let draft = sessions(tabs)
        .find(|s| s.markdown.as_ref().and_then(|n| n.paper.as_deref()) == Some(key.as_ref()));
    let side = tabs
        .active()
        .filter(|s| s.markdown.is_none() && collection::managed(&s.resolved_path) == source)
        .and_then(|_| tabs.shown_note());
    if let Some(s) = draft.or(side) {
        let n = s.markdown.as_ref().ok_or("Выберите заметку Markdown")?;
        if let Some(path) = &n.file.path {
            let path = linked_path(path)?;
            check_tab(s, &key, Some(&path))?;
            if n.paper_key().is_some_and(|k| k != key) {
                return Err("Конспект связан с другой книгой".into());
            }
            return Ok((path, Some(s.generation)));
        }
        check_tab(s, &key, None)?;
        if n.paper.is_none() {
            return Err("Не удалось подтвердить связь черновика с книгой".into());
        }
        return Ok((available_path(tabs, source)?, Some(s.generation)));
    }
    Ok((available_path(tabs, source)?, None))
}

fn append(
    n: &mut State,
    source: &Path,
    path: &Path,
    paper: Paper,
    quote: &str,
) -> Result<(), String> {
    insert_quote(n, source, path, paper, quote, None)
}

fn insert_quote(
    n: &mut State,
    source: &Path,
    path: &Path,
    mut paper: Paper,
    quote: &str,
    at: Option<usize>,
) -> Result<(), String> {
    let original = if n.text.is_empty() {
        mdtt::quote_header(&paper.title, source, path)
    } else {
        n.text.to_string()
    };
    let at = at.filter(|_| !n.text.is_empty()).unwrap_or(original.len());
    let (before, after) = original
        .split_at_checked(at)
        .ok_or("Позиция в конспекте изменилась")?;
    let mut body = before.to_owned();
    if !body.is_empty() && !body.ends_with('\n') {
        body.push('\n');
    }
    if !body.is_empty() && !body.ends_with("\n\n") {
        body.push('\n');
    }
    body.push_str(quote);
    let caret_row = body.bytes().filter(|&b| b == b'\n').count();
    if !after.is_empty() && !after.starts_with('\n') {
        body.push('\n');
    }
    body.push_str(after);
    if n.untitled()
        && let Some(moved) = mdtt::relocate(&body, source, None, path)
    {
        body = moved;
    }
    let key = source.to_string_lossy().into_owned();
    paper.note = Some(path.to_owned());
    mdtt::sync_fields(&mut paper, &n.clean, &body);
    let publish = library::prepare_desk(move |data| {
        data.papers.insert(key, paper);
    })?;
    n.file
        .save(path, &body)
        .map_err(|e| format!("Цитата не записана · {e}"))?;
    let index_error = publish().err();
    if let Some(message) = &index_error {
        library::binding_warning(&format!(
            "Цитата записана. Не удалось сохранить связь с книгой. {message}"
        ));
    }

    // Include the block separators and any relocated links in the same undo.
    n.splice(0..n.text.len(), &body);
    n.mark_clean();
    n.paper = index_error.map(|_| source.to_string_lossy().into_owned());
    n.view.file_path = path.to_string_lossy().as_ref().into();
    n.view.status = "Цитата сохранена".into();
    n.view.source = false;
    n.view.editing = true;
    n.focus(caret_row as i32, 0, 0);
    Ok(())
}

// Slint measures a shaped caret after release. Bind the request to both
// sessions and their contents so a delayed answer cannot redirect a write.
struct QuoteDrag {
    id: i32,
    book: u64,
    note: u64,
    span: crate::text_selection::Span,
    revision: u64,
    text: slint::SharedString,
    editing: bool,
    source: bool,
}

impl QuoteDrag {
    fn begin(tabs: &TabManager, ui: &AppWindow, point: (f32, f32), id: i32) -> Option<Self> {
        let book = tabs.active().filter(|s| readable(s))?;
        let span = book.selection.selected.as_ref()?;
        let (page, x, y, ..) = crate::pointer_on_page(book, ui, point, false)?;
        if !book
            .selection
            .rects(page)
            .iter()
            .any(|r| x >= r.x && x <= r.x + r.width && y >= r.y && y <= r.y + r.height)
        {
            return None;
        }
        let note = tabs.shown_note()?;
        let n = note.markdown.as_ref()?;
        if book.side_note != Some(note.generation) || n.view.token != ui.get_md_token() {
            return None;
        }
        Some(Self {
            id,
            book: book.generation,
            note: note.generation,
            span: span.clone(),
            revision: book.selection.revision,
            text: n.text.clone(),
            editing: n.view.editing,
            source: n.view.source,
        })
    }

    fn offset(&self, tabs: &TabManager, token: &str, row: i32, pos: i32) -> Result<usize, String> {
        let stale = "Выделение или конспект изменились. Повторите перенос.";
        let book = tabs
            .active()
            .filter(|s| {
                s.generation == self.book
                    && s.side_note == Some(self.note)
                    && s.selection.revision == self.revision
                    && s.selection.selected.as_ref() == Some(&self.span)
            })
            .ok_or(stale)?;
        let n = tabs
            .shown_note()
            .filter(|s| s.generation == self.note)
            .and_then(|s| s.markdown.as_ref())
            .filter(|n| {
                n.view.token == token
                    && n.text == self.text
                    && n.view.editing == self.editing
                    && n.view.source == self.source
            })
            .ok_or(stale)?;
        if !readable(book) {
            return Err(stale.into());
        }
        let plain = "Перетащите цитату на строку обычного текста или между абзацами";
        let pos = usize::try_from(pos).map_err(|_| plain)?;
        let (i, pos) = if row == -1 && self.source {
            // The raw editor reports an absolute byte. Apply the same structural
            // guards as Live Preview, in particular for the source path in YAML.
            if n.render_at.is_some() {
                return Err("Дождитесь обновления разметки и повторите перенос".into());
            }
            let i = n
                .starts
                .partition_point(|&start| start <= pos)
                .saturating_sub(1);
            (i, pos - n.starts[i])
        } else if row == -1 && pos == n.text.len() {
            // The blank area after the final row is an explicit append target.
            return Ok(pos);
        } else {
            (usize::try_from(row).map_err(|_| stale)?, pos)
        };
        let at = {
            let block = n.view.blocks.row_data(i).ok_or(stale)?;
            let cell = block.cells.row_data(0).ok_or(plain)?;
            if (block.hidden && !self.source)
                || block.table
                || block.meta > 0
                || block.code
                || block.covered
                || !block.science.is_empty()
                || block.fence
                || cell.photos.row_count() > 0
            {
                return Err(plain.into());
            }
            let start = *n.starts.get(i).ok_or(stale)? + cell.start as usize;
            if n.text.get(start..start + cell.raw.len()) != Some(cell.raw.as_str()) {
                return Err(stale.into());
            }
            if self.editing || cell.raw == cell.value {
                if !cell.raw.is_char_boundary(pos) {
                    return Err(stale.into());
                }
                start + pos
            } else {
                // Rendered markup hides delimiters. Only use an unambiguous offset.
                let raw = cell.raw.as_str();
                let shown = cell.value.as_str();
                let prefix = raw
                    .strip_suffix(shown)
                    .ok_or("Для этой строки включите правку Markdown")?;
                if !shown.is_char_boundary(pos) {
                    return Err(stale.into());
                }
                start + prefix.len() + pos
            }
        };
        if !n.text.is_char_boundary(at) {
            return Err(stale.into());
        }
        Ok(at)
    }
}

impl Controller {
    pub(super) fn install_quote_drag(&self, ui: &AppWindow) {
        let pending = Rc::new(RefCell::new(None));
        let capture = pending.clone();
        let tabs = self.tabs.clone();
        let weak = ui.as_weak();
        let serial = std::cell::Cell::new(0_i32);
        ui.on_quote_begin(move |x, y| {
            let Some(ui) = weak.upgrade() else { return 0 };
            let id = serial.get().wrapping_add(1).max(1);
            serial.set(id);
            let Some(drag) = QuoteDrag::begin(&tabs.borrow(), &ui, (x, y), id) else {
                return 0;
            };
            ui.set_quote_bytes(drag.text.len() as i32);
            capture.replace(Some(drag));
            id
        });
        let weak = ui.as_weak();
        let controller = self.clone();
        ui.on_quote_drop(move |id, token, row, pos| {
            let Some(ui) = weak.upgrade() else { return };
            if id != ui.get_quote_request() || token != ui.get_md_token() || !ui.get_split() {
                return;
            }
            let Some(drag) = pending.take().filter(|d| d.id == id) else {
                return;
            };
            ui.set_quote_request(0);
            let offset = drag.offset(&controller.tabs.borrow(), &token, row, pos);
            if let Err(message) =
                offset.and_then(|at| controller.beside(&ui, true, Some((drag.note, at)), None))
            {
                ui.set_status_text(message.into());
                ui.set_status_alert(true);
            }
        });
    }

    pub(super) fn show_beside(
        &self,
        ui: &AppWindow,
        require_selection: bool,
    ) -> Result<(), String> {
        self.beside(ui, require_selection, None, None)
    }

    pub(super) fn beside(
        &self,
        ui: &AppWindow,
        require_selection: bool,
        drop_at: Option<(u64, usize)>,
        formula: Option<&formula::Pending>,
    ) -> Result<(), String> {
        let mut tabs = self.tabs.borrow_mut();
        let book = tabs
            .active()
            .filter(|s| readable(s))
            .ok_or("Откройте PDF или DjVu для чтения")?;
        let book_id = book.generation;
        let origin = book.resolved_path.clone();
        let selected = formula.is_some() || book.selection.selected.is_some();
        if let Some(value) = formula {
            value.validate(book)?;
        }
        let source = if selected && library::vault_root().is_some() {
            if formula.is_none() {
                citation::quote(book, None)?;
            }
            collection::import(&origin)?
        } else {
            collection::managed(&origin)
        };
        let adoption = adoption::Adoption::plan(&tabs, book, &source)?;
        let key = source.to_string_lossy();
        let paper = library::desk(|data| data.papers.get(key.as_ref()).cloned())
            .unwrap_or_else(|| default_paper(&key));
        if !selected && (require_selection || paper.note.is_none()) {
            return Err("Выделите фрагмент на одной странице книги".into());
        }
        let (path, existing) = destination(&tabs, &source, &paper)?;
        if drop_at.is_some_and(|(id, _)| Some(id) != existing) {
            return Err("Связанный конспект изменился. Откройте его заново.".into());
        }
        let quote = if let Some(value) = formula {
            Some(value.quote(&source, &path, &ui.get_formula_tex()))
        } else {
            selected
                .then(|| citation::quote_from(book, Some(&path), &source))
                .transpose()?
        };
        let rows = ui.get_md_tabs();
        let model = rows
            .as_any()
            .downcast_ref::<VecModel<MarkdownTab>>()
            .ok_or("Список заметок недоступен")?;
        let note_id = if let Some(id) = existing {
            let s = tabs.session_mut(id).ok_or("Вкладка закрыта")?;
            let n = s.markdown.as_mut().ok_or("Выберите заметку Markdown")?;
            if !model.iter().any(|row| row.token == n.view.token) {
                return Err("Вкладка конспекта закрыта".into());
            }
            if let Some(text) = &quote {
                insert_quote(n, &source, &path, paper, text, drop_at.map(|(_, at)| at))?;
                s.path = path.clone();
                s.resolved_path = path.clone();
            }
            n.sync_tab(ui);
            id
        } else {
            let (file, body) = if paper.note.is_some() {
                Note::read(path.clone()).map_err(|e| e.to_string())?
            } else {
                (
                    Note::default(),
                    mdtt::quote_header(&paper.title, &source, &path),
                )
            };
            let mut n = if quote.is_some() {
                State::new(0, file, body)
            } else {
                State::open_note(0, file, body)
            };
            if let Some(text) = &quote {
                append(&mut n, &source, &path, paper, text)?;
            }
            let s = tabs.add_note_tab(path.clone());
            n.view.token = s.generation.to_string().into();
            model.push(n.view.clone());
            s.markdown = Some(n);
            s.generation
        };
        // The write is committed. A display or annotation failure must never
        // invite a retry of the insertion that already succeeded.
        let Some(book) = tabs
            .active_mut()
            .filter(|s| s.generation == book_id && s.resolved_path == origin)
        else {
            ui.set_status_text(if selected {
                "Цитата сохранена. Вкладка книги изменилась.".into()
            } else {
                "Вкладка книги изменилась.".into()
            });
            ui.set_status_alert(true);
            return Ok(());
        };
        let opening = book.side_note.is_none();
        if opening {
            ui.set_tools_open(false);
        }
        book.side_note = Some(note_id);
        let author = (selected && formula.is_none()).then(|| {
            path.file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        });
        if let Some(adoption) = adoption {
            adoption.start(self, ui, book, author);
        } else if let Some(author) = author
            && let Err(reason) = context_menu::tools::highlight_quote(book, ui, author, &self.tx)
        {
            ui.set_status_text(format!("Цитата сохранена. {reason}").into());
            ui.set_status_alert(true);
        }
        library::remember(&path);
        let vault = library::vault_root().is_some();
        let refresh_tree = vault && ui.get_project_pinned();
        if vault {
            if tabs
                .shown_note()
                .and_then(|s| s.markdown.as_ref())
                .is_some_and(|n| n.paper.is_some())
            {
                sync_vault(ui);
                ui.global::<Desk>().set_vault_notice(true);
            }
            if !refresh_tree {
                ui.set_project_open(false);
                ui.set_project_files(ModelRc::default());
                ui.set_project_epoch(ui.get_project_epoch().wrapping_add(1));
            }
        }
        self.close(ui);
        ui.set_reading_fullscreen(false);
        ui.set_context_open(false);
        ui.set_palette_open(false);
        tabs.end_comparison();
        crate::show_tab_strip(ui, &tabs);
        if opening && let Some(book) = tabs.session_mut(book_id) {
            crate::fit_side_panels(ui, book);
        }
        ui.set_side_focused(true);
        drop(tabs);
        if refresh_tree {
            // The folder callback borrows the tabs while updating membership.
            ui.invoke_md_project(-3);
        }
        Ok(())
    }
}
