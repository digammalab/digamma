//! A folded section keeps all physical rows, byte offsets and cell models.
//! Visibility is recomputed together with (independent) callout folds.
use super::*;
use std::collections::BTreeSet;

/// Exclusive end of each heading's section, including nested headings.
/// A quoted heading cannot end a surrounding chapter or hide the next paragraph.
pub(super) fn measure(rows: &mut [NoteBlock]) {
    let mut stack: Vec<usize> = Vec::new();
    let mut last_body = 0;
    for i in 0..=rows.len() {
        while let Some(&head) = stack.last() {
            if let Some(next) = rows.get(i)
                && (next.quotes > rows[head].quotes
                    || (next.quotes == rows[head].quotes
                        && (next.level == 0 || next.level > rows[head].level)))
            {
                break;
            }
            if last_body > head {
                rows[head].section_end = i as i32;
            }
            stack.pop();
        }
        if let Some(b) = rows.get(i) {
            if !b.divider && !b.raw.trim().is_empty() {
                last_body = i;
            }
            if b.level > 0 && !b.code && !b.covered && b.meta == 0 {
                stack.push(i);
            }
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct Sections(BTreeSet<usize>);

impl Sections {
    // Keep folds attached to the unchanged prefix and suffix when lines are
    // inserted or removed. Never guess which of two identical titles moved.
    pub(super) fn rebase(&mut self, view: &MarkdownTab, new: &[NoteBlock]) {
        let old = &view.blocks;
        let before = old.row_count();
        if self.0.is_empty() {
            return;
        }
        if before == new.len() {
            // Removing the '#' from the next title extends the previous
            // section. Never hide the active editor while the user is typing.
            if view.editing && !view.source {
                let cursor = view.row as usize;
                self.0
                    .retain(|&head| head >= cursor || new[head].section_end as usize <= cursor);
            }
            return;
        }
        let prefix = old
            .iter()
            .zip(new)
            .take_while(|(a, b)| a.raw == b.raw)
            .count();
        let suffix = (0..before.min(new.len()) - prefix)
            .take_while(|&n| {
                old.row_data(before - 1 - n)
                    .is_some_and(|b| b.raw == new[new.len() - 1 - n].raw)
            })
            .count();
        self.0 = self
            .0
            .iter()
            .filter_map(|&head| {
                if head < prefix {
                    Some(head)
                } else if head >= before - suffix {
                    Some(new.len() - (before - head))
                } else {
                    None
                }
            })
            .collect();
    }

    pub(super) fn apply(&mut self, rows: &mut [NoteBlock], view: &mut MarkdownTab) {
        self.0
            .retain(|&i| rows.get(i).is_some_and(|b| b.section_end > 0));
        view.folded_sections = self.0.len() as i32;
        view.has_sections = false;
        let mut stop = 0;
        for (i, b) in rows.iter_mut().enumerate() {
            b.hidden |= i < stop;
            b.section_folded = false;
            if b.section_end > 0 {
                view.has_sections = true;
                if self.0.contains(&i) {
                    b.section_folded = true;
                    stop = stop.max(b.section_end as usize);
                }
            }
        }
    }

    pub(super) fn expose(
        &mut self,
        blocks: &ModelRc<NoteBlock>,
        first: usize,
        last: usize,
    ) -> bool {
        let count = self.0.len();
        self.0.retain(|&head| {
            head >= last
                || blocks
                    .row_data(head)
                    .is_some_and(|b| b.section_end as usize <= first)
        });
        self.0.len() != count
    }
}

impl State {
    pub(super) fn toggle_section(&mut self, row: usize) {
        if self.render_at.is_some() {
            self.render();
        }
        if self.view.source
            || !self
                .view
                .blocks
                .row_data(row)
                .is_some_and(|b| !b.hidden && b.section_end > 0)
        {
            return;
        }
        if !self.sections.0.remove(&row) {
            self.sections.0.insert(row);
        }
        self.dismiss();
        self.refold();
        self.reading_rows = None;
        if self.view.marked
            || self
                .view
                .blocks
                .row_data(self.view.row as usize)
                .is_some_and(|b| b.hidden)
        {
            self.focus(row as i32, 0, i32::MAX);
        } else {
            self.view.range_text = Default::default();
        }
    }

    /// An explicit navigation target opens its own heading as well as all
    /// enclosing chapters. Ordinary caret movement may stay on a folded title.
    pub(super) fn reveal_section(&mut self, row: usize) {
        let opened = self.sections.0.remove(&row);
        if self.view.blocks.row_data(row).is_some_and(|b| b.hidden) {
            self.unfold(row);
        } else if opened {
            self.refold();
        }
    }

    pub(super) fn expose_selection(&mut self, start: usize, end: usize) {
        if self.sections.expose(&self.view.blocks, start, end) {
            self.refold();
        }
    }

    pub(super) fn expand_sections(&mut self) {
        if !self.sections.0.is_empty() {
            self.sections.0.clear();
            self.refold();
        }
    }
}
