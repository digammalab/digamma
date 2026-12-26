//! Page numbers in Markdown start at one. Text offsets are UTF-8 bytes.
use super::*;
use crate::{
    DocumentSession,
    text_selection::{Anchor, Span},
};
use std::ops::Range;

pub(crate) struct Target {
    page: usize,
    range: Option<(Range<usize>, String)>,
    started: Option<Instant>,
}

fn digest(text: &str) -> String {
    paperflow_edit::hex(&paperflow_edit::digest(text.as_bytes()))
}

pub(super) fn url(source: &Path, note: Option<&Path>) -> String {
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

pub(super) fn parse(fragment: &str) -> io::Result<Target> {
    let mut fields = fragment.split('&');
    let page = fields
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("page=1")
        .strip_prefix("page=")
        .and_then(|s| s.parse::<usize>().ok())
        .and_then(|n| n.checked_sub(1))
        .ok_or_else(|| io::Error::other("Некорректная страница книги"))?;
    let range = fields.find_map(|field| {
        let mut parts = field.strip_prefix("dg=")?.split(',');
        let start = parts.next()?.parse::<usize>().ok()?;
        let end = parts.next()?.parse::<usize>().ok()?;
        let hash = parts.next()?;
        (start < end && hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| (start..end, hash.to_owned()))
    });
    Ok(Target {
        page,
        range,
        started: None,
    })
}

pub(super) fn quote(s: &DocumentSession, note: Option<&Path>) -> Result<String, String> {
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
        if value.len() > 65536 {
            return Err("Выделите фрагмент до 64 КиБ".into());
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
    let link = url(&s.resolved_path, note);
    let label = file_name(&s.resolved_path).replace(['[', ']', '\\'], " ");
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
    crate::open_path(ui, tabs, tx, visible, path);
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
    let Some(target) = s.citation.as_mut() else {
        return;
    };
    if s.open_error.is_some() {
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
        target.started = Some(Instant::now());
        s.jump_to = Some(page);
        s.jump_rect = None;
        if target.range.is_none() {
            s.citation = None;
        }
        return;
    };
    if s.selection.drag.is_some() || s.selection.selected.is_some() {
        s.citation = None;
        return;
    }
    if !s.selection.layouts.contains_key(&page) && started.elapsed() < Duration::from_secs(12) {
        return;
    }
    let Some((range, hash)) = s.citation.take().and_then(|v| v.range) else {
        return;
    };
    if let Some(Ok(Some(layout))) = s.selection.layouts.get(&page)
        && layout
            .text
            .get(range.clone())
            .is_some_and(|text| digest(text) == hash)
    {
        let anchor = Anchor { page, range };
        s.selection.selected = Some(Span::between(&anchor, &anchor));
        s.jump_rect = s.selection.rects(page).first().copied();
        s.jump_to = Some(page);
        s.selection.message = format!("Цитата · с. {}", page + 1);
    } else {
        s.selection.message = "Точный фрагмент не найден · текст мог измениться".into();
    }
    crate::paint_selection(ui, s);
}
