//! Persist the latest profile state in order, including a failed deletion in
//! both slots. Acknowledgements are delivered back to the UI thread.
use super::{DATA, Data, Error, Store, decode, encode, vault};
use crate::{AppWindow, Desk};
use slint::ComponentHandle;
use std::{cell::RefCell, path::PathBuf, sync::mpsc, thread, time::Duration};

type Result = std::result::Result<(), &'static str>;
type Revision = std::result::Result<u64, &'static str>;
const UNREADABLE: &str =
    "Копия профиля недоступна. Запись отключена. Проверьте доступ и перезапустите Digamma.";
const CHANGED: &str = "Профиль изменён извне. Запись отключена до перезапуска Digamma.";
const STOPPED: &str = "Запись профиля библиотеки остановлена. Изменения остались в памяти.";
enum Request {
    Save(Box<Data>, bool),
    Flush(mpsc::Sender<Result>),
    Retry,
}

thread_local! {
    static SAVE: RefCell<Option<mpsc::Sender<Request>>> = const { RefCell::new(None) };
}

fn store(directory: PathBuf) -> Store {
    Store {
        directory,
        files: ["library.json", "library.backup.json"],
        lock: "library.lock",
        prefix: "library",
        max_bytes: 1024 * 1024,
    }
}

fn load(store: &Store) -> (Option<Data>, Revision) {
    let slots = store.slots(decode);
    // A readable fallback may be stale. Never promote it after an I/O failure.
    let blocked = slots.iter().find_map(|slot| match slot {
        Err(Error::FutureVersion) => {
            Some("Формат профиля библиотеки новее. Используйте новую версию Digamma.")
        }
        Err(Error::Invalid) | Ok(_) => None,
        Err(_) => Some(UNREADABLE),
    });
    let (sequence, data) = slots
        .into_iter()
        .flatten()
        .flatten()
        .max_by_key(|r| r.0)
        .map_or((0, None), |(seq, data)| (seq, Some(data)));
    (data, blocked.map_or(Ok(sequence), Err))
}

fn save(store: &Store, revision: &mut Revision, data: &Data, forget: bool) -> Result {
    for _ in 0..if forget { 2 } else { 1 } {
        let current = (*revision)?;
        // Store chooses the next sequence under the same lock as replacement.
        // Check each write separately, including the second slot on removal.
        store
            .save(data, decode, |next, value| {
                if current.checked_add(1) != Some(next) {
                    return Err(Error::Sequence);
                }
                encode(next, value)
            })
            .map_err(|e| match e {
                Error::Sequence => {
                    *revision = Err(CHANGED);
                    CHANGED
                }
                Error::Busy => "Профиль библиотеки занят. Изменения пока только в памяти.",
                Error::TooLarge => "Профиль библиотеки переполнен. Уменьшите объём данных.",
                Error::FutureVersion => {
                    "Формат профиля библиотеки новее. Используйте новую версию Digamma."
                }
                _ => "Профиль библиотеки не сохранён. Проверьте права записи и место на диске.",
            })?;
        *revision = Ok(current + 1);
    }
    Ok(())
}

fn run(
    store: &Store,
    mut revision: Revision,
    rx: mpsc::Receiver<Request>,
    status: mpsc::Sender<Result>,
) {
    let mut pending = None;
    let mut forget = false;
    if let Err(message) = revision {
        let _ = status.send(Err(message));
    }
    loop {
        let next = if pending.is_some() && revision.is_ok() {
            match rx.recv_timeout(Duration::from_secs(5)) {
                Err(mpsc::RecvTimeoutError::Timeout) => Request::Retry,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Ok(req) => req,
            }
        } else {
            let Ok(req) = rx.recv() else { break };
            req
        };
        let ack = match next {
            Request::Save(data, removal) => {
                pending = Some(data);
                forget |= removal;
                None
            }
            Request::Flush(ack) => Some(ack),
            Request::Retry => None,
        };
        if pending.is_none() && revision.is_err() {
            if let Some(ack) = ack {
                let _ = ack.send(Ok(()));
            }
            continue;
        }
        let result = pending
            .as_deref()
            .map_or(Ok(()), |data| save(store, &mut revision, data, forget));
        if result.is_ok() {
            pending = None;
            forget = false;
        }
        let _ = status.send(result);
        if let Some(ack) = ack {
            let _ = ack.send(result);
        }
    }
}

#[derive(Default)]
pub(crate) struct Writer {
    thread: Option<thread::JoinHandle<()>>,
    events: Option<mpsc::Receiver<Result>>,
}

impl Writer {
    pub(crate) fn poll(&self, ui: &AppWindow) {
        let Some(rx) = &self.events else { return };
        let last = rx.try_iter().last();
        let message = if self
            .thread
            .as_ref()
            .is_none_or(thread::JoinHandle::is_finished)
        {
            STOPPED
        } else if let Some(result) = last {
            result.err().unwrap_or_default()
        } else {
            return;
        };
        ui.global::<Desk>().set_profile_warning(message.into());
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        SAVE.with_borrow_mut(|s| *s = None);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

pub(crate) fn start(enabled: bool) -> Writer {
    if !enabled {
        return Writer::default();
    }
    let Ok(system) = crate::settings::Store::system() else {
        return Writer::default();
    };
    let store = store(system.directory);
    let (data, revision) = load(&store);
    if let Some(data) = data {
        vault::restore(data.vault.as_deref());
        DATA.with_borrow_mut(|d| *d = data);
    }
    let (tx, rx) = mpsc::channel();
    let (status, events) = mpsc::channel();
    let thread = thread::Builder::new()
        .name("paperflow-library".into())
        .spawn(move || run(&store, revision, rx, status))
        .ok();
    SAVE.with_borrow_mut(|s| *s = Some(tx));
    Writer {
        thread,
        events: Some(events),
    }
}

pub(super) fn queue(data: &Data, forget: bool) {
    SAVE.with_borrow(|slot| {
        if let Some(tx) = slot {
            let _ = tx.send(Request::Save(Box::new(data.clone()), forget));
        }
    });
}

pub(crate) fn retry() {
    SAVE.with_borrow(|slot| {
        if let Some(tx) = slot {
            let _ = tx.send(Request::Retry);
        }
    });
}

fn flush(tx: &mpsc::Sender<Request>) -> Result {
    let (ack, result) = mpsc::channel();
    tx.send(Request::Flush(ack)).map_err(|_| STOPPED)?;
    result
        .recv_timeout(Duration::from_secs(2))
        .unwrap_or(Err("Не удалось подтвердить сохранение профиля библиотеки."))
}

pub(crate) fn confirm_exit() -> bool {
    let result = SAVE.with_borrow(|slot| slot.as_ref().map_or(Ok(()), flush));
    let Err(message) = result else { return true };
    rfd::MessageDialog::new()
        .set_title("Digamma · Библиотека")
        .set_level(rfd::MessageLevel::Warning)
        .set_description(format!("{message}\nПоследние изменения профиля могут быть потеряны. Выйти без сохранения профиля?"))
        .set_buttons(rfd::MessageButtons::YesNo)
        .show() == rfd::MessageDialogResult::Yes
}
