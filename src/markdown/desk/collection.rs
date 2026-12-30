//! Books outside the active collection stay intact. Only the copy is linked.
use super::*;
use std::fs;

// Keep the external path out of a portable library. Replacing the external
// file creates a new edition instead of redirecting existing page anchors.
fn edition(path: &Path) -> io::Result<String> {
    let m = path.metadata()?;
    let stamp = format!("{:?}\0{}\0{:?}", path, m.len(), m.modified()?);
    Ok(paperflow_edit::hex(&paperflow_edit::digest(
        stamp.as_bytes(),
    )))
}

fn imported(id: &str) -> Option<PathBuf> {
    library::desk(|d| {
        d.papers
            .iter()
            .find(|(_, p)| p.import_id == id)
            .map(|(k, _)| PathBuf::from(k))
    })
}

pub(in crate::markdown) fn managed(path: &Path) -> PathBuf {
    if let Some(root) = library::vault_root()
        && !path.starts_with(&root)
        && let Ok(id) = edition(path)
        && let Some(local) = imported(&id)
    {
        return local;
    }
    path.to_owned()
}

fn local_file(root: &Path, path: &Path) -> bool {
    path.starts_with(root) && path.is_file() && path.canonicalize().is_ok_and(|p| p == path)
}

pub(super) fn import(path: &Path) -> Result<PathBuf, String> {
    let Some(root) = library::vault_root() else {
        return Ok(path.to_owned());
    };
    let path = path.canonicalize().map_err(|e| e.to_string())?;
    if !path.is_file() || !crate::is_document_path(&path) || supported(&path) {
        return Err("Для импорта выберите PDF или DjVu.".into());
    }
    let mut id = String::new();
    let mut staged = None;
    let dest = if path.starts_with(&root) {
        if library::hidden(&root, &path) {
            return Err("Книга находится в служебном каталоге.".into());
        }
        path
    } else {
        id = edition(&path).map_err(|e| e.to_string())?;
        if let Some(existing) = imported(&id) {
            if local_file(&root, &existing) {
                return Ok(existing);
            }
            return Err(format!(
                "Верните книгу в библиотеку и проверьте связи · {}",
                folder::display(&existing)
            ));
        }
        let name = path.file_stem().unwrap_or_default().to_string_lossy();
        let ext = path.extension().unwrap_or_default().to_string_lossy();
        let name = name.trim_start_matches('.');
        let name = if name.is_empty() { "Книга" } else { name };
        let dest = (1..=1000)
            .map(|i| {
                if i == 1 {
                    root.join(format!("{name}.{ext}"))
                } else {
                    root.join(format!("{name} ({i}).{ext}"))
                }
            })
            .find(|p| {
                matches!(p.try_exists(), Ok(false))
                    && !library::desk(|d| d.papers.contains_key(p.to_string_lossy().as_ref()))
            })
            .ok_or("Не удалось подобрать имя для книги.")?;
        let mut input = fs::File::open(&path).map_err(|e| e.to_string())?;
        let mut tmp = tempfile::NamedTempFile::new_in(&root).map_err(|e| e.to_string())?;
        io::copy(&mut input, &mut tmp)
            .and_then(|_| tmp.as_file().sync_all())
            .map_err(|e| format!("Не удалось скопировать книгу · {e}"))?;
        if edition(&path).as_ref().ok() != Some(&id) {
            return Err("Во время импорта книга изменилась.".into());
        }
        staged = Some(tmp);
        dest
    };
    let key = dest.to_string_lossy().into_owned();
    if library::desk(|d| d.papers.contains_key(&key)) {
        return Ok(dest);
    }
    let mut paper = default_paper(&key);
    paper.import_id = id;
    let publish = library::prepare_desk(|d| {
        d.papers.insert(key, paper);
    })?;
    if let Some(tmp) = staged {
        tmp.persist_noclobber(&dest)
            .map_err(|e| e.error.to_string())?;
    }
    publish().map_err(|e| format!("Книга в папке. Обновите связи библиотеки · {e}"))?;
    Ok(dest)
}

// Only rewrite local targets parsed as actual links. Code examples, external
// URLs, anchors, titles and inline formatting never go through a text replace.
fn rebase_links(
    text: &str,
    note: &Path,
    new_note: &Path,
    from: &Path,
    to: &Path,
    root: &Path,
) -> String {
    use pulldown_cmark::{Event, LinkType, Options, Parser, Tag};
    let mut edits = Vec::new();
    let opts = Options::ENABLE_WIKILINKS
        | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS
        | Options::ENABLE_MATH
        | Options::ENABLE_TABLES;
    for (event, span) in Parser::new_ext(text, opts).into_offset_iter() {
        let Event::Start(
            Tag::Link {
                link_type,
                dest_url,
                ..
            }
            | Tag::Image {
                link_type,
                dest_url,
                ..
            },
        ) = event
        else {
            continue;
        };
        let url = dest_url.split('#').next().unwrap_or_default();
        let Ok(name) = links::decoded(url) else {
            continue;
        };
        if name.is_empty() || name.contains([':', '?', '\0']) || name.starts_with(['/', '\\']) {
            continue;
        }
        let raw = &text[span.clone()];
        let offset = match link_type {
            LinkType::Inline => raw.rfind("](").map(|pos| pos + 2),
            LinkType::WikiLink { .. } => raw.find("[[").map(|pos| pos + 2),
            _ => None,
        };
        let Some(offset) = offset.filter(|&o| raw[o..].starts_with(url)) else {
            continue;
        };
        let mut path = note.parent().unwrap().join(name);
        if !path.exists() && path.with_added_extension("md").is_file() {
            path = path.with_added_extension("md");
        }
        let Ok(path) = path.canonicalize() else {
            continue;
        };
        if !local_file(root, &path) || (path != from && note == new_note) {
            continue;
        }
        let new_path = if path == from { to } else { path.as_path() };
        let new_url = citation::url(new_path, Some(new_note));
        if new_url != url {
            edits.push((
                span.start + offset..span.start + offset + url.len(),
                new_url,
            ));
        }
    }
    let mut result = text.to_owned();
    edits.sort_unstable_by_key(|(r, _)| r.start);
    for (range, new) in edits.into_iter().rev() {
        result.replace_range(range, &new);
    }
    result
}

fn copy_book(from: &Path, to: &Path) -> io::Result<()> {
    if fs::hard_link(from, to).is_ok() {
        return Ok(());
    }
    let mut copy = tempfile::NamedTempFile::new_in(to.parent().unwrap())?;
    io::copy(&mut fs::File::open(from)?, &mut copy)?;
    copy.as_file().sync_all()?;
    copy.persist_noclobber(to).map_err(|e| e.error)?;
    Ok(())
}

struct Rewrite {
    path: PathBuf,
    file: Note,
    old: String,
    new: String,
}

fn update_index(data: &mut library::DeskData, from: &Path, to: &Path) {
    let old = from.to_string_lossy();
    let new = to.to_string_lossy().into_owned();
    if let Some(paper) = data.papers.remove(old.as_ref()) {
        data.papers.insert(new.clone(), paper);
    }
    if let Some(icon) = data.icons.remove(old.as_ref()) {
        data.icons.insert(new, icon);
    }
    for p in data.papers.values_mut() {
        if p.note.as_deref() == Some(from) {
            p.note = Some(to.to_owned());
        }
    }
}

// Reserve the index before touching any document. Keep the old source until
// both the new file and all backlinks have been written successfully.
fn relocate(tabs: &TabManager, from: &Path, dir: &Path) -> Result<(PathBuf, Vec<Rewrite>), String> {
    let root = library::vault_root().ok_or("Сначала откройте библиотеку")?;
    if !local_file(&root, from)
        || !crate::is_document_path(from)
        || library::hidden(&root, from)
        || !dir.starts_with(&root)
        || !dir.is_dir()
        || library::hidden(&root, dir)
        || !dir.canonicalize().is_ok_and(|p| p == dir)
    {
        return Err("Папка или файл изменились. Обновите дерево.".into());
    }
    let to = dir.join(from.file_name().unwrap());
    if to == from {
        return Ok((to, vec![]));
    }
    let before = library::desk(Clone::clone);
    if to.try_exists().map_err(|e| e.to_string())?
        || tabs.index_for_path(&to).is_some()
        || before.papers.contains_key(to.to_string_lossy().as_ref())
        || before.papers.values().any(|p| p.note.as_ref() == Some(&to))
    {
        return Err("Имя уже занято. Выберите другую папку.".into());
    }
    if !supported(from)
        && (tabs.index_for_path(from).is_some()
            || sessions(tabs)
                .any(|s| s.markdown.as_ref().and_then(|n| n.paper.as_deref()) == from.to_str()))
    {
        return Err("Закройте вкладку этой книги и сохраните её черновик перед переносом.".into());
    }
    let mut updates = vec![];
    let related: BTreeMap<PathBuf, PathBuf> = before
        .papers
        .iter()
        .filter_map(|(book, p)| Some((p.note.clone()?, PathBuf::from(book))))
        .collect();
    let direct = before
        .papers
        .get(from.to_string_lossy().as_ref())
        .and_then(|p| p.note.as_ref());
    let mut notes = BTreeSet::new();
    if !folder::visit(&root, |p| {
        notes.insert(p);
        true
    }) {
        return Err(
            "Не удалось проверить все ссылки. Проверьте доступ к папкам библиотеки.".into(),
        );
    }
    if direct.is_some_and(|p| !notes.contains(p)) || supported(from) && !notes.contains(from) {
        return Err("Сначала восстановите связанный конспект.".into());
    }
    let mut total = 0usize;
    let original = edition(from).map_err(|e| e.to_string())?;
    for path in notes {
        if !local_file(&root, &path) {
            return Err("Папка изменилась во время переноса".into());
        }
        let moving = path == from;
        let (file, old) =
            Note::read(path.clone()).map_err(|e| format!("{} · {e}", file_name(&path)))?;
        let new_note = if moving { &to } else { &path };
        let mut new = rebase_links(&old, &path, new_note, from, &to, &root);
        if let Some(book) = related.get(&path)
            && (moving || book == from)
            && let Some(changed) = mdtt::relocate_pair(
                &new,
                book,
                if book == from { &to } else { book },
                Some(&path),
                new_note,
            )
        {
            new = changed;
        }
        let current = tabs
            .index_for_path(&path)
            .and_then(|i| tabs.session_at(i))
            .and_then(|s| s.markdown.as_ref());
        if let Some(n) = current
            && (n.dirty() || n.file.original != file.original)
            && (moving
                || new != old
                || direct == Some(&path)
                || rebase_links(&n.text, &path, new_note, from, &to, &root) != n.text.as_str())
        {
            return Err(format!(
                "Сохраните изменения или откройте «{}» заново перед переносом.",
                file_name(&path)
            ));
        }
        if !moving && new == old {
            continue;
        }
        total += old.len() + new.len() + file.original.len();
        if total > 128 * 1024 * 1024 {
            return Err("Слишком много связанных заметок для одного переноса.".into());
        }
        updates.push(Rewrite {
            path,
            file,
            old,
            new,
        });
    }
    let publish = library::prepare_desk(|d| update_index(d, from, &to))?;
    let old_bytes = if let Some(note) = updates.iter_mut().find(|r| r.path == from) {
        let bytes = note.file.original.clone();
        note.file.save(&to, &note.new).map_err(|e| e.to_string())?;
        Some(bytes)
    } else {
        copy_book(from, &to).map_err(|e| e.to_string())?;
        None
    };
    let copied = edition(&to).map_err(|e| e.to_string())?;
    let new_bytes = updates
        .iter()
        .find(|r| r.path == from)
        .map(|r| r.file.original.clone());
    let unchanged = |path: &Path, id: &str, bytes: Option<&Vec<u8>>| {
        local_file(&root, path)
            && edition(path).is_ok_and(|value| value == id)
            && bytes.is_none_or(|expected| {
                Note::read_bytes(path).is_ok_and(|current| current == *expected)
            })
    };
    let mut committed = false;
    let mut written = 0;
    let result = (|| -> Result<(), String> {
        for r in &mut updates {
            if r.path != from && r.new != r.old {
                r.file.save(&r.path, &r.new).map_err(|e| e.to_string())?;
            }
            written += 1;
        }
        publish()?;
        committed = true;
        if !unchanged(from, &original, old_bytes.as_ref())
            || !unchanged(&to, &copied, new_bytes.as_ref())
        {
            return Err("Во время переноса файл изменён другой программой.".into());
        }
        fs::remove_file(from).map_err(|e| e.to_string())
    })();
    if let Err(message) = result {
        let mut restored = !committed || library::edit_desk(|d| *d = before).is_ok();
        for r in &mut updates[..written] {
            if r.path != from && r.old != r.new {
                restored &= r.file.save(&r.path, &r.old).is_ok();
            }
        }
        if !restored
            || !unchanged(&to, &copied, new_bytes.as_ref())
            || fs::remove_file(&to).is_err()
        {
            return Err(format!(
                "Перенос прерван. Проверьте обе папки и связи. {message}"
            ));
        }
        return Err(message);
    }
    library::moved(from, &to);
    Ok((to, updates))
}

pub(in crate::markdown) fn move_entry(
    ui: &AppWindow,
    tabs: &mut TabManager,
    from: &Path,
    dir: &Path,
) -> Result<(), String> {
    let (to, updates) = relocate(tabs, from, dir)?;
    for r in updates {
        if let Some(s) = tabs.sessions_mut().find(|s| s.resolved_path == r.path)
            && let Some(n) = &mut s.markdown
        {
            if r.path == from {
                s.path = to.clone();
                s.resolved_path = to.clone();
            }
            if r.old == r.new {
                n.file = r.file;
                n.view.file_path = s.resolved_path.to_string_lossy().as_ref().into();
                n.reset_search();
                n.completion = Default::default();
                n.refresh_plan();
            } else {
                let mut next = State::new(s.generation, r.file, r.new);
                next.view.editing = n.view.editing;
                next.view.source = n.view.source;
                next.focus(n.view.row, 0, 0);
                *n = next;
            }
            n.sync_tab(ui);
        }
    }
    let d = ui.global::<Desk>();
    d.set_version(d.get_version().wrapping_add(1));
    crate::show_tab_strip(ui, tabs);
    Ok(())
}
