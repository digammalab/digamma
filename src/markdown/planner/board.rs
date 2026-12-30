//! The board is an index over a draft. All edits return a new Markdown
//! string. Neither the file nor the note's undo stack is touched here.
use super::{PlanCard, PlanLane, State};
use crate::markdown::{NOTE_LIMIT, links, supported};
use pulldown_cmark::{Event, LinkType, Options, Parser, Tag};
use slint::SharedString;
use std::path::Path;

pub(super) struct Board {
    pub lanes: Vec<PlanLane>,
    pub cards: Vec<PlanCard>,
    source: SharedString,
    layout: Layout,
}

struct Heading {
    row: usize,
    after: usize,
    level: usize,
    title: std::ops::Range<usize>,
    multiline: bool,
}

struct Item {
    row: usize,
    after: usize,
    // Number of real column headings before this item. This stays stable
    // even when moving the final card out of a virtual first lane.
    section: usize,
    body: usize,
    check: Option<usize>,
    movable: bool,
}

struct Layout {
    headings: Vec<Heading>,
    items: Vec<Item>,
    level: usize,
    leading: bool,
}

fn options() -> Options {
    Options::ENABLE_TABLES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_MATH
        | Options::ENABLE_WIKILINKS
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS
}

fn heading(raw: &str, row: usize, after: usize, level: usize) -> Heading {
    let line = raw.trim_start();
    let marks = line.bytes().take_while(|&b| b == b'#').count();
    let atx = marks == level && (line.len() == marks || line[marks..].starts_with([' ', '\t']));
    let body = if atx {
        line[marks..].trim_start()
    } else {
        line
    };
    let start = raw.len() - body.len();
    let mut title = body.trim_end();
    if atx {
        let bare = title.trim_end_matches('#');
        if bare.is_empty() || bare.ends_with([' ', '\t']) {
            title = bare.trim_end();
        }
    }
    Heading {
        row,
        after,
        level,
        title: start..start + title.len(),
        multiline: !atx && after > row + 2,
    }
}

fn indent_at(line: &str, column: usize) -> usize {
    line.bytes()
        .take_while(|&b| matches!(b, b' ' | b'\t'))
        .fold(column, |pos, b| {
            if b == b'\t' {
                pos + 4 - pos % 4
            } else {
                pos + 1
            }
        })
}

fn item(lines: &[&str], row: usize, end: usize) -> Option<Item> {
    let raw = lines[row];
    let start = raw.trim_start_matches([' ', '\t']);
    let digits = start.bytes().take_while(u8::is_ascii_digit).count();
    match (digits, start.as_bytes().get(digits)?) {
        (0, b'-' | b'+' | b'*') | (1..=9, b'.' | b')') => {}
        _ => return None,
    }
    let rest = &start[digits + 1..];
    let marker_end = indent_at(raw, 0) + digits + 1;
    let indent = indent_at(rest, marker_end);
    // Five or more spaces after the marker introduce indented code.
    if !(1..=4).contains(&(indent - marker_end)) {
        return None;
    }
    let mut text = rest.trim_start_matches([' ', '\t']);
    let check = match text.as_bytes() {
        [b'[', b'x' | b'X' | b' ', b']', tail @ ..]
            if tail.is_empty() || matches!(tail[0], b' ' | b'\t') =>
        {
            let index = raw.len() - text.len() + 1;
            text = text[3..].trim_start_matches([' ', '\t']);
            Some(index)
        }
        _ if digits != 0
            || text.is_empty()
            || text.starts_with(['>', '<'])
            || text.starts_with("```")
            || text.starts_with("~~~") =>
        {
            return None;
        }
        _ => None,
    };

    // CommonMark admits unindented "lazy" continuations. Keep neighbouring
    // prose in the source lane. Never split a subtree across such a boundary.
    let mut after = row + 1;
    let mut lazy = false;
    let mut movable = true;
    for (i, line) in lines.iter().enumerate().take(end).skip(row + 1) {
        if line.trim().is_empty() {
            continue;
        }
        if indent_at(line, 0) < indent {
            lazy = true;
        } else if lazy {
            movable = false;
        } else {
            after = i + 1;
        }
    }
    Some(Item {
        row,
        after,
        section: 0,
        body: raw.len() - text.len(),
        check,
        movable,
    })
}

impl Layout {
    fn parse(source: &str, lines: &[&str]) -> Self {
        let starts = crate::markdown::line_starts(source);
        let mut headings = vec![];
        let mut items = vec![];
        let mut skip = 0;
        for (event, span) in Parser::new_ext(source, options()).into_offset_iter() {
            if span.start < skip {
                continue;
            }
            let Event::Start(tag) = event else { continue };
            if matches!(
                tag,
                Tag::BlockQuote(_)
                    | Tag::Table(_)
                    | Tag::CodeBlock(_)
                    | Tag::MetadataBlock(_)
                    | Tag::HtmlBlock
            ) {
                skip = span.end;
                continue;
            }
            if !matches!(tag, Tag::Heading { .. } | Tag::Item) {
                continue;
            }
            // Parent spans include every nested item, inline heading and code
            // block. Only the outer list item is a draggable unit.
            skip = span.end;
            let row = starts
                .partition_point(|&i| i <= span.start)
                .saturating_sub(1);
            let Some(raw) = lines.get(row) else { continue };
            let after = starts
                .partition_point(|&i| i < span.end)
                .min(lines.len())
                .max(row + 1);
            match tag {
                Tag::Heading { level, .. } if level as usize <= 2 => {
                    headings.push(heading(raw, row, after, level as usize));
                }
                Tag::Item => {
                    if let Some(card) = item(lines, row, after) {
                        items.push(card);
                    }
                }
                _ => {}
            }
        }
        let level = if headings.iter().any(|h| h.level == 2) || headings.is_empty() {
            2
        } else {
            1
        };
        headings.retain(|h| h.level == level);
        for item in &mut items {
            item.section = headings.partition_point(|h| h.row < item.row);
        }
        let leading = headings.is_empty() || items.first().is_some_and(|item| item.section == 0);
        Self {
            headings,
            items,
            level,
            leading,
        }
    }
}

fn is_stamp(s: &str) -> bool {
    s.len() == 10
        && s.bytes().enumerate().all(|(i, b)| {
            if i == 4 || i == 7 {
                b == b'-'
            } else {
                b.is_ascii_digit()
            }
        })
}

// Only distinct, whitespace-separated suffixes are metadata. Leave prose,
// inline code, malformed tags and earlier occurrences byte-for-byte intact.
fn split_dates(body: &str) -> (&str, &str, &str) {
    let mut raw = body.trim_end();
    let (mut start, mut end) = ("", "");
    for _ in 0..2 {
        let at = raw
            .rfind(char::is_whitespace)
            .map_or(0, |i| i + raw[i..].chars().next().unwrap().len_utf8());
        let Some(token) = raw[at..].strip_suffix(')') else {
            break;
        };
        if let Some(s) = token
            .strip_prefix("@start(")
            .filter(|s| is_stamp(s) && start.is_empty())
        {
            start = s;
        } else if let Some(s) = token
            .strip_prefix("@due(")
            .filter(|s| is_stamp(s) && end.is_empty())
        {
            end = s;
        } else {
            break;
        }
        raw = raw[..at].trim_end();
    }
    (raw, start, end)
}

fn note_link(dest: &str, wiki: bool) -> bool {
    let name = dest.split('#').next().unwrap_or_default();
    let Ok(path) = links::decoded(name) else {
        return false;
    };
    let path = Path::new(&path);
    links::file_link(dest)
        && !dest.starts_with("digamma-book:")
        && (supported(path) || (wiki && path.extension().is_none()))
}

fn label(raw: &str) -> (String, String) {
    if !raw.contains(['*', '[', '_', '~', '<', '&', '\\', '`', '$']) {
        return (raw.to_owned(), String::new());
    }
    let mut title = String::new();
    let mut link = String::new();
    for ev in Parser::new_ext(raw, options()) {
        match ev {
            Event::Text(s) | Event::Code(s) | Event::InlineMath(s) | Event::DisplayMath(s) => {
                title.push_str(&s)
            }
            Event::Start(Tag::Link {
                dest_url,
                link_type,
                ..
            }) if link.is_empty() => {
                let wiki = matches!(link_type, LinkType::WikiLink { .. });
                // Wiki destinations are literal filenames. The common link
                // handler percent-decodes them once, just as in backlinks.
                let url = if wiki {
                    dest_url.replace('%', "%25").replace("\\|", "|")
                } else {
                    dest_url.to_string()
                };
                if note_link(&url, wiki) {
                    link = url;
                }
            }
            Event::SoftBreak | Event::HardBreak => title.push(' '),
            _ => {}
        }
    }
    if title.trim().is_empty() {
        title = raw.to_owned();
    }
    (title, link)
}

fn single(value: &str) -> Result<&str, String> {
    if value.contains(['\n', '\r', '\0']) {
        return Err("Используйте одну строку. Подробности можно добавить в тексте заметки.".into());
    }
    Ok(value.trim())
}

fn finish(lines: &[&str], newline: bool) -> Result<String, String> {
    let mut out = lines.join("\n");
    if newline {
        out.push('\n');
    }
    if out.len() > NOTE_LIMIT {
        return Err("Заметка больше 4 МиБ.".into());
    }
    Ok(out)
}

impl Board {
    pub fn can_start(&self) -> bool {
        self.cards.is_empty()
            && (self.layout.headings.is_empty()
                || (self.layout.level == 1 && self.layout.headings.len() == 1))
    }

    pub fn template(&self) -> Result<String, String> {
        let mut out = self.source.to_string();
        if out.is_empty() {
            out.push_str("# Мои задачи");
        }
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("\n## В планах\n\n## В работе\n\n## Готово\n");
        let lines: Vec<_> = out.split_terminator('\n').collect();
        if !self.can_start() || Layout::parse(&out, &lines).headings.len() != 3 {
            return Err("Не удалось добавить колонки. Проверьте незакрытые блоки Markdown.".into());
        }
        Ok(out)
    }

    pub fn read(n: &State) -> Self {
        let source = n.text.clone();
        let lines: Vec<_> = source.split_terminator('\n').collect();
        let layout = Layout::parse(&source, &lines);
        let mut lanes = vec![];
        if layout.leading {
            lanes.push(PlanLane {
                row: -1,
                title: "Задачи".into(),
                ..Default::default()
            });
        }
        for h in &layout.headings {
            let raw = &lines[h.row][h.title.clone()];
            let title = if h.multiline {
                lines[h.row..h.after - 1].join(" ")
            } else {
                raw.to_owned()
            };
            let (name, _) = label(&title);
            lanes.push(PlanLane {
                id: lanes.len() as i32,
                row: h.row as i32,
                title: if name.is_empty() {
                    "Без названия".into()
                } else {
                    name.into()
                },
                ..Default::default()
            });
        }
        // The planner fills lane.cards after computing schedule fields.
        let mut cards = Vec::with_capacity(layout.items.len());
        for item in &layout.items {
            let line = lines[item.row];
            let column = item.section + usize::from(layout.leading) - 1;
            let (raw, start, end) = split_dates(&line[item.body..]);
            let (title, link) = label(raw);
            let done = item.check.is_some_and(|p| line.as_bytes()[p] != b' ');
            let card = PlanCard {
                row: item.row as i32,
                column: column as i32,
                done,
                title: if title.is_empty() {
                    "Без названия".into()
                } else {
                    title.into()
                },
                raw: raw.into(),
                link: link.into(),
                start: start.into(),
                end: end.into(),
                movable: item.movable,
                ..Default::default()
            };
            lanes[column].done += i32::from(done);
            cards.push(card);
        }
        Self {
            lanes,
            cards,
            source,
            layout,
        }
    }

    fn check(&self, n: &State) -> Result<(), String> {
        if self.source != n.text {
            return Err("Текст изменился. Откройте доску заново.".into());
        }
        Ok(())
    }

    fn index(&self, row: i32) -> Result<usize, String> {
        self.cards
            .binary_search_by_key(&row, |c| c.row)
            .map_err(|_| "Карточка не найдена.".into())
    }

    pub fn lane(&self, n: &State, row: i32, title: &str) -> Result<String, String> {
        self.check(n)?;
        let title = single(title)?;
        if title.trim_matches('#').trim().is_empty() {
            return Err("Введите название столбца.".into());
        }
        let mut lines: Vec<_> = self.source.split_terminator('\n').collect();
        let mut added = 0;
        let new;
        let initial;
        if row == -1 {
            let marks = "#".repeat(self.layout.level);
            if self.layout.headings.is_empty()
                && let Some(first) = self.layout.items.first()
            {
                initial = format!("{marks} {}", self.lanes[0].title);
                lines.insert(first.row, &initial);
                if first.row > 0 && !lines[first.row - 1].trim().is_empty() {
                    lines.insert(first.row, "");
                }
                added += 1;
            }
            new = format!("{marks} {title}");
            if lines.last().is_some_and(|s| !s.trim().is_empty()) {
                lines.push("");
            }
            lines.push(&new);
            added += 1;
        } else {
            let h = self
                .layout
                .headings
                .iter()
                .find(|h| h.row as i32 == row)
                .ok_or("Столбец не найден.")?;
            if h.multiline {
                return Err("Измените многострочный заголовок в тексте заметки.".into());
            }
            let old = lines[h.row];
            if label(&old[h.title.clone()]).0 == title {
                return Ok(self.source.to_string());
            }
            let prefix = &old[..h.title.start];
            let suffix = &old[h.title.end..];
            let space = if prefix.ends_with('#') { " " } else { "" };
            let gap = if suffix.starts_with('#') { " " } else { "" };
            new = format!("{prefix}{space}{title}{gap}{suffix}");
            lines[h.row] = &new;
        }
        let out = finish(&lines, self.source.ends_with('\n'))?;
        let layout = Layout::parse(&out, &lines);
        let shift = usize::from(added == 2);
        if layout.headings.len() != self.layout.headings.len() + added
            || layout.level != self.layout.level
            || layout
                .items
                .iter()
                .map(|i| (i.section, i.after - i.row))
                .ne(self
                    .layout
                    .items
                    .iter()
                    .map(|i| (i.section + shift, i.after - i.row)))
        {
            return Err(
                "Столбец нарушит разметку заметки. Проверьте незакрытые блоки и заголовки.".into(),
            );
        }
        Ok(out)
    }

    pub fn moved(&self, n: &State, row: i32, column: i32, before: i32) -> Result<String, String> {
        self.check(n)?;
        let from = self.index(row)?;
        self.transfer(Some(from), column, before, None)
    }

    pub fn remove(&self, n: &State, row: i32) -> Result<String, String> {
        self.check(n)?;
        let index = self.index(row)?;
        let item = &self.layout.items[index];
        if !item.movable || item.after != item.row + 1 {
            return Err("У задачи есть вложенные строки. Удалите нужные пункты в тексте.".into());
        }
        let mut lines: Vec<_> = self.source.split_terminator('\n').collect();
        lines.remove(item.row);
        let mut expected = self.shape();
        expected.remove(index);
        self.validated(&lines, Some(expected))
    }

    pub fn save(
        &self,
        n: &State,
        row: i32,
        column: i32,
        raw: &str,
        done: bool,
        (start, end): (&str, &str),
    ) -> Result<String, String> {
        self.check(n)?;
        let raw = single(raw)?;
        if [start, end].iter().any(|d| !d.is_empty() && !is_stamp(d)) {
            return Err("Укажите дату в формате ГГГГ-ММ-ДД.".into());
        }
        let from = if row == -1 {
            None
        } else {
            Some(self.index(row)?)
        };
        if raw.is_empty() && !from.is_some_and(|i| self.cards[i].raw.is_empty()) {
            return Err("Введите текст карточки или ссылку на заметку.".into());
        }
        let mut line;
        let mut trailing = "";
        let mut same_dates = false;
        if let Some(i) = from {
            let item = &self.layout.items[i];
            let card = &self.cards[i];
            let old = self
                .source
                .lines()
                .nth(item.row)
                .ok_or("Карточка не найдена.")?;
            line = old[..item.body].to_owned();
            if let Some(p) = item.check {
                if done != card.done {
                    line.replace_range(p..p + 1, if done { "x" } else { " " });
                }
            } else if done {
                line.push_str("[x] ");
            }
            if !raw.is_empty() && !line.ends_with([' ', '\t']) {
                line.push(' ');
            }
            same_dates = card.start == start && card.end == end;
            trailing = if same_dates {
                &old[item.body + card.raw.len()..]
            } else {
                let body = &old[item.body..];
                &body[body.trim_end().len()..]
            };
        } else {
            line = if done {
                "- [x] ".to_owned()
            } else {
                "- [ ] ".to_owned()
            };
        }
        line.push_str(raw);
        if !raw.is_empty() && trailing.starts_with('@') {
            // A card that consisted solely of a date now has a title.
            line.push(' ');
        }
        if !same_dates {
            for (name, date) in [("start", start), ("due", end)] {
                if !date.is_empty() {
                    if !line.ends_with([' ', '\t']) {
                        line.push(' ');
                    }
                    line.push_str(&format!("@{name}({date})"));
                }
            }
        }
        line.push_str(trailing);
        self.transfer(from, column, -1, Some(&line))
    }

    fn transfer(
        &self,
        from: Option<usize>,
        column: i32,
        before: i32,
        edited: Option<&str>,
    ) -> Result<String, String> {
        let lane = self
            .lanes
            .get(column as usize)
            .ok_or("Столбец не найден.")?;
        let section = column as usize + 1 - usize::from(self.layout.leading);
        let mut target = if before == -1 {
            self.cards.partition_point(|card| card.column <= column)
        } else {
            let i = self.index(before)?;
            if self.cards[i].column != column {
                return Err("Выберите карточку в нужном столбце.".into());
            }
            i
        };
        let mut lines: Vec<_> = self.source.split_terminator('\n').collect();
        let same_lane = from.is_some_and(|i| self.cards[i].column == column);
        // Editing in place must never send a card to the bottom of its lane.
        if let Some(i) = from
            && same_lane
            && (edited.is_some() || target == i || target == i + 1)
        {
            if let Some(text) = edited {
                lines[self.layout.items[i].row] = text;
                return self.validated(&lines, None);
            }
            return Ok(self.source.to_string());
        }
        let last = target
            .checked_sub(1)
            .filter(|&i| self.cards[i].column == column);
        let mut insert = if before != -1 {
            self.layout.items[target].row
        } else if let Some(i) = last {
            let previous = &self.layout.items[i];
            if !previous.movable {
                return Err("Уточните отступы вложенных строк последней карточки.".into());
            }
            previous.after
        } else if lane.row >= 0 {
            self.layout.headings[section - 1].after
        } else {
            lines
                .iter()
                .rposition(|line| !line.trim().is_empty())
                .map_or(0, |i| i + 1)
        };
        let mut block = if let Some(i) = from {
            let original = &self.layout.items[i];
            if !original.movable {
                return Err("Уточните отступы вложенных строк перед переносом.".into());
            }
            if insert >= original.after {
                insert -= original.after - original.row;
            }
            if i < target {
                target -= 1;
            }
            lines
                .drain(original.row..original.after)
                .collect::<Vec<_>>()
        } else {
            vec![""]
        };
        if let Some(line) = edited {
            block[0] = line;
        }
        let count = block.len();
        if last.is_none() && lane.row < 0 && insert > 0 && !lines[insert - 1].trim().is_empty() {
            block.insert(0, "");
        }
        // Break a run before following prose: it must not become the new
        // item's implicit continuation, especially in a previously empty lane.
        if before == -1
            && lines
                .get(insert)
                .is_some_and(|s| !s.trim().is_empty() && !s.trim_start().starts_with('#'))
        {
            block.push("");
        }
        lines.splice(insert..insert, block);
        let mut expected = self.shape();
        if let Some(i) = from {
            expected.remove(i);
        }
        expected.insert(target, (section, count));
        self.validated(&lines, Some(expected))
    }

    fn shape(&self) -> Vec<(usize, usize)> {
        self.layout
            .items
            .iter()
            .map(|item| (item.section, item.after - item.row))
            .collect()
    }

    // Reject edits that would silently swallow an adjacent item, expose a
    // subtask, or turn a heading into part of a list, code block or table.
    fn validated(
        &self,
        lines: &[&str],
        expected: Option<Vec<(usize, usize)>>,
    ) -> Result<String, String> {
        let out = finish(lines, self.source.ends_with('\n'))?;
        let actual = Layout::parse(&out, lines);
        if actual.headings.len() != self.layout.headings.len()
            || actual.level != self.layout.level
            || actual
                .items
                .iter()
                .map(|i| (i.section, i.after - i.row))
                .ne(expected.unwrap_or_else(|| self.shape()))
        {
            return Err(
                "Операция изменит структуру Markdown. Проверьте отступы и границы списка.".into(),
            );
        }
        Ok(out)
    }
}
