//! Selection in reading mode uses rendered UTF-8 offsets, never source offsets.
use super::*;
use crate::{
    search::{MAX_HITS, find_page},
    search_state::SearchState,
};

fn displayed(block: &NoteBlock) -> String {
    if block.covered || block.divider || block.fence || block.rule {
        return String::new();
    }
    if !block.science.is_empty() {
        return block.body.to_string();
    }
    if block.table {
        return block
            .cells
            .iter()
            .map(|c| c.value.to_string())
            .collect::<Vec<_>>()
            .join("\t");
    }
    block.value.to_string()
}

impl State {
    // The shared search cursor addresses a rendered line in a note, a page in PDF/DjVu.
    pub(crate) fn begin_find(&mut self, ui: &AppWindow, search: &mut SearchState) {
        self.leave_planner();
        if self.view.editing {
            self.toggle_edit();
            self.edit_find(search, search.query.clone());
        }
        search.visible = true;
        self.reveal_find(ui, search);
    }

    pub(crate) fn reveal_find(&mut self, ui: &AppWindow, search: &SearchState) {
        if search.visible
            && let Some(hit) = search.selected.and_then(|i| search.hits.get(i))
        {
            self.select_result(hit);
        }
        self.sync(ui);
    }

    pub(crate) fn edit_find(&mut self, search: &mut SearchState, query: String) {
        for hits in search.hits.chunk_by(|a, b| a.page == b.page) {
            if let Some(row) = self.view.blocks.row_data(hits[0].page) {
                Self::mark_cells(&row, &[], 0);
            }
        }
        // An explicit search needs the full set of rows, including when a
        // large note has just opened and the preview is still being prepared.
        if self.render_at.is_some() {
            self.render();
        }
        search.edit(query, self.view.blocks.row_count());
    }

    fn mark_cells(row: &NoteBlock, hits: &[crate::search::SearchHit], first: usize) {
        let mut base = 0;
        let mut next = 0;
        for (col, mut cell) in row.cells.iter().enumerate() {
            let end = base + cell.value.len();
            let mut marks = Vec::new();
            while let Some(hit) = hits.get(next).filter(|h| h.range.start < end) {
                if hit.range.start >= base
                    && hit.range.end <= end
                    && cell.formula.is_empty()
                    && row.science.is_empty()
                {
                    marks.push(crate::NoteMark {
                        index: (first + next) as i32,
                        start: (hit.range.start - base) as i32,
                        end: (hit.range.end - base) as i32,
                    });
                }
                next += 1;
            }
            if !marks.is_empty() || cell.marks.row_count() > 0 {
                cell.marks = ModelRc::new(VecModel::from(marks));
                row.cells.set_row_data(col, cell);
            }
            base = end + 1; // Tabs separate rendered table cells.
        }
    }

    fn select_result(&mut self, hit: &crate::search::SearchHit) {
        self.reveal_section(hit.page);
        let Some(row) = self.view.blocks.row_data(hit.page) else {
            return;
        };
        let mut base = 0;
        for (col, cell) in row.cells.iter().enumerate() {
            let end = base + cell.value.len();
            if hit.range.start < end {
                self.focus(hit.page as i32, col as i32, 0);
                return;
            }
            base = end + 1;
        }
        self.focus(hit.page as i32, 0, 0);
    }

    pub(super) fn find_at(&self, row: i32, col: i32, pos: i32) -> Option<usize> {
        let block = self.view.blocks.row_data(row as usize)?;
        let cell = block.cells.row_data(col as usize)?;
        cell.marks
            .iter()
            .find(|m| m.start <= pos && pos <= m.end)
            .map(|m| m.index as usize)
    }

    // Bound the time spent on the UI thread, including for very long notes.
    pub(crate) fn tick_find(&mut self, ui: &AppWindow, search: &mut SearchState) {
        if !search.visible
            || !search.running
            || search.ready_at.is_some_and(|at| at > Instant::now())
        {
            return;
        }
        search.ready_at = None;
        let needle: String = search.query.chars().flat_map(char::to_lowercase).collect();
        let start = Instant::now();
        while search.scanned < search.total {
            let line = search.scanned;
            let Some(row) = self.view.blocks.row_data(line) else {
                break;
            };
            let text = displayed(&row);
            search.scanned += 1;
            if !text.is_empty() {
                if let Some(found) = find_page(
                    &text,
                    &needle,
                    line,
                    MAX_HITS - search.hits.len(),
                    &search.cancelled,
                ) && !found.is_empty()
                {
                    Self::mark_cells(&row, &found, search.hits.len());
                    search.hits.extend(found);
                }
                if search.hits.len() >= MAX_HITS {
                    search.limited = true;
                    break;
                }
            }
            if start.elapsed() >= Duration::from_millis(4) {
                break;
            }
        }
        search.running = !search.limited && search.scanned < search.total;
        if search.selected.is_none() && !search.hits.is_empty() {
            search.selected = Some(0);
            self.reveal_find(ui, search);
        }
        crate::show_search(ui, search);
    }

    pub(crate) fn has_selection(&self) -> bool {
        !self.view.range_text.is_empty()
    }

    fn clear_read(&mut self) {
        self.view.marked = false;
        self.view.precise = false;
        self.view.range_text = Default::default();
    }
    fn read_span(&mut self, row: i32, end: i32, anchor: i32, caret: i32, all: bool) {
        let rows = &self.view.blocks;
        let (lo, hi) = (row.min(end), row.max(end));
        if lo < 0 || hi as usize >= rows.row_count() {
            return;
        }
        let (a, b) = if row <= end {
            (anchor, caret)
        } else {
            (caret, anchor)
        };
        let mut lines = Vec::new();
        let mut first = 0;
        let mut last = 0;
        for i in lo..=hi {
            let block = rows.row_data(i as usize).unwrap();
            if block.hidden || block.covered || block.fence || block.divider {
                continue;
            }
            let text = displayed(&block);
            let edge = |n: i32| text.floor_char_boundary((n.max(0) as usize).min(text.len()));
            let whole = all || block.table || !block.science.is_empty();
            let start = if i == lo && !whole { edge(a) } else { 0 };
            let stop = if i == hi && !whole {
                edge(b)
            } else {
                text.len()
            };
            if i == lo {
                first = start as i32
            }
            if i == hi {
                last = stop as i32
            }
            lines.push(text[start.min(stop)..stop.max(start)].to_owned());
        }
        self.view.range_text = lines.join("\n").into();
        self.view.marked = !self.view.range_text.is_empty();
        self.view.precise = !all;
        self.view.first_byte = first;
        self.view.last_byte = last;
        self.view.origin = lo;
        self.view.tip = hi;
    }
    pub(super) fn read_action(&mut self, cmd: &str, row: i32, col: i32, anchor: i32, caret: i32) {
        match cmd {
            "read-clear" => self.clear_read(),
            "read-scroll" => {
                self.view.scroll_id = self.view.scroll_id.wrapping_add(1);
                self.view.scroll_step = row;
            }
            "read-span" => self.read_span(row, col, anchor, caret, false),
            "read-all" => self.read_span(
                0,
                self.view.blocks.row_count() as i32 - 1,
                0,
                i32::MAX,
                true,
            ),
            "read-cell" => {
                let Some(cell) = self
                    .view
                    .blocks
                    .row_data(row as usize)
                    .and_then(|b| b.cells.row_data(col as usize))
                else {
                    return;
                };
                let s = cell.value.as_str();
                let offset = |n: i32| s.floor_char_boundary((n.max(0) as usize).min(s.len()));
                self.clear_read();
                self.view.row = row;
                self.view.col = col;
                // A rendered heading omits its prefix. Never place the caret
                // inside a UTF-8 sequence when richer markup changes offsets.
                let raw = cell.raw.as_str();
                let pos = raw.find(s).unwrap_or(0) + offset(caret);
                self.view.caret = raw.floor_char_boundary(pos.min(raw.len())) as i32;
                self.view.range_text =
                    s[offset(anchor.min(caret))..offset(anchor.max(caret))].into();
                // Native TextInput already draws the single-cell selection.
            }
            "read-copy" if !self.view.range_text.is_empty() => {
                self.view.status = match arboard::Clipboard::new()
                    .and_then(|mut c| c.set_text(self.view.range_text.to_string()))
                {
                    Ok(()) => "Скопировано".into(),
                    Err(_) => "Не удалось скопировать".into(),
                };
            }
            _ => {}
        }
    }
}
