//! Page numbers in Markdown start at one. Text offsets are UTF-8 bytes.
use super::*;
use crate::{
    DocumentSession,
    document_reader::TextRect,
    text_selection::{Anchor, Span},
};
use std::ops::Range;

pub(super) const MAX_QUOTE_BYTES: usize = 64 * 1024;
const LAYOUT_WAIT: Duration = Duration::from_secs(12);

pub(crate) struct Target {
    page: usize,
    range: Option<(Range<usize>, String)>,
    region: Option<TextRect>,
    started: Option<Instant>,
}

pub(super) fn digest(text: &str) -> String {
    paperflow_edit::hex(&paperflow_edit::digest(text.as_bytes()))
}

pub(in crate::markdown) fn url(source: &Path, note: Option<&Path>) -> String {
    if let Some(rel) = note.and_then(|path| folder::relative(path, source)) {
        let mut out = String::new();
        for b in rel.to_string_lossy().replace('\\', "/").bytes() {
            if b.is_ascii_alphanumeric() || b"/._-".contains(&b) {
                out.push(b as char);
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
        out
    } else {
        format!("digamma-book:{}", digest(&source.to_string_lossy()))
    }
}

pub(in crate::markdown) fn registered(link: &str) -> io::Result<Option<(PathBuf, String)>> {
    let Some(rest) = link.strip_prefix("digamma-book:") else {
        return Ok(None);
    };
    let (id, fragment) = rest.split_once('#').unwrap_or((rest, ""));
    let path = library::desk(|d| d.papers.keys().find(|p| digest(p) == id).map(PathBuf::from));
    let path = path.ok_or_else(|| io::Error::other("Книга не найдена в локальной библиотеке"))?;
    Ok(Some((path, fragment.into())))
}

fn number(s: &str) -> Option<usize> {
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

fn parse_range(value: &str) -> Option<(Range<usize>, String)> {
    let mut parts = value.split(',');
    let start = number(parts.next()?)?;
    let end = number(parts.next()?)?;
    let hash = parts.next()?;
    (parts.next().is_none()
        && (1..=MAX_QUOTE_BYTES).contains(&end.checked_sub(start)?)
        && hash.len() == 64
        && hash.bytes().all(|b| b.is_ascii_hexdigit()))
    .then(|| (start..end, hash.to_owned()))
}

pub(super) fn area(rect: TextRect) -> String {
    let n = |v: f32| (v * 1_000_000.).round() as u32;
    format!(
        "{},{},{},{}",
        n(rect.x),
        n(rect.y),
        n(rect.x + rect.width),
        n(rect.y + rect.height)
    )
}

fn parse_area(value: &str) -> Option<TextRect> {
    let mut fields = value.split(',');
    let mut coord = || {
        number(fields.next()?)
            .filter(|&v| v <= 1_000_000)
            .map(|v| v as f32 / 1_000_000.)
    };
    let (x, y, right, bottom) = (coord()?, coord()?, coord()?, coord()?);
    if fields.next().is_some() {
        return None;
    }
    TextRect::clipped(x, y, right - x, bottom - y)
}

pub(super) fn parse(fragment: &str) -> io::Result<Target> {
    // A bare book URL opens page one. A supplied page must be unambiguous.
    let mut fields = if fragment.is_empty() {
        "page=1"
    } else {
        fragment
    }
    .split('&');
    let invalid = || io::Error::other("Некорректная страница книги");
    let page = fields
        .next()
        .and_then(|s| s.strip_prefix("page="))
        .and_then(number)
        .and_then(|n| n.checked_sub(1))
        .ok_or_else(invalid)?;
    let mut range = None;
    let mut seen_dg = false;
    let mut region = None;
    let mut seen_box = false;
    for field in fields {
        let (key, value) = field.split_once('=').unwrap_or((field, ""));
        match key {
            "page" => return Err(invalid()),
            "box" if seen_box => region = None,
            "box" => {
                seen_box = true;
                region = parse_area(value);
            }
            // Even a malformed first dg makes a second one ambiguous.
            "dg" if seen_dg => range = None,
            "dg" => {
                seen_dg = true;
                range = parse_range(value);
            }
            _ => {}
        }
    }
    Ok(Target {
        page,
        range: if seen_box && region.is_none() {
            None
        } else {
            range
        },
        region,
        started: None,
    })
}

pub(super) fn label(source: &Path) -> String {
    file_name(source).replace(['[', ']', '\\'], " ")
}

/// The parser supplies whole inline links, never examples in code or YAML.
/// Only the URL before '#' belongs to the move, including for the original link.
pub(super) fn rebase_quotes(
    text: &mut String,
    source: &Path,
    old: &str,
    new: &str,
    links: impl Iterator<Item = Range<usize>>,
) -> bool {
    let prefix = format!("[{}, с. ", label(source));
    let original_title = format!("[Открыть {}", mdtt::book_type(source));
    let line_start = |s: &str| s.is_empty() || s.ends_with('\n');
    let mut ranges = Vec::new();
    for link in links {
        let Some((title, url)) = text[link.clone()]
            .strip_suffix(')')
            .and_then(|s| s.split_once("]("))
        else {
            continue;
        };
        let before = &text[..link.start];
        let original = title == original_title
            && url == old
            && before
                .strip_suffix("**Оригинал** · ")
                .is_some_and(line_start);
        if !original {
            // Navigation tolerates extra fields. A customized link is not
            // the exact page anchor emitted by quote(), so leave it alone.
            let Some((page, dg)) = url
                .strip_prefix(old)
                .and_then(|s| s.strip_prefix("#page="))
                .and_then(|s| s.split_once("&dg="))
            else {
                continue;
            };
            if !line_start(before)
                || title.strip_prefix(&prefix) != Some(page)
                || number(page).is_none_or(|n| n == 0)
                || !match dg.split_once("&box=") {
                    Some((range, rect)) => {
                        parse_range(range).is_some() && parse_area(rect).is_some()
                    }
                    None => parse_range(dg).is_some(),
                }
                || text[link.end..]
                    .lines()
                    .next()
                    .is_some_and(|s| !s.trim().is_empty())
            {
                continue;
            }
        }
        let start = link.start + title.len() + "](".len();
        ranges.push(start..start + old.len());
    }
    // Work backwards so earlier offsets still refer to the unmodified input.
    for r in ranges.iter().rev() {
        text.replace_range(r.clone(), new);
    }
    !ranges.is_empty()
}

pub(super) fn quote(s: &DocumentSession, note: Option<&Path>) -> Result<String, String> {
    quote_from(s, note, &collection::managed(&s.resolved_path))
}

pub(super) fn quote_from(
    s: &DocumentSession,
    note: Option<&Path>,
    source: &Path,
) -> Result<String, String> {
    if s.count == 0 {
        return Err("Дождитесь открытия книги".into());
    }
    let mut page = s.current_page.max(1);
    let mut text = String::new();
    let mut target = String::new();
    if let Some(span) = &s.selection.selected {
        if span.start.page != span.end.page {
            return Err("Для точной цитаты выделите фрагмент на одной странице".into());
        }
        let layout = s
            .selection
            .layouts
            .get(&span.start.page)
            .and_then(|r| r.as_ref().ok()?.as_ref())
            .ok_or("Вернитесь к выделению и дождитесь текста страницы")?;
        let r = span.start.range.start..span.end.range.end;
        let value = layout
            .text
            .get(r.clone())
            .filter(|v| !v.trim().is_empty())
            .ok_or("Выделите текст повторно")?;
        if value.len() > MAX_QUOTE_BYTES {
            return Err("Выделите фрагмент до 64 КиБ".into());
        }
        if span.start.page >= s.count {
            return Err("Страница выделения отсутствует".into());
        }
        page = span.start.page + 1;
        target = format!("&dg={},{},{}", r.start, r.end, digest(value));
        for line in value.lines() {
            text.push_str("> ");
            for ch in line.chars() {
                if "\\[]*_$\x60<>#~|".contains(ch) {
                    text.push('\\');
                }
                text.push(ch);
            }
            text.push('\n');
        }
        text.push('\n');
    }
    let link = url(source, note);
    let label = label(source);
    Ok(format!(
        "{text}[{label}, с. {page}]({link}#page={page}{target})\n"
    ))
}

pub(in crate::markdown) fn follow(
    ui: &AppWindow,
    tabs: &RefCell<TabManager>,
    visible: &RenderViewport,
    tx: &std::sync::mpsc::Sender<crate::WorkerRequest>,
    path: PathBuf,
    fragment: &str,
) -> io::Result<()> {
    if !path.is_file() || !crate::is_document_path(&path) || supported(&path) {
        return Err(io::Error::other("Локальная книга не найдена"));
    }
    let target = parse(fragment)?;
    // Keep local DjVu marks in the originating tab. For PDFs, follow the
    // actual library path even if a previous attempt to adopt it failed.
    let origin = tabs
        .borrow()
        .active()
        .filter(|s| {
            s.side_note.is_some()
                && s.format == Some(crate::DocumentFormat::Djvu)
                && collection::managed(&s.resolved_path) == path
        })
        .map(|s| s.path.clone());
    crate::open_path(ui, tabs, tx, visible, origin.unwrap_or(path));
    if let Some(s) = tabs.borrow_mut().active_mut() {
        if s.count > 0 {
            crate::navigation::record(s, ui);
        }
        s.selection.clear();
        s.citation = Some(target);
        crate::paint_selection(ui, s);
    }
    Ok(())
}

pub(crate) fn restore(ui: &AppWindow, s: &mut DocumentSession) {
    if s.citation.is_some() {
        restore_at(ui, s, Instant::now());
    }
}

fn restore_at(ui: &AppWindow, s: &mut DocumentSession, now: Instant) {
    let Some(target) = s.citation.as_mut() else {
        return;
    };
    if s.open_error.is_some() || s.selection.drag.is_some() || s.selection.selected.is_some() {
        s.citation = None;
        return;
    }
    if s.format.is_none() {
        return;
    }
    let page = target.page;
    if page >= s.count {
        ui.set_status_alert(true);
        ui.set_status_text("Страница по ссылке отсутствует".into());
        s.citation = None;
        return;
    }
    let Some(started) = target.started else {
        target.started = Some(now);
        s.jump_to = Some(page);
        s.jump_rect = None;
        if target.range.is_none() {
            s.citation = None;
        }
        return;
    };
    let expired = now.saturating_duration_since(started) >= LAYOUT_WAIT;
    if !expired && !s.selection.layouts.contains_key(&page) {
        return;
    }
    let region = target.region;
    let Some((range, hash)) = s.citation.take().and_then(|v| v.range) else {
        return;
    };
    if !expired
        && let Some(Ok(Some(layout))) = s.selection.layouts.get(&page)
        && layout
            .text
            .get(range.clone())
            .is_some_and(|text| digest(text).eq_ignore_ascii_case(&hash))
    {
        if let Some(rect) = region {
            s.selection.cited_area = Some((page, rect));
            s.jump_rect = Some(rect);
        } else {
            let anchor = Anchor { page, range };
            s.selection.selected = Some(Span::between(&anchor, &anchor));
            s.jump_rect = s.selection.rects(page).first().copied();
        }
        s.jump_to = Some(page);
        s.selection.message = format!("Цитата · с. {}", page + 1);
    } else if expired {
        s.selection.message = "Не удалось дождаться текста страницы".into();
    } else {
        s.selection.message = "Точный фрагмент не найден · текст мог измениться".into();
    }
    crate::paint_selection(ui, s);
}
