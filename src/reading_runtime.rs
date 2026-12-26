//! One coalescing UI-side request and one filesystem worker. No native handles.
use crate::{
    reading_session::{Session, Store},
    settings::Error,
};
use std::{
    sync::mpsc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
const DEBOUNCE: Duration = Duration::from_millis(700);
enum Request {
    Save(Session),
    Stop,
}
pub struct Runtime {
    tx: Option<mpsc::Sender<Request>>,
    rx: mpsc::Receiver<Result<(), Error>>,
    worker: Option<JoinHandle<()>>,
    desired: Session,
    saved: Session,
    busy: Option<Session>,
    changed: Instant,
    blocked: bool,
    readonly: bool,
    force: bool,
    pub notice: String,
    pub attention: bool,
}
impl Runtime {
    pub fn start(store: Result<Store, Error>) -> (Self, Session) {
        let (tx, requests) = mpsc::channel();
        let (reply, rx) = mpsc::channel();
        let loaded = store.as_ref().ok().map(Store::load);
        let prefs = loaded
            .as_ref()
            .map(|l| l.session.clone())
            .unwrap_or_default();
        let mut runtime = Self {
            tx: None,
            rx,
            worker: None,
            desired: prefs.clone(),
            saved: prefs.clone(),
            busy: None,
            changed: Instant::now(),
            blocked: false,
            readonly: false,
            force: false,
            notice: loaded
                .as_ref()
                .map(|l| l.notice.to_string())
                .unwrap_or_else(|| {
                    "Не удалось определить папку сеанса чтения. Позиции чтения действуют для этого запуска."
                        .into()
                }),
            attention: loaded.as_ref().is_none_or(|l| l.attention),
        };
        runtime.readonly = loaded.as_ref().is_some_and(|l| l.readonly);
        runtime.force = loaded.as_ref().is_some_and(|l| l.attention && !l.readonly);
        if let Ok(store) = store {
            match thread::Builder::new()
                .name("paperflow-reading-session".into())
                .spawn(move || {
                    while let Ok(request) = requests.recv() {
                        match request {
                            Request::Save(p) => {
                                let _ = reply.send(store.save(&p));
                            }
                            Request::Stop => break,
                        }
                    }
                }) {
                Ok(worker) => {
                    runtime.tx = Some(tx);
                    runtime.worker = Some(worker);
                }
                Err(_) => {
                    runtime.notice="Поток сохранения сеанса чтения недоступен. Позиции чтения действуют для этого запуска.".into();
                    runtime.attention = true;
                }
            }
        }
        (runtime, prefs)
    }
    pub fn request_save(&mut self) {
        self.blocked = false;
        self.force = true;
    }
    pub fn tick(&mut self, prefs: &Session, now: Instant) {
        if prefs != &self.desired {
            self.desired = prefs.clone();
            self.changed = now;
            self.blocked = false;
        }
        if let Ok(result) = self.rx.try_recv()
            && let Some(sent) = self.busy.take()
        {
            match result {
                Ok(()) => {
                    self.saved = sent;
                    self.notice = "Сеанс чтения сохранён.".into();
                    self.attention = false;
                }
                Err(e) => {
                    self.notice = match e {
                        Error::Busy => "Сеанс чтения занят другим экземпляром. Повторите «Применить» в настройках.",
                        Error::FutureVersion => "Сеанс чтения создан другой версией; запись приостановлена.",
                        Error::TooLarge => "Файл сеанса чтения превышает лимит; запись приостановлена.",
                        _ => "Не удалось записать сеанс чтения. Проверьте доступ к папке; повторите «Применить» в настройках.",
                    }.into();
                    self.attention = true;
                    self.blocked = true;
                    self.readonly |= matches!(e, Error::FutureVersion | Error::TooLarge);
                }
            }
        }
        if (self.desired != self.saved || self.force)
            && !self.readonly
            && !self.blocked
            && self.busy.is_none()
            && (self.force || now.saturating_duration_since(self.changed) >= DEBOUNCE)
            && let Some(tx) = &self.tx
        {
            let prefs = self.desired.clone();
            if tx.send(Request::Save(prefs.clone())).is_ok() {
                self.busy = Some(prefs);
                self.force = false;
                self.notice = "Сохраняем сеанс чтения…".into();
            } else {
                self.blocked = true;
                self.attention = true;
                self.notice =
                    "Поток сохранения сеанса чтения завершился. Позиции чтения действуют для этого запуска."
                        .into();
            }
        }
    }
    pub fn finish(&mut self, prefs: &Session) {
        if let Some(tx) = self.tx.take() {
            if (prefs != &self.saved
                || self.busy.as_ref().is_some_and(|sent| sent != prefs)
                || self.force)
                && !self.readonly
            {
                let _ = tx.send(Request::Save(prefs.clone()));
            }
            let _ = tx.send(Request::Stop);
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        while let Ok(result) = self.rx.try_recv() {
            if let Err(e) = result {
                eprintln!("reading-session: {e:?}");
            }
        }
    }
}
