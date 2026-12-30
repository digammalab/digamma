//! Decorations for the focused input. Every range addresses the unmodified
//! source string, even when CommonMark unescapes a character or decodes an entity.
use crate::InkRun;
use pulldown_cmark::{Event, Options, Parser, Tag};
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Clone, Copy, Default)]
struct Style {
    strong: bool,
    italic: bool,
    strike: bool,
    code: bool,
    link: bool,
    file: bool,
    marker: bool,
}

fn emit(out: &mut Vec<InkRun>, text: &str, range: Range<usize>, style: Style) {
    // Words are positioned independently so soft wrapping stays native.
    let mut start = range.start;
    for piece in text[range].split_inclusive(char::is_whitespace) {
        let word = piece.trim_end();
        if !word.is_empty() {
            out.push(InkRun {
                start: start as i32,
                end: (start + word.len()) as i32,
                value: word.into(),
                letters: word.graphemes(true).count() as i32,
                strong: style.strong,
                italic: style.italic,
                strike: style.strike,
                code: style.code,
                link: style.link,
                file: style.file,
                marker: style.marker,
                shade: 0,
                code_start: 0,
                code_end: 0,
            });
        }
        start += piece.len();
    }
}

pub(super) fn runs(text: &str) -> Vec<InkRun> {
    let mut out = Vec::new();
    for span in super::desk::index::tags(text) {
        let color = super::desk::index::tint(&text[span.clone()]) as i32;
        emit(&mut out, text, span, Style::default());
        if let Some(run) = out.last_mut() {
            run.shade = color + 1;
        }
    }
    if !text.contains(['*', '_', '~', '`', '[', '<']) {
        return out;
    }
    let marker = Style {
        marker: true,
        ..Default::default()
    };
    let mut style = Style::default();
    let mut stack: Vec<(Style, bool)> = Vec::new();
    let mut last = 0;
    for (event, span) in Parser::new_ext(
        text,
        Options::ENABLE_STRIKETHROUGH | Options::ENABLE_WIKILINKS,
    )
    .into_offset_iter()
    {
        match event {
            Event::Start(tag) => {
                let before = style;
                let decorated = match tag {
                    Tag::Strong => {
                        style.strong = true;
                        true
                    }
                    Tag::Emphasis => {
                        style.italic = true;
                        true
                    }
                    Tag::Strikethrough => {
                        style.strike = true;
                        true
                    }
                    Tag::Link { dest_url, .. } => {
                        style.link = true;
                        style.file = super::links::file_link(&dest_url);
                        style.strong |= style.file;
                        true
                    }
                    _ => false,
                };
                if decorated && stack.iter().all(|&(_, active)| !active) {
                    last = span.start;
                }
                stack.push((before, decorated));
            }
            Event::End(_) => {
                if let Some((before, decorated)) = stack.pop() {
                    if decorated && last < span.end {
                        emit(&mut out, text, last..span.end, marker);
                        last = span.end;
                    }
                    style = before;
                }
            }
            Event::Text(_) | Event::Code(_) | Event::InlineHtml(_) => {
                let styled = style.strong || style.italic || style.strike || style.link;
                if styled && last < span.start {
                    emit(&mut out, text, last..span.start, marker);
                }
                last = span.end;
                if matches!(event, Event::Code(_)) {
                    let s = &text[span.clone()];
                    let ticks = s.len() - s.trim_start_matches('`').len();
                    if ticks > 0 && ticks * 2 <= s.len() {
                        let body = span.start + ticks..span.end - ticks;
                        emit(&mut out, text, span.start..body.start, marker);
                        let first = out.len();
                        emit(
                            &mut out,
                            text,
                            body.clone(),
                            Style {
                                code: true,
                                ..style
                            },
                        );
                        // A span can contain several words. Only a caret inside
                        // these delimiters should activate its editing colour.
                        for run in &mut out[first..] {
                            run.code_start = body.start as i32;
                            run.code_end = body.end as i32;
                        }
                        emit(&mut out, text, body.end..span.end, marker);
                    }
                } else if styled {
                    emit(&mut out, text, span, style);
                }
            }
            _ => {}
        }
    }
    out
}
