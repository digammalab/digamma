//! Live Preview delegates ordinary input to Slint. Only generated delimiters can
//! be skipped or removed together. Their positions use source UTF-8 bytes.
use super::{AppWindow, State, TabManager};
use slint::{ComponentHandle, Model};
use std::{cell::RefCell, rc::Rc};

#[derive(Clone, Copy)]
struct Pair {
    start: usize,
    end: usize,
    open: char,
    close: char,
}

#[derive(Clone, Default)]
pub(super) struct Tracker(Vec<Pair>);

impl Tracker {
    pub(super) fn rebase(&mut self, offset: usize, old: &str, new: &str, typed_to: Option<usize>) {
        if self.0.is_empty() {
            return;
        }
        // Native edits report the whole cell. Anchor the common suffix at
        // the resulting caret so typing an escaped quote before another
        // quote cannot transfer ownership to the just-typed character.
        let (first, last, inserted) = if let Some(p) = typed_to {
            let Some(before) = new.get(p..).and_then(|tail| old.strip_suffix(tail)) else {
                self.0.clear();
                return;
            };
            let equal = before
                .bytes()
                .zip(new[..p].bytes())
                .take_while(|(a, b)| a == b)
                .count();
            let kept = before.floor_char_boundary(equal);
            (offset + kept, offset + before.len(), p - kept)
        } else {
            (offset, offset + old.len(), new.len())
        };
        let shift = |at: &mut usize, ch: char| {
            if *at >= last {
                *at = *at - (last - first) + inserted;
                true
            } else {
                *at + ch.len_utf8() <= first
            }
        };
        self.0
            .retain_mut(|p| shift(&mut p.start, p.open) && shift(&mut p.end, p.close));
    }

    fn remember(&mut self, pair: Pair) {
        // Bound both this list and the copies retained by document history.
        if self.0.len() == 64 {
            self.0.remove(0);
        }
        self.0.push(pair);
    }
}

fn mate(open: char) -> Option<char> {
    Some(match open {
        '(' => ')',
        '[' => ']',
        '{' => '}',
        '«' => '»',
        '„' => '“',
        '“' => '”',
        '‘' => '’',
        '"' | '\'' | '`' => open,
        _ => return None,
    })
}

fn escaped(s: &str) -> bool {
    s.bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 1
}

fn may_open(
    left: &str,
    next: Option<char>,
    open: char,
    close: char,
    code: bool,
    nested: bool,
) -> bool {
    let prev = left.chars().next_back();
    if let Some(c) = next {
        if c == close && !nested {
            return false;
        }
        if !c.is_whitespace() && !")]},.;:!?|»”’\"'`".contains(c) {
            return false;
        }
    }
    if open == '[' && left.strip_suffix('[').is_some_and(escaped) {
        return false;
    }
    // A literal second backtick passes the generated one. The third must
    // reach the native field to form a Markdown fence and start language hints.
    if open == '`' && (code || prev == Some(open) || next == Some(open)) {
        return false;
    }
    if open == '\'' && !code {
        return false; // prose apostrophes, contractions and transliteration
    }
    if matches!(open, '"' | '\'')
        && prev.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == open)
    {
        return false;
    }
    if open == close {
        let mut quoted = false;
        let mut slash = false;
        for c in left.chars() {
            if c == open && !slash {
                quoted = !quoted;
            }
            slash = c == '\\' && !slash;
        }
        if quoted {
            return false;
        }
    }
    true
}

struct Selection {
    lo: i32,
    hi: i32,
    col: i32,
    first: i32,
    last: i32,
    start: usize,
    end: usize,
    backwards: bool,
    code: bool,
}

impl State {
    fn pair_selection(&self, row: i32, col: i32, raw: &str, a: i32, p: i32) -> Option<Selection> {
        if !self.view.editing || self.view.source || a < 0 || p < 0 {
            return None;
        }
        let (lo, hi, col, first, last, base, backwards) = if self.view.marked {
            // The invisible range field contains only the selected source.
            let v = &self.view;
            if col != -1
                || raw.is_empty()
                || v.range_text != raw
                || a.min(p) != 0
                || a.max(p) as usize != raw.len()
            {
                return None;
            }
            (
                v.origin.min(v.tip),
                v.origin.max(v.tip),
                0,
                v.first_byte,
                v.last_byte,
                0,
                v.origin > v.tip,
            )
        } else {
            let block = self.view.blocks.row_data(row as usize)?;
            let cell = block.cells.row_data(col as usize)?;
            if cell.raw != raw
                || !cell.prefix.is_empty()
                || raw.get(a.min(p) as usize..a.max(p) as usize).is_none()
            {
                return None;
            }
            (
                row,
                row,
                col,
                a.min(p),
                a.max(p),
                cell.start as usize,
                a > p,
            )
        };
        let line = *self.starts.get(lo as usize)? + base;
        let start = line + usize::try_from(first).ok()?;
        let end = *self.starts.get(hi as usize)? + base + usize::try_from(last).ok()?;
        let selected = self.text.get(start..end)?;
        if (self.view.marked && selected != raw)
            || (!self.view.marked && self.text.get(line..line + raw.len())? != raw)
        {
            return None;
        }
        let mut code = false;
        for index in lo..=hi {
            let block = self.view.blocks.row_data(index as usize)?;
            if block.fence
                || block.hidden
                || block.divider
                || block.covered
                || block.meta != 0
                || block.math_first > 0
                || (block.table && self.view.marked)
            {
                return None;
            }
            code |= block.code;
        }
        Some(Selection {
            lo,
            hi,
            col,
            first,
            last,
            start,
            end,
            backwards,
            code,
        })
    }

    fn pair_key(&mut self, row: i32, col: i32, raw: &str, a: i32, p: i32, key: &str) -> bool {
        let Some(s) = self.pair_selection(row, col, raw, a, p) else {
            return false;
        };
        let left = &self.text[self.starts[s.lo as usize]..s.start];
        let right = &self.text[s.end..];
        let selected = s.start != s.end;
        let own = self.pairs.0.iter().rposition(|pair| {
            pair.end == s.end
                && pair.start + pair.open.len_utf8() <= s.start
                && self
                    .text
                    .get(pair.start..)
                    .is_some_and(|tail| tail.starts_with(pair.open))
                && right.starts_with(pair.close)
        });
        if key == "backspace" {
            let Some(pair) = own.map(|i| self.pairs.0[i]) else {
                return false;
            };
            if selected
                || pair.start + pair.open.len_utf8() != s.end
                || s.first < pair.open.len_utf8() as i32
            {
                return false;
            }
            self.splice(pair.start..s.end + pair.close.len_utf8(), "");
            self.focus(row, s.col, s.first - pair.open.len_utf8() as i32);
            self.suggest(false);
            return true;
        }
        if escaped(left) {
            return false;
        }
        let Some(open) = key.chars().next().filter(|ch| ch.len_utf8() == key.len()) else {
            return false;
        };
        if let Some(i) = own {
            let pair = self.pairs.0[i];
            if pair.close == open && (!selected || pair.start + pair.open.len_utf8() == s.start) {
                self.pairs.0.remove(i);
                self.focus(s.hi, s.col, s.last + open.len_utf8() as i32);
                return true;
            }
        }
        let Some(close) = mate(open) else {
            return false;
        };
        // A leading apostrophe can introduce a Rust lifetime, not a string.
        if !selected
            && open == '\''
            && self
                .view
                .blocks
                .row_data(s.lo as usize)
                .is_some_and(|block| block.language == "Rust")
        {
            return false;
        }
        if !selected
            && !may_open(
                left,
                right.chars().next(),
                open,
                close,
                s.code,
                own.is_some(),
            )
        {
            return false;
        }
        let inner = &self.text[s.start..s.end];
        let replacement = format!("{open}{inner}{close}");
        let bytes = open.len_utf8() as i32;
        // Record the actual native caret before the single atomic edit.
        if !self.view.marked {
            self.view.row = row;
            self.view.col = col;
            self.view.caret = p;
        }
        self.splice(s.start..s.end, &replacement);
        self.pairs.remember(Pair {
            start: s.start,
            end: s.end + open.len_utf8(),
            open,
            close,
        });
        let first = s.first + bytes;
        let last = s.last + if s.lo == s.hi { bytes } else { 0 };
        if s.lo == s.hi {
            self.focus(s.lo, s.col, if s.backwards { first } else { last });
            self.view.anchor = if s.backwards { last } else { first };
        } else if s.backwards {
            self.span(s.hi, last, s.lo, first);
        } else {
            self.span(s.lo, first, s.hi, last);
        }
        self.suggest(selected && open == '[');
        true
    }
}

pub(super) fn setup(ui: &AppWindow, tabs: &Rc<RefCell<TabManager>>) {
    let weak = ui.as_weak();
    let tabs = tabs.clone();
    ui.on_md_pair(move |token, row, col, raw, a, p, key| {
        let Some(ui) = weak.upgrade() else {
            return false;
        };
        let Ok(mut tabs) = tabs.try_borrow_mut() else {
            return false;
        };
        let Some(note) = tabs
            .shown_note_mut()
            .and_then(|session| session.markdown.as_mut())
            .filter(|note| note.view.token == token)
        else {
            return false;
        };
        let dirty = note.dirty();
        if !note.pair_key(row, col, &raw, a, p, &key) {
            return false;
        }
        note.sync(&ui);
        if dirty != note.dirty() {
            crate::show_tab_strip(&ui, &tabs);
        }
        true
    });
}
