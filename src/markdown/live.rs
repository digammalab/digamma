//! Editing operations use UTF-8 byte offsets, just like Slint's TextInput.
use super::*;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Clone)]
pub(super) struct Snapshot {
    text: slint::SharedString,
    row: i32,
    col: i32,
    caret: i32,
}

fn boundary(s: &str, n: i32) -> usize {
    s.floor_char_boundary((n.max(0) as usize).min(s.len()))
}

fn escaped_pipes(text: &str) -> String {
    let mut result = String::new();
    let mut escaped = false;
    for c in text.chars() {
        if c == '|' && !escaped {
            result.push('\\')
        }
        result.push(c);
        escaped = c == '\\' && !escaped;
    }
    result
}

fn next_prefix(raw: &str) -> String {
    let tail = raw.trim_start();
    let indent = &raw[..raw.len() - tail.len()];
    for mark in ["- ", "* ", "+ ", "> "] {
        if let Some(rest) = tail.strip_prefix(mark) {
            let check = if ["[ ] ", "[x] ", "[X] "].iter().any(|p| rest.starts_with(p)) {
                "[ ] "
            } else {
                ""
            };
            return format!("{indent}{mark}{check}");
        }
    }
    if let Some((n, _)) = tail.split_once(". ")
        && let Ok(i) = n.parse::<u32>()
    {
        return format!("{indent}{}. ", i.saturating_add(1));
    }
    indent.into()
}

impl State {
    fn snapshot(&self) -> Snapshot {
        Snapshot {
            text: self.text.clone(),
            row: self.view.row,
            col: self.view.col,
            caret: self.view.caret,
        }
    }
    fn checkpoint(&mut self) {
        self.redo.clear();
        let limit = (8 * 1024 * 1024 / self.text.len().max(1)).clamp(1, 150);
        while self.undo.len() >= limit {
            self.undo.remove(0);
        }
        self.undo.push(self.snapshot());
    }
    fn history(&mut self, undo: bool) {
        let now = self.snapshot();
        let entry = if undo {
            self.undo.pop().inspect(|_| self.redo.push(now))
        } else {
            self.redo.pop().inspect(|_| self.undo.push(now))
        };
        if let Some(old) = entry {
            self.change(old.text);
            self.render();
            self.focus(old.row, old.col, old.caret);
        }
    }
    pub(super) fn focus(&mut self, row: i32, col: i32, caret: i32) {
        self.dismiss();
        self.view.precise = false;
        self.view.marked = false;
        self.view.range_text = Default::default();
        self.view.row = row.clamp(0, self.view.blocks.row_count() as i32 - 1);
        self.unfold(self.view.row as usize);
        let b = self.view.blocks.row_data(self.view.row as usize).unwrap();
        self.view.col = col.clamp(0, b.cells.row_count() as i32 - 1);
        let cell = b.cells.row_data(self.view.col as usize).unwrap();
        self.view.caret = boundary(&cell.raw, caret) as i32;
        self.view.anchor = self.view.caret;
        self.view.serial = self.view.serial.wrapping_add(1);
    }
    pub(super) fn splice(&mut self, range: std::ops::Range<usize>, replacement: &str) {
        if &self.text[range.clone()] == replacement {
            return;
        }
        self.checkpoint();
        let mut s = self.text.to_string();
        s.replace_range(range, replacement);
        self.change(s.into());
        self.render();
    }
    // Refresh just the active line on each key. The debounced full parse reconciles
    // context such as a new fence, a setext heading or a newly completed table.
    fn type_line(&mut self, r: usize, mut b: NoteBlock, value: &str) {
        let old = b.raw.len();
        if b.raw == value {
            return;
        }
        // Ordinary prose cannot open or close a fence, table, math block,
        // HTML block, list, reference definition or setext underline. Never
        // discard a pending reparse from a prior structural edit.
        let prose = |line: &str| {
            line.starts_with(char::is_alphabetic)
                && !line.contains(['|', '$', '\\', '`', '[', ']', '<', '>', '~', '*', '_', '&'])
        };
        let local = self.render_at.is_none()
            && !b.code
            && !b.covered
            && b.science.is_empty()
            && !b.muted
            && !b.divider
            && !b.rule
            && !b.fence
            && b.level == 0
            && prose(&b.raw)
            && prose(value);
        self.checkpoint();
        let start = self.starts[r];
        let mut text = String::with_capacity(self.text.len() - old + value.len());
        text.push_str(&self.text[..start]);
        text.push_str(value);
        text.push_str(&self.text[start + old..]);
        self.change(text.into());
        if local {
            self.render_at = None;
        }
        if old != value.len() {
            for pos in &mut self.starts[r + 1..] {
                *pos = *pos - old + value.len()
            }
        }
        // Keep the text, preview and byte offsets in sync between document parses.
        if !b.code
            && !b.covered
            && b.math_first == 0
            && (value.contains('$') || !b.science.is_empty())
        {
            let (_, mut line) = render::structure(value);
            b.science = std::mem::take(&mut line[0].science);
            b.body = if b.callout > 0 && !b.head && b.science == "inline" {
                callout::strip_quotes(value, b.quotes).into()
            } else {
                std::mem::take(&mut line[0].body)
            };
        }
        b.raw = value.into();
        let cells = b.cells.clone();
        render::refresh(&mut b);
        cells.set_row_data(0, b.cells.row_data(0).unwrap());
        b.cells = cells;
        self.view.blocks.set_row_data(r, b);
    }

    fn table_bounds(&self, row: usize) -> (usize, usize) {
        let mut head = row;
        while head > 0 && !self.view.blocks.row_data(head).unwrap().header {
            head -= 1
        }
        let mut end = head + 2;
        while self
            .view
            .blocks
            .row_data(end)
            .is_some_and(|b| b.table && !b.header)
        {
            end += 1
        }
        (head, end)
    }

    // A single replacement includes the header, GFM alignment row and all
    // body cells. Padding short rows never discards additional source fields.
    fn change_column(&mut self, row: usize, col: usize, cmd: &str) {
        let (head, end) = self.table_bounds(row);
        let count = self.view.blocks.row_data(head).unwrap().cells.row_count();
        if col >= count || end > self.starts.len() {
            return;
        }
        let target = match cmd {
            "move-left" if col > 0 => col - 1,
            "move-right" if col + 1 < count => col + 1,
            "insert-left" => col,
            "insert-right" => col + 1,
            "remove-column" if count > 1 => col.min(count - 2),
            _ => return,
        };
        let mut lines = Vec::with_capacity(end - head);
        for r in head..end {
            let raw = self.line(r as i32);
            let start = render::table_prefix(raw);
            let mut fields: Vec<_> = render::columns(raw)
                .into_iter()
                .map(|range| &raw[range])
                .collect();
            // Always retain outer delimiters, including for a single column.
            // Escaped pipes in links, math and prose stay untouched.
            if fields.len() < count {
                fields.resize(count, "  ");
            }
            match cmd {
                "move-left" | "move-right" => fields.swap(col, target),
                "remove-column" => {
                    fields.remove(col);
                }
                _ => fields.insert(
                    target,
                    if r == head {
                        " Столбец "
                    } else if r == head + 1 {
                        " --- "
                    } else {
                        "  "
                    },
                ),
            }
            lines.push(format!("{}|{}|", &raw[..start], fields.join("|")));
        }
        let stop = self.starts[end - 1] + self.line((end - 1) as i32).len();
        self.splice(self.starts[head]..stop, &lines.join("\n"));
        if cmd.starts_with("insert-") {
            self.focus(head as i32, target as i32, i32::MAX);
            self.view.anchor = 0;
        } else {
            self.focus(row as i32, target as i32, self.view.caret);
        }
    }

    fn extend_table(&mut self, row: usize, column: bool) {
        let (head, end) = self.table_bounds(row);
        let last = end - 1;
        let stop = self.starts[last] + self.view.blocks.row_data(last).unwrap().raw.len();
        if !column {
            // GFM consumes an adjacent nonblank paragraph as a table row.
            // Keep the first blank as the separator and type in the second.
            let blanks = (end..end + 2)
                .take_while(|&i| {
                    self.view
                        .blocks
                        .row_data(i)
                        .is_some_and(|b| b.raw.is_empty())
                })
                .count();
            if blanks < 2 {
                self.splice(stop..stop, &"\n".repeat(2 - blanks));
            }
            self.focus(end as i32 + 1, 0, 0);
            return;
        }
        let count = self.view.blocks.row_data(head).unwrap().cells.row_count();
        let mut rows = Vec::new();
        for r in head..end {
            let block = self.view.blocks.row_data(r).unwrap();
            let raw = block.raw.trim_end();
            let mut line = raw.to_owned();
            if !raw.ends_with('|') || raw.ends_with("\\|") {
                line.push_str(" |")
            }
            let width = render::columns(raw).len();
            line.push_str(&"  |".repeat(count.saturating_sub(width)));
            if r == head {
                line.push_str(" Столбец |")
            } else if r == head + 1 {
                line.push_str(" --- |")
            } else {
                line.push_str("  |")
            }
            rows.push(line);
        }
        self.splice(self.starts[head]..stop, &rows.join("\n"));
        self.focus(head as i32, count as i32, i32::MAX);
        self.view.anchor = 0;
    }

    fn table_move(&mut self, row: usize, col: usize, next: bool, enter: bool) {
        let b = self.view.blocks.row_data(row).unwrap();
        let width = b.cells.row_count();
        if !next {
            if col > 0 {
                self.focus(row as i32, col as i32 - 1, i32::MAX)
            } else if !b.header && row > 0 {
                let target = if self
                    .view
                    .blocks
                    .row_data(row - 1)
                    .is_some_and(|r| r.divider)
                {
                    row.saturating_sub(2)
                } else {
                    row - 1
                };
                self.focus(target as i32, i32::MAX, i32::MAX)
            }
        } else if !enter && col + 1 < width {
            self.focus(row as i32, col as i32 + 1, 0)
        } else {
            let target = row + if b.header { 2 } else { 1 };
            if !self
                .view
                .blocks
                .row_data(target)
                .is_some_and(|b| b.table && !b.header)
            {
                let end = self.starts[target - 1]
                    + self.view.blocks.row_data(target - 1).unwrap().raw.len();
                self.splice(end..end, &format!("\n|{}", "  |".repeat(width)));
            }
            self.focus(target as i32, if enter { col as i32 } else { 0 }, 0)
        }
    }

    fn line(&self, row: i32) -> &str {
        let r = row as usize;
        &self.text[self.starts[r]..self.starts.get(r + 1).map_or(self.text.len(), |i| i - 1)]
    }

    // Both endpoints are byte offsets relative to their own physical line.
    fn span(&mut self, origin: i32, a: i32, tip: i32, p: i32) {
        if self
            .view
            .blocks
            .row_data(origin as usize)
            .is_some_and(|b| b.table)
            || self
                .view
                .blocks
                .row_data(tip as usize)
                .is_some_and(|b| b.table)
        {
            self.mark(origin, tip);
            return;
        }
        let snap = |s: &str, n: i32| {
            let pos = boundary(s, n);
            if pos == s.len() {
                return pos;
            }
            s.grapheme_indices(true)
                .take_while(|(i, _)| *i <= pos)
                .last()
                .map_or(0, |(i, _)| i)
        };
        let a = snap(self.line(origin), a);
        let p = snap(self.line(tip), p);
        if origin == tip {
            self.focus(origin, 0, p as i32);
            self.view.anchor = a as i32;
            return;
        }
        let (first, last) = if origin < tip { (a, p) } else { (p, a) };
        self.mark(origin, tip);
        self.view.precise = true;
        self.view.first_byte = first as i32;
        self.view.last_byte = last as i32;
        self.view.range_text = self.text[self.starts[origin.min(tip) as usize] + first
            ..self.starts[origin.max(tip) as usize] + last]
            .into();
    }

    fn extend(&mut self, cmd: &str, row: i32, anchor: i32, caret: i32) {
        let (origin, a, tip, p) = if self.view.marked {
            let v = &self.view;
            let (a, p) = if v.origin < v.tip {
                (v.first_byte, v.last_byte)
            } else {
                (v.last_byte, v.first_byte)
            };
            (v.origin, a, v.tip, p)
        } else {
            (row, anchor, row, caret)
        };
        let line = self.line(tip);
        let pos = boundary(line, p);
        let last = self.starts.len() as i32 - 1;
        let (next, n) = match cmd {
            "extend-left" if pos > 0 => (
                tip,
                line[..pos].grapheme_indices(true).next_back().unwrap().0,
            ),
            "extend-left" if tip > 0 => (tip - 1, self.line(tip - 1).len()),
            "extend-right" if pos < line.len() => {
                (tip, pos + line[pos..].graphemes(true).next().unwrap().len())
            }
            "extend-right" if tip < last => (tip + 1, 0),
            "extend-up" | "extend-down" => {
                let next = (tip + if cmd == "extend-up" { -1 } else { 1 }).clamp(0, last);
                let dest = self.line(next);
                let column = line[..pos].graphemes(true).count();
                let n = if next == tip {
                    if cmd == "extend-up" { 0 } else { dest.len() }
                } else {
                    dest.grapheme_indices(true)
                        .nth(column)
                        .map_or(dest.len(), |(i, _)| i)
                };
                (next, n)
            }
            _ => return,
        };
        self.span(origin, a, next, n as i32);
    }

    fn mark(&mut self, origin: i32, tip: i32) {
        self.view.precise = false;
        self.view.first_byte = 0;
        self.view.last_byte = self.line(origin.max(tip)).len() as i32;
        let start = self.starts[origin.min(tip) as usize];
        let end = self
            .starts
            .get(origin.max(tip) as usize + 1)
            .map_or(self.text.len(), |n| n - 1);
        self.view.range_text = self.text[start..end].into();
        self.view.origin = origin;
        self.view.tip = tip;
        self.view.row = tip;
        self.view.col = 0;
        self.view.marked = true;
        self.view.serial = self.view.serial.wrapping_add(1);
    }
    pub(super) fn action(
        &mut self,
        cmd: &str,
        row: i32,
        col: i32,
        value: &str,
        anchor: i32,
        caret: i32,
    ) {
        if cmd == "mode" {
            if self.render_at.is_some() {
                self.render();
            }
            self.view.source = !self.view.source;
            self.view.select_all = false;
            self.focus(self.view.row, self.view.col, self.view.caret);
            return;
        }
        if self.view.source {
            return;
        }
        if matches!(
            cmd,
            "template" | "tip" | "task" | "bullet" | "formula" | "display"
        ) {
            self.add_fragment(cmd, value, anchor, caret);
            return;
        }
        if cmd == "math-focus" {
            self.focus(row, col, caret);
            return;
        }
        if cmd == "math-convert" {
            let scope = if self.view.marked {
                let lo = self.view.origin.min(self.view.tip) as usize;
                let hi = self.view.origin.max(self.view.tip) as usize;
                self.starts[lo] + self.view.first_byte as usize
                    ..self.starts[hi] + self.view.last_byte as usize
            } else if anchor != caret {
                let Some(cell) = self
                    .view
                    .blocks
                    .row_data(row as usize)
                    .and_then(|b| b.cells.row_data(col as usize))
                else {
                    return;
                };
                let base = self.starts[row as usize] + cell.start as usize;
                base + boundary(&cell.raw, anchor.min(caret))
                    ..base + boundary(&cell.raw, anchor.max(caret))
            } else {
                0..self.text.len()
            };
            if self.text.get(scope.clone()).is_none() {
                return;
            }
            let fixed = super::math::normalize_math(&self.text, scope);
            if fixed != self.text.as_str() {
                let (row, col) = (self.view.row, self.view.col);
                self.splice(0..self.text.len(), &fixed);
                self.focus(row, col, 0);
            }
            return;
        }
        if let Some(level) = cmd
            .strip_prefix("heading-")
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|n| *n <= 6)
        {
            let (lo, hi) = if self.view.marked {
                (
                    self.view.origin.min(self.view.tip) as usize,
                    self.view.origin.max(self.view.tip) as usize,
                )
            } else {
                (row as usize, row as usize)
            };
            if hi >= self.starts.len() {
                return;
            }
            let mut lines = Vec::new();
            for index in lo..=hi {
                let Some(b) = self.view.blocks.row_data(index) else {
                    return;
                };
                if b.table || b.code || b.fence {
                    self.view.status = "Заголовок недоступен для таблицы или кода".into();
                    return;
                }
                let raw = b.raw.as_str();
                let hashes = raw.chars().take_while(|c| *c == '#').count();
                let body = if (1..=6).contains(&hashes) && raw[hashes..].starts_with(' ') {
                    &raw[hashes + 1..]
                } else {
                    raw
                };
                lines.push(if level == 0 || (lo != hi && body.trim().is_empty()) {
                    body.to_owned()
                } else {
                    format!("{} {body}", "#".repeat(level))
                });
            }
            let end = self.starts.get(hi + 1).map_or(self.text.len(), |p| p - 1);
            self.splice(
                self.starts[lo]..end,
                &lines.join(
                    "
",
                ),
            );
            self.focus(hi as i32, 0, i32::MAX);
            return;
        }
        if cmd == "span" {
            if row >= 0 && col >= 0 && (row.max(col) as usize) < self.starts.len() {
                self.span(row, anchor, col, caret)
            }
            return;
        }
        if matches!(cmd, "extend-left" | "extend-right")
            || (matches!(cmd, "extend-up" | "extend-down")
                && (self.view.precise || !self.view.marked))
        {
            self.extend(cmd, row, anchor, caret);
            return;
        }
        if matches!(
            cmd,
            "all" | "range" | "extend-up" | "extend-down" | "extend-end" | "extend-start"
        ) {
            let last = self.starts.len() as i32 - 1;
            let (origin, tip) = if self.view.marked {
                (self.view.origin, self.view.tip)
            } else {
                (row, row)
            };
            let (origin, tip) = match cmd {
                "all" => (0, last),
                "range" => (row, col),
                "extend-up" => (origin, tip - 1),
                "extend-down" => (origin, tip + 1),
                "extend-start" => (origin, 0),
                _ => (origin, last),
            };
            self.mark(origin.clamp(0, last), tip.clamp(0, last));
            return;
        }
        if self.view.marked {
            let lo = self.view.origin.min(self.view.tip) as usize;
            let hi = self.view.origin.max(self.view.tip) as usize;
            let first = self.view.first_byte;
            let last = self.view.last_byte;
            let precise = self.view.precise;
            let start = self.starts[lo] + first as usize;
            let end = self.starts[hi] + last as usize;
            match cmd {
                "undo" | "redo" => {
                    self.history(cmd == "undo");
                    return;
                }
                "collapse" | "previous" | "next" => {
                    let back = cmd != "next";
                    self.focus(
                        if back { lo } else { hi } as i32,
                        if back { 0 } else { i32::MAX },
                        if back {
                            first
                        } else if precise {
                            last
                        } else {
                            i32::MAX
                        },
                    );
                    return;
                }
                "replace" | "erase" | "bold" | "italic" | "code" | "strike" | "green" | "blue"
                | "red" | "enter" => {
                    let format = !matches!(cmd, "erase" | "replace" | "enter");
                    let mut range = start..end;
                    let content = if format {
                        let (m, z, _) = wrappers(cmd);
                        self.text[range.clone()]
                            .split('\n')
                            .map(|s| {
                                if s.trim().is_empty() {
                                    s.into()
                                } else {
                                    format!("{m}{s}{z}")
                                }
                            })
                            .collect::<Vec<String>>()
                            .join("\n")
                    } else if cmd == "enter" {
                        "\n".into()
                    } else if cmd == "erase" {
                        if precise { /* Retain both surrounding fragments. */
                        } else if end < self.text.len() {
                            range.end += 1
                        } else if start > 0 {
                            range.start -= 1
                        }
                        String::new()
                    } else {
                        value.replace("\r\n", "\n").replace('\r', "\n")
                    };
                    self.splice(range, &content);
                    if format && precise {
                        self.span(
                            lo as i32,
                            first,
                            hi as i32,
                            content.rsplit('\n').next().unwrap().len() as i32,
                        )
                    } else if format {
                        self.mark(lo as i32, hi as i32)
                    } else {
                        self.focus(
                            (lo + content.matches('\n').count()) as i32,
                            0,
                            content.rsplit('\n').next().unwrap().len() as i32
                                + if content.contains('\n') { 0 } else { first },
                        )
                    }
                    return;
                }
                _ => {
                    self.view.precise = false;
                    self.view.marked = false;
                    self.view.range_text = Default::default();
                }
            }
        }
        let (r, c) = (row as usize, col as usize);
        let Some(b) = self.view.blocks.row_data(r) else {
            return;
        };
        let Some(cell) = b.cells.row_data(c) else {
            return;
        };
        self.view.row = row;
        self.view.col = col;
        self.view.caret = caret;
        self.view.anchor = anchor;
        let start = self.starts[r];
        let end = start + b.raw.len();
        let left = boundary(&cell.raw, anchor.min(caret));
        let right = boundary(&cell.raw, anchor.max(caret));
        let offset = start + cell.start as usize;
        match cmd {
            "undo" | "redo" => self.history(cmd == "undo"),
            "edit" => {
                if !b.table && !value.contains(['\n', '\r']) {
                    self.type_line(r, b, value);
                    return;
                }
                let text = value.replace("\r\n", "\n").replace('\r', "\n");
                let cursor = boundary(value, caret);
                let before = value[..cursor].replace("\r\n", "\n").replace('\r', "\n");
                let (text, before) = if b.table {
                    (
                        escaped_pipes(&text.replace('\n', " ")),
                        escaped_pipes(&before.replace('\n', " ")),
                    )
                } else {
                    (text, before)
                };
                let replacement = if cell.prefix.is_empty() {
                    text
                } else {
                    format!("{}{text} |", cell.prefix)
                };
                self.splice(offset..offset + cell.raw.len(), &replacement);
                let dest = row + before.matches('\n').count() as i32;
                let pos = before.rsplit('\n').next().unwrap().len() as i32;
                let updated = self
                    .view
                    .blocks
                    .row_data(dest as usize)
                    .and_then(|b| b.cells.row_data(c));
                if dest != row || !updated.is_some_and(|v| v.raw == value) {
                    self.focus(dest, col, pos)
                }
            }
            "move-left" | "move-right" | "insert-left" | "insert-right" | "remove-column"
                if b.table =>
            {
                self.change_column(r, c, cmd)
            }
            "column" | "exit" if b.table => self.extend_table(r, cmd == "column"),
            "table" => {
                let prefix = if b.raw.trim().is_empty() { "" } else { "\n\n" };
                let sample =
                    format!("{prefix}| Столбец 1 | Столбец 2 |\n| --- | --- |\n|  |  |\n\n");
                self.splice(end..end, &sample);
                self.focus(row + prefix.len() as i32, 0, i32::MAX);
                self.view.anchor = 0;
            }
            "link" | "bold" | "italic" | "code" | "strike" | "green" | "blue" | "red" => {
                let (a, z, hint) = wrappers(cmd);
                let selected = if left == right {
                    hint
                } else {
                    &cell.raw[left..right]
                };
                self.splice(
                    offset + left..offset + right,
                    &format!("{}{a}{selected}{z}", cell.prefix),
                );
                self.focus(row, col, (left + a.len() + selected.len()) as i32);
                self.view.anchor = (left + a.len()) as i32;
            }
            "tab" | "backtab" | "enter" if b.table => {
                self.table_move(r, c, cmd != "backtab", cmd == "enter")
            }
            "enter" => {
                let prefix = if b.code {
                    String::new()
                } else {
                    next_prefix(&b.raw[..left])
                };
                if !prefix.trim().is_empty() && prefix.trim_end() == b.raw.trim_end() {
                    self.splice(start..end, "");
                    self.focus(row, 0, 0);
                } else {
                    self.splice(start + left..start + right, &format!("\n{prefix}"));
                    self.focus(row + 1, 0, prefix.len() as i32);
                }
            }
            "up" | "down" => {
                let step = if cmd == "down" { 1 } else { -1 };
                let mut target = row + step;
                // Arrow keys pass over a collapsed callout without opening it.
                while self
                    .view
                    .blocks
                    .row_data(target as usize)
                    .is_some_and(|b| b.hidden || b.divider)
                {
                    target += step
                }
                if let Some(other) = self.view.blocks.row_data(target as usize) {
                    let chars = cell.raw[..left].chars().count();
                    let raw = other
                        .cells
                        .row_data(c)
                        .or_else(|| other.cells.row_data(0))
                        .unwrap()
                        .raw;
                    let dest = raw.char_indices().nth(chars).map_or(raw.len(), |(i, _)| i);
                    self.focus(target, col, dest as i32)
                }
            }
            "back" | "left" if r > 0 => {
                let prev = self.view.blocks.row_data(r - 1).unwrap();
                if cmd == "back" && !b.table && !prev.table && !prev.divider {
                    self.splice(start - 1..start, "");
                    self.focus(row - 1, 0, prev.raw.len() as i32)
                } else if b.table {
                    self.table_move(r, c, false, false)
                } else {
                    self.focus(row - 1, i32::MAX, i32::MAX)
                }
            }
            "delete" | "right" if r + 1 < self.view.blocks.row_count() => {
                let next = self.view.blocks.row_data(r + 1).unwrap();
                if cmd == "delete" && !b.table && !next.table && !next.divider {
                    self.splice(end..end + 1, "");
                    self.focus(row, 0, caret)
                } else if b.table && c + 1 < b.cells.row_count() {
                    self.focus(row, col + 1, 0)
                } else {
                    self.focus(row + 1, 0, 0)
                }
            }
            _ => {}
        }
    }
}

fn wrappers(cmd: &str) -> (&'static str, &'static str, &'static str) {
    match cmd {
        "bold" => ("**", "**", "текст"),
        "italic" => ("*", "*", "текст"),
        "strike" => ("~~", "~~", "текст"),
        "code" => ("`", "`", "код"),
        "green" => ("<font color=\"#23966A\">", "</font>", "текст"),
        "blue" => ("<font color=\"#4785DB\">", "</font>", "текст"),
        "red" => ("<font color=\"#D95555\">", "</font>", "текст"),
        _ => ("[[", "]]", "Заметка"),
    }
}
