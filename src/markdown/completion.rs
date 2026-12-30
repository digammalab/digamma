//! File-name completion for saved notes. Index only names, never note contents.
use super::*;
use std::sync::mpsc::{self, Receiver};

#[derive(Default)]
pub(super) struct Completion {
    language: Option<std::ops::Range<usize>>,
    job: Option<Receiver<Vec<Candidate>>>,
    names: Vec<Candidate>,
    expires: Option<Instant>,
    request: Option<Request>,
}

struct Candidate {
    path: String,
    key: String,
}

struct Request {
    prefix: String,
    range: std::ops::Range<usize>,
    close: bool,
    caret: i32,
}

fn request(raw: &str, caret: i32, selected: bool) -> Option<Request> {
    let pos = usize::try_from(caret).ok()?;
    let before = raw.get(..pos)?;
    let start = before.rfind("[[")?;
    let prefix = &before[start + 2..];
    if prefix.contains(['[', ']', '|', '#', '\n']) || prefix.len() > 512 {
        return None;
    }
    let left = &before[..start];
    if left.chars().rev().take_while(|c| *c == '\\').count() % 2 == 1 {
        return None;
    }
    // Suppress completion in both complete and still-open inline code spans.
    let mut fence = 0;
    for run in left.split(|c| c != '\u{60}').filter(|s| !s.is_empty()) {
        if fence == 0 {
            fence = run.len()
        } else if fence == run.len() {
            fence = 0
        }
    }
    if fence != 0 {
        return None;
    }
    let tail = &raw[pos..];
    let closing = tail.find("]]").filter(|&i| !tail[..i].contains('['));
    let end = if let Some(close) = closing {
        pos + tail[..close].find(['|', '#']).unwrap_or(close)
    } else {
        pos
    };
    Some(Request {
        prefix: if selected {
            String::new()
        } else {
            prefix.to_lowercase().replace('\\', "/")
        },
        range: start + 2..end,
        close: closing.is_none(),
        caret,
    })
}

fn scan(base: &Path, root: &Path) -> Vec<Candidate> {
    let mut results = Vec::new();
    folder::visit(root, |path| {
        if path == base {
            return true;
        }
        let Some(mut relative) = folder::relative(base, &path) else {
            return true;
        };
        if relative.extension().is_some_and(|ext| ext == "md")
            && !supported(&relative.with_extension(""))
        {
            relative.set_extension("");
        }
        let path = relative.to_string_lossy().replace('\\', "/");
        if !path.contains(['#', '[', ']', '|', '\n', '\r']) {
            results.push(Candidate {
                key: path.to_lowercase(),
                path,
            });
        }
        true
    });
    results.sort_unstable_by(|a, b| a.key.cmp(&b.key).then(a.path.cmp(&b.path)));
    results
}

impl State {
    pub(super) fn dismiss(&mut self) {
        self.completion.language = None;
        if self.completion.request.take().is_some() || !self.view.hint.is_empty() {
            self.view.choices = Default::default();
            self.view.hint = Default::default();
            self.view.choice = 0;
        }
    }
    pub(super) fn suggest_language(&mut self, show_all: bool) -> bool {
        let Some(block) = self.view.blocks.row_data(self.view.row as usize) else {
            return false;
        };
        if self.view.marked
            || block.table
            || (block.code && !block.code_head)
            || (!block.code
                && !block.raw.trim_start().starts_with("```")
                && !block.raw.trim_start().starts_with("~~~"))
        {
            return false;
        }
        let Some(range) = code::fence_label(&block.raw) else {
            return false;
        };
        if range.end != self.view.caret as usize || (!show_all && range.is_empty()) {
            return false;
        }
        let prefix = if show_all {
            ""
        } else {
            &block.raw[range.clone()]
        };
        let items = syntax::suggestions(prefix);
        if items.is_empty() {
            return false;
        }
        self.completion.language = Some(range);
        self.view.hint = "Язык кода   ·   ↑ ↓   Tab   Esc".into();
        self.view.choices = ModelRc::new(VecModel::from(items));
        self.view.choice = if show_all { -1 } else { 0 };
        true
    }
    pub(super) fn suggest(&mut self, selected: bool) {
        self.dismiss();
        if !selected && self.suggest_language(false) {
            return;
        }
        let Some(block) = self.view.blocks.row_data(self.view.row as usize) else {
            return;
        };
        if block.code || block.covered || self.view.marked {
            return;
        }
        let Some(cell) = block.cells.row_data(self.view.col as usize) else {
            return;
        };
        let Some(req) = request(&cell.raw, self.view.caret, selected) else {
            return;
        };
        let Some(base) = self.file.path.clone() else {
            self.view.hint = "Сохраните заметку для подсказок".into();
            return;
        };
        let state = &mut self.completion;
        state.request = Some(req);
        if state.job.is_none() && state.expires.is_none_or(|t| t <= Instant::now()) {
            let root = folder::note_root(&base);
            let (tx, rx) = mpsc::channel();
            if std::thread::Builder::new()
                .name("md-names".into())
                .spawn(move || {
                    let _ = tx.send(scan(&base, &root));
                })
                .is_ok()
            {
                state.job = Some(rx);
            }
        }
        self.filter_names();
    }
    fn filter_names(&mut self) {
        let Some(req) = &self.completion.request else {
            return;
        };
        let mut groups: [Vec<slint::SharedString>; 4] = Default::default();
        for entry in &self.completion.names {
            let name = entry.key.rsplit('/').next().unwrap();
            let group = if name == req.prefix || entry.key == req.prefix {
                0
            } else if name.starts_with(&req.prefix) {
                1
            } else if entry.key.starts_with(&req.prefix) {
                2
            } else if entry.key.contains(&req.prefix) {
                3
            } else {
                continue;
            };
            if groups[group].len() < 6 {
                groups[group].push(entry.path.as_str().into())
            }
        }
        let items: Vec<_> = groups.into_iter().flatten().take(6).collect();
        self.view.hint = if !items.is_empty() {
            "Заметки   ·   ↑ ↓   Enter   Esc"
        } else if self.completion.job.is_some() {
            "Поиск заметок…"
        } else {
            "Нет подходящих заметок"
        }
        .into();
        self.view.choices = ModelRc::new(VecModel::from(items));
        self.view.choice = 0;
    }
    pub(super) fn poll_names(&mut self, ui: &AppWindow) {
        let Some(job) = &self.completion.job else {
            return;
        };
        let names = match job.try_recv() {
            Ok(names) => names,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(_) => Vec::new(),
        };
        self.completion.job = None;
        self.completion.expires = Some(Instant::now() + Duration::from_secs(30));
        self.completion.names = names;
        if self.completion.request.is_some() {
            self.filter_names();
            self.sync(ui);
        }
    }
    pub(super) fn choose(&mut self, cmd: &str, index: i32) {
        let count = self.view.choices.row_count() as i32;
        if count == 0 {
            self.dismiss();
            return;
        }
        if cmd == "hint-up" || cmd == "hint-down" {
            self.view.choice = if self.view.choice < 0 && cmd == "hint-up" {
                count - 1
            } else {
                (self.view.choice + if cmd == "hint-up" { -1 } else { 1 }).rem_euclid(count)
            };
            return;
        }
        let selected = if cmd == "pick" {
            index
        } else {
            self.view.choice.max(0)
        };
        let Some(name) = self.view.choices.row_data(selected as usize) else {
            return;
        };
        if let Some(range) = self.completion.language.take() {
            let row = self.view.row;
            self.dismiss();
            if let Some(b) = self.view.blocks.row_data(row as usize)
                && code::fence_label(&b.raw).as_ref() == Some(&range)
                && range.end == self.view.caret as usize
            {
                let offset = self.starts[row as usize];
                self.splice(offset + range.start..offset + range.end, &name);
                self.focus(row, 0, (range.start + name.len()) as i32);
            }
            return;
        }
        let Some(req) = self.completion.request.as_ref() else {
            return;
        };
        let (row, col) = (self.view.row, self.view.col);
        let Some(cell) = self
            .view
            .blocks
            .row_data(row as usize)
            .and_then(|b| b.cells.row_data(col as usize))
        else {
            return;
        };
        if self.view.caret != req.caret || cell.raw.get(req.range.clone()).is_none() {
            self.dismiss();
            return;
        }
        let mut value = cell.raw.to_string();
        let inserted = format!("{}{}", name, if req.close { "]]" } else { "" });
        value.replace_range(req.range.clone(), &inserted);
        let mut end = req.range.start + inserted.len();
        if value[end..].starts_with("]]") {
            end += 2
        }
        self.dismiss();
        self.action("edit", row, col, &value, end as i32, end as i32);
        self.focus(row, col, end as i32);
    }
}

pub(crate) fn close_popup(ui: &AppWindow) -> bool {
    let token = ui.get_md_token();
    if ui
        .get_md_tabs()
        .iter()
        .any(|t| t.token == token && !t.hint.is_empty())
    {
        ui.invoke_md_action(token, "dismiss".into(), 0, 0, "".into(), 0, 0);
        return true;
    }
    false
}
