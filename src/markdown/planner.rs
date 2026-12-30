//! Board and schedule are projections of a single Markdown draft. A completed
//! operation is one undoable edit, and never saves the board implicitly.
use super::*;
use crate::{PlanCard, PlanForm, PlanLane};
mod board;
mod dates;

const MISSING: &str = "Карточка изменилась. Выберите её ещё раз.";
const NO_FOLDER: &str = "Сначала сохраните доску в файл Markdown.";

fn linked_file(base: &Path, path: &Path) -> Result<String, String> {
    if path == base || !supported(path) || folder::relative(base, path).is_none() {
        return Err("Выберите другую заметку на том же диске.".into());
    }
    links::checked_note(&folder::note_root(base), path).map_err(|e| e.to_string())?;
    let label = path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .replace(['[', ']', '|'], " ");
    let url = desk::citation::url(path, Some(base));
    Ok(format!("[{label}]({url})"))
}

// Only create a sibling file. A title never becomes a path or replaces an
// existing file, even if a different process creates the same file first.
fn new_note(base: &Path, title: &str) -> Result<(PathBuf, String), String> {
    if title.is_empty() || title.contains(['[', ']', '|', '\r', '\n']) {
        return Err("Введите обычный заголовок без ссылки.".into());
    }
    let name: String = title
        .chars()
        .filter(|c| !c.is_control() && !r#"\/:*?"<>|#%"#.contains(*c))
        .take(88)
        .collect();
    let name = name.trim_matches([' ', '.']);
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    if name.is_empty()
        || matches!(
            stem.as_str(),
            "CON" | "AUX" | "PRN" | "NUL" | "CONIN$" | "CONOUT$"
        )
        || ((stem.starts_with("COM") || stem.starts_with("LPT")) && stem.chars().count() == 4)
    {
        return Err("Выберите другое имя для новой заметки.".into());
    }
    let path = base.with_file_name(format!("{name}.md"));
    if path.exists() || base == path {
        return Err("Такой файл уже есть. Выберите его кнопкой «Связать».".into());
    }
    let link = format!("[[{name}.md|{title}]]");
    Ok((path, link))
}

impl State {
    pub(super) fn sync_planner(&self, ui: &AppWindow) {
        ui.set_md_plan_mode(self.view.plan.mode);
        ui.set_md_plan_dialog(self.view.plan.form.kind != 0);
    }

    pub(super) fn leave_planner(&mut self) {
        if self.view.plan.mode != 0 {
            self.view.plan = Default::default();
            self.focus(self.view.row, self.view.col, self.view.caret);
            self.view.nav_jump = self.view.nav_jump.wrapping_add(1);
        }
    }

    fn set_plan_view(&mut self, mode: i32) {
        if mode == 0 {
            self.leave_planner();
            return;
        }
        if self.render_at.is_some() {
            self.render();
        }
        self.dismiss();
        self.close_finder();
        self.close_navigation();
        if self.view.source {
            self.leave_source();
        }
        self.view.marked = false;
        self.view.precise = false;
        self.view.range_text = Default::default();
        self.view.plan.mode = mode.clamp(1, 2);
        self.view.plan.form = Default::default();
        self.view.plan.notice = Default::default();
        self.view.plan.error = false;
        self.refresh_plan();
    }

    pub(super) fn refresh_plan(&mut self) {
        if self.view.plan.mode == 0 {
            return;
        }
        let board = board::Board::read(self);
        let can_start = board.can_start();
        let board::Board {
            mut lanes,
            mut cards,
            ..
        } = board;
        let timeline = dates::timeline(&mut cards, self.view.plan.zoom);
        let mut columns = vec![vec![]; lanes.len()];
        for item in &cards {
            if let Some(col) = columns.get_mut(item.column as usize) {
                col.push(item.clone());
            }
        }
        for (col, items) in lanes.iter_mut().zip(columns) {
            col.cards = ModelRc::new(VecModel::from(items));
        }
        let title = self
            .view
            .blocks
            .iter()
            .find(|b| b.level == 1 && !b.code && b.quotes == 0 && !b.value.trim().is_empty())
            .map(|b| b.value.to_string())
            .or_else(|| {
                self.file
                    .path
                    .as_deref()?
                    .file_stem()?
                    .to_str()
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "Мои задачи".into());
        let plan = &mut self.view.plan;
        plan.today = chrono::Local::now().date_naive().to_string().into();
        plan.title = title.into();
        plan.can_start = can_start;
        plan.done = cards.iter().filter(|c| c.done).count() as i32;
        plan.timeline = timeline;
        plan.cards = ModelRc::new(VecModel::from(cards));
        plan.lanes = ModelRc::new(VecModel::from(lanes));
        plan.can_undo = !self.undo.is_empty();
        plan.can_redo = !self.redo.is_empty();
    }

    fn plan_card(&self, row: i32) -> Result<PlanCard, String> {
        self.view
            .plan
            .cards
            .iter()
            .find(|c| c.row == row)
            .ok_or_else(|| MISSING.into())
    }

    fn commit_plan(
        &mut self,
        text: String,
        message: &str,
        note: Option<(PathBuf, String)>,
    ) -> Result<(), String> {
        let bytes = text.len()
            + if self.file.bom { 3 } else { 0 }
            + if self.file.crlf {
                text.matches('\n').count()
            } else {
                0
            };
        if bytes > NOTE_LIMIT {
            return Err("Размер заметки превысит 4 МиБ.".into());
        }
        if let Some((path, title)) = note {
            Note::default()
                .save(&path, &format!("# {title}\n\n"))
                .map_err(|e| format!("Не удалось создать заметку. {e}"))?;
        }
        self.view.plan.form = Default::default();
        if text != self.text.as_str() {
            self.splice(0..self.text.len(), &text);
            self.view.plan.notice = message.into();
        }
        Ok(())
    }

    fn plan_command(
        &mut self,
        cmd: &str,
        row: i32,
        col: i32,
        before: i32,
        form: PlanForm,
    ) -> Result<(), String> {
        if cmd == "view" {
            self.set_plan_view(row);
            return Ok(());
        }
        if self.view.plan.mode == 0 {
            return Ok(());
        }
        if cmd == "draft" {
            if self.view.plan.form.kind == form.kind && self.view.plan.form.row == form.row {
                self.view.plan.form = form;
                self.view.plan.error = false;
                self.view.plan.notice = Default::default();
            }
            return Ok(());
        }
        self.view.plan.error = false;
        self.view.plan.notice = Default::default();
        match cmd {
            "cancel" => self.view.plan.form = Default::default(),
            "undo" | "redo" => {
                self.action(cmd, 0, 0, "", 0, 0);
            }
            "jump" => {
                self.leave_planner();
                self.reading_rows = None;
                self.reveal_section(row.max(0) as usize);
                self.focus(row, 0, 0);
            }
            "zoom" => {
                self.view.plan.zoom = (self.view.plan.zoom + row).clamp(-2, 2);
                self.refresh_plan();
            }
            "template" if self.view.plan.can_start => {
                let out = board::Board::read(self).template()?;
                self.commit_plan(out, "Добавлены три колонки", None)?;
            }
            "edit" => {
                let card = self.plan_card(row)?;
                self.view.plan.form = PlanForm {
                    kind: 1,
                    row,
                    column: card.column,
                    raw: card.raw,
                    start: card.start,
                    end: card.end,
                    done: card.done,
                    movable: card.movable,
                    ..Default::default()
                };
            }
            "add" => {
                self.view.plan.form = PlanForm {
                    kind: 1,
                    row: -1,
                    column: col.clamp(0, (self.view.plan.lanes.row_count() as i32 - 1).max(0)),
                    movable: true,
                    ..Default::default()
                };
            }
            "lane" | "rename" => {
                let mut f = PlanForm {
                    kind: 2,
                    row: -1,
                    ..Default::default()
                };
                if cmd == "rename" {
                    let lane = self
                        .view
                        .plan
                        .lanes
                        .row_data(col as usize)
                        .filter(|l| l.row == row && row >= 0)
                        .ok_or("Колонка не найдена")?;
                    f.raw = lane.title;
                    f.row = row;
                }
                self.view.plan.form = f;
            }
            "move" => {
                let out = board::Board::read(self).moved(self, row, col, before)?;
                self.commit_plan(out, "Карточка перемещена", None)?;
            }
            "remove" => {
                if self.view.plan.form.kind != 1 || self.view.plan.form.row != row || row < 0 {
                    return Err(MISSING.into());
                }
                let out = board::Board::read(self).remove(self, row)?;
                self.commit_plan(out, "Карточка удалена · Ctrl+Z для отмены", None)?;
            }
            "toggle" | "shift" => {
                let c = self.plan_card(row)?;
                let (start, end) = if cmd == "shift" {
                    dates::shift(&c.start, &c.end, col)?
                } else {
                    (c.start.to_string(), c.end.to_string())
                };
                let out = board::Board::read(self).save(
                    self,
                    row,
                    c.column,
                    &c.raw,
                    if cmd == "toggle" { !c.done } else { c.done },
                    (&start, &end),
                )?;
                self.commit_plan(
                    out,
                    if cmd == "toggle" {
                        "Статус изменён"
                    } else {
                        "Сроки изменены"
                    },
                    None,
                )?;
            }
            "submit" => {
                if form.kind != self.view.plan.form.kind
                    || form.row != self.view.plan.form.row
                    || form.kind == 0
                {
                    return Err(MISSING.into());
                }
                let body = form.raw.trim();
                if body.is_empty() || body.contains(['\r', '\n']) {
                    return Err("Введите название в одну строку.".into());
                }
                let board = board::Board::read(self);
                if form.kind == 2 {
                    let out = board.lane(self, form.row, body)?;
                    return self.commit_plan(
                        out,
                        if form.row < 0 {
                            "Колонка добавлена"
                        } else {
                            "Колонка переименована"
                        },
                        None,
                    );
                }
                let (start, end) = (form.start.trim(), form.end.trim());
                dates::validate(start, end)?;
                let mut related = None;
                let mut raw = body.to_owned();
                if form.make_note {
                    let base = self.file.path.as_deref().ok_or(NO_FOLDER)?;
                    let (file, link) = new_note(base, body)?;
                    raw = link;
                    related = Some((file, body.to_owned()));
                }
                let out = board.save(self, form.row, form.column, &raw, form.done, (start, end))?;
                self.commit_plan(
                    out,
                    if form.make_note {
                        "Заметка создана рядом с доской"
                    } else if form.row < 0 {
                        "Карточка добавлена"
                    } else {
                        "Карточка обновлена"
                    },
                    related,
                )?;
            }
            _ => {}
        }
        Ok(())
    }
}

pub(super) fn setup(ui: &AppWindow, tabs: &Rc<RefCell<TabManager>>) {
    let weak = ui.as_weak();
    let state = tabs.clone();
    ui.on_md_plan(move |token, cmd, row, col, before, form| {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        if ui.get_md_token() != token {
            return;
        }
        if cmd == "view" && row != 0 && ui.get_search_open() && !ui.get_split() {
            ui.invoke_close_search();
        }
        let mut state = state.borrow_mut();
        let Some(n) = state
            .shown_note_mut()
            .and_then(|s| s.markdown.as_mut())
            .filter(|n| n.view.token == token)
        else {
            return;
        };
        let dirty = n.dirty();
        if let Err(message) = n.plan_command(&cmd, row, col, before, form) {
            n.view.plan.notice = message.into();
            n.view.plan.error = true;
        }
        n.sync(&ui);
        if n.dirty() != dirty {
            crate::show_tab_strip(&ui, &state);
        }
    });
    let state = tabs.clone();
    ui.on_md_pick_note(move |token| {
        let Some(base) = state
            .borrow()
            .shown_note()
            .and_then(|s| s.markdown.as_ref())
            .filter(|n| n.view.token == token)
            .and_then(|n| n.file.path.clone())
        else {
            return Default::default();
        };
        let Some(file) = rfd::FileDialog::new()
            .set_title("Связать с заметкой Markdown")
            .add_filter("Markdown", &["md", "markdown"])
            .set_directory(folder::display(folder::root(&base)))
            .pick_file()
        else {
            return Default::default();
        };
        let Ok(path) = file.canonicalize() else {
            return Default::default();
        };
        match linked_file(&base, &path) {
            Ok(raw) => raw.into(),
            Err(message) => {
                error(message);
                Default::default()
            }
        }
    });
}
