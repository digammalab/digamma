//! A comparison belongs to one tab, path and exact draft. Reloading checks
//! the displayed disk bytes again, including BOM and line endings.
use super::*;
use crate::{DiffLine, DiskReview};
use slint::SharedString;

enum Outcome {
    Compared(diff::Diff, Vec<u8>, bool),
    Verified(Note, String),
}

pub(super) struct Session {
    path: PathBuf,
    local: SharedString,
    pending: Option<Receiver<io::Result<Outcome>>>,
    seen: Option<Vec<u8>>,
}

fn inspect_versions(path: PathBuf, local: &str, seen: Option<Vec<u8>>) -> io::Result<Outcome> {
    let (file, text) = Note::read(path.clone()).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            missing()
        } else {
            e
        }
    })?;
    if file.path.as_ref() != Some(&path) {
        return Err(io::Error::other(
            "Путь к файлу изменился. Откройте заметку заново.",
        ));
    }
    if seen.as_ref() == Some(&file.original) {
        // The diff is bounded, but rebuilding the live view requires a block
        // and a cell per line. A file of 4 MiB of LFs would allocate GiBs
        // while the only editable copy of the user's draft is still open.
        const MODEL_BYTES: usize = 256 * 1024 * 1024;
        let per_line = size_of::<NoteBlock>() + size_of::<NoteCell>();
        if text.split('\n').count() > MODEL_BYTES / per_line {
            return Err(io::Error::other(
                "Слишком много строк для перечитывания. Сохраните свою версию отдельно и разделите файл на части.",
            ));
        }
        return Ok(Outcome::Verified(file, text));
    }
    Ok(Outcome::Compared(
        diff::compare(local, &text),
        file.original,
        seen.is_some(),
    ))
}

fn start(ui: &AppWindow, n: &mut State, seen: Option<Vec<u8>>) {
    let Some(path) = n.file.path.clone() else {
        return;
    };
    let mut view = DiskReview {
        token: n.view.token.clone(),
        name: path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .as_ref()
            .into(),
        dirty: n.dirty(),
        busy: true,
        notice: if seen.is_some() {
            "Проверяем файл перед перечитыванием…"
        } else {
            "Сравниваем версии…"
        }
        .into(),
        ..Default::default()
    };
    let local = n.text.clone();
    let (tx, rx) = mpsc::channel();
    n.watch.review = Some(Session {
        path: path.clone(),
        local: local.clone(),
        pending: Some(rx),
        seen: None,
    });
    if std::thread::Builder::new()
        .name("markdown-diff".into())
        .spawn(move || {
            let _ = tx.send(inspect_versions(path, &local, seen));
        })
        .is_err()
    {
        n.watch.review = None;
        view.busy = false;
        view.notice = "Не удалось запустить сравнение. Попробуйте ещё раз.".into();
    }
    ui.set_md_diff(view);
}

pub(in crate::markdown) fn open(ui: &AppWindow, tabs: &RefCell<TabManager>, token: &str) {
    if ui.get_md_diff_open() || ui.get_md_token() != token {
        return;
    }
    if let Some(n) = tabs
        .borrow_mut()
        .shown_note_mut()
        .and_then(|s| s.markdown.as_mut())
        && n.view.token == token
        && n.view.can_reload
    {
        start(ui, n, None);
    }
}

fn current<'a>(tabs: &'a mut TabManager, view: &DiskReview) -> Option<&'a mut State> {
    tabs.shown_note_mut()?
        .markdown
        .as_mut()
        .filter(|n| n.view.token == view.token)
}

fn close(ui: &AppWindow, tabs: &RefCell<TabManager>) {
    if let Some(n) = current(&mut tabs.borrow_mut(), &ui.get_md_diff()) {
        // The disk can change (or disappear) while this dialog is open.
        n.watch = Watch::default();
    }
    ui.set_md_diff(Default::default());
}

pub(crate) fn poll(ui: &AppWindow, tabs: &RefCell<TabManager>) {
    let mut view = ui.get_md_diff();
    if !view.busy {
        return;
    }
    let mut tabs = tabs.borrow_mut();
    let Some(n) = current(&mut tabs, &view) else {
        ui.set_md_diff(Default::default());
        return;
    };
    let Some(session) = &mut n.watch.review else {
        ui.set_md_diff(Default::default());
        return;
    };
    if n.file.path.as_ref() != Some(&session.path) || n.text != session.local {
        n.watch.review = None;
        ui.set_md_diff(Default::default());
        return;
    }
    let Some(rx) = &session.pending else { return };
    let answer = match rx.try_recv() {
        Ok(v) => v,
        Err(TryRecvError::Empty) => return,
        Err(TryRecvError::Disconnected) => {
            Err(io::Error::other("Сравнение прервано. Попробуйте ещё раз."))
        }
    };
    session.pending = None;
    view.busy = false;
    match answer {
        Err(err) => {
            view.notice = err.to_string().into();
            n.watch.review = None;
        }
        Ok(Outcome::Verified(file, text)) => {
            ui.set_md_diff(Default::default());
            n.accept_disk(file, text);
            n.sync(ui);
            crate::show_tab_strip(ui, &tabs);
            return;
        }
        Ok(Outcome::Compared(diff, bytes, changed)) => {
            session.seen = Some(bytes);
            view.ready = true;
            view.limited = diff.truncated;
            view.added = diff.added as i32;
            view.removed = diff.removed as i32;
            view.notice = match (changed, diff.truncated) {
                (true, true) => "Файл снова изменился. Показаны фрагменты новой версии.",
                (true, false) => "Файл снова изменился. Проверьте обновлённое сравнение.",
                (false, true) => "Сравнение сокращено. В файлах сохранится полный текст.",
                _ => "",
            }
            .into();
            let rows: Vec<_> = diff
                .rows
                .into_iter()
                .map(|line| DiffLine {
                    local: line.local as i32,
                    disk: line.disk as i32,
                    kind: line.kind,
                    text: line.text.into(),
                })
                .collect();
            view.rows = ModelRc::new(VecModel::from(rows));
        }
    }
    ui.set_md_diff(view);
}

pub(in crate::markdown) fn setup(ui: &AppWindow, tabs: &Rc<RefCell<TabManager>>) {
    let weak = ui.as_weak();
    let tabs = tabs.clone();
    ui.on_md_diff_action(move |cmd| {
        let Some(ui) = weak.upgrade().filter(|w| w.get_md_diff_open()) else {
            return;
        };
        let mut view = ui.get_md_diff();
        if cmd == "close" {
            close(&ui, &tabs);
            return;
        }
        if cmd == "save" {
            // Use the ordinary Save As path (including bindings and no-clobber).
            // Cancelling the native picker keeps the comparison visible.
            ui.invoke_md_save(true);
            if current(&mut tabs.borrow_mut(), &view)
                .is_none_or(|n| n.watch.review.is_none() && n.view.disk_warning.is_empty())
            {
                close(&ui, &tabs);
            }
            return;
        }
        if view.busy {
            return;
        }
        let mut tabs = tabs.borrow_mut();
        let Some(n) = current(&mut tabs, &view) else {
            ui.set_md_diff(Default::default());
            return;
        };
        match cmd.as_str() {
            "refresh" => start(&ui, n, None),
            "back" => {
                view.confirm = false;
                ui.set_md_diff(view);
            }
            "reload" | "confirm" if view.ready => {
                if n.dirty() && !(view.confirm && cmd == "confirm") {
                    view.confirm = true;
                    ui.set_md_diff(view);
                    return;
                }
                let Some(session) = &mut n.watch.review else {
                    return;
                };
                if n.file.path.as_ref() != Some(&session.path) || n.text != session.local {
                    ui.set_md_diff(Default::default());
                    n.watch.review = None;
                    return;
                }
                if let Some(seen) = session.seen.take() {
                    start(&ui, n, Some(seen));
                }
            }
            _ => {}
        }
    });
}
