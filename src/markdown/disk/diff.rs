//! A bounded, read-only view of the editor and disk text. Both are already
//! normalized to LF. As in the editor, a trailing LF starts an empty row.
use std::ops::Range;

const CONTEXT: usize = 3;
const MAX_ROWS: usize = 500;
const MAX_BYTES: usize = 1024;
const MAX_LINES: usize = 128 * 1024;
const MAX_EDITS: usize = 512;

#[derive(Default)]
pub(super) struct Diff {
    pub rows: Vec<Line>,
    pub added: usize,
    pub removed: usize,
    pub truncated: bool,
}

pub(super) struct Line {
    pub local: usize,
    pub disk: usize,
    pub kind: i32,
    pub text: String,
}

struct Change {
    local: Range<usize>,
    disk: Range<usize>,
}

// Myers frontier indexed by deletion count. At depth d with r deletions,
// t matches puts us at (r + t, d - r + t). Prefer finishing with an
// insertion on ties so that the local text appears first in a replacement.
fn previous(row: &[usize], r: usize) -> (usize, bool) {
    if r > 0 && (r == row.len() || row[r - 1] > row[r]) {
        (row[r - 1], true)
    } else {
        (row[r], false)
    }
}

fn changes(history: &[Vec<usize>], mut removed: usize) -> Vec<Change> {
    let mut result: Vec<Change> = Vec::new();
    for row in history.iter().rev() {
        let (matched, deletion) = previous(row, removed);
        let x = matched + removed;
        let y = matched + row.len() - removed;
        let start = (x - usize::from(deletion), y - usize::from(!deletion));
        if let Some(last) = result.last_mut()
            && (last.local.start, last.disk.start) == (x, y)
        {
            last.local.start = start.0;
            last.disk.start = start.1;
        } else {
            result.push(Change {
                local: start.0..x,
                disk: start.1..y,
            });
        }
        removed -= usize::from(deletion);
    }
    result.reverse();
    result
}

fn shortest(a: &[&str], b: &[&str]) -> Option<Vec<Change>> {
    // At most ~1 MiB of frontier history. Bound both the number of line
    // comparisons and the cost of repeatedly matching very long strings.
    let mut history: Vec<Vec<usize>> = Vec::new();
    let mut work = 1_000_000usize;
    let mut bytes = 32 * 1024 * 1024usize;
    if a.len().abs_diff(b.len()) > MAX_EDITS {
        return None;
    }
    for depth in 0..=MAX_EDITS.min(a.len() + b.len()) {
        let mut row = Vec::with_capacity(depth + 1);
        for removed in 0..=depth {
            let mut t = history.last().map_or(0, |prev| previous(prev, removed).0);
            let added = depth - removed;
            while let (Some(left), Some(right)) = (a.get(removed + t), b.get(added + t)) {
                work = work.checked_sub(1)?;
                if left.len() != right.len() {
                    break;
                }
                bytes = bytes.checked_sub(left.len())?;
                if left != right {
                    break;
                }
                t += 1;
            }
            if removed + t == a.len() && added + t == b.len() {
                return Some(changes(&history, removed));
            }
            row.push(t);
        }
        history.push(row);
    }
    None
}

impl Diff {
    fn line(&mut self, local: usize, disk: usize, kind: i32, raw: &str, focus: usize) {
        if self.rows.len() == MAX_ROWS {
            self.truncated = true;
            return;
        }
        let text = if raw.len() > MAX_BYTES {
            self.truncated = true;
            let width = MAX_BYTES - 2 * '…'.len_utf8();
            let start =
                raw.ceil_char_boundary(focus.saturating_sub(width / 3).min(raw.len() - width));
            let end = raw.floor_char_boundary((start + width).min(raw.len()));
            let left = if start > 0 { "…" } else { "" };
            let right = if end < raw.len() { "…" } else { "" };
            format!("{left}{}{right}", &raw[start..end])
        } else {
            raw.to_owned()
        };
        self.rows.push(Line {
            local,
            disk,
            kind,
            text,
        });
    }

    fn shared<'a>(
        &mut self,
        mut lines: impl Iterator<Item = &'a str>,
        (x, y): (usize, usize),
        count: usize,
        (before, after): (bool, bool),
    ) {
        let head = if before { count.min(CONTEXT) } else { 0 };
        let tail = if after {
            (count - head).min(CONTEXT)
        } else {
            0
        };
        for (i, line) in lines.by_ref().take(head).enumerate() {
            self.line(x + i + 1, y + i + 1, 0, line, 0);
        }
        let skip = count - head - tail;
        if skip > 0 {
            self.line(0, 0, 2, &format!("Пропущено совпадающих строк · {skip}"), 0);
        }
        for (i, line) in lines.skip(skip).take(tail).enumerate() {
            let n = count - tail + i + 1;
            self.line(x + n, y + n, 0, line, 0);
        }
    }

    fn replace(&mut self, a: &[&str], b: &[&str], base: usize, change: Change) {
        let (n, m) = (change.local.len(), change.disk.len());
        self.removed += n;
        self.added += m;
        let room = MAX_ROWS - self.rows.len();
        self.truncated |= n + m > room;
        // Keep both versions visible even when the first one fills the view.
        let take = n.min(room - m.min(room / 2));
        let (x, y) = (change.local.start, change.disk.start);
        let focus = |i: usize| {
            if i < n.min(m) && a[x + i].len().max(b[y + i].len()) > MAX_BYTES {
                a[x + i]
                    .bytes()
                    .zip(b[y + i].bytes())
                    .take_while(|(l, r)| l == r)
                    .count()
            } else {
                0
            }
        };
        for i in 0..take {
            self.line(base + x + i + 1, 0, -1, a[x + i], focus(i));
        }
        for i in 0..m.min(room - take) {
            self.line(0, base + y + i + 1, 1, b[y + i], focus(i));
        }
    }
}

pub(super) fn compare(local: &str, disk: &str) -> Diff {
    let mut out = Diff::default();
    if local == disk {
        return out;
    }
    // Trim without first allocating an entry for every newline in a 4 MiB note.
    let a = local.split('\n');
    let b = disk.split('\n');
    let prefix = a.clone().zip(b.clone()).take_while(|(l, r)| l == r).count();
    let n = a.clone().count() - prefix;
    let m = b.clone().count() - prefix;
    let suffix = a
        .clone()
        .rev()
        .zip(b.clone().rev())
        .take(n.min(m))
        .take_while(|(l, r)| l == r)
        .count();
    let (n, m) = (n - suffix, m - suffix);
    out.shared(a.clone(), (0, 0), prefix, (false, true));

    let simple = n == 0 || m == 0;
    let bounded = n + m <= MAX_LINES;
    let limit = if simple || !bounded {
        MAX_ROWS
    } else {
        MAX_LINES
    };
    let left: Vec<_> = a.clone().skip(prefix).take(n.min(limit)).collect();
    let right: Vec<_> = b.skip(prefix).take(m.min(limit)).collect();
    if !simple
        && bounded
        && let Some(edits) = shortest(&left, &right)
    {
        let (mut x, mut y) = (0, 0);
        for change in edits {
            out.shared(
                left[x..change.local.start].iter().copied(),
                (prefix + x, prefix + y),
                change.local.start - x,
                (true, true),
            );
            x = change.local.end;
            y = change.disk.end;
            out.replace(&left, &right, prefix, change);
        }
    } else {
        // The counts now describe a replacement of the entire unmatched span,
        // including any common islands we did not have the budget to align.
        out.truncated |= !simple;
        out.replace(
            &left,
            &right,
            prefix,
            Change {
                local: 0..n,
                disk: 0..m,
            },
        );
    }
    out.shared(
        a.skip(prefix + n),
        (prefix + n, prefix + m),
        suffix,
        (true, false),
    );
    out
}
