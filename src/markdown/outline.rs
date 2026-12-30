//! Navigate the parsed draft. Headings and tasks are identified by their
//! physical lines, even in a folded section or when several titles repeat.
use super::*;
use crate::MdHeading;

#[derive(Default)]
pub(super) struct Index(Vec<(MdHeading, String)>);

impl Index {
    fn rebuild(&mut self, blocks: &ModelRc<NoteBlock>, tasks: bool) {
        self.0 = blocks
            .iter()
            .enumerate()
            // Reuse the same Markdown list parser as the editor checkboxes.
            .filter(|(_, b)| {
                if tasks {
                    b.task_state != 0
                } else {
                    b.level > 0 && !b.code && !b.covered && b.meta == 0
                }
            })
            .map(|(i, b)| {
                let title = b.value.trim();
                let label = if title.is_empty() {
                    if tasks {
                        "Без описания"
                    } else {
                        "Без названия"
                    }
                } else {
                    title
                };
                (
                    MdHeading {
                        line: i as i32 + 1,
                        level: b.level,
                        done: tasks && b.task_state == 2,
                        title: label[..label.floor_char_boundary(1024)].into(),
                    },
                    label.to_lowercase(),
                )
            })
            .collect();
    }

    fn matches(&self, query: &str, open_only: bool) -> Vec<MdHeading> {
        let query = query.to_lowercase();
        let words: Vec<_> = query.split_whitespace().collect();
        self.0
            .iter()
            .filter(|(entry, _)| !open_only || !entry.done)
            .filter(|(_, title)| words.iter().all(|word| title.contains(*word)))
            .map(|(entry, _)| entry.clone())
            .collect()
    }
}

fn line_number(query: &str, count: usize) -> Option<i32> {
    let value = query.trim();
    if !value.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    value
        .parse::<i32>()
        .ok()
        .filter(|n| *n > 0 && *n as usize <= count)
}

impl State {
    fn current_line(&self) -> i32 {
        if self.view.source {
            return self
                .starts
                .partition_point(|&start| start <= self.view.source_caret.max(0) as usize)
                as i32;
        }
        if !self.view.editing
            && let Some(rows) = &self.reading_rows
            && !rows.contains(&self.view.row)
        {
            return *rows.start() + 1;
        }
        self.view.row + 1
    }

    fn filter_outline(&mut self, query: &str) {
        let items = self.outline.matches(query, self.view.nav_open_only);
        self.view.nav_index = if query.trim().is_empty() {
            let line = self.current_line();
            items.partition_point(|h| h.line <= line).saturating_sub(1) as i32
        } else {
            0
        };
        self.view.nav_items = ModelRc::new(VecModel::from(items));
    }

    pub(super) fn close_navigation(&mut self) {
        if self.view.nav_mode != 0 {
            self.view.nav_mode = 0;
            self.view.nav_items = Default::default();
            self.view.nav_tasks_total = 0;
            self.view.nav_tasks_done = 0;
            self.view.nav_open_only = false;
            self.outline = Default::default();
        }
    }

    pub(super) fn navigate(&mut self, cmd: &str, index: i32, query: &str) {
        match cmd {
            "nav-outline" | "nav-line" | "nav-tasks" => {
                if self.render_at.is_some() {
                    self.render();
                }
                self.dismiss();
                self.close_navigation();
                self.view.nav_id = self.view.nav_id.wrapping_add(1);
                self.view.nav_line = self.current_line();
                if cmd == "nav-line" {
                    self.view.nav_mode = 2;
                } else {
                    let tasks = cmd == "nav-tasks";
                    self.view.nav_mode = if tasks { 3 } else { 1 };
                    self.outline.rebuild(&self.view.blocks, tasks);
                    if tasks {
                        self.view.nav_tasks_total = self.outline.0.len() as i32;
                        self.view.nav_tasks_done =
                            self.outline.0.iter().filter(|(item, _)| item.done).count() as i32;
                    }
                    self.filter_outline("");
                }
            }
            "nav-open-only" if self.view.nav_mode == 3 => {
                self.view.nav_open_only = !self.view.nav_open_only;
                self.filter_outline(query);
            }
            "nav-filter" if matches!(self.view.nav_mode, 1 | 3) => self.filter_outline(query),
            "nav-filter" if self.view.nav_mode == 2 => {
                self.view.nav_line = line_number(query, self.starts.len()).unwrap_or(0);
            }
            "nav-go" => {
                let line = match self.view.nav_mode {
                    1 | 3 => self.view.nav_items.row_data(index as usize).map(|h| h.line),
                    2 => line_number(query, self.starts.len()),
                    _ => None,
                };
                let Some(line) = line else { return };
                let row = line - 1;
                let offset = if self.view.nav_mode == 3 {
                    self.view
                        .blocks
                        .row_data(row as usize)
                        .map_or(0, |b| b.task_offset)
                } else {
                    0
                };
                self.close_navigation();
                self.reading_rows = None;
                self.reveal_section(row as usize);
                self.focus(row, 0, offset);
                self.view.source_caret = self.starts[row as usize] as i32 + offset;
                self.view.nav_jump = self.view.nav_jump.wrapping_add(1);
            }
            "nav-expand-all" => {
                self.expand_sections();
                self.close_navigation();
            }
            "nav-cancel" => self.close_navigation(),
            _ => {}
        }
    }
}
