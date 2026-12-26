//! Internal note links are resolved locally. Never invoke a shell or web handler.
use super::*;

pub(super) fn decoded(s: &str) -> io::Result<String> {
    let mut out = Vec::new();
    let mut bytes = s.bytes();
    while let Some(c) = bytes.next() {
        if c == b'%' {
            let mut probe = bytes.clone();
            if let (Some(a), Some(b)) = (probe.next(), probe.next())
                && let (Some(hi), Some(lo)) = ((a as char).to_digit(16), (b as char).to_digit(16))
            {
                out.push((hi * 16 + lo) as u8);
                bytes = probe;
                continue;
            }
        }
        out.push(c);
    }
    String::from_utf8(out).map_err(|_| io::Error::other("Некорректная ссылка UTF-8"))
}

// Presentation only. Navigation still validates the destination in follow().
pub(super) fn file_link(link: &str) -> bool {
    if link.starts_with("digamma-book:") {
        return true;
    }
    let dest = link.split('#').next().unwrap_or_default();
    let Ok(s) = decoded(dest) else {
        return false;
    };
    let path = Path::new(&s);
    !s.is_empty()
        && !s.contains([':', '?', '*', '\0'])
        && !s.starts_with(['/', '\\'])
        && !s.ends_with(['/', '\\'])
        && (path.extension().is_none() || supported(path) || crate::is_document_path(path))
}

pub(super) fn resolve(base: Option<&Path>, link: &str) -> io::Result<(Option<PathBuf>, String)> {
    let (path, heading) = link.split_once('#').unwrap_or((link, ""));
    let heading = decoded(heading.trim())?;
    let path = decoded(path.trim())?.replace('\\', "/");
    if path.is_empty() {
        return Ok((None, heading));
    }
    if path.contains([':', '?', '*', '\0']) || path.starts_with('/') || path.ends_with('/') {
        return Err(io::Error::other(
            "Поддерживаются только относительные ссылки на заметки Markdown",
        ));
    }
    let folder = base
        .and_then(Path::parent)
        .ok_or_else(|| io::Error::other("Сохраните заметку перед переходом к соседним файлам"))?;
    let mut result = folder.to_owned();
    for piece in path.split('/') {
        match piece {
            "" | "." => {}
            ".." => {
                if !result.pop() {
                    return Err(io::Error::other("Неверный путь к заметке"));
                }
            }
            _ => result.push(piece),
        }
    }
    if !supported(&result) && !crate::is_document_path(&result) {
        let md = result.with_added_extension("md");
        let markdown = result.with_added_extension("markdown");
        result = if !md.is_file() && markdown.is_file() {
            markdown
        } else {
            md
        };
    }
    if !result.is_file() {
        return Err(io::Error::other(format!("Заметка не найдена · {path}")));
    }
    Ok((Some(result), heading))
}

fn slug(text: &str) -> String {
    text.to_lowercase()
        .split(|c: char| c.is_whitespace() || c == '-')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

fn heading_index(rows: &ModelRc<NoteBlock>, heading: &str) -> Option<usize> {
    let target = slug(heading);
    rows.iter()
        .position(|b| b.level > 0 && slug(&b.value) == target)
}

pub(super) fn follow(
    ui: &AppWindow,
    tabs: &RefCell<TabManager>,
    visible: &RenderViewport,
    worker: &std::sync::mpsc::Sender<crate::WorkerRequest>,
    link: &str,
) -> io::Result<()> {
    if let Some((path, target)) = desk::citation::registered(link)? {
        return desk::citation::follow(ui, tabs, visible, worker, path, &target);
    }
    let (path, heading) = {
        let st = tabs.borrow();
        let Some(n) = st.active().and_then(|s| s.markdown.as_ref()) else {
            return Ok(());
        };
        resolve(n.file.path.as_deref(), link)?
    };
    if let Some(path) = path {
        if !supported(&path) {
            return desk::citation::follow(ui, tabs, visible, worker, path, &heading);
        }
        folder::linked(ui, tabs, visible, path)?
    }
    let mut st = tabs.borrow_mut();
    let Some(n) = st.active_mut().and_then(|s| s.markdown.as_mut()) else {
        return Ok(());
    };
    if n.render_at.is_some() {
        n.render()
    }
    if !heading.is_empty() {
        let Some(row) = heading_index(&n.view.blocks, &heading) else {
            return Err(io::Error::other(format!("Раздел не найден · {heading}")));
        };
        n.view.source = false;
        n.focus(row as i32, 0, 0);
        n.view.status = format!("§ {heading}").into();
        n.sync(ui);
    }
    Ok(())
}
