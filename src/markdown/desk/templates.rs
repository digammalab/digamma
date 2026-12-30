use super::*;

pub(super) fn expand(
    body: &str,
    title: &str,
    selection: &str,
    paper: Option<&library::Paper>,
    card: &str,
) -> (String, usize) {
    let mut out = String::new();
    let mut caret = None;
    let mut tail = body;
    while let Some((before, rest)) = tail.split_once("{{") {
        out.push_str(before);
        let Some((key, remaining)) = rest.split_once("}}") else {
            out.push_str("{{");
            out.push_str(rest);
            tail = "";
            break;
        };
        // A short template can repeat a multi-megabyte selection many times.
        // Never build more than one over-limit substitution.
        if out.len() > 4 * 1024 * 1024 {
            return (out, 0);
        }
        match key.trim() {
            "title" => out.push_str(title),
            "date" => out.push_str(&date()),
            "selection" => out.push_str(selection),
            "cursor" => {
                caret.get_or_insert(out.len());
            }
            "author" => out.push_str(paper.map_or("", |p| &p.author)),
            "year" => out.push_str(paper.map_or("", |p| &p.year)),
            "doi" => out.push_str(paper.map_or("", |p| &p.doi)),
            "mdtt" => out.push_str(card),
            _ => {
                out.push_str("{{");
                out.push_str(key);
                out.push_str("}}");
            }
        }
        tail = remaining;
    }
    out.push_str(tail);
    let at = caret.unwrap_or(out.len());
    (out, at)
}

fn date() -> String {
    #[cfg(windows)]
    if let Ok(cal) = windows::Globalization::Calendar::new()
        && let (Ok(y), Ok(m), Ok(d)) = (cal.Year(), cal.Month(), cal.Day())
    {
        return format!("{y:04}-{m:02}-{d:02}");
    }
    let mut days = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        / 86400;
    let mut year = 1970;
    loop {
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        for (m, len) in [
            31,
            if leap { 29 } else { 28 },
            31,
            30,
            31,
            30,
            31,
            31,
            30,
            31,
            30,
            31,
        ]
        .into_iter()
        .enumerate()
        {
            if days < len {
                return format!("{year:04}-{:02}-{:02}", m + 1, days + 1);
            }
            days -= len;
        }
        year += 1;
    }
}

pub(super) const ARTICLE: &str = "# {{title}}\n\nАвторы: {{author}}\nГод: {{year}}\nDOI: {{doi}}\n\n## Выводы\n{{cursor}}\n\n## Цитаты\n{{selection}}";

pub(super) const BUILTINS: &[(&str, &str)] = &[
    ("Дневник", "## {{date}}\n\n{{cursor}}\n\n- [ ] "),
    (
        "Конспект",
        "# {{title}}\n\n## Основная мысль\n{{cursor}}\n\n## Цитаты\n{{selection}}\n\n## Вопросы\n- [ ] ",
    ),
    ("Статья", ARTICLE),
    ("Совет", "> [!tip] Совет\n> {{selection}}{{cursor}}"),
    ("МДТТ · таблица", mdtt::TABLE),
    ("МДТТ · список", mdtt::LIST),
];

impl State {
    pub(in crate::markdown) fn add_fragment(&mut self, cmd: &str, body: &str, a: i32, p: i32) {
        if self.render_at.is_some() {
            self.render();
        }
        let row = self.view.row.max(0) as usize;
        let Some(block) = self.view.blocks.row_data(row) else {
            return;
        };
        if cmd != "append" && (block.table || self.view.source) {
            self.view.status = "Для вставки выберите обычную строку в Live Preview".into();
            return;
        }
        let range = if cmd == "append" {
            self.text.len()..self.text.len()
        } else if self.view.marked {
            let lo = self.view.origin.min(self.view.tip) as usize;
            let hi = self.view.origin.max(self.view.tip) as usize;
            self.starts[lo] + self.view.first_byte.max(0) as usize
                ..self.starts[hi] + self.view.last_byte.max(0) as usize
        } else {
            let at = |n: i32| {
                self.starts[row]
                    + block
                        .raw
                        .floor_char_boundary((n.max(0) as usize).min(block.raw.len()))
            };
            at(a.min(p))..at(a.max(p))
        };
        let Some(selection) = self.text.get(range.clone()) else {
            return;
        };
        let name = self
            .file
            .path
            .as_ref()
            .and_then(|path| path.file_stem()?.to_str())
            .unwrap_or("Новая заметка");
        let key = self.paper_key();
        let meta = key
            .as_ref()
            .and_then(|k| library::desk(|d| d.papers.get(k).cloned()));
        let title = meta.as_ref().map_or(name, |v| v.title.as_str());
        let (mut value, mut caret) = match cmd {
            "append" => {
                let text = if self.text.is_empty() {
                    body.to_owned()
                } else {
                    format!("\n\n{body}")
                };
                let n = text.len();
                (text, n)
            }
            "formula" => (format!("${}$", selection), selection.len() + 1),
            "display" => (format!("$${}$$", selection), selection.len() + 2),
            "task" | "tip" | "bullet" => {
                let prefix = match cmd {
                    "task" => "- [ ] ",
                    "tip" => "> [!tip] Совет\n> ",
                    _ => "- ",
                };
                let mut s = prefix.to_owned();
                let next = if cmd == "tip" { "> " } else { prefix };
                s.push_str(&selection.replace('\n', &format!("\n{next}")));
                let n = s.len();
                (s, n)
            }
            _ => {
                let card = if body.contains("{{mdtt}}") {
                    mdtt::header(
                        title,
                        meta.as_ref(),
                        key.as_deref().map(Path::new),
                        self.file.path.as_deref(),
                        range.start == 0 && range.end == self.text.len(),
                    )
                } else {
                    String::new()
                };
                expand(body, title, selection, meta.as_ref(), &card)
            }
        };
        if matches!(cmd, "task" | "tip" | "bullet" | "display")
            || (cmd == "template" && body.starts_with("{{mdtt}}"))
        {
            if range.start > 0 && !self.text[..range.start].ends_with('\n') {
                value.insert(0, '\n');
                caret += 1;
            }
            if range.end < self.text.len() && !self.text[range.end..].starts_with('\n') {
                value.push('\n');
            }
        }
        if self.text.len() - range.len() + value.len() > 4 * 1024 * 1024 {
            self.view.status = "Вставка превышает лимит заметки 4 МиБ".into();
            return;
        }
        let pos = range.start + caret;
        self.splice(range, &value);
        let dest = self.starts.partition_point(|&v| v <= pos).saturating_sub(1);
        self.focus(dest as i32, 0, (pos - self.starts[dest]) as i32);
    }
}
