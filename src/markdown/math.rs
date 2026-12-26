//! Rewrites LaTeX `\(…\)` and `\[…\]`, common in assistant answers, into the
//! `$…$` / `$$…$$` form the note renderer understands.

use pulldown_cmark::{Event, Options, Parser, Tag};
use std::ops::Range;

/// Ranges that must stay byte for byte: code, HTML, existing math and link
/// destinations.
fn protected(text: &str) -> Vec<Range<usize>> {
    let options = Options::ENABLE_MATH | Options::ENABLE_TABLES | Options::ENABLE_WIKILINKS;
    Parser::new_ext(text, options)
        .into_offset_iter()
        .filter_map(|(event, range)| match event {
            Event::Code(_)
            | Event::InlineMath(_)
            | Event::DisplayMath(_)
            | Event::Html(_)
            | Event::InlineHtml(_)
            | Event::Start(Tag::CodeBlock(_) | Tag::HtmlBlock) => Some(range),
            Event::Start(Tag::Link { .. } | Tag::Image { .. }) => text[range.clone()]
                .rfind("](")
                .map(|at| range.start + at..range.end),
            _ => None,
        })
        .collect()
}

/// True when the backslash at `at` starts a delimiter and is not itself escaped.
fn delimiter(bytes: &[u8], at: usize, symbol: u8) -> bool {
    bytes[at] == b'\\'
        && bytes.get(at + 1) == Some(&symbol)
        && bytes[..at]
            .iter()
            .rev()
            .take_while(|&&b| b == b'\\')
            .count()
            % 2
            == 0
}

/// `\[1\]` or `\[2, 5–7\]` is an escaped citation, not a formula.
fn citation(body: &str) -> bool {
    body.chars()
        .all(|c| c.is_ascii_digit() || c.is_whitespace() || ",;-–".contains(c))
}

/// Joins a multi-line formula: a lone `=` line would otherwise turn the line
/// above into a Markdown heading. A `%` comment needs its line break.
fn join_lines(body: &str, quoted: bool) -> String {
    let lines = body.lines().map(|line| {
        let line = line.trim();
        if quoted {
            line.strip_prefix('>').unwrap_or(line).trim_start()
        } else {
            line
        }
    });
    let commented = body.replace("\\%", "").contains('%');
    lines
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(if commented { "\n" } else { " " })
}

/// Parse the full note even for a selection: it can start inside a code fence.
pub(super) fn normalize_math(text: &str, scope: Range<usize>) -> String {
    let mut protected = protected(text);
    protected.sort_unstable_by_key(|r| r.start);
    let bytes = text.as_bytes();
    let mut result = String::new();
    let (mut copied, mut at) = (0, scope.start);
    let mut pending = None;
    let mut skip = protected.into_iter().peekable();
    while at + 1 < scope.end {
        if let Some(range) = skip.next_if(|r| r.start <= at) {
            if range.end > at {
                pending = None;
                at = range.end;
            }
            continue;
        }
        if bytes[at] == b'\n' && bytes[at + 1] == b'\n' {
            pending = None;
        }
        if bytes[at] != b'\\' {
            at += 1;
            continue;
        }
        let symbol = bytes[at + 1];
        if matches!(symbol, b'(' | b'[') && delimiter(bytes, at, symbol) {
            pending = Some((at, symbol));
        } else if let Some((start, open)) = pending
            && matches!((open, symbol), (b'(', b')') | (b'[', b']'))
            && delimiter(bytes, at, symbol)
        {
            pending = None;
            let raw = &text[start + 2..at];
            let quoted = raw.contains('\n')
                && text[..start]
                    .rsplit('\n')
                    .next()
                    .is_some_and(|s| s.trim_start().starts_with('>'));
            let body = join_lines(raw, quoted);
            if !body.is_empty() && !(open == b'[' && citation(&body)) && !body.contains('$') {
                let mark = if open == b'(' { "$" } else { "$$" };
                result.push_str(&text[copied..start]);
                result.push_str(mark);
                result.push_str(&body);
                result.push_str(mark);
                copied = at + 2;
            }
        }
        at += 1;
    }
    result.push_str(&text[copied..]);
    result
}
