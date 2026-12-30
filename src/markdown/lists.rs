//! List syntax is addressed in source bytes. Never toggle a Markdown-looking
//! string in a code sample, a table, a YAML field or an escaped list marker.
use super::{NoteBlock, State};
use slint::Model;

struct Marker {
    outer: usize,
    start: usize,
    end: usize,
    check: Option<usize>,
    body: usize,
    number: Option<u32>,
}

fn skip_space(s: &str, at: usize) -> usize {
    s.len() - s[at..].trim_start_matches([' ', '\t']).len()
}

fn quote_end(s: &str) -> usize {
    let mut outer = 0;
    loop {
        let p = skip_space(s, outer);
        if !s[p..].starts_with('>') {
            return outer;
        }
        outer = p + 1 + usize::from(s[p + 1..].starts_with([' ', '\t']));
    }
}

fn marker(s: &str) -> Option<Marker> {
    let outer = quote_end(s);
    let start = skip_space(s, outer);
    let digits = s[start..].bytes().take_while(u8::is_ascii_digit).count();
    let number = match (digits, s.as_bytes().get(start + digits)?) {
        (0, b'-' | b'*' | b'+') => None,
        (1..=9, b'.' | b')') => Some(s[start..start + digits].parse().ok()?),
        _ => return None,
    };
    let end = start + digits + 1;
    let mut body = skip_space(s, end);
    if end == body && end < s.len() {
        return None;
    }
    let check = match &s.as_bytes()[body..] {
        [b'[', b'x' | b'X' | b' ', b']', rest @ ..]
            if rest.is_empty() || matches!(rest[0], b' ' | b'\t') =>
        {
            let at = body + 1;
            body = skip_space(s, body + 3);
            Some(at)
        }
        _ => None,
    };
    Some(Marker {
        outer,
        start,
        end,
        check,
        body,
        number,
    })
}

fn item(row: &NoteBlock) -> Option<Marker> {
    if !row.list_item
        || row.code
        || row.meta != 0
        || row.table
        || row.covered
        || row.rule
        || row.divider
    {
        return None;
    }
    marker(&row.raw)
}

// The display string omits the task prefix. The input, selection, links,
// images and undo stack keep the exact, unmodified Markdown source.
pub(super) fn task_body(row: &mut NoteBlock) -> Option<String> {
    row.task_state = 0;
    row.task_prefix = Default::default();
    row.task_slot = Default::default();
    row.task_number = Default::default();
    row.task_offset = 0;
    let m = item(row)?;
    let check = m.check?;
    row.task_state = if row.raw.as_bytes()[check] == b' ' {
        1
    } else {
        2
    };
    row.task_prefix = row.raw[..m.body].into();
    // Reserve the same width for [ ], [x] and [X] in proportional fonts.
    let mut slot = row.task_prefix.to_string();
    slot.replace_range(check..check + 1, "X");
    row.task_slot = slot.into();
    row.task_offset = m.body as i32;
    if m.number.is_some() {
        row.task_number = row.raw[m.start..m.end].into();
    }
    Some(row.raw[m.body..].to_string())
}

impl Marker {
    fn number_text(&self, raw: &str, next: u32) -> String {
        let width = if raw[self.start..].starts_with('0') {
            self.end - self.start - 1
        } else {
            1
        };
        format!("{next:0width$}")
    }

    fn next_prefix(&self, raw: &str) -> String {
        let mut prefix = raw[..self.body].to_owned();
        if let Some(check) = self.check {
            prefix.replace_range(check..check + 1, " ");
        }
        if let Some(number) = self.number {
            prefix.replace_range(self.start..self.end - 1, &self.number_text(raw, number + 1));
        }
        prefix
    }
}

impl State {
    pub(super) fn toggle_task(&mut self, row: i32) {
        let r = row as usize;
        let Some(block) = self.view.blocks.row_data(r).filter(|b| !b.hidden) else {
            return;
        };
        let Some(m) = item(&block) else { return };
        let Some(check) = m.check else { return };
        let at = self.starts[r] + check;
        let replacement = if block.raw.as_bytes()[check] == b' ' {
            "x"
        } else {
            " "
        };
        let pos = if self.view.editing && row == self.view.row {
            self.view.caret.max(m.body as i32)
        } else {
            m.body as i32
        };
        if !self.view.editing {
            // Undo should stay near the clicked task, not a cursor left
            // behind on an unrelated line when editing was last closed.
            self.view.row = row;
            self.view.col = 0;
            self.view.caret = pos;
        }
        // One byte in memory, one history entry. Saving remains explicit.
        self.splice(at..at + 1, replacement);
        if let Some(change) = self.undo.last_mut() {
            change.task = true;
        }
        self.focus(row, 0, pos);
    }

    pub(super) fn enter_item(&mut self, row: i32, b: &NoteBlock, left: usize, right: usize) {
        let r = row as usize;
        let start = self.starts[r];
        let raw = b.raw.as_str();
        let end = start + raw.len();
        let mut prefix = String::new();
        let mut renumber = None;
        if let Some(m) = item(b).filter(|m| left >= m.body) {
            if m.body == raw.len() {
                self.splice(start + m.outer..end, "");
                self.focus(row, 0, m.outer as i32);
                return;
            }
            prefix = m.next_prefix(raw);
            if let Some(number) = m.number {
                renumber = Some((m, number + 1));
            }
        } else if !b.code && b.meta == 0 && !b.rule {
            let before = &raw[..left];
            let outer = quote_end(before);
            if outer > 0 && raw[outer..].trim().is_empty() {
                self.splice(start..end, "");
                self.focus(row, 0, 0);
                return;
            }
            prefix.push_str(&before[..skip_space(before, outer)]);
        }
        let mut insertion = format!("\n{prefix}");
        let mut stop = start + right;
        if let Some((m, mut next)) = renumber {
            // Shift only a contiguous, explicitly numbered sequence. Preserve
            // intentional restarts, repeated "1.", and other nesting levels.
            for index in r + 1..self.starts.len() {
                let Some(line) = self.view.blocks.row_data(index) else {
                    break;
                };
                let Some(sibling) = item(&line) else { break };
                if sibling.number != Some(next)
                    || line.raw[..sibling.start] != raw[..m.start]
                    || line.raw.as_bytes()[sibling.end - 1] != raw.as_bytes()[m.end - 1]
                {
                    break;
                }
                let base = self.starts[index];
                insertion.push_str(&self.text[stop..base + sibling.start]);
                insertion.push_str(&sibling.number_text(&line.raw, next + 1));
                stop = base + sibling.end - 1;
                next += 1;
            }
        }
        self.splice(start + left..stop, &insertion);
        self.focus(row + 1, 0, prefix.len() as i32);
    }

    pub(super) fn move_line(&mut self, cmd: &str, row: i32, caret: i32) {
        let ordinary = |b: &NoteBlock| {
            !b.table
                && !b.header
                && !b.divider
                && !b.hidden
                && !b.code
                && !b.covered
                && !b.fence
                && b.science.is_empty()
                && b.meta == 0
                && b.quotes == 0
                && b.level == 0
                && !b.rule
                && !item(b).is_some_and(|m| m.number.is_some())
        };
        let target = match cmd {
            "line-up" => row - 1,
            "line-down" => row + 1,
            _ => row,
        };
        let Some(current) = self.view.blocks.row_data(row as usize).filter(ordinary) else {
            return;
        };
        let Some(other) = self.view.blocks.row_data(target as usize).filter(ordinary) else {
            return;
        };
        let (first, last) = if target > row {
            (current, other)
        } else {
            (other, current)
        };
        let start = self.starts[row.min(target) as usize];
        let end = self.starts[row.max(target) as usize] + last.raw.len();
        self.view.row = row;
        self.view.col = 0;
        self.view.caret = caret;
        self.splice(start..end, &format!("{}\n{}", last.raw, first.raw));
        self.focus(if target == row { row + 1 } else { target }, 0, caret);
    }
}
