//! Search the draft itself. Every hit and selection is a UTF-8 byte range
//! in the same revision. Editing outside this panel invalidates that revision.
use super::*;
use std::ops::Range;

const MAX_MATCHES: usize = 50_000;
const MAX_QUERY: usize = 1024;

#[derive(Default)]
pub(super) struct Finder {
    pub(super) anchor: Option<(i32, i32, i32)>,
    start: usize,
    scope: Option<Range<usize>>,
    hits: Vec<Range<usize>>,
}

fn at(s: &str, p: i32) -> usize {
    s.floor_char_boundary((p.max(0) as usize).min(s.len()))
}

fn word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

impl State {
    fn find_scope(&self) -> Option<Range<usize>> {
        let v = &self.view;
        let (start, end) = if v.source {
            let (-1, _, a) = self.finder.anchor? else {
                return None;
            };
            (at(&self.text, a), at(&self.text, v.source_caret))
        } else if v.marked {
            (
                *self.starts.get(v.origin.min(v.tip) as usize)? + v.first_byte as usize,
                *self.starts.get(v.origin.max(v.tip) as usize)? + v.last_byte as usize,
            )
        } else {
            let cell = v
                .blocks
                .row_data(v.row as usize)?
                .cells
                .row_data(v.col as usize)?;
            let base = *self.starts.get(v.row as usize)? + cell.start as usize;
            let a = self
                .finder
                .anchor
                .filter(|(r, c, _)| (*r, *c) == (v.row, v.col))
                .map_or(v.anchor, |(_, _, a)| a);
            (base + at(&cell.raw, a), base + at(&cell.raw, v.caret))
        };
        let range = start.min(end)..start.max(end);
        self.text
            .get(range.clone())
            .filter(|s| !s.is_empty())
            .map(|_| range)
    }

    pub(super) fn close_finder(&mut self) {
        if self.view.finder.open {
            self.finder = Finder::default();
            let f = &mut self.view.finder;
            f.open = false;
            f.in_selection = false;
            f.has_selection = false;
            f.can_undo = false;
            f.message = Default::default();
        }
    }

    fn open_finder(&mut self, replace: bool) {
        self.dismiss();
        self.close_navigation();
        if self.render_at.is_some() {
            self.render();
        }
        let reading = !self.view.editing;
        let picked = reading.then(|| self.view.range_text.clone());
        if reading {
            self.toggle_edit();
        }
        let fresh = !self.view.finder.open;
        if fresh {
            let scope = (!reading).then(|| self.find_scope()).flatten();
            let seed = picked
                .as_deref()
                .or_else(|| scope.clone().map(|r| &self.text[r]));
            self.finder.start = scope.as_ref().map_or_else(
                || {
                    if self.view.source {
                        at(&self.text, self.view.source_caret)
                    } else {
                        self.source_position().max(0) as usize
                    }
                },
                |r| r.start,
            );
            if let Some(s) =
                seed.filter(|s| !s.is_empty() && s.len() <= MAX_QUERY && !s.contains(['\n', '\r']))
            {
                self.view.finder.query = s.into();
            }
            self.view.finder.in_selection =
                seed.is_some_and(|s| s.contains('\n')) && scope.is_some();
            self.view.finder.has_selection = scope.is_some();
            self.finder.scope = scope;
            if self.view.marked {
                self.focus(self.view.row, self.view.col, self.view.caret);
            }
        }
        // Source uses a native undo stack. Replacement always goes through
        // Live Preview so the entire operation has one document checkpoint.
        if replace && self.view.source {
            self.leave_source();
        }
        self.view.finder.open = true;
        self.view.finder.replace = replace;
        self.view.finder.ticket = self.view.finder.ticket.wrapping_add(1);
        if fresh {
            self.scan_draft(self.finder.start);
        } else {
            self.select_draft_hit(self.view.finder.index as usize);
        }
    }

    fn scan_draft(&mut self, origin: usize) {
        if self.view.finder.total > 0 {
            // A query with no results must not leave the previous match selected.
            self.view.anchor = self.view.caret;
            self.view.finder.start = self.view.source_caret;
            self.view.serial = self.view.serial.wrapping_add(1);
            if self.view.source {
                self.view.nav_jump = self.view.nav_jump.wrapping_add(1);
            }
        }
        let f = &mut self.view.finder;
        f.total = 0;
        f.index = 0;
        f.limited = false;
        f.message = Default::default();
        f.error = false;
        self.finder.hits.clear();
        if f.query.is_empty() {
            return;
        }
        if f.query.len() > MAX_QUERY || f.query.contains(['\r', '\n']) {
            f.message = "Введите одну строку до 1024 байт".into();
            f.error = true;
            return;
        }
        // Escape metacharacters, including Markdown punctuation. Unicode case
        // folding yields offsets in the original string, even when lengths vary.
        let Ok(re) = regex::RegexBuilder::new(&regex::escape(&f.query))
            .case_insensitive(!f.sensitive)
            .build()
        else {
            f.message = "Сократите запрос".into();
            f.error = true;
            return;
        };
        let scope = if f.in_selection {
            let Some(s) = self.finder.scope.clone() else {
                return;
            };
            s
        } else {
            0..self.text.len()
        };
        let Some(part) = self.text.get(scope.clone()) else {
            return;
        };
        let mut code_row = (usize::MAX, false);
        for m in re.find_iter(part) {
            let r = m.start() + scope.start..m.end() + scope.start;
            if f.whole
                && (self.text[..r.start].chars().next_back().is_some_and(word)
                    || self.text[r.end..].chars().next().is_some_and(word))
            {
                continue;
            }
            if f.no_code {
                let row = self
                    .starts
                    .partition_point(|&p| p <= r.start)
                    .saturating_sub(1);
                if code_row.0 != row {
                    code_row = (row, self.view.blocks.row_data(row).is_some_and(|b| b.code));
                }
                if code_row.1 {
                    continue;
                }
            }
            if self.finder.hits.len() == MAX_MATCHES {
                f.limited = true;
                f.message = "Более 50 000 совпадений. Уточните запрос".into();
                break;
            }
            self.finder.hits.push(r);
        }
        f.total = self.finder.hits.len() as i32;
        let index = self.finder.hits.partition_point(|r| r.start < origin);
        self.select_draft_hit(index);
    }

    fn select_draft_hit(&mut self, index: usize) {
        let index = index % self.finder.hits.len().max(1);
        let Some(hit) = self.finder.hits.get(index).cloned() else {
            return;
        };
        self.view.finder.start = hit.start as i32;
        self.view.finder.index = index as i32;
        self.reveal_match(hit);
        self.view.finder.line = self.view.row + 1;
    }

    pub(super) fn reveal_match(&mut self, hit: Range<usize>) {
        if self.render_at.is_some() {
            self.render();
        }
        if self.text.get(hit.clone()).is_none() {
            return;
        }
        let row = self
            .starts
            .partition_point(|&p| p <= hit.start)
            .saturating_sub(1);
        let base = self.starts[row];
        let (col, offset, inside) = self
            .view
            .blocks
            .row_data(row)
            .and_then(|b| {
                b.cells.iter().enumerate().find_map(|(j, c)| {
                    let start = base + c.start as usize;
                    (start <= hit.start && hit.start < start + c.raw.len()).then_some((
                        j as i32,
                        start,
                        hit.end <= start + c.raw.len(),
                    ))
                })
            })
            .unwrap_or((0, base, false));
        self.reveal_section(row);
        self.focus(
            row as i32,
            col,
            if inside { (hit.end - offset) as i32 } else { 0 },
        );
        if inside {
            self.view.anchor = (hit.start - offset) as i32;
        }
        self.view.source_caret = hit.end as i32;
        self.view.nav_jump = self.view.nav_jump.wrapping_add(1);
    }

    fn replace_hits(&mut self, all: bool) {
        let f = &mut self.view.finder;
        if self.view.source || !f.replace || (all && f.limited) {
            return;
        }
        let hits = &self.finder.hits;
        let Some(current) = hits.get(f.index as usize) else {
            return;
        };
        let ranges = if all {
            hits.as_slice()
        } else {
            std::slice::from_ref(current)
        };
        let value = f.replacement.as_str();
        let size = self.text.len() - ranges.iter().map(|r| r.len()).sum::<usize>();
        let size = size.saturating_add(ranges.len().saturating_mul(value.len()));
        if size > NOTE_LIMIT || value.contains(['\n', '\r']) {
            f.message = "Нужна однострочная замена и заметка до 4 МиБ".into();
            f.error = true;
            return;
        }
        let mut updated = String::with_capacity(size);
        let mut last = 0;
        for hit in ranges {
            updated.push_str(&self.text[last..hit.start]);
            updated.push_str(value);
            last = hit.end;
        }
        updated.push_str(&self.text[last..]);
        let origin = ranges[0].start + value.len();
        let count = ranges.len();
        let size_on_disk = size
            + if self.file.bom { 3 } else { 0 }
            + if self.file.crlf {
                updated.matches('\n').count()
            } else {
                0
            };
        if size_on_disk > NOTE_LIMIT {
            f.message = "Заметка превысит 4 МиБ".into();
            f.error = true;
            return;
        }
        if updated == self.text.as_str() {
            let next = f.index as usize + 1;
            f.message = "Текст совпадает".into();
            self.select_draft_hit(next);
            return;
        }
        // Keep a selected scope only if all changes were confined to it.
        if f.in_selection {
            if let Some(scope) = &mut self.finder.scope {
                scope.end = scope.end + size - self.text.len();
            }
        } else {
            self.finder.scope = None;
            f.has_selection = false;
        }
        let controls = std::mem::take(f);
        self.splice(0..self.text.len(), &updated);
        self.view.finder = controls;
        self.view.finder.can_undo = true;
        self.view.source_caret = origin as i32;
        self.leave_source();
        self.finder.start = origin;
        self.scan_draft(origin);
        self.view.finder.message = format!("Заменено · {count}").into();
    }

    pub(super) fn do_find(&mut self, cmd: &str, value: &str) {
        match cmd {
            "find-open" | "find-replace" => self.open_finder(cmd == "find-replace"),
            _ if !self.view.finder.open => (),
            "find-close" => self.close_finder(),
            "find-next" | "find-prev" => {
                let index = self.view.finder.index as usize;
                let step = if cmd == "find-next" {
                    1
                } else {
                    self.finder.hits.len().saturating_sub(1)
                };
                self.select_draft_hit(index + step);
            }
            "find-value" => {
                let f = &mut self.view.finder;
                f.replacement = value.into();
                if f.error && f.total > 0 {
                    f.error = false;
                    f.message = Default::default();
                }
            }
            "find-one" | "find-all" => self.replace_hits(cmd == "find-all"),
            "find-undo" if self.view.finder.can_undo => self.action("undo", 0, 0, "", 0, 0),
            _ => {
                let f = &mut self.view.finder;
                match cmd {
                    "find-query" => f.query = value.into(),
                    "find-case" => f.sensitive = !f.sensitive,
                    "find-whole" => f.whole = !f.whole,
                    "find-prose" => f.no_code = !f.no_code,
                    "find-scope" if f.has_selection => f.in_selection = !f.in_selection,
                    _ => return,
                }
                self.scan_draft(self.finder.start);
            }
        }
    }
}
