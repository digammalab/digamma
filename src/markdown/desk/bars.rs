use super::*;
const EDIT: &[(&str, &str, &str)] = &[
    ("heading-0", "Обычный текст", "Т"),
    ("heading-1", "Заголовок 1", "H1"),
    ("heading-2", "Заголовок 2", "H2"),
    ("heading-3", "Заголовок 3", "H3"),
    ("bold", "Полужирный", "Ж"),
    ("italic", "Курсив", "К"),
    ("strike", "Зачёркнутый", "S"),
    ("code", "Код", "</>"),
    ("green", "Зелёный текст", "●"),
    ("blue", "Синий текст", "●"),
    ("red", "Красный текст", "●"),
    ("formula", "Формула в строке", "ƒ"),
    ("display", "Формула по центру", "∑"),
    ("task", "Задача", "☑"),
    ("tip", "Совет", "!"),
    ("bullet", "Список", "•"),
    ("link", "Ссылка", "↗"),
];
const NOTE: &[(&str, &str, &str)] = &[
    ("refs", "Обратные ссылки", "↩"),
    ("templates", "Шаблоны", "Т"),
    ("tags", "Теги", "#"),
    ("papers", "Статьи", "§"),
    ("source", "Источник", "↗"),
    ("icons", "Значки", "★"),
    ("bars", "Панели", "≡"),
];

pub(super) fn source(t: &TabManager) -> Option<String> {
    t.shown_note()?.markdown.as_ref()?.paper_key()
}
fn folder_key(t: &TabManager) -> Option<String> {
    t.shown_note()?
        .markdown
        .as_ref()?
        .file
        .path
        .as_ref()?
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
}
fn key(t: &TabManager, i: i32) -> Result<String, String> {
    match i {
        0 => Ok("edit".into()),
        1 => Ok("default".into()),
        2 => Ok("article".into()),
        _ => folder_key(t).ok_or("Откройте сохранённую заметку в нужной папке".into()),
    }
}
fn order(k: &str, article: bool) -> Vec<String> {
    library::desk(|data| {
        if k == "edit" {
            return data
                .format
                .clone()
                .unwrap_or_else(|| EDIT.iter().map(|e| e.0.into()).collect());
        }
        let base = if article { "article" } else { "default" };
        data.bars
            .get(k)
            .or_else(|| data.bars.get(base))
            .cloned()
            .unwrap_or_else(|| {
                let defaults: &[&str] = if article {
                    &["source", "refs", "templates", "papers"]
                } else {
                    &["refs", "templates", "tags"]
                };
                defaults.iter().map(|s| s.to_string()).collect()
            })
    })
}
pub(super) fn rows(t: &TabManager, i: i32, config: bool) -> Result<Vec<DeskRow>, String> {
    let k = key(t, i)?;
    let article = i == 2 || i == 3 && source(t).is_some();
    let mut keys = order(&k, article);
    let count = keys.len();
    let defs = if i == 0 { EDIT } else { NOTE };
    if config {
        for (cmd, _, _) in defs {
            if !keys.iter().any(|v| v == cmd) {
                keys.push(cmd.to_string());
            }
        }
    }
    let mut result = vec![];
    for (pos, cmd) in keys.iter().enumerate() {
        let Some(&(_, name, mark)) = defs.iter().find(|d| d.0 == cmd) else {
            continue;
        };
        let on = pos < count;
        if !config && cmd == "source" && !article {
            continue;
        }
        let mut r = row(
            cmd,
            name,
            if on {
                format!("Позиция {}", pos + 1)
            } else {
                "Скрыто".into()
            },
            mark,
            [
                if on {
                    "Скрыть"
                } else {
                    "Показать"
                },
                if on && pos > 0 { "↑" } else { "" },
                if pos + 1 < count { "↓" } else { "" },
            ],
        );
        r.enabled = if config {
            on
        } else {
            matches!(
                cmd.as_str(),
                "bold" | "italic" | "code" | "strike" | "green" | "blue" | "red" | "link"
            )
        };
        r.shade = match cmd.as_str() {
            "green" => 0,
            "blue" => 1,
            "red" => 2,
            _ => -1,
        };
        result.push(r);
    }
    Ok(result)
}
pub(super) fn change(t: &TabManager, i: i32, op: &str, cmd: &str) -> Result<(), String> {
    let k = key(t, i)?;
    let mut list = order(&k, i == 2 || i == 3 && source(t).is_some());
    if let Some(pos) = list.iter().position(|v| v == cmd) {
        match op {
            "primary" => {
                list.remove(pos);
            }
            "secondary" if pos > 0 => list.swap(pos, pos - 1),
            "extra" if pos + 1 < list.len() => list.swap(pos, pos + 1),
            _ => {}
        }
    } else if op == "primary" {
        list.push(cmd.into());
    }
    library::edit_desk(|d| {
        if i == 0 {
            d.format = (op != "reset").then_some(list);
        } else if op == "reset" {
            d.bars.remove(&k);
        } else {
            d.bars.insert(k, list);
        }
    })
}
pub(crate) fn sync_tools(ui: &AppWindow, t: &TabManager) {
    folder::activate(ui, t);
    let d = ui.global::<Desk>();
    let book = t.active().is_some_and(|s| s.markdown.is_none());
    let note = t.shown_note();
    let n = note.and_then(|s| s.markdown.as_ref());
    let side = note.filter(|_| book);
    ui.set_side_title(side.map_or_else(Default::default, |s| file_name(&s.path).into()));
    if side.is_none() {
        ui.set_side_focused(false);
    }
    if book {
        ui.set_md_token(n.map_or_else(Default::default, |n| n.view.token.clone()));
        ui.set_md_editing(n.is_some_and(|n| n.view.editing));
        if let Some(s) = side {
            ui.set_side_zoom(s.zoom_percent);
        }
    }
    d.set_has_note(n.is_some_and(|n| n.view.editing && !n.view.source));
    d.set_has_book(book);
    if n.is_none() {
        return;
    }
    let i = if folder_key(t).is_some_and(|k| library::desk(|v| v.bars.contains_key(&k))) {
        3
    } else if source(t).is_some() {
        2
    } else {
        1
    };
    let tools = rows(t, i, false).unwrap_or_default();
    if d.get_tools().iter().ne(tools.iter().cloned()) {
        d.set_tools(ModelRc::new(VecModel::from(tools)));
    }
    let edits = rows(t, 0, false).unwrap_or_default();
    if d.get_formatting().iter().ne(edits.iter().cloned()) {
        d.set_formatting(ModelRc::new(VecModel::from(edits)));
    }
}
