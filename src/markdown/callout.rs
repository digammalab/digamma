//! Obsidian callouts. Folding is view state only: the source is never rewritten.
use super::*;
use std::collections::HashMap;

/// Keyed by header text and its occurrence, so edits elsewhere keep the state.
/// The value is `true` for a callout the reader has collapsed.
pub(super) type Folds = HashMap<(String, usize), bool>;

pub(super) struct Head {
    /// Colour and pictogram index, see `tone-color` in markdown.slint.
    pub tone: i32,
    /// 0 = fixed, 1 = expanded (`+`), 2 = collapsed (`-`).
    pub fold: i32,
    pub title: String,
}

/// Parse the first line of a quote, starting at its `>` marker.
pub(super) fn parse(line: &str) -> Option<Head> {
    let body = line.trim_start().strip_prefix('>')?.trim_start();
    let (kind, tail) = body.strip_prefix("[!")?.split_once(']')?;
    if kind.is_empty() || kind.contains(['[', '\n', '\r']) {
        return None;
    }
    let (fold, tail) = if let Some(rest) = tail.strip_prefix('+') {
        (1, rest)
    } else if let Some(rest) = tail.strip_prefix('-') {
        (2, rest)
    } else {
        (0, tail)
    };
    let lower = kind.to_lowercase();
    let tone = match lower.as_str() {
        "abstract" | "summary" | "tldr" => 1,
        "info" => 2,
        "todo" => 3,
        "tip" | "hint" | "important" => 4,
        "success" | "check" | "done" => 5,
        "question" | "help" | "faq" => 6,
        "warning" | "caution" | "attention" => 7,
        "failure" | "fail" | "missing" => 8,
        "danger" | "error" => 9,
        "bug" => 10,
        "example" => 11,
        "quote" | "cite" => 12,
        _ => 0, // `note` and every unknown type.
    };
    let mut title = tail.trim().to_owned();
    if title.is_empty() {
        let mut chars = lower.chars();
        title = chars
            .next()
            .into_iter()
            .flat_map(char::to_uppercase)
            .chain(chars)
            .collect();
    }
    Some(Head { tone, fold, title })
}

/// Remove at most `count` quote markers, keeping any further indentation.
pub(super) fn strip_quotes(mut raw: &str, count: i32) -> &str {
    for _ in 0..count {
        let Some(rest) = raw.trim_start().strip_prefix('>') else {
            break; // A lazy continuation line has fewer markers.
        };
        raw = rest.strip_prefix(' ').unwrap_or(rest);
    }
    raw
}

/// The displayed Markdown of a callout header.
pub(super) fn title(raw: &str) -> Option<String> {
    // The header may sit behind outer quote or list markers.
    let at = raw.find("[!")?;
    let marker = raw[..at].rfind('>')?;
    parse(&raw[marker..]).map(|head| head.title)
}

/// First row after the contents of the callout headed at `head`.
fn end(rows: &[NoteBlock], head: usize) -> usize {
    let level = rows[head].callout;
    rows[head + 1..]
        .iter()
        .position(|r| r.callout < level || (r.head && r.callout <= level))
        .map_or(rows.len(), |n| head + 1 + n)
}

/// Apply the reader's choices, then derive which rows are hidden.
pub(super) fn apply(rows: &mut [NoteBlock], folds: &Folds) {
    for row in rows.iter_mut() {
        row.hidden = false;
    }
    let mut seen = HashMap::<String, usize>::new();
    for i in 0..rows.len() {
        if !rows[i].head {
            continue;
        }
        let raw = rows[i].raw.to_string();
        let n = seen.entry(raw.clone()).or_default();
        let key = (raw, *n);
        *n += 1;
        if rows[i].fold != 0
            && let Some(&closed) = folds.get(&key)
        {
            rows[i].fold = if closed { 2 } else { 1 };
        }
        if rows[i].fold == 2 && !rows[i].hidden {
            let stop = end(rows, i);
            for row in &mut rows[i + 1..stop] {
                row.hidden = true;
            }
        }
    }
}

fn key(rows: &[NoteBlock], head: usize) -> (String, usize) {
    let raw = rows[head].raw.as_str();
    let n = rows[..head]
        .iter()
        .filter(|r| r.head && r.raw == raw)
        .count();
    (raw.to_owned(), n)
}

impl State {
    pub(super) fn refold(&mut self) {
        let mut rows: Vec<_> = self.view.blocks.iter().collect();
        apply(&mut rows, &self.folds);
        self.sections.apply(&mut rows, &mut self.view);
        for (i, row) in rows.into_iter().enumerate() {
            if self.view.blocks.row_data(i).as_ref() != Some(&row) {
                self.view.blocks.set_row_data(i, row);
            }
        }
    }

    /// Cursor, search and heading links must never land on an invisible row.
    pub(super) fn unfold(&mut self, row: usize) {
        if !self.view.blocks.row_data(row).is_some_and(|b| b.hidden) {
            return;
        }
        self.sections.expose(&self.view.blocks, row, row);
        let rows: Vec<_> = self.view.blocks.iter().collect();
        for head in 0..row {
            if rows[head].head && rows[head].fold == 2 && row < end(&rows, head) {
                self.folds.insert(key(&rows, head), false);
            }
        }
        self.refold();
    }

    pub(super) fn toggle_callout(&mut self, row: usize) {
        if self.render_at.is_some() {
            self.render();
        }
        let rows: Vec<_> = self.view.blocks.iter().collect();
        let Some(block) = rows.get(row).filter(|b| b.head && b.fold != 0) else {
            return;
        };
        self.folds.insert(key(&rows, row), block.fold == 1);
        self.dismiss();
        self.refold();
        self.view.precise = false;
        self.view.marked = false;
        self.view.range_text = Default::default();
        let current = self.view.row.max(0) as usize;
        if self.view.blocks.row_data(current).is_some_and(|b| b.hidden) {
            self.view.row = row as i32;
            self.view.col = 0;
            self.view.caret = 0;
            self.view.anchor = 0;
            self.view.serial = self.view.serial.wrapping_add(1);
        }
    }
}
