//! Opt-in, local plain-text recovery. A dropped or crashed session leaves the
//! slots intact. Only an explicit discard, a clean edit or a save retires them.
use super::{AppWindow, NOTE_LIMIT, Note, RenderViewport, State, TabManager, model};
use crate::{settings, settings::Error, snapshot_store::Store};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[cfg(windows)]
mod session_end;
#[cfg(windows)]
pub(crate) use session_end::install_session_end;

const DELAY: Duration = Duration::from_secs(1);
// JSON may escape each control character as six ASCII bytes.
const MAX_BYTES: u64 = (NOTE_LIMIT * 6 + 8192) as u64;
const OWNER: &str = "open.lock";
const WARNING: &str = "Не удалось записать черновик. Сохраните заметку через Ctrl+S.";

#[derive(Serialize, Deserialize, PartialEq, Debug)]
struct Draft {
    tab: u64,
    revision: u64,
    name: String,
    text: String,
}

#[derive(Serialize, Deserialize)]
struct Record<T> {
    version: u64,
    sequence: u64,
    draft: T,
}

fn encode(sequence: u64, draft: &Draft) -> Result<Vec<u8>, Error> {
    serde_json::to_vec(&Record {
        version: 1,
        sequence,
        draft,
    })
    .map_err(|_| Error::Invalid)
}

fn decode(bytes: &[u8]) -> Result<(u64, Draft), Error> {
    if bytes.len() as u64 > MAX_BYTES {
        return Err(Error::TooLarge);
    }
    let Record {
        version,
        sequence,
        draft,
    } = serde_json::from_slice::<Record<Draft>>(bytes).map_err(|_| Error::Invalid)?;
    if version > 1 {
        return Err(Error::FutureVersion);
    }
    if version != 1
        || sequence == 0
        || draft.tab == 0
        || draft.revision == 0
        || draft.name.len() > 1024
        || draft.name.is_empty()
        || draft.name.contains(['/', '\\'])
        || draft.name.chars().any(char::is_control)
        || draft.text.len() > NOTE_LIMIT
    {
        return Err(Error::Invalid);
    }
    Ok((sequence, draft))
}

fn directory() -> Result<PathBuf, Error> {
    Ok(settings::Store::system()?.directory.join("markdown-drafts"))
}

// Holding the lock through restore and subsequent edits prevents a second
// running instance from adopting the same draft. No stale PID checks.
struct Slots {
    directory: PathBuf,
    lease: File,
    tab: u64,
    name: String,
}

impl Slots {
    fn create(root: &Path, tab: u64, path: &Path) -> Result<Self, Error> {
        fs::create_dir_all(root)?;
        let dir = tempfile::Builder::new().prefix("note-").tempdir_in(root)?;
        let lease = File::create_new(dir.path().join(OWNER))?;
        lease.try_lock().map_err(|_| Error::Busy)?;
        lease.set_len(1)?;
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        Ok(Self {
            directory: dir.keep(),
            lease,
            tab,
            name,
        })
    }

    fn store(directory: &Path) -> Store {
        Store {
            directory: directory.to_owned(),
            files: ["draft.json", "draft.backup.json"],
            lock: "writer.lock",
            prefix: "draft",
            max_bytes: MAX_BYTES,
        }
    }

    fn claim(directory: PathBuf) -> Result<(Self, Draft), Error> {
        let lease = OpenOptions::new()
            .read(true)
            .write(true)
            .open(directory.join(OWNER))?;
        lease.try_lock().map_err(|_| Error::Busy)?;
        if lease.metadata()?.len() != 1 {
            return Err(Error::Invalid);
        }
        let slots = Self::store(&directory).slots(decode);
        if slots
            .iter()
            .any(|slot| matches!(slot, Err(Error::FutureVersion | Error::Io(_))))
        {
            return Err(Error::Invalid);
        }
        let (_, draft) = slots
            .into_iter()
            .filter_map(Result::ok)
            .flatten()
            .max_by_key(|(sequence, _)| *sequence)
            .ok_or(Error::Invalid)?;
        let owned = Self {
            directory,
            lease,
            tab: draft.tab,
            name: draft.name.clone(),
        };
        Ok((owned, draft))
    }

    fn retire(self) {
        let store = Self::store(&self.directory);
        for name in store.files.into_iter().chain([store.lock]) {
            let _ = fs::remove_file(self.directory.join(name));
        }
        if let Ok(files) = fs::read_dir(&self.directory) {
            for entry in files.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.starts_with(".draft-") && name.ends_with(".tmp") {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        drop(self.lease);
        let _ = fs::remove_file(self.directory.join(OWNER));
        let _ = fs::remove_dir(&self.directory);
    }
}

#[derive(Default)]
pub(super) struct Tracker {
    slots: Option<Slots>,
    revision: u64,
    due: Option<Instant>,
    writing: Option<JoinHandle<Result<(), Error>>>,
}

impl Tracker {
    pub(super) fn changed(&mut self, now: Instant) {
        self.revision = self.revision.saturating_add(1);
        self.due = Some(now + DELAY);
    }

    fn finish(&mut self) -> Result<(), Error> {
        if let Some(task) = self.writing.take() {
            task.join().map_err(|_| Error::Invalid)??;
        }
        Ok(())
    }

    pub(super) fn discard(&mut self) {
        self.due = None;
        // Even a crash while waiting for the writer must not resurrect edits.
        if let Some(slots) = &self.slots {
            let _ = slots.lease.set_len(0);
        }
        // A delayed writer must not recreate slots after a confirmed discard.
        let _ = self.finish();
        if let Some(slots) = self.slots.take() {
            slots.retire();
        }
    }

    fn poll(
        &mut self,
        now: Instant,
        tab: u64,
        path: &Path,
        text: &str,
        root: impl FnOnce() -> Result<PathBuf, Error>,
    ) -> Result<(), Error> {
        if self.writing.as_ref().is_some_and(|job| !job.is_finished()) {
            return Ok(());
        }
        self.finish()?;
        if self.slots.is_none() && self.due.is_none() {
            // Recovery enabled while a tab was already dirty.
            self.changed(now);
        }
        if !self.due.is_some_and(|time| time <= now) {
            return Ok(());
        }
        let (store, draft) = self.snapshot(tab, path, text, root)?;
        self.writing = Some(
            thread::Builder::new()
                .name("markdown-draft".into())
                .spawn(move || store.save(&draft, decode, encode))?,
        );
        self.due = None;
        Ok(())
    }

    fn snapshot(
        &mut self,
        tab: u64,
        path: &Path,
        text: &str,
        root: impl FnOnce() -> Result<PathBuf, Error>,
    ) -> Result<(Store, Draft), Error> {
        if text.len() > NOTE_LIMIT {
            return Err(Error::TooLarge);
        }
        if self.slots.is_none() {
            self.slots = Some(Slots::create(&root()?, tab, path)?);
        }
        let slots = self.slots.as_ref().unwrap();
        let draft = Draft {
            tab: slots.tab,
            revision: self.revision,
            name: slots.name.clone(),
            text: text.to_owned(),
        };
        Ok((Slots::store(&slots.directory), draft))
    }
}

pub(crate) fn disable(tabs: &mut TabManager) {
    for session in tabs.sessions_mut() {
        if let Some(note) = &mut session.markdown {
            note.discard_draft();
        }
    }
}

pub(crate) fn tick(ui: &AppWindow, tabs: &mut TabManager) {
    tick_at(ui, tabs, Instant::now(), directory);
}

fn tick_at(
    ui: &AppWindow,
    tabs: &mut TabManager,
    now: Instant,
    root: impl Fn() -> Result<PathBuf, Error>,
) {
    if !tabs.preferences.md_recover_drafts {
        return;
    }
    for session in tabs.sessions_mut() {
        let Some(note) = session.markdown.as_mut().filter(|n| n.dirty()) else {
            continue;
        };
        if note
            .draft
            .poll(now, session.generation, &session.path, &note.text, &root)
            .is_err()
        {
            note.draft.due = Some(now + Duration::from_secs(10));
            note.view.status = WARNING.into();
            note.sync_tab(ui);
        } else if note.view.status == WARNING
            && note.draft.writing.is_none()
            && note.draft.due.is_none()
        {
            note.view.status = Default::default();
            note.sync_tab(ui);
        }
    }
}

fn recover(root: &Path, tabs: &mut TabManager, mut append: impl FnMut(&State)) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().starts_with("note-")
            || !entry.file_type().is_ok_and(|t| t.is_dir())
        {
            continue;
        }
        let Ok((slots, draft)) = Slots::claim(entry.path()) else {
            continue;
        };
        // Keep the original file and its reading-session tab completely separate.
        let title = format!("Восстановлено · {}", draft.name);
        let session = tabs.add_note_tab(title.into());
        let mut note = State::new(session.generation, Note::default(), draft.text);
        note.draft.slots = Some(slots);
        note.draft.revision = draft.revision;
        note.clean = Default::default();
        note.view.dirty = true;
        session.resolved_path.clear();
        append(&note);
        session.markdown = Some(note);
    }
}

pub(crate) fn restore(ui: &AppWindow, tabs: &mut TabManager, visible: &RenderViewport) {
    if !tabs.preferences.md_recover_drafts {
        return;
    }
    let Ok(root) = directory() else { return };
    restore_from(ui, tabs, visible, &root);
}

fn restore_from(ui: &AppWindow, tabs: &mut TabManager, visible: &RenderViewport, root: &Path) {
    let first = tabs.len();
    recover(root, tabs, |note| {
        model(&ui.get_md_tabs()).push(note.view.clone())
    });
    if tabs.len() > first {
        if tabs.active().is_none() {
            crate::select_tab(ui, tabs, visible, first);
        } else {
            crate::show_tab_strip(ui, tabs);
        }
    }
}
