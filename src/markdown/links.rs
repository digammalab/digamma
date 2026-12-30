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
    let chosen = base.and_then(folder::configured);
    resolve_in(base, link, chosen.as_deref())
}

const OUTSIDE: &str = "Заметка за пределами текущей папки. Выберите общую папку обеих заметок через «Открыть папку Markdown…».";

pub(super) fn checked_note(root: &Path, path: &Path) -> io::Result<PathBuf> {
    // Resolve directory junctions and file symlinks before opening a tab.
    let real = path.canonicalize()?;
    if !supported(&real) || !folder::contains(&root.canonicalize()?, &real) {
        return Err(io::Error::other(OUTSIDE));
    }
    Ok(real)
}

// Indexing runs on a worker without the UI thread's folder preferences.
pub(super) fn resolve_in(
    base: Option<&Path>,
    link: &str,
    chosen: Option<&Path>,
) -> io::Result<(Option<PathBuf>, String)> {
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
    let (base, folder) = base
        .and_then(|p| Some((p, p.parent()?)))
        .ok_or_else(|| io::Error::other("Сохраните заметку перед переходом к соседним файлам"))?;
    let book = crate::is_document_path(Path::new(&path)) && !supported(Path::new(&path));
    let root = folder::scope(base, chosen);
    let mut result = folder.to_owned();
    for piece in path.split('/') {
        match piece {
            "" | "." => {}
            ".." => {
                if !book && result == root {
                    return Err(io::Error::other(OUTSIDE));
                }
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
    if !book {
        result = checked_note(&root, &result)?;
    }
    Ok((Some(result), heading))
}

// A bare book name in a wiki link may refer to a source in a different folder.
pub(super) fn note_target(n: &State, link: &str) -> io::Result<(Option<PathBuf>, String)> {
    let (name, fragment) = link.split_once('#').unwrap_or((link, ""));
    if crate::is_document_path(Path::new(name))
        && !supported(Path::new(name))
        && let Some(key) = n.paper_key()
    {
        let book = Path::new(&key);
        let bare = book.file_name() == Some(std::ffi::OsStr::new(&decoded(name)?));
        let draft_link = n.untitled()
            && desk::citation::url(book, Some(&desk::mdtt::suggested_note(book))) == name;
        if bare || draft_link {
            return Ok((Some(key.into()), decoded(fragment)?));
        }
    }
    resolve(n.file.path.as_deref(), link)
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
        let Some(n) = st.shown_note().and_then(|s| s.markdown.as_ref()) else {
            return Ok(());
        };
        note_target(n, link)?
    };
    if let Some(path) = path {
        if !supported(&path) {
            return desk::citation::follow(ui, tabs, visible, worker, path, &heading);
        }
        super::open(ui, tabs, visible, Some(path))?
    }
    let mut st = tabs.borrow_mut();
    let Some(n) = st.shown_note_mut().and_then(|s| s.markdown.as_mut()) else {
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
        n.leave_planner();
        n.reveal_section(row);
        n.focus(row as i32, 0, 0);
        n.view.status = format!("§ {heading}").into();
        n.sync(ui);
    }
    Ok(())
}
