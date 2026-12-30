//! Block commands keep the original spelling, indentation, and UTF-8 byte offsets.
use super::*;

pub(super) fn fence_label(raw: &str) -> Option<std::ops::Range<usize>> {
    let first = raw.find(['`', '~'])?;
    let mark = raw.as_bytes()[first];
    let ticks = raw[first..].bytes().take_while(|c| *c == mark).count();
    if ticks < 3 {
        return None;
    }
    let rest = raw[first + ticks..].trim_start();
    let start = raw.len() - rest.len();
    Some(start..start + rest.find(char::is_whitespace).unwrap_or(rest.len()))
}

impl State {
    fn code_text(&self, head: i32) -> Option<String> {
        let start = usize::try_from(head).ok()?;
        if !self.view.blocks.row_data(start)?.code_head {
            return None;
        }
        let mut lines = Vec::new();
        for i in start + 1..self.view.blocks.row_count() {
            let row = self.view.blocks.row_data(i)?;
            if row.fence || !row.code {
                break;
            }
            lines.push(callout::strip_quotes(&row.raw, row.quotes).to_owned());
        }
        Some(lines.join("\n"))
    }

    pub(super) fn copy_code(&mut self, head: i32) {
        if self.render_at.is_some() {
            self.render();
        }
        let Some(body) = self.code_text(head) else {
            return;
        };
        self.view.status = if body.is_empty() {
            "В блоке нет кода"
        } else if arboard::Clipboard::new()
            .and_then(|mut c| c.set_text(body))
            .is_ok()
        {
            "Код скопирован"
        } else {
            "Не удалось скопировать код"
        }
        .into();
    }

    pub(super) fn select_language(&mut self, row: i32) {
        let Some(b) = self.view.blocks.row_data(row as usize) else {
            return;
        };
        if b.code_head
            && let Some(range) = fence_label(&b.raw)
        {
            self.focus(row, 0, range.end as i32);
            self.view.anchor = range.start as i32;
        }
    }

    pub(super) fn insert_code(&mut self, row: i32, a: i32, p: i32) {
        if self.render_at.is_some() {
            self.render();
        }
        let Some(block) = self.view.blocks.row_data(row as usize) else {
            return;
        };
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
        if (lo..=hi).any(|i| {
            self.view
                .blocks
                .row_data(i)
                .is_some_and(|b| b.table || b.meta != 0 || b.code || b.math_first > 0)
        }) {
            self.view.status = "Выберите обычный текст для блока кода".into();
            return;
        }
        let mut left = self.starts[lo];
        let mut right = self.starts.get(hi + 1).map_or(self.text.len(), |i| i - 1);
        if self.view.marked {
            if self.view.precise {
                left += self.view.first_byte.max(0) as usize;
                right = self.starts[hi] + self.view.last_byte.max(0) as usize;
            }
        } else {
            let at = |n: i32| {
                block
                    .raw
                    .floor_char_boundary((n.max(0) as usize).min(block.raw.len()))
            };
            right = left + at(a.max(p));
            left += at(a.min(p));
        }
        let Some(body) = self.text.get(left..right) else {
            return;
        };
        let before = if left > self.starts[lo] { "\n" } else { "" };
        let after = if right < self.text.len() && !self.text[right..].starts_with('\n') {
            "\n"
        } else {
            ""
        };
        let max_run = body.split(|c| c != '`').map(str::len).max().unwrap_or(0);
        let fence = "`".repeat((max_run + 1).max(3));
        let content = format!("{before}{fence}\n{body}\n{fence}{after}");
        self.splice(left..right, &content);
        self.focus(
            (lo + usize::from(!before.is_empty())) as i32,
            0,
            fence.len() as i32,
        );
        self.view.status = "Укажите язык, например python или rust, и нажмите Enter".into();
    }

    pub(super) fn format_code(&mut self, cmd: &str, row: i32, caret: i32) {
        if self.render_at.is_some() {
            self.render();
        }
        let (origin, tip) = if self.view.marked {
            (self.view.origin, self.view.tip)
        } else {
            (row, row)
        };
        let (lo, hi) = (origin.min(tip) as usize, origin.max(tip) as usize);
        if hi >= self.starts.len() {
            return;
        }
        let mut lines = Vec::new();
        for i in lo..=hi {
            let Some(b) = self.view.blocks.row_data(i) else {
                return;
            };
            if b.fence || !b.code || b.language.is_empty() {
                return;
            }
            lines.push(b);
        }
        let comment = if cmd == "code-comment" {
            let Some(prefix) = syntax::line_comment(&lines[0].language) else {
                self.view.status = "Для этого языка нет однострочного комментария".into();
                return;
            };
            Some(prefix)
        } else {
            None
        };
        let uncomment = comment.is_some_and(|prefix| {
            lines.iter().all(|b| {
                let content = callout::strip_quotes(&b.raw, b.quotes).trim_start();
                content.is_empty() || content.starts_with(prefix)
            })
        });
        let mut pos = caret.max(0) as usize;
        let mut output = String::new();
        for (i, b) in lines.iter().enumerate() {
            if i > 0 {
                output.push('\n');
            }
            let body = callout::strip_quotes(&b.raw, b.quotes);
            let text = body.trim_start_matches([' ', '\t']);
            if text.is_empty() {
                output.push_str(&b.raw);
                continue;
            }
            let mut line = b.raw.to_string();
            if let Some(prefix) = comment {
                let at = line.len() - text.len();
                if uncomment {
                    let n = prefix.len() + usize::from(text[prefix.len()..].starts_with(' '));
                    line.replace_range(at..at + n, "");
                    if pos > at {
                        pos = pos.saturating_sub(n).max(at);
                    }
                } else {
                    line.insert_str(at, &format!("{prefix} "));
                    if pos >= at {
                        pos += prefix.len() + 1;
                    }
                }
            } else {
                let at = line.len() - body.len();
                if cmd == "code-indent" {
                    line.insert_str(
                        at,
                        if body.starts_with('\t') || b.language == "Go" {
                            "\t"
                        } else {
                            "    "
                        },
                    );
                } else {
                    let n = if body.starts_with('\t') {
                        1
                    } else {
                        body.bytes().take(4).take_while(|c| *c == b' ').count()
                    };
                    line.replace_range(at..at + n, "");
                }
            }
            output.push_str(&line);
        }
        self.splice(
            self.starts[lo]..self.starts[hi] + lines.last().unwrap().raw.len(),
            &output,
        );
        if lo == hi {
            self.focus(row, 0, pos as i32);
        } else {
            self.mark(origin, tip);
        }
    }

    pub(super) fn exit_code(&mut self, row: i32) {
        if self.render_at.is_some() {
            self.render();
        }
        for i in row as usize..self.starts.len() {
            let Some(block) = self.view.blocks.row_data(i) else {
                return;
            };
            if !block.code || (i != row as usize && block.code_head) {
                break;
            }
            if block.code_tail {
                if i + 1 == self.starts.len() {
                    self.splice(self.text.len()..self.text.len(), "\n");
                }
                self.focus((i + 1) as i32, 0, 0);
                return;
            }
        }
        self.view.status = "Сначала закройте блок кода".into();
    }

    pub(super) fn code_enter(&mut self, row: i32, b: &NoteBlock, left: usize, right: usize) {
        let index = row as usize;
        let start = self.starts[index];
        let before = &b.raw[..left];
        let after = &b.raw[right..];
        let bare = callout::strip_quotes(before, b.quotes);
        let base = &before[..before.len() - bare.trim_start().len()];
        if b.code_head
            && left == b.raw.len()
            && let Some(range) = fence_label(before)
        {
            if self
                .view
                .blocks
                .row_data(index + 1)
                .is_some_and(|r| r.code && !r.fence)
            {
                self.focus(row + 1, 0, base.len() as i32);
                return;
            }
            // Complete a new fence only at end of input. An existing suffix
            // may be intentional code and must not be moved outside the block.
            if index + 1 == self.starts.len() {
                let mark = before.find(['`', '~']).unwrap();
                let end = before[mark..range.start].trim_end();
                self.splice(
                    start + left..start + right,
                    &format!("\n{base}\n{base}{end}"),
                );
                self.focus(row + 1, 0, base.len() as i32);
                return;
            }
        }
        let open = before.trim_end().chars().last();
        let extra = !b.fence
            && (matches!(open, Some('{' | '[' | '('))
                || (b.language == "Python" && open == Some(':')));
        let pair = extra
            && matches!(
                (open, after.trim_start().chars().next()),
                (Some('{'), Some('}')) | (Some('['), Some(']')) | (Some('('), Some(')'))
            );
        let unit = if base.ends_with('\t') || b.language == "Go" {
            "\t"
        } else {
            "    "
        };
        let prefix = format!("{base}{}", if extra { unit } else { "" });
        let mut insert = format!("\n{prefix}");
        if pair {
            insert.push('\n');
            insert.push_str(base);
        }
        self.splice(start + left..start + right, &insert);
        self.focus(row + 1, 0, prefix.len() as i32);
    }

    pub(super) fn code_tab(
        &mut self,
        row: i32,
        b: &NoteBlock,
        left: usize,
        right: usize,
        out: bool,
    ) {
        let start = self.starts[row as usize];
        let raw = b.raw.as_str();
        let body = callout::strip_quotes(raw, b.quotes);
        let base = raw.len() - body.len();
        if out {
            let n = if body.starts_with('\t') {
                1
            } else {
                body.bytes().take(4).take_while(|c| *c == b' ').count()
            };
            if n > 0 {
                self.splice(start + base..start + base + n, "");
                self.focus(row, 0, left.saturating_sub(n).max(base) as i32);
            }
        } else {
            let unit = if body.starts_with('\t') || b.language == "Go" {
                "\t"
            } else {
                "    "
            };
            self.splice(start + left..start + right, unit);
            self.focus(row, 0, (left + unit.len()) as i32);
        }
    }
}
